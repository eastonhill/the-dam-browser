//! CSS Borders and Box Decorations Level 4: `corner-shape` and its physical,
//! logical, and side shorthands (§4 Corner Shaping).

use crate::values::{contains_var, non_ws, scalar_ctx, Ctx, Scalar, NO_CTX};
use slop_css::{ComponentValue as CV, Token};

/// The 4 physical corner-shape longhands in clockwise order: TL, TR, BR, BL.
pub const PHYSICAL_LONGHANDS: [&str; 4] = [
    "corner-top-left-shape",
    "corner-top-right-shape",
    "corner-bottom-right-shape",
    "corner-bottom-left-shape",
];

/// The 4 logical corner-shape longhands.
pub const LOGICAL_LONGHANDS: [&str; 4] = [
    "corner-start-start-shape",
    "corner-start-end-shape",
    "corner-end-start-shape",
    "corner-end-end-shape",
];

/// The 8 side shorthands (1–2 values) and the pair of longhands they expand to.
/// Order follows CSS Borders 4 §4:
/// - top: top-left, top-right
/// - right: top-right, bottom-right
/// - bottom: bottom-left, bottom-right
/// - left: top-left, bottom-left
/// - block-start: start-start, start-end
/// - block-end: end-start, end-end
/// - inline-start: start-start, end-start
/// - inline-end: start-end, end-end
pub const SIDE_SHORTHANDS: [(&str, [&str; 2]); 8] = [
    ("corner-top-shape", ["corner-top-left-shape", "corner-top-right-shape"]),
    ("corner-right-shape", ["corner-top-right-shape", "corner-bottom-right-shape"]),
    ("corner-bottom-shape", ["corner-bottom-left-shape", "corner-bottom-right-shape"]),
    ("corner-left-shape", ["corner-top-left-shape", "corner-bottom-left-shape"]),
    ("corner-block-start-shape", ["corner-start-start-shape", "corner-start-end-shape"]),
    ("corner-block-end-shape", ["corner-end-start-shape", "corner-end-end-shape"]),
    ("corner-inline-start-shape", ["corner-start-start-shape", "corner-end-start-shape"]),
    ("corner-inline-end-shape", ["corner-start-end-shape", "corner-end-end-shape"]),
];

/// Default corner curvature (`round` = `superellipse(1)`).
pub const ROUND: f32 = 1.0;

/// Whether `name` is any `corner-shape` shorthand or longhand.
pub fn is_corner_shape_property(name: &str) -> bool {
    name == "corner-shape"
        || PHYSICAL_LONGHANDS.contains(&name)
        || LOGICAL_LONGHANDS.contains(&name)
        || SIDE_SHORTHANDS.iter().any(|(s, _)| *s == name)
}

/// Whether `name` is a 2-value side shorthand.
pub fn side_shorthand_longhands(name: &str) -> Option<[&'static str; 2]> {
    SIDE_SHORTHANDS.iter().find(|(s, _)| *s == name).map(|(_, l)| *l)
}

/// A parsed single `<corner-shape-value>` (either a keyword or `superellipse(...)`).
#[derive(Clone, Debug, PartialEq)]
pub enum CornerShapeValue {
    Keyword(&'static str, f32),
    Superellipse(f32),
    SuperellipseCalc(f32),
}

impl CornerShapeValue {
    /// Numeric curvature parameter $K$ (may be `+inf` or `-inf`).
    pub fn k(&self) -> f32 {
        match *self {
            Self::Keyword(_, k) | Self::Superellipse(k) | Self::SuperellipseCalc(k) => k,
        }
    }

    /// Specified-value canonical serialization (preserves keywords and `calc(...)`).
    pub fn serialize_specified(&self) -> String {
        match *self {
            Self::Keyword(kw, _) => kw.to_string(),
            Self::Superellipse(k) => format!("superellipse({})", format_k(k)),
            Self::SuperellipseCalc(k) => format!("superellipse(calc({}))", format_k(k)),
        }
    }

