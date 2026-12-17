//! CSS Gap Decorations Level 1 geometry & segment resolution for Grid, Flex,
//! Grid-Lanes (Masonry), and Multicol containers.

use slop_style::gaps::{
    GapDecorations, RuleBreak, RuleColor, RuleInset, RuleList, RuleOverlap, RuleStyle, RuleVisibilityItems,
};
use slop_style::ComputedStyle;

use crate::{DisplayItem, alpha, rgb};

/// Get a resolved `GapDecorations` view for `s`, or `None` if no gap rules are
/// potentially visible.
fn active_gaps(s: &ComputedStyle) -> Option<GapDecorations> {
    if !s.visible || s.paint_opacity <= 0.0 {
        return None;
    }
    if let Some(ref g) = s.gaps {
        if g.has_visible_column_rule() || g.has_visible_row_rule() {
            return Some((**g).clone());
        }
        return None;
    }
    // Legacy single-value column-rule fallback.
    let st = RuleStyle::parse(s.column_rule_style).unwrap_or(RuleStyle::None);
    if !st.is_visible() || s.column_rule_width <= 0.0 {
        return None;
    }
    Some(GapDecorations {
        column_rule_width: RuleList::single(s.column_rule_width),
        column_rule_style: RuleList::single(st),
        column_rule_color: RuleList::single(RuleColor { color: s.column_rule_color, computed_css: None }),
        ..GapDecorations::default()
    })
}

/// Apply a cap-start inset at a physical minimum edge (positive moves inward/+).
#[inline]
fn apply_cap_min(cap_pos: f32, inset: &RuleInset) -> f32 {
    match inset {
        RuleInset::Length(l) => cap_pos + l.resolve(0.0),
        RuleInset::OverlapJoin => cap_pos,
    }
}

/// Apply a cap-end inset at a physical maximum edge (positive moves inward/-).
#[inline]
fn apply_cap_max(cap_pos: f32, inset: &RuleInset) -> f32 {
    match inset {
        RuleInset::Length(l) => cap_pos - l.resolve(0.0),
        RuleInset::OverlapJoin => cap_pos,
    }
}

/// Apply a junction inset at a physical minimum edge of a segment (after a crossing
/// gutter `[g_min, g_max]`, so the track starts at `track_edge = g_max`).
/// Positive inset moves inward (+); negative extends into the crossing gutter;
/// `overlap-join` aligns with the far edge of the crossing rule (`gap_center - cross_rule_w * 0.5`).
#[inline]
fn apply_junction_min(track_edge: f32, gap_center: f32, cross_gap: f32, cross_rule_w: f32, inset: &RuleInset) -> f32 {
    match inset {
        RuleInset::Length(l) => track_edge + l.resolve(cross_gap),
        RuleInset::OverlapJoin => gap_center - cross_rule_w * 0.5,
    }
}

/// Apply a junction inset at a physical maximum edge of a segment (before a crossing
/// gutter `[g_min, g_max]`, so the track ends at `track_edge = g_min`).
/// Positive inset moves inward (-); negative extends into the crossing gutter;
/// `overlap-join` aligns with the far edge of the crossing rule (`gap_center + cross_rule_w * 0.5`).
#[inline]
fn apply_junction_max(track_edge: f32, gap_center: f32, cross_gap: f32, cross_rule_w: f32, inset: &RuleInset) -> f32 {
    match inset {
        RuleInset::Length(l) => track_edge - l.resolve(cross_gap),
        RuleInset::OverlapJoin => gap_center + cross_rule_w * 0.5,
    }
}

fn push_segment(
    out: &mut Vec<DisplayItem>,
    vertical: bool,
    center: f32,
    start: f32,
    end: f32,
    width: f32,
    style: RuleStyle,
    color: slop_style::values::Color,
    opacity: f32,
) {
    if !style.is_visible() || width <= 0.0 || end <= start {
        return;
    }
    let a = alpha(color, opacity);
    if a == 0 {
        return;
    }
    let c = rgb(color);
    let (x, y, w, h) = if vertical {
        (center - width * 0.5, start, width, end - start)
    } else {
        (start, center - width * 0.5, end - start, width)
    };
    out.push(DisplayItem::GapRule { x, y, w, h, vertical, style, color: c, alpha: a });
}

fn combine_overlap(overlap: RuleOverlap, mut col_items: Vec<DisplayItem>, mut row_items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    match overlap {
        RuleOverlap::RowOverColumn => {
            col_items.extend(row_items);
            col_items
        }
        RuleOverlap::ColumnOverRow => {
            row_items.extend(col_items);
            row_items
        }
    }
}

/// Emit `DisplayItem::GapRule`s for a CSS Grid container.
///
/// - `col_tracks`: `(start_x, end_x)` for each visible column track in logical order
///   (left-to-right in LTR; right-to-left in RTL).
/// - `row_tracks`: `(start_y, end_y)` for each visible row track in top-to-bottom order.
/// - `spans`: `(c0, c1, r0, r1)` 0-based half-open logical track ranges of each in-flow item.
pub(crate) fn grid_gap_rules(
    s: &ComputedStyle,
    col_tracks: &[(f32, f32)],
    row_tracks: &[(f32, f32)],
    spans: &[(usize, usize, usize, usize)],
) -> Vec<DisplayItem> {
    grid_or_multicol_rules(s, col_tracks, row_tracks, spans, false)
}

