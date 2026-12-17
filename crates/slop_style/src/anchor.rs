//! CSS Anchor Positioning 1 (https://drafts.csswg.org/css-anchor-position-1/):
//! the properties' grammars and serializations, `anchor()` and
//! `anchor-size()` in the inset, size and margin properties, and the
//! computed form that layout uses ([`AnchorStyle`]).
//!
//! Layout (`slop_layout::anchor`) finds the anchors and resolves the
//! functions; this module only keeps what the cascade said.

use crate::values::{Ctx, Length};
use slop_css::{ComponentValue as CV, Declaration, Token};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// The inset properties: `anchor()` is valid only in these (§3.2).
pub const INSETS: &[&str] = &[
    "top", "right", "bottom", "left", "inset", "inset-block", "inset-inline", "inset-block-start", "inset-block-end", "inset-inline-start",
    "inset-inline-end",
];

/// The sizing properties: `anchor-size()` is valid in these, the insets and
/// the margins (§5.1).
pub const SIZES: &[&str] = &[
    "width", "height", "min-width", "min-height", "max-width", "max-height", "inline-size", "block-size", "min-inline-size", "min-block-size",
    "max-inline-size", "max-block-size",
];

fn is_margin(p: &str) -> bool {
    p == "margin" || (p.starts_with("margin-") && !p.starts_with("margin-trim"))
}

fn solid(values: &[CV]) -> Vec<&CV> {
    values.iter().filter(|v| !v.is_whitespace()).collect()
}

pub fn is_anchor_fn(name: &str) -> bool {
    name.eq_ignore_ascii_case("anchor") || name.eq_ignore_ascii_case("anchor-size")
}

/// Whether `values` hold `anchor()` or `anchor-size()` anywhere.
pub fn has_anchor_fn(values: &[CV]) -> bool {
    values.iter().any(|v| match v {
        CV::Function { name, values } => is_anchor_fn(name) || has_anchor_fn(values),
        CV::Block { values, .. } => has_anchor_fn(values),
        _ => false,
    })
}

/// The pieces of a function's arguments between top-level commas, without
/// whitespace.
fn split_commas(values: &[CV]) -> Vec<Vec<&CV>> {
    let mut out = vec![Vec::new()];
    for v in values {
        match v {
            CV::Token(Token::Comma) => out.push(Vec::new()),
            v if v.is_whitespace() => {}
            v => out.last_mut().unwrap().push(v),
        }
    }
    out
}

const ANCHOR_SIDES: &[&str] = &["inside", "outside", "top", "left", "right", "bottom", "start", "end", "self-start", "self-end", "center"];
const ANCHOR_SIZES: &[&str] = &["width", "height", "block", "inline", "self-block", "self-inline"];

/// Whether one `anchor()` / `anchor-size()` (with its fallback) is valid
/// in `property`.
fn valid_fn(property: &str, name: &str, values: &[CV]) -> bool {
    let size = name.eq_ignore_ascii_case("anchor-size");
    let allowed = INSETS.contains(&property) || (size && (SIZES.contains(&property) || is_margin(property)));
    if !allowed {
        return false;
    }
    let parts = split_commas(values);
    if parts.len() > 2 {
        return false;
    }
    let head = &parts[0];
    if let Some(fb) = parts.get(1) {
        if fb.is_empty() || head.is_empty() || !valid_length_percentage(property, fb) {
            return false;
        }
    }
    // `anchor-size(10px)`: the fallback alone, without a comma.
    if size && parts.len() == 1 && head.len() == 1 && !matches!(head[0], CV::Token(Token::Ident(_))) {
        return valid_length_percentage(property, head);
    }
    let (mut named, mut side) = (false, false);
    for item in head {
        match item {
            CV::Token(Token::Ident(i)) if i.starts_with("--") && !named => named = true,
            CV::Token(Token::Ident(i)) if !side && (if size { ANCHOR_SIZES } else { ANCHOR_SIDES }).iter().any(|k| i.eq_ignore_ascii_case(k)) => side = true,
            v if !size && !side && crate::syntax::matches_type("percentage", std::slice::from_ref(*v)) => side = true,
            _ => return false,
        }
    }
    size || side
}

/// Whether the items (an argument) are one `<length-percentage>`, with any
/// functions of ours in them valid too.
fn valid_length_percentage(property: &str, items: &[&CV]) -> bool {
    let owned: Vec<CV> = items.iter().map(|v| (*v).clone()).collect();
    let mut ok = true;
    let sub = substitute(property, &owned, &mut ok);
    ok && sub.len() == 1 && crate::syntax::matches_type("length-percentage", &sub)
}

/// `values` with every `anchor()` / `anchor-size()` replaced by `0px`;
/// `ok` turns false when one of them is not valid.
fn substitute(property: &str, values: &[CV], ok: &mut bool) -> Vec<CV> {
    values
        .iter()
        .map(|v| match v {
            CV::Function { name, values } if is_anchor_fn(name) => {
                if !valid_fn(property, name, values) {
                    *ok = false;
                }
                CV::Token(Token::Dimension(0.0, "px".into()))
            }
            CV::Function { name, values } => CV::Function { name: name.clone(), values: substitute(property, values, ok) },
            CV::Block { open, values } => CV::Block { open: *open, values: substitute(property, values, ok) },
            other => other.clone(),
        })
        .collect()
}

/// Validity for the properties of this module and for values with our
/// functions in them; `None` leaves the value to the generic grammar.
pub fn valid(property: &str, value: &[CV]) -> Option<bool> {
    match property {
        "position-area" => {
            let s = solid(value);
            if matches!(s.as_slice(), [v] if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none"))) {
                return Some(true);
            }
            return Some(parse_area(&s).is_some());
        }
        "position-try-fallbacks" => return Some(parse_fallbacks(&split_commas(value)).is_some()),
        "position-try" => return Some(split_try(value).is_some()),
        _ => {}
    }
    if !has_anchor_fn(value) {
        return None;
    }
    let mut ok = true;
    let sub = substitute(property, value, &mut ok);
    Some(ok && crate::syntax::valid(property, &sub))
}

// ----- position-area ------------------------------------------------------------------------

/// Which axis a `position-area` keyword is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ax {
    /// `left`, `span-right`, ...: the physical x axis, by its own sides.
    PhysX,
    PhysY,
    /// `x-start`, `self-x-end`: x, with start where the writing mode (of
    /// the containing block, or the box's own with `self`) puts it.
    X(bool),
    Y(bool),
    Block(bool),
    Inline(bool),
    /// `start`, `self-end`: block axis as the first keyword, inline as the second.
    Either(bool),
    /// `center` and `span-all`.
    Any,
}

/// Which of the three tracks (start, centre, end) a keyword takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Start,
    End,
    SpanStart,
    SpanEnd,
    Center,
    SpanAll,
}

