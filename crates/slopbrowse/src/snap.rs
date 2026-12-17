//! CSS Scroll Snap Module Level 1: where a scroll container comes to rest.
//!
//! [`SnapContainer::collect`] finds a snap container's snap areas (its
//! descendants with `scroll-snap-align` whose nearest scroll container it
//! is, §5.1) from the layout's border boxes and the computed styles, and
//! [`SnapContainer::snap`] picks the snap position for a scroll (§6).
//!
//! Scrolling in SlopBrowse is vertical only (there is no horizontal scroll
//! offset yet), so only the y axis snaps. The code keeps both axes so the
//! x axis needs only the offsets when horizontal scrolling arrives.

use slop_html::{Document, NodeId};
use slop_style::{ComputedStyle, SnapAlign};
use std::collections::HashMap;

/// Whether `node`'s box scrolls with `container`: not when it is
/// `position: fixed`, nor when it is absolutely positioned against a box
/// outside the container (a scroller that is not positioned), since such
/// a box is neither moved by its scrolling nor part of its overflow.
/// The script host asks it too: which scrolled ancestors carry a box
/// (`rect`, `scrolledBetween`).
pub(crate) fn scrolls_with(dom: &Document, style: &dyn Fn(NodeId) -> Option<std::rc::Rc<ComputedStyle>>, node: NodeId, container: Option<NodeId>) -> bool {
    let Some(container) = container else { return true };
    let makes_cb = |s: &ComputedStyle| s.is_positioned() || s.contain_paint || s.contain_layout || s.transform.is_some() || s.translate.is_some();
    let mut n = node;
    while n != container {
        let Some(s) = style(n) else { return false };
        match s.position {
            slop_style::Position::Fixed => return false,
            slop_style::Position::Absolute => {
                // Its containing block: the nearest ancestor that makes one.
                let mut a = dom.flat_parent(n);
                while let Some(p) = a {
                    if p == container || style(p).is_some_and(|ps| makes_cb(&ps)) {
                        break;
                    }
                    a = dom.flat_parent(p);
                }
                let Some(cb) = a else { return false };
                if cb == container {
                    return style(container).is_some_and(|cs| makes_cb(&cs));
                }
                n = cb;
                continue;
            }
            _ => {}
        }
        let Some(p) = dom.flat_parent(n) else { return false };
        n = p;
    }
    true
}

/// How a scroll was made, which decides the snap position (§6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// The scroll names where it should end (`scrollTo`, a script, a
    /// layout change, the end of a drag): the closest snap position.
    End,
    /// The scroll names a direction and distance (a wheel notch, arrow or
    /// page keys): the closest snap position past the start that way.
    Direction,
}

/// One snap area: the margin box `scroll-margin` makes of the border box,
/// in the container's content coordinates (where it is at scroll 0,
/// relative to the scrollport's top left corner), and its alignment.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapArea {
    /// The DOM element that owns this snap area.
    pub node: NodeId,
    /// x, y, width, height.
    pub rect: [f32; 4],
    /// `scroll-snap-align` on x and y (physical).
    pub align: [SnapAlign; 2],
    /// `scroll-snap-stop: always`.
    pub always: bool,
    /// `scroll-snap-stop: before`.
    pub stop_before: bool,
}

/// Optional DOM context for tie-breaking when several snap areas align at
/// the same snap offset (CSS Scroll Snap 1 §6.2).
pub struct SnapContext<'a> {
    pub dom: &'a Document,
    pub focused: Option<NodeId>,
    pub target: Option<NodeId>,
}

/// The outcome of snapping a container: the chosen scroll offset and the
/// snapped target element (plus all aligned areas) per physical axis.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapResult {
    pub pos: [f32; 2],
    pub targets: [Option<NodeId>; 2],
    pub aligned: [Vec<NodeId>; 2],
}

/// A snap container: its scrollport, `scroll-padding` and snap areas.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapContainer {
    /// Bit 0 x, bit 1 y.
    pub axes: u8,
    pub mandatory: bool,
    /// `scroll-snap-type: pair`.
    pub pair: bool,
    /// True when the container has a vertical writing mode (block=x, inline=y).
    pub vertical_writing: bool,
    /// The scrollport's width and height.
    pub port: [f32; 2],
    /// `scroll-padding` in px: top right bottom left.
    pub padding: [f32; 4],
    /// How far it scrolls on x and y.
    pub max: [f32; 2],
    pub areas: Vec<SnapArea>,
}

/// The distance within which a `proximity` container snaps, as a share of
/// the snapport (the specification leaves it to the browser, §5.1.1).
const PROXIMITY: f32 = 1.0 / 3.0;

pub fn is_ancestor_or_self(dom: &Document, anc: NodeId, mut desc: NodeId) -> bool {
    loop {
        if desc == anc {
            return true;
        }
        let Some(p) = dom.flat_parent(desc) else { return false };
        desc = p;
    }
}

