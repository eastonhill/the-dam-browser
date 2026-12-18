//! What the browser remembers between runs: the pages visited (for the
//! address bar's suggestions and the new tab page) and the open tabs (to
//! restore them at the next start). Plain tab-separated text files in the
//! profile directory, each written whole to a temporary file and renamed
//! over the old one, so a crash mid-write cannot leave half a file.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Marker file next to the `slopbrowse` executable that activates portable mode.
pub const PORTABLE_MARKER: &str = "portable.txt";
/// Profile subdirectory name used next to the executable in portable mode.
pub const PORTABLE_PROFILE_DIR: &str = "profile";

/// If `portable.txt` sits as a file next to `exe`, return `<exe_dir>/profile`.
pub fn portable_dir_for_exe(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    if dir.join(PORTABLE_MARKER).is_file() {
        Some(dir.join(PORTABLE_PROFILE_DIR))
    } else {
        None
    }
}

fn is_portable_with(env_profile: Option<&std::ffi::OsStr>, exe: Option<&Path>) -> bool {
    if env_profile.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    exe.and_then(portable_dir_for_exe).is_some()
}

/// Whether this run is using portable mode (`portable.txt` sits next to the
/// binary and `SLOP_PROFILE` does not override the profile location).
pub fn is_portable() -> bool {
    let env_profile = std::env::var_os("SLOP_PROFILE");
    let exe = std::env::current_exe().ok();
    is_portable_with(env_profile.as_deref(), exe.as_deref())
}

fn directory_with(env_profile: Option<&std::ffi::OsStr>, exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = env_profile.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(dir) = exe.and_then(portable_dir_for_exe) {
        return Some(dir);
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        return env("LOCALAPPDATA").map(|d| d.join("SlopBrowse"));
    }
    env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("slopbrowse"))
}

/// Where the profile lives: `SLOP_PROFILE` if set (and non-empty), else
/// `<exe_dir>/profile` when `portable.txt` sits next to the binary, else the
/// platform's per-user data directory. None when none can be found.
pub fn directory() -> Option<PathBuf> {
    let env_profile = std::env::var_os("SLOP_PROFILE");
    let exe = std::env::current_exe().ok();
    directory_with(env_profile.as_deref(), exe.as_deref())
}

/// Write `contents` to `path` atomically: a temporary file next to it, then a rename.
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// How long ago `when` (seconds since 1970) was, in words.
pub fn ago(when: u64) -> String {
    ago_from(when, now())
}

/// Time bucket heading for `about:history` grouping.
pub fn time_bucket(when: u64) -> &'static str {
    let s = now().saturating_sub(when);
    match s {
        0..86_400 => "Idag",
        86_400..172_800 => "Igår",
        172_800..604_800 => "Senaste 7 dagarna",
        _ => "Äldre",
    }
}

fn ago_from(when: u64, now: u64) -> String {
    let s = now.saturating_sub(when);
    match s {
        0..60 => "nyss".into(),
        60..3600 => format!("{} min sedan", s / 60),
        3600..86_400 => format!("{} tim sedan", s / 3600),
        86_400..172_800 => "i går".into(),
        _ => format!("{} dagar sedan", s / 86_400),
    }
}

/// Tabs and newlines would break the line format.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Visit {
    pub url: String,
    pub title: String,
    pub visits: u32,
    /// Seconds since 1970.
    pub last: u64,
}

impl Visit {
    /// "Frecency": often and recently visited pages first. Each visit
    /// counts for less the longer ago the last one was (halving every two weeks).
    pub fn score(&self, now: u64) -> f64 {
        let days = now.saturating_sub(self.last) as f64 / 86_400.0;
        self.visits as f64 * 0.5f64.powf(days / 14.0)
    }
}

/// What kind of suggestion a row under the address bar represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SuggestionKind {
    Tab,
    Bookmark,
    History,
    Search,
}

/// A suggestion under the address field.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    /// Already open in a tab (switch to it instead of loading it again).
    pub tab: Option<usize>,
    /// If set, activating this suggestion fills the address bar with this text
    /// and stays in editing mode (for `@tabs` / `!bang` keyword completions).
    pub fill: Option<String>,
    /// Optional pill badge label shown before the title (e.g. `!w`, `@tabs`).
    pub badge: Option<String>,
    pub kind: SuggestionKind,
}

