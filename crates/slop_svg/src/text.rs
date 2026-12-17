//! SVG text (SVG 2, chapter 11): `<text>`, `<tspan>` and `<textPath>`, with
//! per-character `x`/`y`/`dx`/`dy` lists, `text-anchor`, a few baselines,
//! `letter-spacing` and white space collapsed as for `white-space: normal`.
//! Glyph outlines become ordinary paths, so text takes fills, strokes,
//! gradients, patterns and clipping like any shape.
//!
//! Fonts are the system's (sans-serif, bold, monospace); text with no font
//! installed draws nothing.

use crate::geom::{self, Point, Seg, Transform, pt};
use crate::{GLYPH_COST, MAX_DEPTH, Renderer, Style, attr, length, number};
use slop_font::{Font, Segment};
use slop_html::NodeId;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Anchor {
    Start,
    Middle,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Baseline {
    Alphabetic,
    /// `middle`: centred on half the x-height.
    Middle,
    /// `central`: midpoint between ascent and descent.
    Central,
    /// `hanging`: hanging baseline (~80% of ascent).
    Hanging,
    /// `text-before-edge` / `text-top`: top of the em box (ascent).
    TextBeforeEdge,
    /// `text-after-edge` / `text-bottom`: bottom of the em box (descent).
    TextAfterEdge,
    /// `ideographic`: ideographic under-side baseline.
    Ideographic,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum WhiteSpace {
    Normal,
    Pre,
    PreWrap,
    PreLine,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Direction {
    Ltr,
    Rtl,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TextTransform {
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FontStyle {
    pub size: f32,
    pub bold: bool,
    pub mono: bool,
    pub anchor: Anchor,
    pub baseline: Baseline,
    pub baseline_shift: f32,
    pub letter_spacing: f32,
    pub word_spacing: f32,
    pub underline: bool,
    pub overline: bool,
    pub line_through: bool,
    pub white_space: WhiteSpace,
    pub direction: Direction,
    pub text_transform: TextTransform,
}

impl Default for FontStyle {
    fn default() -> Self {
        FontStyle {
            size: 16.0,
            bold: false,
            mono: false,
            anchor: Anchor::Start,
            baseline: Baseline::Alphabetic,
            baseline_shift: 0.0,
            letter_spacing: 0.0,
            word_spacing: 0.0,
            underline: false,
            overline: false,
            line_through: false,
            white_space: WhiteSpace::Normal,
            direction: Direction::Ltr,
            text_transform: TextTransform::None,
        }
    }
}

/// A `font-size` value given the parent's size.
fn font_size(v: &str, parent: f32) -> Option<f32> {
    let v = v.trim().to_ascii_lowercase();
    let keyword = match v.as_str() {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "smaller" => Some(parent / 1.2),
        "larger" => Some(parent * 1.2),
        _ => None,
    };
    if keyword.is_some() {
        return keyword;
    }
    let n = number(&v)?;
    let size = if v.ends_with('%') {
        n / 100.0 * parent
    } else if v.ends_with("rem") {
        n * 16.0
    } else if v.ends_with("em") {
        n * parent
    } else {
        length(&v, parent)?
    };
    (size >= 0.0 && size.is_finite()).then_some(size)
}

fn weight_is_bold(v: &str) -> Option<bool> {
    match v.trim() {
        "bold" | "bolder" => Some(true),
        "normal" | "lighter" => Some(false),
        w => number(w).map(|n| n >= 600.0),
    }
}

fn family_is_mono(v: &str) -> bool {
    let v = v.to_ascii_lowercase();
    v.contains("mono") || v.contains("courier") || v.contains("consol")
}

/// Font properties from specified values (`get` drops `inherit`).
pub(crate) fn compute_font<'s>(font: &mut FontStyle, get: &dyn Fn(&str) -> Option<&'s str>, parent_size: f32) {
    // The `font` shorthand: [style] [weight] size[/line-height] family.
    if let Some(v) = get("font") {
        let mut words = v.split_ascii_whitespace();
        let mut bold = false;
        let mut found = false;
        for w in words.by_ref() {
            // A bare three-digit number before the size is a weight.
            let bare_weight = w.len() == 3 && w.chars().all(|c| c.is_ascii_digit());
            if bare_weight || matches!(w, "bold" | "bolder" | "normal" | "lighter") {
                bold |= weight_is_bold(w).unwrap_or(false);
                continue;
            }
            if w.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
                if let Some(size) = font_size(w.split('/').next().unwrap_or(w), parent_size) {
                    font.size = size;
                    found = true;
                }
                break;
            }
        }
        if found {
            font.bold = bold;
            font.mono = family_is_mono(&words.collect::<Vec<_>>().join(" "));
        }
    }
    if let Some(size) = get("font-size").and_then(|v| font_size(v, parent_size)) {
        font.size = size;
    }
    if let Some(b) = get("font-weight").and_then(weight_is_bold) {
        font.bold = b;
    }
    if let Some(f) = get("font-family") {
        font.mono = family_is_mono(f);
    }
    match get("text-anchor") {
        Some("start") => font.anchor = Anchor::Start,
        Some("middle") => font.anchor = Anchor::Middle,
        Some("end") => font.anchor = Anchor::End,
        _ => {}
    }
    // Not inherited, but usually set on the <text> itself; treat as inherited.
    for name in ["dominant-baseline", "alignment-baseline"] {
        match get(name) {
            Some("middle") => font.baseline = Baseline::Middle,
            Some("central" | "mathematical") => font.baseline = Baseline::Central,
            Some("hanging") => font.baseline = Baseline::Hanging,
            Some("text-before-edge" | "text-top" | "before-edge") => font.baseline = Baseline::TextBeforeEdge,
            Some("text-after-edge" | "text-bottom" | "after-edge") => font.baseline = Baseline::TextAfterEdge,
            Some("ideographic") => font.baseline = Baseline::Ideographic,
            Some("alphabetic" | "auto" | "baseline") => font.baseline = Baseline::Alphabetic,
            _ => {}
        }
    }
    if let Some(v) = get("baseline-shift") {
        let lower = v.to_ascii_lowercase();
        let delta = match lower.as_str() {
            "baseline" => 0.0,
            "sub" => -0.25 * parent_size,
            "super" => 0.4 * parent_size,
            _ if lower.ends_with('%') => number(&lower).unwrap_or(0.0) / 100.0 * font.size,
            _ if lower.ends_with("em") => number(&lower).unwrap_or(0.0) * font.size,
            _ => length(&lower, font.size).unwrap_or(0.0),
        };
        font.baseline_shift += delta;
    }
    if let Some(v) = get("letter-spacing") {
        font.letter_spacing = if v.eq_ignore_ascii_case("normal") { 0.0 } else if v.ends_with("em") { number(v).unwrap_or(0.0) * font.size } else { length(v, font.size).unwrap_or(0.0) };
    }
    if let Some(v) = get("word-spacing") {
        font.word_spacing = if v.eq_ignore_ascii_case("normal") { 0.0 } else if v.ends_with("em") { number(v).unwrap_or(0.0) * font.size } else { length(v, font.size).unwrap_or(0.0) };
    }
    if let Some(v) = get("white-space") {
        match v.trim().to_ascii_lowercase().as_str() {
            "pre" => font.white_space = WhiteSpace::Pre,
            "pre-wrap" | "break-spaces" => font.white_space = WhiteSpace::PreWrap,
            "pre-line" => font.white_space = WhiteSpace::PreLine,
            "normal" | "nowrap" => font.white_space = WhiteSpace::Normal,
            _ => {}
        }
    }
    if let Some(v) = get("direction") {
        match v.trim().to_ascii_lowercase().as_str() {
            "rtl" => font.direction = Direction::Rtl,
            "ltr" => font.direction = Direction::Ltr,
            _ => {}
        }
    }
    if let Some(v) = get("text-transform") {
        match v.trim().to_ascii_lowercase().as_str() {
            "uppercase" => font.text_transform = TextTransform::Uppercase,
            "lowercase" => font.text_transform = TextTransform::Lowercase,
            "capitalize" => font.text_transform = TextTransform::Capitalize,
            "none" => font.text_transform = TextTransform::None,
            _ => {}
        }
    }
    if let Some(v) = get("text-decoration").or_else(|| get("text-decoration-line")) {
        let lower = v.to_ascii_lowercase();
        if lower == "none" {
            font.underline = false;
            font.overline = false;
            font.line_through = false;
        } else {
            for word in lower.split_ascii_whitespace() {
                match word {
                    "underline" => font.underline = true,
                    "overline" => font.overline = true,
                    "line-through" => font.line_through = true,
                    _ => {}
                }
            }
        }
    }
}

/// The system fonts: regular, bold, monospace.
fn fonts() -> &'static [Option<Font>; 3] {
    static FONTS: OnceLock<[Option<Font>; 3]> = OnceLock::new();
    FONTS.get_or_init(|| {
        use slop_gfx::{FontKind, load_system_font};
        [load_system_font(FontKind::Regular), load_system_font(FontKind::Bold), load_system_font(FontKind::Monospace)]
    })
}

/// Is any system font available?
#[cfg(test)]
pub(crate) fn has_fonts() -> bool {
    fonts()[0].is_some()
}

fn font_for(style: &FontStyle) -> Option<&'static Font> {
    let f = fonts();
    let pick = if style.mono { 2 } else if style.bold { 1 } else { 0 };
    f[pick].as_ref().or(f[0].as_ref())
}

/// A line of text set in a specific `slop_font::Font` (e.g. a loaded `@font-face`
/// web font) as glyph outlines with its advance width.
pub fn text_outline_font(font: &Font, text: &str, size: f32) -> (Vec<Seg>, f32) {
    text_outline_font_spaced(font, text, size, 0.0, 0.0)
}

/// Like [`text_outline_font`], adding `letter_spacing` after each glyph and
/// `word_spacing` after ASCII space (`U+0020`) clusters.
pub fn text_outline_font_spaced(font: &Font, text: &str, size: f32, letter_spacing: f32, word_spacing: f32) -> (Vec<Seg>, f32) {
    let scale = size / font.units_per_em().max(1) as f32;
    let mut segs = Vec::new();
    let mut pen = 0.0;
    let bytes = text.as_bytes();
    for g in font.shape(text, size).iter().take(20_000) {
        let t = Transform::translate(pen + g.x_offset, -g.y_offset).then(Transform::scale(scale, -scale));
        outline(&font.outline(g.glyph), t, &mut segs);
        pen += g.x_advance + letter_spacing;
        if word_spacing != 0.0 && bytes.get(g.cluster as usize) == Some(&b' ') {
            pen += word_spacing;
        }
    }
    (segs, pen)
}

/// Like [`text_outline`], with `letter_spacing` and `word_spacing`.
pub fn text_outline_spaced(text: &str, size: f32, bold: bool, mono: bool, letter_spacing: f32, word_spacing: f32) -> (Vec<Seg>, f32) {
    let fs = FontStyle { size, bold, mono, ..Default::default() };
    let Some(font) = font_for(&fs) else { return (Vec::new(), 0.0) };
    text_outline_font_spaced(font, text, size, letter_spacing, word_spacing)
}

/// The advance width of a line of text in a specific `slop_font::Font`.
pub fn text_advance_font(font: &Font, text: &str, size: f32) -> f32 {
    font.shape(text, size).iter().map(|g| g.x_advance).sum()
}

/// Ascent and descent (both positive) of a specific `slop_font::Font` at `size`.
pub fn font_metrics_font(font: &Font, size: f32) -> (f32, f32) {
    let m = font.v_metrics(size);
    (m.ascent, m.descent.abs())
}

/// A line of text set in a system font (regular, bold or monospace) as glyph
/// outlines, with the pen starting at the origin on the baseline (y down),
/// and its advance width. No font installed gives nothing.
pub fn text_outline(text: &str, size: f32, bold: bool, mono: bool) -> (Vec<Seg>, f32) {
    let fs = FontStyle { size, bold, mono, ..Default::default() };
    let Some(font) = font_for(&fs) else { return (Vec::new(), 0.0) };
    text_outline_font(font, text, size)
}

/// The advance width of a line of text in a system font.
pub fn text_advance(text: &str, size: f32, bold: bool, mono: bool) -> f32 {
    let fs = FontStyle { size, bold, mono, ..Default::default() };
    font_for(&fs).map_or(text.chars().count() as f32 * size * 0.55, |font| font.shape(text, size).iter().map(|g| g.x_advance).sum())
}

/// A system font's ascent and descent (both positive) at a size.
pub fn font_metrics(size: f32, bold: bool, mono: bool) -> (f32, f32) {
    let fs = FontStyle { size, bold, mono, ..Default::default() };
    font_for(&fs).map_or((size * 0.8, size * 0.2), |font| {
        let m = font.v_metrics(size);
        (m.ascent, m.descent.abs())
    })
}

/// One character with what its ancestors said about its position.
struct Char {
    c: char,
    x: Option<f32>,
    y: Option<f32>,
    dx: Option<f32>,
    dy: Option<f32>,
    rotate: Option<f32>,
    style: usize,
    /// The `<textPath>` it sits on.
    path: Option<usize>,
    /// Whether this character came from a whitespace-preserving context (`xml:space="preserve"` or `white-space: pre|pre-wrap`).
    preserve_ws: bool,
}

fn is_rtl_char(c: char) -> bool {
    matches!(c as u32,
        0x0590..=0x05FF | // Hebrew
        0x0600..=0x06FF | // Arabic
        0x0700..=0x074F | // Syriac
        0x0750..=0x077F | // Arabic Supplement
        0x0780..=0x07BF | // Thaana
        0x08A0..=0x08FF | // Arabic Extended-A
        0xFB1D..=0xFDFF | // Hebrew/Arabic Presentation Forms-A
        0xFE70..=0xFEFF   // Arabic Presentation Forms-B
    )
}

/// A placed glyph.
struct Placed {
    glyph: u16,
    style: usize,
    pos: Point,
    advance: f32,
    rotate: f32,
    scale_x: f32,
    char_idx: usize,
    path: Option<usize>,
}

struct TextPath {
    lines: Vec<Vec<Point>>,
    start: f32,
}

impl TextPath {
    fn length(&self) -> f32 {
        self.lines.iter().map(|l| l.windows(2).map(|w| (w[1] - w[0]).len()).sum::<f32>()).sum()
    }

    /// Point and direction (radians) at distance `d` along the path.
    fn at(&self, d: f32) -> Option<(Point, f32)> {
        if d < 0.0 {
            return None;
        }
        let mut left = d;
        for l in &self.lines {
            for w in l.windows(2) {
                let len = (w[1] - w[0]).len();
                if left <= len && len > 0.0 {
                    let dir = w[1] - w[0];
                    return Some((w[0].lerp(w[1], left / len), dir.y.atan2(dir.x)));
                }
                left -= len;
            }
        }
        None
    }
}

impl Renderer<'_> {
    fn lengths(&self, node: NodeId, name: &str, horizontal: bool) -> Vec<f32> {
        let (rw, rh) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        let r = if horizontal { rw } else { rh };
        attr(self.doc, node, name)
            .map(|v| v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|p| !p.is_empty()).filter_map(|p| length(p, r)).collect())
            .unwrap_or_default()
    }

    fn xml_space_preserve(&self, node: NodeId) -> bool {
        let mut cur = Some(node);
        while let Some(n) = cur {
            if let Some(v) = attr(self.doc, n, "xml:space") {
                return v.trim().eq_ignore_ascii_case("preserve");
            }
            cur = self.doc.parent(n);
        }
        false
    }

    /// Gather the characters of `node` (a `<text>` or one of its children).
    #[allow(clippy::too_many_arguments)]
    fn gather(&self, node: NodeId, style: &Style, styles: &mut Vec<Style>, chars: &mut Vec<Char>, paths: &mut Vec<TextPath>, text_lengths: &mut Vec<(usize, usize, f32, bool)>, path: Option<usize>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let start = chars.len();
        styles.push(style.clone());
        let index = styles.len() - 1;
        let preserve_ws = matches!(style.font.white_space, WhiteSpace::Pre | WhiteSpace::PreWrap)
            || (style.font.white_space == WhiteSpace::Normal && self.xml_space_preserve(node));
        for &child in self.doc.children(node) {
            match self.doc.element(child) {
                None => {
                    let slop_html::NodeData::Text(text) = &self.doc.node(child).data else { continue };
                    let mut iter = text.chars().peekable();
                    while let Some(raw_c) = iter.next() {
                        // Treat CRLF as a single whitespace character.
                        if raw_c == '\r' && iter.peek() == Some(&'\n') {
                            iter.next();
                        }
                        let c = if raw_c.is_whitespace() && raw_c != '\u{a0}' { ' ' } else { raw_c };
                        if !preserve_ws {
                            // Collapse runs of spaces, also across elements.
                            if c == ' ' && chars.last().is_none_or(|l| l.c == ' ' && !l.preserve_ws) {
                                continue;
                            }
                        }
                        let push_char = |ch: char, chars: &mut Vec<Char>| {
                            chars.push(Char { c: ch, x: None, y: None, dx: None, dy: None, rotate: None, style: index, path, preserve_ws });
                        };
                        match style.font.text_transform {
                            TextTransform::None => push_char(c, chars),
                            TextTransform::Uppercase => {
                                for uc in c.to_uppercase() {
                                    push_char(uc, chars);
                                }
                            }
                            TextTransform::Lowercase => {
                                for lc in c.to_lowercase() {
                                    push_char(lc, chars);
                                }
                            }
                            TextTransform::Capitalize => {
                                let at_word_start = chars.last().is_none_or(|l| !l.c.is_alphanumeric());
                                if at_word_start {
                                    for uc in c.to_uppercase() {
                                        push_char(uc, chars);
                                    }
                                } else {
                                    push_char(c, chars);
                                }
                            }
                        }
                    }
                }
                Some(e) if matches!(e.name.as_str(), "tspan" | "a" | "textPath") => {
                    let spec = self.specified(child);
                    if spec.get("display").is_some_and(|d| d.trim() == "none") {
                        continue;
                    }
                    let child_style = self.compute(&spec, style);
                    let mut child_path = path;
                    if e.name == "textPath" {
                        // SVG 2 §11.7.1: `path` attribute takes precedence over `href`/`xlink:href`
                        // if it parses to non-empty path segments; otherwise fall back to `href`.
                        let inline_segs = attr(self.doc, child, "path")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(geom::parse_path)
                            .filter(|s| !s.is_empty());
                        let (segs, target_path_length) = if let Some(s) = inline_segs {
                            // When `path` wins, `href` (and its `pathLength`) is ignored.
                            (Some(s), None)
                        } else {
                            let href = attr(self.doc, child, "href").or(attr(self.doc, child, "xlink:href")).unwrap_or("").trim();
                            let target = href.strip_prefix('#').and_then(|id| self.ids.get(&crate::decode_fragment(id))).copied();
                            let pl = target.and_then(|t| {
                                let tspec = self.specified(t);
                                tspec
                                    .get("path-length")
                                    .and_then(|v| {
                                        let v = v.trim();
                                        (!v.eq_ignore_ascii_case("none")).then(|| number(v)).flatten()
                                    })
                                    .or_else(|| attr(self.doc, t, "pathLength").and_then(number))
                                    .filter(|&l| l >= 0.0 && l.is_finite())
                            });
                            let segs = target.and_then(|t| {
                                let name = self.doc.element(t)?.name.clone();
                                let mut segs = self.shape(t, &name)?.to_vec();
                                // The path's own CSS/SVG transform (including transform-origin/transform-box) carries over.
                                let tspec = self.specified(t);
                                let tr = self.element_transform(t, &tspec);
                                if tr != Transform::IDENTITY {
                                    segs = segs.into_iter().map(|s| transform_seg(s, tr)).collect();
                                }
                                Some(segs)
                            });
                            (segs, pl)
                        };
                        // A text path to nothing renders nothing.
                        let mut lines: Vec<Vec<Point>> = segs.and_then(|s| self.flatten(&s, 0.05)).unwrap_or_default().into_iter().map(|mut l| {
                            if l.closed && !l.points.is_empty() {
                                l.points.push(l.points[0]);
                            }
                            l.points
                        }).collect();
                        // SVG 2 §11.7.1: `side="right"` reverses subpath order and each subpath's direction.
                        if attr(self.doc, child, "side").is_some_and(|s| s.trim().eq_ignore_ascii_case("right")) {
                            lines.reverse();
                            for l in &mut lines {
                                l.reverse();
                            }
                        }
                        let mut tp = TextPath { lines, start: 0.0 };
                        let actual_len = tp.length();
                        let offset = attr(self.doc, child, "startOffset").unwrap_or("0").trim();
                        tp.start = if offset.ends_with('%') {
                            // Percentages are always relative to the actual path length, unaffected by pathLength.
                            number(offset).unwrap_or(0.0) / 100.0 * actual_len
                        } else {
                            let raw = length(offset, actual_len).unwrap_or(0.0);
                            match target_path_length {
                                Some(pl) if pl == 0.0 => {
                                    if raw > 0.0 {
                                        f32::INFINITY
                                    } else if raw < 0.0 {
                                        f32::NEG_INFINITY
                                    } else {
                                        0.0
                                    }
                                }
                                Some(pl) if pl > 0.0 => raw * (actual_len / pl),
                                _ => raw,
                            }
                        };
                        paths.push(tp);
                        child_path = Some(paths.len() - 1);
                    }
                    self.gather(child, &child_style, styles, chars, paths, text_lengths, child_path, depth + 1);
                }
                _ => {}
            }
        }
        // Position and rotate lists: inner elements, gathered first, win.
        if !self.doc.element(node).is_some_and(|e| e.name == "textPath") {
            let lists = [self.lengths(node, "x", true), self.lengths(node, "y", false), self.lengths(node, "dx", true), self.lengths(node, "dy", false)];
            // Collapsed-away characters do not count, which is close enough.
            // Combining marks consume their index in the list without detaching from their base (SVG 2 §11.5.1).
            for (k, list) in lists.iter().enumerate() {
                for (i, &v) in list.iter().enumerate() {
                    let Some(ch) = chars.get_mut(start + i) else { break };
                    if i > 0 && is_combining_mark(ch.c) {
                        continue;
                    }
                    let slot = match k {
                        0 => &mut ch.x,
                        1 => &mut ch.y,
                        2 => &mut ch.dx,
                        _ => &mut ch.dy,
                    };
                    slot.get_or_insert(v);
                }
            }
            // Per-character `rotate`: last value repeats for all remaining characters (SVG 2 §11.5.1).
            let rotates: Vec<f32> = attr(self.doc, node, "rotate")
                .map(|v| v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|p| !p.is_empty()).filter_map(number).collect())
                .unwrap_or_default();
            if let Some(&last_rot) = rotates.last() {
                for (i, ch) in chars[start..].iter_mut().enumerate() {
                    let deg = rotates.get(i).copied().unwrap_or(last_rot);
                    ch.rotate.get_or_insert(deg);
                }
            }
        }
        // `textLength` + `lengthAdjust`: recorded inner-to-outer.
        let (rw, _) = self.viewports.last().copied().unwrap_or((100.0, 100.0));
        if let Some(tl) = attr(self.doc, node, "textLength").and_then(|v| length(v, rw)).filter(|&v| v >= 0.0 && v.is_finite()) {
            let scale_glyphs = attr(self.doc, node, "lengthAdjust").is_some_and(|v| v.trim().eq_ignore_ascii_case("spacingAndGlyphs"));
            if start < chars.len() {
                text_lengths.push((start, chars.len(), tl, scale_glyphs));
            }
        }
    }

    pub(crate) fn text(&mut self, node: NodeId, style: &Style, ctm: Transform, depth: usize) {
        for (segs, st) in self.text_runs(node, style, depth) {
            if st.visible {
                self.draw(&segs, &st, ctm, None, None);
            }
        }
    }

    /// The glyph outlines of a `<text>`, in its user space, one path per run
    /// of the same style.
    pub(crate) fn text_runs(&self, node: NodeId, style: &Style, depth: usize) -> Vec<(Vec<Seg>, Style)> {
        let mut out = Vec::new();
        let mut styles = Vec::new();
        let mut chars = Vec::new();
        let mut paths = Vec::new();
        let mut text_lengths = Vec::new();
        self.gather(node, style, &mut styles, &mut chars, &mut paths, &mut text_lengths, None, depth);
        // Trim the ends (only for non-whitespace-preserving characters).
        while chars.last().is_some_and(|c| c.c == ' ' && !c.preserve_ws) {
            chars.pop();
        }
        if chars.first().is_some_and(|c| c.c == ' ' && !c.preserve_ws) {
            let first = chars.remove(0);
            if let Some(next) = chars.first_mut() {
                next.x = next.x.or(first.x);
                next.y = next.y.or(first.y);
                next.rotate = next.rotate.or(first.rotate);
            }
            for tl in &mut text_lengths {
                tl.0 = tl.0.saturating_sub(1);
                tl.1 = tl.1.saturating_sub(1);
            }
        }
        for tl in &mut text_lengths {
            tl.1 = tl.1.min(chars.len());
        }
        // Shaping and outlining cost per character.
        if chars.is_empty() || !self.spend(chars.len() as u64 * GLYPH_COST) {
            return out;
        }
        // Lay out runs: a new run wherever a position is given or the style, rotate or path changes.
        let mut placed: Vec<Placed> = Vec::new();
        // Anchored chunks: (first glyph, start x, path).
        let mut chunks: Vec<(usize, f32, Option<usize>)> = Vec::new();
        let mut pen = pt(0.0, 0.0);
        let mut i = 0;
        while i < chars.len() {
            let first = &chars[i];
            let explicit = first.x.is_some() || first.y.is_some();
            let entering_path = first.path.is_some() && (i == 0 || chars[i - 1].path != first.path);
            if entering_path {
                pen = pt(0.0, pen.y);
            }
            if let Some(x) = first.x {
                pen.x = x;
            }
            if let Some(y) = first.y {
                pen.y = y;
            }
            pen = pen + pt(first.dx.unwrap_or(0.0), first.dy.unwrap_or(0.0));
            if i == 0 || explicit || entering_path || (chars[i - 1].path.is_some() && first.path.is_none()) {
                chunks.push((placed.len(), pen.x, first.path));
            }
            let mut j = i + 1;
            while j < chars.len() {
                let c = &chars[j];
                if c.x.is_some() || c.y.is_some() || c.dx.is_some() || c.dy.is_some() || c.style != first.style || c.path != first.path || c.rotate != first.rotate {
                    break;
                }
                j += 1;
            }
            let fs = styles[first.style].font;
            let rotate = first.rotate.unwrap_or(0.0);
            let run_has_rtl = chars[i..j].iter().any(|c| is_rtl_char(c.c));
            let visual_rtl = fs.direction == Direction::Rtl || run_has_rtl;
            let run: String = if visual_rtl && run_has_rtl {
                chars[i..j].iter().rev().map(|c| c.c).collect()
            } else {
                chars[i..j].iter().map(|c| c.c).collect()
            };
            let run_bytes = run.as_bytes();
            let run_len_chars = j - i;
            if let Some(font) = font_for(&fs) {
                let m = font.v_metrics(fs.size);
                let baseline_shift = match fs.baseline {
                    Baseline::Alphabetic => 0.0,
                    Baseline::Middle => 0.28 * fs.size,
                    Baseline::Central => (m.ascent + m.descent) * 0.5,
                    Baseline::Hanging => m.ascent * 0.8,
                    Baseline::TextBeforeEdge => m.ascent,
                    Baseline::TextAfterEdge | Baseline::Ideographic => m.descent,
                };
                let shift = baseline_shift - fs.baseline_shift;
                for g in font.shape(&run, fs.size) {
                    let mut advance = g.x_advance + fs.letter_spacing;
                    if fs.word_spacing != 0.0 && run_bytes.get(g.cluster as usize) == Some(&b' ') {
                        advance += fs.word_spacing;
                    }
                    let byte_idx = (g.cluster as usize).min(run.len());
                    let char_offset = if run.is_char_boundary(byte_idx) { run[..byte_idx].chars().count() } else { 0 };
                    let logical_offset = if visual_rtl && run_has_rtl && char_offset < run_len_chars {
                        run_len_chars - 1 - char_offset
                    } else {
                        char_offset
                    };
                    placed.push(Placed {
                        glyph: g.glyph,
                        style: first.style,
                        pos: pen + pt(g.x_offset, shift - g.y_offset),
                        advance,
                        rotate,
                        scale_x: 1.0,
                        char_idx: i + logical_offset,
                        path: first.path,
                    });
                    pen.x += advance;
                    if placed.len() > 20_000 {
                        break;
                    }
                }
            }
            i = j;
        }
        // Apply `textLength` adjustments (inner `<tspan>`s before outer `<text>`).
        for &(c_start, c_end, target_len, scale_glyphs) in &text_lengths {
            let Some(p_start) = placed.iter().position(|p| p.char_idx >= c_start && p.char_idx < c_end) else { continue };
            let p_end = placed[p_start..].iter().position(|p| p.char_idx >= c_end).map_or(placed.len(), |off| p_start + off);
            if p_start >= p_end {
                continue;
            }
            let x0 = placed[p_start].pos.x;
            let end_x = placed[p_end - 1].pos.x + placed[p_end - 1].advance;
            let actual = end_x - x0;
            if actual <= 1e-6 {
                continue;
            }
            if scale_glyphs {
                let sx = target_len / actual;
                // Keep each anchored chunk's explicit origin intact (SVG 2 §11.5.1),
                // scaling glyph positions relative to their own chunk's start x.
                let mut cur_origin = x0;
                for idx in p_start..p_end {
                    if let Some(&(_, cx0, _)) = chunks.iter().find(|c| c.0 == idx) {
                        cur_origin = cx0;
                    }
                    let p = &mut placed[idx];
                    p.pos.x = cur_origin + (p.pos.x - cur_origin) * sx;
                    p.advance *= sx;
                    p.scale_x *= sx;
                }
            } else {
                let count = p_end - p_start;
                if count > 1 {
                    let step = (target_len - actual) / (count - 1) as f32;
                    for (idx, p) in placed[p_start..p_end].iter_mut().enumerate() {
                        p.pos.x += step * idx as f32;
                    }
                }
            }
            let delta = target_len - actual;
            let chunk_end = chunks.iter().map(|c| c.0).find(|&c| c >= p_end).unwrap_or(placed.len());
            for p in &mut placed[p_end..chunk_end] {
                p.pos.x += delta;
            }
        }
        // text-anchor shifts each chunk by its width.
        for (k, &(from, x0, _)) in chunks.iter().enumerate() {
            let to = chunks.get(k + 1).map_or(placed.len(), |c| c.0);
            if from >= to {
                continue;
            }
            let end = placed[to - 1].pos.x + placed[to - 1].advance;
            let width = end - x0;
            let chunk_font = styles[placed[from].style].font;
            let shift = match (chunk_font.anchor, chunk_font.direction) {
                (Anchor::Start, Direction::Ltr) | (Anchor::End, Direction::Rtl) => 0.0,
                (Anchor::Middle, _) => -width / 2.0,
                (Anchor::End, Direction::Ltr) | (Anchor::Start, Direction::Rtl) => -width,
            };
            for p in &mut placed[from..to] {
                p.pos.x += shift;
            }
        }
        // Draw, one path per run of the same style.
        let mut k = 0;
        while k < placed.len() {
            let s = placed[k].style;
            let mut segs = Vec::new();
            let fs = styles[s].font;
            let Some(font) = font_for(&fs) else { return out };
            let scale = fs.size / font.units_per_em().max(1) as f32;
            let has_deco = fs.underline || fs.overline || fs.line_through;
            let mut deco_span: Option<(f32, f32, f32)> = None; // (min_x, max_x, baseline_y)
            let emit_deco = |span: Option<(f32, f32, f32)>, segs: &mut Vec<Seg>| {
                let Some((x0, x1, by)) = span else { return };
                if x1 <= x0 {
                    return;
                }
                let m = font.v_metrics(fs.size);
                let th = (fs.size / 14.0).max(0.5);
                let mut add_line = |y: f32| {
                    let (y0, y1) = (y - th * 0.5, y + th * 0.5);
                    segs.extend([Seg::Move(pt(x0, y0)), Seg::Line(pt(x1, y0)), Seg::Line(pt(x1, y1)), Seg::Line(pt(x0, y1)), Seg::Close]);
                };
                if fs.underline {
                    add_line(by + (-m.descent * 0.4).max(th));
                }
                if fs.overline {
                    add_line(by - m.ascent);
                }
                if fs.line_through {
                    add_line(by - m.ascent * 0.35);
                }
            };
            while k < placed.len() && placed[k].style == s {
                let g = &placed[k];
                k += 1;
                if has_deco && g.path.is_none() {
                    let gx0 = g.pos.x;
                    let gx1 = g.pos.x + g.advance;
                    match deco_span {
                        Some((x0, x1, by)) if (by - g.pos.y).abs() < 1e-3 => {
                            deco_span = Some((x0.min(gx0), x1.max(gx1), by));
                        }
                        prev => {
                            emit_deco(prev, &mut segs);
                            deco_span = Some((gx0, gx1, g.pos.y));
                        }
                    }
                }
                let t = match g.path {
                    None => {
                        let t = Transform::translate(g.pos.x, g.pos.y);
                        if g.rotate != 0.0 {
                            let (sin, cos) = g.rotate.to_radians().sin_cos();
                            t.then(Transform([cos, sin, -sin, cos, 0.0, 0.0]))
                        } else {
                            t
                        }
                    }
                    Some(p) => {
                        let tp = &paths[p];
                        // The glyph's midpoint sits on the path, turned to its direction.
                        let Some((at, angle)) = tp.at(tp.start + g.pos.x + g.advance / 2.0) else { continue };
                        let (sin, cos) = (angle + g.rotate.to_radians()).sin_cos();
                        Transform::translate(at.x, at.y).then(Transform([cos, sin, -sin, cos, 0.0, 0.0])).then(Transform::translate(-g.advance / 2.0, g.pos.y))
                    }
                };
                outline(&font.outline(g.glyph), t.then(Transform::scale(scale * g.scale_x, -scale)), &mut segs);
            }
            if has_deco {
                emit_deco(deco_span, &mut segs);
            }
            let mut st = styles[s].clone();
            st.fill_rule = crate::raster::FillRule::NonZero;
            st.clip_rule = crate::raster::FillRule::NonZero;
            out.push((segs, st));
        }
        out
    }
}