/// Shared grid / multi-row multicol rule engine.
///
/// When `is_multicol` is `true`:
/// - `RuleVisibilityItems::Normal` behaves like `Between` (rules only between occupied cells).
/// - `column-rule-break: normal` breaks column rules at row gaps (each wrapped multicol row
///   is an independent column-rule segment unless `column-rule-break: none`).
fn grid_or_multicol_rules(
    s: &ComputedStyle,
    col_tracks: &[(f32, f32)],
    row_tracks: &[(f32, f32)],
    spans: &[(usize, usize, usize, usize)],
    is_multicol: bool,
) -> Vec<DisplayItem> {
    let Some(g) = active_gaps(s) else { return Vec::new() };
    let ncols = col_tracks.len();
    let nrows = row_tracks.len();
    if ncols == 0 || nrows == 0 {
        return Vec::new();
    }

    let rtl = if ncols >= 2 {
        col_tracks[0].0 > col_tracks[1].0
    } else {
        s.direction.is_rtl()
    };

    let n_col_gaps = ncols.saturating_sub(1);
    let n_row_gaps = nrows.saturating_sub(1);

    let col_widths = g.column_rule_width.resolve_for_count(n_col_gaps);
    let col_styles = g.column_rule_style.resolve_for_count(n_col_gaps);
    let col_colors = g.column_rule_color.resolve_for_count(n_col_gaps);

    let row_widths = g.row_rule_width.resolve_for_count(n_row_gaps);
    let row_styles = g.row_rule_style.resolve_for_count(n_row_gaps);
    let row_colors = g.row_rule_color.resolve_for_count(n_row_gaps);

    // Build cell occupancy table.
    let mut occupied = vec![false; nrows * ncols];
    for &(c0, c1, r0, r1) in spans {
        for r in r0..r1.min(nrows) {
            for c in c0..c1.min(ncols) {
                occupied[r * ncols + c] = true;
            }
        }
    }
    let cell_occ = |c: usize, r: usize| occupied[r * ncols + c];

    // Precompute gap centers & sizes (handling RTL where col_tracks[k] is right of col_tracks[k+1]).
    let col_gap_bounds: Vec<(f32, f32)> = (0..n_col_gaps)
        .map(|k| {
            if rtl {
                (col_tracks[k + 1].1, col_tracks[k].0)
            } else {
                (col_tracks[k].1, col_tracks[k + 1].0)
            }
        })
        .collect();
    let col_gap_center: Vec<f32> = col_gap_bounds.iter().map(|&(a, b)| (a + b) * 0.5).collect();
    let col_gap_size: Vec<f32> = col_gap_bounds.iter().map(|&(a, b)| (b - a).max(0.0)).collect();

    let row_gap_center: Vec<f32> = (0..n_row_gaps)
        .map(|j| (row_tracks[j].1 + row_tracks[j + 1].0) * 0.5)
        .collect();
    let row_gap_size: Vec<f32> = (0..n_row_gaps)
        .map(|j| (row_tracks[j + 1].0 - row_tracks[j].1).max(0.0))
        .collect();

    let row_rule_eff_w = |j: usize| -> f32 {
        if j < n_row_gaps && row_styles[j].is_visible() && row_widths[j] > 0.0 {
            row_widths[j]
        } else {
            0.0
        }
    };
    let col_rule_eff_w = |k: usize| -> f32 {
        if k < n_col_gaps && col_styles[k].is_visible() && col_widths[k] > 0.0 {
            col_widths[k]
        } else {
            0.0
        }
    };

    // Column rules (vertical).
    let mut col_items = Vec::new();
    for k in 0..n_col_gaps {
        let style = col_styles[k];
        let width = col_widths[k];
        if !style.is_visible() || width <= 0.0 {
            continue;
        }
        let color = col_colors[k].resolve(s.color);
        let center = col_gap_center[k];

        let mut active_row = vec![false; nrows];
        for r in 0..nrows {
            let spanned = g.column_rule_break != RuleBreak::None
                && spans.iter().any(|&(c0, c1, r0, r1)| c0 <= k && c1 > k + 1 && r0 <= r && r1 > r);
            if spanned {
                continue;
            }
            let vis = match g.column_rule_visibility_items {
                RuleVisibilityItems::All => true,
                RuleVisibilityItems::Normal => {
                    if is_multicol {
                        cell_occ(k, r) && cell_occ(k + 1, r)
                    } else {
                        true
                    }
                }
                RuleVisibilityItems::Around => cell_occ(k, r) || cell_occ(k + 1, r),
                RuleVisibilityItems::Between => cell_occ(k, r) && cell_occ(k + 1, r),
            };
            active_row[r] = vis;
        }

        if g.column_rule_break == RuleBreak::None {
            if active_row.iter().any(|&v| v) {
                let y0 = apply_cap_min(row_tracks[0].0, &g.column_rule_inset_cap_start);
                let y1 = apply_cap_max(row_tracks[nrows - 1].1, &g.column_rule_inset_cap_end);
                push_segment(&mut col_items, true, center, y0, y1, width, style, color, s.paint_opacity);
            }
            continue;
        }

        let break_each_row = g.column_rule_break == RuleBreak::Intersection || is_multicol;
        let mut r = 0;
        while r < nrows {
            if !active_row[r] {
                r += 1;
                continue;
            }
            let r_start = r;
            let mut r_end = r + 1;
            if !break_each_row {
                while r_end < nrows && active_row[r_end] {
                    r_end += 1;
                }
            }

            let start_is_cap = r_start == 0;
            let end_is_cap = r_end == nrows;

            let y0 = if start_is_cap {
                apply_cap_min(row_tracks[0].0, &g.column_rule_inset_cap_start)
            } else {
                apply_junction_min(
                    row_tracks[r_start].0,
                    row_gap_center[r_start - 1],
                    row_gap_size[r_start - 1],
                    row_rule_eff_w(r_start - 1),
                    &g.column_rule_inset_junction_start,
                )
            };
            let y1 = if end_is_cap {
                apply_cap_max(row_tracks[nrows - 1].1, &g.column_rule_inset_cap_end)
            } else {
                apply_junction_max(
                    row_tracks[r_end - 1].1,
                    row_gap_center[r_end - 1],
                    row_gap_size[r_end - 1],
                    row_rule_eff_w(r_end - 1),
                    &g.column_rule_inset_junction_end,
                )
            };
            push_segment(&mut col_items, true, center, y0, y1, width, style, color, s.paint_opacity);
            r = r_end;
        }
    }

    // Row rules (horizontal).
    let mut row_items = Vec::new();
    for j in 0..n_row_gaps {
        let style = row_styles[j];
        let width = row_widths[j];
        if !style.is_visible() || width <= 0.0 {
            continue;
        }
        let color = row_colors[j].resolve(s.color);
        let center = row_gap_center[j];

        let mut active_col = vec![false; ncols];
        for c in 0..ncols {
            let spanned = g.row_rule_break != RuleBreak::None
                && spans.iter().any(|&(c0, c1, r0, r1)| r0 <= j && r1 > j + 1 && c0 <= c && c1 > c);
            if spanned {
                continue;
            }
            let vis = match g.row_rule_visibility_items {
                RuleVisibilityItems::All => true,
                RuleVisibilityItems::Normal => {
                    if is_multicol {
                        // In multicol, row rules span across the full row as long as the two
                        // adjacent rows have any content.
                        (0..ncols).any(|cc| cell_occ(cc, j)) && (0..ncols).any(|cc| cell_occ(cc, j + 1))
                    } else {
                        true
                    }
                }
                RuleVisibilityItems::Around => cell_occ(c, j) || cell_occ(c, j + 1),
                RuleVisibilityItems::Between => cell_occ(c, j) && cell_occ(c, j + 1),
            };
            active_col[c] = vis;
        }

        if g.row_rule_break == RuleBreak::None {
            if active_col.iter().any(|&v| v) {
                let (x0, x1) = if rtl {
                    (
                        apply_cap_min(col_tracks[ncols - 1].0, &g.row_rule_inset_cap_end),
                        apply_cap_max(col_tracks[0].1, &g.row_rule_inset_cap_start),
                    )
                } else {
                    (
                        apply_cap_min(col_tracks[0].0, &g.row_rule_inset_cap_start),
                        apply_cap_max(col_tracks[ncols - 1].1, &g.row_rule_inset_cap_end),
                    )
                };
                push_segment(&mut row_items, false, center, x0, x1, width, style, color, s.paint_opacity);
            }
            continue;
        }

        let mut c = 0;
        while c < ncols {
            if !active_col[c] {
                c += 1;
                continue;
            }
            let c_start = c;
            let mut c_end = c + 1;
            if g.row_rule_break != RuleBreak::Intersection {
                while c_end < ncols && active_col[c_end] {
                    c_end += 1;
                }
            }

            let start_is_cap = c_start == 0;
            let end_is_cap = c_end == ncols;

            let (x0, x1) = if rtl {
                // Logical start = physical right (col_tracks[c_start].1),
                // logical end   = physical left  (col_tracks[c_end - 1].0).
                let phys_right = if start_is_cap {
                    apply_cap_max(col_tracks[0].1, &g.row_rule_inset_cap_start)
                } else {
                    apply_junction_max(
                        col_tracks[c_start].1,
                        col_gap_center[c_start - 1],
                        col_gap_size[c_start - 1],
                        col_rule_eff_w(c_start - 1),
                        &g.row_rule_inset_junction_start,
                    )
                };
                let phys_left = if end_is_cap {
                    apply_cap_min(col_tracks[ncols - 1].0, &g.row_rule_inset_cap_end)
                } else {
                    apply_junction_min(
                        col_tracks[c_end - 1].0,
                        col_gap_center[c_end - 1],
                        col_gap_size[c_end - 1],
                        col_rule_eff_w(c_end - 1),
                        &g.row_rule_inset_junction_end,
                    )
                };
                (phys_left, phys_right)
            } else {
                let phys_left = if start_is_cap {
                    apply_cap_min(col_tracks[0].0, &g.row_rule_inset_cap_start)
                } else {
                    apply_junction_min(
                        col_tracks[c_start].0,
                        col_gap_center[c_start - 1],
                        col_gap_size[c_start - 1],
                        col_rule_eff_w(c_start - 1),
                        &g.row_rule_inset_junction_start,
                    )
                };
                let phys_right = if end_is_cap {
                    apply_cap_max(col_tracks[ncols - 1].1, &g.row_rule_inset_cap_end)
                } else {
                    apply_junction_max(
                        col_tracks[c_end - 1].1,
                        col_gap_center[c_end - 1],
                        col_gap_size[c_end - 1],
                        col_rule_eff_w(c_end - 1),
                        &g.row_rule_inset_junction_end,
                    )
                };
                (phys_left, phys_right)
            };
            push_segment(&mut row_items, false, center, x0, x1, width, style, color, s.paint_opacity);
            c = c_end;
        }
    }

    combine_overlap(g.rule_overlap, col_items, row_items)
}

