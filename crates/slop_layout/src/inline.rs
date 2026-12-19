//! Inline layout: breaking a run of text, replaced elements and inline-blocks
//! into line boxes that avoid floats (CSS 2.1 sections 9.4.2, 9.5, 10.8).

use crate::bidi;
use crate::block::Place;
use crate::boxes::{BlockBox, Item, Replaced, ReplacedKind};
use crate::{DisplayItem, Engine, Mark, alpha, margin, rgb};
use slop_gfx::FontKey;
use slop_html::NodeId;
use slop_style::{Color, ComputedStyle, Hyphens, LangCase, ObjectFit, Size, TextAlign, TextAlignLast, TextJustify, TextTransform, UnicodeBidi, VerticalAlign};
use std::borrow::Cow;
use std::rc::Rc;

/// Precompose a partially/fully transparent `accent-color` over the Canvas system color (CSS UI 4 §6.1).
fn precompose_accent(c: Color, dark: bool) -> Color {
    if c.a == 255 {
        return c;
    }
    let bg = if dark { 0x12u8 } else { 0xffu8 };
    let a = c.a as f32 / 255.0;
    let mix = |fg: u8| ((bg as f32) * (1.0 - a) + (fg as f32) * a).round().clamp(0.0, 255.0) as u8;
    Color::rgb(mix(c.r), mix(c.g), mix(c.b))
}

/// One piece of inline content after white-space processing.
#[derive(Clone)]
pub(crate) enum Piece<'b> {
    /// Usually a slice of the text it comes from.
    Word { text: Cow<'b, str>, style: Rc<ComputedStyle>, font: FontKey, width: f32, link: Option<NodeId>, background: Option<Color> },
    /// `hyphen`: a soft hyphen, which shows as "-" when a line breaks there.
    /// `tab`: a preserved tab's distance between tab stops (0 for other
    /// spaces); its `width` is set where the line puts it.
    /// `char_space`: true for an actual space character (`' '`), false for
    /// zero-width break opportunities, soft hyphens, and tabs.
    Space { style: Rc<ComputedStyle>, width: f32, link: Option<NodeId>, background: Option<Color>, hyphen: bool, tab: (f32, f32), char_space: bool },
    /// Inter-piece `letter-spacing` gap between adjacent typographic character
    /// units, placed at their closest common ancestor level (CSS Text 3 §8.2).
    LetterSpace(f32),
    /// A replaced element; `width`/`height` are its border box.
    Replaced { r: &'b Replaced, width: f32, height: f32, min_width: f32, margins: [f32; 4] },
    /// An inline-block; `width` is its border box.
    Box { b: &'b BlockBox, width: f32, min_width: f32, margins: [f32; 4] },
    Float(&'b BlockBox),
    Abs(&'b BlockBox),
    /// An inline-level out-of-flow box kept in the line until `finish_line`
    /// resolves its visual x after trailing-space trim, text-align, and bidi.
    AbsInline(&'b BlockBox, Option<u32>),
    Gap(f32),
    Open(u32, Rc<ComputedStyle>, bool),
    Close(u32),
    /// A bidi control character: no width, but it shapes the levels.
    Bidi(char),
    Break(slop_style::Clear),
}

impl Piece<'_> {
    /// The horizontal room a piece takes on its line.
    fn advance(&self) -> f32 {
        match self {
            Piece::Word { width, .. } | Piece::Space { width, .. } | Piece::Gap(width) | Piece::LetterSpace(width) => *width,
            Piece::Replaced { width, margins, .. } | Piece::Box { width, margins, .. } => width + margins[1] + margins[3],
            _ => 0.0,
        }
    }
}

/// Where an inline-block was laid out before its line was finished.
#[derive(Clone, Copy)]
struct Laid {
    start: Mark,
    end: Mark,
    x: f32,
    y: f32,
    /// Margin-box height and the baseline's distance from its top.
    height: f32,
    baseline: f32,
}

/// A positioned piece of a line; `x` is relative to the line's left edge.
struct Fragment<'b> {
    x: f32,
    piece: Piece<'b>,
    laid: Option<Laid>,
    /// Bidi embedding level: odd is right-to-left.
    level: u8,
}

/// The line being filled.
struct Lines<'b> {
    y: f32,
    line: Vec<Fragment<'b>>,
    x: f32,
    /// A collapsible space and its bidi level, kept until something follows it.
    pending: Option<(Piece<'b>, u8)>,
    /// (left edge, width) left by floats for the current line.
    band: (f32, f32),
    /// The last thing on the line was an atomic box: a break may follow it.
    after_atomic: bool,
    /// A space was put on the line ahead of an inline element's edge or a
    /// bidi control: the line may still break there.
    after_space: bool,
    /// Whether the space that set `after_space` was one a line may wrap at.
    space_wraps: Option<bool>,
    first_baseline: Option<f32>,
    last_baseline: Option<f32>,
    /// The block's `::first-line` style, for its first line.
    first_line: Option<Rc<ComputedStyle>>,
    /// The line being finished ends because it is full (not at a forced
    /// break or the end of the block): `text-align: justify` stretches it.
    wrapped: bool,
    /// Floats met in the middle of a line: placed when it ends.
    floats: Vec<&'b BlockBox>,
    /// Absolutely positioned boxes that were block-level, met after content
    /// on the line: their static position is below it (with the positioned
    /// inline element that contains them, if any).
    blocks_after: Vec<(&'b BlockBox, Option<u32>)>,
    /// Decorated inline elements still open at the start of the next line.
    open: Vec<(u32, Rc<ComputedStyle>, bool)>,
    /// True only for the final `finish_line` call at the end of `layout_inline`.
    is_last_line: bool,
    /// Deferred `text-box-trim: trim-end` reduction for the last kept line when
    /// it was flushed before we knew no further content would follow.
    pending_end_trim: Option<f32>,
    /// Minimum block-end y (initialized to `cy`, raised by `<br style="clear:...">`).
    min_y: f32,
    /// Whether a character-bearing piece has been placed on the current line.
    has_prev_char: bool,
    /// Minimum inline-element stack depth reached since the last char-bearing piece.
    ls_min_depth: usize,
    /// Index in `line` where an inter-piece `Piece::LetterSpace` should be inserted.
    ls_insert_pos: usize,
    /// Inter-piece letter-spacing before the pending collapsible space.
    pending_ls: f32,
    /// Line box y-ranges `(y0, y1)` collected for multicol `orphans` / `widows`.
    frag_lines: Vec<(f32, f32)>,
    /// Block container's `(ascent, descent)` from `v_metrics_styled`, cached once per block.
    parent_vm: (f32, f32),
}

/// The content-box size of a replaced element (CSS 2.1 10.3.2, 10.6.2).
/// `cw` is `None` when measuring intrinsic sizes: percentages act as auto.
/// `ch` is the block's definite height, for vertical percentages.
pub(crate) fn replaced_size(r: &Replaced, cw: Option<f32>, ch: Option<f32>, forced_h: bool) -> (f32, f32) {
    let s = &r.style;
    let pad_basis = cw.unwrap_or(0.0);
    let hb = s.padding[1].resolve(pad_basis) + s.padding[3].resolve(pad_basis) + s.border_width[1] + s.border_width[3];
    let vb = s.padding[0].resolve(pad_basis) + s.padding[2].resolve(pad_basis) + s.border_width[0] + s.border_width[2];
    let horizontal = |sz: &Size| match sz {
        Size::Len(l) if l.has_percentage() => cw.map(|c| l.resolve(c)),
        Size::Len(l) => Some(l.resolve(0.0)),
        Size::Auto => None,
    };
    let vertical = |sz: &Size| match sz {
        Size::Len(l) if !l.has_percentage() => Some(l.resolve(0.0)),
        Size::Len(l) => ch.map(|c| l.resolve(c)),
        Size::Auto => None,
    };
    let inner = |v: f32, b: f32| if s.border_box { (v - b).max(0.0) } else { v };
    let flex_forced_w = (r.fill || (r.stretch && r.fill_v && s.width.is_auto() && forced_h)) && cw.is_some();
    let flex_forced_h = (r.fill_v || (r.stretch && s.height.is_auto())) && forced_h && ch.is_some() && cw.is_some();
    let css_w = if flex_forced_w {
        cw.map(|c| (c - hb).max(0.0))
    } else if s.width_intrinsic == 5 {
        cw.map(|c| (c - margin(&s.margin[1], c) - margin(&s.margin[3], c) - hb).max(0.0))
    } else {
        horizontal(&s.width).map(|w| inner(w, hb))
    };
    let css_h = if flex_forced_h {
        ch.map(|c| (c - vb).max(0.0))
    } else if s.height_intrinsic == 5 {
        ch.map(|c| (c - margin(&s.margin[0], pad_basis) - margin(&s.margin[2], pad_basis) - vb).max(0.0))
    } else {
        vertical(&s.height).map(|h| inner(h, vb))
            // A stretched flex item fills the line's height with its border box.
            .or_else(|| ch.filter(|_| r.stretch && cw.is_some() && s.height.is_auto()).map(|c| (c - vb).max(0.0)))
    };
    let z = if s.effective_zoom > 0.0 { s.effective_zoom } else { 1.0 };
    let z_pair = |(w, h): (f32, f32)| (w * z, h * z);
    let z_default = z_pair(r.default);
    let view_box_intrinsic = r.intrinsic.map(|(nw, nh)| {
        if matches!(r.kind, ReplacedKind::Image | ReplacedKind::Svg) && nw > 0.0 && nh > 0.0 {
            if let Some([_, _, vw, vh]) = s.object_view_box.resolve(nw, nh) {
                return (vw, vh);
            }
        }
        (nw, nh)
    });
    let raw_natural = view_box_intrinsic.map(z_pair).or_else(|| match r.attr {
        (Some(w), Some(h)) => Some((w * z, h * z)),
        (Some(w), None) if r.default.1 > 0.0 => Some((w * z, z_default.1)),
        (None, Some(h)) if r.default.0 > 0.0 => Some((z_default.0, h * z)),
        _ => None,
    });
    // CSS Containment 2/3 §3.2: size containment gives replaced elements an
    // intrinsic size of 0x0 (or `contain-intrinsic-size`) and suppresses the
    // natural aspect ratio; `inline-size` containment suppresses only the
    // inline axis (logical width here after `orient`) and natural aspect ratio.
    // Form controls (select, input, textarea, meter, progress) size as if they
    // had no contents rather than collapsing to 0x0; HTML/SVG `width`/`height`
    // attributes are presentational hints (including `aspect-ratio` when both
    // are positive) and continue to apply.
    let is_form_control = matches!(
        r.kind,
        ReplacedKind::Control { .. } | ReplacedKind::ListBox(_) | ReplacedKind::Gauge { .. } | ReplacedKind::Swatch(_)
    );
    let attr_w = r.attr.0.map(|w| w * z);
    let attr_h = r.attr.1.map(|h| h * z);
    let attr_ratio = match (attr_w, attr_h) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
        _ => None,
    };
    let (natural, z_default, ratio, ratio_from_css) = if !is_form_control && s.contain_size == 2 {
        let ci_w = s.contain_intrinsic[0].unwrap_or(0.0);
        let ci_h = s.contain_intrinsic[1].unwrap_or(0.0);
        let css_r = s.aspect_ratio.filter(|r| *r > 0.0);
        (
            Some((ci_w, ci_h)),
            (ci_w, ci_h),
            css_r.or(attr_ratio),
            css_r.is_some(),
        )
    } else if !is_form_control && s.contain_size == 1 {
        let ci_w = s.contain_intrinsic[0].unwrap_or(0.0);
        let nat_h = raw_natural.map(|n| n.1).or(attr_h).unwrap_or(z_default.1);
        let css_r = s.aspect_ratio.filter(|r| *r > 0.0);
        (
            Some((ci_w, nat_h)),
            (ci_w, nat_h),
            css_r.or(attr_ratio),
            css_r.is_some(),
        )
    } else if is_form_control && s.contain_size > 0 {
        let base_w = raw_natural.map(|n| n.0).or(attr_w).unwrap_or(z_default.0);
        let base_h = raw_natural.map(|n| n.1).or(attr_h).unwrap_or(z_default.1);
        let ci_w = s.contain_intrinsic[0].unwrap_or(base_w);
        let ci_h = if s.contain_size == 2 {
            s.contain_intrinsic[1].unwrap_or(base_h)
        } else {
            base_h
        };
        let css_r = s.aspect_ratio.filter(|r| *r > 0.0);
        (
            Some((ci_w, ci_h)),
            (ci_w, ci_h),
            css_r.or(attr_ratio),
            css_r.is_some(),
        )
    } else {
        let nat_ratio = raw_natural
            .filter(|n| n.0 > 0.0 && n.1 > 0.0)
            .map(|n| n.0 / n.1)
            .or(r.ratio_only);
        let css_r = s.aspect_ratio.filter(|r| *r > 0.0);
        // CSS Sizing 4 §5.1: `auto <ratio>` uses the natural aspect ratio when a
        // replaced element has one, falling back to `<ratio>` otherwise.
        let (ratio, from_css) = if s.aspect_auto {
            match nat_ratio {
                Some(nr) => (Some(nr), false),
                None => (css_r, css_r.is_some()),
            }
        } else {
            match css_r {
                Some(cr) => (Some(cr), true),
                None => (nat_ratio, false),
            }
        };
        (raw_natural, z_default, ratio, from_css)
    };
    let ratio_border_box = s.border_box && ratio_from_css && !s.aspect_auto;
    // A CSS size on one axis overrides the attribute on the other when the
    // aspect ratio is known (`width: 100%; height: auto`).
    let w0 = css_w.or(if css_h.is_some() && ratio.is_some() { None } else { attr_w });
    let h0 = css_h.or(if css_w.is_some() && ratio.is_some() { None } else { attr_h });
    let (mut w, mut h) = match (w0, h0) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (
            w,
            ratio.map_or(natural.map_or(z_default.1, |n| n.1), |q| {
                if ratio_border_box { ((w + hb) / q - vb).max(0.0) } else { w / q }
            }),
        ),
        (None, Some(h)) => (
            ratio.map_or(natural.map_or(z_default.0, |n| n.0), |q| {
                if ratio_border_box { ((h + vb) * q - hb).max(0.0) } else { h * q }
            }),
            h,
        ),
        (None, None) => match (natural, r.ratio_only, cw) {
            (Some((nw, nh)), _, _) => {
                // CSS Images 3 §5.3 / CSSWG #6286: a zero natural height with a
                // non-zero natural width and a fallback ratio (viewBox or CSS
                // `aspect-ratio`) derives height from width / ratio.
                if nw > 0.0 && nh == 0.0 {
                    if let Some(q) = ratio { (nw, nw / q) } else { (nw, 0.0) }
                } else {
                    (nw, nh)
                }
            }
            (None, Some(q), Some(c)) => {
                let w = (c - hb).max(0.0);
                (w, w / q)
            }
            (None, Some(_), None) => (0.0, 0.0),
            (None, None, _) => z_default,
        },
    };
    let intr_w = natural
        .map(|n| n.0)
        .or_else(|| match (css_h, ratio) {
            (Some(ch), Some(q)) => Some(ch * q),
            _ => None,
        })
        .unwrap_or(z_default.0);
    let intr_h = natural
        .map(|n| n.1)
        .or_else(|| match (css_w, ratio) {
            (Some(cw), Some(q)) => Some(cw / q),
            _ => None,
        })
        .unwrap_or(z_default.1);
    let max_w = if s.max_width_intrinsic == 5 {
        cw.map(|c| (c - margin(&s.margin[1], c) - margin(&s.margin[3], c) - hb).max(0.0))
    } else if matches!(s.max_width_intrinsic, 1..=3) {
        Some(intr_w)
    } else {
        horizontal(&s.max_width).map(|m| inner(m, hb))
    };
    let min_w = if s.min_width_intrinsic == 5 {
        cw.map(|c| (c - margin(&s.margin[1], c) - margin(&s.margin[3], c) - hb).max(0.0))
    } else if matches!(s.min_width_intrinsic, 1..=3) {
        Some(intr_w)
    } else {
        let m = if s.min_width.has_percentage() { cw.map_or(0.0, |c| s.min_width.resolve(c)) } else { s.min_width.resolve(0.0) };
        if m > 0.0 { Some(inner(m, hb)) } else { None }
    };
    let max_h = if s.max_height_intrinsic == 5 {
        ch.map(|c| (c - margin(&s.margin[0], pad_basis) - margin(&s.margin[2], pad_basis) - vb).max(0.0))
    } else if matches!(s.max_height_intrinsic, 1..=3) {
        Some(intr_h)
    } else {
        vertical(&s.max_height).map(|m| inner(m, vb))
    };
    let min_h = if s.min_height_intrinsic == 5 {
        ch.map(|c| (c - margin(&s.margin[0], pad_basis) - margin(&s.margin[2], pad_basis) - vb).max(0.0))
    } else if matches!(s.min_height_intrinsic, 1..=3) {
        Some(intr_h)
    } else {
        let m = if s.min_height.has_percentage() { ch.map_or(0.0, |c| s.min_height.resolve(c)) } else { s.min_height.resolve(0.0) };
        if m > 0.0 { Some(inner(m, vb)) } else { None }
    };
    // CSS 2.1 §10.4 constraint-transfer table when both width and height are auto
    // and the element has an intrinsic ratio.
    if let (None, None, Some(q)) = (css_w, css_h, ratio) {
        let mw_min = min_w.unwrap_or(0.0);
        let mh_min = min_h.unwrap_or(0.0);
        let over_w = max_w.is_some_and(|mx| w > mx);
        let under_w = w < mw_min;
        let over_h = max_h.is_some_and(|mx| h > mx);
        let under_h = h < mh_min;
        match (over_w, under_w, over_h, under_h) {
            (true, false, true, false) => {
                let (mxw, mxh) = (max_w.unwrap(), max_h.unwrap());
                if mxw / w <= mxh / h {
                    w = mxw;
                    h = (mxw / q).max(mh_min);
                } else {
                    h = mxh;
                    w = (mxh * q).max(mw_min);
                }
            }
            (false, true, false, true) => {
                if mw_min / w <= mh_min / h {
                    h = mh_min;
                    w = max_w.map_or(mh_min * q, |mxw| mxw.min(mh_min * q));
                } else {
                    w = mw_min;
                    h = max_h.map_or(mw_min / q, |mxh| mxh.min(mw_min / q));
                }
            }
            (true, false, false, false) => {
                let mxw = max_w.unwrap();
                w = mxw;
                h = (mxw / q).max(mh_min);
            }
            (false, true, false, false) => {
                w = mw_min;
                h = max_h.map_or(mw_min / q, |mxh| mxh.min(mw_min / q));
            }
            (false, false, true, false) => {
                let mxh = max_h.unwrap();
                h = mxh;
                w = (mxh * q).max(mw_min);
            }
            (false, false, false, true) => {
                h = mh_min;
                w = max_w.map_or(mh_min * q, |mxw| mxw.min(mh_min * q));
            }
            (false, true, true, false) => {
                w = mw_min;
                h = max_h.unwrap();
            }
            (true, false, false, true) => {
                w = max_w.unwrap();
                h = mh_min;
            }
            _ => {}
        }
    } else {
        if !flex_forced_w {
            if let Some(max) = max_w {
                if w > max {
                    if let (None, Some(q)) = (css_h, ratio) {
                        h = max / q;
                    }
                    w = max;
                }
            }
            if let Some(min) = min_w {
                if w < min {
                    if let (None, Some(q)) = (css_h, ratio) {
                        h = min / q;
                    }
                    w = min;
                }
            }
        }
        if !flex_forced_h {
            if let Some(max) = max_h {
                if h > max {
                    if let (None, Some(q)) = (css_w, ratio) {
                        w = max * q;
                    }
                    h = max;
                }
            }
            if let Some(min) = min_h {
                if h < min {
                    if let (None, Some(q)) = (css_w, ratio) {
                        w = min * q;
                    }
                    h = min;
                }
            }
        }
    }
    (w.max(0.0), h.max(0.0))
}

#[inline]
fn effective_letter_spacing(style: &ComputedStyle) -> f32 {
    style.letter_spacing + style.letter_spacing_pct / 100.0 * style.font_size
}

#[inline]
fn effective_word_spacing(style: &ComputedStyle) -> f32 {
    style.word_spacing + style.word_spacing_pct / 100.0 * style.font_size
}

/// The string rendered at a hyphenation break (`hyphenate-character`, CSS Text 4 §6.2).
fn hyphenate_str(style: &ComputedStyle) -> &str {
    if let Some(raw) = style.extra_computed_value("hyphenate-character") {
        let trimmed = raw.trim();
        if !trimmed.eq_ignore_ascii_case("auto") {
            if trimmed.len() >= 2
                && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
                    || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
            {
                return &trimmed[1..trimmed.len() - 1];
            }
            return trimmed;
        }
    }
    "-"
}

/// Unicode combining marks (`Mn`, `Mc`, `Me`) that attach to their preceding
/// base character as part of a single typographic character unit (CSS Text 3 §8.2).
#[inline]
fn is_combining_mark(c: char) -> bool {
    let u = c as u32;
    if u < 0x0300 {
        return false;
    }
    matches!(
        u,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981..=0x0983
            | 0x09BC
            | 0x09BE..=0x09C4
            | 0x09C7..=0x09C8
            | 0x09CB..=0x09CD
            | 0x09D7
            | 0x09E2..=0x09E3
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
    )
}

/// Default-ignorable / zero-width format characters (`Cf`) ignored by
/// `letter-spacing` (CSS Text 3 §8.2).
#[inline]
fn is_zero_width_format(c: char) -> bool {
    let u = c as u32;
    if u < 0x00AD {
        return false;
    }
    matches!(
        u,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0000..=0xE0FFF
    )
}

#[inline]
fn count_grapheme_units(s: &str) -> usize {
    if s.bytes().all(|b| b < 0x80) {
        s.len()
    } else {
        s.chars().filter(|&c| !is_combining_mark(c) && !is_zero_width_format(c)).count()
    }
}

#[inline]
fn piece_has_chars(p: &Piece) -> bool {
    match p {
        Piece::Word { text, .. } => count_grapheme_units(text) > 0,
        Piece::Space { char_space, .. } => *char_space,
        Piece::Box { .. } | Piece::Replaced { .. } => true,
        _ => false,
    }
}

/// Opening brackets/quotes (`Ps`, `Pi`, `Pf`, ASCII quotes, `U+3000`) for
/// `hanging-punctuation: first` (CSS Text 3 §9.2).
#[inline]
fn is_hanging_first(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | '(' | '[' | '{'
            | '\u{00AB}' | '\u{00BB}'
            | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}'
            | '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}'
            | '\u{2039}' | '\u{203A}'
            | '\u{2045}' | '\u{207D}' | '\u{208D}'
            | '\u{2308}' | '\u{230A}' | '\u{2329}'
            | '\u{2768}' | '\u{276A}' | '\u{276C}' | '\u{276E}' | '\u{2770}' | '\u{2772}' | '\u{2774}'
            | '\u{27C5}' | '\u{27E6}' | '\u{27E8}' | '\u{27EA}' | '\u{27EC}' | '\u{27EE}'
            | '\u{2983}' | '\u{2985}' | '\u{2987}' | '\u{2989}' | '\u{298B}' | '\u{298D}' | '\u{298F}'
            | '\u{2991}' | '\u{2993}' | '\u{2995}' | '\u{2997}' | '\u{29D8}' | '\u{29DA}' | '\u{29FC}'
            | '\u{2E22}' | '\u{2E24}' | '\u{2E26}' | '\u{2E28}'
            | '\u{3000}'
            | '\u{3008}' | '\u{300A}' | '\u{300C}' | '\u{300E}' | '\u{3010}'
            | '\u{3014}' | '\u{3016}' | '\u{3018}' | '\u{301A}' | '\u{301D}'
            | '\u{FD3E}' | '\u{FE17}'
            | '\u{FE35}' | '\u{FE37}' | '\u{FE39}' | '\u{FE3B}' | '\u{FE3D}' | '\u{FE3F}'
            | '\u{FE41}' | '\u{FE43}' | '\u{FE47}'
            | '\u{FE59}' | '\u{FE5B}' | '\u{FE5D}'
            | '\u{FF08}' | '\u{FF3B}' | '\u{FF5B}' | '\u{FF5F}' | '\u{FF62}'
    )
}

/// Closing brackets/quotes (`Pe`, `Pi`, `Pf`, ASCII quotes) for
/// `hanging-punctuation: last` (CSS Text 3 §9.2).
#[inline]
fn is_hanging_last(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | ')' | ']' | '}'
            | '\u{00AB}' | '\u{00BB}'
            | '\u{2018}' | '\u{2019}' | '\u{201B}'
            | '\u{201C}' | '\u{201D}' | '\u{201F}'
            | '\u{2039}' | '\u{203A}'
            | '\u{2046}' | '\u{207E}' | '\u{208E}'
            | '\u{2309}' | '\u{230B}' | '\u{232A}'
            | '\u{2769}' | '\u{276B}' | '\u{276D}' | '\u{276F}' | '\u{2771}' | '\u{2773}' | '\u{2775}'
            | '\u{27C6}' | '\u{27E7}' | '\u{27E9}' | '\u{27EB}' | '\u{27ED}' | '\u{27EF}'
            | '\u{2984}' | '\u{2986}' | '\u{2988}' | '\u{298A}' | '\u{298C}' | '\u{298E}' | '\u{2990}'
            | '\u{2992}' | '\u{2994}' | '\u{2996}' | '\u{2998}' | '\u{29D9}' | '\u{29DB}' | '\u{29FD}'
            | '\u{2E23}' | '\u{2E25}' | '\u{2E27}' | '\u{2E29}'
            | '\u{3009}' | '\u{300B}' | '\u{300D}' | '\u{300F}' | '\u{3011}'
            | '\u{3015}' | '\u{3017}' | '\u{3019}' | '\u{301B}' | '\u{301E}' | '\u{301F}'
            | '\u{FD3F}' | '\u{FE18}'
            | '\u{FE36}' | '\u{FE38}' | '\u{FE3A}' | '\u{FE3C}' | '\u{FE3E}' | '\u{FE40}'
            | '\u{FE42}' | '\u{FE44}' | '\u{FE48}'
            | '\u{FE5A}' | '\u{FE5C}' | '\u{FE5E}'
            | '\u{FF09}' | '\u{FF3D}' | '\u{FF5D}' | '\u{FF60}' | '\u{FF63}'
    )
}

/// Stops and commas for `hanging-punctuation: force-end | allow-end`
/// (CSS Text 3 §9.2).
#[inline]
fn is_hanging_stop_or_comma(c: char) -> bool {
    matches!(
        c,
        ',' | '.'
            | '\u{060C}' | '\u{06D4}'
            | '\u{3001}' | '\u{3002}'
            | '\u{FE50}' | '\u{FE52}'
            | '\u{FF0C}' | '\u{FF0E}'
            | '\u{FF61}' | '\u{FF64}'
    )
}

#[inline]
fn is_vertical_typographic(wm: u8) -> bool {
    matches!(wm, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
}

/// UTR #50 `Vertical_Orientation` (`U` and `Tu` upright; `R` and `Tr` sideways).
fn is_utr50_upright(c: char) -> bool {
    let cp = c as u32;
    if cp <= 0x007F {
        return false;
    }
    match cp {
        // Latin-1 symbols with Vertical_Orientation = U
        0x00A9 | 0x00AE | 0x00B1 | 0x00BC..=0x00BE | 0x00D7 | 0x00F7 => true,
        // Hangul Jamo
        0x1100..=0x11FF => true,
        // General Punctuation / Symbols with U
        0x2016 | 0x2020..=0x2021 | 0x2030..=0x2031 | 0x203B..=0x203C | 0x2042 | 0x2047..=0x2049 | 0x2051 => true,
        // Enclosed Alphanumerics & Misc Symbols & Dingbats
        0x2460..=0x24FF | 0x2600..=0x27BF => true,
        // CJK Radicals, Kangxi, IDC
        0x2E80..=0x2FFF => true,
        // CJK Symbols & Punctuation (excluding Tr brackets/wave-dash: 3008..3011, 3014..301F, 3030)
        0x3000..=0x3007 | 0x3012..=0x3013 | 0x3020..=0x302F | 0x3031..=0x303F => true,
        // Hiragana & Katakana (excluding U+30FC prolonged sound mark which is Tr)
        0x3040..=0x30FB | 0x30FD..=0x30FF => true,
        // Bopomofo, Hangul Compat Jamo, Kanbun, CJK Strokes, Enclosed CJK, CJK Compat, Ext A, Yijing, CJK Unified
        0x3100..=0x9FFF => true,
        // Yi Syllables & Radicals, Hangul Jamo Ext-A, Hangul Syllables & Ext-B
        0xA000..=0xA4CF | 0xA960..=0xA97F | 0xAC00..=0xD7FF => true,
        // CJK Compatibility Ideographs, Vertical Forms, CJK Compat Forms, Small Form Variants
        0xF900..=0xFAFF | 0xFE10..=0xFE1F | 0xFE30..=0xFE6F => true,
        // Fullwidth Forms (excluding Tr brackets/hyphens/tilde)
        0xFF01..=0xFF07 | 0xFF0A..=0xFF0C | 0xFF0E..=0xFF3A | 0xFF3C | 0xFF3E..=0xFF5A | 0xFF5C | 0xFF5F..=0xFF60 => true,
        // Fullwidth Currency / Symbols
        0xFFE0..=0xFFE6 => true,
        // Emoji, Pictographs, CJK Extensions B..I & Compat Supplement
        0x1F000..=0x1FAFF | 0x20000..=0x3FFFF => true,
        _ => false,
    }
}

#[inline]
fn is_vertical_upright(c: char, orientation: slop_style::TextOrientation) -> bool {
    match orientation {
        slop_style::TextOrientation::Upright => true,
        slop_style::TextOrientation::Sideways => false,
        slop_style::TextOrientation::Mixed => is_utr50_upright(c),
    }
}

/// Transform inside a vertical typographic layer that renders text upright in
/// physical space with optional horizontal compression `scale_x`.
#[inline]
fn upright_counter_matrix(wm: u8, scale_x: f32) -> [f32; 4] {
    match wm {
        crate::orient::VERTICAL_LR => [0.0, scale_x, 1.0, 0.0],
        _ => [0.0, -scale_x, 1.0, 0.0],
    }
}

/// Non-ASCII LTR Latin letters and common typographic punctuation that have no
/// bidi, combining-mark, whitespace, or control effects under
/// `word-break: normal | break-word` (with `–`/`—` break-after handled by
/// `is_dash_break_at`).
#[inline]
fn is_simple_latin_non_ascii(c: char, allow_nbsp: bool) -> bool {
    let u = c as u32;
    if u == 0x00A0 {
        return allow_nbsp;
    }
    matches!(
        u,
        0x00A1..=0x00AC
            | 0x00AE..=0x00AF
            | 0x00B2..=0x024F
            | 0x2013..=0x2014
            | 0x2018..=0x201A
            | 0x201C..=0x201E
            | 0x2022
            | 0x2026
            | 0x2032..=0x2033
            | 0x2039..=0x203A
            | 0x20AC
            | 0x2122
            | 0x2212
    )
}

#[inline]
fn is_simple_latin_chars(text: &str, collapses_spaces: bool, allow_nbsp: bool) -> bool {
    let bytes = text.as_bytes();
    if text.is_ascii() {
        return if collapses_spaces {
            bytes.iter().all(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x21..=0x7e) && b != b'|')
        } else {
            bytes.iter().all(|&b| matches!(b, b' ' | b'\n' | 0x21..=0x7e) && b != b'|')
        };
    }
    text.chars().all(|c| {
        let u = c as u32;
        if u < 0x80 {
            let b = u as u8;
            if collapses_spaces {
                matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x21..=0x7e) && b != b'|'
            } else {
                matches!(b, b' ' | b'\n' | 0x21..=0x7e) && b != b'|'
            }
        } else {
            is_simple_latin_non_ascii(c, allow_nbsp)
        }
    })
}