impl Side {
    /// The tracks taken, from the start: (first, last), 0 to 2.
    pub fn tracks(self) -> (u8, u8) {
        match self {
            Side::Start => (0, 0),
            Side::SpanStart => (0, 1),
            Side::Center => (1, 1),
            Side::SpanEnd => (1, 2),
            Side::End => (2, 2),
            Side::SpanAll => (0, 2),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AreaKw {
    pub ax: Ax,
    pub side: Side,
}

fn area_keyword(word: &str) -> Option<AreaKw> {
    let w = word.to_ascii_lowercase();
    match w.as_str() {
        "center" => return Some(AreaKw { ax: Ax::Any, side: Side::Center }),
        "span-all" => return Some(AreaKw { ax: Ax::Any, side: Side::SpanAll }),
        _ => {}
    }
    let (span, rest) = match w.strip_prefix("span-") {
        Some(r) => (true, r),
        None => (false, w.as_str()),
    };
    let side = |start: bool| match (span, start) {
        (false, true) => Side::Start,
        (false, false) => Side::End,
        (true, true) => Side::SpanStart,
        (true, false) => Side::SpanEnd,
    };
    let (ax, start) = match rest {
        "left" => (Ax::PhysX, true),
        "right" => (Ax::PhysX, false),
        "top" => (Ax::PhysY, true),
        "bottom" => (Ax::PhysY, false),
        _ => {
            let (own, rest) = match rest.strip_prefix("self-") {
                Some(r) => (true, r),
                None => (false, rest),
            };
            let (axis, edge) = match rest.rsplit_once('-') {
                Some((a, e)) => (a, e),
                None => ("", rest),
            };
            let start = match edge {
                "start" => true,
                "end" => false,
                _ => return None,
            };
            let ax = match axis {
                "x" => Ax::X(own),
                "y" => Ax::Y(own),
                "block" => Ax::Block(own),
                "inline" => Ax::Inline(own),
                "" => Ax::Either(own),
                _ => return None,
            };
            (ax, start)
        }
    };
    Some(AreaKw { ax, side: side(start) })
}

fn area_word(k: AreaKw) -> String {
    let edge = match k.side {
        Side::Center => return "center".into(),
        Side::SpanAll => return "span-all".into(),
        Side::Start | Side::SpanStart => "start",
        Side::End | Side::SpanEnd => "end",
    };
    let span = if matches!(k.side, Side::SpanStart | Side::SpanEnd) { "span-" } else { "" };
    let own = |o: bool| if o { "self-" } else { "" };
    match k.ax {
        Ax::PhysX => format!("{span}{}", if edge == "start" { "left" } else { "right" }),
        Ax::PhysY => format!("{span}{}", if edge == "start" { "top" } else { "bottom" }),
        Ax::X(o) => format!("{span}{}x-{edge}", own(o)),
        Ax::Y(o) => format!("{span}{}y-{edge}", own(o)),
        Ax::Block(o) => format!("{span}{}block-{edge}", own(o)),
        Ax::Inline(o) => format!("{span}{}inline-{edge}", own(o)),
        Ax::Either(o) => format!("{span}{}{edge}", own(o)),
        Ax::Any => unreachable!(),
    }
}

/// A `position-area` value: one or two keywords, as written (validated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub first: AreaKw,
    pub second: Option<AreaKw>,
}

fn parse_area(items: &[&CV]) -> Option<Area> {
    let words: Vec<&str> = items.iter().map(|v| v.ident()).collect::<Option<_>>()?;
    match words.as_slice() {
        [w] => {
            if w.eq_ignore_ascii_case("none") {
                return None;
            }
            Some(Area { first: area_keyword(w)?, second: None })
        }
        [a, b] => {
            let (a, b) = (area_keyword(a)?, area_keyword(b)?);
            let ok = match (a.ax, b.ax) {
                (Ax::Any, _) | (_, Ax::Any) => true,
                (Ax::PhysX | Ax::X(_), Ax::PhysY | Ax::Y(_)) | (Ax::PhysY | Ax::Y(_), Ax::PhysX | Ax::X(_)) => true,
                (Ax::Block(x), Ax::Inline(y)) | (Ax::Inline(x), Ax::Block(y)) => x == y,
                (Ax::Either(x), Ax::Either(y)) => x == y,
                _ => false,
            };
            ok.then_some(Area { first: a, second: Some(b) })
        }
        _ => None,
    }
}

/// Whether the keyword is about a known axis, so that `span-all` beside it
/// says nothing.
fn unambiguous(ax: Ax) -> bool {
    !matches!(ax, Ax::Any | Ax::Either(_))
}

/// `position-area` serialized: the shortest form, x before y and block
/// before inline. `computed` also shortens logical pairs (`block-start
/// inline-end` to `start end`) and resolves `start span-all`.
pub fn area_text(area: &Area, computed: bool) -> String {
    let Area { first: a, second } = *area;
    let Some(b) = second else { return area_word(a) };
    if a == b {
        return area_word(a);
    }
    let short = |k: AreaKw| -> String {
        let w = area_word(k);
        if computed {
            match k.ax {
                Ax::Block(_) | Ax::Inline(_) => w.replace("block-", "").replace("inline-", ""),
                _ => w,
            }
        } else {
            w
        }
    };
    // `span-all` beside a keyword of a known axis is the keyword alone.
    if b.side == Side::SpanAll && unambiguous(a.ax) {
        return area_word(a);
    }
    if a.side == Side::SpanAll && unambiguous(b.ax) {
        return area_word(b);
    }
    // `start span-all`: computed, the first is the block axis', the second the inline axis'.
    if computed {
        if let (Ax::Either(o), Side::SpanAll) = (a.ax, b.side) {
            return area_word(AreaKw { ax: Ax::Block(o), side: a.side });
        }
        if let (Side::SpanAll, Ax::Either(o)) = (a.side, b.ax) {
            return area_word(AreaKw { ax: Ax::Inline(o), side: b.side });
        }
    }
    // Order: the x (or block) axis first.
    let rank = |ax: Ax| match ax {
        Ax::PhysX | Ax::X(_) | Ax::Block(_) => Some(0),
        Ax::PhysY | Ax::Y(_) | Ax::Inline(_) => Some(1),
        _ => None,
    };
    let (x, y) = match (rank(a.ax), rank(b.ax)) {
        (Some(1), _) | (None, Some(0)) => (b, a),
        _ => (a, b),
    };
    let (sx, sy) = (short(x), short(y));
    if sx == sy {
        return sx;
    }
    format!("{sx} {sy}")
}

/// The tracks (first, last) a `position-area` takes on the x and y axes,
/// in physical order (left to right, top to bottom), for a containing
/// block of writing mode `cb_wm` and direction `cb_rtl` and a box of its
/// own `wm` / `rtl`.
pub fn area_tracks(area: &Area, cb: (u8, bool), own: (u8, bool)) -> ((u8, u8), (u8, u8)) {
    // Each axis of a writing mode: (physical axis 0 x / 1 y, start at the far end).
    let axes = |(wm, rtl): (u8, bool)| -> [(usize, bool); 2] {
        match wm {
            1 | 4 => [(0, true), (1, rtl)],
            2 => [(0, false), (1, rtl)],
            3 => [(0, false), (1, !rtl)],
            _ => [(1, false), (0, rtl)],
        }
    };
    let (cba, owna) = (axes(cb), axes(own));
    // Physical x: reversed when the writing mode's axis along x runs right to left.
    let along = |a: [(usize, bool); 2], phys: usize| a.iter().find(|(p, _)| *p == phys).map_or(false, |x| x.1);
    let place = |k: AreaKw, default_axis: usize| -> (usize, bool) {
        match k.ax {
            Ax::PhysX => (0, false),
            Ax::PhysY => (1, false),
            Ax::X(o) => (0, along(if o { owna } else { cba }, 0)),
            Ax::Y(o) => (1, along(if o { owna } else { cba }, 1)),
            Ax::Block(o) => (if o { owna } else { cba })[0],
            Ax::Inline(o) => (if o { owna } else { cba })[1],
            Ax::Either(o) => (if o { owna } else { cba })[default_axis],
            Ax::Any => (usize::MAX, false),
        }
    };
    let mut out = [(0u8, 2u8); 2];
    let (a, b) = match area.second {
        Some(b) => (area.first, b),
        // One keyword: an unambiguous one with span-all, others repeated.
        None if unambiguous(area.first.ax) => (area.first, AreaKw { ax: Ax::Any, side: Side::SpanAll }),
        None => (area.first, area.first),
    };
    // The first keyword's axis decides; `center`/`span-all` take the other.
    let (pa, ra) = place(a, 0);
    let (pb, rb) = place(b, 1);
    let (pa, pb) = match (pa, pb) {
        (usize::MAX, usize::MAX) => (cba[0].0, cba[1].0),
        (usize::MAX, p) => (1 - p, p),
        (p, usize::MAX) => (p, 1 - p),
        (p, q) => (p, q),
    };
    let tracks = |k: AreaKw, rev: bool| {
        let (s, e) = k.side.tracks();
        if rev { (2 - e, 2 - s) } else { (s, e) }
    };
    out[pa] = tracks(a, ra && a.ax != Ax::Any);
    out[pb.min(1)] = tracks(b, rb && b.ax != Ax::Any);
    (out[0], out[1])
}

// ----- position-try-fallbacks ---------------------------------------------------------------

/// A try tactic: `flip-block`, `flip-inline`, `flip-start`, `flip-x`, `flip-y`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tactic {
    Block,
    Inline,
    Start,
    X,
    Y,
}

fn tactic(word: &str) -> Option<Tactic> {
    Some(match word.to_ascii_lowercase().as_str() {
        "flip-block" => Tactic::Block,
        "flip-inline" => Tactic::Inline,
        "flip-start" => Tactic::Start,
        "flip-x" => Tactic::X,
        "flip-y" => Tactic::Y,
        _ => return None,
    })
}

fn tactic_word(t: Tactic) -> &'static str {
    match t {
        Tactic::Block => "flip-block",
        Tactic::Inline => "flip-inline",
        Tactic::Start => "flip-start",
        Tactic::X => "flip-x",
        Tactic::Y => "flip-y",
    }
}

