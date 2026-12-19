//! Block layout: boxes in normal flow with margin collapsing (CSS 2.1
//! sections 8.3.1, 9.4.1, 10.3, 10.6), floats (9.5) and positioning (9.3,
//! 10.3.7, 10.6.4).

use crate::boxes::{BlockBox, Content, Item, Kind};
use crate::{DisplayItem, Engine, FloatBox, FloatShape, Pending, alpha, margin, rgb};
use slop_html::NodeId;
use slop_style::{Clear, ComputedStyle, Display, Float, Length, Position, Size, TextAlign};
use std::collections::HashMap;

/// Where and how to lay out a block.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Place {
    /// Left edge of the margin box.
    pub x: f32,
    /// Top edge of the border box.
    pub y: f32,
    /// Width of the containing block.
    pub cw: f32,
    /// Height of the containing block, when it is definite.
    pub ch: Option<f32>,
    /// Border-box width decided by the caller (flex items, table cells, floats).
    pub forced_width: Option<f32>,
    /// Border-box height decided by the caller (stretched flex and grid items).
    pub forced_height: Option<f32>,
    /// Centre the block (`text-align: -webkit-center` on the parent).
    pub center: bool,
    /// The containing block is right-to-left: an over-constrained box
    /// keeps its right margin instead of its left (CSS 2.1 section 10.3.3).
    pub rtl: bool,
    /// The parent already used this box's top margin.
    pub top_consumed: bool,
    /// The box starts a block formatting context whatever its style says.
    pub bfc: bool,
    /// A flex or grid item: `z-index` applies even when it is not
    /// positioned (CSS Flexbox section 4.3).
    pub item: bool,
    /// Ignore the box's specified `height` (column flex measurement pass when
    /// `flex-basis` is not `auto`, CSS Flexbox §9.8).
    pub ignore_height: bool,
    /// Keep `pct_h` indefinite even when `forced_height` is set (`flex-basis: content`
    /// or percentage basis against an indefinite column flex container).
    pub indefinite_height: bool,
    /// Ignore the box's specified `width` (used by `orthogonal_intrinsic` when
    /// `flex-basis: max-content` ignores specified width).
    pub ignore_width: bool,
    /// Quirks-mode percentage-height basis (WHATWG Quirks §3.2): resolves
    /// percentage `height`/`min-height`/`max-height` but NOT relative `top`/`bottom`.
    pub quirks_ch: Option<f32>,
    /// CSS Sizing 4 §4.1: top/bottom margin collapses with parent for `height: stretch`.
    pub collapse_mt: bool,
    pub collapse_mb: bool,
    /// CSS Inline 3 §6.2: pending `text-box-trim` propagated from an ancestor
    /// block container to its first/last in-flow child block.
    pub trim_start: bool,
    pub trim_end: bool,
    /// Parent block's non-normal `justify-items` (`(align, safe)`) for in-flow
    /// block-level children with `justify-self: auto` (CSS Align 3 §6.2).
    pub justify_items: Option<(slop_style::Align, bool)>,
    /// CSS Box Model 4 `margin-trim` propagated into adjoining first/last child blocks.
    pub trim_mt: bool,
    pub trim_mb: bool,
    /// Available width when narrowed beside a float (while `cw` remains the containing block width for percentages).
    pub avail_w: Option<f32>,
    /// Direct parent's definite `max-block-size` (clamped by `min-block-size`) when its
    /// block-size is indefinite, for orthogonal children (CSS Writing Modes 3 §7.3.1).
    pub ortho_max_ch: Option<f32>,
}

/// Cache key for `Engine::measure_cache` during `measuring > 0`.
/// Includes every input to `layout_block` that can affect `BlockResult`
/// (position `x`/`y` is normalized to `(0.0, 0.0)` and baselines are shifted
/// by `p.y` on return).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MeasureKey {
    block: usize,
    cw: u32,
    avail_w: Option<u32>,
    ch: Option<u32>,
    ortho_max_ch: Option<u32>,
    forced_width: Option<u32>,
    forced_height: Option<u32>,
    quirks_ch: Option<u32>,
    scroller_h: Option<u32>,
    flags: u32,
}

impl MeasureKey {
    #[inline]
    fn new(b: &BlockBox, p: &Place, scroller_h: Option<f32>) -> Self {
        let ji_bits: u32 = match p.justify_items {
            None => 0,
            Some((al, safe)) => {
                let code: u32 = match al {
                    slop_style::Align::Stretch => 1,
                    slop_style::Align::Start => 2,
                    slop_style::Align::End => 3,
                    slop_style::Align::Center => 4,
                    slop_style::Align::Baseline => 5,
                    slop_style::Align::LastBaseline => 6,
                    slop_style::Align::Left => 7,
                    slop_style::Align::Right => 8,
                    slop_style::Align::SelfStart => 9,
                    slop_style::Align::SelfEnd => 10,
                };
                (code << 12) | ((safe as u32) << 16)
            }
        };
        let flags = (p.center as u32)
            | ((p.rtl as u32) << 1)
            | ((p.top_consumed as u32) << 2)
            | ((p.bfc as u32) << 3)
            | ((p.item as u32) << 4)
            | ((p.ignore_height as u32) << 5)
            | ((p.indefinite_height as u32) << 6)
            | ((p.ignore_width as u32) << 7)
            | ((p.collapse_mt as u32) << 8)
            | ((p.collapse_mb as u32) << 9)
            | ((p.trim_start as u32) << 10)
            | ((p.trim_end as u32) << 11)
            | ji_bits
            | ((p.trim_mt as u32) << 17)
            | ((p.trim_mb as u32) << 18);
        Self {
            block: (b as *const BlockBox) as usize,
            cw: p.cw.to_bits(),
            avail_w: p.avail_w.map(f32::to_bits),
            ch: p.ch.map(f32::to_bits),
            ortho_max_ch: p.ortho_max_ch.map(f32::to_bits),
            forced_width: p.forced_width.map(f32::to_bits),
            forced_height: p.forced_height.map(f32::to_bits),
            quirks_ch: p.quirks_ch.map(f32::to_bits),
            scroller_h: scroller_h.map(f32::to_bits),
            flags,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BlockResult {
    /// Border-box width.
    pub width: f32,
    /// Border-box height.
    pub height: f32,
    /// Border-box height of the content alone, below a specified height.
    pub content_height: f32,
    pub first_baseline: Option<f32>,
    pub last_baseline: Option<f32>,
    /// Orthogonal child's baselines along the parent's inline/cross axis
    /// (offset from the box's left border edge `x0`).
    pub cross_first_baseline: Option<f32>,
    pub cross_last_baseline: Option<f32>,
    /// True when the orthogonal child's block axis runs opposite to the
    /// parent's inline axis (e.g. `vertical-rl` inside `horizontal-tb`).
    pub cross_baseline_flipped: bool,
    /// True when a same-axis child's block axis runs opposite to the parent's
    /// block axis (e.g. `vertical-rl` inside `vertical-lr`).
    pub row_baseline_flipped: bool,
    /// Display items whose height follows the box's: background, border, clip.
    bg: Option<usize>,
    border: Option<usize>,
    clip: Option<usize>,
    /// Index of the box's hit-testing rectangle.
    hit: Option<usize>,
    /// Index of the box's background image layers.
    images: Option<usize>,
    /// First index and number of the box's outer shadows.
    shadows: (usize, usize),
    /// First index and number of the box's inset shadows, and top+bottom border inset.
    inset_shadows: (usize, usize),
    inset_shadow_vb: f32,
    /// Top plus bottom inset of the background colour rect (`background-clip` / collapsed borders).
    bg_inset_v: f32,
    /// Top plus bottom border width: the clip is the padding box.
    clip_inset: f32,
    /// Sticky children, which stop at the edges of this box's content.
    sticky_children: Vec<usize>,
    /// This box's own `PushSticky` item index, if it is `position: sticky`.
    sticky_self: Option<usize>,
}

impl BlockResult {
    /// Where the box's background colour and its background images are in
    /// the display list.
    pub(crate) fn background_items(&self) -> (Option<usize>, Option<usize>) {
        (self.bg, self.images)
    }
}

pub(crate) fn collapse(a: f32, b: f32) -> f32 {
    if a >= 0.0 && b >= 0.0 {
        a.max(b)
    } else if a < 0.0 && b < 0.0 {
        a.min(b)
    } else {
        a + b
    }
}

fn first_in_flow(children: &[BlockBox]) -> Option<&BlockBox> {
    children.iter().find(|c| c.in_flow())
}

fn last_in_flow(children: &[BlockBox]) -> Option<&BlockBox> {
    children.iter().rev().find(|c| c.in_flow())
}

impl<'b> Engine<'_, 'b> {
    // ----- Margin collapsing helpers -------------------------------------------------------

    pub(crate) fn is_root(&self, b: &BlockBox) -> bool {
        b.node.is_some() && b.node == self.root
    }

    /// Does the box start a new block formatting context (CSS 2.1 9.4.1)?
    pub(crate) fn establishes_bfc(&self, b: &BlockBox) -> bool {
        let s = &b.style;
        s.float != Float::None
            || s.is_out_of_flow()
            || s.overflow_hidden
            || s.contain_paint
            || s.contain_layout
            || (s.container_type & 0x3) != 0
            || matches!(
                s.display,
                Display::InlineBlock
                    | Display::InlineFlex
                    | Display::InlineGrid
                    | Display::FlowRoot
                    | Display::FlowRootListItem
                    | Display::InlineFlowRootListItem
                    | Display::TableCell
                    | Display::TableCaption
            )
            || !matches!(b.kind, Kind::Block)
            || !s.align_content_normal
            || s.column_count.is_some()
            || s.column_width.is_some()
            || s.column_span
            || s.block_step_size.is_some()
            || self.is_root(b)
            // A fieldset is a formatting context of its own (HTML 15.3.13).
            || b.node.is_some_and(|n| self.fieldsets.contains(&n))
    }

    /// Whether an in-flow block can contain a `column-span: all` descendant
    /// that spans an enclosing multicol container (CSS Multicol 1 §6.1).
    pub(crate) fn can_contain_spanner(&self, b: &BlockBox) -> bool {
        if !matches!(b.kind, Kind::Block) || !b.in_flow() || self.establishes_bfc(b) {
            return false;
        }
        let s = &b.style;
        !(s.overflow_scroll
            || s.has_transform()
            || s.perspective.is_some()
            || s.preserve_3d
            || s.has_filter
            || s.filter.is_some()
            || s.filter_blur > 0.0
            || s.filter_shadow.is_some()
            || s.will_change_abspos_cb)
    }

    /// Whether `b` is a spanner itself or contains a spanner in the same BFC.
    pub(crate) fn has_descendant_spanner(&self, b: &BlockBox) -> bool {
        if b.in_flow() && b.style.column_span {
            return true;
        }
        if !self.can_contain_spanner(b) {
            return false;
        }
        match &b.content {
            Content::Blocks(cs) => cs.iter().any(|c| self.has_descendant_spanner(c)),
            Content::Inline(_) => false,
        }
    }

    fn collapses_top(&self, b: &BlockBox) -> bool {
        matches!(b.kind, Kind::Block)
            && !self.establishes_bfc(b)
            && (b.style.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) == 0
            && b.style.border_width[0] == 0.0
            && b.style.padding[0].resolve(0.0) == 0.0
            && matches!(&b.content, Content::Blocks(c) if first_in_flow(c).is_some())
    }

    fn collapses_bottom(&self, b: &BlockBox) -> bool {
        matches!(b.kind, Kind::Block)
            && !self.establishes_bfc(b)
            && (b.style.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) == 0
            && b.style.border_width[2] == 0.0
            && b.style.padding[2].resolve(0.0) == 0.0
            && b.style.height.is_auto()
            && b.style.min_height.resolve(0.0) == 0.0
            && matches!(&b.content, Content::Blocks(c) if last_in_flow(c).is_some())
    }

    /// A box with nothing in flow that takes room: its top and bottom
    /// margins collapse through it (CSS 2.1 8.3.1). Only what is clear
    /// before layout: no lines, no borders, padding or height.
    pub(crate) fn empty_through(&self, b: &BlockBox) -> bool {
        let s = &b.style;
        matches!(b.kind, Kind::Block)
            && !self.establishes_bfc(b)
            && b.marker.is_none()
            && s.border_width[0] == 0.0
            && s.border_width[2] == 0.0
            && s.padding[0].resolve(0.0) == 0.0
            && s.padding[2].resolve(0.0) == 0.0
            && (s.height.is_auto() || matches!(&s.height, Size::Len(l) if !l.has_percentage() && l.resolve(0.0) == 0.0))
            && s.min_height.resolve(0.0) == 0.0
            && s.clear == Clear::None
            && match &b.content {
                // Not with floats: a float stays where its block is.
                Content::Blocks(c) => c.iter().all(|c| c.style.is_out_of_flow() || (c.in_flow() && self.empty_through(c))),
                Content::Inline(items) => items.iter().all(|i| match i {
                    Item::Abs(_) | Item::Bidi(_) | Item::FirstLine(_) => true,
                    Item::Text { text, style, .. } => style.white_space.collapses_spaces() && text.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')),
                    _ => false,
                }),
            }
    }

    /// The top margin including any first-child margins that collapse
    /// through it (and through empty first children, the margins after them).
    fn top_margin(&self, b: &BlockBox, cw: f32) -> f32 {
        let own = margin(&b.style.margin[0], cw);
        if self.collapses_top(b) {
            if let Content::Blocks(c) = &b.content {
                let mut m = own;
                for child in c.iter().filter(|c| c.in_flow()) {
                    m = collapse(m, self.top_margin(child, cw));
                    if !self.empty_through(child) {
                        break;
                    }
                    m = collapse(m, self.bottom_margin(child, cw));
                }
                return m;
            }
        }
        own
    }

    fn bottom_margin(&self, b: &BlockBox, cw: f32) -> f32 {
        let own = margin(&b.style.margin[2], cw);
        if self.collapses_bottom(b) {
            if let Content::Blocks(c) = &b.content {
                if let Some(last) = last_in_flow(c) {
                    return collapse(own, self.bottom_margin(last, cw));
                }
            }
        }
        own
    }

    /// Change the height of a box that has already been laid out (stretched
    /// flex and grid items, table cells): fixes its background, border and clip.
    pub(crate) fn set_height(&mut self, r: &mut BlockResult, height: f32) {
        // Sticky children may now travel further: a grid column stretched
        // to the page's height keeps its table of contents in view.
        let grown = height - r.height;
        if let Some(i) = r.sticky_self {
            if let Some(DisplayItem::PushSticky { box_rect, .. }) = self.items.get_mut(i) {
                box_rect[3] = height;
            }
        }
        for &i in &r.sticky_children {
            if let Some(DisplayItem::PushSticky { cb_rect, .. }) = self.items.get_mut(i) {
                cb_rect[3] += grown;
            }
        }
        if let Some(i) = r.bg {
            self.items[i].set_height((height - r.bg_inset_v).max(0.0));
        }
        if let Some(i) = r.border {
            self.items[i].set_height(height);
        }
        if let Some(i) = r.clip {
            self.items[i].set_height((height - r.clip_inset).max(0.0));
        }
        if let Some(i) = r.hit {
            self.boxes[i].h = height;
        }
        for i in r.shadows.0..r.shadows.0 + r.shadows.1 {
            self.items[i].set_height(height);
        }
        for i in r.inset_shadows.0..r.inset_shadows.0 + r.inset_shadows.1 {
            self.items[i].set_height((height - r.inset_shadow_vb).max(0.0));
        }
        if let Some(i) = r.images {
            if let DisplayItem::Backgrounds { paint, area, radii, .. } = &self.items[i] {
                let (mut paint, mut area, radii) = (*paint, *area, *radii);
                area[3] += height - paint[3];
                paint[3] = height;
                self.refill_backgrounds(i, paint, area, radii);
            }
        }
        r.height = height;
    }

    /// Move a laid-out box's own background, border and clip (not its content).
    pub(crate) fn shift_box(&mut self, r: &BlockResult, dy: f32) {
        for i in [r.bg, r.border, r.clip, r.images, r.sticky_self]
            .into_iter()
            .flatten()
            .chain(r.shadows.0..r.shadows.0 + r.shadows.1)
            .chain(r.inset_shadows.0..r.inset_shadows.0 + r.inset_shadows.1)
        {
            self.items[i].translate(0.0, dy);
        }
        if let Some(i) = r.hit {
            self.boxes[i].y += dy;
        }
    }

    /// The border-box width of a box that is sized to fit its content
    /// (floats, absolutely positioned boxes, inline-blocks; CSS 2.1 10.3.5).
    pub(crate) fn fit_width(&mut self, b: &'b BlockBox, cw: f32) -> f32 {
        self.fit_width_in(b, cw, cw)
    }

    fn resolve_calc_size_width(&mut self, b: &'b BlockBox, l: &Length, cw: f32, avail: f32, hb: f32, is_fit_context: bool) -> f32 {
        use slop_style::values::CalcSizeBasis;
        let Some(basis) = l.calc_size_basis() else {
            return l.resolve(cw);
        };
        let s = &b.style;
        let size_px = match basis {
            CalcSizeBasis::Any => 0.0,
            CalcSizeBasis::Stretch => {
                if s.border_box { avail.max(hb) } else { (avail - hb).max(0.0) }
            }
            CalcSizeBasis::Auto if !is_fit_context => {
                if s.border_box { avail.max(hb) } else { (avail - hb).max(0.0) }
            }
            CalcSizeBasis::Auto
            | CalcSizeBasis::FitContent
            | CalcSizeBasis::MinContent
            | CalcSizeBasis::MaxContent
            | CalcSizeBasis::Content => {
                let saved_iow = std::mem::replace(&mut self.ignore_own_width, true);
                let (imin, imax) = self.intrinsic(b);
                self.ignore_own_width = saved_iow;
                let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                let mn = (imin - mh0).max(hb);
                let mx = (imax - mh0).max(hb);
                let border_w = match basis {
                    CalcSizeBasis::MinContent => mn,
                    CalcSizeBasis::MaxContent | CalcSizeBasis::Content => mx,
                    _ => mx.min(avail.max(mn)),
                };
                if s.border_box { border_w } else { (border_w - hb).max(0.0) }
            }
        };
        l.resolve_with_size(cw, size_px).max(0.0)
    }

    /// Shrink-to-fit border-box width, resolving percentages against `cw`
    /// while clamping to `avail` available space.
    pub(crate) fn fit_width_in(&mut self, b: &'b BlockBox, cw: f32, avail: f32) -> f32 {
        let s = b.style.clone();
        let hb = s.padding[1].resolve(cw) + s.padding[3].resolve(cw) + s.border_width[1] + s.border_width[3];
        let mh = margin(&s.margin[1], cw) + margin(&s.margin[3], cw);
        let content = match if self.ignore_own_width {
            None
        } else {
            match &s.width {
                Size::Len(l) => Some(self.resolve_calc_size_width(b, l, cw, (avail - mh).max(0.0), hb, true)),
                Size::Auto => None,
            }
        } {
            Some(w) => if s.border_box { w - hb } else { w },
            None if ratio_width(&s, cw).is_some() => {
                let mut rw = ratio_width(&s, cw).unwrap_or(0.0) - hb;
                // CSS Sizing 4 §5.2: automatic content-based minimum size floors
                // ratio-derived width unless the inline axis is a scroll container.
                if s.min_width_auto && !s.overflow_sc_x && s.orthogonal == 0 && !matches!(&b.content, Content::Inline(items) if matches!(items.as_slice(), [Item::Replaced(_)])) {
                    let fixed = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0) + s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
                    rw = rw.max((self.intrinsic(b).0 - fixed).max(0.0));
                }
                rw
            }
            None if s.width_intrinsic == 5 => (avail - mh - hb).max(0.0),
            None => {
                // The intrinsic sizes count percentage margins and padding
                // as zero; the space available takes them off resolved.
                let (mn, mx) = self.intrinsic(b);
                let fixed = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0) + s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
                match s.width_intrinsic {
                    2 => (mn - fixed).max(0.0),
                    3 => (mx - fixed).max(0.0),
                    4 => {
                        let limit_avail = s.width_fit_limit.as_ref().map_or(avail, |l| l.resolve(cw));
                        (mx - fixed).min(limit_avail - mh - hb).max(mn - fixed)
                    }
                    _ => (mx - fixed).min(avail - mh - hb).max(mn - fixed),
                }
            }
        };
        let mut width = clamp_width(&s, content, hb, cw) + hb;
        if (s.min_width_intrinsic != 0 || s.max_width_intrinsic != 0) && matches!(b.kind, Kind::Block | Kind::Flex | Kind::Grid | Kind::Table { .. }) {
            let need_intr = matches!(s.min_width_intrinsic, 1..=3) || matches!(s.max_width_intrinsic, 1..=3);
            let (mn, mx) = if need_intr {
                let saved_iow = std::mem::replace(&mut self.ignore_own_width, true);
                let (imin, imax) = self.intrinsic(b);
                self.ignore_own_width = saved_iow;
                let fixed_mh = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                ((imin - fixed_mh).max(hb), (imax - fixed_mh).max(hb))
            } else {
                (hb, hb)
            };
            let inner_avail = (avail - mh).max(0.0);
            let resolve_kw = |kw: u8| match kw {
                1 => mx.min(inner_avail.max(mn)),
                2 => mn,
                3 => mx,
                5 => inner_avail.max(hb),
                _ => 0.0,
            };
            if s.max_width_intrinsic != 0 {
                width = width.min(resolve_kw(s.max_width_intrinsic));
                if !s.min_width_auto && s.min_width_intrinsic == 0 {
                    let mw = s.min_width.resolve(cw);
                    let floor = if s.border_box { mw.max(hb) } else { mw + hb };
                    width = width.max(floor);
                }
            }
            if s.min_width_intrinsic != 0 {
                width = width.max(resolve_kw(s.min_width_intrinsic));
            }
        }
        let fit_avail = (avail - mh).max(0.0);
        if let Size::Len(max_l) = &s.max_width {
            if max_l.calc_size_basis().is_some() {
                let mw = self.resolve_calc_size_width(b, max_l, cw, fit_avail, hb, true);
                width = width.min(if s.border_box { mw.max(hb) } else { mw + hb });
            }
        }
        if s.min_width.calc_size_basis().is_some() {
            let mw = self.resolve_calc_size_width(b, &s.min_width, cw, fit_avail, hb, true);
            width = width.max(if s.border_box { mw.max(hb) } else { mw + hb });
        }
        if matches!(b.kind, Kind::Table { .. }) {
            return width.max(self.intrinsic(b).0 - margin(&s.margin[1], 0.0) - margin(&s.margin[3], 0.0));
        }
        width
    }

    // ----- Block layout --------------------------------------------------------------------

    pub(crate) fn layout_block(&mut self, b: &'b BlockBox, p: Place) -> BlockResult {
        if b.style.orthogonal != 0 {
            return self.layout_orthogonal(b, p);
        }
        let can_cache = self.measuring > 0
            && self.clamp.is_none()
            && (p.bfc || self.floats.last().is_none_or(Vec::is_empty))
            && self.subgrids.is_empty()
            && self.inline_ch.is_none()
            && self.abs_forced_h.is_none()
            && !self.ignore_own_width
            && !(b.node.is_some() && b.node == self.root);
        if can_cache {
            let key = MeasureKey::new(b, &p, self.scroller_heights.last().map(|&(_, h)| h));
            if let Some(cached) = self.measure_cache.get(&key) {
                let mut r = cached.clone();
                if p.y != 0.0 {
                    r.first_baseline = r.first_baseline.map(|v| v + p.y);
                    r.last_baseline = r.last_baseline.map(|v| v + p.y);
                }
                return r;
            }
            let mut r = self.layout_block_inner(b, Place { x: 0.0, y: 0.0, ..p });
            if p.bfc || self.floats.last().is_none_or(Vec::is_empty) {
                self.measure_cache.insert(key, r.clone());
            }
            if p.y != 0.0 {
                r.first_baseline = r.first_baseline.map(|v| v + p.y);
                r.last_baseline = r.last_baseline.map(|v| v + p.y);
            }
            return r;
        }
        self.layout_block_inner(b, p)
    }

