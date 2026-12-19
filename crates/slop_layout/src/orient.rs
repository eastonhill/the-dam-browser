//! Vertical writing modes (CSS Writing Modes 3), by turning boxes.
//!
//! Layout works in one coordinate system: the inline axis runs right and
//! the block axis down. A box in a vertical writing mode is laid out in its
//! own logical coordinates, which are that system turned: this pass rewrites
//! each box's style into the logical terms of the writing mode it is laid
//! out in (its width is its physical height, its top margin its physical
//! right one in `vertical-rl`, ...), and wraps each box whose writing mode
//! is not its parent's (an orthogonal flow, or a flip of the block
//! direction) in a box that faces the parent. Layout turns the wrapped
//! box's content back to the parent's coordinates (see
//! `Engine::layout_orthogonal`).

use crate::boxes::{BlockBox, Content, Item, Kind};
use slop_style::{ComputedStyle, Float, Length, Position, Size};
use std::rc::Rc;

/// Writing modes as `ComputedStyle::writing_mode` has them.
pub(crate) const HORIZONTAL: u8 = 0;
pub(crate) const VERTICAL_RL: u8 = 1;
pub(crate) const VERTICAL_LR: u8 = 2;
pub(crate) const SIDEWAYS_LR: u8 = 3;
/// Laid out as vertical-rl, with every glyph turned (none upright).
pub(crate) const SIDEWAYS_RL: u8 = 4;

/// The physical side (top, right, bottom, left) that is logical side `i`
/// in writing mode `mode`. Corners (top-left, top-right, bottom-right,
/// bottom-left) map the same way.
pub(crate) fn side(mode: u8, i: usize) -> usize {
    match mode {
        VERTICAL_RL | SIDEWAYS_RL => (i + 1) % 4,
        VERTICAL_LR => [3, 2, 1, 0][i],
        SIDEWAYS_LR => [3, 0, 1, 2][i],
        _ => i,
    }
}

fn corner(mode: u8, i: usize) -> usize {
    match mode {
        VERTICAL_RL | SIDEWAYS_RL => (i + 1) % 4,
        VERTICAL_LR => [0, 3, 2, 1][i],
        SIDEWAYS_LR => [3, 0, 1, 2][i],
        _ => i,
    }
}

fn sides<T: Clone>(a: &[T; 4], mode: u8) -> [T; 4] {
    std::array::from_fn(|i| a[side(mode, i)].clone())
}

/// `s` (in physical terms) in the logical terms of writing mode `mode`.
pub(crate) fn to_logical(s: &ComputedStyle, mode: u8) -> ComputedStyle {
    let mut o = s.clone();
    if mode == HORIZONTAL {
        return o;
    }
    o.margin = sides(&s.margin, mode);
    o.padding = sides(&s.padding, mode);
    o.border_width = sides(&s.border_width, mode);
    o.border_color = sides(&s.border_color, mode);
    o.border_radius = std::array::from_fn(|i| s.border_radius[corner(mode, i)].clone());
    let turn_inset = |edges: &[Length; 4], radii: &[Length; 4], radii_y: &Option<[Length; 4]>| {
        let rx_src = radii_y.as_ref().unwrap_or(radii);
        let new_rx = std::array::from_fn(|i| rx_src[corner(mode, i)].clone());
        let new_ry = std::array::from_fn(|i| radii[corner(mode, i)].clone());
        slop_style::ClipShape::Inset {
            edges: sides(edges, mode),
            radii: new_rx,
            radii_y: Some(new_ry),
        }
    };
    if let Some(slop_style::ClipShape::Inset { edges, radii, radii_y }) = &s.clip_shape {
        o.clip_shape = Some(turn_inset(edges, radii, radii_y));
    }
    if let Some(boxed) = &s.shape_outside {
        if let (slop_style::ClipShape::Inset { edges, radii, radii_y }, cbox) = &**boxed {
            o.shape_outside = Some(Box::new((turn_inset(edges, radii, radii_y), *cbox)));
        }
    }
    if let slop_style::ObjectViewBox::Inset(edges) = &s.object_view_box {
        o.object_view_box = slop_style::ObjectViewBox::Inset(sides(edges, mode));
    }
    let offsets = sides(&[s.top.clone(), s.right.clone(), s.bottom.clone(), s.left.clone()], mode);
    [o.top, o.right, o.bottom, o.left] = offsets;
    o.width = s.height.clone();
    o.height = s.width.clone();
    o.min_width = s.min_height.clone();
    o.min_height = s.min_width.clone();
    o.max_width = s.max_height.clone();
    o.max_height = s.max_width.clone();
    o.width_fit = s.height_fit;
    o.height_fit = s.width_fit;
    o.width_intrinsic = s.height_intrinsic;
    o.height_intrinsic = s.width_intrinsic;
    o.height_stretch = o.height_intrinsic == 5;
    o.width_fit_limit = s.height_fit_limit.clone();
    o.height_fit_limit = s.width_fit_limit.clone();
    o.min_width_auto = s.min_height_auto;
    o.min_height_auto = s.min_width_auto;
    o.max_width_fit = s.max_height_fit;
    o.max_height_fit = s.max_width_fit;
    o.min_width_intrinsic = s.min_height_intrinsic;
    o.min_height_intrinsic = s.min_width_intrinsic;
    o.max_width_intrinsic = s.max_height_intrinsic;
    o.max_height_intrinsic = s.max_width_intrinsic;
    o.aspect_ratio = s.aspect_ratio.filter(|r| *r > 0.0).map(|r| 1.0 / r);
    o.contain_intrinsic = [s.contain_intrinsic[1], s.contain_intrinsic[0]];
    o.contain_intrinsic_auto = [s.contain_intrinsic_auto[1], s.contain_intrinsic_auto[0]];
    o.overflow_x = s.overflow_y;
    o.overflow_y = s.overflow_x;
    o.overflow_scroll = s.overflow_scroll_x;
    o.overflow_scroll_x = s.overflow_scroll;
    o.overflow_sc_x = s.overflow_sc_y;
    o.overflow_sc_y = s.overflow_sc_x;
    // `border-spacing` is already logical (first = inline, second = block; CSS Writing Modes 3 §7.2).
    o
}