/// One entry of `position-try-fallbacks`.
#[derive(Clone, Debug, PartialEq)]
pub enum TryEntry {
    /// `--name flip-block`: an `@position-try` rule and tactics.
    Rule { name: Option<String>, tactics: Vec<Tactic> },
    /// `<position-area>`.
    Area(Area),
}

fn parse_fallback(items: &[&CV]) -> Option<TryEntry> {
    if items.is_empty() {
        return None;
    }
    if let Some(area) = parse_area(items) {
        return Some(TryEntry::Area(area));
    }
    let mut name = None;
    let mut tactics = Vec::new();
    let mut name_at = None;
    for (i, v) in items.iter().enumerate() {
        let w = v.ident()?;
        if w.starts_with("--") {
            // The name comes before or after all the tactics.
            if name.is_some() || (i > 0 && i < items.len() - 1) {
                return None;
            }
            name = Some(w.to_string());
            name_at = Some(i);
        } else {
            let t = tactic(w)?;
            if tactics.contains(&t) {
                return None;
            }
            tactics.push(t);
        }
    }
    let _ = name_at;
    Some(TryEntry::Rule { name, tactics })
}

fn parse_fallbacks(parts: &[Vec<&CV>]) -> Option<Vec<TryEntry>> {
    if let [one] = parts {
        if let [CV::Token(Token::Ident(w))] = one.as_slice() {
            if w.eq_ignore_ascii_case("none") {
                return Some(Vec::new());
            }
        }
    }
    parts.iter().map(|p| parse_fallback(p)).collect()
}

fn entry_text(e: &TryEntry, computed: bool) -> String {
    match e {
        TryEntry::Area(a) => area_text(a, computed),
        TryEntry::Rule { name, tactics } => name.iter().map(String::as_str).chain(tactics.iter().map(|t| tactic_word(*t))).collect::<Vec<_>>().join(" "),
    }
}

fn fallbacks_text(list: &[TryEntry], computed: bool) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter().map(|e| entry_text(e, computed)).collect::<Vec<_>>().join(", ")
}

const ORDERS: &[&str] = &["normal", "most-width", "most-height", "most-block-size", "most-inline-size"];

/// `position-try`: the order keyword, if any, and the fallbacks.
fn split_try(value: &[CV]) -> Option<(Option<String>, Vec<TryEntry>)> {
    let items = solid(value);
    let first = items.first()?.ident()?.to_ascii_lowercase();
    let (order, rest): (Option<String>, Vec<CV>) = if ORDERS.contains(&first.as_str()) {
        let at = value.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case(&first)))?;
        (Some(first), value[at + 1..].to_vec())
    } else {
        (None, value.to_vec())
    };
    let list = parse_fallbacks(&split_commas(&rest))?;
    if list.is_empty() && !solid(&rest).iter().any(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none"))) {
        return None;
    }
    Some((order, list))
}

/// Expand the `position-try` shorthand.
pub fn expand(name: &str, value: &[CV], out: &mut Vec<(&'static str, Vec<CV>)>) -> bool {
    if name != "position-try" {
        return false;
    }
    let items = solid(value);
    if let [CV::Token(Token::Ident(w))] = items.as_slice() {
        if crate::syntax::is_wide_keyword(w) {
            out.push(("position-try-order", value.to_vec()));
            out.push(("position-try-fallbacks", value.to_vec()));
            return true;
        }
    }
    if let Some((order, _)) = split_try(value) {
        let ident = |w: &str| vec![CV::Token(Token::Ident(w.into()))];
        let rest = match &order {
            Some(o) => {
                let at = value.iter().position(|v| v.ident().is_some_and(|w| w.eq_ignore_ascii_case(o))).unwrap_or(0);
                value[at + 1..].to_vec()
            }
            None => value.to_vec(),
        };
        out.push(("position-try-order", ident(order.as_deref().unwrap_or("normal"))));
        out.push(("position-try-fallbacks", rest));
    }
    true
}

const VISIBILITY: [&str; 3] = ["anchor-valid", "anchor-visible", "no-overflow"];

/// Serializations of this module's properties; `None` for other
/// properties, `Some(None)` for a value that is not valid.
pub fn canonical(property: &str, value: &[CV], computed: bool) -> Option<Option<String>> {
    let items = solid(value);
    if let [CV::Token(Token::Ident(w))] = items.as_slice() {
        if crate::syntax::is_wide_keyword(w) {
            return None;
        }
    }
    Some(match property {
        "position-area" => {
            if let [v] = items.as_slice() {
                if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
                    return Some(Some("none".into()));
                }
            }
            parse_area(&items).map(|a| area_text(&a, computed))
        }
        "position-try-fallbacks" => parse_fallbacks(&split_commas(value)).map(|l| fallbacks_text(&l, computed)),
        "position-try" => split_try(value).map(|(order, list)| {
            let list = fallbacks_text(&list, computed);
            match order.filter(|o| o != "normal") {
                Some(o) => format!("{o} {list}"),
                None => list,
            }
        }),
        "position-visibility" => {
            let words: Option<Vec<String>> = items.iter().map(|v| v.ident().map(str::to_ascii_lowercase)).collect();
            let words = words?;
            if words == ["always"] {
                Some("always".into())
            } else if !words.is_empty() && words.iter().all(|w| VISIBILITY.contains(&w.as_str())) {
                let mut sorted: Vec<&str> = VISIBILITY.iter().copied().filter(|k| words.iter().any(|w| w == k)).collect();
                if sorted.len() != words.len() {
                    return Some(None);
                }
                sorted.dedup();
                Some(sorted.join(" "))
            } else {
                None
            }
        }
        _ => return None,
    })
}

