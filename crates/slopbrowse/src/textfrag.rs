//! URL Text Fragments (`#:~:text=`) parser and Find-in-Page hidden-section
//! revealer (`<details>` and `hidden="until-found"`).

use slop_html::{Document, NodeData, NodeId};

/// Parsed W3C Scroll-To-Text-Fragment directive (`:~:text=...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFragment {
    pub prefix: Option<String>,
    pub text_start: String,
    pub text_end: Option<String>,
    pub suffix: Option<String>,
}

fn decode_component(s: &str) -> String {
    String::from_utf8_lossy(&slop_url::percent_decode(s)).into_owned()
}

/// Extract the first `text=` directive from a URL fragment (without leading `#`).
/// Supports both `:~:text=...` and `elementId:~:text=...`.
pub fn parse_text_fragment(fragment: &str) -> Option<TextFragment> {
    let (_, directives) = fragment.split_once(":~:")?;
    for part in directives.split('&') {
        let Some(raw) = part.strip_prefix("text=") else { continue };
        if raw.is_empty() {
            continue;
        }
        let mut tokens: Vec<&str> = raw.split(',').collect();
        let mut prefix = None;
        let mut suffix = None;

        if tokens.len() >= 2 && tokens[0].ends_with('-') {
            let p = tokens.remove(0);
            let p = decode_component(&p[..p.len() - 1]);
            if !p.is_empty() {
                prefix = Some(p);
            }
        }
        if tokens.len() >= 2 && tokens.last().is_some_and(|t| t.starts_with('-')) {
            let s = tokens.pop().unwrap();
            let s = decode_component(&s[1..]);
            if !s.is_empty() {
                suffix = Some(s);
            }
        }
        let text_start = decode_component(tokens.first().copied().unwrap_or(""));
        if text_start.is_empty() {
            continue;
        }
        let text_end = tokens
            .get(1)
            .map(|t| decode_component(t))
            .filter(|s| !s.is_empty());

        return Some(TextFragment {
            prefix,
            text_start,
            text_end,
            suffix,
        });
    }
    None
}

/// Reveal any collapsed `<details>` or `hidden="until-found"` ancestors of text
/// nodes matching `query` (case-insensitive). Returns `true` if the DOM changed.
pub fn reveal_hidden_matches(dom: &mut Document, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let mut to_open_details: Vec<NodeId> = Vec::new();
    let mut to_unhide: Vec<NodeId> = Vec::new();

    for id in 0..dom.nodes.len() {
        let NodeData::Text(text) = &dom.nodes[id].data else { continue };
        if !text.to_lowercase().contains(&needle) {
            continue;
        }
        let mut cur = dom.parent(id);
        while let Some(anc) = cur {
            if let Some(el) = dom.element(anc) {
                if el.is_html("details") && el.attr("open").is_none() {
                    to_open_details.push(anc);
                }
                if el.attr("hidden").is_some_and(|v| v.eq_ignore_ascii_case("until-found")) {
                    to_unhide.push(anc);
                }
            }
            cur = dom.parent(anc);
        }
    }

    let mut changed = false;
    for id in to_open_details {
        if let Some(el) = dom.element_mut(id) {
            if el.attr("open").is_none() {
                el.attrs.push(slop_html::Attribute { name: "open".into(), value: String::new(), ns: None });
                changed = true;
            }
        }
    }
    for id in to_unhide {
        if let Some(el) = dom.element_mut(id) {
            let before = el.attrs.len();
            el.attrs.retain(|a| !a.name.eq_ignore_ascii_case("hidden"));
            if el.attrs.len() != before {
                changed = true;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_fragments() {
        assert_eq!(parse_text_fragment("section-1"), None);

        let f = parse_text_fragment(":~:text=hello%20world").unwrap();
        assert_eq!(f.text_start, "hello world");
        assert_eq!(f.prefix, None);
        assert_eq!(f.text_end, None);
        assert_eq!(f.suffix, None);

        let f2 = parse_text_fragment("intro:~:text=before-,start%20here,end%20here,-after").unwrap();
        assert_eq!(f2.prefix.as_deref(), Some("before"));
        assert_eq!(f2.text_start, "start here");
        assert_eq!(f2.text_end.as_deref(), Some("end here"));
        assert_eq!(f2.suffix.as_deref(), Some("after"));
    }

    #[test]
    fn reveals_collapsed_details_and_until_found() {
        let mut dom = slop_html::parse(
            "<html><body>\
             <details id='d1'><summary>More</summary><p>Secret needle inside</p></details>\
             <details id='d2'><summary>Other</summary><p>Unrelated text</p></details>\
             <div id='u1' hidden='until-found'>Hidden needle here</div>\
             </body></html>",
        );

        assert!(reveal_hidden_matches(&mut dom, "needle"));
        assert!(!reveal_hidden_matches(&mut dom, "needle")); // already revealed

        let d1 = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("id") == Some("d1"))).unwrap();
        let d2 = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("id") == Some("d2"))).unwrap();
        let u1 = (0..dom.nodes.len()).find(|&i| dom.element(i).is_some_and(|e| e.attr("id") == Some("u1"))).unwrap();

        assert!(dom.element(d1).unwrap().attr("open").is_some());
        assert!(dom.element(d2).unwrap().attr("open").is_none());
        assert!(dom.element(u1).unwrap().attr("hidden").is_none());
    }
}
