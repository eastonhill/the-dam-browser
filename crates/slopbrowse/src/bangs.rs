//! Address-bar search `!bangs` (`!w`, `!yt`, `!gh`, `!r`, `!ddg`, `!mdn`, …)
//! and `@keyword` scopes (`@tabs`, `@bookmarks`, `@history`).
//!
//! Bangs work either as a leading prefix (`!w rust`) or trailing suffix
//! (`rust !w`), case-insensitively, and a bare bang (`!gh`) opens that site's
//! landing page. `@keyword` prefixes narrow the address-bar dropdown to open
//! tabs, saved bookmarks, or browsing history without falling back to a web
//! search.

use crate::page_index::PageIndex;
use crate::profile::{Bookmarks, History, Suggestion, SuggestionKind};
use crate::settings;

/// Maximum rows shown in a scoped `@tabs` / `@bookmarks` / `@history` dropdown.
pub const MAX_SCOPED_SUGGESTIONS: usize = 8;

/// Maximum rows shown in the default (unscoped) dropdown before the search row.
pub const MAX_UNSCOPED_SUGGESTIONS: usize = 6;

/// One built-in search `!bang`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bang {
    /// Primary trigger without the leading `!` (lowercase ASCII).
    pub trigger: &'static str,
    /// Additional accepted triggers without the leading `!` (lowercase ASCII).
    pub aliases: &'static [&'static str],
    /// Display name shown in suggestions and help text.
    pub name: &'static str,
    /// Search URL prefix to which the form-encoded query is appended.
    pub search_url: &'static str,
    /// Landing page opened when the bang is submitted with no search terms.
    pub home_url: &'static str,
}

impl Bang {
    /// Whether `token` (without leading `!`) matches this bang's primary
    /// trigger or any alias, ASCII case-insensitively.
    pub fn matches_trigger(&self, token: &str) -> bool {
        self.trigger.eq_ignore_ascii_case(token)
            || self.aliases.iter().any(|a| a.eq_ignore_ascii_case(token))
    }

    /// Whether this bang's primary trigger or any alias starts with `prefix`
    /// (without leading `!`, ASCII case-insensitively).
    pub fn starts_with_prefix(&self, prefix: &str) -> bool {
        let p = prefix.to_ascii_lowercase();
        self.trigger.starts_with(&p) || self.aliases.iter().any(|a| a.starts_with(&p))
    }
}

