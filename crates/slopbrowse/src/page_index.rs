//! Local full-text search index across visited pages and bookmarks.
//!
//! Stores cleaned visible body text (capped per page and by total entries)
//! atomically in `<profile>/page-index.tsv` so users can find phrases they
//! read days ago without sending anything off-device.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::profile::{self, Bookmarks, History};

/// Maximum UTF-8 bytes of body text retained per indexed page.
pub const MAX_PAGE_TEXT_BYTES: usize = 16 * 1024;

/// Maximum number of pages retained in the local full-text index.
pub const MAX_INDEXED_PAGES: usize = 2_000;

/// Minimum non-empty body length worth indexing (avoids indexing blank stubs).
const MIN_PAGE_TEXT_CHARS: usize = 8;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn clean_field(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn canonical_url(url: &str) -> &str {
    url.split('#').next().unwrap_or(url).trim()
}

fn is_indexable_url(url: &str) -> bool {
    let u = canonical_url(url);
    u.starts_with("http://") || u.starts_with("https://")
}

fn skip_element(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "head"
            | "title"
            | "iframe"
            | "object"
            | "embed"
            | "canvas"
            | "audio"
            | "video"
            | "textarea"
            | "select"
    )
}

fn is_block_separator(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "li"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "tr"
            | "td"
            | "th"
            | "br"
            | "hr"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "nav"
            | "main"
            | "aside"
            | "blockquote"
            | "pre"
            | "dt"
            | "dd"
            | "figcaption"
            | "figure"
            | "caption"
    )
}

/// Extract clean, whitespace-normalized visible body text from a parsed DOM,
/// skipping scripts, styles, hidden elements, and embedded non-text nodes,
/// capped at [`MAX_PAGE_TEXT_BYTES`] on a valid UTF-8 boundary.
pub fn extract_page_text(dom: &slop_html::Document) -> String {
    fn walk(dom: &slop_html::Document, node: slop_html::NodeId, out: &mut String, last_space: &mut bool) {
        if out.len() >= MAX_PAGE_TEXT_BYTES {
            return;
        }
        match &dom.nodes[node].data {
            slop_html::NodeData::Text(t) => {
                for c in t.chars() {
                    if c.is_whitespace() || c.is_control() {
                        if !*last_space && !out.is_empty() {
                            if out.len() + 1 > MAX_PAGE_TEXT_BYTES {
                                return;
                            }
                            out.push(' ');
                            *last_space = true;
                        }
                    } else {
                        let clen = c.len_utf8();
                        if out.len() + clen > MAX_PAGE_TEXT_BYTES {
                            return;
                        }
                        out.push(c);
                        *last_space = false;
                    }
                }
            }
            slop_html::NodeData::Element(el) => {
                let tag = el.name.as_str();
                if skip_element(tag) {
                    return;
                }
                if dom.attribute(node, "hidden").is_some()
                    || dom
                        .attribute(node, "aria-hidden")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
                {
                    return;
                }
                let sep = is_block_separator(tag);
                if sep && !*last_space && !out.is_empty() && out.len() + 1 <= MAX_PAGE_TEXT_BYTES {
                    out.push(' ');
                    *last_space = true;
                }
                for &child in dom.children(node) {
                    walk(dom, child, out, last_space);
                    if out.len() >= MAX_PAGE_TEXT_BYTES {
                        return;
                    }
                }
                if sep && !*last_space && !out.is_empty() && out.len() + 1 <= MAX_PAGE_TEXT_BYTES {
                    out.push(' ');
                    *last_space = true;
                }
            }
            slop_html::NodeData::Document | slop_html::NodeData::DocumentFragment => {
                for &child in dom.children(node) {
                    walk(dom, child, out, last_space);
                    if out.len() >= MAX_PAGE_TEXT_BYTES {
                        return;
                    }
                }
            }
            slop_html::NodeData::Comment(_)
            | slop_html::NodeData::Doctype { .. }
            | slop_html::NodeData::ProcessingInstruction { .. } => {}
        }
    }

    let root = dom.find_element("body").unwrap_or(slop_html::Document::ROOT);
    let mut out = String::new();
    let mut last_space = true;
    walk(dom, root, &mut out, &mut last_space);
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Normalize and cap raw page body text (e.g. arriving over IPC from a renderer).
pub fn normalize_body_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_PAGE_TEXT_BYTES));
    let mut last_space = true;
    for c in raw.chars() {
        if c.is_whitespace() || c.is_control() {
            if !last_space && !out.is_empty() {
                if out.len() + 1 > MAX_PAGE_TEXT_BYTES {
                    break;
                }
                out.push(' ');
                last_space = true;
            }
        } else {
            let clen = c.len_utf8();
            if out.len() + clen > MAX_PAGE_TEXT_BYTES {
                break;
            }
            out.push(c);
            last_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// One indexed web page stored locally in `<profile>/page-index.tsv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedPage {
    pub url: String,
    pub title: String,
    pub text: String,
    /// Unix timestamp (seconds since 1970) when last indexed.
    pub indexed_at: u64,
}

/// Parsed user search query supporting `"quoted phrases"`, `#tag` filters,
/// and plain terms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub tags: Vec<String>,
    pub phrases: Vec<String>,
    pub words: Vec<String>,
}