#[inline]
fn starts_with_letter_at(text: &str, byte_idx: usize) -> bool {
    let b = text.as_bytes()[byte_idx];
    if b < 0x80 {
        b.is_ascii_alphabetic()
    } else {
        text[byte_idx..].chars().next().is_some_and(char::is_alphabetic)
    }
}

#[inline]
fn style_strictness(style: &ComputedStyle) -> crate::linebreak::Strictness {
    match (style.line_break_strictness, style.cjk_lang) {
        (1, true) => crate::linebreak::Strictness::CjkLoose,
        (1, false) => crate::linebreak::Strictness::Loose,
        (2, true) => crate::linebreak::Strictness::CjkStrict,
        (2, false) => crate::linebreak::Strictness::Strict,
        (_, true) => crate::linebreak::Strictness::CjkNormal,
        (_, false) => crate::linebreak::Strictness::Normal,
    }
}

/// Whether a zero-width break opportunity exists at byte index `i` (between the
/// character ending at `i` and the non-space character starting at `i`) for
/// ASCII hyphen `'-'` or UTF-8 en/em dashes (`–` U+2013, `—` U+2014).
#[inline]
fn is_dash_break_at(text: &str, bytes: &[u8], i: usize, style: &ComputedStyle) -> bool {
    let prev = bytes[i - 1];
    if prev == b'-' {
        return starts_with_letter_at(text, i);
    }
    if i >= 3 && bytes[i - 3] == 0xE2 && bytes[i - 2] == 0x80 && matches!(prev, 0x93 | 0x94) {
        let dash = if prev == 0x93 { '\u{2013}' } else { '\u{2014}' };
        return text[i..].chars().next().is_some_and(|after| {
            crate::linebreak::may_break_in(dash, after, crate::linebreak::Mode::Normal, style_strictness(style))
        });
    }
    false
}

/// Fast-path eligibility for ASCII and simple LTR Latin text in `pieces()` and
/// `inline_intrinsic_for()`: covers `normal`, `nowrap`, `pre-wrap`, and `pre`
/// with normal/break-word wrapping (excluding tabs/CR/FF in preserved modes,
/// `|`, control chars, combining marks, and complex scripts).
#[inline]
fn is_fast_ascii_pieces(text: &str, style: &ComputedStyle) -> bool {
    let ws = style.white_space;
    if !matches!(
        ws,
        slop_style::WhiteSpace::Normal
            | slop_style::WhiteSpace::Nowrap
            | slop_style::WhiteSpace::PreWrap
            | slop_style::WhiteSpace::Pre
    ) || style.text_transform != TextTransform::None
        || style.text_transform_flags != 0
        || style.line_break_anywhere
        || !matches!(style.word_break, 0 | 3)
        || style.hanging_punctuation != 0
        || (is_vertical_typographic(style.writing_mode)
            && (style.text_orientation == slop_style::TextOrientation::Upright || style.text_combine_upright))
    {
        return false;
    }
    is_simple_latin_chars(text, ws.collapses_spaces(), effective_word_spacing(style) == 0.0)
}

/// Fast-path eligibility for single-item `layout_inline`: normal, nowrap, or
/// pre-wrap ASCII and simple LTR Latin text, including ASCII hyphens (`'-'`)
/// and en/em dashes (`–`/`—`), which introduce zero-width break opportunities.
#[inline]
fn is_simple_ascii_text_with_hyphens(text: &str, style: &ComputedStyle) -> bool {
    matches!(
        style.white_space,
        slop_style::WhiteSpace::Normal | slop_style::WhiteSpace::Nowrap | slop_style::WhiteSpace::PreWrap
    )
        && style.text_transform == TextTransform::None
        && style.text_transform_flags == 0
        && !style.line_break_anywhere
        && matches!(style.word_break, 0 | 3)
        && style.hanging_punctuation == 0
        && !(is_vertical_typographic(style.writing_mode)
            && (style.text_orientation == slop_style::TextOrientation::Upright || style.text_combine_upright))
        && is_simple_latin_chars(text, style.white_space.collapses_spaces(), effective_word_spacing(style) == 0.0)
}

