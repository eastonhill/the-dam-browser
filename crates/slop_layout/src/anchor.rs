//! CSS Anchor Positioning 1 in layout: finding each anchored box's anchors
//! and turning `anchor()`, `anchor-size()`, `position-area`,
//! `anchor-center` and the position options into plain insets, sizes and
//! alignment.
//!
//! Layout runs as usual first, with the anchor functions at their initial
//! values. The boxes it gives are where the anchors are; each anchored
//! box gets a style with everything resolved against them, and the page
//! is laid out again with those styles. That repeats while the resolved
//! values change (an anchored box that is itself an anchor), and to try
//! the next position option of a box that overflows (§6.5), up to a few
//! rounds. Absolutely positioned boxes do not move anything in flow, so
//! the anchors stay put between rounds.

use crate::{LayoutResult, Resources, Viewport};
use slop_gfx::FontLibrary;
use slop_html::{Document, NodeId};
use slop_style::anchor::{AnchorExpr, AnchorRef, AnchorStyle, AppliedFallback, Area, EdgeSide, PositionAnchor, Scope, Slot, Tactic};
use slop_style::values::Length;
use slop_style::{Align, ComputedStyle, Size, StyleMap};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// The most layout rounds one layout may take.
const MAX_ROUNDS: usize = 16;

type Rect = [f32; 4];

/// Whether any element of the document is positioned with anchors.
pub(crate) fn any(doc: &Document, styles: &StyleMap) -> bool {
    styles.iter().enumerate().any(|(n, s)| {
        s.as_ref().is_some_and(|s| s.is_out_of_flow() && s.anchor.as_ref().is_some_and(|a| a.positioned_by_anchor()) && doc.element(n).is_some())
    })
}

/// Where each element's border box is, in page coordinates (fixed boxes
/// moved by the page's scroll).
struct Geometry {
    rects: HashMap<NodeId, Rect>,
    /// The transforms boxes are drawn through (document space).
    transforms: HashMap<NodeId, [f32; 16]>,
    /// Scrollable overflow past each scroll container's padding box.
    overflow_x: HashMap<NodeId, f32>,
    overflow_y: HashMap<NodeId, f32>,
    /// Baked scroll offsets applied during layout.
    baked_scroll: HashMap<NodeId, crate::ScrollOffset>,
}

impl Geometry {
    fn of(result: &LayoutResult, scroll_y: f32) -> Geometry {
        let mut rects: HashMap<NodeId, Rect> = HashMap::new();
        let mut transforms: HashMap<NodeId, [f32; 16]> = HashMap::new();
        for b in result.boxes.iter().chain(&result.fixed_boxes) {
            if let Some(t) = &b.transform {
                transforms.entry(b.node).or_insert(t.matrix);
            }
        }
        let mut add = |node: NodeId, r: Rect, fragment: bool| {
            match rects.get_mut(&node) {
                Some(old) if fragment => {
                    let x0 = old[0].min(r[0]);
                    let y0 = old[1].min(r[1]);
                    let x1 = (old[0] + old[2]).max(r[0] + r[2]);
                    let y1 = (old[1] + old[3]).max(r[1] + r[3]);
                    *old = [x0, y0, x1 - x0, y1 - y0];
                }
                Some(_) => {}
                None => {
                    rects.insert(node, r);
                }
            }
        };
        for b in &result.boxes {
            let [x, y, w, h] = b.unclipped;
            add(b.node, [x + result.scroll_x, y, w, h], b.fragment);
        }
        for b in &result.fixed_boxes {
            let [x, y, w, h] = b.unclipped;
            add(b.node, [x + result.scroll_x, y + scroll_y, w, h], b.fragment);
        }
        Geometry {
            rects,
            transforms,
            overflow_x: result.overflow_x.clone(),
            overflow_y: result.overflow_y.clone(),
            baked_scroll: result.baked_scroll.clone(),
        }
    }

    /// An anchor's box as its containing block's content sees it: through
    /// the transforms between them (the anchor's bounding box).
    fn anchor_rect(&self, an: NodeId, cb: Option<NodeId>, transformed: bool) -> Option<Rect> {
        let r = *self.rects.get(&an)?;
        if !transformed {
            return Some(r);
        }
        let Some(m) = self.transforms.get(&an) else { return Some(r) };
        let outer = cb.and_then(|c| self.transforms.get(&c));
        if outer == Some(m) {
            return Some(r);
        }
        let map = |m: &[f32; 16], x: f32, y: f32| {
            let w = m[3] * x + m[7] * y + m[15];
            let w = if w.abs() > 1e-6 { w } else { 1.0 };
            ((m[0] * x + m[4] * y + m[12]) / w, (m[1] * x + m[5] * y + m[13]) / w)
        };
        let corners = [(r[0], r[1]), (r[0] + r[2], r[1]), (r[0], r[1] + r[3]), (r[0] + r[2], r[1] + r[3])];
        let mut pts: Vec<(f32, f32)> = corners.iter().map(|&(x, y)| map(m, x, y)).collect();
        // Back into the containing block's own space (2D part).
        if let Some(o) = outer {
            let (a, b, c, d, e, f) = (o[0], o[1], o[4], o[5], o[12], o[13]);
            let det = a * d - b * c;
            if det.abs() > 1e-9 {
                pts = pts.iter().map(|&(x, y)| ((d * (x - e) - c * (y - f)) / det, (-b * (x - e) + a * (y - f)) / det)).collect();
            }
        }
        let x0 = pts.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
        let y0 = pts.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
        let x1 = pts.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
        let y1 = pts.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
        Some([x0, y0, x1 - x0, y1 - y0])
    }
}

/// What one round decided for one anchored box.
#[derive(Clone)]
struct Placed {
    style: Rc<ComputedStyle>,
    /// The style getComputedStyle reads.
    computed: Rc<ComputedStyle>,
    /// The room to centre in, per axis, for anchor-center.
    rooms: [Option<Rect>; 2],
    /// Laid out to measure its size for anchor-center.
    measuring: bool,
    /// The inset-modified containing block (page coordinates), to check
    /// for overflow.
    imcb: Rect,
    /// The resolved values, to see when rounds stop changing anything.
    key: Vec<f32>,
    /// The active fallback option chosen for `@container anchored(fallback: ...)`.
    applied_fallback: AppliedFallback,
    /// Whether `position-visibility` hid this box.
    hidden: bool,
}

/// Anchored boxes' margin-box sizes (x, y), measured in the rooms
/// they are centred in, for `anchor-center`.
type Measured = HashMap<NodeId, ([Option<Rect>; 2], [f32; 2])>;

fn same_rooms(a: &[Option<Rect>; 2], b: &[Option<Rect>; 2]) -> bool {
    a.iter().zip(b).all(|(x, y)| match (x, y) {
        (Some(x), Some(y)) => x.iter().zip(y).all(|(p, q)| (p - q).abs() < 0.01),
        (None, None) => true,
        _ => false,
    })
}

