//! Where text is drawn, by DOM position: the caret of an editing host, the
//! boxes of a selection and the position under a point (HTML editing, the
//! Selection API's `modify()` by line, CSSOM View `caretPositionFromPoint`).
//!
//! Layout's text runs carry no node or offset (docs/problems.md, "the
//! window's text selection cannot name DOM positions"), so the characters
//! drawn inside an element are matched, in order, with the characters of
//! its text nodes. White space that collapses is left out of the match;
//! a character the layout did not draw (hidden, or generated content the
//! DOM has not) is skipped on either side.

use slop_html::{Document, NodeData, NodeId};
use std::collections::HashMap;

/// What the window draws of a page's editing, in page CSS pixels: the
/// caret, the selection's boxes, and whether an editing host has the focus.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditPaint {
    pub caret: Option<[f32; 4]>,
    /// The caret's colour, 0xRRGGBB, and its alpha.
    pub color: (u32, u8),
    pub rects: Vec<[f32; 4]>,
    pub editing: bool,
}

/// How long the caret is shown, then hidden, while it blinks.
pub const BLINK: std::time::Duration = std::time::Duration::from_millis(530);
/// A caret left alone this long stops blinking (and stays shown).
pub const BLINK_FOR: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether a caret that started blinking `since` ago is shown now.
pub fn caret_shown(since: std::time::Duration) -> bool {
    since >= BLINK_FOR || (since.as_millis() / BLINK.as_millis()) % 2 == 0
}

/// A run of text as layout drew it, in page coordinates.
#[derive(Clone, Debug)]
pub struct TextRun {
    pub x: f32,
    pub baseline: f32,
    pub text: String,
    pub font: slop_gfx::FontKey,
    pub size: f32,
}

/// A run measured: the left edge of each character and the end, and the
/// font's ascent and descent.
pub struct Measured {
    pub edges: Vec<f32>,
    pub ascent: f32,
    pub descent: f32,
}

/// What the map needs to know of an element's style. `None` from the
/// caller: the element is not rendered.
#[derive(Clone, Copy, Debug, Default)]
pub struct NodeStyle {
    /// Block-level (not `inline*`): its contents start a line of their own.
    pub block: bool,
    /// White space collapses (`white-space: normal`, `nowrap`, `pre-line`).
    pub collapse: bool,
    /// Line feeds break lines (`pre`, `pre-wrap`, `pre-line`).
    pub newlines: bool,
    /// The used line height, in px.
    pub line_height: f32,
    /// The content box, in page coordinates.
    pub content: Option<[f32; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A character of a text node; `ws` when it is white space that
    /// collapses (it is not matched), `glyph` the drawn character.
    Char { ch: char, ws: bool, glyph: Option<usize> },
    /// A forced line break: `<br>`, or a line feed that is kept.
    Break,
    /// The start or end of a block-level element.
    Block,
}

#[derive(Clone, Copy, Debug)]
struct Item {
    node: NodeId,
    /// The UTF-16 offset in a text node (chars and kept line feeds).
    off: u32,
    len: u32,
    kind: Kind,
}

/// A drawn character's box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glyph {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
    line: usize,
}

/// A line box: its glyphs, left to right, or (an empty line, made by a
/// line break or an empty block) the one position on it.
#[derive(Clone, Debug)]
struct Line {
    top: f32,
    bottom: f32,
    glyphs: Vec<usize>,
    empty: Option<Empty>,
}

#[derive(Clone, Copy, Debug)]
struct Empty {
    /// The position as an index between items.
    at: usize,
    node: NodeId,
    offset: u32,
    x: f32,
}

/// The drawn characters of an element's text, matched with its DOM text.
pub struct TextMap {
    items: Vec<Item>,
    glyphs: Vec<Glyph>,
    glyph_item: Vec<usize>,
    lines: Vec<Line>,
    /// For each node under the root: the item index where it starts and ends.
    span: HashMap<NodeId, (usize, usize)>,
    /// Block elements (and the root): their content box and line height.
    blocks: HashMap<NodeId, ([f32; 4], f32)>,
    root: NodeId,
}