    fn layout_block_inner(&mut self, b: &'b BlockBox, p: Place) -> BlockResult {
        let s = b.style.clone();
        let cw = p.cw;
        let mut pad = [s.padding[0].resolve(cw), s.padding[1].resolve(cw), s.padding[2].resolve(cw), s.padding[3].resolve(cw)];
        let bw = s.border_width;
        let hb = pad[1] + pad[3] + bw[1] + bw[3];
        let mut vb = pad[0] + pad[2] + bw[0] + bw[2];
        let (ml_auto, mr_auto) = (s.margin[3].is_auto(), s.margin[1].is_auto());
        let mut ml = margin(&s.margin[3], cw);
        let mr = margin(&s.margin[1], cw);

        let is_table = matches!(b.kind, Kind::Table { .. });
        // Resolve effective `justify-self` for in-flow block-level boxes (CSS Align 3 §6.2).
        // Anonymous blocks do not inherit `justify-items` (CSSWG #11461), and explicit
        // `auto` margins take precedence over `justify-self`.
        let eff_justify: Option<(slop_style::Align, bool)> = if p.forced_width.is_none() && !p.item && !ml_auto && !mr_auto && !self.is_root(b) {
            match s.justify_self {
                Some(_) if s.justify_self_normal => None,
                Some(al) => Some((al, s.justify_self_safe)),
                None if b.node.is_some() => p.justify_items,
                None => None,
            }
        } else {
            None
        };
        let justify_shrink = eff_justify.is_some_and(|(al, _)| al != slop_style::Align::Stretch);
        let mut table_columns = None;
        let avail_cw = p.avail_w.unwrap_or(cw);
        let width = match p.forced_width {
            Some(w) => w,
            None => {
                let avail_w = (avail_cw - ml - mr).max(0.0);
                let resolved_w = match &s.width {
                    Size::Len(l) => Some(self.resolve_calc_size_width(b, l, cw, avail_w, hb, false)),
                    Size::Auto => None,
                };
                let mut w = match resolved_w {
                    Some(w) if is_table => {
                        let min = self.intrinsic(b).0 - margin(&s.margin[1], 0.0) - margin(&s.margin[3], 0.0);
                        (clamp_width(&s, if s.border_box { w - hb } else { w }, hb, cw) + hb).max(min)
                    }
                    Some(w) => clamp_width(&s, if s.border_box { w - hb } else { w }, hb, cw) + hb,
                    None if s.width_intrinsic == 5 => {
                        let w = clamp_width(&s, (avail_cw - ml - mr - hb).max(0.0), hb, cw) + hb;
                        if is_table {
                            let min = self.intrinsic(b).0 - margin(&s.margin[1], 0.0) - margin(&s.margin[3], 0.0);
                            w.max(min)
                        } else {
                            w
                        }
                    }
                    None if s.width_fit && matches!(b.kind, Kind::Block | Kind::Flex | Kind::Grid | Kind::Table { .. } | Kind::RubyPair(_)) => {
                        let avail = (avail_cw - ml - mr).max(0.0);
                        match s.width_intrinsic {
                            2 => {
                                let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                                let mn = (self.intrinsic(b).0 - mh0).max(hb);
                                clamp_width(&s, mn - hb, hb, cw) + hb
                            }
                            3 => {
                                let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                                let mx = (self.intrinsic(b).1 - mh0).max(hb);
                                clamp_width(&s, mx - hb, hb, cw) + hb
                            }
                            4 => {
                                let limit_avail = s.width_fit_limit.as_ref().map_or(avail, |l| l.resolve(cw));
                                self.fit_width_in(b, cw, limit_avail)
                            }
                            _ => self.fit_width_in(b, cw, avail),
                        }
                    }
                    None if is_table => {
                        let avail = (avail_cw - ml - mr - hb).max(0.0);
                        let (cols, used) = self.table_columns(b, avail, false);
                        // A table is at least as wide as its captions and min-content need (CSS Tables 3 §4.2).
                        let caption_min = match &b.kind {
                            Kind::Table { captions, .. } => captions.iter().map(|c| self.intrinsic(c).0).fold(0.0, f32::max),
                            _ => 0.0,
                        };
                        let min = self.intrinsic(b).0 - margin(&s.margin[1], 0.0) - margin(&s.margin[3], 0.0);
                        let final_w = (clamp_width(&s, used, hb, cw) + hb).max(caption_min).max(min);
                        if (final_w - hb - used).abs() < 0.01 {
                            table_columns = Some(cols);
                        }
                        final_w
                    }
                    None if b.node.is_some_and(|n| self.buttons.contains(&n)) => {
                        let avail = (avail_cw - ml - mr).max(0.0);
                        self.fit_width_in(b, cw, avail)
                    }
                    None => match ratio_width(&s, cw) {
                        Some(w) => {
                            let mut rw = w - hb;
                            if s.min_width_auto && !s.overflow_sc_x && !matches!(&b.content, Content::Inline(items) if matches!(items.as_slice(), [Item::Replaced(_)])) {
                                let fixed = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0) + s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
                                rw = rw.max((self.intrinsic(b).0 - fixed).max(0.0));
                            }
                            clamp_width(&s, rw, hb, cw) + hb
                        }
                        None if justify_shrink => self.fit_width_in(b, cw, (avail_cw - ml - mr).max(0.0)),
                        None => clamp_width(&s, avail_cw - ml - mr - hb, hb, cw) + hb,
                    },
                };
                if (s.min_width_intrinsic != 0 || s.max_width_intrinsic != 0) && matches!(b.kind, Kind::Block | Kind::Flex | Kind::Grid | Kind::Table { .. }) {
                    let need_intr = matches!(s.min_width_intrinsic, 1..=3) || matches!(s.max_width_intrinsic, 1..=3);
                    let (mn, mx) = if need_intr {
                        let saved_iow = std::mem::replace(&mut self.ignore_own_width, true);
                        let (imin, imax) = self.intrinsic(b);
                        self.ignore_own_width = saved_iow;
                        let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                        ((imin - mh0).max(hb), (imax - mh0).max(hb))
                    } else {
                        (hb, hb)
                    };
                    let avail = (avail_cw - ml - mr).max(0.0);
                    let resolve_kw = |kw: u8| match kw {
                        1 => mx.min(avail.max(mn)),
                        2 => mn,
                        3 => mx,
                        5 => avail.max(hb),
                        _ => 0.0,
                    };
                    if s.max_width_intrinsic != 0 {
                        w = w.min(resolve_kw(s.max_width_intrinsic));
                        if !s.min_width_auto && s.min_width_intrinsic == 0 {
                            let mw = s.min_width.resolve(cw);
                            let floor = if s.border_box { mw.max(hb) } else { mw + hb };
                            w = w.max(floor);
                        }
                    }
                    if s.min_width_intrinsic != 0 {
                        w = w.max(resolve_kw(s.min_width_intrinsic));
                    }
                }
                if let Size::Len(max_l) = &s.max_width {
                    if max_l.calc_size_basis().is_some() {
                        let mw = self.resolve_calc_size_width(b, max_l, cw, avail_w, hb, false);
                        let cap = if s.border_box { mw.max(hb) } else { mw + hb };
                        w = w.min(cap);
                    }
                }
                if s.min_width.calc_size_basis().is_some() {
                    let mw = self.resolve_calc_size_width(b, &s.min_width, cw, avail_w, hb, false);
                    let floor = if s.border_box { mw.max(hb) } else { mw + hb };
                    w = w.max(floor);
                }
                w
            }
        };

        if p.forced_width.is_none() && !p.item {
            let remaining = avail_cw - width - ml - mr;
            if ml_auto && mr_auto {
                ml = (remaining / 2.0).max(0.0);
            } else if ml_auto {
                ml = remaining.max(0.0);
            } else if let Some((al, safe)) = eff_justify {
                let logical = al.logical(p.rtl, s.direction.is_rtl());
                let off = match logical {
                    slop_style::Align::Center => remaining * 0.5,
                    slop_style::Align::End | slop_style::Align::LastBaseline => remaining,
                    _ => 0.0,
                };
                let off = if safe { off.max(0.0) } else { off };
                ml += if p.rtl { remaining - off } else { off };
            } else if p.center && !mr_auto && ml == 0.0 && mr == 0.0 {
                ml = (remaining / 2.0).max(0.0);
            } else if p.rtl && !mr_auto {
                // Over-constrained in a right-to-left block: the left margin
                // is what gives, negative if it must (CSS 2.1 10.3.3).
                ml += remaining;
            }
        }

        let (y, bx) = (p.y, p.x + ml);
        let cx = bx + bw[3] + pad[3];
        let cy = y + bw[0] + pad[0];
        let content_w = (width - hb).max(0.0);
        let start = self.mark();
        let is_root = self.is_root(b);
        let my_persp = self.parent_perspective.take();
        let my_parent_p3d = self.parent_preserve_3d;
        let my_p3d_bf_hidden = self.parent_preserve_3d_bf_hidden;
        let flatten_3d = std::mem::replace(&mut self.flatten_abs_in_3d, false);
        let outer_node = std::mem::replace(&mut self.current_block_node, b.node);

        // A relatively positioned box paints with the other positioned
        // layers, in document order (CSS 2.1 appendix E, step 8). With a
        // z-index it is also a stacking context of its own, and so is a
        // transformed box, whose layer is drawn through its transform.
        let has_clip_polygon = matches!(
            s.clip_shape,
            Some(
                slop_style::ClipShape::Polygon { .. }
                    | slop_style::ClipShape::Shape(_)
                    | slop_style::ClipShape::Path { .. }
                    | slop_style::ClipShape::Url(_)
            )
        );
        // A mask applies to the box and its descendants as one group (CSS
        // Masking 1, 7), drawn as a layer of its own. A box with nothing in
        // it but its background (an icon) keeps the cheaper path: its
        // background is painted through the mask directly.
        let mask_group = !s.mask.is_empty() && !is_root && !(s.visible && mask_leaf(b, &s));
        let compositor_layer = (s.compositor_transform || s.layer_opacity.is_some()) && b.node.is_some();
        let own_plane_override = my_p3d_bf_hidden && !s.backface_hidden;
        let transformed = (s.has_transform()
            || s.will_change_transform
            || s.preserve_3d
            || s.backface_hidden
            || own_plane_override
            || s.has_filter
            || s.filter.is_some()
            || s.filter_blur > 0.0
            || s.filter_shadow.is_some()
            || s.mix_blend_mode != slop_style::BlendMode::Normal
            || has_clip_polygon
            || mask_group
            || compositor_layer)
            && !is_root;
        let wc_context = s.will_change_stacking_context || (s.will_change_z_index && (s.is_positioned() || p.item));
        let persp_context = (s.perspective.is_some() || s.contain_layout || s.contain_paint || s.isolation_isolate || wc_context) && !is_root;
        let item_z = p.item && s.z_index.is_some() && !s.is_out_of_flow();
        let relative = (matches!(s.position, Position::Relative | Position::Sticky) || transformed || persp_context || item_z) && !is_root;
        let context = relative && (s.z_index.is_some() || transformed || persp_context);
        let layer_z = if s.is_positioned() || p.item { s.z_index.unwrap_or(0) } else { 0 };
        let emit = self.measuring == 0;
        let layer_at = self.items.len();
        let mut outer_stack = None;
        let layer_node = b.node.or_else(|| match &b.content {
            Content::Inline(items) => match items.as_slice() {
                [Item::Replaced(r)] => Some(r.node),
                _ => None,
            },
            _ => None,
        });
        if emit && relative {
            let order = if self.flex_order_paint.is_some() {
                0x8000_0000 | self.next_order()
            } else {
                self.layer_order(layer_node, self.last_tree_order)
            };
            let is_context = context || s.position == Position::Sticky;
            self.items.push(DisplayItem::PushLayer { z: layer_z, order, transform: None, escapes: false, context: is_context, fixed: false });
            outer_stack = Some(self.enter_layer(layer_z, layer_node, is_context));
        }
        // A sticky box: its content follows the scroll position, within its
        // containing block. The bracket's geometry is filled in once it is known.
        let sticky = if emit {
            self.sticky_insets(&s).map(|(top, bottom, left, right)| {
                let sticky_margins = [
                    margin(&s.margin[0], p.cw).max(0.0),
                    margin(&s.margin[1], p.cw).max(0.0),
                    margin(&s.margin[2], p.cw).max(0.0),
                    margin(&s.margin[3], p.cw).max(0.0),
                ];
                self.items.push(DisplayItem::PushSticky {
                    box_rect: [bx, y, width, 0.0],
                    cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                    top,
                    bottom,
                    left,
                    right,
                    rtl: false,
                });
                let i = self.items.len() - 1;
                self.stickies.push((i, self.depth, sticky_margins));
                i
            })
        } else {
            None
        };
        // clip-path (inset / circle / ellipse) cuts the whole box, shadows included.
        // Final geometry (including percentage heights and radii) is filled in
        // once the box's height is known. (`polygon()` is carried on `Transform`.)
        let clip_path = if emit {
            s.clip_shape
                .as_ref()
                .filter(|sh| {
                    !is_root
                        && !matches!(
                            sh,
                            slop_style::ClipShape::Polygon { .. }
                                | slop_style::ClipShape::Shape(_)
                                | slop_style::ClipShape::Path { .. }
                                | slop_style::ClipShape::Url(_)
                        )
                })
                .map(|_| {
                    self.items.push(DisplayItem::PushClip { x: bx, y, w: width, h: 0.0, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: true });
                    self.items.len() - 1
                })
        } else {
            None
        };
        // clip: rect() crops an absolutely positioned box (CSS 2.1 11.1.2).
        let clip_rect = if emit {
            s.clip_rect.filter(|_| s.is_out_of_flow() && !is_root).map(|[t, r, _, l]| {
                let (t, l) = (t.unwrap_or(0.0), l.unwrap_or(0.0));
                let r = r.unwrap_or(width);
                self.items.push(DisplayItem::PushClip { x: bx + l, y: y + t, w: (r - l).max(0.0), h: 0.0, radii: [0.0; 4], corner_shape: [1.0; 4], positioned: true });
                (self.items.len() - 1, t)
            })
        } else {
            None
        };
        // Registered before the content so ancestors come before descendants.
        // `visibility: hidden` and `pointer-events: none` are not hit, but
        // still keep their box for geometry (`offsetLeft`, `getBoundingClientRect`).
        let hit = if emit {
            b.node.map(|node| {
                self.push_box(bx, y, width, 0.0, node, s.visible && s.pointer_events && !s.inert);
                // CSS 2.1 Appendix E.2: a stacking context's own background/border
                // (Step 1) sits below its negative z-index descendants (Step 2) and
                // its in-flow descendants (Step 3). Tag the context root's own box
                // with `(i32::MIN, 0)` inside its context so `stacked_above` orders
                // `z-index: -1` children above it without changing its order among
                // outer siblings.
                if !self.stack_tail_auto
                    && !is_root
                    && let Some(&last) = self.stack.last()
                    && self.tree_order.get(node).copied() == Some(last.1)
                {
                    let mut bg_stack = (*self.stack).clone();
                    bg_stack.push((i32::MIN, 0));
                    if let Some(area) = self.boxes.last_mut() {
                        area.stack = std::sync::Arc::new(bg_stack);
                    }
                }
                self.boxes.len() - 1
            })
        } else {
            None
        };
        let hide_empty_cell = matches!(b.kind, Kind::Cell { .. }) && !s.border_collapse && s.empty_cells_hide && crate::table::is_empty_cell(b);
        let paint_bg = s.visible && !hide_empty_cell && !(b.node.is_some() && b.node == self.propagated);
        let shadows = if hide_empty_cell { 0..0 } else { self.shadows(&s, bx, y, width, 0.0) };
        // What is behind a box with a backdrop blur is blurred first. The
        // blurred backdrop is part of the box, so it fades with the box's
        // opacity: nothing at 0 (an overlay waiting to be shown), and in
        // between a weaker blur stands in for a blend with the sharp page.
        let opacity_clamped = s.paint_opacity.clamp(0.0, 1.0);
        let backdrop_blur = s.backdrop_blur * opacity_clamped;
        let backdrop_filter = (opacity_clamped > 0.01)
            .then(|| {
                s.backdrop_filter.as_ref().and_then(|ops| {
                    let resolved = resolve_filter_ops(self.doc, ops)?;
                    if (opacity_clamped - 1.0).abs() < 1e-4 {
                        Some(resolved)
                    } else {
                        Some(std::sync::Arc::from(
                            resolved
                                .iter()
                                .map(|op| match op {
                                    slop_style::FilterOp::Blur(b) => slop_style::FilterOp::Blur(b * opacity_clamped),
                                    other => other.clone(),
                                })
                                .collect::<Vec<_>>(),
                        ))
                    }
                })
            })
            .flatten();
        let backdrop = (emit && (backdrop_blur > 0.01 || backdrop_filter.is_some()) && s.visible && !is_root).then(|| {
            self.items.push(DisplayItem::Backdrop { x: bx, y, w: width, h: 0.0, blur: backdrop_blur, filter: backdrop_filter, radii: [0.0; 4] });
            self.items.len() - 1
        });
        // The colour shows within the box `background-clip` gives.
        // For a cell in a border-collapsed table, `border-box` clips to the
        // cell's grid area (inset by half the collapsed border on each side)
        // so it does not bleed into neighboring cells' border space.
        let is_collapsed_cell = matches!(b.kind, Kind::Cell { .. }) && s.border_collapse;
        let color_inset = match s.background_clip {
            0 | slop_style::background::BOX_BORDER_AREA if is_collapsed_cell => [bw[0] / 2.0, bw[1] / 2.0, bw[2] / 2.0, bw[3] / 2.0],
            0 | slop_style::background::BOX_BORDER_AREA => [0.0; 4],
            1 => bw,
            2 => [bw[0] + pad[0], bw[1] + pad[1], bw[2] + pad[2], bw[3] + pad[3]],
            _ => [0.0; 4],
        };
        let propagated = b.node.is_some() && b.node == self.propagated;
        let is_local_scroll_box = emit
            && s.visible
            && !hide_empty_cell
            && !is_root
            && !propagated
            && s.overflow_scroll_container
            && (s.overflow_hidden || s.contain_paint);
        let skip_bg_color = s.background_clip == slop_style::background::BOX_TEXT
            || (s.background_clip == slop_style::background::BOX_BORDER_AREA && bw == [0.0; 4]);
        let local_bg_color = is_local_scroll_box
            && paint_bg
            && !skip_bg_color
            && (s.mask.is_empty() || mask_group)
            && s.background_attachment_local
            && s.background_color.is_visible();
        let bg_blended = emit
            && s.visible
            && !hide_empty_cell
            && s.background.iter().any(|l| l.blend_mode != slop_style::BlendMode::Normal)
            && (s.mask.is_empty() || mask_group);
        if bg_blended {
            self.items.push(DisplayItem::PushTransform(Box::new(crate::isolating_transform([0.0; 4], slop_style::BlendMode::Normal))));
        }
        let bg = if emit && paint_bg && !skip_bg_color && !local_bg_color && (s.mask.is_empty() || mask_group) {
            let bg = self.background_for(b.node, &s, s.background_color, bx + color_inset[3], y + color_inset[0], (width - color_inset[1] - color_inset[3]).max(0.0), 0.0);
            // Inside the border/padding, compute inner radii from the border-box radii.
            if let (Some(i), true) = (bg, color_inset != [0.0; 4]) {
                if let DisplayItem::RoundRect { radii, .. } = &mut self.items[i] {
                    *radii = crate::inner_radii(crate::radii(&s, width, 0.0), color_inset);
                }
            }
            bg
        } else {
            None
        };
        let mask = (emit && s.visible && !s.mask.is_empty() && !mask_group).then(|| {
            let color = if paint_bg { s.background_color } else { slop_style::Color::TRANSPARENT };
            Box::new(crate::MaskFill { layers: s.mask.clone(), color: crate::rgb(color), alpha: crate::alpha(color, s.paint_opacity), items: Vec::new(), groups: Vec::new() })
        });
        // `background-attachment: local` layers on a scroll container are
        // emitted inside the scroll clip & `PushScroll` so they scroll with content.
        let local_layers: Vec<slop_style::BgLayer> = if is_local_scroll_box
            && mask.is_none()
            && s.background.iter().any(|l| l.local)
        {
            s.background.iter().filter(|l| l.local).cloned().collect()
        } else {
            Vec::new()
        };
        let outer_bg_layers = if local_layers.is_empty() {
            s.background.clone()
        } else {
            std::sync::Arc::new(s.background.iter().filter(|l| !l.local).cloned().collect())
        };
        let images = if emit && s.visible && !hide_empty_cell && (!outer_bg_layers.is_empty() || mask.is_some()) {
            self.items.push(DisplayItem::Backgrounds { paint: [0.0; 4], area: [0.0; 4], radii: [0.0; 4], layers: outer_bg_layers, opacity: s.paint_opacity, node: b.node.map_or(u32::MAX, |n| n as u32), items: Vec::new(), mask, edges: [bw, pad] });
            Some(self.items.len() - 1)
        } else {
            None
        };
        if bg_blended {
            self.items.push(DisplayItem::PopTransform);
        }
        // Inset box-shadows paint above the background and below the border and
        // content, clipped to the padding box (CSS Backgrounds 3 §7.1).
        let inset_shadows = if hide_empty_cell { 0..0 } else { self.inset_shadows(&s, bx, y, width, 0.0, bw) };
        // The border is painted with the background, before the content (CSS
        // 2.1 E.2): a child pulled over it by a negative margin covers it.
        // Its height is set once the content is laid out.
        let border_slot = if hide_empty_cell { None } else { self.borders_for(b.node, &s, bx, y, width, 0.0) };
        if emit && (context || (s.is_out_of_flow() && s.z_index.is_some())) {
            self.items.push(DisplayItem::LayerContent);
        }
        let clip = if emit && (s.overflow_hidden || s.contain_paint) && !is_root {
            let positioned = s.is_positioned() || s.has_transform() || s.perspective.is_some() || s.will_change_abspos_cb || s.contain_paint || s.contain_layout;
            self.items.push(DisplayItem::PushClip { x: bx + bw[3], y: y + bw[0], w: (width - bw[1] - bw[3]).max(0.0), h: 0.0, radii: [0.0; 4], corner_shape: s.corner_shape, positioned });
            Some(self.items.len() - 1)
        } else {
            None
        };

