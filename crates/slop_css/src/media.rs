//! Media queries (Media Queries Level 4, the parts pages actually use).

use crate::parser::ComponentValue;
use crate::tokenizer::Token;
use std::sync::atomic::{AtomicBool, Ordering};

static PREFERS_DARK: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// `device-width` and `device-height`: the output device's size
    /// (Media Queries 4, appendix A), the same for a page and its frames.
    /// Set by the page's script host on its thread; without it, the
    /// viewport's size is used.
    static DEVICE_SIZE: std::cell::Cell<Option<(f32, f32)>> = const { std::cell::Cell::new(None) };
}

/// Set the device size `device-width`/`-height` answer with on this thread.
pub fn set_device_size(size: Option<(f32, f32)>) {
    DEVICE_SIZE.with(|d| d.set(size));
}

fn device(env: &MediaEnv) -> (f32, f32) {
    DEVICE_SIZE.with(|d| d.get()).unwrap_or((env.width, env.height))
}
static PREFERS_REDUCED_MOTION: AtomicBool = AtomicBool::new(false);
static SCRIPTING: AtomicBool = AtomicBool::new(true);

/// Set whether `prefers-reduced-motion: reduce` matches: the user asked the
/// system for less motion (Media Queries 5, `prefers-reduced-motion`).
pub fn set_prefers_reduced_motion(reduce: bool) {
    PREFERS_REDUCED_MOTION.store(reduce, Ordering::Relaxed);
}

/// Set whether scripts run, for `scripting` (Media Queries 5, `scripting`:
/// `enabled` when scripting is on, `none` when it is off).
pub fn set_scripting(enabled: bool) {
    SCRIPTING.store(enabled, Ordering::Relaxed);
}

/// Set whether `prefers-color-scheme: dark` matches.
pub fn set_prefers_dark(dark: bool) {
    PREFERS_DARK.store(dark, Ordering::Relaxed);
}

/// Whether `prefers-color-scheme: dark` currently matches.
pub fn prefers_dark() -> bool {
    PREFERS_DARK.load(Ordering::Relaxed)
}

/// What the page is being displayed on.
#[derive(Debug, Clone, Copy)]
pub struct MediaEnv {
    /// Viewport size in CSS pixels.
    pub width: f32,
    pub height: f32,
    pub device_pixel_ratio: f32,
}

/// Does a media query list match? An empty list always matches.
pub fn evaluate(query: &[ComponentValue], env: &MediaEnv) -> bool {
    let meaningful = query.iter().any(|v| !v.is_whitespace());
    if !meaningful {
        return true;
    }
    query
        .split(|v| *v == ComponentValue::Token(Token::Comma))
        .any(|q| evaluate_one(q, env).ok().flatten().unwrap_or(false))
}

/// Does one media query parse? One that does not is `not all` in its list
/// (Media Queries 4, 3.2), which is how CSSOM's `mediaText` shows it. An
/// unknown feature parses (it is `<general-enclosed>`).
pub fn query_parses(text: &str) -> bool {
    let values = crate::parser::parse_component_values(text);
    if values.iter().any(|v| *v == ComponentValue::Token(Token::Comma)) {
        return false;
    }
    evaluate_one(&values, &MediaEnv { width: 0.0, height: 0.0, device_pixel_ratio: 1.0 }).is_ok()
}

/// Parse a `media` attribute (on `<link>` or `<style>`).
pub fn evaluate_text(text: &str, env: &MediaEnv) -> bool {
    // The text alone as component values: a block left open at the end is
    // closed there (CSS Syntax 3), so `(orientation` is `(orientation)`.
    // (Wrapped in `@media ... {}`, the open block swallowed the braces.)
    evaluate(&crate::parser::parse_component_values(text), env)
}

/// Media Queries 4, 3.2: a condition is true, false or unknown (`None`);
/// `and`, `or` and `not` combine them by Kleene's three-valued logic, and an
/// unknown query does not match.
type Tri = Option<bool>;

