//! Layout for SlopBrowse: builds the box tree, lays it out and produces a
//! display list of rectangles, borders, text runs and images.
//!
//! All coordinates are CSS pixels; the painter scales them.
//!
//! Supported: normal flow with margin collapsing, auto margins, min/max sizes,
//! box-sizing; floats and `clear`; relative, absolute and fixed positioning
//! with `z-index` layers; inline formatting with white-space, text-align,
//! inline-blocks and replaced elements; list markers; tables with automatic
//! and fixed column widths, colspan, rowspan, collapsed borders and `caption-side`; flexbox (wrapping, reverse
//! directions, `order`, baseline alignment, `align-content`); grid (track
//! sizing with `fr`/`minmax()`/`repeat()`, line- and area-based placement,
//! auto-placement); `overflow` clipping; opacity and visibility.

mod anchor;
mod bidi;
mod block;
mod boxes;
mod flex;
mod gaps;
mod grid;
mod inline;
mod linebreak;
mod measure;
mod motion;
mod orient;
mod ruby;
mod table;

use boxes::{BlockBox, Builder, Content};
use slop_gfx::{FontKey, FontLibrary};
use slop_html::{Document, NodeId};
use slop_style::{BgImage, BgLayer, BgSize, Color, ComputedStyle, Display, Gradient, Position, Size, StyleMap};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum DisplayItem {
    Rect { x: f32, y: f32, w: f32, h: f32, color: u32, alpha: u8, node: Option<NodeId> },
    /// `backdrop-filter`: what is already painted inside the rectangle is
    /// filtered by the ordered `filter` pipeline (with opacity-scaled summary `blur`)
    /// before the box is painted over it, clipped to `radii`.
    Backdrop { x: f32, y: f32, w: f32, h: f32, blur: f32, filter: Option<Arc<[slop_style::FilterOp]>>, radii: [f32; 4] },
    /// A rectangle with rounded corners (radii: top-left, top-right,
    /// bottom-right, bottom-left; `corner_shape`: CSS Borders 4 curvature `K`, `1.0` = `round`).
    RoundRect { x: f32, y: f32, w: f32, h: f32, radii: [f32; 4], corner_shape: [f32; 4], color: u32, alpha: u8, node: Option<NodeId> },
    /// A `box-shadow` of the border box (x, y, w, h) when `inset == false`,
    /// or of the padding box (x, y, w, h) when `inset == true`: moved by
    /// `(dx, dy)`, grown/shrunk by `spread` and blurred by `blur`.
    Shadow { x: f32, y: f32, w: f32, h: f32, dx: f32, dy: f32, blur: f32, spread: f32, radii: [f32; 4], corner_shape: [f32; 4], color: u32, alpha: u8, inset: bool },
    /// The four borders of a box whose border box is (x, y, w, h).
    /// `widths` and `colors` are top, right, bottom, left; colours are
    /// (0xRRGGBB, alpha).
    Border { x: f32, y: f32, w: f32, h: f32, widths: [f32; 4], colors: [(u32, u8); 4], radii: [f32; 4], corner_shape: [f32; 4], node: Option<NodeId> },
    /// CSS Backgrounds and Borders 3 §6: 9-slice border image.
    BorderImage(Box<BorderImageItem>),
    /// CSS Gap Decorations Level 1: a column-rule or row-rule segment.
    /// When `vertical` is `true`, `w` is thickness and `h` is segment length;
    /// when `vertical` is `false`, `h` is thickness and `w` is segment length.
    GapRule {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        vertical: bool,
        style: slop_style::gaps::RuleStyle,
        color: u32,
        alpha: u8,
    },
    Text { x: f32, baseline: f32, text: String, font: FontKey, size: f32, color: u32, alpha: u8 },
    /// The decoded image of `node`, scaled to fill the rectangle.
    /// The decoded image of `node` shown in the rectangle. `full` is where
    /// the whole image goes (x, y, w, h); it may be larger than the
    /// rectangle, which then shows a crop of it (`object-fit: cover`).
    Image { x: f32, y: f32, w: f32, h: f32, node: NodeId, alpha: u8, radii: [f32; 4], full: [f32; 4] },
    /// An inline `<svg>` element, rendered from the DOM to fill the
    /// rectangle; `color` is its `currentColor`.
    Svg { x: f32, y: f32, w: f32, h: f32, node: NodeId, color: u32, alpha: u8 },
    /// A background image tile: the image loaded from `url`, scaled to fill
    /// the rectangle.
    Picture { x: f32, y: f32, w: f32, h: f32, url: Rc<str>, alpha: u8 },
    /// A gradient filling the rectangle.
    Gradient { x: f32, y: f32, w: f32, h: f32, gradient: std::sync::Arc<Gradient>, alpha: u8 },
    /// A box's background image layers. `paint` is the border box (where
    /// they show), `area` the padding box (what they are positioned in);
    /// `items` are the tiles, regenerated when the box changes height.
    /// `mask`: the box has a `mask-image`; its colour and these layers show
    /// only through the mask's alpha.
    /// `edges`: the box's border and padding widths (top, right, bottom,
    /// left), for layers whose origin or clip is not the padding box.
    Backgrounds { paint: [f32; 4], area: [f32; 4], radii: [f32; 4], layers: Arc<Vec<BgLayer>>, opacity: f32, node: u32, items: Vec<DisplayItem>, mask: Option<Box<MaskFill>>, edges: [[f32; 4]; 2] },
    /// Everything up to the matching `PopClip` is clipped to this rectangle.
    /// Non-zero `radii` `[tl, tr, br, bl]` apply an analytical rounded clip
    /// (for `overflow: hidden` + `border-radius`).
    /// `positioned`: the clipping box is positioned (or transformed), so it
    /// also clips absolutely positioned descendants.
    PushClip { x: f32, y: f32, w: f32, h: f32, radii: [f32; 4], corner_shape: [f32; 4], positioned: bool },
    PopClip,
    /// Brackets the content of a positioned box; resolved into paint order
    /// before layout returns, so painters never see these.
    /// `order` is document order, for layers with the same `z`.
    /// `transform` is set for a transformed box: its layer is drawn through it.
    /// `escapes`: an absolutely positioned box, which only clips by
    /// positioned ancestors apply to.
    /// `context`: the box is a stacking context (it has a `z-index`, or
    /// is fixed, sticky or transformed). One that is not is painted at
    /// level 0 of the context around it, and the layers in it are sorted
    /// with that context's (CSS 2.1 9.9.1).
    /// `fixed`: a `position: fixed` box, which no clip or sticky box
    /// outside it applies to; its layer comes out between `PushFixed` and
    /// `PopFixed`.
    PushLayer { z: i32, order: u32, transform: Option<Box<Transform>>, escapes: bool, context: bool, fixed: bool },
    /// Everything up to the matching `PopFixed` is `position: fixed`
    /// content, in viewport coordinates: painters draw it unscrolled, and
    /// outside the clips open around it.
    PushFixed,
    PopFixed,
    /// Where a `position: fixed` box was met: its layer (laid out after
    /// the page) is put here before layers are resolved, so painters never
    /// see this either.
    FixedSlot(u32),
    /// Everything up to the matching `PopTransform` is drawn mapped through
    /// `matrix` about `origin`; `bounds` is the box it belongs to.
    PushTransform(Box<Transform>),
    PopTransform,
    /// Everything up to `PopSticky` is a `position: sticky` box at `box_rect`
    /// (`[x, y, w, h]`), constrained to `cb_rect` (`[x, y, w, h]`), with
    /// resolved px insets (`None` for `auto`) and `rtl` (containing block
    /// direction for overconstrained `left` + `right`).
    PushSticky {
        box_rect: [f32; 4],
        cb_rect: [f32; 4],
        top: Option<f32>,
        bottom: Option<f32>,
        left: Option<f32>,
        right: Option<f32>,
        rtl: bool,
    },
    PopSticky,
    /// Everything up to `PopScroll` belongs to an inner `overflow: auto/scroll`
    /// container `node` laid out at `baked`. A GPU compositor shifts it by
    /// `(new_offset - baked) * multiplier`, per axis, without relayout.
    /// `positioned`: the container is the containing block of the absolutely
    /// positioned boxes in it, which then scroll with it too.
    PushScroll { node: NodeId, baked: ScrollOffset, multiplier: ScrollOffset, positioned: bool },
    PopScroll,
    /// In a layer that is a stacking context: what came before is the
    /// context's own background, painted below its negative layers.
    LayerContent,
    PopLayer,
}

/// A box's `border-image` (CSS Backgrounds and Borders 3 §6).
#[derive(Clone, Debug)]
pub struct BorderImageItem {
    /// The box's border box `[x, y, w, h]` in CSS px.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Computed `border-width` `[top, right, bottom, left]` in CSS px.
    pub border_widths: [f32; 4],
    pub style: slop_style::BorderImage,
    pub alpha: u8,
}

impl BorderImageItem {
    /// The border image area `[ax, ay, aw, ah]` after applying `border-image-outset`.
    pub fn area(&self) -> [f32; 4] {
        let [ot, or, ob, ol] = self.style.outset_px(self.border_widths);
        [self.x - ol, self.y - ot, (self.w + ol + or).max(0.0), (self.h + ot + ob).max(0.0)]
    }
}

/// A masked box's background: the colour (and the background tiles of the
/// `Backgrounds` item holding it) are painted through the alpha of the mask
/// layers' tiles, which are positioned against the border box.
#[derive(Clone, Debug)]
pub struct MaskFill {
    pub layers: Arc<Vec<BgLayer>>,
    /// The background colour (0xRRGGBB) and its alpha, opacity applied.
    pub color: u32,
    pub alpha: u8,
    /// The mask tiles (`Picture` and `Gradient` items between a clip pair),
    /// bottom layer first; their alpha is the mask.
    pub items: Vec<DisplayItem>,
    /// Where each mask layer's items end in `items`, bottom layer first,
    /// with its `mask-composite` and `mask-mode` (see `BgLayer`).
    pub groups: Vec<MaskGroup>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaskGroup {
    pub end: usize,
    pub composite: u8,
    pub mode: u8,
}

impl MaskFill {
    /// One alpha mask layer, without clipping: the mask is the tile's alpha.
    pub fn is_simple(&self) -> bool {
        self.groups.len() <= 1
            && self.groups.iter().all(|g| g.mode != 2)
            && self.layers.iter().all(|l| l.mode != 2 && l.clip == slop_style::background::BOX_BORDER)
            && !self.items.iter().any(|i| matches!(i, DisplayItem::Picture { url, .. } if url.starts_with("__slop_svg_mask__:")))
    }
}

/// A 2D linear transform of a box (`transform: rotate(...)` and friends).
#[derive(Clone, Debug, PartialEq)]
pub struct Transform {
    /// DOM node when this layer can be driven directly by the GPU compositor
    /// (zero-relayout `transform` / `opacity` animation).
    pub node: Option<NodeId>,
    /// Owning DOM node for this transformed layer (populated for every
    /// element-backed transform layer so paint-only updates can patch 2D
    /// matrices in place without affecting GPU compositor eligibility).
    pub owner: Option<NodeId>,
    /// The border box: x, y, width, height.
    pub bounds: [f32; 4],
    pub origin: [f32; 2],
    /// [a, b, c, d]: (x, y) relative to the origin maps to (ax + cy, bx + dy).
    pub matrix: [f32; 4],
    /// Optional full column-major 4×4 CSS 3D transform matrix (used directly by
    /// the GPU renderer for true perspective `rotateX/Y/3d`, `translateZ`, `matrix3d`).
    pub matrix3d: Option<[f32; 16]>,
    /// Additional 2D translation `[tx, ty]` in CSS px (used by compositor-animated
    /// layers so translation updates don't require rewriting child display items).
    pub translate: [f32; 2],
    /// Group opacity multiplier (`Some(0.0..=1.0)` for compositor-animated opacity layers).
    pub opacity: Option<f32>,
    /// `filter`: ordered filter pipeline applied to the box's pixels.
    pub filter: Option<Arc<[slop_style::FilterOp]>>,
    /// Legacy summary: `filter: blur()` standard deviation in pixels (0: none).
    pub blur: f32,
    /// Legacy summary: `filter: drop-shadow()` offset x and y, blur, and colour.
    pub shadow: Option<(f32, f32, f32, [u8; 4])>,
    /// `mix-blend-mode`: how this layer blends with its backdrop.
    pub blend_mode: slop_style::BlendMode,
    /// `clip-path: polygon(...)`: `(even_odd, points)` in border-box-local CSS px.
    pub clip_polygon: Option<Rc<(bool, Vec<[f32; 2]>)>>,
    /// `mask-image` and the other `mask-*` longhands of a box with content:
    /// the whole layer (the box and its descendants, as one group) shows
    /// through the mask's coverage (CSS Masking 1, 7). The tiles are in page
    /// coordinates, positioned against the border box.
    pub mask: Option<LayerMask>,
    /// `transform-style: preserve-3d` (participates in a 3D rendering context).
    pub preserve_3d: bool,
    /// `backface-visibility: hidden` (cull when facing away from viewer).
    pub backface_hidden: bool,
    /// Direct parent's `(perspective_px, [origin_x, origin_y])` in document CSS px.
    pub parent_persp: Option<(f32, [f32; 2])>,
}

/// A layer's mask (see [`Transform::mask`]). Compared by identity: two
/// layers have the same mask only if they share it.
#[derive(Clone, Debug)]
pub struct LayerMask(pub Rc<MaskFill>);

impl PartialEq for LayerMask {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Transform {
    fn translate(&mut self, dx: f32, dy: f32) {
        self.bounds[0] += dx;
        self.bounds[1] += dy;
        self.origin[0] += dx;
        self.origin[1] += dy;
        if let Some(m) = self.mask.as_mut() {
            for i in Rc::make_mut(&mut m.0).items.iter_mut() {
                i.translate(dx, dy);
            }
        }
        if let Some((_, ref mut po)) = self.parent_persp {
            po[0] += dx;
            po[1] += dy;
        }
    }
}

impl DisplayItem {
    /// Move the item (and anything it contains) by (dx, dy).
    pub fn translate(&mut self, dx: f32, dy: f32) {
        match self {
            DisplayItem::PushLayer { transform: Some(t), .. } | DisplayItem::PushTransform(t) => t.translate(dx, dy),
            DisplayItem::Rect { x, y, .. }
            | DisplayItem::Backdrop { x, y, .. }
            | DisplayItem::RoundRect { x, y, .. }
            | DisplayItem::Shadow { x, y, .. }
            | DisplayItem::Border { x, y, .. }
            | DisplayItem::Svg { x, y, .. }
            | DisplayItem::Picture { x, y, .. }
            | DisplayItem::Gradient { x, y, .. }
            | DisplayItem::GapRule { x, y, .. }
            | DisplayItem::PushClip { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
            DisplayItem::BorderImage(bi) => {
                bi.x += dx;
                bi.y += dy;
            }
            DisplayItem::Image { x, y, full, .. } => {
                *x += dx;
                *y += dy;
                full[0] += dx;
                full[1] += dy;
            }
            DisplayItem::Backgrounds { paint, area, items, mask, .. } => {
                for r in [paint, area] {
                    r[0] += dx;
                    r[1] += dy;
                }
                for i in items.iter_mut().chain(mask.iter_mut().flat_map(|m| m.items.iter_mut())) {
                    i.translate(dx, dy);
                }
            }
            DisplayItem::Text { x, baseline, .. } => {
                *x += dx;
                *baseline += dy;
            }
            DisplayItem::PushSticky { box_rect, cb_rect, .. } => {
                box_rect[0] += dx;
                box_rect[1] += dy;
                cb_rect[0] += dx;
                cb_rect[1] += dy;
            }
            DisplayItem::PopClip | DisplayItem::PushLayer { .. } | DisplayItem::LayerContent | DisplayItem::PopLayer | DisplayItem::PopSticky | DisplayItem::PushScroll { .. } | DisplayItem::PopScroll | DisplayItem::PopTransform | DisplayItem::PushFixed | DisplayItem::PopFixed | DisplayItem::FixedSlot(_) => {}
        }
    }

    fn set_height(&mut self, new: f32) {
        match self {
            DisplayItem::Rect { h, .. } | DisplayItem::Backdrop { h, .. } | DisplayItem::RoundRect { h, .. } | DisplayItem::Shadow { h, .. } | DisplayItem::Border { h, .. } | DisplayItem::PushClip { h, .. } => *h = new,
            DisplayItem::BorderImage(bi) => bi.h = new,
            _ => {}
        }
    }
}

/// The old and new visual bounds of a box whose transform changed.
/// The renderer must clear the old pixels as well as draw the new ones.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformedRegion {
    pub node: NodeId,
    pub fixed: bool,
    pub before: [f32; 4],
    pub after: [f32; 4],
}

/// What changed during an in-place [`LayoutResult::try_update_paint_with_damage`] pass.
#[derive(Debug, Clone, Default)]
pub struct PaintUpdateDamage {
    /// Nodes whose non-transform DisplayItems actually changed value.
    pub mutated_nodes: Vec<NodeId>,
    /// Present iff at least one 2D transform layer changed.
    pub transformed: Option<Vec<TransformedRegion>>,
    /// True iff any DisplayItem in `self.items` was actually mutated.
    pub any_item_changed: bool,
}

/// Screen-damage regions produced by [`LayoutResult::try_patch_leaf_texts`].
#[derive(Debug, Default)]
pub struct LeafTextPatchDamage {
    /// `(rect, is_fixed, box_idx)` pairs (both before and after patching) in
    /// layout coordinates (or transformed coordinates if inside a transform).
    pub regions: Vec<([f32; 4], bool, usize)>,
    /// True if any element's border box `(x, w)` changed.
    pub geometry_changed: bool,
    /// True if any `DisplayItem::Text` actually changed.
    pub any_item_changed: bool,
}

/// The transform stack at a hit region. Areas sharing a transformed
/// ancestor share this record. Keep the local matrix too, so changing a
/// parent can recompose its descendants even if the old scale was zero.
#[derive(Debug)]
pub struct HitTransform {
    pub matrix: [f32; 16],
    backface_hidden: bool,
    /// Shared identifier of the 3D rendering context (`None` when flattened).
    /// Only hit areas sharing the same `Some(id)` Z-sort against each other.
    context_3d: Option<u32>,
    /// True if a flattened ancestor was backface-culled (culls entire subtree).
    ancestor_culled: bool,
    /// True if this plane itself is backface-culled (in its own 3D context or local space).
    self_culled: bool,
    parent: Option<Arc<HitTransform>>,
    owner: Option<NodeId>,
    local: [f32; 16],
    preserve_3d: bool,
}

fn next_3d_context_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn is_back_facing_m(m: &[f32; 16]) -> bool {
    let h_mat = [m[0], m[1], m[3], m[4], m[5], m[7], m[12], m[13], m[15]];
    let det_h = det3_f(&h_mat);
    if det_h.abs() < 1e-9 || !det_h.is_finite() {
        return true;
    }
    let det_m = det4_f(m);
    if det_m.abs() > 1e-9 {
        det_h / det_m <= 0.0
    } else {
        (m[0] * m[5] - m[1] * m[4]) <= 0.0
    }
}

impl HitTransform {
    fn new(parent: Option<Arc<Self>>, owner: Option<NodeId>, local: [f32; 16], backface_hidden: bool, preserve_3d: bool) -> Arc<Self> {
        let (matrix, context_3d, ancestor_culled, self_culled) = match &parent {
            Some(prev) if prev.preserve_3d => {
                let m = slop_style::mul4(prev.matrix, local);
                let ctx = prev.context_3d.or_else(|| Some(next_3d_context_id()));
                let anc = prev.ancestor_culled;
                let slf = backface_hidden && is_back_facing_m(&m);
                (m, ctx, anc, slf)
            }
            Some(prev) => {
                // Flattened parent: project `local`'s output onto z = 0 before applying
                // `prev.matrix`, and evaluate this element's own `backface-visibility`
                // against `local` (before flattening overwrites `flat[10]`).
                let mut flat = local;
                flat[2] = 0.0;
                flat[6] = 0.0;
                flat[10] = 1.0;
                flat[14] = 0.0;
                let m = slop_style::mul4(prev.matrix, flat);
                let ctx = preserve_3d.then(next_3d_context_id);
                let anc = prev.ancestor_culled || prev.self_culled;
                let slf = backface_hidden && is_back_facing_m(&local);
                (m, ctx, anc, slf)
            }
            None => {
                let ctx = preserve_3d.then(next_3d_context_id);
                let slf = backface_hidden && is_back_facing_m(&local);
                (local, ctx, false, slf)
            }
        };
        Arc::new(Self { matrix, backface_hidden, context_3d, ancestor_culled, self_culled, parent, owner, local, preserve_3d })
    }

    fn push(parent: Option<Arc<Self>>, t: &Transform) -> Arc<Self> {
        Self::new(parent, t.owner, transform_doc_matrix(t), t.backface_hidden, t.preserve_3d)
    }

    fn updated(
        self: &Arc<Self>,
        changes: &HashMap<NodeId, [f32; 16]>,
        cache: &mut HashMap<*const Self, Arc<Self>>,
    ) -> Arc<Self> {
        let key = Arc::as_ptr(self);
        if let Some(updated) = cache.get(&key) {
            return updated.clone();
        }
        let parent = self.parent.as_ref().map(|p| p.updated(changes, cache));
        let local = self.owner.and_then(|n| changes.get(&n));
        let parent_changed = self.parent.as_ref().zip(parent.as_ref()).is_some_and(|(a, b)| !Arc::ptr_eq(a, b));
        let updated = if local.is_some() || parent_changed {
            Self::new(parent, self.owner, local.copied().unwrap_or(self.local), self.backface_hidden, self.preserve_3d)
        } else {
            self.clone()
        };
        cache.insert(key, updated.clone());
        updated
    }
}

/// Non-rectangular hit-testing clip (`clip-path` shapes / rounded `PushClip`),
/// evaluated in the coordinate space active when the clip was pushed.
#[derive(Clone, Debug)]
enum HitClip {
    /// Rounded rectangle (or ellipse when `radii[0] < 0.0`) in local document CSS px.
    RoundedRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radii: [f32; 4],
        corner_shape: [f32; 4],
        transform: Option<Arc<HitTransform>>,
    },
    /// Polygon (`even_odd`, vertices) in local document CSS px.
    Polygon {
        even_odd: bool,
        points: Vec<[f32; 2]>,
        transform: Option<Arc<HitTransform>>,
    },
}

/// A clickable region belonging to an `<a href>` element.
#[derive(Clone, Debug)]
pub struct LinkArea {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Unclipped border box `[x, y, w, h]` before `overflow: hidden` / `clip-path`
    /// ancestor clips are applied for hit testing; used for DOM geometry
    /// (`getBoundingClientRect`, `offsetWidth`/`offsetHeight`).
    unclipped: [f32; 4],
    pub node: NodeId,
    /// The pointer can hit the area. Not with `pointer-events: none`: the
    /// box is still here for its geometry, and what is under it is hit.
    pub hit: bool,
    /// Positioned content is hit before the content beneath it.
    pub layer: u32,
    /// The positioned boxes the area is in, outermost first, each as its
    /// `z-index` (0 for `auto`) and its number in document order: what is
    /// painted later is hit first (see [`stacked_above`]).
    stack: std::sync::Arc<Vec<(i32, u32)>>,
    /// Where in the display list the area was registered: the clips open
    /// there cut it once layout is done (see [`clip_areas`]).
    at: usize,
    /// One line's part of an inline element: an element's parts together
    /// make its bounding box.
    pub fragment: bool,
    /// Accumulated document-space 4×4 transform, `backface-visibility: hidden`,
    /// and whether this box participates in a `preserve-3d` rendering context.
    pub transform: Option<Arc<HitTransform>>,
    /// Active non-rectangular clips (`clip-path` shapes / rounded clips) at `at`.
    clips: Option<Arc<Vec<HitClip>>>,
    /// This box's own `border-radius` + `corner-shape` for CSS Backgrounds 3 §5.3
    /// corner hit-testing (areas outside the border-radius curve do not accept pointer events).
    pub(crate) own_radii: Option<([f32; 4], [f32; 4])>,
}

/// A `position: sticky` box claimed by an inner scroll container, stored so
/// `getBoundingClientRect()` can recompute its sticky offset in O(1) when the
/// scroll container's `scrollTop`/`scrollLeft` changes without re-laying out.
#[derive(Clone, Copy, Debug)]
pub struct InnerSticky {
    pub box_rect: [f32; 4],
    pub cb_rect: [f32; 4],
    pub top: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    pub right: Option<f32>,
    pub rtl: bool,
    /// Scrollport rect `[sp_x, sp_y, sp_w, sp_h]` at the layout's `baked_scroll`.
    pub scrollport: [f32; 4],
    /// Sticky `(dx, dy)` already baked into the layout's boxes at `baked_scroll`.
    pub baked_offset: (f32, f32),
}

impl InnerSticky {
    /// Additional `(ddx, ddy)` to add to a box's laid-out position when the
    /// owning scroll container moves by `(sdx, sdy) = (now - baked_scroll)`.
    pub fn scroll_delta(&self, sdx: f32, sdy: f32) -> (f32, f32) {
        let (new_dx, new_dy) = sticky_offset(
            self.box_rect,
            self.cb_rect,
            self.top,
            self.bottom,
            self.left,
            self.right,
            self.rtl,
            self.scrollport[0] + sdx,
            self.scrollport[1] + sdy,
            self.scrollport[2],
            self.scrollport[3],
        );
        ((new_dx - self.baked_offset.0) - sdx, (new_dy - self.baked_offset.1) - sdy)
    }
}

/// Thread-safe (`Send + Sync`) hit-testing snapshot of a [`LayoutResult`],
/// allowing the script thread to answer `document.elementFromPoint` and
/// transformed-box queries directly from the renderer's layout without
/// running a second synchronous full-document layout.
#[derive(Clone, Debug, Default)]
pub struct HitLayout {
    pub links: Vec<LinkArea>,
    pub boxes: Vec<LinkArea>,
    pub fixed_links: Vec<LinkArea>,
    pub fixed_boxes: Vec<LinkArea>,
    pub sticky: Vec<StickyArea>,
    pub scroll_x: f32,
    /// Non-zero inner scroll offsets already applied to the boxes.
    /// Input or script can change the live offsets before this arrives.
    pub baked_scroll: HashMap<NodeId, ScrollOffset>,
    /// Sticky boxes claimed by inner scroll containers, keyed by `(scroller, sticky_node)`.
    pub inner_stickies: HashMap<(NodeId, NodeId), InnerSticky>,
}

impl HitLayout {
    fn sticky_hit_area(&self, x: f32, y: f32, scroll_y: f32, boxes: bool) -> Option<&LinkArea> {
        sticky_hit_area_in(&self.sticky, &self.links, &self.boxes, x, y, scroll_y, boxes)
    }

    /// Viewport-level `position: sticky` offset `(dx, dy)` for `node` at
    /// `(scroll_x, scroll_y)` (CSS Positioned Layout 3 §3.6).
    pub fn sticky_offset_for_node(&self, node: slop_html::NodeId, scroll_x: f32, scroll_y: f32) -> (f32, f32) {
        sticky_offset_for_node_in(&self.sticky, &self.links, &self.boxes, node, scroll_x, scroll_y)
    }

    pub fn element_at_viewport(&self, x: f32, y: f32, scroll_y: f32) -> Option<NodeId> {
        let fixed = pick_link_or_box(
            topmost_area(&self.fixed_links, x, y),
            topmost_area(&self.fixed_boxes, x, y),
        );
        let page = pick_link_or_box(
            topmost_area(&self.links, x, y + scroll_y),
            topmost_area(&self.boxes, x, y + scroll_y),
        );
        match (fixed, page) {
            (Some(f), Some(p)) if stacked_above(&p.stack, &f.stack) == std::cmp::Ordering::Greater => Some(p.node),
            (Some(f), _) => Some(f.node),
            (None, _) => {
                let sticky = self.sticky_hit_area(x, y, scroll_y, true);
                match (sticky, page) {
                    (Some(s), Some(p)) if stacked_above(&p.stack, &s.stack) == std::cmp::Ordering::Greater => Some(p.node),
                    (Some(s), _) => Some(s.node),
                    (None, p) => p.map(|a| a.node),
                }
            }
        }
    }

    /// Update `HitTransform` chains in place on a renderer-supplied
    /// `HitLayout` when a subtree restyle only changed paint-only properties
    /// and/or 2D transforms.
    pub fn try_update_hit_transforms(
        &mut self,
        doc: &Document,
        roots: &[NodeId],
        old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
        new_styles: &StyleMap,
    ) -> Result<bool, &'static str> {
        try_update_hit_transforms_in(
            &mut self.boxes,
            &mut self.links,
            &mut self.fixed_boxes,
            &mut self.fixed_links,
            doc,
            roots,
            old_styles,
            new_styles,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn try_update_hit_transforms_in(
    boxes: &mut [LinkArea],
    links: &mut [LinkArea],
    fixed_boxes: &mut [LinkArea],
    fixed_links: &mut [LinkArea],
    doc: &Document,
    roots: &[NodeId],
    old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
    new_styles: &StyleMap,
) -> Result<bool, &'static str> {
    let mut tf_nodes: HashMap<NodeId, (&ComputedStyle, bool)> = HashMap::new();
    for &raw_root in roots {
        let shallow = raw_root & slop_style::SHALLOW_ROOT != 0;
        let root = raw_root & !slop_style::SHALLOW_ROOT;
        if root >= doc.nodes.len() {
            return Err("root_out_of_bounds");
        }
        if shallow {
            let old_rc = old_styles.get(&root).and_then(|s| s.as_ref());
            let new_rc = new_styles.get(root).and_then(|s| s.as_ref());
            if match (old_rc, new_rc) {
                (None, None) => true,
                (Some(a), Some(b)) => Rc::ptr_eq(a, b) || **a == **b,
                _ => false,
            } {
                continue;
            }
            if doc.shadow_root(root).is_some() || doc.children(root).iter().any(|&c| doc.element(c).is_some()) {
                let pruned = doc.shadow_root(root).is_none()
                    && !doc.element(root).is_some_and(|e| e.is_html("slot"))
                    && match (old_rc, new_rc) {
                        (Some(old), Some(new)) => {
                            old.inherited_for_children_eq(new)
                                && doc.children(root).iter().all(|&c| {
                                    doc.element(c).is_none()
                                        || new_styles.get(c).and_then(Option::as_ref).is_some_and(|cs| !cs.inherits_non_inherited)
                                })
                        }
                        _ => false,
                    };
                if !pruned {
                    return Err("shallow_changed_with_children");
                }
            }
        }
        let iter: Box<dyn Iterator<Item = NodeId> + '_> = if shallow {
            Box::new(std::iter::once(root))
        } else {
            Box::new(std::iter::once(root).chain(doc.composed_descendants(root)))
        };
        for n in iter {
            let old = old_styles.get(&n).and_then(|s| s.as_deref());
            let new = new_styles.get(n).and_then(|s| s.as_deref());
            match (old, new) {
                (None, None) => continue,
                (Some(o), Some(nw)) => {
                    if !o.layout_eq_ignoring_2d_transform(nw) {
                        return Err("layout_eq_diff");
                    }
                    let tf_changed = o.transform != nw.transform
                        || o.transform_prop_ops != nw.transform_prop_ops
                        || o.combined_transform_ops != nw.combined_transform_ops
                        || o.translate != nw.translate
                        || o.own_translate != nw.own_translate
                        || o.own_scale != nw.own_scale
                        || o.own_rotate != nw.own_rotate;
                    if tf_changed {
                        let unbaked = (o.compositor_transform && nw.compositor_transform)
                            || (o.will_change_transform && nw.will_change_transform);
                        let tl_changed = o.translate != nw.translate || o.own_translate != nw.own_translate;
                        if o.transform_3d.is_some()
                            || nw.transform_3d.is_some()
                            || o.preserve_3d
                            || nw.preserve_3d
                            || o.motion.is_some()
                            || nw.motion.is_some()
                            || (!unbaked && o.has_transform() != nw.has_transform())
                            || o.transform_origin != nw.transform_origin
                            || o.transform_origin_z != nw.transform_origin_z
                            || o.transform_box != nw.transform_box
                            || nw.transform_box.uses_content_box()
                            || o.perspective.is_some()
                            || nw.perspective.is_some()
                            || o.backface_hidden != nw.backface_hidden
                        {
                            return Err("tf_structure_or_3d");
                        }
                        if tl_changed && !unbaked {
                            return Err("tf_baked_translate");
                        }
                        let mut anc = doc.parent(n);
                        while let Some(p) = anc {
                            if new_styles.get(p).and_then(Option::as_ref).is_some_and(|ps| ps.perspective.is_some()) {
                                return Err("tf_ancestor_perspective");
                            }
                            anc = doc.parent(p);
                        }
                        tf_nodes.insert(n, (nw, unbaked));
                    }
                }
                _ => return Err("node_style_presence_changed"),
            }
        }
    }
    if tf_nodes.is_empty() {
        return Ok(false);
    }
    if anchor::any(doc, new_styles) {
        return Err("tf_anchor_geometry");
    }
    let mut new_locals: HashMap<NodeId, [f32; 16]> = HashMap::with_capacity(tf_nodes.len());
    let mut seen_owner: HashMap<NodeId, bool> = HashMap::with_capacity(tf_nodes.len());
    for areas in [&*boxes, &*fixed_boxes] {
        for area in areas {
            let Some(&(nw, unbaked)) = tf_nodes.get(&area.node) else { continue };
            if seen_owner.insert(area.node, true).is_some() {
                return Err("tf_fragmented");
            }
            let Some(ref ht) = area.transform else {
                return Err("missing_hit_transform");
            };
            if ht.owner != Some(area.node) {
                return Err("hit_transform_owner_mismatch");
            }
            let [bx, by, bw, bh] = [area.x, area.y, area.w, area.h];
            let (new_m, new_tl) = match nw.resolve_transform_4x4(bw, bh) {
                None => (
                    nw.transform.unwrap_or([1.0, 0.0, 0.0, 1.0]),
                    if unbaked {
                        nw.translate.as_ref().map_or([0.0, 0.0], |(tx, ty)| [tx.resolve(bw), ty.resolve(bh)])
                    } else {
                        [0.0, 0.0]
                    },
                ),
                Some(m) => {
                    if !slop_style::is_matrix_2d(&m) {
                        return Err("tf_resolved_3d");
                    }
                    if !unbaked && (m[12].abs() > 1e-4 || m[13].abs() > 1e-4) {
                        return Err("tf_resolved_3d_or_translate");
                    }
                    ([m[0], m[1], m[4], m[5]], if unbaked { [m[12], m[13]] } else { [0.0, 0.0] })
                }
            };
            let ox = bx + nw.transform_origin[0].resolve(bw);
            let oy = by + nw.transform_origin[1].resolve(bh);
            let local = [
                new_m[0], new_m[1], 0.0, 0.0,
                new_m[2], new_m[3], 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                new_tl[0], new_tl[1], 0.0, 1.0,
            ];
            let t_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, ox, oy, 0.0, 1.0];
            let t_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -ox, -oy, 0.0, 1.0];
            let after_m = slop_style::mul4(slop_style::mul4(t_pos, local), t_neg);
            if after_m != ht.local {
                new_locals.insert(area.node, after_m);
            }
        }
    }
    if seen_owner.len() != tf_nodes.len() {
        return Err("missing_tf_box");
    }
    if new_locals.is_empty() {
        return Ok(false);
    }
    let mut cache = HashMap::new();
    for areas in [boxes, links, fixed_boxes, fixed_links] {
        for area in areas {
            let Some(t) = &area.transform else { continue };
            let updated = t.updated(&new_locals, &mut cache);
            if !Arc::ptr_eq(t, &updated) {
                area.transform = Some(updated);
            }
        }
    }
    Ok(true)
}

pub struct LayoutResult {
    pub items: Vec<DisplayItem>,
    pub links: Vec<LinkArea>,
    /// The border box of every element that generated a block-level box, in
    /// layout order (ancestors before descendants), for hit-testing events.
    pub boxes: Vec<LinkArea>,
    /// (`position: fixed` content is in `items`, between `PushFixed` and
    /// `PopFixed`, in viewport coordinates.)
    pub fixed_links: Vec<LinkArea>,
    /// The element boxes of `position: fixed` content, in viewport coordinates.
    pub fixed_boxes: Vec<LinkArea>,
    /// Height of the whole page.
    pub height: f32,
    /// The canvas colour (from the root or body background).
    pub background: Color,
    /// Neither the root nor the body has a background that covers the
    /// canvas: the document is see-through where nothing is drawn (what an
    /// iframe's document lets show of the page it is in).
    pub transparent: bool,
    /// The styles the layout was made from, if the caller keeps them here.
    pub styles: Option<StyleMap>,
    /// `position: sticky` boxes, with the links and boxes inside them, so
    /// hit testing can follow them as they stick.
    pub sticky: Vec<StickyArea>,
    /// The elements that scroll their own overflow (`overflow: auto` or
    /// `scroll` with content taller or wider than the box): how far right
    /// and down they can go.
    pub scrollers: HashMap<NodeId, ScrollOffset>,
    /// Elements whose laid-out content is taller than their box (including
    /// `overflow: hidden` and `visible`), for `Element.scrollHeight`.
    pub overflow_y: HashMap<NodeId, f32>,
    /// Elements that clip their overflow whose laid-out content reaches past
    /// their padding box's right edge, by how much, for `Element.scrollWidth`.
    pub overflow_x: HashMap<NodeId, f32>,
    /// How far right the page's content reaches (at least the viewport's
    /// width, and just that when the root clips its overflow sideways).
    pub width: f32,
    /// How far the page is scrolled sideways: everything but `position:
    /// fixed` content (items, links, boxes) has been moved this far left,
    /// so it is in viewport x coordinates. Add it back for page coordinates.
    pub scroll_x: f32,
    /// Non-zero inner scroll offsets already applied to the boxes.
    /// Input or script can change the live offsets before this arrives.
    pub baked_scroll: HashMap<NodeId, ScrollOffset>,
    /// Sticky boxes claimed by inner scroll containers, keyed by `(scroller, sticky_node)`.
    pub inner_stickies: HashMap<(NodeId, NodeId), InnerSticky>,
    /// Grid containers' used track sizes and line names, for the resolved
    /// value of `grid-template-columns`/`-rows` (CSS Grid 2 §7.2.6).
    pub grid_tracks: HashMap<NodeId, GridTracks>,
    /// Grid items' grid areas (width, height): their containing blocks, for
    /// the resolved value of percentage margins and padding.
    pub grid_areas: HashMap<NodeId, (f32, f32)>,
    /// The styles anchored boxes were laid out with: their anchor
    /// functions, `position-area` and position options resolved (CSS
    /// Anchor Positioning 1), for `getComputedStyle`.
    pub anchored: HashMap<NodeId, std::rc::Rc<slop_style::ComputedStyle>>,
    /// Monotonic revision bumped on every fresh layout and every in-place
    /// paint-only mutation, so painters can safely cache static layer bitmaps
    /// across scroll frames without ABA hazards.
    pub revision: u64,
}

static NEXT_LAYOUT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[inline]
fn next_layout_revision() -> u64 {
    NEXT_LAYOUT_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A laid-out grid's tracks along both axes, implicit ones included.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridTracks {
    /// Used sizes of the columns and of the rows.
    pub sizes: [Vec<f32>; 2],
    /// For each column line and row line (one more than the tracks), the
    /// names the track list gives it, space-separated; empty for none.
    pub names: [Vec<String>; 2],
    /// Whether the axis is a subgrid's: its names are then the subgrid's
    /// own, one entry per line it spans (CSS Grid 2 §7.2.6).
    pub subgrid: [bool; 2],
}