        // Heights: definite ones are known before the content is laid out.
        let eff_ch = p.ch.or(p.quirks_ch);
        let against = |l: &Length| if l.has_percentage() { eff_ch.map(|ch| l.resolve(ch)) } else { Some(l.resolve(0.0)) };
        let to_content = |h: f32| (if s.border_box { h - vb } else { h }).max(0.0);
        // CSS Sizing 4 §4.1: stretch-fit block size resolves against definite `p.ch`
        // (never `quirks_ch` — WHATWG Quirks Mode §3.2), subtracting non-collapsing margins and border/padding.
        let mt_v = if p.collapse_mt { 0.0 } else { margin(&s.margin[0], cw) };
        let mb_v = if p.collapse_mb { 0.0 } else { margin(&s.margin[2], cw) };
        let stretch_h = p.ch.map(|ch| (ch - mt_v - mb_v - vb).max(0.0));
        let is_table_cell = s.display == Display::TableCell;
        let min_h = if is_table_cell {
            0.0
        } else if s.min_height_intrinsic == 5 {
            stretch_h.unwrap_or(0.0)
        } else if let Some(basis) = s.min_height.calc_size_basis() {
            match basis {
                slop_style::values::CalcSizeBasis::Any => {
                    to_content(s.min_height.resolve_with_size(eff_ch.unwrap_or(0.0), 0.0).max(0.0))
                }
                slop_style::values::CalcSizeBasis::Stretch => stretch_h.map_or(0.0, |sh| {
                    let size_px = if s.border_box { sh + vb } else { sh };
                    to_content(s.min_height.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0))
                }),
                _ => 0.0,
            }
        } else {
            against(&s.min_height).map_or(0.0, to_content)
        };
        let max_h = if is_table_cell {
            None
        } else if s.max_height_intrinsic == 5 {
            stretch_h
        } else {
            match &s.max_height {
                Size::Len(l) if l.calc_size_basis().is_some() => match l.calc_size_basis() {
                    Some(slop_style::values::CalcSizeBasis::Any) => {
                        Some(to_content(l.resolve_with_size(eff_ch.unwrap_or(0.0), 0.0).max(0.0)))
                    }
                    Some(slop_style::values::CalcSizeBasis::Stretch) => stretch_h.map(|sh| {
                        let size_px = if s.border_box { sh + vb } else { sh };
                        to_content(l.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0))
                    }),
                    _ => None,
                },
                Size::Len(l) => against(l).map(to_content),
                Size::Auto => None,
            }
        };
        let limit = |h: f32| max_h.map_or(h, |m| h.min(m)).max(min_h);
        let definite = match p.forced_height {
            Some(h) => Some((h - vb).max(0.0)),
            None if p.ignore_height => None,
            None => match &s.height {
                Size::Auto if s.height_intrinsic == 5 => stretch_h.map(limit),
                Size::Len(l) if l.calc_size_basis().is_some() => match l.calc_size_basis() {
                    Some(slop_style::values::CalcSizeBasis::Any) => {
                        Some(limit(to_content(l.resolve_with_size(eff_ch.unwrap_or(0.0), 0.0).max(0.0))))
                    }
                    Some(slop_style::values::CalcSizeBasis::Stretch) => stretch_h.map(|sh| {
                        let size_px = if s.border_box { sh + vb } else { sh };
                        limit(to_content(l.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0)))
                    }),
                    _ => None,
                },
                Size::Len(l) => against(l).map(to_content).map(limit),
                Size::Auto => None,
            },
        };
        // `aspect-ratio`: an automatic height follows the width. Content may
        // still make a box that does not clip it taller (CSS Sizing 4, 5.1),
        // but the ratio-derived height is definite for percentage-height
        // children and flex column wrapping.
        let ratio_h = match (definite, s.aspect_ratio) {
            (None, Some(r)) if r > 0.0 => {
                let border_box_w = width;
                Some(if s.border_box && !s.aspect_auto { to_content(border_box_w / r) } else { content_w / r })
            }
            _ => None,
        };
        let definite = definite.or(ratio_h.filter(|_| s.overflow_sc_y || !s.min_height_auto).map(limit));
        let pct_h = if p.indefinite_height { None } else { definite.or(ratio_h.map(limit)) };
        // WHATWG Quirks Mode §3.2 (percentage height calculation quirk): auto-height
        // block boxes pass a quirks-mode percentage-height basis down to
        // percentage-height descendants without making relative `top`/`bottom` resolve.
        let child_quirks_ch = if self.quirks
            && pct_h.is_none()
            && matches!(b.kind, Kind::Block)
            && s.height.is_auto()
            && !p.indefinite_height
            && !s.is_out_of_flow()
        {
            if is_root {
                let mt = margin(&s.margin[0], cw);
                let mb = margin(&s.margin[2], cw);
                Some((self.viewport.height - vb - mt - mb).max(0.0))
            } else {
                eff_ch.map(|c| (c - vb).max(0.0))
            }
        } else {
            None
        };
        // A scroll container's fixed block-size, or else its max-block-size, is
        // the space orthogonal flows inside fit their inline size to (CSS
        // Writing Modes 3 §7.3.1).
        let scrollers = self.scroller_heights.len();
        if s.overflow_scroll_container && !is_root {
            let is_horiz = s.writing_mode == crate::orient::HORIZONTAL;
            let vp_block = if is_horiz { self.viewport.height } else { self.viewport.width };
            // Only the nearest one counts: without a fixed size, the
            // viewport's; never more than the viewport.
            let h = definite.or(max_h.map(|m| m.max(min_h))).unwrap_or(vp_block);
            self.scroller_heights.push((is_horiz, h.min(vp_block)));
            if !s.width.is_auto() || !s.max_width.is_auto() {
                let vp_inline = if is_horiz { self.viewport.width } else { self.viewport.height };
                self.scroller_heights.push((!is_horiz, content_w.min(vp_inline)));
            }
        }
        let scrollports = self.scrollports.len();
        if s.overflow_scroll_container && !is_root {
            let prev = self.scrollports.last().copied().unwrap_or((self.viewport.width, self.viewport.height));
            let sp_w = if s.overflow_sc_x { (width - bw[1] - bw[3]).max(0.0) } else { prev.0 };
            let sp_h = if s.overflow_sc_y {
                definite
                    .or(max_h.map(|m| m.max(min_h)))
                    .map(|h| (h + pad[0] + pad[2]).max(0.0))
                    .unwrap_or(self.viewport.height)
            } else {
                prev.1
            };
            self.scrollports.push((sp_w, sp_h));
        }

        if let Some(order) = b.node.and_then(|n| self.tree_order.get(n).copied()) {
            self.last_tree_order = order;
        }
        let bfc = p.bfc || self.establishes_bfc(b);
        if bfc {
            self.floats.push(Vec::new());
        }
        // Paint/layout containment, transforms, perspective, filters, and
        // `backface-visibility: hidden` inside a 3D rendering context also
        // establish a containing block for fixed/abs-positioned descendants.
        let fixed_cb = !is_root
            && (s.has_transform()
                || s.perspective.is_some()
                || s.preserve_3d
                || (s.backface_hidden && my_parent_p3d)
                || s.has_filter
                || s.filter.is_some()
                || s.filter_blur > 0.0
                || s.filter_shadow.is_some()
                || s.contain_paint
                || s.contain_layout
                || s.will_change_cb);
        let containing = s.is_positioned() || is_root || fixed_cb || s.will_change_abspos_cb;
        let mut grid_lines = None;
        if containing {
            self.positioned.push(Vec::new());
            if fixed_cb {
                self.fixed_containing.push(self.positioned.len() - 1);
            }
        }

        if let Some(doc) = self.debug {
            let label = match b.node.and_then(|n| doc.element(n)) {
                Some(e) => format!("<{}{}{}>", e.name, e.attr("id").map(|i| format!(" #{i}")).unwrap_or_default(), e.attr("class").map(|c| format!(" .{}", c.split_whitespace().collect::<Vec<_>>().join("."))).unwrap_or_default()),
                None => "(anonymous)".into(),
            };
            eprintln!("{}{label} {:?} x={:.0} y={:.0} w={:.0} cw={:.0}", "  ".repeat(self.depth), s.display, bx, y, width, cw);
        }
        self.depth += 1;
        // Flex and grid containers treat a minimum height as room to distribute.
        // A height from `aspect-ratio` is room to distribute too.
        let avail_h = definite.or(ratio_h.map(limit)).or((min_h > 0.0).then_some(min_h));
        let est_cb_h = avail_h.map_or(p.ch.unwrap_or(0.0), |h| h + vb);
        let est_cb_radii = std::array::from_fn(|k| s.border_radius[k].resolve(width).min(est_cb_h * 0.5).max(0.0));
        self.motion_cb_stack.push(crate::motion::MotionCb {
            border_box: [bx, y, width, est_cb_h],
            padding_box: [bx + bw[3], y + bw[0], (width - bw[1] - bw[3]).max(0.0), (est_cb_h - bw[0] - bw[2]).max(0.0)],
            content_box: [cx, cy, content_w, (est_cb_h - vb).max(0.0)],
            border_radii: est_cb_radii,
            border_widths: bw,
            paddings: pad,
        });
        let persp_items_start = self.items.len();
        if let Some(d) = s.perspective {
            let ph = avail_h.map_or(0.0, |h| h + vb);
            self.parent_perspective = Some((b.node, d.max(1.0), [bx + s.perspective_origin[0].resolve(width), y + s.perspective_origin[1].resolve(ph)]));
        }
        self.parent_preserve_3d = s.preserve_3d;
        self.parent_preserve_3d_bf_hidden = s.preserve_3d && s.backface_hidden;
        // line-clamp: lines inside the same BFC count against the limit;
        // independent BFCs suspend an outer clamp while they lay out.
        let sets_clamp = s.continue_mode != slop_style::ContinueMode::Normal
            && matches!(b.kind, Kind::Block | Kind::Cell { .. });
        let outer_clamp = if sets_clamp || bfc { self.clamp.take() } else { None };
        if sets_clamp {
            let room = definite.or(max_h.map(|m| m.max(min_h)));
            self.clamp = match s.max_lines {
                slop_style::MaxLines::Auto => room.map(|h| crate::Clamp {
                    left: u32::MAX,
                    bottom: Some(cy + h),
                    ellipsis: s.block_ellipsis.clone(),
                    last: None,
                    cut: false,
                }),
                slop_style::MaxLines::Lines(n) => Some(crate::Clamp {
                    left: n,
                    bottom: None,
                    ellipsis: s.block_ellipsis.clone(),
                    last: None,
                    cut: false,
                }),
                slop_style::MaxLines::LinesAuto(n) => Some(crate::Clamp {
                    left: n,
                    bottom: room.map(|h| cy + h),
                    ellipsis: s.block_ellipsis.clone(),
                    last: None,
                    cut: false,
                }),
            };
        }
        // Multi-column: CSS Multicol 1 §3.4 pseudo-algorithm. Content flows in
        // one column of the column width, and is then distributed across columns.
        let col_definite = match (definite, s.column_height) {
            (Some(d), Some(ch)) => Some(d.min(ch)),
            (Some(d), None) => Some(d),
            (None, Some(ch)) => Some(ch),
            (None, None) => None,
        };
        let columns = match (&b.kind, s.column_count, s.column_width) {
            (Kind::Block | Kind::Cell { .. }, count, width) if count.is_some() || width.is_some() => {
                let gap = if s.column_gap_normal { s.font_size } else { s.column_gap.resolve(content_w).max(0.0) };
                let n = match (count, width) {
                    (Some(c), None) => c.max(1),
                    (None, Some(w)) => {
                        let denom = w + gap;
                        if denom > 0.0 { (((content_w + gap) / denom).floor() as u32).max(1) } else { 1 }
                    }
                    (Some(c), Some(w)) => {
                        let denom = w + gap;
                        let from_w = if denom > 0.0 { (((content_w + gap) / denom).floor() as u32).max(1) } else { 1 };
                        c.max(1).min(from_w)
                    }
                    (None, None) => 1,
                };
                // Browsers stop at 1000 columns (Chrome's limit); more would
                // only allocate.
                let n = n.min(1000);
                let col_w = ((content_w + gap) / n as f32 - gap).max(0.0);
                // Keep multicol active even when `n == 1` if a definite height
                // is set, so overflow columns (k >= 1) and column rules work.
                (n > 1 || col_definite.is_some()).then_some((n, col_w, gap))
            }
            _ => None,
        };
        let flow_w = columns.map_or(content_w, |c| c.1.max(1.0));
        let outer_multicol_col_h = if columns.is_some() {
            Some(std::mem::replace(&mut self.multicol_col_h, col_definite))
        } else {
            None
        };
        let outer_multicol_frag = if columns.is_some() {
            Some((
                std::mem::replace(&mut self.multicol_collecting, true),
                self.take_frag_data(),
            ))
        } else {
            None
        };
        let mut cols_balanced = false;
        // `balance_columns` inspects emitted display items to balance column heights,
        // so temporarily suspend measure mode while laying out multicol content and
        // rewind the throwaway items right after balancing.
        let saved_measuring_for_cols = if columns.is_some() && self.measuring > 0 {
            Some(std::mem::replace(&mut self.measuring, 0))
        } else {
            None
        };
        let mut content_start = self.mark();
        let prev_ellipsis_right = std::mem::replace(&mut self.ellipsis_right, 0.0);
        // A table's captions above and below its box.
        let mut caption_space = (0.0f32, 0.0f32);
        // A fieldset's legend: where it interrupts the top border.
        let mut legend_gap: Option<(f32, f32)> = None;
        // CSS Inline 3 §6.2: `text-box-trim` propagates from block containers
        // to their first/last in-flow child block unless blocked by intervening
        // border or padding on that child; the container's own border/padding
        // does not block its own `text-box-trim`.
        let is_block_container = matches!(b.kind, Kind::Block | Kind::Cell { .. });
        let eff_trim_start = is_block_container
            && ((p.trim_start && bw[0] == 0.0 && pad[0] == 0.0) || s.text_box_trim.trims_start());
        let eff_trim_end = is_block_container
            && ((p.trim_end && bw[2] == 0.0 && pad[2] == 0.0) || s.text_box_trim.trims_end());
        let (mut content_h, mut first_baseline, mut last_baseline) = match (&b.kind, &b.content) {
            // content-visibility: hidden: nothing inside is laid out.
            _ if s.content_hidden => (0.0, None, None),
            (Kind::RubyPair(pair), _) => self.layout_ruby_pair(pair, cx, cy, content_w),
            (Kind::Table { captions, .. }, Content::Blocks(_)) => {
                // Captions sit outside the table's border box, as wide as it
                // (CSS 2.1 17.4): laid out inside, then moved out past the
                // border and padding, which `caption_space` keeps off them.
                let mut cy2 = cy;
                for cap in captions.iter().filter(|c| !c.style.caption_bottom) {
                    let cmt = margin(&cap.style.margin[0], width);
                    let cmb = margin(&cap.style.margin[2], width);
                    let from = self.mark();
                    let r = self.layout_block(cap, Place { x: bx, y: cy2 + cmt, cw: width, bfc: true, ..Place::default() });
                    let to = self.mark();
                    self.translate(from, to, 0.0, -(bw[0] + pad[0]));
                    cy2 += cmt + r.height + cmb;
                }
                caption_space.0 = cy2 - cy;
                let cols = table_columns.unwrap_or_else(|| self.table_columns(b, content_w, true).0);
                // Lay out bottom captions first so their height is subtracted from
                // the definite height available to rows, then shift them below rows.
                let bot_start = self.mark();
                let mut bot_y = cy2;
                for cap in captions.iter().filter(|c| c.style.caption_bottom) {
                    let cmt = margin(&cap.style.margin[0], width);
                    let cmb = margin(&cap.style.margin[2], width);
                    let r = self.layout_block(cap, Place { x: bx, y: bot_y + cmt, cw: width, bfc: true, ..Place::default() });
                    bot_y += cmt + r.height + cmb;
                }
                let bot_end = self.mark();
                caption_space.1 = bot_y - cy2;
                // A table's CSS `height` applies to the table grid box (excluding
                // captions), whereas a flex-forced wrapper height includes captions
                // (CSS 2.1 §17.4 / CSS Tables 3).
                let rows_min = if p.forced_height.is_some() {
                    definite.map(|d| (d - caption_space.0 - caption_space.1).max(0.0))
                } else {
                    definite.or((min_h > 0.0).then_some(min_h))
                };
                let (rows_h, first_base, last_base) = self.layout_table_rows(b, &cols, cx, cy2, rows_min);
                if caption_space.1 > 0.0 || bot_start.items != bot_end.items {
                    self.translate(bot_start, bot_end, 0.0, rows_h + bw[2] + pad[2]);
                }
                cy2 += rows_h + caption_space.1;
                (cy2 - cy, first_base, last_base)
            }
            (Kind::Flex, Content::Blocks(items)) => {
                // Column lines break against a definite height or max-height;
                // row single-line containers also clamp cross size against max-height.
                // When `min-height` or `max-height` is an intrinsic keyword
                // (`min-content`/`max-content`), do not let a small fixed `height`
                // constrain wrapping/flexing before the intrinsic height is known.
                let intr_h = p.forced_height.is_none() && (matches!(s.min_height_intrinsic, 1..=3) || matches!(s.max_height_intrinsic, 1..=3));
                let eff_pct_h = if intr_h { None } else { pct_h };
                let wrap_h = eff_pct_h.or(max_h);
                // HTML §15.5.8: a fieldset's anonymous flex content box does not
                // inherit `min-height` from the fieldset element.
                let flex_avail_h = if b.node.is_some_and(|n| self.fieldsets.contains(&n)) {
                    avail_h.filter(|_| eff_pct_h.is_some())
                } else if intr_h {
                    None
                } else {
                    avail_h
                };
                self.flex_content_h = None;
                self.layout_flex(items, &s, cx, cy, content_w, flex_avail_h, wrap_h, eff_pct_h.is_some())
            }
            (Kind::Grid, Content::Blocks(items)) => {
                let mark = self.mark();
                let mut r = self.layout_grid(items, &s, cx, cy, content_w, avail_h, min_h, max_h);
                // A height that only comes from `aspect-ratio` grows to the
                // content, capped by the max height (CSS Sizing 4 §5.1);
                // the tracks are then aligned in that height.
                if definite.is_none() && ratio_h.is_some() && s.min_height_auto && !s.overflow_sc_y {
                    let grown = max_h.map_or(r.0, |m| r.0.min(m));
                    if avail_h.is_some_and(|a| grown > a + 0.01) {
                        self.rewind(mark);
                        r = self.layout_grid(items, &s, cx, cy, content_w, Some(grown), min_h, max_h);
                    }
                }
                grid_lines = self.grid_lines.take();
                if emit {
                    if let (Some(n), Some(tracks)) = (b.node, self.last_grid_tracks.take()) {
                        self.grid_tracks.insert(n, tracks);
                    }
                } else {
                    self.last_grid_tracks = None;
                }
                r
            }
            (_, Content::Inline(items)) => {
                // CSS 2.1 §9.2.1.1: anonymous block boxes are transparent to
                // percentage height resolution for their inline replaced children.
                // When `p.forced_height` is set on a replaced flex item wrapper,
                // keep passing the forced height even if `p.indefinite_height`
                // cleared `pct_h`, so `replaced_size` honors `r.fill_v`.
                let is_replaced_wrapper = b.node.is_none() && matches!(items.as_slice(), [Item::Replaced(_)]);
                let ich = if is_replaced_wrapper && p.forced_height.is_some() {
                    p.forced_height.map(|h| (h - vb).max(0.0))
                } else {
                    pct_h.or(p.ch.filter(|_| b.node.is_none() && matches!(b.kind, Kind::Block) && s.height.is_auto()))
                };
                let outer = std::mem::replace(&mut self.inline_ch, ich);
                let outer_forced = std::mem::replace(&mut self.inline_ch_forced, p.forced_height.is_some());
                let outer_qch = std::mem::replace(&mut self.inline_quirks_ch, child_quirks_ch);
                let outer_ts = std::mem::replace(&mut self.trim_start, eff_trim_start);
                let outer_te = std::mem::replace(&mut self.trim_end, eff_trim_end);
                let r = self.layout_inline(items, &s, cx, cy, flow_w);
                self.trim_end = outer_te;
                self.trim_start = outer_ts;
                self.inline_quirks_ch = outer_qch;
                self.inline_ch = outer;
                self.inline_ch_forced = outer_forced;
                r
            }
            (_, Content::Blocks(children)) => {
                // A formatting context root (also one only by where it is,
                // like a flex item) keeps its children's margins inside.
                let trim_mt = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0 || p.trim_mt;
                let trim_mb = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) != 0 || p.trim_mb;
                let top_consumed = p.top_consumed || trim_mt || (!bfc && self.collapses_top(b));
                let bottom_escapes = !bfc && self.collapses_bottom(b);
                let stretch_collapse_top = !bfc && bw[0] == 0.0 && pad[0] == 0.0;
                let stretch_collapse_bottom = !bfc && bw[2] == 0.0 && pad[2] == 0.0;
                // A fieldset's rendered legend: its first legend child, in
                // flow. It goes on the top border, which is moved down to
                // its middle, and the content starts below it.
                let legend = b.node.filter(|n| self.fieldsets.contains(n)).and_then(|_| {
                    children.iter().position(|c| c.in_flow()).filter(|&i| children[i].node.is_some_and(|n| self.legends.contains(&n)))
                });
                match legend {
                    Some(i) => {
                        let lg = &children[i];
                        let lw = self.fit_width(lg, content_w);
                        let (lml, lmr) = (margin(&lg.style.margin[3], content_w), margin(&lg.style.margin[1], content_w));
                        let lx = match lg.style.text_align {
                            _ if lg.style.margin[3].is_auto() && lg.style.margin[1].is_auto() => cx + ((content_w - lw) / 2.0).max(0.0),
                            _ if lg.style.margin[3].is_auto() => cx + (content_w - lw - lmr).max(0.0),
                            // (layout_block adds the legend's own margin.)
                            _ => cx,
                        };
                        let _ = lml;
                        let r = self.layout_block(lg, Place { x: lx, y, cw: lw, forced_width: Some(lw), bfc: true, ..Place::default() });
                        let lh = r.height + margin(&lg.style.margin[0], content_w) + margin(&lg.style.margin[2], content_w);
                        let extra = (lh - bw[0]).max(0.0);
                        caption_space.0 = extra / 2.0;
                        legend_gap = Some((lx, lx + lw));
                        let (h, base, last_base) = self.layout_children_skipping(children.as_slice(), Some(i), &s, cx, cy + extra, flow_w, pct_h.map(|d| (d - extra).max(0.0)), child_quirks_ch.map(|d| (d - extra).max(0.0)), false, false, false, false, eff_trim_start, eff_trim_end, trim_mt, trim_mb);
                        (h + extra, base, last_base)
                    }
                    None => {
                        if let Some((n, col_w, gap)) = columns.filter(|_| children.iter().any(|c| self.has_descendant_spanner(c))) {
                            cols_balanced = true;
                            self.layout_multicol_children(children, &s, cx, cy, content_w, flow_w, n, col_w, gap, col_definite, pct_h, child_quirks_ch, eff_trim_start, eff_trim_end)
                        } else {
                            self.layout_children(children, &s, cx, cy, flow_w, pct_h, child_quirks_ch, top_consumed, bottom_escapes, stretch_collapse_top, stretch_collapse_bottom, eff_trim_start, eff_trim_end, trim_mt, trim_mb)
                        }
                    }
                }
            }
        };
        if sets_clamp || bfc {
            self.clamp = outer_clamp;
        }
        if let Some((n, col_w, gap)) = columns {
            let frag = self.take_frag_data();
            if !cols_balanced {
                content_h = self.balance_columns(content_start, cx, cy, content_h, n, col_w, gap, col_definite, false, false, &s, &frag);
            }
        }
        if let Some((prev_col, prev_frag)) = outer_multicol_frag {
            self.multicol_collecting = prev_col;
            self.restore_frag_data(prev_frag);
        }
        if let Some(m) = saved_measuring_for_cols {
            self.rewind(content_start);
            self.measuring = m;
        }
        if let Some(prev) = outer_multicol_col_h {
            self.multicol_col_h = prev;
        }
        self.motion_cb_stack.pop();
        self.depth -= 1;

        if bfc {
            // A formatting context root grows to contain its floats.
            content_h = content_h.max(self.floats_bottom() - cy);
            self.floats.pop();
        }
        // A table's height is only a minimum (CSS 2.1 17.5.3). When `definite`
        // came from `s.height` (not a flex-forced wrapper height), captions sit
        // outside `s.height` so add `caption_space` to the wrapper box height.
        let definite = if is_table {
            let cap_h = if p.forced_height.is_none() { caption_space.0 + caption_space.1 } else { 0.0 };
            definite.map(|d| (d + cap_h).max(content_h))
        } else if matches!(b.kind, Kind::Cell { .. }) {
            definite.map(|d| d.max(content_h))
        } else {
            definite
        };
        let laid_h = content_h;
        // Size containment: the content does not size the box.
        let contained = s.contain_size == 2 && !matches!(b.kind, Kind::Table { .. } | Kind::Cell { .. });
        let content_h = if contained {
            s.contain_intrinsic[1].unwrap_or_else(|| {
                if matches!(b.kind, Kind::Grid) {
                    self.grid_empty_height(&s, min_h, max_h)
                } else {
                    0.0
                }
            })
        } else {
            content_h
        };
        // What the content needs, whatever the box's own height says: a
        // table cell aligns this within its row.
        self.scroller_heights.truncate(scrollers);
        self.scrollports.truncate(scrollports);
        let flex_natural = if matches!(b.kind, Kind::Flex) { self.flex_content_h.take() } else { None };
        let natural_h = if contained { content_h } else { flex_natural.unwrap_or(content_h) }.max(0.0);
        let mut content_h = definite.unwrap_or_else(|| {
            let base_h = if let Size::Len(l) = &s.height {
                if l.calc_size_basis().is_some() {
                    let size_px = if s.border_box { natural_h + vb } else { natural_h };
                    to_content(l.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0))
                } else {
                    content_h.max(ratio_h.unwrap_or(0.0)).max(0.0)
                }
            } else {
                content_h.max(ratio_h.unwrap_or(0.0)).max(0.0)
            };
            if is_table {
                // CSS Tables 3 §4.5: `max-height` cannot shrink a table below
                // its intrinsic row+caption height, and `min-height` applies
                // to the table grid box (excluding captions).
                let cap_h = if p.forced_height.is_none() { caption_space.0 + caption_space.1 } else { 0.0 };
                limit(base_h).max(content_h).max(min_h + cap_h)
            } else {
                limit(base_h)
            }
        });
        if p.forced_height.is_none() {
            if matches!(s.max_height_intrinsic, 1..=3) {
                content_h = content_h.min(natural_h);
            }
            if let Size::Len(l) = &s.max_height {
                if l.calc_size_basis().is_some_and(|b| !matches!(b, slop_style::values::CalcSizeBasis::Stretch | slop_style::values::CalcSizeBasis::Any)) {
                    let size_px = if s.border_box { natural_h + vb } else { natural_h };
                    let cap = to_content(l.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0));
                    content_h = content_h.min(cap).max(min_h);
                }
            }
            if matches!(s.min_height_intrinsic, 1..=3) {
                content_h = content_h.max(natural_h);
            }
            if s.min_height.calc_size_basis().is_some_and(|b| !matches!(b, slop_style::values::CalcSizeBasis::Stretch | slop_style::values::CalcSizeBasis::Any)) {
                let size_px = if s.border_box { natural_h + vb } else { natural_h };
                let floor = to_content(s.min_height.resolve_with_size(p.ch.unwrap_or(0.0), size_px).max(0.0));
                content_h = content_h.max(floor);
            }
        }
        // CSS Rhythmic Sizing 1 §3.1: `block-step-size` with `padding-box` or
        // `content-box` insertion adjusts padding or content height directly.
        if p.forced_height.is_none()
            && !s.display.is_inline_level()
            && matches!(s.block_step_insert, slop_style::BlockStepInsert::PaddingBox | slop_style::BlockStepInsert::ContentBox)
        {
            if let Some(step) = s.block_step_size.filter(|&st| st > 0.0) {
                let mt = margin(&s.margin[0], cw);
                let mb = margin(&s.margin[2], cw);
                let outer = mt + content_h + vb + mb;
                let target = round_block_step(outer, step, s.block_step_round);
                let delta = target - outer;
                if delta.abs() > 1e-4 {
                    let (add_top, add_bot) = split_block_step_delta(
                        delta,
                        s.block_step_align,
                        s.block_step_insert,
                        s.margin[0].is_auto(),
                        s.margin[2].is_auto(),
                    );
                    if s.block_step_insert == slop_style::BlockStepInsert::PaddingBox {
                        let new_pt = (pad[0] + add_top).max(0.0);
                        let new_pb = (pad[2] + add_bot).max(0.0);
                        let shift = new_pt - pad[0];
                        pad[0] = new_pt;
                        pad[2] = new_pb;
                        vb = pad[0] + pad[2] + bw[0] + bw[2];
                        if shift.abs() > 1e-4 {
                            let end_m = self.mark();
                            self.translate(content_start, end_m, 0.0, shift);
                            if let Some(b) = &mut first_baseline { *b += shift; }
                            if let Some(b) = &mut last_baseline { *b += shift; }
                        }
                    } else {
                        let new_ch = (content_h + delta).max(0.0);
                        let actual_delta = new_ch - content_h;
                        content_h = new_ch;
                        let shift = if delta.abs() > 1e-4 { add_top * (actual_delta / delta) } else { 0.0 };
                        if shift.abs() > 1e-4 {
                            let end_m = self.mark();
                            self.translate(content_start, end_m, 0.0, shift);
                            if let Some(b) = &mut first_baseline { *b += shift; }
                            if let Some(b) = &mut last_baseline { *b += shift; }
                        }
                    }
                }
            }
        }
        // CSS Box Alignment 3 §5.2: `align-content` on block containers aligns
        // all in-flow content (and static positions of abspos descendants) as a
        // unit along the block axis; default overflow alignment is `safe` unless
        // `unsafe` is specified.
        let mut laid_h = laid_h;
        let fragmented = self.multicol_col_h.is_some_and(|col_h| content_h + vb > col_h + 0.5);
        if matches!(b.kind, Kind::Block) && !s.align_content_normal && !fragmented {
            let free = content_h - laid_h;
            let free = if !s.align_content_unsafe { free.max(0.0) } else { free };
            let align_dy = if s.align_content_baseline == 1 {
                0.0
            } else if s.align_content_baseline == 2 {
                free
            } else {
                match s.align_content {
                    slop_style::ContentAlign::Center
                    | slop_style::ContentAlign::SpaceAround
                    | slop_style::ContentAlign::SpaceEvenly => free * 0.5,
                    slop_style::ContentAlign::End => free,
                    slop_style::ContentAlign::Start
                    | slop_style::ContentAlign::Stretch
                    | slop_style::ContentAlign::SpaceBetween => 0.0,
                }
            };
            if align_dy.abs() > 0.001 {
                let align_end = self.mark();
                self.translate(content_start, align_end, 0.0, align_dy);
                if let Some(b) = &mut first_baseline {
                    *b += align_dy;
                }
                if let Some(b) = &mut last_baseline {
                    *b += align_dy;
                }
                if align_dy < 0.0 {
                    laid_h = (laid_h + align_dy).max(0.0);
                }
            }
        }
        // A scroll container that is the containing block of absolutely
        // positioned descendants places them before its content is shifted
        // by the scroll offset: they scroll with it on both axes, sit inside
        // its scroll bracket, and count in its scrollable overflow (CSS
        // Overflow 3 §2.2) against its padding box: here downwards, and
        // sideways through `reach_x` below, which measures what was laid
        // out since `content_start`.
        let mut pending_done = false;
        // Where the in-flow content ends (the boxes after it are measured
        // above), and how far right/down/left/up those boxes reach.
        let mut flow_end = None;
        let mut abs_right = f32::NEG_INFINITY;
        let mut abs_bottom = f32::NEG_INFINITY;
        let prog_scroll = s.overflow_hidden && b.node.is_some_and(|n| self.scroll.contains_key(&n));
        if containing && !is_root && (s.overflow_scroll || s.overflow_scroll_x || prog_scroll) && clip.is_some() {
            if fixed_cb {
                self.fixed_containing.pop();
            }
            let pending = self.positioned.pop().unwrap_or_default();
            let height = content_h + vb;
            let cb = Rect { x: bx + bw[3], y: y + bw[0], w: (width - bw[1] - bw[3]).max(0.0), h: (height - bw[0] - bw[2]).max(0.0) };
            flow_end = Some(self.mark());
            let persp_for_children = s.perspective.map(|d| (b.node, d.max(1.0), [bx + s.perspective_origin[0].resolve(width), y + s.perspective_origin[1].resolve(height)]));
            let cb_radii = std::array::from_fn(|k| s.border_radius[k].resolve(width).min(height * 0.5).max(0.0));
            self.motion_cb_stack.push(crate::motion::MotionCb {
                border_box: [bx, y, width, height],
                padding_box: [cb.x, cb.y, cb.w, cb.h],
                content_box: [cx, cy, content_w, (height - vb).max(0.0)],
                border_radii: cb_radii,
                border_widths: bw,
                paddings: pad,
            });
            let boxes = self.layout_pending_in_3d(pending, cb, false, grid_lines.as_ref(), persp_for_children, s.direction.is_rtl(), s.preserve_3d.then_some(b.node));
            self.motion_cb_stack.pop();
            // A box wholly before the padding box's start edges, where the
            // box cannot scroll to, adds nothing (CSS Overflow 3 2.2): above
            // it, or to the left of it (to the right, right to left; a
            // vertical-rl box scrolls towards the left).
            let rightward = if s.writing_mode == 0 { !s.direction.is_rtl() } else { !matches!(s.writing_mode, 1 | 4) };
            for [l, _, r, bot] in boxes {
                if bot > cb.y + 0.5 {
                    laid_h = laid_h.max(bot - pad[2] - cy);
                    abs_bottom = abs_bottom.max(bot);
                }
                // Sideways only where the box scrolls to the right.
                if s.writing_mode == 0 && rightward && r > cb.x + 0.5 {
                    abs_right = abs_right.max(r);
                }
                let _ = l;
            }
            pending_done = true;
            // The list just taken off was this box's; the one now on top
            // is an ancestor's, which the shifts below must leave alone.
            content_start.pending = self.mark().pending;
        }
        // For flex scroll containers, measure scrollable overflow along the
        // container's flow directions (CSS Overflow 3 §2.2, csswg-drafts#5649):
        // negative-direction overflow (e.g. `align-items: flex-end`) is clipped
        // rather than inflating `scrollHeight`/`scrollWidth`, while reversed
        // flex flow directions (`row-reverse`/`column-reverse`/`wrap-reverse`)
        // scroll in their flow direction.
        let flex_overflow = if matches!(b.kind, Kind::Flex) && clip.is_some() && b.node.is_some() {
            let end = flow_end.unwrap_or_else(|| self.mark());
            let boxes = &self.boxes[content_start.boxes..end.boxes];
            let flow_left = if !s.flex_column {
                s.flex_reverse != s.direction.is_rtl()
            } else {
                s.direction.is_rtl() != s.flex_wrap_reverse
            };
            let flow_up = if s.flex_column { s.flex_reverse } else { s.flex_wrap_reverse };
            let child_margins: HashMap<NodeId, ([f32; 4], bool)> = match &b.content {
                Content::Blocks(children) => children
                    .iter()
                    .filter(|c| c.in_flow())
                    .filter_map(|c| {
                        let is_rel = c.style.position == Position::Relative
                            && (!c.style.left.is_auto() || !c.style.right.is_auto() || !c.style.top.is_auto() || !c.style.bottom.is_auto());
                        Some((
                            c.node?,
                            (
                                [
                                    margin(&c.style.margin[0], content_w),
                                    margin(&c.style.margin[1], content_w),
                                    margin(&c.style.margin[2], content_w),
                                    margin(&c.style.margin[3], content_w),
                                ],
                                is_rel,
                            ),
                        ))
                    })
                    .collect(),
                _ => HashMap::new(),
            };
            let pad_left = bx + bw[3];
            let pad_right = bx + width - bw[1];
            let pad_top = y + bw[0];
            let pad_bottom = y + content_h + vb - bw[2];
            let content_right = cx + content_w;
            let content_bottom = cy + content_h;
            let extra_x = if flow_left {
                let mut min_x = pad_left;
                for a in boxes {
                    if let Some(&(m, is_rel)) = child_margins.get(&a.node) {
                        let edge = a.x - m[3];
                        if is_rel {
                            if edge < pad_left - 0.5 {
                                min_x = min_x.min(edge);
                            }
                        } else if edge < cx - 0.5 {
                            min_x = min_x.min(edge - pad[3]);
                        }
                    } else if a.x < pad_left - 0.5 {
                        min_x = min_x.min(a.x);
                    }
                }
                (pad_left - min_x).max(0.0)
            } else {
                let mut max_x = pad_right.max(abs_right);
                for a in boxes {
                    if let Some(&(m, is_rel)) = child_margins.get(&a.node) {
                        let edge = a.x + a.w + m[1];
                        if is_rel {
                            if edge > pad_right + 0.5 {
                                max_x = max_x.max(edge);
                            }
                        } else if edge > content_right + 0.5 {
                            max_x = max_x.max(edge + pad[1]);
                        }
                    } else if a.x + a.w > pad_right + 0.5 {
                        max_x = max_x.max(a.x + a.w);
                    }
                }
                (max_x - pad_right).max(0.0)
            };
            let extra_y = if flow_up {
                let mut min_y = pad_top;
                for a in boxes {
                    if let Some(&(m, is_rel)) = child_margins.get(&a.node) {
                        let edge = a.y - m[0];
                        if is_rel {
                            if edge < pad_top - 0.5 {
                                min_y = min_y.min(edge);
                            }
                        } else if edge < cy - 0.5 {
                            min_y = min_y.min(edge - pad[0]);
                        }
                    } else if a.y < pad_top - 0.5 {
                        min_y = min_y.min(a.y);
                    }
                }
                (pad_top - min_y).max(0.0)
            } else {
                let mut max_y = pad_bottom.max(abs_bottom);
                for a in boxes {
                    if let Some(&(m, is_rel)) = child_margins.get(&a.node) {
                        let edge = a.y + a.h + m[2];
                        if is_rel {
                            if edge > pad_bottom + 0.5 {
                                max_y = max_y.max(edge);
                            }
                        } else if edge > content_bottom + 0.5 {
                            max_y = max_y.max(edge + pad[2]);
                        }
                    } else if a.y + a.h > pad_bottom + 0.5 {
                        max_y = max_y.max(a.y + a.h);
                    }
                }
                (max_y - pad_bottom).max(0.0)
            };
            Some((extra_x, extra_y))
        } else {
            None
        };
        let reach_y = flex_overflow.map_or((laid_h - content_h).max(0.0), |(_, ey)| ey);
        // Record vertical overflow for `Element.scrollHeight` (including
        // `overflow: hidden` boxes such as text clampers).
        if emit {
            if let (true, Some(node)) = (reach_y > 0.5, b.node) {
                self.overflow_y.insert(node, reach_y);
            }
        }
        // Sideways: how far past the padding box's right edge the content's
        // border boxes reach (what is clipped inside it, or transformed, not
        // counted); and an in-flow child whose margin box crosses the content
        // edge has the inline-end padding added after it (CSS Overflow 3
        // §2.2, csswg-drafts#129 and #8660, as every engine does).
        let block_ellipsis_right = std::mem::replace(&mut self.ellipsis_right, prev_ellipsis_right);
        let reach_x = if let Some((ex, _)) = flex_overflow {
            ex
        } else if clip.is_some() && b.node.is_some() {
            let end = flow_end.unwrap_or_else(|| self.mark());
            let boxes = &self.boxes[content_start.boxes..end.boxes];
            if s.direction.is_rtl() {
                let pad_left = bx + bw[3];
                let children: HashMap<NodeId, f32> = match &b.content {
                    Content::Blocks(children) => children.iter().filter(|c| c.in_flow()).filter_map(|c| Some((c.node?, margin(&c.style.margin[3], content_w)))).collect(),
                    _ => HashMap::new(),
                };
                let mut min_x = pad_left;
                for a in boxes {
                    if let Some(&m) = children.get(&a.node) {
                        let edge = a.x - m;
                        if edge < cx - 0.5 {
                            min_x = min_x.min(edge - pad[3]);
                        }
                    } else if a.x < pad_left - 0.5 {
                        min_x = min_x.min(a.x);
                    }
                }
                (pad_left - min_x).max(0.0)
            } else {
                let reach = crate::right_extent(&self.items[content_start.items..end.items], boxes.iter().chain(&self.links[content_start.links..end.links]), content_start.items);
                let children: HashMap<NodeId, f32> = match &b.content {
                    Content::Blocks(children) => children.iter().filter(|c| c.in_flow()).filter_map(|c| Some((c.node?, margin(&c.style.margin[1], content_w)))).collect(),
                    _ => HashMap::new(),
                };
                let content_right = cx + content_w;
                let margin_reach = boxes.iter().filter_map(|a| children.get(&a.node).map(|m| a.x + a.w + m)).fold(content_right, f32::max);
                let padded = if margin_reach > content_right + 0.5 { margin_reach + pad[1] } else { 0.0 };
                reach.max(padded).max(abs_right).max(block_ellipsis_right) - (bx + width - bw[1])
            }
        } else {
            0.0
        };
        if emit {
            if let (true, Some(node)) = (reach_x > 0.5, b.node) {
                self.overflow_x.insert(node, reach_x);
            }
        }
        // A box that scrolls its overflow shows its content from where it
        // has been scrolled to; the clip hides the rest.
        let max = crate::ScrollOffset::new(
            if s.overflow_scroll_x && reach_x > 0.5 { reach_x } else { 0.0 },
            if s.overflow_scroll && reach_y > 0.5 { reach_y } else { 0.0 },
        );
        let prog_max = crate::ScrollOffset::new(
            if (s.overflow_scroll_x || prog_scroll) && reach_x > 0.5 { reach_x } else { 0.0 },
            if (s.overflow_scroll || prog_scroll) && reach_y > 0.5 { reach_y } else { 0.0 },
        );
        let mut baked_at = crate::ScrollOffset::default();
        let has_scroll_offset = clip.is_some() && (prog_max.x > 0.0 || prog_max.y > 0.0) && b.node.is_some();
        if has_scroll_offset {
            let node = b.node.unwrap();
            if max.x > 0.0 || max.y > 0.0 {
                self.scrollers.insert(node, max);
            }
            let at = self.scroll.get(&node).copied().unwrap_or_default().clamp(prog_max);
            if at != crate::ScrollOffset::default() {
                self.baked_scroll.insert(node, at);
            }
            baked_at = at;
            let phys_at_x = if s.direction.is_rtl() { -at.x } else { at.x };
            let end = self.mark();
            self.translate(content_start, end, -phys_at_x, -at.y);
        }
        // Sticky descendants inside a scroll container (`overflow: hidden | auto | scroll`,
        // NOT `overflow: clip`) stick to this container's scrollport (CSS Positioned
        // Layout 3 §3.6), even when the container does not currently overflow.
        let mut sticky_children = Vec::new();
        if emit && s.overflow_scroll_container && !is_root {
            let end = self.mark();
            let depth = self.depth;
            let sp_x = bx + bw[3];
            let sp_y = y + bw[0];
            let sp_w = (width - bw[1] - bw[3]).max(0.0);
            let sp_h = (content_h + vb - bw[0] - bw[2]).max(0.0);
            let cb_w = (content_w + reach_x).max(content_w);
            let phys_baked_x = if s.direction.is_rtl() { -baked_at.x } else { baked_at.x };
            let cb_x = if s.direction.is_rtl() { cx - reach_x - phys_baked_x } else { cx - phys_baked_x };
            let cb_y = cy - baked_at.y;
            let cb_h = (content_h + reach_y).max(laid_h).max(content_h);
            let cb_rtl = s.direction.is_rtl();
            let items = &mut self.items;
            self.stickies.retain(|&(i, d, m)| {
                if d == depth + 1 {
                    if let Some(DisplayItem::PushSticky { cb_rect, rtl, .. }) = items.get_mut(i) {
                        *cb_rect = [
                            cb_x + m[3],
                            cb_y + m[0],
                            (cb_w - m[1] - m[3]).max(0.0),
                            (cb_h - m[0] - m[2]).max(0.0),
                        ];
                        *rtl = cb_rtl;
                    }
                    false
                } else {
                    true
                }
            });
            let sc_x = s.overflow_sc_x;
            let sc_y = s.overflow_sc_y;
            let mut claimed_stickies: Vec<usize> = Vec::new();
            for idx in (0..self.sticky_areas.len()).rev() {
                if self.sticky_areas[idx].item_start >= content_start.items && self.sticky_areas[idx].pop_idx < end.items {
                    let push_idx = self.sticky_areas[idx].push_idx;
                    let item_start = self.sticky_areas[idx].item_start;
                    let pop_idx = self.sticky_areas[idx].pop_idx;
                    let links_range = self.sticky_areas[idx].links.clone();
                    let boxes_range = self.sticky_areas[idx].boxes.clone();
                    let rec_node = self.sticky_areas[idx].node;
                    let mut fully_claimed = true;
                    if let Some(&DisplayItem::PushSticky { box_rect, cb_rect, top, bottom, left, right, rtl }) = self.items.get(push_idx) {
                        let eff_top = if sc_y { top } else { None };
                        let eff_bottom = if sc_y { bottom } else { None };
                        let eff_left = if sc_x { left } else { None };
                        let eff_right = if sc_x { right } else { None };
                        let (dx, dy) = crate::sticky_offset(box_rect, cb_rect, eff_top, eff_bottom, eff_left, eff_right, rtl, sp_x, sp_y, sp_w, sp_h);
                        if let (Some(sc_node), Some(sn)) = (b.node, rec_node) {
                            self.inner_stickies.insert((sc_node, sn), crate::InnerSticky {
                                box_rect,
                                cb_rect,
                                top: eff_top,
                                bottom: eff_bottom,
                                left: eff_left,
                                right: eff_right,
                                rtl,
                                scrollport: [sp_x, sp_y, sp_w, sp_h],
                                baked_offset: (dx, dy),
                            });
                        }
                        if let Some(sn) = rec_node {
                            let edges = crate::sticky_stuck_edges(dx, dy, eff_top, eff_bottom, eff_left, eff_right);
                            if edges != 0 {
                                *self.stuck_states.entry(sn).or_insert(0) |= edges;
                            }
                        }
                        if dx != 0.0 || dy != 0.0 {
                            for item in &mut self.items[item_start..pop_idx] {
                                item.translate(dx, dy);
                            }
                            for l in self.links[links_range].iter_mut().chain(&mut self.boxes[boxes_range]) {
                                l.x += dx;
                                l.y += dy;
                            }
                        }
                        let rem_top = if sc_y { None } else { top };
                        let rem_bottom = if sc_y { None } else { bottom };
                        let rem_left = if sc_x { None } else { left };
                        let rem_right = if sc_x { None } else { right };
                        fully_claimed = rem_top.is_none() && rem_bottom.is_none() && rem_left.is_none() && rem_right.is_none();
                        if fully_claimed {
                            self.items[push_idx] = DisplayItem::PushSticky {
                                box_rect: [0.0; 4],
                                cb_rect: [0.0; 4],
                                top: None,
                                bottom: None,
                                left: None,
                                right: None,
                                rtl: false,
                            };
                        } else if let Some(DisplayItem::PushSticky { top: t, bottom: b, left: l, right: r, .. }) = self.items.get_mut(push_idx) {
                            *t = rem_top;
                            *b = rem_bottom;
                            *l = rem_left;
                            *r = rem_right;
                        }
                    }
                    if fully_claimed {
                        self.sticky_areas.remove(idx);
                        claimed_stickies.push(push_idx);
                    }
                }
            }
            if !claimed_stickies.is_empty() {
                self.stickies.retain(|&(si, _, _)| !claimed_stickies.contains(&si));
            }
        }
        let mut local_bg_item: Option<usize> = None;
        let mut local_images: Option<usize> = None;
        if has_scroll_offset {
            let node = b.node.unwrap();
            let at = baked_at;
            // Bracket the scrolled content so the GPU compositor can shift it
            // smoothly on wheel scroll without re-running layout.
            let scroll_mult_x = if s.direction.is_rtl() { 1.0 } else { -1.0 };
            self.items.insert(content_start.items, DisplayItem::PushScroll { node, baked: at, multiplier: crate::ScrollOffset::new(scroll_mult_x, -1.0), positioned: pending_done });
            let mut shift_n = 1usize;
            if local_bg_color {
                let lbi = content_start.items + shift_n;
                self.items.insert(
                    lbi,
                    DisplayItem::Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.0,
                        h: 0.0,
                        color: crate::rgb(s.background_color),
                        alpha: crate::alpha(s.background_color, s.paint_opacity),
                        node: b.node,
                    },
                );
                local_bg_item = Some(lbi);
                shift_n += 1;
            }
            if !local_layers.is_empty() {
                let li = content_start.items + shift_n;
                self.items.insert(
                    li,
                    DisplayItem::Backgrounds {
                        paint: [0.0; 4],
                        area: [0.0; 4],
                        radii: [0.0; 4],
                        layers: std::sync::Arc::new(local_layers),
                        opacity: s.paint_opacity,
                        node: u32::MAX,
                        items: Vec::new(),
                        mask: None,
                        edges: [bw, pad],
                    },
                );
                local_images = Some(li);
                shift_n += 1;
            }
            for (si, _, _) in &mut self.stickies {
                if *si >= content_start.items {
                    *si += shift_n;
                }
            }
            for rec in &mut self.sticky_areas {
                if rec.push_idx >= content_start.items {
                    rec.item_start += shift_n;
                    rec.push_idx += shift_n;
                    rec.pop_idx += shift_n;
                }
            }
            for a in self.boxes[content_start.boxes..].iter_mut().chain(&mut self.links[content_start.links..]) {
                if a.at >= content_start.items {
                    a.at += shift_n;
                }
            }
            self.items.push(DisplayItem::PopScroll);
            // A thumb (and optional custom track) at the right/bottom edge, unless
            // hidden by `scrollbar-width: none` or a transparent `scrollbar-color`.
            let (top, pane) = (y + bw[0], content_h + vb - bw[0] - bw[2]);
            let (left, span) = (bx + bw[3], width - bw[1] - bw[3]);
            let (thumb_rgb, thumb_a) = match s.scrollbar_thumb {
                Some(c) => (((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32), c.a),
                None => (0x80_80_80, 150),
            };
            let track_color = s.scrollbar_track.filter(|c| c.a > 0).map(|c| {
                (((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32), c.a)
            });
            let bar_w = if s.scrollbar_thin { 3.0 } else { 5.0 };
            let bar_off = bar_w + 2.0;
            let bar_r = bar_w * 0.5;
            if !s.scrollbar_none && pane >= 40.0 && (max.y > 0.0 || (s.overflow_scroll && track_color.is_some())) {
                if let Some((tr_rgb, tr_a)) = track_color {
                    self.items.push(DisplayItem::Rect { x: bx + width - bw[1] - bar_off - 1.0, y: top, w: bar_w + 2.0, h: pane, color: tr_rgb, alpha: tr_a, node: None });
                }
                if max.y > 0.0 && thumb_a > 0 {
                    let thumb = (pane * pane / (pane + max.y)).max(20.0).min(pane - 4.0);
                    let ty = top + 2.0 + (pane - 4.0 - thumb) * at.y / max.y;
                    self.items.push(DisplayItem::PushScroll { node, baked: at, multiplier: crate::ScrollOffset::new(0.0, (pane - 4.0 - thumb) / max.y), positioned: false });
                    self.items.push(DisplayItem::RoundRect { x: bx + width - bw[1] - bar_off, y: ty, w: bar_w, h: thumb, radii: [bar_r; 4], corner_shape: [1.0; 4], color: thumb_rgb, alpha: thumb_a, node: None });
                    self.items.push(DisplayItem::PopScroll);
                }
            }
            // And one along the bottom edge for sideways scrolling.
            if !s.scrollbar_none && span >= 40.0 && (max.x > 0.0 || (s.overflow_scroll_x && track_color.is_some())) {
                if let Some((tr_rgb, tr_a)) = track_color {
                    self.items.push(DisplayItem::Rect { x: left, y: top + pane - bar_off - 1.0, w: span, h: bar_w + 2.0, color: tr_rgb, alpha: tr_a, node: None });
                }
                if max.x > 0.0 && thumb_a > 0 {
                    let thumb = (span * span / (span + max.x)).max(20.0).min(span - 4.0);
                    let tx = left + 2.0 + (span - 4.0 - thumb) * at.x / max.x;
                    self.items.push(DisplayItem::PushScroll { node, baked: at, multiplier: crate::ScrollOffset::new((span - 4.0 - thumb) / max.x, 0.0), positioned: false });
                    self.items.push(DisplayItem::RoundRect { x: tx, y: top + pane - bar_off, w: thumb, h: bar_w, radii: [bar_r; 4], corner_shape: [1.0; 4], color: thumb_rgb, alpha: thumb_a, node: None });
                    self.items.push(DisplayItem::PopScroll);
                }
            }
        } else if local_bg_color || !local_layers.is_empty() {
            let mut shift_n = 0usize;
            if local_bg_color {
                let lbi = content_start.items + shift_n;
                self.items.insert(
                    lbi,
                    DisplayItem::Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.0,
                        h: 0.0,
                        color: crate::rgb(s.background_color),
                        alpha: crate::alpha(s.background_color, s.paint_opacity),
                        node: b.node,
                    },
                );
                local_bg_item = Some(lbi);
                shift_n += 1;
            }
            if !local_layers.is_empty() {
                let li = content_start.items + shift_n;
                self.items.insert(
                    li,
                    DisplayItem::Backgrounds {
                        paint: [0.0; 4],
                        area: [0.0; 4],
                        radii: [0.0; 4],
                        layers: std::sync::Arc::new(local_layers),
                        opacity: s.paint_opacity,
                        node: u32::MAX,
                        items: Vec::new(),
                        mask: None,
                        edges: [bw, pad],
                    },
                );
                local_images = Some(li);
                shift_n += 1;
            }
            for (si, _, _) in &mut self.stickies {
                if *si >= content_start.items {
                    *si += shift_n;
                }
            }
            for rec in &mut self.sticky_areas {
                if rec.push_idx >= content_start.items {
                    rec.item_start += shift_n;
                    rec.push_idx += shift_n;
                    rec.pop_idx += shift_n;
                }
            }
            for a in self.boxes[content_start.boxes..].iter_mut().chain(&mut self.links[content_start.links..]) {
                if a.at >= content_start.items {
                    a.at += shift_n;
                }
            }
        }
        // A button taller than its content (a height or min-height) centres
        // it vertically (HTML 15.5.8: its anonymous content box is centred).
        if s.align_content_normal && content_h > laid_h + 0.5 && matches!(b.kind, Kind::Block) && b.node.is_some_and(|n| self.buttons.contains(&n)) {
            let end = self.mark();
            self.translate(content_start, end, 0.0, (content_h - laid_h) / 2.0);
        }
        // Sticky children stop at the edges of this box's content.
        // Anonymous block boxes wrapping inline runs next to block siblings are
        // not containing blocks for `position: sticky` (CSS Positioned Layout 3
        // §3.3 / CSS 2.1 §10.1); propagate their sticky descendants up to the
        // enclosing real block container instead.
        if emit && (!s.overflow_scroll_container || is_root) {
            let depth = self.depth;
            if b.node.is_none() && !is_root && matches!(b.kind, Kind::Block) {
                for (_, d, _) in &mut self.stickies {
                    if *d == depth + 1 {
                        *d = depth;
                    }
                }
            } else {
                let cb_rtl = s.direction.is_rtl();
                let items = &mut self.items;
                self.stickies.retain(|&(i, d, m)| {
                    if d == depth + 1 {
                        if let DisplayItem::PushSticky { cb_rect, rtl, .. } = &mut items[i] {
                            *cb_rect = [
                                cx + m[3],
                                cy + m[0],
                                (content_w - m[1] - m[3]).max(0.0),
                                (content_h - m[0] - m[2]).max(0.0),
                            ];
                            *rtl = cb_rtl;
                        }
                        sticky_children.push(i);
                        false
                    } else {
                        true
                    }
                });
            }
        }
        let height = content_h + vb;
        // The table's own box leaves out its captions.
        let (box_y, box_h) = (y + caption_space.0, height - caption_space.0 - caption_space.1);
        let shift_box = |items: &mut Vec<DisplayItem>, i: usize| {
            if caption_space.0 != 0.0 {
                items[i].translate(0.0, caption_space.0);
            }
        };

        if let Some(i) = backdrop {
            if let DisplayItem::Backdrop { h, radii, .. } = &mut self.items[i] {
                *h = height;
                *radii = std::array::from_fn(|k| s.border_radius[k].resolve(width).min(height * 0.5).max(0.0));
            }
        }
        if let Some(i) = bg {
            shift_box(&mut self.items, i);
            self.items[i].set_height((box_h - color_inset[0] - color_inset[2]).max(0.0));
        }
        for i in shadows.clone() {
            shift_box(&mut self.items, i);
            self.items[i].set_height(box_h);
        }
        if !inset_shadows.is_empty() {
            let inset_r = crate::inner_radii(crate::radii(&s, width, box_h), bw);
            let inset_h = (box_h - bw[0] - bw[2]).max(0.0);
            for i in inset_shadows.clone() {
                shift_box(&mut self.items, i);
                self.items[i].set_height(inset_h);
                if let DisplayItem::Shadow { radii, .. } = &mut self.items[i] {
                    *radii = inset_r;
                }
            }
        }
        if let Some(i) = images {
            let area = [bx + bw[3], box_y + bw[0], (width - bw[1] - bw[3]).max(0.0), (box_h - bw[0] - bw[2]).max(0.0)];
            // The root's (or body's) backgrounds paint the whole canvas.
            let paint = if propagated { [0.0, 0.0, self.viewport.width, (y + height).max(self.viewport.height)] } else { [bx, box_y, width, box_h] };
            let bg_radii = if propagated { [0.0; 4] } else { crate::radii(&s, width, box_h) };
            self.refill_backgrounds(i, paint, area, bg_radii);
        }
        if let Some(lbi) = local_bg_item {
            let scroll_area = [
                bx + bw[3] - baked_at.x,
                box_y + bw[0] - baked_at.y,
                (width - bw[1] - bw[3]).max(0.0) + if reach_x > 0.5 { reach_x } else { 0.0 },
                (box_h - bw[0] - bw[2]).max(0.0) + if reach_y > 0.5 { reach_y } else { 0.0 },
            ];
            let inset = if s.background_clip == slop_style::background::BOX_CONTENT { pad } else { [0.0; 4] };
            if let DisplayItem::Rect { x, y, w, h, .. } = &mut self.items[lbi] {
                *x = scroll_area[0] + inset[3];
                *y = scroll_area[1] + inset[0];
                *w = (scroll_area[2] - inset[1] - inset[3]).max(0.0);
                *h = (scroll_area[3] - inset[0] - inset[2]).max(0.0);
            }
        }
        if let Some(li) = local_images {
            let area = [
                bx + bw[3] - baked_at.x,
                box_y + bw[0] - baked_at.y,
                (width - bw[1] - bw[3]).max(0.0) + if reach_x > 0.5 { reach_x } else { 0.0 },
                (box_h - bw[0] - bw[2]).max(0.0) + if reach_y > 0.5 { reach_y } else { 0.0 },
            ];
            let paint = area;
            let bg_radii = crate::radii(&s, width, box_h);
            self.refill_local_backgrounds(li, paint, area, bg_radii);
        }
        if containing && !pending_done {
            if fixed_cb {
                self.fixed_containing.pop();
            }
            let pending = self.positioned.pop().unwrap_or_default();
            if emit {
                // Absolutely positioned descendants are placed against the padding
                // box; an unpositioned root stands in for the initial containing block.
                let root_icb = is_root && !s.is_positioned() && !fixed_cb && !s.will_change_abspos_cb;
                let cb = if root_icb && s.writing_mode != 0 {
                    // A vertical root: the initial containing block in its
                    // terms, the viewport turned.
                    Rect { x: 0.0, y: 0.0, w: self.viewport.height, h: self.viewport.width }
                } else if root_icb {
                    Rect { x: 0.0, y: 0.0, w: self.viewport.width, h: (y + height).max(self.viewport.height) }
                } else {
                    Rect { x: bx + bw[3], y: y + bw[0], w: (width - bw[1] - bw[3]).max(0.0), h: (height - bw[0] - bw[2]).max(0.0) }
                };
                let persp_for_children = s.perspective.map(|d| (b.node, d.max(1.0), [bx + s.perspective_origin[0].resolve(width), y + s.perspective_origin[1].resolve(height)]));
                let motion_cb = if root_icb {
                    crate::motion::MotionCb::from_rect([cb.x, cb.y, cb.w, cb.h])
                } else {
                    let cb_radii = std::array::from_fn(|k| s.border_radius[k].resolve(width).min(height * 0.5).max(0.0));
                    crate::motion::MotionCb {
                        border_box: [bx, y, width, height],
                        padding_box: [cb.x, cb.y, cb.w, cb.h],
                        content_box: [cx, cy, content_w, (height - vb).max(0.0)],
                        border_radii: cb_radii,
                        border_widths: bw,
                        paddings: pad,
                    }
                };
                self.motion_cb_stack.push(motion_cb);
                let boxes = self.layout_pending_in_3d(pending, cb, false, grid_lines.as_ref(), persp_for_children, s.direction.is_rtl(), s.preserve_3d.then_some(b.node));
                self.motion_cb_stack.pop();
                if let Some(node) = b.node {
                    let rightward = if s.writing_mode == 0 { !s.direction.is_rtl() } else { !matches!(s.writing_mode, 1 | 4) };
                    let mut abs_bottom = laid_h;
                    let mut abs_r = 0.0f32;
                    for [_, _, r, bot] in boxes {
                        if bot > cb.y + 0.5 {
                            abs_bottom = abs_bottom.max(bot - pad[2] - cy);
                        }
                        if s.writing_mode == 0 && rightward && r > cb.x + 0.5 {
                            abs_r = abs_r.max(r);
                        }
                    }
                    if abs_bottom > content_h + 0.5 {
                        let entry = self.overflow_y.entry(node).or_insert(0.0);
                        *entry = entry.max(abs_bottom - content_h);
                    }
                    let rx = abs_r - (bx + width - bw[1]);
                    if rx > 0.5 {
                        let entry = self.overflow_x.entry(node).or_insert(0.0);
                        *entry = entry.max(rx);
                    }
                }
            }
        }
        let mut clip_inset = bw[0] + bw[2];
        if let Some(i) = clip {
            let clip_x = s.overflow_x != 0 || s.contain_paint;
            let clip_y = s.overflow_y != 0 || s.contain_paint;
            let use_clip_margin = (s.overflow_x == 2 && (s.overflow_y == 2 || s.overflow_y == 0))
                || (s.overflow_y == 2 && (s.overflow_x == 2 || s.overflow_x == 0))
                || (s.contain_paint && !s.overflow_scroll_container);
            let (cx0, cy0, cw0, ch0, mut clip_r) = if use_clip_margin && (s.overflow_clip_margin.0 != 0 || s.overflow_clip_margin.1 != 0.0) {
                let (box_kind, margin) = s.overflow_clip_margin;
                let (in_t, in_r, in_b, in_l) = match box_kind {
                    1 => (bw[0] + pad[0], bw[1] + pad[1], bw[2] + pad[2], bw[3] + pad[3]),
                    2 => (0.0, 0.0, 0.0, 0.0),
                    _ => (bw[0], bw[1], bw[2], bw[3]),
                };
                clip_inset = in_t + in_b - 2.0 * margin;
                let cx0 = bx + in_l - margin;
                let cy0 = y + in_t - margin;
                let cw0 = (width - in_l - in_r + 2.0 * margin).max(0.0);
                let ch0 = (height - in_t - in_b + 2.0 * margin).max(0.0);
                let outer_r = crate::radii(&s, width, height);
                let base_r = [
                    (outer_r[0] - in_t.max(in_l)).max(0.0),
                    (outer_r[1] - in_t.max(in_r)).max(0.0),
                    (outer_r[2] - in_b.max(in_r)).max(0.0),
                    (outer_r[3] - in_b.max(in_l)).max(0.0),
                ];
                let spread = |r: f32| -> f32 {
                    if margin >= 0.0 {
                        if r <= 0.0 {
                            0.0
                        } else if r < margin {
                            r + margin * (1.0 + (r / margin - 1.0).powi(3))
                        } else {
                            r + margin
                        }
                    } else {
                        (r + margin).max(0.0)
                    }
                };
                (cx0, cy0, cw0, ch0, base_r.map(spread))
            } else {
                let outer_r = crate::radii(&s, width, height);
                let inner_r = [
                    (outer_r[0] - bw[0].max(bw[3])).max(0.0),
                    (outer_r[1] - bw[0].max(bw[1])).max(0.0),
                    (outer_r[2] - bw[2].max(bw[1])).max(0.0),
                    (outer_r[3] - bw[2].max(bw[3])).max(0.0),
                ];
                (
                    bx + bw[3],
                    y + bw[0],
                    (width - bw[1] - bw[3]).max(0.0),
                    (height - bw[0] - bw[2]).max(0.0),
                    inner_r,
                )
            };
            // CSS Overflow 3 §3.1: single-axis `overflow-x: clip` or `overflow-y: clip`
            // clips only that axis and does NOT apply border-radius corner clipping.
            const UNBOUNDED_ORIGIN: f32 = -100_000.0;
            const UNBOUNDED_SPAN: f32 = 200_000.0;
            let (fx, fw) = if clip_x { (cx0, cw0) } else { (UNBOUNDED_ORIGIN, UNBOUNDED_SPAN) };
            let (fy, fh) = if clip_y { (cy0, ch0) } else { (UNBOUNDED_ORIGIN, UNBOUNDED_SPAN) };
            if !(clip_x && clip_y) {
                clip_r = [0.0; 4];
            }
            if let DisplayItem::PushClip { x: px, y: py, w: pw, h: ph, radii, .. } = &mut self.items[i] {
                *px = fx;
                *py = fy;
                *pw = fw;
                *ph = fh;
                *radii = clip_r;
            }
            self.items.push(DisplayItem::PopClip);
        }
        let border = border_slot;
        if let Some(i) = border {
            shift_box(&mut self.items, i);
            self.items[i].set_height(box_h);
            // The top border stops either side of the legend.
            if let (Some((l, r)), DisplayItem::Border { x, y, w, widths, colors, node, .. }) = (legend_gap, &mut self.items[i]) {
                *node = None;
                let (top, (color, alpha), bx0, by0, bw0) = (widths[0], colors[0], *x, *y, *w);
                widths[0] = 0.0;
                let segments = [(bx0, l - bx0), (r, bx0 + bw0 - r)];
                for (sx, sw) in segments {
                    if sw > 0.0 && top > 0.0 {
                        self.items.push(DisplayItem::Rect { x: sx, y: by0, w: sw, h: top, color, alpha, node: None });
                    }
                }
            }
        }
        // CSS Break 3 §5.4: record `box-decoration-break: clone` boxes so
        // `balance_columns` clones their block-start/end borders, padding,
        // shadows, backgrounds, and corner radii on each fragment.
        if self.multicol_collecting
            && emit
            && columns.is_none()
            && s.box_decoration_break == slop_style::BoxDecorationBreak::Clone
            && box_h > 0.0
            && (bw[0] + pad[0] + bw[2] + pad[2] > 0.0
                || s.border_radius.iter().any(|r| r.resolve(width) > 0.0)
                || !s.box_shadow.is_empty()
                || !s.background.is_empty())
        {
            self.multicol_clones.push(crate::FragCloneBox {
                y0: box_y,
                y1: box_y + box_h,
                v_top: bw[0] + pad[0],
                v_bot: bw[2] + pad[2],
                own_items: [bg, border, images],
                shadow_range: (shadows.start, shadows.end),
                inset_shadow_range: (inset_shadows.start, inset_shadows.end),
                border_box_definite: s.border_box && definite.is_some(),
            });
        }
        self.outline(&s, bx, y, width, height);
        if let Some(i) = hit {
            self.boxes[i].h = height;
            let own_r = crate::radii(&s, width, height);
            if own_r.iter().any(|&r| r > 0.0) {
                self.boxes[i].own_radii = Some((own_r, s.corner_shape));
            }
        }

        if emit {
            if let Some((marker, ms)) = &b.marker {
                if ms.visible {
                    let font = self.font(ms);
                    let size = ms.font_size;
                    let renderer = self.fonts.get(font);
                    // The text is drawn without its trailing space, which
                    // stays as the gap before the content.
                    let shown = marker.trim_end_matches([' ', '\u{a0}']);
                    let w = renderer.measure(marker, size);
                    let shown_w = renderer.measure(shown, size);
                    let m = renderer.font().v_metrics(size);
                    let baseline = first_baseline.unwrap_or(cy + (ms.line_height_px() - m.ascent - m.descent) / 2.0 + m.ascent);
                    // Outside markers sit before the start edge: on the right in
                    // right-to-left text, where "3." shows as ".3".
                    let rtl = s.direction.is_rtl();
                    // Every counter style's marker string already includes its suffix
                    // (e.g. ". ", " ", "、", ", ", "/ "), so no synthetic extra gap is added.
                    let gap = 0.0;
                    // In right-to-left text the space sits between the edge and the text.
                    let x = if rtl { cx + content_w + gap + (w - shown_w) } else { cx - w - gap };
                    let text = crate::bidi::visual(shown, ms.direction.is_rtl());
                    self.items.push(DisplayItem::Text { x, baseline, text, font, size, color: rgb(ms.color), alpha: alpha(ms.color, ms.paint_opacity) });
                }
            }
        }

        if let (Some((i, top)), Some(rect)) = (clip_rect, &s.clip_rect) {
            self.items[i].set_height((rect[2].unwrap_or(height) - top).max(0.0));
            self.items.push(DisplayItem::PopClip);
        }
        // The reference box of clip-path's shape (CSS Masking 1, 8.1), and
        // the shape's position in it from the border box's corner.
        let clip_ref = {
            let ins = match s.clip_box {
                slop_style::ClipBox::Border | slop_style::ClipBox::Stroke | slop_style::ClipBox::View => [0.0; 4],
                slop_style::ClipBox::Padding => bw,
                slop_style::ClipBox::HalfBorder => bw.map(|w| w * 0.5),
                slop_style::ClipBox::Content | slop_style::ClipBox::Fill => std::array::from_fn(|k| bw[k] + pad[k]),
                slop_style::ClipBox::Margin => [-margin(&s.margin[0], p.cw), -mr, -margin(&s.margin[2], p.cw), -ml],
            };
            [bx + ins[3], y + ins[0], (width - ins[1] - ins[3]).max(0.0), (height - ins[0] - ins[2]).max(0.0), ins[0], ins[1], ins[2], ins[3]]
        };
        if let (Some(i), Some(shape)) = (clip_path, &s.clip_shape) {
            use slop_style::{ClipShape, ShapeRadius};
            let [bx, y, width, height, it, ir, ib, il] = clip_ref;
            // The distance from (cx, cy) to the nearest or farthest corner.
            let corner = |cx: f32, cy: f32, far: bool| {
                let d = [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)].map(|(x, y): (f32, f32)| (x - cx).hypot(y - cy));
                if far { d.iter().copied().fold(0.0, f32::max) } else { d.iter().copied().fold(f32::INFINITY, f32::min) }
            };
            let (cx0, cy0, cw, ch, radii) = match shape {
                ClipShape::Box => {
                    // border-radius of the border box, shrunk (or grown) by
                    // the distance to this box (CSS Backgrounds 3, 5.2).
                    let (ow, oh) = (width + il + ir, height + it + ib);
                    let side = [(il, it), (ir, it), (ir, ib), (il, ib)];
                    let rr = std::array::from_fn(|k| {
                        let r = s.border_radius[k].resolve(ow).min(oh * 0.5).max(0.0);
                        let d = side[k].0.max(side[k].1);
                        if r <= 0.0 { 0.0 } else { (r - d).max(0.0) }
                    });
                    (bx, y, width, height, rr)
                }
                ClipShape::Inset { edges: [t, r, b, l], radii, .. } => {
                    let (t, r, b, l) = (t.resolve(height), r.resolve(width), b.resolve(height), l.resolve(width));
                    let cw = (width - l - r).max(0.0);
                    let ch = (height - t - b).max(0.0);
                    let rr = [
                        radii[0].resolve(cw).max(0.0),
                        radii[1].resolve(cw).max(0.0),
                        radii[2].resolve(cw).max(0.0),
                        radii[3].resolve(cw).max(0.0),
                    ];
                    (bx + l, y + t, cw, ch, rr)
                }
                ClipShape::Circle { radius, cx, cy } => {
                    let cx = cx.resolve(width);
                    let cy = cy.resolve(height);
                    let r = match radius {
                        ShapeRadius::ClosestSide => cx.min(width - cx).min(cy).min(height - cy).max(0.0),
                        ShapeRadius::FarthestSide => cx.max(width - cx).max(cy).max(height - cy).max(0.0),
                        ShapeRadius::ClosestCorner => corner(cx, cy, false),
                        ShapeRadius::FarthestCorner => corner(cx, cy, true),
                        ShapeRadius::Len(l) => l.resolve(((width * width + height * height) * 0.5).sqrt()).max(0.0),
                    };
                    (bx + cx - r, y + cy - r, 2.0 * r, 2.0 * r, [r; 4])
                }
                ClipShape::Ellipse { rx, ry, cx, cy } => {
                    let cx = cx.resolve(width);
                    let cy = cy.resolve(height);
                    let rx = match rx {
                        ShapeRadius::ClosestSide => cx.min(width - cx).max(0.0),
                        ShapeRadius::FarthestSide => cx.max(width - cx).max(0.0),
                        ShapeRadius::ClosestCorner => corner(cx, cy, false),
                        ShapeRadius::FarthestCorner => corner(cx, cy, true),
                        ShapeRadius::Len(l) => l.resolve(width).max(0.0),
                    };
                    let ry = match ry {
                        ShapeRadius::ClosestSide => cy.min(height - cy).max(0.0),
                        ShapeRadius::FarthestSide => cy.max(height - cy).max(0.0),
                        ShapeRadius::ClosestCorner => corner(cx, cy, false),
                        ShapeRadius::FarthestCorner => corner(cx, cy, true),
                        ShapeRadius::Len(l) => l.resolve(height).max(0.0),
                    };
                    let rr = if (rx - ry).abs() < 0.01 { [rx; 4] } else { [-1.0, 0.0, 0.0, 0.0] };
                    (bx + cx - rx, y + cy - ry, 2.0 * rx, 2.0 * ry, rr)
                }
                ClipShape::Polygon { .. }
                | ClipShape::Shape(_)
                | ClipShape::Path { .. }
                | ClipShape::Url(_) => unreachable!(),
            };
            self.items[i] = DisplayItem::PushClip { x: cx0, y: cy0, w: cw, h: ch, radii, corner_shape: [1.0; 4], positioned: true };
            self.items.push(DisplayItem::PopClip);
        }
        if let Some(i) = sticky {
            if let DisplayItem::PushSticky { box_rect, .. } = &mut self.items[i] {
                box_rect[2] = width;
                box_rect[3] = height;
            }
            self.items.push(DisplayItem::PopSticky);
            let pop_idx = self.items.len() - 1;
            self.sticky_areas.push(crate::StickyRecord {
                node: b.node,
                item_start: start.items,
                push_idx: i,
                pop_idx,
                links: start.links..self.links.len(),
                boxes: start.boxes..self.boxes.len(),
            });
        }
        if emit {
            if let Some(d) = s.perspective {
                let d = d.max(1.0);
                let final_po = [bx + s.perspective_origin[0].resolve(width), y + s.perspective_origin[1].resolve(height)];
                let mut ldepth = 0usize;
                for item in &mut self.items[persp_items_start..] {
                    match item {
                        DisplayItem::PushLayer { transform, .. } => {
                            if ldepth == 0 {
                                if let Some(t) = transform.as_mut() {
                                    if t.parent_persp.is_some() {
                                        t.parent_persp = Some((d, final_po));
                                    }
                                }
                            }
                            ldepth += 1;
                        }
                        DisplayItem::PopLayer => ldepth = ldepth.saturating_sub(1),
                        _ => {}
                    }
                }
            }
        }
        // The mask's tiles, positioned against the border box (`mask-origin`
        // and `mask-clip` pick other boxes per layer).
        let layer_mask = (emit && relative && transformed && mask_group).then(|| {
            let paint = [bx, box_y, width, box_h];
            let area = [bx + bw[3], box_y + bw[0], (width - bw[1] - bw[3]).max(0.0), (box_h - bw[0] - bw[2]).max(0.0)];
            let radii = crate::radii(&s, width, box_h);
            let no_clip_extent = if s.mask.iter().any(|l| l.clip == slop_style::background::BOX_NO_CLIP) {
                layer_items_bounds(&self.items[layer_at + 1..], paint)
            } else {
                paint
            };
            let (items, groups) = self.mask_tiles_in(&s.mask, paint, area, [bw, pad], radii, no_clip_extent);
            crate::LayerMask(std::rc::Rc::new(crate::MaskFill { layers: s.mask.clone(), color: 0, alpha: 0, items, groups }))
        });
        // CSS Transforms 1 §2.1: reference box for `transform-origin` and
        // percentage translations (`content-box`/`fill-box` vs border box).
        let (tf_ref_x, tf_ref_y, tf_ref_w, tf_ref_h) = if s.transform_box.uses_content_box() {
            (
                bx + bw[3] + pad[3],
                y + bw[0] + pad[0],
                (width - bw[1] - bw[3] - pad[1] - pad[3]).max(0.0),
                (height - bw[0] - bw[2] - pad[0] - pad[2]).max(0.0),
            )
        } else {
            (bx, y, width, height)
        };
        let mut used_matrix3d = false;
        let mut deferred_2d_translate: Option<(f32, f32)> = None;
        if emit && relative {
            if let (true, DisplayItem::PushLayer { transform, .. }) = (transformed, &mut self.items[layer_at]) {
                let ox_local = s.transform_origin[0].resolve(tf_ref_w);
                let oy_local = s.transform_origin[1].resolve(tf_ref_h);
                let origin = [tf_ref_x + ox_local, tf_ref_y + oy_local];
                let oz = s.transform_origin_z;
                let motion_m3d = s.motion.as_deref().and_then(|mp| {
                    let (rel_dx, rel_dy) = if s.position == Position::Relative {
                        let dx = s.left.resolve(cw).or_else(|| s.right.resolve(cw).map(|r| -r)).unwrap_or(0.0);
                        let vertical = |v: &Size| match v {
                            Size::Len(l) if l.has_percentage() => p.ch.map(|ch| l.resolve(ch)),
                            Size::Len(l) => Some(l.resolve(0.0)),
                            Size::Auto => None,
                        };
                        let dy = vertical(&s.top).or_else(|| vertical(&s.bottom).map(|b| -b)).unwrap_or(0.0);
                        (dx, dy)
                    } else {
                        (0.0, 0.0)
                    };
                    let cb = self.motion_cb_stack.last().copied().unwrap_or_else(|| {
                        crate::motion::MotionCb::from_rect([0.0, 0.0, self.viewport.width, self.viewport.height])
                    });
                    crate::motion::resolve_motion_matrix(
                        mp,
                        [bx + rel_dx, y + rel_dy, width, height],
                        [ox_local, oy_local],
                        &cb,
                        s.effective_zoom,
                        Some(self.doc),
                    )
                });
                let mut m3d = s.resolve_transform_with_motion_4x4(tf_ref_w, tf_ref_h, motion_m3d).map(|m| {
                    if oz.abs() > 1e-6 {
                        let tz_pos = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, oz, 1.0];
                        let tz_neg = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, -oz, 1.0];
                        slop_style::mul4(slop_style::mul4(tz_pos, m), tz_neg)
                    } else {
                        m
                    }
                });
                // CSS Transforms 2 §6.1: an abspos/fixedpos element whose containing block
                // is `preserve-3d` but whose DOM parent is NOT (an intermediate flat ancestor)
                // does not participate in the CB's 3D rendering context; project its output
                // onto z = 0 while preserving m[10]'s sign for backface-visibility checks.
                if flatten_3d {
                    if let Some(ref mut m) = m3d {
                        m[2] = 0.0;
                        m[6] = 0.0;
                        m[14] = 0.0;
                    }
                }
                let eff_preserve_3d = s.preserve_3d && !flatten_3d;
                let parent_persp = my_persp.filter(|_| m3d.is_some() || eff_preserve_3d).map(|(_, d, po)| (d, po));
                let has_persp = parent_persp.is_some();
                let need_m3d = !s.compositor_transform
                    && m3d.is_some_and(|m| !slop_style::is_matrix_2d(&m) || eff_preserve_3d || s.backface_hidden || has_persp || sticky.is_some());
                let matrix3d = if need_m3d {
                    used_matrix3d = true;
                    m3d
                } else if eff_preserve_3d || own_plane_override {
                    used_matrix3d = true;
                    Some(m3d.unwrap_or(slop_style::IDENTITY_4X4))
                } else {
                    None
                };
                // For purely 2D multi-op chains (e.g. `scale(2) translate(50px, 0)`),
                // extract the exact composed 2D linear matrix + translation so we stay
                // on the crisp snapped 2D raster path.
                let (matrix, composed_2d_translate) = match (matrix3d, m3d) {
                    (None, Some(m)) => ([m[0], m[1], m[4], m[5]], Some((m[12], m[13]))),
                    _ => (s.transform.unwrap_or([1.0, 0.0, 0.0, 1.0]), None),
                };
                let is_2d_linear_identity = (matrix[0] - 1.0).abs() < 1e-5
                    && matrix[1].abs() < 1e-5
                    && matrix[2].abs() < 1e-5
                    && (matrix[3] - 1.0).abs() < 1e-5;
                let has_fx = s.filter.is_some()
                    || s.filter_blur > 0.0
                    || s.filter_shadow.is_some()
                    || s.mix_blend_mode != slop_style::BlendMode::Normal
                    || has_clip_polygon
                    || mask_group
                    || compositor_layer
                    || s.will_change_transform;
                let unbaked_translate = s.compositor_transform || s.will_change_transform;
                // Pure 2D translation needs no offscreen raster layer;
                // `self.translate(start, end, tx, ty)` moves it directly without clipping children.
                // Keep the `Transform` layer for elements with CSS transitions or
                // `will-change: transform` so paint-only updates can patch
                // `tr.matrix` / `tr.translate` in-place without relayout.
                let pure_2d_translate = matrix3d.is_none()
                    && is_2d_linear_identity
                    && !eff_preserve_3d
                    && !s.backface_hidden
                    && !own_plane_override
                    && !has_fx
                    && s.transition_raw.is_none();
                if let Some((tx, ty)) = composed_2d_translate {
                    if !unbaked_translate && !used_matrix3d {
                        used_matrix3d = true;
                        deferred_2d_translate = Some((tx, ty));
                    }
                }
                if !pure_2d_translate {
                    let translate = if unbaked_translate && !used_matrix3d {
                        if let Some((tx, ty)) = composed_2d_translate {
                            [tx, ty]
                        } else {
                            s.translate.as_ref().map_or([0.0, 0.0], |(tx, ty)| [tx.resolve(tf_ref_w), ty.resolve(tf_ref_h)])
                        }
                    } else {
                        [0.0, 0.0]
                    };
                    *transform = Some(Box::new(crate::Transform {
                        node: compositor_layer.then_some(b.node).flatten(),
                        owner: b.node,
                        bounds: [bx, y, width, height],
                        origin,
                        matrix,
                        matrix3d,
                        translate,
                        opacity: s.layer_opacity,
                        filter: s.filter.as_ref().and_then(|ops| resolve_filter_ops(self.doc, ops)),
                        blur: s.filter_blur,
                        shadow: s.filter_shadow.as_ref().map(|d| (d.x, d.y, d.blur, [d.color.r, d.color.g, d.color.b, d.color.a])),
                        blend_mode: s.mix_blend_mode,
                        clip_polygon: match &s.clip_shape {
                            Some(slop_style::ClipShape::Polygon { even_odd, points }) => Some(std::rc::Rc::new((
                                *even_odd,
                                points.iter().map(|[lx, ly]| [clip_ref[7] + lx.resolve(clip_ref[2]), clip_ref[4] + ly.resolve(clip_ref[3])]).collect(),
                            ))),
                            Some(slop_style::ClipShape::Shape(sp)) => {
                                let pts = sp.flatten([clip_ref[7], clip_ref[4], clip_ref[2], clip_ref[3]]);
                                Some(std::rc::Rc::new((sp.even_odd, pts)))
                            }
                            Some(slop_style::ClipShape::Path { even_odd, d }) => {
                                let z = s.effective_zoom;
                                let pts = slop_style::shape::flatten_svg_path(d, clip_ref[7], clip_ref[4], z, z);
                                Some(std::rc::Rc::new((*even_odd, pts)))
                            }
                            Some(slop_style::ClipShape::Url(id)) => {
                                resolve_svg_clip_path(self.doc, id, clip_ref, s.effective_zoom).map(std::rc::Rc::new)
                            }
                            _ => None,
                        },
                        mask: layer_mask,
                        preserve_3d: eff_preserve_3d,
                        backface_hidden: s.backface_hidden,
                        parent_persp,
                    }));
                }
            }
            if let Some(outer) = outer_stack.take() {
                self.leave_layer(outer);
            }
            self.items.push(DisplayItem::PopLayer);
        }
        if let Some((tx, ty)) = deferred_2d_translate {
            let end = self.mark();
            self.translate(start, end, tx, ty);
        } else if !(s.compositor_transform || s.will_change_transform) && !used_matrix3d
            && let Some((tx, ty)) = &s.translate
        {
            // A transform's translation moves the box like relative positioning;
            // percentages are of the transform reference box.
            let end = self.mark();
            self.translate(start, end, tx.resolve(tf_ref_w), ty.resolve(tf_ref_h));
        }
        if s.position == Position::Relative {
            // Relative positioning moves the finished box without affecting flow.
            let dx = s.left.resolve(cw).or_else(|| s.right.resolve(cw).map(|r| -r)).unwrap_or(0.0);
            let vertical = |v: &Size| match v {
                Size::Len(l) if l.has_percentage() => p.ch.map(|ch| l.resolve(ch)),
                Size::Len(l) => Some(l.resolve(0.0)),
                Size::Auto => None,
            };
            let dy = vertical(&s.top).or_else(|| vertical(&s.bottom).map(|b| -b)).unwrap_or(0.0);
            let end = self.mark();
            if self.multicol_collecting && columns.is_none() && (dx != 0.0 || dy != 0.0) {
                // CSS Break 3 §5: relative positioning applies after fragmentation,
                // so defer the visual offset until `balance_columns` finishes splitting.
                self.multicol_rel_offsets.push(crate::FragRelOffset {
                    item_start: start.items,
                    item_end: end.items,
                    box_start: start.boxes,
                    box_end: end.boxes,
                    link_start: start.links,
                    link_end: end.links,
                    dx,
                    dy,
                });
            } else {
                self.translate(start, end, dx, dy);
            }
        }
        self.parent_perspective = my_persp;
        self.parent_preserve_3d = my_parent_p3d;
        self.parent_preserve_3d_bf_hidden = my_p3d_bf_hidden;
        self.current_block_node = outer_node;

        // CSS Containment 2 §3.3: layout containment treats the element as having
        // no baseline. Otherwise, CSS Align 3 §9.1 / CSS Flexbox §9.5 clamps a
        // scroll container's baseline to its border box.
        let (first_baseline, last_baseline) = if s.contain_layout {
            (None, None)
        } else if s.overflow_scroll_container {
            (
                first_baseline.map(|b| b.clamp(y, y + height)),
                last_baseline.map(|b| b.clamp(y, y + height)),
            )
        } else {
            (first_baseline, last_baseline)
        };
        BlockResult { width, height, content_height: natural_h + vb, first_baseline, last_baseline, cross_first_baseline: None, cross_last_baseline: None, cross_baseline_flipped: false, row_baseline_flipped: false, bg, border, clip, hit, images, shadows: (shadows.start, shadows.len()), inset_shadows: (inset_shadows.start, inset_shadows.len()), inset_shadow_vb: bw[0] + bw[2], bg_inset_v: color_inset[0] + color_inset[2], clip_inset, sticky_children, sticky_self: sticky }
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_children(
        &mut self,
        children: &'b [BlockBox],
        parent: &ComputedStyle,
        cx: f32,
        cy: f32,
        cw: f32,
        ch: Option<f32>,
        quirks_ch: Option<f32>,
        top_consumed: bool,
        bottom_escapes: bool,
        stretch_collapse_top: bool,
        stretch_collapse_bottom: bool,
        trim_start: bool,
        trim_end: bool,
        trim_mt: bool,
        trim_mb: bool,
    ) -> (f32, Option<f32>, Option<f32>) {
        self.layout_children_skipping(children, None, parent, cx, cy, cw, ch, quirks_ch, top_consumed, bottom_escapes, stretch_collapse_top, stretch_collapse_bottom, trim_start, trim_end, trim_mt, trim_mb)
    }

    /// [`Engine::layout_children`] leaving out the child at `skip` (a
    /// fieldset's legend, laid out on its own).
    #[allow(clippy::too_many_arguments)]
    fn layout_children_skipping(
        &mut self,
        children: impl BlockSlice<'b>,
        skip: Option<usize>,
        parent: &ComputedStyle,
        cx: f32,
        cy: f32,
        cw: f32,
        ch: Option<f32>,
        quirks_ch: Option<f32>,
        top_consumed: bool,
        bottom_escapes: bool,
        stretch_collapse_top: bool,
        stretch_collapse_bottom: bool,
        trim_start: bool,
        trim_end: bool,
        trim_mt: bool,
        trim_mb: bool,
    ) -> (f32, Option<f32>, Option<f32>) {
        let center = parent.text_align == TextAlign::WebkitCenter;
        let justify_items = (!parent.justify_items_normal).then_some((parent.justify_items, parent.justify_items_safe));
        let ortho_max_ch = if ch.is_none() {
            match &parent.max_height {
                Size::Len(l) if !l.has_percentage() => {
                    let vb_p = parent.padding[0].resolve(cw) + parent.padding[2].resolve(cw) + parent.border_width[0] + parent.border_width[2];
                    let raw_max = l.resolve(0.0);
                    let max_c = if parent.border_box { (raw_max - vb_p).max(0.0) } else { raw_max };
                    let min_c = if !parent.min_height_auto && !parent.min_height.has_percentage() {
                        let raw_min = parent.min_height.resolve(0.0);
                        if parent.border_box { (raw_min - vb_p).max(0.0) } else { raw_min }
                    } else {
                        0.0
                    };
                    Some(max_c.max(min_c))
                }
                _ => None,
            }
        } else {
            None
        };
        let first_in_flow = (0..children.len()).find(|&idx| Some(idx) != skip && children.get_ref(idx).in_flow());
        let last_in_flow = (0..children.len()).rev().find(|&idx| Some(idx) != skip && children.get_ref(idx).in_flow());
        let last_non_empty_in_flow = if trim_mb {
            (0..children.len()).rev().find(|&idx| {
                let c = children.get_ref(idx);
                Some(idx) != skip && c.in_flow() && (!self.empty_through(c) || c.style.block_step_size.is_some())
            })
        } else {
            None
        };
        let mut cursor = cy;
        let mut prev_mb: Option<f32> = None;
        let mut prev_child_top: Option<f32> = None;
        let mut prev_break_after: u8 = 0;
        let mut first_baseline = None;
        let mut last_baseline = None;
        let mut first = true;
        for index in 0..children.len() {
            let child = children.get_ref(index);
            if Some(index) == skip {
                continue;
            }
            // Out-of-flow boxes sit where the next in-flow box would start.
            let flow_y = cursor + prev_mb.unwrap_or(0.0).max(0.0);
            if child.style.is_out_of_flow() {
                if child.style.inline_static {
                    // An inline-level box: its static position is in an
                    // empty line box here, beside the floats, where
                    // text-align puts the line's start.
                    let (bx, bw) = self.band(flow_y, 1.0, cx, cw);
                    let rtl = parent.direction.is_rtl();
                    let x = match parent.text_align.physical(parent.direction) {
                        TextAlign::Right => bx + bw,
                        TextAlign::Center | TextAlign::WebkitCenter => bx + bw / 2.0,
                        TextAlign::Justify if rtl => bx + bw,
                        _ => bx,
                    };
                    self.defer_static(child, x, flow_y, rtl);
                    continue;
                }
                let parent_rtl = parent.direction.is_rtl();
                let is_direct_dom_child = match (child.node, self.current_block_node) {
                    (Some(cn), Some(pn)) => self.doc.parent(cn) == Some(pn),
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                let eff_abs_js: Option<(slop_style::Align, bool)> = match child.style.justify_self {
                    Some(_) if child.style.justify_self_normal => None,
                    Some(al) => Some((al, child.style.justify_self_safe)),
                    None if is_direct_dom_child && !parent.justify_items_normal => Some((parent.justify_items, parent.justify_items_safe)),
                    None => None,
                };
                if eff_abs_js.is_some() || parent_rtl {
                    let fx = if let Some((al, _)) = eff_abs_js {
                        let logical = al.logical(parent_rtl, child.style.direction.is_rtl());
                        let lf = match logical {
                            slop_style::Align::Center => 0.5,
                            slop_style::Align::End | slop_style::Align::LastBaseline => 1.0,
                            _ => 0.0,
                        };
                        if parent_rtl { 1.0 - lf } else { lf }
                    } else {
                        1.0
                    };
                    let safe_fx = if eff_abs_js.is_some_and(|(_, safe)| safe) {
                        Some(if parent_rtl { 1.0 } else { 0.0 })
                    } else {
                        None
                    };
                    self.defer_aligned(child, cx, flow_y, [cx, flow_y, cw, 0.0], fx, 0.0, safe_fx, None);
                } else {
                    self.defer(child, cx, flow_y);
                }
                continue;
            }
            // Once line-clamp has cut content, suppress subsequent floats and
            // in-flow sibling blocks (out-of-flow descendants whose containing
            // block precedes/contains the clamp point are still deferred).
            if self.clamp.as_ref().is_some_and(|c| c.cut) {
                self.defer_clamped_out_of_flow(child, cx, flow_y);
                continue;
            }
            if child.is_float() {
                self.place_float(child, cx, cw, flow_y, ch, parent.direction);
                continue;
            }
            let was_first = std::mem::replace(&mut first, false);
            let trailing_trimmed = trim_mb && last_non_empty_in_flow.map_or(true, |last_idx| index > last_idx);
            let mt = if (was_first && top_consumed) || trailing_trimmed { 0.0 } else { self.top_margin(child, cw) };
            let mut mb = if trailing_trimmed { 0.0 } else { self.bottom_margin(child, cw) };
            let gap = if trailing_trimmed {
                0.0
            } else {
                match prev_mb {
                    Some(p) => collapse(p, mt),
                    None => mt,
                }
            };
            let mut top = cursor + gap;
            let mut cleared = false;
            if child.style.clear != Clear::None {
                let clear = self.clear_y(child.style.clear.physical(parent.direction));
                if clear > top {
                    top = clear;
                    cleared = true;
                }
            }
            // Boxes that start their own formatting context sit beside floats
            // instead of flowing around them; if they do not fit, below.
            let (mut x, mut w) = (cx, cw);
            if self.floats.last().is_some_and(|f| !f.is_empty()) && self.establishes_bfc(child) {
                let need = self.needed_width(child, cw);
                loop {
                    (x, w) = self.band_box(top, 1.0, cx, cw);
                    // Only clear floats that actually intrude into [cx, cx + cw).
                    // If the full containing-block width is already unobstructed,
                    // moving below an unrelated float (e.g. a sidebar outside a
                    // margin-left column) cannot widen `w`.
                    if need <= w + 0.5 || w >= cw - 0.5 {
                        break;
                    }
                    match self.next_float_edge(top) {
                        Some(edge) => top = edge,
                        None => break,
                    }
                }
            }
            let collapse_mt = was_first && stretch_collapse_top;
            let collapse_mb = Some(index) == last_in_flow && stretch_collapse_bottom;
            // If line-clamp has already reached its line or height limit and
            // this sibling block has content/size, cut before it so its
            // borders, backgrounds, padding and margins do not appear.
            if self.clamp.as_ref().is_some_and(|c| c.left == 0 || c.bottom.is_some_and(|b| top > b + 0.01))
                && block_has_visual_content(child)
            {
                let to_ellipsize = self.clamp.as_mut().and_then(|clamp| {
                    if !clamp.cut {
                        clamp.cut = true;
                        clamp.last.map(|info| (info, clamp.ellipsis.clone()))
                    } else {
                        None
                    }
                });
                if let Some((info, ellipsis)) = to_ellipsize {
                    self.add_ellipsis(info, &ellipsis);
                }
                self.defer_clamped_out_of_flow(child, cx, flow_y);
                continue;
            }
            let child_trim_start = trim_start && Some(index) == first_in_flow;
            let child_trim_end = trim_end && Some(index) == last_in_flow;
            let child_trim_mt = trim_mt
                && was_first
                && !self.establishes_bfc(child)
                && child.style.border_width[0] == 0.0
                && child.style.padding[0].resolve(cw) == 0.0;
            let child_trim_mb = trim_mb
                && (Some(index) == last_non_empty_in_flow || trailing_trimmed)
                && !self.establishes_bfc(child)
                && child.style.border_width[2] == 0.0
                && child.style.padding[2].resolve(cw) == 0.0
                && child.style.height.is_auto();
            // CSS Align 3 / CSSWG #11462: a block-in-inline hoisted into its
            // containing block does not inherit `justify-items` from it.
            let child_justify_items = justify_items.filter(|_| match (child.node, self.current_block_node) {
                (Some(cn), Some(pn)) => self.doc.parent(cn) == Some(pn),
                _ => true,
            });
            let is_multicol_parent = parent.column_count.is_some() || parent.column_width.is_some();
            let eff_bb = if self.multicol_collecting { effective_break_before(child) } else { 0 };
            let eff_ba = if self.multicol_collecting { effective_break_after(child) } else { 0 };
            if self.multicol_collecting && is_forced_col_break(eff_bb) && (!was_first || is_multicol_parent) {
                // Record at `cursor` (before `child`'s margin-top) so that
                // `child`'s block-start margin is preserved after a forced
                // break (CSS Break 3 §5.2).
                self.multicol_forced_breaks.push(cursor);
            }
            let child_mark = self.mark();
            let avail_w = (w < cw - 0.5).then_some(w);
            let mut r = self.layout_block(child, Place { x, y: top, cw, avail_w, ch, ortho_max_ch, quirks_ch, center, rtl: parent.direction.is_rtl(), collapse_mt, collapse_mb, trim_start: child_trim_start, trim_end: child_trim_end, trim_mt: child_trim_mt, trim_mb: child_trim_mb, justify_items: child_justify_items, ..Place::default() });
            // CSS Rhythmic Sizing 1 §3.1: `block-step-size` with `margin-box` insertion.
            if child.style.block_step_insert == slop_style::BlockStepInsert::MarginBox {
                if let Some(step) = child.style.block_step_size.filter(|&st| st > 0.0) {
                    let outer = mt + r.height + mb;
                    let target = round_block_step(outer, step, child.style.block_step_round);
                    let delta = target - outer;
                    if delta.abs() > 1e-4 {
                        let (add_top, add_bot) = split_block_step_delta(
                            delta,
                            child.style.block_step_align,
                            child.style.block_step_insert,
                            child.style.margin[0].is_auto(),
                            child.style.margin[2].is_auto(),
                        );
                        if add_top.abs() > 1e-4 {
                            let end_m = self.mark();
                            self.translate(child_mark, end_m, 0.0, add_top);
                            top += add_top;
                            if let Some(b) = &mut r.first_baseline { *b += add_top; }
                            if let Some(b) = &mut r.last_baseline { *b += add_top; }
                        }
                        mb += add_bot;
                        if self.measuring == 0 {
                            let target_node = child.node.or_else(|| match &child.content {
                                Content::Inline(items) if items.len() == 1 => match &items[0] {
                                    Item::Replaced(rep) => Some(rep.node),
                                    _ => None,
                                },
                                _ => None,
                            });
                            if let Some(nid) = target_node {
                                let mut adj = (*child.style).clone();
                                adj.margin[0] = Size::Len(Length::px(mt + add_top));
                                adj.margin[2] = Size::Len(Length::px(mb));
                                self.adjusted_styles.insert(nid, std::rc::Rc::new(adj));
                            }
                        }
                    }
                }
            }
            // For `line-clamp: auto`, if an atomic/BFC child block overflows
            // `clamp.bottom` after earlier lines, rewind and clamp before it.
            if self.clamp.as_ref().is_some_and(|c| !c.cut && c.bottom.is_some_and(|b| top + r.height > b + 0.01) && c.last.is_some()) {
                self.rewind(child_mark);
                let to_ellipsize = self.clamp.as_mut().and_then(|clamp| {
                    clamp.cut = true;
                    clamp.last.map(|info| (info, clamp.ellipsis.clone()))
                });
                if let Some((info, ellipsis)) = to_ellipsize {
                    self.add_ellipsis(info, &ellipsis);
                }
                self.defer_clamped_out_of_flow(child, cx, flow_y);
                continue;
            }
            // In a height-constrained multicol container, a BFC child that
            // does not fit in the remaining column height beside an earlier
            // column's float fragments into a subsequent column where that
            // float does not intrude (full column width `cw`).
            if w < cw - 0.5
                && (parent.column_count.is_some() || parent.column_width.is_some())
                && ch.is_some_and(|col_h| top > cy + 0.5 && top + r.height > cy + col_h + 0.5)
            {
                self.rewind(child_mark);
                r = self.layout_block(child, Place { x: cx, y: top, cw, ch, quirks_ch, center, rtl: parent.direction.is_rtl(), trim_start: child_trim_start, trim_end: child_trim_end, justify_items: child_justify_items, ..Place::default() });
            }
            if r.height == 0.0 && child.marker.is_none() && !cleared && child.style.block_step_size.is_none() {
                // An empty first block whose margins went to the parent's
                // (see `top_margin`): so do those of the block after it.
                if was_first && top_consumed && prev_mb.is_none() && self.empty_through(child) {
                    first = true;
                    continue;
                }
                if trailing_trimmed {
                    continue;
                }
                // An empty block: its margins collapse through it.
                let through = collapse(mt, mb);
                prev_mb = Some(match prev_mb {
                    Some(p) => collapse(p, through),
                    None if was_first && top_consumed => mb,
                    None => through,
                });
                continue;
            }
            cursor = top + r.height;
            if self.multicol_collecting {
                if matches!(child.style.break_inside, 1 | 2) {
                    self.multicol_avoid.push((top, cursor));
                }
                if is_monolithic_block(child) {
                    self.multicol_monolithic.push((top, cursor));
                }
                // Class B break avoidance (CSS Break 3 §3.1): avoid breaking
                // between the previous sibling and this child when either
                // `prev.break-after` or `child.break-before` is `avoid` / `avoid-column`.
                if (is_avoid_col_break(prev_break_after) || is_avoid_col_break(eff_bb))
                    && !is_forced_col_break(eff_bb)
                {
                    if let Some(pt) = prev_child_top {
                        self.multicol_avoid.push((pt, cursor));
                    }
                }
                if is_forced_col_break(eff_ba) && (Some(index) != last_in_flow || is_multicol_parent) {
                    self.multicol_forced_breaks.push(cursor);
                }
            }
            prev_child_top = Some(top);
            prev_break_after = eff_ba;
            prev_mb = Some(mb);
            if first_baseline.is_none() {
                first_baseline = r.first_baseline;
            }
            if r.last_baseline.is_some() {
                last_baseline = r.last_baseline;
            }
        }
        // The content ends at the last child's bottom margin edge, also when
        // that margin is negative (CSS 2.1 10.6.3), unless `margin-trim: block-end`.
        let end = if bottom_escapes || trim_mb { cursor } else { cursor + prev_mb.unwrap_or(0.0) };
        ((end - cy).max(0.0), first_baseline, last_baseline)
    }

    /// Recursively flatten multicol children around any `column-span: all`
    /// elements (including those nested inside normal non-BFC blocks, CSS Multicol 1 §6.1).
    fn flatten_multicol_pieces(&self, children: &'b [BlockBox], content_w: f32, out: &mut Vec<MulticolPiece<'b>>) {
        for c in children {
            if c.in_flow() && c.style.column_span {
                out.push(MulticolPiece::Spanner { b: c, extra_mt: 0.0, extra_mb: 0.0 });
            } else if self.can_contain_spanner(c) && self.has_descendant_spanner(c) {
                if let Content::Blocks(inner) = &c.content {
                    let start = out.len();
                    self.flatten_multicol_pieces(inner, content_w, out);
                    if out.len() > start {
                        let w_mt = margin(&c.style.margin[0], content_w);
                        let w_mb = margin(&c.style.margin[2], content_w);
                        if let MulticolPiece::Spanner { extra_mt, .. } = &mut out[start] {
                            *extra_mt = if *extra_mt != 0.0 { collapse(*extra_mt, w_mt) } else { w_mt };
                        }
                        if let Some(MulticolPiece::Spanner { extra_mb, .. }) = out.last_mut() {
                            *extra_mb = if *extra_mb != 0.0 { collapse(*extra_mb, w_mb) } else { w_mb };
                        }
                    }
                }
            } else {
                out.push(MulticolPiece::ColBlock(c));
            }
        }
    }

    /// Lay out children of a multicol container that contains at least one
    /// `column-span: all` element (direct or nested in non-BFC blocks),
    /// splitting into balanced columnar segments separated by full-width
    /// spanners (CSS Multicol 1 §6.1).
    #[allow(clippy::too_many_arguments)]
    fn layout_multicol_children(
        &mut self,
        children: &'b [BlockBox],
        parent: &ComputedStyle,
        cx: f32,
        cy: f32,
        content_w: f32,
        flow_w: f32,
        n: u32,
        col_w: f32,
        gap: f32,
        definite: Option<f32>,
        pct_h: Option<f32>,
        quirks_ch: Option<f32>,
        trim_start: bool,
        trim_end: bool,
    ) -> (f32, Option<f32>, Option<f32>) {
        let multicol_mark = self.mark();
        let unbroken_cols = parent
            .gaps
            .as_ref()
            .is_some_and(|g| g.column_rule_break == slop_style::gaps::RuleBreak::None);
        let mut pieces = Vec::with_capacity(children.len());
        self.flatten_multicol_pieces(children, content_w, &mut pieces);

        let mut cur_y = cy;
        let mut first_baseline = None;
        let mut last_baseline = None;
        let mut prev_spanner_mb: Option<f32> = None;
        let mut seg: Vec<&'b BlockBox> = Vec::new();
        let mut seen_any_in_flow = false;

        for idx in 0..=pieces.len() {
            let spanner = if idx < pieces.len() {
                match pieces[idx] {
                    MulticolPiece::ColBlock(b) => {
                        seg.push(b);
                        continue;
                    }
                    MulticolPiece::Spanner { b, extra_mt, extra_mb } => Some((b, extra_mt, extra_mb)),
                }
            } else {
                None
            };
            let is_spanner = spanner.is_some();
            if !seg.is_empty() {
                let has_in_flow = seg.iter().any(|c| c.in_flow());
                if !has_in_flow {
                    // Only out-of-flow boxes between spanners: defer them without
                    // breaking margin collapsing between adjacent spanners.
                    let flow_y = cur_y + prev_spanner_mb.unwrap_or(0.0).max(0.0);
                    for &c in &seg {
                        self.defer(c, cx, flow_y);
                    }
                } else {
                    if let Some(mb) = prev_spanner_mb.take() {
                        cur_y += mb;
                    }
                    let is_first_seg = !seen_any_in_flow;
                    let is_last_seg = !is_spanner;
                    seen_any_in_flow = true;
                    let seg_mark = self.mark();
                    self.multicol_collecting = true;
                    self.clear_frag_data();
                    let rem_def = definite.map(|d| (d - (cur_y - cy)).max(0.0));
                    let seg_ch = pct_h.map(|d| (d - (cur_y - cy)).max(0.0));
                    let seg_qch = quirks_ch.map(|d| (d - (cur_y - cy)).max(0.0));
                    let seg_trim_mt = (parent.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0 && is_first_seg;
                    let seg_trim_mb = (parent.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) != 0 && is_last_seg;
                    let (seg_raw_h, fb, lb) = self.layout_children_skipping(
                        seg.as_slice(),
                        None,
                        parent,
                        cx,
                        cur_y,
                        flow_w,
                        seg_ch,
                        seg_qch,
                        seg_trim_mt,
                        false,
                        false,
                        false,
                        trim_start && is_first_seg,
                        trim_end && is_last_seg,
                        seg_trim_mt,
                        seg_trim_mb,
                    );
                    let frag = self.take_frag_data();
                    // CSS Multicol 1 §6.1: content before a spanner is always balanced.
                    let seg_h = self.balance_columns(
                        seg_mark,
                        cx,
                        cur_y,
                        seg_raw_h,
                        n,
                        col_w,
                        gap,
                        rem_def,
                        is_spanner,
                        unbroken_cols,
                        parent,
                        &frag,
                    );
                    cur_y += seg_h;
                    if first_baseline.is_none() {
                        first_baseline = fb;
                    }
                    if lb.is_some() {
                        last_baseline = lb;
                    }
                }
                seg.clear();
            }
            if let Some((sp, extra_mt, extra_mb)) = spanner {
                let is_first_piece = !seen_any_in_flow;
                seen_any_in_flow = true;
                let mt = if is_first_piece && (parent.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0 {
                    0.0
                } else {
                    let own = self.top_margin(sp, content_w);
                    if extra_mt != 0.0 { collapse(own, extra_mt) } else { own }
                };
                let own_mb = self.bottom_margin(sp, content_w);
                let mb = if extra_mb != 0.0 { collapse(own_mb, extra_mb) } else { own_mb };
                let gap_y = match prev_spanner_mb {
                    Some(p) => collapse(p, mt),
                    None => mt,
                };
                let sp_top = cur_y + gap_y;
                let saved_col = std::mem::replace(&mut self.multicol_collecting, false);
                let r = self.layout_block(
                    sp,
                    Place {
                        x: cx,
                        y: sp_top,
                        cw: content_w,
                        ch: pct_h,
                        quirks_ch,
                        bfc: true,
                        rtl: parent.direction.is_rtl(),
                        ..Place::default()
                    },
                );
                self.multicol_collecting = saved_col;
                cur_y = sp_top + r.height;
                prev_spanner_mb = Some(mb);
                if first_baseline.is_none() {
                    first_baseline = r.first_baseline;
                }
                if r.last_baseline.is_some() {
                    last_baseline = r.last_baseline;
                }
            }
        }
        if let Some(mb) = prev_spanner_mb {
            if (parent.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) == 0 {
                cur_y += mb;
            }
        }
        let total_h = (cur_y - cy).max(0.0);
        if self.measuring == 0 && unbroken_cols && n > 1 {
            let rule_h = definite.map_or(total_h, |d| d.max(total_h));
            let occ = vec![true; n as usize];
            let rules = crate::gaps::multicol_gap_rules(
                parent,
                cx,
                cy,
                rule_h,
                0.0,
                1,
                col_w,
                col_w + gap,
                n as usize,
                &occ,
                parent.direction.is_rtl(),
            );
            if !rules.is_empty() {
                self.splice_items(multicol_mark, rules);
            }
        }
        (total_h, first_baseline, last_baseline)
    }

    /// Walk a clamped-out in-flow block and defer any out-of-flow descendants
    /// whose containing block is an ancestor that precedes/contains the clamp
    /// point (CSS Overflow 4). Stops at any containing-block-establishing box.
    fn defer_clamped_out_of_flow(&mut self, b: &'b BlockBox, cx: f32, y: f32) {
        let s = &b.style;
        let is_cb = s.is_positioned()
            || s.has_transform()
            || s.perspective.is_some()
            || s.preserve_3d
            || s.has_filter
            || s.filter.is_some()
            || s.filter_blur > 0.0
            || s.filter_shadow.is_some()
            || s.contain_paint
            || s.contain_layout
            || s.will_change_abspos_cb;
        if is_cb {
            return;
        }
        match &b.content {
            Content::Blocks(children) => {
                for c in children {
                    if c.style.is_out_of_flow() {
                        self.defer(c, cx, y);
                    } else {
                        self.defer_clamped_out_of_flow(c, cx, y);
                    }
                }
            }
            Content::Inline(items) => {
                for item in items {
                    match item {
                        Item::Abs(ab) => self.defer(ab, cx, y),
                        Item::Box(bx) => self.defer_clamped_out_of_flow(bx, cx, y),
                        _ => {}
                    }
                }
            }
        }
    }

    /// The least width a box needs beside a float: its specified width (clamped
    /// by min/max-width) or its min-content width, with margins.
    fn needed_width(&mut self, b: &'b BlockBox, cw: f32) -> f32 {
        let s = b.style.clone();
        let mh = margin(&s.margin[1], cw) + margin(&s.margin[3], cw);
        let hb = s.padding[1].resolve(cw) + s.padding[3].resolve(cw) + s.border_width[1] + s.border_width[3];
        match s.width.resolve(cw) {
            Some(w) => {
                let content = if s.border_box { w - hb } else { w };
                clamp_width(&s, content, hb, cw) + hb + mh
            }
            None => {
                let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                let base = (self.intrinsic(b).0 - mh0).max(hb);
                clamp_width(&s, base - hb, hb, cw) + hb + mh
            }
        }
    }

    // ----- Floats --------------------------------------------------------------------------

    /// Lay out a float no higher than `y` in the container whose content box
    /// spans [cx, cx + cw), and record it in the current formatting context.
    pub(crate) fn place_float(&mut self, b: &'b BlockBox, cx: f32, cw: f32, y: f32, ch: Option<f32>, cb_dir: slop_style::Direction) {
        let s = b.style.clone();
        let (ml, mr) = (margin(&s.margin[3], cw), margin(&s.margin[1], cw));
        let (mt, mb) = (margin(&s.margin[0], cw), margin(&s.margin[2], cw));
        let width = self.fit_width(b, cw);
        let outer = width + ml + mr;
        let left = s.float.physical(cb_dir) == Float::Left;

        // Not above earlier floats, and below the ones it clears.
        let mut y = y;
        if let Some(floats) = self.floats.last() {
            y = floats.iter().map(|f| f.y0).fold(y, f32::max);
        }
        y = y.max(self.clear_y(s.clear.physical(cb_dir)));
        let (mut bx, mut bw) = self.band_box(y, 1.0, cx, cw);
        while outer > bw + 0.5 {
            match self.next_float_edge(y) {
                Some(edge) => y = edge,
                None => break,
            }
            (bx, bw) = self.band_box(y, 1.0, cx, cw);
        }
        let x = if left { bx } else { (bx + bw - outer).max(cx.min(bx)) };
        let r = self.layout_block(b, Place { x, y: y + mt, cw, ch, forced_width: Some(width), bfc: true, ..Place::default() });
        let shape = s.shape_outside.as_deref().map(|(clip_shape, clip_box)| {
            resolve_float_shape(&s, clip_shape, *clip_box, x, y, width, r.height, [mt, mr, mb, ml], cw)
        });
        let float = FloatBox { x0: x, x1: x + outer, y0: y, y1: y + mt + r.height + mb, left, shape };
        if float.y1 > float.y0 {
            if let Some(floats) = self.floats.last_mut() {
                floats.push(float);
            }
        }
    }

    // ----- Absolute positioning ------------------------------------------------------------

    /// Lay out the absolutely positioned boxes waiting for a containing block.
    /// Returns their border boxes (left, top, right, bottom), leaving out
    /// transformed boxes, which scrollable overflow measures only after
    /// the transform (not done yet; in-flow boxes are not either).
    pub(crate) fn layout_pending(&mut self, pending: Vec<Pending<'b>>, cb: Rect, fixed: bool, grid: Option<&crate::grid::GridLines>) -> Vec<[f32; 4]> {
        self.layout_pending_with_persp(pending, cb, fixed, grid, None, false)
    }

    pub(crate) fn layout_pending_with_persp(&mut self, pending: Vec<Pending<'b>>, cb: Rect, fixed: bool, grid: Option<&crate::grid::GridLines>, persp: Option<(Option<NodeId>, f32, [f32; 2])>, cb_rtl: bool) -> Vec<[f32; 4]> {
        self.layout_pending_in_3d(pending, cb, fixed, grid, persp, cb_rtl, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_pending_in_3d(
        &mut self,
        mut pending: Vec<Pending<'b>>,
        cb: Rect,
        fixed: bool,
        grid: Option<&crate::grid::GridLines>,
        persp: Option<(Option<NodeId>, f32, [f32; 2])>,
        cb_rtl: bool,
        cb_p3d: Option<Option<NodeId>>,
    ) -> Vec<[f32; 4]> {
        pending.sort_by_key(|p| p.b.style.z_index.unwrap_or(0));
        let mut boxes = Vec::new();
        for p in pending {
            // A grid containing block: the grid area that the box's lines
            // give (CSS Grid 1 §9.1).
            let cb = match p.area {
                Some([x, y, w, h]) => Rect { x, y, w, h },
                None => grid.and_then(|g| g.area(&p.b.style, cb)).unwrap_or(cb),
            };
            // CSS Transforms 2 §4.1: `perspective` applies only to direct children.
            let saved_persp = self.parent_perspective.take();
            if let Some((owner, d, orig)) = persp {
                if owner.is_some() && p.parent_node == owner {
                    self.parent_perspective = Some((owner, d, orig));
                }
            }
            // CSS Transforms 2 §6.1: abspos/fixedpos elements participate in a 3D
            // rendering context based on their DOM parent, not their containing block.
            let saved_p3d = self.parent_preserve_3d;
            let saved_flat = self.flatten_abs_in_3d;
            if let Some(cb_node) = cb_p3d {
                let direct_child = cb_node.is_some() && p.parent_node == cb_node;
                self.parent_preserve_3d = direct_child;
                self.flatten_abs_in_3d = !direct_child;
            } else {
                self.parent_preserve_3d = false;
                self.flatten_abs_in_3d = false;
            }
            let saved_stickies = std::mem::take(&mut self.stickies);
            boxes.extend(self.layout_abs(&p, cb, fixed, cb_rtl));
            self.stickies = saved_stickies;
            self.parent_perspective = saved_persp;
            self.parent_preserve_3d = saved_p3d;
            self.flatten_abs_in_3d = saved_flat;
        }
        boxes
    }

    /// Lay out one absolutely positioned box; returns its border box
    /// (left, top, right, bottom) unless it is transformed.
    fn layout_abs(&mut self, p: &Pending<'b>, cb: Rect, fixed: bool, cb_rtl: bool) -> Option<[f32; 4]> {
        let b = p.b;
        let s = b.style.clone();
        let (mut left, mut right) = (s.left.resolve(cb.w), s.right.resolve(cb.w));
        let (top, mut bottom) = (s.top.resolve(cb.h), s.bottom.resolve(cb.h));
        // CSS Positioned Layout 3 §4.1 (CSSWG #11478): if opposite insets produce
        // a negative-sized inset-modified containing block, adjust the weaker
        // inset so the IMCB size becomes 0.
        if let (Some(l), Some(r)) = (left, right) {
            if l + r > cb.w {
                if cb_rtl {
                    left = Some(cb.w - r);
                } else {
                    right = Some(cb.w - l);
                }
            }
        }
        if let (Some(t), Some(bo)) = (top, bottom) {
            if t + bo > cb.h {
                bottom = Some(cb.h - t);
            }
        }
        let (mut ml, mut mr) = (margin(&s.margin[3], cb.w), margin(&s.margin[1], cb.w));
        let (mut mt, mb) = (margin(&s.margin[0], cb.w), margin(&s.margin[2], cb.w));
        let hb = s.padding[1].resolve(cb.w) + s.padding[3].resolve(cb.w) + s.border_width[1] + s.border_width[3];
        let vb = s.padding[0].resolve(cb.w) + s.padding[2].resolve(cb.w) + s.border_width[0] + s.border_width[2];

        let is_table = matches!(b.kind, Kind::Table { .. });
        let justify_explicit_stretch = s.justify_self == Some(slop_style::Align::Stretch) && !s.justify_self_normal;
        let align_explicit_stretch = s.align_self == Some(slop_style::Align::Stretch) && !s.align_self_normal;
        let justify_fit = matches!(s.justify_self, Some(a) if a != slop_style::Align::Stretch) || (is_table && !justify_explicit_stretch);
        let align_fit = matches!(s.align_self, Some(a) if a != slop_style::Align::Stretch) || (is_table && !align_explicit_stretch);

        let height_auto = s.height.is_auto();
        let imcb_h = match (top, bottom) {
            (Some(t), Some(bo)) => (cb.h - t - bo).max(0.0),
            (Some(t), None) => (cb.h - t).max(0.0),
            (None, Some(bo)) => (cb.h - bo).max(0.0),
            (None, None) => {
                if p.area.is_some() || p.static_align.is_some() {
                    cb.h
                } else if p.static_bottom {
                    (p.y - cb.y).max(0.0)
                } else {
                    (cb.y + cb.h - p.y).max(0.0)
                }
            }
        };
        let abs_stretch_h = (imcb_h - mt - mb).max(vb);
        let inset_h = if s.height_intrinsic == 5 {
            let mut h = abs_stretch_h;
            if let Size::Len(l) = &s.max_height {
                let m = l.resolve(cb.h);
                h = h.min(if s.border_box { m.max(vb) } else { m + vb });
            }
            if !s.min_height_auto && s.min_height_intrinsic == 0 {
                let m = s.min_height.resolve(cb.h);
                h = h.max(if s.border_box { m.max(vb) } else { m + vb });
            }
            Some(h)
        } else if (s.min_height_intrinsic == 5 || s.max_height_intrinsic == 5) && !height_auto {
            if let Size::Len(l) = &s.height {
                let raw = l.resolve(cb.h);
                let mut h = if s.border_box { raw.max(vb) } else { raw + vb };
                if s.max_height_intrinsic == 5 {
                    h = h.min(abs_stretch_h);
                } else if let Size::Len(ml) = &s.max_height {
                    let m = ml.resolve(cb.h);
                    h = h.min(if s.border_box { m.max(vb) } else { m + vb });
                }
                if s.min_height_intrinsic == 5 {
                    h = h.max(abs_stretch_h);
                } else if !s.min_height_auto && s.min_height_intrinsic == 0 {
                    let m = s.min_height.resolve(cb.h);
                    h = h.max(if s.border_box { m.max(vb) } else { m + vb });
                }
                Some(h)
            } else {
                None
            }
        } else {
            match (top, bottom) {
                (Some(t), Some(bo)) if height_auto && !s.height_fit && !s.max_height_fit && !align_fit => Some((cb.h - t - bo - mt - mb).max(vb)),
                _ => None,
            }
        };
        let imcb_w = match (left, right, p.static_align) {
            (Some(l), Some(r), _) => (cb.w - l - r).max(0.0),
            (Some(l), None, _) => (cb.w - l).max(0.0),
            (None, Some(r), _) => (cb.w - r).max(0.0),
            (None, None, Some(([ax, _, aw, _], fx, _, _, _))) => {
                if (fx - 0.5).abs() < 1e-3 {
                    let center = ax + aw * 0.5;
                    2.0 * (center - cb.x).min(cb.x + cb.w - center).max(0.0)
                } else if fx > 0.5 {
                    (ax + aw - cb.x).max(0.0)
                } else {
                    (cb.x + cb.w - ax).max(0.0)
                }
            }
            (None, None, None) if p.area.is_some() => cb.w,
            (None, None, None) => {
                if p.static_right { (p.x - cb.x).max(0.0) } else { (cb.x + cb.w - p.x).max(0.0) }
            }
        };
        let abs_stretch_w = (imcb_w - ml - mr).max(hb);
        let abs_avail_w = (imcb_w - ml - mr).max(0.0);
        let abs_is_fit_ctx = !(left.is_some() && right.is_some());
        let abs_width_resolved = match &s.width {
            Size::Len(l) => Some(self.resolve_calc_size_width(b, l, cb.w, abs_avail_w, hb, abs_is_fit_ctx)),
            Size::Auto => None,
        };
        let width_stretched = abs_width_resolved.is_none()
            && left.is_some()
            && right.is_some()
            && (s.width_intrinsic == 5 || (!s.width_fit && !s.max_width_fit && !justify_fit));
        let mut width = match (abs_width_resolved, left, right) {
            (Some(w), _, _) => {
                let mut w = clamp_width(&s, if s.border_box { w - hb } else { w }, hb, cb.w) + hb;
                if is_table {
                    let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                    w = w.max(self.intrinsic(b).0 - mh0);
                }
                w
            }
            (None, _, _) if s.width_intrinsic == 5 => {
                let mut w = clamp_width(&s, (imcb_w - ml - mr - hb).max(0.0), hb, cb.w) + hb;
                if is_table {
                    let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                    w = w.max(self.intrinsic(b).0 - mh0);
                }
                w
            }
            (None, Some(l), Some(r)) if width_stretched => {
                let mut w = clamp_width(&s, cb.w - l - r - ml - mr - hb, hb, cb.w) + hb;
                if is_table {
                    let mh0 = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
                    w = w.max(self.intrinsic(b).0 - mh0);
                }
                w
            }
            (None, l, r) => {
                let avail = if is_table { imcb_w.min(cb.w) } else { imcb_w };
                match &b.content {
                    // A positioned image (its wrapper): an automatic width
                    // follows its used height (CSS 2.1 10.3.8 and 10.3.2),
                    // which here may be a percentage of the containing
                    // block; shrink-to-fit would measure without it and
                    // use the natural width.
                    Content::Inline(items) if matches!(items.as_slice(), [Item::Replaced(_)]) => {
                        let [Item::Replaced(img)] = items.as_slice() else { unreachable!() };
                        let (w, _) = crate::inline::replaced_size(img, Some(cb.w), s.height.resolve(cb.h).or(inset_h), false);
                        let is = &img.style;
                        w + is.padding[1].resolve(cb.w) + is.padding[3].resolve(cb.w) + is.border_width[1] + is.border_width[3]
                    }
                    _ => {
                        if let Some(rw) = ratio_width_for_abs(&s, cb.w, cb.h, inset_h) {
                            clamp_width(&s, rw - hb, hb, cb.w) + hb
                        } else {
                            let saved_afh = std::mem::replace(&mut self.abs_forced_h, inset_h);
                            let w = self.fit_width_in(b, cb.w, avail);
                            self.abs_forced_h = saved_afh;
                            if s.max_width_fit {
                                if let (Some(l), Some(r)) = (l, r) {
                                    w.min((cb.w - l - r - ml - mr).max(hb))
                                } else {
                                    w
                                }
                            } else {
                                w
                            }
                        }
                    }
                }
            }
        };
        if s.max_width_intrinsic == 5 {
            width = width.min(abs_stretch_w);
            if !s.min_width_auto && s.min_width_intrinsic == 0 {
                let mw = s.min_width.resolve(cb.w);
                width = width.max(if s.border_box { mw.max(hb) } else { mw + hb });
            }
        }
        if s.min_width_intrinsic == 5 {
            width = width.max(abs_stretch_w);
        }
        if let Size::Len(max_l) = &s.max_width {
            if max_l.calc_size_basis().is_some() {
                let mw = self.resolve_calc_size_width(b, max_l, cb.w, abs_avail_w, hb, abs_is_fit_ctx);
                width = width.min(if s.border_box { mw.max(hb) } else { mw + hb });
            }
        }
        if s.min_width.calc_size_basis().is_some() {
            let mw = self.resolve_calc_size_width(b, &s.min_width, cb.w, abs_avail_w, hb, abs_is_fit_ctx);
            width = width.max(if s.border_box { mw.max(hb) } else { mw + hb });
        }
        // Both offsets: auto margins (or justify-self) place the box in the IMCB.
        let mut justify_dx = 0.0;
        if let (Some(l), Some(r)) = (left, right) {
            let free = cb.w - l - r - width;
            match (s.margin[3].is_auto(), s.margin[1].is_auto()) {
                (true, true) => {
                    if free < 0.0 {
                        if cb_rtl {
                            mr = 0.0;
                            ml = free;
                        } else {
                            ml = 0.0;
                            mr = free;
                        }
                    } else {
                        ml = free / 2.0;
                        mr = ml;
                    }
                }
                (true, false) => ml = free - mr,
                (false, true) => mr = free - ml,
                (false, false) => {
                    let imcb_l = cb.x + l;
                    let imcb_r = cb.x + cb.w - r;
                    let outer = width + ml + mr;
                    if let Some(al) = s.justify_self.filter(|&a| !s.justify_self_normal && a != slop_style::Align::Stretch) {
                        let logical = al.logical(cb_rtl, s.direction.is_rtl());
                        let pos = abs_align_pos(imcb_l, imcb_r, cb.x, cb.x + cb.w, outer, logical, cb_rtl, s.justify_self_safe, s.justify_self_unsafe);
                        justify_dx = pos - imcb_l;
                    } else if cb_rtl && !width_stretched {
                        justify_dx = free - ml - mr;
                    } else if cb_rtl && (free - ml - mr).abs() > 0.01 {
                        justify_dx = free - ml - mr;
                    }
                }
            }
        }
        let x = match (left, right) {
            (Some(l), _) => cb.x + l + justify_dx,
            (None, Some(r)) => cb.x + cb.w - r - width - ml - mr,
            (None, None) if p.static_right => p.x - width - ml - mr,
            (None, None) => match p.static_align {
                Some(([ax, _, aw, _], fx, _, safe_fx, _)) => {
                    let outer = width + ml + mr;
                    let free = aw - outer;
                    let mut pos = ax + free * fx;
                    if let Some(sf) = safe_fx {
                        // CSS Align 3 §5.3 / CSSWG #11934: `safe` prevents overflow
                        // past the start edge of the containing block.
                        if sf > 0.5 {
                            if pos + outer > cb.x + cb.w {
                                pos = (cb.x + cb.w - outer).min(ax + aw - outer);
                            }
                        } else if pos < cb.x {
                            pos = cb.x.max(ax);
                        }
                    }
                    pos
                }
                None => p.x,
            },
        };
        // In a grid area, auto offsets put the box where justify-self says
        // (start when it says nothing; CSS Align 3 §6.1). When `static_align`
        // is set (direct abspos children of grid containers), it already
        // handled full alignment including `justify-items`, `safe`, and WM.
        let x = match (p.area, p.static_align, left, right) {
            (Some([ax, _, aw, _]), None, None, None) => {
                let free = aw - width - ml - mr;
                match s.justify_self.map(|a| a.logical(cb_rtl, s.direction.is_rtl())) {
                    Some(slop_style::Align::End | slop_style::Align::LastBaseline) => if cb_rtl { ax } else { ax + free },
                    Some(slop_style::Align::Center) => ax + free / 2.0,
                    _ => if cb_rtl { ax + free } else { ax },
                }
            }
            _ => x,
        };
        let forced_height = inset_h;
        let y = top.map_or(p.y, |t| cb.y + t);

        let z = s.z_index.unwrap_or(0);
        let is_context = fixed
            || s.z_index.is_some()
            || s.has_transform()
            || s.perspective.is_some()
            || s.preserve_3d
            || s.isolation_isolate
            || s.mix_blend_mode != slop_style::BlendMode::Normal
            || s.opacity < 1.0
            || s.has_filter
            || s.filter.is_some()
            || s.clip_shape.is_some()
            || !s.mask.is_empty()
            || s.will_change_stacking_context
            || s.will_change_z_index;
        let order = if p.order & 0x8000_0000 != 0 { p.order } else { self.layer_order(b.node, p.order) };
        self.items.push(DisplayItem::PushLayer { z, order, transform: None, escapes: true, context: is_context, fixed });
        let outer_stack = self.enter_layer(z, b.node, is_context);
        let start = self.mark();
        let abs_ch = if forced_height.is_none() && (s.min_height_intrinsic == 5 || s.max_height_intrinsic == 5) {
            imcb_h
        } else {
            cb.h
        };
        let mut r = self.layout_block(b, Place { x, y: y + mt, cw: cb.w, ch: Some(abs_ch), forced_width: Some(width), forced_height, bfc: true, ..Place::default() });
        if s.max_height_fit && height_auto {
            if let (Some(t), Some(bo)) = (top, bottom) {
                let cap = (cb.h - t - bo - mt - mb).max(vb);
                if r.height > cap {
                    self.set_height(&mut r, cap);
                }
            }
        }
        let end = self.mark();
        let mut dy = 0.0;
        if let (Some(t), Some(bo)) = (top, bottom) {
            let free = cb.h - t - bo - r.height;
            match (s.margin[0].is_auto(), s.margin[2].is_auto()) {
                (true, true) => {
                    mt = free / 2.0;
                    dy = mt;
                }
                (true, false) => {
                    mt = free - mb;
                    dy = mt;
                }
                (false, true) => {}
                (false, false) => {
                    if let Some(al) = s.align_self.filter(|&a| !s.align_self_normal && a != slop_style::Align::Stretch) {
                        let imcb_t = cb.y + t;
                        let imcb_b = cb.y + cb.h - bo;
                        let outer = r.height + mt + mb;
                        let logical = match al {
                            slop_style::Align::SelfStart => slop_style::Align::Start,
                            slop_style::Align::SelfEnd => slop_style::Align::End,
                            other => other,
                        };
                        let pos = abs_align_pos(imcb_t, imcb_b, cb.y, cb.y + cb.h, outer, logical, false, s.align_self_safe, s.align_self_unsafe);
                        dy = pos - imcb_t;
                    }
                }
            }
        } else if let (None, Some(bo)) = (top, bottom) {
            dy = cb.y + cb.h - bo - mb - r.height - (y + mt);
        } else if let (Some(([_, ay, _, ah], _, fy, _, safe_fy)), None, None) = (p.static_align, top, bottom) {
            // In a flex or grid container, aligned across or down it.
            let outer = r.height + mt + mb;
            let free = ah - outer;
            let mut pos = ay + free * fy;
            if let Some(sf) = safe_fy {
                if sf > 0.5 {
                    if pos + outer > cb.y + cb.h {
                        pos = (cb.y + cb.h - outer).min(ay + ah - outer);
                    }
                } else if pos < cb.y {
                    pos = cb.y.max(ay);
                }
            }
            dy = pos - (y + mt) + mt;
        } else if let (Some([_, _, _, ah]), None, None) = (p.area, top, bottom) {
            // And align-self in the block direction.
            let free = ah - r.height - mt - mb;
            dy = match s.align_self {
                Some(slop_style::Align::End | slop_style::Align::SelfEnd | slop_style::Align::LastBaseline) => free,
                Some(slop_style::Align::Center) => free / 2.0,
                _ => 0.0,
            };
        } else if top.is_none() && bottom.is_none() && p.static_bottom {
            dy = p.y - r.height - mb - (y + mt);
        }
        self.translate(start, end, ml - margin(&s.margin[3], cb.w), dy);
        self.leave_layer(outer_stack);
        self.items.push(DisplayItem::PopLayer);
        if self.multicol_collecting && self.measuring == 0 {
            self.multicol_oof_ranges.push(crate::FragOofRange {
                item_start: start.items,
                item_end: self.items.len(),
                box_start: start.boxes,
                box_end: self.boxes.len(),
            });
        }
        let transformed = s.has_transform() || s.preserve_3d;
        (!transformed).then(|| [x + ml, y + mt + dy, x + ml + width, y + mt + dy + r.height])
    }
}

/// Resolve an abspos margin-box start position within an inset-modified
/// containing block `[imcb_start, imcb_end]` and containing block `[cb_start, cb_end]`,
/// applying `safe`, `unsafe`, or default overflow alignment (CSS Position 3 §4.2).
/// `rtl` indicates whether the alignment container's start edge is the physical max edge.
#[allow(clippy::too_many_arguments)]
fn abs_align_pos(
    imcb_start: f32,
    imcb_end: f32,
    cb_start: f32,
    cb_end: f32,
    outer_size: f32,
    logical: slop_style::Align,
    rtl: bool,
    safe: bool,
    unsafe_align: bool,
) -> f32 {
    let free = imcb_end - imcb_start - outer_size;
    let logical_off = match logical {
        slop_style::Align::Center => free * 0.5,
        slop_style::Align::End | slop_style::Align::LastBaseline => free,
        _ => 0.0,
    };
    let mut pos = if rtl {
        imcb_end - outer_size - logical_off
    } else {
        imcb_start + logical_off
    };
    if !unsafe_align {
        let bound_start = cb_start.min(imcb_start);
        let bound_end = cb_end.max(imcb_end);
        if rtl {
            if !safe && pos < bound_start {
                pos = bound_start;
            }
            if pos + outer_size > bound_end {
                pos = bound_end - outer_size;
            }
        } else {
            if !safe && pos + outer_size > bound_end {
                pos = bound_end - outer_size;
            }
            if pos < bound_start {
                pos = bound_start;
            }
        }
    }
    pos
}

/// Apply `min-width` and `max-width` to a content width.
/// The border-box width an automatic width takes from `aspect-ratio` and a
/// fixed height (CSS Sizing 4, 5.1), if the box has both.
pub(crate) fn ratio_width(s: &ComputedStyle, cw: f32) -> Option<f32> {
    let ratio = s.aspect_ratio.filter(|r| *r > 0.0)?;
    let Size::Len(h) = &s.height else { return None };
    if h.has_percentage() || !s.width.is_auto() {
        return None;
    }
    let h = h.resolve(0.0);
    let hb = s.padding[1].resolve(cw) + s.padding[3].resolve(cw) + s.border_width[1] + s.border_width[3];
    let vb = s.padding[0].resolve(cw) + s.padding[2].resolve(cw) + s.border_width[0] + s.border_width[2];
    Some(match (s.border_box, s.aspect_auto) {
        (true, false) => (h * ratio).max(hb),
        (true, true) => (h - vb).max(0.0) * ratio + hb,
        (false, _) => (h * ratio).max(0.0) + hb,
    })
}

/// The border-box width an absolutely positioned box with `width: auto`
/// derives from `aspect-ratio` and its definite height (including percentage
/// heights resolved against `cb_h` or inset-stretched `inset_h`, CSS Sizing 4
/// §5.1 / CSS Position 3).
fn ratio_width_for_abs(s: &ComputedStyle, cb_w: f32, cb_h: f32, inset_h: Option<f32>) -> Option<f32> {
    let ratio = s.aspect_ratio.filter(|r| *r > 0.0 && r.is_finite())?;
    if !s.width.is_auto() {
        return None;
    }
    let hb = s.padding[1].resolve(cb_w) + s.padding[3].resolve(cb_w) + s.border_width[1] + s.border_width[3];
    let vb = s.padding[0].resolve(cb_w) + s.padding[2].resolve(cb_w) + s.border_width[0] + s.border_width[2];
    let mut h = if let Some(explicit_h) = s.height.resolve(cb_h) {
        if s.border_box { explicit_h } else { explicit_h + vb }
    } else if let Some(ih) = inset_h {
        ih
    } else {
        return None;
    };
    if let Some(max_h) = s.max_height.resolve(cb_h) {
        let max_bb = if s.border_box { max_h } else { max_h + vb };
        h = h.min(max_bb);
    }
    let min_h = s.min_height.resolve(cb_h);
    if min_h > 0.0 {
        let min_bb = if s.border_box { min_h } else { min_h + vb };
        h = h.max(min_bb);
    }
    let content_h = (h - vb).max(0.0);
    Some(match (s.border_box, s.aspect_auto) {
        (true, false) => (h * ratio).max(hb),
        (true, true) => content_h * ratio + hb,
        (false, _) => content_h * ratio + hb,
    })
}

pub(crate) fn clamp_width(s: &ComputedStyle, content: f32, hb: f32, cw: f32) -> f32 {
    let mut c = content;
    // With `aspect-ratio` and an automatic width, fixed height limits pass
    // through the ratio to the width (CSS Sizing 4 §5.2).
    if let (Some(r), true) = (s.aspect_ratio.filter(|r| *r > 0.0), s.width.is_auto() && s.height.is_auto()) {
        let fixed = |l: &Length| (!l.has_percentage()).then(|| l.resolve(0.0));
        let vb = s.padding[0].resolve(cw) + s.padding[2].resolve(cw) + s.border_width[0] + s.border_width[2];
        let h_to_content_w = |m: f32| -> f32 {
            if s.border_box && !s.aspect_auto {
                ((m.max(vb) * r).max(hb) - hb).max(0.0)
            } else if s.border_box {
                (m - vb).max(0.0) * r
            } else {
                m * r
            }
        };
        if let Size::Len(max) = &s.max_height {
            if let Some(m) = fixed(max) {
                c = c.min(h_to_content_w(m));
            }
        }
        if let Some(m) = fixed(&s.min_height).filter(|m| *m > 0.0) {
            c = c.max(h_to_content_w(m));
        }
    }
    if let Size::Len(max_l) = &s.max_width {
        if max_l.calc_size_basis().is_none() {
            let max = max_l.resolve(cw);
            c = c.min(if s.border_box { max - hb } else { max });
        }
    }
    let min = if s.min_width.calc_size_basis().is_none() { s.min_width.resolve(cw) } else { 0.0 };
    c.max(if s.border_box { min - hb } else { min }).max(0.0)
}

/// A box that paints nothing but its own background: no children, marker,
/// border, outline or shadow. Its mask can be applied to the background
/// alone (`Backgrounds` with a `MaskFill`), which is the same as masking
/// the whole box.
fn mask_leaf(b: &BlockBox, s: &slop_style::ComputedStyle) -> bool {
    let empty = match &b.content {
        Content::Blocks(v) => v.is_empty(),
        Content::Inline(items) => items.iter().all(|i| match i {
            Item::Text { text, .. } => text.chars().all(char::is_whitespace),
            Item::Bidi(_) | Item::FirstLine(_) => true,
            _ => false,
        }),
    };
    empty && b.marker.is_none() && s.border_width.iter().all(|&w| w <= 0.0) && s.box_shadow.is_empty() && s.outline.is_none()
}

/// Bounding box of display items inside a masked layer, unioned with `base`,
/// so `mask-clip: no-clip` tiles cover overflowing children, shadows, and outlines.
fn layer_items_bounds(items: &[DisplayItem], base: [f32; 4]) -> [f32; 4] {
    let (mut x0, mut y0, mut x1, mut y1) = (base[0], base[1], base[0] + base[2], base[1] + base[3]);
    let mut include = |x: f32, y: f32, w: f32, h: f32| {
        if w > 0.0 && h > 0.0 {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + w);
            y1 = y1.max(y + h);
        }
    };
    for item in items {
        match item {
            DisplayItem::Rect { x, y, w, h, .. }
            | DisplayItem::RoundRect { x, y, w, h, .. }
            | DisplayItem::Border { x, y, w, h, .. }
            | DisplayItem::Image { x, y, w, h, .. }
            | DisplayItem::Svg { x, y, w, h, .. }
            | DisplayItem::Picture { x, y, w, h, .. }
            | DisplayItem::Gradient { x, y, w, h, .. } => include(*x, *y, *w, *h),
            DisplayItem::Backgrounds { paint, .. } => include(paint[0], paint[1], paint[2], paint[3]),
            DisplayItem::Shadow { x, y, w, h, dx, dy, blur, spread, inset, .. } => {
                if *inset {
                    include(*x, *y, *w, *h);
                } else {
                    let grow = spread.max(0.0) + blur.clamp(0.0, 64.0) * 3.0;
                    include(x + dx - grow, y + dy - grow, w + 2.0 * grow, h + 2.0 * grow);
                }
            }
            DisplayItem::Text { x, baseline, text, size, .. } => {
                include(*x, baseline - size, (text.len() as f32 * size * 0.7).max(*size), size * 1.5);
            }
            DisplayItem::PushLayer { transform: Some(t), .. } | DisplayItem::PushTransform(t) => {
                include(t.bounds[0], t.bounds[1], t.bounds[2], t.bounds[3]);
            }
            _ => {}
        }
    }
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Resolve any `FilterOp::Url("#id")` entries in `ops` against inline SVG
/// `<filter id="...">` elements in `doc`. Returns `None` if a `url()` refers
/// to a missing or non-`<filter>` element (Filter Effects 1 §7: the whole
/// filter chain is ignored).
fn resolve_filter_ops(
    doc: &slop_html::Document,
    ops: &std::sync::Arc<[slop_style::FilterOp]>,
) -> Option<std::sync::Arc<[slop_style::FilterOp]>> {
    if !ops.iter().any(|op| matches!(op, slop_style::FilterOp::Url(_))) {
        return Some(std::sync::Arc::clone(ops));
    }
    fn serialize_svg_node(doc: &slop_html::Document, node: slop_html::NodeId, out: &mut String) {
        if let Some(el) = doc.element(node) {
            out.push('<');
            out.push_str(&el.name);
            for a in &el.attrs {
                out.push(' ');
                out.push_str(&a.name);
                out.push_str("=\"");
                for ch in a.value.chars() {
                    match ch {
                        '&' => out.push_str("&amp;"),
                        '"' => out.push_str("&quot;"),
                        '<' => out.push_str("&lt;"),
                        '>' => out.push_str("&gt;"),
                        _ => out.push(ch),
                    }
                }
                out.push('"');
            }
            out.push('>');
            for &child in doc.children(node) {
                serialize_svg_node(doc, child, out);
            }
            out.push_str("</");
            out.push_str(&el.name);
            out.push('>');
        }
    }
    fn find_filter(doc: &slop_html::Document, id: &str) -> Option<slop_html::NodeId> {
        doc.descendants(slop_html::Document::ROOT).find(|&n| {
            doc.element(n)
                .is_some_and(|el| el.name.eq_ignore_ascii_case("filter") && el.attr("id") == Some(id))
        })
    }
    let mut resolved = Vec::with_capacity(ops.len());
    for op in ops.iter() {
        match op {
            slop_style::FilterOp::Url(u) => {
                let id = u.split_once('#').map(|(_, frag)| frag).filter(|f| !f.is_empty())?;
                let first = find_filter(doc, id)?;
                let mut xml = String::new();
                let mut visited = Vec::with_capacity(4);
                let mut cur = Some(first);
                while let Some(node) = cur {
                    if visited.len() >= 4 || visited.contains(&node) {
                        break;
                    }
                    visited.push(node);
                    serialize_svg_node(doc, node, &mut xml);
                    cur = doc.element(node).and_then(|el| {
                        let href = el.attr("href").or_else(|| el.attr("xlink:href"))?;
                        let next_id = href.strip_prefix('#')?;
                        find_filter(doc, next_id)
                    });
                }
                resolved.push(slop_style::FilterOp::SvgFilter {
                    id: std::sync::Arc::from(id),
                    xml: std::sync::Arc::from(xml),
                });
            }
            other => resolved.push(other.clone()),
        }
    }
    Some(std::sync::Arc::from(resolved))
}

/// Resolve an HTML/CSS `clip-path: url("#id")` pointing to an SVG `<clipPath>`
/// element in `doc` into a flattened `(even_odd, polygon)` relative to the
/// element's border box.
fn resolve_svg_clip_path(doc: &slop_html::Document, id: &str, clip_ref: [f32; 8], zoom: f32) -> Option<(bool, Vec<[f32; 2]>)> {
    let cp = doc.descendants(slop_html::Document::ROOT).find(|&n| {
        doc.element(n)
            .is_some_and(|el| el.name.eq_ignore_ascii_case("clippath") && el.attr("id") == Some(id))
    })?;
    let cp_el = doc.element(cp)?;
    fn attr_ci<'a>(el: &'a slop_html::ElementData, name: &str) -> Option<&'a str> {
        el.attrs.iter().find(|a| a.name.eq_ignore_ascii_case(name)).map(|a| a.value.as_str())
    }
    fn parse_svg_numbers(raw: &str) -> Vec<f32> {
        let mut out = Vec::new();
        let bytes = raw.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            if bytes[i] == b'+' || bytes[i] == b'-' {
                i += 1;
            }
            let mut has_digit = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                has_digit = true;
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    has_digit = true;
                    i += 1;
                }
            }
            if has_digit && i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                let exp_start = i;
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                let mut exp_digits = false;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    exp_digits = true;
                    i += 1;
                }
                if !exp_digits {
                    i = exp_start;
                }
            }
            if !has_digit {
                i += 1;
                continue;
            }
            if let Ok(v) = raw[start..i].parse::<f32>() {
                out.push(v);
            }
        }
        out
    }
    // 2D affine matrix [a, b, c, d, e, f]: (x, y) -> (a*x + c*y + e, b*x + d*y + f).
    fn mul_affine(m1: [f32; 6], m2: [f32; 6]) -> [f32; 6] {
        [
            m1[0] * m2[0] + m1[2] * m2[1],
            m1[1] * m2[0] + m1[3] * m2[1],
            m1[0] * m2[2] + m1[2] * m2[3],
            m1[1] * m2[2] + m1[3] * m2[3],
            m1[0] * m2[4] + m1[2] * m2[5] + m1[4],
            m1[1] * m2[4] + m1[3] * m2[5] + m1[5],
        ]
    }
    fn parse_svg_transform(raw: &str) -> [f32; 6] {
        let mut m = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut rest = raw;
        while let Some(open) = rest.find('(') {
            let name = rest[..open].trim().trim_start_matches(',').trim().to_ascii_lowercase();
            let after = &rest[open + 1..];
            let Some(close) = after.find(')') else { break };
            let args = parse_svg_numbers(&after[..close]);
            rest = &after[close + 1..];
            let step = match name.as_str() {
                "translate" if !args.is_empty() => [1.0, 0.0, 0.0, 1.0, args[0], args.get(1).copied().unwrap_or(0.0)],
                "scale" if !args.is_empty() => [args[0], 0.0, 0.0, args.get(1).copied().unwrap_or(args[0]), 0.0, 0.0],
                "rotate" if !args.is_empty() => {
                    let rad = args[0].to_radians();
                    let (s, c) = (rad.sin(), rad.cos());
                    let r = [c, s, -s, c, 0.0, 0.0];
                    if args.len() >= 3 {
                        mul_affine(mul_affine([1.0, 0.0, 0.0, 1.0, args[1], args[2]], r), [1.0, 0.0, 0.0, 1.0, -args[1], -args[2]])
                    } else {
                        r
                    }
                }
                "skewx" if !args.is_empty() => [1.0, 0.0, args[0].to_radians().tan(), 1.0, 0.0, 0.0],
                "skewy" if !args.is_empty() => [1.0, args[0].to_radians().tan(), 0.0, 1.0, 0.0, 0.0],
                "matrix" if args.len() >= 6 => [args[0], args[1], args[2], args[3], args[4], args[5]],
                _ => continue,
            };
            m = mul_affine(m, step);
        }
        m
    }
    fn clip_rule_of(el: &slop_html::ElementData) -> Option<bool> {
        if let Some(style) = attr_ci(el, "style") {
            for decl in style.split(';') {
                if let Some((k, v)) = decl.split_once(':')
                    && k.trim().eq_ignore_ascii_case("clip-rule")
                {
                    let val = v.trim();
                    if val.eq_ignore_ascii_case("evenodd") {
                        return Some(true);
                    }
                    if val.eq_ignore_ascii_case("nonzero") {
                        return Some(false);
                    }
                }
            }
        }
        attr_ci(el, "clip-rule").and_then(|v| {
            let t = v.trim();
            if t.eq_ignore_ascii_case("evenodd") {
                Some(true)
            } else if t.eq_ignore_ascii_case("nonzero") {
                Some(false)
            } else {
                None
            }
        })
    }
    fn parse_num_opt(el: &slop_html::ElementData, name: &str) -> Option<f32> {
        attr_ci(el, name).and_then(|v| {
            let t = v.trim();
            if let Some(p) = t.strip_suffix('%') {
                p.trim().parse::<f32>().ok().map(|f| f / 100.0)
            } else {
                t.trim_end_matches("px").trim().parse::<f32>().ok()
            }
        })
    }
    let obb = attr_ci(cp_el, "clipPathUnits").is_some_and(|v| v.trim().eq_ignore_ascii_case("objectBoundingBox"));
    let (ox, oy, sx, sy) = if obb {
        (clip_ref[7], clip_ref[4], clip_ref[2], clip_ref[3])
    } else {
        (clip_ref[7], clip_ref[4], zoom, zoom)
    };
    let root_xf = attr_ci(cp_el, "transform").map_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], parse_svg_transform);
    let root_rule = clip_rule_of(cp_el).unwrap_or(false);
    let mut contours: Vec<(bool, Vec<[f32; 2]>)> = Vec::new();
    #[allow(clippy::too_many_arguments)]
    fn collect(
        doc: &slop_html::Document,
        node: NodeId,
        parent_xf: [f32; 6],
        parent_rule: bool,
        ox: f32,
        oy: f32,
        sx: f32,
        sy: f32,
        depth: usize,
        out: &mut Vec<(bool, Vec<[f32; 2]>)>,
    ) {
        if depth > 8 {
            return;
        }
        let Some(el) = doc.element(node) else { return };
        let xf = attr_ci(el, "transform").map_or(parent_xf, |t| mul_affine(parent_xf, parse_svg_transform(t)));
        let rule = clip_rule_of(el).unwrap_or(parent_rule);
        let map_pt = |x: f32, y: f32| -> [f32; 2] {
            let lx = xf[0] * x + xf[2] * y + xf[4];
            let ly = xf[1] * x + xf[3] * y + xf[5];
            [lx * sx + ox, ly * sy + oy]
        };
        let num = |name: &str, default: f32| parse_num_opt(el, name).unwrap_or(default);
        match el.name.to_ascii_lowercase().as_str() {
            "g" | "clippath" => {
                for &child in doc.children(node) {
                    collect(doc, child, xf, rule, ox, oy, sx, sy, depth + 1, out);
                }
            }
            "use" => {
                let href = attr_ci(el, "href").or_else(|| attr_ci(el, "xlink:href"));
                if let Some(target_id) = href.and_then(|h| h.trim().strip_prefix('#')).filter(|s| !s.is_empty())
                    && let Some(target) = doc.descendants(slop_html::Document::ROOT).find(|&n| {
                        doc.element(n).is_some_and(|e| e.attr("id") == Some(target_id))
                    })
                {
                    let ux = num("x", 0.0);
                    let uy = num("y", 0.0);
                    let use_xf = if ux != 0.0 || uy != 0.0 {
                        mul_affine(xf, [1.0, 0.0, 0.0, 1.0, ux, uy])
                    } else {
                        xf
                    };
                    collect(doc, target, use_xf, rule, ox, oy, sx, sy, depth + 1, out);
                }
            }
            "path" => {
                if let Some(d) = attr_ci(el, "d") {
                    let pts: Vec<[f32; 2]> = slop_style::shape::flatten_svg_path(d, 0.0, 0.0, 1.0, 1.0)
                        .into_iter()
                        .map(|[x, y]| map_pt(x, y))
                        .collect();
                    if pts.len() >= 3 {
                        out.push((rule, pts));
                    }
                }
            }
            "rect" => {
                let x = num("x", 0.0);
                let y = num("y", 0.0);
                let w = num("width", 0.0);
                let h = num("height", 0.0);
                if w > 0.0 && h > 0.0 {
                    let rx_opt = parse_num_opt(el, "rx");
                    let ry_opt = parse_num_opt(el, "ry");
                    let (mut rx, mut ry) = match (rx_opt, ry_opt) {
                        (Some(a), Some(b)) => (a, b),
                        (Some(a), None) => (a, a),
                        (None, Some(b)) => (b, b),
                        (None, None) => (0.0, 0.0),
                    };
                    rx = rx.max(0.0).min(w * 0.5);
                    ry = ry.max(0.0).min(h * 0.5);
                    if rx > 0.0 || ry > 0.0 {
                        let segs = 12usize;
                        let mut pts = Vec::with_capacity((segs + 1) * 4);
                        let corners = [
                            (x + w - rx, y + ry, -std::f32::consts::FRAC_PI_2, 0.0),
                            (x + w - rx, y + h - ry, 0.0, std::f32::consts::FRAC_PI_2),
                            (x + rx, y + h - ry, std::f32::consts::FRAC_PI_2, std::f32::consts::PI),
                            (x + rx, y + ry, std::f32::consts::PI, 3.0 * std::f32::consts::FRAC_PI_2),
                        ];
                        for (cx, cy, a0, a1) in corners {
                            for i in 0..=segs {
                                let a = a0 + (a1 - a0) * (i as f32 / segs as f32);
                                pts.push(map_pt(cx + rx * a.cos(), cy + ry * a.sin()));
                            }
                        }
                        out.push((rule, pts));
                    } else {
                        out.push((rule, vec![map_pt(x, y), map_pt(x + w, y), map_pt(x + w, y + h), map_pt(x, y + h)]));
                    }
                }
            }
            "circle" => {
                let cx = num("cx", 0.0);
                let cy = num("cy", 0.0);
                let r = num("r", 0.0);
                if r > 0.0 {
                    let n = 64usize;
                    let pts = (0..n)
                        .map(|i| {
                            let a = std::f32::consts::TAU * (i as f32) / (n as f32);
                            map_pt(cx + r * a.cos(), cy + r * a.sin())
                        })
                        .collect();
                    out.push((rule, pts));
                }
            }
            "ellipse" => {
                let cx = num("cx", 0.0);
                let cy = num("cy", 0.0);
                let rx = num("rx", 0.0);
                let ry = num("ry", 0.0);
                if rx > 0.0 && ry > 0.0 {
                    let n = 64usize;
                    let pts = (0..n)
                        .map(|i| {
                            let a = std::f32::consts::TAU * (i as f32) / (n as f32);
                            map_pt(cx + rx * a.cos(), cy + ry * a.sin())
                        })
                        .collect();
                    out.push((rule, pts));
                }
            }
            "polygon" | "polyline" => {
                if let Some(raw) = attr_ci(el, "points") {
                    let nums = parse_svg_numbers(raw);
                    let pts: Vec<[f32; 2]> = nums.chunks_exact(2).map(|c| map_pt(c[0], c[1])).collect();
                    if pts.len() >= 3 {
                        out.push((rule, pts));
                    }
                }
            }
            _ => {}
        }
    }
    for &child in doc.children(cp) {
        collect(doc, child, root_xf, root_rule, ox, oy, sx, sy, 0, &mut contours);
    }
    if contours.is_empty() {
        return Some((root_rule, Vec::new()));
    }
    let even_odd = contours.iter().any(|(r, _)| *r);
    let polys: Vec<Vec<[f32; 2]>> = contours.into_iter().map(|(_, pts)| pts).collect();
    Some((even_odd, slop_style::shape::join_contours(polys)))
}