impl<'b> Engine<'_, 'b> {
    /// White-space processing: split items into words, spaces and boxes.
    /// `cw` is the available width, or `None` when measuring intrinsic sizes.
    pub(crate) fn pieces(&mut self, items: &'b [Item], cw: Option<f32>) -> Vec<Piece<'b>> {
        let mut out = Vec::with_capacity(items.len().saturating_mul(2));
        let mut after_space = true; // collapses leading spaces of the block
        let mut at_word_start = true; // tracks word boundaries across inline items for `capitalize`
        for item in items {
            match item {
                Item::Gap(w) => {
                    out.push(Piece::Gap(*w));
                    at_word_start = true;
                }
                Item::Open(id, style, is_link) => out.push(Piece::Open(*id, style.clone(), *is_link)),
                Item::Close(id) => out.push(Piece::Close(*id)),
                Item::Bidi(c) => out.push(Piece::Bidi(*c)),
                Item::FirstLine(_) => {}
                Item::Break(clear) => {
                    // A collapsible space before a forced break goes; a
                    // preserved one stays.
                    pop_collapsible_space(&mut out);
                    out.push(Piece::Break(*clear));
                    after_space = true;
                    at_word_start = true;
                }
                Item::Float(b) => out.push(Piece::Float(b)),
                Item::Abs(b) => out.push(Piece::Abs(b)),
                Item::Replaced(r) => {
                    let s = &r.style;
                    let basis = cw.unwrap_or(0.0);
                    let (mut w, h) = replaced_size(r, cw, self.inline_ch, self.inline_ch_forced);
                    let hb = s.padding[1].resolve(basis) + s.padding[3].resolve(basis) + s.border_width[1] + s.border_width[3];
                    let vb = s.padding[0].resolve(basis) + s.padding[2].resolve(basis) + s.border_width[0] + s.border_width[2];
                    let margins = if r.margins { [0usize, 1, 2, 3].map(|i| margin(&s.margin[i], basis)) } else { [0.0; 4] };
                    // Ratio-only replaced elements (e.g. `<svg viewBox>` without
                    // natural width/height) have 0 min-content and default-object
                    // max-content when measured intrinsically (CSS Images 3 §5.3).
                    let ratio_only_intr = cw.is_none() && r.intrinsic.is_none() && r.attr.0.is_none() && r.attr.1.is_none() && s.width.is_auto() && s.height.is_auto() && r.ratio_only.is_some();
                    if ratio_only_intr {
                        let q = r.ratio_only.unwrap();
                        w = (150.0 * q).min(300.0);
                    }
                    // Non-compressible button inputs (`submit`/`button`/`reset`):
                    // measure their actual label text width for accurate min-content.
                    let button_text_w = if !r.compressible {
                        if let ReplacedKind::Control { label: Some(lbl), hint: false, check: None, multiline: false, arrow: false, .. } = &r.kind {
                            let font = self.font(s);
                            Some(self.measure(font, lbl, s.font_size))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    // An image or compressible form control that may shrink with its
                    // container resolves percentage parts of its width to 0 for
                    // min-content (CSS Sizing 3 §5.1 / Flexbox §4.5).
                    let min_width = if ratio_only_intr {
                        hb
                    } else if let Some(tw) = button_text_w {
                        tw + hb
                    } else if r.compressible {
                        match &s.width {
                            Size::Len(l) if l.has_percentage() => {
                                let base = l.resolve(0.0).max(0.0);
                                if s.border_box { base.max(hb) } else { base + hb }
                            }
                            _ if matches!(&s.max_width, Size::Len(l) if l.has_percentage()) => hb,
                            _ => w + hb,
                        }
                    } else {
                        let flexible = matches!(&s.max_width, Size::Len(l) if l.has_percentage()) || matches!(&s.width, Size::Len(l) if l.has_percentage());
                        if flexible { hb } else { w + hb }
                    };
                    out.push(Piece::Replaced { r, width: w + hb, height: h + vb, min_width, margins });
                    after_space = false;
                    at_word_start = true;
                }
                Item::Box(b) => {
                    let s = b.style.clone();
                    let basis = cw.unwrap_or(0.0);
                    let margins = [0usize, 1, 2, 3].map(|i| margin(&s.margin[i], basis));
                    let mh = margins[1] + margins[3];
                    let (width, min_width) = match cw {
                        Some(cw) => {
                            let w = self.fit_width(b, cw);
                            (w, w)
                        }
                        None => {
                            let (mn, mx) = self.intrinsic(b);
                            (mx - mh, mn - mh)
                        }
                    };
                    out.push(Piece::Box { b, width, min_width, margins });
                    after_space = false;
                    at_word_start = true;
                }
                Item::Text { text, style, link, background } => {
                    let font = self.font(style);
                    let size = style.font_size;
                    // CSS Writing Modes 3 §9.1: `text-combine-upright: all` in a
                    // vertical typographic mode lays out the text as a single
                    // horizontal atomic inline composition of advance 1em.
                    if style.text_combine_upright && is_vertical_typographic(style.writing_mode) {
                        let transformed = transform(text, style.text_transform, style.text_transform_flags, style.lang_case, &mut at_word_start);
                        let mut combined = String::new();
                        let mut prev_ws = false;
                        for c in transformed.chars() {
                            if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c') {
                                if !combined.is_empty() && !prev_ws {
                                    combined.push(' ');
                                    prev_ws = true;
                                }
                            } else {
                                combined.push(c);
                                prev_ws = false;
                            }
                        }
                        if combined.ends_with(' ') {
                            combined.pop();
                        }
                        if !combined.is_empty() {
                            out.push(Piece::Word {
                                text: Cow::Owned(combined),
                                style: style.clone(),
                                font,
                                width: size,
                                link: *link,
                                background: *background,
                            });
                            after_space = false;
                        }
                        continue;
                    }
                    if is_fast_ascii_pieces(text, style) {
                        update_word_start(text, &mut at_word_start);
                        let ws = style.white_space;
                        let spacing = effective_letter_spacing(style);
                        let word_spacing = effective_word_spacing(style);
                        let space_width = self.advance(font, ' ', size) + word_spacing;
                        let plain_style = self.text.is_plain_style(self.fonts, font, style);
                        let wraps = ws.wraps();
                        let bytes = text.as_bytes();
                        let len = bytes.len();
                        let mut i = 0;
                        if ws.collapses_spaces() {
                            while i < len {
                                let b = bytes[i];
                                if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                                    if !after_space {
                                        out.push(Piece::Space { style: style.clone(), width: space_width, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: true });
                                        after_space = true;
                                    }
                                    i += 1;
                                    while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                                        i += 1;
                                    }
                                } else {
                                    let start = i;
                                    let mut hyphen_break = false;
                                    i += 1;
                                    while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                                        if wraps && is_dash_break_at(text, bytes, i, style) {
                                            hyphen_break = true;
                                            break;
                                        }
                                        i += 1;
                                    }
                                    let word = &text[start..i];
                                    let ls = if spacing != 0.0 {
                                        let n = if word.is_ascii() { word.len() } else { word.chars().count() };
                                        if n > 1 { spacing * (n - 1) as f32 } else { 0.0 }
                                    } else {
                                        0.0
                                    };
                                    let width = if plain_style { self.measure(font, word, size) } else { self.measure_styled(font, word, style) } + ls;
                                    out.push(Piece::Word { text: Cow::Borrowed(word), style: style.clone(), font, width, link: *link, background: *background });
                                    if hyphen_break {
                                        out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                                    }
                                    after_space = false;
                                }
                            }
                        } else {
                            while i < len {
                                let b = bytes[i];
                                if b == b'\n' {
                                    out.push(Piece::Break(slop_style::Clear::None));
                                    after_space = true;
                                    i += 1;
                                } else if b == b' ' {
                                    out.push(Piece::Space { style: style.clone(), width: space_width, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: true });
                                    i += 1;
                                } else {
                                    let start = i;
                                    let mut hyphen_break = false;
                                    i += 1;
                                    while i < len && bytes[i] != b' ' && bytes[i] != b'\n' {
                                        if wraps && is_dash_break_at(text, bytes, i, style) {
                                            hyphen_break = true;
                                            break;
                                        }
                                        i += 1;
                                    }
                                    let word = &text[start..i];
                                    let ls = if spacing != 0.0 {
                                        let n = if word.is_ascii() { word.len() } else { word.chars().count() };
                                        if n > 1 { spacing * (n - 1) as f32 } else { 0.0 }
                                    } else {
                                        0.0
                                    };
                                    let width = if plain_style { self.measure(font, word, size) } else { self.measure_styled(font, word, style) } + ls;
                                    out.push(Piece::Word { text: Cow::Borrowed(word), style: style.clone(), font, width, link: *link, background: *background });
                                    if hyphen_break {
                                        out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                                    }
                                    after_space = false;
                                }
                            }
                        }
                        continue;
                    }
                    let ws = style.white_space;
                    let full_width = style.text_transform_flags & 1 != 0;
                    let text = transform(text, style.text_transform, style.text_transform_flags, style.lang_case, &mut at_word_start);
                    // Control characters show, as a replacement glyph (CSS
                    // Text 3 §4.1.1), rather than vanish.
                    let control = |c: char| matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}');
                    let text = if text.chars().any(control) { Cow::Owned(text.chars().map(|c| if control(c) { '\u{fffd}' } else { c }).collect()) } else { text };
                    let spacing = effective_letter_spacing(style);
                    let space_advance = self.advance(font, ' ', size);
                    let word_spacing = effective_word_spacing(style);
                    let space_width = space_advance + word_spacing;
                    // The current word: a byte range of `text`, and whether
                    // characters inside it were dropped (so it is not a slice).
                    let mut word = Word::default();
                    let flush = |word: &mut Word, out: &mut Vec<Piece<'b>>, me: &mut Self| {
                        if let Some(w) = word.take(&text) {
                            let width = me.measure_word(font, &w, style);
                            out.push(Piece::Word { text: w, style: style.clone(), font, width, link: *link, background: *background });
                        }
                    };
                    // Breaks inside runs without spaces (CJK, `word-break`).
                    let mode = if style.line_break_anywhere {
                        crate::linebreak::Mode::Anywhere
                    } else {
                        match style.word_break {
                            1 => crate::linebreak::Mode::BreakAll,
                            2 => crate::linebreak::Mode::KeepAll,
                            _ => crate::linebreak::Mode::Normal,
                        }
                    };
                    let strictness = match (style.line_break_strictness, style.cjk_lang) {
                        (1, true) => crate::linebreak::Strictness::CjkLoose,
                        (1, false) => crate::linebreak::Strictness::Loose,
                        (2, true) => crate::linebreak::Strictness::CjkStrict,
                        (2, false) => crate::linebreak::Strictness::Strict,
                        (_, true) => crate::linebreak::Strictness::CjkNormal,
                        (_, false) => crate::linebreak::Strictness::Normal,
                    };
                    let mut prev: Option<char> = None;
                    let mut skip_until = 0;
                    let mut last: Option<char> = None;
                    for (at, c) in text.char_indices() {
                        if at < skip_until {
                            continue;
                        }
                        let before = last;
                        if !matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C') {
                            last = Some(c);
                        }
                        // Segment break transformation (CSS Text 3 §4.1.3): a
                        // collapsible run of white space with a newline between
                        // two East Asian wide characters (not Hangul) goes.
                        if ws.collapses_spaces() && !ws.preserves_newlines() && matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C') {
                            let rest = &text[at..];
                            let len = rest.find(|ch: char| !matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C')).unwrap_or(rest.len());
                            let after = rest[len..].chars().next();
                            let wide = before.is_some_and(crate::linebreak::is_east_asian_wide) && after.is_some_and(crate::linebreak::is_east_asian_wide);
                            // Next to a zero-width space it goes too.
                            let zwsp = before == Some('\u{200b}') || after == Some('\u{200b}');
                            if rest[..len].contains('\n') && (wide || zwsp) {
                                // The word ends here: its text is a slice.
                                flush(&mut word, &mut out, self);
                                skip_until = at + len;
                                continue;
                            }
                        }
                        let spacing_char = matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0C' | '\u{200b}' | '\u{ad}');
                        if let Some(p) = prev.filter(|_| ws.wraps() && !spacing_char) {
                            // break-spaces: a line may break after any
                            // preserved space separator, U+3000 and the like too.
                            if crate::linebreak::may_break_in(p, c, mode, strictness) || ws.break_spaces() && crate::linebreak::is_space_separator(p) {
                                flush(&mut word, &mut out, self);
                                out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                            }
                        }
                        prev = (!spacing_char).then_some(c);
                        match c {
                            '\n' if ws.preserves_newlines() => {
                                flush(&mut word, &mut out, self);
                                // Collapsible spaces before a preserved
                                // newline go (CSS Text 3 §4.1.2), not
                                // preserved ones of another element.
                                if ws.collapses_spaces() {
                                    pop_collapsible_space(&mut out);
                                }
                                out.push(Piece::Break(slop_style::Clear::None));
                                after_space = true;
                            }
                            ' ' if text[at + 1..].chars().next().is_some_and(is_combining_mark) => {
                                // A space with an attached combining mark is one
                                // typographic character unit (CSS Text 3 §8.1):
                                // keep it in the word so word-spacing widens its
                                // advance without displacing the mark.
                                word.push(at, c);
                                after_space = false;
                            }
                            ' ' | '\t' | '\n' | '\r' | '\x0C' => {
                                flush(&mut word, &mut out, self);
                                if ws.collapses_spaces() {
                                    if !after_space {
                                        if full_width {
                                            let fw_w = self.measure(font, "\u{3000}", size);
                                            out.push(Piece::Word { text: Cow::Borrowed("\u{3000}"), style: style.clone(), font, width: fw_w, link: *link, background: *background });
                                            if ws.wraps() {
                                                out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                                            }
                                        } else {
                                            out.push(Piece::Space { style: style.clone(), width: space_width, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: true });
                                        }
                                        after_space = true;
                                    }
                                } else if c == '\t' && ws.preserves_newlines() || c == '\t' && ws.collapse == slop_style::WsCollapse::PreserveSpaces {
                                    // A preserved tab goes to the next tab stop,
                                    // `tab-size` spaces apart (CSS Text 3 §4.2).
                                    let (n, length) = style.tab_size;
                                    let interval = if length { n } else { n * (space_width + spacing) };
                                    let min = self.advance(font, '0', size) / 2.0;
                                    out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (interval, min), char_space: false });
                                } else if c == ' ' && full_width {
                                    let fw_w = self.measure(font, "\u{3000}", size);
                                    out.push(Piece::Word { text: Cow::Borrowed("\u{3000}"), style: style.clone(), font, width: fw_w, link: *link, background: *background });
                                    if ws.wraps() {
                                        out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                                    }
                                } else {
                                    out.push(Piece::Space { style: style.clone(), width: space_width, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: true });
                                }
                            }
                            // Zero-width space and soft hyphen: places a line may break.
                            '\u{200b}' if ws.wraps() => {
                                flush(&mut word, &mut out, self);
                                out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: false, tab: (0.0, 0.0), char_space: false });
                            }
                            '\u{ad}' if ws.wraps() && style.hyphens != Hyphens::None => {
                                flush(&mut word, &mut out, self);
                                out.push(Piece::Space { style: style.clone(), width: 0.0, link: *link, background: *background, hyphen: true, tab: (0.0, 0.0), char_space: false });
                            }
                            '\u{200b}' | '\u{ad}' => word.dropped = true,
                            c => {
                                word.push(at, c);
                                // Bidi formatting characters do not keep the
                                // spaces on both sides apart (CSS Text 3 §4.1.1).
                                if !(ws.collapses_spaces() && matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{61c}')) {
                                    after_space = false;
                                }
                            }
                        }
                    }
                    flush(&mut word, &mut out, self);
                }
            }
        }
        out
    }

    /// Measure a word's glyph advance width with full CSS Fonts 3/4 features &
    /// variations, skipping default-ignorable zero-width format characters (`Cf`).
    fn measure_word_text_styled(&mut self, font: FontKey, text: &str, style: &ComputedStyle) -> f32 {
        if text.bytes().all(|b| b < 0x80) {
            self.measure_styled(font, text, style)
        } else if text.chars().any(is_zero_width_format) {
            let filtered: String = text.chars().filter(|&c| !is_zero_width_format(c)).collect();
            if filtered.is_empty() { 0.0 } else { self.measure_styled(font, &filtered, style) }
        } else {
            self.measure_styled(font, text, style)
        }
    }

    /// Measure a word's internal width: glyph advances plus *internal*
    /// `letter-spacing` between typographic character units (`(units - 1) * ls`,
    /// never trailing after the last character) plus `word-spacing` on any
    /// space / NBSP inside the word.
    fn measure_word(&mut self, font: FontKey, text: &str, style: &ComputedStyle) -> f32 {
        let size = style.font_size;
        if style.text_combine_upright && is_vertical_typographic(style.writing_mode) {
            return size;
        }
        let spacing = effective_letter_spacing(style);
        let word_spacing = effective_word_spacing(style);
        let ls = if spacing != 0.0 {
            let units = count_grapheme_units(text);
            if units > 1 { spacing * (units - 1) as f32 } else { 0.0 }
        } else {
            0.0
        };
        let ws_count = if word_spacing != 0.0 {
            text.chars().filter(|&c| c == ' ' || c == '\u{a0}').count() as f32
        } else {
            0.0
        };
        if is_vertical_typographic(style.writing_mode)
            && style.text_orientation != slop_style::TextOrientation::Sideways
            && (style.text_orientation == slop_style::TextOrientation::Upright || text.chars().any(is_utr50_upright))
        {
            let mut total = 0.0f32;
            let mut sideways_run = String::new();
            for c in text.chars() {
                if is_zero_width_format(c) {
                    continue;
                }
                if is_combining_mark(c) {
                    if !sideways_run.is_empty() {
                        sideways_run.push(c);
                    }
                    continue;
                }
                if is_vertical_upright(c, style.text_orientation) {
                    if !sideways_run.is_empty() {
                        total += self.measure(font, &sideways_run, size);
                        sideways_run.clear();
                    }
                    total += size;
                } else {
                    sideways_run.push(c);
                }
            }
            if !sideways_run.is_empty() {
                total += self.measure(font, &sideways_run, size);
            }
            return total + ls + ws_count * word_spacing;
        }
        self.measure_word_text_styled(font, text, style) + ls + ws_count * word_spacing
    }

    fn metrics(&mut self, style: &ComputedStyle, font: FontKey) -> (f32, f32) {
        let m = self.v_metrics_styled(font, style);
        let lh = style.line_height_px();
        let half = (lh - (m.ascent + m.descent)) / 2.0;
        (m.ascent + half, m.descent + half)
    }

    /// CSS Inline 3 `text-box-edge` distances `(over, under)` from the alphabetic baseline.
    fn text_box_edges(&mut self, style: &ComputedStyle, font: FontKey) -> (f32, f32) {
        let tm = self.text_box_metrics_styled(font, style);
        let over = match style.text_box_edge.over() {
            slop_style::TextBoxOver::Text => tm.ascent,
            slop_style::TextBoxOver::Cap => tm.cap,
            slop_style::TextBoxOver::Ex => tm.x_height,
            slop_style::TextBoxOver::Ideographic => tm.ideo_over,
            slop_style::TextBoxOver::IdeographicInk => tm.ideo_ink_over,
        };
        let under = match style.text_box_edge.under() {
            slop_style::TextBoxUnder::Text => tm.descent,
            slop_style::TextBoxUnder::Alphabetic => 0.0,
            slop_style::TextBoxUnder::Ideographic => tm.ideo_under,
            slop_style::TextBoxUnder::IdeographicInk => tm.ideo_ink_under,
        };
        (over, under)
    }

    /// Break inline content into lines and emit it. Returns (height, first baseline, last baseline).
    pub(crate) fn layout_inline(&mut self, items: &'b [Item], block: &ComputedStyle, cx: f32, cy: f32, cw: f32) -> (f32, Option<f32>, Option<f32>) {
        // Fast path: single plain-ASCII normal-whitespace text item (single-line
        // or multi-line) with no floats, clamp, bidi, indent, justify, or
        // relative shift — breaks lines directly on `&str` slices without
        // allocating `Vec<Piece>`, cloning `Rc<ComputedStyle>`, or running bidi.
        if items.len() == 1
            && self.clamp.is_none()
            && self.floats.last().is_none_or(Vec::is_empty)
            && !block.direction.is_rtl()
            && block.text_indent.resolve(cw) == 0.0
            && block.hanging_punctuation == 0
            && !matches!(block.text_align, TextAlign::Justify)
            && block.text_align_last == TextAlignLast::Auto
            && effective_letter_spacing(block) == 0.0
        {
            if let Item::Text { text, style, link, background } = &items[0] {
                if !text.is_empty()
                    && style.hanging_punctuation == 0
                    && effective_letter_spacing(style) == 0.0
                    && effective_word_spacing(style) == 0.0
                    && (style.display != slop_style::Display::Inline || !matches!(style.position, slop_style::Position::Relative | slop_style::Position::Sticky))
                    && is_simple_ascii_text_with_hyphens(text, style)
                {
                    let text: &str = if style.white_space.collapses_spaces() {
                        text.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
                    } else {
                        text.as_str()
                    };
                    let bytes = text.as_bytes();
                    let len = bytes.len();
                    if len > 0 && bytes[0] > b' ' && bytes[len - 1] > b' ' {
                        let font = self.font(style);
                        if self.text.is_plain_style(self.fonts, font, style) {
                            let size = style.font_size;
                            let space_w = self.advance(font, ' ', size);
                            let wraps = style.white_space != slop_style::WhiteSpace::Nowrap;
                            let ellipsis_active = block.ellipsis && block.overflow_hidden;
                            let mut stack_lines = [(0usize, 0usize, 0.0f32); 8];
                            let mut n_stack = 0usize;
                            let mut heap_lines: Vec<(usize, usize, f32)> = Vec::new();
                            let mut line_start = 0usize;
                            let mut line_end = 0usize;
                            let mut line_w = 0.0f32;
                            let mut gap_w = 0.0f32;
                            let mut ok = true;
                            let mut i = 0usize;
                            while i < len {
                                let start = i;
                                let mut hyphen_break = false;
                                i += 1;
                                while i < len && bytes[i] > b' ' {
                                    if wraps && is_dash_break_at(text, bytes, i, style) {
                                        hyphen_break = true;
                                        break;
                                    }
                                    i += 1;
                                }
                                let w = self.measure(font, &text[start..i], size);
                                if wraps && w > cw + 0.01 && (style.overflow_wrap > 0 || style.word_break == 3) {
                                    ok = false;
                                    break;
                                }
                                if wraps && line_end > line_start && line_w + gap_w + w > cw + 0.01 {
                                    if ellipsis_active && line_w > cw + 0.5 {
                                        ok = false;
                                        break;
                                    }
                                    if heap_lines.is_empty() && n_stack < stack_lines.len() {
                                        stack_lines[n_stack] = (line_start, line_end, line_w);
                                        n_stack += 1;
                                    } else {
                                        if heap_lines.is_empty() {
                                            heap_lines.extend_from_slice(&stack_lines[..n_stack]);
                                        }
                                        heap_lines.push((line_start, line_end, line_w));
                                    }
                                    line_start = start;
                                    line_end = i;
                                    line_w = w;
                                } else {
                                    if line_end == line_start {
                                        line_start = start;
                                        line_w = w;
                                    } else {
                                        line_w += gap_w + w;
                                    }
                                    line_end = i;
                                }
                                if hyphen_break {
                                    gap_w = 0.0;
                                } else if i < len {
                                    if bytes[i] != b' ' || (i + 1 < len && bytes[i + 1] <= b' ') {
                                        ok = false;
                                        break;
                                    }
                                    gap_w = space_w;
                                    i += 1;
                                }
                            }
                            if ok && ellipsis_active && line_w > cw + 0.5 {
                                ok = false;
                            }
                            if ok && line_end > line_start {
                                if heap_lines.is_empty() && n_stack < stack_lines.len() {
                                    stack_lines[n_stack] = (line_start, line_end, line_w);
                                    n_stack += 1;
                                } else {
                                    if heap_lines.is_empty() {
                                        heap_lines.extend_from_slice(&stack_lines[..n_stack]);
                                    }
                                    heap_lines.push((line_start, line_end, line_w));
                                }
                                let lines: &[(usize, usize, f32)] = if heap_lines.is_empty() { &stack_lines[..n_stack] } else { &heap_lines };
                                let multi_ok = lines.len() == 1 || (!self.trim_start && !self.trim_end);
                                if multi_ok {
                                    let block_font = self.font(block);
                                    let strut = self.metrics(block, block_font);
                                    let (a, d) = if font == block_font && style.font_size == block.font_size && style.line_height == block.line_height {
                                        strut
                                    } else {
                                        self.metrics(style, font)
                                    };
                                    let mut ascent = strut.0.max(a + style.baseline_raise);
                                    let mut descent = strut.1.max(d - style.baseline_raise);
                                    if self.trim_start || self.trim_end {
                                        let (over, under) = self.text_box_edges(block, block_font);
                                        if self.trim_start {
                                            ascent = over;
                                        }
                                        if self.trim_end {
                                            descent = under;
                                        }
                                    }
                                    if block.line_height_step > 0.0 {
                                        let cur = (ascent + descent).max(0.0);
                                        if cur > 0.0 {
                                            let step = block.line_height_step;
                                            let snapped = ((cur - 1e-4) / step).ceil().max(1.0) * step;
                                            let extra = (snapped - cur).max(0.0);
                                            ascent += extra * 0.5;
                                            descent += extra * 0.5;
                                        }
                                    }
                                    let line_h = (ascent + descent).max(0.0);
                                    let align = block.text_align.physical(block.direction);
                                    let vert_central = matches!(block.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
                                        && block.text_orientation != slop_style::TextOrientation::Sideways;
                                    self.central = (strut.0 - strut.1) / 2.0;
                                    let mut y = cy;
                                    let mut first_exported = None;
                                    let mut last_exported = None;
                                    let collect_mc = self.multicol_collecting && self.measuring == 0 && line_h > 0.0;
                                    let mut mc_lines = if collect_mc { Vec::with_capacity(lines.len()) } else { Vec::new() };
                                    for &(s, e, lw) in lines {
                                        let baseline = y + ascent;
                                        let offset = match align {
                                            TextAlign::Right => (cw - lw).max(0.0),
                                            TextAlign::Center | TextAlign::WebkitCenter => ((cw - lw) / 2.0).max(0.0),
                                            _ => 0.0,
                                        };
                                        let exported = if vert_central { y + line_h / 2.0 } else { baseline };
                                        if first_exported.is_none() {
                                            first_exported = Some(exported);
                                        }
                                        last_exported = Some(exported);
                                        self.emit_text(Cow::Borrowed(&text[s..e]), style, font, *link, *background, cx + offset, lw, y, baseline, line_h, false);
                                        if collect_mc {
                                            mc_lines.push((y, y + line_h));
                                        }
                                        y += line_h;
                                    }
                                    if !mc_lines.is_empty() {
                                        self.multicol_lines.push(crate::FragLineGroup {
                                            lines: mc_lines,
                                            orphans: block.orphans,
                                            widows: block.widows,
                                        });
                                    }
                                    return (y - cy, first_exported, last_exported);
                                }
                            }
                        }
                    }
                }
            }
        }
        let first_line = match items.first() {
            Some(Item::FirstLine(style)) => Some(style.clone()),
            _ => None,
        };
        let pieces = self.pieces(items, Some(cw));
        let (pieces, levels) = self.bidi_levels(pieces, block);
        let block_font = self.font(block);
        let parent_vm_raw = self.v_metrics_styled(block_font, block);
        let strut = self.metrics(block, block_font);
        let strut_h = strut.0 + strut.1;
        let indent_px = block.text_indent.resolve(cw);
        let mut st = Lines {
            y: cy,
            line: Vec::with_capacity(pieces.len().min(64)),
            x: if block.text_indent_hanging { 0.0 } else { indent_px },
            pending: None,
            band: self.band(cy, strut_h, cx, cw),
            after_atomic: false,
            after_space: false,
            space_wraps: None,
            first_baseline: None,
            last_baseline: None,
            first_line,
            wrapped: false,
            floats: Vec::new(),
            blocks_after: Vec::new(),
            open: Vec::new(),
            is_last_line: false,
            pending_end_trim: None,
            min_y: cy,
            has_prev_char: false,
            ls_min_depth: 0,
            ls_insert_pos: 0,
            pending_ls: 0.0,
            frag_lines: Vec::new(),
            parent_vm: (parent_vm_raw.ascent, parent_vm_raw.descent),
        };

        // Precompute inter-piece `letter-spacing` at closest common ancestor
        // (CSS Text 3 §8.2) for every character-bearing piece.
        let n_pieces = pieces.len();
        let block_ls = effective_letter_spacing(block);
        let mut ls_before_stack = [0.0f32; 16];
        let mut ls_before_heap: Vec<f32> = Vec::new();
        let ls_before: &mut [f32] = if n_pieces <= 16 {
            &mut ls_before_stack[..n_pieces]
        } else {
            ls_before_heap.resize(n_pieces, 0.0);
            &mut ls_before_heap
        };
        let has_any_ls = block_ls != 0.0
            || pieces.iter().any(|p| matches!(p, Piece::Open(_, style, _) if effective_letter_spacing(style) != 0.0));
        if has_any_ls {
            let mut stack: Vec<(u32, f32)> = Vec::new();
            let mut has_prev = false;
            let mut min_depth = 0usize;
            for (i, p) in pieces.iter().enumerate() {
                match p {
                    Piece::Open(id, style, _) => {
                        stack.push((id & !crate::boxes::CONTINUED, effective_letter_spacing(style)));
                    }
                    Piece::Close(id) => {
                        let base = id & !crate::boxes::CONTINUED;
                        if let Some(pos) = stack.iter().rposition(|&(s, _)| s == base) {
                            stack.truncate(pos);
                        }
                        min_depth = min_depth.min(stack.len());
                    }
                    Piece::Break(_) => {
                        has_prev = false;
                        min_depth = stack.len();
                    }
                    _ if piece_has_chars(p) => {
                        if has_prev {
                            ls_before[i] = if min_depth > 0 { stack[min_depth - 1].1 } else { block_ls };
                        }
                        has_prev = true;
                        min_depth = stack.len();
                    }
                    _ => {}
                }
            }
        }

        // Last character-bearing piece eligible for `hanging-punctuation: last`.
        let last_hang_idx: Option<(usize, f32)> = pieces
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| match p {
                Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) => false,
                Piece::Space { style, .. } if style.white_space.collapses_spaces() => false,
                _ => true,
            })
            .and_then(|(i, p)| match p {
                Piece::Word { text, style, font, .. } if style.hanging_punctuation & 2 != 0 => {
                    let last_c = text.chars().last().filter(|&c| is_hanging_last(c))?;
                    Some((i, self.advance(*font, last_c, style.font_size)))
                }
                _ => None,
            });

        // The width of the unbreakable run each word starts: words of
        // different elements with no space between them (`USD<sup>[10]</sup>`,
        // or glued by a no-break space) stay together, so a line must break
        // before the run when the whole of it does not fit, not just its
        // first word.
        let mut glued_stack = [0.0f32; 16];
        let mut glued_heap: Vec<f32> = Vec::new();
        let glued: &mut [f32] = if n_pieces <= 16 {
            &mut glued_stack[..n_pieces]
        } else {
            glued_heap.resize(n_pieces, 0.0);
            &mut glued_heap
        };
        let mut glued_hang_stack = [0.0f32; 16];
        let mut glued_hang_heap: Vec<f32> = Vec::new();
        let glued_end_hang: &mut [f32] = if n_pieces <= 16 {
            &mut glued_hang_stack[..n_pieces]
        } else {
            glued_hang_heap.resize(n_pieces, 0.0);
            &mut glued_hang_heap
        };
        let has_shy = pieces.iter().any(|p| matches!(p, Piece::Space { hyphen: true, .. }));
        let mut shy_after: Vec<(f32, f32)> = if has_shy { vec![(0.0, 0.0); n_pieces] } else { Vec::new() };
        let mut run = 0.0f32;
        let mut next_char_ls = 0.0f32;
        let mut end_hang = 0.0f32;
        let mut run_empty = true;
        let mut next_shy: (f32, f32) = (0.0, 0.0);
        for (i, p) in pieces.iter().enumerate().rev() {
            match p {
                Piece::Word { text, style, font, width, .. } => {
                    if run_empty {
                        end_hang = if let Some((_, hw)) = last_hang_idx.filter(|&(li, _)| li == i) {
                            hw
                        } else if style.hanging_punctuation & (4 | 8) != 0 {
                            text.chars()
                                .last()
                                .filter(|&c| is_hanging_stop_or_comma(c))
                                .map_or(0.0, |c| self.advance(*font, c, style.font_size))
                        } else {
                            0.0
                        };
                    }
                    if piece_has_chars(p) {
                        run += width + next_char_ls;
                        next_char_ls = ls_before[i];
                    } else {
                        run += width;
                    }
                    run_empty = false;
                }
                Piece::Gap(width) => {
                    run += width;
                    if run_empty {
                        end_hang = 0.0;
                    }
                    run_empty = false;
                }
                Piece::Space { width, style, char_space, .. } if !style.white_space.wraps() => {
                    run += width + if *char_space { next_char_ls } else { 0.0 };
                    if *char_space {
                        next_char_ls = ls_before[i];
                    }
                    if run_empty {
                        end_hang = 0.0;
                    }
                    run_empty = false;
                }
                // break-spaces: a space stays with what precedes it, and a
                // line may break after it (unless `line-break: anywhere`, which
                // also allows breaking before the space).
                Piece::Space { width, style, char_space, .. } if style.white_space.break_spaces() => {
                    if style.line_break_anywhere {
                        run = 0.0;
                        next_char_ls = 0.0;
                        end_hang = 0.0;
                        run_empty = true;
                    } else {
                        run = *width;
                        next_char_ls = if *char_space { ls_before[i] } else { 0.0 };
                        end_hang = 0.0;
                        run_empty = false;
                    }
                    next_shy = (0.0, 0.0);
                }
                Piece::Space { hyphen: true, style, .. } => {
                    let h_str = hyphenate_str(style);
                    let hw = if h_str.is_empty() {
                        0.0
                    } else {
                        let hf = self.font(style);
                        self.measure(hf, h_str, style.font_size)
                    };
                    next_shy = (hw, run);
                    run = 0.0;
                    next_char_ls = 0.0;
                    end_hang = 0.0;
                    run_empty = true;
                }
                Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) => {}
                _ => {
                    run = 0.0;
                    next_char_ls = 0.0;
                    end_hang = 0.0;
                    run_empty = true;
                    next_shy = (0.0, 0.0);
                }
            }
            glued[i] = run;
            glued_end_hang[i] = end_hang;
            if has_shy {
                shy_after[i] = next_shy;
            }
        }

        let insert_ls = |st: &mut Lines<'b>, gap: f32, level: u8| {
            if gap != 0.0 {
                let pos = st.ls_insert_pos.min(st.line.len());
                let gx = st.line.get(pos).map_or(st.x, |f| f.x);
                st.line.insert(pos, Fragment { x: gx, piece: Piece::LetterSpace(gap), laid: None, level });
                for f in &mut st.line[pos + 1..] {
                    f.x += gap;
                }
                st.x += gap;
            }
        };

        // Positioned inline elements open here: the containing blocks of
        // the absolutely positioned boxes inside them (CSS Position 3 §2.1).
        let mut positioned: Vec<u32> = Vec::new();
        let mut ls_stack: Vec<(u32, f32)> = Vec::new();
        let inline_pending_from = self.inline_pending.len();
        for (idx, piece) in pieces.into_iter().enumerate() {
            let level = levels.as_ref().map_or(0, |l| l[idx]);
            let glued = glued[idx];
            let end_hang = glued_end_hang[idx];
            // `overflow-wrap: break-word | anywhere`: a word too wide for a
            // line of its own is broken where it must be, a line at a time.
            let (piece, glued) = match piece {
                Piece::Word { text, style, font, width, link, background }
                    if style.white_space.wraps()
                        && (style.overflow_wrap > 0 || style.word_break == 3)
                        && (width > st.band.1 + 0.01
                            || (st.pending.is_none()
                                && !st.after_space
                                && !st.after_atomic
                                && st.x + width > st.band.1 + 0.01)) =>
                {
                    // CSS Text 3 §5.5: only break inside a word if there are no
                    // earlier acceptable wrap opportunities on the current line.
                    if line_has_content(&st.line) && (st.pending.is_some() || st.after_space || st.after_atomic) {
                        if let Some((Piece::Space { hyphen: true, style: hstyle, link: hlink, background: hbg, .. }, hyphen_level)) = st.pending.take() {
                            let h_str = hyphenate_str(&hstyle);
                            if !h_str.is_empty() {
                                if st.has_prev_char {
                                    let h_ls = if st.ls_min_depth > 0 { ls_stack[st.ls_min_depth - 1].1 } else { block_ls };
                                    insert_ls(&mut st, h_ls, hyphen_level);
                                }
                                let hfont = self.font(&hstyle);
                                let hwidth = self.measure(hfont, h_str, hstyle.font_size);
                                st.line.push(Fragment { x: st.x, piece: Piece::Word { text: h_str.to_string().into(), style: hstyle, font: hfont, width: hwidth, link: hlink, background: hbg }, laid: None, level: hyphen_level });
                                st.x += hwidth;
                            }
                        }
                        st.wrapped = true;
                        self.finish_line(&mut st, block, strut, cx, cw);
                    }
                    let spacing = effective_letter_spacing(&style);
                    let word_spacing = effective_word_spacing(&style);
                    let fast_ascii_rest = !is_vertical_typographic(style.writing_mode) && word_spacing == 0.0;
                    let size = style.font_size;
                    let text_owned: String = text.into_owned();
                    let mut rest: &str = &text_owned;
                    let mut rest_w = width;
                    while st.x + rest_w > st.band.1 + 0.01 && (rest.chars().nth(1).is_some() || line_has_content(&st.line)) {
                        let room = (st.band.1 - st.x).max(0.0);
                        // The longest start of the word that fits (one character at least).
                        // Uses O(1) cached per-character advances instead of full string shaping.
                        let mut cut = 0;
                        let mut cut_w = 0.0;
                        let mut units = 0usize;
                        for (i, c) in rest.char_indices() {
                            let is_unit = !is_combining_mark(c) && !is_zero_width_format(c);
                            let char_w = if is_zero_width_format(c) { 0.0 } else { self.advance(font, c, size) };
                            let add_ls = if is_unit && units > 0 { spacing } else { 0.0 };
                            let w = cut_w + char_w + add_ls;
                            if i > 0 && is_unit && w > room + 0.01 {
                                break;
                            }
                            if is_unit {
                                units += 1;
                            }
                            (cut, cut_w) = (i + c.len_utf8(), w);
                        }
                        if cut_w > room + 0.01 && line_has_content(&st.line) {
                            st.wrapped = true;
                            self.finish_line(&mut st, block, strut, cx, cw);
                            continue;
                        }
                        if cut >= rest.len() {
                            break;
                        }
                        let head: String = rest[..cut].to_string();
                        rest = &rest[cut..];
                        st.line.push(Fragment { x: st.x, piece: Piece::Word { text: Cow::Owned(head), style: style.clone(), font, width: cut_w, link, background }, laid: None, level });
                        st.x += cut_w;
                        st.wrapped = true;
                        self.finish_line(&mut st, block, strut, cx, cw);
                        if fast_ascii_rest && rest.is_ascii() {
                            rest_w = (rest_w - cut_w - spacing).max(0.0);
                        } else {
                            rest_w = self.measure_word(font, rest, &style);
                        }
                    }
                    (Piece::Word { text: Cow::Owned(rest.to_string()), style, font, width: rest_w, link, background }, rest_w)
                }
                piece => (piece, glued),
            };
            match &piece {
                Piece::Open(id, style, _) if (style.is_positioned() || style.will_change_abspos_cb) && *id != u32::MAX - 1 => {
                    // Forget fragments from an earlier layout of the element.
                    if id & crate::boxes::CONTINUED == 0 {
                        self.inline_rects.remove(id);
                    }
                    positioned.push(id & !crate::boxes::CONTINUED);
                }
                Piece::Close(id) if positioned.last() == Some(&(id & !crate::boxes::CONTINUED)) => {
                    positioned.pop();
                }
                _ => {}
            }
            match piece {
                Piece::Break(clear) => {
                    self.finish_line(&mut st, block, strut, cx, cw);
                    if clear != slop_style::Clear::None {
                        let cy_clear = self.clear_y(clear.physical(block.direction));
                        st.min_y = st.min_y.max(cy_clear);
                        if cy_clear > st.y {
                            st.y = cy_clear;
                            st.pending_end_trim = None;
                            st.band = self.band(st.y, strut.0 + strut.1, cx, cw);
                        }
                    }
                }
                Piece::Float(b) => {
                    // A float goes beside the current line if there is still room for it.
                    let fits = !line_has_content(&st.line) || {
                        let outer = self.fit_width(b, cw) + margin(&b.style.margin[1], cw) + margin(&b.style.margin[3], cw);
                        st.x + outer <= st.band.1 + 0.01
                    };
                    if fits {
                        self.place_float(b, cx, cw, st.y, None, block.direction);
                        st.band = self.band(st.y, strut_h, cx, cw);
                    } else {
                        st.floats.push(b);
                    }
                }
                Piece::Abs(b) => {
                    let inline_cb = positioned.last().copied();
                    if b.style.inline_static {
                        if st.pending.as_ref().is_some_and(|p| p.0.advance() > 0.0) {
                            let (space, space_level) = st.pending.take().unwrap();
                            let is_ch = piece_has_chars(&space);
                            if st.has_prev_char && is_ch {
                                let pls = st.pending_ls;
                                insert_ls(&mut st, pls, space_level);
                            }
                            let sw = space.advance();
                            if let Piece::Space { style, .. } = &space {
                                st.space_wraps = Some(style.white_space.wraps());
                            }
                            st.line.push(Fragment { x: st.x, piece: space, laid: None, level: space_level });
                            st.x += sw;
                            st.after_space = true;
                            if is_ch {
                                st.has_prev_char = true;
                                st.ls_min_depth = ls_stack.len();
                                st.ls_insert_pos = st.line.len();
                            }
                        }
                        st.line.push(Fragment { x: st.x, piece: Piece::AbsInline(b, inline_cb), laid: None, level });
                        continue;
                    }
                    // A box that was block-level starts where a block would:
                    // at the start of the line, not after its content.
                    let content = st.line.iter().any(|f| matches!(f.piece, Piece::Word { .. } | Piece::Replaced { .. } | Piece::Box { .. }));
                    if content {
                        st.blocks_after.push((b, inline_cb));
                        continue;
                    }
                    let rtl = block.direction.is_rtl();
                    let x = if rtl { st.band.0 + st.band.1 } else { st.band.0 };
                    self.defer_abs_with_cb(b, x, st.y, rtl, inline_cb);
                }
                Piece::AbsInline(..) => {}
                Piece::Open(..) | Piece::Bidi(_) => {
                    // A zero-width break opportunity (U+200B, a soft hyphen)
                    // stays pending: what comes after the element start
                    // decides whether the line breaks there.
                    if st.pending.as_ref().is_some_and(|p| p.0.advance() > 0.0) {
                        let (space, space_level) = st.pending.take().unwrap();
                        let is_ch = piece_has_chars(&space);
                        if st.has_prev_char && is_ch {
                            { let pls = st.pending_ls; insert_ls(&mut st, pls, space_level); }
                        }
                        let sw = space.advance();
                        if let Piece::Space { style, .. } = &space {
                            st.space_wraps = Some(style.white_space.wraps());
                        }
                        st.line.push(Fragment { x: st.x, piece: space, laid: None, level: space_level });
                        st.x += sw;
                        st.after_space = true;
                        if is_ch {
                            st.has_prev_char = true;
                            st.ls_min_depth = ls_stack.len();
                            st.ls_insert_pos = st.line.len();
                        }
                    }
                    if let Piece::Open(id, ref style, _) = piece {
                        ls_stack.push((id & !crate::boxes::CONTINUED, effective_letter_spacing(style)));
                    }
                    st.line.push(Fragment { x: st.x, piece, laid: None, level });
                }
                Piece::Close(id) => {
                    // Flush a pending collapsible space inside the inline box before
                    // closing it so the space is covered by the span's background/border;
                    // if the line ends right after, `finish_line` trims trailing spaces.
                    if st.pending.as_ref().is_some_and(|p| p.0.advance() > 0.0) {
                        let (space, space_level) = st.pending.take().unwrap();
                        let is_ch = piece_has_chars(&space);
                        if st.has_prev_char && is_ch {
                            { let pls = st.pending_ls; insert_ls(&mut st, pls, space_level); }
                        }
                        let sw = space.advance();
                        if let Piece::Space { style, .. } = &space {
                            st.space_wraps = Some(style.white_space.wraps());
                        }
                        st.line.push(Fragment { x: st.x, piece: space, laid: None, level: space_level });
                        st.x += sw;
                        st.after_space = true;
                        if is_ch {
                            st.has_prev_char = true;
                            st.ls_min_depth = ls_stack.len();
                            st.ls_insert_pos = st.line.len();
                        }
                    }
                    st.line.push(Fragment { x: st.x, piece: Piece::Close(id), laid: None, level });
                    let base = id & !crate::boxes::CONTINUED;
                    if let Some(pos) = ls_stack.iter().rposition(|&(s, _)| s == base) {
                        ls_stack.truncate(pos);
                    }
                    if ls_stack.len() < st.ls_min_depth {
                        st.ls_min_depth = ls_stack.len();
                        st.ls_insert_pos = st.line.len();
                    }
                }
                Piece::Gap(w) => {
                    if let Some((space, space_level)) = st.pending.take() {
                        let is_ch = piece_has_chars(&space);
                        if st.has_prev_char && is_ch {
                            { let pls = st.pending_ls; insert_ls(&mut st, pls, space_level); }
                        }
                        let sw = space.advance();
                        st.line.push(Fragment { x: st.x, piece: space, laid: None, level: space_level });
                        st.x += sw;
                        st.after_space = true;
                        if is_ch {
                            st.has_prev_char = true;
                            st.ls_min_depth = ls_stack.len();
                            st.ls_insert_pos = st.line.len();
                        }
                    }
                    st.line.push(Fragment { x: st.x, piece: Piece::Gap(w), laid: None, level });
                    st.x += w;
                }
                Piece::Space { ref style, width, tab, .. } => {
                    // Tab stops are measured from the block's start edge.
                    let start = if block.direction.is_rtl() { cx + cw - st.band.0 - st.band.1 } else { st.band.0 - cx };
                    let (mut piece, mut width) = if tab.0 > 0.0 { tab_stop(piece.clone(), st.x + start, tab) } else { (piece.clone(), width) };
                    if !style.white_space.collapses_spaces() {
                        let is_ch = piece_has_chars(&piece);
                        let space_ls = if st.has_prev_char && is_ch { ls_before[idx] } else { 0.0 };
                        // break-spaces: a space that does not fit starts the
                        // next line. Other preserved spaces hang at the end
                        // of the line instead (CSS Text 3 §4.1.3).
                        // Normally a line breaks before a space only after
                        // another one, or under `line-break: anywhere`, or
                        // under `overflow-wrap: break-word | anywhere` /
                        // `word-break: break-word` when no earlier wrap existed.
                        let can_break_before = st.after_space
                            || style.line_break_anywhere
                            || style.overflow_wrap > 0
                            || style.word_break == 3;
                        if style.white_space.break_spaces()
                            && style.white_space.wraps()
                            && can_break_before
                            && st.x + space_ls + width > st.band.1 + 0.01
                            && line_has_content(&st.line)
                        {
                            st.wrapped = true;
                            self.finish_line(&mut st, block, strut, cx, cw);
                            if tab.0 > 0.0 {
                                let start = if block.direction.is_rtl() { cx + cw - st.band.0 - st.band.1 } else { st.band.0 - cx };
                                (piece, width) = tab_stop(piece, st.x + start, tab);
                            }
                        }
                        if st.has_prev_char && is_ch {
                            insert_ls(&mut st, ls_before[idx], level);
                        }
                        st.line.push(Fragment { x: st.x, piece: piece.clone(), laid: None, level });
                        st.x += width;
                        if is_ch {
                            st.has_prev_char = true;
                            st.ls_min_depth = ls_stack.len();
                            st.ls_insert_pos = st.line.len();
                        }
                        // A line may break after preserved spaces that wrap.
                        if style.white_space.wraps() {
                            st.after_space = true;
                        }
                    } else if line_has_content(&st.line) {
                        st.pending = Some((piece, level));
                        st.pending_ls = ls_before[idx];
                    }
                }
                Piece::Word { .. } | Piece::Replaced { .. } | Piece::Box { .. } => {
                    let (w, wraps, atomic) = match &piece {
                        Piece::Word { width, style, .. } => (*width, style.white_space.wraps(), false),
                        Piece::Replaced { width, margins, r, .. } => (*width + margins[1] + margins[3], r.style.white_space.wraps(), true),
                        Piece::Box { width, margins, .. } => (*width + margins[1] + margins[3], block.white_space.wraps(), true),
                        _ => unreachable!(),
                    };
                    let space_w = st.pending.as_ref().map_or(0.0, |p| p.0.advance());
                    let pending_has_char = st.pending.as_ref().is_some_and(|(p, _)| piece_has_chars(p));
                    let piece_has_char = piece_has_chars(&piece);
                    let pending_ls = if st.has_prev_char && pending_has_char { st.pending_ls } else { 0.0 };
                    let piece_ls = if piece_has_char && (st.has_prev_char || pending_has_char) { ls_before[idx] } else { 0.0 };
                    // overflow-wrap: a word that may break anywhere may also
                    // start a line where it meets the word before it.
                    let wraps_anywhere = matches!(&piece, Piece::Word { style, .. } if style.overflow_wrap > 0 || style.word_break == 3);
                    // Beside an atomic inline a line may break, even after a
                    // no-break space, but not next to the other characters
                    // that glue (CSS Text 3 §5.1).
                    let glue_before = st.pending.is_none()
                        && !st.after_space
                        && st.line.iter().rev().find(|f| !matches!(f.piece, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::LetterSpace(_))).is_some_and(|f| match &f.piece {
                            Piece::Word { text, .. } => text.chars().last().is_some_and(crate::linebreak::glues_atomic),
                            _ => false,
                        });
                    let glue_after = matches!(&piece, Piece::Word { text, .. } if text.chars().next().is_some_and(crate::linebreak::glues_atomic));
                    let may_break = st.pending.is_some() || atomic && !glue_before || st.after_atomic && !glue_after || st.after_space || wraps_anywhere;
                    let run_w = if atomic { w } else { glued.max(w) };
                    let eff_run_w = run_w - if atomic { 0.0 } else { end_hang };
                    // A line may break at a space in wrapping text even when
                    // what follows is `white-space: nowrap`: the space decides.
                    let breaks = match &st.pending {
                        Some((Piece::Space { style, .. }, _)) => style.white_space.wraps(),
                        _ if st.after_space => st.space_wraps.unwrap_or(wraps),
                        _ => wraps,
                    };
                    let probe_h = match &piece {
                        Piece::Replaced { height, margins, .. } => (margins[0] + height + margins[2]).max(strut_h),
                        _ => strut_h,
                    };
                    if self.has_shaped_floats() && probe_h > strut_h {
                        let nb = self.band(st.y, probe_h, cx, cw);
                        let nl = st.band.0.max(nb.0);
                        let nr = (st.band.0 + st.band.1).min(nb.0 + nb.1);
                        st.band = (nl, (nr - nl).max(0.0));
                    }
                    let had_pending = st.pending.is_some();
                    let (next_shy_w, next_shy_run) = if has_shy { shy_after[idx] } else { (0.0, 0.0) };
                    let base_end = st.x + pending_ls + space_w + piece_ls + eff_run_w;
                    let shy_overflow = next_shy_w > 0.0
                        && base_end + next_shy_run > st.band.1 + 0.01
                        && base_end + next_shy_w > st.band.1 + 0.01;
                    if may_break && breaks && line_has_content(&st.line) && (base_end > st.band.1 + 0.01 || shy_overflow) {
                        // Breaking at a soft hyphen shows it (separated from
                        // the preceding character by letter-spacing, with none
                        // after the hyphen itself; CSS Text 3 §8.2).
                        if let Some((Piece::Space { hyphen: true, style, link, background, .. }, hyphen_level)) = st.pending.take() {
                            let h_str = hyphenate_str(&style);
                            if !h_str.is_empty() {
                                if st.has_prev_char {
                                    let h_ls = if st.ls_min_depth > 0 { ls_stack[st.ls_min_depth - 1].1 } else { block_ls };
                                    insert_ls(&mut st, h_ls, hyphen_level);
                                }
                                let font = self.font(&style);
                                let width = self.measure(font, h_str, style.font_size);
                                st.line.push(Fragment { x: st.x, piece: Piece::Word { text: h_str.to_string().into(), style, font, width, link, background }, laid: None, level: hyphen_level });
                                st.x += width;
                            }
                        }
                        // Element starts and opening bidi controls after the
                        // space belong with what follows them.
                        let mut carry = Vec::new();
                        if st.after_space || had_pending {
                            while st.line.last().is_some_and(|f| match f.piece {
                                Piece::Open(..) | Piece::Gap(_) => true,
                                Piece::Bidi(c) => !matches!(c, '\u{202C}' | '\u{2069}'),
                                _ => false,
                            }) {
                                carry.push(st.line.pop().unwrap());
                            }
                        }
                        st.wrapped = true;
                        self.finish_line(&mut st, block, strut, cx, cw);
                        if self.has_shaped_floats() && probe_h > strut_h {
                            st.band = self.band(st.y, probe_h, cx, cw);
                        }
                        for mut f in carry.into_iter().rev() {
                            f.x = st.x;
                            st.x += f.piece.advance();
                            st.line.push(f);
                        }
                    }
                    // Too wide for the room beside a float: move below it (or down to where a shaped float narrows).
                    while wraps && !line_has_content(&st.line) && st.x + w > st.band.1 + 0.01 && st.band.1 < cw - 0.01 {
                        match self.next_inline_float_y(st.y, probe_h, st.x + w, cx, cw) {
                            Some(edge) => {
                                st.y = edge;
                                st.band = self.band(st.y, probe_h, cx, cw);
                            }
                            None => break,
                        }
                    }
                    if let Some((space, space_level)) = st.pending.take() {
                        let is_ch = piece_has_chars(&space);
                        if st.has_prev_char && is_ch {
                            { let pls = st.pending_ls; insert_ls(&mut st, pls, space_level); }
                        }
                        st.line.push(Fragment { x: st.x, piece: space, laid: None, level: space_level });
                        st.x += space_w;
                        if is_ch {
                            st.has_prev_char = true;
                            st.ls_min_depth = ls_stack.len();
                            st.ls_insert_pos = st.line.len();
                        }
                    }
                    // `hanging-punctuation: first` (CSS Text 3 §9.2): opening
                    // punctuation at the start of the first formatted line hangs
                    // before the line's start edge (or into `text-indent`).
                    if st.first_baseline.is_none() && !line_has_content(&st.line) {
                        if let Piece::Word { ref text, ref style, font, .. } = piece {
                            if style.hanging_punctuation & 1 != 0 {
                                if let Some(first_c) = text.chars().next().filter(|&c| is_hanging_first(c)) {
                                    let hw = self.advance(font, first_c, style.font_size);
                                    st.x -= hw;
                                    for f in &mut st.line {
                                        f.x -= hw;
                                    }
                                }
                            }
                        }
                    }
                    if st.has_prev_char && piece_has_char {
                        insert_ls(&mut st, ls_before[idx], level);
                    }
                    st.after_atomic = atomic;
                    st.after_space = false;
                    st.space_wraps = None;
                    match piece {
                        // A single word wider than the line, in a script whose
                        // words we cannot find (Thai, Lao, Khmer, Myanmar, which
                        // break by dictionary): break it between characters.
                        // Other words overflow, as in browsers.
                        Piece::Word { ref text, ref style, font, link, background, .. }
                            if wraps && !line_has_content(&st.line) && w > st.band.1 + 0.01 && text.chars().count() > 1
                                && text.chars().any(|c| matches!(c as u32, 0x0E00..=0x0EFF | 0x1000..=0x109F | 0x1780..=0x17FF | 0xAA60..=0xAA7F | 0xA980..=0xA9DF | 0x1B00..=0x1B7F | 0x1980..=0x19DF | 0x1A20..=0x1AAF)) =>
                        {
                            let size = style.font_size;
                            let mut chunk = String::new();
                            let mut chunk_w = 0.0;
                            for c in text.chars() {
                                let cw_c = self.advance(font, c, size);
                                if st.x + chunk_w + cw_c > st.band.1 + 0.01 && !chunk.is_empty() {
                                    let piece = Piece::Word { text: std::mem::take(&mut chunk).into(), style: style.clone(), font, width: chunk_w, link, background };
                                    st.line.push(Fragment { x: st.x, piece, laid: None, level });
                                    st.wrapped = true;
                                    self.finish_line(&mut st, block, strut, cx, cw);
                                    chunk_w = 0.0;
                                }
                                chunk.push(c);
                                chunk_w += cw_c;
                            }
                            let piece = Piece::Word { text: chunk.into(), style: style.clone(), font, width: chunk_w, link, background };
                            st.line.push(Fragment { x: st.x, piece, laid: None, level });
                            st.x += chunk_w;
                        }
                        Piece::Box { b, width, margins, .. } => {
                            // CSS Overflow 4, max-lines: an atomic inline's
                            // internal lines don't count against the parent.
                            let outer = self.clamp.take();
                            let mut x = st.band.0 + st.x;
                            let mut start = self.mark();
                            let mut r = self.layout_block(b, Place { x, y: st.y + margins[0], cw, ch: self.inline_ch, quirks_ch: self.inline_quirks_ch, forced_width: Some(width), bfc: true, ..Place::default() });
                            self.clamp = outer;
                            let mut height = margins[0] + r.height + margins[2];
                            if self.has_shaped_floats() && height > strut_h {
                                let mut band = self.band(st.y, height, cx, cw);
                                let mut rewound = false;
                                if wraps && st.x + w > band.1 + 0.01 && band.1 < cw - 0.01 {
                                    if line_has_content(&st.line) {
                                        self.rewind(start);
                                        rewound = true;
                                        st.wrapped = true;
                                        self.finish_line(&mut st, block, strut, cx, cw);
                                        band = self.band(st.y, height, cx, cw);
                                    }
                                    while !line_has_content(&st.line) && st.x + w > band.1 + 0.01 && band.1 < cw - 0.01 {
                                        match self.next_inline_float_y(st.y, height, st.x + w, cx, cw) {
                                            Some(edge) => {
                                                if !rewound {
                                                    self.rewind(start);
                                                    rewound = true;
                                                }
                                                st.y = edge;
                                                band = self.band(st.y, height, cx, cw);
                                            }
                                            None => break,
                                        }
                                    }
                                }
                                if rewound {
                                    let outer = self.clamp.take();
                                    x = band.0 + st.x;
                                    start = self.mark();
                                    r = self.layout_block(b, Place { x, y: st.y + margins[0], cw, ch: self.inline_ch, quirks_ch: self.inline_quirks_ch, forced_width: Some(width), bfc: true, ..Place::default() });
                                    self.clamp = outer;
                                    height = margins[0] + r.height + margins[2];
                                    st.band = band;
                                } else {
                                    let nl = st.band.0.max(band.0);
                                    let nr = (st.band.0 + st.band.1).min(band.0 + band.1);
                                    st.band = (nl, (nr - nl).max(0.0));
                                }
                            }
                            if self.clamp.as_ref().is_some_and(|c| c.excludes(st.y + block.line_height_px())) {
                                // finish_line will discard this line. Keep the
                                // geometry for keyboard focus, but discard the
                                // eager paint and any pointer targets.
                                for area in &mut self.boxes[start.boxes..] {
                                    area.hit = false;
                                    area.at = start.items;
                                }
                                self.rewind(crate::Mark { boxes: self.boxes.len(), ..start });
                            }
                            let end = self.mark();
                            let raw_base = if matches!(b.kind, crate::boxes::Kind::Flex | crate::boxes::Kind::Grid | crate::boxes::Kind::Table { .. }) {
                                r.first_baseline
                            } else {
                                r.last_baseline.or(r.first_baseline)
                            };
                            let central_wm = matches!(block.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
                                && block.text_orientation != slop_style::TextOrientation::Sideways;
                            let central_off = (strut.0 - strut.1) / 2.0;
                            let fallback_base = if central_wm { height / 2.0 + central_off } else { height };
                            let baseline = raw_base
                                .filter(|_| !b.style.overflow_hidden)
                                .map_or(fallback_base, |f| if central_wm { (f - st.y) + central_off } else { f - st.y });
                            let laid = Laid { start, end, x, y: st.y, height, baseline };
                            st.line.push(Fragment { x: st.x, piece, laid: Some(laid), level });
                            st.x += w;
                        }
                        piece => {
                            st.line.push(Fragment { x: st.x, piece, laid: None, level });
                            st.x += w;
                        }
                    }
                    if piece_has_char {
                        st.has_prev_char = true;
                        st.ls_min_depth = ls_stack.len();
                        st.ls_insert_pos = st.line.len();
                    } else if atomic {
                        st.has_prev_char = false;
                        st.ls_min_depth = ls_stack.len();
                        st.ls_insert_pos = st.line.len();
                    }
                }
                Piece::LetterSpace(_) => {}
            }
        }
        // A line holding nothing but bidi controls (a closing PDI after a
        // `<br>`) or the ends of elements is not a line (CSS 2.1 §9.4.2:
        // such line boxes count as if they did not exist).
        let rtl = block.direction.is_rtl();
        if line_has_content(&st.line) {
            st.is_last_line = true;
            self.finish_line(&mut st, block, strut, cx, cw);
        } else {
            let (bx, bw) = st.band;
            let align_x = match block.text_align.physical(block.direction) {
                TextAlign::Right => bx + bw,
                TextAlign::Center | TextAlign::WebkitCenter => bx + bw / 2.0,
                TextAlign::Justify if rtl => bx + bw,
                _ => bx,
            };
            for f in std::mem::take(&mut st.line) {
                if let Piece::AbsInline(b, inline_cb) = f.piece {
                    self.defer_abs_with_cb(b, align_x, st.y, rtl, inline_cb);
                }
            }
        }
        if let Some(trim_bot) = st.pending_end_trim.take() {
            st.y = (st.y - trim_bot).max(st.min_y);
        }
        let cb_dir = if rtl { slop_style::Direction::Rtl } else { slop_style::Direction::Ltr };
        for b in std::mem::take(&mut st.floats) {
            self.place_float(b, cx, cw, st.y, None, cb_dir);
        }
        self.defer_blocks_after(&mut st, cx, cw, rtl);
        // The boxes whose containing block is an inline element here: its
        // padding box from the start of its first fragment to the end of
        // its last one.
        for (id, p) in self.inline_pending.split_off(inline_pending_from) {
            match self.inline_rects.get(&id).copied() {
                Some((first, last)) => {
                    let (x0, x1) = if rtl { (last[0], first[0] + first[2]) } else { (first[0], last[0] + last[2]) };
                    let cb = crate::block::Rect { x: x0, y: first[1], w: (x1 - x0).max(0.0), h: (last[1] + last[3] - first[1]).max(0.0) };
                    self.layout_pending_with_persp(vec![p], cb, false, None, None, rtl);
                }
                None => {
                    // Empty positioned inline box (no text/border/padding):
                    // its containing block is a 0x0 box at the static position.
                    let cb = crate::block::Rect { x: p.x, y: p.y, w: 0.0, h: 0.0 };
                    self.layout_pending_with_persp(vec![p], cb, false, None, None, rtl);
                }
            }
        }
        if self.multicol_collecting && self.measuring == 0 && !st.frag_lines.is_empty() {
            self.multicol_lines.push(crate::FragLineGroup {
                lines: st.frag_lines,
                orphans: block.orphans,
                widows: block.widows,
            });
        }
        (st.y - cy, st.first_baseline, st.last_baseline)
    }

    /// Close the current line: size it, align it, emit it and start the next.
    fn finish_line(&mut self, st: &mut Lines<'b>, block: &ComputedStyle, strut: (f32, f32), cx: f32, cw: f32) {
        let mut line = std::mem::take(&mut st.line);
        // Trim any collapsible space that ended up at the end of the line (e.g.
        // flushed before `Piece::Close` of a trailing inline span, or followed
        // only by empty inline borders/padding `Piece::Gap`), pulling following
        // fragments back by the removed width (CSS Text 3 §4.1.2).
        if let Some(last_content) = line.iter().rposition(|f| !matches!(f.piece, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::LetterSpace(_) | Piece::Gap(_) | Piece::AbsInline(..))) {
            if matches!(&line[last_content].piece, Piece::Space { style, .. } if style.white_space.collapses_spaces()) {
                let mut removed_w = line[last_content].piece.advance();
                line.remove(last_content);
                // Also trim any inter-piece `letter-spacing` immediately before
                // the removed trailing space (CSS Text 3 §8.2).
                let mut shift_from = last_content;
                if let Some(ls_idx) = line[..last_content].iter().rposition(|f| !matches!(f.piece, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_))) {
                    if matches!(line[ls_idx].piece, Piece::LetterSpace(_)) {
                        removed_w += line[ls_idx].piece.advance();
                        line.remove(ls_idx);
                        shift_from = ls_idx;
                    }
                }
                for f in &mut line[shift_from..] {
                    f.x -= removed_w;
                }
            }
        }
        let wrapped = std::mem::take(&mut st.wrapped);
        // line-clamp: past the last line allowed nothing more shows, and the
        // last one shown ends in the block-ellipsis marker.
        if self.clamp.as_ref().is_some_and(|c| c.left == 0 || c.cut) {
            if !line.is_empty() {
                let to_ellipsize = self.clamp.as_mut().and_then(|clamp| {
                    if !clamp.cut {
                        clamp.cut = true;
                        clamp.last.map(|info| (info, clamp.ellipsis.clone()))
                    } else {
                        None
                    }
                });
                if let Some((info, ellipsis)) = to_ellipsize {
                    self.add_ellipsis(info, &ellipsis);
                }
            }
            st.x = 0.0;
            st.pending = None;
            return;
        }
        let first_item = self.items.len();
        let (mut ascent, mut descent) = strut;
        let central_wm = matches!(block.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
            && block.text_orientation != slop_style::TextOrientation::Sideways;
        let flip_line = block.writing_mode == crate::orient::VERTICAL_LR;
        let parent_central = (strut.0 - strut.1) / 2.0;
        let (pa, pd) = st.parent_vm;
        let mut line_w: f32 = 0.0;
        let mut hanging_w: f32 = 0.0;
        let mut last_word_m: (usize, FontKey, (f32, f32)) = (0, FontKey { family: 0, bold: false, italic: false }, (0.0, 0.0));
        for f in &line {
            let atomic = |height: f32, baseline: f32, style: &ComputedStyle, ascent: &mut f32, descent: &mut f32| match style.vertical_align {
                VerticalAlign::Raise(r) => {
                    let r_eff = if flip_line { -(r as f32) } else { r as f32 };
                    *ascent = ascent.max(baseline + r_eff);
                    *descent = descent.max(height - baseline - r_eff);
                }
                VerticalAlign::Middle => {
                    if central_wm {
                        *ascent = ascent.max(height / 2.0 + parent_central);
                        *descent = descent.max(height / 2.0 - parent_central);
                    } else {
                        *ascent = ascent.max(height / 2.0 + style.font_size * 0.25);
                        *descent = descent.max(height / 2.0 - style.font_size * 0.25);
                    }
                }
                VerticalAlign::Baseline => {
                    *ascent = ascent.max(baseline);
                    *descent = descent.max(height - baseline);
                }
                VerticalAlign::TextTop => {
                    if !flip_line {
                        *ascent = ascent.max(pa);
                        *descent = descent.max(height - pa);
                    } else {
                        *ascent = ascent.max(height - pd);
                        *descent = descent.max(pd);
                    }
                }
                VerticalAlign::TextBottom => {
                    if !flip_line {
                        *ascent = ascent.max(height - pd);
                        *descent = descent.max(pd);
                    } else {
                        *ascent = ascent.max(pa);
                        *descent = descent.max(height - pa);
                    }
                }
                // Top extends from line-over (grows descent in normal, ascent in vertical-lr);
                // bottom extends from line-under (CSS 2.1 §10.8.1, CSS Writing Modes 3 §7.5).
                VerticalAlign::Top => {
                    if !flip_line {
                        *descent = descent.max(height - *ascent);
                    } else {
                        *ascent = ascent.max(height - *descent);
                    }
                }
                VerticalAlign::Bottom => {
                    if !flip_line {
                        *ascent = ascent.max(height - *descent);
                    } else {
                        *descent = descent.max(height - *ascent);
                    }
                }
            };
            match &f.piece {
                Piece::Word { style, font, width, .. } => {
                    let sptr = Rc::as_ptr(style) as usize;
                    let (a, d) = if sptr == last_word_m.0 && *font == last_word_m.1 {
                        last_word_m.2
                    } else {
                        let m = self.metrics(style, *font);
                        last_word_m = (sptr, *font, m);
                        m
                    };
                    let h = a + d;
                    let central_shift = if central_wm { parent_central - (a - d) / 2.0 } else { 0.0 };
                    match style.vertical_align {
                        VerticalAlign::Top => {
                            if !flip_line {
                                descent = descent.max(h - ascent);
                            } else {
                                ascent = ascent.max(h - descent);
                            }
                        }
                        VerticalAlign::Bottom => {
                            if !flip_line {
                                ascent = ascent.max(h - descent);
                            } else {
                                descent = descent.max(h - ascent);
                            }
                        }
                        VerticalAlign::TextTop => {
                            if !flip_line {
                                ascent = ascent.max(pa);
                                descent = descent.max(h - pa);
                            } else {
                                ascent = ascent.max(h - pd);
                                descent = descent.max(pd);
                            }
                        }
                        VerticalAlign::TextBottom => {
                            if !flip_line {
                                ascent = ascent.max(h - pd);
                                descent = descent.max(pd);
                            } else {
                                ascent = ascent.max(pa);
                                descent = descent.max(h - pa);
                            }
                        }
                        VerticalAlign::Middle => {
                            if central_wm {
                                ascent = ascent.max(h / 2.0 + parent_central);
                                descent = descent.max(h / 2.0 - parent_central);
                            } else {
                                ascent = ascent.max(h / 2.0 + block.font_size * 0.25);
                                descent = descent.max(h / 2.0 - block.font_size * 0.25);
                            }
                        }
                        _ => {
                            let raise = (if flip_line { -style.baseline_raise } else { style.baseline_raise }) + central_shift;
                            ascent = ascent.max(a + raise);
                            descent = descent.max(d - raise);
                        }
                    }
                    line_w = line_w.max(f.x + width);
                }
                Piece::Replaced { r, width, height, margins, .. } => {
                    let h = margins[0] + height + margins[2];
                    // In vertical typographic modes (mixed/upright) the box's
                    // middle sits on the central baseline (CSS Inline 3 / Writing Modes 3 §4.3).
                    let own = if central_wm { h / 2.0 + parent_central } else { self.replaced_baseline(r, *height, margins) };
                    atomic(h, own, &r.style, &mut ascent, &mut descent);
                    line_w = line_w.max(f.x + width + margins[1] + margins[3]);
                }
                Piece::Box { b, width, margins, .. } => {
                    if let Some(laid) = &f.laid {
                        atomic(laid.height, laid.baseline, &b.style, &mut ascent, &mut descent);
                    }
                    line_w = line_w.max(f.x + width + margins[1] + margins[3]);
                }
                Piece::Space { width, style, .. } if !style.white_space.collapses_spaces() => {
                    let ws = style.white_space;
                    if ws.wraps() && !ws.break_spaces() {
                        hanging_w = hanging_w.max(f.x + width);
                    } else {
                        line_w = line_w.max(f.x + width);
                    }
                }
                Piece::Gap(w) | Piece::LetterSpace(w) => line_w = line_w.max(f.x + w),
                _ => {}
            }
        }
        // Preserved spaces at the end of a line hang (CSS Text 3 §4.1.3):
        // at a soft wrap they take no room for alignment; before a forced
        // break or the block's end only what does not fit hangs.
        let mut hang = 0.0;
        if hanging_w > line_w {
            let kept = if wrapped { line_w } else { hanging_w.min(st.band.1.max(line_w)) };
            hang = hanging_w - kept;
            line_w = kept;
        }
        // `hanging-punctuation: last | force-end | allow-end` (CSS Text 3 §9.2):
        // closing punctuation on the last line or stops/commas at the end of
        // any line hang past the line-end edge (excluded from alignment and overflow).
        if let Some(last_idx) = line.iter().rposition(|f| !matches!(f.piece, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::LetterSpace(_))) {
            if let Piece::Word { text, style, font, .. } = &line[last_idx].piece {
                if let Some(last_c) = text.chars().last() {
                    let hp = style.hanging_punctuation;
                    let hang_last = st.is_last_line && (hp & 2 != 0) && is_hanging_last(last_c);
                    let hang_force = (hp & 4 != 0) && is_hanging_stop_or_comma(last_c);
                    let hang_allow = (hp & 8 != 0) && is_hanging_stop_or_comma(last_c) && line_w > st.band.1 + 0.01;
                    if hang_last || hang_force || hang_allow {
                        let hw = self.advance(*font, last_c, style.font_size);
                        line_w = (line_w - hw).max(0.0);
                        hang += hw;
                    }
                }
            }
        }
        let (lx, lw) = if self.has_shaped_floats() && ascent + descent > strut.0 + strut.1 {
            self.band(st.y, (ascent + descent).max(0.0), cx, cw)
        } else {
            st.band
        };
        // `text-overflow: ellipsis` on a block that clips: cut the line where
        // it overflows and end it with "…".
        let line = if block.ellipsis && block.overflow_hidden && line_w > lw + 0.5 {
            self.ellipsis_right = self.ellipsis_right.max(lx + line_w);
            line_w = lw;
            self.ellipsize(line, lw, block)
        } else {
            line
        };
        // Right-to-left lines start at the right and overflow to the left.
        // On the last line of a block or a line before a forced break (`!wrapped`),
        // `text-align-last` overrides `text-align` (CSS Text 3 §7.2).
        let rtl = block.direction.is_rtl();
        let effective_align = if !wrapped {
            match block.text_align_last {
                TextAlignLast::Auto => {
                    if block.text_align == TextAlign::Justify {
                        if block.justify_all { TextAlign::Justify } else { TextAlign::Start }
                    } else {
                        block.text_align
                    }
                }
                TextAlignLast::Start => TextAlign::Start,
                TextAlignLast::End => TextAlign::End,
                TextAlignLast::Left => TextAlign::Left,
                TextAlignLast::Right => TextAlign::Right,
                TextAlignLast::Center => TextAlign::Center,
                TextAlignLast::Justify => TextAlign::Justify,
            }
        } else {
            block.text_align
        };
        let offset = match effective_align.physical(block.direction) {
            TextAlign::Right if rtl => lw - line_w,
            TextAlign::Right => (lw - line_w).max(0.0),
            TextAlign::Center | TextAlign::WebkitCenter => ((lw - line_w) / 2.0).max(0.0),
            TextAlign::Justify if rtl => lw - line_w,
            _ => 0.0,
        };
        // A right-to-left line's hanging spaces end it on the left, past
        // the edge.
        let offset = if rtl { offset - hang } else { offset };
        // text-align: justify stretches expansion opportunities (CSS Text 3 §7.3).
        let mut line = line;
        let mut offset = offset;
        let justify = effective_align == TextAlign::Justify
            && block.text_justify != TextJustify::None
            && line_w < lw
            // Tab stops stay where they are: a line with tabs is not
            // stretched (as Blink and Gecko do).
            && !line.iter().any(|f| matches!(f.piece, Piece::Space { tab, .. } if tab.0 > 0.0));
        if justify {
            let last_word = line.iter().rposition(|f| !matches!(f.piece, Piece::Space { .. } | Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::LetterSpace(_)));
            let spaces = line.iter().enumerate().filter(|(i, f)| matches!(f.piece, Piece::Space { width, .. } if width > 0.0) && last_word.is_some_and(|l| *i < l)).count();
            let use_inter_char = match block.text_justify {
                TextJustify::InterCharacter => true,
                TextJustify::InterWord => false,
                TextJustify::Auto => {
                    spaces == 0
                        && line.iter().any(|f| matches!(&f.piece, Piece::Word { text, .. } if text.chars().any(crate::linebreak::is_east_asian_wide)))
                }
                TextJustify::None => false,
            };
            if use_inter_char {
                if let Some(last) = last_word {
                    let mut total_units = 0usize;
                    for (i, f) in line.iter().enumerate() {
                        if i > last {
                            break;
                        }
                        match &f.piece {
                            Piece::Word { text, .. } => total_units += count_grapheme_units(text),
                            Piece::Space { width, .. } if *width > 0.0 => total_units += 1,
                            Piece::Replaced { .. } | Piece::Box { .. } => total_units += 1,
                            _ => {}
                        }
                    }
                    if total_units > 1 {
                        let extra = (lw - line_w) / (total_units - 1) as f32;
                        let mut new_line = Vec::with_capacity(line.len() + total_units);
                        let mut shift = 0.0f32;
                        let mut seen_unit = false;
                        for (i, mut f) in line.into_iter().enumerate() {
                            if i > last {
                                f.x += shift;
                                new_line.push(f);
                                continue;
                            }
                            let is_unit_piece = match &f.piece {
                                Piece::Word { text, .. } => count_grapheme_units(text) > 0,
                                Piece::Space { width, .. } => *width > 0.0,
                                Piece::Replaced { .. } | Piece::Box { .. } => true,
                                _ => false,
                            };
                            if is_unit_piece && seen_unit {
                                new_line.push(Fragment { x: f.x + shift, piece: Piece::LetterSpace(extra), laid: None, level: f.level });
                                shift += extra;
                            }
                            match f.piece {
                                Piece::Word { text, style, font, width, link, background } if count_grapheme_units(&text) > 1 => {
                                    let ls = effective_letter_spacing(&style);
                                    let mut cur_x = f.x + shift;
                                    let mut start = 0usize;
                                    let mut units_emitted = 0usize;
                                    let bytes = text.as_bytes();
                                    let mut it = text.char_indices().peekable();
                                    while let Some((ci, c)) = it.next() {
                                        if ci == start {
                                            // Advance past any trailing combining marks / zero-width format chars.
                                            let mut end = ci + c.len_utf8();
                                            while let Some(&(ni, nc)) = it.peek() {
                                                if is_combining_mark(nc) || is_zero_width_format(nc) {
                                                    end = ni + nc.len_utf8();
                                                    it.next();
                                                } else {
                                                    break;
                                                }
                                            }
                                            let cluster = &text[start..end];
                                            if units_emitted > 0 {
                                                let gap = ls + extra;
                                                new_line.push(Fragment { x: cur_x, piece: Piece::LetterSpace(gap), laid: None, level: f.level });
                                                cur_x += gap;
                                                shift += extra;
                                            }
                                            let cw_u = if end == ci + c.len_utf8()
                                                && !is_vertical_typographic(style.writing_mode)
                                                && !is_zero_width_format(c)
                                            {
                                                self.advance(font, c, style.font_size)
                                                    + if c == ' ' || c == '\u{a0}' { effective_word_spacing(&style) } else { 0.0 }
                                            } else {
                                                self.measure_word(font, cluster, &style)
                                            };
                                            new_line.push(Fragment {
                                                x: cur_x,
                                                piece: Piece::Word {
                                                    text: Cow::Owned(cluster.to_string()),
                                                    style: style.clone(),
                                                    font,
                                                    width: cw_u,
                                                    link,
                                                    background,
                                                },
                                                laid: None,
                                                level: f.level,
                                            });
                                            cur_x += cw_u;
                                            units_emitted += 1;
                                            start = end;
                                        }
                                    }
                                    let _ = (width, bytes);
                                    seen_unit = true;
                                }
                                piece => {
                                    f.x += shift;
                                    f.piece = piece;
                                    new_line.push(f);
                                    if is_unit_piece {
                                        seen_unit = true;
                                    }
                                }
                            }
                        }
                        line = new_line;
                        offset = if rtl { -hang } else { 0.0 };
                    }
                }
            } else if spaces > 0 {
                let extra = (lw - line_w) / spaces as f32;
                let mut shift = 0.0;
                for (i, f) in line.iter_mut().enumerate() {
                    f.x += shift;
                    if let Piece::Space { width, .. } = &mut f.piece {
                        if *width > 0.0 && last_word.is_some_and(|l| i < l) {
                            *width += extra;
                            shift += extra;
                        }
                    }
                }
                offset = if rtl { -hang } else { 0.0 };
            }
        }
        let is_first_line = st.first_baseline.is_none();
        let trim_start_now = is_first_line && self.trim_start;
        let trim_end_now = self.trim_end
            && (st.is_last_line || self.clamp.as_ref().is_some_and(|c| c.left == 1));
        let mut pending_end_trim = None;
        if trim_start_now || self.trim_end {
            let edge_style = if is_first_line {
                st.first_line.as_deref().unwrap_or(block)
            } else {
                block
            };
            let edge_font = self.font(edge_style);
            let (over, under) = self.text_box_edges(edge_style, edge_font);
            if trim_start_now {
                ascent = over;
            }
            if trim_end_now {
                descent = under;
            } else if self.trim_end {
                let old_h = (ascent + descent).max(0.0);
                let new_h = (ascent + under).max(0.0);
                pending_end_trim = Some(old_h - new_h);
            }
        }
        if block.line_height_step > 0.0 {
            let cur = (ascent + descent).max(0.0);
            if cur > 0.0 {
                let step = block.line_height_step;
                let snapped = ((cur - 1e-4) / step).ceil().max(1.0) * step;
                let extra = (snapped - cur).max(0.0);
                ascent += extra * 0.5;
                descent += extra * 0.5;
            }
        }
        let line_h = (ascent + descent).max(0.0);
        let baseline = st.y + ascent;
        // In vertical writing modes (vertical-rl/vertical-lr), the dominant
        // baseline is central (`line_height / 2`) for text lines unless the
        // line only contains inline boxes with zero line-height.
        let exported_baseline = if matches!(block.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
            && block.text_orientation != slop_style::TextOrientation::Sideways
            && line.iter().any(|f| matches!(f.piece, Piece::Word { .. }))
        {
            st.y + line_h / 2.0
        } else {
            baseline
        };
        // line-clamp: auto (height-based) checks the actual line bottom now
        // that ascent and descent are known.
        if self.clamp.as_ref().is_some_and(|c| c.excludes(st.y + line_h)) {
            if !line.is_empty() {
                let to_ellipsize = self.clamp.as_mut().and_then(|clamp| {
                    if !clamp.cut {
                        clamp.cut = true;
                        clamp.last.map(|info| (info, clamp.ellipsis.clone()))
                    } else {
                        None
                    }
                });
                if let Some((info, ellipsis)) = to_ellipsize {
                    self.add_ellipsis(info, &ellipsis);
                }
            }
            st.x = 0.0;
            st.pending = None;
            return;
        }
        st.pending_end_trim = pending_end_trim;
        st.first_baseline.get_or_insert(exported_baseline);
        st.last_baseline = Some(exported_baseline);
        if self.measuring == 0 {
            let mut line = line;
            if let (true, Some(fl)) = (is_first_line, st.first_line.as_ref()) {
                let font_diff = fl.font_weight != block.font_weight
                    || fl.italic != block.italic
                    || fl.font_size != block.font_size
                    || fl.font_family != block.font_family;
                if font_diff {
                    let fl_font = self.font(fl);
                    let mut shift = 0.0f32;
                    for f in &mut line {
                        f.x += shift;
                        match &mut f.piece {
                            Piece::Word { text, style, font, width, .. }
                                if style.font_weight == block.font_weight
                                    && style.italic == block.italic
                                    && style.font_size == block.font_size
                                    && style.font_family == block.font_family =>
                            {
                                *style = fl.clone();
                                *font = fl_font;
                                let nw = self.measure(fl_font, text, fl.font_size);
                                shift += nw - *width;
                                *width = nw;
                            }
                            Piece::Space { style, width, .. }
                                if *width > 0.0
                                    && style.font_weight == block.font_weight
                                    && style.italic == block.italic
                                    && style.font_size == block.font_size
                                    && style.font_family == block.font_family =>
                            {
                                *style = fl.clone();
                                let nw = self.measure(fl_font, " ", fl.font_size);
                                shift += nw - *width;
                                *width = nw;
                            }
                            _ => {}
                        }
                    }
                }
            }
            let order = if line.iter().any(|f| f.level > 0) { Some(reorder(&mut line, block)) } else { None };
            let open_sticky_ids: Vec<u32> = if st.open.iter().any(|(_, s, _)| s.position == slop_style::Position::Sticky) {
                st.open.iter().filter(|(_, s, _)| s.position == slop_style::Position::Sticky).map(|(id, _, _)| *id).collect()
            } else {
                Vec::new()
            };
            let (sticky_spans, inline_outlines) = self.decorate_line(&line, &mut st.open, lx + offset, baseline, rtl, cw);
            let mut line = match order {
                Some(order) => {
                    let mut slots: Vec<Option<Fragment<'b>>> = line.into_iter().map(Some).collect();
                    order.into_iter().filter_map(|i| slots[i].take()).collect()
                }
                None => line,
            };
            let line_start = self.items.len();
            self.line_justified = justify;
            self.central = (strut.0 - strut.1) / 2.0;
            for f in &line {
                if let Piece::AbsInline(b, inline_cb) = f.piece {
                    let static_right = (f.level & 1) != 0;
                    self.defer_abs_with_cb(b, lx + offset + f.x, st.y, static_right, inline_cb);
                }
            }
            self.emit_line(&line, block, lx + offset, st.y, baseline, line_h, cw, &open_sticky_ids, &sticky_spans, st.parent_vm);
            line.clear();
            st.line = line;
            for (ost, [bx, top, w, h]) in inline_outlines {
                self.outline(&ost, bx, top, w, h);
            }
            self.line_justified = false;
            // ::first-line: text that has the block's colour takes the pseudo-
            // element's (what an inline element colours itself keeps).
            if let (true, Some(fl)) = (is_first_line, st.first_line.as_ref()) {
                let (from, to) = (rgb(block.color), (rgb(fl.color), alpha(fl.color, fl.paint_opacity)));
                for item in &mut self.items[line_start..] {
                    if let DisplayItem::Text { color, alpha, .. } = item {
                        if *color == from {
                            (*color, *alpha) = to;
                        }
                    }
                }
            }
        }
        if self.clamp.is_some() {
            let block_font = self.font(block);
            let end_x = if justify { lx + lw } else { lx + offset + line_w };
            if let Some(clamp) = self.clamp.as_mut() {
                clamp.left = clamp.left.saturating_sub(1);
                clamp.last = Some(crate::ClampLine {
                    from: first_item,
                    to: self.items.len(),
                    right: cx + cw,
                    end_x,
                    baseline,
                    font: block_font,
                    size: block.font_size,
                    color: rgb(block.color),
                    alpha: alpha(block.color, block.paint_opacity),
                    visible: block.visible,
                });
            }
        }
        if self.multicol_collecting && self.measuring == 0 && line_h > 0.0 {
            st.frag_lines.push((st.y, st.y + line_h));
        }
        st.y += line_h;
        let next_after_forced = !wrapped;
        let indent_px = block.text_indent.resolve(cw);
        let next_affected = block.text_indent_each_line && next_after_forced;
        let next_indented = if block.text_indent_hanging { !next_affected } else { next_affected };
        st.x = if next_indented { indent_px } else { 0.0 };
        st.pending = None;
        st.after_atomic = false;
        st.after_space = false;
        st.space_wraps = None;
        st.has_prev_char = false;
        st.ls_min_depth = 0;
        st.ls_insert_pos = 0;
        st.pending_ls = 0.0;
        let cb_dir = if rtl { slop_style::Direction::Rtl } else { slop_style::Direction::Ltr };
        for b in std::mem::take(&mut st.floats) {
            self.place_float(b, cx, cw, st.y, None, cb_dir);
        }
        self.defer_blocks_after(st, cx, cw, rtl);
        st.band = self.band(st.y, strut.0 + strut.1, cx, cw);
    }

    fn defer_blocks_after(&mut self, st: &mut Lines<'b>, cx: f32, cw: f32, rtl: bool) {
        let x = if rtl { cx + cw } else { cx };
        for (b, inline) in std::mem::take(&mut st.blocks_after) {
            self.defer_abs_with_cb(b, x, st.y, rtl, inline);
        }
    }

    /// End the line emitted as `items[info.from..info.to]` with the block
    /// overflow ellipsis (styled as the root inline box), displacing trailing
    /// content if needed so that it ends before `info.right`.
    pub(crate) fn add_ellipsis(&mut self, info: crate::ClampLine, ellipsis: &slop_style::BlockEllipsis) {
        if self.measuring > 0 || !info.visible {
            return;
        }
        let marker: &str = match ellipsis {
            slop_style::BlockEllipsis::None => return,
            slop_style::BlockEllipsis::Auto => "…",
            slop_style::BlockEllipsis::Custom(s) => {
                if s.is_empty() {
                    return;
                }
                s.as_ref()
            }
        };
        let marker_w = self.fonts.get(info.font).measure(marker, info.size);
        let to = info.to.min(self.items.len());
        let from = info.from.min(to);
        let mut end_x = info.end_x;

        if end_x + marker_w > info.right + 0.5 {
            let limit = info.right - marker_w + 0.5;
            let mut placed = false;
            let mut cut_at = to;
            for i in (from..to).rev() {
                match &self.items[i] {
                    DisplayItem::Text { x, text, font, size, .. } => {
                        let (tx, tfont, tsize) = (*x, *font, *size);
                        let trimmed = text.trim_end().to_string();
                        let tw = self.fonts.get(tfont).measure(&trimmed, tsize);
                        if tx + tw <= limit {
                            if let DisplayItem::Text { text, .. } = &mut self.items[i] {
                                *text = trimmed;
                            }
                            end_x = tx + tw;
                            cut_at = i + 1;
                            placed = true;
                            break;
                        }
                        // Prefer breaking at the last soft wrap opportunity (whitespace).
                        let mut found_word = None;
                        let mut probe = trimmed.as_str();
                        while let Some(pos) = probe.rfind(|c: char| c.is_whitespace()) {
                            probe = probe[..pos].trim_end();
                            if tx + self.fonts.get(tfont).measure(probe, tsize) <= limit {
                                found_word = Some(probe.to_string());
                                break;
                            }
                        }
                        if let Some(kept) = found_word {
                            let kw = self.fonts.get(tfont).measure(&kept, tsize);
                            if let DisplayItem::Text { text, .. } = &mut self.items[i] {
                                *text = kept;
                            }
                            end_x = tx + kw;
                            cut_at = i + 1;
                            placed = true;
                            break;
                        }
                        let has_earlier = (from..i).any(|j| match &self.items[j] {
                            DisplayItem::Text { x: ex, .. } => *ex < tx - 0.5,
                            DisplayItem::Image { x: ex, w: ew, .. } => *ex + *ew <= tx + 0.5,
                            _ => false,
                        });
                        if !has_earlier {
                            let mut kept = trimmed;
                            while !kept.is_empty() && tx + self.fonts.get(tfont).measure(&kept, tsize) > limit {
                                kept.pop();
                                kept = kept.trim_end().to_string();
                            }
                            let kw = self.fonts.get(tfont).measure(&kept, tsize);
                            if let DisplayItem::Text { text, .. } = &mut self.items[i] {
                                *text = kept;
                            }
                            end_x = tx + kw;
                            cut_at = i + 1;
                            placed = true;
                            break;
                        }
                        cut_at = i;
                    }
                    DisplayItem::Rect { x, w, .. }
                    | DisplayItem::RoundRect { x, w, .. }
                    | DisplayItem::Border { x, w, .. }
                    | DisplayItem::Image { x, w, .. } => {
                        if *x + *w <= limit {
                            end_x = *x + *w;
                            cut_at = i + 1;
                            placed = true;
                            break;
                        }
                        cut_at = i;
                    }
                    _ => {
                        cut_at = i;
                    }
                }
            }
            if !placed {
                end_x = info.end_x.min(limit).max(0.0);
            }
            if cut_at < to {
                self.items.drain(cut_at..to);
            }
            let insert_at = cut_at.min(self.items.len());
            self.items.insert(
                insert_at,
                DisplayItem::Text {
                    x: end_x,
                    baseline: info.baseline,
                    text: marker.to_string(),
                    font: info.font,
                    size: info.size,
                    color: info.color,
                    alpha: info.alpha,
                },
            );
            return;
        }

        self.items.insert(
            to,
            DisplayItem::Text {
                x: end_x,
                baseline: info.baseline,
                text: marker.to_string(),
                font: info.font,
                size: info.size,
                color: info.color,
                alpha: info.alpha,
            },
        );
    }

    /// Cut a line's fragments so that they and the block's overflow marker
    /// ("…", or the `text-overflow` string, in the block's font) fit in `width`.
    fn ellipsize(&mut self, line: Vec<Fragment<'b>>, width: f32, block: &ComputedStyle) -> Vec<Fragment<'b>> {
        let raw_marker: &str = match &block.text_overflow.1 {
            slop_style::TextOverflowValue::String(s) => s.as_ref(),
            slop_style::TextOverflowValue::Ellipsis => "…",
            slop_style::TextOverflowValue::Clip => match &block.text_overflow.0 {
                slop_style::TextOverflowValue::String(s) => s.as_ref(),
                slop_style::TextOverflowValue::Ellipsis => "…",
                slop_style::TextOverflowValue::Clip => block.ellipsis_text.as_deref().unwrap_or("…"),
            },
        };
        let marker = normalize_ellipsis_marker(raw_marker);
        let mut ms = block.clone();
        // CSS Overflow 4 §2.2 / CSS Text Decor 4: text-emphasis does not apply to ellipsis markers.
        ms.emphasis_style = slop_style::TextEmphasisStyle::None;
        let marker_style = Rc::new(ms);
        let marker_font = self.font(block);
        let marker_w = if marker.is_empty() { 0.0 } else { self.measure(marker_font, &marker, block.font_size) };
        let level = line.first().map_or(0, |f| f.level);
        let mut out = Vec::with_capacity(line.len());
        let mut end = 0.0f32;
        for f in line {
            let Piece::Word { text, style, font, link, background, .. } = &f.piece else {
                let right = f.x + match &f.piece {
                    Piece::Replaced { width, .. } | Piece::Box { width, .. } | Piece::Space { width, .. } | Piece::Gap(width) | Piece::LetterSpace(width) => *width,
                    _ => 0.0,
                };
                // The line's first atomic box stays, whatever the room.
                let first = !out.iter().any(|o: &Fragment| matches!(o.piece, Piece::Word { .. } | Piece::Replaced { .. } | Piece::Box { .. }));
                if right + marker_w > width && matches!(f.piece, Piece::Replaced { .. } | Piece::Box { .. }) && !first {
                    break;
                }
                end = end.max(right);
                out.push(f);
                continue;
            };
            let size = style.font_size;
            let mut kept = String::new();
            let mut x = f.x;
            let mut cut = false;
            // So does its first character.
            let first = !out.iter().any(|o: &Fragment| matches!(o.piece, Piece::Word { .. } | Piece::Replaced { .. } | Piece::Box { .. }));
            let spacing = effective_letter_spacing(style);
            for c in text.chars() {
                let w = self.advance(*font, c, size) + spacing;
                if x + w + marker_w > width && !(first && kept.is_empty()) {
                    cut = true;
                    break;
                }
                kept.push(c);
                x += w;
            }
            if cut {
                if !kept.is_empty() {
                    out.push(Fragment { x: f.x, piece: Piece::Word { text: kept.into(), style: style.clone(), font: *font, width: x - f.x, link: *link, background: *background }, laid: None, level: f.level });
                }
                end = x;
                break;
            }
            end = end.max(f.x + f.piece.advance());
            out.push(f);
        }
        if !marker.is_empty() {
            out.push(Fragment { x: end, piece: Piece::Word { text: marker.into(), style: marker_style, font: marker_font, width: marker_w, link: None, background: None }, laid: None, level });
        }
        out
    }

    /// Backgrounds and borders of decorated inline elements on one line,
    /// drawn before its text. `open` carries elements that continue from
    /// the previous line and on to the next.
    /// `line` is in logical order, but its `x` positions are visual: an
    /// element's box covers whatever of its content shows on the line.
    #[allow(clippy::type_complexity)]
    fn decorate_line(
        &mut self,
        line: &[Fragment<'b>],
        open: &mut Vec<(u32, Rc<ComputedStyle>, bool)>,
        x0: f32,
        baseline: f32,
        rtl: bool,
        cw: f32,
    ) -> (Vec<(u32, [f32; 4], (Option<f32>, Option<f32>, Option<f32>, Option<f32>))>, Vec<(Rc<ComputedStyle>, [f32; 4])>) {
        let mut sticky_spans = Vec::new();
        let mut inline_outlines = Vec::new();
        if open.is_empty() && !line.iter().any(|f| matches!(f.piece, Piece::Open(..))) {
            return (sticky_spans, inline_outlines);
        }
        // (style, left x, starts here, right x, ends here, node id, is_link)
        let mut spans: Vec<(Rc<ComputedStyle>, f32, bool, f32, bool, u32, bool)> = Vec::new();
        let mut current: Vec<(u32, usize)> = Vec::new();
        for (id, style, is_link) in open.iter() {
            spans.push((style.clone(), f32::INFINITY, false, f32::NEG_INFINITY, false, *id, *is_link));
            current.push((*id, spans.len() - 1));
        }
        for f in line {
            if let Piece::Open(id, style, is_link) = &f.piece {
                // A part after a block that split the element has no start edge.
                let continued = *id != u32::MAX - 1 && id & crate::boxes::CONTINUED != 0;
                let base = if continued { id & !crate::boxes::CONTINUED } else { *id };
                spans.push((style.clone(), f32::INFINITY, !continued, f32::NEG_INFINITY, false, base, *is_link));
                current.push((base, spans.len() - 1));
            }
            let (from, to) = (f.x, f.x + f.piece.advance());
            for &(_, span) in &current {
                spans[span].1 = spans[span].1.min(from);
                spans[span].3 = spans[span].3.max(to);
            }
            if let Piece::Close(id) = &f.piece {
                if let Some(pos) = current.iter().rposition(|c| c.0 == *id) {
                    let (_, span) = current.remove(pos);
                    spans[span].4 = true;
                }
            }
        }
        *open = current.iter().map(|&(id, span)| (id, spans[span].0.clone(), spans[span].6)).collect();
        for (style, x, starts, end, ends, id, is_link) in spans {
            if !x.is_finite() || !end.is_finite() {
                continue;
            }
            // The start and end sides are swapped in right-to-left text.
            let (starts, ends) = if rtl { (ends, starts) } else { (starts, ends) };
            let font = self.font(&style);
            let m = self.v_metrics(font, style.font_size);
            let (mut box_ascent, mut box_descent) = (m.ascent, m.descent);
            if style.text_box_trim != slop_style::TextBoxTrim::None {
                let (over, under) = self.text_box_edges(&style, font);
                if style.text_box_trim.trims_start() {
                    box_ascent = over;
                }
                if style.text_box_trim.trims_end() {
                    box_descent = under;
                }
            }
            let pad = |i: usize| style.padding[i].resolve(0.0);
            let bw = style.border_width;
            let (rx, ry) = if style.display == slop_style::Display::Inline {
                relative_offset(&style, cw, self.inline_ch).unwrap_or((0.0, 0.0))
            } else {
                (0.0, 0.0)
            };
            let b = baseline - style.baseline_raise;
            let top = b - box_ascent - pad(0) - bw[0] + ry;
            let h = (box_ascent + box_descent).max(0.0) + pad(0) + pad(2) + bw[0] + bw[2];
            let (bx, w) = (x0 + x + rx, (end - x).max(0.0));
            let sticky_span = if self.measuring == 0 && style.display == slop_style::Display::Inline {
                self.sticky_insets(&style).map(|insets| {
                    sticky_spans.push((id, [bx, top, w, h], insets));
                    let sm = self.mark();
                    self.items.push(DisplayItem::PushSticky {
                        box_rect: [bx, top, w, h],
                        cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                        top: insets.0,
                        bottom: insets.1,
                        left: insets.2,
                        right: insets.3,
                        rtl,
                    });
                    let pi = self.items.len() - 1;
                    self.stickies.push((pi, self.depth, [0.0; 4]));
                    (pi, sm)
                })
            } else {
                None
            };
            if id < crate::boxes::CONTINUED {
                let hit = style.visible && style.pointer_events && !style.inert && w > 0.0 && h > 0.0;
                self.push_fragment(bx, top, w, h, id as NodeId, hit);
                // Register the inline link's own border box even when inner
                // spans set `pointer-events: none` (e.g. Wikipedia footnotes)
                // or when padding extends past the text run.
                if is_link && hit {
                    self.push_link(bx, top, w, h, id as NodeId);
                }
            }
            if style.is_positioned() || style.will_change_abspos_cb {
                let base = id & !crate::boxes::CONTINUED;
                let (l, r) = (if starts { bw[3] } else { 0.0 }, if ends { bw[1] } else { 0.0 });
                let rect = [bx + l, top + bw[0], (w - l - r).max(0.0), (h - bw[0] - bw[2]).max(0.0)];
                self.inline_rects.entry(base).and_modify(|e| e.1 = rect).or_insert((rect, rect));
            }
            if w > 0.0 {
                // A box split over lines has no border or rounding where it is cut.
                let owned_st;
                let st: &ComputedStyle = if starts && ends {
                    &style
                } else {
                    let mut s = (*style).clone();
                    if !starts {
                        s.border_width[3] = 0.0;
                        s.border_radius[0] = slop_style::Length::ZERO;
                        s.border_radius[3] = slop_style::Length::ZERO;
                    }
                    if !ends {
                        s.border_width[1] = 0.0;
                        s.border_radius[1] = slop_style::Length::ZERO;
                        s.border_radius[2] = slop_style::Length::ZERO;
                    }
                    owned_st = s;
                    &owned_st
                };
                self.background(st, st.background_color, bx, top, w, h);
                // Background images (an external-link icon at `center right`):
                // positioned in this fragment's padding box, drawn in its border box.
                if st.visible && st.background.iter().any(|l| !matches!(l.image, slop_style::BgImage::None)) {
                    let area = [bx + bw[3], top + bw[0], (w - bw[1] - bw[3]).max(0.0), (h - bw[0] - bw[2]).max(0.0)];
                    let paint = [bx, top, w, h];
                    let radii = crate::radii(st, w, h);
                    let edges = [st.border_width, [pad(0), if ends { pad(1) } else { 0.0 }, pad(2), if starts { pad(3) } else { 0.0 }]];
                    let items = self.background_tiles(&st.background, paint, area, edges, radii, st.paint_opacity);
                    self.items.push(DisplayItem::Backgrounds { paint, area, radii, layers: st.background.clone(), opacity: st.paint_opacity, node: u32::MAX, items, mask: None, edges });
                }
                self.borders(st, bx, top, w, h);
                if style.outline.is_some() {
                    inline_outlines.push((style.clone(), [bx, top, w, h]));
                }
            }
            if let Some((pi, sm)) = sticky_span {
                self.items.push(DisplayItem::PopSticky);
                let pop_idx = self.items.len() - 1;
                self.sticky_areas.push(crate::StickyRecord {
                    node: None,
                    item_start: sm.items,
                    push_idx: pi,
                    pop_idx,
                    links: sm.links..self.links.len(),
                    boxes: sm.boxes..self.boxes.len(),
                });
            }
        }
        (sticky_spans, inline_outlines)
    }

    /// Baseline distance from the top of the margin box for a horizontal replaced
    /// element. Single-line text controls (`<input>`, `<select>`) align on their
    /// label text baseline (CSS Inline 3 / HTML Rendering); images, checkboxes,
    /// gauges, and other replaced elements align on their bottom margin edge
    /// (CSS 2.1 §10.8.1).
    fn replaced_baseline(&mut self, r: &Replaced, height: f32, margins: &[f32; 4]) -> f32 {
        if matches!(r.kind, ReplacedKind::Control { check: None, multiline: false, .. }) {
            let font = self.font(&r.style);
            let m = self.v_metrics(font, r.style.font_size);
            margins[0] + ((height + m.ascent - m.descent) / 2.0).clamp(0.0, height)
        } else {
            margins[0] + height + margins[2]
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn emit_line(
        &mut self,
        line: &[Fragment<'b>],
        block: &ComputedStyle,
        x0: f32,
        top: f32,
        baseline: f32,
        height: f32,
        cw: f32,
        open_sticky_ids: &[u32],
        sticky_spans: &[(u32, [f32; 4], (Option<f32>, Option<f32>, Option<f32>, Option<f32>))],
        parent_vm: (f32, f32),
    ) {
        let central_wm = matches!(block.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR)
            && block.text_orientation != slop_style::TextOrientation::Sideways;
        let flip_line = block.writing_mode == crate::orient::VERTICAL_LR;
        let (pa, pd) = parent_vm;
        let parent_central = self.central;
        // Where an atomic box of margin-box height `h` goes vertically.
        let box_top = |style: &ComputedStyle, h: f32, own_baseline: f32| match style.vertical_align {
            VerticalAlign::Middle => {
                if central_wm {
                    baseline - parent_central - h / 2.0
                } else {
                    baseline - h / 2.0 - style.font_size * 0.25
                }
            }
            VerticalAlign::Top => if !flip_line { top } else { top + height - h },
            VerticalAlign::Bottom => if !flip_line { top + height - h } else { top },
            VerticalAlign::TextTop => if !flip_line { baseline - pa } else { baseline + pd - h },
            VerticalAlign::TextBottom => if !flip_line { baseline + pd - h } else { baseline - pa },
            VerticalAlign::Baseline => baseline - own_baseline,
            VerticalAlign::Raise(r) => baseline - own_baseline - if flip_line { -(r as f32) } else { r as f32 },
        };
        let mut active_sticky: Vec<(u32, usize, crate::Mark)> = Vec::new();
        if self.measuring == 0 && !sticky_spans.is_empty() {
            for &oid in open_sticky_ids {
                if let Some(&(_, rect, insets)) = sticky_spans.iter().find(|s| s.0 == oid) {
                    let sm = self.mark();
                    self.items.push(DisplayItem::PushSticky {
                        box_rect: rect,
                        cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                        top: insets.0,
                        bottom: insets.1,
                        left: insets.2,
                        right: insets.3,
                        rtl: false,
                    });
                    let pi = self.items.len() - 1;
                    self.stickies.push((pi, self.depth, [0.0; 4]));
                    active_sticky.push((oid, pi, sm));
                }
            }
        }
        // Group neighbouring fragments with identical styling into one text run.
        let mut i = 0;
        while i < line.len() {
            let f = &line[i];
            // Relatively positioned text and replaced elements are drawn
            // where flow put them, then moved (CSS 2.1 9.4.3). Text directly
            // in a block or an inline-block carries that box's style, and
            // those boxes move themselves: text moves here only for inline
            // elements.
            let shift = match &f.piece {
                Piece::Word { style, .. } | Piece::Space { style, .. } if style.display == slop_style::Display::Inline => relative_offset(style, cw, self.inline_ch),
                // An inline replaced element is positioned here; block-level /
                // out-of-flow replaced elements (`!r.margins`) are wrapped in a
                // `BlockBox` that already applies their `position: relative` and
                // `translate`.
                Piece::Replaced { r, width, height, .. } if r.margins => {
                    let rel = relative_offset(&r.style, cw, self.inline_ch).unwrap_or((0.0, 0.0));
                    let tr = r.style.translate.as_ref().map_or((0.0, 0.0), |(x, y)| (x.resolve(*width), y.resolve(*height)));
                    let d = (rel.0 + tr.0, rel.1 + tr.1);
                    (d != (0.0, 0.0)).then_some(d)
                }
                _ => None,
            };
            let mark = self.mark();
            match &f.piece {
                Piece::Word { style, link, background, .. } | Piece::Space { style, link, background, .. } => {
                    let mut font = match &f.piece {
                        Piece::Word { font, .. } => Some(*font),
                        _ => None,
                    };
                    let start = f.x;
                    let mut text = String::new();
                    let mut end = f.x;
                    let mut j = i;
                    let has_spacing = effective_letter_spacing(style) != 0.0 || effective_word_spacing(style) != 0.0;
                    while j < line.len() {
                        // In a justified line each space ends a run: what
                        // follows is where the stretched space put it.
                        if j > i && (self.line_justified && matches!(line[j - 1].piece, Piece::Space { .. }) || (line[j].x - end).abs() > 0.01 || (has_spacing && line[j].level % 2 != f.level % 2)) {
                            break;
                        }
                        match &line[j].piece {
                            Piece::Word { style: s2, link: l2, background: b2, font: f2, text: t, width }
                                if Rc::ptr_eq(s2, style) && l2 == link && b2 == background && font.is_none_or(|f| f == *f2) =>
                            {
                                font = Some(*f2);
                                text.push_str(t);
                                end = line[j].x + width;
                            }
                            // A tab is a run of its own: what follows it starts where the tab stop is.
                            Piece::Space { tab, width, .. } if tab.0 > 0.0 => {
                                if j == i {
                                    end = line[j].x + width;
                                    j += 1;
                                }
                                break;
                            }
                            Piece::Space { style: s2, link: l2, background: b2, width, hyphen, .. } if Rc::ptr_eq(s2, style) && l2 == link && b2 == background => {
                                if !hyphen && *width > 0.0 {
                                    text.push(' ');
                                }
                                end = line[j].x + width;
                            }
                            _ => break,
                        }
                        j += 1;
                    }
                    let font = match font {
                        Some(f) => f,
                        None => self.font(style),
                    };
                    let (a, d) = self.metrics(style, font);
                    let central_shift = if central_wm { parent_central - (a - d) / 2.0 } else { 0.0 };
                    let word_baseline = match style.vertical_align {
                        VerticalAlign::Top => (if !flip_line { top + a } else { top + height - d }) + style.baseline_raise,
                        VerticalAlign::Bottom => (if !flip_line { top + height - d } else { top + a }) + style.baseline_raise,
                        VerticalAlign::TextTop => (if !flip_line { baseline - pa + a } else { baseline + pd - d }) + style.baseline_raise,
                        VerticalAlign::TextBottom => (if !flip_line { baseline + pd - d } else { baseline - pa + a }) + style.baseline_raise,
                        VerticalAlign::Middle => {
                            let target = if central_wm {
                                baseline - parent_central + (a - d) / 2.0
                            } else {
                                baseline - block.font_size * 0.25 + (a - d) / 2.0
                            };
                            target + style.baseline_raise
                        }
                        _ => baseline - central_shift + if flip_line { 2.0 * style.baseline_raise } else { 0.0 },
                    };
                    self.emit_text(Cow::Owned(text), style, font, *link, *background, x0 + start, end - start, top, word_baseline, height, f.level % 2 == 1);
                    i = j;
                }
                Piece::Replaced { r, width, height: h, margins, .. } => {
                    let style = &r.style;
                    let outer_h = margins[0] + h + margins[2];
                    let own = if central_wm { outer_h / 2.0 + parent_central } else { self.replaced_baseline(r, *h, margins) };
                    let (x, y, w, h) = (x0 + f.x + margins[3], box_top(style, outer_h, own) + margins[0], *width, *h);
                    if style.visible && style.paint_opacity > 0.0 {
                        let bg = if r.kind == ReplacedKind::Placeholder && !style.background_color.is_visible() { Color::rgb(240, 240, 240) } else { style.background_color };
                        self.shadows(style, x, y, w, h);
                        self.background_for(Some(r.node), style, bg, x, y, w, h);
                        let bw = style.border_width;
                        let pad = [0usize, 1, 2, 3].map(|i| style.padding[i].resolve(cw));
                        // Background images (a `<select>`'s own chevron), in its padding box.
                        if style.background.iter().any(|l| !matches!(l.image, slop_style::BgImage::None)) {
                            let area = [x + bw[3], y + bw[0], (w - bw[1] - bw[3]).max(0.0), (h - bw[0] - bw[2]).max(0.0)];
                            let paint = [x, y, w, h];
                            let radii = crate::radii(style, w, h);
                            let edges = [bw, pad];
                            let items = self.background_tiles(&style.background, paint, area, edges, radii, style.paint_opacity);
                            self.items.push(DisplayItem::Backgrounds { paint, area, radii, layers: style.background.clone(), opacity: style.paint_opacity, node: u32::MAX, items, mask: None, edges });
                        }
                        match &r.kind {
                            ReplacedKind::Image | ReplacedKind::Svg => {
                                let (ix, iy) = (x + bw[3] + pad[3], y + bw[0] + pad[0]);
                                let (iw, ih) = (w - bw[1] - bw[3] - pad[1] - pad[3], h - bw[0] - bw[2] - pad[0] - pad[2]);
                                let alpha = (style.paint_opacity * 255.0).round() as u8;
                                if iw > 0.0 && ih > 0.0 {
                                    if r.kind == ReplacedKind::Svg {
                                        self.items.push(DisplayItem::Svg { x: ix, y: iy, w: iw, h: ih, node: r.node, color: rgb(style.color), alpha });
                                    } else {
                                        // Rounded corners clip the image inside the border.
                                        let outer = crate::radii_for(style, w, h);
                                        let inset = bw[0].max(bw[3]) + pad[0].max(pad[3]);
                                        let radii = outer.map(|r| (r - inset).max(0.0));
                                        self.fitted_image(r, style, [ix, iy, iw, ih], radii, alpha);
                                    }
                                }
                            }
                            ReplacedKind::Placeholder => {
                                // Reserve a `DisplayItem::Image` slot for fixed-size `<img>`
                                // placeholders so `ImagesReady` can patch `object-fit` in place
                                // without running a full-document layout. While no decoded image
                                // exists in `images.nodes`, painters skip this item cleanly.
                                if self.doc.element(r.node).is_some_and(|e| e.is_html("img")) {
                                    let (ix, iy) = (x + bw[3] + pad[3], y + bw[0] + pad[0]);
                                    let (iw, ih) = (w - bw[1] - bw[3] - pad[1] - pad[3], h - bw[0] - bw[2] - pad[0] - pad[2]);
                                    if iw > 0.0 && ih > 0.0 {
                                        let alpha = (style.paint_opacity * 255.0).round() as u8;
                                        let outer = crate::radii_for(style, w, h);
                                        let inset = bw[0].max(bw[3]) + pad[0].max(pad[3]);
                                        let radii = outer.map(|r| (r - inset).max(0.0));
                                        self.items.push(DisplayItem::Image {
                                            x: ix,
                                            y: iy,
                                            w: iw,
                                            h: ih,
                                            node: r.node,
                                            alpha,
                                            radii,
                                            full: [ix, iy, iw, ih],
                                        });
                                    }
                                }
                            }
                            ReplacedKind::Picture(url) => {
                                let (ix, iy) = (x + bw[3] + pad[3], y + bw[0] + pad[0]);
                                let (iw, ih) = (w - bw[1] - bw[3] - pad[1] - pad[3], h - bw[0] - bw[2] - pad[0] - pad[2]);
                                if iw > 0.0 && ih > 0.0 {
                                    let alpha = (style.paint_opacity * 255.0).round() as u8;
                                    self.items.push(DisplayItem::Picture { x: ix, y: iy, w: iw, h: ih, url: url.clone(), alpha });
                                }
                            }
                            ReplacedKind::Gauge { fraction, slider } => {
                                let (ix, iw) = (x + bw[3] + pad[3], w - bw[1] - bw[3] - pad[1] - pad[3]);
                                let (iy, ih) = (y + bw[0] + pad[0], h - bw[0] - bw[2] - pad[0] - pad[2]);
                                let a = alpha(style.color, style.paint_opacity);
                                let accent = style.accent.map_or(0x1a73e8, |c| rgb(precompose_accent(c, style.is_dark_scheme())));
                                if *slider {
                                    let track = 4.0f32.min(ih);
                                    let ty = iy + (ih - track) / 2.0;
                                    self.items.push(DisplayItem::RoundRect { x: ix, y: ty, w: iw, h: track, radii: [track / 2.0; 4], corner_shape: [1.0; 4], color: 0xd0d4da, alpha: a, node: None });
                                    self.items.push(DisplayItem::RoundRect { x: ix, y: ty, w: iw * fraction, h: track, radii: [track / 2.0; 4], corner_shape: [1.0; 4], color: accent, alpha: a, node: None });
                                    let d = ih.min(16.0);
                                    let tx = ix + (iw - d) * fraction;
                                    self.items.push(DisplayItem::RoundRect { x: tx, y: iy + (ih - d) / 2.0, w: d, h: d, radii: [d / 2.0; 4], corner_shape: [1.0; 4], color: accent, alpha: a, node: None });
                                } else if !style.background_color.is_visible() {
                                    let r = (ih / 2.0).min(4.0);
                                    self.items.push(DisplayItem::RoundRect { x: ix, y: iy, w: iw, h: ih, radii: [r; 4], corner_shape: [1.0; 4], color: 0xe6e8eb, alpha: a, node: None });
                                    if *fraction > 0.0 {
                                        self.items.push(DisplayItem::RoundRect { x: ix, y: iy, w: iw * fraction, h: ih, radii: [r; 4], corner_shape: [1.0; 4], color: accent, alpha: a, node: None });
                                    }
                                }
                            }
                            ReplacedKind::Swatch(color) => {
                                let (ix, iw) = (x + bw[3] + pad[3], w - bw[1] - bw[3] - pad[1] - pad[3]);
                                let (iy, ih) = (y + bw[0] + pad[0], h - bw[0] - bw[2] - pad[0] - pad[2]);
                                // The swatch sits inside a small margin, outlined in grey.
                                let inset = (ih * 0.15).clamp(1.0, 4.0);
                                let (sx, sy, sw, sh) = (ix + inset, iy + inset, iw - 2.0 * inset, ih - 2.0 * inset);
                                if sw > 0.0 && sh > 0.0 {
                                    let a = alpha(style.color, style.paint_opacity);
                                    self.items.push(DisplayItem::RoundRect { x: sx, y: sy, w: sw, h: sh, radii: [0.0; 4], corner_shape: [1.0; 4], color: *color, alpha: a, node: None });
                                    let grey = (0x767676, a);
                                    self.items.push(DisplayItem::Border { x: sx, y: sy, w: sw, h: sh, widths: [1.0; 4], colors: [grey; 4], radii: [0.0; 4], corner_shape: [1.0; 4], node: None });
                                }
                            }
                            ReplacedKind::ListBox(rows) => {
                                let font = self.font(style);
                                let bold = self.fonts.key(&style.font_family, true, style.italic);
                                let size = style.font_size;
                                let m = self.fonts.get(font).font().v_metrics(size);
                                // Rows as tall as the box was sized for (`size` rows).
                                let row_h = (size * 1.2).max(1.0);
                                let (ix, iw) = (x + bw[3], w - bw[1] - bw[3]);
                                let mut ry = y + bw[0] + pad[0];
                                for row in rows {
                                    if ry + row_h > y + h - bw[2] + 0.5 {
                                        break;
                                    }
                                    if row.selected {
                                        let a = alpha(style.color, style.paint_opacity);
                                        self.items.push(DisplayItem::RoundRect { x: ix, y: ry, w: iw, h: row_h, radii: [0.0; 4], corner_shape: [1.0; 4], color: 0xcecece, alpha: a, node: None });
                                    }
                                    if !row.text.trim().is_empty() {
                                        let faint = if row.disabled { 0.45 } else { 1.0 };
                                        let baseline = ry + (row_h + m.ascent - m.descent) / 2.0;
                                        let font = if row.group { bold } else { font };
                                        self.items.push(DisplayItem::Text { x: x + bw[3] + pad[3] + 2.0, baseline, text: row.text.clone(), font, size, color: rgb(style.color), alpha: alpha(style.color, style.paint_opacity * faint) });
                                    }
                                    ry += row_h;
                                }
                            }
                            ReplacedKind::Control { label, hint, check, focused, multiline, placeholder, arrow } => {
                                let font = self.font(style);
                                let size = style.font_size;
                                let m = self.v_metrics(font, size);
                                let text_x = x + bw[3] + pad[3] + 2.0;
                                // A styled `::placeholder` sets its own colour and opacity.
                                let (text_color, faint) = match (hint, placeholder) {
                                    (true, Some((c, o))) => (*c, *o),
                                    (true, None) => (style.color, 0.45),
                                    _ => (style.color, 0.85),
                                };
                                let line_h = m.ascent + m.descent;
                                let first_baseline = if *multiline { y + bw[0] + pad[0] + m.ascent + 1.0 } else { y + (h + m.ascent - m.descent) / 2.0 };
                                let mut caret = (text_x, first_baseline);
                                // Form controls clip their interior text, placeholder, arrow and caret
                                // to their padding box (so visually-hidden 1×1 inputs do not bleed text).
                                let clip_x = x + bw[3];
                                let clip_y = y + bw[0];
                                let clip_w = (w - bw[3] - bw[1]).max(0.0);
                                let clip_h = (h - bw[0] - bw[2]).max(0.0);
                                if clip_w > 0.0 && clip_h > 0.0 {
                                    let outer_radii = crate::radii_for(style, w, h);
                                    let clip_radii = [
                                        (outer_radii[0] - bw[0].max(bw[3])).max(0.0),
                                        (outer_radii[1] - bw[0].max(bw[1])).max(0.0),
                                        (outer_radii[2] - bw[2].max(bw[1])).max(0.0),
                                        (outer_radii[3] - bw[2].max(bw[3])).max(0.0),
                                    ];
                                    self.items.push(DisplayItem::PushClip { x: clip_x, y: clip_y, w: clip_w, h: clip_h, radii: clip_radii, corner_shape: [1.0; 4], positioned: false });
                                    if let Some(label) = label {
                                        let lines: Vec<&str> = if *multiline { label.split('\n').collect() } else { vec![label.as_str()] };
                                        let ta_scroll_y = if *multiline && !*hint {
                                            let content_h = pad[0] + pad[2] + 2.0 + lines.len() as f32 * line_h;
                                            let reach_y = (content_h - clip_h).max(0.0);
                                            if reach_y > 0.5 {
                                                let max = crate::ScrollOffset::new(0.0, reach_y);
                                                self.scrollers.insert(r.node, max);
                                                self.overflow_y.insert(r.node, reach_y);
                                                let at = self.scroll.get(&r.node).copied().unwrap_or_default().clamp(max);
                                                if at.y > 0.0 {
                                                    self.baked_scroll.insert(r.node, at);
                                                }
                                                at.y
                                            } else {
                                                0.0
                                            }
                                        } else {
                                            0.0
                                        };
                                        let avail_w = (w - bw[3] - bw[1] - pad[3] - pad[1] - 4.0).max(0.0);
                                        let ctrl_marker = if !*focused && style.ellipsis && check.is_none() {
                                            let raw = match &style.text_overflow.1 {
                                                slop_style::TextOverflowValue::String(s) => s.as_ref(),
                                                slop_style::TextOverflowValue::Ellipsis => "…",
                                                slop_style::TextOverflowValue::Clip => style.ellipsis_text.as_deref().unwrap_or("…"),
                                            };
                                            Some(normalize_ellipsis_marker(raw))
                                        } else {
                                            None
                                        };
                                        for (i, line) in lines.iter().enumerate() {
                                            let baseline = first_baseline + i as f32 * line_h - ta_scroll_y;
                                            if baseline + m.descent < clip_y {
                                                continue;
                                            }
                                            if baseline - m.ascent > y + h {
                                                break;
                                            }
                                            if !line.is_empty() && faint > 0.0 && text_color.is_visible() {
                                                let drawn = if let Some(ref marker) = ctrl_marker
                                                    && self.measure(font, line, size) > avail_w
                                                {
                                                    let mw = if marker.is_empty() { 0.0 } else { self.measure(font, marker, size) };
                                                    let mut kept = String::new();
                                                    let mut used = 0.0f32;
                                                    for c in line.chars() {
                                                        let cw = self.advance(font, c, size);
                                                        if used + cw + mw > avail_w && !kept.is_empty() {
                                                            break;
                                                        }
                                                        kept.push(c);
                                                        used += cw;
                                                    }
                                                    kept.push_str(marker);
                                                    kept
                                                } else {
                                                    line.to_string()
                                                };
                                                self.items.push(DisplayItem::Text { x: text_x, baseline, text: drawn, font, size, color: rgb(text_color), alpha: alpha(text_color, style.paint_opacity * faint) });
                                            }
                                            if !*hint {
                                                caret = (text_x + self.measure(font, line, size), baseline);
                                            }
                                        }
                                    }
                                    // The drop-down arrow sits at the right edge, inside the box.
                                    if *arrow && style.color.is_visible() {
                                        let right = x + w - bw[1] - pad[1] - 2.0 - self.measure(font, "▾", size);
                                        self.items.push(DisplayItem::Text { x: right.max(text_x), baseline: first_baseline, text: "▾".into(), font, size, color: rgb(style.color), alpha: alpha(style.color, style.paint_opacity * 0.85) });
                                    }
                                    if let Some(true) = check {
                                        let inset = (w.min(h) * 0.25).max(2.0);
                                        let acc = style.accent.map_or(style.color, |c| precompose_accent(c, style.is_dark_scheme()));
                                        self.push_rect(x + inset, y + inset, w - 2.0 * inset, h - 2.0 * inset, acc, style.paint_opacity);
                                    }
                                    if *focused {
                                        self.push_rect(caret.0, caret.1 - m.ascent, 1.0, line_h, style.color, 1.0);
                                    }
                                    self.items.push(DisplayItem::PopClip);
                                }
                                if *focused && !style.outline_none && style.outline.is_none() {
                                    let ring = Color::rgb(26, 115, 232);
                                    let radii = crate::radii_for(style, w, h).map(|r| if r > 0.0 { r + 1.0 } else { 0.0 });
                                    self.items.push(DisplayItem::Border { x: x - 1.0, y: y - 1.0, w: w + 2.0, h: h + 2.0, widths: [2.0; 4], colors: [(rgb(ring), 255); 4], radii, corner_shape: [1.0; 4], node: None });
                                }
                            }
                            _ => {}
                        }
                        self.borders_for(Some(r.node), style, x, y, w, h);
                        // Outlines (`input:invalid { outline: ... }`, focus styles).
                        self.outline(style, x, y, w, h);
                        // A video's text track cues, over its picture.
                        if let Some(overlay) = self.overlays.get(&r.node) {
                            let pad = [0usize, 1, 2, 3].map(|i| style.padding[i].resolve(cw));
                            let bw = style.border_width;
                            let (ix, iy) = (x + bw[3] + pad[3], y + bw[0] + pad[0]);
                            let (iw, ih) = (w - bw[1] - bw[3] - pad[1] - pad[3], h - bw[0] - bw[2] - pad[0] - pad[2]);
                            // The video's rendering area (WebVTT 7.1): where the
                            // picture is, letterboxed in the box.
                            let area = match r.intrinsic.filter(|n| n.0 > 0.0 && n.1 > 0.0) {
                                Some((nw, nh)) if style.object_fit != ObjectFit::Fill => {
                                    let k = (iw / nw).min(ih / nh);
                                    let (dw, dh) = (nw * k, nh * k);
                                    [ix + (iw - dw) / 2.0, iy + (ih - dh) / 2.0, dw, dh]
                                }
                                _ => [ix, iy, iw, ih],
                            };
                            if area[2] > 0.0 && area[3] > 0.0 {
                                let place = Place { x: area[0], y: area[1], cw: area[2], ch: Some(area[3]), forced_width: Some(area[2]), forced_height: Some(area[3]), bfc: true, ..Place::default() };
                                self.layout_block(overlay, place);
                            }
                        }
                        // SVG `<foreignObject>` HTML subtrees laid out over the `<svg>` box (SVG 2 §14.4).
                        if r.kind == ReplacedKind::Svg
                            && let Some(fos) = self.foreign_objects.get(&r.node)
                        {
                            let pad = [0usize, 1, 2, 3].map(|i| style.padding[i].resolve(cw));
                            let bw = style.border_width;
                            let (ix, iy) = (x + bw[3] + pad[3], y + bw[0] + pad[0]);
                            let (iw, ih) = (w - bw[1] - bw[3] - pad[1] - pad[3], h - bw[0] - bw[2] - pad[0] - pad[2]);
                            if iw > 0.0 && ih > 0.0 {
                                let (ox, oy, sx, sy) = self.doc.element(r.node)
                                    .and_then(|e| e.attr("viewBox"))
                                    .and_then(|vb| {
                                        let nums: Vec<f32> = vb.split(|c: char| c.is_ascii_whitespace() || c == ',')
                                            .filter(|s| !s.is_empty())
                                            .filter_map(|s| s.parse::<f32>().ok())
                                            .collect();
                                        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                                            Some((nums[0], nums[1], iw / nums[2], ih / nums[3]))
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or((0.0, 0.0, 1.0, 1.0));
                                for fo in fos {
                                    let fx = ix + (fo.x - ox) * sx;
                                    let fy = iy + (fo.y - oy) * sy;
                                    let fw = fo.width * sx;
                                    let fh = fo.height * sy;
                                    if fw > 0.0 && fh > 0.0 {
                                        let place = Place {
                                            x: fx,
                                            y: fy,
                                            cw: fw,
                                            ch: Some(fh),
                                            forced_width: Some(fw),
                                            forced_height: Some(fh),
                                            bfc: true,
                                            ..Place::default()
                                        };
                                        self.layout_block(&fo.block, place);
                                    }
                                }
                            }
                        }
                    }
                    // Hidden content is not hit (CSS 2.1, 11.2), nor content with
                    // `pointer-events: none` (both keep their box for geometry);
                    // transparent content is hit.
                    if style.visible {
                        if let Some(node) = r.link.filter(|_| style.pointer_events && !style.inert) {
                            self.push_link(x, y.min(top), w, h.max(height), node);
                        }
                    }
                    // Controls are hit-tested like boxes, so clicks can find them.
                    // (A picture in generated content is no element of its own.)
                    if !matches!(r.kind, ReplacedKind::Picture(_)) {
                        self.push_box(x, y, w, h, r.node, style.visible && style.pointer_events && !style.inert);
                    }
                    i += 1;
                }
                Piece::Box { b, .. } => {
                    if let Some(laid) = &f.laid {
                        let y = box_top(&b.style, laid.height, laid.baseline);
                        self.translate(laid.start, laid.end, x0 + f.x - laid.x, y - laid.y);
                    }
                    i += 1;
                }
                Piece::Open(id, ..) => {
                    if self.measuring == 0 && !sticky_spans.is_empty() {
                        let base = if *id != u32::MAX - 1 && id & crate::boxes::CONTINUED != 0 { id & !crate::boxes::CONTINUED } else { *id };
                        if let Some(&(_, rect, insets)) = sticky_spans.iter().find(|s| s.0 == base) {
                            let sm = self.mark();
                            self.items.push(DisplayItem::PushSticky {
                                box_rect: rect,
                                cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                                top: insets.0,
                                bottom: insets.1,
                                left: insets.2,
                                right: insets.3,
                                rtl: false,
                            });
                            let pi = self.items.len() - 1;
                            self.stickies.push((pi, self.depth, [0.0; 4]));
                            active_sticky.push((base, pi, sm));
                        }
                    }
                    i += 1;
                }
                Piece::Close(id) => {
                    if !active_sticky.is_empty() {
                        let base = if *id != u32::MAX - 1 && id & crate::boxes::CONTINUED != 0 { id & !crate::boxes::CONTINUED } else { *id };
                        if let Some(pos) = active_sticky.iter().rposition(|a| a.0 == base) {
                            while active_sticky.len() > pos {
                                if let Some((_, pi, sm)) = active_sticky.pop() {
                                    self.items.push(DisplayItem::PopSticky);
                                    let pop_idx = self.items.len() - 1;
                                    self.sticky_areas.push(crate::StickyRecord {
                                        node: None,
                                        item_start: sm.items,
                                        push_idx: pi,
                                        pop_idx,
                                        links: sm.links..self.links.len(),
                                        boxes: sm.boxes..self.boxes.len(),
                                    });
                                }
                            }
                        }
                    }
                    i += 1;
                }
                _ => i += 1,
            }
            if let Some((dx, dy)) = shift {
                let end = self.mark();
                self.translate(mark, end, dx, dy);
            }
        }
        while let Some((_, pi, sm)) = active_sticky.pop() {
            self.items.push(DisplayItem::PopSticky);
            let pop_idx = self.items.len() - 1;
            self.sticky_areas.push(crate::StickyRecord {
                node: None,
                item_start: sm.items,
                push_idx: pi,
                pop_idx,
                links: sm.links..self.links.len(),
                boxes: sm.boxes..self.boxes.len(),
            });
        }
    }

    /// An image placed in its content box per `object-fit`, `object-position`, and `object-view-box`.
    fn fitted_image(&mut self, r: &Replaced, style: &ComputedStyle, content: [f32; 4], radii: [f32; 4], alpha: u8) {
        let natural = r.intrinsic.filter(|n| n.0 > 0.0 && n.1 > 0.0);
        if let Some(([vx0, vy0, vw, vh], radii, full)) =
            compute_fitted_image_geometry(style, content, radii, natural, r.ratio_only)
        {
            self.items.push(DisplayItem::Image { x: vx0, y: vy0, w: vw, h: vh, node: r.node, alpha, radii, full });
        }
    }
}

pub(crate) fn compute_fitted_image_geometry(
    style: &ComputedStyle,
    content: [f32; 4],
    radii: [f32; 4],
    natural: Option<(f32, f32)>,
    ratio_only: Option<f32>,
) -> Option<([f32; 4], [f32; 4], [f32; 4])> {
    let [ix, iy, iw, ih] = content;
    let z = if style.effective_zoom > 0.0 { style.effective_zoom } else { 1.0 };
    let view_box = natural.and_then(|(nw, nh)| style.object_view_box.resolve(nw, nh));
    let effective = match (view_box, natural) {
        (Some([_, _, vw, vh]), _) => Some((vw, vh)),
        (None, nat) => nat,
    };
    let (dw, dh) = match (style.object_fit, effective) {
        (ObjectFit::Fill, _) => (iw, ih),
        (fit, Some((ew, eh))) => {
            let (ew, eh) = (ew * z, eh * z);
            let (sx, sy) = (iw / ew, ih / eh);
            let k = match fit {
                ObjectFit::Cover => sx.max(sy),
                ObjectFit::Contain => sx.min(sy),
                ObjectFit::None => 1.0,
                ObjectFit::CoverScaleDown => sx.max(sy).min(1.0),
                _ => sx.min(sy).min(1.0),
            };
            (ew * k, eh * k)
        }
        (fit, None) => match ratio_only.filter(|q| *q > 0.0) {
            Some(ratio) if ih > 0.0 => match fit {
                ObjectFit::Cover | ObjectFit::CoverScaleDown => {
                    if iw / ih > ratio { (iw, iw / ratio) } else { (ih * ratio, ih) }
                }
                _ => {
                    if iw / ih > ratio { (ih * ratio, ih) } else { (iw, iw / ratio) }
                }
            },
            _ => (iw, ih),
        },
    };
    let x = ix + style.object_position[0].resolve(iw - dw);
    let y = iy + style.object_position[1].resolve(ih - dh);
    let (full, vx0, vy0, vx1, vy1) = match (view_box, natural) {
        (Some([vx, vy, vw, vh]), Some((nw, nh))) => {
            let scale_x = dw / vw;
            let scale_y = dh / vh;
            let fx = x - vx * scale_x;
            let fy = y - vy * scale_y;
            let fw = nw * scale_x;
            let fh = nh * scale_y;
            let x0 = ix.max(fx);
            let y0 = iy.max(fy);
            let x1 = (ix + iw).min(fx + fw);
            let y1 = (iy + ih).min(fy + fh);
            ([fx, fy, fw, fh], x0, y0, x1, y1)
        }
        _ => {
            let x0 = x.max(ix);
            let y0 = y.max(iy);
            let x1 = (x + dw).min(ix + iw);
            let y1 = (y + dh).min(iy + ih);
            ([x, y, dw, dh], x0, y0, x1, y1)
        }
    };
    if vx1 <= vx0 || vy1 <= vy0 {
        return None;
    }
    let fills = (vx1 - vx0 - iw).abs() < 0.5 && (vy1 - vy0 - ih).abs() < 0.5;
    let radii = if fills { radii } else { [0.0; 4] };
    Some(([vx0, vy0, vx1 - vx0, vy1 - vy0], radii, full))
}

impl<'b> Engine<'_, 'b> {

    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &mut self,
        mut text: Cow<'_, str>,
        style: &ComputedStyle,
        font: FontKey,
        link: Option<NodeId>,
        background: Option<Color>,
        x: f32,
        w: f32,
        top: f32,
        baseline: f32,
        line_height: f32,
        rtl: bool,
    ) {
        let size = style.font_size;
        if style.visible {
            let m = self.v_metrics(font, size);
            let line_baseline = baseline;
            let baseline = baseline - style.baseline_raise;
            if let Some(bg) = background {
                self.push_rect(x, baseline - m.ascent, w, m.ascent + m.descent, bg, style.paint_opacity);
            }
            let trimmed_len = text.trim_end().len();
            let needs_emphasis = !matches!(style.emphasis_style, slop_style::TextEmphasisStyle::None) && trimmed_len > 0 && size > 0.0;
            let (color, a) = (rgb(style.color), alpha(style.color, style.paint_opacity));
            let first_text = self.items.len();
            if trimmed_len > 0 && size > 0.0 {
                let trimmed: &str = &text[..trimmed_len];
                let letter_spacing = effective_letter_spacing(style);
                let word_spacing = effective_word_spacing(style);
                let vert_typo = is_vertical_typographic(style.writing_mode);
                if vert_typo && style.text_combine_upright {
                    // CSS Writing Modes 3 §9.1: horizontal atomic inline of width 1em,
                    // compressing horizontally via scaleX if wider than 1em.
                    let nat_w = self.measure_word_text_styled(font, trimmed, style);
                    let scale_x = if nat_w > size && nat_w > 0.0 { size / nat_w } else { 1.0 };
                    let cx = x + w / 2.0;
                    let cy = top + line_height / 2.0;
                    let matrix = upright_counter_matrix(style.writing_mode, scale_x);
                    self.items.push(DisplayItem::PushTransform(Box::new(crate::Transform {
                        node: None,
                        owner: None,
                        bounds: [x, top, w, line_height],
                        origin: [cx, cy],
                        matrix,
                        matrix3d: None,
                        translate: [0.0, 0.0],
                        opacity: None,
                        filter: None,
                        blur: 0.0,
                        shadow: None,
                        blend_mode: slop_style::BlendMode::Normal,
                        clip_polygon: None,
                        mask: None,
                        preserve_3d: false,
                        backface_hidden: false,
                        parent_persp: None,
                    })));
                    self.items.push(DisplayItem::Text {
                        x: cx - nat_w / 2.0,
                        baseline: cy + (m.ascent - m.descent) / 2.0,
                        text: trimmed.to_string(),
                        font,
                        size,
                        color,
                        alpha: a,
                    });
                    self.items.push(DisplayItem::PopTransform);
                } else if vert_typo
                    && style.text_orientation != slop_style::TextOrientation::Sideways
                    && (style.text_orientation == slop_style::TextOrientation::Upright || trimmed.chars().any(is_utr50_upright))
                {
                    // CSS Writing Modes 3 §5.1: upright glyphs are counter-rotated
                    // into physical upright orientation; sideways glyphs in `mixed`
                    // remain rotated with the vertical line.
                    let mut clusters: Vec<String> = Vec::new();
                    for c in trimmed.chars() {
                        if is_zero_width_format(c) {
                            continue;
                        }
                        if is_combining_mark(c) {
                            if let Some(last) = clusters.last_mut() {
                                last.push(c);
                                continue;
                            }
                        }
                        clusters.push(c.to_string());
                    }
                    let upright_matrix = upright_counter_matrix(style.writing_mode, 1.0);
                    let cy = top + line_height / 2.0;
                    let mut pen = x;
                    for cl in clusters {
                        let first_c = cl.chars().next().unwrap();
                        let is_ws = first_c == ' ' || first_c == '\u{a0}';
                        let has_marks = cl.chars().nth(1).is_some();
                        let extra = if is_ws { word_spacing } else { 0.0 };
                        if is_vertical_upright(first_c, style.text_orientation) {
                            let cell_w = size;
                            if !is_ws || has_marks {
                                let cx = pen + cell_w / 2.0;
                                let gw = self.measure(font, &cl, size);
                                self.items.push(DisplayItem::PushTransform(Box::new(crate::Transform {
                                    node: None,
                                    owner: None,
                                    bounds: [pen, top, cell_w, line_height],
                                    origin: [cx, cy],
                                    matrix: upright_matrix,
                                    matrix3d: None,
                                    translate: [0.0, 0.0],
                                    opacity: None,
                                    filter: None,
                                    blur: 0.0,
                                    shadow: None,
                                    blend_mode: slop_style::BlendMode::Normal,
                                    clip_polygon: None,
                                    mask: None,
                                    preserve_3d: false,
                                    backface_hidden: false,
                                    parent_persp: None,
                                })));
                                self.items.push(DisplayItem::Text {
                                    x: cx - gw / 2.0,
                                    baseline: cy + (m.ascent - m.descent) / 2.0,
                                    text: cl,
                                    font,
                                    size,
                                    color,
                                    alpha: a,
                                });
                                self.items.push(DisplayItem::PopTransform);
                            }
                            pen += cell_w + letter_spacing + extra;
                        } else {
                            let cl_w = if has_marks { self.measure(font, &cl, size) } else { self.advance(font, first_c, size) };
                            if !is_ws || has_marks {
                                let draw_x = if rtl && is_ws && has_marks { pen + extra } else { pen };
                                self.items.push(DisplayItem::Text { x: draw_x, baseline, text: cl, font, size, color, alpha: a });
                            }
                            pen += cl_w + letter_spacing + extra;
                        }
                    }
                } else if letter_spacing == 0.0 && word_spacing == 0.0 {
                    let emoji_mode = style.extra_computed_value("font-variant-emoji").unwrap_or("normal");
                    let trimmed_cow = crate::measure::apply_font_variant_emoji(trimmed, emoji_mode);
                    let plain_ascii_or_no_zw = {
                        let s = trimmed_cow.as_ref();
                        s.bytes().all(|b| b < 0x80) || !s.chars().any(is_zero_width_format)
                    };
                    if plain_ascii_or_no_zw {
                        let owned_emoji = match trimmed_cow {
                            Cow::Owned(s) => Some(s),
                            Cow::Borrowed(_) => None,
                        };
                        let out_text = if let Some(s) = owned_emoji {
                            s
                        } else if !needs_emphasis {
                            match std::mem::replace(&mut text, Cow::Borrowed("")) {
                                Cow::Owned(mut s) => {
                                    s.truncate(trimmed_len);
                                    s
                                }
                                Cow::Borrowed(b) => b[..trimmed_len].to_string(),
                            }
                        } else {
                            text[..trimmed_len].to_string()
                        };
                        self.items.push(DisplayItem::Text { x, baseline, text: out_text, font, size, color, alpha: a });
                    } else {
                        let filtered: String = trimmed_cow.chars().filter(|&c| !is_zero_width_format(c)).collect();
                        if !filtered.is_empty() {
                            self.items.push(DisplayItem::Text { x, baseline, text: filtered, font, size, color, alpha: a });
                        }
                    }
                } else if trimmed.is_ascii() && letter_spacing != 0.0 {
                    // Fast path for ASCII letter-spacing: skip Vec<String> cluster grouping and
                    // combining-mark/ZWJ checks.
                    let mut pen = x;
                    self.items.reserve(trimmed.len());
                    for b in trimmed.bytes() {
                        let c = b as char;
                        let is_ws = b == b' ';
                        let extra = if is_ws { word_spacing } else { 0.0 };
                        let cl_w = self.advance(font, c, size);
                        if !is_ws {
                            let mut s = String::with_capacity(1);
                            s.push(c);
                            self.items.push(DisplayItem::Text { x: pen, baseline, text: s, font, size, color, alpha: a });
                        }
                        pen += cl_w + letter_spacing + extra;
                    }
                } else {
                    // Group into typographic character units (base + combining
                    // marks) while skipping default-ignorable format chars so
                    // letter-spacing and word-spacing never split a mark from
                    // its base (CSS Text 3 §8.1-8.2).
                    let mut clusters: Vec<String> = Vec::new();
                    for c in trimmed.chars() {
                        if is_zero_width_format(c) {
                            continue;
                        }
                        if is_combining_mark(c) {
                            if let Some(last) = clusters.last_mut() {
                                last.push(c);
                                continue;
                            }
                        }
                        clusters.push(c.to_string());
                    }
                    if letter_spacing == 0.0 {
                        // Word spacing: each word where the spaces before it put it.
                        let mut pen = x;
                        let mut word = String::new();
                        let mut word_x = x;
                        for cl in clusters {
                            let first_c = cl.chars().next().unwrap();
                            if first_c == ' ' || first_c == '\u{a0}' {
                                if !word.is_empty() {
                                    self.items.push(DisplayItem::Text { x: word_x, baseline, text: std::mem::take(&mut word), font, size, color, alpha: a });
                                }
                                let has_marks = cl.chars().nth(1).is_some();
                                let cl_w = if has_marks { self.measure(font, &cl, size) } else { self.advance(font, first_c, size) };
                                if has_marks {
                                    let draw_x = if rtl { pen + word_spacing } else { pen };
                                    self.items.push(DisplayItem::Text { x: draw_x, baseline, text: cl, font, size, color, alpha: a });
                                }
                                pen += cl_w + word_spacing;
                                word_x = pen;
                            } else {
                                if word.is_empty() {
                                    word_x = pen;
                                }
                                let cl_w = self.measure(font, &cl, size);
                                word.push_str(&cl);
                                pen += cl_w;
                            }
                        }
                        if !word.is_empty() {
                            self.items.push(DisplayItem::Text { x: word_x, baseline, text: word, font, size, color, alpha: a });
                        }
                    } else {
                        // Spaced typographic character units are placed one by one.
                        let mut pen = x;
                        for cl in clusters {
                            let first_c = cl.chars().next().unwrap();
                            let is_ws = first_c == ' ' || first_c == '\u{a0}';
                            let has_marks = cl.chars().nth(1).is_some();
                            let extra = if is_ws { word_spacing } else { 0.0 };
                            let cl_w = if has_marks { self.measure(font, &cl, size) } else { self.advance(font, first_c, size) };
                            if !is_ws || has_marks {
                                let draw_x = if rtl && is_ws && has_marks { pen + extra } else { pen };
                                self.items.push(DisplayItem::Text { x: draw_x, baseline, text: cl, font, size, color, alpha: a });
                            }
                            pen += cl_w + letter_spacing + extra;
                        }
                    }
                }
            }
            // text-shadow: offset copies under the text, the last listed
            // lowest; a blur makes a copy fainter instead of soft.
            if !style.text_shadow.is_empty() {
                let texts: Vec<DisplayItem> = self.items[first_text..].iter().filter(|i| matches!(i, DisplayItem::Text { .. })).cloned().collect();
                let mut shadows = Vec::new();
                for sh in style.text_shadow.iter().rev() {
                    let fade = if sh.blur > 0.0 { 1.0 - (sh.blur / (size * 0.8)).min(0.7) } else { 1.0 };
                    let sa = ((alpha(sh.color, style.paint_opacity) as f32) * fade).round() as u8;
                    if sa == 0 {
                        continue;
                    }
                    for t in &texts {
                        let mut copy = t.clone();
                        if let DisplayItem::Text { x, baseline, color, alpha, .. } = &mut copy {
                            *x += sh.x;
                            *baseline += sh.y;
                            *color = rgb(sh.color);
                            *alpha = sa;
                        }
                        shadows.push(copy);
                    }
                }
                self.items.splice(first_text..first_text, shadows);
            }
            if size > 0.0 {
                if let Some(layers) = &style.ancestor_decorations {
                    for layer in layers.iter() {
                        let dec_size = if layer.font_size > 0.0 { layer.font_size } else { size };
                        self.emit_decoration_layer(
                            x,
                            w,
                            line_baseline - layer.baseline_raise,
                            dec_size,
                            font,
                            style.paint_opacity,
                            layer.underline,
                            layer.overline,
                            layer.line_through,
                            layer.color,
                            layer.style,
                            &layer.thickness,
                            None,
                            layer.underline_offset.as_ref(),
                            None,
                            layer.underline_position,
                            layer.inset.as_ref(),
                        );
                    }
                }
                if style.underline || style.overline || style.line_through {
                    let dec_size = if style.decoration_font_size > 0.0 { style.decoration_font_size } else { size };
                    self.emit_decoration_layer(
                        x,
                        w,
                        line_baseline - style.decoration_baseline_raise,
                        dec_size,
                        font,
                        style.paint_opacity,
                        style.underline,
                        style.overline,
                        style.line_through,
                        style.decoration_color.unwrap_or(style.color),
                        style.decoration_style,
                        &style.decoration_thickness_spec,
                        style.decoration_thickness,
                        style.underline_offset_spec.as_ref(),
                        style.underline_offset,
                        style.underline_position,
                        style.decoration_inset.as_ref(),
                    );
                }
            }
            if needs_emphasis {
                self.emit_emphasis_marks(&text[..trimmed_len], style, font, x, baseline, m, size);
            }
            // Hidden text is not hit (CSS 2.1, 11.2).
            if let Some(node) = link.filter(|_| style.pointer_events && !style.inert) {
                let (ly, lh) = if style.baseline_raise != 0.0 {
                    (baseline - m.ascent, m.ascent + m.descent)
                } else {
                    (top, line_height)
                };
                self.push_link(x, ly, w, lh, node);
            }
        }
    }

    /// Draw one text-decoration layer (ancestor or current element's) across `[x, x + w)`.
    #[allow(clippy::too_many_arguments)]
    fn emit_decoration_layer(
        &mut self,
        x: f32,
        w: f32,
        dec_baseline: f32,
        dec_size: f32,
        font: FontKey,
        opacity: f32,
        underline: bool,
        overline: bool,
        line_through: bool,
        line_color: Color,
        dec_style: u8,
        thickness_spec: &slop_style::DecorationThickness,
        fallback_thickness: Option<f32>,
        underline_offset_spec: Option<&slop_style::Length>,
        fallback_offset: Option<f32>,
        underline_position: slop_style::UnderlinePosition,
        inset: Option<&(slop_style::Length, slop_style::Length)>,
    ) {
        let (start_inset, end_inset) = inset.map_or((0.0, 0.0), |(a, b)| (a.resolve(w), b.resolve(w)));
        let dx = x + start_inset;
        let dw = w - start_inset - end_inset;
        if dw <= 0.0 || dec_size <= 0.0 {
            return;
        }
        let dec_m = self.v_metrics(font, dec_size);
        let (font_ul_pos, font_ul_thick, font_so_pos, font_so_size) = {
            let f = self.fonts.get(font).font();
            (
                f.underline_position(dec_size),
                f.underline_thickness(dec_size),
                f.strikeout_position(dec_size),
                f.strikeout_size(dec_size),
            )
        };
        let default_thick = (dec_size / 15.0).max(1.0);
        let resolve_thickness = |font_metric: Option<f32>| -> f32 {
            match thickness_spec {
                slop_style::DecorationThickness::FromFont => font_metric.unwrap_or(default_thick).max(1.0),
                slop_style::DecorationThickness::Len(l) => {
                    let v = l.resolve(dec_size);
                    if v > 0.0 { v.max(1.0) } else { 0.0 }
                }
                slop_style::DecorationThickness::Auto => fallback_thickness.unwrap_or(default_thick).max(1.0),
            }
        };
        if underline {
            let ul_thick = resolve_thickness(font_ul_thick);
            let offset = match underline_offset_spec {
                Some(l) => Some(l.resolve(dec_size)),
                None => fallback_offset,
            };
            let base_y = match underline_position.vertical {
                1 => font_ul_pos.map(|p| dec_baseline - p).unwrap_or(dec_baseline + (dec_size * 0.1).max(1.0)),
                2 => dec_baseline + dec_m.descent,
                _ => dec_baseline + (dec_size * 0.1).max(1.0),
            };
            self.decoration_line(dx, base_y + offset.unwrap_or(0.0), dw, ul_thick, line_color, opacity, dec_style);
        }
        if overline {
            let over_thick = resolve_thickness(font_ul_thick);
            self.decoration_line(dx, dec_baseline - dec_m.ascent, dw, over_thick, line_color, opacity, dec_style);
        }
        if line_through {
            let strike_thick = resolve_thickness(font_so_size.or(font_ul_thick));
            let strike_y = font_so_pos
                .filter(|&p| p > 0.0 && p < dec_m.ascent)
                .map(|p| dec_baseline - p)
                .unwrap_or(dec_baseline - dec_m.ascent * 0.33);
            self.decoration_line(dx, strike_y, dw, strike_thick, line_color, opacity, dec_style);
        }
    }

    /// One text decoration line: solid, dotted, dashed, double or wavy.
    #[allow(clippy::too_many_arguments)]
    fn decoration_line(&mut self, x: f32, y: f32, w: f32, t: f32, color: Color, opacity: f32, kind: u8) {
        if t <= 0.0 || w <= 0.0 {
            return;
        }
        match kind {
            1 | 2 => {
                let (dash, gap) = if kind == 1 { (t, t) } else { (t * 3.0, t * 2.0) };
                let mut at = x;
                while at < x + w {
                    self.push_rect(at, y, dash.min(x + w - at), t, color, opacity);
                    at += dash + gap;
                }
            }
            3 => {
                self.push_rect(x, y, w, t, color, opacity);
                self.push_rect(x, y + t * 2.0, w, t, color, opacity);
            }
            4 => {
                // Wavy decoration line covering the full [x, x + w) span.
                let amp = (t * 1.5).max(2.0);
                let period = (amp * 4.0).max(6.0);
                let step = (t * 0.75).clamp(1.0, 2.5);
                let mut dx = 0.0f32;
                while dx < w {
                    let seg_w = step.min(w - dx);
                    let phase = ((dx + seg_w * 0.5) / period) * std::f32::consts::TAU;
                    let dy = phase.sin() * amp;
                    self.push_rect(x + dx, y + dy, seg_w.ceil().min(w - dx).max(0.5), t, color, opacity);
                    dx += step;
                }
            }
            _ => self.push_rect(x, y, w, t, color, opacity),
        }
    }

    /// Draw `text-emphasis-*` marks over or under each eligible typographic character unit.
    #[allow(clippy::too_many_arguments)]
    fn emit_emphasis_marks(
        &mut self,
        trimmed: &str,
        style: &ComputedStyle,
        font: FontKey,
        x: f32,
        baseline: f32,
        m: slop_font::VMetrics,
        size: f32,
    ) {
        let mark: String = match &style.emphasis_style {
            slop_style::TextEmphasisStyle::None => return,
            slop_style::TextEmphasisStyle::Shape { filled, shape } => match (filled, shape) {
                (true, slop_style::TextEmphasisShape::Dot) => "\u{2022}",
                (false, slop_style::TextEmphasisShape::Dot) => "\u{25E6}",
                (true, slop_style::TextEmphasisShape::Circle) => "\u{25CF}",
                (false, slop_style::TextEmphasisShape::Circle) => "\u{25CB}",
                (true, slop_style::TextEmphasisShape::DoubleCircle) => "\u{25C9}",
                (false, slop_style::TextEmphasisShape::DoubleCircle) => "\u{25CE}",
                (true, slop_style::TextEmphasisShape::Triangle) => "\u{25B2}",
                (false, slop_style::TextEmphasisShape::Triangle) => "\u{25B3}",
                (true, slop_style::TextEmphasisShape::Sesame) => "\u{FE45}",
                (false, slop_style::TextEmphasisShape::Sesame) => "\u{FE46}",
            }
            .to_string(),
            slop_style::TextEmphasisStyle::Str(s) => {
                let mut cluster = String::new();
                for c in s.chars() {
                    if is_zero_width_format(c) {
                        continue;
                    }
                    if cluster.is_empty() {
                        cluster.push(c);
                    } else if is_combining_mark(c) {
                        cluster.push(c);
                    } else {
                        break;
                    }
                }
                if cluster.is_empty() {
                    return;
                }
                cluster
            }
        };
        let mark_size = size * 0.5;
        let mark_m = self.v_metrics(font, mark_size);
        let mark_w = self.measure(font, &mark, mark_size);
        let under = if style.writing_mode != 0 {
            matches!(
                style.emphasis_position,
                slop_style::TextEmphasisPosition::OverLeft | slop_style::TextEmphasisPosition::UnderLeft
            )
        } else {
            match style.emphasis_position {
                slop_style::TextEmphasisPosition::UnderRight | slop_style::TextEmphasisPosition::UnderLeft => true,
                slop_style::TextEmphasisPosition::Auto => style.zh_lang,
                _ => false,
            }
        };
        let mark_baseline = if under {
            baseline + m.descent + mark_m.ascent
        } else {
            baseline - m.ascent - mark_m.descent
        };
        let em_col = style.emphasis_color.unwrap_or(style.color);
        let (em_rgb, em_alpha) = (rgb(em_col), alpha(em_col, style.paint_opacity));
        let letter_spacing = effective_letter_spacing(style);
        let word_spacing = effective_word_spacing(style);

        let mut clusters: Vec<String> = Vec::new();
        for c in trimmed.chars() {
            if is_zero_width_format(c) {
                continue;
            }
            if is_combining_mark(c) {
                if let Some(last) = clusters.last_mut() {
                    last.push(c);
                    continue;
                }
            }
            clusters.push(c.to_string());
        }
        let mut pen = x;
        for cl in clusters {
            let first_c = cl.chars().next().unwrap();
            let has_marks = cl.chars().nth(1).is_some();
            let extra = if first_c == ' ' || first_c == '\u{a0}' { word_spacing } else { 0.0 };
            let cl_w = if has_marks { self.measure(font, &cl, size) } else { self.advance(font, first_c, size) };
            if !Self::is_emphasis_skipped_char(first_c) {
                let mark_x = pen + (cl_w - mark_w) * 0.5;
                self.items.push(DisplayItem::Text {
                    x: mark_x,
                    baseline: mark_baseline,
                    text: mark.clone(),
                    font,
                    size: mark_size,
                    color: em_rgb,
                    alpha: em_alpha,
                });
            }
            pen += cl_w + letter_spacing + extra;
        }
    }

    /// Characters that do not receive `text-emphasis` marks (CSS Text Decoration 3 §3.1):
    /// separators (`Z*`), controls (`Cc`), format chars (`Cf`), noncharacters (`Cn`),
    /// and punctuation (`P*`) excluding the 16 `Po` exceptions that do receive marks.
    fn is_emphasis_skipped_char(c: char) -> bool {
        // CSS Text Decor 3 §3.1 Po exceptions that DO receive emphasis marks.
        if matches!(
            c,
            '#' | '%' | '\u{2030}' | '\u{2031}' | '&' | '@' | '\u{00A7}' | '\u{00B6}'
                | '\u{204B}' | '\u{203B}' | '\u{203D}' | '\u{2E18}'
                | '\u{2049}' | '\u{2048}' | '\u{203C}' | '\u{2047}'
        ) {
            return false;
        }
        if c.is_whitespace() || c.is_control() || c == '\u{FFFD}' {
            return true;
        }
        // ASCII P* (excluding # % & @ already handled above, and excluding S* symbols $ + < = > ^ ` | ~).
        if matches!(
            c,
            '!' | '"' | '\'' | '(' | ')' | '*' | ',' | '-' | '.' | '/' | ':' | ';' | '?' | '[' | '\\' | ']' | '_' | '{' | '}'
        ) {
            return true;
        }
        let cp = c as u32;
        // Cn noncharacters (U+FDD0..=U+FDEF and U+XXFFFE..=U+XXFFFF).
        if (0xFDD0..=0xFDEF).contains(&cp) || (cp & 0xFFFE) == 0xFFFE {
            return true;
        }
        // Cf format characters and Unicode P* punctuation ranges.
        matches!(
            cp,
            // Cf (Format)
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
                // Latin-1 / Greek / Armenian / Hebrew / Arabic P*
                | 0x00A1
                | 0x00AB
                | 0x00B7
                | 0x00BB
                | 0x00BF
                | 0x037E
                | 0x0387
                | 0x055A..=0x055F
                | 0x0589..=0x058A
                | 0x05BE
                | 0x05C0
                | 0x05C3
                | 0x05C6
                | 0x05F3..=0x05F4
                | 0x0609..=0x060D
                | 0x061B
                | 0x061E..=0x061F
                | 0x066A..=0x066D
                | 0x06D4
                // General Punctuation P* (exceptions already returned false above)
                | 0x2010..=0x2027
                | 0x2032..=0x2043
                | 0x2045..=0x2051
                | 0x2053..=0x205E
                // Supplemental Punctuation P*
                | 0x2E00..=0x2E5D
                // CJK Symbols & Punctuation P*
                | 0x3001..=0x3003
                | 0x3008..=0x3011
                | 0x3014..=0x301F
                | 0x3030
                | 0x303D
                | 0x30A0
                | 0x30FB
                // Vertical Forms, CJK Compatibility & Small Form Variants P*
                | 0xFE10..=0xFE19
                | 0xFE30..=0xFE52
                | 0xFE54..=0xFE61
                | 0xFE63
                | 0xFE68
                | 0xFE6A..=0xFE6B
                // Fullwidth & Halfwidth Forms P*
                | 0xFF01..=0xFF02
                | 0xFF07..=0xFF0A
                | 0xFF0C..=0xFF0F
                | 0xFF1A..=0xFF1B
                | 0xFF1F
                | 0xFF3B..=0xFF3D
                | 0xFF3F
                | 0xFF5B
                | 0xFF5D
                | 0xFF5F..=0xFF65
        )
    }

    /// (min-content, max-content) widths of a run of inline content.
    pub(crate) fn inline_intrinsic(&mut self, items: &'b [Item]) -> (f32, f32) {
        self.inline_intrinsic_for(items, None)
    }

    /// (min-content, max-content) widths of a run of inline content, taking the
    /// containing block's `text-indent` into account when provided.
    pub(crate) fn inline_intrinsic_for(&mut self, items: &'b [Item], block: Option<&ComputedStyle>) -> (f32, f32) {
        let indent = block
            .filter(|b| !b.text_indent.has_percentage())
            .map_or(0.0, |b| b.text_indent.resolve(0.0).max(0.0));
        let indent_hanging = block.is_some_and(|b| b.text_indent_hanging);
        let indent_each_line = block.is_some_and(|b| b.text_indent_each_line);
        // Fast path for plain ASCII text runs (`normal`, `nowrap`, `pre-wrap`,
        // `pre`, including hyphens and `word-break: break-word` / `overflow-wrap:
        // anywhere`): avoids building a temporary `Vec<Piece>` and cloning
        // `Rc<ComputedStyle>`.
        if indent == 0.0
            && items.iter().all(|it| match it {
                Item::Text { text, style, .. } => {
                    effective_letter_spacing(style) == 0.0
                        && effective_word_spacing(style) == 0.0
                        && !is_vertical_typographic(style.writing_mode)
                        && is_fast_ascii_pieces(text, style)
                }
                Item::Open(_, st, _) => effective_letter_spacing(st) == 0.0,
                Item::Close(_) | Item::FirstLine(_) | Item::Abs(_) => true,
                _ => false,
            })
        {
            let mut min = 0.0f32;
            let mut max = 0.0f32;
            let (mut run, mut line) = (0.0f32, 0.0f32);
            let (mut pending, mut pending_glued) = (0.0f32, 0.0f32);
            let mut after_space = true;
            let mut seen_key: Option<(FontKey, u32)> = None;
            let mut seen_ascii = 0u128;
            for it in items {
                let Item::Text { text, style, .. } = it else { continue };
                let ws = style.white_space;
                let wraps = ws.wraps();
                let break_chars = wraps && (style.overflow_wrap == 2 || style.word_break == 3);
                let font = self.font(style);
                let size = style.font_size;
                let plain_style = self.text.is_plain_style(self.fonts, font, style);
                if break_chars {
                    let key = (font, size.to_bits());
                    if seen_key != Some(key) {
                        seen_key = Some(key);
                        seen_ascii = 0;
                    }
                }
                let space_width = self.advance(font, ' ', size);
                let bytes = text.as_bytes();
                let len = bytes.len();
                let mut i = 0;
                if ws.collapses_spaces() {
                    while i < len {
                        let b = bytes[i];
                        if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                            if !after_space {
                                pending += space_width;
                                if wraps {
                                    min = min.max(run);
                                    run = 0.0;
                                    pending_glued = 0.0;
                                } else {
                                    pending_glued += space_width;
                                }
                                after_space = true;
                            }
                            i += 1;
                            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                                i += 1;
                            }
                        } else {
                            let start = i;
                            let mut hyphen_break = false;
                            i += 1;
                            while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                                if wraps && is_dash_break_at(text, bytes, i, style) {
                                    hyphen_break = true;
                                    break;
                                }
                                i += 1;
                            }
                            let word = &text[start..i];
                            let w = if plain_style { self.measure(font, word, size) } else { self.measure_styled(font, word, style) };
                            line += pending + w;
                            run += pending_glued;
                            pending = 0.0;
                            pending_glued = 0.0;
                            if break_chars {
                                min = min.max(run);
                                if word.is_ascii() {
                                    if word.len() == 1 {
                                        let cb = bytes[start];
                                        seen_ascii |= 1u128 << cb;
                                        min = min.max(w);
                                    } else {
                                        for &cb in &bytes[start..i] {
                                            let bit = 1u128 << cb;
                                            if (seen_ascii & bit) == 0 {
                                                seen_ascii |= bit;
                                                let cw_u = self.advance(font, cb as char, size);
                                                min = min.max(cw_u);
                                            }
                                        }
                                    }
                                } else {
                                    for ch in word.chars() {
                                        let cw_u = self.advance(font, ch, size);
                                        min = min.max(cw_u);
                                    }
                                }
                                run = 0.0;
                            } else {
                                run += w;
                                if hyphen_break {
                                    min = min.max(run);
                                    run = 0.0;
                                }
                            }
                            after_space = false;
                        }
                    }
                } else {
                    while i < len {
                        let b = bytes[i];
                        if b == b'\n' {
                            pending = 0.0;
                            pending_glued = 0.0;
                            min = min.max(run);
                            max = max.max(line);
                            run = 0.0;
                            line = 0.0;
                            after_space = true;
                            i += 1;
                        } else if b == b' ' {
                            line += space_width;
                            if wraps {
                                min = min.max(run);
                                run = 0.0;
                            } else {
                                run += space_width;
                            }
                            i += 1;
                        } else {
                            let start = i;
                            let mut hyphen_break = false;
                            i += 1;
                            while i < len && bytes[i] != b' ' && bytes[i] != b'\n' {
                                if wraps && is_dash_break_at(text, bytes, i, style) {
                                    hyphen_break = true;
                                    break;
                                }
                                i += 1;
                            }
                            let word = &text[start..i];
                            let w = if plain_style { self.measure(font, word, size) } else { self.measure_styled(font, word, style) };
                            line += pending + w;
                            run += pending_glued;
                            pending = 0.0;
                            pending_glued = 0.0;
                            if break_chars {
                                min = min.max(run);
                                if word.is_ascii() {
                                    if word.len() == 1 {
                                        let cb = bytes[start];
                                        seen_ascii |= 1u128 << cb;
                                        min = min.max(w);
                                    } else {
                                        for &cb in &bytes[start..i] {
                                            let bit = 1u128 << cb;
                                            if (seen_ascii & bit) == 0 {
                                                seen_ascii |= bit;
                                                let cw_u = self.advance(font, cb as char, size);
                                                min = min.max(cw_u);
                                            }
                                        }
                                    }
                                } else {
                                    for ch in word.chars() {
                                        let cw_u = self.advance(font, ch, size);
                                        min = min.max(cw_u);
                                    }
                                }
                                run = 0.0;
                            } else {
                                run += w;
                                if hyphen_break {
                                    min = min.max(run);
                                    run = 0.0;
                                }
                            }
                            after_space = false;
                        }
                    }
                }
            }
            return (min.max(run), max.max(line));
        }
        let pieces = self.pieces(items, None);
        // Infer block-level `letter-spacing` from any top-level text piece.
        let mut block_ls = 0.0f32;
        {
            let mut depth = 0usize;
            for p in &pieces {
                match p {
                    Piece::Open(..) => depth += 1,
                    Piece::Close(_) => depth = depth.saturating_sub(1),
                    Piece::Word { style, .. } | Piece::Space { style, .. } if depth == 0 => {
                        block_ls = effective_letter_spacing(style);
                        break;
                    }
                    _ => {}
                }
            }
        }
        let has_any_content = pieces.iter().any(|p| !matches!(p, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::Abs(_) | Piece::AbsInline(..)));
        let init_indent = if has_any_content && !indent_hanging { indent } else { 0.0 };
        let soft_wrap_indent = if indent_hanging { indent } else { 0.0 };
        let forced_break_indent = if indent_hanging {
            if indent_each_line { 0.0 } else { indent }
        } else if indent_each_line {
            indent
        } else {
            0.0
        };
        let (mut min, mut max) = (0.0f32, 0.0f32);
        let (mut run, mut line) = (init_indent, init_indent);
        let mut floats = 0.0f32;
        // Collapsible spaces not yet followed by content: (width, of them
        // glued to the run). Removed at the end of a line (CSS Text 3 §4.1.2).
        let (mut pending, mut pending_glued) = (0.0f32, 0.0f32);
        let mut ls_stack: Vec<(u32, f32)> = Vec::new();
        let mut has_prev_char = false;
        let mut min_depth = 0usize;
        let mut pending_has_char = false;
        let mut pending_ls = 0.0f32;
        let mut first_content_seen = false;
        for p in &pieces {
            if matches!(p, Piece::Word { .. } | Piece::Gap(_) | Piece::Replaced { .. } | Piece::Box { .. }) {
                if pending_has_char && has_prev_char {
                    line += pending_ls;
                    if pending_glued > 0.0 {
                        run += pending_ls;
                    }
                }
                line += pending;
                run += pending_glued;
                if pending_has_char {
                    has_prev_char = true;
                    min_depth = ls_stack.len();
                }
                (pending, pending_glued, pending_has_char, pending_ls) = (0.0, 0.0, false, 0.0);
            }
            match p {
                Piece::Open(id, style, _) => {
                    ls_stack.push((id & !crate::boxes::CONTINUED, effective_letter_spacing(style)));
                }
                Piece::Close(id) => {
                    let base = id & !crate::boxes::CONTINUED;
                    if let Some(pos) = ls_stack.iter().rposition(|&(s, _)| s == base) {
                        ls_stack.truncate(pos);
                    }
                    min_depth = min_depth.min(ls_stack.len());
                }
                Piece::Word { text, style, font, width, .. } => {
                    let mut w = *width;
                    let was_first = !first_content_seen;
                    if !first_content_seen {
                        first_content_seen = true;
                        if style.hanging_punctuation & 1 != 0 {
                            if let Some(first_c) = text.chars().next().filter(|&c| is_hanging_first(c)) {
                                w -= self.advance(*font, first_c, style.font_size);
                            }
                        }
                    }
                    let is_ch = piece_has_chars(p);
                    let ls = if is_ch && has_prev_char {
                        if min_depth > 0 { ls_stack[min_depth - 1].1 } else { block_ls }
                    } else {
                        0.0
                    };
                    if style.white_space.wraps() && (style.overflow_wrap == 2 || style.word_break == 3) {
                        // CSS Text 3 §5.5: `overflow-wrap: anywhere` and `word-break: break-word`
                        // introduce soft wrap opportunities around every typographic character unit
                        // that ARE considered for min-content intrinsic sizing.
                        let mut first_u = true;
                        let mut start = 0usize;
                        let mut it = text.char_indices().peekable();
                        while let Some((ci, c)) = it.next() {
                            if ci == start {
                                let mut end = ci + c.len_utf8();
                                while let Some(&(ni, nc)) = it.peek() {
                                    if is_combining_mark(nc) || is_zero_width_format(nc) {
                                        end = ni + nc.len_utf8();
                                        it.next();
                                    } else {
                                        break;
                                    }
                                }
                                let cluster = &text[start..end];
                                let cw_u = if end == ci + c.len_utf8()
                                    && !is_vertical_typographic(style.writing_mode)
                                    && !is_zero_width_format(c)
                                {
                                    self.advance(*font, c, style.font_size)
                                        + if c == ' ' || c == '\u{a0}' { effective_word_spacing(style) } else { 0.0 }
                                } else {
                                    self.measure_word(*font, cluster, style)
                                };
                                if first_u && was_first {
                                    min = min.max(run + cw_u);
                                } else {
                                    min = min.max(run).max(soft_wrap_indent + cw_u);
                                }
                                run = soft_wrap_indent;
                                first_u = false;
                                start = end;
                            }
                        }
                    } else if run > 0.0 || !is_ch {
                        run += ls + w;
                    } else {
                        run += w;
                    }
                    line += ls + w;
                    if is_ch {
                        has_prev_char = true;
                        min_depth = ls_stack.len();
                    }
                }
                Piece::Gap(width) => {
                    first_content_seen = true;
                    run += width;
                    line += width;
                }
                Piece::Replaced { width, min_width, margins, .. } | Piece::Box { width, min_width, margins, .. } => {
                    first_content_seen = true;
                    // A break is allowed on both sides of an atomic box.
                    let mh = margins[1] + margins[3];
                    min = min.max(run).max(soft_wrap_indent + min_width + mh);
                    run = soft_wrap_indent;
                    line += width + mh;
                    has_prev_char = false;
                    min_depth = ls_stack.len();
                }
                Piece::Space { width, style, tab, hyphen, char_space, .. } => {
                    let width = if tab.0 > 0.0 { tab_stop(p.clone(), line, *tab).1 } else { *width };
                    let ws = style.white_space;
                    let ls = if *char_space && has_prev_char {
                        if min_depth > 0 { ls_stack[min_depth - 1].1 } else { block_ls }
                    } else {
                        0.0
                    };
                    if ws.collapses_spaces() {
                        if *hyphen && ws.wraps() {
                            // Breaking at a soft hyphen shows `hyphenate-character`
                            // (with inter-char letter-spacing before it, none after).
                            let h_str = hyphenate_str(style);
                            let (h_ls, hw) = if h_str.is_empty() {
                                (0.0, 0.0)
                            } else {
                                let font = self.font(style);
                                let h_ls = if has_prev_char {
                                    if min_depth > 0 { ls_stack[min_depth - 1].1 } else { block_ls }
                                } else {
                                    0.0
                                };
                                (h_ls, self.measure(font, h_str, style.font_size))
                            };
                            min = min.max(run + h_ls + hw);
                            run = soft_wrap_indent;
                            pending_glued = 0.0;
                            continue;
                        }
                        pending += width;
                        if *char_space {
                            pending_has_char = true;
                            pending_ls = ls;
                        }
                        if ws.wraps() {
                            min = min.max(run);
                            run = soft_wrap_indent;
                            pending_glued = 0.0;
                        } else {
                            pending_glued += width;
                        }
                        continue;
                    }
                    line += ls + width;
                    if *char_space {
                        has_prev_char = true;
                        min_depth = ls_stack.len();
                    }
                    if ws.break_spaces() && ws.wraps() {
                        if style.line_break_anywhere {
                            min = min.max(run).max(soft_wrap_indent + width);
                        } else {
                            // The space stays on its line, and a line may break after it.
                            run += ls + width;
                            min = min.max(run);
                        }
                        run = soft_wrap_indent;
                    } else if ws.wraps() {
                        // A preserved space at the end of a line hangs.
                        min = min.max(run);
                        run = soft_wrap_indent;
                    } else {
                        run += ls + width;
                    }
                }
                Piece::Break(_) => {
                    first_content_seen = true;
                    (pending, pending_glued, pending_has_char, pending_ls) = (0.0, 0.0, false, 0.0);
                    min = min.max(run);
                    max = max.max(line);
                    run = forced_break_indent;
                    line = forced_break_indent;
                    has_prev_char = false;
                    min_depth = ls_stack.len();
                }
                Piece::Float(b) => {
                    let (mn, mx) = self.intrinsic(b);
                    min = min.max(mn);
                    floats += mx;
                }
                Piece::Abs(_) | Piece::AbsInline(..) | Piece::Bidi(_) | Piece::LetterSpace(_) => {}
            }
        }
        // `hanging-punctuation: last`: closing punctuation at the end of the
        // last line hangs outside the box and does not contribute to its width.
        if let Some(Piece::Word { text, style, font, .. }) = pieces.iter().rev().find(|p| match p {
            Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) => false,
            Piece::Space { style, .. } if style.white_space.collapses_spaces() => false,
            _ => true,
        }) {
            if style.hanging_punctuation & 2 != 0 {
                if let Some(last_c) = text.chars().last().filter(|&c| is_hanging_last(c)) {
                    let hw = self.advance(*font, last_c, style.font_size);
                    line = (line - hw).max(0.0);
                    run = (run - hw).max(0.0);
                }
            }
        }
        (min.max(run), max.max(line) + floats)
    }

    /// Bidi levels for the pieces of a block container's inline content,
    /// one per piece: words that mix directions are split where the level
    /// changes. Without right-to-left text, returns `None` (all level 0).
    fn bidi_levels(&mut self, pieces: Vec<Piece<'b>>, block: &ComputedStyle) -> (Vec<Piece<'b>>, Option<Vec<u8>>) {
        let base = match block.unicode_bidi {
            UnicodeBidi::Plaintext => None,
            _ => Some(u8::from(block.direction.is_rtl())),
        };
        // Under UAX #9 P2-P3, `unicode-bidi: plaintext` (`base == None`) with no
        // RTL/AN/explicit-bidi characters resolves every paragraph to level 0
        // (LTR) with no odd levels, matching `levels == None` bit-for-bit.
        let needed = base == Some(1)
            || pieces.iter().any(|p| match p {
                Piece::Word { text, .. } => !text.is_ascii() && bidi::needs_bidi(text.chars()),
                Piece::Bidi(_) => true,
                _ => false,
            });
        if !needed {
            return (pieces, None);
        }
        // The paragraph as text: atomic boxes are U+FFFC, forced breaks
        // separate paragraphs.
        let mut chars = Vec::new();
        let mut spans = Vec::with_capacity(pieces.len());
        for p in &pieces {
            let start = chars.len();
            match p {
                Piece::Word { text, .. } => chars.extend(text.chars()),
                Piece::Space { hyphen: true, .. } => chars.push('\u{ad}'),
                Piece::Space { width, .. } => chars.push(if *width == 0.0 { '\u{200b}' } else { ' ' }),
                Piece::Replaced { .. } | Piece::Box { .. } => chars.push('\u{fffc}'),
                Piece::Break(_) => chars.push('\u{2029}'),
                Piece::Bidi(c) => chars.push(*c),
                _ => {}
            }
            spans.push(start..chars.len());
        }
        let levels = bidi::levels(&chars, base);
        let mut out_pieces = Vec::with_capacity(pieces.len());
        let mut out_levels = Vec::with_capacity(pieces.len());
        let mut last = base.unwrap_or(0);
        for (p, span) in pieces.into_iter().zip(spans) {
            let level = |i: usize| levels[i];
            match p {
                Piece::Word { ref text, ref style, font, link, background, .. } if span.clone().any(|i| level(i) != level(span.start)) => {
                    // Split at each change of level.
                    let mut part = String::new();
                    let mut part_level = level(span.start);
                    for (c, i) in text.chars().zip(span.clone()) {
                        if level(i) != part_level && !part.is_empty() {
                            out_pieces.push(self.word(std::mem::take(&mut part), style, font, link, background));
                            out_levels.push(part_level);
                        }
                        part_level = level(i);
                        part.push(c);
                    }
                    out_pieces.push(self.word(part, style, font, link, background));
                    out_levels.push(part_level);
                    last = part_level;
                }
                p => {
                    if !span.is_empty() {
                        last = level(span.start);
                    }
                    out_pieces.push(p);
                    out_levels.push(last);
                }
            }
        }
        (out_pieces, Some(out_levels))
    }

    /// A word piece with its measured width.
    fn word(&mut self, text: String, style: &Rc<ComputedStyle>, font: FontKey, link: Option<NodeId>, background: Option<Color>) -> Piece<'b> {
        let width = self.measure_word(font, &text, style);
        Piece::Word { text: text.into(), style: style.clone(), font, width, link, background }
    }
}