/// CSS Scroll Snap 2 §3: find the first descendant in flat tree order of
/// `container` (`None`: the viewport) with `scroll-initial-target: nearest`
/// whose nearest ancestor scroll container is `container`, and compute the
/// clamped scroll offset `[x, y]` that aligns it inside `container`'s
/// snapport (using `scroll-snap-align`, defaulting to `start` on axes whose
/// `scroll-snap-align` is `none`).
#[allow(clippy::too_many_arguments)]
pub fn scroll_initial_target_offset(
    dom: &Document,
    style: &dyn Fn(NodeId) -> Option<std::rc::Rc<ComputedStyle>>,
    rect: &dyn Fn(NodeId) -> Option<[f32; 4]>,
    scrollers: &HashMap<NodeId, slop_layout::ScrollOffset>,
    container: Option<NodeId>,
    port: [f32; 4],
    offset: [f32; 2],
    max: [f32; 2],
) -> Option<(NodeId, [f32; 2])> {
    let root = dom.document_element()?;
    let own = style(container.unwrap_or(root))?;
    let padding: [f32; 4] = std::array::from_fn(|i| {
        let basis = if i % 2 == 0 { port[3] } else { port[2] };
        own.snap.padding[i].as_ref().map_or(0.0, |l| l.resolve(basis)).max(0.0)
    });
    let mut container_wm = own.writing_mode;
    let mut container_rtl = own.direction.is_rtl();
    if container.is_none() {
        if let Some(body) = dom.children(root).iter().copied().find(|&c| dom.element(c).is_some_and(|e| e.is_html("body"))) {
            if let Some(bs) = style(body) {
                container_wm = bs.writing_mode;
                container_rtl = bs.direction.is_rtl();
            }
        }
    }
    let start = container.unwrap_or(Document::ROOT);
    for node in dom.composed_descendants(start) {
        if dom.element(node).is_none() {
            continue;
        }
        let Some(s) = style(node) else { continue };
        if !s.snap.initial_target || s.display == slop_style::Display::None {
            continue;
        }
        // Check that `container` is `node`'s nearest ancestor scroll container
        // that `node` scrolls with.
        let mut p = dom.flat_parent(node);
        let mut reached_container = container.is_none();
        let mut captured = false;
        while let Some(a) = p {
            if Some(a) == container {
                reached_container = true;
                break;
            }
            let is_body = dom.element(a).is_some_and(|e| e.is_html("body"));
            if a != root
                && (!is_body || scrollers.contains_key(&a))
                && scrolls_with(dom, style, node, Some(a))
                && (scrollers.contains_key(&a) || style(a).is_some_and(|ps| ps.overflow_scroll_container))
            {
                captured = true;
                break;
            }
            p = dom.flat_parent(a);
        }
        if !reached_container || captured || !scrolls_with(dom, style, node, container) {
            continue;
        }
        // Resolve the target's border box; for inline elements split around
        // block descendants (e.g. `<span><div></div></span>`), union rendered
        // descendant rects.
        let target_rect = rect(node).or_else(|| {
            let mut acc: Option<[f32; 4]> = None;
            for d in dom.composed_descendants(node) {
                if let Some(r) = rect(d) {
                    acc = Some(match acc {
                        None => r,
                        Some(u) => {
                            let x0 = u[0].min(r[0]);
                            let y0 = u[1].min(r[1]);
                            let x1 = (u[0] + u[2]).max(r[0] + r[2]);
                            let y1 = (u[1] + u[3]).max(r[1] + r[3]);
                            [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
                        }
                    });
                }
            }
            acc
        });
        let Some([x, y, w, h]) = target_rect else { continue };
        let m = s.snap.margin;
        let area_rect = [
            x - m[3] - port[0] + offset[0],
            y - m[0] - port[1] + offset[1],
            (w + m[1] + m[3]).max(0.0),
            (h + m[0] + m[2]).max(0.0),
        ];
        // `scroll-snap-align` governs alignment; `none` defaults to `start`.
        let block = if s.snap.align[0] == SnapAlign::None { SnapAlign::Start } else { s.snap.align[0] };
        let inline = if s.snap.align[1] == SnapAlign::None { SnapAlign::Start } else { s.snap.align[1] };
        let flip = |a: SnapAlign| match a {
            SnapAlign::Start => SnapAlign::End,
            SnapAlign::End => SnapAlign::Start,
            other => other,
        };
        let phys_align = if container_wm == 0 {
            [if container_rtl { flip(inline) } else { inline }, block]
        } else {
            let flip_x = matches!(container_wm, 1 | 4);
            let flip_y = (container_wm == 3) != container_rtl;
            [if flip_x { flip(block) } else { block }, if flip_y { flip(inline) } else { inline }]
        };
        let pos: [f32; 2] = std::array::from_fn(|axis| {
            let (pad_start, pad_end) = if axis == 0 { (padding[3], padding[1]) } else { (padding[0], padding[2]) };
            let snap_port = (port[2 + axis] - pad_start - pad_end).max(0.0);
            let (a_start, a_size) = (area_rect[axis], area_rect[axis + 2]);
            let raw = match phys_align[axis] {
                SnapAlign::Start | SnapAlign::None => a_start - pad_start,
                SnapAlign::End => a_start + a_size - pad_start - snap_port,
                SnapAlign::Center => a_start + a_size / 2.0 - pad_start - snap_port / 2.0,
            };
            raw.clamp(0.0, max[axis].max(0.0))
        });
        return Some((node, pos));
    }
    None
}

/// Choose one preferred snap target from `candidates` (in flat tree order)
/// when several areas align at the chosen snap offset (§6.2).
pub fn pick_preferred_target(
    candidates: &[NodeId],
    other_axis: &[NodeId],
    ctx: Option<&SnapContext<'_>>,
) -> Option<NodeId> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    let pick_innermost_common = |pool: &[NodeId]| -> NodeId {
        if let Some(ctx) = ctx {
            let innermost: Vec<NodeId> = pool
                .iter()
                .copied()
                .filter(|&a| !pool.iter().any(|&b| b != a && is_ancestor_or_self(ctx.dom, a, b)))
                .collect();
            let list = if innermost.is_empty() { pool } else { &innermost };
            if let Some(&c) = list.iter().find(|n| other_axis.contains(n)) {
                return c;
            }
            return list[0];
        }
        pool.iter().copied().find(|n| other_axis.contains(n)).unwrap_or(pool[0])
    };
    if let Some(ctx) = ctx {
        if let Some(focused) = ctx.focused {
            let focused_hits: Vec<NodeId> = candidates.iter().copied().filter(|&c| is_ancestor_or_self(ctx.dom, c, focused)).collect();
            if !focused_hits.is_empty() {
                return Some(pick_innermost_common(&focused_hits));
            }
        }
        if let Some(target) = ctx.target {
            let target_hits: Vec<NodeId> = candidates.iter().copied().filter(|&c| is_ancestor_or_self(ctx.dom, c, target)).collect();
            if !target_hits.is_empty() {
                return Some(pick_innermost_common(&target_hits));
            }
        }
    }
    Some(pick_innermost_common(candidates))
}

