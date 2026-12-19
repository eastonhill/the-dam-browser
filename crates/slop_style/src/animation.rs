//! CSS animations and transitions running over time: easing functions
//! (CSS Easing 1/2), the animation and transition longhands (CSS Animations 1,
//! CSS Transitions 1), interpolation of specified values, keyframe effects
//! and the per-document [`Animations`] timeline that remembers when each
//! animation and transition started.
//!
//! Interpolation works on specified values (component values with `var()`
//! already substituted): numbers, percentages and dimensions are mixed
//! directly, mixed units become `calc()`, colours mix in premultiplied sRGB,
//! and functions (transform lists, `rgba()`, shadows) mix argument by
//! argument. The cascade then computes the mixed value like any other.

use crate::values::{self, ColorValue, FastMap, non_ws, parse_color};
use slop_css::{ComponentValue as CV, Token};
use std::sync::Arc;
use std::time::Duration;

// ----- Easing functions (CSS Easing 1 and 2) ----------------------------------------------------

/// Where a `steps()` easing jumps (CSS Easing 1, section 2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepPosition {
    Start,
    JumpStart,
    JumpEnd,
    JumpNone,
    JumpBoth,
}

/// An easing function: maps input progress (0 to 1) to output progress.
#[derive(Clone, Debug, PartialEq)]
pub enum Easing {
    Linear,
    CubicBezier(f64, f64, f64, f64),
    Steps(u32, StepPosition),
    /// `linear(0, 0.25 75%, 1)`: points (input, output), inputs non-decreasing.
    Points(Vec<(f64, f64)>),
}

impl Easing {
    pub const EASE: Easing = Easing::CubicBezier(0.25, 0.1, 0.25, 1.0);

    /// Parse one `<easing-function>`.
    pub fn parse(values: &[CV]) -> Option<Easing> {
        let v = values::single(values)?;
        match v {
            CV::Token(Token::Ident(k)) => Some(match k.to_ascii_lowercase().as_str() {
                "linear" => Easing::Linear,
                "ease" => Easing::EASE,
                "ease-in" => Easing::CubicBezier(0.42, 0.0, 1.0, 1.0),
                "ease-out" => Easing::CubicBezier(0.0, 0.0, 0.58, 1.0),
                "ease-in-out" => Easing::CubicBezier(0.42, 0.0, 0.58, 1.0),
                "step-start" => Easing::Steps(1, StepPosition::Start),
                "step-end" => Easing::Steps(1, StepPosition::JumpEnd),
                _ => return None,
            }),
            CV::Function { name, values } => {
                let args: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
                match name.to_ascii_lowercase().as_str() {
                    "cubic-bezier" => {
                        let n: Vec<f64> = args.iter().filter_map(|a| number(a)).collect();
                        if args.len() != 4 || n.len() != 4 || !(0.0..=1.0).contains(&n[0]) || !(0.0..=1.0).contains(&n[2]) {
                            return None;
                        }
                        Some(Easing::CubicBezier(n[0], n[1], n[2], n[3]))
                    }
                    "steps" => {
                        let count = number(args.first()?)?;
                        if count.fract() != 0.0 {
                            return None;
                        }
                        let position = match args.get(1).map(|a| values::keyword(a)) {
                            None => StepPosition::JumpEnd,
                            Some(k) => match k?.as_str() {
                                "start" => StepPosition::Start,
                                "jump-start" => StepPosition::JumpStart,
                                "jump-end" | "end" => StepPosition::JumpEnd,
                                "jump-none" => StepPosition::JumpNone,
                                "jump-both" => StepPosition::JumpBoth,
                                _ => return None,
                            },
                        };
                        let min = if position == StepPosition::JumpNone { 2.0 } else { 1.0 };
                        if count < min || args.len() > 2 {
                            return None;
                        }
                        Some(Easing::Steps(count as u32, position))
                    }
                    "linear" => linear_points(&args).map(Easing::Points),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The output progress for input progress `t`. `before` is the "before
    /// flag" of CSS Easing 1, section 2.3.1 (only `steps()` uses it).
    pub fn apply(&self, t: f64, before: bool) -> f64 {
        match *self {
            Easing::Linear => t,
            Easing::CubicBezier(x1, y1, x2, y2) => cubic_bezier(x1, y1, x2, y2, t),
            Easing::Steps(steps, position) => {
                let steps = steps as f64;
                let mut step = (t * steps).floor();
                if matches!(position, StepPosition::Start | StepPosition::JumpStart | StepPosition::JumpBoth) {
                    step += 1.0;
                }
                if before && (t * steps).fract() == 0.0 {
                    step -= 1.0;
                }
                if t >= 0.0 && step < 0.0 {
                    step = 0.0;
                }
                let jumps = match position {
                    StepPosition::JumpBoth => steps + 1.0,
                    StepPosition::JumpNone => steps - 1.0,
                    _ => steps,
                };
                if t <= 1.0 && step > jumps {
                    step = jumps;
                }
                step / jumps
            }
            Easing::Points(ref points) => {
                let (first, last) = (points[0], points[points.len() - 1]);
                // Past either end, extend the first or last segment.
                let segment = if t <= first.0 {
                    0
                } else if t >= last.0 {
                    points.len().saturating_sub(2)
                } else {
                    points.windows(2).position(|w| t >= w[0].0 && t < w[1].0).unwrap_or(0)
                };
                let (a, b) = (points[segment], points[(segment + 1).min(points.len() - 1)]);
                if b.0 == a.0 {
                    return if t < a.0 { a.1 } else { b.1 };
                }
                a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0)
            }
        }
    }
}

fn number(values: &[CV]) -> Option<f64> {
    match values::single(values)? {
        CV::Token(Token::Number(n, _)) => Some(*n as f64),
        _ => None,
    }
}

/// The control points of `linear()` (CSS Easing 2, section 3.1), with the
/// missing inputs filled in.
fn linear_points(args: &[&[CV]]) -> Option<Vec<(f64, f64)>> {
    let mut points: Vec<(f64, Option<f64>)> = Vec::new();
    for arg in args {
        let items = non_ws(arg);
        let output = match items.first()? {
            CV::Token(Token::Number(n, _)) => *n as f64,
            _ => return None,
        };
        let mut inputs = Vec::new();
        for item in &items[1..] {
            match item {
                CV::Token(Token::Percentage(p)) => inputs.push(*p as f64 / 100.0),
                _ => return None,
            }
        }
        if inputs.len() > 2 {
            return None;
        }
        if inputs.is_empty() {
            points.push((output, None));
        }
        for i in inputs {
            points.push((output, Some(i)));
        }
    }
    if points.len() < 2 {
        return None;
    }
    let n = points.len();
    if points[0].1.is_none() {
        points[0].1 = Some(0.0);
    }
    if points[n - 1].1.is_none() {
        points[n - 1].1 = Some(1.0);
    }
    // Inputs never go backwards.
    let mut largest = f64::NEG_INFINITY;
    for p in &mut points {
        if let Some(i) = p.1.as_mut() {
            *i = i.max(largest);
            largest = *i;
        }
    }
    // Runs of missing inputs are spread evenly between their neighbours.
    let mut i = 0;
    while i < n {
        if points[i].1.is_some() {
            i += 1;
            continue;
        }
        let start = i - 1;
        let mut end = i;
        while points[end].1.is_none() {
            end += 1;
        }
        let (a, b) = (points[start].1.unwrap(), points[end].1.unwrap());
        for (k, p) in points.iter_mut().enumerate().take(end).skip(i) {
            p.1 = Some(a + (b - a) * (k - start) as f64 / (end - start) as f64);
        }
        i = end;
    }
    Some(points.into_iter().map(|(o, i)| (i.unwrap(), o)).collect())
}

/// y for the x = `t` on the curve from (0,0) to (1,1) with the given
/// control points; straight lines continue the curve outside 0..1.
fn cubic_bezier(x1: f64, y1: f64, x2: f64, y2: f64, t: f64) -> f64 {
    if t < 0.0 || t > 1.0 {
        // Tangent lines at the ends (CSS Easing 1, section 2.2).
        let (p, start) = if t < 0.0 { ((x1, y1), (0.0, 0.0)) } else { ((x2, y2), (1.0, 1.0)) };
        let slope = if t < 0.0 {
            if p.0 > 0.0 { p.1 / p.0 } else if x2 > 0.0 { y2 / x2 } else { 0.0 }
        } else if p.0 < 1.0 {
            (p.1 - 1.0) / (p.0 - 1.0)
        } else if x1 < 1.0 {
            (y1 - 1.0) / (x1 - 1.0)
        } else {
            0.0
        };
        return start.1 + slope * (t - start.0);
    }
    let bez = |a: f64, b: f64, s: f64| 3.0 * a * s * (1.0 - s) * (1.0 - s) + 3.0 * b * s * s * (1.0 - s) + s * s * s;
    let slope = |a: f64, b: f64, s: f64| 3.0 * a * (1.0 - s) * (1.0 - s) + 6.0 * (b - a) * s * (1.0 - s) + 3.0 * (1.0 - b) * s * s;
    // Newton's method, then bisection if it does not converge.
    let mut s = t;
    for _ in 0..8 {
        let err = bez(x1, x2, s) - t;
        if err.abs() < 1e-7 {
            return bez(y1, y2, s);
        }
        let d = slope(x1, x2, s);
        if d.abs() < 1e-6 {
            break;
        }
        s -= err / d;
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    s = t;
    for _ in 0..60 {
        let x = bez(x1, x2, s);
        if (x - t).abs() < 1e-7 {
            break;
        }
        if x < t { lo = s } else { hi = s }
        s = (lo + hi) / 2.0;
    }
    bez(y1, y2, s)
}

// ----- The animation and transition longhands ----------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillMode {
    None,
    Forwards,
    Backwards,
    Both,
}

impl FillMode {
    pub fn backwards(self) -> bool {
        matches!(self, FillMode::Backwards | FillMode::Both)
    }
    pub fn forwards(self) -> bool {
        matches!(self, FillMode::Forwards | FillMode::Both)
    }
}

/// One entry of an element's `animation-*` lists.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimationSpec {
    pub name: String,
    /// Milliseconds.
    pub duration: f64,
    pub delay: f64,
    /// May be fractional or infinite.
    pub iterations: f64,
    pub direction: Direction,
    pub fill: FillMode,
    pub easing: Easing,
    pub paused: bool,
}

/// How a keyframe value combines with the underlying value (Web Animations / CSS Animations 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Composite {
    #[default]
    Replace,
    Add,
    Accumulate,
}

/// One entry of an element's `transition-*` lists.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionSpec {
    /// Lower case: `all`, a longhand or a shorthand.
    pub property: String,
    pub duration: f64,
    pub delay: f64,
    pub easing: Easing,
    /// `transition-behavior: allow-discrete`.
    pub allow_discrete: bool,
}

/// `1s`, `250ms`, or `0`, in milliseconds.
pub fn parse_time(values: &[CV]) -> Option<f64> {
    match values::single(values)? {
        // Rounded to microseconds, so `.3s` is 300ms rather than f32 noise.
        CV::Token(Token::Dimension(n, unit)) if unit.eq_ignore_ascii_case("s") => Some((*n as f64 * 1e6).round() / 1e3),
        CV::Token(Token::Dimension(n, unit)) if unit.eq_ignore_ascii_case("ms") => Some(*n as f64),
        CV::Token(Token::Number(n, _)) if *n == 0.0 => Some(0.0),
        _ => None,
    }
}

fn split_list(values: &[CV]) -> Vec<&[CV]> {
    values.split(|v| *v == CV::Token(Token::Comma)).collect()
}

/// The animations an element runs, from its specified `animation-*`
/// longhands (`get` returns a longhand's value). Lists shorter than
/// `animation-name` repeat; `none` entries are left out.
impl Easing {
    /// The easing function as CSS text (CSS Easing 1 section 2.4, for
    /// `getTiming()` and `getKeyframes()`).
    pub fn css_text(&self) -> String {
        let n = |v: f64| {
            let r = (v * 1e6).round() / 1e6;
            if r == r.trunc() { format!("{}", r as i64) } else { format!("{r}") }
        };
        match self {
            Easing::Linear => "linear".into(),
            Easing::CubicBezier(x1, y1, x2, y2) => match (*x1, *y1, *x2, *y2) {
                (0.25, 0.1, 0.25, 1.0) => "ease".into(),
                (0.42, 0.0, 1.0, 1.0) => "ease-in".into(),
                (0.0, 0.0, 0.58, 1.0) => "ease-out".into(),
                (0.42, 0.0, 0.58, 1.0) => "ease-in-out".into(),
                _ => format!("cubic-bezier({}, {}, {}, {})", n(*x1), n(*y1), n(*x2), n(*y2)),
            },
            Easing::Steps(k, StepPosition::JumpEnd) => format!("steps({k})"),
            Easing::Steps(k, p) => format!(
                "steps({k}, {})",
                match p {
                    StepPosition::Start => "start",
                    StepPosition::JumpStart => "jump-start",
                    StepPosition::JumpEnd => "end",
                    StepPosition::JumpNone => "jump-none",
                    StepPosition::JumpBoth => "jump-both",
                }
            ),
            Easing::Points(points) => {
                let items: Vec<String> = points.iter().map(|(x, y)| format!("{} {}%", n(*y), n(x * 100.0))).collect();
                format!("linear({})", items.join(", "))
            }
        }
    }
}

impl Direction {
    pub fn css_text(self) -> &'static str {
        match self {
            Direction::Normal => "normal",
            Direction::Reverse => "reverse",
            Direction::Alternate => "alternate",
            Direction::AlternateReverse => "alternate-reverse",
        }
    }
}

impl FillMode {
    pub fn css_text(self) -> &'static str {
        match self {
            FillMode::None => "none",
            FillMode::Forwards => "forwards",
            FillMode::Backwards => "backwards",
            FillMode::Both => "both",
        }
    }
}

pub fn animation_specs<'a>(get: impl Fn(&str) -> Option<&'a [CV]>) -> Vec<AnimationSpec> {
    let Some(names) = get("animation-name") else { return Vec::new() };
    let list = |name: &str| get(name).map(split_list).unwrap_or_default();
    let (durations, delays, counts) = (list("animation-duration"), list("animation-delay"), list("animation-iteration-count"));
    let (directions, fills, easings, states) = (list("animation-direction"), list("animation-fill-mode"), list("animation-timing-function"), list("animation-play-state"));
    let pick = |l: &Vec<&'a [CV]>, i: usize| -> Option<&'a [CV]> { if l.is_empty() { None } else { Some(l[i % l.len()]) } };
    let mut out = Vec::new();
    for (i, name) in split_list(names).into_iter().enumerate() {
        let name = match values::single(name) {
            Some(CV::Token(Token::Ident(n))) if !matches!(n.to_ascii_lowercase().as_str(), "none" | "initial" | "inherit" | "unset" | "revert" | "revert-layer") => n.clone(),
            Some(CV::Token(Token::Str(n))) => n.clone(),
            _ => continue,
        };
        let kw = |l: &Vec<&'a [CV]>| pick(l, i).and_then(values::keyword);
        out.push(AnimationSpec {
            name,
            duration: pick(&durations, i).and_then(parse_time).unwrap_or(0.0).max(0.0),
            delay: pick(&delays, i).and_then(parse_time).unwrap_or(0.0),
            iterations: match pick(&counts, i) {
                Some(v) if values::keyword(v).as_deref() == Some("infinite") => f64::INFINITY,
                Some(v) => number(v).filter(|n| *n >= 0.0).unwrap_or(1.0),
                None => 1.0,
            },
            direction: match kw(&directions).as_deref() {
                Some("reverse") => Direction::Reverse,
                Some("alternate") => Direction::Alternate,
                Some("alternate-reverse") => Direction::AlternateReverse,
                _ => Direction::Normal,
            },
            fill: match kw(&fills).as_deref() {
                Some("forwards") => FillMode::Forwards,
                Some("backwards") => FillMode::Backwards,
                Some("both") => FillMode::Both,
                _ => FillMode::None,
            },
            easing: pick(&easings, i).and_then(Easing::parse).unwrap_or(Easing::EASE),
            paused: kw(&states).as_deref() == Some("paused"),
        });
    }
    out
}

/// The transitions an element declares, from its specified `transition-*`
/// longhands. `transition-property` sets the length of the list.
pub fn transition_specs<'a>(get: impl Fn(&str) -> Option<&'a [CV]>) -> Vec<TransitionSpec> {
    let list = |name: &str| get(name).map(split_list).unwrap_or_default();
    let (durations, delays, easings, behaviors) = (
        list("transition-duration"),
        list("transition-delay"),
        list("transition-timing-function"),
        list("transition-behavior"),
    );
    // Without `transition-property`, the initial value `all`.
    let properties: Vec<Option<&[CV]>> = match get("transition-property") {
        Some(v) => split_list(v).into_iter().map(Some).collect(),
        None => vec![None],
    };
    let pick = |l: &Vec<&'a [CV]>, i: usize| -> Option<&'a [CV]> { if l.is_empty() { None } else { Some(l[i % l.len()]) } };
    let mut out = Vec::new();
    for (i, p) in properties.into_iter().enumerate() {
        let property = match p {
            None => "all".to_string(),
            Some(v) => match values::single(v) {
                Some(CV::Token(Token::Ident(s))) if s.starts_with("--") => s.clone(),
                _ => match values::keyword(v) {
                    Some(k) if k != "none" => k,
                    _ => continue,
                },
            },
        };
        out.push(TransitionSpec {
            property,
            duration: pick(&durations, i).and_then(parse_time).unwrap_or(0.0).max(0.0),
            delay: pick(&delays, i).and_then(parse_time).unwrap_or(0.0),
            easing: pick(&easings, i).and_then(Easing::parse).unwrap_or(Easing::EASE),
            allow_discrete: pick(&behaviors, i).and_then(values::keyword).as_deref() == Some("allow-discrete"),
        });
    }
    out
}

/// The longhands that transitions watch for changes (the animatable ones
/// the style system computes, CSS Transitions 1 section 2.1).
pub const TRANSITIONABLE: &[&str] = &[
    "opacity", "visibility", "color", "background-color", "background-position", "background-position-x", "background-position-y", "background-size",
    "border-top-color", "border-right-color", "border-bottom-color",
    "border-left-color", "border-top-width", "border-right-width", "border-bottom-width", "border-left-width",
    "border-top-left-radius", "border-top-right-radius", "border-bottom-right-radius", "border-bottom-left-radius",
    "corner-top-left-shape", "corner-top-right-shape", "corner-bottom-right-shape", "corner-bottom-left-shape",
    "border-image-slice", "border-image-width", "border-image-outset",
    "border-spacing", "clip", "object-position", "perspective", "perspective-origin", "transform-origin",
    "stroke-dasharray", "stroke-dashoffset", "stroke-width",
    "outline-color", "outline-width", "outline-offset", "text-decoration-color", "text-decoration-thickness", "text-decoration-inset", "text-underline-offset",
    "transform", "rotate", "scale", "translate", "filter", "backdrop-filter",
    "box-shadow", "text-shadow", "width", "height", "min-width", "min-height", "max-width", "max-height", "margin-top",
    "margin-right", "margin-bottom", "margin-left", "padding-top", "padding-right", "padding-bottom", "padding-left", "top",
    "right", "bottom", "left", "font-size", "font-size-adjust", "font-weight", "font-stretch", "font-style", "font-variation-settings", "font-palette",
    "line-height", "letter-spacing", "word-spacing", "vertical-align", "text-indent", "row-gap", "column-gap", "column-count", "column-width", "column-height",
    "column-rule-width", "column-rule-color", "row-rule-width", "row-rule-color",
    "column-rule-inset-cap-start", "column-rule-inset-cap-end", "column-rule-inset-junction-start", "column-rule-inset-junction-end",
    "row-rule-inset-cap-start", "row-rule-inset-cap-end", "row-rule-inset-junction-start", "row-rule-inset-junction-end",
    "orphans", "widows", "line-clamp",
    "flex-grow", "flex-shrink", "flex-basis", "order", "z-index", "accent-color", "caret-color", "grid-template-columns", "grid-template-rows",
    "fit-tolerance", "clip-path", "shape-outside", "shape-margin", "shape-image-threshold",
    "mask-position", "mask-size", "mask-border-slice", "mask-border-width", "mask-border-outset",
    "offset-path", "offset-distance", "offset-rotate", "offset-anchor", "offset-position", "scrollbar-color",
    "aspect-ratio", "contain-intrinsic-width", "contain-intrinsic-height",
];

/// Additional discrete properties tracked when `transition-behavior: allow-discrete` is used.
pub const DISCRETE_TRANSITIONABLE: &[&str] = &[
    "flex-direction", "flex-wrap", "align-items", "align-self", "align-content", "justify-content", "justify-items", "justify-self",
    "grid-auto-columns", "grid-auto-rows", "grid-auto-flow", "grid-column-start", "grid-column-end", "grid-row-start", "grid-row-end",
    "grid-template-areas", "interactivity", "cursor", "resize", "outline-style",
    "overflow-clip-margin", "overflow-x", "overflow-y",
    "float", "position", "display", "clear", "content-visibility", "overlay", "text-align", "text-align-last", "text-justify", "white-space", "white-space-collapse", "text-wrap-mode",
    "box-sizing", "pointer-events", "user-select", "border-top-style", "border-right-style", "border-bottom-style", "border-left-style",
    "text-transform", "mix-blend-mode", "isolation", "object-fit", "image-orientation", "image-rendering", "table-layout", "caption-side", "empty-cells",
    "list-style-type", "list-style-position", "direction", "writing-mode", "word-break", "overflow-wrap", "line-break", "hyphens",
    "interpolate-size", "column-fill", "column-rule-style", "row-rule-style", "column-rule-break", "row-rule-break", "column-rule-visibility-items", "row-rule-visibility-items", "rule-overlap", "column-span", "column-wrap",
    "mask-image", "mask-clip", "mask-origin", "mask-repeat", "mask-composite", "mask-mode", "mask-type",
    "mask-border-source", "mask-border-mode", "mask-border-repeat",
];

/// Whether `transition-property: name` covers `longhand`.
pub fn covers(name: &str, longhand: &str) -> bool {
    if name == "all" || name == longhand {
        return true;
    }
    if name.starts_with("--") || longhand.starts_with("--") {
        return false;
    }
    match name {
        "inset" => matches!(longhand, "top" | "right" | "bottom" | "left"),
        "gap" | "grid-gap" => matches!(longhand, "row-gap" | "column-gap"),
        "contain-intrinsic-size" => matches!(longhand, "contain-intrinsic-width" | "contain-intrinsic-height"),
        "columns" => matches!(longhand, "column-width" | "column-count" | "column-height" | "column-wrap"),
        "border-color" => longhand.starts_with("border-") && longhand.ends_with("-color"),
        "border-width" => longhand.starts_with("border-") && longhand.ends_with("-width"),
        "border-radius" => longhand.starts_with("border-") && longhand.ends_with("-radius"),
        "border-top-radius" => matches!(longhand, "border-top-left-radius" | "border-top-right-radius"),
        "border-right-radius" => matches!(longhand, "border-top-right-radius" | "border-bottom-right-radius"),
        "border-bottom-radius" => matches!(longhand, "border-bottom-left-radius" | "border-bottom-right-radius"),
        "border-left-radius" => matches!(longhand, "border-top-left-radius" | "border-bottom-left-radius"),
        "corner-shape" => longhand.starts_with("corner-") && longhand.ends_with("-shape"),
        "corner-top-shape" => matches!(longhand, "corner-top-left-shape" | "corner-top-right-shape"),
        "corner-right-shape" => matches!(longhand, "corner-top-right-shape" | "corner-bottom-right-shape"),
        "corner-bottom-shape" => matches!(longhand, "corner-bottom-left-shape" | "corner-bottom-right-shape"),
        "corner-left-shape" => matches!(longhand, "corner-top-left-shape" | "corner-bottom-left-shape"),
        "border-image" => longhand.starts_with("border-image-"),
        "background-position" => matches!(longhand, "background-position-x" | "background-position-y"),
        "background" => longhand.starts_with("background-"),
        "text-decoration" => matches!(longhand, "text-decoration-color" | "text-decoration-thickness" | "text-decoration-inset" | "text-decoration-line" | "text-decoration-style"),
        "flex" => matches!(longhand, "flex-grow" | "flex-shrink" | "flex-basis"),
        "grid-template" => matches!(longhand, "grid-template-columns" | "grid-template-rows" | "grid-template-areas"),
        "grid" => matches!(longhand, "grid-template-columns" | "grid-template-rows" | "grid-template-areas" | "grid-auto-columns" | "grid-auto-rows" | "grid-auto-flow"),
        "grid-column" => matches!(longhand, "grid-column-start" | "grid-column-end"),
        "grid-row" => matches!(longhand, "grid-row-start" | "grid-row-end"),
        "grid-area" => matches!(longhand, "grid-row-start" | "grid-column-start" | "grid-row-end" | "grid-column-end"),
        "rule" => matches!(
            longhand,
            "column-rule-width" | "column-rule-style" | "column-rule-color" | "row-rule-width" | "row-rule-style" | "row-rule-color"
        ),
        "rule-width" => matches!(longhand, "column-rule-width" | "row-rule-width"),
        "rule-style" => matches!(longhand, "column-rule-style" | "row-rule-style"),
        "rule-color" => matches!(longhand, "column-rule-color" | "row-rule-color"),
        "rule-break" => matches!(longhand, "column-rule-break" | "row-rule-break"),
        "rule-visibility-items" => matches!(longhand, "column-rule-visibility-items" | "row-rule-visibility-items"),
        "rule-inset" => matches!(
            longhand,
            "column-rule-inset-cap-start"
                | "column-rule-inset-cap-end"
                | "column-rule-inset-junction-start"
                | "column-rule-inset-junction-end"
                | "row-rule-inset-cap-start"
                | "row-rule-inset-cap-end"
                | "row-rule-inset-junction-start"
                | "row-rule-inset-junction-end"
        ),
        "rule-inset-cap" => matches!(
            longhand,
            "column-rule-inset-cap-start" | "column-rule-inset-cap-end" | "row-rule-inset-cap-start" | "row-rule-inset-cap-end"
        ),
        "rule-inset-junction" => matches!(
            longhand,
            "column-rule-inset-junction-start"
                | "column-rule-inset-junction-end"
                | "row-rule-inset-junction-start"
                | "row-rule-inset-junction-end"
        ),
        "rule-inset-start" => matches!(
            longhand,
            "column-rule-inset-cap-start"
                | "column-rule-inset-junction-start"
                | "row-rule-inset-cap-start"
                | "row-rule-inset-junction-start"
        ),
        "rule-inset-end" => matches!(
            longhand,
            "column-rule-inset-cap-end"
                | "column-rule-inset-junction-end"
                | "row-rule-inset-cap-end"
                | "row-rule-inset-junction-end"
        ),
        "column-rule-inset-start" => matches!(longhand, "column-rule-inset-cap-start" | "column-rule-inset-junction-start"),
        "column-rule-inset-end" => matches!(longhand, "column-rule-inset-cap-end" | "column-rule-inset-junction-end"),
        "row-rule-inset-start" => matches!(longhand, "row-rule-inset-cap-start" | "row-rule-inset-junction-start"),
        "row-rule-inset-end" => matches!(longhand, "row-rule-inset-cap-end" | "row-rule-inset-junction-end"),
        // margin, padding, border, border-top, background, outline, ...
        _ => longhand.strip_prefix(name).is_some_and(|rest| rest.starts_with('-')) || (name == "border" && longhand.starts_with("border-")),
    }
}

/// Keywords of the `animation` shorthand that are not the animation's name.
const ANIMATION_KEYWORDS: &[&str] = &[
    "none", "forwards", "backwards", "both", "normal", "reverse", "alternate", "alternate-reverse", "running", "paused",
    "infinite", "linear", "ease", "ease-in", "ease-out", "ease-in-out", "step-start", "step-end", "initial", "inherit", "unset",
];

pub const ANIMATION_LONGHANDS: [&str; 8] = [
    "animation-name", "animation-duration", "animation-timing-function", "animation-delay", "animation-iteration-count",
    "animation-direction", "animation-fill-mode", "animation-play-state",
];

pub const TRANSITION_LONGHANDS: [&str; 5] = ["transition-property", "transition-duration", "transition-timing-function", "transition-delay", "transition-behavior"];

fn ident(s: &str) -> CV {
    CV::Token(Token::Ident(s.into()))
}

/// Join one value per list entry with commas.
fn join(items: Vec<Vec<CV>>) -> Vec<CV> {
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
        }
        out.extend(item);
    }
    out
}

/// `animation: fade 1s ease 2s forwards, spin 3s infinite` into the eight
/// longhand lists, in the order of [`ANIMATION_LONGHANDS`] (CSS Animations 1,
/// section 3.10).
pub fn expand_animation(value: &[CV]) -> [Vec<CV>; 8] {
    let mut lists: [Vec<Vec<CV>>; 8] = Default::default();
    for part in split_list(value) {
        let mut slots: [Option<Vec<CV>>; 8] = Default::default();
        for v in non_ws(part) {
            let one = vec![v.clone()];
            let word = v.ident().map(str::to_ascii_lowercase);
            // A plain number (`0` too) is the iteration count: a <time>
            // in the shorthand needs its unit (CSS Animations 1 section 3.9).
            let slot = if !matches!(v, CV::Token(Token::Number(..))) && parse_time(&one).is_some() {
                if slots[1].is_none() { 1 } else { 3 }
            } else if Easing::parse(&one).is_some() && slots[2].is_none() {
                2
            } else if matches!(v, CV::Token(Token::Number(..))) || word.as_deref() == Some("infinite") {
                4
            } else if matches!(word.as_deref(), Some("normal" | "reverse" | "alternate" | "alternate-reverse")) && slots[5].is_none() {
                5
            } else if matches!(word.as_deref(), Some("none" | "forwards" | "backwards" | "both")) && slots[6].is_none() {
                6
            } else if matches!(word.as_deref(), Some("running" | "paused")) && slots[7].is_none() {
                7
            } else if matches!(v, CV::Token(Token::Str(_))) || word.as_deref().is_some_and(|w| !ANIMATION_KEYWORDS.contains(&w)) {
                0
            } else {
                continue;
            };
            slots[slot] = Some(one);
        }
        let defaults = ["none", "auto", "ease", "0s", "1", "normal", "none", "running"];
        for (i, slot) in slots.into_iter().enumerate() {
            let v = slot.unwrap_or_else(|| match defaults[i] {
                "0s" => vec![CV::Token(Token::Dimension(0.0, "s".into()))],
                "1" => vec![CV::Token(Token::Number(1.0, true))],
                d => vec![ident(d)],
            });
            lists[i].push(v);
        }
    }
    lists.map(join)
}

/// `transition: opacity .3s ease-in, transform 1s 200ms` into the five
/// longhand lists, in the order of [`TRANSITION_LONGHANDS`].
pub fn expand_transition(value: &[CV]) -> [Vec<CV>; 5] {
    let mut lists: [Vec<Vec<CV>>; 5] = Default::default();
    for part in split_list(value) {
        let mut slots: [Option<Vec<CV>>; 5] = Default::default();
        for v in non_ws(part) {
            let one = vec![v.clone()];
            let slot = if parse_time(&one).is_some() {
                if slots[1].is_none() { 1 } else { 3 }
            } else if Easing::parse(&one).is_some() && slots[2].is_none() {
                2
            } else if v.ident().is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "normal" | "allow-discrete")) && slots[4].is_none() {
                4
            } else if v.ident().is_some_and(|w| !matches!(w.to_ascii_lowercase().as_str(), "normal" | "allow-discrete")) && slots[0].is_none() {
                0
            } else {
                continue;
            };
            slots[slot] = Some(one);
        }
        let defaults = ["all", "0s", "ease", "0s", "normal"];
        for (i, slot) in slots.into_iter().enumerate() {
            lists[i].push(slot.unwrap_or_else(|| if defaults[i] == "0s" { vec![CV::Token(Token::Dimension(0.0, "s".into()))] } else { vec![ident(defaults[i])] }));
        }
    }
    lists.map(join)
}

// ----- Interpolation (CSS Values 4 section 3, CSS Transitions 1 section 5) -----------------------

fn num(n: f64) -> CV {
    CV::Token(Token::Number(n as f32, false))
}

fn mix_f(a: f32, b: f32, t: f64) -> f32 {
    (a as f64 + (b as f64 - a as f64) * t) as f32
}

/// Two colours mixed in premultiplied sRGB.
pub fn mix_colors(a: values::Color, b: values::Color, t: f64) -> values::Color {
    let (aa, ba) = (a.a as f64 / 255.0, b.a as f64 / 255.0);
    let alpha = aa + (ba - aa) * t;
    if alpha <= 0.0 {
        return values::Color::TRANSPARENT;
    }
    let clamped_alpha = alpha.min(1.0);
    let channel = |x: u8, y: u8| ((x as f64 * aa * (1.0 - t) + y as f64 * ba * t) / clamped_alpha).round().clamp(0.0, 255.0) as u8;
    values::Color { r: channel(a.r, b.r), g: channel(a.g, b.g), b: channel(a.b, b.b), a: (clamped_alpha * 255.0).round().clamp(0.0, 255.0) as u8 }
}

/// Two colours added in premultiplied sRGB (Web Animations / CSS Color 4).
pub fn add_colors(a: values::Color, b: values::Color) -> values::Color {
    let (aa, ba) = (a.a as f64 / 255.0, b.a as f64 / 255.0);
    let alpha = (aa + ba).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return values::Color::TRANSPARENT;
    }
    let channel = |x: u8, y: u8| ((x as f64 * aa + y as f64 * ba) / alpha).round().clamp(0.0, 255.0) as u8;
    values::Color { r: channel(a.r, b.r), g: channel(a.g, b.g), b: channel(a.b, b.b), a: (alpha * 255.0).round().clamp(0.0, 255.0) as u8 }
}

/// A colour as `rgba(r, g, b, a)` component values.
pub fn color_value(c: values::Color) -> CV {
    let mut args = Vec::new();
    // The alpha rounded to three decimals, as the computed colours of
    // other properties are written (`cssom`).
    let alpha = (c.a as f64 / 255.0 * 1000.0).round() / 1000.0;
    for (i, n) in [c.r as f64, c.g as f64, c.b as f64, alpha].into_iter().enumerate() {
        if i > 0 {
            args.push(CV::Token(Token::Comma));
            args.push(CV::Token(Token::Whitespace));
        }
        args.push(num(n));
    }
    CV::Function { name: "rgba".into(), values: args }
}

fn as_color(v: &CV) -> Option<values::Color> {
    match v {
        CV::Token(Token::Ident(_) | Token::Hash(..)) | CV::Function { .. } => match parse_color(std::slice::from_ref(v))? {
            ColorValue::Color(c) => Some(c),
            ColorValue::CurrentColor => None,
        },
        _ => None,
    }
}

fn is_non_legacy_color_cv(v: &CV) -> bool {
    match v {
        CV::Function { name, values } => {
            let low = name.to_ascii_lowercase();
            matches!(low.as_str(), "color" | "lab" | "lch" | "oklab" | "oklch" | "color-mix" | "alpha" | "color-layers")
                || values
                    .iter()
                    .any(|x| x.ident().is_some_and(|w| w.eq_ignore_ascii_case("none") || w.eq_ignore_ascii_case("from")))
        }
        _ => false,
    }
}

