//! Per-host persistent Element Zapper rules and custom UserCSS.
//!
//! Stored in the profile directory as:
//! * `usercss.tsv` — one `host<TAB>selector` line per permanently zapped element.
//! * `usercss/<host>.css` (and `usercss/_global.css`) — optional hand-written
//!   user stylesheets injected at the end of the author cascade.

use crate::profile;
use slop_html::{Document, NodeId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Store {
    hidden: HashMap<String, Vec<String>>,
    custom_css: HashMap<String, String>,
    desticky: std::collections::HashSet<String>,
    auto_reader: std::collections::HashSet<String>,
    no_smart_dark: std::collections::HashSet<String>,
}

const DIRECTIVE_DESTICKY: &str = "@desticky";
const DIRECTIVE_AUTO_READER: &str = "@auto-reader";
const DIRECTIVE_NO_SMART_DARK: &str = "@no-smart-dark";

const DESTICKY_CSS: &str = "\
header, nav, footer, [style*=\"position: fixed\"], [style*=\"position:fixed\"], \
[style*=\"position: sticky\"], [style*=\"position:sticky\"], \
.sticky, .fixed, .topbar, .navbar, .cookie-banner { position: static !important; }\n\
html, body { overflow: auto !important; }\n";

const COOKIE_BANNER_CSS: &str = "\
#onetrust-consent-sdk, #onetrust-banner-sdk, .onetrust-pc-dark-filter, \
#CybotCookiebotDialog, #CybotCookiebotDialogBodyUnderlay, \
.qc-cmp2-container, #didomi-host, .didomi-popup-container, \
#truste-consent-track, .truste_overlay, .truste_box_overlay, \
#usercentrics-root, .cky-consent-container, .cky-overlay, \
#cookie-banner, #cookie-notice, #cookie-consent, #cookiebanner, \
.cookie-banner, .cookie-consent, .cookie-notice, .cc-window, .cc-banner, \
#gdpr-banner, .gdpr-banner, #cmpbox, #cmpbox2, .sp_message_container, \
.fc-consent-root, #klaro { display: none !important; }\n\
html.modal-open, body.modal-open, body.didomi-popup-open, body.onetrust-open, \
html.sp-message-open, body.sp-message-open { overflow: auto !important; }\n";

static HIDE_COOKIE_BANNERS: AtomicBool = AtomicBool::new(false);
static SMART_DARK_MODE: AtomicBool = AtomicBool::new(false);

const SMART_DARK_CSS: &str = "\
html, body { background-color: #121418 !important; color: #e4e6eb !important; }\n\
main, article, section, aside, header, footer, nav, div, p, li, td, th, dd, dt, blockquote, pre, code { \
background-color: #161920 !important; color: #e4e6eb !important; border-color: #2f3542 !important; }\n\
a, a:visited { color: #7ab7ff !important; }\n\
input, textarea, select, button { background-color: #1f2430 !important; color: #e4e6eb !important; border-color: #3a4152 !important; }\n\
img, picture, video, canvas, svg { background-color: transparent !important; filter: none !important; }\n";

pub fn set_hide_cookie_banners(enabled: bool) {
    HIDE_COOKIE_BANNERS.store(enabled, Ordering::Relaxed);
}

pub fn hide_cookie_banners() -> bool {
    HIDE_COOKIE_BANNERS.load(Ordering::Relaxed)
}

pub fn set_smart_dark_mode(enabled: bool) {
    SMART_DARK_MODE.store(enabled, Ordering::Relaxed);
}

pub fn smart_dark_mode() -> bool {
    SMART_DARK_MODE.load(Ordering::Relaxed)
}

static STORE: LazyLock<RwLock<Store>> = LazyLock::new(|| RwLock::new(Store::default()));

fn tsv_path() -> Option<PathBuf> {
    profile::directory().map(|d| d.join("usercss.tsv"))
}

fn css_dir() -> Option<PathBuf> {
    profile::directory().map(|d| d.join("usercss"))
}

fn norm_host(host: &str) -> String {
    host.trim().to_ascii_lowercase()
}

impl Store {
    pub fn parse_tsv_into(&mut self, text: &str) {
        for line in text.lines() {
            let Some((host, sel)) = line.split_once('\t') else { continue };
            let h = norm_host(host);
            let s = sel.trim();
            if h.is_empty() || s.is_empty() {
                continue;
            }
            if s == DIRECTIVE_DESTICKY {
                self.desticky.insert(h);
                continue;
            }
            if s == DIRECTIVE_AUTO_READER {
                self.auto_reader.insert(h);
                continue;
            }
            if s == DIRECTIVE_NO_SMART_DARK {
                self.no_smart_dark.insert(h);
                continue;
            }
            let entry = self.hidden.entry(h).or_default();
            if !entry.iter().any(|x| x == s) {
                entry.push(s.to_string());
            }
        }
    }

    pub fn serialize_tsv(&self) -> String {
        let mut hosts: Vec<&String> = self.hidden.keys()
            .chain(self.desticky.iter())
            .chain(self.auto_reader.iter())
            .chain(self.no_smart_dark.iter())
            .collect();
        hosts.sort();
        hosts.dedup();
        let mut out = String::new();
        for h in hosts {
            if self.desticky.contains(h) {
                out.push_str(h);
                out.push('\t');
                out.push_str(DIRECTIVE_DESTICKY);
                out.push('\n');
            }
            if self.auto_reader.contains(h) {
                out.push_str(h);
                out.push('\t');
                out.push_str(DIRECTIVE_AUTO_READER);
                out.push('\n');
            }
            if self.no_smart_dark.contains(h) {
                out.push_str(h);
                out.push('\t');
                out.push_str(DIRECTIVE_NO_SMART_DARK);
                out.push('\n');
            }
            if let Some(sels) = self.hidden.get(h) {
                for s in sels {
                    out.push_str(h);
                    out.push('\t');
                    out.push_str(s);
                    out.push('\n');
                }
            }
        }
        out
    }

    pub fn css_for_host(&self, host: &str) -> String {
        let h = norm_host(host);
        if h.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if let Some(sels) = self.hidden.get(&h).filter(|v| !v.is_empty()) {
            out.push_str(&sels.join(", "));
            out.push_str(" { display: none !important; }\n");
        }
        if self.desticky.contains(&h) {
            out.push_str(DESTICKY_CSS);
        }
        if let Some(global) = self.custom_css.get("_global") {
            out.push_str(global);
            out.push('\n');
        }
        if let Some(site) = self.custom_css.get(&h) {
            out.push_str(site);
            out.push('\n');
        }
        out
    }
}

/// Load `usercss.tsv` and any `usercss/*.css` files from the profile directory.
/// Safe to call before OS sandbox lockdown in renderer processes.
pub fn load() {
    let mut store = Store::default();
    if let Some(path) = tsv_path() {
        if let Ok(text) = std::fs::read_to_string(path) {
            store.parse_tsv_into(&text);
        }
    }
    if let Some(dir) = css_dir() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("css") {
                    if let (Some(stem), Ok(css)) = (path.file_stem().and_then(|s| s.to_str()), std::fs::read_to_string(&path)) {
                        if !css.trim().is_empty() {
                            store.custom_css.insert(norm_host(stem), css);
                        }
                    }
                }
            }
        }
    }
    if let Ok(mut guard) = STORE.write() {
        *guard = store;
    }
}

