//! The content blocker of the browser: `slop_adblock` with its filter
//! lists, as a gate on the network client and a style sheet per page.
//!
//! The rules come from a short list of our own (`adblock_builtin.txt`, so
//! that the blocker does something before anything is downloaded) and from
//! the public lists in [`LISTS`], kept in the profile under `filters/` and
//! fetched again when they are older than [`MAX_AGE`]. A file the user puts
//! there as `user.txt` is read too.

use slop_adblock::{Engine, Kind, Request};
use slop_net::{Destination, RequestOptions};
use slop_url::Url;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

/// The lists fetched: a file name in the profile, what it is, and where it
/// comes from.
pub const LISTS: [(&str, &str, &str); 3] = [
    ("easylist.txt", "EasyList (annonser)", "https://easylist.to/easylist/easylist.txt"),
    ("easyprivacy.txt", "EasyPrivacy (spårare)", "https://easylist.to/easylist/easyprivacy.txt"),
    ("swedish.txt", "Frellwits svenska filter", "https://raw.githubusercontent.com/lassekongo83/Frellwits-filter-lists/master/Frellwits-Swedish-Filter.txt"),
];

/// A list older than this is fetched again.
const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 3600);

/// A list larger than this is not a filter list.
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;

const BUILTIN: &str = include_str!("adblock_builtin.txt");

struct Blocker {
    engine: RwLock<Arc<Engine>>,
    enabled: AtomicBool,
    /// The page last asked about, and whether nothing is blocked on it.
    page: Mutex<(String, bool)>,
    /// Hosts where the user paused content blocking.
    paused: RwLock<HashSet<String>>,
    /// Hosts where the user disabled loading images.
    images_disabled: RwLock<HashSet<String>>,
}

static BLOCKER: OnceLock<Blocker> = OnceLock::new();

fn blocker() -> &'static Blocker {
    BLOCKER.get_or_init(|| {
        let mut engine = Engine::new();
        engine.add_list(BUILTIN);
        Blocker {
            engine: RwLock::new(Arc::new(engine)),
            enabled: AtomicBool::new(false),
            page: Mutex::default(),
            paused: RwLock::default(),
            images_disabled: RwLock::default(),
        }
    })
}

