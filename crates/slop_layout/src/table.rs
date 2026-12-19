//! Intrinsic sizes and table layout (CSS 2.1 section 17, automatic table
//! layout as browsers do it).

use crate::block::{BlockResult, Place};
use crate::boxes::{BlockBox, Content, Group, Kind};
use crate::{DisplayItem, Engine, Mark, alpha, margin, rgb};
use slop_style::{Color, ComputedStyle, Length, Size, VerticalAlign};
use std::rc::Rc;

impl<'b> Engine<'_, 'b> {
    /// (min-content, max-content) border-box widths plus horizontal margins.
    pub(crate) fn intrinsic(&mut self, b: &'b BlockBox) -> (f32, f32) {
        let key = b as *const BlockBox;
        let use_default_cache = self.abs_forced_h.is_none() && self.inline_ch.is_none() && !self.ignore_own_width;
        let ctx_key = if !use_default_cache && !self.ignore_own_width && self.subgrids.is_empty() {
            Some((
                key,
                self.inline_ch.map_or(u64::MAX, |v| v.to_bits() as u64),
                self.abs_forced_h.map_or(u64::MAX, |v| v.to_bits() as u64),
            ))
        } else {
            None
        };
        if use_default_cache {
            if let Some(&cached) = self.intrinsic_cache.get(&key) {
                return cached;
            }
        } else if let Some(ck) = ctx_key {
            if let Some(&cached) = self.intrinsic_cache_ctx.get(&ck) {
                return cached;
            }
        }
        let result = if b.style.orthogonal != 0 { self.orthogonal_intrinsic(b) } else { self.compute_intrinsic(b) };
        if use_default_cache {
            self.intrinsic_cache.insert(key, result);
        } else if let Some(ck) = ctx_key {
            self.intrinsic_cache_ctx.insert(ck, result);
        }
        // Only look at the environment when debugging: this runs for every cell.
        if let Some(doc) = self.debug.filter(|_| std::env::var_os("SLOP_DEBUG_INTRINSIC").is_some()) {
            let label = b.node.and_then(|n| doc.element(n)).map_or("(anonymous)".to_string(), |e| format!("<{}{}>", e.name, e.attr("class").map(|c| format!(" .{}", c.split_whitespace().next().unwrap_or(""))).unwrap_or_default()));
            eprintln!("intrinsic {label} {:?} min={:.0} max={:.0}", b.style.display, result.0, result.1);
        }
        result
    }

    /// Content-only min-content border-box width of a table (ignoring its own
    /// specified `width`), used as the minimum width floor for table flex items
    /// (CSS Tables 3 §4.4 / CSS Flexbox 1 §9.2).
    pub(crate) fn table_content_min_width(&mut self, t: &'b BlockBox) -> f32 {
        let s = &t.style;
        let hb = s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
        let mn = match &t.kind {
            Kind::Table { captions, .. } if fixed_layout(t) => {
                let (widths, edges) = fixed_columns(t, 0.0);
                let mut mn = widths.iter().sum::<f32>() + edges;
                for c in captions {
                    mn = mn.max(self.intrinsic(c).0);
                }
                mn
            }
            Kind::Table { captions, .. } => {
                let m = self.measure_columns(t);
                let mut mn = m.min.iter().sum::<f32>() + m.edges;
                for c in captions {
                    mn = mn.max(self.intrinsic(c).0);
                }
                mn
            }
            _ => 0.0,
        };
        mn + hb
    }

    /// Separate regular column content intrinsic widths from spanner intrinsic
    /// widths inside a multicol container (CSS Multicol 1 §6.1).
    fn multicol_children_intrinsic(&mut self, children: &'b [BlockBox]) -> (f32, f32, f32, f32) {
        let (mut col_mn, mut col_mx, mut floats) = (0.0f32, 0.0f32, 0.0f32);
        let (mut span_mn, mut span_mx) = (0.0f32, 0.0f32);
        for c in children.iter().filter(|c| !c.style.is_out_of_flow()) {
            if c.in_flow() && c.style.column_span {
                let (a, z) = self.intrinsic(c);
                span_mn = span_mn.max(a);
                span_mx = span_mx.max(z);
            } else if self.can_contain_spanner(c) && self.has_descendant_spanner(c) {
                if let Content::Blocks(inner) = &c.content {
                    let (cmn, cmx, smn, smx) = self.multicol_children_intrinsic(inner);
                    col_mn = col_mn.max(cmn);
                    col_mx = col_mx.max(cmx);
                    span_mn = span_mn.max(smn);
                    span_mx = span_mx.max(smx);
                }
            } else {
                let (a, z) = self.intrinsic(c);
                col_mn = col_mn.max(a);
                if c.is_float() {
                    floats += z;
                } else {
                    col_mx = col_mx.max(z);
                }
            }
        }
        (col_mn, col_mx + floats, span_mn, span_mx)
    }

    fn compute_intrinsic(&mut self, b: &'b BlockBox) -> (f32, f32) {
        let abs_h = self.abs_forced_h.take();
        let ignore_own_w = std::mem::replace(&mut self.ignore_own_width, false);
        let s = b.style.clone();
        let hb = s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
        let mh = margin(&s.margin[1], 0.0) + margin(&s.margin[3], 0.0);
        // A table or a cell is never narrower than its content, whatever width it is given.
        let is_table = matches!(b.kind, Kind::Table { .. } | Kind::Cell { .. });
        let mut specified = None;
        if !ignore_own_w && s.min_width_intrinsic == 0 && s.max_width_intrinsic == 0 {
            if let Size::Len(l) = &s.width {
                if !l.has_percentage() {
                    let w = l.resolve(0.0) + if s.border_box { 0.0 } else { hb };
                    if !is_table {
                        return (w + mh, w + mh);
                    }
                    specified = Some(w);
                }
            }
        }
        let (mn, mx) = match (&b.kind, &b.content) {
            (Kind::RubyPair(pair), _) => self.ruby_pair_intrinsic(pair),
            // Size containment (including container-type: inline-size/size):
            // as wide as contain-intrinsic-size says, or for a grid container
            // with no contain-intrinsic-width, sized as if it had no items
            // (CSS Containment 2 §3.2: explicit tracks and gaps still count).
            (Kind::Grid, Content::Blocks(_)) if s.contain_size > 0 && s.contain_intrinsic[0].is_none() => {
                self.grid_intrinsic(&[], &s)
            }
            _ if s.contain_size > 0 && !is_table => {
                let w = s.contain_intrinsic[0].unwrap_or(0.0);
                (w, w)
            }
            (Kind::Table { captions, .. }, Content::Blocks(_)) if fixed_layout(b) => {
                // Only the widths given in lengths count: content does not.
                let (widths, edges) = fixed_columns(b, 0.0);
                let mut mn = widths.iter().sum::<f32>() + edges;
                for c in captions {
                    mn = mn.max(self.intrinsic(c).0);
                }
                let mx = if matches!(&s.width, Size::Len(l) if l.has_percentage() && l.resolve(100.0) > 0.0) {
                    1e6
                } else {
                    mn
                };
                (mn, mx)
            }
            (Kind::Table { captions, .. }, Content::Blocks(_)) => {
                let m = self.measure_columns(b);
                let mut mn = m.min.iter().sum::<f32>() + m.edges;
                let mx = m.preferred() + m.edges;
                for c in captions {
                    mn = mn.max(self.intrinsic(c).0);
                }
                (mn, mx.max(mn))
            }
            (_, Content::Inline(items)) => {
                // A percentage height of an image in it resolves against
                // the box's own fixed height, if it has one.
                let own = match &s.height {
                    Size::Len(l) if !l.has_percentage() => Some((l.resolve(0.0) - if s.border_box { s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0) + s.border_width[0] + s.border_width[2] } else { 0.0 }).max(0.0)),
                    Size::Len(l) => self.inline_ch.map(|ch| (l.resolve(ch) - if s.border_box { s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0) + s.border_width[0] + s.border_width[2] } else { 0.0 }).max(0.0)),
                    _ if b.node.is_none() && matches!(b.kind, Kind::Block) => self.inline_ch,
                    _ => abs_h.map(|h| (h - (s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0) + s.border_width[0] + s.border_width[2])).max(0.0)),
                };
                let outer = std::mem::replace(&mut self.inline_ch, own);
                let r = self.inline_intrinsic_for(items, Some(&s));
                self.inline_ch = outer;
                r
            }
            (Kind::Flex, Content::Blocks(items)) if !s.flex_column => {
                let n = items.iter().filter(|i| !i.style.is_out_of_flow()).count();
                let col_gap_unit = s.column_gap.resolve(0.0);
                let gap = col_gap_unit * n.saturating_sub(1) as f32;
                let (mut mn, mut mx) = (0.0f32, gap);
                let mut balance_maxes: Vec<f32> = if s.flex_wrap && s.flex_wrap_balance && s.flex_line_count > 1 {
                    Vec::with_capacity(n)
                } else {
                    Vec::new()
                };
                // A single line in a container of fixed height: an item
                // stretched to it with an aspect ratio is as wide as the
                // ratio makes it (CSS Flexbox 9.2 step 3B, 9.9.1).
                let line_h = if !s.flex_wrap {
                    let vb = s.border_width[0] + s.border_width[2] + s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0);
                    let raw = match &s.height {
                        Size::Len(l) if !l.has_percentage() => Some((l.resolve(0.0) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                        Size::Len(l) => self.inline_ch.map(|ch| (l.resolve(ch) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                        _ => abs_h.map(|h| (h - vb).max(0.0)),
                    };
                    raw.map(|mut c| {
                        if let Size::Len(mh) = &s.max_height {
                            if !mh.has_percentage() || self.inline_ch.is_some() {
                                let m = mh.resolve(self.inline_ch.unwrap_or(0.0));
                                c = c.min((m - if s.border_box { vb } else { 0.0 }).max(0.0));
                            }
                        }
                        if !s.min_height_auto && (!s.min_height.has_percentage() || self.inline_ch.is_some()) {
                            let m = s.min_height.resolve(self.inline_ch.unwrap_or(0.0));
                            c = c.max((m - if s.border_box { vb } else { 0.0 }).max(0.0));
                        }
                        c
                    })
                } else {
                    None
                };
                let outer_ch = std::mem::replace(&mut self.inline_ch, line_h);
                for item in items.iter().filter(|i| !i.style.is_out_of_flow()) {
                    let (is, rep_ratio) = if item.node.is_none() {
                        if let Content::Inline(inner) = &item.content {
                            if let [crate::boxes::Item::Replaced(r)] = inner.as_slice() {
                                let nat = r.intrinsic.or(match r.attr {
                                    (Some(w), Some(h)) => Some((w, h)),
                                    _ => None,
                                });
                                let rr = r
                                    .style
                                    .aspect_ratio
                                    .or(nat.filter(|n| n.1 > 0.0).map(|n| n.0 / n.1))
                                    .or(r.ratio_only)
                                    .filter(|q| *q > 0.0 && q.is_finite());
                                (&r.style, rr)
                            } else {
                                (&item.style, None)
                            }
                        } else {
                            (&item.style, None)
                        }
                    } else {
                        (&item.style, None)
                    };
                    let ihb = is.padding[1].resolve(0.0) + is.padding[3].resolve(0.0) + is.border_width[1] + is.border_width[3];
                    let ivb = is.padding[0].resolve(0.0) + is.padding[2].resolve(0.0) + is.border_width[0] + is.border_width[2];
                    let imh = margin(&is.margin[1], 0.0) + margin(&is.margin[3], 0.0);
                    let imv = margin(&is.margin[0], 0.0) + margin(&is.margin[2], 0.0);
                    let stretched = is.align_self.unwrap_or(s.align_items) == slop_style::Align::Stretch && is.height.is_auto() && is.width.is_auto() && !is.margin[0].is_auto() && !is.margin[2].is_auto();
                    let ratio = rep_ratio.or(is.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite() && matches!(item.kind, Kind::Block)));
                    let (a, z) = match (line_h.filter(|_| stretched), ratio) {
                        (Some(h), Some(q)) => {
                            let mut target_h = (h - imv).max(0.0);
                            if let Size::Len(mh) = &is.max_height {
                                if !mh.has_percentage() {
                                    let m = if is.border_box { mh.resolve(0.0).max(ivb) } else { mh.resolve(0.0) + ivb };
                                    target_h = target_h.min(m);
                                }
                            }
                            if !is.min_height_auto && !is.min_height.has_percentage() {
                                let m = if is.border_box { is.min_height.resolve(0.0).max(ivb) } else { is.min_height.resolve(0.0) + ivb };
                                target_h = target_h.max(m);
                            }
                            let w = if rep_ratio.is_none() && is.border_box && !is.aspect_auto { (target_h * q).max(ihb) } else { (target_h - ivb).max(0.0) * q + ihb };
                            (w + imh, w + imh)
                        }
                        (Some(h), None) => {
                            // Propagate the stretched line height as `inline_ch` so
                            // replaced descendants with `height: 100%` (e.g. canvas/img
                            // inside a stretched wrapper) or nested flex containers
                            // compute their transferred width.
                            let target_h = (h - imv).max(0.0);
                            let inner_h = (target_h - ivb).max(0.0);
                            match &item.content {
                                Content::Inline(inner) if is.width.is_auto() && matches!(item.kind, Kind::Block) => {
                                    let outer = std::mem::replace(&mut self.inline_ch, Some(inner_h));
                                    let (imn, imx) = self.inline_intrinsic(inner);
                                    self.inline_ch = outer;
                                    let mut a = imn + ihb;
                                    let mut z = imx + ihb;
                                    if let Size::Len(max) = &is.max_width {
                                        if !max.has_percentage() {
                                            let cap = if is.border_box { max.resolve(0.0).max(ihb) } else { max.resolve(0.0) + ihb };
                                            a = a.min(cap);
                                            z = z.min(cap);
                                        }
                                    }
                                    if !is.min_width_auto && !is.min_width.has_percentage() {
                                        let floor = if is.border_box { is.min_width.resolve(0.0).max(ihb) } else { is.min_width.resolve(0.0) + ihb };
                                        a = a.max(floor);
                                        z = z.max(floor);
                                    }
                                    (a + imh, z + imh)
                                }
                                _ => {
                                    let outer_afh = std::mem::replace(&mut self.abs_forced_h, Some(target_h));
                                    let res = self.intrinsic(item);
                                    self.abs_forced_h = outer_afh;
                                    res
                                }
                            }
                        }
                        _ => self.intrinsic(item),
                    };
                    // CSS Flexbox 1 §4.5 & §9.9.1: a scroll-container flex item
                    // (`overflow != visible`) with automatic minimum size has
                    // min-content contribution 0 (plus its own edges) when it
                    // can shrink, rather than expanding its ancestors to its
                    // scrollable children's width.
                    let mut item_min = if is.flex_shrink > 0.0 && !matches!(item.kind, Kind::Table { .. }) && is.overflow_scroll_container && is.min_width_auto && !matches!(&is.width, Size::Len(l) if !l.has_percentage()) {
                        (ihb + imh).min(a)
                    } else {
                        a
                    };
                    let mut item_max = z;
                    // Account for definite non-percentage `flex-basis` (CSS Flexbox 1 §9.9.1).
                    if let Size::Len(bl) = &is.flex_basis {
                        if !bl.has_percentage() {
                            let mut basis_b = if is.border_box { bl.resolve(0.0).max(ihb) } else { bl.resolve(0.0) + ihb };
                            if let Size::Len(max) = &is.max_width {
                                if !max.has_percentage() {
                                    let cap = if is.border_box { max.resolve(0.0).max(ihb) } else { max.resolve(0.0) + ihb };
                                    basis_b = basis_b.min(cap);
                                }
                            }
                            if !is.min_width_auto && !is.min_width.has_percentage() {
                                let floor = if is.border_box { is.min_width.resolve(0.0).max(ihb) } else { is.min_width.resolve(0.0) + ihb };
                                basis_b = basis_b.max(floor);
                            }
                            let basis_outer = if is.min_width_auto { (basis_b + imh).max(item_min) } else { basis_b + imh };
                            if is.flex_grow == 0.0 {
                                item_max = basis_outer;
                            } else {
                                item_max = item_max.max(basis_outer);
                            }
                            if is.flex_shrink == 0.0 {
                                item_min = if is.flex_grow == 0.0 { basis_outer } else { item_min.max(basis_outer) };
                            } else if !is.min_width_auto && !is.min_width.has_percentage() {
                                let floor = if is.border_box { is.min_width.resolve(0.0).max(ihb) } else { is.min_width.resolve(0.0) + ihb };
                                item_min = item_min.min(basis_outer).max(floor + imh);
                            } else {
                                item_min = item_min.min(basis_outer);
                            }
                        }
                    }
                    mn = if s.flex_wrap { mn.max(item_min) } else { mn + item_min };
                    mx += item_max;
                    if s.flex_wrap && s.flex_wrap_balance && s.flex_line_count > 1 {
                        balance_maxes.push(item_max);
                    }
                }
                self.inline_ch = outer_ch;
                if !balance_maxes.is_empty() {
                    let lines = crate::flex::break_flex_lines(&balance_maxes, f32::INFINITY, col_gap_unit, true, true, s.flex_line_count);
                    mx = lines
                        .iter()
                        .map(|r| {
                            let g = col_gap_unit * r.len().saturating_sub(1) as f32;
                            balance_maxes[r.clone()].iter().sum::<f32>() + g
                        })
                        .fold(0.0f32, f32::max);
                }
                (if s.flex_wrap { mn } else { mn + gap }, mx)
            }
            // A wrapping column flex container with a definite height or max-height:
            // its items break into columns where that height runs out, and it
            // is as wide as the columns side by side (CSS Flexbox 9.9.1).
            (Kind::Flex, Content::Blocks(items))
                if s.flex_column
                    && s.flex_wrap
                    && (abs_h.is_some()
                        || matches!(&s.height, Size::Len(l) if !l.has_percentage() || self.inline_ch.is_some())
                        || matches!(&s.max_height, Size::Len(l) if !l.has_percentage() || self.inline_ch.is_some())) =>
            {
                let vb = s.border_width[0] + s.border_width[2] + s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0);
                let resolve_box = |sz: &Size| match sz {
                    Size::Len(l) if !l.has_percentage() => Some((l.resolve(0.0) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                    Size::Len(l) => self.inline_ch.map(|ch| (l.resolve(ch) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                    _ => None,
                };
                let own_min_h = if !s.min_height_auto {
                    if !s.min_height.has_percentage() {
                        Some((s.min_height.resolve(0.0) - if s.border_box { vb } else { 0.0 }).max(0.0))
                    } else {
                        self.inline_ch.map(|ch| (s.min_height.resolve(ch) - if s.border_box { vb } else { 0.0 }).max(0.0))
                    }
                } else {
                    None
                };
                let h_opt = abs_h.map(|h| (h - vb).max(0.0)).or_else(|| resolve_box(&s.height));
                let mh_opt = resolve_box(&s.max_height);
                let mut limit = match (h_opt, mh_opt) {
                    (Some(h), Some(mh)) => h.min(mh),
                    (Some(h), None) => h,
                    (None, Some(mh)) => mh,
                    (None, None) => unreachable!(),
                };
                if let Some(floor) = own_min_h {
                    limit = limit.max(floor);
                }
                let row_gap = s.row_gap.resolve(0.0);
                let col_gap = s.column_gap.resolve(0.0);
                let fixed = |v: &Size| match v {
                    Size::Len(l) if !l.has_percentage() => Some(l.resolve(0.0)),
                    _ => None,
                };
                let mut in_flow: Vec<&BlockBox> = items.iter().filter(|i| !i.style.is_out_of_flow()).collect();
                in_flow.sort_by_key(|i| i.style.order);
                let (mut total, mut column_w, mut used, mut columns, mut max_item_min) = (0.0f32, 0.0f32, 0.0f32, 0usize, 0.0f32);
                for item in in_flow {
                    let is = &item.style;
                    let ivb = is.border_width[0] + is.border_width[2] + is.padding[0].resolve(0.0) + is.padding[2].resolve(0.0);
                    let raw_main = fixed(&is.flex_basis).or_else(|| fixed(&is.height));
                    let main_border = match raw_main {
                        Some(m) => if is.border_box { m.max(ivb) } else { m + ivb },
                        None => ivb,
                    };
                    let main = main_border
                        + is.margin[0].resolve(0.0).unwrap_or(0.0)
                        + is.margin[2].resolve(0.0).unwrap_or(0.0);
                    let (mn_i, w) = self.intrinsic(item);
                    max_item_min = max_item_min.max(mn_i);
                    if columns > 0 && used + row_gap + main > limit + 0.01 {
                        total += column_w + col_gap;
                        column_w = 0.0;
                        used = main;
                    } else {
                        used += if columns > 0 && used > 0.0 { row_gap + main } else { main };
                    }
                    columns = columns.max(1);
                    column_w = column_w.max(w);
                }
                let total = total + column_w;
                (max_item_min.min(total), total)
            }
            // A grid's columns sized under each constraint.
            (Kind::Grid, Content::Blocks(items)) => self.grid_intrinsic(items, &s),
            (_, Content::Blocks(children)) => {
                let vb = s.border_width[0] + s.border_width[2] + s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0);
                let own_h = match &s.height {
                    Size::Len(l) if !l.has_percentage() => Some((l.resolve(0.0) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                    Size::Len(l) => self.inline_ch.map(|ch| (l.resolve(ch) - if s.border_box { vb } else { 0.0 }).max(0.0)),
                    _ => abs_h.map(|h| (h - vb).max(0.0)),
                };
                let outer_ch = std::mem::replace(&mut self.inline_ch, own_h);
                let mut mn: f32 = 0.0;
                let mut mx: f32 = 0.0;
                let mut floats: f32 = 0.0;
                for c in children.iter().filter(|c| !c.style.is_out_of_flow()) {
                    let (a, z) = self.intrinsic(c);
                    mn = mn.max(a);
                    // `float` has no effect on flex or grid items (CSS Flexbox §3 / Grid §6).
                    if c.is_float() && !matches!(b.kind, Kind::Flex | Kind::Grid) {
                        floats += z;
                    } else {
                        mx = mx.max(z);
                    }
                }
                self.inline_ch = outer_ch;
                (mn, mx + floats)
            }
        };
        let mut mn = mn;
        let mut mx = mx;
        // Multi-column container intrinsic inline sizing (CSS Sizing 3 / CSS Multicol 1 §3.4):
        // regular column content scales by column count + gaps, while spanners
        // contribute directly (1x) to the multicol container's intrinsic size.
        if matches!(b.kind, Kind::Block | Kind::Cell { .. }) && (s.column_count.is_some() || s.column_width.is_some()) {
            let (col_mn, col_mx, span_mn, span_mx) = match &b.content {
                Content::Blocks(children) => self.multicol_children_intrinsic(children),
                Content::Inline(_) => (mn, mx, 0.0, 0.0),
            };
            let gap = if s.column_gap_normal { s.font_size } else { s.column_gap.resolve(0.0).max(0.0) };
            let has_col_content = col_mn > 0.0 || col_mx > 0.0;
            let (mc_mn, mc_mx) = match (s.column_count, s.column_width) {
                (Some(c), Some(w)) => {
                    let n = c.max(1) as f32;
                    let c_mn = if has_col_content { col_mn.min(w) } else { 0.0 };
                    let c_mx = if has_col_content { n * w + (n - 1.0) * gap } else if span_mx > 0.0 { 0.0 } else { n * w + (n - 1.0) * gap };
                    (c_mn, c_mx)
                }
                (Some(c), None) => {
                    let n = c.max(1) as f32;
                    if has_col_content {
                        (n * col_mn + (n - 1.0) * gap, n * col_mx + (n - 1.0) * gap)
                    } else {
                        (0.0, 0.0)
                    }
                }
                (None, Some(w)) => {
                    let c_mn = if has_col_content { col_mn.min(w) } else { 0.0 };
                    let c_mx = if has_col_content { w } else if span_mx > 0.0 { 0.0 } else { w };
                    (c_mn, c_mx)
                }
                (None, None) => (col_mn, col_mx),
            };
            mn = mc_mn.max(span_mn);
            mx = mc_mx.max(span_mx).max(mn);
        }
        // Transferred size from definite height or min-height through `aspect-ratio`
        // when width is auto (CSS Sizing 4 §5.2).
        if s.width.is_auto() {
            if let Some(q) = s.aspect_ratio.filter(|q| *q > 0.0 && q.is_finite()) {
                let vb = s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0) + s.border_width[0] + s.border_width[2];
                let to_border_h = |h: f32| if s.border_box { h.max(vb) } else { h + vb };
                let to_content_w = |border_h: f32| {
                    if s.border_box && !s.aspect_auto {
                        ((border_h * q).max(hb) - hb).max(0.0)
                    } else {
                        (border_h - vb).max(0.0) * q
                    }
                };
                let def_h = match &s.height {
                    Size::Len(l) if !l.has_percentage() => Some(to_border_h(l.resolve(0.0))),
                    Size::Len(l) => self.inline_ch.map(|ch| to_border_h(l.resolve(ch))),
                    Size::Auto => abs_h,
                };
                let min_h = if !s.min_height_auto {
                    if !s.min_height.has_percentage() {
                        let v = s.min_height.resolve(0.0);
                        (v > 0.0).then(|| to_border_h(v))
                    } else {
                        self.inline_ch.map(|ch| to_border_h(s.min_height.resolve(ch))).filter(|v| *v > vb)
                    }
                } else {
                    None
                };
                let max_h = match &s.max_height {
                    Size::Len(l) if !l.has_percentage() => Some(to_border_h(l.resolve(0.0))),
                    Size::Len(l) => self.inline_ch.map(|ch| to_border_h(l.resolve(ch))),
                    Size::Auto => None,
                };
                if let Some(mut h) = def_h {
                    if let Some(cap) = max_h {
                        h = h.min(cap);
                    }
                    if let Some(floor) = min_h {
                        h = h.max(floor);
                    }
                    let tw = to_content_w(h);
                    mn = mn.max(tw);
                    // CSS Sizing 4 §5.2: max-content contribution with definite
                    // height + aspect-ratio is ratio-derived width floored by min-content.
                    mx = if !is_table { tw.max(mn) } else { mx.max(tw) };
                } else if let Some(mut floor) = min_h {
                    if let Some(cap) = max_h {
                        floor = floor.min(cap);
                    }
                    let tw = to_content_w(floor);
                    mn = mn.max(tw);
                    mx = mx.max(tw);
                }
            }
        }
        // `max-width: min-content` and `min-width: max-content` clamp
        // with the unclamped sizes; the minimum wins (CSS 2 §10.4).
        let (own_mn, own_mx) = (mn, mx);
        if s.max_width_intrinsic == 2 {
            mx = mx.min(own_mn);
        }
        if s.min_width_intrinsic == 3 {
            mn = mn.max(own_mx);
            mx = mx.max(own_mx);
        }
        if !ignore_own_w && !is_table && (matches!(s.min_width_intrinsic, 1..=3) || matches!(s.max_width_intrinsic, 1..=3)) {
            if let Size::Len(l) = &s.width {
                if !l.has_percentage() {
                    let mut w = l.resolve(0.0) - if s.border_box { hb } else { 0.0 };
                    if s.max_width_intrinsic == 2 {
                        w = w.min(mn);
                    } else if s.max_width_intrinsic == 3 || s.max_width_intrinsic == 1 {
                        w = w.min(mx);
                    }
                    if s.min_width_intrinsic == 2 {
                        w = w.max(mn);
                    } else if s.min_width_intrinsic == 3 || s.min_width_intrinsic == 1 {
                        w = w.max(mx);
                    }
                    w = w.max(0.0);
                    return (w + hb + mh, w + hb + mh);
                }
            }
        }
        if !ignore_own_w && !is_table {
            if let Some(limit) = &s.width_fit_limit {
                if !limit.has_percentage() {
                    let avail_content = (limit.resolve(0.0) - mh - hb).max(0.0);
                    mx = mx.min(avail_content.max(mn));
                }
            }
        }
        if let Size::Len(max) = &s.max_width {
            if !max.has_percentage() {
                let m = (max.resolve(0.0) - if s.border_box { hb } else { 0.0 }).max(0.0);
                if !matches!(b.kind, Kind::Table { .. }) {
                    mn = mn.min(m);
                }
                mx = mx.min(m).max(mn);
                if let Some(ref mut w) = specified {
                    *w = (*w).min(m + hb);
                }
            }
        }
        if !s.min_width_auto && !s.min_width.has_percentage() {
            let m = (s.min_width.resolve(0.0) - if s.border_box { hb } else { 0.0 }).max(0.0);
            mn = mn.max(m);
            mx = mx.max(m);
            if let Some(ref mut w) = specified {
                *w = (*w).max(m + hb);
            }
        }
        if let Some(w) = specified {
            let w = w.max(mn + hb);
            if matches!(b.kind, Kind::Cell { .. }) {
                return (mn + hb + mh, w + mh);
            }
            return (w + mh, w + mh);
        }
        (mn + hb + mh, mx + hb + mh)
    }

    /// Column widths for a table with `avail` content width. With `fill`
    /// the table has a width of its own and the columns fill it; without,
    /// the table is as wide as its columns want, up to `avail`. Returns the
    /// pre-collapse column widths and the table's resulting (post-collapse)
    /// content width.
    pub(crate) fn table_columns(&mut self, t: &'b BlockBox, avail: f32, fill: bool) -> (Vec<f32>, f32) {
        let (widths, raw_used) = if fixed_layout(t) {
            let (widths, edges) = fixed_columns(t, avail);
            let used = widths.iter().sum::<f32>() + edges;
            (widths, used)
        } else {
            let m = self.measure_columns(t);
            if m.min.is_empty() {
                return (Vec::new(), 0.0);
            }
            let target = (avail - m.edges).max(0.0);
            let target = if fill { target } else { target.min(m.preferred()) };
            let widths = m.distribute(target);
            let used = widths.iter().sum::<f32>() + m.edges;
            (widths, used)
        };
        let used = collapsed_table_width(t, &widths, raw_used);
        (widths, used)
    }

    /// Minimum and maximum widths of a table's columns (CSS Tables 3 §4.4).
    fn measure_columns(&mut self, t: &'b BlockBox) -> Columns {
        let (Kind::Table { ncols, columns, column_styles, .. }, Content::Blocks(rows)) = (&t.kind, &t.content) else { return Columns::default() };
        let n = *ncols;
        let empty = empty_columns(t);
        let (spacing, edges) = spacing_and_edges(t);
        let mut m = Columns { min: vec![0.0; n], max: vec![0.0; n], pct: vec![0.0; n], has_pct: vec![false; n], fixed: vec![false; n], empty: empty.clone(), edges };
        // `<col>` widths: a definite non-percentage length (clamped by `max-width`
        // and floored by `min-width`) is the column's width (content may need more),
        // a percentage is a share of the table's.
        for c in 0..n {
            if empty[c] {
                continue;
            }
            if let Some(w) = col_definite_width(column_styles, c) {
                if w > 0.0 {
                    m.min[c] = m.min[c].max(w);
                    m.max[c] = m.max[c].max(w);
                    m.fixed[c] = true;
                }
            } else if let Some(Size::Len(l)) = columns.get(c) {
                if let Some(p) = percentage(l) {
                    if !col_max_width_is_zero(column_styles, c) {
                        m.pct[c] = p;
                    }
                }
            }
        }
        let mut spanning: Vec<(usize, usize, f32, f32, Option<f32>)> = Vec::new();
        for row in rows {
            let Content::Blocks(cells) = &row.content else { continue };
            for c in cells {
                let Kind::Cell { colspan, col, .. } = c.kind else { continue };
                let span = colspan.min(n.saturating_sub(col));
                if span == 0 {
                    continue;
                }
                // Collapsed borders sit half in the cell, half in its neighbour.
                let shared = if t.style.border_collapse { (c.style.border_width[1] + c.style.border_width[3]) / 2.0 } else { 0.0 };
                let (mn, mx) = self.intrinsic(c);
                let (mn, mx) = ((mn - shared).max(0.0), (mx - shared).max(0.0));
                let cell_pct = match &c.style.width {
                    Size::Len(l) => percentage(l),
                    Size::Auto => None,
                };
                if span == 1 {
                    m.min[col] = m.min[col].max(mn);
                    m.max[col] = m.max[col].max(mx);
                    match &c.style.width {
                        Size::Len(l) => match percentage(l) {
                            Some(p) => m.pct[col] = m.pct[col].max(p),
                            None => m.fixed[col] = true,
                        },
                        Size::Auto => {}
                    }
                } else {
                    spanning.push((col, span, mn, mx, cell_pct));
                }
            }
        }
        // Cells spanning several columns widen them, narrowest spans first (CSS Tables 3 §4.4.2).
        spanning.sort_by_key(|s| s.1);
        for (start, span, mn, mx, cell_pct) in spanning {
            let range = start..start + span;
            let all_cols: Vec<usize> = range.clone().filter(|&c| !empty[c]).collect();
            if all_cols.is_empty() {
                continue;
            }
            let inner = spacing * all_cols.len().saturating_sub(1) as f32;
            // Distribute percentage width of a spanning cell to non-percentage spanned columns.
            if let Some(p) = cell_pct {
                let existing_pct: f32 = all_cols.iter().map(|&c| m.pct[c]).sum();
                if p > existing_pct {
                    let extra_pct = p - existing_pct;
                    let targets: Vec<usize> = all_cols.iter().copied().filter(|&c| m.pct[c] == 0.0 && !m.has_pct[c]).collect();
                    if !targets.is_empty() {
                        let wsum: f32 = targets.iter().map(|&c| m.max[c]).sum();
                        for &c in &targets {
                            let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / targets.len() as f32 };
                            m.pct[c] += extra_pct * share;
                            m.has_pct[c] = true;
                        }
                    }
                }
            }
            let pct_sum: f32 = all_cols.iter().map(|&c| m.pct[c]).sum();
            let non_pct: Vec<usize> = all_cols.iter().copied().filter(|&c| m.pct[c] == 0.0).collect();
            let unconstrained: Vec<usize> = all_cols.iter().copied().filter(|&c| m.pct[c] == 0.0 && !m.fixed[c]).collect();
            let have_min: f32 = all_cols.iter().map(|&c| m.min[c]).sum::<f32>() + inner;
            if mn > have_min {
                let extra = mn - have_min;
                if pct_sum > 0.0 && pct_sum < 1.0 && !non_pct.is_empty() {
                    for &c in &all_cols {
                        if m.pct[c] > 0.0 {
                            m.min[c] += extra * m.pct[c];
                        }
                    }
                    let rest_extra = extra * (1.0 - pct_sum);
                    let wsum: f32 = non_pct.iter().map(|&c| m.max[c]).sum();
                    for &c in &non_pct {
                        let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / non_pct.len() as f32 };
                        m.min[c] += rest_extra * share;
                    }
                } else {
                    let targets = if !unconstrained.is_empty() && pct_sum == 0.0 { &unconstrained } else { &all_cols };
                    let wsum: f32 = targets.iter().map(|&c| m.max[c]).sum();
                    for &c in targets {
                        let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / targets.len() as f32 };
                        m.min[c] += extra * share;
                    }
                }
            }
            let have_max: f32 = all_cols.iter().map(|&c| m.max[c]).sum::<f32>() + inner;
            if mx > have_max {
                let extra = mx - have_max;
                if !unconstrained.is_empty() && pct_sum == 0.0 {
                    let wsum: f32 = unconstrained.iter().map(|&c| m.max[c]).sum();
                    for &c in &unconstrained {
                        let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / unconstrained.len() as f32 };
                        m.max[c] += extra * share;
                    }
                } else if pct_sum > 0.0 && pct_sum < 1.0 && !non_pct.is_empty() {
                    for &c in &all_cols {
                        if m.pct[c] > 0.0 {
                            m.max[c] += extra * m.pct[c];
                        }
                    }
                    let rest_extra = extra * (1.0 - pct_sum);
                    let wsum: f32 = non_pct.iter().map(|&c| m.max[c]).sum();
                    for &c in &non_pct {
                        let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / non_pct.len() as f32 };
                        m.max[c] += rest_extra * share;
                    }
                } else {
                    let wsum: f32 = all_cols.iter().map(|&c| m.max[c]).sum();
                    for &c in &all_cols {
                        let share = if wsum > 0.0 { m.max[c] / wsum } else { 1.0 / all_cols.len() as f32 };
                        m.max[c] += extra * share;
                    }
                }
            }
            for &c in &all_cols {
                m.max[c] = m.max[c].max(m.min[c]);
            }
        }
        // Percentages past 100% in all are cut back, left to right.
        let mut room = 1.0f32;
        for c in 0..n {
            m.max[c] = m.max[c].max(m.min[c]);
            if m.pct[c] > 0.0 {
                m.has_pct[c] = true;
            }
            m.pct[c] = m.pct[c].min(room);
            room -= m.pct[c];
            if m.pct[c] > 0.0 {
                m.fixed[c] = false;
            }
        }
        m
    }

    /// Lay out a table's rows in the columns given. Returns the height of
    /// the rows (with spacing) and the table's baseline: that of its first row.
    ///
    /// Columns and rows are laid out between grid lines. With separated
    /// borders, cells sit between the lines, with spacing around them; with
    /// collapsed borders, each border is centred on its grid line, so
    /// neighbouring cells draw their shared (resolved) border on top of
    /// each other (CSS 2.1 17.6.2).
    ///
    /// When the table has a height (`height`, given as `min_h` for the
    /// rows) taller than its rows need, the rows are laid out again, each
    /// made taller in proportion to its height.
    pub(crate) fn layout_table_rows(&mut self, t: &'b BlockBox, cols: &[f32], cx: f32, cy: f32, min_h: Option<f32>) -> (f32, Option<f32>, Option<f32>) {
        let Content::Blocks(rows) = &t.content else { return (0.0, None, None) };
        let collapse = t.style.border_collapse;
        let vspace = if collapse { 0.0 } else { t.style.border_spacing_v };
        let vis_rows = rows.iter().filter(|r| !row_collapsed(r)).count();
        let v_edges = if collapse {
            let e = outer_borders(t);
            if vis_rows == 0 { 0.0 } else { (e[0] + e[2]) / 2.0 }
        } else if vis_rows == 0 {
            0.0
        } else {
            vspace * (vis_rows + 1) as f32
        };
        let avail_rows_h = min_h.map(|m| (m - v_edges).max(0.0));
        let mark = self.mark();
        let (h, first_b, last_b, mut heights, mut rowspan_needs, any_pct_child) =
            self.table_rows_pass(t, cols, cx, cy, None, avail_rows_h, false);
        let mut changed_rows = false;
        // Distribute excess height from `rowspan > 1` cells (CSS Tables 3 §4.5):
        // auto-height spanned rows absorb excess first (proportionally to their
        // heights, or evenly if all 0); if all spanned rows have explicit heights,
        // the last visible spanned row absorbs the excess.
        rowspan_needs.sort_by_key(|&(first, last, _)| last.saturating_sub(first));
        for (first, last, req_h) in rowspan_needs {
            let last = last.min(rows.len().saturating_sub(1));
            if first > last {
                continue;
            }
            let vis_in_span: Vec<usize> = (first..=last).filter(|&r| !row_collapsed(&rows[r])).collect();
            if vis_in_span.is_empty() {
                continue;
            }
            let inner_v = vspace * vis_in_span.len().saturating_sub(1) as f32;
            let have: f32 = vis_in_span.iter().map(|&r| heights[r]).sum::<f32>() + inner_v;
            if req_h > have + 0.01 {
                let extra = req_h - have;
                let auto_rows: Vec<usize> = vis_in_span.iter().copied().filter(|&r| row_is_auto_height(&rows[r])).collect();
                if !auto_rows.is_empty() {
                    let sum: f32 = auto_rows.iter().map(|&r| heights[r]).sum();
                    for &r in &auto_rows {
                        heights[r] += if sum > 0.0 { extra * heights[r] / sum } else { extra / auto_rows.len() as f32 };
                    }
                } else if let Some(&last_vis) = vis_in_span.last() {
                    heights[last_vis] += extra;
                }
                changed_rows = true;
            }
        }
        let total_h = if vis_rows == 0 {
            0.0
        } else {
            heights.iter().sum::<f32>() + v_edges
        };
        if let Some(min) = min_h {
            if min > total_h + 0.5 && vis_rows > 0 {
                let extra = min - total_h;
                let vis_indices: Vec<usize> = (0..rows.len()).filter(|&ri| !row_collapsed(&rows[ri])).collect();
                let total: f32 = vis_indices.iter().map(|&ri| heights[ri]).sum();
                for &ri in &vis_indices {
                    heights[ri] += if total > 0.0 { extra * heights[ri] / total } else { extra / vis_indices.len() as f32 };
                }
                changed_rows = true;
            }
        }
        if changed_rows || (any_pct_child && total_h > 0.0) {
            self.rewind(mark);
            let (h2, first_b2, last_b2, _, _, _) =
                self.table_rows_pass(t, cols, cx, cy, Some(&heights), avail_rows_h, true);
            (h2, first_b2, last_b2)
        } else {
            (h, first_b, last_b)
        }
    }

    /// One pass of laying out a table's rows, with `floors` as the least
    /// height of each row. Also returns the heights the rows got, any
    /// `rowspan > 1` height requirements, and whether any cell has a
    /// percentage-height child.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn table_rows_pass(
        &mut self,
        t: &'b BlockBox,
        cols: &[f32],
        cx: f32,
        cy: f32,
        floors: Option<&[f32]>,
        avail_rows_h: Option<f32>,
        final_pass: bool,
    ) -> (f32, Option<f32>, Option<f32>, Vec<f32>, Vec<(usize, usize, f32)>, bool) {
        let Content::Blocks(rows) = &t.content else { return (0.0, None, None, Vec::new(), Vec::new(), false) };
        let (column_styles, column_nodes, group_nodes, empty_groups): (
            &[[Option<Rc<ComputedStyle>>; 2]],
            &[[Option<slop_html::NodeId>; 2]],
            &[Option<slop_html::NodeId>],
            &[(slop_html::NodeId, usize)],
        ) = match &t.kind {
            Kind::Table { column_styles, column_nodes, group_nodes, empty_groups, .. } => {
                (column_styles, column_nodes, group_nodes, empty_groups)
            }
            _ => (&[], &[], &[], &[]),
        };
        let mut heights = Vec::with_capacity(rows.len());
        let mut rowspan_needs: Vec<(usize, usize, f32)> = Vec::new();
        let mut any_pct_child = false;
        let collapse = t.style.border_collapse;
        let spacing = if collapse { 0.0 } else { t.style.border_spacing };
        let vspace = if collapse { 0.0 } else { t.style.border_spacing_v };
        let outer = if collapse { outer_borders(t).map(|w| w / 2.0) } else { [vspace, spacing, vspace, spacing] };
        // How much of each of a cell's borders lies outside its grid lines.
        let half = |cell: &BlockBox| if collapse { cell.style.border_width.map(|w| w / 2.0) } else { [0.0; 4] };
        let n = cols.len();
        let empty = empty_columns(t);
        let collapsed_col: Vec<bool> = (0..n)
            .map(|c| col_collapsed(column_styles, c) || empty.get(c).copied().unwrap_or(false))
            .collect();
        let collapsed_row: Vec<bool> = rows.iter().map(row_collapsed).collect();
        let vis_cols = collapsed_col.iter().filter(|&&c| !c).count();
        let vis_rows = collapsed_row.iter().filter(|&&r| !r).count();
        let rtl = t.style.direction.is_rtl();
        let (start_outer, end_outer) = if rtl { (outer[1], outer[3]) } else { (outer[3], outer[1]) };
        // Pre-collapse column lines (for measuring collapsed columns so row heights stay intact).
        let mut raw_colx = Vec::with_capacity(n + 1);
        raw_colx.push(cx + start_outer);
        for (c, w) in cols.iter().enumerate() {
            raw_colx.push(raw_colx[c] + w + spacing);
        }
        // Post-collapse left line of each column; a cell ending before column `e` ends at
        // colx[e] - spacing.
        let mut colx = Vec::with_capacity(n + 1);
        if vis_cols == 0 {
            colx.resize(n + 1, cx);
        } else {
            colx.push(cx + start_outer);
            for (c, w) in cols.iter().enumerate() {
                let next = if collapsed_col[c] { colx[c] } else { colx[c] + w + spacing };
                colx.push(next);
            }
        }
        // Cells are mirrored around the middle of the table's content box.
        let mirror = if vis_cols > 0 { cx + colx[n] - spacing + end_outer } else { cx };
        // Top line of each row.
        let mut rowy = vec![if vis_rows > 0 { cy + outer[0] } else { cy }];
        let mut pending: Vec<Placed<'b>> = Vec::new();
        let mut first_baseline = None;
        let mut last_baseline = None;
        let mut image_layers: Vec<(usize, Layer)> = Vec::new();
        let table_w = if vis_cols > 0 { (colx[n] - spacing - colx[0]).max(0.0) } else { 0.0 };
        let table_x = if rtl && vis_cols > 0 { mirror - (colx[n] - spacing) } else { colx[0] };
        let rel_offset = |st: &ComputedStyle| -> (f32, f32) {
            if st.position != slop_style::Position::Relative {
                return (0.0, 0.0);
            }
            let dx = st.left.resolve(table_w).or_else(|| st.right.resolve(table_w).map(|r| -r)).unwrap_or(0.0);
            let vertical = |v: &Size| match v {
                Size::Len(l) if l.has_percentage() => None,
                Size::Len(l) => Some(l.resolve(0.0)),
                Size::Auto => None,
            };
            let dy = vertical(&st.top).or_else(|| vertical(&st.bottom).map(|b| -b)).unwrap_or(0.0);
            (dx, dy)
        };
        let group_id_of = |ri: usize| match &rows[ri].kind {
            Kind::Row { group } => group.as_ref().map(|g| Rc::as_ptr(g) as usize),
            _ => None,
        };
        let mut row_shifts: Vec<(f32, f32)> = Vec::with_capacity(rows.len());
        let mut group_shifts: Vec<(f32, f32)> = Vec::with_capacity(rows.len());
        // Active positioned row-group (tbody/thead/tfoot): (group_id, y0, dx, dy, outer_stack, sticky).
        #[allow(clippy::type_complexity)]
        let mut active_group_cb: Option<(usize, f32, f32, f32, (std::sync::Arc<Vec<(i32, u32)>>, bool), Option<(usize, crate::Mark)>)> = None;
        // Active row-group geometry box: (group_node, box_idx, y0).
        let mut active_group_box: Option<(slop_html::NodeId, usize, f32)> = None;
        let mut last_vis_bottom = rowy[0];
        let mut prev_row_y: Option<f32> = None;
        let mut prev_row_bottom: f32 = rowy[0];
        let mut prev_row_ba: u8 = 0;
        let mut active_frag_group: Option<(usize, f32, bool, u8)> = None;
        let mut frag_header: Option<(usize, usize, f32, f32)> = None;
        let mut frag_header_done = false;
        let mut frag_footer: Option<(usize, usize, f32, f32)> = None;
        for (ri, row) in rows.iter().enumerate() {
            let row_item_start = self.items.len();
            let cells: &'b [BlockBox] = match &row.content {
                Content::Blocks(cells) => cells,
                Content::Inline(_) => &[],
            };
            let y = rowy[ri];
            let row_is_collapsed = collapsed_row[ri];
            // The row group's and the row's backgrounds show behind each of
            // the row's cells (CSS 2.1 17.5.1).
            let group = match &row.kind {
                Kind::Row { group } => group.as_deref(),
                _ => None,
            };
            let gid = group_id_of(ri);
            let group_node = group_nodes.get(ri).copied().flatten();
            let (gdx, gdy) = group.map(rel_offset).unwrap_or((0.0, 0.0));
            let (rdx, rdy) = rel_offset(&row.style);
            group_shifts.push((gdx, gdy));
            row_shifts.push((gdx + rdx, gdy + rdy));
            let emit = self.measuring == 0;
            if emit {
                if let Some(gn) = group_node {
                    if active_group_box.as_ref().map(|a| a.0) != Some(gn) {
                        let g_hit = group.is_some_and(|g| g.visible && !g.collapsed && g.pointer_events && !g.inert);
                        self.push_box(table_x + gdx, y + gdy, table_w, 0.0, gn, g_hit);
                        active_group_box = Some((gn, self.boxes.len() - 1, y));
                    }
                }
            }
            let row_box_idx = if emit {
                row.node.map(|rn| {
                    let r_hit = !row_is_collapsed && row.style.visible && row.style.pointer_events && !row.style.inert;
                    self.push_box(table_x + gdx + rdx, y + gdy + rdy, table_w, 0.0, rn, r_hit);
                    self.boxes.len() - 1
                })
            } else {
                None
            };
            // Push a positioned layer and containing block for a positioned row group
            // (CSS Position 3 §2.1 & CSS 2.1 Appendix E: tbody/thead/tfoot with position: relative/sticky).
            if emit {
                if let (Some(id), Some(g)) = (gid, group) {
                    let is_pos = g.is_positioned() || g.has_transform() || g.perspective.is_some() || g.will_change_abspos_cb;
                    if is_pos && active_group_cb.as_ref().map(|a| a.0) != Some(id) {
                        let gstart = self.mark();
                        let z = g.z_index.unwrap_or(0);
                        let is_ctx = g.position == slop_style::Position::Sticky || g.z_index.is_some() || g.has_transform() || g.perspective.is_some() || g.preserve_3d || g.will_change_stacking_context || (g.will_change_z_index && g.is_positioned());
                        let fallback = self.next_order();
                        let order = self.layer_order(row.node, fallback);
                        self.items.push(DisplayItem::PushLayer { z, order, transform: None, escapes: false, context: is_ctx, fixed: false });
                        let outer_stack = self.enter_layer(z, row.node, is_ctx);
                        let group_sticky = self.sticky_insets(g).map(|(top, bottom, left, right)| {
                            self.items.push(DisplayItem::PushSticky {
                                box_rect: [table_x, y, table_w, 0.0],
                                cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                                top,
                                bottom,
                                left,
                                right,
                                rtl,
                            });
                            let pi = self.items.len() - 1;
                            self.stickies.push((pi, self.depth, [0.0; 4]));
                            (pi, gstart)
                        });
                        self.positioned.push(Vec::new());
                        active_group_cb = Some((id, y, gdx, gdy, outer_stack, group_sticky));
                    }
                }
            }
            let row_cb_active = emit && !row_is_collapsed && (row.style.is_positioned() || row.style.has_transform() || row.style.perspective.is_some() || row.style.will_change_abspos_cb);
            let mut row_sticky: Option<(usize, crate::Mark)> = None;
            let row_outer_stack = if row_cb_active {
                let rstart = self.mark();
                let z = row.style.z_index.unwrap_or(0);
                let is_ctx = row.style.position == slop_style::Position::Sticky || row.style.z_index.is_some() || row.style.has_transform() || row.style.perspective.is_some() || row.style.preserve_3d || row.style.will_change_stacking_context || (row.style.will_change_z_index && row.style.is_positioned());
                let fallback = self.next_order();
                let order = self.layer_order(row.node, fallback);
                self.items.push(DisplayItem::PushLayer { z, order, transform: None, escapes: false, context: is_ctx, fixed: false });
                let outer = self.enter_layer(z, row.node, is_ctx);
                row_sticky = self.sticky_insets(&row.style).map(|(top, bottom, left, right)| {
                    self.items.push(DisplayItem::PushSticky {
                        box_rect: [table_x, y, table_w, 0.0],
                        cb_rect: [0.0, 0.0, f32::INFINITY, f32::INFINITY],
                        top,
                        bottom,
                        left,
                        right,
                        rtl,
                    });
                    let pi = self.items.len() - 1;
                    self.stickies.push((pi, self.depth, [0.0; 4]));
                    (pi, rstart)
                });
                self.positioned.push(Vec::new());
                Some(outer)
            } else {
                None
            };
            let mut row_h: f32 = if row_is_collapsed {
                0.0
            } else {
                let own_h = match &row.style.height {
                    Size::Len(l) if l.has_percentage() => avail_rows_h.map_or(0.0, |ah| l.resolve(ah).max(0.0)),
                    Size::Len(l) => l.resolve(0.0).max(0.0),
                    Size::Auto => 0.0,
                };
                own_h.max(floors.and_then(|f| f.get(ri).copied()).unwrap_or(0.0))
            };
            let first_new = pending.len();
            for cell in cells {
                let Kind::Cell { colspan, rowspan, col } = cell.kind else { continue };
                if col >= n {
                    continue;
                }
                let end = (col + colspan).min(n);
                let last_ri = (ri + rowspan.max(1) - 1).min(rows.len().saturating_sub(1));
                let all_cols_collapsed = (col..end).all(|c| collapsed_col[c]);
                let all_rows_collapsed = (ri..=last_ri).all(|r| collapsed_row[r]);
                let cell_suppressed = all_cols_collapsed || all_rows_collapsed;
                let hide_empty = !collapse && cell.style.empty_cells_hide && is_empty_cell(cell);
                let h = half(cell);
                let (bg_x, bg_w, x, w) = if all_cols_collapsed {
                    let gx = raw_colx[col];
                    let gw = (raw_colx[end] - spacing - gx).max(0.0);
                    let rx = gx - h[3];
                    let rw = (gw + h[3] + h[1]).max(0.0);
                    (gx, gw, rx, rw)
                } else {
                    let gx0 = colx[col];
                    let gw = (colx[end] - spacing - gx0).max(0.0);
                    let gx = if rtl { mirror - gx0 - gw } else { gx0 };
                    let x0 = gx - h[3];
                    let w0 = (gw + h[3] + h[1]).max(0.0);
                    (gx, gw, x0, w0)
                };
                let top = y - h[0];
                // Below the row group's and row's: the column group's and
                // column's (CSS 2.1 17.5.1). Painted within the cell's grid
                // area (inset from collapsed borders) and clipped per column
                // slice for spanning cells.
                let mut bg = Vec::new();
                if emit && !cell_suppressed && !hide_empty {
                    for c in col..end {
                        if collapsed_col[c] {
                            continue;
                        }
                        let cgx0 = colx[c];
                        let cgw = (colx[c + 1] - spacing - cgx0).max(0.0);
                        let cgx = if rtl { mirror - cgx0 - cgw } else { cgx0 };
                        if let Some([g, cs]) = column_styles.get(c) {
                            let col_layers = [
                                g.as_deref().map(|s| (s, Layer::ColumnGroup(c))),
                                cs.as_deref().map(|s| (s, Layer::Column(c))),
                            ];
                            for (s, layer) in col_layers.into_iter().flatten().filter(|(s, _)| s.visible && s.mask.is_empty()) {
                                if s.background_color.is_visible() {
                                    bg.push((self.items.len(), 0.0, 0.0));
                                    self.items.push(DisplayItem::Rect { x: cgx, y, w: cgw, h: 0.0, color: rgb(s.background_color), alpha: alpha(s.background_color, s.paint_opacity), node: None });
                                }
                                if s.background.iter().any(|l| !matches!(l.image, slop_style::BgImage::None)) {
                                    bg.push((self.items.len(), 0.0, 0.0));
                                    image_layers.push((self.items.len(), layer));
                                    let paint = [cgx, y, cgw, 0.0];
                                    self.items.push(DisplayItem::Backgrounds { paint, area: paint, radii: [0.0; 4], layers: s.background.clone(), opacity: s.paint_opacity, node: u32::MAX, items: Vec::new(), mask: None, edges: [[0.0; 4]; 2] });
                                }
                            }
                        }
                    }
                    let mut row_layers: Vec<(&ComputedStyle, Layer)> = Vec::new();
                    if let Some(g) = group {
                        row_layers.push((g, Layer::RowGroup(ri)));
                    }
                    row_layers.push((&row.style, Layer::Row(ri)));
                    // Colours and images, given their heights when the rows are done.
                    for (s, layer) in row_layers.into_iter().filter(|(s, _)| s.visible && s.mask.is_empty()) {
                        let shift = match layer {
                            Layer::RowGroup(_) => (gdx, gdy),
                            Layer::Row(_) => (gdx + rdx, gdy + rdy),
                            _ => (0.0, 0.0),
                        };
                        if s.background_color.is_visible() {
                            bg.push((self.items.len(), shift.0, shift.1));
                            self.items.push(DisplayItem::Rect { x: bg_x, y, w: bg_w, h: 0.0, color: rgb(s.background_color), alpha: alpha(s.background_color, s.paint_opacity), node: None });
                        }
                        if s.background.iter().any(|l| !matches!(l.image, slop_style::BgImage::None)) {
                            bg.push((self.items.len(), shift.0, shift.1));
                            image_layers.push((self.items.len(), layer));
                            let paint = [bg_x, y, bg_w, 0.0];
                            self.items.push(DisplayItem::Backgrounds { paint, area: paint, radii: [0.0; 4], layers: s.background.clone(), opacity: s.paint_opacity, node: u32::MAX, items: Vec::new(), mask: None, edges: [[0.0; 4]; 2] });
                        }
                    }
                }
                let cell_has_pct = has_pct_height_child(cell);
                let row_definite_h = match &row.style.height {
                    Size::Len(l) => !l.has_percentage() || avail_rows_h.is_some(),
                    _ => false,
                };
                let cell_definite_non_pct = matches!(&cell.style.height, Size::Len(l) if !l.has_percentage());
                let can_force_cell_h = !cell_definite_non_pct && (avail_rows_h.is_some() || row_definite_h);
                if cell_has_pct && can_force_cell_h && !cell_suppressed {
                    any_pct_child = true;
                }
                let forced_cell_h = if final_pass && !cell_suppressed && cell_has_pct && can_force_cell_h {
                    floors.and_then(|fl| {
                        let vis_in_span = (ri..=last_ri).filter(|&r| !collapsed_row[r]).count();
                        let span_inner_v = vspace * vis_in_span.saturating_sub(1) as f32;
                        let span_h = (ri..=last_ri).map(|r| fl.get(r).copied().unwrap_or(0.0)).sum::<f32>() + span_inner_v + h[0] + h[2];
                        (span_h > 0.0).then_some(span_h)
                    })
                } else {
                    None
                };
                if !row_is_collapsed && rowspan <= 1 {
                    if let (Some(ah), Size::Len(l)) = (avail_rows_h, &cell.style.height) {
                        if l.has_percentage() {
                            let vb = cell.style.padding[0].resolve(w) + cell.style.padding[2].resolve(w) + cell.style.border_width[0] + cell.style.border_width[2];
                            let pct_h = l.resolve(ah).max(0.0) + if cell.style.border_box { 0.0 } else { vb };
                            row_h = row_h.max(pct_h - h[0] - h[2]);
                        }
                    }
                }
                let start = self.mark();
                if cell_suppressed {
                    self.measuring += 1;
                }
                let r = self.layout_block(
                    cell,
                    Place { x, y: top, cw: w, forced_width: Some(w), forced_height: forced_cell_h, bfc: true, ..Place::default() },
                );
                if cell_suppressed {
                    self.measuring -= 1;
                }
                if !row_is_collapsed && rowspan <= 1 {
                    row_h = row_h.max(r.height - h[0] - h[2]);
                }
                pending.push(Placed {
                    cell,
                    r,
                    start,
                    end: self.mark(),
                    first: ri,
                    last: last_ri,
                    bg,
                    dy: 0.0,
                    top,
                    half_top: h[0],
                    half_bottom: h[2],
                    rel_dx: gdx + rdx,
                    rel_dy: gdy + rdy,
                    suppressed: cell_suppressed,
                });
            }
            // Baseline-aligned cells line up their first lines on the row's
            // baseline, which may make the row taller (CSS 2.1 17.5.3).
            let placed = &mut pending[first_new..];
            let baseline = if row_is_collapsed {
                None
            } else {
                placed.iter().filter(|p| !p.suppressed && aligns_baseline(p.cell)).map(|p| cell_baseline(p, y)).reduce(f32::max)
            };
            if let Some(b) = baseline {
                for p in placed.iter_mut().filter(|p| !p.suppressed && aligns_baseline(p.cell)) {
                    p.dy = b - cell_baseline(p, y);
                    if p.first == p.last {
                        row_h = row_h.max(p.top + p.dy + p.r.content_height.min(p.r.height) - p.half_bottom - y);
                    }
                }
            }
            // Record height requirements of `rowspan > 1` cells ending here.
            for p in pending.iter().filter(|p| p.last == ri && p.first < ri) {
                let req = (p.r.height + p.dy - p.half_top - p.half_bottom).max(0.0);
                rowspan_needs.push((p.first, p.last, req));
                if final_pass && !row_is_collapsed {
                    row_h = row_h.max(p.top + p.dy + p.r.height - p.half_bottom - y);
                }
            }
            let bottom = y + row_h;
            if !row_is_collapsed {
                last_vis_bottom = bottom;
            }
            if let Some(bidx) = row_box_idx {
                self.boxes[bidx].h = row_h;
            }
            let last_row = ri + 1 == rows.len();
            // Compute the row's exported baseline (CSS Tables 3 / CSSWG #7655):
            // baseline of baseline-aligned cells if any, otherwise the maximum
            // baseline of all cells in the row (using bottom content edge after
            // stretching to `row_h` for empty cells).
            let mut row_baseline: Option<f32> = baseline.map(|b| y + b);
            let mut i = 0;
            while i < pending.len() {
                if pending[i].last != ri && !last_row {
                    i += 1;
                    continue;
                }
                let mut p = pending.remove(i);
                if p.suppressed {
                    continue;
                }
                let cell_bottom = if row_is_collapsed { last_vis_bottom } else { bottom };
                let h = (cell_bottom + p.half_bottom - p.top).max(0.0);
                // The content is aligned, not the box: a cell's own
                // height only makes its row taller.
                let content = p.r.content_height.min(p.r.height);
                let dy = if !p.cell.style.align_content_normal {
                    let cs = &p.cell.style;
                    let free = h - content;
                    let free = if !cs.align_content_unsafe { free.max(0.0) } else { free };
                    if cs.align_content_baseline == 1 {
                        p.dy
                    } else if cs.align_content_baseline == 2 {
                        free
                    } else {
                        match cs.align_content {
                            slop_style::ContentAlign::Center
                            | slop_style::ContentAlign::SpaceAround
                            | slop_style::ContentAlign::SpaceEvenly => free * 0.5,
                            slop_style::ContentAlign::End => free,
                            slop_style::ContentAlign::Start
                            | slop_style::ContentAlign::Stretch
                            | slop_style::ContentAlign::SpaceBetween => 0.0,
                        }
                    }
                } else {
                    match p.cell.style.vertical_align {
                        VerticalAlign::Middle => ((h - content) / 2.0).max(0.0),
                        VerticalAlign::Bottom => (h - content).max(0.0),
                        VerticalAlign::Baseline | VerticalAlign::TextTop | VerticalAlign::TextBottom | VerticalAlign::Raise(_) => p.dy,
                        VerticalAlign::Top => 0.0,
                    }
                };
                if dy.abs() > 0.001 {
                    self.translate(p.start, p.end, 0.0, dy);
                    self.shift_box(&p.r, -dy);
                }
                if baseline.is_none() && p.first == ri {
                    if let Some(b) = p.r.first_baseline {
                        let cb = b + dy;
                        row_baseline = Some(row_baseline.map_or(cb, |cur| cur.max(cb)));
                    }
                }
                // Cell backgrounds and borders fill the whole height of their rows.
                self.set_height(&mut p.r, h);
                let bg_h = (cell_bottom - (p.top + p.half_top)).max(0.0);
                for &(bi, bdx, bdy) in &p.bg {
                    match &mut self.items[bi] {
                        DisplayItem::Backgrounds { paint, .. } => paint[3] = bg_h,
                        item => item.set_height(bg_h),
                    }
                    if bdx != 0.0 || bdy != 0.0 {
                        self.items[bi].translate(bdx, bdy);
                    }
                }
                if p.rel_dx != 0.0 || p.rel_dy != 0.0 {
                    self.translate(p.start, p.end, p.rel_dx, p.rel_dy);
                }
            }
            if !row_is_collapsed && first_baseline.is_none() {
                first_baseline = row_baseline;
            }
            if !row_is_collapsed {
                last_baseline = row_baseline;
            }
            if let Some(outer) = row_outer_stack {
                let row_pending = self.positioned.pop().unwrap_or_default();
                let row_cb = crate::block::Rect { x: table_x + gdx + rdx, y: y + gdy + rdy, w: table_w, h: row_h };
                self.layout_pending_with_persp(row_pending, row_cb, false, None, None, row.style.direction.is_rtl());
                if let Some((pi, rstart)) = row_sticky.take() {
                    if let Some(DisplayItem::PushSticky { box_rect, .. }) = self.items.get_mut(pi) {
                        box_rect[3] = row_h;
                    }
                    self.items.push(DisplayItem::PopSticky);
                    let pop_idx = self.items.len() - 1;
                    self.sticky_areas.push(crate::StickyRecord {
                        node: row.node,
                        item_start: rstart.items,
                        push_idx: pi,
                        pop_idx,
                        links: rstart.links..self.links.len(),
                        boxes: rstart.boxes..self.boxes.len(),
                    });
                }
                self.leave_layer(outer);
                self.items.push(DisplayItem::PopLayer);
            }
            let next_group_node = if last_row { None } else { group_nodes.get(ri + 1).copied().flatten() };
            if active_group_box.as_ref().is_some_and(|a| next_group_node != Some(a.0)) {
                if let Some((_, bidx, gy0)) = active_group_box.take() {
                    self.boxes[bidx].h = (bottom - gy0).max(0.0);
                }
            }
            let next_gid = if last_row { None } else { group_id_of(ri + 1) };
            if active_group_cb.as_ref().is_some_and(|a| next_gid != Some(a.0)) {
                if let Some((_, gy0, agdx, agdy, outer, group_sticky)) = active_group_cb.take() {
                    let grp_pending = self.positioned.pop().unwrap_or_default();
                    let grp_cb = crate::block::Rect { x: table_x + agdx, y: gy0 + agdy, w: table_w, h: (bottom - gy0).max(0.0) };
                    self.layout_pending_with_persp(grp_pending, grp_cb, false, None, None, group.is_some_and(|g| g.direction.is_rtl()));
                    if let Some((pi, gstart)) = group_sticky {
                        if let Some(DisplayItem::PushSticky { box_rect, .. }) = self.items.get_mut(pi) {
                            box_rect[3] = (bottom - gy0).max(0.0);
                        }
                        self.items.push(DisplayItem::PopSticky);
                        let pop_idx = self.items.len() - 1;
                        self.sticky_areas.push(crate::StickyRecord {
                            node: group_nodes.get(ri).copied().flatten(),
                            item_start: gstart.items,
                            push_idx: pi,
                            pop_idx,
                            links: gstart.links..self.links.len(),
                            boxes: gstart.boxes..self.boxes.len(),
                        });
                    }
                    self.leave_layer(outer);
                    self.items.push(DisplayItem::PopLayer);
                }
            }
            if self.multicol_collecting && emit && !row_is_collapsed {
                let mut row_bb = row.style.break_before;
                let mut row_ba = row.style.break_after;
                let mut row_avoid_inside = crate::block::is_avoid_col_break(row.style.break_inside);
                if gid != active_frag_group.map(|g| g.0) {
                    if let Some((_, gy0, g_avoid, g_ba)) = active_frag_group.take() {
                        if g_avoid && prev_row_bottom > gy0 {
                            self.multicol_avoid.push((gy0, prev_row_bottom));
                        }
                        prev_row_ba = crate::block::combine_break_values(prev_row_ba, g_ba);
                        if crate::block::is_forced_col_break(g_ba) {
                            self.multicol_forced_breaks.push(prev_row_bottom);
                        }
                    }
                    if let (Some(id), Some(g)) = (gid, group) {
                        row_bb = crate::block::combine_break_values(row_bb, g.break_before);
                        active_frag_group = Some((id, y, crate::block::is_avoid_col_break(g.break_inside), g.break_after));
                    }
                }
                for cell in cells {
                    row_bb = crate::block::combine_break_values(row_bb, crate::block::effective_break_before(cell));
                    row_ba = crate::block::combine_break_values(row_ba, crate::block::effective_break_after(cell));
                    if crate::block::is_avoid_col_break(cell.style.break_inside) {
                        row_avoid_inside = true;
                    }
                }
                if crate::block::is_forced_col_break(row_bb) && (ri > 0 || y > cy + 0.5) {
                    self.multicol_forced_breaks.push(y);
                }
                if row_avoid_inside {
                    self.multicol_avoid.push((y, bottom));
                }
                if (crate::block::is_avoid_col_break(prev_row_ba) || crate::block::is_avoid_col_break(row_bb))
                    && !crate::block::is_forced_col_break(row_bb)
                {
                    if let Some(py) = prev_row_y {
                        self.multicol_avoid.push((py, bottom));
                    }
                }
                if crate::block::is_forced_col_break(row_ba) {
                    self.multicol_forced_breaks.push(bottom);
                }
                let row_item_end = self.items.len();
                let is_hdr = group.is_some_and(|g| g.table_group_kind == 1)
                    || group_node.is_some_and(|gn| self.doc.element(gn).is_some_and(|e| e.is_html("thead")));
                let is_ftr = group.is_some_and(|g| g.table_group_kind == 2)
                    || group_node.is_some_and(|gn| self.doc.element(gn).is_some_and(|e| e.is_html("tfoot")));
                if is_hdr && !frag_header_done {
                    match &mut frag_header {
                        Some((_, e, _, hy1)) => {
                            *e = row_item_end;
                            *hy1 = bottom + vspace;
                        }
                        None => frag_header = Some((row_item_start, row_item_end, y, bottom + vspace)),
                    }
                } else if frag_header.is_some() {
                    frag_header_done = true;
                }
                if is_ftr {
                    match &mut frag_footer {
                        Some((_, e, _, fy1)) => {
                            *e = row_item_end;
                            *fy1 = bottom;
                        }
                        None => frag_footer = Some((row_item_start, row_item_end, (y - vspace).max(cy), bottom)),
                    }
                }
                prev_row_y = Some(y);
                prev_row_bottom = bottom;
                prev_row_ba = row_ba;
            }
            heights.push(row_h);
            rowy.push(if row_is_collapsed { y } else { bottom + vspace });
        }
        if let Some((_, gy0, g_avoid, _)) = active_frag_group.take() {
            if g_avoid && last_vis_bottom > gy0 {
                self.multicol_avoid.push((gy0, last_vis_bottom));
            }
        }
        if self.multicol_collecting && self.measuring == 0 && (frag_header.is_some() || frag_footer.is_some()) {
            self.multicol_table_repeats.push(crate::FragTableRepeat {
                table_y0: cy,
                table_y1: last_vis_bottom + outer[2],
                header: frag_header,
                footer: frag_footer,
            });
        }
        // Background images of rows, row groups, columns and column groups
        // are positioned in those boxes, and show in their cells.
        let group_of = |ri: usize| match &rows[ri].kind {
            Kind::Row { group } => group.as_ref().map(|g| Rc::as_ptr(g) as usize),
            _ => None,
        };
        let same_group = |a: usize, b: usize| match (&column_styles[a][0], &column_styles[b][0]) {
            (Some(x), Some(y)) => Rc::ptr_eq(x, y),
            _ => false,
        };
        let last_row = rows.len().saturating_sub(1);
        for (bi, layer) in image_layers {
            let ((c0, c1), (r0, r1)) = match layer {
                Layer::Row(ri) => ((0, n.max(1) - 1), (ri, ri)),
                Layer::RowGroup(ri) => {
                    let id = group_of(ri);
                    let (mut a, mut b) = (ri, ri);
                    while a > 0 && group_of(a - 1) == id {
                        a -= 1;
                    }
                    while b < last_row && group_of(b + 1) == id {
                        b += 1;
                    }
                    ((0, n.max(1) - 1), (a, b))
                }
                Layer::Column(c) => ((c, c), (0, last_row)),
                Layer::ColumnGroup(c) => {
                    let (mut a, mut b) = (c, c);
                    while a > 0 && same_group(a - 1, c) {
                        a -= 1;
                    }
                    while b + 1 < column_styles.len().min(n) && same_group(b + 1, c) {
                        b += 1;
                    }
                    ((a, b), (0, last_row))
                }
            };
            let (Some(&x0), Some(&x1), Some(&y0), Some(&y1)) = (colx.get(c0), colx.get(c1 + 1), rowy.get(r0), rowy.get(r1 + 1)) else { continue };
            let (x1, y1) = (x1 - spacing, y1 - vspace);
            let x0 = if rtl { mirror - x1 } else { x0 };
            let (adx, ady) = match layer {
                Layer::Row(ri) => row_shifts.get(ri).copied().unwrap_or((0.0, 0.0)),
                Layer::RowGroup(ri) => group_shifts.get(ri).copied().unwrap_or((0.0, 0.0)),
                _ => (0.0, 0.0),
            };
            let area = [x0 + adx, y0 + ady, (x1 - colx[c0]).max(0.0), (y1 - y0).max(0.0)];
            let DisplayItem::Backgrounds { paint, radii, .. } = &self.items[bi] else { continue };
            let (paint, radii) = (*paint, *radii);
            self.refill_backgrounds(bi, paint, area, radii);
        }
        if self.measuring == 0 {
            let grid_y0 = rowy[0];
            let grid_h = if vis_rows > 0 { (last_vis_bottom - grid_y0).max(0.0) } else { 0.0 };
            for &(gn, row_idx) in empty_groups {
                let ey = rowy.get(row_idx).copied().unwrap_or(last_vis_bottom);
                self.push_box(table_x, ey, 0.0, 0.0, gn, false);
            }
            // Emit `<colgroup>` (slot 0) and `<col>` (slot 1) geometry boxes
            // (CSS Tables 3 §4.7 / CSSOM View `offsetWidth` & `offsetHeight`).
            for slot in 0..2 {
                let limit = column_nodes.len().min(n);
                let mut ci = 0;
                while ci < limit {
                    let Some(node) = column_nodes[ci][slot] else {
                        ci += 1;
                        continue;
                    };
                    let start_c = ci;
                    while ci < limit && column_nodes[ci][slot] == Some(node) {
                        ci += 1;
                    }
                    let end_c = ci;
                    let raw_x0 = colx[start_c];
                    let raw_x1 = if colx[end_c] > raw_x0 { colx[end_c] - spacing } else { raw_x0 };
                    let cw_box = (raw_x1 - raw_x0).max(0.0);
                    let gx = if rtl { mirror - raw_x0 - cw_box } else { raw_x0 };
                    self.push_box(gx, grid_y0, cw_box, grid_h, node, false);
                }
            }
        }
        if vis_rows == 0 {
            return (0.0, None, None, heights, rowspan_needs, any_pct_child);
        }
        let end = rowy.last().copied().unwrap_or(cy) - vspace + outer[2];
        (end - cy, first_baseline, last_baseline, heights, rowspan_needs, any_pct_child)
    }
}

