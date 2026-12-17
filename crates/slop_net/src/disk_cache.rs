//! Persistent on-disk HTTP cache backing `cache::Cache` (RFC 9111).
//!
//! Design goals:
//! - **Zero startup body I/O**: `DiskCache::open` only scans file sizes/mtimes (and the
//!   optional tiny `No-Vary-Search` index), reading response bodies lazily on RAM cache miss.
//! - **Zero network-thread stall**: writes, updates, evictions, and clears run asynchronously
//!   on a single dedicated writer thread (`slop-disk-cache`) using `Arc<Vec<u8>>` body sharing.
//!   Dropping `DiskCache` (or calling `flush()`) drains all queued writes cleanly before exit.
//! - **Crash-safe & collision-proof**: each cache key (`"{partition}\0{url}"`) is stored in
//!   `<dir>/<hex0>/<32-hex-hash>.scache` with full exact-key verification, a 64-bit integrity
//!   checksum, and atomic temp-file + rename replacement.
//! - **Bounded disk usage**: LRU eviction enforces `max_bytes` (default 256 MiB) with 10 %
//!   hysteresis and skips individual entries larger than `max_bytes / 8`.

use crate::cache::Entry;
use crate::http::Headers;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default on-disk HTTP cache budget (256 MiB).
pub const DEFAULT_DISK_CACHE_SIZE: usize = 256 * 1024 * 1024;

const MAGIC: &[u8; 9] = b"SLPCACHE\x01";
const WRITE_QUEUE_CAP: usize = 256;
const MAX_ENTRY_BYTES_CAP: usize = 16 * 1024 * 1024;
const NVS_INDEX_FILE: &str = "nvs.tsv";

