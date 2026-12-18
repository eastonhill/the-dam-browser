//! SVG properties in the cascade: the presentation attributes (SVG 2 §6.6,
//! "Presentation attributes") as presentational hints, and the computed
//! values of the properties only SVG uses (fill, stroke, the geometry
//! properties cx, r, d and so on), kept as computed text for
//! `getComputedStyle()`.
//!
//! The SVG renderer (`slop_svg`) still reads attributes and rules itself;
//! what is here makes the CSSOM agree with it.

use crate::values::{Color, Ctx, keyword};
use slop_css::{ComponentValue as CV, Declaration, Token};
use slop_html::ElementData;
use std::sync::Arc;

/// Computed values as serialized text, by property.
pub type SvgValues = Vec<(&'static str, Box<str>)>;

/// The properties whose computed values are kept here (the style engine
/// has no typed field for them).
#[cfg(test)]
const PROPERTIES: &[&str] = &[
    "fill", "fill-opacity", "fill-rule", "stroke", "stroke-width", "stroke-opacity", "stroke-linecap", "stroke-linejoin",
    "stroke-miterlimit", "stroke-dasharray", "stroke-dashoffset", "stop-color", "stop-opacity", "flood-color", "flood-opacity",
    "lighting-color", "marker-start", "marker-mid", "marker-end", "paint-order", "shape-rendering", "text-rendering",
    "dominant-baseline", "alignment-baseline", "baseline-shift", "color-interpolation", "color-interpolation-filters",
    "color-rendering", "vector-effect", "text-anchor", "clip-rule", "mask-type", "image-rendering", "cx", "cy", "x", "y",
    "r", "rx", "ry", "d",
];

/// The colour-valued ones: `currentcolor` stays a keyword until it is used
/// (CSS Color 4 §6.4), so a child with another `color` paints with its own.
const COLOR_PROPERTIES: &[&str] = &["fill", "stroke", "stop-color", "flood-color", "lighting-color"];

/// The name as kept here, if it is one of [`PROPERTIES`].
pub fn handled(name: &str) -> Option<&'static str> {
    Some(match name {
        "fill" => "fill",
        "fill-opacity" => "fill-opacity",
        "fill-rule" => "fill-rule",
        "stroke" => "stroke",
        "stroke-width" => "stroke-width",
        "stroke-opacity" => "stroke-opacity",
        "stroke-linecap" => "stroke-linecap",
        "stroke-linejoin" => "stroke-linejoin",
        "stroke-miterlimit" => "stroke-miterlimit",
        "stroke-dasharray" => "stroke-dasharray",
        "stroke-dashoffset" => "stroke-dashoffset",
        "stop-color" => "stop-color",
        "stop-opacity" => "stop-opacity",
        "flood-color" => "flood-color",
        "flood-opacity" => "flood-opacity",
        "lighting-color" => "lighting-color",
        "marker-start" => "marker-start",
        "marker-mid" => "marker-mid",
        "marker-end" => "marker-end",
        "paint-order" => "paint-order",
        "shape-rendering" => "shape-rendering",
        "text-rendering" => "text-rendering",
        "dominant-baseline" => "dominant-baseline",
        "alignment-baseline" => "alignment-baseline",
        "baseline-shift" => "baseline-shift",
        "color-interpolation" => "color-interpolation",
        "color-interpolation-filters" => "color-interpolation-filters",
        "color-rendering" => "color-rendering",
        "vector-effect" => "vector-effect",
        "text-anchor" => "text-anchor",
        "clip-rule" => "clip-rule",
        "mask-type" => "mask-type",
        "image-rendering" => "image-rendering",
        "cx" => "cx",
        "cy" => "cy",
        "x" => "x",
        "y" => "y",
        "r" => "r",
        "rx" => "rx",
        "ry" => "ry",
        "d" => "d",
        _ => return None,
    })
}

fn inherited(name: &str) -> bool {
    matches!(
        name,
        "fill"
            | "fill-opacity"
            | "fill-rule"
            | "stroke"
            | "stroke-width"
            | "stroke-opacity"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "marker-start"
            | "marker-mid"
            | "marker-end"
            | "paint-order"
            | "shape-rendering"
            | "text-rendering"
            | "dominant-baseline"
            | "color-interpolation"
            | "color-interpolation-filters"
            | "color-rendering"
            | "text-anchor"
            | "clip-rule"
            | "image-rendering"
    )
}

fn lookup<'a>(s: &'a crate::ComputedStyle, name: &str) -> Option<&'a str> {
    let list = if inherited(name) { s.svg_inherited.as_deref() } else { s.svg_own.as_deref() };
    list?.iter().find(|(n, _)| *n == name).map(|(_, v)| &**v)
}

