//! Power-user helpers: tracking-parameter stripping, URL hierarchy stepping,
//! plain-text URL detection, Markdown link formatting, and the searchable
//! command / tab palette (`Ctrl+K` / `Ctrl+Shift+A`).

use crate::icons::Icon;
use crate::lineedit::LineEdit;
use crate::menu::Command;
use slop_url::Url;

/// Well-known tracking query parameters stripped by "Kopiera ren adress".
const TRACKING_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "twclid",
    "yclid",
    "ttclid",
    "li_fat_id",
    "igshid",
    "mc_cid",
    "mc_eid",
    "si",
    "spm",
    "_hsenc",
    "_hsmi",
    "mkt_tok",
    "vero_id",
    "ck_subscriber_id",
    "oly_enc_id",
    "oly_anon_id",
    "wickedid",
    "ref_src",
    "ref_url",
    "feature",
    "pp",
    "guccounter",
    "guce_referrer",
    "guce_referrer_sig",
    "_openstat",
    "rb_clickid",
    "s_cid",
    "ncid",
    "icid",
    "zanpid",
];

fn is_tracking_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("utm_") || TRACKING_PARAMS.contains(&lower.as_str())
}

/// Remove known tracking parameters from `url`'s query string, returning the
/// cleaned URL and the number of parameters removed.
pub fn strip_tracking_params(url: &Url) -> (Url, usize) {
    let Some(query) = url.query() else {
        return (url.clone(), 0);
    };
    if query.is_empty() {
        return (url.clone(), 0);
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if is_tracking_param(key) {
            removed += 1;
        } else {
            kept.push(pair);
        }
    }
    if removed == 0 {
        return (url.clone(), 0);
    }
    let mut out = url.clone();
    if kept.is_empty() {
        out.set_search("");
    } else {
        out.set_search(&kept.join("&"));
    }
    (out, removed)
}

/// Step one level up in an HTTP(S) URL's path hierarchy (`Alt+↑`):
/// `/a/b/c?x=1#h` → `/a/b`, `/a/b` → `/a`, `/a` → `/`, `/?q=1` → `/`.
/// Returns `None` when already at the bare root (`https://host/`) or non-HTTP.
pub fn url_up_one_level(url: &Url) -> Option<Url> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let path = url.path();
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        // Already at `/`: strip query/fragment if present, otherwise nowhere up.
        if url.query().is_some() || url.fragment().is_some() {
            let mut out = url.clone();
            out.set_search("");
            out.set_hash("");
            return Some(out);
        }
        return None;
    }
    let parent = match trimmed.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &trimmed[..idx],
    };
    let mut out = url.clone();
    out.set_pathname(parent);
    out.set_search("");
    out.set_hash("");
    Some(out)
}

/// Try to interpret plain selected text as a web URL (either explicit
/// `http(s)://…` or a bare domain/path like `sv.wikipedia.org/wiki/Rust`).
pub fn parse_selected_url(text: &str) -> Option<Url> {
    let mut s = text.trim();
    if s.is_empty() || s.len() > 2048 || s.chars().any(char::is_whitespace) {
        return None;
    }
    s = s.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
    // Strip wrapping brackets/quotes common in prose.
    for (open, close) in [('<', '>'), ('(', ')'), ('[', ']'), ('"', '"'), ('\'', '\'')] {
        if s.starts_with(open) && s.ends_with(close) && s.len() > 2 {
            s = &s[open.len_utf8()..s.len() - close.len_utf8()];
        }
    }
    s = s.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let u = Url::parse(s).ok()?;
        return u.host().is_some_and(|h| !h.is_empty()).then_some(u);
    }
    // Reject mailto/other schemes or email addresses.
    if s.contains('@') && !s.contains('/') {
        return None;
    }
    // Split host[:port] from optional /path?query#frag.
    let authority = s.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.split(':').next().unwrap_or("");
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return None;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Url::parse(&format!("http://{s}")).ok();
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let tld = *labels.last()?;
    if !(2..=24).contains(&tld.len()) || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    for label in &labels {
        if label.is_empty() || label.starts_with('-') || label.ends_with('-') || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
    }
    Url::parse(&format!("https://{s}")).ok()
}