/// Whether `SLOP_DISK_CACHE` allows on-disk HTTP caching (enabled by default; `0`/`off` disables).
pub(crate) fn env_disk_cache_enabled() -> bool {
    std::env::var("SLOP_DISK_CACHE").map_or(true, |v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

fn debug_cache() -> bool {
    std::env::var_os("SLOP_DEBUG_CACHE").is_some()
}

/// Deterministic 128-bit hash (two independent 64-bit FNV-1a/SplitMix64 streams) -> 32 hex chars.
/// Collision safety is additionally guaranteed by storing and checking the exact key in every file.
pub(crate) fn key_hash_hex(key: &str) -> String {
    let h1 = fnv1a_64(key.as_bytes(), 0xcbf2_9ce4_8422_2325, 0x0000_0100_0000_01b3);
    let h2 = fnv1a_64(key.as_bytes(), 0x8422_2325_cbf2_9ce4, 0x0000_0100_0000_01c5);
    format!("{:016x}{:016x}", mix64(h1), mix64(h2 ^ (key.len() as u64)))
}

fn fnv1a_64(data: &[u8], offset: u64, prime: u64) -> u64 {
    let mut h = offset;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(prime);
    }
    h
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn checksum64(data: &[u8]) -> u64 {
    mix64(fnv1a_64(data, 0xcbf2_9ce4_8422_2325, 0x0000_0100_0000_01b3) ^ (data.len() as u64))
}

fn entry_path(root: &Path, hash_hex: &str) -> PathBuf {
    let bucket = &hash_hex[..1];
    root.join(bucket).join(format!("{hash_hex}.scache"))
}

/// Encode `key` and all its `Vary` variants into the versioned binary `.scache` format.
fn encode_record(key: &str, variants: &[Entry]) -> Vec<u8> {
    let est_body: usize = variants.iter().map(|e| e.body.len() + 512).sum();
    let mut buf = Vec::with_capacity(64 + key.len() + est_body);
    buf.extend_from_slice(MAGIC);
    put_bytes(&mut buf, key.as_bytes());
    put_u16(&mut buf, variants.len().min(u16::MAX as usize) as u16);

    for entry in variants.iter().take(u16::MAX as usize) {
        put_u16(&mut buf, entry.status);
        put_i64(&mut buf, entry.request_time());
        put_i64(&mut buf, entry.response_time());
        put_bytes(&mut buf, entry.reason.as_bytes());

        let hdrs: Vec<(&str, &str)> = entry.headers.iter().collect();
        put_u32(&mut buf, hdrs.len() as u32);
        for (n, v) in hdrs {
            put_bytes(&mut buf, n.as_bytes());
            put_bytes(&mut buf, v.as_bytes());
        }

        let vary = entry.vary_fields();
        put_u16(&mut buf, vary.len().min(u16::MAX as usize) as u16);
        for (name, val) in vary.iter().take(u16::MAX as usize) {
            put_bytes(&mut buf, name.as_bytes());
            match val {
                Some(v) => {
                    buf.push(1);
                    put_bytes(&mut buf, v.as_bytes());
                }
                None => buf.push(0),
            }
        }

        put_u64(&mut buf, entry.body.len() as u64);
        buf.extend_from_slice(&entry.body);
    }

    let csum = checksum64(&buf);
    buf.extend_from_slice(&csum.to_le_bytes());
    buf
}

/// Decode and validate a `.scache` binary record, verifying checksum and exact `expected_key`.
fn decode_record(raw: &[u8], expected_key: &str) -> Option<Vec<Entry>> {
    if raw.len() < MAGIC.len() + 8 {
        return None;
    }
    let (payload, tail) = raw.split_at(raw.len() - 8);
    let stored_csum = u64::from_le_bytes(tail.try_into().ok()?);
    if checksum64(payload) != stored_csum {
        return None;
    }
    if !payload.starts_with(MAGIC) {
        return None;
    }
    let mut pos = MAGIC.len();
    let key_bytes = get_bytes(payload, &mut pos)?;
    if key_bytes != expected_key.as_bytes() {
        return None;
    }
    let count = get_u16(payload, &mut pos)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let status = get_u16(payload, &mut pos)?;
        let request_time = get_i64(payload, &mut pos)?;
        let response_time = get_i64(payload, &mut pos)?;
        let reason = String::from_utf8(get_bytes(payload, &mut pos)?.to_vec()).ok()?;

        let hdr_count = get_u32(payload, &mut pos)? as usize;
        if hdr_count > 1024 {
            return None;
        }
        let mut headers = Headers::new();
        for _ in 0..hdr_count {
            let n = String::from_utf8(get_bytes(payload, &mut pos)?.to_vec()).ok()?;
            let v = String::from_utf8(get_bytes(payload, &mut pos)?.to_vec()).ok()?;
            headers.push(n, v);
        }

        let vary_count = get_u16(payload, &mut pos)? as usize;
        if vary_count > 128 {
            return None;
        }
        let mut vary = Vec::with_capacity(vary_count);
        for _ in 0..vary_count {
            let n = String::from_utf8(get_bytes(payload, &mut pos)?.to_vec()).ok()?;
            let has = *payload.get(pos)?;
            pos += 1;
            let val = if has == 1 {
                Some(String::from_utf8(get_bytes(payload, &mut pos)?.to_vec()).ok()?)
            } else if has == 0 {
                None
            } else {
                return None;
            };
            vary.push((n, val));
        }

        let body_len = usize::try_from(get_u64(payload, &mut pos)?).ok()?;
        let body_end = pos.checked_add(body_len)?;
        if body_end > payload.len() {
            return None;
        }
        let body = payload[pos..body_end].to_vec();
        pos = body_end;

        out.push(Entry::from_parts(
            status,
            reason,
            headers,
            body,
            vary,
            request_time,
            response_time,
        ));
    }
    if pos != payload.len() {
        return None;
    }
    Some(out)
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn get_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let end = pos.checked_add(2)?;
    let v = u16::from_le_bytes(buf.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(v)
}
fn get_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let end = pos.checked_add(4)?;
    let v = u32::from_le_bytes(buf.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(v)
}
fn get_u64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let end = pos.checked_add(8)?;
    let v = u64::from_le_bytes(buf.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(v)
}
fn get_i64(buf: &[u8], pos: &mut usize) -> Option<i64> {
    let end = pos.checked_add(8)?;
    let v = i64::from_le_bytes(buf.get(*pos..end)?.try_into().ok()?);
    *pos = end;
    Some(v)
}
fn get_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = get_u32(buf, pos)? as usize;
    let end = pos.checked_add(len)?;
    let s = buf.get(*pos..end)?;
    *pos = end;
    Some(s)
}

enum DiskOp {
    Write {
        hash: String,
        key: String,
        variants: Vec<Entry>,
    },
    Touch {
        hash: String,
    },
    Remove {
        hash: String,
        key: String,
    },
    Clear,
    #[cfg(test)]
    Flush(mpsc::SyncSender<()>),
    Shutdown,
}

/// Persistent on-disk HTTP cache handle owned by `cache::Cache`.
pub(crate) struct DiskCache {
    root: PathBuf,
    max_entry_bytes: usize,
    tx: Option<mpsc::SyncSender<DiskOp>>,
    worker: Option<JoinHandle<()>>,
    /// Secondary index of `base_key -> Vec<full_key>` for on-disk `No-Vary-Search` entries.
    nvs_keys: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl DiskCache {
    /// Open or create a persistent HTTP cache directory with budget `max_bytes`.
    pub(crate) fn open(root: PathBuf, max_bytes: usize) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        let max_bytes = max_bytes.max(1024 * 1024);
        let max_entry_bytes = (max_bytes / 8).min(MAX_ENTRY_BYTES_CAP).max(256 * 1024);

        let nvs_map = load_nvs_index(&root);
        let nvs_keys = Arc::new(Mutex::new(nvs_map));

        let (tx, rx) = mpsc::sync_channel::<DiskOp>(WRITE_QUEUE_CAP);
        let w_root = root.clone();
        let w_nvs = nvs_keys.clone();
        let worker = thread::Builder::new()
            .name("slop-disk-cache".into())
            .spawn(move || run_writer(w_root, max_bytes as u64, rx, w_nvs))?;

        Ok(Self {
            root,
            max_entry_bytes,
            tx: Some(tx),
            worker: Some(worker),
            nvs_keys,
        })
    }

    /// Lazily read a single cache key's variants from disk on a RAM cache miss.
    pub(crate) fn load(&self, key: &str) -> Option<Vec<Entry>> {
        let hash = key_hash_hex(key);
        let path = entry_path(&self.root, &hash);
        let raw = fs::read(&path).ok()?;
        match decode_record(&raw, key) {
            Some(variants) => {
                if let Some(ref tx) = self.tx {
                    let _ = tx.try_send(DiskOp::Touch { hash });
                }
                if debug_cache() {
                    eprintln!("[disk-cache] HIT ({} bytes, {} variants) {}", raw.len(), variants.len(), sanitize_key(key));
                }
                Some(variants)
            }
            None => {
                // Corrupt or stale collision file: delete asynchronously.
                if let Some(ref tx) = self.tx {
                    let _ = tx.try_send(DiskOp::Remove {
                        hash,
                        key: key.to_string(),
                    });
                }
                None
            }
        }
    }

    /// Return any on-disk full cache keys sharing `base_key` that have `No-Vary-Search`.
    pub(crate) fn nvs_candidates(&self, base_key: &str) -> Vec<String> {
        self.nvs_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(base_key)
            .cloned()
            .unwrap_or_default()
    }

    /// Enqueue an asynchronous write for `key` and its variants (zero-copy for `Arc<Vec<u8>>` bodies).
    pub(crate) fn store(&self, key: &str, variants: &[Entry]) {
        if variants.is_empty() {
            self.remove(key);
            return;
        }
        let total_body: usize = variants.iter().map(|e| e.body.len()).sum();
        if total_body > self.max_entry_bytes {
            return;
        }
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(DiskOp::Write {
                hash: key_hash_hex(key),
                key: key.to_string(),
                variants: variants.to_vec(),
            });
        }
    }

    /// Enqueue an asynchronous deletion of `key` from disk.
    pub(crate) fn remove(&self, key: &str) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(DiskOp::Remove {
                hash: key_hash_hex(key),
                key: key.to_string(),
            });
        }
    }

    /// Enqueue an asynchronous purge of all cached files on disk.
    pub(crate) fn clear(&self) {
        self.nvs_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(ref tx) = self.tx {
            let _ = tx.send(DiskOp::Clear);
        }
    }

    /// Wait until all previously queued disk writes/deletes have completed on disk.
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        if let Some(ref tx) = self.tx {
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            if tx.send(DiskOp::Flush(done_tx)).is_ok() {
                let _ = done_rx.recv();
            }
        }
    }
}

