//! Registered custom properties: CSS Properties and Values API 1.
//!
//! A custom property registered with `@property` (§3) or
//! `CSS.registerProperty()` (§4) has a syntax its values must match (§5),
//! an initial value, and inherits or not. Its computed value is typed
//! (§2.4): lengths become px, colours are resolved, and so on.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use slop_css::parser::{ComponentValue as CV, Declaration, Rule};
use slop_css::tokenizer::Token;

use crate::values::{Color, Ctx};

/// The data types a syntax component may name (§5.1).
const TYPES: [&str; 15] = [
    "angle", "color", "custom-ident", "image", "integer", "length", "length-percentage", "number", "percentage", "resolution", "string", "time",
    "transform-function", "transform-list", "url",
];

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Type(&'static str),
    Ident(String),
}

/// One syntax component: a type or an identifier, with an optional `+`
/// (space-separated list) or `#` (comma-separated list).
#[derive(Clone, Debug, PartialEq)]
pub struct Component {
    pub kind: Kind,
    pub mult: Option<char>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Syntax {
    /// `*`: any token sequence, as an unregistered property.
    Universal,
    List(Vec<Component>),
}

/// A registration: the syntax, whether it inherits, and the computed initial value.
#[derive(Clone, Debug)]
pub struct Registration {
    pub syntax: Syntax,
    pub inherits: bool,
    /// `None` only for the universal syntax without an initial value (the
    /// guaranteed-invalid value).
    pub initial: Option<Vec<CV>>,
}

pub type Registry = HashMap<String, Registration>;

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

fn name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn name_char(c: char) -> bool {
    name_start(c) || c.is_ascii_digit() || c == '-'
}

fn valid_escape(s: &[char], i: usize) -> bool {
    s.get(i) == Some(&'\\') && s.get(i + 1).is_some_and(|&c| c != '\n')
}

/// Consume an identifier at `i` (CSS Syntax 3 §4.3.11), escapes decoded.
fn ident(s: &[char], i: &mut usize) -> Option<String> {
    let starts = match s.get(*i) {
        Some('-') => s.get(*i + 1).is_some_and(|&c| name_start(c) || c == '-') || valid_escape(s, *i + 1),
        Some(&c) if name_start(c) => true,
        Some('\\') => valid_escape(s, *i),
        _ => false,
    };
    if !starts {
        return None;
    }
    let mut out = String::new();
    while let Some(&c) = s.get(*i) {
        if name_char(c) {
            out.push(c);
            *i += 1;
        } else if valid_escape(s, *i) {
            *i += 1;
            let mut hex = String::new();
            while hex.len() < 6 && s.get(*i).is_some_and(|c| c.is_ascii_hexdigit()) {
                hex.push(s[*i]);
                *i += 1;
            }
            if hex.is_empty() {
                out.push(s[*i]);
                *i += 1;
            } else {
                if s.get(*i).is_some_and(|&c| is_ws(c)) {
                    *i += 1;
                }
                let n = u32::from_str_radix(&hex, 16).unwrap_or(0);
                out.push(if n == 0 { '\u{fffd}' } else { char::from_u32(n).unwrap_or('\u{fffd}') });
            }
        } else {
            break;
        }
    }
    Some(out)
}

/// Parse a syntax string (§5.4, "consume a syntax definition").
pub fn parse_syntax(text: &str) -> Option<Syntax> {
    let s: Vec<char> = text.chars().collect();
    let trimmed: String = text.trim_matches(is_ws).to_string();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "*" {
        return Some(Syntax::Universal);
    }
    let mut i = 0;
    let mut list = Vec::new();
    loop {
        while s.get(i).is_some_and(|&c| is_ws(c)) {
            i += 1;
        }
        let kind = if s.get(i) == Some(&'<') {
            let end = (i + 1..s.len()).find(|&j| s[j] == '>')?;
            let name: String = s[i + 1..end].iter().collect();
            i = end + 1;
            Kind::Type(TYPES.iter().find(|t| **t == name)?)
        } else {
            let name = ident(&s, &mut i)?;
            if crate::syntax::is_wide_keyword(&name) || name.eq_ignore_ascii_case("default") {
                return None;
            }
            Kind::Ident(name)
        };
        let mult = match s.get(i) {
            Some(&c @ ('+' | '#')) => {
                i += 1;
                if kind == Kind::Type("transform-list") {
                    return None;
                }
                Some(c)
            }
            _ => None,
        };
        list.push(Component { kind, mult });
        while s.get(i).is_some_and(|&c| is_ws(c)) {
            i += 1;
        }
        match s.get(i) {
            None => return Some(Syntax::List(list)),
            Some('|') => i += 1,
            _ => return None,
        }
    }
}

fn solid(v: &[CV]) -> Vec<&CV> {
    v.iter().filter(|x| !x.is_whitespace()).collect()
}

fn is_wide(value: &[CV]) -> Option<String> {
    match solid(value).as_slice() {
        [CV::Token(Token::Ident(k))] if crate::syntax::is_wide_keyword(k) => Some(k.to_ascii_lowercase()),
        _ => None,
    }
}

/// Whether `value` matches one syntax component.
fn matches(c: &Component, value: &[CV]) -> bool {
    let items = solid(value);
    if items.is_empty() {
        return false;
    }
    match &c.kind {
        Kind::Ident(name) => {
            let is = |v: &CV| matches!(v, CV::Token(Token::Ident(i)) if i == name);
            match c.mult {
                None => items.len() == 1 && is(items[0]),
                Some('+') => items.iter().all(|v| is(v)),
                _ => items.iter().enumerate().all(|(k, v)| if k % 2 == 0 { is(v) } else { **v == CV::Token(Token::Comma) }) && items.len() % 2 == 1,
            }
        }
        Kind::Type(t) => {
            // CSS Properties & Values API §5.1: `<angle>` and `<time>` do not
            // allow unitless `0` in registered custom properties.
            if matches!(*t, "angle" | "time") && items.iter().any(|v| matches!(v, CV::Token(Token::Number(..)))) {
                return false;
            }
            let t = if *t == "transform-list" { "transform-function>+".to_string() } else { format!("{t}>") };
            let grammar = match c.mult {
                None => format!("<{t}"),
                Some(m) => format!("<{t}{m}"),
            };
            crate::syntax::matches_grammar(&grammar, value)
        }
    }
}

/// The first component of the syntax that `value` matches.
fn matching<'a>(syntax: &'a Syntax, value: &[CV]) -> Option<Option<&'a Component>> {
    match syntax {
        Syntax::Universal => Some(None),
        Syntax::List(list) => list.iter().find(|c| matches(c, value)).map(Some),
    }
}