fn set(s: &mut crate::ComputedStyle, name: &'static str, value: Option<String>) {
    let slot = if inherited(name) { &mut s.svg_inherited } else { &mut s.svg_own };
    match value {
        Some(v) => {
            let list = Arc::make_mut(slot.get_or_insert_with(Default::default));
            match list.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 = v.into(),
                None => list.push((name, v.into())),
            }
        }
        None => {
            if slot.as_ref().is_some_and(|l| l.iter().any(|(n, _)| *n == name)) {
                let list = Arc::make_mut(slot.as_mut().unwrap());
                list.retain(|(n, _)| *n != name);
            }
        }
    }
}

/// Fast computed-value serialization for common SVG property values, avoiding
/// generic CSS grammar evaluation (`syntax::computed_with_accent`) on every
/// SVG shape attribute. Returns `None` to fall back to the full grammar path.
fn fast_compute(name: &'static str, raw: &[CV]) -> Option<String> {
    let mut single: Option<&CV> = None;
    for cv in raw {
        if cv.is_whitespace() {
            continue;
        }
        if single.is_some() {
            return None;
        }
        single = Some(cv);
    }
    let cv = single?;
    match name {
        "cx" | "cy" | "x" | "y" | "r" | "rx" | "ry" | "stroke-width" | "stroke-dashoffset" => {
            let n = match cv {
                CV::Token(Token::Dimension(n, u)) if u.eq_ignore_ascii_case("px") => *n,
                CV::Token(Token::Number(n, _)) => *n,
                _ => return None,
            };
            if !n.is_finite() {
                return None;
            }
            let n = if NON_NEGATIVE.contains(&name) { n.max(0.0) } else { n };
            Some(format!("{}px", if n == 0.0 { 0.0 } else { n }))
        }
        "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => {
            let n = match cv {
                CV::Token(Token::Number(n, _)) => *n,
                CV::Token(Token::Percentage(p)) => *p / 100.0,
                _ => return None,
            };
            if !n.is_finite() {
                return None;
            }
            let n = n.clamp(0.0, 1.0);
            Some(format!("{}", if n == 0.0 { 0.0 } else { n }))
        }
        "fill" | "stroke" | "stop-color" | "flood-color" | "lighting-color" => match cv {
            CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("none") && matches!(name, "fill" | "stroke") => {
                Some("none".to_string())
            }
            CV::Token(Token::Url(u))
                if matches!(name, "fill" | "stroke")
                    && !u.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20 || b == 0x7F) =>
            {
                Some(format!("url(\"{u}\")"))
            }
            CV::Token(Token::Hash(..)) => match crate::values::parse_color(std::slice::from_ref(cv)) {
                Some(crate::values::ColorValue::Color(c)) => Some(crate::cssom::color(c)),
                _ => None,
            },
            CV::Token(Token::Ident(k)) if !k.eq_ignore_ascii_case("currentcolor") => {
                match crate::values::parse_color(std::slice::from_ref(cv)) {
                    Some(crate::values::ColorValue::Color(c)) => Some(crate::cssom::color(c)),
                    _ => None,
                }
            }
            CV::Function { name: fname, values }
                if matches!(
                    fname.to_ascii_lowercase().as_str(),
                    "rgb" | "rgba" | "hsl" | "hsla" | "hwb"
                ) && !values.iter().any(|v| matches!(v, CV::Token(Token::Ident(i)) if i.eq_ignore_ascii_case("from") || i.eq_ignore_ascii_case("none"))) =>
            {
                match crate::values::parse_color(std::slice::from_ref(cv)) {
                    Some(crate::values::ColorValue::Color(c)) => Some(crate::cssom::color(c)),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

/// Compute the declared SVG properties of an element (`spec`, after the
/// cascade) into `s`, which starts with its parent's inherited values.
pub(crate) fn compute<'a>(s: &mut crate::ComputedStyle, parent: &crate::ComputedStyle, spec: impl Iterator<Item = (&'static str, &'a [CV])>, ctx: &Ctx) {
    for (name, raw) in spec {
        let Some(name) = handled(name) else { continue };
        let value = match keyword(raw).as_deref() {
            Some("inherit") => lookup(parent, name).map(str::to_string),
            Some("initial") => None,
            Some("unset" | "revert" | "revert-layer") => if inherited(name) { lookup(parent, name).map(str::to_string) } else { None },
            Some("currentcolor") if COLOR_PROPERTIES.contains(&name) => Some("currentcolor".to_string()),
            _ if name == "d" => Some(computed_d(raw)),
            _ => fast_compute(name, raw).or_else(|| {
                crate::syntax::computed_with_accent(name, raw, ctx, s.color, s.color_rich, s.is_dark_scheme(), s.accent)
                    .or_else(|| Some(raw.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string()))
                    .map(|text| finish(name, text))
            }),
        };
        set(s, name, value);
    }
}

/// Lengths whose computed value is a length (a plain number is user units,
/// so pixels; SVG 2 §13.5.1 for the stroke properties).
const LENGTHS: &[&str] = &["cx", "cy", "x", "y", "r", "rx", "ry", "stroke-width", "stroke-dashoffset", "stroke-dasharray", "baseline-shift"];
/// The ones that may not be negative: a calc() below zero is clamped
/// (CSS Values 4 §10.12).
const NON_NEGATIVE: &[&str] = &["r", "rx", "ry", "stroke-width", "stroke-dasharray"];

/// The top-level items of a value's text: split at spaces and commas
/// outside parentheses.
fn items(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ' ' | ',' if depth == 0 => {
                if i > start {
                    out.push(&text[start..i]);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// The computed text in the form each property's computed value takes.
fn finish(name: &str, text: String) -> String {
    if LENGTHS.contains(&name) {
        let fix = |item: &str| -> String {
            if let Ok(n) = item.parse::<f32>() {
                let n = if NON_NEGATIVE.contains(&name) { n.max(0.0) } else { n };
                return format!("{}px", if n == 0.0 { 0.0 } else { n });
            }
            if NON_NEGATIVE.contains(&name) && item.starts_with('-') && item.ends_with("px") && item[1..item.len() - 2].parse::<f32>().is_ok() {
                return "0px".into();
            }
            item.to_string()
        };
        if name == "stroke-dasharray" {
            if text == "none" {
                return text;
            }
            return items(&text).into_iter().map(fix).collect::<Vec<_>>().join(", ");
        }
        return fix(&text);
    }
    match name {
        // <alpha-value>: a number clamped to [0, 1] (CSS Color 4 §4.2).
        "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => match text.strip_suffix('%').map_or_else(|| text.parse::<f32>(), |p| p.parse::<f32>().map(|p| p / 100.0)) {
            Ok(n) => format!("{}", n.clamp(0.0, 1.0)),
            Err(_) => text,
        },
        "paint-order" => paint_order(&text),
        "color-interpolation" | "color-interpolation-filters" => text.to_ascii_lowercase(),
        _ => text,
    }
}

/// `paint-order` in its shortest form (SVG 2 §13.6: the layers not given
/// follow in their usual order, so they are left out).
pub(crate) fn paint_order(text: &str) -> String {
    const ORDER: [&str; 3] = ["fill", "stroke", "markers"];
    let given: Vec<&str> = text.split_ascii_whitespace().collect();
    if given.is_empty() || given.iter().any(|g| !ORDER.contains(g)) {
        return text.to_string();
    }
    let complete = |prefix: &[&str]| -> Vec<&'static str> {
        let mut v: Vec<&'static str> = prefix.iter().filter_map(|p| ORDER.iter().find(|o| *o == p).copied()).collect();
        v.extend(ORDER.iter().filter(|o| !prefix.contains(o)).copied());
        v
    };
    let full = complete(&given);
    for k in 1..=given.len() {
        if complete(&given[..k]) == full {
            return given[..k].join(" ");
        }
    }
    text.to_string()
}

/// The computed value of `d`: `none`, or `path()` with absolute commands
/// (CSS Shapes 1 §3.4.1 via SVG 2 §9.3.2).
fn computed_d(raw: &[CV]) -> String {
    let items: Vec<&CV> = raw.iter().filter(|v| !v.is_whitespace()).collect();
    if let [CV::Function { name, values }] = items.as_slice() {
        if name.eq_ignore_ascii_case("path") {
            let text = values.iter().find_map(|v| match v {
                CV::Token(Token::Str(s)) => Some(s.as_str()),
                _ => None,
            });
            if let Some(path) = text.and_then(absolute_path) {
                return format!("path(\"{path}\")");
            }
        }
    }
    "none".into()
}

/// The serialized computed value for `getComputedStyle()`, or `None` when
/// the property is not one kept here.
pub fn value(s: &crate::ComputedStyle, name: &str) -> Option<String> {
    let name = handled(name)?;
    let v = match lookup(s, name) {
        Some(v) => v.to_string(),
        None => initial(name),
    };
    if v == "currentcolor" {
        return Some(crate::cssom::color(s.color));
    }
    Some(v)
}

fn initial(name: &'static str) -> String {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<&'static str, String>> = Default::default();
    }
    CACHE.with(|c| {
        c.borrow_mut()
            .entry(name)
            .or_insert_with(|| {
                let text = crate::syntax::property(name).map(|p| p.initial.clone()).unwrap_or_default();
                let values = slop_css::parser::parse_component_values(&text);
                let ctx = Ctx { font_size: 16.0, root_font_size: 16.0, viewport_width: 0.0, viewport_height: 0.0, container_width: 0.0, container_height: 0.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };
                finish(name, crate::syntax::computed(name, &values, &ctx, Color::BLACK).unwrap_or(text))
            })
            .clone()
    })
}

// ----- Presentation attributes ----------------------------------------------------------------

/// The property an attribute of an SVG element (`element` its local name)
/// is the presentation attribute of, if it is one.
pub fn presentation_property(element: &str, attr: &str) -> Option<&'static str> {
    // `fill` on the animation elements is their timing attribute (SVG
    // Animation, "fill"), not the property.
    if attr == "fill" && matches!(element, "animate" | "animateMotion" | "animateTransform" | "set" | "animateColor") {
        return None;
    }
    match attr {
        "alignment-baseline" => return Some("alignment-baseline"),
        "baseline-shift" => return Some("baseline-shift"),
        "clip-path" => return Some("clip-path"),
        "clip-rule" => return Some("clip-rule"),
        "color" => return Some("color"),
        "color-interpolation" => return Some("color-interpolation"),
        "color-interpolation-filters" => return Some("color-interpolation-filters"),
        "color-rendering" => return Some("color-rendering"),
        "cursor" => return Some("cursor"),
        "direction" => return Some("direction"),
        "display" => return Some("display"),
        "dominant-baseline" => return Some("dominant-baseline"),
        "fill" => return Some("fill"),
        "fill-opacity" => return Some("fill-opacity"),
        "fill-rule" => return Some("fill-rule"),
        "filter" => return Some("filter"),
        "flood-color" => return Some("flood-color"),
        "flood-opacity" => return Some("flood-opacity"),
        "font-family" => return Some("font-family"),
        "font-size" => return Some("font-size"),
        "font-size-adjust" => return Some("font-size-adjust"),
        "font-stretch" => return Some("font-stretch"),
        "font-style" => return Some("font-style"),
        "font-variant" => return Some("font-variant"),
        "font-weight" => return Some("font-weight"),
        "image-rendering" => return Some("image-rendering"),
        "letter-spacing" => return Some("letter-spacing"),
        "lighting-color" => return Some("lighting-color"),
        "marker-end" => return Some("marker-end"),
        "marker-mid" => return Some("marker-mid"),
        "marker-start" => return Some("marker-start"),
        "mask" => return Some("mask"),
        "mask-type" => return Some("mask-type"),
        "opacity" => return Some("opacity"),
        "overflow" => return Some("overflow"),
        "paint-order" => return Some("paint-order"),
        "pointer-events" => return Some("pointer-events"),
        "shape-rendering" => return Some("shape-rendering"),
        "stop-color" => return Some("stop-color"),
        "stop-opacity" => return Some("stop-opacity"),
        "stroke" => return Some("stroke"),
        "stroke-dasharray" => return Some("stroke-dasharray"),
        "stroke-dashoffset" => return Some("stroke-dashoffset"),
        "stroke-linecap" => return Some("stroke-linecap"),
        "stroke-linejoin" => return Some("stroke-linejoin"),
        "stroke-miterlimit" => return Some("stroke-miterlimit"),
        "stroke-opacity" => return Some("stroke-opacity"),
        "stroke-width" => return Some("stroke-width"),
        "text-anchor" => return Some("text-anchor"),
        "text-decoration" => return Some("text-decoration"),
        "text-overflow" => return Some("text-overflow"),
        "text-rendering" => return Some("text-rendering"),
        "transform-origin" => return Some("transform-origin"),
        "unicode-bidi" => return Some("unicode-bidi"),
        "vector-effect" => return Some("vector-effect"),
        "visibility" => return Some("visibility"),
        "white-space" => return Some("white-space"),
        "word-spacing" => return Some("word-spacing"),
        "writing-mode" => return Some("writing-mode"),
        // The geometry properties, on the elements SVG 2 §10 lists for each.
        "cx" if matches!(element, "circle" | "ellipse") => return Some("cx"),
        "cy" if matches!(element, "circle" | "ellipse") => return Some("cy"),
        "r" if element == "circle" => return Some("r"),
        "rx" if matches!(element, "ellipse" | "rect") => return Some("rx"),
        "ry" if matches!(element, "ellipse" | "rect") => return Some("ry"),
        "x" if matches!(element, "rect" | "image" | "foreignObject") => return Some("x"),
        "y" if matches!(element, "rect" | "image" | "foreignObject") => return Some("y"),
        "width" if matches!(element, "rect" | "image" | "foreignObject") => return Some("width"),
        "height" if matches!(element, "rect" | "image" | "foreignObject") => return Some("height"),
        "d" if element == "path" => return Some("d"),
        _ => {}
    }
    // `transform` is spelt differently on gradients and patterns (SVG 2 §8.5).
    let transform = match element {
        "linearGradient" | "radialGradient" => "gradientTransform",
        "pattern" => "patternTransform",
        _ => "transform",
    };
    (attr == transform).then_some("transform")
}

/// Whether a change of this attribute can change the element's style.
pub fn is_presentation_attr(element: &str, attr: &str) -> bool {
    presentation_property(element, attr).is_some()
}

/// The properties whose presentation attributes take a plain number as a
/// length in user units (SVG 2 §6.6, "the presentation attribute's value
/// is parsed using the property's grammar, with numbers allowed as lengths").
const UNITLESS_LENGTH: &[&str] = &[
    "cx", "cy", "x", "y", "r", "rx", "ry", "width", "height", "stroke-width", "stroke-dashoffset", "font-size", "letter-spacing",
    "word-spacing", "baseline-shift", "transform-origin",
];

/// The presentational hints of an SVG element.
pub(crate) fn hints(e: &ElementData) -> Vec<Declaration> {
    let mut out = Vec::new();
    for a in &e.attrs {
        if a.ns.is_some() {
            continue;
        }
        let Some(property) = presentation_property(&e.name, &a.name) else { continue };
        if let Some(value) = parse_attribute(property, &a.value) {
            out.push(Declaration { name: property.to_string(), value, important: false });
        }
    }
    out
}

/// Parse a strict CSS `<number>` (already trimmed, no whitespace or trailing characters).
fn parse_plain_css_number(text: &str) -> Option<f32> {
    let b = text.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut i = 0;
    if matches!(b[i], b'+' | b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let has_int = i > int_start;
    let mut has_frac = false;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        has_frac = i > frac_start;
        if !has_frac {
            return None;
        }
    }
    if !has_int && !has_frac {
        return None;
    }
    if i < b.len() && matches!(b[i], b'e' | b'E') {
        i += 1;
        if i < b.len() && matches!(b[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    let v: f32 = text.parse().ok()?;
    v.is_finite().then_some(v)
}

/// An attribute's value as the property's value, or `None` when it is not
/// valid for the property (the attribute is then ignored).
fn parse_attribute(property: &str, text: &str) -> Option<Vec<CV>> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return None;
    }
    // Fast paths for the common SVG presentation attributes (avoiding CSS
    // tokenization + generic grammar backtracking on every SVG node).
    match property {
        "d" => {
            // Path data, not CSS (SVG 2 §9.3.2): already validated by `absolute_path`.
            let path = absolute_path(text)?;
            return Some(vec![CV::Function { name: "path".into(), values: vec![CV::Token(Token::Str(path))] }]);
        }
        "transform" => {
            // `transform_value` produces strictly valid CSS transform functions.
            return transform_value(text);
        }
        "cx" | "cy" | "x" | "y" | "r" | "rx" | "ry" | "width" | "height" | "stroke-width" | "stroke-dashoffset" => {
            if let Some(n) = parse_plain_css_number(text) {
                if n < 0.0 && matches!(property, "r" | "rx" | "ry" | "width" | "height" | "stroke-width") {
                    return None;
                }
                return Some(vec![CV::Token(Token::Dimension(n, "px".into()))]);
            }
        }
        "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" | "opacity" => {
            if let Some(n) = parse_plain_css_number(text) {
                return Some(vec![CV::Token(Token::Number(n, false))]);
            }
        }
        "fill" | "stroke" | "stop-color" | "flood-color" | "lighting-color" => {
            if matches!(property, "fill" | "stroke") && text.eq_ignore_ascii_case("none") {
                return Some(vec![CV::Token(Token::Ident("none".into()))]);
            }
            if text.eq_ignore_ascii_case("currentcolor") {
                return Some(vec![CV::Token(Token::Ident("currentcolor".into()))]);
            }
            if matches!(property, "fill" | "stroke")
                && text.len() > 5
                && text.as_bytes()[..4].eq_ignore_ascii_case(b"url(")
                && text.ends_with(')')
            {
                let inner = text[4..text.len() - 1].trim_matches(|c: char| c.is_ascii_whitespace());
                if !inner.is_empty()
                    && !inner.bytes().any(|b| {
                        matches!(b, b'"' | b'\'' | b'(' | b')' | b'\\' | b' ' | b'\t' | b'\n' | b'\r' | b'!' | b';' | b'{' | b'}')
                    })
                {
                    return Some(vec![CV::Token(Token::Url(inner.to_string()))]);
                }
            }
            if !text.as_bytes().iter().any(|&b| matches!(b, b'!' | b';' | b'{' | b'}')) {
                let mut value = slop_css::parser::parse_component_values(text);
                slop_css::parser::trim_whitespace(&mut value);
                let bad = |v: &CV| match v {
                    CV::Token(Token::Delim('!') | Token::Semicolon | Token::LBrace | Token::RBrace | Token::BadString | Token::BadUrl) => true,
                    CV::Function { name, .. } => ["var", "env", "attr"].iter().any(|f| name.eq_ignore_ascii_case(f)),
                    _ => false,
                };
                if !value.is_empty() && !value.iter().any(bad) && crate::values::parse_color(&value).is_some() {
                    return Some(value);
                }
            }
        }
        _ => {}
    }
    let mut value = slop_css::parser::parse_component_values(text);
    slop_css::parser::trim_whitespace(&mut value);
    // Only the property's own grammar: no `!important`, no substitution
    // functions (they belong to style sheets), nothing after a `;`.
    let bad = |v: &CV| match v {
        CV::Token(Token::Delim('!') | Token::Semicolon | Token::LBrace | Token::RBrace | Token::BadString | Token::BadUrl) => true,
        CV::Function { name, .. } => ["var", "env", "attr"].iter().any(|f| name.eq_ignore_ascii_case(f)),
        _ => false,
    };
    if value.is_empty() || value.iter().any(bad) {
        return None;
    }
    if UNITLESS_LENGTH.contains(&property) {
        for v in value.iter_mut() {
            if let CV::Token(Token::Number(n, _)) = *v {
                *v = CV::Token(Token::Dimension(n, "px".into()));
            }
        }
    }
    crate::syntax::valid(property, &value).then_some(value)
}

/// An SVG transform list (SVG 2 §8.5: `rotate(45 10 10)`, numbers without
/// units, commas optional) as the `transform` property's functions.
fn transform_value(text: &str) -> Option<Vec<CV>> {
    let mut css = String::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let name = rest[..open].trim();
        let close = rest[open..].find(')')? + open;
        let args = numbers(&rest[open + 1..close])?;
        let n = |v: f32| format!("{v}");
        let part = match (name, args.as_slice()) {
            ("matrix", [a, b, c, d, e, f]) => format!("matrix({},{},{},{},{},{})", n(*a), n(*b), n(*c), n(*d), n(*e), n(*f)),
            ("translate", [x]) => format!("translate({}px)", n(*x)),
            ("translate", [x, y]) => format!("translate({}px,{}px)", n(*x), n(*y)),
            ("scale", [x]) => format!("scale({})", n(*x)),
            ("scale", [x, y]) => format!("scale({},{})", n(*x), n(*y)),
            ("rotate", [a]) => format!("rotate({}deg)", n(*a)),
            ("rotate", [a, x, y]) => format!("translate({}px,{}px) rotate({}deg) translate({}px,{}px)", n(*x), n(*y), n(*a), n(-*x), n(-*y)),
            ("skewX", [a]) => format!("skewX({}deg)", n(*a)),
            ("skewY", [a]) => format!("skewY({}deg)", n(*a)),
            _ => return None,
        };
        css.push_str(&part);
        css.push(' ');
        rest = rest[close + 1..].trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
    }
    if css.is_empty() {
        return None;
    }
    Some(slop_css::parser::parse_component_values(css.trim_end()))
}

/// The numbers of an SVG number list (whitespace and/or commas between).
fn numbers(text: &str) -> Option<Vec<f32>> {
    let mut p = PathScan { s: text.as_bytes(), i: 0 };
    let mut out = Vec::new();
    loop {
        p.skip_separators();
        if p.i >= p.s.len() {
            return Some(out);
        }
        out.push(p.number()?);
    }
}

struct PathScan<'a> {
    s: &'a [u8],
    i: usize,
}