    /// Computed-value serialization (CSS Borders 4 §4: always `superellipse(...)`).
    pub fn serialize_computed(&self) -> String {
        serialize_k(self.k())
    }
}

/// Format a curvature parameter `K` for inside `superellipse(...)`.
pub fn format_k(k: f32) -> String {
    if k.is_infinite() {
        if k.is_sign_positive() {
            "infinity".to_string()
        } else {
            "-infinity".to_string()
        }
    } else if k == 0.0 || k.is_nan() {
        "0".to_string()
    } else {
        crate::cssom::number(k)
    }
}

/// Serialize a curvature parameter `K` as its computed value `superellipse(...)`.
pub fn serialize_k(k: f32) -> String {
    format!("superellipse({})", format_k(k))
}

/// Parse a single `<corner-shape-value>` component value.
pub fn parse_one(cv: &CV, ctx: &Ctx) -> Option<CornerShapeValue> {
    match cv {
        CV::Token(Token::Ident(ident)) => {
            let lower = ident.to_ascii_lowercase();
            match lower.as_str() {
                "round" => Some(CornerShapeValue::Keyword("round", 1.0)),
                "scoop" => Some(CornerShapeValue::Keyword("scoop", -1.0)),
                "bevel" => Some(CornerShapeValue::Keyword("bevel", 0.0)),
                "squircle" => Some(CornerShapeValue::Keyword("squircle", 2.0)),
                "square" => Some(CornerShapeValue::Keyword("square", f32::INFINITY)),
                "notch" => Some(CornerShapeValue::Keyword("notch", f32::NEG_INFINITY)),
                _ => None,
            }
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("superellipse") => {
            let inner = non_ws(values);
            match inner.as_slice() {
                [CV::Token(Token::Number(n, _))] if !n.is_nan() => {
                    let k = if *n == 0.0 { 0.0 } else { *n as f32 };
                    Some(CornerShapeValue::Superellipse(k))
                }
                [CV::Token(Token::Ident(id))] if id.eq_ignore_ascii_case("infinity") => {
                    Some(CornerShapeValue::Superellipse(f32::INFINITY))
                }
                [CV::Token(Token::Ident(id))] if id.eq_ignore_ascii_case("-infinity") => {
                    Some(CornerShapeValue::Superellipse(f32::NEG_INFINITY))
                }
                [CV::Token(Token::Delim('+')), CV::Token(Token::Ident(id))] if id.eq_ignore_ascii_case("infinity") => {
                    Some(CornerShapeValue::Superellipse(f32::INFINITY))
                }
                [CV::Token(Token::Delim('-')), CV::Token(Token::Ident(id))] if id.eq_ignore_ascii_case("infinity") => {
                    Some(CornerShapeValue::Superellipse(f32::NEG_INFINITY))
                }
                [f @ CV::Function { name: fn_name, .. }] if crate::syntax::is_math_name(fn_name) => {
                    match scalar_ctx(f, ctx)? {
                        Scalar::Num(n) => {
                            let k = if n.is_nan() || n == 0.0 { 0.0 } else { n };
                            Some(CornerShapeValue::SuperellipseCalc(k))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Parse a single `<corner-shape-value>` declaration value into its curvature `K`.
pub fn parse_single_k(values: &[CV], ctx: &Ctx) -> Option<f32> {
    let items = non_ws(values);
    if items.len() != 1 {
        return None;
    }
    parse_one(items[0], ctx).map(|v| v.k())
}

fn is_global(values: &[CV]) -> bool {
    let items = non_ws(values);
    matches!(items.as_slice(), [CV::Token(Token::Ident(k))] if crate::syntax::is_wide_keyword(k))
}

/// Validate a `corner-*-shape` property value. Returns `Some(bool)` if `property`
/// is a corner-shape property, `None` otherwise.
pub fn valid(property: &str, value: &[CV]) -> Option<bool> {
    if !is_corner_shape_property(property) {
        return None;
    }
    let items = non_ws(value);
    if items.is_empty() {
        return Some(false);
    }
    if is_global(value) || contains_var(value) {
        return Some(true);
    }
    let max = if property == "corner-shape" {
        4
    } else if side_shorthand_longhands(property).is_some() {
        2
    } else {
        1
    };
    if items.len() > max {
        return Some(false);
    }
    Some(items.iter().all(|cv| parse_one(cv, &NO_CTX).is_some()))
}

/// Shorten 4 corner strings into 1..4 shorthand tokens.
pub fn shorten_four(vals: [String; 4]) -> String {
    let [tl, tr, br, bl] = vals;
    if tl == tr && tr == br && br == bl {
        tl
    } else if tl == br && tr == bl {
        format!("{tl} {tr}")
    } else if tr == bl {
        format!("{tl} {tr} {br}")
    } else {
        format!("{tl} {tr} {br} {bl}")
    }
}

/// Shorten 2 corner strings into 1..2 shorthand tokens.
pub fn shorten_pair(a: String, b: String) -> String {
    if a == b { a } else { format!("{a} {b}") }
}

/// Canonical specified-value serialization for `corner-*-shape` properties.
/// Returns `Some(Option<String>)` if `property` is a corner-shape property.
pub fn canonical(property: &str, value: &[CV]) -> Option<Option<String>> {
    if !is_corner_shape_property(property) {
        return None;
    }
    let items = non_ws(value);
    if items.is_empty() || contains_var(value) {
        return Some(None);
    }
    if let [CV::Token(Token::Ident(k))] = items.as_slice() {
        if crate::syntax::is_wide_keyword(k) {
            return Some(Some(k.to_ascii_lowercase()));
        }
    }
    let max = if property == "corner-shape" {
        4
    } else if side_shorthand_longhands(property).is_some() {
        2
    } else {
        1
    };
    if items.len() > max {
        return Some(None);
    }
    let parsed: Option<Vec<CornerShapeValue>> = items.iter().map(|cv| parse_one(cv, &NO_CTX)).collect();
    let Some(parsed) = parsed else { return Some(None) };
    let strs: Vec<String> = parsed.iter().map(CornerShapeValue::serialize_specified).collect();
    let out = if property == "corner-shape" {
        let four = match strs.len() {
            1 => [strs[0].clone(), strs[0].clone(), strs[0].clone(), strs[0].clone()],
            2 => [strs[0].clone(), strs[1].clone(), strs[0].clone(), strs[1].clone()],
            3 => [strs[0].clone(), strs[1].clone(), strs[2].clone(), strs[1].clone()],
            4 => [strs[0].clone(), strs[1].clone(), strs[2].clone(), strs[3].clone()],
            _ => return Some(None),
        };
        shorten_four(four)
    } else if side_shorthand_longhands(property).is_some() {
        match strs.len() {
            1 => strs[0].clone(),
            2 => shorten_pair(strs[0].clone(), strs[1].clone()),
            _ => return Some(None),
        }
    } else {
        strs[0].clone()
    };
    Some(Some(out))
}

/// Computed-value serialization for `corner-*-shape` properties (when called via `syntax::computed`).
pub fn computed(property: &str, value: &[CV], ctx: &Ctx) -> Option<Option<String>> {
    if !is_corner_shape_property(property) {
        return None;
    }
    let items = non_ws(value);
    if items.is_empty() || contains_var(value) {
        return Some(None);
    }
    let max = if property == "corner-shape" {
        4
    } else if side_shorthand_longhands(property).is_some() {
        2
    } else {
        1
    };
    if items.len() > max {
        return Some(None);
    }
    let parsed: Option<Vec<CornerShapeValue>> = items.iter().map(|cv| parse_one(cv, ctx)).collect();
    let Some(parsed) = parsed else { return Some(None) };
    let strs: Vec<String> = parsed.iter().map(CornerShapeValue::serialize_computed).collect();
    let out = if property == "corner-shape" {
        let four = match strs.len() {
            1 => [strs[0].clone(), strs[0].clone(), strs[0].clone(), strs[0].clone()],
            2 => [strs[0].clone(), strs[1].clone(), strs[0].clone(), strs[1].clone()],
            3 => [strs[0].clone(), strs[1].clone(), strs[2].clone(), strs[1].clone()],
            4 => [strs[0].clone(), strs[1].clone(), strs[2].clone(), strs[3].clone()],
            _ => return Some(None),
        };
        shorten_four(four)
    } else if side_shorthand_longhands(property).is_some() {
        match strs.len() {
            1 => strs[0].clone(),
            2 => shorten_pair(strs[0].clone(), strs[1].clone()),
            _ => return Some(None),
        }
    } else {
        strs[0].clone()
    };
    Some(Some(out))
}

/// Expand `corner-shape`, its 8 side shorthands, and pass through logical longhands.
/// Returns `true` if `name` was handled.
pub fn expand(name: &str, value: &[CV], out: &mut Vec<(&'static str, Vec<CV>)>) -> bool {
    if let Some(&l) = LOGICAL_LONGHANDS.iter().find(|&&l| l == name) {
        out.push((l, value.to_vec()));
        return true;
    }
    if name == "corner-shape" {
        if is_global(value) {
            for l in PHYSICAL_LONGHANDS {
                out.push((l, value.to_vec()));
            }
            return true;
        }
        let items = non_ws(value);
        if items.is_empty() || items.len() > 4 {
            return true;
        }
        if !contains_var(value) && !items.iter().all(|cv| parse_one(cv, &NO_CTX).is_some()) {
            return true;
        }
        let expanded = match items.len() {
            1 => [items[0], items[0], items[0], items[0]],
            2 => [items[0], items[1], items[0], items[1]],
            3 => [items[0], items[1], items[2], items[1]],
            4 => [items[0], items[1], items[2], items[3]],
            _ => return true,
        };
        for (l, cv) in PHYSICAL_LONGHANDS.iter().zip(expanded) {
            out.push((l, vec![cv.clone()]));
        }
        return true;
    }
    if let Some([l0, l1]) = side_shorthand_longhands(name) {
        if is_global(value) {
            out.push((l0, value.to_vec()));
            out.push((l1, value.to_vec()));
            return true;
        }
        let items = non_ws(value);
        if items.is_empty() || items.len() > 2 {
            return true;
        }
        if !contains_var(value) && !items.iter().all(|cv| parse_one(cv, &NO_CTX).is_some()) {
            return true;
        }
        let v0 = vec![items[0].clone()];
        let v1 = vec![items.get(1).copied().unwrap_or(items[0]).clone()];
        out.push((l0, v0));
        out.push((l1, v1));
        return true;
    }
    false
}

/// Map a physical corner name (`"top-left"`, `"top-right"`, `"bottom-right"`, `"bottom-left"`)
/// to its index `0..4`.
pub fn physical_corner_index(prop: &str) -> Option<usize> {
    match prop {
        "corner-top-left-shape" => Some(0),
        "corner-top-right-shape" => Some(1),
        "corner-bottom-right-shape" => Some(2),
        "corner-bottom-left-shape" => Some(3),
        _ => None,
    }
}

/// Computed CSSOM value for any `corner-*-shape` property (longhand or shorthand).
pub fn css_value(s: &crate::ComputedStyle, property: &str, rtl: bool, wm: u8) -> Option<String> {
    if !is_corner_shape_property(property) {
        return None;
    }
    if let Some(i) = physical_corner_index(property) {
        return Some(serialize_k(s.corner_shape[i]));
    }
    if property == "corner-shape" {
        let strs = s.corner_shape.map(serialize_k);
        return Some(shorten_four(strs));
    }
    if let Some([l0, l1]) = side_shorthand_longhands(property) {
        let p0 = crate::props::physical(l0, rtl, wm).unwrap_or(l0);
        let p1 = crate::props::physical(l1, rtl, wm).unwrap_or(l1);
        let i0 = physical_corner_index(p0)?;
        let i1 = physical_corner_index(p1)?;
        return Some(shorten_pair(serialize_k(s.corner_shape[i0]), serialize_k(s.corner_shape[i1])));
    }
    None
}

/// CSS Borders 4 §4.3: map curvature $K \in [-\infty, +\infty]$ to the diagonal
/// half-corner progress $s \in [0, 1]$ used for smooth interpolation:
/// - $K = +\infty \implies s = 1$
/// - $K = -\infty \implies s = 0$
/// - $K \ge 0 \implies s = 2^{-2^{-K}}$
/// - $K < 0 \implies s = 1 - 2^{-2^{K}}$
pub fn k_to_half_corner(k: f64) -> f64 {
    if k.is_infinite() {
        return if k.is_sign_positive() { 1.0 } else { 0.0 };
    }
    if k >= 0.0 {
        0.5_f64.powf(2.0_f64.powf(-k))
    } else {
        1.0 - 0.5_f64.powf(2.0_f64.powf(k))
    }
}

/// Inverse of [`k_to_half_corner`]: map diagonal half-corner progress $s \in [0, 1]$
/// back to curvature $K \in [-\infty, +\infty]$.
pub fn half_corner_to_k(s: f64) -> f64 {
    if s >= 1.0 {
        f64::INFINITY
    } else if s <= 0.0 {
        f64::NEG_INFINITY
    } else if (s - 0.5).abs() < 1e-12 {
        0.0
    } else if s > 0.5 {
        -(-s.log2()).log2()
    } else {
        (-(1.0 - s).log2()).log2()
    }
}

/// Interpolate a single `corner-*-shape` value from `from` to `to` at progress `t`.
pub fn interpolate(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let k1 = parse_single_k(from, &NO_CTX)? as f64;
    let k2 = parse_single_k(to, &NO_CTX)? as f64;
    let s1 = k_to_half_corner(k1);
    let s2 = k_to_half_corner(k2);
    let s = s1 + (s2 - s1) * t;
    let k = half_corner_to_k(s);
    Some(vec![superellipse_cv(k)])
}

/// Construct a `superellipse(...)` [`CV`] from a curvature value `k`.
pub fn superellipse_cv(k: f64) -> CV {
    let arg = if k.is_infinite() {
        CV::Token(Token::Ident(if k.is_sign_positive() { "infinity" } else { "-infinity" }.into()))
    } else {
        let v = if k == 0.0 || k.is_nan() { 0.0_f32 } else { k as f32 };
        CV::Token(Token::Number(v, v.fract() == 0.0))
    };
    CV::Function { name: "superellipse".into(), values: vec![arg] }
}

/// Register all `corner-shape` longhands and shorthands in `syntax::tables()`.
pub fn register_properties(properties: &mut std::collections::HashMap<String, crate::syntax::Property>) {
    let syntax_one = "round | scoop | bevel | notch | square | squircle | superellipse(<number> | infinity | -infinity)";
    let syntax_two = "[ round | scoop | bevel | notch | square | squircle | superellipse(<number> | infinity | -infinity) ]{1,2}";
    let syntax_four = "[ round | scoop | bevel | notch | square | squircle | superellipse(<number> | infinity | -infinity) ]{1,4}";
    for &name in PHYSICAL_LONGHANDS.iter().chain(LOGICAL_LONGHANDS.iter()) {
        properties.insert(
            name.to_string(),
            crate::syntax::Property {
                name: name.to_string(),
                inherited: false,
                initial: "round".to_string(),
                longhands: Vec::new(),
                syntax: syntax_one.to_string(),
            },
        );
    }
    for &(name, longhands) in &SIDE_SHORTHANDS {
        properties.insert(
            name.to_string(),
            crate::syntax::Property {
                name: name.to_string(),
                inherited: false,
                initial: String::new(),
                longhands: longhands.iter().map(|s| (*s).to_string()).collect(),
                syntax: syntax_two.to_string(),
            },
        );
    }
    properties.insert(
        "corner-shape".to_string(),
        crate::syntax::Property {
            name: "corner-shape".to_string(),
            inherited: false,
            initial: String::new(),
            longhands: PHYSICAL_LONGHANDS.iter().map(|s| (*s).to_string()).collect(),
            syntax: syntax_four.to_string(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{animation, cssom, syntax};

    fn parse_val(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).pop().map(|d| d.value).unwrap_or_default()
    }

    #[test]
    fn corner_shape_valid_and_canonical() {
        assert!(syntax::valid("corner-top-left-shape", &parse_val("round")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("scoop")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("notch")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("bevel")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("squircle")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("square")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("superellipse(.5)")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("superellipse(infinity)")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("superellipse(-infinity)")));
        assert!(syntax::valid("corner-top-left-shape", &parse_val("superellipse(calc(0.5 * 4))")));

        assert!(!syntax::valid("corner-shape", &parse_val("auto")));
        assert!(!syntax::valid("corner-shape", &parse_val("none")));
        assert!(!syntax::valid("corner-shape", &parse_val("10px")));
        assert!(!syntax::valid("corner-shape", &parse_val("round round round round round")));
        assert!(!syntax::valid("corner-shape", &parse_val("superellipse(8 8)")));
        assert!(!syntax::valid("corner-top-shape", &parse_val("superellipse()")));

        assert_eq!(syntax::canonical("corner-top-left-shape", &parse_val("superellipse(.5)")).as_deref(), Some("superellipse(0.5)"));
        assert_eq!(syntax::canonical("corner-top-left-shape", &parse_val("superellipse(calc(0.5 * 4))")).as_deref(), Some("superellipse(calc(2))"));
        assert_eq!(syntax::canonical("corner-shape", &parse_val("round round round round")).as_deref(), Some("round"));
        assert_eq!(syntax::canonical("corner-shape", &parse_val("round scoop round scoop")).as_deref(), Some("round scoop"));
        assert_eq!(syntax::longhand_of("corner-bottom-shape", &parse_val("bevel notch"), "corner-bottom-left-shape").as_deref(), Some("bevel"));
        assert_eq!(syntax::longhand_of("corner-bottom-shape", &parse_val("bevel notch"), "corner-bottom-right-shape").as_deref(), Some("notch"));
        assert_eq!(syntax::longhand_of("corner-inline-start-shape", &parse_val("bevel notch"), "corner-start-start-shape").as_deref(), Some("bevel"));
        assert_eq!(syntax::longhand_of("corner-inline-start-shape", &parse_val("bevel notch"), "corner-end-start-shape").as_deref(), Some("notch"));
    }

    #[test]
    fn corner_shape_computed_and_interpolation() {
        let mut s = crate::ComputedStyle::initial();
        assert_eq!(cssom::css_value(&s, "corner-top-left-shape").as_deref(), Some("superellipse(1)"));
        assert_eq!(cssom::css_value(&s, "corner-shape").as_deref(), Some("superellipse(1)"));
        s.corner_shape = [0.0, 2.0, f32::INFINITY, f32::NEG_INFINITY];
        assert_eq!(
            cssom::css_value(&s, "corner-shape").as_deref(),
            Some("superellipse(0) superellipse(2) superellipse(infinity) superellipse(-infinity)")
        );
        assert_eq!(cssom::css_value(&s, "corner-top-shape").as_deref(), Some("superellipse(0) superellipse(2)"));
        assert_eq!(cssom::css_value(&s, "corner-bottom-shape").as_deref(), Some("superellipse(-infinity) superellipse(infinity)"));

        // Verify exact diagonal half-corner interpolation against WPT values.
        let interp_k = |from: &str, to: &str, t: f64| -> f32 {
            let v = interpolate(&parse_val(from), &parse_val(to), t).unwrap();
            parse_single_k(&v, &NO_CTX).unwrap()
        };
        assert!((interp_k("round", "bevel", 0.6) - 0.36).abs() < 0.01);
        assert!((interp_k("round", "bevel", -0.3) - 1.40).abs() < 0.01);
        assert!((interp_k("round", "bevel", 1.5) - (-0.46)).abs() < 0.01);
        assert!((interp_k("round", "scoop", 0.5) - 0.0).abs() < 0.01);
        assert!((interp_k("notch", "square", 0.5) - 0.0).abs() < 0.01);
        assert!(interp_k("notch", "square", 1.0).is_infinite() && interp_k("notch", "square", 1.0).is_sign_positive());
        assert!(interp_k("notch", "square", 0.0).is_infinite() && interp_k("notch", "square", 0.0).is_sign_negative());
    }

    #[test]
    fn border_radius_side_shorthands_and_border_image_animations() {
        assert!(syntax::valid("border-top-radius", &parse_val("1px 5%")));
        assert!(syntax::valid("border-top-radius", &parse_val("1px 2% / 3px 4px")));
        assert!(syntax::valid("border-block-start-radius", &parse_val("10px / 5px 10px")));
        assert_eq!(syntax::canonical("border-top-radius", &parse_val("10px 10px / 5px 5px")).as_deref(), Some("10px / 5px"));

        // border-image-slice interpolation & composition
        assert_eq!(animation::interpolate_text("border-image-slice", "0%", "50%", -0.3).as_deref(), Some("0%"));
        assert_eq!(animation::interpolate_text("border-image-slice", "0% 10 20% 30 fill", "40% 50 60% 70 fill", 0.5).as_deref(), Some("20% 30 40% 50 fill"));
        assert!(animation::interpolate_text("border-image-slice", "50%", "100", 0.5).is_none());
        assert_eq!(animation::compose_text("border-image-slice", "1 2 3 4", "1 2 3 4", "add").as_deref(), Some("2 4 6 8"));

        // border-image-width & border-image-outset
        assert_eq!(animation::interpolate_text("border-image-width", "10px auto auto 20", "110px auto auto 120", 0.3).as_deref(), Some("40px auto auto 50"));
        assert!(animation::interpolate_text("border-image-width", "10px", "20", 0.5).is_none());
        assert_eq!(animation::interpolate_text("border-image-outset", "1 2 3px 4px", "101 102 103px 104px", 0.3).as_deref(), Some("31 32 33px 34px"));
        assert!(animation::interpolate_text("border-image-outset", "1", "2px", 0.5).is_none());

        // border-shape parsing & canonicalization
        assert!(syntax::valid("border-shape", &parse_val("none")));
        assert!(syntax::valid("border-shape", &parse_val("circle() border-box circle() content-box")));
        assert!(syntax::valid("border-shape", &parse_val("circle() half-border-box")));
        assert!(!syntax::valid("border-shape", &parse_val("padding-box circle()")));
        assert!(!syntax::valid("border-shape", &parse_val("shape()")));
        assert_eq!(syntax::canonical("border-shape", &parse_val("circle() half-border-box")).as_deref(), Some("circle()"));
        assert_eq!(syntax::canonical("border-shape", &parse_val("circle() border-box circle() content-box")).as_deref(), Some("circle() circle() content-box"));
        assert_eq!(syntax::canonical("border-shape", &parse_val("circle() margin-box circle() padding-box")).as_deref(), Some("circle() margin-box circle()"));
    }
}