fn engine() -> Arc<Engine> {
    blocker().engine.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn enabled() -> bool {
    blocker().enabled.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    blocker().enabled.store(on, Ordering::Relaxed);
}

pub fn set_paused_hosts(hosts: &[String]) {
    let mut set = blocker().paused.write().unwrap_or_else(|e| e.into_inner());
    set.clear();
    for h in hosts {
        set.insert(h.to_ascii_lowercase());
    }
}

pub fn is_host_paused(host: &str) -> bool {
    blocker().paused.read().unwrap_or_else(|e| e.into_inner()).contains(&host.to_ascii_lowercase())
}

pub fn set_images_disabled_hosts(hosts: &[String]) {
    let mut set = blocker().images_disabled.write().unwrap_or_else(|e| e.into_inner());
    set.clear();
    for h in hosts {
        set.insert(h.to_ascii_lowercase());
    }
}

pub fn is_images_disabled(host: &str) -> bool {
    blocker().images_disabled.read().unwrap_or_else(|e| e.into_inner()).contains(&host.to_ascii_lowercase())
}

fn directory() -> Option<PathBuf> {
    crate::profile::directory().map(|d| d.join("filters"))
}

/// The engine made from our own list and the lists in the profile.
fn build() -> Engine {
    let mut engine = Engine::new();
    engine.add_list(BUILTIN);
    if let Some(dir) = directory() {
        for name in LISTS.iter().map(|l| l.0).chain(["user.txt"]) {
            if let Ok(text) = std::fs::read_to_string(dir.join(name)) {
                engine.add_list(&text);
            }
        }
    }
    engine
}

fn install(engine: Engine) {
    let b = blocker();
    *b.engine.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(engine);
    *b.page.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
}

/// Fetch the lists that are missing or old. True if any file changed.
fn refresh() -> bool {
    let Some(dir) = directory() else { return false };
    let stale = |name: &str| {
        let age = std::fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        age.is_none_or(|a| a > MAX_AGE)
    };
    let todo: Vec<_> = LISTS.iter().filter(|l| stale(l.0)).collect();
    if todo.is_empty() {
        return false;
    }
    // A client of its own: no gate, no cookies of the user's.
    let client = slop_net::Client::new();
    let mut changed = false;
    for (name, _, address) in todo {
        let Ok(url) = Url::parse(address) else { continue };
        let mut options = RequestOptions::default();
        options.credentials = false;
        match client.get_with(&url, &options) {
            // A filter list starts with its `[Adblock Plus …]` header or a comment.
            Ok(r) if r.is_success() && r.body.len() <= MAX_LIST_BYTES && matches!(r.body.first(), Some(b'[' | b'!')) => {
                let text = String::from_utf8_lossy(&r.body);
                changed |= crate::profile::write_atomic(&dir.join(name), &text).is_ok();
            }
            Ok(r) => eprintln!("adblock: {address}: HTTP {} ({} bytes), not used", r.status, r.body.len()),
            Err(e) => eprintln!("adblock: {address}: {e}"),
        }
    }
    changed
}

/// Turn the blocker on or off and load its lists. With `wait` the lists are
/// read (and fetched, if they are missing) before this returns; without, on
/// a thread of their own while the blocker already works with what it has.
pub fn start(on: bool, wait: bool) {
    set_enabled(on);
    if !on {
        return;
    }
    let work = || {
        install(build());
        if refresh() {
            install(build());
        }
    };
    if wait {
        work();
    } else {
        std::thread::spawn(work);
    }
}

/// How many rules are loaded.
pub fn counts() -> slop_adblock::Counts {
    engine().counts()
}

/// The gate for [`slop_net::Client::with_gate`].
pub fn gate() -> slop_net::Gate {
    Arc::new(|url: &Url, options: &RequestOptions| allows(url, options))
}

fn allows(url: &Url, options: &RequestOptions) -> bool {
    if options.destination == Destination::Image
        && let Some(page) = options.initiator.as_ref().filter(|p| matches!(p.scheme(), "http" | "https"))
        && let Some(page_host) = page.host()
        && is_images_disabled(page_host)
    {
        return false;
    }
    // SLOP_DEBUG_BLOCK=a,b: also refuse every URL containing one of these
    // substrings, with or without the blocker (to find which refused
    // request a site depends on).
    static EXTRA: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let extra = EXTRA.get_or_init(|| std::env::var("SLOP_DEBUG_BLOCK").map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()).unwrap_or_default());
    if !extra.is_empty() {
        let text = url.to_string();
        if extra.iter().any(|s| text.contains(s.as_str())) {
            eprintln!("debug-block: {text}");
            return false;
        }
    }
    if !enabled() {
        return true;
    }
    // Only what pages on the web ask for: not the browser's own requests.
    let Some(page) = options.initiator.as_ref().filter(|p| matches!(p.scheme(), "http" | "https")) else { return true };
    let (Some(host), Some(page_host)) = (url.host(), page.host()) else { return true };
    if is_host_paused(page_host) {
        return true;
    }
    let engine = engine();
    let page_text = page.to_string();
    {
        let mut last = blocker().page.lock().unwrap_or_else(|e| e.into_inner());
        if last.0 != page_text {
            *last = (page_text.clone(), engine.page_allowed(&page_text));
        }
        if last.1 {
            return true;
        }
    }
    let page_host = page_host.to_ascii_lowercase();
    let kind = match options.destination {
        Destination::Unknown => None,
        Destination::Frame => Some(Kind::Subdocument),
        Destination::Script => Some(Kind::Script),
        Destination::Style => Some(Kind::Stylesheet),
        Destination::Image => Some(Kind::Image),
        Destination::Font => Some(Kind::Font),
        Destination::Media => Some(Kind::Media),
        Destination::Fetch => Some(Kind::Xhr),
    };
    let request = Request { url: &url.to_string(), page_host: &page_host, third_party: slop_net::site(host) != slop_net::site(&page_host), kind };
    let blocked = engine.should_block(&request);
    if blocked && std::env::var_os("SLOP_DEBUG_ADBLOCK").is_some() {
        eprintln!("adblock: {url}");
    }
    !blocked
}