impl PathScan<'_> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
            self.i += 1;
        }
    }
    fn skip_separators(&mut self) {
        self.skip_ws();
        if self.i < self.s.len() && self.s[self.i] == b',' {
            self.i += 1;
            self.skip_ws();
        }
    }
    fn number(&mut self) -> Option<f32> {
        let start = self.i;
        let s = self.s;
        let mut i = self.i;
        if i < s.len() && matches!(s[i], b'+' | b'-') {
            i += 1;
        }
        let digits = |i: &mut usize| {
            let from = *i;
            while *i < s.len() && s[*i].is_ascii_digit() {
                *i += 1;
            }
            *i > from
        };
        let int = digits(&mut i);
        let mut frac = false;
        if i < s.len() && s[i] == b'.' {
            i += 1;
            frac = digits(&mut i);
        }
        if !int && !frac {
            return None;
        }
        if i < s.len() && matches!(s[i], b'e' | b'E') {
            let mut j = i + 1;
            if j < s.len() && matches!(s[j], b'+' | b'-') {
                j += 1;
            }
            if digits(&mut j) {
                i = j;
            }
        }
        let v: f32 = std::str::from_utf8(&s[start..i]).ok()?.parse().ok()?;
        self.i = i;
        v.is_finite().then_some(v)
    }
    fn flag(&mut self) -> Option<f32> {
        match self.s.get(self.i) {
            Some(b'0') => {
                self.i += 1;
                Some(0.0)
            }
            Some(b'1') => {
                self.i += 1;
                Some(1.0)
            }
            _ => None,
        }
    }
}

