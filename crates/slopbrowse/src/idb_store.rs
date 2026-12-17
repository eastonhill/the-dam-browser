//! Where IndexedDB's databases are kept: in the browser process, by origin
//! and name, and on disk in the profile when persistence is on.
//!
//! The store does not read what it keeps. A database is a *snapshot* (the
//! whole database in the prelude's wire form: JSON and its buffers) and a
//! *log* of the transactions committed since, each the changes it made
//! in the same form. The prelude replays the log over the snapshot when it
//! opens the database, and sends a fresh snapshot (compaction) when the log
//! has grown large, or when a version change has altered the schema.
//!
//! Every change carries the database's *generation*, a number no other
//! state of any database has had. A commit names the generation it was
//! made on and is refused when another document of the origin committed
//! first (the prelude then catches up and commits again), so two tabs
//! never lose each other's writes.
//!
//! On disk, in `<profile>/indexeddb/`, a database is two files named by a
//! hash of origin and name:
//! - `<hash>.idb`, the snapshot: `SBIDB2\0\0`, then a sealed header
//!   (origin, name, generation) and the sealed body, each sealing
//!   ChaCha20-Poly1305 with the profile's master key and a fresh nonce.
//!   It is written to a temporary file, flushed to the disk and renamed
//!   over the old one, so a crash leaves the old snapshot or the new one.
//! - `<hash>.log`, the log: sealed records appended and flushed before the
//!   transaction's `complete` event fires (a committed transaction is
//!   durable; an aborted one never reaches the store). A record torn by a
//!   crash fails its length or its tag and is cut off with what follows;
//!   records not newer than the snapshot are left over from a compaction
//!   the crash interrupted, and are skipped.
//!
//! Version-1 files (`SBIDB1`, a plaintext snapshot) are still read.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The JSON of a wire-form value and the bytes of its buffers.
pub type Part = (String, Vec<Vec<u8>>);

/// The most one database may hold (snapshot and log together).
pub const MAX_DATABASE_BYTES: usize = 512 << 20;
/// The most buffers one part may carry.
pub const MAX_PART_BUFFERS: usize = 1 << 20;

const MAGIC_V1: &[u8; 8] = b"SBIDB1\0\0";
const MAGIC_V2: &[u8; 8] = b"SBIDB2\0\0";
const AAD: &[u8] = b"slopbrowse-indexeddb-v2";

#[derive(Default)]
struct Entry {
    generation: u64,
    version: u64,
    snapshot: Part,
    log: Vec<Part>,
    bytes: usize,
}

#[derive(Default)]
struct Store {
    /// The profile directory, when databases are kept on disk.
    dir: Option<PathBuf>,
    key: Option<[u8; 32]>,
    /// Databases read in (or made) this session.
    loaded: BTreeMap<(String, String), Entry>,
    /// Databases on disk not read in yet, by origin and name: the file
    /// and the version.
    on_disk: BTreeMap<(String, String), (PathBuf, u64)>,
    last_gen: u64,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with_store<T>(f: impl FnOnce(&mut Store) -> T) -> T {
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let store = guard.get_or_insert_with(|| Store { last_gen: seed_gen(), ..Store::default() });
    f(store)
}

/// Generations start from the clock (in microseconds), so that numbers of
/// an earlier session, or of a database deleted and made again, do not
/// come back.
fn seed_gen() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_micros() as u64)
}

fn part_bytes(p: &Part) -> usize {
    p.1.iter().fold(p.0.len(), |n, b| n.saturating_add(b.len()))
}

/// Whether an origin's databases may be kept on disk (not those of
/// opaque or local-only documents). Handles container-scoped keys like
/// `container:work|https://mail.google.com`.
fn persistent_origin(origin: &str) -> bool {
    let base = origin
        .strip_prefix("container:")
        .and_then(|rest| rest.split_once('|').map(|(_, o)| o))
        .unwrap_or(origin);
    !(base.starts_with("about:") || base.starts_with("data:") || base == "null" || base.is_empty())
}