/// A scroll position, or how far something can scroll, on both axes (CSS px).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollOffset {
    pub x: f32,
    pub y: f32,
}

impl ScrollOffset {
    pub const fn new(x: f32, y: f32) -> Self {
        ScrollOffset { x, y }
    }
    /// Clamped to between 0 and `max` on each axis.
    pub fn clamp(self, max: ScrollOffset) -> Self {
        ScrollOffset { x: self.x.clamp(0.0, max.x.max(0.0)), y: self.y.clamp(0.0, max.y.max(0.0)) }
    }
}

/// How far right the content in `items` reaches, clamped by enclosing clips
/// (`PushClip`) and leaving out what is moved by a transform, and counting the
/// boxes and link areas in `areas` registered at each item (`at` counted from
/// `items[0]` being `first`). A `PushClip` itself never expands the right edge
/// (so `clip-path: inset(0 -100vw)` does not create horizontal overflow).
/// Text items carry no width and are left out (text in a link counts through
/// the link's area).
/// (Called during layout, before `clip_areas`: the boxes are unclipped.)
pub(crate) fn right_extent<'a>(items: &[DisplayItem], areas: impl Iterator<Item = &'a LinkArea>, first: usize) -> f32 {
    let mut right = 0.0f32;
    let item_span = |item: &DisplayItem| -> Option<(f32, f32)> {
        match item {
            DisplayItem::Rect { x, w, .. }
            | DisplayItem::RoundRect { x, w, .. }
            | DisplayItem::Border { x, w, .. }
            | DisplayItem::Image { x, w, .. }
            | DisplayItem::Svg { x, w, .. }
            | DisplayItem::Picture { x, w, .. }
            | DisplayItem::Gradient { x, w, .. }
            | DisplayItem::GapRule { x, w, .. } => Some((*x, *x + *w)),
            DisplayItem::Backgrounds { paint, .. } => Some((paint[0], paint[0] + paint[2])),
            // CSS Backgrounds 3 §6.4: `border-image-outset` does not trigger scrolling.
            DisplayItem::BorderImage(bi) => Some((bi.x, bi.x + bi.w)),
            _ => None,
        }
    };
    let has_brackets = items.iter().any(|i| {
        matches!(
            i,
            DisplayItem::PushClip { .. } | DisplayItem::PushTransform(_) | DisplayItem::PushLayer { transform: Some(_), .. }
        )
    });
    if !has_brackets {
        for item in items {
            if let Some((_, r)) = item_span(item) {
                right = right.max(r);
            }
        }
        for b in areas {
            if b.w > 0.0 && b.h > 0.0 {
                if b.at.checked_sub(first).is_some_and(|i| i <= items.len()) {
                    right = right.max(b.x + b.w);
                }
            }
        }
        return right;
    }
    // Sparse change-point segments: active horizontal clip/transform state only
    // changes at bracket items, avoiding an O(items.len()) allocation.
    let mut segs: Vec<(usize, Option<(f32, f32)>)> = Vec::with_capacity(64);
    let mut transform_depth = 0u32;
    enum Frame {
        Clip(f32, f32),
        Transform,
        Noop,
    }
    let mut stack: Vec<Frame> = Vec::new();
    let mut clip_left = f32::NEG_INFINITY;
    let mut clip_right = f32::INFINITY;
    let current = |td: u32, cl: f32, cr: f32| -> Option<(f32, f32)> {
        if td > 0 || cr <= cl { None } else { Some((cl, cr)) }
    };
    let mut cur = current(transform_depth, clip_left, clip_right);
    segs.push((0, cur));
    for (idx, item) in items.iter().enumerate() {
        let mut changed = false;
        match item {
            DisplayItem::PushClip { x, w, h, .. } => {
                stack.push(Frame::Clip(clip_left, clip_right));
                if *w <= 0.0 || *h <= 0.0 {
                    clip_left = 0.0;
                    clip_right = 0.0;
                } else {
                    clip_left = clip_left.max(*x);
                    clip_right = clip_right.min(*x + *w);
                }
                changed = true;
            }
            DisplayItem::PushTransform(_) => {
                stack.push(Frame::Transform);
                transform_depth += 1;
                changed = true;
            }
            DisplayItem::PushLayer { transform, .. } => {
                if transform.is_some() {
                    stack.push(Frame::Transform);
                    transform_depth += 1;
                    changed = true;
                } else {
                    stack.push(Frame::Noop);
                }
            }
            DisplayItem::PushSticky { .. } => stack.push(Frame::Noop),
            DisplayItem::PopClip | DisplayItem::PopTransform | DisplayItem::PopLayer | DisplayItem::PopSticky => {
                match stack.pop() {
                    Some(Frame::Clip(l, r)) => {
                        clip_left = l;
                        clip_right = r;
                        changed = true;
                    }
                    Some(Frame::Transform) => {
                        transform_depth = transform_depth.saturating_sub(1);
                        changed = true;
                    }
                    Some(Frame::Noop) | None => {}
                }
            }
            _ => {
                if let Some((cl, cr)) = cur {
                    if let Some((l, r)) = item_span(item) {
                        if r > cl && l < cr {
                            right = right.max(r.min(cr));
                        }
                    }
                }
            }
        }
        if changed {
            let next = current(transform_depth, clip_left, clip_right);
            if next != cur {
                cur = next;
                segs.push((idx + 1, cur));
            }
        }
    }
    let max_idx = items.len();
    let mut cur_seg = 0usize;
    for b in areas {
        if b.w > 0.0 && b.h > 0.0 {
            let Some(i) = b.at.checked_sub(first).filter(|&i| i <= max_idx) else { continue };
            if !(segs[cur_seg].0 <= i && (cur_seg + 1 == segs.len() || i < segs[cur_seg + 1].0)) {
                if cur_seg + 1 < segs.len()
                    && segs[cur_seg + 1].0 <= i
                    && (cur_seg + 2 == segs.len() || i < segs[cur_seg + 2].0)
                {
                    cur_seg += 1;
                } else {
                    cur_seg = segs.partition_point(|s| s.0 <= i).saturating_sub(1);
                }
            }
            if let Some((cl, cr)) = segs[cur_seg].1 {
                let (l, r) = (b.x, b.x + b.w);
                if r > cl && l < cr {
                    right = right.max(r.min(cr));
                }
            }
        }
    }
    right
}

/// A sticky box recorded during block layout: its item span, `PushSticky`/`PopSticky`
/// indices, and the `links` and `boxes` ranges that move with it.
pub(crate) struct StickyRecord {
    pub(crate) node: Option<NodeId>,
    pub(crate) item_start: usize,
    pub(crate) push_idx: usize,
    pub(crate) pop_idx: usize,
    pub(crate) links: std::ops::Range<usize>,
    pub(crate) boxes: std::ops::Range<usize>,
}

/// Physical edges (`slop_style::container::EDGE_*`) to which a sticky box
/// is currently stuck, derived from its sticky offset `(dx, dy)` and insets.
pub(crate) fn sticky_stuck_edges(
    dx: f32,
    dy: f32,
    top: Option<f32>,
    bottom: Option<f32>,
    left: Option<f32>,
    right: Option<f32>,
) -> u8 {
    let mut edges = 0u8;
    if dy > 0.5 && top.is_some() {
        edges |= slop_style::container::EDGE_TOP;
    }
    if dy < -0.5 && bottom.is_some() {
        edges |= slop_style::container::EDGE_BOTTOM;
    }
    if dx > 0.5 && left.is_some() {
        edges |= slop_style::container::EDGE_LEFT;
    }
    if dx < -0.5 && right.is_some() {
        edges |= slop_style::container::EDGE_RIGHT;
    }
    edges
}

/// Compute the 2D `(dx, dy)` sticky offset (CSS Positioned Layout 3 §3.6)
/// for a sticky box at `box_rect = [x, y, w, h]` constrained to
/// `cb_rect = [x, y, w, h]` inside a scrollport at `[sp_x, sp_y, sp_w, sp_h]`.
///
/// - `top`/`bottom`/`left`/`right` are resolved px insets (`None` = `auto`).
/// - `rtl` is the containing block's inline direction (for overconstrained
///   `left` + `right`: in LTR `left` wins; in RTL `right` wins; for
///   `top` + `bottom`, `top` always wins).
#[allow(clippy::too_many_arguments)]
pub fn sticky_offset(
    box_rect: [f32; 4],
    cb_rect: [f32; 4],
    top: Option<f32>,
    bottom: Option<f32>,
    left: Option<f32>,
    right: Option<f32>,
    rtl: bool,
    sp_x: f32,
    sp_y: f32,
    sp_w: f32,
    sp_h: f32,
) -> (f32, f32) {
    let dx = sticky_axis_offset(
        box_rect[0],
        box_rect[2],
        cb_rect[0],
        cb_rect[2],
        sp_x,
        sp_w,
        left,
        right,
        !rtl,
    );
    let dy = sticky_axis_offset(
        box_rect[1],
        box_rect[3],
        cb_rect[1],
        cb_rect[3],
        sp_y,
        sp_h,
        top,
        bottom,
        true,
    );
    (dx, dy)
}

#[allow(clippy::too_many_arguments)]
fn sticky_axis_offset(
    box_pos: f32,
    box_size: f32,
    cb_pos: f32,
    cb_size: f32,
    sp_pos: f32,
    sp_size: f32,
    start_inset: Option<f32>,
    end_inset: Option<f32>,
    start_wins: bool,
) -> f32 {
    if start_inset.is_none() && end_inset.is_none() {
        return 0.0;
    }
    let min_pos = cb_pos.min(box_pos);
    let max_pos = (cb_pos + cb_size - box_size).max(box_pos);

    let mut v_start = start_inset.map(|s| sp_pos + s);
    let mut v_end = end_inset.map(|e| sp_pos + sp_size - e);

    if let (Some(vs), Some(ve)) = (v_start, v_end) {
        if ve - vs < box_size {
            if start_wins {
                v_end = Some(vs + box_size);
            } else {
                v_start = Some(ve - box_size);
            }
        }
    }

    let mut pos = box_pos;
    if let Some(ve) = v_end {
        if pos + box_size > ve {
            pos = (ve - box_size).max(min_pos);
        }
    }
    if let Some(vs) = v_start {
        if pos < vs {
            pos = vs.min(max_pos);
        }
    }
    pos - box_pos
}

/// A sticky box's bracket (as in [`DisplayItem::PushSticky`]) and the
/// ranges of `links` and `boxes` that move with it.
#[derive(Debug, Clone)]
pub struct StickyArea {
    pub box_rect: [f32; 4],
    pub cb_rect: [f32; 4],
    pub top: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    pub right: Option<f32>,
    pub rtl: bool,
    pub viewport: [f32; 2],
    pub links: std::ops::Range<usize>,
    pub boxes: std::ops::Range<usize>,
    /// Unshifted document-space X coordinates + original horizontal sticky
    /// insets and layout-time baked horizontal shift, so `getBoundingClientRect`
    /// can recompute horizontal viewport sticky when `window.scrollX` changes.
    pub orig_box_x: f32,
    pub orig_cb_x: f32,
    pub orig_left: Option<f32>,
    pub orig_right: Option<f32>,
    pub baked_dx: f32,
}

impl StickyArea {
    /// How far the box has moved `(dx, dy)` from its place in the page.
    pub fn offset_2d(&self, scroll_x: f32, scroll_y: f32, vp_w: f32, vp_h: f32) -> (f32, f32) {
        sticky_offset(
            self.box_rect,
            self.cb_rect,
            self.top,
            self.bottom,
            self.left,
            self.right,
            self.rtl,
            scroll_x,
            scroll_y,
            vp_w,
            vp_h,
        )
    }

    /// How far the box has moved down from its place in the page.
    pub fn offset(&self, scroll_y: f32) -> f32 {
        self.offset_2d(0.0, scroll_y, self.viewport[0], self.viewport[1]).1
    }
}

/// Hit-test sticky areas at viewport `(x, y)` and vertical scroll `scroll_y`,
/// accumulating offsets for nested sticky ancestors.
fn sticky_offset_for_node_in(
    sticky: &[StickyArea],
    links: &[LinkArea],
    boxes: &[LinkArea],
    node: slop_html::NodeId,
    scroll_x: f32,
    scroll_y: f32,
) -> (f32, f32) {
    if sticky.is_empty() {
        return (0.0, 0.0);
    }
    // `sticky` is recorded inner-before-outer; find the innermost sticky area
    // whose `boxes` or `links` range contains `node`.
    let mut target_idx = None;
    for (i, s) in sticky.iter().enumerate() {
        let in_boxes = s.boxes.end <= boxes.len() && boxes[s.boxes.clone()].iter().any(|b| b.node == node);
        let in_links = !in_boxes && s.links.end <= links.len() && links[s.links.clone()].iter().any(|b| b.node == node);
        if in_boxes || in_links {
            target_idx = Some(i);
            break;
        }
    }
    let Some(target) = target_idx else {
        return (0.0, 0.0);
    };
    let mut shifts = vec![(0.0f32, 0.0f32); sticky.len()];
    for i in (target..sticky.len()).rev() {
        let s = &sticky[i];
        let mut parent_shift = (0.0f32, 0.0f32);
        for j in (i + 1)..sticky.len() {
            let p = &sticky[j];
            let contains_boxes = !s.boxes.is_empty() && p.boxes.start <= s.boxes.start && s.boxes.end <= p.boxes.end;
            let contains_links = !s.links.is_empty() && p.links.start <= s.links.start && s.links.end <= p.links.end;
            if contains_boxes || contains_links {
                parent_shift = shifts[j];
                break;
            }
        }
        let mut shifted_box = s.box_rect;
        shifted_box[0] += parent_shift.0;
        shifted_box[1] += parent_shift.1;
        let mut shifted_cb = s.cb_rect;
        shifted_cb[0] += parent_shift.0;
        shifted_cb[1] += parent_shift.1;
        let (_, dy) = sticky_offset(
            shifted_box,
            shifted_cb,
            s.top,
            s.bottom,
            None,
            None,
            s.rtl,
            0.0,
            scroll_y,
            s.viewport[0],
            s.viewport[1],
        );
        let dx = if s.orig_left.is_some() || s.orig_right.is_some() {
            let mut h_box = s.box_rect;
            h_box[0] = s.orig_box_x + parent_shift.0;
            let mut h_cb = s.cb_rect;
            h_cb[0] = s.orig_cb_x + parent_shift.0;
            let (dx_now, _) = sticky_offset(
                h_box,
                h_cb,
                None,
                None,
                s.orig_left,
                s.orig_right,
                s.rtl,
                scroll_x,
                0.0,
                s.viewport[0],
                s.viewport[1],
            );
            dx_now - s.baked_dx
        } else {
            0.0
        };
        shifts[i] = (parent_shift.0 + dx, parent_shift.1 + dy);
    }
    shifts[target]
}

fn sticky_hit_area_in<'a>(
    sticky: &[StickyArea],
    links: &'a [LinkArea],
    boxes: &'a [LinkArea],
    x: f32,
    y: f32,
    scroll_y: f32,
    include_boxes: bool,
) -> Option<&'a LinkArea> {
    if sticky.is_empty() {
        return None;
    }
    // `sticky` is recorded inner-before-outer, so iterating in reverse visits
    // enclosing sticky ancestors before their nested sticky descendants.
    let mut shifts = vec![(0.0f32, 0.0f32); sticky.len()];
    for i in (0..sticky.len()).rev() {
        let s = &sticky[i];
        // Find the nearest enclosing sticky ancestor (higher index whose boxes/links span contains ours).
        let mut parent_shift = (0.0f32, 0.0f32);
        for j in (i + 1)..sticky.len() {
            let p = &sticky[j];
            let contains_boxes = !s.boxes.is_empty() && p.boxes.start <= s.boxes.start && s.boxes.end <= p.boxes.end;
            let contains_links = !s.links.is_empty() && p.links.start <= s.links.start && s.links.end <= p.links.end;
            if contains_boxes || contains_links {
                parent_shift = shifts[j];
                break;
            }
        }
        let mut br = s.box_rect;
        let mut cr = s.cb_rect;
        br[0] += parent_shift.0;
        br[1] += parent_shift.1;
        cr[0] += parent_shift.0;
        cr[1] += parent_shift.1;
        let (dx, dy) = sticky_offset(
            br,
            cr,
            s.top,
            s.bottom,
            s.left,
            s.right,
            s.rtl,
            0.0,
            scroll_y,
            s.viewport[0],
            s.viewport[1],
        );
        shifts[i] = (parent_shift.0 + dx, parent_shift.1 + dy);
    }
    // Check innermost/last sticky areas first.
    for (i, s) in sticky.iter().enumerate() {
        let (dx, dy) = shifts[i];
        if dx == 0.0 && dy == 0.0 {
            continue;
        }
        let px = x - dx;
        let py = y + scroll_y - dy;
        let link = topmost_area(links.get(s.links.clone()).unwrap_or(&[]), px, py);
        if !include_boxes {
            if link.is_some() {
                return link;
            }
            continue;
        }
        let bx = topmost_area(boxes.get(s.boxes.clone()).unwrap_or(&[]), px, py);
        if let Some(hit) = pick_link_or_box(link, bx) {
            return Some(hit);
        }
    }
    None
}

/// Whether an area with stack `a` is painted over one with stack `b`
/// (CSS 2.1 appendix E, with every positioned box taken as a stacking
/// level of its own): where the two part ways, the higher `z-index` is on
/// top, and of equal ones the later in the document; a positioned box is
/// over the content of the box it is positioned in unless its `z-index` is
/// negative. `Equal` for the same stack: there the later area is inside
/// or after the other.
fn stacked_above(a: &[(i32, u32)], b: &[(i32, u32)]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return x.cmp(y);
        }
    }
    match a.len().cmp(&b.len()) {
        Ordering::Greater if a[b.len()].0 >= 0 => Ordering::Greater,
        Ordering::Greater => Ordering::Less,
        Ordering::Less if b[a.len()].0 >= 0 => Ordering::Less,
        Ordering::Less => Ordering::Greater,
        Ordering::Equal => Ordering::Equal,
    }
}

/// The area at a point that is painted last: of the topmost stack there,
/// the innermost (the last registered).
fn topmost(areas: &[LinkArea], x: f32, y: f32) -> Option<NodeId> {
    topmost_area(areas, x, y).map(|l| l.node)
}

fn det3_f(h: &[f32; 9]) -> f32 {
    h[0] * (h[4] * h[8] - h[7] * h[5])
        - h[3] * (h[1] * h[8] - h[7] * h[2])
        + h[6] * (h[1] * h[5] - h[4] * h[2])
}

fn inv3_f(h: &[f32; 9]) -> Option<[f32; 9]> {
    let d = det3_f(h);
    if d.abs() < 1e-9 || !d.is_finite() {
        return None;
    }
    let inv = 1.0 / d;
    Some([
        (h[4] * h[8] - h[7] * h[5]) * inv,
        (h[7] * h[2] - h[1] * h[8]) * inv,
        (h[1] * h[5] - h[4] * h[2]) * inv,
        (h[6] * h[5] - h[3] * h[8]) * inv,
        (h[0] * h[8] - h[6] * h[2]) * inv,
        (h[3] * h[2] - h[0] * h[5]) * inv,
        (h[3] * h[7] - h[6] * h[4]) * inv,
        (h[6] * h[1] - h[0] * h[7]) * inv,
        (h[0] * h[4] - h[3] * h[1]) * inv,
    ])
}

fn det4_f(m: &[f32; 16]) -> f32 {
    let minor = |c0: usize, c1: usize, c2: usize, r0: usize, r1: usize, r2: usize| -> f32 {
        let a = m[c0 * 4 + r0];
        let b = m[c1 * 4 + r0];
        let c = m[c2 * 4 + r0];
        let d = m[c0 * 4 + r1];
        let e = m[c1 * 4 + r1];
        let f = m[c2 * 4 + r1];
        let g = m[c0 * 4 + r2];
        let h = m[c1 * 4 + r2];
        let i = m[c2 * 4 + r2];
        a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g)
    };
    m[0] * minor(1, 2, 3, 1, 2, 3)
        - m[4] * minor(0, 2, 3, 1, 2, 3)
        + m[8] * minor(0, 1, 3, 1, 2, 3)
        - m[12] * minor(0, 1, 2, 1, 2, 3)
}

/// Document-space 4×4 column-major transform matrix for a [`Transform`] layer.
pub fn transform_doc_matrix(t: &Transform) -> [f32; 16] {
    let [ox, oy] = t.origin;
    let local = t.matrix3d.unwrap_or_else(|| {
        let [a, b, c, d] = t.matrix;
        [
            a, b, 0.0, 0.0,
            c, d, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            t.translate[0], t.translate[1], 0.0, 1.0,
        ]
    });
    let t_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, ox, oy, 0.0, 1.0];
    let t_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -ox, -oy, 0.0, 1.0];
    let mut m_doc = slop_style::mul4(slop_style::mul4(t_pos, local), t_neg);
    if let Some((d, [pox, poy])) = t.parent_persp {
        let p_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, pox, poy, 0.0, 1.0];
        let persp = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, -1.0 / d, 0.0, 0.0, 0.0, 1.0];
        let p_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -pox, -poy, 0.0, 1.0];
        m_doc = slop_style::mul4(slop_style::mul4(slop_style::mul4(p_pos, persp), p_neg), m_doc);
    }
    m_doc
}

/// Axis-aligned bounding box `[x, y, w, h]` of `rect` transformed by column-major 4×4 `m`.
fn transform_rect(rect: [f32; 4], m: [f32; 16]) -> [f32; 4] {
    let [x, y, w, h] = rect;
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for [cx, cy] in [[x, y], [x + w, y], [x + w, y + h], [x, y + h]] {
        let vx = m[0] * cx + m[4] * cy + m[12];
        let vy = m[1] * cx + m[5] * cy + m[13];
        let vw = m[3] * cx + m[7] * cy + m[15];
        if vw > 1e-4 {
            let px = vx / vw;
            let py = vy / vw;
            x0 = x0.min(px);
            y0 = y0.min(py);
            x1 = x1.max(px);
            y1 = y1.max(py);
        }
    }
    if x1 >= x0 && y1 >= y0 && x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite() {
        let clean = |v: f32| {
            let r = v.round();
            if (v - r).abs() < 1e-4 { r } else { v }
        };
        let (rx0, ry0) = (clean(x0), clean(y0));
        [rx0, ry0, clean(x1 - x0), clean(y1 - y0)]
    } else {
        [0.0, 0.0, 0.0, 0.0]
    }
}

fn topmost_area(areas: &[LinkArea], x: f32, y: f32) -> Option<&LinkArea> {
    let mut best: Option<(&LinkArea, f32, Option<u32>)> = None;
    for l in areas.iter() {
        let Some((z_hit, ctx_3d)) = l.contains_hit(x, y) else { continue };
        let beats = match best {
            None => true,
            Some((b, bz, b_ctx)) => {
                if ctx_3d.is_some() && ctx_3d == b_ctx && (z_hit - bz).abs() > 1e-3 {
                    z_hit > bz
                } else {
                    stacked_above(&l.stack, &b.stack) != std::cmp::Ordering::Less
                }
            }
        };
        if beats {
            best = Some((l, z_hit, ctx_3d));
        }
    }
    best.map(|(l, _, _)| l)
}

/// Choose between a hit link and a hit box: a box in a higher stacking context
/// (e.g. a popup menu, dropdown, or dialog overlaid over underlying `<a href>`
/// links) wins over the link; within the same stacking context the inline link
/// wins since inline elements have no block box of their own.
fn pick_link_or_box<'a>(link: Option<&'a LinkArea>, bx: Option<&'a LinkArea>) -> Option<&'a LinkArea> {
    match (link, bx) {
        (Some(l), Some(b)) if stacked_above(&b.stack, &l.stack) == std::cmp::Ordering::Greater => Some(b),
        (Some(l), Some(b)) if b.fragment && stacked_above(&b.stack, &l.stack) != std::cmp::Ordering::Less => Some(b),
        (Some(l), Some(b)) if b.at > l.at && stacked_above(&b.stack, &l.stack) != std::cmp::Ordering::Less => Some(b),
        (Some(l), _) => Some(l),
        (None, b) => b,
    }
}

fn hit(links: &[LinkArea], x: f32, y: f32) -> Option<NodeId> {
    topmost(links, x, y)
}

fn inverse_hit_point(m: &[f32; 16], x: f32, y: f32) -> Option<(f32, f32, f32)> {
    let h_mat = [m[0], m[1], m[3], m[4], m[5], m[7], m[12], m[13], m[15]];
    let det_h = det3_f(&h_mat);
    if det_h.abs() < 1e-9 || !det_h.is_finite() {
        return None;
    }
    let h_inv = inv3_f(&h_mat)?;
    let ux = h_inv[0] * x + h_inv[3] * y + h_inv[6];
    let uy = h_inv[1] * x + h_inv[4] * y + h_inv[7];
    let uw = h_inv[2] * x + h_inv[5] * y + h_inv[8];
    if uw.abs() < 1e-7 {
        return None;
    }
    let (sx, sy) = (ux / uw, uy / uw);
    let w_fwd = m[3] * sx + m[7] * sy + m[15];
    if w_fwd <= 1e-4 {
        return None;
    }
    let z_fwd = m[2] * sx + m[6] * sy + m[14];
    Some((sx, sy, z_fwd / w_fwd))
}

fn hit_corner_inside(u: f32, v: f32, r: f32, k: f32) -> bool {
    if r <= 0.0 || u >= r || v >= r {
        return true;
    }
    if u < 0.0 || v < 0.0 {
        return false;
    }
    if (k - 1.0).abs() < 1e-5 {
        let dx = r - u;
        let dy = r - v;
        return dx * dx + dy * dy <= r * r;
    }
    if k.is_infinite() {
        return k.is_sign_positive();
    }
    if k >= 64.0 {
        return true;
    }
    if k <= -64.0 {
        return false;
    }
    let nx = (u / r).clamp(0.0, 1.0);
    let ny = (v / r).clamp(0.0, 1.0);
    if k.abs() < 1e-6 {
        return nx + ny >= 1.0;
    }
    if k > 0.0 {
        let p = 2.0_f32.powf(k);
        (1.0 - nx).powf(p) + (1.0 - ny).powf(p) <= 1.0
    } else {
        let p = 2.0_f32.powf(-k);
        nx.powf(p) + ny.powf(p) >= 1.0
    }
}

impl HitClip {
    fn contains(&self, x: f32, y: f32) -> bool {
        match self {
            HitClip::RoundedRect { x: rx, y: ry, w, h, radii, corner_shape, transform } => {
                if *w <= 0.0 || *h <= 0.0 {
                    return false;
                }
                let (cx, cy) = match transform {
                    Some(tr) => match inverse_hit_point(&tr.matrix, x, y) {
                        Some((sx, sy, _)) => (sx, sy),
                        None => return false,
                    },
                    None => (x, y),
                };
                if cx < *rx || cx >= *rx + *w || cy < *ry || cy >= *ry + *h {
                    return false;
                }
                if radii[0] < 0.0 {
                    let (a, b) = (*w * 0.5, *h * 0.5);
                    if a <= 0.0 || b <= 0.0 {
                        return false;
                    }
                    let nx = (cx - (*rx + a)) / a;
                    let ny = (cy - (*ry + b)) / b;
                    return nx * nx + ny * ny <= 1.0;
                }
                let mut r = radii.map(|v| v.max(0.0));
                let mut f = 1.0_f32;
                for (sum, span) in [(r[0] + r[1], *w), (r[2] + r[3], *w), (r[0] + r[3], *h), (r[1] + r[2], *h)] {
                    if sum > span && sum > 0.0 {
                        f = f.min(span / sum);
                    }
                }
                if f < 1.0 {
                    for v in &mut r {
                        *v *= f;
                    }
                }
                let lx = cx - *rx;
                let ly = cy - *ry;
                let rx_in = (*rx + *w) - cx;
                let by_in = (*ry + *h) - cy;
                if lx < r[0] && ly < r[0] && !hit_corner_inside(lx, ly, r[0], corner_shape[0]) {
                    return false;
                }
                if rx_in < r[1] && ly < r[1] && !hit_corner_inside(rx_in, ly, r[1], corner_shape[1]) {
                    return false;
                }
                if rx_in < r[2] && by_in < r[2] && !hit_corner_inside(rx_in, by_in, r[2], corner_shape[2]) {
                    return false;
                }
                if lx < r[3] && by_in < r[3] && !hit_corner_inside(lx, by_in, r[3], corner_shape[3]) {
                    return false;
                }
                true
            }
            HitClip::Polygon { even_odd, points, transform } => {
                if points.len() < 3 {
                    return false;
                }
                let (cx, cy) = match transform {
                    Some(tr) => match inverse_hit_point(&tr.matrix, x, y) {
                        Some((sx, sy, _)) => (sx, sy),
                        None => return false,
                    },
                    None => (x, y),
                };
                let n = points.len();
                if *even_odd {
                    let mut inside = false;
                    let mut j = n - 1;
                    for i in 0..n {
                        let (xi, yi) = (points[i][0], points[i][1]);
                        let (xj, yj) = (points[j][0], points[j][1]);
                        if (yi > cy) != (yj > cy) {
                            let x_int = xi + (cy - yi) * (xj - xi) / (yj - yi);
                            if cx < x_int {
                                inside = !inside;
                            }
                        }
                        j = i;
                    }
                    inside
                } else {
                    let mut wn = 0i32;
                    for i in 0..n {
                        let p1 = points[i];
                        let p2 = points[(i + 1) % n];
                        if p1[1] <= cy {
                            if p2[1] > cy && ((p2[0] - p1[0]) * (cy - p1[1]) - (cx - p1[0]) * (p2[1] - p1[1])) > 0.0 {
                                wn += 1;
                            }
                        } else if p2[1] <= cy && ((p2[0] - p1[0]) * (cy - p1[1]) - (cx - p1[0]) * (p2[1] - p1[1])) < 0.0 {
                            wn -= 1;
                        }
                    }
                    wn != 0
                }
            }
        }
    }
}

impl LinkArea {
    /// Whether `(x, y)` in document coordinates hits this area; returns
    /// `(z_depth, context_3d)` when hit.
    fn contains_hit(&self, x: f32, y: f32) -> Option<(f32, Option<u32>)> {
        if !self.hit || self.w <= 0.0 || self.h <= 0.0 {
            return None;
        }
        let res = match &self.transform {
            None => {
                if x < self.x || x >= self.x + self.w || y < self.y || y >= self.y + self.h {
                    return None;
                }
                (0.0, None)
            }
            Some(tr) => {
                if tr.ancestor_culled || tr.self_culled {
                    return None;
                }
                let (m, ctx_3d) = (tr.matrix, tr.context_3d);
                let h_mat = [m[0], m[1], m[3], m[4], m[5], m[7], m[12], m[13], m[15]];
                let det_h = det3_f(&h_mat);
                if det_h.abs() < 1e-9 || !det_h.is_finite() {
                    return None;
                }
                let (sx, sy, z) = inverse_hit_point(&m, x, y)?;
                if sx < self.x || sx >= self.x + self.w || sy < self.y || sy >= self.y + self.h {
                    return None;
                }
                (z, ctx_3d)
            }
        };
        if let Some(clips) = &self.clips {
            for clip in clips.iter() {
                if !clip.contains(x, y) {
                    return None;
                }
            }
        }
        Some(res)
    }

    /// The unclipped border box `[x, y, w, h]` for DOM geometry APIs
    /// (`offsetWidth`, `offsetHeight`, `getComputedStyle`).
    pub fn border_box(&self) -> [f32; 4] {
        self.unclipped
    }

    /// The axis-aligned bounding box `[x, y, w, h]` after ancestor/own 2D & 3D
    /// transforms, for `Element.prototype.getBoundingClientRect()`.
    pub fn transformed_border_box(&self) -> [f32; 4] {
        let Some(tr) = &self.transform else { return self.unclipped };
        transform_rect(self.unclipped, tr.matrix)
    }

    /// The positioned boxes the area is in, outermost first: each one's
    /// `z-index` and its number in document order (for debugging hit tests).
    pub fn stack(&self) -> &[(i32, u32)] {
        &self.stack
    }
}

impl LayoutResult {
    /// The link at a page position (for content that scrolls).
    pub fn hit_layout(&self) -> HitLayout {
        HitLayout {
            links: self.links.clone(),
            boxes: self.boxes.clone(),
            fixed_links: self.fixed_links.clone(),
            fixed_boxes: self.fixed_boxes.clone(),
            sticky: self.sticky.clone(),
            scroll_x: self.scroll_x,
            baked_scroll: self.baked_scroll.clone(),
            inner_stickies: self.inner_stickies.clone(),
        }
    }

    pub fn link_at(&self, x: f32, y: f32) -> Option<NodeId> {
        hit(&self.links, x, y)
    }

    /// The link at a viewport position, taking fixed content into account.
    pub fn link_at_viewport(&self, x: f32, y: f32, scroll_y: f32) -> Option<NodeId> {
        let fixed = topmost_area(&self.fixed_links, x, y);
        let page = topmost_area(&self.links, x, y + scroll_y);
        match (fixed, page) {
            (Some(f), Some(p)) if stacked_above(&p.stack, &f.stack) == std::cmp::Ordering::Greater => Some(p.node),
            (Some(f), _) => Some(f.node),
            (None, _) => self.sticky_hit_area(x, y, scroll_y, false).map(|a| a.node).or(page.map(|p| p.node)),
        }
    }

    /// What a viewport point hits inside a sticky box that has moved.
    fn sticky_hit_area(&self, x: f32, y: f32, scroll_y: f32, boxes: bool) -> Option<&LinkArea> {
        sticky_hit_area_in(&self.sticky, &self.links, &self.boxes, x, y, scroll_y, boxes)
    }

    /// Viewport-level `position: sticky` offset `(dx, dy)` for `node` at
    /// `(scroll_x, scroll_y)` (CSS Positioned Layout 3 §3.6).
    pub fn sticky_offset_for_node(&self, node: slop_html::NodeId, scroll_x: f32, scroll_y: f32) -> (f32, f32) {
        sticky_offset_for_node_in(&self.sticky, &self.links, &self.boxes, node, scroll_x, scroll_y)
    }

    /// The innermost element box at a page position (links win within the same
    /// stacking context since inline elements have no box of their own, while a
    /// higher stacking context box such as a popup menu wins over links under it).
    pub fn element_at(&self, x: f32, y: f32) -> Option<NodeId> {
        let link = topmost_area(&self.links, x, y);
        let bx = topmost_area(&self.boxes, x, y);
        pick_link_or_box(link, bx).map(|a| a.node)
    }

    /// The element at a point of the viewport: fixed content (painted on
    /// top, not scrolled) first, then the page under it.
    pub fn element_at_viewport(&self, x: f32, y: f32, scroll_y: f32) -> Option<NodeId> {
        // Fixed content is over the page unless the page's box there is
        // stacked higher (a dialog's scrolling panel over its fixed backdrop).
        let fixed = pick_link_or_box(
            topmost_area(&self.fixed_links, x, y),
            topmost_area(&self.fixed_boxes, x, y),
        );
        let page = pick_link_or_box(
            topmost_area(&self.links, x, y + scroll_y),
            topmost_area(&self.boxes, x, y + scroll_y),
        );
        match (fixed, page) {
            (Some(f), Some(p)) if stacked_above(&p.stack, &f.stack) == std::cmp::Ordering::Greater => Some(p.node),
            (Some(f), _) => Some(f.node),
            (None, _) => {
                let sticky = self.sticky_hit_area(x, y, scroll_y, true);
                match (sticky, page) {
                    (Some(s), Some(p)) if stacked_above(&p.stack, &s.stack) == std::cmp::Ordering::Greater => Some(p.node),
                    (Some(s), _) => Some(s.node),
                    (None, p) => p.map(|a| a.node),
                }
            }
        }
    }

    /// The items that scroll with the page: all but `position: fixed`
    /// content, which is in viewport coordinates.
    pub fn page_items(&self) -> impl Iterator<Item = &DisplayItem> {
        let mut fixed = 0u32;
        self.items.iter().filter(move |i| {
            match i {
                DisplayItem::PushFixed => fixed += 1,
                DisplayItem::PopFixed => fixed = fixed.saturating_sub(1),
                _ => {}
            }
            fixed == 0
        })
    }