/// Reorder a line for display (UAX #9, L1-L2): each fragment gets its visual
/// `x`, right-to-left words are reversed, and the visual order is returned
/// as indices into `line`.
/// A tab at `x` from the block's start edge: it reaches the next tab stop,
/// `interval` apart, or the one after if that is nearer than `min`, half
/// the advance of "0" (CSS Text 3 §4.2).
/// Whether a line holds anything but element starts and ends: a line with
/// only those is still empty for line breaking.
fn line_has_content(line: &[Fragment]) -> bool {
    line.iter().any(|f| !matches!(f.piece, Piece::Open(..) | Piece::Close(_) | Piece::Bidi(_) | Piece::LetterSpace(_) | Piece::AbsInline(..)))
}

/// Removes the collapsible space that ends the pieces so far, looking past
/// element starts and ends (CSS Text 3 §4.1.2: spaces before a forced break
/// go, whichever element holds them).
fn pop_collapsible_space(out: &mut Vec<Piece>) {
    let i = out.iter().rposition(|p| !matches!(p, Piece::Open(..) | Piece::Close(_)));
    if let Some(i) = i {
        if matches!(&out[i], Piece::Space { style, .. } if style.white_space.collapses_spaces()) {
            out.remove(i);
        }
    }
}

fn tab_stop<'b>(mut piece: Piece<'b>, x: f32, (interval, min): (f32, f32)) -> (Piece<'b>, f32) {
    let mut w = 0.0;
    if let Piece::Space { width, .. } = &mut piece {
        let next = ((x + min) / interval).floor() * interval + interval;
        w = if interval.is_finite() && interval > 0.0 { next - x } else { 0.0 };
        *width = w;
    }
    (piece, w)
}