impl SnapContainer {
    /// The snap container `container` (`None`: the viewport, which takes
    /// `scroll-snap-type` from the root element, §5.1) when it has a snap
    /// type. `port` is its scrollport in page coordinates now (the padding
    /// box, or the viewport at the page's scroll position), `offset` its
    /// scroll offset now and `max` how far it scrolls. `rect` gives border
    /// boxes in page coordinates as laid out now; `scrollers` are the
    /// elements that scroll their own overflow.
    #[allow(clippy::too_many_arguments)]
    pub fn collect(
        dom: &Document,
        style: &dyn Fn(NodeId) -> Option<std::rc::Rc<ComputedStyle>>,
        rect: &dyn Fn(NodeId) -> Option<[f32; 4]>,
        scrollers: &HashMap<NodeId, slop_layout::ScrollOffset>,
        container: Option<NodeId>,
        port: [f32; 4],
        offset: [f32; 2],
        max: [f32; 2],
    ) -> Option<SnapContainer> {
        let root = dom.document_element()?;
        let own = style(container.unwrap_or(root))?;
        if own.snap.axes == 0 {
            return None;
        }
        let padding: [f32; 4] = std::array::from_fn(|i| {
            let basis = if i % 2 == 0 { port[3] } else { port[2] };
            own.snap.padding[i].as_ref().map_or(0.0, |l| l.resolve(basis)).max(0.0)
        });
        // CSS Writing Modes 4 §7.2 (Principal Writing Mode): for the viewport,
        // writing-mode and direction propagate from <body> when present.
        let mut container_wm = own.writing_mode;
        let mut container_rtl = own.direction.is_rtl();
        let mut axes = own.snap.axes;
        if container.is_none() {
            if let Some(body) = dom.children(root).iter().copied().find(|&c| dom.element(c).is_some_and(|e| e.is_html("body"))) {
                if let Some(bs) = style(body) {
                    container_wm = bs.writing_mode;
                    container_rtl = bs.direction.is_rtl();
                    if own.snap.logical && (own.writing_mode != 0) != (container_wm != 0) {
                        axes = ((axes & 1) << 1) | ((axes & 2) >> 1);
                    }
                }
            }
        }
        let mut areas = Vec::new();
        let start = container.unwrap_or(Document::ROOT);
        for node in dom.composed_descendants(start) {
            if dom.element(node).is_none() {
                continue;
            }
            let Some(s) = style(node) else { continue };
            if s.snap.align == [SnapAlign::None; 2] {
                continue;
            }
            // Per axis, the nearest ancestor scroll container that `node`
            // scrolls with captures its snap alignment (CSS Scroll Snap 1 §5.1,
            // CSS Overflow 4 single-axis `clip`).
            let mut p = dom.flat_parent(node);
            let mut reached_container = container.is_none();
            let mut captured_x = false;
            let mut captured_y = false;
            let mut nearest_sc_wm: Option<(u8, bool)> = None;
            while let Some(a) = p {
                if Some(a) == container {
                    reached_container = true;
                    break;
                }
                let is_body = dom.element(a).is_some_and(|e| e.is_html("body"));
                if a != root
                    && (!is_body || scrollers.contains_key(&a))
                    && scrolls_with(dom, style, node, Some(a))
                {
                    let a_style = style(a);
                    let a_sc_x = scrollers.get(&a).is_some_and(|so| so.x > 0.0)
                        || a_style.as_ref().is_some_and(|ps| ps.overflow_sc_x);
                    let a_sc_y = scrollers.get(&a).is_some_and(|so| so.y > 0.0)
                        || a_style.as_ref().is_some_and(|ps| ps.overflow_sc_y);
                    if a_sc_x || a_sc_y {
                        if let Some(ps) = a_style.as_ref() {
                            nearest_sc_wm.get_or_insert((ps.writing_mode, ps.direction.is_rtl()));
                        }
                    }
                    if a_sc_x {
                        captured_x = true;
                    }
                    if a_sc_y {
                        captured_y = true;
                    }
                    if captured_x && captured_y {
                        break;
                    }
                }
                p = dom.flat_parent(a);
            }
            if !reached_container {
                continue;
            }
            let (align_wm, align_rtl) = nearest_sc_wm.unwrap_or((container_wm, container_rtl));
            let mut align = s.snap.align_xy_for(align_wm, align_rtl);
            if captured_x {
                align[0] = SnapAlign::None;
            }
            if captured_y {
                align[1] = SnapAlign::None;
            }
            if align == [SnapAlign::None; 2] {
                continue;
            }
            let Some([x, y, w, h]) = rect(node) else { continue };
            if !scrolls_with(dom, style, node, container) {
                continue;
            }
            let m = s.snap.margin;
            areas.push(SnapArea {
                node,
                rect: [x - m[3] - port[0] + offset[0], y - m[0] - port[1] + offset[1], (w + m[1] + m[3]).max(0.0), (h + m[0] + m[2]).max(0.0)],
                align,
                always: s.snap.always,
                stop_before: s.snap.stop_before,
            });
        }
        Some(SnapContainer {
            axes,
            mandatory: own.snap.mandatory,
            pair: own.snap.pair,
            vertical_writing: container_wm != 0,
            port: [port[2], port[3]],
            padding,
            max,
            areas,
        })
    }

    /// Where a scroll from `from` towards `dest` comes to rest (§6.2).
    pub fn snap(&self, from: [f32; 2], dest: [f32; 2], intent: Intent) -> [f32; 2] {
        self.snap_with_targets(from, dest, intent, None).pos
    }

    /// Like [`Self::snap`], also reporting the snapped target element and all
    /// aligned snap areas on each physical axis.
    pub fn snap_with_targets(&self, from: [f32; 2], dest: [f32; 2], intent: Intent, ctx: Option<&SnapContext<'_>>) -> SnapResult {
        let clamped_dest = [dest[0].clamp(0.0, self.max[0].max(0.0)), dest[1].clamp(0.0, self.max[1].max(0.0))];
        let pos = if self.pair && self.axes == 3 {
            self.snap_pair(from, clamped_dest, intent)
        } else if self.axes == 3 {
            self.snap_both(from, clamped_dest, intent)
        } else {
            std::array::from_fn(|axis| {
                if self.axes & (1 << axis) == 0 {
                    clamped_dest[axis]
                } else {
                    self.snap_axis_filtered(axis, from[axis], clamped_dest[axis], intent, Some(clamped_dest[1 - axis]))
                }
            })
        };
        let aligned = [self.aligned_nodes_at(0, pos), self.aligned_nodes_at(1, pos)];
        let targets = [
            if self.axes & 1 != 0 { pick_preferred_target(&aligned[0], &aligned[1], ctx) } else { None },
            if self.axes & 2 != 0 { pick_preferred_target(&aligned[1], &aligned[0], ctx) } else { None },
        ];
        SnapResult { pos, targets, aligned }
    }