/// Whether a block box has visible content, size, borders, padding, or
/// in-flow descendants with any of those (so it triggers clamping when
/// reached after `line-clamp` has exhausted its budget).
fn block_has_visual_content(b: &BlockBox) -> bool {
    let s = &b.style;
    if s.border_width.iter().any(|&w| w > 0.0)
        || s.padding.iter().any(|p| p.resolve(0.0) > 0.0)
        || !matches!(s.height, Size::Auto)
        || s.min_height.resolve(0.0) > 0.0
        || b.marker.is_some()
    {
        return true;
    }
    match &b.content {
        Content::Inline(items) => !items.is_empty(),
        Content::Blocks(children) => children.iter().any(|c| !c.style.is_out_of_flow() && block_has_visual_content(c)),
    }
}

/// Resolve `shape-outside` + `shape-margin` into a `FloatShape` in page
/// coordinates (CSS Shapes 1 §3, §4, §6).
#[allow(clippy::too_many_arguments)]
fn resolve_float_shape(
    s: &ComputedStyle,
    clip_shape: &slop_style::ClipShape,
    clip_box: slop_style::ClipBox,
    mx: f32,
    my: f32,
    bw: f32,
    bh: f32,
    margins: [f32; 4],
    cw: f32,
) -> FloatShape {
    use slop_style::{ClipBox, ClipShape};
    let sm = s.shape_margin.resolve(cw).max(0.0);
    let [mt, mr, mb, ml] = margins;
    let [bt, br, bb, bl] = s.border_width;
    let [pt, pr, pb, pl] = std::array::from_fn(|i| s.padding[i].resolve(cw).max(0.0));
    let (rx, ry, rw, rh) = match clip_box {
        ClipBox::Margin => (mx, my, (bw + ml + mr).max(0.0), (bh + mt + mb).max(0.0)),
        ClipBox::Border | ClipBox::Stroke | ClipBox::View => (mx + ml, my + mt, bw.max(0.0), bh.max(0.0)),
        ClipBox::Padding => (mx + ml + bl, my + mt + bt, (bw - bl - br).max(0.0), (bh - bt - bb).max(0.0)),
        ClipBox::Content | ClipBox::Fill => (
            mx + ml + bl + pl,
            my + mt + bt + pt,
            (bw - bl - br - pl - pr).max(0.0),
            (bh - bt - bb - pt - pb).max(0.0),
        ),
        ClipBox::HalfBorder => (
            mx + ml + bl * 0.5,
            my + mt + bt * 0.5,
            (bw - (bl + br) * 0.5).max(0.0),
            (bh - (bt + bb) * 0.5).max(0.0),
        ),
    };
    let shrink_radii = |w: f32, h: f32, mut rx_a: [f32; 4], mut ry_a: [f32; 4]| -> ([f32; 4], [f32; 4]) {
        let f = [
            if rx_a[0] + rx_a[1] > 0.0 { w / (rx_a[0] + rx_a[1]) } else { 1.0 },
            if ry_a[1] + ry_a[2] > 0.0 { h / (ry_a[1] + ry_a[2]) } else { 1.0 },
            if rx_a[2] + rx_a[3] > 0.0 { w / (rx_a[2] + rx_a[3]) } else { 1.0 },
            if ry_a[3] + ry_a[0] > 0.0 { h / (ry_a[3] + ry_a[0]) } else { 1.0 },
        ]
        .into_iter()
        .filter(|v| v.is_finite())
        .fold(1.0f32, f32::min);
        for k in 0..4 {
            rx_a[k] *= f;
            ry_a[k] *= f;
        }
        (rx_a, ry_a)
    };
    match clip_shape {
        ClipShape::Box => {
            if (rw <= 0.0 || rh <= 0.0) && sm <= 0.0 {
                return FloatShape::Empty;
            }
            let (bw_f, bh_f) = (bw.max(0.0), bh.max(0.0));
            let brx = std::array::from_fn(|k| s.border_radius[k].resolve(bw_f).max(0.0));
            let bry = std::array::from_fn(|k| s.border_radius[k].resolve(bh_f).max(0.0));
            let (brx, bry) = shrink_radii(bw_f, bh_f, brx, bry);
            let bh_e = [bl, br, br, bl];
            let bv_e = [bt, bt, bb, bb];
            let ph_e = [pl, pr, pr, pl];
            let pv_e = [pt, pt, pb, pb];
            let mh_e = [ml, mr, mr, ml];
            let mv_e = [mt, mt, mb, mb];
            let margin_rad = |r: f32, m: f32| -> f32 {
                if m <= 0.0 || r >= m {
                    (r + m).max(0.0)
                } else {
                    let ratio = r / m;
                    r + m * (1.0 + (ratio - 1.0).powi(3))
                }
            };
            let (crx, cry) = match clip_box {
                ClipBox::Border | ClipBox::Stroke | ClipBox::View => (brx, bry),
                ClipBox::Padding => (
                    std::array::from_fn(|k| (brx[k] - bh_e[k]).max(0.0)),
                    std::array::from_fn(|k| (bry[k] - bv_e[k]).max(0.0)),
                ),
                ClipBox::Content | ClipBox::Fill => (
                    std::array::from_fn(|k| (brx[k] - bh_e[k] - ph_e[k]).max(0.0)),
                    std::array::from_fn(|k| (bry[k] - bv_e[k] - pv_e[k]).max(0.0)),
                ),
                ClipBox::HalfBorder => (
                    std::array::from_fn(|k| (brx[k] - bh_e[k] * 0.5).max(0.0)),
                    std::array::from_fn(|k| (bry[k] - bv_e[k] * 0.5).max(0.0)),
                ),
                ClipBox::Margin => (
                    std::array::from_fn(|k| margin_rad(brx[k], mh_e[k])),
                    std::array::from_fn(|k| margin_rad(bry[k], mv_e[k])),
                ),
            };
            let (crx, cry) = shrink_radii(rw, rh, crx, cry);
            FloatShape::RoundRect {
                x0: rx - sm,
                y0: ry - sm,
                x1: rx + rw + sm,
                y1: ry + rh + sm,
                radii: std::array::from_fn(|k| (crx[k] + sm, cry[k] + sm)),
            }
        }
        ClipShape::Inset { edges, radii, radii_y } => {
            let (mut t, mut r_e, mut b_e, mut l) = (
                edges[0].resolve(rh),
                edges[1].resolve(rw),
                edges[2].resolve(rh),
                edges[3].resolve(rw),
            );
            if l + r_e > rw && l + r_e > 0.0 {
                let scale = rw / (l + r_e);
                l *= scale;
                r_e *= scale;
            }
            if t + b_e > rh && t + b_e > 0.0 {
                let scale = rh / (t + b_e);
                t *= scale;
                b_e *= scale;
            }
            let (ix0, iy0, ix1, iy1) = (rx + l, ry + t, rx + rw - r_e, ry + rh - b_e);
            let (iw, ih) = ((ix1 - ix0).max(0.0), (iy1 - iy0).max(0.0));
            if (iw <= 0.0 || ih <= 0.0) && sm <= 0.0 {
                return FloatShape::Empty;
            }
            let ry_src = radii_y.as_ref().unwrap_or(radii);
            let irx = std::array::from_fn(|k| radii[k].resolve(iw).max(0.0));
            let iry = std::array::from_fn(|k| ry_src[k].resolve(ih).max(0.0));
            let (irx, iry) = shrink_radii(iw, ih, irx, iry);
            FloatShape::RoundRect {
                x0: ix0 - sm,
                y0: iy0 - sm,
                x1: ix1 + sm,
                y1: iy1 + sm,
                radii: std::array::from_fn(|k| (irx[k] + sm, iry[k] + sm)),
            }
        }
        ClipShape::Circle { .. } => {
            let Some(([ecx, ecy], [er, _])) = clip_shape.ellipse_in([rx, ry, rw, rh]) else {
                return FloatShape::Empty;
            };
            if er <= 0.0 && sm <= 0.0 {
                FloatShape::Empty
            } else {
                FloatShape::Circle { cx: ecx, cy: ecy, r: er + sm }
            }
        }
        ClipShape::Ellipse { .. } => {
            let Some(([ecx, ecy], [erx, ery])) = clip_shape.ellipse_in([rx, ry, rw, rh]) else {
                return FloatShape::Empty;
            };
            if (erx <= 0.0 || ery <= 0.0) && sm <= 0.0 {
                FloatShape::Empty
            } else if (erx - ery).abs() < 1e-4 {
                FloatShape::Circle { cx: ecx, cy: ecy, r: erx + sm }
            } else {
                FloatShape::Ellipse { cx: ecx, cy: ecy, rx: erx, ry: ery, margin: sm }
            }
        }
        ClipShape::Polygon { .. } | ClipShape::Shape(_) | ClipShape::Path { .. } => {
            let (_, raw_pts) = clip_shape.outline([rx, ry, rw, rh]);
            let pts: Vec<(f32, f32)> = raw_pts.into_iter().map(|[px, py]| (px, py)).collect();
            if pts.is_empty() || (pts.len() < 3 && sm <= 0.0) {
                FloatShape::Empty
            } else {
                FloatShape::Polygon { pts, margin: sm }
            }
        }
        ClipShape::Url(_) => FloatShape::Empty,
    }
}