/// `anchor()` / `anchor-size()` serialized: the name first, then the side
/// or size, then the fallback.
pub fn serialize_fn(name: &str, values: &[CV], item: &dyn Fn(&CV) -> String) -> String {
    let parts = split_commas(values);
    let head = &parts[0];
    let mut words: Vec<String> = Vec::new();
    if let Some(n) = head.iter().find_map(|v| v.ident().filter(|w| w.starts_with("--"))) {
        words.push(n.to_string());
    }
    for v in head {
        match v {
            CV::Token(Token::Ident(w)) if w.starts_with("--") => {}
            CV::Token(Token::Ident(w)) => words.push(w.to_ascii_lowercase()),
            other => words.push(item(other)),
        }
    }
    let mut out = format!("{}({}", name.to_ascii_lowercase(), words.join(" "));
    if let Some(fb) = parts.get(1) {
        out.push_str(", ");
        out.push_str(&fb.iter().map(|v| item(v)).collect::<Vec<_>>().join(" "));
    }
    out.push(')');
    out
}

/// A `calc()` with our functions in it, serialized after CSS Values 4
/// §10.12's simplification where it is simple: `calc(anchor(...))` is the
/// function, `calc((a + b) / 2)` is `calc(0.5 * (a + b))`, and
/// percentages come before the functions in a sum.
pub fn serialize_calc(values: &[CV], item: &dyn Fn(&CV) -> String) -> String {
    let items = solid(values);
    let text = |v: &CV| -> String {
        match v {
            CV::Block { open: '(', values } => format!("({})", inner(values, item)),
            other => item(other),
        }
    };
    match items.as_slice() {
        [one @ CV::Function { name, .. }] if is_anchor_fn(name) => return item(one),
        [b @ CV::Block { open: '(', .. }, CV::Token(Token::Delim('/')), CV::Token(Token::Number(n, _))] if *n != 0.0 => {
            return format!("calc({} * {})", crate::syntax::number_text(1.0 / n), text(b));
        }
        [f @ CV::Function { .. }, CV::Token(Token::Delim('+')), p @ CV::Token(Token::Percentage(_) | Token::Dimension(..))] => {
            return format!("calc({} + {})", item(p), item(f));
        }
        _ => {}
    }
    format!("calc({})", inner(values, item))
}

fn inner(values: &[CV], item: &dyn Fn(&CV) -> String) -> String {
    let mut out = String::new();
    for v in solid(values) {
        if !out.is_empty() && !matches!(v, CV::Token(Token::Comma)) {
            out.push(' ');
        }
        match v {
            CV::Token(Token::Comma) => out.push(','),
            CV::Token(Token::Delim(c)) => out.push(*c),
            CV::Block { open: '(', values } => {
                out.push('(');
                out.push_str(&inner(values, item));
                out.push(')');
            }
            other => out.push_str(&item(other)),
        }
    }
    out
}

// ----- Computed values ----------------------------------------------------------------------

/// `position-anchor`.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum PositionAnchor {
    /// `normal`: `auto` with a `position-area`, `none` otherwise.
    #[default]
    Normal,
    None,
    Auto,
    MatchParent,
    Name(Arc<str>),
}

/// `anchor-scope`.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Scope {
    #[default]
    None,
    All,
    Names(Vec<Arc<str>>),
}

/// Which property an anchor expression is the value of. Physical: the
/// logical ones are mapped by the cascade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    Top,
    Right,
    Bottom,
    Left,
    Width,
    Height,
    MinWidth,
    MinHeight,
    MaxWidth,
    MaxHeight,
    MarginTop,
    MarginRight,
    MarginBottom,
    MarginLeft,
}

impl Slot {
    pub const ALL: [(Slot, &'static str); 14] = [
        (Slot::Top, "top"),
        (Slot::Right, "right"),
        (Slot::Bottom, "bottom"),
        (Slot::Left, "left"),
        (Slot::Width, "width"),
        (Slot::Height, "height"),
        (Slot::MinWidth, "min-width"),
        (Slot::MinHeight, "min-height"),
        (Slot::MaxWidth, "max-width"),
        (Slot::MaxHeight, "max-height"),
        (Slot::MarginTop, "margin-top"),
        (Slot::MarginRight, "margin-right"),
        (Slot::MarginBottom, "margin-bottom"),
        (Slot::MarginLeft, "margin-left"),
    ];

    pub fn name(self) -> &'static str {
        Slot::ALL.iter().find(|(s, _)| *s == self).map_or("", |x| x.1)
    }

    pub fn from_name(n: &str) -> Option<Slot> {
        Slot::ALL.iter().find(|(_, x)| *x == n).map(|x| x.0)
    }

    /// Whether the property runs along x (left, right, width, ...).
    pub fn horizontal(self) -> bool {
        matches!(self, Slot::Left | Slot::Right | Slot::Width | Slot::MinWidth | Slot::MaxWidth | Slot::MarginLeft | Slot::MarginRight)
    }
}

/// A property value with anchor functions in it, kept as written to be
/// resolved by layout ([`resolve_expr`]).
#[derive(Clone, Debug, PartialEq)]
pub struct AnchorExpr {
    pub value: Arc<Vec<CV>>,
    pub ctx: CtxKey,
}

/// What relative units in the expression resolve against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CtxKey {
    pub font_size: f32,
    pub root_font_size: f32,
    pub viewport: (f32, f32),
    pub line_height: f32,
    pub zoom: f32,
}

impl CtxKey {
    pub fn of(ctx: &Ctx) -> CtxKey {
        CtxKey { font_size: ctx.font_size, root_font_size: ctx.root_font_size, viewport: (ctx.viewport_width, ctx.viewport_height), line_height: ctx.line_height, zoom: ctx.zoom }
    }

    pub fn ctx(&self) -> Ctx {
        Ctx {
            font_size: self.font_size,
            root_font_size: self.root_font_size,
            viewport_width: self.viewport.0,
            viewport_height: self.viewport.1,
            container_width: self.viewport.0,
            container_height: self.viewport.1,
            line_height: self.line_height,
            ch: self.font_size * 0.5,
            ex: self.font_size * 0.5,
            zoom: self.zoom,
        }
    }
}