fn reorder(line: &mut [Fragment<'_>], block: &ComputedStyle) -> Vec<usize> {
    let para = match block.unicode_bidi {
        UnicodeBidi::Plaintext => line.iter().map(|f| f.level).min().unwrap_or(0),
        _ => u8::from(block.direction.is_rtl()),
    };
    // L1: whitespace at the end of the line goes to the paragraph level and
    // takes no room.
    let mut widths: Vec<f32> = line.iter().map(|f| f.piece.advance()).collect();
    let mut trimmed_space = false;
    for (f, w) in line.iter_mut().zip(widths.iter_mut()).rev() {
        match &f.piece {
            Piece::Space { style, .. } => {
                f.level = para;
                if style.white_space.collapses_spaces() {
                    *w = 0.0;
                    trimmed_space = true;
                }
            }
            Piece::LetterSpace(_) if trimmed_space => {
                f.level = para;
                *w = 0.0;
                trimmed_space = false;
            }
            Piece::Bidi(_) => f.level = para,
            Piece::Open(..) | Piece::Close(_) | Piece::AbsInline(..) => {}
            _ => break,
        }
    }
    let levels: Vec<u8> = line.iter().map(|f| f.level).collect();
    let order = bidi::visual_order(&levels);
    // A right-to-left line starts at the left of its content box; its
    // indent is on the right.
    let mut x = if para % 2 == 1 { 0.0 } else { line.first().map_or(0.0, |f| f.x) };
    for &i in &order {
        let f = &mut line[i];
        f.x = x;
        x += widths[i];
        if f.level % 2 == 1 {
            if let Piece::Word { text, .. } = &mut f.piece {
                *text = bidi::reverse_rtl(text).into();
            }
        }
    }
    order
}

/// A word being collected from a text: its byte range there.
#[derive(Default)]
struct Word {
    range: Option<(usize, usize)>,
    /// A zero-width space or soft hyphen inside it was left out.
    dropped: bool,
}

/// How far `position: relative` moves an inline piece (CSS 2.1 §9.3.2):
/// horizontal percentages resolve against the containing block's width `cw`,
/// vertical percentages against its definite height `ch` (or act as `auto`
/// when the containing block's height is indefinite).
fn relative_offset(s: &ComputedStyle, cw: f32, ch: Option<f32>) -> Option<(f32, f32)> {
    if s.position != slop_style::Position::Relative {
        return None;
    }
    let vert = |v: &slop_style::Size| match v {
        slop_style::Size::Len(l) if l.has_percentage() => ch.map(|c| l.resolve(c)),
        slop_style::Size::Len(l) => Some(l.resolve(0.0)),
        slop_style::Size::Auto => None,
    };
    let dx = s.left.resolve(cw).or_else(|| s.right.resolve(cw).map(|r| -r)).unwrap_or(0.0);
    let dy = vert(&s.top).or_else(|| vert(&s.bottom).map(|b| -b)).unwrap_or(0.0);
    (dx != 0.0 || dy != 0.0).then_some((dx, dy))
}

impl Word {
    fn push(&mut self, at: usize, c: char) {
        let end = at + c.len_utf8();
        self.range = Some(self.range.map_or((at, end), |(start, _)| (start, end)));
    }

    /// The finished word, if any, and start a new one: a slice of `text`
    /// when that is borrowed and nothing was left out of it.
    fn take<'b>(&mut self, text: &Cow<'b, str>) -> Option<Cow<'b, str>> {
        let dropped = std::mem::take(&mut self.dropped);
        let (start, end) = self.range.take()?;
        Some(match text {
            Cow::Borrowed(s) if !dropped => Cow::Borrowed(&s[start..end]),
            _ => Cow::Owned(text[start..end].chars().filter(|c| !matches!(c, '\u{200b}' | '\u{ad}')).collect()),
        })
    }
}