/// Geometry of a single flex line for gap decorations.
pub(crate) struct FlexLineGeom {
    /// Cross-axis start and end (y-range for row flex, x-range for column flex).
    pub cross_start: f32,
    pub cross_end: f32,
    /// Main-axis item `(start, end)` intervals sorted in ascending coordinate order.
    pub items: Vec<(f32, f32)>,
}

/// Emit `DisplayItem::GapRule`s for a CSS Flexbox container.
///
/// - `is_row`: `true` for `row`/`row-reverse`, `false` for `column`/`column-reverse`.
/// - `main_reversed`: `true` if main-axis items are placed in decreasing coordinate order
///   (e.g. `row-reverse` in LTR, `row` in RTL, `column-reverse`).
/// - `cross_reversed`: `true` if flex lines progress in decreasing coordinate order
///   (e.g. `wrap-reverse` in row flex, or `direction: rtl` XOR `wrap-reverse` in column flex).
pub(crate) fn flex_gap_rules(
    s: &ComputedStyle,
    is_row: bool,
    main_start: f32,
    main_end: f32,
    main_reversed: bool,
    cross_reversed: bool,
    lines: &[FlexLineGeom],
) -> Vec<DisplayItem> {
    let Some(g) = active_gaps(s) else { return Vec::new() };
    if lines.is_empty() {
        return Vec::new();
    }

    let rtl = s.direction.is_rtl();
    let n_lines = lines.len();
    let n_cross_gaps = n_lines.saturating_sub(1);

    // Cross-axis gaps: row-rule when is_row, column-rule when !is_row.
    let cross_widths = if is_row {
        g.row_rule_width.resolve_for_count(n_cross_gaps)
    } else {
        g.column_rule_width.resolve_for_count(n_cross_gaps)
    };
    let cross_styles = if is_row {
        g.row_rule_style.resolve_for_count(n_cross_gaps)
    } else {
        g.column_rule_style.resolve_for_count(n_cross_gaps)
    };
    let cross_colors = if is_row {
        g.row_rule_color.resolve_for_count(n_cross_gaps)
    } else {
        g.column_rule_color.resolve_for_count(n_cross_gaps)
    };
    let cross_break = if is_row { g.row_rule_break } else { g.column_rule_break };

    let cross_gap_center: Vec<f32> = (0..n_cross_gaps)
        .map(|l| (lines[l].cross_end + lines[l + 1].cross_start) * 0.5)
        .collect();
    let cross_gap_size: Vec<f32> = (0..n_cross_gaps)
        .map(|l| (lines[l + 1].cross_start - lines[l].cross_end).max(0.0))
        .collect();

    let (cross_cap_s, cross_cap_e, cross_junc_s, cross_junc_e) = if is_row {
        (
            &g.row_rule_inset_cap_start,
            &g.row_rule_inset_cap_end,
            &g.row_rule_inset_junction_start,
            &g.row_rule_inset_junction_end,
        )
    } else {
        (
            &g.column_rule_inset_cap_start,
            &g.column_rule_inset_cap_end,
            &g.column_rule_inset_junction_start,
            &g.column_rule_inset_junction_end,
        )
    };
    let (main_cap_s, main_cap_e, main_junc_s, main_junc_e) = if is_row {
        (
            &g.column_rule_inset_cap_start,
            &g.column_rule_inset_cap_end,
            &g.column_rule_inset_junction_start,
            &g.column_rule_inset_junction_end,
        )
    } else {
        (
            &g.row_rule_inset_cap_start,
            &g.row_rule_inset_cap_end,
            &g.row_rule_inset_junction_start,
            &g.row_rule_inset_junction_end,
        )
    };

    // Precompute per-line main-axis gaps (sorted in ascending physical coordinate order)
    // along with each gap's resolved effective rule width (for cross-axis intersection breaking).
    struct LineMainGap {
        g0: f32,
        g1: f32,
        width: f32,
        style: RuleStyle,
        color: slop_style::values::Color,
    }
    let mut line_gaps: Vec<Vec<LineMainGap>> = Vec::with_capacity(n_lines);
    for line in lines {
        let n_main_gaps = line.items.len().saturating_sub(1);
        if n_main_gaps == 0 {
            line_gaps.push(Vec::new());
            continue;
        }
        let m_widths = if is_row {
            g.column_rule_width.resolve_for_count(n_main_gaps)
        } else {
            g.row_rule_width.resolve_for_count(n_main_gaps)
        };
        let m_styles = if is_row {
            g.column_rule_style.resolve_for_count(n_main_gaps)
        } else {
            g.row_rule_style.resolve_for_count(n_main_gaps)
        };
        let m_colors = if is_row {
            g.column_rule_color.resolve_for_count(n_main_gaps)
        } else {
            g.row_rule_color.resolve_for_count(n_main_gaps)
        };
        let mut lg = Vec::with_capacity(n_main_gaps);
        for phys_i in 0..n_main_gaps {
            let val_i = if main_reversed { n_main_gaps - 1 - phys_i } else { phys_i };
            lg.push(LineMainGap {
                g0: line.items[phys_i].1,
                g1: line.items[phys_i + 1].0,
                width: m_widths[val_i],
                style: m_styles[val_i],
                color: m_colors[val_i].resolve(s.color),
            });
        }
        line_gaps.push(lg);
    }

    // Cross-axis rules (horizontal when is_row, vertical when !is_row).
    let cross_horiz_rtl = is_row && rtl;
    let mut cross_items = Vec::new();
    for l in 0..n_cross_gaps {
        let val_l = if cross_reversed { n_cross_gaps - 1 - l } else { l };
        let style = cross_styles[val_l];
        let width = cross_widths[val_l];
        if !style.is_visible() || width <= 0.0 {
            continue;
        }
        let color = cross_colors[val_l].resolve(s.color);
        let center = cross_gap_center[l];

        if cross_break == RuleBreak::Intersection {
            // Collect crossing main-axis gutters from the two adjacent lines `l` and `l + 1`.
            let mut crossings: Vec<(f32, f32, f32)> = Vec::new();
            for adj in [&line_gaps[l], &line_gaps[l + 1]] {
                for mg in adj {
                    let eff_w = if mg.style.is_visible() && mg.width > 0.0 { mg.width } else { 0.0 };
                    crossings.push((mg.g0, mg.g1, eff_w));
                }
            }
            crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
            // Merge overlapping/coincident crossing gutters.
            let mut merged: Vec<(f32, f32, f32)> = Vec::new();
            for (g0, g1, ew) in crossings {
                if let Some(last) = merged.last_mut() {
                    if g0 <= last.1 + 0.01 {
                        last.1 = last.1.max(g1);
                        last.2 = last.2.max(ew);
                        continue;
                    }
                }
                merged.push((g0, g1, ew));
            }

            // Emit segments between `[main_start, merged[0].0]`, `[merged[i].1, merged[i+1].0]`, ..., `[merged.last().1, main_end]`.
            let n_segs = merged.len() + 1;
            for seg_i in 0..n_segs {
                let min_is_cap = seg_i == 0;
                let max_is_cap = seg_i + 1 == n_segs;
                let (min_cap_in, max_cap_in, min_junc_in, max_junc_in) = if cross_horiz_rtl {
                    (cross_cap_e, cross_cap_s, cross_junc_e, cross_junc_s)
                } else {
                    (cross_cap_s, cross_cap_e, cross_junc_s, cross_junc_e)
                };
                let p0 = if min_is_cap {
                    apply_cap_min(main_start, min_cap_in)
                } else {
                    let (cg0, cg1, cw) = merged[seg_i - 1];
                    apply_junction_min(cg1, (cg0 + cg1) * 0.5, (cg1 - cg0).max(0.0), cw, min_junc_in)
                };
                let p1 = if max_is_cap {
                    apply_cap_max(main_end, max_cap_in)
                } else {
                    let (cg0, cg1, cw) = merged[seg_i];
                    apply_junction_max(cg0, (cg0 + cg1) * 0.5, (cg1 - cg0).max(0.0), cw, max_junc_in)
                };
                push_segment(&mut cross_items, !is_row, center, p0, p1, width, style, color, s.paint_opacity);
            }
        } else {
            let (p0, p1) = if cross_horiz_rtl {
                (apply_cap_min(main_start, cross_cap_e), apply_cap_max(main_end, cross_cap_s))
            } else {
                (apply_cap_min(main_start, cross_cap_s), apply_cap_max(main_end, cross_cap_e))
            };
            push_segment(&mut cross_items, !is_row, center, p0, p1, width, style, color, s.paint_opacity);
        }
    }

    // Main-axis rules (vertical when is_row, horizontal when !is_row).
    let main_horiz_rtl = !is_row && rtl;
    let mut main_items = Vec::new();
    for (l, line) in lines.iter().enumerate() {
        if line_gaps[l].is_empty() {
            continue;
        }
        let min_is_cap = l == 0;
        let max_is_cap = l + 1 == n_lines;
        let (min_cap_in, max_cap_in, min_junc_in, max_junc_in) = if main_horiz_rtl {
            (main_cap_e, main_cap_s, main_junc_e, main_junc_s)
        } else {
            (main_cap_s, main_cap_e, main_junc_s, main_junc_e)
        };
        let start_cw = if min_is_cap {
            0.0
        } else {
            let vl = if cross_reversed { n_cross_gaps - l } else { l - 1 };
            if cross_styles[vl].is_visible() { cross_widths[vl] } else { 0.0 }
        };
        let end_cw = if max_is_cap {
            0.0
        } else {
            let vl = if cross_reversed { n_cross_gaps - 1 - l } else { l };
            if cross_styles[vl].is_visible() { cross_widths[vl] } else { 0.0 }
        };

        let seg_s = if min_is_cap {
            apply_cap_min(line.cross_start, min_cap_in)
        } else {
            apply_junction_min(line.cross_start, cross_gap_center[l - 1], cross_gap_size[l - 1], start_cw, min_junc_in)
        };
        let seg_e = if max_is_cap {
            apply_cap_max(line.cross_end, max_cap_in)
        } else {
            apply_junction_max(line.cross_end, cross_gap_center[l], cross_gap_size[l], end_cw, max_junc_in)
        };

        for mg in &line_gaps[l] {
            if !mg.style.is_visible() || mg.width <= 0.0 {
                continue;
            }
            let center = (mg.g0 + mg.g1) * 0.5;
            push_segment(&mut main_items, is_row, center, seg_s, seg_e, mg.width, mg.style, mg.color, s.paint_opacity);
        }
    }

    let (col_items, row_items) = if is_row { (main_items, cross_items) } else { (cross_items, main_items) };
    combine_overlap(g.rule_overlap, col_items, row_items)
}

