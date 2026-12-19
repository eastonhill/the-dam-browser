//! Parsing property values: colours, lengths (with `calc()`), `var()`.

use slop_css::{ComponentValue as CV, Token};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Color = Color { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK: Color = Color::rgb(0, 0, 0);
    pub const WHITE: Color = Color::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color { r, g, b, a: 255 }
    }

    pub fn is_visible(&self) -> bool {
        self.a > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColorValue {
    Color(Color),
    CurrentColor,
}

/// A linear length: `px + pct% of the percentage basis`.
/// `has_pct` remembers whether a percentage term was present even when
/// `pct == 0.0` (e.g. `0%` or `calc(0% + 10px)`).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Lin {
    pub px: f32,
    pub pct: f32,
    pub has_pct: bool,
}

impl Lin {
    pub fn resolve(&self, basis: f32) -> f32 {
        if !self.has_pct {
            self.px
        } else {
            self.px + self.pct * basis / 100.0
        }
    }
}

/// A computed length. Expressions whose result depends on the percentage
/// basis in a non-linear way (`min()`/`max()`/`clamp()`, `round()`, ...
/// mixing percentages and lengths) can only be resolved during layout,
/// so they are kept as a [`CalcNode`] tree.
#[derive(Clone, Debug, PartialEq)]
pub enum Length {
    Lin(Lin),
    Calc(Box<CalcNode>),
}

/// Basis keyword for `calc-size(<basis>, <expr>)` (CSS Values 5 §10.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcSizeBasis {
    Any,
    Auto,
    MinContent,
    MaxContent,
    FitContent,
    Stretch,
    Content,
}

/// A `calc()` expression of type `<length-percentage>`. Number-typed parts
/// are folded into constants while parsing, so only lengths remain.
#[derive(Clone, Debug, PartialEq)]
pub enum CalcNode {
    Lin(Lin),
    Sum(Vec<CalcNode>),
    Scale(Box<CalcNode>, f32),
    Min(Vec<CalcNode>),
    Max(Vec<CalcNode>),
    Clamp(Box<[CalcNode; 3]>),
    Abs(Box<CalcNode>),
    /// round(strategy, value, step)
    Round(RoundMode, Box<[CalcNode; 2]>),
    /// mod() (`true`, sign of the divisor) or rem() (`false`, sign of the dividend).
    Mod(bool, Box<[CalcNode; 2]>),
    Hypot(Vec<CalcNode>),
    /// `calc-size(<basis>, <expr>)` whose `<expr>` references `size`.
    CalcSize(CalcSizeBasis, Box<CalcNode>),
    /// The `size` keyword inside a `calc-size()` calculation.
    SizeKeyword,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundMode {
    Nearest,
    Up,
    Down,
    ToZero,
}

/// Maximum finite clamped length in CSS px for `calc(infinity * 1px)` at used/computed time.
const MAX_CLAMPED_PX: f32 = 3.355443e7;

fn clamp_non_finite_px(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else if v.is_infinite() {
        if v > 0.0 { MAX_CLAMPED_PX } else { -MAX_CLAMPED_PX }
    } else {
        v
    }
}

fn round_to(mode: RoundMode, v: f32, step: f32) -> f32 {
    if v.is_nan() || step.is_nan() || step == 0.0 {
        return f32::NAN;
    }
    if v.is_infinite() && step.is_infinite() {
        return f32::NAN;
    }
    if v.is_infinite() {
        return v;
    }
    if step.is_infinite() {
        return match mode {
            RoundMode::Nearest | RoundMode::ToZero => 0.0_f32.copysign(v),
            RoundMode::Up => {
                if v > 0.0 {
                    f32::INFINITY
                } else if v == 0.0 && v.is_sign_positive() {
                    0.0
                } else {
                    -0.0
                }
            }
            RoundMode::Down => {
                if v < 0.0 {
                    f32::NEG_INFINITY
                } else if v == 0.0 && v.is_sign_negative() {
                    -0.0
                } else {
                    0.0
                }
            }
        };
    }
    let step = step.abs();
    let q = (v as f64) / (step as f64);
    let r = match mode {
        // Ties round towards +infinity.
        RoundMode::Nearest => (q + 0.5).floor(),
        RoundMode::Up => q.ceil(),
        RoundMode::Down => q.floor(),
        RoundMode::ToZero => q.trunc(),
    };
    let out = (r * (step as f64)) as f32;
    if out == 0.0 { 0.0_f32.copysign(v) } else { out }
}

fn modulo(sign_of_divisor: bool, a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() || a.is_infinite() || b == 0.0 {
        return f32::NAN;
    }
    if b.is_infinite() {
        if !sign_of_divisor {
            return a;
        }
        if a == 0.0 {
            return 0.0_f32.copysign(b);
        }
        // CSS Values 4 §10.6: mod(A, ±∞) is NaN when A and B have opposite signs.
        return if a.is_sign_positive() == b.is_sign_positive() { a } else { f32::NAN };
    }
    if sign_of_divisor {
        let res = ((a as f64) - (b as f64) * ((a as f64) / (b as f64)).floor()) as f32;
        if res == 0.0 { 0.0_f32.copysign(b) } else { res }
    } else {
        a % b
    }
}

impl CalcNode {
    pub fn resolve(&self, basis: f32) -> f32 {
        self.resolve_inner(basis, None)
    }

    pub fn resolve_with_size(&self, basis: f32, size_basis: f32) -> f32 {
        self.resolve_inner(basis, Some(size_basis))
    }

    fn resolve_inner(&self, basis: f32, size_basis: Option<f32>) -> f32 {
        match self {
            CalcNode::Lin(l) => l.resolve(basis),
            CalcNode::Sum(v) => v.iter().map(|n| n.resolve_inner(basis, size_basis)).reduce(|a, b| a + b).unwrap_or(0.0),
            CalcNode::Scale(n, k) => n.resolve_inner(basis, size_basis) * k,
            CalcNode::Min(v) => v.iter().map(|n| n.resolve_inner(basis, size_basis)).reduce(css_min).unwrap_or(f32::INFINITY),
            CalcNode::Max(v) => v.iter().map(|n| n.resolve_inner(basis, size_basis)).reduce(css_max).unwrap_or(f32::NEG_INFINITY),
            CalcNode::Clamp(c) => {
                let (lo, val, hi) = (
                    c[0].resolve_inner(basis, size_basis),
                    c[1].resolve_inner(basis, size_basis),
                    c[2].resolve_inner(basis, size_basis),
                );
                css_max(lo, css_min(val, hi))
            }
            CalcNode::Abs(n) => n.resolve_inner(basis, size_basis).abs(),
            CalcNode::Round(mode, c) => round_to(*mode, c[0].resolve_inner(basis, size_basis), c[1].resolve_inner(basis, size_basis)),
            CalcNode::Mod(m, c) => modulo(*m, c[0].resolve_inner(basis, size_basis), c[1].resolve_inner(basis, size_basis)),
            CalcNode::Hypot(v) => v.iter().map(|n| {
                let x = n.resolve_inner(basis, size_basis) as f64;
                x * x
            }).sum::<f64>().sqrt() as f32,
            CalcNode::CalcSize(_, expr) => expr.resolve_inner(basis, size_basis),
            CalcNode::SizeKeyword => size_basis.unwrap_or(0.0),
        }
    }

    pub fn scale_px(&self, k: f32) -> CalcNode {
        match self {
            CalcNode::Lin(l) => CalcNode::Lin(Lin { px: l.px * k, pct: l.pct, has_pct: l.has_pct }),
            CalcNode::Sum(v) => CalcNode::Sum(v.iter().map(|n| n.scale_px(k)).collect()),
            CalcNode::Scale(n, s) => CalcNode::Scale(Box::new(n.scale_px(k)), *s),
            CalcNode::Min(v) => CalcNode::Min(v.iter().map(|n| n.scale_px(k)).collect()),
            CalcNode::Max(v) => CalcNode::Max(v.iter().map(|n| n.scale_px(k)).collect()),
            CalcNode::Clamp(c) => CalcNode::Clamp(Box::new([c[0].scale_px(k), c[1].scale_px(k), c[2].scale_px(k)])),
            CalcNode::Abs(n) => CalcNode::Abs(Box::new(n.scale_px(k))),
            CalcNode::Round(m, c) => CalcNode::Round(*m, Box::new([c[0].scale_px(k), c[1].scale_px(k)])),
            CalcNode::Mod(m, c) => CalcNode::Mod(*m, Box::new([c[0].scale_px(k), c[1].scale_px(k)])),
            CalcNode::Hypot(v) => CalcNode::Hypot(v.iter().map(|n| n.scale_px(k)).collect()),
            CalcNode::CalcSize(b, expr) => CalcNode::CalcSize(*b, Box::new(expr.scale_px(k))),
            CalcNode::SizeKeyword => CalcNode::SizeKeyword,
        }
    }

    pub fn has_percentage(&self) -> bool {
        match self {
            CalcNode::Lin(l) => l.has_pct || l.pct != 0.0,
            CalcNode::Scale(n, _) | CalcNode::Abs(n) | CalcNode::CalcSize(_, n) => n.has_percentage(),
            CalcNode::Sum(v) | CalcNode::Min(v) | CalcNode::Max(v) | CalcNode::Hypot(v) => v.iter().any(CalcNode::has_percentage),
            CalcNode::Clamp(c) => c.iter().any(CalcNode::has_percentage),
            CalcNode::Round(_, c) | CalcNode::Mod(_, c) => c.iter().any(CalcNode::has_percentage),
            CalcNode::SizeKeyword => false,
        }
    }

    pub fn has_size_keyword(&self) -> bool {
        match self {
            CalcNode::SizeKeyword => true,
            CalcNode::Lin(_) => false,
            CalcNode::Scale(n, _) | CalcNode::Abs(n) | CalcNode::CalcSize(_, n) => n.has_size_keyword(),
            CalcNode::Sum(v) | CalcNode::Min(v) | CalcNode::Max(v) | CalcNode::Hypot(v) => v.iter().any(CalcNode::has_size_keyword),
            CalcNode::Clamp(c) => c.iter().any(CalcNode::has_size_keyword),
            CalcNode::Round(_, c) | CalcNode::Mod(_, c) => c.iter().any(CalcNode::has_size_keyword),
        }
    }

    pub fn calc_size_basis(&self) -> Option<CalcSizeBasis> {
        match self {
            CalcNode::CalcSize(b, _) => Some(*b),
            _ => None,
        }
    }

    /// Fold what does not depend on the percentage basis or `size` keyword:
    /// a tree without percentages or `size` becomes a plain length, linear trees a [`Lin`].
    fn simplify(self) -> CalcNode {
        if !self.has_percentage() && !self.has_size_keyword() && self.calc_size_basis().is_none() {
            let px = self.resolve(0.0);
            return CalcNode::Lin(Lin { px, pct: 0.0, has_pct: false });
        }
        match self {
            CalcNode::Sum(v) => {
                let mut lin = Lin::default();
                let mut rest = Vec::new();
                for n in v {
                    match n {
                        CalcNode::Lin(l) => {
                            lin.px += l.px;
                            lin.pct += l.pct;
                            lin.has_pct |= l.has_pct || l.pct != 0.0;
                        }
                        other => rest.push(other),
                    }
                }
                if rest.is_empty() {
                    return CalcNode::Lin(lin);
                }
                if lin != Lin::default() {
                    rest.push(CalcNode::Lin(lin));
                }
                if rest.len() == 1 { rest.pop().unwrap() } else { CalcNode::Sum(rest) }
            }
            CalcNode::Scale(n, k) => match *n {
                CalcNode::Lin(l) => CalcNode::Lin(Lin {
                    px: if l.px == 0.0 && l.has_pct { 0.0 } else { l.px * k },
                    pct: if l.has_pct { l.pct * k } else { 0.0 },
                    has_pct: l.has_pct,
                }),
                CalcNode::Scale(inner, k2) => CalcNode::Scale(inner, k * k2),
                other => CalcNode::Scale(Box::new(other), k),
            },
            other => other,
        }
    }
}

impl Default for Length {
    fn default() -> Self {
        Length::ZERO
    }
}

impl Length {
    pub const ZERO: Length = Length::Lin(Lin { px: 0.0, pct: 0.0, has_pct: false });

    pub fn scale_px(&self, k: f32) -> Length {
        if (k - 1.0).abs() < 1e-6 {
            return self.clone();
        }
        match self {
            Length::Lin(l) => Length::Lin(Lin { px: l.px * k, pct: l.pct, has_pct: l.has_pct }),
            Length::Calc(c) => Length::Calc(Box::new(c.scale_px(k))),
        }
    }