/// How a box in writing mode `own` turns inside a parent in `parent`:
/// the code `Engine::layout_orthogonal` reads from `orthogonal`.
fn relation(parent: u8, own: u8) -> u8 {
    1 + parent * 5 + own
}

/// The parent's and the box's writing modes from a relation code.
pub(crate) fn modes(code: u8) -> (u8, u8) {
    ((code - 1) / 5, (code - 1) % 5)
}

/// Put the root, laid out in the viewport's writing mode `principal`, in a
/// wrapper that turns it into the page's physical terms.
pub(crate) fn wrap_for_viewport(root: &mut BlockBox, principal: u8) {
    let mut style = ComputedStyle::initial();
    style.orthogonal = relation(HORIZONTAL, principal);
    let inner = BlockBox {
        node: root.node,
        style: root.style.clone(),
        kind: std::mem::replace(&mut root.kind, Kind::Block),
        content: std::mem::replace(&mut root.content, Content::Blocks(Vec::new())),
        marker: root.marker.take(),
    };
    root.style = Rc::new(style);
    root.content = Content::Blocks(vec![inner]);
}

/// Whether any box of the tree is in a vertical writing mode.
pub(crate) fn any_vertical(b: &BlockBox) -> bool {
    if b.style.writing_mode != HORIZONTAL {
        return true;
    }
    let inline_boxes = |items: &[Item]| {
        items.iter().any(|i| match i {
            Item::Box(c) | Item::Float(c) | Item::Abs(c) => any_vertical(c),
            Item::Text { style, .. } => style.writing_mode != HORIZONTAL,
            _ => false,
        })
    };
    let captions = match &b.kind {
        Kind::Table { captions, .. } => captions.iter().any(any_vertical),
        Kind::RubyPair(pair) => any_vertical(&pair.base) || pair.annotations.iter().any(|a| any_vertical(&a.box_)),
        _ => false,
    };
    captions
        || match &b.content {
            Content::Blocks(children) => children.iter().any(any_vertical),
            Content::Inline(items) => inline_boxes(items),
        }
}

/// Rewrite the tree for the writing modes in it (see the module comment).
/// `parent` is the writing mode `b` is laid out in.
pub(crate) fn orient(b: &mut BlockBox, parent: u8) {
    orient_with(b, parent, parent, HORIZONTAL, false, true);
}