/// One query of a list; `Err` when it does not parse (it is then `not all`).
/// `[not | only]? <media-type> [and <media-condition-without-or>]? | <media-condition>`.
fn evaluate_one(q: &[ComponentValue], env: &MediaEnv) -> Result<Tri, ()> {
    let items: Vec<&ComponentValue> = q.iter().filter(|v| !v.is_whitespace()).collect();
    let keyword = |i: usize, w: &str| items.get(i).and_then(|v| v.ident()).is_some_and(|x| x.eq_ignore_ascii_case(w));
    // A media type is any identifier but these.
    let media_type = |i: usize| {
        items.get(i).and_then(|v| v.ident()).filter(|t| !matches!(t.to_ascii_lowercase().as_str(), "not" | "and" | "or" | "only" | "layer"))
    };
    let mut i = 0;
    let mut negate = false;
    if (keyword(0, "not") || keyword(0, "only")) && media_type(1).is_some() {
        negate = keyword(0, "not");
        i = 1;
    }
    if let Some(t) = media_type(i) {
        let mut result: Tri = Some(matches!(t.to_ascii_lowercase().as_str(), "all" | "screen"));
        i += 1;
        if i < items.len() {
            if !keyword(i, "and") {
                return Err(());
            }
            result = kleene_and(result, condition(&items[i + 1..], env, false)?);
        }
        return Ok(result.map(|r| r != negate));
    }
    condition(&items, env, true)
}

