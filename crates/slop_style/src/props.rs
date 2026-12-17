//! Shorthand expansion: `margin`, `border`, `font`, `background`, ... into the
//! longhands the style system computes.

use crate::values::{contains_var, is_color, keyword, non_ws};
use slop_css::{ComponentValue as CV, Token};

pub const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

/// Every longhand we compute. Anything else is ignored.
pub const LONGHANDS: &[&str] = &[
    "display", "position", "float", "visibility", "pointer-events", "cursor", "opacity", "color", "background-color", "font-family", "font-size",
    "font-weight", "font-style", "line-height", "text-align", "text-decoration-line", "text-transform", "white-space-collapse", "text-wrap-mode", "word-break", "writing-mode", "overflow-wrap", "line-break",
    "list-style-type", "vertical-align", "margin-top", "margin-right", "margin-bottom", "margin-left", "padding-top",
    "padding-right", "padding-bottom", "padding-left", "border-top-width", "border-right-width", "border-bottom-width",
    "border-left-width", "border-top-style", "border-right-style", "border-bottom-style", "border-left-style",
    "border-top-color", "border-right-color", "border-bottom-color", "border-left-color", "width", "height",
    "min-width", "max-width", "min-height", "max-height", "box-sizing", "border-spacing", "left", "top", "clip",
    "clip-path", "text-indent", "letter-spacing", "overflow-x", "overflow-y", "flex-direction", "-webkit-box-orient", "-webkit-box-align", "flex-wrap", "flex-line-count",
    "justify-content", "align-items", "align-self", "flex-grow", "flex-shrink", "flex-basis", "row-gap", "column-gap",
    "right", "bottom", "z-index", "clear", "caption-side", "content", "order", "align-content", "justify-items",
    "justify-self", "grid-template-columns", "grid-template-rows", "grid-template-areas", "grid-auto-columns",
    "grid-auto-rows", "grid-auto-flow", "grid-lanes-pack", "item-pack", "grid-lanes-direction", "grid-column-start", "grid-column-end", "grid-row-start", "grid-row-end",
    "quotes", "mask-image", "mask-position", "mask-size", "mask-repeat", "background-image", "background-position", "background-size", "background-repeat", "background-attachment", "background-origin",
    "border-top-left-radius", "border-top-right-radius", "border-bottom-right-radius", "border-bottom-left-radius",
    "corner-top-left-shape", "corner-top-right-shape", "corner-bottom-right-shape", "corner-bottom-left-shape",
    "box-shadow", "object-fit", "object-position", "object-view-box", "container-type", "container-name", "aspect-ratio", "text-overflow", "transform", "rotate", "scale", "translate",
    "border-collapse", "empty-cells", "table-layout", "list-style-position", "animation-name", "animation-duration", "animation-timing-function", "animation-delay", "animation-iteration-count", "animation-direction", "animation-fill-mode", "animation-play-state", "transition-property", "transition-duration", "transition-timing-function", "transition-delay", "appearance", "max-lines", "block-ellipsis", "continue", "font-variant-caps", "accent-color", "background-clip", "text-fill-color", "column-count", "column-width", "transform-origin", "contain", "content-visibility", "contain-intrinsic-size", "contain-intrinsic-width", "contain-intrinsic-height", "fit-tolerance", "counter-reset", "counter-set", "counter-increment", "filter", "outline-width", "outline-style", "outline-color", "outline-offset", "text-shadow", "word-spacing", "text-justify", "text-decoration-style", "text-decoration-color", "text-decoration-thickness", "text-underline-offset",
    "direction", "unicode-bidi", "backdrop-filter", "mix-blend-mode", "scrollbar-width", "scrollbar-color",
    "resize", "interactivity", "caret-color", "caret-shape", "caret-animation", "text-box-trim", "text-box-edge",
    "text-decoration-skip-ink", "text-decoration-inset", "text-underline-position", "text-emphasis-style", "text-emphasis-color", "text-emphasis-position",
];

/// Flow-relative longhands kept as such through the cascade: which physical
/// side they set depends on the element's `direction`, so `resolve_logical`
/// maps them once that is known (CSS Logical Properties 1, section 4).
pub const LOGICAL: &[&str] = &[
    "margin-inline-start", "margin-inline-end", "padding-inline-start", "padding-inline-end", "inset-inline-start",
    "inset-inline-end", "border-inline-start-width", "border-inline-start-style", "border-inline-start-color",
    "border-inline-end-width", "border-inline-end-style", "border-inline-end-color", "border-start-start-radius",
    "border-start-end-radius", "border-end-start-radius", "border-end-end-radius",
    "corner-start-start-shape", "corner-start-end-shape", "corner-end-start-shape", "corner-end-end-shape",
    "margin-block-start", "margin-block-end",
    "padding-block-start", "padding-block-end", "inset-block-start", "inset-block-end", "border-block-start-width",
    "border-block-start-style", "border-block-start-color", "border-block-end-width", "border-block-end-style",
    "border-block-end-color", "inline-size", "block-size", "min-inline-size", "max-inline-size", "min-block-size",
    "max-block-size", "contain-intrinsic-inline-size", "contain-intrinsic-block-size",
    "scroll-margin-inline-start", "scroll-margin-inline-end", "scroll-margin-block-start", "scroll-margin-block-end",
    "scroll-padding-inline-start", "scroll-padding-inline-end", "scroll-padding-block-start", "scroll-padding-block-end",
];

/// Additional standard CSS3/4 & SVG 2 presentation longhands validated by
/// `crate::syntax` and accepted through `expand()` / CSSOM (`element.style`).
const EXTRA_LONGHANDS: &[&str] = &[
    // SVG 2 presentation properties (already rendered by slop_svg).
    "fill", "stroke", "fill-opacity", "stroke-opacity", "stop-opacity", "flood-opacity",
    "fill-rule", "clip-rule", "stroke-width", "stroke-dasharray", "stroke-dashoffset",
    "stroke-linecap", "stroke-linejoin", "stroke-miterlimit", "stop-color", "flood-color",
    "lighting-color", "marker-start", "marker-mid", "marker-end", "paint-order",
    "shape-rendering", "text-rendering", "dominant-baseline", "alignment-baseline",
    "baseline-shift", "color-interpolation", "color-interpolation-filters", "color-rendering",
    "vector-effect", "text-anchor", "cx", "cy", "x", "y", "r", "rx", "ry", "d",
    // Backgrounds, Borders 3/4, Compositing, Transforms 2.
    "background-position-x", "background-position-y", "background-blend-mode", "isolation",
    "border-image-source", "border-image-slice", "border-image-width", "border-image-outset",
    "border-image-repeat", "border-shape", "perspective", "perspective-origin", "backface-visibility",
    "transform-style", "transform-box",
    // Multi-column 1, Gap Decorations 1 & Fragmentation 3.
    "column-rule-width", "column-rule-style", "column-rule-color", "column-span", "column-fill", "column-height", "column-wrap",
    "row-rule-width", "row-rule-style", "row-rule-color",
    "column-rule-break", "row-rule-break",
    "column-rule-visibility-items", "row-rule-visibility-items",
    "rule-overlap",
    "column-rule-inset-cap-start", "column-rule-inset-cap-end",
    "column-rule-inset-junction-start", "column-rule-inset-junction-end",
    "row-rule-inset-cap-start", "row-rule-inset-cap-end",
    "row-rule-inset-junction-start", "row-rule-inset-junction-end",
    "break-before", "break-after", "break-inside", "orphans", "widows", "box-decoration-break",
    // Text 3/4, Text Decoration 3/4, Writing Modes 3/4, Ruby 1, MathML Core.
    "text-align-last", "hyphens", "tab-size", "hanging-punctuation", "hyphenate-character",
    "hyphenate-limit-chars", "text-wrap-style",
    "text-autospace", "text-spacing-trim", "text-spacing", "text-decoration-skip-spaces",
    "text-orientation", "text-combine-upright",
    "ruby-position", "ruby-align", "ruby-merge", "ruby-overhang", "math-style",
    "math-depth", "math-shift",
    "margin-trim",
    "line-height-step", "block-step-size", "block-step-insert", "block-step-align", "block-step-round",
    // Fonts 3/4.
    "font-kerning", "font-optical-sizing", "font-stretch", "font-size-adjust",
    "font-feature-settings", "font-variation-settings", "font-palette",
    "font-language-override",
    "font-synthesis-weight", "font-synthesis-style", "font-synthesis-small-caps",
    "font-synthesis-position", "font-variant-ligatures", "font-variant-numeric",
    "font-variant-east-asian", "font-variant-position", "font-variant-alternates",
    "font-variant-emoji",
    // UI 3/4, Overflow, Overscroll, Scroll Snap 1, Shapes 1, Motion Path 1, Masking 1.
    "touch-action", "will-change", "overflow-anchor", "overflow-clip-margin",
    "scroll-marker-group", "scroll-target-group",
    "overscroll-behavior-x", "overscroll-behavior-y", "scroll-behavior",
    "scroll-snap-type", "scroll-snap-align", "scroll-snap-stop", "scroll-initial-target",
    "scroll-margin-top", "scroll-margin-right", "scroll-margin-bottom", "scroll-margin-left",
    "scroll-padding-top", "scroll-padding-right", "scroll-padding-bottom", "scroll-padding-left",
    "user-select", "color-scheme", "print-color-adjust",
    "forced-color-adjust", "image-orientation", "image-rendering", "scrollbar-gutter", "shape-outside",
    "shape-margin", "shape-image-threshold", "offset-path", "offset-distance",
    "offset-rotate", "offset-anchor", "offset-position", "mask-clip", "mask-composite",
    "mask-mode", "mask-origin", "mask-type", "mask-border-mode", "mask-border-source", "mask-border-slice",
    "mask-border-width", "mask-border-outset", "mask-border-repeat",
    "list-style-image", "container-name", "field-sizing", "interpolate-size", "overlay",
    "transition-behavior", "animation-composition", "view-transition-name", "view-transition-class",
    "view-transition-group", "anchor-name",
    // Anchor Positioning 1.
    "anchor-scope", "position-anchor", "position-area", "position-try-fallbacks", "position-try-order", "position-visibility",
    // Scroll-Driven Animations 1.
    "animation-timeline", "animation-range-start", "animation-range-end",
    "scroll-timeline-name", "scroll-timeline-axis",
    "view-timeline-name", "view-timeline-axis", "view-timeline-inset",
    "timeline-scope",
    "zoom",
];

/// The longhands a computed style lists (CSSOM 6.6, the computed style
/// declaration): every one we know, sorted, with vendor-prefixed ones last.
pub fn computed_property_names() -> &'static [&'static str] {
    static NAMES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = LONGHANDS.iter().chain(EXTRA_LONGHANDS.iter()).chain(LOGICAL.iter()).copied().collect();
        names.sort_by(|a, b| (a.starts_with('-'), *a).cmp(&(b.starts_with('-'), *b)));
        names.dedup();
        names
    })
}

fn longhand(name: &str) -> Option<&'static str> {
    static INDEX: std::sync::OnceLock<crate::values::FastMap<&'static str, ()>> = std::sync::OnceLock::new();
    let index = INDEX.get_or_init(|| LONGHANDS.iter().chain(EXTRA_LONGHANDS.iter()).map(|&l| (l, ())).collect());
    index.get_key_value(name).map(|(k, _)| *k)
}

/// A longhand or one of the `LOGICAL` ones.
fn known(name: &str) -> Option<&'static str> {
    longhand(name).or_else(|| LOGICAL.iter().find(|l| **l == name).copied())
}

