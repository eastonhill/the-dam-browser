//! Typed CSS `attr()` substitution (CSS Values and Units Level 5 §7.2).

use slop_css::parser::{ComponentValue as CV, parse_component_values, trim_whitespace, valid_declaration_value};
use slop_css::tokenizer::Token;

/// Data types permitted inside `attr(<name> type(<syntax>))` (CSS Values 5 §7.2).
/// Note: `<url>` is explicitly forbidden for security (§7.2.2).
const ATTR_TYPES: [&str; 16] = [
    "angle",
    "color",
    "custom-ident",
    "frequency",
    "ident",
    "image",
    "integer",
    "length",
    "length-percentage",
    "number",
    "percentage",
    "resolution",
    "string",
    "time",
    "transform-function",
    "transform-list",
];

/// Known CSS dimension units for `<attr-unit>` (CSS Values 5 §7.2).
fn is_css_unit(u: &str) -> bool {
    matches!(
        u.to_ascii_lowercase().as_str(),
        "em" | "ex"
            | "cap"
            | "ch"
            | "ic"
            | "rem"
            | "rex"
            | "rcap"
            | "rch"
            | "ric"
            | "lh"
            | "rlh"
            | "vw"
            | "vh"
            | "vi"
            | "vb"
            | "vmin"
            | "vmax"
            | "svw"
            | "svh"
            | "svi"
            | "svb"
            | "svmin"
            | "svmax"
            | "lvw"
            | "lvh"
            | "lvi"
            | "lvb"
            | "lvmin"
            | "lvmax"
            | "dvw"
            | "dvh"
            | "dvi"
            | "dvb"
            | "dvmin"
            | "dvmax"
            | "cqw"
            | "cqh"
            | "cqi"
            | "cqb"
            | "cqmin"
            | "cqmax"
            | "px"
            | "cm"
            | "mm"
            | "q"
            | "in"
            | "pt"
            | "pc"
            | "deg"
            | "grad"
            | "rad"
            | "turn"
            | "s"
            | "ms"
            | "hz"
            | "khz"
            | "dpi"
            | "dpcm"
            | "dppx"
            | "x"
            | "fr"
    )
}

/// Whether `values` contains any `attr(...)` function call.
pub fn contains_attr(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values } => name.eq_ignore_ascii_case("attr") || contains_attr(values),
        CV::Block { values, .. } => contains_attr(values),
        _ => false,
    })
}

/// Call `f` with every attribute name referenced by `attr(...)` in `values`
/// (including fallbacks), lower-cased for invalidation tracking.
pub fn for_each_attr(values: &[CV], f: &mut dyn FnMut(&str)) {
    for v in values {
        match v {
            CV::Function { name, values: args } if name.eq_ignore_ascii_case("attr") => {
                if let Some(attr_name) = extract_attr_name(args) {
                    f(&attr_name);
                }
                for_each_attr(args, f);
            }
            CV::Function { values, .. } | CV::Block { values, .. } => for_each_attr(values, f),
            _ => {}
        }
    }
}

/// Extract the `<attr-name>` from `attr(...)` arguments, if syntactically present.
fn extract_attr_name(args: &[CV]) -> Option<String> {
    let head = args.split(|a| *a == CV::Token(Token::Comma)).next()?;
    let items: Vec<&CV> = head.iter().filter(|v| !v.is_whitespace()).collect();
    match items.as_slice() {
        [CV::Token(Token::Ident(_)) | CV::Token(Token::Delim('*')), CV::Token(Token::Delim('|')), CV::Token(Token::Ident(n)), ..] => Some(n.clone()),
        [CV::Token(Token::Delim('|')), CV::Token(Token::Ident(n)), ..] => Some(n.clone()),
        [CV::Token(Token::Ident(n)), ..] => Some(n.clone()),
        _ => None,
    }
}

/// Whether a function name is a URL-fetching image/resource function where
/// `attr()`-tainted values are disallowed (CSS Values 5 §7.2.2).
pub fn is_url_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "url" | "src" | "image" | "image-set" | "-webkit-image-set"
    )
}

/// Whether `values` contains any URL token or URL-fetching function.
pub fn contains_url_value(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Token(Token::Url(_)) => true,
        CV::Function { name, values } => is_url_function(name) || contains_url_value(values),
        CV::Block { values, .. } => contains_url_value(values),
        _ => false,
    })
}