    /// Physical snap targets for an already-known scroll offset `at`.
    pub fn targets_at(&self, at: [f32; 2], ctx: Option<&SnapContext<'_>>) -> ([Option<NodeId>; 2], [Vec<NodeId>; 2]) {
        let aligned = [self.aligned_nodes_at(0, at), self.aligned_nodes_at(1, at)];
        let targets = [
            if self.axes & 1 != 0 { pick_preferred_target(&aligned[0], &aligned[1], ctx) } else { None },
            if self.axes & 2 != 0 { pick_preferred_target(&aligned[1], &aligned[0], ctx) } else { None },
        ];
        (targets, aligned)
    }

    /// Convert physical `[x, y]` targets to logical `(block, inline)` targets for `SnapEvent`.
    pub fn logical_targets(&self, physical: [Option<NodeId>; 2]) -> (Option<NodeId>, Option<NodeId>) {
        if self.vertical_writing {
            (physical[0], physical[1])
        } else {
            (physical[1], physical[0])
        }
    }

    /// The snapport on an axis: where it starts within the scrollport
    /// (`scroll-padding`, §4.1) and its size.
    fn snapport(&self, axis: usize) -> (f32, f32) {
        let (pad_start, pad_end) = if axis == 0 { (self.padding[3], self.padding[1]) } else { (self.padding[0], self.padding[2]) };
        (pad_start, (self.port[axis] - pad_start - pad_end).max(0.0))
    }

    /// Whether `area` is visible in the snapport along `axis` when scrolled to `scroll_at`.
    fn area_visible_on(&self, area: &SnapArea, axis: usize, scroll_at: f32) -> bool {
        let (pad_start, port) = self.snapport(axis);
        let (lo, hi) = if port > 0.0 {
            (scroll_at + pad_start, scroll_at + pad_start + port)
        } else {
            (scroll_at, scroll_at + self.port[axis])
        };
        let a0 = area.rect[axis];
        let size = area.rect[axis + 2];
        let a1 = a0 + size;
        if size <= 0.0 || hi <= lo {
            a0 >= lo - 0.5 && a0 <= hi + 0.5
        } else {
            a1 > lo + 0.5 && a0 < hi - 0.5
        }
    }

    /// Whether `area` can ever be scrolled into view along `axis` within `[0, max]`.
    fn area_reachable_on(&self, area: &SnapArea, axis: usize) -> bool {
        let lo = 0.0;
        let hi = self.max[axis].max(0.0) + self.port[axis];
        let a0 = area.rect[axis];
        let size = area.rect[axis + 2];
        let a1 = a0 + size;
        if size <= 0.0 || hi <= lo {
            a0 >= lo - 0.5 && a0 <= hi + 0.5
        } else {
            a1 > lo + 0.5 && a0 < hi - 0.5
        }
    }

    /// Whether `area` is reachable on both axes (and usable under `pair` mode).
    fn area_eligible(&self, area: &SnapArea) -> bool {
        if self.pair && (area.align[0] == SnapAlign::None || area.align[1] == SnapAlign::None) {
            return false;
        }
        self.area_reachable_on(area, 0) && self.area_reachable_on(area, 1)
    }

    /// The scroll offset that aligns `area` on `axis` (§6.2.2), unclamped.
    pub fn aligned(&self, area: &SnapArea, axis: usize) -> Option<f32> {
        let (pad_start, port) = self.snapport(axis);
        let (start, size) = (area.rect[axis], area.rect[axis + 2]);
        Some(match area.align[axis] {
            SnapAlign::None => return None,
            SnapAlign::Start => start - pad_start,
            SnapAlign::End => start + size - pad_start - port,
            SnapAlign::Center => start + size / 2.0 - pad_start - port / 2.0,
        })
    }

    /// Clamped snap offset for `node` on `axis`, if `node` is an eligible snap area.
    pub fn node_position(&self, node: NodeId, axis: usize) -> Option<f32> {
        let max = self.max[axis].max(0.0);
        let area = self.areas.iter().find(|a| a.node == node && self.area_eligible(a))?;
        self.aligned(area, axis).map(|p| p.clamp(0.0, max))
    }

    /// Valid scroll-offset sub-intervals where `area` covers the snapport on
    /// `axis` without being occluded by smaller intruding snap areas (§6.3).
    fn covering_intervals(&self, area: &SnapArea, axis: usize, other_scroll: Option<f32>) -> Vec<(f32, f32)> {
        let (pad_start, port) = self.snapport(axis);
        let (start, size) = (area.rect[axis], area.rect[axis + 2]);
        if size <= port + 0.5 {
            return Vec::new();
        }
        if let Some(os) = other_scroll {
            if !self.area_visible_on(area, 1 - axis, os) {
                return Vec::new();
            }
        }
        let max = self.max[axis].max(0.0);
        let lo = (start - pad_start).max(0.0);
        let hi = (start + size - pad_start - port).min(max);
        if lo > hi + 0.5 {
            return Vec::new();
        }
        let mut intervals = vec![(lo, hi.max(lo))];
        for other in &self.areas {
            if other.node == area.node || !self.area_eligible(other) || other.align[axis] == SnapAlign::None {
                continue;
            }
            if let Some(os) = other_scroll {
                if !self.area_visible_on(other, 1 - axis, os) {
                    continue;
                }
            }
            let o_size = other.rect[axis + 2];
            // A non-covering snap area (o_size <= port) or a smaller covering
            // snap area (o_size < size) excludes `area`'s covering range across
            // every offset where `other` overlaps the snapport. A larger or
            // equal covering snap area only excludes its non-covering overhang.
            let mut exclude_bands: [(f32, f32); 2] = [(0.0, 0.0), (0.0, 0.0)];
            let band_count = if o_size <= port + 0.5 || o_size < size - 0.5 {
                exclude_bands[0] = (other.rect[axis] - pad_start - port, other.rect[axis] + o_size - pad_start);
                1
            } else {
                exclude_bands[0] = (other.rect[axis] - pad_start - port, other.rect[axis] - pad_start);
                exclude_bands[1] = (other.rect[axis] + o_size - pad_start - port, other.rect[axis] + o_size - pad_start);
                2
            };
            for &(ex0, ex1) in &exclude_bands[..band_count] {
                if ex1 <= ex0 + 0.5 {
                    continue;
                }
                let mut next = Vec::with_capacity(intervals.len() + 1);
                for (a, b) in intervals {
                    if ex1 <= a + 0.5 || ex0 >= b - 0.5 {
                        next.push((a, b));
                    } else {
                        if ex0 >= a - 0.5 {
                            next.push((a, ex0.max(a)));
                        }
                        if ex1 <= b + 0.5 {
                            next.push((ex1.min(b), b));
                        }
                    }
                }
                intervals = next;
                if intervals.is_empty() {
                    break;
                }
            }
            if intervals.is_empty() {
                break;
            }
        }
        intervals
    }