impl ParsedQuery {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.phrases.is_empty() && self.words.is_empty()
    }

    /// Phrases and words used for snippet extraction and highlighting.
    pub fn highlight_terms(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.phrases.len() + self.words.len());
        out.extend(self.phrases.iter().cloned());
        out.extend(self.words.iter().cloned());
        out
    }
}

/// Parse a search string into `#tag` filters, `"quoted phrases"`, and plain words.
pub fn parse_query(input: &str) -> ParsedQuery {
    let mut q = ParsedQuery::default();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            let phrase = raw.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            if !phrase.is_empty() && !q.phrases.contains(&phrase) {
                q.phrases.push(phrase);
            }
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let token: String = chars[start..i].iter().collect();
            if let Some(tag_raw) = token.strip_prefix('#') {
                let tag = tag_raw.trim_matches('#').to_lowercase();
                if !tag.is_empty() && !q.tags.contains(&tag) {
                    q.tags.push(tag);
                }
            } else {
                let word = token.to_lowercase();
                if !word.is_empty() && !q.words.contains(&word) {
                    q.words.push(word);
                }
            }
        }
    }
    q
}

/// One ranked match from [`PageIndex::search`].
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    /// Contextual excerpt from indexed body text (empty if none available).
    pub snippet: String,
    /// Best known timestamp (indexed or last visited; 0 if bookmark-only).
    pub when: u64,
    pub bookmarked: bool,
    pub tags: Vec<String>,
    pub folder: String,
    pub score: f64,
    /// True when at least one search term/phrase matched inside the page body text.
    pub matched_in_body: bool,
}

/// Local full-text index of visited pages, persisted to `<profile>/page-index.tsv`.
#[derive(Default)]
pub struct PageIndex {
    pages: HashMap<String, IndexedPage>,
    path: Option<PathBuf>,
}

impl PageIndex {
    /// Load `<profile>/page-index.tsv` (or start empty if missing).
    pub fn load() -> Self {
        let path = profile::directory().map(|d| d.join("page-index.tsv"));
        let text = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        Self { pages: Self::parse(&text), path }
    }

    pub fn parse(text: &str) -> HashMap<String, IndexedPage> {
        let mut out = HashMap::new();
        for line in text.lines() {
            let mut f = line.splitn(4, '\t');
            let (Some(url), Some(title), Some(ts), Some(body)) = (f.next(), f.next(), f.next(), f.next()) else {
                continue;
            };
            if !is_indexable_url(url) {
                continue;
            }
            let Ok(indexed_at) = ts.parse::<u64>() else {
                continue;
            };
            let norm_body = normalize_body_text(body);
            if norm_body.chars().count() < MIN_PAGE_TEXT_CHARS {
                continue;
            }
            let key = canonical_url(url).to_string();
            out.insert(
                key.clone(),
                IndexedPage {
                    url: key,
                    title: clean_field(title.trim()),
                    text: norm_body,
                    indexed_at,
                },
            );
        }
        out
    }

    pub fn serialize(&self) -> String {
        let mut list: Vec<&IndexedPage> = self.pages.values().collect();
        list.sort_by(|a, b| b.indexed_at.cmp(&a.indexed_at).then_with(|| a.url.cmp(&b.url)));
        list.iter()
            .map(|p| {
                format!(
                    "{}\t{}\t{}\t{}\n",
                    clean_field(&p.url),
                    clean_field(&p.title),
                    p.indexed_at,
                    clean_field(&p.text)
                )
            })
            .collect()
    }