impl Drop for DiskCache {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(DiskOp::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct DiskMeta {
    size: u64,
    last_used: u64,
}

fn run_writer(
    root: PathBuf,
    max_bytes: u64,
    rx: mpsc::Receiver<DiskOp>,
    nvs_keys: Arc<Mutex<HashMap<String, Vec<String>>>>,
) {
    let (mut files, mut total_bytes, mut seq) = scan_existing(&root);
    let mut nvs_dirty = false;
    let mut tmp_counter: u64 = 0;

    // Enforce budget on startup in case max_bytes was reduced.
    evict_disk(&root, &mut files, &mut total_bytes, max_bytes);

    while let Ok(op) = rx.recv() {
        match op {
            DiskOp::Write {
                hash,
                key,
                variants,
            } => {
                let has_nvs = variants.iter().any(|e| e.has_no_vary_search());
                let encoded = encode_record(&key, &variants);
                let path = entry_path(&root, &hash);
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                tmp_counter += 1;
                let tmp = path.with_extension(format!("tmp.{tmp_counter}"));
                let wrote = fs::File::create(&tmp)
                    .and_then(|mut f| f.write_all(&encoded))
                    .is_ok();
                if wrote && fs::rename(&tmp, &path).is_ok() {
                    let new_size = encoded.len() as u64;
                    if let Some(old) = files.get(&hash) {
                        total_bytes = total_bytes.saturating_sub(old.size);
                    }
                    seq += 1;
                    files.insert(
                        hash,
                        DiskMeta {
                            size: new_size,
                            last_used: seq,
                        },
                    );
                    total_bytes += new_size;
                    if update_nvs_map(&nvs_keys, &key, has_nvs) {
                        nvs_dirty = true;
                    }
                    evict_disk(&root, &mut files, &mut total_bytes, max_bytes);
                } else {
                    let _ = fs::remove_file(&tmp);
                }
            }
            DiskOp::Touch { hash } => {
                if let Some(meta) = files.get_mut(&hash) {
                    seq += 1;
                    meta.last_used = seq;
                }
            }
            DiskOp::Remove { hash, key } => {
                let path = entry_path(&root, &hash);
                let _ = fs::remove_file(&path);
                if let Some(old) = files.remove(&hash) {
                    total_bytes = total_bytes.saturating_sub(old.size);
                }
                if update_nvs_map(&nvs_keys, &key, false) {
                    nvs_dirty = true;
                }
            }
            DiskOp::Clear => {
                for hash in files.keys() {
                    let _ = fs::remove_file(entry_path(&root, hash));
                }
                files.clear();
                total_bytes = 0;
                nvs_keys.lock().unwrap_or_else(|e| e.into_inner()).clear();
                let _ = fs::remove_file(root.join(NVS_INDEX_FILE));
                nvs_dirty = false;
            }
            #[cfg(test)]
            DiskOp::Flush(done) => {
                if nvs_dirty {
                    save_nvs_index(&root, &nvs_keys);
                    nvs_dirty = false;
                }
                let _ = done.send(());
            }
            DiskOp::Shutdown => {
                if nvs_dirty {
                    save_nvs_index(&root, &nvs_keys);
                }
                break;
            }
        }
    }
}

fn scan_existing(root: &Path) -> (HashMap<String, DiskMeta>, u64, u64) {
    let mut files = HashMap::new();
    let mut total_bytes = 0u64;
    let mut max_seq = 0u64;

    for bucket_idx in 0..16 {
        let bucket = format!("{bucket_idx:x}");
        let dir = root.join(bucket);
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.contains(".tmp.") {
                // Clean up orphaned temp files from any prior crash.
                let _ = fs::remove_file(&path);
                continue;
            }
            let Some(hash) = name.strip_suffix(".scache") else {
                continue;
            };
            let Ok(meta) = entry.metadata() else { continue };
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            max_seq = max_seq.max(mtime);
            total_bytes += size;
            files.insert(
                hash.to_string(),
                DiskMeta {
                    size,
                    last_used: mtime,
                },
            );
        }
    }
    let now_seq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(max_seq + 1, |d| d.as_secs().max(max_seq + 1));
    (files, total_bytes, now_seq)
}

fn evict_disk(
    root: &Path,
    files: &mut HashMap<String, DiskMeta>,
    total_bytes: &mut u64,
    max_bytes: u64,
) {
    if *total_bytes <= max_bytes {
        return;
    }
    let target = max_bytes * 9 / 10;
    let mut ordered: Vec<(String, u64, u64)> = files
        .iter()
        .map(|(h, m)| (h.clone(), m.last_used, m.size))
        .collect();
    ordered.sort_by_key(|(_, used, _)| *used);

    for (hash, _, size) in ordered {
        if *total_bytes <= target {
            break;
        }
        let _ = fs::remove_file(entry_path(root, &hash));
        files.remove(&hash);
        *total_bytes = total_bytes.saturating_sub(size);
    }
}

fn split_base(key: &str) -> &str {
    key.split_once('?').map_or(key, |(b, _)| b)
}

fn update_nvs_map(
    map: &Arc<Mutex<HashMap<String, Vec<String>>>>,
    key: &str,
    has_nvs: bool,
) -> bool {
    let base = split_base(key);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if has_nvs {
        let list = guard.entry(base.to_string()).or_default();
        if !list.iter().any(|k| k == key) {
            list.push(key.to_string());
            return true;
        }
        false
    } else if let Some(list) = guard.get_mut(base) {
        let before = list.len();
        list.retain(|k| k != key);
        let removed = list.len() != before;
        if list.is_empty() {
            guard.remove(base);
        }
        removed
    } else {
        false
    }
}

fn load_nvs_index(root: &Path) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(raw) = fs::read_to_string(root.join(NVS_INDEX_FILE)) else {
        return map;
    };
    for line in raw.lines() {
        let Some((base, full)) = line.split_once('\t') else {
            continue;
        };
        if !base.is_empty() && !full.is_empty() {
            let list = map.entry(base.to_string()).or_default();
            if !list.iter().any(|k| k == full) {
                list.push(full.to_string());
            }
        }
    }
    map
}