    pub fn px(px: f32) -> Length {
        Length::Lin(Lin { px, pct: 0.0, has_pct: false })
    }

    pub fn percent(pct: f32) -> Length {
        Length::Lin(Lin { px: 0.0, pct, has_pct: true })
    }

    pub fn resolve(&self, basis: f32) -> f32 {
        let v = match self {
            Length::Lin(l) => l.resolve(basis),
            Length::Calc(c) => c.resolve(basis),
        };
        clamp_non_finite_px(v)
    }

    pub fn resolve_with_size(&self, basis: f32, size_basis: f32) -> f32 {
        let v = match self {
            Length::Lin(l) => l.resolve(basis),
            Length::Calc(c) => c.resolve_with_size(basis, size_basis),
        };
        clamp_non_finite_px(v)
    }

    pub fn calc_size_basis(&self) -> Option<CalcSizeBasis> {
        match self {
            Length::Lin(_) => None,
            Length::Calc(c) => c.calc_size_basis(),
        }
    }

    pub fn has_percentage(&self) -> bool {
        match self {
            Length::Lin(l) => l.has_pct || l.pct != 0.0,
            Length::Calc(c) => c.has_percentage(),
        }
    }
}

/// What relative units are relative to.
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub font_size: f32,
    pub root_font_size: f32,
    pub viewport_width: f32,
    pub viewport_height: f32,
    /// The size of the nearest query container, for `cqw` and friends
    /// (the viewport when there is none).
    pub container_width: f32,
    pub container_height: f32,
    /// The used line height, for `lh` (0: `normal`, 1.2em).
    pub line_height: f32,
    /// The advance of "0" in the element's font, for `ch` (0: unknown, 0.5em).
    pub ch: f32,
    /// The x height of the element's font, for `ex` (0: unknown, 0.5em).
    pub ex: f32,
    /// Effective CSS `zoom` factor (CSS Viewport 1): scales physical & root-relative units.
    pub zoom: f32,
}

thread_local! {
    /// The root element's used line height, for `rlh` (0 before it is known).
    static ROOT_LINE_HEIGHT: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
    /// The root element's measured `(ch, ex)` in px (unzoomed), for `rch`/`rex`.
    static ROOT_FONT_UNITS: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 0.0)) };
    /// Whether the element currently being styled has a vertical writing mode,
    /// for resolving `cqi`/`cqb` container-relative units (CSS Conditional 5 §6.1).
    static ELEMENT_VERTICAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Current element's 1-based DOM `(sibling_index, sibling_count)` for CSS
    /// Values 5 `sibling-index()` / `sibling-count()` (`(0, 0)` when unavailable).
    static SIBLING_POS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
    /// Browser text-only zoom factor (1.0 when full-page zoom is active or unzoomed).
    /// Scales default/absolute/viewport font sizes without scaling non-font CSS pixels.
    static TEXT_ZOOM: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// Temporary scale applied to non-font-relative length units while evaluating
    /// `font-size` under text-only zoom (1.0 outside `compute_font_size`).
    static FONT_SIZE_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Current browser text-only zoom factor on this thread (`1.0` by default).
#[inline]
pub fn text_zoom() -> f32 {
    TEXT_ZOOM.with(|z| z.get())
}

/// Run `f` with browser text-only zoom set to `zoom` on the current thread,
/// restoring the previous factor on return or unwind.
pub fn with_text_zoom<R>(zoom: f32, f: impl FnOnce() -> R) -> R {
    let clamped = if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 };
    struct Restore(f32);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEXT_ZOOM.with(|z| z.set(self.0));
        }
    }
    let prev = TEXT_ZOOM.with(|z| z.replace(clamped));
    let _guard = Restore(prev);
    f()
}

/// Run `f` with non-font-relative lengths scaled by `scale` (used only inside
/// `compute_font_size` so `px`/`pt`/`vw`/`cqw` scale with text-only zoom while
/// `em`/`rem`/`ch`/`ex`/`lh`/`%` do not double-scale).
pub(crate) fn with_font_size_scale<R>(scale: f32, f: impl FnOnce() -> R) -> R {
    if (scale - 1.0).abs() <= 1e-6 || !scale.is_finite() || scale <= 0.0 {
        return f();
    }
    struct Restore(f32);
    impl Drop for Restore {
        fn drop(&mut self) {
            FONT_SIZE_SCALE.with(|s| s.set(self.0));
        }
    }
    let prev = FONT_SIZE_SCALE.with(|s| s.replace(scale));
    let _guard = Restore(prev);
    f()
}

/// Set the root's line height for `rlh` (0 to forget it).
pub fn set_root_line_height(px: f32) {
    ROOT_LINE_HEIGHT.with(|r| r.set(px));
}

pub(crate) fn root_line_height() -> f32 {
    ROOT_LINE_HEIGHT.with(|r| r.get())
}

/// Set the root's measured `(ch, ex)` font metrics (unzoomed px) for `rch`/`rex`.
pub(crate) fn set_root_font_units(ch: f32, ex: f32) {
    ROOT_FONT_UNITS.with(|r| r.set((ch, ex)));
}

pub(crate) fn root_font_units() -> (f32, f32) {
    ROOT_FONT_UNITS.with(|r| r.get())
}

pub(crate) struct VerticalGuard(bool);

impl Drop for VerticalGuard {
    fn drop(&mut self) {
        ELEMENT_VERTICAL.with(|c| c.set(self.0));
    }
}

/// Set whether the current element has a vertical writing mode until the guard drops.
pub(crate) fn vertical_guard(vertical: bool) -> VerticalGuard {
    let old = ELEMENT_VERTICAL.with(|c| c.replace(vertical));
    VerticalGuard(old)
}

pub struct SiblingPosGuard((u32, u32));

impl Drop for SiblingPosGuard {
    fn drop(&mut self) {
        SIBLING_POS.with(|c| c.set(self.0));
    }
}

/// Set the thread-local `(sibling_index, sibling_count)` until the guard drops.
pub fn sibling_pos_guard(index: u32, count: u32) -> SiblingPosGuard {
    let old = SIBLING_POS.with(|c| c.replace((index, count)));
    SiblingPosGuard(old)
}

/// Read the current thread-local `(sibling_index, sibling_count)` if set.
pub fn current_sibling_pos() -> Option<(u32, u32)> {
    let p = SIBLING_POS.with(|c| c.get());
    (p.0 > 0 && p.1 > 0).then_some(p)
}

/// Run `f` with the thread-local `(sibling_index, sibling_count)` set.
pub fn with_sibling_pos<R>(index: u32, count: u32, f: impl FnOnce() -> R) -> R {
    let _g = sibling_pos_guard(index, count);
    f()
}

/// 1-based DOM element `(sibling_index, sibling_count)` of `el` (CSS Values 5 §10.1).
pub fn sibling_position(doc: &slop_html::Document, el: slop_html::NodeId) -> (u32, u32) {
    let Some(parent) = doc.parent(el) else { return (1, 1) };
    let mut idx = 0u32;
    let mut count = 0u32;
    for &c in doc.children(parent) {
        if doc.element(c).is_some() {
            count += 1;
            if c == el {
                idx = count;
            }
        }
    }
    if idx == 0 { (1, 1) } else { (idx, count) }
}

/// Whether a component-value slice mentions `sibling-index()` or `sibling-count()`.
pub fn contains_tree_counting(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values } => {
            name.eq_ignore_ascii_case("sibling-index")
                || name.eq_ignore_ascii_case("sibling-count")
                || contains_tree_counting(values)
        }
        CV::Block { values, .. } => contains_tree_counting(values),
        _ => false,
    })
}

pub fn non_ws(values: &[CV]) -> Vec<&CV> {
    values.iter().filter(|v| !v.is_whitespace()).collect()
}

/// The single non-whitespace item, if there is exactly one.
pub fn single(values: &[CV]) -> Option<&CV> {
    let items = non_ws(values);
    if items.len() == 1 { Some(items[0]) } else { None }
}

pub fn keyword(values: &[CV]) -> Option<String> {
    single(values)?.ident().map(str::to_ascii_lowercase)
}

// ----- Lengths and calc() -------------------------------------------------------------------

/// A calc() operand: a number, a length(-percentage) or an angle in degrees.
#[derive(Clone, Debug)]
enum Q {
    Num(f32),
    Len(CalcNode),
    Angle(f32),
    Time(f32),
    Res(f32),
    Freq(f32),
}

fn len(node: CalcNode) -> Q {
    Q::Len(node.simplify())
}

fn unit_px(n: f32, unit: &str, ctx: &Ctx) -> Option<Lin> {
    let u = unit.to_ascii_lowercase();
    let z = if ctx.zoom > 0.0 { ctx.zoom } else { 1.0 };
    let fs = FONT_SIZE_SCALE.with(|s| s.get());
    let zf = z * fs;
    let px = match u.as_str() {
        "px" => n * zf,
        "em" => n * ctx.font_size,
        "rem" => n * ctx.root_font_size * z,
        "ch" if ctx.ch > 0.0 => n * ctx.ch,
        "ex" if ctx.ex > 0.0 => n * ctx.ex,
        "ic" => n * ctx.font_size,
        "cap" => n * if ctx.ex > 0.0 { ctx.ex.max(ctx.font_size * 0.72) } else { ctx.font_size * 0.72 },
        "ex" | "ch" => n * ctx.font_size * 0.5,
        "ric" => n * ctx.root_font_size * z,
        "rch" => {
            let rch = ROOT_FONT_UNITS.with(|r| r.get().0);
            n * if rch > 0.0 { rch } else { ctx.root_font_size * 0.5 } * z
        }
        "rex" => {
            let rex = ROOT_FONT_UNITS.with(|r| r.get().1);
            n * if rex > 0.0 { rex } else { ctx.root_font_size * 0.5 } * z
        }
        "rcap" => {
            let rex = ROOT_FONT_UNITS.with(|r| r.get().1);
            n * if rex > 0.0 { rex.max(ctx.root_font_size * 0.72) } else { ctx.root_font_size * 0.72 } * z
        }
        "lh" => n * if ctx.line_height > 0.0 { ctx.line_height } else { ctx.font_size * 1.2 },
        "rlh" => n * z * match ROOT_LINE_HEIGHT.with(|r| r.get()) {
            r if r > 0.0 => r,
            _ => ctx.root_font_size * 1.2,
        },
        "pt" => n * (96.0 / 72.0) * zf,
        "pc" => n * 16.0 * zf,
        "in" => n * 96.0 * zf,
        "cm" => n * (96.0 / 2.54) * zf,
        "mm" => n * (96.0 / 25.4) * zf,
        "q" => n * (96.0 / 101.6) * zf,
        "vw" | "svw" | "lvw" | "dvw" => n * ctx.viewport_width / 100.0 * zf,
        "vh" | "svh" | "lvh" | "dvh" => n * ctx.viewport_height / 100.0 * zf,
        "vi" | "svi" | "lvi" | "dvi" => n * if ELEMENT_VERTICAL.with(|v| v.get()) { ctx.viewport_height } else { ctx.viewport_width } / 100.0 * zf,
        "vb" | "svb" | "lvb" | "dvb" => n * if ELEMENT_VERTICAL.with(|v| v.get()) { ctx.viewport_width } else { ctx.viewport_height } / 100.0 * zf,
        "vmin" | "svmin" | "lvmin" | "dvmin" => n * ctx.viewport_width.min(ctx.viewport_height) / 100.0 * zf,
        "vmax" | "svmax" | "lvmax" | "dvmax" => n * ctx.viewport_width.max(ctx.viewport_height) / 100.0 * zf,
        "cqw" => n * ctx.container_width / 100.0 * fs,
        "cqh" => n * ctx.container_height / 100.0 * fs,
        "cqi" => n * if ELEMENT_VERTICAL.with(|v| v.get()) { ctx.container_height } else { ctx.container_width } / 100.0 * fs,
        "cqb" => n * if ELEMENT_VERTICAL.with(|v| v.get()) { ctx.container_width } else { ctx.container_height } / 100.0 * fs,
        "cqmin" => n * ctx.container_width.min(ctx.container_height) / 100.0 * fs,
        "cqmax" => n * ctx.container_width.max(ctx.container_height) / 100.0 * fs,
        _ => return None,
    };
    Some(Lin { px, pct: 0.0, has_pct: false })
}

