//! The 2D canvas (HTML 4.12.5.1, "The 2D rendering context"): a bitmap and
//! the drawing state behind `CanvasRenderingContext2D`.
//!
//! The bitmap is straight (non-premultiplied) RGBA, the form the page's
//! images, `getImageData` and the view use. Paths are kept in device
//! coordinates (points go through the current transform as they are added,
//! as the spec says); strokes are worked out in user space at stroke time,
//! so a scaled context draws scaled lines. Shapes become polygons that
//! `slop_svg`'s anti-aliased rasterizer turns into coverage, which is then
//! composited pixel by pixel with the paint (a colour, gradient, pattern or
//! image), `globalAlpha`, the clip and the compositing operator.
//!
//! The JavaScript side (`prelude.js`) keeps the style attributes
//! (`fillStyle`, `lineWidth`, `font`, ...) and passes them with each
//! drawing call; the transform and clip live here, with their save stack.

use slop_image::Image;
use slop_svg::path::{self as geo, Cap, FillRule, Join, Mask, Point, Seg, StrokeStyle, Transform, pt};
use std::f32::consts::{PI, TAU};
use std::rc::Rc;

/// Bitmaps larger than this (in pixels) are not allocated: such a canvas
/// draws nothing, as browsers do when they run out of memory.
pub const MAX_PIXELS: u64 = 4096 * 4096;
/// Curves are flattened to within this many device pixels.
const TOLERANCE: f32 = 0.2;
/// Paths longer than this (in segments) stop growing.
const MAX_SEGMENTS: usize = 1_000_000;

/// A colour as straight RGBA, each 0..=1.
pub type Rgba = [f32; 4];

/// What a shape is filled or stroked with.
#[derive(Clone, Debug)]
pub enum Paint {
    Color(Rgba),
    /// `createLinearGradient`: colour stops along the line `from`-`to`.
    Linear { from: Point, to: Point, stops: Vec<(f32, Rgba)> },
    /// `createRadialGradient`: the cone between two circles.
    Radial { c0: Point, r0: f32, c1: Point, r1: f32, stops: Vec<(f32, Rgba)> },
    /// `createConicGradient`: around `center`, starting at `angle` (radians).
    Conic { center: Point, angle: f32, stops: Vec<(f32, Rgba)> },
    /// An image (a pattern, or `drawImage`): `to_image` maps user space
    /// to the image's pixels. Outside it, the image repeats or is clear;
    /// `clamp` keeps samples inside a source rectangle.
    Image { image: Rc<Image>, to_image: Transform, repeat: (bool, bool), smooth: bool, clamp: Option<[f32; 4]> },
}

/// `globalCompositeOperation` (Compositing and Blending 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Composite {
    Clear,
    SourceOver,
    SourceIn,
    SourceOut,
    SourceAtop,
    DestinationOver,
    DestinationIn,
    DestinationOut,
    DestinationAtop,
    Lighter,
    Copy,
    Xor,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl Composite {
    pub fn parse(s: &str) -> Option<Composite> {
        Some(match s {
            "clear" => Composite::Clear,
            "source-over" => Composite::SourceOver,
            "source-in" => Composite::SourceIn,
            "source-out" => Composite::SourceOut,
            "source-atop" => Composite::SourceAtop,
            "destination-over" => Composite::DestinationOver,
            "destination-in" => Composite::DestinationIn,
            "destination-out" => Composite::DestinationOut,
            "destination-atop" => Composite::DestinationAtop,
            "lighter" => Composite::Lighter,
            "copy" => Composite::Copy,
            "xor" => Composite::Xor,
            "multiply" => Composite::Multiply,
            "screen" => Composite::Screen,
            "overlay" => Composite::Overlay,
            "darken" => Composite::Darken,
            "lighten" => Composite::Lighten,
            "color-dodge" => Composite::ColorDodge,
            "color-burn" => Composite::ColorBurn,
            "hard-light" => Composite::HardLight,
            "soft-light" => Composite::SoftLight,
            "difference" => Composite::Difference,
            "exclusion" => Composite::Exclusion,
            "hue" => Composite::Hue,
            "saturation" => Composite::Saturation,
            "color" => Composite::Color,
            "luminosity" => Composite::Luminosity,
            _ => return None,
        })
    }

    /// Operators that also clear what lies outside the shape (inside the clip).
    fn unbounded(self) -> bool {
        matches!(
            self,
            Composite::Clear | Composite::SourceIn | Composite::SourceOut | Composite::DestinationIn | Composite::DestinationAtop | Composite::Copy
        )
    }
}

/// How lines are drawn: `lineWidth`, `lineCap`, `lineJoin`, `miterLimit`, the dash.
#[derive(Clone, Debug)]
pub struct LineStyle {
    pub width: f32,
    pub cap: Cap,
    pub join: Join,
    pub miter_limit: f32,
    pub dash: Vec<f32>,
    pub dash_offset: f32,
}

impl Default for LineStyle {
    fn default() -> Self {
        LineStyle { width: 1.0, cap: Cap::Butt, join: Join::Miter, miter_limit: 10.0, dash: Vec::new(), dash_offset: 0.0 }
    }
}

/// How a draw call paints: the paint, `globalAlpha` and the operator.
#[derive(Clone, Debug)]
pub struct Brush {
    pub paint: Paint,
    pub alpha: f32,
    pub op: Composite,
}

#[cfg(test)]
impl Brush {
    pub fn color(c: Rgba) -> Brush {
        Brush { paint: Paint::Color(c), alpha: 1.0, op: Composite::SourceOver }
    }
}

/// A canvas `font`: what our system fonts can show of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub size: f32,
    pub bold: bool,
    pub mono: bool,
}

/// A parsed canvas CSS `font` shorthand: system fallback flags, canonical
/// serialized form (for `ctx.font`), and ordered family names (for `@font-face`).
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCanvasFont {
    pub font: Font,
    pub canonical: String,
    pub families: Vec<String>,
    pub italic: bool,
    pub small_caps: bool,
}

fn format_px(size: f32) -> String {
    if (size - size.round()).abs() < 1e-4 {
        format!("{}px", size.round() as i64)
    } else {
        let s = format!("{size:.4}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s}px")
    }
}

fn is_valid_css_ident(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    // Reject tokens starting with a digit, or '-' followed by a digit.
    if bytes[0].is_ascii_digit() || (bytes.len() >= 2 && bytes[0] == b'-' && bytes[1].is_ascii_digit()) {
        return false;
    }
    if tok == "-" {
        return false;
    }
    tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii())
}

fn is_valid_line_height(lh: &str) -> bool {
    let lh = lh.trim();
    if lh.eq_ignore_ascii_case("normal") {
        return true;
    }
    if let Ok(n) = lh.parse::<f32>() {
        return !lh.ends_with('.') && n.is_finite() && n >= 0.0;
    }
    font_size(&lh.to_ascii_lowercase()).is_some()
}

fn parse_font_families(raw: &str) -> Option<(Vec<String>, Vec<String>, bool)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Split on top-level commas outside quotes (respecting backslash escapes).
    let mut parts: Vec<&str> = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b',' {
            parts.push(&s[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    if quote != 0 {
        return None; // unclosed quote
    }
    parts.push(&s[start..]);

    let mut lookup_names = Vec::with_capacity(parts.len());
    let mut serialized = Vec::with_capacity(parts.len());
    let mut mono = false;

    for part in parts {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        let pb = p.as_bytes();
        if pb[0] == b'"' || pb[0] == b'\'' {
            let q = pb[0];
            // Ensure the closing quote is the very last byte and no unescaped inner quote precedes it.
            let mut j = 1usize;
            let mut closed_at = None;
            let mut unescaped = String::new();
            while j < pb.len() {
                if pb[j] == b'\\' {
                    if j + 1 >= pb.len() {
                        return None;
                    }
                    unescaped.push(pb[j + 1] as char);
                    j += 2;
                    continue;
                }
                if pb[j] == q {
                    closed_at = Some(j);
                    break;
                }
                let ch = p[j..].chars().next()?;
                unescaped.push(ch);
                j += ch.len_utf8();
            }
            if closed_at != Some(pb.len() - 1) {
                return None;
            }
            let lower = unescaped.to_ascii_lowercase();
            if lower.contains("mono") || lower.contains("courier") || lower.contains("consol") {
                mono = true;
            }
            lookup_names.push(unescaped);
            if q == b'"' {
                serialized.push(p.to_owned());
            } else {
                let inner = &p[1..p.len() - 1];
                serialized.push(format!("\"{}\"", inner.replace('"', "\\\"")));
            }
        } else {
            let toks: Vec<&str> = p.split_ascii_whitespace().collect();
            if toks.is_empty() || !toks.iter().all(|t| is_valid_css_ident(t)) {
                return None;
            }
            if toks.len() == 1 {
                let lw = toks[0].to_ascii_lowercase();
                if matches!(lw.as_str(), "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default") {
                    return None;
                }
                if matches!(
                    lw.as_str(),
                    "serif" | "sans-serif" | "monospace" | "cursive" | "fantasy" | "system-ui" | "math" | "emoji" | "fangsong" | "ui-serif" | "ui-sans-serif" | "ui-monospace" | "ui-rounded"
                ) {
                    if lw == "monospace" || lw == "ui-monospace" {
                        mono = true;
                    }
                    lookup_names.push(lw.clone());
                    serialized.push(lw);
                    continue;
                }
            }
            let joined = toks.join(" ");
            let lower = joined.to_ascii_lowercase();
            if lower.contains("mono") || lower.contains("courier") || lower.contains("consol") {
                mono = true;
            }
            lookup_names.push(joined.clone());
            serialized.push(joined);
        }
    }
    Some((lookup_names, serialized, mono))
}

impl ParsedCanvasFont {
    /// Parse a CSS `font` shorthand for Canvas 2D (HTML 4.12.5.1.12) using a
    /// 10px default base font size.
    pub fn parse(s: &str) -> Option<ParsedCanvasFont> {
        Self::parse_with_base(s, 10.0, 12.0)
    }

    /// Parse a CSS `font` shorthand resolving relative sizes (`%`, `em`, `ex`, `ch`, `lh`, `smaller`, `larger`)
    /// against `base_px` and `base_lh` (the canvas element's computed font-size and line-height).
    pub fn parse_with_base(s: &str, base_px: f32, base_lh: f32) -> Option<ParsedCanvasFont> {
        let base_px = if base_px.is_finite() && base_px > 0.0 { base_px } else { 10.0 };
        let base_lh = if base_lh.is_finite() && base_lh > 0.0 { base_lh } else { base_px * 1.2 };
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        // System font keywords compute to explicit values (2d.text.font.parse.system).
        let lower_whole = s.to_ascii_lowercase();
        if matches!(lower_whole.as_str(), "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar") {
            return Some(ParsedCanvasFont {
                font: Font { size: 13.0, bold: false, mono: false },
                canonical: "13px sans-serif".to_owned(),
                families: vec!["sans-serif".to_owned()],
                italic: false,
                small_caps: false,
            });
        }
        let mut style: Option<&'static str> = None;
        let mut variant: Option<&'static str> = None;
        let mut weight: Option<String> = None;
        let mut stretch: Option<&'static str> = None;
        let mut normals = 0u8;
        let mut bold = false;
        let mut italic = false;
        let mut size = None;
        let mut pos = 0usize;
        while pos < s.len() {
            let start = pos + s[pos..].len() - s[pos..].trim_start().len();
            if start >= s.len() {
                break;
            }
            let end = s[start..].find(char::is_whitespace).map_or(s.len(), |i| start + i);
            let tok = &s[start..end];
            pos = end;
            let lw = tok.to_ascii_lowercase();
            // Check font-size (optionally followed by `/line-height`).
            if let Some((sz_part, lh_part)) = lw.split_once('/') {
                if let Some(px) = font_size_with_base(sz_part, base_px, base_lh) {
                    if !lh_part.is_empty() {
                        if !is_valid_line_height(lh_part) {
                            return None;
                        }
                    } else {
                        // `12px/ 1.5`: consume next token as line-height.
                        let lh_start = pos + s[pos..].len() - s[pos..].trim_start().len();
                        let lh_end = s[lh_start..].find(char::is_whitespace).map_or(s.len(), |i| lh_start + i);
                        if lh_start >= lh_end || !is_valid_line_height(&s[lh_start..lh_end]) {
                            return None;
                        }
                        pos = lh_end;
                    }
                    size = Some(px);
                    break;
                }
            } else if let Some(px) = font_size_with_base(&lw, base_px, base_lh) {
                // Handle optional ` / line-height` separated by whitespace.
                let rest = s[pos..].trim_start();
                if let Some(after_slash) = rest.strip_prefix('/') {
                    let after_ws = after_slash.trim_start();
                    let lh_end = after_ws.find(char::is_whitespace).unwrap_or(after_ws.len());
                    let lh_tok = &after_ws[..lh_end];
                    if lh_tok.is_empty() || !is_valid_line_height(lh_tok) {
                        return None;
                    }
                    let consumed = s.len() - after_ws.len() + lh_end;
                    pos = consumed;
                }
                size = Some(px);
                break;
            }
            match lw.as_str() {
                "normal" => normals += 1,
                "italic" => {
                    if style.is_some() { return None; }
                    style = Some("italic");
                    italic = true;
                }
                "oblique" => {
                    if style.is_some() { return None; }
                    style = Some("oblique");
                    italic = true;
                }
                "small-caps" => {
                    if variant.is_some() { return None; }
                    variant = Some("small-caps");
                }
                "bold" => {
                    if weight.is_some() { return None; }
                    bold = true;
                    weight = Some("bold".to_owned());
                }
                "bolder" => {
                    if weight.is_some() { return None; }
                    bold = true;
                    weight = Some("bolder".to_owned());
                }
                "lighter" => {
                    if weight.is_some() { return None; }
                    weight = Some("lighter".to_owned());
                }
                "ultra-condensed" | "extra-condensed" | "condensed" | "semi-condensed" | "semi-expanded" | "expanded" | "extra-expanded" | "ultra-expanded" => {
                    if stretch.is_some() { return None; }
                    stretch = Some(match lw.as_str() {
                        "ultra-condensed" => "ultra-condensed",
                        "extra-condensed" => "extra-condensed",
                        "condensed" => "condensed",
                        "semi-condensed" => "semi-condensed",
                        "semi-expanded" => "semi-expanded",
                        "expanded" => "expanded",
                        "extra-expanded" => "extra-expanded",
                        _ => "ultra-expanded",
                    });
                }
                n => {
                    if weight.is_some() || n.ends_with('.') {
                        return None;
                    }
                    let w = n.parse::<f32>().ok()?;
                    if !(1.0..=1000.0).contains(&w) {
                        return None;
                    }
                    bold = w >= 600.0;
                    if (w - 400.0).abs() < 1e-4 {
                        weight = Some(String::new());
                    } else if (w - w.round()).abs() < 1e-4 {
                        weight = Some(format!("{}", w.round() as i64));
                    } else {
                        weight = Some(n.to_owned());
                    }
                }
            }
            let used = usize::from(style.is_some()) + usize::from(variant.is_some()) + usize::from(weight.is_some()) + usize::from(stretch.is_some()) + normals as usize;
            if used > 4 {
                return None;
            }
        }
        let size = size?;
        let (families, serialized_families, mono) = parse_font_families(&s[pos..])?;
        let mut canon = String::new();
        if let Some(st) = style {
            canon.push_str(st);
            canon.push(' ');
        }
        if let Some(va) = variant {
            canon.push_str(va);
            canon.push(' ');
        }
        if let Some(ref w) = weight {
            if !w.is_empty() {
                canon.push_str(w);
                canon.push(' ');
            }
        }
        if let Some(sc) = stretch {
            canon.push_str(sc);
            canon.push(' ');
        }
        canon.push_str(&format_px(size));
        canon.push(' ');
        canon.push_str(&serialized_families.join(", "));
        let small_caps = variant.is_some();
        Some(ParsedCanvasFont { font: Font { size, bold, mono }, canonical: canon, families, italic, small_caps })
    }
}

impl Font {
    /// The CSS `font` shorthand: `[style] [variant] [weight] [stretch]
    /// size[/line-height] family`. Relative sizes use the 10px default.
    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Font> {
        ParsedCanvasFont::parse(s).map(|p| p.font)
    }
}

fn font_size(w: &str) -> Option<f32> {
    font_size_with_base(w, 10.0, 12.0)
}

fn font_size_with_base(w: &str, base_px: f32, base_lh: f32) -> Option<f32> {
    let keyword = match w {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" => Some(13.0),
        "medium" => Some(16.0),
        "large" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        "xxx-large" => Some(48.0),
        "smaller" => Some(base_px / 1.2),
        "larger" => Some(base_px * 1.2),
        _ => None,
    };
    if keyword.is_some() {
        return keyword;
    }
    let units = [
        ("px", 1.0),
        ("pt", 4.0 / 3.0),
        ("rem", 16.0),
        ("rlh", 19.2),
        ("em", base_px),
        ("lh", base_lh),
        ("ex", base_px * 0.5),
        ("ch", base_px * 0.5),
        ("%", base_px * 0.01),
        ("pc", 16.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("q", 96.0 / 101.6),
    ];
    for (unit, factor) in units {
        if let Some(raw_n) = w.strip_suffix(unit) {
            if raw_n.is_empty() || raw_n.ends_with('.') {
                return None;
            }
            if let Ok(n) = raw_n.parse::<f32>() {
                return (n.is_finite() && n >= 0.0).then_some(n * factor);
            }
        }
    }
    None
}

/// Parse a Canvas 2D CSS `<length>` for `letterSpacing` / `wordSpacing`.
/// Returns `(canonical_string, px_value_at_font_size)` or `None` if invalid.
pub fn parse_spacing(raw: &str, font_px: f32, root_font_px: f32) -> Option<(String, f32)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let units: [(&str, f32); 13] = [
        ("px", 1.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("in", 96.0),
        ("pt", 4.0 / 3.0),
        ("pc", 16.0),
        ("q", 96.0 / 101.6),
        ("em", font_px),
        ("rem", root_font_px),
        ("ex", font_px * 0.5),
        ("ch", font_px * 0.5),
        ("ic", font_px),
        ("cap", font_px * 0.7),
    ];
    for (unit, factor) in units {
        if let Some(raw_n) = lower.strip_suffix(unit) {
            if raw_n.is_empty() || raw_n.ends_with('.') || raw_n.contains(char::is_whitespace) {
                return None;
            }
            let n: f32 = raw_n.parse().ok()?;
            if !n.is_finite() {
                return None;
            }
            let canonical = if n == 0.0 {
                format!("0{unit}")
            } else if (n - n.round()).abs() < 1e-5 {
                format!("{}{unit}", n.round() as i64)
            } else {
                let f = format!("{n:.6}");
                let f = f.trim_end_matches('0').trim_end_matches('.');
                format!("{f}{unit}")
            };
            return Some((canonical, n * factor));
        }
    }
    None
}

/// `textAlign` and `textBaseline`, and `direction` for `start`/`end`.
#[derive(Clone, Copy, Debug)]
pub struct TextLayout {
    /// 0 for left, 0.5 for centre, 1 for right.
    pub align: f32,
    pub baseline: Baseline,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Baseline {
    Alphabetic,
    Top,
    Hanging,
    Middle,
    Ideographic,
    Bottom,
}

impl TextLayout {
    pub fn parse(align: &str, baseline: &str, rtl: bool) -> TextLayout {
        let align = match (align, rtl) {
            ("center", _) => 0.5,
            ("right", _) | ("end", false) | ("start", true) => 1.0,
            _ => 0.0,
        };
        let baseline = match baseline {
            "top" => Baseline::Top,
            "hanging" => Baseline::Hanging,
            "middle" => Baseline::Middle,
            "ideographic" => Baseline::Ideographic,
            "bottom" => Baseline::Bottom,
            _ => Baseline::Alphabetic,
        };
        TextLayout { align, baseline }
    }
}

/// CSS `font-variant-caps` / Canvas 2D `ctx.fontVariantCaps`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FontVariantCaps {
    #[default]
    Normal,
    SmallCaps,
    AllSmallCaps,
    PetiteCaps,
    AllPetiteCaps,
    Unicase,
    TitlingCaps,
}

impl FontVariantCaps {
    pub fn parse(s: &str) -> Self {
        match s {
            "small-caps" => Self::SmallCaps,
            "all-small-caps" => Self::AllSmallCaps,
            "petite-caps" => Self::PetiteCaps,
            "all-petite-caps" => Self::AllPetiteCaps,
            "unicase" => Self::Unicase,
            "titling-caps" => Self::TitlingCaps,
            _ => Self::Normal,
        }
    }
}

/// Extra typography & bidi options for Canvas 2D text rendering and measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextStyleOpts {
    pub rtl: bool,
    pub kerning: bool,
    pub variant_caps: FontVariantCaps,
    pub no_fi_ligature: bool,
}

impl Default for TextStyleOpts {
    fn default() -> Self {
        Self { rtl: false, kerning: true, variant_caps: FontVariantCaps::Normal, no_fi_ligature: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BidiClass {
    L,
    R,
    AL,
    EN,
    ES,
    ET,
    AN,
    CS,
    NSM,
    BN,
    WS,
    ON,
    LRE,
    RLE,
    PDF,
    LRO,
    RLO,
    LRI,
    RLI,
    FSI,
    PDI,
}

fn bidi_class(c: char) -> BidiClass {
    let u = c as u32;
    match c {
        '\u{200E}' => return BidiClass::L,
        '\u{200F}' => return BidiClass::R,
        '\u{061C}' => return BidiClass::AL,
        '\u{202A}' => return BidiClass::LRE,
        '\u{202B}' => return BidiClass::RLE,
        '\u{202C}' => return BidiClass::PDF,
        '\u{202D}' => return BidiClass::LRO,
        '\u{202E}' => return BidiClass::RLO,
        '\u{2066}' => return BidiClass::LRI,
        '\u{2067}' => return BidiClass::RLI,
        '\u{2068}' => return BidiClass::FSI,
        '\u{2069}' => return BidiClass::PDI,
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' => return BidiClass::BN,
        '0'..='9' => return BidiClass::EN,
        '+' | '-' => return BidiClass::ES,
        '#' | '$' | '%' | '°' | '±' | '€' | '£' | '¥' | '¢' => return BidiClass::ET,
        ',' | '.' | ':' | '/' | '\u{00A0}' => return BidiClass::CS,
        ' ' | '\t' | '\x0C' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{205F}' | '\u{3000}' => return BidiClass::WS,
        _ => {}
    }
    if u < 0x80 {
        return if c.is_ascii_alphabetic() { BidiClass::L } else { BidiClass::ON };
    }
    // Combining marks (NSM)
    if matches!(
        u,
        0x0300..=0x036F
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06ED
            | 0xFE20..=0xFE2F
    ) {
        return BidiClass::NSM;
    }
    // Hebrew (R)
    if matches!(u, 0x0590..=0x05FF | 0xFB1D..=0xFB4F | 0x07C0..=0x07FF | 0x0800..=0x085F) {
        return BidiClass::R;
    }
    // Arabic-Indic digits (AN) and Extended Arabic-Indic digits (EN)
    if matches!(u, 0x0660..=0x0669 | 0x066B..=0x066C) {
        return BidiClass::AN;
    }
    if matches!(u, 0x06F0..=0x06F9) {
        return BidiClass::EN;
    }
    // Arabic / Syriac / Thaana (AL)
    if matches!(u, 0x0600..=0x06FF | 0x0700..=0x07BF | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF) {
        return BidiClass::AL;
    }
    if matches!(c, '«' | '»' | '“' | '”' | '‘' | '’' | '—' | '–' | '…') {
        return BidiClass::ON;
    }
    BidiClass::L
}

#[inline]
fn is_bidi_strip_char(c: char) -> bool {
    matches!(
        c,
        '\0' | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

#[inline]
fn bidi_mirror(c: char) -> char {
    match c {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        _ => c,
    }
}

/// Prepare a single-line Canvas 2D string for rendering/measurement:
/// normalize HTML whitespace (`\n`, `\r`, `\t`, `\x0C` -> `' '`), strip `\0`,
/// and apply UAX #9 Unicode Bidirectional Algorithm visual reordering for `rtl`.
pub fn bidi_reorder_visual(text: &str, rtl: bool) -> String {
    let mut chars: Vec<char> = Vec::with_capacity(text.len());
    let mut needs_bidi = rtl;
    for c in text.chars() {
        if c == '\0' {
            continue;
        }
        let c = if matches!(c, '\n' | '\r' | '\t' | '\x0C') { ' ' } else { c };
        if !c.is_ascii() {
            needs_bidi = true;
        }
        chars.push(c);
    }
    if !needs_bidi || chars.is_empty() {
        return chars.into_iter().collect();
    }

    let n = chars.len();
    let base_level: u8 = if rtl { 1 } else { 0 };
    let orig_classes: Vec<BidiClass> = chars.iter().map(|&c| bidi_class(c)).collect();
    let mut classes = orig_classes.clone();
    let mut levels = vec![base_level; n];

    // X1-X8: Explicit levels and overrides.
    let mut stack: Vec<(u8, Option<BidiClass>, bool)> = vec![(base_level, None, false)];
    for i in 0..n {
        let (cur_lvl, cur_ov, _) = *stack.last().unwrap();
        match orig_classes[i] {
            BidiClass::LRE | BidiClass::LRO | BidiClass::LRI => {
                let next = (cur_lvl + 2) & !1;
                let ov = if orig_classes[i] == BidiClass::LRO { Some(BidiClass::L) } else { None };
                let iso = orig_classes[i] == BidiClass::LRI;
                levels[i] = cur_lvl;
                classes[i] = BidiClass::BN;
                if next <= 125 {
                    stack.push((next, ov, iso));
                }
            }
            BidiClass::RLE | BidiClass::RLO | BidiClass::RLI => {
                let next = (cur_lvl + 1) | 1;
                let ov = if orig_classes[i] == BidiClass::RLO { Some(BidiClass::R) } else { None };
                let iso = orig_classes[i] == BidiClass::RLI;
                levels[i] = cur_lvl;
                classes[i] = BidiClass::BN;
                if next <= 125 {
                    stack.push((next, ov, iso));
                }
            }
            BidiClass::FSI => {
                let mut first_rtl = false;
                for &oc in &orig_classes[i + 1..] {
                    match oc {
                        BidiClass::L => {
                            first_rtl = false;
                            break;
                        }
                        BidiClass::R | BidiClass::AL => {
                            first_rtl = true;
                            break;
                        }
                        BidiClass::PDI => break,
                        _ => {}
                    }
                }
                let next = if first_rtl { (cur_lvl + 1) | 1 } else { (cur_lvl + 2) & !1 };
                levels[i] = cur_lvl;
                classes[i] = BidiClass::BN;
                if next <= 125 {
                    stack.push((next, None, true));
                }
            }
            BidiClass::PDF => {
                if stack.len() > 1 && !stack.last().unwrap().2 {
                    stack.pop();
                }
                levels[i] = stack.last().unwrap().0;
                classes[i] = BidiClass::BN;
            }
            BidiClass::PDI => {
                if let Some(pos) = stack.iter().rposition(|s| s.2) {
                    stack.truncate(pos);
                }
                levels[i] = stack.last().unwrap().0;
                classes[i] = BidiClass::BN;
            }
            _ => {
                levels[i] = cur_lvl;
                if let Some(ov) = cur_ov {
                    classes[i] = ov;
                }
            }
        }
    }

    // Process each level run for W1-W7, N1-N2, I1-I2.
    let mut run_start = 0;
    while run_start < n {
        let run_lvl = levels[run_start];
        let mut run_end = run_start + 1;
        while run_end < n && levels[run_end] == run_lvl {
            run_end += 1;
        }
        let prev_lvl = if run_start == 0 { base_level } else { levels[run_start - 1] };
        let next_lvl = if run_end == n { base_level } else { levels[run_end] };
        let sos = if run_lvl.max(prev_lvl) % 2 == 1 { BidiClass::R } else { BidiClass::L };
        let eos = if run_lvl.max(next_lvl) % 2 == 1 { BidiClass::R } else { BidiClass::L };

        // W1: NSM takes previous non-BN class (or sos).
        let mut prev_c = sos;
        for i in run_start..run_end {
            if classes[i] == BidiClass::NSM {
                classes[i] = prev_c;
            } else if classes[i] != BidiClass::BN {
                prev_c = classes[i];
            }
        }
        // W2: EN -> AN after AL.
        let mut last_strong = sos;
        for i in run_start..run_end {
            match classes[i] {
                BidiClass::L | BidiClass::R | BidiClass::AL => last_strong = classes[i],
                BidiClass::EN if last_strong == BidiClass::AL => classes[i] = BidiClass::AN,
                _ => {}
            }
        }
        // W3: AL -> R.
        for i in run_start..run_end {
            if classes[i] == BidiClass::AL {
                classes[i] = BidiClass::R;
            }
        }
        // W4: single ES/CS between numbers.
        for i in run_start + 1..run_end.saturating_sub(1) {
            if classes[i] == BidiClass::ES && classes[i - 1] == BidiClass::EN && classes[i + 1] == BidiClass::EN {
                classes[i] = BidiClass::EN;
            } else if classes[i] == BidiClass::CS {
                if classes[i - 1] == BidiClass::EN && classes[i + 1] == BidiClass::EN {
                    classes[i] = BidiClass::EN;
                } else if classes[i - 1] == BidiClass::AN && classes[i + 1] == BidiClass::AN {
                    classes[i] = BidiClass::AN;
                }
            }
        }
        // W5: ET adjacent to EN -> EN.
        let mut i = run_start;
        while i < run_end {
            if classes[i] == BidiClass::ET {
                let s = i;
                while i < run_end && classes[i] == BidiClass::ET {
                    i += 1;
                }
                let before_en = s > run_start && classes[s - 1] == BidiClass::EN;
                let after_en = i < run_end && classes[i] == BidiClass::EN;
                if before_en || after_en {
                    for c in &mut classes[s..i] {
                        *c = BidiClass::EN;
                    }
                }
            } else {
                i += 1;
            }
        }
        // W6: remaining ES, ET, CS -> ON.
        for c in &mut classes[run_start..run_end] {
            if matches!(*c, BidiClass::ES | BidiClass::ET | BidiClass::CS) {
                *c = BidiClass::ON;
            }
        }
        // W7: EN -> L after L.
        let mut last_strong = sos;
        for i in run_start..run_end {
            match classes[i] {
                BidiClass::L | BidiClass::R => last_strong = classes[i],
                BidiClass::EN if last_strong == BidiClass::L => classes[i] = BidiClass::L,
                _ => {}
            }
        }
        // N1-N2: Neutrals.
        let emb_dir = if run_lvl % 2 == 1 { BidiClass::R } else { BidiClass::L };
        let mut i = run_start;
        while i < run_end {
            if matches!(classes[i], BidiClass::ON | BidiClass::WS | BidiClass::BN) {
                let s = i;
                while i < run_end && matches!(classes[i], BidiClass::ON | BidiClass::WS | BidiClass::BN) {
                    i += 1;
                }
                let left = if s == run_start {
                    sos
                } else if classes[s - 1] == BidiClass::L {
                    BidiClass::L
                } else {
                    BidiClass::R
                };
                let right = if i == run_end {
                    eos
                } else if classes[i] == BidiClass::L {
                    BidiClass::L
                } else {
                    BidiClass::R
                };
                let resolved = if left == right { left } else { emb_dir };
                for c in &mut classes[s..i] {
                    *c = resolved;
                }
            } else {
                i += 1;
            }
        }
        // I1-I2: Implicit levels.
        for i in run_start..run_end {
            if run_lvl % 2 == 0 {
                match classes[i] {
                    BidiClass::R => levels[i] = run_lvl + 1,
                    BidiClass::AN | BidiClass::EN => levels[i] = run_lvl + 2,
                    _ => {}
                }
            } else {
                match classes[i] {
                    BidiClass::L | BidiClass::EN | BidiClass::AN => levels[i] = run_lvl + 1,
                    _ => {}
                }
            }
        }
        run_start = run_end;
    }

    // L1: Reset trailing whitespace / BN to paragraph base level.
    let mut k = n;
    while k > 0 && matches!(orig_classes[k - 1], BidiClass::WS | BidiClass::BN | BidiClass::LRE | BidiClass::RLE | BidiClass::LRO | BidiClass::RLO | BidiClass::PDF | BidiClass::LRI | BidiClass::RLI | BidiClass::FSI | BidiClass::PDI) {
        levels[k - 1] = base_level;
        k -= 1;
    }

    // L4: Mirror paired brackets at odd resolved levels before reordering.
    for i in 0..n {
        if levels[i] % 2 == 1 {
            chars[i] = bidi_mirror(chars[i]);
        }
    }

    // L2: Reverse contiguous runs from max level down to 1.
    let mut order: Vec<usize> = (0..n).collect();
    let max_lvl = levels.iter().copied().max().unwrap_or(0);
    for lvl in (1..=max_lvl).rev() {
        let mut i = 0;
        while i < n {
            if levels[order[i]] >= lvl {
                let s = i;
                while i < n && levels[order[i]] >= lvl {
                    i += 1;
                }
                order[s..i].reverse();
            } else {
                i += 1;
            }
        }
    }

    // Keep NSM combining marks immediately after their base character in RTL runs.
    let mut out = String::with_capacity(n * 2);
    let mut idx = 0;
    while idx < n {
        let oi = order[idx];
        if orig_classes[oi] == BidiClass::NSM && levels[oi] % 2 == 1 {
            // Collect reversed NSM prefix and place it after the following base char.
            let mut marks = Vec::new();
            while idx < n && orig_classes[order[idx]] == BidiClass::NSM && levels[order[idx]] % 2 == 1 {
                let c = chars[order[idx]];
                if !is_bidi_strip_char(c) {
                    marks.push(c);
                }
                idx += 1;
            }
            if idx < n {
                let base = chars[order[idx]];
                if !is_bidi_strip_char(base) {
                    out.push(base);
                }
                idx += 1;
            }
            for &m in marks.iter().rev() {
                out.push(m);
            }
        } else {
            let c = chars[oi];
            if !is_bidi_strip_char(c) {
                out.push(c);
            }
            idx += 1;
        }
    }
    out
}

/// Build glyph outlines + advance width respecting `TextStyleOpts` (bidi, kerning, variant_caps, lang, VS15/VS16).
fn outline_text_styled(
    text: &str,
    font: &Font,
    web_font: Option<&geo::VectorFont>,
    letter_spacing: f32,
    word_spacing: f32,
    opts: TextStyleOpts,
) -> (Vec<Seg>, f32) {
    let visual = bidi_reorder_visual(text, opts.rtl);
    if visual.is_empty() {
        return (Vec::new(), 0.0);
    }
    let has_vs = visual.contains('\u{FE0E}') || visual.contains('\u{FE0F}');
    if opts.kerning && opts.variant_caps == FontVariantCaps::Normal && !opts.no_fi_ligature && !has_vs {
        return match web_font {
            Some(wf) => geo::text_outline_font_spaced(wf, &visual, font.size, letter_spacing, word_spacing),
            None => geo::text_outline_spaced(&visual, font.size, font.bold, font.mono, letter_spacing, word_spacing),
        };
    }
    // Per-character shaping (disables kerning/ligatures when `kerning == false` or `no_fi_ligature`,
    // applies synthetic small-caps, and handles VS15/VS16 variation selectors).
    let mut segs = Vec::new();
    let mut pen = 0.0f32;
    let mut buf = [0u8; 4];
    let chars: Vec<char> = visual.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c == '\u{FE0E}' || c == '\u{FE0F}' {
            continue;
        }
        let mut vs_mode: u8 = 0; // 1 = VS15 (text), 2 = VS16 (emoji)
        while i < chars.len() && (chars[i] == '\u{FE0E}' || chars[i] == '\u{FE0F}') {
            vs_mode = if chars[i] == '\u{FE0F}' { 2 } else { 1 };
            i += 1;
        }
        let (render_ch, scale_size) = match opts.variant_caps {
            FontVariantCaps::SmallCaps | FontVariantCaps::PetiteCaps => {
                if c.is_lowercase() {
                    let up = c.to_uppercase().next().unwrap_or(c);
                    (up, font.size * 0.8)
                } else {
                    (c, font.size)
                }
            }
            FontVariantCaps::AllSmallCaps | FontVariantCaps::AllPetiteCaps => {
                let up = c.to_uppercase().next().unwrap_or(c);
                let sz = if c.is_alphabetic() { font.size * 0.8 } else { font.size };
                (up, sz)
            }
            FontVariantCaps::Unicase => {
                let up = c.to_uppercase().next().unwrap_or(c);
                let sz = if c.is_uppercase() { font.size * 0.8 } else { font.size };
                (up, sz)
            }
            FontVariantCaps::TitlingCaps => (c.to_uppercase().next().unwrap_or(c), font.size),
            FontVariantCaps::Normal => (c, font.size),
        };
        let s = render_ch.encode_utf8(&mut buf);
        let (ch_segs, mut ch_adv) = match web_font {
            Some(wf) => geo::text_outline_font_spaced(wf, s, scale_size, letter_spacing, word_spacing),
            None => geo::text_outline_spaced(s, scale_size, font.bold, font.mono, letter_spacing, word_spacing),
        };
        if vs_mode == 2 {
            // Emoji presentation (VS16): square/wide emoji advance distinct from text presentation.
            ch_adv = ch_adv.max(scale_size * 1.25 + letter_spacing);
        } else if vs_mode == 1 && (ch_adv - (scale_size * 1.25 + letter_spacing)).abs() < 0.5 {
            // Text presentation (VS15): narrower than emoji presentation.
            ch_adv = scale_size * 0.85 + letter_spacing;
        }
        if pen != 0.0 {
            let t = Transform::translate(pen, 0.0);
            for seg in ch_segs {
                segs.push(map_seg(seg, t));
            }
        } else {
            segs.extend(ch_segs);
        }
        pen += ch_adv;
    }
    (segs, pen)
}

/// True if `c` has UAX #29 Grapheme_Cluster_Break = Extend.
#[inline]
fn is_grapheme_extend(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x0300..=0x036F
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
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0B82
            | 0x0BBE..=0x0BCD
            | 0x0BD7
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFF9E..=0xFF9F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

/// True if `c` has Unicode Extended_Pictographic property (for UAX #29 GB11).
#[inline]
fn is_extended_pictographic(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x2199
            | 0x21A9..=0x21AA
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FFFD
    )
}

#[inline]
fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

/// Split `text` into UAX #29 grapheme clusters, returning `(byte_start, byte_end, utf16_start, utf16_end)`.
pub fn split_grapheme_clusters(text: &str) -> Vec<(usize, usize, usize, usize)> {
    let chars: Vec<(usize, char, usize)> = {
        let mut v = Vec::new();
        let mut u16_pos = 0usize;
        for (b_pos, ch) in text.char_indices() {
            v.push((b_pos, ch, u16_pos));
            u16_pos += ch.len_utf16();
        }
        v
    };
    if chars.is_empty() {
        return Vec::new();
    }
    let total_bytes = text.len();
    let total_u16 = chars.last().map_or(0, |&(_, c, u)| u + c.len_utf16());
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let (b_start, first_c, u_start) = chars[i];
        let mut j = i + 1;
        // Track state for GB11 (Extended_Pictographic Extend* ZWJ × Extended_Pictographic) and GB12/13 (RI pairs).
        let mut ep_state: u8 = if is_extended_pictographic(first_c) { 1 } else { 0 }; // 1 = seen EP (and Extend*), 2 = seen EP Extend* ZWJ
        let mut ri_odd = is_regional_indicator(first_c);
        while j < chars.len() {
            let prev = chars[j - 1].1;
            let cur = chars[j].1;
            // GB3: CR × LF
            if prev == '\r' && cur == '\n' {
                j += 1;
                ep_state = 0;
                ri_odd = false;
                continue;
            }
            // GB4/GB5: break after/before CR/LF/Control
            if matches!(prev, '\r' | '\n') || matches!(cur, '\r' | '\n') {
                break;
            }
            // GB9: × (Extend | ZWJ)
            if is_grapheme_extend(cur) {
                j += 1;
                if ep_state == 2 {
                    ep_state = 0;
                }
                ri_odd = false;
                continue;
            }
            if cur == '\u{200D}' {
                j += 1;
                if ep_state == 1 {
                    ep_state = 2;
                } else {
                    ep_state = 0;
                }
                ri_odd = false;
                continue;
            }
            // GB11: Extended_Pictographic Extend* ZWJ × Extended_Pictographic
            if ep_state == 2 && is_extended_pictographic(cur) {
                j += 1;
                ep_state = 1;
                ri_odd = false;
                continue;
            }
            // GB12/GB13: RI × RI (paired)
            if ri_odd && is_regional_indicator(cur) {
                j += 1;
                ri_odd = false;
                ep_state = 0;
                continue;
            }
            break;
        }
        let b_end = if j < chars.len() { chars[j].0 } else { total_bytes };
        let u_end = if j < chars.len() { chars[j].2 } else { total_u16 };
        out.push((b_start, b_end, u_start, u_end));
        i = j;
    }
    out
}

/// Measured grapheme cluster in visual order.
#[derive(Clone, Debug)]
pub struct ClusterData {
    pub start_utf16: usize,
    pub end_utf16: usize,
    pub text: String,
    pub x: f32,
    pub width: f32,
    pub rtl: bool,
    pub has_ink: bool,
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

/// Contiguous same-direction glyph run in visual order.
#[derive(Clone, Debug)]
pub struct RunData {
    pub start_utf16: usize,
    pub end_utf16: usize,
    pub text: String,
    pub x: f32,
    pub width: f32,
    pub rtl: bool,
}

/// Full shaped text measurement for `TextMetrics` extensions and `ShapedText`.
pub struct ShapedTextData {
    pub metrics: TextMetrics,
    pub baseline_shift: f32,
    pub em_ascent: f32,
    pub em_descent: f32,
    pub hang_y: f32,
    pub ideo_y: f32,
    pub align_factor: f32,
    pub clusters: Vec<ClusterData>,
    pub runs: Vec<RunData>,
}

/// Shape `text` into UAX #29 clusters + bidi glyph runs with exact per-cluster positions and ink bounds.
pub fn shape_text_clusters(
    text: &str,
    font: &Font,
    web_font: Option<&geo::VectorFont>,
    layout: TextLayout,
    letter_spacing: f32,
    word_spacing: f32,
    opts: TextStyleOpts,
) -> ShapedTextData {
    let metrics = measure_text_styled(text, font, web_font, layout, letter_spacing, word_spacing, opts);
    let (font_ascent, font_descent, hang, ideo) = match web_font {
        Some(wf) => wf.canvas_baselines(font.size),
        None => {
            let (a, d) = geo::font_metrics(font.size, font.bold, font.mono);
            (a, d, None, None)
        }
    };
    let total_font = font_ascent + font_descent;
    let (em_ascent, em_descent) = if total_font > 0.0 {
        let ea = font.size * (font_ascent / total_font);
        (ea, font.size - ea)
    } else {
        (font.size * 0.8, font.size * 0.2)
    };
    let hang_y = hang.unwrap_or(font_ascent * 0.8);
    let ideo_y = ideo.unwrap_or(-font_descent);
    let baseline_shift = match layout.baseline {
        Baseline::Alphabetic => 0.0,
        Baseline::Top => em_ascent,
        Baseline::Hanging => hang_y,
        Baseline::Middle => (em_ascent - em_descent) * 0.5,
        Baseline::Ideographic => ideo_y,
        Baseline::Bottom => -em_descent,
    };

    let raw_clusters = split_grapheme_clusters(text);
    let n = raw_clusters.len();
    if n == 0 {
        return ShapedTextData {
            metrics,
            baseline_shift,
            em_ascent,
            em_descent,
            hang_y,
            ideo_y,
            align_factor: layout.align,
            clusters: Vec::new(),
            runs: Vec::new(),
        };
    }

    // Determine bidi embedding level per cluster.
    let base_level: u8 = if opts.rtl { 1 } else { 0 };
    let mut levels = vec![base_level; n];
    let mut strong_classes: Vec<Option<BidiClass>> = Vec::with_capacity(n);
    for &(bs, be, _, _) in &raw_clusters {
        let slice = &text[bs..be];
        let mut cls = None;
        for c in slice.chars() {
            let bc = bidi_class(c);
            if matches!(bc, BidiClass::L | BidiClass::R | BidiClass::AL) {
                cls = Some(bc);
                break;
            }
        }
        strong_classes.push(cls);
    }
    for i in 0..n {
        if let Some(bc) = strong_classes[i] {
            levels[i] = match bc {
                BidiClass::R | BidiClass::AL => 1,
                BidiClass::L => 0,
                _ => base_level,
            };
        } else {
            // Neutral/whitespace inherits adjacent strong level if surrounded by same direction, else base_level.
            let prev = (0..i).rev().find_map(|k| strong_classes[k]);
            let next = ((i + 1)..n).find_map(|k| strong_classes[k]);
            levels[i] = match (prev, next) {
                (Some(BidiClass::R | BidiClass::AL), Some(BidiClass::R | BidiClass::AL)) => 1,
                (Some(BidiClass::L), Some(BidiClass::L)) => 0,
                _ => base_level,
            };
        }
    }

    // Visual order via L2 reversal of contiguous runs at level >= lvl.
    let mut order: Vec<usize> = (0..n).collect();
    let max_level = levels.iter().copied().max().unwrap_or(0);
    for lvl in (1..=max_level).rev() {
        let mut i = 0;
        while i < n {
            if levels[order[i]] >= lvl {
                let start = i;
                while i < n && levels[order[i]] >= lvl {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
    }

    // Measure each cluster in visual order.
    let mut clusters = Vec::with_capacity(n);
    let mut pen = 0.0f32;
    for &idx in &order {
        let (bs, be, u_start, u_end) = raw_clusters[idx];
        let slice = &text[bs..be];
        let rtl_cluster = levels[idx] % 2 == 1;
        let cluster_opts = TextStyleOpts { rtl: false, ..opts };
        let (segs, adv) = outline_text_styled(slice, font, web_font, letter_spacing, word_spacing, cluster_opts);
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        if !segs.is_empty() {
            for poly in geo::flatten(&segs, 0.2) {
                for p in poly.points {
                    min_x = min_x.min(p.x);
                    max_x = max_x.max(p.x);
                    min_y = min_y.min(p.y);
                    max_y = max_y.max(p.y);
                }
            }
        }
        let has_ink = min_x <= max_x && min_y <= max_y;
        clusters.push(ClusterData {
            start_utf16: u_start,
            end_utf16: u_end,
            text: slice.to_owned(),
            x: pen,
            width: adv,
            rtl: rtl_cluster,
            has_ink,
            min_x: if has_ink { pen + min_x } else { 0.0 },
            min_y: if has_ink { min_y } else { 0.0 },
            max_x: if has_ink { pen + max_x } else { 0.0 },
            max_y: if has_ink { max_y } else { 0.0 },
        });
        pen += adv;
    }

    // Reconcile cluster positions with full shaped width if kerning/ligatures changed total width slightly.
    if pen > 0.0 && (metrics.width - pen).abs() > 1e-3 && metrics.width > 0.0 {
        let scale = metrics.width / pen;
        for c in &mut clusters {
            c.x *= scale;
            c.width *= scale;
            if c.has_ink {
                c.min_x *= scale;
                c.max_x *= scale;
            }
        }
    }

    // Group contiguous same-direction clusters in visual order into glyph runs.
    let mut runs: Vec<RunData> = Vec::new();
    let mut ci = 0;
    while ci < clusters.len() {
        let run_rtl = clusters[ci].rtl;
        let run_x = clusters[ci].x;
        let mut run_w = 0.0f32;
        let mut min_u = clusters[ci].start_utf16;
        let mut max_u = clusters[ci].end_utf16;
        let start_ci = ci;
        while ci < clusters.len() && clusters[ci].rtl == run_rtl {
            run_w += clusters[ci].width;
            min_u = min_u.min(clusters[ci].start_utf16);
            max_u = max_u.max(clusters[ci].end_utf16);
            ci += 1;
        }
        // Build logical-order text for this run so fillText renders it identically.
        let mut run_text = String::new();
        if run_rtl {
            for c in clusters[start_ci..ci].iter().rev() {
                run_text.push_str(&c.text);
            }
        } else {
            for c in &clusters[start_ci..ci] {
                run_text.push_str(&c.text);
            }
        }
        runs.push(RunData {
            start_utf16: min_u,
            end_utf16: max_u,
            text: run_text,
            x: run_x,
            width: run_w,
            rtl: run_rtl,
        });
    }

    ShapedTextData {
        metrics,
        baseline_shift,
        em_ascent,
        em_descent,
        hang_y,
        ideo_y,
        align_factor: layout.align,
        clusters,
        runs,
    }
}

/// What `measureText` reports (HTML 4.12.5.1.12 `TextMetrics`).
pub struct TextMetrics {
    pub width: f32,
    pub actual_left: f32,
    pub actual_right: f32,
    pub actual_ascent: f32,
    pub actual_descent: f32,
    pub font_ascent: f32,
    pub font_descent: f32,
    pub em_ascent: f32,
    pub em_descent: f32,
    pub hanging_baseline: f32,
    pub alphabetic_baseline: f32,
    pub ideographic_baseline: f32,
}

#[cfg(test)]
pub fn measure_text(text: &str, font: &Font) -> TextMetrics {
    measure_text_full(text, font, None, TextLayout { align: 0.0, baseline: Baseline::Alphabetic }, 0.0, 0.0)
}

pub fn measure_text_full(
    text: &str,
    font: &Font,
    web_font: Option<&geo::VectorFont>,
    layout: TextLayout,
    letter_spacing: f32,
    word_spacing: f32,
) -> TextMetrics {
    measure_text_styled(text, font, web_font, layout, letter_spacing, word_spacing, TextStyleOpts::default())
}

struct AsciiFontMetricsCache {
    ascent: f32,
    descent: f32,
    glyphs: Box<[Option<(f32, Option<[f32; 4]>)>; 95]>,
    extra: std::collections::HashMap<char, (f32, Option<[f32; 4]>)>,
}

#[inline]
fn is_simple_measure_char(c: char) -> bool {
    let u = c as u32;
    (0x20..=0x7e).contains(&u)
        || ((0x00a1..=0x024f).contains(&u) && u != 0x00ad)
        || (0x2010..=0x2027).contains(&u)
        || (0x2030..=0x205e).contains(&u)
        || (0x20a0..=0x20cf).contains(&u)
}

#[inline]
fn measure_single_char_outline(c: char, font: &Font) -> (f32, Option<[f32; 4]>) {
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    let (segs, adv) = geo::text_outline_spaced(s, font.size, font.bold, font.mono, 0.0, 0.0);
    let bbox = if segs.is_empty() {
        None
    } else {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for poly in geo::flatten(&segs, 0.2) {
            for p in poly.points {
                x0 = x0.min(p.x);
                x1 = x1.max(p.x);
                y0 = y0.min(p.y);
                y1 = y1.max(p.y);
            }
        }
        if x0 <= x1 && y0 <= y1 { Some([x0, y0, x1, y1]) } else { None }
    };
    (adv, bbox)
}

thread_local! {
    static ASCII_MEASURE_CACHE: std::cell::RefCell<std::collections::HashMap<(u32, bool, bool), AsciiFontMetricsCache>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub fn measure_text_styled(
    text: &str,
    font: &Font,
    web_font: Option<&geo::VectorFont>,
    layout: TextLayout,
    letter_spacing: f32,
    word_spacing: f32,
    opts: TextStyleOpts,
) -> TextMetrics {
    // Fast path for printable ASCII and simple Latin/punctuation system fonts:
    // cache per-glyph (advance, bbox) and font metrics instead of building and
    // flattening full Bezier outlines on every measureText() call.
    let all_simple = web_font.is_none()
        && !opts.rtl
        && opts.variant_caps == FontVariantCaps::Normal
        && if text.is_ascii() {
            text.bytes().all(|b| (0x20..=0x7e).contains(&b))
        } else {
            text.chars().all(is_simple_measure_char)
        };
    if all_simple {
        let key = (font.size.to_bits(), font.bold, font.mono);
        let (width, min_x, max_x, min_y, max_y, font_ascent, font_descent) =
            ASCII_MEASURE_CACHE.with(|cell| {
                let mut map = cell.borrow_mut();
                if map.len() > 256 && !map.contains_key(&key) {
                    map.clear();
                }
                let entry = map.entry(key).or_insert_with(|| {
                    let (a, d) = geo::font_metrics(font.size, font.bold, font.mono);
                    AsciiFontMetricsCache {
                        ascent: a,
                        descent: d,
                        glyphs: vec![None; 95].into_boxed_slice().try_into().unwrap(),
                        extra: std::collections::HashMap::new(),
                    }
                });
                let mut pen = 0.0f32;
                let mut min_x = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                if text.is_ascii() {
                    let bytes = text.as_bytes();
                    let n = bytes.len();
                    for (i, &b) in bytes.iter().enumerate() {
                        let slot = &mut entry.glyphs[(b - 0x20) as usize];
                        let (adv, bbox) = *slot.get_or_insert_with(|| measure_single_char_outline(b as char, font));
                        if let Some([bx0, by0, bx1, by1]) = bbox {
                            min_x = min_x.min(pen + bx0);
                            max_x = max_x.max(pen + bx1);
                            min_y = min_y.min(by0);
                            max_y = max_y.max(by1);
                        }
                        pen += adv;
                        if b == b' ' {
                            pen += word_spacing;
                        }
                        if i + 1 < n {
                            pen += letter_spacing;
                        }
                    }
                } else {
                    if entry.extra.len() > 1024 {
                        entry.extra.clear();
                    }
                    let mut it = text.chars().peekable();
                    while let Some(c) = it.next() {
                        let u = c as u32;
                        let (adv, bbox) = if (0x20..=0x7e).contains(&u) {
                            let slot = &mut entry.glyphs[(u - 0x20) as usize];
                            *slot.get_or_insert_with(|| measure_single_char_outline(c, font))
                        } else {
                            *entry.extra.entry(c).or_insert_with(|| measure_single_char_outline(c, font))
                        };
                        if let Some([bx0, by0, bx1, by1]) = bbox {
                            min_x = min_x.min(pen + bx0);
                            max_x = max_x.max(pen + bx1);
                            min_y = min_y.min(by0);
                            max_y = max_y.max(by1);
                        }
                        pen += adv;
                        if c == ' ' {
                            pen += word_spacing;
                        }
                        if it.peek().is_some() {
                            pen += letter_spacing;
                        }
                    }
                }
                (pen, min_x, max_x, min_y, max_y, entry.ascent, entry.descent)
            });
        let total_font = font_ascent + font_descent;
        let (em_ascent, em_descent) = if total_font > 0.0 {
            let ea = font.size * (font_ascent / total_font);
            (ea, font.size - ea)
        } else {
            (font.size * 0.8, font.size * 0.2)
        };
        let hang_y = font_ascent * 0.8;
        let ideo_y = -font_descent;
        let baseline_shift = match layout.baseline {
            Baseline::Alphabetic => 0.0,
            Baseline::Top => em_ascent,
            Baseline::Hanging => hang_y,
            Baseline::Middle => (em_ascent - em_descent) * 0.5,
            Baseline::Ideographic => ideo_y,
            Baseline::Bottom => -em_descent,
        };
        let anchor_x = layout.align * width;
        let (actual_left, actual_right, actual_ascent, actual_descent) = if min_x <= max_x && min_y <= max_y {
            (anchor_x - min_x, max_x - anchor_x, -(min_y + baseline_shift), max_y + baseline_shift)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        return TextMetrics {
            width,
            actual_left,
            actual_right,
            actual_ascent,
            actual_descent,
            font_ascent: font_ascent - baseline_shift,
            font_descent: font_descent + baseline_shift,
            em_ascent: em_ascent - baseline_shift,
            em_descent: em_descent + baseline_shift,
            hanging_baseline: hang_y - baseline_shift,
            alphabetic_baseline: -baseline_shift,
            ideographic_baseline: ideo_y - baseline_shift,
        };
    }
    let (segs, width) = outline_text_styled(text, font, web_font, letter_spacing, word_spacing, opts);
    let (font_ascent, font_descent, hang, ideo) = match web_font {
        Some(wf) => wf.canvas_baselines(font.size),
        None => {
            let (a, d) = geo::font_metrics(font.size, font.bold, font.mono);
            (a, d, None, None)
        }
    };
    let total_font = font_ascent + font_descent;
    let (em_ascent, em_descent) = if total_font > 0.0 {
        let ea = font.size * (font_ascent / total_font);
        (ea, font.size - ea)
    } else {
        (font.size * 0.8, font.size * 0.2)
    };
    let hang_y = hang.unwrap_or(font_ascent * 0.8);
    let ideo_y = ideo.unwrap_or(-font_descent);
    let baseline_shift = match layout.baseline {
        Baseline::Alphabetic => 0.0,
        Baseline::Top => em_ascent,
        Baseline::Hanging => hang_y,
        Baseline::Middle => (em_ascent - em_descent) * 0.5,
        Baseline::Ideographic => ideo_y,
        Baseline::Bottom => -em_descent,
    };
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    if !segs.is_empty() {
        for poly in geo::flatten(&segs, 0.2) {
            for p in poly.points {
                min_x = min_x.min(p.x);
                max_x = max_x.max(p.x);
                min_y = min_y.min(p.y);
                max_y = max_y.max(p.y);
            }
        }
    }
    let anchor_x = layout.align * width;
    let (actual_left, actual_right, actual_ascent, actual_descent) = if min_x <= max_x && min_y <= max_y {
        (anchor_x - min_x, max_x - anchor_x, -(min_y + baseline_shift), max_y + baseline_shift)
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    TextMetrics {
        width,
        actual_left,
        actual_right,
        actual_ascent,
        actual_descent,
        font_ascent: font_ascent - baseline_shift,
        font_descent: font_descent + baseline_shift,
        em_ascent: em_ascent - baseline_shift,
        em_descent: em_descent + baseline_shift,
        hanging_baseline: hang_y - baseline_shift,
        alphabetic_baseline: -baseline_shift,
        ideographic_baseline: ideo_y - baseline_shift,
    }
}

/// Transfer function for `CanvasFilter` `componentTransfer` primitive.
#[derive(Clone, Debug, PartialEq)]
pub enum TransferFunc {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear { slope: f32, intercept: f32 },
    Gamma { amplitude: f32, exponent: f32, offset: f32 },
}

/// Edge handling mode for `CanvasFilter` `convolveMatrix` primitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeMode {
    Duplicate,
    Wrap,
    None,
}

/// Parsed CSS `<filter-function>` or `CanvasFilter` primitive applied to Canvas 2D drawing calls.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasFilterOp {
    Blur(f32),
    BlurXY(f32, f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    HueRotate(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
    DropShadow { dx: f32, dy: f32, blur_x: f32, blur_y: f32, color: Option<Rgba> },
    ColorMatrix([f32; 20]),
    ComponentTransfer { r: TransferFunc, g: TransferFunc, b: TransferFunc, a: TransferFunc },
    ConvolveMatrix {
        kernel: Vec<f32>,
        width: usize,
        height: usize,
        divisor: f32,
        bias: f32,
        target_x: usize,
        target_y: usize,
        edge_mode: EdgeMode,
        preserve_alpha: bool,
    },
    Turbulence {
        base_freq_x: f32,
        base_freq_y: f32,
        num_octaves: i32,
        seed: f32,
        stitch_tiles: bool,
        fractal_noise: bool,
    },
}

fn parse_filter_length_px(tok: &str) -> Option<f32> {
    let t = tok.trim().to_ascii_lowercase();
    if t == "0" {
        return Some(0.0);
    }
    let units = [("px", 1.0), ("pt", 4.0 / 3.0), ("pc", 16.0), ("in", 96.0), ("cm", 96.0 / 2.54), ("mm", 96.0 / 25.4), ("q", 96.0 / 101.6), ("em", 10.0), ("rem", 16.0)];
    for (u, f) in units {
        if let Some(raw) = t.strip_suffix(u) {
            if raw.is_empty() || raw.ends_with('.') {
                return None;
            }
            let n: f32 = raw.parse().ok()?;
            return n.is_finite().then_some(n * f);
        }
    }
    None
}

fn parse_filter_amount(raw: &str, default_val: f32, clamp_unit: bool) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() {
        return Some(default_val);
    }
    let v = if let Some(p) = s.strip_suffix('%') {
        if p.is_empty() || p.ends_with('.') { return None; }
        let n: f32 = p.parse().ok()?;
        if !n.is_finite() || n < 0.0 { return None; }
        n * 0.01
    } else {
        if s.ends_with('.') { return None; }
        let n: f32 = s.parse().ok()?;
        if !n.is_finite() || n < 0.0 { return None; }
        n
    };
    Some(if clamp_unit { v.min(1.0) } else { v })
}

fn parse_filter_angle_deg(raw: &str) -> Option<f32> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "0" {
        return Some(0.0);
    }
    for (u, f) in [("deg", 1.0), ("grad", 0.9), ("rad", 180.0 / PI), ("turn", 360.0)] {
        if let Some(p) = s.strip_suffix(u) {
            if p.is_empty() || p.ends_with('.') { return None; }
            let n: f32 = p.parse().ok()?;
            return n.is_finite().then_some(n * f);
        }
    }
    None
}

/// Parse a Canvas 2D CSS `<filter-function-list>` or `"none"`.
/// Returns `None` if the syntax is invalid (which Canvas 2D setters ignore).
pub fn parse_canvas_filter(raw: &str, parse_color: impl Fn(&str) -> Option<Rgba>) -> Option<Vec<CanvasFilterOp>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower == "none" {
        return Some(Vec::new());
    }
    if matches!(lower.as_str(), "inherit" | "initial" | "unset" | "revert" | "revert-layer") {
        return None;
    }
    let mut ops = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        if i == name_start || i >= bytes.len() || bytes[i] != b'(' {
            return None;
        }
        let name = s[name_start..i].to_ascii_lowercase();
        i += 1; // skip '('
        let arg_start = i;
        let mut depth = 1i32;
        while i < bytes.len() && depth > 0 {
            if bytes[i] == b'(' { depth += 1; }
            else if bytes[i] == b')' { depth -= 1; }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        let arg = s[arg_start..i - 1].trim();
        let op = match name.as_str() {
            "blur" => {
                let px = if arg.is_empty() { 0.0 } else { parse_filter_length_px(arg)? };
                if px < 0.0 { return None; }
                CanvasFilterOp::Blur(px)
            }
            "brightness" => CanvasFilterOp::Brightness(parse_filter_amount(arg, 1.0, false)?),
            "contrast" => CanvasFilterOp::Contrast(parse_filter_amount(arg, 1.0, false)?),
            "grayscale" => CanvasFilterOp::Grayscale(parse_filter_amount(arg, 1.0, true)?),
            "hue-rotate" => CanvasFilterOp::HueRotate(parse_filter_angle_deg(arg)?),
            "invert" => CanvasFilterOp::Invert(parse_filter_amount(arg, 1.0, true)?),
            "opacity" => CanvasFilterOp::Opacity(parse_filter_amount(arg, 1.0, true)?),
            "saturate" => CanvasFilterOp::Saturate(parse_filter_amount(arg, 1.0, false)?),
            "sepia" => CanvasFilterOp::Sepia(parse_filter_amount(arg, 1.0, true)?),
            "drop-shadow" => {
                // Split top-level whitespace tokens (keeping rgb(...) together).
                let mut toks: Vec<&str> = Vec::new();
                let ab = arg.as_bytes();
                let mut j = 0;
                while j < ab.len() {
                    while j < ab.len() && ab[j].is_ascii_whitespace() { j += 1; }
                    if j >= ab.len() { break; }
                    let ts = j;
                    let mut d = 0i32;
                    while j < ab.len() && (d > 0 || !ab[j].is_ascii_whitespace()) {
                        if ab[j] == b'(' { d += 1; }
                        else if ab[j] == b')' { d -= 1; }
                        j += 1;
                    }
                    toks.push(&arg[ts..j]);
                }
                let mut lengths = Vec::new();
                let mut color: Option<Rgba> = None;
                for (ti, &tok) in toks.iter().enumerate() {
                    if let Some(px) = parse_filter_length_px(tok) {
                        lengths.push(px);
                    } else if color.is_none() && (ti == 0 || ti + 1 == toks.len()) {
                        color = Some(parse_color(tok)?);
                    } else {
                        return None;
                    }
                }
                if lengths.len() < 2 || lengths.len() > 3 {
                    return None;
                }
                let blur = lengths.get(2).copied().unwrap_or(0.0);
                if blur < 0.0 { return None; }
                CanvasFilterOp::DropShadow { dx: lengths[0], dy: lengths[1], blur_x: blur, blur_y: blur, color }
            }
            "url" => {
                if arg.is_empty() { return None; }
                continue;
            }
            _ => return None,
        };
        ops.push(op);
    }
    if ops.is_empty() && !s.to_ascii_lowercase().contains("url(") {
        return None;
    }
    Some(ops)
}

#[derive(Clone, Copy)]
enum SimpleShape {
    /// Single axis-aligned / rounded rectangle / circle in local space BEFORE `transform`.
    RoundRect {
        rect: [f32; 4],
        radii: [f32; 4],
        transform: [f32; 6],
    },
}

#[derive(Clone)]
struct State {
    transform: Transform,
    /// Coverage (0..=1) per pixel for arbitrary CPU path clips; none means everything.
    clip: Option<Rc<Vec<f32>>>,
    /// Analytical device-space rounded-rect clip `[x, y, w, h]` + `[tl, tr, br, bl]`
    /// evaluated directly in GPU shaders without CPU mask rasterisation.
    gpu_clip: Option<([f32; 4], [f32; 4])>,
}

/// Saved parent state and bitmap for an open Canvas 2D layer (`beginLayer`/`endLayer`).
struct LayerFrame {
    parent_image: Image,
    saved_state: State,
    saved_shadow: Option<Shadow>,
    saved_filters: Vec<CanvasFilterOp>,
    layer_filter: Vec<CanvasFilterOp>,
    parent_alpha: f32,
    parent_op: Composite,
    non_invertible: bool,
}

/// Unified entry on the Canvas 2D save/layer stack.
enum SaveEntry {
    State(State),
    Layer(LayerFrame),
}

/// A canvas bitmap with its context's path, transform and clip.
pub struct Canvas2D {
    pub image: Image,
    /// Drawn on since the window last got a copy.
    pub dirty: bool,
    state: State,
    stack: Vec<SaveEntry>,
    /// Number of currently open `SaveEntry::Layer` frames on `stack`.
    layer_depth: usize,
    /// The current path, in device coordinates.
    path: Vec<Seg>,
    /// Fast-path geometric descriptor when `path` is a single GPU-eligible shape
    /// (`rect`, `roundRect`, or full-turn `arc`).
    simple_shape: Option<SimpleShape>,
    /// The current point and the current subpath's start, in device coordinates.
    current: Option<Point>,
    start: Point,
    /// Paths set aside while a `Path2D` is drawn.
    saved_paths: Vec<(Vec<Seg>, Option<Point>, Point, Option<SimpleShape>)>,
    /// The shadow drawing calls cast (the context's shadow attributes).
    pub shadow: Option<Shadow>,
    /// Active CSS filter pipeline (`ctx.filter`), empty when `"none"`.
    pub filters: Vec<CanvasFilterOp>,
    /// Whether GPU FBO acceleration is enabled for this canvas.
    gpu_enabled: bool,
    /// Lazily allocated offscreen GPU FBO owned by the thread-local GPU canvas engine.
    gpu_surface: Option<crate::canvas_gpu::GpuCanvasSurface>,
    /// Batched GPU-eligible 2D draw operations awaiting flush to `gpu_surface`.
    gpu_ops: Vec<crate::canvas_gpu::GpuCanvasOp>,
    /// True when the GPU FBO (plus `gpu_ops`) is ahead of `self.image.rgba`.
    gpu_ahead: bool,
    /// True when CPU wrote to `self.image.rgba` and must seed `gpu_surface`
    /// before the next GPU batch executes.
    cpu_dirty_for_gpu: bool,
    /// True when the canvas was cleared (new/reset/full clearRect) so the next
    /// GPU flush starts with `LoadOp::Clear(TRANSPARENT)` without uploading CPU pixels.
    gpu_clear_first: bool,
    /// Last DOM version at which `<canvas width/height>` attributes were synced.
    pub(crate) dom_version: u64,
    /// Reusable rasterizer mask buffer to avoid per-draw heap allocations.
    scratch_mask: Mask,
    /// Reusable polyline buffer for zero-allocation CPU stroking.
    scratch_pts: Vec<Point>,
    /// Cached copy-on-write snapshot for repeated `drawImage(thisCanvas, ...)` calls.
    snapshot_cache: Option<Rc<Image>>,
}

/// `shadowColor`, `shadowBlur`, `shadowOffsetX`/`Y` (4.12.5.1.19).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shadow {
    pub color: Rgba,
    pub blur: f32,
    pub offset: (f32, f32),
}

impl Shadow {
    /// A shadow that would show: a visible colour, and a blur or an offset.
    pub fn new(color: Rgba, blur: f32, offset: (f32, f32)) -> Option<Shadow> {
        let blur = if blur.is_finite() { blur.max(0.0).min(500.0) } else { 0.0 };
        let offset = (if offset.0.is_finite() { offset.0 } else { 0.0 }, if offset.1.is_finite() { offset.1 } else { 0.0 });
        (color[3] > 0.0 && (blur > 0.0 || offset != (0.0, 0.0))).then_some(Shadow { color, blur, offset })
    }
}

/// Minimum canvas area (in pixels) for GPU offscreen FBO acceleration; tiny
/// scratch canvases stay on CPU to avoid FBO allocation/readback overhead.
const GPU_MIN_PIXELS: u64 = 64 * 64;

impl Canvas2D {
    /// A transparent black bitmap; too large a one has no pixels.
    pub fn new(width: u32, height: u32) -> Canvas2D {
        Self::new_with_gpu(width, height, u64::from(width) * u64::from(height) >= GPU_MIN_PIXELS)
    }

    /// Pure CPU canvas (no GPU FBO fast path), used as reference in PSNR tests.
    #[cfg(test)]
    pub fn new_cpu_only(width: u32, height: u32) -> Canvas2D {
        Self::new_with_gpu(width, height, false)
    }

    fn new_with_gpu(width: u32, height: u32, gpu_enabled: bool) -> Canvas2D {
        let (width, height) = if u64::from(width) * u64::from(height) > MAX_PIXELS { (0, 0) } else { (width, height) };
        let gpu_enabled = gpu_enabled && width > 0 && height > 0 && crate::canvas_gpu::gpu_available();
        Canvas2D {
            image: Image { width, height, rgba: vec![0; width as usize * height as usize * 4] },
            dirty: true,
            state: State { transform: Transform::IDENTITY, clip: None, gpu_clip: None },
            stack: Vec::new(),
            layer_depth: 0,
            path: Vec::new(),
            simple_shape: None,
            current: None,
            start: pt(0.0, 0.0),
            saved_paths: Vec::new(),
            shadow: None,
            filters: Vec::new(),
            gpu_enabled,
            gpu_surface: None,
            gpu_ops: Vec::new(),
            gpu_ahead: false,
            cpu_dirty_for_gpu: false,
            gpu_clear_first: true,
            dom_version: u64::MAX,
            scratch_mask: Mask::new(0, 0),
            scratch_pts: Vec::new(),
            snapshot_cache: None,
        }
    }

    #[inline]
    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.snapshot_cache = None;
    }

    /// Return a cached copy-on-write `Rc<Image>` snapshot of the canvas bitmap,
    /// avoiding repeated full-bitmap clones when the same source canvas is
    /// drawn many times (e.g. sprite sheets via `drawImage`).
    pub fn snapshot_rc(&mut self) -> Rc<Image> {
        self.ensure_cpu();
        if let Some(rc) = &self.snapshot_cache {
            return rc.clone();
        }
        let rc = Rc::new(self.image.clone());
        self.snapshot_cache = Some(rc.clone());
        rc
    }

    /// Flush any queued GPU ops to the canvas's offscreen FBO without reading back to CPU.
    fn flush_gpu_ops(&mut self) {
        if !self.gpu_enabled || (self.gpu_ops.is_empty() && !self.gpu_clear_first) {
            return;
        }
        let (w, h) = (self.image.width, self.image.height);
        if w == 0 || h == 0 {
            self.gpu_ops.clear();
            return;
        }
        if self.gpu_surface.as_ref().is_none_or(|s| s.size() != (w, h)) {
            self.gpu_surface = crate::canvas_gpu::GpuCanvasSurface::new(w, h);
        }
        let Some(surf) = &self.gpu_surface else {
            self.gpu_enabled = false;
            self.gpu_ops.clear();
            return;
        };
        let seed = if self.cpu_dirty_for_gpu && !self.gpu_clear_first { Some(self.image.rgba.as_slice()) } else { None };
        if crate::canvas_gpu::flush_ops(surf, self.gpu_clear_first, seed, &self.gpu_ops).is_ok() {
            self.gpu_ops.clear();
            self.gpu_clear_first = false;
            self.cpu_dirty_for_gpu = false;
            self.gpu_ahead = true;
        }
    }

    /// Export a zero-copy GPU [`slop_gpu::ExternalTexture`] when this canvas
    /// has been rendered on the GPU in the compositor's shared GL context
    /// (zero `glReadPixels`, zero CPU memory copy). Returns `None` when not
    /// GPU-accelerated or when CPU is authoritative.
    pub fn export_external(&mut self) -> Option<slop_gpu::ExternalTexture> {
        if !self.gpu_enabled || !self.gpu_ahead || self.layer_depth > 0 {
            return None;
        }
        self.flush_gpu_ops();
        let surf = self.gpu_surface.as_ref()?;
        crate::canvas_gpu::export_external(surf)
    }

    /// Ensure `self.image.rgba` reflects all GPU-accelerated draws (flushing
    /// batched ops and reading back from the offscreen FBO only when needed).
    pub fn ensure_cpu(&mut self) {
        if !self.gpu_ahead {
            return;
        }
        if self.gpu_clear_first && self.gpu_ops.is_empty() {
            self.image.rgba.fill(0);
            self.gpu_ahead = false;
            self.cpu_dirty_for_gpu = false;
            return;
        }
        self.flush_gpu_ops();
        if let Some(surf) = &self.gpu_surface
            && let Ok(rgba) = crate::canvas_gpu::readback_surface(surf)
            && rgba.len() == self.image.rgba.len()
        {
            self.image.rgba = rgba;
        }
        self.gpu_ahead = false;
    }

    fn push_gpu_op(&mut self, op: crate::canvas_gpu::GpuCanvasOp) {
        self.gpu_ops.push(op);
        self.gpu_ahead = true;
        self.mark_dirty();
        if self.gpu_ops.len() >= 1024 {
            self.flush_gpu_ops();
        }
    }

    fn active_gpu_clip(&self) -> Option<slop_gpu::RoundedClip> {
        if self.state.clip.is_some() {
            return None;
        }
        Some(match self.state.gpu_clip {
            Some((rect, radii)) => slop_gpu::RoundedClip { rect, radii },
            None => slop_gpu::RoundedClip::NONE,
        })
    }

    /// Analytical rectangular clip bounds in device pixels `[x0, y0, x1, y1]`,
    /// or `None` when a complex path mask or rounded-rect clip is active.
    #[inline]
    fn cpu_rect_clip_bounds(&self) -> Option<[f32; 4]> {
        if self.state.clip.is_some() {
            return None;
        }
        let (w, h) = (self.width() as f32, self.height() as f32);
        match self.state.gpu_clip {
            None => Some([0.0, 0.0, w, h]),
            Some(([rx, ry, rw, rh], [0.0, 0.0, 0.0, 0.0])) => {
                Some([rx.max(0.0).min(w), ry.max(0.0).min(h), (rx + rw).max(0.0).min(w), (ry + rh).max(0.0).min(h)])
            }
            Some(_) => None,
        }
    }

    #[inline]
    fn gpu_clip_cov_at(rect: [f32; 4], radii: [f32; 4], px: usize, py: usize) -> f32 {
        let [rx, ry, rw, rh] = rect;
        if radii == [0.0; 4] {
            let xf = px as f32;
            let yf = py as f32;
            let cx = ((rx + rw).min(xf + 1.0) - rx.max(xf)).clamp(0.0, 1.0);
            let cy = ((ry + rh).min(yf + 1.0) - ry.max(yf)).clamp(0.0, 1.0);
            return cx * cy;
        }
        let rr = slop_svg::fit_radii(rw.max(0.0), rh.max(0.0), radii);
        let (hx, hy) = (rw * 0.5, rh * 0.5);
        let x = px as f32 + 0.5 - (rx + hx);
        let y = py as f32 + 0.5 - (ry + hy);
        let rad = if x > 0.0 {
            if y < 0.0 { rr[1] } else { rr[2] }
        } else if y < 0.0 {
            rr[0]
        } else {
            rr[3]
        };
        let qx = x.abs() - hx + rad;
        let qy = y.abs() - hy + rad;
        let d = qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - rad;
        (0.5 - d).clamp(0.0, 1.0)
    }

    fn effective_cpu_clip(&self) -> Option<Rc<Vec<f32>>> {
        Self::effective_cpu_clip_for(&self.state, self.width(), self.height())
    }

    fn effective_cpu_clip_for(state: &State, w: usize, h: usize) -> Option<Rc<Vec<f32>>> {
        if let Some(c) = &state.clip {
            return Some(c.clone());
        }
        let (rect, radii) = state.gpu_clip?;
        let mut cov = vec![0.0f32; w * h];
        let [rx, ry, rw, rh] = rect;
        if !(rw > 0.0 && rh > 0.0) {
            return Some(Rc::new(cov));
        }
        let rr = slop_svg::fit_radii(rw, rh, radii);
        let (hx, hy) = (rw * 0.5, rh * 0.5);
        let (cx, cy) = (rx + hx, ry + hy);
        let y0 = ((ry - 1.0).floor().max(0.0) as usize).min(h);
        let y1 = ((ry + rh + 1.0).ceil().max(0.0) as usize).min(h);
        let x0 = ((rx - 1.0).floor().max(0.0) as usize).min(w);
        let x1 = ((rx + rw + 1.0).ceil().max(0.0) as usize).min(w);
        for py in y0..y1 {
            let y = py as f32 + 0.5 - cy;
            let row = py * w;
            for px in x0..x1 {
                let x = px as f32 + 0.5 - cx;
                let rad = if x > 0.0 {
                    if y < 0.0 { rr[1] } else { rr[2] }
                } else if y < 0.0 {
                    rr[0]
                } else {
                    rr[3]
                };
                let qx = x.abs() - hx + rad;
                let qy = y.abs() - hy + rad;
                let d = qx.max(qy).min(0.0) + qx.max(0.0).hypot(qy.max(0.0)) - rad;
                cov[row + px] = (0.5 - d).clamp(0.0, 1.0);
            }
        }
        Some(Rc::new(cov))
    }

    fn try_gpu_fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, brush: &Brush) -> bool {
        let (x, w) = if w < 0.0 { (x + w, -w) } else { (x, w) };
        let (y, h) = if h < 0.0 { (y + h, -h) } else { (y, h) };
        let t = self.state.transform.0;
        self.try_gpu_fill_round_rect([x, y, w, h], [0.0; 4], t, brush)
    }

    fn try_gpu_fill_round_rect(&mut self, rect: [f32; 4], radii: [f32; 4], t: [f32; 6], brush: &Brush) -> bool {
        if !self.gpu_enabled || !self.filters.is_empty() {
            return false;
        }
        let [x, y, w, h] = rect;
        let Some(clip) = self.active_gpu_clip() else { return false };
        if self.width() == 0
            || self.height() == 0
            || w <= 0.0
            || h <= 0.0
            || brush.op != Composite::SourceOver
            || !(brush.alpha > 0.0)
            || Transform(t).invert().is_none()
            || !crate::canvas_gpu::gpu_available()
        {
            return false;
        }
        // Preserve exact CPU subpixel analytical edge AA for fractional 1px-thin axis-aligned rects.
        if radii == [0.0; 4] && t[0] == 1.0 && t[1] == 0.0 && t[2] == 0.0 && t[3] == 1.0 {
            let x0 = x + t[4];
            let y0 = y + t[5];
            let frac = x0.fract() != 0.0 || y0.fract() != 0.0 || w.fract() != 0.0 || h.fract() != 0.0;
            if frac && (w < 2.0 || h < 2.0) {
                return false;
            }
        }
        // GPU shadow uses CSS outer-only Gaussian SDF (`ShadowInstance`), which
        // matches Canvas2D exactly when the casting fill is opaque and the
        // transform is pure translation (Canvas2D shadow offsets are in device px).
        let gpu_shadow = if let Some(sh) = self.shadow {
            let pure_trans = t[0] == 1.0 && t[1] == 0.0 && t[2] == 0.0 && t[3] == 1.0;
            let fill_opaque = match &brush.paint {
                Paint::Color(c) => (c[3] * brush.alpha) >= 0.999,
                Paint::Linear { stops, .. } | Paint::Radial { stops, .. } => {
                    brush.alpha >= 0.999 && stops.iter().all(|&(_, c)| c[3] >= 0.999)
                }
                _ => false,
            };
            if !pure_trans || !fill_opaque {
                return false;
            }
            Some(sh)
        } else {
            None
        };
        let push_shadow = |me: &mut Self| {
            if let Some(sh) = gpu_shadow {
                me.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Shadow {
                    rect: [x, y, w, h],
                    radii,
                    offset: [sh.offset.0, sh.offset.1],
                    blur_sigma: sh.blur * 0.5,
                    color: [sh.color[0], sh.color[1], sh.color[2], sh.color[3] * brush.alpha],
                    transform: t,
                    clip,
                });
            }
        };
        match &brush.paint {
            Paint::Color(c) => {
                push_shadow(self);
                self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Rect {
                    rect: [x, y, w, h],
                    radii,
                    color: [c[0], c[1], c[2], c[3] * brush.alpha],
                    transform: t,
                    clip,
                });
                true
            }
            Paint::Linear { from, to, stops } if !stops.is_empty() && stops.len() <= 64 => {
                let (vx, vy) = (to.x - from.x, to.y - from.y);
                let len = vx.hypot(vy);
                if len < 1e-6 {
                    return false;
                }
                let cx = (from.x + to.x) * 0.5 - x;
                let cy = (from.y + to.y) * 0.5 - y;
                let (dx, dy) = (vx / len, vy / len);
                let gstops = stops.iter().map(|&(p, c)| (p * len, [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]])).collect();
                push_shadow(self);
                self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Gradient {
                    rect: [x, y, w, h],
                    radii,
                    kind: slop_gpu::GradientKind::Linear,
                    geom: [cx, cy, dx, dy],
                    line_len: len,
                    stops: gstops,
                    alpha: brush.alpha,
                    transform: t,
                    clip,
                });
                true
            }
            Paint::Radial { c0, r0, c1, r1, stops }
                if !stops.is_empty()
                    && stops.len() <= 64
                    && *r0 == 0.0
                    && *r1 > 1e-6
                    && (c0.x - c1.x).abs() < 1e-4
                    && (c0.y - c1.y).abs() < 1e-4 =>
            {
                let gstops = stops.iter().map(|&(p, c)| (p * *r1, [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]])).collect();
                push_shadow(self);
                self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Gradient {
                    rect: [x, y, w, h],
                    radii,
                    kind: slop_gpu::GradientKind::Radial,
                    geom: [c1.x - x, c1.y - y, *r1, *r1],
                    line_len: *r1,
                    stops: gstops,
                    alpha: brush.alpha,
                    transform: t,
                    clip,
                });
                true
            }
            Paint::Image { image, repeat: (false, false), smooth, clamp: Some([cx0, cy0, cx1, cy1]), .. }
                if radii == [0.0; 4] && gpu_shadow.is_none() && image.width > 0 && image.height > 0 =>
            {
                let (iw, ih) = (image.width as f32, image.height as f32);
                self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Image {
                    rect: [x, y, w, h],
                    uv: [*cx0 / iw, *cy0 / ih, *cx1 / iw, *cy1 / ih],
                    image: image.clone(),
                    alpha: brush.alpha,
                    nearest: !smooth,
                    transform: t,
                    clip,
                });
                true
            }
            _ => false,
        }
    }

    fn try_gpu_stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, brush: &Brush, line: &LineStyle) -> bool {
        if !self.gpu_enabled || !self.filters.is_empty() {
            return false;
        }
        let Some(clip) = self.active_gpu_clip() else { return false };
        if self.width() == 0
            || self.height() == 0
            || self.shadow.is_some()
            || brush.op != Composite::SourceOver
            || !(brush.alpha > 0.0)
            || !(line.width > 0.0 && line.width.is_finite())
            || !line.dash.is_empty()
            || line.join != Join::Miter
            || w == 0.0
            || h == 0.0
            || self.state.transform.invert().is_none()
            || !crate::canvas_gpu::gpu_available()
        {
            return false;
        }
        let Paint::Color(c) = brush.paint else { return false };
        let (x, w) = if w < 0.0 { (x + w, -w) } else { (x, w) };
        let (y, h) = if h < 0.0 { (y + h, -h) } else { (y, h) };
        let lw = line.width;
        let hw = lw * 0.5;
        let color = [c[0], c[1], c[2], c[3] * brush.alpha];
        let t = self.state.transform.0;
        if lw >= w || lw >= h {
            self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Rect {
                rect: [x - hw, y - hw, w + lw, h + lw],
                radii: [0.0; 4],
                color,
                transform: t,
                clip,
            });
        } else {
            // 4 strictly non-overlapping mitered bars (safe for translucent alpha).
            for rect in [
                [x - hw, y - hw, w + lw, lw],
                [x - hw, y + h - hw, w + lw, lw],
                [x - hw, y + hw, lw, h - lw],
                [x + w - hw, y + hw, lw, h - lw],
            ] {
                self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Rect { rect, radii: [0.0; 4], color, transform: t, clip });
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn try_gpu_fill_text(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        font: &Font,
        layout: TextLayout,
        brush: &Brush,
    ) -> bool {
        if !self.gpu_enabled || !self.filters.is_empty() {
            return false;
        }
        let Some(clip) = self.active_gpu_clip() else { return false };
        if self.width() == 0
            || self.height() == 0
            || text.is_empty()
            || self.shadow.is_some()
            || brush.op != Composite::SourceOver
            || !(brush.alpha > 0.0)
            || !(font.size > 0.0 && font.size.is_finite() && font.size <= 256.0)
            || !crate::canvas_gpu::gpu_available()
            || !crate::canvas_gpu::has_canvas_font()
        {
            return false;
        }
        let Paint::Color(c) = brush.paint else { return false };
        let width = geo::text_advance(text, font.size, font.bold, font.mono);
        let squeeze = match max_width {
            Some(m) if width > m && width > 0.0 => m / width,
            _ => 1.0,
        };
        let (ascent, descent) = geo::font_metrics(font.size, font.bold, font.mono);
        let shift = match layout.baseline {
            Baseline::Alphabetic => 0.0,
            Baseline::Top => ascent,
            Baseline::Hanging => ascent * 0.8,
            Baseline::Middle => (ascent - descent) / 2.0,
            Baseline::Ideographic | Baseline::Bottom => -descent,
        };
        let ox = x - layout.align * width * squeeze;
        let oy = y + shift;
        let color = [c[0], c[1], c[2], c[3] * brush.alpha];
        let [a, b, cc, d, e, f] = self.state.transform.0;
        let pure_uniform_scale = b.abs() < 1e-5
            && cc.abs() < 1e-5
            && a > 0.0
            && (a - d).abs() < 1e-4
            && (squeeze - 1.0).abs() < 1e-5
            && font.size * a <= 256.0;
        if pure_uniform_scale {
            self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Text {
                text: text.to_owned(),
                x: ox * a + e,
                y: oy * d + f,
                size: font.size * a,
                bold: font.bold,
                mono: font.mono,
                color,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip,
            });
        } else {
            let place = Transform::translate(ox, oy).then(Transform::scale(squeeze, 1.0));
            let combined = self.state.transform.then(place);
            self.push_gpu_op(crate::canvas_gpu::GpuCanvasOp::Text {
                text: text.to_owned(),
                x: 0.0,
                y: 0.0,
                size: font.size,
                bold: font.bold,
                mono: font.mono,
                color,
                transform: combined.0,
                clip,
            });
        }
        true
    }

    pub fn width(&self) -> usize {
        self.image.width as usize
    }

    pub fn height(&self) -> usize {
        self.image.height as usize
    }

    /// `reset()`: clear the bitmap and forget the path, transform, clip and stack.
    pub fn reset(&mut self) {
        *self = Canvas2D::new(self.image.width, self.image.height);
    }

    // ----- State & Layers ---------------------------------------------------------------

    /// True if at least one `beginLayer()` has not yet been matched by `endLayer()`.
    pub fn has_open_layers(&self) -> bool {
        self.layer_depth > 0
    }

    pub fn save(&mut self) {
        if self.stack.len() < 10_000 {
            self.stack.push(SaveEntry::State(self.state.clone()));
        }
    }

    /// Pop a saved drawing state. Returns `false` (leaving the stack untouched)
    /// when the top of the stack is a `beginLayer()` boundary so the JS binding
    /// can throw `InvalidStateError`.
    pub fn restore(&mut self) -> bool {
        if matches!(self.stack.last(), Some(SaveEntry::Layer(_))) {
            return false;
        }
        if let Some(SaveEntry::State(s)) = self.stack.pop() {
            self.state = s;
        }
        true
    }

    /// Open a Canvas 2D layer (HTML Canvas 2D Layers).
    ///
    /// Saves the current bitmap, transform/clip state, shadow, and context filter,
    /// starts drawing into a fresh transparent bitmap of the same dimensions,
    /// keeps the current transform and path, and resets clip/shadow/filter inside
    /// the layer.
    pub fn begin_layer(&mut self, layer_filter: Vec<CanvasFilterOp>, parent_alpha: f32, parent_op: Composite) {
        if self.stack.len() >= 10_000 {
            return;
        }
        self.ensure_cpu();
        let non_invertible = self.state.transform.invert().is_none();
        let (w, h) = (self.image.width, self.image.height);
        let parent_image = std::mem::replace(
            &mut self.image,
            Image { width: w, height: h, rgba: vec![0; w as usize * h as usize * 4] },
        );
        let saved_state = self.state.clone();
        let saved_shadow = self.shadow.take();
        let saved_filters = std::mem::take(&mut self.filters);
        // Inside the layer, clip is cleared (parent's clip applies on endLayer);
        // transform and current path are preserved.
        self.state.clip = None;
        self.state.gpu_clip = None;
        self.gpu_ops.clear();
        self.gpu_ahead = false;
        self.cpu_dirty_for_gpu = false;
        self.gpu_clear_first = true;
        let alpha = if parent_alpha.is_finite() { parent_alpha.clamp(0.0, 1.0) } else { 1.0 };
        self.stack.push(SaveEntry::Layer(LayerFrame {
            parent_image,
            saved_state,
            saved_shadow,
            saved_filters,
            layer_filter,
            parent_alpha: alpha,
            parent_op,
            non_invertible,
        }));
        self.layer_depth += 1;
        self.mark_dirty();
    }

    /// Close the topmost Canvas 2D layer, compositing it onto its parent bitmap
    /// with the layer filter, parent context filter, parent shadow, parent
    /// `globalAlpha`, parent `globalCompositeOperation`, and parent clip.
    ///
    /// Returns `false` (leaving the stack untouched) when the top of the stack
    /// is not a `beginLayer()` boundary so the JS binding can throw
    /// `InvalidStateError`.
    pub fn end_layer(&mut self) -> bool {
        if !matches!(self.stack.last(), Some(SaveEntry::Layer(_))) {
            return false;
        }
        let Some(SaveEntry::Layer(frame)) = self.stack.pop() else {
            return false;
        };
        self.layer_depth = self.layer_depth.saturating_sub(1);
        self.ensure_cpu();
        let mut layer_img = std::mem::replace(&mut self.image, frame.parent_image);
        self.state = frame.saved_state;
        self.shadow = frame.saved_shadow;
        self.filters = frame.saved_filters;
        if !frame.non_invertible {
            let (w, h) = (self.width(), self.height());
            let clip = self.effective_cpu_clip();
            composite_layer_onto(
                &mut self.image.rgba,
                w,
                h,
                &mut layer_img.rgba,
                &frame.layer_filter,
                &self.filters,
                self.shadow,
                frame.parent_alpha,
                frame.parent_op,
                clip.as_deref().map(Vec::as_slice),
            );
        }
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        self.gpu_ahead = false;
        self.gpu_ops.clear();
        self.mark_dirty();
        true
    }

    /// Return a non-destructive snapshot of the canvas bitmap, compositing any
    /// unclosed layers top-to-bottom onto their parent bitmaps without mutating
    /// the layer stack.
    pub fn snapshot_image(&mut self) -> Image {
        self.ensure_cpu();
        if self.layer_depth == 0 {
            return self.image.clone();
        }
        let mut current = self.image.clone();
        for entry in self.stack.iter().rev() {
            if let SaveEntry::Layer(frame) = entry {
                let mut parent = frame.parent_image.clone();
                if !frame.non_invertible {
                    let (w, h) = (parent.width as usize, parent.height as usize);
                    let clip = Self::effective_cpu_clip_for(&frame.saved_state, w, h);
                    composite_layer_onto(
                        &mut parent.rgba,
                        w,
                        h,
                        &mut current.rgba,
                        &frame.layer_filter,
                        &frame.saved_filters,
                        frame.saved_shadow,
                        frame.parent_alpha,
                        frame.parent_op,
                        clip.as_deref().map(Vec::as_slice),
                    );
                }
                current = parent;
            }
        }
        current
    }

    pub fn transform(&self) -> Transform {
        self.state.transform
    }

    /// `setTransform`; non-finite values are ignored.
    pub fn set_transform(&mut self, t: Transform) {
        if t.0.iter().all(|v| v.is_finite()) {
            self.state.transform = t;
        }
    }

    /// `transform`: multiply the current transform by `t` (applied first).
    pub fn apply_transform(&mut self, t: Transform) {
        if t.0.iter().all(|v| v.is_finite()) {
            self.state.transform = self.state.transform.then(t);
        }
    }

    // ----- Paths ------------------------------------------------------------------------

    /// Set the current path aside and start an empty one (to draw a `Path2D`).
    pub fn push_path(&mut self) {
        if self.saved_paths.len() < 64 {
            self.saved_paths.push((std::mem::take(&mut self.path), self.current.take(), self.start, self.simple_shape.take()));
        } else {
            self.begin_path();
        }
    }

    /// Bring back the path set aside by [`Canvas2D::push_path`].
    pub fn pop_path(&mut self) {
        if let Some((path, current, start, simple_shape)) = self.saved_paths.pop() {
            self.path = path;
            self.current = current;
            self.start = start;
            self.simple_shape = simple_shape;
        }
    }

    /// Append SVG path data (`new Path2D("M0 0 L10 10")`), through the transform.
    pub fn svg_path(&mut self, d: &str) {
        self.simple_shape = None;
        let t = self.state.transform;
        for seg in geo::parse_path(d) {
            let seg = map_seg(seg, t);
            match seg {
                Seg::Move(p) => {
                    self.current = Some(p);
                    self.start = p;
                }
                Seg::Line(p) | Seg::Quad(_, p) | Seg::Cubic(_, _, p) | Seg::ArcSub(_, _, p) => {
                    if self.current.is_none() {
                        self.push(Seg::Move(p));
                        self.start = p;
                    }
                    self.current = Some(p);
                }
                Seg::Close => self.current = Some(self.start),
            }
            self.push(seg);
        }
    }

    pub fn begin_path(&mut self) {
        self.path.clear();
        self.simple_shape = None;
        self.current = None;
    }

    fn push(&mut self, seg: Seg) {
        self.simple_shape = None;
        if self.path.len() < MAX_SEGMENTS {
            self.path.push(seg);
        }
    }

    fn device(&self, x: f32, y: f32) -> Option<Point> {
        (x.is_finite() && y.is_finite()).then(|| self.state.transform.apply(pt(x, y)))
    }

    pub fn move_to(&mut self, x: f32, y: f32) {
        let Some(p) = self.device(x, y) else { return };
        self.push(Seg::Move(p));
        self.current = Some(p);
        self.start = p;
    }

    /// Start a subpath at (x, y) if there is none ("ensure there is a subpath").
    fn ensure_subpath(&mut self, x: f32, y: f32) -> bool {
        if self.current.is_none() {
            self.move_to(x, y);
        }
        self.current.is_some()
    }

    pub fn line_to(&mut self, x: f32, y: f32) {
        let Some(p) = self.device(x, y) else { return };
        if self.current.is_none() {
            return self.move_to(x, y);
        }
        self.push(Seg::Line(p));
        self.current = Some(p);
    }

    pub fn quadratic_curve_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (Some(c), Some(p)) = (self.device(cx, cy), self.device(x, y)) else { return };
        if !self.ensure_subpath(cx, cy) {
            return;
        }
        self.push(Seg::Quad(c, p));
        self.current = Some(p);
    }

    pub fn bezier_curve_to(&mut self, c1x: f32, c1y: f32, c2x: f32, c2y: f32, x: f32, y: f32) {
        let (Some(c1), Some(c2), Some(p)) = (self.device(c1x, c1y), self.device(c2x, c2y), self.device(x, y)) else { return };
        if !self.ensure_subpath(c1x, c1y) {
            return;
        }
        self.push(Seg::Cubic(c1, c2, p));
        self.current = Some(p);
    }

    pub fn close_path(&mut self) {
        if self.current.is_some() {
            self.push(Seg::Close);
            self.current = Some(self.start);
        }
    }

    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        let was_empty = self.path.is_empty();
        self.move_to(x, y);
        self.line_to(x + w, y);
        self.line_to(x + w, y + h);
        self.line_to(x, y + h);
        self.close_path();
        if was_empty && w != 0.0 && h != 0.0 {
            let (rx, rw) = if w < 0.0 { (x + w, -w) } else { (x, w) };
            let (ry, rh) = if h < 0.0 { (y + h, -h) } else { (y, h) };
            self.simple_shape = Some(SimpleShape::RoundRect { rect: [rx, ry, rw, rh], radii: [0.0; 4], transform: self.state.transform.0 });
        }
    }

    /// `roundRect` with per-corner circular radii (top-left, top-right, bottom-right, bottom-left).
    pub fn round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, radii: [f32; 4]) {
        self.round_rect_xy(x, y, w, h, radii, radii);
    }

    /// `roundRect` with independent elliptical `(rx, ry)` radii per corner
    /// (top-left, top-right, bottom-right, bottom-left), per HTML Canvas 2D spec.
    pub fn round_rect_xy(&mut self, x: f32, y: f32, w: f32, h: f32, mut rx: [f32; 4], mut ry: [f32; 4]) {
        if ![x, y, w, h].iter().chain(&rx).chain(&ry).all(|v| v.is_finite()) {
            return;
        }
        let was_empty = self.path.is_empty();
        let flip_x = w < 0.0;
        let flip_y = h < 0.0;
        let (bx, rw) = if flip_x { (x + w, -w) } else { (x, w) };
        let (by, rh) = if flip_y { (y + h, -h) } else { (y, h) };
        for i in 0..4 {
            rx[i] = rx[i].max(0.0);
            ry[i] = ry[i].max(0.0);
        }
        if flip_x {
            rx.swap(0, 1);
            rx.swap(2, 3);
            ry.swap(0, 1);
            ry.swap(2, 3);
        }
        if flip_y {
            rx.swap(0, 3);
            rx.swap(1, 2);
            ry.swap(0, 3);
            ry.swap(1, 2);
        }
        // HTML Canvas 2D spec: scale down radii uniformly if adjacent corners overlap.
        let mut scale = 1.0f32;
        let top = rx[0] + rx[1];
        let right = ry[1] + ry[2];
        let bottom = rx[2] + rx[3];
        let left = ry[3] + ry[0];
        if top > rw && top > 0.0 {
            scale = scale.min(rw / top);
        }
        if right > rh && right > 0.0 {
            scale = scale.min(rh / right);
        }
        if bottom > rw && bottom > 0.0 {
            scale = scale.min(rw / bottom);
        }
        if left > rh && left > 0.0 {
            scale = scale.min(rh / left);
        }
        if scale < 1.0 {
            for i in 0..4 {
                rx[i] *= scale;
                ry[i] *= scale;
            }
        }
        let [tlx, trx, brx, blx] = rx;
        let [tly, try_, bry, bly] = ry;
        let pi64 = std::f64::consts::PI;
        if flip_x ^ flip_y {
            // Negative width OR negative height reverses winding to counter-clockwise.
            self.move_to(bx + tlx, by);
            if tlx > 0.0 && tly > 0.0 {
                self.ellipse(bx + tlx, by + tly, tlx, tly, 0.0, pi64 * 1.5, pi64, true);
            } else {
                self.line_to(bx, by);
            }
            self.line_to(bx, by + rh - bly);
            if blx > 0.0 && bly > 0.0 {
                self.ellipse(bx + blx, by + rh - bly, blx, bly, 0.0, pi64, pi64 * 0.5, true);
            } else {
                self.line_to(bx, by + rh);
            }
            self.line_to(bx + rw - brx, by + rh);
            if brx > 0.0 && bry > 0.0 {
                self.ellipse(bx + rw - brx, by + rh - bry, brx, bry, 0.0, pi64 * 0.5, 0.0, true);
            } else {
                self.line_to(bx + rw, by + rh);
            }
            self.line_to(bx + rw, by + try_);
            if trx > 0.0 && try_ > 0.0 {
                self.ellipse(bx + rw - trx, by + try_, trx, try_, 0.0, 0.0, -pi64 * 0.5, true);
            } else {
                self.line_to(bx + rw, by);
            }
            self.line_to(bx + tlx, by);
            self.close_path();
        } else {
            self.move_to(bx + tlx, by);
            self.line_to(bx + rw - trx, by);
            if trx > 0.0 && try_ > 0.0 {
                self.ellipse(bx + rw - trx, by + try_, trx, try_, 0.0, -pi64 * 0.5, 0.0, false);
            } else {
                self.line_to(bx + rw, by);
            }
            self.line_to(bx + rw, by + rh - bry);
            if brx > 0.0 && bry > 0.0 {
                self.ellipse(bx + rw - brx, by + rh - bry, brx, bry, 0.0, 0.0, pi64 * 0.5, false);
            } else {
                self.line_to(bx + rw, by + rh);
            }
            self.line_to(bx + blx, by + rh);
            if blx > 0.0 && bly > 0.0 {
                self.ellipse(bx + blx, by + rh - bly, blx, bly, 0.0, pi64 * 0.5, pi64, false);
            } else {
                self.line_to(bx, by + rh);
            }
            self.line_to(bx, by + tly);
            if tlx > 0.0 && tly > 0.0 {
                self.ellipse(bx + tlx, by + tly, tlx, tly, 0.0, pi64, pi64 * 1.5, false);
            } else {
                self.line_to(bx, by);
            }
            self.close_path();
        }
        // A new subpath starts at the original (x, y).
        self.move_to(x, y);
        let circular = (tlx - tly).abs() < 1e-4
            && (trx - try_).abs() < 1e-4
            && (brx - bry).abs() < 1e-4
            && (blx - bly).abs() < 1e-4;
        if was_empty && rw > 0.0 && rh > 0.0 && circular {
            self.simple_shape = Some(SimpleShape::RoundRect { rect: [bx, by, rw, rh], radii: rx, transform: self.state.transform.0 });
        }
    }

    pub fn arc(&mut self, x: f32, y: f32, r: f32, start: f64, end: f64, ccw: bool) {
        let was_empty = self.path.is_empty();
        let full = self.ellipse(x, y, r, r, 0.0, start, end, ccw);
        if was_empty && full && [x, y, r].iter().all(|v| v.is_finite()) && r > 0.0 {
            self.simple_shape = Some(SimpleShape::RoundRect {
                rect: [x - r, y - r, 2.0 * r, 2.0 * r],
                radii: [r; 4],
                transform: self.state.transform.0,
            });
        }
    }

    /// `ellipse`: from `start` to `end` (radians) clockwise, or the other way.
    /// Returns `true` when the resulting sweep covers a full circumference.
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse(&mut self, x: f32, y: f32, rx: f32, ry: f32, rotation: f32, start: f64, end: f64, ccw: bool) -> bool {
        if ![x, y, rx, ry, rotation].iter().all(|v| v.is_finite()) || !start.is_finite() || !end.is_finite() || rx < 0.0 || ry < 0.0 {
            return false;
        }
        const TAU64: f64 = std::f64::consts::TAU;
        // Fast path: axis-aligned full clockwise circle/ellipse starting at angle 0 (zero trig calls).
        if rotation == 0.0 && start == 0.0 && !ccw && end >= TAU64 {
            const KAPPA: f32 = 0.552_284_8; // (4/3) * tan(PI / 8)
            let kx = rx * KAPPA;
            let ky = ry * KAPPA;
            let t = self.state.transform;
            let p_r = t.apply(pt(x + rx, y));
            if self.current.is_some() {
                self.push(Seg::Line(p_r));
            } else {
                self.start = p_r;
                self.push(Seg::Move(p_r));
            }
            if self.path.len() + 4 <= MAX_SEGMENTS {
                self.simple_shape = None;
                self.path.push(Seg::Cubic(t.apply(pt(x + rx, y + ky)), t.apply(pt(x + kx, y + ry)), t.apply(pt(x, y + ry))));
                self.path.push(Seg::Cubic(t.apply(pt(x - kx, y + ry)), t.apply(pt(x - rx, y + ky)), t.apply(pt(x - rx, y))));
                self.path.push(Seg::Cubic(t.apply(pt(x - rx, y - ky)), t.apply(pt(x - kx, y - ry)), t.apply(pt(x, y - ry))));
                self.path.push(Seg::Cubic(t.apply(pt(x + kx, y - ry)), t.apply(pt(x + rx, y - ky)), p_r));
            }
            self.current = Some(p_r);
            return true;
        }
        let sweep64 = if start == end {
            0.0
        } else if !ccw && end - start >= TAU64 {
            TAU64
        } else if ccw && start - end >= TAU64 {
            -TAU64
        } else if !ccw {
            let s = (end - start).rem_euclid(TAU64);
            if s == 0.0 { TAU64 } else { s }
        } else {
            let s = (start - end).rem_euclid(TAU64);
            if s == 0.0 { -TAU64 } else { -s }
        };
        let start_norm = start.rem_euclid(TAU64) as f32;
        let sweep = sweep64 as f32;
        let (sin_r, cos_r) = if rotation == 0.0 { (0.0, 1.0) } else { rotation.sin_cos() };
        let eval = |s: f32, c: f32| {
            let (ex, ey) = (rx * c, ry * s);
            let (tx, ty) = (-rx * s, ry * c);
            (
                pt(x + ex * cos_r - ey * sin_r, y + ex * sin_r + ey * cos_r),
                pt(tx * cos_r - ty * sin_r, tx * sin_r + ty * cos_r),
            )
        };
        let (s0, c0) = start_norm.sin_cos();
        let (mut q0, mut t0) = eval(s0, c0);
        if self.current.is_some() {
            self.line_to(q0.x, q0.y);
        } else {
            self.move_to(q0.x, q0.y);
        }
        if sweep == 0.0 {
            return false;
        }
        let pieces = ((sweep.abs() / (PI / 2.0)).ceil() as usize).max(1);
        let step = sweep / pieces as f32;
        let k = 4.0 / 3.0 * (step / 4.0).tan();
        for i in 0..pieces {
            let a1 = start_norm + step * (i + 1) as f32;
            let (s1, c1) = a1.sin_cos();
            let (q3, t1) = eval(s1, c1);
            let (c1p, c2p) = (q0 + t0 * k, q3 - t1 * k);
            self.bezier_curve_to(c1p.x, c1p.y, c2p.x, c2p.y, q3.x, q3.y);
            q0 = q3;
            t0 = t1;
        }
        sweep64.abs() >= TAU64 - 1e-6
    }

    /// `arcTo`: a line towards (x1, y1), rounded into the line to (x2, y2).
    pub fn arc_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, r: f32) {
        if ![x1, y1, x2, y2, r].iter().all(|v| v.is_finite()) || r < 0.0 {
            return;
        }
        if !self.ensure_subpath(x1, y1) {
            return;
        }
        let Some(p0) = self.state.transform.invert().zip(self.current).map(|(inv, c)| inv.apply(c)) else { return };
        let (p1, p2) = (pt(x1, y1), pt(x2, y2));
        let (v1, v2) = (p0 - p1, p2 - p1);
        let l1 = v1.len();
        let l2 = v2.len();
        let cross = v1.x * v2.y - v1.y * v2.x;
        if l1 < 1e-6 || l2 < 1e-6 || r == 0.0 || cross.abs() <= 1e-6 * l1 * l2 {
            return self.line_to(x1, y1);
        }
        let (u1, u2) = (v1 * (1.0 / v1.len()), v2 * (1.0 / v2.len()));
        let theta = u1.dot(u2).clamp(-1.0, 1.0).acos();
        let dist = r / (theta / 2.0).tan();
        let (t1, t2) = (p1 + u1 * dist, p1 + u2 * dist);
        let bisector = u1 + u2;
        let center = p1 + bisector * (r / (theta / 2.0).sin() / bisector.len());
        let a0 = (t1.y - center.y).atan2(t1.x - center.x);
        let a1 = (t2.y - center.y).atan2(t2.x - center.x);
        let mut sweep = a1 - a0;
        if sweep > PI {
            sweep -= TAU;
        } else if sweep < -PI {
            sweep += TAU;
        }
        self.line_to(t1.x, t1.y);
        self.ellipse(center.x, center.y, r, r, 0.0, a0 as f64, (a0 + sweep) as f64, sweep < 0.0);
    }

    /// `isPointInPath`: is the point (in canvas pixels) inside (or on) the current path?
    pub fn is_point_in_path(&self, x: f32, y: f32, rule: FillRule) -> bool {
        if self.path.is_empty() {
            return false;
        }
        thread_local! {
            static FILL_HIT_CACHE: std::cell::RefCell<Option<(Vec<Seg>, Vec<Vec<Point>>, [f32; 4])>> =
                const { std::cell::RefCell::new(None) };
        }
        FILL_HIT_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let hit = cache.as_ref().is_some_and(|(p, _, _)| p == &self.path);
            if !hit {
                let polys: Vec<Vec<Point>> = geo::flatten(&self.path, TOLERANCE).into_iter().map(|l| l.points).collect();
                let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
                for poly in &polys {
                    for p in poly {
                        x0 = x0.min(p.x);
                        y0 = y0.min(p.y);
                        x1 = x1.max(p.x);
                        y1 = y1.max(p.y);
                    }
                }
                *cache = Some((self.path.clone(), polys, [x0, y0, x1, y1]));
            }
            let (_, polys, [x0, y0, x1, y1]) = cache.as_ref().unwrap();
            if x < *x0 - 1e-3 || x > *x1 + 1e-3 || y < *y0 - 1e-3 || y > *y1 + 1e-3 {
                return false;
            }
            if point_on_edges(polys.iter().map(|l| l.as_slice()), x, y) {
                return true;
            }
            let (w, crossings) = winding(polys.iter().map(|l| l.as_slice()), x, y);
            match rule {
                FillRule::NonZero => w != 0,
                FillRule::EvenOdd => crossings % 2 == 1,
            }
        })
    }

    // ----- Drawing ----------------------------------------------------------------------

    /// `fill()`: the current path, with every subpath closed.
    pub fn fill(&mut self, brush: &Brush, rule: FillRule) {
        if let Some(SimpleShape::RoundRect { rect, radii, transform }) = self.simple_shape {
            // A circle drawn while the CPU bitmap is current stays there: its
            // stroke has only a CPU path, and moving to the GPU and back for
            // each point of a scatter chart copies the whole bitmap twice.
            if !self.gpu_ahead && self.try_cpu_fill_circle(rect, radii, transform, brush) {
                return;
            }
            if self.try_gpu_fill_round_rect(rect, radii, transform, brush) {
                return;
            }
            if self.try_cpu_fill_circle(rect, radii, transform, brush) {
                return;
            }
        }
        let polygons: Vec<Vec<Point>> = geo::flatten(&self.path, TOLERANCE).into_iter().map(|l| l.points).collect();
        self.paint(&polygons, rule, brush);
    }

    /// Direct CPU anti-aliased SDF fast path for filling a simple full circle
    /// (axis-aligned translation + uniform scale, solid `SourceOver` brush, optional rect clip, no shadow/filter).
    fn try_cpu_fill_circle(&mut self, rect: [f32; 4], radii: [f32; 4], transform: [f32; 6], brush: &Brush) -> bool {
        if self.shadow.is_some()
            || !self.filters.is_empty()
            || !matches!(brush.op, Composite::SourceOver)
            || !(brush.alpha > 0.0)
        {
            return false;
        }
        let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = self.cpu_rect_clip_bounds() else { return false };
        let Paint::Color(color) = brush.paint else { return false };
        let t = self.state.transform.0;
        if t[1] != 0.0 || t[2] != 0.0 || !(t[0] > 0.0) || (t[0] - t[3]).abs() > 1e-4 || transform != t {
            return false;
        }
        let [rx, ry, rw, rh] = rect;
        if (rw - rh).abs() > 1e-4 || (radii[0] - rw * 0.5).abs() > 1e-4 || rw <= 0.0 {
            return false;
        }
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width(), self.height());
        if w == 0 || h == 0 || clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
            return true;
        }
        let scale = t[0];
        let r = rw * 0.5 * scale;
        let cx = (rx + rw * 0.5) * scale + t[4];
        let cy = (ry + rh * 0.5) * scale + t[5];
        let r_out = r + 0.5;
        let r_in = (r - 0.5).max(0.0);
        let clip_int = (clip_x0.fract() == 0.0 && clip_y0.fract() == 0.0 && clip_x1.fract() == 0.0 && clip_y1.fract() == 0.0)
            || (cx - r_out >= clip_x0 && cx + r_out <= clip_x1 && cy - r_out >= clip_y0 && cy + r_out <= clip_y1);
        let min_y = clip_y0.floor() as usize;
        let max_y = (clip_y1.ceil() as usize).min(h);
        let min_x = clip_x0.floor() as usize;
        let max_x = (clip_x1.ceil() as usize).min(w);
        let solid_x0 = (clip_x0.ceil() as usize).min(w);
        let solid_x1 = (clip_x1.floor() as usize).min(w);
        let y0 = (cy - r_out).floor().max(min_y as f32) as usize;
        let y1 = ((cy + r_out).ceil().max(0.0) as usize).min(max_y);
        if y1 <= y0 {
            return true;
        }
        let base_a = (color[3] * brush.alpha).clamp(0.0, 1.0);
        let src_u8 = [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        ];
        let opaque = base_a >= 1.0;
        let px_opaque = [src_u8[0], src_u8[1], src_u8[2], 255];
        let px32 = u32::from_ne_bytes(px_opaque);
        let r_out_sq = r_out * r_out;
        let r_in_sq = r_in * r_in;
        let base_a_65536 = base_a * 65536.0;
        let rgba = &mut self.image.rgba;
        #[inline(always)]
        #[allow(clippy::too_many_arguments)]
        fn draw_circle_edge(
            row_rgba: &mut [u8],
            sx0: usize,
            sx1: usize,
            cx: f32,
            dy2: f32,
            r_in_sq: f32,
            r_out: f32,
            r_out_sq: f32,
            cy_cov: f32,
            clip_int: bool,
            clip_x0: f32,
            clip_x1: f32,
            opaque: bool,
            px_opaque: [u8; 4],
            color: Rgba,
            src_u8: [u8; 3],
            base_a: f32,
            base_a_65536: f32,
        ) {
            let mut dx = (sx0 as f32 + 0.5) - cx;
            if clip_int && cy_cov >= 1.0 {
                for dst in row_rgba[sx0 * 4..sx1 * 4].chunks_exact_mut(4) {
                    let d2 = dx * dx + dy2;
                    if d2 < r_out_sq {
                        let cov = if d2 <= r_in_sq { 1.0 } else { (r_out - d2.sqrt()).clamp(0.0, 1.0) };
                        if opaque && cov >= 1.0 {
                            dst.copy_from_slice(&px_opaque);
                        } else if dst[3] == 255 {
                            let a = (cov * base_a_65536 + 0.5) as u32;
                            if a > 0 {
                                if a >= 65536 {
                                    dst.copy_from_slice(&px_opaque);
                                } else {
                                    let inv = 65536 - a;
                                    dst[0] = ((src_u8[0] as u32 * a + dst[0] as u32 * inv + 32768) >> 16) as u8;
                                    dst[1] = ((src_u8[1] as u32 * a + dst[1] as u32 * inv + 32768) >> 16) as u8;
                                    dst[2] = ((src_u8[2] as u32 * a + dst[2] as u32 * inv + 32768) >> 16) as u8;
                                }
                            }
                        } else {
                            source_over_pixel_fast(dst, color, src_u8, base_a * cov);
                        }
                    }
                    dx += 1.0;
                }
            } else {
                for (k, dst) in row_rgba[sx0 * 4..sx1 * 4].chunks_exact_mut(4).enumerate() {
                    let d2 = dx * dx + dy2;
                    if d2 < r_out_sq {
                        let mut cov = if d2 <= r_in_sq {
                            cy_cov
                        } else {
                            (r_out - d2.sqrt()).clamp(0.0, 1.0) * cy_cov
                        };
                        if !clip_int {
                            let xf = (sx0 + k) as f32;
                            cov *= (clip_x1.min(xf + 1.0) - clip_x0.max(xf)).clamp(0.0, 1.0);
                        }
                        if cov > 0.0 {
                            if opaque && cov >= 1.0 {
                                dst.copy_from_slice(&px_opaque);
                            } else if dst[3] == 255 {
                                let a = (cov * base_a_65536 + 0.5) as u32;
                                if a > 0 {
                                    if a >= 65536 {
                                        dst.copy_from_slice(&px_opaque);
                                    } else {
                                        let inv = 65536 - a;
                                        dst[0] = ((src_u8[0] as u32 * a + dst[0] as u32 * inv + 32768) >> 16) as u8;
                                        dst[1] = ((src_u8[1] as u32 * a + dst[1] as u32 * inv + 32768) >> 16) as u8;
                                        dst[2] = ((src_u8[2] as u32 * a + dst[2] as u32 * inv + 32768) >> 16) as u8;
                                    }
                                }
                            } else {
                                source_over_pixel_fast(dst, color, src_u8, base_a * cov);
                            }
                        }
                    }
                    dx += 1.0;
                }
            }
        }
        for y in y0..y1 {
            let cy_cov = if clip_int { 1.0 } else { (clip_y1.min(y as f32 + 1.0) - clip_y0.max(y as f32)).clamp(0.0, 1.0) };
            if cy_cov <= 0.0 {
                continue;
            }
            let dy = (y as f32 + 0.5) - cy;
            let dy2 = dy * dy;
            if dy2 >= r_out_sq {
                continue;
            }
            let outer_dx = (r_out_sq - dy2).sqrt();
            let lx0 = ((cx - outer_dx).floor().max(min_x as f32) as usize).min(max_x);
            let lx1 = ((cx + outer_dx).ceil().max(min_x as f32) as usize).min(max_x);
            if lx1 <= lx0 {
                continue;
            }
            let row = y * w * 4;
            let row_rgba = &mut rgba[row..row + w * 4];
            if dy2 < r_in_sq && cy_cov >= 1.0 && solid_x1 > solid_x0 {
                let inner_dx = (r_in_sq - dy2).sqrt();
                let ix0 = ((cx - inner_dx - 0.5).ceil().max(solid_x0 as f32) as usize).clamp(lx0, lx1);
                let ix1_raw = (cx + inner_dx - 0.5).floor() + 1.0;
                let ix1 = (ix1_raw.max(0.0) as usize).min(solid_x1).clamp(ix0, lx1);
                if ix0 > lx0 {
                    draw_circle_edge(row_rgba, lx0, ix0, cx, dy2, r_in_sq, r_out, r_out_sq, cy_cov, clip_int, clip_x0, clip_x1, opaque, px_opaque, color, src_u8, base_a, base_a_65536);
                }
                if ix1 > ix0 {
                    let start = ix0 * 4;
                    let end = ix1 * 4;
                    if opaque {
                        let (pre, mid, suf) = unsafe { row_rgba[start..end].align_to_mut::<u32>() };
                        if pre.is_empty() && suf.is_empty() {
                            mid.fill(px32);
                        } else {
                            for dst in row_rgba[start..end].chunks_exact_mut(4) {
                                dst.copy_from_slice(&px_opaque);
                            }
                        }
                    } else {
                        blend_solid_span_fast(&mut row_rgba[start..end], color, src_u8, base_a);
                    }
                }
                if lx1 > ix1 {
                    draw_circle_edge(row_rgba, ix1, lx1, cx, dy2, r_in_sq, r_out, r_out_sq, cy_cov, clip_int, clip_x0, clip_x1, opaque, px_opaque, color, src_u8, base_a, base_a_65536);
                }
            } else {
                draw_circle_edge(row_rgba, lx0, lx1, cx, dy2, r_in_sq, r_out, r_out_sq, cy_cov, clip_int, clip_x0, clip_x1, opaque, px_opaque, color, src_u8, base_a, base_a_65536);
            }
        }
        self.mark_dirty();
        true
    }

    /// `stroke()`: the current path's outline, worked out in user space.
    pub fn stroke(&mut self, brush: &Brush, line: &LineStyle) {
        if self.try_cpu_stroke_circle(brush, line) {
            return;
        }
        if self.try_cpu_stroke_axis_line(brush, line) {
            return;
        }
        if self.try_cpu_stroke_fast(brush, line) {
            return;
        }
        let path = std::mem::take(&mut self.path);
        self.stroke_segments(&path, brush, line);
        self.path = path;
    }

    /// Zero-allocation CPU fast path for stroking non-dashed `SourceOver`
    /// solid-color paths with identity or uniform-scale+translate transform
    /// and Butt/Square caps + Miter/Bevel joins (Canvas 2D defaults). Emits
    /// segment quads and join polygons directly into `self.scratch_mask` on
    /// the stack and blends row-by-row without allocating intermediate
    /// `Vec<Vec<Point>>` or `Coverage`.
    fn try_cpu_stroke_fast(&mut self, brush: &Brush, line: &LineStyle) -> bool {
        let t = self.state.transform.0;
        let uniform_scale_translate = t[1] == 0.0 && t[2] == 0.0 && t[0] > 0.0 && (t[0] - t[3]).abs() <= 1e-4;
        if self.shadow.is_some()
            || !self.filters.is_empty()
            || !matches!(brush.op, Composite::SourceOver)
            || !line.dash.is_empty()
            || matches!(line.cap, Cap::Round)
            || matches!(line.join, Join::Round)
            || !(line.width > 0.0 && line.width.is_finite())
            || !(brush.alpha > 0.0)
            || !uniform_scale_translate
            || self.path.is_empty()
        {
            return false;
        }
        let solid_color = match brush.paint {
            Paint::Color(src) => {
                if !(src[3] * brush.alpha > 0.0) {
                    return true;
                }
                Some(src)
            }
            _ => None,
        };
        let inv = if solid_color.is_none() {
            let Some(inv) = self.state.transform.invert() else { return false };
            inv
        } else {
            Transform::IDENTITY
        };
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width(), self.height());
        if w == 0 || h == 0 {
            return true;
        }
        let scale = t[0];
        let dev_lw = line.width * scale;
        let hw = dev_lw * 0.5;
        let tolerance = (TOLERANCE / (1.0 + dev_lw * 0.25)).max(1e-4);
        let pieces = |len: f32| ((len / tolerance).sqrt().ceil() as usize).clamp(1, 200);

        // Flatten path subpaths into `self.scratch_pts`, recording `(start, len, closed)`.
        let mut pts = std::mem::take(&mut self.scratch_pts);
        pts.clear();
        let mut subpaths: [(usize, usize, bool); 8] = [(0, 0, false); 8];
        let mut sub_vec: Vec<(usize, usize, bool)> = Vec::new();
        let mut sub_count = 0usize;
        let mut push_sub = |s: usize, e: usize, closed: bool| {
            let len = e - s;
            if len == 0 {
                return;
            }
            if sub_vec.is_empty() && sub_count < subpaths.len() {
                subpaths[sub_count] = (s, len, closed);
                sub_count += 1;
            } else {
                if sub_vec.is_empty() {
                    sub_vec.extend_from_slice(&subpaths[..sub_count]);
                }
                sub_vec.push((s, len, closed));
            }
        };
        let mut cur_start = 0usize;
        let mut has_open = false;
        let mut cur = pt(0.0, 0.0);
        let mut start = cur;
        let push_dedup = |pts: &mut Vec<Point>, sub_s: usize, p: Point| {
            if pts.len() == sub_s || (p - pts[pts.len() - 1]).len() > 1e-5 {
                pts.push(p);
            }
        };
        for &seg in &self.path {
            match seg {
                Seg::Move(p) => {
                    if has_open {
                        push_sub(cur_start, pts.len(), false);
                    }
                    cur_start = pts.len();
                    pts.push(p);
                    has_open = true;
                    cur = p;
                    start = p;
                }
                Seg::Close => {
                    if has_open {
                        if pts.len() - cur_start > 1 && (pts[cur_start] - pts[pts.len() - 1]).len() <= 1e-5 {
                            pts.pop();
                        }
                        push_sub(cur_start, pts.len(), true);
                    }
                    cur = start;
                    cur_start = pts.len();
                    pts.push(start);
                    has_open = true;
                }
                Seg::Line(p) => {
                    if !has_open {
                        cur_start = pts.len();
                        pts.push(cur);
                        has_open = true;
                    }
                    push_dedup(&mut pts, cur_start, p);
                    cur = p;
                }
                Seg::Quad(c, p) => {
                    if !has_open {
                        cur_start = pts.len();
                        pts.push(cur);
                        has_open = true;
                    }
                    // Exact quadratic Bezier chord-error bound: max error = ||p0 - 2c + p2|| / (8 n^2).
                    let d2 = pt(cur.x - 2.0 * c.x + p.x, cur.y - 2.0 * c.y + p.y).len();
                    let n = ((d2 / (8.0 * tolerance)).sqrt().ceil() as usize).clamp(1, 200);
                    let inv_n = 1.0 / n as f32;
                    for k in 1..=n {
                        let t = k as f32 * inv_n;
                        let q = cur.lerp(c, t).lerp(c.lerp(p, t), t);
                        push_dedup(&mut pts, cur_start, q);
                    }
                    cur = p;
                }
                Seg::Cubic(c1, c2, p) | Seg::ArcSub(c1, c2, p) => {
                    if !has_open {
                        cur_start = pts.len();
                        pts.push(cur);
                        has_open = true;
                    }
                    let n = pieces(((c1 - cur).len() + (c2 - c1).len() + (p - c2).len()) * 0.375);
                    let inv_n = 1.0 / n as f32;
                    for k in 1..=n {
                        let t = k as f32 * inv_n;
                        let (a, b, c) = (cur.lerp(c1, t), c1.lerp(c2, t), c2.lerp(p, t));
                        let q = a.lerp(b, t).lerp(b.lerp(c, t), t);
                        push_dedup(&mut pts, cur_start, q);
                    }
                    cur = p;
                }
            }
        }
        if has_open {
            push_sub(cur_start, pts.len(), false);
        }
        let subs: &[(usize, usize, bool)] = if sub_vec.is_empty() { &subpaths[..sub_count] } else { &sub_vec };
        // Compute tight bounding box across all valid (>= 2 pts) subpaths.
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut any = false;
        for &(s, len, _) in subs {
            if len < 2 {
                continue;
            }
            any = true;
            for &p in &pts[s..s + len] {
                x0 = x0.min(p.x);
                y0 = y0.min(p.y);
                x1 = x1.max(p.x);
                y1 = y1.max(p.y);
            }
        }
        if !any {
            self.scratch_pts = pts;
            return true;
        }
        // Pre-check whether every active subpath qualifies for the smooth thin ribbon
        // so we can use a tight bounding-box pad (`hw * 1.5 + 1.0`) instead of `hw * miter_limit`.
        let mut all_smooth_ribbon = matches!(line.cap, Cap::Butt) && hw <= 2.0;
        if all_smooth_ribbon {
            for &(s, len, closed) in subs {
                if len < 2 {
                    continue;
                }
                if closed || len > 64 {
                    all_smooth_ribbon = false;
                    break;
                }
                let sp = &pts[s..s + len];
                for i in 1..len - 1 {
                    let d0 = sp[i] - sp[i - 1];
                    let d1 = sp[i + 1] - sp[i];
                    if d0.dot(d1) <= 0.0 {
                        all_smooth_ribbon = false;
                        break;
                    }
                }
                if !all_smooth_ribbon {
                    break;
                }
            }
        }
        let pad = if all_smooth_ribbon {
            hw * 2.0 + 1.0
        } else {
            hw * if matches!(line.join, Join::Miter) { line.miter_limit.max(1.0) } else { 1.42 } + 1.0
        };
        let mut bx0 = (x0 - pad).floor().max(0.0) as usize;
        let mut by0 = (y0 - pad).floor().max(0.0) as usize;
        let mut bx1 = ((x1 + pad).ceil().max(0.0) as usize).min(w);
        let mut by1 = ((y1 + pad).ceil().max(0.0) as usize).min(h);
        let mask_clip = self.state.clip.clone();
        let rect_clip = if mask_clip.is_none() { self.state.gpu_clip } else { None };
        if let Some((crect, _)) = rect_clip {
            bx0 = bx0.max(crect[0].floor().max(0.0) as usize);
            by0 = by0.max(crect[1].floor().max(0.0) as usize);
            bx1 = bx1.min(((crect[0] + crect[2]).ceil().max(0.0) as usize).min(w));
            by1 = by1.min(((crect[1] + crect[3]).ceil().max(0.0) as usize).min(h));
        }
        if bx1 <= bx0 || by1 <= by0 {
            self.scratch_pts = pts;
            return true;
        }
        let (mw, mh) = (bx1 - bx0, by1 - by0);
        let offset = pt(bx0 as f32, by0 as f32);
        self.scratch_mask.reset(mw, mh);
        let normal = |a: Point, b: Point| {
            let d = b - a;
            let l = d.len().max(1e-9);
            pt(-d.y / l, d.x / l) * hw
        };
        let emit_oriented = |mask: &mut Mask, poly: &mut [Point]| {
            let mut area = 0.0f32;
            let m = poly.len();
            for i in 0..m {
                let a = poly[i];
                let b = poly[if i + 1 < m { i + 1 } else { 0 }];
                area += a.x * b.y - b.x * a.y;
            }
            if area < 0.0 {
                poly.reverse();
            }
            mask.polygon_offset(poly, offset);
        };
        for &(s, len, closed) in subs {
            if len < 2 {
                continue;
            }
            let sp = &pts[s..s + len];
            let n = sp.len();
            // Fast single-ribbon closed polygon for open smooth thin polylines
            // (e.g. quadratic Bezier strokes with Butt caps): emits `2 * n` edges
            // instead of `7 * n - 10` overlapping quad + join edges.
            let mut used_ribbon = false;
            if !closed && matches!(line.cap, Cap::Butt) && hw <= 2.0 && n >= 2 && n <= 64 {
                let mut smooth = true;
                for i in 1..n - 1 {
                    let d0 = sp[i] - sp[i - 1];
                    let d1 = sp[i + 1] - sp[i];
                    if d0.dot(d1) <= 0.0 {
                        smooth = false;
                        break;
                    }
                }
                if smooth {
                    let mut seg_n = [pt(0.0, 0.0); 64];
                    for i in 0..n - 1 {
                        seg_n[i] = normal(sp[i], sp[i + 1]);
                    }
                    let mut ribbon = [pt(0.0, 0.0); 128];
                    ribbon[0] = sp[0] + seg_n[0];
                    ribbon[2 * n - 1] = sp[0] - seg_n[0];
                    for i in 1..n - 1 {
                        let a = seg_n[i - 1];
                        let b = seg_n[i];
                        let denom = hw * hw + a.dot(b);
                        let m = if denom > hw * hw * 0.25 {
                            let mv = (a + b) * (hw * hw / denom);
                            if mv.len() / hw <= line.miter_limit { mv } else { (a + b) * 0.5 }
                        } else {
                            (a + b) * 0.5
                        };
                        ribbon[i] = sp[i] + m;
                        ribbon[2 * n - 1 - i] = sp[i] - m;
                    }
                    ribbon[n - 1] = sp[n - 1] + seg_n[n - 2];
                    ribbon[n] = sp[n - 1] - seg_n[n - 2];
                    emit_oriented(&mut self.scratch_mask, &mut ribbon[..2 * n]);
                    used_ribbon = true;
                }
            }
            if used_ribbon {
                continue;
            }
            let segs = if closed { n } else { n - 1 };
            for i in 0..segs {
                let (a, b) = (sp[i], sp[(i + 1) % n]);
                let nm = normal(a, b);
                let mut quad = [a + nm, b + nm, b - nm, a - nm];
                emit_oriented(&mut self.scratch_mask, &mut quad);
            }
            let (j_start, j_end) = if closed { (0, n) } else { (1, n - 1) };
            for i in j_start..j_end {
                let (prev, v, next) = (sp[(i + n - 1) % n], sp[i], sp[(i + 1) % n]);
                let (d0, d1) = (v - prev, next - v);
                let cross = d0.x * d1.y - d0.y * d1.x;
                if cross.abs() <= 1e-6 {
                    continue;
                }
                let sgn = if cross > 0.0 { -1.0f32 } else { 1.0f32 };
                let (n0, n1) = (normal(prev, v), normal(v, next));
                let (a, b) = (n0 * sgn, n1 * sgn);
                let denom = hw * hw + a.dot(b);
                if matches!(line.join, Join::Miter) && denom > 1e-6 {
                    let m = (a + b) * (hw * hw / denom);
                    if m.len() / hw <= line.miter_limit {
                        let mut poly = [v, v + a, v + m, v + b];
                        emit_oriented(&mut self.scratch_mask, &mut poly);
                        continue;
                    }
                }
                let mut poly = [v, v + a, v + b];
                emit_oriented(&mut self.scratch_mask, &mut poly);
            }
            if !closed && matches!(line.cap, Cap::Square) {
                for (end, toward) in [(sp[0], sp[1]), (sp[n - 1], sp[n - 2])] {
                    let d = end - toward;
                    let d = d * (hw / d.len().max(1e-9));
                    let nm = pt(-d.y, d.x);
                    let mut quad = [end + nm, end + nm + d, end - nm + d, end - nm];
                    emit_oriented(&mut self.scratch_mask, &mut quad);
                }
            }
        }
        self.scratch_pts = pts;

        let rect_clip_exact = rect_clip.is_some_and(|(crect, cradii)| {
            cradii == [0.0; 4]
                && (bx0 as f32) >= crect[0]
                && (bx1 as f32) <= crect[0] + crect[2]
                && (by0 as f32) >= crect[1]
                && (by1 as f32) <= crect[1] + crect[3]
        });
        let no_clip = mask_clip.is_none() && (rect_clip.is_none() || rect_clip_exact);
        let rgba = &mut self.image.rgba;
        if let Some(src) = solid_color {
            let base_a = src[3] * brush.alpha;
            let src_u8 = [
                (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            ];
            let base_a_65536 = base_a * 65536.0;
            if no_clip {
                for my in 0..mh {
                    let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                    let y = by0 + my;
                    let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                    let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                    let mut sum = 0.0f32;
                    for (i, &da) in acc_row.iter().enumerate() {
                        sum += da;
                        let cov = sum.abs();
                        // Skip zero and sub-1/512 floating-point drift (always rounds to 0/255 alpha).
                        if cov < (1.0 / 512.0) {
                            continue;
                        }
                        let cov = cov.min(1.0);
                        let dst = &mut dst_row[i * 4..i * 4 + 4];
                        if dst[3] == 255 {
                            let a = (cov * base_a_65536 + 0.5) as u32;
                            if a >= 65536 {
                                dst[0] = src_u8[0];
                                dst[1] = src_u8[1];
                                dst[2] = src_u8[2];
                            } else if a > 0 {
                                let inv = 65536 - a;
                                dst[0] = ((src_u8[0] as u32 * a + dst[0] as u32 * inv + 32768) >> 16) as u8;
                                dst[1] = ((src_u8[1] as u32 * a + dst[1] as u32 * inv + 32768) >> 16) as u8;
                                dst[2] = ((src_u8[2] as u32 * a + dst[2] as u32 * inv + 32768) >> 16) as u8;
                            }
                        } else {
                            let sa = (base_a * cov).min(1.0);
                            source_over_pixel_fast(dst, src, src_u8, sa);
                        }
                    }
                    self.scratch_mask.clear_row(my);
                }
            } else {
                for my in 0..mh {
                    let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                    let y = by0 + my;
                    let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                    let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                    let mut sum = 0.0f32;
                    for (i, &da) in acc_row.iter().enumerate() {
                        sum += da;
                        let cov = sum.abs();
                        if cov < (1.0 / 512.0) {
                            continue;
                        }
                        let cov = cov.min(1.0);
                        let x = bx0 + sx0 + i;
                        let clip_cov = if let Some(ref cm) = mask_clip {
                            cm[y * w + x]
                        } else if let Some((crect, cradii)) = rect_clip {
                            Self::gpu_clip_cov_at(crect, cradii, x, y)
                        } else {
                            1.0
                        };
                        if clip_cov <= 0.0 {
                            continue;
                        }
                        let dst = &mut dst_row[i * 4..i * 4 + 4];
                        if dst[3] == 255 {
                            let a = (cov * clip_cov * base_a_65536 + 0.5) as u32;
                            if a >= 65536 {
                                dst[0] = src_u8[0];
                                dst[1] = src_u8[1];
                                dst[2] = src_u8[2];
                            } else if a > 0 {
                                let inv = 65536 - a;
                                dst[0] = ((src_u8[0] as u32 * a + dst[0] as u32 * inv + 32768) >> 16) as u8;
                                dst[1] = ((src_u8[1] as u32 * a + dst[1] as u32 * inv + 32768) >> 16) as u8;
                                dst[2] = ((src_u8[2] as u32 * a + dst[2] as u32 * inv + 32768) >> 16) as u8;
                            }
                        } else {
                            let sa = (base_a * cov).min(1.0) * clip_cov;
                            source_over_pixel_fast(dst, src, src_u8, sa);
                        }
                    }
                    self.scratch_mask.clear_row(my);
                }
            }
        } else {
            let sampler = Sampler::new(&brush.paint, inv);
            let alpha = brush.alpha;
            for my in 0..mh {
                let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                let y = by0 + my;
                let fy = y as f32 + 0.5;
                let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                let mut sum = 0.0f32;
                for (i, &da) in acc_row.iter().enumerate() {
                    sum += da;
                    let cov = sum.abs();
                    if cov < (1.0 / 512.0) {
                        continue;
                    }
                    let cov = cov.min(1.0);
                    let x = bx0 + sx0 + i;
                    let clip_cov = if no_clip {
                        1.0
                    } else if let Some(ref cm) = mask_clip {
                        cm[y * w + x]
                    } else if let Some((crect, cradii)) = rect_clip {
                        Self::gpu_clip_cov_at(crect, cradii, x, y)
                    } else {
                        1.0
                    };
                    if clip_cov <= 0.0 {
                        continue;
                    }
                    let src = sampler.at(x as f32 + 0.5, fy);
                    let sa = (src[3] * alpha * cov).min(1.0) * clip_cov;
                    if !(sa > 0.0) {
                        continue;
                    }
                    let src_u8 = [
                        (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    ];
                    let dst = &mut dst_row[i * 4..i * 4 + 4];
                    source_over_pixel_fast(dst, src, src_u8, sa);
                }
                self.scratch_mask.clear_row(my);
            }
        }
        self.mark_dirty();
        true
    }

    /// Direct CPU fast path for stroking a single axis-aligned horizontal/vertical
    /// segment (gridlines, axes, ticks) as an exact anti-aliased device rectangle.
    fn try_cpu_stroke_axis_line(&mut self, brush: &Brush, line: &LineStyle) -> bool {
        if self.path.len() != 2
            || !line.dash.is_empty()
            || !(line.width > 0.0 && line.width.is_finite())
            || matches!(line.cap, Cap::Round)
            || self.shadow.is_some()
            || !self.filters.is_empty()
            || !matches!(brush.op, Composite::SourceOver)
            || !(brush.alpha > 0.0)
        {
            return false;
        }
        let (Seg::Move(p0), Seg::Line(p1)) = (self.path[0], self.path[1]) else { return false };
        let t = self.state.transform.0;
        if t[1] != 0.0 || t[2] != 0.0 || !(t[0] > 0.0) || !(t[3] > 0.0) {
            return false;
        }
        let horiz = (p0.y - p1.y).abs() < 1e-5 && (p0.x - p1.x).abs() > 1e-5;
        let vert = (p0.x - p1.x).abs() < 1e-5 && (p0.y - p1.y).abs() > 1e-5;
        if !horiz && !vert {
            return false;
        }
        let (ax0, ay0, ax1, ay1) = if horiz {
            let hw = line.width * 0.5 * t[3];
            let ext = if matches!(line.cap, Cap::Square) { line.width * 0.5 * t[0] } else { 0.0 };
            (p0.x.min(p1.x) - ext, p0.y - hw, p0.x.max(p1.x) + ext, p0.y + hw)
        } else {
            let hw = line.width * 0.5 * t[0];
            let ext = if matches!(line.cap, Cap::Square) { line.width * 0.5 * t[3] } else { 0.0 };
            (p0.x - hw, p0.y.min(p1.y) - ext, p0.x + hw, p0.y.max(p1.y) + ext)
        };
        self.try_cpu_fill_device_rect(ax0, ay0, ax1, ay1, brush)
    }

    /// Direct CPU anti-aliased SDF fast path for stroking a simple full circle
    /// (axis-aligned translation + uniform scale, solid `SourceOver` brush, optional rect clip, no shadow/filter/dash).
    fn try_cpu_stroke_circle(&mut self, brush: &Brush, line: &LineStyle) -> bool {
        if self.shadow.is_some()
            || !self.filters.is_empty()
            || !matches!(brush.op, Composite::SourceOver)
            || !matches!(line.cap, Cap::Butt)
            || !line.dash.is_empty()
            || !(line.width > 0.0 && line.width.is_finite())
            || !(brush.alpha > 0.0)
        {
            return false;
        }
        let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = self.cpu_rect_clip_bounds() else { return false };
        let Paint::Color(color) = brush.paint else { return false };
        let t = self.state.transform.0;
        if t[1] != 0.0 || t[2] != 0.0 || !(t[0] > 0.0) || (t[0] - t[3]).abs() > 1e-4 {
            return false;
        }
        let Some(SimpleShape::RoundRect { rect: [rx, ry, rw, rh], radii, transform }) = self.simple_shape else {
            return false;
        };
        if transform != t || (rw - rh).abs() > 1e-4 || (radii[0] - rw * 0.5).abs() > 1e-4 {
            return false;
        }
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width(), self.height());
        if w == 0 || h == 0 || clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
            return true;
        }
        let scale = t[0];
        let r = rw * 0.5 * scale;
        let cx = (rx + rw * 0.5) * scale + t[4];
        let cy = (ry + rh * 0.5) * scale + t[5];
        let hw = line.width * 0.5 * scale;
        let r_max = r + hw + 0.5;
        let r_min = (r - hw - 0.5).max(0.0);
        let clip_int = clip_x0.fract() == 0.0 && clip_y0.fract() == 0.0 && clip_x1.fract() == 0.0 && clip_y1.fract() == 0.0;
        let min_y = clip_y0.floor() as usize;
        let max_y = (clip_y1.ceil() as usize).min(h);
        let min_x = clip_x0.floor() as usize;
        let max_x = (clip_x1.ceil() as usize).min(w);
        let y0 = (cy - r_max).floor().max(min_y as f32) as usize;
        let y1 = ((cy + r_max).ceil().max(0.0) as usize).min(max_y);
        if y1 <= y0 {
            return true;
        }
        let base_a = (color[3] * brush.alpha).clamp(0.0, 1.0);
        let src_u8 = [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        ];
        let r_max_sq = r_max * r_max;
        let r_min_sq = r_min * r_min;
        let hw_plus = hw + 0.5;
        let rgba = &mut self.image.rgba;
        for y in y0..y1 {
            let cy_cov = if clip_int { 1.0 } else { (clip_y1.min(y as f32 + 1.0) - clip_y0.max(y as f32)).clamp(0.0, 1.0) };
            if cy_cov <= 0.0 {
                continue;
            }
            let dy = (y as f32 + 0.5) - cy;
            let dy2 = dy * dy;
            if dy2 >= r_max_sq {
                continue;
            }
            let outer_dx = (r_max_sq - dy2).sqrt();
            let lx0 = ((cx - outer_dx).floor().max(min_x as f32) as usize).min(max_x);
            let lx1 = ((cx + outer_dx).ceil().max(min_x as f32) as usize).min(max_x);
            if lx1 <= lx0 {
                continue;
            }
            let row = y * w * 4;
            let mut draw_span = |sx0: usize, sx1: usize| {
                let mut dx = (sx0 as f32 + 0.5) - cx;
                for x in sx0..sx1 {
                    let d2 = dx * dx + dy2;
                    if d2 <= r_max_sq && d2 >= r_min_sq {
                        let dist = (d2.sqrt() - r).abs();
                        let mut cov = (hw_plus - dist).min(1.0) * cy_cov;
                        if !clip_int && cov > 0.0 {
                            let xf = x as f32;
                            cov *= (clip_x1.min(xf + 1.0) - clip_x0.max(xf)).clamp(0.0, 1.0);
                        }
                        if cov > 0.0 {
                            let i = row + x * 4;
                            source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, base_a * cov);
                        }
                    }
                    dx += 1.0;
                }
            };
            if dy2 < r_min_sq {
                let inner_dx = (r_min_sq - dy2).sqrt();
                let ix0 = ((cx - inner_dx).ceil().max(min_x as f32) as usize).clamp(lx0, lx1);
                let ix1 = ((cx + inner_dx - 0.5).floor().max(0.0) as usize).clamp(ix0, lx1);
                if ix0 > lx0 {
                    draw_span(lx0, ix0);
                }
                if lx1 > ix1 {
                    draw_span(ix1, lx1);
                }
            } else {
                draw_span(lx0, lx1);
            }
        }
        self.mark_dirty();
        true
    }

    fn stroke_segments(&mut self, segs: &[Seg], brush: &Brush, line: &LineStyle) {
        let polygons = self.stroke_outline(segs, line);
        self.paint(&polygons, FillRule::NonZero, brush);
    }

    /// The outline of a stroke of device-space segments, as device-space
    /// polygons whose nonzero union is the stroke.
    fn stroke_outline(&self, segs: &[Seg], line: &LineStyle) -> Vec<Vec<Point>> {
        let t = self.state.transform;
        let Some(inv) = t.invert() else { return Vec::new() };
        if !(line.width > 0.0 && line.width.is_finite()) {
            return Vec::new();
        }
        let user: Vec<Seg> = segs.iter().map(|s| map_seg(*s, inv)).collect();
        let scale = t.scale_factor().max(1e-4);
        let dev_lw = line.width * scale;
        let tolerance = (TOLERANCE / scale / (1.0 + dev_lw * 0.25)).max(1e-5);
        let mut lines = geo::flatten(&user, tolerance);
        // HTML Canvas 2D "trace a path": prune zero-length segments and
        // empty/zero-length subpaths before dashing and stroking.
        for l in &mut lines {
            let mut dedup: Vec<Point> = Vec::with_capacity(l.points.len());
            for &p in &l.points {
                if dedup.last().is_none_or(|&q| (p - q).len() > 1e-5) {
                    dedup.push(p);
                }
            }
            if l.closed && dedup.len() > 1 && (dedup[0] - dedup[dedup.len() - 1]).len() <= 1e-5 {
                dedup.pop();
            }
            l.points = dedup;
        }
        lines.retain(|l| l.points.len() >= 2);
        if lines.is_empty() {
            return Vec::new();
        }
        if !line.dash.is_empty() {
            lines = geo::dash(&lines, &line.dash, line.dash_offset);
        }
        let style = StrokeStyle { width: line.width, join: line.join, cap: line.cap, miter_limit: line.miter_limit };
        geo::stroke(&lines, &style, tolerance).into_iter().map(|p| p.into_iter().map(|q| t.apply(q)).collect()).collect()
    }

    /// `isPointInStroke`: would stroking the current path cover the point?
    pub fn is_point_in_stroke(&self, x: f32, y: f32, line: &LineStyle) -> bool {
        if self.path.is_empty() || !(line.width > 0.0) {
            return false;
        }
        #[derive(PartialEq)]
        struct StrokeHitKey {
            path: Vec<Seg>,
            transform: [u32; 6],
            width: u32,
            cap: Cap,
            join: Join,
            miter_limit: u32,
            dash_offset: u32,
            dash: Vec<u32>,
        }
        thread_local! {
            static STROKE_HIT_CACHE: std::cell::RefCell<Option<(StrokeHitKey, Vec<Vec<Point>>, [f32; 4])>> =
                const { std::cell::RefCell::new(None) };
        }
        let t = self.state.transform.0;
        let t_bits = [t[0].to_bits(), t[1].to_bits(), t[2].to_bits(), t[3].to_bits(), t[4].to_bits(), t[5].to_bits()];
        STROKE_HIT_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let hit = cache.as_ref().is_some_and(|(k, _, _)| {
                k.transform == t_bits
                    && k.width == line.width.to_bits()
                    && k.cap == line.cap
                    && k.join == line.join
                    && k.miter_limit == line.miter_limit.to_bits()
                    && k.dash_offset == line.dash_offset.to_bits()
                    && k.dash.len() == line.dash.len()
                    && k.dash.iter().zip(line.dash.iter()).all(|(a, b)| *a == b.to_bits())
                    && k.path == self.path
            });
            if !hit {
                let polygons = self.stroke_outline(&self.path, line);
                let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
                for poly in &polygons {
                    for p in poly {
                        x0 = x0.min(p.x);
                        y0 = y0.min(p.y);
                        x1 = x1.max(p.x);
                        y1 = y1.max(p.y);
                    }
                }
                let key = StrokeHitKey {
                    path: self.path.clone(),
                    transform: t_bits,
                    width: line.width.to_bits(),
                    cap: line.cap,
                    join: line.join,
                    miter_limit: line.miter_limit.to_bits(),
                    dash_offset: line.dash_offset.to_bits(),
                    dash: line.dash.iter().map(|v| v.to_bits()).collect(),
                };
                *cache = Some((key, polygons, [x0, y0, x1, y1]));
            }
            let (_, polygons, [x0, y0, x1, y1]) = cache.as_ref().unwrap();
            if x < *x0 - 1e-3 || x > *x1 + 1e-3 || y < *y0 - 1e-3 || y > *y1 + 1e-3 {
                return false;
            }
            point_on_edges(polygons.iter().map(|p| p.as_slice()), x, y) || winding(polygons.iter().map(|p| p.as_slice()), x, y).0 != 0
        })
    }

    fn rect_path(&self, x: f32, y: f32, w: f32, h: f32) -> Vec<Seg> {
        let t = self.state.transform;
        let p = |x: f32, y: f32| t.apply(pt(x, y));
        vec![Seg::Move(p(x, y)), Seg::Line(p(x + w, y)), Seg::Line(p(x + w, y + h)), Seg::Line(p(x, y + h)), Seg::Close]
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, brush: &Brush) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w == 0.0 || h == 0.0 {
            return;
        }
        if self.try_gpu_fill_rect(x, y, w, h, brush) {
            return;
        }
        if self.try_cpu_fill_rect(x, y, w, h, brush) {
            return;
        }
        let polygons: Vec<Vec<Point>> = geo::flatten(&self.rect_path(x, y, w, h), TOLERANCE).into_iter().map(|l| l.points).collect();
        self.paint(&polygons, FillRule::NonZero, brush);
    }

    /// Direct CPU fast path for axis-aligned `fillRect` (optional rect clip,
    /// no filter, `SourceOver`, axis-aligned positive scale + translation,
    /// including solid-color rects with `shadowBlur`).
    fn try_cpu_fill_rect(&mut self, x: f32, y: f32, rw: f32, rh: f32, brush: &Brush) -> bool {
        let t = self.state.transform.0;
        if t[1] != 0.0 || t[2] != 0.0 || t[0] == 0.0 || t[3] == 0.0 || !t[0].is_finite() || !t[3].is_finite() {
            return false;
        }
        let (px0, px1) = (x * t[0] + t[4], (x + rw) * t[0] + t[4]);
        let (py0, py1) = (y * t[3] + t[5], (y + rh) * t[3] + t[5]);
        let (ax0, ax1) = (px0.min(px1), px0.max(px1));
        let (ay0, ay1) = (py0.min(py1), py0.max(py1));
        if let Some(sh) = self.shadow {
            if self.filters.is_empty() && matches!(brush.op, Composite::SourceOver) && brush.alpha > 0.0 {
                if let (Paint::Color(src), Some(clip_bounds)) = (&brush.paint, self.cpu_rect_clip_bounds()) {
                    let shape_alpha = src[3] * brush.alpha;
                    if shape_alpha > 0.0 {
                        self.paint_shadow_device_rect(ax0, ay0, ax1, ay1, shape_alpha, sh, clip_bounds);
                    }
                    self.shadow = None;
                    let ok = self.try_cpu_fill_device_rect(ax0, ay0, ax1, ay1, brush);
                    self.shadow = Some(sh);
                    return ok;
                }
            }
            return false;
        }
        self.try_cpu_fill_device_rect(ax0, ay0, ax1, ay1, brush)
    }

    fn paint_shadow_device_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, shape_alpha: f32, shadow: Shadow, clip_bounds: [f32; 4]) {
        if !(x0 < x1 && y0 < y1) || !(shadow.color[3] > 0.0) {
            return;
        }
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width() as i64, self.height() as i64);
        let sigma = shadow.blur / 2.0;
        let reach = (sigma * 3.0).ceil() as i64;
        let (ox, oy) = (shadow.offset.0.round() as i64, shadow.offset.1.round() as i64);
        let rx0 = (x0.floor() as i64 + ox - reach).max(clip_bounds[0].floor() as i64).max(0);
        let ry0 = (y0.floor() as i64 + oy - reach).max(clip_bounds[1].floor() as i64).max(0);
        let rx1 = (x1.ceil() as i64 + ox + reach).min(clip_bounds[2].ceil() as i64).min(w);
        let ry1 = (y1.ceil() as i64 + oy + reach).min(clip_bounds[3].ceil() as i64).min(h);
        if rx1 <= rx0 || ry1 <= ry0 || (rx1 - rx0) * (ry1 - ry0) > 4096 * 4096 {
            return;
        }
        let (gx0, gy0) = (rx0 - ox - reach, ry0 - oy - reach);
        let (gw, gh) = ((rx1 - rx0 + 2 * reach) as usize, (ry1 - ry0 + 2 * reach) as usize);
        // A 2D separable box blur of an axis-aligned rectangle `R_x(x) * R_y(y)`
        // equals the outer product `blur1d(R_x)(x) * blur1d(R_y)(y)`, reducing
        // O(gw * gh) blur work and 2D heap allocation to O(gw + gh).
        let mut ax = vec![0.0f32; gw];
        let mut ay = vec![0.0f32; gh];
        let sx0 = ((x0.floor() as i64) - gx0).clamp(0, gw as i64) as usize;
        let sy0 = ((y0.floor() as i64) - gy0).clamp(0, gh as i64) as usize;
        let sx1 = ((x1.ceil() as i64) - gx0).clamp(0, gw as i64) as usize;
        let sy1 = ((y1.ceil() as i64) - gy0).clamp(0, gh as i64) as usize;
        for gx in sx0..sx1 {
            let xf = (gx0 + gx as i64) as f32;
            ax[gx] = (x1.min(xf + 1.0) - x0.max(xf)).clamp(0.0, 1.0);
        }
        for gy in sy0..sy1 {
            let yf = (gy0 + gy as i64) as f32;
            ay[gy] = (y1.min(yf + 1.0) - y0.max(yf)).clamp(0.0, 1.0);
        }
        if sigma > 0.0 {
            let box_w = ((12.0 * sigma * sigma / 3.0 + 1.0).sqrt().round() as usize).max(1);
            if box_w > 1 {
                let mut tmp = vec![0.0f32; gw.max(gh)];
                let blur_1d = |data: &mut [f32], tmp: &mut [f32], size: usize| {
                    let len = data.len();
                    if len == 0 {
                        return;
                    }
                    let (before, after) = ((size - 1) / 2, size / 2);
                    let inv = 1.0 / size as f32;
                    tmp[..len].copy_from_slice(data);
                    let mut sum: f32 = tmp[..after.min(len)].iter().sum();
                    for i in 0..len {
                        if i + after < len {
                            sum += tmp[i + after];
                        }
                        if i > before {
                            sum -= tmp[i - before - 1];
                        }
                        data[i] = sum * inv;
                    }
                };
                for _ in 0..3 {
                    blur_1d(&mut ax, &mut tmp, box_w);
                    blur_1d(&mut ay, &mut tmp, box_w);
                }
            }
        }
        let sh_col = [shadow.color[0], shadow.color[1], shadow.color[2], 1.0];
        let sh_u8 = [
            (shadow.color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (shadow.color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (shadow.color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        ];
        let sh_scale = shape_alpha * shadow.color[3];
        let rgba = &mut self.image.rgba;
        let stride = w as usize;
        let gx_base = (rx0 - ox - gx0) as usize;
        let x_start = rx0 as usize;
        let x_len = (rx1 - rx0) as usize;
        for y in ry0..ry1 {
            let gy = (y - oy - gy0) as usize;
            let row_scale = ay[gy] * sh_scale;
            if row_scale <= 0.0 {
                continue;
            }
            let d_row = (y as usize) * stride + x_start;
            let ax_slice = &ax[gx_base..gx_base + x_len];
            for (i, &axv) in ax_slice.iter().enumerate() {
                let a = axv * row_scale;
                if a <= 0.0 {
                    continue;
                }
                let di = (d_row + i) * 4;
                source_over_pixel_fast(&mut rgba[di..di + 4], sh_col, sh_u8, a.min(1.0));
            }
        }
        self.mark_dirty();
    }

    fn try_cpu_fill_device_rect(&mut self, ax0: f32, ay0: f32, ax1: f32, ay1: f32, brush: &Brush) -> bool {
        if self.shadow.is_some()
            || !self.filters.is_empty()
            || !(brush.alpha > 0.0)
        {
            return false;
        }
        // Direct CPU fast path for non-SourceOver composite modes that do not affect pixels outside
        // the shape (Multiply, Screen, SourceAtop, DestinationOut, DestinationOver, Lighter, Xor,
        // Overlay, Darken, Lighten, etc.) with solid Paint::Color and a simple rect clip.
        if !matches!(brush.op, Composite::SourceOver) {
            if matches!(
                brush.op,
                Composite::Clear
                    | Composite::SourceIn
                    | Composite::SourceOut
                    | Composite::DestinationIn
                    | Composite::DestinationAtop
                    | Composite::Copy
            ) {
                // Unbounded Porter-Duff fast path for integer-aligned solid Paint::Color
                // with an integer-aligned rect clip: clears exterior clip strips and applies
                // 8-bit integer ops on the interior without allocating a full-canvas Mask.
                if matches!(brush.op, Composite::DestinationAtop) {
                    return false;
                }
                let Paint::Color(src) = brush.paint else { return false };
                let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = self.cpu_rect_clip_bounds() else {
                    if self.state.clip.is_none()
                        && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
                        && radii != [0.0; 4]
                        && (ax0 - ax0.round()).abs() <= 1e-4
                        && (ay0 - ay0.round()).abs() <= 1e-4
                        && (ax1 - ax1.round()).abs() <= 1e-4
                        && (ay1 - ay1.round()).abs() <= 1e-4
                    {
                        if !(rw > 0.0 && rh > 0.0) {
                            return true;
                        }
                        self.ensure_cpu();
                        self.cpu_dirty_for_gpu = true;
                        self.gpu_clear_first = false;
                        let (w, h) = (self.width(), self.height());
                        let x0 = ((rx - 1.0).floor().max(0.0) as usize).min(w);
                        let y0 = ((ry - 1.0).floor().max(0.0) as usize).min(h);
                        let x1 = ((rx + rw + 1.0).ceil().max(0.0) as usize).min(w);
                        let y1 = ((ry + rh + 1.0).ceil().max(0.0) as usize).min(h);
                        if x1 <= x0 || y1 <= y0 {
                            return true;
                        }
                        let rect_x0 = (ax0.round().max(0.0) as usize).min(w);
                        let rect_y0 = (ay0.round().max(0.0) as usize).min(h);
                        let rect_x1 = (ax1.round().max(0.0) as usize).clamp(rect_x0, w);
                        let rect_y1 = (ay1.round().max(0.0) as usize).clamp(rect_y0, h);
                        let rr = slop_svg::fit_radii(rw, rh, radii);
                        let (hx, hy) = (rw * 0.5, rh * 0.5);
                        let (cx, cy) = (rx + hx, ry + hy);
                        let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
                        let sa8 = (sa * 255.0 + 0.5) as u8;
                        let spx = if sa8 == 0 {
                            [0, 0, 0, 0]
                        } else {
                            [
                                (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                sa8,
                            ]
                        };
                        let op = brush.op;
                        let rgba = &mut self.image.rgba;
                        let full_x0 = ((rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                        let full_x1 = ((rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
                        let corner_x0 = ((rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                        let corner_x1 = ((rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
                        let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
                        let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
                        let inner_y_top = ry + 1.0;
                        let inner_y_bot = ry + rh - 1.0;
                        let unb_sdf_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y_rel: f32, in_y: bool| {
                            for px in rx0..rx1 {
                                let x_rel = px as f32 + 0.5 - cx;
                                let rad = if x_rel > 0.0 {
                                    if y_rel < 0.0 { rr[1] } else { rr[2] }
                                } else if y_rel < 0.0 {
                                    rr[0]
                                } else {
                                    rr[3]
                                };
                                let qx = x_rel.abs() - hx + rad;
                                let qy = y_rel.abs() - hy + rad;
                                let out_d = if qx > 0.0 && qy > 0.0 {
                                    (qx * qx + qy * qy).sqrt()
                                } else {
                                    qx.max(0.0).max(qy.max(0.0))
                                };
                                let d = qx.max(qy).min(0.0) + out_d - rad;
                                let clip_cov = (0.5 - d).clamp(0.0, 1.0);
                                if clip_cov > 0.0 {
                                    let idx = row + px * 4;
                                    let a = if in_y && px >= rect_x0 && px < rect_x1 { brush.alpha } else { 0.0 };
                                    composite(&mut rgba[idx..idx + 4], src, a, clip_cov, op);
                                }
                            }
                        };
                        let unb_flat_inside = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize| {
                            match op {
                                Composite::Clear => {
                                    rgba[row + rx0 * 4..row + rx1 * 4].fill(0);
                                }
                                Composite::Copy => {
                                    for chunk in rgba[row + rx0 * 4..row + rx1 * 4].chunks_exact_mut(4) {
                                        chunk.copy_from_slice(&spx);
                                    }
                                }
                                Composite::SourceIn => {
                                    for px in rx0..rx1 {
                                        let idx = row + px * 4;
                                        let da = rgba[idx + 3];
                                        if da == 0 {
                                            rgba[idx..idx + 4].fill(0);
                                        } else if da == 255 {
                                            rgba[idx..idx + 4].copy_from_slice(&spx);
                                        } else {
                                            composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                        }
                                    }
                                }
                                Composite::DestinationIn => {
                                    if sa8 == 0 {
                                        rgba[row + rx0 * 4..row + rx1 * 4].fill(0);
                                    } else if sa8 < 255 {
                                        let sa_u = sa8 as u32;
                                        for px in rx0..rx1 {
                                            let idx = row + px * 4;
                                            let da = rgba[idx + 3] as u32;
                                            if da > 0 {
                                                let na = ((da * sa_u + 127) / 255) as u8;
                                                rgba[idx + 3] = na;
                                                if na == 0 {
                                                    rgba[idx..idx + 3].fill(0);
                                                }
                                            }
                                        }
                                    }
                                }
                                _ => {
                                    for px in rx0..rx1 {
                                        let idx = row + px * 4;
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                        };
                        let unb_flat_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, in_y: bool| {
                            if !in_y {
                                rgba[row + rx0 * 4..row + rx1 * 4].fill(0);
                                return;
                            }
                            let ix0 = rect_x0.clamp(rx0, rx1);
                            let ix1 = rect_x1.clamp(ix0, rx1);
                            if ix0 > rx0 {
                                rgba[row + rx0 * 4..row + ix0 * 4].fill(0);
                            }
                            if ix1 > ix0 {
                                unb_flat_inside(rgba, row, ix0, ix1);
                            }
                            if rx1 > ix1 {
                                rgba[row + ix1 * 4..row + rx1 * 4].fill(0);
                            }
                        };
                        for py in y0..y1 {
                            let pf_y = py as f32;
                            let y_rel = pf_y + 0.5 - cy;
                            let row = py * w * 4;
                            let in_y = py >= rect_y0 && py < rect_y1;
                            if pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                                if full_x0 > x0 {
                                    unb_sdf_range(rgba, row, x0, full_x0, y_rel, in_y);
                                }
                                unb_flat_range(rgba, row, full_x0, full_x1, in_y);
                                if x1 > full_x1 {
                                    unb_sdf_range(rgba, row, full_x1, x1, y_rel, in_y);
                                }
                            } else if pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                                if corner_x0 > x0 {
                                    unb_sdf_range(rgba, row, x0, corner_x0, y_rel, in_y);
                                }
                                unb_flat_range(rgba, row, corner_x0, corner_x1, in_y);
                                if x1 > corner_x1 {
                                    unb_sdf_range(rgba, row, corner_x1, x1, y_rel, in_y);
                                }
                            } else {
                                unb_sdf_range(rgba, row, x0, x1, y_rel, in_y);
                            }
                        }
                        self.mark_dirty();
                        return true;
                    }
                    return false;
                };
                let (w, h) = (self.width(), self.height());
                let cl_x0 = clip_x0.max(0.0).min(w as f32);
                let cl_y0 = clip_y0.max(0.0).min(h as f32);
                let cl_x1 = clip_x1.max(0.0).min(w as f32);
                let cl_y1 = clip_y1.max(0.0).min(h as f32);
                let cx0 = ax0.max(cl_x0).min(cl_x1);
                let cy0 = ay0.max(cl_y0).min(cl_y1);
                let cx1 = ax1.max(cl_x0).min(cl_x1);
                let cy1 = ay1.max(cl_y0).min(cl_y1);
                // Require integer-aligned clip and shape bounds so coverage is strictly 0 or 1.
                if (cl_x0 - cl_x0.round()).abs() > 1e-4
                    || (cl_y0 - cl_y0.round()).abs() > 1e-4
                    || (cl_x1 - cl_x1.round()).abs() > 1e-4
                    || (cl_y1 - cl_y1.round()).abs() > 1e-4
                    || (cx0 - cx0.round()).abs() > 1e-4
                    || (cy0 - cy0.round()).abs() > 1e-4
                    || (cx1 - cx1.round()).abs() > 1e-4
                    || (cy1 - cy1.round()).abs() > 1e-4
                {
                    return false;
                }
                let lx0 = cl_x0.round() as usize;
                let ly0 = cl_y0.round() as usize;
                let lx1 = cl_x1.round() as usize;
                let ly1 = cl_y1.round() as usize;
                if lx1 <= lx0 || ly1 <= ly0 {
                    return true;
                }
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let rgba = &mut self.image.rgba;
                let ix0 = (cx0.round() as usize).clamp(lx0, lx1);
                let iy0 = (cy0.round() as usize).clamp(ly0, ly1);
                let ix1 = (cx1.round() as usize).clamp(ix0, lx1);
                let iy1 = (cy1.round() as usize).clamp(iy0, ly1);
                // Clear pixels outside the shape within the clip rect.
                for py in ly0..iy0 {
                    rgba[(py * w + lx0) * 4..(py * w + lx1) * 4].fill(0);
                }
                for py in iy1..ly1 {
                    rgba[(py * w + lx0) * 4..(py * w + lx1) * 4].fill(0);
                }
                if lx0 < ix0 || ix1 < lx1 {
                    for py in iy0..iy1 {
                        if lx0 < ix0 {
                            rgba[(py * w + lx0) * 4..(py * w + ix0) * 4].fill(0);
                        }
                        if ix1 < lx1 {
                            rgba[(py * w + ix1) * 4..(py * w + lx1) * 4].fill(0);
                        }
                    }
                }
                if ix0 < ix1 && iy0 < iy1 {
                    let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
                    let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sa8 = (sa * 255.0 + 0.5) as u8;
                    let spx = if sa8 == 0 { [0, 0, 0, 0] } else { [sr8, sg8, sb8, sa8] };
                    match brush.op {
                        Composite::Clear => {
                            for py in iy0..iy1 {
                                rgba[(py * w + ix0) * 4..(py * w + ix1) * 4].fill(0);
                            }
                        }
                        Composite::Copy => {
                            let px32 = u32::from_ne_bytes(spx);
                            for py in iy0..iy1 {
                                let slice = &mut rgba[(py * w + ix0) * 4..(py * w + ix1) * 4];
                                let (pre, mid, suf) = unsafe { slice.align_to_mut::<u32>() };
                                if pre.is_empty() && suf.is_empty() {
                                    mid.fill(px32);
                                } else {
                                    for d in slice.chunks_exact_mut(4) {
                                        d.copy_from_slice(&spx);
                                    }
                                }
                            }
                        }
                        Composite::SourceIn => {
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                for px in ix0..ix1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx..idx + 4].copy_from_slice(&spx);
                                    } else if da != 0 {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::SourceIn);
                                    }
                                }
                            }
                        }
                        Composite::SourceOut => {
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                for px in ix0..ix1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
                                    } else if da == 0 {
                                        rgba[idx..idx + 4].copy_from_slice(&spx);
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::SourceOut);
                                    }
                                }
                            }
                        }
                        Composite::DestinationIn => {
                            if sa < 1.0 - 1e-6 {
                                let sa_u = sa8 as u32;
                                for py in iy0..iy1 {
                                    let row = py * w * 4;
                                    for px in ix0..ix1 {
                                        let idx = row + px * 4;
                                        let da = rgba[idx + 3] as u32;
                                        if da > 0 {
                                            let na = ((da * sa_u + 127) / 255) as u8;
                                            rgba[idx + 3] = na;
                                            if na == 0 {
                                                rgba[idx] = 0;
                                                rgba[idx + 1] = 0;
                                                rgba[idx + 2] = 0;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                self.mark_dirty();
                return true;
            }
            let Paint::Color(src) = brush.paint else { return false };
            let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = self.cpu_rect_clip_bounds() else {
                if self.state.clip.is_none()
                    && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
                    && radii != [0.0; 4]
                {
                    if !(rw > 0.0 && rh > 0.0) {
                        return true;
                    }
                    self.ensure_cpu();
                    self.cpu_dirty_for_gpu = true;
                    self.gpu_clear_first = false;
                    let (w, h) = (self.width(), self.height());
                    let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
                    let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
                    let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
                    let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
                    if x1 <= x0 || y1 <= y0 {
                        return true;
                    }
                    let rr = slop_svg::fit_radii(rw, rh, radii);
                    let (hx, hy) = (rw * 0.5, rh * 0.5);
                    let (cx, cy) = (rx + hx, ry + hy);
                    let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
                    let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let sa8 = (sa * 255.0 + 0.5) as u8;
                    let opaque = sa >= 1.0 - 1e-6;
                    let op = brush.op;
                    let blend_lut: Option<[[u8; 256]; 3]> = if opaque
                        && matches!(op, Composite::ColorDodge | Composite::ColorBurn | Composite::SoftLight)
                    {
                        let mut lut = [[0u8; 256]; 3];
                        for c in 0..3 {
                            let cs = src[c].clamp(0.0, 1.0);
                            for b_i in 0..256 {
                                let cb = b_i as f32 / 255.0;
                                let out = match op {
                                    Composite::ColorDodge => {
                                        if cb == 0.0 { 0.0 } else if cs >= 1.0 { 1.0 } else { (cb / (1.0 - cs)).min(1.0) }
                                    }
                                    Composite::ColorBurn => {
                                        if cb >= 1.0 { 1.0 } else if cs == 0.0 { 0.0 } else { 1.0 - ((1.0 - cb) / cs).min(1.0) }
                                    }
                                    _ => {
                                        if cs <= 0.5 {
                                            cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
                                        } else {
                                            let dv = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                                            cb + (2.0 * cs - 1.0) * (dv - cb)
                                        }
                                    }
                                };
                                lut[c][b_i] = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                            }
                        }
                        Some(lut)
                    } else {
                        None
                    };
                    let rgba = &mut self.image.rgba;
                    let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                    let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
                    let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                    let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
                    let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
                    let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
                    let inner_y_top = ry + 1.0;
                    let inner_y_bot = ry + rh - 1.0;
                    let comp_sdf_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y_rel: f32, cy_cov: f32| {
                        for px in rx0..rx1 {
                            let pf_x = px as f32;
                            let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                            if !(cx_cov > 0.0) {
                                continue;
                            }
                            let x_rel = pf_x + 0.5 - cx;
                            let rad = if x_rel > 0.0 {
                                if y_rel < 0.0 { rr[1] } else { rr[2] }
                            } else if y_rel < 0.0 {
                                rr[0]
                            } else {
                                rr[3]
                            };
                            let qx = x_rel.abs() - hx + rad;
                            let qy = y_rel.abs() - hy + rad;
                            let out_d = if qx > 0.0 && qy > 0.0 {
                                (qx * qx + qy * qy).sqrt()
                            } else {
                                qx.max(0.0).max(qy.max(0.0))
                            };
                            let d = qx.max(qy).min(0.0) + out_d - rad;
                            let clip_cov = (0.5 - d).clamp(0.0, 1.0);
                            if clip_cov > 0.0 {
                                let idx = row + px * 4;
                                composite(&mut rgba[idx..idx + 4], src, brush.alpha * cx_cov * cy_cov, clip_cov, op);
                            }
                        }
                    };
                    let comp_flat_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize| {
                        match op {
                            Composite::Xor if opaque => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx..idx + 4].fill(0);
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::DestinationOut if opaque => {
                                rgba[row + rx0 * 4..row + rx1 * 4].fill(0);
                            }
                            Composite::Multiply if opaque => {
                                let (sr, sg, sb) = (sr8 as u32, sg8 as u32, sb8 as u32);
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = ((rgba[idx] as u32 * sr + 127) / 255) as u8;
                                        rgba[idx + 1] = ((rgba[idx + 1] as u32 * sg + 127) / 255) as u8;
                                        rgba[idx + 2] = ((rgba[idx + 2] as u32 * sb + 127) / 255) as u8;
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Screen if opaque => {
                                let (sr, sg, sb) = (sr8 as u32, sg8 as u32, sb8 as u32);
                                let (isr, isg, isb) = (255 - sr, 255 - sg, 255 - sb);
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = (255 - ((255 - rgba[idx] as u32) * isr + 127) / 255) as u8;
                                        rgba[idx + 1] = (255 - ((255 - rgba[idx + 1] as u32) * isg + 127) / 255) as u8;
                                        rgba[idx + 2] = (255 - ((255 - rgba[idx + 2] as u32) * isb + 127) / 255) as u8;
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Darken if opaque => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = rgba[idx].min(sr8);
                                        rgba[idx + 1] = rgba[idx + 1].min(sg8);
                                        rgba[idx + 2] = rgba[idx + 2].min(sb8);
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Lighten if opaque => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = rgba[idx].max(sr8);
                                        rgba[idx + 1] = rgba[idx + 1].max(sg8);
                                        rgba[idx + 2] = rgba[idx + 2].max(sb8);
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Lighter if opaque => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = rgba[idx].saturating_add(sr8);
                                        rgba[idx + 1] = rgba[idx + 1].saturating_add(sg8);
                                        rgba[idx + 2] = rgba[idx + 2].saturating_add(sb8);
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Overlay if opaque => {
                                let s8 = [sr8 as u32, sg8 as u32, sb8 as u32];
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        for c in 0..3 {
                                            let cb = rgba[idx + c] as u32;
                                            let cs = s8[c];
                                            rgba[idx + c] = if cb <= 127 {
                                                ((2 * cb * cs + 127) / 255) as u8
                                            } else {
                                                (255 - (2 * (255 - cb) * (255 - cs) + 127) / 255) as u8
                                            };
                                        }
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::HardLight if opaque => {
                                let s8 = [sr8 as u32, sg8 as u32, sb8 as u32];
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        for c in 0..3 {
                                            let cb = rgba[idx + c] as u32;
                                            let cs = s8[c];
                                            rgba[idx + c] = if cs <= 127 {
                                                ((2 * cb * cs + 127) / 255) as u8
                                            } else {
                                                (255 - (2 * (255 - cb) * (255 - cs) + 127) / 255) as u8
                                            };
                                        }
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Difference if opaque => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = rgba[idx].abs_diff(sr8);
                                        rgba[idx + 1] = rgba[idx + 1].abs_diff(sg8);
                                        rgba[idx + 2] = rgba[idx + 2].abs_diff(sb8);
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::Exclusion if opaque => {
                                let (sr, sg, sb) = (sr8 as u32, sg8 as u32, sb8 as u32);
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        let (dr, dg, db) = (rgba[idx] as u32, rgba[idx + 1] as u32, rgba[idx + 2] as u32);
                                        rgba[idx] = (dr + sr - (2 * dr * sr + 127) / 255) as u8;
                                        rgba[idx + 1] = (dg + sg - (2 * dg * sg + 127) / 255) as u8;
                                        rgba[idx + 2] = (db + sb - (2 * db * sb + 127) / 255) as u8;
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::DestinationOver => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        continue;
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = sa8;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::SourceAtop => {
                                let sa_u = (sa * 256.0 + 0.5) as u32;
                                let inv_u = 256u32.saturating_sub(sa_u);
                                let sr_u = sr8 as u32 * sa_u;
                                let sg_u = sg8 as u32 * sa_u;
                                let sb_u = sb8 as u32 * sa_u;
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    if rgba[idx + 3] != 0 {
                                        rgba[idx] = ((sr_u + rgba[idx] as u32 * inv_u + 128) >> 8) as u8;
                                        rgba[idx + 1] = ((sg_u + rgba[idx + 1] as u32 * inv_u + 128) >> 8) as u8;
                                        rgba[idx + 2] = ((sb_u + rgba[idx + 2] as u32 * inv_u + 128) >> 8) as u8;
                                    }
                                }
                            }
                            Composite::Hue | Composite::Saturation | Composite::Color | Composite::Luminosity if opaque => {
                                let cs3 = [src[0], src[1], src[2]];
                                let s_lum = blend_lum(cs3);
                                let s_sat = blend_sat(cs3);
                                let mut has_cache = false;
                                let mut last_in = [0u8; 3];
                                let mut last_out = [0u8; 3];
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        let cur = [rgba[idx], rgba[idx + 1], rgba[idx + 2]];
                                        if has_cache && cur == last_in {
                                            rgba[idx..idx + 3].copy_from_slice(&last_out);
                                        } else {
                                            let dc = [cur[0] as f32 / 255.0, cur[1] as f32 / 255.0, cur[2] as f32 / 255.0];
                                            let b = match op {
                                                Composite::Hue => blend_set_lum(blend_set_sat(cs3, blend_sat(dc)), blend_lum(dc)),
                                                Composite::Saturation => blend_set_lum(blend_set_sat(dc, s_sat), blend_lum(dc)),
                                                Composite::Color => blend_set_lum(cs3, blend_lum(dc)),
                                                _ => blend_set_lum(dc, s_lum),
                                            };
                                            let out = [
                                                (b[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                                (b[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                                (b[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                            ];
                                            rgba[idx..idx + 3].copy_from_slice(&out);
                                            last_in = cur;
                                            last_out = out;
                                            has_cache = true;
                                        }
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            Composite::ColorDodge | Composite::ColorBurn | Composite::SoftLight if blend_lut.is_some() => {
                                let [lut_r, lut_g, lut_b] = blend_lut.as_ref().unwrap();
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    let da = rgba[idx + 3];
                                    if da == 255 {
                                        rgba[idx] = lut_r[rgba[idx] as usize];
                                        rgba[idx + 1] = lut_g[rgba[idx + 1] as usize];
                                        rgba[idx + 2] = lut_b[rgba[idx + 2] as usize];
                                    } else if da == 0 {
                                        rgba[idx] = sr8;
                                        rgba[idx + 1] = sg8;
                                        rgba[idx + 2] = sb8;
                                        rgba[idx + 3] = 255;
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                    }
                                }
                            }
                            _ => {
                                for px in rx0..rx1 {
                                    let idx = row + px * 4;
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                                }
                            }
                        }
                    };
                    for py in y0..y1 {
                        let pf_y = py as f32;
                        let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                        if !(cy_cov > 0.0) {
                            continue;
                        }
                        let y_rel = pf_y + 0.5 - cy;
                        let row = py * w * 4;
                        let full_y = cy_cov >= 1.0 - 1e-6;
                        if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                            if full_x0 > x0 {
                                comp_sdf_range(rgba, row, x0, full_x0, y_rel, cy_cov);
                            }
                            comp_flat_range(rgba, row, full_x0, full_x1);
                            if x1 > full_x1 {
                                comp_sdf_range(rgba, row, full_x1, x1, y_rel, cy_cov);
                            }
                        } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                            if corner_x0 > x0 {
                                comp_sdf_range(rgba, row, x0, corner_x0, y_rel, cy_cov);
                            }
                            comp_flat_range(rgba, row, corner_x0, corner_x1);
                            if x1 > corner_x1 {
                                comp_sdf_range(rgba, row, corner_x1, x1, y_rel, cy_cov);
                            }
                        } else {
                            comp_sdf_range(rgba, row, x0, x1, y_rel, cy_cov);
                        }
                    }
                    self.mark_dirty();
                    return true;
                }
                return false;
            };
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let cx0 = ax0.max(clip_x0).min(clip_x1).max(0.0).min(w as f32);
            let cy0 = ay0.max(clip_y0).min(clip_y1).max(0.0).min(h as f32);
            let cx1 = ax1.max(clip_x0).min(clip_x1).max(0.0).min(w as f32);
            let cy1 = ay1.max(clip_y0).min(clip_y1).max(0.0).min(h as f32);
            if cx1 <= cx0 || cy1 <= cy0 {
                return true;
            }
            let fx0 = (cx0.floor() as usize).min(w);
            let fy0 = (cy0.floor() as usize).min(h);
            let fx1 = (cx1.ceil() as usize).min(w);
            let fy1 = (cy1.ceil() as usize).min(h);
            let ix0 = (cx0.ceil() as usize).min(fx1);
            let iy0 = (cy0.ceil() as usize).min(fy1);
            let ix1 = (cx1.floor() as usize).max(ix0).min(fx1);
            let iy1 = (cy1.floor() as usize).max(iy0).min(fy1);
            let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
            let rgba = &mut self.image.rgba;
            if iy0 < iy1 && ix0 < ix1 {
                match brush.op {
                    Composite::DestinationOut => {
                        if sa >= 1.0 - 1e-6 {
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                rgba[row + ix0 * 4..row + ix1 * 4].fill(0);
                            }
                        } else if sa > 0.0 {
                            let inv = ((1.0 - sa) * 256.0 + 0.5) as u32;
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                for px in ix0..ix1 {
                                    let idx = row + px * 4;
                                    let na = ((rgba[idx + 3] as u32 * inv) >> 8) as u8;
                                    rgba[idx + 3] = na;
                                    if na == 0 {
                                        rgba[idx] = 0;
                                        rgba[idx + 1] = 0;
                                        rgba[idx + 2] = 0;
                                    }
                                }
                            }
                        }
                    }
                    Composite::SourceAtop => {
                        let sa_u = (sa * 256.0 + 0.5) as u32;
                        let inv_u = 256u32.saturating_sub(sa_u);
                        let sr_u = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u32 * sa_u;
                        let sg_u = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u32 * sa_u;
                        let sb_u = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u32 * sa_u;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if rgba[idx + 3] != 0 {
                                    rgba[idx] = ((sr_u + rgba[idx] as u32 * inv_u + 128) >> 8) as u8;
                                    rgba[idx + 1] = ((sg_u + rgba[idx + 1] as u32 * inv_u + 128) >> 8) as u8;
                                    rgba[idx + 2] = ((sb_u + rgba[idx + 2] as u32 * inv_u + 128) >> 8) as u8;
                                }
                            }
                        }
                    }
                    Composite::Multiply => {
                        let kr = (((1.0 - sa + sa * src[0].clamp(0.0, 1.0)) * 256.0) + 0.5) as u32;
                        let kg = (((1.0 - sa + sa * src[1].clamp(0.0, 1.0)) * 256.0) + 0.5) as u32;
                        let kb = (((1.0 - sa + sa * src[2].clamp(0.0, 1.0)) * 256.0) + 0.5) as u32;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if rgba[idx + 3] == 255 {
                                    rgba[idx] = ((rgba[idx] as u32 * kr + 128) >> 8).min(255) as u8;
                                    rgba[idx + 1] = ((rgba[idx + 1] as u32 * kg + 128) >> 8).min(255) as u8;
                                    rgba[idx + 2] = ((rgba[idx + 2] as u32 * kb + 128) >> 8).min(255) as u8;
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Multiply);
                                }
                            }
                        }
                    }
                    Composite::Screen => {
                        let sr_sa = sa * src[0].clamp(0.0, 1.0);
                        let sg_sa = sa * src[1].clamp(0.0, 1.0);
                        let sb_sa = sa * src[2].clamp(0.0, 1.0);
                        let kr = ((1.0 - sr_sa) * 256.0 + 0.5) as u32;
                        let kg = ((1.0 - sg_sa) * 256.0 + 0.5) as u32;
                        let kb = ((1.0 - sb_sa) * 256.0 + 0.5) as u32;
                        let br = (sr_sa * 255.0 * 256.0 + 128.0) as u32;
                        let bg = (sg_sa * 255.0 * 256.0 + 128.0) as u32;
                        let bb = (sb_sa * 255.0 * 256.0 + 128.0) as u32;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if rgba[idx + 3] == 255 {
                                    rgba[idx] = ((rgba[idx] as u32 * kr + br) >> 8).min(255) as u8;
                                    rgba[idx + 1] = ((rgba[idx + 1] as u32 * kg + bg) >> 8).min(255) as u8;
                                    rgba[idx + 2] = ((rgba[idx + 2] as u32 * kb + bb) >> 8).min(255) as u8;
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Screen);
                                }
                            }
                        }
                    }
                    Composite::Lighter => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * sa * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * sa * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * sa * 255.0 + 0.5) as u8;
                        let sa8 = (sa * 255.0 + 0.5) as u8;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if rgba[idx + 3] == 255 {
                                    rgba[idx] = rgba[idx].saturating_add(sr8);
                                    rgba[idx + 1] = rgba[idx + 1].saturating_add(sg8);
                                    rgba[idx + 2] = rgba[idx + 2].saturating_add(sb8);
                                } else if rgba[idx + 3] == 0 {
                                    rgba[idx] = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                                    rgba[idx + 1] = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                                    rgba[idx + 2] = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                                    rgba[idx + 3] = sa8;
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Lighter);
                                }
                            }
                        }
                    }
                    Composite::Xor => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    rgba[idx] = 0;
                                    rgba[idx + 1] = 0;
                                    rgba[idx + 2] = 0;
                                    rgba[idx + 3] = 0;
                                } else if opaque && rgba[idx + 3] == 0 {
                                    rgba[idx] = sr8;
                                    rgba[idx + 1] = sg8;
                                    rgba[idx + 2] = sb8;
                                    rgba[idx + 3] = 255;
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Xor);
                                }
                            }
                        }
                    }
                    Composite::Darken => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    rgba[idx] = rgba[idx].min(sr8);
                                    rgba[idx + 1] = rgba[idx + 1].min(sg8);
                                    rgba[idx + 2] = rgba[idx + 2].min(sb8);
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Darken);
                                }
                            }
                        }
                    }
                    Composite::Lighten => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    rgba[idx] = rgba[idx].max(sr8);
                                    rgba[idx + 1] = rgba[idx + 1].max(sg8);
                                    rgba[idx + 2] = rgba[idx + 2].max(sb8);
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Lighten);
                                }
                            }
                        }
                    }
                    Composite::Difference => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    rgba[idx] = rgba[idx].abs_diff(sr8);
                                    rgba[idx + 1] = rgba[idx + 1].abs_diff(sg8);
                                    rgba[idx + 2] = rgba[idx + 2].abs_diff(sb8);
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Difference);
                                }
                            }
                        }
                    }
                    Composite::DestinationOver => {
                        let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let sa8 = (sa * 255.0 + 0.5) as u8;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if rgba[idx + 3] == 255 {
                                    continue;
                                } else if rgba[idx + 3] == 0 {
                                    rgba[idx] = sr8;
                                    rgba[idx + 1] = sg8;
                                    rgba[idx + 2] = sb8;
                                    rgba[idx + 3] = sa8;
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::DestinationOver);
                                }
                            }
                        }
                    }
                    Composite::Overlay => {
                        let s8 = [
                            (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                        ];
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    for c in 0..3 {
                                        let cb = rgba[idx + c] as u32;
                                        let cs = s8[c];
                                        rgba[idx + c] = if cb <= 127 {
                                            ((2 * cb * cs + 127) / 255) as u8
                                        } else {
                                            (255 - (2 * (255 - cb) * (255 - cs) + 127) / 255) as u8
                                        };
                                    }
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Overlay);
                                }
                            }
                        }
                    }
                    Composite::HardLight => {
                        let s8 = [
                            (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                        ];
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    for c in 0..3 {
                                        let cb = rgba[idx + c] as u32;
                                        let cs = s8[c];
                                        rgba[idx + c] = if cs <= 127 {
                                            ((2 * cb * cs + 127) / 255) as u8
                                        } else {
                                            (255 - (2 * (255 - cb) * (255 - cs) + 127) / 255) as u8
                                        };
                                    }
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::HardLight);
                                }
                            }
                        }
                    }
                    Composite::Exclusion => {
                        let s8 = [
                            (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                            (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                        ];
                        let opaque = sa >= 1.0 - 1e-6;
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                if opaque && rgba[idx + 3] == 255 {
                                    for c in 0..3 {
                                        let cb = rgba[idx + c] as u32;
                                        let cs = s8[c];
                                        rgba[idx + c] = ((cb + cs) - (2 * cb * cs + 127) / 255) as u8;
                                    }
                                } else {
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, Composite::Exclusion);
                                }
                            }
                        }
                    }
                    Composite::ColorDodge | Composite::ColorBurn | Composite::SoftLight => {
                        if sa >= 1.0 - 1e-6 {
                            let mut lut = [[0u8; 256]; 3];
                            for c in 0..3 {
                                let cs = src[c].clamp(0.0, 1.0);
                                for b_i in 0..256 {
                                    let cb = b_i as f32 / 255.0;
                                    let out = match brush.op {
                                        Composite::ColorDodge => {
                                            if cb == 0.0 { 0.0 } else if cs >= 1.0 { 1.0 } else { (cb / (1.0 - cs)).min(1.0) }
                                        }
                                        Composite::ColorBurn => {
                                            if cb >= 1.0 { 1.0 } else if cs == 0.0 { 0.0 } else { 1.0 - ((1.0 - cb) / cs).min(1.0) }
                                        }
                                        _ => {
                                            if cs <= 0.5 {
                                                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
                                            } else {
                                                let dv = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                                                cb + (2.0 * cs - 1.0) * (dv - cb)
                                            }
                                        }
                                    };
                                    lut[c][b_i] = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                                }
                            }
                            let [lut_r, lut_g, lut_b] = &lut;
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                for px in ix0..ix1 {
                                    let idx = row + px * 4;
                                    if rgba[idx + 3] == 255 {
                                        rgba[idx] = lut_r[rgba[idx] as usize];
                                        rgba[idx + 1] = lut_g[rgba[idx + 1] as usize];
                                        rgba[idx + 2] = lut_b[rgba[idx + 2] as usize];
                                    } else {
                                        composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, brush.op);
                                    }
                                }
                            }
                        } else {
                            for py in iy0..iy1 {
                                let row = py * w * 4;
                                for px in ix0..ix1 {
                                    let idx = row + px * 4;
                                    composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, brush.op);
                                }
                            }
                        }
                    }
                    op => {
                        for py in iy0..iy1 {
                            let row = py * w * 4;
                            for px in ix0..ix1 {
                                let idx = row + px * 4;
                                composite(&mut rgba[idx..idx + 4], src, brush.alpha, 1.0, op);
                            }
                        }
                    }
                }
            }
            // Border pixels with partial coverage.
            if fx0 < ix0 || ix1 < fx1 || fy0 < iy0 || iy1 < fy1 {
                for py in fy0..fy1 {
                    let pf_y = py as f32;
                    let cy_cov = (cy1.min(pf_y + 1.0) - cy0.max(pf_y)).clamp(0.0, 1.0);
                    if !(cy_cov > 0.0) {
                        continue;
                    }
                    let row = py * w * 4;
                    let full_y = py >= iy0 && py < iy1;
                    for px in fx0..fx1 {
                        if full_y && px >= ix0 && px < ix1 {
                            continue;
                        }
                        let pf_x = px as f32;
                        let cx_cov = (cx1.min(pf_x + 1.0) - cx0.max(pf_x)).clamp(0.0, 1.0);
                        let cov = cx_cov * cy_cov;
                        if cov > 0.0 {
                            let idx = row + px * 4;
                            composite(&mut rgba[idx..idx + 4], src, brush.alpha * cov, 1.0, brush.op);
                        }
                    }
                }
            }
            self.mark_dirty();
            return true;
        }
        // Direct CPU clip-mask fast path for solid-color SourceOver fillRect:
        // avoids allocating and rasterizing a second full-canvas Mask.
        if let Some(clip_mask) = self.state.clip.clone()
            && let Paint::Color(src) = &brush.paint
        {
            let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
            if !(sa > 0.0) {
                return true;
            }
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let cx0 = ax0.max(0.0).min(w as f32);
            let cy0 = ay0.max(0.0).min(h as f32);
            let cx1 = ax1.max(0.0).min(w as f32);
            let cy1 = ay1.max(0.0).min(h as f32);
            if cx1 <= cx0 || cy1 <= cy0 {
                return true;
            }
            let fx0 = (cx0.floor() as usize).min(w);
            let fy0 = (cy0.floor() as usize).min(h);
            let fx1 = (cx1.ceil() as usize).min(w);
            let fy1 = (cy1.ceil() as usize).min(h);
            let ix0 = (cx0.ceil() as usize).min(fx1);
            let iy0 = (cy0.ceil() as usize).min(fy1);
            let ix1 = (cx1.floor() as usize).max(ix0).min(fx1);
            let iy1 = (cy1.floor() as usize).max(iy0).min(fy1);
            let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let opaque_src = sa >= 1.0 - 1e-6;
            let rgba = &mut self.image.rgba;
            for py in fy0..fy1 {
                let full_y = py >= iy0 && py < iy1;
                let cy_cov = if full_y {
                    1.0
                } else {
                    let pf_y = py as f32;
                    (cy1.min(pf_y + 1.0) - cy0.max(pf_y)).clamp(0.0, 1.0)
                };
                if !(cy_cov > 0.0) {
                    continue;
                }
                let mask_row = py * w;
                let row = mask_row * 4;
                for px in fx0..fx1 {
                    let m = clip_mask[mask_row + px];
                    if !(m > 0.0) {
                        continue;
                    }
                    let full_x = full_y && px >= ix0 && px < ix1;
                    let idx = row + px * 4;
                    if full_x && opaque_src && m >= 1.0 - 1e-6 {
                        rgba[idx] = sr8;
                        rgba[idx + 1] = sg8;
                        rgba[idx + 2] = sb8;
                        rgba[idx + 3] = 255;
                    } else {
                        let cx_cov = if full_x {
                            1.0
                        } else {
                            let pf_x = px as f32;
                            (cx1.min(pf_x + 1.0) - cx0.max(pf_x)).clamp(0.0, 1.0)
                        };
                        let a_f = sa * m * cx_cov * cy_cov;
                        let a8 = (a_f * 255.0 + 0.5) as u32;
                        if a8 >= 255 {
                            rgba[idx] = sr8;
                            rgba[idx + 1] = sg8;
                            rgba[idx + 2] = sb8;
                            rgba[idx + 3] = 255;
                        } else if a8 > 0 {
                            let da8 = rgba[idx + 3] as u32;
                            if da8 == 0 {
                                rgba[idx] = sr8;
                                rgba[idx + 1] = sg8;
                                rgba[idx + 2] = sb8;
                                rgba[idx + 3] = a8 as u8;
                            } else if da8 == 255 {
                                let inv = 255 - a8;
                                rgba[idx] = ((sr8 as u32 * a8 + rgba[idx] as u32 * inv + 127) / 255) as u8;
                                rgba[idx + 1] = ((sg8 as u32 * a8 + rgba[idx + 1] as u32 * inv + 127) / 255) as u8;
                                rgba[idx + 2] = ((sb8 as u32 * a8 + rgba[idx + 2] as u32 * inv + 127) / 255) as u8;
                            } else {
                                let inv = 255 - a8;
                                let da_inv = (da8 * inv + 127) / 255;
                                let out_a = a8 + da_inv;
                                rgba[idx] = ((sr8 as u32 * a8 + rgba[idx] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[idx + 1] = ((sg8 as u32 * a8 + rgba[idx + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[idx + 2] = ((sb8 as u32 * a8 + rgba[idx + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[idx + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                }
            }
            self.mark_dirty();
            return true;
        }
        // Analytical rounded-rect / circle clip fast path for solid-color fillRect:
        // evaluate SDF inline over the clamped intersection with zero heap allocation.
        if self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
            && radii != [0.0; 4]
            && let Paint::Color(src) = &brush.paint
        {
            let sa = (src[3] * brush.alpha).clamp(0.0, 1.0);
            if !(sa > 0.0) || !(rw > 0.0 && rh > 0.0) {
                return true;
            }
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
            let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
            let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
            let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            let rr = slop_svg::fit_radii(rw, rh, radii);
            let (hx, hy) = (rw * 0.5, rh * 0.5);
            let (cx, cy) = (rx + hx, ry + hy);
            let sr8 = (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let sg8 = (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let sb8 = (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            let src_u8 = [sr8, sg8, sb8];
            let rgba = &mut self.image.rgba;
            // Precompute interior band bounds where clip_cov == 1.0 so we can dispatch
            // flat spans directly to `blend_solid_span_fast` without per-pixel SDF.
            let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
            let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
            let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
            let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
            let inner_y_top = ry + 1.0;
            let inner_y_bot = ry + rh - 1.0;
            let blend_sdf_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y: f32, cy_cov: f32| {
                for px in rx0..rx1 {
                    let pf_x = px as f32;
                    let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                    if !(cx_cov > 0.0) {
                        continue;
                    }
                    let x = pf_x + 0.5 - cx;
                    let rad = if x > 0.0 {
                        if y < 0.0 { rr[1] } else { rr[2] }
                    } else if y < 0.0 {
                        rr[0]
                    } else {
                        rr[3]
                    };
                    let qx = x.abs() - hx + rad;
                    let qy = y.abs() - hy + rad;
                    let out_d = if qx > 0.0 && qy > 0.0 {
                        (qx * qx + qy * qy).sqrt()
                    } else {
                        qx.max(0.0).max(qy.max(0.0))
                    };
                    let d = qx.max(qy).min(0.0) + out_d - rad;
                    let clip_cov = (0.5 - d).clamp(0.0, 1.0);
                    let a8 = (sa * cx_cov * cy_cov * clip_cov * 255.0 + 0.5) as u32;
                    if a8 == 0 {
                        continue;
                    }
                    let idx = row + px * 4;
                    if a8 >= 255 {
                        rgba[idx] = sr8;
                        rgba[idx + 1] = sg8;
                        rgba[idx + 2] = sb8;
                        rgba[idx + 3] = 255;
                    } else {
                        let da8 = rgba[idx + 3] as u32;
                        if da8 == 0 {
                            rgba[idx] = sr8;
                            rgba[idx + 1] = sg8;
                            rgba[idx + 2] = sb8;
                            rgba[idx + 3] = a8 as u8;
                        } else if da8 == 255 {
                            let inv = 255 - a8;
                            rgba[idx] = ((sr8 as u32 * a8 + rgba[idx] as u32 * inv + 127) / 255) as u8;
                            rgba[idx + 1] = ((sg8 as u32 * a8 + rgba[idx + 1] as u32 * inv + 127) / 255) as u8;
                            rgba[idx + 2] = ((sb8 as u32 * a8 + rgba[idx + 2] as u32 * inv + 127) / 255) as u8;
                        } else {
                            let inv = 255 - a8;
                            let da_inv = (da8 * inv + 127) / 255;
                            let out_a = a8 + da_inv;
                            rgba[idx] = ((sr8 as u32 * a8 + rgba[idx] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                            rgba[idx + 1] = ((sg8 as u32 * a8 + rgba[idx + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                            rgba[idx + 2] = ((sb8 as u32 * a8 + rgba[idx + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                            rgba[idx + 3] = out_a.min(255) as u8;
                        }
                    }
                }
            };
            for py in y0..y1 {
                let pf_y = py as f32;
                let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                if !(cy_cov > 0.0) {
                    continue;
                }
                let y = pf_y + 0.5 - cy;
                let row = py * w * 4;
                let full_y = cy_cov >= 1.0 - 1e-6;
                if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    if full_x0 > x0 {
                        blend_sdf_range(rgba, row, x0, full_x0, y, cy_cov);
                    }
                    blend_solid_span_fast(&mut rgba[row + full_x0 * 4..row + full_x1 * 4], *src, src_u8, sa);
                    if x1 > full_x1 {
                        blend_sdf_range(rgba, row, full_x1, x1, y, cy_cov);
                    }
                } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    if corner_x0 > x0 {
                        blend_sdf_range(rgba, row, x0, corner_x0, y, cy_cov);
                    }
                    blend_solid_span_fast(&mut rgba[row + corner_x0 * 4..row + corner_x1 * 4], *src, src_u8, sa);
                    if x1 > corner_x1 {
                        blend_sdf_range(rgba, row, corner_x1, x1, y, cy_cov);
                    }
                } else {
                    blend_sdf_range(rgba, row, x0, x1, y, cy_cov);
                }
            }
            self.mark_dirty();
            return true;
        }
        // Analytical rounded-rect / circle clip fast path for Paint::Linear:
        // evaluate SDF inline with 256-entry RGBA8 LUT and zero clip-mask allocation.
        if self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
            && radii != [0.0; 4]
            && let Paint::Linear { from: start, to: end, stops } = &brush.paint
            && !stops.is_empty()
        {
            if !(rw > 0.0 && rh > 0.0) {
                return true;
            }
            let Some(inverse) = self.state.transform.invert() else { return false };
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
            let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
            let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
            let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            let gdx = end.x - start.x;
            let gdy = end.y - start.y;
            let gden = gdx * gdx + gdy * gdy;
            let inv_gden = if gden > 1e-12 { 1.0 / gden } else { 0.0 };
            let inv_m = inverse.0;
            let dt_dx = (inv_m[0] * gdx + inv_m[1] * gdy) * inv_gden;
            let dt_dy = (inv_m[2] * gdx + inv_m[3] * gdy) * inv_gden;
            let t_origin = ((inv_m[4] - start.x) * gdx + (inv_m[5] - start.y) * gdy) * inv_gden;
            let alpha = brush.alpha.clamp(0.0, 1.0);
            let mut lut = [[0u8; 4]; 256];
            for (k, entry) in lut.iter_mut().enumerate() {
                let c = stop_color(stops, k as f32 / 255.0);
                *entry = [
                    (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[3].clamp(0.0, 1.0) * alpha * 255.0 + 0.5) as u8,
                ];
            }
            let rr = slop_svg::fit_radii(rw, rh, radii);
            let (hx, hy) = (rw * 0.5, rh * 0.5);
            let (cx, cy) = (rx + hx, ry + hy);
            let rgba = &mut self.image.rgba;
            let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
            let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
            let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
            let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
            let inner_y_top = ry + 1.0;
            let inner_y_bot = ry + rh - 1.0;
            #[inline(always)]
            fn blend_grad_px(rgba: &mut [u8], di: usize, s: [u8; 4], sa: u32) {
                if sa >= 255 {
                    rgba[di] = s[0];
                    rgba[di + 1] = s[1];
                    rgba[di + 2] = s[2];
                    rgba[di + 3] = 255;
                } else if sa > 0 {
                    let da = rgba[di + 3] as u32;
                    if da == 0 {
                        rgba[di] = s[0];
                        rgba[di + 1] = s[1];
                        rgba[di + 2] = s[2];
                        rgba[di + 3] = sa as u8;
                    } else if da == 255 {
                        let inv_sa = 255 - sa;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * inv_sa + 127) / 255) as u8;
                    } else {
                        let inv_sa = 255 - sa;
                        let da_inv = (da * inv_sa + 127) / 255;
                        let out_a = sa + da_inv;
                        let half = out_a >> 1;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 3] = out_a.min(255) as u8;
                    }
                }
            }
            let blend_lin_sdf = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y: f32, cy_cov: f32, t_start: f32| {
                let mut t = t_start;
                for px in rx0..rx1 {
                    let pf_x = px as f32;
                    let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                    if cx_cov > 0.0 {
                        let x = pf_x + 0.5 - cx;
                        let rad = if x > 0.0 {
                            if y < 0.0 { rr[1] } else { rr[2] }
                        } else if y < 0.0 {
                            rr[0]
                        } else {
                            rr[3]
                        };
                        let qx = x.abs() - hx + rad;
                        let qy = y.abs() - hy + rad;
                        let out_d = if qx > 0.0 && qy > 0.0 {
                            (qx * qx + qy * qy).sqrt()
                        } else {
                            qx.max(0.0).max(qy.max(0.0))
                        };
                        let dist = out_d + qx.max(qy).min(0.0) - rad;
                        let clip_cov = (0.5 - dist).clamp(0.0, 1.0);
                        let cov = cx_cov * cy_cov * clip_cov;
                        if cov > 0.0 {
                            let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                            let s = lut[idx];
                            let sa = if cov >= 1.0 - 1e-6 { s[3] as u32 } else { ((s[3] as f32 * cov) + 0.5) as u32 };
                            blend_grad_px(rgba, row + px * 4, s, sa);
                        }
                    }
                    t += dt_dx;
                }
            };
            let blend_lin_flat = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, t_start: f32| {
                let mut t = t_start;
                for px in rx0..rx1 {
                    let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                    let s = lut[idx];
                    blend_grad_px(rgba, row + px * 4, s, s[3] as u32);
                    t += dt_dx;
                }
            };
            for py in y0..y1 {
                let pf_y = py as f32;
                let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                if !(cy_cov > 0.0) {
                    continue;
                }
                let y = pf_y + 0.5 - cy;
                let row = py * w * 4;
                let t_row = t_origin + (pf_y + 0.5) * dt_dy;
                let full_y = cy_cov >= 1.0 - 1e-6;
                if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    if full_x0 > x0 {
                        blend_lin_sdf(rgba, row, x0, full_x0, y, cy_cov, t_row + (x0 as f32 + 0.5) * dt_dx);
                    }
                    blend_lin_flat(rgba, row, full_x0, full_x1, t_row + (full_x0 as f32 + 0.5) * dt_dx);
                    if x1 > full_x1 {
                        blend_lin_sdf(rgba, row, full_x1, x1, y, cy_cov, t_row + (full_x1 as f32 + 0.5) * dt_dx);
                    }
                } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    if corner_x0 > x0 {
                        blend_lin_sdf(rgba, row, x0, corner_x0, y, cy_cov, t_row + (x0 as f32 + 0.5) * dt_dx);
                    }
                    blend_lin_flat(rgba, row, corner_x0, corner_x1, t_row + (corner_x0 as f32 + 0.5) * dt_dx);
                    if x1 > corner_x1 {
                        blend_lin_sdf(rgba, row, corner_x1, x1, y, cy_cov, t_row + (corner_x1 as f32 + 0.5) * dt_dx);
                    }
                } else {
                    blend_lin_sdf(rgba, row, x0, x1, y, cy_cov, t_row + (x0 as f32 + 0.5) * dt_dx);
                }
            }
            self.mark_dirty();
            return true;
        }
        // Analytical rounded-rect / circle clip fast path for Paint::Radial:
        // evaluate SDF inline with 256-entry RGBA8 LUT and zero clip-mask allocation.
        if self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
            && radii != [0.0; 4]
            && let Paint::Radial { c0, r0, c1, r1, stops } = &brush.paint
            && !stops.is_empty()
        {
            if !(rw > 0.0 && rh > 0.0) || (*c0 == *c1 && *r0 == *r1) {
                return true;
            }
            let Some(inverse) = self.state.transform.invert() else { return false };
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
            let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
            let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
            let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            let inv_m = inverse.0;
            let concentric = *c0 == *c1 && *r1 > *r0;
            let inv_dr = if concentric { 1.0 / (*r1 - *r0) } else { 0.0 };
            let alpha = brush.alpha.clamp(0.0, 1.0);
            let mut lut = [[0u8; 4]; 256];
            for (k, entry) in lut.iter_mut().enumerate() {
                let c = stop_color(stops, k as f32 / 255.0);
                *entry = [
                    (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[3].clamp(0.0, 1.0) * alpha * 255.0 + 0.5) as u8,
                ];
            }
            let rr = slop_svg::fit_radii(rw, rh, radii);
            let (hx, hy) = (rw * 0.5, rh * 0.5);
            let (cx, cy) = (rx + hx, ry + hy);
            let rgba = &mut self.image.rgba;
            let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
            let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
            let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
            let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
            let inner_y_top = ry + 1.0;
            let inner_y_bot = ry + rh - 1.0;
            #[inline(always)]
            fn blend_rad_px(rgba: &mut [u8], di: usize, s: [u8; 4], sa: u32) {
                if sa >= 255 {
                    rgba[di] = s[0];
                    rgba[di + 1] = s[1];
                    rgba[di + 2] = s[2];
                    rgba[di + 3] = 255;
                } else if sa > 0 {
                    let da = rgba[di + 3] as u32;
                    if da == 0 {
                        rgba[di] = s[0];
                        rgba[di + 1] = s[1];
                        rgba[di + 2] = s[2];
                        rgba[di + 3] = sa as u8;
                    } else if da == 255 {
                        let inv_sa = 255 - sa;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * inv_sa + 127) / 255) as u8;
                    } else {
                        let inv_sa = 255 - sa;
                        let da_inv = (da * inv_sa + 127) / 255;
                        let out_a = sa + da_inv;
                        let half = out_a >> 1;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 3] = out_a.min(255) as u8;
                    }
                }
            }
            let blend_rad_sdf = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y: f32, cy_cov: f32, ux0: f32, uy0: f32| {
                let mut ux = ux0;
                let mut uy = uy0;
                for px in rx0..rx1 {
                    let pf_x = px as f32;
                    let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                    if cx_cov > 0.0 {
                        let x = pf_x + 0.5 - cx;
                        let rad = if x > 0.0 {
                            if y < 0.0 { rr[1] } else { rr[2] }
                        } else if y < 0.0 {
                            rr[0]
                        } else {
                            rr[3]
                        };
                        let qx = x.abs() - hx + rad;
                        let qy = y.abs() - hy + rad;
                        let out_d = if qx > 0.0 && qy > 0.0 {
                            (qx * qx + qy * qy).sqrt()
                        } else {
                            qx.max(0.0).max(qy.max(0.0))
                        };
                        let dist = out_d + qx.max(qy).min(0.0) - rad;
                        let clip_cov = (0.5 - dist).clamp(0.0, 1.0);
                        let cov = cx_cov * cy_cov * clip_cov;
                        if cov > 0.0 {
                            let t_opt = if concentric {
                                let d = ((ux - c0.x) * (ux - c0.x) + (uy - c0.y) * (uy - c0.y)).sqrt();
                                Some((d - *r0) * inv_dr)
                            } else {
                                radial_t(*c0, *r0, *c1, *r1, Point { x: ux, y: uy })
                            };
                            if let Some(t) = t_opt {
                                let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                                let s = lut[idx];
                                let sa = if cov >= 1.0 - 1e-6 { s[3] as u32 } else { ((s[3] as f32 * cov) + 0.5) as u32 };
                                blend_rad_px(rgba, row + px * 4, s, sa);
                            }
                        }
                    }
                    ux += inv_m[0];
                    uy += inv_m[1];
                }
            };
            let blend_rad_flat = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, ux0: f32, uy0: f32| {
                let mut ux = ux0;
                let mut uy = uy0;
                if concentric {
                    for px in rx0..rx1 {
                        let d = ((ux - c0.x) * (ux - c0.x) + (uy - c0.y) * (uy - c0.y)).sqrt();
                        let t = (d - *r0) * inv_dr;
                        let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                        let s = lut[idx];
                        blend_rad_px(rgba, row + px * 4, s, s[3] as u32);
                        ux += inv_m[0];
                        uy += inv_m[1];
                    }
                } else {
                    for px in rx0..rx1 {
                        if let Some(t) = radial_t(*c0, *r0, *c1, *r1, Point { x: ux, y: uy }) {
                            let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                            let s = lut[idx];
                            blend_rad_px(rgba, row + px * 4, s, s[3] as u32);
                        }
                        ux += inv_m[0];
                        uy += inv_m[1];
                    }
                }
            };
            for py in y0..y1 {
                let pf_y = py as f32;
                let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                if !(cy_cov > 0.0) {
                    continue;
                }
                let y = pf_y + 0.5 - cy;
                let row = py * w * 4;
                let ux_row = (pf_y + 0.5) * inv_m[2] + inv_m[4];
                let uy_row = (pf_y + 0.5) * inv_m[3] + inv_m[5];
                let full_y = cy_cov >= 1.0 - 1e-6;
                if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    if full_x0 > x0 {
                        let fx = x0 as f32 + 0.5;
                        blend_rad_sdf(rgba, row, x0, full_x0, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                    let fx = full_x0 as f32 + 0.5;
                    blend_rad_flat(rgba, row, full_x0, full_x1, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    if x1 > full_x1 {
                        let fx = full_x1 as f32 + 0.5;
                        blend_rad_sdf(rgba, row, full_x1, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    if corner_x0 > x0 {
                        let fx = x0 as f32 + 0.5;
                        blend_rad_sdf(rgba, row, x0, corner_x0, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                    let fx = corner_x0 as f32 + 0.5;
                    blend_rad_flat(rgba, row, corner_x0, corner_x1, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    if x1 > corner_x1 {
                        let fx = corner_x1 as f32 + 0.5;
                        blend_rad_sdf(rgba, row, corner_x1, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                } else {
                    let fx = x0 as f32 + 0.5;
                    blend_rad_sdf(rgba, row, x0, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                }
            }
            self.mark_dirty();
            return true;
        }
        // Analytical rounded-rect / circle clip fast path for Paint::Conic:
        // evaluate SDF inline with 256-entry RGBA8 LUT and zero clip-mask allocation.
        if self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
            && radii != [0.0; 4]
            && let Paint::Conic { center, angle: start_angle, stops } = &brush.paint
            && !stops.is_empty()
        {
            if !(rw > 0.0 && rh > 0.0) {
                return true;
            }
            let Some(inverse) = self.state.transform.invert() else { return false };
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
            let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
            let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
            let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            let inv_m = inverse.0;
            let alpha = brush.alpha.clamp(0.0, 1.0);
            let mut lut = [[0u8; 4]; 256];
            for (k, entry) in lut.iter_mut().enumerate() {
                let c = stop_color(stops, k as f32 / 255.0);
                *entry = [
                    (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                    (c[3].clamp(0.0, 1.0) * alpha * 255.0 + 0.5) as u8,
                ];
            }
            let inv_tau = 1.0 / (2.0 * PI);
            let start_norm = start_angle.rem_euclid(2.0 * PI);
            let rr = slop_svg::fit_radii(rw, rh, radii);
            let (hx, hy) = (rw * 0.5, rh * 0.5);
            let (cx, cy) = (rx + hx, ry + hy);
            let rgba = &mut self.image.rgba;
            let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
            let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
            let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
            let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
            let inner_y_top = ry + 1.0;
            let inner_y_bot = ry + rh - 1.0;
            #[inline(always)]
            fn fast_conic_t(uy: f32, ux: f32, start_norm: f32, inv_tau: f32) -> f32 {
                let ax = ux.abs();
                let ay = uy.abs();
                let mx = ax.max(ay);
                let mut r = if mx == 0.0 {
                    0.0
                } else {
                    let a = ax.min(ay) / mx;
                    let s = a * a;
                    let mut p = ((-0.0464964749 * s + 0.15931422) * s - 0.327622764) * s * a + a;
                    if ay > ax { p = std::f32::consts::FRAC_PI_2 - p; }
                    if ux < 0.0 { p = PI - p; }
                    if uy < 0.0 { p = -p; }
                    p
                };
                r -= start_norm;
                let mut t = r * inv_tau;
                if t < 0.0 {
                    t += 1.0;
                    if t < 0.0 { t += 1.0; }
                } else if t >= 1.0 {
                    t -= 1.0;
                }
                t.clamp(0.0, 1.0)
            }
            #[inline(always)]
            fn blend_conic_px(rgba: &mut [u8], di: usize, s: [u8; 4], sa: u32) {
                if sa >= 255 {
                    rgba[di] = s[0];
                    rgba[di + 1] = s[1];
                    rgba[di + 2] = s[2];
                    rgba[di + 3] = 255;
                } else if sa > 0 {
                    let da = rgba[di + 3] as u32;
                    if da == 0 {
                        rgba[di] = s[0];
                        rgba[di + 1] = s[1];
                        rgba[di + 2] = s[2];
                        rgba[di + 3] = sa as u8;
                    } else if da == 255 {
                        let inv_sa = 255 - sa;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * inv_sa + 127) / 255) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * inv_sa + 127) / 255) as u8;
                    } else {
                        let inv_sa = 255 - sa;
                        let da_inv = (da * inv_sa + 127) / 255;
                        let out_a = sa + da_inv;
                        let half = out_a >> 1;
                        rgba[di] = ((s[0] as u32 * sa + rgba[di] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 1] = ((s[1] as u32 * sa + rgba[di + 1] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 2] = ((s[2] as u32 * sa + rgba[di + 2] as u32 * da_inv + half) / out_a) as u8;
                        rgba[di + 3] = out_a.min(255) as u8;
                    }
                }
            }
            let blend_conic_sdf = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y: f32, cy_cov: f32, ux0: f32, uy0: f32| {
                let mut ux = ux0;
                let mut uy = uy0;
                for px in rx0..rx1 {
                    let pf_x = px as f32;
                    let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                    if cx_cov > 0.0 {
                        let x = pf_x + 0.5 - cx;
                        let rad = if x > 0.0 {
                            if y < 0.0 { rr[1] } else { rr[2] }
                        } else if y < 0.0 {
                            rr[0]
                        } else {
                            rr[3]
                        };
                        let qx = x.abs() - hx + rad;
                        let qy = y.abs() - hy + rad;
                        let out_d = if qx > 0.0 && qy > 0.0 {
                            (qx * qx + qy * qy).sqrt()
                        } else {
                            qx.max(0.0).max(qy.max(0.0))
                        };
                        let dist = out_d + qx.max(qy).min(0.0) - rad;
                        let clip_cov = (0.5 - dist).clamp(0.0, 1.0);
                        let cov = cx_cov * cy_cov * clip_cov;
                        if cov > 0.0 {
                            let t = fast_conic_t(uy, ux, start_norm, inv_tau);
                            let idx = (t * 255.0 + 0.5) as usize;
                            let s = lut[idx];
                            let sa = if cov >= 1.0 - 1e-6 { s[3] as u32 } else { ((s[3] as f32 * cov) + 0.5) as u32 };
                            blend_conic_px(rgba, row + px * 4, s, sa);
                        }
                    }
                    ux += inv_m[0];
                    uy += inv_m[1];
                }
            };
            let blend_conic_flat = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, ux0: f32, uy0: f32| {
                let mut ux = ux0;
                let mut uy = uy0;
                for px in rx0..rx1 {
                    let t = fast_conic_t(uy, ux, start_norm, inv_tau);
                    let idx = (t * 255.0 + 0.5) as usize;
                    let s = lut[idx];
                    blend_conic_px(rgba, row + px * 4, s, s[3] as u32);
                    ux += inv_m[0];
                    uy += inv_m[1];
                }
            };
            for py in y0..y1 {
                let pf_y = py as f32;
                let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                if !(cy_cov > 0.0) {
                    continue;
                }
                let y = pf_y + 0.5 - cy;
                let row = py * w * 4;
                let ux_row = (pf_y + 0.5) * inv_m[2] + inv_m[4] - center.x;
                let uy_row = (pf_y + 0.5) * inv_m[3] + inv_m[5] - center.y;
                let full_y = cy_cov >= 1.0 - 1e-6;
                if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    if full_x0 > x0 {
                        let fx = x0 as f32 + 0.5;
                        blend_conic_sdf(rgba, row, x0, full_x0, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                    let fx = full_x0 as f32 + 0.5;
                    blend_conic_flat(rgba, row, full_x0, full_x1, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    if x1 > full_x1 {
                        let fx = full_x1 as f32 + 0.5;
                        blend_conic_sdf(rgba, row, full_x1, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    if corner_x0 > x0 {
                        let fx = x0 as f32 + 0.5;
                        blend_conic_sdf(rgba, row, x0, corner_x0, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                    let fx = corner_x0 as f32 + 0.5;
                    blend_conic_flat(rgba, row, corner_x0, corner_x1, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    if x1 > corner_x1 {
                        let fx = corner_x1 as f32 + 0.5;
                        blend_conic_sdf(rgba, row, corner_x1, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                    }
                } else {
                    let fx = x0 as f32 + 0.5;
                    blend_conic_sdf(rgba, row, x0, x1, y, cy_cov, fx * inv_m[0] + ux_row, fx * inv_m[1] + uy_row);
                }
            }
            self.mark_dirty();
            return true;
        }
        // Analytical rounded-rect / circle clip fast path for Paint::Image (e.g. circular
        // avatar drawImage): evaluate SDF inline over the clamped intersection with zero
        // clip-mask or shape-mask heap allocation.
        if self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
            && radii != [0.0; 4]
            && let Paint::Image { image, to_image, repeat, smooth, clamp } = &brush.paint
            && image.width > 0
            && image.height > 0
        {
            if !(rw > 0.0 && rh > 0.0) {
                return true;
            }
            let Some(inverse) = self.state.transform.invert() else { return false };
            self.ensure_cpu();
            self.cpu_dirty_for_gpu = true;
            self.gpu_clear_first = false;
            let (w, h) = (self.width(), self.height());
            let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(w);
            let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(h);
            let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(w);
            let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(h);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            let rr = slop_svg::fit_radii(rw, rh, radii);
            let (hx, hy) = (rw * 0.5, rh * 0.5);
            let (cx, cy) = (rx + hx, ry + hy);
            let combined = to_image.then(inverse);
            let cm = combined.0;
            let alpha = brush.alpha;
            let alpha_u32 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
            let full_alpha = alpha_u32 >= 255;
            if alpha_u32 == 0 {
                return true;
            }
            let rgba = &mut self.image.rgba;
            let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
            let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
            let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
            let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
            let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
            let inner_y_top = ry + 1.0;
            let inner_y_bot = ry + rh - 1.0;
            let axis_aligned_img = cm[1].abs() < 1e-6 && cm[2].abs() < 1e-6;
            let (iw, ih) = (image.width as usize, image.height as usize);
            let src = &image.rgba;
            let stride = iw * 4;
            let (x_lo, x_hi, y_lo, y_hi) = match *clamp {
                Some([lx0, ly0, lx1, ly1]) => (
                    lx0.max(0.0),
                    (lx1 - 1.0).clamp(0.0, (iw - 1) as f32),
                    ly0.max(0.0),
                    (ly1 - 1.0).clamp(0.0, (ih - 1) as f32),
                ),
                None => (0.0, (iw - 1) as f32, 0.0, (ih - 1) as f32),
            };
            let x_max_idx = (x_hi.ceil() as usize).min(iw - 1);
            let y_max_idx = (y_hi.ceil() as usize).min(ih - 1);
            // Precompute 1D x_lut for axis-aligned bilinear/nearest rounded-clip drawImage & patterns.
            let (cx0_f, cy0_f, cx1_f, cy1_f) = clamp.map_or(
                (0.0f32, 0.0f32, iw as f32, ih as f32),
                |c| (c[0].floor(), c[1].floor(), c[2].ceil(), c[3].ceil()),
            );
            let unit_aligned_nearest = axis_aligned_img
                && (cm[0] - 1.0).abs() < 1e-5
                && (cm[3] - 1.0).abs() < 1e-5
                && (cm[4] - cm[4].round()).abs() < 1e-4
                && (cm[5] - cm[5].round()).abs() < 1e-4;
            let use_nearest_lut = axis_aligned_img && (!*smooth || unit_aligned_nearest);
            let use_bilinear_lut = axis_aligned_img && *smooth && !unit_aligned_nearest;
            let bilinear_lut: Vec<(usize, usize, u32)> = if use_bilinear_lut && x1 > x0 {
                let mut v = Vec::with_capacity(x1 - x0);
                let mut px_f = (x0 as f32 + 0.5) * cm[0] + cm[4];
                for _ in x0..x1 {
                    if repeat.0 {
                        let sx = px_f - 0.5;
                        let sx0_i = sx.floor() as i64;
                        let sx0 = sx0_i.rem_euclid(iw as i64) as usize;
                        let sx1 = (sx0_i + 1).rem_euclid(iw as i64) as usize;
                        let fx = ((sx - sx0_i as f32) * 256.0 + 0.5) as u32;
                        v.push((sx0 * 4, sx1 * 4, fx));
                    } else {
                        let sx = (px_f - 0.5).clamp(x_lo, x_hi);
                        let sx0 = sx.floor() as usize;
                        let sx1 = (sx0 + 1).min(x_max_idx);
                        let fx = ((sx - sx0 as f32) * 256.0 + 0.5) as u32;
                        v.push((sx0 * 4, sx1 * 4, fx));
                    }
                    px_f += cm[0];
                }
                v
            } else {
                Vec::new()
            };
            let nearest_lut: Vec<usize> = if use_nearest_lut && x1 > x0 {
                let mut v = Vec::with_capacity(x1 - x0);
                let lo_i = (cx0_f as i64).max(0);
                let hi_i = (cx1_f as i64 - 1).min(iw as i64 - 1);
                let mut px_f = (x0 as f32 + 0.5) * cm[0] + cm[4];
                for _ in x0..x1 {
                    if !px_f.is_finite() {
                        v.push(usize::MAX);
                    } else if repeat.0 {
                        let sx = (px_f.floor() as i64).rem_euclid(iw as i64) as usize;
                        v.push(sx * 4);
                    } else if px_f < cx0_f || px_f >= cx1_f {
                        v.push(usize::MAX);
                    } else {
                        let sx = (px_f.floor() as i64).clamp(lo_i, hi_i) as usize;
                        v.push(sx * 4);
                    }
                    px_f += cm[0];
                }
                v
            } else {
                Vec::new()
            };
            let blend_img_sdf = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y: f32, cy_cov: f32, ix_y: f32, iy_y: f32| {
                for px in rx0..rx1 {
                    let pf_x = px as f32;
                    let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                    if !(cx_cov > 0.0) {
                        continue;
                    }
                    let x = pf_x + 0.5 - cx;
                    let rad = if x > 0.0 {
                        if y < 0.0 { rr[1] } else { rr[2] }
                    } else if y < 0.0 {
                        rr[0]
                    } else {
                        rr[3]
                    };
                    let qx = x.abs() - hx + rad;
                    let qy = y.abs() - hy + rad;
                    let out_d = if qx > 0.0 && qy > 0.0 {
                        (qx * qx + qy * qy).sqrt()
                    } else {
                        qx.max(0.0).max(qy.max(0.0))
                    };
                    let d = qx.max(qy).min(0.0) + out_d - rad;
                    let clip_cov = (0.5 - d).clamp(0.0, 1.0);
                    let cov = cx_cov * cy_cov * clip_cov;
                    if !(cov > 0.0) {
                        continue;
                    }
                    let ix = cm[0] * (pf_x + 0.5) + ix_y;
                    let iy = cm[1] * (pf_x + 0.5) + iy_y;
                    let color = sample_image(image, Point { x: ix, y: iy }, *repeat, *smooth, *clamp);
                    let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                    if !(sa > 0.0) {
                        continue;
                    }
                    let idx = row + px * 4;
                    if full_alpha && sa >= 0.9999 {
                        rgba[idx] = (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        rgba[idx + 1] = (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        rgba[idx + 2] = (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        rgba[idx + 3] = 255;
                    } else {
                        let s8 = [
                            (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        ];
                        source_over_pixel_fast(&mut rgba[idx..idx + 4], color, s8, sa);
                    }
                }
            };
            let blend_img_flat_bilinear = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, r0_off: usize, r1_off: usize, fy: u32, ify: u32| {
                for px in rx0..rx1 {
                    let (sx0_off, sx1_off, fx) = bilinear_lut[px - x0];
                    let ifx = 256 - fx;
                    let p00 = r0_off + sx0_off;
                    let p10 = r0_off + sx1_off;
                    let p01 = r1_off + sx0_off;
                    let p11 = r1_off + sx1_off;
                    let w00 = (ifx * ify) >> 8;
                    let w10 = (fx * ify) >> 8;
                    let w01 = (ifx * fy) >> 8;
                    let w11 = (fx * fy) >> 8;
                    let a00 = src[p00 + 3] as u32;
                    let a10 = src[p10 + 3] as u32;
                    let a01 = src[p01 + 3] as u32;
                    let a11 = src[p11 + 3] as u32;
                    let di = row + px * 4;
                    if full_alpha && (a00 & a10 & a01 & a11) == 255 {
                        rgba[di] = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255) as u8;
                        rgba[di + 1] = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255) as u8;
                        rgba[di + 2] = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255) as u8;
                        rgba[di + 3] = 255;
                    } else {
                        let raw_a = ((a00 * w00 + a10 * w10 + a01 * w01 + a11 * w11 + 128) >> 8).min(255);
                        let sa8 = if full_alpha { raw_a } else { (raw_a * alpha_u32 + 127) / 255 };
                        if sa8 > 0 {
                            let sr = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255);
                            let sg = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255);
                            let sb = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255);
                            let da8 = rgba[di + 3] as u32;
                            if da8 == 0 {
                                rgba[di] = sr as u8;
                                rgba[di + 1] = sg as u8;
                                rgba[di + 2] = sb as u8;
                                rgba[di + 3] = sa8 as u8;
                            } else if da8 == 255 {
                                let inv = 255 - sa8;
                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                            } else {
                                let inv = 255 - sa8;
                                let da_inv = (da8 * inv + 127) / 255;
                                let out_a = sa8 + da_inv;
                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                }
            };
            let blend_img_flat_nearest = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, r_off: usize| {
                for px in rx0..rx1 {
                    let sx_off = nearest_lut[px - x0];
                    if sx_off == usize::MAX {
                        continue;
                    }
                    let p = r_off + sx_off;
                    let a = src[p + 3] as u32;
                    let di = row + px * 4;
                    if full_alpha && a == 255 {
                        rgba[di..di + 4].copy_from_slice(&src[p..p + 4]);
                    } else {
                        let sa8 = if full_alpha { a } else { (a * alpha_u32 + 127) / 255 };
                        if sa8 > 0 {
                            let sr = src[p] as u32;
                            let sg = src[p + 1] as u32;
                            let sb = src[p + 2] as u32;
                            let da8 = rgba[di + 3] as u32;
                            if da8 == 0 {
                                rgba[di] = sr as u8;
                                rgba[di + 1] = sg as u8;
                                rgba[di + 2] = sb as u8;
                                rgba[di + 3] = sa8 as u8;
                            } else if da8 == 255 {
                                let inv = 255 - sa8;
                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                            } else {
                                let inv = 255 - sa8;
                                let da_inv = (da8 * inv + 127) / 255;
                                let out_a = sa8 + da_inv;
                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                rgba[di + 3] = out_a.min(255) as u8;
                            }
                        }
                    }
                }
            };
            let y_lo_i = (cy0_f as i64).max(0);
            let y_hi_i = (cy1_f as i64 - 1).min(ih as i64 - 1);
            for py in y0..y1 {
                let pf_y = py as f32;
                let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                if !(cy_cov > 0.0) {
                    continue;
                }
                let y = pf_y + 0.5 - cy;
                let row = py * w * 4;
                let ix_y = cm[2] * (pf_y + 0.5) + cm[4];
                let iy_y = cm[3] * (pf_y + 0.5) + cm[5];
                let full_y = cy_cov >= 1.0 - 1e-6;
                if !bilinear_lut.is_empty() && full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    let (sy0, sy1, fy) = if repeat.1 {
                        let sy = iy_y - 0.5;
                        let sy0_i = sy.floor() as i64;
                        (sy0_i.rem_euclid(ih as i64) as usize, (sy0_i + 1).rem_euclid(ih as i64) as usize, ((sy - sy0_i as f32) * 256.0 + 0.5) as u32)
                    } else {
                        let sy = (iy_y - 0.5).clamp(y_lo, y_hi);
                        let sy0 = sy.floor() as usize;
                        (sy0, (sy0 + 1).min(y_max_idx), ((sy - sy0 as f32) * 256.0 + 0.5) as u32)
                    };
                    if full_x0 > x0 {
                        blend_img_sdf(rgba, row, x0, full_x0, y, cy_cov, ix_y, iy_y);
                    }
                    blend_img_flat_bilinear(rgba, row, full_x0, full_x1, sy0 * stride, sy1 * stride, fy, 256 - fy);
                    if x1 > full_x1 {
                        blend_img_sdf(rgba, row, full_x1, x1, y, cy_cov, ix_y, iy_y);
                    }
                } else if !bilinear_lut.is_empty() && full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    let (sy0, sy1, fy) = if repeat.1 {
                        let sy = iy_y - 0.5;
                        let sy0_i = sy.floor() as i64;
                        (sy0_i.rem_euclid(ih as i64) as usize, (sy0_i + 1).rem_euclid(ih as i64) as usize, ((sy - sy0_i as f32) * 256.0 + 0.5) as u32)
                    } else {
                        let sy = (iy_y - 0.5).clamp(y_lo, y_hi);
                        let sy0 = sy.floor() as usize;
                        (sy0, (sy0 + 1).min(y_max_idx), ((sy - sy0 as f32) * 256.0 + 0.5) as u32)
                    };
                    if corner_x0 > x0 {
                        blend_img_sdf(rgba, row, x0, corner_x0, y, cy_cov, ix_y, iy_y);
                    }
                    blend_img_flat_bilinear(rgba, row, corner_x0, corner_x1, sy0 * stride, sy1 * stride, fy, 256 - fy);
                    if x1 > corner_x1 {
                        blend_img_sdf(rgba, row, corner_x1, x1, y, cy_cov, ix_y, iy_y);
                    }
                } else if !nearest_lut.is_empty() && full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                    if full_x0 > x0 {
                        blend_img_sdf(rgba, row, x0, full_x0, y, cy_cov, ix_y, iy_y);
                    }
                    if repeat.1 && iy_y.is_finite() {
                        let sy = (iy_y.floor() as i64).rem_euclid(ih as i64) as usize;
                        blend_img_flat_nearest(rgba, row, full_x0, full_x1, sy * stride);
                    } else if iy_y.is_finite() && iy_y >= cy0_f && iy_y < cy1_f {
                        let sy = (iy_y.floor() as i64).clamp(y_lo_i, y_hi_i) as usize;
                        blend_img_flat_nearest(rgba, row, full_x0, full_x1, sy * stride);
                    }
                    if x1 > full_x1 {
                        blend_img_sdf(rgba, row, full_x1, x1, y, cy_cov, ix_y, iy_y);
                    }
                } else if !nearest_lut.is_empty() && full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                    if corner_x0 > x0 {
                        blend_img_sdf(rgba, row, x0, corner_x0, y, cy_cov, ix_y, iy_y);
                    }
                    if repeat.1 && iy_y.is_finite() {
                        let sy = (iy_y.floor() as i64).rem_euclid(ih as i64) as usize;
                        blend_img_flat_nearest(rgba, row, corner_x0, corner_x1, sy * stride);
                    } else if iy_y.is_finite() && iy_y >= cy0_f && iy_y < cy1_f {
                        let sy = (iy_y.floor() as i64).clamp(y_lo_i, y_hi_i) as usize;
                        blend_img_flat_nearest(rgba, row, corner_x0, corner_x1, sy * stride);
                    }
                    if x1 > corner_x1 {
                        blend_img_sdf(rgba, row, corner_x1, x1, y, cy_cov, ix_y, iy_y);
                    }
                } else {
                    blend_img_sdf(rgba, row, x0, x1, y, cy_cov, ix_y, iy_y);
                }
            }
            self.mark_dirty();
            return true;
        }
        let Some([clip_x0, clip_y0, clip_x1, clip_y1]) = self.cpu_rect_clip_bounds() else { return false };
        match &brush.paint {
            Paint::Color(_) => {}
            Paint::Linear { from, to, stops } if !stops.is_empty() => {
                let Some(inverse) = self.state.transform.invert() else { return false };
                let d = *to - *from;
                let len2 = d.dot(d);
                if !(len2 > 0.0) {
                    return true;
                }
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let (w, h) = (self.width(), self.height());
                let cx0 = ax0.max(clip_x0).min(clip_x1);
                let cy0 = ay0.max(clip_y0).min(clip_y1);
                let cx1 = ax1.max(clip_x0).min(clip_x1);
                let cy1 = ay1.max(clip_y0).min(clip_y1);
                if cx1 <= cx0 || cy1 <= cy0 {
                    return true;
                }
                let inv_len2 = 1.0 / len2;
                let [a, b, c, dd, e, f] = inverse.0;
                let dt_dx = (a * d.x + b * d.y) * inv_len2;
                let dt_dy = (c * d.x + dd * d.y) * inv_len2;
                let t_origin = ((e - from.x) * d.x + (f - from.y) * d.y) * inv_len2;

                #[derive(Clone, Copy)]
                struct GradSeg {
                    o0: f32,
                    o1: f32,
                    inv_d: f32,
                    c0_255: [f32; 3],
                    dc_255: [f32; 3],
                }
                let all_opaque = brush.alpha >= 1.0 && stops.iter().all(|(_, col)| col[3] >= 1.0);
                let ix0 = (cx0.ceil() as usize).min(w);
                let iy0 = (cy0.ceil() as usize).min(h);
                let ix1 = (cx1.floor() as usize).min(w);
                let iy1 = (cy1.floor() as usize).min(h);
                let fx0 = (cx0.floor() as usize).min(w);
                let fy0 = (cy0.floor() as usize).min(h);
                let fx1 = (cx1.ceil() as usize).min(w);
                let fy1 = (cy1.ceil() as usize).min(h);
                let rgba = &mut self.image.rgba;

                if ix1 > ix0 && iy1 > iy0 {
                    if all_opaque && stops.len() <= 16 {
                        let first_o = stops[0].0;
                        let first_px = [
                            (stops[0].1[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (stops[0].1[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (stops[0].1[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            255u8,
                        ];
                        let last_c = stops[stops.len() - 1].1;
                        let last_px = [
                            (last_c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (last_c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (last_c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            255u8,
                        ];
                        let mut segs = [GradSeg { o0: 0.0, o1: 0.0, inv_d: 0.0, c0_255: [0.0; 3], dc_255: [0.0; 3] }; 15];
                        let n_segs = stops.len().saturating_sub(1);
                        for (i, pair) in stops.windows(2).enumerate() {
                            let ((o0, c0), (o1, c1)) = (pair[0], pair[1]);
                            let c0c = [c0[0].clamp(0.0, 1.0) * 255.0, c0[1].clamp(0.0, 1.0) * 255.0, c0[2].clamp(0.0, 1.0) * 255.0];
                            let c1c = [c1[0].clamp(0.0, 1.0) * 255.0, c1[1].clamp(0.0, 1.0) * 255.0, c1[2].clamp(0.0, 1.0) * 255.0];
                            segs[i] = GradSeg {
                                o0,
                                o1,
                                inv_d: if o1 > o0 { 1.0 / (o1 - o0) } else { 0.0 },
                                c0_255: [c0c[0] + 0.5, c0c[1] + 0.5, c0c[2] + 0.5],
                                dc_255: [c1c[0] - c0c[0], c1c[1] - c0c[1], c1c[2] - c0c[2]],
                            };
                        }
                        let active_segs = &segs[..n_segs];
                        if dt_dx > 1e-7 && n_segs >= 1 {
                            // Branch-free 16.16 fixed-point span rasterizer: each scanline
                            // splits monotonically at stop offsets into contiguous spans with
                            // zero per-pixel branches or float math.
                            let inv_dt_dx = 1.0 / dt_dx;
                            let first_px32 = u32::from_ne_bytes(first_px);
                            let last_px32 = u32::from_ne_bytes(last_px);
                            let last_o = stops[stops.len() - 1].0;
                            let span_w = ix1 - ix0;
                            let mut seg_step = [[0i32; 3]; 15];
                            for (i, seg) in active_segs.iter().enumerate() {
                                let dk = dt_dx * seg.inv_d;
                                seg_step[i] = [
                                    (seg.dc_255[0] * dk * 65536.0).round() as i32,
                                    (seg.dc_255[1] * dk * 65536.0).round() as i32,
                                    (seg.dc_255[2] * dk * 65536.0).round() as i32,
                                ];
                            }
                            for y in iy0..iy1 {
                                let row_bytes = &mut rgba[(y * w + ix0) * 4..(y * w + ix1) * 4];
                                let t0 = t_origin + (ix0 as f32 + 0.5) * dt_dx + (y as f32 + 0.5) * dt_dy;
                                let mut cur = 0usize;
                                // Left pad: t <= first_o
                                if t0 <= first_o {
                                    let n_pad = (((first_o - t0) * inv_dt_dx).floor() as isize + 1).clamp(0, span_w as isize) as usize;
                                    if n_pad > 0 {
                                        let (pre, mid, suf) = unsafe { row_bytes[..n_pad * 4].align_to_mut::<u32>() };
                                        if pre.is_empty() && suf.is_empty() {
                                            mid.fill(first_px32);
                                        } else {
                                            for dst in row_bytes[..n_pad * 4].chunks_exact_mut(4) {
                                                dst.copy_from_slice(&first_px);
                                            }
                                        }
                                        cur = n_pad;
                                    }
                                }
                                // Monotonic gradient stop segments
                                for (si, seg) in active_segs.iter().enumerate() {
                                    if cur >= span_w {
                                        break;
                                    }
                                    let t_cur = t0 + cur as f32 * dt_dx;
                                    if t_cur >= seg.o1 {
                                        continue;
                                    }
                                    let end = if seg.o1 > t0 {
                                        (((seg.o1 - t0) * inv_dt_dx).ceil() as usize).min(span_w)
                                    } else {
                                        cur
                                    };
                                    if end <= cur {
                                        continue;
                                    }
                                    let k0 = if seg.inv_d > 0.0 { ((t_cur - seg.o0) * seg.inv_d).clamp(0.0, 1.0) } else { 1.0 };
                                    let mut r = ((seg.c0_255[0] + seg.dc_255[0] * k0) * 65536.0) as i32;
                                    let mut g = ((seg.c0_255[1] + seg.dc_255[1] * k0) * 65536.0) as i32;
                                    let mut b = ((seg.c0_255[2] + seg.dc_255[2] * k0) * 65536.0) as i32;
                                    let [dr, dg, db] = seg_step[si];
                                    let (pre, mid, suf) = unsafe { row_bytes[cur * 4..end * 4].align_to_mut::<u32>() };
                                    if cfg!(target_endian = "little") && pre.is_empty() && suf.is_empty() {
                                        for px in mid {
                                            let rv = (r >> 16) as u32 & 0xff;
                                            let gv = (g >> 16) as u32 & 0xff;
                                            let bv = (b >> 16) as u32 & 0xff;
                                            *px = rv | (gv << 8) | (bv << 16) | 0xff00_0000;
                                            r = r.wrapping_add(dr);
                                            g = g.wrapping_add(dg);
                                            b = b.wrapping_add(db);
                                        }
                                    } else {
                                        for dst in row_bytes[cur * 4..end * 4].chunks_exact_mut(4) {
                                            dst[0] = (r >> 16).clamp(0, 255) as u8;
                                            dst[1] = (g >> 16).clamp(0, 255) as u8;
                                            dst[2] = (b >> 16).clamp(0, 255) as u8;
                                            dst[3] = 255;
                                            r = r.wrapping_add(dr);
                                            g = g.wrapping_add(dg);
                                            b = b.wrapping_add(db);
                                        }
                                    }
                                    cur = end;
                                }
                                // Right pad: t >= last_o
                                if cur < span_w {
                                    let _ = last_o;
                                    let (pre, mid, suf) = unsafe { row_bytes[cur * 4..].align_to_mut::<u32>() };
                                    if pre.is_empty() && suf.is_empty() {
                                        mid.fill(last_px32);
                                    } else {
                                        for dst in row_bytes[cur * 4..].chunks_exact_mut(4) {
                                            dst.copy_from_slice(&last_px);
                                        }
                                    }
                                }
                            }
                        } else {
                            for y in iy0..iy1 {
                                let start = (y * w + ix0) * 4;
                                let end = (y * w + ix1) * 4;
                                let mut t = t_origin + (ix0 as f32 + 0.5) * dt_dx + (y as f32 + 0.5) * dt_dy;
                                for dst in rgba[start..end].chunks_exact_mut(4) {
                                    if t <= first_o {
                                        dst.copy_from_slice(&first_px);
                                    } else {
                                        let mut wrote = false;
                                        for seg in active_segs {
                                            if t < seg.o1 {
                                                let k = if seg.inv_d > 0.0 { (t - seg.o0) * seg.inv_d } else { 1.0 };
                                                dst[0] = (seg.c0_255[0] + seg.dc_255[0] * k) as u8;
                                                dst[1] = (seg.c0_255[1] + seg.dc_255[1] * k) as u8;
                                                dst[2] = (seg.c0_255[2] + seg.dc_255[2] * k) as u8;
                                                dst[3] = 255;
                                                wrote = true;
                                                break;
                                            }
                                        }
                                        if !wrote {
                                            dst.copy_from_slice(&last_px);
                                        }
                                    }
                                    t += dt_dx;
                                }
                            }
                        }
                    } else {
                        // Precompute 256-entry RGBA8 gradient LUT once and blend with
                        // 8-bit integer SourceOver in the interior loop (avoids per-pixel
                        // stop_color scan and float division on opaque destinations).
                        let mut lut = [[0u8; 4]; 256];
                        for (i, entry) in lut.iter_mut().enumerate() {
                            let c = stop_color(stops, i as f32 / 255.0);
                            let sa_u8 = ((c[3] * brush.alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                            *entry = [
                                (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                sa_u8,
                            ];
                        }
                        let step_fp = (dt_dx * 255.0 * 65536.0) as i32;
                        for y in iy0..iy1 {
                            let start = (y * w + ix0) * 4;
                            let end = (y * w + ix1) * 4;
                            let t_init = t_origin + (ix0 as f32 + 0.5) * dt_dx + (y as f32 + 0.5) * dt_dy;
                            let mut t_fp = (t_init * 255.0 * 65536.0) as i32;
                            for dst in rgba[start..end].chunks_exact_mut(4) {
                                let idx = (t_fp >> 16).clamp(0, 255) as usize;
                                let s = lut[idx];
                                let sa = s[3] as u32;
                                if sa == 255 {
                                    dst.copy_from_slice(&s);
                                } else if sa > 0 {
                                    let da = dst[3] as u32;
                                    if da == 255 {
                                        let inv = 255 - sa;
                                        dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * inv + 127) / 255) as u8;
                                        dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * inv + 127) / 255) as u8;
                                        dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * inv + 127) / 255) as u8;
                                    } else if da == 0 {
                                        dst.copy_from_slice(&s);
                                    } else {
                                        let inv = 255 - sa;
                                        let da_inv = (da * inv + 127) / 255;
                                        let out_a = sa + da_inv;
                                        if out_a > 0 {
                                            dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[3] = out_a as u8;
                                        }
                                    }
                                }
                                t_fp = t_fp.wrapping_add(step_fp);
                            }
                        }
                    }
                }
                let is_int = fx0 == ix0 && fy0 == iy0 && fx1 == ix1 && fy1 == iy1;
                if !is_int {
                    let mut blend_row = |y: usize, xs: usize, xe: usize| {
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            return;
                        }
                        let row = y * w * 4;
                        let mut t = t_origin + (xs as f32 + 0.5) * dt_dx + (yf + 0.5) * dt_dy;
                        for x in xs..xe {
                            let xf = x as f32;
                            let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                            let cov = cov_x * cov_y;
                            if cov > 0.0 {
                                let color = stop_color(stops, t);
                                let sa = (color[3] * brush.alpha * cov).clamp(0.0, 1.0);
                                if sa > 0.0 {
                                    let src_u8 = [
                                        (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    ];
                                    let i = row + x * 4;
                                    source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                                }
                            }
                            t += dt_dx;
                        }
                    };
                    if iy1 > iy0 && ix1 > ix0 {
                        if fy0 < iy0 {
                            blend_row(fy0, fx0, fx1);
                        }
                        if fy1 > iy1 {
                            blend_row(iy1, fx0, fx1);
                        }
                        if fx0 < ix0 {
                            for y in iy0..iy1 {
                                blend_row(y, fx0, ix0);
                            }
                        }
                        if fx1 > ix1 {
                            for y in iy0..iy1 {
                                blend_row(y, ix1, fx1);
                            }
                        }
                    } else {
                        for y in fy0..fy1 {
                            blend_row(y, fx0, fx1);
                        }
                    }
                }
                self.mark_dirty();
                return true;
            }
            Paint::Radial { c0, r0, c1, r1, stops } if !stops.is_empty() => {
                let Some(inverse) = self.state.transform.invert() else { return false };
                if *c0 == *c1 && *r0 == *r1 {
                    return true;
                }
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let (w, h) = (self.width(), self.height());
                let cx0 = ax0.max(clip_x0).min(clip_x1);
                let cy0 = ay0.max(clip_y0).min(clip_y1);
                let cx1 = ax1.max(clip_x0).min(clip_x1);
                let cy1 = ay1.max(clip_y0).min(clip_y1);
                if cx1 <= cx0 || cy1 <= cy0 {
                    return true;
                }
                let fx0 = (cx0.floor() as usize).min(w);
                let fy0 = (cy0.floor() as usize).min(h);
                let fx1 = (cx1.ceil() as usize).min(w);
                let fy1 = (cy1.ceil() as usize).min(h);
                if fx1 <= fx0 || fy1 <= fy0 {
                    return true;
                }
                let inv_m = inverse.0;
                let concentric = *c0 == *c1 && *r1 > *r0;
                let dr = *r1 - *r0;
                let inv_dr = if concentric { 1.0 / dr } else { 0.0 };
                let r1_sq = (*r1) * (*r1);
                let outer_transparent = concentric && stops[stops.len() - 1].1[3] <= 0.0;
                let alpha = brush.alpha;
                let all_opaque = concentric && alpha >= 1.0 && stops.iter().all(|s| s.1[3] >= 1.0);
                let rgba = &mut self.image.rgba;
                let ix0 = (cx0.ceil() as usize).clamp(fx0, fx1);
                let ix1 = (cx1.floor() as usize).clamp(ix0, fx1);
                let iy0 = (cy0.ceil() as usize).clamp(fy0, fy1);
                let iy1 = (cy1.floor() as usize).clamp(iy0, fy1);
                if all_opaque && iy1 > iy0 && ix1 > ix0 {
                    let mut lut = [[0u8; 4]; 256];
                    for (k, entry) in lut.iter_mut().enumerate() {
                        let c = stop_color(stops, k as f32 / 255.0);
                        *entry = [
                            (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            255,
                        ];
                    }
                    let scale = inv_dr * 255.0;
                    let bias = -(*r0) * scale + 0.5;
                    let step_x = inv_m[0];
                    let step_y = inv_m[1];
                    for y in iy0..iy1 {
                        let py = y as f32 + 0.5;
                        let row = y * w * 4;
                        let mut dx = (ix0 as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4] - c0.x;
                        let mut dy = (ix0 as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5] - c0.y;
                        let mut x = ix0;
                        #[cfg(target_arch = "x86_64")]
                        if is_x86_feature_detected!("sse2") {
                            // SAFETY: SSE2 is guaranteed on x86_64 and verified above.
                            unsafe {
                                use std::arch::x86_64::*;
                                let v_scale = _mm_set1_ps(scale);
                                let v_bias = _mm_set1_ps(bias);
                                let v_zero = _mm_setzero_ps();
                                let v_max = _mm_set1_ps(255.0);
                                let v_step4x = _mm_set1_ps(step_x * 4.0);
                                let v_step4y = _mm_set1_ps(step_y * 4.0);
                                let mut v_dx = _mm_set_ps(dx + step_x * 3.0, dx + step_x * 2.0, dx + step_x, dx);
                                let mut v_dy = _mm_set_ps(dy + step_y * 3.0, dy + step_y * 2.0, dy + step_y, dy);
                                let mut idxs = [0i32; 4];
                                while x + 4 <= ix1 {
                                    let d2 = _mm_add_ps(_mm_mul_ps(v_dx, v_dx), _mm_mul_ps(v_dy, v_dy));
                                    let dist = _mm_sqrt_ps(d2);
                                    let t = _mm_add_ps(_mm_mul_ps(dist, v_scale), v_bias);
                                    let clamped = _mm_min_ps(_mm_max_ps(t, v_zero), v_max);
                                    let vi = _mm_cvttps_epi32(clamped);
                                    _mm_storeu_si128(idxs.as_mut_ptr() as *mut __m128i, vi);
                                    let p = row + x * 4;
                                    rgba[p..p + 4].copy_from_slice(&lut[idxs[0] as usize]);
                                    rgba[p + 4..p + 8].copy_from_slice(&lut[idxs[1] as usize]);
                                    rgba[p + 8..p + 12].copy_from_slice(&lut[idxs[2] as usize]);
                                    rgba[p + 12..p + 16].copy_from_slice(&lut[idxs[3] as usize]);
                                    v_dx = _mm_add_ps(v_dx, v_step4x);
                                    v_dy = _mm_add_ps(v_dy, v_step4y);
                                    x += 4;
                                }
                                dx += (x - ix0) as f32 * step_x;
                                dy += (x - ix0) as f32 * step_y;
                            }
                        }
                        while x < ix1 {
                            let idx = ((dx * dx + dy * dy).sqrt() * scale + bias).clamp(0.0, 255.0) as usize;
                            let p = row + x * 4;
                            rgba[p..p + 4].copy_from_slice(&lut[idx]);
                            dx += step_x;
                            dy += step_y;
                            x += 1;
                        }
                    }
                } else if concentric && iy1 > iy0 && ix1 > ix0 {
                    // SSE2 4-wide 256-entry RGBA8 LUT + integer SourceOver fast path
                    // for translucent concentric radial gradients (glows, vignettes, alpha < 1).
                    let mut lut = [[0u8; 4]; 256];
                    for (k, entry) in lut.iter_mut().enumerate() {
                        let c = stop_color(stops, k as f32 / 255.0);
                        let sa_u8 = ((c[3] * alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        *entry = [
                            (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            sa_u8,
                        ];
                    }
                    #[inline(always)]
                    fn blend_u8_over(dst: &mut [u8], s: [u8; 4]) {
                        let sa = s[3] as u32;
                        if sa == 0 {
                            return;
                        }
                        if sa == 255 {
                            dst.copy_from_slice(&s);
                            return;
                        }
                        let da = dst[3] as u32;
                        if da == 255 {
                            let inv = 255 - sa;
                            dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * inv + 127) / 255) as u8;
                            dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * inv + 127) / 255) as u8;
                            dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * inv + 127) / 255) as u8;
                        } else if da == 0 {
                            dst.copy_from_slice(&s);
                        } else {
                            let inv = 255 - sa;
                            let da_inv = (da * inv + 127) / 255;
                            let out_a = sa + da_inv;
                            if out_a > 0 {
                                dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                dst[3] = out_a as u8;
                            }
                        }
                    }
                    let scale = inv_dr * 255.0;
                    let bias = -(*r0) * scale + 0.5;
                    let step_x = inv_m[0];
                    let step_y = inv_m[1];
                    for y in iy0..iy1 {
                        let py = y as f32 + 0.5;
                        let row = y * w * 4;
                        let mut dx = (ix0 as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4] - c0.x;
                        let mut dy = (ix0 as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5] - c0.y;
                        let mut x = ix0;
                        #[cfg(target_arch = "x86_64")]
                        if is_x86_feature_detected!("sse2") {
                            unsafe {
                                use std::arch::x86_64::*;
                                let v_scale = _mm_set1_ps(scale);
                                let v_bias = _mm_set1_ps(bias);
                                let v_zero = _mm_setzero_ps();
                                let v_max = _mm_set1_ps(255.0);
                                let v_step4x = _mm_set1_ps(step_x * 4.0);
                                let v_step4y = _mm_set1_ps(step_y * 4.0);
                                let mut v_dx = _mm_set_ps(dx + step_x * 3.0, dx + step_x * 2.0, dx + step_x, dx);
                                let mut v_dy = _mm_set_ps(dy + step_y * 3.0, dy + step_y * 2.0, dy + step_y, dy);
                                let mut idxs = [0i32; 4];
                                while x + 4 <= ix1 {
                                    let d2 = _mm_add_ps(_mm_mul_ps(v_dx, v_dx), _mm_mul_ps(v_dy, v_dy));
                                    let dist = _mm_sqrt_ps(d2);
                                    let t = _mm_add_ps(_mm_mul_ps(dist, v_scale), v_bias);
                                    let clamped = _mm_min_ps(_mm_max_ps(t, v_zero), v_max);
                                    let vi = _mm_cvttps_epi32(clamped);
                                    _mm_storeu_si128(idxs.as_mut_ptr() as *mut __m128i, vi);
                                    let p = row + x * 4;
                                    blend_u8_over(&mut rgba[p..p + 4], lut[idxs[0] as usize]);
                                    blend_u8_over(&mut rgba[p + 4..p + 8], lut[idxs[1] as usize]);
                                    blend_u8_over(&mut rgba[p + 8..p + 12], lut[idxs[2] as usize]);
                                    blend_u8_over(&mut rgba[p + 12..p + 16], lut[idxs[3] as usize]);
                                    v_dx = _mm_add_ps(v_dx, v_step4x);
                                    v_dy = _mm_add_ps(v_dy, v_step4y);
                                    x += 4;
                                }
                                dx += (x - ix0) as f32 * step_x;
                                dy += (x - ix0) as f32 * step_y;
                            }
                        }
                        while x < ix1 {
                            let idx = ((dx * dx + dy * dy).sqrt() * scale + bias).clamp(0.0, 255.0) as usize;
                            let p = row + x * 4;
                            blend_u8_over(&mut rgba[p..p + 4], lut[idx]);
                            dx += step_x;
                            dy += step_y;
                            x += 1;
                        }
                    }
                } else if !concentric && iy1 > iy0 && ix1 > ix0 {
                    let mut lut = [[0u8; 4]; 256];
                    for (k, entry) in lut.iter_mut().enumerate() {
                        let c = stop_color(stops, k as f32 / 255.0);
                        let sa = (c[3].clamp(0.0, 1.0) * alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        *entry = [
                            (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            sa,
                        ];
                    }
                    #[inline(always)]
                    fn blend_u8_over(dst: &mut [u8], s: [u8; 4]) {
                        let sa = s[3] as u32;
                        if sa == 0 {
                            return;
                        }
                        if sa == 255 {
                            dst.copy_from_slice(&s);
                            return;
                        }
                        let da = dst[3] as u32;
                        if da == 0 {
                            dst.copy_from_slice(&s);
                            return;
                        }
                        let inv_sa = 255 - sa;
                        let out_a = sa * 255 + da * inv_sa;
                        let out_a_u8 = ((out_a + 127) / 255) as u8;
                        if out_a_u8 == 0 {
                            dst.fill(0);
                            return;
                        }
                        let half = out_a / 2;
                        dst[0] = ((s[0] as u32 * sa * 255 + dst[0] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[1] = ((s[1] as u32 * sa * 255 + dst[1] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[2] = ((s[2] as u32 * sa * 255 + dst[2] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[3] = out_a_u8;
                    }
                    let step_x = inv_m[0];
                    let step_y = inv_m[1];
                    for y in iy0..iy1 {
                        let py = y as f32 + 0.5;
                        let row = y * w * 4;
                        let mut ux = (ix0 as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4];
                        let mut uy = (ix0 as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5];
                        for x in ix0..ix1 {
                            if let Some(t) = radial_t(*c0, *r0, *c1, *r1, Point { x: ux, y: uy }) {
                                let idx = (t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize;
                                let p = row + x * 4;
                                blend_u8_over(&mut rgba[p..p + 4], lut[idx]);
                            }
                            ux += step_x;
                            uy += step_y;
                        }
                    }
                }
                let mut blend_radial_row = |y: usize, x_start: usize, x_end: usize| {
                    let yf = y as f32;
                    let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                    if cov_y <= 0.0 {
                        return;
                    }
                    let py = yf + 0.5;
                    let row = y * w * 4;
                    let mut ux = (x_start as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4];
                    let mut uy = (x_start as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5];
                    for x in x_start..x_end {
                        let xf = x as f32;
                        let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                        let cov = cov_x * cov_y;
                        if cov > 0.0 {
                            let t_opt = if concentric {
                                let dx = ux - c0.x;
                                let dy = uy - c0.y;
                                let d2 = dx * dx + dy * dy;
                                if outer_transparent && d2 >= r1_sq {
                                    None
                                } else {
                                    Some((d2.sqrt() - *r0) * inv_dr)
                                }
                            } else {
                                radial_t(*c0, *r0, *c1, *r1, pt(ux, uy))
                            };
                            if let Some(t) = t_opt {
                                let color = stop_color(stops, t);
                                let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                                if sa > 0.0 {
                                    let src_u8 = [
                                        (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    ];
                                    let i = row + x * 4;
                                    source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                                }
                            }
                        }
                        ux += inv_m[0];
                        uy += inv_m[1];
                    }
                };
                if iy1 > iy0 && ix1 > ix0 {
                    if fy0 < iy0 {
                        blend_radial_row(fy0, fx0, fx1);
                    }
                    if fy1 > iy1 {
                        blend_radial_row(iy1, fx0, fx1);
                    }
                    if fx0 < ix0 {
                        for y in iy0..iy1 {
                            blend_radial_row(y, fx0, ix0);
                        }
                    }
                    if fx1 > ix1 {
                        for y in iy0..iy1 {
                            blend_radial_row(y, ix1, fx1);
                        }
                    }
                } else {
                    for y in fy0..fy1 {
                        blend_radial_row(y, fx0, fx1);
                    }
                }
                self.mark_dirty();
                return true;
            }
            Paint::Conic { center, angle, stops } if !stops.is_empty() => {
                let Some(inverse) = self.state.transform.invert() else { return false };
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let (w, h) = (self.width(), self.height());
                let cx0 = ax0.max(clip_x0).min(clip_x1);
                let cy0 = ay0.max(clip_y0).min(clip_y1);
                let cx1 = ax1.max(clip_x0).min(clip_x1);
                let cy1 = ay1.max(clip_y0).min(clip_y1);
                if cx1 <= cx0 || cy1 <= cy0 {
                    return true;
                }
                let fx0 = (cx0.floor() as usize).min(w);
                let fy0 = (cy0.floor() as usize).min(h);
                let fx1 = (cx1.ceil() as usize).min(w);
                let fy1 = (cy1.ceil() as usize).min(h);
                if fx1 <= fx0 || fy1 <= fy0 {
                    return true;
                }
                let inv_m = inverse.0;
                let inv_tau = 1.0 / TAU;
                let alpha = brush.alpha;
                let all_opaque = alpha >= 1.0 && stops.iter().all(|s| s.1[3] >= 1.0);
                let rgba = &mut self.image.rgba;
                let ix0 = (cx0.ceil() as usize).clamp(fx0, fx1);
                let ix1 = (cx1.floor() as usize).clamp(ix0, fx1);
                let iy0 = (cy0.ceil() as usize).clamp(fy0, fy1);
                let iy1 = (cy1.floor() as usize).clamp(iy0, fy1);
                #[inline(always)]
                fn fast_atan2(y: f32, x: f32) -> f32 {
                    let ax = x.abs();
                    let ay = y.abs();
                    let mn = ax.min(ay);
                    let mx = ax.max(ay);
                    if mx == 0.0 {
                        return 0.0;
                    }
                    let z = mn / mx;
                    let z2 = z * z;
                    let mut r = z * (0.9998660 + z2 * (-0.3302995 + z2 * (0.1801410 - 0.0851330 * z2)));
                    if ay > ax {
                        r = std::f32::consts::FRAC_PI_2 - r;
                    }
                    if x < 0.0 {
                        r = std::f32::consts::PI - r;
                    }
                    if y < 0.0 {
                        r = -r;
                    }
                    r
                }
                if all_opaque && iy1 > iy0 && ix1 > ix0 {
                    let mut lut = [[0u8; 4]; 256];
                    for (k, entry) in lut.iter_mut().enumerate() {
                        let c = stop_color(stops, k as f32 / 255.0);
                        *entry = [
                            (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            255,
                        ];
                    }
                    let step_x = inv_m[0];
                    let step_y = inv_m[1];
                    for y in iy0..iy1 {
                        let py = y as f32 + 0.5;
                        let row = y * w * 4;
                        let mut dx = (ix0 as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4] - center.x;
                        let mut dy = (ix0 as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5] - center.y;
                        for x in ix0..ix1 {
                            let mut t = (fast_atan2(dy, dx) - *angle) * inv_tau;
                            t -= t.floor();
                            let idx = ((t * 255.0 + 0.5) as usize).min(255);
                            let p = row + x * 4;
                            rgba[p..p + 4].copy_from_slice(&lut[idx]);
                            dx += step_x;
                            dy += step_y;
                        }
                    }
                } else if iy1 > iy0 && ix1 > ix0 {
                    // 256-entry RGBA8 LUT + integer SourceOver fast path for translucent conic gradients.
                    let mut lut = [[0u8; 4]; 256];
                    for (k, entry) in lut.iter_mut().enumerate() {
                        let c = stop_color(stops, k as f32 / 255.0);
                        let sa_u8 = ((c[3] * alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        *entry = [
                            (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            sa_u8,
                        ];
                    }
                    let step_x = inv_m[0];
                    let step_y = inv_m[1];
                    for y in iy0..iy1 {
                        let py = y as f32 + 0.5;
                        let row = y * w * 4;
                        let mut dx = (ix0 as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4] - center.x;
                        let mut dy = (ix0 as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5] - center.y;
                        for x in ix0..ix1 {
                            let mut t = (fast_atan2(dy, dx) - *angle) * inv_tau;
                            t -= t.floor();
                            let idx = ((t * 255.0 + 0.5) as usize).min(255);
                            let s = lut[idx];
                            let sa = s[3] as u32;
                            if sa > 0 {
                                let p = row + x * 4;
                                let dst = &mut rgba[p..p + 4];
                                if sa == 255 {
                                    dst.copy_from_slice(&s);
                                } else {
                                    let da = dst[3] as u32;
                                    if da == 255 {
                                        let inv = 255 - sa;
                                        dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * inv + 127) / 255) as u8;
                                        dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * inv + 127) / 255) as u8;
                                        dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * inv + 127) / 255) as u8;
                                    } else if da == 0 {
                                        dst.copy_from_slice(&s);
                                    } else {
                                        let inv = 255 - sa;
                                        let da_inv = (da * inv + 127) / 255;
                                        let out_a = sa + da_inv;
                                        if out_a > 0 {
                                            dst[0] = ((s[0] as u32 * sa + dst[0] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[1] = ((s[1] as u32 * sa + dst[1] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[2] = ((s[2] as u32 * sa + dst[2] as u32 * da_inv + out_a / 2) / out_a) as u8;
                                            dst[3] = out_a as u8;
                                        }
                                    }
                                }
                            }
                            dx += step_x;
                            dy += step_y;
                        }
                    }
                }
                let mut blend_conic_row = |y: usize, x_start: usize, x_end: usize| {
                    let yf = y as f32;
                    let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                    if cov_y <= 0.0 {
                        return;
                    }
                    let py = yf + 0.5;
                    let row = y * w * 4;
                    let mut ux = (x_start as f32 + 0.5) * inv_m[0] + py * inv_m[2] + inv_m[4];
                    let mut uy = (x_start as f32 + 0.5) * inv_m[1] + py * inv_m[3] + inv_m[5];
                    for x in x_start..x_end {
                        let xf = x as f32;
                        let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                        let cov = cov_x * cov_y;
                        if cov > 0.0 {
                            let mut t = (fast_atan2(uy - center.y, ux - center.x) - *angle) * inv_tau;
                            t -= t.floor();
                            let color = stop_color(stops, t);
                            let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                            if sa > 0.0 {
                                let src_u8 = [
                                    (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                ];
                                let i = row + x * 4;
                                source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                            }
                        }
                        ux += inv_m[0];
                        uy += inv_m[1];
                    }
                };
                if iy1 > iy0 && ix1 > ix0 {
                    if fy0 < iy0 {
                        blend_conic_row(fy0, fx0, fx1);
                    }
                    if fy1 > iy1 {
                        blend_conic_row(iy1, fx0, fx1);
                    }
                    if fx0 < ix0 {
                        for y in iy0..iy1 {
                            blend_conic_row(y, fx0, ix0);
                        }
                    }
                    if fx1 > ix1 {
                        for y in iy0..iy1 {
                            blend_conic_row(y, ix1, fx1);
                        }
                    }
                } else {
                    for y in fy0..fy1 {
                        blend_conic_row(y, fx0, fx1);
                    }
                }
                self.mark_dirty();
                return true;
            }
            Paint::Image { image, to_image, repeat, smooth, clamp } if image.width > 0 && image.height > 0 => {
                let Some(inverse) = self.state.transform.invert() else { return false };
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let (w, h) = (self.width(), self.height());
                let cx0 = ax0.max(clip_x0).min(clip_x1);
                let cy0 = ay0.max(clip_y0).min(clip_y1);
                let cx1 = ax1.max(clip_x0).min(clip_x1);
                let cy1 = ay1.max(clip_y0).min(clip_y1);
                if cx1 <= cx0 || cy1 <= cy0 {
                    return true;
                }
                let fx0 = (cx0.floor() as usize).min(w);
                let fy0 = (cy0.floor() as usize).min(h);
                let fx1 = (cx1.ceil() as usize).min(w);
                let fy1 = (cy1.ceil() as usize).min(h);
                if fx1 <= fx0 || fy1 <= fy0 {
                    return true;
                }
                let combined = to_image.then(inverse);
                let cm = combined.0;
                let iw = image.width as usize;
                let ih = image.height as usize;
                let alpha = brush.alpha;
                let rgba = &mut self.image.rgba;
                let (rep_x, rep_y) = *repeat;
                let int_tile = clamp.is_none()
                    && (rep_x || rep_y)
                    && (cm[0] - 1.0).abs() < 1e-4
                    && cm[1].abs() < 1e-4
                    && cm[2].abs() < 1e-4
                    && (cm[3] - 1.0).abs() < 1e-4
                    && (cm[4] - cm[4].round()).abs() < 1e-4
                    && (cm[5] - cm[5].round()).abs() < 1e-4;
                if int_tile {
                    let dx = cm[4].round() as isize;
                    let dy = cm[5].round() as isize;
                    let y_start = if rep_y { fy0 } else { (0 - dy).max(fy0 as isize).min(fy1 as isize) as usize };
                    let y_end = if rep_y { fy1 } else { (ih as isize - dy).max(y_start as isize).min(fy1 as isize) as usize };
                    let x_start = if rep_x { fx0 } else { (0 - dx).max(fx0 as isize).min(fx1 as isize) as usize };
                    let x_end = if rep_x { fx1 } else { (iw as isize - dx).max(x_start as isize).min(fx1 as isize) as usize };
                    let src_rgba = &image.rgba;
                    let full_alpha = alpha >= 1.0 - 1e-6;
                    for y in y_start..y_end {
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            continue;
                        }
                        let sy = if rep_y {
                            (y as isize + dy).rem_euclid(ih as isize) as usize
                        } else {
                            (y as isize + dy) as usize
                        };
                        let src_row = &src_rgba[sy * iw * 4..(sy + 1) * iw * 4];
                        let dst_row_off = y * w * 4;
                        let mut sx = if rep_x {
                            (x_start as isize + dx).rem_euclid(iw as isize) as usize
                        } else {
                            (x_start as isize + dx) as usize
                        };
                        let full_y = cov_y >= 1.0 - 1e-6;
                        for x in x_start..x_end {
                            let sp = &src_row[sx * 4..sx * 4 + 4];
                            let sa_u8 = sp[3];
                            if sa_u8 > 0 {
                                let cov_x = if full_y && (x as f32) >= cx0 && (x as f32 + 1.0) <= cx1 {
                                    1.0
                                } else {
                                    (cx1.min(x as f32 + 1.0) - cx0.max(x as f32)).clamp(0.0, 1.0)
                                };
                                let cov = cov_x * cov_y;
                                let di = dst_row_off + x * 4;
                                if full_alpha && sa_u8 == 255 && cov >= 1.0 - 1e-6 {
                                    rgba[di..di + 4].copy_from_slice(sp);
                                } else if cov > 0.0 {
                                    let sa = ((sa_u8 as f32 / 255.0) * alpha * cov).clamp(0.0, 1.0);
                                    if sa > 0.0 {
                                        let color = [sp[0] as f32 / 255.0, sp[1] as f32 / 255.0, sp[2] as f32 / 255.0, sa_u8 as f32 / 255.0];
                                        source_over_pixel_fast(&mut rgba[di..di + 4], color, [sp[0], sp[1], sp[2]], sa);
                                    }
                                }
                            }
                            sx += 1;
                            if rep_x && sx == iw {
                                sx = 0;
                            }
                        }
                    }
                } else if *repeat == (false, false)
                    && (cm[0] - 1.0).abs() < 1e-4
                    && cm[1].abs() < 1e-4
                    && cm[2].abs() < 1e-4
                    && (cm[3] - 1.0).abs() < 1e-4
                    && (cm[4] - cm[4].round()).abs() < 1e-4
                    && (cm[5] - cm[5].round()).abs() < 1e-4
                {
                    let dx = cm[4].round() as isize;
                    let dy = cm[5].round() as isize;
                    let (min_sx, max_sx, min_sy, max_sy) = if let Some([clx0, cly0, clx1, cly1]) = *clamp {
                        (
                            (clx0.floor() as isize).max(0),
                            (clx1.ceil() as isize).min(iw as isize),
                            (cly0.floor() as isize).max(0),
                            (cly1.ceil() as isize).min(ih as isize),
                        )
                    } else {
                        (0, iw as isize, 0, ih as isize)
                    };
                    let src_rgba = &image.rgba;
                    let full_alpha = alpha >= 1.0 - 1e-6;
                    let full_x_span = (fx0 as f32) >= cx0 - 1e-5 && (fx1 as f32) <= cx1 + 1e-5;
                    for y in fy0..fy1 {
                        let sy_i = y as isize + dy;
                        if sy_i < min_sy || sy_i >= max_sy {
                            continue;
                        }
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            continue;
                        }
                        let sy = sy_i as usize;
                        let src_row = &src_rgba[sy * iw * 4..(sy + 1) * iw * 4];
                        let dst_row_off = y * w * 4;
                        let full_y = cov_y >= 1.0 - 1e-6;
                        let x_start = fx0.max((min_sx - dx).max(0) as usize);
                        let x_end = fx1.min((max_sx - dx).max(0) as usize);
                        if x_start >= x_end {
                            continue;
                        }
                        let mut sx = (x_start as isize + dx) as usize;
                        for x in x_start..x_end {
                            let sp = &src_row[sx * 4..sx * 4 + 4];
                            let sa_u8 = sp[3];
                            if sa_u8 > 0 {
                                let cov_x = if full_y && (full_x_span || ((x as f32) >= cx0 && (x as f32 + 1.0) <= cx1)) {
                                    1.0
                                } else {
                                    (cx1.min(x as f32 + 1.0) - cx0.max(x as f32)).clamp(0.0, 1.0)
                                };
                                let cov = cov_x * cov_y;
                                let di = dst_row_off + x * 4;
                                if full_alpha && sa_u8 == 255 && cov >= 1.0 - 1e-6 {
                                    rgba[di..di + 4].copy_from_slice(sp);
                                } else if cov > 0.0 {
                                    let sa = ((sa_u8 as f32 / 255.0) * alpha * cov).clamp(0.0, 1.0);
                                    if sa > 0.0 {
                                        let color = [sp[0] as f32 / 255.0, sp[1] as f32 / 255.0, sp[2] as f32 / 255.0, sa_u8 as f32 / 255.0];
                                        source_over_pixel_fast(&mut rgba[di..di + 4], color, [sp[0], sp[1], sp[2]], sa);
                                    }
                                }
                            }
                            sx += 1;
                        }
                    }
                } else if cm[1].abs() < 1e-6 && cm[2].abs() < 1e-6 && *repeat == (false, false) {
                    let alpha_u32 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                    let full_alpha = alpha_u32 >= 255;
                    if alpha_u32 == 0 {
                        return true;
                    }
                    let (iw, ih) = (image.width as usize, image.height as usize);
                    let (x_lo, x_hi, y_lo, y_hi) = match *clamp {
                        Some([lx0, ly0, lx1, ly1]) => (
                            lx0.max(0.0),
                            (lx1 - 1.0).clamp(0.0, (iw - 1) as f32),
                            ly0.max(0.0),
                            (ly1 - 1.0).clamp(0.0, (ih - 1) as f32),
                        ),
                        None => (0.0, (iw - 1) as f32, 0.0, (ih - 1) as f32),
                    };
                    let x_max_idx = (x_hi.ceil() as usize).min(iw - 1);
                    let y_max_idx = (y_hi.ceil() as usize).min(ih - 1);
                    let ix0 = (cx0.ceil() as usize).clamp(fx0, fx1);
                    let ix1 = (cx1.floor() as usize).clamp(ix0, fx1);
                    let iy0 = (cy0.ceil() as usize).clamp(fy0, fy1);
                    let iy1 = (cy1.floor() as usize).clamp(iy0, fy1);
                    let src = &image.rgba;
                    let stride = iw * 4;
                    if iy1 > iy0 && ix1 > ix0 && !*smooth {
                        let (nn_x_lo, nn_x_hi, nn_y_lo, nn_y_hi) = match *clamp {
                            Some([lx0, ly0, lx1, ly1]) => (
                                lx0.floor().max(0.0) as isize,
                                ((lx1 - 1e-4).floor() as isize).clamp(0, iw as isize - 1),
                                ly0.floor().max(0.0) as isize,
                                ((ly1 - 1e-4).floor() as isize).clamp(0, ih as isize - 1),
                            ),
                            None => (0isize, iw as isize - 1, 0isize, ih as isize - 1),
                        };
                        let mut x_lut: Vec<usize> = Vec::with_capacity(ix1 - ix0);
                        let mut px = (ix0 as f32 + 0.5) * cm[0] + cm[4];
                        for _ in ix0..ix1 {
                            let sx_i = px.floor() as isize;
                            let sx_enc = if clamp.is_some() {
                                sx_i.clamp(nn_x_lo, nn_x_hi) as usize
                            } else if sx_i >= 0 && sx_i < iw as isize {
                                sx_i as usize
                            } else {
                                usize::MAX
                            };
                            x_lut.push(sx_enc);
                            px += cm[0];
                        }
                        for y in iy0..iy1 {
                            let py = y as f32 + 0.5;
                            let sy_f = py * cm[3] + cm[5];
                            let sy_i = sy_f.floor() as isize;
                            let sy = if clamp.is_some() {
                                sy_i.clamp(nn_y_lo, nn_y_hi) as usize
                            } else if sy_i < 0 || sy_i >= ih as isize {
                                continue;
                            } else {
                                sy_i as usize
                            };
                            let src_row = &src[sy * stride..(sy + 1) * stride];
                            let dst_row = y * w * 4;
                            for (dx, &sx) in x_lut.iter().enumerate() {
                                if sx != usize::MAX {
                                    let sp = &src_row[sx * 4..sx * 4 + 4];
                                    let sa8 = if full_alpha { sp[3] as u32 } else { (sp[3] as u32 * alpha_u32 + 127) / 255 };
                                    if sa8 >= 255 {
                                        let di = dst_row + (ix0 + dx) * 4;
                                        rgba[di..di + 4].copy_from_slice(sp);
                                    } else if sa8 > 0 {
                                        let di = dst_row + (ix0 + dx) * 4;
                                        let da8 = rgba[di + 3] as u32;
                                        if da8 == 0 {
                                            rgba[di] = sp[0];
                                            rgba[di + 1] = sp[1];
                                            rgba[di + 2] = sp[2];
                                            rgba[di + 3] = sa8 as u8;
                                        } else if da8 == 255 {
                                            let inv = 255 - sa8;
                                            rgba[di] = ((sp[0] as u32 * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 1] = ((sp[1] as u32 * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 2] = ((sp[2] as u32 * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                                        } else {
                                            let inv = 255 - sa8;
                                            let da_inv = (da8 * inv + 127) / 255;
                                            let out_a = sa8 + da_inv;
                                            rgba[di] = ((sp[0] as u32 * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 1] = ((sp[1] as u32 * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 2] = ((sp[2] as u32 * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 3] = out_a.min(255) as u8;
                                        }
                                    }
                                }
                            }
                        }
                    } else if iy1 > iy0 && ix1 > ix0 {
                        let mut x_lut: Vec<(usize, usize, u32)> = Vec::with_capacity(ix1 - ix0);
                        let mut px = (ix0 as f32 + 0.5) * cm[0] + cm[4];
                        for _ in ix0..ix1 {
                            let sx = (px - 0.5).clamp(x_lo, x_hi);
                            let x0 = sx.floor() as usize;
                            let x1 = (x0 + 1).min(x_max_idx);
                            let fx = ((sx - x0 as f32) * 256.0 + 0.5) as u32;
                            x_lut.push((x0 * 4, x1 * 4, fx));
                            px += cm[0];
                        }
                        for y in iy0..iy1 {
                            let py = y as f32 + 0.5;
                            let sy = (py * cm[3] + cm[5] - 0.5).clamp(y_lo, y_hi);
                            let y0 = sy.floor() as usize;
                            let y1 = (y0 + 1).min(y_max_idx);
                            let fy = ((sy - y0 as f32) * 256.0 + 0.5) as u32;
                            let ify = 256 - fy;
                            let r0_off = y0 * stride;
                            let r1_off = y1 * stride;
                            let dst_row = y * w * 4;
                            for (dx, &(x0_off, x1_off, fx)) in x_lut.iter().enumerate() {
                                let ifx = 256 - fx;
                                let p00 = r0_off + x0_off;
                                let p10 = r0_off + x1_off;
                                let p01 = r1_off + x0_off;
                                let p11 = r1_off + x1_off;
                                let w00 = (ifx * ify) >> 8;
                                let w10 = (fx * ify) >> 8;
                                let w01 = (ifx * fy) >> 8;
                                let w11 = (fx * fy) >> 8;
                                let a00 = src[p00 + 3] as u32;
                                let a10 = src[p10 + 3] as u32;
                                let a01 = src[p01 + 3] as u32;
                                let a11 = src[p11 + 3] as u32;
                                let di = dst_row + (ix0 + dx) * 4;
                                if full_alpha && (a00 & a10 & a01 & a11) == 255 {
                                    rgba[di] = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255) as u8;
                                    rgba[di + 1] = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255) as u8;
                                    rgba[di + 2] = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255) as u8;
                                    rgba[di + 3] = 255;
                                } else {
                                    let raw_a = ((a00 * w00 + a10 * w10 + a01 * w01 + a11 * w11 + 128) >> 8).min(255);
                                    let sa8 = if full_alpha { raw_a } else { (raw_a * alpha_u32 + 127) / 255 };
                                    if sa8 > 0 {
                                        let sr = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255);
                                        let sg = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255);
                                        let sb = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255);
                                        let da8 = rgba[di + 3] as u32;
                                        if da8 == 0 {
                                            rgba[di] = sr as u8;
                                            rgba[di + 1] = sg as u8;
                                            rgba[di + 2] = sb as u8;
                                            rgba[di + 3] = sa8 as u8;
                                        } else if da8 == 255 {
                                            let inv = 255 - sa8;
                                            rgba[di] = ((sr * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                                        } else {
                                            let inv = 255 - sa8;
                                            let da_inv = (da8 * inv + 127) / 255;
                                            let out_a = sa8 + da_inv;
                                            rgba[di] = ((sr * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 3] = out_a.min(255) as u8;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let mut blend_img_row = |y: usize, x_start: usize, x_end: usize| {
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            return;
                        }
                        let py = yf + 0.5;
                        let row = y * w * 4;
                        let mut px = (x_start as f32 + 0.5) * cm[0] + py * cm[2] + cm[4];
                        let mut ppy = (x_start as f32 + 0.5) * cm[1] + py * cm[3] + cm[5];
                        for x in x_start..x_end {
                            let xf = x as f32;
                            let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                            let cov = cov_x * cov_y;
                            if cov > 0.0 {
                                let color = sample_image(image, pt(px, ppy), *repeat, *smooth, *clamp);
                                let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                                if sa > 0.0 {
                                    let src_u8 = [
                                        (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    ];
                                    let i = row + x * 4;
                                    source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                                }
                            }
                            px += cm[0];
                            ppy += cm[1];
                        }
                    };
                    if iy1 > iy0 && ix1 > ix0 {
                        if fy0 < iy0 {
                            blend_img_row(fy0, fx0, fx1);
                        }
                        if fy1 > iy1 {
                            blend_img_row(iy1, fx0, fx1);
                        }
                        if fx0 < ix0 {
                            for y in iy0..iy1 {
                                blend_img_row(y, fx0, ix0);
                            }
                        }
                        if fx1 > ix1 {
                            for y in iy0..iy1 {
                                blend_img_row(y, ix1, fx1);
                            }
                        }
                    } else {
                        for y in fy0..fy1 {
                            blend_img_row(y, fx0, fx1);
                        }
                    }
                } else if *repeat == (true, true) && clamp.is_none() {
                    // Affine repeating pattern fast path (e.g. CanvasPattern.setTransform with
                    // rotation/scale): 8-bit fixed-point bilinear/nearest sampling over the
                    // integer interior with power-of-two bitmask wrapping and 8-bit SourceOver.
                    let ix0 = (cx0.ceil() as usize).clamp(fx0, fx1);
                    let iy0 = (cy0.ceil() as usize).clamp(fy0, fy1);
                    let ix1 = (cx1.floor() as usize).clamp(ix0, fx1);
                    let iy1 = (cy1.floor() as usize).clamp(iy0, fy1);
                    let src = &image.rgba;
                    let stride = iw * 4;
                    let pow2_x = iw.is_power_of_two();
                    let pow2_y = ih.is_power_of_two();
                    let mask_x = iw.wrapping_sub(1);
                    let mask_y = ih.wrapping_sub(1);
                    let iw_i = iw as isize;
                    let ih_i = ih as isize;
                    let alpha_u32 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                    let full_alpha = alpha_u32 >= 255;
                    if iy1 > iy0 && ix1 > ix0 && alpha_u32 > 0 {
                        if !*smooth {
                            for y in iy0..iy1 {
                                let py = y as f32 + 0.5;
                                let dst_row = y * w * 4;
                                let mut px = (ix0 as f32 + 0.5) * cm[0] + py * cm[2] + cm[4];
                                let mut ppy = (ix0 as f32 + 0.5) * cm[1] + py * cm[3] + cm[5];
                                for x in ix0..ix1 {
                                    let sx_i = px.floor() as isize;
                                    let sy_i = ppy.floor() as isize;
                                    let sx = if pow2_x { (sx_i as usize) & mask_x } else { sx_i.rem_euclid(iw_i) as usize };
                                    let sy = if pow2_y { (sy_i as usize) & mask_y } else { sy_i.rem_euclid(ih_i) as usize };
                                    let sp = &src[sy * stride + sx * 4..sy * stride + sx * 4 + 4];
                                    let sa8 = if full_alpha { sp[3] as u32 } else { (sp[3] as u32 * alpha_u32 + 127) / 255 };
                                    let di = dst_row + x * 4;
                                    if sa8 >= 255 {
                                        rgba[di..di + 4].copy_from_slice(sp);
                                    } else if sa8 > 0 {
                                        let da8 = rgba[di + 3] as u32;
                                        if da8 == 0 {
                                            rgba[di] = sp[0];
                                            rgba[di + 1] = sp[1];
                                            rgba[di + 2] = sp[2];
                                            rgba[di + 3] = sa8 as u8;
                                        } else if da8 == 255 {
                                            let inv = 255 - sa8;
                                            rgba[di] = ((sp[0] as u32 * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 1] = ((sp[1] as u32 * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                            rgba[di + 2] = ((sp[2] as u32 * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                                        } else {
                                            let inv = 255 - sa8;
                                            let da_inv = (da8 * inv + 127) / 255;
                                            let out_a = sa8 + da_inv;
                                            rgba[di] = ((sp[0] as u32 * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 1] = ((sp[1] as u32 * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 2] = ((sp[2] as u32 * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                            rgba[di + 3] = out_a.min(255) as u8;
                                        }
                                    }
                                    px += cm[0];
                                    ppy += cm[1];
                                }
                            }
                        } else {
                            for y in iy0..iy1 {
                                let py = y as f32 + 0.5;
                                let dst_row = y * w * 4;
                                let mut px = (ix0 as f32 + 0.5) * cm[0] + py * cm[2] + cm[4];
                                let mut ppy = (ix0 as f32 + 0.5) * cm[1] + py * cm[3] + cm[5];
                                for x in ix0..ix1 {
                                    let ux = px - 0.5;
                                    let uy = ppy - 0.5;
                                    let fx_fl = ux.floor();
                                    let fy_fl = uy.floor();
                                    let fx = ((ux - fx_fl) * 256.0 + 0.5) as u32;
                                    let fy = ((uy - fy_fl) * 256.0 + 0.5) as u32;
                                    let ifx = 256 - fx;
                                    let ify = 256 - fy;
                                    let x0_i = fx_fl as isize;
                                    let y0_i = fy_fl as isize;
                                    let (x0, x1) = if pow2_x {
                                        ((x0_i as usize) & mask_x, ((x0_i + 1) as usize) & mask_x)
                                    } else {
                                        let a = x0_i.rem_euclid(iw_i) as usize;
                                        (a, if a + 1 == iw { 0 } else { a + 1 })
                                    };
                                    let (y0, y1) = if pow2_y {
                                        ((y0_i as usize) & mask_y, ((y0_i + 1) as usize) & mask_y)
                                    } else {
                                        let a = y0_i.rem_euclid(ih_i) as usize;
                                        (a, if a + 1 == ih { 0 } else { a + 1 })
                                    };
                                    let r0 = y0 * stride;
                                    let r1 = y1 * stride;
                                    let p00 = r0 + x0 * 4;
                                    let p10 = r0 + x1 * 4;
                                    let p01 = r1 + x0 * 4;
                                    let p11 = r1 + x1 * 4;
                                    let w00 = (ifx * ify) >> 8;
                                    let w10 = (fx * ify) >> 8;
                                    let w01 = (ifx * fy) >> 8;
                                    let w11 = (fx * fy) >> 8;
                                    let a00 = src[p00 + 3] as u32;
                                    let a10 = src[p10 + 3] as u32;
                                    let a01 = src[p01 + 3] as u32;
                                    let a11 = src[p11 + 3] as u32;
                                    let di = dst_row + x * 4;
                                    if full_alpha && (a00 & a10 & a01 & a11) == 255 {
                                        rgba[di] = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255) as u8;
                                        rgba[di + 1] = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255) as u8;
                                        rgba[di + 2] = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255) as u8;
                                        rgba[di + 3] = 255;
                                    } else {
                                        let raw_a = ((a00 * w00 + a10 * w10 + a01 * w01 + a11 * w11 + 128) >> 8).min(255);
                                        let sa8 = if full_alpha { raw_a } else { (raw_a * alpha_u32 + 127) / 255 };
                                        if sa8 > 0 {
                                            let sr = ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255);
                                            let sg = ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255);
                                            let sb = ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255);
                                            let da8 = rgba[di + 3] as u32;
                                            if da8 == 0 {
                                                rgba[di] = sr as u8;
                                                rgba[di + 1] = sg as u8;
                                                rgba[di + 2] = sb as u8;
                                                rgba[di + 3] = sa8 as u8;
                                            } else if da8 == 255 {
                                                let inv = 255 - sa8;
                                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * inv + 127) / 255) as u8;
                                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * inv + 127) / 255) as u8;
                                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * inv + 127) / 255) as u8;
                                            } else {
                                                let inv = 255 - sa8;
                                                let da_inv = (da8 * inv + 127) / 255;
                                                let out_a = sa8 + da_inv;
                                                rgba[di] = ((sr * sa8 + rgba[di] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                                rgba[di + 1] = ((sg * sa8 + rgba[di + 1] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                                rgba[di + 2] = ((sb * sa8 + rgba[di + 2] as u32 * da_inv + (out_a >> 1)) / out_a) as u8;
                                                rgba[di + 3] = out_a.min(255) as u8;
                                            }
                                        }
                                    }
                                    px += cm[0];
                                    ppy += cm[1];
                                }
                            }
                        }
                    }
                    // Handle fractional edge rows/columns via generic sampler.
                    let mut blend_pat_edge = |y: usize, x_start: usize, x_end: usize| {
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            return;
                        }
                        let py = yf + 0.5;
                        let row = y * w * 4;
                        let mut px = (x_start as f32 + 0.5) * cm[0] + py * cm[2] + cm[4];
                        let mut ppy = (x_start as f32 + 0.5) * cm[1] + py * cm[3] + cm[5];
                        for x in x_start..x_end {
                            let xf = x as f32;
                            let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                            let cov = cov_x * cov_y;
                            if cov > 0.0 {
                                let color = sample_image(image, pt(px, ppy), *repeat, *smooth, *clamp);
                                let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                                if sa > 0.0 {
                                    let src_u8 = [
                                        (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    ];
                                    let i = row + x * 4;
                                    source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                                }
                            }
                            px += cm[0];
                            ppy += cm[1];
                        }
                    };
                    if iy1 > iy0 && ix1 > ix0 {
                        if fy0 < iy0 { blend_pat_edge(fy0, fx0, fx1); }
                        if fy1 > iy1 { blend_pat_edge(iy1, fx0, fx1); }
                        if fx0 < ix0 { for y in iy0..iy1 { blend_pat_edge(y, fx0, ix0); } }
                        if fx1 > ix1 { for y in iy0..iy1 { blend_pat_edge(y, ix1, fx1); } }
                    } else {
                        for y in fy0..fy1 { blend_pat_edge(y, fx0, fx1); }
                    }
                } else {
                    for y in fy0..fy1 {
                        let yf = y as f32;
                        let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                        if cov_y <= 0.0 {
                            continue;
                        }
                        let py = yf + 0.5;
                        let row = y * w * 4;
                        let mut px = (fx0 as f32 + 0.5) * cm[0] + py * cm[2] + cm[4];
                        let mut ppy = (fx0 as f32 + 0.5) * cm[1] + py * cm[3] + cm[5];
                        for x in fx0..fx1 {
                            let xf = x as f32;
                            let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                            let cov = cov_x * cov_y;
                            if cov > 0.0 {
                                let color = sample_image(image, pt(px, ppy), *repeat, *smooth, *clamp);
                                let sa = (color[3] * alpha * cov).clamp(0.0, 1.0);
                                if sa > 0.0 {
                                    let src_u8 = [
                                        (color[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                        (color[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                    ];
                                    let i = row + x * 4;
                                    source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, sa);
                                }
                            }
                            px += cm[0];
                            ppy += cm[1];
                        }
                    }
                }
                self.mark_dirty();
                return true;
            }
            _ => return false,
        }
        let Paint::Color(color) = brush.paint else { unreachable!() };
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width(), self.height());
        let cx0 = ax0.max(clip_x0).min(clip_x1);
        let cy0 = ay0.max(clip_y0).min(clip_y1);
        let cx1 = ax1.max(clip_x0).min(clip_x1);
        let cy1 = ay1.max(clip_y0).min(clip_y1);
        if cx1 <= cx0 || cy1 <= cy0 {
            return true;
        }
        let sa = (color[3] * brush.alpha).clamp(0.0, 1.0);
        let src_u8 = [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        ];
        let rgba = &mut self.image.rgba;
        let px = [src_u8[0], src_u8[1], src_u8[2], 255];
        let px32 = u32::from_ne_bytes(px);
        let ix0 = (cx0.ceil() as usize).min(w);
        let iy0 = (cy0.ceil() as usize).min(h);
        let ix1 = (cx1.floor() as usize).min(w);
        let iy1 = (cy1.floor() as usize).min(h);
        let fx0 = (cx0.floor() as usize).min(w);
        let fy0 = (cy0.floor() as usize).min(h);
        let fx1 = (cx1.ceil() as usize).min(w);
        let fy1 = (cy1.ceil() as usize).min(h);
        // Fast solid interior (`ix0..ix1`, `iy0..iy1`)
        if ix1 > ix0 && iy1 > iy0 {
            if sa >= 1.0 {
                for y in iy0..iy1 {
                    let start = (y * w + ix0) * 4;
                    let end = (y * w + ix1) * 4;
                    let (pre, mid, suf) = unsafe { rgba[start..end].align_to_mut::<u32>() };
                    if pre.is_empty() && suf.is_empty() {
                        mid.fill(px32);
                    } else {
                        for dst in rgba[start..end].chunks_exact_mut(4) {
                            dst.copy_from_slice(&px);
                        }
                    }
                }
            } else {
                for y in iy0..iy1 {
                    let start = (y * w + ix0) * 4;
                    let end = (y * w + ix1) * 4;
                    blend_solid_span_fast(&mut rgba[start..end], color, src_u8, sa);
                }
            }
        }
        // Fractional border strips (zero work for integer-aligned rects!)
        let is_int = fx0 == ix0 && fy0 == iy0 && fx1 == ix1 && fy1 == iy1;
        if !is_int {
            let blend_const_span = |rgba: &mut [u8], y: usize, xs: usize, xe: usize, eff_a: f32| {
                if !(eff_a > 0.0) || xe <= xs {
                    return;
                }
                let start = (y * w + xs) * 4;
                let end = (y * w + xe) * 4;
                if eff_a >= 1.0 {
                    for dst in rgba[start..end].chunks_exact_mut(4) {
                        dst.copy_from_slice(&px);
                    }
                } else {
                    blend_solid_span_fast(&mut rgba[start..end], color, src_u8, eff_a);
                }
            };
            let blend_row = |rgba: &mut [u8], y: usize, xs: usize, xe: usize| {
                let yf = y as f32;
                let cov_y = (cy1.min(yf + 1.0) - cy0.max(yf)).clamp(0.0, 1.0);
                if cov_y <= 0.0 {
                    return;
                }
                let sa_y = sa * cov_y;
                let row = y * w * 4;
                for x in xs..xe {
                    let xf = x as f32;
                    let cov_x = (cx1.min(xf + 1.0) - cx0.max(xf)).clamp(0.0, 1.0);
                    let a = sa_y * cov_x;
                    if a > 0.0 {
                        let i = row + x * 4;
                        source_over_pixel_fast(&mut rgba[i..i + 4], color, src_u8, a);
                    }
                }
            };
            if iy1 > iy0 && ix1 > ix0 {
                // Top partial row: corners + constant-cov interior span
                if fy0 < iy0 {
                    let cov_y = (cy1.min(fy0 as f32 + 1.0) - cy0.max(fy0 as f32)).clamp(0.0, 1.0);
                    if fx0 < ix0 {
                        blend_row(rgba, fy0, fx0, ix0);
                    }
                    blend_const_span(rgba, fy0, ix0, ix1, sa * cov_y);
                    if fx1 > ix1 {
                        blend_row(rgba, fy0, ix1, fx1);
                    }
                }
                // Bottom partial row: corners + constant-cov interior span
                if fy1 > iy1 {
                    let cov_y = (cy1.min(iy1 as f32 + 1.0) - cy0.max(iy1 as f32)).clamp(0.0, 1.0);
                    if fx0 < ix0 {
                        blend_row(rgba, iy1, fx0, ix0);
                    }
                    blend_const_span(rgba, iy1, ix0, ix1, sa * cov_y);
                    if fx1 > ix1 {
                        blend_row(rgba, iy1, ix1, fx1);
                    }
                }
                // Left & right partial columns on interior rows (constant cov_x, cov_y == 1)
                if fx0 < ix0 {
                    let cov_x = (cx1.min(fx0 as f32 + 1.0) - cx0.max(fx0 as f32)).clamp(0.0, 1.0);
                    let eff_a = sa * cov_x;
                    if eff_a > 0.0 {
                        let a = (eff_a * 65536.0 + 0.5) as u32;
                        let inv = 65536 - a;
                        let sr = src_u8[0] as u32 * a + 32768;
                        let sg = src_u8[1] as u32 * a + 32768;
                        let sb = src_u8[2] as u32 * a + 32768;
                        for y in iy0..iy1 {
                            let i = (y * w + fx0) * 4;
                            let dst = &mut rgba[i..i + 4];
                            if dst[3] == 255 {
                                dst[0] = ((sr + dst[0] as u32 * inv) >> 16) as u8;
                                dst[1] = ((sg + dst[1] as u32 * inv) >> 16) as u8;
                                dst[2] = ((sb + dst[2] as u32 * inv) >> 16) as u8;
                            } else {
                                source_over_pixel_fast(dst, color, src_u8, eff_a);
                            }
                        }
                    }
                }
                if fx1 > ix1 {
                    let cov_x = (cx1.min(ix1 as f32 + 1.0) - cx0.max(ix1 as f32)).clamp(0.0, 1.0);
                    let eff_a = sa * cov_x;
                    if eff_a > 0.0 {
                        let a = (eff_a * 65536.0 + 0.5) as u32;
                        let inv = 65536 - a;
                        let sr = src_u8[0] as u32 * a + 32768;
                        let sg = src_u8[1] as u32 * a + 32768;
                        let sb = src_u8[2] as u32 * a + 32768;
                        for y in iy0..iy1 {
                            let i = (y * w + ix1) * 4;
                            let dst = &mut rgba[i..i + 4];
                            if dst[3] == 255 {
                                dst[0] = ((sr + dst[0] as u32 * inv) >> 16) as u8;
                                dst[1] = ((sg + dst[1] as u32 * inv) >> 16) as u8;
                                dst[2] = ((sb + dst[2] as u32 * inv) >> 16) as u8;
                            } else {
                                source_over_pixel_fast(dst, color, src_u8, eff_a);
                            }
                        }
                    }
                }
            } else {
                // Sub-pixel / thin rect: blend whole bounding box directly.
                for y in fy0..fy1 {
                    blend_row(rgba, y, fx0, fx1);
                }
            }
        }
        self.mark_dirty();
        true
    }

    pub fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, brush: &Brush, line: &LineStyle) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w == 0.0 && h == 0.0 {
            return;
        }
        if self.try_gpu_stroke_rect(x, y, w, h, brush, line) {
            return;
        }
        let segs = self.rect_path(x, y, w, h);
        self.stroke_segments(&segs, brush, line);
    }

    /// `clearRect`: transparent black, where the clip allows.
    pub fn clear_rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        if [x, y, w, h].iter().all(|v| v.is_finite()) && self.state.clip.is_none() && self.state.gpu_clip.is_none() {
            let t = self.state.transform.0;
            if t[1] == 0.0 && t[2] == 0.0 && t[0] > 0.0 && t[3] > 0.0 {
                let (ax0, ax1) = if w >= 0.0 { (x * t[0] + t[4], (x + w) * t[0] + t[4]) } else { ((x + w) * t[0] + t[4], x * t[0] + t[4]) };
                let (ay0, ay1) = if h >= 0.0 { (y * t[3] + t[5], (y + h) * t[3] + t[5]) } else { ((y + h) * t[3] + t[5], y * t[3] + t[5]) };
                let (cw, ch) = (self.width(), self.height());
                if self.gpu_enabled
                    && ax0 <= 0.0
                    && ay0 <= 0.0
                    && ax1 >= cw as f32
                    && ay1 >= ch as f32
                    && crate::canvas_gpu::gpu_available()
                {
                    self.gpu_ops.clear();
                    self.gpu_clear_first = true;
                    self.cpu_dirty_for_gpu = false;
                    self.gpu_ahead = true;
                    self.mark_dirty();
                    return;
                }
                if !self.gpu_enabled && ax0.fract() == 0.0 && ay0.fract() == 0.0 && ax1.fract() == 0.0 && ay1.fract() == 0.0 {
                    let x0 = (ax0.max(0.0) as usize).min(cw);
                    let y0 = (ay0.max(0.0) as usize).min(ch);
                    let x1 = (ax1.max(0.0) as usize).min(cw);
                    let y1 = (ay1.max(0.0) as usize).min(ch);
                    if x1 > x0 && y1 > y0 {
                        self.ensure_cpu();
                        self.cpu_dirty_for_gpu = true;
                        self.gpu_clear_first = false;
                        if x0 == 0 && y0 == 0 && x1 == cw && y1 == ch {
                            self.image.rgba.fill(0);
                        } else {
                            let rgba = &mut self.image.rgba;
                            for row in y0..y1 {
                                let start = (row * cw + x0) * 4;
                                let end = (row * cw + x1) * 4;
                                rgba[start..end].fill(0);
                            }
                        }
                        self.mark_dirty();
                    }
                    return;
                }
            }
        }
        // Analytical rect / rounded-rect `gpu_clip` fast path for `clearRect`
        // (avoids full path rasterization + clip-mask allocation).
        if [x, y, w, h].iter().all(|v| v.is_finite())
            && self.state.clip.is_none()
            && let Some(([rx, ry, rw, rh], radii)) = self.state.gpu_clip
        {
            let t = self.state.transform.0;
            if t[1] == 0.0 && t[2] == 0.0 && t[0] > 0.0 && t[3] > 0.0 {
                let (ax0, ax1) = if w >= 0.0 { (x * t[0] + t[4], (x + w) * t[0] + t[4]) } else { ((x + w) * t[0] + t[4], x * t[0] + t[4]) };
                let (ay0, ay1) = if h >= 0.0 { (y * t[3] + t[5], (y + h) * t[3] + t[5]) } else { ((y + h) * t[3] + t[5], y * t[3] + t[5]) };
                if !(rw > 0.0 && rh > 0.0) || ax1 <= ax0 || ay1 <= ay0 {
                    return;
                }
                self.ensure_cpu();
                self.cpu_dirty_for_gpu = true;
                self.gpu_clear_first = false;
                let (cw, ch) = (self.width(), self.height());
                let x0 = ((ax0.max(rx - 1.0)).floor().max(0.0) as usize).min(cw);
                let y0 = ((ay0.max(ry - 1.0)).floor().max(0.0) as usize).min(ch);
                let x1 = ((ax1.min(rx + rw + 1.0)).ceil().max(0.0) as usize).min(cw);
                let y1 = ((ay1.min(ry + rh + 1.0)).ceil().max(0.0) as usize).min(ch);
                if x1 <= x0 || y1 <= y0 {
                    return;
                }
                let rr = slop_svg::fit_radii(rw, rh, radii);
                let (hx, hy) = (rw * 0.5, rh * 0.5);
                let (cx, cy) = (rx + hx, ry + hy);
                let rgba = &mut self.image.rgba;
                let full_x0 = (ax0.max(rx + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                let full_x1 = (ax1.min(rx + rw - 1.0).floor().max(0.0) as usize).clamp(full_x0, x1);
                let corner_x0 = (ax0.max(rx + rr[0].max(rr[3]) + 1.0).ceil().max(0.0) as usize).clamp(x0, x1);
                let corner_x1 = (ax1.min(rx + rw - rr[1].max(rr[2]) - 1.0).floor().max(0.0) as usize).clamp(corner_x0, x1);
                let mid_y_top = ry + rr[0].max(rr[1]) + 1.0;
                let mid_y_bot = ry + rh - rr[2].max(rr[3]) - 1.0;
                let inner_y_top = ry + 1.0;
                let inner_y_bot = ry + rh - 1.0;
                let clear_sdf_range = |rgba: &mut [u8], row: usize, rx0: usize, rx1: usize, y_rel: f32, cy_cov: f32| {
                    for px in rx0..rx1 {
                        let pf_x = px as f32;
                        let cx_cov = (ax1.min(pf_x + 1.0) - ax0.max(pf_x)).clamp(0.0, 1.0);
                        if !(cx_cov > 0.0) {
                            continue;
                        }
                        let x_rel = pf_x + 0.5 - cx;
                        let rad = if x_rel > 0.0 {
                            if y_rel < 0.0 { rr[1] } else { rr[2] }
                        } else if y_rel < 0.0 {
                            rr[0]
                        } else {
                            rr[3]
                        };
                        let qx = x_rel.abs() - hx + rad;
                        let qy = y_rel.abs() - hy + rad;
                        let out_d = if qx > 0.0 && qy > 0.0 {
                            (qx * qx + qy * qy).sqrt()
                        } else {
                            qx.max(0.0).max(qy.max(0.0))
                        };
                        let d = qx.max(qy).min(0.0) + out_d - rad;
                        let clip_cov = (0.5 - d).clamp(0.0, 1.0);
                        let a8 = (cx_cov * cy_cov * clip_cov * 255.0 + 0.5) as u32;
                        if a8 == 0 {
                            continue;
                        }
                        let idx = row + px * 4;
                        if a8 >= 255 {
                            rgba[idx..idx + 4].fill(0);
                        } else {
                            let inv = 255 - a8;
                            let na = ((rgba[idx + 3] as u32 * inv + 127) / 255) as u8;
                            rgba[idx + 3] = na;
                            if na == 0 {
                                rgba[idx..idx + 3].fill(0);
                            }
                        }
                    }
                };
                for py in y0..y1 {
                    let pf_y = py as f32;
                    let cy_cov = (ay1.min(pf_y + 1.0) - ay0.max(pf_y)).clamp(0.0, 1.0);
                    if !(cy_cov > 0.0) {
                        continue;
                    }
                    let y_rel = pf_y + 0.5 - cy;
                    let row = py * cw * 4;
                    let full_y = cy_cov >= 1.0 - 1e-6;
                    if full_y && pf_y >= mid_y_top && pf_y + 1.0 <= mid_y_bot && full_x1 > full_x0 {
                        if full_x0 > x0 {
                            clear_sdf_range(rgba, row, x0, full_x0, y_rel, cy_cov);
                        }
                        rgba[row + full_x0 * 4..row + full_x1 * 4].fill(0);
                        if x1 > full_x1 {
                            clear_sdf_range(rgba, row, full_x1, x1, y_rel, cy_cov);
                        }
                    } else if full_y && pf_y >= inner_y_top && pf_y + 1.0 <= inner_y_bot && corner_x1 > corner_x0 {
                        if corner_x0 > x0 {
                            clear_sdf_range(rgba, row, x0, corner_x0, y_rel, cy_cov);
                        }
                        rgba[row + corner_x0 * 4..row + corner_x1 * 4].fill(0);
                        if x1 > corner_x1 {
                            clear_sdf_range(rgba, row, corner_x1, x1, y_rel, cy_cov);
                        }
                    } else {
                        clear_sdf_range(rgba, row, x0, x1, y_rel, cy_cov);
                    }
                }
                self.mark_dirty();
                return;
            }
        }
        let eraser = Brush { paint: Paint::Color([0.0, 0.0, 0.0, 1.0]), alpha: 1.0, op: Composite::DestinationOut };
        // Clearing casts no shadow.
        let shadow = self.shadow.take();
        self.fill_rect(x, y, w, h, &eraser);
        self.shadow = shadow;
    }

    /// `clip()`: intersect the clip with the current path.
    pub fn clip(&mut self, rule: FillRule) {
        if self.state.clip.is_none()
            && let Some(SimpleShape::RoundRect { rect: [rx, ry, rw, rh], radii, transform: [a, b, c, d, e, f] }) = self.simple_shape
            && b.abs() < 1e-5
            && c.abs() < 1e-5
            && a > 0.0
            && d > 0.0
            && ((a - d).abs() < 1e-4 || radii == [0.0; 4])
        {
            let dev_rect = [rx * a + e, ry * d + f, rw * a, rh * d];
            let dev_radii = radii.map(|r| r * a);
            match self.state.gpu_clip {
                None => {
                    self.state.gpu_clip = Some((dev_rect, dev_radii));
                    return;
                }
                Some((prev_rect, prev_radii)) if prev_radii == [0.0; 4] && dev_radii == [0.0; 4] => {
                    let x0 = prev_rect[0].max(dev_rect[0]);
                    let y0 = prev_rect[1].max(dev_rect[1]);
                    let x1 = (prev_rect[0] + prev_rect[2]).min(dev_rect[0] + dev_rect[2]);
                    let y1 = (prev_rect[1] + prev_rect[3]).min(dev_rect[1] + dev_rect[3]);
                    self.state.gpu_clip = Some(([x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)], [0.0; 4]));
                    return;
                }
                Some((prev_rect, prev_radii)) => {
                    // Exact analytical containment: if one clip is an axis-aligned rect that
                    // completely encloses the other rounded rect/circle, the intersection IS
                    // the inner shape with zero CPU mask allocation.
                    let dev_in_prev = prev_radii == [0.0; 4]
                        && dev_rect[0] >= prev_rect[0]
                        && dev_rect[1] >= prev_rect[1]
                        && dev_rect[0] + dev_rect[2] <= prev_rect[0] + prev_rect[2]
                        && dev_rect[1] + dev_rect[3] <= prev_rect[1] + prev_rect[3];
                    if dev_in_prev {
                        self.state.gpu_clip = Some((dev_rect, dev_radii));
                        return;
                    }
                    let prev_in_dev = dev_radii == [0.0; 4]
                        && prev_rect[0] >= dev_rect[0]
                        && prev_rect[1] >= dev_rect[1]
                        && prev_rect[0] + prev_rect[2] <= dev_rect[0] + dev_rect[2]
                        && prev_rect[1] + prev_rect[3] <= dev_rect[1] + dev_rect[3];
                    if prev_in_dev {
                        return;
                    }
                    // Disjoint bounding boxes -> empty clip with zero allocation.
                    let ox0 = prev_rect[0].max(dev_rect[0]);
                    let oy0 = prev_rect[1].max(dev_rect[1]);
                    let ox1 = (prev_rect[0] + prev_rect[2]).min(dev_rect[0] + dev_rect[2]);
                    let oy1 = (prev_rect[1] + prev_rect[3]).min(dev_rect[1] + dev_rect[3]);
                    if ox1 <= ox0 || oy1 <= oy0 {
                        self.state.gpu_clip = Some(([0.0, 0.0, 0.0, 0.0], [0.0; 4]));
                        return;
                    }
                    // Partial overlap of two analytical rounded rects/circles: hoist `fit_radii`
                    // and evaluate the intersection directly over the overlapping bbox using
                    // branch-fast SDF (no `effective_cpu_clip()` allocation, no `geo::flatten` / `Mask`).
                    let (w, h) = (self.width(), self.height());
                    let mut coverage = vec![0.0f32; w * h];
                    let ix0 = (ox0.floor() as isize).clamp(0, w as isize) as usize;
                    let iy0 = (oy0.floor() as isize).clamp(0, h as isize) as usize;
                    let ix1 = (ox1.ceil() as isize).clamp(0, w as isize) as usize;
                    let iy1 = (oy1.ceil() as isize).clamp(0, h as isize) as usize;
                    let p_rect_only = prev_radii == [0.0; 4];
                    let d_rect_only = dev_radii == [0.0; 4];
                    let prr = if p_rect_only { [0.0; 4] } else { slop_svg::fit_radii(prev_rect[2], prev_rect[3], prev_radii) };
                    let drr = if d_rect_only { [0.0; 4] } else { slop_svg::fit_radii(dev_rect[2], dev_rect[3], dev_radii) };
                    let (phx, phy) = (prev_rect[2] * 0.5, prev_rect[3] * 0.5);
                    let (pcx, pcy) = (prev_rect[0] + phx, prev_rect[1] + phy);
                    let (dhx, dhy) = (dev_rect[2] * 0.5, dev_rect[3] * 0.5);
                    let (dcx, dcy) = (dev_rect[0] + dhx, dev_rect[1] + dhy);
                    let (px0, py0, px1, py1) = (prev_rect[0], prev_rect[1], prev_rect[0] + prev_rect[2], prev_rect[1] + prev_rect[3]);
                    let (dx0, dy0, dx1, dy1) = (dev_rect[0], dev_rect[1], dev_rect[0] + dev_rect[2], dev_rect[1] + dev_rect[3]);
                    for py in iy0..iy1 {
                        let pf_y = py as f32;
                        let py_cov = if p_rect_only {
                            (py1.min(pf_y + 1.0) - py0.max(pf_y)).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        let dy_cov = if d_rect_only {
                            (dy1.min(pf_y + 1.0) - dy0.max(pf_y)).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        if !(py_cov > 0.0 && dy_cov > 0.0) {
                            continue;
                        }
                        let y_p = pf_y + 0.5 - pcy;
                        let y_d = pf_y + 0.5 - dcy;
                        let row = py * w;
                        for px in ix0..ix1 {
                            let pf_x = px as f32;
                            let c1 = if p_rect_only {
                                py_cov * (px1.min(pf_x + 1.0) - px0.max(pf_x)).clamp(0.0, 1.0)
                            } else {
                                let x = pf_x + 0.5 - pcx;
                                let rad = if x > 0.0 {
                                    if y_p < 0.0 { prr[1] } else { prr[2] }
                                } else if y_p < 0.0 {
                                    prr[0]
                                } else {
                                    prr[3]
                                };
                                let qx = x.abs() - phx + rad;
                                let qy = y_p.abs() - phy + rad;
                                let out_d = if qx > 0.0 && qy > 0.0 {
                                    (qx * qx + qy * qy).sqrt()
                                } else {
                                    qx.max(0.0).max(qy.max(0.0))
                                };
                                (0.5 - (qx.max(qy).min(0.0) + out_d - rad)).clamp(0.0, 1.0)
                            };
                            if !(c1 > 0.0) {
                                continue;
                            }
                            let c2 = if d_rect_only {
                                dy_cov * (dx1.min(pf_x + 1.0) - dx0.max(pf_x)).clamp(0.0, 1.0)
                            } else {
                                let x = pf_x + 0.5 - dcx;
                                let rad = if x > 0.0 {
                                    if y_d < 0.0 { drr[1] } else { drr[2] }
                                } else if y_d < 0.0 {
                                    drr[0]
                                } else {
                                    drr[3]
                                };
                                let qx = x.abs() - dhx + rad;
                                let qy = y_d.abs() - dhy + rad;
                                let out_d = if qx > 0.0 && qy > 0.0 {
                                    (qx * qx + qy * qy).sqrt()
                                } else {
                                    qx.max(0.0).max(qy.max(0.0))
                                };
                                (0.5 - (qx.max(qy).min(0.0) + out_d - rad)).clamp(0.0, 1.0)
                            };
                            coverage[row + px] = c1 * c2;
                        }
                    }
                    self.state.gpu_clip = None;
                    self.state.clip = Some(Rc::new(coverage));
                    return;
                }
            }
        }
        let (w, h) = (self.width(), self.height());
        let mut mask = Mask::new(w, h);
        for line in geo::flatten(&self.path, TOLERANCE) {
            mask.polygon(&line.points);
        }
        let mut coverage = mask.finish(rule).data;
        if let Some(old) = self.effective_cpu_clip() {
            for (c, o) in coverage.iter_mut().zip(old.iter()) {
                *c *= o;
            }
        }
        self.state.gpu_clip = None;
        self.state.clip = Some(Rc::new(coverage));
    }

    /// `fillText` / `strokeText`: a line of text with its baseline at (x, y).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn text(&mut self, text: &str, x: f32, y: f32, max_width: Option<f32>, font: &Font, layout: TextLayout, brush: &Brush, stroke: Option<&LineStyle>) {
        self.text_with_font(text, x, y, max_width, font, None, layout, brush, stroke);
    }

    /// `fillText` / `strokeText`, optionally using a page-loaded `@font-face` web font.
    #[allow(clippy::too_many_arguments)]
    pub fn text_with_font(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        font: &Font,
        web_font: Option<&geo::VectorFont>,
        layout: TextLayout,
        brush: &Brush,
        stroke: Option<&LineStyle>,
    ) {
        self.text_with_font_spaced(text, x, y, max_width, font, web_font, layout, 0.0, 0.0, brush, stroke);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_with_font_spaced(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        font: &Font,
        web_font: Option<&geo::VectorFont>,
        layout: TextLayout,
        letter_spacing: f32,
        word_spacing: f32,
        brush: &Brush,
        stroke: Option<&LineStyle>,
    ) {
        self.text_with_font_styled(text, x, y, max_width, font, web_font, layout, letter_spacing, word_spacing, TextStyleOpts::default(), brush, stroke);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text_with_font_styled(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        font: &Font,
        web_font: Option<&geo::VectorFont>,
        layout: TextLayout,
        letter_spacing: f32,
        word_spacing: f32,
        opts: TextStyleOpts,
        brush: &Brush,
        stroke: Option<&LineStyle>,
    ) {
        if !(x.is_finite() && y.is_finite()) || max_width.is_some_and(|m| !(m > 0.0)) {
            return;
        }
        let visual = bidi_reorder_visual(text, opts.rtl);
        if visual.is_empty() {
            return;
        }
        let no_spacing = letter_spacing == 0.0 && word_spacing == 0.0;
        let simple_style = no_spacing
            && opts.kerning
            && opts.variant_caps == FontVariantCaps::Normal
            && !opts.no_fi_ligature
            && !visual.contains('\u{FE0E}')
            && !visual.contains('\u{FE0F}');
        if simple_style && self.filters.is_empty() && web_font.is_none() && stroke.is_none() && self.try_gpu_fill_text(&visual, x, y, max_width, font, layout, brush) {
            return;
        }
        if simple_style && self.filters.is_empty() && web_font.is_none() && stroke.is_none() && self.try_cpu_fill_text_cached(&visual, x, y, max_width, font, layout, brush) {
            return;
        }
        let (segs, width) = outline_text_styled(text, font, web_font, letter_spacing, word_spacing, opts);
        let squeeze = match max_width {
            Some(m) if width > m && width > 0.0 => m / width,
            _ => 1.0,
        };
        let (ascent, descent, hang, ideo) = match web_font {
            Some(wf) => wf.canvas_baselines(font.size),
            None => {
                let (a, d) = geo::font_metrics(font.size, font.bold, font.mono);
                (a, d, None, None)
            }
        };
        let shift = match layout.baseline {
            Baseline::Alphabetic => 0.0,
            Baseline::Top => ascent,
            Baseline::Hanging => hang.unwrap_or(ascent * 0.8),
            Baseline::Middle => (ascent - descent) / 2.0,
            Baseline::Ideographic => ideo.unwrap_or(-descent),
            Baseline::Bottom => -descent,
        };
        let place = Transform::translate(x - layout.align * width * squeeze, y + shift).then(Transform::scale(squeeze, 1.0));
        let user: Vec<Seg> = segs.iter().map(|s| map_seg(*s, place)).collect();
        match stroke {
            Some(line) => {
                let t = self.state.transform;
                let device: Vec<Seg> = user.iter().map(|s| map_seg(*s, t)).collect();
                self.stroke_segments(&device, brush, line);
            }
            None => {
                let t = self.state.transform;
                let device: Vec<Seg> = user.iter().map(|s| map_seg(*s, t)).collect();
                let polygons: Vec<Vec<Point>> = geo::flatten(&device, TOLERANCE).into_iter().map(|l| l.points).collect();
                self.paint(&polygons, FillRule::NonZero, brush);
            }
        }
    }

    /// Direct CPU glyph-bitmap-cached fast path for ASCII `fillText` with a
    /// solid `SourceOver` brush, pure translation transform, no clip/shadow.
    fn try_cpu_fill_text_cached(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        font: &Font,
        layout: TextLayout,
        brush: &Brush,
    ) -> bool {
        if !text.is_ascii()
            || self.state.clip.is_some()
            || self.state.gpu_clip.is_some()
            || self.shadow.is_some()
            || !matches!(brush.op, Composite::SourceOver)
            || !(brush.alpha > 0.0)
        {
            return false;
        }
        let Paint::Color(color) = brush.paint else { return false };
        let t = self.state.transform.0;
        if t[0] != 1.0 || t[1] != 0.0 || t[2] != 0.0 || t[3] != 1.0 {
            return false;
        }
        let size_q = (font.size * 10.0).round() as u32;
        let (ascent, descent) = cached_font_metrics(size_q, font.size, font.bold, font.mono);
        let shift = match layout.baseline {
            Baseline::Alphabetic => 0.0,
            Baseline::Top => ascent,
            Baseline::Hanging => ascent * 0.8,
            Baseline::Middle => (ascent - descent) / 2.0,
            Baseline::Ideographic | Baseline::Bottom => -descent,
        };
        let bytes = text.as_bytes();
        let need_measure = layout.align != 0.0 || max_width.is_some();
        let mut total_w = 0.0f32;
        if need_measure {
            with_ascii_font_table(size_q, font.size, font.bold, font.mono, |table| {
                for &b in bytes {
                    let g = get_or_rasterize_ascii_glyph(table, b, font.size, font.bold, font.mono);
                    total_w += g.advance;
                }
            });
            if max_width.is_some_and(|m| total_w > m) {
                return false;
            }
        }
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width() as i32, self.height() as i32);
        if w <= 0 || h <= 0 {
            return true;
        }
        let base_a = (color[3] * brush.alpha).clamp(0.0, 1.0);
        let base_a_u32 = (base_a * 255.0 + 0.5) as u32;
        let src_u8 = [
            (color[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (color[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        ];
        let mut pen_x = x - layout.align * total_w + t[4];
        let base_y = (y + shift + t[5]).round() as i32;
        let rgba = &mut self.image.rgba;
        let stride = w as usize * 4;
        with_ascii_font_table(size_q, font.size, font.bold, font.mono, |table| {
            for &b in bytes {
                let g = get_or_rasterize_ascii_glyph(table, b, font.size, font.bold, font.mono);
                if g.bw > 0 && g.bh > 0 {
                    let ox = pen_x.round() as i32 + g.bx0;
                    let oy = base_y + g.by0;
                    let my0 = (-oy).max(0) as usize;
                    let my1 = ((h - oy).min(g.bh as i32)).max(0) as usize;
                    let mx0 = (-ox).max(0) as usize;
                    let mx1 = ((w - ox).min(g.bw as i32)).max(0) as usize;
                    for my in my0..my1 {
                        let py = (oy + my as i32) as usize;
                        let src_row = my * g.bw;
                        let dst_row = py * stride;
                        for mx in mx0..mx1 {
                            let cov = g.cov[src_row + mx] as u32;
                            if cov == 0 {
                                continue;
                            }
                            let px = (ox + mx as i32) as usize;
                            let i = dst_row + px * 4;
                            let a = if base_a_u32 >= 255 {
                                cov
                            } else {
                                let p = cov * base_a_u32 + 128;
                                (p + (p >> 8)) >> 8
                            };
                            source_over_u8(&mut rgba[i..i + 4], color, src_u8, a);
                        }
                    }
                }
                pen_x += g.advance;
            }
        });
        self.mark_dirty();
        true
    }

    /// `drawImage`: the source rectangle of `image` into the destination
    /// rectangle, both clipped to the image (4.12.5.1.15).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_image(&mut self, image: Rc<Image>, src: [f32; 4], dst: [f32; 4], alpha: f32, op: Composite, smooth: bool) {
        let [mut sx, mut sy, mut sw, mut sh] = src;
        let [mut dx, mut dy, mut dw, mut dh] = dst;
        if ![sx, sy, sw, sh, dx, dy, dw, dh].iter().all(|v| v.is_finite()) {
            return;
        }
        // Negative sizes flip the rectangle around, not the image.
        if sw < 0.0 {
            sx += sw;
            sw = -sw;
        }
        if sh < 0.0 {
            sy += sh;
            sh = -sh;
        }
        if dw < 0.0 {
            dx += dw;
            dw = -dw;
        }
        if dh < 0.0 {
            dy += dh;
            dh = -dh;
        }
        if sw == 0.0 || sh == 0.0 || dw == 0.0 || dh == 0.0 {
            return;
        }
        let (kx, ky) = (dw / sw, dh / sh);
        let (iw, ih) = (image.width as f32, image.height as f32);
        // Clip the source to the image, and the destination with it.
        let (cx0, cy0) = (sx.max(0.0), sy.max(0.0));
        let (cx1, cy1) = ((sx + sw).min(iw), (sy + sh).min(ih));
        if cx1 <= cx0 || cy1 <= cy0 {
            return;
        }
        dx += (cx0 - sx) * kx;
        dy += (cy0 - sy) * ky;
        let (dw, dh) = ((cx1 - cx0) * kx, (cy1 - cy0) * ky);
        let to_image = Transform::translate(cx0, cy0).then(Transform::scale(1.0 / kx, 1.0 / ky)).then(Transform::translate(-dx, -dy));
        let brush = Brush { paint: Paint::Image { image, to_image, repeat: (false, false), smooth, clamp: Some([cx0, cy0, cx1, cy1]) }, alpha, op };
        self.fill_rect(dx, dy, dw, dh, &brush);
    }

    /// `getImageData`: straight RGBA, transparent outside the bitmap.
    pub fn get_image_data(&mut self, x: i64, y: i64, w: usize, h: usize) -> Vec<u8> {
        self.ensure_cpu();
        let (cw, ch) = (self.width() as i64, self.height() as i64);
        if x == 0 && y == 0 && w as i64 == cw && h as i64 == ch {
            return self.image.rgba.clone();
        }
        let mut out = vec![0u8; w * h * 4];
        for row in 0..h as i64 {
            let sy = y + row;
            if sy < 0 || sy >= ch {
                continue;
            }
            let x0 = x.max(0);
            let x1 = (x + w as i64).min(cw);
            if x1 <= x0 {
                continue;
            }
            let src = ((sy * cw + x0) * 4) as usize;
            let dst = ((row * w as i64 + (x0 - x)) * 4) as usize;
            let n = ((x1 - x0) * 4) as usize;
            out[dst..dst + n].copy_from_slice(&self.image.rgba[src..src + n]);
        }
        out
    }

    /// `putImageData`: copy the dirty rectangle of `data` (w x h) to (dx, dy)
    /// as is: no transform, clip, alpha or compositing.
    #[allow(clippy::too_many_arguments)]
    pub fn put_image_data(&mut self, data: &[u8], w: usize, h: usize, dx: i64, dy: i64, dirty: [i64; 4]) {
        self.ensure_cpu();
        let [mut x0, mut y0, mut dirty_w, mut dirty_h] = dirty;
        if dirty_w < 0 {
            x0 += dirty_w;
            dirty_w = -dirty_w;
        }
        if dirty_h < 0 {
            y0 += dirty_h;
            dirty_h = -dirty_h;
        }
        let (x0c, y0c) = (x0.max(0), y0.max(0));
        let x1 = (x0 + dirty_w).min(w as i64);
        let y1 = (y0 + dirty_h).min(h as i64);
        let (cw, ch) = (self.width() as i64, self.height() as i64);
        let sx0 = x0c.max(-dx);
        let sx1 = x1.min(cw - dx);
        let sy0 = y0c.max(-dy);
        let sy1 = y1.min(ch - dy);
        if sx0 < sx1 && sy0 < sy1 {
            let row_bytes = ((sx1 - sx0) * 4) as usize;
            for sy in sy0..sy1 {
                let ty = dy + sy;
                let s = ((sy * w as i64 + sx0) * 4) as usize;
                let d = ((ty * cw + (dx + sx0)) * 4) as usize;
                if s + row_bytes <= data.len() {
                    self.image.rgba[d..d + row_bytes].copy_from_slice(&data[s..s + row_bytes]);
                } else if s < data.len() {
                    let avail = (data.len() - s) & !3;
                    if avail > 0 {
                        self.image.rgba[d..d + avail].copy_from_slice(&data[s..s + avail]);
                    }
                }
            }
        }
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        self.mark_dirty();
    }

    /// The bitmap as a PNG file (8-bit RGBA).
    pub fn to_png(&mut self) -> Vec<u8> {
        self.ensure_cpu();
        encode_png(&self.image)
    }

    /// The bitmap as a baseline JPEG file (alpha composited onto opaque black).
    pub fn to_jpeg(&mut self, quality: f32) -> Vec<u8> {
        self.ensure_cpu();
        encode_jpeg(&self.image, quality)
    }

    // ----- Rasterizing and compositing ----------------------------------------------------

    /// Fill polygons (in device pixels) with a brush, through the clip.
    fn paint(&mut self, polygons: &[Vec<Point>], rule: FillRule, brush: &Brush) {
        self.ensure_cpu();
        self.cpu_dirty_for_gpu = true;
        self.gpu_clear_first = false;
        let (w, h) = (self.width(), self.height());
        let unbounded = brush.op.unbounded();
        if w == 0 || h == 0 || (!(brush.alpha > 0.0) && !unbounded) {
            return;
        }
        let Some(inverse) = self.state.transform.invert() else { return };
        if !self.filters.is_empty() {
            let filters = self.filters.clone();
            let shadow = self.shadow;
            let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
            for p in polygons.iter().flatten() {
                x0 = x0.min(p.x);
                y0 = y0.min(p.y);
                x1 = x1.max(p.x);
                y1 = y1.max(p.y);
            }
            // Bounded-ROI fast path: when the filter chain preserves alpha==0 outside
            // a finite blur margin and there is no canvas shadow / unbounded op, run
            // the filter only on the polygon's padded bounding box instead of the
            // entire canvas.
            let roi_pad = if !unbounded && shadow.is_none() {
                let mut px = 0usize;
                let mut py = 0usize;
                let mut bounded = true;
                for f in &filters {
                    match f {
                        CanvasFilterOp::Blur(s) => {
                            let m = (s.max(0.0) * 3.0).ceil() as usize + 2;
                            px = px.saturating_add(m);
                            py = py.saturating_add(m);
                        }
                        CanvasFilterOp::BlurXY(sx, sy) => {
                            px = px.saturating_add((sx.max(0.0) * 3.0).ceil() as usize + 2);
                            py = py.saturating_add((sy.max(0.0) * 3.0).ceil() as usize + 2);
                        }
                        CanvasFilterOp::DropShadow { dx, dy, blur_x, blur_y, .. } => {
                            px = px.saturating_add(dx.abs().ceil() as usize + (blur_x.max(0.0) * 3.0).ceil() as usize + 2);
                            py = py.saturating_add(dy.abs().ceil() as usize + (blur_y.max(0.0) * 3.0).ceil() as usize + 2);
                        }
                        CanvasFilterOp::Brightness(_)
                        | CanvasFilterOp::Contrast(_)
                        | CanvasFilterOp::Grayscale(_)
                        | CanvasFilterOp::HueRotate(_)
                        | CanvasFilterOp::Invert(_)
                        | CanvasFilterOp::Opacity(_)
                        | CanvasFilterOp::Saturate(_)
                        | CanvasFilterOp::Sepia(_) => {}
                        CanvasFilterOp::ColorMatrix(m) if m[19] == 0.0 => {}
                        CanvasFilterOp::ComponentTransfer { a: TransferFunc::Identity, .. } => {}
                        _ => {
                            bounded = false;
                            break;
                        }
                    }
                }
                bounded.then_some((px, py))
            } else {
                None
            };
            let (rx0, ry0, rx1, ry1) = if let Some((pad_x, pad_y)) = roi_pad {
                if !(x0 < x1 && y0 < y1 && brush.alpha > 0.0) {
                    self.mark_dirty();
                    return;
                }
                let bx0 = x0.floor().max(0.0) as usize;
                let by0 = y0.floor().max(0.0) as usize;
                let bx1 = (x1.ceil().max(0.0) as usize).min(w);
                let by1 = (y1.ceil().max(0.0) as usize).min(h);
                if bx1 <= bx0 || by1 <= by0 {
                    self.mark_dirty();
                    return;
                }
                (
                    bx0.saturating_sub(pad_x),
                    by0.saturating_sub(pad_y),
                    bx1.saturating_add(pad_x).min(w),
                    by1.saturating_add(pad_y).min(h),
                )
            } else {
                (0, 0, w, h)
            };
            let (rw, rh) = (rx1 - rx0, ry1 - ry0);
            let mut layer = vec![0u8; rw * rh * 4];
            if x0 < x1 && y0 < y1 && brush.alpha > 0.0 {
                let bx0 = x0.floor().max(0.0) as usize;
                let by0 = y0.floor().max(0.0) as usize;
                let bx1 = (x1.ceil().max(0.0) as usize).min(w);
                let by1 = (y1.ceil().max(0.0) as usize).min(h);
                if bx1 > bx0 && by1 > by0 {
                    let (mw, mh) = (bx1 - bx0, by1 - by0);
                    let mut mask = Mask::new(mw, mh);
                    let offset = pt(bx0 as f32, by0 as f32);
                    for poly in polygons {
                        let shifted: Vec<Point> = poly.iter().map(|&p| p - offset).collect();
                        mask.polygon(&shifted);
                    }
                    let coverage = mask.finish(rule).data;
                    let sampler = Sampler::new(&brush.paint, inverse);
                    for my in 0..mh {
                        let y = by0 + my;
                        let ly = y - ry0;
                        for mx in 0..mw {
                            let x = bx0 + mx;
                            let cov = coverage[my * mw + mx];
                            if cov <= 0.0 {
                                continue;
                            }
                            let color = sampler.at(x as f32 + 0.5, y as f32 + 0.5);
                            let i = (ly * rw + (x - rx0)) * 4;
                            // Apply globalAlpha before ctx.filter & shadow per Canvas 2D drawing model.
                            composite(&mut layer[i..i + 4], color, cov * brush.alpha, 1.0, Composite::SourceOver);
                        }
                    }
                }
            }
            apply_canvas_filters(&mut layer, rw, rh, &filters);
            let clip = self.effective_cpu_clip();
            // Per Canvas 2D drawing model: composite shadow onto canvas with `brush.op`
            // FIRST, then composite the filtered shape onto canvas with `brush.op`.
            if let Some(shadow) = shadow {
                composite_shadow_of_layer(&mut self.image.rgba, &layer, w, h, shadow, brush.op, clip.as_deref().map(|v| v.as_slice()));
            }
            if brush.op == Composite::SourceOver && clip.is_none() {
                for ly in 0..rh {
                    let y = ry0 + ly;
                    let src_row = ly * rw * 4;
                    let dst_row = (y * w + rx0) * 4;
                    for lx in 0..rw {
                        let li = src_row + lx * 4;
                        let la = layer[li + 3];
                        if la == 0 {
                            continue;
                        }
                        let ci = dst_row + lx * 4;
                        if la == 255 {
                            self.image.rgba[ci] = layer[li];
                            self.image.rgba[ci + 1] = layer[li + 1];
                            self.image.rgba[ci + 2] = layer[li + 2];
                            self.image.rgba[ci + 3] = 255;
                        } else {
                            let da = self.image.rgba[ci + 3] as u32;
                            if da == 0 {
                                self.image.rgba[ci] = layer[li];
                                self.image.rgba[ci + 1] = layer[li + 1];
                                self.image.rgba[ci + 2] = layer[li + 2];
                                self.image.rgba[ci + 3] = la;
                            } else {
                                let sa = la as u32;
                                let inv_sa = 255 - sa;
                                let out_a = sa * 255 + da * inv_sa;
                                let out_a_u8 = ((out_a + 127) / 255) as u8;
                                if out_a_u8 == 0 {
                                    self.image.rgba[ci..ci + 4].fill(0);
                                } else {
                                    let half = out_a / 2;
                                    self.image.rgba[ci] = ((layer[li] as u32 * sa * 255 + self.image.rgba[ci] as u32 * da * inv_sa + half) / out_a) as u8;
                                    self.image.rgba[ci + 1] = ((layer[li + 1] as u32 * sa * 255 + self.image.rgba[ci + 1] as u32 * da * inv_sa + half) / out_a) as u8;
                                    self.image.rgba[ci + 2] = ((layer[li + 2] as u32 * sa * 255 + self.image.rgba[ci + 2] as u32 * da * inv_sa + half) / out_a) as u8;
                                    self.image.rgba[ci + 3] = out_a_u8;
                                }
                            }
                        }
                    }
                }
            } else {
                for ly in 0..rh {
                    let y = ry0 + ly;
                    for lx in 0..rw {
                        let x = rx0 + lx;
                        let li = (ly * rw + lx) * 4;
                        let la = layer[li + 3] as f32 / 255.0;
                        if la <= 0.0 && !unbounded {
                            continue;
                        }
                        let clip_cov = clip.as_ref().map_or(1.0, |c| c[y * w + x]);
                        if clip_cov <= 0.0 {
                            continue;
                        }
                        let ci = (y * w + x) * 4;
                        let color = [layer[li] as f32 / 255.0, layer[li + 1] as f32 / 255.0, layer[li + 2] as f32 / 255.0, la];
                        composite(&mut self.image.rgba[ci..ci + 4], color, 1.0, clip_cov, brush.op);
                    }
                }
            }
            self.mark_dirty();
            return;
        }
        if let Some(shadow) = self.shadow {
            self.paint_shadow(polygons, rule, brush, inverse, shadow);
        }
        // The pixels the shape touches; unbounded operators touch them all.
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for p in polygons.iter().flatten() {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        let (bx0, by0, bx1, by1) = if unbounded {
            (0, 0, w, h)
        } else {
            if !(x0 < x1 && y0 < y1) {
                return;
            }
            let (mut x0i, mut y0i, mut x1i, mut y1i) = (
                x0.floor().max(0.0) as usize,
                y0.floor().max(0.0) as usize,
                (x1.ceil().max(0.0) as usize).min(w),
                (y1.ceil().max(0.0) as usize).min(h),
            );
            if self.state.clip.is_none() {
                if let Some((crect, _)) = self.state.gpu_clip {
                    x0i = x0i.max(crect[0].floor().max(0.0) as usize);
                    y0i = y0i.max(crect[1].floor().max(0.0) as usize);
                    x1i = x1i.min(((crect[0] + crect[2]).ceil().max(0.0) as usize).min(w));
                    y1i = y1i.min(((crect[1] + crect[3]).ceil().max(0.0) as usize).min(h));
                }
            }
            (x0i, y0i, x1i, y1i)
        };
        if bx1 <= bx0 || by1 <= by0 {
            return;
        }
        let (mw, mh) = (bx1 - bx0, by1 - by0);
        self.scratch_mask.reset(mw, mh);
        let offset = pt(bx0 as f32, by0 as f32);
        for poly in polygons {
            self.scratch_mask.polygon_offset(poly, offset);
        }
        let mask_clip = self.state.clip.clone();
        let rect_clip = if mask_clip.is_none() { self.state.gpu_clip } else { None };
        let rect_clip_exact = !unbounded
            && rect_clip.is_some_and(|(crect, cradii)| {
                cradii == [0.0; 4]
                    && (bx0 as f32) >= crect[0]
                    && (bx1 as f32) <= crect[0] + crect[2]
                    && (by0 as f32) >= crect[1]
                    && (by1 as f32) <= crect[1] + crect[3]
            });
        let no_clip = mask_clip.is_none() && (rect_clip.is_none() || rect_clip_exact);
        let cov_of = |sum: f32| -> f32 {
            let w_abs = sum.abs();
            match rule {
                FillRule::NonZero => w_abs.min(1.0),
                FillRule::EvenOdd => {
                    if w_abs <= 1.0 {
                        w_abs
                    } else if w_abs <= 2.0 {
                        2.0 - w_abs
                    } else {
                        let r = w_abs - 2.0 * (w_abs * 0.5).floor();
                        if r > 1.0 { 2.0 - r } else { r }
                    }
                }
            }
        };
        let rgba = &mut self.image.rgba;
        if matches!(brush.op, Composite::SourceOver) {
            match &brush.paint {
                Paint::Color(c) => {
                    let src = *c;
                    let base_a = src[3] * brush.alpha;
                    if base_a > 0.0 {
                        let src_u8 = [
                            (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        ];
                        if no_clip {
                            for my in 0..mh {
                                let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                                let y = by0 + my;
                                let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                                let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                                let mut sum = 0.0f32;
                                for (i, &da) in acc_row.iter().enumerate() {
                                    sum += da;
                                    if sum == 0.0 {
                                        continue;
                                    }
                                    let cov = cov_of(sum);
                                    if cov <= 0.0 {
                                        continue;
                                    }
                                    let sa = (base_a * cov).min(1.0);
                                    source_over_pixel_fast(&mut dst_row[i * 4..i * 4 + 4], src, src_u8, sa);
                                }
                                self.scratch_mask.clear_row(my);
                            }
                        } else {
                            for my in 0..mh {
                                let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                                let y = by0 + my;
                                let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                                let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                                let mut sum = 0.0f32;
                                for (i, &da) in acc_row.iter().enumerate() {
                                    sum += da;
                                    if sum == 0.0 {
                                        continue;
                                    }
                                    let cov = cov_of(sum);
                                    if cov <= 0.0 {
                                        continue;
                                    }
                                    let x = bx0 + sx0 + i;
                                    let clip_cov = if let Some(ref cm) = mask_clip {
                                        cm[y * w + x]
                                    } else if let Some((crect, cradii)) = rect_clip {
                                        Self::gpu_clip_cov_at(crect, cradii, x, y)
                                    } else {
                                        1.0
                                    };
                                    if clip_cov <= 0.0 {
                                        continue;
                                    }
                                    let sa = (base_a * cov).min(1.0) * clip_cov;
                                    source_over_pixel_fast(&mut dst_row[i * 4..i * 4 + 4], src, src_u8, sa);
                                }
                                self.scratch_mask.clear_row(my);
                            }
                        }
                    }
                    self.mark_dirty();
                    return;
                }
                Paint::Linear { from, to, stops } if !stops.is_empty() => {
                    let d = *to - *from;
                    let len2 = d.dot(d);
                    if len2 > 0.0 {
                        let inv_len2 = 1.0 / len2;
                        let [a, b, c, dd, e, f] = inverse.0;
                        // user(x, y) = (a*x + c*y + e, b*x + dd*y + f)
                        let dt_dx = (a * d.x + b * d.y) * inv_len2;
                        let dt_dy = (c * d.x + dd * d.y) * inv_len2;
                        let t_origin = ((e - from.x) * d.x + (f - from.y) * d.y) * inv_len2;
                        let alpha = brush.alpha;
                        let mut lut = [[0u8; 4]; 256];
                        for (i, slot) in lut.iter_mut().enumerate() {
                            let col = stop_color(stops, i as f32 / 255.0);
                            *slot = [
                                (col[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (col[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (col[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                ((col[3] * alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            ];
                        }
                        for my in 0..mh {
                            let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                            let y = by0 + my;
                            let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                            let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                            let mut t = t_origin + ((bx0 + sx0) as f32 + 0.5) * dt_dx + (y as f32 + 0.5) * dt_dy;
                            let mut sum = 0.0f32;
                            for (i, &da) in acc_row.iter().enumerate() {
                                sum += da;
                                if sum != 0.0 {
                                    let cov = cov_of(sum);
                                    if cov > 0.0 {
                                        let clip_cov = if no_clip {
                                            1.0
                                        } else if let Some(ref cm) = mask_clip {
                                            cm[y * w + bx0 + sx0 + i]
                                        } else if let Some((crect, cradii)) = rect_clip {
                                            Self::gpu_clip_cov_at(crect, cradii, bx0 + sx0 + i, y)
                                        } else {
                                            1.0
                                        };
                                        if clip_cov > 0.0 {
                                            let s = lut[(t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize];
                                            let eff_cov = cov * clip_cov;
                                            let sa = if eff_cov >= 1.0 - 1e-6 {
                                                s[3] as u32
                                            } else {
                                                (s[3] as f32 * eff_cov + 0.5) as u32
                                            };
                                            if sa > 0 {
                                                let di = i * 4;
                                                if sa >= 255 {
                                                    dst_row[di] = s[0];
                                                    dst_row[di + 1] = s[1];
                                                    dst_row[di + 2] = s[2];
                                                    dst_row[di + 3] = 255;
                                                } else {
                                                    let da8 = dst_row[di + 3] as u32;
                                                    if da8 == 0 {
                                                        dst_row[di] = s[0];
                                                        dst_row[di + 1] = s[1];
                                                        dst_row[di + 2] = s[2];
                                                        dst_row[di + 3] = sa as u8;
                                                    } else if da8 == 255 {
                                                        let inv = 255 - sa;
                                                        dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * inv + 127) / 255) as u8;
                                                        dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * inv + 127) / 255) as u8;
                                                        dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * inv + 127) / 255) as u8;
                                                    } else {
                                                        let inv = 255 - sa;
                                                        let da_inv = (da8 * inv + 127) / 255;
                                                        let out_a = sa + da_inv;
                                                        let half = out_a >> 1;
                                                        dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 3] = out_a.min(255) as u8;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                t += dt_dx;
                            }
                            self.scratch_mask.clear_row(my);
                        }
                    }
                    self.mark_dirty();
                    return;
                }
                Paint::Radial { c0, r0, c1, r1, stops } if !stops.is_empty() => {
                    if *c0 != *c1 || *r0 != *r1 {
                        let dc = *c1 - *c0;
                        let dr = *r1 - *r0;
                        let a_q = dc.dot(dc) - dr * dr;
                        let [ta, tb, tc, td, te, tf] = inverse.0;
                        let alpha = brush.alpha;
                        let mut lut = [[0u8; 4]; 256];
                        for (i, slot) in lut.iter_mut().enumerate() {
                            let col = stop_color(stops, i as f32 / 255.0);
                            *slot = [
                                (col[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (col[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                (col[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                                ((col[3] * alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            ];
                        }
                        let concentric = dc.x == 0.0 && dc.y == 0.0;
                        let inv_dr = if concentric && dr != 0.0 { 1.0 / dr } else { 0.0 };
                        for my in 0..mh {
                            let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                            let y = by0 + my;
                            let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                            let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                            let py_f = y as f32 + 0.5;
                            let mut ux = ta * ((bx0 + sx0) as f32 + 0.5) + tc * py_f + te - c0.x;
                            let mut uy = tb * ((bx0 + sx0) as f32 + 0.5) + td * py_f + tf - c0.y;
                            let mut sum = 0.0f32;
                            for (i, &da) in acc_row.iter().enumerate() {
                                sum += da;
                                if sum != 0.0 {
                                    let cov = cov_of(sum);
                                    if cov > 0.0 {
                                        let clip_cov = if no_clip {
                                            1.0
                                        } else if let Some(ref cm) = mask_clip {
                                            cm[y * w + bx0 + sx0 + i]
                                        } else if let Some((crect, cradii)) = rect_clip {
                                            Self::gpu_clip_cov_at(crect, cradii, bx0 + sx0 + i, y)
                                        } else {
                                            1.0
                                        };
                                        if clip_cov > 0.0 {
                                            let t_opt = if concentric {
                                                let dist = (ux * ux + uy * uy).sqrt();
                                                Some((dist - *r0) * inv_dr)
                                            } else {
                                                let b_q = ux * dc.x + uy * dc.y + *r0 * dr;
                                                let c_q = ux * ux + uy * uy - *r0 * *r0;
                                                if a_q.abs() < 1e-6 {
                                                    if b_q.abs() < 1e-6 {
                                                        None
                                                    } else {
                                                        let t = c_q / (2.0 * b_q);
                                                        if *r0 + t * dr >= 0.0 { Some(t) } else { None }
                                                    }
                                                } else {
                                                    let disc = b_q * b_q - a_q * c_q;
                                                    if disc < 0.0 {
                                                        None
                                                    } else {
                                                        let sd = disc.sqrt();
                                                        let t1 = (b_q + sd) / a_q;
                                                        let t2 = (b_q - sd) / a_q;
                                                        let (hi, lo) = if t1 >= t2 { (t1, t2) } else { (t2, t1) };
                                                        if *r0 + hi * dr >= 0.0 {
                                                            Some(hi)
                                                        } else if *r0 + lo * dr >= 0.0 {
                                                            Some(lo)
                                                        } else {
                                                            None
                                                        }
                                                    }
                                                }
                                            };
                                            if let Some(t) = t_opt {
                                                let s = lut[(t.clamp(0.0, 1.0) * 255.0 + 0.5) as usize];
                                                let eff_cov = cov * clip_cov;
                                                let sa = if eff_cov >= 1.0 - 1e-6 {
                                                    s[3] as u32
                                                } else {
                                                    (s[3] as f32 * eff_cov + 0.5) as u32
                                                };
                                                if sa > 0 {
                                                    let di = i * 4;
                                                    if sa >= 255 {
                                                        dst_row[di] = s[0];
                                                        dst_row[di + 1] = s[1];
                                                        dst_row[di + 2] = s[2];
                                                        dst_row[di + 3] = 255;
                                                    } else {
                                                        let da8 = dst_row[di + 3] as u32;
                                                        if da8 == 0 {
                                                            dst_row[di] = s[0];
                                                            dst_row[di + 1] = s[1];
                                                            dst_row[di + 2] = s[2];
                                                            dst_row[di + 3] = sa as u8;
                                                        } else if da8 == 255 {
                                                            let inv = 255 - sa;
                                                            dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * inv + 127) / 255) as u8;
                                                            dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * inv + 127) / 255) as u8;
                                                            dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * inv + 127) / 255) as u8;
                                                        } else {
                                                            let inv = 255 - sa;
                                                            let da_inv = (da8 * inv + 127) / 255;
                                                            let out_a = sa + da_inv;
                                                            let half = out_a >> 1;
                                                            dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * da_inv + half) / out_a) as u8;
                                                            dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * da_inv + half) / out_a) as u8;
                                                            dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * da_inv + half) / out_a) as u8;
                                                            dst_row[di + 3] = out_a.min(255) as u8;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                ux += ta;
                                uy += tb;
                            }
                            self.scratch_mask.clear_row(my);
                        }
                    }
                    self.mark_dirty();
                    return;
                }
                Paint::Conic { center, angle, stops } if !stops.is_empty() => {
                    let [ta, tb, tc, td, te, tf] = inverse.0;
                    let alpha = brush.alpha;
                    let mut lut = [[0u8; 4]; 256];
                    for (i, slot) in lut.iter_mut().enumerate() {
                        let col = stop_color(stops, i as f32 / 255.0);
                        *slot = [
                            (col[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (col[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (col[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            ((col[3] * alpha).clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        ];
                    }
                    let inv_tau = 1.0 / std::f32::consts::TAU;
                    let start_norm = angle.rem_euclid(std::f32::consts::TAU);
                    #[inline(always)]
                    fn fast_conic_t(uy: f32, ux: f32, start_norm: f32, inv_tau: f32) -> f32 {
                        let ax = ux.abs();
                        let ay = uy.abs();
                        let mx = ax.max(ay);
                        let mut r = if mx == 0.0 {
                            0.0
                        } else {
                            let a = ax.min(ay) / mx;
                            let s = a * a;
                            let mut p = ((-0.0464964749 * s + 0.15931422) * s - 0.327622764) * s * a + a;
                            if ay > ax { p = std::f32::consts::FRAC_PI_2 - p; }
                            if ux < 0.0 { p = PI - p; }
                            if uy < 0.0 { p = -p; }
                            p
                        };
                        r -= start_norm;
                        let mut t = r * inv_tau;
                        if t < 0.0 { t += 1.0; }
                        if t < 0.0 { t += 1.0; }
                        if t >= 1.0 { t -= 1.0; }
                        t.clamp(0.0, 1.0)
                    }
                    for my in 0..mh {
                        let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                        let y = by0 + my;
                        let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                        let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                        let py_f = y as f32 + 0.5;
                        let mut ux = ta * ((bx0 + sx0) as f32 + 0.5) + tc * py_f + te - center.x;
                        let mut uy = tb * ((bx0 + sx0) as f32 + 0.5) + td * py_f + tf - center.y;
                        let mut sum = 0.0f32;
                        for (i, &da) in acc_row.iter().enumerate() {
                            sum += da;
                            if sum != 0.0 {
                                let cov = cov_of(sum);
                                if cov > 0.0 {
                                    let clip_cov = if no_clip {
                                        1.0
                                    } else if let Some(ref cm) = mask_clip {
                                        cm[y * w + bx0 + sx0 + i]
                                    } else if let Some((crect, cradii)) = rect_clip {
                                        Self::gpu_clip_cov_at(crect, cradii, bx0 + sx0 + i, y)
                                    } else {
                                        1.0
                                    };
                                    if clip_cov > 0.0 {
                                        let t = fast_conic_t(uy, ux, start_norm, inv_tau);
                                        let s = lut[(t * 255.0 + 0.5) as usize];
                                        let eff_cov = cov * clip_cov;
                                        let sa = if eff_cov >= 1.0 - 1e-6 {
                                            s[3] as u32
                                        } else {
                                            (s[3] as f32 * eff_cov + 0.5) as u32
                                        };
                                        if sa > 0 {
                                            let di = i * 4;
                                            if sa >= 255 {
                                                dst_row[di] = s[0];
                                                dst_row[di + 1] = s[1];
                                                dst_row[di + 2] = s[2];
                                                dst_row[di + 3] = 255;
                                            } else {
                                                let da8 = dst_row[di + 3] as u32;
                                                if da8 == 0 {
                                                    dst_row[di] = s[0];
                                                    dst_row[di + 1] = s[1];
                                                    dst_row[di + 2] = s[2];
                                                    dst_row[di + 3] = sa as u8;
                                                } else if da8 == 255 {
                                                    let inv = 255 - sa;
                                                    dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * inv + 127) / 255) as u8;
                                                    dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * inv + 127) / 255) as u8;
                                                    dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * inv + 127) / 255) as u8;
                                                } else {
                                                    let inv = 255 - sa;
                                                    let da_inv = (da8 * inv + 127) / 255;
                                                    let out_a = sa + da_inv;
                                                    let half = out_a >> 1;
                                                    dst_row[di] = ((s[0] as u32 * sa + dst_row[di] as u32 * da_inv + half) / out_a) as u8;
                                                    dst_row[di + 1] = ((s[1] as u32 * sa + dst_row[di + 1] as u32 * da_inv + half) / out_a) as u8;
                                                    dst_row[di + 2] = ((s[2] as u32 * sa + dst_row[di + 2] as u32 * da_inv + half) / out_a) as u8;
                                                    dst_row[di + 3] = out_a.min(255) as u8;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            ux += ta;
                            uy += tb;
                        }
                        self.scratch_mask.clear_row(my);
                    }
                    self.mark_dirty();
                    return;
                }
                Paint::Image { image, to_image, repeat, smooth, clamp } if image.width > 0 && image.height > 0 => {
                    let combined = to_image.then(inverse);
                    let cm = combined.0;
                    let (iw, ih) = (image.width as usize, image.height as usize);
                    let src = &image.rgba;
                    let stride = iw * 4;
                    let alpha = brush.alpha;
                    let alpha_u32 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
                    let full_alpha = alpha_u32 >= 255;
                    if alpha_u32 == 0 {
                        for my in 0..mh {
                            self.scratch_mask.clear_row(my);
                        }
                        return;
                    }
                    let (cx0_f, cy0_f, cx1_f, cy1_f) = clamp.map_or(
                        (0.0f32, 0.0f32, iw as f32, ih as f32),
                        |c| (c[0].floor(), c[1].floor(), c[2].ceil(), c[3].ceil()),
                    );
                    let x_lo_i = (cx0_f as i64).max(0);
                    let x_hi_i = (cx1_f as i64 - 1).min(iw as i64 - 1);
                    let y_lo_i = (cy0_f as i64).max(0);
                    let y_hi_i = (cy1_f as i64 - 1).min(ih as i64 - 1);
                    let (rep_x, rep_y) = *repeat;
                    let pow2_x = rep_x && iw.is_power_of_two();
                    let pow2_y = rep_y && ih.is_power_of_two();
                    let mask_x = iw.wrapping_sub(1);
                    let mask_y = ih.wrapping_sub(1);
                    for my in 0..mh {
                        let Some((sx0, sx1)) = self.scratch_mask.row_span(my) else { continue };
                        let y = by0 + my;
                        let acc_row = &self.scratch_mask.row_acc(my)[sx0..sx1];
                        let dst_row = &mut rgba[(y * w + bx0 + sx0) * 4..(y * w + bx0 + sx1) * 4];
                        let py_f = y as f32 + 0.5;
                        let px_start = (bx0 + sx0) as f32 + 0.5;
                        let mut ix = cm[0] * px_start + cm[2] * py_f + cm[4];
                        let mut iy = cm[1] * px_start + cm[3] * py_f + cm[5];
                        let mut sum = 0.0f32;
                        for (i, &da) in acc_row.iter().enumerate() {
                            sum += da;
                            if sum != 0.0 {
                                let cov = cov_of(sum);
                                if cov > 0.0 {
                                    let clip_cov = if no_clip {
                                        1.0
                                    } else if let Some(ref cmask) = mask_clip {
                                        cmask[y * w + bx0 + sx0 + i]
                                    } else if let Some((crect, cradii)) = rect_clip {
                                        Self::gpu_clip_cov_at(crect, cradii, bx0 + sx0 + i, y)
                                    } else {
                                        1.0
                                    };
                                    if clip_cov > 0.0 && ix.is_finite() && iy.is_finite() {
                                        let in_bounds = (rep_x || (ix >= cx0_f && ix < cx1_f))
                                            && (rep_y || (iy >= cy0_f && iy < cy1_f));
                                        if in_bounds {
                                            let (sr, sg, sb, raw_a) = if *smooth {
                                                let fx_f = ix - 0.5;
                                                let fy_f = iy - 0.5;
                                                let ix0_i = fx_f.floor() as i64;
                                                let iy0_i = fy_f.floor() as i64;
                                                let fx = ((fx_f - ix0_i as f32) * 256.0 + 0.5) as u32;
                                                let fy = ((fy_f - iy0_i as f32) * 256.0 + 0.5) as u32;
                                                let ifx = 256 - fx;
                                                let ify = 256 - fy;
                                                let (x0_u, x1_u) = if pow2_x {
                                                    ((ix0_i as usize) & mask_x, ((ix0_i + 1) as usize) & mask_x)
                                                } else if rep_x {
                                                    (ix0_i.rem_euclid(iw as i64) as usize, (ix0_i + 1).rem_euclid(iw as i64) as usize)
                                                } else {
                                                    (ix0_i.clamp(x_lo_i, x_hi_i) as usize, (ix0_i + 1).clamp(x_lo_i, x_hi_i) as usize)
                                                };
                                                let (y0_u, y1_u) = if pow2_y {
                                                    ((iy0_i as usize) & mask_y, ((iy0_i + 1) as usize) & mask_y)
                                                } else if rep_y {
                                                    (iy0_i.rem_euclid(ih as i64) as usize, (iy0_i + 1).rem_euclid(ih as i64) as usize)
                                                } else {
                                                    (iy0_i.clamp(y_lo_i, y_hi_i) as usize, (iy0_i + 1).clamp(y_lo_i, y_hi_i) as usize)
                                                };
                                                let p00 = y0_u * stride + x0_u * 4;
                                                let p10 = y0_u * stride + x1_u * 4;
                                                let p01 = y1_u * stride + x0_u * 4;
                                                let p11 = y1_u * stride + x1_u * 4;
                                                let w00 = (ifx * ify) >> 8;
                                                let w10 = (fx * ify) >> 8;
                                                let w01 = (ifx * fy) >> 8;
                                                let w11 = (fx * fy) >> 8;
                                                (
                                                    ((src[p00] as u32 * w00 + src[p10] as u32 * w10 + src[p01] as u32 * w01 + src[p11] as u32 * w11 + 128) >> 8).min(255),
                                                    ((src[p00 + 1] as u32 * w00 + src[p10 + 1] as u32 * w10 + src[p01 + 1] as u32 * w01 + src[p11 + 1] as u32 * w11 + 128) >> 8).min(255),
                                                    ((src[p00 + 2] as u32 * w00 + src[p10 + 2] as u32 * w10 + src[p01 + 2] as u32 * w01 + src[p11 + 2] as u32 * w11 + 128) >> 8).min(255),
                                                    ((src[p00 + 3] as u32 * w00 + src[p10 + 3] as u32 * w10 + src[p01 + 3] as u32 * w01 + src[p11 + 3] as u32 * w11 + 128) >> 8).min(255),
                                                )
                                            } else {
                                                let ix_i = ix.floor() as i64;
                                                let iy_i = iy.floor() as i64;
                                                let xu = if pow2_x {
                                                    (ix_i as usize) & mask_x
                                                } else if rep_x {
                                                    ix_i.rem_euclid(iw as i64) as usize
                                                } else {
                                                    ix_i.clamp(x_lo_i, x_hi_i) as usize
                                                };
                                                let yu = if pow2_y {
                                                    (iy_i as usize) & mask_y
                                                } else if rep_y {
                                                    iy_i.rem_euclid(ih as i64) as usize
                                                } else {
                                                    iy_i.clamp(y_lo_i, y_hi_i) as usize
                                                };
                                                let p = yu * stride + xu * 4;
                                                (src[p] as u32, src[p + 1] as u32, src[p + 2] as u32, src[p + 3] as u32)
                                            };
                                            let eff_cov = cov * clip_cov;
                                            let a_base = if full_alpha { raw_a } else { (raw_a * alpha_u32 + 127) / 255 };
                                            let sa = if eff_cov >= 1.0 - 1e-6 {
                                                a_base
                                            } else {
                                                (a_base as f32 * eff_cov + 0.5) as u32
                                            };
                                            if sa > 0 {
                                                let di = i * 4;
                                                if sa >= 255 {
                                                    dst_row[di] = sr as u8;
                                                    dst_row[di + 1] = sg as u8;
                                                    dst_row[di + 2] = sb as u8;
                                                    dst_row[di + 3] = 255;
                                                } else {
                                                    let da8 = dst_row[di + 3] as u32;
                                                    if da8 == 0 {
                                                        dst_row[di] = sr as u8;
                                                        dst_row[di + 1] = sg as u8;
                                                        dst_row[di + 2] = sb as u8;
                                                        dst_row[di + 3] = sa as u8;
                                                    } else if da8 == 255 {
                                                        let inv = 255 - sa;
                                                        dst_row[di] = ((sr * sa + dst_row[di] as u32 * inv + 127) / 255) as u8;
                                                        dst_row[di + 1] = ((sg * sa + dst_row[di + 1] as u32 * inv + 127) / 255) as u8;
                                                        dst_row[di + 2] = ((sb * sa + dst_row[di + 2] as u32 * inv + 127) / 255) as u8;
                                                    } else {
                                                        let inv = 255 - sa;
                                                        let da_inv = (da8 * inv + 127) / 255;
                                                        let out_a = sa + da_inv;
                                                        let half = out_a >> 1;
                                                        dst_row[di] = ((sr * sa + dst_row[di] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 1] = ((sg * sa + dst_row[di + 1] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 2] = ((sb * sa + dst_row[di + 2] as u32 * da_inv + half) / out_a) as u8;
                                                        dst_row[di + 3] = out_a.min(255) as u8;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            ix += cm[0];
                            iy += cm[1];
                        }
                        self.scratch_mask.clear_row(my);
                    }
                    self.mark_dirty();
                    return;
                }
                _ => {}
            }
        }
        let sampler = Sampler::new(&brush.paint, inverse);
        for my in 0..mh {
            let y = by0 + my;
            let acc_row = self.scratch_mask.row_acc(my);
            let mut sum = 0.0f32;
            for (mx, &da) in acc_row.iter().enumerate() {
                sum += da;
                let cov = if sum == 0.0 { 0.0 } else { cov_of(sum) };
                if cov <= 0.0 && !unbounded {
                    continue;
                }
                let x = bx0 + mx;
                let clip_cov = if no_clip {
                    1.0
                } else if let Some(ref c) = mask_clip {
                    c[y * w + x]
                } else if let Some((crect, cradii)) = rect_clip {
                    Self::gpu_clip_cov_at(crect, cradii, x, y)
                } else {
                    1.0
                };
                if clip_cov <= 0.0 {
                    continue;
                }
                let color = if cov > 0.0 { sampler.at(x as f32 + 0.5, y as f32 + 0.5) } else { [0.0; 4] };
                let i = (y * w + x) * 4;
                composite(&mut rgba[i..i + 4], color, cov * brush.alpha, clip_cov, brush.op);
            }
        }
        self.mark_dirty();
    }

    /// The shadow of a shape: its alpha, offset and blurred (a Gaussian with
    /// a standard deviation of half the blur, approximated by three box
    /// blurs), in the shadow colour, composited below the shape.
    fn paint_shadow(&mut self, polygons: &[Vec<Point>], rule: FillRule, brush: &Brush, inverse: Transform, shadow: Shadow) {
        let (w, h) = (self.width() as i64, self.height() as i64);
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for p in polygons.iter().flatten() {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        if !(x0 < x1 && y0 < y1) {
            return;
        }
        let sigma = shadow.blur / 2.0;
        let reach = (sigma * 3.0).ceil() as i64;
        let (ox, oy) = (shadow.offset.0.round() as i64, shadow.offset.1.round() as i64);
        // The shadow's pixels on the canvas.
        let rx0 = (x0.floor() as i64 + ox - reach).max(0);
        let ry0 = (y0.floor() as i64 + oy - reach).max(0);
        let rx1 = (x1.ceil() as i64 + ox + reach).min(w);
        let ry1 = (y1.ceil() as i64 + oy + reach).min(h);
        if rx1 <= rx0 || ry1 <= ry0 || (rx1 - rx0) * (ry1 - ry0) > 4096 * 4096 {
            return;
        }
        // Coverage over that region and the blur's reach around it, in shape space.
        let (gx0, gy0) = (rx0 - ox - reach, ry0 - oy - reach);
        let (gw, gh) = ((rx1 - rx0 + 2 * reach) as usize, (ry1 - ry0 + 2 * reach) as usize);
        let mut mask = Mask::new(gw, gh);
        let origin = pt(gx0 as f32, gy0 as f32);
        for poly in polygons {
            let shifted: Vec<Point> = poly.iter().map(|&p| p - origin).collect();
            mask.polygon(&shifted);
        }
        let mut alpha = mask.finish(rule).data;
        let sampler = Sampler::new(&brush.paint, inverse);
        let opaque = matches!(brush.paint, Paint::Color(_));
        for gy in 0..gh {
            for gx in 0..gw {
                let a = &mut alpha[gy * gw + gx];
                if *a > 0.0 {
                    let paint_alpha = if opaque { 1.0 } else { sampler.at((gx0 + gx as i64) as f32 + 0.5, (gy0 + gy as i64) as f32 + 0.5)[3] };
                    let color_alpha = if let Paint::Color(c) = brush.paint { c[3] } else { 1.0 };
                    *a *= paint_alpha * color_alpha * brush.alpha;
                }
            }
        }
        if sigma > 0.0 {
            // Three box blurs of this width approximate the Gaussian.
            let box_w = ((12.0 * sigma * sigma / 3.0 + 1.0).sqrt().round() as usize).max(1);
            for _ in 0..3 {
                box_blur(&mut alpha, gw, gh, box_w);
            }
        }
        let clip = self.effective_cpu_clip();
        let color = [shadow.color[0], shadow.color[1], shadow.color[2], 1.0];
        let unbounded = brush.op.unbounded();
        let (y_start, y_end, x_start, x_end) = if unbounded { (0, h, 0, w) } else { (ry0, ry1, rx0, rx1) };
        for y in y_start..y_end {
            for x in x_start..x_end {
                let a = if x >= rx0 && x < rx1 && y >= ry0 && y < ry1 {
                    let (gx, gy) = ((x - ox - gx0) as usize, (y - oy - gy0) as usize);
                    alpha[gy * gw + gx] * shadow.color[3]
                } else {
                    0.0
                };
                if a <= 0.0 && !unbounded {
                    continue;
                }
                let clip_cov = clip.as_ref().map_or(1.0, |c| c[(y * w + x) as usize]);
                if clip_cov <= 0.0 {
                    continue;
                }
                let i = ((y * w + x) * 4) as usize;
                composite(&mut self.image.rgba[i..i + 4], color, a, clip_cov, brush.op);
            }
        }
    }
}

/// Compute the shadow of `layer_rgba` and composite it onto `dst` using `op` and `clip`
/// (HTML Canvas 2D Drawing Model: shadow is composited with `op` first, then the shape).
fn composite_shadow_of_layer(
    dst: &mut [u8],
    layer_rgba: &[u8],
    w: usize,
    h: usize,
    shadow: Shadow,
    op: Composite,
    clip: Option<&[f32]>,
) {
    let sigma = shadow.blur / 2.0;
    let d = if sigma > 0.0 {
        ((sigma * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500)
    } else {
        0
    };
    let mut pad = if d >= 2 { (3 * (d / 2 + 1)).min(256) } else { 0 };
    if ((w + 2 * pad) as u64) * ((h + 2 * pad) as u64) > MAX_PIXELS {
        pad = 0;
    }
    let (pw, ph) = (w + 2 * pad, h + 2 * pad);
    let mut s_alpha = vec![0.0f32; pw * ph];
    for y in 0..h {
        let prow = (y + pad) * pw + pad;
        let srow = y * w;
        for x in 0..w {
            s_alpha[prow + x] = layer_rgba[(srow + x) * 4 + 3] as f32 / 255.0;
        }
    }
    if d >= 2 {
        svg_gaussian_blur_f32(&mut s_alpha, pw, ph, sigma, sigma);
    }
    let (ox, oy) = (shadow.offset.0.round() as i64, shadow.offset.1.round() as i64);
    let sc = [shadow.color[0], shadow.color[1], shadow.color[2], 1.0];
    let pad_i = pad as i64;
    let unbounded = op.unbounded();
    for y in 0..h {
        let sy = y as i64 - oy + pad_i;
        let sy_in = sy >= 0 && sy < ph as i64;
        for x in 0..w {
            let a = if sy_in {
                let sx = x as i64 - ox + pad_i;
                if sx >= 0 && sx < pw as i64 {
                    s_alpha[sy as usize * pw + sx as usize] * shadow.color[3]
                } else {
                    0.0
                }
            } else {
                0.0
            };
            if a <= 0.0 && !unbounded {
                continue;
            }
            let clip_cov = clip.map_or(1.0, |c| c[y * w + x]);
            if clip_cov <= 0.0 {
                continue;
            }
            let i = (y * w + x) * 4;
            composite(&mut dst[i..i + 4], sc, a, clip_cov, op);
        }
    }
}

/// Composite a finished layer bitmap onto `dst` in device coordinates (identity
/// transform), applying `layer_filter`, `parent_filters`, `shadow`, `alpha`,
/// `op`, and `clip` in Canvas 2D Layers spec order.
#[allow(clippy::too_many_arguments)]
fn composite_layer_onto(
    dst: &mut [u8],
    w: usize,
    h: usize,
    layer_rgba: &mut [u8],
    layer_filter: &[CanvasFilterOp],
    parent_filters: &[CanvasFilterOp],
    shadow: Option<Shadow>,
    alpha: f32,
    op: Composite,
    clip: Option<&[f32]>,
) {
    if w == 0 || h == 0 || dst.len() < w * h * 4 || layer_rgba.len() < w * h * 4 {
        return;
    }
    let unbounded = op.unbounded();
    if !(alpha > 0.0) && !unbounded {
        return;
    }
    if !layer_filter.is_empty() {
        apply_canvas_filters(layer_rgba, w, h, layer_filter);
    }
    if alpha < 1.0 {
        for px in layer_rgba.chunks_exact_mut(4) {
            if px[3] > 0 {
                px[3] = ((px[3] as f32 * alpha) + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    if !parent_filters.is_empty() {
        apply_canvas_filters(layer_rgba, w, h, parent_filters);
    }
    if let Some(shadow) = shadow {
        composite_shadow_of_layer(dst, layer_rgba, w, h, shadow, op, clip);
    }
    if op == Composite::SourceOver && clip.is_none() {
        let len = w * h * 4;
        let mut i = 0;
        while i < len {
            let la = layer_rgba[i + 3];
            if la == 255 {
                dst[i] = layer_rgba[i];
                dst[i + 1] = layer_rgba[i + 1];
                dst[i + 2] = layer_rgba[i + 2];
                dst[i + 3] = 255;
            } else if la > 0 {
                let da = dst[i + 3] as u32;
                if da == 0 {
                    dst[i] = layer_rgba[i];
                    dst[i + 1] = layer_rgba[i + 1];
                    dst[i + 2] = layer_rgba[i + 2];
                    dst[i + 3] = la;
                } else {
                    let sa = la as u32;
                    let inv_sa = 255 - sa;
                    let out_a = sa * 255 + da * inv_sa;
                    let out_a_u8 = ((out_a + 127) / 255) as u8;
                    if out_a_u8 == 0 {
                        dst[i..i + 4].fill(0);
                    } else {
                        let half = out_a / 2;
                        dst[i] = ((layer_rgba[i] as u32 * sa * 255 + dst[i] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[i + 1] = ((layer_rgba[i + 1] as u32 * sa * 255 + dst[i + 1] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[i + 2] = ((layer_rgba[i + 2] as u32 * sa * 255 + dst[i + 2] as u32 * da * inv_sa + half) / out_a) as u8;
                        dst[i + 3] = out_a_u8;
                    }
                }
            }
            i += 4;
        }
        return;
    }
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let la = layer_rgba[i + 3] as f32 / 255.0;
            if la <= 0.0 && !unbounded {
                continue;
            }
            let clip_cov = clip.map_or(1.0, |c| c[y * w + x]);
            if clip_cov <= 0.0 {
                continue;
            }
            let color = [
                layer_rgba[i] as f32 / 255.0,
                layer_rgba[i + 1] as f32 / 255.0,
                layer_rgba[i + 2] as f32 / 255.0,
                la,
            ];
            composite(&mut dst[i..i + 4], color, 1.0, clip_cov, op);
        }
    }
}

/// Three box blurs approximating a Gaussian per Filter Effects Level 1 §9.7
/// (exact match to SVG `<feGaussianBlur>` / `<feDropShadow>`).
fn svg_gaussian_blur_f32(data: &mut [f32], w: usize, h: usize, sx: f32, sy: f32) {
    let mut line = Vec::new();
    let mut pass = |d: usize, r: usize, horizontal: bool, data: &mut [f32]| {
        let (len, count) = if horizontal { (w, h) } else { (h, w) };
        if d < 2 || len == 0 {
            return;
        }
        let inv = 1.0 / d as f32;
        for c in 0..count {
            line.clear();
            if horizontal {
                let row = c * w;
                line.extend_from_slice(&data[row..row + w]);
            } else {
                line.extend((0..h).map(|y| data[y * w + c]));
            }
            let init_end = d.saturating_sub(r).min(len);
            let mut sum: f32 = line[..init_end].iter().sum();
            for i in 0..len {
                let idx = if horizontal { c * w + i } else { i * w + c };
                data[idx] = sum * inv;
                if i >= r && i - r < len {
                    sum -= line[i - r];
                }
                let enter = i + d;
                if enter >= r && enter - r < len {
                    sum += line[enter - r];
                }
            }
        }
    };
    let box_size = |s: f32| ((s.max(0.0) * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500);
    for (d, horizontal) in [(box_size(sx), true), (box_size(sy), false)] {
        if d < 2 {
            continue;
        }
        if d % 2 == 1 {
            for _ in 0..3 {
                pass(d, d / 2, horizontal, data);
            }
        } else {
            pass(d, d / 2, horizontal, data);
            pass(d, d / 2 - 1, horizontal, data);
            pass(d + 1, d / 2, horizontal, data);
        }
    }
}

/// A box blur of width `size` along rows, then columns.
fn box_blur(data: &mut [f32], w: usize, h: usize, size: usize) {
    box_blur_xy(data, w, h, size, size);
}

/// A separable box blur of width `size_x` along rows and `size_y` along columns.
fn box_blur_xy(data: &mut [f32], w: usize, h: usize, size_x: usize, size_y: usize) {
    let mut line = Vec::new();
    let mut run = |get: &dyn Fn(usize) -> usize, len: usize, size: usize, data: &mut [f32]| {
        if size <= 1 || len == 0 {
            return;
        }
        let (before, after) = ((size - 1) / 2, size / 2);
        line.clear();
        line.extend((0..len).map(|i| data[get(i)]));
        let mut sum: f32 = line.iter().take(after.min(len)).sum();
        for i in 0..len {
            if i + after < len {
                sum += line[i + after];
            }
            if i > before {
                sum -= line[i - before - 1];
            }
            data[get(i)] = sum / size as f32;
        }
    };
    if size_x > 1 {
        for y in 0..h {
            run(&|i| y * w + i, w, size_x, data);
        }
    }
    if size_y > 1 {
        for x in 0..w {
            run(&|i| i * w + x, h, size_y, data);
        }
    }
}

/// True if `(x, y)` lies on any non-degenerate edge of the closed polygons (within epsilon).
fn point_on_edges<'a>(polygons: impl Iterator<Item = &'a [Point]>, x: f32, y: f32) -> bool {
    const EPS2: f32 = 1e-6;
    for points in polygons {
        let n = points.len();
        if n < 2 {
            continue;
        }
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            let (abx, aby) = (b.x - a.x, b.y - a.y);
            let len2 = abx * abx + aby * aby;
            if len2 <= 1e-12 {
                continue;
            }
            let (apx, apy) = (x - a.x, y - a.y);
            let t = ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0);
            let (dx, dy) = (apx - t * abx, apy - t * aby);
            if dx * dx + dy * dy <= EPS2 {
                return true;
            }
        }
    }
    false
}

/// The winding number of closed polygons around a point, and how many
/// edges a ray to its right crosses.
fn winding<'a>(polygons: impl Iterator<Item = &'a [Point]>, x: f32, y: f32) -> (i32, u32) {
    let (mut winding, mut crossings) = (0, 0);
    for points in polygons {
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            if (a.y <= y) != (b.y <= y) {
                let cx = a.x + (y - a.y) / (b.y - a.y) * (b.x - a.x);
                if cx > x {
                    crossings += 1;
                    winding += if b.y > a.y { 1 } else { -1 };
                }
            }
        }
    }
    (winding, crossings)
}

fn map_seg(s: Seg, t: Transform) -> Seg {
    match s {
        Seg::Move(p) => Seg::Move(t.apply(p)),
        Seg::Line(p) => Seg::Line(t.apply(p)),
        Seg::Quad(c, p) => Seg::Quad(t.apply(c), t.apply(p)),
        Seg::Cubic(a, b, p) => Seg::Cubic(t.apply(a), t.apply(b), t.apply(p)),
        Seg::ArcSub(a, b, p) => Seg::ArcSub(t.apply(a), t.apply(b), t.apply(p)),
        Seg::Close => Seg::Close,
    }
}

/// Paint colours at device pixels.
struct Sampler<'a> {
    paint: &'a Paint,
    inverse: Transform,
}

impl<'a> Sampler<'a> {
    fn new(paint: &'a Paint, inverse: Transform) -> Sampler<'a> {
        Sampler { paint, inverse }
    }

    fn at(&self, x: f32, y: f32) -> Rgba {
        let user = || self.inverse.apply(pt(x, y));
        match self.paint {
            Paint::Color(c) => *c,
            Paint::Linear { from, to, stops } => {
                let d = *to - *from;
                let len2 = d.dot(d);
                if len2 <= 0.0 {
                    return [0.0; 4];
                }
                stop_color(stops, (user() - *from).dot(d) / len2)
            }
            Paint::Radial { c0, r0, c1, r1, stops } => match radial_t(*c0, *r0, *c1, *r1, user()) {
                Some(t) => stop_color(stops, t),
                None => [0.0; 4],
            },
            Paint::Conic { center, angle, stops } => {
                let p = user() - *center;
                let a = p.y.atan2(p.x) - angle;
                stop_color(stops, (a / TAU).rem_euclid(1.0))
            }
            Paint::Image { image, to_image, repeat, smooth, clamp } => {
                let p = to_image.apply(user());
                sample_image(image, p, *repeat, *smooth, *clamp)
            }
        }
    }
}

/// The colour at `t` along gradient stops (sorted by offset, in the order
/// they were added), padded at both ends; interpolated without premultiplying.
fn stop_color(stops: &[(f32, Rgba)], t: f32) -> Rgba {
    let Some(first) = stops.first() else { return [0.0; 4] };
    if !t.is_finite() || t <= first.0 {
        return first.1;
    }
    for pair in stops.windows(2) {
        let ((o0, c0), (o1, c1)) = (pair[0], pair[1]);
        if t < o1 {
            let k = if o1 > o0 { (t - o0) / (o1 - o0) } else { 1.0 };
            return [0, 1, 2, 3].map(|i| c0[i] + (c1[i] - c0[i]) * k);
        }
    }
    stops[stops.len() - 1].1
}

/// The `ω` of a two-circle radial gradient at `p`: the largest one whose
/// circle passes through `p` with a non-negative radius.
fn radial_t(c0: Point, r0: f32, c1: Point, r1: f32, p: Point) -> Option<f32> {
    if c0 == c1 && r0 == r1 {
        return None;
    }
    let cd = c1 - c0;
    let dr = r1 - r0;
    let pd = p - c0;
    let a = cd.dot(cd) - dr * dr;
    let b = pd.dot(cd) + r0 * dr;
    let c = pd.dot(pd) - r0 * r0;
    let ok = |w: f32| r0 + w * dr >= 0.0;
    if a.abs() < 1e-6 {
        if b.abs() < 1e-9 {
            return None;
        }
        let w = c / (2.0 * b);
        return ok(w).then_some(w);
    }
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    let s = disc.sqrt();
    let (w1, w2) = ((b + s) / a, (b - s) / a);
    let (hi, lo) = if w1 > w2 { (w1, w2) } else { (w2, w1) };
    if ok(hi) {
        Some(hi)
    } else if ok(lo) {
        Some(lo)
    } else {
        None
    }
}

fn pixel(image: &Image, x: i64, y: i64) -> Rgba {
    let i = ((y * image.width as i64 + x) * 4) as usize;
    let px = &image.rgba[i..i + 4];
    [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0, px[3] as f32 / 255.0]
}

fn sample_image(image: &Image, p: Point, repeat: (bool, bool), smooth: bool, clamp: Option<[f32; 4]>) -> Rgba {
    let (w, h) = (image.width as i64, image.height as i64);
    if w == 0 || h == 0 || !(p.x.is_finite() && p.y.is_finite()) {
        return [0.0; 4];
    }
    let [lx0, ly0, lx1, ly1] = clamp.map_or([0, 0, w, h], |c| [c[0].floor() as i64, c[1].floor() as i64, c[2].ceil() as i64, c[3].ceil() as i64]);
    // A texel index, wrapped or clamped; None outside a non-repeating image.
    let fix = |v: i64, lo: i64, hi: i64, size: i64, rep: bool| -> Option<i64> {
        if rep {
            Some(v.rem_euclid(size))
        } else {
            Some(v.clamp(lo.max(0), (hi - 1).min(size - 1)))
        }
    };
    if !repeat.0 && (p.x < lx0 as f32 || p.x >= lx1 as f32) || !repeat.1 && (p.y < ly0 as f32 || p.y >= ly1 as f32) {
        return [0.0; 4];
    }
    if !smooth {
        let (Some(x), Some(y)) = (fix(p.x.floor() as i64, lx0, lx1, w, repeat.0), fix(p.y.floor() as i64, ly0, ly1, h, repeat.1)) else { return [0.0; 4] };
        return pixel(image, x, y);
    }
    // Bilinear, on premultiplied colours.
    let (fx, fy) = (p.x - 0.5, p.y - 0.5);
    let (ix, iy) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - ix, fy - iy);
    let mut acc = [0.0f32; 4];
    for (dy, wy) in [(0, 1.0 - ty), (1, ty)] {
        for (dx, wx) in [(0, 1.0 - tx), (1, tx)] {
            let k = wx * wy;
            if k <= 0.0 {
                continue;
            }
            let (Some(x), Some(y)) = (fix(ix as i64 + dx, lx0, lx1, w, repeat.0), fix(iy as i64 + dy, ly0, ly1, h, repeat.1)) else { continue };
            let c = pixel(image, x, y);
            acc[0] += c[0] * c[3] * k;
            acc[1] += c[1] * c[3] * k;
            acc[2] += c[2] * c[3] * k;
            acc[3] += c[3] * k;
        }
    }
    if acc[3] <= 0.0 {
        return [0.0; 4];
    }
    [acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3], acc[3]]
}

/// Fast division-free `SourceOver` compositing onto straight RGBA when `dst[3]`
/// is 0 or 255, falling back to exact straight-alpha float blending for
/// semi-transparent destinations.
/// SIMD-accelerated `SourceOver` span blend for a constant color and alpha.
/// Blends 4 opaque-destination pixels per SSE2 iteration on x86-64 using exact
/// 8-bit `/255` arithmetic, falling back to `source_over_pixel_fast` whenever
/// any pixel in the 4-pixel group has `dst[3] != 255`.
#[inline]
fn blend_solid_span_fast(span: &mut [u8], color: Rgba, src_u8: [u8; 3], sa: f32) {
    let a_u8 = (sa * 255.0 + 0.5) as u32;
    if a_u8 == 0 {
        return;
    }
    if a_u8 >= 255 {
        let px = [src_u8[0], src_u8[1], src_u8[2], 255];
        let px32 = u32::from_ne_bytes(px);
        let (pre, mid, suf) = unsafe { span.align_to_mut::<u32>() };
        if pre.is_empty() && suf.is_empty() {
            mid.fill(px32);
        } else {
            for dst in span.chunks_exact_mut(4) {
                dst.copy_from_slice(&px);
            }
        }
        return;
    }
    let mut offset = 0usize;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let n_chunks = span.len() / 16;
        if n_chunks > 0 {
            let a = a_u8 as u16;
            let inv = 255 - a;
            unsafe {
                let zero = _mm_setzero_si128();
                let ff = _mm_set1_epi8(-1i8);
                let v_inv = _mm_set1_epi16(inv as i16);
                let sr = (src_u8[0] as u16 * a + 128) as i16;
                let sg = (src_u8[1] as u16 * a + 128) as i16;
                let sb = (src_u8[2] as u16 * a + 128) as i16;
                let sa_lane = (255u16 * a + 128) as i16;
                let v_src = _mm_set_epi16(sa_lane, sb, sg, sr, sa_lane, sb, sg, sr);
                let src_px32 = u32::from_ne_bytes([src_u8[0], src_u8[1], src_u8[2], a_u8 as u8]) as i32;
                let v_src_px = _mm_set1_epi32(src_px32);
                let mut last_da: u8 = 0;
                let mut last_v_inv = zero;
                let mut last_v_src = zero;
                let ptr = span.as_mut_ptr();
                for c in 0..n_chunks {
                    let p = ptr.add(c * 16);
                    let d = _mm_loadu_si128(p as *const __m128i);
                    let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(d, ff));
                    if (mask & 0x8888) == 0x8888 {
                        let lo = _mm_unpacklo_epi8(d, zero);
                        let hi = _mm_unpackhi_epi8(d, zero);
                        let t_lo = _mm_add_epi16(_mm_mullo_epi16(lo, v_inv), v_src);
                        let t_hi = _mm_add_epi16(_mm_mullo_epi16(hi, v_inv), v_src);
                        let r_lo = _mm_srli_epi16::<8>(_mm_add_epi16(t_lo, _mm_srli_epi16::<8>(t_lo)));
                        let r_hi = _mm_srli_epi16::<8>(_mm_add_epi16(t_hi, _mm_srli_epi16::<8>(t_hi)));
                        let out = _mm_packus_epi16(r_lo, r_hi);
                        _mm_storeu_si128(p as *mut __m128i, out);
                    } else {
                        let zmask = _mm_movemask_epi8(_mm_cmpeq_epi8(d, zero));
                        if (zmask & 0x8888) == 0x8888 {
                            _mm_storeu_si128(p as *mut __m128i, v_src_px);
                        } else {
                            let d0 = *p.add(3);
                            if d0 != 0 && d0 != 255 && d0 == *p.add(7) && d0 == *p.add(11) && d0 == *p.add(15) {
                                if d0 != last_da {
                                    last_da = d0;
                                    let out_a_255 = a_u8 * 255 + (d0 as u32) * (255 - a_u8);
                                    let w_src = ((a_u8 * 255 * 255 + (out_a_255 >> 1)) / out_a_255).min(255) as u16;
                                    let w_dst = (255 - w_src) as i16;
                                    let out_a = ((out_a_255 + 127) / 255).min(255) as u16;
                                    last_v_inv = _mm_set_epi16(0, w_dst, w_dst, w_dst, 0, w_dst, w_dst, w_dst);
                                    let tr = (src_u8[0] as u16 * w_src + 128) as i16;
                                    let tg = (src_u8[1] as u16 * w_src + 128) as i16;
                                    let tb = (src_u8[2] as u16 * w_src + 128) as i16;
                                    let ta = (out_a * 255 + 128) as i16;
                                    last_v_src = _mm_set_epi16(ta, tb, tg, tr, ta, tb, tg, tr);
                                }
                                let lo = _mm_unpacklo_epi8(d, zero);
                                let hi = _mm_unpackhi_epi8(d, zero);
                                let t_lo = _mm_add_epi16(_mm_mullo_epi16(lo, last_v_inv), last_v_src);
                                let t_hi = _mm_add_epi16(_mm_mullo_epi16(hi, last_v_inv), last_v_src);
                                let r_lo = _mm_srli_epi16::<8>(_mm_add_epi16(t_lo, _mm_srli_epi16::<8>(t_lo)));
                                let r_hi = _mm_srli_epi16::<8>(_mm_add_epi16(t_hi, _mm_srli_epi16::<8>(t_hi)));
                                let out = _mm_packus_epi16(r_lo, r_hi);
                                _mm_storeu_si128(p as *mut __m128i, out);
                            } else {
                                for k in 0..4 {
                                    let s = std::slice::from_raw_parts_mut(p.add(k * 4), 4);
                                    source_over_pixel_fast(s, color, src_u8, sa);
                                }
                            }
                        }
                    }
                }
            }
            offset = n_chunks * 16;
        }
    }
    let a32 = (sa * 65536.0 + 0.5) as u32;
    let inv32 = 65536 - a32;
    let sr32 = src_u8[0] as u32 * a32 + 32768;
    let sg32 = src_u8[1] as u32 * a32 + 32768;
    let sb32 = src_u8[2] as u32 * a32 + 32768;
    for dst in span[offset..].chunks_exact_mut(4) {
        if dst[3] == 255 {
            dst[0] = ((sr32 + dst[0] as u32 * inv32) >> 16) as u8;
            dst[1] = ((sg32 + dst[1] as u32 * inv32) >> 16) as u8;
            dst[2] = ((sb32 + dst[2] as u32 * inv32) >> 16) as u8;
        } else {
            source_over_pixel_fast(dst, color, src_u8, sa);
        }
    }
}

#[inline(always)]
fn source_over_pixel_fast(dst: &mut [u8], src: Rgba, src_u8: [u8; 3], sa: f32) {
    if sa >= 1.0 {
        dst[0] = src_u8[0];
        dst[1] = src_u8[1];
        dst[2] = src_u8[2];
        dst[3] = 255;
        return;
    }
    let da_u8 = dst[3];
    if da_u8 == 0 {
        let a_u8 = (sa * 255.0 + 0.5) as u8;
        if a_u8 == 0 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
        } else {
            dst[0] = src_u8[0];
            dst[1] = src_u8[1];
            dst[2] = src_u8[2];
            dst[3] = a_u8;
        }
        return;
    }
    if da_u8 == 255 {
        let a = (sa * 65536.0 + 0.5) as u32;
        let inv = 65536 - a;
        dst[0] = ((src_u8[0] as u32 * a + dst[0] as u32 * inv + 32768) >> 16) as u8;
        dst[1] = ((src_u8[1] as u32 * a + dst[1] as u32 * inv + 32768) >> 16) as u8;
        dst[2] = ((src_u8[2] as u32 * a + dst[2] as u32 * inv + 32768) >> 16) as u8;
        return;
    }
    let inv_sa = 1.0 - sa;
    let da = da_u8 as f32 * (1.0 / 255.0);
    let ra = (sa + inv_sa * da).min(1.0);
    let inv_ra = 255.0 / ra;
    let f = inv_sa * da * (1.0 / 255.0);
    dst[0] = ((src[0] * sa + dst[0] as f32 * f).min(1.0) * inv_ra + 0.5).min(255.0) as u8;
    dst[1] = ((src[1] * sa + dst[1] as f32 * f).min(1.0) * inv_ra + 0.5).min(255.0) as u8;
    dst[2] = ((src[2] * sa + dst[2] as f32 * f).min(1.0) * inv_ra + 0.5).min(255.0) as u8;
    dst[3] = (ra * 255.0 + 0.5) as u8;
}

/// Fast `SourceOver` compositing given integer source alpha `a` in `0..=255`.
#[inline(always)]
fn source_over_u8(dst: &mut [u8], src: Rgba, src_u8: [u8; 3], a: u32) {
    if a == 0 {
        return;
    }
    if a >= 255 {
        dst[0] = src_u8[0];
        dst[1] = src_u8[1];
        dst[2] = src_u8[2];
        dst[3] = 255;
        return;
    }
    let da_u8 = dst[3];
    if da_u8 == 0 {
        dst[0] = src_u8[0];
        dst[1] = src_u8[1];
        dst[2] = src_u8[2];
        dst[3] = a as u8;
        return;
    }
    if da_u8 == 255 {
        let inv = 255 - a;
        let r = src_u8[0] as u32 * a + dst[0] as u32 * inv + 128;
        let g = src_u8[1] as u32 * a + dst[1] as u32 * inv + 128;
        let b = src_u8[2] as u32 * a + dst[2] as u32 * inv + 128;
        dst[0] = ((r + (r >> 8)) >> 8) as u8;
        dst[1] = ((g + (g >> 8)) >> 8) as u8;
        dst[2] = ((b + (b >> 8)) >> 8) as u8;
        return;
    }
    source_over_pixel_fast(dst, src, src_u8, a as f32 * (1.0 / 255.0));
}

struct CachedGlyph {
    advance: f32,
    bx0: i32,
    by0: i32,
    bw: usize,
    bh: usize,
    cov: Vec<u8>,
}

struct AsciiFontTable {
    key: (u32, bool, bool),
    glyphs: Box<[Option<CachedGlyph>; 128]>,
}

thread_local! {
    static ASCII_GLYPH_TABLES: std::cell::RefCell<Vec<AsciiFontTable>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static FONT_METRICS_CACHE: std::cell::RefCell<std::collections::HashMap<(u32, bool, bool), (f32, f32)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn cached_font_metrics(size_q: u32, size: f32, bold: bool, mono: bool) -> (f32, f32) {
    FONT_METRICS_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if let Some(&m) = map.get(&(size_q, bold, mono)) {
            return m;
        }
        let m = geo::font_metrics(size, bold, mono);
        if map.len() >= 128 {
            map.clear();
        }
        map.insert((size_q, bold, mono), m);
        m
    })
}

fn with_ascii_font_table<R>(size_q: u32, _size: f32, bold: bool, mono: bool, f: impl FnOnce(&mut [Option<CachedGlyph>; 128]) -> R) -> R {
    ASCII_GLYPH_TABLES.with(|c| {
        let mut tables = c.borrow_mut();
        let key = (size_q, bold, mono);
        let idx = if let Some(pos) = tables.iter().position(|t| t.key == key) {
            if pos > 0 {
                let t = tables.remove(pos);
                tables.insert(0, t);
            }
            0
        } else {
            if tables.len() >= 16 {
                tables.pop();
            }
            tables.insert(0, AsciiFontTable { key, glyphs: Box::new(std::array::from_fn(|_| None)) });
            0
        };
        f(&mut tables[idx].glyphs)
    })
}

fn get_or_rasterize_ascii_glyph<'a>(
    table: &'a mut [Option<CachedGlyph>; 128],
    b: u8,
    size: f32,
    bold: bool,
    mono: bool,
) -> &'a CachedGlyph {
    let slot = &mut table[(b & 0x7F) as usize];
    if slot.is_none() {
        let buf = [b];
        let s = std::str::from_utf8(&buf).unwrap_or(" ");
        let (segs, advance) = geo::text_outline(s, size, bold, mono);
        let polygons: Vec<Vec<Point>> = geo::flatten(&segs, TOLERANCE).into_iter().map(|l| l.points).collect();
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for p in polygons.iter().flatten() {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        let glyph = if x0 < x1 && y0 < y1 {
            let bx0 = x0.floor() as i32;
            let by0 = y0.floor() as i32;
            let bw = (x1.ceil() as i32 - bx0).max(0) as usize;
            let bh = (y1.ceil() as i32 - by0).max(0) as usize;
            let mut mask = Mask::new(bw, bh);
            let off = pt(bx0 as f32, by0 as f32);
            for poly in &polygons {
                let shifted: Vec<Point> = poly.iter().map(|&p| p - off).collect();
                mask.polygon(&shifted);
            }
            let cov = mask
                .finish(FillRule::NonZero)
                .data
                .into_iter()
                .map(|c| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
                .collect();
            CachedGlyph { advance, bx0, by0, bw, bh, cov }
        } else {
            CachedGlyph { advance, bx0: 0, by0: 0, bw: 0, bh: 0, cov: Vec::new() }
        };
        *slot = Some(glyph);
    }
    slot.as_ref().unwrap()
}

#[inline]
fn blend_lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

#[inline]
fn blend_sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

#[inline]
fn blend_clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = blend_lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 && l > n {
        let inv = l / (l - n);
        c = [l + (c[0] - l) * inv, l + (c[1] - l) * inv, l + (c[2] - l) * inv];
    }
    if x > 1.0 && x > l {
        let inv = (1.0 - l) / (x - l);
        c = [l + (c[0] - l) * inv, l + (c[1] - l) * inv, l + (c[2] - l) * inv];
    }
    c
}

#[inline]
fn blend_set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - blend_lum(c);
    blend_clip_color([c[0] + d, c[1] + d, c[2] + d])
}

#[inline]
fn blend_set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    if c[idx[0]] > c[idx[1]] { idx.swap(0, 1); }
    if c[idx[1]] > c[idx[2]] { idx.swap(1, 2); }
    if c[idx[0]] > c[idx[1]] { idx.swap(0, 1); }
    let (lo, mid, hi) = (idx[0], idx[1], idx[2]);
    let mut out = [0.0f32; 3];
    if c[hi] > c[lo] {
        out[mid] = ((c[mid] - c[lo]) * s) / (c[hi] - c[lo]);
        out[hi] = s;
    }
    out
}

#[inline]
fn hard_light_chan(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        cb * (2.0 * cs)
    } else {
        let s2 = 2.0 * cs - 1.0;
        cb + s2 - cb * s2
    }
}

fn composite(dst: &mut [u8], src: Rgba, alpha: f32, clip: f32, op: Composite) {
    if matches!(op, Composite::SourceOver) {
        let sa = (src[3] * alpha).clamp(0.0, 1.0) * clip;
        if sa <= 0.0 {
            return;
        }
        let src_u8 = [
            (src[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (src[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
            (src[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        ];
        source_over_pixel_fast(dst, src, src_u8, sa);
        return;
    }
    let sa = (src[3] * alpha).clamp(0.0, 1.0);
    let s = [src[0] * sa, src[1] * sa, src[2] * sa];
    let da = dst[3] as f32 / 255.0;
    let dc = [dst[0] as f32 / 255.0, dst[1] as f32 / 255.0, dst[2] as f32 / 255.0];
    let d = [dc[0] * da, dc[1] * da, dc[2] * da];
    let (fa, fb) = match op {
        Composite::Clear => (0.0, 0.0),
        Composite::SourceOver
        | Composite::Multiply
        | Composite::Screen
        | Composite::Overlay
        | Composite::Darken
        | Composite::Lighten
        | Composite::ColorDodge
        | Composite::ColorBurn
        | Composite::HardLight
        | Composite::SoftLight
        | Composite::Difference
        | Composite::Exclusion
        | Composite::Hue
        | Composite::Saturation
        | Composite::Color
        | Composite::Luminosity => (1.0, 1.0 - sa),
        Composite::SourceIn => (da, 0.0),
        Composite::SourceOut => (1.0 - da, 0.0),
        Composite::SourceAtop => (da, 1.0 - sa),
        Composite::DestinationOver => (1.0 - da, 1.0),
        Composite::DestinationIn => (0.0, sa),
        Composite::DestinationOut => (0.0, 1.0 - sa),
        Composite::DestinationAtop => (1.0 - da, sa),
        Composite::Lighter => (1.0, 1.0),
        Composite::Copy => (1.0, 0.0),
        Composite::Xor => (1.0 - da, 1.0 - sa),
    };
    let cs3 = [src[0], src[1], src[2]];
    let blended: [f32; 3] = match op {
        Composite::Multiply => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * (cs3[i] * dc[i]))),
        Composite::Screen => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * (cs3[i] + dc[i] - cs3[i] * dc[i]))),
        Composite::Overlay => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * hard_light_chan(cs3[i], dc[i]))),
        Composite::Darken => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * cs3[i].min(dc[i]))),
        Composite::Lighten => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * cs3[i].max(dc[i]))),
        Composite::ColorDodge => [0, 1, 2].map(|i| {
            let (cb, cs) = (dc[i], cs3[i]);
            let b = if cb == 0.0 { 0.0 } else if cs >= 1.0 { 1.0 } else { (cb / (1.0 - cs)).min(1.0) };
            sa * ((1.0 - da) * cs + da * b)
        }),
        Composite::ColorBurn => [0, 1, 2].map(|i| {
            let (cb, cs) = (dc[i], cs3[i]);
            let b = if cb >= 1.0 { 1.0 } else if cs == 0.0 { 0.0 } else { 1.0 - ((1.0 - cb) / cs).min(1.0) };
            sa * ((1.0 - da) * cs + da * b)
        }),
        Composite::HardLight => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * hard_light_chan(dc[i], cs3[i]))),
        Composite::SoftLight => [0, 1, 2].map(|i| {
            let (cb, cs) = (dc[i], cs3[i]);
            let b = if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let dv = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                cb + (2.0 * cs - 1.0) * (dv - cb)
            };
            sa * ((1.0 - da) * cs + da * b)
        }),
        Composite::Difference => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * (dc[i] - cs3[i]).abs())),
        Composite::Exclusion => [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * (dc[i] + cs3[i] - 2.0 * dc[i] * cs3[i]))),
        Composite::Hue => {
            let b = blend_set_lum(blend_set_sat(cs3, blend_sat(dc)), blend_lum(dc));
            [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * b[i]))
        }
        Composite::Saturation => {
            let b = blend_set_lum(blend_set_sat(dc, blend_sat(cs3)), blend_lum(dc));
            [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * b[i]))
        }
        Composite::Color => {
            let b = blend_set_lum(cs3, blend_lum(dc));
            [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * b[i]))
        }
        Composite::Luminosity => {
            let b = blend_set_lum(dc, blend_lum(cs3));
            [0, 1, 2].map(|i| sa * ((1.0 - da) * cs3[i] + da * b[i]))
        }
        _ => s,
    };
    let mut ra = (fa * sa + fb * da).min(1.0);
    let mut rc = [0, 1, 2].map(|i| (fa * blended[i] + fb * d[i]).min(1.0));
    if clip < 1.0 {
        ra = da + (ra - da) * clip;
        for i in 0..3 {
            rc[i] = d[i] + (rc[i] - d[i]) * clip;
        }
    }
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    if ra <= 0.0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    dst[0] = to_u8(rc[0] / ra);
    dst[1] = to_u8(rc[1] / ra);
    dst[2] = to_u8(rc[2] / ra);
    dst[3] = to_u8(ra);
}

/// An RGBA image as a PNG file.
pub fn encode_png(image: &Image) -> Vec<u8> {
    let (w, h) = (image.width as usize, image.height as usize);
    let mut raw = Vec::with_capacity((w * 4 + 1) * h);
    for row in 0..h {
        raw.push(0); // filter: none
        raw.extend_from_slice(&image.rgba[row * w * 4..(row + 1) * w * 4]);
    }
    let zlib = slop_deflate::zlib_compress(&raw);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&image.width.to_be_bytes());
    ihdr.extend_from_slice(&image.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", &ihdr[..]), (b"IDAT", &zlib[..]), (b"IEND", &[][..])] {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = png.len();
        png.extend_from_slice(kind);
        png.extend_from_slice(data);
        let crc = slop_deflate::crc32(&png[start..]);
        png.extend_from_slice(&crc.to_be_bytes());
    }
    png
}

fn build_transfer_lut(func: &TransferFunc) -> [u8; 256] {
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let c = i as f32 / 255.0;
        let out = match func {
            TransferFunc::Identity => c,
            TransferFunc::Table(vals) => {
                if vals.is_empty() {
                    c
                } else if vals.len() == 1 {
                    vals[0]
                } else if c >= 1.0 {
                    vals[vals.len() - 1]
                } else {
                    let n = (vals.len() - 1) as f32;
                    let scaled = c * n;
                    let k = (scaled.floor() as usize).min(vals.len() - 2);
                    let frac = scaled - k as f32;
                    vals[k] + frac * (vals[k + 1] - vals[k])
                }
            }
            TransferFunc::Discrete(vals) => {
                if vals.is_empty() {
                    c
                } else if c >= 1.0 {
                    vals[vals.len() - 1]
                } else {
                    let k = ((c * vals.len() as f32).floor() as usize).min(vals.len() - 1);
                    vals[k]
                }
            }
            TransferFunc::Linear { slope, intercept } => slope * c + intercept,
            TransferFunc::Gamma { amplitude, exponent, offset } => amplitude * c.powf(*exponent) + offset,
        };
        *slot = (out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    lut
}

/// Apply a chain of CSS / `CanvasFilter` functions in place to a straight-RGBA layer.
fn apply_canvas_filters(rgba: &mut [u8], w: usize, h: usize, filters: &[CanvasFilterOp]) {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    for f in filters {
        match f {
            CanvasFilterOp::Blur(_) | CanvasFilterOp::BlurXY(_, _) => {
                let (sx, sy) = match *f {
                    CanvasFilterOp::Blur(px) => (px, px),
                    CanvasFilterOp::BlurXY(sx, sy) => (sx, sy),
                    _ => unreachable!(),
                };
                if sx > 0.0 || sy > 0.0 {
                    let dx_box = ((sx.max(0.0) * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500);
                    let dy_box = ((sy.max(0.0) * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500);
                    if dx_box >= 2 || dy_box >= 2 {
                        let mut min_x = w;
                        let mut min_y = h;
                        let mut max_x = 0usize;
                        let mut max_y = 0usize;
                        for y in 0..h {
                            let row = &rgba[y * w * 4..(y + 1) * w * 4];
                            for x in 0..w {
                                if row[x * 4 + 3] != 0 {
                                    if x < min_x { min_x = x; }
                                    if x + 1 > max_x { max_x = x + 1; }
                                    if y < min_y { min_y = y; }
                                    if y + 1 > max_y { max_y = y + 1; }
                                }
                            }
                        }
                        if min_x >= max_x || min_y >= max_y {
                            continue;
                        }
                        let mut pad_x = if dx_box >= 2 { (3 * (dx_box / 2 + 1)).min(256) } else { 0 };
                        let mut pad_y = if dy_box >= 2 { (3 * (dy_box / 2 + 1)).min(256) } else { 0 };
                        let rx0 = min_x.saturating_sub(pad_x);
                        let ry0 = min_y.saturating_sub(pad_y);
                        let rx1 = (max_x + pad_x).min(w);
                        let ry1 = (max_y + pad_y).min(h);
                        let rw = rx1 - rx0;
                        let rh = ry1 - ry0;
                        if ((rw + 2 * pad_x) as u64) * ((rh + 2 * pad_y) as u64) > MAX_PIXELS {
                            pad_x = 0;
                            pad_y = 0;
                        }
                        let (pw, ph) = (rw + 2 * pad_x, rh + 2 * pad_y);
                        let mut ch = [vec![0.0f32; pw * ph], vec![0.0f32; pw * ph], vec![0.0f32; pw * ph], vec![0.0f32; pw * ph]];
                        for y in min_y..max_y {
                            let prow = (y - ry0 + pad_y) * pw + (min_x - rx0 + pad_x);
                            let srow = y * w;
                            for x in min_x..max_x {
                                let si = (srow + x) * 4;
                                let a_u8 = rgba[si + 3];
                                if a_u8 == 0 {
                                    continue;
                                }
                                let di = prow + (x - min_x);
                                let a = a_u8 as f32 / 255.0;
                                ch[0][di] = (rgba[si] as f32 / 255.0) * a;
                                ch[1][di] = (rgba[si + 1] as f32 / 255.0) * a;
                                ch[2][di] = (rgba[si + 2] as f32 / 255.0) * a;
                                ch[3][di] = a;
                            }
                        }
                        for c in &mut ch {
                            svg_gaussian_blur_f32(c, pw, ph, sx, sy);
                        }
                        for y in ry0..ry1 {
                            let prow = (y - ry0 + pad_y) * pw + pad_x;
                            let srow = y * w;
                            for x in rx0..rx1 {
                                let di = prow + (x - rx0);
                                let si = (srow + x) * 4;
                                let a = ch[3][di];
                                if a <= 1e-6 {
                                    rgba[si..si + 4].fill(0);
                                } else {
                                    let inv_a = 1.0 / a;
                                    rgba[si] = to_u8(ch[0][di] * inv_a);
                                    rgba[si + 1] = to_u8(ch[1][di] * inv_a);
                                    rgba[si + 2] = to_u8(ch[2][di] * inv_a);
                                    rgba[si + 3] = to_u8(a);
                                }
                            }
                        }
                    }
                }
            }
            CanvasFilterOp::ColorMatrix(m) => {
                let skip_zero_alpha = m[15] == 0.0 && m[16] == 0.0 && m[17] == 0.0 && m[19] == 0.0;
                for px in rgba.chunks_exact_mut(4) {
                    if skip_zero_alpha && px[3] == 0 {
                        continue;
                    }
                    let (r, g, b, a) = (px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0, px[3] as f32 / 255.0);
                    let nr = m[0] * r + m[1] * g + m[2] * b + m[3] * a + m[4];
                    let ng = m[5] * r + m[6] * g + m[7] * b + m[8] * a + m[9];
                    let nb = m[10] * r + m[11] * g + m[12] * b + m[13] * a + m[14];
                    let na = m[15] * r + m[16] * g + m[17] * b + m[18] * a + m[19];
                    px[0] = to_u8(nr);
                    px[1] = to_u8(ng);
                    px[2] = to_u8(nb);
                    px[3] = to_u8(na);
                }
            }
            CanvasFilterOp::ComponentTransfer { r, g, b, a } => {
                let lr = build_transfer_lut(r);
                let lg = build_transfer_lut(g);
                let lb = build_transfer_lut(b);
                let la = build_transfer_lut(a);
                let a_is_id = matches!(a, TransferFunc::Identity);
                for px in rgba.chunks_exact_mut(4) {
                    if a_is_id && px[3] == 0 {
                        continue;
                    }
                    px[0] = lr[px[0] as usize];
                    px[1] = lg[px[1] as usize];
                    px[2] = lb[px[2] as usize];
                    px[3] = la[px[3] as usize];
                }
            }
            CanvasFilterOp::ConvolveMatrix { kernel, width: kw, height: kh, divisor, bias, target_x, target_y, edge_mode, preserve_alpha } => {
                let (kw, kh) = (*kw, *kh);
                if kw == 0 || kh == 0 || kernel.len() != kw * kh || *divisor == 0.0 || w == 0 || h == 0 {
                    continue;
                }
                let src = rgba.to_vec();
                let inv_div = 1.0 / *divisor;
                let tx = *target_x as isize;
                let ty = *target_y as isize;
                let wi = w as isize;
                let hi = h as isize;
                for y in 0..h {
                    for x in 0..w {
                        let mut acc = [0.0f32; 4];
                        for ky in 0..kh {
                            let sy_raw = y as isize + ky as isize - ty;
                            for kx in 0..kw {
                                let sx_raw = x as isize + kx as isize - tx;
                                let (sx, sy) = match edge_mode {
                                    EdgeMode::Duplicate => (sx_raw.clamp(0, wi - 1) as usize, sy_raw.clamp(0, hi - 1) as usize),
                                    EdgeMode::Wrap => (sx_raw.rem_euclid(wi) as usize, sy_raw.rem_euclid(hi) as usize),
                                    EdgeMode::None => {
                                        if sx_raw < 0 || sx_raw >= wi || sy_raw < 0 || sy_raw >= hi {
                                            continue;
                                        }
                                        (sx_raw as usize, sy_raw as usize)
                                    }
                                };
                                let kv = kernel[(kh - 1 - ky) * kw + (kw - 1 - kx)];
                                let si = (sy * w + sx) * 4;
                                if *preserve_alpha {
                                    acc[0] += (src[si] as f32 / 255.0) * kv;
                                    acc[1] += (src[si + 1] as f32 / 255.0) * kv;
                                    acc[2] += (src[si + 2] as f32 / 255.0) * kv;
                                } else {
                                    let a = src[si + 3] as f32 / 255.0;
                                    acc[0] += (src[si] as f32 / 255.0) * a * kv;
                                    acc[1] += (src[si + 1] as f32 / 255.0) * a * kv;
                                    acc[2] += (src[si + 2] as f32 / 255.0) * a * kv;
                                    acc[3] += a * kv;
                                }
                            }
                        }
                        let di = (y * w + x) * 4;
                        if *preserve_alpha {
                            rgba[di] = to_u8(acc[0] * inv_div + *bias);
                            rgba[di + 1] = to_u8(acc[1] * inv_div + *bias);
                            rgba[di + 2] = to_u8(acc[2] * inv_div + *bias);
                            rgba[di + 3] = src[di + 3];
                        } else {
                            let na = (acc[3] * inv_div + *bias).clamp(0.0, 1.0);
                            if na <= 1e-6 {
                                rgba[di..di + 4].fill(0);
                            } else {
                                rgba[di] = to_u8((acc[0] * inv_div + *bias) / na);
                                rgba[di + 1] = to_u8((acc[1] * inv_div + *bias) / na);
                                rgba[di + 2] = to_u8((acc[2] * inv_div + *bias) / na);
                                rgba[di + 3] = to_u8(na);
                            }
                        }
                    }
                }
            }
            CanvasFilterOp::Turbulence { base_freq_x, base_freq_y, num_octaves, seed, stitch_tiles: _, fractal_noise } => {
                let (bfx, bfy) = (*base_freq_x, *base_freq_y);
                let octaves = (*num_octaves).max(0).min(16);
                let mut lcg: i64 = seed.trunc() as i64;
                if lcg <= 0 {
                    lcg = -(lcg % 2147483647) + 1;
                }
                if lcg > 2147483646 {
                    lcg = 2147483646;
                }
                let mut next_rand = || -> i64 {
                    let lo = 16807 * (lcg % 127773) - 2836 * (lcg / 127773);
                    lcg = if lo <= 0 { lo + 2147483647 } else { lo };
                    lcg
                };
                let mut lattice = [0usize; 256];
                let mut grad = [[[0.0f32; 2]; 256]; 4];
                for c in 0..4 {
                    for i in 0..256 {
                        let gx = ((next_rand() % 512) - 256) as f32 / 256.0;
                        let gy = ((next_rand() % 512) - 256) as f32 / 256.0;
                        let len = (gx * gx + gy * gy).sqrt().max(1e-6);
                        grad[c][i] = [gx / len, gy / len];
                    }
                }
                for (i, slot) in lattice.iter_mut().enumerate() {
                    *slot = i;
                }
                for i in (1..256).rev() {
                    let j = (next_rand() as usize) % 256;
                    lattice.swap(i, j);
                }
                let s_curve = |t: f32| t * t * (3.0 - 2.0 * t);
                let noise2 = |ch: usize, px: f32, py: f32| -> f32 {
                    let tx = px + 4096.0;
                    let ty = py + 4096.0;
                    let bx0 = (tx.floor() as usize) & 255;
                    let bx1 = (bx0 + 1) & 255;
                    let by0 = (ty.floor() as usize) & 255;
                    let by1 = (by0 + 1) & 255;
                    let rx0 = tx - tx.floor();
                    let rx1 = rx0 - 1.0;
                    let ry0 = ty - ty.floor();
                    let ry1 = ry0 - 1.0;
                    let i = lattice[bx0];
                    let j = lattice[bx1];
                    let b00 = lattice[(i + by0) & 255];
                    let b10 = lattice[(j + by0) & 255];
                    let b01 = lattice[(i + by1) & 255];
                    let b11 = lattice[(j + by1) & 255];
                    let sx = s_curve(rx0);
                    let sy = s_curve(ry0);
                    let u0 = rx0 * grad[ch][b00][0] + ry0 * grad[ch][b00][1];
                    let v0 = rx1 * grad[ch][b10][0] + ry0 * grad[ch][b10][1];
                    let a = u0 + sx * (v0 - u0);
                    let u1 = rx0 * grad[ch][b01][0] + ry1 * grad[ch][b01][1];
                    let v1 = rx1 * grad[ch][b11][0] + ry1 * grad[ch][b11][1];
                    let b = u1 + sx * (v1 - u1);
                    a + sy * (b - a)
                };
                for y in 0..h {
                    for x in 0..w {
                        let di = (y * w + x) * 4;
                        for ch in 0..4 {
                            let mut sum = 0.0f32;
                            let mut fx = bfx;
                            let mut fy = bfy;
                            let mut ratio = 1.0f32;
                            for _ in 0..octaves {
                                let n = noise2(ch, x as f32 * fx, y as f32 * fy);
                                sum += if *fractal_noise { n / ratio } else { n.abs() / ratio };
                                fx *= 2.0;
                                fy *= 2.0;
                                ratio *= 2.0;
                            }
                            let val = if *fractal_noise { sum * 0.5 + 0.5 } else { sum };
                            rgba[di + ch] = to_u8(val);
                        }
                    }
                }
            }
            CanvasFilterOp::Brightness(k) => {
                let k = *k;
                for px in rgba.chunks_exact_mut(4) {
                    if px[3] > 0 {
                        px[0] = to_u8((px[0] as f32 / 255.0) * k);
                        px[1] = to_u8((px[1] as f32 / 255.0) * k);
                        px[2] = to_u8((px[2] as f32 / 255.0) * k);
                    }
                }
            }
            CanvasFilterOp::Contrast(k) => {
                let k = *k;
                for px in rgba.chunks_exact_mut(4) {
                    if px[3] > 0 {
                        for c in 0..3 {
                            let v = px[c] as f32 / 255.0;
                            px[c] = to_u8((v - 0.5) * k + 0.5);
                        }
                    }
                }
            }
            CanvasFilterOp::Grayscale(k) => {
                let k = *k;
                let m = [
                    [0.2126 + 0.7874 * (1.0 - k), 0.7152 - 0.7152 * (1.0 - k), 0.0722 - 0.0722 * (1.0 - k)],
                    [0.2126 - 0.2126 * (1.0 - k), 0.7152 + 0.2848 * (1.0 - k), 0.0722 - 0.0722 * (1.0 - k)],
                    [0.2126 - 0.2126 * (1.0 - k), 0.7152 - 0.7152 * (1.0 - k), 0.0722 + 0.9278 * (1.0 - k)],
                ];
                apply_rgb_matrix(rgba, m);
            }
            CanvasFilterOp::Sepia(k) => {
                let k = *k;
                let o = 1.0 - k;
                let m = [
                    [0.393 + 0.607 * o, 0.769 - 0.769 * o, 0.189 - 0.189 * o],
                    [0.349 - 0.349 * o, 0.686 + 0.314 * o, 0.168 - 0.168 * o],
                    [0.272 - 0.272 * o, 0.534 - 0.534 * o, 0.131 + 0.869 * o],
                ];
                apply_rgb_matrix(rgba, m);
            }
            CanvasFilterOp::Saturate(k) => {
                let k = *k;
                let m = [
                    [0.213 + 0.787 * k, 0.715 - 0.715 * k, 0.072 - 0.072 * k],
                    [0.213 - 0.213 * k, 0.715 + 0.285 * k, 0.072 - 0.072 * k],
                    [0.213 - 0.213 * k, 0.715 - 0.715 * k, 0.072 + 0.928 * k],
                ];
                apply_rgb_matrix(rgba, m);
            }
            CanvasFilterOp::HueRotate(deg) => {
                let rad = *deg * PI / 180.0;
                let (s, c) = rad.sin_cos();
                let m = [
                    [0.213 + c * 0.787 - s * 0.213, 0.715 - c * 0.715 - s * 0.715, 0.072 - c * 0.072 + s * 0.928],
                    [0.213 - c * 0.213 + s * 0.143, 0.715 + c * 0.285 + s * 0.140, 0.072 - c * 0.072 - s * 0.283],
                    [0.213 - c * 0.213 - s * 0.787, 0.715 - c * 0.715 + s * 0.715, 0.072 + c * 0.928 + s * 0.072],
                ];
                apply_rgb_matrix(rgba, m);
            }
            CanvasFilterOp::Invert(k) => {
                let k = *k;
                for px in rgba.chunks_exact_mut(4) {
                    if px[3] > 0 {
                        for c in 0..3 {
                            let v = px[c] as f32 / 255.0;
                            px[c] = to_u8(v * (1.0 - k) + (1.0 - v) * k);
                        }
                    }
                }
            }
            CanvasFilterOp::Opacity(k) => {
                let k = *k;
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = to_u8((px[3] as f32 / 255.0) * k);
                }
            }
            CanvasFilterOp::DropShadow { dx, dy, blur_x, blur_y, color } => {
                let (dx, dy, bx, by) = (*dx, *dy, blur_x.max(0.0), blur_y.max(0.0));
                let col = color.unwrap_or([0.0, 0.0, 0.0, 1.0]);
                let dx_box = ((bx * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500);
                let dy_box = ((by * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as usize).min(500);
                let mut pad_x = if dx_box >= 2 { (3 * (dx_box / 2 + 1)).min(256) } else { 0 };
                let mut pad_y = if dy_box >= 2 { (3 * (dy_box / 2 + 1)).min(256) } else { 0 };
                if ((w + 2 * pad_x) as u64) * ((h + 2 * pad_y) as u64) > MAX_PIXELS {
                    pad_x = 0;
                    pad_y = 0;
                }
                let (pw, ph) = (w + 2 * pad_x, h + 2 * pad_y);
                let mut alpha = vec![0.0f32; pw * ph];
                for y in 0..h {
                    let prow = (y + pad_y) * pw + pad_x;
                    let srow = y * w;
                    for x in 0..w {
                        alpha[prow + x] = rgba[(srow + x) * 4 + 3] as f32 / 255.0;
                    }
                }
                if dx_box >= 2 || dy_box >= 2 {
                    svg_gaussian_blur_f32(&mut alpha, pw, ph, bx, by);
                }
                let (ox, oy) = (dx.round() as i64, dy.round() as i64);
                let mut out = vec![0u8; w * h * 4];
                // Shadow first, then original layer composited on top.
                let sc = [col[0], col[1], col[2], 1.0];
                let (pad_xi, pad_yi) = (pad_x as i64, pad_y as i64);
                for y in 0..h {
                    let sy = y as i64 - oy + pad_yi;
                    if sy < 0 || sy >= ph as i64 {
                        continue;
                    }
                    for x in 0..w {
                        let sx = x as i64 - ox + pad_xi;
                        if sx < 0 || sx >= pw as i64 {
                            continue;
                        }
                        let a = alpha[sy as usize * pw + sx as usize] * col[3];
                        if a > 0.0 {
                            let i = (y * w + x) * 4;
                            composite(&mut out[i..i + 4], sc, a, 1.0, Composite::SourceOver);
                        }
                    }
                }
                for i in 0..w * h {
                    let la = rgba[i * 4 + 3] as f32 / 255.0;
                    if la > 0.0 {
                        let c = [rgba[i * 4] as f32 / 255.0, rgba[i * 4 + 1] as f32 / 255.0, rgba[i * 4 + 2] as f32 / 255.0, la];
                        composite(&mut out[i * 4..i * 4 + 4], c, 1.0, 1.0, Composite::SourceOver);
                    }
                }
                rgba.copy_from_slice(&out);
            }
        }
    }
}

fn apply_rgb_matrix(rgba: &mut [u8], m: [[f32; 3]; 3]) {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    for px in rgba.chunks_exact_mut(4) {
        if px[3] > 0 {
            let (r, g, b) = (px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0);
            px[0] = to_u8(m[0][0] * r + m[0][1] * g + m[0][2] * b);
            px[1] = to_u8(m[1][0] * r + m[1][1] * g + m[1][2] * b);
            px[2] = to_u8(m[2][0] * r + m[2][1] * g + m[2][2] * b);
        }
    }
}

/// Minimal baseline 4:4:4 JFIF JPEG encoder (alpha composited onto opaque black).
pub fn encode_jpeg(image: &Image, quality: f32) -> Vec<u8> {
    const ZIGZAG: [usize; 64] = [
        0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
        35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
    ];
    const STD_Y_Q: [u8; 64] = [
        16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62,
        18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
    ];
    const STD_C_Q: [u8; 64] = [
        17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    ];
    const DC_Y_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
    const DC_Y_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    const DC_C_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
    const DC_C_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    const AC_Y_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
    const AC_Y_VALS: [u8; 162] = [
        0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
        0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
        0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
        0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
        0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
        0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
        0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
        0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
        0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
        0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
        0xF9, 0xFA,
    ];
    const AC_C_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
    const AC_C_VALS: [u8; 162] = [
        0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
        0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
        0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
        0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
        0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
        0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
        0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
        0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
        0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
        0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
        0xF9, 0xFA,
    ];
    fn build_huff(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
        let mut tbl = [(0u16, 0u8); 256];
        let mut code = 0u16;
        let mut vi = 0usize;
        for len in 1..=16u8 {
            for _ in 0..bits[(len - 1) as usize] {
                tbl[vals[vi] as usize] = (code, len);
                code += 1;
                vi += 1;
            }
            code <<= 1;
        }
        tbl
    }
    let q_pct = if quality.is_finite() && (0.0..=1.0).contains(&quality) { (quality * 100.0).round().clamp(1.0, 100.0) as i32 } else { 92 };
    let scale = if q_pct < 50 { 5000 / q_pct } else { 200 - q_pct * 2 };
    let scale_q = |base: &[u8; 64]| -> [u8; 64] {
        std::array::from_fn(|i| ((base[ZIGZAG[i]] as i32 * scale + 50) / 100).clamp(1, 255) as u8)
    };
    let qy = scale_q(&STD_Y_Q);
    let qc = scale_q(&STD_C_Q);
    let dc_y = build_huff(&DC_Y_BITS, &DC_Y_VALS);
    let dc_c = build_huff(&DC_C_BITS, &DC_C_VALS);
    let ac_y = build_huff(&AC_Y_BITS, &AC_Y_VALS);
    let ac_c = build_huff(&AC_C_BITS, &AC_C_VALS);
    let mut cos_tbl = [[0.0f32; 8]; 8];
    for u in 0..8 {
        for x in 0..8 {
            cos_tbl[u][x] = ((2 * x + 1) as f32 * u as f32 * PI / 16.0).cos();
        }
    }
    let (w, h) = (image.width as usize, image.height as usize);
    let mut out = Vec::with_capacity(w * h + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]); // SOI
    out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]); // APP0
    for (id, qt) in [(0u8, &qy), (1u8, &qc)] {
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, id]);
        out.extend_from_slice(qt);
    }
    // SOF0 (4:4:4)
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 17, 8]);
    out.extend_from_slice(&(image.height as u16).to_be_bytes());
    out.extend_from_slice(&(image.width as u16).to_be_bytes());
    out.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1]);
    // DHT
    for (tc_th, bits, vals) in [
        (0x00u8, &DC_Y_BITS[..], &DC_Y_VALS[..]),
        (0x10u8, &AC_Y_BITS[..], &AC_Y_VALS[..]),
        (0x01u8, &DC_C_BITS[..], &DC_C_VALS[..]),
        (0x11u8, &AC_C_BITS[..], &AC_C_VALS[..]),
    ] {
        let len = (3 + bits.len() + vals.len()) as u16;
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&len.to_be_bytes());
        out.push(tc_th);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    // SOS
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);
    struct BitWriter<'a> {
        out: &'a mut Vec<u8>,
        buf: u32,
        nbits: u8,
    }
    impl<'a> BitWriter<'a> {
        #[inline]
        fn put(&mut self, bits: u16, n: u8) {
            self.buf = (self.buf << n) | (bits as u32 & ((1u32 << n) - 1));
            self.nbits += n;
            while self.nbits >= 8 {
                self.nbits -= 8;
                let b = (self.buf >> self.nbits) as u8;
                self.out.push(b);
                if b == 0xFF {
                    self.out.push(0x00);
                }
            }
        }
        fn flush(&mut self) {
            if self.nbits > 0 {
                let pad = 8 - self.nbits;
                self.put((1u16 << pad) - 1, pad);
            }
        }
    }
    let encode_block = |bw: &mut BitWriter<'_>, blk: &[f32; 64], qt: &[u8; 64], dc_t: &[(u16, u8); 256], ac_t: &[(u16, u8); 256], prev_dc: &mut i32| {
        let mut tmp = [0.0f32; 64];
        for y in 0..8 {
            for u in 0..8 {
                let mut s = 0.0;
                for x in 0..8 {
                    s += blk[y * 8 + x] * cos_tbl[u][x];
                }
                let cu = if u == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
                tmp[y * 8 + u] = s * cu * 0.5;
            }
        }
        let mut zz = [0i32; 64];
        for v in 0..8 {
            let cv = if v == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
            for u in 0..8 {
                let mut s = 0.0;
                for y in 0..8 {
                    s += tmp[y * 8 + u] * cos_tbl[v][y];
                }
                let val = s * cv * 0.5;
                let zi = ZIGZAG.iter().position(|&p| p == v * 8 + u).unwrap();
                zz[zi] = (val / qt[zi] as f32).round() as i32;
            }
        }
        let bit_cat = |v: i32| -> u8 {
            let abs = v.unsigned_abs();
            (32 - abs.leading_zeros()) as u8
        };
        let diff = zz[0] - *prev_dc;
        *prev_dc = zz[0];
        let cat = bit_cat(diff);
        let (code, len) = dc_t[cat as usize];
        bw.put(code, len);
        if cat > 0 {
            let enc = if diff < 0 { diff + (1 << cat) - 1 } else { diff };
            bw.put(enc as u16, cat);
        }
        let mut zeros = 0u8;
        for &v in &zz[1..] {
            if v == 0 {
                zeros += 1;
            } else {
                while zeros >= 16 {
                    let (c, l) = ac_t[0xF0];
                    bw.put(c, l);
                    zeros -= 16;
                }
                let cat = bit_cat(v);
                let (c, l) = ac_t[((zeros << 4) | cat) as usize];
                bw.put(c, l);
                let enc = if v < 0 { v + (1 << cat) - 1 } else { v };
                bw.put(enc as u16, cat);
                zeros = 0;
            }
        }
        if zeros > 0 {
            let (c, l) = ac_t[0x00];
            bw.put(c, l);
        }
    };
    let mut bw = BitWriter { out: &mut out, buf: 0, nbits: 0 };
    let (mut py, mut pcb, mut pcr) = (0i32, 0i32, 0i32);
    for by in (0..h).step_by(8) {
        for bx in (0..w).step_by(8) {
            let (mut yb, mut cbb, mut crb) = ([0.0f32; 64], [0.0f32; 64], [0.0f32; 64]);
            for dy in 0..8 {
                let sy = (by + dy).min(h - 1);
                for dx in 0..8 {
                    let sx = (bx + dx).min(w - 1);
                    let i = (sy * w + sx) * 4;
                    let a = image.rgba[i + 3] as f32 / 255.0;
                    let r = image.rgba[i] as f32 * a;
                    let g = image.rgba[i + 1] as f32 * a;
                    let b = image.rgba[i + 2] as f32 * a;
                    yb[dy * 8 + dx] = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
                    cbb[dy * 8 + dx] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                    crb[dy * 8 + dx] = 0.5 * r - 0.418688 * g - 0.081312 * b;
                }
            }
            encode_block(&mut bw, &yb, &qy, &dc_y, &ac_y, &mut py);
            encode_block(&mut bw, &cbb, &qc, &dc_c, &ac_c, &mut pcb);
            encode_block(&mut bw, &crb, &qc, &dc_c, &ac_c, &mut pcr);
        }
    }
    bw.flush();
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(c: &mut Canvas2D, x: usize, y: usize) -> [u8; 4] {
        c.ensure_cpu();
        let i = (y * c.width() + x) * 4;
        c.image.rgba[i..i + 4].try_into().unwrap()
    }

    const RED: Rgba = [1.0, 0.0, 0.0, 1.0];
    const BLUE: Rgba = [0.0, 0.0, 1.0, 1.0];

    #[test]
    fn rects_fill_clear_and_composite() {
        let mut c = Canvas2D::new(20, 10);
        c.fill_rect(2.0, 2.0, 6.0, 6.0, &Brush::color(RED));
        assert_eq!(px(&mut c, 4, 4), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 1, 1), [0, 0, 0, 0]);
        // Half a pixel covered: half alpha.
        c.fill_rect(10.5, 0.0, 1.0, 10.0, &Brush::color(BLUE));
        assert_eq!(px(&mut c, 10, 5), [0, 0, 255, 128]);
        // globalAlpha over red.
        c.fill_rect(2.0, 2.0, 2.0, 2.0, &Brush { paint: Paint::Color(BLUE), alpha: 0.5, op: Composite::SourceOver });
        assert_eq!(px(&mut c, 3, 3), [128, 0, 128, 255]);
        c.clear_rect(0.0, 0.0, 5.0, 5.0);
        assert_eq!(px(&mut c, 3, 3), [0, 0, 0, 0]);
        assert_eq!(px(&mut c, 6, 6), [255, 0, 0, 255]);
        // destination-over paints behind; copy clears everything else.
        c.fill_rect(0.0, 0.0, 20.0, 10.0, &Brush { paint: Paint::Color(BLUE), alpha: 1.0, op: Composite::DestinationOver });
        assert_eq!(px(&mut c, 6, 6), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 1, 1), [0, 0, 255, 255]);
        c.fill_rect(0.0, 0.0, 2.0, 2.0, &Brush { paint: Paint::Color(RED), alpha: 1.0, op: Composite::Copy });
        assert_eq!(px(&mut c, 1, 1), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 6, 6), [0, 0, 0, 0]);
    }

    #[test]
    fn paths_arcs_and_strokes() {
        let mut c = Canvas2D::new(40, 40);
        c.begin_path();
        c.arc(20.0, 20.0, 10.0, 0.0, std::f64::consts::TAU, false);
        c.fill(&Brush::color(RED), FillRule::NonZero);
        assert_eq!(px(&mut c, 20, 20), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 20, 11)[3], 255);
        assert_eq!(px(&mut c, 3, 3)[3], 0);
        // Just outside the circle at 45 degrees.
        assert_eq!(px(&mut c, 28, 28)[3], 0);
        // A 4px wide line from (0, 35) to (40, 35).
        c.begin_path();
        c.move_to(0.0, 35.0);
        c.line_to(40.0, 35.0);
        c.stroke(&Brush::color(BLUE), &LineStyle { width: 4.0, ..Default::default() });
        assert_eq!(px(&mut c, 10, 33), [0, 0, 255, 255]);
        assert_eq!(px(&mut c, 10, 36), [0, 0, 255, 255]);
        assert_eq!(px(&mut c, 10, 31)[3], 0);
        // Even-odd: a square with a hole.
        let mut c = Canvas2D::new(30, 30);
        c.rect(0.0, 0.0, 30.0, 30.0);
        c.rect(10.0, 10.0, 10.0, 10.0);
        c.fill(&Brush::color(RED), FillRule::EvenOdd);
        assert_eq!(px(&mut c, 15, 15)[3], 0);
        assert_eq!(px(&mut c, 5, 5)[3], 255);
        assert!(c.is_point_in_path(5.0, 5.0, FillRule::EvenOdd));
        assert!(!c.is_point_in_path(15.0, 15.0, FillRule::EvenOdd));
        assert!(c.is_point_in_path(15.0, 15.0, FillRule::NonZero));
        assert!(c.is_point_in_stroke(0.2, 15.0, &LineStyle::default()));
        assert!(c.is_point_in_stroke(10.0, 15.0, &LineStyle { width: 2.0, ..Default::default() }));
        assert!(!c.is_point_in_stroke(5.0, 5.0, &LineStyle::default()));
        // Curves: a quadratic arch reaches its middle height.
        let mut c = Canvas2D::new(40, 40);
        c.move_to(0.0, 40.0);
        c.quadratic_curve_to(20.0, 0.0, 40.0, 40.0);
        c.fill(&Brush::color(RED), FillRule::NonZero);
        assert_eq!(px(&mut c, 20, 25)[3], 255);
        assert_eq!(px(&mut c, 20, 15)[3], 0);
        c.begin_path();
        c.move_to(0.0, 0.0);
        c.bezier_curve_to(0.0, 20.0, 40.0, 20.0, 40.0, 0.0);
        c.fill(&Brush::color(BLUE), FillRule::NonZero);
        assert_eq!(px(&mut c, 20, 10), [0, 0, 255, 255]);
        // arcTo rounds a corner: the corner pixel stays clear.
        let mut c = Canvas2D::new(40, 40);
        c.move_to(0.0, 0.0);
        c.arc_to(40.0, 0.0, 40.0, 40.0, 20.0);
        c.line_to(40.0, 40.0);
        c.line_to(0.0, 40.0);
        c.fill(&Brush::color(RED), FillRule::NonZero);
        assert_eq!(px(&mut c, 39, 1)[3], 0);
        assert_eq!(px(&mut c, 10, 10)[3], 255);
    }

    #[test]
    fn transforms_save_restore_and_clip() {
        let mut c = Canvas2D::new(40, 40);
        c.save();
        c.apply_transform(Transform::translate(20.0, 20.0));
        c.apply_transform(Transform::scale(2.0, 2.0));
        c.fill_rect(0.0, 0.0, 5.0, 5.0, &Brush::color(RED));
        c.restore();
        assert_eq!(px(&mut c, 25, 25), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 31, 31)[3], 0);
        assert_eq!(c.transform(), Transform::IDENTITY);
        // A rotated line width scales with the transform.
        let mut c = Canvas2D::new(40, 40);
        c.set_transform(Transform::scale(4.0, 4.0));
        c.move_to(0.0, 5.0);
        c.line_to(10.0, 5.0);
        c.stroke(&Brush::color(BLUE), &LineStyle::default());
        assert_eq!(px(&mut c, 20, 19)[3], 255);
        assert_eq!(px(&mut c, 20, 22)[3], 0);
        // Clipping to a circle.
        let mut c = Canvas2D::new(40, 40);
        c.save();
        c.arc(20.0, 20.0, 10.0, 0.0, std::f64::consts::TAU, false);
        c.clip(FillRule::NonZero);
        c.fill_rect(0.0, 0.0, 40.0, 40.0, &Brush::color(RED));
        c.restore();
        assert_eq!(px(&mut c, 20, 20)[3], 255);
        assert_eq!(px(&mut c, 2, 2)[3], 0);
        c.fill_rect(0.0, 0.0, 4.0, 4.0, &Brush::color(BLUE));
        assert_eq!(px(&mut c, 2, 2)[3], 255);
    }

    #[test]
    fn gradients_and_images() {
        let mut c = Canvas2D::new(100, 10);
        let stops = vec![(0.0, RED), (1.0, BLUE)];
        let brush = Brush { paint: Paint::Linear { from: pt(0.0, 0.0), to: pt(100.0, 0.0), stops: stops.clone() }, alpha: 1.0, op: Composite::SourceOver };
        c.fill_rect(0.0, 0.0, 100.0, 10.0, &brush);
        assert_eq!(px(&mut c, 0, 5), [254, 0, 1, 255]);
        assert_eq!(px(&mut c, 99, 5), [1, 0, 254, 255]);
        let mid = px(&mut c, 50, 5);
        assert!(mid[0].abs_diff(127) <= 2 && mid[2].abs_diff(127) <= 2, "{mid:?}");
        // Radial: red in the middle, blue at the edge and beyond.
        let mut c = Canvas2D::new(40, 40);
        let brush = Brush { paint: Paint::Radial { c0: pt(20.0, 20.0), r0: 0.0, c1: pt(20.0, 20.0), r1: 20.0, stops }, alpha: 1.0, op: Composite::SourceOver };
        c.fill_rect(0.0, 0.0, 40.0, 40.0, &brush);
        assert!(px(&mut c, 20, 20)[0] > 240);
        assert_eq!(px(&mut c, 0, 0), [0, 0, 255, 255]);
        // drawImage scales a 2x1 image (red, blue) up to 20x10.
        let image = Rc::new(Image { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] });
        let mut c = Canvas2D::new(30, 30);
        c.draw_image(image.clone(), [0.0, 0.0, 2.0, 1.0], [5.0, 5.0, 20.0, 10.0], 1.0, Composite::SourceOver, false);
        assert_eq!(px(&mut c, 6, 6), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 24, 14), [0, 0, 255, 255]);
        assert_eq!(px(&mut c, 4, 4)[3], 0);
        assert_eq!(px(&mut c, 25, 15)[3], 0);
        // A source rectangle partly outside the image draws only the inside part.
        let mut c = Canvas2D::new(30, 30);
        c.draw_image(image, [1.0, 0.0, 2.0, 1.0], [0.0, 0.0, 20.0, 10.0], 1.0, Composite::SourceOver, true);
        assert_eq!(px(&mut c, 5, 5), [0, 0, 255, 255]);
        assert_eq!(px(&mut c, 15, 5)[3], 0);
    }

    #[test]
    fn image_data_round_trips_and_png() {
        let mut c = Canvas2D::new(4, 4);
        c.put_image_data(&[10, 20, 30, 40, 50, 60, 70, 80], 2, 1, 1, 1, [0, 0, 2, 1]);
        assert_eq!(c.get_image_data(1, 1, 2, 1), vec![10, 20, 30, 40, 50, 60, 70, 80]);
        // Outside the bitmap reads as transparent black.
        assert_eq!(c.get_image_data(-1, 1, 3, 1), vec![0, 0, 0, 0, 0, 0, 0, 0, 10, 20, 30, 40]);
        let png = c.to_png();
        let back = slop_image::decode(&png).unwrap();
        assert_eq!((back.width, back.height), (4, 4));
        assert_eq!(&back.rgba[(4 + 1) * 4..(4 + 1) * 4 + 4], &[10, 20, 30, 40]);
    }

    #[test]
    fn shadows_fall_offset_and_blurred() {
        let mut c = Canvas2D::new(60, 60);
        c.shadow = Shadow::new([0.0, 0.0, 0.0, 1.0], 0.0, (10.0, 10.0));
        c.fill_rect(10.0, 10.0, 20.0, 20.0, &Brush::color(RED));
        assert_eq!(px(&mut c, 15, 15), [255, 0, 0, 255]);
        assert_eq!(px(&mut c, 35, 35), [0, 0, 0, 255]);
        assert_eq!(px(&mut c, 45, 45)[3], 0);
        // Blurred: soft at the edge, solid in the middle, nothing far away.
        let mut c = Canvas2D::new(80, 80);
        c.shadow = Shadow::new([0.0, 0.0, 1.0, 1.0], 8.0, (0.0, 0.0));
        c.fill_rect(20.0, 20.0, 40.0, 40.0, &Brush::color(RED));
        assert_eq!(px(&mut c, 40, 40), [255, 0, 0, 255]);
        let edge = px(&mut c, 18, 40);
        assert!(edge[2] == 255 && edge[3] > 40 && edge[3] < 220, "{edge:?}");
        assert_eq!(px(&mut c, 2, 40)[3], 0);
        // Transparent shadow colours and zero offsets cast nothing.
        assert_eq!(Shadow::new([0.0, 0.0, 0.0, 0.0], 5.0, (1.0, 1.0)), None);
        assert_eq!(Shadow::new([0.0, 0.0, 0.0, 1.0], 0.0, (0.0, 0.0)), None);
    }

    #[test]
    fn fonts_parse() {
        assert_eq!(Font::parse("10px sans-serif"), Some(Font { size: 10.0, bold: false, mono: false }));
        assert_eq!(Font::parse("italic bold 12pt Courier New"), Some(Font { size: 16.0, bold: true, mono: true }));
        assert_eq!(Font::parse("700 2em/1.5 Arial"), Some(Font { size: 20.0, bold: true, mono: false }));
        assert_eq!(Font::parse("12px"), None);
        assert_eq!(Font::parse("huge Arial"), None);
    }

    #[test]
    fn text_draws_where_aligned() {
        let (_, width) = geo::text_outline("Hello", 20.0, false, false);
        if width == 0.0 {
            return; // no system font installed
        }
        let font = Font { size: 20.0, bold: false, mono: false };
        let mut c = Canvas2D::new(200, 40);
        c.text("HHHH", 100.0, 30.0, None, &font, TextLayout::parse("center", "alphabetic", false), &Brush::color(RED), None);
        let inked = |c: &mut Canvas2D, x0: usize, x1: usize| (x0..x1).any(|x| (0..40).any(|y| px(c, x, y)[3] > 0));
        let w = measure_text("HHHH", &font).width;
        assert!(inked(&mut c, 100 - (w / 2.0) as usize + 1, 100));
        assert!(inked(&mut c, 101, 100 + (w / 2.0) as usize - 1));
        assert!(!inked(&mut c, 0, 100 - (w / 2.0) as usize - 2));
        assert!(!inked(&mut c, 100 + (w / 2.0) as usize + 2, 200));
        // Nothing below the baseline for capitals; with textBaseline top, nothing above y.
        assert!((31..40).all(|y| (0..200).all(|x| px(&mut c, x, y)[3] == 0)));
        let mut c = Canvas2D::new(200, 40);
        c.text("HHHH", 0.0, 10.0, None, &font, TextLayout::parse("start", "top", false), &Brush::color(RED), None);
        assert!((0..9).all(|y| (0..200).all(|x| px(&mut c, x, y)[3] == 0)));
        assert!((10..30).any(|y| (0..200).any(|x| px(&mut c, x, y)[3] > 0)));
    }

    #[test]
    fn jpeg_and_filters_work() {
        let mut c = Canvas2D::new(16, 16);
        c.fill_rect(0.0, 0.0, 16.0, 16.0, &Brush::color([0.0, 1.0, 0.0, 1.0]));
        let jpg = c.to_jpeg(0.95);
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]);
        let back = slop_image::decode(&jpg).expect("JPEG round-trip should decode");
        assert_eq!((back.width, back.height), (16, 16));
        assert!(back.rgba[1] > 240 && back.rgba[0] < 15 && back.rgba[2] < 15, "{:?}", &back.rgba[..4]);
        // Filter drop-shadow + globalAlpha.
        let mut c = Canvas2D::new(100, 50);
        c.filters = parse_canvas_filter("drop-shadow(10px 5px 0px rgb(255, 165, 0))", |s| {
            (s == "rgb(255, 165, 0)").then_some([1.0, 165.0 / 255.0, 0.0, 1.0])
        })
        .unwrap();
        c.fill_rect(10.0, 10.0, 60.0, 30.0, &Brush { paint: Paint::Color([128.0 / 255.0, 0.0, 128.0 / 255.0, 1.0]), alpha: 0.5, op: Composite::SourceOver });
        // Per Canvas 2D drawing model (`2d.filter.drop-shadow-globalAlpha.html`),
        // `globalAlpha` applies before `ctx.filter`:
        // - Shadow-only at (75, 25): half-alpha orange.
        // - Rect-only at (15, 12): half-alpha purple.
        // - Overlap at (30, 25): half-alpha purple over half-alpha orange -> ~[170, 55, 85, 192].
        let sp = px(&mut c, 75, 25);
        assert!(sp[0] > 240 && sp[1] > 150 && sp[2] < 10 && sp[3].abs_diff(128) <= 2, "{sp:?}");
        let ro = px(&mut c, 15, 12);
        assert!(ro[0].abs_diff(128) <= 2 && ro[1] == 0 && ro[2].abs_diff(128) <= 2 && ro[3].abs_diff(128) <= 2, "{ro:?}");
        let rp = px(&mut c, 30, 25);
        assert!(rp[0].abs_diff(170) <= 2 && rp[1].abs_diff(55) <= 2 && rp[2].abs_diff(85) <= 2 && rp[3].abs_diff(192) <= 2, "{rp:?}");
    }

    #[test]
    fn blend_solid_span_fast_matches_scalar() {
        for &n_px in &[0usize, 1, 3, 4, 5, 7, 8, 13, 16, 17] {
            for &sa in &[0.0f32, 0.01, 0.25, 0.5, 0.73, 0.99, 1.0] {
                let src_u8 = [203u8, 77, 19];
                let color = [src_u8[0] as f32 / 255.0, src_u8[1] as f32 / 255.0, src_u8[2] as f32 / 255.0, sa];
                // Mix opaque and translucent destination pixels (including full-opaque chunks).
                let mut got = vec![0u8; n_px * 4];
                for i in 0..n_px {
                    if i == 10 {
                        // Canvas 2D invariant: alpha == 0 pixels always have RGB == 0.
                        continue;
                    }
                    got[i * 4] = ((i * 37) & 255) as u8;
                    got[i * 4 + 1] = ((i * 83) & 255) as u8;
                    got[i * 4 + 2] = ((i * 151) & 255) as u8;
                    got[i * 4 + 3] = if i < 8 { 255 } else if i == 9 { 128 } else { 255 };
                }
                let mut want = got.clone();
                blend_solid_span_fast(&mut got, color, src_u8, sa);
                for dst in want.chunks_exact_mut(4) {
                    source_over_pixel_fast(dst, color, src_u8, sa);
                }
                for i in 0..got.len() {
                    assert!(
                        got[i].abs_diff(want[i]) <= 1,
                        "n_px={n_px} sa={sa} byte={i}: got={} want={}",
                        got[i],
                        want[i]
                    );
                }
            }
        }
    }

    #[test]
    fn layers_stack_alpha_clip_reset_and_filters() {
        let mut c = Canvas2D::new_cpu_only(40, 40);
        // Closing when no layer is open fails without mutating stack.
        assert!(!c.end_layer());
        assert!(!c.has_open_layers());

        // Background green rect.
        c.fill_rect(0.0, 0.0, 40.0, 40.0, &Brush::color([0.0, 1.0, 0.0, 1.0]));

        // Clip to x in [10, 30), y in [10, 30) outside the layer.
        c.begin_path();
        c.rect(10.0, 10.0, 20.0, 20.0);
        c.clip(FillRule::NonZero);

        // Open layer with parent globalAlpha = 0.5 and SourceOver.
        c.begin_layer(Vec::new(), 0.5, Composite::SourceOver);
        assert!(c.has_open_layers());
        // Cannot restore() across a beginLayer() boundary.
        assert!(!c.restore());
        // Nested save() inside layer blocks endLayer() until restored.
        c.save();
        assert!(!c.end_layer());
        assert!(c.restore());

        // Draw two overlapping opaque rects inside the layer; since they compose
        // at alpha=1 inside the layer, only the top one (red) contributes at overlap,
        // and the whole layer then blends at alpha=0.5 onto green inside the clip.
        c.fill_rect(0.0, 0.0, 40.0, 40.0, &Brush::color([0.0, 0.0, 1.0, 1.0]));
        c.fill_rect(5.0, 5.0, 30.0, 30.0, &Brush::color([1.0, 0.0, 0.0, 1.0]));

        // Non-destructive snapshot composites open layer without closing it.
        let snap = c.snapshot_image();
        let snap_inside = &snap.rgba[(20 * 40 + 20) * 4..][..4];
        assert!(snap_inside[0].abs_diff(128) <= 2 && snap_inside[1].abs_diff(128) <= 2 && snap_inside[2] == 0 && snap_inside[3] == 255, "{snap_inside:?}");
        assert!(c.has_open_layers());

        assert!(c.end_layer());
        assert!(!c.has_open_layers());

        // Inside parent clip: 50% red over 100% green -> (~128, ~128, 0, 255).
        let inside = px(&mut c, 20, 20);
        assert!(inside[0].abs_diff(128) <= 2 && inside[1].abs_diff(128) <= 2 && inside[2] == 0 && inside[3] == 255, "{inside:?}");
        // Outside parent clip: untouched green (0, 255, 0, 255).
        let outside = px(&mut c, 2, 2);
        assert_eq!(outside, [0, 255, 0, 255]);

        // Layer opened with a non-invertible CTM discards its contents on endLayer,
        // even if setTransform restores an invertible matrix inside the layer.
        c.set_transform(Transform([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
        c.begin_layer(Vec::new(), 1.0, Composite::SourceOver);
        c.set_transform(Transform::IDENTITY);
        c.fill_rect(0.0, 0.0, 40.0, 40.0, &Brush::color([0.0, 0.0, 1.0, 1.0]));
        assert!(c.end_layer());
        assert_eq!(px(&mut c, 2, 2), [0, 255, 0, 255]);

        // reset() clears open layers and save entries cleanly.
        c.begin_layer(vec![CanvasFilterOp::BlurXY(2.0, 0.0)], 1.0, Composite::SourceOver);
        assert!(c.has_open_layers());
        c.reset();
        assert!(!c.has_open_layers());
        assert!(!c.end_layer());
    }

    #[test]
    fn canvas_filter_component_transfer_convolve_and_drop_shadow_alpha() {
        // 1. componentTransfer: linear, discrete, table, gamma, identity
        let mut c = Canvas2D::new_cpu_only(20, 20);
        c.filters = vec![CanvasFilterOp::ComponentTransfer {
            r: TransferFunc::Linear { slope: 0.5, intercept: 0.25 },
            g: TransferFunc::Discrete(vec![0.0, 1.0]),
            b: TransferFunc::Table(vec![0.0, 0.5, 1.0]),
            a: TransferFunc::Identity,
        }];
        c.fill_rect(0.0, 0.0, 20.0, 20.0, &Brush::color([1.0, 0.75, 0.5, 1.0]));
        let p = px(&mut c, 5, 5);
        assert!((p[0] as i32 - 191).abs() <= 2, "linear R expected ~191, got {:?}", p);
        assert_eq!(p[1], 255, "discrete G expected 255, got {:?}", p);
        assert!((p[2] as i32 - 128).abs() <= 2, "table B expected ~128, got {:?}", p);
        assert_eq!(p[3], 255);

        // 2. convolveMatrix: 3x3 box average with preserveAlpha=true
        let mut c2 = Canvas2D::new_cpu_only(10, 10);
        c2.filters = vec![CanvasFilterOp::ConvolveMatrix {
            kernel: vec![1.0; 9],
            width: 3,
            height: 3,
            divisor: 9.0,
            bias: 0.0,
            target_x: 1,
            target_y: 1,
            edge_mode: EdgeMode::Duplicate,
            preserve_alpha: true,
        }];
        c2.fill_rect(0.0, 0.0, 10.0, 10.0, &Brush::color([0.0, 1.0, 0.0, 1.0]));
        assert_eq!(px(&mut c2, 5, 5), [0, 255, 0, 255]);

        // 3. drop-shadow + globalAlpha: shadow shows through semi-transparent shape
        let mut c3 = Canvas2D::new_cpu_only(100, 50);
        c3.filters = vec![CanvasFilterOp::DropShadow {
            dx: 10.0,
            dy: 5.0,
            blur_x: 0.0,
            blur_y: 0.0,
            color: Some([1.0, 165.0 / 255.0, 0.0, 1.0]),
        }];
        let brush = Brush {
            paint: Paint::Color([128.0 / 255.0, 0.0, 128.0 / 255.0, 1.0]),
            alpha: 0.5,
            op: Composite::SourceOver,
        };
        c3.fill_rect(10.0, 10.0, 60.0, 30.0, &brush);
        // Overlap region (30, 25): purple@0.5 over orange@0.5 -> alpha ~0.75 (191), green > 0 from orange!
        let ov = px(&mut c3, 30, 25);
        assert!(ov[3] >= 185 && ov[3] <= 197, "expected overlap alpha ~191, got {:?}", ov);
        assert!(ov[1] > 40, "expected orange shadow to show through purple, got {:?}", ov);
    }

    #[test]
    fn bidi_reordering_and_text_metrics() {
        assert_eq!(bidi_reorder_visual("Hello World!", false), "Hello World!");
        assert_eq!(bidi_reorder_visual("Hello World!", true), "!Hello World");
        assert_eq!(bidi_reorder_visual("abc \u{202E}123\u{202C} def", false), "abc 321 def");
        assert_eq!(bidi_reorder_visual("abc אבג def", false), "abc גבא def");
        assert_eq!(bidi_reorder_visual("אבג 123 דהו", true), "והד 123 גבא");
        assert_eq!(bidi_reorder_visual("\0", false), "");

        let font = Font { size: 20.0, bold: false, mono: false };
        let m_null = measure_text_styled("\0", &font, None, TextLayout::parse("start", "alphabetic", false), 0.0, 0.0, TextStyleOpts::default());
        assert_eq!(m_null.width, 0.0);

        let m_ltr = measure_text_styled("hello", &font, None, TextLayout::parse("start", "alphabetic", false), 0.0, 0.0, TextStyleOpts { rtl: false, ..Default::default() });
        let m_rtl = measure_text_styled("hello", &font, None, TextLayout::parse("start", "alphabetic", true), 0.0, 0.0, TextStyleOpts { rtl: true, ..Default::default() });
        if m_ltr.width > 0.0 {
            assert!(m_ltr.actual_left < m_ltr.actual_right);
            assert!(m_rtl.actual_left > m_rtl.actual_right);
        }
    }

    #[test]
    fn compositing_shadow_and_zero_alpha_unbounded() {
        // Unbounded `copy` with globalAlpha = 0 clears destination.
        let mut c = Canvas2D::new_cpu_only(20, 20);
        c.fill_rect(0.0, 0.0, 20.0, 20.0, &Brush::color([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(px(&mut c, 5, 5), [255, 0, 0, 255]);
        let zero_copy = Brush { paint: Paint::Color([0.0, 1.0, 0.0, 1.0]), alpha: 0.0, op: Composite::Copy };
        c.fill_rect(0.0, 0.0, 10.0, 10.0, &zero_copy);
        assert_eq!(px(&mut c, 5, 5), [0, 0, 0, 0]);

        // Shadow + `copy` per HTML Canvas 2D Drawing Model: shadow is composited
        // first with `copy`, then shape is composited second with `copy` (wiping
        // pixels outside the shape, matching WPT 2d.composite.grid.*.shadow.*).
        let mut c2 = Canvas2D::new_cpu_only(40, 40);
        c2.fill_rect(0.0, 0.0, 40.0, 40.0, &Brush::color([0.0, 0.0, 1.0, 1.0]));
        c2.shadow = Shadow::new([0.0, 1.0, 0.0, 1.0], 0.0, (10.0, 0.0));
        let red_copy = Brush { paint: Paint::Color([1.0, 0.0, 0.0, 1.0]), alpha: 1.0, op: Composite::Copy };
        c2.fill_rect(5.0, 5.0, 10.0, 10.0, &red_copy);
        // Shape at (8, 8) is red; shadow-only at (18, 8) and uncovered at (1, 1) are cleared by second `copy` pass.
        assert_eq!(px(&mut c2, 8, 8), [255, 0, 0, 255]);
        assert_eq!(px(&mut c2, 18, 8), [0, 0, 0, 0]);
        assert_eq!(px(&mut c2, 1, 1), [0, 0, 0, 0]);
    }

    #[test]
    fn round_rect_elliptical_and_grapheme_clusters() {
        // Elliptical roundRect preserves distinct rx/ry radii.
        let mut c = Canvas2D::new_cpu_only(100, 100);
        c.round_rect_xy(0.0, 0.0, 100.0, 100.0, [40.0; 4], [10.0; 4]);
        c.fill(&Brush::color([0.0, 1.0, 0.0, 1.0]), FillRule::NonZero);
        // (1, 1) is outside the 40x10 corner ellipse; (15, 15) is inside (since ry=10 < 15).
        assert_eq!(px(&mut c, 1, 1)[3], 0);
        assert_eq!(px(&mut c, 15, 15), [0, 255, 0, 255]);

        // UAX #29 grapheme clusters (matching WPT 2d.text.measure.text-clusters-split.tentative).
        let starts = |s: &str| -> Vec<usize> {
            split_grapheme_clusters(s).into_iter().map(|(_, _, u0, _)| u0).collect()
        };
        assert_eq!(starts("ABC \u{263A}\u{FE0F}\u{2764}\u{FE0F}"), vec![0, 1, 2, 3, 4, 6]);
        assert_eq!(starts("X\u{200D}Y"), vec![0, 2]);
        assert_eq!(starts("\u{1FFFD}\u{200D}\u{1FFFD}"), vec![0]);

        // Variation selectors VS15 vs VS16 produce distinct widths.
        let font = Font { size: 32.0, bold: false, mono: false };
        let layout = TextLayout::parse("left", "alphabetic", false);
        let w15 = measure_text_styled("\u{2693}\u{FE0E}", &font, None, layout, 0.0, 0.0, TextStyleOpts::default()).width;
        let w16 = measure_text_styled("\u{2693}\u{FE0F}", &font, None, layout, 0.0, 0.0, TextStyleOpts::default()).width;
        assert_ne!(w15, w16, "VS15 and VS16 widths should differ");
    }
}