/// Path data with every command made absolute, serialized as CSS does
/// (commands and numbers separated by single spaces), or `None` when the
/// first command is not a moveto or nothing parses. Data after an error is
/// dropped (SVG 2 §9.5.4, error handling).
pub fn absolute_path(d: &str) -> Option<String> {
    let mut p = PathScan { s: d.as_bytes(), i: 0 };
    let mut out: Vec<String> = Vec::new();
    let (mut cx, mut cy, mut sx, mut sy) = (0f32, 0f32, 0f32, 0f32);
    let mut cmd: Option<u8> = None;
    let num = |v: f32| -> String { if v == 0.0 { "0".into() } else { format!("{v}") } };
    loop {
        p.skip_ws();
        if p.i >= p.s.len() {
            break;
        }
        let c = p.s[p.i];
        if c.is_ascii_alphabetic() {
            if !b"MmLlHhVvCcSsQqTtAaZz".contains(&c) {
                break;
            }
            if out.is_empty() && !matches!(c, b'M' | b'm') {
                return None;
            }
            p.i += 1;
            cmd = Some(c);
            if matches!(c, b'Z' | b'z') {
                out.push("Z".into());
                cx = sx;
                cy = sy;
                cmd = None;
                continue;
            }
        } else if cmd.is_none() {
            break;
        } else if p.s.get(p.i) == Some(&b',') {
            break;
        }
        let Some(c) = cmd else { break };
        let rel = c.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        let count = match c.to_ascii_uppercase() {
            b'M' | b'L' | b'T' => 2,
            b'H' | b'V' => 1,
            b'C' => 6,
            b'S' | b'Q' => 4,
            b'A' => 7,
            _ => break,
        };
        let mut args = Vec::with_capacity(count);
        let mut ok = true;
        for k in 0..count {
            if k > 0 {
                p.skip_separators();
            } else {
                p.skip_ws();
            }
            let v = if c.to_ascii_uppercase() == b'A' && (k == 3 || k == 4) { p.flag() } else { p.number() };
            match v {
                Some(v) => args.push(v),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            break;
        }
        let upper = c.to_ascii_uppercase();
        let mut text = String::from(upper as char);
        match upper {
            b'H' => {
                cx = args[0] + ox;
                text += &format!(" {}", num(cx));
            }
            b'V' => {
                cy = args[0] + oy;
                text += &format!(" {}", num(cy));
            }
            b'A' => {
                cx = args[5] + ox;
                cy = args[6] + oy;
                text += &format!(" {} {} {} {} {} {} {}", num(args[0]), num(args[1]), num(args[2]), args[3] as u8, args[4] as u8, num(cx), num(cy));
            }
            _ => {
                for pair in args.chunks(2) {
                    text += &format!(" {} {}", num(pair[0] + ox), num(pair[1] + oy));
                }
                cx = args[count - 2] + ox;
                cy = args[count - 1] + oy;
            }
        }
        if upper == b'M' {
            sx = cx;
            sy = cy;
            // Further pairs after a moveto are linetos.
            cmd = Some(if rel { b'l' } else { b'L' });
        }
        out.push(text);
        p.skip_separators();
    }
    if out.is_empty() { None } else { Some(out.join(" ")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(absolute_path("m 10 5 h 40").as_deref(), Some("M 10 5 H 50"));
        assert_eq!(absolute_path("M0,0 L1,1").as_deref(), Some("M 0 0 L 1 1"));
        assert_eq!(absolute_path("M1 2 3 4z l1 1").as_deref(), Some("M 1 2 L 3 4 Z L 2 3"));
        assert_eq!(absolute_path("M0 0a5 5 0 1010 10").as_deref(), Some("M 0 0 A 5 5 0 1 0 10 10"));
        assert_eq!(absolute_path("L 1 1"), None);
        assert_eq!(absolute_path("M 1 1 L 2"), Some("M 1 1".into()));
    }

    #[test]
    fn attributes() {
        assert!(parse_attribute("cx", "5").is_some());
        assert!(parse_attribute("cx", "auto").is_none());
        assert!(parse_attribute("cx", "10px 20px").is_none());
        assert!(parse_attribute("r", "-20").is_none());
        assert!(parse_attribute("fill", "red !important").is_none());
        assert!(parse_attribute("fill", "var(--x)").is_none());
        assert!(parse_attribute("fill-rule", "evenodd").is_some());
        assert!(parse_attribute("transform", "rotate(45 10 10) scale(2)").is_some());
        assert_eq!(presentation_property("g", "cx"), None);
        assert_eq!(presentation_property("svg", "width"), None);
        assert_eq!(presentation_property("rect", "width"), Some("width"));
        assert_eq!(presentation_property("pattern", "transform"), None);
        assert_eq!(presentation_property("pattern", "patternTransform"), Some("transform"));
        assert_eq!(presentation_property("set", "fill"), None);
        assert_eq!(paint_order("fill stroke"), "fill");
        assert_eq!(paint_order("fill markers stroke"), "fill markers");
        assert_eq!(paint_order("markers fill"), "markers");
        assert_eq!(paint_order("fill stroke markers"), "fill");
        assert_eq!(finish("stroke-dasharray", "10 20% calc(1px + 2%)".into()), "10px, 20%, calc(1px + 2%)");
        assert_eq!(finish("r", "-10px".into()), "0px");
        assert_eq!(finish("cx", "0".into()), "0px");
        assert_eq!(finish("fill-opacity", "3".into()), "1");
    }

    #[test]
    fn inherited_and_handled_match_registry() {
        for &p in PROPERTIES {
            assert_eq!(handled(p), Some(p), "handled({p})");
            let expected = crate::syntax::property(p).is_some_and(|prop| prop.inherited);
            assert_eq!(inherited(p), expected, "inherited({p}) mismatch vs syntax::property");
        }
    }

    #[test]
    fn fast_compute_matches_syntax_computed() {
        let ctx = Ctx {
            font_size: 16.0,
            root_font_size: 16.0,
            viewport_width: 800.0,
            viewport_height: 600.0,
            container_width: 800.0,
            container_height: 600.0,
            line_height: 19.2,
            ch: 8.0,
            ex: 8.0,
            zoom: 1.0,
        };
        let cases = [
            ("cx", "12.5"),
            ("cy", "-0"),
            ("r", "8.25"),
            ("rx", "3"),
            ("stroke-width", "1.5"),
            ("fill-opacity", "0.45"),
            ("stroke-opacity", "1.5"),
            ("fill", "none"),
            ("fill", "url(#studioGrad)"),
            ("fill", "#4f9cff"),
            ("fill", "hsl(120, 75%, 60%)"),
            ("stroke", "rgb(100, 120, 240)"),
            ("stroke", "rgba(10, 20, 30, 0.5)"),
            ("stop-color", "rebeccapurple"),
        ];
        for (prop, val) in cases {
            let parsed = parse_attribute(prop, val).unwrap_or_else(|| panic!("parse_attribute({prop}, {val})"));
            let fast = fast_compute(prop, &parsed).unwrap_or_else(|| panic!("fast_compute({prop}, {val}) returned None"));
            let slow = crate::syntax::computed_with_accent(prop, &parsed, &ctx, Color::BLACK, None, false, None)
                .map(|t| finish(prop, t))
                .unwrap_or_else(|| panic!("syntax::computed({prop}, {val}) returned None"));
            assert_eq!(fast, slow, "fast_compute vs syntax::computed for {prop}: {val}");
        }
    }
}