/// A reference to an anchor in an expression.
#[derive(Clone, Debug, PartialEq)]
pub enum AnchorRef<'a> {
    /// `anchor(name side)`: `side` is a keyword, or a fraction (0 to 1) along the axis.
    Edge { name: Option<&'a str>, side: EdgeSide },
    /// `anchor-size(name size)`; `None`: the property's own axis.
    Size { name: Option<&'a str>, size: Option<&'a str> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum EdgeSide {
    Keyword(String),
    Fraction(f32),
}

/// Resolve an expression: each function gives a length (px) through
/// `lookup`, or its fallback; `None` when a function cannot be resolved
/// and has no fallback (the declaration is then invalid at computed-value
/// time).
pub fn resolve_expr(expr: &AnchorExpr, lookup: &mut dyn FnMut(&AnchorRef) -> Option<f32>) -> Option<Length> {
    let ctx = expr.ctx.ctx();
    let v = replace(&expr.value, &ctx, lookup)?;
    crate::values::parse_length(&v, &ctx)
}

fn replace(values: &[CV], ctx: &Ctx, lookup: &mut dyn FnMut(&AnchorRef) -> Option<f32>) -> Option<Vec<CV>> {
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        out.push(match v {
            CV::Function { name, values: args } if is_anchor_fn(name) => {
                let size = name.eq_ignore_ascii_case("anchor-size");
                let parts = split_commas(args);
                let head = &parts[0];
                let fallback_only = size && parts.len() == 1 && head.len() == 1 && head[0].ident().is_none();
                let mut aname = None;
                let mut side = None;
                let mut sz = None;
                if !fallback_only {
                    for item in head {
                        match item {
                            CV::Token(Token::Ident(w)) if w.starts_with("--") => aname = Some(w.as_str()),
                            CV::Token(Token::Ident(w)) if size => sz = Some(w.as_str()),
                            CV::Token(Token::Ident(w)) => side = Some(EdgeSide::Keyword(w.to_ascii_lowercase())),
                            other => {
                                let pct = crate::values::parse_length(std::slice::from_ref(*other), ctx).map_or(0.0, |l| l.resolve(100.0));
                                side = Some(EdgeSide::Fraction(pct / 100.0));
                            }
                        }
                    }
                }
                let found = if fallback_only {
                    None
                } else if size {
                    lookup(&AnchorRef::Size { name: aname, size: sz })
                } else {
                    side.and_then(|s| lookup(&AnchorRef::Edge { name: aname, side: s }))
                };
                match found {
                    Some(px) => CV::Token(Token::Dimension(px, "px".into())),
                    None => {
                        let fb = if fallback_only { Some(head.clone()) } else { parts.get(1).cloned() };
                        let fb: Vec<CV> = fb?.into_iter().cloned().collect();
                        let inner = replace(&fb, ctx, lookup)?;
                        CV::Function { name: "calc".into(), values: inner }
                    }
                }
            }
            CV::Function { name, values } => CV::Function { name: name.clone(), values: replace(values, ctx, lookup)? },
            CV::Block { open, values } => CV::Block { open: *open, values: replace(values, ctx, lookup)? },
            other => other.clone(),
        });
    }
    Some(out)
}

/// One position option: an `@position-try` rule's declarations, or a
/// `position-area`, with tactics.
#[derive(Clone, Debug, PartialEq)]
pub struct TryOption {
    pub name: Option<Arc<str>>,
    pub declarations: Option<Arc<Vec<Declaration>>>,
    pub area: Option<Area>,
    pub tactics: Vec<Tactic>,
    /// The rule named was not found: the option is skipped.
    pub missing: bool,
}

/// The active `position-try-fallbacks` entry chosen by layout for an anchored
/// box, used to evaluate `@container anchored(fallback: ...)` queries.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum AppliedFallback {
    /// No fallback applied (base style is used).
    #[default]
    None,
    /// An `@position-try` name and/or `<try-tactic>` list was applied.
    Rule { name: Option<Arc<str>>, tactics: Vec<Tactic> },
    /// A `<position-area>` fallback was applied, with its resolved physical
    /// tracks `((x0, x1), (y0, y1))` and the anchored box's CB / own writing
    /// modes at layout time.
    Area {
        tracks: ((u8, u8), (u8, u8)),
        cb: (u8, bool),
        own: (u8, bool),
    },
}

/// A `<position-area-query>` inside `@container anchored(fallback: ...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AreaQuery {
    /// `any` or `any any`
    Any,
    /// Single keyword (unambiguous: other axis is `any`; ambiguous: repeated).
    Single(AreaKw),
    /// `any <kw>`
    AnyFirst(AreaKw),
    /// `<kw> any`
    AnySecond(AreaKw),
    /// Two concrete keywords.
    Pair(Area),
}

/// A parsed `fallback: <value>` query inside `@container anchored(...)`.
#[derive(Clone, Debug, PartialEq)]
pub enum AnchoredFallbackQuery {
    None,
    Rule { name: Option<String>, tactics: Vec<Tactic> },
    Area(AreaQuery),
}

fn parse_area_query(items: &[&CV]) -> Option<AreaQuery> {
    let words: Vec<&str> = items.iter().map(|v| v.ident()).collect::<Option<_>>()?;
    let is_any = |w: &str| w.eq_ignore_ascii_case("any");
    match words.as_slice() {
        [w] if is_any(w) => Some(AreaQuery::Any),
        [w] => {
            if w.eq_ignore_ascii_case("none") {
                return None;
            }
            Some(AreaQuery::Single(area_keyword(w)?))
        }
        [a, b] if is_any(a) && is_any(b) => Some(AreaQuery::Any),
        [a, b] if is_any(a) => {
            if b.eq_ignore_ascii_case("none") {
                return None;
            }
            Some(AreaQuery::AnyFirst(area_keyword(b)?))
        }
        [a, b] if is_any(b) => {
            if a.eq_ignore_ascii_case("none") {
                return None;
            }
            Some(AreaQuery::AnySecond(area_keyword(a)?))
        }
        _ => parse_area(items).map(AreaQuery::Pair),
    }
}

/// Parse the value part of `anchored(fallback: <value>)`.
pub fn parse_anchored_fallback_query(items: &[&CV]) -> Option<AnchoredFallbackQuery> {
    if items.is_empty() {
        return None;
    }
    if let [v] = items {
        if v.ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) {
            return Some(AnchoredFallbackQuery::None);
        }
    }
    if let Some(aq) = parse_area_query(items) {
        return Some(AnchoredFallbackQuery::Area(aq));
    }
    match parse_fallback(items)? {
        TryEntry::Rule { name, tactics } => Some(AnchoredFallbackQuery::Rule { name, tactics }),
        TryEntry::Area(a) => Some(AnchoredFallbackQuery::Area(AreaQuery::Pair(a))),
    }
}