fn save_nvs_index(root: &Path, map: &Arc<Mutex<HashMap<String, Vec<String>>>>) {
    let guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = String::new();
    for (base, list) in guard.iter() {
        for full in list {
            if !base.contains('\n') && !full.contains('\n') && !base.contains('\t') && !full.contains('\t') {
                out.push_str(base);
                out.push('\t');
                out.push_str(full);
                out.push('\n');
            }
        }
    }
    drop(guard);
    let path = root.join(NVS_INDEX_FILE);
    let tmp = root.join("nvs.tsv.tmp");
    if fs::write(&tmp, out).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn sanitize_key(key: &str) -> String {
    key.replace('\0', " | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "slop-disk-cache-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn make_entry(status: u16, headers_kv: &[(&str, &str)], body: &[u8]) -> Entry {
        let mut h = Headers::new();
        for &(k, v) in headers_kv {
            h.push(k, v);
        }
        Entry::new(status, "OK", &h, body.to_vec(), &Headers::new(), 1_700_000_000, 1_700_000_001)
            .expect("cacheable entry")
    }

    #[test]
    fn disk_cache_roundtrip_and_restart_persistence() {
        let dir = temp_dir("roundtrip");
        let key = "https://youtube.com\0https://www.youtube.com/s/player/base.js";
        let payload: Vec<u8> = (0..128_000).map(|i| (i % 251) as u8).collect();
        let entry = make_entry(
            200,
            &[
                ("Cache-Control", "public, max-age=86400, immutable"),
                ("ETag", "\"abc123\""),
                ("Content-Type", "application/javascript"),
            ],
            &payload,
        );

        {
            let dc = DiskCache::open(dir.clone(), 16 * 1024 * 1024).unwrap();
            dc.store(key, &[entry]);
            dc.flush();
        }

        // Reopen in a fresh DiskCache (simulates browser restart).
        let dc2 = DiskCache::open(dir.clone(), 16 * 1024 * 1024).unwrap();
        let loaded = dc2.load(key).expect("disk cache hit after restart");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].status, 200);
        assert_eq!(loaded[0].headers.get("etag"), Some("\"abc123\""));
        assert_eq!(&*loaded[0].body, &payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_cache_detects_corruption_and_evicts_lru() {
        let dir = temp_dir("evict");
        let dc = DiskCache::open(dir.clone(), 1024 * 1024).unwrap(); // 1 MiB budget, max entry 256 KiB
        // Write 8 entries of 180 KiB each (~1.44 MiB > 1 MiB) -> oldest should be evicted!
        let big = vec![0x42u8; 180 * 1024];
        for i in 0..8 {
            let k = format!("https://example.com\0https://example.com/asset-{i}.js");
            let e = make_entry(200, &[("Cache-Control", "max-age=3600")], &big);
            dc.store(&k, &[e]);
        }
        dc.flush();

        // Oldest entry (0) must be evicted; newest entry (7) must remain.
        assert!(dc.load("https://example.com\0https://example.com/asset-0.js").is_none());
        assert!(dc.load("https://example.com\0https://example.com/asset-7.js").is_some());

        // Corrupt asset-7 on disk and verify checksum catches it cleanly!
        let h7 = key_hash_hex("https://example.com\0https://example.com/asset-7.js");
        let p7 = entry_path(&dir, &h7);
        let mut bytes = fs::read(&p7).unwrap();
        bytes[40] ^= 0xFF;
        fs::write(&p7, bytes).unwrap();
        assert!(dc.load("https://example.com\0https://example.com/asset-7.js").is_none());

        drop(dc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_persists_vary_nvs_and_clear_across_restarts() {
        let dir = temp_dir("cache-e2e");

        // Session 1: store regular entry, two Vary variants, and a No-Vary-Search entry.
        {
            let mut c = crate::cache::Cache::new(4 * 1024 * 1024);
            c.set_disk(DiskCache::open(dir.clone(), 16 * 1024 * 1024).unwrap());

            let mut req_en = Headers::new();
            req_en.push("Accept-Language", "en");
            let mut req_sv = Headers::new();
            req_sv.push("Accept-Language", "sv");

            let mut resp_vary = Headers::new();
            resp_vary.push("Cache-Control", "max-age=3600");
            resp_vary.push("Vary", "Accept-Language");
            let e_en = Entry::new(200, "OK", &resp_vary, b"hello".to_vec(), &req_en, 1_700_000_000, 1_700_000_000).unwrap();
            let e_sv = Entry::new(200, "OK", &resp_vary, b"hej".to_vec(), &req_sv, 1_700_000_000, 1_700_000_000).unwrap();
            c.store("https://s\0https://s/page", e_en, &req_en);
            c.store("https://s\0https://s/page", e_sv, &req_sv);

            let mut resp_nvs = Headers::new();
            resp_nvs.push("Cache-Control", "max-age=3600");
            resp_nvs.push("No-Vary-Search", "params=(\"utm\")");
            let e_nvs = Entry::new(200, "OK", &resp_nvs, b"nvs-body".to_vec(), &Headers::new(), 1_700_000_000, 1_700_000_000).unwrap();
            c.store("https://s\0https://s/item?id=7&utm=aaa", e_nvs, &Headers::new());
            c.flush_disk();
        }

        // Session 2: fresh empty RAM Cache backed by the same disk directory.
        {
            let mut c2 = crate::cache::Cache::new(4 * 1024 * 1024);
            c2.set_disk(DiskCache::open(dir.clone(), 16 * 1024 * 1024).unwrap());

            let mut req_en = Headers::new();
            req_en.push("Accept-Language", "en");
            let mut req_sv = Headers::new();
            req_sv.push("Accept-Language", "sv");

            let hit_en = c2.lookup("https://s\0https://s/page", &req_en).expect("en hit");
            let hit_sv = c2.lookup("https://s\0https://s/page", &req_sv).expect("sv hit");
            assert_eq!(&*hit_en.body, b"hello");
            assert_eq!(&*hit_sv.body, b"hej");

            // No-Vary-Search query-normalized hit from disk!
            let hit_nvs = c2
                .lookup("https://s\0https://s/item?id=7&utm=bbb", &Headers::new())
                .expect("nvs disk hit");
            assert_eq!(&*hit_nvs.body, b"nvs-body");

            // Clear must purge both RAM and disk.
            c2.clear();
            c2.flush_disk();
        }

        // Session 3: cleared cache must miss.
        {
            let mut c3 = crate::cache::Cache::new(4 * 1024 * 1024);
            c3.set_disk(DiskCache::open(dir.clone(), 16 * 1024 * 1024).unwrap());
            let mut req_en = Headers::new();
            req_en.push("Accept-Language", "en");
            assert!(c3.lookup("https://s\0https://s/page", &req_en).is_none());
            assert!(c3.lookup("https://s\0https://s/item?id=7&utm=bbb", &Headers::new()).is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_serves_cached_response_after_restart_without_network() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = temp_dir("client-http");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();

        let srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let body = b"console.log('cached-across-restarts');";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let url = slop_url::Url::parse(&format!("http://{addr}/app.js")).unwrap();

        // Launch 1: fetches over HTTP and persists to disk cache.
        {
            let c1 = crate::Client::new().with_disk_cache(&dir, 16 * 1024 * 1024);
            let r1 = c1.get(&url).expect("1st GET");
            assert_eq!(r1.status, 200);
            assert_eq!(r1.body, b"console.log('cached-across-restarts');");
            assert_eq!(c1.stats().cached, 0);
        }
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Launch 2: server is GONE — fresh Client MUST serve straight from disk cache!
        {
            let c2 = crate::Client::new().with_disk_cache(&dir, 16 * 1024 * 1024);
            let r2 = c2.get(&url).expect("2nd GET served from disk cache");
            assert_eq!(r2.status, 200);
            assert_eq!(r2.body, b"console.log('cached-across-restarts');");
            assert_eq!(c2.stats().cached, 1);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