/// Insets that put the box's margin box (`size`, when known) centred over
/// the anchor in one axis, shifted to stay within `room` as far as it
/// fits; unknown, the room itself, to measure the box in.
#[allow(clippy::too_many_arguments)]
fn center_axis(s: &mut ComputedStyle, horizontal: bool, ar: Rect, cb: Rect, room: Rect, size: Option<f32>, cb_wm: u8, cb_rtl: bool, is_unsafe: bool) {
    let (i, len) = if horizontal { (0, 2) } else { (1, 3) };
    let rev = axis_reversed(cb_wm, cb_rtl, horizontal);
    let (start, end) = match size {
        Some(sz) => {
            let c = ar[i] + ar[len] / 2.0;
            let mut pos = c - sz / 2.0;
            if !is_unsafe {
                if sz <= room[len] {
                    pos = pos.min(room[i] + room[len] - sz).max(room[i]);
                } else if rev {
                    pos = room[i] + room[len] - sz;
                } else {
                    pos = room[i];
                }
            }
            (pos - cb[i], cb[i] + cb[len] - pos - sz)
        }
        None => (room[i] - cb[i], cb[i] + cb[len] - room[i] - room[len]),
    };
    let px = |v: f32| Size::Len(Length::px(v));
    let (m0, m1) = if horizontal { (3, 1) } else { (0, 2) };
    for m in [m0, m1] {
        if s.margin[m].is_auto() {
            s.margin[m] = Size::Len(Length::ZERO);
        }
    }
    if horizontal {
        s.left = px(start);
        s.right = px(end);
    } else {
        s.top = px(start);
        s.bottom = px(end);
    }
    if horizontal == (cb_wm == 0) {
        s.justify_self = Some(Align::Start);
        s.justify_self_normal = false;
    } else {
        s.align_self = Some(Align::Start);
        s.align_self_normal = false;
    }
}

/// Each anchored box's position options and which one it is on.
struct Trying {
    /// Options in the order tried: 0 is the base style, then the
    /// fallbacks (indices into `AnchorStyle::fallbacks`, plus one).
    order: Vec<usize>,
    at: usize,
    /// All options overflowed: back on the base style, for good.
    settled: bool,
    /// Final option overflows and `position-visibility: no-overflow` is set.
    hide_overflow: bool,
}

/// Lay out with anchor positioning resolved; `first` is the layout with
/// the anchor functions left at their initial values.
pub(crate) fn resolve(
    doc: &Document,
    styles: &StyleMap,
    fonts: &mut FontLibrary,
    viewport: Viewport,
    resources: &Resources,
    first: LayoutResult,
    layout: fn(&Document, &StyleMap, &mut FontLibrary, Viewport, &Resources) -> LayoutResult,
) -> LayoutResult {
    let anchored: Vec<NodeId> = styles
        .iter()
        .enumerate()
        .filter(|(n, s)| s.as_ref().is_some_and(|s| s.is_out_of_flow() && s.anchor.as_ref().is_some_and(|a| a.positioned_by_anchor())) && doc.element(*n).is_some())
        .map(|(n, _)| n)
        .collect();
    let scroll_y = resources.scroll.get(&Document::ROOT).map_or(0.0, |s| s.y);
    let ctx = Ctx { doc, styles, viewport, scroll_y, parents: HashMap::new() };
    let mut trying: HashMap<NodeId, Trying> = HashMap::new();
    let mut result = first;
    let mut last_keys: HashMap<NodeId, Vec<f32>> = HashMap::new();
    let mut measured: Measured = HashMap::new();
    let mut hidden_nodes: HashSet<NodeId> = HashSet::new();
    let mut last_applied: HashMap<NodeId, AppliedFallback> = HashMap::new();
    for round in 0..MAX_ROUNDS {
        let geo = Geometry::of(&result, scroll_y);
        let mut placed: HashMap<NodeId, Placed> = HashMap::new();
        for &e in &anchored {
            let Some(style) = styles[e].clone() else { continue };
            // A box that has none is not rendered (or not yet laid out).
            if !geo.rects.contains_key(&e) {
                continue;
            }
            let a = style.anchor.clone().unwrap_or_default();
            let t = trying.entry(e).or_insert_with(|| Trying {
                order: option_order(&ctx, e, &style, &a, &geo),
                at: 0,
                settled: false,
                hide_overflow: false,
            });
            let option = t.order.get(t.at).copied().unwrap_or(0);
            if let Some(p) = ctx.place(e, &style, &a, option, &geo, &measured, t.hide_overflow, &hidden_nodes) {
                placed.insert(e, p);
            }
        }
        let keys: HashMap<NodeId, Vec<f32>> = placed.iter().map(|(n, p)| (*n, p.key.clone())).collect();
        last_applied = placed.iter().map(|(n, p)| (*n, p.applied_fallback.clone())).collect();
        if round > 0 && keys == last_keys {
            break;
        }
        last_keys = keys;
        hidden_nodes = placed.iter().filter(|(_, p)| p.hidden).map(|(n, _)| *n).collect();
        let overrides: HashMap<NodeId, Rc<ComputedStyle>> = placed.iter().map(|(n, p)| (*n, p.style.clone())).collect();
        let map = styles.with_overrides(&overrides);
        result = layout(doc, &map, fonts, viewport, resources);
        result.anchored.extend(placed.iter().map(|(n, p)| (*n, p.computed.clone())));
        // A box that overflows its inset-modified containing block tries
        // its next option (§6.5); when none fits, it goes back to the base.
        let geo = Geometry::of(&result, scroll_y);
        let mut next = false;
        for (e, p) in &placed {
            if p.measuring {
                if let Some(r) = geo.rects.get(e) {
                    let m = margin_box(*r, &p.style, p.imcb);
                    measured.insert(*e, (p.rooms, [m[2], m[3]]));
                    next = true;
                }
            }
        }
        for (e, p) in &placed {
            let Some(t) = trying.get_mut(e) else { continue };
            if p.measuring {
                continue;
            }
            let fits = geo.rects.get(e).is_some_and(|r| fits(&margin_box(*r, &p.style, p.imcb), p.imcb));
            if std::env::var_os("SLOP_DEBUG_ANCHOR").is_some() {
                eprintln!("anchor: round {round} node {e} option {} of {:?}: rect {:?} imcb {:?} fits {fits}", t.at, t.order, geo.rects.get(e), p.imcb);
            }
            if !t.settled && t.order.len() > 1 {
                if !fits {
                    if t.at + 1 < t.order.len() {
                        t.at += 1;
                    } else {
                        t.at = t.order.iter().position(|&o| o == 0).unwrap_or(0);
                        t.settled = true;
                        if p.style.anchor.as_ref().is_some_and(|a| a.visibility & 4 != 0) {
                            t.hide_overflow = true;
                        }
                    }
                    next = true;
                }
            } else if !fits && !t.hide_overflow && p.style.anchor.as_ref().is_some_and(|a| a.visibility & 4 != 0) {
                t.hide_overflow = true;
                t.settled = true;
                next = true;
            }
        }
        if next {
            // Force another round.
            last_keys.clear();
        }
    }
    slop_style::anchor::set_applied_fallbacks(last_applied);
    result
}

fn margin_box(r: Rect, s: &ComputedStyle, imcb: Rect) -> Rect {
    let m = |i: usize| match &s.margin[i] {
        Size::Len(l) => l.resolve(imcb[2]),
        Size::Auto => 0.0,
    };
    [r[0] - m(3), r[1] - m(0), r[2] + m(1) + m(3), r[3] + m(0) + m(2)]
}

fn fits(r: &Rect, cb: Rect) -> bool {
    const EPS: f32 = 0.5;
    cb[2] >= 0.0
        && cb[3] >= 0.0
        && r[0] >= cb[0] - EPS
        && r[1] >= cb[1] - EPS
        && r[0] + r[2] <= cb[0] + cb[2] + EPS
        && r[1] + r[3] <= cb[1] + cb[3] + EPS
}