/// Built-in search `!bangs`, ordered with the core shortcuts first so typing
/// `!` surfaces the most common bangs immediately.
pub const BUILTIN_BANGS: &[Bang] = &[
    Bang {
        trigger: "w",
        aliases: &["wiki", "wikipedia"],
        name: "Wikipedia",
        search_url: "https://en.wikipedia.org/w/index.php?search=",
        home_url: "https://en.wikipedia.org/",
    },
    Bang {
        trigger: "yt",
        aliases: &["youtube"],
        name: "YouTube",
        search_url: "https://www.youtube.com/results?search_query=",
        home_url: "https://www.youtube.com/",
    },
    Bang {
        trigger: "gh",
        aliases: &["github"],
        name: "GitHub",
        search_url: "https://github.com/search?q=",
        home_url: "https://github.com/",
    },
    Bang {
        trigger: "r",
        aliases: &["reddit"],
        name: "Reddit",
        search_url: "https://www.reddit.com/search/?q=",
        home_url: "https://www.reddit.com/",
    },
    Bang {
        trigger: "ddg",
        aliases: &["duckduckgo"],
        name: "DuckDuckGo",
        search_url: "https://html.duckduckgo.com/html/?q=",
        home_url: "https://html.duckduckgo.com/html/",
    },
    Bang {
        trigger: "mdn",
        aliases: &[],
        name: "MDN Web Docs",
        search_url: "https://developer.mozilla.org/en-US/search?q=",
        home_url: "https://developer.mozilla.org/",
    },
    Bang {
        trigger: "wsv",
        aliases: &["svw", "svwiki"],
        name: "Wikipedia (SV)",
        search_url: "https://sv.wikipedia.org/w/index.php?search=",
        home_url: "https://sv.wikipedia.org/",
    },
    Bang {
        trigger: "g",
        aliases: &["google"],
        name: "Google",
        search_url: "https://www.google.com/search?q=",
        home_url: "https://www.google.com/",
    },
    Bang {
        trigger: "b",
        aliases: &["bing"],
        name: "Bing",
        search_url: "https://www.bing.com/search?q=",
        home_url: "https://www.bing.com/",
    },
    Bang {
        trigger: "sp",
        aliases: &["startpage"],
        name: "Startpage",
        search_url: "https://www.startpage.com/do/search?q=",
        home_url: "https://www.startpage.com/",
    },
    Bang {
        trigger: "crates",
        aliases: &["rs", "crate"],
        name: "crates.io",
        search_url: "https://crates.io/search?q=",
        home_url: "https://crates.io/",
    },
    Bang {
        trigger: "docs",
        aliases: &["docsrs"],
        name: "docs.rs",
        search_url: "https://docs.rs/releases/search?query=",
        home_url: "https://docs.rs/",
    },
    Bang {
        trigger: "npm",
        aliases: &[],
        name: "npm",
        search_url: "https://www.npmjs.com/search?q=",
        home_url: "https://www.npmjs.com/",
    },
    Bang {
        trigger: "so",
        aliases: &["stackoverflow"],
        name: "Stack Overflow",
        search_url: "https://stackoverflow.com/search?q=",
        home_url: "https://stackoverflow.com/",
    },
    Bang {
        trigger: "hn",
        aliases: &[],
        name: "Hacker News",
        search_url: "https://hn.algolia.com/?q=",
        home_url: "https://news.ycombinator.com/",
    },
    Bang {
        trigger: "maps",
        aliases: &["osm"],
        name: "OpenStreetMap",
        search_url: "https://www.openstreetmap.org/search?query=",
        home_url: "https://www.openstreetmap.org/",
    },
    Bang {
        trigger: "arch",
        aliases: &["aw"],
        name: "ArchWiki",
        search_url: "https://wiki.archlinux.org/index.php?search=",
        home_url: "https://wiki.archlinux.org/",
    },
    Bang {
        trigger: "pypi",
        aliases: &[],
        name: "PyPI",
        search_url: "https://pypi.org/search/?q=",
        home_url: "https://pypi.org/",
    },
];

/// Scoped address-bar search modes triggered by `@keyword` prefixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeywordScope {
    /// `@tabs` (`@tab`): search and switch to open tabs.
    Tabs,
    /// `@bookmarks` (`@bookmark`, `@bm`, `@b`): search saved bookmarks and `#tags`.
    Bookmarks,
    /// `@history` (`@hist`, `@h`): search browsing history.
    History,
    /// `@pages` (`@page`, `@text`, `@search`): full-text search across visited pages and bookmarks.
    Pages,
}

impl KeywordScope {
    pub const ALL: [KeywordScope; 4] = [
        KeywordScope::Tabs,
        KeywordScope::Bookmarks,
        KeywordScope::History,
        KeywordScope::Pages,
    ];

    pub fn keyword(self) -> &'static str {
        match self {
            KeywordScope::Tabs => "@tabs",
            KeywordScope::Bookmarks => "@bookmarks",
            KeywordScope::History => "@history",
            KeywordScope::Pages => "@pages",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            KeywordScope::Tabs => "Sök bland öppna flikar",
            KeywordScope::Bookmarks => "Sök bland bokmärken och #taggar",
            KeywordScope::History => "Sök i historiken",
            KeywordScope::Pages => "Fulltextsök i besökta sidor och bokmärken",
        }
    }

    pub fn kind(self) -> SuggestionKind {
        match self {
            KeywordScope::Tabs => SuggestionKind::Tab,
            KeywordScope::Bookmarks => SuggestionKind::Bookmark,
            KeywordScope::History => SuggestionKind::History,
            KeywordScope::Pages => SuggestionKind::Search,
        }
    }

    fn matches_prefix(self, prefix_after_at: &str) -> bool {
        let p = prefix_after_at.to_ascii_lowercase();
        let kw = &self.keyword()[1..];
        kw.starts_with(&p)
    }
}

