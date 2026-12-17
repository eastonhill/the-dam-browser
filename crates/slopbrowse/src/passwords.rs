//! Encrypted local password manager backed by `slop_net::vault`
//! (RFC 8439 ChaCha20-Poly1305 AEAD with Windows DPAPI / OS-protected profile key).
//!
//! Credentials are strictly scoped to canonical origins (`https://...` or
//! loopback `http://127.0.0.1` / `http://localhost`) and are never written to
//! disk in plaintext.

use crate::profile;
use slop_url::Url;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_CREDENTIALS: usize = 2048;

/// One saved login entry for a specific canonical origin.
///
/// Implements [`Drop`] to overwrite the plaintext password bytes in memory
/// using volatile writes + a compiler fence so secrets are scrubbed on drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credential {
    pub origin: String,
    pub username: String,
    pub password: String,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Overwrite a `String`'s UTF-8 buffer with NUL bytes using volatile stores and
/// a compiler fence so dead-store elimination cannot elide scrubbing.
fn zeroize_string(s: &mut String) {
    // SAFETY: Writing `0u8` (`'\0'`, a valid 1-byte UTF-8 scalar) across the
    // existing initialized buffer preserves all `String` invariants.
    unsafe {
        let bytes = s.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    s.clear();
}

impl Drop for Credential {
    fn drop(&mut self) {
        zeroize_string(&mut self.password);
    }
}

/// Encrypted credential store persisted to `<profile>/passwords.tsv`.
#[derive(Default, Clone, Debug)]
pub struct PasswordStore {
    entries: Vec<Credential>,
    never: BTreeSet<String>,
    path: Option<PathBuf>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_path() -> Option<PathBuf> {
    profile::directory().map(|d| d.join("passwords.tsv"))
}

/// Only trustworthy origins (`https://`, or loopback `http://localhost` /
/// `http://127.0.0.1` / `http://[::1]`) may save or autofill passwords.
pub fn is_saveable_origin(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && slop_net::mixed::potentially_trustworthy(url)
}

/// Canonical origin key (`scheme://host[:port]`) for a saveable URL.
pub fn canonical_origin(url: &Url) -> Option<String> {
    if !is_saveable_origin(url) {
        return None;
    }
    let origin = url.origin();
    if origin.is_empty() || origin == "null" {
        return None;
    }
    Some(origin)
}

/// Validate a raw origin string (e.g. from IPC or `about:passwords` form).
pub fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed)
        .or_else(|_| Url::parse(&format!("https://{trimmed}")))
        .ok()?;
    canonical_origin(&parsed)
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

impl PasswordStore {
    /// Load the profile's encrypted password store (empty if none exists yet).
    pub fn load() -> Self {
        match default_path() {
            Some(p) => Self::load_from(p),
            None => Self::default(),
        }
    }

    /// Load an encrypted password store from a specific file path.
    pub fn load_from(path: PathBuf) -> Self {
        let mut store = Self { entries: Vec::new(), never: BTreeSet::new(), path: Some(path.clone()) };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return store;
        };
        // Passwords are only accepted from an authenticated `SLOPV1` vault.
        if !raw.starts_with(slop_net::vault::VAULT_HEADER) {
            return store;
        }
        let Some(mut plain) = slop_net::vault::open_for_file(&path, &raw) else {
            return store;
        };
        store.parse_tsv(&plain);
        zeroize_string(&mut plain);
        store
    }

    /// Persist the store encrypted via `slop_net::vault` (atomic write via `.tmp`).
    pub fn save(&self) {
        let Some(path) = self.path.as_deref() else { return };
        let _ = self.save_to(path);
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut plain = self.serialize_tsv();
        let sealed = slop_net::vault::seal_for_file(path, &plain);
        zeroize_string(&mut plain);
        let sealed = sealed?;
        let tmp = path.with_extension("tsv.tmp");
        std::fs::write(&tmp, sealed)?;
        #[cfg(windows)]
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path)
    }

    fn serialize_tsv(&self) -> String {
        let mut out = String::new();
        for c in &self.entries {
            out.push_str("C\t");
            out.push_str(&escape_field(&c.origin));
            out.push('\t');
            out.push_str(&escape_field(&c.username));
            out.push('\t');
            out.push_str(&escape_field(&c.password));
            out.push('\t');
            out.push_str(&c.created_at.to_string());
            out.push('\t');
            out.push_str(&c.updated_at.to_string());
            out.push('\n');
        }
        for origin in &self.never {
            out.push_str("N\t");
            out.push_str(&escape_field(origin));
            out.push('\n');
        }
        out
    }

    fn parse_tsv(&mut self, plain: &str) {
        for line in plain.lines() {
            let mut parts = line.split('\t');
            match parts.next() {
                Some("C") => {
                    let (Some(origin), Some(user), Some(pass)) = (parts.next(), parts.next(), parts.next()) else {
                        continue;
                    };
                    let origin = unescape_field(origin);
                    let username = unescape_field(user);
                    let password = unescape_field(pass);
                    if origin.is_empty() || password.is_empty() {
                        continue;
                    }
                    let created_at = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let updated_at = parts.next().and_then(|s| s.parse().ok()).unwrap_or(created_at);
                    self.entries.push(Credential { origin, username, password, created_at, updated_at });
                }
                Some("N") => {
                    if let Some(origin) = parts.next() {
                        let origin = unescape_field(origin);
                        if !origin.is_empty() {
                            self.never.insert(origin);
                        }
                    }
                }
                _ => {}
            }
        }
        self.entries.truncate(MAX_CREDENTIALS);
    }

    /// All saved credentials, sorted by origin then username.
    pub fn all(&self) -> Vec<&Credential> {
        let mut list: Vec<&Credential> = self.entries.iter().collect();
        list.sort_by(|a, b| a.origin.cmp(&b.origin).then(a.username.cmp(&b.username)));
        list
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Saved credentials matching `origin` exactly, most recently updated first.
    pub fn for_origin(&self, origin: &str) -> Vec<&Credential> {
        let mut hits: Vec<&Credential> = self.entries.iter().filter(|c| c.origin == origin).collect();
        hits.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.username.cmp(&b.username)));
        hits
    }

    pub fn has_exact(&self, origin: &str, username: &str, password: &str) -> bool {
        self.entries
            .iter()
            .any(|c| c.origin == origin && c.username == username && c.password == password)
    }

    pub fn has_username(&self, origin: &str, username: &str) -> bool {
        self.entries.iter().any(|c| c.origin == origin && c.username == username)
    }

    /// Insert or update a credential for `(origin, username)`. Returns `true`
    /// if the store changed.
    pub fn save_credential(&mut self, origin: &str, username: &str, password: &str) -> bool {
        let Some(origin) = normalize_origin(origin) else { return false };
        if password.is_empty() {
            return false;
        }
        let username = username.trim().to_string();
        let now = now_secs();
        self.never.remove(&origin);
        if let Some(existing) = self.entries.iter_mut().find(|c| c.origin == origin && c.username == username) {
            if existing.password == password {
                return false;
            }
            zeroize_string(&mut existing.password);
            existing.password = password.to_string();
            existing.updated_at = now;
        } else {
            if self.entries.len() >= MAX_CREDENTIALS {
                self.entries.remove(0);
            }
            self.entries.push(Credential {
                origin,
                username,
                password: password.to_string(),
                created_at: now,
                updated_at: now,
            });
        }
        self.save();
        true
    }

    /// Remove a credential by `(origin, username)`.
    pub fn remove(&mut self, origin: &str, username: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|c| !(c.origin == origin && c.username == username));
        let removed = self.entries.len() != before;
        if removed {
            self.save();
        }
        removed
    }

    /// Remove a credential by its index in `self.all()`.
    pub fn remove_sorted_index(&mut self, idx: usize) -> bool {
        let target = self
            .all()
            .get(idx)
            .map(|c| (c.origin.clone(), c.username.clone()));
        let Some((origin, username)) = target else { return false };
        self.remove(&origin, &username)
    }

    pub fn is_never(&self, origin: &str) -> bool {
        self.never.contains(origin)
    }

    pub fn add_never(&mut self, origin: &str) -> bool {
        let Some(origin) = normalize_origin(origin) else { return false };
        let inserted = self.never.insert(origin);
        if inserted {
            self.save();
        }
        inserted
    }

    pub fn remove_never(&mut self, origin: &str) -> bool {
        let removed = self.never.remove(origin);
        if removed {
            self.save();
        }
        removed
    }

    pub fn never_origins(&self) -> Vec<&str> {
        self.never.iter().map(String::as_str).collect()
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.never.clear();
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_store_encrypts_at_rest_round_trips_and_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!("slop-passwords-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("passwords.tsv");

        let mut store = PasswordStore::load_from(path.clone());
        assert!(store.save_credential("https://example.com/login", "alice@example.com", "S3cr3t\tPass!"));
        assert!(store.save_credential("http://127.0.0.1:8080/auth", "bob", "local-pass"));
        // Non-loopback insecure http:// must be rejected.
        assert!(!store.save_credential("http://insecure.example/login", "eve", "bad"));
        assert!(store.add_never("https://never.example/signin"));

        let on_disk = std::fs::read_to_string(&path).expect("vault file written");
        assert!(on_disk.starts_with(slop_net::vault::VAULT_HEADER));
        assert!(!on_disk.contains("S3cr3t"), "plaintext password must never appear on disk");
        assert!(!on_disk.contains("alice@example.com"), "username must be encrypted on disk");

        let reloaded = PasswordStore::load_from(path.clone());
        assert_eq!(reloaded.len(), 2);
        let hits = reloaded.for_origin("https://example.com");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].username, "alice@example.com");
        assert_eq!(hits[0].password, "S3cr3t\tPass!");
        assert!(reloaded.is_never("https://never.example"));
        assert!(reloaded.has_exact("http://127.0.0.1:8080", "bob", "local-pass"));

        // Updating an existing user overwrites password in place.
        let mut updated = reloaded;
        assert!(updated.has_username("https://example.com", "alice@example.com"));
        assert!(updated.save_credential("https://example.com", "alice@example.com", "NewPass99"));
        assert_eq!(updated.len(), 2);
        assert_eq!(updated.for_origin("https://example.com")[0].password, "NewPass99");

        // Plaintext file without SLOPV1 header must not be trusted.
        std::fs::write(&path, "C\thttps://evil.test\tu\tp\t0\t0\n").unwrap();
        let refused = PasswordStore::load_from(path.clone());
        assert_eq!(refused.len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credential_zeroizes_password_buffer_on_drop() {
        let mut s = String::from("SuperSecretGooglePassword!42");
        let len = s.len();
        zeroize_string(&mut s);
        assert!(s.is_empty());
        // Check backing capacity bytes were scrubbed to 0 before clear().
        // SAFETY: `s` has capacity >= `len`; inspect the written prefix before freeing.
        unsafe {
            let ptr = s.as_ptr();
            for i in 0..len {
                assert_eq!(std::ptr::read_volatile(ptr.add(i)), 0, "byte {i} was not zeroized");
            }
        }
        // Verify Credential's Drop runs cleanly without panicking.
        let cred = Credential {
            origin: "https://accounts.google.com".into(),
            username: "user@gmail.com".into(),
            password: "AnotherSecretPassword!99".into(),
            created_at: 1,
            updated_at: 1,
        };
        drop(cred);
    }
}