fn orient_with(b: &mut BlockBox, parent: u8, cb_wm: u8, fixed_cb_wm: u8, parent_flex_col: bool, is_root: bool) {
    let own = b.style.writing_mode;
    // Table rows are always laid out in the table's writing mode. A table cell
    // participates in the table's grid in `parent`'s writing mode, while its
    // own contents use the cell's `writing-mode` (CSS Writing Modes 3 §3.1):
    // wrap orthogonal cell content in an inner block so `orient_with` turns it.
    if matches!(b.kind, Kind::Cell { .. }) && own != parent {
        let mut cs = (*b.style).clone();
        cs.margin = std::array::from_fn(|_| Size::Len(Length::ZERO));
        cs.padding = std::array::from_fn(|_| Length::ZERO);
        cs.border_width = [0.0; 4];
        cs.background_color = slop_style::Color::TRANSPARENT;
        cs.background = Default::default();
        cs.box_shadow = Default::default();
        cs.outline = None;
        cs.position = Position::Static;
        [cs.top, cs.right, cs.bottom, cs.left] = std::array::from_fn(|_| Size::Auto);
        cs.float = Float::None;
        cs.overflow_hidden = false;
        cs.overflow_scroll_container = false;
        cs.overflow_scroll = false;
        cs.overflow_scroll_x = false;
        cs.min_width = Length::ZERO;
        cs.min_width_auto = true;
        cs.max_width = Size::Auto;
        cs.min_height = Length::ZERO;
        cs.min_height_auto = true;
        cs.max_height = Size::Auto;
        // Preserve a definite non-percentage inline-size on the inner content
        // box so `text-align` inside an orthogonal cell aligns within it.
        if own == HORIZONTAL {
            cs.height = Size::Auto;
            if matches!(&cs.width, Size::Len(l) if l.has_percentage()) {
                cs.width = Size::Auto;
            }
        } else {
            cs.width = Size::Auto;
            if matches!(&cs.height, Size::Len(l) if l.has_percentage()) {
                cs.height = Size::Auto;
            }
        }
        let inner_cell = BlockBox {
            node: None,
            style: Rc::new(cs),
            kind: Kind::Block,
            content: std::mem::replace(&mut b.content, Content::Blocks(Vec::new())),
            marker: None,
        };
        b.content = Content::Blocks(vec![inner_cell]);
    }
    let own = if matches!(b.kind, Kind::Row { .. } | Kind::Cell { .. }) { parent } else { own };
    // An absolutely/fixed positioned box is laid out by its containing block,
    // not its direct flow parent; orient it relative to the containing block's
    // writing mode so escaping an orthogonal static ancestor keeps its own
    // physical dimensions intact.
    let eff_parent = match b.style.position {
        Position::Absolute => cb_wm,
        Position::Fixed => fixed_cb_wm,
        _ => parent,
    };
    let establishes_fixed_cb = !is_root
        && (b.style.has_transform()
            || b.style.perspective.is_some()
            || b.style.preserve_3d
            || b.style.has_filter
            || b.style.filter.is_some()
            || b.style.filter_blur > 0.0
            || b.style.filter_shadow.is_some()
            || b.style.contain_paint
            || b.style.contain_layout
            || b.style.will_change_cb);
    let is_cb = b.style.position != Position::Static || establishes_fixed_cb || b.style.will_change_abspos_cb;
    let next_cb_wm = if is_cb { own } else { cb_wm };
    let next_fixed_cb_wm = if establishes_fixed_cb { own } else { fixed_cb_wm };
    // For an orthogonal replaced-element wrapper (`place_replaced` cleared
    // sizing properties on the wrapper while keeping them on `r.style`),
    // preserve `r.style`'s physical sizing on `outer` before `r.style` is
    // turned into `own`'s logical coordinates.
    let mut physical = (*b.style).clone();
    if own != eff_parent && b.node.is_none() {
        if let Content::Inline(items) = &b.content {
            if let [Item::Replaced(r)] = items.as_slice() {
                let rs = &r.style;
                physical.width = rs.width.clone();
                if physical.height.is_auto() {
                    physical.height = rs.height.clone();
                }
                physical.min_width = rs.min_width.clone();
                physical.min_height = rs.min_height.clone();
                physical.max_width = rs.max_width.clone();
                physical.max_height = rs.max_height.clone();
                physical.min_width_auto = rs.min_width_auto;
                physical.min_height_auto = rs.min_height_auto;
                physical.width_fit = rs.width_fit;
                physical.height_fit = rs.height_fit;
                physical.width_intrinsic = rs.width_intrinsic;
                physical.height_intrinsic = rs.height_intrinsic;
                physical.height_stretch = rs.height_stretch;
                physical.min_width_intrinsic = rs.min_width_intrinsic;
                physical.max_width_intrinsic = rs.max_width_intrinsic;
                physical.min_height_intrinsic = rs.min_height_intrinsic;
                physical.max_height_intrinsic = rs.max_height_intrinsic;
                physical.padding = rs.padding.clone();
                physical.border_width = rs.border_width;
                physical.border_box = rs.border_box;
                physical.aspect_ratio = rs.aspect_ratio;
                physical.aspect_auto = rs.aspect_auto;
            }
        }
    }
    let child_flex_col = matches!(b.kind, Kind::Flex) && b.style.flex_column;
    match &mut b.kind {
        Kind::Table { captions, .. } => captions.iter_mut().for_each(|c| orient_with(c, own, next_cb_wm, next_fixed_cb_wm, false, false)),
        Kind::Row { group: Some(g) } => *g = Rc::new(to_logical(g, own)),
        Kind::RubyPair(pair) => {
            orient_with(&mut pair.base, own, next_cb_wm, next_fixed_cb_wm, false, false);
            for ann in &mut pair.annotations {
                orient_with(&mut ann.box_, own, next_cb_wm, next_fixed_cb_wm, false, false);
            }
        }
        _ => {}
    }
    match &mut b.content {
        Content::Blocks(children) => children.iter_mut().for_each(|c| orient_with(c, own, next_cb_wm, next_fixed_cb_wm, child_flex_col, false)),
        Content::Inline(items) => {
            for item in items.iter_mut() {
                match item {
                    Item::Box(c) | Item::Float(c) | Item::Abs(c) => orient_with(c, own, next_cb_wm, next_fixed_cb_wm, false, false),
                    Item::Replaced(r) => {
                        r.style = Rc::new(to_logical(&r.style, own));
                        if own != HORIZONTAL {
                            r.intrinsic = r.intrinsic.map(|(w, h)| (h, w));
                            r.attr = (r.attr.1, r.attr.0);
                            r.default = (r.default.1, r.default.0);
                            r.ratio_only = r.ratio_only.filter(|q| *q > 0.0).map(|q| 1.0 / q);
                            if (eff_parent == HORIZONTAL) != (own == HORIZONTAL) {
                                std::mem::swap(&mut r.fill, &mut r.fill_v);
                            }
                        }
                    }
                    Item::Open(_, style, _) => *style = Rc::new(to_logical(style, own)),
                    _ => {}
                }
            }
        }
    }
    if own == eff_parent {
        if own != HORIZONTAL {
            b.style = Rc::new(to_logical(&physical, own));
        }
        return;
    }
    // The box itself, in its own terms, without what the wrapper takes:
    // margins, offsets and floating.
    let mut inner = to_logical(&b.style, own);
    inner.margin = std::array::from_fn(|_| Size::Len(Length::ZERO));
    // A positioned box stays the containing block of what it contains;
    // its offsets move the wrapper.
    if physical.position != Position::Static {
        inner.position = Position::Relative;
    }
    [inner.top, inner.right, inner.bottom, inner.left] = std::array::from_fn(|_| Size::Auto);
    inner.float = Float::None;
    // A clip rectangle is of the physical box: the wrapper applies it.
    inner.clip_rect = None;
    // The wrapper, in the parent's terms: where the box goes and how big
    // it is from outside, with nothing of its own to paint.
    let mut outer = to_logical(&physical, eff_parent);
    let hb = outer.padding[1].resolve(0.0) + outer.padding[3].resolve(0.0) + outer.border_width[1] + outer.border_width[3];
    let vb = outer.padding[0].resolve(0.0) + outer.padding[2].resolve(0.0) + outer.border_width[0] + outer.border_width[2];
    if !outer.border_box {
        let grow = |s: &Size, by: f32| match s {
            Size::Len(l) if !l.has_percentage() => Size::Len(Length::px(l.resolve(0.0) + by)),
            other => other.clone(),
        };
        let grow_len = |l: &Length, by: f32| {
            if !l.has_percentage() && l.resolve(0.0) > 0.0 {
                Length::px(l.resolve(0.0) + by)
            } else {
                l.clone()
            }
        };
        outer.width = grow(&outer.width, hb);
        outer.height = grow(&outer.height, vb);
        outer.flex_basis = grow(&outer.flex_basis, if parent_flex_col { vb } else { hb });
        outer.max_width = grow(&outer.max_width, hb);
        outer.max_height = grow(&outer.max_height, vb);
        if !outer.min_width_auto {
            outer.min_width = grow_len(&outer.min_width, hb);
        }
        if !outer.min_height_auto {
            outer.min_height = grow_len(&outer.min_height, vb);
        }
    }
    outer.border_box = true;
    outer.padding = std::array::from_fn(|_| Length::ZERO);
    outer.border_width = [0.0; 4];
    outer.background_color = slop_style::Color::TRANSPARENT;
    outer.background = Default::default();
    outer.box_shadow = Default::default();
    outer.outline = None;
    outer.overflow_hidden = false;
    outer.overflow_scroll_container = false;
    outer.overflow_scroll = false;
    outer.overflow_scroll_x = false;
    outer.overflow_sc_x = false;
    outer.overflow_sc_y = false;
    outer.orthogonal = relation(eff_parent, own);
    let inner_box = BlockBox {
        node: b.node,
        style: Rc::new(inner),
        kind: std::mem::replace(&mut b.kind, Kind::Block),
        content: std::mem::replace(&mut b.content, Content::Blocks(Vec::new())),
        marker: b.marker.take(),
    };
    // The wrapper keeps the element's node, for its place in document
    // order among positioned layers.
    b.style = Rc::new(outer);
    b.content = Content::Blocks(vec![inner_box]);
}