/// The URL without its scheme and a leading `www.`: what people type.
pub fn typed_form(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.strip_prefix("www.").unwrap_or(rest)
}

/// Pages visited, by URL.
#[derive(Default)]
pub struct History {
    visits: HashMap<String, Visit>,
    path: Option<PathBuf>,
}

/// More than this, and the least-scored are forgotten.
const MAX_HISTORY: usize = 5000;

impl History {
    /// The history in the profile directory (empty if there is none).
    pub fn load() -> History {
        let path = directory().map(|d| d.join("history.tsv"));
        let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        History { visits: History::parse(&text), path }
    }

    /// One visit per line: url, title, count, time of the last.
    fn parse(text: &str) -> HashMap<String, Visit> {
        let mut out = HashMap::new();
        for line in text.lines() {
            let mut f = line.split('\t');
            let (Some(url), Some(title), Some(visits), Some(last)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
            let (Ok(visits), Ok(last)) = (visits.parse(), last.parse()) else { continue };
            out.insert(url.to_string(), Visit { url: url.to_string(), title: title.to_string(), visits, last });
        }
        out
    }

    fn serialize(&self) -> String {
        let mut list: Vec<&Visit> = self.visits.values().collect();
        list.sort_by(|a, b| b.last.cmp(&a.last));
        list.iter().map(|v| format!("{}\t{}\t{}\t{}\n", v.url, clean(&v.title), v.visits, v.last)).collect()
    }

    pub fn save(&self) {
        if let Some(path) = &self.path {
            let _ = write_atomic(path, &self.serialize());
        }
    }

    /// Forget every visit.
    pub fn clear(&mut self) {
        self.visits.clear();
    }

    /// Forget a single visited URL. Returns true if it was present.
    pub fn remove(&mut self, url: &str) -> bool {
        self.visits.remove(url).is_some()
    }

    /// A page was shown. Internal pages (about:) and pages from forms sent
    /// by POST are not remembered.
    pub fn record(&mut self, url: &str, title: &str) {
        self.record_at(url, title, now());
    }

    fn record_at(&mut self, url: &str, title: &str, when: u64) {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return;
        }
        let url = url.split('#').next().unwrap_or(url);
        let v = self.visits.entry(url.to_string()).or_insert_with(|| Visit { url: url.to_string(), title: String::new(), visits: 0, last: 0 });
        v.visits += 1;
        v.last = when;
        if !title.trim().is_empty() {
            v.title = clean(title.trim());
        }
        if self.visits.len() > MAX_HISTORY {
            let mut scores: Vec<(f64, String)> = self.visits.values().map(|v| (v.score(when), v.url.clone())).collect();
            scores.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, url) in scores.iter().take(self.visits.len() - MAX_HISTORY) {
                self.visits.remove(url);
            }
        }
    }

    /// The title a URL had when last visited.
    pub fn title(&self, url: &str) -> Option<&str> {
        self.visits.get(url.split('#').next().unwrap_or(url)).map(|v| v.title.as_str()).filter(|t| !t.is_empty())
    }

    /// The most visited pages (for the new tab page), best first.
    pub fn top(&self, n: usize) -> Vec<&Visit> {
        let now = now();
        let mut list: Vec<&Visit> = self.visits.values().collect();
        list.sort_by(|a, b| b.score(now).total_cmp(&a.score(now)).then_with(|| a.url.cmp(&b.url)));
        list.truncate(n);
        list
    }

    /// The most recently visited pages, newest first.
    pub fn recent(&self, n: usize) -> Vec<&Visit> {
        let mut list: Vec<&Visit> = self.visits.values().collect();
        list.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.url.cmp(&b.url)));
        list.truncate(n);
        list
    }

    /// Suggestions for what is typed in the address field: open tabs first,
    /// then visited pages whose address or title contains every word,
    /// those whose address starts with it before the rest, best scored first.
    pub fn suggest(&self, input: &str, tabs: &[(usize, String, String)], n: usize) -> Vec<Suggestion> {
        self.suggest_at(input, tabs, n, now())
    }

    fn suggest_at(&self, input: &str, tabs: &[(usize, String, String)], n: usize, now: u64) -> Vec<Suggestion> {
        let query = input.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let words: Vec<&str> = query.split_whitespace().collect();
        let matches = |url: &str, title: &str| {
            let (url, title) = (url.to_lowercase(), title.to_lowercase());
            words.iter().all(|w| url.contains(w) || title.contains(w))
        };
        let mut out: Vec<Suggestion> = tabs
            .iter()
            .filter(|(_, url, title)| matches(url, title))
            .take(2)
            .map(|(i, url, title)| Suggestion { url: url.clone(), title: title.clone(), tab: Some(*i), fill: None, badge: None, kind: SuggestionKind::Tab })
            .collect();
        let mut found: Vec<&Visit> = self.visits.values().filter(|v| matches(&v.url, &v.title) && !out.iter().any(|s| s.url == v.url)).collect();
        let prefix = |v: &Visit| typed_form(&v.url).to_lowercase().starts_with(&query);
        found.sort_by(|a, b| prefix(b).cmp(&prefix(a)).then(b.score(now).total_cmp(&a.score(now))).then_with(|| a.url.len().cmp(&b.url.len())));
        out.extend(found.into_iter().map(|v| Suggestion { url: v.url.clone(), title: v.title.clone(), tab: None, fill: None, badge: None, kind: SuggestionKind::History }));
        out.truncate(n);
        out
    }

    /// Scoped history suggestions for `@history` (returns recent visits when
    /// `query` is empty, otherwise matching visits ranked by prefix/frecency).
    pub fn suggest_history(&self, query: &str, n: usize) -> Vec<Suggestion> {
        if query.trim().is_empty() {
            return self
                .recent(n)
                .into_iter()
                .map(|v| Suggestion { url: v.url.clone(), title: v.title.clone(), tab: None, fill: None, badge: None, kind: SuggestionKind::History })
                .collect();
        }
        self.suggest(query, &[], n)
    }

    /// What typing `input` completes to inline: the host (and `/`) of the
    /// best scored visited site whose host starts with it, as typed (no
    /// scheme, no `www.`). Only for input that could be the start of a host.
    pub fn complete(&self, input: &str) -> Option<String> {
        self.complete_at(input, now())
    }

    fn complete_at(&self, input: &str, now: u64) -> Option<String> {
        let lower = input.to_lowercase();
        if lower.is_empty() || lower.starts_with(['!', '@']) || lower.contains(|c: char| c.is_whitespace() || c == '/' || c == ':') {
            return None;
        }
        let mut best: Option<(f64, &str)> = None;
        for v in self.visits.values() {
            let typed = typed_form(&v.url);
            let host = &typed[..typed.find(['/', '?', '#']).unwrap_or(typed.len())];
            if host.len() > lower.len() && host.to_lowercase().starts_with(&lower) {
                let s = v.score(now);
                if best.is_none_or(|(b, h)| s > b || (s == b && host < h)) {
                    best = Some((s, host));
                }
            }
        }
        // Keep what was typed, add the rest of the host.
        best.map(|(_, host)| format!("{input}{}/", &host[input.len()..]))
    }
}