fn save_locked(store: &Store) {
    if let Some(path) = tsv_path() {
        let _ = profile::write_atomic(&path, &store.serialize_tsv());
    }
}

/// Permanently hide `selector` on `host`. Returns `true` if newly added.
pub fn add_hidden(host: &str, selector: &str) -> bool {
    let h = norm_host(host);
    let s = selector.trim();
    if h.is_empty() || s.is_empty() || s.contains(['\t', '\n', '\r', '{', '}']) {
        return false;
    }
    let Ok(mut guard) = STORE.write() else { return false };
    let list = guard.hidden.entry(h).or_default();
    if list.iter().any(|x| x == s) {
        return false;
    }
    list.push(s.to_string());
    save_locked(&guard);
    true
}

/// Remove all persisted zapped selectors for `host`. Returns how many were removed.
pub fn clear_host(host: &str) -> usize {
    let h = norm_host(host);
    if h.is_empty() {
        return 0;
    }
    let Ok(mut guard) = STORE.write() else { return 0 };
    let n = guard.hidden.remove(&h).map_or(0, |v| v.len());
    if n > 0 {
        save_locked(&guard);
    }
    n
}

/// Combined CSS (cookie-banner reduction + smart dark mode + persisted element-zapper rules + de-sticky + custom per-host/global CSS) for `host`.
pub fn css_for_host(host: &str) -> String {
    css_for_host_with(host, hide_cookie_banners(), smart_dark_mode())
}

