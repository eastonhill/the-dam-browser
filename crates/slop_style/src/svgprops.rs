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
    PROPERTIES.iter().find(|p| **p == name).copied()
}

fn inherited(name: &str) -> bool {
    crate::syntax::property(name).is_some_and(|p| p.inherited)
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
            _ => crate::syntax::computed_with_accent(name, raw, ctx, s.color, s.color_rich, s.is_dark_scheme(), s.accent)
                .or_else(|| Some(raw.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string()))
                .map(|text| finish(name, text)),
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

/// The presentation attributes every SVG element has (SVG 2 §6.6, the
/// table of presentation attributes; `transform` and the geometry
/// properties are handled apart).
const PRESENTATION: &[&str] = &[
    "alignment-baseline", "baseline-shift", "clip-path", "clip-rule", "color", "color-interpolation",
    "color-interpolation-filters", "color-rendering", "cursor", "direction", "display", "dominant-baseline", "fill",
    "fill-opacity", "fill-rule", "filter", "flood-color", "flood-opacity", "font-family", "font-size", "font-size-adjust",
    "font-stretch", "font-style", "font-variant", "font-weight", "image-rendering", "letter-spacing", "lighting-color",
    "marker-end", "marker-mid", "marker-start", "mask", "mask-type", "opacity", "overflow", "paint-order", "pointer-events",
    "shape-rendering", "stop-color", "stop-opacity", "stroke", "stroke-dasharray", "stroke-dashoffset", "stroke-linecap",
    "stroke-linejoin", "stroke-miterlimit", "stroke-opacity", "stroke-width", "text-anchor", "text-decoration",
    "text-overflow", "text-rendering", "transform-origin", "unicode-bidi", "vector-effect", "visibility", "white-space",
    "word-spacing", "writing-mode",
];

/// The property an attribute of an SVG element (`element` its local name)
/// is the presentation attribute of, if it is one.
pub fn presentation_property(element: &str, attr: &str) -> Option<&'static str> {
    // `fill` on the animation elements is their timing attribute (SVG
    // Animation, "fill"), not the property.
    if attr == "fill" && matches!(element, "animate" | "animateMotion" | "animateTransform" | "set" | "animateColor") {
        return None;
    }
    if let Some(p) = PRESENTATION.iter().find(|p| **p == attr) {
        return Some(p);
    }
    // The geometry properties, on the elements SVG 2 §10 lists for each.
    let geometry = match attr {
        "cx" | "cy" => matches!(element, "circle" | "ellipse"),
        "r" => element == "circle",
        "rx" | "ry" => matches!(element, "ellipse" | "rect"),
        "x" | "y" | "width" | "height" => matches!(element, "rect" | "image" | "foreignObject"),
        "d" => element == "path",
        _ => false,
    };
    if geometry {
        return PROPERTIES.iter().chain(["width", "height"].iter()).find(|p| **p == attr).copied();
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

/// An attribute's value as the property's value, or `None` when it is not
/// valid for the property (the attribute is then ignored).
fn parse_attribute(property: &str, text: &str) -> Option<Vec<CV>> {
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return None;
    }
    let mut value = match property {
        "d" => {
            // Path data, not CSS (SVG 2 §9.3.2): the property's `path()`.
            absolute_path(text)?;
            vec![CV::Function { name: "path".into(), values: vec![CV::Token(Token::Str(text.to_string()))] }]
        }
        "transform" => transform_value(text)?,
        _ => slop_css::parser::parse_component_values(text),
    };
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
}