/// Whether a table cell is empty for `empty-cells: hide` (CSS 2.1 §17.6.1.1).
pub(crate) fn is_empty_cell(cell: &BlockBox) -> bool {
    if !cell.style.visible {
        return true;
    }
    match &cell.content {
        Content::Blocks(children) => children.iter().all(|c| c.style.is_out_of_flow() || !c.style.visible),
        Content::Inline(items) => items.iter().all(|item| match item {
            crate::boxes::Item::Text { text, style, .. } => {
                !style.visible || (style.white_space.collapses_spaces() && text.trim().is_empty())
            }
            crate::boxes::Item::Abs(_)
            | crate::boxes::Item::Bidi(_)
            | crate::boxes::Item::FirstLine(_)
            | crate::boxes::Item::Close(_) => true,
            crate::boxes::Item::Open(_, style, _) => !style.visible,
            crate::boxes::Item::Replaced(r) => !r.style.visible,
            crate::boxes::Item::Box(b) | crate::boxes::Item::Float(b) => !b.style.visible,
            crate::boxes::Item::Gap(_) | crate::boxes::Item::Break(_) => false,
        }),
    }
}

/// Whether a table row is collapsed via `visibility: collapse` on itself or its row group.
fn row_collapsed(row: &BlockBox) -> bool {
    row.style.collapsed || matches!(&row.kind, Kind::Row { group: Some(g) } if g.collapsed)
}

