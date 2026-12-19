//! CSS Containment Level 3 (`@container` size queries):
//! container selection by name and queried axes, flat-tree ancestor lookup,
//! Kleene 3-valued logic, range syntax, and container-relative unit evaluation.

use crate::StyleMap;
use slop_css::media::MediaEnv;
use slop_css::{ComponentValue as CV, Token};
use slop_html::{Document, NodeId};
use std::cell::RefCell;
use std::collections::HashMap;

/// Physical edge bitflags for `scroll-state(scrollable)` / `stuck` / `scrolled`.
pub const EDGE_TOP: u8 = 1 << 0;
pub const EDGE_RIGHT: u8 = 1 << 1;
pub const EDGE_BOTTOM: u8 = 1 << 2;
pub const EDGE_LEFT: u8 = 1 << 3;

/// Physical axis bitflags for `scroll-state(snapped)`.
pub const SNAP_X: u8 = 1 << 0;
pub const SNAP_Y: u8 = 1 << 1;

/// Physical scroll-state of a `container-type: scroll-state` element,
/// computed by layout and queried by `@container scroll-state(...)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollState {
    /// Physical directions in which the scroll container can currently scroll
    /// (`EDGE_TOP | EDGE_RIGHT | EDGE_BOTTOM | EDGE_LEFT`).
    pub scrollable: u8,
    /// Physical edges to which this sticky container is currently stuck
    /// (`EDGE_TOP | EDGE_RIGHT | EDGE_BOTTOM | EDGE_LEFT`).
    pub stuck: u8,
    /// Physical axes along which this element is currently snapped
    /// (`SNAP_X | SNAP_Y`).
    pub snapped: u8,
    /// Physical directions of the most recent relative scroll (`scrolled`).
    pub scrolled: u8,
}

thread_local! {
    static SCROLL_STATES: RefCell<HashMap<NodeId, ScrollState>> = RefCell::new(HashMap::new());
}

/// Record the scroll-state map produced by the latest layout pass on this thread.
pub fn set_scroll_states(map: HashMap<NodeId, ScrollState>) {
    SCROLL_STATES.with(|c| *c.borrow_mut() = map);
}

/// Clear the thread-local scroll-state map.
pub fn clear_scroll_states() {
    SCROLL_STATES.with(|c| c.borrow_mut().clear());
}

/// Read the latest layout-computed scroll-state for `node`.
pub fn scroll_state_for(node: NodeId) -> ScrollState {
    SCROLL_STATES.with(|c| c.borrow().get(&node).copied().unwrap_or_default())
}

/// Kleene 3-valued logic for container query conditions (CSS Conditional 4 §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tri {
    True,
    False,
    Unknown,
}

impl Tri {
    fn not(self) -> Self {
        match self {
            Tri::True => Tri::False,
            Tri::False => Tri::True,
            Tri::Unknown => Tri::Unknown,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Tri::False, _) | (_, Tri::False) => Tri::False,
            (Tri::True, Tri::True) => Tri::True,
            _ => Tri::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Tri::True, _) | (_, Tri::True) => Tri::True,
            (Tri::False, Tri::False) => Tri::False,
            _ => Tri::Unknown,
        }
    }
}

/// Which size axes a `<container-condition>` queries.
#[derive(Clone, Copy, Default)]
struct Axes {
    width: bool,
    height: bool,
    inline: bool,
    block: bool,
    /// Query has at least one recognised size feature.
    any_size: bool,
    /// Query contains an unknown feature (no container supports it, CSS Containment 3 §3.1).
    has_unknown: bool,
    /// Query has a `style()` query, which every element answers.
    style: bool,
    /// Query has an `anchored()` query, which `container-type: anchored` elements answer.
    anchored: bool,
    /// Query has a `scroll-state()` query, which `container-type: scroll-state` elements answer.
    scroll_state: bool,
}

fn is_style_fn(v: &CV) -> bool {
    matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("style"))
}

/// Calls `f` with every custom-property name (`--...`) referenced inside any
/// `style(...)` query in a `@container` prelude. Returns `true` if a `style()`
/// query was found whose custom-property dependencies cannot all be statically
/// enumerated (for example dynamic `var(attr(...))` or a non-custom feature).
pub(crate) fn collect_style_query_vars<'a>(prelude: &'a [CV], f: &mut dyn FnMut(&'a str)) -> bool {
    fn walk_style_body<'a>(values: &'a [CV], f: &mut dyn FnMut(&'a str), found_any: &mut bool, unindexed: &mut bool) {
        for v in values {
            match v {
                CV::Token(Token::Ident(s)) if s.starts_with("--") => {
                    *found_any = true;
                    f(s.as_str());
                }
                CV::Function { name, values: args } if name.eq_ignore_ascii_case("var") => {
                    let mut got_var = false;
                    let dyn_var = crate::values::for_each_var_ref(std::slice::from_ref(v), &mut |n| {
                        got_var = true;
                        *found_any = true;
                        f(n);
                    });
                    if dyn_var || !got_var {
                        *unindexed = true;
                    }
                    let _ = args;
                }
                CV::Function { values, .. } | CV::Block { values, .. } => {
                    walk_style_body(values, f, found_any, unindexed);
                }
                _ => {}
            }
        }
    }
    fn walk_prelude<'a>(values: &'a [CV], f: &mut dyn FnMut(&'a str), unindexed: &mut bool) {
        for v in values {
            match v {
                CV::Function { name, values: inner } if name.eq_ignore_ascii_case("style") => {
                    let mut found_any = false;
                    walk_style_body(inner, f, &mut found_any, unindexed);
                    if !found_any {
                        *unindexed = true;
                    }
                }
                CV::Function { values: inner, .. } | CV::Block { values: inner, .. } => {
                    walk_prelude(inner, f, unindexed);
                }
                _ => {}
            }
        }
    }
    let mut unindexed = false;
    walk_prelude(prelude, f, &mut unindexed);
    unindexed
}

fn is_anchored_fn(v: &CV) -> bool {
    matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("anchored"))
}

fn is_scroll_state_fn(v: &CV) -> bool {
    matches!(v, CV::Function { name, .. } if name.eq_ignore_ascii_case("scroll-state"))
}

impl Axes {
    fn supported_by(self, container_type: u8, vertical: bool) -> bool {
        let size_type = container_type & 0x3;
        if size_type == 0 {
            return false;
        }
        if size_type >= 2 {
            // `size` containment answers both inline and block axes.
            return true;
        }
        // `inline-size` containment answers only the inline axis.
        if self.block {
            return false;
        }
        if vertical { !self.width } else { !self.height }
    }
}

fn collect_axes(values: &[CV], axes: &mut Axes) {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    if items.is_empty() {
        axes.has_unknown = true;
        return;
    }
    let is_kw = |v: &CV, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    if let [one] = items.as_slice() {
        if is_style_fn(one) {
            axes.style = true;
            return;
        }
        if is_anchored_fn(one) {
            axes.anchored = true;
            return;
        }
        if is_scroll_state_fn(one) {
            axes.scroll_state = true;
            return;
        }
    }
    if is_kw(items[0], "not") {
        match items.get(1) {
            Some(CV::Block { open: '(', values }) if items.len() == 2 => collect_axes(values, axes),
            Some(v) if items.len() == 2 && is_style_fn(v) => axes.style = true,
            Some(v) if items.len() == 2 && is_anchored_fn(v) => axes.anchored = true,
            Some(v) if items.len() == 2 && is_scroll_state_fn(v) => axes.scroll_state = true,
            _ => axes.has_unknown = true,
        }
        return;
    }
    if matches!(items[0], CV::Block { open: '(', .. }) || is_style_fn(items[0]) || is_anchored_fn(items[0]) || is_scroll_state_fn(items[0]) {
        for (idx, item) in items.iter().enumerate() {
            if idx % 2 == 0 {
                match item {
                    CV::Block { open: '(', values } => collect_axes(values, axes),
                    v if is_style_fn(v) => axes.style = true,
                    v if is_anchored_fn(v) => axes.anchored = true,
                    v if is_scroll_state_fn(v) => axes.scroll_state = true,
                    _ => axes.has_unknown = true,
                }
            } else if !(is_kw(item, "and") || is_kw(item, "or")) {
                axes.has_unknown = true;
            }
        }
        return;
    }
    // Feature or range inside parens: find the feature name ident.
    let mut found_known = false;
    for item in &items {
        if let Some(name) = item.ident() {
            let low = name.to_ascii_lowercase();
            let base = low.strip_prefix("min-").or_else(|| low.strip_prefix("max-")).unwrap_or(&low);
            match base {
                "width" => {
                    axes.width = true;
                    axes.any_size = true;
                    found_known = true;
                }
                "height" => {
                    axes.height = true;
                    axes.any_size = true;
                    found_known = true;
                }
                "inline-size" => {
                    axes.inline = true;
                    axes.any_size = true;
                    found_known = true;
                }
                "block-size" => {
                    axes.block = true;
                    axes.any_size = true;
                    found_known = true;
                }
                "aspect-ratio" | "orientation" => {
                    axes.width = true;
                    axes.height = true;
                    axes.inline = true;
                    axes.block = true;
                    axes.any_size = true;
                    found_known = true;
                }
                _ => {}
            }
        }
    }
    if !found_known {
        axes.has_unknown = true;
    }
}