/// Parse a CSS `zoom` value: `normal | <number [0,∞]> | <percentage [0,∞]>`,
/// evaluating math expressions (`calc()`, `sign()`, container units). `0` and
/// `0%` compute to `1` per CSS Viewport.
pub fn parse_zoom(values: &[CV], ctx: &Ctx) -> Option<f32> {
    let v = single(values)?;
    match v {
        CV::Token(Token::Ident(w)) if w.eq_ignore_ascii_case("normal") => Some(1.0),
        CV::Token(Token::Number(n, _)) if *n >= 0.0 && n.is_finite() => Some(if *n == 0.0 { 1.0 } else { *n }),
        CV::Token(Token::Percentage(p)) if *p >= 0.0 && p.is_finite() => Some(if *p == 0.0 { 1.0 } else { *p / 100.0 }),
        CV::Function { name, .. } if crate::syntax::is_math_name(name) => {
            let val = match calc_unit(v, ctx)? {
                Q::Num(n) => n,
                Q::Len(node) if node.has_percentage() && node.resolve(0.0).abs() < 1e-6 => node.resolve(100.0) / 100.0,
                _ => return None,
            };
            if !val.is_finite() {
                return None;
            }
            let clamped = val.max(0.0);
            Some(if clamped == 0.0 { 1.0 } else { clamped })
        }
        _ => None,
    }
}

fn angle_deg(n: f32, unit: &str) -> Option<f32> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "deg" => n,
        "rad" => (n as f64).to_degrees() as f32,
        "grad" => n * 0.9,
        "turn" => n * 360.0,
        _ => return None,
    })
}

fn time_sec(n: f32, unit: &str) -> Option<f32> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "s" => n,
        "ms" => n / 1000.0,
        _ => return None,
    })
}

fn res_dppx(n: f32, unit: &str) -> Option<f32> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "dppx" | "x" => n,
        "dpi" => n / 96.0,
        "dpcm" => n * (2.54 / 96.0),
        _ => return None,
    })
}

fn freq_hz(n: f32, unit: &str) -> Option<f32> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "hz" => n,
        "khz" => n * 1000.0,
        _ => return None,
    })
}

fn css_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() { -0.0 } else { 0.0 }
    } else if a < b {
        a
    } else {
        b
    }
}

fn css_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() { 0.0 } else { -0.0 }
    } else if a > b {
        a
    } else {
        b
    }
}

fn calc_unit(v: &CV, ctx: &Ctx) -> Option<Q> {
    calc_unit_env(v, ctx, None)
}

fn calc_unit_env(v: &CV, ctx: &Ctx, size_env: Option<&CalcNode>) -> Option<Q> {
    match v {
        CV::Token(Token::Number(n, _)) => Some(Q::Num(*n)),
        CV::Token(Token::Dimension(n, unit)) => {
            if let Some(l) = unit_px(*n, unit, ctx) {
                Some(Q::Len(CalcNode::Lin(l)))
            } else if let Some(d) = angle_deg(*n, unit) {
                Some(Q::Angle(d))
            } else if let Some(t) = time_sec(*n, unit) {
                Some(Q::Time(t))
            } else if let Some(r) = res_dppx(*n, unit) {
                Some(Q::Res(r))
            } else {
                freq_hz(*n, unit).map(Q::Freq)
            }
        }
        CV::Token(Token::Percentage(p)) => Some(Q::Len(CalcNode::Lin(Lin { px: 0.0, pct: *p, has_pct: true }))),
        CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
            "pi" => Some(Q::Num(std::f32::consts::PI)),
            "e" => Some(Q::Num(std::f32::consts::E)),
            "infinity" => Some(Q::Num(f32::INFINITY)),
            "-infinity" => Some(Q::Num(f32::NEG_INFINITY)),
            "nan" => Some(Q::Num(f32::NAN)),
            "size" => size_env.map(|n| Q::Len(n.clone())),
            _ => None,
        },
        CV::Block { open: '(', values } => calc_sum_env(values, ctx, size_env),
        CV::Function { name, values } => math_function_env(&name.to_ascii_lowercase(), values, ctx, size_env),
        _ => None,
    }
}

/// The arguments of a math function, each a calc sum.
fn math_args_env(values: &[CV], ctx: &Ctx, size_env: Option<&CalcNode>) -> Option<Vec<Q>> {
    values.split(|v| *v == CV::Token(Token::Comma)).map(|a| calc_sum_env(a, ctx, size_env)).collect()
}

/// Arguments brought to one type: all numbers, all angles or all lengths
/// (`0` is accepted as a length or an angle).
enum Same {
    Num(Vec<f32>),
    Angle(Vec<f32>),
    Time(Vec<f32>),
    Res(Vec<f32>),
    Freq(Vec<f32>),
    Len(Vec<CalcNode>),
}