/// Whether column `c` is collapsed via `visibility: collapse` on its `<col>` or `<colgroup>`.
fn col_collapsed(column_styles: &[[Option<Rc<ComputedStyle>>; 2]], c: usize) -> bool {
    column_styles.get(c).is_some_and(|[g, col]| {
        g.as_ref().is_some_and(|s| s.collapsed) || col.as_ref().is_some_and(|s| s.collapsed)
    })
}

/// Effective definite non-percentage width of column `c` from its `<col>` or `<colgroup>`
/// style, applying non-percentage `max-width` and `min-width` (`min-width` wins;
/// percentage `min-width`/`max-width` are ignored on columns per CSS Tables 3 §4.4).
fn col_definite_width(column_styles: &[[Option<Rc<ComputedStyle>>; 2]], c: usize) -> Option<f32> {
    let [grp, col] = column_styles.get(c)?;
    let resolve_style = |s: &ComputedStyle| -> Option<f32> {
        let w = match &s.width {
            Size::Len(l) if !l.has_percentage() => Some(l.resolve(0.0).max(0.0)),
            _ => None,
        };
        let min_w = (!s.min_width_auto && !s.min_width.has_percentage()).then(|| s.min_width.resolve(0.0).max(0.0));
        let max_w = match &s.max_width {
            Size::Len(l) if !l.has_percentage() => Some(l.resolve(0.0).max(0.0)),
            _ => None,
        };
        if w.is_none() && min_w.is_none() {
            return None;
        }
        let mut v = w.unwrap_or(0.0);
        if let Some(mx) = max_w {
            v = v.min(mx);
        }
        if let Some(mn) = min_w {
            v = v.max(mn);
        }
        Some(v)
    };
    col.as_deref().and_then(resolve_style).or_else(|| grp.as_deref().and_then(resolve_style))
}