/// The order a box tries its options in: the base, then the fallbacks,
/// sorted by `position-try-order` (stable, the largest first).
fn option_order(ctx: &Ctx, e: NodeId, style: &Rc<ComputedStyle>, a: &AnchorStyle, geo: &Geometry) -> Vec<usize> {
    let mut list: Vec<usize> = std::iter::once(0).chain((0..a.fallbacks.len()).filter(|&i| !a.fallbacks[i].missing).map(|i| i + 1)).collect();
    if a.order != 0 && list.len() > 1 {
        let fixed = style.position == slop_style::Position::Fixed;
        let cb_node = ctx.containing_block(e, fixed);
        let cb_wm = match cb_node.and_then(|n| ctx.style(n)) {
            Some(s) => s.writing_mode,
            None => ctx.doc.document_element().and_then(|r| ctx.style(r)).map_or(0, |s| s.writing_mode),
        };
        let vertical = cb_wm != 0;
        let empty_measured = HashMap::new();
        let empty_hidden = HashSet::new();
        let measure = |o: usize| -> f32 {
            let Some(p) = ctx.place(e, style, a, o, geo, &empty_measured, false, &empty_hidden) else { return 0.0 };
            let [_, _, w, h] = p.imcb;
            match (a.order, vertical) {
                (1, _) | (3, true) | (4, false) => w,
                _ => h,
            }
        };
        let sizes: Vec<(usize, f32)> = list.iter().map(|&o| (o, measure(o))).collect();
        let mut sorted = sizes;
        sorted.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap_or(std::cmp::Ordering::Equal));
        list = sorted.into_iter().map(|x| x.0).collect();
    }
    list
}

struct Ctx<'a> {
    doc: &'a Document,
    styles: &'a StyleMap,
    viewport: Viewport,
    scroll_y: f32,
    #[allow(dead_code)]
    parents: HashMap<NodeId, NodeId>,
}

/// What the work on one box's style holds: the style being changed and
/// its anchor data (both copies).
struct Work {
    s: ComputedStyle,
    a: AnchorStyle,
    /// Tactics applied to `position-area` in order.
    tactics: Vec<Tactic>,
}