fn css_for_host_with(host: &str, hide_cookies: bool, smart_dark: bool) -> String {
    let h = norm_host(host);
    let mut out = String::new();
    if !h.is_empty() && hide_cookies && !matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") && !h.ends_with(".test") {
        out.push_str(COOKIE_BANNER_CSS);
    }
    if let Ok(g) = STORE.read() {
        if !h.is_empty() && smart_dark && !g.no_smart_dark.contains(&h) {
            out.push_str(SMART_DARK_CSS);
        }
        out.push_str(&g.css_for_host(&h));
    }
    out
}

/// Toggle per-host opt-out from Smart Dark Mode. Returns `true` if now exempted.
pub fn toggle_smart_dark_exempt(host: &str) -> bool {
    let h = norm_host(host);
    if h.is_empty() {
        return false;
    }
    let Ok(mut guard) = STORE.write() else { return false };
    let exempt = if guard.no_smart_dark.remove(&h) {
        false
    } else {
        guard.no_smart_dark.insert(h);
        true
    };
    save_locked(&guard);
    exempt
}

/// Toggle de-sticky (unstick fixed/sticky overlays & restore scroll) for `host`.
/// Returns the new enabled state.
pub fn toggle_desticky(host: &str) -> bool {
    let h = norm_host(host);
    if h.is_empty() {
        return false;
    }
    let Ok(mut guard) = STORE.write() else { return false };
    let enabled = if guard.desticky.remove(&h) {
        false
    } else {
        guard.desticky.insert(h);
        true
    };
    save_locked(&guard);
    enabled
}

#[allow(dead_code)]
pub fn is_desticky(host: &str) -> bool {
    let h = norm_host(host);
    STORE.read().is_ok_and(|g| g.desticky.contains(&h))
}

/// Toggle automatic Reader Mode for `host`. Returns the new enabled state.
pub fn toggle_auto_reader(host: &str) -> bool {
    let h = norm_host(host);
    if h.is_empty() {
        return false;
    }
    let Ok(mut guard) = STORE.write() else { return false };
    let enabled = if guard.auto_reader.remove(&h) {
        false
    } else {
        guard.auto_reader.insert(h);
        true
    };
    save_locked(&guard);
    enabled
}

pub fn is_auto_reader(host: &str) -> bool {
    let h = norm_host(host);
    STORE.read().is_ok_and(|g| g.auto_reader.contains(&h))
}