fn same_type(args: Vec<Q>) -> Option<Same> {
    if args.is_empty() {
        return None;
    }
    if args.iter().all(|a| matches!(a, Q::Num(_))) {
        return Some(Same::Num(args.into_iter().map(|a| if let Q::Num(n) = a { n } else { 0.0 }).collect()));
    }
    if args.iter().all(|a| matches!(a, Q::Angle(_))) {
        return Some(Same::Angle(args.into_iter().map(|a| if let Q::Angle(d) = a { d } else { 0.0 }).collect()));
    }
    if args.iter().all(|a| matches!(a, Q::Time(_))) {
        return Some(Same::Time(args.into_iter().map(|a| if let Q::Time(t) = a { t } else { 0.0 }).collect()));
    }
    if args.iter().all(|a| matches!(a, Q::Res(_))) {
        return Some(Same::Res(args.into_iter().map(|a| if let Q::Res(r) = a { r } else { 0.0 }).collect()));
    }
    if args.iter().all(|a| matches!(a, Q::Freq(_))) {
        return Some(Same::Freq(args.into_iter().map(|a| if let Q::Freq(f) = a { f } else { 0.0 }).collect()));
    }
    args.into_iter()
        .map(|a| match a {
            Q::Len(l) => Some(l),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(Same::Len)
}

/// Apply a function to arguments of one type, keeping the type.
fn same_type_op(args: Vec<Q>, num: impl Fn(&[f32]) -> Option<f32>, node: impl FnOnce(Vec<CalcNode>) -> Option<CalcNode>) -> Option<Q> {
    Some(match same_type(args)? {
        Same::Num(v) => Q::Num(num(&v)?),
        Same::Angle(v) => Q::Angle(num(&v)?),
        Same::Time(v) => Q::Time(num(&v)?),
        Same::Res(v) => Q::Res(num(&v)?),
        Same::Freq(v) => Q::Freq(num(&v)?),
        Same::Len(v) => {
            if v.iter().all(|c| matches!(c, CalcNode::Lin(l) if l.px == 0.0 && l.has_pct)) {
                let pcts: Vec<f32> = v.iter().map(|c| match c { CalcNode::Lin(l) => l.pct, _ => 0.0 }).collect();
                Q::Len(CalcNode::Lin(Lin { px: 0.0, pct: num(&pcts)?, has_pct: true }))
            } else {
                len(node(v)?)
            }
        }
    })
}

fn two(v: Vec<CalcNode>) -> Option<Box<[CalcNode; 2]>> {
    let arr: [CalcNode; 2] = v.try_into().ok()?;
    Some(Box::new(arr))
}

fn math_function_env(name: &str, values: &[CV], ctx: &Ctx, size_env: Option<&CalcNode>) -> Option<Q> {
    let num = |q: &Q| match q {
        Q::Num(n) => Some(*n),
        _ => None,
    };
    match name {
        "calc" | "-webkit-calc" | "-moz-calc" => calc_sum_env(values, ctx, size_env),
        "min" | "max" => {
            let args = math_args_env(values, ctx, size_env)?;
            let is_min = name == "min";
            same_type_op(
                args,
                |v| v.iter().copied().reduce(if is_min { css_min } else { css_max }),
                |v| Some(if is_min { CalcNode::Min(v) } else { CalcNode::Max(v) }),
            )
        }
        "clamp" => {
            // `none` for either bound means no bound.
            let parts: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
            if parts.len() != 3 {
                return None;
            }
            let is_none = |p: &[CV]| single(p).and_then(CV::ident).is_some_and(|w| w.eq_ignore_ascii_case("none"));
            let val = calc_sum_env(parts[1], ctx, size_env)?;
            let bound = |p: &[CV], inf: f32| -> Option<Q> {
                if !is_none(p) {
                    return calc_sum_env(p, ctx, size_env);
                }
                Some(match &val {
                    Q::Num(_) => Q::Num(inf),
                    Q::Angle(_) => Q::Angle(inf),
                    Q::Time(_) => Q::Time(inf),
                    Q::Res(_) => Q::Res(inf),
                    Q::Freq(_) => Q::Freq(inf),
                    Q::Len(CalcNode::Lin(l)) if l.px == 0.0 && l.has_pct => {
                        Q::Len(CalcNode::Lin(Lin { px: 0.0, pct: inf, has_pct: true }))
                    }
                    Q::Len(_) => Q::Len(CalcNode::Lin(Lin { px: inf, pct: 0.0, has_pct: false })),
                })
            };
            let lo = bound(parts[0], f32::NEG_INFINITY)?;
            let hi = bound(parts[2], f32::INFINITY)?;
            same_type_op(
                vec![lo, val, hi],
                |v| Some(css_max(v[0], css_min(v[1], v[2]))),
                |v| Some(CalcNode::Clamp(Box::new(v.try_into().ok()?))),
            )
        }
        "round" => {
            let mut parts: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
            let mut mode = RoundMode::Nearest;
            if let Some(w) = parts.first().and_then(|p| single(p)).and_then(CV::ident) {
                let m = match w.to_ascii_lowercase().as_str() {
                    "nearest" => Some(RoundMode::Nearest),
                    "up" => Some(RoundMode::Up),
                    "down" => Some(RoundMode::Down),
                    "to-zero" => Some(RoundMode::ToZero),
                    _ => None,
                };
                if let Some(m) = m {
                    mode = m;
                    parts.remove(0);
                }
            }
            let mut args: Vec<Q> = parts.iter().map(|p| calc_sum_env(p, ctx, size_env)).collect::<Option<_>>()?;
            match args.len() {
                // Without a step, the value must be a number and the step is 1.
                1 if matches!(args[0], Q::Num(_)) => args.push(Q::Num(1.0)),
                2 => {}
                _ => return None,
            }
            same_type_op(args, |v| Some(round_to(mode, v[0], v[1])), |v| Some(CalcNode::Round(mode, two(v)?)))
        }
        "mod" | "rem" => {
            let args = math_args_env(values, ctx, size_env)?;
            if args.len() != 2 {
                return None;
            }
            let m = name == "mod";
            same_type_op(args, |v| Some(modulo(m, v[0], v[1])), |v| Some(CalcNode::Mod(m, two(v)?)))
        }
        "abs" => {
            let args = math_args_env(values, ctx, size_env)?;
            if args.len() != 1 {
                return None;
            }
            same_type_op(args, |v| Some(v[0].abs()), |mut v| Some(CalcNode::Abs(Box::new(v.pop()?))))
        }
        "hypot" => same_type_op(
            math_args_env(values, ctx, size_env)?,
            |v| Some(v.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>().sqrt() as f32),
            |v| Some(CalcNode::Hypot(v)),
        ),
        "sign" => {
            let mut args = math_args_env(values, ctx, size_env)?;
            if args.len() != 1 {
                return None;
            }
            let v = match args.pop()? {
                Q::Num(n) | Q::Angle(n) | Q::Time(n) | Q::Res(n) | Q::Freq(n) => n,
                // Only known while parsing when no percentage or unresolved `size` is involved.
                Q::Len(CalcNode::Lin(l)) if !l.has_pct => l.px,
                Q::Len(_) => return None,
            };
            Some(Q::Num(if v == 0.0 || v.is_nan() { v } else { v.signum() }))
        }
        "sibling-index" => {
            if !non_ws(values).is_empty() {
                return None;
            }
            let (idx, _) = SIBLING_POS.with(|c| c.get());
            (idx > 0).then(|| Q::Num(idx as f32))
        }
        "sibling-count" => {
            if !non_ws(values).is_empty() {
                return None;
            }
            let (_, cnt) = SIBLING_POS.with(|c| c.get());
            (cnt > 0).then(|| Q::Num(cnt as f32))
        }
        "sin" | "cos" | "tan" => {
            let args = math_args_env(values, ctx, size_env)?;
            match args.as_slice() {
                [Q::Num(n)] => {
                    let rad = *n as f64;
                    Some(Q::Num(match name {
                        "sin" => rad.sin() as f32,
                        "cos" => rad.cos() as f32,
                        _ => rad.tan() as f32,
                    }))
                }
                [Q::Angle(d)] => {
                    if !d.is_finite() {
                        return Some(Q::Num(f32::NAN));
                    }
                    let rem = (*d as f64).rem_euclid(360.0);
                    let res = match name {
                        "sin" => {
                            if rem == 0.0 {
                                0.0_f32.copysign(*d)
                            } else if rem == 90.0 {
                                1.0
                            } else if rem == 180.0 {
                                0.0
                            } else if rem == 270.0 {
                                -1.0
                            } else {
                                (*d as f64).to_radians().sin() as f32
                            }
                        }
                        "cos" => {
                            if rem == 0.0 {
                                1.0
                            } else if rem == 90.0 || rem == 270.0 {
                                0.0
                            } else if rem == 180.0 {
                                -1.0
                            } else {
                                (*d as f64).to_radians().cos() as f32
                            }
                        }
                        _ => {
                            if rem == 0.0 {
                                0.0_f32.copysign(*d)
                            } else if rem == 90.0 {
                                f32::INFINITY
                            } else if rem == 180.0 {
                                0.0
                            } else if rem == 270.0 {
                                f32::NEG_INFINITY
                            } else {
                                (*d as f64).to_radians().tan() as f32
                            }
                        }
                    };
                    Some(Q::Num(res))
                }
                _ => None,
            }
        }
        "asin" | "acos" | "atan" => {
            let args = math_args_env(values, ctx, size_env)?;
            let [Q::Num(n)] = args.as_slice() else { return None };
            let rad = match name {
                "asin" => (*n as f64).asin(),
                "acos" => (*n as f64).acos(),
                _ => (*n as f64).atan(),
            };
            Some(Q::Angle(rad.to_degrees() as f32))
        }
        "atan2" => {
            let args = math_args_env(values, ctx, size_env)?;
            let (y, x) = match same_type(args)? {
                Same::Num(v) | Same::Angle(v) | Same::Time(v) | Same::Res(v) | Same::Freq(v) if v.len() == 2 => (v[0], v[1]),
                Same::Len(v) if v.len() == 2 && !v.iter().any(|n| n.has_percentage() || n.has_size_keyword()) => (v[0].resolve(0.0), v[1].resolve(0.0)),
                _ => return None,
            };
            Some(Q::Angle((y as f64).atan2(x as f64).to_degrees() as f32))
        }
        "pow" => {
            let args = math_args_env(values, ctx, size_env)?;
            if args.len() != 2 {
                return None;
            }
            Some(Q::Num((num(&args[0])? as f64).powf(num(&args[1])? as f64) as f32))
        }
        "sqrt" | "exp" => {
            let args = math_args_env(values, ctx, size_env)?;
            if args.len() != 1 {
                return None;
            }
            let n = num(&args[0])? as f64;
            Some(Q::Num(if name == "sqrt" { n.sqrt() as f32 } else { n.exp() as f32 }))
        }
        "log" => {
            let args = math_args_env(values, ctx, size_env)?;
            let n = num(args.first()?)? as f64;
            match args.len() {
                1 => Some(Q::Num(n.ln() as f32)),
                2 => Some(Q::Num((n.ln() / (num(&args[1])? as f64).ln()) as f32)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn calc_product_env(items: &[&CV], i: &mut usize, ctx: &Ctx, size_env: Option<&CalcNode>) -> Option<Q> {
    let mut acc = calc_unit_env(items.get(*i)?, ctx, size_env)?;
    *i += 1;
    while let Some(CV::Token(Token::Delim(op @ ('*' | '/')))) = items.get(*i) {
        *i += 1;
        let rhs = calc_unit_env(items.get(*i)?, ctx, size_env)?;
        *i += 1;
        let mul = *op == '*';
        acc = match (acc, rhs) {
            (Q::Num(a), Q::Num(b)) => Q::Num(if mul { a * b } else { a / b }),
            (Q::Len(l), Q::Num(n)) => len(CalcNode::Scale(Box::new(l), if mul { n } else { 1.0 / n })),
            (Q::Num(n), Q::Len(l)) if mul => len(CalcNode::Scale(Box::new(l), n)),
            (Q::Angle(a), Q::Num(n)) => Q::Angle(if mul { a * n } else { a / n }),
            (Q::Num(n), Q::Angle(a)) if mul => Q::Angle(a * n),
            (Q::Angle(a), Q::Angle(b)) if !mul => Q::Num(a / b),
            (Q::Time(a), Q::Num(n)) => Q::Time(if mul { a * n } else { a / n }),
            (Q::Num(n), Q::Time(a)) if mul => Q::Time(a * n),
            (Q::Time(a), Q::Time(b)) if !mul => Q::Num(a / b),
            (Q::Res(a), Q::Num(n)) => Q::Res(if mul { a * n } else { a / n }),
            (Q::Num(n), Q::Res(a)) if mul => Q::Res(a * n),
            (Q::Res(a), Q::Res(b)) if !mul => Q::Num(a / b),
            (Q::Freq(a), Q::Num(n)) => Q::Freq(if mul { a * n } else { a / n }),
            (Q::Num(n), Q::Freq(a)) if mul => Q::Freq(a * n),
            (Q::Freq(a), Q::Freq(b)) if !mul => Q::Num(a / b),
            // Typed division of lengths gives a number, e.g. calc(100vw / 1px).
            (Q::Len(a), Q::Len(b)) if !mul && !a.has_percentage() && !b.has_percentage() && !a.has_size_keyword() && !b.has_size_keyword() => {
                Q::Num(a.resolve(0.0) / b.resolve(0.0))
            }
            (Q::Len(CalcNode::Lin(a)), Q::Len(CalcNode::Lin(b))) if !mul && a.px == 0.0 && b.px == 0.0 && a.has_pct && b.has_pct => {
                Q::Num(a.pct / b.pct)
            }
            _ => return None,
        };
    }
    Some(acc)
}

fn calc_sum_env(values: &[CV], ctx: &Ctx, size_env: Option<&CalcNode>) -> Option<Q> {
    let items = non_ws(values);
    let mut i = 0;
    let mut acc = calc_product_env(&items, &mut i, ctx, size_env)?;
    while let Some(CV::Token(Token::Delim(op @ ('+' | '-')))) = items.get(i) {
        i += 1;
        let rhs = calc_product_env(&items, &mut i, ctx, size_env)?;
        let sign = if *op == '+' { 1.0 } else { -1.0 };
        acc = match (acc, rhs) {
            (Q::Num(a), Q::Num(b)) => Q::Num(a + sign * b),
            (Q::Angle(a), Q::Angle(b)) => Q::Angle(a + sign * b),
            (Q::Time(a), Q::Time(b)) => Q::Time(a + sign * b),
            (Q::Res(a), Q::Res(b)) => Q::Res(a + sign * b),
            (Q::Freq(a), Q::Freq(b)) => Q::Freq(a + sign * b),
            (Q::Len(a), Q::Len(b)) => len(CalcNode::Sum(vec![a, CalcNode::Scale(Box::new(b), sign).simplify()])),
            _ => return None,
        };
    }
    if i != items.len() {
        return None;
    }
    Some(acc)
}

/// Parse `calc-size(<calc-size-basis>, <calc-sum>)` (CSS Values 5 §10.10).
fn parse_calc_size(values: &[CV], ctx: &Ctx) -> Option<CalcNode> {
    let parts: Vec<&[CV]> = values.split(|v| *v == CV::Token(Token::Comma)).collect();
    if parts.len() != 2 {
        return None;
    }
    let basis_cv = single(parts[0])?;
    enum Basis {
        Any,
        Intrinsic(CalcSizeBasis),
        Concrete(CalcNode),
        NestedIntrinsic(CalcSizeBasis, CalcNode),
    }
    let basis = match basis_cv {
        CV::Token(Token::Ident(w)) => match w.to_ascii_lowercase().as_str() {
            "any" => Basis::Any,
            "auto" => Basis::Intrinsic(CalcSizeBasis::Auto),
            "min-content" => Basis::Intrinsic(CalcSizeBasis::MinContent),
            "max-content" => Basis::Intrinsic(CalcSizeBasis::MaxContent),
            "fit-content" => Basis::Intrinsic(CalcSizeBasis::FitContent),
            "stretch" | "-webkit-fill-available" => Basis::Intrinsic(CalcSizeBasis::Stretch),
            "content" => Basis::Intrinsic(CalcSizeBasis::Content),
            _ => return None,
        },
        CV::Function { name, values: inner } if name.eq_ignore_ascii_case("calc-size") => {
            match parse_calc_size(inner, ctx)? {
                CalcNode::CalcSize(b, expr) => Basis::NestedIntrinsic(b, *expr),
                other => Basis::Concrete(other),
            }
        }
        // Bare `0` is NOT a valid <calc-size-basis> (must be a dimension/percentage/math fn).
        CV::Token(Token::Number(..)) => return None,
        other => match calc_unit(other, ctx)? {
            Q::Len(node) => Basis::Concrete(node),
            _ => return None,
        },
    };
    let size_env_node: Option<CalcNode> = match &basis {
        Basis::Any => None,
        Basis::Intrinsic(_) => Some(CalcNode::SizeKeyword),
        Basis::Concrete(node) => Some(node.clone()),
        Basis::NestedIntrinsic(_, expr) => Some(expr.clone()),
    };
    let expr = match calc_sum_env(parts[1], ctx, size_env_node.as_ref())? {
        Q::Len(node) => node.simplify(),
        _ => return None,
    };
    match basis {
        Basis::Intrinsic(b) | Basis::NestedIntrinsic(b, _) if expr.has_size_keyword() || expr.has_percentage() => {
            Some(CalcNode::CalcSize(b, Box::new(expr)))
        }
        Basis::Any | Basis::Concrete(_) if expr.has_percentage() => {
            Some(CalcNode::CalcSize(CalcSizeBasis::Any, Box::new(expr)))
        }
        _ => Some(expr),
    }
}

/// A `<length-percentage>`.
pub fn parse_length(values: &[CV], ctx: &Ctx) -> Option<Length> {
    let v = single(values)?;
    if let CV::Function { name, values: args } = v {
        if name.eq_ignore_ascii_case("calc-size") {
            let node = parse_calc_size(args, ctx)?;
            return Some(match node {
                CalcNode::Lin(l) => {
                    if l.px.is_nan() || l.pct.is_nan() {
                        Length::ZERO
                    } else if l.px.is_infinite() || l.pct.is_infinite() {
                        if l.px.is_infinite() && l.pct.is_infinite() && l.px.is_sign_positive() != l.pct.is_sign_positive() {
                            Length::ZERO
                        } else {
                            let inf = if l.px.is_infinite() { l.px } else { l.pct };
                            Length::px(clamp_non_finite_px(inf))
                        }
                    } else {
                        Length::Lin(l)
                    }
                }
                other => Length::Calc(Box::new(other)),
            });
        }
    }
    match calc_unit(v, ctx)? {
        Q::Len(CalcNode::Lin(l)) if l.px.is_nan() || l.pct.is_nan() => Some(Length::ZERO),
        Q::Len(CalcNode::Lin(l)) if l.px.is_infinite() && l.pct.is_infinite() => {
            if l.px.is_sign_positive() == l.pct.is_sign_positive() {
                Some(Length::px(clamp_non_finite_px(l.px)))
            } else {
                Some(Length::ZERO)
            }
        }
        Q::Len(CalcNode::Lin(l)) if l.px.is_infinite() => Some(Length::px(clamp_non_finite_px(l.px))),
        Q::Len(CalcNode::Lin(l)) if l.pct.is_infinite() => Some(Length::px(clamp_non_finite_px(l.pct))),
        Q::Len(CalcNode::Lin(l)) => Some(Length::Lin(l)),
        Q::Len(node) => Some(Length::Calc(Box::new(node))),
        Q::Num(n) if n == 0.0 && matches!(v, CV::Token(_)) => Some(Length::ZERO),
        _ => None,
    }
}

pub fn parse_number(values: &[CV], ctx: &Ctx) -> Option<f32> {
    match calc_unit(single(values)?, ctx)? {
        Q::Num(n) => Some(if n.is_nan() { 0.0 } else { n }),
        _ => None,
    }
}

/// A plain number, percentage or angle (in degrees), math functions included.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scalar {
    Num(f32),
    Pct(f32),
    Deg(f32),
}

pub const NO_CTX: Ctx = Ctx { font_size: 16.0, root_font_size: 16.0, viewport_width: 0.0, viewport_height: 0.0, container_width: 0.0, container_height: 0.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };

pub fn scalar(v: &CV) -> Option<Scalar> {
    scalar_ctx(v, &NO_CTX)
}

pub fn scalar_ctx(v: &CV, ctx: &Ctx) -> Option<Scalar> {
    Some(match calc_unit(v, ctx)? {
        Q::Num(n) => Scalar::Num(n),
        Q::Angle(d) => Scalar::Deg(d),
        Q::Len(CalcNode::Lin(l)) if l.px == 0.0 && l.has_pct => Scalar::Pct(l.pct),
        Q::Len(_) | Q::Time(_) | Q::Res(_) | Q::Freq(_) => return None,
    })
}

/// Evaluate a constant or context-dependent CSS math function into `(value, canonical_unit)`.
pub fn fold_constant_ctx(v: &CV, ctx: &Ctx) -> Option<(f32, &'static str)> {
    Some(match calc_unit(v, ctx)? {
        Q::Num(n) => (n, ""),
        Q::Angle(d) => (d, "deg"),
        Q::Time(s) => (s, "s"),
        Q::Res(r) => (r, "dppx"),
        Q::Freq(h) => (h, "hz"),
        Q::Len(CalcNode::Lin(l)) if !l.has_pct => (l.px, "px"),
        Q::Len(CalcNode::Lin(l)) if l.has_pct && l.px == 0.0 => (l.pct, "%"),
        Q::Len(_) => return None,
    })
}

/// Evaluate a context-free CSS math function into `(value, canonical_unit)`.
pub fn fold_constant(v: &CV) -> Option<(f32, &'static str)> {
    fold_constant_ctx(v, &NO_CTX)
}

/// An `<angle>` in degrees, math functions included (`calc(90deg / 2)`),
/// or a bare `0`.
pub fn parse_angle(v: &CV) -> Option<f32> {
    parse_angle_in(v, &NO_CTX)
}

pub fn parse_angle_in(v: &CV, ctx: &Ctx) -> Option<f32> {
    match calc_unit(v, ctx)? {
        Q::Angle(d) => Some(if d.is_finite() { d } else { 0.0 }),
        Q::Num(n) if n == 0.0 && matches!(v, CV::Token(_)) => Some(0.0),
        _ => None,
    }
}

// ----- Colours ------------------------------------------------------------------------------

pub fn parse_color(values: &[CV]) -> Option<ColorValue> {
    parse_color_scheme(values, false)
}

pub fn parse_color_scheme(values: &[CV], dark: bool) -> Option<ColorValue> {
    let v = single(values)?;
    match v {
        CV::Token(Token::Ident(name)) => {
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "currentcolor" => Some(ColorValue::CurrentColor),
                "transparent" => Some(ColorValue::Color(Color::TRANSPARENT)),
                _ => named_color_for_scheme(&name, dark).map(ColorValue::Color),
            }
        }
        CV::Token(Token::Hash(hex, _)) => parse_hex(hex).map(ColorValue::Color),
        CV::Function { name, values } => match name.to_ascii_lowercase().as_str() {
            "light-dark" => {
                let mut parts = values.split(|v| *v == CV::Token(Token::Comma));
                let first = parts.next()?;
                let second = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                let a = parse_color_scheme(first, dark)?;
                let b = parse_color_scheme(second, dark)?;
                Some(if dark { b } else { a })
            }
            "color-mix" | "contrast-color" | "alpha" | "color-layers" => {
                let cctx = crate::color::ColorCtx { ctx: &NO_CTX, current: crate::color::Rich::from_color(Color::BLACK), dark, accent: None };
                crate::color::parse_rich_ctx(v, &cctx).map(|r| ColorValue::Color(r.to_color()))
            }
            _ => {
                let cctx = crate::color::ColorCtx { ctx: &NO_CTX, current: crate::color::Rich::from_color(Color::BLACK), dark, accent: None };
                crate::color::parse_rich_ctx(v, &cctx).map(|r| ColorValue::Color(r.to_color()))
            }
        },
        _ => None,
    }
}

/// Whether a colour function refers to `currentcolor` (a relative colour,
/// `color-mix()`, `contrast-color()`): its value is then that of the
/// element's own `color` (CSS Color 5 §4.1, "resolving").
pub fn mentions_currentcolor(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(i)) => i.eq_ignore_ascii_case("currentcolor"),
        CV::Function { values, .. } | CV::Block { values, .. } => values.iter().any(mentions_currentcolor),
        _ => false,
    }
}

pub fn mentions_accentcolor(v: &CV) -> bool {
    match v {
        CV::Token(Token::Ident(i)) => i.eq_ignore_ascii_case("accentcolor") || i.eq_ignore_ascii_case("accentcolortext"),
        CV::Function { values, .. } | CV::Block { values, .. } => values.iter().any(mentions_accentcolor),
        _ => false,
    }
}

/// A colour, with `current` for `currentcolor`, wherever it appears.
pub fn color_with_current(values: &[CV], current: Color) -> Option<Color> {
    let v = single(values)?;
    if matches!(v, CV::Function { .. }) && mentions_currentcolor(v) {
        return crate::color::parse_rich(v, current).map(crate::color::Rich::to_color);
    }
    match parse_color(values)? {
        ColorValue::Color(c) => Some(c),
        ColorValue::CurrentColor => Some(current),
    }
}

pub fn is_color(values: &[CV]) -> bool {
    parse_color(values).is_some()
}

pub fn parse_hex(hex: &str) -> Option<Color> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let d = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).ok().map(|v| v * 17);
    let dd = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some(match hex.len() {
        3 => Color::rgb(d(0)?, d(1)?, d(2)?),
        4 => Color { r: d(0)?, g: d(1)?, b: d(2)?, a: d(3)? },
        6 => Color::rgb(dd(0)?, dd(2)?, dd(4)?),
        8 => Color { r: dd(0)?, g: dd(2)?, b: dd(4)?, a: dd(6)? },
        _ => return None,
    })
}

pub fn named_color(name: &str) -> Option<Color> {
    named_color_for_scheme(name, false)
}

pub fn named_color_for_scheme(name: &str, dark: bool) -> Option<Color> {
    if dark {
        // Dark-mode system colours (CSS Color 4 §6.2), distinct from light mode.
        const DARK_SYSTEM: &[(&str, u32)] = &[
            ("canvas", 0x121212), ("canvastext", 0xffffff), ("linktext", 0x9e9eff), ("buttonface", 0x6b6b6b),
            ("buttontext", 0xffffff), ("buttonborder", 0x858585), ("graytext", 0xa0a0a0), ("field", 0x3b3b3b),
            ("fieldtext", 0xffffff), ("highlight", 0x0060df), ("highlighttext", 0xffffff), ("visitedtext", 0xd0adf0),
            ("activetext", 0xff6666), ("mark", 0xffff00), ("marktext", 0x000000), ("selecteditem", 0x0060df),
            ("selecteditemtext", 0xffffff), ("accentcolor", 0x0060df), ("accentcolortext", 0xffffff),
            // Deprecated system colours mapped to their CSS Color 4 §6.2.1 dark equivalents.
            ("activeborder", 0x858585), ("activecaption", 0x121212), ("appworkspace", 0x121212), ("background", 0x121212),
            ("buttonhighlight", 0x6b6b6b), ("buttonshadow", 0x6b6b6b), ("captiontext", 0xffffff), ("inactiveborder", 0x858585),
            ("inactivecaption", 0x121212), ("inactivecaptiontext", 0xa0a0a0), ("infobackground", 0x121212), ("infotext", 0xffffff),
            ("menu", 0x121212), ("menutext", 0xffffff), ("scrollbar", 0x121212), ("threeddarkshadow", 0x858585),
            ("threedface", 0x6b6b6b), ("threedhighlight", 0x858585), ("threedlightshadow", 0x858585), ("threedshadow", 0x858585),
            ("window", 0x121212), ("windowframe", 0x858585), ("windowtext", 0xffffff),
        ];
        if let Some(&(_, v)) = DARK_SYSTEM.iter().find(|(n, _)| *n == name) {
            return Some(Color::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8));
        }
    }
    const NAMED: &[(&str, u32)] = &[
        ("aliceblue", 0xf0f8ff), ("antiquewhite", 0xfaebd7), ("aqua", 0x00ffff), ("aquamarine", 0x7fffd4),
        ("azure", 0xf0ffff), ("beige", 0xf5f5dc), ("bisque", 0xffe4c4), ("black", 0x000000),
        ("blanchedalmond", 0xffebcd), ("blue", 0x0000ff), ("blueviolet", 0x8a2be2), ("brown", 0xa52a2a),
        ("burlywood", 0xdeb887), ("cadetblue", 0x5f9ea0), ("chartreuse", 0x7fff00), ("chocolate", 0xd2691e),
        ("coral", 0xff7f50), ("cornflowerblue", 0x6495ed), ("cornsilk", 0xfff8dc), ("crimson", 0xdc143c),
        ("cyan", 0x00ffff), ("darkblue", 0x00008b), ("darkcyan", 0x008b8b), ("darkgoldenrod", 0xb8860b),
        ("darkgray", 0xa9a9a9), ("darkgreen", 0x006400), ("darkgrey", 0xa9a9a9), ("darkkhaki", 0xbdb76b),
        ("darkmagenta", 0x8b008b), ("darkolivegreen", 0x556b2f), ("darkorange", 0xff8c00), ("darkorchid", 0x9932cc),
        ("darkred", 0x8b0000), ("darksalmon", 0xe9967a), ("darkseagreen", 0x8fbc8f), ("darkslateblue", 0x483d8b),
        ("darkslategray", 0x2f4f4f), ("darkslategrey", 0x2f4f4f), ("darkturquoise", 0x00ced1),
        ("darkviolet", 0x9400d3), ("deeppink", 0xff1493), ("deepskyblue", 0x00bfff), ("dimgray", 0x696969),
        ("dimgrey", 0x696969), ("dodgerblue", 0x1e90ff), ("firebrick", 0xb22222), ("floralwhite", 0xfffaf0),
        ("forestgreen", 0x228b22), ("fuchsia", 0xff00ff), ("gainsboro", 0xdcdcdc), ("ghostwhite", 0xf8f8ff),
        ("gold", 0xffd700), ("goldenrod", 0xdaa520), ("gray", 0x808080), ("green", 0x008000),
        ("greenyellow", 0xadff2f), ("grey", 0x808080), ("honeydew", 0xf0fff0), ("hotpink", 0xff69b4),
        ("indianred", 0xcd5c5c), ("indigo", 0x4b0082), ("ivory", 0xfffff0), ("khaki", 0xf0e68c),
        ("lavender", 0xe6e6fa), ("lavenderblush", 0xfff0f5), ("lawngreen", 0x7cfc00), ("lemonchiffon", 0xfffacd),
        ("lightblue", 0xadd8e6), ("lightcoral", 0xf08080), ("lightcyan", 0xe0ffff), ("lightgoldenrodyellow", 0xfafad2),
        ("lightgray", 0xd3d3d3), ("lightgreen", 0x90ee90), ("lightgrey", 0xd3d3d3), ("lightpink", 0xffb6c1),
        ("lightsalmon", 0xffa07a), ("lightseagreen", 0x20b2aa), ("lightskyblue", 0x87cefa),
        ("lightslategray", 0x778899), ("lightslategrey", 0x778899), ("lightsteelblue", 0xb0c4de),
        ("lightyellow", 0xffffe0), ("lime", 0x00ff00), ("limegreen", 0x32cd32), ("linen", 0xfaf0e6),
        ("magenta", 0xff00ff), ("maroon", 0x800000), ("mediumaquamarine", 0x66cdaa), ("mediumblue", 0x0000cd),
        ("mediumorchid", 0xba55d3), ("mediumpurple", 0x9370db), ("mediumseagreen", 0x3cb371),
        ("mediumslateblue", 0x7b68ee), ("mediumspringgreen", 0x00fa9a), ("mediumturquoise", 0x48d1cc),
        ("mediumvioletred", 0xc71585), ("midnightblue", 0x191970), ("mintcream", 0xf5fffa), ("mistyrose", 0xffe4e1),
        ("moccasin", 0xffe4b5), ("navajowhite", 0xffdead), ("navy", 0x000080), ("oldlace", 0xfdf5e6),
        ("olive", 0x808000), ("olivedrab", 0x6b8e23), ("orange", 0xffa500), ("orangered", 0xff4500),
        ("orchid", 0xda70d6), ("palegoldenrod", 0xeee8aa), ("palegreen", 0x98fb98), ("paleturquoise", 0xafeeee),
        ("palevioletred", 0xdb7093), ("papayawhip", 0xffefd5), ("peachpuff", 0xffdab9), ("peru", 0xcd853f),
        ("pink", 0xffc0cb), ("plum", 0xdda0dd), ("powderblue", 0xb0e0e6), ("purple", 0x800080),
        ("rebeccapurple", 0x663399), ("red", 0xff0000), ("rosybrown", 0xbc8f8f), ("royalblue", 0x4169e1),
        ("saddlebrown", 0x8b4513), ("salmon", 0xfa8072), ("sandybrown", 0xf4a460), ("seagreen", 0x2e8b57),
        ("seashell", 0xfff5ee), ("sienna", 0xa0522d), ("silver", 0xc0c0c0), ("skyblue", 0x87ceeb),
        ("slateblue", 0x6a5acd), ("slategray", 0x708090), ("slategrey", 0x708090), ("snow", 0xfffafa),
        ("springgreen", 0x00ff7f), ("steelblue", 0x4682b4), ("tan", 0xd2b48c), ("teal", 0x008080),
        ("thistle", 0xd8bfd8), ("tomato", 0xff6347), ("turquoise", 0x40e0d0), ("violet", 0xee82ee),
        ("wheat", 0xf5deb3), ("white", 0xffffff), ("whitesmoke", 0xf5f5f5), ("yellow", 0xffff00),
        ("yellowgreen", 0x9acd32),
        // System colours (CSS Color 4 §6.2).
        ("canvas", 0xffffff), ("canvastext", 0x000000), ("linktext", 0x0000ee), ("buttonface", 0xefefef),
        ("buttontext", 0x000000), ("buttonborder", 0x767676), ("graytext", 0x808080), ("field", 0xffffff),
        ("fieldtext", 0x000000), ("highlight", 0x3399ff), ("highlighttext", 0xffffff), ("visitedtext", 0x551a8b),
        ("activetext", 0xee0000), ("mark", 0xffff00), ("marktext", 0x000000), ("selecteditem", 0x3399ff),
        ("selecteditemtext", 0xffffff), ("accentcolor", 0x0060df), ("accentcolortext", 0xffffff),
        // Deprecated ones, as the colours they stand for.
        ("activeborder", 0x767676), ("activecaption", 0xffffff), ("appworkspace", 0xffffff), ("background", 0xffffff),
        ("buttonhighlight", 0xefefef), ("buttonshadow", 0xefefef), ("captiontext", 0x000000), ("inactiveborder", 0x767676),
        ("inactivecaption", 0xffffff), ("inactivecaptiontext", 0x808080), ("infobackground", 0xffffff), ("infotext", 0x000000),
        ("menu", 0xffffff), ("menutext", 0x000000), ("scrollbar", 0xffffff), ("threeddarkshadow", 0x767676),
        ("threedface", 0xefefef), ("threedhighlight", 0x767676), ("threedlightshadow", 0x767676), ("threedshadow", 0x767676),
        ("window", 0xffffff), ("windowframe", 0x767676), ("windowtext", 0x000000),
    ];
    NAMED.iter().find(|(n, _)| *n == name).map(|&(_, v)| Color::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

// ----- var() --------------------------------------------------------------------------------

pub fn contains_var(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values } => name == "var" || name == "env" || contains_var(values),
        CV::Block { values, .. } => contains_var(values),
        _ => false,
    })
}

