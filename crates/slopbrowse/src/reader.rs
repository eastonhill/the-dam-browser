//! Distraction-free Reader Mode: extracts the main article content from a DOM
//! tree (Readability-style scoring) and renders a clean, readable HTML view.

use slop_html::{Document, NodeData, NodeId};
use slop_url::Url;

/// Extracted article ready to be rendered in Reader Mode.
#[derive(Clone, Debug)]
pub struct ReaderArticle {
    pub title: String,
    pub host: String,
    pub url: Url,
    pub blocks_html: String,
    pub word_count: usize,
}

const SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "iframe", "svg", "canvas",
    "nav", "aside", "footer", "form", "button", "input", "select", "textarea",
    "dialog", "menu", "audio", "video", "object", "embed",
];

const NOISE_PATTERNS: &[&str] = &[
    "cookie", "consent", "gdpr", "banner", "sidebar", "side-bar",
    "comment", "disqus", "share", "social", "promo", "advert", "ad-",
    "-ad", "sponsor", "related", "recommend", "newsletter", "subscribe",
    "popup", "modal", "overlay", "breadcrumb", "pagination", "toolbar",
    "masthead", "topbar", "navbar", "footer", "paywall", "signup", "sign-up",
];

const POSITIVE_PATTERNS: &[&str] = &[
    "article", "content", "entry", "post", "story", "prose", "body-text",
    "article-body", "main-content", "text-body", "markdown",
];

fn is_noise_node(dom: &Document, id: NodeId) -> bool {
    let Some(el) = dom.element(id) else {
        return false;
    };
    let tag = el.name.as_str();
    if SKIP_TAGS.contains(&tag) {
        return true;
    }
    if el.attr("hidden").is_some() || el.attr("aria-hidden") == Some("true") {
        return true;
    }
    if let Some(role) = el.attr("role") {
        if matches!(role, "navigation" | "banner" | "complementary" | "contentinfo" | "search" | "dialog" | "alertdialog") {
            return true;
        }
    }
    // Don't discard <article>, <main>, <body>, <html> on class/id alone.
    if matches!(tag, "html" | "body" | "main" | "article") {
        return false;
    }
    let mut ident = String::new();
    if let Some(id_attr) = el.attr("id") {
        ident.push_str(&id_attr.to_ascii_lowercase());
        ident.push(' ');
    }
    if let Some(cls) = el.attr("class") {
        ident.push_str(&cls.to_ascii_lowercase());
    }
    if ident.is_empty() {
        return false;
    }
    // Positive signals override weak noise matches.
    if POSITIVE_PATTERNS.iter().any(|p| ident.contains(p)) {
        return false;
    }
    NOISE_PATTERNS.iter().any(|p| ident.contains(p))
}

fn text_stats(dom: &Document, id: NodeId) -> (usize, usize) {
    let mut total = 0usize;
    let mut link = 0usize;
    fn walk(dom: &Document, id: NodeId, in_link: bool, total: &mut usize, link: &mut usize) {
        if is_noise_node(dom, id) {
            return;
        }
        let now_link = in_link || dom.element(id).is_some_and(|e| e.is_html("a"));
        match &dom.nodes[id].data {
            NodeData::Text(t) => {
                let n = t.split_whitespace().map(str::len).sum::<usize>();
                *total += n;
                if now_link {
                    *link += n;
                }
            }
            _ => {
                for &child in &dom.nodes[id].children {
                    walk(dom, child, now_link, total, link);
                }
            }
        }
    }
    walk(dom, id, false, &mut total, &mut link);
    (total, link)
}