/// A placed item in a `display: grid-lanes` (masonry) container.
pub(crate) struct GridLanesItem {
    /// 0-based first non-collapsed lane index (in logical lane order).
    pub lane_start: usize,
    /// Number of non-collapsed lanes spanned (>= 1).
    pub lane_span: usize,
    /// Stacking-axis outer extent `(start, end)` in physical coordinates
    /// (`y` for column lanes, `x` for row lanes).
    pub stack_start: f32,
    pub stack_end: f32,
}

/// Emit `DisplayItem::GapRule`s for a `display: grid-lanes` (masonry) container.
///
/// - `is_col_lanes`: `true` for column lanes (vertical grid-axis rules, horizontal stacking-axis
///   rules), `false` for row lanes (horizontal grid-axis rules, vertical stacking-axis rules).
/// - `tracks`: `(start, end)` for each non-collapsed lane in logical order
///   (left-to-right in LTR / right-to-left in RTL for column lanes; top-to-bottom for row lanes).
/// - `stack_cap_start`, `stack_cap_end`: stacking-axis container content bounds (`cy..cy+used_h`
///   for column lanes; `cx..cx+used_w` for row lanes).
pub(crate) fn grid_lanes_gap_rules(
    s: &ComputedStyle,
    is_col_lanes: bool,
    tracks: &[(f32, f32)],
    stack_cap_start: f32,
    stack_cap_end: f32,
    items: &[GridLanesItem],
) -> Vec<DisplayItem> {
    let Some(g) = active_gaps(s) else { return Vec::new() };
    let n_lanes = tracks.len();
    if n_lanes == 0 || stack_cap_end <= stack_cap_start {
        return Vec::new();
    }

    let rtl = s.direction.is_rtl();
    let grid_rtl = is_col_lanes && (if n_lanes >= 2 { tracks[0].0 > tracks[1].0 } else { rtl });
    let stack_rtl = !is_col_lanes && rtl;

    let n_grid_gaps = n_lanes.saturating_sub(1);
    let (grid_widths, grid_styles, grid_colors, grid_break, grid_vis) = if is_col_lanes {
        (
            g.column_rule_width.resolve_for_count(n_grid_gaps),
            g.column_rule_style.resolve_for_count(n_grid_gaps),
            g.column_rule_color.resolve_for_count(n_grid_gaps),
            g.column_rule_break,
            g.column_rule_visibility_items,
        )
    } else {
        (
            g.row_rule_width.resolve_for_count(n_grid_gaps),
            g.row_rule_style.resolve_for_count(n_grid_gaps),
            g.row_rule_color.resolve_for_count(n_grid_gaps),
            g.row_rule_break,
            g.row_rule_visibility_items,
        )
    };
    let (grid_cap_s, grid_cap_e, grid_junc_s, grid_junc_e) = if is_col_lanes {
        (
            &g.column_rule_inset_cap_start,
            &g.column_rule_inset_cap_end,
            &g.column_rule_inset_junction_start,
            &g.column_rule_inset_junction_end,
        )
    } else {
        (
            &g.row_rule_inset_cap_start,
            &g.row_rule_inset_cap_end,
            &g.row_rule_inset_junction_start,
            &g.row_rule_inset_junction_end,
        )
    };
    let (stack_cap_s, stack_cap_e, stack_junc_s, stack_junc_e) = if is_col_lanes {
        (
            &g.row_rule_inset_cap_start,
            &g.row_rule_inset_cap_end,
            &g.row_rule_inset_junction_start,
            &g.row_rule_inset_junction_end,
        )
    } else {
        (
            &g.column_rule_inset_cap_start,
            &g.column_rule_inset_cap_end,
            &g.column_rule_inset_junction_start,
            &g.column_rule_inset_junction_end,
        )
    };
    let (stack_w_list, stack_s_list, stack_c_list) = if is_col_lanes {
        (&g.row_rule_width, &g.row_rule_style, &g.row_rule_color)
    } else {
        (&g.column_rule_width, &g.column_rule_style, &g.column_rule_color)
    };

    // Grid-axis gap bounds (between lane k and lane k + 1).
    let grid_gap_bounds: Vec<(f32, f32)> = (0..n_grid_gaps)
        .map(|k| {
            if grid_rtl {
                (tracks[k + 1].1, tracks[k].0)
            } else {
                (tracks[k].1, tracks[k + 1].0)
            }
        })
        .collect();
    let grid_gap_center: Vec<f32> = grid_gap_bounds.iter().map(|&(a, b)| (a + b) * 0.5).collect();
    let grid_gap_size: Vec<f32> = grid_gap_bounds.iter().map(|&(a, b)| (b - a).max(0.0)).collect();
    let grid_rule_eff_w = |k: usize| -> f32 {
        if k < n_grid_gaps && grid_styles[k].is_visible() && grid_widths[k] > 0.0 {
            grid_widths[k]
        } else {
            0.0
        }
    };

    // Per-lane item extents sorted by physical stacking coordinate.
    let mut lane_items: Vec<Vec<(f32, f32)>> = vec![Vec::new(); n_lanes];
    for it in items {
        let l0 = it.lane_start.min(n_lanes);
        let l1 = (it.lane_start + it.lane_span).min(n_lanes);
        for l in l0..l1 {
            lane_items[l].push((it.stack_start, it.stack_end));
        }
    }
    for li in &mut lane_items {
        li.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    }

    // 1. Stacking-axis rules (per lane): consecutive items in each lane form stacking-axis gutters.
    // Record `(g0, g1, eff_rule_w)` per lane for grid-axis junction/intersection calculations.
    let mut lane_stack_gaps: Vec<Vec<(f32, f32, f32)>> = vec![Vec::new(); n_lanes];
    let mut stack_items_out = Vec::new();
    for l in 0..n_lanes {
        let li = &lane_items[l];
        let mut gutters: Vec<(f32, f32)> = Vec::new();
        for w in li.windows(2) {
            if w[1].0 >= w[0].1 - 0.01 {
                gutters.push((w[0].1, w[1].0));
            }
        }
        let n_sg = gutters.len();
        if n_sg == 0 {
            continue;
        }
        let sws = stack_w_list.resolve_for_count(n_sg);
        let sss = stack_s_list.resolve_for_count(n_sg);
        let scs = stack_c_list.resolve_for_count(n_sg);

        let start_is_cap = l == 0;
        let end_is_cap = l + 1 == n_lanes;
        let (seg_p0, seg_p1) = if grid_rtl {
            // Horizontal stacking rule in RTL column-lanes:
            // logical start = physical right (`tracks[l].1`), logical end = physical left (`tracks[l].0`).
            let phys_right = if start_is_cap {
                apply_cap_max(tracks[0].1, stack_cap_s)
            } else {
                apply_junction_max(
                    tracks[l].1,
                    grid_gap_center[l - 1],
                    grid_gap_size[l - 1],
                    grid_rule_eff_w(l - 1),
                    stack_junc_s,
                )
            };
            let phys_left = if end_is_cap {
                apply_cap_min(tracks[n_lanes - 1].0, stack_cap_e)
            } else {
                apply_junction_min(
                    tracks[l].0,
                    grid_gap_center[l],
                    grid_gap_size[l],
                    grid_rule_eff_w(l),
                    stack_junc_e,
                )
            };
            (phys_left, phys_right)
        } else {
            let phys_min = if start_is_cap {
                apply_cap_min(tracks[0].0, stack_cap_s)
            } else {
                apply_junction_min(
                    tracks[l].0,
                    grid_gap_center[l - 1],
                    grid_gap_size[l - 1],
                    grid_rule_eff_w(l - 1),
                    stack_junc_s,
                )
            };
            let phys_max = if end_is_cap {
                apply_cap_max(tracks[n_lanes - 1].1, stack_cap_e)
            } else {
                apply_junction_max(
                    tracks[l].1,
                    grid_gap_center[l],
                    grid_gap_size[l],
                    grid_rule_eff_w(l),
                    stack_junc_e,
                )
            };
            (phys_min, phys_max)
        };

        for (i, &(g0, g1)) in gutters.iter().enumerate() {
            let val_i = if stack_rtl { n_sg - 1 - i } else { i };
            let st = sss[val_i];
            let w = sws[val_i];
            let eff_w = if st.is_visible() && w > 0.0 { w } else { 0.0 };
            lane_stack_gaps[l].push((g0, g1, eff_w));
            if eff_w <= 0.0 {
                continue;
            }
            let color = scs[val_i].resolve(s.color);
            let center = (g0 + g1) * 0.5;
            // Stacking-axis rule is horizontal when `is_col_lanes` (`vertical = false`),
            // vertical when `!is_col_lanes` (`vertical = true`).
            push_segment(&mut stack_items_out, !is_col_lanes, center, seg_p0, seg_p1, w, st, color, s.paint_opacity);
        }
    }

    // 2. Grid-axis rules (between lane k and lane k + 1).
    let mut grid_items_out = Vec::new();
    for k in 0..n_grid_gaps {
        let style = grid_styles[k];
        let width = grid_widths[k];
        if !style.is_visible() || width <= 0.0 {
            continue;
        }
        let color = grid_colors[k].resolve(s.color);
        let center = grid_gap_center[k];

        // Determine active stacking extent for `rule-visibility-items`.
        let lane_a_span = lane_items[k]
            .first()
            .zip(lane_items[k].last())
            .map(|(f, l)| (f.0, l.1));
        let lane_b_span = lane_items[k + 1]
            .first()
            .zip(lane_items[k + 1].last())
            .map(|(f, l)| (f.0, l.1));

        let (eff_cap_start, eff_cap_end) = match grid_vis {
            RuleVisibilityItems::All | RuleVisibilityItems::Normal => (stack_cap_start, stack_cap_end),
            RuleVisibilityItems::Around => match (lane_a_span, lane_b_span) {
                (Some((a0, a1)), Some((b0, b1))) => (a0.min(b0), a1.max(b1)),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => continue,
            },
            RuleVisibilityItems::Between => match (lane_a_span, lane_b_span) {
                (Some((a0, a1)), Some((b0, b1))) => {
                    let s0 = a0.max(b0);
                    let s1 = a1.min(b1);
                    if s1 <= s0 {
                        continue;
                    }
                    (s0, s1)
                }
                _ => continue,
            },
        };

        let (min_cap_in, max_cap_in, min_junc_in, max_junc_in) = if stack_rtl {
            (grid_cap_e, grid_cap_s, grid_junc_e, grid_junc_s)
        } else {
            (grid_cap_s, grid_cap_e, grid_junc_s, grid_junc_e)
        };

        if grid_break == RuleBreak::None {
            let p0 = apply_cap_min(eff_cap_start, min_cap_in);
            let p1 = apply_cap_max(eff_cap_end, max_cap_in);
            push_segment(&mut grid_items_out, is_col_lanes, center, p0, p1, width, style, color, s.paint_opacity);
            continue;
        }

        // Collect break intervals along `[eff_cap_start, eff_cap_end]`.
        // Each break carries:
        // - `b0`: physical end of the segment before the break (track edge)
        // - `b1`: physical start of the segment after the break (track edge)
        // - `pre_gutter`: `(g0, g1, eff_w)` of the crossing gutter at `b0`
        // - `post_gutter`: `(g0, g1, eff_w)` of the crossing gutter at `b1`
        struct BreakSpan {
            b0: f32,
            b1: f32,
            pre_g: (f32, f32, f32),
            post_g: (f32, f32, f32),
        }
        let mut breaks: Vec<BreakSpan> = Vec::new();

        // Spanners crossing gap `k` block the rule under both `Normal` and `Intersection`.
        let adj_gaps: Vec<(f32, f32, f32)> = lane_stack_gaps[k]
            .iter()
            .chain(&lane_stack_gaps[k + 1])
            .copied()
            .collect();
        for it in items {
            if it.lane_start <= k && it.lane_start + it.lane_span > k + 1 {
                // Find the crossing gutter immediately before and after this spanner.
                let pre = adj_gaps
                    .iter()
                    .filter(|&&(g0, g1, _)| (g1 - it.stack_start).abs() <= 0.5 && g0 <= it.stack_start + 0.01)
                    .copied()
                    .max_by(|a, b| a.0.total_cmp(&b.0))
                    .unwrap_or((it.stack_start, it.stack_start, 0.0));
                let post = adj_gaps
                    .iter()
                    .filter(|&&(g0, g1, _)| (g0 - it.stack_end).abs() <= 0.5 && g1 >= it.stack_end - 0.01)
                    .copied()
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .unwrap_or((it.stack_end, it.stack_end, 0.0));
                breaks.push(BreakSpan {
                    b0: pre.0.min(it.stack_start),
                    b1: post.1.max(it.stack_end),
                    pre_g: pre,
                    post_g: post,
                });
            }
        }

        // Under `RuleBreak::Intersection`, also break at every adjacent stacking-axis gutter.
        if grid_break == RuleBreak::Intersection {
            for &(g0, g1, ew) in &adj_gaps {
                breaks.push(BreakSpan {
                    b0: g0,
                    b1: g1,
                    pre_g: (g0, g1, ew),
                    post_g: (g0, g1, ew),
                });
            }
        }

        breaks.sort_by(|a, b| a.b0.total_cmp(&b.b0).then_with(|| a.b1.total_cmp(&b.b1)));
        // Merge overlapping breaks.
        let mut merged: Vec<BreakSpan> = Vec::new();
        for br in breaks {
            if let Some(last) = merged.last_mut() {
                if br.b0 <= last.b1 + 0.01 {
                    if br.b1 > last.b1 {
                        last.b1 = br.b1;
                        last.post_g = br.post_g;
                    }
                    continue;
                }
            }
            merged.push(br);
        }

        // Emit segments between breaks within `[eff_cap_start, eff_cap_end]`.
        let mut cur_start = eff_cap_start;
        let mut start_junction: Option<(f32, f32, f32)> = None;
        for br in &merged {
            if br.b1 <= eff_cap_start + 0.01 {
                continue;
            }
            if br.b0 >= eff_cap_end - 0.01 {
                break;
            }
            if br.b0 > cur_start + 0.01 {
                let p0 = match start_junction {
                    None => apply_cap_min(cur_start, min_cap_in),
                    Some((g0, g1, cw)) => apply_junction_min(cur_start, (g0 + g1) * 0.5, (g1 - g0).max(0.0), cw, min_junc_in),
                };
                let (pg0, pg1, pcw) = br.pre_g;
                let p1 = apply_junction_max(br.b0, (pg0 + pg1) * 0.5, (pg1 - pg0).max(0.0), pcw, max_junc_in);
                push_segment(&mut grid_items_out, is_col_lanes, center, p0, p1, width, style, color, s.paint_opacity);
            }
            cur_start = br.b1;
            start_junction = Some(br.post_g);
        }
        if eff_cap_end > cur_start + 0.01 {
            let p0 = match start_junction {
                None => apply_cap_min(cur_start, min_cap_in),
                Some((g0, g1, cw)) => apply_junction_min(cur_start, (g0 + g1) * 0.5, (g1 - g0).max(0.0), cw, min_junc_in),
            };
            let p1 = apply_cap_max(eff_cap_end, max_cap_in);
            push_segment(&mut grid_items_out, is_col_lanes, center, p0, p1, width, style, color, s.paint_opacity);
        }
    }

    let (col_items, row_items) = if is_col_lanes {
        (grid_items_out, stack_items_out)
    } else {
        (stack_items_out, grid_items_out)
    };
    combine_overlap(g.rule_overlap, col_items, row_items)
}