/// Result of matching a `!bang` in address-bar input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BangMatch<'a> {
    pub bang: &'static Bang,
    /// Trimmed query terms with the bang token removed (empty for bare `!w`).
    pub query: String,
    /// Original trigger token matched, without the leading `!`.
    pub matched_trigger: &'a str,
}

impl BangMatch<'_> {
    /// Expand into the full target URL (search URL if `query` is non-empty,
    /// otherwise the bang's home URL).
    pub fn expand_url(&self) -> String {
        if self.query.is_empty() {
            self.bang.home_url.to_string()
        } else {
            format!("{}{}", self.bang.search_url, query_encode(&self.query))
        }
    }
}

/// Result of matching a `@keyword` scope prefix in address-bar input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeywordMatch<'a> {
    pub scope: KeywordScope,
    /// Filter query following the keyword (trimmed).
    pub query: &'a str,
}

/// Encode text for a query string value (`application/x-www-form-urlencoded`).
pub fn query_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Look up a built-in bang by trigger or alias (without the leading `!`).
pub fn lookup_bang(trigger: &str) -> Option<&'static Bang> {
    if trigger.is_empty() {
        return None;
    }
    BUILTIN_BANGS.iter().find(|b| b.matches_trigger(trigger))
}

/// Parse a leading (`!w rust`) or trailing (`rust !w`) bang from `input`.
/// Returns `None` for unknown bangs or plain text without a valid bang token.
pub fn parse_bang(input: &str) -> Option<BangMatch<'_>> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }

    // Leading bang: `!w rust` or bare `!w`.
    let (first, rest) = match s.char_indices().find(|(_, c)| c.is_whitespace()) {
        Some((i, _)) => (&s[..i], s[i..].trim()),
        None => (s, ""),
    };
    if let Some(trig) = first.strip_prefix('!')
        && let Some(bang) = lookup_bang(trig)
    {
        return Some(BangMatch {
            bang,
            query: rest.to_string(),
            matched_trigger: trig,
        });
    }

    // Trailing bang: `rust programming !w` (requires non-empty text before it).
    if let Some((i, ch)) = s.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
        let before = s[..i].trim();
        let last = &s[i + ch.len_utf8()..];
        if !before.is_empty()
            && let Some(trig) = last.strip_prefix('!')
            && let Some(bang) = lookup_bang(trig)
        {
            return Some(BangMatch {
                bang,
                query: before.to_string(),
                matched_trigger: trig,
            });
        }
    }

    None
}

/// Parse a leading `@keyword` scope prefix (`@tabs`, `@bookmarks`, `@history`
/// and their aliases) from `input`.
pub fn parse_keyword(input: &str) -> Option<KeywordMatch<'_>> {
    let s = input.trim();
    if !s.starts_with('@') {
        return None;
    }
    let (first, rest) = match s.char_indices().find(|(_, c)| c.is_whitespace()) {
        Some((i, _)) => (&s[..i], s[i..].trim()),
        None => (s, ""),
    };
    let scope = match first[1..].to_ascii_lowercase().as_str() {
        "tabs" | "tab" => KeywordScope::Tabs,
        "bookmarks" | "bookmark" | "bm" | "b" => KeywordScope::Bookmarks,
        "history" | "hist" | "h" => KeywordScope::History,
        "pages" | "page" | "text" | "search" => KeywordScope::Pages,
        _ => return None,
    };
    Some(KeywordMatch { scope, query: rest })
}