/// Whether column `c` has a non-percentage `max-width: 0` (with no positive `min-width`).
fn col_max_width_is_zero(column_styles: &[[Option<Rc<ComputedStyle>>; 2]], c: usize) -> bool {
    let Some([grp, col]) = column_styles.get(c) else { return false };
    let check = |s: &ComputedStyle| -> bool {
        let max_zero = matches!(&s.max_width, Size::Len(l) if !l.has_percentage() && l.resolve(0.0) <= 0.0);
        let min_pos = !s.min_width_auto && !s.min_width.has_percentage() && s.min_width.resolve(0.0) > 0.0;
        max_zero && !min_pos
    };
    col.as_deref().is_some_and(check) || (col.is_none() && grp.as_deref().is_some_and(check))
}

/// Columns with no originating cells and no definite non-zero `<col>` width,
/// merged out in automatic table layout (CSS Tables 3 §4.4).
fn empty_columns(t: &BlockBox) -> Vec<bool> {
    let (Kind::Table { ncols, column_styles, .. }, Content::Blocks(rows)) = (&t.kind, &t.content) else {
        return Vec::new();
    };
    let n = *ncols;
    if fixed_layout(t) || n == 0 {
        return vec![false; n];
    }
    let mut has_origin = vec![false; n];
    for row in rows {
        let Content::Blocks(cells) = &row.content else { continue };
        for c in cells {
            if let Kind::Cell { col, .. } = c.kind {
                if col < n {
                    has_origin[col] = true;
                }
            }
        }
    }
    (0..n).map(|c| !has_origin[c] && col_definite_width(column_styles, c).unwrap_or(0.0) <= 0.0).collect()
}