pub fn is_logical(name: &str) -> bool {
    name.contains("inline-")
        || name.contains("block-")
        || name.starts_with("border-start-")
        || name.starts_with("border-end-")
        || name.starts_with("corner-start-")
        || name.starts_with("corner-end-")
}

/// Physical side indices (`0=top, 1=right, 2=bottom, 3=left`) for a logical
/// axis (`"block"` or `"inline"`) in the given direction and writing mode
/// (`0=horizontal-tb, 1=vertical-rl, 2=vertical-lr, 3=sideways-lr, 4=sideways-rl`).
pub fn logical_side_indices(axis: &str, rtl: bool, writing_mode: u8) -> Option<(usize, usize)> {
    match axis {
        "block" => Some(match writing_mode {
            1 | 4 => (1, 3),
            2 | 3 => (3, 1),
            _ => (0, 2),
        }),
        "inline" => {
            let vertical = writing_mode != 0;
            let upward = (writing_mode == 3) != rtl;
            Some(match (vertical, upward, rtl) {
                (false, _, false) => (3, 1),
                (false, _, true) => (1, 3),
                (true, false, _) => (0, 2),
                (true, true, _) => (2, 0),
            })
        }
        _ => None,
    }
}

/// Physical side index (`0=top, 1=right, 2=bottom, 3=left`) for a logical side
/// (`"block-start"`, `"block-end"`, `"inline-start"`, `"inline-end"`).
pub fn logical_side_index(side: &str, rtl: bool, writing_mode: u8) -> Option<usize> {
    let (axis, end) = match side {
        "block-start" => ("block", false),
        "block-end" => ("block", true),
        "inline-start" => ("inline", false),
        "inline-end" => ("inline", true),
        _ => return None,
    };
    let (s, e) = logical_side_indices(axis, rtl, writing_mode)?;
    Some(if end { e } else { s })
}

/// Expand a logical property (longhand or shorthand) into the physical longhand
/// names it covers for the given `rtl` and `writing_mode`. Returns `None` if
/// `name` is not a logical property or shorthand.
pub fn logical_to_physical_longhands(name: &str, rtl: bool, writing_mode: u8) -> Option<Vec<&'static str>> {
    if let Some(p) = physical(name, rtl, writing_mode) {
        return Some(vec![p]);
    }
    if !(name.contains("-block") || name.contains("-inline")) {
        return None;
    }
    let mut expanded = Vec::new();
    expand(name, &[CV::Token(Token::Ident("initial".into()))], &mut expanded);
    let mut out = Vec::new();
    for (p, _) in expanded {
        if let Some(phys) = physical(p, rtl, writing_mode) {
            if !out.contains(&phys) {
                out.push(phys);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The physical longhand a `LOGICAL` one sets in the given direction and
/// writing mode (0 horizontal-tb, 1 vertical-rl, 2 vertical-lr, 3 sideways-lr, 4 sideways-rl).
pub fn physical(name: &str, rtl: bool, writing_mode: u8) -> Option<&'static str> {
    if !is_logical(name) {
        return None;
    }
    let vertical = writing_mode != 0;
    // sideways-lr runs its lines bottom to top.
    let upward = (writing_mode == 3) != rtl;
    let (start, end) = match (vertical, upward, rtl) {
        (false, _, false) => ("left", "right"),
        (false, _, true) => ("right", "left"),
        (true, false, _) => ("top", "bottom"),
        (true, true, _) => ("bottom", "top"),
    };
    let (block_start, block_end) = match writing_mode {
        1 | 4 => ("right", "left"),
        2 | 3 => ("left", "right"),
        _ => ("top", "bottom"),
    };
    let size = |inline: bool| if inline != vertical { "width" } else { "height" };
    let mapped = if let Some(corner) = name.strip_prefix("border-").and_then(|r| r.strip_suffix("-radius")) {
        let (block, inline) = corner.split_once('-')?;
        if !matches!(block, "start" | "end") || !matches!(inline, "start" | "end") {
            return None;
        }
        let b = if block == "start" { block_start } else { block_end };
        let i = if inline == "start" { start } else { end };
        // Corners are named top or bottom first.
        let (v, h) = if matches!(b, "top" | "bottom") { (b, i) } else { (i, b) };
        format!("border-{v}-{h}-radius")
    } else if let Some(corner) = name.strip_prefix("corner-").and_then(|r| r.strip_suffix("-shape")) {
        let (block, inline) = corner.split_once('-')?;
        if !matches!(block, "start" | "end") || !matches!(inline, "start" | "end") {
            return None;
        }
        let b = if block == "start" { block_start } else { block_end };
        let i = if inline == "start" { start } else { end };
        let (v, h) = if matches!(b, "top" | "bottom") { (b, i) } else { (i, b) };
        format!("corner-{v}-{h}-shape")
    } else if let Some(side) = name.strip_prefix("inset-") {
        side.replace("inline-start", start).replace("inline-end", end).replace("block-start", block_start).replace("block-end", block_end)
    } else if let Some(rest) = name.strip_suffix("inline-size") {
        format!("{rest}{}", size(true))
    } else if let Some(rest) = name.strip_suffix("block-size") {
        format!("{rest}{}", size(false))
    } else {
        name.replace("inline-start", start).replace("inline-end", end).replace("block-start", block_start).replace("block-end", block_end)
    };
    longhand(&mapped)
}

/// Fold the flow-relative entries of a cascaded declaration map into the
/// physical ones they share a value with: whichever came later in cascade
/// order (`seq`) wins (CSS Logical Properties 1, section 4).
pub fn resolve_logical<'a>(
    specified: &mut crate::values::FastMap<&'static str, &'a [CV]>,
    shadowed: &mut crate::values::FastMap<&'static str, Vec<&'a [CV]>>,
    seq: &crate::values::FastMap<&'static str, usize>,
    rtl: bool,
    writing_mode: u8,
) {
    for name in LOGICAL {
        let Some(v) = specified.remove(name) else { continue };
        let Some(target) = physical(name, rtl, writing_mode) else { continue };
        let order = seq.get(name).copied().unwrap_or(0);
        if !specified.contains_key(target) || seq.get(target).is_none_or(|&t| t < order) {
            if let Some(old) = specified.insert(target, v) {
                shadowed.entry(target).or_default().push(old);
            }
        }
    }
}

const BORDER_STYLES: &[&str] = &["none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset", "outset"];

fn is_global(values: &[CV]) -> bool {
    keyword(values).is_some_and(|k| matches!(k.as_str(), "inherit" | "initial" | "unset" | "revert" | "revert-layer"))
}

/// `<overflow>{1,2}` for the shorthand, one value for a longhand.
fn valid_overflow(values: &[CV], shorthand: bool) -> bool {
    if is_global(values) || contains_var(values) {
        return true;
    }
    let it = non_ws(values);
    let max = if shorthand { 2 } else { 1 };
    !it.is_empty() && it.len() <= max && it.iter().all(|v| v.ident().is_some_and(|k| matches!(k.to_ascii_lowercase().as_str(), "visible" | "hidden" | "clip" | "scroll" | "auto" | "overlay")))
}

fn initial() -> Vec<CV> {
    vec![CV::Token(Token::Ident("initial".into()))]
}

/// Split a value into space-separated items (each a one-element vector).
fn items(values: &[CV]) -> Vec<Vec<CV>> {
    non_ws(values).into_iter().map(|v| vec![v.clone()]).collect()
}

/// 1–4 values to top/right/bottom/left.
fn four(values: &[CV]) -> Option<[Vec<CV>; 4]> {
    let it = items(values);
    Some(match it.len() {
        1 => [it[0].clone(), it[0].clone(), it[0].clone(), it[0].clone()],
        2 => [it[0].clone(), it[1].clone(), it[0].clone(), it[1].clone()],
        3 => [it[0].clone(), it[1].clone(), it[2].clone(), it[1].clone()],
        4 => [it[0].clone(), it[1].clone(), it[2].clone(), it[3].clone()],
        _ => return None,
    })
}

/// Logical sides: block sides map to physical ones for horizontal text;
/// inline sides stay flow-relative until the direction is known.
fn logical_side(s: &str) -> Option<&'static [&'static str]> {
    Some(match s {
        "block" => &["block-start", "block-end"],
        "inline" => &["inline-start", "inline-end"],
        "block-start" => &["block-start"],
        "block-end" => &["block-end"],
        "inline-start" => &["inline-start"],
        "inline-end" => &["inline-end"],
        _ => return None,
    })
}