impl<'a> Ctx<'a> {
    fn style(&self, n: NodeId) -> Option<&'a Rc<ComputedStyle>> {
        self.styles.get(n).and_then(Option::as_ref)
    }

    fn parent(&self, n: NodeId) -> Option<NodeId> {
        self.doc.flat_parent(n)
    }

    /// The tree root (shadow root or `Document::ROOT`) containing `n`.
    fn tree_root(&self, mut n: NodeId) -> NodeId {
        while let Some(p) = self.doc.parent(n) {
            if self.doc.is_shadow_root(p) {
                return p;
            }
            n = p;
        }
        Document::ROOT
    }

    /// Whether an `anchor-name` on `anchor` is visible to `e` across shadow tree scopes.
    fn anchor_tree_visible(&self, anchor: NodeId, e: NodeId) -> bool {
        let tr_a = self.tree_root(anchor);
        let in_outer_of = |start: NodeId| -> bool {
            let mut cur = self.tree_root(start);
            loop {
                if cur == tr_a {
                    return true;
                }
                if cur == Document::ROOT {
                    return false;
                }
                match self.doc.parent(cur) {
                    Some(host) => cur = self.tree_root(host),
                    None => return false,
                }
            }
        };
        in_outer_of(e) || self.doc.flat_parent(e).is_some_and(in_outer_of)
    }

    fn shadow_including_walk(&self, root: NodeId, out: &mut Vec<NodeId>) {
        out.push(root);
        if let Some(sr) = self.doc.shadow_root(root) {
            for &c in self.doc.children(sr) {
                self.shadow_including_walk(c, out);
            }
        }
        for &c in self.doc.children(root) {
            self.shadow_including_walk(c, out);
        }
    }

    /// Whether a CSS transform applies to `n` or an ancestor below `cb`.
    fn transformed_between(&self, mut n: NodeId, cb: Option<NodeId>) -> bool {
        loop {
            if Some(n) == cb {
                return false;
            }
            if self.style(n).is_some_and(|s| s.has_transform()) {
                return true;
            }
            match self.parent(n) {
                Some(p) => n = p,
                None => return false,
            }
        }
    }

    fn is_ancestor(&self, a: NodeId, mut n: NodeId) -> bool {
        while let Some(p) = self.parent(n) {
            if p == a {
                return true;
            }
            n = p;
        }
        false
    }

    /// The element whose padding box is `e`'s containing block, or `None`
    /// for the initial containing block (absolute) or the viewport (fixed).
    fn containing_block(&self, e: NodeId, fixed: bool) -> Option<NodeId> {
        let mut n = e;
        while let Some(p) = self.parent(n) {
            n = p;
            if self.doc.element(p).is_none() {
                continue;
            }
            let Some(s) = self.style(p) else { continue };
            let for_fixed = s.has_transform() || s.perspective.is_some() || s.preserve_3d || s.has_filter || s.filter.is_some() || s.contain_paint || s.contain_layout || s.will_change_cb;
            if for_fixed || (!fixed && (s.is_positioned() || s.will_change_abspos_cb)) {
                return Some(p);
            }
        }
        None
    }

    /// A containing block's rectangle (page coordinates).
    fn cb_rect(&self, cb: Option<NodeId>, fixed: bool, geo: &Geometry) -> Option<Rect> {
        match cb {
            Some(n) => {
                let r = *geo.rects.get(&n)?;
                let s = self.style(n)?;
                let b = s.border_width;
                Some([r[0] + b[3], r[1] + b[0], (r[2] - b[1] - b[3]).max(0.0), (r[3] - b[0] - b[2]).max(0.0)])
            }
            None if fixed => Some([0.0, self.scroll_y, self.viewport.width, self.viewport.height]),
            None => Some([0.0, 0.0, self.viewport.width, self.viewport.height]),
        }
    }

    /// Tree order: the number of `n` in a walk of the flat tree.
    fn precedes(&self, a: NodeId, b: NodeId) -> bool {
        // Ancestors of `b` come first; otherwise compare paths from the root.
        if self.is_ancestor(a, b) {
            return true;
        }
        if self.is_ancestor(b, a) {
            return false;
        }
        let path = |mut n: NodeId| {
            let mut v = vec![n];
            while let Some(p) = self.parent(n) {
                v.push(p);
                n = p;
            }
            v.reverse();
            v
        };
        let (pa, pb) = (path(a), path(b));
        let common = pa.iter().zip(&pb).take_while(|(x, y)| x == y).count();
        let (Some(&ca), Some(&cb)) = (pa.get(common), pb.get(common)) else { return false };
        let parent = pa[common - 1];
        let pos_in = |list: &[NodeId], x: NodeId| list.iter().position(|&k| k == x);
        let kids = self.doc.children(parent);
        if let (Some(ia), Some(ib)) = (pos_in(kids, ca), pos_in(kids, cb)) {
            return ia < ib;
        }
        if let Some(sr) = self.doc.shadow_root(parent) {
            let skids = self.doc.children(sr);
            if let (Some(ia), Some(ib)) = (pos_in(skids, ca), pos_in(skids, cb)) {
                return ia < ib;
            }
        }
        if let Some(hp) = self.doc.parent(ca) {
            if self.doc.parent(cb) == Some(hp) {
                let hkids = self.doc.children(hp);
                if let (Some(ia), Some(ib)) = (pos_in(hkids, ca), pos_in(hkids, cb)) {
                    return ia < ib;
                }
            }
        }
        ca < cb
    }

    /// The nearest inclusive ancestor of `node` that scopes `name` via `anchor-scope`.
    fn scope_of(&self, node: NodeId, name: &str) -> Option<NodeId> {
        let mut n = Some(node);
        while let Some(x) = n {
            if let Some(a) = self.style(x).and_then(|s| s.anchor.as_deref()) {
                let scoped = match &a.scope {
                    Scope::None => false,
                    Scope::All => true,
                    Scope::Names(list) => list.iter().any(|l| &**l == name),
                };
                if scoped {
                    return Some(x);
                }
            }
            n = self.parent(x);
        }
        None
    }

    /// Whether `anchor` is an acceptable anchor element for `e` (§2.3).
    fn acceptable(&self, anchor: NodeId, e: NodeId, e_fixed: bool, cb: Option<NodeId>, name: Option<&str>) -> bool {
        if anchor == e || self.is_ancestor(e, anchor) {
            return false;
        }
        // A descendant of the containing block (any element is, of the
        // initial containing block and the viewport).
        if let Some(c) = cb {
            if !self.is_ancestor(c, anchor) {
                return false;
            }
        }
        // Laid out before `e`: the anchor and the positioned boxes between
        // it and the containing block are in flow, or come first.
        let mut n = anchor;
        loop {
            if let Some(s) = self.style(n) {
                if s.is_out_of_flow() && !self.precedes(n, e) {
                    let _ = e_fixed;
                    return false;
                }
            }
            match self.parent(n) {
                Some(p) if Some(p) != cb => n = p,
                _ => break,
            }
        }
        // anchor-scope: `anchor` and `e` must be in the same scope for `name` (§2.2).
        if let Some(name) = name {
            if self.scope_of(anchor, name) != self.scope_of(e, name) {
                return false;
            }
        }
        true
    }

    /// The element that `anchor-name: name` names for `e` (§2.3): the
    /// nearest acceptable ancestor of that name, or else the last one in
    /// tree order.
    fn named(&self, name: &str, e: NodeId, fixed: bool, cb: Option<NodeId>, geo: &Geometry) -> Option<NodeId> {
        let has = |n: NodeId| self.style(n).and_then(|s| s.anchor.as_deref()).is_some_and(|a| a.names.iter().any(|x| &**x == name));
        let mut p = self.parent(e);
        while let Some(x) = p {
            if has(x) && geo.rects.contains_key(&x) && self.anchor_tree_visible(x, e) && self.acceptable(x, e, fixed, cb, Some(name)) {
                return Some(x);
            }
            p = self.parent(x);
        }
        let mut nodes = Vec::new();
        self.shadow_including_walk(Document::ROOT, &mut nodes);
        let mut found = None;
        for n in nodes {
            if has(n) && geo.rects.contains_key(&n) && self.anchor_tree_visible(n, e) && self.acceptable(n, e, fixed, cb, Some(name)) {
                found = Some(n);
            }
        }
        found
    }

    /// The implicit anchor: the element that shows `e` as a popover
    /// (`popovertarget`, `commandfor`), or `e`'s `anchor` attribute.
    fn implicit(&self, e: NodeId) -> Option<NodeId> {
        let el = self.doc.element(e)?;
        if let Some(id) = el.attr("anchor") {
            return self.by_id(id);
        }
        let id = el.attr("id")?;
        self.doc.descendants(Document::ROOT).find(|&n| {
            self.doc.element(n).is_some_and(|x| x.attr("popovertarget") == Some(id) || (x.attr("commandfor") == Some(id) && x.attr("command").is_some_and(|c| c.contains("popover"))))
        })
    }

    fn by_id(&self, id: &str) -> Option<NodeId> {
        self.doc.descendants(Document::ROOT).find(|&n| self.doc.element(n).is_some_and(|x| x.attr("id") == Some(id)))
    }

    /// The default anchor of `e` (§2.4).
    fn default_anchor(&self, e: NodeId, a: &AnchorStyle, fixed: bool, cb: Option<NodeId>, geo: &Geometry, depth: usize) -> Option<NodeId> {
        let found = match &a.position_anchor {
            PositionAnchor::None => None,
            PositionAnchor::Normal if a.area.is_none() => None,
            PositionAnchor::Normal | PositionAnchor::Auto => self.implicit(e),
            PositionAnchor::Name(n) => self.named(n, e, fixed, cb, geo),
            PositionAnchor::MatchParent => {
                let p = self.parent(e)?;
                let pa = self.style(p).and_then(|s| s.anchor.clone()).unwrap_or_default();
                if depth > 32 {
                    return None;
                }
                self.default_anchor(p, &pa, fixed, cb, geo, depth + 1)
            }
        };
        found.filter(|&n| geo.rects.contains_key(&n) && self.acceptable(n, e, fixed, cb, None))
    }

    /// Resolve `e`'s style with option `option` (0: the base style).
    #[allow(clippy::too_many_arguments)]
    fn place(
        &self,
        e: NodeId,
        base: &Rc<ComputedStyle>,
        a: &AnchorStyle,
        option: usize,
        geo: &Geometry,
        measured: &Measured,
        hide_overflow: bool,
        hidden_nodes: &HashSet<NodeId>,
    ) -> Option<Placed> {
        let fixed = base.position == slop_style::Position::Fixed;
        let cb_node = self.containing_block(e, fixed);
        let cb = self.cb_rect(cb_node, fixed, geo)?;
        let mut w = Work { s: (**base).clone(), a: a.clone(), tactics: Vec::new() };
        let (cb_wm, cb_rtl) = match cb_node.and_then(|n| self.style(n)) {
            Some(s) => (s.writing_mode, s.direction.is_rtl()),
            None => self
                .doc
                .document_element()
                .and_then(|r| self.style(r))
                .map_or((0, false), |s| (s.writing_mode, s.direction.is_rtl())),
        };
        let mut applied_fallback = AppliedFallback::None;
        if option > 0 {
            if let Some(o) = a.fallbacks.get(option - 1) {
                if let Some(decls) = &o.declarations {
                    apply_declarations(&mut w, decls, cb_wm, cb_rtl);
                }
                if let Some(area) = o.area {
                    w.a.area = Some(area);
                }
                for t in &o.tactics {
                    apply_tactic(&mut w, *t, cb_wm, cb_rtl);
                }
                applied_fallback = if let Some(fb_area) = o.area {
                    let own = (w.s.writing_mode, w.s.direction.is_rtl());
                    let tr = tracks(&fb_area, (cb_wm, cb_rtl), own, &w.tactics);
                    AppliedFallback::Area { tracks: tr, cb: (cb_wm, cb_rtl), own }
                } else {
                    AppliedFallback::Rule { name: o.name.clone(), tactics: o.tactics.clone() }
                };
            }
        }
        let anchor = self.default_anchor(e, &w.a, fixed, cb_node, geo, 0);
        let anchor_rect = anchor.and_then(|an| geo.anchor_rect(an, cb_node, self.transformed_between(an, cb_node)));
        // CSS Position 4 §2.2: when an anchor-positioned element has a valid
        // default anchor and its containing block is a scroll container, its
        // containing block is the scrollable containing block.
        let eff_cb = if let (Some(cn), Some(_)) = (cb_node, anchor) {
            if self.style(cn).is_some_and(|s| s.overflow_scroll_container) {
                let ox = geo.overflow_x.get(&cn).copied().unwrap_or(0.0);
                let oy = geo.overflow_y.get(&cn).copied().unwrap_or(0.0);
                let baked = geo.baked_scroll.get(&cn).copied().unwrap_or_default();
                [cb[0] - baked.x, cb[1] - baked.y, cb[2] + ox, cb[3] + oy]
            } else {
                cb
            }
        } else {
            cb
        };
        let cb_is_scrollable = eff_cb != cb;
        let mut failed = false;
        let mut key = vec![option as f32];
        if cb_is_scrollable {
            key.extend(eff_cb);
        }
        let area = w.a.area;
        // position-area modifies the element's containing block BEFORE anchor()
        // functions and percentage sizes/insets are resolved (§3.1).
        let area_region: Option<(Rect, (u8, u8), (u8, u8))> = if let (Some(area), Some(ar)) = (area, anchor_rect) {
            let own = (w.s.writing_mode, w.s.direction.is_rtl());
            let ((x0, x1), (y0, y1)) = tracks(&area, (cb_wm, cb_rtl), own, &w.tactics);
            let lines = |c0: f32, cl: f32, a0: f32, al: f32| [c0.min(a0), a0, a0 + al, (c0 + cl).max(a0 + al)];
            let xs = lines(eff_cb[0], eff_cb[2], ar[0], ar[2]);
            let ys = lines(eff_cb[1], eff_cb[3], ar[1], ar[3]);
            let region = [xs[x0 as usize], ys[y0 as usize], xs[x1 as usize + 1] - xs[x0 as usize], ys[y1 as usize + 1] - ys[y0 as usize]];
            Some((region, (x0, x1), (y0, y1)))
        } else {
            None
        };
        let anchor_cb = area_region.map_or(eff_cb, |(r, _, _)| r);
        // anchor() and anchor-size().
        let exprs = std::mem::take(&mut w.a.exprs);
        for (slot, expr) in &exprs {
            let v = self.resolve_slot(e, &w, *slot, expr, anchor, fixed, cb_node, anchor_cb, (cb_wm, cb_rtl), geo, &mut failed);
            if let Some(Length::Lin(l)) = &v {
                key.push(l.px);
            }
            slop_style::anchor::set_slot(&mut w.s, *slot, v);
        }
        // justify-self and align-self are the containing block's inline and
        // block axes: physical x and y, or y and x in a vertical one.
        let center = if cb_wm != 0 { [w.a.center[1], w.a.center[0]] } else { w.a.center };
        let center_unsafe = if cb_wm != 0 { [w.a.center_unsafe[1], w.a.center_unsafe[0]] } else { w.a.center_unsafe };
        // What getComputedStyle gives: the functions resolved, and auto
        // insets as zero where position-area or anchor-center use them.
        let mut computed = w.s.clone();
        if anchor_rect.is_some() && (area.is_some() || center.contains(&true)) {
            for x in [&mut computed.left, &mut computed.right, &mut computed.top, &mut computed.bottom].into_iter().chain(computed.margin.iter_mut()) {
                if x.is_auto() {
                    *x = Size::Len(Length::ZERO);
                }
            }
        }
        let mut imcb = inset_rect_auto_zero(&w.s, eff_cb);
        // The axes to centre over the anchor, with the room to do it in.
        let mut rooms: [Option<Rect>; 2] = [None, None];
        let auto = |s: &Size| matches!(s, Size::Auto);
        let resolve_pct_box = |s: &mut ComputedStyle, mod_w: f32, mod_h: f32| {
            let fix_size = |sz: &mut Size, basis: f32| {
                if let Size::Len(l) = sz {
                    if l.has_percentage() {
                        *sz = Size::Len(Length::px(l.resolve(basis)));
                    }
                }
            };
            fix_size(&mut s.width, mod_w);
            fix_size(&mut s.max_width, mod_w);
            fix_size(&mut s.height, mod_h);
            fix_size(&mut s.max_height, mod_h);
            if !s.min_width_auto && s.min_width.has_percentage() {
                s.min_width = Length::px(s.min_width.resolve(mod_w));
            }
            if !s.min_height_auto && s.min_height.has_percentage() {
                s.min_height = Length::px(s.min_height.resolve(mod_h));
            }
            for p in s.padding.iter_mut() {
                if p.has_percentage() {
                    *p = Length::px(p.resolve(mod_w));
                }
            }
            for m in s.margin.iter_mut() {
                fix_size(m, mod_w);
            }
        };
        // position-area: the region is the containing block (§3.1).
        if let Some((region, (x0, x1), (y0, y1))) = area_region {
            key.extend(region);
            resolve_pct_box(&mut w.s, region[2], region[3]);
            let side = |s: &Size, len: f32| match s {
                Size::Len(l) => l.resolve(len),
                Size::Auto => 0.0,
            };
            let (left, right, top, bottom) = (side(&w.s.left, region[2]), side(&w.s.right, region[2]), side(&w.s.top, region[3]), side(&w.s.bottom, region[3]));
            // Toward a single non-auto inset (§4.1), else by the tracks.
            let x_align = match (auto(&w.s.left), auto(&w.s.right)) {
                (false, true) => Align::Start,
                (true, false) => Align::End,
                _ => normal_align((x0, x1)),
            };
            let y_align = match (auto(&w.s.top), auto(&w.s.bottom)) {
                (false, true) => Align::Start,
                (true, false) => Align::End,
                _ => normal_align((y0, y1)),
            };
            let px = |v: f32| Size::Len(Length::px(v));
            let rx = region[0] - eff_cb[0];
            let ry = region[1] - eff_cb[1];
            w.s.left = px(rx + left);
            w.s.right = px(cb[2] - (rx + region[2]) + right);
            w.s.top = px(ry + top);
            w.s.bottom = px(cb[3] - (ry + region[3]) + bottom);
            for m in w.s.margin.iter_mut() {
                if m.is_auto() {
                    *m = Size::Len(Length::ZERO);
                }
            }
            imcb = [region[0] + left, region[1] + top, region[2] - left - right, region[3] - top - bottom];
            let x_is_inline = cb_wm == 0;
            let (normal_x, normal_y) = if x_is_inline {
                (w.s.justify_self.is_none() || w.s.justify_self_normal, w.s.align_self.is_none() || w.s.align_self_normal)
            } else {
                (w.s.align_self.is_none() || w.s.align_self_normal, w.s.justify_self.is_none() || w.s.justify_self_normal)
            };
            let x_rev = axis_reversed(cb_wm, cb_rtl, true);
            let y_rev = axis_reversed(cb_wm, cb_rtl, false);
            if normal_x && !center[0] {
                if x_align == Align::Stretch {
                    rooms[0] = Some(imcb);
                } else {
                    let al = if x_rev { flip_align(x_align) } else { x_align };
                    if x_is_inline {
                        w.s.justify_self = Some(al);
                        w.s.justify_self_normal = false;
                    } else {
                        w.s.align_self = Some(al);
                        w.s.align_self_normal = false;
                    }
                }
            }
            if normal_y && !center[1] {
                if y_align == Align::Stretch {
                    rooms[1] = Some(imcb);
                } else {
                    let al = if y_rev { flip_align(y_align) } else { y_align };
                    if x_is_inline {
                        w.s.align_self = Some(al);
                        w.s.align_self_normal = false;
                    } else {
                        w.s.justify_self = Some(al);
                        w.s.justify_self_normal = false;
                    }
                }
            }
        } else if area.is_some() {
            // No default anchor: position-area does nothing (§3.1).
            failed = true;
        } else if cb_is_scrollable {
            // No position-area, but scrollable containing block differs from the
            // padding box: resolve percentages against `eff_cb` and shift far
            // insets into `cb`'s coordinates for `layout_abs`.
            resolve_pct_box(&mut w.s, eff_cb[2], eff_cb[3]);
            let px = |v: f32| Size::Len(Length::px(v));
            if let Size::Len(l) = &w.s.left {
                if l.has_percentage() {
                    w.s.left = px(l.resolve(eff_cb[2]));
                }
            }
            if let Size::Len(l) = &w.s.top {
                if l.has_percentage() {
                    w.s.top = px(l.resolve(eff_cb[3]));
                }
            }
            if let Size::Len(l) = &w.s.right {
                w.s.right = px(l.resolve(eff_cb[2]) + cb[2] - eff_cb[2]);
            }
            if let Size::Len(l) = &w.s.bottom {
                w.s.bottom = px(l.resolve(eff_cb[3]) + cb[3] - eff_cb[3]);
            }
        }
        // anchor-center: centred over the anchor, as far as the
        // inset-modified containing block lets it be (§4.2).
        for (i, on) in center.iter().enumerate() {
            if !on {
                continue;
            }
            if anchor_rect.is_some() {
                rooms[i] = Some(imcb);
            } else {
                failed = true;
                if (i == 0) == (cb_wm == 0) {
                    w.s.justify_self = Some(Align::Center);
                } else {
                    w.s.align_self = Some(Align::Center);
                }
            }
        }
        let mut measuring = false;
        if let Some(ar) = anchor_rect {
            let cb_origin = [eff_cb[0], eff_cb[1], cb[2], cb[3]];
            let size = measured.get(&e).filter(|m| same_rooms(&m.0, &rooms)).map(|m| m.1);
            for (i, room) in rooms.iter().enumerate() {
                if let Some(room) = room {
                    measuring |= size.is_none();
                    center_axis(&mut w.s, i == 0, ar, cb_origin, *room, size.map(|s| s[i]), cb_wm, cb_rtl, center_unsafe[i]);
                }
            }
        }
        // position-visibility (§6.6).
        let vis = w.a.visibility;
        let mut hide = false;
        if vis & 1 != 0 && failed {
            hide = true;
        }
        if vis & 2 != 0 {
            if let Some(an) = anchor {
                hide |= self.anchor_hidden(an, cb_node, geo, hidden_nodes);
            }
        }
        if vis & 4 != 0 && hide_overflow {
            hide = true;
        }
        if hide {
            w.s.visible = false;
            w.s.opacity = 0.0;
        }
        key.push(f32::from(u8::from(hide)));
        key.push(f32::from(u8::from(measuring)));
        for l in [&w.s.left, &w.s.right, &w.s.top, &w.s.bottom] {
            if let Size::Len(Length::Lin(x)) = l {
                key.push(x.px + x.pct * 1e3);
            }
        }
        key.extend(imcb);
        w.s.anchor = Some(Arc::new(AnchorStyle { exprs: Vec::new(), ..w.a }));
        Some(Placed { style: Rc::new(w.s), computed: Rc::new(computed), imcb, key, rooms, measuring, applied_fallback, hidden: hide })
    }

    /// `anchor-visible`: the anchor is hidden, or clipped away entirely by
    /// a box between it and the containing block.
    fn anchor_hidden(&self, an: NodeId, cb: Option<NodeId>, geo: &Geometry, hidden_nodes: &HashSet<NodeId>) -> bool {
        let mut hcur = Some(an);
        while let Some(x) = hcur {
            if hidden_nodes.contains(&x) {
                return true;
            }
            if Some(x) == cb {
                break;
            }
            hcur = self.parent(x);
        }
        let Some(s) = self.style(an) else { return true };
        if !s.visible {
            return true;
        }
        let Some(r) = geo.anchor_rect(an, cb, self.transformed_between(an, cb)) else { return true };
        // Walk the containing-block chain so out-of-flow ancestors escape
        // non-positioning overflow:hidden clips (§6.6).
        let mut cur = an;
        loop {
            let next = match self.style(cur) {
                Some(cs) if cs.position == slop_style::Position::Fixed => self.containing_block(cur, true),
                Some(cs) if cs.position == slop_style::Position::Absolute => self.containing_block(cur, false),
                _ => self.parent(cur),
            };
            let Some(p) = next else { break };
            if Some(p) == cb {
                break;
            }
            if let (Some(ps), Some(pr)) = (self.style(p), geo.rects.get(&p)) {
                if ps.overflow_hidden || ps.contain_paint {
                    let b = ps.border_width;
                    let clip = [pr[0] + b[3], pr[1] + b[0], pr[2] - b[1] - b[3], pr[3] - b[0] - b[2]];
                    let outside = r[0] >= clip[0] + clip[2] || r[0] + r[2] <= clip[0] || r[1] >= clip[1] + clip[3] || r[1] + r[3] <= clip[1];
                    // A box with no area is outside when it is not inside.
                    let empty_out = (r[2] == 0.0 || r[3] == 0.0) && (r[0] > clip[0] + clip[2] || r[0] < clip[0] || r[1] > clip[1] + clip[3] || r[1] < clip[1]);
                    if (outside && r[2] > 0.0 && r[3] > 0.0) || empty_out {
                        return true;
                    }
                }
            }
            cur = p;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_slot(
        &self,
        e: NodeId,
        w: &Work,
        slot: Slot,
        expr: &AnchorExpr,
        default: Option<NodeId>,
        fixed: bool,
        cb_node: Option<NodeId>,
        cb: Rect,
        (cb_wm, cb_rtl): (u8, bool),
        geo: &Geometry,
        failed: &mut bool,
    ) -> Option<Length> {
        let horizontal = slot.horizontal();
        let inset = matches!(slot, Slot::Top | Slot::Right | Slot::Bottom | Slot::Left);
        let mut lookup = |r: &AnchorRef| -> Option<f32> {
            let target = |name: Option<&str>| match name {
                Some(n) => self.named(n, e, fixed, cb_node, geo),
                None => default,
            };
            let found = match r {
                AnchorRef::Edge { name, side } => {
                    if !inset {
                        return None;
                    }
                    let t = target(*name)?;
                    let ar = geo.anchor_rect(t, cb_node, self.transformed_between(t, cb_node))?;
                    let (a0, a1) = if horizontal { (ar[0], ar[0] + ar[2]) } else { (ar[1], ar[1] + ar[3]) };
                    // Which physical side the property is: near (left/top) or far.
                    let far = matches!(slot, Slot::Right | Slot::Bottom);
                    // Whether the axis's start is the far side, for the containing block and the box itself.
                    let reversed = |wm: u8, rtl: bool| axis_reversed(wm, rtl, horizontal);
                    let edge = |frac: f32, rev: bool| if rev { a1 - frac * (a1 - a0) } else { a0 + frac * (a1 - a0) };
                    let pos = match side {
                        EdgeSide::Keyword(k) => match k.as_str() {
                            "inside" => Some(if far { a1 } else { a0 }),
                            "outside" => Some(if far { a0 } else { a1 }),
                            "left" if horizontal => Some(a0),
                            "right" if horizontal => Some(a1),
                            "top" if !horizontal => Some(a0),
                            "bottom" if !horizontal => Some(a1),
                            "start" => Some(edge(0.0, reversed(cb_wm, cb_rtl))),
                            "end" => Some(edge(1.0, reversed(cb_wm, cb_rtl))),
                            "self-start" => Some(edge(0.0, reversed(w.s.writing_mode, w.s.direction.is_rtl()))),
                            "self-end" => Some(edge(1.0, reversed(w.s.writing_mode, w.s.direction.is_rtl()))),
                            "center" => Some((a0 + a1) / 2.0),
                            _ => None,
                        },
                        EdgeSide::Fraction(f) => Some(edge(*f, reversed(cb_wm, cb_rtl))),
                    }?;
                    let (c0, cl) = if horizontal { (cb[0], cb[2]) } else { (cb[1], cb[3]) };
                    Some(if far { c0 + cl - pos } else { pos - c0 })
                }
                AnchorRef::Size { name, size } => {
                    let t = target(*name)?;
                    let ar = geo.anchor_rect(t, cb_node, self.transformed_between(t, cb_node))?;
                    let vertical_wm = |wm: u8| wm != 0;
                    let width = match size.map(str::to_ascii_lowercase).as_deref() {
                        Some("width") => true,
                        Some("height") => false,
                        Some("block") => vertical_wm(cb_wm),
                        Some("inline") => !vertical_wm(cb_wm),
                        Some("self-block") => vertical_wm(w.s.writing_mode),
                        Some("self-inline") => !vertical_wm(w.s.writing_mode),
                        None => horizontal,
                        _ => return None,
                    };
                    Some(if width { ar[2] } else { ar[3] })
                }
            };
            if found.is_none() {
                *failed = true;
            }
            found
        };
        let (si, sc) = slop_style::values::sibling_position(self.doc, e);
        slop_style::values::with_sibling_pos(si, sc, || slop_style::anchor::resolve_expr(expr, &mut lookup))
    }
}

/// Whether an axis's start is at its far side (right or bottom) in a
/// writing mode: the physical x axis if `horizontal`.
fn axis_reversed(wm: u8, rtl: bool, horizontal: bool) -> bool {
    match (wm, horizontal) {
        (0, true) => rtl,
        (0, false) => false,
        (1 | 4, true) => true,
        (2 | 3, true) => false,
        (3, false) => !rtl,
        (_, true) => false,
        (_, false) => rtl,
    }
}

/// The alignment `normal` is for a span of tracks (§4.1): `Stretch` here
/// stands for `anchor-center`.
fn normal_align((a, b): (u8, u8)) -> Align {
    match (a, b) {
        (1, 1) => Align::Center,
        (0, 2) => Align::Stretch,
        (0, _) => Align::End,
        _ => Align::Start,
    }
}

/// The inset-modified containing block, auto insets as zero.
fn inset_rect_auto_zero(s: &ComputedStyle, cb: Rect) -> Rect {
    let v = |x: &Size, len: f32| match x {
        Size::Len(l) => l.resolve(len),
        Size::Auto => 0.0,
    };
    let (l, r, t, b) = (v(&s.left, cb[2]), v(&s.right, cb[2]), v(&s.top, cb[3]), v(&s.bottom, cb[3]));
    [cb[0] + l, cb[1] + t, cb[2] - l - r, cb[3] - t - b]
}

/// `position-area` tracks with the tactics applied in order.
fn tracks(area: &Area, cb: (u8, bool), own: (u8, bool), tactics: &[Tactic]) -> ((u8, u8), (u8, u8)) {
    let (mut x, mut y) = slop_style::anchor::area_tracks(area, cb, own);
    let mirror = |(a, b): (u8, u8)| (2 - b, 2 - a);
    let vertical = cb.0 != 0;
    let anti_diag = axis_reversed(cb.0, cb.1, true) != axis_reversed(cb.0, cb.1, false);
    for &t in tactics {
        let t = match (t, vertical) {
            (Tactic::Block, false) | (Tactic::Inline, true) => Tactic::Y,
            (Tactic::Block, true) | (Tactic::Inline, false) => Tactic::X,
            (t, _) => t,
        };
        match t {
            Tactic::X => x = mirror(x),
            Tactic::Y => y = mirror(y),
            Tactic::Start => {
                std::mem::swap(&mut x, &mut y);
                if anti_diag {
                    x = mirror(x);
                    y = mirror(y);
                }
            }
            Tactic::Block | Tactic::Inline => {}
        }
    }
    (x, y)
}

/// Apply an `@position-try` rule's declarations over the base style.
fn apply_declarations(w: &mut Work, decls: &[slop_css::Declaration], cb_wm: u8, cb_rtl: bool) {
    let ctx = w.a.ctx.map(|c| c.ctx()).unwrap_or(slop_style::values::NO_CTX);
    let rtl = w.s.direction.is_rtl();
    let wm = w.s.writing_mode;
    let _ = (cb_wm, cb_rtl);
    for d in decls {
        let substituted = if slop_style::values::contains_var(&d.value) {
            match slop_style::values::substitute_vars(&d.value, &w.s.custom, 0) {
                Some(v) => v,
                None => continue,
            }
        } else {
            d.value.clone()
        };
        let mut expanded = Vec::new();
        slop_style::props::expand(&d.name, &substituted, &mut expanded);
        for (name, value) in expanded {
            let name: &str = if slop_style::props::is_logical(name) { slop_style::props::physical(name, rtl, wm).unwrap_or(name) } else { name };
            let words: Vec<String> = value.iter().filter(|v| !v.is_whitespace()).filter_map(|v| v.ident().map(str::to_ascii_lowercase)).collect();
            let solid = value.iter().filter(|v| !v.is_whitespace()).count();
            match name {
                "position-area" => {
                    if words.len() == 1 && matches!(words[0].as_str(), "none" | "initial" | "unset") {
                        w.a.area = None;
                    } else {
                        let mut tmp = slop_style::values::FastMap::default();
                        tmp.insert("position-area", value.as_slice());
                        let mut probe = ComputedStyle::initial();
                        probe.position = slop_style::Position::Absolute;
                        slop_style::anchor::compute(&tmp, &mut probe, &ComputedStyle::initial(), &ctx);
                        w.a.area = probe.anchor.and_then(|a| a.area);
                    }
                }
                "position-anchor" => {
                    if let [x] = words.as_slice() {
                        w.a.position_anchor = match x.as_str() {
                            "none" => PositionAnchor::None,
                            "auto" => PositionAnchor::Auto,
                            "normal" | "initial" | "unset" => PositionAnchor::Normal,
                            n if n.starts_with("--") => PositionAnchor::Name(Arc::from(n)),
                            _ => w.a.position_anchor.clone(),
                        };
                    }
                }
                "justify-self" | "align-self" => {
                    let i = usize::from(name == "align-self");
                    w.a.center[i] = words.iter().any(|x| x == "anchor-center");
                    w.a.center_unsafe[i] = w.a.center[i] && words.iter().any(|x| x == "unsafe");
                    let al = words.iter().rev().find_map(|x| match x.as_str() {
                        "start" | "flex-start" => Some(Some(Align::Start)),
                        "end" | "flex-end" => Some(Some(Align::End)),
                        "self-start" => Some(Some(Align::SelfStart)),
                        "self-end" => Some(Some(Align::SelfEnd)),
                        "left" => Some(Some(Align::Left)),
                        "right" => Some(Some(Align::Right)),
                        "center" => Some(Some(Align::Center)),
                        "stretch" => Some(Some(Align::Stretch)),
                        "normal" | "auto" | "initial" | "unset" => Some(None),
                        _ => None,
                    });
                    if let Some(al) = al {
                        if i == 0 {
                            w.s.justify_self = al;
                            w.s.justify_self_normal = al.is_none();
                        } else {
                            w.s.align_self = al;
                            w.s.align_self_normal = al.is_none();
                        }
                    }
                }
                _ => {
                    let Some(slot) = Slot::from_name(name) else { continue };
                    w.a.exprs.retain(|(s, _)| *s != slot);
                    if slop_style::anchor::has_anchor_fn(&value) {
                        w.a.exprs.push((slot, AnchorExpr { value: Arc::new(value.clone()), ctx: w.a.ctx.unwrap_or(slop_style::anchor::CtxKey::of(&ctx)) }));
                        slop_style::anchor::reset_slot(&mut w.s, slot);
                    } else if solid == 1 && matches!(words.first().map(String::as_str), Some("auto" | "none" | "initial" | "unset")) {
                        slop_style::anchor::reset_slot(&mut w.s, slot);
                    } else if let Some(l) = slop_style::values::parse_length(&value, &ctx) {
                        slop_style::anchor::set_slot(&mut w.s, slot, Some(l));
                    }
                }
            }
        }
    }
}

/// Apply a try tactic (§6.2): swap the values of the properties it pairs,
/// and the sides in the anchor functions.
fn apply_tactic(w: &mut Work, orig_t: Tactic, cb_wm: u8, cb_rtl: bool) {
    w.tactics.push(orig_t);
    let vertical = cb_wm != 0;
    let t = match (orig_t, vertical) {
        (Tactic::Block, false) | (Tactic::Inline, true) => Tactic::Y,
        (Tactic::Block, true) | (Tactic::Inline, false) => Tactic::X,
        (t, _) => t,
    };
    let s = &mut w.s;
    match t {
        Tactic::X => {
            std::mem::swap(&mut s.left, &mut s.right);
            s.margin.swap(1, 3);
            if vertical {
                s.align_self = s.align_self.map(flip_align);
            } else {
                s.justify_self = s.justify_self.map(flip_align);
            }
            swap_slots(&mut w.a, &[(Slot::Left, Slot::Right), (Slot::MarginLeft, Slot::MarginRight)], true, &|k| flip_word(k, true));
        }
        Tactic::Y => {
            std::mem::swap(&mut s.top, &mut s.bottom);
            s.margin.swap(0, 2);
            if vertical {
                s.justify_self = s.justify_self.map(flip_align);
            } else {
                s.align_self = s.align_self.map(flip_align);
            }
            swap_slots(&mut w.a, &[(Slot::Top, Slot::Bottom), (Slot::MarginTop, Slot::MarginBottom)], false, &|k| flip_word(k, false));
        }
        Tactic::Start => {
            let anti_diag = axis_reversed(cb_wm, cb_rtl, true) != axis_reversed(cb_wm, cb_rtl, false);
            if !anti_diag {
                std::mem::swap(&mut s.left, &mut s.top);
                std::mem::swap(&mut s.right, &mut s.bottom);
                s.margin.swap(0, 3);
                s.margin.swap(1, 2);
            } else {
                std::mem::swap(&mut s.left, &mut s.bottom);
                std::mem::swap(&mut s.right, &mut s.top);
                s.margin.swap(0, 1);
                s.margin.swap(2, 3);
            }
            std::mem::swap(&mut s.width, &mut s.height);
            std::mem::swap(&mut s.min_width, &mut s.min_height);
            std::mem::swap(&mut s.min_width_auto, &mut s.min_height_auto);
            std::mem::swap(&mut s.max_width, &mut s.max_height);
            // `left`/`right` are only valid on `justify-self`; when swapped to `align-self`,
            // map them to `self-start`/`self-end` according to horizontal direction.
            let old_justify = s.justify_self.map(|a| match a {
                Align::Left => if !vertical && cb_rtl { Align::SelfEnd } else { Align::SelfStart },
                Align::Right => if !vertical && cb_rtl { Align::SelfStart } else { Align::SelfEnd },
                other => other,
            });
            s.justify_self = s.align_self;
            s.align_self = old_justify;
            std::mem::swap(&mut s.justify_self_normal, &mut s.align_self_normal);
            w.a.center.swap(0, 1);
            w.a.center_unsafe.swap(0, 1);
            let pairs = if !anti_diag {
                [
                    (Slot::Left, Slot::Top),
                    (Slot::Right, Slot::Bottom),
                    (Slot::Width, Slot::Height),
                    (Slot::MinWidth, Slot::MinHeight),
                    (Slot::MaxWidth, Slot::MaxHeight),
                    (Slot::MarginTop, Slot::MarginLeft),
                    (Slot::MarginBottom, Slot::MarginRight),
                ]
            } else {
                [
                    (Slot::Left, Slot::Bottom),
                    (Slot::Right, Slot::Top),
                    (Slot::Width, Slot::Height),
                    (Slot::MinWidth, Slot::MinHeight),
                    (Slot::MaxWidth, Slot::MaxHeight),
                    (Slot::MarginTop, Slot::MarginRight),
                    (Slot::MarginBottom, Slot::MarginLeft),
                ]
            };
            for e in w.a.exprs.iter_mut() {
                if let Some(&(a, b)) = pairs.iter().find(|(a, b)| *a == e.0 || *b == e.0) {
                    e.0 = if e.0 == a { b } else { a };
                }
                e.1 = map_expr(&e.1, &|k| transpose_word(k, anti_diag), false);
            }
        }
        Tactic::Block | Tactic::Inline => {}
    }
}

fn flip_align(a: Align) -> Align {
    match a {
        Align::Start => Align::End,
        Align::End => Align::Start,
        Align::Left => Align::Right,
        Align::Right => Align::Left,
        Align::SelfStart => Align::SelfEnd,
        Align::SelfEnd => Align::SelfStart,
        other => other,
    }
}

fn flip_word(k: &str, horizontal: bool) -> Option<&'static str> {
    Some(match k {
        "left" if horizontal => "right",
        "right" if horizontal => "left",
        "top" if !horizontal => "bottom",
        "bottom" if !horizontal => "top",
        "start" => "end",
        "end" => "start",
        "self-start" => "self-end",
        "self-end" => "self-start",
        _ => return None,
    })
}