/// Post-collapse table content width after removing `visibility: collapse` columns
/// and their border-spacing (CSS Tables 3 §3.10).
fn collapsed_table_width(t: &BlockBox, widths: &[f32], raw_used: f32) -> f32 {
    let Kind::Table { column_styles, .. } = &t.kind else { return raw_used };
    if !(0..widths.len()).any(|c| col_collapsed(column_styles, c)) {
        return raw_used;
    }
    let empty = empty_columns(t);
    let is_hidden = |c: usize| col_collapsed(column_styles, c) || empty.get(c).copied().unwrap_or(false);
    let vis_cols = (0..widths.len()).filter(|&c| !is_hidden(c)).count();
    if vis_cols == 0 {
        return 0.0;
    }
    let vis_w: f32 = (0..widths.len()).filter(|&c| !is_hidden(c)).map(|c| widths[c]).sum();
    if t.style.border_collapse {
        let e = outer_borders(t);
        vis_w + (e[1] + e[3]) / 2.0
    } else {
        vis_w + t.style.border_spacing * (vis_cols + 1) as f32
    }
}

/// Whether a box contains any in-flow descendant whose height depends on a percentage.
fn has_pct_height_child(b: &BlockBox) -> bool {
    match &b.content {
        Content::Blocks(children) => children.iter().any(|c| {
            !c.style.is_out_of_flow()
                && (matches!(&c.style.height, Size::Len(l) if l.has_percentage())
                    || matches!(&c.style.max_height, Size::Len(l) if l.has_percentage())
                    || (!c.style.min_height_auto && c.style.min_height.has_percentage())
                    || (c.style.height.is_auto() && has_pct_height_child(c)))
        }),
        Content::Inline(items) => items.iter().any(|item| match item {
            crate::boxes::Item::Replaced(r) => matches!(&r.style.height, Size::Len(l) if l.has_percentage()),
            crate::boxes::Item::Box(inner) => {
                matches!(&inner.style.height, Size::Len(l) if l.has_percentage())
                    || (inner.style.height.is_auto() && has_pct_height_child(inner))
            }
            _ => false,
        }),
    }
}

