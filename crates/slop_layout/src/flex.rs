//! CSS Flexible Box Layout (level 1), simplified: single- and multi-line rows
//! and columns in either direction, `order`, grow/shrink, auto margins,
//! `justify-content`, `align-items`/`align-self` including baseline,
//! `align-content`, `wrap-reverse` and gaps.

use crate::block::{BlockResult, Place};
use crate::boxes::{BlockBox, Content, Item, Kind};
use crate::{Engine, Mark, margin};
use slop_style::{Align, ComputedStyle, ContentAlign, Justify, JustifyRef, Size};

/// Leading offset and extra spacing between `n` things sharing `free` space.
/// The true style of a flex item: for a replaced element wrapped by
/// `place_replaced`, the wrapper cleared width/height/padding/border/min/max
/// so they are not painted twice, while `r.style` retains the real values.
/// For an orthogonal replaced-element wrapper created by `orient`, `outer`
/// already carries the sizing properties in the parent's coordinates.
fn item_style(item: &BlockBox) -> (&ComputedStyle, bool) {
    if item.node.is_none() {
        if let Content::Inline(inner) = &item.content {
            if let [Item::Replaced(r)] = inner.as_slice() {
                return (&r.style, true);
            }
        }
        if item.style.orthogonal != 0 {
            if let Content::Blocks(children) = &item.content {
                if let [inner] = children.as_slice() {
                    if inner.node.is_none() {
                        if let Content::Inline(items) = &inner.content {
                            if let [Item::Replaced(_)] = items.as_slice() {
                                return (&item.style, true);
                            }
                        }
                    }
                }
            }
        }
    }
    (&item.style, false)
}

/// The aspect ratio (width / height in the flex container's coordinates) of a
/// replaced element that is a flex item.
fn replaced_ratio(item: &BlockBox) -> Option<f32> {
    if item.style.orthogonal != 0 {
        if let Content::Blocks(children) = &item.content {
            if let [inner] = children.as_slice() {
                if let Content::Inline(items) = &inner.content {
                    if let [Item::Replaced(r)] = items.as_slice() {
                        if !r.fill && !r.fill_v {
                            return None;
                        }
                        let (parent, own) = crate::orient::modes(item.style.orthogonal);
                        let turned = (parent == crate::orient::HORIZONTAL) != (own == crate::orient::HORIZONTAL);
                        let natural = r.intrinsic.or_else(|| match r.attr {
                            (Some(w), Some(h)) => Some((w, h)),
                            (Some(w), None) if r.default.1 > 0.0 => Some((w, r.default.1)),
                            (None, Some(h)) if r.default.0 > 0.0 => Some((r.default.0, h)),
                            _ => None,
                        });
                        let q = r
                            .style
                            .aspect_ratio
                            .or(natural.filter(|n| n.1 > 0.0).map(|n| n.0 / n.1))
                            .or(r.ratio_only)
                            .filter(|q| *q > 0.0 && q.is_finite())?;
                        return Some(if turned { 1.0 / q } else { q });
                    }
                }
            }
        }
    }
    let Content::Inline(inner) = &item.content else { return None };
    let [Item::Replaced(r)] = inner.as_slice() else { return None };
    if !r.fill && !r.fill_v {
        return None;
    }
    let natural = r.intrinsic.or_else(|| match r.attr {
        (Some(w), Some(h)) => Some((w, h)),
        (Some(w), None) if r.default.1 > 0.0 => Some((w, r.default.1)),
        (None, Some(h)) if r.default.0 > 0.0 => Some((r.default.0, h)),
        _ => None,
    });
    r.style
        .aspect_ratio
        .or(natural.filter(|n| n.1 > 0.0).map(|n| n.0 / n.1))
        .or(r.ratio_only)
        .filter(|q| *q > 0.0 && q.is_finite())
}

pub(crate) fn distribute(justify: Justify, free: f32, n: usize) -> (f32, f32) {
    if free <= 0.0 || n == 0 {
        return (0.0, 0.0);
    }
    match justify {
        Justify::Start => (0.0, 0.0),
        Justify::End => (free, 0.0),
        Justify::Center => (free / 2.0, 0.0),
        Justify::SpaceBetween if n > 1 => (0.0, free / (n - 1) as f32),
        Justify::SpaceBetween => (0.0, 0.0),
        Justify::SpaceAround => (free / n as f32 / 2.0, free / n as f32),
        Justify::SpaceEvenly => (free / (n + 1) as f32, free / (n + 1) as f32),
    }
}

/// `justify-content` of a flex container as seen from the main-start edge
/// (CSS Align 3, 4.1): `start`/`end` follow the writing mode, which
/// `*-reverse` turns away from main-start, and `left`/`right` the page;
/// in a column they act as `start` (CSS Align 3, 5.1).
fn main_justify(s: &ComputedStyle) -> Justify {
    let flip = |j: Justify| match j {
        Justify::Start => Justify::End,
        Justify::End => Justify::Start,
        j => j,
    };
    // Is main-start on the left (rows) or the writing mode's start?
    let main_start_is_start = !s.flex_reverse;
    let logical = |j: Justify| if main_start_is_start { j } else { flip(j) };
    let vertical = s.writing_mode != crate::orient::HORIZONTAL;
    match s.justify_content_ref {
        JustifyRef::Flex => s.justify_content,
        JustifyRef::Logical => logical(s.justify_content),
        // A vertical writing mode's columns run across the page, where
        // left and right are the block axis's ends: left is its start
        // in the `-lr` modes.
        side if s.flex_column && vertical => {
            let block_start_left = matches!(s.writing_mode, crate::orient::VERTICAL_LR | crate::orient::SIDEWAYS_LR);
            logical(if (side == JustifyRef::Left) == block_start_left { Justify::Start } else { Justify::End })
        }
        // In a horizontal column they act as `start`.
        JustifyRef::Left | JustifyRef::Right if s.flex_column => logical(Justify::Start),
        // Rows go by line-left, which is the physical left or (in a
        // vertical writing mode) the top: ltr text starts there.
        side => {
            let main_start_left = s.flex_reverse == s.direction.is_rtl();
            let want_left = side == JustifyRef::Left;
            if want_left == main_start_left { Justify::Start } else { Justify::End }
        }
    }
}

/// Whether `st` has a relative vertical percentage offset (`top`/`bottom`).
fn has_rel_percent_v(st: &ComputedStyle) -> bool {
    st.position == slop_style::Position::Relative
        && (matches!(&st.top, Size::Len(l) if l.has_percentage())
            || matches!(&st.bottom, Size::Len(l) if l.has_percentage()))
}

/// Whether `st` directly resolves any vertical size or offset against its
/// containing block's definite height (`p.ch` / `p.quirks_ch`).
fn style_depends_on_ch(st: &ComputedStyle) -> bool {
    matches!(&st.height, Size::Len(l) if l.has_percentage() || l.calc_size_basis() == Some(slop_style::values::CalcSizeBasis::Stretch))
        || matches!(&st.max_height, Size::Len(l) if l.has_percentage() || l.calc_size_basis() == Some(slop_style::values::CalcSizeBasis::Stretch))
        || st.min_height.has_percentage()
        || st.min_height.calc_size_basis() == Some(slop_style::values::CalcSizeBasis::Stretch)
        || st.height_intrinsic == 5
        || st.min_height_intrinsic == 5
        || st.max_height_intrinsic == 5
        || has_rel_percent_v(st)
        || st.orthogonal != 0
        || st.has_motion_path()
}

/// Whether any in-flow descendant of `box_` can actually observe `box_`'s
/// definite height (`p.ch` / `p.quirks_ch` / stretched flex or grid sizing).
///
/// Per CSS 2.1 §10.5 (and `block.rs`), a real DOM `Kind::Block` element with
/// `height: auto` does NOT forward `pct_h` to its children in standards mode,
/// so recursing blindly through `height: auto` blocks causes false-positive
/// full-page rewinds on deeply nested flex layouts (e.g. YouTube watch page).
/// Recursion continues only where definite height actually propagates:
/// anonymous `Kind::Block` wrappers (`block.rs` inline replaced forwarding),
/// quirks-mode `Kind::Block` chains (WHATWG Quirks Mode §3.2), stretched or
/// flexed items of a `Kind::Flex` container, and items of a `Kind::Grid`.
fn has_percent_height_descendant(box_: &BlockBox, quirks: bool) -> bool {
    if matches!(box_.kind, Kind::Flex) && box_.style.row_gap.has_percentage() {
        return true;
    }
    match &box_.content {
        Content::Blocks(children) => children.iter().any(|k| {
            if k.style.is_out_of_flow() {
                return false;
            }
            let (ks, _) = item_style(k);
            if style_depends_on_ch(ks) || (!std::ptr::eq(ks, &*k.style) && style_depends_on_ch(&k.style)) {
                return true;
            }
            if matches!(box_.kind, Kind::Flex)
                && box_.style.flex_column
                && (matches!(&ks.flex_basis, Size::Len(l) if l.has_percentage() || l.calc_size_basis() == Some(slop_style::values::CalcSizeBasis::Stretch))
                    || ks.flex_basis_intrinsic == 5)
            {
                return true;
            }
            if !ks.height.is_auto() || !k.style.height.is_auto() {
                return false;
            }
            let propagates = (k.node.is_none() && matches!(k.kind, Kind::Block))
                || (quirks && matches!(k.kind, Kind::Block))
                || match box_.kind {
                    Kind::Flex if !box_.style.flex_column => {
                        cross_align(&box_.style, ks) == Align::Stretch
                            && !ks.margin[0].is_auto()
                            && !ks.margin[2].is_auto()
                    }
                    Kind::Flex => ks.flex_grow > 0.0 || ks.flex_shrink > 0.0,
                    Kind::Grid => true,
                    _ => false,
                };
            propagates && has_percent_height_descendant(k, quirks)
        }),
        Content::Inline(items) => items.iter().any(|i| match i {
            Item::Replaced(r) => style_depends_on_ch(&r.style),
            Item::Open(_, st, _) | Item::Text { style: st, .. } => has_rel_percent_v(st),
            Item::Box(b) | Item::Float(b) => {
                style_depends_on_ch(&b.style)
                    || (quirks
                        && matches!(b.kind, Kind::Block)
                        && b.style.height.is_auto()
                        && has_percent_height_descendant(b, quirks))
            }
            _ => false,
        }),
    }
}

/// Whether `box_` has an out-of-flow absolutely-positioned descendant whose
/// vertical geometry depends on `box_`'s containing-block height.
fn has_dependent_abspos(box_: &BlockBox) -> bool {
    let Content::Blocks(children) = &box_.content else { return false };
    children.iter().any(|k| {
        let ks = &k.style;
        if ks.position == slop_style::Position::Absolute {
            return !ks.bottom.is_auto()
                || ks.align_self.is_some()
                || [&ks.height, &ks.max_height, &ks.top, &ks.bottom].iter().any(|v| matches!(v, Size::Len(l) if l.has_percentage()))
                || ks.min_height.has_percentage()
                || ks.height_intrinsic == 5
                || ks.min_height_intrinsic == 5
                || ks.max_height_intrinsic == 5;
        }
        if ks.is_positioned() || ks.has_transform() || ks.perspective.is_some() || ks.will_change_abspos_cb {
            // Establishes its own containing block for its abspos descendants.
            return false;
        }
        has_dependent_abspos(k)
    })
}

/// Whether a `Kind::Flex` item stretched taller (`h > cur_h`) in a `flex_row`
/// actually needs a full relayout rather than an in-place `set_height`.
/// Returns `true` conservatively whenever stretching could move or resize any
/// child, paint decoration, or containing-block-dependent layer.
fn flex_needs_stretch_relayout(item: &BlockBox, h: f32, cur_h: f32) -> bool {
    if h <= cur_h {
        return true;
    }
    let st = &item.style;
    if st.writing_mode != 0
        || st.flex_wrap
        || st.flex_wrap_reverse
        || st.flex_reverse
        || st.gaps.is_some()
        || !matches!(st.column_rule_style, "none" | "hidden")
        || st.row_gap.has_percentage()
        || st.has_transform()
        || st.perspective.is_some()
        || st.will_change_abspos_cb
        || st.outline.is_some()
        || st.backdrop_blur > 0.01
        || st.backdrop_filter.is_some()
        || st.filter.is_some()
        || st.filter_blur > 0.01
        || st.filter_shadow.is_some()
        || st.border_image.is_some()
        || st.clip_shape.is_some()
        || st.clip_rect.is_some()
        || !st.mask.is_empty()
        || st.border_radius.iter().any(slop_style::Length::has_percentage)
        || st.border_radius_v.iter().any(slop_style::Length::has_percentage)
    {
        return true;
    }
    let Content::Blocks(children) = &item.content else {
        return true;
    };
    if st.flex_column {
        if main_justify(st) != Justify::Start {
            return true;
        }
        for c in children {
            if c.style.is_out_of_flow() {
                continue;
            }
            let (cs, _) = item_style(c);
            if cs.flex_grow > 0.0
                || cs.margin[0].is_auto()
                || cs.margin[2].is_auto()
                || matches!(&cs.flex_basis, Size::Len(l) if l.has_percentage())
                || cs.flex_basis_intrinsic == 5
                || cs.collapsed
                || c.style.orthogonal != 0
                || cs.height_intrinsic == 5
                || cs.min_height_intrinsic == 5
                || cs.max_height_intrinsic == 5
            {
                return true;
            }
        }
        false
    } else {
        for c in children {
            if c.style.is_out_of_flow() {
                continue;
            }
            let (cs, _) = item_style(c);
            if cs.margin[0].is_auto() || cs.margin[2].is_auto() || cs.collapsed || c.style.orthogonal != 0 {
                return true;
            }
            let ca = cross_align(st, cs);
            let invariant = matches!(ca, Align::Start | Align::SelfStart) || (ca == Align::Stretch && !cs.height.is_auto());
            if !invariant {
                return true;
            }
        }
        false
    }
}

/// Double-precision counterpart of `distribute_flex` so repeated spacing steps
/// don't drift by 1 ULP across many items or lines.
fn distribute_flex_f64(justify: Justify, free: f64, n: usize, safe: bool) -> (f64, f64) {
    if n == 0 {
        return (0.0, 0.0);
    }
    if free >= 0.0 {
        return match justify {
            Justify::Start => (0.0, 0.0),
            Justify::End => (free, 0.0),
            Justify::Center => (free / 2.0, 0.0),
            Justify::SpaceBetween if n > 1 => (0.0, free / (n - 1) as f64),
            Justify::SpaceBetween => (0.0, 0.0),
            Justify::SpaceAround => (free / n as f64 / 2.0, free / n as f64),
            Justify::SpaceEvenly => (free / (n + 1) as f64, free / (n + 1) as f64),
        };
    }
    match justify {
        _ if safe => (0.0, 0.0),
        Justify::End => (free, 0.0),
        Justify::Center => (free / 2.0, 0.0),
        _ => (0.0, 0.0),
    }
}

/// Like `distribute`, for the main axis of a flex line, where negative free
/// space overflows as the alignment says (CSS Align 3, 4.3 and 5.1): the
/// distributed values fall back to `flex-start` and `safe center`, which
/// keeps an overflowing line at the start, and so does `safe`.
fn distribute_flex(justify: Justify, free: f32, n: usize, safe: bool) -> (f32, f32) {
    if free >= 0.0 || n == 0 {
        return distribute(justify, free, n);
    }
    match justify {
        _ if safe => (0.0, 0.0),
        Justify::End => (free, 0.0),
        Justify::Center => (free / 2.0, 0.0),
        _ => (0.0, 0.0),
    }
}