    pub fn save(&self) {
        if let Some(path) = &self.path {
            let _ = profile::write_atomic(path, &self.serialize());
        }
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    pub fn clear(&mut self) {
        self.pages.clear();
    }

    pub fn remove(&mut self, url: &str) -> bool {
        self.pages.remove(canonical_url(url)).is_some()
    }

    pub fn get(&self, url: &str) -> Option<&IndexedPage> {
        self.pages.get(canonical_url(url))
    }

    /// Record or update the full-text body of a loaded `http(s)` page.
    /// Returns `true` if the index was updated.
    pub fn record(&mut self, url: &str, title: &str, text: &str) -> bool {
        self.record_at(url, title, text, now())
    }

    pub fn record_at(&mut self, url: &str, title: &str, text: &str, when: u64) -> bool {
        if !is_indexable_url(url) {
            return false;
        }
        let body = normalize_body_text(text);
        if body.chars().count() < MIN_PAGE_TEXT_CHARS {
            return false;
        }
        let key = canonical_url(url).to_string();
        let clean_title = clean_field(title.trim());
        let entry = self.pages.entry(key.clone()).or_insert_with(|| IndexedPage {
            url: key,
            title: String::new(),
            text: String::new(),
            indexed_at: 0,
        });
        if !clean_title.is_empty() {
            entry.title = clean_title;
        }
        entry.text = body;
        entry.indexed_at = when;

        if self.pages.len() > MAX_INDEXED_PAGES {
            let mut order: Vec<(u64, String)> =
                self.pages.values().map(|p| (p.indexed_at, p.url.clone())).collect();
            order.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let excess = self.pages.len() - MAX_INDEXED_PAGES;
            for (_, evict_url) in order.into_iter().take(excess) {
                self.pages.remove(&evict_url);
            }
        }
        true
    }

    /// Most recently indexed pages (for empty-query `about:search` / `@pages`).
    pub fn recent(&self, limit: usize) -> Vec<&IndexedPage> {
        let mut list: Vec<&IndexedPage> = self.pages.values().collect();
        list.sort_by(|a, b| b.indexed_at.cmp(&a.indexed_at).then_with(|| a.url.cmp(&b.url)));
        list.truncate(limit);
        list
    }

    /// Return a contextual body-text snippet if `url` is indexed and matches
    /// every phrase/word of `query` in its body text.
    pub fn matching_body_snippet(&self, url: &str, query: &str) -> Option<String> {
        let parsed = parse_query(query);
        let terms = parsed.highlight_terms();
        if terms.is_empty() {
            return None;
        }
        let page = self.get(url)?;
        let body_lower = page.text.to_lowercase();
        if terms.iter().all(|t| body_lower.contains(t.as_str())) {
            Some(build_snippet(&page.text, &terms, 180))
        } else {
            None
        }
    }

    /// Search across all locally indexed pages, bookmarks (including `#tags` and
    /// folders), and browsing history.
    pub fn search(
        &self,
        query: &str,
        bookmarks: &Bookmarks,
        visits: &History,
        limit: usize,
    ) -> Vec<SearchHit> {
        self.search_at(query, bookmarks, visits, limit, now())
    }

    pub fn search_at(
        &self,
        query: &str,
        bookmarks: &Bookmarks,
        visits: &History,
        limit: usize,
        now_ts: u64,
    ) -> Vec<SearchHit> {
        let parsed = parse_query(query);
        if parsed.is_empty() || limit == 0 {
            return Vec::new();
        }
        let highlight_terms = parsed.highlight_terms();

        // Collect all unique candidate canonical URLs from index, bookmarks, and visits.
        let mut candidates: HashSet<String> = HashSet::new();
        for url in self.pages.keys() {
            candidates.insert(url.clone());
        }
        for b in bookmarks.all() {
            candidates.insert(canonical_url(&b.url).to_string());
        }
        for v in visits.recent(5000) {
            candidates.insert(canonical_url(&v.url).to_string());
        }

        // Pre-index bookmark metadata by canonical URL so lookup is O(1).
        let mut bm_meta: HashMap<String, (String, String, Vec<String>)> = HashMap::new();
        for b in bookmarks.all() {
            let key = canonical_url(&b.url).to_string();
            let entry = bm_meta
                .entry(key)
                .or_insert_with(|| (b.title.clone(), b.folder.clone(), Vec::new()));
            if entry.0.is_empty() && !b.title.is_empty() {
                entry.0 = b.title.clone();
            }
            if entry.1.is_empty() && !b.folder.is_empty() {
                entry.1 = b.folder.clone();
            }
            for t in &b.tags {
                if !entry.2.contains(t) {
                    entry.2.push(t.clone());
                }
            }
        }

        // Pre-index visit metadata by canonical URL.
        let mut visit_meta: HashMap<String, (&str, u64)> = HashMap::new();
        for v in visits.recent(5000) {
            visit_meta.insert(canonical_url(&v.url).to_string(), (&v.title, v.last));
        }

        let mut hits = Vec::new();
        for url in candidates {
            let indexed = self.pages.get(&url);
            let bm = bm_meta.get(&url);
            let vis = visit_meta.get(&url);

            let bookmarked = bm.is_some();
            let tags = bm.map(|(_, _, t)| t.clone()).unwrap_or_default();
            let folder = bm.map(|(_, f, _)| f.clone()).unwrap_or_default();

            // Tag filters (`#tag`) require bookmarked pages with matching tags.
            if !parsed.tags.is_empty() {
                let tags_ok = parsed
                    .tags
                    .iter()
                    .all(|req| tags.iter().any(|t| t == req || t.starts_with(req.as_str())));
                if !tags_ok {
                    continue;
                }
            }

            let title = indexed
                .map(|p| p.title.as_str())
                .filter(|t| !t.is_empty())
                .or_else(|| bm.map(|(t, _, _)| t.as_str()).filter(|t| !t.is_empty()))
                .or_else(|| vis.map(|(t, _)| *t).filter(|t| !t.is_empty()))
                .unwrap_or("")
                .to_string();
            let body = indexed.map(|p| p.text.as_str()).unwrap_or("");
            let when = indexed
                .map(|p| p.indexed_at)
                .unwrap_or(0)
                .max(vis.map(|(_, ts)| *ts).unwrap_or(0));

            let url_l = url.to_lowercase();
            let title_l = title.to_lowercase();
            let folder_l = folder.to_lowercase();
            let body_l = body.to_lowercase();

            let mut score = 0.0f64;
            let mut matched_in_body = false;
            let mut all_ok = true;

            for phrase in &parsed.phrases {
                let in_title = title_l.contains(phrase.as_str());
                let in_url = url_l.contains(phrase.as_str());
                let in_body = !body_l.is_empty() && body_l.contains(phrase.as_str());
                if !(in_title || in_url || in_body) {
                    all_ok = false;
                    break;
                }
                if in_title {
                    score += 40.0;
                }
                if in_url {
                    score += 18.0;
                }
                if in_body {
                    matched_in_body = true;
                    let occ = count_occurrences(&body_l, phrase, 5);
                    score += 25.0 + (occ as f64).ln_1p() * 4.0;
                }
            }
            if !all_ok {
                continue;
            }

            for word in &parsed.words {
                let in_title = title_l.contains(word.as_str());
                let in_url = url_l.contains(word.as_str());
                let in_tag = tags.iter().any(|t| t.contains(word.as_str()));
                let in_folder = !folder_l.is_empty() && folder_l.contains(word.as_str());
                let in_body = !body_l.is_empty() && body_l.contains(word.as_str());
                if !(in_title || in_url || in_tag || in_folder || in_body) {
                    all_ok = false;
                    break;
                }
                if in_title {
                    score += 14.0;
                }
                if in_tag {
                    score += 14.0;
                }
                if in_url {
                    score += 8.0;
                }
                if in_folder {
                    score += 6.0;
                }
                if in_body {
                    matched_in_body = true;
                    let occ = count_occurrences(&body_l, word, 8);
                    score += 5.0 + (occ as f64).ln_1p() * 2.5;
                }
            }
            if !all_ok {
                continue;
            }

            // Pure `#tag` query: reward exact tag match.
            for req in &parsed.tags {
                if tags.iter().any(|t| t == req) {
                    score += 20.0;
                } else {
                    score += 10.0;
                }
            }
            if bookmarked {
                score += 6.0;
            }
            if when > 0 {
                let days = now_ts.saturating_sub(when) as f64 / 86_400.0;
                score += 4.0 * 0.5f64.powf(days / 30.0);
            }

            let snippet = if !body.is_empty() {
                build_snippet(body, &highlight_terms, 200)
            } else {
                String::new()
            };

            hits.push(SearchHit {
                url,
                title,
                snippet,
                when,
                bookmarked,
                tags,
                folder,
                score,
                matched_in_body,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.when.cmp(&a.when))
                .then_with(|| a.url.cmp(&b.url))
        });
        hits.truncate(limit);
        hits
    }
}

fn count_occurrences(haystack: &str, needle: &str, cap: usize) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut rest = haystack;
    while count < cap {
        let Some(pos) = rest.find(needle) else {
            break;
        };
        count += 1;
        rest = &rest[pos + needle.len()..];
    }
    count
}