/// A linear map as `[a, b, c, d]`: (x, y) goes to (ax + cy, bx + dy).
type Matrix = [f32; 4];

fn multiply(m: Matrix, n: Matrix) -> Matrix {
    // m after n.
    [m[0] * n[0] + m[2] * n[1], m[1] * n[0] + m[3] * n[1], m[0] * n[2] + m[2] * n[3], m[1] * n[2] + m[3] * n[3]]
}

fn apply(m: Matrix, (x, y): (f32, f32)) -> (f32, f32) {
    (m[0] * x + m[2] * y, m[1] * x + m[3] * y)
}

/// From a writing mode's logical coordinates to physical ones.
fn to_physical(mode: u8) -> Matrix {
    match mode {
        // The block axis runs left, the inline axis down.
        VERTICAL_RL | SIDEWAYS_RL => [0.0, 1.0, -1.0, 0.0],
        // The block axis runs right, the inline axis down.
        VERTICAL_LR => [0.0, 1.0, 1.0, 0.0],
        // The block axis runs right, the inline axis up.
        SIDEWAYS_LR => [0.0, -1.0, 1.0, 0.0],
        _ => [1.0, 0.0, 0.0, 1.0],
    }
}

fn invert(m: Matrix) -> Matrix {
    let det = m[0] * m[3] - m[1] * m[2];
    [m[3] / det, -m[1] / det, -m[2] / det, m[0] / det]
}

/// How a box `w` by `h` in its own writing mode `own` turns into the
/// terms of its parent's `parent`: the map, how far to move the content
/// first (in its own terms) so that the turned box starts at its origin,
/// and its size in the parent's terms.
fn turn(parent: u8, own: u8, w: f32, h: f32) -> (Matrix, (f32, f32), (f32, f32)) {
    let m = multiply(invert(to_physical(parent)), to_physical(own));
    let corners = [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)].map(|c| apply(m, c));
    let min = (corners.iter().map(|c| c.0).fold(f32::INFINITY, f32::min), corners.iter().map(|c| c.1).fold(f32::INFINITY, f32::min));
    let max = (corners.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max), corners.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max));
    let shift = apply(invert(m), (-min.0, -min.1));
    (m, shift, (max.0 - min.0, max.1 - min.1))
}