fn transpose_word(k: &str, anti_diag: bool) -> Option<&'static str> {
    Some(match (k, anti_diag) {
        ("left", false) => "top",
        ("top", false) => "left",
        ("right", false) => "bottom",
        ("bottom", false) => "right",
        ("left", true) => "bottom",
        ("bottom", true) => "left",
        ("right", true) => "top",
        ("top", true) => "right",
        ("width", _) => "height",
        ("height", _) => "width",
        ("block", _) => "inline",
        ("inline", _) => "block",
        ("self-block", _) => "self-inline",
        ("self-inline", _) => "self-block",
        _ => return None,
    })
}

/// Swap the expressions of paired slots, and flip the sides in the ones
/// along the axis.
fn swap_slots(a: &mut AnchorStyle, pairs: &[(Slot, Slot)], horizontal: bool, f: &dyn Fn(&str) -> Option<&'static str>) {
    for e in a.exprs.iter_mut() {
        if let Some(&(x, y)) = pairs.iter().find(|(x, y)| *x == e.0 || *y == e.0) {
            e.0 = if e.0 == x { y } else { x };
        }
        if e.0.horizontal() == horizontal {
            e.1 = map_expr(&e.1, f, true);
        }
    }
}

/// Rewrite the side and size keywords of the anchor functions in an
/// expression (not their fallbacks); `flip_pct` turns a percentage side
/// `p` into `100% - p`.
fn map_expr(expr: &AnchorExpr, f: &dyn Fn(&str) -> Option<&'static str>, flip_pct: bool) -> AnchorExpr {
    use slop_css::{ComponentValue as CV, Token};
    fn walk(values: &[CV], f: &dyn Fn(&str) -> Option<&'static str>, flip_pct: bool) -> Vec<CV> {
        values
            .iter()
            .map(|v| match v {
                CV::Function { name, values } if slop_style::anchor::is_anchor_fn(name) => {
                    let mut head = true;
                    let values = values
                        .iter()
                        .map(|x| {
                            if !head {
                                return x.clone();
                            }
                            match x {
                                CV::Token(Token::Comma) => {
                                    head = false;
                                    x.clone()
                                }
                                CV::Token(Token::Ident(k)) if !k.starts_with("--") => match f(&k.to_ascii_lowercase()) {
                                    Some(n) => CV::Token(Token::Ident(n.into())),
                                    None => x.clone(),
                                },
                                CV::Token(Token::Percentage(p)) if flip_pct => CV::Token(Token::Percentage(100.0 - p)),
                                CV::Function { .. } if flip_pct => CV::Function {
                                    name: "calc".into(),
                                    values: vec![
                                        CV::Token(Token::Percentage(100.0)),
                                        CV::Token(Token::Whitespace),
                                        CV::Token(Token::Delim('-')),
                                        CV::Token(Token::Whitespace),
                                        x.clone(),
                                    ],
                                },
                                _ => x.clone(),
                            }
                        })
                        .collect();
                    CV::Function { name: name.clone(), values }
                }
                CV::Function { name, values } => CV::Function { name: name.clone(), values: walk(values, f, flip_pct) },
                CV::Block { open, values } => CV::Block { open: *open, values: walk(values, f, flip_pct) },
                other => other.clone(),
            })
            .collect()
    }
    AnchorExpr { value: Arc::new(walk(&expr.value, f, flip_pct)), ctx: expr.ctx }
}