fn is_combining_above(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{0314}'
            | '\u{033D}'..='\u{0344}'
            | '\u{0346}'
            | '\u{034A}'..='\u{034C}'
            | '\u{0350}'..='\u{0352}'
            | '\u{0357}'
            | '\u{035B}'
            | '\u{0363}'..='\u{036F}'
    )
}

fn is_word_internal(c: char) -> bool {
    matches!(c, '\'' | '\u{2019}' | '_' | '\u{00B7}' | '\u{2027}' | '\u{00AD}' | '\u{200C}' | '\u{200D}')
        || is_combining_mark(c)
}

fn update_word_start(text: &str, at_word_start: &mut bool) {
    for c in text.chars() {
        if c.is_alphanumeric() {
            *at_word_start = false;
        } else if !is_word_internal(c) {
            *at_word_start = true;
        }
    }
}

fn is_greek_letter(c: char) -> bool {
    matches!(c, '\u{0370}'..='\u{03FF}' | '\u{1F00}'..='\u{1FFF}') && c.is_alphabetic()
}

fn is_irish_vowel(c: char) -> bool {
    matches!(
        c,
        'a' | 'e' | 'i' | 'o' | 'u' | 'á' | 'é' | 'í' | 'ó' | 'ú'
            | 'A' | 'E' | 'I' | 'O' | 'U' | 'Á' | 'É' | 'Í' | 'Ó' | 'Ú'
    )
}