fn mix_rich_oklab(a: &CV, b: &CV, t: f64) -> Option<CV> {
    let ra = crate::color::parse_rich(a, values::Color::TRANSPARENT)?.to_space(crate::color::Space::Oklab);
    let rb = crate::color::parse_rich(b, values::Color::TRANSPARENT)?.to_space(crate::color::Space::Oklab);
    let (mut aa_opt, mut ba_opt) = (ra.alpha, rb.alpha);
    if aa_opt.is_nan() {
        aa_opt = ba_opt;
    }
    if ba_opt.is_nan() {
        ba_opt = aa_opt;
    }
    let both_alpha_missing = aa_opt.is_nan();
    let aa = if both_alpha_missing { 1.0 } else { aa_opt };
    let ba = if both_alpha_missing { 1.0 } else { ba_opt };
    let alpha_num = (aa + (ba - aa) * t).clamp(0.0, 1.0);
    let mut c = [0.0f64; 3];
    for i in 0..3 {
        let ca = if ra.c[i].is_nan() { rb.c[i] } else { ra.c[i] };
        let cb = if rb.c[i].is_nan() { ra.c[i] } else { rb.c[i] };
        if ca.is_nan() && cb.is_nan() {
            c[i] = f64::NAN;
        } else if alpha_num <= 0.0 {
            c[i] = 0.0;
        } else {
            let v = (ca * aa * (1.0 - t) + cb * ba * t) / alpha_num;
            c[i] = if i == 0 { v.clamp(0.0, 1.0) } else { v };
        }
    }
    let alpha = if both_alpha_missing { f64::NAN } else { alpha_num };
    let mixed = crate::color::Rich { space: crate::color::Space::Oklab, c, alpha };
    let css = crate::color::to_css_computed(mixed);
    slop_css::parse_declarations(&format!("x: {css}"))
        .pop()
        .and_then(|d| d.value.into_iter().find(|v| !matches!(v, CV::Token(Token::Whitespace))))
}

fn is_color_cv(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(_) | Token::Hash(..)) | CV::Function { .. } => parse_color(std::slice::from_ref(v)).is_some(),
        _ => false,
    }
}

fn color_mix_cv(a: &CV, b: &CV, t: f64) -> CV {
    let p2 = (t * 100.0).clamp(0.0, 100.0);
    let p1 = (100.0 - p2).clamp(0.0, 100.0);
    if p2 <= 0.0 {
        return a.clone();
    }
    if p2 >= 100.0 {
        return b.clone();
    }
    let ws = || CV::Token(Token::Whitespace);
    CV::Function {
        name: "color-mix".into(),
        values: vec![
            CV::Token(Token::Ident("in".into())),
            ws(),
            CV::Token(Token::Ident("srgb".into())),
            CV::Token(Token::Comma),
            ws(),
            a.clone(),
            ws(),
            CV::Token(Token::Percentage(p1 as f32)),
            CV::Token(Token::Comma),
            ws(),
            b.clone(),
            ws(),
            CV::Token(Token::Percentage(p2 as f32)),
        ],
    }
}

/// A dimension, percentage, plain zero or math function: something `calc()` can mix.
fn is_quantity(v: &CV) -> bool {
    match v {
        CV::Token(Token::Dimension(..) | Token::Percentage(_)) => true,
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        CV::Function { name, .. } => crate::syntax::is_math_name(name),
        _ => false,
    }
}

pub(crate) fn mix_item(a: &CV, b: &CV, t: f64, integer: bool) -> Option<CV> {
    if a == b {
        return Some(a.clone());
    }
    use Token::*;
    let out = match (a, b) {
        (CV::Token(Number(x, _)), CV::Token(Number(y, _))) => {
            let n = mix_f(*x, *y, t);
            // CSS Values 4 §3.1: integers round halfway towards +∞.
            let v = if integer { ((n as f64) + 0.5).floor() as f32 } else { n };
            CV::Token(Number(v, integer))
        }
        (CV::Token(Percentage(x)), CV::Token(Percentage(y))) => CV::Token(Percentage(mix_f(*x, *y, t))),
        (CV::Token(Dimension(x, u)), CV::Token(Dimension(y, v))) if u.eq_ignore_ascii_case(v) => CV::Token(Dimension(mix_f(*x, *y, t), u.clone())),
        // A unitless zero is a zero of the other side's unit.
        (CV::Token(Number(x, _)), CV::Token(Dimension(y, u))) if *x == 0.0 => CV::Token(Dimension(mix_f(0.0, *y, t), u.clone())),
        (CV::Token(Dimension(x, u)), CV::Token(Number(y, _))) if *y == 0.0 => CV::Token(Dimension(mix_f(*x, 0.0, t), u.clone())),
        (CV::Token(Number(x, _)), CV::Token(Percentage(y))) if *x == 0.0 => CV::Token(Percentage(mix_f(0.0, *y, t))),
        (CV::Token(Percentage(x)), CV::Token(Number(y, _))) if *y == 0.0 => CV::Token(Percentage(mix_f(*x, 0.0, t))),
        // Unitless zero paired with a math function (e.g. `calc()`): avoid invalid `0 + <length>`.
        (CV::Token(Number(x, _)), _) if *x == 0.0 && is_quantity(b) => {
            let ws = || CV::Token(Whitespace);
            CV::Function { name: "calc".into(), values: vec![b.clone(), ws(), CV::Token(Delim('*')), ws(), num(t)] }
        }
        (_, CV::Token(Number(y, _))) if *y == 0.0 && is_quantity(a) => {
            let ws = || CV::Token(Whitespace);
            CV::Function { name: "calc".into(), values: vec![a.clone(), ws(), CV::Token(Delim('*')), ws(), num(1.0 - t)] }
        }
        _ if is_quantity(a) && is_quantity(b) => {
            // Different units: let calc() add them up.
            let ws = || CV::Token(Whitespace);
            CV::Function {
                name: "calc".into(),
                values: vec![a.clone(), ws(), CV::Token(Delim('*')), ws(), num(1.0 - t), ws(), CV::Token(Delim('+')), ws(), b.clone(), ws(), CV::Token(Delim('*')), ws(), num(t)],
            }
        }
        _ => {
            if is_color_cv(a) && is_color_cv(b) {
                if values::mentions_currentcolor(a)
                    || values::mentions_currentcolor(b)
                    || values::mentions_accentcolor(a)
                    || values::mentions_accentcolor(b)
                {
                    return Some(color_mix_cv(a, b, t));
                }
                if is_non_legacy_color_cv(a) || is_non_legacy_color_cv(b) {
                    if let Some(mixed) = mix_rich_oklab(a, b, t) {
                        return Some(mixed);
                    }
                }
                if let (Some(x), Some(y)) = (as_color(a), as_color(b)) {
                    return Some(color_value(mix_colors(x, y, t)));
                }
            }
            match (a, b) {
                (CV::Function { name: n, values: x }, CV::Function { name: m, values: y }) if n.eq_ignore_ascii_case(m) => {
                    CV::Function { name: n.clone(), values: mix_list(x, y, t, integer)? }
                }
                _ => return None,
            }
        }
    };
    Some(out)
}

/// Mix two lists item by item; they must have the same shape.
pub(crate) fn mix_list(a: &[CV], b: &[CV], t: f64, integer: bool) -> Option<Vec<CV>> {
    let (x, y) = (non_ws(a), non_ws(b));
    if x.len() != y.len() {
        return None;
    }
    let mut out = Vec::with_capacity(x.len() * 2);
    for (i, (p, q)) in x.into_iter().zip(y).enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(mix_item(p, q, t, integer)?);
    }
    Some(out)
}

/// Properties whose `none` is a list of neutral functions or shadows.
fn none_is_neutral(property: &str) -> bool {
    matches!(property, "transform" | "rotate" | "scale" | "translate" | "filter" | "backdrop-filter" | "box-shadow" | "text-shadow")
}

/// The value that changes nothing, shaped like `like`: zeros of the same
/// units, ones for scales, transparent shadows (CSS Transforms 1 section 9,
/// CSS Backgrounds 3 section 7.2, Filter Effects 1 section 13).
fn neutral(like: &[CV], scale: bool) -> Vec<CV> {
    like.iter()
        .map(|v| match v {
            CV::Token(Token::Number(..)) => num(if scale { 1.0 } else { 0.0 }),
            CV::Token(Token::Percentage(_)) => CV::Token(Token::Percentage(if scale { 100.0 } else { 0.0 })),
            CV::Token(Token::Dimension(_, u)) => CV::Token(Token::Dimension(0.0, u.clone())),
            CV::Function { .. } if as_color(v).is_some() => CV::Token(Token::Ident("transparent".into())),
            CV::Function { name, values } => {
                let lower = name.to_ascii_lowercase();
                if lower == "matrix" {
                    let mut out = Vec::new();
                    for (i, n) in [1.0, 0.0, 0.0, 1.0, 0.0, 0.0].into_iter().enumerate() {
                        if i > 0 {
                            out.push(CV::Token(Token::Comma));
                        }
                        out.push(num(n));
                    }
                    return CV::Function { name: name.clone(), values: out };
                }
                let scale = lower.starts_with("scale") || matches!(lower.as_str(), "brightness" | "contrast" | "saturate" | "opacity");
                CV::Function { name: name.clone(), values: neutral(values, scale) }
            }
            CV::Token(Token::Ident(_) | Token::Hash(..)) if as_color(v).is_some() => CV::Token(Token::Ident("transparent".into())),
            other => other.clone(),
        })
        .collect()
}

fn is_none(v: &[CV]) -> bool {
    values::keyword(v).as_deref() == Some("none")
}

