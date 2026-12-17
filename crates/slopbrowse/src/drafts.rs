//! Form & textarea draft recovery ("never lose typed text" across accidental
//! navigation, reload, or browser crash).
//!
//! Persists non-password `<textarea>` and text `<input>` drafts keyed by
//! `(url_without_fragment, field_key)` in `<profile>/drafts.tsv`.

use crate::{forms, profile};
use slop_html::{Document, NodeId};
use slop_url::Url;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, RwLock};

const MAX_ENTRIES: usize = 256;
const MAX_VALUE_LEN: usize = 32 * 1024;

static STORE: LazyLock<RwLock<DraftStore>> = LazyLock::new(|| RwLock::new(DraftStore::default()));

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct DraftStore {
    /// `(url_key, field_key) -> value`
    entries: HashMap<(String, String), String>,
}

fn path() -> Option<PathBuf> {
    profile::directory().map(|d| d.join("drafts.tsv"))
}

fn url_key(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(url.without_fragment().to_string())
}

fn escape(s: &str) -> String {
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

fn unescape(s: &str) -> String {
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

fn has_sensitive_autocomplete(val: &str) -> bool {
    val.split_ascii_whitespace().any(|tok| {
        let t = tok.to_ascii_lowercase();
        t == "off"
            || t == "one-time-code"
            || t == "current-password"
            || t == "new-password"
            || t.starts_with("cc-")
    })
}

fn ancestor_form_disables_autocomplete(dom: &Document, mut node: NodeId) -> bool {
    while let Some(parent) = dom.nodes.get(node).and_then(|n| n.parent) {
        if let Some(el) = dom.element(parent) {
            if el.is_html("form") {
                if let Some(ac) = el.attr("autocomplete") {
                    if ac.trim().eq_ignore_ascii_case("off") {
                        return true;
                    }
                }
                break;
            }
        }
        node = parent;
    }
    false
}

fn is_draftable(dom: &Document, node: NodeId) -> bool {
    let Some(el) = dom.element(node) else { return false };
    if el.attr("autocomplete").is_some_and(has_sensitive_autocomplete) {
        return false;
    }
    if ancestor_form_disables_autocomplete(dom, node) {
        return false;
    }
    if el.is_html("textarea") {
        return true;
    }
    if el.is_html("input") {
        let ty = el.attr("type").unwrap_or("text").trim().to_ascii_lowercase();
        // Never persist passwords, hidden fields, or non-text controls.
        return matches!(ty.as_str(), "" | "text" | "email" | "search" | "url" | "tel");
    }
    false
}

fn collect_draftable_fields(dom: &Document) -> Vec<(NodeId, String)> {
    let mut out = Vec::new();
    let mut ordinal = 0usize;
    for id in 0..dom.nodes.len() {
        if !is_draftable(dom, id) {
            continue;
        }
        let el = dom.element(id).unwrap();
        let key = if let Some(name) = el.attr("name").map(str::trim).filter(|s| !s.is_empty()) {
            format!("name:{name}")
        } else if let Some(id_attr) = el.attr("id").map(str::trim).filter(|s| !s.is_empty()) {
            format!("id:{id_attr}")
        } else {
            format!("{}#{ordinal}", el.name)
        };
        ordinal += 1;
        out.push((id, key));
    }
    out
}

impl DraftStore {
    pub fn parse(text: &str) -> Self {
        let mut store = Self::default();
        for line in text.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(u), Some(k), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if !u.is_empty() && !k.is_empty() {
                store.entries.insert((u.to_string(), k.to_string()), unescape(v));
            }
        }
        store
    }

    pub fn serialize(&self) -> String {
        let mut keys: Vec<&(String, String)> = self.entries.keys().collect();
        keys.sort();
        let mut out = String::new();
        for k in keys {
            if let Some(v) = self.entries.get(k) {
                out.push_str(&k.0);
                out.push('\t');
                out.push_str(&k.1);
                out.push('\t');
                out.push_str(&escape(v));
                out.push('\n');
            }
        }
        out
    }

    pub fn save_dom(&mut self, url: &Url, dom: &Document) -> bool {
        let Some(uk) = url_key(url) else { return false };
        let mut changed = false;
        for (node, fk) in collect_draftable_fields(dom) {
            let val = forms::value(dom, node);
            if val.trim().is_empty() {
                if self.entries.remove(&(uk.clone(), fk)).is_some() {
                    changed = true;
                }
            } else if val.len() <= MAX_VALUE_LEN {
                let key = (uk.clone(), fk);
                if self.entries.get(&key).map(String::as_str) != Some(val.as_str()) {
                    if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&key) {
                        if let Some(first) = self.entries.keys().next().cloned() {
                            self.entries.remove(&first);
                        }
                    }
                    self.entries.insert(key, val);
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn restore_dom(&self, url: &Url, dom: &mut Document) -> usize {
        let Some(uk) = url_key(url) else { return 0 };
        let fields = collect_draftable_fields(dom);
        let mut restored = 0usize;
        for (node, fk) in fields {
            if let Some(saved) = self.entries.get(&(uk.clone(), fk)) {
                if forms::value(dom, node).is_empty() && !saved.is_empty() {
                    forms::set_value(dom, node, saved);
                    restored += 1;
                }
            }
        }
        restored
    }

    pub fn clear_url(&mut self, url: &Url) -> bool {
        let Some(uk) = url_key(url) else { return false };
        let before = self.entries.len();
        self.entries.retain(|(u, _), _| u != &uk);
        self.entries.len() != before
    }
}

impl DraftStore {
    /// Save this draft store encrypted at rest using the profile vault (`SLOPV1`).
    pub fn save_to(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let plain = self.serialize();
        let sealed = slop_net::vault::seal_for_file(path, &plain)?;
        profile::write_atomic(path, &sealed)
    }

    /// Load a draft store from disk, decrypting `SLOPV1` (or migrating legacy plaintext).
    /// Returns `None` if the file does not exist or fails authentication.
    pub fn load_from(path: &std::path::Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let plain = slop_net::vault::open_for_file(path, &raw)?;
        Some(Self::parse(&plain))
    }
}

fn persist_locked(store: &DraftStore) {
    if let Some(p) = path() {
        let _ = store.save_to(&p);
    }
}

pub fn load() {
    if let Some(p) = path() {
        if let Some(loaded) = DraftStore::load_from(&p) {
            if let Ok(mut g) = STORE.write() {
                *g = loaded;
            }
        }
    }
}

pub fn save_dom_drafts(url: &Url, dom: &Document) {
    if let Ok(mut g) = STORE.write() {
        if g.save_dom(url, dom) {
            persist_locked(&g);
        }
    }
}

pub fn restore_dom_drafts(url: &Url, dom: &mut Document) -> usize {
    STORE.read().map(|g| g.restore_dom(url, dom)).unwrap_or(0)
}

pub fn clear_url(url: &Url) {
    if let Ok(mut g) = STORE.write() {
        if g.clear_url(url) {
            persist_locked(&g);
        }
    }
}

pub fn clear_all() {
    if let Ok(mut g) = STORE.write() {
        if !g.entries.is_empty() {
            g.entries.clear();
            persist_locked(&g);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_restores_and_clears_drafts_skipping_passwords() {
        let url = Url::parse("https://forum.example/thread/42#bottom").unwrap();
        let html = "<html><body><form>\
            <input name='title' type='text'>\
            <textarea name='body'></textarea>\
            <input name='secret' type='password'>\
            </form></body></html>";

        let mut dom = slop_html::parse(html);
        let title_id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("name") == Some("title"))).unwrap();
        let body_id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("name") == Some("body"))).unwrap();
        let pass_id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("name") == Some("secret"))).unwrap();

        forms::set_value(&mut dom, title_id, "My draft");
        forms::set_value(&mut dom, body_id, "Line 1\nLine 2\twith tab");
        forms::set_value(&mut dom, pass_id, "hunter2");

        let mut store = DraftStore::default();
        assert!(store.save_dom(&url, &dom));
        // Roundtrip through TSV serialization.
        let mut reloaded = DraftStore::parse(&store.serialize());

        let mut fresh_dom = slop_html::parse(html);
        assert_eq!(reloaded.restore_dom(&url, &mut fresh_dom), 2);
        assert_eq!(forms::value(&fresh_dom, title_id), "My draft");
        assert_eq!(forms::value(&fresh_dom, body_id), "Line 1\nLine 2\twith tab");
        assert_eq!(forms::value(&fresh_dom, pass_id), "");

        assert!(reloaded.clear_url(&url));
        let mut after_submit = slop_html::parse(html);
        assert_eq!(reloaded.restore_dom(&url, &mut after_submit), 0);
    }

    #[test]
    fn skips_autocomplete_off_and_credit_card_fields() {
        let url = Url::parse("https://shop.example/checkout").unwrap();
        let html = "<html><body>\
            <form>\
              <input name='note' type='text'>\
              <input name='pin' type='text' autocomplete='off'>\
              <input name='card' type='text' autocomplete='billing cc-number'>\
              <input name='cvv' type='text' autocomplete='cc-csc'>\
              <input name='otp' type='text' autocomplete='one-time-code'>\
              <textarea name='priv' autocomplete='off'></textarea>\
            </form>\
            <form autocomplete='off'>\
              <input name='form_secret' type='text'>\
              <textarea name='form_area'></textarea>\
            </form>\
            </body></html>";
        let mut dom = slop_html::parse(html);
        for name in ["note", "pin", "card", "cvv", "otp", "priv", "form_secret", "form_area"] {
            let id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("name") == Some(name))).unwrap();
            forms::set_value(&mut dom, id, "SENSITIVE_VALUE");
        }
        let mut store = DraftStore::default();
        assert!(store.save_dom(&url, &dom));
        assert_eq!(store.entries.len(), 1, "only plain 'note' should be drafted: {:?}", store.entries);
        assert!(store.entries.contains_key(&(url.to_string(), "name:note".to_string())));
    }

    #[test]
    fn drafts_are_encrypted_on_disk_and_reject_tampering() {
        let dir = std::env::temp_dir().join(format!("slop-drafts-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("drafts.tsv");

        let url = Url::parse("https://notes.example/edit").unwrap();
        let mut dom = slop_html::parse("<html><body><textarea name='msg'></textarea></body></html>");
        let id = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.is_html("textarea"))).unwrap();
        forms::set_value(&mut dom, id, "PRIVATE_DRAFT_BODY_12345");

        let mut store = DraftStore::default();
        assert!(store.save_dom(&url, &dom));
        store.save_to(&path).expect("save encrypted drafts");

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with(slop_net::vault::VAULT_HEADER));
        assert!(!raw.contains("PRIVATE_DRAFT_BODY_12345"), "draft plaintext must not appear on disk");

        let loaded = DraftStore::load_from(&path).expect("decrypt drafts");
        assert_eq!(loaded, store);

        // Tampered file must be rejected.
        let mut lines: Vec<String> = raw.lines().map(String::from).collect();
        let last = lines.last_mut().unwrap();
        last.replace_range(0..1, if last.starts_with('0') { "1" } else { "0" });
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        assert!(DraftStore::load_from(&path).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