/// Map each char in `s` to its lowercase char sequence, returning the lowered
/// chars plus a parallel `orig_char_idx` array mapping each lowered char back
/// to the char index in `orig`. This guarantees 100% panic-free slicing for all
/// Unicode inputs (including multi-char lowercase expansions like `İ`).
fn lower_with_char_map(orig: &[char]) -> (Vec<char>, Vec<usize>) {
    let mut lower = Vec::with_capacity(orig.len());
    let mut map = Vec::with_capacity(orig.len());
    for (idx, &ch) in orig.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lower.push(lc);
            map.push(idx);
        }
    }
    (lower, map)
}

fn find_char_subslice(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() || from + needle.len() > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Extract a clean, word-boundary-aligned snippet of up to `max_chars`
/// surrounding the earliest matching phrase or word in `text`.
pub fn build_snippet(text: &str, terms: &[String], max_chars: usize) -> String {
    let orig: Vec<char> = text.chars().collect();
    if orig.is_empty() || max_chars == 0 {
        return String::new();
    }
    let (lower, map) = lower_with_char_map(&orig);
    let mut best_char: Option<usize> = None;
    for term in terms {
        let needle: Vec<char> = term.to_lowercase().chars().collect();
        if let Some(pos) = find_char_subslice(&lower, &needle, 0) {
            let orig_idx = map[pos];
            if best_char.is_none_or(|cur| orig_idx < cur) {
                best_char = Some(orig_idx);
            }
        }
    }

    let lead = max_chars / 3;
    let mut start = best_char.map_or(0, |idx| idx.saturating_sub(lead));
    if start > 0 {
        // Nudge forward to a word boundary if one is nearby.
        if let Some(ws) = orig[start..(start + 24).min(orig.len())].iter().position(|c| c.is_whitespace()) {
            start += ws + 1;
        }
    }
    let mut end = (start + max_chars).min(orig.len());
    if end < orig.len() {
        // Trim back to a word boundary if one is nearby.
        let search_from = end.saturating_sub(24).max(start);
        if let Some(rel) = orig[search_from..end].iter().rposition(|c| c.is_whitespace()) {
            end = search_from + rel;
        }
    }

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    let slice: String = orig[start..end].iter().collect();
    out.push_str(slice.trim());
    if end < orig.len() {
        out.push('…');
    }
    out
}

/// Escape `text` for HTML and wrap case-insensitive matches of `query` phrases
/// and words in `<mark>…</mark>`.
pub fn highlight_html(text: &str, query: &str) -> String {
    let parsed = parse_query(query);
    let terms = parsed.highlight_terms();
    let orig: Vec<char> = text.chars().collect();
    if orig.is_empty() {
        return String::new();
    }
    let mut mark = vec![false; orig.len()];
    if !terms.is_empty() {
        let (lower, map) = lower_with_char_map(&orig);
        for term in &terms {
            let needle: Vec<char> = term.to_lowercase().chars().collect();
            if needle.is_empty() {
                continue;
            }
            let mut pos = 0;
            while let Some(found) = find_char_subslice(&lower, &needle, pos) {
                let start_orig = map[found];
                let end_orig = map[found + needle.len() - 1] + 1;
                for flag in &mut mark[start_orig..end_orig.min(orig.len())] {
                    *flag = true;
                }
                pos = found + needle.len();
            }
        }
    }

    let mut out = String::with_capacity(text.len() + 32);
    let mut in_mark = false;
    for (i, &c) in orig.iter().enumerate() {
        if mark[i] && !in_mark {
            out.push_str("<mark>");
            in_mark = true;
        } else if !mark[i] && in_mark {
            out.push_str("</mark>");
            in_mark = false;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    if in_mark {
        out.push_str("</mark>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_page_text_skips_scripts_styles_hidden_and_separates_blocks() {
        let dom = slop_html::parse(
            "<!doctype html><html><head><title>Ignored Title</title><style>body{color:red}</style></head>\
             <body><h1>Bäver &amp; Rust</h1><script>var secret = 42;</script>\
             <p>Första stycket med <b>fet</b> text.</p>\
             <div hidden>Hemlig dold text</div>\
             <div aria-hidden=\"true\">Skärmläsardold</div>\
             <p>Andra stycket om fulltextsökning.</p></body></html>",
        );
        let text = extract_page_text(&dom);
        assert!(text.contains("Bäver & Rust"), "got: {text}");
        assert!(text.contains("Första stycket med fet text."), "got: {text}");
        assert!(text.contains("Andra stycket om fulltextsökning."), "got: {text}");
        assert!(!text.contains("secret"));
        assert!(!text.contains("color:red"));
        assert!(!text.contains("Hemlig dold"));
        assert!(!text.contains("Skärmläsardold"));
        assert!(!text.contains("Ignored Title"));
    }

    #[test]
    fn extract_page_text_caps_at_utf8_boundary() {
        let body = "åäö ".repeat(6000);
        let dom = slop_html::parse(&format!("<!doctype html><body><p>{body}</p></body>"));
        let text = extract_page_text(&dom);
        assert!(text.len() <= MAX_PAGE_TEXT_BYTES);
        assert!(text.len() > MAX_PAGE_TEXT_BYTES - 16);
    }

    #[test]
    fn parse_query_extracts_tags_phrases_and_words() {
        let q = parse_query("#Rust \"zero copy\" memory #docs");
        assert_eq!(q.tags, vec!["rust", "docs"]);
        assert_eq!(q.phrases, vec!["zero copy"]);
        assert_eq!(q.words, vec!["memory"]);
    }

    #[test]
    fn index_persists_evicts_and_ranks_phrases_tags_and_body_text() {
        let mut idx = PageIndex::default();
        assert!(!idx.record_at("about:settings", "Inställningar", "Inställningar sida text", 100));
        assert!(!idx.record_at("https://short.example/", "Short", "tiny", 100));
        assert!(idx.record_at(
            "https://blog.example/rust-jit#sec1",
            "Writing a Baseline JIT",
            "We built a register-allocated x64 JIT compiler with inline caches and zero copy strings for fast execution.",
            1_700_000_100
        ));
        assert!(idx.record_at(
            "https://news.example/beavers",
            "Nordic Wildlife Report",
            "European beavers build impressive dams in northern Swedish rivers during autumn.",
            1_700_000_200
        ));

        // Fragment stripped and TSV round-trip lossless.
        assert_eq!(idx.len(), 2);
        assert!(idx.get("https://blog.example/rust-jit").is_some());
        let reparsed = PageIndex::parse(&idx.serialize());
        assert_eq!(reparsed.len(), 2);
        assert_eq!(reparsed.get("https://blog.example/rust-jit"), idx.get("https://blog.example/rust-jit"));

        let mut bookmarks = Bookmarks::default();
        bookmarks.add_with_tags(
            "https://blog.example/rust-jit",
            "Writing a Baseline JIT",
            "",
            vec!["rust".into(), "compilers".into()],
        );
        let visits = History::default();

        // Exact phrase search in body text finds the page read days ago.
        let phrase_hits = idx.search_at("\"inline caches\"", &bookmarks, &visits, 10, 1_700_500_000);
        assert_eq!(phrase_hits.len(), 1);
        assert_eq!(phrase_hits[0].url, "https://blog.example/rust-jit");
        assert!(phrase_hits[0].matched_in_body);
        assert!(phrase_hits[0].bookmarked);
        assert_eq!(phrase_hits[0].tags, vec!["rust", "compilers"]);
        assert!(phrase_hits[0].snippet.contains("inline caches"));

        // Combined #tag + body word query narrows strictly to tagged bookmarks.
        let tagged = idx.search_at("#rust strings", &bookmarks, &visits, 10, 1_700_500_000);
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].url, "https://blog.example/rust-jit");
        assert!(idx.search_at("#rust beavers", &bookmarks, &visits, 10, 1_700_500_000).is_empty());

        // Plain body search finds non-bookmarked visited page.
        let body_hit = idx.search_at("swedish rivers", &bookmarks, &visits, 10, 1_700_500_000);
        assert_eq!(body_hit.len(), 1);
        assert_eq!(body_hit[0].url, "https://news.example/beavers");
        assert!(!body_hit[0].bookmarked);

        // Removing a URL drops it cleanly.
        assert!(idx.remove("https://news.example/beavers#top"));
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn highlight_html_escapes_and_handles_unicode_safely() {
        // Includes Turkish dotted capital I (İ) whose lowercase expands to 2 chars
        // and HTML special chars to ensure XSS safety + zero panics.
        let text = "İstanbul <script> & Inline Caches in SlopBrowse";
        let html = highlight_html(text, "\"inline caches\"");
        assert!(html.contains("&lt;script&gt; &amp; "));
        assert!(html.contains("<mark>Inline Caches</mark>"), "got: {html}");
    }
}