/// Partition flex items into lines (CSS Flexbox 1 §9.3 and CSS Flexbox 2 §9.3
/// `flex-wrap: balance` / `flex-line-count`).
///
/// `outers` are the items' outer hypothetical main sizes (`basis.min(max).max(min) + margins`).
/// When `balance` is true, minimizes the sum of squared line-size deviations across
/// `L = max(greedy_lines, min_lines).min(n)` lines, with start-bias tie-breaking
/// (most items on the first line, then second line, etc.).
pub(crate) fn break_flex_lines(
    outers: &[f32],
    avail: f32,
    gap: f32,
    wrap: bool,
    balance: bool,
    min_lines: u32,
) -> Vec<std::ops::Range<usize>> {
    let n = outers.len();
    if n == 0 {
        return Vec::new();
    }
    if !wrap {
        return vec![0..n];
    }
    if !balance {
        let mut lines = Vec::new();
        let (mut start, mut used) = (0usize, 0.0f32);
        for (i, &outer) in outers.iter().enumerate() {
            let g = if i > start { gap } else { 0.0 };
            if i > start && used + g + outer > avail + 0.01 {
                lines.push(start..i);
                start = i;
                used = outer;
            } else {
                used += g + outer;
            }
        }
        lines.push(start..n);
        return lines;
    }

    // CSS Flexbox 2 §9.3: floor outer hypothetical main size of each item at zero
    // for line-breaking under `flex-wrap: balance`.
    let sizes: Vec<f64> = outers.iter().map(|&x| (x.max(0.0)) as f64).collect();
    let gap_f = gap.max(0.0) as f64;
    let avail_f = if avail.is_finite() { (avail as f64) + 0.01 } else { f64::INFINITY };

    // Greedy pass to find the minimum feasible line count.
    let mut greedy = Vec::new();
    let (mut start, mut used) = (0usize, 0.0f64);
    for (i, &sz) in sizes.iter().enumerate() {
        let g = if i > start { gap_f } else { 0.0 };
        if i > start && (used + g + sz > avail_f || used > avail_f) {
            greedy.push(start..i);
            start = i;
            used = sz;
        } else {
            used += g + sz;
        }
    }
    greedy.push(start..n);

    let target_lines = greedy.len().max((min_lines as usize).max(1)).min(n);
    if target_lines <= 1 {
        return vec![0..n];
    }
    if target_lines == n {
        return (0..n).map(|i| i..i + 1).collect();
    }
    // Guard against quadratic blow-up on pathological item counts.
    if n.saturating_mul(target_lines) > 500_000 {
        return greedy;
    }

    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0.0f64);
    for &sz in &sizes {
        prefix.push(prefix.last().unwrap() + sz);
    }
    let line_size = |i: usize, j: usize| -> f64 {
        (prefix[j] - prefix[i]) + gap_f * ((j - i - 1) as f64)
    };
    let avg = (prefix[n] + gap_f * ((n - target_lines) as f64)) / (target_lines as f64);

    // Backward DP: `dp[k * (n + 1) + i]` = min squared-error cost to partition `i..n` into `k` lines.
    // Iterating `j` from `i + 1` upward and updating on `cost <= best_cost + eps` gives exact
    // lexicographic start-bias (assigns the most items to the first line, then second, etc.).
    let stride = n + 1;
    let mut dp = vec![f64::INFINITY; (target_lines + 1) * stride];
    let mut next = vec![0usize; (target_lines + 1) * stride];

    // Base case: k = 1 line covering `i..n`.
    for i in 0..n {
        let sz = line_size(i, n);
        if n == i + 1 || sz <= avail_f {
            let d = sz - avg;
            dp[stride + i] = d * d;
            next[stride + i] = n;
        }
    }

    for k in 2..=target_lines {
        let prev_row = (k - 1) * stride;
        let cur_row = k * stride;
        for i in 0..=(n - k) {
            let mut best_cost = f64::INFINITY;
            let mut best_j = i + 1;
            let max_j = n - (k - 1);
            for j in (i + 1)..=max_j {
                let sz = line_size(i, j);
                if j > i + 1 && sz > avail_f {
                    break;
                }
                let rem = dp[prev_row + j];
                if !rem.is_finite() {
                    continue;
                }
                let d = sz - avg;
                let cost = d * d + rem;
                let tol = 1e-6 * best_cost.abs().max(1.0);
                if cost <= best_cost + tol {
                    best_cost = cost;
                    best_j = j;
                }
            }
            dp[cur_row + i] = best_cost;
            next[cur_row + i] = best_j;
        }
    }

    if !dp[target_lines * stride].is_finite() {
        return greedy;
    }
    let mut lines = Vec::with_capacity(target_lines);
    let mut i = 0;
    for k in (1..=target_lines).rev() {
        let j = next[k * stride + i];
        lines.push(i..j);
        i = j;
    }
    lines
}

/// An item's cross-axis alignment with `flex-start`/`flex-end` turned round
/// in a `wrap-reverse` container, whose cross-start is at the bottom.
fn cross_align(s: &ComputedStyle, st: &ComputedStyle) -> Align {
    let (align, flex_rel) = match st.align_self {
        Some(a) => (a, st.align_self_flex),
        None => (s.align_items, s.align_items_flex),
    };
    match align {
        Align::Start if flex_rel && s.flex_wrap_reverse => Align::End,
        Align::End if flex_rel && s.flex_wrap_reverse => Align::Start,
        a => a,
    }
}

/// An item's sizes along the main axis (border-box, without margins).
struct FlexItem {
    basis: f32,
    /// Content-box flex base size, used to weight `flex-shrink` (CSS Flexbox 9.7).
    inner_basis: f32,
    min: f32,
    max: f32,
    margins: f32,
    size: f32,
    grow: f32,
    shrink: f32,
}

/// Resolve flexible lengths (CSS Flexbox 9.7): share the free space of a
/// line out by the grow or shrink factors, freezing items as they hit their
/// minimum or maximum so the others take up the difference.
fn resolve_flexible(items: &mut [FlexItem], avail: f32) {
    let n = items.len();
    let clamp = |f: &FlexItem, v: f32| v.min(f.max).max(f.min);
    let hypothetical: f32 = items.iter().map(|f| clamp(f, f.basis) + f.margins).sum();
    let growing = hypothetical < avail;
    let factor = |f: &FlexItem| if growing { f.grow } else { f.shrink };
    let mut frozen_stack = [false; 16];
    let mut frozen_heap: Vec<bool> = Vec::new();
    let frozen: &mut [bool] = if n <= 16 {
        &mut frozen_stack[..n]
    } else {
        frozen_heap.resize(n, false);
        &mut frozen_heap
    };
    let mut clamped_stack = [0.0f32; 16];
    let mut clamped_heap: Vec<f32> = Vec::new();
    let clamped_to: &mut [f32] = if n <= 16 {
        &mut clamped_stack[..n]
    } else {
        clamped_heap.resize(n, 0.0);
        &mut clamped_heap
    };
    for (i, f) in items.iter_mut().enumerate() {
        let c = clamp(f, f.basis);
        let fz = factor(f) == 0.0 || (growing && f.basis > c) || (!growing && f.basis < c);
        frozen[i] = fz;
        f.size = if fz { c } else { f.basis };
    }
    let free_space = |items: &[FlexItem], frozen: &[bool]| avail - items.iter().zip(frozen).map(|(f, &fz)| if fz { f.size } else { f.basis } + f.margins).sum::<f32>();
    let initial_free = free_space(items, frozen);
    for _ in 0..=n {
        if frozen.iter().all(|&f| f) {
            break;
        }
        let mut free = free_space(items, frozen);
        let inf_grow: usize = if growing {
            items.iter().zip(frozen.iter()).filter(|(f, fz)| !**fz && f.grow.is_infinite()).count()
        } else {
            0
        };
        let inf_shrink: usize = if !growing {
            items.iter().zip(frozen.iter()).filter(|(f, fz)| !**fz && (f.shrink * f.inner_basis).is_infinite()).count()
        } else {
            0
        };
        let factors: f32 = items.iter().zip(frozen.iter()).filter(|(_, fz)| !**fz).map(|(f, _)| factor(f)).sum();
        // Factors summing to less than 1 take only that share of the space.
        if factors < 1.0 && (initial_free * factors).abs() < free.abs() {
            free = initial_free * factors;
        }
        let scaled: f32 = items.iter().zip(frozen.iter()).filter(|(_, fz)| !**fz).map(|(f, _)| f.shrink * f.inner_basis).sum();
        let mut violation = 0.0;
        for (i, f) in items.iter_mut().enumerate() {
            if frozen[i] {
                clamped_to[i] = 0.0;
                continue;
            }
            let target = if growing {
                if inf_grow > 0 {
                    if f.grow.is_infinite() { f.basis + free / inf_grow as f32 } else { f.basis }
                } else if factors > 0.0 {
                    f.basis + free * f.grow / factors
                } else {
                    f.basis
                }
            } else if inf_shrink > 0 {
                if (f.shrink * f.inner_basis).is_infinite() { f.basis + free / inf_shrink as f32 } else { f.basis }
            } else if scaled > 0.0 {
                f.basis + free * f.shrink * f.inner_basis / scaled
            } else {
                f.basis
            };
            let target = target.max(0.0);
            let c = clamp(f, target);
            clamped_to[i] = c - target;
            violation += c - target;
            f.size = c;
        }
        for i in 0..n {
            if frozen[i] {
                continue;
            }
            let v = clamped_to[i];
            if violation.abs() < 0.001 || (violation > 0.0 && v > 0.0) || (violation < 0.0 && v < 0.0) {
                frozen[i] = true;
            }
        }
    }
}

struct Placed<'b> {
    item: &'b BlockBox,
    r: BlockResult,
    start: Mark,
    end: Mark,
    mt: f32,
    mb: f32,
    main_start: f32,
    main_end: f32,
}