    /// Whether `area` covers the snapport on `axis` at `scroll_at` without any
    /// intruding non-covering snap area overlapping the snapport (§6.3).
    fn covers_without_intrusion(&self, area: &SnapArea, axis: usize, scroll_at: f32, other_scroll: Option<f32>) -> bool {
        self.covering_intervals(area, axis, other_scroll)
            .iter()
            .any(|&(a, b)| scroll_at >= a - 0.5 && scroll_at <= b + 0.5)
    }

    /// All eligible snap areas aligned at `pos` on `axis` (and visible on the
    /// orthogonal axis), in tree order.
    fn aligned_nodes_at(&self, axis: usize, pos: [f32; 2]) -> Vec<NodeId> {
        if self.axes & (1 << axis) == 0 {
            return Vec::new();
        }
        let max = self.max[axis].max(0.0);
        let other = 1 - axis;
        let mut visible_hits = Vec::new();
        let mut any_hits = Vec::new();
        for area in &self.areas {
            if !self.area_eligible(area) {
                continue;
            }
            let Some(at) = self.aligned(area, axis) else { continue };
            let clamped = at.clamp(0.0, max);
            let is_aligned = (clamped - pos[axis]).abs() <= 1.0
                || self.covers_without_intrusion(area, axis, pos[axis], Some(pos[other]));
            if is_aligned {
                any_hits.push(area.node);
                if self.area_visible_on(area, other, pos[other]) {
                    visible_hits.push(area.node);
                }
            }
        }
        if !visible_hits.is_empty() { visible_hits } else { any_hits }
    }

    /// Whether `node`'s snap area currently covers the snapport on `axis` at
    /// `scroll_at` without any intruding non-covering snap areas (§6.3).
    pub fn covers_area_at(&self, node: NodeId, axis: usize, scroll_at: f32, other_scroll: f32) -> bool {
        self.areas
            .iter()
            .find(|a| a.node == node && self.area_eligible(a))
            .is_some_and(|a| self.covers_without_intrusion(a, axis, scroll_at, Some(other_scroll)))
    }

    /// Whether `node`'s snap area is resting inside its covering range on `axis`
    /// at `pos` rather than at its direct `scroll-snap-align` position (§6.3).
    pub fn node_is_covering_at(&self, node: NodeId, axis: usize, pos: [f32; 2]) -> bool {
        let max = self.max[axis].max(0.0);
        self.areas
            .iter()
            .find(|a| a.node == node && self.area_eligible(a))
            .is_some_and(|a| {
                let at_aligned = self.aligned(a, axis).is_some_and(|p| (p.clamp(0.0, max) - pos[axis]).abs() <= 1.0);
                !at_aligned && self.covers_without_intrusion(a, axis, pos[axis], Some(pos[1 - axis]))
            })
    }

    /// Whether `node`'s snap area is visible along `axis` when scrolled to `scroll_at`.
    pub fn is_node_visible_at(&self, node: NodeId, axis: usize, scroll_at: f32) -> bool {
        self.areas
            .iter()
            .find(|a| a.node == node)
            .is_some_and(|a| self.area_visible_on(a, axis, scroll_at))
    }

    /// The snap positions on `axis`, one per area that aligns on it, in
    /// tree order.
    #[allow(dead_code)]
    pub fn positions(&self, axis: usize) -> Vec<f32> {
        let max = self.max[axis].max(0.0);
        self.areas.iter().filter(|a| self.area_eligible(a)).filter_map(|a| self.aligned(a, axis)).map(|p| p.clamp(0.0, max)).collect()
    }

    fn snap_pair(&self, from: [f32; 2], dest: [f32; 2], intent: Intent) -> [f32; 2] {
        let mx = self.max[0].max(0.0);
        let my = self.max[1].max(0.0);
        let mut candidates: Vec<([f32; 2], bool)> = Vec::new();
        for area in &self.areas {
            if !self.area_eligible(area) {
                continue;
            }
            let (Some(ax), Some(ay)) = (self.aligned(area, 0), self.aligned(area, 1)) else { continue };
            let px = if self.covers_without_intrusion(area, 0, dest[0], Some(ay.clamp(0.0, my))) {
                dest[0]
            } else {
                ax.clamp(0.0, mx)
            };
            let py = if self.covers_without_intrusion(area, 1, dest[1], Some(px)) {
                dest[1]
            } else {
                ay.clamp(0.0, my)
            };
            candidates.push(([px, py], area.always));
        }
        if candidates.is_empty() {
            return dest;
        }
        let dx = dest[0] - from[0];
        let dy = dest[1] - from[1];
        let dist2 = |p: [f32; 2]| (p[0] - dest[0]).powi(2) + (p[1] - dest[1]).powi(2);
        let chosen = match intent {
            Intent::Direction if dx.abs() > 0.5 && dy.abs() > 0.5 => {
                let best_x = candidates
                    .iter()
                    .map(|c| c.0)
                    .filter(|p| (p[0] - from[0]) * dx > 0.5)
                    .min_by(|a, b| (a[0] - dest[0]).abs().total_cmp(&(b[0] - dest[0]).abs()).then_with(|| dist2(*a).total_cmp(&dist2(*b))));
                let best_y = candidates
                    .iter()
                    .map(|c| c.0)
                    .filter(|p| (p[1] - from[1]) * dy > 0.5)
                    .min_by(|a, b| (a[1] - dest[1]).abs().total_cmp(&(b[1] - dest[1]).abs()).then_with(|| dist2(*a).total_cmp(&dist2(*b))));
                match (best_x, best_y) {
                    (Some(cx), Some(cy)) if (cx[0] - cy[0]).abs() > 0.5 || (cx[1] - cy[1]).abs() > 0.5 => {
                        let d_len = dx.hypot(dy);
                        let cos = |p: [f32; 2]| {
                            let vx = p[0] - from[0];
                            let vy = p[1] - from[1];
                            let v_len = vx.hypot(vy);
                            if v_len <= 1e-6 || d_len <= 1e-6 { -2.0 } else { (vx * dx + vy * dy) / (v_len * d_len) }
                        };
                        Some(if cos(cx) >= cos(cy) { cx } else { cy })
                    }
                    (Some(c), _) | (_, Some(c)) => Some(c),
                    (None, None) => candidates.iter().map(|c| c.0).min_by(|a, b| dist2(*a).total_cmp(&dist2(*b))),
                }
            }
            Intent::Direction if dx.abs() > 0.5 || dy.abs() > 0.5 => {
                candidates
                    .iter()
                    .map(|c| c.0)
                    .filter(|p| (p[0] - from[0]) * dx + (p[1] - from[1]) * dy > 0.5)
                    .min_by(|a, b| dist2(*a).total_cmp(&dist2(*b)))
                    .or_else(|| candidates.iter().map(|c| c.0).min_by(|a, b| dist2(*a).total_cmp(&dist2(*b))))
            }
            _ => candidates.iter().map(|c| c.0).min_by(|a, b| dist2(*a).total_cmp(&dist2(*b))),
        }
        .unwrap_or(dest);
        if !self.mandatory
            && ((chosen[0] - dest[0]).abs() > self.port[0] * PROXIMITY
                || (chosen[1] - dest[1]).abs() > self.port[1] * PROXIMITY)
        {
            return dest;
        }
        chosen
    }