/// Expand one declaration into longhands. Unknown properties produce nothing.
pub fn expand(name: &str, value: &[CV], out: &mut Vec<(&'static str, Vec<CV>)>) {
    // An invalid declaration is dropped, so it cannot override an earlier
    // valid one (`overflow-x: auto; overflow: -moz-scrollbars-none`).
    if matches!(name, "overflow" | "overflow-x" | "overflow-y" | "overflow-inline" | "overflow-block") && !valid_overflow(value, name == "overflow") {
        return;
    }
    if let Some(l) = longhand(name) {
        out.push((l, value.to_vec()));
        return;
    }
    if crate::anchor::expand(name, value, out) {
        return;
    }
    if crate::gaps::expand(name, value, out) {
        return;
    }
    if crate::corner_shape::expand(name, value, out) {
        return;
    }
    if name == "-webkit-background-clip" || name == "-webkit-text-fill-color" {
        out.push((if name == "-webkit-background-clip" { "background-clip" } else { "text-fill-color" }, value.to_vec()));
        return;
    }
    if let Some(l) = name.strip_prefix("-webkit-").filter(|l| matches!(*l, "mask-image" | "mask-position" | "mask-size" | "mask-repeat" | "backdrop-filter" | "flex-basis" | "flex-grow" | "flex-shrink" | "flex-direction" | "flex-wrap" | "align-items" | "align-self" | "align-content" | "justify-content" | "order")).and_then(longhand) {
        out.push((l, value.to_vec()));
        return;
    }
    if name == "-webkit-line-clamp" {
        if is_global(value) {
            out.push(("max-lines", value.to_vec()));
            out.push(("block-ellipsis", value.to_vec()));
            out.push(("continue", value.to_vec()));
            return;
        }
        let it = non_ws(value);
        if it.len() == 1 {
            if it[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                out.push(("max-lines", vec![CV::Token(Token::Ident("auto".into()))]));
                out.push(("block-ellipsis", vec![CV::Token(Token::Ident("no-ellipsis".into()))]));
                out.push(("continue", vec![CV::Token(Token::Ident("normal".into()))]));
            } else if matches!(it[0], CV::Token(Token::Number(n, true)) if *n >= 1.0 && n.is_finite()) || matches!(it[0], CV::Function { .. }) {
                out.push(("max-lines", vec![it[0].clone()]));
                out.push(("block-ellipsis", vec![CV::Token(Token::Ident("ellipsis".into()))]));
                out.push(("continue", vec![CV::Token(Token::Ident("-webkit-legacy".into()))]));
            }
        }
        return;
    }
    if name == "line-clamp" {
        if is_global(value) {
            out.push(("max-lines", value.to_vec()));
            out.push(("block-ellipsis", value.to_vec()));
            out.push(("continue", value.to_vec()));
            return;
        }
        let mut it = non_ws(value);
        if it.is_empty() {
            return;
        }
        if it.len() == 1 && it[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            out.push(("max-lines", vec![CV::Token(Token::Ident("auto".into()))]));
            out.push(("block-ellipsis", vec![CV::Token(Token::Ident("no-ellipsis".into()))]));
            out.push(("continue", vec![CV::Token(Token::Ident("normal".into()))]));
            return;
        }
        let legacy = it.last().is_some_and(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("-webkit-legacy")));
        if legacy {
            it.pop();
        }
        if it.is_empty() || it.len() > 3 {
            return;
        }
        let mut num: Option<CV> = None;
        let mut has_auto = false;
        let mut ellipsis: Option<CV> = None;
        for tok in it {
            if tok.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
                if has_auto {
                    return;
                }
                has_auto = true;
            } else if tok.ident().is_some_and(|w| w.eq_ignore_ascii_case("no-ellipsis") || w.eq_ignore_ascii_case("ellipsis"))
                || matches!(tok, CV::Token(Token::Str(_)))
            {
                if ellipsis.is_some() {
                    return;
                }
                ellipsis = Some(tok.clone());
            } else if matches!(tok, CV::Token(Token::Number(n, true)) if *n >= 1.0 && n.is_finite()) || matches!(tok, CV::Function { .. }) {
                if num.is_some() {
                    return;
                }
                num = Some(tok.clone());
            } else {
                return;
            }
        }
        let max_lines = match (num, has_auto) {
            (Some(n), true) => vec![n, CV::Token(Token::Whitespace), CV::Token(Token::Ident("auto".into()))],
            (Some(n), false) => vec![n],
            (None, _) => vec![CV::Token(Token::Ident("auto".into()))],
        };
        let block_ellipsis = match ellipsis {
            Some(e) => vec![e],
            None => vec![CV::Token(Token::Ident("ellipsis".into()))],
        };
        let cont = if legacy { "-webkit-legacy" } else { "collapse" };
        out.push(("max-lines", max_lines));
        out.push(("block-ellipsis", block_ellipsis));
        out.push(("continue", vec![CV::Token(Token::Ident(cont.into()))]));
        return;
    }
    if name == "-webkit-appearance" || name == "-moz-appearance" {
        out.push(("appearance", value.to_vec()));
        return;
    }
    // font-width is font-stretch's new name; the style system keeps the old one.
    if name == "font-width" {
        out.push(("font-stretch", value.to_vec()));
        return;
    }
    if name == "word-wrap" {
        out.push(("overflow-wrap", value.to_vec()));
        return;
    }
    if name == "text-justify" {
        let kw = non_ws(value).first().and_then(|v| v.ident()).map(str::to_ascii_lowercase);
        if kw.as_deref() == Some("distribute") && non_ws(value).len() == 1 {
            out.push(("text-justify", vec![CV::Token(Token::Ident("inter-character".into()))]));
            return;
        }
    }
    if matches!(name, "page-break-before" | "page-break-after") {
        let target = if name == "page-break-before" { "break-before" } else { "break-after" };
        let kw = non_ws(value).first().and_then(|v| v.ident()).map(str::to_ascii_lowercase);
        let mapped = match kw.as_deref() {
            Some("always") => vec![CV::Token(Token::Ident("page".into()))],
            _ => value.to_vec(),
        };
        out.push((target, mapped));
        return;
    }
    if name == "page-break-inside" {
        out.push(("break-inside", value.to_vec()));
        return;
    }
    // Logical sizes stay logical until the writing mode is known.
    if let Some(l) = LOGICAL.iter().find(|l| l.ends_with("-size") && **l == name) {
        out.push((l, value.to_vec()));
        return;
    }
    // Logical sizes map to physical ones for horizontal text.
    let physical = match name {
        "overflow-inline" => Some("overflow-x"),
        "overflow-block" => Some("overflow-y"),
        "overscroll-behavior-inline" => Some("overscroll-behavior-x"),
        "overscroll-behavior-block" => Some("overscroll-behavior-y"),
        _ => None,
    };
    if let Some(p) = physical.and_then(longhand) {
        out.push((p, value.to_vec()));
        return;
    }
    // Logical corners: border-<block>-<inline>-radius (keep both horizontal and vertical radii).
    let corner = match name {
        "border-start-start-radius" => Some("start-start"),
        "border-start-end-radius" => Some("start-end"),
        "border-end-start-radius" => Some("end-start"),
        "border-end-end-radius" => Some("end-end"),
        _ => None,
    };
    if let Some(corner) = corner {
        if let Some(l) = known(&format!("border-{corner}-radius")) {
            out.push((l, value.to_vec()));
        }
        return;
    }
    let global = is_global(value);
    let mut push = |prop: String, v: Vec<CV>| {
        if let Some(l) = known(&prop) {
            out.push((l, v));
        }
    };

    // margin, padding, scroll-margin, scroll-padding, border-width, border-style, border-color (four sides).
    let box_four = match name {
        "margin" => Some(("margin-", "")),
        "padding" => Some(("padding-", "")),
        "scroll-margin" => Some(("scroll-margin-", "")),
        "scroll-padding" => Some(("scroll-padding-", "")),
        "border-width" => Some(("border-", "-width")),
        "border-style" => Some(("border-", "-style")),
        "border-color" => Some(("border-", "-color")),
        _ => None,
    };
    if let Some((pre, post)) = box_four {
        if global {
            for s in SIDES {
                push(format!("{pre}{s}{post}"), value.to_vec());
            }
        } else if let Some(vals) = four(value) {
            for (s, v) in SIDES.iter().zip(vals) {
                push(format!("{pre}{s}{post}"), v);
            }
        }
        return;
    }

    // margin-block, padding-inline-start, scroll-margin-inline, scroll-padding-block, ...
    for prefix in ["margin-", "padding-", "inset-", "scroll-margin-", "scroll-padding-"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if let Some(sides) = logical_side(rest) {
                let it = items(value);
                for (i, side) in sides.iter().enumerate() {
                    let v = if global { value.to_vec() } else { it.get(i).or(it.first()).cloned().unwrap_or_default() };
                    let target = format!("{prefix}{side}");
                    push(target, v);
                }
                return;
            }
        }
    }

    if name == "border-image" {
        let longhands = ["border-image-source", "border-image-slice", "border-image-width", "border-image-outset", "border-image-repeat"];
        if global {
            for l in longhands {
                push(l.into(), value.to_vec());
            }
        } else if let Some(expanded) = crate::border_image::expand_shorthand(value) {
            for (l, v) in longhands.iter().zip(expanded) {
                push((*l).into(), v);
            }
        }
        return;
    }
    if name == "border-radius" || name == "-webkit-border-radius" || name == "-moz-border-radius" {
        let corners = ["top-left", "top-right", "bottom-right", "bottom-left"];
        if global {
            for c in corners {
                push(format!("border-{c}-radius"), value.to_vec());
            }
        } else {
            let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
            let h_part = parts.next().unwrap_or(&[]);
            let v_part = parts.next();
            if parts.next().is_some() {
                return;
            }
            if let Some(h_vals) = four(h_part) {
                let v_vals = match v_part {
                    Some(vp) => match four(vp) {
                        Some(vv) => vv,
                        None => return,
                    },
                    None => h_vals.clone(),
                };
                for i in 0..4 {
                    let mut combined = h_vals[i].clone();
                    if v_vals[i] != h_vals[i] {
                        combined.push(CV::Token(Token::Whitespace));
                        combined.extend(v_vals[i].iter().cloned());
                    }
                    push(format!("border-{}-radius", corners[i]), combined);
                }
            }
        }
        return;
    }
    // CSS Borders 4 §3.2: border-<side>-radius side shorthands (1-2 values, optional / 1-2 values).
    let side_radius: Option<[&str; 2]> = match name {
        "border-top-radius" => Some(["border-top-left-radius", "border-top-right-radius"]),
        "border-right-radius" => Some(["border-top-right-radius", "border-bottom-right-radius"]),
        "border-bottom-radius" => Some(["border-bottom-left-radius", "border-bottom-right-radius"]),
        "border-left-radius" => Some(["border-top-left-radius", "border-bottom-left-radius"]),
        "border-block-start-radius" => Some(["border-start-start-radius", "border-start-end-radius"]),
        "border-block-end-radius" => Some(["border-end-start-radius", "border-end-end-radius"]),
        "border-inline-start-radius" => Some(["border-start-start-radius", "border-end-start-radius"]),
        "border-inline-end-radius" => Some(["border-start-end-radius", "border-end-end-radius"]),
        _ => None,
    };
    if let Some([c0, c1]) = side_radius {
        if global {
            push(c0.into(), value.to_vec());
            push(c1.into(), value.to_vec());
        } else {
            let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
            let h_part = parts.next().unwrap_or(&[]);
            let v_part = parts.next();
            if parts.next().is_some() {
                return;
            }
            let two = |s: &[CV]| -> Option<[Vec<CV>; 2]> {
                let it = items(s);
                match it.len() {
                    1 => Some([it[0].clone(), it[0].clone()]),
                    2 => Some([it[0].clone(), it[1].clone()]),
                    _ => None,
                }
            };
            if let Some(h_vals) = two(h_part) {
                let v_vals = match v_part {
                    Some(vp) => match two(vp) {
                        Some(vv) => vv,
                        None => return,
                    },
                    None => h_vals.clone(),
                };
                for (c, i) in [(c0, 0), (c1, 1)] {
                    let mut combined = h_vals[i].clone();
                    if v_vals[i] != h_vals[i] {
                        combined.push(CV::Token(Token::Whitespace));
                        combined.extend(v_vals[i].iter().cloned());
                    }
                    push(c.into(), combined);
                }
            }
        }
        return;
    }
    // border, border-top, border-inline, border-block-start-color, ...
    if let Some(rest) = name.strip_prefix("border") {
        let (sides, part): (Vec<&str>, Option<&str>) = if rest.is_empty() {
            (SIDES.to_vec(), None)
        } else {
            let rest = rest.strip_prefix('-').unwrap_or(rest);
            let (side, part) = match rest.rsplit_once('-') {
                Some((s, p)) if matches!(p, "width" | "style" | "color") => (s, Some(p)),
                _ => (rest, None),
            };
            if let Some(&s) = SIDES.iter().find(|s| **s == side) {
                (vec![s], part)
            } else if let Some(l) = logical_side(side) {
                (l.to_vec(), part)
            } else if let Some(corner) = ["top-left", "top-right", "bottom-right", "bottom-left"].iter().find(|c| side.starts_with(*c)) {
                // border-top-left-radius: the first (horizontal) value.
                if part.is_none() && rest.ends_with("radius") {
                    let first = items(value).into_iter().next().unwrap_or_default();
                    push(format!("border-{corner}-radius"), if global { value.to_vec() } else { first });
                }
                return;
            } else {
                return; // border-image, border-collapse, ...
            }
        };
        if let Some(part) = part {
            let it = items(value);
            for (i, s) in sides.iter().enumerate() {
                let v = if global || sides.len() == 1 {
                    value.to_vec()
                } else {
                    it.get(i).or(it.first()).cloned().unwrap_or_default()
                };
                push(format!("border-{s}-{part}"), v);
            }
            return;
        }
        let (mut width, mut style, mut color) = (initial(), initial(), initial());
        if global {
            (width, style, color) = (value.to_vec(), value.to_vec(), value.to_vec());
        } else {
            for item in items(value) {
                let kw = keyword(&item);
                if kw.as_deref().is_some_and(|k| BORDER_STYLES.contains(&k)) {
                    style = item;
                } else if is_color(&item) {
                    color = item;
                } else {
                    width = item;
                }
            }
        }
        for s in sides {
            push(format!("border-{s}-width"), width.clone());
            push(format!("border-{s}-style"), style.clone());
            push(format!("border-{s}-color"), color.clone());
        }
        // CSS Backgrounds 3 §4.4: the `border` shorthand also resets `border-image`.
        if rest.is_empty() {
            for l in ["border-image-source", "border-image-slice", "border-image-width", "border-image-outset", "border-image-repeat"] {
                push(l.into(), if global { value.to_vec() } else { initial() });
            }
        }
        return;
    }

    match name {
        "columns" => {
            if global {
                push("column-count".into(), value.to_vec());
                push("column-width".into(), value.to_vec());
                push("column-height".into(), value.to_vec());
                push("column-wrap".into(), value.to_vec());
            } else {
                let auto_tok = || vec![CV::Token(Token::Ident("auto".into()))];
                let (mut count, mut width, mut height) = (auto_tok(), auto_tok(), auto_tok());
                let (mut seen_count, mut seen_width) = (false, false);
                let items = non_ws(value);
                let slash = items.iter().position(|v| matches!(v, CV::Token(Token::Delim('/'))));
                let before = slash.map_or(items.as_slice(), |i| &items[..i]);
                let after = slash.map(|i| &items[i + 1..]);
                for &v in before {
                    match v {
                        CV::Token(Token::Number(n, _)) if *n == 0.0 && !seen_width => {
                            width = vec![CV::Token(Token::Dimension(0.0, "px".into()))];
                            seen_width = true;
                        }
                        CV::Token(Token::Number(n, _)) if *n >= 1.0 && !seen_count => {
                            count = vec![v.clone()];
                            seen_count = true;
                        }
                        CV::Token(Token::Dimension(..)) if !seen_width => {
                            width = vec![v.clone()];
                            seen_width = true;
                        }
                        CV::Function { .. } if !seen_width => {
                            width = vec![v.clone()];
                            seen_width = true;
                        }
                        _ => {}
                    }
                }
                if let Some(&[h]) = after {
                    height = match h {
                        CV::Token(Token::Number(n, _)) if *n == 0.0 => vec![CV::Token(Token::Dimension(0.0, "px".into()))],
                        _ => vec![h.clone()],
                    };
                }
                push("column-count".into(), count);
                push("column-width".into(), width);
                push("column-height".into(), height);
                push("column-wrap".into(), auto_tok());
            }
        }
        "caret" => {
            let longhands = ["caret-color", "caret-animation", "caret-shape"];
            if global {
                for l in longhands {
                    push(l.into(), value.to_vec());
                }
            } else {
                let mut color: Option<Vec<CV>> = None;
                let mut anim: Option<Vec<CV>> = None;
                let mut shape: Option<Vec<CV>> = None;
                let mut autos = 0u8;
                let mut valid = true;
                for v in non_ws(value) {
                    let one = vec![v.clone()];
                    match v.ident().map(str::to_ascii_lowercase).as_deref() {
                        Some("auto") => autos += 1,
                        Some("manual") => {
                            if anim.is_some() { valid = false; break; }
                            anim = Some(one);
                        }
                        Some("bar" | "block" | "underscore") => {
                            if shape.is_some() { valid = false; break; }
                            shape = Some(one);
                        }
                        _ if is_color(&one) => {
                            if color.is_some() { valid = false; break; }
                            color = Some(one);
                        }
                        _ => { valid = false; break; }
                    }
                }
                let missing = usize::from(color.is_none()) + usize::from(anim.is_none()) + usize::from(shape.is_none());
                if valid && (autos as usize) <= missing {
                    let auto_tok = || vec![CV::Token(Token::Ident("auto".into()))];
                    push("caret-color".into(), color.unwrap_or_else(auto_tok));
                    push("caret-animation".into(), anim.unwrap_or_else(auto_tok));
                    push("caret-shape".into(), shape.unwrap_or_else(auto_tok));
                }
            }
        }
        "outline" => {
            let longhands = ["outline-width", "outline-style", "outline-color"];
            if global {
                for l in longhands {
                    push(l.into(), value.to_vec());
                }
            } else {
                let (mut width, mut style, mut color) = (
                    vec![CV::Token(Token::Ident("medium".into()))],
                    vec![CV::Token(Token::Ident("none".into()))],
                    vec![CV::Token(Token::Ident("auto".into()))],
                );
                let mut valid = true;
                for v in non_ws(value) {
                    let one = vec![v.clone()];
                    match v.ident().map(str::to_ascii_lowercase) {
                        Some(k) if k == "hidden" || k == "invert" => {
                            valid = false;
                            break;
                        }
                        Some(k) if BORDER_STYLES.contains(&k.as_str()) || k == "auto" => style = one,
                        Some(k) if matches!(k.as_str(), "thin" | "medium" | "thick") => width = one,
                        _ if is_color(&one) => color = one,
                        _ => width = one,
                    }
                }
                if valid {
                    push("outline-width".into(), width);
                    push("outline-style".into(), style);
                    push("outline-color".into(), color);
                }
            }
        }
        "animation" | "-webkit-animation" => {
            let lists = if global { Default::default() } else { crate::animation::expand_animation(value) };
            for (name, list) in crate::animation::ANIMATION_LONGHANDS.iter().zip(lists) {
                push((*name).into(), if global { value.to_vec() } else { list });
            }
            for reset_only in ["animation-timeline", "animation-range-start", "animation-range-end"] {
                push(reset_only.into(), if global { value.to_vec() } else { initial() });
            }
        }
        "scroll-timeline" | "view-timeline" => {
            let (name_prop, axis_prop) = if name == "scroll-timeline" {
                ("scroll-timeline-name", "scroll-timeline-axis")
            } else {
                ("view-timeline-name", "view-timeline-axis")
            };
            if global {
                push(name_prop.into(), value.to_vec());
                push(axis_prop.into(), value.to_vec());
            } else {
                let mut names: Vec<CV> = Vec::new();
                let mut axes: Vec<CV> = Vec::new();
                for (li, layer) in value.split(|v| *v == CV::Token(Token::Comma)).enumerate() {
                    if li > 0 {
                        names.push(CV::Token(Token::Comma));
                        names.push(CV::Token(Token::Whitespace));
                        axes.push(CV::Token(Token::Comma));
                        axes.push(CV::Token(Token::Whitespace));
                    }
                    let items = non_ws(layer);
                    names.push(items.first().map(|v| (*v).clone()).unwrap_or_else(|| CV::Token(Token::Ident("none".into()))));
                    axes.push(items.get(1).map(|v| (*v).clone()).unwrap_or_else(|| CV::Token(Token::Ident("block".into()))));
                }
                push(name_prop.into(), names);
                push(axis_prop.into(), axes);
            }
        }
        "animation-range" => {
            if global {
                push("animation-range-start".into(), value.to_vec());
                push("animation-range-end".into(), value.to_vec());
            } else {
                let is_range_name = |v: &CV| {
                    v.ident().is_some_and(|s| matches!(
                        s.to_ascii_lowercase().as_str(),
                        "cover" | "contain" | "entry" | "exit" | "entry-crossing" | "exit-crossing"
                    ))
                };
                let mut starts: Vec<CV> = Vec::new();
                let mut ends: Vec<CV> = Vec::new();
                for (li, layer) in value.split(|v| *v == CV::Token(Token::Comma)).enumerate() {
                    if li > 0 {
                        starts.push(CV::Token(Token::Comma));
                        starts.push(CV::Token(Token::Whitespace));
                        ends.push(CV::Token(Token::Comma));
                        ends.push(CV::Token(Token::Whitespace));
                    }
                    let items = non_ws(layer);
                    // Parse first <animation-range-start> and optional second <animation-range-end>.
                    let (s_end, start_name_only) = if items.is_empty() {
                        (0, None)
                    } else if is_range_name(items[0]) {
                        if items.len() >= 2 && !is_range_name(items[1]) && items[1].ident().map(|s| s.eq_ignore_ascii_case("normal")) != Some(true) {
                            (2, None)
                        } else {
                            (1, Some(items[0].clone()))
                        }
                    } else {
                        (1, None)
                    };
                    for (k, t) in items[..s_end].iter().enumerate() {
                        if k > 0 { starts.push(CV::Token(Token::Whitespace)); }
                        starts.push((*t).clone());
                    }
                    if s_end < items.len() {
                        for (k, t) in items[s_end..].iter().enumerate() {
                            if k > 0 { ends.push(CV::Token(Token::Whitespace)); }
                            ends.push((*t).clone());
                        }
                    } else if let Some(nm) = start_name_only {
                        ends.push(nm);
                    } else {
                        ends.push(CV::Token(Token::Ident("normal".into())));
                    }
                }
                push("animation-range-start".into(), starts);
                push("animation-range-end".into(), ends);
            }
        }
        "transition" | "-webkit-transition" => {
            let lists = if global { Default::default() } else { crate::animation::expand_transition(value) };
            for (name, list) in crate::animation::TRANSITION_LONGHANDS.iter().zip(lists) {
                push((*name).into(), if global { value.to_vec() } else { list });
            }
        }
        "background" => {
            let longhands = ["background-image", "background-position", "background-size", "background-repeat", "background-color", "background-attachment", "background-origin", "background-clip"];
            if global {
                for l in longhands {
                    push(l.into(), value.to_vec());
                }
            } else {
                for (l, v) in longhands.into_iter().zip(crate::background::expand_shorthand(value)) {
                    push(l.into(), v);
                }
            }
        }
        "font" => expand_font(value, global, &mut push),
        "list-style" => {
            let t = if global {
                value.to_vec()
            } else {
                items(value)
                    .into_iter()
                    .find(|i| {
                        let nw = non_ws(i);
                        match nw.as_slice() {
                            [CV::Token(Token::Str(_))] => true,
                            [cv @ CV::Function { name, .. }] if name.eq_ignore_ascii_case("symbols") => {
                                crate::counter_style::parse_symbols_fn(cv).is_some()
                            }
                            [CV::Token(Token::Ident(id))] => {
                                let low = id.to_ascii_lowercase();
                                low == "none"
                                    || (!matches!(low.as_str(), "inside" | "outside")
                                        && crate::counter_style::is_valid_counter_style_name(id))
                            }
                            _ => false,
                        }
                    })
                    .unwrap_or_else(initial)
            };
            push("list-style-type".into(), t);
            let position = items(value).into_iter().find(|i| matches!(keyword(i).as_deref(), Some("inside" | "outside")));
            push("list-style-position".into(), if global { value.to_vec() } else { position.unwrap_or_else(initial) });
        }
        "text-decoration" => {
            if global {
                for l in ["text-decoration-line", "text-decoration-thickness", "text-decoration-style", "text-decoration-color"] {
                    push(l.into(), value.to_vec());
                }
            } else {
                let toks = non_ws(value);
                let mut lines: Vec<CV> = Vec::new();
                let mut style_tok: Option<CV> = None;
                let mut color_tok: Option<CV> = None;
                let mut thick_tok: Option<CV> = None;
                for v in toks {
                    if let Some(k) = v.ident() {
                        match k.to_ascii_lowercase().as_str() {
                            "none" | "underline" | "overline" | "line-through" | "blink" | "spelling-error" | "grammar-error" => {
                                if !lines.is_empty() {
                                    lines.push(CV::Token(Token::Whitespace));
                                }
                                lines.push(v.clone());
                            }
                            "solid" | "dotted" | "dashed" | "double" | "wavy" => {
                                style_tok = Some(v.clone());
                            }
                            "auto" | "from-font" => {
                                thick_tok = Some(v.clone());
                            }
                            _ if is_color(std::slice::from_ref(v)) => {
                                color_tok = Some(v.clone());
                            }
                            _ => {}
                        }
                    } else if is_color(std::slice::from_ref(v)) {
                        color_tok = Some(v.clone());
                    } else if matches!(v, CV::Token(Token::Dimension(..)) | CV::Token(Token::Percentage(_)) | CV::Function { .. }) {
                        thick_tok = Some(v.clone());
                    }
                }
                push("text-decoration-line".into(), if lines.is_empty() { initial() } else { lines });
                push("text-decoration-thickness".into(), thick_tok.map_or_else(initial, |v| vec![v]));
                push("text-decoration-style".into(), style_tok.map_or_else(initial, |v| vec![v]));
                push("text-decoration-color".into(), color_tok.map_or_else(initial, |v| vec![v]));
            }
        }
        "overflow" => {
            let it = items(value);
            if let Some(first) = it.first() {
                push("overflow-x".into(), first.clone());
                push("overflow-y".into(), it.get(1).unwrap_or(first).clone());
            }
        }
        "flex" => {
            let ident = |s: &str| vec![CV::Token(Token::Ident(s.into()))];
            let num = |n: f32| vec![CV::Token(Token::Number(n, true))];
            let (grow, shrink, basis) = if global {
                (value.to_vec(), value.to_vec(), value.to_vec())
            } else {
                match keyword(value).as_deref() {
                    Some("none") => (num(0.0), num(0.0), ident("auto")),
                    Some("auto") => (num(1.0), num(1.0), ident("auto")),
                    Some("initial") => (num(0.0), num(1.0), ident("auto")),
                    _ => {
                        let is_num_factor = |item: &[CV]| -> bool {
                            match &item[0] {
                                CV::Token(Token::Number(..)) => true,
                                CV::Function { name, .. } if crate::syntax::is_math_name(name) => {
                                    crate::syntax::valid("flex-grow", item) && !crate::syntax::valid("flex-basis", item)
                                }
                                _ => false,
                            }
                        };
                        let mut numbers: Vec<Vec<CV>> = Vec::new();
                        let mut basis = None;
                        // Grow and shrink are adjacent: the basis comes
                        // before or after both (CSS Flexbox 1 §7.1).
                        let mut after_number = false;
                        for item in items(value) {
                            if is_num_factor(&item) && (numbers.is_empty() || after_number) {
                                numbers.push(item);
                                after_number = true;
                            } else {
                                if basis.is_some() {
                                    return;
                                }
                                basis = Some(item);
                                after_number = false;
                            }
                        }
                        // A third number is a basis only when it is bare zero;
                        // otherwise (or with more) the declaration is invalid.
                        let basis = match numbers.len() {
                            0..=2 => basis,
                            3 if matches!(numbers[2].as_slice(), [CV::Token(Token::Number(n, _))] if *n == 0.0) && basis.is_none() => {
                                numbers.pop();
                                Some(vec![CV::Token(Token::Dimension(0.0, "px".into()))])
                            }
                            _ => return,
                        };
                        let grow = numbers.first().cloned().unwrap_or_else(|| num(1.0));
                        let shrink = numbers.get(1).cloned().unwrap_or_else(|| num(1.0));
                        // `flex: 1` means a basis of 0%.
                        let basis = basis.unwrap_or_else(|| vec![CV::Token(Token::Percentage(0.0))]);
                        (grow, shrink, basis)
                    }
                }
            };
            push("flex-grow".into(), grow);
            push("flex-shrink".into(), shrink);
            push("flex-basis".into(), basis);
        }
        "flex-flow" => {
            // A shorthand sets what it leaves out to the initial value:
            // `flex-flow: wrap` is `row wrap`, whatever the direction was.
            // Grammar: `<'flex-direction'> || <'flex-wrap'>`, where
            // `<'flex-wrap'> = nowrap | [ [ wrap | wrap-reverse ] || balance ]`.
            if global {
                push("flex-direction".into(), value.to_vec());
                push("flex-wrap".into(), value.to_vec());
            } else {
                let its = items(value);
                let mut dir: Option<Vec<CV>> = None;
                let mut wrap_mode: Option<&'static str> = None; // "nowrap" | "wrap" | "wrap-reverse"
                let mut has_balance = false;
                let mut wrap_started = false;
                let mut wrap_ended = false;
                let mut valid = !its.is_empty();
                for item in its {
                    let Some(k) = keyword(&item) else {
                        valid = false;
                        break;
                    };
                    match k.as_str() {
                        "row" | "row-reverse" | "column" | "column-reverse" => {
                            if dir.is_some() {
                                valid = false;
                                break;
                            }
                            if wrap_started {
                                wrap_ended = true;
                            }
                            dir = Some(item);
                        }
                        "nowrap" | "wrap" | "wrap-reverse" => {
                            if wrap_ended || wrap_mode.is_some() || (k == "nowrap" && has_balance) {
                                valid = false;
                                break;
                            }
                            wrap_started = true;
                            wrap_mode = Some(match k.as_str() {
                                "nowrap" => "nowrap",
                                "wrap" => "wrap",
                                _ => "wrap-reverse",
                            });
                        }
                        "balance" => {
                            if wrap_ended || has_balance || wrap_mode == Some("nowrap") {
                                valid = false;
                                break;
                            }
                            wrap_started = true;
                            has_balance = true;
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    let direction = dir.unwrap_or_else(|| vec![CV::Token(Token::Ident("row".into()))]);
                    let wrap = match (wrap_mode, has_balance) {
                        (Some("wrap-reverse"), true) => vec![
                            CV::Token(Token::Ident("wrap-reverse".into())),
                            CV::Token(Token::Whitespace),
                            CV::Token(Token::Ident("balance".into())),
                        ],
                        (_, true) => vec![CV::Token(Token::Ident("balance".into()))],
                        (Some(m), false) => vec![CV::Token(Token::Ident(m.into()))],
                        (None, false) => vec![CV::Token(Token::Ident("nowrap".into()))],
                    };
                    push("flex-direction".into(), direction);
                    push("flex-wrap".into(), wrap);
                }
            }
        }
        "gap" | "grid-gap" => {
            let it = items(value);
            if let Some(first) = it.first() {
                push("row-gap".into(), first.clone());
                push("column-gap".into(), it.get(1).unwrap_or(first).clone());
            }
        }
        "contain-intrinsic-size" => {
            if global {
                push("contain-intrinsic-width".into(), value.to_vec());
                push("contain-intrinsic-height".into(), value.to_vec());
            } else {
                let it = items(value);
                let mut parts: Vec<Vec<CV>> = Vec::new();
                let mut i = 0;
                while i < it.len() {
                    if it[i].len() == 1
                        && it[i][0].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto"))
                        && i + 1 < it.len()
                    {
                        let mut pair = it[i].clone();
                        pair.push(CV::Token(Token::Whitespace));
                        pair.extend(it[i + 1].iter().cloned());
                        parts.push(pair);
                        i += 2;
                    } else {
                        parts.push(it[i].clone());
                        i += 1;
                    }
                }
                if matches!(parts.len(), 1 | 2) {
                    push("contain-intrinsic-width".into(), parts[0].clone());
                    push("contain-intrinsic-height".into(), parts.get(1).unwrap_or(&parts[0]).clone());
                }
            }
        }
        "size" | "min-size" | "max-size" => {
            let (w, h) = match name {
                "min-size" => ("min-width", "min-height"),
                "max-size" => ("max-width", "max-height"),
                _ => ("width", "height"),
            };
            if global {
                push(w.into(), value.to_vec());
                push(h.into(), value.to_vec());
            } else {
                let it = items(value);
                if let Some(first) = it.first() {
                    push(w.into(), first.clone());
                    push(h.into(), it.get(1).unwrap_or(first).clone());
                }
            }
        }
        "grid-row-gap" => push("row-gap".into(), value.to_vec()),
        "grid-column-gap" => push("column-gap".into(), value.to_vec()),
        "inset" => {
            if let Some([top, right, bottom, left]) = four(value) {
                push("top".into(), top);
                push("right".into(), right);
                push("bottom".into(), bottom);
                push("left".into(), left);
            }
        }
        "grid-column" | "grid-row" => {
            let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
            let start = parts.next().map(<[CV]>::to_vec).unwrap_or_default();
            // A lone custom ident names both lines; anything else leaves the end auto.
            let end = parts.next().map(<[CV]>::to_vec).unwrap_or_else(|| match keyword(&start).as_deref() {
                Some(k) if k != "auto" && !global => start.clone(),
                _ if global => start.clone(),
                _ => vec![CV::Token(Token::Ident("auto".into()))],
            });
            push(format!("{name}-start"), start);
            push(format!("{name}-end"), end);
        }
        "grid-area" => {
            let parts: Vec<Vec<CV>> = value.split(|v| *v == CV::Token(Token::Delim('/'))).map(<[CV]>::to_vec).collect();
            let auto = || vec![CV::Token(Token::Ident("auto".into()))];
            let named = |v: &Vec<CV>| keyword(v).is_some_and(|k| k != "auto") || global;
            let row_start = parts.first().cloned().unwrap_or_else(auto);
            let col_start = parts.get(1).cloned().unwrap_or_else(|| if named(&row_start) { row_start.clone() } else { auto() });
            let row_end = parts.get(2).cloned().unwrap_or_else(|| if named(&row_start) { row_start.clone() } else { auto() });
            let col_end = parts.get(3).cloned().unwrap_or_else(|| if named(&col_start) { col_start.clone() } else { auto() });
            push("grid-row-start".into(), row_start);
            push("grid-column-start".into(), col_start);
            push("grid-row-end".into(), row_end);
            push("grid-column-end".into(), col_end);
        }
        "grid-template" | "grid" => {
            let none = || vec![CV::Token(Token::Ident("none".into()))];
            if global || keyword(value).as_deref() == Some("none") {
                let v = if global { value.to_vec() } else { none() };
                for l in ["grid-template-rows", "grid-template-columns", "grid-template-areas"] {
                    push(l.into(), v.clone());
                }
                return;
            }
            // `grid: auto-flow dense? <auto-rows>? / <columns>` and
            // `grid: <rows> / auto-flow dense? <auto-columns>?`.
            let is_flow = |v: &CV| v.ident().is_some_and(|i| i.eq_ignore_ascii_case("auto-flow") || i.eq_ignore_ascii_case("dense"));
            if name == "grid" && value.iter().any(|v| v.ident().is_some_and(|i| i.eq_ignore_ascii_case("auto-flow"))) {
                let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
                let (left, right) = (parts.next().unwrap_or(&[]), parts.next().unwrap_or(&[]));
                let column = right.iter().any(is_flow);
                let (flow_side, other) = if column { (right, left) } else { (left, right) };
                let dense = flow_side.iter().any(|v| v.ident().is_some_and(|i| i.eq_ignore_ascii_case("dense")));
                let sizes: Vec<CV> = flow_side.iter().filter(|v| !is_flow(v)).cloned().collect();
                let sizes = if non_ws(&sizes).is_empty() { vec![CV::Token(Token::Ident("auto".into()))] } else { sizes };
                let auto = || vec![CV::Token(Token::Ident("auto".into()))];
                let flow = format!("{}{}", if column { "column" } else { "row" }, if dense { " dense" } else { "" });
                let flow: Vec<CV> = flow.split(' ').flat_map(|w| [CV::Token(Token::Ident(w.into())), CV::Token(Token::Whitespace)]).collect();
                push("grid-template-areas".into(), none());
                if column {
                    push("grid-template-rows".into(), other.to_vec());
                    push("grid-template-columns".into(), none());
                    push("grid-auto-rows".into(), auto());
                    push("grid-auto-columns".into(), sizes);
                } else {
                    push("grid-template-rows".into(), none());
                    push("grid-template-columns".into(), other.to_vec());
                    push("grid-auto-rows".into(), sizes);
                    push("grid-auto-columns".into(), auto());
                }
                push("grid-auto-flow".into(), flow);
                return;
            }
            if value.iter().any(|v| v.ident().is_some_and(|i| i.eq_ignore_ascii_case("auto-flow"))) {
                return;
            }
            let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
            let left = parts.next().unwrap_or(&[]);
            let columns = parts.next().map(<[CV]>::to_vec).unwrap_or_else(none);
            let strings: Vec<CV> = left.iter().filter(|v| matches!(v, CV::Token(Token::Str(_)))).flat_map(|v| [v.clone(), CV::Token(Token::Whitespace)]).collect();
            if strings.is_empty() {
                push("grid-template-rows".into(), left.to_vec());
                push("grid-template-areas".into(), none());
            } else {
                let rows: Vec<CV> = left.iter().filter(|v| !matches!(v, CV::Token(Token::Str(_)))).cloned().collect();
                push("grid-template-rows".into(), if non_ws(&rows).is_empty() { none() } else { rows });
                push("grid-template-areas".into(), strings);
            }
            push("grid-template-columns".into(), columns);
        }
        "place-items" | "place-content" | "place-self" => {
            let suffix = &name[6..];
            if global {
                push(format!("align-{suffix}"), value.to_vec());
                push(format!("justify-{suffix}"), value.to_vec());
            } else {
                let words = non_ws(value);
                let kw = |i: usize| words.get(i).and_then(|c| c.ident()).map(str::to_ascii_lowercase);
                let mut clauses: Vec<Vec<CV>> = Vec::with_capacity(2);
                let mut i = 0;
                while i < words.len() && clauses.len() < 2 {
                    let is_second = !clauses.is_empty();
                    let w0 = kw(i).unwrap_or_default();
                    let w1 = kw(i + 1).unwrap_or_default();
                    let pair = matches!(w0.as_str(), "first" | "last") && w1 == "baseline"
                        || (matches!(w0.as_str(), "safe" | "unsafe") && i + 1 < words.len())
                        || (is_second && w0 == "legacy" && matches!(w1.as_str(), "left" | "right" | "center"))
                        || (is_second && matches!(w0.as_str(), "left" | "right" | "center") && w1 == "legacy");
                    if pair {
                        clauses.push(vec![words[i].clone(), CV::Token(Token::Whitespace), words[i + 1].clone()]);
                        i += 2;
                    } else {
                        clauses.push(vec![words[i].clone()]);
                        i += 1;
                    }
                }
                if let Some(first) = clauses.first() {
                    let second = if let Some(s) = clauses.get(1) {
                        s.clone()
                    } else if name == "place-content"
                        && first.iter().filter_map(|c| c.ident()).last().is_some_and(|w| w.eq_ignore_ascii_case("baseline"))
                    {
                        // CSS Align 3 §5.3: omitted second value defaults to `start` for `<baseline-position>`.
                        vec![CV::Token(Token::Ident("start".into()))]
                    } else {
                        first.clone()
                    };
                    push(format!("align-{suffix}"), first.clone());
                    push(format!("justify-{suffix}"), second);
                }
            }
        }
        "mask" | "-webkit-mask" => {
            let layer_longhands = ["mask-image", "mask-position", "mask-size", "mask-repeat", "mask-origin", "mask-clip", "mask-composite", "mask-mode"];
            let border_longhands = ["mask-border-mode", "mask-border-outset", "mask-border-repeat", "mask-border-slice", "mask-border-source", "mask-border-width"];
            if global {
                for l in layer_longhands.into_iter().chain(border_longhands) {
                    push(l.into(), value.to_vec());
                }
            } else {
                for (l, v) in layer_longhands.into_iter().zip(crate::background::expand_mask_shorthand(value)) {
                    push(l.into(), v);
                }
                // CSS Masking 1 §7.10: the `mask` shorthand also resets all mask-border-* subproperties.
                for l in border_longhands {
                    push(l.into(), initial());
                }
            }
        }
        // `container: name / type` (CSS Containment 3).
        "container" => {
            if global {
                push("container-name".into(), value.to_vec());
                push("container-type".into(), value.to_vec());
            } else {
                let mut parts = value.split(|v| *v == CV::Token(Token::Delim('/')));
                let cname = parts.next().map(<[CV]>::to_vec).unwrap_or_else(initial);
                push("container-name".into(), cname);
                if let Some(kind) = parts.next() {
                    push("container-type".into(), kind.to_vec());
                } else {
                    push("container-type".into(), vec![CV::Token(Token::Ident("normal".into()))]);
                }
            }
        }
        // CSS Text 4 §3: normal | pre | pre-wrap | pre-line |
        // <'white-space-collapse'> || <'text-wrap-mode'> || <'white-space-trim'>.
        "white-space" => {
            let ident = |k: &str| vec![CV::Token(Token::Ident(k.into()))];
            if global {
                push("white-space-collapse".into(), value.to_vec());
                push("text-wrap-mode".into(), value.to_vec());
            } else {
                let parts = items(value);
                let words: Vec<Option<String>> = parts.iter().map(|p| keyword(p)).collect();
                let pair = match words.as_slice() {
                    [Some(k)] if k == "normal" => Some(("collapse", "wrap")),
                    [Some(k)] if k == "pre" => Some(("preserve", "nowrap")),
                    [Some(k)] if k == "pre-wrap" => Some(("preserve", "wrap")),
                    [Some(k)] if k == "pre-line" => Some(("preserve-breaks", "wrap")),
                    _ => {
                        let (mut collapse, mut mode, mut trim, mut ok) = (None, None, false, !words.is_empty());
                        for w in &words {
                            match w.as_deref() {
                                Some(c @ ("collapse" | "preserve" | "preserve-breaks" | "preserve-spaces" | "break-spaces")) if collapse.is_none() => collapse = Some(c),
                                Some(m @ ("wrap" | "nowrap")) if mode.is_none() => mode = Some(m),
                                Some("discard-before" | "discard-after" | "discard-inner" | "none") if !trim => trim = true,
                                _ => ok = false,
                            }
                        }
                        ok.then(|| (collapse.unwrap_or("collapse"), mode.unwrap_or("wrap")))
                    }
                };
                if let Some((collapse, mode)) = pair {
                    push("white-space-collapse".into(), ident(collapse));
                    push("text-wrap-mode".into(), ident(mode));
                }
            }
        }
        "text-wrap" => {
            if global {
                push("text-wrap-mode".into(), value.to_vec());
                push("text-wrap-style".into(), value.to_vec());
            } else {
                let mut mode = None;
                let mut style = None;
                for item in items(value) {
                    match keyword(&item).as_deref() {
                        Some("wrap" | "nowrap") => mode = Some(item),
                        Some("auto" | "balance" | "stable" | "pretty" | "avoid-orphans") => style = Some(item),
                        _ => {}
                    }
                }
                push("text-wrap-mode".into(), mode.unwrap_or_else(|| vec![CV::Token(Token::Ident("wrap".into()))]));
                push("text-wrap-style".into(), style.unwrap_or_else(|| vec![CV::Token(Token::Ident("auto".into()))]));
            }
        }
        // CSS Cascading 3 §3.1: `all` resets every property except direction and unicode-bidi.
        "all" => {
            if global {
                for &l in LONGHANDS.iter().chain(EXTRA_LONGHANDS.iter()) {
                    if l != "direction" && l != "unicode-bidi" {
                        out.push((l, value.to_vec()));
                    }
                }
            }
        }
        "overscroll-behavior" => {
            let it = items(value);
            if let Some(first) = it.first() {
                push("overscroll-behavior-x".into(), first.clone());
                push("overscroll-behavior-y".into(), it.get(1).unwrap_or(first).clone());
            }
        }
        "border-image" => {
            for l in ["border-image-source", "border-image-slice", "border-image-width", "border-image-outset", "border-image-repeat"] {
                push(l.into(), if global { value.to_vec() } else { initial() });
            }
        }
        "mask-border" => {
            if global {
                for l in ["mask-border-mode", "mask-border-source", "mask-border-slice", "mask-border-width", "mask-border-outset", "mask-border-repeat"] {
                    push(l.into(), value.to_vec());
                }
            } else {
                let mut mode: Option<Vec<CV>> = None;
                let mut rest: Vec<CV> = Vec::new();
                let mut valid = true;
                for v in value {
                    if let Some(kw) = v.ident()
                        && (kw.eq_ignore_ascii_case("alpha") || kw.eq_ignore_ascii_case("luminance"))
                    {
                        if mode.is_some() {
                            valid = false;
                            break;
                        }
                        mode = Some(vec![v.clone()]);
                    } else {
                        rest.push(v.clone());
                    }
                }
                if valid {
                    if non_ws(&rest).is_empty() {
                        if let Some(m) = mode {
                            push("mask-border-mode".into(), m);
                            for l in ["mask-border-source", "mask-border-slice", "mask-border-width", "mask-border-outset", "mask-border-repeat"] {
                                push(l.into(), initial());
                            }
                        }
                    } else if let Some([source, slice, width, outset, repeat]) = crate::border_image::expand_shorthand(&rest) {
                        push("mask-border-mode".into(), mode.unwrap_or_else(initial));
                        push("mask-border-source".into(), source);
                        push("mask-border-slice".into(), slice);
                        push("mask-border-width".into(), width);
                        push("mask-border-outset".into(), outset);
                        push("mask-border-repeat".into(), repeat);
                    }
                }
            }
        }
        "text-emphasis" => {
            if global {
                for l in ["text-emphasis-style", "text-emphasis-color"] {
                    push(l.into(), value.to_vec());
                }
            } else {
                let toks = non_ws(value);
                let mut style_toks: Vec<CV> = Vec::new();
                let mut color_tok: Option<CV> = None;
                for v in toks {
                    if let Some(k) = v.ident() {
                        match k.to_ascii_lowercase().as_str() {
                            "none" | "filled" | "open" | "dot" | "circle" | "double-circle" | "triangle" | "sesame" => {
                                if !style_toks.is_empty() {
                                    style_toks.push(CV::Token(Token::Whitespace));
                                }
                                style_toks.push(v.clone());
                            }
                            _ if is_color(std::slice::from_ref(v)) => {
                                color_tok = Some(v.clone());
                            }
                            _ => {}
                        }
                    } else if matches!(v, CV::Token(Token::Str(_))) {
                        style_toks = vec![v.clone()];
                    } else if is_color(std::slice::from_ref(v)) {
                        color_tok = Some(v.clone());
                    }
                }
                push("text-emphasis-style".into(), if style_toks.is_empty() { initial() } else { style_toks });
                push("text-emphasis-color".into(), color_tok.map_or_else(initial, |v| vec![v]));
            }
        }
        "text-box" => {
            if global {
                for l in ["text-box-trim", "text-box-edge"] {
                    push(l.into(), value.to_vec());
                }
            } else if let Some((trim, edge)) = crate::syntax::parse_text_box_shorthand_parts(value) {
                push("text-box-trim".into(), vec![CV::Token(Token::Ident(trim.into()))]);
                let mut edge_toks = Vec::new();
                for (i, w) in edge.split_whitespace().enumerate() {
                    if i > 0 {
                        edge_toks.push(CV::Token(Token::Whitespace));
                    }
                    edge_toks.push(CV::Token(Token::Ident(w.into())));
                }
                push("text-box-edge".into(), edge_toks);
            }
        }
        "block-step" => {
            if global {
                for l in ["block-step-size", "block-step-insert", "block-step-align", "block-step-round"] {
                    push(l.into(), value.to_vec());
                }
            } else {
                let toks = non_ws(value);
                let mut size: Option<CV> = None;
                let mut insert: Option<CV> = None;
                let mut align: Option<CV> = None;
                let mut round: Option<CV> = None;
                let mut ok = !toks.is_empty();
                for v in toks {
                    if let Some(k) = v.ident() {
                        match k.to_ascii_lowercase().as_str() {
                            "none" => {
                                if size.is_some() { ok = false; break; }
                                size = Some(v.clone());
                            }
                            "margin-box" | "padding-box" | "content-box" => {
                                if insert.is_some() { ok = false; break; }
                                insert = Some(v.clone());
                            }
                            "auto" | "center" | "start" | "end" => {
                                if align.is_some() { ok = false; break; }
                                align = Some(v.clone());
                            }
                            "up" | "down" | "nearest" => {
                                if round.is_some() { ok = false; break; }
                                round = Some(v.clone());
                            }
                            _ => { ok = false; break; }
                        }
                    } else if crate::syntax::valid("block-step-size", std::slice::from_ref(v)) {
                        if size.is_some() { ok = false; break; }
                        size = Some(v.clone());
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    push("block-step-size".into(), size.map_or_else(initial, |v| vec![v]));
                    push("block-step-insert".into(), insert.map_or_else(initial, |v| vec![v]));
                    push("block-step-align".into(), align.map_or_else(initial, |v| vec![v]));
                    push("block-step-round".into(), round.map_or_else(initial, |v| vec![v]));
                }
            }
        }
        "font-synthesis" => expand_font_synthesis(value, global, &mut push),
        "font-variant" => expand_font_variant(value, global, &mut push),
        "offset" => {
            if global {
                for l in ["offset-position", "offset-path", "offset-distance", "offset-rotate", "offset-anchor"] {
                    push(l.into(), value.to_vec());
                }
            } else {
                expand_offset(value, &mut push);
            }
        }
        "marker" => {
            for l in ["marker-start", "marker-mid", "marker-end"] {
                push(l.into(), value.to_vec());
            }
        }
        _ => {}
    }
}

/// `offset: [ <'offset-position'>? [ <'offset-path'> [ <'offset-distance'> || <'offset-rotate'> ]? ]? ]! [ / <'offset-anchor'> ]?`
fn expand_offset(value: &[CV], push: &mut impl FnMut(String, Vec<CV>)) {
    let all = non_ws(value);
    let join_ws = |toks: &[&CV]| -> Vec<CV> {
        let mut out = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            if i > 0 {
                out.push(CV::Token(Token::Whitespace));
            }
            out.push((*t).clone());
        }
        out
    };
    let slash = all.iter().position(|v| matches!(v, CV::Token(Token::Delim('/'))));
    let (lhs, anchor_toks) = match slash {
        Some(p) => (&all[..p], Some(&all[p + 1..])),
        None => (all.as_slice(), None),
    };
    let is_coord_box = |v: &CV| {
        v.ident().is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "border-box" | "padding-box" | "content-box" | "fill-box" | "stroke-box" | "view-box"
            )
        })
    };
    let is_basic_shape = |v: &CV| {
        matches!(v, CV::Function { name, .. } if matches!(
            name.to_ascii_lowercase().as_str(),
            "inset" | "circle" | "ellipse" | "polygon" | "rect" | "xywh" | "shape"
        ))
    };
    let is_standalone_path = |v: &CV| {
        v.ident().is_some_and(|s| s.eq_ignore_ascii_case("none"))
            || matches!(v, CV::Token(Token::Url(_)))
            || matches!(v, CV::Function { name, .. } if matches!(
                name.to_ascii_lowercase().as_str(),
                "url" | "ray" | "path"
            ))
    };
    let is_angle = |v: &CV| {
        matches!(v, CV::Token(Token::Dimension(_, u)) if matches!(
            u.to_ascii_lowercase().as_str(),
            "deg" | "rad" | "grad" | "turn"
        ))
    };

    let path_start = lhs.iter().position(|v| is_standalone_path(v) || is_basic_shape(v) || is_coord_box(v));
    let (pos_toks, path_toks, dist_toks, rot_toks) = if let Some(ps) = path_start {
        let pos = &lhs[..ps];
        let mut pe = ps + 1;
        if is_basic_shape(lhs[ps]) && pe < lhs.len() && is_coord_box(lhs[pe]) {
            pe += 1;
        } else if is_coord_box(lhs[ps]) && pe < lhs.len() && is_basic_shape(lhs[pe]) {
            pe += 1;
        }
        let path = &lhs[ps..pe];
        let mut dist: Vec<&CV> = Vec::new();
        let mut rot: Vec<&CV> = Vec::new();
        for &t in &lhs[pe..] {
            if t.ident().is_some_and(|s| s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("reverse"))
                || is_angle(t)
            {
                rot.push(t);
            } else {
                dist.push(t);
            }
        }
        (pos, path, dist, rot)
    } else {
        (lhs, &[][..], Vec::new(), Vec::new())
    };

    push("offset-position".into(), if pos_toks.is_empty() { initial() } else { join_ws(pos_toks) });
    push("offset-path".into(), if path_toks.is_empty() { initial() } else { join_ws(path_toks) });
    push("offset-distance".into(), if dist_toks.is_empty() { initial() } else { join_ws(&dist_toks) });
    push("offset-rotate".into(), if rot_toks.is_empty() { initial() } else { join_ws(&rot_toks) });
    push("offset-anchor".into(), match anchor_toks {
        Some(a) if !a.is_empty() => join_ws(a),
        _ => initial(),
    });
}