    /// The page's text in reading order, one line per line box.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut last_baseline = f32::NAN;
        let mut last_end = 0.0;
        for item in &self.items {
            if let DisplayItem::Text { text, baseline, x, size, .. } = item {
                if (baseline - last_baseline).abs() > 1.0 {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                } else if *x > last_end + size * 0.1 {
                    out.push(' ');
                }
                // Right-to-left runs are drawn reversed; give them back in reading order.
                out.push_str(&bidi::reading_order(text));
                last_baseline = *baseline;
                last_end = x + text.chars().count() as f32 * size * 0.5;
            }
        }
        out
    }

    /// Pick a visible non-fixed anchor box near the top of the viewport for
    /// CSS Scroll Anchoring. Returns `None` at the very top of the page
    /// (`scroll_y <= 1.0`) so inserting content above the fold does not scroll
    /// a user who hasn't scrolled yet.
    pub fn pick_scroll_anchor(&self, scroll_y: f32, viewport_h: f32) -> Option<(NodeId, f32)> {
        if scroll_y <= 1.0 || viewport_h <= 0.0 {
            return None;
        }
        let view_bottom = scroll_y + viewport_h;
        // Prefer the topmost visible box that starts within the viewport; on
        // ties (parent and first child sharing the same `y`), prefer the later
        // (deeper, more specific) box in tree order.
        let mut best: Option<(NodeId, f32)> = None;
        for b in self.boxes.iter().filter(|b| !b.fragment) {
            if b.w <= 0.0 || b.h <= 0.0 {
                continue;
            }
            if b.y >= scroll_y - 1.0 && b.y < view_bottom {
                let better = match best {
                    None => true,
                    Some((_, best_y)) => b.y <= best_y + 0.5,
                };
                if better {
                    best = Some((b.node, b.y));
                }
            }
        }
        if best.is_some() {
            return best;
        }
        // Fallback: a box straddling the top edge of the viewport (excluding
        // root-level wrappers anchored at y == 0).
        let mut straddle: Option<(NodeId, f32)> = None;
        for b in self.boxes.iter().filter(|b| !b.fragment) {
            if b.w > 0.0 && b.h > 0.0 && b.y > 1.0 && b.y < scroll_y && b.y + b.h > scroll_y {
                straddle = Some((b.node, b.y));
            }
        }
        straddle
    }

    /// Compute the vertical shift `new_y - old_y` of a previously chosen scroll
    /// anchor after a relayout. Returns `None` if the node disappeared, became
    /// zero-sized, or moved less than 0.5 px.
    pub fn scroll_anchor_delta(&self, anchor: (NodeId, f32)) -> Option<f32> {
        let (node, old_y) = anchor;
        let b = self.boxes.iter().find(|b| !b.fragment && b.node == node && b.w > 0.0 && b.h > 0.0)?;
        let delta = b.y - old_y;
        (delta.abs() >= 0.5).then_some(delta)
    }

    /// Fast paint-only update when `restyle_subtrees_checked_with_containers`
    /// already confirmed that no layout-affecting property changed under `roots`.
    /// Patches `Rect`, `RoundRect`, `Image`, `Svg`, and 2D `PushLayer`
    /// transform display items in-place when only `background_color`, `color`,
    /// `opacity`/`paint_opacity`, `cursor`, `pointer_events`, or an
    /// element's 2D linear `transform` (`scale`/`rotate`/`skew`/`matrix`)
    /// changed, avoiding a full `layout_with` pass. Returns `true` if
    /// `self.items` was updated in place, or `false` if a full relayout is
    /// needed.
    pub fn try_update_paint_only(
        &mut self,
        doc: &Document,
        roots: &[NodeId],
        old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
        new_styles: &StyleMap,
        layout_changed: bool,
    ) -> bool {
        self.try_update_paint_only_explained(doc, roots, old_styles, new_styles, layout_changed)
            .is_ok()
    }

    /// Like [`Self::try_update_paint_only`], returning the exact static reason
    /// string when falling back to a full layout pass (exposed via `GET /perf`).
    pub fn try_update_paint_only_explained(
        &mut self,
        doc: &Document,
        roots: &[NodeId],
        old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
        new_styles: &StyleMap,
        layout_changed: bool,
    ) -> Result<(), &'static str> {
        self.try_update_paint_with_damage(doc, roots, old_styles, new_styles, layout_changed).map(|_| ())
    }

    /// Like [`Self::try_update_paint_only_explained`], also reporting
    /// exact paint damage (mutated non-transform nodes, moved transform regions,
    /// and whether any display item actually changed).
    pub fn try_update_paint_with_damage(
        &mut self,
        doc: &Document,
        roots: &[NodeId],
        old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
        new_styles: &StyleMap,
        layout_changed: bool,
    ) -> Result<PaintUpdateDamage, &'static str> {
        let mut changed: HashMap<NodeId, (Color, Color, f32, bool)> = HashMap::new();
        let mut border_nodes: HashMap<NodeId, ([(u32, u8); 4], bool)> = HashMap::new();
        let mut bg_grad_nodes: HashMap<NodeId, &Arc<Vec<BgLayer>>> = HashMap::new();
        let mut fg_text_candidates: Vec<(NodeId, u32, f32, u32, u8)> = Vec::new();
        let mut tf_nodes: HashMap<NodeId, (&ComputedStyle, bool)> = HashMap::new();
        let mut layer_op_nodes: HashMap<NodeId, f32> = HashMap::new();
        fn bg_layers_gradient_only_diff(old: &[BgLayer], new: &[BgLayer]) -> bool {
            if old.is_empty() || old.len() != new.len() {
                return false;
            }
            old.iter().zip(new.iter()).all(|(ol, nl)| {
                ol.clip != slop_style::background::BOX_TEXT
                    && nl.clip != slop_style::background::BOX_TEXT
                    && !ol.local
                    && !nl.local
                    && !ol.fixed
                    && !nl.fixed
                    && ol.resolution == nl.resolution
                    && ol.size == nl.size
                    && ol.position == nl.position
                    && ol.repeat == nl.repeat
                    && ol.fill == nl.fill
                    && ol.origin == nl.origin
                    && ol.clip == nl.clip
                    && ol.composite == nl.composite
                    && ol.blend_mode == nl.blend_mode
                    && (ol.image == nl.image
                        || matches!((&ol.image, &nl.image), (BgImage::Gradient(_), BgImage::Gradient(_))))
            })
        }
        for &raw_root in roots {
            let shallow = raw_root & slop_style::SHALLOW_ROOT != 0;
            let root = raw_root & !slop_style::SHALLOW_ROOT;
            if root >= doc.nodes.len() {
                return Err("root_out_of_bounds");
            }
            if shallow {
                // For a SHALLOW_ROOT, `restyle_subtrees_prepared` only walks
                // descendants when `root`'s own style changed in a way that
                // can reach children via inheritance.
                let old_rc = old_styles.get(&root).and_then(|s| s.as_ref());
                let new_rc = new_styles.get(root).and_then(|s| s.as_ref());
                if match (old_rc, new_rc) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Rc::ptr_eq(a, b) || **a == **b,
                    _ => false,
                } {
                    continue;
                }
                if doc.shadow_root(root).is_some() || doc.children(root).iter().any(|&c| doc.element(c).is_some()) {
                    let shadow_sr = doc.shadow_root(root);
                    let pruned = !doc.element(root).is_some_and(|e| e.is_html("slot") || e.is_html("details"))
                        && match (old_rc, new_rc) {
                            (Some(old), Some(new)) => {
                                old.inherited_for_children_eq_ignoring_cursor(new)
                                    && doc.children(root).iter().all(|&c| {
                                        doc.element(c).is_none()
                                            || new_styles.get(c).and_then(Option::as_ref).is_some_and(|cs| !cs.inherits_non_inherited)
                                    })
                                    && shadow_sr.is_none_or(|sr| {
                                        doc.children(sr).iter().all(|&c| {
                                            doc.element(c).is_none()
                                                || new_styles.get(c).and_then(Option::as_ref).is_some_and(|cs| !cs.inherits_non_inherited)
                                        })
                                    })
                            }
                            _ => false,
                        };
                    if !pruned {
                        return Err("shallow_changed_with_children");
                    }
                }
            }
            let iter: Box<dyn Iterator<Item = NodeId> + '_> = if shallow {
                Box::new(std::iter::once(root))
            } else {
                Box::new(std::iter::once(root).chain(doc.composed_descendants(root)))
            };
            for n in iter {
                let old = old_styles.get(&n).and_then(|s| s.as_deref());
                let new = new_styles.get(n).and_then(|s| s.as_deref());
                match (old, new) {
                    (None, None) => continue,
                    (Some(o), Some(nw)) => {
                        if layout_changed && !o.layout_eq_ignoring_2d_transform(nw) {
                            return Err("layout_eq_diff");
                        }
                        let bg_changed = o.background_color != nw.background_color;
                        let fg_changed = o.color != nw.color;
                        let op_changed = (o.paint_opacity - nw.paint_opacity).abs() > 1e-4;
                        let layer_op_changed = match (o.layer_opacity, nw.layer_opacity) {
                            (Some(a), Some(b)) => (a - b).abs() > 1e-4,
                            (None, None) => false,
                            _ => true,
                        };
                        let border_changed = o.border_color != nw.border_color;
                        let tf_changed = o.transform != nw.transform
                            || o.transform_prop_ops != nw.transform_prop_ops
                            || o.combined_transform_ops != nw.combined_transform_ops
                            || o.translate != nw.translate
                            || o.own_translate != nw.own_translate
                            || o.own_scale != nw.own_scale
                            || o.own_rotate != nw.own_rotate;
                        let bg_layers_changed = o.background != nw.background;
                        let bg_grad_only = bg_layers_changed
                            && o.mask.is_empty()
                            && nw.mask.is_empty()
                            && bg_layers_gradient_only_diff(&o.background, &nw.background);
                        let complex_changed = o.visible != nw.visible
                            || o.border_radius != nw.border_radius
                            || o.corner_shape != nw.corner_shape
                            || o.border_image != nw.border_image
                            || o.box_shadow != nw.box_shadow
                            || (bg_layers_changed && !bg_grad_only)
                            || o.mask != nw.mask
                            || (o.backdrop_blur - nw.backdrop_blur).abs() > 1e-4
                            || o.backdrop_filter != nw.backdrop_filter
                            || o.filter != nw.filter
                            || (o.filter_blur - nw.filter_blur).abs() > 1e-4
                            || o.filter_shadow != nw.filter_shadow
                            || o.transform_3d != nw.transform_3d
                            || o.transform_box != nw.transform_box
                            || o.transform_origin != nw.transform_origin
                            || (o.transform_origin_z - nw.transform_origin_z).abs() > 1e-4
                            || o.perspective != nw.perspective
                            || o.perspective_origin != nw.perspective_origin
                            || o.backface_hidden != nw.backface_hidden
                            || o.preserve_3d != nw.preserve_3d
                            || o.outline_color != nw.outline_color
                            || o.outline_style != nw.outline_style
                            || o.text_shadow != nw.text_shadow;
                        if complex_changed {
                            return Err("complex_prop");
                        }
                        if tf_changed {
                            let unbaked = (o.compositor_transform && nw.compositor_transform)
                                || (o.will_change_transform && nw.will_change_transform);
                            let tl_changed = o.translate != nw.translate || o.own_translate != nw.own_translate;
                            if o.transform_3d.is_some()
                                || nw.transform_3d.is_some()
                                || o.preserve_3d
                                || nw.preserve_3d
                                || o.motion.is_some()
                                || nw.motion.is_some()
                                || (!unbaked && o.has_transform() != nw.has_transform())
                                || o.transform_origin != nw.transform_origin
                                || o.transform_origin_z != nw.transform_origin_z
                                || o.transform_box != nw.transform_box
                                || nw.transform_box.uses_content_box()
                                || o.perspective.is_some()
                                || nw.perspective.is_some()
                            {
                                return Err("tf_structure_or_3d");
                            }
                            if tl_changed && !unbaked {
                                return Err("tf_baked_translate");
                            }
                            tf_nodes.insert(n, (nw, unbaked));
                        }
                        if layer_op_changed {
                            if let (Some(_), Some(new_lo)) = (o.layer_opacity, nw.layer_opacity)
                                && !o.preserve_3d
                                && !nw.preserve_3d
                            {
                                layer_op_nodes.insert(n, new_lo);
                            } else {
                                return Err("layer_opacity_structure");
                            }
                        }
                        if bg_grad_only {
                            bg_grad_nodes.insert(n, &nw.background);
                        }
                        if !bg_changed && !fg_changed && !op_changed && !border_changed {
                            continue;
                        }
                        if fg_changed || op_changed {
                            // Text items are not tagged with NodeId; allow single-line leaf
                            // text color updates when `!op_changed` and styling is simple.
                            let has_text = doc.children(n).iter().any(|&c| {
                                matches!(&doc.node(c).data, slop_html::NodeData::Text(t) if t.bytes().any(|b| !b.is_ascii_whitespace()))
                            });
                            if has_text {
                                let simple_fg_text = !op_changed
                                    && fg_changed
                                    && doc.children(n).len() == 1
                                    && matches!(&doc.node(doc.children(n)[0]).data, slop_html::NodeData::Text(_))
                                    && nw.visible
                                    && nw.writing_mode == 0
                                    && !nw.underline
                                    && !nw.overline
                                    && !nw.line_through
                                    && nw.text_shadow.is_empty()
                                    && matches!(nw.emphasis_style, slop_style::TextEmphasisStyle::None)
                                    && !nw.has_transform()
                                    && nw.transform_3d.is_none()
                                    && !new_styles.before.contains_key(&n)
                                    && !new_styles.after.contains_key(&n)
                                    && !new_styles.first_letter.contains_key(&n)
                                    && !new_styles.first_line.contains_key(&n);
                                if simple_fg_text {
                                    fg_text_candidates.push((n, rgb(o.color), o.font_size, rgb(nw.color), alpha(nw.color, nw.paint_opacity)));
                                } else {
                                    return Err("has_text");
                                }
                            }
                        }
                        if op_changed {
                            // Opacity also modulates shadows, backgrounds, border-images, masks, backdrop, outlines.
                            if o.border_image.is_some()
                                || nw.border_image.is_some()
                                || o.outline.is_some()
                                || nw.outline.is_some()
                                || !o.box_shadow.is_empty()
                                || !o.background.is_empty()
                                || !o.mask.is_empty()
                                || o.backdrop_blur > 0.0
                                || o.backdrop_filter.is_some()
                            {
                                return Err("op_border_shadow");
                            }
                        }
                        if border_changed || (op_changed && nw.border_width.iter().any(|&w| w > 0.0)) {
                            if nw.border_image.is_some() {
                                return Err("complex_prop");
                            }
                            let bcol = |i: usize| {
                                let c = nw.border_color(i);
                                (rgb(c), alpha(c, nw.paint_opacity))
                            };
                            let cols = [bcol(0), bcol(1), bcol(2), bcol(3)];
                            let needs_border = (0..4).any(|i| nw.border_width[i] > 0.0 && cols[i].1 > 0);
                            border_nodes.insert(n, (cols, needs_border));
                        }
                        if bg_changed || fg_changed || op_changed {
                            let needs_bg = nw.background_color.is_visible() && nw.paint_opacity > 0.0;
                            changed.insert(n, (nw.background_color, nw.color, nw.paint_opacity, needs_bg));
                        }
                    }
                    _ => return Err("node_style_presence_changed"),
                }
            }
        }
        if changed.is_empty() && border_nodes.is_empty() && bg_grad_nodes.is_empty() && fg_text_candidates.is_empty() && tf_nodes.is_empty() && layer_op_nodes.is_empty() {
            return Ok(PaintUpdateDamage::default());
        }
        // Resolve each leaf text color update read-only before mutating any item.
        // For batches (>8), index boxes and Text items once so resolution stays
        // O(B + I + K log I) instead of O(K * (B + I)).
        let mut fg_text_updates: Vec<(usize, NodeId, u32, u8)> = Vec::with_capacity(fg_text_candidates.len());
        let fg_box_idx: Option<HashMap<NodeId, Option<(usize, bool)>>> = (fg_text_candidates.len() > 8).then(|| {
            let mut m: HashMap<NodeId, Option<(usize, bool)>> = HashMap::with_capacity(self.boxes.len() + self.fixed_boxes.len());
            for (i, b) in self.boxes.iter().enumerate() {
                m.entry(b.node).and_modify(|v| *v = None).or_insert(Some((i, false)));
            }
            for (i, b) in self.fixed_boxes.iter().enumerate() {
                m.entry(b.node).and_modify(|v| *v = None).or_insert(Some((i, true)));
            }
            m
        });
        let fg_text_idx: Option<Vec<(f32, usize, bool)>> = (fg_text_candidates.len() > 8).then(|| {
            let mut v: Vec<(f32, usize, bool)> = Vec::new();
            let mut fixed_depth = 0usize;
            for (idx, item) in self.items.iter().enumerate() {
                match item {
                    DisplayItem::PushFixed => fixed_depth += 1,
                    DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                    DisplayItem::Text { baseline, .. } => v.push((*baseline, idx, fixed_depth > 0)),
                    _ => {}
                }
            }
            v.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            v
        });
        for &(el, old_rgb, font_size, new_rgb, new_a) in &fg_text_candidates {
            let (bi, is_fixed) = if let Some(ref bm) = fg_box_idx {
                match bm.get(&el) {
                    Some(Some(pair)) => *pair,
                    Some(None) => return Err("fg_text_multi_box"),
                    None => return Err("fg_text_no_box"),
                }
            } else {
                let mut box_match: Option<(usize, bool)> = None;
                for (i, b) in self.boxes.iter().enumerate() {
                    if b.node == el {
                        if box_match.is_some() {
                            return Err("fg_text_multi_box");
                        }
                        box_match = Some((i, false));
                    }
                }
                for (i, b) in self.fixed_boxes.iter().enumerate() {
                    if b.node == el {
                        if box_match.is_some() {
                            return Err("fg_text_multi_box");
                        }
                        box_match = Some((i, true));
                    }
                }
                let Some(pair) = box_match else {
                    return Err("fg_text_no_box");
                };
                pair
            };
            let area = if is_fixed { &self.fixed_boxes[bi] } else { &self.boxes[bi] };
            let [bx, by, bw, bh] = area.unclipped;
            if bw <= 0.0 || bh <= 0.0 {
                return Err("fg_text_empty_box");
            }
            let mut text_idx: Option<usize> = None;
            if let Some(ref ti) = fg_text_idx {
                let start = ti.partition_point(|&(bl, _, _)| bl < by);
                for &(bl, idx, item_fixed) in &ti[start..] {
                    if bl > by + bh + 2.0 {
                        break;
                    }
                    if item_fixed != is_fixed {
                        continue;
                    }
                    if let DisplayItem::Text { x, size, color, .. } = &self.items[idx]
                        && (*size - font_size).abs() < 0.01
                        && *color == old_rgb
                        && *x >= bx - 1.0
                        && *x <= bx + bw + 1.0
                    {
                        if text_idx.is_some() {
                            return Err("fg_text_multi_item");
                        }
                        text_idx = Some(idx);
                    }
                }
            } else {
                let mut fixed_depth = 0usize;
                for (idx, item) in self.items.iter().enumerate() {
                    match item {
                        DisplayItem::PushFixed => fixed_depth += 1,
                        DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                        DisplayItem::Text { x, baseline, size, color, .. }
                            if (fixed_depth > 0) == is_fixed
                                && (*size - font_size).abs() < 0.01
                                && *color == old_rgb
                                && *x >= bx - 1.0
                                && *x <= bx + bw + 1.0
                                && *baseline >= by
                                && *baseline <= by + bh + 2.0 =>
                        {
                            if text_idx.is_some() {
                                return Err("fg_text_multi_item");
                            }
                            text_idx = Some(idx);
                        }
                        _ => {}
                    }
                }
            }
            let Some(tidx) = text_idx else {
                return Err("fg_text_no_item");
            };
            fg_text_updates.push((tidx, el, new_rgb, new_a));
        }
        // Verify before mutating that every node needing a visible background,
        // gradient background, or border has a tagged item in `self.items`,
        // and every 2D transform / layer-opacity node has a transform layer.
        let mut need_bg_count = changed.values().filter(|v| v.3).count();
        let mut need_border_count = border_nodes.values().filter(|v| v.1).count();
        let mut resolved_tf: HashMap<NodeId, ([f32; 4], [f32; 2])> = HashMap::new();
        let mut found_layer_op: HashMap<NodeId, bool> = HashMap::new();
        let mut found_bg_grad: HashMap<NodeId, bool> = HashMap::new();
        if !tf_nodes.is_empty() && anchor::any(doc, new_styles) {
            return Err("tf_anchor_geometry");
        }
        if need_bg_count > 0 || need_border_count > 0 || !bg_grad_nodes.is_empty() || !tf_nodes.is_empty() || !layer_op_nodes.is_empty() {
            let mut found_bg: HashMap<NodeId, bool> = HashMap::new();
            let mut found_border: HashMap<NodeId, bool> = HashMap::new();
            for item in &self.items {
                match item {
                    DisplayItem::Rect { node: Some(n), .. } | DisplayItem::RoundRect { node: Some(n), .. }
                        if need_bg_count > 0 =>
                    {
                        if let Some(&(_, _, _, true)) = changed.get(n)
                            && found_bg.insert(*n, true).is_none()
                        {
                            need_bg_count -= 1;
                        }
                    }
                    DisplayItem::Border { node: Some(n), .. } if need_border_count > 0 => {
                        if let Some(&(_, true)) = border_nodes.get(n)
                            && found_border.insert(*n, true).is_none()
                        {
                            need_border_count -= 1;
                        }
                    }
                    DisplayItem::Backgrounds { node, layers, items: bg_items, mask, .. }
                        if !bg_grad_nodes.is_empty() && *node != u32::MAX =>
                    {
                        let n = *node as NodeId;
                        if let Some(&new_layers) = bg_grad_nodes.get(&n) {
                            if mask.is_some() || layers.len() != new_layers.len() {
                                return Err("bg_grad_mismatch");
                            }
                            if layers.len() > 1 {
                                for (i, li) in layers.iter().enumerate() {
                                    if let BgImage::Gradient(gi) = &li.image {
                                        for lj in &layers[i + 1..] {
                                            if let BgImage::Gradient(gj) = &lj.image && Arc::ptr_eq(gi, gj) {
                                                return Err("bg_grad_dup_arc");
                                            }
                                        }
                                    }
                                }
                            }
                            let mut any_grad = false;
                            for bi in bg_items {
                                if let DisplayItem::Gradient { gradient, .. } = bi {
                                    let matched = layers.iter().zip(new_layers.iter()).any(|(ol, nl)| {
                                        matches!(
                                            (&ol.image, &nl.image),
                                            (BgImage::Gradient(og), BgImage::Gradient(_)) if Arc::ptr_eq(gradient, og)
                                        )
                                    });
                                    if !matched {
                                        return Err("bg_grad_layer_miss");
                                    }
                                    any_grad = true;
                                }
                            }
                            if any_grad {
                                found_bg_grad.insert(n, true);
                            }
                        }
                    }
                    DisplayItem::PushLayer { transform: Some(tr), .. }
                    | DisplayItem::PushTransform(tr)
                        if !tf_nodes.is_empty() || !layer_op_nodes.is_empty() =>
                    {
                        if let Some(owner) = tr.owner {
                            if layer_op_nodes.contains_key(&owner) {
                                found_layer_op.insert(owner, true);
                            }
                            if let Some(&(nw, unbaked)) = tf_nodes.get(&owner) {
                                if tr.matrix3d.is_some() {
                                    return Err("tf_layer_3d");
                                }
                                if !unbaked && tr.translate != [0.0, 0.0] {
                                    return Err("tf_layer_3d_or_translate");
                                }
                                let (new_m, new_tl) = match nw.resolve_transform_4x4(tr.bounds[2], tr.bounds[3]) {
                                    None => (
                                        nw.transform.unwrap_or([1.0, 0.0, 0.0, 1.0]),
                                        if unbaked {
                                            nw.translate.as_ref().map_or([0.0, 0.0], |(tx, ty)| [tx.resolve(tr.bounds[2]), ty.resolve(tr.bounds[3])])
                                        } else {
                                            [0.0, 0.0]
                                        },
                                    ),
                                    Some(m) => {
                                        if !slop_style::is_matrix_2d(&m) {
                                            return Err("tf_resolved_3d");
                                        }
                                        if !unbaked && (m[12].abs() > 1e-4 || m[13].abs() > 1e-4) {
                                            return Err("tf_resolved_3d_or_translate");
                                        }
                                        ([m[0], m[1], m[4], m[5]], if unbaked { [m[12], m[13]] } else { [0.0, 0.0] })
                                    }
                                };
                                if resolved_tf.insert(owner, (new_m, new_tl)).is_some() {
                                    return Err("tf_fragmented");
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if need_bg_count > 0 {
                return Err("missing_bg_item");
            }
            if need_border_count > 0 {
                return Err("missing_border_item");
            }
            if found_bg_grad.len() != bg_grad_nodes.len() {
                return Err("missing_bg_grad_item");
            }
            if resolved_tf.len() != tf_nodes.len() {
                return Err("missing_tf_layer");
            }
            if found_layer_op.len() != layer_op_nodes.len() {
                return Err("missing_layer_op");
            }
        }
        let mut new_locals = HashMap::new();
        let mut mutated_nodes: Vec<NodeId> = Vec::new();
        let mut any_item_changed = false;
        let mut fixed_depth = 0u32;
        let mut tf_fallbacks: Vec<(NodeId, bool, [f32; 4], [f32; 4])> = Vec::new();
        for item in &mut self.items {
            match item {
                DisplayItem::PushFixed => fixed_depth += 1,
                DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                DisplayItem::PushLayer { transform: Some(tr), .. }
                | DisplayItem::PushTransform(tr) => {
                    if let Some(owner) = tr.owner {
                        if let Some(&new_op) = layer_op_nodes.get(&owner)
                            && tr.opacity.is_none_or(|old| (old - new_op).abs() > 1e-4)
                        {
                            tr.opacity = Some(new_op);
                            any_item_changed = true;
                            if !mutated_nodes.contains(&owner) {
                                mutated_nodes.push(owner);
                            }
                        }
                        if let Some(&(m, tl)) = resolved_tf.get(&owner)
                            && (tr.matrix != m || tr.translate != tl)
                        {
                            let before = transform_rect(tr.bounds, transform_doc_matrix(tr));
                            tr.matrix = m;
                            tr.translate = tl;
                            let after_m = transform_doc_matrix(tr);
                            let after = transform_rect(tr.bounds, after_m);
                            any_item_changed = true;
                            new_locals.insert(owner, after_m);
                            tf_fallbacks.push((owner, fixed_depth > 0, before, after));
                        }
                    }
                }
                DisplayItem::Rect { color, alpha: a, node: Some(n), .. }
                | DisplayItem::RoundRect { color, alpha: a, node: Some(n), .. } => {
                    if let Some(&(bg, _, op, _)) = changed.get(n) {
                        let new_color = rgb(bg);
                        let new_a = alpha(bg, op);
                        if *color != new_color || *a != new_a {
                            *color = new_color;
                            *a = new_a;
                            any_item_changed = true;
                            if !mutated_nodes.contains(n) {
                                mutated_nodes.push(*n);
                            }
                        }
                    }
                }
                DisplayItem::Border { colors, node: Some(n), .. } => {
                    if let Some(&(new_cols, _)) = border_nodes.get(n)
                        && *colors != new_cols
                    {
                        *colors = new_cols;
                        any_item_changed = true;
                        if !mutated_nodes.contains(n) {
                            mutated_nodes.push(*n);
                        }
                    }
                }
                DisplayItem::Backgrounds { node, layers, items: bg_items, mask: None, .. }
                    if !bg_grad_nodes.is_empty() && *node != u32::MAX =>
                {
                    let n = *node as NodeId;
                    if let Some(&new_layers) = bg_grad_nodes.get(&n) {
                        for bi in bg_items.iter_mut() {
                            if let DisplayItem::Gradient { gradient, .. } = bi
                                && let Some((_, nl)) = layers.iter().zip(new_layers.iter()).find(|(ol, _)| {
                                    matches!(&ol.image, BgImage::Gradient(og) if Arc::ptr_eq(gradient, og))
                                })
                                && let BgImage::Gradient(ng) = &nl.image
                            {
                                if !Arc::ptr_eq(gradient, ng) && **gradient != **ng {
                                    *gradient = ng.clone();
                                    any_item_changed = true;
                                    if !mutated_nodes.contains(&n) {
                                        mutated_nodes.push(n);
                                    }
                                }
                            }
                        }
                        *layers = new_layers.clone();
                    }
                }
                DisplayItem::Image { node, alpha: a, .. } => {
                    if let Some(&(_, _, op, _)) = changed.get(node) {
                        let new_a = (op * 255.0).round().clamp(0.0, 255.0) as u8;
                        if *a != new_a {
                            *a = new_a;
                            any_item_changed = true;
                            if !mutated_nodes.contains(node) {
                                mutated_nodes.push(*node);
                            }
                        }
                    }
                }
                DisplayItem::Svg { node, color, alpha: a, .. } => {
                    if let Some(&(_, fg, op, _)) = changed.get(node) {
                        let new_color = rgb(fg);
                        let new_a = (op * 255.0).round().clamp(0.0, 255.0) as u8;
                        if *color != new_color || *a != new_a {
                            *color = new_color;
                            *a = new_a;
                            any_item_changed = true;
                            if !mutated_nodes.contains(node) {
                                mutated_nodes.push(*node);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for (tidx, el, new_rgb, new_a) in fg_text_updates {
            if let DisplayItem::Text { color, alpha: a, .. } = &mut self.items[tidx]
                && (*color != new_rgb || *a != new_a)
            {
                *color = new_rgb;
                *a = new_a;
                any_item_changed = true;
                if !mutated_nodes.contains(&el) {
                    mutated_nodes.push(el);
                }
            }
        }
        if any_item_changed {
            self.revision = next_layout_revision();
        }
        if new_locals.is_empty() {
            return Ok(PaintUpdateDamage {
                mutated_nodes,
                transformed: None,
                any_item_changed,
            });
        }
        // Recompose each affected stack once. The previous hit snapshot
        // is still in use on the script thread and must stay immutable.
        let mut cache = HashMap::new();
        let mut moved = Vec::new();
        let mut covered_owners: Vec<NodeId> = Vec::new();
        for (areas, fixed) in [
            (&mut self.boxes, false), (&mut self.links, false),
            (&mut self.fixed_boxes, true), (&mut self.fixed_links, true),
        ] {
            for area in areas {
                let Some(t) = &area.transform else { continue };
                let updated = t.updated(&new_locals, &mut cache);
                if Arc::ptr_eq(t, &updated) {
                    continue;
                }
                let mut cur = Some(updated.as_ref());
                while let Some(ht) = cur {
                    if let Some(o) = ht.owner
                        && new_locals.contains_key(&o)
                        && !covered_owners.contains(&o)
                    {
                        covered_owners.push(o);
                    }
                    cur = ht.parent.as_deref();
                }
                let before = area.transformed_border_box();
                area.transform = Some(updated);
                moved.push(TransformedRegion { node: area.node, fixed, before, after: area.transformed_border_box() });
            }
        }
        for (owner, fixed, before, after) in tf_fallbacks {
            if !covered_owners.contains(&owner) {
                moved.push(TransformedRegion { node: owner, fixed, before, after });
            }
        }
        Ok(PaintUpdateDamage {
            mutated_nodes,
            transformed: Some(moved),
            any_item_changed,
        })
    }

    /// Update `HitTransform` chains in place on a display-list-stripped
    /// `LayoutResult` (used by the script thread's `hit_layout`) when a subtree
    /// restyle only changed paint-only properties and/or 2D transforms.
    ///
    /// Returns `Ok(true)` if any `HitTransform` changed, `Ok(false)` if all
    /// changes were purely non-geometric paint updates, or `Err` if a full
    /// layout is still required.
    pub fn try_update_hit_transforms(
        &mut self,
        doc: &Document,
        roots: &[NodeId],
        old_styles: &HashMap<NodeId, Option<Rc<ComputedStyle>>>,
        new_styles: &StyleMap,
    ) -> Result<bool, &'static str> {
        try_update_hit_transforms_in(
            &mut self.boxes,
            &mut self.links,
            &mut self.fixed_boxes,
            &mut self.fixed_links,
            doc,
            roots,
            old_styles,
            new_styles,
        )
    }

    /// Attempt to patch single-line leaf `textContent` updates directly inside
    /// `self.items` and `self.boxes` without running a full-document layout.
    ///
    /// Every check is verified read-only before any item or box is mutated; if
    /// any node wraps, collides with a sibling, uses complex text styling, or
    /// could move another element, returns `Err(reason)` with `self` untouched
    /// so the caller falls back cleanly to a full layout.
    pub fn try_patch_leaf_texts(
        &mut self,
        doc: &Document,
        fonts: &mut slop_gfx::FontLibrary,
        nodes: &[NodeId],
    ) -> Result<LeafTextPatchDamage, &'static str> {
        if nodes.is_empty() {
            return Ok(LeafTextPatchDamage::default());
        }
        let styles = self.styles.as_ref().ok_or("no_styles")?;

        fn is_simple_single_line_text(s: &str) -> bool {
            if s.is_empty()
                || s.starts_with(char::is_whitespace)
                || s.ends_with(char::is_whitespace)
                || s.contains("  ")
            {
                return false;
            }
            for c in s.chars() {
                let u = c as u32;
                if u < 0x20 || u == 0x7f {
                    return false;
                }
                // Reject bidi/RTL ranges and zero-width formatters.
                if matches!(
                    u,
                    0x0590..=0x08FF
                        | 0x200B..=0x200F
                        | 0x202A..=0x202E
                        | 0x2060..=0x2069
                        | 0xFB1D..=0xFEFF
                ) {
                    return false;
                }
            }
            true
        }

        fn measure_inline_line(fonts: &mut slop_gfx::FontLibrary, font: FontKey, size: f32, text: &str) -> f32 {
            let f = fonts.get(font);
            let space_w = f.advance(' ', size);
            let mut w = 0.0f32;
            let mut first = true;
            for word in text.split(' ') {
                if !first {
                    w += space_w;
                }
                first = false;
                if !word.is_empty() {
                    w += f.measure(word, size);
                }
            }
            w
        }

        fn find_unique_box(boxes: &[LinkArea], fixed_boxes: &[LinkArea], node: NodeId) -> Option<(usize, bool)> {
            let mut found: Option<(usize, bool)> = None;
            for (i, b) in boxes.iter().enumerate() {
                if b.node == node {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((i, false));
                }
            }
            for (i, b) in fixed_boxes.iter().enumerate() {
                if b.node == node {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((i, true));
                }
            }
            found
        }

        struct StagedPatch {
            el: NodeId,
            box_idx: usize,
            is_fixed: bool,
            text_idx: usize,
            new_text: String,
            new_text_x: f32,
            new_bx: f32,
            new_bw: f32,
            box_changed: bool,
            chrome_items: Vec<usize>,
            parent_resize: Option<(usize, f32)>,
        }

        let mut dedup: Vec<NodeId> = Vec::with_capacity(nodes.len());
        for &n in nodes {
            if !dedup.contains(&n) {
                dedup.push(n);
            }
        }

        let mut staged: Vec<StagedPatch> = Vec::with_capacity(dedup.len());
        // Track updated horizontal intervals per parent/grandparent container
        // so multiple patched siblings in the same row cannot collide.
        let mut effective_spans: HashMap<NodeId, (f32, f32)> = HashMap::new();
        // For batches (>8), index unique boxes, link nodes, and Text baselines
        // once so resolution stays O(B + I + K log I) instead of O(K * (B + I)).
        let batch_box_idx: Option<HashMap<NodeId, Option<(usize, bool)>>> = (dedup.len() > 8).then(|| {
            let mut m: HashMap<NodeId, Option<(usize, bool)>> = HashMap::with_capacity(self.boxes.len() + self.fixed_boxes.len());
            for (i, b) in self.boxes.iter().enumerate() {
                m.entry(b.node).and_modify(|v| *v = None).or_insert(Some((i, false)));
            }
            for (i, b) in self.fixed_boxes.iter().enumerate() {
                m.entry(b.node).and_modify(|v| *v = None).or_insert(Some((i, true)));
            }
            m
        });
        let batch_text_idx: Option<Vec<(f32, usize, bool)>> = (dedup.len() > 8).then(|| {
            let mut v: Vec<(f32, usize, bool)> = Vec::new();
            let mut fixed_depth = 0usize;
            for (idx, item) in self.items.iter().enumerate() {
                match item {
                    DisplayItem::PushFixed => fixed_depth += 1,
                    DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                    DisplayItem::Text { baseline, .. } => v.push((*baseline, idx, fixed_depth > 0)),
                    _ => {}
                }
            }
            v.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            v
        });
        let lookup_unique_box = |n: NodeId| -> Option<(usize, bool)> {
            if let Some(ref bm) = batch_box_idx {
                bm.get(&n).and_then(|&v| v)
            } else {
                find_unique_box(&self.boxes, &self.fixed_boxes, n)
            }
        };

        for el in dedup {
            let Some(el_data) = doc.element(el) else {
                return Err("not_element");
            };
            if el_data.namespace != slop_html::Namespace::Html
                || matches!(
                    el_data.name.as_str(),
                    "style" | "script" | "textarea" | "title" | "option" | "input" | "select" | "button"
                )
            {
                return Err("special_element");
            }
            let children = doc.children(el);
            if children.len() != 1 {
                return Err("not_single_child");
            }
            let raw_text = match &doc.nodes[children[0]].data {
                slop_html::NodeData::Text(t) => t.as_str(),
                _ => return Err("not_text_child"),
            };
            if !is_simple_single_line_text(raw_text) {
                return Err("complex_text");
            }
            let Some(s) = styles.get(el).and_then(Option::as_ref) else {
                return Err("no_node_style");
            };
            if !s.visible
                || s.display == slop_style::Display::None
                || s.writing_mode != 0
                || s.direction != slop_style::Direction::Ltr
                || s.letter_spacing != 0.0
                || s.word_spacing != 0.0
                || s.text_transform != slop_style::TextTransform::None
                || !s.text_shadow.is_empty()
                || s.underline
                || s.overline
                || s.line_through
                || !matches!(s.emphasis_style, slop_style::TextEmphasisStyle::None)
                || !matches!(s.text_overflow, (slop_style::TextOverflowValue::Clip, slop_style::TextOverflowValue::Clip))
                || s.extra_computed_value("font-variant-emoji").is_some()
                || styles.before.contains_key(&el)
                || styles.after.contains_key(&el)
                || styles.first_letter.contains_key(&el)
                || styles.first_line.contains_key(&el)
                || s.has_transform()
                || s.transform_3d.is_some()
                || s.perspective.is_some()
                || s.preserve_3d
                || !s.box_shadow.is_empty()
                || !s.background.is_empty()
                || !s.mask.is_empty()
                || s.border_image.is_some()
                || s.outline.is_some()
                || s.backdrop_blur > 0.0
                || s.backdrop_filter.is_some()
                || s.filter.is_some()
                || s.filter_blur > 0.0
                || s.filter_shadow.is_some()
                || self.scrollers.contains_key(&el)
                || s.order != 0
                || s.padding[1].has_percentage()
                || s.padding[3].has_percentage()
            {
                return Err("complex_style");
            }

            let Some((box_idx, is_fixed)) = lookup_unique_box(el) else {
                return Err("no_unique_box");
            };
            let boxes_slice = if is_fixed { &self.fixed_boxes } else { &self.boxes };
            let links_slice = if is_fixed { &self.fixed_links } else { &self.links };
            let area = &boxes_slice[box_idx];
            let [bx, by, bw, bh] = area.unclipped;
            if bw <= 0.0 || bh <= 0.0 {
                return Err("empty_box");
            }

            let want_color = rgb(s.color);
            let mut text_match: Option<(usize, f32, FontKey, f32, &str)> = None;
            if let Some(ref ti) = batch_text_idx {
                let start = ti.partition_point(|&(bl, _, _)| bl < by);
                for &(bl, idx, item_fixed) in &ti[start..] {
                    if bl > by + bh + 2.0 {
                        break;
                    }
                    if item_fixed != is_fixed {
                        continue;
                    }
                    if let DisplayItem::Text { x, text, font, size, color, .. } = &self.items[idx]
                        && (*size - s.font_size).abs() < 0.01
                        && *color == want_color
                        && *x >= bx - 1.0
                        && *x <= bx + bw + 1.0
                    {
                        if text_match.is_some() {
                            return Err("multiple_text_items");
                        }
                        text_match = Some((idx, *x, *font, *size, text.as_str()));
                    }
                }
            } else {
                let mut fixed_depth = 0usize;
                for (idx, item) in self.items.iter().enumerate() {
                    match item {
                        DisplayItem::PushFixed => fixed_depth += 1,
                        DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                        DisplayItem::Text { x, baseline, text, font, size, color, .. }
                            if (fixed_depth > 0) == is_fixed
                                && (*size - s.font_size).abs() < 0.01
                                && *color == want_color
                                && *x >= bx - 1.0
                                && *x <= bx + bw + 1.0
                                && *baseline >= by
                                && *baseline <= by + bh + 2.0 =>
                        {
                            if text_match.is_some() {
                                return Err("multiple_text_items");
                            }
                            text_match = Some((idx, *x, *font, *size, text.as_str()));
                        }
                        _ => {}
                    }
                }
            }
            let Some((text_idx, text_x, font, font_size, old_text)) = text_match else {
                return Err("no_text_item");
            };
            if old_text == raw_text {
                continue;
            }
            let old_w = measure_inline_line(fonts, font, font_size, old_text);
            if text_x + old_w > bx + bw + 2.5 {
                return Err("text_outside_box");
            }
            let new_w = measure_inline_line(fonts, font, font_size, raw_text);
            let dw = new_w - old_w;

            let pad_l = s.border_width[3] + s.padding[3].resolve(0.0);
            let pad_r = s.border_width[1] + s.padding[1].resolve(0.0);
            let content_x = bx + pad_l;
            let content_w = (bw - pad_l - pad_r).max(0.0);

            let (new_bx, new_bw, new_text_x, parent_resize) =
                if !s.width.is_auto() && !area.fragment && !s.overflow_scroll_container && new_w <= content_w + 0.5 {
                    let tx = if s.display == slop_style::Display::Grid {
                        if s.justify_items == slop_style::Align::Center {
                            content_x + (content_w - new_w) * 0.5
                        } else {
                            return Err("grid_align");
                        }
                    } else if s.display == slop_style::Display::Flex {
                        if !s.flex_column && s.justify_content == slop_style::Justify::Center {
                            content_x + (content_w - new_w) * 0.5
                        } else {
                            return Err("flex_align");
                        }
                    } else {
                        match s.text_align {
                            slop_style::TextAlign::Left | slop_style::TextAlign::Start | slop_style::TextAlign::Justify => text_x,
                            slop_style::TextAlign::Center | slop_style::TextAlign::WebkitCenter => content_x + (content_w - new_w) * 0.5,
                            slop_style::TextAlign::Right | slop_style::TextAlign::End => content_x + content_w - new_w,
                        }
                    };
                    (bx, bw, tx, None)
                } else {
                    // Auto-width single-line leaf: must not be out-of-flow or constrained by min/max width.
                    if !s.width.is_auto()
                        || matches!(s.position, slop_style::Position::Absolute | slop_style::Position::Fixed)
                        || (!s.min_width_auto && s.min_width.resolve(0.0) > 0.0)
                        || s.min_width_intrinsic != 0
                        || !s.max_width.is_auto()
                        || s.max_width_intrinsic != 0
                        || s.max_width_fit
                        || s.flex_grow != 0.0
                        || links_slice.iter().any(|l| l.node == el)
                    {
                        return Err("unsupported_sizing");
                    }
                    let Some(parent) = doc.parent(el) else {
                        return Err("no_parent");
                    };
                    let Some(p_style) = styles.get(parent).and_then(Option::as_ref) else {
                        return Err("no_parent_style");
                    };
                    if p_style.padding[1].has_percentage()
                        || p_style.padding[3].has_percentage()
                        || p_style.writing_mode != 0
                        || p_style.direction != slop_style::Direction::Ltr
                    {
                        return Err("complex_parent_style");
                    }
                    let Some((p_box_idx, p_fixed)) = lookup_unique_box(parent) else {
                        return Err("no_parent_box");
                    };
                    if p_fixed != is_fixed {
                        return Err("fixed_mismatch");
                    }
                    let p_area = &boxes_slice[p_box_idx];
                    let [px, _, pw, _] = p_area.unclipped;
                    let p_left = px + p_style.border_width[3] + p_style.padding[3].resolve(0.0);
                    let p_right = px + pw - p_style.border_width[1] - p_style.padding[1].resolve(0.0);

                    // `el` must be the last non-empty child of `parent`, and all
                    // element children must have default `order: 0`.
                    let mut seen_el = false;
                    let mut elem_count = 0usize;
                    let mut prev_elem: Option<NodeId> = None;
                    for &c in doc.children(parent) {
                        if c == el {
                            seen_el = true;
                            elem_count += 1;
                            continue;
                        }
                        if seen_el {
                            match &doc.nodes[c].data {
                                slop_html::NodeData::Element(_) => return Err("not_last_child"),
                                slop_html::NodeData::Text(t) if t.bytes().any(|b| !b.is_ascii_whitespace()) => {
                                    return Err("trailing_text_sibling");
                                }
                                _ => {}
                            }
                        } else if doc.element(c).is_some() {
                            if styles.get(c).and_then(Option::as_ref).is_some_and(|cs| cs.order != 0) {
                                return Err("non_zero_order");
                            }
                            elem_count += 1;
                            prev_elem = Some(c);
                        }
                    }
                    if !seen_el {
                        return Err("el_not_in_parent");
                    }

                    let new_bw = (bw + dw).max(0.0);
                    let is_row_flex = p_style.display == slop_style::Display::Flex
                        && !p_style.flex_column
                        && !p_style.flex_reverse
                        && !p_style.flex_wrap
                        && !p_style.legacy_box;

                    if is_row_flex
                        && ((p_style.justify_content == slop_style::Justify::SpaceBetween && elem_count >= 2)
                            || p_style.justify_content == slop_style::Justify::End)
                    {
                        // Mode 3: right-anchored last item in a row flex container.
                        let p_gap = p_style.column_gap.resolve(pw);
                        let min_left = if let Some(prev) = prev_elem {
                            if let Some(&(_, prev_r)) = effective_spans.get(&prev) {
                                prev_r + p_gap
                            } else if let Some((pb_idx, pb_fixed)) = lookup_unique_box(prev)
                                && pb_fixed == is_fixed
                            {
                                let pb = &boxes_slice[pb_idx].unclipped;
                                pb[0] + pb[2] + p_gap
                            } else {
                                return Err("no_prev_sib_box");
                            }
                        } else {
                            p_left
                        };
                        let new_bx = (bx + bw) - new_bw;
                        if new_bx < min_left + 4.0 || new_bx < p_left - 0.5 || (bx + bw) > p_right + 1.5 {
                            return Err("right_anchored_collision");
                        }
                        effective_spans.insert(el, (new_bx, bx + bw));
                        (new_bx, new_bw, text_x - dw, None)
                    } else {
                        // Mode 2: left-anchored trailing leaf.
                        if !matches!(s.text_align, slop_style::TextAlign::Left | slop_style::TextAlign::Start) {
                            return Err("non_left_align");
                        }
                        if area.fragment && !matches!(p_style.text_align, slop_style::TextAlign::Left | slop_style::TextAlign::Start) {
                            return Err("parent_non_left_align");
                        }
                        if p_style.display == slop_style::Display::Flex
                            && (!is_row_flex || p_style.justify_content != slop_style::Justify::Start)
                        {
                            return Err("unsupported_flex_parent");
                        }
                        let mut avail_right = p_right;
                        let mut parent_resize = None;
                        // Check if `parent` itself is a flex item in a row flex grandparent
                        // (e.g. a left-side flex wrapper next to a right-aligned chip).
                        if let Some(gp) = doc.parent(parent)
                            && let Some(gp_style) = styles.get(gp).and_then(Option::as_ref)
                            && gp_style.display == slop_style::Display::Flex
                        {
                            let gp_row_flex = !gp_style.flex_column
                                && !gp_style.flex_reverse
                                && !gp_style.flex_wrap
                                && !gp_style.legacy_box
                                && matches!(gp_style.justify_content, slop_style::Justify::Start | slop_style::Justify::SpaceBetween);
                            let p_transparent = !p_style.background_color.is_visible()
                                && p_style.border_width == [0.0; 4]
                                && p_style.box_shadow.is_empty()
                                && p_style.background.is_empty()
                                && p_style.outline.is_none()
                                && !p_style.overflow_hidden
                                && !p_style.overflow_scroll_container
                                && p_style.width.is_auto()
                                && p_style.flex_grow == 0.0;
                            if !p_style.width.is_auto() {
                                // Fixed-width parent box inside flex grandparent: `p_right` is already fixed.
                            } else if gp_row_flex && p_transparent {
                                let Some((gp_box_idx, gp_fixed)) = lookup_unique_box(gp) else {
                                    return Err("no_gp_box");
                                };
                                if gp_fixed != is_fixed || gp_style.padding[1].has_percentage() {
                                    return Err("gp_mismatch");
                                }
                                let gp_u = boxes_slice[gp_box_idx].unclipped;
                                let gp_right = gp_u[0] + gp_u[2] - gp_style.border_width[1] - gp_style.padding[1].resolve(0.0);
                                let gp_gap = gp_style.column_gap.resolve(gp_u[2]);
                                // Find next element sibling of `parent` inside `gp`.
                                let mut seen_p = false;
                                let mut next_sib: Option<NodeId> = None;
                                for &c in doc.children(gp) {
                                    if c == parent {
                                        seen_p = true;
                                        continue;
                                    }
                                    if seen_p && doc.element(c).is_some() {
                                        next_sib = Some(c);
                                        break;
                                    }
                                }
                                avail_right = if let Some(ns) = next_sib {
                                    if let Some(&(ns_l, _)) = effective_spans.get(&ns) {
                                        ns_l - gp_gap
                                    } else if let Some((nb_idx, nb_fixed)) = lookup_unique_box(ns)
                                        && nb_fixed == is_fixed
                                    {
                                        boxes_slice[nb_idx].unclipped[0] - gp_gap
                                    } else {
                                        return Err("no_next_sib_box");
                                    }
                                } else {
                                    gp_right
                                };
                                let new_pw = (pw + dw).max(0.0);
                                parent_resize = Some((p_box_idx, new_pw));
                                effective_spans.insert(parent, (px, px + new_pw));
                            } else {
                                return Err("flex_item_parent");
                            }
                        } else if p_style.width.is_auto() && !matches!(p_style.display, slop_style::Display::Block | slop_style::Display::FlowRoot | slop_style::Display::Flex) {
                            return Err("shrink_to_fit_parent");
                        }
                        if bx + new_bw > avail_right - 4.0 {
                            return Err("would_wrap_or_collide");
                        }
                        effective_spans.insert(el, (bx, bx + new_bw));
                        (bx, new_bw, text_x, parent_resize)
                    }
                };

            let box_changed = (new_bx - bx).abs() > 1e-4 || (new_bw - bw).abs() > 1e-4;
            let mut chrome_items = Vec::new();
            if box_changed {
                let mut fdepth = 0usize;
                for (idx, item) in self.items.iter().enumerate() {
                    match item {
                        DisplayItem::PushFixed => fdepth += 1,
                        DisplayItem::PopFixed => fdepth = fdepth.saturating_sub(1),
                        DisplayItem::Rect { node: Some(n), .. } if *n == el && (fdepth > 0) == is_fixed => {
                            chrome_items.push(idx);
                        }
                        DisplayItem::RoundRect { node: Some(n), radii, .. }
                        | DisplayItem::Border { node: Some(n), radii, .. }
                            if *n == el && (fdepth > 0) == is_fixed =>
                        {
                            if radii.iter().any(|&r| r * 2.0 > new_bw) {
                                return Err("radius_clamp");
                            }
                            chrome_items.push(idx);
                        }
                        _ => {}
                    }
                }
            }

            staged.push(StagedPatch {
                el,
                box_idx,
                is_fixed,
                text_idx,
                new_text: raw_text.to_string(),
                new_text_x,
                new_bx,
                new_bw,
                box_changed,
                chrome_items,
                parent_resize,
            });
        }

        if staged.is_empty() {
            return Ok(LeafTextPatchDamage::default());
        }

        let mut regions = Vec::with_capacity(staged.len() * 2);
        let mut geometry_changed = false;
        for p in staged {
            let _ = p.el;
            if let DisplayItem::Text { x, text, .. } = &mut self.items[p.text_idx] {
                *x = p.new_text_x;
                *text = p.new_text;
            }
            for ci in p.chrome_items {
                match &mut self.items[ci] {
                    DisplayItem::Rect { x, w, .. }
                    | DisplayItem::RoundRect { x, w, .. }
                    | DisplayItem::Border { x, w, .. } => {
                        *x = p.new_bx;
                        *w = p.new_bw;
                    }
                    _ => {}
                }
            }
            let boxes_slice = if p.is_fixed { &mut self.fixed_boxes } else { &mut self.boxes };
            let old_rect = boxes_slice[p.box_idx].transformed_border_box();
            regions.push((old_rect, p.is_fixed, p.box_idx));
            if p.box_changed {
                geometry_changed = true;
                let a = &mut boxes_slice[p.box_idx];
                let old_x = a.unclipped[0];
                let old_w = a.unclipped[2];
                a.unclipped[0] = p.new_bx;
                a.unclipped[2] = p.new_bw;
                if (a.x - old_x).abs() < 0.5 && (a.w - old_w).abs() < 0.5 {
                    a.x = p.new_bx;
                    a.w = p.new_bw;
                }
                if let Some((pi, new_pw)) = p.parent_resize {
                    let pa = &mut boxes_slice[pi];
                    let old_pw = pa.unclipped[2];
                    pa.unclipped[2] = new_pw;
                    if (pa.w - old_pw).abs() < 0.5 {
                        pa.w = new_pw;
                    }
                }
                let new_rect = boxes_slice[p.box_idx].transformed_border_box();
                regions.push((new_rect, p.is_fixed, p.box_idx));
            }
        }
        self.revision = next_layout_revision();
        Ok(LeafTextPatchDamage {
            regions,
            geometry_changed,
            any_item_changed: true,
        })
    }

    /// Patch an already-laid-out fixed-size `<img>` (including a placeholder
    /// `DisplayItem::Image` slot) when its decoded image arrives, updating its
    /// `object-fit` / `object-position` geometry and clearing the placeholder
    /// fill in place without running a full-document layout.
    pub fn try_patch_loaded_image(
        &mut self,
        doc: &Document,
        node: NodeId,
        natural: (f32, f32),
    ) -> Option<([f32; 4], bool, usize)> {
        let styles = self.styles.as_ref()?;
        let style = styles.get(node)?.as_ref()?;
        if style.width.is_auto() || (style.height.is_auto() && style.aspect_ratio.is_none()) {
            return None;
        }
        if matches!(style.height, slop_style::Size::Len(ref l) if l.has_percentage())
            && !doc
                .parent(node)
                .and_then(|p| styles.get(p))
                .and_then(Option::as_ref)
                .is_some_and(|ps| !ps.height.is_auto())
        {
            return None;
        }
        if style.padding.iter().any(|p| p.has_percentage()) {
            return None;
        }
        // Bail out if `srcset` specifies a custom pixel density descriptor.
        if doc.element(node).and_then(|e| e.attr("srcset")).is_some() {
            return None;
        }
        let mut found_box: Option<(usize, bool)> = None;
        for (i, b) in self.boxes.iter().enumerate() {
            if b.node == node {
                if found_box.is_some() {
                    return None;
                }
                found_box = Some((i, false));
            }
        }
        for (i, b) in self.fixed_boxes.iter().enumerate() {
            if b.node == node {
                if found_box.is_some() {
                    return None;
                }
                found_box = Some((i, true));
            }
        }
        let (box_idx, is_fixed) = found_box?;
        let area = if is_fixed { &self.fixed_boxes[box_idx] } else { &self.boxes[box_idx] };
        let [bx, by, bw, bh] = area.unclipped;
        if bw <= 0.0 || bh <= 0.0 {
            return None;
        }
        let bdw = style.border_width;
        let pad = [0, 1, 2, 3].map(|i| style.padding[i].resolve(0.0));
        let ix = bx + bdw[3] + pad[3];
        let iy = by + bdw[0] + pad[0];
        let iw = bw - bdw[1] - bdw[3] - pad[1] - pad[3];
        let ih = bh - bdw[0] - bdw[2] - pad[0] - pad[2];
        if iw <= 0.0 || ih <= 0.0 {
            return None;
        }
        let outer = crate::radii_for(style, bw, bh);
        let inset = bdw[0].max(bdw[3]) + pad[0].max(pad[3]);
        let radii = outer.map(|r| (r - inset).max(0.0));
        let (nat_opt, ratio_only) = if natural.0 > 0.0 && natural.1 > 0.0 {
            (Some(natural), None)
        } else if natural.0 < 0.0 && natural.1 < 0.0 {
            (None, Some(natural.0.abs() / natural.1.abs()))
        } else {
            (None, None)
        };
        let ([vx0, vy0, vw, vh], new_radii, new_full) =
            inline::compute_fitted_image_geometry(style, [ix, iy, iw, ih], radii, nat_opt, ratio_only)?;

        let mut img_idx = None;
        for (idx, item) in self.items.iter().enumerate() {
            if let DisplayItem::Image { node: n, .. } = item
                && *n == node
            {
                img_idx = Some(idx);
                break;
            }
        }
        let img_idx = img_idx?;
        if let DisplayItem::Image { x, y, w, h, radii: r, full, .. } = &mut self.items[img_idx] {
            *x = vx0;
            *y = vy0;
            *w = vw;
            *h = vh;
            *r = new_radii;
            *full = new_full;
        }
        // Clear the synthetic light-gray placeholder rect if the element has no
        // explicit author background-color (so transparent or letterboxed images
        // match a full layout).
        if !style.background_color.is_visible() {
            for item in &mut self.items[..img_idx] {
                match item {
                    DisplayItem::Rect { node: Some(n), color, alpha, .. }
                    | DisplayItem::RoundRect { node: Some(n), color, alpha, .. }
                        if *n == node && *color == 0xf0f0f0 =>
                    {
                        *alpha = 0;
                    }
                    _ => {}
                }
            }
        }
        self.revision = next_layout_revision();
        Some((area.transformed_border_box(), is_fixed, box_idx))
    }

    /// Zero-restyle, zero-relayout compositor animation step for software /
    /// multiprocess rendering: patches compositor-owned `Transform` layers
    /// (`tr.node == Some(node)`) directly in `self.items` from
    /// [`slop_style::Animations::sample_compositor`]. Returns `None` if any
    /// animated node lacks a matching compositor layer or requires full
    /// relayout (e.g. 3D transform animation or `preserve-3d`).
    pub fn apply_compositor_animations(
        &mut self,
        updates: &[(NodeId, slop_style::CompositorValues)],
    ) -> Option<PaintUpdateDamage> {
        if updates.is_empty() {
            return Some(PaintUpdateDamage::default());
        }
        let mut by_node: HashMap<NodeId, &slop_style::CompositorValues> = HashMap::with_capacity(updates.len());
        for (node, val) in updates {
            by_node.insert(*node, val);
        }
        // Pass 1 (read-only): verify every animated node has a compatible
        // compositor layer before mutating `self.items`.
        let mut found: HashMap<NodeId, bool> = HashMap::with_capacity(by_node.len());
        for item in &self.items {
            if let DisplayItem::PushLayer { transform: Some(tr), .. } | DisplayItem::PushTransform(tr) = item
                && let Some(node) = tr.node
                && let Some(&val) = by_node.get(&node)
            {
                if val.animates_transform && (tr.matrix3d.is_some() || tr.preserve_3d || tr.parent_persp.is_some()) {
                    return None;
                }
                if val.opacity.is_some() && tr.preserve_3d {
                    return None;
                }
                found.insert(node, true);
            }
        }
        if found.len() != by_node.len() {
            return None;
        }
        // Pass 2: patch `tr.opacity`, `tr.matrix`, `tr.translate` in place.
        let mut any_item_changed = false;
        let mut mutated_nodes: Vec<NodeId> = Vec::new();
        let mut new_locals: HashMap<NodeId, [f32; 16]> = HashMap::new();
        let mut tf_fallbacks: Vec<(NodeId, bool, [f32; 4], [f32; 4])> = Vec::new();
        let mut fixed_depth = 0u32;
        for item in &mut self.items {
            match item {
                DisplayItem::PushFixed => fixed_depth += 1,
                DisplayItem::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
                DisplayItem::PushLayer { transform: Some(tr), .. } | DisplayItem::PushTransform(tr) => {
                    if let Some(node) = tr.node
                        && let Some(&val) = by_node.get(&node)
                    {
                        if let Some(op) = val.opacity
                            && tr.opacity.is_none_or(|old| (old - op).abs() > 1e-4)
                        {
                            tr.opacity = Some(op);
                            any_item_changed = true;
                            if !mutated_nodes.contains(&node) {
                                mutated_nodes.push(node);
                            }
                        }
                        if val.animates_transform {
                            let new_m = val.matrix.unwrap_or([1.0, 0.0, 0.0, 1.0]);
                            let new_tl = val.translate.as_ref().map_or([0.0, 0.0], |(tx, ty)| {
                                [tx.resolve(tr.bounds[2]), ty.resolve(tr.bounds[3])]
                            });
                            if tr.matrix != new_m || tr.translate != new_tl {
                                let before = transform_rect(tr.bounds, transform_doc_matrix(tr));
                                tr.matrix = new_m;
                                tr.translate = new_tl;
                                let after_m = transform_doc_matrix(tr);
                                let after = transform_rect(tr.bounds, after_m);
                                any_item_changed = true;
                                new_locals.insert(node, after_m);
                                tf_fallbacks.push((node, fixed_depth > 0, before, after));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if new_locals.is_empty() {
            return Some(PaintUpdateDamage {
                mutated_nodes,
                transformed: None,
                any_item_changed,
            });
        }
        let mut cache = HashMap::new();
        let mut moved = Vec::new();
        let mut covered_owners: Vec<NodeId> = Vec::new();
        for (areas, fixed) in [
            (&mut self.boxes, false),
            (&mut self.links, false),
            (&mut self.fixed_boxes, true),
            (&mut self.fixed_links, true),
        ] {
            for area in areas {
                let Some(t) = &area.transform else { continue };
                let updated = t.updated(&new_locals, &mut cache);
                if Arc::ptr_eq(t, &updated) {
                    continue;
                }
                let mut cur = Some(updated.as_ref());
                while let Some(ht) = cur {
                    if let Some(o) = ht.owner
                        && new_locals.contains_key(&o)
                        && !covered_owners.contains(&o)
                    {
                        covered_owners.push(o);
                    }
                    cur = ht.parent.as_deref();
                }
                let before = area.transformed_border_box();
                area.transform = Some(updated);
                moved.push(TransformedRegion { node: area.node, fixed, before, after: area.transformed_border_box() });
            }
        }
        for (owner, fixed, before, after) in tf_fallbacks {
            if !covered_owners.contains(&owner) {
                moved.push(TransformedRegion { node: owner, fixed, before, after });
            }
        }
        Some(PaintUpdateDamage {
            mutated_nodes,
            transformed: Some(moved),
            any_item_changed,
        })
    }
}

pub(crate) fn radii_for(s: &ComputedStyle, w: f32, h: f32) -> [f32; 4] {
    radii(s, w, h)
}

/// Corner radii in px for a box `w` wide; percentages are of the width.
/// Painters shrink them to fit the final box.
fn radii(s: &ComputedStyle, w: f32, _h: f32) -> [f32; 4] {
    [0usize, 1, 2, 3].map(|i| s.border_radius[i].resolve(w).max(0.0))
}

/// Inner corner radii after insetting a rounded box by `[top, right, bottom, left]`
/// (CSS Backgrounds 3 §5.3).
pub(crate) fn inner_radii(r: [f32; 4], inset: [f32; 4]) -> [f32; 4] {
    [
        (r[0] - inset[0].max(inset[3])).max(0.0),
        (r[1] - inset[0].max(inset[1])).max(0.0),
        (r[2] - inset[2].max(inset[1])).max(0.0),
        (r[3] - inset[2].max(inset[3])).max(0.0),
    ]
}

pub fn rgb(c: Color) -> u32 {
    ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32
}

fn alpha(c: Color, opacity: f32) -> u8 {
    (c.a as f32 * opacity).round().clamp(0.0, 255.0) as u8
}

/// The viewport, in CSS pixels.
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub width: f32,
    pub height: f32,
}

/// Lay out a styled document for a viewport `viewport_width` CSS pixels wide.
pub fn layout(doc: &Document, styles: &StyleMap, fonts: &mut FontLibrary, viewport_width: f32) -> LayoutResult {
    layout_with(doc, styles, fonts, Viewport { width: viewport_width, height: 800.0 }, &Resources::default())
}

/// The three-part intrinsic sizing information of an image (CSS Images 3 §5.1):
/// optional natural width, optional natural height, and optional natural aspect
/// ratio (`width / height`). Raster images provide all three; vector images
/// (SVG) may provide any subset depending on their `width`, `height`, and
/// `viewBox` attributes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IntrinsicSize {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub ratio: Option<f32>,
}

impl IntrinsicSize {
    /// A raster or fully-sized image with fixed positive dimensions `(w, h)`.
    pub fn fixed(w: f32, h: f32) -> Self {
        if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
            Self { width: Some(w), height: Some(h), ratio: Some(w / h) }
        } else {
            Self::default()
        }
    }
}

/// What layout needs to know about loaded resources.
#[derive(Default)]
pub struct Resources {
    /// Natural sizes of decoded `<img>` images, by node.
    pub images: HashMap<NodeId, (f32, f32)>,
    /// Intrinsic sizing information of decoded background images (and images in
    /// generated content), by URL as written in the style.
    pub backgrounds: HashMap<String, IntrinsicSize>,
    /// The text field that has the keyboard: drawn with a focus ring and caret.
    pub focus: Option<NodeId>,
    /// How far the elements that scroll their own overflow are scrolled.
    /// The document's entry (`Document::ROOT`) is the viewport's: its `x`
    /// shifts the page's content left (see [`LayoutResult::scroll_x`]);
    /// the page's `y` is left to painters.
    pub scroll: HashMap<NodeId, ScrollOffset>,
}

/// Style with `fonts` measuring the `ch` unit (see [`slop_style::with_ch_measure`]).
pub fn with_font_units<R>(fonts: &mut FontLibrary, run: impl FnOnce() -> R) -> R {
    let mut measure = |family: &Arc<[String]>, bold: bool, italic: bool, size: f32| {
        let key = fonts.key(family, bold, italic);
        let face = fonts.get(key);
        let ch = face.advance('0', size);
        Some((ch, face.font().x_height(size).unwrap_or(0.0)))
    };
    slop_style::with_ch_measure(&mut measure, run)
}

/// Like [`layout`], with the viewport height (for percentage heights and
/// fixed positioning) and the sizes of the images that have loaded.
pub fn layout_with(doc: &Document, styles: &StyleMap, fonts: &mut FontLibrary, viewport: Viewport, resources: &Resources) -> LayoutResult {
    let dbg_time = std::env::var_os("SLOP_DEBUG_LAYOUT_TIME").is_some();
    let t0 = dbg_time.then(std::time::Instant::now);
    let first = layout_once(doc, styles, fonts, viewport, resources);
    let has_anchor = anchor::any(doc, styles);
    if !has_anchor {
        slop_style::anchor::clear_applied_fallbacks();
        return first;
    }
    let res = anchor::resolve(doc, styles, fonts, viewport, resources, first, layout_once);
    if let Some(t0) = t0 {
        eprintln!("[layout-time] layout_with(+anchor) total={:.2}ms", t0.elapsed().as_secs_f64() * 1000.0);
    }
    res
}

/// One layout of the document, with the styles as they are.
fn layout_once(doc: &Document, styles: &StyleMap, fonts: &mut FontLibrary, viewport: Viewport, resources: &Resources) -> LayoutResult {
    let dbg_time = std::env::var_os("SLOP_DEBUG_LAYOUT_TIME").is_some();
    let t0 = dbg_time.then(std::time::Instant::now);
    let builder = Builder::new(doc, styles, &resources.images, &resources.backgrounds, resources.focus);
    let mut root = builder.build_root((viewport.width, viewport.height));
    let t_build = t0.map(|t| t.elapsed().as_secs_f64() * 1000.0);
    let overlays = builder.take_overlays();
    let foreign_objects = builder.take_foreign_objects();
    let root_node = root.as_ref().and_then(|r| r.node);

    // The root's background paints the whole canvas; if it has none, the body's does.
    let mut background = Color::WHITE;
    let mut propagated = None;
    if let Some(root) = &root {
        if root.style.background_color.is_visible() || !root.style.background.is_empty() {
            background = root.style.background_color;
            propagated = root.node;
        } else if !root.style.contained_any {
            if let Content::Blocks(children) = &root.content {
                if let Some(body) = children.iter().find(|b| b.node.is_some_and(|n| doc.element(n).is_some_and(|e| e.is_html("body")))) {
                    if !body.style.contained_any && (body.style.background_color.is_visible() || !body.style.background.is_empty()) {
                        background = body.style.background_color;
                        propagated = body.node;
                    }
                }
            }
        }
    }

    // The body's `overflow` goes to the viewport when the root's is
    // `visible` (CSS Overflow 3 §3.3): the body itself is then not clipped
    // and does not start a formatting context. What it would have hidden
    // does not make the page taller.
    let mut overflow_to_viewport = false;
    if let Some(r) = root.as_mut().filter(|r| !r.style.overflow_hidden && !r.style.contained_any) {
        if let Content::Blocks(children) = &mut r.content {
            if let Some(body) = children.iter_mut().find(|b| b.node.is_some_and(|n| doc.element(n).is_some_and(|e| e.is_html("body")))) {
                if body.style.overflow_hidden && !body.style.contained_any {
                    overflow_to_viewport = !body.style.overflow_scroll;
                    let mut st = (*body.style).clone();
                    st.overflow_hidden = false;
                    st.overflow_scroll = false;
                    body.style = std::rc::Rc::new(st);
                }
            }
        }
    }

    // Vertical writing modes: boxes in their own terms (see `orient`), in
    // the viewport's writing mode, which is the body's (CSS Writing Modes
    // 3, section 8).
    if let Some(r) = root.as_mut() {
        let stops_prop = |s: &slop_style::ComputedStyle| {
            s.contained_any || s.contain_layout || s.contain_style || s.contain_paint || s.contain_size > 0
        };
        // Propagate `writing-mode` from the first HTML `<body>` child of an
        // HTML `<html>` root, unless either has containment or `<body>` has
        // `display: none` (CSS Writing Modes 3 §8, CSS Contain 2 §3).
        let is_html_root = r.node.is_some_and(|n| doc.element(n).is_some_and(|e| e.is_html("html")));
        let body_style = if is_html_root {
            r.node.and_then(|rn| {
                doc.children(rn)
                    .iter()
                    .copied()
                    .find(|&c| doc.element(c).is_some_and(|e| e.is_html("body")))
                    .and_then(|b| styles.get(b).and_then(|s| s.as_ref()))
            })
        } else {
            None
        };
        let prop_body = match body_style {
            Some(bs) if bs.display != slop_style::Display::None && !stops_prop(bs) && !stops_prop(&r.style) => Some(bs),
            _ => None,
        };
        let principal = prop_body.map_or(r.style.writing_mode, |bs| bs.writing_mode);
        let principal_dir = prop_body.map_or(r.style.direction, |bs| bs.direction);
        if r.style.writing_mode != principal || r.style.direction != principal_dir {
            let old_root_style = r.style.clone();
            let mut s = (*r.style).clone();
            s.writing_mode = principal;
            s.direction = principal_dir;
            let new_root_style = std::rc::Rc::new(s);
            r.style = new_root_style.clone();
            let root_node = r.node;
            let is_root_pseudo = |st: &std::rc::Rc<slop_style::ComputedStyle>| {
                root_node.is_some_and(|rn| {
                    styles.before.get(&rn).is_some_and(|p| std::rc::Rc::ptr_eq(&p.style, st))
                        || styles.after.get(&rn).is_some_and(|p| std::rc::Rc::ptr_eq(&p.style, st))
                })
            };
            let update_inline = |items: &mut [boxes::Item]| {
                for it in items.iter_mut() {
                    if let boxes::Item::Text { style, .. } = it {
                        if std::rc::Rc::ptr_eq(style, &old_root_style) {
                            *style = new_root_style.clone();
                        }
                    }
                }
            };
            match &mut r.content {
                boxes::Content::Inline(items) => update_inline(items),
                boxes::Content::Blocks(children) => {
                    for c in children.iter_mut() {
                        if c.node.is_none() && !is_root_pseudo(&c.style) {
                            let mut cs = (*c.style).clone();
                            cs.writing_mode = principal;
                            cs.direction = principal_dir;
                            c.style = std::rc::Rc::new(cs);
                            if let boxes::Content::Inline(items) = &mut c.content {
                                update_inline(items);
                            }
                        }
                    }
                }
            }
        }
        if principal != orient::HORIZONTAL || orient::any_vertical(r) {
            orient::orient(r, principal);
            if principal != orient::HORIZONTAL {
                orient::wrap_for_viewport(r, principal);
            }
        }
    }

    let debug = std::env::var_os("SLOP_DEBUG_LAYOUT").is_some().then_some(doc);
    // Single pass over the DOM to collect tree order and special HTML element sets.
    let mut buttons: FastSet<NodeId> = FastSet::default();
    let mut fieldsets: FastSet<NodeId> = FastSet::default();
    let mut legends: FastSet<NodeId> = FastSet::default();
    let mut tree_order = vec![0u32; doc.nodes.len()];
    for (i, n) in doc.descendants(Document::ROOT).enumerate() {
        tree_order[n] = i as u32 + 1;
        if let Some(e) = doc.element(n) {
            if e.namespace == slop_html::Namespace::Html {
                match e.name.as_str() {
                    "button" => {
                        buttons.insert(n);
                    }
                    "fieldset" => {
                        fieldsets.insert(n);
                    }
                    "legend" => {
                        legends.insert(n);
                    }
                    _ => {}
                }
            }
        }
    }
    let text_cache = measure::TextCache::take_for(fonts);
    let mut engine = Engine {
        fonts,
        items: Vec::new(),
        links: Vec::new(),
        boxes: Vec::new(),
        propagated,
        root: root_node,
        doc,
        styles,
        debug,
        buttons,
        fieldsets,
        legends,
        depth: 0,
        floats: Vec::new(),
        positioned: Vec::new(),
        motion_cb_stack: vec![motion::MotionCb::from_rect([0.0, 0.0, viewport.width, viewport.height])],
        fixed: Vec::new(),
        layer: 0,
        order: 0,
        clamp: None,
        trim_start: false,
        trim_end: false,
        line_justified: false,
        inline_ch: None,
        inline_ch_forced: false,
        inline_quirks_ch: None,
        abs_forced_h: None,
        flex_content_h: None,
        flex_order_paint: None,
        ignore_own_width: false,
        quirks: doc.quirks_mode,
        viewport,
        intrinsic_cache: slop_style::values::FastMap::default(),
        intrinsic_cache_ctx: slop_style::values::FastMap::default(),
        measuring: 0,
        measure_cache: slop_style::values::FastMap::default(),
        orthogonal_width: 0.0,
        scroller_heights: Vec::new(),
        central: 0.0,
        grid_lines: None,
        last_tree_order: 0,
        inline_pending: Vec::new(),
        inline_rects: slop_style::values::FastMap::default(),
        text: text_cache,
        backgrounds: &resources.backgrounds,
        overlays: &overlays,
        foreign_objects: &foreign_objects,
        scroll: &resources.scroll,
        scrollers: HashMap::new(),
        baked_scroll: HashMap::new(),
        inner_stickies: HashMap::new(),
        overflow_y: HashMap::new(),
        overflow_x: HashMap::new(),
        ellipsis_right: 0.0,
        grid_tracks: HashMap::new(),
        grid_areas: HashMap::new(),
        adjusted_styles: HashMap::new(),
        subgrids: slop_style::values::FastMap::default(),
        subgrid_heights: slop_style::values::FastMap::default(),
        last_grid_tracks: None,
        stack: Default::default(),
        stack_tail_auto: false,
        tree_order,
        stickies: Vec::new(),
        sticky_areas: Vec::new(),
        stuck_states: HashMap::new(),
        scrollports: Vec::new(),
        fixed_containing: Vec::new(),
        current_block_node: None,
        parent_perspective: None,
        parent_preserve_3d: false,
        parent_preserve_3d_bf_hidden: false,
        flatten_abs_in_3d: false,
        multicol_col_h: None,
        multicol_collecting: false,
        multicol_forced_breaks: Vec::new(),
        multicol_avoid: Vec::new(),
        multicol_monolithic: Vec::new(),
        multicol_lines: Vec::new(),
        multicol_clones: Vec::new(),
        multicol_table_repeats: Vec::new(),
        multicol_oof_ranges: Vec::new(),
        multicol_rel_offsets: Vec::new(),
    };
    let mut height = 0.0;
    // The root clips sideways: `overflow-x: hidden` or `clip` on it (the
    // body's own clip does that for the body) (CSS Overflow 3 §3.3).
    let root_clips_x = root.as_ref().is_some_and(|r| r.style.overflow_hidden && !r.style.overflow_scroll_x);
    if let Some(root) = &root {
        let mt = margin(&root.style.margin[0], viewport.width);
        let mb = margin(&root.style.margin[2], viewport.width);
        let place = block::Place { x: 0.0, y: mt, cw: viewport.width, ch: Some(viewport.height), ..block::Place::default() };
        let r = engine.layout_block(root, place);
        height = mt + r.height + mb;
    }
    let t_block = t0.map(|t| t.elapsed().as_secs_f64() * 1000.0);

    // Fixed boxes are laid out against the viewport, into their own list.
    let mut page_items = std::mem::take(&mut engine.items);
    let mut page_links = std::mem::take(&mut engine.links);
    let page_sticky_areas = std::mem::take(&mut engine.sticky_areas);
    engine.stickies.clear();
    let page_boxes = engine.boxes.len();
    let viewport_box = block::Rect { x: 0.0, y: 0.0, w: viewport.width, h: viewport.height };
    engine.positioned.push(Vec::new());
    // Fixed boxes inside fixed boxes are deferred again while the outer ones
    // are laid out; keep going until none are left. Each round goes deeper
    // into the (finite) tree, so this ends.
    // Each fixed box is laid out with the stacking contexts it was met in
    // (for hit testing), and its layer goes where it was met in the list:
    // it is painted in its ancestors' contexts, among the page's layers.
    let mut layers: Vec<(u32, std::ops::Range<usize>)> = Vec::new();
    let root_stack = (engine.stack.clone(), engine.stack_tail_auto);
    while !engine.fixed.is_empty() {
        let mut pending = std::mem::take(&mut engine.fixed);
        pending.sort_by_key(|p| p.b.style.z_index.unwrap_or(0));
        for p in pending {
            (engine.stack, engine.stack_tail_auto) = (p.stack.clone(), p.stack_tail_auto);
            let (id, start) = (p.order, engine.items.len());
            engine.layout_pending(vec![p], viewport_box, true, None);
            layers.push((id, start..engine.items.len()));
        }
    }
    (engine.stack, engine.stack_tail_auto) = root_stack;
    engine.positioned.pop();
    let mut fixed_items = std::mem::take(&mut engine.items);
    let mut fixed_boxes = engine.boxes.split_off(page_boxes);
    let mut fixed_links = std::mem::take(&mut engine.links);
    // Sticky boxes inside `position: fixed` (without an intermediate scroll
    // container) stick to the fixed viewport `[0, 0, vp_w, vp_h]` and do not
    // move with page scroll.
    let fixed_stickies = std::mem::take(&mut engine.sticky_areas);
    for rec in fixed_stickies.into_iter().rev() {
        if let Some(&DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl }) = fixed_items.get(rec.push_idx) {
            let (dx, dy) = sticky_offset(box_rect, cb_rect, top, bottom, left, right, rtl, 0.0, 0.0, viewport.width, viewport.height);
            if let Some(sn) = rec.node {
                let edges = sticky_stuck_edges(dx, dy, top, bottom, left, right);
                if edges != 0 {
                    *engine.stuck_states.entry(sn).or_insert(0) |= edges;
                }
            }
            if dx != 0.0 || dy != 0.0 {
                for item in &mut fixed_items[rec.item_start..rec.pop_idx] {
                    item.translate(dx, dy);
                }
                for l in &mut fixed_links[rec.links.clone()] {
                    l.x += dx;
                    l.y += dy;
                }
                let b_start = rec.boxes.start.saturating_sub(page_boxes).min(fixed_boxes.len());
                let b_end = rec.boxes.end.saturating_sub(page_boxes).min(fixed_boxes.len());
                for b in &mut fixed_boxes[b_start..b_end] {
                    b.x += dx;
                    b.y += dy;
                }
            }
            fixed_items[rec.push_idx] = DisplayItem::PushSticky {
                box_rect: [0.0; 4],
                cb_rect: [0.0; 4],
                top: None,
                bottom: None,
                left: None,
                right: None,
                rtl: false,
            };
        }
    }
    engine.sticky_areas = page_sticky_areas;
    clip_areas(&fixed_items, fixed_links.iter_mut().chain(&mut fixed_boxes));
    let mut fixed_layers: Vec<(u32, Vec<DisplayItem>)> = layers.into_iter().rev().map(|(id, range)| (id, fixed_items.split_off(range.start))).collect();
    fixed_layers.reverse();
    let width = if root_clips_x { viewport.width } else { right_extent(&page_items, engine.boxes.iter().chain(&page_links), 0).max(viewport.width).min(viewport.width + 100_000.0) };
    // Scrolled sideways: the page's content moves left (fixed content,
    // laid out against the viewport, stays).
    let scroll_x = resources.scroll.get(&Document::ROOT).map_or(0.0, |s| s.x.clamp(0.0, width - viewport.width));
    if scroll_x > 0.0 {
        for item in &mut page_items {
            item.translate(-scroll_x, 0.0);
        }
        for a in page_links.iter_mut().chain(&mut engine.boxes) {
            a.x -= scroll_x;
        }
    }
    // Root-viewport horizontal sticky (`left`/`right`): since root `scroll_x`
    // is baked into `page_items`, resolve the horizontal axis here in
    // outer-to-inner order and clear `left`/`right` on `PushSticky`.
    let mut horiz_sticky_meta: Vec<Option<(f32, f32, Option<f32>, Option<f32>, f32)>> = vec![None; engine.sticky_areas.len()];
    for (idx, rec) in engine.sticky_areas.iter().enumerate().rev() {
        if let Some(&DisplayItem::PushSticky { box_rect, cb_rect, left, right, rtl, .. }) = page_items.get(rec.push_idx) {
            if left.is_some() || right.is_some() {
                let (dx, _) = sticky_offset(box_rect, cb_rect, None, None, left, right, rtl, 0.0, 0.0, viewport.width, viewport.height);
                horiz_sticky_meta[idx] = Some((box_rect[0] + scroll_x, cb_rect[0] + scroll_x, left, right, dx));
                if let Some(sn) = rec.node {
                    let edges = sticky_stuck_edges(dx, 0.0, None, None, left, right);
                    if edges != 0 {
                        *engine.stuck_states.entry(sn).or_insert(0) |= edges;
                    }
                }
                if dx != 0.0 {
                    for item in &mut page_items[rec.item_start..rec.pop_idx] {
                        item.translate(dx, 0.0);
                    }
                    for a in page_links[rec.links.clone()].iter_mut().chain(&mut engine.boxes[rec.boxes.clone()]) {
                        a.x += dx;
                    }
                }
                if let Some(DisplayItem::PushSticky { left: l, right: r, .. }) = page_items.get_mut(rec.push_idx) {
                    *l = None;
                    *r = None;
                }
            }
        }
    }
    clip_areas(&page_items, page_links.iter_mut().chain(&mut engine.boxes));

    let root_scroll_y = resources.scroll.get(&Document::ROOT).map_or(0.0, |s| s.y);
    let sticky = std::mem::take(&mut engine.sticky_areas)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, rec)| {
            let hmeta = horiz_sticky_meta[idx];
            match page_items.get(rec.push_idx) {
                Some(&DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl })
                    if top.is_some() || bottom.is_some() || left.is_some() || right.is_some() || hmeta.is_some() =>
                {
                    if let Some(sn) = rec.node
                        && (top.is_some() || bottom.is_some() || left.is_some() || right.is_some())
                    {
                        let (dx, dy) = sticky_offset(box_rect, cb_rect, top, bottom, left, right, rtl, 0.0, root_scroll_y, viewport.width, viewport.height);
                        let edges = sticky_stuck_edges(dx, dy, top, bottom, left, right);
                        if edges != 0 {
                            *engine.stuck_states.entry(sn).or_insert(0) |= edges;
                        }
                    }
                    let (orig_box_x, orig_cb_x, orig_left, orig_right, baked_dx) =
                        hmeta.unwrap_or((box_rect[0] + scroll_x, cb_rect[0] + scroll_x, left, right, 0.0));
                    Some(StickyArea {
                        box_rect,
                        cb_rect,
                        top,
                        bottom,
                        left,
                        right,
                        rtl,
                        viewport: [viewport.width, viewport.height],
                        links: rec.links,
                        boxes: rec.boxes,
                        orig_box_x,
                        orig_cb_x,
                        orig_left,
                        orig_right,
                        baked_dx,
                    })
                }
                _ => None,
            }
        })
        .collect();
    let mut page_items = place_fixed(page_items, &mut fixed_layers);
    // (A box whose place was lost goes on top, as fixed content mostly is.)
    for (_, layer) in std::mem::take(&mut fixed_layers) {
        page_items.extend(layer);
    }
    let mut items = resolve_layers(page_items);
    if let (Some(t0), Some(tb), Some(tl)) = (t0, t_build, t_block) {
        let tot = t0.elapsed().as_secs_f64() * 1000.0;
        if tot >= 5.0 {
            eprintln!("[layout-time] nodes={} build={:.2}ms block={:.2}ms post={:.2}ms total={:.2}ms items={}", doc.nodes.len(), tb, tl - tb, tot - tl, tot, items.len());
        }
    }
    let extent = |items: &[DisplayItem]| {
        // (Not fixed content: it does not scroll; clip containers clamp their descendants' vertical extent.)
        let mut fixed = 0;
        let mut clip_stack: Vec<(f32, f32)> = Vec::new();
        let mut clip_top = f32::NEG_INFINITY;
        let mut clip_bottom = f32::INFINITY;
        let mut max_y = 0.0f32;
        for i in items {
            match i {
                DisplayItem::PushFixed => {
                    fixed += 1;
                }
                DisplayItem::PopFixed => {
                    fixed -= 1;
                }
                DisplayItem::PushClip { y, w, h, .. } => {
                    clip_stack.push((clip_top, clip_bottom));
                    if *w <= 0.0 || *h <= 0.0 {
                        clip_top = 0.0;
                        clip_bottom = 0.0;
                    } else {
                        clip_top = clip_top.max(*y);
                        clip_bottom = clip_bottom.min(*y + *h);
                    }
                }
                DisplayItem::PopClip => {
                    if let Some((ct, cb)) = clip_stack.pop() {
                        clip_top = ct;
                        clip_bottom = cb;
                    }
                }
                _ if fixed > 0 || clip_bottom <= clip_top => {}
                DisplayItem::Rect { y, h, .. }
                | DisplayItem::RoundRect { y, h, .. }
                | DisplayItem::Border { y, h, .. }
                | DisplayItem::GapRule { y, h, .. }
                | DisplayItem::Image { y, h, .. }
                | DisplayItem::Svg { y, h, .. } => {
                    if *y < clip_bottom {
                        max_y = max_y.max((*y + *h).min(clip_bottom));
                    }
                }
                DisplayItem::Backgrounds { paint, .. } => {
                    if paint[1] < clip_bottom {
                        max_y = max_y.max((paint[1] + paint[3]).min(clip_bottom));
                    }
                }
                DisplayItem::BorderImage(bi) => {
                    if bi.y < clip_bottom {
                        max_y = max_y.max((bi.y + bi.h).min(clip_bottom));
                    }
                }
                DisplayItem::Text { baseline, size, .. } => {
                    let top = *baseline - *size;
                    if top < clip_bottom {
                        max_y = max_y.max((*baseline + *size * 0.3).min(clip_bottom));
                    }
                }
                _ => {}
            }
        }
        max_y
    };
    // Content that overflows the root (absolutely positioned boxes, floats
    // escaping a zero-height body, or transparent virtual-scroll spacers) must
    // still be reachable by scrolling.
    let boxes_extent = engine.boxes.iter().filter(|b| b.w > 0.0 && b.h > 0.0).fold(0.0f32, |m, b| m.max(b.y + b.h));
    let height = if overflow_to_viewport { height } else { height.max(extent(&items).max(boxes_extent).min(height + 100_000.0)) };
    // A propagated background with images but no colour leaves the canvas white.
    // CSS Compositing & Blending 1 §2.1: when the root element has no opaque
    // background, the root element group has a transparent backdrop rather than
    // blending against the white viewport canvas.
    let transparent = background.a < 255;
    if !background.is_visible() && has_blended_descendant(&items) {
        items.insert(0, DisplayItem::PushTransform(Box::new(isolating_transform([0.0, 0.0, width, height], slop_style::BlendMode::Normal))));
        items.push(DisplayItem::PopTransform);
    }
    let background = if background.is_visible() { background } else { Color::WHITE };
    compute_scroll_states(
        doc,
        styles,
        root_node,
        overflow_to_viewport,
        viewport,
        width,
        height,
        scroll_x,
        &resources.scroll,
        &engine.scrollers,
        &engine.baked_scroll,
        &engine.stuck_states,
        &engine.boxes,
    );
    engine.text.release();
    LayoutResult { items, links: page_links, boxes: engine.boxes, fixed_links, fixed_boxes, height, background, transparent, styles: None, sticky, scrollers: engine.scrollers, baked_scroll: engine.baked_scroll, inner_stickies: engine.inner_stickies, overflow_y: engine.overflow_y, overflow_x: engine.overflow_x, width, scroll_x, grid_tracks: engine.grid_tracks, grid_areas: engine.grid_areas, anchored: engine.adjusted_styles, revision: next_layout_revision() }
}

/// Physical scrollable edge bitflags (`slop_style::container::EDGE_*`) for a
/// scroll container given its current and maximum scroll offsets and writing direction.
fn scrollable_edges(can_x: bool, can_y: bool, cur: ScrollOffset, max: ScrollOffset, wm: u8, rtl: bool) -> u8 {
    use slop_style::container::{EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP};
    let mut mask = 0u8;
    if can_x && max.x > 0.5 {
        let origin_right = (wm == 0 && rtl) || matches!(wm, 1 | 4);
        let cx = cur.x.clamp(0.0, max.x);
        if origin_right {
            if cx < max.x - 0.5 {
                mask |= EDGE_LEFT;
            }
            if cx > 0.5 {
                mask |= EDGE_RIGHT;
            }
        } else {
            if cx < max.x - 0.5 {
                mask |= EDGE_RIGHT;
            }
            if cx > 0.5 {
                mask |= EDGE_LEFT;
            }
        }
    }
    if can_y && max.y > 0.5 {
        let origin_bottom = match wm {
            0 => false,
            3 => !rtl,
            _ => rtl,
        };
        let cy = cur.y.clamp(0.0, max.y);
        if origin_bottom {
            if cy < max.y - 0.5 {
                mask |= EDGE_TOP;
            }
            if cy > 0.5 {
                mask |= EDGE_BOTTOM;
            }
        } else {
            if cy < max.y - 0.5 {
                mask |= EDGE_BOTTOM;
            }
            if cy > 0.5 {
                mask |= EDGE_TOP;
            }
        }
    }
    mask
}

/// Compute and publish `ScrollState` for every `container-type: scroll-state`
/// element in `doc` so `@container scroll-state(...)` queries can read it.
#[allow(clippy::too_many_arguments)]
fn compute_scroll_states(
    doc: &Document,
    styles: &StyleMap,
    root_node: Option<NodeId>,
    overflow_to_viewport: bool,
    viewport: Viewport,
    page_width: f32,
    page_height: f32,
    page_scroll_x: f32,
    scroll: &HashMap<NodeId, ScrollOffset>,
    scrollers: &HashMap<NodeId, ScrollOffset>,
    baked_scroll: &HashMap<NodeId, ScrollOffset>,
    stuck_states: &HashMap<NodeId, u8>,
    boxes: &[LinkArea],
) {
    let any_scroll_state = styles
        .iter()
        .flatten()
        .any(|s| (s.container_type & 0x4) != 0);
    if !any_scroll_state {
        slop_style::container::clear_scroll_states();
        return;
    }

    let mut out: HashMap<NodeId, slop_style::container::ScrollState> = HashMap::new();
    let root_max = ScrollOffset::new((page_width - viewport.width).max(0.0), (page_height - viewport.height).max(0.0));
    let root_cur = scroll.get(&Document::ROOT).copied().unwrap_or_default();

    for (node, style_opt) in styles.iter().enumerate() {
        let Some(s) = style_opt.as_deref() else { continue };
        if (s.container_type & 0x4) == 0 {
            continue;
        }
        let scrollable = if root_node == Some(node) {
            let can_x = !s.overflow_hidden || s.overflow_scroll_x;
            let can_y = !overflow_to_viewport && (!s.overflow_hidden || s.overflow_scroll);
            scrollable_edges(can_x, can_y, root_cur, root_max, s.writing_mode, s.direction.is_rtl())
        } else if let Some(&max) = scrollers.get(&node) {
            let cur = scroll.get(&node).copied().unwrap_or_default();
            scrollable_edges(s.overflow_scroll_x, s.overflow_scroll, cur, max, s.writing_mode, s.direction.is_rtl())
        } else {
            0
        };
        let stuck = stuck_states.get(&node).copied().unwrap_or(0);
        let mut snapped = 0u8;
        if s.snap.align != [slop_style::SnapAlign::None, slop_style::SnapAlign::None] {
            // Find nearest ancestor scroll container (or root viewport).
            let mut sc_node = root_node;
            let mut p = doc.parent(node);
            while let Some(anc) = p {
                if Some(anc) == root_node {
                    sc_node = root_node;
                    break;
                }
                if let Some(ps) = styles.get(anc).and_then(Option::as_deref) {
                    if ps.overflow_scroll_container {
                        sc_node = Some(anc);
                        break;
                    }
                }
                p = doc.parent(anc);
            }
            if let Some(sc) = sc_node {
                if let Some(sc_style) = styles.get(sc).and_then(Option::as_deref) {
                    if sc_style.snap.axes != 0 {
                        if let Some(b) = boxes.iter().find(|b| b.node == node) {
                            let align_xy = s.snap.align_xy_for(sc_style.writing_mode, sc_style.direction.is_rtl());
                            let is_root_sc = Some(sc) == root_node;
                            let geom = if is_root_sc {
                                Some((b.x + page_scroll_x, b.y, viewport.width, viewport.height, root_cur, root_max))
                            } else {
                                boxes.iter().find(|sb| sb.node == sc).map(|sb| {
                                    let bw = sc_style.border_width;
                                    let sp_x = sb.x + bw[3];
                                    let sp_y = sb.y + bw[0];
                                    let sp_w = (sb.w - bw[1] - bw[3]).max(0.0);
                                    let sp_h = (sb.h - bw[0] - bw[2]).max(0.0);
                                    let cur = baked_scroll.get(&sc).copied().unwrap_or_default();
                                    let max = scrollers.get(&sc).copied().unwrap_or_default();
                                    ((b.x + cur.x) - sp_x, (b.y + cur.y) - sp_y, sp_w, sp_h, cur, max)
                                })
                            };
                            if let Some((el_x, el_y, sp_w, sp_h, cur, max)) = geom {
                                let [mt, mr, mb, ml] = s.snap.margin;
                                let pt = sc_style.snap.padding[0].as_ref().map_or(0.0, |l| l.resolve(sp_h));
                                let pr = sc_style.snap.padding[1].as_ref().map_or(0.0, |l| l.resolve(sp_w));
                                let pb = sc_style.snap.padding[2].as_ref().map_or(0.0, |l| l.resolve(sp_h));
                                let pl = sc_style.snap.padding[3].as_ref().map_or(0.0, |l| l.resolve(sp_w));
                                if (sc_style.snap.axes & 1) != 0 && align_xy[0] != slop_style::SnapAlign::None {
                                    let a0 = el_x - ml;
                                    let a1 = el_x + b.w + mr;
                                    let p0 = pl;
                                    let p1 = sp_w - pr;
                                    let target = match align_xy[0] {
                                        slop_style::SnapAlign::Start => a0 - p0,
                                        slop_style::SnapAlign::End => a1 - p1,
                                        slop_style::SnapAlign::Center => (a0 + a1) * 0.5 - (p0 + p1) * 0.5,
                                        slop_style::SnapAlign::None => cur.x,
                                    }
                                    .clamp(0.0, max.x);
                                    if (cur.x - target).abs() <= 1.5 {
                                        snapped |= slop_style::container::SNAP_X;
                                    }
                                }
                                if (sc_style.snap.axes & 2) != 0 && align_xy[1] != slop_style::SnapAlign::None {
                                    let a0 = el_y - mt;
                                    let a1 = el_y + b.h + mb;
                                    let p0 = pt;
                                    let p1 = sp_h - pb;
                                    let target = match align_xy[1] {
                                        slop_style::SnapAlign::Start => a0 - p0,
                                        slop_style::SnapAlign::End => a1 - p1,
                                        slop_style::SnapAlign::Center => (a0 + a1) * 0.5 - (p0 + p1) * 0.5,
                                        slop_style::SnapAlign::None => cur.y,
                                    }
                                    .clamp(0.0, max.y);
                                    if (cur.y - target).abs() <= 1.5 {
                                        snapped |= slop_style::container::SNAP_Y;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out.insert(
            node,
            slop_style::container::ScrollState {
                scrollable,
                stuck,
                snapped,
                scrolled: 0,
            },
        );
    }
    slop_style::container::set_scroll_states(out);
}

/// Cut hit-testing areas to the clips that are open where they were
/// registered in `items` (the display list before [`resolve_layers`]), so
/// what `overflow: hidden` or `clip-path` hides cannot be clicked. An area
/// cut away entirely is left empty, keeping indices (sticky ranges) valid.
/// Absolutely positioned layers escape clips of boxes that are not
/// positioned, as when painting. Inside transformed and sticky boxes the
/// clips outside are not applied, since those move what they contain.
fn clip_areas<'a>(items: &[DisplayItem], areas: impl Iterator<Item = &'a mut LinkArea>) {
    if !items.iter().any(|i| {
        matches!(
            i,
            DisplayItem::PushClip { .. } | DisplayItem::PushLayer { .. } | DisplayItem::PushSticky { .. } | DisplayItem::PushTransform(_)
        )
    }) {
        for a in areas {
            a.unclipped = [a.x, a.y, a.w, a.h];
            a.transform = None;
            a.clips = None;
        }
        return;
    }
    type Clip = Option<[f32; 4]>;
    fn cut(a: Clip, x: f32, y: f32, w: f32, h: f32) -> Clip {
        Some(match a {
            None => [x, y, x + w, y + h],
            Some(c) => [c[0].max(x), c[1].max(y), c[2].min(x + w), c[3].min(y + h)],
        })
    }
    // Sparse change-point segments: state `(cur.0, cur_x, cached_shapes)` only
    // changes at bracket items (`Push*`/`Pop*`), so large tables/feeds with
    // tens of thousands of items allocate only O(#brackets) segments instead of
    // three `items.len() + 1` vectors with per-item `Arc` clones.
    type XformState = Option<Arc<HitTransform>>;
    type ShapeClips = Option<Arc<Vec<HitClip>>>;
    let mut segs: Vec<(usize, Clip, XformState, ShapeClips)> = Vec::with_capacity(64);
    segs.push((0, None, None, None));
    let mut stack: Vec<(Clip, Clip)> = Vec::new();
    let mut xstack: Vec<XformState> = Vec::new();
    let mut shape_stack: Vec<Option<(Vec<HitClip>, Vec<HitClip>)>> = Vec::new();
    let mut cur: (Clip, Clip) = (None, None);
    let mut cur_x: XformState = None;
    let mut cur_shapes: (Vec<HitClip>, Vec<HitClip>) = (Vec::new(), Vec::new());
    let mut cached_shapes: ShapeClips = None;
    let mut shapes_dirty = false;
    let push_shapes = |ss: &mut Vec<Option<(Vec<HitClip>, Vec<HitClip>)>>, cs: &(Vec<HitClip>, Vec<HitClip>)| {
        if cs.0.is_empty() && cs.1.is_empty() {
            ss.push(None);
        } else {
            ss.push(Some(cs.clone()));
        }
    };
    for (i, item) in items.iter().enumerate() {
        let changed = match item {
            DisplayItem::PushClip { x, y, w, h, radii, corner_shape, positioned } => {
                stack.push(cur);
                xstack.push(cur_x.clone());
                push_shapes(&mut shape_stack, &cur_shapes);
                cur = (cut(cur.0, *x, *y, *w, *h), if *positioned { cut(cur.1, *x, *y, *w, *h) } else { cur.1 });
                if radii[0] < 0.0 || radii.iter().any(|&r| r > 0.0) {
                    let hc = HitClip::RoundedRect {
                        x: *x,
                        y: *y,
                        w: *w,
                        h: *h,
                        radii: *radii,
                        corner_shape: *corner_shape,
                        transform: cur_x.clone(),
                    };
                    cur_shapes.0.push(hc.clone());
                    if *positioned {
                        cur_shapes.1.push(hc);
                    }
                    shapes_dirty = true;
                }
                true
            }
            DisplayItem::PushLayer { transform, escapes, .. } => {
                stack.push(cur);
                xstack.push(cur_x.clone());
                push_shapes(&mut shape_stack, &cur_shapes);
                let inner = if transform.is_some() { None } else if *escapes { cur.1 } else { cur.0 };
                cur = (inner, inner);
                let mut base_shapes = if *escapes {
                    if cur_shapes.1.is_empty() { Vec::new() } else { cur_shapes.1.clone() }
                } else if cur_shapes.0.is_empty() {
                    Vec::new()
                } else {
                    cur_shapes.0.clone()
                };
                if let Some(t) = transform {
                    // Only CSS transforms (`owner.is_some()`) belong in hit/geometry
                    // transforms; writing-mode orthogonal turns (`owner: None`) already
                    // transformed `LinkArea` coordinates in-place in `orient.rs`.
                    if t.owner.is_some() {
                        cur_x = Some(HitTransform::push(cur_x, t));
                    }
                    if let Some((even_odd, pts)) = t.clip_polygon.as_deref() {
                        base_shapes.push(HitClip::Polygon {
                            even_odd: *even_odd,
                            points: pts.iter().map(|&[px, py]| [t.bounds[0] + px, t.bounds[1] + py]).collect(),
                            transform: cur_x.clone(),
                        });
                    }
                }
                let had_shapes = !cur_shapes.0.is_empty() || !cur_shapes.1.is_empty();
                let has_new_shapes = !base_shapes.is_empty();
                cur_shapes = if has_new_shapes {
                    (base_shapes.clone(), base_shapes)
                } else {
                    (Vec::new(), Vec::new())
                };
                if had_shapes || has_new_shapes {
                    shapes_dirty = true;
                }
                true
            }
            DisplayItem::PushSticky { .. } => {
                stack.push(cur);
                xstack.push(cur_x.clone());
                push_shapes(&mut shape_stack, &cur_shapes);
                cur = (None, None);
                true
            }
            DisplayItem::PushTransform(t) => {
                stack.push(cur);
                xstack.push(cur_x.clone());
                push_shapes(&mut shape_stack, &cur_shapes);
                cur = (None, None);
                if t.owner.is_some() {
                    cur_x = Some(HitTransform::push(cur_x, t));
                }
                if let Some((even_odd, pts)) = t.clip_polygon.as_deref() {
                    let hc = HitClip::Polygon {
                        even_odd: *even_odd,
                        points: pts.iter().map(|&[px, py]| [t.bounds[0] + px, t.bounds[1] + py]).collect(),
                        transform: cur_x.clone(),
                    };
                    cur_shapes.0.push(hc.clone());
                    cur_shapes.1.push(hc);
                    shapes_dirty = true;
                }
                true
            }
            DisplayItem::PopClip | DisplayItem::PopLayer | DisplayItem::PopSticky | DisplayItem::PopTransform => {
                cur = stack.pop().unwrap_or((None, None));
                cur_x = xstack.pop().unwrap_or(None);
                let had_shapes = !cur_shapes.0.is_empty() || !cur_shapes.1.is_empty();
                cur_shapes = shape_stack.pop().flatten().unwrap_or_default();
                if had_shapes || !cur_shapes.0.is_empty() || !cur_shapes.1.is_empty() {
                    shapes_dirty = true;
                }
                true
            }
            _ => false,
        };
        if changed {
            if shapes_dirty {
                cached_shapes = if cur_shapes.0.is_empty() { None } else { Some(Arc::new(cur_shapes.0.clone())) };
                shapes_dirty = false;
            }
            segs.push((i + 1, cur.0, cur_x.clone(), cached_shapes.clone()));
        }
    }
    let max_idx = items.len();
    let mut cur_seg = 0usize;
    for a in areas {
        a.unclipped = [a.x, a.y, a.w, a.h];
        let idx = a.at.min(max_idx);
        if !(segs[cur_seg].0 <= idx && (cur_seg + 1 == segs.len() || idx < segs[cur_seg + 1].0)) {
            if cur_seg + 1 < segs.len()
                && segs[cur_seg + 1].0 <= idx
                && (cur_seg + 2 == segs.len() || idx < segs[cur_seg + 2].0)
            {
                cur_seg += 1;
            } else {
                cur_seg = segs.partition_point(|s| s.0 <= idx).saturating_sub(1);
            }
        }
        let (_, clip_rect, ref xform, ref shapes) = segs[cur_seg];
        a.transform = xform.clone();
        a.clips = match (shapes.as_ref(), a.own_radii) {
            (None, None) => None,
            (Some(s), None) => Some(Arc::clone(s)),
            (base, Some((radii, corner_shape))) => {
                let mut v = base.map_or_else(Vec::new, |s| s.as_ref().clone());
                v.push(HitClip::RoundedRect {
                    x: a.unclipped[0],
                    y: a.unclipped[1],
                    w: a.unclipped[2],
                    h: a.unclipped[3],
                    radii,
                    corner_shape,
                    transform: a.transform.clone(),
                });
                Some(Arc::new(v))
            }
        };
        let Some(c) = clip_rect else { continue };
        let (x0, y0) = (a.x.max(c[0]), a.y.max(c[1]));
        let (x1, y1) = ((a.x + a.w).min(c[2]), (a.y + a.h).min(c[3]));
        a.x = x0;
        a.y = y0;
        a.w = (x1 - x0).max(0.0);
        a.h = (y1 - y0).max(0.0);
    }
}

/// Put the layers of fixed boxes where the boxes were met (their
/// `FixedSlot`), also those met inside other fixed boxes. Layers that are
/// placed are taken out of `layers`.
fn place_fixed(mut items: Vec<DisplayItem>, layers: &mut Vec<(u32, Vec<DisplayItem>)>) -> Vec<DisplayItem> {
    let Some(first_slot) = items.iter().position(|i| matches!(i, DisplayItem::FixedSlot(_))) else {
        return items;
    };
    // Common case: a single fixed overlay/toast/log appended at the very end of
    // the page — splice in-place without reallocating or copying the whole list.
    if first_slot + 1 == items.len() {
        if let Some(DisplayItem::FixedSlot(id)) = items.pop() {
            if let Some(i) = layers.iter().position(|l| l.0 == id) {
                let layer = layers.remove(i).1;
                items.extend(place_fixed(layer, layers));
            }
        }
        return items;
    }
    let tail = items.split_off(first_slot);
    items.reserve(tail.len());
    for item in tail {
        match item {
            DisplayItem::FixedSlot(id) => {
                if let Some(i) = layers.iter().position(|l| l.0 == id) {
                    let layer = layers.remove(i).1;
                    items.extend(place_fixed(layer, layers));
                }
            }
            other => items.push(other),
        }
    }
    items
}

/// Put positioned layers into paint order (CSS 2.1 appendix E, simplified).
/// Within each stacking context: its own background, then layers with a
/// negative `z-index`, then its in-flow content, then the other layers by
/// `z-index` (ties in document order). Layers nest.
fn resolve_layers(items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    if !items.iter().any(|i| {
        matches!(
            i,
            DisplayItem::PushLayer { .. } | DisplayItem::LayerContent | DisplayItem::PopLayer | DisplayItem::FixedSlot(_)
        )
    }) {
        return items;
    }
    if !items.iter().any(|i| matches!(i, DisplayItem::PushLayer { .. })) {
        return items.into_iter().filter(|i| !matches!(i, DisplayItem::LayerContent | DisplayItem::PopLayer | DisplayItem::FixedSlot(_))).collect();
    }
    let hint = items.len();
    let mut it = items.into_iter();
    resolve_context(&mut it, false, true, hint).0
}

fn has_blended_descendant(items: &[DisplayItem]) -> bool {
    items.iter().any(|item| match item {
        DisplayItem::PushTransform(t) => t.blend_mode != slop_style::BlendMode::Normal,
        DisplayItem::Backgrounds { items, .. } => has_blended_descendant(items),
        _ => false,
    })
}

pub(crate) fn isolating_transform(bounds: [f32; 4], blend_mode: slop_style::BlendMode) -> Transform {
    Transform {
        node: None,
        owner: None,
        bounds,
        origin: [bounds[0] + bounds[2] * 0.5, bounds[1] + bounds[3] * 0.5],
        matrix: [1.0, 0.0, 0.0, 1.0],
        matrix3d: None,
        translate: [0.0, 0.0],
        opacity: None,
        filter: None,
        blur: 0.0,
        shadow: None,
        blend_mode,
        clip_polygon: None,
        mask: None,
        preserve_3d: false,
        backface_hidden: false,
        parent_persp: None,
    }
}

/// One layer's items in paint order. For a layer that is not a stacking
/// context: its own content only, and the layers in it apart, for the
/// context around it to sort with its own. The returned `bool` reports
/// whether the resolved output contains any non-normal blended descendant,
/// avoiding O(N) rescans via `has_blended_descendant`.
#[allow(clippy::type_complexity)]
fn resolve_context(it: &mut std::vec::IntoIter<DisplayItem>, nested: bool, is_context: bool, hint_cap: usize) -> (Vec<DisplayItem>, Vec<((i32, u32), Vec<DisplayItem>)>, bool) {
    let mut own = Vec::new();
    let mut content = Vec::with_capacity(hint_cap);
    let mut layers: Vec<((i32, u32), Vec<DisplayItem>)> = Vec::new();
    let mut seen_marker = !nested;
    let mut has_blend = false;
    // Clips and sticky brackets open at this point of the content: layers
    // lifted out of them must still be clipped (overflow: hidden clips
    // positioned descendants) and move with a sticky ancestor.
    let mut open: Vec<DisplayItem> = Vec::new();
    while let Some(item) = it.next() {
        match item {
            DisplayItem::PopLayer if nested => break,
            DisplayItem::PopLayer => {}
            DisplayItem::PushLayer { z, order, transform, escapes, context, fixed } => {
                let (mut inner, lifted, inner_has_blend) = resolve_context(it, true, context, 0);
                // Fast path when no open clips/scroll/sticky brackets wrap this layer
                // (the common case on pages with hundreds of positioned/filtered cards):
                // avoid allocating temporary wrapper `Vec`s.
                let need_isolate = transform.is_none()
                    && context
                    && inner_has_blend
                    && (fixed || !matches!(inner.first(), Some(DisplayItem::PushTransform(t)) if t.blend_mode != slop_style::BlendMode::Normal));
                let layer_blended = inner_has_blend || transform.as_deref().is_some_and(|t| t.blend_mode != slop_style::BlendMode::Normal);
                if layer_blended {
                    has_blend = true;
                }
                if open.is_empty() || fixed {
                    let prefix_count = usize::from(fixed) + usize::from(transform.is_some() || need_isolate);
                    if prefix_count > 0 {
                        inner.reserve(prefix_count * 2);
                        if fixed {
                            inner.insert(0, DisplayItem::PushFixed);
                            inner.push(DisplayItem::PopFixed);
                        }
                        if let Some(t) = transform {
                            inner.insert(0, DisplayItem::PushTransform(t));
                            inner.push(DisplayItem::PopTransform);
                        } else if need_isolate {
                            inner.insert(0, DisplayItem::PushTransform(Box::new(isolating_transform([0.0; 4], slop_style::BlendMode::Normal))));
                            inner.push(DisplayItem::PopTransform);
                        }
                    }
                    layers.push(((if context { z } else { 0 }, order), inner));
                    layers.extend(lifted);
                } else {
                    let mut open_prefix: Vec<DisplayItem> = Vec::with_capacity(open.len() + 1);
                    let mut open_suffix: Vec<DisplayItem> = Vec::with_capacity(open.len() + 1);
                    for clip in &open {
                        if let DisplayItem::PushSticky { .. } = clip {
                            open_prefix.push(clip.clone());
                            open_suffix.push(DisplayItem::PopSticky);
                        } else if let DisplayItem::PushScroll { positioned, .. } = clip {
                            if !escapes || *positioned {
                                open_prefix.push(clip.clone());
                                open_suffix.push(DisplayItem::PopScroll);
                            }
                        } else if !escapes || matches!(clip, DisplayItem::PushClip { positioned: true, .. }) {
                            open_prefix.push(clip.clone());
                            open_suffix.push(DisplayItem::PopClip);
                        }
                    }
                    open_suffix.reverse();
                    if lifted.is_empty() {
                        if let Some(t) = transform {
                            open_prefix.push(DisplayItem::PushTransform(t));
                            open_suffix.insert(0, DisplayItem::PopTransform);
                        } else if need_isolate {
                            open_prefix.push(DisplayItem::PushTransform(Box::new(isolating_transform([0.0; 4], slop_style::BlendMode::Normal))));
                            open_suffix.insert(0, DisplayItem::PopTransform);
                        }
                        if !open_prefix.is_empty() {
                            open_prefix.reserve(inner.len() + open_suffix.len());
                            open_prefix.extend(inner);
                            open_prefix.extend(open_suffix);
                            inner = open_prefix;
                        }
                        layers.push(((if context { z } else { 0 }, order), inner));
                    } else {
                        let mut wrapped = Vec::with_capacity(open_prefix.len() + inner.len() + open_suffix.len() + 2);
                        wrapped.extend(open_prefix.iter().cloned());
                        if let Some(t) = transform {
                            wrapped.push(DisplayItem::PushTransform(t));
                            wrapped.extend(inner);
                            wrapped.push(DisplayItem::PopTransform);
                        } else if need_isolate {
                            wrapped.push(DisplayItem::PushTransform(Box::new(isolating_transform([0.0; 4], slop_style::BlendMode::Normal))));
                            wrapped.extend(inner);
                            wrapped.push(DisplayItem::PopTransform);
                        } else {
                            wrapped.extend(inner);
                        }
                        wrapped.extend(open_suffix.iter().cloned());
                        layers.push(((if context { z } else { 0 }, order), wrapped));
                        for (key, mut items) in lifted {
                            if !open_prefix.is_empty() {
                                let mut lw = Vec::with_capacity(open_prefix.len() + items.len() + open_suffix.len());
                                lw.extend(open_prefix.iter().cloned());
                                lw.extend(items);
                                lw.extend(open_suffix.iter().cloned());
                                items = lw;
                            }
                            layers.push((key, items));
                        }
                    }
                }
            }
            DisplayItem::LayerContent => {
                if !seen_marker {
                    seen_marker = true;
                    own = std::mem::take(&mut content);
                }
            }
            other => {
                match &other {
                    DisplayItem::PushClip { .. } | DisplayItem::PushSticky { .. } | DisplayItem::PushScroll { .. } => open.push(other.clone()),
                    DisplayItem::PopClip | DisplayItem::PopSticky | DisplayItem::PopScroll => {
                        open.pop();
                    }
                    DisplayItem::PushTransform(t) if t.blend_mode != slop_style::BlendMode::Normal => {
                        has_blend = true;
                    }
                    DisplayItem::Backgrounds { items: bg_items, .. } if !has_blend && has_blended_descendant(bg_items) => {
                        has_blend = true;
                    }
                    _ => {}
                }
                content.push(other)
            }
        }
    }
    if !is_context {
        // Not a stacking context: this layer's own content, and its layers
        // for the context around it.
        if own.is_empty() {
            return (content, layers, has_blend);
        }
        own.extend(content);
        return (own, layers, has_blend);
    }
    layers.sort_by_key(|l| l.0);
    let split = layers.iter().position(|l| l.0 .0 >= 0).unwrap_or(layers.len());
    let positive = layers.split_off(split);
    let pos_len: usize = positive.iter().map(|(_, l)| l.len()).sum();
    let mut out = if own.is_empty() && layers.is_empty() {
        content
    } else {
        let neg_len: usize = layers.iter().map(|(_, l)| l.len()).sum();
        own.reserve(neg_len + content.len() + pos_len);
        for (_, l) in layers {
            own.extend(l);
        }
        own.extend(content);
        own
    };
    out.reserve(pos_len);
    for (_, l) in positive {
        out.extend(l);
    }
    (out, Vec::new(), has_blend)
}

fn margin(s: &Size, basis: f32) -> f32 {
    s.resolve(basis).unwrap_or(0.0)
}

/// Metadata for the last emitted line box inside a `line-clamp` container,
/// so `add_ellipsis` can style and position the block overflow ellipsis on
/// the root inline box (CSS Overflow 4 §5.2).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClampLine {
    pub from: usize,
    pub to: usize,
    pub right: f32,
    pub end_x: f32,
    pub baseline: f32,
    pub font: FontKey,
    pub size: f32,
    pub color: u32,
    pub alpha: u8,
    pub visible: bool,
}

/// The state of a `line-clamp` being applied.
#[derive(Clone, Debug)]
pub(crate) struct Clamp {
    pub left: u32,
    /// `line-clamp: auto`: lines must end above this.
    pub bottom: Option<f32>,
    pub ellipsis: slop_style::BlockEllipsis,
    pub last: Option<ClampLine>,
    pub cut: bool,
}

impl Clamp {
    pub(crate) fn excludes(&self, line_bottom: f32) -> bool {
        self.left == 0 || self.cut || self.bottom.is_some_and(|b| line_bottom > b + 0.01)
    }
}

/// A snapshot of how much has been emitted, for moving a box afterwards.
#[derive(Clone, Copy, Debug, Default)]
struct Mark {
    items: usize,
    links: usize,
    boxes: usize,
    pending: usize,
    fixed: usize,
    fbreaks: usize,
    avoids: usize,
    monos: usize,
    flines: usize,
    clones: usize,
    trepeats: usize,
    oofs: usize,
    reloffsets: usize,
}

/// Line boxes belonging to a single block container's inline formatting
/// context, for enforcing `orphans` and `widows` across column breaks
/// (CSS Break 3 §3.3).
#[derive(Clone, Debug)]
pub(crate) struct FragLineGroup {
    pub(crate) lines: Vec<(f32, f32)>,
    pub(crate) orphans: u16,
    pub(crate) widows: u16,
}

/// A box with `box-decoration-break: clone` laid out inside a fragmentation
/// context (CSS Break 3 §5.4).
#[derive(Clone, Debug)]
pub(crate) struct FragCloneBox {
    pub(crate) y0: f32,
    pub(crate) y1: f32,
    pub(crate) v_top: f32,
    pub(crate) v_bot: f32,
    /// Exact display-list indices of this box's own decorations (`bg`, `border`, `images`).
    pub(crate) own_items: [Option<usize>; 3],
    /// Display-list range of this box's outer box-shadows.
    pub(crate) shadow_range: (usize, usize),
    /// Display-list range of this box's inset box-shadows.
    pub(crate) inset_shadow_range: (usize, usize),
    /// True when `box-sizing: border-box` with a definite height: the
    /// specified border-box height already includes cloned borders/padding.
    pub(crate) border_box_definite: bool,
}

/// Repeated `<thead>` and/or `<tfoot>` metadata for a fragmented table
/// (CSS Tables 3 §5 / CSS Break 3).
#[derive(Clone, Debug)]
pub(crate) struct FragTableRepeat {
    pub(crate) table_y0: f32,
    pub(crate) table_y1: f32,
    /// `(item_start, item_end, y0, y1)` of the header group (`thead`).
    pub(crate) header: Option<(usize, usize, f32, f32)>,
    /// `(item_start, item_end, y0, y1)` of the footer group (`tfoot`).
    pub(crate) footer: Option<(usize, usize, f32, f32)>,
}

/// Out-of-flow (`position: absolute` / `fixed`) item and box ranges laid out
/// inside a multicol segment, so `balance_columns` preserves their explicit
/// block-start insets at unforced breaks (instead of truncating them as margins).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FragOofRange {
    pub(crate) item_start: usize,
    pub(crate) item_end: usize,
    pub(crate) box_start: usize,
    pub(crate) box_end: usize,
}

/// Deferred `position: relative` visual offset inside a multicol segment
/// (CSS Break 3 §5: relative positioning applies after fragmentation).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FragRelOffset {
    pub(crate) item_start: usize,
    pub(crate) item_end: usize,
    pub(crate) box_start: usize,
    pub(crate) box_end: usize,
    pub(crate) link_start: usize,
    pub(crate) link_end: usize,
    pub(crate) dx: f32,
    pub(crate) dy: f32,
}

/// Collected fragmentation hints for one multicol segment.
#[derive(Default)]
pub(crate) struct FragData {
    pub(crate) forced_breaks: Vec<f32>,
    pub(crate) avoid_ranges: Vec<(f32, f32)>,
    pub(crate) monolithic: Vec<(f32, f32)>,
    pub(crate) lines: Vec<FragLineGroup>,
    pub(crate) clones: Vec<FragCloneBox>,
    pub(crate) table_repeats: Vec<FragTableRepeat>,
    pub(crate) oof_ranges: Vec<FragOofRange>,
    pub(crate) rel_offsets: Vec<FragRelOffset>,
}

/// Resolved exclusion shape for a float (`shape-outside` + `shape-margin`,
/// CSS Shapes 1 §6.1), in page coordinates.
#[derive(Clone, Debug)]
pub(crate) enum FloatShape {
    /// Empty shape (e.g. `circle(0)` or zero-area `inset()`): excludes nothing.
    Empty,
    RoundRect {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        /// Corner radii `(rx, ry)` for top-left, top-right, bottom-right, bottom-left.
        radii: [(f32, f32); 4],
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
    },
    Ellipse {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        margin: f32,
    },
    Polygon {
        pts: Vec<(f32, f32)>,
        margin: f32,
    },
    /// Horizontal exclusion bands extracted from a raster image or CSS gradient's
    /// alpha channel (`shape-outside: <image>` + `shape-image-threshold` + `shape-margin`,
    /// CSS Shapes 1 §4.1). Row `i` covers `[y0 + i * row_h, y0 + (i + 1) * row_h)`.
    ImageBands {
        y0: f32,
        row_h: f32,
        bands: Vec<Option<(f32, f32)>>,
    },
}

impl FloatShape {
    /// Horizontal extent `(min_x, max_x)` of this shape across the open
    /// vertical band `(y0, y1)` (`y1 > y0`), or `None` if it does not intersect.
    pub(crate) fn x_range(&self, y0: f32, y1: f32) -> Option<(f32, f32)> {
        if y1 <= y0 {
            return None;
        }
        match self {
            FloatShape::Empty => None,
            FloatShape::RoundRect { x0, y0: ry0, x1, y1: ry1, radii } => {
                if *x1 <= *x0 || *ry1 <= *ry0 || y1 <= *ry0 || y0 >= *ry1 {
                    return None;
                }
                let by0 = y0.max(*ry0);
                let by1 = y1.min(*ry1);
                if by1 <= by0 {
                    return None;
                }
                let [tl, tr, br, bl] = *radii;
                let sx0 = if by0 <= *ry1 - bl.1 && by1 >= *ry0 + tl.1 {
                    *x0
                } else if by1 <= *ry0 + tl.1 && tl.1 > 0.0 {
                    let dy = (*ry0 + tl.1) - by1;
                    let dx = tl.0 * (1.0 - (dy / tl.1).powi(2)).max(0.0).sqrt();
                    (*x0 + tl.0) - dx
                } else if by0 >= *ry1 - bl.1 && bl.1 > 0.0 {
                    let dy = by0 - (*ry1 - bl.1);
                    let dx = bl.0 * (1.0 - (dy / bl.1).powi(2)).max(0.0).sqrt();
                    (*x0 + bl.0) - dx
                } else {
                    *x0
                };
                let sx1 = if by0 <= *ry1 - br.1 && by1 >= *ry0 + tr.1 {
                    *x1
                } else if by1 <= *ry0 + tr.1 && tr.1 > 0.0 {
                    let dy = (*ry0 + tr.1) - by1;
                    let dx = tr.0 * (1.0 - (dy / tr.1).powi(2)).max(0.0).sqrt();
                    (*x1 - tr.0) + dx
                } else if by0 >= *ry1 - br.1 && br.1 > 0.0 {
                    let dy = by0 - (*ry1 - br.1);
                    let dx = br.0 * (1.0 - (dy / br.1).powi(2)).max(0.0).sqrt();
                    (*x1 - br.0) + dx
                } else {
                    *x1
                };
                (sx1 > sx0).then_some((sx0, sx1))
            }
            FloatShape::Circle { cx, cy, r } => {
                if *r <= 0.0 || y1 <= *cy - *r || y0 >= *cy + *r {
                    return None;
                }
                let dy = if y0 <= *cy && *cy <= y1 { 0.0 } else { (y0 - *cy).abs().min((y1 - *cy).abs()) };
                let dx = (*r * *r - dy * dy).max(0.0).sqrt();
                Some((*cx - dx, *cx + dx))
            }
            FloatShape::Ellipse { cx, cy, rx, ry, margin } => {
                let m = margin.max(0.0);
                let ry_tot = *ry + m;
                if (*rx <= 0.0 && m <= 0.0) || (*ry <= 0.0 && m <= 0.0) || y1 <= *cy - ry_tot || y0 >= *cy + ry_tot {
                    return None;
                }
                let dy = if y0 <= *cy && *cy <= y1 { 0.0 } else { (y0 - *cy).abs().min((y1 - *cy).abs()) };
                let dx = if m <= 0.0 {
                    *rx * (1.0 - (dy / *ry).powi(2)).max(0.0).sqrt()
                } else if *rx <= 0.0 || *ry <= 0.0 {
                    // Degenerate axis: segment + disk of radius m.
                    let half_h = *ry;
                    let d = (dy - half_h).max(0.0);
                    *rx + (m * m - d * d).max(0.0).sqrt()
                } else if dy <= 0.0 {
                    *rx + m
                } else if dy >= ry_tot {
                    0.0
                } else {
                    // Exact Minkowski sum of ellipse (rx cos t, ry sin t) + disk(m):
                    // y(t) is strictly increasing on [0, pi/2], x(t) strictly decreasing.
                    let (mut lo, mut hi) = (0.0f32, std::f32::consts::FRAC_PI_2);
                    for _ in 0..22 {
                        let mid = 0.5 * (lo + hi);
                        let (st, ct) = mid.sin_cos();
                        let denom = (*ry * ct).hypot(*rx * st).max(1e-6);
                        let ym = *ry * st + m * (*rx * st) / denom;
                        if ym < dy {
                            lo = mid;
                        } else {
                            hi = mid;
                        }
                    }
                    let t = 0.5 * (lo + hi);
                    let (st, ct) = t.sin_cos();
                    let denom = (*ry * ct).hypot(*rx * st).max(1e-6);
                    *rx * ct + m * (*ry * ct) / denom
                };
                Some((*cx - dx, *cx + dx))
            }
            FloatShape::Polygon { pts, margin } => {
                let n = pts.len();
                let m = margin.max(0.0);
                if n == 0 || (n < 3 && m <= 0.0) {
                    return None;
                }
                let mut min_x = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let clip_seg = |ax: f32, ay: f32, bx: f32, by: f32, min_x: &mut f32, max_x: &mut f32| {
                    let (lo_y, hi_y) = if ay < by { (ay, by) } else { (by, ay) };
                    if hi_y - lo_y <= 1e-6 || hi_y <= y0 || lo_y >= y1 {
                        return;
                    }
                    let cy0 = lo_y.max(y0);
                    let cy1 = hi_y.min(y1);
                    let inv = 1.0 / (by - ay);
                    let xa = ax + (bx - ax) * ((cy0 - ay) * inv);
                    let xb = ax + (bx - ax) * ((cy1 - ay) * inv);
                    *min_x = min_x.min(xa).min(xb);
                    *max_x = max_x.max(xa).max(xb);
                };
                if n >= 3 {
                    for i in 0..n {
                        let a = pts[i];
                        let b = pts[(i + 1) % n];
                        clip_seg(a.0, a.1, b.0, b.1, &mut min_x, &mut max_x);
                    }
                }
                if m > 0.0 {
                    for &(vx, vy) in pts {
                        if y1 > vy - m && y0 < vy + m {
                            let dy = if y0 <= vy && vy <= y1 { 0.0 } else { (y0 - vy).abs().min((y1 - vy).abs()) };
                            let dx = (m * m - dy * dy).max(0.0).sqrt();
                            min_x = min_x.min(vx - dx);
                            max_x = max_x.max(vx + dx);
                        }
                    }
                    if n >= 2 {
                        let edges = if n == 2 { 1 } else { n };
                        for i in 0..edges {
                            let a = pts[i];
                            let b = pts[(i + 1) % n];
                            let dx_e = b.0 - a.0;
                            let dy_e = b.1 - a.1;
                            let len = dx_e.hypot(dy_e);
                            if len > 1e-6 {
                                if dy_e.abs() <= 1e-6 {
                                    if a.1 - m < y1 && a.1 + m > y0 {
                                        min_x = min_x.min(a.0).min(b.0);
                                        max_x = max_x.max(a.0).max(b.0);
                                    }
                                } else {
                                    let nx = -dy_e / len * m;
                                    let ny = dx_e / len * m;
                                    clip_seg(a.0 + nx, a.1 + ny, b.0 + nx, b.1 + ny, &mut min_x, &mut max_x);
                                    clip_seg(a.0 - nx, a.1 - ny, b.0 - nx, b.1 - ny, &mut min_x, &mut max_x);
                                }
                            }
                        }
                    }
                }
                (min_x <= max_x).then_some((min_x, max_x))
            }
            FloatShape::ImageBands { y0: by0, row_h, bands } => {
                if bands.is_empty() || *row_h <= 0.0 {
                    return None;
                }
                let n = bands.len();
                let r0 = (((y0 - *by0) / *row_h).floor() as isize).max(0) as usize;
                let r1 = (((y1 - *by0) / *row_h).ceil() as isize).clamp(0, n as isize) as usize;
                if r0 >= r1 {
                    return None;
                }
                let mut min_x = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                for band in &bands[r0..r1] {
                    if let Some((lx, rx)) = *band {
                        min_x = min_x.min(lx);
                        max_x = max_x.max(rx);
                    }
                }
                (min_x < max_x).then_some((min_x, max_x))
            }
        }
    }
}

/// Extract horizontal exclusion bands from a per-row `(min_x, max_x)` alpha mask
/// and dilate by Euclidean disk of radius `margin` (CSS Shapes 1 §4.1, §6.3).
fn dilate_image_bands(
    raw: &[Option<(f32, f32)>],
    ry: f32,
    row_h: f32,
    margin: f32,
) -> FloatShape {
    if raw.is_empty() || row_h <= 0.0 || raw.iter().all(Option::is_none) {
        return FloatShape::Empty;
    }
    let m = margin.max(0.0);
    if m <= 1e-4 {
        return FloatShape::ImageBands { y0: ry, row_h, bands: raw.to_vec() };
    }
    let pad = (m / row_h).ceil() as usize;
    let out_len = raw.len() + 2 * pad;
    let mut bands: Vec<Option<(f32, f32)>> = vec![None; out_len];
    for (src_i, span) in raw.iter().enumerate() {
        let Some((lx, rx)) = *span else { continue };
        let cy = src_i as f32 + pad as f32;
        let lo = (src_i).min(out_len - 1);
        let hi = (src_i + 2 * pad).min(out_len - 1);
        for (dst_i, dst) in bands.iter_mut().enumerate().take(hi + 1).skip(lo) {
            let dy = ((dst_i as f32 - cy).abs() * row_h - 0.5 * row_h).max(0.0);
            if dy <= m {
                let dx = (m * m - dy * dy).max(0.0).sqrt();
                let nlx = lx - dx;
                let nrx = rx + dx;
                *dst = Some(match *dst {
                    Some((a, b)) => (a.min(nlx), b.max(nrx)),
                    None => (nlx, nrx),
                });
            }
        }
    }
    FloatShape::ImageBands { y0: ry - pad as f32 * row_h, row_h, bands }
}

/// Build a `FloatShape` from an RGBA pixel buffer (`w` × `h`) mapped onto
/// `(rx, ry, rw, rh)` using strict `alpha > threshold` (CSS Shapes 1 §4.1)
/// and `shape-margin` dilation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn float_shape_from_rgba(
    rgba: &[u8],
    w: u32,
    h: u32,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    threshold: f32,
    margin: f32,
) -> FloatShape {
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 || rw <= 0.0 || rh <= 0.0 || rgba.len() < wu * hu * 4 {
        return FloatShape::Empty;
    }
    let thr = threshold.clamp(0.0, 1.0);
    let sx = rw / wu as f32;
    let row_h = rh / hu as f32;
    let mut raw: Vec<Option<(f32, f32)>> = Vec::with_capacity(hu);
    for y in 0..hu {
        let row_off = y * wu * 4;
        let mut first: Option<usize> = None;
        let mut last: usize = 0;
        for x in 0..wu {
            let a = rgba[row_off + x * 4 + 3] as f32 / 255.0;
            if a > thr {
                if first.is_none() {
                    first = Some(x);
                }
                last = x + 1;
            }
        }
        raw.push(first.map(|f| (rx + f as f32 * sx, rx + last as f32 * sx)));
    }
    dilate_image_bands(&raw, ry, row_h, margin)
}

fn eval_gradient_alpha_stops(stops: &[slop_style::ColorStop], line_len: f32, repeating: bool, pos_px: f32) -> f32 {
    if stops.is_empty() {
        return 0.0;
    }
    let n = stops.len();
    let mut pos: Vec<Option<f32>> = stops.iter().map(|s| s.position.as_ref().map(|l| l.resolve(line_len))).collect();
    if pos[0].is_none() {
        pos[0] = Some(0.0);
    }
    if pos[n - 1].is_none() {
        pos[n - 1] = Some(line_len);
    }
    let mut max_so_far = pos[0].unwrap();
    for p in pos.iter_mut().skip(1) {
        if let Some(v) = *p {
            let clamped = v.max(max_so_far);
            *p = Some(clamped);
            max_so_far = clamped;
        }
    }
    let mut i = 0;
    while i < n {
        if pos[i].is_some() {
            i += 1;
            continue;
        }
        let start = i - 1;
        let mut end = i;
        while end < n && pos[end].is_none() {
            end += 1;
        }
        let a = pos[start].unwrap();
        let b = pos[end].unwrap();
        let span = (end - start) as f32;
        for (k, p) in pos.iter_mut().enumerate().take(end).skip(i) {
            *p = Some(a + (b - a) * (k - start) as f32 / span);
        }
        i = end;
    }
    let resolved: Vec<f32> = pos.into_iter().map(|p| p.unwrap_or(0.0)).collect();
    let first_p = resolved[0];
    let last_p = resolved[n - 1];
    let t_px = if repeating && (last_p - first_p) > 1e-4 {
        let period = last_p - first_p;
        first_p + (pos_px - first_p).rem_euclid(period)
    } else {
        pos_px
    };
    if t_px <= first_p {
        return stops[0].color.a as f32 / 255.0;
    }
    if t_px >= last_p {
        return stops[n - 1].color.a as f32 / 255.0;
    }
    for k in 0..n - 1 {
        let p0 = resolved[k];
        let p1 = resolved[k + 1];
        if t_px <= p1 {
            let a0 = stops[k].color.a as f32 / 255.0;
            let a1 = stops[k + 1].color.a as f32 / 255.0;
            if (p1 - p0).abs() <= 1e-6 {
                return a1;
            }
            let frac = ((t_px - p0) / (p1 - p0)).clamp(0.0, 1.0);
            return a0 + (a1 - a0) * frac;
        }
    }
    stops[n - 1].color.a as f32 / 255.0
}

/// Build a `FloatShape` from a CSS `Gradient` (`linear-gradient()`, `radial-gradient()`,
/// `conic-gradient()`) mapped onto `(rx, ry, rw, rh)` using strict `alpha > threshold`
/// (CSS Shapes 1 §4.1) and `shape-margin` dilation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn float_shape_from_gradient(
    grad: &Gradient,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
    threshold: f32,
    margin: f32,
) -> FloatShape {
    if rw <= 0.0 || rh <= 0.0 {
        return FloatShape::Empty;
    }
    let w = (rw.ceil() as usize).clamp(1, 1024);
    let h = (rh.ceil() as usize).clamp(1, 1024);
    let sx = rw / w as f32;
    let row_h = rh / h as f32;
    let thr = threshold.clamp(0.0, 1.0);
    let mut raw: Vec<Option<(f32, f32)>> = Vec::with_capacity(h);

    match grad {
        Gradient::Linear { angle, stops, repeating, .. } => {
            let rad = match *angle {
                slop_style::GradientAngle::Deg(deg) => deg.to_radians(),
                slop_style::GradientAngle::Corner(dx, dy) => (dx * rh).atan2(-dy * rw),
            };
            let dir_x = rad.sin();
            let dir_y = -rad.cos();
            let line_len = (rw * dir_x.abs() + rh * dir_y.abs()).max(1e-4);
            let cx = rw * 0.5;
            let cy = rh * 0.5;
            for y in 0..h {
                let py = (y as f32 + 0.5) * row_h - cy;
                let mut first: Option<usize> = None;
                let mut last: usize = 0;
                for x in 0..w {
                    let px = (x as f32 + 0.5) * sx - cx;
                    let proj = px * dir_x + py * dir_y + line_len * 0.5;
                    let a = eval_gradient_alpha_stops(stops, line_len, *repeating, proj);
                    if a > thr {
                        if first.is_none() {
                            first = Some(x);
                        }
                        last = x + 1;
                    }
                }
                raw.push(first.map(|f| (rx + f as f32 * sx, rx + last as f32 * sx)));
            }
        }
        Gradient::Radial { circle, size, center, stops, repeating, .. } => {
            let cx = center[0].resolve(rw);
            let cy = center[1].resolve(rh);
            let dl = cx.abs();
            let dr = (rw - cx).abs();
            let dt = cy.abs();
            let db = (rh - cy).abs();
            let (rad_x, rad_y) = match size {
                slop_style::RadialSize::Explicit(ex, ey) => {
                    let rx_v = ex.resolve(rw).max(0.0);
                    let ry_v = if *circle { rx_v } else { ey.resolve(rh).max(0.0) };
                    (rx_v, ry_v)
                }
                slop_style::RadialSize::ClosestSide => {
                    let (mx, my) = (dl.min(dr), dt.min(db));
                    if *circle { let r = mx.min(my); (r, r) } else { (mx, my) }
                }
                slop_style::RadialSize::FarthestSide => {
                    let (mx, my) = (dl.max(dr), dt.max(db));
                    if *circle { let r = mx.max(my); (r, r) } else { (mx, my) }
                }
                slop_style::RadialSize::ClosestCorner => {
                    let (mx, my) = (dl.min(dr), dt.min(db));
                    if *circle {
                        let r = mx.hypot(my);
                        (r, r)
                    } else {
                        let s = std::f32::consts::SQRT_2;
                        (mx * s, my * s)
                    }
                }
                slop_style::RadialSize::FarthestCorner => {
                    let (mx, my) = (dl.max(dr), dt.max(db));
                    if *circle {
                        let r = mx.hypot(my);
                        (r, r)
                    } else {
                        let s = std::f32::consts::SQRT_2;
                        (mx * s, my * s)
                    }
                }
            };
            let rx_safe = rad_x.max(1e-4);
            let ry_safe = rad_y.max(1e-4);
            for y in 0..h {
                let dy = (y as f32 + 0.5) * row_h - cy;
                let mut first: Option<usize> = None;
                let mut last: usize = 0;
                for x in 0..w {
                    let dx = (x as f32 + 0.5) * sx - cx;
                    let norm_d = (dx / rx_safe).hypot(dy / ry_safe);
                    let a = eval_gradient_alpha_stops(stops, rx_safe, *repeating, norm_d * rx_safe);
                    if a > thr {
                        if first.is_none() {
                            first = Some(x);
                        }
                        last = x + 1;
                    }
                }
                raw.push(first.map(|f| (rx + f as f32 * sx, rx + last as f32 * sx)));
            }
        }
        Gradient::Conic { from_deg, center, stops, repeating, .. } => {
            let cx = center[0].resolve(rw);
            let cy = center[1].resolve(rh);
            for y in 0..h {
                let dy = (y as f32 + 0.5) * row_h - cy;
                let mut first: Option<usize> = None;
                let mut last: usize = 0;
                for x in 0..w {
                    let dx = (x as f32 + 0.5) * sx - cx;
                    let ang_deg = (dx.atan2(-dy).to_degrees() - *from_deg).rem_euclid(360.0);
                    let a = eval_gradient_alpha_stops(stops, 360.0, *repeating, ang_deg);
                    if a > thr {
                        if first.is_none() {
                            first = Some(x);
                        }
                        last = x + 1;
                    }
                }
                raw.push(first.map(|f| (rx + f as f32 * sx, rx + last as f32 * sx)));
            }
        }
    }
    dilate_image_bands(&raw, ry, row_h, margin)
}

/// A float's margin box, in page coordinates, with optional `shape-outside`.
#[derive(Clone, Debug)]
struct FloatBox {
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    left: bool,
    shape: Option<FloatShape>,
}

/// An absolutely positioned box waiting for its containing block's size.
struct Pending<'b> {
    b: &'b BlockBox,
    /// The static position: where the box would have been in flow.
    x: f32,
    y: f32,
    /// Document order, taken when the box was met in flow.
    order: u32,
    /// The grid area that is its containing block (x, y, w, h), when a
    /// grid container places it (CSS Grid 1 §9.1).
    area: Option<[f32; 4]>,
    /// `x` is where the box's right edge goes (a right-to-left line or flipped orthogonal parent).
    static_right: bool,
    /// `y` is where the box's bottom edge goes (an orthogonal parent whose axis flipped).
    static_bottom: bool,
    /// A flex container's content box, alignment fractions (0 start, 0.5
    /// centre, 1 end, across and down), and optional safe fallback fractions
    /// used when the box overflows the container along each axis.
    static_align: Option<([f32; 4], f32, f32, Option<f32>, Option<f32>)>,
    /// The stacking contexts the box was met in (as [`Engine::stack`] and
    /// `stack_tail_auto`): a fixed box is laid out after the page, but is
    /// painted in the context of its ancestors.
    stack: std::sync::Arc<Vec<(i32, u32)>>,
    stack_tail_auto: bool,
    /// DOM node of the direct parent block where this box appeared in flow.
    parent_node: Option<NodeId>,
}

type FastSet<T> = std::collections::HashSet<T, std::hash::BuildHasherDefault<slop_style::values::FastHasher>>;

struct Engine<'a, 'b> {
    fonts: &'a mut FontLibrary,
    items: Vec<DisplayItem>,
    links: Vec<LinkArea>,
    boxes: Vec<LinkArea>,
    propagated: Option<NodeId>,
    root: Option<NodeId>,
    doc: &'a Document,
    styles: &'a StyleMap,
    /// Set by `SLOP_DEBUG_LAYOUT`: print every block box as it is laid out.
    debug: Option<&'a Document>,
    /// `<button>` elements: their content is centred vertically when the
    /// button is taller than it, as browsers do.
    buttons: FastSet<NodeId>,
    /// `<fieldset>` and `<legend>` elements: a fieldset's first legend sits
    /// on its top border (HTML 15.3.13).
    fieldsets: FastSet<NodeId>,
    legends: FastSet<NodeId>,
    depth: usize,
    /// One list of floats per open block formatting context.
    floats: Vec<Vec<FloatBox>>,
    /// One list of waiting boxes per open containing block for absolute positioning.
    positioned: Vec<Vec<Pending<'b>>>,
    /// Stack of active containing block geometries for CSS Motion Path 1.
    motion_cb_stack: Vec<motion::MotionCb>,
    /// Boxes drawn over videos' pictures (text track cues), by video node.
    overlays: &'b HashMap<NodeId, BlockBox>,
    /// HTML `<foreignObject>` subtrees drawn over inline `<svg>` elements.
    foreign_objects: &'b HashMap<NodeId, Vec<boxes::ForeignObjectBox>>,
    fixed: Vec<Pending<'b>>,
    /// Nesting depth of positioned layers, for link hit-testing.
    layer: u32,
    /// Counter behind `next_order`.
    order: u32,
    /// Inside a box with `line-clamp`: lines still allowed, the item range
    /// and right edge of the last line shown, and whether one was cut.
    clamp: Option<Clamp>,
    /// Active CSS Inline 3 `text-box-trim` for the inline formatting context
    /// currently being laid out.
    trim_start: bool,
    trim_end: bool,
    /// The line being drawn was justified: its runs end at each space.
    line_justified: bool,
    /// The definite content height of the block whose lines are being laid
    /// out: the basis for replaced elements' percentage heights.
    inline_ch: Option<f32>,
    /// Whether `inline_ch` came from an explicit `forced_height` (e.g. column
    /// flex main size), as opposed to the parent's containing block height.
    inline_ch_forced: bool,
    /// Quirks-mode percentage-height basis passed into inline-blocks (`Piece::Box`).
    inline_quirks_ch: Option<f32>,
    /// Definite border-box height of an abspos box (derived from both `top` and
    /// `bottom` insets) during its shrink-to-fit intrinsic width measurement.
    abs_forced_h: Option<f32>,
    /// Unstretched content height reported by `flex_column` so `BlockResult.content_height`
    /// reflects actual flex content height while `laid_h` preserves container height for abspos.
    flex_content_h: Option<f32>,
    /// Override paint-order rank when laying out items of a flex container that
    /// uses non-default `order`, so abspos descendants paint in flex order.
    flex_order_paint: Option<u32>,
    /// When true, `compute_intrinsic` ignores the root box's own fixed `width`
    /// so `min-width: min-content` / `max-content` measures its content.
    ignore_own_width: bool,
    /// Document is in quirks mode (WHATWG Quirks Mode percentage height quirk).
    quirks: bool,
    viewport: Viewport,
    /// Natural sizes of background images, by URL.
    backgrounds: &'a HashMap<String, IntrinsicSize>,
    scroll: &'a HashMap<NodeId, ScrollOffset>,
    scrollers: HashMap<NodeId, ScrollOffset>,
    baked_scroll: HashMap<NodeId, ScrollOffset>,
    pub(crate) inner_stickies: HashMap<(NodeId, NodeId), InnerSticky>,
    overflow_y: HashMap<NodeId, f32>,
    overflow_x: HashMap<NodeId, f32>,
    /// Unclipped right extent of lines truncated by `text-overflow: ellipsis`,
    /// so `Element.scrollWidth` still reflects the overflowing inline content.
    ellipsis_right: f32,
    /// The positioned boxes being laid out, as hit areas record them, and
    /// whether the last of them is not a stacking context (see `enter_layer`).
    stack: std::sync::Arc<Vec<(i32, u32)>>,
    stack_tail_auto: bool,
    /// Each node's place in the document (its number in tree order):
    /// boxes at the same stack level are painted, and hit, in this order.
    tree_order: Vec<u32>,
    /// Open `PushSticky` items `(push_idx, depth, margins_trbl)` waiting for
    /// their containing block's content rect.
    stickies: Vec<(usize, usize, [f32; 4])>,
    /// Every sticky box: its PushSticky item and the links and boxes inside.
    sticky_areas: Vec<StickyRecord>,
    /// Physical edges (`slop_style::container::EDGE_*`) each sticky node is stuck to.
    stuck_states: HashMap<NodeId, u8>,
    /// Active scroll containers' scrollport `(width, height)` in CSS px,
    /// innermost last (used to resolve `%` insets on `position: sticky`).
    scrollports: Vec<(f32, f32)>,
    /// (min-content, max-content) widths already computed, by box address.
    intrinsic_cache: slop_style::values::FastMap<*const BlockBox, (f32, f32)>,
    /// Context-keyed intrinsic cache when `inline_ch` or `abs_forced_h` is set.
    intrinsic_cache_ctx: slop_style::values::FastMap<(*const BlockBox, u64, u64), (f32, f32)>,
    /// Nesting depth of throwaway measure passes (`mark()` → layout → `rewind()`).
    /// When non-zero, display items, hit-test boxes, links, positioned/fixed
    /// pending boxes, stickies, and scroll/overflow side tables are not emitted.
    pub(crate) measuring: u32,
    /// Per-pass cache of `layout_block` results computed during `measuring > 0`.
    pub(crate) measure_cache: slop_style::values::FastMap<block::MeasureKey, block::BlockResult>,
    /// The width (in its parent's terms) of the last box laid out across
    /// its parent's writing mode (see `orient`).
    orthogonal_width: f32,
    /// Fixed block-sizes (or max-block-sizes) of the scroll containers being
    /// laid out, tagged with whether the container is horizontal, innermost last.
    scroller_heights: Vec<(bool, f32)>,
    /// How far the central baseline is above the alphabetic one in the line
    /// being emitted (for vertical text).
    central: f32,
    /// The lines of the grid laid out last (see `grid::GridLines`).
    grid_lines: Option<grid::GridLines>,
    /// The last grid's track sizes, picked up by its container's box.
    last_grid_tracks: Option<GridTracks>,
    grid_tracks: HashMap<NodeId, GridTracks>,
    grid_areas: HashMap<NodeId, (f32, f32)>,
    /// Styles adjusted during layout (e.g. `block-step-size` margin insertion)
    /// for `getComputedStyle` resolved values.
    adjusted_styles: HashMap<NodeId, std::rc::Rc<ComputedStyle>>,
    /// What parent grids tell their subgrids, by the subgrid's children's
    /// address (see `grid::SubgridInfo`).
    subgrids: slop_style::values::FastMap<usize, grid::SubgridInfo>,
    /// What a row subgrid's items ask of the rows, for its parent.
    subgrid_heights: slop_style::values::FastMap<usize, Vec<grid::Contribution>>,
    /// The document order of the element laid out last.
    last_tree_order: u32,
    /// Absolutely positioned boxes whose containing block is a positioned
    /// inline element (its id), laid out when its lines are done.
    inline_pending: Vec<(u32, Pending<'b>)>,
    /// Positioned inline elements' first and last fragments (padding boxes).
    inline_rects: slop_style::values::FastMap<u32, ([f32; 4], [f32; 4])>,
    /// Word widths, faces and font metrics already looked up.
    text: measure::TextCache,
    /// Indices into `self.positioned` for ancestors that also contain `position: fixed`
    /// (`transform`, `perspective`, `filter`, `contain: paint/layout`).
    fixed_containing: Vec<usize>,
    /// DOM node of the block currently laying out children.
    current_block_node: Option<NodeId>,
    /// Direct parent's `(node_id, perspective_px, [origin_x, origin_y])` in document CSS px.
    parent_perspective: Option<(Option<NodeId>, f32, [f32; 2])>,
    /// Whether the direct parent is `transform-style: preserve-3d`.
    parent_preserve_3d: bool,
    /// Whether the direct parent is `transform-style: preserve-3d` with `backface-visibility: hidden`.
    parent_preserve_3d_bf_hidden: bool,
    /// Set for an abspos/fixedpos child of a `preserve-3d` containing block whose DOM parent
    /// is NOT the containing block (flattened out of the 3D rendering context per CSS Transforms 2 §6.1).
    flatten_abs_in_3d: bool,
    /// Definite column height of the nearest enclosing multicol container, if any.
    multicol_col_h: Option<f32>,
    /// Whether we are collecting fragmentation hints for an enclosing multicol segment.
    multicol_collecting: bool,
    /// Forced column-break Y coordinates in the current multicol segment.
    multicol_forced_breaks: Vec<f32>,
    /// `(start_y, end_y)` intervals of `break-inside: avoid` / Class B avoid-break ranges.
    multicol_avoid: Vec<(f32, f32)>,
    /// `(start_y, end_y)` intervals of monolithic boxes (replaced, `overflow != visible`, `contain: size|layout`, `inline-block`).
    multicol_monolithic: Vec<(f32, f32)>,
    /// Line-box groups for `orphans` / `widows` enforcement.
    multicol_lines: Vec<FragLineGroup>,
    /// Boxes with `box-decoration-break: clone`.
    multicol_clones: Vec<FragCloneBox>,
    /// Tables with repeatable `thead` / `tfoot`.
    multicol_table_repeats: Vec<FragTableRepeat>,
    /// Out-of-flow item/box ranges laid out inside the current multicol segment.
    multicol_oof_ranges: Vec<FragOofRange>,
    /// Deferred `position: relative` visual offsets inside the current multicol segment.
    multicol_rel_offsets: Vec<FragRelOffset>,
}

impl<'b> Engine<'_, 'b> {
    fn font(&mut self, s: &ComputedStyle) -> FontKey {
        self.text.key(self.fonts, &s.font_family, s.is_bold(), s.italic)
    }

    /// The width `text` is drawn with in `font` at `size` px.
    fn measure(&mut self, font: FontKey, text: &str, size: f32) -> f32 {
        self.text.measure(self.fonts, font, text, size)
    }

    fn measure_styled(&mut self, font: FontKey, text: &str, style: &ComputedStyle) -> f32 {
        self.text.measure_with_style(self.fonts, font, text, style)
    }

    fn advance(&mut self, font: FontKey, c: char, size: f32) -> f32 {
        self.text.advance(self.fonts, font, c, size)
    }

    fn v_metrics(&mut self, font: FontKey, size: f32) -> slop_font::VMetrics {
        self.text.v_metrics(self.fonts, font, size)
    }

    fn v_metrics_styled(&mut self, font: FontKey, style: &ComputedStyle) -> slop_font::VMetrics {
        self.text.v_metrics_with_style(self.fonts, font, style)
    }

    fn text_box_metrics_styled(&mut self, font: FontKey, style: &ComputedStyle) -> slop_font::TextBoxMetrics {
        self.text.text_box_metrics_with_style(self.fonts, font, style)
    }

    fn push_rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: Color, opacity: f32) {
        if self.measuring > 0 {
            return;
        }
        if c.is_visible() && w > 0.0 && h > 0.0 && opacity > 0.0 {
            self.items.push(DisplayItem::Rect { x, y, w, h, color: rgb(c), alpha: alpha(c, opacity), node: None });
        }
    }

    /// Emit a box's borders; returns the item's index if it has any.
    /// `outline`: a border drawn outside the border box (plus its offset).
    fn outline(&mut self, s: &ComputedStyle, x: f32, y: f32, w: f32, h: f32) {
        if self.measuring > 0 {
            return;
        }
        let Some((width, color, raw_offset)) = s.outline.filter(|_| s.visible && s.paint_opacity > 0.0) else { return };
        // CSS UI 4 §3.4: `outline-offset: inset` places the outline flush inside the border box.
        let offset = if s.outline_offset_inset { -width } else { raw_offset };
        let grow = offset + width;
        // CSS UI 4 §3.4: negative `outline-offset` must not shrink the outer width or height
        // below `2 * outline-width`, clamped independently on each axis around the box center.
        let ow = (w + 2.0 * grow).max(2.0 * width);
        let oh = (h + 2.0 * grow).max(2.0 * width);
        let ox = x + (w - ow) / 2.0;
        let oy = y + (h - oh) / 2.0;
        let c = (rgb(color), alpha(color, s.paint_opacity));
        let radii = radii(s, w, h).map(|r| if r > 0.0 { (r + grow).max(0.0) } else { 0.0 });
        self.items.push(DisplayItem::Border { x: ox, y: oy, w: ow, h: oh, widths: [width; 4], colors: [c; 4], radii, corner_shape: s.corner_shape, node: None });
    }

    fn borders(&mut self, s: &ComputedStyle, x: f32, y: f32, w: f32, h: f32) -> Option<usize> {
        self.borders_for(None, s, x, y, w, h)
    }

    fn borders_for(&mut self, node: Option<NodeId>, s: &ComputedStyle, x: f32, y: f32, w: f32, h: f32) -> Option<usize> {
        if self.measuring > 0 {
            return None;
        }
        let keep_hidden_placeholder = node.is_some() && s.transition_raw.is_some();
        if !s.visible || (s.paint_opacity <= 0.0 && !keep_hidden_placeholder) {
            return None;
        }
        // CSS Backgrounds 3 §6.1: when `border-image-source` is a usable image
        // or gradient, draw the border image in place of the border styles.
        if let Some(bi) = &s.border_image {
            let usable = match self.resolve_bg_image(&bi.source) {
                BgImage::None => false,
                BgImage::Url(u) => self.backgrounds.contains_key(u),
                BgImage::Gradient(_) => true,
                BgImage::Fallback(_) => false,
            };
            if usable {
                if s.paint_opacity <= 0.0 {
                    return None;
                }
                let a = (s.paint_opacity * 255.0).round().clamp(0.0, 255.0) as u8;
                self.items.push(DisplayItem::BorderImage(Box::new(BorderImageItem {
                    x,
                    y,
                    w,
                    h,
                    border_widths: s.border_width,
                    style: (**bi).clone(),
                    alpha: a,
                })));
                return Some(self.items.len() - 1);
            }
        }
        if s.border_width == [0.0; 4] {
            return None;
        }
        let color = |i: usize| {
            let c = s.border_color(i);
            (rgb(c), alpha(c, s.paint_opacity))
        };
        let radii = radii(s, w, h);
        self.items.push(DisplayItem::Border { x, y, w, h, widths: s.border_width, colors: [color(0), color(1), color(2), color(3)], radii, corner_shape: s.corner_shape, node });
        Some(self.items.len() - 1)
    }

    /// A box's background colour, rounded if it has radii. Returns its index.
    fn background(&mut self, s: &ComputedStyle, color: Color, x: f32, y: f32, w: f32, h: f32) -> Option<usize> {
        self.background_for(None, s, color, x, y, w, h)
    }

    fn background_for(&mut self, node: Option<NodeId>, s: &ComputedStyle, color: Color, x: f32, y: f32, w: f32, h: f32) -> Option<usize> {
        if self.measuring > 0 {
            return None;
        }
        // A masked box's colour shows only through its mask: the caller
        // leaves it out when the `Backgrounds` item paints it masked.
        let keep_hidden_placeholder = node.is_some() && s.transition_raw.is_some();
        if !color.is_visible() || !s.visible || (s.paint_opacity <= 0.0 && !keep_hidden_placeholder) {
            return None;
        }
        let radii = radii(s, w, h);
        let (color, alpha) = (rgb(color), alpha(color, s.paint_opacity));
        self.items.push(if radii == [0.0; 4] {
            DisplayItem::Rect { x, y, w, h, color, alpha, node }
        } else {
            DisplayItem::RoundRect { x, y, w, h, radii, corner_shape: s.corner_shape, color, alpha, node }
        });
        Some(self.items.len() - 1)
    }

    /// A box's outer shadows, bottom one first. Returns the range of their indices.
    fn shadows(&mut self, s: &ComputedStyle, x: f32, y: f32, w: f32, h: f32) -> std::ops::Range<usize> {
        let start = self.items.len();
        if self.measuring > 0 {
            return start..start;
        }
        if s.visible && s.paint_opacity > 0.0 {
            let radii = radii(s, w, h);
            for sh in s.box_shadow.iter().rev().filter(|sh| !sh.inset && sh.color.is_visible()) {
                self.items.push(DisplayItem::Shadow {
                    x,
                    y,
                    w,
                    h,
                    dx: sh.x,
                    dy: sh.y,
                    blur: sh.blur,
                    spread: sh.spread,
                    radii,
                    corner_shape: s.corner_shape,
                    color: rgb(sh.color),
                    alpha: alpha(sh.color, s.paint_opacity),
                    inset: false,
                });
            }
        }
        start..self.items.len()
    }

    /// A box's inset shadows, bottom one first, clipped to the padding box.
    /// Painted above the background and below the border and content (CSS Backgrounds 3 §7.1).
    fn inset_shadows(&mut self, s: &ComputedStyle, x: f32, y: f32, w: f32, h: f32, bw: [f32; 4]) -> std::ops::Range<usize> {
        let start = self.items.len();
        if self.measuring > 0 {
            return start..start;
        }
        if s.visible && s.paint_opacity > 0.0 {
            let inner_r = inner_radii(radii(s, w, h), bw);
            let px = x + bw[3];
            let py = y + bw[0];
            let pw = (w - bw[1] - bw[3]).max(0.0);
            let ph = (h - bw[0] - bw[2]).max(0.0);
            for sh in s.box_shadow.iter().rev().filter(|sh| sh.inset && sh.color.is_visible()) {
                self.items.push(DisplayItem::Shadow {
                    x: px,
                    y: py,
                    w: pw,
                    h: ph,
                    dx: sh.x,
                    dy: sh.y,
                    blur: sh.blur,
                    spread: sh.spread,
                    radii: inner_r,
                    corner_shape: s.corner_shape,
                    color: rgb(sh.color),
                    alpha: alpha(sh.color, s.paint_opacity),
                    inset: true,
                });
            }
        }
        start..self.items.len()
    }

    /// A positioned box begins: hit areas from here on are in it. With
    /// `context` it is a stacking context (it has a `z-index`, or is fixed
    /// or transformed): a level of its own. Without, it is painted in the
    /// context around it at level 0, and so are the positioned boxes in
    /// it: they take its place in the stack rather than nest under it
    /// (CSS 2.1 9.9.1). Returns what to put back with [`Engine::leave_layer`].
    fn enter_layer(&mut self, z: i32, node: Option<NodeId>, context: bool) -> (std::sync::Arc<Vec<(i32, u32)>>, bool) {
        self.layer += 1;
        // (A box without a node is generated content: it goes with what is around it.)
        let order = node.and_then(|n| self.tree_order.get(n).copied()).unwrap_or_else(|| self.stack.last().map_or(0, |l| l.1));
        let mut inner = (*self.stack).clone();
        if self.stack_tail_auto {
            inner.pop();
        }
        inner.push((if context { z } else { 0 }, order));
        (std::mem::replace(&mut self.stack, std::sync::Arc::new(inner)), std::mem::replace(&mut self.stack_tail_auto, !context))
    }

    fn leave_layer(&mut self, outer: (std::sync::Arc<Vec<(i32, u32)>>, bool)) {
        self.layer -= 1;
        (self.stack, self.stack_tail_auto) = outer;
    }

    /// A box's number among positioned layers: its place in the document,
    /// or `fallback` (when layout came to it) for a box without a node.
    fn layer_order(&self, node: Option<NodeId>, fallback: u32) -> u32 {
        node.and_then(|n| self.tree_order.get(n).copied()).unwrap_or(fallback)
    }

    fn push_link(&mut self, x: f32, y: f32, w: f32, h: f32, node: NodeId) {
        if self.measuring > 0 {
            return;
        }
        self.links.push(LinkArea { x, y, w, h, unclipped: [x, y, w, h], node, hit: true, layer: self.layer, stack: self.stack.clone(), at: self.items.len(), fragment: false, transform: None, clips: None, own_radii: None });
    }

    /// Register an element's box for hit testing.
    fn push_box(&mut self, x: f32, y: f32, w: f32, h: f32, node: NodeId, hit: bool) {
        if self.measuring > 0 {
            return;
        }
        self.boxes.push(LinkArea { x, y, w, h, unclipped: [x, y, w, h], node, hit, layer: self.layer, stack: self.stack.clone(), at: self.items.len(), fragment: false, transform: None, clips: None, own_radii: None });
    }

    /// Register one line's part of an inline element, for its geometry
    /// (`getBoundingClientRect`, `offsetWidth`) and hit testing.
    fn push_fragment(&mut self, x: f32, y: f32, w: f32, h: f32, node: NodeId, hit: bool) {
        if self.measuring > 0 {
            return;
        }
        self.boxes.push(LinkArea { x, y, w, h, unclipped: [x, y, w, h], node, hit, layer: self.layer, stack: self.stack.clone(), at: self.items.len(), fragment: true, transform: None, clips: None, own_radii: None });
    }

    fn mark(&self) -> Mark {
        Mark {
            items: self.items.len(),
            links: self.links.len(),
            boxes: self.boxes.len(),
            pending: self.positioned.last().map_or(0, Vec::len),
            fixed: self.fixed.len(),
            fbreaks: self.multicol_forced_breaks.len(),
            avoids: self.multicol_avoid.len(),
            monos: self.multicol_monolithic.len(),
            flines: self.multicol_lines.len(),
            clones: self.multicol_clones.len(),
            trepeats: self.multicol_table_repeats.len(),
            oofs: self.multicol_oof_ranges.len(),
            reloffsets: self.multicol_rel_offsets.len(),
        }
    }

    pub(crate) fn take_frag_data(&mut self) -> FragData {
        FragData {
            forced_breaks: std::mem::take(&mut self.multicol_forced_breaks),
            avoid_ranges: std::mem::take(&mut self.multicol_avoid),
            monolithic: std::mem::take(&mut self.multicol_monolithic),
            lines: std::mem::take(&mut self.multicol_lines),
            clones: std::mem::take(&mut self.multicol_clones),
            table_repeats: std::mem::take(&mut self.multicol_table_repeats),
            oof_ranges: std::mem::take(&mut self.multicol_oof_ranges),
            rel_offsets: std::mem::take(&mut self.multicol_rel_offsets),
        }
    }

    pub(crate) fn restore_frag_data(&mut self, data: FragData) {
        self.multicol_forced_breaks = data.forced_breaks;
        self.multicol_avoid = data.avoid_ranges;
        self.multicol_monolithic = data.monolithic;
        self.multicol_lines = data.lines;
        self.multicol_clones = data.clones;
        self.multicol_table_repeats = data.table_repeats;
        self.multicol_oof_ranges = data.oof_ranges;
        self.multicol_rel_offsets = data.rel_offsets;
    }

    pub(crate) fn clear_frag_data(&mut self) {
        self.multicol_forced_breaks.clear();
        self.multicol_avoid.clear();
        self.multicol_monolithic.clear();
        self.multicol_lines.clear();
        self.multicol_clones.clear();
        self.multicol_table_repeats.clear();
        self.multicol_oof_ranges.clear();
        self.multicol_rel_offsets.clear();
    }

    /// Distribute content laid out in one column over multi-column boxes,
    /// honoring `column-fill`, definite-height overflow columns, forced column
    /// breaks, `break-before`/`break-after`/`break-inside: avoid`, `orphans`/
    /// `widows`, monolithic boxes, margin truncation at unforced breaks,
    /// `box-decoration-break: slice | clone`, repeated `thead`/`tfoot`,
    /// RTL column order, and `column-rule-*`.
    /// Returns the height of the tallest column in this segment.
    #[allow(clippy::too_many_arguments)]
    fn balance_columns(
        &mut self,
        from: Mark,
        cx: f32,
        top: f32,
        height: f32,
        n: u32,
        col_w: f32,
        gap: f32,
        definite: Option<f32>,
        force_balance: bool,
        skip_gap_rules: bool,
        s: &ComputedStyle,
        frag: &FragData,
    ) -> f32 {
        let n = n.max(1);
        let step = col_w + gap;
        let extent = |item: &DisplayItem| -> Option<(f32, f32)> {
            Some(match item {
                DisplayItem::Rect { y, h, .. }
                | DisplayItem::RoundRect { y, h, .. }
                | DisplayItem::Shadow { y, h, .. }
                | DisplayItem::Border { y, h, .. }
                | DisplayItem::Image { y, h, .. }
                | DisplayItem::Svg { y, h, .. }
                | DisplayItem::Picture { y, h, .. }
                | DisplayItem::Gradient { y, h, .. }
                | DisplayItem::GapRule { y, h, .. }
                | DisplayItem::PushClip { y, h, .. } => (*y, y + h),
                DisplayItem::Text { baseline, size, .. } => (baseline - size * 0.8, baseline + size * 0.3),
                DisplayItem::Backgrounds { paint, .. } => (paint[1], paint[1] + paint[3]),
                DisplayItem::BorderImage(bi) => {
                    let a = bi.area();
                    (a[1], a[1] + a[3])
                }
                DisplayItem::PushTransform(t) => (t.bounds[1], t.bounds[1] + t.bounds[3]),
                _ => return None,
            })
        };
        let mut end_y = top + height;
        if definite.is_some() {
            let mut max_item_y1 = end_y;
            for item in &self.items[from.items..] {
                if matches!(item, DisplayItem::PushClip { .. }) {
                    continue;
                }
                if let Some((_, y1)) = extent(item) {
                    if y1.is_finite() && y1 < top + 100_000.0 {
                        max_item_y1 = max_item_y1.max(y1);
                    }
                }
            }
            end_y = max_item_y1;
        }
        let eff_height = (end_y - top).max(height);
        let mut fbreaks: Vec<f32> = frag
            .forced_breaks
            .iter()
            .copied()
            .filter(|&y| y > top + 0.5 && y < end_y - 0.5)
            .collect();
        fbreaks.sort_by(|a, b| a.total_cmp(b));
        fbreaks.dedup_by(|a, b| (*a - *b).abs() < 0.5);

        fn compute_col_starts(
            top: f32,
            end_y: f32,
            target_h: f32,
            n: u32,
            allow_overflow: bool,
            fbreaks: &[f32],
            frag: &FragData,
        ) -> (Vec<f32>, Vec<bool>) {
            let mut col_starts = vec![top];
            let mut col_is_forced = vec![false];
            let mut cur_start = top;
            let mut fb_idx = 0usize;
            while cur_start < end_y - 0.5 && col_starts.len() < 1000 {
                if !allow_overflow && col_starts.len() >= n as usize {
                    break;
                }
                while fb_idx < fbreaks.len() && fbreaks[fb_idx] <= cur_start + 0.5 {
                    fb_idx += 1;
                }
                // Account for cloned block-start decorations and repeated table
                // headers that occupy space at the top of continuation columns.
                let mut col_budget = target_h;
                if cur_start > top + 0.5 {
                    let mut top_overhead = 0.0f32;
                    for cb in &frag.clones {
                        if !cb.border_box_definite && cb.y0 < cur_start - 0.5 && cb.y1 > cur_start + 0.5 {
                            top_overhead += cb.v_top;
                        }
                    }
                    for tr in &frag.table_repeats {
                        if tr.table_y0 < cur_start - 0.5 && tr.table_y1 > cur_start + 0.5 {
                            if let Some((_, _, hy0, hy1)) = tr.header {
                                let hh = hy1 - hy0;
                                if hh > 0.0 && hh < target_h * 0.5 {
                                    top_overhead += hh;
                                }
                            }
                        }
                    }
                    if top_overhead > 0.0 && top_overhead < target_h - 1.0 {
                        col_budget = (target_h - top_overhead).max(1.0);
                    }
                }
                let mut natural_next = cur_start + col_budget;
                // Reserve space at the bottom of the column for cloned block-end
                // decorations or repeated table footers if the break lands inside them.
                {
                    let mut bot_overhead = 0.0f32;
                    for cb in &frag.clones {
                        if !cb.border_box_definite && cb.y0 < natural_next - 0.5 && cb.y1 > natural_next + 0.5 {
                            bot_overhead += cb.v_bot;
                        }
                    }
                    for tr in &frag.table_repeats {
                        if tr.table_y0 < natural_next - 0.5 && tr.table_y1 > natural_next + 0.5 {
                            if let Some((_, _, fy0, fy1)) = tr.footer {
                                let fh = fy1 - fy0;
                                if fh > 0.0 && fh < target_h * 0.5 && natural_next < fy0 - 0.5 {
                                    bot_overhead += fh;
                                }
                            }
                        }
                    }
                    if bot_overhead > 0.0 && natural_next - bot_overhead > cur_start + 0.5 {
                        natural_next -= bot_overhead;
                    }
                }
                if fb_idx < fbreaks.len() && fbreaks[fb_idx] <= natural_next + 0.5 {
                    let next_start = fbreaks[fb_idx];
                    fb_idx += 1;
                    col_starts.push(next_start);
                    col_is_forced.push(true);
                    cur_start = next_start;
                    continue;
                }
                if natural_next >= end_y - 0.5 {
                    if fb_idx < fbreaks.len() {
                        let next_start = fbreaks[fb_idx];
                        fb_idx += 1;
                        col_starts.push(next_start);
                        col_is_forced.push(true);
                        cur_start = next_start;
                        continue;
                    }
                    break;
                }
                let mut next_start = natural_next;
                for _ in 0..8 {
                    let prev = next_start;
                    // 1. Enforce line-box atomicity and `orphans` / `widows` (CSS Break 3 §3.3).
                    for lg in &frag.lines {
                        if lg.lines.is_empty()
                            || lg.lines[0].0 >= next_start - 0.5
                            || lg.lines[lg.lines.len() - 1].1 <= cur_start + 0.5
                        {
                            continue;
                        }
                        let first_in_col = lg
                            .lines
                            .iter()
                            .position(|&(_, y1)| y1 > cur_start + 0.5)
                            .unwrap_or(lg.lines.len());
                        if first_in_col >= lg.lines.len() {
                            continue;
                        }
                        let split_idx = lg.lines[first_in_col..]
                            .iter()
                            .position(|&(_, y1)| y1 > next_start + 0.5)
                            .map(|o| first_in_col + o)
                            .unwrap_or(lg.lines.len());
                        if split_idx >= lg.lines.len() {
                            continue;
                        }
                        if split_idx == first_in_col {
                            let cand = lg.lines[first_in_col].0;
                            if cand > cur_start + 0.5 {
                                next_start = next_start.min(cand);
                            }
                            continue;
                        }
                        let before = split_idx - first_in_col;
                        let after = lg.lines.len() - split_idx;
                        let orphans = (lg.orphans as usize).max(1);
                        let widows = (lg.widows as usize).max(1);
                        let mut chosen_idx = split_idx;
                        if after < widows {
                            let needed = lg.lines.len().saturating_sub(widows);
                            if needed >= first_in_col + orphans {
                                chosen_idx = needed;
                            } else if lg.lines[first_in_col].0 > cur_start + 0.5 {
                                chosen_idx = first_in_col;
                            }
                        } else if before < orphans && lg.lines[first_in_col].0 > cur_start + 0.5 {
                            chosen_idx = first_in_col;
                        }
                        let cand = lg.lines[chosen_idx].0;
                        if cand > cur_start + 0.5 {
                            next_start = next_start.min(cand);
                        }
                    }
                    // 2. Respect `break-inside: avoid`, Class B avoid ranges, and monolithic boxes.
                    for &(ay0, ay1) in frag.avoid_ranges.iter().chain(&frag.monolithic) {
                        if ay0 > cur_start + 0.5
                            && ay0 < next_start - 0.5
                            && ay1 > next_start + 0.5
                            && (ay1 - ay0) <= col_budget + 0.5
                        {
                            next_start = next_start.min(ay0);
                        }
                    }
                    if (next_start - prev).abs() < 0.01 {
                        break;
                    }
                }
                if next_start <= cur_start + 0.5 {
                    next_start = natural_next.max(cur_start + 1.0);
                }
                col_starts.push(next_start);
                col_is_forced.push(false);
                cur_start = next_start;
            }
            (col_starts, col_is_forced)
        }

        let fill_auto = s.column_fill == 1 && !force_balance && definite.is_some();
        let (target_h, allow_overflow) = if fill_auto {
            (definite.unwrap().max(1.0), true)
        } else {
            if definite.is_none() && n == 1 && fbreaks.is_empty() {
                return height;
            }
            // Minimum balanced column height is at least the tallest unbreakable
            // line box, orphans/widows line span, monolithic box, or avoid-break
            // range (capped by `definite`).
            let cap = definite.unwrap_or(eff_height).max(1.0);
            let mut max_unbreakable = 0.0f32;
            for lg in &frag.lines {
                for &(ly0, ly1) in &lg.lines {
                    if ly1 > top && ly0 < end_y {
                        max_unbreakable = max_unbreakable.max(ly1 - ly0);
                    }
                }
                let count = lg.lines.len();
                if count > 1 {
                    let orphans = (lg.orphans as usize).max(1).min(count);
                    let widows = (lg.widows as usize).max(1).min(count);
                    let check_span = |a: usize, b: usize, max_u: &mut f32| {
                        let sy0 = lg.lines[a].0;
                        let sy1 = lg.lines[b].1;
                        let h = sy1 - sy0;
                        if sy1 > top && sy0 < end_y && h <= cap + 0.5 {
                            *max_u = max_u.max(h);
                        }
                    };
                    if count < orphans + widows {
                        check_span(0, count - 1, &mut max_unbreakable);
                    } else {
                        check_span(0, orphans - 1, &mut max_unbreakable);
                        check_span(count - widows, count - 1, &mut max_unbreakable);
                    }
                }
            }
            for &(my0, my1) in frag.monolithic.iter().chain(&frag.avoid_ranges) {
                let h = my1 - my0;
                if my1 > top && my0 < end_y && h <= cap + 0.5 {
                    max_unbreakable = max_unbreakable.max(h);
                }
            }
            if definite.is_none() && fbreaks.len() >= n as usize {
                // Forced breaks already create >= n+1 segments; keep each intact.
                let mut prev = top;
                let mut max_seg = 1.0f32;
                for &fb in &fbreaks {
                    max_seg = max_seg.max(fb - prev);
                    prev = fb;
                }
                max_seg = max_seg.max(end_y - prev);
                (max_seg.max(max_unbreakable).max(1.0), true)
            } else if definite.is_none() && fbreaks.len() + 1 == n as usize {
                let mut prev = top;
                let mut max_seg = 1.0f32;
                for &fb in &fbreaks {
                    max_seg = max_seg.max(fb - prev);
                    prev = fb;
                }
                max_seg = max_seg.max(end_y - prev);
                (max_seg.max(max_unbreakable).max(1.0), true)
            } else {
                let max_cap = definite.map_or(eff_height, |d| d.min(eff_height)).max(1.0);
                let lo = (eff_height / n as f32).max(max_unbreakable).max(1.0).min(max_cap);
                let fits_in_n = |h: f32| -> bool {
                    let (cs, _) = compute_col_starts(top, end_y, h, n, true, &fbreaks, frag);
                    cs.len() <= n as usize && (end_y - *cs.last().unwrap_or(&top)) <= h + 0.5
                };
                if fits_in_n(lo) {
                    (lo, !fbreaks.is_empty())
                } else if definite.is_some() && !fits_in_n(max_cap) {
                    (definite.unwrap().max(1.0), true)
                } else {
                    let (mut a, mut b) = (lo, max_cap);
                    for _ in 0..16 {
                        let mid = 0.5 * (a + b);
                        if fits_in_n(mid) {
                            b = mid;
                        } else {
                            a = mid;
                        }
                    }
                    (b.max(1.0), !fbreaks.is_empty())
                }
            }
        };

        let (col_starts, col_is_forced) = compute_col_starts(top, end_y, target_h, n, allow_overflow, &fbreaks, frag);

        let num_cols = col_starts.len();
        let column = |y: f32| -> u32 {
            let mut k = 0usize;
            for (idx, &sy) in col_starts.iter().enumerate().skip(1) {
                if y + 0.5 >= sy {
                    k = idx;
                } else {
                    break;
                }
            }
            k as u32
        };

        let orig_end = self.items.len();
        let range = from.items..orig_end;
        // Brackets without a position go with what they bracket.
        let mut cols: Vec<Option<u32>> = self.items[range.clone()].iter().map(|i| extent(i).map(|e| column(e.0))).collect();
        let mut next = None;
        for (i, item) in self.items[range.clone()].iter().enumerate().rev() {
            if cols[i].is_some() {
                next = cols[i];
            } else if !matches!(item, DisplayItem::PopClip | DisplayItem::PopLayer | DisplayItem::PopSticky | DisplayItem::PushScroll { .. } | DisplayItem::PopScroll | DisplayItem::PopTransform) {
                cols[i] = next;
            }
        }
        let mut prev = Some(0);
        for c in cols.iter_mut() {
            if c.is_none() {
                *c = prev;
            }
            prev = *c;
        }
        // Snapshot repeatable table headers/footers before items are mutated.
        let repeat_snapshots: Vec<(usize, usize, Option<(Vec<DisplayItem>, f32, f32)>, Option<(Vec<DisplayItem>, f32, f32)>)> = frag
            .table_repeats
            .iter()
            .filter_map(|tr| {
                let tk0 = (column(tr.table_y0) as usize).min(num_cols - 1);
                let tk1 = (column((tr.table_y1 - 0.5).max(tr.table_y0)) as usize).min(num_cols - 1);
                if tk1 <= tk0 {
                    return None;
                }
                let hdr = tr.header.and_then(|(hs, he, hy0, hy1)| {
                    let hh = hy1 - hy0;
                    (hh > 0.0 && hh < target_h * 0.5 && hs >= from.items && he <= orig_end && hs < he)
                        .then(|| (self.items[hs..he].to_vec(), hy0, hy1))
                });
                let ftr = tr.footer.and_then(|(fs, fe, fy0, fy1)| {
                    let fh = fy1 - fy0;
                    (fh > 0.0 && fh < target_h * 0.5 && fs >= from.items && fe <= orig_end && fs < fe)
                        .then(|| (self.items[fs..fe].to_vec(), fy0, fy1))
                });
                if hdr.is_some() || ftr.is_some() {
                    Some((tk0, tk1, hdr, ftr))
                } else {
                    None
                }
            })
            .collect();

        // Determine per-column lift (CSS Break 3 §5.2):
        // - Column 0 preserves its leading margin (`lift[0] = 0.0`).
        // - Forced breaks preserve the leading margin after the break (`lift[k] = col_starts[k] - top`).
        // - Unforced breaks truncate the leading margin after the break to 0
        //   (`lift[k] = min(y - top)` of content starting in column `k`, or `col_starts[k] - top`
        //   if an item is sliced across `col_starts[k]`).
        let mut lift = vec![f32::INFINITY; num_cols];
        let mut occupied = vec![false; num_cols];
        lift[0] = 0.0;
        for k in 1..num_cols {
            if col_is_forced[k] {
                lift[k] = col_starts[k] - top;
            }
        }
        let is_monolithic_item = |y0: f32, y1: f32| -> bool {
            frag.monolithic.iter().any(|&(my0, my1)| y0 >= my0 - 0.5 && y1 <= my1 + 0.5)
        };
        let is_oof_item = |idx: usize| -> bool {
            frag.oof_ranges.iter().any(|r| idx >= r.item_start && idx < r.item_end)
        };
        let is_oof_box = |bidx: usize| -> bool {
            frag.oof_ranges.iter().any(|r| bidx >= r.box_start && bidx < r.box_end)
        };
        let is_sliceable = |item: &DisplayItem| -> bool {
            matches!(
                item,
                DisplayItem::Rect { .. }
                    | DisplayItem::RoundRect { .. }
                    | DisplayItem::Shadow { .. }
                    | DisplayItem::Border { .. }
                    | DisplayItem::Gradient { .. }
                    | DisplayItem::Backgrounds { .. }
            )
        };
        for (i, idx) in range.clone().enumerate() {
            let item = &self.items[idx];
            if matches!(item, DisplayItem::PushClip { .. }) {
                continue;
            }
            if let Some((y0, y1)) = extent(item) {
                let k0 = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                let k1 = if y1 > y0 + 0.5 && is_sliceable(item) && !is_monolithic_item(y0, y1) {
                    (column(y1 - 0.5) as usize).min(num_cols - 1).max(k0)
                } else {
                    k0
                };
                for k in k0..=k1 {
                    occupied[k] = true;
                    if k > 0 && !col_is_forced[k] {
                        let sy0 = if k == k0 && !is_oof_item(idx) { y0 } else { col_starts[k] };
                        lift[k] = lift[k].min(sy0 - top);
                    }
                }
            }
        }
        // Also mark columns occupied and compute unforced-break lifts from laid-out
        // element boxes and line boxes (covers transparent boxes and `<br>` lines).
        for (bi, b) in self.boxes[from.boxes..].iter().enumerate() {
            let bidx = from.boxes + bi;
            if b.h > 0.0 {
                let k0 = (column(b.y) as usize).min(num_cols - 1);
                let k1 = (column((b.y + b.h - 0.5).max(b.y)) as usize).min(num_cols - 1).max(k0);
                for k in k0..=k1 {
                    occupied[k] = true;
                    if k > 0 && !col_is_forced[k] {
                        let sy0 = if k == k0 && !is_oof_box(bidx) { b.y } else { col_starts[k] };
                        lift[k] = lift[k].min(sy0 - top);
                    }
                }
            }
        }
        for lg in &frag.lines {
            for &(ly0, ly1) in &lg.lines {
                if ly1 > ly0 {
                    let k = (column(ly0) as usize).min(num_cols - 1);
                    occupied[k] = true;
                    if k > 0 && !col_is_forced[k] {
                        lift[k] = lift[k].min(ly0 - top);
                    }
                }
            }
        }
        for (k, l) in lift.iter_mut().enumerate() {
            if !l.is_finite() {
                *l = col_starts[k] - top;
            }
        }

        // Per-column extra top shift for cloned block-start decorations and repeated headers.
        let mut clone_top_pad = vec![0.0f32; num_cols];
        let mut table_head_shift = vec![0.0f32; num_cols];
        for k in 1..num_cols {
            let cs = col_starts[k];
            for cb in &frag.clones {
                if !cb.border_box_definite && cb.y0 < cs - 0.5 && cb.y1 > cs + 0.5 {
                    clone_top_pad[k] += cb.v_top;
                }
            }
            for (tk0, tk1, hdr, _) in &repeat_snapshots {
                if k > *tk0 && k <= *tk1 {
                    if let Some((_, hy0, hy1)) = hdr {
                        table_head_shift[k] += hy1 - hy0;
                    }
                }
            }
        }

        let rtl = s.direction.is_rtl();
        // CSS Multicol 2: multi-row column wrapping when `column-wrap: wrap`
        // (or `column-wrap: auto` with definite `column-height`).
        let wrap_rows = (s.column_wrap == 2 || (s.column_wrap == 0 && s.column_height.is_some())) && num_cols > n as usize;
        let row_gap = if s.row_gap_normal { 0.0 } else { s.row_gap.resolve(0.0).max(0.0) };
        let row_step = definite.unwrap_or(target_h) + row_gap;
        let col_dx = |k: usize| -> f32 {
            let col_in_row = if wrap_rows { k % n as usize } else { k };
            if rtl {
                (n as f32 - 1.0 - col_in_row as f32) * step
            } else {
                col_in_row as f32 * step
            }
        };
        let col_row_y = |k: usize| -> f32 {
            if wrap_rows { (k / n as usize) as f32 * row_step } else { 0.0 }
        };
        let col_y_shift = |k: usize| -> f32 {
            -lift[k] + clone_top_pad[k] + table_head_shift[k] + col_row_y(k)
        };
        let clone_owner = |idx: usize| -> Option<&FragCloneBox> {
            frag.clones.iter().find(|cb| {
                cb.own_items.contains(&Some(idx))
                    || (idx >= cb.shadow_range.0 && idx < cb.shadow_range.1)
                    || (idx >= cb.inset_shadow_range.0 && idx < cb.inset_shadow_range.1)
            })
        };
        let rel_shift_item = |idx: usize| -> (f32, f32) {
            let mut rx = 0.0f32;
            let mut ry = 0.0f32;
            for ro in &frag.rel_offsets {
                if idx >= ro.item_start && idx < ro.item_end {
                    rx += ro.dx;
                    ry += ro.dy;
                }
            }
            (rx, ry)
        };

        let mut tallest = 0.0f32;
        let mut col_bottom = vec![top; num_cols];
        // Check if any item actually needs slicing, clip fragmentation, or table header/footer repetition.
        let needs_rebuild = !repeat_snapshots.is_empty()
            || (num_cols > 1 && self.items[range.clone()].iter().any(|i| matches!(i, DisplayItem::PushClip { .. })))
            || range.clone().enumerate().any(|(i, idx)| {
                let item = &self.items[idx];
                if let Some((y0, y1)) = extent(item) {
                    if y1 > y0 + 0.5 && is_sliceable(item) && !is_monolithic_item(y0, y1) {
                        let k0 = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                        let k1 = (column(y1 - 0.5) as usize).min(num_cols - 1);
                        return k1 > k0;
                    }
                }
                false
            });

        if !needs_rebuild {
            for (i, idx) in range.enumerate() {
                let k = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                let dy = col_y_shift(k);
                if let Some((_, bottom)) = extent(&self.items[idx]) {
                    let b = bottom + dy;
                    tallest = tallest.max(b - top);
                    col_bottom[k] = col_bottom[k].max(b);
                }
                let (rdx, rdy) = rel_shift_item(idx);
                let dx = col_dx(k) + rdx;
                let total_dy = dy + rdy;
                if dx != 0.0 || total_dy != 0.0 {
                    self.items[idx].translate(dx, total_dy);
                }
            }
        } else {
            let mut new_items = Vec::with_capacity(orig_end - from.items + 16);
            // Track active `PushClip` stack so clips fragment per column instead
            // of clipping continuation columns to column 0's clip rect.
            let mut clip_stack: Vec<(usize, f32, f32, f32, f32, [f32; 4], [f32; 4], bool)> = Vec::new();
            let mut emitted_depth: usize = 0;
            let mut emitted_col: Option<usize> = None;
            fn flush_clips(new_items: &mut Vec<DisplayItem>, emitted_depth: &mut usize, emitted_col: &mut Option<usize>) {
                for _ in 0..*emitted_depth {
                    new_items.push(DisplayItem::PopClip);
                }
                *emitted_depth = 0;
                *emitted_col = None;
            }
            for (i, idx) in range.enumerate() {
                let item = self.items[idx].clone();
                if let DisplayItem::PushClip { x, y, w, h, radii, corner_shape, positioned } = item {
                    clip_stack.push((idx, x, y, w, h, radii, corner_shape, positioned));
                    continue;
                }
                if matches!(item, DisplayItem::PopClip) {
                    flush_clips(&mut new_items, &mut emitted_depth, &mut emitted_col);
                    clip_stack.pop();
                    continue;
                }
                if matches!(
                    item,
                    DisplayItem::PushLayer { .. }
                        | DisplayItem::PopLayer
                        | DisplayItem::PushTransform(_)
                        | DisplayItem::PopTransform
                        | DisplayItem::PushSticky { .. }
                        | DisplayItem::PopSticky
                        | DisplayItem::PushScroll { .. }
                        | DisplayItem::PopScroll
                ) {
                    flush_clips(&mut new_items, &mut emitted_depth, &mut emitted_col);
                    let k = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                    let (rdx, rdy) = rel_shift_item(idx);
                    let dx = col_dx(k) + rdx;
                    let dy = col_y_shift(k) + rdy;
                    let mut moved = item;
                    if dx != 0.0 || dy != 0.0 {
                        moved.translate(dx, dy);
                    }
                    new_items.push(moved);
                    continue;
                }
                let ensure_clips = |k: usize,
                                    clip_stack: &[(usize, f32, f32, f32, f32, [f32; 4], [f32; 4], bool)],
                                    new_items: &mut Vec<DisplayItem>,
                                    emitted_depth: &mut usize,
                                    emitted_col: &mut Option<usize>| {
                    if clip_stack.is_empty() || (*emitted_col == Some(k) && *emitted_depth == clip_stack.len()) {
                        return;
                    }
                    flush_clips(new_items, emitted_depth, emitted_col);
                    for &(cidx, cx0, cy0, cw0, ch0, cr, cs, pos) in clip_stack {
                        let (crdx, crdy) = rel_shift_item(cidx);
                        let fx = if cw0 >= 190_000.0 { cx0 } else { cx0 + col_dx(k) + crdx };
                        let (fy, fh, fr) = if ch0 >= 190_000.0 {
                            (cy0, ch0, cr)
                        } else {
                            let ck0 = (column(cy0) as usize).min(num_cols - 1);
                            let ck1 = (column((cy0 + ch0 - 0.5).max(cy0)) as usize).min(num_cols - 1).max(ck0);
                            let col_top = col_starts[k];
                            let col_bot = if k + 1 < num_cols { col_starts[k + 1] } else { end_y.max(cy0 + ch0) };
                            let sy0 = cy0.max(col_top);
                            let sy1 = (cy0 + ch0).min(col_bot);
                            let mut r = cr;
                            if k > ck0 {
                                r[0] = 0.0;
                                r[1] = 0.0;
                            }
                            if k < ck1 {
                                r[2] = 0.0;
                                r[3] = 0.0;
                            }
                            (sy0 + col_y_shift(k) + crdy, (sy1 - sy0).max(0.0), r)
                        };
                        new_items.push(DisplayItem::PushClip {
                            x: fx,
                            y: fy,
                            w: cw0,
                            h: fh,
                            radii: fr,
                            corner_shape: cs,
                            positioned: pos,
                        });
                    }
                    *emitted_depth = clip_stack.len();
                    *emitted_col = Some(k);
                };
                if let Some((y0, y1)) = extent(&item) {
                    let k0 = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                    let k1 = if y1 > y0 + 0.5 && is_sliceable(&item) && !is_monolithic_item(y0, y1) {
                        (column(y1 - 0.5) as usize).min(num_cols - 1).max(k0)
                    } else {
                        k0
                    };
                    let (rdx, rdy) = rel_shift_item(idx);
                    if k1 > k0 {
                        let cb_owner = clone_owner(idx);
                        for k in k0..=k1 {
                            let col_top = col_starts[k];
                            let col_bot = if k + 1 < num_cols { col_starts[k + 1] } else { end_y.max(y1) };
                            let sy0 = y0.max(col_top);
                            let sy1 = y1.min(col_bot);
                            if sy1 <= sy0 + 0.01 {
                                continue;
                            }
                            ensure_clips(k, &clip_stack, &mut new_items, &mut emitted_depth, &mut emitted_col);
                            let dx = col_dx(k) + rdx;
                            let (frag_y_base, frag_h) = if let Some(cb) = cb_owner {
                                if cb.border_box_definite {
                                    (sy0 + col_y_shift(k), sy1 - sy0)
                                } else {
                                    let extra_top = if k > k0 { cb.v_top } else { 0.0 };
                                    let extra_bot = if k < k1 { cb.v_bot } else { 0.0 };
                                    let fy = sy0 + col_y_shift(k) - extra_top;
                                    (fy, (sy1 - sy0) + extra_top + extra_bot)
                                }
                            } else {
                                let fy = sy0 + col_y_shift(k);
                                (fy, sy1 - sy0)
                            };
                            let frag_y = frag_y_base + rdy;
                            let is_clone = cb_owner.is_some();
                            let sliced = match &item {
                                DisplayItem::Rect { x, w, color, alpha, node, .. } => DisplayItem::Rect {
                                    x: x + dx,
                                    y: frag_y,
                                    w: *w,
                                    h: frag_h,
                                    color: *color,
                                    alpha: *alpha,
                                    node: *node,
                                },
                                DisplayItem::RoundRect { x, w, radii, corner_shape, color, alpha, node, .. } => {
                                    let mut r = *radii;
                                    if !is_clone {
                                        if k > k0 {
                                            r[0] = 0.0;
                                            r[1] = 0.0;
                                        }
                                        if k < k1 {
                                            r[2] = 0.0;
                                            r[3] = 0.0;
                                        }
                                    }
                                    DisplayItem::RoundRect {
                                        x: x + dx,
                                        y: frag_y,
                                        w: *w,
                                        h: frag_h,
                                        radii: r,
                                        corner_shape: *corner_shape,
                                        color: *color,
                                        alpha: *alpha,
                                        node: *node,
                                    }
                                }
                                DisplayItem::Shadow { x, w, dx: sdx, dy: sdy, blur, spread, radii, corner_shape, color, alpha, inset, .. } => {
                                    let mut r = *radii;
                                    if !is_clone {
                                        if k > k0 {
                                            r[0] = 0.0;
                                            r[1] = 0.0;
                                        }
                                        if k < k1 {
                                            r[2] = 0.0;
                                            r[3] = 0.0;
                                        }
                                    }
                                    DisplayItem::Shadow {
                                        x: x + dx,
                                        y: frag_y,
                                        w: *w,
                                        h: frag_h,
                                        dx: *sdx,
                                        dy: *sdy,
                                        blur: *blur,
                                        spread: *spread,
                                        radii: r,
                                        corner_shape: *corner_shape,
                                        color: *color,
                                        alpha: *alpha,
                                        inset: *inset,
                                    }
                                }
                                DisplayItem::Border { x, w, widths, colors, radii, corner_shape, node, .. } => {
                                    let mut bw = *widths;
                                    let mut r = *radii;
                                    if !is_clone {
                                        if k > k0 {
                                            bw[0] = 0.0;
                                            r[0] = 0.0;
                                            r[1] = 0.0;
                                        }
                                        if k < k1 {
                                            bw[2] = 0.0;
                                            r[2] = 0.0;
                                            r[3] = 0.0;
                                        }
                                    }
                                    DisplayItem::Border {
                                        x: x + dx,
                                        y: frag_y,
                                        w: *w,
                                        h: frag_h,
                                        widths: bw,
                                        colors: *colors,
                                        radii: r,
                                        corner_shape: *corner_shape,
                                        node: *node,
                                    }
                                }
                                DisplayItem::Gradient { x, w, gradient, alpha, .. } => DisplayItem::Gradient {
                                    x: x + dx,
                                    y: frag_y,
                                    w: *w,
                                    h: frag_h,
                                    gradient: gradient.clone(),
                                    alpha: *alpha,
                                },
                                DisplayItem::Backgrounds { paint, area, radii, layers, opacity, node, items, mask, edges } => {
                                    let dy = frag_y - sy0;
                                    let mut r = *radii;
                                    if !is_clone {
                                        if k > k0 {
                                            r[0] = 0.0;
                                            r[1] = 0.0;
                                        }
                                        if k < k1 {
                                            r[2] = 0.0;
                                            r[3] = 0.0;
                                        }
                                    }
                                    let mut sub = items.clone();
                                    for si in &mut sub {
                                        si.translate(dx, dy);
                                    }
                                    let frag_area = if is_clone {
                                        let top_inset = area[1] - y0;
                                        let bot_inset = y1 - (area[1] + area[3]);
                                        [area[0] + dx, frag_y + top_inset, area[2], (frag_h - top_inset - bot_inset).max(0.0)]
                                    } else {
                                        [area[0] + dx, area[1] + dy, area[2], area[3]]
                                    };
                                    DisplayItem::Backgrounds {
                                        paint: [paint[0] + dx, frag_y, paint[2], frag_h],
                                        area: frag_area,
                                        radii: r,
                                        layers: layers.clone(),
                                        opacity: *opacity,
                                        node: *node,
                                        items: sub,
                                        mask: mask.clone(),
                                        edges: *edges,
                                    }
                                }
                                _ => unreachable!(),
                            };
                            tallest = tallest.max(frag_y_base + frag_h - top);
                            col_bottom[k] = col_bottom[k].max(frag_y_base + frag_h);
                            new_items.push(sliced);
                        }
                        continue;
                    }
                    ensure_clips(k0, &clip_stack, &mut new_items, &mut emitted_depth, &mut emitted_col);
                    let dy = col_y_shift(k0);
                    let b = y1 + dy;
                    tallest = tallest.max(b - top);
                    col_bottom[k0] = col_bottom[k0].max(b);
                    let mut moved = item;
                    let dx = col_dx(k0) + rdx;
                    let total_dy = dy + rdy;
                    if dx != 0.0 || total_dy != 0.0 {
                        moved.translate(dx, total_dy);
                    }
                    new_items.push(moved);
                } else {
                    let k = (cols[i].unwrap_or(0) as usize).min(num_cols - 1);
                    ensure_clips(k, &clip_stack, &mut new_items, &mut emitted_depth, &mut emitted_col);
                    let (rdx, rdy) = rel_shift_item(idx);
                    let dx = col_dx(k) + rdx;
                    let dy = col_y_shift(k) + rdy;
                    let mut moved = item;
                    if dx != 0.0 || dy != 0.0 {
                        moved.translate(dx, dy);
                    }
                    new_items.push(moved);
                }
            }
            flush_clips(&mut new_items, &mut emitted_depth, &mut emitted_col);
            // Emit repeated `thead` on continuation columns and `tfoot` on preceding columns.
            for (tk0, tk1, hdr, ftr) in repeat_snapshots {
                if let Some((hdr_items, hy0, hy1)) = hdr {
                    let hh = hy1 - hy0;
                    for k in (tk0 + 1)..=tk1 {
                        let dx = col_dx(k);
                        let dy = top + clone_top_pad[k] + col_row_y(k) - hy0;
                        for mut hi in hdr_items.clone() {
                            hi.translate(dx, dy);
                            new_items.push(hi);
                        }
                        occupied[k] = true;
                        tallest = tallest.max(clone_top_pad[k] + col_row_y(k) + hh);
                        col_bottom[k] = col_bottom[k].max(top + clone_top_pad[k] + col_row_y(k) + hh);
                    }
                }
                if let Some((ftr_items, fy0, fy1)) = ftr {
                    let fh = fy1 - fy0;
                    for k in tk0..tk1 {
                        let dx = col_dx(k);
                        let dy = col_bottom[k] - fy0;
                        for mut fi in ftr_items.clone() {
                            fi.translate(dx, dy);
                            new_items.push(fi);
                        }
                        col_bottom[k] += fh;
                        tallest = tallest.max(col_bottom[k] - top);
                    }
                }
            }
            self.items.splice(from.items..orig_end, new_items);
        }

        // Account for non-painted element boxes and line boxes (e.g. `<br>` or
        // transparent spacers) in `tallest` before translating `self.boxes`.
        for b in &self.boxes[from.boxes..] {
            if b.h > 0.0 {
                let k0 = (column(b.y) as usize).min(num_cols - 1);
                let k1 = (column((b.y + b.h - 0.5).max(b.y)) as usize).min(num_cols - 1).max(k0);
                for k in k0..=k1 {
                    let sy1 = if k == k1 { b.y + b.h } else { col_starts[k + 1] };
                    let bot = sy1 + col_y_shift(k);
                    tallest = tallest.max(bot - top);
                }
            }
        }
        for lg in &frag.lines {
            for &(ly0, ly1) in &lg.lines {
                if ly1 > ly0 {
                    let k = (column(ly0) as usize).min(num_cols - 1);
                    let bot = ly1 + col_y_shift(k);
                    tallest = tallest.max(bot - top);
                }
            }
        }

        for (li, l) in self.links[from.links..].iter_mut().enumerate() {
            let lidx = from.links + li;
            let k = (column(l.y) as usize).min(num_cols - 1);
            let mut dx = col_dx(k);
            let mut dy = col_y_shift(k);
            for ro in &frag.rel_offsets {
                if lidx >= ro.link_start && lidx < ro.link_end {
                    dx += ro.dx;
                    dy += ro.dy;
                }
            }
            l.x += dx;
            l.y += dy;
            l.unclipped[0] += dx;
            l.unclipped[1] += dy;
        }
        for (bi, l) in self.boxes[from.boxes..].iter_mut().enumerate() {
            let bidx = from.boxes + bi;
            let k = (column(l.y) as usize).min(num_cols - 1);
            let mut dx = col_dx(k);
            let mut dy = col_y_shift(k);
            for ro in &frag.rel_offsets {
                if bidx >= ro.box_start && bidx < ro.box_end {
                    dx += ro.dx;
                    dy += ro.dy;
                }
            }
            l.x += dx;
            l.y += dy;
            l.unclipped[0] += dx;
            l.unclipped[1] += dy;
        }
        // Adjust static positions of deferred abspos and fixed descendants so
        // `position: absolute` boxes inside columns or after spanners land in
        // their true fragmented column position.
        if let Some(pending) = self.positioned.last_mut() {
            for p in &mut pending[from.pending..] {
                let k = (column(p.y) as usize).min(num_cols - 1);
                let dx = col_dx(k);
                let dy = col_y_shift(k);
                p.x += dx;
                p.y += dy;
                if let Some((ref mut area, _, _, _, _)) = p.static_align {
                    area[0] += dx;
                    area[1] += dy;
                }
            }
        }
        for p in &mut self.fixed[from.fixed..] {
            let k = (column(p.y) as usize).min(num_cols - 1);
            let dx = col_dx(k);
            let dy = col_y_shift(k);
            p.x += dx;
            p.y += dy;
            if let Some((ref mut area, _, _, _, _)) = p.static_align {
                area[0] += dx;
                area[1] += dy;
            }
        }
        let max_row_h = definite.unwrap_or(height);
        let row_h = if wrap_rows {
            tallest
        } else if !fbreaks.is_empty() || fill_auto {
            if tallest > 0.0 { tallest.min(max_row_h) } else { 0.0 }
        } else if tallest > 0.0 {
            tallest.min(max_row_h)
        } else {
            target_h.min(max_row_h)
        };
        // Paint CSS Gap Decorations / `column-rule` between columns
        // (CSS Multicol 1 §4.5 / CSS Gap Decorations 1), inserted at `from.items`
        // so rules sit above the multicol container's background/border and below column content.
        if self.measuring == 0 && !skip_gap_rules {
            let n_usize = n as usize;
            if wrap_rows {
                let num_rows = (num_cols + n_usize - 1) / n_usize;
                let r_h = definite.unwrap_or(target_h);
                let rules = gaps::multicol_gap_rules(s, cx, top, r_h, row_step, num_rows, col_w, step, n_usize, &occupied, rtl);
                if !rules.is_empty() {
                    self.splice_items(from, rules);
                }
            } else {
                let rule_h = if !force_balance {
                    definite.unwrap_or(row_h)
                } else {
                    row_h
                };
                let rules = gaps::multicol_gap_rules(s, cx, top, rule_h, 0.0, 1, col_w, step, n_usize, &occupied, rtl);
                if !rules.is_empty() {
                    self.splice_items(from, rules);
                }
            }
        }
        row_h
    }

    /// Insert `items` at `from.items` (above a container's own background/border
    /// and below its children) and adjust recorded display-list indices.
    pub(crate) fn splice_items(&mut self, from: Mark, items: Vec<DisplayItem>) {
        if items.is_empty() {
            return;
        }
        let added = items.len();
        self.items.splice(from.items..from.items, items);
        for (si, _, _) in &mut self.stickies {
            if *si >= from.items {
                *si += added;
            }
        }
        for rec in &mut self.sticky_areas {
            if rec.push_idx >= from.items {
                rec.item_start += added;
                rec.push_idx += added;
                rec.pop_idx += added;
            }
        }
        for a in self.boxes[from.boxes..].iter_mut().chain(&mut self.links[from.links..]) {
            if a.at >= from.items {
                a.at += added;
            }
        }
    }

    /// Forget everything emitted since `m`, to lay it out again.
    fn rewind(&mut self, m: Mark) {
        self.items.truncate(m.items);
        self.links.truncate(m.links);
        self.boxes.truncate(m.boxes);
        if let Some(list) = self.positioned.last_mut() {
            list.truncate(m.pending);
        }
        self.fixed.truncate(m.fixed);
        self.stickies.retain(|&(i, _, _)| i < m.items);
        self.sticky_areas.retain(|a| a.push_idx < m.items);
        self.multicol_forced_breaks.truncate(m.fbreaks);
        self.multicol_avoid.truncate(m.avoids);
        self.multicol_monolithic.truncate(m.monos);
        self.multicol_lines.truncate(m.flines);
        self.multicol_clones.truncate(m.clones);
        self.multicol_table_repeats.truncate(m.trepeats);
        self.multicol_oof_ranges.truncate(m.oofs);
        self.multicol_rel_offsets.truncate(m.reloffsets);
    }

    /// Resolve `position: sticky` insets (`top`, `bottom`, `left`, `right`)
    /// against the nearest scroll container's scrollport (or the viewport).
    /// Returns `None` if `s.position != Position::Sticky` or all 4 insets are `auto`.
    pub(crate) fn sticky_insets(
        &self,
        s: &ComputedStyle,
    ) -> Option<(Option<f32>, Option<f32>, Option<f32>, Option<f32>)> {
        if s.position != slop_style::Position::Sticky {
            return None;
        }
        let (sp_w, sp_h) = self.scrollports.last().copied().unwrap_or((self.viewport.width, self.viewport.height));
        let top = match &s.top {
            slop_style::Size::Len(l) => Some(l.resolve(sp_h)),
            _ => None,
        };
        let bottom = match &s.bottom {
            slop_style::Size::Len(l) => Some(l.resolve(sp_h)),
            _ => None,
        };
        let left = match &s.left {
            slop_style::Size::Len(l) => Some(l.resolve(sp_w)),
            _ => None,
        };
        let right = match &s.right {
            slop_style::Size::Len(l) => Some(l.resolve(sp_w)),
            _ => None,
        };
        if top.is_none() && bottom.is_none() && left.is_none() && right.is_none() {
            return None;
        }
        Some((top, bottom, left, right))
    }

    /// Move everything emitted between two marks.
    fn translate(&mut self, from: Mark, to: Mark, dx: f32, dy: f32) {
        if self.measuring > 0 || (dx == 0.0 && dy == 0.0) {
            return;
        }
        for item in &mut self.items[from.items..to.items] {
            item.translate(dx, dy);
        }
        for l in self.links[from.links..to.links].iter_mut().chain(&mut self.boxes[from.boxes..to.boxes]) {
            l.x += dx;
            l.y += dy;
        }
        if let Some(list) = self.positioned.last_mut() {
            let end = to.pending.min(list.len());
            for p in &mut list[from.pending.min(end)..end] {
                p.x += dx;
                p.y += dy;
                if let Some((ref mut area, ..)) = p.static_align {
                    area[0] += dx;
                    area[1] += dy;
                }
            }
        }
        let end = to.fixed.min(self.fixed.len());
        for p in &mut self.fixed[from.fixed.min(end)..end] {
            p.x += dx;
            p.y += dy;
            if let Some((ref mut area, ..)) = p.static_align {
                area[0] += dx;
                area[1] += dy;
            }
        }
        if dy != 0.0 {
            let end = to.fbreaks.min(self.multicol_forced_breaks.len());
            for y in &mut self.multicol_forced_breaks[from.fbreaks.min(end)..end] {
                *y += dy;
            }
            let end = to.avoids.min(self.multicol_avoid.len());
            for (y0, y1) in &mut self.multicol_avoid[from.avoids.min(end)..end] {
                *y0 += dy;
                *y1 += dy;
            }
            let end = to.monos.min(self.multicol_monolithic.len());
            for (y0, y1) in &mut self.multicol_monolithic[from.monos.min(end)..end] {
                *y0 += dy;
                *y1 += dy;
            }
            let end = to.flines.min(self.multicol_lines.len());
            for lg in &mut self.multicol_lines[from.flines.min(end)..end] {
                for (y0, y1) in &mut lg.lines {
                    *y0 += dy;
                    *y1 += dy;
                }
            }
            let end = to.clones.min(self.multicol_clones.len());
            for cb in &mut self.multicol_clones[from.clones.min(end)..end] {
                cb.y0 += dy;
                cb.y1 += dy;
            }
            let end = to.trepeats.min(self.multicol_table_repeats.len());
            for tr in &mut self.multicol_table_repeats[from.trepeats.min(end)..end] {
                tr.table_y0 += dy;
                tr.table_y1 += dy;
                if let Some((_, _, ref mut hy0, ref mut hy1)) = tr.header {
                    *hy0 += dy;
                    *hy1 += dy;
                }
                if let Some((_, _, ref mut fy0, ref mut fy1)) = tr.footer {
                    *fy0 += dy;
                    *fy1 += dy;
                }
            }
        }
    }

    /// A fresh document-order key for a positioned layer.
    fn next_order(&mut self) -> u32 {
        self.order += 1;
        self.order
    }

    /// Register an absolutely positioned box with its static position.
    /// The order a deferred box is painted in among positioned layers: for
    /// generated content (no node), after the element laid out last, so
    /// `::after` comes after its element's descendants.
    fn defer_order(&mut self, b: &BlockBox) -> u32 {
        if self.flex_order_paint.is_some() {
            return 0x8000_0000 | self.next_order();
        }
        if b.node.is_none() { self.last_tree_order } else { self.next_order() }
    }

    fn defer(&mut self, b: &'b BlockBox, x: f32, y: f32) {
        let order = self.defer_order(b);
        self.defer_in(b, x, y, None, order);
    }

    /// `defer` for a box whose containing block is the inline element `id`.
    fn defer_to_inline(&mut self, b: &'b BlockBox, x: f32, y: f32, right: bool, id: u32) {
        if self.measuring > 0 {
            return;
        }
        let order = self.defer_order(b);
        let p = Pending { b, x, y, order, area: None, static_right: right, static_bottom: false, static_align: None, stack: self.stack.clone(), stack_tail_auto: self.stack_tail_auto, parent_node: self.current_block_node };
        self.inline_pending.push((id, p));
    }

    /// Defer an out-of-flow box at static position `(x, y)` (right-aligned when
    /// `right` is true), targeting `inline_cb` when the box is `position: absolute`
    /// inside a positioned inline box.
    pub(crate) fn defer_abs_with_cb(&mut self, b: &'b BlockBox, x: f32, y: f32, right: bool, inline_cb: Option<u32>) {
        match inline_cb {
            Some(id) if b.style.position == Position::Absolute => self.defer_to_inline(b, x, y, right, id),
            _ if right => self.defer_static(b, x, y, true),
            _ => self.defer(b, x, y),
        }
    }

    /// `defer` with a static position aligned in `area` (see `Pending::static_align`).
    fn defer_aligned(&mut self, b: &'b BlockBox, x: f32, y: f32, area: [f32; 4], fx: f32, fy: f32, safe_fx: Option<f32>, safe_fy: Option<f32>) {
        if self.measuring > 0 {
            return;
        }
        self.defer(b, x, y);
        let p = if b.style.position == Position::Fixed && self.fixed_containing.is_empty() {
            self.fixed.last_mut()
        } else if b.style.position == Position::Fixed {
            self.fixed_containing.last().and_then(|&idx| self.positioned.get_mut(idx)).and_then(|l| l.last_mut())
        } else {
            self.positioned.last_mut().and_then(|l| l.last_mut())
        };
        if let Some(p) = p {
            p.static_align = Some((area, fx, fy, safe_fx, safe_fy));
        }
    }

    /// `defer` for a box whose static position is in a line box; in a
    /// right-to-left one, `x` is where its right edge goes.
    fn defer_static(&mut self, b: &'b BlockBox, x: f32, y: f32, right: bool) {
        if self.measuring > 0 {
            return;
        }
        self.defer(b, x, y);
        let list = if b.style.position == Position::Fixed && self.fixed_containing.is_empty() {
            self.fixed.last_mut()
        } else if b.style.position == Position::Fixed {
            self.fixed_containing.last().and_then(|&idx| self.positioned.get_mut(idx)).and_then(|l| l.last_mut())
        } else {
            self.positioned.last_mut().and_then(|l| l.last_mut())
        };
        if let Some(p) = list {
            p.static_right = right;
        }
    }

    /// `defer` with the grid area that contains the box, and the document
    /// order taken where the box was met.
    fn defer_in(&mut self, b: &'b BlockBox, x: f32, y: f32, area: Option<[f32; 4]>, order: u32) {
        self.defer_in_aligned(b, x, y, area, order, None);
    }

    /// `defer_in` with an optional static-position alignment rectangle and
    /// alignment fractions (used for direct abspos children of grid containers).
    fn defer_in_aligned(
        &mut self,
        b: &'b BlockBox,
        x: f32,
        y: f32,
        area: Option<[f32; 4]>,
        order: u32,
        static_align: Option<([f32; 4], f32, f32, Option<f32>, Option<f32>)>,
    ) {
        if self.measuring > 0 {
            return;
        }
        let p = Pending { b, x, y, order, area, static_right: false, static_bottom: false, static_align, stack: self.stack.clone(), stack_tail_auto: self.stack_tail_auto, parent_node: self.current_block_node };
        if b.style.position == Position::Fixed {
            if let Some(&idx) = self.fixed_containing.last() {
                if let Some(list) = self.positioned.get_mut(idx) {
                    list.push(p);
                    return;
                }
            }
            self.items.push(DisplayItem::FixedSlot(p.order));
            self.fixed.push(p);
        } else if let Some(list) = self.positioned.last_mut() {
            list.push(p);
        }
    }

    // ----- Backgrounds -----------------------------------------------------------------------

    /// Resolve `BgImage::Fallback` (from `image(<src>#, <color>?)`) to the first
    /// loaded URL or final solid-color fallback (CSS Images 4 §2.3).
    fn resolve_bg_image<'a>(&self, img: &'a BgImage) -> &'a BgImage {
        if let BgImage::Fallback(list) = img {
            for entry in list.iter() {
                match entry {
                    BgImage::Url(u) if self.backgrounds.contains_key(u) => return entry,
                    BgImage::Gradient(_) => return entry,
                    _ => {}
                }
            }
            return &BgImage::None;
        }
        img
    }

    /// The tiles of a box's background layers, bottom layer first, clipped
    /// to the painting area (CSS Backgrounds 3, 3.6 to 3.9, 5.3).
    fn background_tiles(&self, layers: &[BgLayer], paint: [f32; 4], area: [f32; 4], edges: [[f32; 4]; 2], radii: [f32; 4], opacity: f32) -> Vec<DisplayItem> {
        self.background_tiles_with_extent(layers, paint, area, edges, radii, opacity, true, paint)
    }

    #[allow(clippy::too_many_arguments)]
    fn background_tiles_with_extent(
        &self,
        layers: &[BgLayer],
        paint: [f32; 4],
        area: [f32; 4],
        edges: [[f32; 4]; 2],
        radii: [f32; 4],
        opacity: f32,
        outer_clip: bool,
        tile_extent: [f32; 4],
    ) -> Vec<DisplayItem> {
        use slop_style::background::{BOX_BORDER_AREA, BOX_CONTENT, BOX_FILL, BOX_NO_CLIP, BOX_PADDING, BOX_TEXT};
        const MAX_TILES: usize = 4000;
        let mut out = Vec::new();
        if tile_extent[2] <= 0.0 || tile_extent[3] <= 0.0 || opacity <= 0.0 {
            return out;
        }
        let alpha = (opacity * 255.0).round().clamp(0.0, 255.0) as u8;
        if outer_clip {
            out.push(DisplayItem::PushClip { x: paint[0], y: paint[1], w: paint[2], h: paint[3], radii, corner_shape: [1.0; 4], positioned: false });
        }
        let mut tiles = 0;
        for layer in layers.iter().rev() {
            if layer.clip == BOX_TEXT {
                continue;
            }
            let resolved_img = self.resolve_bg_image(&layer.image);
            let intrinsic = match resolved_img {
                BgImage::Url(u) => match self.backgrounds.get(u) {
                    Some(&sz) => {
                        let mut sz = sz;
                        if layer.resolution > 0.0 && (layer.resolution - 1.0).abs() > f32::EPSILON {
                            if let Some(w) = sz.width.as_mut() {
                                *w /= layer.resolution;
                            }
                            if let Some(h) = sz.height.as_mut() {
                                *h /= layer.resolution;
                            }
                        }
                        sz
                    }
                    None => continue,
                },
                BgImage::Gradient(_) => IntrinsicSize::default(),
                BgImage::None | BgImage::Fallback(_) => continue,
            };
            // The border, padding and content boxes around the padding box.
            let grow = |r: [f32; 4], e: [f32; 4], k: f32| [r[0] - k * e[3], r[1] - k * e[0], (r[2] + k * (e[1] + e[3])).max(0.0), (r[3] + k * (e[0] + e[2])).max(0.0)];
            let boxes = [grow(area, edges[0], 1.0), area, grow(area, edges[1], -1.0)];
            let origin_idx = match layer.origin {
                BOX_PADDING => 1,
                BOX_CONTENT | BOX_FILL => 2,
                _ => 0,
            };
            // A fixed background is placed against the viewport (as the
            // page is first drawn, unscrolled) and shows where the box is.
            let [ax, ay, aw, ah] = if layer.fixed { [0.0, 0.0, self.viewport.width, self.viewport.height] } else { boxes[origin_idx] };
            let clip = match layer.clip {
                BOX_PADDING => Some((1u8, boxes[1])),
                BOX_CONTENT | BOX_FILL => Some((2u8, boxes[2])),
                BOX_NO_CLIP => None,
                _ => None,
            };
            // CSS Backgrounds 3 §3.9 + CSS Images 3 §5.3.1 default sizing algorithm.
            let contain = |r: f32| if ah > 0.0 && aw / ah > r { (ah * r, ah) } else { (aw, aw / r) };
            let cover = |r: f32| if ah > 0.0 && aw / ah > r { (aw, aw / r) } else { (ah * r, ah) };
            let auto_default = || match (intrinsic.width, intrinsic.height, intrinsic.ratio) {
                (Some(w), Some(h), _) => (w, h),
                (Some(w), None, Some(r)) => (w, w / r),
                (None, Some(h), Some(r)) => (h * r, h),
                (Some(w), None, None) => (w, ah),
                (None, Some(h), None) => (aw, h),
                (None, None, Some(r)) => contain(r),
                (None, None, None) => (aw, ah),
            };
            let (tw, th) = match &layer.size {
                BgSize::Contain => match intrinsic.ratio {
                    Some(r) => contain(r),
                    None => (aw, ah),
                },
                BgSize::Cover => match intrinsic.ratio {
                    Some(r) => cover(r),
                    None => (aw, ah),
                },
                BgSize::Explicit(w, h) => match (w.resolve(aw), h.resolve(ah)) {
                    (Some(w), Some(h)) => (w, h),
                    (Some(w), None) => {
                        if let Some(r) = intrinsic.ratio {
                            (w, w / r)
                        } else if let Some(ih) = intrinsic.height {
                            (w, ih)
                        } else {
                            (w, ah)
                        }
                    }
                    (None, Some(h)) => {
                        if let Some(r) = intrinsic.ratio {
                            (h * r, h)
                        } else if let Some(iw) = intrinsic.width {
                            (iw, h)
                        } else {
                            (aw, h)
                        }
                    }
                    (None, None) => auto_default(),
                },
                BgSize::Auto => auto_default(),
            };
            if tw < 0.5 || th < 0.5 || !tw.is_finite() || !th.is_finite() {
                continue;
            }
            // `round`: as many whole tiles as fit best, scaled to fit; an
            // auto size in the other direction keeps the image's ratio.
            use slop_style::background::Fill;
            let rounded = |len: f32, size: f32| len / (len / size).round().max(1.0);
            let (mut tw, mut th) = (tw, th);
            let auto_size = |axis: usize| match &layer.size {
                BgSize::Auto => true,
                BgSize::Explicit(w, h) => [w, h][axis].resolve(1.0).is_none(),
                _ => false,
            };
            match (layer.repeat.0 && layer.fill.0 == Fill::Round, layer.repeat.1 && layer.fill.1 == Fill::Round) {
                (true, true) => (tw, th) = (rounded(aw, tw), rounded(ah, th)),
                (true, false) => {
                    let w = rounded(aw, tw);
                    if auto_size(1) {
                        th *= w / tw;
                    }
                    tw = w;
                }
                (false, true) => {
                    let h = rounded(ah, th);
                    if auto_size(0) {
                        tw *= h / th;
                    }
                    th = h;
                }
                (false, false) => {}
            }
            let x0 = ax + layer.position[0].resolve(aw - tw);
            let y0 = ay + layer.position[1].resolve(ah - th);
            // Repeating tiles cover the painting area, starting from the
            // positioned one; `space` spreads whole tiles over the
            // positioning area, the first and last on its edges.
            let span = |start: f32, size: f32, from: f32, len: f32, repeat: bool, fill: Fill, a0: f32, alen: f32| -> (f32, f32, usize) {
                if !repeat {
                    return (start, size, 1);
                }
                let (start, stride) = match fill {
                    Fill::Space => {
                        let n = (alen / size).floor();
                        if n < 2.0 {
                            return (start, size, 1);
                        }
                        (a0, size + (alen - n * size) / (n - 1.0))
                    }
                    _ => (start, size),
                };
                let first = start - ((start - from) / stride).ceil() * stride;
                (first, stride, (((from + len - first) / stride).ceil().max(1.0) as usize).min(MAX_TILES))
            };
            let (fx, sx, nx) = span(x0, tw, tile_extent[0], tile_extent[2], layer.repeat.0, layer.fill.0, ax, aw);
            let (fy, sy, ny) = span(y0, th, tile_extent[1], tile_extent[3], layer.repeat.1, layer.fill.1, ay, ah);
            let layer_blended = layer.blend_mode != slop_style::BlendMode::Normal;
            if layer_blended {
                out.push(DisplayItem::PushTransform(Box::new(isolating_transform(paint, layer.blend_mode))));
            }
            if layer.clip == BOX_BORDER_AREA {
                // Clip to the 4 non-overlapping border strips around the padding box.
                let [bx0, by0, bw0, bh0] = boxes[0];
                let [bt, br, bb, bl] = edges[0];
                let mid_h = (bh0 - bt - bb).max(0.0);
                let strips = [
                    [bx0, by0, bw0, bt],
                    [bx0, by0 + bh0 - bb, bw0, bb],
                    [bx0, by0 + bt, bl, mid_h],
                    [bx0 + bw0 - br, by0 + bt, br, mid_h],
                ];
                for [cx, cy, cw, ch] in strips {
                    if cw <= 0.0 || ch <= 0.0 {
                        continue;
                    }
                    out.push(DisplayItem::PushClip { x: cx, y: cy, w: cw, h: ch, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: false });
                    'border_tiles: for j in 0..ny {
                        for i in 0..nx {
                            let (x, y) = (fx + i as f32 * sx, fy + j as f32 * sy);
                            if x >= cx + cw || y >= cy + ch || x + tw <= cx || y + th <= cy {
                                continue;
                            }
                            tiles += 1;
                            if tiles > MAX_TILES {
                                break 'border_tiles;
                            }
                            out.push(match resolved_img {
                                BgImage::Url(u) => DisplayItem::Picture { x, y, w: tw, h: th, url: Rc::from(u.as_str()), alpha },
                                BgImage::Gradient(g) => DisplayItem::Gradient { x, y, w: tw, h: th, gradient: g.clone(), alpha },
                                BgImage::None | BgImage::Fallback(_) => continue,
                            });
                        }
                    }
                    out.push(DisplayItem::PopClip);
                }
                if layer_blended {
                    out.push(DisplayItem::PopTransform);
                }
                continue;
            }
            if let Some((clip_kind, [x, y, w, h])) = clip {
                let inset = match clip_kind {
                    1 => edges[0],
                    _ => [edges[0][0] + edges[1][0], edges[0][1] + edges[1][1], edges[0][2] + edges[1][2], edges[0][3] + edges[1][3]],
                };
                let inner_r = inner_radii(radii, inset);
                out.push(DisplayItem::PushClip { x, y, w, h, radii: inner_r, corner_shape: [1.0; 4], positioned: false });
            }
            'tiles: for j in 0..ny {
                for i in 0..nx {
                    let (x, y) = (fx + i as f32 * sx, fy + j as f32 * sy);
                    if x >= tile_extent[0] + tile_extent[2] || y >= tile_extent[1] + tile_extent[3] || x + tw <= tile_extent[0] || y + th <= tile_extent[1] {
                        continue;
                    }
                    tiles += 1;
                    if tiles > MAX_TILES {
                        break 'tiles;
                    }
                    out.push(match resolved_img {
                        BgImage::Url(u) => DisplayItem::Picture { x, y, w: tw, h: th, url: Rc::from(u.as_str()), alpha },
                        BgImage::Gradient(g) => DisplayItem::Gradient { x, y, w: tw, h: th, gradient: g.clone(), alpha },
                        BgImage::None | BgImage::Fallback(_) => continue,
                    });
                }
            }
            if clip.is_some() {
                out.push(DisplayItem::PopClip);
            }
            if layer_blended {
                out.push(DisplayItem::PopTransform);
            }
        }
        if outer_clip {
            out.push(DisplayItem::PopClip);
        }
        out
    }

    /// Resolve a same-document `mask-image: url(#id)` against an inline SVG
    /// `<mask>` element in `self.doc` (CSS Masking 1 §6.2, §7.1, §7.2).
    fn resolve_svg_mask_layer(&self, url: &str, layer_mode: u8, paint: [f32; 4]) -> Option<(Option<DisplayItem>, u8)> {
        let (_, frag) = url.split_once('#')?;
        if frag.is_empty() || (!url.starts_with('#') && self.backgrounds.contains_key(url)) {
            return None;
        }
        let mask_node = self.doc.descendants(Document::ROOT).find(|&n| {
            self.doc.element(n).is_some_and(|el| el.name.eq_ignore_ascii_case("mask") && el.attr("id") == Some(frag))
        })?;
        let el = self.doc.element(mask_node)?;
        let attr_ci = |name: &str| el.attrs.iter().find(|a| a.name.eq_ignore_ascii_case(name)).map(|a| a.value.as_str());
        let user_space = attr_ci("maskUnits").is_some_and(|v| v.trim().eq_ignore_ascii_case("userSpaceOnUse"));
        let parse_coord = |name: &str, default_frac: f32, dim: f32| -> f32 {
            match attr_ci(name) {
                Some(raw) => {
                    let t = raw.trim();
                    if let Some(p) = t.strip_suffix('%') {
                        p.trim().parse::<f32>().ok().map_or(default_frac * dim, |f| (f / 100.0) * dim)
                    } else if let Ok(v) = t.trim_end_matches("px").trim().parse::<f32>() {
                        if user_space { v } else { v * dim }
                    } else {
                        default_frac * dim
                    }
                }
                None => default_frac * dim,
            }
        };
        let rx = parse_coord("x", -0.1, paint[2]);
        let ry = parse_coord("y", -0.1, paint[3]);
        let rw = parse_coord("width", 1.2, paint[2]).max(0.0);
        let rh = parse_coord("height", 1.2, paint[3]).max(0.0);
        // CSS Masking 1 §7.2: `match-source` on an SVG `<mask>` uses its
        // `mask-type` (default `luminance`), while explicit `alpha`/`luminance`
        // overrides it.
        let mode = if layer_mode == 0 {
            let mask_type = self
                .styles
                .get(mask_node)
                .and_then(|s| s.as_deref())
                .and_then(|s| s.extra_computed_value("mask-type"))
                .or_else(|| attr_ci("mask-type"));
            if mask_type.is_some_and(|t| t.trim().eq_ignore_ascii_case("alpha")) { 1 } else { 2 }
        } else {
            layer_mode
        };
        let item = (rw > 0.0 && rh > 0.0 && paint[2] > 0.0 && paint[3] > 0.0).then(|| DisplayItem::Picture {
            x: paint[0] + rx,
            y: paint[1] + ry,
            w: rw,
            h: rh,
            url: Rc::from(format!("__slop_svg_mask__:{mask_node}:{}:{}:{rx}:{ry}:{rw}:{rh}", paint[2], paint[3])),
            alpha: 255,
        });
        Some((item, mode))
    }

    /// The tiles of mask layers, each layer apart so that they can be
    /// composited (`mask-composite`), bottom layer first, with where each
    /// layer's items end.
    fn mask_tiles(&self, layers: &[BgLayer], paint: [f32; 4], area: [f32; 4], edges: [[f32; 4]; 2], radii: [f32; 4]) -> (Vec<DisplayItem>, Vec<MaskGroup>) {
        self.mask_tiles_in(layers, paint, area, edges, radii, paint)
    }

    fn mask_tiles_in(&self, layers: &[BgLayer], paint: [f32; 4], area: [f32; 4], edges: [[f32; 4]; 2], radii: [f32; 4], no_clip_extent: [f32; 4]) -> (Vec<DisplayItem>, Vec<MaskGroup>) {
        let (mut items, mut groups) = (Vec::new(), Vec::new());
        for layer in layers.iter().rev() {
            if let BgImage::Url(u) = &layer.image
                && let Some((svg_item, resolved_mode)) = self.resolve_svg_mask_layer(u, layer.mode, paint)
            {
                if let Some(it) = svg_item {
                    items.push(it);
                }
                groups.push(MaskGroup { end: items.len(), composite: layer.composite, mode: resolved_mode });
                continue;
            }
            let no_clip = layer.clip == slop_style::background::BOX_NO_CLIP;
            let extent = if no_clip { no_clip_extent } else { paint };
            items.extend(self.background_tiles_with_extent(std::slice::from_ref(layer), paint, area, edges, radii, 1.0, !no_clip, extent));
            // CSS Masking 1 §7.2: for CSS `<image>` / gradients, `match-source`
            // (0) resolves to `alpha` (1).
            let mode = if layer.mode == 0 { 1 } else { layer.mode };
            groups.push(MaskGroup { end: items.len(), composite: layer.composite, mode });
        }
        (items, groups)
    }

    /// Give a box's background layers new geometry and regenerate the tiles.
    fn refill_backgrounds(&mut self, index: usize, paint: [f32; 4], area: [f32; 4], radii: [f32; 4]) {
        let DisplayItem::Backgrounds { layers, opacity, mask, edges, .. } = &self.items[index] else { return };
        let tiles = self.background_tiles(layers, paint, area, *edges, radii, *opacity);
        // Mask layers are positioned against the border box (`mask-origin`).
        // Each layer apart, so that they can be composited (`mask-composite`).
        let mask_tiles = mask.as_ref().map(|m| self.mask_tiles(&m.layers, paint, area, *edges, radii));
        if let DisplayItem::Backgrounds { paint: p, area: a, radii: r, items, mask, .. } = &mut self.items[index] {
            (*p, *a, *r, *items) = (paint, area, radii, tiles);
            if let (Some(m), Some((t, g))) = (mask, mask_tiles) {
                m.items = t;
                m.groups = g;
            }
        }
    }

    /// Populate tiles for `background-attachment: local` layers inside a scroll
    /// container (no outer clip — the container's padding-box `PushClip` clips them).
    fn refill_local_backgrounds(&mut self, index: usize, paint: [f32; 4], area: [f32; 4], radii: [f32; 4]) {
        let DisplayItem::Backgrounds { layers, opacity, edges, .. } = &self.items[index] else { return };
        let tiles = self.background_tiles_with_extent(layers, paint, area, *edges, radii, *opacity, false, paint);
        if let DisplayItem::Backgrounds { paint: p, area: a, radii: r, items, .. } = &mut self.items[index] {
            (*p, *a, *r, *items) = (paint, area, radii, tiles);
        }
    }

    // ----- Floats --------------------------------------------------------------------------

    /// The horizontal room left by floats (respecting `shape-outside`) for the
    /// inline band [y, y + h) inside a container whose content box spans
    /// [cx, cx + cw). Returns (x, width).
    fn band(&self, y: f32, h: f32, cx: f32, cw: f32) -> (f32, f32) {
        let Some(floats) = self.floats.last() else { return (cx, cw) };
        let (mut left, mut right) = (cx, cx + cw);
        let y1 = y + h.max(0.01);
        for f in floats {
            if f.y0 < y1 && f.y1 > y && f.x1 > f.x0 {
                if let Some(ref shape) = f.shape {
                    let by0 = y.max(f.y0);
                    let by1 = y1.min(f.y1);
                    if by1 > by0 {
                        if let Some((sx0, sx1)) = shape.x_range(by0, by1) {
                            let ex0 = sx0.clamp(f.x0, f.x1);
                            let ex1 = sx1.clamp(f.x0, f.x1);
                            if ex1 > ex0 {
                                if f.left {
                                    left = left.max(ex1);
                                } else {
                                    right = right.min(ex0);
                                }
                            }
                        }
                    }
                } else if f.left {
                    left = left.max(f.x1);
                } else {
                    right = right.min(f.x0);
                }
            }
        }
        (left, (right - left).max(0.0))
    }

    /// The horizontal room left by floats' margin boxes (ignoring
    /// `shape-outside`, which only affects inline line boxes per CSS Shapes 1
    /// §6.1). Used for placing other floats and BFC blocks.
    fn band_box(&self, y: f32, h: f32, cx: f32, cw: f32) -> (f32, f32) {
        let Some(floats) = self.floats.last() else { return (cx, cw) };
        let (mut left, mut right) = (cx, cx + cw);
        let y1 = y + h.max(0.01);
        for f in floats {
            if f.y0 < y1 && f.y1 > y && f.x1 > f.x0 {
                if f.left {
                    left = left.max(f.x1);
                } else {
                    right = right.min(f.x0);
                }
            }
        }
        (left, (right - left).max(0.0))
    }

    /// Whether any float in the current formatting context carries a `shape-outside`.
    fn has_shaped_floats(&self) -> bool {
        self.floats.last().is_some_and(|fs| fs.iter().any(|f| f.shape.is_some()))
    }

    /// Advance `y` for an inline line box of height `h` needing width `need`
    /// when it didn't fit in the current band. For unshaped floats this jumps
    /// straight to `next_float_edge(y)`; for shaped floats it steps down to
    /// the first y before `next_float_edge(y)` where the shape narrows enough
    /// for `need` to fit.
    fn next_inline_float_y(&self, y: f32, h: f32, need: f32, cx: f32, cw: f32) -> Option<f32> {
        let next_edge = self.next_float_edge(y)?;
        let Some(floats) = self.floats.last() else { return Some(next_edge) };
        if !floats.iter().any(|f| f.shape.is_some() && f.y1 > y + 0.01 && f.y0 < next_edge) {
            return Some(next_edge);
        }
        let mut cand = y + 1.0;
        let mut steps = 0;
        while cand < next_edge - 0.01 && steps < 2048 {
            if self.band(cand, h, cx, cw).1 >= need - 0.01 {
                let (mut lo, mut hi) = ((cand - 1.0).max(y), cand);
                for _ in 0..6 {
                    let mid = 0.5 * (lo + hi);
                    if self.band(mid, h, cx, cw).1 >= need - 0.01 {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                return Some(hi);
            }
            cand += 1.0;
            steps += 1;
        }
        Some(next_edge)
    }

    /// The lowest bottom edge among floats that `clear` must get past.
    fn clear_y(&self, clear: slop_style::Clear) -> f32 {
        use slop_style::Clear;
        let Some(floats) = self.floats.last() else { return f32::NEG_INFINITY };
        floats
            .iter()
            .filter(|f| match clear {
                Clear::None => false,
                Clear::Left | Clear::InlineStart => f.left,
                Clear::Right | Clear::InlineEnd => !f.left,
                Clear::Both => true,
            })
            .map(|f| f.y1)
            .fold(f32::NEG_INFINITY, f32::max)
    }

    /// The nearest float bottom edge below `y`: the next place where more room opens up.
    fn next_float_edge(&self, y: f32) -> Option<f32> {
        self.floats.last()?.iter().map(|f| f.y1).filter(|&b| b > y + 0.01).reduce(f32::min)
    }

    /// Bottom of the lowest float in the current formatting context.
    fn floats_bottom(&self) -> f32 {
        self.floats.last().map_or(f32::NEG_INFINITY, |f| f.iter().map(|f| f.y1).fold(f32::NEG_INFINITY, f32::max))
    }
}

/// Is this display value block-level? (Used by callers deciding box types.)
pub fn is_block_level(d: Display) -> bool {
    !matches!(d, Display::None | Display::Contents) && !d.is_inline_level()
}

#[cfg(test)]
mod tests;