/// Resolve an [`AreaQuery`] to optional physical `(x, y)` tracks (`None` = `any`).
pub fn area_query_tracks(q: AreaQuery, cb: (u8, bool), own: (u8, bool)) -> (Option<(u8, u8)>, Option<(u8, u8)>) {
    let axes = |(wm, rtl): (u8, bool)| -> [(usize, bool); 2] {
        match wm {
            1 | 4 => [(0, true), (1, rtl)],
            2 => [(0, false), (1, rtl)],
            3 => [(0, false), (1, !rtl)],
            _ => [(1, false), (0, rtl)],
        }
    };
    let (cba, owna) = (axes(cb), axes(own));
    let along = |a: [(usize, bool); 2], phys: usize| a.iter().find(|(p, _)| *p == phys).map_or(false, |x| x.1);
    let place = |k: AreaKw, default_axis: usize| -> (usize, bool) {
        match k.ax {
            Ax::PhysX => (0, false),
            Ax::PhysY => (1, false),
            Ax::X(o) => (0, along(if o { owna } else { cba }, 0)),
            Ax::Y(o) => (1, along(if o { owna } else { cba }, 1)),
            Ax::Block(o) => (if o { owna } else { cba })[0],
            Ax::Inline(o) => (if o { owna } else { cba })[1],
            Ax::Either(o) => (if o { owna } else { cba })[default_axis],
            Ax::Any => (cba[default_axis].0, false),
        }
    };
    let one_axis = |k: AreaKw, default_axis: usize| {
        let (p, rev) = place(k, default_axis);
        let (s, e) = k.side.tracks();
        let t = if rev && k.ax != Ax::Any { (2 - e, 2 - s) } else { (s, e) };
        if p == 0 { (Some(t), None) } else { (None, Some(t)) }
    };
    match q {
        AreaQuery::Any => (None, None),
        AreaQuery::Pair(a) => {
            let (x, y) = area_tracks(&a, cb, own);
            (Some(x), Some(y))
        }
        AreaQuery::Single(k) if !unambiguous(k.ax) => {
            let (x, y) = area_tracks(&Area { first: k, second: None }, cb, own);
            (Some(x), Some(y))
        }
        AreaQuery::Single(k) => one_axis(k, 0),
        AreaQuery::AnyFirst(k) => one_axis(k, 1),
        AreaQuery::AnySecond(k) => one_axis(k, 0),
    }
}

/// Whether `applied` matches a parsed `anchored(fallback: ...)` query.
pub fn matches_anchored_fallback(query: &AnchoredFallbackQuery, applied: &AppliedFallback) -> bool {
    match (query, applied) {
        (AnchoredFallbackQuery::None, AppliedFallback::None) => true,
        (
            AnchoredFallbackQuery::Rule { name: qn, tactics: qt },
            AppliedFallback::Rule { name: an, tactics: at },
        ) => qn.as_deref() == an.as_deref() && qt == at,
        (
            AnchoredFallbackQuery::Area(aq),
            AppliedFallback::Area { tracks: (ax, ay), cb, own },
        ) => {
            let (qx, qy) = area_query_tracks(*aq, *cb, *own);
            qx.is_none_or(|t| t == *ax) && qy.is_none_or(|t| t == *ay)
        }
        _ => false,
    }
}

/// What a box keeps of anchor positioning. Only boxes that use it have one.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct AnchorStyle {
    pub names: Vec<Arc<str>>,
    pub scope: Scope,
    pub position_anchor: PositionAnchor,
    pub area: Option<Area>,
    pub fallbacks: Vec<TryOption>,
    /// `position-try-order`: 0 normal, 1 most-width, 2 most-height,
    /// 3 most-block-size, 4 most-inline-size.
    pub order: u8,
    /// `position-visibility`: bit 0 anchor-valid, 1 anchor-visible, 2 no-overflow.
    pub visibility: u8,
    pub exprs: Vec<(Slot, AnchorExpr)>,
    /// `justify-self: anchor-center` and `align-self: anchor-center`.
    pub center: [bool; 2],
    /// Whether `unsafe` was specified with `anchor-center` on each axis.
    pub center_unsafe: [bool; 2],
    /// What the base style's own values for the properties the options may
    /// change are, as specified (for applying the options).
    pub ctx: Option<CtxKey>,
    /// The computed values of this module's properties, as text, for
    /// getComputedStyle (the ones the cascade set).
    pub texts: Vec<(&'static str, Arc<str>)>,
}

/// The properties whose computed values [`AnchorStyle::texts`] keeps.
pub const TEXT_PROPERTIES: [&str; 7] =
    ["anchor-name", "anchor-scope", "position-anchor", "position-area", "position-try-fallbacks", "position-try-order", "position-visibility"];

impl AnchorStyle {
    pub fn expr(&self, slot: Slot) -> Option<&AnchorExpr> {
        self.exprs.iter().find(|(s, _)| *s == slot).map(|x| &x.1)
    }

    /// Whether the box is positioned with anchors at all (as opposed to
    /// only being an anchor).
    pub fn positioned_by_anchor(&self) -> bool {
        self.area.is_some()
            || !self.exprs.is_empty()
            || self.center != [false, false]
            || !self.fallbacks.is_empty()
            || (self.visibility & 4 != 0)
            || matches!(self.position_anchor, PositionAnchor::Name(_) | PositionAnchor::Auto | PositionAnchor::MatchParent)
    }
}

thread_local! {
    /// The `@position-try` rules of the style sheets being applied, by name.
    static TRY_RULES: RefCell<HashMap<String, Arc<Vec<Declaration>>>> = RefCell::new(HashMap::new());
    /// The active `position-try-fallbacks` chosen by layout, per anchored node.
    static APPLIED_FALLBACKS: RefCell<HashMap<slop_html::NodeId, AppliedFallback>> = RefCell::new(HashMap::new());
}

/// Record the active fallbacks chosen by the latest anchor layout pass.
pub fn set_applied_fallbacks(map: HashMap<slop_html::NodeId, AppliedFallback>) {
    APPLIED_FALLBACKS.with(|r| *r.borrow_mut() = map);
}

/// Clear recorded active fallbacks (when a layout has no anchored elements).
pub fn clear_applied_fallbacks() {
    APPLIED_FALLBACKS.with(|r| r.borrow_mut().clear());
}

/// Look up the active fallback for `node` (defaults to `AppliedFallback::None`).
pub fn applied_fallback(node: slop_html::NodeId) -> AppliedFallback {
    APPLIED_FALLBACKS.with(|r| r.borrow().get(&node).cloned().unwrap_or(AppliedFallback::None))
}

/// Forget the `@position-try` rules (a new style pass starts).
pub fn clear_try_rules() {
    TRY_RULES.with(|r| r.borrow_mut().clear());
}

/// Record an `@position-try` rule; a later one of the same name wins.
pub fn add_try_rule(name: &str, declarations: &[Declaration]) {
    // Only the accepted properties count (§6.4); `!important` ones do not.
    let accepted: Vec<Declaration> = declarations.iter().filter(|d| !d.important && accepted_in_try(&d.name)).cloned().collect();
    TRY_RULES.with(|r| r.borrow_mut().insert(name.to_string(), Arc::new(accepted)));
}

/// The properties an `@position-try` rule may set.
pub fn accepted_in_try(name: &str) -> bool {
    INSETS.contains(&name)
        || SIZES.contains(&name)
        || is_margin(name)
        || matches!(name, "align-self" | "justify-self" | "place-self" | "position-anchor" | "position-area")
}

fn idents(values: &[CV]) -> Option<Vec<String>> {
    solid(values).iter().map(|v| v.ident().map(str::to_string)).collect()
}

fn dashed_list(values: &[CV]) -> Vec<Arc<str>> {
    split_commas(values)
        .into_iter()
        .filter_map(|part| match part.as_slice() {
            [v] => v.ident().filter(|w| w.starts_with("--")).map(Arc::from),
            _ => None,
        })
        .collect()
}