/// Mutable state threaded through `var()` + `attr()` substitution for cycle
/// detection and `attr()`-tainting (CSS Values 5 §7.2.2).
#[derive(Default)]
pub struct SubState {
    /// Active attribute names currently being substituted (non-raw-string).
    pub attr_stack: Vec<String>,
    /// When an attr-only cycle hits `attr_stack[k]`, unwind without taking
    /// inner fallbacks until returning to depth `k`, where the outer `attr()`
    /// takes its own fallback.
    pub attr_cycle_target: Option<usize>,
    /// True if any substituted token originated from `attr()` or a tainted
    /// custom property.
    pub tainted: bool,
    /// True if a tainted value appeared inside or produced a URL function/token.
    pub url_tainted: bool,
    /// True when currently substituting inside a URL-fetching function (`url()`, `src()`, `image()`, `image-set()`).
    pub in_url_fn: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum AttrSyntaxComponent {
    Type(&'static str, Option<char>),
    Ident(String, Option<char>),
}

#[derive(Debug, Clone, PartialEq)]
enum AttrSyntax {
    Universal,
    List(Vec<AttrSyntaxComponent>),
}

#[derive(Debug, Clone, PartialEq)]
enum AttrType {
    /// `<attr-type>` omitted: raw string, default fallback is `""` when missing.
    RawStringDefault,
    /// Explicit `raw-string`: raw string, no default fallback when missing.
    RawString,
    /// Explicit `number`: single CSS `<number>` token.
    Number,
    /// Explicit `%`: single CSS `<number>` -> `<percentage>`.
    Percent,
    /// Known CSS dimension unit: single CSS `<number>` -> `<dimension>`.
    Unit(String),
    /// Unknown `<ident>` unit (e.g. `xx`, `string`): fails attribute cast and uses fallback.
    UnknownUnit,
    /// `type(<syntax>)`.
    Type(AttrSyntax),
}

struct ParsedAttr<'a> {
    name: String,
    null_ns_only: bool,
    ty: AttrType,
    fallback: Option<&'a [CV]>,
}

/// Parse `<syntax>` inside `type(...)` directly from the CSS token list
/// (preserving token adjacency so `< string>`, `<number> +`, etc. are rejected).
fn parse_type_syntax(values: &[CV]) -> Option<AttrSyntax> {
    // Reject any nested blocks, functions, or stray commas/semicolons/bangs.
    let trimmed: &[CV] = {
        let s = values.iter().position(|v| !v.is_whitespace())?;
        let e = values.iter().rposition(|v| !v.is_whitespace())?;
        &values[s..=e]
    };
    if trimmed.len() == 1 && matches!(trimmed[0], CV::Token(Token::Delim('*'))) {
        return Some(AttrSyntax::Universal);
    }
    let mut components = Vec::new();
    let mut i = 0;
    loop {
        while i < trimmed.len() && trimmed[i].is_whitespace() {
            i += 1;
        }
        if i >= trimmed.len() {
            return None;
        }
        let comp = if matches!(trimmed[i], CV::Token(Token::Delim('<'))) {
            // Must be strictly `<` `Ident` `>` with NO whitespace inside!
            let Some(CV::Token(Token::Ident(tname))) = trimmed.get(i + 1) else {
                return None;
            };
            if !matches!(trimmed.get(i + 2), Some(CV::Token(Token::Delim('>')))) {
                return None;
            }
            i += 3;
            // `<url>` is explicitly forbidden in `attr()` for security (CSS Values 5 §7.2.2).
            let ty = *ATTR_TYPES.iter().find(|&&t| t == tname.as_str())?;
            let mult = match trimmed.get(i) {
                Some(CV::Token(Token::Delim('+'))) => {
                    if ty == "transform-list" {
                        return None;
                    }
                    i += 1;
                    Some('+')
                }
                Some(CV::Token(Token::Delim('#'))) => {
                    if ty == "transform-list" {
                        return None;
                    }
                    i += 1;
                    Some('#')
                }
                _ => None,
            };
            AttrSyntaxComponent::Type(ty, mult)
        } else if let CV::Token(Token::Ident(id)) = &trimmed[i] {
            if crate::syntax::is_wide_keyword(id) || id.eq_ignore_ascii_case("default") {
                return None;
            }
            let id_str = id.clone();
            i += 1;
            let mult = match trimmed.get(i) {
                Some(CV::Token(Token::Delim('+'))) => {
                    i += 1;
                    Some('+')
                }
                Some(CV::Token(Token::Delim('#'))) => {
                    i += 1;
                    Some('#')
                }
                _ => None,
            };
            AttrSyntaxComponent::Ident(id_str, mult)
        } else {
            return None;
        };
        components.push(comp);
        while i < trimmed.len() && trimmed[i].is_whitespace() {
            i += 1;
        }
        if i >= trimmed.len() {
            return Some(AttrSyntax::List(components));
        }
        if matches!(trimmed[i], CV::Token(Token::Delim('|'))) {
            i += 1;
        } else {
            return None;
        }
    }
}

fn parse_attr_head<'a>(head: &[CV], fallback: Option<&'a [CV]>) -> Option<ParsedAttr<'a>> {
    // A substituted head must not introduce a top-level comma.
    if head.iter().any(|v| *v == CV::Token(Token::Comma)) {
        return None;
    }
    let items: Vec<&CV> = head.iter().filter(|v| !v.is_whitespace()).collect();
    if items.is_empty() {
        return None;
    }

    // Parse `<attr-name>`: `[ <ident>? '|' ]? <ident>`
    let (name, null_ns_only, rest) = match items.as_slice() {
        [CV::Token(Token::Delim('|')), CV::Token(Token::Ident(n)), rest @ ..] => (n.clone(), true, rest),
        [CV::Token(Token::Ident(n)), rest @ ..] => {
            // Check if followed by `|` (namespace prefix; not supported without @namespace).
            if matches!(rest.first(), Some(CV::Token(Token::Delim('|')))) {
                return None;
            }
            (n.clone(), true, rest)
        }
        _ => return None,
    };

    let ty = match rest {
        [] => AttrType::RawStringDefault,
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("raw-string") => AttrType::RawString,
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("number") => AttrType::Number,
        [CV::Token(Token::Delim('%'))] => AttrType::Percent,
        [CV::Token(Token::Ident(u))] if is_css_unit(u) => AttrType::Unit(u.to_ascii_lowercase()),
        [CV::Function { name: fn_name, values }] if fn_name.eq_ignore_ascii_case("type") => {
            match parse_type_syntax(values) {
                Some(s) => AttrType::Type(s),
                None => AttrType::UnknownUnit,
            }
        }
        // Any other unrecognized `<attr-type>` (unknown unit, invalid grammar) fails the cast and uses fallback.
        _ => AttrType::UnknownUnit,
    };

    Some(ParsedAttr { name, null_ns_only, ty, fallback })
}

