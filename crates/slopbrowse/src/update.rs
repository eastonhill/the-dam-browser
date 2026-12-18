//! Passive, privacy-respecting release check against GitHub Releases for
//! The Dam Browser (`eastonhill/the-dam-browser`).
//!
//! Runs at most once every 24 hours on a background thread after window
//! startup (never in headless/CLI modes or tests), with a dedicated cookie-free
//! `slop_net::Client`. Can be turned off in `about:settings` or via
//! `SLOP_NO_UPDATE_CHECK=1`. Set `SLOP_FAKE_UPDATE=v0.2.0` to preview the UI
//! offline without making any network request.

use crate::profile;
use slop_net::{Client, RequestOptions};
use slop_url::Url;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RELEASES_API: &str = "https://api.github.com/repos/eastonhill/the-dam-browser/releases?per_page=5";
const RELEASES_URL_PREFIX: &str = "https://github.com/eastonhill/the-dam-browser/releases/";
const RELEASES_FALLBACK_URL: &str = "https://github.com/eastonhill/the-dam-browser/releases";
const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
const STARTUP_DELAY: Duration = Duration::from_secs(4);
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Information about a newer release available on GitHub Releases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Git tag, e.g. `v0.2.0` or `v0.1.0-preview.2`.
    pub tag: String,
    /// Verified GitHub Releases URL for this tag.
    pub url: String,
    /// Human-readable release title (falls back to `tag`).
    pub name: String,
}

/// Return a synthetic release if `SLOP_FAKE_UPDATE=<tag>` is set (for UI
/// verification without hitting the network).
pub fn fake_release_from_env() -> Option<ReleaseInfo> {
    let tag = std::env::var("SLOP_FAKE_UPDATE").ok()?.trim().to_string();
    if tag.is_empty() {
        return None;
    }
    Some(ReleaseInfo {
        name: format!("The Dam Browser {tag}"),
        url: format!("{RELEASES_URL_PREFIX}tag/{tag}"),
        tag,
    })
}

/// Start a passive background check if enabled. Calls `on_update` at most once
/// when a newer release than the running build is found.
pub fn check_in_background<F>(enabled: bool, on_update: F)
where
    F: FnOnce(ReleaseInfo) + Send + 'static,
{
    if cfg!(test) || !enabled || std::env::var_os("SLOP_NO_UPDATE_CHECK").is_some_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    if let Some(fake) = fake_release_from_env() {
        on_update(fake);
        return;
    }
    std::thread::Builder::new()
        .name("update-check".into())
        .spawn(move || {
            let now = unix_now();
            if let Some(cached) = load_cache() {
                if now.saturating_sub(cached.checked_at) < CHECK_INTERVAL_SECS {
                    if let Some(rel) = cached.release {
                        if is_newer_than_current(&rel.tag) {
                            on_update(rel);
                        }
                    }
                    return;
                }
            }
            std::thread::sleep(STARTUP_DELAY);
            match fetch_latest_release() {
                Ok(found) => {
                    save_cache(unix_now(), found.as_ref());
                    if let Some(rel) = found {
                        if is_newer_than_current(&rel.tag) {
                            on_update(rel);
                        }
                    }
                }
                Err(_) => {
                    // Network error or private repo (404): stay silent and retry next launch.
                }
            }
        })
        .ok();
}

/// Current version string built into this binary (`SLOP_BUILD_VERSION` from
/// `build.rs` — which prefers `SLOP_RELEASE_VERSION` / `SLOP_RELEASE_TAG` —
/// falling back to `CARGO_PKG_VERSION`).
pub fn current_version_tag() -> &'static str {
    option_env!("SLOP_BUILD_VERSION")
        .filter(|s| !s.is_empty())
        .or_else(|| option_env!("SLOP_RELEASE_VERSION").filter(|s| !s.is_empty()))
        .or_else(|| option_env!("SLOP_RELEASE_TAG").filter(|s| !s.is_empty()))
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// True if `remote_tag` represents a newer release than this running build.
pub fn is_newer_than_current(remote_tag: &str) -> bool {
    is_newer_release(remote_tag, current_version_tag())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    if s.is_empty() {
        return None;
    }
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, (!p.is_empty()).then(|| p.to_ascii_lowercase())),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    Some(SemVer { major, minor, patch, pre })
}

