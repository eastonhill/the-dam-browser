//! Speculative HTML prefetching:
//! * `<link rel="prefetch" href="...">`
//! * `<script type="speculationrules">` (`prefetch` / `prerender` `urls` lists)
//! * Polite same-origin hover-prefetch (skipping destructive paths like logout/delete)

use slop_html::{Document, NodeData};
use slop_net::Client;
use slop_url::Url;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const MAX_SPECULATION_URLS: usize = 6;
const PREFETCH_COOLDOWN: Duration = Duration::from_secs(60);

static RECENT_PREFETCH: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme() && a.host() == b.host() && a.port() == b.port()
}

fn is_safe_prefetch_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let lower = url.to_string().to_ascii_lowercase();
    !["logout", "log-out", "signout", "sign-out", "delete", "remove", "unsubscribe", "cart/add"]
        .iter()
        .any(|bad| lower.contains(bad))
}

/// Whether hovering over `target` from `current` is safe to speculatively prefetch.
pub fn should_hover_prefetch(current: &Url, target: &Url) -> bool {
    // YouTube watch documents are no-store. Crossing a row would fetch
    // megabytes of personalised HTML that the click cannot reuse. Keep
    // preconnect and let sustained thumbnail hovers use the bounded,
    // credential-free request in youtube.rs.
    if target.host() == Some("www.youtube.com") && target.path() == "/watch" && target.origin() == crate::youtube::ORIGIN {
        return false;
    }
    same_origin(current, target)
        && current.without_fragment() != target.without_fragment()
        && is_safe_prefetch_url(target)
}

/// Extract same-origin `<link rel="prefetch">` and `<script type="speculationrules">`
/// URLs from a parsed DOM, deduped and bounded to `MAX_SPECULATION_URLS`.
pub fn extract_speculation_urls(dom: &Document, base: &Url) -> Vec<Url> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_url = |raw: &str| {
        if out.len() >= MAX_SPECULATION_URLS {
            return;
        }
        let Ok(resolved) = base.join(raw.trim()) else { return };
        if !same_origin(base, &resolved) || !is_safe_prefetch_url(&resolved) {
            return;
        }
        if resolved.without_fragment() == base.without_fragment() {
            return;
        }
        let key = resolved.without_fragment().to_string();
        if seen.insert(key) {
            out.push(resolved);
        }
    };

    for id in 0..dom.nodes.len() {
        let Some(el) = dom.element(id) else { continue };
        if el.is_html("link") {
            let is_prefetch = el
                .attr("rel")
                .is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("prefetch")));
            if is_prefetch {
                if let Some(href) = el.attr("href") {
                    push_url(href);
                }
            }
        } else if el.is_html("script")
            && el.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("speculationrules"))
        {
            let mut body = String::new();
            for &c in &dom.nodes[id].children {
                if let NodeData::Text(t) = &dom.nodes[c].data {
                    body.push_str(t);
                }
            }
            for raw in parse_speculation_rules_urls(&body) {
                push_url(&raw);
            }
        }
    }
    out
}

/// Minimal zero-dependency extractor for `"urls": ["...", "..."]` arrays inside
/// a `<script type="speculationrules">` JSON object.
fn parse_speculation_rules_urls(json: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let bytes = json.as_bytes();
    let mut i = 0;
    while i + 6 < bytes.len() {
        if &bytes[i..i + 6] == b"\"urls\"" {
            i += 6;
            while i < bytes.len() && bytes[i] != b'[' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && bytes[i] != b']' {
                    if bytes[i] == b'"' {
                        i += 1;
                        let mut s = String::new();
                        while i < bytes.len() && bytes[i] != b'"' {
                            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                                i += 1;
                            }
                            s.push(bytes[i] as char);
                            i += 1;
                        }
                        if !s.is_empty() {
                            urls.push(s);
                        }
                    }
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    urls
}

/// Spawn a background prefetch for `urls` (rate-limited per URL by `PREFETCH_COOLDOWN`)
/// so the HTTP cache and connection pool are warm before the user clicks.
pub fn prefetch_urls(client: Arc<Client>, urls: Vec<Url>) {
    let now = Instant::now();
    let fresh: Vec<Url> = {
        let Ok(mut map) = RECENT_PREFETCH.lock() else { return };
        map.retain(|_, ts| now.saturating_duration_since(*ts) < PREFETCH_COOLDOWN);
        urls.into_iter()
            .filter(|u| {
                let key = u.without_fragment().to_string();
                if map.contains_key(&key) {
                    false
                } else {
                    map.insert(key, now);
                    true
                }
            })
            .collect()
    };
    if fresh.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for url in fresh {
            let _ = client.get(&url);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_link_prefetch_and_speculation_rules_same_origin() {
        let base = Url::parse("https://news.example/home").unwrap();
        let dom = slop_html::parse(
            r#"<html><head>
                <link rel="prefetch" href="/article/1">
                <link rel="prefetch" href="https://other.example/ad">
                <script type="speculationrules">
                {
                  "prefetch": [{ "source": "list", "urls": ["/article/2", "/logout", "/article/1"] }],
                  "prerender": [{ "urls": ["/article/3"] }]
                }
                </script>
            </head><body></body></html>"#,
        );
        let urls = extract_speculation_urls(&dom, &base);
        let strs: Vec<String> = urls.into_iter().map(|u| u.to_string()).collect();
        assert_eq!(
            strs,
            vec![
                "https://news.example/article/1",
                "https://news.example/article/2",
                "https://news.example/article/3",
            ]
        );
    }

    #[test]
    fn crossing_video_links_does_not_download_watch_pages() {
        let home = Url::parse("https://www.youtube.com/").unwrap();
        let watch = home.join("/watch?v=abcdefgh_-1").unwrap();
        assert!(!should_hover_prefetch(&home, &watch));
        assert!(!should_hover_prefetch(&watch, &home.join("/watch?v=abcdefgh_-2").unwrap()));
        assert!(should_hover_prefetch(&home, &home.join("/feed/trending").unwrap()));
        let other = Url::parse("https://other.example/").unwrap();
        assert!(should_hover_prefetch(&other, &other.join("/watch?v=a").unwrap()));
    }

    #[test]
    fn skips_destructive_and_cross_origin_hover_prefetch() {
        let base = Url::parse("https://news.example/home").unwrap();
        assert!(should_hover_prefetch(&base, &Url::parse("https://news.example/story").unwrap()));
        assert!(!should_hover_prefetch(&base, &Url::parse("https://news.example/logout").unwrap()));
        assert!(!should_hover_prefetch(&base, &Url::parse("https://other.example/story").unwrap()));
        assert!(!should_hover_prefetch(&base, &Url::parse("https://news.example/home#top").unwrap()));
    }
}
