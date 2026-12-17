//! Keyboard Link Hints (`Alt+F`): overlay short home-row letter labels on
//! every visible clickable element in the viewport so the user can follow
//! links and focus controls without touching the mouse.

use slop_html::{Document, NodeId};
use slop_layout::LayoutResult;
use std::collections::HashSet;

/// Home-row-first hint alphabet (easy to reach without moving hands).
const ALPHABET: &[u8] = b"asdfghjklweruiopcvbnm";

/// One visible clickable element and its assigned hint label.
#[derive(Clone, Debug)]
pub struct HintTarget {
    pub node: NodeId,
    pub label: String,
    /// Viewport-relative CSS coordinates `(x, y, w, h)`.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintOutcome {
    Matched(NodeId),
    Narrowed,
    NoMatch,
}

#[derive(Clone, Debug)]
pub struct HintState {
    pub targets: Vec<HintTarget>,
    pub typed: String,
}

/// Generate `count` prefix-free lowercase labels from [`ALPHABET`].
pub fn generate_labels(count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let base = ALPHABET.len();
    let len = if count <= base {
        1
    } else if count <= base * base {
        2
    } else {
        3
    };
    let mut out = Vec::with_capacity(count);
    for mut i in 0..count {
        let mut chars = vec![b'a'; len];
        for pos in (0..len).rev() {
            chars[pos] = ALPHABET[i % base];
            i /= base;
        }
        out.push(String::from_utf8(chars).unwrap_or_default());
    }
    out
}

fn is_clickable(dom: &Document, node: NodeId) -> bool {
    let Some(el) = dom.element(node) else {
        return false;
    };
    if el.attr("disabled").is_some() || el.attr("hidden").is_some() {
        return false;
    }
    match el.name.as_str() {
        "a" => el.attr("href").is_some_and(|h| !h.trim().is_empty()),
        "button" | "select" | "textarea" | "summary" => true,
        "input" => el.attr("type").is_none_or(|t| !t.eq_ignore_ascii_case("hidden")),
        _ => {
            el.attr("onclick").is_some()
                || matches!(el.attr("role"), Some("button" | "link" | "tab" | "menuitem" | "checkbox" | "radio"))
                || el.attr("tabindex").is_some_and(|t| t.trim().parse::<i32>().is_ok_and(|v| v >= 0))
        }
    }
}

/// Collect all visible clickable elements in the current viewport and assign
/// prefix-free keyboard hint labels.
pub fn collect_hints(dom: &Document, layout: &LayoutResult, scroll_y: f32, viewport_w: f32, viewport_h: f32) -> HintState {
    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut raw: Vec<(NodeId, f32, f32, f32, f32)> = Vec::new();

    let mut consider = |node: NodeId, vx: f32, vy: f32, w: f32, h: f32| {
        if raw.len() >= 256 || w < 2.0 || h < 2.0 {
            return;
        }
        if vx + w <= 0.0 || vx >= viewport_w || vy + h <= 0.0 || vy >= viewport_h {
            return;
        }
        if !is_clickable(dom, node) || !seen.insert(node) {
            return;
        }
        raw.push((node, vx.max(0.0), vy.max(0.0), w, h));
    };

    for b in &layout.fixed_boxes {
        consider(b.node, b.x, b.y, b.w, b.h);
    }
    for b in &layout.boxes {
        consider(b.node, b.x, b.y - scroll_y, b.w, b.h);
    }

    // Sort top-to-bottom, left-to-right so labels read naturally down the page.
    raw.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.1.total_cmp(&b.1)));
    let labels = generate_labels(raw.len());
    let targets = raw
        .into_iter()
        .zip(labels)
        .map(|((node, x, y, w, h), label)| HintTarget { node, label, x, y, w, h })
        .collect();
    HintState { targets, typed: String::new() }
}

impl HintState {
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn push_char(&mut self, ch: char) -> HintOutcome {
        let c = ch.to_ascii_lowercase();
        if !c.is_ascii_lowercase() {
            return HintOutcome::NoMatch;
        }
        let mut next = self.typed.clone();
        next.push(c);
        let mut matches = self.targets.iter().filter(|t| t.label.starts_with(&next));
        let Some(first) = matches.next() else {
            return HintOutcome::NoMatch;
        };
        if matches.next().is_none() && first.label == next {
            let node = first.node;
            self.typed = next;
            return HintOutcome::Matched(node);
        }
        self.typed = next;
        HintOutcome::Narrowed
    }

    pub fn backspace(&mut self) {
        self.typed.pop();
    }

    pub fn matching(&self) -> impl Iterator<Item = &HintTarget> {
        self.targets.iter().filter(|t| t.label.starts_with(&self.typed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_prefix_free_labels() {
        let small = generate_labels(5);
        assert_eq!(small.len(), 5);
        assert!(small.iter().all(|l| l.len() == 1));

        let medium = generate_labels(40);
        assert_eq!(medium.len(), 40);
        assert!(medium.iter().all(|l| l.len() == 2));
        let uniq: HashSet<&String> = medium.iter().collect();
        assert_eq!(uniq.len(), 40);
    }

    #[test]
    fn typing_narrows_and_matches_target() {
        let mut state = HintState {
            targets: vec![
                HintTarget { node: 10, label: "aa".into(), x: 0.0, y: 0.0, w: 50.0, h: 20.0 },
                HintTarget { node: 20, label: "as".into(), x: 0.0, y: 30.0, w: 50.0, h: 20.0 },
                HintTarget { node: 30, label: "sa".into(), x: 0.0, y: 60.0, w: 50.0, h: 20.0 },
            ],
            typed: String::new(),
        };
        assert_eq!(state.push_char('a'), HintOutcome::Narrowed);
        assert_eq!(state.matching().count(), 2);
        assert_eq!(state.push_char('z'), HintOutcome::NoMatch);
        assert_eq!(state.typed, "a");
        assert_eq!(state.push_char('s'), HintOutcome::Matched(20));
    }
}