/// Strictly parse a CSS `<number>` token (optional surrounding whitespace only;
/// no `calc()`, no `var()`, no units).
fn parse_strict_number(raw: &str) -> Option<(f32, bool)> {
    let toks = parse_component_values(raw);
    let items: Vec<&CV> = toks.iter().filter(|v| !v.is_whitespace()).collect();
    match items.as_slice() {
        [CV::Token(Token::Number(n, is_int))] if n.is_finite() => Some((*n, *is_int)),
        _ => None,
    }
}

/// Lowercase CSS dimension units inside a token tree (`3EM` -> `3em`).
fn normalize_units(values: &mut [CV]) {
    for v in values {
        match v {
            CV::Token(Token::Dimension(_, u)) => {
                if u.bytes().any(|b| b.is_ascii_uppercase()) {
                    *u = u.to_ascii_lowercase();
                }
            }
            CV::Function { values, .. } | CV::Block { values, .. } => normalize_units(values),
            _ => {}
        }
    }
}

fn matches_component(comp: &AttrSyntaxComponent, value: &[CV]) -> bool {
    let items: Vec<&CV> = value.iter().filter(|v| !v.is_whitespace()).collect();
    if items.is_empty() {
        return false;
    }
    match comp {
        AttrSyntaxComponent::Ident(name, mult) => {
            let is = |v: &CV| matches!(v, CV::Token(Token::Ident(i)) if i == name);
            match mult {
                None => items.len() == 1 && is(items[0]),
                Some('+') => items.iter().all(|v| is(v)),
                _ => {
                    items.len() % 2 == 1
                        && items.iter().enumerate().all(|(k, v)| {
                            if k % 2 == 0 { is(v) } else { **v == CV::Token(Token::Comma) }
                        })
                }
            }
        }
        AttrSyntaxComponent::Type(ty, mult) => {
            // CSS Values 5: `<angle>` does not allow unitless 0; `<custom-ident>` rejects CSS-wide keywords and `default`.
            if *ty == "angle" && items.iter().any(|v| matches!(v, CV::Token(Token::Number(..)))) {
                return false;
            }
            if *ty == "custom-ident" {
                for &v in &items {
                    if *v == CV::Token(Token::Comma) && *mult == Some('#') {
                        continue;
                    }
                    match v {
                        CV::Token(Token::Ident(id))
                            if !crate::syntax::is_wide_keyword(id) && !id.eq_ignore_ascii_case("default") => {}
                        _ => return false,
                    }
                }
                return match mult {
                    None => items.len() == 1,
                    Some('+') => true,
                    _ => {
                        items.len() % 2 == 1
                            && items.iter().enumerate().all(|(k, v)| {
                                if k % 2 == 0 {
                                    matches!(v, CV::Token(Token::Ident(_)))
                                } else {
                                    **v == CV::Token(Token::Comma)
                                }
                            })
                    }
                };
            }
            if *ty == "ident" {
                let is_id = |v: &CV| matches!(v, CV::Token(Token::Ident(_)));
                return match mult {
                    None => items.len() == 1 && is_id(items[0]),
                    Some('+') => items.iter().all(|v| is_id(v)),
                    _ => {
                        items.len() % 2 == 1
                            && items.iter().enumerate().all(|(k, v)| {
                                if k % 2 == 0 { is_id(v) } else { **v == CV::Token(Token::Comma) }
                            })
                    }
                };
            }
            if *ty == "frequency" {
                let is_freq = |v: &CV| match v {
                    CV::Token(Token::Dimension(_, u)) => {
                        u.eq_ignore_ascii_case("hz") || u.eq_ignore_ascii_case("khz")
                    }
                    _ => false,
                };
                return match mult {
                    None => items.len() == 1 && is_freq(items[0]),
                    Some('+') => items.iter().all(|v| is_freq(v)),
                    _ => {
                        items.len() % 2 == 1
                            && items.iter().enumerate().all(|(k, v)| {
                                if k % 2 == 0 { is_freq(v) } else { **v == CV::Token(Token::Comma) }
                            })
                    }
                };
            }
            let inner = if *ty == "transform-list" {
                "transform-function>+".to_string()
            } else {
                format!("{ty}>")
            };
            let grammar = match mult {
                None => format!("<{inner}"),
                Some(m) => format!("<{inner}{m}"),
            };
            crate::syntax::matches_grammar(&grammar, value)
        }
    }
}