/// Whether a `break-before`/`break-after` code forces a column break
/// (`column` = 5, `always` = 7, `all` = 12; CSS Break 3 §3.1).
pub(crate) fn is_forced_col_break(v: u8) -> bool {
    matches!(v, 5 | 7 | 12)
}

/// Whether a `break-before`/`break-after`/`break-inside` code avoids a column
/// break (`avoid` = 1, `avoid-column` = 2; CSS Break 3 §3.1).
pub(crate) fn is_avoid_col_break(v: u8) -> bool {
    matches!(v, 1 | 2)
}

/// Combine two break values at a shared break point: forced beats avoid beats
/// auto (CSS Break 3 §3.1).
pub(crate) fn combine_break_values(a: u8, b: u8) -> u8 {
    if is_forced_col_break(a) {
        a
    } else if is_forced_col_break(b) {
        b
    } else if is_avoid_col_break(a) {
        a
    } else if is_avoid_col_break(b) {
        b
    } else {
        0
    }
}

/// Effective `break-before` of a block, propagating from its first in-flow
/// child block container (or table's first row / row's cells) per CSS Break 3 §3.1–3.2.
pub(crate) fn effective_break_before(b: &BlockBox) -> u8 {
    let mut v = b.style.break_before;
    match &b.kind {
        Kind::Block | Kind::Cell { .. } => {
            if let Content::Blocks(children) = &b.content {
                if let Some(first) = children.iter().find(|c| c.in_flow()) {
                    v = combine_break_values(v, effective_break_before(first));
                }
            }
        }
        Kind::Row { group } => {
            if let Some(g) = group {
                v = combine_break_values(v, g.break_before);
            }
            if let Content::Blocks(cells) = &b.content {
                for cell in cells {
                    v = combine_break_values(v, effective_break_before(cell));
                }
            }
        }
        Kind::Table { .. } => {
            if let Content::Blocks(rows) = &b.content {
                if let Some(first_row) = rows.first() {
                    v = combine_break_values(v, effective_break_before(first_row));
                }
            }
        }
        _ => {}
    }
    v
}