/// Emit `DisplayItem::GapRule`s for a Multicol container (single-row or `column-wrap: wrap` multi-row).
#[allow(clippy::too_many_arguments)]
pub(crate) fn multicol_gap_rules(
    s: &ComputedStyle,
    cx: f32,
    top: f32,
    row_h: f32,
    row_step: f32,
    num_rows: usize,
    col_w: f32,
    step: f32,
    n_per_row: usize,
    occupied: &[bool],
    rtl: bool,
) -> Vec<DisplayItem> {
    if num_rows == 0 || row_h <= 0.0 || occupied.is_empty() {
        return Vec::new();
    }
    let ncols = if num_rows > 1 {
        n_per_row
    } else {
        occupied.len()
    };
    if ncols == 0 {
        return Vec::new();
    }

    let col_tracks: Vec<(f32, f32)> = (0..ncols)
        .map(|k| {
            let x0 = if rtl {
                cx + (n_per_row as f32 - 1.0 - k as f32) * step
            } else {
                cx + k as f32 * step
            };
            (x0, x0 + col_w)
        })
        .collect();

    let row_tracks: Vec<(f32, f32)> = (0..num_rows)
        .map(|r| {
            let y0 = top + r as f32 * row_step;
            (y0, y0 + row_h)
        })
        .collect();

    let mut spans = Vec::new();
    for r in 0..num_rows {
        for c in 0..ncols {
            let idx = r * ncols + c;
            if occupied.get(idx).copied().unwrap_or(false) {
                spans.push((c, c + 1, r, r + 1));
            }
        }
    }

    grid_or_multicol_rules(s, &col_tracks, &row_tracks, &spans, true)
}