fn is_safe_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Build a reasonably specific, stable CSS selector for a zapped DOM element.
/// Returns `None` if no safe selector can be formed (e.g. bare `<div>` with no id/class).
pub fn selector_for_element(dom: &Document, node: NodeId) -> Option<String> {
    let el = dom.element(node)?;
    let tag = el.name.as_str();
    if matches!(tag, "html" | "body") || !is_safe_ident(tag) {
        return None;
    }
    if let Some(id) = el.attr("id").map(str::trim).filter(|v| is_safe_ident(v)) {
        return Some(format!("{tag}#{id}"));
    }
    let classes: Vec<&str> = el
        .attr("class")
        .map(|c| c.split_whitespace().filter(|tok| is_safe_ident(tok)).take(3).collect())
        .unwrap_or_default();
    if !classes.is_empty() {
        let mut sel = String::from(tag);
        for c in classes {
            sel.push('.');
            sel.push_str(c);
        }
        return Some(sel);
    }
    // Check for a distinctive attribute like `data-testid` or `aria-label` or `role`.
    for attr in ["data-testid", "role"] {
        if let Some(v) = el.attr(attr).map(str::trim).filter(|v| is_safe_ident(v)) {
            return Some(format!("{tag}[{attr}=\"{v}\"]"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_tsv_and_builds_hiding_css() {
        let mut s = Store::default();
        s.hidden.insert("example.com".into(), vec!["div#cookie-banner".into(), "aside.promo".into()]);
        s.desticky.insert("sticky.example".into());
        s.auto_reader.insert("blog.example".into());
        s.custom_css.insert("_global".into(), "body { scroll-behavior: smooth; }".into());
        s.custom_css.insert("example.com".into(), "header { position: static !important; }".into());

        let mut parsed = Store::default();
        parsed.parse_tsv_into(&s.serialize_tsv());
        assert_eq!(parsed.hidden, s.hidden);
        assert_eq!(parsed.desticky, s.desticky);
        assert_eq!(parsed.auto_reader, s.auto_reader);

        let css = s.css_for_host("EXAMPLE.COM");
        assert!(css.contains("div#cookie-banner, aside.promo { display: none !important; }"));
        assert!(css.contains("scroll-behavior: smooth"));
        assert!(css.contains("position: static !important"));
        assert!(s.css_for_host("other.org").contains("scroll-behavior: smooth"));
        assert!(!s.css_for_host("other.org").contains("cookie-banner"));
        assert!(s.css_for_host("sticky.example").contains("position: static !important"));
        assert!(s.css_for_host("sticky.example").contains("overflow: auto !important"));
    }

    #[test]
    fn builds_safe_selectors_for_elements() {
        let dom = slop_html::parse(
            "<html><body><div id='consent-modal'></div><section class='sticky-bar promo-2'></section><div role='dialog'></div><div>plain</div></body></html>",
        );
        let n_id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("id") == Some("consent-modal"))).unwrap();
        assert_eq!(selector_for_element(&dom, n_id).as_deref(), Some("div#consent-modal"));

        let n_cls = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.is_html("section"))).unwrap();
        assert_eq!(selector_for_element(&dom, n_cls).as_deref(), Some("section.sticky-bar.promo-2"));

        let n_role = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("role") == Some("dialog"))).unwrap();
        assert_eq!(selector_for_element(&dom, n_role).as_deref(), Some("div[role=\"dialog\"]"));

        let n_plain = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.is_html("div") && e.attrs.is_empty())).unwrap();
        assert_eq!(selector_for_element(&dom, n_plain), None);
    }

    #[test]
    fn cookie_banner_reduction_respects_toggle() {
        let on = css_for_host_with("news.example", true, false);
        assert!(on.contains("#onetrust-consent-sdk"));
        assert!(on.contains("overflow: auto !important"));

        let off = css_for_host_with("news.example", false, false);
        assert!(!off.contains("#onetrust-consent-sdk"));
    }

    #[test]
    fn smart_dark_mode_preserves_media_and_respects_host_opt_out() {
        let css = css_for_host_with("light.example", false, true);
        assert!(css.contains("#121418"));
        assert!(css.contains("img, picture, video, canvas, svg"));
        assert!(css.contains("filter: none !important"));

        assert!(toggle_smart_dark_exempt("light.example"));
        assert!(!css_for_host_with("light.example", false, true).contains("#121418"));
        assert!(!toggle_smart_dark_exempt("light.example"));
    }
}