fn transform_seg(s: Seg, t: Transform) -> Seg {
    match s {
        Seg::Move(p) => Seg::Move(t.apply(p)),
        Seg::Line(p) => Seg::Line(t.apply(p)),
        Seg::Quad(c, p) => Seg::Quad(t.apply(c), t.apply(p)),
        Seg::Cubic(a, b, p) => Seg::Cubic(t.apply(a), t.apply(b), t.apply(p)),
        Seg::ArcSub(a, b, p) => Seg::ArcSub(t.apply(a), t.apply(b), t.apply(p)),
        Seg::Close => Seg::Close,
    }
}

/// Glyph outline pieces as closed subpaths, through `t`.
fn outline(pieces: &[Segment], t: Transform, out: &mut Vec<Seg>) {
    let p = |q: slop_font::Point| t.apply(pt(q.x, q.y));
    let mut current: Option<(Point, Point)> = None; // (subpath start, pen)
    for piece in pieces {
        let (from, seg) = match *piece {
            Segment::Line(a, b) => (p(a), Seg::Line(p(b))),
            Segment::Quad(a, c, b) => (p(a), Seg::Quad(p(c), p(b))),
            Segment::Cubic(a, c1, c2, b) => (p(a), Seg::Cubic(p(c1), p(c2), p(b))),
        };
        let to = match seg {
            Seg::Line(b) | Seg::Quad(_, b) | Seg::Cubic(_, _, b) | Seg::ArcSub(_, _, b) => b,
            _ => continue,
        };
        match current {
            Some((_, pen)) if (pen - from).len() < 1e-3 => {}
            _ => {
                if current.is_some() {
                    out.push(Seg::Close);
                }
                out.push(Seg::Move(from));
                current = Some((from, from));
            }
        }
        out.push(seg);
        let start = current.map_or(from, |c| c.0);
        current = Some((start, to));
    }
    if current.is_some() {
        out.push(Seg::Close);
    }
}

/// Combining marks and dependent vowel signs that belong to the preceding
/// typographic character cluster (SVG 2 §11.5.1).
fn is_combining_mark(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
        | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
        | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED
        | 0x0900..=0x0903 | 0x093A..=0x094F | 0x0951..=0x0957 | 0x0962..=0x0963
    )
}