fn utf16_len(c: char) -> u32 {
    c.len_utf16() as u32
}

fn is_collapsible(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\u{a0}' || c == '\t'
}

/// Whether DOM character `a` is drawn as `b` (`text-transform` changes case).
fn same(a: char, b: char) -> bool {
    if is_space(a) {
        return is_space(b);
    }
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

impl TextMap {
    /// Matches the text under `root` with the runs drawn inside `root_box`
    /// (page coordinates). `style` tells of each element; `measure` gives a
    /// run's glyph edges.
    pub fn build(
        dom: &Document,
        root: NodeId,
        root_box: [f32; 4],
        runs: &[TextRun],
        style: &dyn Fn(NodeId) -> Option<NodeStyle>,
        measure: &mut dyn FnMut(&TextRun) -> Measured,
    ) -> TextMap {
        let mut map = TextMap { items: Vec::new(), glyphs: Vec::new(), glyph_item: Vec::new(), lines: Vec::new(), span: HashMap::new(), blocks: HashMap::new(), root };
        let root_style = style(root).unwrap_or(NodeStyle { block: true, collapse: true, line_height: 18.0, ..Default::default() });
        map.blocks.insert(root, (root_style.content.unwrap_or(root_box), root_style.line_height));
        map.walk(dom, root, root, root_style, style);

        // The drawn characters inside the root's box, line by line.
        let [bx, by, bw, bh] = root_box;
        let mut drawn: Vec<(char, Glyph)> = Vec::new();
        let mut line_of_run: Option<(f32, f32, f32)> = None; // top, bottom, the last run's left
        let mut lines: Vec<Line> = Vec::new();
        for run in runs {
            if run.x > bx + bw + 1.0 {
                continue;
            }
            let m = measure(run);
            let (top, bottom) = (run.baseline - m.ascent, run.baseline + m.descent);
            let right = m.edges.last().copied().unwrap_or(run.x);
            if bottom < by - 1.0 || top > by + bh + 1.0 || right < bx - 1.0 {
                continue;
            }
            // A new line: little vertical overlap with the current one, or back
            // to the left of where the last run started. (Not of where it
            // ended: the width measured here may differ from the drawn one,
            // with another font for a family a page loads later.)
            let same_line = line_of_run.is_some_and(|(t, b, last_x)| {
                let overlap = bottom.min(b) - top.max(t);
                overlap >= 0.5 * (bottom - top).min(b - t) && run.x > last_x + 0.5
            });
            if !same_line {
                lines.push(Line { top, bottom, glyphs: Vec::new(), empty: None });
            }
            let line = lines.len() - 1;
            let l = &mut lines[line];
            l.top = l.top.min(top);
            l.bottom = l.bottom.max(bottom);
            line_of_run = Some((l.top, l.bottom, run.x));
            for (i, c) in run.text.chars().enumerate() {
                let (left, right) = (m.edges.get(i).copied().unwrap_or(right), m.edges.get(i + 1).copied().unwrap_or(right));
                drawn.push((c, Glyph { left, right, top, bottom, line }));
            }
        }

        // Match the DOM's characters with the drawn ones, in order.
        let dom_chars: Vec<usize> = (0..map.items.len()).filter(|&i| matches!(map.items[i].kind, Kind::Char { ws: false, .. })).collect();
        let ch = |map: &TextMap, i: usize| match map.items[dom_chars[i]].kind {
            Kind::Char { ch, .. } => ch,
            _ => '\0',
        };
        // The next few characters agree from (i, j) on: drawn spaces that collapse skipped.
        let agrees = |map: &TextMap, i: usize, j: usize| {
            let (mut i, mut j, mut n) = (i + 1, j + 1, 0);
            while n < 2 && i < dom_chars.len() {
                let a = ch(map, i);
                if !is_space(a) {
                    while j < drawn.len() && is_space(drawn[j].0) {
                        j += 1;
                    }
                }
                if j >= drawn.len() {
                    return false;
                }
                if !same(a, drawn[j].0) {
                    return false;
                }
                i += 1;
                j += 1;
                n += 1;
            }
            true
        };
        let (mut i, mut j) = (0, 0);
        while i < dom_chars.len() && j < drawn.len() {
            let a = ch(&map, i);
            if !is_space(a) && is_space(drawn[j].0) {
                j += 1;
                continue;
            }
            // A kept space the layout drew no glyph for (between two runs,
            // or at a line's end) when what follows it is drawn next.
            if is_space(a) && !is_space(drawn[j].0) && i + 1 < dom_chars.len() && same(ch(&map, i + 1), drawn[j].0) {
                i += 1;
                continue;
            }
            let found = if same(a, drawn[j].0) {
                Some((i, j))
            } else if let Some(k) = (j + 1..(j + 64).min(drawn.len())).find(|&k| same(a, drawn[k].0) && agrees(&map, i, k)) {
                Some((i, k))
            } else if let Some(k) = (i + 1..(i + 64).min(dom_chars.len())).find(|&k| same(ch(&map, k), drawn[j].0) && agrees(&map, k, j)) {
                Some((k, j))
            } else if is_space(a) {
                // A kept space the layout did not draw (it hangs at the line's end).
                i += 1;
                continue;
            } else {
                Some((i, j))
            };
            let (fi, fj) = found.unwrap_or((i, j));
            let g = map.glyphs.len();
            map.glyphs.push(drawn[fj].1);
            map.glyph_item.push(dom_chars[fi]);
            if let Kind::Char { ch, ws, .. } = map.items[dom_chars[fi]].kind {
                map.items[dom_chars[fi]].kind = Kind::Char { ch, ws, glyph: Some(g) };
            }
            lines[drawn[fj].1.line].glyphs.push(g);
            i = fi + 1;
            j = fj + 1;
        }
        for l in &mut lines {
            l.glyphs.sort_by(|&a, &b| map.glyphs[a].left.total_cmp(&map.glyphs[b].left));
        }
        lines.retain(|l| !l.glyphs.is_empty());
        // (Lines whose glyphs are all generated content are gone: renumber.)
        for (n, l) in lines.iter().enumerate() {
            for &g in &l.glyphs {
                map.glyphs[g].line = n;
            }
        }
        map.lines = lines;
        map.add_empty_lines(dom);
        // Top to bottom, for finding a line by height.
        let mut order: Vec<usize> = (0..map.lines.len()).collect();
        order.sort_by(|&a, &b| map.lines[a].top.total_cmp(&map.lines[b].top));
        let mut renumber = vec![0; order.len()];
        for (new, &old) in order.iter().enumerate() {
            renumber[old] = new;
        }
        let mut sorted: Vec<Line> = order.iter().map(|&o| map.lines[o].clone()).collect();
        for g in &mut map.glyphs {
            g.line = renumber[g.line];
        }
        std::mem::swap(&mut map.lines, &mut sorted);
        map
    }

    fn walk(&mut self, dom: &Document, node: NodeId, root: NodeId, inherited: NodeStyle, style: &dyn Fn(NodeId) -> Option<NodeStyle>) {
        let start = self.items.len();
        match &dom.node(node).data {
            NodeData::Text(text) => {
                let mut off = 0u32;
                for c in text.chars() {
                    let len = utf16_len(c);
                    let kind = if c == '\n' && inherited.newlines {
                        Kind::Break
                    } else {
                        Kind::Char { ch: c, ws: inherited.collapse && is_collapsible(c), glyph: None }
                    };
                    self.items.push(Item { node, off, len, kind });
                    off += len;
                }
            }
            NodeData::Element(e) => {
                let skip = node != root && (e.is_html("script") || e.is_html("style") || e.is_html("template") || e.is_html("head") || e.is_html("noscript"));
                let own = if node == root { Some(inherited) } else { style(node) };
                if let (false, Some(s)) = (skip, own) {
                    if e.is_html("br") {
                        self.items.push(Item { node, off: 0, len: 0, kind: Kind::Break });
                    } else {
                        let block = node != root && s.block;
                        if block {
                            if let Some(content) = s.content {
                                self.blocks.insert(node, (content, s.line_height));
                            }
                            self.items.push(Item { node, off: 0, len: 0, kind: Kind::Block });
                        }
                        for &c in dom.children(node) {
                            self.walk(dom, c, root, s, style);
                        }
                        if block {
                            self.items.push(Item { node, off: 1, len: 0, kind: Kind::Block });
                        }
                    }
                }
            }
            _ => {}
        }
        self.span.insert(node, (start, self.items.len()));
    }

    /// Lines with nothing drawn on them: empty blocks, and the line after a
    /// line break that another break or the block's end follows.
    fn add_empty_lines(&mut self, dom: &Document) {
        // The innermost block around item `i`.
        let mut stack: Vec<NodeId> = vec![self.root];
        let mut y: Option<f32> = None;
        let mut open = false;
        let mut has_content = vec![false];
        let mut add: Vec<Line> = Vec::new();
        for i in 0..self.items.len() {
            let it = self.items[i];
            match it.kind {
                Kind::Block if it.off == 0 => {
                    stack.push(it.node);
                    has_content.push(false);
                    y = self.blocks.get(&it.node).map(|b| b.0[1]);
                    open = false;
                }
                Kind::Block => {
                    let empty = has_content.pop() == Some(false);
                    stack.pop();
                    if empty && let Some(&(content, lh)) = self.blocks.get(&it.node) {
                        add.push(Line { top: content[1], bottom: content[1] + lh, glyphs: Vec::new(), empty: Some(Empty { at: i, node: it.node, offset: 0, x: content[0] }) });
                    }
                    if let Some(c) = has_content.last_mut() {
                        *c = true;
                    }
                    if let Some(&(content, _)) = self.blocks.get(&it.node) {
                        y = Some(content[1] + content[3]);
                    }
                    open = false;
                }
                Kind::Char { glyph: Some(g), .. } => {
                    let line = &self.lines[self.glyphs[g].line];
                    y = Some(line.bottom);
                    open = true;
                    if let Some(c) = has_content.last_mut() {
                        *c = true;
                    }
                }
                // Text that was not found among the drawn runs is still
                // content: its block is not empty.
                Kind::Char { ws: false, .. } => {
                    if let Some(c) = has_content.last_mut() {
                        *c = true;
                    }
                }
                Kind::Char { .. } => {}
                Kind::Break => {
                    if let Some(c) = has_content.last_mut() {
                        *c = true;
                    }
                    let block = *stack.last().unwrap_or(&self.root);
                    let (content, lh) = self.blocks.get(&block).copied().unwrap_or(([0.0; 4], 18.0));
                    if !open {
                        let top = y.unwrap_or(content[1]);
                        let (node, offset) = if dom.element(it.node).is_some() {
                            (dom.parent(it.node).unwrap_or(self.root), dom.index_in_parent(it.node).unwrap_or(0) as u32)
                        } else {
                            (it.node, it.off)
                        };
                        add.push(Line { top, bottom: top + lh, glyphs: Vec::new(), empty: Some(Empty { at: i, node, offset, x: content[0] }) });
                        y = Some(top + lh);
                    }
                    open = false;
                }
            }
        }
        // A block with nothing in it holds no break either: drop a line made
        // twice for it (a break line covers the block).
        for l in add {
            let dup = self.lines.iter().any(|m| m.empty.is_some_and(|e| l.empty.is_some_and(|f| e.node == f.node && e.offset == f.offset)));
            if !dup {
                self.lines.push(l);
            }
        }
    }

    /// The position (`node`, `offset`) as an index between items.
    fn index_of(&self, dom: &Document, node: NodeId, offset: u32) -> Option<usize> {
        let &(s, e) = self.span.get(&node)?;
        if matches!(dom.node(node).data, NodeData::Text(_)) {
            return Some((s..e).find(|&k| self.items[k].off >= offset).unwrap_or(e));
        }
        let children = dom.children(node);
        match children.get(offset as usize) {
            Some(c) => self.span.get(c).map(|&(cs, _)| cs).or(Some(e)),
            None => Some(e),
        }
    }

    fn glyph_rect(&self, g: usize, right: bool) -> [f32; 4] {
        let gl = self.glyphs[g];
        [if right { gl.right } else { gl.left }, gl.top, 1.0, gl.bottom - gl.top]
    }

    /// The caret at (`node`, `offset`): `[x, y, 1, height]` in page coordinates.
    pub fn caret(&self, dom: &Document, node: NodeId, offset: u32) -> Option<[f32; 4]> {
        let at = self.index_of(dom, node, offset)?;
        // The drawn character before and after, and what lies in between.
        let (mut before, mut ws_before, mut break_before) = (None, false, false);
        for k in (0..at).rev() {
            match self.items[k].kind {
                Kind::Char { glyph: Some(g), .. } => {
                    before = Some(g);
                    break;
                }
                Kind::Char { ws: true, .. } => ws_before = true,
                // A kept space with no glyph (it hangs at a line's end): the
                // position after it is where the next character is drawn.
                Kind::Char { ch, glyph: None, .. } if is_space(ch) => ws_before = true,
                Kind::Char { .. } => {}
                Kind::Break | Kind::Block => {
                    break_before = true;
                    break;
                }
            }
        }
        let (mut after, mut break_after) = (None, false);
        for k in at..self.items.len() {
            match self.items[k].kind {
                Kind::Char { glyph: Some(g), .. } => {
                    after = Some(g);
                    break;
                }
                Kind::Char { .. } => {}
                Kind::Break | Kind::Block => {
                    break_after = true;
                    break;
                }
            }
        }
        if let (Some(g), false, false) = (before, ws_before, break_before) {
            return Some(self.glyph_rect(g, true));
        }
        if let (Some(g), false) = (after, break_after) {
            return Some(self.glyph_rect(g, false));
        }
        if let Some(line) = self.lines.iter().find(|l| l.empty.is_some_and(|e| e.at == at || (e.node == node && e.offset == offset))) {
            let e = line.empty?;
            return Some([e.x, line.top, 1.0, line.bottom - line.top]);
        }
        if let (Some(g), false) = (before, break_before) {
            return Some(self.glyph_rect(g, true));
        }
        // An empty line no rule found: the start of the block around it.
        let block = std::iter::successors(Some(node), |&n| if n == self.root { None } else { dom.parent(n) }).find(|n| self.blocks.contains_key(n))?;
        let (content, lh) = self.blocks[&block];
        Some([content[0], content[1], 1.0, lh])
    }

    /// The position nearest the page point (`x`, `y`).
    pub fn position_at(&self, x: f32, y: f32) -> Option<(NodeId, u32)> {
        let line = self.lines.iter().find(|l| y >= l.top && y < l.bottom).or_else(|| {
            self.lines.iter().min_by(|a, b| {
                let d = |l: &Line| if y < l.top { l.top - y } else { y - l.bottom };
                d(a).total_cmp(&d(b))
            })
        })?;
        self.on_line(line, x)
    }

    /// The position on `line` nearest `x`.
    fn on_line(&self, line: &Line, x: f32) -> Option<(NodeId, u32)> {
        if let Some(e) = line.empty {
            return Some((e.node, e.offset));
        }
        let place = |g: usize, after: bool| {
            let it = self.items[self.glyph_item[g]];
            (it.node, if after { it.off + it.len } else { it.off })
        };
        for &g in &line.glyphs {
            let gl = self.glyphs[g];
            if x < (gl.left + gl.right) / 2.0 {
                return Some(place(g, false));
            }
        }
        line.glyphs.last().map(|&g| place(g, true))
    }

    /// The position at `x` on the line after (or before) the caret's line;
    /// `None` on the last (first) line.
    pub fn line_step(&self, dom: &Document, node: NodeId, offset: u32, forward: bool, x: f32) -> Option<(NodeId, u32)> {
        let [_, top, _, h] = self.caret(dom, node, offset)?;
        let mid = top + h / 2.0;
        let here = self.lines.iter().position(|l| mid >= l.top && mid < l.bottom);
        let next = match here {
            Some(i) if forward => self.lines.get(i + 1),
            Some(i) => i.checked_sub(1).and_then(|i| self.lines.get(i)),
            None if forward => self.lines.iter().find(|l| l.top >= mid),
            None => self.lines.iter().rev().find(|l| l.bottom <= mid),
        }?;
        self.on_line(next, x)
    }

    /// The line box around the caret at (`node`, `offset`): its top and
    /// bottom, and whether it is the first and the last line.
    pub fn line_at(&self, dom: &Document, node: NodeId, offset: u32) -> Option<(f32, f32, bool, bool)> {
        let [_, top, _, h] = self.caret(dom, node, offset)?;
        let mid = top + h / 2.0;
        let i = self.lines.iter().position(|l| mid >= l.top && mid < l.bottom)?;
        Some((self.lines[i].top, self.lines[i].bottom, i == 0, i + 1 == self.lines.len()))
    }

    /// The boxes of the text from (`sn`, `so`) to (`en`, `eo`), one per line.
    pub fn rects(&self, dom: &Document, (sn, so): (NodeId, u32), (en, eo): (NodeId, u32)) -> Vec<[f32; 4]> {
        let (Some(a), Some(b)) = (self.index_of(dom, sn, so), self.index_of(dom, en, eo)) else { return Vec::new() };
        let mut by_line: Vec<Option<[f32; 4]>> = vec![None; self.lines.len()];
        for it in &self.items[a..b.max(a)] {
            if let Kind::Char { glyph: Some(g), .. } = it.kind {
                let gl = self.glyphs[g];
                let r = by_line[gl.line].get_or_insert([gl.left, gl.top, gl.right, gl.bottom]);
                r[0] = r[0].min(gl.left);
                r[1] = r[1].min(gl.top);
                r[2] = r[2].max(gl.right);
                r[3] = r[3].max(gl.bottom);
            }
        }
        for (n, l) in self.lines.iter().enumerate() {
            if let Some(e) = l.empty
                && e.at >= a
                && e.at < b
            {
                by_line[n] = Some([e.x, l.top, e.x + 4.0, l.bottom]);
            }
        }
        by_line.into_iter().flatten().map(|[l, t, r, b]| [l, t, r - l, b - t]).collect()
    }

    /// Each line's text and box, for `SLOP_DEBUG_CARET`.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for l in &self.lines {
            let text: String = l.glyphs.iter().map(|&g| match self.items[self.glyph_item[g]].kind { Kind::Char { ch, .. } => ch, _ => '?' }).collect();
            out.push_str(&format!("\n  [{:.1}..{:.1}] {text:?}", l.top, l.bottom));
        }
        out
    }

    /// How many glyphs were matched (for tests and logs).
    pub fn matched(&self) -> usize {
        self.glyphs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character 10 px wide, 16 px tall (ascent 12, descent 4).
    fn measure(run: &TextRun) -> Measured {
        let n = run.text.chars().count();
        Measured { edges: (0..=n).map(|i| run.x + 10.0 * i as f32).collect(), ascent: 12.0, descent: 4.0 }
    }

    fn run(x: f32, baseline: f32, text: &str) -> TextRun {
        TextRun { x, baseline, text: text.into(), font: slop_gfx::FontKey { family: Default::default(), bold: false, italic: false }, size: 16.0 }
    }

    fn find(dom: &Document, name: &str) -> NodeId {
        dom.descendants(Document::ROOT).find(|&n| dom.element(n).is_some_and(|e| e.name.as_str() == name)).unwrap()
    }

    fn style_for(dom: &Document) -> impl Fn(NodeId) -> Option<NodeStyle> + '_ {
        move |n| {
            let e = dom.element(n)?;
            let block = matches!(e.name.as_str(), "div" | "p" | "body" | "html");
            Some(NodeStyle { block, collapse: true, newlines: false, line_height: 20.0, content: block.then_some([0.0, 0.0, 400.0, 20.0]) })
        }
    }

    #[test]
    fn caret_and_points_follow_the_drawn_characters() {
        let dom = slop_html::parse("<div>ab  <b>cd</b>\n e</div>");
        let div = find(&dom, "div");
        // "ab cd e" drawn on one line from x = 0 (spaces collapsed).
        let runs = vec![run(0.0, 12.0, "ab "), run(30.0, 12.0, "cd"), run(50.0, 12.0, " e")];
        let style = style_for(&dom);
        let map = TextMap::build(&dom, div, [0.0, 0.0, 400.0, 20.0], &runs, &style, &mut measure);
        assert_eq!(map.matched(), 5);
        let text = dom.children(div)[0];
        // After "a", after "b", and before "c" past the collapsed spaces.
        assert_eq!(map.caret(&dom, text, 1).map(|r| r[0]), Some(10.0));
        assert_eq!(map.caret(&dom, text, 2).map(|r| r[0]), Some(20.0));
        assert_eq!(map.caret(&dom, text, 4).map(|r| r[0]), Some(30.0));
        let b_text = dom.children(find(&dom, "b"))[0];
        assert_eq!(map.caret(&dom, b_text, 1).map(|r| r[0]), Some(40.0));
        // Points: the nearer edge of the character under them.
        assert_eq!(map.position_at(12.0, 5.0), Some((text, 1)));
        assert_eq!(map.position_at(36.0, 5.0), Some((b_text, 1)));
        // Past the end: after the "e" of "\n e".
        assert_eq!(map.position_at(300.0, 5.0).map(|p| p.1), Some(3));
        // The boxes of "b c": one per line.
        assert_eq!(map.rects(&dom, (text, 1), (b_text, 1)), vec![[10.0, 0.0, 30.0, 16.0]]);
    }

    /// `white-space: pre-wrap`: the kept space between two runs has no
    /// glyph of its own, and a later space followed by the same letters
    /// (here " st" in the next block) must not be taken for it.
    #[test]
    fn kept_spaces_the_layout_did_not_draw() {
        let dom = slop_html::parse("<div><p>a, <b>st</b> x</p><p>q st</p></div>");
        let div = find(&dom, "div");
        let runs = vec![run(0.0, 12.0, "a,"), run(30.0, 12.0, "st"), run(60.0, 12.0, "x"), run(0.0, 32.0, "q st")];
        let style = |n: NodeId| {
            let e = dom.element(n)?;
            let block = matches!(e.name.as_str(), "div" | "p");
            Some(NodeStyle { block, collapse: false, newlines: true, line_height: 20.0, content: block.then_some([0.0, 0.0, 400.0, 40.0]) })
        };
        let map = TextMap::build(&dom, div, [0.0, 0.0, 400.0, 40.0], &runs, &style, &mut measure);
        let b_text = dom.children(find(&dom, "b"))[0];
        // "st" in <b> is on the first line, where it was drawn.
        assert_eq!(map.caret(&dom, b_text, 2).map(|r| (r[0], r[1])), Some((50.0, 0.0)));
        // After the undrawn space following "a,": before "st".
        let first = dom.children(find(&dom, "p"))[0];
        assert_eq!(map.caret(&dom, first, 3).map(|r| r[0]), Some(30.0));
    }

    #[test]
    fn lines_and_empty_lines() {
        let dom = slop_html::parse("<div>abc<br><br>de</div>");
        let div = find(&dom, "div");
        let runs = vec![run(0.0, 12.0, "abc"), run(0.0, 52.0, "de")];
        let style = style_for(&dom);
        let map = TextMap::build(&dom, div, [0.0, 0.0, 400.0, 60.0], &runs, &style, &mut measure);
        let first = dom.children(div)[0];
        let last = dom.children(div)[3];
        // After the first <br>: the empty line, below "abc".
        let empty = map.caret(&dom, div, 2).unwrap();
        assert_eq!((empty[0], empty[1]), (0.0, 16.0));
        // Down from "ab|c" lands on the empty line, down again on "de".
        assert_eq!(map.position_at(25.0, 20.0), Some((div, 2)));
        assert_eq!(map.position_at(25.0, 45.0), Some((last, 2)));
        assert_eq!(map.caret(&dom, last, 0).map(|r| r[1]), Some(40.0));
        assert_eq!(map.line_at(&dom, first, 1).map(|l| (l.2, l.3)), Some((true, false)));
        assert_eq!(map.line_step(&dom, first, 2, true, 25.0), Some((div, 2)));
        assert_eq!(map.line_step(&dom, div, 2, true, 25.0), Some((last, 2)));
        assert_eq!(map.line_step(&dom, last, 2, true, 25.0), None);
        assert_eq!(map.line_step(&dom, div, 2, false, 22.0), Some((first, 2)));
        assert_eq!(map.line_at(&dom, last, 1).map(|l| (l.2, l.3)), Some((false, true)));
    }

    #[test]
    fn generated_text_is_skipped() {
        // A list marker or ::before text drawn first that the DOM does not have.
        let dom = slop_html::parse("<div>hello</div>");
        let div = find(&dom, "div");
        let runs = vec![run(0.0, 12.0, "1. "), run(30.0, 12.0, "hello")];
        let style = style_for(&dom);
        let map = TextMap::build(&dom, div, [0.0, 0.0, 400.0, 20.0], &runs, &style, &mut measure);
        let text = dom.children(div)[0];
        assert_eq!(map.caret(&dom, text, 0).map(|r| r[0]), Some(30.0));
        assert_eq!(map.caret(&dom, text, 5).map(|r| r[0]), Some(80.0));
    }

    #[test]
    fn an_empty_block_has_a_line() {
        let dom = slop_html::parse("<div><p>ab</p><p><br></p></div>");
        let div = find(&dom, "div");
        let style = |n: NodeId| {
            let e = dom.element(n)?;
            let block = matches!(e.name.as_str(), "div" | "p" | "body" | "html");
            let first_p = dom.children(div).first() == Some(&n);
            let content = if e.name.as_str() == "p" { Some([0.0, if first_p { 0.0 } else { 20.0 }, 400.0, 20.0]) } else { Some([0.0, 0.0, 400.0, 40.0]) };
            Some(NodeStyle { block, collapse: true, newlines: false, line_height: 20.0, content })
        };
        let runs = vec![run(0.0, 12.0, "ab")];
        let map = TextMap::build(&dom, div, [0.0, 0.0, 400.0, 40.0], &runs, &style, &mut measure);
        let second = dom.children(div)[1];
        let c = map.caret(&dom, second, 0).unwrap();
        assert_eq!((c[0], c[1]), (0.0, 20.0));
        assert_eq!(map.position_at(5.0, 30.0), Some((second, 0)));
    }
}