/// Read this module's properties from the winning declarations into
/// `style.anchor` (or leave it `None` when there is nothing to keep).
pub fn compute(spec: &crate::values::FastMap<&'static str, &[CV]>, s: &mut crate::ComputedStyle, parent: &crate::ComputedStyle, ctx: &Ctx) {
    let mut a = AnchorStyle { visibility: 2, ..AnchorStyle::default() };
    let mut any = false;
    let global = |v: &[CV]| -> Option<String> {
        match solid(v).as_slice() {
            [CV::Token(Token::Ident(w))] if crate::syntax::is_wide_keyword(w) => Some(w.to_ascii_lowercase()),
            _ => None,
        }
    };
    let from_parent = |v: &[CV]| global(v).as_deref() == Some("inherit");
    let parent_a = parent.anchor.as_deref();
    if let Some(v) = spec.get("anchor-name") {
        if from_parent(v) {
            a.names = parent_a.map(|p| p.names.clone()).unwrap_or_default();
        } else if global(v).is_none() {
            a.names = dashed_list(v);
        }
        any |= !a.names.is_empty();
    }
    if let Some(v) = spec.get("anchor-scope") {
        if from_parent(v) {
            a.scope = parent_a.map(|p| p.scope.clone()).unwrap_or_default();
        } else if global(v).is_none() {
            let items = solid(v);
            a.scope = match items.as_slice() {
                [x] if x.ident().is_some_and(|w| w.eq_ignore_ascii_case("all")) => Scope::All,
                [x] if x.ident().is_some_and(|w| w.eq_ignore_ascii_case("none")) => Scope::None,
                _ => Scope::Names(dashed_list(v)),
            };
        }
        any |= a.scope != Scope::None;
    }
    if let Some(v) = spec.get("position-anchor") {
        if from_parent(v) {
            a.position_anchor = parent_a.map(|p| p.position_anchor.clone()).unwrap_or_default();
        } else if let Some(w) = idents(v).filter(|w| w.len() == 1).map(|w| w[0].clone()) {
            a.position_anchor = match w.to_ascii_lowercase().as_str() {
                "none" => PositionAnchor::None,
                "auto" => PositionAnchor::Auto,
                "match-parent" => PositionAnchor::MatchParent,
                _ if w.starts_with("--") => PositionAnchor::Name(Arc::from(w.as_str())),
                _ => PositionAnchor::Normal,
            };
        }
        any |= a.position_anchor != PositionAnchor::Normal;
    }
    if let Some(v) = spec.get("position-area") {
        if from_parent(v) {
            a.area = parent_a.and_then(|p| p.area);
        } else if global(v).is_none() {
            a.area = parse_area(&solid(v));
        }
        any |= a.area.is_some();
    }
    if let Some(v) = spec.get("position-try-order") {
        if from_parent(v) {
            a.order = parent_a.map_or(0, |p| p.order);
        } else if let Some(w) = idents(v).filter(|w| w.len() == 1) {
            a.order = ORDERS.iter().position(|o| o.eq_ignore_ascii_case(&w[0])).unwrap_or(0) as u8;
        }
    }
    if let Some(v) = spec.get("position-visibility") {
        if from_parent(v) {
            a.visibility = parent_a.map_or(2, |p| p.visibility);
        } else if let Some(words) = idents(v) {
            if global(v).is_none() {
                a.visibility = words.iter().fold(0u8, |acc, w| acc | VISIBILITY.iter().position(|k| k.eq_ignore_ascii_case(w)).map_or(0, |i| 1 << i));
            }
        }
    }
    if let Some(v) = spec.get("position-try-fallbacks") {
        if from_parent(v) {
            a.fallbacks = parent_a.map(|p| p.fallbacks.clone()).unwrap_or_default();
        } else if global(v).is_none() {
            if let Some(list) = parse_fallbacks(&split_commas(v)) {
                a.fallbacks = list
                    .into_iter()
                    .map(|e| match e {
                        TryEntry::Area(area) => TryOption { name: None, declarations: None, area: Some(area), tactics: Vec::new(), missing: false },
                        TryEntry::Rule { name, tactics } => {
                            let decls = name.as_ref().and_then(|n| TRY_RULES.with(|r| r.borrow().get(n).cloned()));
                            TryOption {
                                missing: name.is_some() && decls.is_none(),
                                name: name.map(|n| Arc::from(n.as_str())),
                                declarations: decls,
                                area: None,
                                tactics,
                            }
                        }
                    })
                    .collect();
            }
        }
        any |= !a.fallbacks.is_empty();
    }
    for (side, prop) in [(0usize, "justify-self"), (1, "align-self")] {
        if let Some(v) = spec.get(prop) {
            let items = solid(v);
            if items.iter().any(|x| x.ident().is_some_and(|w| w.eq_ignore_ascii_case("anchor-center"))) {
                a.center[side] = true;
                a.center_unsafe[side] = items.iter().any(|x| x.ident().is_some_and(|w| w.eq_ignore_ascii_case("unsafe")));
                any = true;
            }
        }
    }
    for (slot, name) in Slot::ALL {
        if let Some(v) = spec.get(name) {
            if has_anchor_fn(v) {
                a.exprs.push((slot, AnchorExpr { value: Arc::new(v.to_vec()), ctx: CtxKey::of(ctx) }));
                // Until layout resolves it, the property is at its initial value.
                reset_slot(s, slot);
                any = true;
            }
        }
    }
    for name in TEXT_PROPERTIES {
        let Some(v) = spec.get(name) else { continue };
        let text = match global(v).as_deref() {
            Some("inherit") => parent_a.and_then(|p| p.texts.iter().find(|(n, _)| *n == name)).map(|t| t.1.clone()),
            Some(_) => None,
            None => crate::syntax::computed(name, v, ctx, s.color).map(|t| Arc::from(t.as_str())),
        };
        if let Some(t) = text {
            a.texts.push((name, t));
            any = true;
        }
    }
    a.ctx = Some(CtxKey::of(ctx));
    s.anchor = any.then(|| Arc::new(a));
}

/// Put a property back to its initial value.
pub fn reset_slot(s: &mut crate::ComputedStyle, slot: Slot) {
    use crate::Size;
    match slot {
        Slot::Top => s.top = Size::Auto,
        Slot::Right => s.right = Size::Auto,
        Slot::Bottom => s.bottom = Size::Auto,
        Slot::Left => s.left = Size::Auto,
        Slot::Width => s.width = Size::Auto,
        Slot::Height => s.height = Size::Auto,
        Slot::MinWidth => {
            s.min_width = Length::ZERO;
            s.min_width_auto = true;
        }
        Slot::MinHeight => {
            s.min_height = Length::ZERO;
            s.min_height_auto = true;
        }
        Slot::MaxWidth => s.max_width = Size::Auto,
        Slot::MaxHeight => s.max_height = Size::Auto,
        Slot::MarginTop => s.margin[0] = Size::Len(Length::ZERO),
        Slot::MarginRight => s.margin[1] = Size::Len(Length::ZERO),
        Slot::MarginBottom => s.margin[2] = Size::Len(Length::ZERO),
        Slot::MarginLeft => s.margin[3] = Size::Len(Length::ZERO),
    }
}