pub fn contains_var_or_attr(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values } => {
            name.eq_ignore_ascii_case("var")
                || name.eq_ignore_ascii_case("env")
                || name.eq_ignore_ascii_case("attr")
                || contains_var_or_attr(values)
        }
        CV::Block { values, .. } => contains_var_or_attr(values),
        _ => false,
    })
}

/// A fast hasher for short keys like property names (the FxHash mix):
/// these maps are filled and searched for every element.
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(K);
        }
    }
    fn write_u8(&mut self, i: u8) {
        self.write_u64(i as u64);
    }
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type FastMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FastHasher>>;

fn empty_custom_own() -> std::sync::Arc<FastMap<String, (Vec<CV>, usize, bool)>> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<FastMap<String, (Vec<CV>, usize, bool)>>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::new(FastMap::default())))
}

/// Custom properties (`--name`): an element's own declarations on top of
/// what it inherits. Sharing the parent's set (and own map via `Arc`) instead
/// of copying it keeps pages that declare hundreds of variables fast, and makes
/// reparenting chains during shallow custom-property propagation O(1) per layer.
#[derive(Debug)]
pub struct CustomProps {
    /// Values by name, with an id for the declaration that set them and whether
    /// the value is `attr()`-tainted (CSS Values 5 §7.2.2).
    own: std::sync::Arc<FastMap<String, (Vec<CV>, usize, bool)>>,
    parent: Option<std::sync::Arc<CustomProps>>,
    depth: u32,
}