fn direct_text(dom: &Document, id: NodeId) -> String {
    let mut out = String::new();
    fn walk(dom: &Document, id: NodeId, out: &mut String) {
        if is_noise_node(dom, id) {
            return;
        }
        match &dom.nodes[id].data {
            NodeData::Text(t) => {
                out.push_str(t);
                out.push(' ');
            }
            _ => {
                for &c in &dom.nodes[id].children {
                    walk(dom, c, out);
                }
            }
        }
    }
    walk(dom, id, &mut out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn score_candidate(dom: &Document, id: NodeId) -> f64 {
    let Some(el) = dom.element(id) else {
        return -1.0;
    };
    if is_noise_node(dom, id) {
        return -1.0;
    }
    let tag = el.name.as_str();
    if !matches!(tag, "article" | "main" | "section" | "div" | "body") {
        return -1.0;
    }

    let (total_chars, link_chars) = text_stats(dom, id);
    if total_chars < 120 {
        return -1.0;
    }
    let link_density = link_chars as f64 / total_chars.max(1) as f64;
    if link_density > 0.55 && tag != "article" {
        return -1.0;
    }

    // Score paragraphs & rich prose blocks inside this candidate.
    let mut score = 0.0f64;
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        if cur != id && is_noise_node(dom, cur) {
            continue;
        }
        if let Some(cel) = dom.element(cur) {
            match cel.name.as_str() {
                "p" | "blockquote" | "pre" => {
                    let (t, l) = text_stats(dom, cur);
                    if t >= 30 && (l as f64 / t.max(1) as f64) < 0.6 {
                        score += (t as f64).min(600.0) * 0.25 + 15.0;
                    }
                    continue;
                }
                "li" => {
                    let (t, l) = text_stats(dom, cur);
                    if t >= 40 && (l as f64 / t.max(1) as f64) < 0.45 {
                        score += (t as f64).min(300.0) * 0.12;
                    }
                    continue;
                }
                _ => {}
            }
        }
        for &c in &dom.nodes[cur].children {
            stack.push(c);
        }
    }

    match tag {
        "article" => score += 220.0,
        "main" => score += 130.0,
        "body" => score *= 0.65,
        _ => {}
    }

    let mut ident = String::new();
    if let Some(i) = el.attr("id") {
        ident.push_str(&i.to_ascii_lowercase());
        ident.push(' ');
    }
    if let Some(c) = el.attr("class") {
        ident.push_str(&c.to_ascii_lowercase());
    }
    if POSITIVE_PATTERNS.iter().any(|p| ident.contains(p)) {
        score += 80.0;
    }
    score * (1.0 - link_density * 0.75)
}

fn find_title(dom: &Document, root: NodeId) -> String {
    // Prefer an <h1> inside the extracted article root, else any <h1>, else <title>.
    fn first_tag(dom: &Document, start: NodeId, want: &str) -> Option<String> {
        let mut stack = vec![start];
        while let Some(id) = stack.pop() {
            if let Some(el) = dom.element(id) {
                if el.is_html(want) {
                    let text = direct_text(dom, id);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
            for &c in dom.nodes[id].children.iter().rev() {
                stack.push(c);
            }
        }
        None
    }
    first_tag(dom, root, "h1")
        .or_else(|| first_tag(dom, 0, "h1"))
        .or_else(|| first_tag(dom, 0, "title"))
        .unwrap_or_else(|| "Läsläge".into())
}

fn escape_html(s: &str) -> String {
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

fn serialize_clean(dom: &Document, id: NodeId, base: &Url, title_to_skip: &str, out: &mut String, words: &mut usize) {
    if is_noise_node(dom, id) {
        return;
    }
    match &dom.nodes[id].data {
        NodeData::Text(t) => {
            *words += t.split_whitespace().count();
            out.push_str(&escape_html(t));
        }
        NodeData::Element(el) => {
            let tag = el.name.as_str();
            // Skip duplicate H1 matching the extracted title.
            if tag == "h1" && direct_text(dom, id).eq_ignore_ascii_case(title_to_skip) {
                return;
            }
            match tag {
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "blockquote" | "ul" | "ol" | "li"
                | "pre" | "code" | "strong" | "b" | "em" | "i" | "figure" | "figcaption"
                | "table" | "thead" | "tbody" | "tr" | "th" | "td" => {
                    out.push('<');
                    out.push_str(tag);
                    out.push('>');
                    for &c in &dom.nodes[id].children {
                        serialize_clean(dom, c, base, title_to_skip, out, words);
                    }
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
                "br" => out.push_str("<br>"),
                "hr" => out.push_str("<hr>"),
                "a" => {
                    let href = el.attr("href").and_then(|h| base.join(h).ok()).filter(|u| matches!(u.scheme(), "http" | "https"));
                    if let Some(u) = href {
                        out.push_str("<a href=\"");
                        out.push_str(&escape_html(&u.to_string()));
                        out.push_str("\">");
                        for &c in &dom.nodes[id].children {
                            serialize_clean(dom, c, base, title_to_skip, out, words);
                        }
                        out.push_str("</a>");
                    } else {
                        for &c in &dom.nodes[id].children {
                            serialize_clean(dom, c, base, title_to_skip, out, words);
                        }
                    }
                }
                "img" => {
                    // Skip tiny tracking pixels (1x1 or explicit width/height <= 16).
                    let tiny = |attr: &str| el.attr(attr).and_then(|v| v.trim_end_matches("px").parse::<u32>().ok()).is_some_and(|n| n <= 16);
                    if tiny("width") || tiny("height") {
                        return;
                    }
                    if let Some(src) = el.attr("src").and_then(|s| base.join(s).ok()).filter(|u| matches!(u.scheme(), "http" | "https" | "data")) {
                        let alt = el.attr("alt").unwrap_or("");
                        out.push_str("<img src=\"");
                        out.push_str(&escape_html(&src.to_string()));
                        out.push_str("\" alt=\"");
                        out.push_str(&escape_html(alt));
                        out.push_str("\">");
                    }
                }
                _ => {
                    for &c in &dom.nodes[id].children {
                        serialize_clean(dom, c, base, title_to_skip, out, words);
                    }
                }
            }
        }
        _ => {
            for &c in &dom.nodes[id].children {
                serialize_clean(dom, c, base, title_to_skip, out, words);
            }
        }
    }
}

/// Extract the main readable article from `dom`. Returns `None` when the page
/// doesn't appear to have enough article text (e.g. a dashboard or empty page).
pub fn extract(dom: &Document, url: &Url, base: &Url) -> Option<ReaderArticle> {
    let mut best: Option<(NodeId, f64)> = None;
    for id in 0..dom.nodes.len() {
        let s = score_candidate(dom, id);
        if s > 0.0 && best.is_none_or(|(_, bs)| s > bs) {
            best = Some((id, s));
        }
    }
    let (root, _) = best?;
    let title = find_title(dom, root);
    let mut blocks_html = String::new();
    let mut word_count = 0usize;
    serialize_clean(dom, root, base, &title, &mut blocks_html, &mut word_count);
    if word_count < 25 {
        return None;
    }
    let host = url.host().unwrap_or("").to_string();
    Some(ReaderArticle { title, host, url: url.clone(), blocks_html, word_count })
}

/// Render an extracted article into a calm, distraction-free HTML document.
pub fn render_html(article: &ReaderArticle, is_dark: bool) -> String {
    let (bg, fg, muted, border, link, code_bg) = if is_dark {
        ("#18191b", "#e6e4df", "#9a9892", "#2c2e33", "#7db4ff", "#23252a")
    } else {
        ("#faf8f4", "#1f1e1b", "#66635b", "#e3dfd6", "#1a56c4", "#efeae0")
    };
    let minutes = (article.word_count / 220).max(1);
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>{title} — Läsläge</title><style>\
         body{{margin:0;background:{bg};color:{fg};font:19px/1.72 Georgia, 'Noto Serif', serif;}}\
         .reader-wrap{{max-width:68ch;margin:0 auto;padding:44px 24px 96px;}}\
         .reader-meta{{font:13px/1.4 system-ui, sans-serif;color:{muted};border-bottom:1px solid {border};padding-bottom:14px;margin-bottom:28px;display:flex;justify-content:space-between;flex-wrap:wrap;gap:8px;}}\
         .reader-meta a{{color:{link};text-decoration:none;}}\
         h1{{font:700 34px/1.22 system-ui, sans-serif;margin:0 0 14px;letter-spacing:-0.015em;}}\
         h2,h3,h4{{font-family:system-ui, sans-serif;line-height:1.3;margin:1.7em 0 0.55em;}}\
         p{{margin:0 0 1.15em;}}\
         a{{color:{link};}}\
         img{{max-width:100%;height:auto;border-radius:6px;margin:18px 0;display:block;}}\
         blockquote{{margin:1.4em 0;padding:4px 0 4px 18px;border-left:3px solid {border};color:{muted};font-style:italic;}}\
         pre{{background:{code_bg};padding:14px 16px;border-radius:6px;overflow-x:auto;font:14px/1.5 monospace;}}\
         code{{background:{code_bg};padding:1px 5px;border-radius:4px;font:15px monospace;}}\
         pre code{{background:none;padding:0;}}\
         hr{{border:0;border-top:1px solid {border};margin:28px 0;}}\
         table{{border-collapse:collapse;width:100%;margin:18px 0;font:15px/1.5 system-ui, sans-serif;}}\
         th,td{{border:1px solid {border};padding:8px 10px;text-align:left;}}\
         </style></head><body><main class=reader-wrap>\
         <h1>{title}</h1>\
         <div class=reader-meta><span>{host} · ~{minutes} min läsning ({words} ord)</span>\
         <span><a href=\"{url}\">Visa originalsida</a> · F8 för att lämna läsläge</span></div>\
         {body}\
         </main></body></html>",
        title = escape_html(&article.title),
        host = escape_html(&article.host),
        minutes = minutes,
        words = article.word_count,
        url = escape_html(&article.url.to_string()),
        body = article.blocks_html,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_article_and_strips_nav_and_cookie_banners() {
        let html = r#"<!doctype html><html><head><title>Nyhetssajt</title></head><body>
            <nav><a href="/a">Hem</a><a href="/b">Sport</a><a href="/c">Kultur</a></nav>
            <div class="cookie-banner">Acceptera alla cookies för att fortsätta surfa på vår webbplats.</div>
            <article>
                <h1>Rust gör webbläsare snabbare</h1>
                <p>En modern webbläsarmotor byggd från grunden i Rust kombinerar minnessäkerhet med hög prestanda och tydlig arkitektur.</p>
                <p>Genom att rensa bort menyer, spårare och störande överlagringar kan läsläget ge en lugn och fokuserad läsupplevelse för långa texter.</p>
                <p>Läs mer på <a href="/guide">vår guide</a> eller se bilden nedan.</p>
                <img src="/hero.jpg" alt="Hero">
                <img src="/pixel.gif" width="1" height="1" alt="">
            </article>
            <aside class="sidebar">Populärt just nu: klicka här!</aside>
            <footer>© 2026 Nyhetssajt</footer>
        </body></html>"#;
        let dom = slop_html::parse(html);
        let url = Url::parse("https://news.example/story").unwrap();
        let article = extract(&dom, &url, &url).expect("should extract article");
        assert_eq!(article.title, "Rust gör webbläsare snabbare");
        assert!(article.blocks_html.contains("minnessäkerhet"));
        assert!(article.blocks_html.contains("https://news.example/guide"));
        assert!(article.blocks_html.contains("https://news.example/hero.jpg"));
        assert!(!article.blocks_html.contains("pixel.gif"), "tracking pixel should be stripped");
        assert!(!article.blocks_html.contains("Acceptera alla cookies"), "cookie banner should be stripped");
        assert!(!article.blocks_html.contains("Populärt just nu"), "sidebar should be stripped");
        let rendered = render_html(&article, true);
        assert!(rendered.contains("Läsläge"));
        assert!(rendered.contains("Visa originalsida"));
    }

    #[test]
    fn returns_none_for_empty_or_short_pages() {
        let dom = slop_html::parse("<html><body><nav><a>A</a><a>B</a></nav><div>Kort text.</div></body></html>");
        let url = Url::parse("https://example.com/").unwrap();
        assert!(extract(&dom, &url, &url).is_none());
    }
}