/// Whether the value is fine as a custom property value at all: balanced,
/// no bad strings or URLs, no top-level `!` or `;`.
fn sane(value: &[CV], top: bool) -> bool {
    value.iter().all(|v| match v {
        CV::Token(Token::BadString | Token::BadUrl | Token::RParen | Token::RBracket | Token::RBrace) => false,
        CV::Token(Token::Delim('!') | Token::Semicolon) => !top,
        CV::Function { values, .. } | CV::Block { values, .. } => sane(values, false),
        _ => true,
    })
}

/// Units that depend on the element's font or its container.
fn relative_unit(u: &str) -> bool {
    const UNITS: [&str; 18] = ["em", "rem", "ex", "rex", "ch", "rch", "ic", "ric", "cap", "rcap", "lh", "rlh", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax"];
    UNITS.iter().any(|x| u.eq_ignore_ascii_case(x))
}

fn computationally_independent(value: &[CV]) -> bool {
    value.iter().all(|v| match v {
        CV::Token(Token::Dimension(_, u)) => !relative_unit(u),
        CV::Function { name, values } => {
            !["var", "env", "attr", "sibling-index", "sibling-count"].iter().any(|f| name.eq_ignore_ascii_case(f))
                && computationally_independent(values)
        }
        CV::Block { values, .. } => computationally_independent(values),
        _ => true,
    })
}

fn contains_var(value: &[CV]) -> bool {
    value.iter().any(|v| match v {
        CV::Function { name, values } => ["var", "env", "attr"].iter().any(|f| name.eq_ignore_ascii_case(f)) || contains_var(values),
        CV::Block { values, .. } => contains_var(values),
        _ => false,
    })
}

/// Seconds for `s`/`ms`, dppx for resolutions: other units than the
/// shared math evaluator knows, folded by replacing them with numbers.
fn as_number(v: &CV, ctx: &Ctx, unit: &dyn Fn(&str) -> Option<f32>) -> Option<f32> {
    fn swap(v: &CV, unit: &dyn Fn(&str) -> Option<f32>) -> CV {
        match v {
            CV::Token(Token::Dimension(n, u)) => match unit(&u.to_ascii_lowercase()) {
                Some(f) => CV::Token(Token::Number(n * f, false)),
                None => v.clone(),
            },
            CV::Function { name, values } => CV::Function { name: name.clone(), values: values.iter().map(|x| swap(x, unit)).collect() },
            CV::Block { open, values } => CV::Block { open: *open, values: values.iter().map(|x| swap(x, unit)).collect() },
            other => other.clone(),
        }
    }
    crate::values::parse_number(std::slice::from_ref(&swap(v, unit)), ctx)
}

/// One item's computed value as text.
fn compute_item(t: &str, v: &CV, ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>) -> Option<String> {
    use crate::syntax::{computed_one_color_accent, number_text};
    Some(match t {
        "integer" => {
            let n = crate::values::parse_number(std::slice::from_ref(v), ctx)?;
            // CSS Values 4 §3.1: integers round halfway towards +∞.
            number_text(((n as f64) + 0.5).floor() as f32)
        }
        "number" => number_text(crate::values::parse_number(std::slice::from_ref(v), ctx)?),
        "angle" => format!("{}deg", number_text(crate::values::parse_angle_in(v, ctx)?)),
        "time" => format!(
            "{}s",
            number_text(as_number(v, ctx, &|u| match u {
                "s" => Some(1.0),
                "ms" => Some(0.001),
                _ => None,
            })?)
        ),
        "resolution" => {
            let n = as_number(v, ctx, &|u| match u {
                "dppx" | "x" => Some(1.0),
                "dpi" => Some(1.0 / 96.0),
                "dpcm" => Some(2.54 / 96.0),
                _ => None,
            })?;
            if n < 0.0 {
                return None;
            }
            format!("{}dppx", number_text(n))
        }
        "length" | "length-percentage" | "percentage" | "color" | "transform-function" | "transform-list" => {
            if t == "length" {
                if let Some(crate::values::Length::Lin(l)) = crate::values::parse_length(std::slice::from_ref(v), ctx) {
                    if l.pct == 0.0 {
                        return Some(format!("{}px", number_text(l.px)));
                    }
                }
            }
            if t == "color" {
                if let CV::Token(Token::Ident(i)) = v {
                    if i.eq_ignore_ascii_case("currentcolor") {
                        return Some(computed_one_color_accent(v, ctx, current, dark, accent));
                    }
                }
            }
            let text = computed_one_color_accent(v, ctx, current, dark, accent);
            if t.starts_with("transform") { transform_case(text) } else { text }
        }
        _ => crate::syntax::serialize_custom(v),
    })
}

/// Transform function names as the specification writes them
/// (`translateX`), where serializing lowered them.
fn transform_case(mut text: String) -> String {
    const NAMES: [&str; 15] = ["translateX", "translateY", "translateZ", "translate3d", "scaleX", "scaleY", "scaleZ", "scale3d", "rotateX", "rotateY", "rotateZ", "rotate3d", "skewX", "skewY", "matrix3d"];
    for n in NAMES {
        let low = format!("{}(", n.to_ascii_lowercase());
        if text.contains(&low) {
            text = text.replace(&low, &format!("{n}("));
        }
    }
    text
}

/// The computed value of `value` for the component `c` (§2.4), as tokens.
fn compute_with(c: Option<&Component>, value: &[CV], ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>) -> Option<Vec<CV>> {
    let Some(c) = c else {
        let mut v = value.to_vec();
        slop_css::parser::trim_whitespace(&mut v);
        return Some(v);
    };
    let t = match &c.kind {
        Kind::Ident(name) => {
            let sep = if c.mult == Some('#') { ", " } else { " " };
            let n = solid(value).iter().filter(|v| v.ident().is_some()).count();
            return Some(slop_css::parser::parse_component_values(&vec![name.as_str(); n].join(sep)));
        }
        Kind::Type(t) => *t,
    };
    let items = solid(value);
    let mut parts = Vec::new();
    for v in items {
        if *v == CV::Token(Token::Comma) {
            continue;
        }
        parts.push(compute_item(t, v, ctx, current, dark, accent)?);
    }
    let sep = if c.mult == Some('#') { ", " } else { " " };
    Some(slop_css::parser::parse_component_values(&parts.join(sep)))
}

/// The computed value of a value already known to match (or not) the
/// registration's syntax; `None` if it does not match.
pub fn compute(reg: &Registration, value: &[CV], ctx: &Ctx, current: Color) -> Option<Vec<CV>> {
    compute_in(reg, value, ctx, current, false, None)
}

pub fn compute_in(reg: &Registration, value: &[CV], ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>) -> Option<Vec<CV>> {
    if !sane(value, true) {
        return None;
    }
    let c = matching(&reg.syntax, value)?;
    compute_with(c, value, ctx, current, dark, accent)
}

/// Check and compute an initial value (§3.3 and §4.1): it must match the
/// syntax and be computationally independent. Without one, the initial
/// value is the guaranteed-invalid value (`None`).
pub fn initial_value(syntax: &Syntax, value: Option<&[CV]>, ctx: &Ctx) -> Result<Option<Vec<CV>>, ()> {
    let Some(value) = value else { return Ok(None) };
    if is_wide(value).is_some() || !sane(value, true) || contains_var(value) {
        return Err(());
    }
    if *syntax == Syntax::Universal {
        let v = compute_with(None, value, ctx, Color::BLACK, false, None).ok_or(())?;
        // A valid empty value substitutes as nothing (one space).
        return Ok(Some(if v.is_empty() { vec![CV::Token(Token::Whitespace)] } else { v }));
    }
    if !computationally_independent(value) {
        return Err(());
    }
    let reg = Registration { syntax: syntax.clone(), inherits: false, initial: None };
    let computed = compute(&reg, value, ctx, Color::BLACK).ok_or(())?;
    // `currentcolor` stays a keyword until an element uses the value.
    if value.iter().any(crate::values::mentions_currentcolor) {
        let mut v = value.to_vec();
        slop_css::parser::trim_whitespace(&mut v);
        return Ok(Some(v));
    }
    Ok(Some(computed))
}

/// A registration from the text of `CSS.registerProperty()`'s arguments,
/// or `None` if it is invalid (a `SyntaxError`).
pub fn from_parts(syntax: &str, inherits: bool, initial: Option<&str>, ctx: &Ctx) -> Option<Registration> {
    let syntax = parse_syntax(syntax)?;
    let parsed = initial.map(slop_css::parser::parse_component_values);
    let initial = initial_value(&syntax, parsed.as_deref(), ctx).ok()?;
    Some(Registration { syntax, inherits, initial })
}

/// The `syntax` descriptor of an `@property` rule as a string, if it is
/// one that parses: anything else is ignored (§3.1), leaving `*`.
pub fn rule_syntax(declarations: &[Declaration]) -> Option<String> {
    let d = declarations.iter().rev().find(|d| d.name.eq_ignore_ascii_case("syntax"))?;
    match solid(&d.value).as_slice() {
        [CV::Token(Token::Str(s))] if parse_syntax(s).is_some() => Some(s.clone()),
        _ => None,
    }
}

/// The `inherits` descriptor, if valid (§3.2): `true` or `false`.
pub fn rule_inherits(declarations: &[Declaration]) -> Option<bool> {
    let d = declarations.iter().rev().find(|d| d.name.eq_ignore_ascii_case("inherits"))?;
    match solid(&d.value).as_slice() {
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("true") => Some(true),
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

/// A registration from an `@property` rule's descriptors (§3): an invalid
/// `syntax` or `inherits` is ignored (`*`, `true`); an invalid
/// `initial-value` makes the rule invalid (`None`).
pub fn from_rule(declarations: &[Declaration], ctx: &Ctx) -> Option<Registration> {
    let syntax = rule_syntax(declarations).and_then(|s| parse_syntax(&s)).unwrap_or(Syntax::Universal);
    let inherits = rule_inherits(declarations).unwrap_or(true);
    let initial_decl = declarations.iter().rev().find(|d| d.name.eq_ignore_ascii_case("initial-value"));
    let initial = initial_value(&syntax, initial_decl.map(|d| d.value.as_slice()), ctx).ok()?;
    Some(Registration { syntax, inherits, initial })
}

/// Collect raw `@property` rules along with their cascade layer key and source order.
pub(crate) fn collect_raw<'a>(
    rules: &'a [Rule],
    env: &slop_css::MediaEnv,
    layers: &mut crate::Layers,
    at: &(String, Vec<u32>),
    out: &mut Vec<(std::rc::Rc<[u32]>, usize, &'a str, &'a [Declaration])>,
) {
    let key: std::rc::Rc<[u32]> = at.1.iter().copied().chain([u32::MAX]).collect();
    for r in rules {
        match r {
            Rule::Property { name, declarations } => {
                let order = out.len();
                out.push((key.clone(), order, name.as_str(), declarations.as_slice()));
            }
            Rule::Media { query, rules } => {
                if slop_css::media::evaluate(query, env) {
                    collect_raw(rules, env, layers, at, out);
                }
            }
            Rule::Group(rules) | Rule::Container { rules, .. } => collect_raw(rules, env, layers, at, out),
            Rule::Layer { names, rules: None } => {
                for n in names {
                    layers.enter(at, Some(n));
                }
            }
            Rule::Layer { names, rules: Some(rules) } => {
                let inner = layers.enter(at, names.first().map(String::as_str));
                collect_raw(rules, env, layers, &inner, out);
            }
            _ => {}
        }
    }
}

/// The registrations of `@property` rules in `rules`, ordered by cascade layer
/// and source order (CSS Cascade 5 §6.4: unlayered beats all layers; later-declared
/// layers beat earlier-declared layers; source order breaks ties within a layer).
pub fn collect(rules: &[Rule], env: &slop_css::MediaEnv, ctx: &Ctx, out: &mut Registry) {
    let mut layers = crate::Layers::default();
    let top = (String::new(), Vec::new());
    let mut raw = Vec::new();
    collect_raw(rules, env, &mut layers, &top, &mut raw);
    raw.sort_by(|(ka, oa, _, _), (kb, ob, _, _)| (ka, oa).cmp(&(kb, ob)));
    for (_, _, name, decls) in raw {
        if let Some(reg) = from_rule(decls, ctx) {
            out.insert(name.to_string(), reg);
        }
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Arc<Registry>>> = const { RefCell::new(None) };
}

thread_local! {
    static SEEN: RefCell<Option<Arc<Registry>>> = const { RefCell::new(None) };
}

/// Whether the last styling on this thread had `name` registered.
pub fn seen(name: &str) -> bool {
    SEEN.with(|s| s.borrow().as_ref().is_some_and(|r| r.contains_key(name)))
}

/// The registration of `name` the last styling on this thread used.
pub fn seen_registration(name: &str) -> Option<Registration> {
    SEEN.with(|s| s.borrow().as_ref().and_then(|r| r.get(name).cloned()))
}

fn is_interpolable_type(t: &str) -> bool {
    matches!(
        t,
        "angle" | "color" | "integer" | "length" | "length-percentage" | "number" | "percentage" | "resolution" | "time" | "transform-function" | "transform-list"
    )
}

fn split_items(v: &[CV], comma: bool) -> Vec<CV> {
    solid(v)
        .into_iter()
        .filter(|x| !comma || **x != CV::Token(Token::Comma))
        .cloned()
        .collect()
}

fn join_items(items: Vec<CV>, comma: bool) -> Vec<CV> {
    let mut out = Vec::with_capacity(items.len() * 3);
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            if comma {
                out.push(CV::Token(Token::Comma));
            }
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(item);
    }
    out
}

/// Interpolate two values of a registered custom property as component values;
/// `None` if the two cannot be interpolated and the animation is discrete
/// (CSS Properties and Values API 1 §2.6: by the types of the syntax; the
/// universal syntax and mismatched branches are discrete).
pub fn interpolate_cv(reg: &Registration, from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    if matches!(reg.syntax, Syntax::Universal) {
        return None;
    }
    let mut a = from.to_vec();
    let mut b = to.to_vec();
    slop_css::parser::trim_whitespace(&mut a);
    slop_css::parser::trim_whitespace(&mut b);
    let ca = matching(&reg.syntax, &a)??;
    let cb = matching(&reg.syntax, &b)??;
    if ca != cb {
        return None;
    }
    let Kind::Type(ty) = ca.kind else {
        return None;
    };
    if !is_interpolable_type(ty) {
        return None;
    }
    let a = compute_with(Some(ca), &a, &crate::values::NO_CTX, Color::BLACK, false, None)?;
    let b = compute_with(Some(cb), &b, &crate::values::NO_CTX, Color::BLACK, false, None)?;
    if t == 0.0 {
        return Some(a);
    }
    if t == 1.0 {
        return Some(b);
    }
    let comma = ca.mult == Some('#');
    let mixed = match ty {
        "transform-list" => crate::transform_interp::interpolate(&a, &b, t)?,
        "transform-function" => {
            if ca.mult.is_none() {
                crate::transform_interp::interpolate(&a, &b, t)?
            } else {
                let ia = split_items(&a, comma);
                let ib = split_items(&b, comma);
                if ia.len() != ib.len() {
                    return None;
                }
                let mut out = Vec::with_capacity(ia.len());
                for (x, y) in ia.iter().zip(&ib) {
                    let m = crate::transform_interp::interpolate(std::slice::from_ref(x), std::slice::from_ref(y), t)?;
                    if m.len() != 1 {
                        return None;
                    }
                    out.push(m.into_iter().next()?);
                }
                join_items(out, comma)
            }
        }
        _ => {
            let integer = ty == "integer";
            if ca.mult.is_some() {
                let ia = split_items(&a, comma);
                let ib = split_items(&b, comma);
                if ia.len() != ib.len() {
                    return None;
                }
                let mut out = Vec::with_capacity(ia.len());
                for (x, y) in ia.iter().zip(&ib) {
                    out.push(crate::animation::mix_item(x, y, t, integer)?);
                }
                join_items(out, comma)
            } else {
                crate::animation::interpolate(if integer { "z-index" } else { "--registered" }, &a, &b, t)?
            }
        }
    };
    compute_with(Some(ca), &mixed, &crate::values::NO_CTX, Color::BLACK, false, None)
}

/// The value of a registered property a fraction `t` of the way from
/// `from` to `to` (computed values), serialized; `None` if the two cannot
/// be interpolated and the animation is discrete (CSS Properties and
/// Values API 1 §2.6: by the types of the syntax; the universal syntax
/// is discrete).
pub fn interpolate(reg: &Registration, from: &str, to: &str, t: f64) -> Option<String> {
    let a = slop_css::parser::parse_component_values(from);
    let b = slop_css::parser::parse_component_values(to);
    let computed = interpolate_cv(reg, &a, &b, t)?;
    Some(computed.iter().map(crate::syntax::serialize_custom).collect::<String>().trim().to_string())
}

fn add_colors(a: &CV, b: &CV) -> Option<CV> {
    let c1 = match crate::values::parse_color(std::slice::from_ref(a))? {
        crate::values::ColorValue::Color(c) => c,
        crate::values::ColorValue::CurrentColor => return None,
    };
    let c2 = match crate::values::parse_color(std::slice::from_ref(b))? {
        crate::values::ColorValue::Color(c) => c,
        crate::values::ColorValue::CurrentColor => return None,
    };
    let (a1, a2) = (c1.a as f64 / 255.0, c2.a as f64 / 255.0);
    let alpha = (a1 + a2).clamp(0.0, 1.0);
    let sum = if alpha <= 0.0 {
        Color::TRANSPARENT
    } else {
        let ch = |p: u8, q: u8| ((p as f64 * a1 + q as f64 * a2) / alpha).round().clamp(0.0, 255.0) as u8;
        Color { r: ch(c1.r, c2.r), g: ch(c1.g, c2.g), b: ch(c1.b, c2.b), a: (alpha * 255.0).round().clamp(0.0, 255.0) as u8 }
    };
    Some(crate::animation::color_value(sum))
}

/// Combine `value` onto `underlying` for `composite: "add"` / `"accumulate"`
/// or `iterationComposite: "accumulate"` (Web Animations 1 §5.4.4) on a
/// registered custom property. Returns `None` if composition falls back to
/// replace (universal syntax, discrete type, mismatched branches or list lengths).
pub fn compose_cv(reg: &Registration, underlying: &[CV], value: &[CV], accumulate: bool) -> Option<Vec<CV>> {
    if matches!(reg.syntax, Syntax::Universal) {
        return None;
    }
    let mut a = underlying.to_vec();
    let mut b = value.to_vec();
    slop_css::parser::trim_whitespace(&mut a);
    slop_css::parser::trim_whitespace(&mut b);
    let ca = matching(&reg.syntax, &a)??;
    let cb = matching(&reg.syntax, &b)??;
    if ca != cb {
        return None;
    }
    let Kind::Type(ty) = ca.kind else {
        return None;
    };
    if !is_interpolable_type(ty) {
        return None;
    }
    let a = compute_with(Some(ca), &a, &crate::values::NO_CTX, Color::BLACK, false, None)?;
    let b = compute_with(Some(cb), &b, &crate::values::NO_CTX, Color::BLACK, false, None)?;
    let comma = ca.mult == Some('#');
    let composed = match ty {
        "transform-list" => crate::transform_interp::compose(&a, &b, accumulate)?,
        "transform-function" => {
            let ia = split_items(&a, comma);
            let ib = split_items(&b, comma);
            if ia.len() != ib.len() {
                return None;
            }
            let mut out = Vec::with_capacity(ia.len());
            for (x, y) in ia.iter().zip(&ib) {
                let c = crate::transform_interp::compose(std::slice::from_ref(x), std::slice::from_ref(y), true)?;
                if c.len() != 1 {
                    return None;
                }
                out.push(c.into_iter().next()?);
            }
            join_items(out, comma)
        }
        "color" => {
            let ia = split_items(&a, comma);
            let ib = split_items(&b, comma);
            if ia.len() != ib.len() {
                return None;
            }
            let mut out = Vec::with_capacity(ia.len());
            for (x, y) in ia.iter().zip(&ib) {
                out.push(add_colors(x, y)?);
            }
            join_items(out, comma)
        }
        _ => {
            let ia = split_items(&a, comma);
            let ib = split_items(&b, comma);
            if ia.len() != ib.len() {
                return None;
            }
            let mut out = Vec::with_capacity(ia.len());
            for (x, y) in ia.iter().zip(&ib) {
                out.push(crate::animation::compose_add_item(x, y)?);
            }
            join_items(out, comma)
        }
    };
    compute_with(Some(ca), &composed, &crate::values::NO_CTX, Color::BLACK, false, None)
}

/// [`compose_cv`] on values written as text.
pub fn compose(reg: &Registration, underlying: &str, value: &str, mode: &str) -> Option<String> {
    let accumulate = match mode {
        "add" => false,
        "accumulate" => true,
        _ => return None,
    };
    let a = slop_css::parser::parse_component_values(underlying);
    let b = slop_css::parser::parse_component_values(value);
    let computed = compose_cv(reg, &a, &b, accumulate)?;
    Some(computed.iter().map(crate::syntax::serialize_custom).collect::<String>().trim().to_string())
}

/// Make `registry` the one styling on this thread uses until the guard drops.
pub(crate) fn activate(registry: Option<Arc<Registry>>) -> ActiveGuard {
    SEEN.with(|s| *s.borrow_mut() = registry.clone());
    let old = ACTIVE.with(|a| std::mem::replace(&mut *a.borrow_mut(), registry));
    ActiveGuard(old)
}

pub(crate) struct ActiveGuard(Option<Arc<Registry>>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let old = self.0.take();
        ACTIVE.with(|a| *a.borrow_mut() = old);
    }
}

pub(crate) fn active() -> Option<Arc<Registry>> {
    ACTIVE.with(|a| a.borrow().clone())
}

/// What an element's cascade set for one custom property.
pub(crate) enum Set {
    /// A CSS-wide keyword: `initial`, `inherit`, `unset` (or `revert`).
    Wide(String),
    /// A value, after `var()` substitution (empty: invalid at computed-value time).
    Value(Vec<CV>),
}

/// The computed value of a registered property set to `value` (after
/// `var()` substitution; empty if that failed): if it does not match the
/// syntax, the property is unset (CSS Variables 1 §3.1).
pub(crate) fn resolve_value(reg: &Registration, name: &str, value: &[CV], parent: &crate::ComputedStyle, ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>) -> Vec<CV> {
    match computed_or_invalid(reg, value, ctx, current, dark, accent) {
        Some(v) => v,
        // With the universal syntax, the guaranteed-invalid value (§2.4).
        None if reg.syntax == Syntax::Universal => Vec::new(),
        None if reg.inherits => parent.custom.get(name).cloned().or_else(|| reg.initial.clone()).unwrap_or_default(),
        None => reg.initial.clone().unwrap_or_default(),
    }
}

/// The computed value of a registered property set to `value`, `None` if
/// it is invalid at computed-value time. An empty value (one space) is a
/// valid value only with the universal syntax.
pub(crate) fn computed_or_invalid(reg: &Registration, value: &[CV], ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>) -> Option<Vec<CV>> {
    if value.is_empty() {
        return None;
    }
    if solid(value).is_empty() {
        return (reg.syntax == Syntax::Universal).then(|| vec![CV::Token(Token::Whitespace)]);
    }
    compute_in(reg, value, ctx, current, dark, accent).map(|v| if v.is_empty() { vec![CV::Token(Token::Whitespace)] } else { v })
}

/// Apply registrations to an element's custom properties: values that do
/// not match their syntax are unset, non-inherited ones not set here go
/// back to their initial values, and the rest compute (§2.4).
pub(crate) fn apply(style: &mut crate::ComputedStyle, parent: &crate::ComputedStyle, set_here: &[(String, Set)], ctx: &Ctx, current: Color, dark: bool, accent: Option<Color>, registry: &Registry) {
    let mut changes: Vec<(String, Vec<CV>, bool)> = Vec::new();
    for (name, reg) in registry {
        let initial = || reg.initial.clone().unwrap_or_default();
        let inherited = || (parent.custom.get(name).cloned().unwrap_or_else(initial), parent.custom.is_tainted(name));
        let here = set_here.iter().find(|(n, _)| n == name).map(|(_, s)| s);
        let (want, want_tainted) = match here {
            Some(Set::Wide(k)) => match k.as_str() {
                "initial" => (initial(), false),
                "inherit" => inherited(),
                _ if reg.inherits => inherited(),
                _ => (initial(), false),
            },
            Some(Set::Value(value)) => match computed_or_invalid(reg, value, ctx, current, dark, accent) {
                Some(v) => (v, style.custom.is_tainted(name)),
                None if reg.syntax == Syntax::Universal => (Vec::new(), false),
                None if reg.inherits => inherited(),
                None => (initial(), false),
            },
            None if reg.inherits => continue,
            None => (initial(), false),
        };
        if style.custom.get(name) != Some(&want) || style.custom.is_tainted(name) != want_tainted {
            changes.push((name.clone(), want, want_tainted));
        }
    }
    if changes.is_empty() {
        return;
    }
    let mut own = crate::values::CustomProps::child_of(&style.custom);
    for (name, v, tainted) in changes {
        own.insert_tainted(name, v, 0, tainted);
    }
    style.custom = Arc::new(own.finish());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_strings() {
        for ok in ["--foo", "--foo | <color>", "*", " * ", "<length>+ | <percentage>", "\t<color>\n|   foo", "banan\\61", "\\1F914 hmm", "big | bigger | BIGGER", "foo+|bar"] {
            assert!(parse_syntax(ok).is_some(), "{ok}");
        }
        for bad in ["<\\6c ength>", "<Number>", "< length>", "<length> +", "<transform-list>+", "<length>++", "<length> | *", "*|banana", "|banana", "|", "foo bar", "foo+bar", "initial", "<length>|INHERIT", "<integer>|deFAUlt", "banana,nya", "foo § bar"] {
            assert!(parse_syntax(bad).is_none(), "{bad}");
        }
        assert_eq!(parse_syntax("banan\\61"), Some(Syntax::List(vec![Component { kind: Kind::Ident("banana".into()), mult: None }])));
    }

    fn reg(syntax: &str, initial: &str) -> Option<Registration> {
        from_parts(syntax, false, Some(initial), &crate::values::NO_CTX)
    }

    #[test]
    fn initial_values() {
        for (s, v) in [("<length>", "2px"), ("<length>+", "2px 7px calc(8px)"), ("<length>#", "2px, 7px"), ("<integer>", "calc(3.1415)"), ("<color>", "red"), ("<transform-list>", "scale(2) rotate(9deg)"), ("<string>", "'a'"), ("*", "a"), ("<length>", "10vmin"), ("--foo", "--foo"), ("<color>+ | <color>#", "yellow, blue")] {
            assert!(reg(s, v).is_some(), "{s} {v}");
        }
        for (s, v) in [("<length>", "10em"), ("<length>", "10"), ("<percentage>", "0"), ("<integer>", "1.0"), ("<color>#", "yellow blue"), ("*", "var(--foo)"), ("*", "initial"), ("banana", "bAnAnA"), ("<custom-ident>", "default"), ("*", ")"), ("<length>+", "2px,7px")] {
            assert!(reg(s, v).is_none(), "{s} {v}");
        }
    }

    #[test]
    fn computed_values() {
        let ctx = Ctx { font_size: 10.0, ..crate::values::NO_CTX };
        let c = |s: &str, v: &str| {
            let r = reg(s, if s == "<color>" { "red" } else if s.starts_with("<length") { "0px" } else { "0" }).or_else(|| reg(s, "0deg")).or_else(|| reg(s, "0s")).or_else(|| reg(s, "0dpi")).unwrap();
            let out = compute(&r, &slop_css::parser::parse_component_values(v), &ctx, Color { r: 0, g: 0, b: 255, a: 255 }).unwrap();
            out.iter().map(crate::syntax::serialize_custom).collect::<String>()
        };
        assert_eq!(c("<length>", "14em"), "140px");
        assert_eq!(c("<length>#", "4em ,9px"), "40px, 9px");
        assert_eq!(c("<integer>", "calc(2.6 + 3.1)"), "6");
        assert_eq!(c("<color>", "currentcolor"), "rgb(0, 0, 255)");
        assert_eq!(c("<angle>", "400grad"), "360deg");
        assert_eq!(c("<time>", "calc(1000ms + 1s)"), "2s");
        assert_eq!(c("<resolution>", "96dpi"), "1dppx");
        assert_eq!(c("<length-percentage>", "calc(19em - 2%)"), "calc(-2% + 190px)");
        // CSS Values 4 §3.1: negative half-integers round towards +∞.
        assert_eq!(c("<integer>", "calc(-1.5)"), "-1");
        assert_eq!(c("<integer>", "calc(1.5)"), "2");
        assert!(reg("<time>", "0").is_none());
        assert!(reg("<angle>", "0").is_none());
    }

    #[test]
    fn interpolation_types() {
        let len = reg("<length>", "0px").unwrap();
        assert_eq!(interpolate(&len, "10px", "30px", 0.5).as_deref(), Some("20px"));
        let num = reg("<number>", "0").unwrap();
        assert_eq!(interpolate(&num, "1", "5", 0.25).as_deref(), Some("2"));
        let int = reg("<integer>", "0").unwrap();
        assert_eq!(interpolate(&int, "0", "3", 0.5).as_deref(), Some("2"));
        let pct = reg("<percentage>", "0%").unwrap();
        assert_eq!(interpolate(&pct, "10%", "50%", 0.5).as_deref(), Some("30%"));
        let lp = reg("<length-percentage>", "0px").unwrap();
        assert!(interpolate(&lp, "10px", "50%", 0.5).is_some());
        let col = reg("<color>", "black").unwrap();
        assert_eq!(interpolate(&col, "rgb(0, 0, 0)", "rgb(100, 200, 50)", 0.5).as_deref(), Some("rgb(50, 100, 25)"));
        let ang = reg("<angle>", "0deg").unwrap();
        assert_eq!(interpolate(&ang, "0deg", "180deg", 0.5).as_deref(), Some("90deg"));
        let tm = reg("<time>", "0s").unwrap();
        assert_eq!(interpolate(&tm, "0s", "4s", 0.25).as_deref(), Some("1s"));
        let univ = reg("*", "a").unwrap();
        assert_eq!(interpolate(&univ, "a", "b", 0.5), None);
    }
}