struct EvalCtx<'a> {
    /// The container's computed style, for `style()` queries.
    style: Option<&'a crate::ComputedStyle>,
    /// The container's flat-tree parent's computed style, for `inherit`/`unset`.
    parent_style: Option<&'a crate::ComputedStyle>,
    /// Document and container node id, for `attr()` inside `style()` queries.
    doc: &'a Document,
    anc: NodeId,
    /// Whether the container has a principal box (false for `display: contents`).
    has_size_box: bool,
    /// Whether the container supports `anchored()` queries (`container-type: anchored`).
    has_anchored: bool,
    /// Whether the container supports `scroll-state()` queries (`container-type: scroll-state`).
    has_scroll_state: bool,
    w: f32,
    h: f32,
    inline: f32,
    block: f32,
    /// Nearest size-container ancestor dimensions of `anc` (for `cq*` units inside
    /// `@container` feature expressions and `style()` queries; CSS Containment 3 §3.1).
    anc_cw: f32,
    anc_ch: f32,
    anc_cqi: f32,
    anc_cqb: f32,
    font: f32,
    root_font: f32,
    line_height: f32,
    root_line_height: f32,
    ch: f32,
    ex: f32,
    root_ch: f32,
    root_ex: f32,
    env: MediaEnv,
}

/// Whether an element with computed style `s` is eligible for size containment
/// (CSS Containment 2 §3.1 / CSS Conditional 5 §2): non-atomic inlines,
/// `display: none`/`contents`, and table/internal-table boxes are ineligible.
pub(crate) fn is_size_container_eligible(s: &crate::ComputedStyle) -> bool {
    use crate::Display;
    !matches!(
        s.display,
        Display::None
            | Display::Contents
            | Display::Inline
            | Display::Table
            | Display::TableRow
            | Display::TableRowGroup
            | Display::TableCell
    )
}

/// Whether `anc` has any flat-tree ancestor whose computed display is `none`
/// (or which has no computed style because an ancestor above it is `none`).
pub(crate) fn has_hidden_ancestor(
    anc: NodeId,
    doc: &Document,
    flat_parent: &dyn Fn(NodeId) -> Option<NodeId>,
    map: &StyleMap,
) -> bool {
    let mut cur = flat_parent(anc);
    while let Some(p) = cur {
        if doc.element(p).is_some() {
            match map.nodes.get(p).and_then(Option::as_ref) {
                Some(ps) if ps.display == crate::Display::None => return true,
                None => return true,
                _ => {}
            }
        }
        cur = flat_parent(p);
    }
    false
}