/// `font-synthesis: none | [ weight || [ style | oblique-only ] || small-caps || position ]`
fn expand_font_synthesis(value: &[CV], global: bool, push: &mut impl FnMut(String, Vec<CV>)) {
    let longhands = ["font-synthesis-weight", "font-synthesis-style", "font-synthesis-small-caps", "font-synthesis-position"];
    if global {
        for l in longhands {
            push(l.into(), value.to_vec());
        }
        return;
    }
    let all = non_ws(value);
    if all.is_empty() {
        return;
    }
    let ident_cv = |s: &str| vec![CV::Token(Token::Ident(s.into()))];
    if all.len() == 1 && all[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        for l in longhands {
            push(l.into(), ident_cv("none"));
        }
        return;
    }
    let mut weight = "none";
    let mut style = "none";
    let mut small_caps = "none";
    let mut position = "none";
    let mut seen_weight = false;
    let mut seen_style = false;
    let mut seen_caps = false;
    let mut seen_pos = false;
    for v in all {
        let Some(kw) = v.ident().map(str::to_ascii_lowercase) else { return };
        match kw.as_str() {
            "weight" if !seen_weight => { weight = "auto"; seen_weight = true; }
            "style" if !seen_style => { style = "auto"; seen_style = true; }
            "oblique-only" if !seen_style => { style = "oblique-only"; seen_style = true; }
            "small-caps" if !seen_caps => { small_caps = "auto"; seen_caps = true; }
            "position" if !seen_pos => { position = "auto"; seen_pos = true; }
            _ => return,
        }
    }
    push("font-synthesis-weight".into(), ident_cv(weight));
    push("font-synthesis-style".into(), ident_cv(style));
    push("font-synthesis-small-caps".into(), ident_cv(small_caps));
    push("font-synthesis-position".into(), ident_cv(position));
}