/// Keep databases under `dir/indexeddb` from now on, and list those
/// already there (they are read when first asked for).
pub fn enable(dir: &Path) {
    with_store(|s| s.enable(dir));
}

/// Forget every database, in memory and on disk ("clear browsing data").
pub fn clear_all() {
    with_store(Store::clear_all);
}

/// The names and versions of an origin's databases.
pub fn list(origin: &str) -> Vec<(String, u64)> {
    with_store(|s| s.list(origin))
}

/// A database's generation, and unless the caller has that one already
/// (`have`), its snapshot and log. `None`: there is no such database.
pub fn get(origin: &str, name: &str, have: u64) -> Option<(u64, Vec<Part>)> {
    with_store(|s| s.get(origin, name, have))
}

/// Commit a transaction's changes made on generation `base` (0: the
/// database is new): appended to the log, or with `snapshot` replacing
/// snapshot and log (the database is then at `version`). `base` of `u64::MAX` commits whatever the database
/// holds now (a version change, which no other connection may overlap).
/// Gives the new generation, or `None` when `base` is not the current one
/// (another document committed first) or the database would be too big.
pub fn commit(origin: &str, name: &str, base: u64, part: Part, snapshot: bool, version: u64) -> Option<u64> {
    with_store(|s| s.commit(origin, name, base, part, snapshot, version))
}

/// Delete a database.
pub fn delete(origin: &str, name: &str) {
    with_store(|s| s.delete(origin, name));
}