/// A style sheet that hides what the lists say the page at `url` should
/// not show; empty when the blocker is off.
pub fn hiding_css(dom: &slop_html::Document, url: &Url) -> String {
    if !enabled() || !matches!(url.scheme(), "http" | "https") {
        return String::new();
    }
    if url.host().is_some_and(is_host_paused) {
        return String::new();
    }
    let engine = engine();
    let text = url.to_string();
    if engine.page_allowed(&text) {
        return String::new();
    }
    // The classes and ids the page has: generic rules for others are left out.
    let mut ids: HashSet<&str, std::hash::BuildHasherDefault<slop_style::values::FastHasher>> = Default::default();
    let mut classes: HashSet<&str, std::hash::BuildHasherDefault<slop_style::values::FastHasher>> = Default::default();
    for n in dom.composed_descendants(slop_html::Document::ROOT) {
        let Some(e) = dom.element(n) else { continue };
        if e.attrs.is_empty() {
            continue;
        }
        if let Some(id) = e.attr("id").filter(|id| !id.is_empty()) {
            ids.insert(id);
        }
        if let Some(cls) = e.attr("class") {
            for class in cls.split_ascii_whitespace() {
                classes.insert(class);
            }
        }
    }
    engine.hidden_selectors_for(&text, ids, classes).to_css()
}

/// Whether changing `id` or `class` from `old` to `new` can add or remove any
/// generic cosmetic hiding rule from [`hiding_css`].
pub fn attr_may_affect_hiding(name: &str, old: Option<&str>, new: Option<&str>) -> bool {
    if !enabled() || old == new {
        return false;
    }
    let guard = blocker().engine.read().unwrap_or_else(|e| e.into_inner());
    match name {
        "id" => old.is_some_and(|v| guard.has_hiding_id(v)) || new.is_some_and(|v| guard.has_hiding_id(v)),
        "class" => {
            let (o, n) = (old.unwrap_or(""), new.unwrap_or(""));
            let any_changed = |a: &str, b: &str| {
                a.split_ascii_whitespace()
                    .any(|c| !b.split_ascii_whitespace().any(|d| d == c) && guard.has_hiding_class(c))
            };
            any_changed(o, n) || any_changed(n, o)
        }
        _ => false,
    }
}

/// Whether inserting `e` can introduce a new generic cosmetic hiding rule in
/// [`hiding_css`].
pub fn element_may_hide(e: &slop_html::ElementData) -> bool {
    if !enabled() || e.attrs.is_empty() {
        return false;
    }
    let id = e.attr("id").filter(|v| !v.is_empty());
    let cls = e.attr("class").filter(|v| !v.is_empty());
    if id.is_none() && cls.is_none() {
        return false;
    }
    let guard = blocker().engine.read().unwrap_or_else(|e| e.into_inner());
    id.is_some_and(|v| guard.has_hiding_id(v))
        || cls.is_some_and(|v| v.split_ascii_whitespace().any(|c| guard.has_hiding_class(c)))
}

/// Keys removed from YouTube player/watch JSON responses so in-stream ads
/// never schedule. Never applied to `data:` URLs (which YouTube uses for its
/// own ad-blocker self-test).
const YOUTUBE_AD_KEYS: &[&[u8]] = &[b"adPlacements", b"playerAds", b"adSlots", b"adBreakHeartbeatParams"];