fn uppercase_char(c: char, lang: LangCase, out: &mut String) {
    if lang == LangCase::Turkic && c == 'i' {
        out.push('\u{0130}');
        return;
    }
    if matches!(c, '\u{10D0}'..='\u{10FA}' | '\u{10FD}'..='\u{10FF}') {
        if let Some(m) = char::from_u32(c as u32 + 0x0BC0) {
            out.push(m);
            return;
        }
    }
    out.extend(c.to_uppercase());
}

fn titlecase_char(c: char, lang: LangCase, out: &mut String) {
    if lang == LangCase::Turkic && c == 'i' {
        out.push('\u{0130}');
        return;
    }
    // Modern Georgian Mkhedruli has identity titlecase mapping (Unicode 11+).
    if matches!(c, '\u{10D0}'..='\u{10FA}' | '\u{10FD}'..='\u{10FF}') {
        out.push(c);
        return;
    }
    match c {
        '\u{00DF}' => out.push_str("Ss"),
        '\u{01C4}' | '\u{01C5}' | '\u{01C6}' => out.push('\u{01C5}'),
        '\u{01C7}' | '\u{01C8}' | '\u{01C9}' => out.push('\u{01C8}'),
        '\u{01CA}' | '\u{01CB}' | '\u{01CC}' => out.push('\u{01CB}'),
        '\u{01F1}' | '\u{01F2}' | '\u{01F3}' => out.push('\u{01F2}'),
        '\u{0149}' => out.push_str("\u{02BC}N"),
        '\u{01F0}' => out.push_str("J\u{030C}"),
        '\u{0587}' => out.push_str("\u{0535}\u{0582}"),
        '\u{1E96}' => out.push_str("H\u{0331}"),
        '\u{1E97}' => out.push_str("T\u{0308}"),
        '\u{1E98}' => out.push_str("W\u{030A}"),
        '\u{1E99}' => out.push_str("Y\u{030A}"),
        '\u{1E9A}' => out.push_str("A\u{02BE}"),
        '\u{FB00}' => out.push_str("Ff"),
        '\u{FB01}' => out.push_str("Fi"),
        '\u{FB02}' => out.push_str("Fl"),
        '\u{FB03}' => out.push_str("Ffi"),
        '\u{FB04}' => out.push_str("Ffl"),
        '\u{FB05}' | '\u{FB06}' => out.push_str("St"),
        _ => out.extend(c.to_uppercase()),
    }
}