impl Default for CustomProps {
    fn default() -> Self {
        CustomProps { own: empty_custom_own(), parent: None, depth: 0 }
    }
}

/// The same set: the same values set at each level of the chain. (Two
/// sets that hold the same values another way count as different; that
/// only makes a restyle go deeper than it must.)
impl PartialEq for CustomProps {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
            || (self.depth == other.depth
                && (std::sync::Arc::ptr_eq(&self.own, &other.own) || *self.own == *other.own)
                && match (&self.parent, &other.parent) {
                    (None, None) => true,
                    (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b) || **a == **b,
                    _ => false,
                })
    }
}

impl CustomProps {
    pub fn new(own: HashMap<String, Vec<CV>>) -> CustomProps {
        if own.is_empty() {
            return CustomProps::default();
        }
        CustomProps { own: std::sync::Arc::new(own.into_iter().map(|(k, v)| (k, (v, 0, false))).collect()), parent: None, depth: 0 }
    }

    /// An empty set that inherits from `parent`, for adding declarations to.
    pub fn child_of(parent: &std::sync::Arc<CustomProps>) -> CustomProps {
        CustomProps { own: empty_custom_own(), parent: Some(parent.clone()), depth: parent.depth + 1 }
    }

    fn entry(&self, name: &str) -> Option<&(Vec<CV>, usize, bool)> {
        let mut at = Some(self);
        while let Some(c) = at {
            if let Some(v) = c.own.get(name) {
                return Some(v);
            }
            at = c.parent.as_deref();
        }
        None
    }

    pub fn get(&self, name: &str) -> Option<&Vec<CV>> {
        self.entry(name).map(|e| &e.0)
    }

    /// Whether `name` is `attr()`-tainted (CSS Values 5 §7.2.2).
    pub fn is_tainted(&self, name: &str) -> bool {
        self.entry(name).is_some_and(|e| e.2)
    }

    /// The id of the declaration that set `name`, as given to `insert`.
    pub fn source(&self, name: &str) -> Option<usize> {
        self.entry(name).map(|e| e.1)
    }

    /// Whether this level (not an ancestor) sets `name`.
    pub fn sets_here(&self, name: &str) -> bool {
        self.own.contains_key(name)
    }

    pub fn insert(&mut self, name: String, value: Vec<CV>, source: usize) {
        std::sync::Arc::make_mut(&mut self.own).insert(name, (value, source, false));
    }

    pub fn insert_tainted(&mut self, name: String, value: Vec<CV>, source: usize, tainted: bool) {
        std::sync::Arc::make_mut(&mut self.own).insert(name, (value, source, tainted));
    }

    pub fn is_empty_here(&self) -> bool {
        self.own.is_empty()
    }

    /// Names of every custom property visible on this element whose resolved
    /// value is non-empty (not the guaranteed-invalid value).
    pub fn names(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut at = Some(self);
        while let Some(c) = at {
            for (k, (v, _, _)) in c.own.iter() {
                if seen.insert(k.as_str()) && !v.is_empty() {
                    out.push(k.clone());
                }
            }
            at = c.parent.as_deref();
        }
        out.sort();
        out
    }