/// The bookmarks of a new profile. Empty by default so a fresh install starts
/// clean; users add their own bookmarks with Ctrl+D.
pub const DEFAULT_BOOKMARKS: &[(&str, &str)] = &[];

/// Result of importing bookmarks from a Netscape HTML file (`bookmarks.html`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportSummary {
    /// Bookmarks newly added to the profile.
    pub added: usize,
    /// Valid bookmarks skipped because the URL was already bookmarked or duplicated.
    pub skipped: usize,
}

/// Maximum size accepted when importing a `bookmarks.html` file (32 MiB).
const MAX_IMPORT_HTML_BYTES: u64 = 32 * 1024 * 1024;

fn clean_bookmark_title(s: &str) -> String {
    clean(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_html_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Bookmarked pages (Ctrl+D), in the order they were added.
#[derive(Default)]
pub struct Bookmarks {
    list: Vec<(String, String)>,
    path: Option<PathBuf>,
}

impl Bookmarks {
    /// The saved bookmarks. A profile that has never saved any starts with
    /// [`DEFAULT_BOOKMARKS`]; they are written with the first change, and
    /// from then on the file is the whole truth (also when it is empty).
    pub fn load() -> Bookmarks {
        let path = directory().map(|d| d.join("bookmarks.tsv"));
        let list = match path.as_ref().map(std::fs::read_to_string) {
            Some(Ok(text)) => Bookmarks::parse(&text),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Bookmarks::defaults(),
            _ => Vec::new(),
        };
        Bookmarks { list, path }
    }

    fn defaults() -> Vec<(String, String)> {
        DEFAULT_BOOKMARKS.iter().map(|(url, title)| (url.to_string(), title.to_string())).collect()
    }

    /// One bookmark per line: url, title.
    fn parse(text: &str) -> Vec<(String, String)> {
        text.lines().filter_map(|l| l.split_once('\t').or(Some((l, ""))).filter(|(u, _)| !u.is_empty())).map(|(u, t)| (u.to_string(), t.to_string())).collect()
    }

    fn serialize(&self) -> String {
        self.list.iter().map(|(u, t)| format!("{}\t{}\n", clean(u), clean(t))).collect()
    }

    pub fn save(&self) {
        if let Some(path) = &self.path {
            let _ = write_atomic(path, &self.serialize());
        }
    }

    pub fn contains(&self, url: &str) -> bool {
        self.list.iter().any(|(u, _)| u == url)
    }

    /// Add `url` if not already bookmarked. Returns `true` if added.
    pub fn add(&mut self, url: &str, title: &str) -> bool {
        if self.contains(url) {
            return false;
        }
        self.list.push((url.to_string(), clean_bookmark_title(title)));
        self.save();
        true
    }

    /// Remove `url` if bookmarked. Returns `true` if removed.
    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.list.len();
        self.list.retain(|(u, _)| u != url);
        let removed = self.list.len() != before;
        if removed {
            self.save();
        }
        removed
    }

    /// Add `url` if it is not bookmarked, else remove it. Returns whether
    /// it is bookmarked now.
    pub fn toggle(&mut self, url: &str, title: &str) -> bool {
        let had = self.contains(url);
        if had {
            self.list.retain(|(u, _)| u != url);
        } else {
            self.list.push((url.to_string(), clean(title.trim())));
        }
        self.save();
        !had
    }

    /// Parse standard Netscape Bookmark File Format (`bookmarks.html` exported
    /// by Chrome, Firefox, Brave, Edge, Safari, etc.) into `(url, title)` pairs
    /// in document order. Only `http://` and `https://` bookmarks are kept
    /// (filtering out Firefox `place:` queries, `javascript:` bookmarklets,
    /// `chrome://`, `about:`, and malformed URLs).
    pub fn parse_netscape_html(html: &str) -> Vec<(String, String)> {
        let stripped = html.strip_prefix('\u{FEFF}').unwrap_or(html);
        let dom = slop_html::parse(stripped);
        let mut out = Vec::new();
        for node in dom.descendants(slop_html::Document::ROOT) {
            if !dom.element(node).is_some_and(|e| e.is_html("a")) {
                continue;
            }
            let Some(raw_href) = dom.attribute(node, "href").map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Ok(parsed) = slop_url::Url::parse(raw_href) else {
                continue;
            };
            if !matches!(parsed.scheme(), "http" | "https") {
                continue;
            }
            let title = clean_bookmark_title(&dom.text_content(node));
            out.push((parsed.to_string(), title));
        }
        out
    }

    /// Import bookmarks from a Netscape HTML document string, deduplicating
    /// against existing bookmarks and duplicates inside the file.
    pub fn import_netscape_html(&mut self, html: &str) -> ImportSummary {
        let mut seen: HashSet<String> = self.list.iter().map(|(u, _)| u.clone()).collect();
        let mut summary = ImportSummary::default();
        for (url, title) in Self::parse_netscape_html(html) {
            if seen.insert(url.clone()) {
                self.list.push((url, title));
                summary.added += 1;
            } else {
                summary.skipped += 1;
            }
        }
        if summary.added > 0 {
            self.save();
        }
        summary
    }

    /// Read and import a Netscape `bookmarks.html` file from disk.
    pub fn import_netscape_file(&mut self, path: &Path) -> std::io::Result<ImportSummary> {
        let meta = std::fs::metadata(path)?;
        if meta.len() > MAX_IMPORT_HTML_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Filen är för stor ({} MB, max 32 MB)", meta.len() / (1024 * 1024)),
            ));
        }
        let bytes = std::fs::read(path)?;
        let html = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned());
        Ok(self.import_netscape_html(&html))
    }

    /// Serialize all bookmarks to standard Netscape Bookmark File Format
    /// (`<!DOCTYPE NETSCAPE-Bookmark-file-1>`), importable by Chrome, Firefox,
    /// Brave, Edge, and Safari.
    pub fn export_netscape_html(&self) -> String {
        self.export_netscape_html_at(now())
    }

    /// Deterministic variant of [`Self::export_netscape_html`] with an explicit
    /// Unix timestamp for `ADD_DATE`.
    pub fn export_netscape_html_at(&self, timestamp: u64) -> String {
        let mut out = String::from(
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
             <!-- This is an automatically generated file.\n\
                  It will be read and overwritten.\n\
                  DO NOT EDIT! -->\n\
             <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
             <TITLE>Bookmarks</TITLE>\n\
             <H1>Bookmarks</H1>\n\
             <DL><p>\n",
        );
        for (url, title) in &self.list {
            let href = escape_html_attr(url);
            let label = escape_html_text(title);
            out.push_str(&format!("    <DT><A HREF=\"{href}\" ADD_DATE=\"{timestamp}\">{label}</A>\n"));
        }
        out.push_str("</DL><p>\n");
        out
    }

    /// Write all bookmarks to `path` in Netscape HTML format atomically.
    #[allow(dead_code)]
    pub fn export_netscape_file(&self, path: &Path) -> std::io::Result<()> {
        write_atomic(path, &self.export_netscape_html())
    }

    pub fn all(&self) -> &[(String, String)] {
        &self.list
    }

    /// Bookmarks whose address or title has every word of `input`.
    pub fn matching(&self, input: &str) -> Vec<Suggestion> {
        let query = input.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.list
            .iter()
            .filter(|(u, t)| query.split_whitespace().all(|w| u.to_lowercase().contains(w) || t.to_lowercase().contains(w)))
            .map(|(u, t)| Suggestion { url: u.clone(), title: t.clone(), tab: None, fill: None, badge: None, kind: SuggestionKind::Bookmark })
            .collect()
    }

    /// Scoped bookmark suggestions for `@bookmarks` (lists up to `n` bookmarks
    /// when `query` is empty, otherwise filters by every word of `query`).
    pub fn matching_scoped(&self, query: &str, n: usize) -> Vec<Suggestion> {
        if query.trim().is_empty() {
            return self
                .list
                .iter()
                .take(n)
                .map(|(u, t)| Suggestion { url: u.clone(), title: t.clone(), tab: None, fill: None, badge: None, kind: SuggestionKind::Bookmark })
                .collect();
        }
        let mut out = self.matching(query);
        out.truncate(n);
        out
    }
}