    fn snap_both(&self, from: [f32; 2], dest: [f32; 2], intent: Intent) -> [f32; 2] {
        let has_x = self.areas.iter().any(|a| self.area_eligible(a) && a.align[0] != SnapAlign::None);
        let has_y = self.areas.iter().any(|a| self.area_eligible(a) && a.align[1] != SnapAlign::None);
        let ix = if has_x { self.snap_axis_filtered(0, from[0], dest[0], intent, None) } else { dest[0] };
        let iy = if has_y { self.snap_axis_filtered(1, from[1], dest[1], intent, None) } else { dest[1] };

        let x_vis_at = |x: f32, y: f32| -> bool {
            if !has_x {
                return true;
            }
            let mx = self.max[0].max(0.0);
            self.areas.iter().any(|a| {
                self.area_eligible(a)
                    && self.area_visible_on(a, 1, y)
                    && self.aligned(a, 0).is_some_and(|at| (at.clamp(0.0, mx) - x).abs() <= 1.0 || self.covers_without_intrusion(a, 0, x, Some(y)))
            })
        };
        let y_vis_at = |x: f32, y: f32| -> bool {
            if !has_y {
                return true;
            }
            let my = self.max[1].max(0.0);
            self.areas.iter().any(|a| {
                self.area_eligible(a)
                    && self.area_visible_on(a, 0, x)
                    && self.aligned(a, 1).is_some_and(|at| (at.clamp(0.0, my) - y).abs() <= 1.0 || self.covers_without_intrusion(a, 1, y, Some(x)))
            })
        };

        if x_vis_at(ix, iy) && y_vis_at(ix, iy) {
            return [ix, iy];
        }

        // Independent axis snapping chose a point where at least one axis has
        // no visible aligned snap area: evaluate 2D valid visible combinations.
        let mx = self.max[0].max(0.0);
        let my = self.max[1].max(0.0);
        let mut valid: Vec<[f32; 2]> = Vec::new();
        let mut x_areas: Vec<(&SnapArea, f32)> = Vec::new();
        let mut y_areas: Vec<(&SnapArea, f32)> = Vec::new();
        for a in &self.areas {
            if !self.area_eligible(a) {
                continue;
            }
            let ax = self.aligned(a, 0).map(|v| v.clamp(0.0, mx));
            let ay = self.aligned(a, 1).map(|v| v.clamp(0.0, my));
            if let Some(px) = ax {
                x_areas.push((a, px));
            }
            if let Some(py) = ay {
                y_areas.push((a, py));
            }
            if let (Some(px), Some(py)) = (ax, ay) {
                let cx = if self.covers_without_intrusion(a, 0, dest[0], Some(py)) { dest[0] } else { px };
                let cy = if self.covers_without_intrusion(a, 1, dest[1], Some(cx)) { dest[1] } else { py };
                valid.push([cx, cy]);
            }
        }
        // Single-axis areas paired with the best visible area on the other axis.
        if !has_y {
            for &(a, px) in &x_areas {
                if self.area_visible_on(a, 1, dest[1]) {
                    valid.push([px, dest[1]]);
                }
            }
        } else if !has_x {
            for &(a, py) in &y_areas {
                if self.area_visible_on(a, 0, dest[0]) {
                    valid.push([dest[0], py]);
                }
            }
        } else if x_areas.len().saturating_mul(y_areas.len()) <= 4096 {
            for &(ax, px) in &x_areas {
                for &(ay, py) in &y_areas {
                    if ax.node == ay.node {
                        continue;
                    }
                    let cx = if self.covers_without_intrusion(ax, 0, dest[0], Some(py)) { dest[0] } else { px };
                    let cy = if self.covers_without_intrusion(ay, 1, dest[1], Some(cx)) { dest[1] } else { py };
                    if self.area_visible_on(ax, 1, cy) && self.area_visible_on(ay, 0, cx) {
                        valid.push([cx, cy]);
                    }
                }
            }
        }
        if valid.is_empty() {
            return [ix, iy];
        }
        let dist2 = |p: [f32; 2]| (p[0] - dest[0]).powi(2) + (p[1] - dest[1]).powi(2);
        let dx = dest[0] - from[0];
        let dy = dest[1] - from[1];
        let chosen = match intent {
            Intent::Direction if dx.abs() > 0.5 || dy.abs() > 0.5 => {
                valid
                    .iter()
                    .copied()
                    .filter(|p| (p[0] - from[0]) * dx + (p[1] - from[1]) * dy > 0.5)
                    .min_by(|a, b| dist2(*a).total_cmp(&dist2(*b)))
                    .or_else(|| valid.iter().copied().min_by(|a, b| dist2(*a).total_cmp(&dist2(*b))))
            }
            _ => valid.iter().copied().min_by(|a, b| dist2(*a).total_cmp(&dist2(*b))),
        }
        .unwrap_or([ix, iy]);
        if !self.mandatory {
            let rx = if (chosen[0] - dest[0]).abs() > self.port[0] * PROXIMITY { dest[0] } else { chosen[0] };
            let ry = if (chosen[1] - dest[1]).abs() > self.port[1] * PROXIMITY { dest[1] } else { chosen[1] };
            return [rx, ry];
        }
        chosen
    }