/// Wrapper object keys marking ad items inside YouTube feed/search/related arrays.
const YOUTUBE_AD_RENDERERS: &[&[u8]] = &[
    b"adSlotRenderer",
    b"inFeedAdLayoutRenderer",
    b"promotedSparklesWebRenderer",
    b"promotedSparklesTextSearchRenderer",
    b"promotedVideoRenderer",
    b"bannerPromoRenderer",
    b"statementBannerRenderer",
    b"displayAdRenderer",
    b"actionCompanionAdRenderer",
    b"companionSlotRenderer",
    b"playerLegacyDesktopWatchAdsRenderer",
];

fn is_youtube_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "youtube.com" || h.ends_with(".youtube.com")
}

/// Strip embedded ad manifests from real HTTPS YouTube API and page responses
/// when the content blocker is enabled (and the page is not allowlisted).
pub fn filter_response(url: &Url, body: &mut Vec<u8>) {
    if !enabled() || url.host().is_some_and(is_host_paused) {
        return;
    }
    filter_response_enabled(url, body);
}

fn filter_response_enabled(url: &Url, body: &mut Vec<u8>) {
    if url.scheme() != "https" || body.is_empty() {
        return;
    }
    let Some(host) = url.host() else { return };
    if !is_youtube_host(host) {
        return;
    }
    let text_url = url.to_string();
    if engine().page_allowed(&text_url) {
        return;
    }
    let path = url.path();
    let is_api = path.starts_with("/youtubei/v1/player")
        || path.starts_with("/youtubei/v1/get_watch")
        || path.starts_with("/youtubei/v1/next")
        || path.starts_with("/youtubei/v1/browse")
        || path.starts_with("/youtubei/v1/search");
    if is_api {
        if let Some(pruned) = prune_youtube_json(body) {
            *body = pruned;
        }
    } else if path == "/" || path == "/watch" || path == "/results" || path.starts_with("/shorts/") {
        if let Some(pruned) = prune_youtube_html(body) {
            *body = pruned;
        }
    }
}

fn skip_ws(src: &[u8], i: &mut usize) {
    while *i < src.len() && matches!(src[*i], b' ' | b'\t' | b'\r' | b'\n') {
        *i += 1;
    }
}

fn scan_json_string(src: &[u8], i: &mut usize) -> Option<(usize, usize)> {
    if src.get(*i) != Some(&b'"') {
        return None;
    }
    let start = *i;
    *i += 1;
    while *i < src.len() {
        match src[*i] {
            b'\\' => {
                *i += 2;
            }
            b'"' => {
                *i += 1;
                return Some((start, *i));
            }
            _ => *i += 1,
        }
    }
    None
}