/// Function names of a list made only of functions.
fn function_names(v: &[CV]) -> Option<Vec<String>> {
    non_ws(v)
        .into_iter()
        .map(|f| match f {
            CV::Function { name, .. } => Some(name.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// The value of `property` a fraction `t` of the way from `from` to `to`,
/// or `None` if the two cannot be interpolated (CSS Values 4 section 3).
fn is_sizing_property(property: &str) -> bool {
    matches!(
        property,
        "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "inline-size"
            | "block-size"
            | "min-inline-size"
            | "min-block-size"
            | "max-inline-size"
            | "max-block-size"
            | "flex-basis"
    )
}

enum CalcSizeOperand {
    /// `calc-size(<basis_kw>, <expr>)` (or promoted keyword).
    Keyword(String, Vec<CV>),
    /// `calc-size(any, <expr>)`, concrete-basis `calc-size(<len-pct>, <expr>)`, or plain `<length-percentage>` / math fn.
    Any(Vec<CV>, bool),
}

fn has_calc_size(vs: &[CV]) -> bool {
    vs.iter().any(|v| matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("calc-size")))
}

fn substitute_size_in_cv(expr: &[CV], replacement: &[CV]) -> Vec<CV> {
    let rep_non_ws = non_ws(replacement);
    let mut out = Vec::with_capacity(expr.len());
    for cv in expr {
        match cv {
            CV::Token(Token::Ident(id)) if id.eq_ignore_ascii_case("size") => {
                if let [single] = rep_non_ws.as_slice() {
                    if matches!(single, CV::Token(Token::Dimension(..) | Token::Percentage(_) | Token::Number(..) | Token::Ident(_))) {
                        out.push((*single).clone());
                        continue;
                    }
                }
                out.push(CV::Block { open: '(', values: replacement.to_vec() });
            }
            CV::Block { open, values } => {
                out.push(CV::Block { open: *open, values: substitute_size_in_cv(values, replacement) });
            }
            CV::Function { name, values } if !name.eq_ignore_ascii_case("calc-size") => {
                out.push(CV::Function { name: name.clone(), values: substitute_size_in_cv(values, replacement) });
            }
            other => out.push(other.clone()),
        }
    }
    out
}

fn parse_calc_size_operand(property: &str, vals: &[CV], promote_keywords: bool) -> Option<CalcSizeOperand> {
    let allow_auto = !property.starts_with("max-");
    let allow_content = property == "flex-basis";
    let items = non_ws(vals);
    let [v] = items.as_slice() else { return None };
    match v {
        CV::Function { name, values } if name.eq_ignore_ascii_case("calc-size") => {
            let parts: Vec<&[CV]> = values.split(|x| *x == CV::Token(Token::Comma)).collect();
            if parts.len() != 2 {
                return None;
            }
            let b_items = non_ws(parts[0]);
            let [b] = b_items.as_slice() else { return None };
            let mut expr: Vec<CV> = parts[1].to_vec();
            slop_css::parser::trim_whitespace(&mut expr);
            match b {
                CV::Token(Token::Ident(w)) => {
                    let low = w.to_ascii_lowercase();
                    match low.as_str() {
                        "any" => Some(CalcSizeOperand::Any(expr, true)),
                        "auto" if allow_auto => Some(CalcSizeOperand::Keyword(low, expr)),
                        "content" if allow_content => Some(CalcSizeOperand::Keyword(low, expr)),
                        "min-content" | "max-content" | "fit-content" | "stretch" => Some(CalcSizeOperand::Keyword(low, expr)),
                        "-webkit-fill-available" => Some(CalcSizeOperand::Keyword("stretch".into(), expr)),
                        _ => None,
                    }
                }
                CV::Function { name: inner_name, .. } if inner_name.eq_ignore_ascii_case("calc-size") => {
                    match parse_calc_size_operand(property, std::slice::from_ref(*b), false)? {
                        CalcSizeOperand::Keyword(kw, inner_expr) => {
                            Some(CalcSizeOperand::Keyword(kw, substitute_size_in_cv(&expr, &inner_expr)))
                        }
                        CalcSizeOperand::Any(inner_expr, _) => {
                            Some(CalcSizeOperand::Any(substitute_size_in_cv(&expr, &inner_expr), true))
                        }
                    }
                }
                CV::Token(Token::Number(..)) => None,
                CV::Token(Token::Dimension(..) | Token::Percentage(_)) | CV::Function { .. } => {
                    Some(CalcSizeOperand::Any(substitute_size_in_cv(&expr, std::slice::from_ref(*b)), true))
                }
                _ => None,
            }
        }
        CV::Token(Token::Ident(w)) if promote_keywords => {
            let low = w.to_ascii_lowercase();
            let kw = match low.as_str() {
                "auto" if allow_auto => "auto",
                "initial" | "unset" if allow_auto => "auto",
                "content" if allow_content => "content",
                "min-content" => "min-content",
                "max-content" => "max-content",
                "fit-content" => "fit-content",
                "stretch" | "-webkit-fill-available" => "stretch",
                _ => return None,
            };
            Some(CalcSizeOperand::Keyword(kw.into(), vec![CV::Token(Token::Ident("size".into()))]))
        }
        CV::Token(Token::Dimension(..) | Token::Percentage(_)) => Some(CalcSizeOperand::Any(vec![(*v).clone()], false)),
        CV::Token(Token::Number(n, _)) if *n == 0.0 => Some(CalcSizeOperand::Any(vec![CV::Token(Token::Dimension(0.0, "px".into()))], false)),
        CV::Function { name, .. } if crate::syntax::is_math_name(name) => Some(CalcSizeOperand::Any(vec![(*v).clone()], false)),
        _ => None,
    }
}

fn unify_calc_size_operands(a: CalcSizeOperand, b: CalcSizeOperand) -> Option<(String, Vec<CV>, Vec<CV>)> {
    match (a, b) {
        (CalcSizeOperand::Keyword(b1, e1), CalcSizeOperand::Keyword(b2, e2)) => {
            if b1 != b2 {
                return None;
            }
            Some((b1, e1, e2))
        }
        (CalcSizeOperand::Keyword(b1, e1), CalcSizeOperand::Any(e2, _)) => Some((b1, e1, e2)),
        (CalcSizeOperand::Any(e1, _), CalcSizeOperand::Keyword(b2, e2)) => Some((b2, e1, e2)),
        (CalcSizeOperand::Any(e1, c1), CalcSizeOperand::Any(e2, c2)) if c1 || c2 => Some(("any".to_string(), e1, e2)),
        _ => None,
    }
}

fn interpolate_calc_size(property: &str, from: &[CV], to: &[CV], t: f64, allow_keywords: bool) -> Option<Vec<CV>> {
    // CSS Values 5 §10.10: when either endpoint is `calc-size()`, a sizing
    // keyword on the other endpoint is always promoted regardless of `interpolate-size`.
    let promote = allow_keywords || has_calc_size(from) || has_calc_size(to);
    let a = parse_calc_size_operand(property, from, promote)?;
    let b = parse_calc_size_operand(property, to, promote)?;
    let (basis, ea, eb) = unify_calc_size_operands(a, b)?;
    let w1 = (1.0 - t) as f32;
    let w2 = t as f32;
    let args = vec![
        CV::Token(Token::Ident(basis)),
        CV::Token(Token::Comma),
        CV::Token(Token::Whitespace),
        CV::Block { open: '(', values: ea },
        CV::Token(Token::Whitespace),
        CV::Token(Token::Delim('*')),
        CV::Token(Token::Whitespace),
        CV::Token(Token::Number(w1, false)),
        CV::Token(Token::Whitespace),
        CV::Token(Token::Delim('+')),
        CV::Token(Token::Whitespace),
        CV::Block { open: '(', values: eb },
        CV::Token(Token::Whitespace),
        CV::Token(Token::Delim('*')),
        CV::Token(Token::Whitespace),
        CV::Token(Token::Number(w2, false)),
    ];
    Some(vec![CV::Function { name: "calc-size".into(), values: args }])
}

fn compose_calc_size(property: &str, base: &[CV], val: &[CV], allow_keywords: bool) -> Option<Vec<CV>> {
    let promote = allow_keywords || has_calc_size(base) || has_calc_size(val);
    let a = parse_calc_size_operand(property, base, promote)?;
    let b = parse_calc_size_operand(property, val, promote)?;
    let (basis, ea, eb) = unify_calc_size_operands(a, b)?;
    let args = vec![
        CV::Token(Token::Ident(basis)),
        CV::Token(Token::Comma),
        CV::Token(Token::Whitespace),
        CV::Block { open: '(', values: ea },
        CV::Token(Token::Whitespace),
        CV::Token(Token::Delim('+')),
        CV::Token(Token::Whitespace),
        CV::Block { open: '(', values: eb },
    ];
    Some(vec![CV::Function { name: "calc-size".into(), values: args }])
}

fn is_discrete_only_property(property: &str) -> bool {
    matches!(property, "display" | "content-visibility" | "overlay")
}

fn is_integer_property(property: &str) -> bool {
    matches!(property, "z-index" | "order" | "column-count" | "font-weight" | "orphans" | "widows" | "line-clamp" | "-webkit-line-clamp")
}

fn is_positive_integer_property(property: &str) -> bool {
    matches!(property, "column-count" | "orphans" | "widows" | "line-clamp" | "-webkit-line-clamp")
}

fn is_non_negative_property(property: &str) -> bool {
    matches!(
        property,
        "flex-grow"
            | "flex-shrink"
            | "flex-basis"
            | "line-height"
            | "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width"
            | "outline-width"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "font-size"
            | "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "inline-size"
            | "block-size"
            | "min-inline-size"
            | "min-block-size"
            | "max-inline-size"
            | "max-block-size"
            | "row-gap"
            | "column-gap"
            | "column-width"
            | "column-height"
            | "column-rule-width"
            | "row-rule-width"
            | "perspective"
            | "stroke-width"
            | "shape-margin"
    )
}

fn clamp_property_values(property: &str, values: Vec<CV>) -> Vec<CV> {
    if matches!(property, "opacity" | "shape-image-threshold") {
        return values
            .into_iter()
            .map(|v| match v {
                CV::Token(Token::Number(n, i)) => CV::Token(Token::Number(n.clamp(0.0, 1.0), i)),
                CV::Token(Token::Percentage(p)) => CV::Token(Token::Percentage(p.clamp(0.0, 100.0))),
                other => other,
            })
            .collect();
    }
    if is_positive_integer_property(property) {
        return values
            .into_iter()
            .map(|v| match v {
                CV::Token(Token::Number(n, i)) => CV::Token(Token::Number(n.max(1.0), i)),
                other => other,
            })
            .collect();
    }
    if is_non_negative_property(property) {
        return values.into_iter().map(clamp_non_negative).collect();
    }
    values
}

pub fn interpolate(property: &str, from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    interpolate_with_keywords(property, from, to, t, false)
}

pub fn interpolate_with_keywords(property: &str, from: &[CV], to: &[CV], t: f64, allow_keywords: bool) -> Option<Vec<CV>> {
    // Non-animatable CSS properties must never interpolate.
    if property.starts_with("animation") || property.starts_with("transition") || matches!(property, "unicode-bidi" | "all") {
        return None;
    }
    if from == to {
        return Some(from.to_vec());
    }
    if is_sizing_property(property) {
        let has_cs = |vs: &[CV]| vs.iter().any(|v| matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("calc-size")));
        let has_kw = |vs: &[CV]| allow_keywords && non_ws(vs).len() == 1 && matches!(non_ws(vs)[0], CV::Token(Token::Ident(_)));
        if has_cs(from) || has_cs(to) || has_kw(from) || has_kw(to) {
            return interpolate_calc_size(property, from, to, t, allow_keywords);
        }
    }
    if property == "overflow-clip-margin" {
        return None;
    }
    if property == "visibility" {
        // Visible whenever either end is, between the ends.
        let visible = |v: &[CV]| values::keyword(v).as_deref() == Some("visible");
        if !visible(from) && !visible(to) {
            return None;
        }
        return Some(if t <= 0.0 { from.to_vec() } else if t >= 1.0 { to.to_vec() } else { vec![CV::Token(Token::Ident("visible".into()))] });
    }
    // CSS Transitions 2 §3.1: discrete special-case interpolation for `display`,
    // `content-visibility`, and `overlay` (non-`none`/non-`hidden`/`auto` for 0 < t < 1).
    if property == "display" {
        let from_none = values::keyword(from).as_deref() == Some("none");
        let to_none = values::keyword(to).as_deref() == Some("none");
        if from_none == to_none {
            return None;
        }
        return Some(if t <= 0.0 {
            from.to_vec()
        } else if t >= 1.0 {
            to.to_vec()
        } else if from_none {
            to.to_vec()
        } else {
            from.to_vec()
        });
    }
    if property == "content-visibility" {
        let from_hidden = values::keyword(from).as_deref() == Some("hidden");
        let to_hidden = values::keyword(to).as_deref() == Some("hidden");
        if from_hidden == to_hidden {
            return None;
        }
        return Some(if t <= 0.0 {
            from.to_vec()
        } else if t >= 1.0 {
            to.to_vec()
        } else if from_hidden {
            to.to_vec()
        } else {
            from.to_vec()
        });
    }
    if property == "overlay" {
        let kw_a = values::keyword(from);
        let kw_b = values::keyword(to);
        if !matches!((kw_a.as_deref(), kw_b.as_deref()), (Some("none"), Some("auto")) | (Some("auto"), Some("none"))) {
            return None;
        }
        return Some(if t <= 0.0 {
            from.to_vec()
        } else if t >= 1.0 {
            to.to_vec()
        } else {
            vec![CV::Token(Token::Ident("auto".into()))]
        });
    }
    if property == "transform" {
        return crate::transform_interp::interpolate(from, to, t);
    }
    if property == "rotate" {
        return crate::transform_interp::interpolate_rotate(from, to, t);
    }
    if property == "font-size-adjust" {
        return interpolate_font_size_adjust(from, to, t);
    }
    if property == "font-weight" {
        return interpolate_font_weight(from, to, t);
    }
    if matches!(property, "font-stretch" | "font-width") {
        return interpolate_font_stretch(from, to, t);
    }
    if property == "font-style" {
        return interpolate_font_style(from, to, t);
    }
    if property == "font-variation-settings" {
        return interpolate_font_variation_settings(from, to, t);
    }
    if property == "font-palette" {
        return interpolate_font_palette(from, to, t);
    }
    if matches!(property, "box-shadow" | "text-shadow") {
        return interpolate_shadow_list(from, to, t, property == "box-shadow");
    }
    if matches!(property, "filter" | "backdrop-filter" | "-webkit-backdrop-filter") {
        return interpolate_filter_list(from, to, t);
    }
    if matches!(property, "background-position" | "mask-position") {
        return interpolate_bg_position_list(from, to, t);
    }
    if matches!(property, "background-position-x" | "background-position-y") {
        return interpolate_bg_position_axis_list(from, to, t, property == "background-position-y");
    }
    if matches!(property, "background-size" | "mask-size") {
        return interpolate_bg_size_list(from, to, t);
    }
    if matches!(
        property,
        "border-top-left-radius" | "border-top-right-radius" | "border-bottom-right-radius" | "border-bottom-left-radius"
    ) {
        return interpolate_border_radius_corner(from, to, t);
    }
    if matches!(
        property,
        "corner-top-left-shape" | "corner-top-right-shape" | "corner-bottom-right-shape" | "corner-bottom-left-shape"
    ) {
        return crate::corner_shape::interpolate(from, to, t);
    }
    if matches!(property, "border-image-slice" | "mask-border-slice") {
        return interpolate_border_image_slice(from, to, t);
    }
    if matches!(property, "border-image-width" | "mask-border-width") {
        return interpolate_border_image_width(from, to, t);
    }
    if matches!(property, "border-image-outset" | "mask-border-outset") {
        return interpolate_border_image_outset(from, to, t);
    }
    if property == "border-spacing" {
        return interpolate_border_spacing(from, to, t);
    }
    if property == "text-decoration-inset" {
        let pair = |v: &[CV]| -> Option<(CV, CV)> {
            match non_ws(v).as_slice() {
                [a] if is_length_only(a) => Some(((*a).clone(), (*a).clone())),
                [a, b] if is_length_only(a) && is_length_only(b) => Some(((*a).clone(), (*b).clone())),
                _ => None,
            }
        };
        if let (Some((ah, av)), Some((bh, bv))) = (pair(from), pair(to)) {
            let mh = mix_item(&ah, &bh, t, false)?;
            let mv = mix_item(&av, &bv, t, false)?;
            return Some(if mh == mv { vec![mh] } else { vec![mh, CV::Token(Token::Whitespace), mv] });
        }
        return None;
    }
    if property == "clip" {
        return interpolate_clip(from, to, t);
    }
    if matches!(property, "object-position" | "perspective-origin") {
        return interpolate_position_2d(from, to, t);
    }
    if property == "transform-origin" {
        return interpolate_transform_origin(from, to, t);
    }
    if property == "stroke-dasharray" {
        return interpolate_stroke_dasharray(from, to, t);
    }
    if property == "aspect-ratio" {
        return interpolate_aspect_ratio(from, to, t);
    }
    if matches!(property, "contain-intrinsic-width" | "contain-intrinsic-height") {
        return interpolate_contain_intrinsic(from, to, t);
    }
    if matches!(property, "column-rule-width" | "row-rule-width") {
        return interpolate_rule_list(from, to, t, false);
    }
    if matches!(property, "column-rule-color" | "row-rule-color") {
        return interpolate_rule_list(from, to, t, true);
    }
    if matches!(
        property,
        "column-rule-inset-cap-start"
            | "column-rule-inset-cap-end"
            | "column-rule-inset-junction-start"
            | "column-rule-inset-junction-end"
            | "row-rule-inset-cap-start"
            | "row-rule-inset-cap-end"
            | "row-rule-inset-junction-start"
            | "row-rule-inset-junction-end"
    ) {
        if values::keyword(from).as_deref() == Some("overlap-join")
            || values::keyword(to).as_deref() == Some("overlap-join")
        {
            return None;
        }
    }
    let (mut a, mut b) = (from.to_vec(), to.to_vec());
    if matches!(
        property,
        "column-rule-width"
            | "outline-width"
            | "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width"
    ) {
        let norm_line_width = |vs: &mut Vec<CV>| {
            if let Some(kw) = values::keyword(vs) {
                let px = match kw.as_str() {
                    "thin" => Some(1.0f32),
                    "medium" => Some(3.0),
                    "thick" => Some(5.0),
                    _ => None,
                };
                if let Some(w) = px {
                    *vs = vec![CV::Token(Token::Dimension(w, "px".into()))];
                }
            }
        };
        norm_line_width(&mut a);
        norm_line_width(&mut b);
    }
    if none_is_neutral(property) {
        let scale = property == "scale";
        if is_none(&a) {
            a = neutral(&b, scale);
        } else if is_none(&b) {
            b = neutral(&a, scale);
        }
        // Transform lists: the shorter one is padded with neutral functions
        // when the shared part matches function for function.
        if let (Some(x), Some(y)) = (function_names(&a), function_names(&b)) {
            let common = x.len().min(y.len());
            if x.len() != y.len() && x[..common] == y[..common] {
                let (short, long) = if x.len() < y.len() { (&mut a, &b) } else { (&mut b, &a) };
                let extra: Vec<CV> = non_ws(long)[common..].iter().map(|v| (*v).clone()).collect();
                short.push(CV::Token(Token::Whitespace));
                short.extend(neutral(&extra, scale));
            }
        }
    }
    if matches!(property, "grid-template-columns" | "grid-template-rows") {
        return interpolate_track_list(from, to, t);
    }
    if matches!(property, "shape-outside" | "clip-path") {
        return interpolate_basic_shape(from, to, t, property == "clip-path");
    }
    if property == "offset-path" {
        let has_fn = |vs: &[CV], target: &str| {
            vs.iter().any(|v| matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case(target)))
        };
        let a_shape = has_fn(&a, "shape");
        let b_shape = has_fn(&b, "shape");
        let a_path = has_fn(&a, "path");
        let b_path = has_fn(&b, "path");
        if a_path && b_path {
            let na = non_ws(&a);
            let nb = non_ws(&b);
            if let ([CV::Function { values: va, .. }], [CV::Function { values: vb, .. }]) = (na.as_slice(), nb.as_slice()) {
                return crate::shape::interpolate_svg_path_fn(va, vb, t).map(|c| vec![c]);
            }
        }
        if (a_shape && b_path) || (a_path && b_shape) || (a_shape && b_shape) {
            let norm = |vs: &mut Vec<CV>| {
                for v in vs.iter_mut() {
                    match v {
                        CV::Function { name, values } if name.eq_ignore_ascii_case("path") => {
                            if let Some(s) = crate::shape::path_fn_to_shape_cv(values) {
                                *v = s;
                            }
                        }
                        CV::Function { name, values } if name.eq_ignore_ascii_case("shape") => {
                            *values = crate::shape::normalize_shape_fill_rule(values);
                        }
                        _ => {}
                    }
                }
            };
            norm(&mut a);
            norm(&mut b);
        }
    }
    let integer = is_integer_property(property);
    mix_list(&a, &b, t, integer).map(|v| clamp_property_values(property, v))
}

#[derive(Clone)]
enum FilterOp {
    Blur(CV),
    Brightness(f32),
    Contrast(f32),
    Saturate(f32),
    Grayscale(f32),
    Sepia(f32),
    Invert(f32),
    Opacity(f32),
    HueRotate(f32),
    DropShadow {
        color: Option<CV>,
        x: CV,
        y: CV,
        blur: CV,
    },
}

impl FilterOp {
    fn kind(&self) -> u8 {
        match self {
            FilterOp::Blur(_) => 0,
            FilterOp::Brightness(_) => 1,
            FilterOp::Contrast(_) => 2,
            FilterOp::Saturate(_) => 3,
            FilterOp::Grayscale(_) => 4,
            FilterOp::Sepia(_) => 5,
            FilterOp::Invert(_) => 6,
            FilterOp::Opacity(_) => 7,
            FilterOp::HueRotate(_) => 8,
            FilterOp::DropShadow { .. } => 9,
        }
    }

    fn identity(&self) -> FilterOp {
        let zero_px = || CV::Token(Token::Dimension(0.0, "px".into()));
        match self {
            FilterOp::Blur(_) => FilterOp::Blur(zero_px()),
            FilterOp::Brightness(_) => FilterOp::Brightness(1.0),
            FilterOp::Contrast(_) => FilterOp::Contrast(1.0),
            FilterOp::Saturate(_) => FilterOp::Saturate(1.0),
            FilterOp::Grayscale(_) => FilterOp::Grayscale(0.0),
            FilterOp::Sepia(_) => FilterOp::Sepia(0.0),
            FilterOp::Invert(_) => FilterOp::Invert(0.0),
            FilterOp::Opacity(_) => FilterOp::Opacity(1.0),
            FilterOp::HueRotate(_) => FilterOp::HueRotate(0.0),
            FilterOp::DropShadow { color, .. } => FilterOp::DropShadow {
                color: color.as_ref().map(|_| CV::Token(Token::Ident("transparent".into()))),
                x: zero_px(),
                y: zero_px(),
                blur: zero_px(),
            },
        }
    }
}

fn parse_filter_list(v: &[CV]) -> Option<Vec<FilterOp>> {
    fn parse_amount(args: &[CV], clamp_unit: bool) -> Option<f32> {
        let a = non_ws(args);
        if a.is_empty() {
            return Some(1.0);
        }
        if a.len() != 1 {
            return None;
        }
        let raw = match a[0] {
            CV::Token(Token::Number(n, _)) => *n,
            CV::Token(Token::Percentage(p)) => *p / 100.0,
            CV::Function { .. } => {
                let (n, unit) = values::fold_constant_ctx(a[0], &values::NO_CTX)?;
                if unit == "%" { n / 100.0 } else if unit.is_empty() { n } else { return None }
            }
            _ => return None,
        };
        Some(if clamp_unit { raw.clamp(0.0, 1.0) } else { raw.max(0.0) })
    }
    if is_none(v) {
        return Some(Vec::new());
    }
    let items = non_ws(v);
    if items.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            CV::Token(Token::Url(_)) => return None,
            CV::Function { name, values: args } => {
                let lower = name.to_ascii_lowercase();
                if lower == "url" {
                    return None;
                }
                let op = match lower.as_str() {
                    "blur" => {
                        let a = non_ws(args);
                        if a.is_empty() {
                            FilterOp::Blur(CV::Token(Token::Dimension(0.0, "px".into())))
                        } else if a.len() == 1 {
                            let len = match a[0] {
                                CV::Token(Token::Number(n, _)) if *n == 0.0 => CV::Token(Token::Dimension(0.0, "px".into())),
                                other => other.clone(),
                            };
                            FilterOp::Blur(len)
                        } else {
                            return None;
                        }
                    }
                    "brightness" => FilterOp::Brightness(parse_amount(args, false)?),
                    "contrast" => FilterOp::Contrast(parse_amount(args, false)?),
                    "saturate" => FilterOp::Saturate(parse_amount(args, false)?),
                    "grayscale" => FilterOp::Grayscale(parse_amount(args, true)?),
                    "sepia" => FilterOp::Sepia(parse_amount(args, true)?),
                    "invert" => FilterOp::Invert(parse_amount(args, true)?),
                    "opacity" => FilterOp::Opacity(parse_amount(args, true)?),
                    "hue-rotate" => {
                        let a = non_ws(args);
                        if a.is_empty() {
                            FilterOp::HueRotate(0.0)
                        } else if a.len() == 1 {
                            let deg = match a[0] {
                                CV::Token(Token::Number(n, _)) if *n == 0.0 => 0.0,
                                other => values::parse_angle(other)?,
                            };
                            FilterOp::HueRotate(deg)
                        } else {
                            return None;
                        }
                    }
                    "drop-shadow" => {
                        let a = non_ws(args);
                        let mut color = None;
                        let mut lens = Vec::with_capacity(3);
                        for tok in a {
                            if is_color_cv(tok) {
                                if color.is_some() {
                                    return None;
                                }
                                color = Some(tok.clone());
                            } else {
                                let len = match tok {
                                    CV::Token(Token::Number(n, _)) if *n == 0.0 => CV::Token(Token::Dimension(0.0, "px".into())),
                                    other => (*other).clone(),
                                };
                                lens.push(len);
                            }
                        }
                        if lens.len() < 2 || lens.len() > 3 {
                            return None;
                        }
                        let blur = lens.get(2).cloned().unwrap_or_else(|| CV::Token(Token::Dimension(0.0, "px".into())));
                        FilterOp::DropShadow { color, x: lens[0].clone(), y: lens[1].clone(), blur }
                    }
                    _ => return None,
                };
                out.push(op);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn clamp_non_neg_len(v: CV) -> CV {
    match v {
        CV::Token(Token::Dimension(n, u)) if n < 0.0 => CV::Token(Token::Dimension(0.0, u)),
        other => other,
    }
}

/// Interpolate CSS `filter` and `backdrop-filter` lists (Filter Effects 1 §13,
/// Filter Effects 2 §3). Handles `none` padding with identity operations,
/// mismatched-length lists with matching prefixes, default omitted arguments,
/// `<number>`/`<percentage>` unification, angle unit conversion, `drop-shadow()`
/// color + offset + blur interpolation, range clamping, and discrete fallback
/// when lists contain `url()` or mismatching function types.
fn interpolate_filter_list(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let mut a = parse_filter_list(from)?;
    let mut b = parse_filter_list(to)?;
    if a.is_empty() && b.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let common = a.len().min(b.len());
    for i in 0..common {
        if a[i].kind() != b[i].kind() {
            return None;
        }
    }
    if a.len() < b.len() {
        for op in &b[common..] {
            a.push(op.identity());
        }
    } else if b.len() < a.len() {
        for op in &a[common..] {
            b.push(op.identity());
        }
    }

    let mut out = Vec::with_capacity(a.len() * 2);
    for (i, (oa, ob)) in a.iter().zip(b.iter()).enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        let cv = match (oa, ob) {
            (FilterOp::Blur(la), FilterOp::Blur(lb)) => {
                let m = clamp_non_neg_len(mix_item(la, lb, t, false)?);
                CV::Function { name: "blur".into(), values: vec![m] }
            }
            (FilterOp::Brightness(x), FilterOp::Brightness(y)) => {
                CV::Function { name: "brightness".into(), values: vec![num((mix_f(*x, *y, t) as f64).max(0.0))] }
            }
            (FilterOp::Contrast(x), FilterOp::Contrast(y)) => {
                CV::Function { name: "contrast".into(), values: vec![num((mix_f(*x, *y, t) as f64).max(0.0))] }
            }
            (FilterOp::Saturate(x), FilterOp::Saturate(y)) => {
                CV::Function { name: "saturate".into(), values: vec![num((mix_f(*x, *y, t) as f64).max(0.0))] }
            }
            (FilterOp::Grayscale(x), FilterOp::Grayscale(y)) => {
                CV::Function { name: "grayscale".into(), values: vec![num((mix_f(*x, *y, t) as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Sepia(x), FilterOp::Sepia(y)) => {
                CV::Function { name: "sepia".into(), values: vec![num((mix_f(*x, *y, t) as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Invert(x), FilterOp::Invert(y)) => {
                CV::Function { name: "invert".into(), values: vec![num((mix_f(*x, *y, t) as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Opacity(x), FilterOp::Opacity(y)) => {
                CV::Function { name: "opacity".into(), values: vec![num((mix_f(*x, *y, t) as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::HueRotate(x), FilterOp::HueRotate(y)) => {
                CV::Function { name: "hue-rotate".into(), values: vec![CV::Token(Token::Dimension(mix_f(*x, *y, t), "deg".into()))] }
            }
            (
                FilterOp::DropShadow { color: ca, x: xa, y: ya, blur: ba },
                FilterOp::DropShadow { color: cb, x: xb, y: yb, blur: bb },
            ) => {
                let mx = mix_item(xa, xb, t, false)?;
                let my = mix_item(ya, yb, t, false)?;
                let mb = clamp_non_neg_len(mix_item(ba, bb, t, false)?);
                let mut vals = Vec::with_capacity(7);
                if let (Some(c1), Some(c2)) = (ca, cb) {
                    vals.push(mix_item(c1, c2, t, false)?);
                    vals.push(CV::Token(Token::Whitespace));
                } else if ca.is_some() || cb.is_some() {
                    return None;
                }
                vals.push(mx);
                vals.push(CV::Token(Token::Whitespace));
                vals.push(my);
                vals.push(CV::Token(Token::Whitespace));
                vals.push(mb);
                CV::Function { name: "drop-shadow".into(), values: vals }
            }
            _ => return None,
        };
        out.push(cv);
    }
    Some(out)
}

/// Compose CSS `filter` / `backdrop-filter` lists for `animation-composition`:
/// `add` concatenates the lists; `accumulate` adds matching filter operations
/// (using identity offset `a + b - 1` for multiplicative filters).
fn compose_filter_list(base: &[CV], val: &[CV], accumulate: bool) -> Option<Vec<CV>> {
    if is_none(base) {
        return Some(val.to_vec());
    }
    if is_none(val) {
        return Some(base.to_vec());
    }
    if !accumulate {
        let mut out = base.to_vec();
        out.push(CV::Token(Token::Whitespace));
        out.extend_from_slice(val);
        return Some(out);
    }
    let mut a = parse_filter_list(base)?;
    let mut b = parse_filter_list(val)?;
    if a.is_empty() && b.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let common = a.len().min(b.len());
    for i in 0..common {
        if a[i].kind() != b[i].kind() {
            return None;
        }
    }
    if a.len() < b.len() {
        for op in &b[common..] {
            a.push(op.identity());
        }
    } else if b.len() < a.len() {
        for op in &a[common..] {
            b.push(op.identity());
        }
    }
    let mut out = Vec::with_capacity(a.len() * 2);
    for (i, (oa, ob)) in a.iter().zip(b.iter()).enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        let cv = match (oa, ob) {
            (FilterOp::Blur(la), FilterOp::Blur(lb)) => {
                let m = clamp_non_neg_len(compose_add_item(la, lb)?);
                CV::Function { name: "blur".into(), values: vec![m] }
            }
            (FilterOp::Brightness(x), FilterOp::Brightness(y)) => {
                CV::Function { name: "brightness".into(), values: vec![num((*x as f64 + *y as f64 - 1.0).max(0.0))] }
            }
            (FilterOp::Contrast(x), FilterOp::Contrast(y)) => {
                CV::Function { name: "contrast".into(), values: vec![num((*x as f64 + *y as f64 - 1.0).max(0.0))] }
            }
            (FilterOp::Saturate(x), FilterOp::Saturate(y)) => {
                CV::Function { name: "saturate".into(), values: vec![num((*x as f64 + *y as f64 - 1.0).max(0.0))] }
            }
            (FilterOp::Grayscale(x), FilterOp::Grayscale(y)) => {
                CV::Function { name: "grayscale".into(), values: vec![num((*x as f64 + *y as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Sepia(x), FilterOp::Sepia(y)) => {
                CV::Function { name: "sepia".into(), values: vec![num((*x as f64 + *y as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Invert(x), FilterOp::Invert(y)) => {
                CV::Function { name: "invert".into(), values: vec![num((*x as f64 + *y as f64).clamp(0.0, 1.0))] }
            }
            (FilterOp::Opacity(x), FilterOp::Opacity(y)) => {
                CV::Function { name: "opacity".into(), values: vec![num((*x as f64 + *y as f64 - 1.0).clamp(0.0, 1.0))] }
            }
            (FilterOp::HueRotate(x), FilterOp::HueRotate(y)) => {
                CV::Function { name: "hue-rotate".into(), values: vec![CV::Token(Token::Dimension(*x + *y, "deg".into()))] }
            }
            (
                FilterOp::DropShadow { color: ca, x: xa, y: ya, blur: ba },
                FilterOp::DropShadow { color: cb, x: xb, y: yb, blur: bb },
            ) => {
                let mx = compose_add_item(xa, xb)?;
                let my = compose_add_item(ya, yb)?;
                let mb = clamp_non_neg_len(compose_add_item(ba, bb)?);
                let mut vals = Vec::with_capacity(7);
                if let (Some(c1), Some(c2)) = (ca, cb) {
                    vals.push(compose_add_item(c1, c2)?);
                    vals.push(CV::Token(Token::Whitespace));
                } else if ca.is_some() || cb.is_some() {
                    return None;
                }
                vals.push(mx);
                vals.push(CV::Token(Token::Whitespace));
                vals.push(my);
                vals.push(CV::Token(Token::Whitespace));
                vals.push(mb);
                CV::Function { name: "drop-shadow".into(), values: vals }
            }
            _ => return None,
        };
        out.push(cv);
    }
    Some(out)
}

/// Interpolate CSS Grid track lists (`grid-template-columns` / `grid-template-rows`,
/// CSS Grid 1 §7.2.7 / CSS Grid 2). Returns `None` when lists cannot be interpolated
/// (different track counts, mismatched `repeat()` structure, `none`, `subgrid`, etc.).
fn interpolate_track_list(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = non_ws(from);
    let b = non_ws(to);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    if is_none(from) || is_none(to) {
        return None;
    }
    if a.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("subgrid"))
        || b.first().and_then(|v| v.ident()).is_some_and(|w| w.eq_ignore_ascii_case("subgrid"))
    {
        return None;
    }
    #[derive(Clone)]
    struct Entry<'a> {
        lead_names: Option<&'a CV>,
        item: &'a CV,
    }
    fn split_entries<'a>(items: &[&'a CV]) -> (Vec<Entry<'a>>, Option<&'a CV>) {
        let mut out = Vec::new();
        let mut pending: Option<&'a CV> = None;
        for &v in items {
            if matches!(v, CV::Block { open: '[', .. }) {
                pending = Some(v);
            } else {
                out.push(Entry { lead_names: pending.take(), item: v });
            }
        }
        (out, pending)
    }
    fn mix_track_breadth(p: &CV, q: &CV, t: f64) -> Option<CV> {
        if p == q {
            return Some(p.clone());
        }
        match (p, q) {
            (CV::Token(Token::Dimension(a, ua)), CV::Token(Token::Dimension(b, ub)))
                if ua.eq_ignore_ascii_case("fr") && ub.eq_ignore_ascii_case("fr") =>
            {
                let v = ((*a as f64) + ((*b as f64) - (*a as f64)) * t).max(0.0);
                Some(CV::Token(Token::Dimension(v as f32, "fr".into())))
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("minmax") && nb.eq_ignore_ascii_case("minmax") =>
            {
                let mut pa = va.split(|v| *v == CV::Token(Token::Comma));
                let mut pb = vb.split(|v| *v == CV::Token(Token::Comma));
                let (a0, a1) = (non_ws(pa.next()?), non_ws(pa.next()?));
                let (b0, b1) = (non_ws(pb.next()?), non_ws(pb.next()?));
                let r0 = mix_track_breadth(a0.first()?, b0.first()?, t);
                let r1 = mix_track_breadth(a1.first()?, b1.first()?, t);
                if r0.is_none() && r1.is_none() {
                    return None;
                }
                let m0 = r0.unwrap_or_else(|| if t < 0.5 { (*a0.first().unwrap()).clone() } else { (*b0.first().unwrap()).clone() });
                let m1 = r1.unwrap_or_else(|| if t < 0.5 { (*a1.first().unwrap()).clone() } else { (*b1.first().unwrap()).clone() });
                Some(CV::Function {
                    name: "minmax".into(),
                    values: vec![m0, CV::Token(Token::Comma), CV::Token(Token::Whitespace), m1],
                })
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("fit-content") && nb.eq_ignore_ascii_case("fit-content") =>
            {
                let a0 = non_ws(va);
                let b0 = non_ws(vb);
                let m = mix_item(a0.first()?, b0.first()?, t, false)?;
                Some(CV::Function { name: "fit-content".into(), values: vec![m] })
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("repeat") && nb.eq_ignore_ascii_case("repeat") =>
            {
                let ca = va.iter().position(|v| *v == CV::Token(Token::Comma))?;
                let cb = vb.iter().position(|v| *v == CV::Token(Token::Comma))?;
                let ka = non_ws(&va[..ca]);
                let kb = non_ws(&vb[..cb]);
                if ka != kb {
                    return None;
                }
                let inner = interpolate_track_list(&va[ca + 1..], &vb[cb + 1..], t)?;
                let mut values = va[..ca].to_vec();
                values.push(CV::Token(Token::Comma));
                values.push(CV::Token(Token::Whitespace));
                values.extend(inner);
                Some(CV::Function { name: "repeat".into(), values })
            }
            _ => {
                // Reject `fr` vs length/percentage (not interpolable as length).
                let is_fr = |v: &CV| matches!(v, CV::Token(Token::Dimension(_, u)) if u.eq_ignore_ascii_case("fr"));
                if is_fr(p) || is_fr(q) {
                    return None;
                }
                mix_item(p, q, t, false)
            }
        }
    }
    let (ea, tail_a) = split_entries(&a);
    let (eb, tail_b) = split_entries(&b);
    if ea.len() != eb.len() {
        return None;
    }
    // Check repeat() compatibility up front: if one side is repeat(...) and the
    // other isn't, or counts differ, the whole list is non-interpolable.
    for (xa, xb) in ea.iter().zip(&eb) {
        let ra = matches!(xa.item, CV::Function { name, .. } if name.eq_ignore_ascii_case("repeat"));
        let rb = matches!(xb.item, CV::Function { name, .. } if name.eq_ignore_ascii_case("repeat"));
        if ra != rb {
            return None;
        }
    }
    let mut out = Vec::new();
    let mut any_interpolated = false;
    for (xa, xb) in ea.iter().zip(&eb) {
        if let Some(names) = if t < 0.5 { xa.lead_names } else { xb.lead_names } {
            if !out.is_empty() {
                out.push(CV::Token(Token::Whitespace));
            }
            out.push(names.clone());
        }
        let mixed = match mix_track_breadth(xa.item, xb.item, t) {
            Some(v) => {
                if xa.item != xb.item {
                    any_interpolated = true;
                }
                v
            }
            None => {
                // Repeat mismatch fails the whole list; mismatched single track
                // types (e.g. `1fr` vs `30px`) flip discretely at 0.5 while
                // sibling tracks in the list still interpolate.
                if matches!(xa.item, CV::Function { name, .. } if name.eq_ignore_ascii_case("repeat")) {
                    return None;
                }
                if t < 0.5 { xa.item.clone() } else { xb.item.clone() }
            }
        };
        if !out.is_empty() {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(mixed);
    }
    if let Some(names) = if t < 0.5 { tail_a } else { tail_b } {
        if !out.is_empty() {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(names.clone());
    }
    if !any_interpolated {
        return None;
    }
    Some(out)
}

fn clamp_non_negative(v: CV) -> CV {
    match v {
        CV::Token(Token::Dimension(n, u)) => CV::Token(Token::Dimension(n.max(0.0), u)),
        CV::Token(Token::Percentage(n)) => CV::Token(Token::Percentage(n.max(0.0))),
        CV::Token(Token::Number(n, i)) => CV::Token(Token::Number(n.max(0.0), i)),
        other => other,
    }
}

fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn lcm_usize(a: usize, b: usize) -> usize {
    if a == 0 || b == 0 {
        return 0;
    }
    (a / gcd_usize(a, b)).saturating_mul(b).min(64)
}

fn zero_like_length(v: &CV) -> CV {
    match v {
        CV::Token(Token::Dimension(_, u)) => CV::Token(Token::Dimension(0.0, u.clone())),
        CV::Token(Token::Number(_, i)) => CV::Token(Token::Number(0.0, *i)),
        _ => CV::Token(Token::Dimension(0.0, "px".into())),
    }
}

struct ParsedShadowCv {
    x: CV,
    y: CV,
    blur: Option<CV>,
    spread: Option<CV>,
    color: Option<CV>,
    inset: bool,
}

fn parse_shadow_list_cv(raw: &[CV], is_box_shadow: bool) -> Option<Vec<ParsedShadowCv>> {
    if is_none(raw) {
        return Some(Vec::new());
    }
    let max_lens = if is_box_shadow { 4 } else { 3 };
    let mut out = Vec::new();
    for layer in raw.split(|v| *v == CV::Token(Token::Comma)) {
        let items = non_ws(layer);
        if items.is_empty() {
            return None;
        }
        let mut lengths: Vec<CV> = Vec::new();
        let mut lengths_ended = false;
        let mut color: Option<CV> = None;
        let mut inset = false;
        for &item in &items {
            if item.ident().is_some_and(|i| i.eq_ignore_ascii_case("inset")) {
                if !is_box_shadow || inset {
                    return None;
                }
                if !lengths.is_empty() {
                    lengths_ended = true;
                }
                inset = true;
            } else if is_color_cv(item) || item.ident().is_some_and(|i| i.eq_ignore_ascii_case("currentcolor")) {
                if color.is_some() {
                    return None;
                }
                if !lengths.is_empty() {
                    lengths_ended = true;
                }
                color = Some(item.clone());
            } else if is_quantity(item) {
                if lengths_ended {
                    return None;
                }
                lengths.push(item.clone());
            } else {
                return None;
            }
        }
        if lengths.len() < 2 || lengths.len() > max_lens {
            return None;
        }
        out.push(ParsedShadowCv {
            x: lengths[0].clone(),
            y: lengths[1].clone(),
            blur: lengths.get(2).cloned(),
            spread: lengths.get(3).cloned(),
            color,
            inset,
        });
    }
    Some(out)
}

/// Interpolate `box-shadow` / `text-shadow` lists (CSS Backgrounds 3 §7.2):
/// pads shorter lists with transparent zero shadows matching `inset`, rejects
/// mismatched `inset` flags, and clamps blur radii to `>= 0`.
fn interpolate_shadow_list(from: &[CV], to: &[CV], t: f64, is_box_shadow: bool) -> Option<Vec<CV>> {
    let a = parse_shadow_list_cv(from, is_box_shadow)?;
    let b = parse_shadow_list_cv(to, is_box_shadow)?;
    if a.is_empty() && b.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let len = a.len().max(b.len());
    let zero_for = |like: &ParsedShadowCv| ParsedShadowCv {
        x: zero_like_length(&like.x),
        y: zero_like_length(&like.y),
        blur: like.blur.as_ref().map(zero_like_length),
        spread: like.spread.as_ref().map(zero_like_length),
        color: Some(CV::Token(Token::Ident("transparent".into()))),
        inset: like.inset,
    };
    let mut out = Vec::new();
    for i in 0..len {
        let (sa, sb);
        let (pa, pb) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (x, y),
            (Some(x), None) => {
                sb = zero_for(x);
                (x, &sb)
            }
            (None, Some(y)) => {
                sa = zero_for(y);
                (&sa, y)
            }
            (None, None) => continue,
        };
        if pa.inset != pb.inset {
            return None;
        }
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let mx = mix_item(&pa.x, &pb.x, t, false)?;
        let my = mix_item(&pa.y, &pb.y, t, false)?;
        out.push(mx);
        out.push(CV::Token(Token::Whitespace));
        out.push(my);
        let has_spread = is_box_shadow && (pa.spread.is_some() || pb.spread.is_some());
        let has_blur = has_spread || pa.blur.is_some() || pb.blur.is_some();
        if has_blur {
            let za = CV::Token(Token::Dimension(0.0, "px".into()));
            let ba = pa.blur.as_ref().unwrap_or(&za);
            let bb = pb.blur.as_ref().unwrap_or(&za);
            let mb = clamp_non_negative(mix_item(ba, bb, t, false)?);
            out.push(CV::Token(Token::Whitespace));
            out.push(mb);
        }
        if has_spread {
            let za = CV::Token(Token::Dimension(0.0, "px".into()));
            let spa = pa.spread.as_ref().unwrap_or(&za);
            let spb = pb.spread.as_ref().unwrap_or(&za);
            let ms = mix_item(spa, spb, t, false)?;
            out.push(CV::Token(Token::Whitespace));
            out.push(ms);
        }
        match (&pa.color, &pb.color) {
            (Some(ca), Some(cb)) => {
                let mc = mix_item(ca, cb, t, false)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (Some(ca), None) => {
                let cur = CV::Token(Token::Ident("currentcolor".into()));
                let mc = mix_item(ca, &cur, t, false)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (None, Some(cb)) => {
                let cur = CV::Token(Token::Ident("currentcolor".into()));
                let mc = mix_item(&cur, cb, t, false)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (None, None) => {}
        }
        if pa.inset {
            out.push(CV::Token(Token::Whitespace));
            out.push(CV::Token(Token::Ident("inset".into())));
        }
    }
    Some(out)
}

/// Compose `box-shadow` / `text-shadow` lists for `animation-composition`:
/// `add` appends `val`'s shadows to `base`; `accumulate` adds corresponding
/// shadows component-wise (padding the shorter list with transparent zero shadows).
fn compose_shadow_list(base: &[CV], val: &[CV], is_box_shadow: bool, accumulate: bool) -> Option<Vec<CV>> {
    if is_none(base) {
        return Some(val.to_vec());
    }
    if is_none(val) {
        return Some(base.to_vec());
    }
    if !accumulate {
        let mut out = base.to_vec();
        out.push(CV::Token(Token::Comma));
        out.push(CV::Token(Token::Whitespace));
        out.extend_from_slice(val);
        return Some(out);
    }
    let a = parse_shadow_list_cv(base, is_box_shadow)?;
    let b = parse_shadow_list_cv(val, is_box_shadow)?;
    if a.is_empty() && b.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let len = a.len().max(b.len());
    let zero_for = |like: &ParsedShadowCv| ParsedShadowCv {
        x: zero_like_length(&like.x),
        y: zero_like_length(&like.y),
        blur: like.blur.as_ref().map(zero_like_length),
        spread: like.spread.as_ref().map(zero_like_length),
        color: Some(CV::Token(Token::Ident("transparent".into()))),
        inset: like.inset,
    };
    let mut out = Vec::new();
    for i in 0..len {
        let (sa, sb);
        let (pa, pb) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (x, y),
            (Some(x), None) => {
                sb = zero_for(x);
                (x, &sb)
            }
            (None, Some(y)) => {
                sa = zero_for(y);
                (&sa, y)
            }
            (None, None) => continue,
        };
        if pa.inset != pb.inset {
            return None;
        }
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let mx = compose_add_item(&pa.x, &pb.x)?;
        let my = compose_add_item(&pa.y, &pb.y)?;
        out.push(mx);
        out.push(CV::Token(Token::Whitespace));
        out.push(my);
        let has_spread = is_box_shadow && (pa.spread.is_some() || pb.spread.is_some());
        let has_blur = has_spread || pa.blur.is_some() || pb.blur.is_some();
        if has_blur {
            let za = CV::Token(Token::Dimension(0.0, "px".into()));
            let ba = pa.blur.as_ref().unwrap_or(&za);
            let bb = pb.blur.as_ref().unwrap_or(&za);
            let mb = clamp_non_negative(compose_add_item(ba, bb)?);
            out.push(CV::Token(Token::Whitespace));
            out.push(mb);
        }
        if has_spread {
            let za = CV::Token(Token::Dimension(0.0, "px".into()));
            let spa = pa.spread.as_ref().unwrap_or(&za);
            let spb = pb.spread.as_ref().unwrap_or(&za);
            let ms = compose_add_item(spa, spb)?;
            out.push(CV::Token(Token::Whitespace));
            out.push(ms);
        }
        match (&pa.color, &pb.color) {
            (Some(ca), Some(cb)) => {
                let mc = compose_add_item(ca, cb)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (Some(ca), None) => {
                let cur = CV::Token(Token::Ident("currentcolor".into()));
                let mc = compose_add_item(ca, &cur)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (None, Some(cb)) => {
                let cur = CV::Token(Token::Ident("currentcolor".into()));
                let mc = compose_add_item(&cur, cb)?;
                out.push(CV::Token(Token::Whitespace));
                out.push(mc);
            }
            (None, None) => {}
        }
        if pa.inset {
            out.push(CV::Token(Token::Whitespace));
            out.push(CV::Token(Token::Ident("inset".into())));
        }
    }
    Some(out)
}

fn pos_kw_cv(kw: &str) -> CV {
    match kw {
        "left" | "top" | "x-start" | "y-start" => CV::Token(Token::Percentage(0.0)),
        "right" | "bottom" | "x-end" | "y-end" => CV::Token(Token::Percentage(100.0)),
        _ => CV::Token(Token::Percentage(50.0)),
    }
}

fn pos_from_edge_cv(kw: &str, offset: &CV) -> CV {
    if matches!(kw, "right" | "bottom" | "x-end" | "y-end") {
        if let CV::Token(Token::Percentage(p)) = offset {
            return CV::Token(Token::Percentage(100.0 - *p));
        }
        let ws = || CV::Token(Token::Whitespace);
        CV::Function {
            name: "calc".into(),
            values: vec![CV::Token(Token::Percentage(100.0)), ws(), CV::Token(Token::Delim('-')), ws(), offset.clone()],
        }
    } else {
        offset.clone()
    }
}

fn normalize_bg_position_layer(layer: &[CV]) -> Option<[CV; 2]> {
    let items = non_ws(layer);
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    let kw_of = |v: &CV| -> Option<String> {
        let w = v.ident()?.to_ascii_lowercase();
        matches!(w.as_str(), "left" | "right" | "top" | "bottom" | "center").then_some(w)
    };
    let vertical = |k: &str| matches!(k, "top" | "bottom");
    let horizontal = |k: &str| matches!(k, "left" | "right");
    let pct50 = || CV::Token(Token::Percentage(50.0));
    match items.as_slice() {
        [a] => {
            if let Some(k) = kw_of(a) {
                Some(if vertical(&k) { [pct50(), pos_kw_cv(&k)] } else { [pos_kw_cv(&k), pct50()] })
            } else if is_quantity(a) {
                Some([(*a).clone(), pct50()])
            } else {
                None
            }
        }
        [a, b] => match (kw_of(a), kw_of(b)) {
            (Some(ka), Some(kb)) => {
                if vertical(&ka) || horizontal(&kb) {
                    if (vertical(&ka) && vertical(&kb)) || (horizontal(&ka) && horizontal(&kb)) {
                        return None;
                    }
                    Some([pos_kw_cv(&kb), pos_kw_cv(&ka)])
                } else {
                    Some([pos_kw_cv(&ka), pos_kw_cv(&kb)])
                }
            }
            (Some(ka), None) if !vertical(&ka) && is_quantity(b) => Some([pos_kw_cv(&ka), (*b).clone()]),
            (None, Some(kb)) if !horizontal(&kb) && is_quantity(a) => Some([(*a).clone(), pos_kw_cv(&kb)]),
            (None, None) if is_quantity(a) && is_quantity(b) => Some([(*a).clone(), (*b).clone()]),
            _ => None,
        },
        _ => {
            let (mut x, mut y) = (pct50(), pct50());
            let mut x_set = false;
            let mut i = 0;
            while i < items.len() {
                let k = kw_of(items[i])?;
                let val = match items.get(i + 1) {
                    Some(next) if is_quantity(next) => {
                        if k == "center" {
                            return None;
                        }
                        i += 1;
                        pos_from_edge_cv(&k, next)
                    }
                    _ => pos_kw_cv(&k),
                };
                if vertical(&k) || (k == "center" && x_set) {
                    y = val;
                } else {
                    x = val;
                    x_set = true;
                }
                i += 1;
            }
            Some([x, y])
        }
    }
}

/// Interpolate `background-position` as a repeatable list of `[x, y]` pairs (CSS Backgrounds 3 §3.6).
fn interpolate_bg_position_list(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a: Option<Vec<[CV; 2]>> = from.split(|v| *v == CV::Token(Token::Comma)).map(normalize_bg_position_layer).collect();
    let b: Option<Vec<[CV; 2]>> = to.split(|v| *v == CV::Token(Token::Comma)).map(normalize_bg_position_layer).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let [ax, ay] = &a[i % a.len()];
        let [bx, by] = &b[i % b.len()];
        out.push(mix_item(ax, bx, t, false)?);
        out.push(CV::Token(Token::Whitespace));
        out.push(mix_item(ay, by, t, false)?);
    }
    Some(out)
}

/// Interpolate `background-position-x` / `background-position-y` as repeatable lists.
fn interpolate_bg_position_axis_list(from: &[CV], to: &[CV], t: f64, vertical: bool) -> Option<Vec<CV>> {
    let parse_one = |layer: &[CV]| -> Option<CV> {
        let items = non_ws(layer);
        let valid_kw = |k: &str| {
            if vertical {
                matches!(k, "top" | "bottom" | "center" | "y-start" | "y-end")
            } else {
                matches!(k, "left" | "right" | "center" | "x-start" | "x-end")
            }
        };
        match items.as_slice() {
            [a] => {
                if let Some(k) = a.ident().map(str::to_ascii_lowercase) {
                    valid_kw(&k).then(|| pos_kw_cv(&k))
                } else if is_quantity(a) {
                    Some((*a).clone())
                } else {
                    None
                }
            }
            [a, b] => {
                let k = a.ident()?.to_ascii_lowercase();
                if valid_kw(&k) && k != "center" && is_quantity(b) {
                    Some(pos_from_edge_cv(&k, b))
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let a: Option<Vec<CV>> = from.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let b: Option<Vec<CV>> = to.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(mix_item(&a[i % a.len()], &b[i % b.len()], t, false)?);
    }
    Some(out)
}

/// Interpolate `background-size` as a repeatable list (CSS Backgrounds 3 §3.9):
/// `cover`/`contain` must match identically, `auto` only matches `auto`, and
/// interpolated lengths/percentages are clamped non-negative.
fn interpolate_bg_size_list(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    enum BgSizeEntry {
        Keyword(String),
        Pair(Option<CV>, Option<CV>),
    }
    let parse_one = |layer: &[CV]| -> Option<BgSizeEntry> {
        let items = non_ws(layer);
        let one = |v: &CV| -> Option<Option<CV>> {
            if v.ident().is_some_and(|i| i.eq_ignore_ascii_case("auto")) {
                Some(None)
            } else if is_quantity(v) {
                Some(Some(v.clone()))
            } else {
                None
            }
        };
        match items.as_slice() {
            [a] if a.ident().is_some_and(|i| i.eq_ignore_ascii_case("cover") || i.eq_ignore_ascii_case("contain")) => {
                Some(BgSizeEntry::Keyword(a.ident().unwrap().to_ascii_lowercase()))
            }
            [a] => Some(BgSizeEntry::Pair(one(a)?, None)),
            [a, b] => Some(BgSizeEntry::Pair(one(a)?, one(b)?)),
            _ => None,
        }
    };
    let a: Option<Vec<BgSizeEntry>> = from.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let b: Option<Vec<BgSizeEntry>> = to.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        match (&a[i % a.len()], &b[i % b.len()]) {
            (BgSizeEntry::Keyword(ka), BgSizeEntry::Keyword(kb)) if ka == kb => {
                out.push(CV::Token(Token::Ident(ka.clone())));
            }
            (BgSizeEntry::Pair(aw, ah), BgSizeEntry::Pair(bw, bh)) => {
                if aw.is_none() && bw.is_none() && ah.is_none() && bh.is_none() {
                    out.push(CV::Token(Token::Ident("auto".into())));
                    continue;
                }
                let mw = match (aw, bw) {
                    (None, None) => CV::Token(Token::Ident("auto".into())),
                    (Some(x), Some(y)) => clamp_non_negative(mix_item(x, y, t, false)?),
                    _ => return None,
                };
                let mh = match (ah, bh) {
                    (None, None) => CV::Token(Token::Ident("auto".into())),
                    (Some(x), Some(y)) => clamp_non_negative(mix_item(x, y, t, false)?),
                    _ => return None,
                };
                out.push(mw);
                out.push(CV::Token(Token::Whitespace));
                out.push(mh);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Interpolate a `border-*-radius` corner (`<len-pct>{1,2}`), expanding a single
/// value to `[r, r]` when paired with a 2-value elliptical radius, and clamping
/// results non-negative.
fn interpolate_border_radius_corner(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = non_ws(from);
    let b = non_ws(to);
    let pair = |xs: &[&CV]| -> Option<(CV, CV)> {
        match xs {
            [r] if is_quantity(r) => Some(((*r).clone(), (*r).clone())),
            [rx, ry] if is_quantity(rx) && is_quantity(ry) => Some(((*rx).clone(), (*ry).clone())),
            _ => None,
        }
    };
    let (ax, ay) = pair(&a)?;
    let (bx, by) = pair(&b)?;
    let mx = clamp_non_negative(mix_item(&ax, &bx, t, false)?);
    let my = clamp_non_negative(mix_item(&ay, &by, t, false)?);
    if mx == my {
        Some(vec![mx])
    } else {
        Some(vec![mx, CV::Token(Token::Whitespace), my])
    }
}

fn compose_border_radius_corner(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = non_ws(base);
    let b = non_ws(val);
    let pair = |xs: &[&CV]| -> Option<(CV, CV)> {
        match xs {
            [r] if is_quantity(r) => Some(((*r).clone(), (*r).clone())),
            [rx, ry] if is_quantity(rx) && is_quantity(ry) => Some(((*rx).clone(), (*ry).clone())),
            _ => None,
        }
    };
    let (ax, ay) = pair(&a)?;
    let (bx, by) = pair(&b)?;
    let mx = clamp_non_negative(compose_add_item(&ax, &bx)?);
    let my = clamp_non_negative(compose_add_item(&ay, &by)?);
    if mx == my {
        Some(vec![mx])
    } else {
        Some(vec![mx, CV::Token(Token::Whitespace), my])
    }
}

fn expand_four_cvs(items: &[&CV]) -> Option<[CV; 4]> {
    Some(match items.len() {
        1 => [items[0].clone(), items[0].clone(), items[0].clone(), items[0].clone()],
        2 => [items[0].clone(), items[1].clone(), items[0].clone(), items[1].clone()],
        3 => [items[0].clone(), items[1].clone(), items[2].clone(), items[1].clone()],
        4 => [items[0].clone(), items[1].clone(), items[2].clone(), items[3].clone()],
        _ => return None,
    })
}

fn normalize_num_cv(cv: CV) -> CV {
    match cv {
        CV::Token(Token::Number(n, _)) => {
            let v = if n == 0.0 { 0.0 } else { n };
            CV::Token(Token::Number(v, v.fract() == 0.0))
        }
        other => other,
    }
}

fn shorten_four_cvs(vals: [CV; 4]) -> Vec<CV> {
    let [t, r, b, l] = vals.map(normalize_num_cv);
    let kept: Vec<CV> = if r == l {
        if t == b {
            if t == r { vec![t] } else { vec![t, r] }
        } else {
            vec![t, r, b]
        }
    } else {
        vec![t, r, b, l]
    };
    let mut out = Vec::with_capacity(kept.len() * 2);
    for (i, cv) in kept.into_iter().enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(cv);
    }
    out
}

fn parse_border_image_slice_sides(vals: &[CV]) -> Option<([CV; 4], bool)> {
    let mut fill = false;
    let mut sides = Vec::with_capacity(4);
    for cv in non_ws(vals) {
        if matches!(cv, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("fill")) {
            if fill {
                return None;
            }
            fill = true;
        } else {
            sides.push(cv);
        }
    }
    let four = expand_four_cvs(&sides)?;
    Some((four, fill))
}

fn interpolate_border_image_slice(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let (a, fill_a) = parse_border_image_slice_sides(from)?;
    let (b, fill_b) = parse_border_image_slice_sides(to)?;
    if fill_a != fill_b {
        return None;
    }
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let mixed = match (&a[i], &b[i]) {
            (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) => {
                let v = mix_f(*x, *y, t).max(0.0);
                CV::Token(Token::Number(v, v.fract() == 0.0))
            }
            (CV::Token(Token::Percentage(x)), CV::Token(Token::Percentage(y))) => {
                CV::Token(Token::Percentage(mix_f(*x, *y, t).max(0.0)))
            }
            _ => return None,
        };
        res.push(mixed);
    }
    let mut out = shorten_four_cvs(res.try_into().ok()?);
    if fill_a {
        out.push(CV::Token(Token::Whitespace));
        out.push(CV::Token(Token::Ident("fill".into())));
    }
    Some(out)
}

fn compose_border_image_slice(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let (a, fill_a) = parse_border_image_slice_sides(base)?;
    let (b, fill_b) = parse_border_image_slice_sides(val)?;
    if fill_a != fill_b {
        return None;
    }
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let added = match (&a[i], &b[i]) {
            (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) => {
                let v = (*x + *y).max(0.0);
                CV::Token(Token::Number(v, v.fract() == 0.0))
            }
            (CV::Token(Token::Percentage(x)), CV::Token(Token::Percentage(y))) => {
                CV::Token(Token::Percentage((*x + *y).max(0.0)))
            }
            _ => return None,
        };
        res.push(added);
    }
    let mut out = shorten_four_cvs(res.try_into().ok()?);
    if fill_a {
        out.push(CV::Token(Token::Whitespace));
        out.push(CV::Token(Token::Ident("fill".into())));
    }
    Some(out)
}

fn is_bi_len_pct(cv: &CV) -> bool {
    matches!(cv, CV::Token(Token::Dimension(..) | Token::Percentage(..)))
        || matches!(cv, CV::Function { name, .. } if crate::syntax::is_math_name(name))
}

fn is_bi_auto(cv: &CV) -> bool {
    matches!(cv, CV::Token(Token::Ident(k)) if k.eq_ignore_ascii_case("auto"))
}

fn interpolate_border_image_width(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = expand_four_cvs(&non_ws(from))?;
    let b = expand_four_cvs(&non_ws(to))?;
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let mixed = if is_bi_auto(&a[i]) && is_bi_auto(&b[i]) {
            CV::Token(Token::Ident("auto".into()))
        } else if let (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) = (&a[i], &b[i]) {
            let v = mix_f(*x, *y, t).max(0.0);
            CV::Token(Token::Number(v, v.fract() == 0.0))
        } else if is_bi_len_pct(&a[i]) && is_bi_len_pct(&b[i]) {
            clamp_non_negative(mix_item(&a[i], &b[i], t, false)?)
        } else {
            return None;
        };
        res.push(mixed);
    }
    Some(shorten_four_cvs(res.try_into().ok()?))
}

fn compose_border_image_width(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = expand_four_cvs(&non_ws(base))?;
    let b = expand_four_cvs(&non_ws(val))?;
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let added = if is_bi_auto(&a[i]) && is_bi_auto(&b[i]) {
            CV::Token(Token::Ident("auto".into()))
        } else if let (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) = (&a[i], &b[i]) {
            let v = (*x + *y).max(0.0);
            CV::Token(Token::Number(v, v.fract() == 0.0))
        } else if is_bi_len_pct(&a[i]) && is_bi_len_pct(&b[i]) {
            clamp_non_negative(compose_add_item(&a[i], &b[i])?)
        } else {
            return None;
        };
        res.push(added);
    }
    Some(shorten_four_cvs(res.try_into().ok()?))
}

fn is_bi_len(cv: &CV) -> bool {
    matches!(cv, CV::Token(Token::Dimension(..)))
        || matches!(cv, CV::Function { name, .. } if crate::syntax::is_math_name(name))
}

fn interpolate_border_image_outset(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = expand_four_cvs(&non_ws(from))?;
    let b = expand_four_cvs(&non_ws(to))?;
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let mixed = if let (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) = (&a[i], &b[i]) {
            let v = mix_f(*x, *y, t).max(0.0);
            CV::Token(Token::Number(v, v.fract() == 0.0))
        } else if is_bi_len(&a[i]) && is_bi_len(&b[i]) {
            clamp_non_negative(mix_item(&a[i], &b[i], t, false)?)
        } else {
            return None;
        };
        res.push(mixed);
    }
    Some(shorten_four_cvs(res.try_into().ok()?))
}

fn compose_border_image_outset(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = expand_four_cvs(&non_ws(base))?;
    let b = expand_four_cvs(&non_ws(val))?;
    let mut res = Vec::with_capacity(4);
    for i in 0..4 {
        let added = if let (CV::Token(Token::Number(x, _)), CV::Token(Token::Number(y, _))) = (&a[i], &b[i]) {
            let v = (*x + *y).max(0.0);
            CV::Token(Token::Number(v, v.fract() == 0.0))
        } else if is_bi_len(&a[i]) && is_bi_len(&b[i]) {
            clamp_non_negative(compose_add_item(&a[i], &b[i])?)
        } else {
            return None;
        };
        res.push(added);
    }
    Some(shorten_four_cvs(res.try_into().ok()?))
}

fn is_length_only(v: &CV) -> bool {
    match v {
        CV::Token(Token::Dimension(..)) => true,
        CV::Token(Token::Number(n, _)) => *n == 0.0,
        CV::Function { name, .. } => crate::syntax::is_math_name(name),
        _ => false,
    }
}

/// Interpolate `border-spacing` (`<length> <length>?`), expanding 1 value to 2
/// and clamping results non-negative.
fn interpolate_border_spacing(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let pair = |v: &[CV]| -> Option<(CV, CV)> {
        match non_ws(v).as_slice() {
            [a] if is_length_only(a) => Some(((*a).clone(), (*a).clone())),
            [a, b] if is_length_only(a) && is_length_only(b) => Some(((*a).clone(), (*b).clone())),
            _ => None,
        }
    };
    let (ah, av) = pair(from)?;
    let (bh, bv) = pair(to)?;
    let mh = clamp_non_negative(mix_item(&ah, &bh, t, false)?);
    let mv = clamp_non_negative(mix_item(&av, &bv, t, false)?);
    if mh == mv {
        Some(vec![mh])
    } else {
        Some(vec![mh, CV::Token(Token::Whitespace), mv])
    }
}

fn compose_border_spacing(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let pair = |v: &[CV]| -> Option<(CV, CV)> {
        match non_ws(v).as_slice() {
            [a] if is_length_only(a) => Some(((*a).clone(), (*a).clone())),
            [a, b] if is_length_only(a) && is_length_only(b) => Some(((*a).clone(), (*b).clone())),
            _ => None,
        }
    };
    let (ah, av) = pair(base)?;
    let (bh, bv) = pair(val)?;
    let mh = clamp_non_negative(compose_add_item(&ah, &bh)?);
    let mv = clamp_non_negative(compose_add_item(&av, &bv)?);
    if mh == mv {
        Some(vec![mh])
    } else {
        Some(vec![mh, CV::Token(Token::Whitespace), mv])
    }
}

fn parse_clip_rect(v: &[CV]) -> Option<[Option<CV>; 4]> {
    let items = non_ws(v);
    let [CV::Function { name, values }] = items.as_slice() else { return None };
    if !name.eq_ignore_ascii_case("rect") {
        return None;
    }
    let raw_sides: Vec<&CV> = if values.iter().any(|x| *x == CV::Token(Token::Comma)) {
        let mut out = Vec::with_capacity(4);
        for part in values.split(|x| *x == CV::Token(Token::Comma)) {
            let p = non_ws(part);
            if p.len() != 1 {
                return None;
            }
            out.push(p[0]);
        }
        out
    } else {
        non_ws(values)
    };
    if raw_sides.len() != 4 {
        return None;
    }
    let mut sides: Vec<Option<CV>> = Vec::with_capacity(4);
    for side in raw_sides {
        if side.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            sides.push(None);
        } else if is_quantity(side) {
            sides.push(Some(side.clone()));
        } else {
            return None;
        }
    }
    let mut it = sides.into_iter();
    Some([it.next()?, it.next()?, it.next()?, it.next()?])
}

fn emit_clip_rect(sides: [CV; 4]) -> Vec<CV> {
    let [t, r, b, l] = sides;
    vec![CV::Function {
        name: "rect".into(),
        values: vec![
            t,
            CV::Token(Token::Comma),
            CV::Token(Token::Whitespace),
            r,
            CV::Token(Token::Comma),
            CV::Token(Token::Whitespace),
            b,
            CV::Token(Token::Comma),
            CV::Token(Token::Whitespace),
            l,
        ],
    }]
}

/// Interpolate `clip: rect(top, right, bottom, left)` (CSS Transitions 1 §5.1).
fn interpolate_clip(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_clip_rect(from)?;
    let b = parse_clip_rect(to)?;
    let mut mixed: Vec<CV> = Vec::with_capacity(4);
    for (sa, sb) in a.iter().zip(b.iter()) {
        let m = match (sa, sb) {
            (None, None) => CV::Token(Token::Ident("auto".into())),
            (Some(x), Some(y)) => mix_item(x, y, t, false)?,
            _ => return None,
        };
        mixed.push(m);
    }
    let mut it = mixed.into_iter();
    Some(emit_clip_rect([it.next()?, it.next()?, it.next()?, it.next()?]))
}

fn compose_clip(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = parse_clip_rect(base)?;
    let b = parse_clip_rect(val)?;
    let mut added: Vec<CV> = Vec::with_capacity(4);
    for (sa, sb) in a.iter().zip(b.iter()) {
        let m = match (sa, sb) {
            (None, None) => CV::Token(Token::Ident("auto".into())),
            (Some(x), Some(y)) => compose_add_item(x, y)?,
            _ => return None,
        };
        added.push(m);
    }
    let mut it = added.into_iter();
    Some(emit_clip_rect([it.next()?, it.next()?, it.next()?, it.next()?]))
}

/// Interpolate a single 2D `<position>` (`object-position`, `perspective-origin`).
fn interpolate_position_2d(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let [ax, ay] = normalize_bg_position_layer(from)?;
    let [bx, by] = normalize_bg_position_layer(to)?;
    Some(vec![mix_item(&ax, &bx, t, false)?, CV::Token(Token::Whitespace), mix_item(&ay, &by, t, false)?])
}

fn compose_position_2d(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let [ax, ay] = normalize_bg_position_layer(base)?;
    let [bx, by] = normalize_bg_position_layer(val)?;
    Some(vec![compose_add_item(&ax, &bx)?, CV::Token(Token::Whitespace), compose_add_item(&ay, &by)?])
}

fn parse_transform_origin(v: &[CV]) -> Option<([CV; 2], Option<CV>)> {
    let items = non_ws(v);
    match items.len() {
        1 | 2 => normalize_bg_position_layer(v).map(|xy| (xy, None)),
        3 => {
            if !is_length_only(items[2]) {
                return None;
            }
            let xy_raw = [items[0].clone(), CV::Token(Token::Whitespace), items[1].clone()];
            let xy = normalize_bg_position_layer(&xy_raw)?;
            Some((xy, Some(items[2].clone())))
        }
        _ => None,
    }
}

/// Interpolate `transform-origin` (1, 2, or 3 components: x, y, optional z length).
fn interpolate_transform_origin(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let ([ax, ay], az) = parse_transform_origin(from)?;
    let ([bx, by], bz) = parse_transform_origin(to)?;
    let mx = mix_item(&ax, &bx, t, false)?;
    let my = mix_item(&ay, &by, t, false)?;
    if az.is_none() && bz.is_none() {
        return Some(vec![mx, CV::Token(Token::Whitespace), my]);
    }
    let z0 = CV::Token(Token::Dimension(0.0, "px".into()));
    let mz = mix_item(az.as_ref().unwrap_or(&z0), bz.as_ref().unwrap_or(&z0), t, false)?;
    Some(vec![mx, CV::Token(Token::Whitespace), my, CV::Token(Token::Whitespace), mz])
}

fn compose_transform_origin(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let ([ax, ay], az) = parse_transform_origin(base)?;
    let ([bx, by], bz) = parse_transform_origin(val)?;
    let mx = compose_add_item(&ax, &bx)?;
    let my = compose_add_item(&ay, &by)?;
    if az.is_none() && bz.is_none() {
        return Some(vec![mx, CV::Token(Token::Whitespace), my]);
    }
    let z0 = CV::Token(Token::Dimension(0.0, "px".into()));
    let mz = compose_add_item(az.as_ref().unwrap_or(&z0), bz.as_ref().unwrap_or(&z0))?;
    Some(vec![mx, CV::Token(Token::Whitespace), my, CV::Token(Token::Whitespace), mz])
}

fn parse_stroke_dasharray(v: &[CV]) -> Option<Vec<CV>> {
    if is_none(v) {
        return None;
    }
    let mut out = Vec::new();
    for item in v {
        if matches!(item, CV::Token(Token::Whitespace | Token::Comma)) {
            continue;
        }
        if is_quantity(item) || matches!(item, CV::Token(Token::Number(n, _)) if *n >= 0.0) {
            out.push(item.clone());
        } else {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn unify_dash_pair(a: &CV, b: &CV) -> (CV, CV) {
    match (a, b) {
        (CV::Token(Token::Number(x, _)), CV::Token(Token::Dimension(_, u))) if u.eq_ignore_ascii_case("px") => {
            (CV::Token(Token::Dimension(*x, "px".into())), b.clone())
        }
        (CV::Token(Token::Dimension(_, u)), CV::Token(Token::Number(y, _))) if u.eq_ignore_ascii_case("px") => {
            (a.clone(), CV::Token(Token::Dimension(*y, "px".into())))
        }
        _ => (a.clone(), b.clone()),
    }
}

/// Interpolate `stroke-dasharray` as a repeatable list (LCM repetition, non-negative).
fn interpolate_stroke_dasharray(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_stroke_dasharray(from)?;
    let b = parse_stroke_dasharray(to)?;
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(len * 3);
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let (x, y) = unify_dash_pair(&a[i % a.len()], &b[i % b.len()]);
        out.push(clamp_non_negative(mix_item(&x, &y, t, false)?));
    }
    Some(out)
}

fn compose_stroke_dasharray(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = parse_stroke_dasharray(base)?;
    let b = parse_stroke_dasharray(val)?;
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(len * 3);
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let (x, y) = unify_dash_pair(&a[i % a.len()], &b[i % b.len()]);
        out.push(clamp_non_negative(compose_add_item(&x, &y)?));
    }
    Some(out)
}

fn compose_bg_position_list(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a: Option<Vec<[CV; 2]>> = base.split(|v| *v == CV::Token(Token::Comma)).map(normalize_bg_position_layer).collect();
    let b: Option<Vec<[CV; 2]>> = val.split(|v| *v == CV::Token(Token::Comma)).map(normalize_bg_position_layer).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        let [ax, ay] = &a[i % a.len()];
        let [bx, by] = &b[i % b.len()];
        out.push(compose_add_item(ax, bx)?);
        out.push(CV::Token(Token::Whitespace));
        out.push(compose_add_item(ay, by)?);
    }
    Some(out)
}

fn compose_bg_position_axis_list(base: &[CV], val: &[CV], vertical: bool) -> Option<Vec<CV>> {
    let parse_one = |layer: &[CV]| -> Option<CV> {
        let items = non_ws(layer);
        let valid_kw = |k: &str| {
            if vertical {
                matches!(k, "top" | "bottom" | "center" | "y-start" | "y-end")
            } else {
                matches!(k, "left" | "right" | "center" | "x-start" | "x-end")
            }
        };
        match items.as_slice() {
            [a] => {
                if let Some(k) = a.ident().map(str::to_ascii_lowercase) {
                    valid_kw(&k).then(|| pos_kw_cv(&k))
                } else if is_quantity(a) {
                    Some((*a).clone())
                } else {
                    None
                }
            }
            [a, b] => {
                let k = a.ident()?.to_ascii_lowercase();
                if valid_kw(&k) && k != "center" && is_quantity(b) {
                    Some(pos_from_edge_cv(&k, b))
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let a: Option<Vec<CV>> = base.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let b: Option<Vec<CV>> = val.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(compose_add_item(&a[i % a.len()], &b[i % b.len()])?);
    }
    Some(out)
}

/// Compose `background-size` / `mask-size` as a repeatable list (CSS Backgrounds 3 §3.9).
fn compose_bg_size_list(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    enum BgSizeEntry {
        Keyword(String),
        Pair(Option<CV>, Option<CV>),
    }
    let parse_one = |layer: &[CV]| -> Option<BgSizeEntry> {
        let items = non_ws(layer);
        let one = |v: &CV| -> Option<Option<CV>> {
            if v.ident().is_some_and(|i| i.eq_ignore_ascii_case("auto")) {
                Some(None)
            } else if is_quantity(v) {
                Some(Some(v.clone()))
            } else {
                None
            }
        };
        match items.as_slice() {
            [a] if a.ident().is_some_and(|i| i.eq_ignore_ascii_case("cover") || i.eq_ignore_ascii_case("contain")) => {
                Some(BgSizeEntry::Keyword(a.ident().unwrap().to_ascii_lowercase()))
            }
            [a] => Some(BgSizeEntry::Pair(one(a)?, None)),
            [a, b] => Some(BgSizeEntry::Pair(one(a)?, one(b)?)),
            _ => None,
        }
    };
    let a: Option<Vec<BgSizeEntry>> = base.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let b: Option<Vec<BgSizeEntry>> = val.split(|v| *v == CV::Token(Token::Comma)).map(parse_one).collect();
    let (a, b) = (a?, b?);
    let len = lcm_usize(a.len(), b.len());
    if len == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..len {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        match (&a[i % a.len()], &b[i % b.len()]) {
            (BgSizeEntry::Keyword(ka), BgSizeEntry::Keyword(kb)) if ka == kb => {
                out.push(CV::Token(Token::Ident(ka.clone())));
            }
            (BgSizeEntry::Pair(aw, ah), BgSizeEntry::Pair(bw, bh)) => {
                if aw.is_none() && bw.is_none() && ah.is_none() && bh.is_none() {
                    out.push(CV::Token(Token::Ident("auto".into())));
                    continue;
                }
                let mw = match (aw, bw) {
                    (None, None) => CV::Token(Token::Ident("auto".into())),
                    (Some(x), Some(y)) => clamp_non_negative(compose_add_item(x, y)?),
                    _ => return None,
                };
                let mh = match (ah, bh) {
                    (None, None) => CV::Token(Token::Ident("auto".into())),
                    (Some(x), Some(y)) => clamp_non_negative(compose_add_item(x, y)?),
                    _ => return None,
                };
                out.push(mw);
                out.push(CV::Token(Token::Whitespace));
                out.push(mh);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// [`interpolate`] on values written as text, the result as text (for
/// script-driven animations).
pub fn interpolate_text(property: &str, from: &str, to: &str, t: f64) -> Option<String> {
    let parse = |s: &str| slop_css::parse_declarations(&format!("x: {s}")).pop().map(|d| d.value);
    let v = interpolate(property, &parse(from)?, &parse(to)?, t)?;
    Some(v.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string())
}

/// [`interpolate`], falling back to a discrete flip half way (CSS Values 4
/// section 3.1: "not additive").
pub fn mix(property: &str, from: &[CV], to: &[CV], t: f64) -> Vec<CV> {
    interpolate(property, from, to, t).unwrap_or_else(|| if t < 0.5 { from.to_vec() } else { to.to_vec() })
}

fn mix_with_keywords(property: &str, from: &[CV], to: &[CV], t: f64, allow_keywords: bool) -> Vec<CV> {
    interpolate_with_keywords(property, from, to, t, allow_keywords)
        .unwrap_or_else(|| if t < 0.5 { from.to_vec() } else { to.to_vec() })
}

// ----- Timing (Web Animations 1 section 4.8, as CSS Animations 1 uses it) -------------------------

/// Where an animation is `local` ms after it started (delay included): the
/// directed progress through the current iteration (0 to 1, before easing)
/// and the "before flag" for `steps()`, or `None` when it has no effect
/// (before its delay without a backwards fill, or ended without a forwards
/// fill). An infinite `local` means "long ago": finite animations have
/// ended, infinite ones have no settled state.
pub fn iteration_progress(spec: &AnimationSpec, local: f64) -> Option<(f64, bool)> {
    if local.is_nan() {
        // Cancelled.
        return None;
    }
    let active_duration = if spec.duration == 0.0 { 0.0 } else { spec.duration * spec.iterations };
    #[derive(PartialEq)]
    enum Phase {
        Before,
        Active,
        After,
    }
    let phase = if local.is_infinite() {
        if active_duration.is_infinite() {
            return None;
        }
        Phase::After
    } else if local < spec.delay {
        Phase::Before
    } else if local >= spec.delay + active_duration {
        Phase::After
    } else {
        Phase::Active
    };
    let (overall, iteration_progress) = match phase {
        Phase::Before if spec.fill.backwards() => (0.0, 0.0),
        Phase::Active => {
            let overall = (local - spec.delay) / spec.duration;
            (overall, overall.fract())
        }
        Phase::After if spec.fill.forwards() => {
            let overall = spec.iterations;
            // Ending on a whole iteration shows that iteration's end.
            let p = if overall.fract() == 0.0 && overall > 0.0 { 1.0 } else { overall.fract() };
            (overall, p)
        }
        _ => return None,
    };
    let iteration = if iteration_progress == 1.0 { overall - 1.0 } else { overall.floor() };
    let odd = iteration.rem_euclid(2.0) == 1.0;
    let reversed = match spec.direction {
        Direction::Normal => false,
        Direction::Reverse => true,
        Direction::Alternate => odd,
        Direction::AlternateReverse => !odd,
    };
    let directed = if reversed { 1.0 - iteration_progress } else { iteration_progress };
    let before_flag = (phase == Phase::Before && !reversed) || (phase == Phase::After && reversed);
    Some((directed, before_flag))
}

/// One keyframe as the cascade sees it: its offset, its own
/// `animation-timing-function`, `animation-composition`, and its declarations.
#[derive(Clone, Debug)]
pub struct Keyframe {
    pub offset: f64,
    pub easing: Option<Easing>,
    pub composite: Composite,
    pub values: Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>,
}

/// Add `val` onto `base` for `animation-composition: add | accumulate` (Web Animations §4.3.2).
/// `val` combined with the underlying value `base` by `composite`
/// (Web Animations 1 section 5.4.4, with each property's addition and
/// accumulation from its animation type).
pub fn compose(property: &str, base: &[CV], val: &[CV], composite: Composite) -> Vec<CV> {
    compose_with_keywords(property, base, val, composite, false)
}

pub fn compose_with_keywords(property: &str, base: &[CV], val: &[CV], composite: Composite, allow_keywords: bool) -> Vec<CV> {
    match composite {
        Composite::Replace => val.to_vec(),
        Composite::Add | Composite::Accumulate => {
            if is_sizing_property(property) {
                let is_kw = |vs: &[CV]| allow_keywords && non_ws(vs).len() == 1 && matches!(non_ws(vs)[0], CV::Token(Token::Ident(_)));
                if has_calc_size(base) || has_calc_size(val) || is_kw(base) || is_kw(val) {
                    return compose_calc_size(property, base, val, allow_keywords).unwrap_or_else(|| val.to_vec());
                }
            }
            let accumulate = composite == Composite::Accumulate;
            match property {
                "transform" => crate::transform_interp::compose(base, val, accumulate).unwrap_or_else(|| val.to_vec()),
                "rotate" => crate::transform_interp::compose_rotate(base, val).unwrap_or_else(|| val.to_vec()),
                "scale" => compose_scale(base, val, accumulate).unwrap_or_else(|| val.to_vec()),
                "translate" | "offset-anchor" | "offset-position" => compose_lists(base, val).unwrap_or_else(|| val.to_vec()),
                "offset-path" => compose_path_prop(base, val).unwrap_or_else(|| val.to_vec()),
                "clip-path" => compose_basic_shape(base, val, true).unwrap_or_else(|| val.to_vec()),
                "shape-outside" => compose_basic_shape(base, val, false).unwrap_or_else(|| val.to_vec()),
                "font-size-adjust" => compose_font_size_adjust(base, val).unwrap_or_else(|| val.to_vec()),
                "font-weight" => compose_font_weight(base, val).unwrap_or_else(|| val.to_vec()),
                "font-stretch" | "font-width" => compose_font_stretch(base, val).unwrap_or_else(|| val.to_vec()),
                "font-variation-settings" => compose_font_variation_settings(base, val).unwrap_or_else(|| val.to_vec()),
                "box-shadow" | "text-shadow" => {
                    compose_shadow_list(base, val, property == "box-shadow", accumulate).unwrap_or_else(|| val.to_vec())
                }
                "filter" | "backdrop-filter" | "-webkit-backdrop-filter" => {
                    compose_filter_list(base, val, accumulate).unwrap_or_else(|| val.to_vec())
                }
                "border-spacing" => compose_border_spacing(base, val).unwrap_or_else(|| val.to_vec()),
                "border-top-left-radius" | "border-top-right-radius" | "border-bottom-right-radius" | "border-bottom-left-radius" => {
                    compose_border_radius_corner(base, val).unwrap_or_else(|| val.to_vec())
                }
                "border-image-slice" | "mask-border-slice" => compose_border_image_slice(base, val).unwrap_or_else(|| val.to_vec()),
                "border-image-width" | "mask-border-width" => compose_border_image_width(base, val).unwrap_or_else(|| val.to_vec()),
                "border-image-outset" | "mask-border-outset" => compose_border_image_outset(base, val).unwrap_or_else(|| val.to_vec()),
                "background-position" | "mask-position" => compose_bg_position_list(base, val).unwrap_or_else(|| val.to_vec()),
                "background-position-x" | "background-position-y" => {
                    compose_bg_position_axis_list(base, val, property == "background-position-y").unwrap_or_else(|| val.to_vec())
                }
                "background-size" | "mask-size" => compose_bg_size_list(base, val).unwrap_or_else(|| val.to_vec()),
                "object-position" | "perspective-origin" => compose_position_2d(base, val).unwrap_or_else(|| val.to_vec()),
                "transform-origin" => compose_transform_origin(base, val).unwrap_or_else(|| val.to_vec()),
                "clip" => compose_clip(base, val).unwrap_or_else(|| val.to_vec()),
                "stroke-dasharray" => compose_stroke_dasharray(base, val).unwrap_or_else(|| val.to_vec()),
                // CSS Values 4 §11.1 (`#combine-ratio` / `#not-additive`): addition of `<ratio>` returns `Va` (`base`).
                "aspect-ratio" => base.to_vec(),
                "contain-intrinsic-width" | "contain-intrinsic-height" => {
                    compose_contain_intrinsic(base, val).unwrap_or_else(|| val.to_vec())
                }
                "column-rule-width" | "row-rule-width" => {
                    compose_rule_list(base, val, false).unwrap_or_else(|| val.to_vec())
                }
                "column-rule-color" | "row-rule-color" => {
                    compose_rule_list(base, val, true).unwrap_or_else(|| val.to_vec())
                }
                "column-rule-inset-cap-start"
                | "column-rule-inset-cap-end"
                | "column-rule-inset-junction-start"
                | "column-rule-inset-junction-end"
                | "row-rule-inset-cap-start"
                | "row-rule-inset-cap-end"
                | "row-rule-inset-junction-start"
                | "row-rule-inset-junction-end" => {
                    if values::keyword(base).as_deref() == Some("overlap-join")
                        || values::keyword(val).as_deref() == Some("overlap-join")
                    {
                        val.to_vec()
                    } else {
                        compose_add_prop(property, base, val)
                    }
                }
                _ => compose_add_prop(property, base, val),
            }
        }
    }
}

/// [`compose`] on values written as text.
pub fn compose_text(property: &str, base: &str, val: &str, composite: &str) -> Option<String> {
    let parse = |s: &str| slop_css::parse_declarations(&format!("x: {s}")).pop().map(|d| d.value);
    let composite = match composite {
        "add" => Composite::Add,
        "accumulate" => Composite::Accumulate,
        _ => Composite::Replace,
    };
    let v = compose(property, &parse(base)?, &parse(val)?, composite);
    Some(v.iter().map(crate::syntax::serialize_raw).collect::<String>().trim().to_string())
}

/// Parsed gap-decoration rule list (`column-rule-width`, `row-rule-width`,
/// `column-rule-color`, `row-rule-color`) with integer repeaters expanded.
struct AnimRuleList {
    leading: Vec<CV>,
    auto_rep: Option<Vec<CV>>,
    trailing: Vec<CV>,
}

fn split_rule_commas(tokens: &[CV]) -> Option<Vec<Vec<&CV>>> {
    let mut parts = Vec::new();
    let mut cur = Vec::new();
    for v in tokens {
        match v {
            CV::Token(Token::Whitespace) => {}
            CV::Token(Token::Comma) => {
                if cur.is_empty() {
                    return None;
                }
                parts.push(std::mem::take(&mut cur));
            }
            _ => cur.push(v),
        }
    }
    if cur.is_empty() {
        return None;
    }
    parts.push(cur);
    Some(parts)
}

fn normalize_rule_anim_atom(part: &[&CV], is_color: bool) -> Option<CV> {
    if part.len() != 1 {
        return None;
    }
    let v = part[0];
    if !is_color {
        if let CV::Token(Token::Ident(s)) = v {
            let px = match s.to_ascii_lowercase().as_str() {
                "thin" => Some(1.0f32),
                "medium" => Some(3.0),
                "thick" => Some(5.0),
                _ => None,
            };
            if let Some(w) = px {
                return Some(CV::Token(Token::Dimension(w, "px".into())));
            }
        }
    }
    Some(v.clone())
}

fn parse_anim_rule_list(tokens: &[CV], is_color: bool) -> Option<AnimRuleList> {
    let parts = split_rule_commas(tokens)?;
    let mut leading = Vec::new();
    let mut auto_rep = None;
    let mut trailing = Vec::new();
    for part in parts {
        if part.len() == 1 {
            if let CV::Function { name, values } = part[0] {
                if name.eq_ignore_ascii_case("repeat") {
                    let inner = split_rule_commas(values)?;
                    if inner.len() < 2 || inner[0].len() != 1 {
                        return None;
                    }
                    let mut items = Vec::with_capacity(inner.len() - 1);
                    for it in &inner[1..] {
                        items.push(normalize_rule_anim_atom(it, is_color)?);
                    }
                    match inner[0][0] {
                        CV::Token(Token::Ident(s)) if s.eq_ignore_ascii_case("auto") => {
                            if auto_rep.is_some() {
                                return None;
                            }
                            auto_rep = Some(items);
                        }
                        CV::Token(Token::Number(n, _)) if *n >= 1.0 && n.is_finite() => {
                            let count = (*n as usize).min(256);
                            let dst = if auto_rep.is_none() { &mut leading } else { &mut trailing };
                            for _ in 0..count {
                                dst.extend(items.iter().cloned());
                                if dst.len() >= 256 {
                                    break;
                                }
                            }
                        }
                        _ => return None,
                    }
                    continue;
                }
            }
        }
        let atom = normalize_rule_anim_atom(&part, is_color)?;
        if auto_rep.is_none() {
            leading.push(atom);
        } else {
            trailing.push(atom);
        }
    }
    Some(AnimRuleList { leading, auto_rep, trailing })
}

fn serialize_anim_rule_list(leading: Vec<CV>, auto_rep: Option<Vec<CV>>, trailing: Vec<CV>) -> Vec<CV> {
    let mut out = Vec::new();
    let push_sep = |out: &mut Vec<CV>| {
        if !out.is_empty() {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
    };
    for v in leading {
        push_sep(&mut out);
        out.push(v);
    }
    if let Some(auto_items) = auto_rep {
        push_sep(&mut out);
        let mut vals = Vec::with_capacity(auto_items.len() * 3 + 1);
        vals.push(CV::Token(Token::Ident("auto".into())));
        for v in auto_items {
            vals.push(CV::Token(Token::Comma));
            vals.push(CV::Token(Token::Whitespace));
            vals.push(v);
        }
        out.push(CV::Function { name: "repeat".into(), values: vals });
    }
    for v in trailing {
        push_sep(&mut out);
        out.push(v);
    }
    out
}

fn combine_rule_slices(
    a: &[CV],
    b: &[CV],
    lcm_match: bool,
    mut combine: impl FnMut(&CV, &CV) -> Option<CV>,
) -> Option<Vec<CV>> {
    if a.is_empty() || b.is_empty() {
        if a.is_empty() && b.is_empty() {
            return Some(Vec::new());
        }
        return None;
    }
    let len = if lcm_match {
        lcm_usize(a.len(), b.len()).min(256)
    } else {
        if a.len() != b.len() {
            return None;
        }
        a.len()
    };
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(combine(&a[i % a.len()], &b[i % b.len()])?);
    }
    Some(out)
}

fn interpolate_rule_list(from: &[CV], to: &[CV], t: f64, is_color: bool) -> Option<Vec<CV>> {
    let a = parse_anim_rule_list(from, is_color)?;
    let b = parse_anim_rule_list(to, is_color)?;
    let mix_one = |x: &CV, y: &CV| -> Option<CV> {
        let v = mix_item(x, y, t, false)?;
        Some(if is_color { v } else { clamp_non_negative(v) })
    };
    match (&a.auto_rep, &b.auto_rep) {
        (None, None) => {
            let items = combine_rule_slices(&a.leading, &b.leading, true, mix_one)?;
            Some(serialize_anim_rule_list(items, None, Vec::new()))
        }
        (Some(aa), Some(ba)) => {
            if a.leading.len() != b.leading.len() || a.trailing.len() != b.trailing.len() {
                return None;
            }
            let leading = combine_rule_slices(&a.leading, &b.leading, false, mix_one)?;
            let auto_rep = combine_rule_slices(aa, ba, true, mix_one)?;
            let trailing = combine_rule_slices(&a.trailing, &b.trailing, false, mix_one)?;
            Some(serialize_anim_rule_list(leading, Some(auto_rep), trailing))
        }
        _ => None,
    }
}

fn compose_rule_list(base: &[CV], val: &[CV], is_color: bool) -> Option<Vec<CV>> {
    let a = parse_anim_rule_list(base, is_color)?;
    let b = parse_anim_rule_list(val, is_color)?;
    let add_one = |x: &CV, y: &CV| -> Option<CV> {
        let v = compose_add_item(x, y)?;
        Some(if is_color { v } else { clamp_non_negative(v) })
    };
    match (&a.auto_rep, &b.auto_rep) {
        (None, None) => {
            let items = combine_rule_slices(&a.leading, &b.leading, true, add_one)?;
            Some(serialize_anim_rule_list(items, None, Vec::new()))
        }
        (Some(aa), Some(ba)) => {
            if a.leading.len() != b.leading.len() || a.trailing.len() != b.trailing.len() {
                return None;
            }
            let leading = combine_rule_slices(&a.leading, &b.leading, false, add_one)?;
            let auto_rep = combine_rule_slices(aa, ba, true, add_one)?;
            let trailing = combine_rule_slices(&a.trailing, &b.trailing, false, add_one)?;
            Some(serialize_anim_rule_list(leading, Some(auto_rep), trailing))
        }
        _ => None,
    }
}

/// `scale: x y z` values: addition multiplies, accumulation adds the
/// amounts beyond 1 (Web Animations 1, CSS Transforms 2 section 16).
fn compose_scale(base: &[CV], val: &[CV], accumulate: bool) -> Option<Vec<CV>> {
    let factors = |v: &[CV]| -> Option<Vec<f64>> {
        if values::keyword(v).as_deref() == Some("none") {
            return Some(vec![1.0, 1.0, 1.0]);
        }
        let mut n: Vec<f64> = non_ws(v)
            .into_iter()
            .map(|x| match x {
                CV::Token(Token::Number(n, _)) => Some(*n as f64),
                CV::Token(Token::Percentage(p)) => Some(*p as f64 / 100.0),
                _ => None,
            })
            .collect::<Option<_>>()?;
        match n.len() {
            1 => n.push(n[0]),
            2 | 3 => {}
            _ => return None,
        }
        if n.len() == 2 {
            n.push(1.0);
        }
        Some(n)
    };
    let (a, b) = (factors(base)?, factors(val)?);
    let c: Vec<f64> = a.iter().zip(&b).map(|(x, y)| if accumulate { x + y - 1.0 } else { x * y }).collect();
    let mut out = vec![num(c[0]), CV::Token(Token::Whitespace), num(c[1])];
    if c[2] != 1.0 {
        out.extend([CV::Token(Token::Whitespace), num(c[2])]);
    }
    Some(out)
}

fn parse_font_size_adjust(v: &[CV]) -> Option<(&'static str, f64)> {
    let items = non_ws(v);
    let parse_n = |cv: &CV| -> Option<f64> {
        match cv {
            CV::Token(Token::Number(n, _)) => Some(*n as f64),
            CV::Function { .. } => values::parse_number(&[cv.clone()], &values::NO_CTX).map(|n| n as f64),
            _ => None,
        }
    };
    let canon_metric = |s: &str| -> Option<&'static str> {
        match s.to_ascii_lowercase().as_str() {
            "ex-height" => Some("ex-height"),
            "cap-height" => Some("cap-height"),
            "ch-width" => Some("ch-width"),
            "ic-width" => Some("ic-width"),
            "ic-height" => Some("ic-height"),
            _ => None,
        }
    };
    match items.as_slice() {
        [x] => Some(("ex-height", parse_n(x)?)),
        [CV::Token(Token::Ident(m)), x] => Some((canon_metric(m)?, parse_n(x)?)),
        _ => None,
    }
}

fn emit_font_size_adjust(metric: &'static str, v: f64) -> Vec<CV> {
    let clamped = v.max(0.0);
    if metric == "ex-height" {
        vec![num(clamped)]
    } else {
        vec![CV::Token(Token::Ident(metric.into())), CV::Token(Token::Whitespace), num(clamped)]
    }
}

fn interpolate_font_size_adjust(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let (ma, a) = parse_font_size_adjust(from)?;
    let (mb, b) = parse_font_size_adjust(to)?;
    if ma != mb {
        return None;
    }
    Some(emit_font_size_adjust(ma, a + (b - a) * t))
}

fn compose_font_size_adjust(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let (ma, a) = parse_font_size_adjust(base)?;
    let (mb, b) = parse_font_size_adjust(val)?;
    if ma != mb {
        return None;
    }
    Some(emit_font_size_adjust(ma, a + b))
}

fn parse_font_weight_num(v: &[CV]) -> Option<f64> {
    let items = non_ws(v);
    if items.len() != 1 {
        return None;
    }
    match items[0] {
        CV::Token(Token::Number(n, _)) => Some(*n as f64),
        CV::Token(Token::Ident(w)) if w.eq_ignore_ascii_case("normal") => Some(400.0),
        CV::Token(Token::Ident(w)) if w.eq_ignore_ascii_case("bold") => Some(700.0),
        CV::Function { .. } => values::parse_number(&[items[0].clone()], &values::NO_CTX).map(|n| n as f64),
        _ => None,
    }
}

fn interpolate_font_weight(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_font_weight_num(from)?;
    let b = parse_font_weight_num(to)?;
    let v = (a + (b - a) * t).clamp(1.0, 1000.0);
    Some(vec![num(v)])
}

fn compose_font_weight(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = parse_font_weight_num(base)?;
    let b = parse_font_weight_num(val)?;
    Some(vec![num((a + b).clamp(1.0, 1000.0))])
}

fn parse_font_stretch_pct(v: &[CV]) -> Option<f64> {
    let items = non_ws(v);
    if items.len() != 1 {
        return None;
    }
    match items[0] {
        CV::Token(Token::Percentage(p)) => Some(*p as f64),
        CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
            "ultra-condensed" => Some(50.0),
            "extra-condensed" => Some(62.5),
            "condensed" => Some(75.0),
            "semi-condensed" => Some(87.5),
            "normal" => Some(100.0),
            "semi-expanded" => Some(112.5),
            "expanded" => Some(125.0),
            "extra-expanded" => Some(150.0),
            "ultra-expanded" => Some(200.0),
            _ => None,
        },
        _ => None,
    }
}

fn interpolate_font_stretch(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_font_stretch_pct(from)?;
    let b = parse_font_stretch_pct(to)?;
    let v = (a + (b - a) * t).max(0.0);
    Some(vec![CV::Token(Token::Percentage(v as f32))])
}

fn compose_font_stretch(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = parse_font_stretch_pct(base)?;
    let b = parse_font_stretch_pct(val)?;
    Some(vec![CV::Token(Token::Percentage((a + b).max(0.0) as f32))])
}

/// Parse `aspect-ratio: auto || <ratio>` for interpolation (CSS Sizing 4 §5.1, CSS Values 4 `#combine-ratio`).
/// Returns `(has_auto, ratio_value)` only when a non-degenerate positive finite ratio is present.
fn parse_aspect_ratio_interp(v: &[CV]) -> Option<(bool, f64)> {
    let items = non_ws(v);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
        return None;
    }
    let (has_auto, ratio_items): (bool, &[&CV]) =
        if items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            (true, &items[1..])
        } else if items.last().is_some_and(|x| x.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto"))) {
            (true, &items[..items.len() - 1])
        } else {
            (false, &items[..])
        };
    let num_f64 = |x: &CV| match x {
        CV::Token(Token::Number(n, _)) => Some(*n as f64),
        _ => None,
    };
    let ratio = match ratio_items {
        [a] => num_f64(*a)?,
        [a, slash, b] if **slash == CV::Token(Token::Delim('/')) => {
            let (w, h) = (num_f64(*a)?, num_f64(*b)?);
            if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
                return None;
            }
            w / h
        }
        _ => return None,
    };
    if ratio > 0.0 && ratio.is_finite() {
        Some((has_auto, ratio))
    } else {
        None
    }
}

/// Logarithmic interpolation of `<ratio>` for `aspect-ratio` (CSS Values 4 `#combine-ratio`).
fn interpolate_aspect_ratio(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let (auto_a, ra) = parse_aspect_ratio_interp(from)?;
    let (auto_b, rb) = parse_aspect_ratio_interp(to)?;
    if auto_a != auto_b {
        return None;
    }
    let r = (ra.ln() * (1.0 - t) + rb.ln() * t).exp();
    if !r.is_finite() || r <= 0.0 {
        return None;
    }
    let mut out = Vec::with_capacity(7);
    if auto_a {
        out.push(CV::Token(Token::Ident("auto".into())));
        out.push(CV::Token(Token::Whitespace));
    }
    out.push(CV::Token(Token::Number(r as f32, false)));
    out.push(CV::Token(Token::Whitespace));
    out.push(CV::Token(Token::Delim('/')));
    out.push(CV::Token(Token::Whitespace));
    out.push(CV::Token(Token::Number(1.0, true)));
    Some(out)
}

fn parse_contain_intrinsic_interp(v: &[CV]) -> Option<(bool, f64, String)> {
    let items = non_ws(v);
    match items.as_slice() {
        [CV::Token(Token::Dimension(n, u))] if *n >= 0.0 => Some((false, *n as f64, u.clone())),
        [CV::Token(Token::Number(n, _))] if *n == 0.0 => Some((false, 0.0, "px".into())),
        [a, CV::Token(Token::Dimension(n, u))]
            if a.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) && *n >= 0.0 =>
        {
            Some((true, *n as f64, u.clone()))
        }
        [a, CV::Token(Token::Number(n, _))]
            if a.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto")) && *n == 0.0 =>
        {
            Some((true, 0.0, "px".into()))
        }
        _ => None,
    }
}

fn interpolate_contain_intrinsic(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let (auto_a, va, ua) = parse_contain_intrinsic_interp(from)?;
    let (auto_b, vb, ub) = parse_contain_intrinsic_interp(to)?;
    if auto_a != auto_b || !ua.eq_ignore_ascii_case(&ub) {
        return None;
    }
    let v = (va + (vb - va) * t).max(0.0);
    let mut out = Vec::with_capacity(3);
    if auto_a {
        out.push(CV::Token(Token::Ident("auto".into())));
        out.push(CV::Token(Token::Whitespace));
    }
    out.push(CV::Token(Token::Dimension(v as f32, ua)));
    Some(out)
}

fn compose_contain_intrinsic(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let (auto_a, va, ua) = parse_contain_intrinsic_interp(base)?;
    let (auto_b, vb, ub) = parse_contain_intrinsic_interp(val)?;
    if auto_a != auto_b || !ua.eq_ignore_ascii_case(&ub) {
        return None;
    }
    let v = (va + vb).max(0.0);
    let mut out = Vec::with_capacity(3);
    if auto_a {
        out.push(CV::Token(Token::Ident("auto".into())));
        out.push(CV::Token(Token::Whitespace));
    }
    out.push(CV::Token(Token::Dimension(v as f32, ua)));
    Some(out)
}

fn parse_font_style_oblique_deg(v: &[CV]) -> Option<f64> {
    let items = non_ws(v);
    match items.as_slice() {
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("normal") => Some(0.0),
        [CV::Token(Token::Ident(w))] if w.eq_ignore_ascii_case("oblique") => Some(14.0),
        [CV::Token(Token::Ident(w)), ang] if w.eq_ignore_ascii_case("oblique") => {
            values::parse_angle(ang).map(|d| (d as f64).clamp(-90.0, 90.0))
        }
        _ => None,
    }
}

fn interpolate_font_style(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_font_style_oblique_deg(from)?;
    let b = parse_font_style_oblique_deg(to)?;
    let v = (a + (b - a) * t).clamp(-90.0, 90.0);
    if v.abs() < 1e-6 {
        Some(vec![CV::Token(Token::Ident("normal".into()))])
    } else {
        Some(vec![
            CV::Token(Token::Ident("oblique".into())),
            CV::Token(Token::Whitespace),
            CV::Token(Token::Dimension(v as f32, "deg".into())),
        ])
    }
}

fn parse_font_variation_map(v: &[CV]) -> Option<std::collections::BTreeMap<String, f64>> {
    let items = non_ws(v);
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 && items[0].ident().is_some_and(|w| w.eq_ignore_ascii_case("normal")) {
        return None;
    }
    let mut map = std::collections::BTreeMap::new();
    for part in v.split(|x| *x == CV::Token(Token::Comma)) {
        let seg = non_ws(part);
        if seg.len() != 2 {
            return None;
        }
        let CV::Token(Token::Str(tag)) = seg[0] else { return None };
        let val = match seg[1] {
            CV::Token(Token::Number(n, _)) => *n as f64,
            CV::Function { .. } => values::parse_number(&[seg[1].clone()], &values::NO_CTX)? as f64,
            _ => return None,
        };
        map.insert(tag.clone(), val);
    }
    (!map.is_empty()).then_some(map)
}

fn emit_font_variation_map(map: &std::collections::BTreeMap<String, f64>) -> Vec<CV> {
    let mut out = Vec::new();
    for (i, (tag, &val)) in map.iter().enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Comma));
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(CV::Token(Token::Str(tag.clone())));
        out.push(CV::Token(Token::Whitespace));
        out.push(num(val));
    }
    out
}

fn interpolate_font_variation_settings(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let a = parse_font_variation_map(from)?;
    let b = parse_font_variation_map(to)?;
    if a.len() != b.len() || !a.keys().all(|k| b.contains_key(k)) {
        return None;
    }
    let mut out = std::collections::BTreeMap::new();
    for (k, &va) in &a {
        let vb = b[k];
        out.insert(k.clone(), va + (vb - va) * t);
    }
    Some(emit_font_variation_map(&out))
}

fn compose_font_variation_settings(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let mut a = parse_font_variation_map(base)?;
    let b = parse_font_variation_map(val)?;
    for (k, vb) in b {
        *a.entry(k).or_insert(0.0) += vb;
    }
    Some(emit_font_variation_map(&a))
}

fn interpolate_font_palette(from: &[CV], to: &[CV], t: f64) -> Option<Vec<CV>> {
    let fa = non_ws(from);
    let fb = non_ws(to);
    if fa.len() != 1 || fb.len() != 1 {
        return None;
    }
    if fa == fb {
        return Some(vec![fa[0].clone()]);
    }
    let p2 = (t * 100.0).clamp(0.0, 100.0);
    let p1 = (100.0 - p2).clamp(0.0, 100.0);
    if p2 <= 0.0 {
        return Some(vec![fa[0].clone()]);
    }
    if p2 >= 100.0 {
        return Some(vec![fb[0].clone()]);
    }
    let mut args = Vec::new();
    args.push(fa[0].clone());
    if (p1 - 50.0).abs() > 1e-4 {
        args.push(CV::Token(Token::Whitespace));
        args.push(CV::Token(Token::Percentage(p1 as f32)));
    }
    args.push(CV::Token(Token::Comma));
    args.push(CV::Token(Token::Whitespace));
    args.push(fb[0].clone());
    if (p2 - 50.0).abs() > 1e-4 {
        args.push(CV::Token(Token::Whitespace));
        args.push(CV::Token(Token::Percentage(p2 as f32)));
    }
    Some(vec![CV::Function { name: "palette-mix".into(), values: args }])
}

fn split_basic_shape(vs: &[CV], is_clip_path: bool) -> Option<(&CV, &'static str)> {
    let items = non_ws(vs);
    let mut func: Option<&CV> = None;
    let mut sbox: Option<&'static str> = None;
    for &item in &items {
        match item {
            CV::Function { name, .. } => {
                let low = name.to_ascii_lowercase();
                if matches!(low.as_str(), "circle" | "ellipse" | "inset" | "rect" | "xywh" | "polygon" | "path" | "shape") {
                    if func.is_some() {
                        return None;
                    }
                    func = Some(item);
                } else {
                    return None;
                }
            }
            CV::Token(Token::Ident(w)) => {
                let b = match w.to_ascii_lowercase().as_str() {
                    "margin-box" => "margin-box",
                    "border-box" => "border-box",
                    "padding-box" => "padding-box",
                    "content-box" => "content-box",
                    "half-border-box" if !is_clip_path => "half-border-box",
                    "fill-box" if is_clip_path => "fill-box",
                    "stroke-box" if is_clip_path => "stroke-box",
                    "view-box" if is_clip_path => "view-box",
                    _ => return None,
                };
                if sbox.is_some() {
                    return None;
                }
                sbox = Some(b);
            }
            _ => return None,
        }
    }
    let default_box = if is_clip_path { "border-box" } else { "margin-box" };
    Some((func?, sbox.unwrap_or(default_box)))
}

fn wrap_shape_box(func: CV, sbox: &'static str, is_clip_path: bool) -> Vec<CV> {
    let default_box = if is_clip_path { "border-box" } else { "margin-box" };
    if sbox == default_box {
        vec![func]
    } else {
        vec![func, CV::Token(Token::Whitespace), CV::Token(Token::Ident(sbox.into()))]
    }
}

fn shape_is_zero_cv(v: &CV) -> bool {
    match v {
        CV::Token(Token::Number(n, _)) => n.abs() < 1e-6,
        CV::Token(Token::Dimension(n, _)) => n.abs() < 1e-6,
        CV::Token(Token::Percentage(n)) => n.abs() < 1e-6,
        _ => false,
    }
}

fn shape_zero_px() -> CV {
    CV::Token(Token::Dimension(0.0, "px".into()))
}

fn shape_sub_100pct(v: &CV) -> CV {
    match v {
        CV::Token(Token::Percentage(p)) => CV::Token(Token::Percentage(100.0 - *p)),
        CV::Token(Token::Number(n, _)) if *n == 0.0 => CV::Token(Token::Percentage(100.0)),
        _ => CV::Function {
            name: "calc".into(),
            values: vec![
                CV::Token(Token::Percentage(100.0)),
                CV::Token(Token::Whitespace),
                CV::Token(Token::Delim('-')),
                CV::Token(Token::Whitespace),
                v.clone(),
            ],
        },
    }
}

fn shape_add_cv(a: &CV, b: &CV) -> CV {
    if shape_is_zero_cv(a) {
        return b.clone();
    }
    if shape_is_zero_cv(b) {
        return a.clone();
    }
    compose_add_item(a, b).unwrap_or_else(|| CV::Function {
        name: "calc".into(),
        values: vec![
            a.clone(),
            CV::Token(Token::Whitespace),
            CV::Token(Token::Delim('+')),
            CV::Token(Token::Whitespace),
            b.clone(),
        ],
    })
}

fn shape_expand4(v: &[&CV]) -> Option<[CV; 4]> {
    match v {
        [a] => Some([(**a).clone(), (**a).clone(), (**a).clone(), (**a).clone()]),
        [a, b] => Some([(**a).clone(), (**b).clone(), (**a).clone(), (**b).clone()]),
        [a, b, c] => Some([(**a).clone(), (**b).clone(), (**c).clone(), (**b).clone()]),
        [a, b, c, d] => Some([(**a).clone(), (**b).clone(), (**c).clone(), (**d).clone()]),
        _ => None,
    }
}

fn shape_reduce4(sides: [CV; 4]) -> Vec<CV> {
    let [t, r, b, l] = sides;
    if r == l {
        if t == b {
            if t == r { vec![t] } else { vec![t, r] }
        } else {
            vec![t, r, b]
        }
    } else {
        vec![t, r, b, l]
    }
}

fn shape_pos_cv(toks: &[&CV]) -> Option<[CV; 2]> {
    let is_h = |w: &str| matches!(w.to_ascii_lowercase().as_str(), "left" | "right" | "x-start" | "x-end");
    let is_v = |w: &str| matches!(w.to_ascii_lowercase().as_str(), "top" | "bottom" | "y-start" | "y-end");
    let coord_x = |v: &CV| -> Option<CV> {
        if let Some(w) = v.ident() {
            match w.to_ascii_lowercase().as_str() {
                "left" | "x-start" => Some(CV::Token(Token::Percentage(0.0))),
                "center" => Some(CV::Token(Token::Percentage(50.0))),
                "right" | "x-end" => Some(CV::Token(Token::Percentage(100.0))),
                _ => None,
            }
        } else {
            Some(v.clone())
        }
    };
    let coord_y = |v: &CV| -> Option<CV> {
        if let Some(w) = v.ident() {
            match w.to_ascii_lowercase().as_str() {
                "top" | "y-start" => Some(CV::Token(Token::Percentage(0.0))),
                "center" => Some(CV::Token(Token::Percentage(50.0))),
                "bottom" | "y-end" => Some(CV::Token(Token::Percentage(100.0))),
                _ => None,
            }
        } else {
            Some(v.clone())
        }
    };
    let edge_off = |edge: &str, off: &CV| -> CV {
        match edge.to_ascii_lowercase().as_str() {
            "right" | "bottom" | "x-end" | "y-end" => shape_sub_100pct(off),
            _ => off.clone(),
        }
    };
    match toks {
        [a] => {
            if let Some(w) = a.ident() {
                if is_v(w) {
                    return Some([CV::Token(Token::Percentage(50.0)), coord_y(a)?]);
                }
                return Some([coord_x(a)?, CV::Token(Token::Percentage(50.0))]);
            }
            Some([(**a).clone(), CV::Token(Token::Percentage(50.0))])
        }
        [a, b] => {
            let a_v = a.ident().is_some_and(is_v);
            let b_h = b.ident().is_some_and(is_h);
            if a_v || b_h {
                Some([coord_x(b)?, coord_y(a)?])
            } else {
                Some([coord_x(a)?, coord_y(b)?])
            }
        }
        [a, b, c] => {
            if let Some(aw) = a.ident() {
                if b.ident().is_none() {
                    if is_h(aw) {
                        return Some([edge_off(aw, b), coord_y(c)?]);
                    }
                    if is_v(aw) {
                        return Some([coord_x(c)?, edge_off(aw, b)]);
                    }
                }
                if let Some(bw) = b.ident() {
                    if is_h(bw) {
                        return Some([edge_off(bw, c), coord_y(a)?]);
                    }
                    if is_v(bw) {
                        return Some([coord_x(a)?, edge_off(bw, c)]);
                    }
                }
            }
            None
        }
        [a, b, c, d] => {
            let (Some(aw), Some(cw)) = (a.ident(), c.ident()) else { return None };
            if is_h(aw) && is_v(cw) {
                Some([edge_off(aw, b), edge_off(cw, d)])
            } else if is_v(aw) && is_h(cw) {
                Some([edge_off(cw, d), edge_off(aw, b)])
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_basic_rect(name: &str, values: &[CV]) -> Option<([CV; 4], [CV; 4], [CV; 4])> {
    let items = non_ws(values);
    let rpos = items.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("round")));
    let main = &items[..rpos.unwrap_or(items.len())];
    let sides = match name.to_ascii_lowercase().as_str() {
        "inset" => shape_expand4(main)?,
        "rect" => {
            if main.len() != 4 {
                return None;
            }
            let is_auto = |v: &CV| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("auto"));
            let t = if is_auto(main[0]) { CV::Token(Token::Percentage(0.0)) } else { (*main[0]).clone() };
            let r = if is_auto(main[1]) { CV::Token(Token::Percentage(0.0)) } else { shape_sub_100pct(main[1]) };
            let b = if is_auto(main[2]) { CV::Token(Token::Percentage(0.0)) } else { shape_sub_100pct(main[2]) };
            let l = if is_auto(main[3]) { CV::Token(Token::Percentage(0.0)) } else { (*main[3]).clone() };
            [t, r, b, l]
        }
        "xywh" => {
            if main.len() != 4 {
                return None;
            }
            let (x, y, w, h) = (main[0], main[1], main[2], main[3]);
            let t = (*y).clone();
            let r = shape_sub_100pct(&shape_add_cv(x, w));
            let b = shape_sub_100pct(&shape_add_cv(y, h));
            let l = (*x).clone();
            [t, r, b, l]
        }
        _ => return None,
    };
    let (rx, ry) = if let Some(rp) = rpos {
        let rtoks = &items[rp + 1..];
        if let Some(slash) = rtoks.iter().position(|v| **v == CV::Token(Token::Delim('/'))) {
            (shape_expand4(&rtoks[..slash])?, shape_expand4(&rtoks[slash + 1..])?)
        } else {
            let rx = shape_expand4(rtoks)?;
            (rx.clone(), rx)
        }
    } else {
        let z = [shape_zero_px(), shape_zero_px(), shape_zero_px(), shape_zero_px()];
        (z.clone(), z)
    };
    Some((sides, rx, ry))
}

fn emit_inset_cv(sides: [CV; 4], rx: [CV; 4], ry: [CV; 4]) -> CV {
    let mut vals: Vec<CV> = Vec::new();
    for (i, s) in shape_reduce4(sides).into_iter().enumerate() {
        if i > 0 {
            vals.push(CV::Token(Token::Whitespace));
        }
        vals.push(s);
    }
    let all_zero = rx.iter().chain(ry.iter()).all(shape_is_zero_cv);
    if !all_zero {
        vals.push(CV::Token(Token::Whitespace));
        vals.push(CV::Token(Token::Ident("round".into())));
        let rx_red = shape_reduce4(rx);
        let ry_red = shape_reduce4(ry);
        for r in &rx_red {
            vals.push(CV::Token(Token::Whitespace));
            vals.push(r.clone());
        }
        if rx_red != ry_red {
            vals.push(CV::Token(Token::Whitespace));
            vals.push(CV::Token(Token::Delim('/')));
            for r in &ry_red {
                vals.push(CV::Token(Token::Whitespace));
                vals.push(r.clone());
            }
        }
    }
    CV::Function { name: "inset".into(), values: vals }
}

fn parse_circle_cv(values: &[CV]) -> Option<(CV, [CV; 2], bool)> {
    let items = non_ws(values);
    let at_pos = items.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("at")));
    let (rad_toks, pos_toks) = match at_pos {
        Some(p) => (&items[..p], Some(&items[p + 1..])),
        None => (items.as_slice(), None),
    };
    if rad_toks.len() != 1 || rad_toks[0].ident().is_some() {
        return None;
    }
    let pos = match pos_toks {
        Some(pt) => shape_pos_cv(pt)?,
        None => [CV::Token(Token::Percentage(50.0)), CV::Token(Token::Percentage(50.0))],
    };
    Some(((*rad_toks[0]).clone(), pos, pos_toks.is_some()))
}

fn parse_ellipse_cv(values: &[CV]) -> Option<(CV, CV, [CV; 2], bool)> {
    let items = non_ws(values);
    let at_pos = items.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("at")));
    let (rad_toks, pos_toks) = match at_pos {
        Some(p) => (&items[..p], Some(&items[p + 1..])),
        None => (items.as_slice(), None),
    };
    if rad_toks.len() != 2 || rad_toks[0].ident().is_some() || rad_toks[1].ident().is_some() {
        return None;
    }
    let pos = match pos_toks {
        Some(pt) => shape_pos_cv(pt)?,
        None => [CV::Token(Token::Percentage(50.0)), CV::Token(Token::Percentage(50.0))],
    };
    Some(((*rad_toks[0]).clone(), (*rad_toks[1]).clone(), pos, pos_toks.is_some()))
}

fn parse_polygon_cv(values: &[CV]) -> Option<(bool, CV, Vec<[CV; 2]>)> {
    let segs: Vec<Vec<&CV>> = values
        .split(|v| *v == CV::Token(Token::Comma))
        .map(non_ws)
        .collect();
    if segs.is_empty() {
        return None;
    }
    let mut even_odd = false;
    let mut round = shape_zero_px();
    let mut start_idx = 0;
    let first = &segs[0];
    let has_hdr = first.iter().any(|v| {
        v.ident().is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "nonzero" | "evenodd" | "round"))
    });
    if has_hdr {
        let mut i = 0;
        while i < first.len() {
            if let Some(w) = first[i].ident() {
                match w.to_ascii_lowercase().as_str() {
                    "nonzero" => { even_odd = false; i += 1; }
                    "evenodd" => { even_odd = true; i += 1; }
                    "round" => {
                        round = (**first.get(i + 1)?).clone();
                        i += 2;
                    }
                    _ => return None,
                }
            } else {
                return None;
            }
        }
        start_idx = 1;
    }
    let mut pts = Vec::with_capacity(segs.len().saturating_sub(start_idx));
    for seg in &segs[start_idx..] {
        if seg.len() != 2 {
            return None;
        }
        pts.push([(*seg[0]).clone(), (*seg[1]).clone()]);
    }
    if pts.is_empty() {
        return None;
    }
    Some((even_odd, round, pts))
}

fn emit_polygon_cv(even_odd: bool, round: CV, pts: Vec<[CV; 2]>) -> CV {
    let mut vals: Vec<CV> = Vec::new();
    let has_round = !shape_is_zero_cv(&round);
    if even_odd {
        vals.push(CV::Token(Token::Ident("evenodd".into())));
    }
    if has_round {
        if !vals.is_empty() {
            vals.push(CV::Token(Token::Whitespace));
        }
        vals.push(CV::Token(Token::Ident("round".into())));
        vals.push(CV::Token(Token::Whitespace));
        vals.push(round);
    }
    if !vals.is_empty() {
        vals.push(CV::Token(Token::Comma));
        vals.push(CV::Token(Token::Whitespace));
    }
    for (i, [x, y]) in pts.into_iter().enumerate() {
        if i > 0 {
            vals.push(CV::Token(Token::Comma));
            vals.push(CV::Token(Token::Whitespace));
        }
        vals.push(x);
        vals.push(CV::Token(Token::Whitespace));
        vals.push(y);
    }
    CV::Function { name: "polygon".into(), values: vals }
}

fn is_default_center_pos(pos: &[CV; 2]) -> bool {
    matches!(
        (&pos[0], &pos[1]),
        (CV::Token(Token::Percentage(x)), CV::Token(Token::Percentage(y)))
            if (*x - 50.0).abs() < 1e-4 && (*y - 50.0).abs() < 1e-4
    )
}

fn interpolate_basic_shape(from: &[CV], to: &[CV], t: f64, is_clip_path: bool) -> Option<Vec<CV>> {
    let (fa, box_a) = split_basic_shape(from, is_clip_path)?;
    let (fb, box_b) = split_basic_shape(to, is_clip_path)?;
    if box_a != box_b {
        return None;
    }
    let (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb }) = (fa, fb) else {
        return None;
    };
    let la = na.to_ascii_lowercase();
    let lb = nb.to_ascii_lowercase();
    let is_rect = |s: &str| matches!(s, "inset" | "rect" | "xywh");
    let func = if is_rect(&la) && is_rect(&lb) {
        let (sa, rxa, rya) = parse_basic_rect(&la, va)?;
        let (sb, rxb, ryb) = parse_basic_rect(&lb, vb)?;
        let mut sides = Vec::with_capacity(4);
        let mut rx = Vec::with_capacity(4);
        let mut ry = Vec::with_capacity(4);
        for i in 0..4 {
            sides.push(mix_item(&sa[i], &sb[i], t, false)?);
            rx.push(clamp_non_negative(mix_item(&rxa[i], &rxb[i], t, false)?));
            ry.push(clamp_non_negative(mix_item(&rya[i], &ryb[i], t, false)?));
        }
        emit_inset_cv(sides.try_into().ok()?, rx.try_into().ok()?, ry.try_into().ok()?)
    } else if la == "circle" && lb == "circle" {
        let (ra, pa, exp_a) = parse_circle_cv(va)?;
        let (rb, pb, exp_b) = parse_circle_cv(vb)?;
        let r = clamp_non_negative(mix_item(&ra, &rb, t, false)?);
        let px = mix_item(&pa[0], &pb[0], t, false)?;
        let py = mix_item(&pa[1], &pb[1], t, false)?;
        let mut vals = vec![r];
        if exp_a || exp_b || !is_default_center_pos(&[px.clone(), py.clone()]) {
            vals.extend([
                CV::Token(Token::Whitespace),
                CV::Token(Token::Ident("at".into())),
                CV::Token(Token::Whitespace),
                px,
                CV::Token(Token::Whitespace),
                py,
            ]);
        }
        CV::Function { name: "circle".into(), values: vals }
    } else if la == "ellipse" && lb == "ellipse" {
        let (rxa, rya, pa, exp_a) = parse_ellipse_cv(va)?;
        let (rxb, ryb, pb, exp_b) = parse_ellipse_cv(vb)?;
        let rx = clamp_non_negative(mix_item(&rxa, &rxb, t, false)?);
        let ry = clamp_non_negative(mix_item(&rya, &ryb, t, false)?);
        let px = mix_item(&pa[0], &pb[0], t, false)?;
        let py = mix_item(&pa[1], &pb[1], t, false)?;
        let mut vals = vec![rx, CV::Token(Token::Whitespace), ry];
        if exp_a || exp_b || !is_default_center_pos(&[px.clone(), py.clone()]) {
            vals.extend([
                CV::Token(Token::Whitespace),
                CV::Token(Token::Ident("at".into())),
                CV::Token(Token::Whitespace),
                px,
                CV::Token(Token::Whitespace),
                py,
            ]);
        }
        CV::Function { name: "ellipse".into(), values: vals }
    } else if la == "polygon" && lb == "polygon" {
        let (eoa, ra, pts_a) = parse_polygon_cv(va)?;
        let (eob, rb, pts_b) = parse_polygon_cv(vb)?;
        if eoa != eob || pts_a.len() != pts_b.len() {
            return None;
        }
        let r = clamp_non_negative(mix_item(&ra, &rb, t, false)?);
        let mut pts = Vec::with_capacity(pts_a.len());
        for (a, b) in pts_a.iter().zip(&pts_b) {
            pts.push([mix_item(&a[0], &b[0], t, false)?, mix_item(&a[1], &b[1], t, false)?]);
        }
        emit_polygon_cv(eoa, r, pts)
    } else if la == "path" && lb == "path" {
        crate::shape::interpolate_svg_path_fn_abs(va, vb, t)?
    } else if matches!(la.as_str(), "shape" | "path") && matches!(lb.as_str(), "shape" | "path") {
        let sa = if la == "path" {
            let CV::Function { values, .. } = crate::shape::path_fn_to_shape_cv(va)? else { return None };
            values
        } else {
            crate::shape::normalize_shape_fill_rule(va)
        };
        let sb = if lb == "path" {
            let CV::Function { values, .. } = crate::shape::path_fn_to_shape_cv(vb)? else { return None };
            values
        } else {
            crate::shape::normalize_shape_fill_rule(vb)
        };
        crate::shape::interpolate_shape_fn(&sa, &sb, t)?
    } else {
        return None;
    };
    Some(wrap_shape_box(func, box_a, is_clip_path))
}

fn compose_basic_shape(base: &[CV], val: &[CV], is_clip_path: bool) -> Option<Vec<CV>> {
    let (fa, box_a) = split_basic_shape(base, is_clip_path)?;
    let (fb, box_b) = split_basic_shape(val, is_clip_path)?;
    if box_a != box_b {
        return None;
    }
    let (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb }) = (fa, fb) else {
        return None;
    };
    let la = na.to_ascii_lowercase();
    let lb = nb.to_ascii_lowercase();
    let is_rect = |s: &str| matches!(s, "inset" | "rect" | "xywh");
    let func = if is_rect(&la) && is_rect(&lb) {
        let (sa, rxa, rya) = parse_basic_rect(&la, va)?;
        let (sb, rxb, ryb) = parse_basic_rect(&lb, vb)?;
        let mut sides = Vec::with_capacity(4);
        let mut rx = Vec::with_capacity(4);
        let mut ry = Vec::with_capacity(4);
        for i in 0..4 {
            sides.push(compose_add_item(&sa[i], &sb[i])?);
            rx.push(clamp_non_negative(compose_add_item(&rxa[i], &rxb[i])?));
            ry.push(clamp_non_negative(compose_add_item(&rya[i], &ryb[i])?));
        }
        emit_inset_cv(sides.try_into().ok()?, rx.try_into().ok()?, ry.try_into().ok()?)
    } else if la == "circle" && lb == "circle" {
        let (ra, pa, exp_a) = parse_circle_cv(va)?;
        let (rb, pb, exp_b) = parse_circle_cv(vb)?;
        let r = clamp_non_negative(compose_add_item(&ra, &rb)?);
        let px = compose_add_item(&pa[0], &pb[0])?;
        let py = compose_add_item(&pa[1], &pb[1])?;
        let mut vals = vec![r];
        if exp_a || exp_b || !is_default_center_pos(&[px.clone(), py.clone()]) {
            vals.extend([
                CV::Token(Token::Whitespace),
                CV::Token(Token::Ident("at".into())),
                CV::Token(Token::Whitespace),
                px,
                CV::Token(Token::Whitespace),
                py,
            ]);
        }
        CV::Function { name: "circle".into(), values: vals }
    } else if la == "ellipse" && lb == "ellipse" {
        let (rxa, rya, pa, exp_a) = parse_ellipse_cv(va)?;
        let (rxb, ryb, pb, exp_b) = parse_ellipse_cv(vb)?;
        let rx = clamp_non_negative(compose_add_item(&rxa, &rxb)?);
        let ry = clamp_non_negative(compose_add_item(&rya, &ryb)?);
        let px = compose_add_item(&pa[0], &pb[0])?;
        let py = compose_add_item(&pa[1], &pb[1])?;
        let mut vals = vec![rx, CV::Token(Token::Whitespace), ry];
        if exp_a || exp_b || !is_default_center_pos(&[px.clone(), py.clone()]) {
            vals.extend([
                CV::Token(Token::Whitespace),
                CV::Token(Token::Ident("at".into())),
                CV::Token(Token::Whitespace),
                px,
                CV::Token(Token::Whitespace),
                py,
            ]);
        }
        CV::Function { name: "ellipse".into(), values: vals }
    } else if la == "polygon" && lb == "polygon" {
        let (eoa, ra, pts_a) = parse_polygon_cv(va)?;
        let (eob, rb, pts_b) = parse_polygon_cv(vb)?;
        if eoa != eob || pts_a.len() != pts_b.len() {
            return None;
        }
        let r = clamp_non_negative(compose_add_item(&ra, &rb)?);
        let mut pts = Vec::with_capacity(pts_a.len());
        for (a, b) in pts_a.iter().zip(&pts_b) {
            pts.push([compose_add_item(&a[0], &b[0])?, compose_add_item(&a[1], &b[1])?]);
        }
        emit_polygon_cv(eoa, r, pts)
    } else if la == "path" && lb == "path" {
        crate::shape::compose_svg_path_fn(va, vb)?
    } else if matches!(la.as_str(), "shape" | "path") && matches!(lb.as_str(), "shape" | "path") {
        let sa = if la == "path" {
            let CV::Function { values, .. } = crate::shape::path_fn_to_shape_cv(va)? else { return None };
            values
        } else {
            crate::shape::normalize_shape_fill_rule(va)
        };
        let sb = if lb == "path" {
            let CV::Function { values, .. } = crate::shape::path_fn_to_shape_cv(vb)? else { return None };
            values
        } else {
            crate::shape::normalize_shape_fill_rule(vb)
        };
        crate::shape::compose_shape_fn(&sa, &sb)?
    } else {
        return None;
    };
    Some(wrap_shape_box(func, box_a, is_clip_path))
}

fn compose_path_prop(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let nb = non_ws(base);
    let nv = non_ws(val);
    if let (
        [CV::Function { name: na, values: va }],
        [CV::Function { name: nb_name, values: vb }],
    ) = (nb.as_slice(), nv.as_slice())
    {
        if na.eq_ignore_ascii_case("path") && nb_name.eq_ignore_ascii_case("path") {
            return crate::shape::compose_svg_path_fn(va, vb).map(|c| vec![c]);
        }
        if na.eq_ignore_ascii_case("ray") && nb_name.eq_ignore_ascii_case("ray") {
            let a_items = non_ws(va);
            let b_items = non_ws(vb);
            if a_items.len() == b_items.len() && !a_items.is_empty() {
                let mut out = Vec::new();
                for (i, (&x, &y)) in a_items.iter().zip(&b_items).enumerate() {
                    if i > 0 {
                        out.push(CV::Token(Token::Whitespace));
                    }
                    match (x, y) {
                        (CV::Token(Token::Dimension(da, ua)), CV::Token(Token::Dimension(db, ub)))
                            if ua.eq_ignore_ascii_case(ub) =>
                        {
                            out.push(CV::Token(Token::Dimension(da + db, ua.clone())));
                        }
                        (CV::Token(Token::Ident(ia)), CV::Token(Token::Ident(ib)))
                            if ia.eq_ignore_ascii_case(ib) =>
                        {
                            out.push(x.clone());
                        }
                        _ => return None,
                    }
                }
                return Some(vec![CV::Function { name: "ray".into(), values: out }]);
            }
        }
    }
    None
}

/// Lists of lengths (`translate`) added item by item, the shorter padded with zeros.
fn compose_lists(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let items = |v: &[CV]| -> Vec<CV> {
        if values::keyword(v).as_deref() == Some("none") { Vec::new() } else { non_ws(v).into_iter().cloned().collect() }
    };
    let (mut a, mut b) = (items(base), items(val));
    let zero = CV::Token(Token::Number(0.0, false));
    while a.len() < b.len() {
        a.push(zero.clone());
    }
    while b.len() < a.len() {
        b.push(zero.clone());
    }
    if a.is_empty() {
        return Some(vec![CV::Token(Token::Ident("none".into()))]);
    }
    let mut out = Vec::new();
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        let sum = compose_add(std::slice::from_ref(x), std::slice::from_ref(y));
        if sum.len() != 1 {
            return None;
        }
        out.extend(sum);
    }
    Some(out)
}

fn compose_add_prop(property: &str, base: &[CV], val: &[CV]) -> Vec<CV> {
    if matches!(property, "grid-template-columns" | "grid-template-rows") {
        if let Some(composed) = compose_track_list(base, val) {
            return composed;
        }
    }
    let (bx, vx) = (non_ws(base), non_ws(val));
    if bx.is_empty() || bx.len() != vx.len() {
        return val.to_vec();
    }
    let mut out = Vec::with_capacity(bx.len() * 2);
    for (i, (&a, &b)) in bx.iter().zip(vx.iter()).enumerate() {
        if i > 0 {
            out.push(CV::Token(Token::Whitespace));
        }
        let Some(mut item) = compose_add_item(a, b) else {
            return val.to_vec();
        };
        if is_integer_property(property) {
            if let CV::Token(Token::Number(n, _)) = item {
                item = CV::Token(Token::Number(((n as f64) + 0.5).floor() as f32, true));
            }
        }
        out.push(item);
    }
    clamp_property_values(property, out)
}

fn compose_track_list(base: &[CV], val: &[CV]) -> Option<Vec<CV>> {
    let a = non_ws(base);
    let b = non_ws(val);
    if a.is_empty() || b.is_empty() || is_none(base) || is_none(val) {
        return None;
    }
    fn split_entries<'a>(items: &[&'a CV]) -> (Vec<(Option<&'a CV>, &'a CV)>, Option<&'a CV>) {
        let mut out = Vec::new();
        let mut pending: Option<&'a CV> = None;
        for &v in items {
            if matches!(v, CV::Block { open: '[', .. }) {
                pending = Some(v);
            } else {
                out.push((pending.take(), v));
            }
        }
        (out, pending)
    }
    fn add_breadth(p: &CV, q: &CV) -> CV {
        match (p, q) {
            (CV::Token(Token::Dimension(a, ua)), CV::Token(Token::Dimension(b, ub)))
                if ua.eq_ignore_ascii_case("fr") && ub.eq_ignore_ascii_case("fr") =>
            {
                CV::Token(Token::Dimension((a + b).max(0.0), "fr".into()))
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("minmax") && nb.eq_ignore_ascii_case("minmax") =>
            {
                let mut pa = va.split(|v| *v == CV::Token(Token::Comma));
                let mut pb = vb.split(|v| *v == CV::Token(Token::Comma));
                if let (Some(a0s), Some(a1s), Some(b0s), Some(b1s)) = (pa.next(), pa.next(), pb.next(), pb.next()) {
                    if let (Some(a0), Some(a1), Some(b0), Some(b1)) = (non_ws(a0s).first(), non_ws(a1s).first(), non_ws(b0s).first(), non_ws(b1s).first()) {
                        return CV::Function {
                            name: "minmax".into(),
                            values: vec![add_breadth(a0, b0), CV::Token(Token::Comma), CV::Token(Token::Whitespace), add_breadth(a1, b1)],
                        };
                    }
                }
                q.clone()
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("fit-content") && nb.eq_ignore_ascii_case("fit-content") =>
            {
                if let (Some(a0), Some(b0)) = (non_ws(va).first(), non_ws(vb).first()) {
                    return CV::Function { name: "fit-content".into(), values: vec![add_breadth(a0, b0)] };
                }
                q.clone()
            }
            (CV::Function { name: na, values: va }, CV::Function { name: nb, values: vb })
                if na.eq_ignore_ascii_case("repeat") && nb.eq_ignore_ascii_case("repeat") =>
            {
                if let (Some(ca), Some(cb)) = (
                    va.iter().position(|v| *v == CV::Token(Token::Comma)),
                    vb.iter().position(|v| *v == CV::Token(Token::Comma)),
                ) {
                    if non_ws(&va[..ca]) == non_ws(&vb[..cb]) {
                        if let Some(inner) = compose_track_list(&va[ca + 1..], &vb[cb + 1..]) {
                            let mut values = va[..ca].to_vec();
                            values.push(CV::Token(Token::Comma));
                            values.push(CV::Token(Token::Whitespace));
                            values.extend(inner);
                            return CV::Function { name: "repeat".into(), values };
                        }
                    }
                }
                q.clone()
            }
            _ => {
                let is_fr = |v: &CV| matches!(v, CV::Token(Token::Dimension(_, u)) if u.eq_ignore_ascii_case("fr"));
                if is_fr(p) || is_fr(q) {
                    return q.clone();
                }
                compose_add(std::slice::from_ref(p), std::slice::from_ref(q)).into_iter().next().unwrap_or_else(|| q.clone())
            }
        }
    }
    let (ea, _) = split_entries(&a);
    let (eb, tail_b) = split_entries(&b);
    if ea.len() != eb.len() {
        return None;
    }
    let mut out = Vec::new();
    for ((_, pa), (nb, pb)) in ea.iter().zip(&eb) {
        if let Some(names) = nb {
            if !out.is_empty() {
                out.push(CV::Token(Token::Whitespace));
            }
            out.push((*names).clone());
        }
        if !out.is_empty() {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(add_breadth(pa, pb));
    }
    if let Some(names) = tail_b {
        if !out.is_empty() {
            out.push(CV::Token(Token::Whitespace));
        }
        out.push(names.clone());
    }
    Some(out)
}

pub(crate) fn compose_add_item(a: &CV, b: &CV) -> Option<CV> {
    use Token::*;
    Some(match (a, b) {
        (CV::Token(Number(x, _)), CV::Token(Number(y, _))) => CV::Token(Number(x + y, false)),
        (CV::Token(Dimension(x, u)), CV::Token(Dimension(y, v))) if u.eq_ignore_ascii_case(v) => CV::Token(Dimension(x + y, u.clone())),
        (CV::Token(Percentage(x)), CV::Token(Percentage(y))) => CV::Token(Percentage(x + y)),
        (CV::Token(Number(x, _)), CV::Token(Dimension(y, u))) if *x == 0.0 => CV::Token(Dimension(*y, u.clone())),
        (CV::Token(Dimension(x, u)), CV::Token(Number(y, _))) if *y == 0.0 => CV::Token(Dimension(*x, u.clone())),
        (CV::Token(Number(x, _)), CV::Token(Percentage(y))) if *x == 0.0 => CV::Token(Percentage(*y)),
        (CV::Token(Percentage(x)), CV::Token(Number(y, _))) if *y == 0.0 => CV::Token(Percentage(*x)),
        (CV::Token(Number(x, _)), y) if *x == 0.0 && is_quantity(y) => y.clone(),
        (x, CV::Token(Number(y, _))) if *y == 0.0 && is_quantity(x) => x.clone(),
        (x, y) if is_quantity(x) && is_quantity(y) => CV::Function {
            name: "calc".into(),
            values: vec![x.clone(), CV::Token(Whitespace), CV::Token(Delim('+')), CV::Token(Whitespace), y.clone()],
        },
        _ => {
            if !values::mentions_currentcolor(a) && !values::mentions_currentcolor(b) {
                if let (Some(x), Some(y)) = (as_color(a), as_color(b)) {
                    return Some(color_value(add_colors(x, y)));
                }
            }
            return None;
        }
    })
}

fn compose_add(base: &[CV], val: &[CV]) -> Vec<CV> {
    let (bx, vx) = (non_ws(base), non_ws(val));
    if bx.len() != 1 || vx.len() != 1 {
        return val.to_vec();
    }
    compose_add_item(bx[0], vx[0]).map(|v| vec![v]).unwrap_or_else(|| val.to_vec())
}

/// The keyframes of a `@keyframes` rule, with `expand` turning a declaration
/// into longhands (substituting `var()`). Declarations of `animation-*`
/// properties and `!important` ones are ignored (CSS Animations 1 section 4).
pub fn keyframes(frames: &[(Vec<f32>, Vec<slop_css::Declaration>)], mut expand: impl FnMut(&slop_css::Declaration) -> Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>) -> Vec<Keyframe> {
    let mut out = Vec::new();
    for (offsets, decls) in frames {
        let easing = decls.iter().rev().find(|d| d.name == "animation-timing-function").and_then(|d| Easing::parse(&d.value));
        let composite = match decls.iter().rev().find(|d| d.name == "animation-composition").and_then(|d| values::keyword(&d.value)).as_deref() {
            Some("add") => Composite::Add,
            Some("accumulate") => Composite::Accumulate,
            _ => Composite::Replace,
        };
        let values: Vec<(std::borrow::Cow<'static, str>, Vec<CV>)> = decls.iter().filter(|d| !d.important && !d.name.starts_with("animation")).flat_map(&mut expand).collect();
        for &offset in offsets {
            out.push(Keyframe { offset: offset as f64, easing: easing.clone(), composite, values: values.clone() });
        }
    }
    out
}

/// The values a keyframe animation gives its properties at directed
/// iteration `progress`, between the keyframes that set each property.
/// Where no keyframe sits at 0% or 100%, the `underlying` value (the
/// element's own) takes its place (CSS Animations 1 section 4.2).
pub fn keyframe_values(
    frames: &[Keyframe],
    progress: f64,
    before_flag: bool,
    easing: &Easing,
    registry: Option<&crate::registered::Registry>,
    mut underlying: impl FnMut(&str) -> Option<Vec<CV>>,
) -> Vec<(std::borrow::Cow<'static, str>, Vec<CV>)> {
    let mut properties: Vec<std::borrow::Cow<'static, str>> = Vec::new();
    for f in frames {
        for (p, _) in &f.values {
            if !properties.contains(p) {
                properties.push(p.clone());
            }
        }
    }
    let allow_keywords = underlying("interpolate-size")
        .and_then(|v| values::keyword(&v))
        .is_some_and(|k| k == "allow-keywords");
    let mut out = Vec::new();
    for property in properties {
        let is_custom = property.starts_with("--");
        let reg = if is_custom { registry.and_then(|r| r.get(property.as_ref())) } else { None };
        // (offset, easing, value), stable-sorted by offset.
        let mut stops: Vec<(f64, Option<&Easing>, std::borrow::Cow<[CV]>)> = Vec::new();
        let needs_base = frames.iter().any(|f| f.composite != Composite::Replace && f.values.iter().any(|(p, _)| *p == property));
        let mut base_opt = if needs_base { underlying(property.as_ref()) } else { None };
        for f in frames {
            if let Some((_, v)) = f.values.iter().rev().find(|(p, _)| *p == property) {
                let composed = match (f.composite, base_opt.as_deref()) {
                    (Composite::Add | Composite::Accumulate, Some(u)) => {
                        if is_custom {
                            let c = reg.and_then(|r| crate::registered::compose_cv(r, u, v, f.composite == Composite::Accumulate));
                            std::borrow::Cow::Owned(c.unwrap_or_else(|| v.clone()))
                        } else {
                            std::borrow::Cow::Owned(compose_with_keywords(property.as_ref(), u, v, f.composite, allow_keywords))
                        }
                    }
                    _ => std::borrow::Cow::Borrowed(v.as_slice()),
                };
                stops.push((f.offset, f.easing.as_ref(), composed));
            }
        }
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        if base_opt.is_none() && (stops[0].0 > 0.0 || stops[stops.len() - 1].0 < 1.0) {
            base_opt = underlying(property.as_ref());
        }
        if stops[0].0 > 0.0 {
            let v = base_opt.clone().map_or_else(|| stops[0].2.clone(), std::borrow::Cow::Owned);
            stops.insert(0, (0.0, None, v));
        }
        if stops[stops.len() - 1].0 < 1.0 {
            let v = base_opt.map_or_else(|| stops[stops.len() - 1].2.clone(), std::borrow::Cow::Owned);
            stops.push((1.0, None, v));
        }
        let value = if progress >= 1.0 {
            let last = &stops[stops.len() - 1].2;
            if !is_custom && stops.len() >= 2 {
                let prev = &stops[stops.len() - 2].2;
                let prev_items = non_ws(prev);
                let last_items = non_ws(last);
                if prev_items.len() == 1
                    && last_items.len() == 1
                    && is_color_cv(prev_items[0])
                    && is_color_cv(last_items[0])
                    && (is_non_legacy_color_cv(prev_items[0]) || is_non_legacy_color_cv(last_items[0]))
                {
                    mix_with_keywords(property.as_ref(), prev, last, 1.0, allow_keywords)
                } else {
                    last.to_vec()
                }
            } else {
                last.to_vec()
            }
        } else {
            let i = stops.iter().rposition(|s| s.0 <= progress).unwrap_or(0).min(stops.len() - 2);
            let (a, b) = (&stops[i], &stops[i + 1]);
            let local = if b.0 > a.0 { (progress - a.0) / (b.0 - a.0) } else { 1.0 };
            let eased = a.1.unwrap_or(easing).apply(local, before_flag);
            if is_custom {
                reg.and_then(|r| crate::registered::interpolate_cv(r, &a.2, &b.2, eased))
                    .unwrap_or_else(|| if eased < 0.5 { a.2.to_vec() } else { b.2.to_vec() })
            } else {
                mix_with_keywords(property.as_ref(), &a.2, &b.2, eased, allow_keywords)
            }
        };
        out.push((property, value));
    }
    out
}

// ----- The timeline ----------------------------------------------------------------------------

/// A running CSS animation: when it started, and when it was paused.
#[derive(Clone, Debug)]
struct Running {
    /// Its number for scripts (`CSSAnimation` objects).
    id: u64,
    name: String,
    /// Its place in `animation-name`.
    index: usize,
    spec: AnimationSpec,
    start: f64,
    paused_at: Option<f64>,
    /// Paused (`Some(true)`) or played (`Some(false)`) by a script, which
    /// wins over `animation-play-state` from then on (CSS Animations 2
    /// section 4.2).
    script_paused: Option<bool>,
    /// Cancelled by a script: no effect until its name leaves and comes back.
    cancelled: bool,
    /// Its `animationstart` has been told of.
    started: bool,
    /// Last iteration index reported via `animationiteration`.
    last_iter: u64,
    /// Its `animationend` has been told of.
    ended: bool,
}

/// Something scripts hear of: an animation starting or ending, a
/// transition ending (CSS Animations 1 section 4, CSS Transitions 1 section 6).
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineEvent {
    /// The element and pseudo-element (see [`Animations::key`]).
    pub key: u64,
    /// "animationstart", "animationend" or "transitionend".
    pub kind: &'static str,
    /// The animation's name, or the transition's property.
    pub name: String,
    /// Seconds the animation or transition ran.
    pub elapsed: f64,
}

/// A running CSS transition (CSS Transitions 1 section 3).
#[derive(Clone, Debug)]
struct Transition {
    id: u64,
    property: std::borrow::Cow<'static, str>,
    reg: Option<crate::registered::Registration>,
    /// When a script paused it.
    paused_at: Option<f64>,
    from: Vec<CV>,
    to: Vec<CV>,
    start: f64,
    delay: f64,
    duration: f64,
    easing: Easing,
    /// For reversing a transition half way (section 3.1).
    reversing_from: Vec<CV>,
    shortening: f64,
    started: bool,
    allow_keywords: bool,
}

impl Transition {
    fn end(&self) -> f64 {
        if self.paused_at.is_some() {
            return f64::INFINITY;
        }
        self.start + self.delay + self.duration
    }

    fn start_elapsed(&self) -> f64 {
        (-self.delay).max(0.0).min(self.duration) / 1000.0
    }

    fn elapsed_at(&self, now: f64) -> f64 {
        (self.paused_at.unwrap_or(now) - (self.start + self.delay)).clamp(0.0, self.duration) / 1000.0
    }

    fn output_progress(&self, now: f64) -> f64 {
        let now = self.paused_at.unwrap_or(now);
        let local = now - self.start - self.delay;
        let p = if self.duration > 0.0 { (local / self.duration).clamp(0.0, 1.0) } else if local >= 0.0 { 1.0 } else { 0.0 };
        self.easing.apply(p, local < 0.0)
    }

    fn value_at(&self, now: f64) -> Vec<CV> {
        let p = self.output_progress(now);
        if self.property.starts_with("--") {
            self.reg
                .as_ref()
                .and_then(|r| crate::registered::interpolate_cv(r, &self.from, &self.to, p))
                .unwrap_or_else(|| if p < 0.5 { self.from.clone() } else { self.to.clone() })
        } else {
            mix_with_keywords(self.property.as_ref(), &self.from, &self.to, p, self.allow_keywords)
        }
    }
}

/// SLOP_DEBUG_ANIM: name the animations that keep a page restyling.
fn debug_animations() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SLOP_DEBUG_ANIM").is_some())
}

/// Compositor-only animated properties for one element at a given timestamp.
#[derive(Clone, Debug, PartialEq)]
pub struct CompositorValues {
    /// Whether this node actively animates `transform` (when `false`, `matrix`
    /// and `translate` are only the element's static base values and 3D
    /// transforms on the layer stay untouched).
    pub animates_transform: bool,
    /// 2×2 linear transform `[a, b, c, d]` (`None` = identity `[1, 0, 0, 1]`).
    pub matrix: Option<[f32; 4]>,
    /// Translation `(tx, ty)` resolved against the element's border-box size.
    pub translate: Option<(crate::Length, crate::Length)>,
    /// Group opacity (`Some(0.0..=1.0)` when this node animates `opacity`).
    pub opacity: Option<f32>,
}

/// One active keyframe animation tracked for zero-relayout GPU sampling.
#[derive(Clone, Debug)]
pub struct CompositorAnim {
    pub spec: AnimationSpec,
    pub start: f64,
    pub frames: Vec<Keyframe>,
}

/// Per-element state captured during a style pass so `transform` / `opacity`
/// animations and transitions can be sampled at 60+ fps without restyling or
/// laying out the document.
#[derive(Clone, Debug)]
pub struct CompositorTrack {
    pub font_size: f32,
    pub root_font_size: f32,
    pub env: slop_css::MediaEnv,
    pub animates_transform: bool,
    pub animates_opacity: bool,
    pub underlying_transform: Option<Vec<CV>>,
    pub underlying_opacity: Option<Vec<CV>>,
    pub base_matrix: Option<[f32; 4]>,
    pub base_translate: Option<(crate::Length, crate::Length)>,
    pub base_opacity: f32,
    pub anims: Vec<CompositorAnim>,
}

type TransitionValues = Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>;

/// Shared before-change snapshot for stationary elements, reused across
/// look-alike elements via style sharing without cloning `ComputedStyle` or
/// `Vec<CV>` per element.
#[derive(Clone, Debug)]
pub(crate) struct StaticBeforeChange {
    pub(crate) style: Box<crate::ComputedStyle>,
    pub(crate) specified: FastMap<&'static str, Vec<CV>>,
    pub(crate) registered: TransitionValues,
    /// Properties overridden by CSS animations on the previous pass (excluded
    /// from transition before-change values).
    pub(crate) excluded: Vec<std::borrow::Cow<'static, str>>,
    /// Explicit overrides written by `ScriptControl::Cancel`.
    pub(crate) patched: TransitionValues,
}

/// Most elements have no transitions, but one can be added in the same
/// change as its target value. Resolve the old value only at that point.
/// Already sampled animations and starting styles keep their explicit list.
#[derive(Clone, Debug)]
enum BeforeChange {
    Values(TransitionValues),
    Static(Arc<StaticBeforeChange>),
}

impl BeforeChange {
    fn value(&self, property: &str) -> Option<Vec<CV>> {
        let find = |values: &TransitionValues| values.iter().find(|(p, _)| p == property).map(|(_, v)| v.clone());
        match self {
            Self::Values(values) => find(values),
            Self::Static(sb) => {
                if let Some(v) = find(&sb.patched) {
                    return Some(v);
                }
                if sb.excluded.iter().any(|e| e.as_ref() == property) {
                    return None;
                }
                if property.starts_with("--") {
                    find(&sb.registered)
                } else {
                    crate::underlying_component(property, sb.specified.get(property).map(Vec::as_slice), &sb.style)
                }
            }
        }
    }
}

/// The animation state of a document across restyles: when each element's
/// animations and transitions started, and the values transitions start
/// from. Keys are per element and pseudo-element (see [`Animations::key`]).
/// Set [`Animations::now`] (milliseconds on any monotonic clock) before
/// each styling pass.
#[derive(Clone, Debug, Default)]
pub struct Animations {
    pub now: f64,
    running: FastMap<u64, Vec<Running>>,
    transitions: FastMap<u64, Vec<Transition>>,
    /// The values the transitionable properties had at the last restyle.
    before_change: FastMap<u64, BeforeChange>,
    touched: std::collections::HashSet<u64>,
    touched_anim: std::collections::HashSet<u64>,
    touched_trans: std::collections::HashSet<u64>,
    active: bool,
    /// The keys whose animations or transitions made the pass active.
    moving: Vec<u64>,
    /// What started and ended in the styling passes since last asked.
    events: Vec<TimelineEvent>,
    /// True while every moving animation/transition in the last pass only
    /// animates compositor properties (`transform` and/or `opacity`) on
    /// non-inline real elements.
    compositor_only: bool,
    /// Active compositor tracks keyed by DOM `NodeId`.
    compositor_tracks: FastMap<usize, CompositorTrack>,
    /// The last number given to an animation or transition.
    last_id: u64,
}

/// A CSS animation or transition as scripts see it (`CSSAnimation`,
/// `CSSTransition`; CSS Animations 2 and CSS Transitions 2).
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptAnimation {
    pub id: u64,
    /// The element and pseudo-element (see [`Animations::key`]).
    pub key: u64,
    pub transition: bool,
    /// The animation's name or the transition's property.
    pub name: String,
    /// Its place in `animation-name` (0 for transitions).
    pub index: usize,
    /// The timeline time its local time counts from (ms).
    pub start: f64,
    /// When it was paused (ms on the timeline).
    pub paused_at: Option<f64>,
    pub delay: f64,
    pub duration: f64,
    pub iterations: f64,
    pub direction: &'static str,
    pub fill: &'static str,
    pub easing: String,
    /// A transition's start and end values.
    pub from: Vec<CV>,
    pub to: Vec<CV>,
    /// Running, paused or finished (`playState` before idle).
    pub play_state: &'static str,
}

/// What a script does to a CSS animation or transition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScriptControl {
    /// Seek to this current time (ms).
    CurrentTime(f64),
    /// Set the start time (ms on the timeline).
    StartTime(f64),
    Pause,
    Play,
    Cancel,
    Finish,
}

impl Animations {
    pub fn new() -> Animations {
        Animations::default()
    }

    /// The key of an element (`pseudo` 0), its `::before` (1) or `::after` (2).
    pub fn key(node: usize, pseudo: u8) -> u64 {
        ((node as u64) << 2) | pseudo as u64
    }

    /// Whether the last styling pass found something that changes with time:
    /// an animation that has not ended or a transition still running. While
    /// this is true, the page should be restyled and repainted every frame.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether any animations or transitions are currently tracked (for tests and diagnostics).
    pub fn is_empty(&self) -> bool {
        self.running.is_empty() && self.transitions.is_empty()
    }

    /// Active CSS animations and transitions on `node` (pseudo 0), as
    /// `(is_transition, name_or_property)` pairs, for Web Animations `getAnimations()`.
    pub fn active_for_node(&self, node: usize) -> Vec<(bool, String)> {
        let key = Self::key(node, 0);
        let mut out = Vec::new();
        if let Some(runs) = self.running.get(&key) {
            for r in runs {
                out.push((false, r.name.clone()));
            }
        }
        if let Some(ts) = self.transitions.get(&key) {
            for t in ts {
                if self.now < t.end() {
                    out.push((true, t.property.to_string()));
                }
            }
        }
        out
    }

    /// Whether any timeline events are queued for delivery.
    pub fn has_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// The animations that started or ended and the transitions that
    /// ended since the last call, in the order found.
    pub fn take_events(&mut self) -> Vec<TimelineEvent> {
        std::mem::take(&mut self.events)
    }

    /// Start a styling pass.
    pub fn begin(&mut self) {
        self.touched.clear();
        self.touched_anim.clear();
        self.touched_trans.clear();
        self.active = false;
        self.moving.clear();
        self.compositor_only = true;
        self.compositor_tracks.clear();
    }

    /// The elements (by node) that the last styling pass found moving: a
    /// window can skip frames while none of them is in view.
    pub fn moving_nodes(&self) -> impl Iterator<Item = usize> + '_ {
        self.moving.iter().map(|k| (k >> 2) as usize)
    }

    /// Minimum remaining time until any non-paused animation or transition
    /// crosses its `delay` (start) or finite `end` (completion). Returns
    /// `Some(Duration::ZERO)` if an event is already due, `Some(min_dur)` if a
    /// finite event is pending, or `None` if no finite event is pending (e.g.
    /// only paused animations or infinite animations already past their delay).
    pub fn next_event_in(&self) -> Option<Duration> {
        let now = self.now;
        if !now.is_finite() {
            return None;
        }
        let mut min_ms: Option<f64> = None;
        let mut consider = |rem_ms: f64| -> bool {
            if !rem_ms.is_finite() {
                return false;
            }
            if rem_ms <= 0.0 {
                min_ms = Some(0.0);
                return true;
            }
            min_ms = Some(match min_ms {
                Some(cur) => cur.min(rem_ms),
                None => rem_ms,
            });
            false
        };
        for r in self.running.values().flatten() {
            if r.cancelled || r.ended || r.paused_at.is_some() || r.script_paused.unwrap_or(r.spec.paused) {
                continue;
            }
            let local = now - r.start;
            if !local.is_finite() {
                continue;
            }
            if !r.started && r.spec.delay.is_finite() && consider(r.spec.delay - local) {
                return Some(Duration::ZERO);
            }
            let active_duration = if r.spec.duration == 0.0 { 0.0 } else { r.spec.duration * r.spec.iterations };
            if active_duration.is_finite() && r.spec.delay.is_finite() {
                let end = r.spec.delay + active_duration;
                if end.is_finite() && consider(end - local) {
                    return Some(Duration::ZERO);
                }
            }
        }
        for t in self.transitions.values().flatten() {
            if t.paused_at.is_some() {
                continue;
            }
            if !t.started && t.start.is_finite() && t.delay.is_finite() && consider((t.start + t.delay) - now) {
                return Some(Duration::ZERO);
            }
            let end = t.end();
            if end.is_finite() && consider(end - now) {
                return Some(Duration::ZERO);
            }
        }
        min_ms.map(|ms| {
            if ms <= 0.0 || !ms.is_finite() {
                Duration::ZERO
            } else {
                let secs = (ms / 1000.0).min(u64::MAX as f64 / 2.0);
                Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
            }
        })
    }

    /// End a styling pass: forget elements that were not styled with
    /// animations or transitions this time (removed, `display: none`, or no
    /// longer animated).
    pub fn finish(&mut self) {
        self.finish_matching(|_| true);
    }

    /// An incremental pass samples all moving elements plus the dirty
    /// subtrees. Untouched elements keep their transition starting values
    /// and completed/paused animations until their style changes.
    pub(crate) fn finish_matching(&mut self, changed: impl Fn(usize) -> bool) {
        let touched = &self.touched;
        let touched_anim = &self.touched_anim;
        let touched_trans = &self.touched_trans;
        let now = self.now;
        self.running.retain(|&k, runs| {
            if touched_anim.contains(&k) || !changed((k >> 2) as usize) {
                true
            } else {
                for r in runs {
                    if !r.ended {
                        let elapsed = (r.paused_at.unwrap_or(now) - r.start).max(0.0) / 1000.0;
                        self.events.push(TimelineEvent { key: k, kind: "animationcancel", name: r.name.clone(), elapsed });
                    }
                }
                false
            }
        });
        self.transitions.retain(|&k, ts| {
            if touched_trans.contains(&k) || !changed((k >> 2) as usize) {
                true
            } else {
                for t in ts {
                    if now < t.end() {
                        let elapsed = t.elapsed_at(now);
                        self.events.push(TimelineEvent { key: k, kind: "transitioncancel", name: t.property.to_string(), elapsed });
                    }
                }
                false
            }
        });
        self.before_change.retain(|k, _| touched.contains(k) || !changed((*k >> 2) as usize));
    }

    pub fn has_before_change(&self, key: u64) -> bool {
        self.before_change.contains_key(&key)
    }

    /// Seed the before-change style for an element that had none (CSS Transitions 2 §2.1 `@starting-style`).
    pub fn seed_before_change(&mut self, key: u64, before: Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>) {
        self.before_change.entry(key).or_insert(BeforeChange::Values(before));
    }

    pub(crate) fn seed_static_before_change(&mut self, key: u64, sb: Arc<StaticBeforeChange>) {
        self.before_change.entry(key).or_insert(BeforeChange::Static(sb));
    }

    pub(crate) fn make_static_before(
        style: &crate::ComputedStyle,
        specified: &FastMap<&'static str, &[CV]>,
        registry: Option<&crate::registered::Registry>,
        excluded: Vec<std::borrow::Cow<'static, str>>,
    ) -> Arc<StaticBeforeChange> {
        let registered = registry.into_iter().flatten().map(|(name, r)| {
            let value = style.custom.get(name).cloned().or_else(|| r.initial.clone()).unwrap_or_default();
            (std::borrow::Cow::Owned(name.clone()), value)
        }).collect();
        Arc::new(StaticBeforeChange {
            style: Box::new(style.clone()),
            specified: specified.iter().map(|(&p, v)| (p, v.to_vec())).collect(),
            registered,
            excluded,
            patched: Vec::new(),
        })
    }

    pub(crate) fn record_static_style(
        &mut self,
        key: u64,
        style: &crate::ComputedStyle,
        specified: &FastMap<&'static str, &[CV]>,
        registry: Option<&crate::registered::Registry>,
    ) -> Arc<StaticBeforeChange> {
        self.touched.insert(key);
        let sb = Self::make_static_before(style, specified, registry, Vec::new());
        self.before_change.insert(key, BeforeChange::Static(Arc::clone(&sb)));
        sb
    }

    pub(crate) fn record_shared_static(&mut self, key: u64, sb: Arc<StaticBeforeChange>) {
        self.touched.insert(key);
        self.before_change.insert(key, BeforeChange::Static(sb));
    }

    pub(crate) fn static_before_change(&self, key: u64) -> Option<Arc<StaticBeforeChange>> {
        match self.before_change.get(&key) {
            Some(BeforeChange::Static(sb)) => Some(Arc::clone(sb)),
            _ => None,
        }
    }

    /// Whether `key` has any running animation or active transition.
    #[inline]
    pub(crate) fn has_active_motion(&self, key: u64) -> bool {
        self.transitions.contains_key(&key) || self.running.contains_key(&key)
    }

    /// Whether `key` has a tracked CSS keyframe animation entry (running, paused, or finished).
    #[inline]
    pub(crate) fn has_running_animation_entry(&self, key: u64) -> bool {
        self.running.contains_key(&key)
    }

    /// Number of queued animation/transition timeline events so far.
    #[inline]
    pub(crate) fn events_len(&self) -> usize {
        self.events.len()
    }

    /// Whether `key`'s stored before-change style is static and equal to `sb`
    /// (fast pointer-equality check first, then structural equality).
    pub(crate) fn static_before_matches(&self, key: u64, sb: &Arc<StaticBeforeChange>) -> bool {
        match self.before_change.get(&key) {
            Some(BeforeChange::Static(old)) => {
                Arc::ptr_eq(old, sb)
                    || (old.excluded.is_empty()
                        && sb.excluded.is_empty()
                        && old.patched.is_empty()
                        && sb.patched.is_empty()
                        && old.registered == sb.registered
                        && *old.style == *sb.style
                        && old.specified == sb.specified)
            }
            _ => false,
        }
    }

    pub fn record_before_change(&mut self, key: u64, before: Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>) {
        self.touched.insert(key);
        self.before_change.insert(key, BeforeChange::Values(before));
    }

    /// The local time of each of an element's animations: new names start
    /// now, names that stay keep their start, paused ones hold their time.
    pub fn animation_times(&mut self, key: u64, specs: &[AnimationSpec]) -> Vec<f64> {
        self.touched.insert(key);
        self.touched_anim.insert(key);
        let now = self.now;
        let mut old = self.running.remove(&key).unwrap_or_default();
        let mut next = Vec::with_capacity(specs.len());
        let mut times = Vec::with_capacity(specs.len());
        for (index, spec) in specs.iter().enumerate() {
            let mut run = match old.iter().position(|r| r.name == spec.name) {
                Some(i) => old.remove(i),
                None => {
                    self.last_id += 1;
                    Running {
                        id: self.last_id,
                        name: spec.name.clone(),
                        index,
                        spec: spec.clone(),
                        start: now,
                        paused_at: None,
                        script_paused: None,
                        cancelled: false,
                        started: false,
                        last_iter: 0,
                        ended: false,
                    }
                }
            };
            run.index = index;
            if run.spec != *spec && run.ended && !run.cancelled {
                // A changed animation that had ended runs its new course
                // from where its time is (it may not have ended any more).
                let local = run.paused_at.unwrap_or(now) - run.start;
                let active = if spec.duration == 0.0 { 0.0 } else { spec.duration * spec.iterations };
                if local < spec.delay + active {
                    run.ended = false;
                }
            }
            run.spec = spec.clone();
            // Once a script paused or played it, animation-play-state no
            // longer decides (CSS Animations 2 section 4.2): script_paused
            // stays.
            if run.cancelled {
                times.push(f64::NAN);
                next.push(run);
                continue;
            }
            let paused = run.script_paused.unwrap_or(spec.paused);
            match (paused, run.paused_at) {
                (true, None) => run.paused_at = Some(now),
                (false, Some(at)) => {
                    run.start += now - at;
                    run.paused_at = None;
                }
                _ => {}
            }
            let spec = &AnimationSpec { paused, ..spec.clone() };
            let local = run.paused_at.unwrap_or(now) - run.start;
            let active_duration = if spec.duration == 0.0 { 0.0 } else { spec.duration * spec.iterations };
            if !run.started && local >= spec.delay {
                run.started = true;
                let elapsed = (-spec.delay).max(0.0).min(active_duration) / 1000.0;
                self.events.push(TimelineEvent { key, kind: "animationstart", name: spec.name.clone(), elapsed });
            }
            if !spec.paused && local < spec.delay + active_duration {
                self.active = true;
                if self.moving.last() != Some(&key) {
                    self.moving.push(key);
                }
                if debug_animations() {
                    eprintln!("[anim] {} running on element {} ({} ms of {} x {})", spec.name, key >> 2, local.round(), spec.duration, spec.iterations);
                }
            }
            if !run.ended && !spec.paused && spec.duration > 0.0 && local > spec.delay && (!active_duration.is_finite() || local < spec.delay + active_duration) {
                let cur_iter = ((local - spec.delay) / spec.duration).floor() as u64;
                if cur_iter > run.last_iter {
                    run.last_iter = cur_iter;
                    self.events.push(TimelineEvent { key, kind: "animationiteration", name: spec.name.clone(), elapsed: (cur_iter as f64 * spec.duration) / 1000.0 });
                }
            }
            if !run.ended && !spec.paused && active_duration.is_finite() && local >= spec.delay + active_duration {
                run.ended = true;
                self.events.push(TimelineEvent { key, kind: "animationend", name: spec.name.clone(), elapsed: active_duration / 1000.0 });
            }
            times.push(local);
            next.push(run);
        }
        for r in old {
            if !r.ended {
                let elapsed = (r.paused_at.unwrap_or(now) - r.start).max(0.0) / 1000.0;
                self.events.push(TimelineEvent { key, kind: "animationcancel", name: r.name, elapsed });
            }
        }
        self.running.insert(key, next);
        times
    }

    /// Start, keep, reverse or cancel an element's transitions given the
    /// after-change values of the properties its `transition-*` lists cover,
    /// and return the current values of those still running
    /// (CSS Transitions 1 section 3, "Starting of transitions").
    pub fn transitions(
        &mut self,
        key: u64,
        specs: &[TransitionSpec],
        after: Vec<(std::borrow::Cow<'static, str>, Vec<CV>)>,
        registry: Option<&crate::registered::Registry>,
    ) -> Vec<(std::borrow::Cow<'static, str>, Vec<CV>)> {
        self.touched.insert(key);
        self.touched_trans.insert(key);
        let now = self.now;
        let before = self.before_change.remove(&key);
        let mut old = self.transitions.remove(&key).unwrap_or_default();
        for done in old.iter().filter(|t| now >= t.end()) {
            // CSS Transitions 1 §6: if a transition enters and exits the active
            // phase in one step (including 0s duration + positive delay), fire
            // `transitionstart` before `transitionend`.
            if !done.started {
                self.events.push(TimelineEvent {
                    key,
                    kind: "transitionstart",
                    name: done.property.to_string(),
                    elapsed: done.start_elapsed(),
                });
            }
            self.events.push(TimelineEvent { key, kind: "transitionend", name: done.property.to_string(), elapsed: done.duration / 1000.0 });
        }
        old.retain(|t| now < t.end());
        let mut next: Vec<Transition> = Vec::new();
        let allow_keywords = after
            .iter()
            .find(|(p, _)| p.as_ref() == "interpolate-size")
            .and_then(|(_, v)| values::keyword(v))
            .is_some_and(|k| k == "allow-keywords");
        for (property, value) in &after {
            let Some(spec) = specs.iter().rev().find(|s| covers(&s.property, property.as_ref())) else { continue };
            let current = old.iter().position(|t| t.property == *property);
            if let Some(i) = current {
                if old[i].to == *value {
                    next.push(old.remove(i));
                    continue;
                }
            }
            if spec.duration.max(0.0) + spec.delay <= 0.0 {
                continue;
            }
            let running = current.map(|i| old.remove(i));
            if let Some(t) = &running {
                self.events.push(TimelineEvent {
                    key,
                    kind: "transitioncancel",
                    name: t.property.to_string(),
                    elapsed: t.elapsed_at(now),
                });
            }
            let from = match &running {
                Some(t) => t.value_at(now),
                None => match before.as_ref().and_then(|b| b.value(property)) {
                    Some(v) => v,
                    None => continue,
                },
            };
            let is_custom = property.starts_with("--");
            let reg = if is_custom { registry.and_then(|r| r.get(property.as_ref())).cloned() } else { None };
            let can_interp = if is_custom {
                reg.as_ref().and_then(|r| crate::registered::interpolate_cv(r, &from, value, 0.5)).is_some()
            } else if is_discrete_only_property(property.as_ref()) {
                false
            } else {
                interpolate_with_keywords(property.as_ref(), &from, value, 0.5, allow_keywords).is_some()
            };
            if from == *value || (!spec.allow_discrete && !can_interp) {
                continue;
            }
            let (mut duration, mut delay, mut shortening, mut reversing_from) = (spec.duration, spec.delay, 1.0, from.clone());
            if let Some(t) = running.as_ref().filter(|t| t.reversing_from == *value) {
                // CSS Transitions 1 §3.1: faster reversing of interrupted transitions.
                shortening = (t.output_progress(now) * t.shortening + (1.0 - t.shortening)).abs().clamp(0.0, 1.0);
                duration *= shortening;
                if delay < 0.0 {
                    delay *= shortening;
                }
                reversing_from = t.to.clone();
            }
            if duration.max(0.0) + delay <= 0.0 {
                continue;
            }
            let elapsed0 = (-delay).max(0.0).min(duration) / 1000.0;
            self.events.push(TimelineEvent { key, kind: "transitionrun", name: property.to_string(), elapsed: elapsed0 });
            let started = delay <= 0.0;
            if started {
                self.events.push(TimelineEvent { key, kind: "transitionstart", name: property.to_string(), elapsed: elapsed0 });
            }
            self.last_id += 1;
            next.push(Transition { id: self.last_id, property: property.clone(), reg, paused_at: None, from, to: value.clone(), start: now, delay, duration, easing: spec.easing.clone(), reversing_from, shortening, started, allow_keywords });
        }
        // Any remaining previously-running transitions were cancelled (e.g.
        // property removed from `transition-property` or target reverted).
        for t in old {
            if now < t.end() {
                let elapsed = t.elapsed_at(now);
                self.events.push(TimelineEvent { key, kind: "transitioncancel", name: t.property.to_string(), elapsed });
            }
        }
        for t in &mut next {
            if !t.started && now >= t.start + t.delay {
                t.started = true;
                let elapsed0 = t.start_elapsed();
                self.events.push(TimelineEvent { key, kind: "transitionstart", name: t.property.to_string(), elapsed: elapsed0 });
            }
        }
        let values = next.iter().map(|t| (t.property.clone(), t.value_at(now))).collect();
        if next.iter().any(|t| now < t.end()) {
            self.active = true;
            self.moving.push(key);
        }
        if !next.is_empty() {
            self.transitions.insert(key, next);
        }
        self.before_change.insert(key, BeforeChange::Values(after));
        values
    }

    /// Lazy variant of [`Self::transitions`] used by `cascaded_style_ex`: only
    /// serializes/parses the properties actually covered by `specs` (and none at
    /// all on first-render or unchanged elements), and records `BeforeChange::Static`
    /// so stationary elements with `transition:` declarations do not pay for all
    /// ~190 transitionable longhands on every restyle.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transitions_lazy(
        &mut self,
        key: u64,
        specs: &[TransitionSpec],
        style: &crate::ComputedStyle,
        specified: &FastMap<&'static str, &[CV]>,
        anim_overrides: &[(std::borrow::Cow<'static, str>, Vec<CV>)],
        registry: Option<&crate::registered::Registry>,
    ) -> Vec<(std::borrow::Cow<'static, str>, Vec<CV>)> {
        self.touched.insert(key);
        self.touched_trans.insert(key);
        let now = self.now;
        let before = self.before_change.remove(&key);
        let mut old = self.transitions.remove(&key).unwrap_or_default();
        for done in old.iter().filter(|t| now >= t.end()) {
            if !done.started {
                self.events.push(TimelineEvent {
                    key,
                    kind: "transitionstart",
                    name: done.property.to_string(),
                    elapsed: done.start_elapsed(),
                });
            }
            self.events.push(TimelineEvent {
                key,
                kind: "transitionend",
                name: done.property.to_string(),
                elapsed: done.duration / 1000.0,
            });
        }
        old.retain(|t| now < t.end());

        // Fast path: unchanged element with no running transitions —
        // before-change and after-change styles (and the set of animation-
        // excluded properties) are equal, so no transition can start and we
        // can reuse the existing `Arc<StaticBeforeChange>` directly without
        // cloning `ComputedStyle` or `specified`.
        if old.is_empty()
            && let Some(BeforeChange::Static(ref sb)) = before
            && sb.patched.is_empty()
            && sb.excluded.len() == anim_overrides.len()
            && sb.excluded.iter().zip(anim_overrides.iter()).all(|(e, (p, _))| e == p)
            && sb.registered.len() == registry.map_or(0, |r| r.len())
            && *sb.style == *style
            && sb.specified.len() == specified.len()
            && specified.iter().all(|(k, v)| sb.specified.get(k).is_some_and(|ov| ov.as_slice() == *v))
        {
            self.before_change.insert(key, before.unwrap());
            return Vec::new();
        }

        let mut next: Vec<Transition> = Vec::new();
        if (before.is_some() || !old.is_empty()) && !specs.is_empty() {
            let allow_keywords = !anim_overrides.iter().any(|o| o.0.as_ref() == "interpolate-size")
                && crate::underlying_component("interpolate-size", specified.get("interpolate-size").copied(), style)
                    .and_then(|v| values::keyword(&v))
                    .is_some_and(|k| k == "allow-keywords");
            let mut consider = |property: std::borrow::Cow<'static, str>, value: Vec<CV>, spec: &TransitionSpec| {
                let current = old.iter().position(|t| t.property == property);
                if let Some(i) = current {
                    if old[i].to == value {
                        next.push(old.remove(i));
                        return;
                    }
                }
                if spec.duration.max(0.0) + spec.delay <= 0.0 {
                    return;
                }
                let running = current.map(|i| old.remove(i));
                if let Some(t) = &running {
                    self.events.push(TimelineEvent {
                        key,
                        kind: "transitioncancel",
                        name: t.property.to_string(),
                        elapsed: t.elapsed_at(now),
                    });
                }
                let from = match &running {
                    Some(t) => t.value_at(now),
                    None => match before.as_ref().and_then(|b| b.value(property.as_ref())) {
                        Some(v) => v,
                        None => return,
                    },
                };
                let is_custom = property.starts_with("--");
                let reg = if is_custom { registry.and_then(|r| r.get(property.as_ref())).cloned() } else { None };
                let can_interp = if is_custom {
                    reg.as_ref().and_then(|r| crate::registered::interpolate_cv(r, &from, &value, 0.5)).is_some()
                } else if is_discrete_only_property(property.as_ref()) {
                    false
                } else {
                    interpolate_with_keywords(property.as_ref(), &from, &value, 0.5, allow_keywords).is_some()
                };
                if from == value || (!spec.allow_discrete && !can_interp) {
                    return;
                }
                let (mut duration, mut delay, mut shortening, mut reversing_from) = (spec.duration, spec.delay, 1.0, from.clone());
                if let Some(t) = running.as_ref().filter(|t| t.reversing_from == value) {
                    shortening = (t.output_progress(now) * t.shortening + (1.0 - t.shortening)).abs().clamp(0.0, 1.0);
                    duration *= shortening;
                    if delay < 0.0 {
                        delay *= shortening;
                    }
                    reversing_from = t.to.clone();
                }
                if duration.max(0.0) + delay <= 0.0 {
                    return;
                }
                let elapsed0 = (-delay).max(0.0).min(duration) / 1000.0;
                self.events.push(TimelineEvent { key, kind: "transitionrun", name: property.to_string(), elapsed: elapsed0 });
                let started = delay <= 0.0;
                if started {
                    self.events.push(TimelineEvent { key, kind: "transitionstart", name: property.to_string(), elapsed: elapsed0 });
                }
                self.last_id += 1;
                next.push(Transition {
                    id: self.last_id,
                    property,
                    reg,
                    paused_at: None,
                    from,
                    to: value,
                    start: now,
                    delay,
                    duration,
                    easing: spec.easing.clone(),
                    reversing_from,
                    shortening,
                    started,
                    allow_keywords,
                });
            };

            for &p in TRANSITIONABLE.iter().chain(DISCRETE_TRANSITIONABLE.iter()) {
                let Some(spec) = specs.iter().rev().find(|s| covers(&s.property, p)) else { continue };
                if anim_overrides.iter().any(|o| o.0.as_ref() == p) {
                    continue;
                }
                let Some(value) = crate::underlying_component(p, specified.get(p).copied(), style) else { continue };
                consider(std::borrow::Cow::Borrowed(p), value, spec);
            }
            if let Some(reg) = registry {
                for (name, r) in reg.iter() {
                    let Some(spec) = specs.iter().rev().find(|s| covers(&s.property, name.as_str())) else { continue };
                    if anim_overrides.iter().any(|o| o.0.as_ref() == name.as_str()) {
                        continue;
                    }
                    let value = style.custom.get(name).cloned().or_else(|| r.initial.clone()).unwrap_or_default();
                    consider(std::borrow::Cow::Owned(name.clone()), value, spec);
                }
            }
        }
        for t in old {
            if now < t.end() {
                let elapsed = t.elapsed_at(now);
                self.events.push(TimelineEvent { key, kind: "transitioncancel", name: t.property.to_string(), elapsed });
            }
        }
        for t in &mut next {
            if !t.started && now >= t.start + t.delay {
                t.started = true;
                let elapsed0 = t.start_elapsed();
                self.events.push(TimelineEvent { key, kind: "transitionstart", name: t.property.to_string(), elapsed: elapsed0 });
            }
        }
        let values = next.iter().map(|t| (t.property.clone(), t.value_at(now))).collect();
        if next.iter().any(|t| now < t.end()) {
            self.active = true;
            self.moving.push(key);
        }
        if !next.is_empty() {
            self.transitions.insert(key, next);
        }
        let excluded: Vec<std::borrow::Cow<'static, str>> = anim_overrides.iter().map(|(p, _)| p.clone()).collect();
        let sb = Self::make_static_before(style, specified, registry, excluded);
        self.before_change.insert(key, BeforeChange::Static(sb));
        values
    }

    /// The CSS animations and transitions of the element `node` (all
    /// elements if `None`), for scripts: transitions first, then
    /// animations in `animation-name` order (CSS Animations 2 section
    /// 4.4.1, CSS Transitions 2 section 3.3.1, composite order).
    pub fn script_view(&self, node: Option<usize>) -> Vec<ScriptAnimation> {
        let now = self.now;
        let mut keys: Vec<u64> = self.transitions.keys().chain(self.running.keys()).copied().filter(|k| node.is_none_or(|n| (k >> 2) as usize == n)).collect();
        keys.sort_unstable();
        keys.dedup();
        let mut out = Vec::new();
        for key in keys {
            if let Some(ts) = self.transitions.get(&key) {
                let mut list: Vec<&Transition> = ts.iter().filter(|t| now < t.end()).collect();
                list.sort_by_key(|t| t.id);
                for t in list {
                    out.push(ScriptAnimation {
                        id: t.id,
                        key,
                        transition: true,
                        name: t.property.to_string(),
                        index: 0,
                        start: t.start,
                        paused_at: t.paused_at,
                        delay: t.delay,
                        duration: t.duration,
                        iterations: 1.0,
                        direction: "normal",
                        fill: "backwards",
                        easing: t.easing.css_text(),
                        from: t.from.clone(),
                        to: t.to.clone(),
                        play_state: if t.paused_at.is_some() { "paused" } else { "running" },
                    });
                }
            }
            if let Some(runs) = self.running.get(&key) {
                let mut list: Vec<&Running> = runs.iter().filter(|r| !r.cancelled).collect();
                list.sort_by_key(|r| r.index);
                for r in list {
                    let local = r.paused_at.unwrap_or(now) - r.start;
                    let active = if r.spec.duration == 0.0 { 0.0 } else { r.spec.duration * r.spec.iterations };
                    let finished = r.paused_at.is_none() && active.is_finite() && local >= r.spec.delay + active;
                    // Finished animations without forwards fill are no longer relevant.
                    if finished && !r.spec.fill.forwards() {
                        continue;
                    }
                    out.push(ScriptAnimation {
                        id: r.id,
                        key,
                        transition: false,
                        name: r.name.clone(),
                        index: r.index,
                        start: r.start,
                        paused_at: r.paused_at,
                        delay: r.spec.delay,
                        duration: r.spec.duration,
                        iterations: r.spec.iterations,
                        direction: r.spec.direction.css_text(),
                        fill: r.spec.fill.css_text(),
                        easing: r.spec.easing.css_text(),
                        from: Vec::new(),
                        to: Vec::new(),
                        play_state: if r.paused_at.is_some() {
                            "paused"
                        } else if finished {
                            "finished"
                        } else {
                            "running"
                        },
                    });
                }
            }
        }
        out
    }

    /// Change a CSS animation or transition from a script. False if there
    /// is no such animation (any more).
    pub fn script_control(&mut self, id: u64, op: ScriptControl) -> bool {
        let now = self.now;
        for (&key, runs) in self.running.iter_mut() {
            let Some(r) = runs.iter_mut().find(|r| r.id == id) else { continue };
            let active = if r.spec.duration == 0.0 { 0.0 } else { r.spec.duration * r.spec.iterations };
            match op {
                ScriptControl::CurrentTime(t) => match r.paused_at {
                    Some(at) => r.start = at - t,
                    None => r.start = now - t,
                },
                ScriptControl::StartTime(t) => {
                    r.start = t;
                    r.paused_at = None;
                    r.script_paused = Some(false);
                }
                ScriptControl::Pause => {
                    if r.paused_at.is_none() {
                        r.paused_at = Some(now);
                    }
                    r.script_paused = Some(true);
                }
                ScriptControl::Play => {
                    let local = r.paused_at.unwrap_or(now) - r.start;
                    if r.cancelled || (active.is_finite() && local >= r.spec.delay + active) {
                        r.cancelled = false;
                        // Play from the start again (Web Animations 1 4.4.4, auto-rewind).
                        r.start = now;
                        r.ended = false;
                        r.started = false;
                        r.last_iter = 0;
                        r.paused_at = None;
                    } else if let Some(at) = r.paused_at.take() {
                        r.start += now - at;
                    }
                    r.script_paused = Some(false);
                }
                ScriptControl::Cancel => {
                    if !r.ended {
                        let elapsed = (r.paused_at.unwrap_or(now) - r.start - r.spec.delay).clamp(0.0, active.max(0.0)) / 1000.0;
                        self.events.push(TimelineEvent { key, kind: "animationcancel", name: r.name.clone(), elapsed });
                    }
                    r.cancelled = true;
                    r.ended = true;
                }
                ScriptControl::Finish => {
                    if !active.is_finite() {
                        return false;
                    }
                    match r.paused_at {
                        Some(at) => r.start = at - r.spec.delay - active,
                        None => r.start = now - r.spec.delay - active,
                    }
                }
            }
            return true;
        }
        for (&key, ts) in self.transitions.iter_mut() {
            let Some(i) = ts.iter().position(|t| t.id == id) else { continue };
            let t = &mut ts[i];
            match op {
                ScriptControl::CurrentTime(c) => match t.paused_at {
                    Some(at) => t.start = at - c,
                    None => t.start = now - c,
                },
                ScriptControl::StartTime(s) => {
                    t.start = s;
                    t.paused_at = None;
                }
                ScriptControl::Pause => {
                    if t.paused_at.is_none() {
                        t.paused_at = Some(now);
                    }
                }
                ScriptControl::Play => {
                    if let Some(at) = t.paused_at.take() {
                        t.start += now - at;
                    }
                }
                ScriptControl::Finish => match t.paused_at {
                    Some(at) => t.start = at - t.delay - t.duration,
                    None => t.start = now - t.delay - t.duration,
                },
                ScriptControl::Cancel => {
                    let t = ts.remove(i);
                    let elapsed = (t.paused_at.unwrap_or(now) - (t.start + t.delay)).clamp(0.0, t.duration) / 1000.0;
                    self.events.push(TimelineEvent { key, kind: "transitioncancel", name: t.property.to_string(), elapsed });
                    // It does not start again: the property's value is now its
                    // before-change value.
                    match self.before_change.get_mut(&key) {
                        Some(BeforeChange::Values(before)) => {
                            if let Some(slot) = before.iter_mut().find(|(p, _)| *p == t.property) {
                                slot.1 = t.to.clone();
                            }
                        }
                        Some(BeforeChange::Static(sb)) => {
                            let sb = Arc::make_mut(sb);
                            sb.excluded.retain(|e| e != &t.property);
                            if let Some(slot) = sb.patched.iter_mut().find(|(p, _)| *p == t.property) {
                                slot.1 = t.to.clone();
                            } else {
                                sb.patched.push((t.property.clone(), t.to.clone()));
                            }
                        }
                        None => {}
                    }
                }
            }
            return true;
        }
        false
    }

    /// Whether `key` has transitions running.
    pub fn has_transitions(&self, key: u64) -> bool {
        self.transitions.contains_key(&key)
    }

    /// The properties of currently running transitions on `key`.
    pub fn active_transition_properties(&self, key: u64) -> Vec<std::borrow::Cow<'static, str>> {
        let now = self.now;
        self.transitions
            .get(&key)
            .map(|ts| ts.iter().filter(|t| now < t.end()).map(|t| t.property.clone()).collect())
            .unwrap_or_default()
    }

    /// Start timestamp (ms) of the active unpaused animation named `name` on `key`.
    pub fn animation_start(&self, key: u64, name: &str) -> Option<f64> {
        self.running.get(&key)?.iter().find(|r| r.name == name && r.paused_at.is_none()).map(|r| r.start)
    }

    /// Mark the current styling pass as requiring full relayout (e.g. a
    /// non-compositor property like `width` or `color` is animating).
    pub fn mark_non_compositor(&mut self) {
        self.compositor_only = false;
    }

    /// Register a compositor-only animated element for zero-relayout sampling.
    pub fn record_compositor_track(&mut self, node: usize, track: CompositorTrack) {
        self.compositor_tracks.insert(node, track);
    }

    /// True if all active animations/transitions on the page can be driven
    /// directly by the GPU compositor without restyling or laying out.
    pub fn can_compositor_step(&self) -> bool {
        self.active && self.compositor_only && !self.compositor_tracks.is_empty()
    }

    /// Sample every active compositor-only element at timestamp `now` (ms).
    /// Returns `None` if any animation/transition cannot run compositor-only
    /// or has reached its end (so the caller performs one normal relayout to
    /// fire `animationend`/`transitionend` events and settle fill styles).
    pub fn sample_compositor(&mut self, now: f64) -> Option<Vec<(usize, CompositorValues)>> {
        if !self.can_compositor_step() {
            return None;
        }
        // Bail to normal relayout whenever any animation or transition ends.
        for (&node, track) in &self.compositor_tracks {
            for a in &track.anims {
                let active_duration = if a.spec.duration == 0.0 { 0.0 } else { a.spec.duration * a.spec.iterations };
                let local = now - a.start;
                if active_duration.is_finite() && local >= a.spec.delay + active_duration {
                    return None;
                }
            }
            if let Some(ts) = self.transitions.get(&Self::key(node, 0))
                && ts.iter().any(|t| now >= t.end())
            {
                return None;
            }
        }

        let mut out = Vec::with_capacity(self.compositor_tracks.len());
        for (&node, track) in &self.compositor_tracks {
            let mut transform_cv: Option<Vec<CV>> = None;
            let mut opacity_cv: Option<Vec<CV>> = None;
            for a in &track.anims {
                let local = now - a.start;
                let Some((progress, before_flag)) = iteration_progress(&a.spec, local) else { continue };
                for (prop, val) in keyframe_values(&a.frames, progress, before_flag, &a.spec.easing, None, |p| match p {
                    "transform" => track.underlying_transform.clone(),
                    "opacity" => track.underlying_opacity.clone(),
                    _ => None,
                }) {
                    match prop.as_ref() {
                        "transform" => transform_cv = Some(val),
                        "opacity" => opacity_cv = Some(val),
                        _ => {}
                    }
                }
            }
            if let Some(ts) = self.transitions.get(&Self::key(node, 0)) {
                for t in ts {
                    if t.property == "transform" && transform_cv.is_none() {
                        transform_cv = Some(t.value_at(now));
                    } else if t.property == "opacity" && opacity_cv.is_none() {
                        opacity_cv = Some(t.value_at(now));
                    }
                }
            }
            let (matrix, translate) = match transform_cv.as_deref() {
                Some(cv) => crate::parse_compositor_transform(cv, track.font_size, track.root_font_size, &track.env),
                None => (track.base_matrix, track.base_translate.clone()),
            };
            let opacity = if track.animates_opacity {
                let o = match opacity_cv.as_deref() {
                    Some(cv) => crate::parse_compositor_opacity(cv, track.font_size, track.root_font_size, &track.env).unwrap_or(track.base_opacity),
                    None => track.base_opacity,
                };
                Some(o.clamp(0.0, 1.0))
            } else {
                None
            };
            out.push((node, CompositorValues { animates_transform: track.animates_transform, matrix, translate, opacity }));
        }
        self.now = now;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(css: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {css}")).remove(0).value
    }

    fn easing(css: &str) -> Easing {
        Easing::parse(&value(css)).unwrap_or_else(|| panic!("{css} should parse"))
    }

    fn text(v: &[CV]) -> String {
        fn one(v: &CV, out: &mut String) {
            let n = |x: f32| (x * 1000.0).round() / 1000.0;
            match v {
                CV::Token(Token::Number(x, _)) => out.push_str(&format!("{}", n(*x))),
                CV::Token(Token::Percentage(x)) => out.push_str(&format!("{}%", n(*x))),
                CV::Token(Token::Dimension(x, u)) => out.push_str(&format!("{}{u}", n(*x))),
                CV::Token(Token::Ident(s)) => out.push_str(s),
                CV::Token(Token::Str(s)) => out.push_str(&format!("\"{s}\"")),
                CV::Token(Token::Whitespace) => out.push(' '),
                CV::Token(Token::Comma) => out.push(','),
                CV::Token(Token::Delim(c)) => out.push(*c),
                CV::Function { name, values } => {
                    out.push_str(name);
                    out.push('(');
                    for v in values {
                        one(v, out);
                    }
                    out.push(')');
                }
                other => out.push_str(&format!("{other:?}")),
            }
        }
        let mut out = String::new();
        for x in v {
            one(x, &mut out);
        }
        out
    }

    fn mixed(property: &str, a: &str, b: &str, t: f64) -> String {
        text(&mix(property, &value(a), &value(b), t))
    }

    #[test]
    fn color_lists_interpolate_as_colors() {
        assert_eq!(interpolate_text("scrollbar-color", "rgba(255, 255, 255, 0) rgba(128, 128, 128, 0)", "rgb(255, 255, 255) rgb(128, 128, 128)", 0.5).as_deref(), Some("rgba(255, 255, 255, 0.502) rgba(128, 128, 128, 0.502)"));
    }

    #[test]
    fn numbers_lengths_and_colors_interpolate() {
        assert_eq!(mixed("opacity", "0", "1", 0.25), "0.25");
        assert_eq!(mixed("width", "10px", "30px", 0.5), "20px");
        assert_eq!(mixed("left", "0", "40px", 0.25), "10px");
        assert_eq!(mixed("width", "10%", "50%", 0.5), "30%");
        // Mixed units add up in calc().
        assert_eq!(mixed("width", "10px", "50%", 0.5), "calc(10px * 0.5 + 50% * 0.5)");
        assert_eq!(mixed("z-index", "1", "4", 0.4), "2");
        // Colours mix in premultiplied sRGB.
        assert_eq!(mixed("color", "red", "blue", 0.5), "rgba(128, 0, 128, 1)");
        assert_eq!(mixed("background-color", "transparent", "#00ff00", 0.5), "rgba(0, 255, 0, 0.502)");
        assert_eq!(mixed("color", "rgb(0 0 0)", "white", 0.25), "rgba(64, 64, 64, 1)");
        // Not interpolable: a discrete flip half way.
        assert_eq!(mixed("float", "none", "left", 0.4), "none");
        assert_eq!(mixed("float", "none", "left", 0.5), "left");
        assert_eq!(mixed("visibility", "hidden", "visible", 0.1), "visible");
        assert_eq!(mixed("visibility", "visible", "hidden", 0.9), "visible");
        assert_eq!(mixed("visibility", "visible", "hidden", 1.0), "hidden");
    }

    #[test]
    fn transforms_and_shadows_interpolate() {
        assert_eq!(mixed("transform", "translateX(0)", "translateX(100px)", 0.3), "translatex(30px)");
        assert_eq!(mixed("transform", "rotate(0deg) scale(1)", "rotate(90deg) scale(2)", 0.5), "rotate(45deg) scale(1.5)");
        // `none` is a list of neutral functions.
        assert_eq!(mixed("transform", "none", "translate(10px, 20%) scale(3)", 0.5), "translate(5px , 10%) scale(2)");
        assert_eq!(mixed("transform", "scale(2)", "none", 0.5), "scale(1.5)");
        // The shorter list is padded when the rest matches.
        assert_eq!(mixed("transform", "translateY(10px)", "translateY(20px) rotate(90deg)", 0.5), "translatey(15px) rotate(45deg)");
        // Lists that do not match interpolate as matrices (CSS Transforms 2 section 16).
        assert_eq!(mixed("transform", "rotate(10deg)", "translateX(5px)", 0.2), "matrix(0.99, 0.139, -0.139, 0.99, 1, 0)");
        assert_eq!(mixed("rotate", "none", "90deg", 0.5), "45deg");
        assert_eq!(mixed("scale", "none", "3", 0.5), "2");
        assert_eq!(mixed("box-shadow", "none", "0 4px 10px rgba(0,0,0,.5)", 0.5), "0 2px 5px rgba(0, 0, 0, 0.251)");
        assert_eq!(mixed("filter", "none", "blur(10px) brightness(2)", 0.5), "blur(5px) brightness(1.5)");
        assert_eq!(mixed("filter", "blur(10px)", "blur(20px) grayscale(100%)", 0.5), "blur(15px) grayscale(0.5)");
        assert_eq!(mixed("filter", "brightness(50%)", "brightness(1.5)", 0.5), "brightness(1)");
        assert_eq!(mixed("filter", "hue-rotate(0)", "hue-rotate(0.5turn)", 0.5), "hue-rotate(90deg)");
        assert_eq!(mixed("filter", "blur()", "blur(10px)", 0.5), "blur(5px)");
        assert_eq!(
            mixed("filter", "drop-shadow(rgb(0, 0, 0) 0px 0px 0px)", "drop-shadow(rgb(255, 0, 0) 10px 20px 10px)", 0.5),
            "drop-shadow(rgba(128, 0, 0, 1) 5px 10px 5px)"
        );
        assert_eq!(mixed("backdrop-filter", "none", "blur(8px) hue-rotate(180deg)", 0.5), "blur(4px) hue-rotate(90deg)");
        assert!(interpolate("filter", &value("url(#a)"), &value("url(#b)"), 0.5).is_none());
        assert!(interpolate("filter", &value("none"), &value("url(#a)"), 0.5).is_none());
        assert!(interpolate("filter", &value("blur(4px)"), &value("contrast(2)"), 0.5).is_none());
    }

    #[test]
    fn iteration_progress_phases() {
        let spec = |iterations: f64, direction: Direction, fill: FillMode| AnimationSpec {
            name: "x".into(),
            duration: 1000.0,
            delay: 200.0,
            iterations,
            direction,
            fill,
            easing: Easing::Linear,
            paused: false,
        };
        let p = |s: &AnimationSpec, t: f64| iteration_progress(s, t).map(|(p, _)| (p * 1000.0).round() / 1000.0);
        let plain = spec(1.0, Direction::Normal, FillMode::None);
        assert_eq!([p(&plain, 100.0), p(&plain, 700.0), p(&plain, 1200.0)], [None, Some(0.5), None]);
        let both = spec(1.0, Direction::Reverse, FillMode::Both);
        assert_eq!([p(&both, 100.0), p(&both, 700.0), p(&both, 5000.0)], [Some(1.0), Some(0.5), Some(0.0)]);
        // 2.5 iterations alternating end half way through a forward iteration.
        let alt = spec(2.5, Direction::Alternate, FillMode::Forwards);
        assert_eq!([p(&alt, 1450.0), p(&alt, 2450.0), p(&alt, 9999.0), p(&alt, f64::INFINITY)], [Some(0.75), Some(0.25), Some(0.5), Some(0.5)]);
        // Two whole alternating iterations end at the start again.
        let two = spec(2.0, Direction::Alternate, FillMode::Forwards);
        assert_eq!(p(&two, 9999.0), Some(0.0));
        // Infinite animations have no settled state.
        assert_eq!(p(&spec(f64::INFINITY, Direction::Normal, FillMode::Both), f64::INFINITY), None);
        let zero = AnimationSpec { duration: 0.0, delay: 0.0, ..spec(3.0, Direction::Normal, FillMode::Forwards) };
        assert_eq!(p(&zero, 0.0), Some(1.0));
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn cubic_bezier_easings() {
        assert_eq!(easing("linear").apply(0.3, false), 0.3);
        let ease = easing("ease");
        assert!(close(ease.apply(0.0, false), 0.0) && close(ease.apply(1.0, false), 1.0));
        // Reference values from the curve (0.25, 0.1, 0.25, 1).
        assert!(close(ease.apply(0.5, false), 0.8024), "{}", ease.apply(0.5, false));
        assert!(close(easing("ease-in").apply(0.5, false), 0.3153));
        assert!(close(easing("ease-out").apply(0.5, false), 0.6847));
        assert!(close(easing("ease-in-out").apply(0.5, false), 0.5));
        // Overshooting curves leave 0..1.
        assert!(easing("cubic-bezier(.5, 1.8, .5, 1)").apply(0.5, false) > 1.0);
        // x outside 0..1 is invalid.
        assert!(Easing::parse(&value("cubic-bezier(1.2, 0, 1, 1)")).is_none());
    }

    #[test]
    fn step_easings() {
        let end = easing("steps(4)");
        assert_eq!([0.0, 0.24, 0.25, 0.99, 1.0].map(|t| end.apply(t, false)), [0.0, 0.0, 0.25, 0.75, 1.0]);
        let start = easing("steps(4, jump-start)");
        assert_eq!([0.0, 0.24, 0.25, 1.0].map(|t| start.apply(t, false)), [0.25, 0.25, 0.5, 1.0]);
        // The before flag keeps the start value at a jump point.
        assert_eq!(start.apply(0.0, true), 0.0);
        let none = easing("steps(3, jump-none)");
        assert_eq!([0.0, 0.34, 0.67, 1.0].map(|t| none.apply(t, false)), [0.0, 0.5, 1.0, 1.0]);
        let both = easing("steps(1, jump-both)");
        assert_eq!([0.0, 0.5, 1.0].map(|t| both.apply(t, false)), [0.5, 0.5, 1.0]);
        assert_eq!(easing("step-end").apply(0.5, false), 0.0);
        assert_eq!(easing("step-start").apply(0.5, false), 1.0);
        assert!(Easing::parse(&value("steps(1, jump-none)")).is_none());
        assert!(Easing::parse(&value("steps(0)")).is_none());
    }

    #[test]
    fn linear_function_easing() {
        let e = easing("linear(0, 0.25 75%, 1)");
        assert!(close(e.apply(0.75, false), 0.25));
        assert!(close(e.apply(0.375, false), 0.125));
        assert!(close(e.apply(0.875, false), 0.625));
        // Missing inputs are spread evenly.
        let even = easing("linear(0, 0.9, 1)");
        assert!(close(even.apply(0.5, false), 0.9));
        assert!(close(even.apply(0.25, false), 0.45));
    }

    #[test]
    fn animation_shorthand_and_specs() {
        let lists = expand_animation(&value("fade 1s ease-in 200ms 3 alternate both paused, spin 2s infinite linear"));
        let map: Vec<(&str, Vec<CV>)> = ANIMATION_LONGHANDS.iter().copied().zip(lists).collect();
        let specs = animation_specs(|n| map.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_slice()));
        assert_eq!(specs.len(), 2);
        let fade = &specs[0];
        assert_eq!((fade.name.as_str(), fade.duration, fade.delay, fade.iterations), ("fade", 1000.0, 200.0, 3.0));
        assert_eq!((fade.direction, fade.fill, fade.paused), (Direction::Alternate, FillMode::Both, true));
        assert_eq!(fade.easing, easing("ease-in"));
        let spin = &specs[1];
        assert_eq!((spin.name.as_str(), spin.duration, spin.iterations, spin.fill), ("spin", 2000.0, f64::INFINITY, FillMode::None));
        assert_eq!(spin.easing, Easing::Linear);
        // A list shorter than the names repeats.
        let names = value("a, b, c");
        let durations = value("1s, 2s");
        let specs = animation_specs(|n| match n {
            "animation-name" => Some(names.as_slice()),
            "animation-duration" => Some(durations.as_slice()),
            _ => None,
        });
        assert_eq!(specs.iter().map(|s| s.duration).collect::<Vec<_>>(), [1000.0, 2000.0, 1000.0]);
        assert_eq!(specs[0].easing, Easing::EASE);
    }

    #[test]
    fn transition_shorthand_and_specs() {
        let lists = expand_transition(&value("opacity .3s ease-out, transform 1s 250ms steps(2), margin 2s"));
        let map: Vec<(&str, Vec<CV>)> = TRANSITION_LONGHANDS.iter().copied().zip(lists).collect();
        let specs = transition_specs(|n| map.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_slice()));
        assert_eq!(specs.iter().map(|s| s.property.as_str()).collect::<Vec<_>>(), ["opacity", "transform", "margin"]);
        assert_eq!((specs[0].duration, specs[0].delay), (300.0, 0.0));
        assert_eq!((specs[1].duration, specs[1].delay), (1000.0, 250.0));
        assert_eq!(specs[1].easing, easing("steps(2)"));
        assert!(covers("margin", "margin-top") && covers("all", "opacity") && covers("border-color", "border-left-color"));
        assert!(covers("inset", "left") && covers("border", "border-top-width") && !covers("margin", "padding-top"));
        // `transition: 1s` transitions everything.
        let lists = expand_transition(&value("1s"));
        let map: Vec<(&str, Vec<CV>)> = TRANSITION_LONGHANDS.iter().copied().zip(lists).collect();
        let specs = transition_specs(|n| map.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_slice()));
        assert_eq!((specs[0].property.as_str(), specs[0].duration), ("all", 1000.0));
    }

    #[test]
    fn next_event_in_tracks_finite_and_ignores_infinite_or_paused() {
        let mk = |name: &str, delay: f64, duration: f64, iterations: f64, paused: bool| AnimationSpec {
            name: name.into(),
            duration,
            delay,
            iterations,
            direction: Direction::Normal,
            fill: FillMode::None,
            easing: Easing::Linear,
            paused,
        };
        let mut anims = Animations::new();
        assert_eq!(anims.next_event_in(), None);

        // Infinite animation with delay: reports delay, then None once past delay.
        anims.now = 100.0;
        anims.begin();
        anims.animation_times(Animations::key(1, 0), &[mk("spin", 250.0, 1000.0, f64::INFINITY, false)]);
        anims.finish();
        assert_eq!(anims.next_event_in(), Some(Duration::from_millis(250)));

        anims.now = 400.0;
        anims.begin();
        anims.animation_times(Animations::key(1, 0), &[mk("spin", 250.0, 1000.0, f64::INFINITY, false)]);
        anims.finish();
        assert_eq!(anims.next_event_in(), None);

        // Paused finite animation: ignored.
        anims.begin();
        anims.animation_times(Animations::key(2, 0), &[mk("fade", 0.0, 500.0, 1.0, true)]);
        anims.finish();
        assert_eq!(anims.next_event_in(), None);

        // Finite animation with negative delay: reports remaining time to end, then ZERO when overdue.
        anims.now = 1000.0;
        anims.begin();
        anims.animation_times(Animations::key(3, 0), &[mk("pop", -200.0, 500.0, 1.0, false)]);
        anims.finish();
        assert_eq!(anims.next_event_in(), Some(Duration::from_millis(300)));

        anims.now = 1400.0;
        assert_eq!(anims.next_event_in(), Some(Duration::ZERO));
    }

    #[test]
    fn animations_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Animations>();
    }

    #[test]
    fn discrete_allow_discrete_special_cases() {
        // display: none <-> non-none stays non-none for 0 < t < 1.
        assert_eq!(mixed("display", "none", "block", 0.0), "none");
        assert_eq!(mixed("display", "none", "block", 0.01), "block");
        assert_eq!(mixed("display", "none", "block", 0.99), "block");
        assert_eq!(mixed("display", "none", "block", 1.0), "block");
        assert_eq!(mixed("display", "block", "none", 0.0), "block");
        assert_eq!(mixed("display", "block", "none", 0.99), "block");
        assert_eq!(mixed("display", "block", "none", 1.0), "none");
        // Neither end is `none`: standard discrete flip at 0.5.
        assert_eq!(mixed("display", "block", "flex", 0.4), "block");
        assert_eq!(mixed("display", "block", "flex", 0.5), "flex");

        // content-visibility: hidden <-> non-hidden stays non-hidden for 0 < t < 1.
        assert_eq!(mixed("content-visibility", "hidden", "visible", 0.0), "hidden");
        assert_eq!(mixed("content-visibility", "hidden", "visible", 0.1), "visible");
        assert_eq!(mixed("content-visibility", "visible", "hidden", 0.9), "visible");
        assert_eq!(mixed("content-visibility", "visible", "hidden", 1.0), "hidden");
        assert_eq!(mixed("content-visibility", "auto", "visible", 0.4), "auto");
        assert_eq!(mixed("content-visibility", "auto", "visible", 0.5), "visible");

        // overlay: none <-> auto stays auto for 0 < t < 1.
        assert_eq!(mixed("overlay", "none", "auto", 0.0), "none");
        assert_eq!(mixed("overlay", "none", "auto", 0.1), "auto");
        assert_eq!(mixed("overlay", "auto", "none", 0.9), "auto");
        assert_eq!(mixed("overlay", "auto", "none", 1.0), "none");

        // Transitions require `allow-discrete` to run on `display`.
        let mut anims = Animations::new();
        let key = Animations::key(1, 0);
        let mk_spec = |allow_discrete| TransitionSpec {
            property: "display".into(),
            duration: 1000.0,
            delay: 0.0,
            easing: Easing::Linear,
            allow_discrete,
        };
        anims.now = 0.0;
        anims.begin();
        anims.record_before_change(key, vec![(std::borrow::Cow::Borrowed("display"), value("none"))]);
        let res = anims.transitions(key, &[mk_spec(false)], vec![(std::borrow::Cow::Borrowed("display"), value("block"))], None);
        anims.finish();
        assert!(res.is_empty());

        anims.now = 0.0;
        anims.begin();
        anims.record_before_change(key, vec![(std::borrow::Cow::Borrowed("display"), value("none"))]);
        let res = anims.transitions(key, &[mk_spec(true)], vec![(std::borrow::Cow::Borrowed("display"), value("block"))], None);
        anims.finish();
        assert_eq!(res.len(), 1);
        anims.now = 100.0;
        anims.begin();
        let res = anims.transitions(key, &[mk_spec(true)], vec![(std::borrow::Cow::Borrowed("display"), value("block"))], None);
        anims.finish();
        assert_eq!(text(&res[0].1), "block");
    }

    #[test]
    fn new_property_interpolators_and_clamping() {
        // border-spacing (1 or 2 lengths, non-negative).
        assert_eq!(mixed("border-spacing", "10px", "20px", 0.5), "15px");
        assert_eq!(mixed("border-spacing", "10px", "20px 30px", 0.5), "15px 20px");
        assert_eq!(mixed("border-spacing", "10px 10px", "20px 20px", -2.0), "0px");

        // clip: rect(...).
        assert_eq!(mixed("clip", "rect(0px, 10px, 20px, 30px)", "rect(10px, 30px, 40px, 50px)", 0.5), "rect(5px, 20px, 30px, 40px)");
        assert_eq!(mixed("clip", "rect(0px, auto, 20px, 0px)", "rect(10px, auto, 40px, 20px)", 0.5), "rect(5px, auto, 30px, 10px)");
        assert!(interpolate("clip", &value("rect(0px, auto, 20px, 0px)"), &value("rect(10px, 10px, 40px, 20px)"), 0.5).is_none());
        assert!(interpolate("clip", &value("auto"), &value("rect(0px, 10px, 20px, 30px)"), 0.5).is_none());

        // object-position, perspective-origin, transform-origin (2D and 3D).
        assert_eq!(mixed("object-position", "left top", "right bottom", 0.5), "50% 50%");
        assert_eq!(mixed("perspective-origin", "0px 0px", "100px 200px", 0.25), "25px 50px");
        assert_eq!(mixed("transform-origin", "left top", "100% 100%", 0.5), "50% 50%");
        assert_eq!(mixed("transform-origin", "0px 0px", "100px 200px 40px", 0.5), "50px 100px 20px");

        // stroke-dasharray (LCM repetition).
        assert_eq!(mixed("stroke-dasharray", "10px 20px", "30px 40px 50px", 0.5), "20px, 30px, 30px, 25px, 25px, 35px");
        assert!(interpolate("stroke-dasharray", &value("none"), &value("10px 20px"), 0.5).is_none());

        // Integer rounding (halfway towards +∞) and positive integer clamping.
        assert_eq!(mixed("z-index", "-1", "0", 0.5), "0");
        assert_eq!(mixed("column-count", "2", "4", -2.0), "1");
        assert_eq!(mixed("line-clamp", "2", "6", 0.5), "4");
        assert_eq!(mixed("orphans", "2", "4", -1.0), "1");
        assert_eq!(mixed("widows", "2", "4", -1.0), "1");

        // Clamped non-negative and [0, 1] properties on overshoot.
        assert_eq!(mixed("opacity", "0", "1", 1.5), "1");
        assert_eq!(mixed("opacity", "0", "1", -0.5), "0");
        assert_eq!(mixed("width", "10px", "20px", -2.0), "0px");
        assert_eq!(mixed("flex-grow", "1", "3", -1.0), "0");
        assert_eq!(mixed("padding-top", "10px", "30px", -1.0), "0px");

        // Mixed unitless 0 with calc().
        assert_eq!(mixed("width", "0", "calc(10px + 50%)", 0.5), "calc(calc(10px + 50%) * 0.5)");

        // currentColor / color-mix() interpolation avoids discrete fallback.
        assert!(interpolate("color", &value("currentcolor"), &value("red"), 0.5).is_some());
        assert_eq!(mixed("background-color", "currentcolor", "red", 0.5), "color-mix(in srgb, currentcolor 50%, red 50%)");
        assert!(mixed("background-color", "color-mix(in srgb, currentcolor 50%, blue)", "red", 0.5).starts_with("color-mix(in srgb, "));
    }

    #[test]
    fn transition_reversing_and_zero_duration_lifecycle() {
        let mut anims = Animations::new();
        let key = Animations::key(7, 0);
        let spec = TransitionSpec {
            property: "width".into(),
            duration: 1000.0,
            delay: 0.0,
            easing: Easing::Linear,
            allow_discrete: false,
        };
        let w = |s: &str| vec![(std::borrow::Cow::Borrowed("width"), value(s))];

        // Start 0px -> 100px at t=0.
        anims.now = 0.0;
        anims.begin();
        anims.record_before_change(key, w("0px"));
        let _ = anims.transitions(key, &[spec.clone()], w("100px"), None);
        anims.finish();
        let evs = anims.take_events();
        assert_eq!(evs.iter().map(|e| (e.kind, e.elapsed)).collect::<Vec<_>>(), vec![("transitionrun", 0.0), ("transitionstart", 0.0)]);

        // Reverse back to 0px at t=300ms (progress 0.3): shortened duration = 300ms.
        anims.now = 300.0;
        anims.begin();
        let _ = anims.transitions(key, &[spec.clone()], w("0px"), None);
        anims.finish();
        let evs = anims.take_events();
        assert_eq!(
            evs.iter().map(|e| (e.kind, (e.elapsed * 1000.0).round() / 1000.0)).collect::<Vec<_>>(),
            vec![("transitioncancel", 0.3), ("transitionrun", 0.0), ("transitionstart", 0.0)]
        );
        let view = anims.script_view(Some(7));
        assert_eq!(view.len(), 1);
        assert!(close(view[0].duration, 300.0));

        // Reverse again to 100px at t=450ms (progress 0.5 of 300ms): shortening = 0.5*0.3 + 0.7 = 0.85 -> 850ms.
        anims.now = 450.0;
        anims.begin();
        let _ = anims.transitions(key, &[spec], w("100px"), None);
        anims.finish();
        let evs = anims.take_events();
        assert_eq!(
            evs.iter().map(|e| (e.kind, (e.elapsed * 1000.0).round() / 1000.0)).collect::<Vec<_>>(),
            vec![("transitioncancel", 0.15), ("transitionrun", 0.0), ("transitionstart", 0.0)]
        );
        let view = anims.script_view(Some(7));
        assert_eq!(view.len(), 1);
        assert!(close(view[0].duration, 850.0));

        // 0s duration + positive delay: fires transitionrun at t=0, then transitionstart + transitionend at t=200.
        let mut z = Animations::new();
        let zkey = Animations::key(8, 0);
        let zspec = TransitionSpec {
            property: "width".into(),
            duration: 0.0,
            delay: 200.0,
            easing: Easing::Linear,
            allow_discrete: false,
        };
        z.now = 0.0;
        z.begin();
        z.record_before_change(zkey, w("0px"));
        let _ = z.transitions(zkey, &[zspec.clone()], w("100px"), None);
        z.finish();
        assert_eq!(z.take_events().iter().map(|e| (e.kind, e.elapsed)).collect::<Vec<_>>(), vec![("transitionrun", 0.0)]);

        z.now = 200.0;
        z.begin();
        let _ = z.transitions(zkey, &[zspec.clone()], w("100px"), None);
        z.finish();
        assert_eq!(
            z.take_events().iter().map(|e| (e.kind, e.elapsed)).collect::<Vec<_>>(),
            vec![("transitionstart", 0.0), ("transitionend", 0.0)]
        );

        // 0s duration + positive delay cancelled during delay: fires transitioncancel(0.0) only.
        z.now = 300.0;
        z.begin();
        z.record_before_change(zkey, w("100px"));
        let _ = z.transitions(zkey, &[zspec.clone()], w("200px"), None);
        z.finish();
        let _ = z.take_events();

        z.now = 350.0;
        z.begin();
        let _ = z.transitions(zkey, &[zspec], w("100px"), None);
        z.finish();
        assert_eq!(z.take_events().iter().map(|e| (e.kind, e.elapsed)).collect::<Vec<_>>(), vec![("transitioncancel", 0.0)]);
    }

    #[test]
    fn compose_colors_lists_shadows_and_filters() {
        assert_eq!(text(&compose("color", &value("rgb(100, 50, 0)"), &value("rgb(50, 100, 200)"), Composite::Add)), "rgba(150, 150, 200, 1)");
        assert_eq!(text(&compose("border-spacing", &value("10px"), &value("5px 15px"), Composite::Add)), "15px 25px");
        assert_eq!(text(&compose("transform-origin", &value("10px 20px"), &value("5px 10px 30px"), Composite::Add)), "15px 30px 30px");
        assert_eq!(text(&compose("stroke-dasharray", &value("10px 20px"), &value("5px"), Composite::Add)), "15px, 25px");
        assert_eq!(text(&compose("box-shadow", &value("1px 2px red"), &value("3px 4px blue"), Composite::Add)), "1px 2px red, 3px 4px blue");
        assert_eq!(text(&compose("box-shadow", &value("1px 2px red"), &value("3px 4px blue"), Composite::Accumulate)), "4px 6px rgba(255, 0, 255, 1)");
        assert_eq!(text(&compose("filter", &value("blur(2px)"), &value("brightness(1.5)"), Composite::Add)), "blur(2px) brightness(1.5)");
        assert_eq!(
            text(&compose("filter", &value("blur(2px) brightness(1.5)"), &value("blur(3px) brightness(1.5)"), Composite::Accumulate)),
            "blur(5px) brightness(2)"
        );
    }

    #[test]
    fn multicol_interpolation_and_covers() {
        assert!(covers("columns", "column-width"));
        assert!(covers("columns", "column-count"));
        assert!(covers("columns", "column-height"));
        assert!(covers("columns", "column-wrap"));
        assert!(TRANSITIONABLE.contains(&"column-width"));
        assert!(TRANSITIONABLE.contains(&"column-height"));
        assert!(TRANSITIONABLE.contains(&"column-rule-width"));
        assert!(TRANSITIONABLE.contains(&"column-rule-color"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"column-wrap"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"column-span"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"column-fill"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"column-rule-style"));

        assert_eq!(mixed("column-width", "10px", "20px", 0.3), "13px");
        assert_eq!(mixed("column-width", "10px", "20px", -2.0), "0px");
        assert_eq!(mixed("column-height", "100px", "200px", -1.0), "0px");
        assert_eq!(mixed("column-rule-width", "15px", "thick", 0.3), "12px");
        assert_eq!(mixed("column-rule-width", "15px", "thick", 1.5), "0px");

        // CSS Gap Decorations 1 animations: list/repeater interpolation, auto-repeater
        // LCM composition, and inset interpolation (allowing negatives, discrete overlap-join).
        assert!(TRANSITIONABLE.contains(&"row-rule-width"));
        assert!(TRANSITIONABLE.contains(&"row-rule-color"));
        assert!(TRANSITIONABLE.contains(&"column-rule-inset-cap-start"));
        assert!(TRANSITIONABLE.contains(&"row-rule-inset-junction-end"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"row-rule-style"));
        assert!(DISCRETE_TRANSITIONABLE.contains(&"rule-overlap"));
        assert!(covers("rule", "row-rule-color"));
        assert!(covers("rule-inset", "column-rule-inset-junction-start"));
        assert!(covers("column-rule-inset-start", "column-rule-inset-cap-start"));

        assert_eq!(
            mixed("row-rule-width", "10px, repeat(2, 20px, 20px), 20px", "20px, repeat(2, 30px, 30px), 30px", 0.5),
            "15px, 25px, 25px, 25px, 25px, 25px"
        );
        assert_eq!(
            mixed("column-rule-width", "repeat(auto, 20px)", "repeat(auto, 30px, 40px)", 0.5),
            "repeat(auto, 25px, 30px)"
        );
        assert_eq!(
            compose_text("column-rule-width", "repeat(auto, 10px, 20px)", "repeat(auto, 30px)", "accumulate").as_deref(),
            Some("repeat(auto, 40px, 50px)")
        );
        assert_eq!(
            compose_text("column-rule-color", "repeat(auto, rgb(100, 0, 0), rgb(0, 100, 0))", "repeat(auto, rgb(50, 50, 50))", "accumulate").as_deref(),
            Some("repeat(auto, rgb(150, 50, 50), rgb(50, 150, 50))")
        );
        assert_eq!(mixed("column-rule-inset-cap-start", "0px", "10px", -0.3), "-3px");
        assert_eq!(mixed("row-rule-inset-junction-start", "overlap-join", "10px", 0.3), "overlap-join");
        assert_eq!(mixed("row-rule-inset-junction-start", "overlap-join", "10px", 0.7), "10px");
        assert_eq!(mixed("column-count", "10", "1", -0.5), "15");
        assert_eq!(mixed("column-count", "10", "1", 1.5), "1");
        assert!(interpolate("column-width", &value("auto"), &value("20px"), 0.5).is_none());
        assert!(interpolate("column-count", &value("auto"), &value("5"), 0.5).is_none());
    }

    #[test]
    fn sizing_aspect_ratio_and_contain_intrinsic_interpolation() {
        assert!(TRANSITIONABLE.contains(&"aspect-ratio"));
        assert!(TRANSITIONABLE.contains(&"contain-intrinsic-width"));
        assert!(TRANSITIONABLE.contains(&"contain-intrinsic-height"));
        assert!(covers("contain-intrinsic-size", "contain-intrinsic-width"));
        assert!(covers("contain-intrinsic-size", "contain-intrinsic-height"));

        assert_eq!(mixed("aspect-ratio", "0.5", "2", 0.5), "1 / 1");
        assert_eq!(mixed("aspect-ratio", "1 / 2", "2 / 1", -0.5), "0.25 / 1");
        assert_eq!(mixed("aspect-ratio", "auto 1 / 2", "auto 2 / 1", 0.5), "auto 1 / 1");
        assert!(interpolate("aspect-ratio", &value("auto"), &value("2 / 1"), 0.5).is_none());
        assert!(interpolate("aspect-ratio", &value("auto 1 / 1"), &value("2 / 1"), 0.5).is_none());
        assert!(interpolate("aspect-ratio", &value("0 / 1"), &value("2 / 1"), 0.5).is_none());
        assert!(interpolate("aspect-ratio", &value("1 / 0"), &value("2 / 1"), 0.5).is_none());
        // Addition of <ratio> is not additive: Vresult = Va (base).
        assert_eq!(text(&compose("aspect-ratio", &value("2 / 1"), &value("1 / 1"), Composite::Add)), "2 / 1");

        assert_eq!(mixed("contain-intrinsic-width", "50px", "20px", 0.5), "35px");
        assert_eq!(mixed("contain-intrinsic-width", "0px", "10px", -0.3), "0px");
        assert_eq!(mixed("contain-intrinsic-height", "auto 0px", "auto 10px", 0.6), "auto 6px");
        assert!(interpolate("contain-intrinsic-width", &value("none"), &value("20px"), 0.5).is_none());
        assert!(interpolate("contain-intrinsic-width", &value("auto 10px"), &value("20px"), 0.5).is_none());
    }

    #[test]
    fn css_shapes_interpolation_and_composition() {
        assert!(TRANSITIONABLE.contains(&"shape-outside"));
        assert!(TRANSITIONABLE.contains(&"shape-margin"));
        assert!(TRANSITIONABLE.contains(&"shape-image-threshold"));

        // shape-image-threshold clamped to [0, 1]
        assert_eq!(mixed("shape-image-threshold", "0.5", "1", -1.5), "0");
        assert_eq!(mixed("shape-image-threshold", "0.5", "1", 0.5), "0.75");
        assert_eq!(mixed("shape-image-threshold", "0.5", "1", 1.5), "1");

        // shape-margin clamped >= 0 and additive
        assert_eq!(mixed("shape-margin", "0px", "100px", -0.3), "0px");
        assert_eq!(mixed("shape-margin", "0px", "100px", 0.6), "60px");
        assert_eq!(text(&compose("shape-margin", &value("50px"), &value("100px"), Composite::Add)), "150px");

        // circle() / ellipse()
        assert_eq!(mixed("shape-outside", "circle(60% at 10% 30%)", "circle(40% at 20% 20%)", 0.5), "circle(50% at 15% 25%)");
        assert_eq!(mixed("shape-outside", "circle(25px)", "circle(26px)", -30.0), "circle(0px)");
        assert!(interpolate("shape-outside", &value("circle(farthest-side at 10px 20px)"), &value("circle(farthest-side at 30px 40px)"), 0.5).is_none());
        assert_eq!(text(&compose("shape-outside", &value("circle(100px at 25px 25%)"), &value("circle(10px at 25px 75%)"), Composite::Add)), "circle(110px at 50px 100%)");
        assert_eq!(mixed("shape-outside", "ellipse(100% 100% at 0% 0%)", "ellipse(50% 50% at 25% 25%)", 0.5), "ellipse(75% 75% at 12.5% 12.5%)");

        // inset() / rect() / xywh() cross-interpolation
        assert_eq!(mixed("shape-outside", "rect(10% 80% 70% 40%)", "xywh(20% 50% 60% 20%)", 0.5), "inset(30% 20% 30% 30%)");
        assert_eq!(mixed("shape-outside", "inset(10px) border-box", "inset(30px) border-box", 0.5), "inset(20px) border-box");
        assert!(interpolate("shape-outside", &value("inset(10px) border-box"), &value("inset(30px) padding-box"), 0.5).is_none());
        assert!(interpolate("shape-outside", &value("inset(10px)"), &value("inset(30px) border-box"), 0.5).is_none());

        // polygon()
        assert_eq!(
            mixed("shape-outside", "polygon(round 10px, 0px 0px, 100px 0px)", "polygon(round 30px, 50px 50px, 150px 50px)", 0.5),
            "polygon(round 20px, 25px 25px, 125px 25px)"
        );
        assert!(interpolate("shape-outside", &value("polygon(evenodd, 0px 0px)"), &value("polygon(nonzero, 10px 10px)"), 0.5).is_none());

        // path() relative -> absolute normalization and implicit/explicit margin-box
        assert_eq!(mixed("shape-outside", "path(\"m 50 60 h 20\")", "path(\"m 10 140 h 260\") margin-box", 0.5), "path(\"M 30 100 H 170\")");
        // shape() <-> path()
        assert_eq!(
            mixed("shape-outside", "shape(from 5px 5px, hline to 5px, vline to -5px, close)", "path(\"M 15 15 H 25 V -15 Z\")", 0.5),
            "shape(from 10px 10px, hline to 15px, vline to -10px, close)"
        );
    }

    #[test]
    fn css_masking_interpolation_and_composition() {
        // clip-path basic shapes and geometry-box (border-box default omitted)
        assert_eq!(mixed("clip-path", "circle(60% at 10% 30%)", "circle(40% at 20% 20%)", 0.5), "circle(50% at 15% 25%)");
        assert_eq!(mixed("clip-path", "circle(10px) border-box", "circle(30px)", 0.5), "circle(20px)");
        assert_eq!(mixed("clip-path", "circle(10px) margin-box", "circle(30px) margin-box", 0.5), "circle(20px) margin-box");
        assert!(interpolate("clip-path", &value("circle(10px) border-box"), &value("circle(30px) content-box"), 0.5).is_none());
        assert_eq!(mixed("clip-path", "inset(10px) view-box", "inset(30px) view-box", 0.5), "inset(20px) view-box");
        assert_eq!(mixed("clip-path", "xywh(10% 20% 60% 50%)", "rect(20% 80% 70% 10%)", 0.5), "inset(20% 25% 30% 10%)");
        assert_eq!(
            mixed("clip-path", "shape(from 0% 50%, arc to 100% 50% of 50% cw)", "shape(from 0% 50%, arc to 100% 50% of 30% cw)", 0.5),
            "shape(from 0% 50%, arc to 100% 50% of 40% cw)"
        );
        // clip-path additive composition
        assert_eq!(
            text(&compose("clip-path", &value("circle(100px at 25px 25%)"), &value("circle(10px at 25px 75%)"), Composite::Add)),
            "circle(110px at 50px 100%)"
        );
        assert_eq!(
            text(&compose("clip-path", &value("polygon(10px 20%, 30px 40%)"), &value("polygon(10px 20%, 30px 40%)"), Composite::Add)),
            "polygon(20px 40%, 60px 80%)"
        );
        // mask-position, mask-size, mask-border-*
        assert_eq!(mixed("mask-position", "10px 30px", "20px 20px", 0.5), "15px 25px");
        assert_eq!(mixed("mask-size", "10px 20px", "30px 60px", 0.5), "20px 40px");
        assert_eq!(mixed("mask-border-slice", "20%", "10%", 0.5), "15%");
        assert_eq!(mixed("mask-border-width", "10px", "20px", 0.5), "15px");
        assert_eq!(mixed("mask-border-outset", "0px", "5px", -0.3), "0px");
        assert_eq!(text(&compose("mask-border-slice", &value("1 2 3 4"), &value("1 2 3 4"), Composite::Add)), "2 4 6 8");
    }

    #[test]
    fn calc_size_interpolation_and_composition() {
        let ser = |v: &[CV]| crate::syntax::serialize(&v[0], false);
        // Keyword + calc-size() interpolates even when interpolate-size is numeric-only (allow_keywords = false).
        let r = interpolate("width", &value("auto"), &value("calc-size(any, 50px)"), 0.75).unwrap();
        assert_eq!(ser(&r), "calc-size(auto, 37.5px + (0.25 * size))");
        // Concrete basis calc-size() substitutes size with basis.
        let r2 = interpolate("width", &value("auto"), &value("calc-size(50px, size)"), 0.75).unwrap();
        assert_eq!(ser(&r2), "calc-size(auto, 37.5px + (0.25 * size))");
        // Nested calc-size() flattens cleanly into the inner keyword basis.
        let r3 = interpolate(
            "width",
            &value("calc-size(fit-content, 20px)"),
            &value("calc-size(calc-size(fit-content, 40px), size)"),
            0.75,
        )
        .unwrap();
        assert_eq!(ser(&r3), "calc-size(fit-content, 35px)");
        // initial / unset under allow-keywords promote to auto (except max-*).
        let r4 = interpolate_with_keywords("width", &value("initial"), &value("50px"), 0.3, true).unwrap();
        assert_eq!(ser(&r4), "calc-size(auto, 15px + (0.7 * size))");
        assert!(interpolate_with_keywords("max-width", &value("initial"), &value("50px"), 0.3, true).is_none());
        // Additive composition with allow-keywords.
        let c1 = compose_with_keywords("width", &value("100px"), &value("auto"), Composite::Add, true);
        assert_eq!(ser(&c1), "calc-size(auto, 100px + size)");
        // Incompatible bases fall back to added value.
        let c2 = compose_with_keywords("width", &value("max-content"), &value("auto"), Composite::Add, true);
        assert_eq!(text(&c2), "auto");
    }

    #[test]
    fn css_backgrounds_interpolation_and_composition() {
        // box-shadow: omitted color treated as currentcolor when paired with explicit color.
        let s1 = interpolate("box-shadow", &value("10px 20px black"), &value("30px 40px"), 0.5).unwrap();
        assert_eq!(text(&s1), "20px 30px color-mix(in srgb, black 50%, currentcolor 50%)");
        // box-shadow: none <-> shadow list pads with transparent zero shadow matching inset.
        let s2 = interpolate("box-shadow", &value("none"), &value("inset 10px 20px 4px 2px rgb(0, 0, 0)"), 0.5).unwrap();
        assert!(text(&s2).contains("5px 10px 2px 1px") && text(&s2).ends_with("inset"));
        // box-shadow: mismatched inset rejects interpolation.
        assert!(interpolate("box-shadow", &value("10px 20px red"), &value("inset 10px 20px blue"), 0.5).is_none());
        // box-shadow: CSS Color 4 color(srgb ...) interpolates in oklab.
        let s3 = interpolate("box-shadow", &value("10px 10px rgb(0 0 0)"), &value("10px 10px color(srgb 1 1 1)"), 0.5).unwrap();
        assert!(text(&s3).contains("oklab("), "got: {}", text(&s3));
        // background-size: additive composition with LCM list expansion.
        let bs1 = compose("background-size", &value("40px 40px"), &value("60px 60px, 260px 260px"), Composite::Add);
        assert_eq!(text(&bs1), "100px 100px, 300px 300px");
        // background-size: incompatible keyword falls back to added value.
        let bs2 = compose("background-size", &value("auto, contain"), &value("100px 150px"), Composite::Add);
        assert_eq!(text(&bs2), "100px 150px");
        // background-position: LCM expansion on interpolation and composition.
        let bp1 = interpolate("background-position", &value("0px 0px, 80px 0px"), &value("40px 40px, 80px 80px, 0px 80px"), 0.5).unwrap();
        assert_eq!(text(&bp1), "20px 20px, 80px 40px, 0px 40px, 60px 20px, 40px 40px, 40px 40px");
        let bp2 = compose("background-position", &value("top 20% left 40%"), &value("left 60% top 80%"), Composite::Add);
        assert_eq!(text(&bp2), "100% 100%");
    }

    #[test]
    fn sprint51_animations_transitions_parsing_and_interp() {
        // Easing canonicalization: step-start vs jump-start, step-end/end/jump-end -> steps(N).
        assert_eq!(Easing::parse(&value("step-start")).unwrap().css_text(), "steps(1, start)");
        assert_eq!(Easing::parse(&value("step-end")).unwrap().css_text(), "steps(1)");
        assert_eq!(Easing::parse(&value("steps(2, jump-start)")).unwrap().css_text(), "steps(2, jump-start)");
        assert_eq!(Easing::parse(&value("steps(2, start)")).unwrap().css_text(), "steps(2, start)");
        assert_eq!(Easing::parse(&value("steps(2, end)")).unwrap().css_text(), "steps(2)");
        assert_eq!(Easing::parse(&value("steps(2, jump-end)")).unwrap().css_text(), "steps(2)");
        assert!(Easing::parse(&value("steps(0, jump-start)")).is_none());
        assert!(Easing::parse(&value("steps(1, jump-none)")).is_none());

        // Premultiplied color extrapolation clamps alpha before unpremultiplying.
        let c = mix_colors(values::Color::TRANSPARENT, values::Color { r: 0, g: 128, b: 0, a: 255 }, 1.5);
        assert_eq!((c.r, c.g, c.b, c.a), (0, 192, 0, 255));

        // Non-animatable guards.
        assert!(interpolate("animation-name", &value("a"), &value("b"), 0.5).is_none());
        assert!(interpolate("transition-duration", &value("1s"), &value("2s"), 0.5).is_none());

        // Syntax canonicalization & validation.
        assert_eq!(crate::syntax::canonical("animation-name", &value("NONE")).as_deref(), Some("none"));
        assert!(!crate::syntax::valid("animation-name", &value("\"\"")));
        assert!(!crate::syntax::valid("animation-composition", &value("auto")));
        assert_eq!(crate::syntax::canonical("animation-range-start", &value("cover 0%")).as_deref(), Some("cover"));
        assert_eq!(crate::syntax::canonical("animation-range-end", &value("cover 100%")).as_deref(), Some("cover"));
        assert_eq!(crate::syntax::canonical("animation-range", &value("normal normal")).as_deref(), Some("normal"));
        assert_eq!(crate::syntax::canonical("animation-range", &value("entry 0% exit 100%")).as_deref(), Some("entry exit"));
        assert_eq!(crate::syntax::canonical("transition-property", &value("ALL, INVALID, SYNTAX, SRC")).as_deref(), Some("all, INVALID, SYNTAX, SRC"));
        assert!(!crate::syntax::valid("transition-property", &value("none, one")));
        assert!(!crate::syntax::valid("transition", &value("-1s -2s")));
        assert!(!crate::syntax::valid("animation", &value("-1s -2s")));
    }

    #[test]
    fn sprint53_css_color_interpolation_and_parsing() {
        // Non-legacy colour endpoints interpolate in OKLab including at t=0 and t=1.
        assert_eq!(mixed("color", "rgb(0 0 0)", "color(srgb 1 1 1)", 0.0), "oklab(0 0 0)");
        assert_eq!(mixed("color", "rgb(0 0 0)", "color(srgb 1 1 1)", 1.0), "oklab(1 0 0)");
        assert_eq!(mixed("color", "color(srgb 0 0 0)", "color(srgb 1 1 1)", 0.3), "oklab(0.3 0 0)");
        // Missing alpha carries forward across OKLab interpolation.
        assert_eq!(mixed("color", "oklab(0 0 0 / none)", "oklab(1 0 0 / 0.5)", 0.5), "oklab(0.5 0 0 / 0.5)");
        assert_eq!(mixed("color", "oklab(0 0 0 / none)", "oklab(1 0 0 / none)", 0.5), "oklab(0.5 0 0 / none)");
        // contrast-color() in box-shadow interpolates with lime.
        let s = interpolate("box-shadow", &value("contrast-color(white) 100px 0px"), &value("lime 100px 0px"), 0.5).unwrap();
        assert_eq!(text(&s), "100px 0px rgba(0, 128, 0, 1)");
        // color-layers() validation and specified serialization.
        assert_eq!(crate::syntax::canonical("color", &value("color-layers(normal, red, blue)")).as_deref(), Some("color-layers(red, blue)"));
        assert_eq!(crate::syntax::canonical("color", &value("color-layers(multiply, red, blue)")).as_deref(), Some("color-layers(multiply, red, blue)"));
        assert!(!crate::syntax::valid("color", &value("color-layers(normal)")));
        assert!(!crate::syntax::valid("color", &value("color-layers(plus-lighter, red, blue)")));
        // Relative colour specified serialization: xyz -> xyz-d65 and calc() canonical order.
        assert_eq!(
            crate::syntax::canonical("color", &value("color(from color(xyz 7 -20.5 100) xyz x y z)")).as_deref(),
            Some("color(from color(xyz-d65 7 -20.5 100) xyz-d65 x y z)")
        );
        assert_eq!(
            crate::syntax::canonical("color", &value("lab(from lab(50 -30 40) calc(l - 20) calc(a / 3) calc(b / 2))")).as_deref(),
            Some("lab(from lab(50 -30 40) calc(-20 + l) calc(0.333333 * a) calc(0.5 * b))")
        );
        assert_eq!(
            crate::syntax::canonical("color", &value("rgb(from rebeccapurple r calc(g * .5 + g * .5) 10)")).as_deref(),
            Some("rgb(from rebeccapurple r calc((0.5 * g) + (0.5 * g)) 10)")
        );
        // alpha() with tree-counting functions validates cleanly.
        assert!(crate::syntax::valid("color", &value("alpha(from green / sibling-index())")));
        assert!(crate::syntax::valid("color", &value("alpha(from green / calc(sibling-index() * 0.2))")));
    }
}