/// Format a title and URL as a Markdown link `[Title](url)`.
pub fn markdown_link(title: &str, url: &Url) -> String {
    let collapsed: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let label = if collapsed.is_empty() {
        url.to_string()
    } else {
        collapsed.replace('[', "\\[").replace(']', "\\]")
    };
    format!("[{label}]({url})")
}

/// What kind of entry a Command Palette row represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteKind {
    Tab,
    ClosedTab,
    Bookmark,
    Command,
}

impl PaletteKind {
    pub fn badge(self) -> &'static str {
        match self {
            PaletteKind::Tab => "Flik",
            PaletteKind::ClosedTab => "Stängd",
            PaletteKind::Bookmark => "Bokmärke",
            PaletteKind::Command => "Kommando",
        }
    }
}

/// Action executed when a Command Palette row is chosen.
#[derive(Clone, Debug, PartialEq)]
pub enum PaletteAction {
    SwitchTab(usize),
    ReopenClosed(usize),
    OpenUrl(Url),
    Command(Command),
    RunInput(String),
}

/// One candidate entry in the Command Palette.
#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub kind: PaletteKind,
    pub icon: Icon,
    pub title: String,
    pub subtitle: String,
    pub shortcut: String,
    pub active: bool,
    pub action: PaletteAction,
}

/// Open state of the searchable Command Palette (`Ctrl+K` / `Ctrl+Shift+A`).
pub struct PaletteState {
    pub edit: LineEdit,
    pub all: Vec<PaletteItem>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub hover: Option<usize>,
    pub scroll: usize,
}

/// Maximum rows visible at once inside the palette list.
pub const PALETTE_VISIBLE: usize = 9;

impl PaletteState {
    pub fn new(all: Vec<PaletteItem>, initial: &str) -> Self {
        let mut s = Self {
            edit: LineEdit::new(initial),
            all,
            filtered: Vec::new(),
            selected: 0,
            hover: None,
            scroll: 0,
        };
        s.refilter();
        s
    }