/// Set a property to a resolved length (`None`: its initial value).
pub fn set_slot(s: &mut crate::ComputedStyle, slot: Slot, value: Option<Length>) {
    use crate::Size;
    let Some(l) = value else { return reset_slot(s, slot) };
    match slot {
        Slot::Top => s.top = Size::Len(l),
        Slot::Right => s.right = Size::Len(l),
        Slot::Bottom => s.bottom = Size::Len(l),
        Slot::Left => s.left = Size::Len(l),
        Slot::Width => s.width = Size::Len(l),
        Slot::Height => s.height = Size::Len(l),
        Slot::MinWidth => {
            s.min_width = l;
            s.min_width_auto = false;
        }
        Slot::MinHeight => {
            s.min_height = l;
            s.min_height_auto = false;
        }
        Slot::MaxWidth => s.max_width = Size::Len(l),
        Slot::MaxHeight => s.max_height = Size::Len(l),
        Slot::MarginTop => s.margin[0] = Size::Len(l),
        Slot::MarginRight => s.margin[1] = Size::Len(l),
        Slot::MarginBottom => s.margin[2] = Size::Len(l),
        Slot::MarginLeft => s.margin[3] = Size::Len(l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(p: &str, v: &str) -> Option<String> {
        let decls = slop_css::parser::parse_declarations(&format!("{p}: {v}"));
        decls.first().and_then(|d| crate::syntax::canonical(p, &d.value))
    }

    #[test]
    fn anchor_functions_parse_and_serialize() {
        assert_eq!(canon("top", "anchor(--foo top)").as_deref(), Some("anchor(--foo top)"));
        assert_eq!(canon("top", "anchor(top --foo, 1px)").as_deref(), Some("anchor(--foo top, 1px)"));
        assert_eq!(canon("top", "anchor(50%)").as_deref(), Some("anchor(50%)"));
        assert_eq!(canon("top", "anchor(--foo left, 0)").as_deref(), Some("anchor(--foo left, 0px)"));
        assert_eq!(canon("top", "calc(anchor(--foo left, 0))").as_deref(), Some("anchor(--foo left, 0px)"));
        assert_eq!(canon("top", "calc(anchor(--foo left, 1px) + 10%)").as_deref(), Some("calc(10% + anchor(--foo left, 1px))"));
        assert_eq!(
            canon("top", "calc((anchor(--foo top) + anchor(--bar bottom)) / 2)").as_deref(),
            Some("calc(0.5 * (anchor(--foo top) + anchor(--bar bottom)))")
        );
        assert_eq!(canon("width", "anchor-size()").as_deref(), Some("anchor-size()"));
        assert_eq!(canon("width", "anchor-size(10px)").as_deref(), Some("anchor-size(10px)"));
        assert_eq!(canon("width", "anchor-size(width --foo, 50%)").as_deref(), Some("anchor-size(--foo width, 50%)"));
        assert_eq!(canon("margin-top", "anchor(--foo top)"), None);
        assert_eq!(canon("height", "anchor(--foo top)"), None);
        assert_eq!(canon("top", "anchor(--foo, top)"), None);
        assert_eq!(canon("top", "anchor(--foo top, 1)"), None);
        assert_eq!(canon("top", "anchor(foo top)"), None);
        assert_eq!(canon("width", "anchor-size(, 10px)"), None);
        assert_eq!(canon("width", "anchor-size(--foo width, anchor(--bar top))"), None);
        assert_eq!(canon("top", "calc(anchor(--foo top, 1) + 1px)"), None);
        assert!(canon("top", "min(100px, 10%, anchor(--foo top), anchor(--bar bottom))").is_some());
    }

    #[test]
    fn position_area_serializes() {
        assert_eq!(canon("position-area", "top left").as_deref(), Some("left top"));
        assert_eq!(canon("position-area", "left span-all").as_deref(), Some("left"));
        assert_eq!(canon("position-area", "center top").as_deref(), Some("center top"));
        assert_eq!(canon("position-area", "top center").as_deref(), Some("center top"));
        assert_eq!(canon("position-area", "inline-start block-end").as_deref(), Some("block-end inline-start"));
        assert_eq!(canon("position-area", "start span-all").as_deref(), Some("start span-all"));
        assert_eq!(canon("position-area", "center center").as_deref(), Some("center"));
        assert_eq!(canon("position-area", "left right"), None);
        assert_eq!(canon("position-area", "none none"), None);
        assert_eq!(canon("position-area", "left inline-start"), None);
    }

    #[test]
    fn position_area_tracks() {
        let area = |v: &str| {
            let decls = slop_css::parser::parse_declarations(&format!("position-area: {v}"));
            parse_area(&solid(&decls[0].value)).unwrap()
        };
        assert_eq!(area_tracks(&area("top left"), (0, false), (0, false)), ((0, 0), (0, 0)));
        assert_eq!(area_tracks(&area("bottom"), (0, false), (0, false)), ((0, 2), (2, 2)));
        assert_eq!(area_tracks(&area("span-right"), (0, false), (0, false)), ((1, 2), (0, 2)));
        assert_eq!(area_tracks(&area("start"), (0, true), (0, true)), ((2, 2), (0, 0)));
        assert_eq!(area_tracks(&area("center"), (0, false), (0, false)), ((1, 1), (1, 1)));
        // vertical-rl: block-end is the left column.
        assert_eq!(area_tracks(&area("block-end center"), (1, false), (1, false)), ((0, 0), (1, 1)));
    }

    #[test]
    fn fallbacks_serialize() {
        assert_eq!(canon("position-try-fallbacks", "flip-inline --foo").as_deref(), Some("--foo flip-inline"));
        assert_eq!(canon("position-try-fallbacks", "top left").as_deref(), Some("left top"));
        assert_eq!(canon("position-try-fallbacks", "flip-block flip-block"), None);
        assert_eq!(canon("position-try-fallbacks", "--foo left"), None);
        assert_eq!(canon("position-try-fallbacks", "flip-inline --bar flip-block"), None);
        assert_eq!(canon("position-try", "normal --foo").as_deref(), Some("--foo"));
        assert_eq!(canon("position-try", "most-width none").as_deref(), Some("most-width none"));
        assert_eq!(canon("position-try", "flip-block most-height"), None);
        assert_eq!(canon("position-visibility", "no-overflow anchor-valid").as_deref(), Some("anchor-valid no-overflow"));
        assert_eq!(canon("position-visibility", "always anchor-valid"), None);
    }

    #[test]
    fn anchor_calc_math_and_anchor_center_computed() {
        assert!(canon("top", "calc(anchor(--a bottom) + 10px)").is_some());
        assert!(canon("width", "clamp(10px, anchor-size(--a width), 200px)").is_some());
        assert!(canon("height", "max(anchor-size(--a height, 20px), 50px)").is_some());

        let doc = slop_html::parse("<style>#t { align-self: anchor-center; justify-self: safe anchor-center; }</style><div id=t></div>");
        let sheets: Vec<crate::AuthorSheet> = doc
            .descendants(slop_html::Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| crate::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let env = slop_css::media::MediaEnv { width: 800.0, height: 600.0, device_pixel_ratio: 1.0 };
        let map = crate::style_document(&doc, &sheets, &env);
        let t = doc
            .descendants(slop_html::Document::ROOT)
            .find(|&n| doc.element(n).is_some_and(|e| e.attr("id") == Some("t")))
            .unwrap();
        let st = map.nodes[t].as_deref().unwrap();
        assert_eq!(crate::cssom::css_value(st, "align-self").as_deref(), Some("anchor-center"));
        assert_eq!(crate::cssom::css_value(st, "justify-self").as_deref(), Some("safe anchor-center"));
        assert_eq!(st.align_self, Some(crate::Align::Center));
    }
}