impl<'b> Engine<'_, 'b> {
    /// `avail_h` is the height to fill (a definite one, or the minimum);
    /// `wrap_h` the one column lines break against, if any; `definite`
    /// whether `avail_h` is the container's own height (columns may shrink).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_flex(&mut self, all: &'b [BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, avail_h: Option<f32>, wrap_h: Option<f32>, definite: bool) -> (f32, Option<f32>, Option<f32>) {
        let has_order = all.iter().any(|i| i.style.order != 0);
        let saved_order_paint = if has_order && self.flex_order_paint.is_none() {
            Some(std::mem::replace(&mut self.flex_order_paint, Some(1)))
        } else {
            None
        };
        let (h, first_baseline, last_baseline) = self.layout_flex_items(all, s, cx, cy, cw, avail_h, wrap_h, definite);
        if let Some(prev) = saved_order_paint {
            self.flex_order_paint = prev;
        }
        // Absolutely positioned children: their static position is where
        // they would be as the container's only item, aligned by
        // justify-content and align-self (CSS Flexbox 4.1).
        // `order` does NOT apply to abspos children (CSS Flexbox §4.1).
        for item in all.iter().filter(|i| i.style.is_out_of_flow()) {
            let main = match (main_justify(s), s.flex_reverse) {
                (slop_style::Justify::End, false) | (slop_style::Justify::Start | slop_style::Justify::SpaceBetween, true) => 1.0,
                (slop_style::Justify::Center | slop_style::Justify::SpaceAround | slop_style::Justify::SpaceEvenly, _) => 0.5,
                _ => 0.0,
            };
            // `stretch` and `normal` act as flex-start, which wrap-reverse
            // puts at the cross-end side; `baseline` as `start`; `last baseline`
            // as `end` (CSS Align 3 §9.3).
            let rtl = s.direction.is_rtl();
            let child_rtl = item.style.direction.is_rtl();
            let raw_align = cross_align(s, &item.style);
            let pw = s.writing_mode;
            let ow = item.style.writing_mode;
            let same_orient = (pw == crate::orient::HORIZONTAL) == (ow == crate::orient::HORIZONTAL);
            let align = if s.flex_column {
                if same_orient && pw != crate::orient::SIDEWAYS_LR && ow != crate::orient::SIDEWAYS_LR {
                    raw_align.logical(rtl, child_rtl)
                } else {
                    // Resolve `self-start`/`self-end` against container's cross (inline) axis
                    // when child has orthogonal or sideways-lr writing mode (CSS Align 3 §4.2).
                    let opp = if same_orient {
                        let p_inv = pw == crate::orient::SIDEWAYS_LR;
                        let o_inv = ow == crate::orient::SIDEWAYS_LR;
                        (rtl != p_inv) != (child_rtl != o_inv)
                    } else if pw == crate::orient::HORIZONTAL {
                        let o_neg_x = matches!(ow, crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL);
                        o_neg_x != rtl
                    } else {
                        let p_inv = pw == crate::orient::SIDEWAYS_LR;
                        rtl != p_inv
                    };
                    match raw_align {
                        Align::SelfStart => if opp { Align::End } else { Align::Start },
                        Align::SelfEnd => if opp { Align::Start } else { Align::End },
                        other => other.logical(rtl, child_rtl),
                    }
                }
            } else {
                // Container's cross axis is its block axis. Determine whether the child's
                // corresponding self-start edge points opposite to the container's block-start
                // (CSS Align 3 §4.2).
                let opp_block = if same_orient {
                    matches!(
                        (pw, ow),
                        (crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL, crate::orient::VERTICAL_LR | crate::orient::SIDEWAYS_LR)
                            | (crate::orient::VERTICAL_LR | crate::orient::SIDEWAYS_LR, crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL)
                    )
                } else if pw == crate::orient::HORIZONTAL {
                    if ow == crate::orient::SIDEWAYS_LR { !child_rtl } else { child_rtl }
                } else if matches!(pw, crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL) {
                    !child_rtl
                } else {
                    child_rtl
                };
                match raw_align {
                    Align::SelfStart => if opp_block { Align::End } else { Align::Start },
                    Align::SelfEnd => if opp_block { Align::Start } else { Align::End },
                    Align::Left => Align::Start,
                    Align::Right => Align::End,
                    other => other,
                }
            };
            let cross = match align {
                Align::End | Align::LastBaseline => 1.0,
                Align::Center => 0.5,
                Align::Stretch if s.flex_wrap_reverse => 1.0,
                _ => 0.0,
            };
            let main_safe = s.justify_content_safe;
            let cross_safe = if item.style.align_self.is_some() { item.style.align_self_safe } else { s.align_items_safe };
            // Rows start on the right in right-to-left text, and so does
            // the cross axis of a column.
            let (fx, fy, x_safe, y_safe) = match (s.flex_column, rtl) {
                (true, false) => (cross, main, cross_safe, main_safe),
                (true, true) => (1.0 - cross, main, cross_safe, main_safe),
                (false, true) => (1.0 - main, cross, main_safe, cross_safe),
                (false, false) => (main, cross, main_safe, cross_safe),
            };
            let safe_fx = x_safe.then_some(if rtl { 1.0 } else { 0.0 });
            let safe_fy = y_safe.then_some(0.0);
            self.defer_aligned(item, cx, cy, [cx, cy, cw, h], fx, fy, safe_fx, safe_fy);
        }
        (h, first_baseline, last_baseline)
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_flex_items(&mut self, all: &'b [BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, avail_h: Option<f32>, wrap_h: Option<f32>, definite: bool) -> (f32, Option<f32>, Option<f32>) {
        let mut items: Vec<&'b BlockBox> = Vec::with_capacity(all.len());
        for item in all {
            if !item.style.is_out_of_flow() {
                items.push(item);
            }
        }
        items.sort_by_key(|i| i.style.order);
        // Reversed rows are mirrored when positioned; reversed columns stack in reverse.
        if s.flex_reverse && s.flex_column {
            items.reverse();
        }
        if s.flex_column && s.flex_wrap {
            let h = wrap_h.unwrap_or(f32::INFINITY);
            return self.flex_column_wrap(&items, s, cx, cy, cw, h, avail_h.filter(|_| !definite), definite && wrap_h.is_some());
        }
        // An auto height stops at the max-height: the items shrink to fit it.
        let max_h = wrap_h.filter(|_| !definite);
        if s.flex_column {
            self.flex_column(&items, s, cx, cy, cw, avail_h, max_h, definite)
        } else {
            self.flex_row(&items, s, cx, cy, cw, avail_h, max_h, definite)
        }
    }

    /// `flex-flow: column wrap` in a box of known height (CSS Flexbox 9.3
    /// to 9.6): items are broken into lines by their hypothetical heights,
    /// flexed within each line, the lines sized to their widest item and
    /// spread by `align-content`, and each line laid out as a column.
    #[allow(clippy::too_many_arguments)]
    fn flex_column_wrap(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, height: f32, min_h: Option<f32>, definite: bool) -> (f32, Option<f32>, Option<f32>) {
        let ch = definite.then_some(height);
        let (row_gap, column_gap) = (s.row_gap.resolve(ch.unwrap_or(0.0)), s.column_gap.resolve(cw));
        // Items come in reversed for column-reverse; lines are filled in
        // order-modified document order and each is stacked upwards.
        let in_order: Vec<&'b BlockBox> = if s.flex_reverse { items.iter().rev().copied().collect() } else { items.to_vec() };
        let items = &in_order[..];
        let begin = self.mark();
        self.measuring += 1;
        let measure_cw = if s.flex_wrap_balance && s.flex_line_count > 1 {
            let lc = s.flex_line_count as f32;
            ((cw - column_gap * (lc - 1.0)) / lc).max(0.0)
        } else {
            cw
        };
        let placed = self.column_pass(items, s, cx, cy, measure_cw, ch, None, None, definite, None);
        let mut flex = self.column_flex_items(&placed, s, measure_cw, ch);
        // The hypothetical cross size: the item's width, shrunk to fit.
        let widths: Vec<f32> = items
            .iter()
            .map(|&item| {
                let (st, _) = item_style(item);
                margin(&st.margin[3], measure_cw) + margin(&st.margin[1], measure_cw) + self.fit_width(item, measure_cw)
            })
            .collect();
        self.measuring -= 1;
        self.rewind(begin);

        // Break into lines.
        let outers: Vec<f32> = flex.iter().map(|f| f.basis.min(f.max).max(f.min) + f.margins).collect();
        let lines = break_flex_lines(&outers, height, row_gap, true, s.flex_wrap_balance, s.flex_line_count);
        // Finalized container main size: `height` when definite, otherwise the
        // tallest line's hypothetical height clamped by `max-height` and `min-height`.
        let used_h = if definite {
            height
        } else {
            let max_line = lines
                .iter()
                .map(|r| {
                    let gaps = row_gap * r.len().saturating_sub(1) as f32;
                    flex[r.clone()].iter().map(|f| f.basis.min(f.max).max(f.min) + f.margins).sum::<f32>() + gaps
                })
                .fold(0.0f32, f32::max);
            max_line.min(height).max(min_h.unwrap_or(0.0))
        };
        for range in &lines {
            let gaps = row_gap * range.len().saturating_sub(1) as f32;
            resolve_flexible(&mut flex[range.clone()], used_h - gaps);
        }

        // Line widths, then align-content across the container.
        let mut line_w: Vec<f32> = lines.iter().map(|r| widths[r.clone()].iter().copied().fold(0.0, f32::max)).collect();
        let free = cw - line_w.iter().sum::<f32>() - column_gap * lines.len().saturating_sub(1) as f32;
        let (mut lead, mut spacing) = (0.0, 0.0);
        if s.align_content == ContentAlign::Stretch {
            if free > 0.0 && !lines.is_empty() {
                let n = lines.len();
                let mut distributed = 0.0f64;
                let free_f64 = free as f64;
                for (idx, w) in line_w.iter_mut().enumerate() {
                    let old_w = *w;
                    let target = if idx + 1 == n { free_f64 } else { free_f64 * (idx + 1) as f64 / n as f64 };
                    let new_w = (old_w as f64 + (target - distributed).max(0.0)) as f32;
                    distributed += (new_w as f64 - old_w as f64).max(0.0);
                    *w = new_w;
                }
            } else if free < 0.0 && s.flex_wrap_reverse && !s.align_content_safe {
                // Overflow fallback for `stretch` is `flex-start`, which is the
                // end edge under `wrap-reverse` (CSS Align 3 §5.2).
                lead = free;
            }
        } else {
            let justify = match s.align_content {
                ContentAlign::End => Justify::End,
                ContentAlign::Center => Justify::Center,
                ContentAlign::SpaceBetween => Justify::SpaceBetween,
                ContentAlign::SpaceAround => Justify::SpaceAround,
                ContentAlign::SpaceEvenly => Justify::SpaceEvenly,
                _ => Justify::Start,
            };
            // `flex-start`/`flex-end` flip under `wrap-reverse`, whereas
            // logical `start`/`end` (`!s.align_content_flex`) stay on the
            // writing mode's cross-start/cross-end edges. `space-between` falls
            // back to `flex-start` (which flips under `wrap-reverse`).
            let justify = if s.align_content == ContentAlign::SpaceBetween && s.flex_wrap_reverse && (lines.len() <= 1 || free < 0.0) {
                Justify::End
            } else {
                match (justify, s.flex_wrap_reverse && s.align_content_flex) {
                    (Justify::Start, true) => Justify::End,
                    (Justify::End, true) => Justify::Start,
                    (j, _) => j,
                }
            };
            (lead, spacing) = distribute_flex(justify, free, lines.len(), s.align_content_safe);
        }
        // Under `wrap-reverse`, lines stack in reverse visual order along the
        // cross axis (just like `laid.reverse()` in `flex_row`).
        let mut order: Vec<usize> = (0..lines.len()).collect();
        if s.flex_wrap_reverse {
            order.reverse();
        }
        let from_right = s.direction.is_rtl();

        let mut first_baseline = None;
        let mut last_baseline = None;
        let mut x = lead;
        let mut gap_lines: Vec<crate::gaps::FlexLineGeom> = Vec::with_capacity(order.len());
        let record_gaps = self.measuring == 0 && (s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden"));
        for li in order {
            let range = &lines[li];
            let w = line_w[li];
            let line_x = if from_right { cx + cw - x - w } else { cx + x };
            let mut line_items = items[range.clone()].to_vec();
            let mut forced: Vec<Option<f32>> = flex[range.clone()].iter().map(|f| Some(f.size)).collect();
            if s.flex_reverse {
                line_items.reverse();
                forced.reverse();
            }
            let mut placed = self.column_pass(&line_items, s, cx, cy, cw, ch, Some(&forced), Some((line_x, w)), definite, None);
            let gaps = row_gap * placed.len().saturating_sub(1) as f32;
            let total = placed.iter().map(|p| p.mt + p.r.height + p.mb).sum::<f32>() + gaps;
            let lead_y = self.justify_column(&mut placed, s, used_h - total);
            if record_gaps {
                let mut ivs: Vec<(f32, f32)> = placed.iter().map(|p| (p.main_start, p.main_end)).collect();
                ivs.sort_by(|a, b| a.0.total_cmp(&b.0));
                gap_lines.push(crate::gaps::FlexLineGeom { cross_start: line_x, cross_end: line_x + w, items: ivs });
            }
            if first_baseline.is_none() {
                first_baseline = placed.iter().find_map(|p| p.r.first_baseline).map(|b| b + lead_y);
            }
            if let Some(b) = placed.iter().rev().find_map(|p| p.r.last_baseline.or(p.r.first_baseline)) {
                last_baseline = Some(b + lead_y);
            }
            x += w + column_gap + spacing;
        }
        if record_gaps && !gap_lines.is_empty() {
            gap_lines.sort_by(|a, b| a.cross_start.total_cmp(&b.cross_start));
            let rules = crate::gaps::flex_gap_rules(s, false, cy, cy + used_h, s.flex_reverse, from_right, &gap_lines);
            if !rules.is_empty() {
                self.splice_items(begin, rules);
            }
        }
        (used_h, first_baseline, last_baseline)
    }

    /// Flex bases and limits of a column's items, laid out at their
    /// content heights (CSS Flexbox 9.2 and 4.5).
    fn column_flex_items(&mut self, placed: &[Placed<'b>], s: &ComputedStyle, cw: f32, ch: Option<f32>) -> Vec<FlexItem> {
        placed
            .iter()
            .map(|p| {
                let (st, is_rep) = item_style(p.item);
                let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                let to_border = |h: f32| if st.border_box { h.max(vb) } else { h + vb };
                let content = p.r.height;
                let replaced = replaced_ratio(p.item);
                let ratio = replaced.or(st.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite()));
                let w_to_h = |w_border: f32, q: f32| -> f32 {
                    if replaced.is_none() && st.border_box && !st.aspect_auto {
                        (w_border / q).max(vb)
                    } else {
                        (w_border - hb).max(0.0) / q + vb
                    }
                };
                // Definite cross width (explicit width, or stretched single-line width).
                let definite_w = st.width.resolve(cw).map(|w| if st.border_box { w.max(hb) } else { w + hb }).or_else(|| {
                    let align = cross_align(s, st);
                    let stretched = !s.flex_wrap && align == Align::Stretch && st.width.is_auto() && !st.margin[1].is_auto() && !st.margin[3].is_auto();
                    if !stretched {
                        return None;
                    }
                    let mut w = (cw - margin(&st.margin[3], cw) - margin(&st.margin[1], cw)).max(hb);
                    if let Some(mw) = st.max_width.resolve(cw) {
                        let cap = if st.border_box { mw.max(hb) } else { mw + hb };
                        w = w.min(cap);
                    }
                    if !st.min_width_auto {
                        let mn = st.min_width.resolve(cw);
                        let floor = if st.border_box { mn.max(hb) } else { mn + hb };
                        w = w.max(floor);
                    }
                    Some(w)
                });
                // Helper to find the underlying Replaced item (direct or orthogonal wrapper).
                let rep_item = if is_rep {
                    match &p.item.content {
                        Content::Inline(inner) => match inner.as_slice() {
                            [Item::Replaced(r)] => Some(r),
                            _ => None,
                        },
                        Content::Blocks(children) if p.item.style.orthogonal != 0 => match children.as_slice() {
                            [inner] => match &inner.content {
                                Content::Inline(items) => match items.as_slice() {
                                    [Item::Replaced(r)] => Some(r),
                                    _ => None,
                                },
                                _ => None,
                            },
                            _ => None,
                        },
                        _ => None,
                    }
                } else {
                    None
                };
                // Content-derived height for replaced elements when `flex-basis: content`
                // ignores specified `height`.
                let rep_content_h = rep_item.map(|r| {
                    let nat = r.intrinsic.or_else(|| match r.attr {
                        (Some(w), Some(h)) => Some((w, h)),
                        (Some(w), None) if r.default.1 > 0.0 => Some((w, r.default.1)),
                        (None, Some(h)) if r.default.0 > 0.0 => Some((r.default.0, h)),
                        _ => None,
                    });
                    if nat.is_none() && r.ratio_only.is_some() {
                        // Ratio-only replaced element (`<svg viewBox>` without
                        // explicit width/height): stretches to available cross width.
                        let q = ratio.unwrap_or(1.0);
                        let mut wb = definite_w.unwrap_or_else(|| {
                            let mut w = (cw - margin(&st.margin[3], cw) - margin(&st.margin[1], cw)).max(hb);
                            if let Some(mw) = st.max_width.resolve(cw) {
                                let cap = if st.border_box { mw.max(hb) } else { mw + hb };
                                w = w.min(cap);
                            }
                            if !st.min_width_auto {
                                let mn = st.min_width.resolve(cw);
                                let floor = if st.border_box { mn.max(hb) } else { mn + hb };
                                w = w.max(floor);
                            }
                            w
                        });
                        wb = wb.max(hb);
                        return (wb - hb).max(0.0) / q + vb;
                    }
                    let (_, nh) = nat.unwrap_or(r.default);
                    let h = if let Some(wb) = definite_w {
                        if let Some(q) = ratio {
                            (wb - hb).max(0.0) / q
                        } else {
                            nh
                        }
                    } else {
                        nh
                    };
                    h + vb
                });
                // A table's `flex-basis` / `height` sizes the table grid box,
                // while captions sit outside it (CSS Tables 3 §4.4). Include
                // caption outer heights so `block.rs` subtracting `caption_space`
                // leaves the table grid at the specified main size.
                let table_caption_h = if let Kind::Table { captions, .. } = &p.item.kind {
                    if !captions.is_empty() {
                        let tw = definite_w.unwrap_or_else(|| self.fit_width(p.item, cw));
                        let mark = self.mark();
                        self.measuring += 1;
                        let mut cap_h = 0.0f32;
                        for cap in captions {
                            let cmt = margin(&cap.style.margin[0], tw);
                            let cmb = margin(&cap.style.margin[2], tw);
                            let cr = self.layout_block(cap, Place { x: 0.0, y: 0.0, cw: tw, bfc: true, ..Place::default() });
                            cap_h += cmt + cr.height + cmb;
                        }
                        self.measuring -= 1;
                        self.rewind(mark);
                        cap_h
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                // A percentage of an indefinite height behaves as `content`.
                let basis = match &st.flex_basis {
                    Size::Len(l) if !l.has_percentage() => to_border(l.resolve(0.0)) + table_caption_h,
                    Size::Len(l) => ch.map_or(rep_content_h.unwrap_or(p.r.content_height), |h| to_border(l.resolve(h)) + table_caption_h),
                    Size::Auto if st.flex_basis_intrinsic == 5 => {
                        ch.map_or_else(|| rep_content_h.unwrap_or(p.r.content_height), |h| (h - p.mt - p.mb).max(vb))
                    }
                    Size::Auto if st.flex_basis_intrinsic != 0 && p.item.style.orthogonal != 0 => {
                        let (parent_wm, own_wm) = crate::orient::modes(p.item.style.orthogonal);
                        if (parent_wm == crate::orient::HORIZONTAL) != (own_wm == crate::orient::HORIZONTAL) {
                            if let Content::Blocks(children) = &p.item.content {
                                if let Some(inner) = children.first() {
                                    let saved_iow = std::mem::replace(&mut self.ignore_own_width, true);
                                    let (mn, mx) = self.intrinsic(inner);
                                    self.ignore_own_width = saved_iow;
                                    let avail_h = ch.map_or(mx, |h| (h - p.mt - p.mb).max(0.0));
                                    match st.flex_basis_intrinsic {
                                        1 => mx.min(avail_h.max(mn)),
                                        2 => mn,
                                        3 => mx,
                                        _ => p.r.content_height,
                                    }
                                } else {
                                    p.r.content_height
                                }
                            } else {
                                p.r.content_height
                            }
                        } else {
                            rep_content_h.unwrap_or(p.r.content_height)
                        }
                    }
                    Size::Auto if st.flex_basis_content || st.flex_basis_intrinsic != 0 => rep_content_h.unwrap_or(p.r.content_height),
                    Size::Auto => match (&st.height, ratio, definite_w) {
                        (Size::Auto, _, _) if st.height_intrinsic == 5 => ch.map_or(content, |h| (h - p.mt - p.mb).max(vb)),
                        (Size::Len(l), _, _) if !l.has_percentage() || ch.is_some() => to_border(l.resolve(ch.unwrap_or(0.0))),
                        (Size::Auto, Some(q), Some(wb)) => w_to_h(wb, q),
                        (Size::Auto, _, _) if is_rep => rep_content_h.unwrap_or(content),
                        (Size::Auto, None, _) if !is_rep && p.item.style.orthogonal == 0 && (!st.min_height_auto || !st.max_height.is_auto()) => p.r.content_height,
                        _ => content,
                    },
                };
                let mut max = if st.max_height_intrinsic == 5 {
                    ch.map_or(f32::INFINITY, |h| (h - p.mt - p.mb).max(vb))
                } else if matches!(st.max_height_intrinsic, 1..=3) {
                    p.r.content_height
                } else {
                    match &st.max_height {
                        Size::Len(l) if !l.has_percentage() || ch.is_some() => to_border(l.resolve(ch.unwrap_or(0.0))),
                        _ => f32::INFINITY,
                    }
                };
                let min_specified = if st.min_height_intrinsic == 5 {
                    ch.map_or(0.0, |h| (h - p.mt - p.mb).max(vb))
                } else if matches!(st.min_height_intrinsic, 1..=3) {
                    rep_content_h.unwrap_or(p.r.content_height)
                } else if st.min_height.has_percentage() && ch.is_none() {
                    0.0
                } else {
                    to_border(st.min_height.resolve(ch.unwrap_or(0.0)))
                };
                // Transferred min/max-width constraints through aspect ratio (CSS Flexbox 4.5 / Sizing 4).
                let transferred_max_h = ratio.and_then(|q| {
                    st.max_width.resolve(cw).map(|mw| {
                        let wb = if st.border_box { mw.max(hb) } else { mw + hb };
                        w_to_h(wb, q)
                    })
                });
                let transferred_min_h = ratio.and_then(|q| {
                    if !st.min_width_auto {
                        let mn = st.min_width.resolve(cw);
                        if mn > 0.0 {
                            let wb = if st.border_box { mn.max(hb) } else { mn + hb };
                            return Some(w_to_h(wb, q));
                        }
                    }
                    None
                });
                let own_max = max;
                let own_min = if !st.min_height_auto { min_specified } else { 0.0 };
                if is_rep && st.height.is_auto() && st.flex_basis.is_auto() {
                    if let Some(tm) = transferred_max_h {
                        max = max.min(tm.max(own_min));
                    }
                }
                // The automatic minimum size (CSS Flexbox 4.5), unless the
                // item clips its overflow: the content size suggestion (or
                // transferred size suggestion for aspect-ratio items), capped
                // by a definite height and transferred max-width.
                let mut min = if !st.min_height_auto {
                    min_specified
                } else if st.overflow_sc_y {
                    vb
                } else if let Some(r) = rep_item.filter(|_r| matches!(&st.height, Size::Len(l) if l.has_percentage())) {
                    // Compressible form controls resolve percentage main-size parts to 0
                    // for automatic minimum size; vertical button inputs use label length
                    // (CSS Sizing 3 §5.1 / Flexbox §4.5).
                    if r.compressible {
                        if let Size::Len(l) = &st.height {
                            to_border(l.resolve(0.0).max(0.0))
                        } else {
                            vb
                        }
                    } else if let crate::boxes::ReplacedKind::Control { label: Some(lbl), hint: false, check: None, multiline: false, arrow: false, .. } = &r.kind {
                        if p.item.style.orthogonal != 0 {
                            let font = self.font(&r.style);
                            let tw = self.measure(font, lbl, r.style.font_size);
                            tw + vb
                        } else {
                            p.r.content_height.min(content)
                        }
                    } else {
                        let ratio_h = ratio.zip(definite_w).map(|(q, wb)| w_to_h(wb, q));
                        let mut content_suggestion = ratio_h.unwrap_or(p.r.content_height.min(content));
                        if let Some(tm) = transferred_max_h {
                            content_suggestion = content_suggestion.min(tm);
                        }
                        if let Some(tm) = transferred_min_h {
                            content_suggestion = content_suggestion.max(tm);
                        }
                        content_suggestion
                    }
                } else {
                    let ratio_h = ratio.zip(definite_w).map(|(q, wb)| w_to_h(wb, q));
                    let mut content_suggestion = ratio_h.unwrap_or_else(|| rep_content_h.unwrap_or(p.r.content_height.min(content)));
                    if let Some(tm) = transferred_max_h {
                        content_suggestion = content_suggestion.min(tm);
                    }
                    if let Some(tm) = transferred_min_h {
                        content_suggestion = content_suggestion.max(tm);
                    }
                    let specified = match &st.height {
                        Size::Len(l) if !l.has_percentage() || ch.is_some() => Some(to_border(l.resolve(ch.unwrap_or(0.0)))),
                        _ => None,
                    };
                    specified.map_or(content_suggestion, |h| h.min(content_suggestion))
                };
                if is_rep && st.height.is_auto() && st.flex_basis.is_auto() {
                    if let Some(tm) = transferred_min_h {
                        min = min.max(tm.min(own_max));
                    }
                }
                let inner_basis = (basis - vb).max(0.0);
                let min = min.max(0.0);
                let max = max.max(min);
                FlexItem { basis, inner_basis, min, max, margins: p.mt + p.mb, size: basis, grow: st.flex_grow, shrink: st.flex_shrink }
            })
            .collect()
    }

    /// Spread a laid-out column's leftover height (negative when it
    /// overflows): auto margins first, then justify-content. Returns the
    /// lead, how far the first item moved.
    fn justify_column(&mut self, placed: &mut [Placed<'b>], s: &ComputedStyle, free: f32) -> f32 {
        if free.abs() <= 0.5 {
            return 0.0;
        }
        let autos: usize = placed.iter().map(|p| p.item.style.margin[0].is_auto() as usize + p.item.style.margin[2].is_auto() as usize).sum();
        let auto_share = if autos > 0 { free.max(0.0) / autos as f32 } else { 0.0 };
        let (lead, spacing) = if autos == 0 {
            let base_j = main_justify(s);
            let justify = if s.flex_reverse && base_j == Justify::SpaceBetween && (placed.len() <= 1 || free < 0.0) {
                Justify::End
            } else {
                match (base_j, s.flex_reverse) {
                    (Justify::Start, true) => Justify::End,
                    (Justify::End, true) => Justify::Start,
                    (j, _) => j,
                }
            };
            distribute_flex(justify, free, placed.len(), s.justify_content_safe)
        } else {
            (0.0, 0.0)
        };
        let mut shift = lead;
        for p in placed.iter_mut() {
            let st = &p.item.style;
            if st.margin[0].is_auto() {
                shift += auto_share;
            }
            self.translate(p.start, p.end, 0.0, shift);
            p.main_start += shift;
            p.main_end += shift;
            if st.margin[2].is_auto() {
                shift += auto_share;
            }
            shift += spacing;
        }
        lead
    }

    /// Lay a column's items out from the top, at forced heights if given.
    #[allow(clippy::too_many_arguments)]
    /// `line` is the x and width of the flex line in a multi-line column;
    /// otherwise the line is the container's width.
    #[allow(clippy::too_many_arguments)]
    fn column_pass(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, ch: Option<f32>, forced: Option<&[Option<f32>]>, line: Option<(f32, f32)>, has_avail_h: bool, skip: Option<&[bool]>) -> Vec<Placed<'b>> {
        let (lx, lw) = line.unwrap_or((cx, cw));
        let row_gap = s.row_gap.resolve(ch.unwrap_or(0.0));
        let mut placed: Vec<Placed<'b>> = Vec::with_capacity(items.len());
        let mut y = cy;
        let mut prev_item_top: Option<f32> = None;
        let mut prev_item_ba: u8 = 0;
        let trim_bs = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0;
        let trim_be = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) != 0;
        for (i, &item) in items.iter().enumerate() {
            if i > 0 {
                y += row_gap;
            }
            let forced_i = forced.and_then(|f| f[i]);
            let (st, is_rep) = item_style(item);
            let mt = if trim_bs && i == 0 { 0.0 } else { margin(&st.margin[0], cw) };
            let mb = if trim_be && i + 1 == items.len() { 0.0 } else { margin(&st.margin[2], cw) };
            if skip.is_some_and(|sk| sk[i]) {
                let mark = self.mark();
                let item_y0 = y;
                y += mt + mb;
                placed.push(Placed { item, r: BlockResult::default(), start: mark, end: mark, mt, mb, main_start: item_y0, main_end: y });
                continue;
            }
            let (ml, mr) = (margin(&st.margin[3], cw), margin(&st.margin[1], cw));
            let align = cross_align(s, st).logical(s.direction.is_rtl(), st.direction.is_rtl());
            let auto_cross = st.margin[1].is_auto() || st.margin[3].is_auto();
            // Stretched items fill the width; the others shrink to fit (or
            // keep their own width) and are aligned.
            let (x, forced_width) = if st.width_intrinsic != 5 && (align != Align::Stretch || auto_cross || !st.width.is_auto() || st.width_fit) {
                // An image or aspect-ratio item given a height by flexing takes its width from
                // its ratio (CSS Flexbox 9.4, transferred size).
                let replaced = replaced_ratio(item);
                let ratio = replaced.or(st.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite()));
                let transferred = match (forced_i, ratio) {
                    (Some(h), Some(q)) if st.width.is_auto() => {
                        let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                        let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                        let mut w = if replaced.is_none() && st.border_box && !st.aspect_auto {
                            (h * q).max(hb)
                        } else {
                            (h - vb).max(0.0) * q + hb
                        };
                        if let Some(mw) = st.max_width.resolve(cw) {
                            let cap = if st.border_box { mw.max(hb) } else { mw + hb };
                            w = w.min(cap);
                        }
                        if !st.min_width_auto {
                            let mn = st.min_width.resolve(cw);
                            let floor = if st.border_box { mn.max(hb) } else { mn + hb };
                            w = w.max(floor);
                        }
                        Some(w)
                    }
                    _ => None,
                };
                // Ratio-only replaced element (`<svg viewBox>` without explicit
                // width/height): stretches to available cross width (CSS Sizing 3 §5.2).
                let ratio_only_w = if is_rep && st.width.is_auto() && transferred.is_none() {
                    if let Content::Inline(inner) = &item.content {
                        if let [Item::Replaced(r)] = inner.as_slice() {
                            if r.intrinsic.is_none() && r.attr.0.is_none() && r.attr.1.is_none() && r.ratio_only.is_some() {
                                let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                                let mut w = (lw - ml - mr).max(hb);
                                if let Some(mw) = st.max_width.resolve(cw) {
                                    let cap = if st.border_box { mw.max(hb) } else { mw + hb };
                                    w = w.min(cap);
                                }
                                if !st.min_width_auto {
                                    let mn = st.min_width.resolve(cw);
                                    let floor = if st.border_box { mn.max(hb) } else { mn + hb };
                                    w = w.max(floor);
                                }
                                Some(w)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut w = transferred.or(ratio_only_w).unwrap_or_else(|| self.fit_width_in(item, cw, lw));
                if st.max_width_intrinsic == 5 || st.min_width_intrinsic == 5 {
                    let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                    let stretch_w = (lw - ml - mr).max(hb);
                    if st.max_width_intrinsic == 5 {
                        w = w.min(stretch_w);
                        if !st.min_width_auto && st.min_width_intrinsic == 0 {
                            let mn = st.min_width.resolve(cw);
                            w = w.max(if st.border_box { mn.max(hb) } else { mn + hb });
                        }
                    }
                    if st.min_width_intrinsic == 5 {
                        w = w.max(stretch_w);
                    }
                }
                let outer = w + ml + mr;
                let (cx, cw) = (lx, lw);
                // Auto margins and `safe` keep an overflowing item at the
                // start; alignment alone lets it overflow both ways.
                let safe = if st.align_self.is_some() { st.align_self_safe } else { s.align_items_safe };
                let unsafe_free = cw - outer;
                let free = if safe { unsafe_free.max(0.0) } else { unsafe_free };
                let margin_free = unsafe_free.max(0.0);
                // The cross axis of a column runs right to left in rtl.
                // Non-stretched `stretch` falls back to `flex-start`, which is
                // `End` under `wrap-reverse`.
                let eff_align = if align == Align::Stretch && s.flex_wrap_reverse { Align::End } else { align };
                let rtl = s.direction.is_rtl();
                let x = match (st.margin[3].is_auto(), st.margin[1].is_auto(), eff_align) {
                    (true, true, _) => cx + margin_free / 2.0,
                    (true, false, _) => cx + margin_free,
                    (false, true, _) => cx,
                    // Baseline-aligned items start at `cx` and are shifted by
                    // the baseline alignment pass below once all baselines are known.
                    (_, _, Align::Baseline | Align::LastBaseline) => cx,
                    (_, _, Align::Center) => cx + free / 2.0,
                    (_, _, Align::End) if rtl => cx,
                    (_, _, Align::End) => cx + free,
                    _ if rtl => cx + free,
                    _ => cx,
                };
                (x, (st.width.is_auto() || is_rep).then_some(w))
            } else if line.is_some() || matches!(item.kind, Kind::Table { .. }) || is_rep || item.style.orthogonal != 0 {
                // Stretched to the line's width, clamped to min/max-width.
                let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                let mut w = (lw - ml - mr).max(0.0);
                if let Some(mw) = st.max_width.resolve(cw) {
                    let cap = if st.border_box { mw.max(hb) } else { mw + hb };
                    w = w.min(cap);
                }
                if !st.min_width_auto {
                    let mn = st.min_width.resolve(cw);
                    let floor = if st.border_box { mn.max(hb) } else { mn + hb };
                    w = w.max(floor);
                }
                if matches!(item.kind, Kind::Table { .. }) {
                    // CSS Tables 3 §4.4: a table cannot shrink below its content min-content width.
                    let tmin = self.table_content_min_width(item);
                    w = w.max(tmin);
                }
                (lx, Some(w.max(0.0)))
            } else {
                (cx, None)
            };
            // On the initial measurement pass (`forced_i.is_none()`), when `flex-basis`
            // is not `auto`, specified `height` does not determine the item's main
            // size or resolve percentage children (CSS Flexbox §9.8).
            let ignore_height = forced_i.is_none() && (!st.flex_basis.is_auto() || st.flex_basis_content || st.flex_basis_intrinsic != 0);
            // In an indefinite-height column container, a flex item's flexed
            // height is still indefinite for percentage children unless the
            // container's height is definite or the item has a definite own
            // height/flex-basis/min-height (CSS Flexbox §9.8).
            let has_own_min_h = !st.min_height_auto && !st.min_height.has_percentage() && st.min_height.resolve(0.0) > 0.0;
            let has_own_def_h = matches!(&st.height, Size::Len(l) if !l.has_percentage())
                || matches!(&st.flex_basis, Size::Len(l) if !l.has_percentage());
            let indefinite_height = ch.is_none()
                && !has_own_min_h
                && !has_own_def_h
                && (forced_i.is_some()
                    || (!has_avail_h
                        && (st.flex_basis_content
                            || st.flex_basis_intrinsic != 0
                            || matches!(&st.flex_basis, Size::Len(l) if l.has_percentage()))));
            let start = self.mark();
            let item_top = y + mt;
            let r = self.layout_block(item, Place { x, y: item_top, cw, ch, forced_width, forced_height: forced_i, bfc: true, item: true, ignore_height, indefinite_height, ..Place::default() });
            let item_bot = item_top + r.height;
            if self.multicol_collecting && self.measuring == 0 {
                let eff_bb = crate::block::effective_break_before(item);
                let eff_ba = crate::block::effective_break_after(item);
                if crate::block::is_forced_col_break(eff_bb) && i > 0 {
                    self.multicol_forced_breaks.push(y);
                }
                if crate::block::is_avoid_col_break(item.style.break_inside) {
                    self.multicol_avoid.push((item_top, item_bot));
                }
                if crate::block::is_monolithic_block(item) {
                    self.multicol_monolithic.push((item_top, item_bot));
                }
                if (crate::block::is_avoid_col_break(prev_item_ba) || crate::block::is_avoid_col_break(eff_bb))
                    && !crate::block::is_forced_col_break(eff_bb)
                {
                    if let Some(pt) = prev_item_top {
                        self.multicol_avoid.push((pt, item_bot));
                    }
                }
                if crate::block::is_forced_col_break(eff_ba) {
                    self.multicol_forced_breaks.push(item_bot);
                }
                prev_item_top = Some(item_top);
                prev_item_ba = eff_ba;
            }
            let item_y0 = y;
            y += mt + r.height + mb;
            placed.push(Placed { item, r, start, end: self.mark(), mt, mb, main_start: item_y0, main_end: y });
        }
        // Cross-axis baseline alignment for column flex items (CSS Align 3 §9.1 /
        // CSS Flexbox §8.3): partition baseline-aligned items into start (left in
        // LTR) and end (right in LTR) sharing groups based on first/last baseline
        // and whether an orthogonal item's block axis is flipped.
        let rtl = s.direction.is_rtl();
        let mut has_base = false;
        let mut max_ascent: f32 = 0.0;
        let mut max_descent: f32 = 0.0;
        let mut group_info: Vec<Option<(bool, f32, f32)>> = Vec::with_capacity(placed.len());
        for p in &placed {
            let (st, _) = item_style(p.item);
            let auto_cross = st.margin[1].is_auto() || st.margin[3].is_auto();
            let align = cross_align(s, st).logical(rtl, st.direction.is_rtl());
            if auto_cross || !matches!(align, Align::Baseline | Align::LastBaseline) {
                group_info.push(None);
                continue;
            }
            has_base = true;
            let (ml, mr) = (margin(&st.margin[3], cw), margin(&st.margin[1], cw));
            let flipped = p.r.cross_baseline_flipped;
            let is_last = align == Align::LastBaseline;
            let has_cross_base = p.r.cross_first_baseline.is_some();
            // Vertical writing modes without orthogonal children align synthesized
            // baselines from line-over (physical top/left) independent of `rtl`;
            // horizontal-tb columns and orthogonal items also flip with `rtl`.
            // `wrap-reverse` always flips the cross-axis baseline sharing group.
            let in_end_group = if s.writing_mode != 0 && !has_cross_base {
                (is_last != flipped) != s.flex_wrap_reverse
            } else {
                ((is_last != flipped) != rtl) != s.flex_wrap_reverse
            };
            let item_w = p.r.width;
            let own_b = if is_last {
                p.r.cross_last_baseline.or(p.r.cross_first_baseline)
            } else {
                p.r.cross_first_baseline
            }
            .unwrap_or(if s.writing_mode != 0 {
                item_w / 2.0
            } else {
                // CSS Align 3 §9.1: synthesized cross-axis baseline of a horizontal-tb
                // item is its under/line-left border edge (`0.0`).
                0.0
            });
            if in_end_group {
                let descent = mr + (item_w - own_b);
                max_descent = max_descent.max(descent);
            } else {
                let ascent = ml + own_b;
                max_ascent = max_ascent.max(ascent);
            }
            group_info.push(Some((in_end_group, ml, own_b)));
        }
        if has_base {
            for (p, info) in placed.iter().zip(group_info) {
                let Some((in_end_group, ml, own_b)) = info else { continue };
                let target_border_x = if in_end_group {
                    lx + lw - max_descent - own_b
                } else {
                    lx + max_ascent - own_b
                };
                let current_border_x = lx + ml;
                let dx = target_border_x - current_border_x;
                if dx.abs() > 0.01 {
                    self.translate(p.start, p.end, dx, 0.0);
                }
            }
        }
        placed
    }

    #[allow(clippy::too_many_arguments)]
    fn flex_column(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, avail_h: Option<f32>, max_h: Option<f32>, definite: bool) -> (f32, Option<f32>, Option<f32>) {
        // Percentage gaps resolve against the height, or zero if it is indefinite.
        let ch = avail_h.filter(|_| definite);
        let row_gap = s.row_gap.resolve(ch.unwrap_or(0.0));
        let gaps = row_gap * items.len().saturating_sub(1) as f32;
        // In a definite-height column flex container, items with a definite
        // `flex-basis` and non-content `min-height`/`max-height` (e.g.
        // `flex: 1; min-height: 0` or `flex: 1; overflow-y: auto` SPA shells)
        // never consult their content height during flexible sizing — skip
        // laying them out on pass 1 so large subtrees are only laid out once.
        let skip_pass1: Option<Vec<bool>> = if ch.is_some() {
            let mut flags: Vec<bool> = Vec::new();
            for (i, &item) in items.iter().enumerate() {
                let (st, is_rep) = item_style(item);
                let skippable = !is_rep
                    && item.style.orthogonal == 0
                    && !matches!(item.kind, Kind::Table { .. })
                    && st.aspect_ratio.is_none()
                    && replaced_ratio(item).is_none()
                    && matches!(&st.flex_basis, Size::Len(_))
                    && (!st.min_height_auto || st.overflow_sc_y)
                    && st.min_height_intrinsic == 0
                    && !matches!(st.max_height_intrinsic, 1..=3);
                if skippable {
                    if flags.is_empty() {
                        flags.resize(items.len(), false);
                    }
                    flags[i] = true;
                }
            }
            (!flags.is_empty()).then_some(flags)
        } else {
            None
        };
        let begin = self.mark();
        if skip_pass1.is_some() {
            self.measuring += 1;
        }
        let mut placed = self.column_pass(items, s, cx, cy, cw, ch, None, None, avail_h.is_some(), skip_pass1.as_deref());
        if skip_pass1.is_some() {
            self.measuring -= 1;
        }

        // Fast path: auto-height column with no max-height where every item has
        // auto flex-basis and no height clamping — flexible resolution is a no-op.
        if avail_h.is_none()
            && max_h.is_none()
            && placed.iter().all(|p| {
                let (st, _) = item_style(p.item);
                st.flex_basis.is_auto()
                    && !st.flex_basis_content
                    && st.flex_basis_intrinsic == 0
                    && st.max_height.is_auto()
                    && st.max_height_intrinsic == 0
                    && st.aspect_ratio.is_none()
                    && replaced_ratio(p.item).is_none()
                    && (st.min_height_auto || (st.min_height_intrinsic == 0 && (st.min_height.has_percentage() || st.min_height.resolve(0.0) <= 0.0)))
            })
        {
            let total = placed.iter().map(|p| p.mt + p.r.height + p.mb).sum::<f32>() + gaps;
            let first_baseline = placed.iter().find_map(|p| p.r.first_baseline);
            let last_baseline = placed.iter().rev().find_map(|p| p.r.last_baseline.or(p.r.first_baseline));
            return (total, first_baseline, last_baseline);
        }

        // Main sizes (CSS Flexbox 9.2-9.7): flex bases from `flex-basis` or
        // the content, clamped by min/max heights, then grown or shrunk to
        // fill the container.
        let mut flex = self.column_flex_items(&placed, s, cw, ch);
        let hypothetical: f32 = flex.iter().map(|f| f.basis.min(f.max).max(f.min) + f.margins).sum::<f32>() + gaps;
        let container = match avail_h {
            Some(h) if definite => h,
            // The content height, within max-height and then min-height.
            Some(h) => max_h.map_or(hypothetical, |m| hypothetical.min(m)).max(h),
            None => max_h.map_or(hypothetical, |m| hypothetical.min(m)),
        };
        resolve_flexible(&mut flex, container - gaps);
        let definite_post_flex = |p: &Placed<'b>| {
            let (st, _) = item_style(p.item);
            ch.is_some()
                || (!st.min_height_auto && !st.min_height.has_percentage() && st.min_height.resolve(0.0) > 0.0)
                || matches!(&st.flex_basis, Size::Len(l) if !l.has_percentage())
        };
        let needs_relayout = |p: &Placed<'b>, f: &FlexItem| {
            let (st, is_rep) = item_style(p.item);
            if !is_rep && st.flex_basis_content && st.flex_grow == 0.0 && st.flex_shrink == 0.0 && !definite_post_flex(p) {
                return false;
            }
            (p.r.height - f.size).abs() > 0.5
                || (f.size > 0.0 && definite_post_flex(p) && has_percent_height_descendant(p.item, self.quirks))
        };
        if skip_pass1.is_some() || placed.iter().zip(&flex).any(|(p, f)| needs_relayout(p, f)) {
            let forced: Vec<Option<f32>> = placed
                .iter()
                .zip(&flex)
                .enumerate()
                .map(|(i, (p, f))| {
                    (skip_pass1.as_deref().is_some_and(|sk| sk[i]) || needs_relayout(p, f)).then_some(f.size)
                })
                .collect();
            if skip_pass1.is_some() || forced.iter().any(Option::is_some) {
                self.rewind(begin);
                placed = self.column_pass(items, s, cx, cy, cw, ch, Some(&forced), None, avail_h.is_some(), None);
            }
        }

        let total = placed.iter().map(|p| p.mt + p.r.height + p.mb).sum::<f32>() + gaps;
        let first_baseline = placed.iter().find_map(|p| p.r.first_baseline);
        let last_baseline = placed.iter().rev().find_map(|p| p.r.last_baseline.or(p.r.first_baseline));
        // A definite height may also be overflowed, which justify-content
        // shares out too.
        let free_opt = avail_h.map(|_| container - total).filter(|f| *f > 0.5 || (definite && *f < -0.5));
        let (final_h, lead) = if let Some(free) = free_opt {
            self.flex_content_h = Some(total);
            let lead = self.justify_column(&mut placed, s, free);
            (total + free.max(0.0), lead)
        } else {
            (total, 0.0)
        };
        if self.measuring == 0 && (s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden")) {
            let mut ivs: Vec<(f32, f32)> = placed.iter().map(|p| (p.main_start, p.main_end)).collect();
            ivs.sort_by(|a, b| a.0.total_cmp(&b.0));
            let gap_lines = vec![crate::gaps::FlexLineGeom { cross_start: cx, cross_end: cx + cw, items: ivs }];
            let rules = crate::gaps::flex_gap_rules(s, false, cy, cy + final_h, s.flex_reverse, false, &gap_lines);
            if !rules.is_empty() {
                self.splice_items(begin, rules);
            }
        }
        (final_h, first_baseline.map(|b| b + lead), last_baseline.map(|b| b + lead))
    }

    #[allow(clippy::too_many_arguments)]
    fn flex_row(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, avail_h: Option<f32>, max_h: Option<f32>, definite: bool) -> (f32, Option<f32>, Option<f32>) {
        let col_gap = s.column_gap.resolve(cw);
        // A percentage row gap is of the height, zero when that is indefinite.
        let row_gap = s.row_gap.resolve(avail_h.filter(|_| definite).unwrap_or(0.0));

        let mut flex: Vec<FlexItem> = Vec::with_capacity(items.len());
        let def_ch = avail_h.filter(|_| definite);
        for &item in items {
            let (st, is_rep) = item_style(item);
            let mh = margin(&st.margin[1], cw) + margin(&st.margin[3], cw);
            let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
            let to_border = |w: f32| if st.border_box { w.max(hb) } else { w + hb };
            let mv = margin(&st.margin[0], cw) + margin(&st.margin[2], cw);
            let item_stretched = cross_align(s, st) == Align::Stretch && st.height.is_auto() && !st.margin[0].is_auto() && !st.margin[2].is_auto();
            let stretched_item_h = def_ch.filter(|_| !s.flex_wrap && item_stretched).map(|h| {
                let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                let mut th = (h - mv).max(vb);
                if let Size::Len(mh_sz) = &st.max_height {
                    if !mh_sz.has_percentage() || definite {
                        let m = mh_sz.resolve(avail_h.unwrap_or(0.0));
                        let cap = if st.border_box { m.max(vb) } else { m + vb };
                        th = th.min(cap);
                    }
                }
                if !st.min_height_auto && (!st.min_height.has_percentage() || definite) {
                    let m = st.min_height.resolve(avail_h.unwrap_or(0.0));
                    let floor = if st.border_box { m.max(vb) } else { m + vb };
                    th = th.max(floor);
                }
                th
            });
            let basis_known = matches!(&st.flex_basis, Size::Len(_))
                || (!st.flex_basis_content && st.flex_basis_intrinsic == 0 && st.width.resolve(cw).is_some());
            let min_known = !matches!(item.kind, Kind::Table { .. })
                && st.min_width_intrinsic == 0
                && (!st.min_width_auto || st.overflow_sc_x);
            let max_known = st.max_width_intrinsic == 0;
            let (mut imin, mut imax) = if basis_known && min_known && max_known {
                (0.0, 0.0)
            } else {
                let outer_ich = std::mem::replace(&mut self.inline_ch, def_ch);
                let outer_afh = std::mem::replace(&mut self.abs_forced_h, stretched_item_h);
                let res = self.intrinsic(item);
                self.abs_forced_h = outer_afh;
                self.inline_ch = outer_ich;
                res
            };
            // `intrinsic()` resolves percentage padding against 0; when the item
            // has `width: auto` (including `display: grid` / `display: flex` items),
            // add the resolved percentage padding delta so the used flex base size
            // includes percentage padding (CSS Flexbox 1 §9.2 step 3E).
            if !(basis_known && min_known && max_known) && !is_rep && item.style.orthogonal == 0 && st.width.is_auto() {
                let hb0 = st.padding[1].resolve(0.0) + st.padding[3].resolve(0.0) + st.border_width[1] + st.border_width[3];
                let pct_pad = (hb - hb0).max(0.0);
                if pct_pad > 0.0 {
                    imin += pct_pad;
                    imax += pct_pad;
                }
            }
            let resolve_kw = |kw: u8, mn_w: f32, mx_w: f32| match kw {
                1 => mx_w.min((cw - mh).max(mn_w)),
                2 => mn_w,
                3 => mx_w,
                5 => (cw - mh).max(hb),
                _ => mx_w,
            };
            // Content-only intrinsic sizes (ignoring item's own width/min/max) for
            // `flex-basis: content | min-content | max-content | fit-content`.
            let content_intr = |eng: &mut Self| -> (f32, f32) {
                if is_rep {
                    if let Content::Inline(inner) = &item.content {
                        if let [Item::Replaced(r)] = inner.as_slice() {
                            let nat = r.intrinsic.or(match r.attr {
                                (Some(w), Some(h)) => Some((w, h)),
                                _ => None,
                            });
                            let (nw, nh) = nat.unwrap_or(r.default);
                            let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                            let w = match &st.height {
                                Size::Len(l) if !l.has_percentage() || def_ch.is_some() => {
                                    let h = l.resolve(def_ch.unwrap_or(0.0));
                                    let inner_h = if st.border_box { (h - vb).max(0.0) } else { h };
                                    if let Some(q) = replaced_ratio(item) {
                                        inner_h * q
                                    } else {
                                        nw
                                    }
                                }
                                _ if r.intrinsic.is_none() && r.attr.0.is_none() && r.attr.1.is_none() && r.ratio_only.is_some() => {
                                    // Ratio-only replaced element (e.g. `<svg viewBox>` without
                                    // explicit width/height): stretches to available space (CSS Sizing 3 §5.2).
                                    let q = r.ratio_only.unwrap();
                                    let avail_w = (cw - mh - hb).max(0.0);
                                    if let Some(ch) = def_ch {
                                        let mv = margin(&st.margin[0], cw) + margin(&st.margin[2], cw);
                                        let avail_h = (ch - mv - vb).max(0.0);
                                        avail_w.min(avail_h * q)
                                    } else {
                                        avail_w
                                    }
                                }
                                _ if stretched_item_h.is_some() && replaced_ratio(item).is_some() => {
                                    let q = replaced_ratio(item).unwrap();
                                    let mut th = stretched_item_h.unwrap();
                                    if let Size::Len(mh_sz) = &st.max_height {
                                        if !mh_sz.has_percentage() || definite {
                                            let m = mh_sz.resolve(avail_h.unwrap_or(0.0));
                                            let cap = if st.border_box { m.max(vb) } else { m + vb };
                                            th = th.min(cap);
                                        }
                                    }
                                    if !st.min_height_auto && (!st.min_height.has_percentage() || definite) {
                                        let m = st.min_height.resolve(avail_h.unwrap_or(0.0));
                                        let floor = if st.border_box { m.max(vb) } else { m + vb };
                                        th = th.max(floor);
                                    }
                                    (th - vb).max(0.0) * q
                                }
                                _ => {
                                    let _ = nh;
                                    nw
                                }
                            };
                            return (w + hb, w + hb);
                        }
                    }
                }
                if matches!(item.kind, Kind::Block) && item.style.orthogonal == 0 {
                    let outer_ich = std::mem::replace(&mut eng.inline_ch, def_ch);
                    let outer_afh = std::mem::replace(&mut eng.abs_forced_h, stretched_item_h);
                    let (a, z) = match &item.content {
                        Content::Inline(inner) => eng.inline_intrinsic(inner),
                        Content::Blocks(children) => {
                            let mut a = 0.0f32;
                            let mut z = 0.0f32;
                            let mut floats = 0.0f32;
                            for c in children.iter().filter(|c| !c.style.is_out_of_flow()) {
                                let (ca, cz) = eng.intrinsic(c);
                                a = a.max(ca);
                                if c.is_float() {
                                    floats += cz;
                                } else {
                                    z = z.max(cz);
                                }
                            }
                            (a, z + floats)
                        }
                    };
                    eng.abs_forced_h = outer_afh;
                    eng.inline_ch = outer_ich;
                    (a + hb, z + hb)
                } else if item.style.orthogonal != 0 || matches!(item.kind, Kind::Flex | Kind::Grid) {
                    let outer_ich = std::mem::replace(&mut eng.inline_ch, def_ch);
                    let outer_afh = std::mem::replace(&mut eng.abs_forced_h, stretched_item_h);
                    let saved_iow = std::mem::replace(&mut eng.ignore_own_width, true);
                    let (mn, mx) = eng.intrinsic(item);
                    eng.ignore_own_width = saved_iow;
                    eng.abs_forced_h = outer_afh;
                    eng.inline_ch = outer_ich;
                    (mn - mh, mx - mh)
                } else {
                    (imin - mh, imax - mh)
                }
            };
            // Tables with a 100%-width cell alongside auto columns report a
            // huge preferred width (1e6); sizing into available space clamps it
            // to `fit-content(cw)` rather than overflowing with `flex-shrink: 0`.
            let fit_imax = |v: f32| if v >= 1e5 { (cw - mh).max(imin - mh) } else { v };
            let basis = match &st.flex_basis {
                Size::Len(l) => to_border(l.resolve(cw)),
                // `content` or intrinsic sizing keyword on `flex-basis`.
                Size::Auto if st.flex_basis_intrinsic != 0 => {
                    let (cmn, cmx) = content_intr(self);
                    resolve_kw(st.flex_basis_intrinsic, cmn, fit_imax(cmx))
                }
                Size::Auto if st.flex_basis_content => {
                    if is_rep || !st.width.is_auto() || !st.max_width.is_auto() || (!st.min_width_auto && st.min_width.resolve(cw) > 0.0) {
                        fit_imax(content_intr(self).1)
                    } else {
                        fit_imax(imax - mh)
                    }
                }
                Size::Auto => match st.width.resolve(cw) {
                    Some(w) => to_border(w),
                    None if st.width_intrinsic != 0 => {
                        let (cmn, cmx) = content_intr(self);
                        resolve_kw(st.width_intrinsic, cmn, fit_imax(cmx))
                    }
                    // A fixed height and an aspect ratio give the width.
                    None => crate::block::ratio_width(st, cw).map(|w| {
                        // CSS Sizing 4 §5.2: automatic content-based minimum size floors
                        // ratio-derived width of non-replaced non-scroll-container boxes.
                        if !is_rep && st.min_width_auto && !st.overflow_sc_x && item.style.orthogonal == 0 {
                            w.max(imin - mh)
                        } else {
                            w
                        }
                    }).or_else(|| {
                        // So does the definite cross size of a stretched
                        // item with an aspect ratio in a single line (CSS
                        // Flexbox 9.2 step 3B), or an explicit `height: stretch`.
                        let stretched = st.height_intrinsic == 5
                            || (st.align_self.unwrap_or(s.align_items) == Align::Stretch && st.height.is_auto() && !st.margin[0].is_auto() && !st.margin[2].is_auto());
                        let line_h = avail_h.filter(|_| definite && (!s.flex_wrap || st.height_intrinsic == 5) && stretched)?;
                        let replaced = replaced_ratio(item);
                        let q = replaced.or(st.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite()))?;
                        let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                        let mv = margin(&st.margin[0], cw) + margin(&st.margin[2], cw);
                        let mut target_h = (line_h - mv).max(0.0);
                        if let Size::Len(mh_sz) = &st.max_height {
                            if !mh_sz.has_percentage() || definite {
                                let m = mh_sz.resolve(avail_h.unwrap_or(0.0));
                                let cap = if st.border_box { m.max(vb) } else { m + vb };
                                target_h = target_h.min(cap);
                            }
                        }
                        if !st.min_height_auto && (!st.min_height.has_percentage() || definite) {
                            let m = st.min_height.resolve(avail_h.unwrap_or(0.0));
                            let floor = if st.border_box { m.max(vb) } else { m + vb };
                            target_h = target_h.max(floor);
                        }
                        // `aspect-ratio` on a border-box box sizes the border box.
                        if replaced.is_none() && st.border_box && !st.aspect_auto {
                            return Some((target_h * q).max(hb));
                        }
                        Some((target_h - vb).max(0.0) * q + hb)
                    }).unwrap_or_else(|| {
                        // CSS Flexbox 9.2: the flex base size ignores the item's own
                        // min-width and max-width (which clamp the hypothetical size instead).
                        if (is_rep && item.style.orthogonal == 0) || (matches!(item.kind, Kind::Block) && item.style.orthogonal == 0 && (!st.max_width.is_auto() || (!st.min_width_auto && st.min_width.resolve(cw) > 0.0))) {
                            fit_imax(content_intr(self).1)
                        } else {
                            fit_imax(imax - mh)
                        }
                    }),
                },
            };
            let max = if st.max_width_intrinsic != 0 {
                let (cmn, cmx) = content_intr(self);
                resolve_kw(st.max_width_intrinsic, cmn, cmx)
            } else {
                st.max_width.resolve(cw).map(to_border).unwrap_or(f32::INFINITY)
            };
            let min_specified = if st.min_width_intrinsic != 0 {
                let (cmn, cmx) = content_intr(self);
                resolve_kw(st.min_width_intrinsic, cmn, cmx)
            } else {
                to_border(st.min_width.resolve(cw))
            };
            let table_min = if matches!(item.kind, Kind::Table { .. }) {
                Some(self.table_content_min_width(item))
            } else {
                None
            };
            let min = if let Some(tmin) = table_min {
                min_specified.max(tmin)
            } else if !st.min_width_auto {
                min_specified
            } else if st.overflow_sc_x {
                hb
            } else {
                // Automatic minimum size: the content's min-content width (or
                // transferred size suggestion for aspect-ratio items), capped by
                // a definite width (CSS Flexbox 4.5).
                let ratio = replaced_ratio(item).or(st.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite()));
                let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
                let h_to_w = |h: f32, q: f32| -> f32 {
                    if !is_rep && st.border_box && !st.aspect_auto {
                        (h.max(vb) * q).max(hb)
                    } else {
                        let inner_h = if st.border_box { (h - vb).max(0.0) } else { h };
                        inner_h * q + hb
                    }
                };
                let transferred = ratio.and_then(|q| {
                    let mv = margin(&st.margin[0], cw) + margin(&st.margin[2], cw);
                    let stretched = cross_align(s, st) == Align::Stretch && st.height.is_auto() && !st.margin[0].is_auto() && !st.margin[2].is_auto();
                    let stretched_h = avail_h.filter(|_| definite && !s.flex_wrap && stretched).map(|lh| {
                        let th = (lh - mv).max(vb);
                        if st.border_box { th } else { (th - vb).max(0.0) }
                    });
                    let h = match &st.height {
                        Size::Auto if st.height_intrinsic == 5 => def_ch.map(|lh| {
                            let th = (lh - mv).max(vb);
                            if st.border_box { th } else { (th - vb).max(0.0) }
                        }),
                        Size::Len(l) if !l.has_percentage() || def_ch.is_some() => Some(l.resolve(def_ch.unwrap_or(0.0))),
                        _ => stretched_h,
                    };
                    let mut tw = h.map(|hv| h_to_w(hv, q));
                    if st.max_height_intrinsic == 5 {
                        if let Some(lh) = def_ch {
                            let th = (lh - mv).max(vb);
                            let cap = h_to_w(if st.border_box { th } else { (th - vb).max(0.0) }, q);
                            tw = Some(tw.map_or(cap, |v| v.min(cap)));
                        }
                    } else if let Size::Len(l) = &st.max_height {
                        if !l.has_percentage() || def_ch.is_some() {
                            let cap = h_to_w(l.resolve(def_ch.unwrap_or(0.0)), q);
                            tw = Some(tw.map_or(cap, |v| v.min(cap)));
                        }
                    }
                    if st.min_height_intrinsic == 5 {
                        if let Some(lh) = def_ch {
                            let th = (lh - mv).max(vb);
                            let floor = h_to_w(if st.border_box { th } else { (th - vb).max(0.0) }, q);
                            tw = Some(tw.map_or(floor, |v| v.max(floor)));
                        }
                    } else if !st.min_height_auto && st.min_height_intrinsic == 0 && (!st.min_height.has_percentage() || def_ch.is_some()) {
                        let m = st.min_height.resolve(def_ch.unwrap_or(0.0));
                        if m > 0.0 {
                            let floor = h_to_w(m, q);
                            tw = Some(tw.map_or(floor, |v| v.max(floor)));
                        }
                    }
                    tw
                });
                let content_min = match transferred {
                    Some(tw) => tw.min(imin - mh),
                    None => match st.width.resolve(cw) {
                        Some(_) if matches!(item.kind, crate::boxes::Kind::Block | crate::boxes::Kind::Flex | crate::boxes::Kind::Grid) && !is_rep => content_intr(self).0,
                        Some(_) if is_rep && replaced_ratio(item).is_some() => {
                            let compressible = matches!(&item.content, Content::Inline(inner) if matches!(inner.as_slice(), [Item::Replaced(r)] if r.compressible));
                            if compressible { imin - mh } else { content_intr(self).0 }
                        }
                        _ => imin - mh,
                    },
                };
                // CSS Flexbox §4.5: automatic minimum size is capped by specified
                // `width` (if definite) and `max-width` (if definite).
                let auto_min = match st.width.resolve(cw) {
                    Some(w) => content_min.min(to_border(w)),
                    None => content_min,
                };
                auto_min.min(max)
            };
            // CSS Tables 3 §4.4: a table's content min-content width overrides `max-width`.
            let max = if let Some(tmin) = table_min {
                max.max(tmin)
            } else {
                max
            };
            // For replaced elements with an aspect ratio, min-height and max-height
            // transfer through the ratio to min/max-width (CSS Sizing 4 §5.2).
            let (min, max) = if is_rep {
                match replaced_ratio(item) {
                    Some(q) => {
                        let (rep_hb, rep_vb, rep_bb) = if item.style.orthogonal != 0 {
                            let (pw, ow) = crate::orient::modes(item.style.orthogonal);
                            let turned = (pw == crate::orient::HORIZONTAL) != (ow == crate::orient::HORIZONTAL);
                            let inner_rs = match &item.content {
                                Content::Blocks(ch) => ch.first().and_then(|c| match &c.content {
                                    Content::Inline(items) => match items.as_slice() {
                                        [Item::Replaced(r)] => Some(&r.style),
                                        _ => None,
                                    },
                                    _ => None,
                                }),
                                _ => None,
                            };
                            if let Some(rs) = inner_rs {
                                let ihb = rs.padding[1].resolve(cw) + rs.padding[3].resolve(cw) + rs.border_width[1] + rs.border_width[3];
                                let ivb = rs.padding[0].resolve(cw) + rs.padding[2].resolve(cw) + rs.border_width[0] + rs.border_width[2];
                                if turned { (ivb, ihb, true) } else { (ihb, ivb, true) }
                            } else {
                                (hb, st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2], st.border_box)
                            }
                        } else {
                            (hb, st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2], st.border_box)
                        };
                        let h_to_w = |h: f32| -> f32 {
                            let content_h = if rep_bb { (h - rep_vb).max(0.0) } else { h };
                            content_h * q + rep_hb
                        };
                        let min_h = if st.min_height_auto || (st.min_height.has_percentage() && def_ch.is_none()) {
                            None
                        } else {
                            Some(st.min_height.resolve(def_ch.unwrap_or(0.0)))
                        };
                        let max_h = match &st.max_height {
                            Size::Len(l) if !l.has_percentage() || def_ch.is_some() => Some(l.resolve(def_ch.unwrap_or(0.0))),
                            _ => None,
                        };
                        let own_min = if !st.min_width_auto { min_specified } else { 0.0 };
                        let (new_min, new_max) = if st.width.is_auto() && st.flex_basis.is_auto() {
                            let nm = min_h.map_or(min, |mh_v| if mh_v > 0.0 { min.max(h_to_w(mh_v).min(max)) } else { min });
                            let nx = max_h.map_or(max, |m| max.min(h_to_w(m).max(own_min)));
                            (nm, nx)
                        } else {
                            (min, max)
                        };
                        (new_min, new_max)
                    }
                    None => (min, max),
                }
            } else {
                (min, max)
            };
            let basis = basis.max(0.0);
            let inner_basis = (basis - hb).max(0.0);
            let min = min.max(0.0);
            let max = max.max(min);
            flex.push(FlexItem { basis, inner_basis, min, max, margins: mh, size: basis.min(max).max(min), grow: st.flex_grow, shrink: st.flex_shrink });
        }

        // Break into lines using each item's outer hypothetical main size (CSS Flexbox 9.3).
        let has_collapsed = items.iter().any(|it| it.style.collapsed);
        let mut collapse_struts: Option<Vec<Option<f32>>> = None;
        let mut lines = {
            let outers: Vec<f32> = flex.iter().map(|f| f.basis.min(f.max).max(f.min) + f.margins).collect();
            break_flex_lines(&outers, cw, col_gap, s.flex_wrap, s.flex_wrap_balance, s.flex_line_count)
        };

        // Lay every line out at the top; lines are moved into place afterwards.
        struct Line<'b> {
            placed: Vec<Placed<'b>>,
            height: f32,
            /// Distance from the line's top to the shared first baseline.
            ascent: f32,
            /// Distance from the shared last baseline to the line's bottom.
            last_descent: f32,
        }
        let clamp_cross_h = |st: &ComputedStyle, raw_h: f32| -> f32 {
            let vb = st.padding[0].resolve(cw) + st.padding[2].resolve(cw) + st.border_width[0] + st.border_width[2];
            let mv = margin(&st.margin[0], cw) + margin(&st.margin[2], cw);
            let mut h = raw_h.max(vb);
            if st.max_height_intrinsic == 5 {
                if let Some(ah) = avail_h.filter(|_| definite) {
                    h = h.min((ah - mv).max(vb));
                }
            } else if let Size::Len(mh) = &st.max_height {
                if !mh.has_percentage() || definite {
                    let m = mh.resolve(avail_h.unwrap_or(0.0));
                    let cap = if st.border_box { m.max(vb) } else { m + vb };
                    h = h.min(cap);
                }
            }
            if st.min_height_intrinsic == 5 {
                if let Some(ah) = avail_h.filter(|_| definite) {
                    h = h.max((ah - mv).max(vb));
                }
            } else if !st.min_height_auto && st.min_height_intrinsic == 0 && (!st.min_height.has_percentage() || definite) {
                let m = st.min_height.resolve(avail_h.unwrap_or(0.0));
                let floor = if st.border_box { m.max(vb) } else { m + vb };
                h = h.max(floor);
            }
            h
        };
        for range in &lines {
            let gaps = col_gap * range.len().saturating_sub(1) as f32;
            resolve_flexible(&mut flex[range.clone()], cw - gaps);
        }
        let begin = self.mark();
        let mut forced: Option<Vec<Option<f32>>> = None;
        let mut pre_forced: Option<Vec<Option<f32>>> = None;
        let mut preserved: Option<Vec<Placed<'b>>> = None;
        let mut pass = 0;
        let mut collapse_measuring = has_collapsed;
        if collapse_measuring {
            self.measuring += 1;
        }
        let (mut laid, content, lead, spacing, stretched_to_end) = loop {
            let mut laid: Vec<Line<'b>> = Vec::with_capacity(lines.len());
            let trim_bs = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0;
            let trim_be = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) != 0;
            let num_lines = lines.len();
            let mut preserved_line0 = preserved.take();
            for (line_idx, range) in lines.iter().enumerate() {
                let is_collapsed = |i: usize| collapse_struts.as_ref().is_some_and(|st| st[i].is_some());
                let n_vis = if collapse_struts.is_some() {
                    range.clone().filter(|&i| !is_collapsed(i)).count()
                } else {
                    range.len()
                };
                let gaps = col_gap as f64 * n_vis.saturating_sub(1) as f64;

                // Leftover space goes to auto margins first, then justify-content.
                let used_main: f64 = range
                    .clone()
                    .filter(|&i| !is_collapsed(i))
                    .map(|i| flex[i].size as f64 + flex[i].margins as f64)
                    .sum();
                let remaining = cw as f64 - used_main - gaps;
                let auto_margins: usize = range
                    .clone()
                    .filter(|&i| !is_collapsed(i))
                    .map(|i| items[i].style.margin[1].is_auto() as usize + items[i].style.margin[3].is_auto() as usize)
                    .sum();
                // The main axis runs from the right in a reversed or a
                // right-to-left row (not both): positions are mirrored, and
                // the margin on the start side is the right one.
                let mirror = s.flex_reverse != s.direction.is_rtl();
                let (start_side, end_side) = if mirror { (1, 3) } else { (3, 1) };
                let auto_share = if auto_margins > 0 && remaining > 0.0 { remaining / auto_margins as f64 } else { 0.0 };
                let (mut offset, spacing) = if auto_margins == 0 { distribute_flex_f64(main_justify(s), remaining, n_vis, s.justify_content_safe) } else { (0.0, 0.0) };
                if auto_margins == 0 && s.justify_content_safe && remaining < 0.0 && mirror && !s.direction.is_rtl() {
                    // Safe overflow in LTR `row-reverse`: clamp to the physical
                    // left edge so overflow runs rightward instead of leftward.
                    offset = remaining;
                }

                let mut x = cx as f64 + offset;
                let keep_prefix = if line_idx == 0 { preserved_line0.as_ref().map_or(0, Vec::len) } else { 0 };
                let mut placed = if line_idx == 0 {
                    preserved_line0.take().unwrap_or_else(|| Vec::with_capacity(n_vis))
                } else {
                    Vec::with_capacity(n_vis)
                };
                let mut vis_idx = 0usize;
                for i in range.clone() {
                    if is_collapsed(i) {
                        continue;
                    }
                    let item = items[i];
                    let st = &item.style;
                    if st.margin[start_side].is_auto() {
                        x += auto_share;
                    }
                    let outer = flex[i].size as f64 + flex[i].margins as f64;
                    if vis_idx < keep_prefix {
                        vis_idx += 1;
                        x += outer + col_gap as f64 + spacing;
                        if st.margin[end_side].is_auto() {
                            x += auto_share;
                        }
                        continue;
                    }
                    vis_idx += 1;
                    let item_x = if mirror { (cx as f64 + cw as f64 - (x - cx as f64) - outer) as f32 } else { x as f32 };
                    let is_first_line = if s.flex_wrap_reverse { line_idx + 1 == num_lines } else { line_idx == 0 };
                    let is_last_line = if s.flex_wrap_reverse { line_idx == 0 } else { line_idx + 1 == num_lines };
                    let mt = if trim_bs && is_first_line { 0.0 } else { margin(&st.margin[0], cw) };
                    let mb = if trim_be && is_last_line { 0.0 } else { margin(&st.margin[2], cw) };
                    let start = self.mark();
                    let forced_h = forced.as_deref().and_then(|f| f[i]).or_else(|| {
                        if pass == 0 && !s.flex_wrap && num_lines == 1 && definite && !has_collapsed && !s.flex_wrap_reverse {
                            if let Some(ah) = avail_h.filter(|&ah| max_h.is_none_or(|mh| mh >= ah)) {
                                let (ist, _) = item_style(item);
                                if ist.align_self.unwrap_or(s.align_items) == Align::Stretch
                                    && ist.height.is_auto()
                                    && !ist.margin[0].is_auto()
                                    && !ist.margin[2].is_auto()
                                {
                                    let pre_wants = ist.overflow_scroll_container
                                        || ist.overflow_sc_y
                                        || matches!(item.kind, Kind::Flex | Kind::Grid | Kind::Table { .. })
                                        || item.style.orthogonal != 0
                                        || item.node.is_some_and(|n| self.buttons.contains(&n))
                                        || has_percent_height_descendant(item, self.quirks)
                                        || (ist.is_positioned() && has_dependent_abspos(item))
                                        || matches!(&item.content, Content::Inline(inlines) if inlines.iter().any(|it| matches!(it, Item::Replaced(r) if r.stretch)));
                                    if pre_wants {
                                        let fh = clamp_cross_h(ist, ah.max(0.0) - mt - mb);
                                        pre_forced.get_or_insert_with(|| vec![None; items.len()])[i] = Some(fh);
                                        return Some(fh);
                                    }
                                }
                            }
                        }
                        None
                    });
                    let r = self.layout_block(item, Place { x: item_x, y: cy + mt, cw, ch: def_ch, forced_width: Some(flex[i].size), forced_height: forced_h, bfc: true, item: true, ..Place::default() });
                    placed.push(Placed { item, r, start, end: self.mark(), mt, mb, main_start: item_x, main_end: item_x + outer as f32 });
                    x += outer + col_gap as f64 + spacing;
                    if st.margin[end_side].is_auto() {
                        x += auto_share;
                    }
                }
                let central_row = matches!(s.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR) && !s.text_orientation_sideways;
                let synth_base = |p: &Placed| if central_row { p.mt + p.r.height / 2.0 } else { p.mt + p.r.height };
                let baseline_of = |p: &Placed| {
                    let a = cross_align(s, &p.item.style);
                    if a == Align::LastBaseline {
                        p.r.last_baseline.or(p.r.first_baseline).map_or_else(|| synth_base(p), |b| b - cy)
                    } else {
                        p.r.first_baseline.map_or_else(|| synth_base(p), |b| b - cy)
                    }
                };
                let row_group = |p: &Placed| -> Option<bool> {
                    let a = cross_align(s, &p.item.style);
                    match a {
                        Align::Baseline => Some(p.r.row_baseline_flipped != s.flex_wrap_reverse),
                        Align::LastBaseline => Some(!p.r.row_baseline_flipped != s.flex_wrap_reverse),
                        _ => None,
                    }
                };
                let ascent = placed.iter().filter(|p| row_group(p) == Some(false)).map(baseline_of).fold(0.0, f32::max);
                let mut last_ascent: f32 = 0.0;
                let mut last_descent: f32 = 0.0;
                let mut any_last = false;
                for p in placed.iter().filter(|p| row_group(p) == Some(true)) {
                    any_last = true;
                    let lb = baseline_of(p);
                    let desc = (p.mt + p.r.height + p.mb) - lb;
                    last_ascent = last_ascent.max(lb);
                    last_descent = last_descent.max(desc);
                }
                let mut height: f32 = if any_last { last_ascent + last_descent } else { 0.0 };
                for p in &placed {
                    let outer = p.mt + p.r.height + p.mb;
                    match row_group(p) {
                        Some(false) => height = height.max(outer + ascent - baseline_of(p)),
                        Some(true) => {}
                        None => height = height.max(outer),
                    }
                }
                if let Some(struts) = &collapse_struts {
                    for i in range.clone() {
                        if let Some(sh) = struts[i] {
                            height = height.max(sh);
                        }
                    }
                }
                laid.push(Line { placed, height, ascent, last_descent });
            }

            // Cross-axis: line heights, then where each line goes.
            // Clamp single-line container by `max-height` (CSS Flexbox §9.4 step 15);
            // `min-height` (`avail_h`) wins over `max-height` when both are present.
            if !s.flex_wrap && laid.len() == 1 {
                if let Some(mh) = max_h {
                    let cap = mh.max(avail_h.unwrap_or(0.0)).max(0.0);
                    if laid[0].height > cap {
                        laid[0].height = cap;
                    }
                }
            }
            let content_f64: f64 = laid.iter().map(|l| l.height as f64).sum::<f64>() + row_gap as f64 * laid.len().saturating_sub(1) as f64;
            let content = content_f64 as f32;
            let (mut lead, mut spacing) = (0.0f64, 0.0f64);
            let mut stretched_to_end = false;
            if let Some(h) = avail_h {
                let free = h as f64 - content_f64;
                // A single-line container's line is its height even when
                // the items overflow it (CSS Flexbox 9.4 step 15).
                if free < 0.0 && definite && !s.flex_wrap && laid.len() == 1 {
                    laid[0].height = h.max(0.0);
                }
                if !laid.is_empty() && (free > 0.0 || (free < -0.5 && s.flex_wrap && definite)) {
                    // A single-line container's line fills it; a multi-line
                    // one follows align-content even with one line (9.4).
                    if !s.flex_wrap || s.align_content == ContentAlign::Stretch {
                        if free > 0.0 {
                            let n = laid.len();
                            let mut distributed = 0.0f64;
                            for (idx, l) in laid.iter_mut().enumerate() {
                                let old_h = l.height;
                                let target = if idx + 1 == n { free } else { free * (idx + 1) as f64 / n as f64 };
                                let new_h = (old_h as f64 + (target - distributed).max(0.0)) as f32;
                                distributed += (new_h as f64 - old_h as f64).max(0.0);
                                l.height = new_h;
                            }
                            stretched_to_end = !s.flex_wrap_reverse;
                        } else if s.flex_wrap && s.flex_wrap_reverse && !s.align_content_safe {
                            // Overflow fallback for `stretch` is `flex-start`, which
                            // is the bottom edge under `wrap-reverse` (CSS Align 3 §5.2).
                            lead = free;
                        }
                    } else {
                        let justify = match s.align_content {
                            ContentAlign::End => Justify::End,
                            ContentAlign::Center => Justify::Center,
                            ContentAlign::SpaceBetween => Justify::SpaceBetween,
                            ContentAlign::SpaceAround => Justify::SpaceAround,
                            ContentAlign::SpaceEvenly => Justify::SpaceEvenly,
                            _ => Justify::Start,
                        };
                        // wrap-reverse: the cross-start edge is the bottom.
                        // `space-between` falls back to `flex-start`, which flips too.
                        let justify = if s.align_content == ContentAlign::SpaceBetween && s.flex_wrap_reverse && (laid.len() <= 1 || free < 0.0) {
                            Justify::End
                        } else {
                            match (justify, s.flex_wrap_reverse && s.align_content_flex) {
                                (Justify::Start, true) => Justify::End,
                                (Justify::End, true) => Justify::Start,
                                (j, _) => j,
                            }
                        };
                        (lead, spacing) = distribute_flex_f64(justify, free, laid.len(), s.align_content_safe);
                    }
                }
            }

            // CSS Flexbox §4.4 / §9.4 step 10: after lines have been sized and
            // stretched, replace `visibility: collapse` items with zero-main-size
            // struts carrying their initial line's cross size and restart layout.
            if collapse_measuring {
                let mut struts = vec![None; items.len()];
                for (range, line) in lines.iter().zip(&laid) {
                    for i in range.clone() {
                        if items[i].style.collapsed {
                            struts[i] = Some(line.height);
                        }
                    }
                }
                for (i, f) in flex.iter_mut().enumerate() {
                    if struts[i].is_some() {
                        f.basis = 0.0;
                        f.inner_basis = 0.0;
                        f.min = 0.0;
                        f.max = 0.0;
                        f.margins = 0.0;
                        f.size = 0.0;
                        f.grow = 0.0;
                        f.shrink = 0.0;
                    }
                }
                if !s.flex_wrap {
                    lines = if items.is_empty() { Vec::new() } else { vec![0..items.len()] };
                } else {
                    let mut new_lines = Vec::new();
                    let (mut start, mut used, mut vis_on_line) = (0usize, 0.0f32, 0usize);
                    for (i, f) in flex.iter().enumerate() {
                        if struts[i].is_some() {
                            continue;
                        }
                        let outer = f.basis.min(f.max).max(f.min) + f.margins;
                        let g = if vis_on_line > 0 { col_gap } else { 0.0 };
                        if vis_on_line > 0 && used + g + outer > cw + 0.01 {
                            new_lines.push(start..i);
                            start = i;
                            used = outer;
                            vis_on_line = 1;
                        } else {
                            used += g + outer;
                            vis_on_line += 1;
                        }
                    }
                    if !items.is_empty() {
                        new_lines.push(start..items.len());
                    }
                    lines = new_lines;
                }
                for range in &lines {
                    let n_vis = range.clone().filter(|&i| struts[i].is_none()).count();
                    let gaps = col_gap * n_vis.saturating_sub(1) as f32;
                    resolve_flexible(&mut flex[range.clone()], cw - gaps);
                }
                collapse_struts = Some(struts);
                collapse_measuring = false;
                self.measuring -= 1;
                forced = None;
                pre_forced = None;
                preserved = None;
                pass = 0;
                self.rewind(begin);
                continue;
            }

            // A stretched item's height counts as definite (CSS Flexbox 9.8):
            // when its children size against it (`height: 100%`), lay the lines
            // out again with the items at their stretched heights.
            if pass == 0 {
                let mut any = false;
                for line in &laid {
                    for p in &line.placed {
                        let (st, _) = item_style(p.item);
                        let stretched = st.align_self.unwrap_or(s.align_items) == Align::Stretch && st.height.is_auto() && !st.margin[0].is_auto() && !st.margin[2].is_auto();
                        if !stretched {
                            continue;
                        }
                        let h = clamp_cross_h(st, line.height - p.mt - p.mb);
                        let item_idx = items.iter().position(|it| std::ptr::eq(*it, p.item));
                        if let Some(i) = item_idx
                            && pre_forced.as_deref().and_then(|pf| pf[i]).is_some_and(|fh| (fh - h).abs() <= 0.5)
                        {
                            // Already laid out at this exact definite stretched height in pass 0.
                            continue;
                        }
                        let percent_children = has_percent_height_descendant(p.item, self.quirks);
                        let abspos_children = (st.is_positioned() || st.has_transform() || st.perspective.is_some() || st.will_change_abspos_cb)
                            && has_dependent_abspos(p.item);
                        let wants = match p.item.kind {
                            Kind::Flex => flex_needs_stretch_relayout(p.item, h, p.r.height),
                            Kind::Grid | Kind::Table { .. } => true,
                            _ => false,
                        } || p.item.style.orthogonal != 0
                            || st.overflow_scroll_container
                            || st.overflow_sc_y
                            || p.item.node.is_some_and(|n| self.buttons.contains(&n))
                            || percent_children
                            || abspos_children
                            || matches!(&p.item.content, Content::Inline(inlines) if inlines.iter().any(|i| matches!(i, Item::Replaced(r) if r.stretch)));
                        if !wants {
                            continue;
                        }
                        // Percentages in it resolve against the stretched
                        // height even when that is the height it has.
                        let has_definite_h_constraint = avail_h.is_some()
                            || !st.max_height.is_auto()
                            || (!st.min_height_auto && st.min_height.resolve(0.0) > 0.0);
                        let size_changed = (h - p.r.height).abs() > 0.5
                            || (percent_children
                                && h > 0.0
                                && (matches!(p.item.kind, Kind::Block)
                                    || (matches!(p.item.kind, Kind::Flex) && (!p.item.style.flex_column || has_definite_h_constraint))
                                    || (matches!(p.item.kind, Kind::Grid) && has_definite_h_constraint)));
                        if size_changed {
                            if let Some(i) = item_idx {
                                forced.get_or_insert_with(|| vec![None; items.len()])[i] = Some(h);
                                any = true;
                            }
                        }
                    }
                }
                if any {
                    // On a single-line flex row, keep any unchanged leading items
                    // (including ones already laid out at their final pre-forced
                    // height in pass 0) intact and only rewind from the first item
                    // whose height actually changed.
                    let mut rewind_to = begin;
                    if laid.len() == 1
                        && let Some(f) = forced.as_ref()
                    {
                        let line0 = &mut laid[0].placed;
                        let first_dirty = line0.iter().position(|p| {
                            items.iter().position(|it| std::ptr::eq(*it, p.item)).is_some_and(|i| f[i].is_some())
                        });
                        if let Some(k) = first_dirty.filter(|&k| k > 0) {
                            rewind_to = line0[k].start;
                            line0.truncate(k);
                            preserved = Some(std::mem::take(line0));
                        }
                    }
                    // Carry over any items that were already pre-forced in pass 0
                    // so re-laid-out items after `first_dirty` keep their definite
                    // stretched height too.
                    if let (Some(f), Some(pf)) = (forced.as_mut(), pre_forced.as_ref()) {
                        for (dst, &src) in f.iter_mut().zip(pf.iter()) {
                            if dst.is_none() && src.is_some() {
                                *dst = src;
                            }
                        }
                    }
                    pass = 1;
                    self.rewind(rewind_to);
                    continue;
                }
            }
            break (laid, content, lead, spacing, stretched_to_end);
        };

        let total = avail_h.map_or(content, |h| h.max(content));
        if s.flex_wrap_reverse {
            laid.reverse();
        }

        let mut first_baseline = None;
        let mut first_baseline_alt = None;
        let mut last_baseline = None;
        let mut last_baseline_alt = None;
        let mut first_line_fallback = None;
        let mut last_line_fallback = None;
        let num_lines = laid.len();
        let mut y = cy as f64 + lead;
        let mut prev_line_y0: Option<f32> = None;
        let mut prev_line_ba: u8 = 0;
        let record_gaps = self.measuring == 0 && (s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden"));
        let mut gap_lines: Vec<crate::gaps::FlexLineGeom> = Vec::with_capacity(if record_gaps { num_lines } else { 0 });
        for (li, line) in laid.iter_mut().enumerate() {
            let line_y = y as f32;
            let line_h = if stretched_to_end && li + 1 == num_lines {
                ((cy + total) - line_y).max(line.height)
            } else {
                line.height
            };
            let n_placed = line.placed.len();
            for (pi, p) in line.placed.iter_mut().enumerate() {
                let (st, _) = item_style(p.item);
                let outer = p.mt + p.r.height + p.mb;
                let align = cross_align(s, st);
                let safe = if st.align_self.is_some() { st.align_self_safe } else { s.align_items_safe };
                let auto_margins = st.margin[0].is_auto() || st.margin[2].is_auto();
                let base_in_last = match align {
                    Align::Baseline => Some(p.r.row_baseline_flipped != s.flex_wrap_reverse),
                    Align::LastBaseline => Some(!p.r.row_baseline_flipped != s.flex_wrap_reverse),
                    _ => None,
                };
                let dy = match (st.margin[0].is_auto(), st.margin[2].is_auto()) {
                    (true, true) => (line_h - outer) / 2.0,
                    (true, false) => line_h - outer,
                    (false, true) => 0.0,
                    (false, false) => match align {
                        Align::Center => (line_h - outer) / 2.0,
                        Align::End => line_h - outer,
                        Align::Baseline | Align::LastBaseline => {
                            let central_row = matches!(s.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR) && !s.text_orientation_sideways;
                            let synth = if central_row { p.mt + p.r.height / 2.0 } else { p.mt + p.r.height };
                            let own_b = if align == Align::LastBaseline {
                                p.r.last_baseline.or(p.r.first_baseline).map_or(synth, |b| b - cy)
                            } else {
                                p.r.first_baseline.map_or(synth, |b| b - cy)
                            };
                            if base_in_last == Some(true) {
                                (line_h - line.last_descent) - own_b
                            } else {
                                line.ascent - own_b
                            }
                        }
                        Align::Stretch => {
                            if st.height.is_auto() {
                                let h = clamp_cross_h(st, line_h - p.mt - p.mb);
                                if h > p.r.height || (!s.flex_wrap && num_lines == 1 && (avail_h.is_some() || max_h.is_some()) && (h - p.r.height).abs() > 0.01) {
                                    self.set_height(&mut p.r, h);
                                }
                                if s.flex_wrap_reverse {
                                    let new_outer = p.mt + p.r.height + p.mb;
                                    (line_h - new_outer).max(0.0)
                                } else {
                                    0.0
                                }
                            } else if s.flex_wrap_reverse {
                                line_h - outer
                            } else {
                                0.0
                            }
                        }
                        Align::Start | Align::Left | Align::Right | Align::SelfStart | Align::SelfEnd => 0.0,
                    },
                };
                let dy = line_y - cy + if auto_margins || safe || base_in_last == Some(false) { dy.max(0.0) } else { dy };
                self.translate(p.start, p.end, 0.0, dy);
                let central_row = matches!(s.writing_mode, crate::orient::VERTICAL_RL | crate::orient::VERTICAL_LR) && !s.text_orientation_sideways;
                let fallback_b = cy + if central_row { p.mt + p.r.height / 2.0 } else { p.mt + p.r.height + p.mb };
                if li == 0 {
                    if matches!(align, Align::Baseline | Align::LastBaseline) {
                        let b = if align == Align::LastBaseline {
                            p.r.last_baseline.or(p.r.first_baseline)
                        } else {
                            p.r.first_baseline
                        };
                        let val = b.unwrap_or(fallback_b) + dy;
                        if base_in_last == Some(false) {
                            if first_baseline.is_none() {
                                first_baseline = Some(val);
                            }
                        } else if first_baseline_alt.is_none() {
                            first_baseline_alt = Some(val);
                        }
                    }
                    // CSS Flexbox §9.6 / CSS Align 3 §9.1: when no item in the
                    // first line is baseline-aligned, use the main-start item's
                    // first baseline (`row-reverse` puts main-start at the end
                    // of DOM order, which is `pi + 1 == n_placed`).
                    let is_first_item = if s.flex_reverse { pi + 1 == n_placed } else { pi == 0 };
                    if is_first_item {
                        first_line_fallback = Some(p.r.first_baseline.unwrap_or(fallback_b) + dy);
                    }
                }
                if li + 1 == num_lines {
                    if matches!(align, Align::Baseline | Align::LastBaseline) {
                        let b = if align == Align::LastBaseline {
                            p.r.last_baseline.or(p.r.first_baseline)
                        } else {
                            p.r.first_baseline
                        };
                        let val = b.unwrap_or(fallback_b) + dy;
                        if base_in_last == Some(true) {
                            last_baseline = Some(val);
                        } else {
                            last_baseline_alt = Some(val);
                        }
                    }
                    let is_last_item = if s.flex_reverse { pi == 0 } else { pi + 1 == n_placed };
                    if is_last_item {
                        last_line_fallback = Some(p.r.last_baseline.or(p.r.first_baseline).unwrap_or(fallback_b) + dy);
                    }
                }
            }
            if self.multicol_collecting && self.measuring == 0 {
                let line_y0 = line_y;
                let line_y1 = line_y0 + line_h;
                let mut line_bb = 0u8;
                let mut line_ba = 0u8;
                let mut line_avoid = false;
                for p in &line.placed {
                    line_bb = crate::block::combine_break_values(line_bb, crate::block::effective_break_before(p.item));
                    line_ba = crate::block::combine_break_values(line_ba, crate::block::effective_break_after(p.item));
                    if crate::block::is_avoid_col_break(p.item.style.break_inside) || crate::block::is_monolithic_block(p.item) {
                        line_avoid = true;
                    }
                }
                if crate::block::is_forced_col_break(line_bb) && li > 0 {
                    self.multicol_forced_breaks.push(line_y0);
                }
                if line_avoid {
                    self.multicol_avoid.push((line_y0, line_y1));
                }
                if (crate::block::is_avoid_col_break(prev_line_ba) || crate::block::is_avoid_col_break(line_bb))
                    && !crate::block::is_forced_col_break(line_bb)
                {
                    if let Some(py) = prev_line_y0 {
                        self.multicol_avoid.push((py, line_y1));
                    }
                }
                if crate::block::is_forced_col_break(line_ba) {
                    self.multicol_forced_breaks.push(line_y1);
                }
                prev_line_y0 = Some(line_y0);
                prev_line_ba = line_ba;
            }
            if record_gaps {
                let mut ivs: Vec<(f32, f32)> = line.placed.iter().map(|p| (p.main_start, p.main_end)).collect();
                ivs.sort_by(|a, b| a.0.total_cmp(&b.0));
                gap_lines.push(crate::gaps::FlexLineGeom { cross_start: line_y, cross_end: line_y + line_h, items: ivs });
            }
            y += line_h as f64 + row_gap as f64 + spacing;
        }
        if record_gaps && !gap_lines.is_empty() {
            gap_lines.sort_by(|a, b| a.cross_start.total_cmp(&b.cross_start));
            let main_rev = s.direction.is_rtl() ^ s.flex_reverse;
            let cross_rev = s.flex_wrap_reverse;
            let rules = crate::gaps::flex_gap_rules(s, true, cx, cx + cw, main_rev, cross_rev, &gap_lines);
            if !rules.is_empty() {
                self.splice_items(begin, rules);
            }
        }
        (
            total,
            first_baseline.or(first_baseline_alt).or(first_line_fallback),
            last_baseline.or(last_baseline_alt).or(last_line_fallback),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(basis: f32, min: f32, max: f32, grow: f32, shrink: f32) -> FlexItem {
        FlexItem { basis, inner_basis: basis, min, max, margins: 0.0, size: basis, grow, shrink }
    }

    #[test]
    fn flexible_lengths_freeze_at_limits() {
        // Three flex: 1 items in 300px; the first may not pass 50px, so the
        // other two share what it leaves.
        let mut items = [item(0.0, 0.0, 50.0, 1.0, 1.0), item(0.0, 0.0, f32::INFINITY, 1.0, 1.0), item(0.0, 0.0, f32::INFINITY, 1.0, 1.0)];
        resolve_flexible(&mut items, 300.0);
        assert_eq!(items.iter().map(|f| f.size).collect::<Vec<_>>(), vec![50.0, 125.0, 125.0]);
        // Shrinking in proportion to shrink x basis; an item at its minimum
        // stops, and the other gives up the rest.
        let mut items = [item(200.0, 180.0, f32::INFINITY, 0.0, 1.0), item(200.0, 0.0, f32::INFINITY, 0.0, 1.0)];
        resolve_flexible(&mut items, 300.0);
        assert_eq!(items.iter().map(|f| f.size).collect::<Vec<_>>(), vec![180.0, 120.0]);
        // Grow factors summing below 1 take only that share of the space.
        let mut items = [item(100.0, 0.0, f32::INFINITY, 0.5, 1.0)];
        resolve_flexible(&mut items, 300.0);
        assert_eq!(items[0].size, 200.0);
    }

    #[test]
    fn unclamped_basis_with_min_size_grows_equally() {
        // Table-as-flex-item with min-height: 80px and content height 1px alongside
        // a 1px item in 200px: unclamped basis (1px) lets both grow to 100px.
        let mut items = [item(1.0, 80.0, f32::INFINITY, 1.0, 0.0), item(1.0, 0.0, f32::INFINITY, 1.0, 0.0)];
        resolve_flexible(&mut items, 200.0);
        assert_eq!(items.iter().map(|f| f.size).collect::<Vec<_>>(), vec![100.0, 100.0]);
    }

    #[test]
    fn collapsed_strut_leaves_full_space_for_flexible_sibling() {
        let mut items = [item(0.0, 0.0, 0.0, 0.0, 0.0), item(20.0, 0.0, f32::INFINITY, 1.0, 1.0)];
        resolve_flexible(&mut items, 100.0);
        assert_eq!(items[0].size, 0.0);
        assert_eq!(items[1].size, 100.0);
    }

    #[test]
    fn break_flex_lines_indefinite_wrap_stays_single_line() {
        let lines = break_flex_lines(&[100.0, 200.0], f32::INFINITY, 0.0, true, false, 0);
        assert_eq!(lines, vec![0..2]);
    }

    #[test]
    fn align_content_stretch_cumulative_rounding_hits_end_edge() {
        let cy = 8.0f32;
        for i in 0..10 {
            let total = 40.0f32 + (i as f32) / 10.0;
            let mut heights = [5.0f32; 8];
            let free = total as f64 - 40.0f64;
            if free > 0.0 {
                let n = heights.len();
                let mut distributed = 0.0f64;
                for (idx, h) in heights.iter_mut().enumerate() {
                    let old_h = *h;
                    let target = if idx + 1 == n { free } else { free * (idx + 1) as f64 / n as f64 };
                    let new_h = (old_h as f64 + (target - distributed).max(0.0)) as f32;
                    distributed += (new_h as f64 - old_h as f64).max(0.0);
                    *h = new_h;
                }
            }
            let mut y = cy as f64;
            let mut last_bottom = 0.0f32;
            for (li, &h) in heights.iter().enumerate() {
                let line_y = y as f32;
                let line_h = if li + 1 == heights.len() { ((cy + total) - line_y).max(h) } else { h };
                last_bottom = line_y + line_h;
                y += line_h as f64;
            }
            assert_eq!(last_bottom, cy + total);
        }
    }
}