    pub fn refilter(&mut self) {
        let raw = self.edit.text().trim();
        let commands_only = raw.starts_with('>');
        let query = raw.strip_prefix('>').unwrap_or(raw).trim().to_ascii_lowercase();
        let tokens: Vec<&str> = query.split_whitespace().collect();

        let mut scored: Vec<(i32, usize)> = Vec::new();
        for (idx, item) in self.all.iter().enumerate() {
            if commands_only && item.kind != PaletteKind::Command {
                continue;
            }
            if tokens.is_empty() {
                let base = match item.kind {
                    PaletteKind::Tab => 40,
                    PaletteKind::Command => 30,
                    PaletteKind::ClosedTab => 20,
                    PaletteKind::Bookmark => 10,
                };
                scored.push((base, idx));
                continue;
            }
            let title_l = item.title.to_ascii_lowercase();
            let sub_l = item.subtitle.to_ascii_lowercase();
            let badge_l = item.kind.badge().to_ascii_lowercase();
            let mut score = 0i32;
            let mut ok = true;
            for tok in &tokens {
                if let Some(pos) = title_l.find(tok) {
                    score += if pos == 0 { 80 } else { 50 };
                } else if sub_l.contains(tok) {
                    score += 25;
                } else if badge_l.contains(tok) {
                    score += 15;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                // Mild preference for open tabs and commands over bookmarks.
                score += match item.kind {
                    PaletteKind::Tab => 18,
                    PaletteKind::Command => 14,
                    PaletteKind::ClosedTab => 8,
                    PaletteKind::Bookmark => 6,
                };
                scored.push((score, idx));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered = scored.into_iter().map(|(_, i)| i).collect();
        self.selected = 0;
        self.scroll = 0;
        self.hover = None;
    }

    pub fn visible_count(&self) -> usize {
        if self.filtered.is_empty() && !self.edit.text().trim().is_empty() {
            1
        } else {
            self.filtered.len()
        }
    }

    pub fn step(&mut self, delta: isize) {
        let len = self.visible_count();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.ensure_visible();
    }

    pub fn ensure_visible(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + PALETTE_VISIBLE {
            self.scroll = self.selected + 1 - PALETTE_VISIBLE;
        }
    }

    pub fn chosen_action(&self, row: usize) -> Option<PaletteAction> {
        if let Some(&idx) = self.filtered.get(row) {
            return self.all.get(idx).map(|item| item.action.clone());
        }
        let q = self.edit.text().trim();
        if self.filtered.is_empty() && !q.is_empty() && row == 0 {
            return Some(PaletteAction::RunInput(q.strip_prefix('>').unwrap_or(q).trim().to_string()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracking_params_and_preserves_functional_ones() {
        let u = Url::parse("https://example.com/watch?v=dQw4w9WgXcQ&utm_source=twitter&si=abc123&t=42&fbclid=xyz#sec").unwrap();
        let (clean, removed) = strip_tracking_params(&u);
        assert_eq!(removed, 3);
        assert_eq!(clean.to_string(), "https://example.com/watch?v=dQw4w9WgXcQ&t=42#sec");

        let only_tracking = Url::parse("https://news.example.se/art?utm_campaign=fall&gclid=123").unwrap();
        let (clean2, removed2) = strip_tracking_params(&only_tracking);
        assert_eq!(removed2, 2);
        assert_eq!(clean2.to_string(), "https://news.example.se/art");

        let untouched = Url::parse("https://example.com/search?q=rust").unwrap();
        let (clean3, removed3) = strip_tracking_params(&untouched);
        assert_eq!(removed3, 0);
        assert_eq!(clean3, untouched);
    }

    #[test]
    fn url_up_steps_cleanly_to_root() {
        let u = Url::parse("https://github.com/user/repo/issues/42?tab=1#top").unwrap();
        let u1 = url_up_one_level(&u).unwrap();
        assert_eq!(u1.to_string(), "https://github.com/user/repo/issues");
        let u2 = url_up_one_level(&u1).unwrap();
        assert_eq!(u2.to_string(), "https://github.com/user/repo");
        let u3 = url_up_one_level(&u2).unwrap();
        assert_eq!(u3.to_string(), "https://github.com/user");
        let u4 = url_up_one_level(&u3).unwrap();
        assert_eq!(u4.to_string(), "https://github.com/");
        assert_eq!(url_up_one_level(&u4), None);

        let root_q = Url::parse("https://example.com/?q=1").unwrap();
        assert_eq!(url_up_one_level(&root_q).unwrap().to_string(), "https://example.com/");
        assert_eq!(url_up_one_level(&Url::parse("about:settings").unwrap()), None);
    }

    #[test]
    fn detects_plain_text_urls_in_selection() {
        assert_eq!(parse_selected_url("https://rust-lang.org/learn").unwrap().to_string(), "https://rust-lang.org/learn");
        assert_eq!(parse_selected_url("(sv.wikipedia.org/wiki/Rust).").unwrap().to_string(), "https://sv.wikipedia.org/wiki/Rust");
        assert_eq!(parse_selected_url("localhost:3000/api").unwrap().to_string(), "http://localhost:3000/api");
        assert_eq!(parse_selected_url("hello world"), None);
        assert_eq!(parse_selected_url("3.14"), None);
        assert_eq!(parse_selected_url("user@example.com"), None);
    }

    #[test]
    fn formats_markdown_links_safely() {
        let u = Url::parse("https://example.com/a").unwrap();
        assert_eq!(markdown_link("Hello [world]\n  test", &u), "[Hello \\[world\\] test](https://example.com/a)");
        assert_eq!(markdown_link("   ", &u), "[https://example.com/a](https://example.com/a)");
    }

    #[test]
    fn palette_filters_tabs_and_commands() {
        let items = vec![
            PaletteItem { kind: PaletteKind::Tab, icon: Icon::Tab, title: "Oganesson – Wikipedia".into(), subtitle: "sv.wikipedia.org".into(), shortcut: String::new(), active: true, action: PaletteAction::SwitchTab(0) },
            PaletteItem { kind: PaletteKind::Command, icon: Icon::Settings, title: "Sortera flikar efter domän".into(), subtitle: String::new(), shortcut: String::new(), active: false, action: PaletteAction::Command(Command::SortTabsByDomain) },
        ];
        let mut p = PaletteState::new(items, "");
        assert_eq!(p.filtered.len(), 2);
        p.edit = LineEdit::new(">sort");
        p.refilter();
        assert_eq!(p.filtered, vec![1]);
        p.edit = LineEdit::new("wiki");
        p.refilter();
        assert_eq!(p.filtered, vec![0]);
    }
}