/// Greek (`el`) uppercase rules: strip tonos while keeping dialytika,
/// insert dialytika on the second vowel of a stressed vowel + ι/υ hiatus,
/// and keep tonos on standalone disjunctive `ή`.
fn greek_uppercase(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < len {
        let c = chars[i];
        let prev_greek = i > 0 && {
            let mut j = i - 1;
            while j > 0 && is_combining_mark(chars[j]) {
                j -= 1;
            }
            is_greek_letter(chars[j])
        };

        // Handle decomposed tonos on a preceding Greek letter (e.g. Ι + U+0308 + U+0301).
        if matches!(c, '\u{0301}' | '\u{0300}' | '\u{0342}' | '\u{0344}') && prev_greek {
            if c == '\u{0344}' {
                out.push('\u{0308}');
            }
            i += 1;
            continue;
        }

        // Check standalone disjunctive eta (`ή` / `Ή` / `η\u{0301}` / `Η\u{0301}`).
        let is_precomposed_eta_tonos = matches!(c, '\u{03AE}' | '\u{0389}');
        let is_decomposed_eta_tonos = matches!(c, '\u{03B7}' | '\u{0397}') && i + 1 < len && chars[i + 1] == '\u{0301}';
        if (is_precomposed_eta_tonos || is_decomposed_eta_tonos) && !prev_greek {
            let after_idx = if is_decomposed_eta_tonos { i + 2 } else { i + 1 };
            let next_greek = after_idx < len && is_greek_letter(chars[after_idx]);
            if !next_greek {
                out.push('\u{0389}'); // Ή
                i = after_idx;
                continue;
            }
        }

        // Map precomposed Greek accented vowels to uppercase without tonos,
        // preserving dialytika. `had_tonos` is true when tonos was stripped
        // without dialytika (relevant for diphthong hiatus).
        let stripped = match c {
            '\u{03AC}' | '\u{0386}' | '\u{1F70}' | '\u{1F71}' | '\u{1FB6}' => Some(('\u{0391}', true)), // Α
            '\u{03AD}' | '\u{0388}' | '\u{1F72}' | '\u{1F73}' => Some(('\u{0395}', true)),              // Ε
            '\u{03AE}' | '\u{0389}' | '\u{1F74}' | '\u{1F75}' | '\u{1FC6}' => Some(('\u{0397}', true)), // Η
            '\u{03AF}' | '\u{038A}' | '\u{1F76}' | '\u{1F77}' | '\u{1FD6}' => Some(('\u{0399}', true)), // Ι
            '\u{03CC}' | '\u{038C}' | '\u{1F78}' | '\u{1F79}' => Some(('\u{039F}', true)),              // Ο
            '\u{03CD}' | '\u{038E}' | '\u{1F7A}' | '\u{1F7B}' | '\u{1FE6}' => Some(('\u{03A5}', true)), // Υ
            '\u{03CE}' | '\u{038F}' | '\u{1F7C}' | '\u{1F7D}' | '\u{1FF6}' => Some(('\u{03A9}', true)), // Ω
            '\u{03CA}' | '\u{0390}' | '\u{03AA}' | '\u{1FD2}' | '\u{1FD3}' | '\u{1FD7}' => Some(('\u{03AA}', false)), // Ϊ
            '\u{03CB}' | '\u{03B0}' | '\u{03AB}' | '\u{1FE2}' | '\u{1FE3}' | '\u{1FE7}' => Some(('\u{03AB}', false)), // Ϋ
            _ => None,
        };

        if let Some((base, had_tonos)) = stripped {
            out.push(base);
            i += 1;
            if had_tonos && i < len {
                let next = chars[i];
                let has_diaeresis = i + 1 < len && chars[i + 1] == '\u{0308}';
                if !has_diaeresis {
                    if matches!(next, '\u{03B9}' | '\u{0399}') && matches!(base, '\u{0391}' | '\u{0395}' | '\u{039F}' | '\u{03A5}') {
                        out.push('\u{03AA}'); // Ϊ
                        i += 1;
                    } else if matches!(next, '\u{03C5}' | '\u{03A5}') && matches!(base, '\u{0391}' | '\u{0395}' | '\u{0397}' | '\u{039F}') {
                        out.push('\u{03AB}'); // Ϋ
                        i += 1;
                    }
                }
            }
            continue;
        }

        uppercase_char(c, LangCase::Greek, &mut out);
        i += 1;
    }
    out
}

fn transform_uppercase(text: &str, lang: LangCase) -> String {
    match lang {
        LangCase::Greek => greek_uppercase(text),
        LangCase::Lithuanian => {
            let mut out = String::with_capacity(text.len());
            let mut after_soft_dotted = false;
            for c in text.chars() {
                if c == '\u{0307}' && after_soft_dotted {
                    after_soft_dotted = false;
                    continue;
                }
                if matches!(c, 'i' | 'j' | '\u{012F}' | '\u{1ECB}') {
                    after_soft_dotted = true;
                } else if !is_combining_mark(c) || is_combining_above(c) {
                    after_soft_dotted = false;
                }
                uppercase_char(c, lang, &mut out);
            }
            out
        }
        _ => {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                uppercase_char(c, lang, &mut out);
            }
            out
        }
    }
}

fn transform_lowercase(text: &str, lang: LangCase) -> String {
    match lang {
        LangCase::Turkic => {
            let chars: Vec<char> = text.chars().collect();
            let mut out = String::with_capacity(text.len());
            let mut i = 0;
            while i < chars.len() {
                match chars[i] {
                    '\u{0130}' => {
                        out.push('i');
                        i += 1;
                    }
                    'I' => {
                        if i + 1 < chars.len() && chars[i + 1] == '\u{0307}' {
                            out.push('i');
                            i += 2;
                        } else {
                            out.push('\u{0131}');
                            i += 1;
                        }
                    }
                    c => {
                        out.extend(c.to_lowercase());
                        i += 1;
                    }
                }
            }
            out
        }
        LangCase::Lithuanian => {
            let chars: Vec<char> = text.chars().collect();
            let mut out = String::with_capacity(text.len());
            for (i, &c) in chars.iter().enumerate() {
                match c {
                    '\u{00CC}' => out.push_str("i\u{0307}\u{0300}"),
                    '\u{00CD}' => out.push_str("i\u{0307}\u{0301}"),
                    '\u{0128}' => out.push_str("i\u{0307}\u{0303}"),
                    'I' | 'J' | '\u{012E}' => {
                        let mut has_above = false;
                        for &nc in &chars[i + 1..] {
                            if is_combining_above(nc) {
                                has_above = true;
                                break;
                            }
                            if !is_combining_mark(nc) {
                                break;
                            }
                        }
                        out.extend(c.to_lowercase());
                        if has_above {
                            out.push('\u{0307}');
                        }
                    }
                    _ => out.extend(c.to_lowercase()),
                }
            }
            out
        }
        _ => text.to_lowercase(),
    }
}

fn transform_capitalize(text: &str, lang: LangCase, at_word_start: &mut bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < len {
        let c = chars[i];
        if *at_word_start && c.is_alphabetic() {
            // Dutch (`nl`): capitalize both letters of word-initial `ij` / `íj`.
            if lang == LangCase::Dutch
                && matches!(c, 'i' | 'I' | '\u{00ED}' | '\u{00CD}')
                && i + 1 < len
                && matches!(chars[i + 1], 'j' | 'J')
            {
                titlecase_char(c, lang, &mut out);
                out.push('J');
                *at_word_start = false;
                i += 2;
                continue;
            }
            // Irish (`ga`): word-initial `t-`/`n-` before vowel, or `t`/`n` before uppercase vowel.
            if lang == LangCase::Irish && matches!(c, 't' | 'n') {
                if i + 2 < len && chars[i + 1] == '-' && is_irish_vowel(chars[i + 2]) {
                    out.push(c);
                    out.push('-');
                    titlecase_char(chars[i + 2], lang, &mut out);
                    *at_word_start = false;
                    i += 3;
                    continue;
                }
                if i + 1 < len && is_irish_vowel(chars[i + 1]) && chars[i + 1].is_uppercase() {
                    out.push(c);
                    *at_word_start = false;
                    i += 1;
                    continue;
                }
            }
            titlecase_char(c, lang, &mut out);
            *at_word_start = false;
        } else {
            if c.is_alphanumeric() {
                *at_word_start = false;
            } else if !is_word_internal(c) {
                *at_word_start = true;
            }
            out.push(c);
        }
        i += 1;
    }
    out
}

/// CSS Text 3 §2.1 `full-width` mapping (excluding U+0020 SPACE, which is
/// converted to U+3000 after white-space collapsing in `pieces()`).
fn apply_full_width(text: &str) -> String {
    const HALFWIDTH_KATAKANA: [char; 63] = [
        '\u{3002}', '\u{300C}', '\u{300D}', '\u{3001}', '\u{30FB}', '\u{30F2}', '\u{30A1}', '\u{30A3}',
        '\u{30A5}', '\u{30A7}', '\u{30A9}', '\u{30E3}', '\u{30E5}', '\u{30E7}', '\u{30C3}', '\u{30FC}',
        '\u{30A2}', '\u{30A4}', '\u{30A6}', '\u{30A8}', '\u{30AA}', '\u{30AB}', '\u{30AD}', '\u{30AF}',
        '\u{30B1}', '\u{30B3}', '\u{30B5}', '\u{30B7}', '\u{30B9}', '\u{30BB}', '\u{30BD}', '\u{30BF}',
        '\u{30C1}', '\u{30C4}', '\u{30C6}', '\u{30C8}', '\u{30CA}', '\u{30CB}', '\u{30CC}', '\u{30CD}',
        '\u{30CE}', '\u{30CF}', '\u{30D2}', '\u{30D5}', '\u{30D8}', '\u{30DB}', '\u{30DE}', '\u{30DF}',
        '\u{30E0}', '\u{30E1}', '\u{30E2}', '\u{30E4}', '\u{30E6}', '\u{30E8}', '\u{30E9}', '\u{30EA}',
        '\u{30EB}', '\u{30EC}', '\u{30ED}', '\u{30EF}', '\u{30F3}', '\u{3099}', '\u{309A}',
    ];
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{0021}'..='\u{007E}' => out.push(char::from_u32(c as u32 + 0xFEE0).unwrap()),
            '\u{2985}' => out.push('\u{FF5F}'),
            '\u{2986}' => out.push('\u{FF60}'),
            '\u{00A2}' => out.push('\u{FFE0}'),
            '\u{00A3}' => out.push('\u{FFE1}'),
            '\u{00AC}' => out.push('\u{FFE2}'),
            '\u{00AF}' => out.push('\u{FFE3}'),
            '\u{00A6}' => out.push('\u{FFE4}'),
            '\u{00A5}' => out.push('\u{FFE5}'),
            '\u{20A9}' => out.push('\u{FFE6}'),
            '\u{FF61}'..='\u{FF9F}' => {
                let mapped = HALFWIDTH_KATAKANA[(c as u32 - 0xFF61) as usize];
                if let Some(&next) = chars.peek() {
                    if next == '\u{FF9E}' {
                        let voiced = match mapped {
                            '\u{30AB}' | '\u{30AD}' | '\u{30AF}' | '\u{30B1}' | '\u{30B3}'
                            | '\u{30B5}' | '\u{30B7}' | '\u{30B9}' | '\u{30BB}' | '\u{30BD}'
                            | '\u{30BF}' | '\u{30C1}' | '\u{30C4}' | '\u{30C6}' | '\u{30C8}'
                            | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}' => {
                                char::from_u32(mapped as u32 + 1)
                            }
                            '\u{30A6}' => Some('\u{30F4}'),
                            '\u{30EF}' => Some('\u{30F7}'),
                            '\u{30F2}' => Some('\u{30FA}'),
                            _ => None,
                        };
                        if let Some(v) = voiced {
                            chars.next();
                            out.push(v);
                            continue;
                        }
                    } else if next == '\u{FF9F}' {
                        if matches!(mapped, '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}') {
                            chars.next();
                            out.push(char::from_u32(mapped as u32 + 2).unwrap());
                            continue;
                        }
                    }
                }
                out.push(mapped);
            }
            '\u{FFA0}' => out.push('\u{3164}'),
            '\u{FFA1}'..='\u{FFBE}' => out.push(char::from_u32(c as u32 - 0xCE70).unwrap()),
            '\u{FFC2}'..='\u{FFC7}' => out.push(char::from_u32(c as u32 - 0xCE73).unwrap()),
            '\u{FFCA}'..='\u{FFCF}' => out.push(char::from_u32(c as u32 - 0xCE75).unwrap()),
            '\u{FFD2}'..='\u{FFD7}' => out.push(char::from_u32(c as u32 - 0xCE77).unwrap()),
            '\u{FFDA}'..='\u{FFDC}' => out.push(char::from_u32(c as u32 - 0xCE79).unwrap()),
            '\u{FFE8}' => out.push('\u{2502}'),
            '\u{FFE9}' => out.push('\u{2190}'),
            '\u{FFEA}' => out.push('\u{2191}'),
            '\u{FFEB}' => out.push('\u{2192}'),
            '\u{FFEC}' => out.push('\u{2193}'),
            '\u{FFED}' => out.push('\u{25A0}'),
            '\u{FFEE}' => out.push('\u{25CB}'),
            _ => out.push(c),
        }
    }
    out
}

/// CSS Text 3 Appendix G: Small Kana Mappings (`full-size-kana`).
fn full_size_kana_char(c: char) -> char {
    match c {
        // Hiragana
        '\u{3041}' => '\u{3042}',
        '\u{3043}' => '\u{3044}',
        '\u{3045}' => '\u{3046}',
        '\u{3047}' => '\u{3048}',
        '\u{3049}' => '\u{304A}',
        '\u{3063}' => '\u{3064}',
        '\u{3083}' => '\u{3084}',
        '\u{3085}' => '\u{3086}',
        '\u{3087}' => '\u{3088}',
        '\u{308E}' => '\u{308F}',
        '\u{3095}' => '\u{304B}',
        '\u{3096}' => '\u{3051}',
        // Katakana
        '\u{30A1}' => '\u{30A2}',
        '\u{30A3}' => '\u{30A4}',
        '\u{30A5}' => '\u{30A6}',
        '\u{30A7}' => '\u{30A8}',
        '\u{30A9}' => '\u{30AA}',
        '\u{30C3}' => '\u{30C4}',
        '\u{30E3}' => '\u{30E4}',
        '\u{30E5}' => '\u{30E6}',
        '\u{30E7}' => '\u{30E8}',
        '\u{30EE}' => '\u{30EF}',
        '\u{30F5}' => '\u{30AB}',
        '\u{30F6}' => '\u{30B1}',
        // Katakana Phonetic Extensions
        '\u{31F0}' => '\u{30AF}',
        '\u{31F1}' => '\u{30B7}',
        '\u{31F2}' => '\u{30B9}',
        '\u{31F3}' => '\u{30C8}',
        '\u{31F4}' => '\u{30CC}',
        '\u{31F5}' => '\u{30CF}',
        '\u{31F6}' => '\u{30D2}',
        '\u{31F7}' => '\u{30D5}',
        '\u{31F8}' => '\u{30D8}',
        '\u{31F9}' => '\u{30DB}',
        '\u{31FA}' => '\u{30E0}',
        '\u{31FB}' => '\u{30E9}',
        '\u{31FC}' => '\u{30EA}',
        '\u{31FD}' => '\u{30EB}',
        '\u{31FE}' => '\u{30EC}',
        '\u{31FF}' => '\u{30ED}',
        // Small Kana Extension (Unicode 12/15)
        '\u{1B132}' => '\u{3053}',
        '\u{1B150}' => '\u{3090}',
        '\u{1B151}' => '\u{3091}',
        '\u{1B152}' => '\u{3092}',
        '\u{1B155}' => '\u{30B3}',
        '\u{1B164}' => '\u{30F0}',
        '\u{1B165}' => '\u{30F1}',
        '\u{1B166}' => '\u{30F2}',
        '\u{1B167}' => '\u{30F3}',
        // Halfwidth Katakana
        '\u{FF67}' => '\u{FF71}',
        '\u{FF68}' => '\u{FF72}',
        '\u{FF69}' => '\u{FF73}',
        '\u{FF6A}' => '\u{FF74}',
        '\u{FF6B}' => '\u{FF75}',
        '\u{FF6C}' => '\u{FF94}',
        '\u{FF6D}' => '\u{FF95}',
        '\u{FF6E}' => '\u{FF96}',
        '\u{FF6F}' => '\u{FF82}',
        _ => c,
    }
}

/// MathML Core §2.3 italic mappings (`text-transform: math-auto`).
fn math_auto_char(c: char) -> Option<char> {
    match c {
        'A'..='Z' => char::from_u32(0x1D434 + (c as u32 - 'A' as u32)),
        'a'..='g' => char::from_u32(0x1D44E + (c as u32 - 'a' as u32)),
        'h' => Some('\u{210E}'),
        'i'..='z' => char::from_u32(0x1D456 + (c as u32 - 'i' as u32)),
        '\u{0131}' => Some('\u{1D6A4}'),
        '\u{0237}' => Some('\u{1D6A5}'),
        '\u{0391}'..='\u{03A1}' => char::from_u32(0x1D6E2 + (c as u32 - 0x0391)),
        '\u{03F4}' => Some('\u{1D6F3}'),
        '\u{03A3}'..='\u{03A9}' => char::from_u32(0x1D6F4 + (c as u32 - 0x03A3)),
        '\u{2207}' => Some('\u{1D6FB}'),
        '\u{03B1}'..='\u{03C9}' => char::from_u32(0x1D6FC + (c as u32 - 0x03B1)),
        '\u{2202}' => Some('\u{1D715}'),
        '\u{03F5}' => Some('\u{1D716}'),
        '\u{03D1}' => Some('\u{1D717}'),
        '\u{03F0}' => Some('\u{1D718}'),
        '\u{03D5}' => Some('\u{1D719}'),
        '\u{03F1}' => Some('\u{1D71A}'),
        '\u{03D6}' => Some('\u{1D71B}'),
        _ => None,
    }
}

fn transform<'a>(
    text: &'a str,
    t: TextTransform,
    flags: u8,
    lang: LangCase,
    at_word_start: &mut bool,
) -> Cow<'a, str> {
    if flags & 4 != 0 {
        update_word_start(text, at_word_start);
        let mut chars = text.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            if let Some(mapped) = math_auto_char(c) {
                return Cow::Owned(mapped.to_string());
            }
        }
        return Cow::Borrowed(text);
    }

    if t == TextTransform::None && flags == 0 {
        update_word_start(text, at_word_start);
        return Cow::Borrowed(text);
    }

    // 1. Case transform (CSS Text 3 §2.1: case transform applies first).
    let mut current: Cow<'a, str> = match t {
        TextTransform::None => {
            update_word_start(text, at_word_start);
            Cow::Borrowed(text)
        }
        TextTransform::Uppercase => {
            update_word_start(text, at_word_start);
            Cow::Owned(transform_uppercase(text, lang))
        }
        TextTransform::Lowercase => {
            update_word_start(text, at_word_start);
            Cow::Owned(transform_lowercase(text, lang))
        }
        TextTransform::Capitalize => Cow::Owned(transform_capitalize(text, lang, at_word_start)),
    };

    // 2. `full-width` (after case transform, before `full-size-kana`).
    if flags & 1 != 0 {
        current = Cow::Owned(apply_full_width(&current));
    }

    // 3. `full-size-kana`.
    if flags & 2 != 0 {
        current = Cow::Owned(current.chars().map(full_size_kana_char).collect());
    }

    current
}

/// Normalize segment breaks inside a `text-overflow: <string>` marker per
/// CSS Text 3 §4.1.2: consecutive line-break characters collapse to a single
/// space, or are removed when both adjacent characters are East Asian
/// Wide/Fullwidth/Halfwidth (excluding Hangul).
fn normalize_ellipsis_marker(s: &str) -> String {
    let is_seg_break = |c: char| matches!(c, '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}');
    if !s.chars().any(is_seg_break) {
        return s.to_string();
    }
    let is_non_hangul_ea_wide = |c: char| -> bool {
        let u = c as u32;
        matches!(
            u,
            0x2E80..=0x2FFF
                | 0x3000..=0x303F
                | 0x3040..=0x309F
                | 0x30A0..=0x30FF
                | 0x31F0..=0x31FF
                | 0x3200..=0x32FF
                | 0x3300..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0xFE30..=0xFE4F
                | 0xFF01..=0xFF60
                | 0xFF61..=0xFF9F
                | 0x20000..=0x2FA1F
        )
    };
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if is_seg_break(chars[i]) {
            let prev = out.chars().last();
            while i < chars.len() && is_seg_break(chars[i]) {
                i += 1;
            }
            let next = chars.get(i).copied();
            let drop_space = prev.is_some_and(is_non_hangul_ea_wide) && next.is_some_and(is_non_hangul_ea_wide);
            if !drop_space {
                out.push(' ');
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The words `pieces` would cut from `text` (as the collection loop does
    /// for a white-space that does not wrap: separators end words, zero-width
    /// spaces and soft hyphens are left out).
    fn words<'a>(text: &Cow<'a, str>) -> Vec<Cow<'a, str>> {
        let mut out = Vec::new();
        let mut word = Word::default();
        for (at, c) in text.char_indices() {
            match c {
                ' ' => out.extend(word.take(text)),
                '\u{200b}' | '\u{ad}' => word.dropped = true,
                c => word.push(at, c),
            }
        }
        out.extend(word.take(text));
        out
    }

    #[test]
    fn words_borrow_their_text_when_they_can() {
        let text = Cow::Borrowed("héllo  wörld\u{ad}s x");
        let w = words(&text);
        assert_eq!(w, ["héllo", "wörlds", "x"]);
        assert!(matches!(w[0], Cow::Borrowed(_)));
        assert!(matches!(w[1], Cow::Owned(_)), "a soft hyphen was left out");
        assert!(matches!(w[2], Cow::Borrowed(_)));
        let mut ws = true;
        let upper = transform("ab cd", TextTransform::Uppercase, 0, LangCase::Default, &mut ws);
        assert_eq!(words(&upper), ["AB", "CD"]);
        ws = true;
        assert!(matches!(transform("ab", TextTransform::None, 0, LangCase::Default, &mut ws), Cow::Borrowed("ab")));
        ws = true;
        assert_eq!(transform("ab cd", TextTransform::Capitalize, 0, LangCase::Default, &mut ws), "Ab Cd");
    }

    #[test]
    fn text_transform_css_text_3() {
        let tf = |s: &str, t: TextTransform, flags: u8, lang: LangCase| -> String {
            let mut ws = true;
            transform(s, t, flags, lang, &mut ws).into_owned()
        };
        // Full-width + case order
        assert_eq!(tf("ß", TextTransform::Uppercase, 1, LangCase::Default), "\u{FF33}\u{FF33}");
        assert_eq!(tf("ß", TextTransform::Capitalize, 1, LangCase::Default), "\u{FF33}\u{FF53}");
        assert_eq!(tf("ｶﾞﾊﾟ", TextTransform::None, 1, LangCase::Default), "ガパ");
        // Full-size-kana
        assert_eq!(tf("ぁっゃァッャｧｯ\u{1B132}", TextTransform::None, 2, LangCase::Default), "あつやアツヤｱﾂ\u{3053}");
        // Math-auto (single char only)
        assert_eq!(tf("A", TextTransform::None, 4, LangCase::Default), "\u{1D434}");
        assert_eq!(tf("h", TextTransform::None, 4, LangCase::Default), "\u{210E}");
        assert_eq!(tf("\u{2202}", TextTransform::None, 4, LangCase::Default), "\u{1D715}");
        assert_eq!(tf("ab", TextTransform::None, 4, LangCase::Default), "ab");
        // Turkic
        assert_eq!(tf("iı", TextTransform::Uppercase, 0, LangCase::Turkic), "\u{0130}I");
        assert_eq!(tf("\u{0130}I\u{0307}I", TextTransform::Lowercase, 0, LangCase::Turkic), "ii\u{0131}");
        // Greek
        assert_eq!(tf("καλημέρα αύριο", TextTransform::Uppercase, 0, LangCase::Greek), "ΚΑΛΗΜΕΡΑ ΑΥΡΙΟ");
        assert_eq!(tf("θεϊκό", TextTransform::Uppercase, 0, LangCase::Greek), "ΘΕΪΚΟ");
        assert_eq!(tf("ευφυΐα Νεράιδα", TextTransform::Uppercase, 0, LangCase::Greek), "ΕΥΦΥΪΑ ΝΕΡΑΪΔΑ");
        assert_eq!(tf("ήσουν ή εγώ ή εσύ", TextTransform::Uppercase, 0, LangCase::Greek), "ΗΣΟΥΝ Ή ΕΓΩ Ή ΕΣΥ");
        assert_eq!(tf("όμηρος", TextTransform::Capitalize, 0, LangCase::Greek), "Όμηρος");
        // Lithuanian
        assert_eq!(tf("i\u{0307}\u{0301}x\u{0307}", TextTransform::Uppercase, 0, LangCase::Lithuanian), "I\u{0301}X\u{0307}");
        assert_eq!(tf("\u{00CD}I\u{0300}", TextTransform::Lowercase, 0, LangCase::Lithuanian), "i\u{0307}\u{0301}i\u{0307}\u{0300}");
        // Dutch & Irish
        assert_eq!(tf("ijsland", TextTransform::Capitalize, 0, LangCase::Dutch), "IJsland");
        assert_eq!(tf("t-athair n-athair tAthair", TextTransform::Capitalize, 0, LangCase::Irish), "t-Athair n-Athair tAthair");
        // Georgian
        assert_eq!(tf("ა", TextTransform::Uppercase, 0, LangCase::Default), "Ა");
        assert_eq!(tf("Ა", TextTransform::Lowercase, 0, LangCase::Default), "ა");
        assert_eq!(tf("ა ბ", TextTransform::Capitalize, 0, LangCase::Default), "ა ბ");
        // Capitalize word boundaries
        assert_eq!(tf("foo-bar john's foo_bar cancel·lar", TextTransform::Capitalize, 0, LangCase::Default), "Foo-Bar John's Foo_bar Cancel·lar");
    }
}