/// Whether a row has automatic height (neither the row nor any single-row cell in it
/// specifies an explicit height).
fn row_is_auto_height(row: &BlockBox) -> bool {
    if !row.style.height.is_auto() {
        return false;
    }
    if let Content::Blocks(cells) = &row.content {
        for cell in cells {
            if let Kind::Cell { rowspan, .. } = cell.kind {
                if rowspan <= 1 && !cell.style.height.is_auto() {
                    return false;
                }
            }
        }
    }
    true
}

/// The box whose background shows behind a cell.
#[derive(Clone, Copy)]
enum Layer {
    ColumnGroup(usize),
    Column(usize),
    RowGroup(usize),
    Row(usize),
}

fn aligns_baseline(cell: &BlockBox) -> bool {
    if !cell.style.align_content_normal {
        cell.style.align_content_baseline == 1
    } else {
        matches!(cell.style.vertical_align, VerticalAlign::Baseline | VerticalAlign::TextTop | VerticalAlign::TextBottom | VerticalAlign::Raise(_))
    }
}

/// A cell's baseline below its row's top line: that of its first line, or
/// the bottom of its natural content box when it has none.
fn cell_baseline(p: &Placed, row_top: f32) -> f32 {
    let s = &p.cell.style;
    p.r.first_baseline.unwrap_or(p.top + p.r.content_height - s.border_width[2] - s.padding[2].resolve(0.0)) - row_top
}

/// The spacing between columns, and the width around them all: spacing on
/// both sides, or with collapsed borders the outer half of the borders on
/// the table's edges.
fn spacing_and_edges(t: &BlockBox) -> (f32, f32) {
    let Kind::Table { ncols, .. } = t.kind else { return (0.0, 0.0) };
    if t.style.border_collapse {
        let e = outer_borders(t);
        (0.0, (e[1] + e[3]) / 2.0)
    } else {
        let empty = empty_columns(t);
        let active = (0..ncols).filter(|&c| !empty.get(c).copied().unwrap_or(false)).count();
        let edges = if active == 0 { 0.0 } else { t.style.border_spacing * (active + 1) as f32 };
        (t.style.border_spacing, edges)
    }
}

/// The widest collapsed border on each edge of a table: top, right, bottom, left.
fn outer_borders(t: &BlockBox) -> [f32; 4] {
    let (Kind::Table { ncols, .. }, Content::Blocks(rows)) = (&t.kind, &t.content) else { return [0.0; 4] };
    let rtl = t.style.direction.is_rtl();
    let (start_side, end_side) = if rtl { (1, 3) } else { (3, 1) };
    let mut e = [0.0f32; 4];
    for (ri, row) in rows.iter().enumerate() {
        let Content::Blocks(cells) = &row.content else { continue };
        for c in cells {
            let Kind::Cell { colspan, rowspan, col } = c.kind else { continue };
            let bw = c.style.border_width;
            if ri == 0 {
                e[0] = e[0].max(bw[0]);
            }
            if ri + rowspan >= rows.len() {
                e[2] = e[2].max(bw[2]);
            }
            if col == 0 {
                e[start_side] = e[start_side].max(bw[start_side]);
            }
            if col + colspan >= *ncols {
                e[end_side] = e[end_side].max(bw[end_side]);
            }
        }
    }
    e
}

/// `table-layout: fixed` applies unless inline-size is `auto` or `max-content`
/// (CSS Tables 3 §4.4.3 / CSSWG #10937).
fn fixed_layout(t: &BlockBox) -> bool {
    t.style.table_layout_fixed && (!matches!(t.style.width, Size::Auto) || matches!(t.style.width_intrinsic, 1 | 2 | 4 | 5))
}

/// Column widths in the fixed table layout (CSS 2.1 17.5.2.1): from the
/// `<col>` elements and the cells of the first row only; columns without a
/// width share what is left of `avail`. Returns the widths and the spacing
/// around them.
fn fixed_columns(t: &BlockBox, avail: f32) -> (Vec<f32>, f32) {
    let (Kind::Table { ncols, columns, .. }, Content::Blocks(rows)) = (&t.kind, &t.content) else { return (Vec::new(), 0.0) };
    let n = *ncols;
    let (spacing, edges) = spacing_and_edges(t);
    let target = (avail - edges).max(0.0);
    let mut widths: Vec<Option<f32>> = vec![None; n];
    let mut is_pct: Vec<bool> = vec![false; n];
    let mut pct_room = 1.0f32;
    for (c, w) in columns.iter().enumerate().take(n) {
        if let Size::Len(l) = w {
            if let Some(p) = percentage(l) {
                let eff = p.min(pct_room);
                pct_room -= eff;
                widths[c] = Some((eff * target).max(0.0));
                is_pct[c] = true;
            } else {
                widths[c] = Some(l.resolve(target).max(0.0));
            }
        }
    }
    if let Some(Content::Blocks(cells)) = rows.first().map(|r| &r.content) {
        for cell in cells {
            let (Kind::Cell { colspan, col, .. }, Size::Len(l)) = (&cell.kind, &cell.style.width) else { continue };
            let range = *col..(col + colspan).min(n);
            if range.is_empty() || widths[range.clone()].iter().any(Option::is_some) {
                continue;
            }
            let s = &cell.style;
            let hb = s.padding[1].resolve(target) + s.padding[3].resolve(target) + s.border_width[1] + s.border_width[3];
            let shared = if t.style.border_collapse { (s.border_width[1] + s.border_width[3]) / 2.0 } else { 0.0 };
            let cell_pct = percentage(l);
            let w = if let Some(p) = cell_pct {
                let eff = p.min(pct_room);
                pct_room -= eff;
                eff * target
            } else {
                l.resolve(target) + if s.border_box { 0.0 } else { hb } - shared
            };
            let inner = spacing * (range.len() - 1) as f32;
            let each = ((w - inner) / range.len() as f32).max(0.0);
            for c in range {
                widths[c] = Some(each);
                if cell_pct.is_some() {
                    is_pct[c] = true;
                }
            }
        }
    }
    let assigned: f32 = widths.iter().flatten().sum();
    let rest = widths.iter().filter(|w| w.is_none()).count();
    let out = if rest > 0 {
        let share = ((target - assigned) / rest as f32).max(0.0);
        widths.iter().map(|w| w.unwrap_or(share)).collect()
    } else if assigned < target && n > 0 {
        // CSS Tables 3 §4.4.3: excess width in fixed layout with no auto columns
        // goes to non-percentage columns first (proportionally), then percentage
        // columns, then equally to all columns.
        let mut out: Vec<f32> = widths.iter().map(|w| w.unwrap_or(0.0)).collect();
        let extra = target - assigned;
        let fixed_sum: f32 = (0..n).filter(|&c| !is_pct[c] && out[c] > 0.0).map(|c| out[c]).sum();
        if fixed_sum > 0.0 {
            for c in 0..n {
                if !is_pct[c] && out[c] > 0.0 {
                    out[c] += extra * out[c] / fixed_sum;
                }
            }
        } else if assigned > 0.0 {
            for w in &mut out {
                *w += extra * (*w) / assigned;
            }
        } else {
            for w in &mut out {
                *w += extra / n as f32;
            }
        }
        out
    } else {
        widths.iter().map(|w| w.unwrap_or(0.0)).collect()
    };
    (out, edges)
}

/// The fraction of the basis a percentage width is (`None` for a length).
fn percentage(l: &slop_style::Length) -> Option<f32> {
    l.has_percentage().then(|| ((l.resolve(100.0) - l.resolve(0.0)) / 100.0).clamp(0.0, 1.0))
}

/// Column widths a table's cells ask for.
#[derive(Default)]
struct Columns {
    min: Vec<f32>,
    max: Vec<f32>,
    /// Percentage widths, as fractions of the columns' total (0 for none).
    pct: Vec<f32>,
    /// Whether the column originally had a percentage width before clamping to 100%.
    has_pct: Vec<bool>,
    /// The column has a fixed width (a cell or `<col>` with a length).
    fixed: Vec<bool>,
    /// Empty (merged) columns with no originating cells and no definite width.
    empty: Vec<bool>,
    /// Width outside the columns: border spacing.
    edges: f32,
}

impl Columns {
    /// The width the columns would like, given all the room they want:
    /// enough for every column's maximum, and for each percentage column
    /// to get its share (CSS Tables 3, 3.9.3).
    fn preferred(&self) -> f32 {
        let mut pref: f32 = self.max.iter().sum();
        let mut pct_total = 0.0;
        let mut rest = 0.0;
        for c in 0..self.max.len() {
            if self.pct[c] > 0.0 {
                pref = pref.max(self.max[c] / self.pct[c]);
                pct_total += self.pct[c];
            } else if !self.has_pct[c] {
                rest += self.max[c];
            }
        }
        if pct_total >= 0.999 && rest > 0.0 {
            // Percentages take everything and other columns want room too:
            // as wide as the table may be.
            return 1e6;
        }
        if pct_total > 0.0 {
            pref = pref.max(rest / (1.0 - pct_total).max(0.001));
        }
        pref
    }

    /// Share `target` out among the columns. Widths grow from the minimums
    /// in stages: percentage columns to their share, then fixed columns to
    /// their width, then the others to their maximum; room left over goes
    /// to auto columns first (CSS Tables 3, 3.9.3).
    fn distribute(&self, target: f32) -> Vec<f32> {
        let n = self.min.len();
        let pct_w: Vec<f32> = (0..n).map(|c| self.min[c].max(self.pct[c] * target)).collect();
        let stage = |k: usize| -> Vec<f32> {
            (0..n)
                .map(|c| match (self.pct[c] > 0.0, self.fixed[c]) {
                    (true, _) if k >= 1 => pct_w[c],
                    (false, true) if k >= 2 => self.max[c],
                    (false, false) if k >= 3 => self.max[c],
                    _ => self.min[c],
                })
                .collect()
        };
        let guesses: Vec<Vec<f32>> = (0..4).map(stage).collect();
        let sums: Vec<f32> = guesses.iter().map(|g| g.iter().sum()).collect();
        if target <= sums[0] {
            return guesses[0].clone();
        }
        for k in 1..4 {
            if target <= sums[k] {
                let (a, b) = (&guesses[k - 1], &guesses[k]);
                let denom = sums[k] - sums[k - 1];
                let t = if denom > 0.0 { (target - sums[k - 1]) / denom } else { 0.0 };
                return a.iter().zip(b).map(|(a, b)| a + (b - a) * t).collect();
            }
        }
        let mut widths = guesses[3].clone();
        let extra = target - sums[3];
        let auto: Vec<usize> = (0..n).filter(|&c| !self.empty[c] && !self.has_pct[c] && !self.fixed[c]).collect();
        let fixed: Vec<usize> = (0..n).filter(|&c| !self.empty[c] && !self.has_pct[c] && self.fixed[c]).collect();
        let pct: Vec<usize> = (0..n).filter(|&c| !self.empty[c] && self.pct[c] > 0.0).collect();
        let all: Vec<usize> = (0..n).filter(|&c| !self.empty[c]).collect();
        let with_width = |cols: &[usize]| cols.iter().copied().filter(|&c| widths[c] > 0.0).collect::<Vec<_>>();
        let auto_wide = with_width(&auto);
        let fixed_wide = with_width(&fixed);
        if !auto_wide.is_empty() {
            let total: f32 = auto_wide.iter().map(|&c| widths[c]).sum();
            for &c in &auto_wide {
                widths[c] += extra * widths[c] / total;
            }
        } else if !auto.is_empty() {
            for &c in &auto {
                widths[c] += extra / auto.len() as f32;
            }
        } else if !fixed_wide.is_empty() {
            let total: f32 = fixed_wide.iter().map(|&c| widths[c]).sum();
            for &c in &fixed_wide {
                widths[c] += extra * widths[c] / total;
            }
        } else if !pct.is_empty() {
            let total: f32 = pct.iter().map(|&c| self.pct[c]).sum();
            for &c in &pct {
                widths[c] += extra * self.pct[c] / total;
            }
        } else if !all.is_empty() {
            for &c in &all {
                widths[c] += extra / all.len() as f32;
            }
        }
        widths
    }
}