/// The snapshot file of a database (the log is beside it, `.log`).
pub fn file_path(dir: &Path, origin: &str, name: &str) -> PathBuf {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for b in origin.as_bytes().iter().chain([0u8].iter()).chain(name.as_bytes()) {
        h1 ^= u64::from(*b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(*b);
    }
    dir.join("indexeddb").join(format!("{h1:016x}{h2:016x}.idb"))
}

impl Store {
    fn enable(&mut self, dir: &Path) {
        let key = slop_net::vault::master_key(&dir.join("local_storage.tsv")).ok();
        let folder = dir.join("indexeddb");
        let mut found = BTreeMap::new();
        let mut max_gen = 0;
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for entry in entries.flatten() {
                let path = entry.path();
                match path.extension().and_then(|e| e.to_str()) {
                    Some("idb") => {
                        if let Some((origin, name, generation, version)) = read_header(&path, key.as_ref()) {
                            max_gen = max_gen.max(generation);
                            found.insert((origin, name), (path, version));
                        }
                    }
                    // A snapshot a crash kept from its rename.
                    Some("tmp") => {
                        let _ = std::fs::remove_file(&path);
                    }
                    _ => {}
                }
            }
        }
        self.dir = Some(dir.to_path_buf());
        self.key = key;
        self.on_disk = found;
        self.last_gen = self.last_gen.max(max_gen);
    }

    fn clear_all(&mut self) {
        self.loaded.clear();
        self.on_disk.clear();
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir.join("indexeddb"));
        }
    }

    fn list(&self, origin: &str) -> Vec<(String, u64)> {
        let loaded = self.loaded.iter().map(|(k, e)| (k, e.version));
        let on_disk = self.on_disk.iter().map(|(k, d)| (k, d.1));
        let mut names: Vec<(String, u64)> = loaded.chain(on_disk).filter(|(k, _)| k.0 == origin).map(|(k, v)| (k.1.clone(), v)).collect();
        names.sort();
        names.dedup_by(|a, b| a.0 == b.0);
        names
    }

    fn get(&mut self, origin: &str, name: &str, have: u64) -> Option<(u64, Vec<Part>)> {
        let key = (origin.to_string(), name.to_string());
        self.load(&key);
        let e = self.loaded.get(&key)?;
        if e.generation == have {
            return Some((e.generation, Vec::new()));
        }
        let mut parts = Vec::with_capacity(1 + e.log.len());
        parts.push(e.snapshot.clone());
        parts.extend(e.log.iter().cloned());
        Some((e.generation, parts))
    }

    fn commit(&mut self, origin: &str, name: &str, base: u64, part: Part, snapshot: bool, version: u64) -> Option<u64> {
        if part.1.len() > MAX_PART_BUFFERS || part_bytes(&part) > MAX_DATABASE_BYTES {
            return None;
        }
        let key = (origin.to_string(), name.to_string());
        self.load(&key);
        let current = self.loaded.get(&key).map_or(0, |e| e.generation);
        if base != u64::MAX && base != current {
            return None;
        }
        if !snapshot && current == 0 {
            return None;
        }
        let bytes = part_bytes(&part);
        let old = self.loaded.get(&key).map_or(0, |e| e.bytes);
        if !snapshot && old.saturating_add(bytes) > MAX_DATABASE_BYTES {
            return None;
        }
        self.last_gen += 1;
        let generation = self.last_gen;
        let persist = persistent_origin(origin);
        if snapshot {
            if persist {
                self.write_snapshot(&key, generation, version, &part);
            }
            self.on_disk.remove(&key);
            self.loaded.insert(key, Entry { generation, version, snapshot: part, log: Vec::new(), bytes });
        } else {
            if persist {
                self.append_log(&key, generation, &part);
            }
            let e = self.loaded.get_mut(&key)?;
            e.generation = generation;
            e.bytes += bytes;
            e.log.push(part);
        }
        Some(generation)
    }

    fn delete(&mut self, origin: &str, name: &str) {
        let key = (origin.to_string(), name.to_string());
        self.loaded.remove(&key);
        self.on_disk.remove(&key);
        if let Some(dir) = &self.dir {
            let path = file_path(dir, origin, name);
            let _ = std::fs::remove_file(path.with_extension("log"));
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Read a database in from disk if it is there and not read yet.
    fn load(&mut self, key: &(String, String)) {
        if self.loaded.contains_key(key) {
            return;
        }
        let Some((path, version)) = self.on_disk.remove(key) else { return };
        if let Some(mut entry) = read_database(&path, self.key.as_ref(), key) {
            entry.version = version;
            self.last_gen = self.last_gen.max(entry.generation);
            self.loaded.insert(key.clone(), entry);
        }
    }

    fn write_snapshot(&mut self, key: &(String, String), generation: u64, version: u64, part: &Part) {
        let Some(dir) = &self.dir else { return };
        let Some(k) = self.key else { return };
        let path = file_path(dir, &key.0, &key.1);
        let mut header = Vec::new();
        put_str(&mut header, key.0.as_bytes());
        put_str(&mut header, key.1.as_bytes());
        header.extend_from_slice(&generation.to_le_bytes());
        header.extend_from_slice(&version.to_le_bytes());
        let header = seal(&k, &header);
        let body = seal(&k, &encode_record(generation, part));
        let mut out = Vec::with_capacity(16 + header.len() + body.len());
        out.extend_from_slice(MAGIC_V2);
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&body);
        if write_durably(&path, &out).is_ok() {
            // The records of the old log are older than this snapshot.
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path.with_extension("log")) {
                let _ = f.set_len(0);
                let _ = f.sync_all();
            }
        }
    }

    fn append_log(&mut self, key: &(String, String), generation: u64, part: &Part) {
        let Some(dir) = &self.dir else { return };
        let Some(k) = self.key else { return };
        let path = file_path(dir, &key.0, &key.1).with_extension("log");
        let record = seal(&k, &encode_record(generation, part));
        let mut bytes = Vec::with_capacity(4 + record.len());
        bytes.extend_from_slice(&(record.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&record);
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(&path) {
            let _ = f.write_all(&bytes);
            let _ = f.sync_data();
        }
    }
}