fn length_px(v: &CV, ctx: &EvalCtx) -> Option<f32> {
    match v {
        CV::Token(Token::Dimension(n, unit)) => match unit.to_ascii_lowercase().as_str() {
            "px" => Some(*n),
            "em" => Some(n * ctx.font),
            "rem" => Some(n * ctx.root_font),
            "ch" => Some(n * if ctx.ch > 0.0 { ctx.ch } else { ctx.font * 0.5 }),
            "ex" => Some(n * if ctx.ex > 0.0 { ctx.ex } else { ctx.font * 0.5 }),
            "cap" => Some(n * if ctx.ex > 0.0 { ctx.ex.max(ctx.font * 0.72) } else { ctx.font * 0.72 }),
            "ic" => Some(n * ctx.font),
            "rch" => Some(n * if ctx.root_ch > 0.0 { ctx.root_ch } else { ctx.root_font * 0.5 }),
            "rex" => Some(n * if ctx.root_ex > 0.0 { ctx.root_ex } else { ctx.root_font * 0.5 }),
            "rcap" => Some(n * if ctx.root_ex > 0.0 { ctx.root_ex.max(ctx.root_font * 0.72) } else { ctx.root_font * 0.72 }),
            "ric" => Some(n * ctx.root_font),
            "lh" => Some(n * ctx.line_height),
            "rlh" => Some(n * if ctx.root_line_height > 0.0 { ctx.root_line_height } else { ctx.root_font * 1.2 }),
            "pt" => Some(n * 96.0 / 72.0),
            "pc" => Some(n * 16.0),
            "cm" => Some(n * 96.0 / 2.54),
            "mm" => Some(n * 96.0 / 25.4),
            "q" => Some(n * 96.0 / 101.6),
            "in" => Some(n * 96.0),
            "vw" | "svw" | "lvw" | "dvw" => Some(n * ctx.env.width / 100.0),
            "vh" | "svh" | "lvh" | "dvh" => Some(n * ctx.env.height / 100.0),
            "vi" | "svi" | "lvi" | "dvi" => {
                let v = if ctx.style.is_some_and(|s| s.writing_mode != 0) { ctx.env.height } else { ctx.env.width };
                Some(n * v / 100.0)
            }
            "vb" | "svb" | "lvb" | "dvb" => {
                let v = if ctx.style.is_some_and(|s| s.writing_mode != 0) { ctx.env.width } else { ctx.env.height };
                Some(n * v / 100.0)
            }
            "vmin" | "svmin" | "lvmin" | "dvmin" => Some(n * ctx.env.width.min(ctx.env.height) / 100.0),
            "vmax" | "svmax" | "lvmax" | "dvmax" => Some(n * ctx.env.width.max(ctx.env.height) / 100.0),
            "cqw" => Some(n * ctx.anc_cw / 100.0),
            "cqh" => Some(n * ctx.anc_ch / 100.0),
            "cqi" => Some(n * ctx.anc_cqi / 100.0),
            "cqb" => Some(n * ctx.anc_cqb / 100.0),
            "cqmin" => Some(n * ctx.anc_cqi.min(ctx.anc_cqb) / 100.0),
            "cqmax" => Some(n * ctx.anc_cqi.max(ctx.anc_cqb) / 100.0),
            _ => None,
        },
        CV::Token(Token::Number(n, _)) => Some(*n),
        CV::Block { open: '(', values } => calc_sum(values, ctx),
        CV::Function { name, values } => {
            let args = || -> Option<Vec<f32>> { values.split(|v| *v == CV::Token(Token::Comma)).map(|a| calc_sum(a, ctx)).collect() };
            match name.to_ascii_lowercase().as_str() {
                "calc" => calc_sum(values, ctx),
                "min" => args()?.into_iter().reduce(f32::min),
                "max" => args()?.into_iter().reduce(f32::max),
                "clamp" => match args()?.as_slice() {
                    [lo, v, hi] => Some(v.min(*hi).max(*lo)),
                    _ => None,
                },
                "sibling-index" if values.iter().all(|v| v.is_whitespace()) => {
                    crate::values::current_sibling_pos().map(|(i, _)| i as f32)
                }
                "sibling-count" if values.iter().all(|v| v.is_whitespace()) => {
                    crate::values::current_sibling_pos().map(|(_, c)| c as f32)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn calc_sum(values: &[CV], ctx: &EvalCtx) -> Option<f32> {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let mut i = 0;
    let product = |i: &mut usize| -> Option<f32> {
        let mut acc = length_px(items.get(*i)?, ctx)?;
        *i += 1;
        while let Some(CV::Token(Token::Delim(op @ ('*' | '/')))) = items.get(*i) {
            let rhs = length_px(items.get(*i + 1)?, ctx)?;
            acc = if *op == '*' { acc * rhs } else { acc / rhs };
            *i += 2;
        }
        Some(acc)
    };
    let mut acc = product(&mut i)?;
    while let Some(CV::Token(Token::Delim(op @ ('+' | '-')))) = items.get(i) {
        let sign = if *op == '+' { 1.0 } else { -1.0 };
        i += 1;
        acc += sign * product(&mut i)?;
    }
    (i == items.len()).then_some(acc)
}

fn feature_value(items: &[&CV], ctx: &EvalCtx) -> Option<f32> {
    match items {
        [v] => length_px(v, ctx),
        [a, CV::Token(Token::Delim('/')), b] => {
            let (a, b) = (length_px(a, ctx)?, length_px(b, ctx)?);
            (b != 0.0).then(|| a / b)
        }
        _ => None,
    }
}

fn eval_condition(items: &[&CV], ctx: &EvalCtx) -> Tri {
    let is_kw = |v: &CV, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    let Some(&first) = items.first() else { return Tri::Unknown };
    if is_kw(first, "not") {
        return match items {
            [_, v] => eval_in_parens(v, ctx).not(),
            _ => Tri::Unknown,
        };
    }
    let mut acc = eval_in_parens(first, ctx);
    let mut op: Option<bool> = None; // true = and, false = or
    for pair in items[1..].chunks(2) {
        let [word, operand] = pair else { return Tri::Unknown };
        let and = if is_kw(word, "and") {
            true
        } else if is_kw(word, "or") {
            false
        } else {
            return Tri::Unknown;
        };
        if op.is_some_and(|o| o != and) {
            return Tri::Unknown;
        }
        op = Some(and);
        let rhs = eval_in_parens(operand, ctx);
        acc = if and { acc.and(rhs) } else { acc.or(rhs) };
    }
    acc
}

fn eval_in_parens(v: &CV, ctx: &EvalCtx) -> Tri {
    match v {
        CV::Block { open: '(', values } => eval_parens_inner(values, ctx),
        CV::Function { name, values } if name.eq_ignore_ascii_case("style") => match ctx.style {
            Some(style) => style_query(values, style, ctx),
            None => Tri::Unknown,
        },
        CV::Function { name, values } if name.eq_ignore_ascii_case("anchored") => {
            if ctx.has_anchored {
                anchored_query(values, ctx)
            } else {
                Tri::Unknown
            }
        }
        CV::Function { name, values } if name.eq_ignore_ascii_case("scroll-state") => {
            if ctx.has_scroll_state {
                scroll_state_query(values, ctx)
            } else {
                Tri::Unknown
            }
        }
        // Unknown functions -> Unknown.
        _ => Tri::Unknown,
    }
}

fn eval_parens_inner(values: &[CV], ctx: &EvalCtx) -> Tri {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let Some(&first) = items.first() else { return Tri::Unknown };
    let starts_not = first.ident().is_some_and(|w| w.eq_ignore_ascii_case("not"));
    if starts_not || matches!(first, CV::Block { open: '(', .. }) || is_style_fn(first) || is_anchored_fn(first) || is_scroll_state_fn(first) {
        return eval_condition(&items, ctx);
    }
    // Plain feature or `name: value`.
    if let Some(name) = first.ident() {
        let low = name.to_ascii_lowercase();
        match items.get(1) {
            None => return eval_boolean_feature(&low, ctx),
            Some(CV::Token(Token::Colon)) => return eval_colon_feature(&low, &items[2..], ctx),
            _ => {}
        }
    }
    eval_range(&items, ctx)
}

fn eval_boolean_feature(name: &str, ctx: &EvalCtx) -> Tri {
    if !ctx.has_size_box {
        return Tri::Unknown;
    }
    let b = match name {
        "width" => ctx.w > 0.0,
        "height" => ctx.h > 0.0,
        "inline-size" => ctx.inline > 0.0,
        "block-size" => ctx.block > 0.0,
        "aspect-ratio" => ctx.w > 0.0 && ctx.h > 0.0,
        "orientation" => true,
        _ => return Tri::Unknown,
    };
    if b { Tri::True } else { Tri::False }
}

fn eval_colon_feature(name: &str, value: &[&CV], ctx: &EvalCtx) -> Tri {
    if !ctx.has_size_box {
        return Tri::Unknown;
    }
    let (prefix, base) = match name.strip_prefix("min-") {
        Some(b) => ("min", b),
        None => match name.strip_prefix("max-") {
            Some(b) => ("max", b),
            None => ("", name),
        },
    };
    if base == "orientation" && prefix.is_empty() {
        let Some(w) = value.first().and_then(|v| v.ident()) else { return Tri::Unknown };
        if value.len() != 1 {
            return Tri::Unknown;
        }
        return match w.to_ascii_lowercase().as_str() {
            "portrait" => if ctx.h >= ctx.w { Tri::True } else { Tri::False },
            "landscape" => if ctx.w > ctx.h { Tri::True } else { Tri::False },
            _ => Tri::Unknown,
        };
    }
    let Some(want) = feature_value(value, ctx) else { return Tri::Unknown };
    let (actual, tol) = match base {
        "width" => (ctx.w, 0.5),
        "height" => (ctx.h, 0.5),
        "inline-size" => (ctx.inline, 0.5),
        "block-size" => (ctx.block, 0.5),
        "aspect-ratio" => {
            if ctx.h <= 0.0 {
                return Tri::False;
            }
            (ctx.w / ctx.h, 0.001)
        }
        _ => return Tri::Unknown,
    };
    let ok = match prefix {
        "min" => actual >= want - tol * 0.01,
        "max" => actual <= want + tol * 0.01,
        _ => (actual - want).abs() < tol,
    };
    if ok { Tri::True } else { Tri::False }
}

fn eval_range(items: &[&CV], ctx: &EvalCtx) -> Tri {
    if !ctx.has_size_box {
        return Tri::Unknown;
    }
    let is_cmp = |v: &CV| matches!(v, CV::Token(Token::Delim('<' | '>' | '=')));
    let mut parts: Vec<&[&CV]> = Vec::new();
    let mut ops: Vec<String> = Vec::new();
    let mut i = 0;
    let mut start = 0;
    while i < items.len() {
        if is_cmp(items[i]) {
            parts.push(&items[start..i]);
            let mut op = String::new();
            while i < items.len() && is_cmp(items[i]) {
                if let CV::Token(Token::Delim(c)) = items[i] {
                    op.push(*c);
                }
                i += 1;
            }
            ops.push(op);
            start = i;
        } else {
            i += 1;
        }
    }
    parts.push(&items[start..]);
    let feature_actual = |part: &[&CV]| -> Option<(f32, f32)> {
        let [v] = part else { return None };
        let name = v.ident()?.to_ascii_lowercase();
        Some(match name.as_str() {
            "width" => (ctx.w, 0.5),
            "height" => (ctx.h, 0.5),
            "inline-size" => (ctx.inline, 0.5),
            "block-size" => (ctx.block, 0.5),
            "aspect-ratio" => (if ctx.h > 0.0 { ctx.w / ctx.h } else { 0.0 }, 0.001),
            _ => return None,
        })
    };
    let cmp = |a: f32, op: &str, b: f32, tol: f32| -> Option<bool> {
        Some(match op {
            "<" => a < b - tol * 0.01,
            "<=" => a <= b + tol * 0.01,
            ">" => a > b + tol * 0.01,
            ">=" => a >= b - tol * 0.01,
            "=" => (a - b).abs() < tol,
            _ => return None,
        })
    };
    let ok = match (parts.as_slice(), ops.as_slice()) {
        ([a, b], [op]) => {
            if let Some((actual, tol)) = feature_actual(a) {
                let Some(v) = feature_value(b, ctx) else { return Tri::Unknown };
                cmp(actual, op, v, tol)
            } else if let Some((actual, tol)) = feature_actual(b) {
                let Some(v) = feature_value(a, ctx) else { return Tri::Unknown };
                cmp(v, op, actual, tol)
            } else {
                None
            }
        }
        ([a, mid, b], [op1, op2]) => {
            let Some((actual, tol)) = feature_actual(mid) else { return Tri::Unknown };
            let (Some(va), Some(vb)) = (feature_value(a, ctx), feature_value(b, ctx)) else { return Tri::Unknown };
            let same_dir = (op1.starts_with('<') && op2.starts_with('<')) || (op1.starts_with('>') && op2.starts_with('>'));
            if !same_dir {
                return Tri::Unknown;
            }
            match (cmp(va, op1, actual, tol), cmp(actual, op2, vb, tol)) {
                (Some(x), Some(y)) => Some(x && y),
                _ => None,
            }
        }
        _ => None,
    };
    match ok {
        Some(true) => Tri::True,
        Some(false) => Tri::False,
        None => Tri::Unknown,
    }
}

/// Nearest size-container ancestor dimensions of `anc` (excluding `anc` itself)
/// for resolving `cq*` units inside `@container` feature values and `style()` queries.
fn ancestor_cq_sizes(
    anc: NodeId,
    anc_vertical: bool,
    doc: &Document,
    flat_parent: &dyn Fn(NodeId) -> Option<NodeId>,
    map: &StyleMap,
    containers: &HashMap<NodeId, (f32, f32)>,
    env: &MediaEnv,
) -> (f32, f32, f32, f32) {
    let mut cw = None;
    let mut ch = None;
    let mut cur = flat_parent(anc);
    while let Some(p) = cur {
        if doc.element(p).is_some() {
            if let Some(s) = map.nodes.get(p).and_then(Option::as_ref) {
                let stype = s.container_type & 0x3;
                if stype >= 1 && is_size_container_eligible(s) && !has_hidden_ancestor(p, doc, flat_parent, map) {
                    if let Some(&(zw, zh)) = containers.get(&p) {
                        let inv = if s.effective_zoom > 0.0 { 1.0 / s.effective_zoom } else { 1.0 };
                        let (w, h) = (zw * inv, zh * inv);
                        let vertical = s.writing_mode != 0;
                        if cw.is_none() && (stype >= 2 || !vertical) {
                            cw = Some(w);
                        }
                        if ch.is_none() && (stype >= 2 || vertical) {
                            ch = Some(h);
                        }
                    }
                }
            }
        }
        if cw.is_some() && ch.is_some() {
            break;
        }
        cur = flat_parent(p);
    }
    let w = cw.unwrap_or(env.width);
    let h = ch.unwrap_or(env.height);
    // CSS Conditional 5 §6.1: `cqi`/`cqb` in `@container` refer to the queried
    // container's own inline/block axis, resolved against the ancestor container
    // that provides containment along that physical axis.
    let inline = if anc_vertical { h } else { w };
    let block = if anc_vertical { w } else { h };
    (w, h, inline, block)
}

/// Evaluate one `@container` prelude (which may be a comma-separated list of queries)
/// for element `el`. When `include_self` is true (for pseudo-elements), `el` itself
/// is the first candidate query container (CSS Conditional 5 §9.1).
#[allow(clippy::too_many_arguments)]
fn evaluate_prelude(
    prelude: &[CV],
    el: NodeId,
    include_self: bool,
    doc: &Document,
    flat_parent: &dyn Fn(NodeId) -> Option<NodeId>,
    map: &StyleMap,
    containers: &HashMap<NodeId, (f32, f32)>,
    env: &MediaEnv,
    root_font: f32,
) -> bool {
    prelude.split(|v| *v == CV::Token(Token::Comma)).any(|part| {
        let items: Vec<&CV> = part.iter().filter(|v| !v.is_whitespace()).collect();
        let Some(&first) = items.first() else { return false };
        let (req_name, cond_items) = match first.ident() {
            Some(w) if !matches!(w.to_ascii_lowercase().as_str(), "not" | "and" | "or" | "none") => (Some(w), &items[1..]),
            _ => (None, items.as_slice()),
        };
        if cond_items.is_empty() {
            return false;
        }
        let mut axes = Axes::default();
        let cond_owned: Vec<CV> = cond_items.iter().map(|v| (*v).clone()).collect();
        collect_axes(&cond_owned, &mut axes);
        if axes.has_unknown || (!axes.any_size && !axes.style && !axes.anchored && !axes.scroll_state) {
            return false;
        }
        let root_line_height = if map.root_line_height > 0.0 {
            map.root_line_height
        } else {
            crate::values::root_line_height()
        };
        let (root_ch, root_ex) = doc
            .document_element()
            .and_then(|re| map.nodes.get(re).and_then(Option::as_ref))
            .map(|rs| {
                let rz = if rs.effective_zoom > 0.0 { rs.effective_zoom } else { 1.0 };
                let (c, e) = crate::font_units(rs);
                (c / rz, e / rz)
            })
            .unwrap_or_else(crate::values::root_font_units);
        // Walk flat-tree ancestors of `el` (starting at `el` for pseudo-elements)
        // to find the nearest valid query container.
        let mut cur = if include_self { Some(el) } else { flat_parent(el) };
        while let Some(anc) = cur {
            if doc.element(anc).is_some() {
                if let Some(s) = map.nodes.get(anc).and_then(Option::as_ref) {
                    let vertical = s.writing_mode != 0;
                    let name_ok = req_name.is_none_or(|req| s.container_names.iter().any(|n| n == req));
                    let parent_style = flat_parent(anc).and_then(|p| map.nodes.get(p).and_then(Option::as_ref)).map(|rc| rc.as_ref());
                    // Every element is a style container (CSS Conditional 5 §9.1).
                    if name_ok && !axes.any_size && !axes.anchored && !axes.scroll_state {
                        let inv = if s.effective_zoom > 0.0 { 1.0 / s.effective_zoom } else { 1.0 };
                        let (anc_cw, anc_ch, anc_cqi, anc_cqb) = ancestor_cq_sizes(anc, vertical, doc, flat_parent, map, containers, env);
                        let (ch, ex) = crate::font_units(s);
                        let ctx = EvalCtx {
                            style: Some(s),
                            parent_style,
                            doc,
                            anc,
                            has_size_box: false,
                            has_anchored: false,
                            has_scroll_state: false,
                            w: 0.0,
                            h: 0.0,
                            inline: 0.0,
                            block: 0.0,
                            anc_cw,
                            anc_ch,
                            anc_cqi,
                            anc_cqb,
                            font: s.font_size * inv,
                            root_font,
                            line_height: s.line_height_px() * inv,
                            root_line_height,
                            ch: ch * inv,
                            ex: ex * inv,
                            root_ch,
                            root_ex,
                            env: *env,
                        };
                        let (si, sc) = crate::values::sibling_position(doc, anc);
                        return crate::values::with_sibling_pos(si, sc, || eval_condition(cond_items, &ctx)) == Tri::True;
                    }
                    let size_ok = !axes.any_size || axes.supported_by(s.container_type, vertical);
                    let anchored_ok = !axes.anchored || (s.container_type & 0x8) != 0;
                    let scroll_state_ok = !axes.scroll_state || (s.container_type & 0x4) != 0;
                    if name_ok && size_ok && anchored_ok && scroll_state_ok {
                        let inv = if s.effective_zoom > 0.0 { 1.0 / s.effective_zoom } else { 1.0 };
                        let hidden_anc = has_hidden_ancestor(anc, doc, flat_parent, map);
                        let eligible = axes.any_size && is_size_container_eligible(s) && !hidden_anc;
                        let (has_size_box, w, h, inline, block) = if eligible {
                            match containers.get(&anc) {
                                Some(&(zw, zh)) => {
                                    let (w, h) = (zw * inv, zh * inv);
                                    let (inline, block) = if vertical { (h, w) } else { (w, h) };
                                    (true, w, h, inline, block)
                                }
                                None => (false, 0.0, 0.0, 0.0, 0.0),
                            }
                        } else {
                            // Ineligible containers (`display: none`, `contents`, `inline`,
                            // `table`, `table-cell`, etc., or inside `display: none`) are
                            // still selected as the query container, and evaluate size
                            // features to `unknown` while `style()` queries still evaluate.
                            (false, 0.0, 0.0, 0.0, 0.0)
                        };
                        let has_anchored = (s.container_type & 0x8) != 0 && !hidden_anc;
                        let has_scroll_state = (s.container_type & 0x4) != 0 && !hidden_anc;
                        let (anc_cw, anc_ch, anc_cqi, anc_cqb) = ancestor_cq_sizes(anc, vertical, doc, flat_parent, map, containers, env);
                        let (ch, ex) = crate::font_units(s);
                        let ctx = EvalCtx {
                            style: Some(s),
                            parent_style,
                            doc,
                            anc,
                            has_size_box,
                            has_anchored,
                            has_scroll_state,
                            w,
                            h,
                            inline,
                            block,
                            anc_cw,
                            anc_ch,
                            anc_cqi,
                            anc_cqb,
                            font: s.font_size * inv,
                            root_font,
                            line_height: s.line_height_px() * inv,
                            root_line_height,
                            ch: ch * inv,
                            ex: ex * inv,
                            root_ch,
                            root_ex,
                            env: *env,
                        };
                        let (si, sc) = crate::values::sibling_position(doc, anc);
                        return crate::values::with_sibling_pos(si, sc, || eval_condition(cond_items, &ctx)) == Tri::True;
                    }
                }
            }
            cur = flat_parent(anc);
        }
        false
    })
}

/// Expand `attr(name [type(<t>)] [, fallback])` against `doc.element(anc)` for
/// CSS Conditional 5 `style()` range queries.
fn substitute_attrs(values: &[CV], doc: &Document, anc: NodeId) -> Option<Vec<CV>> {
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        match v {
            CV::Function { name, values: args } if name.eq_ignore_ascii_case("attr") => {
                let mut parts = args.splitn(2, |a| *a == CV::Token(Token::Comma));
                let head = parts.next().unwrap_or(&[]);
                let fallback = parts.next();
                let head_items: Vec<&CV> = head.iter().filter(|x| !x.is_whitespace()).collect();
                let Some(attr_name) = head_items.first().and_then(|x| x.ident()) else {
                    return None;
                };
                // Check for optional `type(...)` syntax after attribute name.
                let typed = head_items.get(1).is_some_and(|x| matches!(x, CV::Function { name, .. } if name.eq_ignore_ascii_case("type")));
                let attr_val = doc.element(anc).and_then(|e| e.attr(&attr_name.to_ascii_lowercase()));
                match attr_val {
                    Some(raw_str) => {
                        if typed {
                            let parsed = slop_css::parse_declarations(&format!("--x:{raw_str}"))
                                .into_iter()
                                .next()
                                .map(|d| d.value)
                                .unwrap_or_default();
                            out.extend(parsed);
                        } else {
                            out.push(CV::Token(Token::Str(raw_str.to_string())));
                        }
                    }
                    None => match fallback {
                        Some(fb) => out.extend(substitute_attrs(fb, doc, anc)?),
                        None => return None,
                    },
                }
            }
            CV::Function { name, values: inner } => {
                out.push(CV::Function { name: name.clone(), values: substitute_attrs(inner, doc, anc)? });
            }
            CV::Block { open, values: inner } => {
                out.push(CV::Block { open: *open, values: substitute_attrs(inner, doc, anc)? });
            }
            other => out.push(other.clone()),
        }
    }
    Some(out)
}

#[derive(Clone, Copy, Debug)]
enum StyleTypedVal {
    Zero,
    Length(f32),
    Number(f32),
    Percent(f32),
    Angle(f32),
    Time(f32),
    Resolution(f32),
}

fn parse_style_typed_val(vs: &[CV], rctx: &crate::values::Ctx) -> Option<StyleTypedVal> {
    let non_ws: Vec<&CV> = vs.iter().filter(|v| !v.is_whitespace()).collect();
    if non_ws.is_empty() {
        return None;
    }
    // Check bare unitless number / calc-number first so `0` becomes `Zero`
    // (compatible with both `<number>` and `<length>`, but not `<angle>`).
    if let Some(n) = crate::values::parse_number(vs, rctx) {
        return Some(if n == 0.0 { StyleTypedVal::Zero } else { StyleTypedVal::Number(n) });
    }
    if let Some(l) = crate::values::parse_length(vs, rctx) {
        if !l.has_percentage() {
            return Some(StyleTypedVal::Length(l.resolve(0.0)));
        }
    }
    if let [single] = non_ws.as_slice() {
        if let Some(deg) = crate::values::parse_angle(single) {
            return Some(StyleTypedVal::Angle(deg));
        }
        match single {
            CV::Token(Token::Percentage(p)) => return Some(StyleTypedVal::Percent(*p)),
            CV::Token(Token::Dimension(n, u)) => match u.to_ascii_lowercase().as_str() {
                "s" => return Some(StyleTypedVal::Time(*n)),
                "ms" => return Some(StyleTypedVal::Time(*n / 1000.0)),
                "dppx" | "x" => return Some(StyleTypedVal::Resolution(*n)),
                "dpi" => return Some(StyleTypedVal::Resolution(*n / 96.0)),
                "dpcm" => return Some(StyleTypedVal::Resolution(*n * 2.54 / 96.0)),
                _ => {}
            },
            _ => {}
        }
    }
    None
}

fn cmp_style_typed(a: StyleTypedVal, op: &str, b: StyleTypedVal) -> Option<bool> {
    let (v1, v2) = match (a, b) {
        (StyleTypedVal::Zero, StyleTypedVal::Zero) => (0.0, 0.0),
        (StyleTypedVal::Zero, StyleTypedVal::Number(y)) => (0.0, y),
        (StyleTypedVal::Number(x), StyleTypedVal::Zero) => (x, 0.0),
        (StyleTypedVal::Zero, StyleTypedVal::Length(y)) => (0.0, y),
        (StyleTypedVal::Length(x), StyleTypedVal::Zero) => (x, 0.0),
        (StyleTypedVal::Length(x), StyleTypedVal::Length(y))
        | (StyleTypedVal::Number(x), StyleTypedVal::Number(y))
        | (StyleTypedVal::Percent(x), StyleTypedVal::Percent(y))
        | (StyleTypedVal::Angle(x), StyleTypedVal::Angle(y))
        | (StyleTypedVal::Time(x), StyleTypedVal::Time(y))
        | (StyleTypedVal::Resolution(x), StyleTypedVal::Resolution(y)) => (x, y),
        _ => return None,
    };
    let eps = 1e-4;
    Some(match op {
        "=" => (v1 - v2).abs() <= eps,
        "<" => v1 < v2 - eps,
        "<=" => v1 <= v2 + eps,
        ">" => v1 > v2 + eps,
        ">=" => v1 >= v2 - eps,
        _ => return None,
    })
}

/// Evaluate a `<style-range>` comparison inside `style(...)` (CSS Conditional 5).
fn eval_style_range(values: &[CV], style: &crate::ComputedStyle, ctx: &EvalCtx) -> Tri {
    let is_cmp_delim = |v: &CV| matches!(v, CV::Token(Token::Delim('<' | '>' | '=')));
    let mut parts: Vec<&[CV]> = Vec::new();
    let mut ops: Vec<&'static str> = Vec::new();
    let mut i = 0;
    let mut start = 0;
    while i < values.len() {
        if is_cmp_delim(&values[i]) {
            parts.push(&values[start..i]);
            let op = match (&values[i], values.get(i + 1)) {
                (CV::Token(Token::Delim('<')), Some(CV::Token(Token::Delim('=')))) => {
                    i += 2;
                    "<="
                }
                (CV::Token(Token::Delim('>')), Some(CV::Token(Token::Delim('=')))) => {
                    i += 2;
                    ">="
                }
                (CV::Token(Token::Delim('<')), _) => {
                    i += 1;
                    "<"
                }
                (CV::Token(Token::Delim('>')), _) => {
                    i += 1;
                    ">"
                }
                (CV::Token(Token::Delim('=')), _) => {
                    i += 1;
                    "="
                }
                _ => return Tri::Unknown,
            };
            // Reject consecutive comparison delimiters like `===` or `<>`.
            if values.get(i).is_some_and(is_cmp_delim) {
                return Tri::Unknown;
            }
            ops.push(op);
            start = i;
        } else {
            i += 1;
        }
    }
    parts.push(&values[start..]);
    // Validate range structure: 1 op (2 parts) or 2 same-direction ops (3 parts),
    // non-empty operands, no `;`, `!`, or nested `style()`.
    if ops.is_empty() || ops.len() > 2 || parts.len() != ops.len() + 1 {
        return Tri::Unknown;
    }
    if ops.len() == 2 {
        let same_dir = (ops[0].starts_with('<') && ops[1].starts_with('<'))
            || (ops[0].starts_with('>') && ops[1].starts_with('>'));
        if !same_dir {
            return Tri::Unknown;
        }
    }
    for p in &parts {
        let non_ws: Vec<&CV> = p.iter().filter(|v| !v.is_whitespace()).collect();
        if non_ws.is_empty() {
            return Tri::Unknown;
        }
        if non_ws.iter().any(|v| matches!(v, CV::Token(Token::Semicolon | Token::Delim('!')))) {
            return Tri::Unknown;
        }
        if non_ws.iter().any(|v| is_style_fn(v)) {
            return Tri::Unknown;
        }
    }

    let registry = crate::registered::active();
    let _vg = crate::values::vertical_guard(style.writing_mode != 0);
    let rctx = crate::values::Ctx {
        font_size: ctx.font,
        root_font_size: ctx.root_font,
        viewport_width: ctx.env.width,
        viewport_height: ctx.env.height,
        container_width: ctx.anc_cw,
        container_height: ctx.anc_ch,
        line_height: ctx.line_height,
        ch: ctx.ch,
        ex: ctx.ex,
        zoom: 1.0,
    };

    let eval_operand = |raw: &[CV]| -> Option<StyleTypedVal> {
        let non_ws: Vec<&CV> = raw.iter().filter(|v| !v.is_whitespace()).collect();
        // Bare custom property identifier (`--x`): read its computed value on the container.
        if let [single] = non_ws.as_slice() {
            if let Some(name) = single.ident().filter(|n| n.starts_with("--")) {
                let reg = registry.as_ref().and_then(|r| r.get(name));
                let actual = style.custom.get(name).filter(|v| !v.is_empty()).cloned();
                let vals = actual.or_else(|| reg.and_then(|r| r.initial.clone()))?;
                let vals = substitute_attrs(&vals, ctx.doc, ctx.anc)
                    .or_else(|| reg.and_then(|r| r.initial.clone()))?;
                return parse_style_typed_val(&vals, &rctx);
            }
        }
        let with_attrs = substitute_attrs(raw, ctx.doc, ctx.anc)?;
        let substituted = crate::values::substitute_vars(&with_attrs, &style.custom, 0)?;
        parse_style_typed_val(&substituted, &rctx)
    };

    let ok = match (parts.as_slice(), ops.as_slice()) {
        ([a, b], [op]) => match (eval_operand(a), eval_operand(b)) {
            (Some(va), Some(vb)) => cmp_style_typed(va, op, vb).unwrap_or(false),
            _ => false,
        },
        ([a, mid, b], [op1, op2]) => match (eval_operand(a), eval_operand(mid), eval_operand(b)) {
            (Some(va), Some(vm), Some(vb)) => {
                cmp_style_typed(va, op1, vm).unwrap_or(false) && cmp_style_typed(vm, op2, vb).unwrap_or(false)
            }
            _ => false,
        },
        _ => false,
    };
    if ok { Tri::True } else { Tri::False }
}

/// A `style()` query (CSS Conditional 5 §9.2) against the container's
/// computed style: `not`, `and` and `or` over parenthesized queries,
/// custom property features, and `<style-range>` comparisons.
fn style_query(values: &[CV], style: &crate::ComputedStyle, ctx: &EvalCtx) -> Tri {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let is_kw = |v: &CV, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    let in_parens = |v: &CV| match v {
        CV::Block { open: '(', values } => style_query(values, style, ctx),
        _ => Tri::Unknown,
    };
    match items.as_slice() {
        [] => return Tri::Unknown,
        [not, v] if is_kw(not, "not") => return in_parens(v).not(),
        [first, ..] if matches!(first, CV::Block { open: '(', .. }) => {
            let mut acc = in_parens(first);
            let mut op: Option<bool> = None;
            for pair in items[1..].chunks(2) {
                let [word, operand] = pair else { return Tri::Unknown };
                let and = if is_kw(word, "and") {
                    true
                } else if is_kw(word, "or") {
                    false
                } else {
                    return Tri::Unknown;
                };
                if op.is_some_and(|o| o != and) {
                    return Tri::Unknown;
                }
                op = Some(and);
                let rhs = in_parens(operand);
                acc = if and { acc.and(rhs) } else { acc.or(rhs) };
                // Something unknown inside style() makes all of it unknown
                // (as other engines do; the WPT expects it).
                if rhs == Tri::Unknown {
                    return Tri::Unknown;
                }
            }
            if in_parens(first) == Tri::Unknown {
                return Tri::Unknown;
            }
            return acc;
        }
        _ => {}
    }
    // Check if this is a `<style-range>` comparison (no top-level colon, has `<`/`>`/`=`).
    let has_colon = items.get(1) == Some(&&CV::Token(Token::Colon));
    if !has_colon && items.iter().any(|v| matches!(v, CV::Token(Token::Delim('<' | '>' | '=')))) {
        return eval_style_range(values, style, ctx);
    }
    // A feature: `--name` or `--name: value [!important]`.
    let Some(name) = items[0].ident().filter(|n| n.starts_with("--")) else { return Tri::Unknown };
    let registry = crate::registered::active();
    let registration = registry.as_ref().and_then(|r| r.get(name));
    let initial = registration.and_then(|r| r.initial.clone());
    let actual_owned = style.custom.get(name).filter(|v| !v.is_empty()).cloned().or_else(|| initial.clone());
    let actual = actual_owned.as_deref();
    let text = |v: &[CV]| -> String {
        let s: String = v.iter().map(crate::syntax::serialize_custom).collect();
        s.trim().to_string()
    };
    if items.len() == 1 {
        // True unless the property has its initial value.
        let is_initial = match (actual, &initial) {
            (None, _) => true,
            (Some(a), Some(i)) => text(a) == text(i),
            (Some(_), None) => false,
        };
        return if is_initial { Tri::False } else { Tri::True };
    }
    if !has_colon {
        return Tri::Unknown;
    }
    // The value as written after the colon.
    let colon = values.iter().position(|v| *v == CV::Token(Token::Colon)).unwrap_or(0);
    let mut raw = &values[colon + 1..];
    if raw.iter().any(|v| matches!(v, CV::Token(Token::Semicolon))) {
        return Tri::Unknown;
    }
    // Strip optional trailing `!important`; any other `!` is invalid (unknown).
    if let Some(bang) = raw.iter().position(|v| *v == CV::Token(Token::Delim('!'))) {
        let after_bang: Vec<&CV> = raw[bang + 1..].iter().filter(|v| !v.is_whitespace()).collect();
        if matches!(after_bang.as_slice(), [v] if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("important"))) {
            raw = &raw[..bang];
        } else {
            return Tri::Unknown;
        }
    }
    let query_opt = if crate::attr::contains_attr(raw) {
        let el_data = ctx.doc.element(ctx.anc);
        let lookup = |attr_name: &str, null_ns_only: bool| -> Option<&str> {
            let e = el_data?;
            if null_ns_only {
                e.attr_null_ns(attr_name).or_else(|| {
                    (e.namespace == slop_html::Namespace::Html).then(|| e.attr_null_ns(&attr_name.to_ascii_lowercase())).flatten()
                })
            } else {
                e.attr(attr_name)
            }
        };
        crate::values::substitute_vars_and_attr(raw, &style.custom, &lookup, 0).map(|(v, _)| v)
    } else {
        crate::values::substitute_vars(raw, &style.custom, 0)
    };
    let wide = query_opt.as_ref().and_then(|query| {
        match query.iter().filter(|v| !v.is_whitespace()).collect::<Vec<_>>().as_slice() {
            [CV::Token(Token::Ident(k))] if crate::syntax::is_wide_keyword(k) || k.eq_ignore_ascii_case("revert-rule") => {
                Some(k.to_ascii_lowercase())
            }
            _ => None,
        }
    });
    let inherited_val = || -> Option<Vec<CV>> {
        ctx.parent_style
            .and_then(|ps| ps.custom.get(name).filter(|v| !v.is_empty()).cloned())
            .or_else(|| initial.clone())
    };
    let wanted: Option<Vec<CV>> = match (wide.as_deref(), query_opt, registration) {
        (Some("initial"), _, _) => initial,
        (Some("inherit"), _, _) => inherited_val(),
        (Some("unset"), _, reg) => {
            if reg.is_none_or(|r| r.inherits) {
                inherited_val()
            } else {
                initial
            }
        }
        (Some("revert" | "revert-layer" | "revert-rule"), _, _) => return Tri::False,
        (Some(_), _, _) => return Tri::Unknown,
        (None, None, _) => initial,
        (None, Some(query), Some(r)) => {
            let _vg = crate::values::vertical_guard(style.writing_mode != 0);
            let rctx = crate::values::Ctx {
                font_size: ctx.font,
                root_font_size: ctx.root_font,
                viewport_width: ctx.env.width,
                viewport_height: ctx.env.height,
                container_width: ctx.anc_cw,
                container_height: ctx.anc_ch,
                line_height: ctx.line_height,
                ch: ctx.ch,
                ex: ctx.ex,
                zoom: 1.0,
            };
            match crate::registered::computed_or_invalid(r, &query, &rctx, style.color, style.is_dark_scheme(), style.accent) {
                Some(v) => Some(v),
                None => return Tri::False,
            }
        }
        (None, Some(query), None) => Some(query),
    };
    let matches = match (actual, wanted) {
        (None, None) => true,
        (Some(a), Some(w)) => text(a) == text(&w),
        (None, Some(_)) => false,
        (Some(_), None) => false,
    };
    if matches { Tri::True } else { Tri::False }
}

/// An `anchored()` query (CSS Anchor Positioning 2 §2): `not`, `and`, `or`
/// over parenthesized queries and `fallback` / `fallback: <value>`.
fn anchored_query(values: &[CV], ctx: &EvalCtx) -> Tri {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let is_kw = |v: &CV, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    let in_parens = |v: &CV| match v {
        CV::Block { open: '(', values } => anchored_query(values, ctx),
        _ => Tri::Unknown,
    };
    match items.as_slice() {
        [] => return Tri::Unknown,
        [not, v] if is_kw(not, "not") => return in_parens(v).not(),
        [first, ..] if matches!(first, CV::Block { open: '(', .. }) => {
            let mut acc = in_parens(first);
            let mut op: Option<bool> = None;
            for pair in items[1..].chunks(2) {
                let [word, operand] = pair else { return Tri::Unknown };
                let and = if is_kw(word, "and") {
                    true
                } else if is_kw(word, "or") {
                    false
                } else {
                    return Tri::Unknown;
                };
                if op.is_some_and(|o| o != and) {
                    return Tri::Unknown;
                }
                op = Some(and);
                let rhs = in_parens(operand);
                acc = if and { acc.and(rhs) } else { acc.or(rhs) };
                if rhs == Tri::Unknown {
                    return Tri::Unknown;
                }
            }
            if in_parens(first) == Tri::Unknown {
                return Tri::Unknown;
            }
            return acc;
        }
        _ => {}
    }
    if !is_kw(items[0], "fallback") {
        return Tri::Unknown;
    }
    let applied = crate::anchor::applied_fallback(ctx.anc);
    if items.len() == 1 {
        return if applied != crate::anchor::AppliedFallback::None { Tri::True } else { Tri::False };
    }
    if items.get(1) != Some(&&CV::Token(Token::Colon)) {
        return Tri::Unknown;
    }
    let Some(query) = crate::anchor::parse_anchored_fallback_query(&items[2..]) else {
        return Tri::Unknown;
    };
    if crate::anchor::matches_anchored_fallback(&query, &applied) {
        Tri::True
    } else {
        Tri::False
    }
}

/// Map a logical edge (`block-start`, `block-end`, `inline-start`, `inline-end`)
/// to a physical edge bitflag (`EDGE_*`) in the query container's writing mode
/// and direction (`writing_mode`: 0=horizontal-tb, 1=vertical-rl, 2=vertical-lr,
/// 3=sideways-lr, 4=sideways-rl).
fn logical_edge_bit(kw: &str, wm: u8, rtl: bool) -> Option<u8> {
    match kw {
        "top" => Some(EDGE_TOP),
        "right" => Some(EDGE_RIGHT),
        "bottom" => Some(EDGE_BOTTOM),
        "left" => Some(EDGE_LEFT),
        "block-start" => Some(match wm {
            0 => EDGE_TOP,
            1 | 4 => EDGE_RIGHT,
            _ => EDGE_LEFT,
        }),
        "block-end" => Some(match wm {
            0 => EDGE_BOTTOM,
            1 | 4 => EDGE_LEFT,
            _ => EDGE_RIGHT,
        }),
        "inline-start" => Some(match wm {
            0 => if rtl { EDGE_RIGHT } else { EDGE_LEFT },
            3 => if rtl { EDGE_TOP } else { EDGE_BOTTOM },
            _ => if rtl { EDGE_BOTTOM } else { EDGE_TOP },
        }),
        "inline-end" => Some(match wm {
            0 => if rtl { EDGE_LEFT } else { EDGE_RIGHT },
            3 => if rtl { EDGE_BOTTOM } else { EDGE_TOP },
            _ => if rtl { EDGE_TOP } else { EDGE_BOTTOM },
        }),
        _ => None,
    }
}

/// Evaluate a directional edge/axis mask feature (`scrollable` or `scrolled`).
fn eval_scroll_dir_feature(mask: u8, val: Option<&str>, wm: u8, rtl: bool) -> Tri {
    let Some(kw) = val else {
        return if mask != 0 { Tri::True } else { Tri::False };
    };
    let ok = match kw {
        "none" => mask == 0,
        "x" => (mask & (EDGE_LEFT | EDGE_RIGHT)) != 0,
        "y" => (mask & (EDGE_TOP | EDGE_BOTTOM)) != 0,
        "block" => {
            let axis = if wm == 0 { EDGE_TOP | EDGE_BOTTOM } else { EDGE_LEFT | EDGE_RIGHT };
            (mask & axis) != 0
        }
        "inline" => {
            let axis = if wm == 0 { EDGE_LEFT | EDGE_RIGHT } else { EDGE_TOP | EDGE_BOTTOM };
            (mask & axis) != 0
        }
        other => match logical_edge_bit(other, wm, rtl) {
            Some(bit) => (mask & bit) != 0,
            None => return Tri::Unknown,
        },
    };
    if ok { Tri::True } else { Tri::False }
}

/// A `scroll-state()` query (CSS Conditional 5 §8): `not`, `and`, `or`
/// over parenthesized queries and `scrollable` / `stuck` / `snapped` / `scrolled`.
fn scroll_state_query(values: &[CV], ctx: &EvalCtx) -> Tri {
    let items: Vec<&CV> = values.iter().filter(|v| !v.is_whitespace()).collect();
    let is_kw = |v: &CV, w: &str| v.ident().is_some_and(|x| x.eq_ignore_ascii_case(w));
    let in_parens = |v: &CV| match v {
        CV::Block { open: '(', values } => scroll_state_query(values, ctx),
        _ => Tri::Unknown,
    };
    match items.as_slice() {
        [] => return Tri::Unknown,
        [not, v] if is_kw(not, "not") => return in_parens(v).not(),
        [first, ..] if matches!(first, CV::Block { open: '(', .. }) => {
            let mut acc = in_parens(first);
            let mut op: Option<bool> = None;
            for pair in items[1..].chunks(2) {
                let [word, operand] = pair else { return Tri::Unknown };
                let and = if is_kw(word, "and") {
                    true
                } else if is_kw(word, "or") {
                    false
                } else {
                    return Tri::Unknown;
                };
                if op.is_some_and(|o| o != and) {
                    return Tri::Unknown;
                }
                op = Some(and);
                let rhs = in_parens(operand);
                acc = if and { acc.and(rhs) } else { acc.or(rhs) };
                if rhs == Tri::Unknown {
                    return Tri::Unknown;
                }
            }
            if in_parens(first) == Tri::Unknown {
                return Tri::Unknown;
            }
            return acc;
        }
        _ => {}
    }
    let Some(feat) = items[0].ident() else { return Tri::Unknown };
    let feat_low = feat.to_ascii_lowercase();
    let val_kw: Option<String> = if items.len() == 1 {
        None
    } else if items.get(1) == Some(&&CV::Token(Token::Colon)) {
        let colon = values.iter().position(|v| *v == CV::Token(Token::Colon)).unwrap_or(0);
        let raw = &values[colon + 1..];
        let raw_non_ws: Vec<&CV> = raw.iter().filter(|v| !v.is_whitespace()).collect();
        if raw_non_ws.is_empty() {
            return Tri::Unknown;
        }
        let substituted = match ctx.style {
            Some(st) => match crate::values::substitute_vars(raw, &st.custom, 0) {
                Some(v) => v,
                None => return Tri::False,
            },
            None => raw.to_vec(),
        };
        let sub_non_ws: Vec<&CV> = substituted.iter().filter(|v| !v.is_whitespace()).collect();
        match sub_non_ws.as_slice() {
            [single] => match single.ident() {
                Some(w) => Some(w.to_ascii_lowercase()),
                None => return Tri::Unknown,
            },
            _ => return Tri::Unknown,
        }
    } else {
        return Tri::Unknown;
    };

    let (wm, rtl) = ctx.style.map_or((0, false), |s| (s.writing_mode, s.direction.is_rtl()));
    let state = scroll_state_for(ctx.anc);

    match feat_low.as_str() {
        "scrollable" => eval_scroll_dir_feature(state.scrollable, val_kw.as_deref(), wm, rtl),
        "scrolled" => eval_scroll_dir_feature(state.scrolled, val_kw.as_deref(), wm, rtl),
        "stuck" => match val_kw.as_deref() {
            None => if state.stuck != 0 { Tri::True } else { Tri::False },
            Some("none") => if state.stuck == 0 { Tri::True } else { Tri::False },
            Some(kw) => match logical_edge_bit(kw, wm, rtl) {
                Some(bit) => if (state.stuck & bit) != 0 { Tri::True } else { Tri::False },
                None => Tri::Unknown,
            },
        },
        "snapped" => match val_kw.as_deref() {
            None => if state.snapped != 0 { Tri::True } else { Tri::False },
            Some("none") => if state.snapped == 0 { Tri::True } else { Tri::False },
            Some("x") => if (state.snapped & SNAP_X) != 0 { Tri::True } else { Tri::False },
            Some("y") => if (state.snapped & SNAP_Y) != 0 { Tri::True } else { Tri::False },
            Some("block") => {
                let bit = if wm == 0 { SNAP_Y } else { SNAP_X };
                if (state.snapped & bit) != 0 { Tri::True } else { Tri::False }
            }
            Some("inline") => {
                let bit = if wm == 0 { SNAP_X } else { SNAP_Y };
                if (state.snapped & bit) != 0 { Tri::True } else { Tri::False }
            }
            Some("both") => if (state.snapped & (SNAP_X | SNAP_Y)) == (SNAP_X | SNAP_Y) { Tri::True } else { Tri::False },
            Some(_) => Tri::Unknown,
        },
        _ => Tri::Unknown,
    }
}

/// Evaluate all nested `@container` preludes guarding a rule for element `el`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_all(
    preludes: &[&[CV]],
    el: NodeId,
    doc: &Document,
    flat_parent: &dyn Fn(NodeId) -> Option<NodeId>,
    map: &StyleMap,
    containers: &HashMap<NodeId, (f32, f32)>,
    env: &MediaEnv,
    root_font: f32,
) -> bool {
    preludes.iter().all(|p| evaluate_prelude(p, el, false, doc, flat_parent, map, containers, env, root_font))
}

/// Evaluate all nested `@container` preludes guarding a pseudo-element rule
/// on originating element `el` (where `el` itself is the first candidate container).
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_all_for_pseudo(
    preludes: &[&[CV]],
    el: NodeId,
    doc: &Document,
    flat_parent: &dyn Fn(NodeId) -> Option<NodeId>,
    map: &StyleMap,
    containers: &HashMap<NodeId, (f32, f32)>,
    env: &MediaEnv,
    root_font: f32,
) -> bool {
    preludes.iter().all(|p| evaluate_prelude(p, el, true, doc, flat_parent, map, containers, env, root_font))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthorSheet, style_document_with};

    fn style_with(html: &str, containers: &HashMap<NodeId, (f32, f32)>) -> (Document, StyleMap) {
        let doc = slop_html::parse(html);
        let sheets: Vec<AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let map = style_document_with(&doc, &sheets, &env, containers);
        (doc, map)
    }

    fn by_id(doc: &Document, id: &str) -> NodeId {
        doc.descendants(Document::ROOT)
            .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some(id)))
            .unwrap()
    }

    fn prop(map: &StyleMap, n: NodeId, name: &str) -> String {
        map.nodes[n]
            .as_deref()
            .and_then(|s| s.custom.get(name))
            .map(|v| v.iter().map(crate::syntax::serialize_custom).collect::<String>().trim().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn scroll_state_queries_and_writing_modes() {
        let html = "<style>
            #c { container-name: sc; container-type: inline-size scroll-state; writing-mode: vertical-rl; direction: rtl; --dir: bottom; }
            @container sc scroll-state(scrollable) { #t { --any-scroll: yes; } }
            @container sc scroll-state(scrollable: bottom) { #t { --bottom: yes; } }
            @container sc scroll-state(scrollable: inline-start) { #t { --inline-start: yes; } }
            @container sc scroll-state(scrollable: block-end) { #t { --block-end: yes; } }
            @container sc scroll-state(scrollable: y) { #t { --y: yes; } }
            @container sc scroll-state(scrollable: inline) { #t { --inline: yes; } }
            @container sc scroll-state(scrollable: var(--dir)) { #t { --var-ok: yes; } }
            @container sc scroll-state(stuck: top) { #t { --stuck-top: yes; } }
            @container sc scroll-state(stuck: inline-end) { #t { --stuck-ie: yes; } }
            @container sc scroll-state(snapped: block) { #t { --snap-block: yes; } }
            @container sc scroll-state(snapped: both) { #t { --snap-both: yes; } }
            @container sc scroll-state((scrollable: bottom) and (stuck: top)) { #t { --combo: yes; } }
            @container sc scroll-state(not (scrollable: left)) { #t { --not-left: yes; } }
            @container sc (inline-size > 100px) and scroll-state(scrollable: bottom) { #t { --size-and-scroll: yes; } }
            @container sc scroll-state(scrollable: auto) or (not scroll-state(scrollable: auto)) { #t { --unknown-kw: yes; } }
            @container sc scroll-state(scrollable:) or (not scroll-state(scrollable:)) { #t { --unknown-empty: yes; } }
            @container sc scroll-state(style(scrollable: bottom)) or (not scroll-state(style(scrollable: bottom))) { #t { --unknown-nested: yes; } }
        </style><div id=c><span id=t></span></div>";
        let doc_probe = slop_html::parse(html);
        let c_id = by_id(&doc_probe, "c");
        let mut states = HashMap::new();
        states.insert(
            c_id,
            ScrollState {
                scrollable: EDGE_BOTTOM,
                stuck: EDGE_TOP,
                snapped: SNAP_X,
                scrolled: 0,
            },
        );
        set_scroll_states(states);
        let mut sizes = HashMap::new();
        // In vertical-rl, inline-size is height (200px > 100px).
        sizes.insert(c_id, (80.0, 200.0));
        let (doc, map) = style_with(html, &sizes);
        clear_scroll_states();

        let t = by_id(&doc, "t");
        let c = by_id(&doc, "c");
        assert_eq!(crate::cssom::css_value(map.nodes[c].as_deref().unwrap(), "container-type").as_deref(), Some("inline-size scroll-state"));
        assert_eq!(prop(&map, t, "--any-scroll"), "yes");
        assert_eq!(prop(&map, t, "--bottom"), "yes");
        // In vertical-rl + rtl, bottom is inline-start and top is inline-end.
        assert_eq!(prop(&map, t, "--inline-start"), "yes");
        assert_eq!(prop(&map, t, "--block-end"), "");
        assert_eq!(prop(&map, t, "--y"), "yes");
        assert_eq!(prop(&map, t, "--inline"), "yes");
        assert_eq!(prop(&map, t, "--var-ok"), "yes");
        assert_eq!(prop(&map, t, "--stuck-top"), "yes");
        assert_eq!(prop(&map, t, "--stuck-ie"), "yes");
        // In vertical-rl, block axis is X -> snapped: block matches SNAP_X, both does not.
        assert_eq!(prop(&map, t, "--snap-block"), "yes");
        assert_eq!(prop(&map, t, "--snap-both"), "");
        assert_eq!(prop(&map, t, "--combo"), "yes");
        assert_eq!(prop(&map, t, "--not-left"), "yes");
        assert_eq!(prop(&map, t, "--size-and-scroll"), "yes");
        // Invalid/unknown scroll-state conditions evaluate to Unknown, so `X or not X` is Unknown (not matched).
        assert_eq!(prop(&map, t, "--unknown-kw"), "");
        assert_eq!(prop(&map, t, "--unknown-empty"), "");
        assert_eq!(prop(&map, t, "--unknown-nested"), "");
    }

    #[test]
    fn style_query_whitespace_and_registered_props() {
        let html = "<style>
            @property --len { syntax: '<length>'; inherits: true; initial-value: 10px; }
            #c { --spaces: 'a   b'; font-size: 20px; }
            @container style(--spaces: 'a   b') { #t { --exact: yes; } }
            @container style(--spaces: 'a b') { #t { --collapsed: yes; } }
            @container style(--len: 0.5em) { #t { --reg-em: yes; } }
            @container style(--len: 10px) { #t { --reg-init: yes; } }
        </style><div id=c><span id=t></span></div>";
        let (doc, map) = style_with(html, &HashMap::new());
        let t = by_id(&doc, "t");
        assert_eq!(prop(&map, t, "--exact"), "yes");
        assert_eq!(prop(&map, t, "--collapsed"), "");
        assert_eq!(prop(&map, t, "--reg-em"), "yes");
        assert_eq!(prop(&map, t, "--reg-init"), "yes");
    }

    #[test]
    fn anchored_container_queries_and_container_type() {
        let canon = |v: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("container-type: {v}"));
            decls.first().and_then(|d| crate::syntax::canonical("container-type", &d.value))
        };
        assert_eq!(canon("anchored").as_deref(), Some("anchored"));
        assert_eq!(canon("anchored inline-size").as_deref(), Some("inline-size anchored"));
        assert_eq!(canon("size anchored").as_deref(), Some("size anchored"));
        assert_eq!(canon("anchored anchored"), None);
        assert_eq!(canon("normal anchored"), None);

        let html = "<style>
            #c1 { container-type: anchored; }
            #c2 { container-type: inline-size anchored; }
            #c3 { container-type: anchored; }
            @container anchored(fallback: none) { span { --none: yes; } }
            @container anchored(fallback: flip-block) { span { --flip: yes; } }
            @container anchored(fallback: bottom) { span { --bottom: yes; } }
            @container anchored(fallback: any bottom) { span { --any-bottom: yes; } }
        </style><div id=c1><span id=t1></span></div><div id=c2><span id=t2></span></div><div id=c3><span id=t3></span></div>";
        let doc_probe = slop_html::parse(html);
        let c2_id = by_id(&doc_probe, "c2");
        let c3_id = by_id(&doc_probe, "c3");
        let mut applied = HashMap::new();
        applied.insert(
            c2_id,
            crate::anchor::AppliedFallback::Rule {
                name: None,
                tactics: vec![crate::anchor::Tactic::Block],
            },
        );
        applied.insert(
            c3_id,
            crate::anchor::AppliedFallback::Area {
                tracks: ((0, 2), (2, 2)),
                cb: (0, false),
                own: (0, false),
            },
        );
        crate::anchor::set_applied_fallbacks(applied);
        let (doc, map) = style_with(html, &HashMap::new());
        crate::anchor::clear_applied_fallbacks();

        let (t1, t2, t3) = (by_id(&doc, "t1"), by_id(&doc, "t2"), by_id(&doc, "t3"));
        let c2 = by_id(&doc, "c2");
        assert_eq!(crate::cssom::css_value(map.nodes[c2].as_deref().unwrap(), "container-type").as_deref(), Some("inline-size anchored"));
        assert_eq!(prop(&map, t1, "--none"), "yes");
        assert_eq!(prop(&map, t1, "--flip"), "");
        assert_eq!(prop(&map, t2, "--flip"), "yes");
        assert_eq!(prop(&map, t2, "--none"), "");
        assert_eq!(prop(&map, t3, "--bottom"), "yes");
        assert_eq!(prop(&map, t3, "--any-bottom"), "yes");
    }
}