/// Whether `s` begins with an explicit URI scheme (`http://`, `https://`,
/// `about:`, `file:`, `data:`, `mailto:`, or any RFC 3986 `<scheme>://`).
pub fn has_explicit_scheme(s: &str) -> bool {
    if ["about:", "file:", "data:", "mailto:"].iter().any(|p| s.starts_with(p)) {
        return true;
    }
    s.split_once("://").is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

/// Match open tabs against whitespace-separated query words (empty query
/// matches all open tabs), returning up to `limit` `SuggestionKind::Tab` rows.
pub fn filter_tabs(query: &str, tabs: &[(usize, String, String)], limit: usize) -> Vec<Suggestion> {
    let q = query.trim().to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();
    tabs.iter()
        .filter(|(_, url, title)| {
            if words.is_empty() {
                return true;
            }
            let url_l = url.to_lowercase();
            let title_l = title.to_lowercase();
            words.iter().all(|w| url_l.contains(w) || title_l.contains(w))
        })
        .take(limit)
        .map(|(i, url, title)| Suggestion {
            url: url.clone(),
            title: title.clone(),
            tab: Some(*i),
            fill: None,
            badge: None,
            kind: SuggestionKind::Tab,
        })
        .collect()
}

/// Format a local full-text search hit as an address-bar suggestion.
fn hit_to_suggestion(hit: crate::page_index::SearchHit) -> Suggestion {
    let base_title = if hit.title.is_empty() {
        crate::profile::typed_form(&hit.url).to_string()
    } else {
        hit.title
    };
    let title = if hit.matched_in_body && !hit.snippet.is_empty() {
        let short: String = hit.snippet.chars().take(76).collect();
        format!("{base_title} — {short}")
    } else {
        base_title
    };
    let badge = if let Some(tag) = hit.tags.first() {
        Some(format!("#{tag}"))
    } else if hit.matched_in_body {
        Some("Text".to_string())
    } else {
        None
    };
    Suggestion {
        url: hit.url,
        title,
        tab: None,
        fill: None,
        badge,
        kind: if hit.bookmarked { SuggestionKind::Bookmark } else { SuggestionKind::History },
    }
}

/// Build the full list of address-bar suggestions for `typed`.
///
/// * `all_tabs` holds `(tab_index, url, title)` with non-active tabs in
///   `all_tabs[..other_tab_count]` and optionally the active tab after them.
/// * `@tabs` / `@bookmarks` / `@history` / `@pages` scopes return only items
///   from that source and suppress the default web-search fallback.
/// * Partial `@…` or `!…` tokens surface keyword/bang completion hints whose
///   `fill` populates the address bar with the completed prefix + space.
/// * Complete `!bang` inputs put the expanded bang search/landing row first.
pub fn suggest_for_input(
    typed: &str,
    all_tabs: &[(usize, String, String)],
    other_tab_count: usize,
    visits: &History,
    bookmarks: &Bookmarks,
    page_index: &PageIndex,
    search: settings::Search,
) -> Vec<Suggestion> {
    let q = typed.trim();
    if q.is_empty() {
        return Vec::new();
    }

    // 1. Complete `@keyword` scope (`@tabs`, `@bookmarks`, `@history`, `@pages`).
    if let Some(kw) = parse_keyword(q) {
        return match kw.scope {
            KeywordScope::Tabs => filter_tabs(kw.query, all_tabs, MAX_SCOPED_SUGGESTIONS),
            KeywordScope::Bookmarks => bookmarks.matching_scoped(kw.query, MAX_SCOPED_SUGGESTIONS),
            KeywordScope::History => visits.suggest_history(kw.query, MAX_SCOPED_SUGGESTIONS),
            KeywordScope::Pages => {
                if kw.query.is_empty() {
                    page_index
                        .recent(MAX_SCOPED_SUGGESTIONS)
                        .into_iter()
                        .map(|p| {
                            let tags = bookmarks.tags_for_url(&p.url);
                            let bookmarked = bookmarks.contains_base_url(&p.url);
                            Suggestion {
                                url: p.url.clone(),
                                title: if p.title.is_empty() {
                                    crate::profile::typed_form(&p.url).to_string()
                                } else {
                                    p.title.clone()
                                },
                                tab: None,
                                fill: None,
                                badge: tags.first().map(|t| format!("#{t}")).or_else(|| Some("Text".into())),
                                kind: if bookmarked { SuggestionKind::Bookmark } else { SuggestionKind::History },
                            }
                        })
                        .collect()
                } else {
                    let mut rows: Vec<Suggestion> = page_index
                        .search(kw.query, bookmarks, visits, MAX_SCOPED_SUGGESTIONS.saturating_sub(1))
                        .into_iter()
                        .map(hit_to_suggestion)
                        .collect();
                    rows.push(Suggestion {
                        url: format!("about:search?q={}", query_encode(kw.query)),
                        title: format!("Visa alla fulltextträffar för ”{}”", kw.query),
                        tab: None,
                        fill: None,
                        badge: Some("@pages".into()),
                        kind: SuggestionKind::Search,
                    });
                    rows
                }
            }
        };
    }

    // 2. Partial `@` keyword discovery (single token starting with `@`).
    if let Some(prefix) = q.strip_prefix('@')
        && !q.contains(char::is_whitespace)
    {
        let hints: Vec<Suggestion> = KeywordScope::ALL
            .into_iter()
            .filter(|s| s.matches_prefix(prefix))
            .map(|s| Suggestion {
                url: String::new(),
                title: s.description().to_string(),
                tab: None,
                fill: Some(format!("{} ", s.keyword())),
                badge: Some(s.keyword().to_string()),
                kind: s.kind(),
            })
            .collect();
        if !hints.is_empty() {
            return hints;
        }
    }

    // 3. Complete `!bang` (prefix `!w rust`, suffix `rust !w`, or bare `!w`).
    if !has_explicit_scheme(q)
        && let Some(m) = parse_bang(q)
    {
        let mut out = Vec::new();
        let badge = format!("!{}", m.bang.trigger);
        let title = if m.query.is_empty() {
            format!("{} — öppna eller skriv sökord", m.bang.name)
        } else {
            format!("Sök på {} efter ”{}”", m.bang.name, m.query)
        };
        out.push(Suggestion {
            url: m.expand_url(),
            title,
            tab: None,
            fill: None,
            badge: Some(badge),
            kind: SuggestionKind::Search,
        });
        // If bare `!w` without trailing space, also hint longer bangs starting with `w` (e.g. `!wsv`).
        if m.query.is_empty() && !typed.ends_with(char::is_whitespace) {
            let prefix = m.matched_trigger;
            for b in BUILTIN_BANGS {
                if b.trigger != m.bang.trigger && b.starts_with_prefix(prefix) {
                    out.push(Suggestion {
                        url: b.home_url.to_string(),
                        title: b.name.to_string(),
                        tab: None,
                        fill: Some(format!("!{} ", b.trigger)),
                        badge: Some(format!("!{}", b.trigger)),
                        kind: SuggestionKind::Search,
                    });
                    if out.len() >= MAX_UNSCOPED_SUGGESTIONS {
                        break;
                    }
                }
            }
        }
        return out;
    }

    // 4. Partial `!` bang discovery (bare `!` or single token like `!m`).
    if let Some(prefix) = q.strip_prefix('!')
        && !q.contains(char::is_whitespace)
    {
        let hints: Vec<Suggestion> = BUILTIN_BANGS
            .iter()
            .filter(|b| prefix.is_empty() || b.starts_with_prefix(prefix))
            .take(MAX_UNSCOPED_SUGGESTIONS)
            .map(|b| Suggestion {
                url: b.home_url.to_string(),
                title: b.name.to_string(),
                tab: None,
                fill: Some(format!("!{} ", b.trigger)),
                badge: Some(format!("!{}", b.trigger)),
                kind: SuggestionKind::Search,
            })
            .collect();
        if !hints.is_empty() {
            return hints;
        }
    }

    // 5. Default unscoped suggestions: inactive open tabs, bookmarks (including
    //    `#tags`), history, local full-text body matches, plus a fallback search row.
    let other_tabs = &all_tabs[..other_tab_count.min(all_tabs.len())];
    let marks = bookmarks.matching(typed);
    let mut out = visits.suggest(typed, other_tabs, MAX_UNSCOPED_SUGGESTIONS);
    let at = out.iter().take_while(|s| s.tab.is_some()).count();
    for m in marks.into_iter().rev() {
        out.retain(|s| s.url != m.url || s.tab.is_some());
        if !out.iter().any(|s| s.url == m.url) {
            out.insert(at.min(out.len()), m);
        }
    }
    if out.len() < MAX_UNSCOPED_SUGGESTIONS && q.chars().count() >= 3 {
        let hits = page_index.search(q, bookmarks, visits, MAX_UNSCOPED_SUGGESTIONS);
        for hit in hits {
            if !hit.matched_in_body {
                continue;
            }
            if out.iter().any(|s| s.url.split('#').next() == Some(hit.url.as_str())) {
                continue;
            }
            out.push(hit_to_suggestion(hit));
            if out.len() >= MAX_UNSCOPED_SUGGESTIONS {
                break;
            }
        }
    }
    out.truncate(MAX_UNSCOPED_SUGGESTIONS);
    if !has_explicit_scheme(q) {
        let search_url = format!("{}{}", search.url(), query_encode(q));
        out.push(Suggestion {
            url: search_url,
            title: format!("Sök på {} efter ”{q}”", search.name()),
            tab: None,
            fill: None,
            badge: None,
            kind: SuggestionKind::Search,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_bangs_expand_prefix_and_case_insensitive() {
        let cases = [
            ("!w rust language", "https://en.wikipedia.org/w/index.php?search=rust+language"),
            ("!W Rust", "https://en.wikipedia.org/w/index.php?search=Rust"),
            ("!wiki web browser", "https://en.wikipedia.org/w/index.php?search=web+browser"),
            ("!yt lo-fi beats", "https://www.youtube.com/results?search_query=lo-fi+beats"),
            ("!YT rust conf", "https://www.youtube.com/results?search_query=rust+conf"),
            ("!gh slopbrowse", "https://github.com/search?q=slopbrowse"),
            ("!r rustlang", "https://www.reddit.com/search/?q=rustlang"),
            ("!ddg privacy browser", "https://html.duckduckgo.com/html/?q=privacy+browser"),
            ("!mdn Array.prototype.map", "https://developer.mozilla.org/en-US/search?q=Array.prototype.map"),
            ("!crates winit", "https://crates.io/search?q=winit"),
            ("!docs tokio", "https://docs.rs/releases/search?query=tokio"),
            ("!wsv bäver", "https://sv.wikipedia.org/w/index.php?search=b%C3%A4ver"),
        ];
        for (input, expected) in cases {
            let m = parse_bang(input).unwrap_or_else(|| panic!("expected bang for {input:?}"));
            assert_eq!(m.expand_url(), expected, "for input {input:?}");
        }
    }

    #[test]
    fn trailing_bang_and_bare_bang() {
        let m = parse_bang("css grid !mdn").expect("trailing !mdn");
        assert_eq!(m.bang.trigger, "mdn");
        assert_eq!(m.query, "css grid");
        assert_eq!(m.expand_url(), "https://developer.mozilla.org/en-US/search?q=css+grid");

        let bare = parse_bang("  !gh  ").expect("bare !gh");
        assert_eq!(bare.query, "");
        assert_eq!(bare.expand_url(), "https://github.com/");

        let bare_w = parse_bang("!w").expect("bare !w");
        assert_eq!(bare_w.expand_url(), "https://en.wikipedia.org/");
    }

    #[test]
    fn non_bangs_and_unknown_bangs_return_none() {
        for input in [
            "",
            "   ",
            "!",
            "!unknown query",
            "!notabang",
            "hello!",
            "foo!w",
            "https://example.com/#!w",
            "rust programming",
        ] {
            assert_eq!(parse_bang(input), None, "unexpected bang for {input:?}");
        }
    }

    #[test]
    fn parse_keywords_and_aliases() {
        assert_eq!(parse_keyword("@tabs"), Some(KeywordMatch { scope: KeywordScope::Tabs, query: "" }));
        assert_eq!(parse_keyword("@tabs rust"), Some(KeywordMatch { scope: KeywordScope::Tabs, query: "rust" }));
        assert_eq!(parse_keyword("@TAB   GitHub docs "), Some(KeywordMatch { scope: KeywordScope::Tabs, query: "GitHub docs" }));
        assert_eq!(parse_keyword("@bookmarks"), Some(KeywordMatch { scope: KeywordScope::Bookmarks, query: "" }));
        assert_eq!(parse_keyword("@bm rust"), Some(KeywordMatch { scope: KeywordScope::Bookmarks, query: "rust" }));
        assert_eq!(parse_keyword("@b news"), Some(KeywordMatch { scope: KeywordScope::Bookmarks, query: "news" }));
        assert_eq!(parse_keyword("@history"), Some(KeywordMatch { scope: KeywordScope::History, query: "" }));
        assert_eq!(parse_keyword("@h mdn"), Some(KeywordMatch { scope: KeywordScope::History, query: "mdn" }));
        assert_eq!(parse_keyword("@unknown foo"), None);
        assert_eq!(parse_keyword("user@example.com"), None);
    }

    #[test]
    fn suggest_at_tabs_filters_open_tabs_only() {
        let mut history = History::default();
        history.record("https://rust-lang.org/", "Rust Language");
        let mut bookmarks = Bookmarks::default();
        bookmarks.add("https://docs.rs/", "docs.rs");
        let page_index = PageIndex::default();

        // Inactive tabs first (0, 2), active tab last (1).
        let tabs = vec![
            (0, "https://github.com/eastonhill/the-dam-browser".to_string(), "The Dam Browser".to_string()),
            (2, "https://developer.mozilla.org/en-US/docs/Web/CSS".to_string(), "CSS — MDN".to_string()),
            (1, "https://en.wikipedia.org/wiki/Rust".to_string(), "Rust — Wikipedia".to_string()),
        ];

        // Bare `@tabs` lists all open tabs without any web-search row.
        let all = suggest_for_input("@tabs", &tabs, 2, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|s| s.kind == SuggestionKind::Tab && s.tab.is_some()));
        assert_eq!(all[0].tab, Some(0));
        assert_eq!(all[1].tab, Some(2));
        assert_eq!(all[2].tab, Some(1));

        // `@tabs mdn css` filters by all words across title and URL.
        let filtered = suggest_for_input("@tabs mdn css", &tabs, 2, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tab, Some(2));
        assert_eq!(filtered[0].title, "CSS — MDN");

        // `@tabs` can also match the active tab when no other tab matches.
        let active_only = suggest_for_input("@tabs wikipedia", &tabs, 2, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(active_only.len(), 1);
        assert_eq!(active_only[0].tab, Some(1));

        // `@tabs nonexistent` returns empty (no web search fallback).
        let none = suggest_for_input("@tabs nonexistent", &tabs, 2, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert!(none.is_empty());
    }

    #[test]
    fn suggest_at_bookmarks_history_and_pages_scopes() {
        let mut history = History::default();
        history.record("https://example.com/a", "Alpha Page");
        history.record("https://example.com/b", "Beta Page");
        let mut bookmarks = Bookmarks::default();
        bookmarks.add_with_tags("https://rust-lang.org/", "Rust", "", vec!["systems".into(), "lang".into()]);
        bookmarks.add("https://github.com/", "GitHub");
        let mut page_index = PageIndex::default();
        page_index.record_at(
            "https://example.com/a",
            "Alpha Page",
            "An unforgettable phrase about northern hydroelectric dams and beavers.",
            1_700_000_100,
        );

        let bm_all = suggest_for_input("@bookmarks", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(bm_all.len(), 2);
        assert!(bm_all.iter().all(|s| s.kind == SuggestionKind::Bookmark));

        let bm_rust = suggest_for_input("@bookmarks rust", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(bm_rust.len(), 1);
        assert_eq!(bm_rust[0].url, "https://rust-lang.org/");

        let bm_tag = suggest_for_input("@bookmarks #sys", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(bm_tag.len(), 1);
        assert_eq!(bm_tag[0].url, "https://rust-lang.org/");
        assert_eq!(bm_tag[0].badge.as_deref(), Some("#systems"));

        let hist_all = suggest_for_input("@history", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(hist_all.len(), 2);
        assert!(hist_all.iter().all(|s| s.kind == SuggestionKind::History));

        let hist_beta = suggest_for_input("@history beta", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(hist_beta.len(), 1);
        assert_eq!(hist_beta[0].url, "https://example.com/b");

        let pages_hits = suggest_for_input("@pages hydroelectric dams", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(pages_hits.len(), 2);
        assert_eq!(pages_hits[0].url, "https://example.com/a");
        assert_eq!(pages_hits[0].badge.as_deref(), Some("Text"));
        assert!(pages_hits[0].title.contains("hydroelectric dams"));
        assert_eq!(pages_hits[1].url, "about:search?q=hydroelectric+dams");

        // Unscoped input also surfaces full-text body hits before the web search row.
        let unscoped = suggest_for_input("hydroelectric dams", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert!(unscoped.iter().any(|s| s.url == "https://example.com/a" && s.badge.as_deref() == Some("Text")));
    }

    #[test]
    fn suggest_bang_and_partial_discovery() {
        let history = History::default();
        let bookmarks = Bookmarks::default();
        let page_index = PageIndex::default();

        // Complete bang shows search row with badge.
        let rows = suggest_for_input("!mdn grid", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "https://developer.mozilla.org/en-US/search?q=grid");
        assert_eq!(rows[0].badge.as_deref(), Some("!mdn"));
        assert_eq!(rows[0].fill, None);
        assert!(rows[0].title.contains("MDN Web Docs"));

        // Partial `!` lists core bangs with fill strings.
        let bang_hints = suggest_for_input("!", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(bang_hints.len(), MAX_UNSCOPED_SUGGESTIONS);
        assert_eq!(bang_hints[0].fill.as_deref(), Some("!w "));
        assert_eq!(bang_hints[1].fill.as_deref(), Some("!yt "));
        assert_eq!(bang_hints[2].fill.as_deref(), Some("!gh "));
        assert_eq!(bang_hints[3].fill.as_deref(), Some("!r "));
        assert_eq!(bang_hints[4].fill.as_deref(), Some("!ddg "));
        assert_eq!(bang_hints[5].fill.as_deref(), Some("!mdn "));

        // Partial `!m` narrows to bangs starting with `m`.
        let m_hints = suggest_for_input("!m", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert!(m_hints.iter().any(|s| s.fill.as_deref() == Some("!mdn ")));
        assert!(m_hints.iter().any(|s| s.fill.as_deref() == Some("!maps ")));

        // Partial `@t` narrows to `@tabs`, `@p` narrows to `@pages`.
        let at_hints = suggest_for_input("@t", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(at_hints.len(), 1);
        assert_eq!(at_hints[0].fill.as_deref(), Some("@tabs "));
        assert_eq!(at_hints[0].badge.as_deref(), Some("@tabs"));

        let at_p = suggest_for_input("@p", &[], 0, &history, &bookmarks, &page_index, settings::Search::DuckDuckGo);
        assert_eq!(at_p.len(), 1);
        assert_eq!(at_p[0].fill.as_deref(), Some("@pages "));
        assert_eq!(at_p[0].badge.as_deref(), Some("@pages"));
    }

    #[test]
    fn explicit_scheme_detection() {
        assert!(has_explicit_scheme("https://example.com"));
        assert!(has_explicit_scheme("http://localhost:8000"));
        assert!(has_explicit_scheme("about:settings"));
        assert!(has_explicit_scheme("file:///tmp/a.html"));
        assert!(has_explicit_scheme("data:text/plain,hello !w"));
        assert!(has_explicit_scheme("mailto:a@b.com"));
        assert!(!has_explicit_scheme("!gh https://example.com"));
        assert!(!has_explicit_scheme("how to fix http:// error"));
        assert!(!has_explicit_scheme("example.com"));
    }
}