impl<'b> crate::Engine<'_, 'b> {
    /// Lay out the wrapper `orient` made around a box whose writing mode is
    /// not its parent's: the box in its own terms, then turned (through a
    /// layer's transform) into the parent's. The wrapper's border box is
    /// the turned box.
    pub(crate) fn layout_orthogonal(&mut self, b: &'b BlockBox, p: crate::block::Place) -> crate::block::BlockResult {
        use crate::block::{BlockResult, Place};
        let Content::Blocks(children) = &b.content else { return BlockResult::default() };
        let Some(inner) = children.first() else { return BlockResult::default() };
        let s = &b.style;
        let (parent, own) = modes(s.orthogonal);
        let cw = p.cw;
        let (ml, mr) = (crate::margin(&s.margin[3], cw), crate::margin(&s.margin[1], cw));
        let (x0, y0) = (p.x + ml, p.y);
        // Whether the inline axes cross, or only the block direction flips.
        let turned = (parent == HORIZONTAL) != (own == HORIZONTAL);
        let is_viewport_root = parent == HORIZONTAL && inner.node.is_some() && inner.node == self.root && s.width.is_auto() && s.height.is_auto();
        let parent_horiz = parent == HORIZONTAL;
        let viewport = if parent_horiz { self.viewport.height } else { self.viewport.width };
        let fallback = self
            .scroller_heights
            .iter()
            .rev()
            .find(|&&(is_h, _)| is_h == parent_horiz)
            .map(|&(_, h)| h)
            .unwrap_or(viewport);
        let in_hb = inner.style.padding[1].resolve(cw) + inner.style.padding[3].resolve(cw) + inner.style.border_width[1] + inner.style.border_width[3];
        let in_vb = inner.style.padding[0].resolve(cw) + inner.style.padding[2].resolve(cw) + inner.style.border_width[0] + inner.style.border_width[2];
        let outer_w = p.forced_width.or_else(|| {
            if p.ignore_width {
                return None;
            }
            match &s.width {
                Size::Len(l) if l.has_percentage() => {
                    let mut w = l.resolve(cw);
                    if !inner.style.border_box {
                        w += if turned { in_vb } else { in_hb };
                    }
                    Some(w)
                }
                _ => s.width.resolve(cw),
            }
        });
        let outer_h = p.forced_height.or_else(|| {
            if p.ignore_height {
                return None;
            }
            match &s.height {
                Size::Len(l) if !l.has_percentage() => Some(l.resolve(0.0)),
                Size::Len(l) if turned => {
                    // CSS Writing Modes 3 §7.3.1: percentage inline-size of an
                    // orthogonal box resolves against the CB block-size if
                    // definite, otherwise the fallback size (scroller or ICB).
                    let basis = p.ch.unwrap_or(fallback);
                    let mut h = l.resolve(basis);
                    if !inner.style.border_box {
                        h += in_hb;
                    }
                    Some(h)
                }
                Size::Len(l) => p.ch.map(|c| {
                    let mut h = l.resolve(c);
                    if !inner.style.border_box {
                        h += in_vb;
                    }
                    h
                }),
                Size::Auto => None,
            }
        });
        // The box's inline size and block size where they are fixed, and
        // the space its inline size fits into: across, the parent's definite
        // block size (or definite max-block-size), nearest ancestor scroll
        // container's size along that axis, or the initial containing block's
        // size (CSS Writing Modes 3 §7.3.1).
        let (inline_fixed, block_fixed, avail) = if turned {
            let (mt, mb) = (crate::margin(&s.margin[0], cw), crate::margin(&s.margin[2], cw));
            let avail = outer_h.unwrap_or_else(|| {
                let constraint = p.ch.or(p.ortho_max_ch).map(|c| c.min(viewport)).unwrap_or(fallback);
                (constraint - mt - mb).max(0.0)
            });
            (outer_h, outer_w, avail)
        } else {
            (outer_w, outer_h, outer_w.unwrap_or((cw - ml - mr).max(0.0)))
        };
        let width = if is_viewport_root {
            avail
        } else {
            inline_fixed.unwrap_or_else(|| {
                if turned {
                    if p.ignore_height {
                        let saved = std::mem::replace(&mut self.ignore_own_width, true);
                        let w = self.fit_width(inner, avail);
                        self.ignore_own_width = saved;
                        w
                    } else {
                        self.fit_width(inner, avail)
                    }
                } else {
                    avail
                }
            })
        };
        let emit = self.measuring == 0;
        let layer_node = b.node.or(inner.node);
        let order = self.layer_order(layer_node, self.last_tree_order);
        // clip: rect() of the box, in the parent's terms.
        let clip_at = if emit {
            s.clip_rect.filter(|_| s.is_out_of_flow()).map(|_| {
                self.items.push(crate::DisplayItem::PushClip { x: 0.0, y: 0.0, w: 0.0, h: 0.0, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: true });
                self.items.len() - 1
            })
        } else {
            None
        };
        // The box's own background is drawn unturned, in the parent's
        // terms, before the turned layer: images keep their orientation.
        let bg_slot = self.items.len();
        let mut layer_at = 0;
        let mut outer_stack = None;
        if emit {
            self.items.push(crate::DisplayItem::Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0, color: 0, alpha: 0, node: None });
            self.items.push(crate::DisplayItem::Backgrounds { paint: [0.0; 4], area: [0.0; 4], radii: [0.0; 4], layers: Default::default(), opacity: 1.0, node: u32::MAX, items: Vec::new(), mask: None, edges: [[0.0; 4]; 2] });
            layer_at = self.items.len();
            let z = s.z_index.unwrap_or(0);
            self.items.push(crate::DisplayItem::PushLayer { z, order, transform: None, escapes: false, context: true, fixed: false });
            outer_stack = Some(self.enter_layer(z, b.node.or(inner.node), true));
        }
        let start = self.mark();
        let r = self.layout_block(
            inner,
            Place {
                x: x0,
                y: y0,
                cw: width,
                ch: block_fixed,
                forced_width: if is_viewport_root { None } else { Some(width) },
                forced_height: block_fixed,
                bfc: true,
                ignore_width: turned && p.ignore_height,
                ignore_height: turned && p.ignore_width,
                ..Place::default()
            },
        );
        let end = self.mark();
        let width = if is_viewport_root {
            let ml_in = crate::margin(&inner.style.margin[3], width);
            let mr_in = crate::margin(&inner.style.margin[1], width);
            (r.width + ml_in + mr_in).max(r.width)
        } else {
            r.width.max(width)
        };
        let height = r.height;
        let (matrix, shift, size) = turn(parent, own, width, height);
        if emit {
        self.translate(start, end, shift.0, shift.1);
        // Element boxes and links, for hit testing and geometry, turned too.
        let turn_area = |a: &mut crate::LinkArea| {
            let corners = [(a.x, a.y), (a.x + a.w, a.y), (a.x, a.y + a.h), (a.x + a.w, a.y + a.h)].map(|(x, y)| {
                let (dx, dy) = apply(matrix, (x - x0, y - y0));
                (x0 + dx, y0 + dy)
            });
            let x = corners.iter().map(|c| c.0).fold(f32::INFINITY, f32::min);
            let y = corners.iter().map(|c| c.1).fold(f32::INFINITY, f32::min);
            a.w = corners.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max) - x;
            a.h = corners.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max) - y;
            a.x = x;
            a.y = y;
        };
        let turn_rect = |r: [f32; 4]| {
            let corners = [(r[0], r[1]), (r[0] + r[2], r[1]), (r[0], r[1] + r[3]), (r[0] + r[2], r[1] + r[3])].map(|(x, y)| {
                let (dx, dy) = apply(matrix, (x - x0, y - y0));
                (x0 + dx, y0 + dy)
            });
            let x = corners.iter().map(|c| c.0).fold(f32::INFINITY, f32::min);
            let y = corners.iter().map(|c| c.1).fold(f32::INFINITY, f32::min);
            [x, y, corners.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max) - x, corners.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max) - y]
        };
        let (bg, images) = r.background_items();
        if let Some(i) = bg {
            if let crate::DisplayItem::Rect { x, y, w, h, color, alpha, node } = self.items[i] {
                let [x, y, w, h] = turn_rect([x, y, w, h]);
                self.items[bg_slot] = crate::DisplayItem::Rect { x, y, w, h, color, alpha, node };
                self.items[i] = crate::DisplayItem::Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0, color: 0, alpha: 0, node: None };
            }
        }
        if let Some(i) = images {
            let taken = std::mem::replace(&mut self.items[i], crate::DisplayItem::Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0, color: 0, alpha: 0, node: None });
            if let crate::DisplayItem::Backgrounds { paint, area, radii, layers, opacity, node, mask, edges, .. } = taken {
                // Border and padding widths, side by side in the parent's terms.
                let dirs = [(0.0, -1.0), (1.0, 0.0), (0.0, 1.0), (-1.0, 0.0)];
                let mut turned_edges = [[0.0; 4]; 2];
                for (k, row) in edges.iter().enumerate() {
                    for (side, &v) in row.iter().enumerate() {
                        let d = apply(matrix, dirs[side]);
                        if let Some(to) = dirs.iter().position(|e| (e.0 - d.0).abs() < 0.5 && (e.1 - d.1).abs() < 0.5) {
                            turned_edges[k][to] = v;
                        }
                    }
                }
                let (paint, area) = (turn_rect(paint), turn_rect(area));
                self.items[bg_slot + 1] = crate::DisplayItem::Backgrounds { paint, area, radii, layers, opacity, node, items: Vec::new(), mask, edges: turned_edges };
                self.refill_backgrounds(bg_slot + 1, paint, area, radii);
            }
        }
        // Background images of the boxes inside are tiled in the parent's
        // terms and drawn through the turn back, so that the layer's turn
        // leaves them upright (boxes in turned layers further in are left
        // to those).
        let back = invert(matrix);
        let mut depth = 0;
        for i in start.items..end.items {
            match &self.items[i] {
                crate::DisplayItem::PushLayer { transform, .. } => {
                    if depth > 0 || transform.is_some() {
                        depth += 1;
                    }
                    continue;
                }
                crate::DisplayItem::PopLayer => {
                    depth = (depth - 1).max(0);
                    continue;
                }
                crate::DisplayItem::Backgrounds { layers, .. } if depth == 0 && !layers.is_empty() => {}
                // Pictures stay upright too: drawn through the turn back,
                // inside a container the painter draws as a list.
                crate::DisplayItem::Image { x, y, w, h, .. } if depth == 0 => {
                    let own = [*x, *y, *w, *h];
                    let phys = turn_rect(own);
                    let mut image = self.items[i].clone();
                    if let crate::DisplayItem::Image { x, y, w, h, full, .. } = &mut image {
                        [*x, *y, *w, *h] = phys;
                        *full = turn_rect(*full);
                    }
                    self.items[i] = crate::DisplayItem::Backgrounds {
                        paint: own,
                        area: own,
                        radii: [0.0; 4],
                        layers: Default::default(),
                        opacity: 1.0,
                        node: u32::MAX,
                        items: vec![crate::DisplayItem::PushTransform(Box::new(crate::Transform { node: None, owner: None, bounds: phys, origin: [x0, y0], matrix: back, matrix3d: None, translate: [0.0, 0.0], opacity: None, filter: None, blur: 0.0, shadow: None, blend_mode: slop_style::BlendMode::Normal, clip_polygon: None, mask: None, preserve_3d: false, backface_hidden: false, parent_persp: None })), image, crate::DisplayItem::PopTransform],
                        mask: None,
                        edges: [[0.0; 4]; 2],
                    };
                    continue;
                }
                _ => continue,
            }
            let crate::DisplayItem::Backgrounds { paint, area, radii, edges, .. } = &mut self.items[i] else { continue };
            let (own_paint, own_area, own_radii, own_edges) = (*paint, *area, *radii, *edges);
            let dirs = [(0.0, -1.0), (1.0, 0.0), (0.0, 1.0), (-1.0, 0.0)];
            let mut turned_edges = [[0.0; 4]; 2];
            for (k, row) in own_edges.iter().enumerate() {
                for (side, &v) in row.iter().enumerate() {
                    let d = apply(matrix, dirs[side]);
                    if let Some(to) = dirs.iter().position(|e| (e.0 - d.0).abs() < 0.5 && (e.1 - d.1).abs() < 0.5) {
                        turned_edges[k][to] = v;
                    }
                }
            }
            *edges = turned_edges;
            let (phys_paint, phys_area) = (turn_rect(own_paint), turn_rect(own_area));
            self.refill_backgrounds(i, phys_paint, phys_area, own_radii);
            if let crate::DisplayItem::Backgrounds { paint, area, edges, items, .. } = &mut self.items[i] {
                *paint = own_paint;
                *area = own_area;
                *edges = own_edges;
                let tiles = std::mem::take(items);
                items.push(crate::DisplayItem::PushTransform(Box::new(crate::Transform { node: None, owner: None, bounds: phys_paint, origin: [x0, y0], matrix: back, matrix3d: None, translate: [0.0, 0.0], opacity: None, filter: None, blur: 0.0, shadow: None, blend_mode: slop_style::BlendMode::Normal, clip_polygon: None, mask: None, preserve_3d: false, backface_hidden: false, parent_persp: None })));
                items.extend(tiles);
                items.push(crate::DisplayItem::PopTransform);
            }
        }
        // What is drawn: the box, and the element boxes in it that overflow
        // it (absolutely positioned ones, say), in its own terms.
        let mut bounds = [x0 + shift.0, y0 + shift.1, x0 + shift.0 + width, y0 + shift.1 + height];
        for a in &self.boxes[start.boxes..end.boxes] {
            bounds = [bounds[0].min(a.x), bounds[1].min(a.y), bounds[2].max(a.x + a.w), bounds[3].max(a.y + a.h)];
        }
        self.boxes[start.boxes..end.boxes].iter_mut().for_each(turn_area);
        self.links[start.links..end.links].iter_mut().for_each(turn_area);
        // Any abspos descendants that escaped this orthogonal box into an outer
        // containing block in `parent`'s writing mode need their static position
        // and flex static-alignment area/fractions turned into `parent`'s terms.
        if let Some(list) = self.positioned.last_mut() {
            let pend_end = end.pending.min(list.len());
            let pend_start = start.pending.min(pend_end);
            let map_axis = |m0: f32, m1: f32, f0: f32, f1: f32| -> f32 {
                if m0 > 0.5 {
                    f0
                } else if m0 < -0.5 {
                    1.0 - f0
                } else if m1 > 0.5 {
                    f1
                } else {
                    1.0 - f1
                }
            };
            let map_opt = |m0: f32, m1: f32, o0: Option<f32>, o1: Option<f32>| -> Option<f32> {
                if m0 > 0.5 {
                    o0
                } else if m0 < -0.5 {
                    o0.map(|v| 1.0 - v)
                } else if m1 > 0.5 {
                    o1
                } else {
                    o1.map(|v| 1.0 - v)
                }
            };
            let map_edge = |m0: f32, m1: f32, e0: bool, e1: bool| -> bool {
                if m0 > 0.5 {
                    e0
                } else if m0 < -0.5 {
                    !e0
                } else if m1 > 0.5 {
                    e1
                } else {
                    !e1
                }
            };
            for pend in &mut list[pend_start..pend_end] {
                let (dx, dy) = apply(matrix, (pend.x - x0, pend.y - y0));
                pend.x = x0 + dx;
                pend.y = y0 + dy;
                let (old_r, old_b) = (pend.static_right, pend.static_bottom);
                pend.static_right = map_edge(matrix[0], matrix[2], old_r, old_b);
                pend.static_bottom = map_edge(matrix[1], matrix[3], old_r, old_b);
                if let Some((area, fx, fy, sfx, sfy)) = pend.static_align {
                    let new_area = turn_rect(area);
                    let new_fx = map_axis(matrix[0], matrix[2], fx, fy);
                    let new_fy = map_axis(matrix[1], matrix[3], fx, fy);
                    let new_sfx = map_opt(matrix[0], matrix[2], sfx, sfy);
                    let new_sfy = map_opt(matrix[1], matrix[3], sfx, sfy);
                    pend.static_align = Some((new_area, new_fx, new_fy, new_sfx, new_sfy));
                }
            }
        }
        if let crate::DisplayItem::PushLayer { transform, .. } = &mut self.items[layer_at] {
            *transform = Some(Box::new(crate::Transform { node: None, owner: None, bounds: [bounds[0], bounds[1], bounds[2] - bounds[0], bounds[3] - bounds[1]], origin: [x0, y0], matrix, matrix3d: None, translate: [0.0, 0.0], opacity: None, filter: None, blur: 0.0, shadow: None, blend_mode: slop_style::BlendMode::Normal, clip_polygon: None, mask: None, preserve_3d: false, backface_hidden: false, parent_persp: None }));
        }
        if let Some(outer) = outer_stack {
            self.leave_layer(outer);
        }
        self.items.push(crate::DisplayItem::PopLayer);
        if let (Some(i), Some([t, r, b, l])) = (clip_at, s.clip_rect) {
            let (t, l) = (t.unwrap_or(0.0), l.unwrap_or(0.0));
            let (r, b) = (r.unwrap_or(size.0), b.unwrap_or(size.1));
            self.items[i] = crate::DisplayItem::PushClip { x: x0 + l, y: y0 + t, w: (r - l).max(0.0), h: (b - t).max(0.0), radii: [0.0; 4], corner_shape: [1.0; 4], positioned: true };
            self.items.push(crate::DisplayItem::PopClip);
        }
        // Relative positioning moves the turned box.
        if s.position == Position::Relative {
            let along = |v: &Size, basis: Option<f32>| match v {
                Size::Len(l) if l.has_percentage() => basis.map(|b| l.resolve(b)),
                Size::Len(l) => Some(l.resolve(0.0)),
                Size::Auto => None,
            };
            let dx = along(&s.left, Some(cw)).or_else(|| along(&s.right, Some(cw)).map(|r| -r)).unwrap_or(0.0);
            let dy = along(&s.top, p.ch).or_else(|| along(&s.bottom, p.ch).map(|b| -b)).unwrap_or(0.0);
            if dx != 0.0 || dy != 0.0 {
                let all = self.mark();
                self.translate(crate::Mark { items: bg_slot, ..start }, all, dx, dy);
            }
        }
        // A vertical-rl / sideways-rl root starts at the right edge of the
        // viewport; a sideways-lr root starts at the bottom edge.
        if parent == HORIZONTAL && inner.node.is_some() && inner.node == self.root {
            let dx = if matches!(own, VERTICAL_RL | SIDEWAYS_RL) { self.viewport.width - size.0 - x0 } else { 0.0 };
            let dy = if own == SIDEWAYS_LR { self.viewport.height - size.1 - y0 } else { 0.0 };
            if dx != 0.0 || dy != 0.0 {
                let all = self.mark();
                self.translate(crate::Mark { items: bg_slot, ..start }, all, dx, dy);
            }
        }
        // When a scroll container is turned 90 degrees, its logical inline/block
        // overflow maps to the parent's physical y/x axes.
        if turned {
            if let Some(node) = inner.node {
                let ox = self.overflow_x.remove(&node);
                let oy = self.overflow_y.remove(&node);
                if let Some(v) = oy {
                    self.overflow_x.insert(node, v);
                }
                if let Some(v) = ox {
                    self.overflow_y.insert(node, v);
                }
                if let Some(sc) = self.scrollers.get_mut(&node) {
                    std::mem::swap(&mut sc.x, &mut sc.y);
                }
            }
        }
        }
        self.orthogonal_width = size.0;
        let mut result = BlockResult::default();
        result.width = size.0;
        result.height = size.1;
        result.content_height = size.1;
        if turned {
            let flipped = matrix[2] < -0.5;
            result.cross_baseline_flipped = flipped;
            let map_b = |b_own: f32| -> f32 {
                let rel = b_own - y0;
                if flipped { size.0 - rel } else { rel }
            };
            result.cross_first_baseline = r.first_baseline.map(map_b);
            result.cross_last_baseline = r.last_baseline.or(r.first_baseline).map(map_b);
        } else {
            let flipped = matrix[3] < -0.5;
            result.row_baseline_flipped = flipped;
            let map_b = |b_own: f32| -> f32 {
                let rel = b_own - y0;
                if flipped { y0 + size.1 - rel } else { y0 + rel }
            };
            result.first_baseline = r.first_baseline.map(map_b);
            result.last_baseline = r.last_baseline.or(r.first_baseline).map(map_b);
        }
        result
    }

    /// The wrapper's width in its parent's terms, margins included, as
    /// both intrinsic widths: across, its block size laid out in the space
    /// it would have.
    pub(crate) fn orthogonal_intrinsic(&mut self, b: &'b BlockBox) -> (f32, f32) {
        let s = &b.style;
        let (parent, own) = modes(s.orthogonal);
        let margins = crate::margin(&s.margin[1], 0.0) + crate::margin(&s.margin[3], 0.0);
        if (parent == HORIZONTAL) == (own == HORIZONTAL) {
            if let Content::Blocks(children) = &b.content {
                if let Some(inner) = children.first() {
                    let (mn, mx) = self.intrinsic(inner);
                    return (mn + margins, mx + margins);
                }
            }
            return (margins, margins);
        }
        let forced_h = self.abs_forced_h.take();
        let ch = self.inline_ch;
        let ignore_width = std::mem::replace(&mut self.ignore_own_width, false);
        let mark = self.mark();
        self.measuring += 1;
        self.layout_orthogonal(
            b,
            crate::block::Place {
                cw: if parent == HORIZONTAL { self.viewport.width } else { self.viewport.height },
                ch,
                forced_height: forced_h,
                ignore_width,
                ..crate::block::Place::default()
            },
        );
        self.measuring -= 1;
        self.rewind(mark);
        let w = self.orthogonal_width + margins;
        (w, w)
    }
}