fn skip_json_value(src: &[u8], i: &mut usize) -> bool {
    skip_ws(src, i);
    let Some(&b) = src.get(*i) else { return false };
    match b {
        b'"' => scan_json_string(src, i).is_some(),
        b'{' => {
            *i += 1;
            skip_ws(src, i);
            if src.get(*i) == Some(&b'}') {
                *i += 1;
                return true;
            }
            loop {
                skip_ws(src, i);
                if scan_json_string(src, i).is_none() {
                    return false;
                }
                skip_ws(src, i);
                if src.get(*i) != Some(&b':') {
                    return false;
                }
                *i += 1;
                if !skip_json_value(src, i) {
                    return false;
                }
                skip_ws(src, i);
                match src.get(*i) {
                    Some(&b',') => *i += 1,
                    Some(&b'}') => {
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        b'[' => {
            *i += 1;
            skip_ws(src, i);
            if src.get(*i) == Some(&b']') {
                *i += 1;
                return true;
            }
            loop {
                if !skip_json_value(src, i) {
                    return false;
                }
                skip_ws(src, i);
                match src.get(*i) {
                    Some(&b',') => *i += 1,
                    Some(&b']') => {
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        b't' if src[*i..].starts_with(b"true") => {
            *i += 4;
            true
        }
        b'f' if src[*i..].starts_with(b"false") => {
            *i += 5;
            true
        }
        b'n' if src[*i..].starts_with(b"null") => {
            *i += 4;
            true
        }
        b'-' | b'0'..=b'9' => {
            while *i < src.len() && matches!(src[*i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                *i += 1;
            }
            true
        }
        _ => false,
    }
}

/// True if the JSON value at `pos` is an object whose first key names a
/// YouTube ad renderer wrapper (e.g. `{"adSlotRenderer": {...}}`).
fn is_ad_renderer_object(src: &[u8], pos: usize) -> bool {
    let mut i = pos;
    skip_ws(src, &mut i);
    if src.get(i) != Some(&b'{') {
        return false;
    }
    i += 1;
    skip_ws(src, &mut i);
    let Some((k0, k1)) = scan_json_string(src, &mut i) else { return false };
    let key = &src[k0 + 1..k1 - 1];
    YOUTUBE_AD_RENDERERS.contains(&key)
}

fn prune_json_value(src: &[u8], i: &mut usize, out: &mut Vec<u8>, changed: &mut bool) -> bool {
    skip_ws(src, i);
    let Some(&b) = src.get(*i) else { return false };
    match b {
        b'{' => {
            out.push(b'{');
            *i += 1;
            skip_ws(src, i);
            if src.get(*i) == Some(&b'}') {
                out.push(b'}');
                *i += 1;
                return true;
            }
            let mut wrote = 0usize;
            loop {
                skip_ws(src, i);
                let Some((k0, k1)) = scan_json_string(src, i) else { return false };
                let key = &src[k0 + 1..k1 - 1];
                skip_ws(src, i);
                if src.get(*i) != Some(&b':') {
                    return false;
                }
                *i += 1;
                if YOUTUBE_AD_KEYS.contains(&key) {
                    if !skip_json_value(src, i) {
                        return false;
                    }
                    *changed = true;
                } else {
                    if wrote > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(&src[k0..k1]);
                    out.push(b':');
                    if !prune_json_value(src, i, out, changed) {
                        return false;
                    }
                    wrote += 1;
                }
                skip_ws(src, i);
                match src.get(*i) {
                    Some(&b',') => *i += 1,
                    Some(&b'}') => {
                        out.push(b'}');
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        b'[' => {
            out.push(b'[');
            *i += 1;
            skip_ws(src, i);
            if src.get(*i) == Some(&b']') {
                out.push(b']');
                *i += 1;
                return true;
            }
            let mut wrote = 0usize;
            loop {
                skip_ws(src, i);
                if is_ad_renderer_object(src, *i) {
                    if !skip_json_value(src, i) {
                        return false;
                    }
                    *changed = true;
                } else {
                    if wrote > 0 {
                        out.push(b',');
                    }
                    if !prune_json_value(src, i, out, changed) {
                        return false;
                    }
                    wrote += 1;
                }
                skip_ws(src, i);
                match src.get(*i) {
                    Some(&b',') => *i += 1,
                    Some(&b']') => {
                        out.push(b']');
                        *i += 1;
                        return true;
                    }
                    _ => return false,
                }
            }
        }
        _ => {
            let start = *i;
            if !skip_json_value(src, i) {
                return false;
            }
            out.extend_from_slice(&src[start..*i]);
            true
        }
    }
}

fn prune_youtube_json(src: &[u8]) -> Option<Vec<u8>> {
    let mut i = 0;
    let mut out = Vec::with_capacity(src.len());
    let mut changed = false;
    if !prune_json_value(src, &mut i, &mut out, &mut changed) {
        return None;
    }
    skip_ws(src, &mut i);
    if i != src.len() || !changed {
        return None;
    }
    Some(out)
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..].windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

/// Prune `var ytInitialPlayerResponse = {...}` and `var ytInitialData = {...}`
/// JSON literals embedded in YouTube's initial HTML response.
fn prune_youtube_html(src: &[u8]) -> Option<Vec<u8>> {
    const MARKERS: &[&[u8]] = &[b"var ytInitialPlayerResponse", b"var ytInitialData"];
    let mut spans: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    for &marker in MARKERS {
        let mut pos = 0;
        while let Some(found) = find_bytes(src, marker, pos) {
            let mut i = found + marker.len();
            skip_ws(src, &mut i);
            if src.get(i) == Some(&b'=') {
                i += 1;
                skip_ws(src, &mut i);
                if src.get(i) == Some(&b'{') {
                    let start = i;
                    let mut out = Vec::new();
                    let mut changed = false;
                    if prune_json_value(src, &mut i, &mut out, &mut changed) && changed {
                        spans.push((start, i, out));
                    }
                    pos = i;
                    continue;
                }
            }
            pos = found + marker.len();
        }
    }
    if spans.is_empty() {
        return None;
    }
    spans.sort_by_key(|s| s.0);
    let mut result = Vec::with_capacity(src.len());
    let mut cursor = 0;
    for (start, end, replacement) in spans {
        if start < cursor {
            continue;
        }
        result.extend_from_slice(&src[cursor..start]);
        result.extend_from_slice(&replacement);
        cursor = end;
    }
    result.extend_from_slice(&src[cursor..]);
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_list_is_understood() {
        let mut engine = Engine::new();
        engine.add_list(BUILTIN);
        let c = engine.counts();
        assert_eq!(c.skipped, 0, "every built-in rule parses");
        assert!(c.block > 50);
        let ad = Request { url: "https://securepubads.g.doubleclick.net/tag/js/gpt.js", page_host: "news.example", third_party: true, kind: Some(Kind::Script) };
        assert!(engine.should_block(&ad));
        let page = Request { url: "https://www.svt.se/nyheter/app.js", page_host: "www.svt.se", third_party: false, kind: Some(Kind::Script) };
        assert!(!engine.should_block(&page));
    }

    #[test]
    fn youtube_json_and_html_ad_pruning() {
        let sample = br#"[{"playerResponse":{"videoDetails":{"title":"ok"},"adPlacements":[{"a":1}],"playerAds":[{}],"adSlots":[1,2],"adBreakHeartbeatParams":"xyz"}},{"watchNextResponse":{"results":[{"adSlotRenderer":{"id":1}},{"lockupViewModel":{"id":2}},{"promotedSparklesWebRenderer":{}}]}}]"#;
        let pruned = prune_youtube_json(sample).expect("ad fields stripped");
        let text = String::from_utf8(pruned).unwrap();
        assert_eq!(text, r#"[{"playerResponse":{"videoDetails":{"title":"ok"}}},{"watchNextResponse":{"results":[{"lockupViewModel":{"id":2}}]}}]"#);

        let html = br#"<html><script>var ytInitialPlayerResponse = {"videoDetails":{"title":"hi"},"adPlacements":[1],"playerAds":[2]};</script></html>"#;
        let pruned_html = prune_youtube_html(html).expect("html playerResponse pruned");
        assert_eq!(String::from_utf8(pruned_html).unwrap(), r#"<html><script>var ytInitialPlayerResponse = {"videoDetails":{"title":"hi"}};</script></html>"#);

        // data: URLs must never be touched (YouTube anti-adblock self-test).
        let mut data_body = br#"{"adPlacements":true,"playerAds":true}"#.to_vec();
        filter_response_enabled(&Url::parse("data:application/json,{\"adPlacements\":true}").unwrap(), &mut data_body);
        assert_eq!(data_body, br#"{"adPlacements":true,"playerAds":true}"#);
    }
}