    /// Bound the chain: past some depth, copy everything into one level.
    pub fn finish(self) -> CustomProps {
        if self.depth <= 64 {
            return self;
        }
        let mut all: FastMap<String, (Vec<CV>, usize, bool)> = FastMap::default();
        let mut at = self.parent.as_deref();
        let mut levels = Vec::new();
        while let Some(c) = at {
            levels.push(c);
            at = c.parent.as_deref();
        }
        for c in levels.into_iter().rev() {
            for (k, v) in c.own.iter() {
                all.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in self.own.iter() {
            all.insert(k.clone(), v.clone());
        }
        CustomProps { own: std::sync::Arc::new(all), parent: None, depth: 0 }
    }

    /// Return the names of all custom properties whose effective value or
    /// `attr()`-taint flag differs between `old` and `self`.
    pub fn changed_names_since(&self, old: &Self) -> Vec<String> {
        if std::ptr::eq(self, old) {
            return Vec::new();
        }
        let same_entry = |a: Option<&(Vec<CV>, usize, bool)>, b: Option<&(Vec<CV>, usize, bool)>| match (a, b) {
            (Some((va, _, ta)), Some((vb, _, tb))) => va == vb && ta == tb,
            (None, None) => true,
            _ => false,
        };
        let mut out = Vec::new();
        // Fast path 1: `self` is a direct child of `old` (added own declarations).
        if self.parent.as_deref().is_some_and(|p| std::ptr::eq(p, old)) {
            for (k, v) in self.own.iter() {
                if !same_entry(old.entry(k), Some(v)) {
                    out.push(k.clone());
                }
            }
            return out;
        }
        // Fast path 2: `old` is a direct child of `self` (removed all own declarations).
        if old.parent.as_deref().is_some_and(|p| std::ptr::eq(p, self)) {
            for (k, v) in old.own.iter() {
                if !same_entry(Some(v), self.entry(k)) {
                    out.push(k.clone());
                }
            }
            return out;
        }
        // Fast path 3: `self` and `old` share the exact same parent pointer.
        let same_parent = match (&self.parent, &old.parent) {
            (None, None) => true,
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => false,
        };
        if same_parent {
            if std::sync::Arc::ptr_eq(&self.own, &old.own) {
                return out;
            }
            for (k, v) in self.own.iter() {
                match old.own.get(k) {
                    Some(ov) => {
                        if v.0 != ov.0 || v.2 != ov.2 {
                            out.push(k.clone());
                        }
                    }
                    None => {
                        if !same_entry(old.entry(k), Some(v)) {
                            out.push(k.clone());
                        }
                    }
                }
            }
            for (k, ov) in old.own.iter() {
                if !self.own.contains_key(k) && !same_entry(Some(ov), self.entry(k)) {
                    out.push(k.clone());
                }
            }
            return out;
        }
        // General path: walk both chains and diff all touched names.
        let mut seen: std::collections::HashSet<&str, std::hash::BuildHasherDefault<FastHasher>> = Default::default();
        let mut at = Some(self);
        while let Some(c) = at {
            if std::ptr::eq(c, old) {
                break;
            }
            for k in c.own.keys() {
                if seen.insert(k.as_str()) && !same_entry(old.entry(k), self.entry(k)) {
                    out.push(k.clone());
                }
            }
            at = c.parent.as_deref();
        }
        let mut at = Some(old);
        while let Some(c) = at {
            if std::ptr::eq(c, self) {
                break;
            }
            for k in c.own.keys() {
                if seen.insert(k.as_str()) && !same_entry(old.entry(k), self.entry(k)) {
                    out.push(k.clone());
                }
            }
            at = c.parent.as_deref();
        }
        out
    }

    /// Reparent `cur` onto an already-reparented ancestor present in `cache`
    /// (keyed by `Arc::as_ptr` of the old `CustomProps`, storing `(old_keepalive, new)`).
    /// Falls back to a cached value-equality match against `old_root` when an
    /// earlier shallow restyle recreated an equal-by-value `Arc<CustomProps>`,
    /// and returns `None` only if `cur`'s chain does not reach `old_root`
    /// (for example when `finish()` flattened a chain at depth > 64).
    pub fn reparent_cached(
        cur: &std::sync::Arc<CustomProps>,
        old_root: &std::sync::Arc<CustomProps>,
        new_root: &std::sync::Arc<CustomProps>,
        cache: &mut FastMap<usize, (std::sync::Arc<CustomProps>, std::sync::Arc<CustomProps>)>,
    ) -> Option<std::sync::Arc<CustomProps>> {
        let cur_ptr = std::sync::Arc::as_ptr(cur) as usize;
        if let Some((_, mapped)) = cache.get(&cur_ptr) {
            return Some(mapped.clone());
        }
        let mut chain: Vec<&std::sync::Arc<CustomProps>> = Vec::new();
        let mut at = cur;
        let mut found: Option<std::sync::Arc<CustomProps>> = None;
        loop {
            chain.push(at);
            let Some(parent) = at.parent.as_ref() else {
                break;
            };
            let p_ptr = std::sync::Arc::as_ptr(parent) as usize;
            if let Some((_, mapped)) = cache.get(&p_ptr) {
                found = Some(mapped.clone());
                break;
            }
            at = parent;
        }
        let mut acc = match found {
            Some(m) => m,
            None => {
                // Value-equality fallback: an earlier shallow restyle may have
                // kept an equal-by-value `Arc<CustomProps>` with a different pointer.
                let mut matched_idx = None;
                for (i, layer) in chain.iter().enumerate().rev() {
                    if layer.depth == old_root.depth && ***layer == **old_root {
                        matched_idx = Some(i);
                        break;
                    }
                }
                let idx = matched_idx?;
                let matched_layer = chain[idx];
                cache.insert(
                    std::sync::Arc::as_ptr(matched_layer) as usize,
                    (matched_layer.clone(), new_root.clone()),
                );
                chain.truncate(idx);
                new_root.clone()
            }
        };
        for layer in chain.into_iter().rev() {
            let depth = acc.depth + 1;
            let next = std::sync::Arc::new(
                CustomProps {
                    own: std::sync::Arc::clone(&layer.own),
                    parent: Some(acc),
                    depth,
                }
                .finish(),
            );
            cache.insert(std::sync::Arc::as_ptr(layer) as usize, (layer.clone(), next.clone()));
            acc = next;
        }
        Some(acc)
    }
}

/// Call `f` with every statically-named `var(--name, ...)` referenced in
/// `values` (borrowing directly from `values`, fallbacks included).
/// Returns `true` if any `var()` uses a dynamically computed name (such as
/// `var(attr(...))` or `var(var(...))`).
pub fn for_each_var_ref<'a>(values: &'a [CV], f: &mut dyn FnMut(&'a str)) -> bool {
    let mut dynamic = false;
    for v in values {
        match v {
            CV::Function { name, values: args } if name.eq_ignore_ascii_case("var") => {
                let mut parts = args.splitn(2, |a| *a == CV::Token(Token::Comma));
                let first_raw = parts.next().unwrap_or(&[]);
                let fallback = parts.next();
                let mut only: Option<&CV> = None;
                let mut count = 0usize;
                for x in first_raw {
                    if !x.is_whitespace() {
                        count += 1;
                        if count == 1 {
                            only = Some(x);
                        } else {
                            break;
                        }
                    }
                }
                let first_unwrapped = match only {
                    Some(CV::Block { open: '{', values: inner }) if count == 1 => inner.as_slice(),
                    _ => first_raw,
                };
                if contains_var_or_attr(first_unwrapped) {
                    dynamic = true;
                    let _ = for_each_var_ref(first_unwrapped, f);
                } else if let Some(var_name) = single(first_unwrapped).and_then(|x| x.ident()).filter(|n| n.starts_with("--") && n.len() > 2) {
                    f(var_name);
                }
                if let Some(fb) = fallback {
                    if for_each_var_ref(fb, f) {
                        dynamic = true;
                    }
                }
            }
            CV::Function { values, .. } | CV::Block { values, .. } => {
                if for_each_var_ref(values, f) {
                    dynamic = true;
                }
            }
            _ => {}
        }
    }
    dynamic
}

/// Call `f` with every name `var()` refers to in `values`, fallbacks too.
pub fn for_each_var(values: &[CV], f: &mut dyn FnMut(&str)) {
    for v in values {
        match v {
            CV::Function { name, values: args } if name == "var" => {
                for a in args {
                    if let Some(n) = a.ident().filter(|n| n.starts_with("--")) {
                        f(n);
                    }
                }
                for_each_var(args, f);
            }
            CV::Function { values, .. } | CV::Block { values, .. } => for_each_var(values, f),
            _ => {}
        }
    }
}

/// Whether `var()` in `values` names anything `here` says (fallbacks too).
pub fn refers_to(values: &[CV], here: &dyn Fn(&str) -> bool) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values: args } if name == "var" => {
            args.iter().any(|a| a.ident().is_some_and(|n| n.starts_with("--") && here(n))) || refers_to(args, here)
        }
        CV::Function { values, .. } | CV::Block { values, .. } => refers_to(values, here),
        _ => false,
    })
}

/// The value of an environment variable (`env(safe-area-inset-top)`): a
/// desktop window has no notch, on-screen keyboard or overlaid title bar,
/// so the insets are zero. Title bar area variables are not defined, so
/// their fallback applies.
fn env_value(name: &str) -> Option<CV> {
    let n = name.to_ascii_lowercase();
    let zero = ["safe-area-inset-", "safe-area-max-inset-", "keyboard-inset-"]
        .iter()
        .any(|p| n.strip_prefix(p).is_some_and(|side| matches!(side, "top" | "right" | "bottom" | "left" | "width" | "height")));
    zero.then(|| CV::Token(Token::Dimension(0.0, "px".into())))
}

/// Replace `var(--x, fallback)` (and `env()`) references. `None` means a
/// reference could not be resolved: the declaration is invalid at computed-value time.
/// The most component values a `var()` substitution may produce.
pub const MAX_SUBSTITUTED: usize = 1 << 16;

pub fn substitute_vars(values: &[CV], custom: &CustomProps, depth: u32) -> Option<Vec<CV>> {
    let mut state = crate::attr::SubState::default();
    let no_attr = |_: &str, _: bool| -> Option<&str> { None };
    match substitute_vars_and_attr_inner(values, custom, &no_attr, &mut state, depth) {
        crate::attr::AttrOutcome::Ok(v) => Some(v),
        _ => None,
    }
}

/// Replace `var()`, `env()`, and typed `attr()` references. Returns
/// `Some((tokens, url_tainted))` on success, or `None` if invalid at
/// computed-value time.
pub fn substitute_vars_and_attr<'a, L>(
    values: &[CV],
    custom: &CustomProps,
    lookup: &L,
    depth: u32,
) -> Option<(Vec<CV>, bool)>
where
    L: Fn(&str, bool) -> Option<&'a str>,
{
    let mut state = crate::attr::SubState::default();
    match substitute_vars_and_attr_inner(values, custom, lookup, &mut state, depth) {
        crate::attr::AttrOutcome::Ok(v) => Some((v, state.url_tainted)),
        _ => None,
    }
}