/// `font-variant` shorthand (CSS Fonts 4 §6.1).
fn expand_font_variant(value: &[CV], global: bool, push: &mut impl FnMut(String, Vec<CV>)) {
    let longhands = [
        "font-variant-ligatures",
        "font-variant-caps",
        "font-variant-alternates",
        "font-variant-numeric",
        "font-variant-east-asian",
        "font-variant-position",
        "font-variant-emoji",
    ];
    if global {
        for l in longhands {
            push(l.into(), value.to_vec());
        }
        return;
    }
    if !crate::syntax::valid("font-variant", value) {
        return;
    }
    let all = non_ws(value);
    if all.is_empty() {
        return;
    }
    let normal_cv = || vec![CV::Token(Token::Ident("normal".into()))];
    if all.len() == 1 {
        if let Some(kw) = all[0].ident().map(str::to_ascii_lowercase) {
            if kw == "normal" {
                for l in longhands {
                    push(l.into(), normal_cv());
                }
                return;
            }
            if kw == "none" {
                push("font-variant-ligatures".into(), vec![CV::Token(Token::Ident("none".into()))]);
                for l in &longhands[1..] {
                    push((*l).into(), normal_cv());
                }
                return;
            }
        }
    }
    let mut lig: Vec<CV> = Vec::new();
    let mut caps: Vec<CV> = Vec::new();
    let mut alt: Vec<CV> = Vec::new();
    let mut num: Vec<CV> = Vec::new();
    let mut ea: Vec<CV> = Vec::new();
    let mut pos: Vec<CV> = Vec::new();
    let mut emoji: Vec<CV> = Vec::new();
    let push_tok = |dst: &mut Vec<CV>, tok: &CV| {
        if !dst.is_empty() {
            dst.push(CV::Token(Token::Whitespace));
        }
        dst.push(tok.clone());
    };
    for v in all {
        match v {
            CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
                "common-ligatures" | "no-common-ligatures"
                | "discretionary-ligatures" | "no-discretionary-ligatures"
                | "historical-ligatures" | "no-historical-ligatures"
                | "contextual" | "no-contextual" => push_tok(&mut lig, v),
                "small-caps" | "all-small-caps" | "petite-caps" | "all-petite-caps"
                | "unicase" | "titling-caps" => push_tok(&mut caps, v),
                "historical-forms" => push_tok(&mut alt, v),
                "lining-nums" | "oldstyle-nums" | "proportional-nums" | "tabular-nums"
                | "diagonal-fractions" | "stacked-fractions" | "ordinal" | "slashed-zero" => push_tok(&mut num, v),
                "jis78" | "jis83" | "jis90" | "jis04" | "simplified" | "traditional"
                | "full-width" | "proportional-width" | "ruby" => push_tok(&mut ea, v),
                "sub" | "super" => push_tok(&mut pos, v),
                "text" | "emoji" | "unicode" => push_tok(&mut emoji, v),
                _ => return,
            },
            CV::Function { name, .. } if matches!(
                name.to_ascii_lowercase().as_str(),
                "stylistic" | "styleset" | "character-variant" | "swash" | "ornaments" | "annotation"
            ) => push_tok(&mut alt, v),
            _ => return,
        }
    }
    push("font-variant-ligatures".into(), if lig.is_empty() { normal_cv() } else { lig });
    push("font-variant-caps".into(), if caps.is_empty() { normal_cv() } else { caps });
    push("font-variant-alternates".into(), if alt.is_empty() { normal_cv() } else { alt });
    push("font-variant-numeric".into(), if num.is_empty() { normal_cv() } else { num });
    push("font-variant-east-asian".into(), if ea.is_empty() { normal_cv() } else { ea });
    push("font-variant-position".into(), if pos.is_empty() { normal_cv() } else { pos });
    push("font-variant-emoji".into(), if emoji.is_empty() { normal_cv() } else { emoji });
}