/// One tab as saved: its back list, the page shown, its forward list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedTab {
    pub back: Vec<String>,
    pub current: String,
    pub forward: Vec<String>,
    pub pinned: bool,
}

/// The open tabs, and which one was shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
}

impl Session {
    fn path() -> Option<PathBuf> {
        directory().map(|d| d.join("session.tsv"))
    }

    /// The session saved last time, if there is one with tabs.
    pub fn load() -> Option<Session> {
        let text = std::fs::read_to_string(Session::path()?).ok()?;
        Some(Session::parse(&text)).filter(|s| !s.tabs.is_empty())
    }

    pub fn save(&self) {
        if let Some(path) = Session::path() {
            let _ = write_atomic(&path, &self.serialize());
        }
    }

    /// A `tab` line starts each tab (`tab active` for the shown one), then
    /// `back`, `current` and `forward` lines with one URL each.
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        for (i, t) in self.tabs.iter().enumerate() {
            out.push_str(if i == self.active { "tab\tactive\n" } else { "tab\n" });
            if t.pinned {
                out.push_str("pinned\t1\n");
            }
            for u in &t.back {
                out.push_str(&format!("back\t{}\n", clean(u)));
            }
            out.push_str(&format!("current\t{}\n", clean(&t.current)));
            for u in &t.forward {
                out.push_str(&format!("forward\t{}\n", clean(u)));
            }
        }
        out
    }

    pub fn parse(text: &str) -> Session {
        let mut s = Session::default();
        for line in text.lines() {
            let (kind, value) = line.split_once('\t').unwrap_or((line, ""));
            match kind {
                "tab" => {
                    if value == "active" {
                        s.active = s.tabs.len();
                    }
                    s.tabs.push(SavedTab::default());
                }
                "pinned" => {
                    if let Some(t) = s.tabs.last_mut() {
                        t.pinned = value == "1";
                    }
                }
                "back" | "current" | "forward" if !value.is_empty() => {
                    let Some(t) = s.tabs.last_mut() else { continue };
                    match kind {
                        "back" => t.back.push(value.to_string()),
                        "current" => t.current = value.to_string(),
                        _ => t.forward.push(value.to_string()),
                    }
                }
                _ => {}
            }
        }
        s.tabs.retain(|t| !t.current.is_empty());
        s.active = s.active.min(s.tabs.len().saturating_sub(1));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    fn history(list: &[(&str, &str, u32, u64)]) -> History {
        let mut h = History::default();
        for &(url, title, visits, last) in list {
            h.visits.insert(url.into(), Visit { url: url.into(), title: title.into(), visits, last });
        }
        h
    }

    #[test]
    fn history_survives_a_round_trip_and_ignores_junk() {
        let mut h = History::default();
        h.record_at("https://example.com/#top", "Exempel\tsida", 100);
        h.record_at("https://example.com/", "", 200);
        h.record_at("about:blank", "Tom", 200);
        let v = &h.visits["https://example.com/"];
        assert_eq!((v.visits, v.last, v.title.as_str()), (2, 200, "Exempel sida"));
        assert_eq!(h.visits.len(), 1);
        let text = h.serialize() + "garbage line\nhttps://x/\tX\tnot-a-number\t1\n";
        assert_eq!(History::parse(&text), h.visits);
    }

    #[test]
    fn frequent_and_recent_sites_rank_first() {
        let now = 100 * DAY;
        let h = history(&[
            ("https://www.moma.org/", "MoMA", 30, now - DAY),
            ("https://mozilla.org/", "Mozilla", 30, now - 90 * DAY),
            ("https://example.com/moma", "About moma", 1, now),
        ]);
        let s = h.suggest_at("mo", &[], 5, now);
        let urls: Vec<&str> = s.iter().map(|s| s.url.as_str()).collect();
        // Both hosts start with "mo"; MoMA is visited more recently.
        assert_eq!(urls, ["https://www.moma.org/", "https://mozilla.org/", "https://example.com/moma"]);
        assert_eq!(h.complete_at("mo", now).as_deref(), Some("moma.org/"));
        assert_eq!(h.complete_at("Moz", now).as_deref(), Some("Mozilla.org/"));
        assert_eq!(h.complete_at("moma.org", now), None, "a whole host is not completed");
        assert_eq!(h.complete_at("mo ma", now), None);
        // Every word must match, in the address or the title.
        let s = h.suggest_at("about moma", &[], 5, now);
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn open_tabs_are_suggested_first() {
        let h = history(&[("https://rust-lang.org/", "Rust", 3, 0)]);
        let tabs = [(2, "https://rust-lang.org/".to_string(), "Rust".to_string())];
        let s = h.suggest_at("rust", &tabs, 5, 0);
        assert_eq!(s.len(), 1, "the open tab is not listed twice");
        assert_eq!(s[0].tab, Some(2));
    }

    #[test]
    fn sessions_round_trip() {
        let s = Session {
            tabs: vec![
                SavedTab { back: vec!["https://a/".into()], current: "https://b/".into(), forward: vec!["https://c/".into()], pinned: true },
                SavedTab { back: vec![], current: "https://d/".into(), forward: vec![], pinned: false },
            ],
            active: 1,
        };
        assert_eq!(Session::parse(&s.serialize()), s);
        // A tab without a page is dropped; the active index stays in range.
        let s = Session::parse("tab\ntab\tactive\nback\thttps://x/\n");
        assert_eq!((s.tabs.len(), s.active), (0, 0));
    }

    #[test]
    fn default_bookmarks_are_well_formed() {
        let defaults = Bookmarks::defaults();
        assert!(defaults.is_empty());
        for (url, title) in &defaults {
            assert!(slop_url::Url::parse(url).is_ok_and(|u| u.scheme() == "https"), "{url}");
            assert!(!title.is_empty() && !title.contains(['\t', '\n']), "{title}");
            assert_eq!(defaults.iter().filter(|(u, _)| u == url).count(), 1, "{url} twice");
        }
        // They survive being written and read back, as after the first change.
        let all = Bookmarks { list: defaults.clone(), path: None };
        assert_eq!(Bookmarks::parse(&all.serialize()), defaults);
    }

    #[test]
    fn bookmarks_toggle_and_match() {
        let mut b = Bookmarks::default();
        assert!(b.toggle("https://rust-lang.org/", "Rust\tProgramming"));
        assert!(b.toggle("https://example.com/", ""));
        assert!(b.contains("https://example.com/"));
        assert_eq!(Bookmarks::parse(&b.serialize()), b.list);
        assert_eq!(b.matching("rust prog").len(), 1);
        assert!(b.matching("").is_empty());
        assert!(!b.toggle("https://example.com/", ""));
        assert_eq!(b.all().len(), 1);
    }

    #[test]
    fn netscape_html_parses_chrome_firefox_brave_formats() {
        // Sample combining Chrome/Brave bookmarks bar + nested folders + Firefox <DD> descriptions,
        // place: smart bookmarks, javascript: bookmarklets, HTML entities, UTF-8, and BOM.
        let sample = "\u{FEFF}<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
            <!-- This is an automatically generated file. -->\n\
            <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
            <TITLE>Bookmarks</TITLE>\n\
            <H1>Bookmarks</H1>\n\
            <DL><p>\n\
                <DT><H3 ADD_DATE=\"1700000000\" LAST_MODIFIED=\"1700000100\" PERSONAL_TOOLBAR_FOLDER=\"true\">Bookmarks Bar</H3>\n\
                <DL><p>\n\
                    <DT><A HREF=\"https://www.rust-lang.org/\" ADD_DATE=\"1700000001\" ICON=\"data:image/png;base64,AAAA\">Rust &amp; Friends &lt;2026&gt;</A>\n\
                    <DT><A HREF=\"https://example.com/search?a=1&amp;b=2\" ADD_DATE=\"1700000002\">Sökning åäö &quot;test&quot;</A>\n\
                    <DD>Firefox description text that must not leak into the title\n\
                    <DT><H3 ADD_DATE=\"1700000003\">Nested Folder</H3>\n\
                    <DL><p>\n\
                        <DT><A HREF=\"http://docs.rs/slop\" ADD_DATE=\"1700000004\">  Docs\n\tMulti-line  </A>\n\
                        <DT><A HREF=\"place:sort=8&amp;maxResults=10\">Most Visited</A>\n\
                        <DT><A HREF=\"javascript:alert(1)\">Bookmarklet</A>\n\
                        <DT><A HREF=\"chrome://settings/\">Chrome Settings</A>\n\
                        <DT><A HREF=\"about:blank\">Blank</A>\n\
                        <DT><A HREF=\"not a valid url\">Broken</A>\n\
                    </DL><p>\n\
                </DL><p>\n\
                <HR>\n\
                <DT><A HREF=\"https://news.ycombinator.com/\"></A>\n\
            </DL><p>\n";

        let parsed = Bookmarks::parse_netscape_html(sample);
        assert_eq!(
            parsed,
            vec![
                ("https://www.rust-lang.org/".to_string(), "Rust & Friends <2026>".to_string()),
                ("https://example.com/search?a=1&b=2".to_string(), "Sökning åäö \"test\"".to_string()),
                ("http://docs.rs/slop".to_string(), "Docs Multi-line".to_string()),
                ("https://news.ycombinator.com/".to_string(), "".to_string()),
            ]
        );
    }

    #[test]
    fn netscape_html_export_and_round_trip_deduplicates() {
        let mut src = Bookmarks::default();
        assert!(src.add("https://rust-lang.org/", "Rust & Cargo <1>"));
        assert!(src.add("https://example.com/?x=1&y=2", "Quote \"Title\" åäö"));
        assert!(src.add("https://bare.example/", ""));
        assert!(!src.add("https://rust-lang.org/", "Duplicate ignored"));

        let html = src.export_netscape_html_at(1_700_000_000);
        assert!(html.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>\n"));
        assert!(html.contains("<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">"));
        assert!(html.contains("HREF=\"https://example.com/?x=1&amp;y=2\""));
        assert!(html.contains("ADD_DATE=\"1700000000\""));
        assert!(html.contains("Rust &amp; Cargo &lt;1&gt;"));

        let mut dst = Bookmarks::default();
        dst.add("https://rust-lang.org/", "Existing Title");
        let summary = dst.import_netscape_html(&html);
        assert_eq!(summary, ImportSummary { added: 2, skipped: 1 });
        assert_eq!(dst.all().len(), 3);
        assert_eq!(dst.all()[0], ("https://rust-lang.org/".to_string(), "Existing Title".to_string()));
        assert_eq!(dst.all()[1], ("https://example.com/?x=1&y=2".to_string(), "Quote \"Title\" åäö".to_string()));
        assert_eq!(dst.all()[2], ("https://bare.example/".to_string(), "".to_string()));

        // Re-importing the exact same HTML adds 0 and skips all 3.
        assert_eq!(dst.import_netscape_html(&html), ImportSummary { added: 0, skipped: 3 });

        // Removing works cleanly.
        assert!(dst.remove("https://bare.example/"));
        assert!(!dst.remove("https://bare.example/"));
        assert_eq!(dst.all().len(), 2);
    }

    #[test]
    fn netscape_html_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("slop-bm-{}", std::process::id()));
        let tsv = dir.join("bookmarks.tsv");
        let export_path = dir.join("bookmarks.html");

        let mut a = Bookmarks { list: Vec::new(), path: Some(tsv.clone()) };
        a.add("https://example.org/page?k=v&z=1", "Example & Co");
        a.add("https://sv.wikipedia.org/wiki/B%C3%A4ver", "Bäver — Wikipedia");
        a.export_netscape_file(&export_path).unwrap();

        let mut b = Bookmarks { list: Vec::new(), path: Some(dir.join("bookmarks2.tsv")) };
        let summary = b.import_netscape_file(&export_path).unwrap();
        assert_eq!(summary, ImportSummary { added: 2, skipped: 0 });
        assert_eq!(b.all(), a.all());
        // Import persisted bookmarks2.tsv atomically.
        let reloaded = Bookmarks::parse(&std::fs::read_to_string(dir.join("bookmarks2.tsv")).unwrap());
        assert_eq!(reloaded, a.all());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn times_read_as_words() {
        assert_eq!(ago_from(1000, 1030), "nyss");
        assert_eq!(ago_from(0, 300), "5 min sedan");
        assert_eq!(ago_from(0, 7300), "2 tim sedan");
        assert_eq!(ago_from(0, DAY + 5), "i går");
        assert_eq!(ago_from(0, 3 * DAY), "3 dagar sedan");
        assert_eq!(ago_from(500, 100), "nyss", "a clock set back is not negative");
    }

    #[test]
    fn files_are_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("slop-profile-{}", std::process::id()));
        let path = dir.join("a.tsv");
        write_atomic(&path, "one").unwrap();
        write_atomic(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert!(!path.with_extension("tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn portable_mode_detects_marker_and_respects_slop_profile_override() {
        let root = std::env::temp_dir().join(format!("slop-portable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let exe = root.join("slopbrowse");

        // Without portable.txt, portable mode is inactive.
        assert_eq!(portable_dir_for_exe(&exe), None);
        assert!(!is_portable_with(None, Some(&exe)));
        assert_ne!(directory_with(None, Some(&exe)), Some(root.join("profile")));

        // A directory named portable.txt must not trigger portable mode.
        std::fs::create_dir_all(root.join(PORTABLE_MARKER)).unwrap();
        assert_eq!(portable_dir_for_exe(&exe), None);
        assert!(!is_portable_with(None, Some(&exe)));
        std::fs::remove_dir(root.join(PORTABLE_MARKER)).unwrap();

        // A portable.txt file next to the binary selects <exe_dir>/profile.
        std::fs::write(root.join(PORTABLE_MARKER), "portable\n").unwrap();
        assert_eq!(portable_dir_for_exe(&exe), Some(root.join("profile")));
        assert!(is_portable_with(None, Some(&exe)));
        assert_eq!(directory_with(None, Some(&exe)), Some(root.join("profile")));

        // Empty SLOP_PROFILE="" falls back to portable mode.
        let empty = std::ffi::OsStr::new("");
        assert!(is_portable_with(Some(empty), Some(&exe)));
        assert_eq!(directory_with(Some(empty), Some(&exe)), Some(root.join("profile")));

        // Explicit SLOP_PROFILE overrides portable mode.
        let custom = root.join("override-profile");
        assert!(!is_portable_with(Some(custom.as_os_str()), Some(&exe)));
        assert_eq!(directory_with(Some(custom.as_os_str()), Some(&exe)), Some(custom));

        let _ = std::fs::remove_dir_all(&root);
    }
}