fn kleene_and(a: Tri, b: Tri) -> Tri {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn kleene_or(a: Tri, b: Tri) -> Tri {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// `<media-condition>`: `not (a)`, `(a) [and (b)]*` or `(a) [or (b)]*`
/// (no `or` after a media type). Mixing `and` and `or` needs parentheses.
fn condition(items: &[&ComponentValue], env: &MediaEnv, allow_or: bool) -> Result<Tri, ()> {
    let keyword = |v: &ComponentValue, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    if keyword(items.first().ok_or(())?, "not") {
        return match items {
            [_, v] => Ok(in_parens(v, env)?.map(|b| !b)),
            _ => Err(()),
        };
    }
    let mut result = in_parens(items[0], env)?;
    let mut op = None;
    for pair in items[1..].chunks(2) {
        let [word, operand] = pair else { return Err(()) };
        let and = if keyword(word, "and") {
            true
        } else if keyword(word, "or") && allow_or {
            false
        } else {
            return Err(());
        };
        if op.is_some_and(|o| o != and) {
            return Err(());
        }
        op = Some(and);
        let v = in_parens(operand, env)?;
        result = if and { kleene_and(result, v) } else { kleene_or(result, v) };
    }
    Ok(result)
}

/// `( ... )`, or a function (`<general-enclosed>`, unknown); anything else
/// does not parse.
fn in_parens(v: &ComponentValue, env: &MediaEnv) -> Result<Tri, ()> {
    match v {
        ComponentValue::Block { open: '(', values } => Ok(evaluate_condition(values, env)),
        ComponentValue::Function { .. } => Ok(None),
        _ => Err(()),
    }
}

/// The inside of `( ... )`: a nested condition, a feature, or a range.
fn evaluate_condition(values: &[ComponentValue], env: &MediaEnv) -> Option<bool> {
    let items: Vec<&ComponentValue> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let starts_not = items.first().is_some_and(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("not")));
    // A condition can start with `not`, a parenthesized part or a function
    // (`<general-enclosed>`: `unknown(width) and (height)`).
    if starts_not || matches!(items.first(), Some(ComponentValue::Block { open: '(', .. } | ComponentValue::Function { .. })) {
        // A condition that does not parse is `<general-enclosed>`: unknown.
        return condition(&items, env, true).ok().flatten();
    }
    // Plain feature or "name: value".
    if let Some(name) = items.first().and_then(|v| v.ident()) {
        let name = name.to_ascii_lowercase();
        match items.get(1) {
            None => return boolean_feature(&name, env),
            Some(ComponentValue::Token(Token::Colon)) => return feature(&name, &items[2..], env),
            _ => {}
        }
    }
    // `<=` and `>=` are one operator: `width > = 0px` is not a range
    // (Media Queries 4, 2.4.3), so the expression is unknown.
    let split_op = values.windows(3).any(|w| {
        matches!(w[0], ComponentValue::Token(Token::Delim('<' | '>'))) && w[1].is_whitespace() && matches!(w[2], ComponentValue::Token(Token::Delim('=')))
    });
    if split_op {
        return None;
    }
    range(&items, env)
}

/// A feature in boolean context, `(hover)`: true unless its value is zero
/// or `none` (or another "off" keyword). `min-`/`max-` forms are invalid here.
fn boolean_feature(name: &str, env: &MediaEnv) -> Option<bool> {
    match name {
        "width" | "inline-size" => Some(env.width > 0.0),
        "height" | "block-size" => Some(env.height > 0.0),
        "device-width" => Some(device(env).0 > 0.0),
        "device-height" => Some(device(env).1 > 0.0),
        "prefers-reduced-motion" => Some(PREFERS_REDUCED_MOTION.load(Ordering::Relaxed)),
        "scripting" => Some(SCRIPTING.load(Ordering::Relaxed)),
        // Not a television: no scan process.
        "scan" => Some(false),
        "aspect-ratio" | "device-aspect-ratio" | "resolution" | "orientation" | "color" | "hover" | "any-hover" | "pointer"
        | "any-pointer" | "prefers-color-scheme" | "display-mode" | "color-gamut" | "dynamic-range"
        | "video-dynamic-range" | "update" | "overflow-block" | "overflow-inline" => Some(true),
        "monochrome" | "color-index" | "grid" | "forced-colors" | "inverted-colors" | "prefers-contrast"
        | "prefers-reduced-transparency" | "prefers-reduced-data" => Some(false),
        _ => None,
    }
}

/// A length in px (or a resolution in dppx, or a plain number), with
/// viewport units and math functions (`calc(40em + 2px)`).
fn length_px(v: &ComponentValue, env: &MediaEnv) -> Option<f32> {
    match v {
        ComponentValue::Token(Token::Dimension(n, unit)) => match unit.to_ascii_lowercase().as_str() {
            "px" => Some(*n),
            // Relative units use the initial font size.
            "em" | "rem" => Some(n * 16.0),
            "ex" | "ch" => Some(n * 8.0),
            "pt" => Some(n * 96.0 / 72.0),
            "pc" => Some(n * 16.0),
            "cm" => Some(n * 96.0 / 2.54),
            "mm" => Some(n * 96.0 / 25.4),
            "q" => Some(n * 96.0 / 101.6),
            "in" => Some(n * 96.0),
            "vw" | "svw" | "lvw" | "dvw" | "vi" => Some(n * env.width / 100.0),
            "vh" | "svh" | "lvh" | "dvh" | "vb" => Some(n * env.height / 100.0),
            "vmin" => Some(n * env.width.min(env.height) / 100.0),
            "vmax" => Some(n * env.width.max(env.height) / 100.0),
            "dppx" | "x" => Some(*n),
            "dpi" => Some(n / 96.0),
            "dpcm" => Some(n * 2.54 / 96.0),
            _ => None,
        },
        ComponentValue::Token(Token::Number(n, _)) => Some(*n),
        ComponentValue::Block { open: '(', values } => calc_sum(values, env),
        ComponentValue::Function { name, values } => {
            let args = || -> Option<Vec<f32>> { values.split(|v| *v == ComponentValue::Token(Token::Comma)).map(|a| calc_sum(a, env)).collect() };
            match name.to_ascii_lowercase().as_str() {
                "calc" => calc_sum(values, env),
                "min" => args()?.into_iter().reduce(f32::min),
                "max" => args()?.into_iter().reduce(f32::max),
                "clamp" => match args()?.as_slice() {
                    [lo, v, hi] => Some(v.min(*hi).max(*lo)),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// `a + b * c ...` inside calc(), everything already in px.
fn calc_sum(values: &[ComponentValue], env: &MediaEnv) -> Option<f32> {
    let items: Vec<&ComponentValue> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let mut i = 0;
    let product = |i: &mut usize| -> Option<f32> {
        let mut acc = length_px(items.get(*i)?, env)?;
        *i += 1;
        while let Some(ComponentValue::Token(Token::Delim(op @ ('*' | '/')))) = items.get(*i) {
            let rhs = length_px(items.get(*i + 1)?, env)?;
            acc = if *op == '*' { acc * rhs } else { acc / rhs };
            *i += 2;
        }
        Some(acc)
    };
    let mut acc = product(&mut i)?;
    while let Some(ComponentValue::Token(Token::Delim(op @ ('+' | '-')))) = items.get(i) {
        let sign = if *op == '+' { 1.0 } else { -1.0 };
        i += 1;
        acc += sign * product(&mut i)?;
    }
    (i == items.len()).then_some(acc)
}

/// A whole feature value: a length or number, or a ratio `16/9`.
fn media_value(items: &[&ComponentValue], env: &MediaEnv) -> Option<f32> {
    match items {
        [v] => length_px(v, env),
        [a, ComponentValue::Token(Token::Delim('/')), b] => {
            let (a, b) = (length_px(a, env)?, length_px(b, env)?);
            (b != 0.0).then(|| a / b)
        }
        _ => None,
    }
}

fn feature(name: &str, value: &[&ComponentValue], env: &MediaEnv) -> Option<bool> {
    let word = value.first().and_then(|v| v.ident()).map(str::to_ascii_lowercase);
    let px = media_value(value, env);
    let (prefix, base) = match name.strip_prefix("min-") {
        Some(b) => ("min", b),
        None => match name.strip_prefix("max-") {
            Some(b) => ("max", b),
            None => ("", name),
        },
    };
    let compare = |actual: f32, tolerance: f32| -> Option<bool> {
        let want = px?;
        Some(match prefix {
            "min" => actual >= want - tolerance * 0.01,
            "max" => actual <= want + tolerance * 0.01,
            _ => (actual - want).abs() < tolerance,
        })
    };
    let w = word.as_deref();
    // A discrete feature takes one keyword from its list (Media Queries 5);
    // anything else (another word, a second token) makes the feature
    // unknown, not false.
    if let Some(allowed) = keywords(base) {
        let single = value.iter().filter(|v| !v.is_whitespace()).count() == 1;
        if !prefix.is_empty() || !single || !w.is_some_and(|w| allowed.contains(&w)) {
            return None;
        }
    }
    // Values a feature does not take make it unknown (Media Queries 4,
    // section 4 and 2.4): `color`, `color-index`, `monochrome` and `grid`
    // take an <integer> (not `1.0` or `1/1`), `grid` only 0 or
    // 1 and no `min-`/`max-`, `resolution` no negative value.
    let number = |v: &ComponentValue| match v {
        ComponentValue::Token(Token::Number(n, integer)) => Some((*n, *integer)),
        _ => None,
    };
    if matches!(base, "color" | "color-index" | "monochrome" | "grid") && !value.is_empty() {
        match value {
            // A negative integer is known, and false (`max-color: -10`).
            [v] if number(v).is_some_and(|(_, integer)| integer) => {}
            _ => return None,
        }
    }
    if base == "grid" && (!prefix.is_empty() || px.is_some_and(|v| v != 0.0 && v != 1.0)) {
        return None;
    }
    if base == "resolution" && px.is_some_and(|v| v < 0.0) {
        return None;
    }
    // A <ratio>: one or two non-negative numbers. `1/0` and `0/0` are
    // degenerate but known; compared exactly (5901/8000 is not 5900/8000).
    if matches!(base, "aspect-ratio" | "device-aspect-ratio") {
        // A negative literal is invalid; a calc() below 0 clamps to 0.
        let part = |v: &ComponentValue| match number(v) {
            Some((n, _)) => (n >= 0.0).then_some(n),
            None => matches!(v, ComponentValue::Function { .. }).then(|| length_px(v, env)).flatten().map(|n| n.max(0.0)),
        };
        let want = match value {
            [a] => part(a)?,
            [a, ComponentValue::Token(Token::Delim('/')), b] => part(a)? / part(b)?,
            _ => return None,
        };
        let (w, h) = if base == "aspect-ratio" { (env.width, env.height) } else { device(env) };
        let actual = w / h;
        let close = (actual - want).abs() <= want.abs() * 1e-6;
        return Some(match prefix {
            "min" => actual >= want || close,
            "max" => actual <= want || close,
            _ => close,
        });
    }
    match base {
        "scan" => Some(false),
        "width" | "inline-size" => compare(env.width, 0.5),
        "height" | "block-size" => compare(env.height, 0.5),
        "device-width" => compare(device(env).0, 0.5),
        "device-height" => compare(device(env).1, 0.5),
        "aspect-ratio" => compare(env.width / env.height.max(1.0), 0.001),
        "device-aspect-ratio" => compare(device(env).0 / device(env).1.max(1.0), 0.001),
        "resolution" | "-webkit-device-pixel-ratio" | "device-pixel-ratio" => compare(env.device_pixel_ratio, 0.001),
        "-webkit-min-device-pixel-ratio" | "min--moz-device-pixel-ratio" => Some(env.device_pixel_ratio >= px?),
        "-webkit-max-device-pixel-ratio" | "max--moz-device-pixel-ratio" => Some(env.device_pixel_ratio <= px?),
        "orientation" => Some(match w? {
            "portrait" => env.height >= env.width,
            "landscape" => env.width > env.height,
            _ => false,
        }),
        "prefers-color-scheme" => Some(if prefers_dark() { w? == "dark" } else { w? == "light" }),
        // The user's system setting (`set_prefers_reduced_motion`). Pages
        // render their first frame from this, and server-rendered markup
        // assumes `no-preference`, so it must not be on without the user.
        "prefers-reduced-motion" => Some(if PREFERS_REDUCED_MOTION.load(Ordering::Relaxed) { w? == "reduce" } else { w? == "no-preference" }),
        "prefers-reduced-transparency" | "prefers-contrast" | "prefers-reduced-data" => Some(w? == "no-preference"),
        "hover" | "any-hover" => Some(w? == "hover"),
        "pointer" | "any-pointer" => Some(w? == "fine"),
        "scripting" => Some(if SCRIPTING.load(Ordering::Relaxed) { w? == "enabled" } else { w? == "none" }),
        "forced-colors" | "inverted-colors" => Some(w? == "none"),
        "display-mode" => Some(w? == "browser"),
        "color-gamut" => Some(w? == "srgb"),
        "dynamic-range" | "video-dynamic-range" => Some(w? == "standard"),
        "update" => Some(w? == "fast"),
        "overflow-block" => Some(w? == "scroll"),
        "overflow-inline" => Some(w? == "scroll"),
        "color" => Some(match prefix {
            "min" => px.is_some_and(|v| v <= 8.0),
            "max" => px.is_some_and(|v| v >= 8.0),
            _ => px.is_none_or(|v| v == 8.0),
        }),
        "color-index" | "monochrome" | "grid" => Some(match prefix {
            "max" => px.is_some_and(|v| v >= 0.0),
            _ => px == Some(0.0),
        }),
        _ => None,
    }
}

/// The values a discrete feature can take (Media Queries 4 and 5).
fn keywords(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "orientation" => &["portrait", "landscape"],
        "prefers-color-scheme" => &["light", "dark"],
        "prefers-reduced-motion" | "prefers-reduced-transparency" | "prefers-reduced-data" => &["no-preference", "reduce"],
        "prefers-contrast" => &["no-preference", "less", "more", "custom"],
        "forced-colors" => &["none", "active"],
        "inverted-colors" => &["none", "inverted"],
        "scripting" => &["none", "initial-only", "enabled"],
        "display-mode" => &["fullscreen", "standalone", "minimal-ui", "browser", "picture-in-picture", "window-controls-overlay", "unframed"],
        "dynamic-range" | "video-dynamic-range" => &["standard", "high"],
        "hover" | "any-hover" => &["none", "hover"],
        "pointer" | "any-pointer" => &["none", "coarse", "fine"],
        "color-gamut" => &["srgb", "p3", "rec2020"],
        "update" => &["none", "slow", "fast"],
        "overflow-block" => &["none", "scroll", "paged"],
        "overflow-inline" => &["none", "scroll"],
        "scan" => &["interlace", "progressive"],
        _ => return None,
    })
}

/// Range syntax: (width >= 600px), (400px < width <= 800px), (aspect-ratio > 4/3).
fn range(items: &[&ComponentValue], env: &MediaEnv) -> Option<bool> {
    // Re-tokenise operators: "<=" arrives as Delim('<') Delim('=').
    #[derive(Clone)]
    enum Part {
        Name(String),
        Value(f32),
        Op(String),
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut operand: Vec<&ComponentValue> = Vec::new();
    let flush = |operand: &mut Vec<&ComponentValue>, parts: &mut Vec<Part>| -> Option<()> {
        if operand.is_empty() {
            return Some(());
        }
        match operand.as_slice() {
            [v] if v.ident().is_some() => parts.push(Part::Name(v.ident()?.to_ascii_lowercase())),
            _ => parts.push(Part::Value(media_value(operand, env)?)),
        }
        operand.clear();
        Some(())
    };
    for v in items {
        match v {
            ComponentValue::Token(Token::Delim(c @ ('<' | '>' | '='))) => {
                flush(&mut operand, &mut parts)?;
                if let Some(Part::Op(op)) = parts.last_mut() {
                    op.push(*c);
                } else {
                    parts.push(Part::Op(c.to_string()));
                }
            }
            v => operand.push(v),
        }
    }
    flush(&mut operand, &mut parts)?;
    let actual = |name: &str| -> Option<(f32, f32)> {
        match name {
            "width" | "inline-size" => Some((env.width, 0.5)),
            "height" | "block-size" => Some((env.height, 0.5)),
            "device-width" => Some((device(env).0, 0.5)),
            "device-height" => Some((device(env).1, 0.5)),
            "aspect-ratio" => Some((env.width / env.height.max(1.0), 0.001)),
            "device-aspect-ratio" => Some((device(env).0 / device(env).1.max(1.0), 0.001)),
            "resolution" => Some((env.device_pixel_ratio, 0.001)),
            _ => None,
        }
    };
    let cmp = |a: f32, op: &str, b: f32, eps: f32| -> Option<bool> {
        Some(match op {
            "<" => a < b,
            "<=" => a <= b,
            ">" => a > b,
            ">=" => a >= b,
            "=" => (a - b).abs() < eps,
            _ => return None,
        })
    };
    match parts.as_slice() {
        [Part::Name(n), Part::Op(op), Part::Value(v)] => {
            let (x, eps) = actual(n)?;
            cmp(x, op, *v, eps)
        }
        [Part::Value(v), Part::Op(op), Part::Name(n)] => {
            let (x, eps) = actual(n)?;
            cmp(*v, op, x, eps)
        }
        [Part::Value(a), Part::Op(op1), Part::Name(n), Part::Op(op2), Part::Value(b)] => {
            // Both operators point the same way.
            if op1.starts_with('<') != op2.starts_with('<') || op1 == "=" || op2 == "=" {
                return None;
            }
            let (x, eps) = actual(n)?;
            Some(cmp(*a, op1, x, eps)? && cmp(x, op2, *b, eps)?)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries() {
        let env = MediaEnv { width: 1000.0, height: 700.0, device_pixel_ratio: 1.0 };
        let q = |s: &str| evaluate_text(s, &env);
        assert!(q(""));
        assert!(q("screen"));
        assert!(!q("print"));
        assert!(q("all and (min-width: 800px)"));
        assert!(!q("(max-width: 600px)"));
        assert!(q("(max-width: 600px), (min-width: 900px)"));
        assert!(q("not print"));
        assert!(!q("not screen and (min-width: 1px)"));
        assert!(q("(width >= 60em)"));
        assert!(q("(400px < width <= 1000px)"));
        assert!(!q("(prefers-color-scheme: dark)"));
        assert!(q("(prefers-reduced-motion: no-preference)"));
        assert!(!q("(prefers-reduced-motion: reduce)") && !q("(prefers-reduced-motion)"));
        assert!(q("(scripting: enabled)") && q("(scripting)") && !q("(scripting: none)") && !q("(scripting: initial-only)"));
        // A value not in the feature's list is unknown: neither it nor its
        // negation matches.
        // Values a feature does not take are unknown; `not` keeps them so.
        for unknown in ["(color: 1.0)", "(color: 1/1)", "(min-grid: 0)", "(grid: 2)", "(resolution: -3dpi)", "(aspect-ratio: -1/1)"] {
            assert!(!q(unknown) && !q(&format!("not all and {unknown}")), "{unknown} is unknown");
        }
        assert!(!q("not all and (width") && q("all and (width") && !q("(orientation:"));
        assert!(q("not (unknown(width) and (height: 1px))") && !q("unknown(width) or (height: 1px)"));
        for (text, parses) in [("only (orientation)", false), ("not not (width)", false), ("all and (width) or (height)", false), ("(width) and not (height)", false), ("all and color : 1", false), ("screen or (width)", false), ("not (width) and not (height)", false), ("only screen and (unknown: 1)", true), ("not screen", true), ("(width) or (height)", true), ("unknown(width)", true)] {
            assert_eq!(query_parses(text), parses, "{text}");
        }
        assert!(!q("(width > = 0px)") && !q("not all and (width > = 0px)") && q("(width >= 0px)"));
        assert!(q("not all and (scan)") && q("(grid: 0)") && q("(max-aspect-ratio: 1/0)") && q("not all and (aspect-ratio: 0/0)"));
        // Three-valued logic (Media Queries 4, 3.2).
        assert!(q("(unknown) or (width)") && q("not ((unknown) and (height: 1px))") && !q("(unknown) and (width)"));
        assert!(!q("not (unknown)") && !q("(width) and or (height)"));
        for unknown in ["(prefers-reduced-motion: none)", "(prefers-reduced-motion: no-preference reduce)", "(scripting: invalid)", "(hover: hover 0)", "(min-hover: hover)"] {
            assert!(!q(unknown) && !q(&format!("not all and {unknown}")), "{unknown}");
        }
        assert!(q("(orientation: landscape) and (hover: hover)"));
        assert!(!q("(some-unknown-feature: 3)"));
        assert!(q("only screen and (min-resolution: 1dppx)"));
        assert!(!q("(-webkit-min-device-pixel-ratio: 2)"));
        set_prefers_dark(true);
        assert!(q("(prefers-color-scheme: dark)") && !q("(prefers-color-scheme: light)"));
        set_prefers_dark(false);
        assert!(q("(prefers-color-scheme: light)") && !q("(prefers-color-scheme: dark)"));
    }

    #[test]
    fn values_ratios_and_math() {
        let env = MediaEnv { width: 1000.0, height: 700.0, device_pixel_ratio: 2.0 };
        let q = |s: &str| evaluate_text(s, &env);
        assert!(q("(min-aspect-ratio: 4/3)"));
        assert!(!q("(max-aspect-ratio: 1/1)"));
        assert!(q("(aspect-ratio: 10/7)"));
        assert!(q("(aspect-ratio > 4 / 3)") && !q("(aspect-ratio > 16/9)"));
        assert!(q("(1/1 < aspect-ratio < 2/1)"));
        assert!(q("(min-width: calc(600px + 10em))"));
        assert!(!q("(min-width: calc(1000px + 1px))"));
        assert!(q("(width <= calc(100vh + 300px))"));
        assert!(q("(max-width: max(50em, 1000px))"));
        assert!(!q("(min-height: 80vw)") && q("(min-height: 50vw)"));
        assert!(q("(min-resolution: 2dppx)") && q("(min-resolution: 192dpi)") && q("(resolution: 2x)"));
        assert!(q("(-webkit-max-device-pixel-ratio: 2)"));
        assert!(q("(color-gamut: srgb)") && !q("(color-gamut: p3)"));
        assert!(q("(dynamic-range: standard)") && q("(update: fast)"));
        assert!(q("(min-color: 1)") && !q("(min-color-index: 1)"));
        assert!(q("(600px <= width)"));
        assert!(!q("(600px < width > 800px)"));
    }

    #[test]
    fn grammar_edge_cases() {
        let env = MediaEnv { width: 1000.0, height: 700.0, device_pixel_ratio: 1.0 };
        let q = |s: &str| evaluate_text(s, &env);
        // `and` and `or` do not mix without parentheses; with them they do.
        assert!(!q("(min-width: 1px) and (max-width: 2px) or (min-width: 3px)"));
        assert!(q("((min-width: 1px) and (max-width: 2px)) or (min-width: 3px)"));
        assert!(q("(max-width: 2px) or (min-width: 3px) or (color)"));
        // No `or` after a media type, `not` only in front.
        assert!(!q("screen and (max-width: 1px) or (min-width: 1px)"));
        assert!(!q("(min-width: 1px) and not (max-width: 1px)"));
        assert!(q("(min-width: 1px) and (not (max-width: 1px))"));
        assert!(!q("not (min-width: 1px) and (color)"));
        assert!(q("not (max-width: 1px)"));
        // Reserved words are not media types; `only` needs a type.
        assert!(!q("only (min-width: 1px)"));
        assert!(!q("and"));
        assert!(!q("not and"));
        assert!(!q("tv") && !q("not all") && q("not tv"));
        // An invalid query is `not all`, also under `not`, and only it.
        assert!(!q("not (unknown-feature)"));
        assert!(!q("not screen and (bogus: 1)"));
        assert!(q("(bogus: 1), screen"));
        // Boolean context.
        assert!(q("(width)") && q("(hover)") && q("(prefers-color-scheme)"));
        assert!(!q("(grid)") && !q("(monochrome)") && !q("(forced-colors)") && q("(scripting)"));
        assert!(!q("(min-width)"));
        assert!(q("SCREEN AND (MIN-WIDTH: 1PX)"));
    }
}