fn substitute_vars_and_attr_inner<'a, L>(
    values: &[CV],
    custom: &CustomProps,
    lookup: &L,
    state: &mut crate::attr::SubState,
    depth: u32,
) -> crate::attr::AttrOutcome
where
    L: Fn(&str, bool) -> Option<&'a str>,
{
    use crate::attr::{AttrOutcome, contains_url_value, eval_attr, is_url_function};
    if depth > 16 {
        return AttrOutcome::Failed;
    }
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        match v {
            CV::Function { name, values: args } if name.eq_ignore_ascii_case("attr") => {
                let res = eval_attr(
                    args,
                    lookup,
                    &mut |inner, st| substitute_vars_and_attr_inner(inner, custom, lookup, st, depth + 1),
                    state,
                );
                let mut resolved = match res {
                    AttrOutcome::Ok(v) => v,
                    other => return other,
                };
                slop_css::parser::trim_whitespace(&mut resolved);
                out.extend(resolved);
                if out.len() > MAX_SUBSTITUTED {
                    return AttrOutcome::Failed;
                }
            }
            CV::Function { name, values: args } if name == "var" || name == "env" => {
                let mut parts = args.splitn(2, |a| *a == CV::Token(Token::Comma));
                let first_raw = parts.next().unwrap_or(&[]);
                let fallback = parts.next();
                let first_unwrapped = {
                    let non_ws: Vec<&CV> = first_raw.iter().filter(|x| !x.is_whitespace()).collect();
                    if let [CV::Block { open: '{', values: inner }] = non_ws.as_slice() {
                        inner.as_slice()
                    } else {
                        first_raw
                    }
                };
                let first_sub = if name == "var" && contains_var_or_attr(first_unwrapped) {
                    match substitute_vars_and_attr_inner(first_unwrapped, custom, lookup, state, depth + 1) {
                        AttrOutcome::Ok(v) => Some(v),
                        AttrOutcome::AttrCycle => return AttrOutcome::AttrCycle,
                        AttrOutcome::PropCycle => return AttrOutcome::PropCycle,
                        AttrOutcome::Failed => None,
                    }
                } else {
                    Some(first_unwrapped.to_vec())
                };
                let target = first_sub
                    .as_deref()
                    .and_then(|p| single(p))
                    .and_then(|p| p.ident())
                    .filter(|n| name != "var" || (n.starts_with("--") && n.len() > 2))
                    .map(str::to_string);
                if name == "env" {
                    if let Some(value) = target.as_deref().and_then(env_value) {
                        out.push(value);
                        continue;
                    }
                }
                let fallback_slice = fallback.map(|f| {
                    let non_ws: Vec<&CV> = f.iter().filter(|x| !x.is_whitespace()).collect();
                    if let [CV::Block { open: '{', values: inner }] = non_ws.as_slice() {
                        inner.as_slice()
                    } else {
                        f
                    }
                });
                let mut resolved = match target.as_deref().and_then(|t| if name == "var" { custom.get(t).map(|v| (t, v)) } else { None }) {
                    Some((t, value)) if !value.is_empty() => {
                        let var_tainted = custom.is_tainted(t);
                        let sub = match substitute_vars_and_attr_inner(value, custom, lookup, state, depth + 1) {
                            AttrOutcome::Ok(v) => v,
                            other => return other,
                        };
                        if var_tainted {
                            state.tainted = true;
                            if state.in_url_fn || contains_url_value(&sub) {
                                state.url_tainted = true;
                            }
                        }
                        sub
                    }
                    _ => match fallback_slice {
                        Some(f) => match substitute_vars_and_attr_inner(f, custom, lookup, state, depth + 1) {
                            AttrOutcome::Ok(v) => v,
                            other => return other,
                        },
                        None => return AttrOutcome::Failed,
                    },
                };
                slop_css::parser::trim_whitespace(&mut resolved);
                out.extend(resolved);
                if out.len() > MAX_SUBSTITUTED {
                    return AttrOutcome::Failed;
                }
            }
            CV::Function { name, values: inner } => {
                let prev_url = state.in_url_fn;
                if is_url_function(name) {
                    state.in_url_fn = true;
                } else if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "linear-gradient"
                        | "radial-gradient"
                        | "conic-gradient"
                        | "repeating-linear-gradient"
                        | "repeating-radial-gradient"
                        | "repeating-conic-gradient"
                ) {
                    // CSS Values 5 §7.2.2: attr() inside a gradient inside image-set()
                    // does not affect option selection and is not URL-tainted unless it
                    // produces a url() itself.
                    state.in_url_fn = false;
                }
                let sub = match substitute_vars_and_attr_inner(inner, custom, lookup, state, depth) {
                    AttrOutcome::Ok(v) => v,
                    other => {
                        state.in_url_fn = prev_url;
                        return other;
                    }
                };
                state.in_url_fn = prev_url;
                out.push(CV::Function { name: name.clone(), values: sub });
            }
            CV::Block { open, values: inner } => {
                let sub = match substitute_vars_and_attr_inner(inner, custom, lookup, state, depth) {
                    AttrOutcome::Ok(v) => v,
                    other => return other,
                };
                out.push(CV::Block { open: *open, values: sub });
            }
            other => out.push(other.clone()),
        }
    }
    AttrOutcome::Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vals(s: &str) -> Vec<CV> {
        slop_css::parse_declarations(&format!("x: {s}")).remove(0).value
    }

    const CTX: Ctx = Ctx { font_size: 20.0, root_font_size: 16.0, viewport_width: 1000.0, viewport_height: 800.0, container_width: 1000.0, container_height: 800.0, line_height: 0.0, ch: 0.0, ex: 0.0, zoom: 1.0 };

    #[test]
    fn colors() {
        let c = |s: &str| match parse_color(&vals(s)) {
            Some(ColorValue::Color(c)) => c,
            other => panic!("{s}: {other:?}"),
        };
        assert_eq!(c("#f60"), Color::rgb(255, 102, 0));
        assert_eq!(c("#ff6600cc").a, 204);
        assert_eq!(c("rgb(1, 2, 3)"), Color::rgb(1, 2, 3));
        assert_eq!(c("rgb(1 2 3 / 50%)").a, 128);
        assert_eq!(c("rgba(0,0,0,.5)").a, 128);
        assert_eq!(c("hsl(120, 100%, 25%)"), Color::rgb(0, 128, 0));
        assert_eq!(c("RebeccaPurple"), Color::rgb(0x66, 0x33, 0x99));
        assert_eq!(parse_color(&vals("currentColor")), Some(ColorValue::CurrentColor));
        let near = |a: Color, b: Color| (a.r as i32 - b.r as i32).abs() <= 2 && (a.g as i32 - b.g as i32).abs() <= 2 && (a.b as i32 - b.b as i32).abs() <= 2;
        assert!(near(c("oklch(62.8% 0.2577 29.23)"), Color::rgb(255, 0, 0)), "{:?}", c("oklch(62.8% 0.2577 29.23)"));
        assert!(near(c("lab(54.29 80.81 69.89)"), Color::rgb(255, 0, 0)), "{:?}", c("lab(54.29 80.81 69.89)"));
        assert!(near(c("hwb(120 0% 50%)"), Color::rgb(0, 128, 0)), "{:?}", c("hwb(120 0% 50%)"));
        assert_eq!(c("color-mix(in srgb, #ff0000 25%, #0000ff)"), Color::rgb(64, 0, 191));
        assert_eq!(c("color-mix(in oklab, red 50%, transparent)").a, 128);
        assert_eq!(parse_color(&vals("bogus")), None);
    }

    #[test]
    fn lengths() {
        let l = |s: &str| parse_length(&vals(s), &CTX).unwrap_or_else(|| panic!("{s}"));
        assert_eq!(l("10px").resolve(0.0), 10.0);
        assert_eq!(l("2em").resolve(0.0), 40.0);
        assert_eq!(l("1.5rem").resolve(0.0), 24.0);
        assert_eq!(l("50%").resolve(300.0), 150.0);
        assert_eq!(l("calc(100% - 2 * 10px)").resolve(300.0), 280.0);
        assert_eq!(l("calc((1em + 4px) / 2)").resolve(0.0), 12.0);
        assert_eq!(l("min(100%, 600px)").resolve(1000.0), 600.0);
        assert_eq!(l("min(100%, 600px)").resolve(400.0), 400.0);
        assert_eq!(l("clamp(10px, 5vw, 30px)").resolve(0.0), 30.0);
        assert_eq!(l("0").resolve(10.0), 0.0);
        assert!(parse_length(&vals("12"), &CTX).is_none());
        assert!(parse_length(&vals("calc(100%-5px)"), &CTX).is_none());
    }

    #[test]
    fn nested_calc_and_math_functions() {
        let l = |s: &str| parse_length(&vals(s), &CTX).unwrap_or_else(|| panic!("{s}"));
        // Nested min()/max() mixing percentages and lengths stay exact.
        let w = l("calc(100% - min(10%, 50px) * 2)");
        assert_eq!(w.resolve(200.0), 160.0);
        assert_eq!(w.resolve(1000.0), 900.0);
        assert_eq!(l("max(50%, min(300px, 80%))").resolve(200.0), 160.0);
        assert_eq!(l("clamp(1rem, 2vw + 50%, 400px)").resolve(1000.0), 400.0);
        assert_eq!(l("clamp(none, 50%, 100px)").resolve(100.0), 50.0);
        assert_eq!(l("min(100% - 2rem, 70ch)").resolve(500.0), 468.0);
        assert!(matches!(l("calc(10px + 50%)"), Length::Lin(_)));
        // Stepped value functions.
        assert_eq!(l("round(17px, 5px)").resolve(0.0), 15.0);
        assert_eq!(l("round(up, 11px, 5px)").resolve(0.0), 15.0);
        assert_eq!(l("round(down, 50%, 7px)").resolve(100.0), 49.0);
        assert_eq!(l("mod(-7px, 5px)").resolve(0.0), 3.0);
        assert_eq!(l("rem(-7px, 5px)").resolve(0.0), -2.0);
        assert_eq!(l("abs(calc(10px - 50%))").resolve(100.0), 40.0);
        assert_eq!(l("hypot(3px, 4px)").resolve(0.0), 5.0);
        assert_eq!(l("calc(10px * sign(-3))").resolve(0.0), -10.0);
        assert_eq!(l("calc(1px * pow(2, 3) + sqrt(16) * 1px)").resolve(0.0), 12.0);
        assert!((l("calc(100px * sin(30deg))").resolve(0.0) - 50.0).abs() < 1e-3);
        assert_eq!(l("calc(1svh + 1dvh + 1lvh)").resolve(0.0), 24.0);
        assert_eq!(parse_number(&vals("calc(100vw / 1px)"), &CTX), Some(1000.0));
        assert_eq!(parse_number(&vals("round(2.5)"), &CTX), Some(3.0));
        assert_eq!(parse_number(&vals("log(8, 2)"), &CTX), Some(3.0));
        assert!((parse_angle(&vals("calc(0.25turn + atan2(1, 1))")[0]).unwrap() - 135.0).abs() < 1e-3);
        assert!(parse_length(&vals("calc(10px + 2)"), &CTX).is_none());
        assert!(parse_length(&vals("min(10px, 3deg)"), &CTX).is_none());
    }

    #[test]
    fn variables() {
        let mut custom = HashMap::new();
        custom.insert("--a".to_string(), vals("10px"));
        custom.insert("--b".to_string(), vals("var(--a)"));
        let custom = CustomProps::new(custom);
        let s = |v: &str| substitute_vars(&vals(v), &custom, 0);
        assert_eq!(s("calc(var(--b) * 2)").map(|v| parse_length(&v, &CTX).unwrap().resolve(0.0)), Some(20.0));
        assert_eq!(s("var(--missing, 3px)"), Some(vals("3px")));
        assert_eq!(s("var(--missing)"), None);
    }

    #[test]
    fn environment_variables() {
        let custom = CustomProps::new(HashMap::new());
        let px = |v: &str| substitute_vars(&vals(v), &custom, 0).and_then(|v| parse_length(&v, &CTX)).map(|l| l.resolve(0.0));
        assert_eq!(px("env(safe-area-inset-top)"), Some(0.0));
        assert_eq!(px("calc(1rem + env(safe-area-inset-bottom, 20px))"), Some(16.0));
        assert_eq!(px("max(12px, env(safe-area-inset-left))"), Some(12.0));
        assert_eq!(px("env(titlebar-area-height, 33px)"), Some(33.0));
        assert_eq!(px("env(unknown-thing)"), None);
    }

    #[test]
    fn calc_infinity_nan_and_type_checking() {
        let l = |s: &str| parse_length(&vals(s), &CTX).unwrap_or_else(|| panic!("{s}"));
        assert_eq!(l("calc(NaN * 1px)").resolve(100.0), 0.0);
        assert_eq!(l("min(50%, NaN * 1px)").resolve(200.0), 0.0);
        assert_eq!(l("max(50%, NaN * 1px)").resolve(200.0), 0.0);
        assert_eq!(l("clamp(50%, NaN * 1px, 100px)").resolve(200.0), 0.0);
        assert_eq!(l("calc(infinity * 1px - infinity * 1%)").resolve(200.0), 0.0);
        assert!(l("calc(infinity * 1px)").resolve(0.0) > 1e6);
        assert!(l("calc(-infinity * 1px)").resolve(0.0) < -1e6);
        assert!(l("calc(infinity * 1%)").resolve(100.0) > 1e6);
        assert!(parse_length(&vals("calc(0)"), &CTX).is_none());
        assert!(parse_length(&vals("calc(0 + 5px)"), &CTX).is_none());
        assert!(parse_length(&vals("calc(10px * 2px)"), &CTX).is_none());
        assert_eq!(parse_number(&vals("calc(10px / 2px)"), &CTX), Some(5.0));
        assert_eq!(parse_number(&vals("calc(NaN)"), &CTX), Some(0.0));
        assert_eq!(parse_number(&vals("round(5, infinity)"), &CTX), Some(0.0));
        assert_eq!(parse_number(&vals("round(up, 1, infinity)"), &CTX), Some(f32::INFINITY));
        assert_eq!(parse_number(&vals("round(down, -1, infinity)"), &CTX), Some(f32::NEG_INFINITY));
        assert_eq!(parse_number(&vals("tan(90deg)"), &CTX), Some(f32::INFINITY));
        assert_eq!(parse_number(&vals("cos(90deg)"), &CTX), Some(0.0));
        assert_eq!(parse_angle(&vals("calc(infinity * 1deg)")[0]), Some(0.0));
    }

    #[test]
    fn logical_viewport_units() {
        assert_eq!(parse_length(&vals("100vi"), &CTX).unwrap().resolve(0.0), 1000.0);
        assert_eq!(parse_length(&vals("100vb"), &CTX).unwrap().resolve(0.0), 800.0);
        let _g = vertical_guard(true);
        assert_eq!(parse_length(&vals("100vi"), &CTX).unwrap().resolve(0.0), 800.0);
        assert_eq!(parse_length(&vals("100svi"), &CTX).unwrap().resolve(0.0), 800.0);
        assert_eq!(parse_length(&vals("100vb"), &CTX).unwrap().resolve(0.0), 1000.0);
        assert_eq!(parse_length(&vals("100dvb"), &CTX).unwrap().resolve(0.0), 1000.0);
    }

    #[test]
    fn calc_size_parsing_and_resolution() {
        let l = |s: &str| parse_length(&vals(s), &CTX).unwrap_or_else(|| panic!("{s}"));
        assert_eq!(l("calc-size(any, 357px)").resolve(500.0), 357.0);
        assert_eq!(l("calc-size(any, 31%)").resolve(500.0), 155.0);
        assert_eq!(l("calc-size(83px, size * 3)").resolve(500.0), 249.0);
        assert_eq!(l("calc-size(10px, sign(size) * size)").resolve(500.0), 10.0);
        assert_eq!(l("calc-size(calc-size(any, 30px), size * 2)").resolve(500.0), 60.0);
        let auto_cs = l("calc-size(auto, size * 0.6 + 23px)");
        assert_eq!(auto_cs.calc_size_basis(), Some(CalcSizeBasis::Auto));
        assert_eq!(auto_cs.resolve_with_size(500.0, 500.0), 323.0);
        let fit_cs = l("calc-size(fit-content, size / 4 + 30px)");
        assert_eq!(fit_cs.calc_size_basis(), Some(CalcSizeBasis::FitContent));
        assert_eq!(fit_cs.resolve_with_size(500.0, 500.0), 155.0);
        assert!(parse_length(&vals("calc-size(any, size)"), &CTX).is_none());
        assert!(parse_length(&vals("calc-size(0, 0px)"), &CTX).is_none());
        assert!(parse_length(&vals("calc(calc-size(auto, size))"), &CTX).is_none());
        let any_pct = l("calc-size(any, 31% + 12px)");
        assert_eq!(any_pct.calc_size_basis(), Some(CalcSizeBasis::Any));
        assert_eq!(any_pct.resolve_with_size(0.0, 0.0), 12.0);
        assert_eq!(any_pct.resolve_with_size(200.0, 0.0), 74.0);
    }

    #[test]
    fn mod_opposite_sign_infinity_and_image_set_gradient_taint() {
        let (v1, _) = fold_constant_ctx(&vals("mod(-4, infinity)")[0], &CTX).unwrap();
        assert!(v1.is_nan());
        let (v2, _) = fold_constant_ctx(&vals("mod(4, -infinity)")[0], &CTX).unwrap();
        assert!(v2.is_nan());
        let (v3, _) = fold_constant_ctx(&vals("mod(4, infinity)")[0], &CTX).unwrap();
        assert_eq!(v3, 4.0);

        let custom = CustomProps::default();
        let attrs = |name: &str, _: bool| (name == "data-foo").then_some("red");
        let (sub, url_tainted) = substitute_vars_and_attr(
            &vals("image-set(linear-gradient(attr(data-foo type(<color>)), black) 1x, url(https://example.test/a.png) 2x)"),
            &custom,
            &attrs,
            0,
        )
        .unwrap();
        assert!(!sub.is_empty());
        assert!(!url_tainted, "attr() inside linear-gradient() inside image-set() must not be URL-tainted");
    }
}