fn matches_attr_syntax(syntax: &AttrSyntax, value: &[CV]) -> bool {
    match syntax {
        AttrSyntax::Universal => true,
        AttrSyntax::List(list) => list.iter().any(|c| matches_component(c, value)),
    }
}

/// Outcome of substituting one `attr(...)` call.
pub enum AttrOutcome {
    Ok(Vec<CV>),
    Failed,
    AttrCycle,
    PropCycle,
}

/// Evaluate `attr(args...)` using `lookup` for element attributes and `sub` to
/// recursively substitute `var()` and `attr()` inside typed values / fallbacks.
pub fn eval_attr<'a, L, S>(
    args: &[CV],
    lookup: &L,
    sub: &mut S,
    state: &mut SubState,
) -> AttrOutcome
where
    L: Fn(&str, bool) -> Option<&'a str>,
    S: FnMut(&[CV], &mut SubState) -> AttrOutcome,
{
    let mut parts = args.splitn(2, |a| *a == CV::Token(Token::Comma));
    let head_raw = parts.next().unwrap_or(&[]);
    let fallback = parts.next();

    let head_owned: Option<Vec<CV>> = if crate::values::contains_var_or_attr(head_raw) {
        match sub(head_raw, state) {
            AttrOutcome::Ok(v) => Some(v),
            other => return other,
        }
    } else {
        None
    };
    let head = head_owned.as_deref().unwrap_or(head_raw);

    let Some(parsed) = parse_attr_head(head, fallback) else {
        return AttrOutcome::Failed;
    };

    let use_fallback = |state: &mut SubState, sub: &mut S| -> AttrOutcome {
        let Some(fb) = parsed.fallback else {
            return AttrOutcome::Failed;
        };
        let fb_unwrapped = {
            let non_ws: Vec<&CV> = fb.iter().filter(|x| !x.is_whitespace()).collect();
            if let [CV::Block { open: '{', values: inner }] = non_ws.as_slice() {
                inner.as_slice()
            } else {
                fb
            }
        };
        if fb_unwrapped.is_empty() {
            return AttrOutcome::Ok(Vec::new());
        }
        sub(fb_unwrapped, state)
    };

    let raw_opt = lookup(&parsed.name, parsed.null_ns_only);
    let Some(raw_val) = raw_opt else {
        if parsed.fallback.is_some() {
            return use_fallback(state, sub);
        }
        if matches!(parsed.ty, AttrType::RawStringDefault) {
            state.tainted = true;
            if state.in_url_fn {
                state.url_tainted = true;
            }
            return AttrOutcome::Ok(vec![CV::Token(Token::Str(String::new()))]);
        }
        return AttrOutcome::Failed;
    };

    match parsed.ty {
        AttrType::RawStringDefault | AttrType::RawString => {
            let key = parsed.name.to_ascii_lowercase();
            if let Some(pos) = state.attr_stack.iter().position(|n| n == &key) {
                state.attr_cycle_target = Some(state.attr_cycle_target.map_or(pos, |p| p.min(pos)));
                return AttrOutcome::AttrCycle;
            }
            state.tainted = true;
            if state.in_url_fn {
                state.url_tainted = true;
            }
            AttrOutcome::Ok(vec![CV::Token(Token::Str(raw_val.to_string()))])
        }
        AttrType::Number => {
            if let Some((n, is_int)) = parse_strict_number(raw_val) {
                state.tainted = true;
                if state.in_url_fn {
                    state.url_tainted = true;
                }
                AttrOutcome::Ok(vec![CV::Token(Token::Number(n, is_int))])
            } else {
                use_fallback(state, sub)
            }
        }
        AttrType::Percent => {
            if let Some((n, _)) = parse_strict_number(raw_val) {
                state.tainted = true;
                if state.in_url_fn {
                    state.url_tainted = true;
                }
                AttrOutcome::Ok(vec![CV::Token(Token::Percentage(n))])
            } else {
                use_fallback(state, sub)
            }
        }
        AttrType::Unit(u) => {
            if let Some((n, _)) = parse_strict_number(raw_val) {
                state.tainted = true;
                if state.in_url_fn {
                    state.url_tainted = true;
                }
                AttrOutcome::Ok(vec![CV::Token(Token::Dimension(n, u))])
            } else {
                use_fallback(state, sub)
            }
        }
        AttrType::UnknownUnit => use_fallback(state, sub),
        AttrType::Type(syntax) => {
            let key = parsed.name.to_ascii_lowercase();
            if let Some(pos) = state.attr_stack.iter().position(|n| n == &key) {
                state.attr_cycle_target = Some(state.attr_cycle_target.map_or(pos, |p| p.min(pos)));
                return AttrOutcome::AttrCycle;
            }
            let my_depth = state.attr_stack.len();
            state.attr_stack.push(key);

            let tokens = parse_component_values(raw_val);
            let sane = !tokens.is_empty() && valid_declaration_value(&tokens, false);
            let res = if sane { sub(&tokens, state) } else { AttrOutcome::Failed };

            state.attr_stack.pop();

            match res {
                AttrOutcome::PropCycle => AttrOutcome::PropCycle,
                AttrOutcome::AttrCycle => {
                    if let Some(target) = state.attr_cycle_target {
                        if target < my_depth {
                            return AttrOutcome::AttrCycle;
                        }
                        state.attr_cycle_target = None;
                    }
                    use_fallback(state, sub)
                }
                AttrOutcome::Failed => use_fallback(state, sub),
                AttrOutcome::Ok(mut subbed) => {
                    trim_whitespace(&mut subbed);
                    if syntax != AttrSyntax::Universal {
                        normalize_units(&mut subbed);
                    }
                    if matches_attr_syntax(&syntax, &subbed) {
                        state.tainted = true;
                        if state.in_url_fn || contains_url_value(&subbed) {
                            state.url_tainted = true;
                        }
                        AttrOutcome::Ok(subbed)
                    } else {
                        use_fallback(state, sub)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::values::{CustomProps, substitute_vars_and_attr};
    use slop_css::ComponentValue as CV;
    use std::collections::HashMap;

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    #[test]
    fn typed_attr_var_head_and_brace_fallback() {
        let mut map = HashMap::new();
        map.insert("--x".to_string(), vals("data-foo type(<number>)"));
        map.insert("--bad".to_string(), vals("data-foo type(<number>), 10"));
        let custom = CustomProps::new(map);
        let attrs = |name: &str, _: bool| match name {
            "data-foo" => Some("42"),
            _ => None,
        };
        let (sub, _) = substitute_vars_and_attr(&vals("attr(var(--x))"), &custom, &attrs, 0).unwrap();
        assert_eq!(sub, vals("42"));
        assert!(substitute_vars_and_attr(&vals("attr(var(--bad))"), &custom, &attrs, 0).is_none());
        let (fb, _) = substitute_vars_and_attr(&vals("attr(data-missing type(<color>), { rgb(1, 2, 3) })"), &custom, &attrs, 0).unwrap();
        assert_eq!(fb, vals("rgb(1, 2, 3)"));
        let (inv_fb, _) = substitute_vars_and_attr(&vals("attr(data-foo &, 30)"), &custom, &attrs, 0).unwrap();
        assert_eq!(inv_fb, vals("30"));
    }
}