/// Effective `break-after` of a block, propagating from its last in-flow
/// child block container (or table's last row / row's cells) per CSS Break 3 §3.1–3.2.
pub(crate) fn effective_break_after(b: &BlockBox) -> u8 {
    let mut v = b.style.break_after;
    match &b.kind {
        Kind::Block | Kind::Cell { .. } => {
            if let Content::Blocks(children) = &b.content {
                if let Some(last) = children.iter().rev().find(|c| c.in_flow()) {
                    v = combine_break_values(v, effective_break_after(last));
                }
            }
        }
        Kind::Row { group } => {
            if let Some(g) = group {
                v = combine_break_values(v, g.break_after);
            }
            if let Content::Blocks(cells) = &b.content {
                for cell in cells {
                    v = combine_break_values(v, effective_break_after(cell));
                }
            }
        }
        Kind::Table { .. } => {
            if let Content::Blocks(rows) = &b.content {
                if let Some(last_row) = rows.last() {
                    v = combine_break_values(v, effective_break_after(last_row));
                }
            }
        }
        _ => {}
    }
    v
}

/// Whether a block box is monolithic (CSS Break 3 §4.1): replaced elements,
/// scroll containers (`overflow: hidden | scroll | auto`, NOT `overflow: clip`),
/// `contain: size | layout`, or inline-level atomic containers
/// (`inline-block` / `inline-flex` / `inline-grid` / `inline-table`).
pub(crate) fn is_monolithic_block(b: &BlockBox) -> bool {
    let s = &b.style;
    if s.overflow_scroll_container {
        return true;
    }
    if s.contain_size == 2 || s.contain_layout {
        return true;
    }
    if matches!(
        s.display,
        slop_style::Display::InlineBlock
            | slop_style::Display::InlineFlex
            | slop_style::Display::InlineGrid
            | slop_style::Display::InlineTable
            | slop_style::Display::InlineFlowRootListItem
    ) {
        return true;
    }
    if let Content::Inline(items) = &b.content {
        if items.len() == 1 && matches!(items[0], Item::Replaced(_)) {
            return true;
        }
    }
    false
}