/// A cell laid out, waiting for the height of the rows it spans.
struct Placed<'b> {
    cell: &'b BlockBox,
    r: BlockResult,
    start: Mark,
    end: Mark,
    first: usize,
    last: usize,
    /// The column's, row group's and row's backgrounds behind the cell, with their relative shift.
    bg: Vec<(usize, f32, f32)>,
    /// How far baseline alignment moves the cell down.
    dy: f32,
    /// The top of the cell's border box.
    top: f32,
    /// How far its top border reaches above its first row's top line.
    half_top: f32,
    /// How far its bottom border reaches below its last row's bottom line.
    half_bottom: f32,
    /// Combined relative-positioning offset of the cell's row group and row.
    rel_dx: f32,
    rel_dy: f32,
    /// Suppressed from painting because all its rows or all its columns are `visibility: collapse`.
    suppressed: bool,
}

/// Give each cell the column it starts in, skipping slots taken by cells
/// spanning down from rows above (HTML's table forming algorithm). Returns
/// the number of columns.
/// Most columns a table has: real tables stay far below it.
const MAX_COLUMNS: usize = 2000;

pub(crate) fn assign_slots(rows: &mut [BlockBox]) -> usize {
    let nrows = rows.len();
    // How many more rows each column is taken for.
    let mut busy: Vec<usize> = Vec::new();
    let mut ncols = 0;
    for (ri, row) in rows.iter_mut().enumerate() {
        if let Content::Blocks(cells) = &mut row.content {
            let mut col = 0;
            for cell in cells.iter_mut() {
                let Kind::Cell { colspan, rowspan, col: slot } = &mut cell.kind else { continue };
                while busy.get(col).is_some_and(|&b| b > 0) {
                    col += 1;
                }
                // Past MAX_COLUMNS, cells share the last column: a table that
                // wide is a hostile one, and its grid would not fit.
                col = col.min(MAX_COLUMNS - 1);
                *colspan = (*colspan).min(MAX_COLUMNS - col).max(1);
                *slot = col;
                let left = nrows - ri;
                *rowspan = if *rowspan == 0 { left } else { (*rowspan).min(left) }.max(1);
                if busy.len() < col + *colspan {
                    busy.resize(col + *colspan, 0);
                }
                for b in &mut busy[col..col + *colspan] {
                    *b = (*b).max(*rowspan);
                }
                col += *colspan;
            }
        }
        ncols = ncols.max(busy.len());
        for b in &mut busy {
            *b = b.saturating_sub(1);
        }
    }
    ncols
}

/// One candidate for a collapsed border: its width, style, colour and where it
/// comes from (cell 6, row 5, row group 4, col 3, col group 2, table 1).
#[derive(Clone, Copy)]
struct Edge {
    width: f32,
    style: &'static str,
    color: Color,
    origin: u8,
}

fn edge(s: &ComputedStyle, side: usize, origin: u8) -> Edge {
    Edge {
        width: s.border_width[side],
        style: s.border_style[side],
        color: s.border_color[side].unwrap_or(s.color),
        origin,
    }
}

/// Style precedence for collapsed border conflict resolution (CSS 2.1 §17.6.2.1):
/// `hidden` > `double` > `solid` > `dashed` > `dotted` > `ridge` > `outset` > `groove` > `inset` > `none`.
fn border_style_rank(style: &str) -> u8 {
    match style {
        "hidden" => 10,
        "double" => 9,
        "solid" => 8,
        "dashed" => 7,
        "dotted" => 6,
        "ridge" => 5,
        "outset" => 4,
        "groove" => 3,
        "inset" => 2,
        _ => 1,
    }
}

/// The border that wins a conflict (CSS 2.1 §17.6.2.1):
/// 1. `hidden` suppresses all borders at this location.
/// 2. Wider border wins.
/// 3. Style precedence (`double > solid > dashed > dotted > ridge > outset > groove > inset > none`).
/// 4. Element precedence (`cell > row > row-group > col > col-group > table`).
/// 5. Full tie: earlier candidate wins (above or to the left).
#[derive(Default)]
struct Best(Option<Edge>);

impl Best {
    /// Offer a candidate; candidates given earlier win full ties.
    fn push(&mut self, c: Edge) {
        if c.style == "hidden" {
            if !self.0.is_some_and(|b| b.style == "hidden") {
                self.0 = Some(Edge { width: 0.0, style: "hidden", color: Color::TRANSPARENT, origin: c.origin });
            }
            return;
        }
        if self.0.is_some_and(|b| b.style == "hidden") {
            return;
        }
        self.0 = match self.0 {
            Some(b) => {
                let c_rank = border_style_rank(c.style);
                let b_rank = border_style_rank(b.style);
                let wins = c.width > b.width
                    || (c.width == b.width && c_rank > b_rank)
                    || (c.width == b.width && c_rank == b_rank && c.origin > b.origin);
                if wins { Some(c) } else { Some(b) }
            }
            None => Some(c),
        };
    }

    fn extend(&mut self, c: Option<Edge>) {
        if let Some(c) = c {
            self.push(c);
        }
    }

    fn get(self) -> Edge {
        self.0.unwrap_or(Edge { width: 0.0, style: "none", color: Color::default(), origin: 0 })
    }
}