fn compare_pre(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(sa), Some(sb)) => {
                let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => sa.cmp(sb),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// SemVer comparison: returns `true` iff `remote` is strictly newer than `current`.
/// Stable (`0.1.0`) is newer than prerelease (`0.1.0-preview`), and numeric
/// prerelease suffixes compare numerically (`preview.10 > preview.2`).
pub fn is_newer_release(remote: &str, current: &str) -> bool {
    let (Some(r), Some(c)) = (parse_semver(remote), parse_semver(current)) else {
        return false;
    };
    match (r.major, r.minor, r.patch).cmp(&(c.major, c.minor, c.patch)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (&r.pre, &c.pre) {
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
            (Some(rp), Some(cp)) => compare_pre(rp, cp) == std::cmp::Ordering::Greater,
        },
    }
}

fn fetch_latest_release() -> Result<Option<ReleaseInfo>, String> {
    let url = Url::parse(RELEASES_API).map_err(|e| format!("{e:?}"))?;
    let client = Client::new();
    let mut options = RequestOptions::default();
    options.credentials = false;
    options.timeout = Some(Duration::from_secs(8));
    let resp = client.get_with(&url, &options).map_err(|e| e.to_string())?;
    if !resp.is_success() || resp.body.len() > MAX_BODY_BYTES {
        return Err(format!("HTTP {}", resp.status));
    }
    let body = std::str::from_utf8(&resp.body).map_err(|e| e.to_string())?;
    Ok(parse_releases_json(body))
}

/// Parse the GitHub `/releases` JSON array and return the first published
/// (non-draft) release with a verified GitHub Releases URL.
pub fn parse_releases_json(json: &str) -> Option<ReleaseInfo> {
    for obj in top_level_objects(json) {
        if json_bool_field(obj, "draft") == Some(true) {
            continue;
        }
        let Some(tag) = json_string_field(obj, "tag_name").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let url = json_string_field(obj, "html_url")
            .filter(|u| u.starts_with(RELEASES_URL_PREFIX))
            .unwrap_or_else(|| RELEASES_FALLBACK_URL.to_string());
        let name = json_string_field(obj, "name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tag.clone());
        return Some(ReleaseInfo { tag, url, name });
    }
    None
}

/// Yield slices for each top-level `{ ... }` object inside a JSON array (or a
/// single top-level `{ ... }` object). Respects string literals and escapes.
fn top_level_objects(json: &str) -> Vec<&str> {
    let bytes = json.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut obj_depth = 0usize;
    let mut start = None;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'{' => {
                    if obj_depth == 0 {
                        start = Some(i);
                    }
                    obj_depth += 1;
                }
                b'}' => {
                    if obj_depth > 0 {
                        obj_depth -= 1;
                        if obj_depth == 0 {
                            if let Some(s) = start.take() {
                                out.push(&json[s..=i]);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    out
}

/// Find the value position right after `"key" : ` at depth 1 inside `obj`.
fn find_field_value<'a>(obj: &'a str, key: &str) -> Option<&'a str> {
    let bytes = obj.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let (s, next) = read_json_string(obj, i)?;
                i = next;
                // Skip whitespace
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if depth == 1 && i < bytes.len() && bytes[i] == b':' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if s == key {
                        return Some(&obj[i..]);
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn json_string_field(obj: &str, key: &str) -> Option<String> {
    let rest = find_field_value(obj, key)?;
    if !rest.starts_with('"') {
        return None;
    }
    read_json_string(rest, 0).map(|(s, _)| s)
}

fn json_bool_field(obj: &str, key: &str) -> Option<bool> {
    let rest = find_field_value(obj, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn read_json_string(src: &str, start: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex = src.get(i + 1..i + 5)?;
                    let cp = u32::from_str_radix(hex, 16).ok()?;
                    if let Some(ch) = char::from_u32(cp) {
                        out.push(ch);
                    }
                    i += 4;
                }
                _ => out.push(esc as char),
            }
            i += 1;
        } else {
            let ch = src[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

struct CachedCheck {
    checked_at: u64,
    release: Option<ReleaseInfo>,
}

fn cache_file() -> Option<PathBuf> {
    profile::directory().map(|d| d.join("update-check.tsv"))
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn load_cache() -> Option<CachedCheck> {
    let text = std::fs::read_to_string(cache_file()?).ok()?;
    parse_cache(&text)
}

fn save_cache(checked_at: u64, release: Option<&ReleaseInfo>) {
    if let Some(path) = cache_file() {
        let _ = profile::write_atomic(&path, &serialize_cache(checked_at, release));
    }
}

fn sanitize_field(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn serialize_cache(checked_at: u64, release: Option<&ReleaseInfo>) -> String {
    match release {
        Some(r) => format!("{checked_at}\t{}\t{}\t{}\n", sanitize_field(&r.tag), sanitize_field(&r.url), sanitize_field(&r.name)),
        None => format!("{checked_at}\t\t\t\n"),
    }
}

fn parse_cache(text: &str) -> Option<CachedCheck> {
    let line = text.lines().next()?;
    let mut parts = line.split('\t');
    let checked_at: u64 = parts.next()?.trim().parse().ok()?;
    let tag = parts.next().unwrap_or("").trim().to_string();
    let url = parts.next().unwrap_or("").trim().to_string();
    let name = parts.next().unwrap_or("").trim().to_string();
    let release = if !tag.is_empty() && url.starts_with(RELEASES_URL_PREFIX) {
        Some(ReleaseInfo {
            name: if name.is_empty() { tag.clone() } else { name },
            tag,
            url,
        })
    } else {
        None
    };
    Some(CachedCheck { checked_at, release })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering() {
        assert!(is_newer_release("v0.2.0", "0.1.0"));
        assert!(is_newer_release("v0.1.1", "0.1.0"));
        assert!(is_newer_release("v1.0.0", "0.9.9"));
        assert!(!is_newer_release("v0.1.0", "0.1.0"));
        assert!(!is_newer_release("v0.1.0-preview", "0.1.0"));
        assert!(is_newer_release("v0.1.0", "v0.1.0-preview"));
        assert!(is_newer_release("v0.1.0-preview.2", "v0.1.0-preview.1"));
        assert!(is_newer_release("v0.1.0-preview.10", "v0.1.0-preview.2"));
        assert!(!is_newer_release("v0.1.0-preview", "v0.1.0-preview"));
    }

    #[test]
    fn parses_github_releases_and_skips_drafts() {
        let sample = r#"[
          {"draft": true, "tag_name": "v9.9.9", "html_url": "https://github.com/eastonhill/the-dam-browser/releases/tag/v9.9.9", "name": "Draft"},
          {"draft": false, "prerelease": true, "author": {"name": "eastonhill", "html_url": "https://github.com/eastonhill"}, "tag_name": "v0.2.0-preview", "html_url": "https://github.com/eastonhill/the-dam-browser/releases/tag/v0.2.0-preview", "name": "The Dam Browser v0.2.0-preview"}
        ]"#;
        let rel = parse_releases_json(sample).expect("should find published release");
        assert_eq!(rel.tag, "v0.2.0-preview");
        assert_eq!(rel.url, "https://github.com/eastonhill/the-dam-browser/releases/tag/v0.2.0-preview");
        assert_eq!(rel.name, "The Dam Browser v0.2.0-preview");
    }

    #[test]
    fn rejects_untrusted_release_url() {
        let sample = r#"[{"draft": false, "tag_name": "v0.2.0", "html_url": "https://evil.example/phish", "name": "Bad"}]"#;
        let rel = parse_releases_json(sample).unwrap();
        assert_eq!(rel.url, RELEASES_FALLBACK_URL);
    }

    #[test]
    fn cache_roundtrip() {
        let info = ReleaseInfo {
            tag: "v0.2.0".into(),
            url: "https://github.com/eastonhill/the-dam-browser/releases/tag/v0.2.0".into(),
            name: "The Dam Browser v0.2.0".into(),
        };
        let raw = serialize_cache(1_700_000_000, Some(&info));
        let parsed = parse_cache(&raw).unwrap();
        assert_eq!(parsed.checked_at, 1_700_000_000);
        assert_eq!(parsed.release, Some(info));
    }
}