/// Write a file so that a crash leaves either its old content or the new:
/// a temporary file, flushed to the disk, renamed over it.
fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s);
}

fn encode_record(generation: u64, part: &Part) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + part_bytes(part) + 4 * part.1.len());
    out.extend_from_slice(&generation.to_le_bytes());
    put_str(&mut out, part.0.as_bytes());
    out.extend_from_slice(&(part.1.len() as u32).to_le_bytes());
    for b in &part.1 {
        put_str(&mut out, b);
    }
    out
}

struct Reader<'a> {
    raw: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn u32(&mut self) -> Option<usize> {
        let c = self.raw.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize)
    }
    fn u64(&mut self) -> Option<u64> {
        let c = self.raw.get(self.pos..self.pos + 8)?;
        self.pos += 8;
        Some(u64::from_le_bytes(c.try_into().ok()?))
    }
    fn slice(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()?;
        let s = self.raw.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(s)
    }
    fn string(&mut self) -> Option<String> {
        self.slice().and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string)
    }
}

fn decode_record(raw: &[u8]) -> Option<(u64, Part)> {
    let mut r = Reader { raw, pos: 0 };
    let generation = r.u64()?;
    let json = r.string()?;
    let n = r.u32()?;
    if n > MAX_PART_BUFFERS {
        return None;
    }
    let mut buffers = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        buffers.push(r.slice()?.to_vec());
    }
    Some((generation, (json, buffers)))
}

fn seal(key: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; 12];
    if slop_net::vault::os_random(&mut nonce).is_err() {
        // Never seal twice under one nonce: fall back on time and a counter.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let c = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        nonce[..8].copy_from_slice(&seed_gen().to_le_bytes());
        nonce[8..].copy_from_slice(&(c as u32).to_le_bytes());
    }
    let (ct, tag) = slop_net::vault::aead_seal(key, &nonce, AAD, plain);
    let mut out = Vec::with_capacity(12 + ct.len() + 16);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    out
}

fn open(key: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 28 {
        return None;
    }
    let nonce: [u8; 12] = sealed[..12].try_into().ok()?;
    let (ct, tag) = sealed[12..].split_at(sealed.len() - 28);
    let tag: [u8; 16] = tag.try_into().ok()?;
    slop_net::vault::aead_open(key, &nonce, AAD, ct, &tag)
}

/// Origin, name, generation and version of a snapshot file, reading no
/// more than its header (a version-1 file does not say its version).
fn read_header(path: &Path, key: Option<&[u8; 32]>) -> Option<(String, String, u64, u64)> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).ok()?;
    if &magic == MAGIC_V1 {
        let mut raw = Vec::new();
        f.read_to_end(&mut raw).ok()?;
        let mut r = Reader { raw: &raw, pos: 0 };
        return Some((r.string()?, r.string()?, 0, 1));
    }
    if &magic != MAGIC_V2 {
        return None;
    }
    let mut len = [0u8; 4];
    f.read_exact(&mut len).ok()?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 1 << 20 {
        return None;
    }
    let mut sealed = vec![0u8; len];
    f.read_exact(&mut sealed).ok()?;
    let header = open(key?, &sealed)?;
    let mut r = Reader { raw: &header, pos: 0 };
    Some((r.string()?, r.string()?, r.u64()?, r.u64()?))
}