    fn snap_axis_filtered(&self, axis: usize, from: f32, dest: f32, intent: Intent, other_scroll: Option<f32>) -> f32 {
        let max = self.max[axis].max(0.0);
        let (pad_start, port) = self.snapport(axis);
        let other = 1 - axis;
        // Collect (position, `scroll-snap-stop: always`, covering range) for
        // eligible areas; prefer areas visible on the orthogonal axis when
        // `other_scroll` is fixed (single-axis snapping, §5.1).
        let build = |require_visible: bool| -> Vec<(f32, bool, Option<(f32, f32)>)> {
            let mut positions = Vec::new();
            for area in &self.areas {
                if !self.area_eligible(area) {
                    continue;
                }
                if require_visible {
                    if let Some(os) = other_scroll {
                        if !self.area_visible_on(area, other, os) {
                            continue;
                        }
                    }
                }
                let (start, size) = (area.rect[axis], area.rect[axis + 2]);
                let Some(at) = self.aligned(area, axis) else { continue };
                // An area larger than the snapport may rest anywhere inside its
                // valid non-occluded covering sub-intervals, including their
                // boundary edges (§6.3).
                let mut covers = None;
                if size > port + 0.5 {
                    covers = Some((start - pad_start, start + size - pad_start - port));
                    for (r0, r1) in self.covering_intervals(area, axis, other_scroll) {
                        if dest >= r0 - 0.5 && dest <= r1 + 0.5 {
                            positions.push((dest, false, None));
                        }
                        positions.push((r0, false, None));
                        positions.push((r1, false, None));
                    }
                }
                positions.push((at.clamp(0.0, max), area.always, covers));
            }
            positions
        };
        let positions = if other_scroll.is_some() {
            let vis = build(true);
            if vis.is_empty() { build(false) } else { vis }
        } else {
            build(false)
        };
        if positions.is_empty() {
            return dest;
        }
        let closest = |list: &mut dyn Iterator<Item = f32>| list.min_by(|a, b| (a - dest).abs().total_cmp(&(b - dest).abs()));
        let moved = dest - from;
        let mut chosen = match intent {
            Intent::Direction if moved.abs() > 0.5 => {
                let ahead = |p: f32| (p - from) * moved.signum() > 0.5;
                closest(&mut positions.iter().map(|p| p.0).filter(|&p| ahead(p)))
                    .or_else(|| closest(&mut positions.iter().map(|p| p.0)))
            }
            _ => closest(&mut positions.iter().map(|p| p.0)),
        }
        .unwrap_or(dest);
        // `scroll-snap-stop: always` areas are not passed over (§6.2.3).
        // For directional scrolls, a `scroll-snap-stop: always` snap position
        // must stop the scroll even when the destination lies inside that
        // area's covering range; for explicit end-position scrolls (`scrollTo`),
        // resting inside the covering area is permitted.
        if (chosen - from).abs() > 0.5 {
            let dir = (chosen - from).signum();
            let first = positions
                .iter()
                .filter(|p| p.1 && (p.0 - from) * dir > 0.5 && (chosen - p.0) * dir > 0.5)
                .filter(|p| intent == Intent::Direction || p.2.is_none_or(|(lo, hi)| chosen < lo - 0.5 || chosen > hi + 0.5))
                .map(|p| p.0)
                .min_by(|a, b| (a - from).abs().total_cmp(&(b - from).abs()));
            if let Some(stop) = first {
                chosen = stop;
            }
        }
        if !self.mandatory && (chosen - dest).abs() > self.port[axis] * PROXIMITY {
            return dest;
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slides(n: usize, h: f32, align: SnapAlign) -> Vec<SnapArea> {
        (0..n).map(|i| SnapArea { node: i + 1, rect: [0.0, i as f32 * h, 100.0, h], align: [SnapAlign::None, align], always: false, stop_before: false }).collect()
    }

    fn container(areas: Vec<SnapArea>, mandatory: bool) -> SnapContainer {
        let max = areas.iter().map(|a| a.rect[1] + a.rect[3]).fold(0.0, f32::max) - 100.0;
        SnapContainer { axes: 2, mandatory, pair: false, vertical_writing: false, port: [100.0, 100.0], padding: [0.0; 4], max: [0.0, max], areas }
    }

    #[test]
    fn end_intent_goes_to_closest() {
        let c = container(slides(5, 100.0, SnapAlign::Start), true);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 140.0], Intent::End), [0.0, 100.0]);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 160.0], Intent::End), [0.0, 200.0]);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 9999.0], Intent::End), [0.0, 400.0]);
    }

    #[test]
    fn direction_intent_moves_on_even_a_little() {
        let c = container(slides(5, 100.0, SnapAlign::Start), true);
        assert_eq!(c.snap([0.0, 100.0], [0.0, 120.0], Intent::Direction), [0.0, 200.0]);
        assert_eq!(c.snap([0.0, 100.0], [0.0, 80.0], Intent::Direction), [0.0, 0.0]);
        // Past the end there is nothing further: it stays at the last one.
        assert_eq!(c.snap([0.0, 400.0], [0.0, 440.0], Intent::Direction), [0.0, 400.0]);
    }

    #[test]
    fn center_and_end_alignment_and_padding() {
        let mut c = container(slides(5, 50.0, SnapAlign::Center), true);
        c.max = [0.0, 150.0];
        // Area 2 is 100..150; centred in a 100 px port, the port starts at 75.
        assert_eq!(c.snap([0.0, 0.0], [0.0, 70.0], Intent::End), [0.0, 75.0]);
        // `scroll-padding-top: 20px`: area 1 (50..100) starts the snapport at 30.
        let mut c = container(slides(5, 50.0, SnapAlign::Start), true);
        c.max = [0.0, 150.0];
        c.padding = [20.0, 0.0, 0.0, 0.0];
        assert_eq!(c.snap([0.0, 0.0], [0.0, 40.0], Intent::End), [0.0, 30.0]);
        let mut c = container(slides(5, 50.0, SnapAlign::End), true);
        c.max = [0.0, 150.0];
        // Area 3 ends at 200, the port's end there means a scroll of 100.
        assert_eq!(c.snap([0.0, 0.0], [0.0, 110.0], Intent::End), [0.0, 100.0]);
    }

    #[test]
    fn proximity_only_snaps_when_near() {
        let c = container(slides(5, 100.0, SnapAlign::Start), false);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 110.0], Intent::End), [0.0, 100.0]);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 150.0], Intent::End), [0.0, 150.0]);
    }

    #[test]
    fn stop_always_is_not_passed() {
        let mut areas = slides(5, 100.0, SnapAlign::Start);
        areas[1].always = true;
        let c = container(areas, true);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 300.0], Intent::End), [0.0, 100.0]);
        assert_eq!(c.snap([0.0, 100.0], [0.0, 300.0], Intent::End), [0.0, 300.0]);
    }

    #[test]
    fn large_area_can_rest_inside() {
        let areas = vec![
            SnapArea { node: 1, rect: [0.0, 0.0, 100.0, 100.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
            SnapArea { node: 2, rect: [0.0, 100.0, 100.0, 500.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
            SnapArea { node: 3, rect: [0.0, 600.0, 100.0, 100.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
        ];
        let c = container(areas, true);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 300.0], Intent::End), [0.0, 300.0]);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 30.0], Intent::End), [0.0, 0.0]);
    }

    #[test]
    fn stop_always_stops_at_large_area_on_direction_and_allows_end_inside() {
        let mut areas = vec![
            SnapArea { node: 1, rect: [0.0, 0.0, 100.0, 100.0], align: [SnapAlign::None, SnapAlign::Start], always: true, stop_before: false },
            SnapArea { node: 2, rect: [0.0, 100.0, 100.0, 200.0], align: [SnapAlign::None, SnapAlign::Start], always: true, stop_before: false },
        ];
        areas.push(SnapArea { node: 3, rect: [0.0, 300.0, 100.0, 100.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false });
        let c = container(areas, true);
        // Directional scroll from 0 past the always snap point at 100 must stop at 100.
        assert_eq!(c.snap([0.0, 0.0], [0.0, 150.0], Intent::Direction), [0.0, 100.0]);
        // Once at 100, scrolling further inside the covering area is allowed.
        assert_eq!(c.snap([0.0, 100.0], [0.0, 150.0], Intent::Direction), [0.0, 150.0]);
        // Explicit end-position scroll inside the covering area may rest there.
        assert_eq!(c.snap([0.0, 0.0], [0.0, 150.0], Intent::End), [0.0, 150.0]);
        // Past it, the always area stops the scroll at its start.
        assert_eq!(c.snap([0.0, 0.0], [0.0, 300.0], Intent::End), [0.0, 100.0]);
    }

    #[test]
    fn axis_without_snap_is_only_clamped() {
        let mut c = container(slides(5, 100.0, SnapAlign::Start), true);
        c.axes = 1;
        assert_eq!(c.snap([0.0, 0.0], [0.0, 140.0], Intent::End), [0.0, 140.0]);
        assert_eq!(c.snap([0.0, 0.0], [0.0, 999.0], Intent::End), [0.0, 400.0]);
    }

    #[test]
    fn both_axes_snaps_to_visible_areas() {
        let c = SnapContainer {
            axes: 3,
            mandatory: true,
            pair: false,
            vertical_writing: false,
            port: [600.0, 600.0],
            padding: [0.0; 4],
            max: [1400.0, 1400.0],
            areas: vec![
                SnapArea { node: 1, rect: [0.0, 0.0, 200.0, 200.0], align: [SnapAlign::Start, SnapAlign::Start], always: false, stop_before: false },
                SnapArea { node: 2, rect: [0.0, 800.0, 200.0, 200.0], align: [SnapAlign::Start, SnapAlign::Start], always: false, stop_before: false },
                SnapArea { node: 3, rect: [800.0, 0.0, 200.0, 200.0], align: [SnapAlign::Start, SnapAlign::Start], always: false, stop_before: false },
            ],
        };
        assert_eq!(c.snap([0.0, 0.0], [500.0, 600.0], Intent::End), [0.0, 800.0]);
        assert_eq!(c.snap([0.0, 0.0], [600.0, 500.0], Intent::End), [800.0, 0.0]);
    }

    #[test]
    fn pair_ignores_single_axis_areas() {
        let c = SnapContainer {
            axes: 3,
            mandatory: true,
            pair: true,
            vertical_writing: false,
            port: [200.0, 200.0],
            padding: [0.0; 4],
            max: [800.0, 800.0],
            areas: vec![
                SnapArea { node: 1, rect: [200.0, 200.0, 100.0, 100.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
                SnapArea { node: 2, rect: [300.0, 300.0, 100.0, 100.0], align: [SnapAlign::Start, SnapAlign::None], always: false, stop_before: false },
                SnapArea { node: 3, rect: [400.0, 400.0, 100.0, 100.0], align: [SnapAlign::Start, SnapAlign::Start], always: false, stop_before: false },
            ],
        };
        assert_eq!(c.snap([0.0, 0.0], [0.0, 0.0], Intent::End), [400.0, 400.0]);
    }

    #[test]
    fn smaller_covering_area_excludes_larger_covering_area() {
        let c = SnapContainer {
            axes: 2,
            mandatory: true,
            pair: false,
            vertical_writing: false,
            port: [200.0, 200.0],
            padding: [0.0; 4],
            max: [0.0, 800.0],
            areas: vec![
                SnapArea { node: 1, rect: [0.0, 0.0, 100.0, 1000.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
                SnapArea { node: 2, rect: [0.0, 100.0, 100.0, 310.0], align: [SnapAlign::None, SnapAlign::Start], always: false, stop_before: false },
            ],
        };
        assert!(!c.covers_area_at(1, 1, 200.0, 0.0));
        assert!(c.covers_area_at(2, 1, 200.0, 0.0));
        assert_eq!(c.targets_at([0.0, 200.0], None).0[1], Some(2));
    }
}