/// CSS Rhythmic Sizing 1 §3.1: round outer block-size to a positive multiple of `step`.
fn round_block_step(outer: f32, step: f32, round: slop_style::BlockStepRound) -> f32 {
    if step <= 0.0 {
        return outer;
    }
    match round {
        slop_style::BlockStepRound::Up => {
            if outer <= 1e-4 {
                step
            } else {
                ((outer - 1e-4) / step).ceil().max(1.0) * step
            }
        }
        slop_style::BlockStepRound::Down => ((outer + 1e-4) / step).floor().max(1.0) * step,
        slop_style::BlockStepRound::Nearest => (outer / step).round().max(1.0) * step,
    }
}

/// CSS Rhythmic Sizing 1 §3.3: distribute block-step extra space between block-start and block-end.
fn split_block_step_delta(
    delta: f32,
    align: slop_style::BlockStepAlign,
    insert: slop_style::BlockStepInsert,
    mt_auto: bool,
    mb_auto: bool,
) -> (f32, f32) {
    match align {
        slop_style::BlockStepAlign::Auto => {
            if insert == slop_style::BlockStepInsert::MarginBox {
                match (mt_auto, mb_auto) {
                    (true, false) => (delta, 0.0),
                    (false, true) => (0.0, delta),
                    _ => (delta * 0.5, delta * 0.5),
                }
            } else {
                (delta * 0.5, delta * 0.5)
            }
        }
        slop_style::BlockStepAlign::Center => (delta * 0.5, delta * 0.5),
        slop_style::BlockStepAlign::Start => (0.0, delta),
        slop_style::BlockStepAlign::End => (delta, 0.0),
    }
}

trait BlockSlice<'b> {
    fn len(&self) -> usize;
    fn get_ref(&self, i: usize) -> &'b BlockBox;
}

impl<'b> BlockSlice<'b> for &'b [BlockBox] {
    #[inline]
    fn len(&self) -> usize {
        <[BlockBox]>::len(self)
    }
    #[inline]
    fn get_ref(&self, i: usize) -> &'b BlockBox {
        &self[i]
    }
}

impl<'b> BlockSlice<'b> for &[&'b BlockBox] {
    #[inline]
    fn len(&self) -> usize {
        <[&'b BlockBox]>::len(self)
    }
    #[inline]
    fn get_ref(&self, i: usize) -> &'b BlockBox {
        self[i]
    }
}

enum MulticolPiece<'b> {
    ColBlock(&'b BlockBox),
    Spanner { b: &'b BlockBox, extra_mt: f32, extra_mb: f32 },
}