/// Read a database: its snapshot, and the log records newer than it. A
/// torn record at the end of the log is cut off.
fn read_database(path: &Path, key: Option<&[u8; 32]>, want: &(String, String)) -> Option<Entry> {
    let raw = std::fs::read(path).ok()?;
    let (generation, snapshot) = if raw.starts_with(MAGIC_V1) {
        let mut r = Reader { raw: &raw[8..], pos: 0 };
        let (origin, name, json) = (r.string()?, r.string()?, r.string()?);
        let n = r.u32()?;
        let mut buffers = Vec::new();
        for _ in 0..n.min(MAX_PART_BUFFERS) {
            buffers.push(r.slice()?.to_vec());
        }
        if (origin, name) != *want {
            return None;
        }
        (0, (json, buffers))
    } else if raw.starts_with(MAGIC_V2) {
        let key = key?;
        let mut r = Reader { raw: &raw[8..], pos: 0 };
        let header = open(key, r.slice()?)?;
        let mut h = Reader { raw: &header, pos: 0 };
        if (h.string()?, h.string()?) != *want {
            return None;
        }
        let body = open(key, &raw[8 + r.pos..])?;
        decode_record(&body)?
    } else {
        return None;
    };
    let mut entry = Entry { generation, version: 0, bytes: part_bytes(&snapshot), snapshot, log: Vec::new() };
    let log_path = path.with_extension("log");
    if let (Ok(log), Some(key)) = (std::fs::read(&log_path), key) {
        let mut pos = 0;
        while pos + 4 <= log.len() {
            let n = u32::from_le_bytes([log[pos], log[pos + 1], log[pos + 2], log[pos + 3]]) as usize;
            let Some(sealed) = log.get(pos + 4..pos + 4 + n) else { break };
            let Some((g, part)) = open(key, sealed).and_then(|p| decode_record(&p)) else { break };
            pos += 4 + n;
            if g > entry.generation {
                entry.generation = g;
                entry.bytes += part_bytes(&part);
                entry.log.push(part);
            }
        }
        if pos < log.len()
            && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&log_path)
        {
            let _ = f.set_len(pos as u64);
        }
    }
    if entry.generation == 0 {
        // A version-1 snapshot: give it a generation of this session.
        entry.generation = seed_gen();
    }
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(json: &str, bufs: &[&[u8]]) -> Part {
        (json.to_string(), bufs.iter().map(|b| b.to_vec()).collect())
    }

    fn store(dir: Option<&Path>) -> Store {
        let mut s = Store { last_gen: seed_gen(), ..Store::default() };
        if let Some(d) = dir {
            s.enable(d);
        }
        s
    }

    /// A database survives a restart: snapshot and log come back in order,
    /// sealed on disk; a commit on an old generation is refused; a torn
    /// record at the end of the log is cut off; delete removes the files.
    #[test]
    fn databases_persist_with_snapshot_and_log() {
        let dir = std::env::temp_dir().join(format!("slop_idb_store_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = store(Some(&dir));
        let o = "https://notes.example";
        assert!(s.commit(o, "db", 5, part("{}", &[]), true, 1).is_none(), "a new database starts from generation 0");
        let g1 = s.commit(o, "db", 0, part("{\"snap\":\"secret-token\"}", &[b"\x01\x02"]), true, 1).unwrap();
        let g2 = s.commit(o, "db", g1, part("{\"d\":1}", &[]), false, 1).unwrap();
        assert!(s.commit(o, "db", g1, part("{\"d\":\"lost\"}", &[]), false, 1).is_none(), "a stale generation is refused");
        let g3 = s.commit(o, "db", g2, part("{\"d\":2}", &[b"xyz"]), false, 1).unwrap();
        assert!(g1 < g2 && g2 < g3);
        assert_eq!(s.get(o, "db", g3), Some((g3, vec![])));
        let path = file_path(&dir, o, "db");
        let snap = std::fs::read(&path).unwrap();
        assert!(snap.starts_with(MAGIC_V2));
        assert!(!snap.windows(12).any(|w| w == b"secret-token"), "the snapshot is sealed");

        // A record torn by a crash.
        let log_path = path.with_extension("log");
        let good_len = std::fs::metadata(&log_path).unwrap().len();
        let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[200, 0, 0, 0, 1, 2, 3]).unwrap();
        drop(f);

        // Restart.
        let mut s = store(Some(&dir));
        assert_eq!(s.list(o), vec![("db".to_string(), 1)]);
        assert!(s.list("https://other.example").is_empty());
        let (generation, parts) = s.get(o, "db", 0).unwrap();
        assert_eq!(generation, g3);
        assert_eq!(parts, vec![part("{\"snap\":\"secret-token\"}", &[b"\x01\x02"]), part("{\"d\":1}", &[]), part("{\"d\":2}", &[b"xyz"])]);
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), good_len, "the torn record is cut off");

        // Compaction: a snapshot empties the log.
        let g4 = s.commit(o, "db", g3, part("{\"all\":3}", &[]), true, 1).unwrap();
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), 0);
        let mut s = store(Some(&dir));
        assert_eq!(s.get(o, "db", 0), Some((g4, vec![part("{\"all\":3}", &[])])));

        // A version change commits over any generation.
        let g5 = s.commit(o, "db", u64::MAX, part("{\"v\":2}", &[]), true, 2).unwrap();
        assert!(g5 > g4);
        let s2 = store(Some(&dir));
        assert_eq!(s2.list(o), vec![("db".to_string(), 2)]);

        s.delete(o, "db");
        assert!(!path.exists() && !log_path.exists());
        assert!(s.get(o, "db", 0).is_none());
        let mut s = store(Some(&dir));
        assert!(s.list(o).is_empty());

        // Clearing removes everything.
        s.commit(o, "a", 0, part("{}", &[]), true, 1).unwrap();
        s.clear_all();
        assert!(s.list(o).is_empty());
        let s = store(Some(&dir));
        assert!(s.list(o).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A version-1 file (a plaintext snapshot) is still read.
    #[test]
    fn version_one_files_are_read() {
        let dir = std::env::temp_dir().join(format!("slop_idb_store_v1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = file_path(&dir, "https://old.example", "legacy");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut raw = MAGIC_V1.to_vec();
        put_str(&mut raw, b"https://old.example");
        put_str(&mut raw, b"legacy");
        put_str(&mut raw, b"{\"v\":1}");
        raw.extend_from_slice(&1u32.to_le_bytes());
        put_str(&mut raw, &[9, 9]);
        std::fs::write(&path, raw).unwrap();
        let mut s = store(Some(&dir));
        assert_eq!(s.list("https://old.example"), vec![("legacy".to_string(), 1)]);
        let (generation, parts) = s.get("https://old.example", "legacy", 0).unwrap();
        assert!(generation > 0);
        assert_eq!(parts, vec![part("{\"v\":1}", &[&[9, 9]])]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opaque origins are kept in memory only.
    #[test]
    fn opaque_origins_stay_in_memory() {
        let dir = std::env::temp_dir().join(format!("slop_idb_store_opaque_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = store(Some(&dir));
        s.commit("data://", "x", 0, part("{}", &[]), true, 1).unwrap();
        assert!(!file_path(&dir, "data://", "x").exists());
        assert!(s.get("data://", "x", 0).is_some());
        // Container-scoped opaque origin also stays in memory only.
        s.commit("container:work|data://", "x", 0, part("{}", &[]), true, 1).unwrap();
        assert!(!file_path(&dir, "container:work|data://", "x").exists());
        // Container-scoped https origin persists separately from default container.
        s.commit("https://mail.google.com", "db", 0, part("{\"box\":\"default\"}", &[]), true, 1).unwrap();
        s.commit("container:work|https://mail.google.com", "db", 0, part("{\"box\":\"work\"}", &[]), true, 1).unwrap();
        assert_ne!(
            file_path(&dir, "https://mail.google.com", "db"),
            file_path(&dir, "container:work|https://mail.google.com", "db")
        );
        assert_eq!(s.get("https://mail.google.com", "db", 0).unwrap().1[0].0, "{\"box\":\"default\"}");
        assert_eq!(s.get("container:work|https://mail.google.com", "db", 0).unwrap().1[0].0, "{\"box\":\"work\"}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