/// Resolve the borders of a table with `border-collapse: collapse`: each
/// cell gets, on each side, the border that wins against those of its
/// neighbours, its row and row group, and (on the table's edges) the
/// table's own. Neighbours end up with the same border on the edge they
/// share. Returns the table's style, which has no border or padding of its
/// own any more (its border is drawn by the cells along its edges).
pub(crate) fn collapse_borders(table: &Rc<ComputedStyle>, rows: &mut [BlockBox], groups: &[Option<Group>], ncols: usize, columns: &[[Option<Rc<ComputedStyle>>; 2]]) -> Rc<ComputedStyle> {
    let nrows = rows.len();
    // A grid this big comes from hostile markup, not a real table: its
    // borders stay separate rather than take gigabytes to resolve.
    if nrows.saturating_mul(ncols) > 4_000_000 {
        return table.clone();
    }
    // Which cell (row, index) takes each slot (flat row-major grid avoids `nrows` heap allocs).
    let mut grid: Vec<Option<(usize, usize)>> = vec![None; nrows * ncols];
    let mut cells: Vec<(usize, usize, usize, usize, usize, Rc<ComputedStyle>)> = Vec::with_capacity(nrows.saturating_mul(ncols).min(65536));
    for (ri, row) in rows.iter().enumerate() {
        let Content::Blocks(list) = &row.content else { continue };
        for (ci, c) in list.iter().enumerate() {
            let Kind::Cell { colspan, rowspan, col } = c.kind else { continue };
            let (c1, r1) = ((col + colspan).min(ncols), (ri + rowspan).min(nrows));
            let c_start = col.min(c1);
            for r in ri..r1 {
                let row_off = r * ncols;
                for slot in &mut grid[row_off + c_start..row_off + c1] {
                    slot.get_or_insert((ri, ci));
                }
            }
            cells.push((ri, ci, col, c1, r1, c.style.clone()));
        }
    }
    let style_of = |(ri, ci): (usize, usize)| -> &ComputedStyle {
        match &rows[ri].content {
            Content::Blocks(list) => &list[ci].style,
            Content::Inline(_) => unreachable!(),
        }
    };
    let group = |ri: usize| groups.get(ri).and_then(|g| g.as_ref());
    let group_starts = |ri: usize| group(ri).is_some_and(|g| ri == 0 || group(ri - 1).is_none_or(|p| p.id != g.id));
    let group_ends = |ri: usize| group(ri).is_some_and(|g| ri + 1 == nrows || group(ri + 1).is_none_or(|n| n.id != g.id));
    // Direct non-dyn neighbour scans along a row slice or column slice.
    let neighbours_row = |best: &mut Best, r: usize, c0: usize, c1: usize, me: (usize, usize), side: usize| {
        if r >= nrows {
            return;
        }
        let row_slice = &grid[r * ncols..r * ncols + ncols];
        let mut previous = None;
        for &slot in &row_slice[c0.min(ncols)..c1.min(ncols)] {
            if let Some(id) = slot {
                if id != me && previous != Some(id) {
                    previous = Some(id);
                    best.push(edge(style_of(id), side, 6));
                }
            }
        }
    };
    let neighbours_col = |best: &mut Best, r0: usize, r1: usize, c: usize, me: (usize, usize), side: usize| {
        if c >= ncols {
            return;
        }
        let mut previous = None;
        for r in r0.min(nrows)..r1.min(nrows) {
            if let Some(id) = grid[r * ncols + c] {
                if id != me && previous != Some(id) {
                    previous = Some(id);
                    best.push(edge(style_of(id), side, 6));
                }
            }
        }
    };
    // Columns and column groups (a column's group is shared by pointer).
    let column = |c: usize| columns.get(c).and_then(|s| s[1].as_deref());
    let col_group = |c: usize| columns.get(c).and_then(|s| s[0].as_ref());
    let same = |a: Option<&Rc<ComputedStyle>>, b: Option<&Rc<ComputedStyle>>| matches!((a, b), (Some(x), Some(y)) if Rc::ptr_eq(x, y));
    let col_group_starts = |c: usize| col_group(c).is_some() && (c == 0 || !same(col_group(c - 1), col_group(c)));
    let col_group_ends = |c: usize| col_group(c).is_some() && !same(col_group(c + 1), col_group(c));
    // Map logical table sides (block-start, inline-end, block-end, inline-start)
    // to physical side indices (0=top, 1=right, 2=bottom, 3=left) for the
    // table's writing-mode and direction (CSS Writing Modes 3 §6.2, CSS 2.1 §17.6.2.1).
    let wm = table.writing_mode;
    let rtl = table.direction.is_rtl();
    let bs = crate::orient::side(wm, 0);
    let ie = crate::orient::side(wm, if rtl { 3 } else { 1 });
    let be = crate::orient::side(wm, 2);
    let is = crate::orient::side(wm, if rtl { 1 } else { 3 });
    let mut resolved: Vec<(usize, usize, [Edge; 4])> = Vec::with_capacity(cells.len());
    for (ri, ci, c0, c1, r1, s) in &cells {
        let (ri, ci, c0, c1, r1) = (*ri, *ci, *c0, *c1, *r1);
        if r1 <= ri || c1 <= c0 {
            continue;
        }
        let me = (ri, ci);
        let last = r1 - 1;
        let mut sides = [edge(s, 0, 6); 4];
        // Block-start: the cells in the preceding row first, then this cell, its row and group.
        let mut top = Best::default();
        if ri > 0 {
            neighbours_row(&mut top, ri - 1, c0, c1, me, be);
        }
        top.push(edge(s, bs, 6));
        if ri > 0 {
            top.push(edge(&rows[ri - 1].style, be, 5));
        }
        top.push(edge(&rows[ri].style, bs, 5));
        if group_starts(ri) {
            top.push(edge(&group(ri).unwrap().style, bs, 4));
        }
        if ri > 0 && group_ends(ri - 1) {
            top.push(edge(&group(ri - 1).unwrap().style, be, 4));
        }
        if ri == 0 {
            for c in c0..c1 {
                top.extend(column(c).map(|s| edge(s, bs, 3)));
                top.extend(col_group(c).map(|s| edge(s, bs, 2)));
            }
            top.push(edge(table, bs, 1));
        }
        sides[bs] = top.get();
        // Block-end: this cell, then the cells in the following row.
        let mut bottom = Best::default();
        bottom.push(edge(s, be, 6));
        neighbours_row(&mut bottom, last + 1, c0, c1, me, bs);
        bottom.push(edge(&rows[last].style, be, 5));
        if last + 1 < nrows {
            bottom.push(edge(&rows[last + 1].style, bs, 5));
            if group_starts(last + 1) {
                bottom.push(edge(&group(last + 1).unwrap().style, bs, 4));
            }
        }
        if group_ends(last) {
            bottom.push(edge(&group(last).unwrap().style, be, 4));
        }
        if last + 1 == nrows {
            for c in c0..c1 {
                bottom.extend(column(c).map(|s| edge(s, be, 3)));
                bottom.extend(col_group(c).map(|s| edge(s, be, 2)));
            }
            bottom.push(edge(table, be, 1));
        }
        sides[be] = bottom.get();
        // Inline-start: the cells in the preceding column first; on the table's edge,
        // the rows, groups and table.
        let mut left = Best::default();
        if c0 > 0 {
            neighbours_col(&mut left, ri, r1, c0 - 1, me, ie);
        }
        left.push(edge(s, is, 6));
        left.extend(column(c0).map(|s| edge(s, is, 3)));
        if c0 > 0 {
            left.extend(column(c0 - 1).map(|s| edge(s, ie, 3)));
            if col_group_ends(c0 - 1) {
                left.extend(col_group(c0 - 1).map(|s| edge(s, ie, 2)));
            }
        }
        if col_group_starts(c0) {
            left.extend(col_group(c0).map(|s| edge(s, is, 2)));
        }
        if c0 == 0 {
            (ri..r1).for_each(|r| left.push(edge(&rows[r].style, is, 5)));
            (ri..r1).filter_map(|r| group(r)).for_each(|g| left.push(edge(&g.style, is, 4)));
            left.push(edge(table, is, 1));
        }
        sides[is] = left.get();
        // Inline-end: this cell, then the cells in the following column.
        let mut right = Best::default();
        right.push(edge(s, ie, 6));
        neighbours_col(&mut right, ri, r1, c1, me, is);
        right.extend(column(c1 - 1).map(|s| edge(s, ie, 3)));
        right.extend(column(c1).map(|s| edge(s, is, 3)));
        if col_group_ends(c1 - 1) {
            right.extend(col_group(c1 - 1).map(|s| edge(s, ie, 2)));
        }
        if col_group_starts(c1) {
            right.extend(col_group(c1).map(|s| edge(s, is, 2)));
        }
        if c1 >= ncols {
            (ri..r1).for_each(|r| right.push(edge(&rows[r].style, ie, 5)));
            (ri..r1).filter_map(|r| group(r)).for_each(|g| right.push(edge(&g.style, ie, 4)));
            right.push(edge(table, ie, 1));
        }
        sides[ie] = right.get();
        resolved.push((ri, ci, sides));
    }
    // Cells that had the same style and end up with the same borders share
    // one new style: in a big table most of them do. (`cells` keeps the old
    // styles alive, so their addresses are not reused while this runs.)
    type Borders = (usize, [u32; 4], [&'static str; 4], [[u8; 4]; 4]);
    let mut made: slop_style::values::FastMap<Borders, Rc<ComputedStyle>> = Default::default();
    for (ri, ci, sides) in resolved {
        if let Content::Blocks(list) = &mut rows[ri].content {
            let cell = &mut list[ci];
            let key = (
                Rc::as_ptr(&cell.style) as usize,
                sides.map(|e| e.width.to_bits()),
                sides.map(|e| e.style),
                sides.map(|e| [e.color.r, e.color.g, e.color.b, e.color.a]),
            );
            let style = made.entry(key).or_insert_with(|| {
                let mut s = (*cell.style).clone();
                for (k, e) in sides.iter().enumerate() {
                    s.border_width[k] = e.width;
                    s.border_style[k] = e.style;
                    s.border_color[k] = Some(e.color);
                }
                Rc::new(s)
            });
            cell.style = style.clone();
        }
    }
    let mut t = (**table).clone();
    t.border_width = [0.0; 4];
    t.padding = std::array::from_fn(|_| Length::percent(0.0));
    Rc::new(t)
}

#[cfg(test)]
mod tests {
    use crate::*;
    use slop_css::MediaEnv;

    fn render(html: &str, width: f32) -> LayoutResult {
        let doc = slop_html::parse(html);
        let sheets: Vec<slop_style::AuthorSheet> = doc
            .descendants(Document::ROOT)
            .filter(|&n| doc.element(n).is_some_and(|e| e.is_html("style")))
            .map(|n| slop_style::AuthorSheet::new(slop_css::parse_stylesheet(&doc.text_content(n)), None, None))
            .collect();
        let styles = slop_style::style_document(&doc, &sheets, &MediaEnv { width, height: 600.0, device_pixel_ratio: 1.0 });
        let mut fonts = FontLibrary::new();
        let resources = Resources { images: HashMap::new(), backgrounds: HashMap::new(), focus: None, scroll: HashMap::new() };
        layout_with(&doc, &styles, &mut fonts, Viewport { width, height: 600.0 }, &resources)
    }

    /// Rectangles of a given colour: (x, y, w, h).
    fn rects(r: &LayoutResult, color: u32) -> Vec<(f32, f32, f32, f32)> {
        r.items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Rect { x, y, w, h, color: c, .. } if *c == color => Some((*x, *y, *w, *h)),
                _ => None,
            })
            .collect()
    }

    fn rect(r: &LayoutResult, color: u32) -> (f32, f32, f32, f32) {
        let found = rects(r, color);
        assert_eq!(found.len(), 1, "one rect of {color:06x}: {:?}", r.items);
        found[0]
    }

    fn has_fonts() -> bool {
        slop_gfx::load_system_font(slop_gfx::FontKind::Regular).is_some()
    }

    const PLAIN: &str = "<style>body{margin:0} table{border-spacing:0} td{padding:0}</style>";

    #[test]
    fn rowspan_takes_slots_in_later_rows() {
        let r = render(
            &format!(
                "{PLAIN}<table><tr><td rowspan=2 style='width:50px;background:#ff0000'></td><td style='width:30px;height:20px;background:#0000ff'></td></tr>\
                 <tr><td style='width:30px;height:30px;background:#008000'></td></tr></table>"
            ),
            400.0,
        );
        assert_eq!(rect(&r, 0xff0000), (0.0, 0.0, 50.0, 50.0), "spans both rows");
        assert_eq!(rect(&r, 0x0000ff), (50.0, 0.0, 30.0, 20.0));
        assert_eq!(rect(&r, 0x008000), (50.0, 20.0, 30.0, 30.0), "second row starts in column 2");
    }

    #[test]
    fn tall_rowspan_cell_grows_its_last_row() {
        let r = render(
            &format!(
                "{PLAIN}<table><tr><td rowspan=2 style='width:50px;height:100px;background:#ff0000'></td><td style='width:30px;height:20px;background:#0000ff'></td></tr>\
                 <tr><td style='width:30px;height:30px;background:#008000'></td></tr><tr><td colspan=2 style='height:5px;background:#000080'></td></tr></table>"
            ),
            400.0,
        );
        assert_eq!(rect(&r, 0xff0000), (0.0, 0.0, 50.0, 100.0));
        assert_eq!(rect(&r, 0x008000), (50.0, 20.0, 30.0, 80.0));
        assert_eq!(rect(&r, 0x000080), (0.0, 100.0, 80.0, 5.0));
    }

    #[test]
    fn footer_rows_go_last_and_header_rows_first() {
        let r = render(
            &format!(
                "{PLAIN}<table><tfoot><tr><td style='width:10px;height:10px;background:#ff0000'></td></tr></tfoot>\
                 <tbody><tr><td style='height:20px;background:#0000ff'></td></tr></tbody>\
                 <thead><tr><td style='height:5px;background:#008000'></td></tr></thead></table>"
            ),
            400.0,
        );
        assert_eq!(rect(&r, 0x008000).1, 0.0);
        assert_eq!(rect(&r, 0x0000ff).1, 5.0);
        assert_eq!(rect(&r, 0xff0000).1, 25.0);
    }

    #[test]
    fn row_background_paints_behind_its_cells_only() {
        let r = render(
            &format!(
                "{PLAIN}<table><tr style='background:#ff0000'><td rowspan=2 style='width:20px;height:40px'></td><td style='width:20px;height:10px'></td></tr>\
                 <tr style='background:#0000ff'><td style='width:20px;height:10px'></td></tr></table>"
            ),
            400.0,
        );
        let mut red = rects(&r, 0xff0000);
        red.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(red, vec![(0.0, 0.0, 20.0, 40.0), (20.0, 0.0, 20.0, 10.0)]);
        // The second row's background does not cover the spanning cell.
        assert_eq!(rect(&r, 0x0000ff), (20.0, 10.0, 20.0, 30.0));
    }

    /// Widths of the red and blue cells.
    fn red_blue(html: &str) -> (f32, f32) {
        let r = render(&format!("{PLAIN}{html}"), 800.0);
        (rect(&r, 0xff0000).2, rect(&r, 0x0000ff).2)
    }

    #[test]
    fn percentage_cell_widths() {
        let red = "style='width:25%;height:10px;background:#ff0000'";
        let blue = "style='background:#0000ff'";
        assert_eq!(red_blue(&format!("<table style='width:400px'><tr><td {red}></td><td {blue}>
            </td></tr></table>")), (100.0, 300.0));
        // A table without a width grows so that a percentage column gets its share.
        assert_eq!(
            red_blue("<table><tr><td style='width:50%;background:#ff0000'><div style='width:100px;height:5px'></div></td><td style='background:#0000ff'><div style='width:50px'></div></td></tr></table>"),
            (100.0, 100.0)
        );
        // A 100% column takes all the room the others leave.
        assert_eq!(
            red_blue("<table><tr><td style='width:100%;background:#ff0000'><div style='width:10px;height:5px'></div></td><td style='background:#0000ff'><div style='width:50px'></div></td></tr></table>"),
            (750.0, 50.0)
        );
    }

    #[test]
    fn extra_room_goes_to_auto_columns_before_fixed_ones() {
        assert_eq!(
            red_blue("<table style='width:300px'><tr><td style='width:50px;height:10px;background:#ff0000'></td><td style='background:#0000ff'><div style='width:20px'></div></td></tr></table>"),
            (50.0, 250.0)
        );
        // Content still wins over a narrower fixed width.
        assert_eq!(
            red_blue("<table><tr><td style='width:50px;background:#ff0000'><div style='width:80px;height:5px'></div></td><td style='background:#0000ff'><div style='width:20px'></div></td></tr></table>"),
            (80.0, 20.0)
        );
    }

    #[test]
    fn col_elements_give_column_widths() {
        assert_eq!(
            red_blue("<table style='width:300px'><colgroup><col style='width:100px'><col></colgroup><tr><td style='height:10px;background:#ff0000'></td><td style='background:#0000ff'></td></tr></table>"),
            (100.0, 200.0)
        );
        assert_eq!(
            red_blue("<table style='width:400px'><col width=10%><col span=2 width=30><tr><td style='height:10px;background:#ff0000'></td><td></td><td style='background:#0000ff'></td></tr></table>"),
            // No auto columns: the fixed ones share the room left.
            (40.0, 180.0)
        );
    }

    #[test]
    fn fixed_table_layout_ignores_content_and_later_rows() {
        assert_eq!(
            red_blue(
                "<table style='table-layout:fixed;width:300px'><tr><td style='width:100px;height:10px;background:#ff0000'></td>\
                 <td style='background:#0000ff'><div style='width:500px'></div></td></tr><tr><td style='width:250px'></td><td></td></tr></table>"
            ),
            (100.0, 200.0)
        );
        // Columns without widths share the table's width equally.
        assert_eq!(
            red_blue("<table style='table-layout:fixed;width:300px'><tr><td style='height:10px;background:#ff0000'>a long text here</td><td></td><td style='background:#0000ff'>b</td></tr></table>"),
            (100.0, 100.0)
        );
        // Without a width the table is laid out automatically.
        assert_eq!(
            red_blue("<table style='table-layout:fixed'><tr><td style='width:100px;background:#ff0000'><div style='width:150px;height:5px'></div></td><td style='background:#0000ff'><div style='width:20px'></div></td></tr></table>"),
            (150.0, 20.0)
        );
    }

    /// Border boxes and widths of the borders drawn, with the top colour.
    fn borders(r: &LayoutResult) -> Vec<([f32; 4], [f32; 4], u32)> {
        r.items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Border { x, y, w, h, widths, colors, .. } => Some(([*x, *y, *w, *h], *widths, colors[0].0)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn collapsed_borders_resolve_conflicts_with_the_table() {
        let r = render(
            "<style>body{margin:0} table{border-collapse:collapse;border:4px solid #0000ff;padding:10px}
             td{border:1px solid #ff0000;width:20px;height:20px;padding:0}</style>
             <table><tr><td></td><td></td></tr></table>",
            400.0,
        );
        let b = borders(&r);
        // The table draws no border of its own: the cells along its edges take it.
        assert_eq!(b.len(), 2, "{b:?}");
        assert_eq!(b[0].1, [4.0, 1.0, 4.0, 4.0]);
        assert_eq!(b[1].1, [4.0, 4.0, 4.0, 1.0]);
        assert_eq!(b[0].2, 0x0000ff, "the wider table border wins");
        // Borders are centred on the grid lines: the shared one overlaps.
        assert_eq!(b[0].0, [0.0, 0.0, 25.0, 28.0]);
        assert_eq!(b[1].0, [24.0, 0.0, 25.0, 28.0]);
    }

    #[test]
    fn collapsed_row_and_group_borders_reach_the_cells() {
        let r = render(
            "<style>body{margin:0} table{border-collapse:collapse} thead{border-bottom:3px solid #00ff00}
             tr.x{border-top:2px solid #0000ff} td{border:1px solid #ff0000;width:20px;height:20px;padding:0}</style>
             <table><thead><tr><td></td></tr></thead><tbody><tr class=x><td></td></tr><tr class=x><td></td></tr></tbody></table>",
            400.0,
        );
        let b = borders(&r);
        assert_eq!(b.len(), 3, "{b:?}");
        assert_eq!(b[0].1[2], 3.0, "the head group's bottom border");
        assert_eq!((b[1].1[0], b[1].2), (3.0, 0x00ff00));
        assert_eq!((b[1].1[2], b[2].1[0], b[2].2), (2.0, 2.0, 0x0000ff), "the row's top border");
        assert_eq!(b[2].1[2], 1.0);
    }

    #[test]
    fn collapsed_borders_of_look_alike_cells() {
        // Every cell has the same computed style, but edge, corner and
        // middle cells end up with different borders; spans see each
        // neighbour once.
        let r = render(
            "<style>body{margin:0} table{border-collapse:collapse;border:5px solid #0000ff}
             td{border:1px solid #ff0000;width:20px;height:20px;padding:0} td.w{border-width:3px}</style>
             <table><tr><td></td><td></td><td></td></tr><tr><td></td><td class=w></td><td></td></tr>
             <tr><td colspan=2></td><td rowspan=2></td></tr><tr><td></td><td></td></tr></table>",
            400.0,
        );
        let b: Vec<[f32; 4]> = borders(&r).iter().map(|b| b.1).collect();
        assert_eq!(
            b,
            [
                [5.0, 1.0, 1.0, 5.0],
                [5.0, 1.0, 3.0, 1.0],
                [5.0, 5.0, 1.0, 1.0],
                [1.0, 3.0, 1.0, 5.0],
                [3.0, 3.0, 3.0, 3.0],
                [1.0, 5.0, 1.0, 3.0],
                [3.0, 1.0, 1.0, 5.0],
                [1.0, 5.0, 5.0, 1.0],
                [1.0, 1.0, 5.0, 5.0],
                [1.0, 1.0, 5.0, 1.0],
            ]
        );
    }

    #[test]
    fn border_spacing_with_two_values() {
        let r = render(
            "<style>body{margin:0} table{border-spacing:4px 10px} td{padding:0;width:20px;height:20px}</style>
             <table><tr><td style='background:#ff0000'></td><td style='background:#0000ff'></td></tr>
             <tr><td style='background:#008000'></td></tr></table><div style='height:1px;background:#000080'></div>",
            400.0,
        );
        assert_eq!(rect(&r, 0xff0000), (4.0, 10.0, 20.0, 20.0));
        assert_eq!(rect(&r, 0x0000ff), (28.0, 10.0, 20.0, 20.0));
        assert_eq!(rect(&r, 0x008000), (4.0, 40.0, 20.0, 20.0));
        assert_eq!(rect(&r, 0x000080).1, 70.0);
    }

    #[test]
    fn table_height_stretches_rows() {
        let r = render(
            &format!(
                "{PLAIN}<table style='height:100px'><tr><td style='width:10px;height:10px;background:#ff0000'></td></tr>\
                 <tr><td style='height:30px;background:#0000ff'></td></tr></table><div style='height:1px;background:#000080'></div>"
            ),
            400.0,
        );
        assert_eq!(rect(&r, 0xff0000), (0.0, 0.0, 10.0, 25.0));
        assert_eq!(rect(&r, 0x0000ff), (0.0, 25.0, 10.0, 75.0));
        assert_eq!(rect(&r, 0x000080).1, 100.0);
        // A height smaller than the content does not cut the table.
        let r = render(&format!("{PLAIN}<table style='height:10px'><tr><td style='height:50px'></td></tr></table><div style='height:1px;background:#000080'></div>"), 400.0);
        assert_eq!(rect(&r, 0x000080).1, 50.0);
    }

    #[test]
    fn row_group_backgrounds_paint_under_rows() {
        let r = render(
            &format!(
                "{PLAIN}<table><thead style='background:#ff0000'><tr><td style='width:10px;height:10px'></td><td style='width:10px'></td></tr></thead>\
                 <tbody style='background:#0000ff'><tr style='background:#008000'><td style='height:5px'></td><td></td></tr></tbody></table>"
            ),
            400.0,
        );
        assert_eq!(rects(&r, 0xff0000), vec![(0.0, 0.0, 10.0, 10.0), (10.0, 0.0, 10.0, 10.0)]);
        let (blue, green) = (rects(&r, 0x0000ff), rects(&r, 0x008000));
        assert_eq!(blue, vec![(0.0, 10.0, 10.0, 5.0), (10.0, 10.0, 10.0, 5.0)]);
        assert_eq!(green, blue);
        // The row paints over its group.
        let index = |c: u32| r.items.iter().position(|i| matches!(i, DisplayItem::Rect { color, .. } if *color == c)).unwrap();
        assert!(index(0x0000ff) < index(0x008000));
    }

    #[test]
    fn baseline_aligned_cells_share_a_baseline() {
        if !has_fonts() {
            return;
        }
        let r = render(
            &format!("{PLAIN}<table><tr style='vertical-align:baseline'><td style='font-size:40px'>Big</td><td style='font-size:10px'>small</td></tr></table>"),
            400.0,
        );
        let base = |s: &str| {
            r.items.iter().find_map(|i| match i {
                DisplayItem::Text { text, baseline, .. } if text == s => Some(*baseline),
                _ => None,
            })
        };
        let (big, small) = (base("Big").unwrap(), base("small").unwrap());
        assert!((big - small).abs() < 0.5, "{big} vs {small}");
    }
}