/// `font: [style] [variant] [weight] [stretch] size[/line-height] family`
fn expand_font(value: &[CV], global: bool, push: &mut impl FnMut(String, Vec<CV>)) {
    let reset_only = [
        "font-variant-ligatures",
        "font-variant-numeric",
        "font-variant-east-asian",
        "font-variant-position",
        "font-variant-alternates",
        "font-variant-emoji",
        "font-kerning",
        "font-optical-sizing",
        "font-size-adjust",
        "font-feature-settings",
        "font-variation-settings",
        "font-language-override",
    ];
    let longhands = ["font-style", "font-weight", "font-stretch", "font-size", "line-height", "font-family", "font-variant-caps"];
    if global {
        for l in longhands.iter().chain(reset_only.iter()) {
            push((*l).into(), value.to_vec());
        }
        return;
    }
    if !crate::syntax::valid("font", value) {
        return;
    }
    let all = non_ws(value);
    if all.len() == 1 {
        if let Some(kw) = all[0].ident().map(str::to_ascii_lowercase) {
            if let Some(sys_size) = match kw.as_str() {
                "caption" | "message-box" => Some(16.0f32),
                "icon" | "menu" | "small-caption" | "status-bar" => Some(13.0f32),
                _ => None,
            } {
                push("font-style".into(), initial());
                push("font-weight".into(), initial());
                push("font-stretch".into(), initial());
                push("font-size".into(), vec![CV::Token(Token::Dimension(sys_size, "px".into()))]);
                push("line-height".into(), initial());
                push("font-family".into(), vec![CV::Token(Token::Ident("sans-serif".into()))]);
                push("font-variant-caps".into(), initial());
                for l in reset_only {
                    push(l.into(), initial());
                }
            }
            return;
        }
    }
    let mut style = initial();
    let mut weight = initial();
    // The shorthand resets font-variant; it can only say small-caps.
    let mut caps = initial();
    let mut stretch = initial();
    let mut i = 0;
    while i < all.len() {
        let v = all[i];
        let kw = v.ident().map(str::to_ascii_lowercase);
        match kw.as_deref() {
            Some("italic") => style = vec![v.clone()],
            Some("oblique") => {
                if let Some(next) = all.get(i + 1) {
                    let cand = [v.clone(), CV::Token(Token::Whitespace), (*next).clone()];
                    if crate::syntax::valid("font-style", &cand) {
                        style = cand.to_vec();
                        i += 1;
                    } else {
                        style = vec![v.clone()];
                    }
                } else {
                    style = vec![v.clone()];
                }
            }
            Some("bold" | "bolder" | "lighter") => weight = vec![v.clone()],
            Some("small-caps") => caps = vec![v.clone()],
            Some("condensed" | "expanded" | "semi-condensed" | "semi-expanded" | "extra-condensed" | "extra-expanded" | "ultra-condensed" | "ultra-expanded") => stretch = vec![v.clone()],
            Some("normal") => {}
            _ => match v {
                CV::Token(Token::Number(n, _)) if *n >= 1.0 && *n <= 1000.0 => weight = vec![v.clone()],
                CV::Function { name, .. }
                    if crate::syntax::is_math_name(name)
                        && crate::syntax::valid("font-weight", std::slice::from_ref(v))
                        && !crate::syntax::valid("font-size", std::slice::from_ref(v)) =>
                {
                    weight = vec![v.clone()];
                }
                _ => break,
            },
        }
        i += 1;
    }
    let Some(size) = all.get(i) else { return };
    i += 1;
    let mut line_height = initial();
    if all.get(i) == Some(&&CV::Token(Token::Delim('/'))) {
        match all.get(i + 1) {
            Some(lh) => line_height = vec![(*lh).clone()],
            None => return,
        }
        i += 2;
    }
    // The family is everything after the size (keep the original spacing/commas).
    let Some(&first_family) = all.get(i) else { return };
    let Some(family_start) = value.iter().position(|v| std::ptr::eq(v, first_family)) else { return };
    push("font-style".into(), style);
    push("font-weight".into(), weight);
    push("font-stretch".into(), stretch);
    push("font-size".into(), vec![(*size).clone()]);
    push("line-height".into(), line_height);
    push("font-family".into(), value[family_start..].to_vec());
    push("font-variant-caps".into(), caps);
    for l in reset_only {
        push(l.into(), initial());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(decl: &str) -> Vec<(&'static str, String)> {
        let d = slop_css::parse_declarations(decl).remove(0);
        let mut out = Vec::new();
        expand(&d.name, &d.value, &mut out);
        out.into_iter()
            .map(|(n, v)| {
                let s: Vec<String> = v
                    .iter()
                    .filter(|x| !x.is_whitespace())
                    .map(|x| match x {
                        CV::Token(Token::Ident(i)) => i.clone(),
                        CV::Token(Token::Dimension(n, u)) => format!("{n}{u}"),
                        CV::Token(Token::Number(n, _)) => format!("{n}"),
                        CV::Token(Token::Hash(h, _)) => format!("#{h}"),
                        CV::Token(Token::Str(s)) => format!("'{s}'"),
                        CV::Token(Token::Comma) => ",".into(),
                        other => format!("{other:?}"),
                    })
                    .collect();
                (n, s.join(" "))
            })
            .collect()
    }

    #[test]
    fn invalid_overflow_is_dropped() {
        assert!(expand_str("overflow: -moz-scrollbars-none").is_empty());
        assert!(expand_str("overflow-x: bogus").is_empty());
        assert!(expand_str("overflow: hidden auto scroll").is_empty());
        assert_eq!(expand_str("overflow: hidden auto"), vec![("overflow-x", "hidden".into()), ("overflow-y", "auto".into())]);
        assert_eq!(expand_str("overflow-x: clip"), vec![("overflow-x", "clip".into())]);
        assert_eq!(expand_str("overflow: inherit").len(), 2);
    }

    #[test]
    fn box_shorthands() {
        let m = expand_str("margin: 1px auto");
        assert_eq!(m, vec![("margin-top", "1px".into()), ("margin-right", "auto".into()), ("margin-bottom", "1px".into()), ("margin-left", "auto".into())]);
        let p = expand_str("padding-inline: 4px 8px");
        assert_eq!(p, vec![("padding-inline-start", "4px".into()), ("padding-inline-end", "8px".into())]);
    }

    #[test]
    fn logical_sizes() {
        assert_eq!(expand_str("max-inline-size: 100%"), vec![("max-inline-size", "Token(Percentage(100.0))".into())]);
        assert_eq!(expand_str("block-size: auto"), vec![("block-size", "auto".into())]);
        assert_eq!(expand_str("border-start-end-radius: 4px"), vec![("border-start-end-radius", "4px".into())]);
        assert_eq!(expand_str("border-end-start-radius: 1em 2em"), vec![("border-end-start-radius", "1em 2em".into())]);
        assert_eq!(expand_str("overflow-block: hidden"), vec![("overflow-y", "hidden".into())]);
        assert_eq!(expand_str("inset-block: 0 5px"), vec![("inset-block-start", "0".into()), ("inset-block-end", "5px".into())]);
        assert_eq!(expand_str("border-inline-width: 3px"), vec![("border-inline-start-width", "3px".into()), ("border-inline-end-width", "3px".into())]);
        assert_eq!(expand_str("inset-inline: 1px 2px"), vec![("inset-inline-start", "1px".into()), ("inset-inline-end", "2px".into())]);
        assert_eq!(expand_str("margin-inline-end: auto"), vec![("margin-inline-end", "auto".into())]);
    }

    #[test]
    fn logical_to_physical() {
        assert_eq!(physical("margin-inline-start", false, 0), Some("margin-left"));
        assert_eq!(physical("margin-inline-start", true, 0), Some("margin-right"));
        assert_eq!(physical("inset-inline-end", true, 0), Some("left"));
        assert_eq!(physical("border-inline-end-color", true, 0), Some("border-left-color"));
        assert_eq!(physical("border-start-end-radius", false, 0), Some("border-top-right-radius"));
        assert_eq!(physical("border-end-start-radius", true, 0), Some("border-bottom-right-radius"));
        for l in LOGICAL {
            assert!(physical(l, true, 0).is_some() && physical(l, false, 1).is_some() && physical(l, false, 2).is_some() && is_logical(l), "{l}");
        }
    }

    #[test]
    fn border_shorthands() {
        let b = expand_str("border-bottom: 2px solid #ccc");
        assert_eq!(b, vec![("border-bottom-width", "2px".into()), ("border-bottom-style", "solid".into()), ("border-bottom-color", "#ccc".into())]);
        let b = expand_str("border: none");
        assert_eq!(b.len(), 17);
        assert_eq!(b[0], ("border-top-width", "initial".into()));
        assert_eq!(b[1], ("border-top-style", "none".into()));
        assert_eq!(b[12], ("border-image-source", "initial".into()));
        assert_eq!(expand_str("border-left-color: red"), vec![("border-left-color", "red".into())]);
        assert_eq!(expand_str("border-radius: 4px 8px / 2px").len(), 4);
        assert_eq!(expand_str("border-radius: 4px 8px")[1], ("border-top-right-radius", "8px".into()));
        assert_eq!(expand_str("border-bottom-left-radius: 3px 5px"), vec![("border-bottom-left-radius", "3px 5px".into())]);
    }

    #[test]
    fn font_and_background() {
        let f = expand_str("font: italic bold 12px/1.5 'Helvetica Neue', Arial, sans-serif");
        assert_eq!(f[0], ("font-style", "italic".into()));
        assert_eq!(f[1], ("font-weight", "bold".into()));
        assert_eq!(f[2], ("font-stretch", "initial".into()));
        assert_eq!(f[3], ("font-size", "12px".into()));
        assert_eq!(f[4], ("line-height", "1.5".into()));
        assert_eq!(f[5], ("font-family", "'Helvetica Neue' , Arial , sans-serif".into()));
        let bg = expand_str("background: url(x.png) no-repeat #fff");
        assert_eq!(bg.len(), 8);
        assert_eq!(bg[3], ("background-repeat", "no-repeat".into()));
        assert_eq!(bg[4], ("background-color", "#fff".into()));
        assert_eq!(bg[6], ("background-origin", "padding-box".into()));
        assert_eq!(bg[7], ("background-clip", "border-box".into()));
        assert_eq!(expand_str("background: none")[4], ("background-color", "transparent".into()));
    }

    #[test]
    fn grid_shorthands() {
        let g = expand_str("grid-column: 1 / span 2");
        assert_eq!(g, vec![("grid-column-start", "1".into()), ("grid-column-end", "span 2".into())]);
        let a = expand_str("grid-area: main");
        assert_eq!(a.len(), 4);
        assert!(a.iter().all(|(_, v)| v == "main"));
        let t = expand_str("grid-template: 'a b' 40px 'c d' / 1fr 2fr");
        assert_eq!(t[0], ("grid-template-rows", "40px".into()));
        assert_eq!(t[1], ("grid-template-areas", "'a b' 'c d'".into()));
        assert_eq!(t[2], ("grid-template-columns", "1fr 2fr".into()));
        let g = expand_str("grid: auto-flow dense 50px / repeat(3, 1fr)");
        assert!(g.contains(&("grid-auto-rows", "50px".into())), "{g:?}");
        assert!(g.iter().any(|(n, v)| *n == "grid-template-columns" && v.contains("repeat")), "{g:?}");
        assert!(g.iter().any(|(n, v)| *n == "grid-auto-flow" && v.contains("dense") && v.contains("row")), "{g:?}");
        assert_eq!(expand_str("inset: 0").len(), 4);
    }
}
