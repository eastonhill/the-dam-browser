//! CSS Grid Layout (level 1), simplified: explicit tracks with lengths,
//! percentages, `fr`, `auto`, `min-content`/`max-content`, `minmax()`,
//! `fit-content()` and `repeat()` (including auto-fill/auto-fit); implicit
//! tracks; placement by line number, span, named line and named area;
//! sparse and dense auto-placement in row or column flow; track
//! distribution by `justify-content`/`align-content`; item alignment
//! (including baselines) and gaps.

use crate::block::{BlockResult, Place};
use crate::boxes::{BlockBox, Content, Kind};
use crate::{Engine, Mark, margin};
use crate::flex::distribute;
use slop_style::{Align, ComputedStyle, ContentAlign, GridLine, Justify, Size, Track, TrackList, TrackSize};
use std::collections::HashMap;

/// A named area: (row start, row end, column start, column end), 0-based lines.
type Area = (usize, usize, usize, usize);

fn areas(rows: &[Vec<String>]) -> HashMap<&str, Area> {
    let mut out: HashMap<&str, Area> = HashMap::new();
    for (r, row) in rows.iter().enumerate() {
        for (c, name) in row.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let a = out.entry(name.as_str()).or_insert((r, r + 1, c, c + 1));
            a.0 = a.0.min(r);
            a.1 = a.1.max(r + 1);
            a.2 = a.2.min(c);
            a.3 = a.3.max(c + 1);
        }
    }
    out
}

/// Expand `repeat(auto-fill, ...)` for the space available. Returns the
/// tracks, the range of auto-fit tracks (those collapse when empty) and the
/// named lines at their final positions. `intrinsic` is the size of
/// repeated tracks that have no fixed one (grid-lanes sizes those from its
/// items).
fn expand_sized(list: &TrackList, avail: Option<f32>, gap: f32, intrinsic: Option<f32>) -> (Vec<Track>, std::ops::Range<usize>, Vec<(String, usize)>) {
    expand_in(list, avail, 0.0, gap, intrinsic)
}

/// [`expand_sized`] for a grid whose size may be indefinite: then `avail`
/// is its definite max size, if any, and the repetitions are the fewest
/// that reach `min`, its min size (CSS Grid 1 §7.2.3.2).
fn expand_in(list: &TrackList, avail: Option<f32>, min: f32, gap: f32, intrinsic: Option<f32>) -> (Vec<Track>, std::ops::Range<usize>, Vec<(String, usize)>) {
    let Some((at, repeat, fit)) = &list.auto_repeat else { return (list.tracks.clone(), 0..0, list.names.clone()) };
    let basis = avail.unwrap_or(min);
    // Each track counts at its max sizing function if definite, floored by
    // a definite min, else at its min sizing function.
    let len = |s: &TrackSize| match s {
        TrackSize::Len(l) if !l.has_percentage() || avail.is_some() || min > 0.0 => Some(l.resolve(basis)),
        _ => None,
    };
    let fixed = |t: &Track| match (len(&t.max), len(&t.min)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        _ => intrinsic,
    };
    let mut count = 1usize;
    let others: f32 = list.tracks.iter().filter_map(fixed).sum();
    let sizes: Option<Vec<f32>> = repeat.iter().map(fixed).collect();
    if let Some(sizes) = sizes {
        let per = sizes.iter().sum::<f32>() + gap * repeat.len() as f32;
        if per > 0.0 {
            if let Some(avail) = avail {
                let room = avail - others - gap * list.tracks.len() as f32 + gap;
                count = ((room / per).floor() as usize).clamp(1, 500);
            } else if min > 0.0 {
                let room = min - others - gap * list.tracks.len() as f32 + gap;
                count = ((room / per).ceil() as usize).clamp(1, 500);
            }
        }
    }
    let mut tracks = list.tracks[..*at].to_vec();
    for _ in 0..count {
        tracks.extend(repeat.iter().cloned());
    }
    let end = tracks.len();
    tracks.extend(list.tracks[*at..].iter().cloned());
    let shift = (count - 1) * repeat.len();
    // Names before the repetitions, in each of them, then after them.
    let mut names: Vec<(String, usize)> = list.names.iter().filter(|(_, i)| *i <= *at).cloned().collect();
    for k in 0..count {
        names.extend(list.repeat_names.iter().map(|(n, i)| (n.clone(), at + k * repeat.len() + i)));
    }
    names.extend(list.names.iter().filter(|(_, i)| *i > *at).map(|(n, i)| (n.clone(), i + shift)));
    names.sort_by_key(|n| n.1);
    (tracks, if *fit { *at..end } else { 0..0 }, names)
}

/// Where a grid-lanes item spanning `span` lanes goes: among the places
/// whose lanes reach no further than the shortest place plus `tolerance`,
/// the first from `cursor` on (after the previous item), wrapping round.
/// Skips any placement overlapping a collapsed `auto-fit` track when a
/// non-collapsed placement exists.
fn lane(running: &[f32], collapsed: &[bool], span: usize, tolerance: f32, cursor: usize) -> usize {
    let n = running.len();
    let span = span.min(n).max(1);
    let places = n + 1 - span;
    let is_collapsed = |c: usize| (c..c + span).any(|k| collapsed.get(k).copied().unwrap_or(false));
    let has_open = (0..places).any(|c| !is_collapsed(c));
    let reach = |c: usize| running[c..c + span].iter().copied().fold(0.0f32, f32::max);
    let shortest = (0..places)
        .filter(|&c| !has_open || !is_collapsed(c))
        .map(reach)
        .fold(f32::INFINITY, f32::min);
    (0..places)
        .map(|i| (cursor + i) % places)
        .find(|&c| (!has_open || !is_collapsed(c)) && reach(c) <= shortest + tolerance + 0.01)
        .unwrap_or(0)
}

/// Determine which `auto-fit` tracks collapse in a `grid-lanes` container
/// (CSS Grid 3 §2.2): a track in `fit_range` stays open if covered by an
/// explicitly placed item or if its index is within the total span of all
/// auto-placed items.
fn lanes_collapsed(n: usize, fit_range: &std::ops::Range<usize>, placement: &[(Option<usize>, usize)]) -> Vec<bool> {
    if fit_range.is_empty() {
        return vec![false; n];
    }
    let mut occupied = vec![false; n];
    for (i, occ) in occupied.iter_mut().enumerate() {
        if !fit_range.contains(&i) {
            *occ = true;
        }
    }
    let mut auto_span_sum = 0usize;
    for &(pos, span) in placement {
        if let Some(start) = pos {
            for k in start..(start + span).min(n) {
                occupied[k] = true;
            }
        } else {
            auto_span_sum = auto_span_sum.saturating_add(span);
        }
    }
    for occ in occupied.iter_mut().take(auto_span_sum.min(n)) {
        *occ = true;
    }
    occupied.into_iter().map(|occ| !occ).collect()
}

/// Estimate an item's track span before `auto-repeat` expansion (CSS Grid 3 §2.2.1).
fn estimate_item_span(lines: &[GridLine; 2], item: &BlockBox, axis: usize) -> usize {
    if is_subgrid(item, axis) {
        let list = if axis == 0 { &item.style.grid_template_columns } else { &item.style.grid_template_rows };
        if let Some(k) = subgrid_span(lines, list) {
            return k.max(1);
        }
    }
    match (&lines[0], &lines[1]) {
        (GridLine::Span(k), _) | (_, GridLine::Span(k)) => (*k as usize).max(1),
        (GridLine::Line(a), GridLine::Line(b)) if (*a > 0) == (*b > 0) && *a != *b => (a - b).unsigned_abs() as usize,
        _ => 1,
    }
}

/// Hypothetical track size for an intrinsic `repeat(auto-fill | auto-fit, ...)`
/// track in `grid-lanes` (CSS Grid 3 §2.2.1), dividing spanning items'
/// contributions across their span.
fn intrinsic_auto_repeat_size(list: &TrackList, avail: Option<f32>, gap: f32, item_sizes: &[(f32, f32, usize)]) -> Option<f32> {
    let (_, repeat, _) = list.auto_repeat.as_ref()?;
    let definite = |s: &TrackSize| matches!(s, TrackSize::Len(l) if !l.has_percentage() || avail.is_some());
    let intr_track = repeat.iter().find(|t| !definite(&t.min) && !definite(&t.max))?;
    let use_min = matches!(intr_track.max, TrackSize::MinContent)
        || (matches!(intr_track.max, TrackSize::Fr(_)) && matches!(intr_track.min, TrackSize::MinContent));
    let fit_cap = match &intr_track.max {
        TrackSize::FitContent(l) if !l.has_percentage() || avail.is_some() => Some(l.resolve(avail.unwrap_or(0.0)).max(0.0)),
        _ => None,
    };
    let mut best = 0.0f32;
    for &(min_c, max_c, span) in item_sizes {
        let s = span.max(1) as f32;
        let g = gap * (s - 1.0);
        let min_per = ((min_c - g) / s).max(0.0);
        let max_per = ((max_c - g) / s).max(0.0);
        let v = if use_min {
            min_per
        } else if let Some(cap) = fit_cap {
            max_per.min(cap).max(min_per)
        } else {
            max_per
        };
        best = best.max(v);
    }
    (best > 0.0).then_some(best)
}

/// The grid lines along one axis that have names: explicit `[name]`s plus
/// the implicit `area-start` / `area-end` lines of named areas.
struct Lines<'a> {
    names: Vec<(String, usize)>,
    areas: HashMap<&'a str, (usize, usize)>,
    /// Number of lines in the explicit grid.
    explicit: usize,
}

impl Lines<'_> {
    /// Indices of the lines called `name`, in order.
    fn all(&self, name: &str) -> Vec<usize> {
        let mut v: Vec<usize> = self.names.iter().filter(|(l, _)| l == name).map(|l| l.1).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// A named grid line (CSS Grid 8.3.1): an area's edge, `name-start` /
    /// `name-end` lines (which also make an implicit area), or a line called `name`.
    fn named(&self, name: &str, end: bool) -> Option<usize> {
        if let Some(a) = self.areas.get(name) {
            return Some(if end { a.1 } else { a.0 });
        }
        let suffixed = format!("{name}-{}", if end { "end" } else { "start" });
        self.all(&suffixed).first().or(self.all(name).first()).copied()
    }

    /// `<name> <n>`: the nth line called `name`. Lines past the explicit
    /// grid all count as having every name (CSS Grid 8.3.1).
    fn nth(&self, name: &str, n: i32) -> i64 {
        let all = self.all(name);
        if n > 0 {
            let n = n as usize;
            match all.get(n - 1) {
                Some(&l) => l as i64,
                None => (self.explicit - 1 + n - all.len()) as i64,
            }
        } else {
            let n = n.unsigned_abs() as usize;
            match all.len().checked_sub(n) {
                Some(i) => all[i] as i64,
                None => -((n - all.len()) as i64),
            }
        }
    }

    /// `span <name> <n>` from line `from`, forwards or backwards.
    fn span_to(&self, name: &str, n: u32, from: i64, forward: bool) -> usize {
        let all = self.all(name);
        let mut hits: Vec<i64> = if forward { all.iter().map(|&l| l as i64).filter(|&l| l > from).collect() } else { all.iter().rev().map(|&l| l as i64).filter(|&l| l < from).collect() };
        let n = n as usize;
        let line = if hits.len() >= n {
            hits.swap_remove(n - 1)
        } else if forward {
            from.max(self.explicit as i64 - 1) + (n - hits.len()) as i64
        } else {
            from.min(0) - (n - hits.len()) as i64
        };
        (line - from).unsigned_abs().max(1) as usize
    }
}

/// Resolve a pair of grid lines to (start track if definite, span), with
/// tracks before the explicit grid clamped to its start.
fn resolve(lines: &[GridLine; 2], names: &Lines) -> (Option<usize>, usize) {
    let (start, span) = resolve_signed(lines, names);
    (start.map(|s| s.max(0) as usize), span)
}

/// Resolve a pair of grid lines to (start track if definite, span). A
/// negative start is a track before the explicit grid, in the implicit
/// grid (CSS Grid 1 §7.5, §8.3).
fn resolve_signed(lines: &[GridLine; 2], names: &Lines) -> (Option<i64>, usize) {
    let explicit = names.explicit.saturating_sub(1);
    let line = |l: &GridLine, end: bool| -> Option<i64> {
        match l {
            GridLine::Line(n) if *n > 0 => Some(*n as i64 - 1),
            GridLine::Line(n) => Some(explicit as i64 + 1 + *n as i64),
            // With no such line, `name` is `name 1` (CSS Grid 1 §8.3.1):
            // the first implicit line past the explicit grid.
            GridLine::Named(name) => Some(names.named(name, end).map_or_else(|| names.nth(name, 1), |l| l as i64)),
            GridLine::NamedNth(name, n) => Some(names.nth(name, *n)),
            _ => None,
        }
    };
    let span = |l: &GridLine, from: Option<i64>, forward: bool| match (l, from) {
        (GridLine::Span(n), _) => Some((*n as usize).clamp(1, 1000)),
        (GridLine::SpanNamed(name, n), Some(f)) => Some(names.span_to(name, *n, f, forward).clamp(1, 1000)),
        // An auto-placed `span <name>` spans one track.
        (GridLine::SpanNamed(..), None) => Some(1),
        _ => None,
    };
    // Lines are clamped to the limits of the implicit grid.
    let cap = |v: i64| v.clamp(-10_000, 10_000);
    let len = |v: i64| v.clamp(1, 10_000) as usize;
    match (line(&lines[0], false).map(cap), line(&lines[1], true).map(cap)) {
        (Some(a), Some(b)) if a == b => (Some(a), 1),
        (Some(a), Some(b)) => (Some(a.min(b)), len((a - b).abs())),
        (Some(a), None) => (Some(a), span(&lines[1], Some(a), true).unwrap_or(1)),
        (None, Some(b)) => {
            let n = span(&lines[0], Some(b), false).unwrap_or(1);
            (Some(cap(b - n as i64)), n)
        }
        (None, None) => (None, span(&lines[0], None, true).or(span(&lines[1], None, true)).unwrap_or(1)),
    }
}

/// An item's position along the auto-placement ("major") axis and across it.
#[derive(Clone, Copy)]
struct Spec {
    major: Option<usize>,
    major_span: usize,
    minor: Option<usize>,
    minor_span: usize,
}

/// Grid item placement (CSS Grid 8.5): returns (major, minor) track indices.
/// With `dense` packing every auto-placed item starts its search from the
/// grid's start, so it can fill a hole left earlier.
fn place(specs: &[Spec], minor_count: usize, dense: bool) -> Vec<(usize, usize)> {
    let mut minor_count = specs.iter().map(|s| s.minor.unwrap_or(0) + s.minor_span).fold(minor_count.max(1), usize::max);
    // Fast path: all items are 1x1 auto-placed (common card/item grids).
    if specs.iter().all(|s| s.major.is_none() && s.minor.is_none() && s.major_span == 1 && s.minor_span == 1) {
        return (0..specs.len()).map(|i| (i / minor_count, i % minor_count)).collect();
    }
    // Occupied cells stored in a flat row-major Vec<bool> to avoid per-row Vec allocations.
    let mut stride = minor_count;
    let mut rows = 0usize;
    let mut occupied: Vec<bool> = Vec::new();
    let free = |occ: &[bool], rows: usize, stride: usize, major: usize, minor: usize, s: &Spec| {
        for a in major..major + s.major_span {
            if a >= rows {
                continue;
            }
            let base = a * stride;
            for b in minor..minor + s.minor_span {
                if b < stride && occ[base + b] {
                    return false;
                }
            }
        }
        true
    };
    let mark = |occ: &mut Vec<bool>, rows: &mut usize, stride: &mut usize, major: usize, minor: usize, s: &Spec| {
        let need_cols = minor + s.minor_span;
        let need_rows = major + s.major_span;
        if need_cols > *stride {
            let new_stride = need_cols.max(*stride * 2);
            let old_stride = *stride;
            let new_rows = (*rows).max(need_rows);
            let mut next = vec![false; new_rows * new_stride];
            for r in 0..*rows {
                next[r * new_stride..r * new_stride + old_stride].copy_from_slice(&occ[r * old_stride..(r + 1) * old_stride]);
            }
            *occ = next;
            *stride = new_stride;
            *rows = new_rows;
        } else if need_rows > *rows {
            occ.resize(need_rows * *stride, false);
            *rows = need_rows;
        }
        for a in major..need_rows {
            let base = a * *stride;
            occ[base + minor..base + need_cols].fill(true);
        }
    };
    let mut out = vec![(0, 0); specs.len()];
    // Items locked to both axes, then to a row, then everything else in order.
    for (i, s) in specs.iter().enumerate() {
        if let (Some(a), Some(b)) = (s.major, s.minor) {
            mark(&mut occupied, &mut rows, &mut stride, a, b, s);
            out[i] = (a, b);
        }
    }
    // Items locked to a row go to the first place free in it, after those
    // put there before them unless packing is dense; past the last column
    // they make implicit ones (step 2).
    let mut row_cursor: HashMap<usize, usize> = HashMap::new();
    for (i, s) in specs.iter().enumerate() {
        if let (Some(a), None) = (s.major, s.minor) {
            let from = if dense { 0 } else { row_cursor.get(&a).copied().unwrap_or(0) };
            let b = (from..from + 100_000).find(|&b| free(&occupied, rows, stride, a, b, s)).unwrap_or(from);
            mark(&mut occupied, &mut rows, &mut stride, a, b, s);
            row_cursor.insert(a, b + s.minor_span);
            minor_count = minor_count.max(b + s.minor_span);
            out[i] = (a, b);
        }
    }
    let mut cursor = (0usize, 0usize);
    for (i, s) in specs.iter().enumerate() {
        if s.major.is_some() {
            continue;
        }
        if dense {
            cursor = (0, 0);
        }
        let (a, b) = match s.minor {
            Some(b) => {
                let mut a = if b < cursor.1 { cursor.0 + 1 } else { cursor.0 };
                while !free(&occupied, rows, stride, a, b, s) && a < 100_000 {
                    a += 1;
                }
                (a, b)
            }
            None => {
                let (mut a, mut b) = cursor;
                loop {
                    if b + s.minor_span > minor_count {
                        a += 1;
                        b = 0;
                    } else if free(&occupied, rows, stride, a, b, s) || a >= 100_000 {
                        break;
                    } else {
                        b += 1;
                    }
                }
                (a, b)
            }
        };
        mark(&mut occupied, &mut rows, &mut stride, a, b, s);
        out[i] = (a, b);
        cursor = (a, b + s.minor_span);
    }
    out
}

/// What an item asks of the tracks it spans (CSS Grid 1 §11.5): its
/// minimum contribution (`minimum`, its outer size at its minimum size),
/// its min-content contribution (`min`) and its max-content one (`max`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Contribution {
    start: usize,
    span: usize,
    min: f32,
    max: f32,
    minimum: f32,
    /// The minimum contribution is a content-based automatic minimum
    /// (CSS Grid 1 §6.6): zero over flexible tracks it spans with others,
    /// and no more than the area over tracks of fixed maximum size. `floor`
    /// is the least it can be then: the item's margins, borders and padding.
    auto_min: bool,
    floor: f32,
}

impl Contribution {
    fn new(start: usize, span: usize, min: f32, max: f32) -> Self {
        Contribution { start, span, min, max, minimum: min, auto_min: false, floor: 0.0 }
    }
}

/// An item's minimum contribution to the rows (CSS Grid 1 §6.6, §11.5):
/// for an item of `auto` (or percentage) height, the outer size at its
/// `min-height`, or for `min-height: auto` its content-based minimum (none
/// for a scroll container). `margins` are its block margins, `area_w` the
/// width its padding resolves against.
fn row_minimum(k: &mut Contribution, item: &BlockBox, margins: f32, area_w: f32) {
    let st = &item.style;
    let auto_pref = (st.height.is_auto() && !st.height_fit) || matches!(&st.height, Size::Len(l) if l.has_percentage());
    if st.orthogonal != 0 || st.min_height_intrinsic != 0 || !auto_pref || matches!(item.kind, Kind::Table { .. }) {
        return;
    }
    let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
    let at_min = |m: f32| margins + if st.border_box { m.max(vb) } else { m + vb };
    let h = k.min;
    if !st.min_height_auto {
        k.minimum = at_min(st.min_height.resolve(0.0)).min(h);
    } else if st.overflow_sc_y {
        k.minimum = at_min(0.0).min(h);
    } else {
        k.auto_min = true;
        k.floor = at_min(0.0).min(h);
    }
}

/// Whether a track list has percentages, which resolve only once the size
/// of the grid is known.
fn has_percentage(tracks: &[Track]) -> bool {
    let pct = |t: &TrackSize| matches!(t, TrackSize::Len(l) | TrackSize::FitContent(l) if l.has_percentage());
    tracks.iter().any(|t| pct(&t.min) || pct(&t.max))
}

/// The space tracks are sized in (CSS Grid 1 §11.1).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Space {
    Definite(f32),
    /// Under a min-content constraint: the free space is zero.
    MinContent,
    /// Under a max-content constraint, or in an indefinite block size: the
    /// free space is infinite.
    MaxContent,
}

/// Which size of the tracks a round of space distribution grows.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Base,
    Limit,
}

/// The track sizing algorithm (CSS Grid 1 §11.4–11.8, with Grid 2's
/// sharing by flex factor for items that span flexible tracks).
fn size_tracks(tracks: &[Track], avail: Option<f32>, gap: f32, items: &[Contribution], collapsed: &[bool], stretch: bool) -> Vec<f32> {
    size_tracks_in(tracks, avail.map_or(Space::MaxContent, Space::Definite), gap, items, collapsed, stretch)
}

fn size_tracks_in(tracks: &[Track], space: Space, gap: f32, items: &[Contribution], collapsed: &[bool], stretch: bool) -> Vec<f32> {
    let avail = match space {
        Space::Definite(a) => Some(a),
        _ => None,
    };
    let n = tracks.len();
    let basis = avail.unwrap_or(0.0);
    let gone = |i: usize| collapsed.get(i).copied().unwrap_or(false);
    // A percentage with nothing to resolve against is `auto` (§7.2.1).
    let definite = |l: &slop_style::Length| !l.has_percentage() || avail.is_some();
    let fr = |t: &Track| if let TrackSize::Fr(f) = t.max { f.max(0.0) } else { 0.0 };
    let flexible = |t: &Track| matches!(t.max, TrackSize::Fr(_));
    let min_fn = |t: &Track| match &t.min {
        TrackSize::Len(l) if !definite(l) => TrackSize::Auto,
        TrackSize::Fr(_) => TrackSize::Auto,
        other => other.clone(),
    };
    let max_fn = |t: &Track| match &t.max {
        TrackSize::Len(l) if !definite(l) => TrackSize::Auto,
        TrackSize::FitContent(l) if !definite(l) => TrackSize::MaxContent,
        other => other.clone(),
    };
    let fixed_max = |t: &Track| matches!(max_fn(t), TrackSize::Len(_));
    let fit_limit = |t: &Track| match &t.max {
        TrackSize::FitContent(l) if definite(l) => Some(l.resolve(basis).max(0.0)),
        _ => None,
    };
    let intrinsic_min = |t: &Track| matches!(min_fn(t), TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent);
    let content_min = |t: &Track| matches!(min_fn(t), TrackSize::MinContent | TrackSize::MaxContent);
    let max_min = |t: &Track| match space {
        Space::MaxContent => matches!(min_fn(t), TrackSize::Auto | TrackSize::MaxContent),
        _ => matches!(min_fn(t), TrackSize::MaxContent),
    };
    let intrinsic_max = |t: &Track| matches!(max_fn(t), TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent | TrackSize::FitContent(_));
    let max_content_max = |t: &Track| matches!(max_fn(t), TrackSize::Auto | TrackSize::MaxContent | TrackSize::FitContent(_));

    // §11.4: initial base sizes and growth limits.
    let mut base = vec![0.0f32; n];
    let mut limit = vec![f32::INFINITY; n];
    for (i, t) in tracks.iter().enumerate() {
        if let TrackSize::Len(l) = min_fn(t) {
            base[i] = l.resolve(basis).max(0.0);
        }
        if let TrackSize::Len(l) = max_fn(t) {
            limit[i] = l.resolve(basis).max(0.0);
        }
        if gone(i) {
            base[i] = 0.0;
            limit[i] = 0.0;
        }
        limit[i] = limit[i].max(base[i]);
    }

    let spans_flex = |c: &Contribution| (c.start..c.start + c.span).any(|i| flexible(&tracks[i]));
    // §6.6: an automatic minimum is zero when the item spans a flexible
    // track and others, and at most the area when all its tracks have a
    // fixed max sizing function.
    let items: Vec<Contribution> = items
        .iter()
        .filter(|c| c.start < n)
        .map(|c| {
            let mut c = *c;
            c.span = c.span.min(n - c.start).max(1);
            if c.auto_min {
                let range = c.start..c.start + c.span;
                if c.span > 1 && spans_flex(&c) {
                    c.minimum = c.floor;
                } else if range.clone().all(|i| fixed_max(&tracks[i])) {
                    let area: f32 = range.map(|i| limit[i]).sum::<f32>() + gap * (c.span - 1) as f32;
                    c.minimum = c.minimum.min(area).max(c.floor);
                }
            }
            c
        })
        .collect();
    let gaps_of = |c: &Contribution| gap * (c.start..c.start + c.span).filter(|&i| !gone(i)).count().saturating_sub(1) as f32;
    // A contribution limited by the max sizing function of the one track
    // it is in when that is fixed (or the argument of `fit-content()`),
    // and floored by the minimum contribution (§11.5 step 2).
    let limited = |c: &Contribution, v: f32| {
        let cap: Option<f32> = (c.start..c.start + c.span)
            .map(|i| match max_fn(&tracks[i]) {
                TrackSize::Len(l) => Some(l.resolve(basis).max(0.0)),
                _ => fit_limit(&tracks[i]),
            })
            .sum::<Option<f32>>()
            .map(|sum| sum + gaps_of(c));
        cap.map_or(v, |cap| v.min(cap)).max(c.minimum)
    };
    // What an `auto` minimum takes: the minimum contribution, or under a
    // max-content constraint the limited min-content contribution.
    let auto_minimum = |c: &Contribution| match space {
        Space::Definite(_) => c.minimum,
        _ => limited(c, c.min),
    };

    // §11.5 step 2: items in one track that is not flexible.
    for c in items.iter().filter(|c| c.span == 1 && !flexible(&tracks[c.start]) && !gone(c.start)) {
        let (i, t) = (c.start, &tracks[c.start]);
        match min_fn(t) {
            TrackSize::MinContent => base[i] = base[i].max(c.min),
            TrackSize::MaxContent => base[i] = base[i].max(c.max),
            TrackSize::Auto => base[i] = base[i].max(auto_minimum(c)),
            _ => {}
        }
        let want = match max_fn(t) {
            TrackSize::MinContent => Some(c.min),
            TrackSize::MaxContent | TrackSize::Auto => Some(c.max),
            TrackSize::FitContent(_) => Some(c.max.min(fit_limit(t).unwrap_or(f32::INFINITY))),
            _ => None,
        };
        if let Some(w) = want {
            limit[i] = if limit[i].is_infinite() { w } else { limit[i].max(w) };
        }
    }
    for i in 0..n {
        limit[i] = limit[i].max(base[i]);
    }

    // §11.5.1: distribute extra space for one group of items. `eligible`
    // picks the affected tracks, `beyond` those that may pass their limit.
    let distribute = |group: &[&Contribution], base: &mut Vec<f32>, limit: &mut Vec<f32>, growable: &mut Vec<bool>, target: Target, want: &dyn Fn(&Contribution) -> f32, eligible: &dyn Fn(&Track) -> bool, beyond: &dyn Fn(&Track) -> bool, by_flex: bool| {
        let mut planned = vec![0.0f32; n];
        let mut affected_any = vec![false; n];
        for c in group {
            let range: Vec<usize> = (c.start..c.start + c.span).filter(|&i| !gone(i)).collect();
            let affected: Vec<usize> = range.iter().copied().filter(|&i| eligible(&tracks[i])).collect();
            if affected.is_empty() {
                continue;
            }
            for &i in &affected {
                affected_any[i] = true;
            }
            let size = |i: usize| match target {
                Target::Base => base[i],
                Target::Limit if limit[i].is_infinite() => base[i],
                Target::Limit => limit[i],
            };
            let used: f32 = range.iter().map(|&i| size(i)).sum::<f32>() + gaps_of(c);
            let mut space = want(c) - used;
            if space <= 1e-4 {
                continue;
            }
            // How far each track may grow before it freezes.
            let room = |i: usize| -> f32 {
                match target {
                    Target::Base => {
                        let l = fit_limit(&tracks[i]).map_or(limit[i], |f| limit[i].min(f.max(base[i])));
                        (l - base[i]).max(0.0)
                    }
                    Target::Limit if growable[i] || limit[i].is_infinite() => fit_limit(&tracks[i]).map_or(f32::INFINITY, |f| (f - size(i)).max(0.0)),
                    Target::Limit => 0.0,
                }
            };
            let weight = |i: usize| if by_flex { fr(&tracks[i]) } else { 1.0 };
            let mut inc = vec![0.0f32; n];
            let share = |space: &mut f32, set: Vec<usize>, capped: bool, inc: &mut Vec<f32>| {
                let mut live = set;
                for _ in 0..n + 2 {
                    if *space <= 1e-4 || live.is_empty() {
                        break;
                    }
                    let total: f32 = live.iter().map(|&i| weight(i)).sum();
                    let count = live.len() as f32;
                    let mut given = 0.0;
                    for &i in &live {
                        let part = *space * if total > 0.0 { weight(i) / total } else { 1.0 / count };
                        let add = if capped { part.min((room(i) - inc[i]).max(0.0)) } else { part };
                        inc[i] += add;
                        given += add;
                    }
                    *space -= given;
                    if !capped {
                        break;
                    }
                    live.retain(|&i| room(i) - inc[i] > 1e-4);
                }
            };
            share(&mut space, affected.clone(), true, &mut inc);
            if space > 1e-4 {
                // Past the limits: a fit-content() track stops at its
                // argument; with no other candidate every affected track.
                let open = |i: usize| match fit_limit(&tracks[i]) {
                    Some(f) => size(i) + inc[i] < f - 1e-4,
                    None => true,
                };
                let mut over: Vec<usize> = affected.iter().copied().filter(|&i| beyond(&tracks[i]) && open(i)).collect();
                if over.is_empty() {
                    // A growth limit at its fit-content() argument is fixed.
                    over = affected.iter().copied().filter(|&i| target == Target::Base || open(i)).collect();
                }
                share(&mut space, over, false, &mut inc);
            }
            for &i in &affected {
                planned[i] = planned[i].max(inc[i]);
            }
        }
        for i in 0..n {
            if !affected_any[i] {
                continue;
            }
            match target {
                Target::Base => base[i] += planned[i],
                Target::Limit if limit[i].is_infinite() => {
                    limit[i] = base[i] + planned[i];
                    growable[i] = true;
                }
                Target::Limit => limit[i] += planned[i],
            }
        }
    };

    // Steps 3 and 4 for one group: base sizes, then (not for items that
    // span flexible tracks) growth limits.
    let steps = |group: &[&Contribution], base: &mut Vec<f32>, limit: &mut Vec<f32>, flex: bool| {
        let mut growable = vec![false; n];
        let only = |t: &Track, f: &dyn Fn(&Track) -> bool| (!flex || flexible(t)) && f(t);
        distribute(group, base, limit, &mut growable, Target::Base, &auto_minimum, &|t| only(t, &intrinsic_min), &intrinsic_max, flex);
        distribute(group, base, limit, &mut growable, Target::Base, &|c| c.min, &|t| only(t, &content_min), &intrinsic_max, flex);
        let max_want = |c: &Contribution| if space == Space::MaxContent { limited(c, c.max) } else { c.max };
        distribute(group, base, limit, &mut growable, Target::Base, &max_want, &|t| only(t, &max_min), &max_content_max, flex);
        if flex {
            return;
        }
        for i in 0..n {
            if limit[i] < base[i] {
                limit[i] = base[i];
            }
        }
        distribute(group, base, limit, &mut growable, Target::Limit, &|c| c.min, &intrinsic_max, &|_| true, false);
        distribute(group, base, limit, &mut growable, Target::Limit, &|c| c.max, &max_content_max, &|_| true, false);
    };
    let mut spans: Vec<usize> = items.iter().filter(|c| c.span > 1 && !spans_flex(c)).map(|c| c.span).collect();
    spans.sort_unstable();
    spans.dedup();
    for k in spans {
        let group: Vec<&Contribution> = items.iter().filter(|c| c.span == k && !spans_flex(c)).collect();
        steps(&group, &mut base, &mut limit, false);
    }
    let group: Vec<&Contribution> = items.iter().filter(|c| spans_flex(c) && !(c.span == 1 && gone(c.start))).collect();
    if !group.is_empty() {
        steps(&group, &mut base, &mut limit, true);
    }
    // Step 5: a growth limit still infinite (no items, or flexible) is the
    // base size.
    for i in 0..n {
        if limit[i].is_infinite() || limit[i] < base[i] {
            limit[i] = base[i];
        }
    }

    let live = (0..n).filter(|&i| !gone(i)).count();
    let gaps = gap * live.saturating_sub(1) as f32;
    let mut size = base;

    // §11.6: maximize tracks.
    match space {
        Space::MaxContent => size.clone_from(&limit),
        Space::MinContent => {}
        Space::Definite(avail) => {
            let mut free = avail - gaps - size.iter().sum::<f32>();
            for _ in 0..n + 1 {
                let open: Vec<usize> = (0..n).filter(|&i| size[i] < limit[i] - 1e-4).collect();
                if free <= 1e-4 || open.is_empty() {
                    break;
                }
                let share = free / open.len() as f32;
                for i in open {
                    let add = share.min(limit[i] - size[i]);
                    size[i] += add;
                    free -= add;
                }
            }
        }
    }

    // §11.7: expand flexible tracks.
    let flex: Vec<usize> = (0..n).filter(|&i| flexible(&tracks[i]) && !gone(i)).collect();
    if !flex.is_empty() {
        // §11.7.1: the size of an fr for the tracks `set` filling `fill`.
        let find_fr = |set: &[usize], fill: f32, size: &[f32]| -> f32 {
            let mut inflexible = vec![false; n];
            for _ in 0..n + 1 {
                let fixed: f32 = set.iter().filter(|&&i| !flexible(&tracks[i]) || inflexible[i]).map(|&i| size[i]).sum();
                let factors: f32 = set.iter().filter(|&&i| flexible(&tracks[i]) && !inflexible[i]).map(|&i| fr(&tracks[i])).sum();
                let unit = if factors > 0.0 { (fill - fixed) / factors.max(1.0) } else { 0.0 };
                let small: Vec<usize> = set.iter().copied().filter(|&i| flexible(&tracks[i]) && !inflexible[i] && unit * fr(&tracks[i]) < size[i]).collect();
                if small.is_empty() || factors <= 0.0 {
                    return unit.max(0.0);
                }
                for i in small {
                    inflexible[i] = true;
                }
            }
            0.0
        };
        let all: Vec<usize> = (0..n).filter(|&i| !gone(i)).collect();
        let unit = match space {
            Space::MinContent => 0.0,
            Space::Definite(avail) => {
                if avail - gaps - size.iter().sum::<f32>() <= 0.0 {
                    0.0
                } else {
                    find_fr(&all, avail - gaps, &size)
                }
            }
            Space::MaxContent => {
                let mut u = 0.0f32;
                for &i in &flex {
                    let f = fr(&tracks[i]);
                    u = u.max(if f > 1.0 { size[i] / f } else { size[i] });
                }
                for c in items.iter().filter(|c| spans_flex(c)) {
                    let set: Vec<usize> = (c.start..c.start + c.span).filter(|&i| !gone(i)).collect();
                    u = u.max(find_fr(&set, c.max - gaps_of(c), &size));
                }
                u
            }
        };
        for &i in &flex {
            size[i] = size[i].max(unit * fr(&tracks[i]));
        }
    }

    // §11.8: stretch `auto` tracks.
    if let Space::Definite(avail) = space {
        let free = avail - gaps - size.iter().sum::<f32>();
        if stretch && free > 1e-4 {
            let auto: Vec<usize> = (0..n).filter(|&i| max_fn(&tracks[i]) == TrackSize::Auto && !gone(i)).collect();
            for &i in &auto {
                size[i] += free / auto.len() as f32;
            }
        }
    }
    size
}

/// Offsets of each track from the grid's start, skipping collapsed tracks'
/// gaps. Free space is distributed by `justify-content` / `align-content`
/// (CSS Box Alignment 5.1): `lead` before the first track, `spacing` added
/// to every gap.
fn offsets(sizes: &[f32], gap: f32, collapsed: &[bool], avail: Option<f32>, justify: Justify, safe: bool) -> Vec<f32> {
    let live = (0..sizes.len()).filter(|&i| !collapsed.get(i).copied().unwrap_or(false)).count();
    let used = sizes.iter().sum::<f32>() + gap * live.saturating_sub(1) as f32;
    let (lead, spacing) = match avail {
        // Tracks that overflow are still centred or put at the end unless
        // the alignment is `safe` (CSS Box Alignment 3 §4.4); distributed
        // values fall back to `start` or `safe center` (§5.3).
        Some(a) if a < used && !safe => match justify {
            Justify::End => (a - used, 0.0),
            Justify::Center => ((a - used) / 2.0, 0.0),
            _ => (0.0, 0.0),
        },
        Some(a) => distribute(justify, a - used, live),
        None => (0.0, 0.0),
    };
    let mut out = Vec::with_capacity(sizes.len() + 1);
    let mut pos = lead;
    for (i, s) in sizes.iter().enumerate() {
        out.push(pos);
        pos += s;
        if !collapsed.get(i).copied().unwrap_or(false) {
            pos += gap + spacing;
        }
    }
    out.push(pos - spacing);
    out
}

/// The size of tracks [start, start + span) and the gaps between them if
/// every one has a definite maximum: what an item's percentages resolve
/// against while the other axis is sized (CSS Grid 1 §11.1).
fn fixed_extent(tracks: &[Track], start: usize, span: usize, gap: f32, avail: Option<f32>) -> Option<f32> {
    let mut sum = gap * span.saturating_sub(1) as f32;
    for k in start..start + span {
        match &tracks.get(k)?.max {
            TrackSize::Len(l) if !l.has_percentage() || avail.is_some() => sum += l.resolve(avail.unwrap_or(0.0)).max(0.0),
            _ => return None,
        }
    }
    Some(sum)
}

/// `align-content` as the equivalent `justify-content` distribution.
fn content_justify(a: ContentAlign) -> Justify {
    match a {
        ContentAlign::End => Justify::End,
        ContentAlign::Center => Justify::Center,
        ContentAlign::SpaceBetween => Justify::SpaceBetween,
        ContentAlign::SpaceAround => Justify::SpaceAround,
        ContentAlign::SpaceEvenly => Justify::SpaceEvenly,
        _ => Justify::Start,
    }
}

/// The extent of tracks [start, start + span), without the trailing gap.
fn extent(sizes: &[f32], offsets: &[f32], start: usize, span: usize) -> f32 {
    let end = (start + span).min(sizes.len());
    if start >= end {
        return 0.0;
    }
    // One track: its size, not a difference of offsets that may round.
    if end == start + 1 {
        return sizes[start].max(0.0);
    }
    (offsets[end - 1] + sizes[end - 1] - offsets[start]).max(0.0)
}

/// What a parent grid tells a subgrid about one axis it shares (CSS Grid
/// 2 §9): how many tracks, the parent's line names on them, and once the
/// parent has sized them, the tracks in the subgrid's content box.
#[derive(Clone, Debug, Default)]
pub(crate) struct SubAxis {
    count: usize,
    /// The parent's named lines, numbered as the subgrid's lines.
    names: Vec<(String, usize)>,
    /// Track sizes and starts, from the subgrid's content edge.
    tracks: Option<(Vec<f32>, Vec<f32>)>,
    /// Where the content box ends (the far edge of the last track).
    end: f32,
    /// The subgrid's margin, border and padding at its start and end.
    edges: (f32, f32),
    /// The parent's gap in this axis.
    gap: f32,
    /// Shared per-row first-baseline ascents from the parent (in the subgrid's
    /// local row coordinates, already adjusted for the subgrid's start MBP).
    ascents: HashMap<usize, f32>,
    /// Shared per-row last-baseline descents from the parent (in the subgrid's
    /// local row coordinates, already adjusted for the subgrid's end MBP).
    last_descents: HashMap<usize, f32>,
}

std::thread_local! {
    /// Per-row first-baseline ascents and last-baseline descents reported by a
    /// row subgrid during Pass 0 so its parent grid can include subgrid items
    /// in the shared baseline alignment groups (CSS Grid 2 §9.4 / Align 3 §9.3).
    static SUBGRID_BASELINES: std::cell::RefCell<HashMap<usize, (HashMap<usize, f32>, HashMap<usize, f32>)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// A subgrid's axes: [columns, rows]. `None` where it has its own tracks.
pub(crate) type SubgridInfo = [Option<SubAxis>; 2];

/// Whether an item is a subgrid in the columns (0) or rows (1): a grid
/// container whose track list there is `subgrid` (CSS Grid 2 §9.1).
/// A grid-lanes container can be one only in its grid axis (CSS Grid 3).
fn is_subgrid(item: &BlockBox, axis: usize) -> bool {
    let st = &item.style;
    let list = if axis == 0 { &st.grid_template_columns } else { &st.grid_template_rows };
    let lanes_axis_ok = !st.grid_lanes || (axis == 0) == !st.grid_template_columns.is_empty();
    matches!(item.kind, Kind::Grid) && list.subgrid && lanes_axis_ok
}

/// A subgrid with no span given spans as many tracks as its line name
/// list has names less one (CSS Grid 2 §9.2).
fn subgrid_span(lines: &[GridLine; 2], list: &TrackList) -> Option<usize> {
    let definite = |l: &GridLine| matches!(l, GridLine::Line(_) | GridLine::Named(_) | GridLine::NamedNth(..));
    let spans = lines.iter().any(|l| matches!(l, GridLine::Span(_) | GridLine::SpanNamed(..)));
    (!spans && !(definite(&lines[0]) && definite(&lines[1])) && list.subgrid_fill.is_none()).then(|| list.subgrid_lines.saturating_sub(1).max(1))
}

/// A subgrid's own line names for `count` tracks, an auto-fill
/// repetition repeated as often as it fits.
fn subgrid_names(list: &TrackList, count: usize) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    match &list.subgrid_fill {
        Some((at, rep)) => {
            let reps = (count + 1).saturating_sub(list.subgrid_lines) / rep.len().max(1);
            for (n, i) in &list.names {
                out.push((n.clone(), if i < at { *i } else { i + reps * rep.len() }));
            }
            for k in 0..reps {
                for (j, names) in rep.iter().enumerate() {
                    out.extend(names.iter().map(|n| (n.clone(), at + k * rep.len() + j)));
                }
            }
        }
        None => out.extend(list.names.iter().cloned()),
    }
    out.retain(|(_, i)| *i <= count);
    out
}

/// The tracks a subgrid shares with its parent, as offsets in its own
/// content box, with its own gap if it has one (CSS Grid 2 §9: the
/// difference is taken from the tracks on each side).
fn shared_tracks(ax: &SubAxis, gap: f32) -> (Vec<f32>, Vec<f32>) {
    let Some((sizes, starts)) = &ax.tracks else { return (Vec::new(), vec![0.0]) };
    let n = sizes.len();
    let d = (gap - ax.gap) / 2.0;
    let (mut out, mut at) = (Vec::with_capacity(n), Vec::with_capacity(n + 1));
    for i in 0..n {
        // What the gap difference, or at the edges the subgrid's margin,
        // border and padding, take from the track on each side. Sizes are
        // taken as they are where nothing is, so equal tracks stay equal.
        let left = if i > 0 { d } else { ax.edges.0 };
        let right = if i + 1 < n { d } else { ax.edges.1 };
        // A gap wider than the tracks leaves a negative size: an item in
        // that track alone gets none, one spanning it ends where it should.
        at.push(if i == 0 { 0.0 } else { starts[i] + left });
        out.push(sizes[i] - left - right);
    }
    at.push(ax.end + gap);
    (out, at)
}

/// The space a subgrid's margin, border and padding take at its start and
/// end in one axis.
fn subgrid_edges(st: &ComputedStyle, axis: usize, cw: f32) -> (f32, f32) {
    let (a, b) = if axis == 0 { (3, 1) } else { (0, 2) };
    let side = |i: usize| margin(&st.margin[i], cw) + st.border_width[i] + st.padding[i].resolve(cw);
    (side(a), side(b))
}

/// A subgrid's margin, border, padding and extra gap difference as items in
/// its tracks, for when none of its items is there (CSS Grid 2 §9.4).
fn edge_contributions(start: usize, span: usize, (a, b): (f32, f32), gap_diff: f32) -> Vec<Contribution> {
    let span = span.max(1);
    let d = gap_diff.max(0.0);
    let one = |at: usize, v: f32| Contribution::new(at, 1, v, v);
    if span == 1 {
        return vec![one(start, a + b)];
    }
    let mut out = Vec::with_capacity(span);
    for i in 0..span {
        let left = if i == 0 { a } else { d };
        let right = if i + 1 == span { b } else { d };
        let v = left + right;
        if v > 0.0 {
            out.push(one(start + i, v));
        }
    }
    out
}

/// What the parent tells a subgrid item before its tracks are sized: the
/// number of tracks and the line names on them.
fn sub_axes(c: &Cell, lines: &[Vec<(String, usize)>; 2], gaps: [f32; 2]) -> SubgridInfo {
    let axis = |a: usize, start: usize, span: usize| {
        is_subgrid(c.item, a).then(|| SubAxis {
            count: span,
            names: lines[a].iter().filter(|(_, i)| (start..=start + span).contains(i)).map(|(n, i)| (n.clone(), i - start)).collect(),
            gap: gaps[a],
            ..SubAxis::default()
        })
    };
    [axis(0, c.col, c.col_span), axis(1, c.row, c.row_span)]
}

/// The in-flow children of a grid item, in `order`.
fn grid_children(item: &BlockBox) -> Vec<&BlockBox> {
    let Content::Blocks(children) = &item.content else { return Vec::new() };
    let mut v: Vec<&BlockBox> = children.iter().filter(|i| !i.style.is_out_of_flow()).collect();
    v.sort_by_key(|i| i.style.order);
    v
}

/// The key under which a parent leaves a subgrid its [`SubgridInfo`]: the
/// address of the subgrid's children.
fn subgrid_key(item: &BlockBox) -> usize {
    match &item.content {
        Content::Blocks(children) => children.as_ptr() as usize,
        _ => 0,
    }
}

/// What a grid-lanes container tells a subgrid item in its grid axis
/// (`axis`: 0 columns, 1 rows): the tracks it spans there. The lanes axis
/// is not shared (CSS Grid 3 §4).
#[allow(clippy::too_many_arguments)]
fn lane_subgrid(item: &BlockBox, axis: usize, sizes: &[f32], offs: &[f32], start: usize, span: usize, names: &[(String, usize)], gap: f32, cw: f32) -> SubgridInfo {
    let (a, b) = subgrid_edges(&item.style, axis, cw);
    let range = start..start + span;
    // A lanes container measured before its own parent's tracks are known
    // has none to share: the item is measured as an ordinary grid.
    if range.end > sizes.len() || range.end >= offs.len() {
        return [None, None];
    }
    let ax = SubAxis {
        count: span,
        names: names.iter().filter(|(_, i)| (start..=start + span).contains(i)).map(|(n, i)| (n.clone(), i - start)).collect(),
        tracks: Some((sizes[range.clone()].to_vec(), range.map(|i| offs[i] - offs[start] - a).collect())),
        end: extent(sizes, offs, start, span) - a - b,
        edges: (a, b),
        gap,
        ..SubAxis::default()
    };
    if axis == 0 { [Some(ax), None] } else { [None, Some(ax)] }
}

struct Cell<'b> {
    item: &'b BlockBox,
    col: usize,
    col_span: usize,
    row: usize,
    row_span: usize,
}

/// The width of columns sized for `contributions` under a min-content or
/// max-content constraint (CSS Grid 1 §11.1).
fn intrinsic_width(cols: &[Track], contributions: &[Contribution], collapsed: &[bool], gap: f32, space: Space) -> f32 {
    let sizes = size_tracks_in(cols, space, gap, contributions, collapsed, false);
    let live = (0..cols.len()).filter(|&i| !collapsed.get(i).copied().unwrap_or(false)).count();
    sizes.iter().sum::<f32>() + gap * live.saturating_sub(1) as f32
}

/// Where a grid's items go, and its tracks, implicit ones included
/// (CSS Grid 1 §7.5, §8).
struct Placement<'b> {
    cells: Vec<Cell<'b>>,
    cols: Vec<Track>,
    rows: Vec<Track>,
    /// Auto-fit tracks, which collapse when empty.
    fit_cols: std::ops::Range<usize>,
    fit_rows: std::ops::Range<usize>,
    /// Implicit tracks before the explicit grid.
    col_off: usize,
    row_off: usize,
    explicit_cols: usize,
    explicit_rows: usize,
    /// Named lines of the explicit grid, from the track lists.
    col_names: Vec<(String, usize)>,
    row_names: Vec<(String, usize)>,
    /// Every named line, area edges included, numbered from the first
    /// implicit track: what a subgrid inherits.
    lines: [Vec<(String, usize)>; 2],
}

/// Place a grid's items (in order-modified document order) and make the
/// tracks they need. `cw` is None when measuring intrinsic sizes.
/// `space` is per axis the size the auto-repeat counts are found for: the
/// grid's definite size or max size, and its min size.
fn grid_placement<'b>(items: &[&'b BlockBox], s: &ComputedStyle, space: [(Option<f32>, f32); 2], col_gap: f32, row_gap: f32, sub: [Option<&SubAxis>; 2]) -> Placement<'b> {
    let named = areas(&s.grid_template_areas);
    // In an axis it shares with its parent a subgrid has exactly the
    // tracks it spans there, and the parent's line names besides its own.
    let axis = |list: &TrackList, ax: Option<&SubAxis>, (avail, min): (Option<f32>, f32), gap: f32| match ax {
        Some(ax) => {
            let mut names = subgrid_names(list, ax.count);
            names.extend(ax.names.iter().cloned());
            (vec![Track::AUTO; ax.count], 0..0, names)
        }
        // A `subgrid` list outside a grid is `none`.
        None if list.subgrid => (Vec::new(), 0..0, Vec::new()),
        None => expand_in(list, avail, min, gap, None),
    };
    let (mut cols, fit_cols, col_names) = axis(&s.grid_template_columns, sub[0], space[0], col_gap);
    let (mut rows, fit_rows, row_names) = axis(&s.grid_template_rows, sub[1], space[1], row_gap);
    let area_cols = s.grid_template_areas.iter().map(Vec::len).max().unwrap_or(0);
    let explicit_cols = sub[0].map_or(cols.len().max(area_cols), |a| a.count);
    let explicit_rows = sub[1].map_or(rows.len().max(s.grid_template_areas.len()), |a| a.count);

    // Named lines, with the implicit ones that named areas make.
    let lines = |names: Vec<(String, usize)>, edge: fn(&Area) -> (usize, usize), explicit: usize| {
        let mut names = names;
        for (n, a) in &named {
            let (start, end) = edge(a);
            names.push((format!("{n}-start"), start));
            names.push((format!("{n}-end"), end));
        }
        Lines { names, areas: named.iter().map(|(n, a)| (*n, edge(a))).collect(), explicit: explicit + 1 }
    };
    let (col_names_list, row_names_list) = (col_names.clone(), row_names.clone());
    let col_lines = lines(col_names, |a| (a.2, a.3), explicit_cols);
    let row_lines = lines(row_names, |a| (a.0, a.1), explicit_rows);

    // Placement.
    let column_flow = s.grid_flow_column;
    // A subgrid has no implicit tracks in an axis it shares: lines past
    // its edges are clamped to them (CSS Grid 2 §9).
    let clamp = |(start, span): (Option<i64>, usize), ax: Option<&SubAxis>| match ax {
        Some(ax) => {
            let n = ax.count.max(1) as i64;
            match start {
                Some(s) => {
                    let end = (s + span as i64).clamp(1, n);
                    let s = s.clamp(0, end - 1);
                    (Some(s), (end - s) as usize)
                }
                None => (None, span.min(n as usize)),
            }
        }
        None => (start, span),
    };
    let resolved: Vec<_> = items
        .iter()
        .map(|item| {
            let st = &item.style;
            let mut c = resolve_signed(&st.grid_column, &col_lines);
            let mut r = resolve_signed(&st.grid_row, &row_lines);
            if is_subgrid(item, 0) {
                if let Some(n) = subgrid_span(&st.grid_column, &st.grid_template_columns) {
                    c.1 = n;
                }
            }
            if is_subgrid(item, 1) {
                if let Some(n) = subgrid_span(&st.grid_row, &st.grid_template_rows) {
                    r.1 = n;
                }
            }
            (clamp(c, sub[0]), clamp(r, sub[1]))
        })
        .collect();
    // Lines before the explicit grid add implicit tracks there (CSS Grid
    // 1 §7.5): the grid's tracks are counted from the first of them.
    let col_off = resolved.iter().filter_map(|r| r.0 .0).min().unwrap_or(0).min(0).unsigned_abs() as usize;
    let row_off = resolved.iter().filter_map(|r| r.1 .0).min().unwrap_or(0).min(0).unsigned_abs() as usize;
    let specs: Vec<Spec> = resolved
        .iter()
        .map(|&((col, col_span), (row, row_span))| {
            let col = col.map(|c| (c + col_off as i64) as usize);
            let row = row.map(|r| (r + row_off as i64) as usize);
            if column_flow {
                Spec { major: col, major_span: col_span, minor: row, minor_span: row_span }
            } else {
                Spec { major: row, major_span: row_span, minor: col, minor_span: col_span }
            }
        })
        .collect();
    let positions = place(&specs, if column_flow { row_off + explicit_rows } else { col_off + explicit_cols }, s.grid_flow_dense);
    let fit = |at: usize, span: usize, ax: Option<&SubAxis>| match ax {
        Some(ax) => {
            let at = at.min(ax.count.max(1) - 1);
            (at, span.min(ax.count.max(1) - at))
        }
        None => (at, span),
    };
    let cells: Vec<Cell<'b>> = items
        .iter()
        .zip(specs.iter().zip(&positions))
        .map(|(&item, (sp, &(major, minor)))| {
            let ((col, col_span), (row, row_span)) = if column_flow { ((major, sp.major_span), (minor, sp.minor_span)) } else { ((minor, sp.minor_span), (major, sp.major_span)) };
            let (col, col_span) = fit(col, col_span, sub[0]);
            let (row, row_span) = fit(row, row_span, sub[1]);
            Cell { item, col, col_span, row, row_span }
        })
        .collect();

    // Implicit tracks for anything placed outside the explicit grid.
    let col_count = cells.iter().map(|c| c.col + c.col_span).fold(col_off + explicit_cols, usize::max);
    let row_count = cells.iter().map(|c| c.row + c.row_span).fold(row_off + explicit_rows, usize::max);
    let implicit = |auto: &[Track], i: usize| if auto.is_empty() { Track::AUTO } else { auto[i % auto.len()].clone() };
    // Before the explicit grid the pattern runs backwards: the track
    // next to it gets the last size (CSS Grid 1 §7.6).
    let before = |auto: &[Track], off: usize, tracks: Vec<Track>| -> Vec<Track> {
        let mut out: Vec<Track> = (0..off).map(|i| if auto.is_empty() { Track::AUTO } else { auto[auto.len() - 1 - (off - 1 - i) % auto.len()].clone() }).collect();
        out.extend(tracks);
        out
    };
    cols = before(&s.grid_auto_columns, col_off, cols);
    rows = before(&s.grid_auto_rows, row_off, rows);
    for i in cols.len()..col_count {
        let i = i - col_off;
        cols.push(implicit(&s.grid_auto_columns, i - explicit_cols.min(i)));
    }
    for i in rows.len()..row_count {
        let i = i - row_off;
        rows.push(implicit(&s.grid_auto_rows, i - explicit_rows.min(i)));
    }
    let fit_cols = fit_cols.start + col_off..fit_cols.end + col_off;
    let fit_rows = fit_rows.start + row_off..fit_rows.end + row_off;
    let shifted = |l: &Lines, off: usize| l.names.iter().map(|(n, i)| (n.clone(), i + off)).collect();
    let lines = [shifted(&col_lines, col_off), shifted(&row_lines, row_off)];
    Placement { cells, cols, rows, fit_cols, fit_rows, col_off, row_off, explicit_cols, explicit_rows, col_names: col_names_list, row_names: row_names_list, lines }
}

/// Resolve inline-axis (`justify-items` / `justify-self`) alignment for a child
/// of a grid or grid-lanes container (CSS Align 3 §4.2).
fn resolve_grid_justify_pair(s: &ComputedStyle, st: &ComputedStyle) -> (Align, bool, bool) {
    let rtl = s.direction.is_rtl();
    let child_rtl = st.direction.is_rtl();
    let pw = s.writing_mode;
    let ow = st.writing_mode;
    let same_orient = (pw == crate::orient::HORIZONTAL) == (ow == crate::orient::HORIZONTAL);
    let raw_j = st.justify_self.unwrap_or(s.justify_items);
    let j_safe = if st.justify_self.is_some() { st.justify_self_safe } else { s.justify_items_safe };
    let j_normal = if st.justify_self.is_some() { st.justify_self_normal } else { s.justify_items_normal };
    let j_align = if same_orient && pw != crate::orient::SIDEWAYS_LR && ow != crate::orient::SIDEWAYS_LR {
        raw_j.logical(rtl, child_rtl)
    } else {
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
        match raw_j {
            Align::SelfStart => if opp { Align::End } else { Align::Start },
            Align::SelfEnd => if opp { Align::Start } else { Align::End },
            other => other.logical(rtl, child_rtl),
        }
    };
    (j_align, j_safe, j_normal)
}

/// Resolve block-axis (`align-items` / `align-self`) alignment for a child of a
/// grid or grid-lanes container (CSS Align 3 §4.2).
fn resolve_grid_align_pair(s: &ComputedStyle, st: &ComputedStyle) -> (Align, bool, bool) {
    let child_rtl = st.direction.is_rtl();
    let pw = s.writing_mode;
    let ow = st.writing_mode;
    let same_orient = (pw == crate::orient::HORIZONTAL) == (ow == crate::orient::HORIZONTAL);
    let raw_a = st.align_self.unwrap_or(s.align_items);
    let a_safe = if st.align_self.is_some() { st.align_self_safe } else { s.align_items_safe };
    let a_normal = if st.align_self.is_some() { st.align_self_normal } else { s.align_items_normal };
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
    let a_align = match raw_a {
        Align::SelfStart => if opp_block { Align::End } else { Align::Start },
        Align::SelfEnd => if opp_block { Align::Start } else { Align::End },
        Align::Left => match pw {
            crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL => Align::End,
            _ => Align::Start,
        },
        Align::Right => match pw {
            crate::orient::VERTICAL_LR | crate::orient::SIDEWAYS_LR => Align::End,
            _ => Align::Start,
        },
        other => other,
    };
    (a_align, a_safe, a_normal)
}

fn clamp_grid_height(st: &ComputedStyle, raw_h: f32, area_w: f32, area_h: f32) -> f32 {
    let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
    let mut h = raw_h.max(vb);
    if let Size::Len(mh) = &st.max_height {
        let m = mh.resolve(area_h);
        let cap = if st.border_box { m.max(vb) } else { m + vb };
        h = h.min(cap);
    }
    if !st.min_height_auto {
        let m = st.min_height.resolve(area_h);
        let floor = if st.border_box { m.max(vb) } else { m + vb };
        h = h.max(floor);
    }
    h
}

/// Whether a definite-axis track list has no intrinsic sizing functions at all
/// (`Len` min and `Len`/`Fr` max), so `size_tracks` under `Space::Definite`
/// never inspects item contributions.
fn tracks_need_no_contributions(tracks: &[Track]) -> bool {
    tracks
        .iter()
        .all(|t| matches!(t.min, TrackSize::Len(_)) && matches!(t.max, TrackSize::Len(_) | TrackSize::Fr(_)))
}

/// Whether a definite-axis track list only reads `Contribution::minimum`
/// (e.g. `1fr 1fr` = `minmax(auto, 1fr)`), never `min` or `max`.
fn tracks_need_only_minimum(tracks: &[Track]) -> bool {
    tracks
        .iter()
        .all(|t| matches!(t.min, TrackSize::Len(_) | TrackSize::Auto | TrackSize::Fr(_)) && matches!(t.max, TrackSize::Len(_) | TrackSize::Fr(_)))
}

/// Whether a `flex-direction: column` grid item's child layout is invariant
/// when the item is stretched taller (`h >= cur_h`), so `set_height` can grow
/// its own border/background/clip box without rewinding and re-laying out the grid.
fn flex_column_stretch_invariant(item: &BlockBox, cur_h: f32) -> bool {
    let st = &item.style;
    if !st.flex_column
        || st.flex_wrap
        || st.flex_reverse
        || st.justify_content != Justify::Start
        || st.row_gap.has_percentage()
        || st.overflow_y >= 3
        || st.container_type != 0
        || st.clip_shape.is_some()
        || !st.mask.is_empty()
        || st.border_image.is_some()
        || st.outline.is_some()
        || st.transform.is_some()
        || st.transform_3d.is_some()
        || st.combined_transform_ops.is_some()
        || st.filter.is_some()
        || st.backdrop_filter.is_some()
        || st.opacity < 1.0
        || st.mix_blend_mode != slop_style::BlendMode::Normal
        || st.gaps.is_some()
        || !matches!(st.column_rule_style, "none" | "hidden")
        || st.border_radius.iter().chain(&st.border_radius_v).any(|r| r.has_percentage() || r.resolve(0.0) * 2.0 > cur_h)
    {
        return false;
    }
    match &item.content {
        Content::Blocks(children) => children.iter().all(|k| {
            let ks = &k.style;
            !ks.is_out_of_flow()
                && ks.flex_grow == 0.0
                && !ks.margin[0].is_auto()
                && !ks.margin[2].is_auto()
                && !matches!(&ks.flex_basis, Size::Len(l) if l.has_percentage())
                && !matches!(&ks.height, Size::Len(l) if l.has_percentage())
                && !matches!(&ks.max_height, Size::Len(l) if l.has_percentage())
                && !ks.min_height.has_percentage()
        }),
        _ => false,
    }
}

impl<'b> Engine<'_, 'b> {
    /// What each item asks of the columns it spans.
    /// When `min_only` is true (definite-axis tracks whose `size_tracks` call
    /// only inspects `Contribution::minimum`, e.g. `1fr 1fr`), items whose
    /// minimum contribution is determined without content (`!min_width_auto`
    /// or `overflow_sc_x`) skip `self.intrinsic(c.item)`.
    fn column_contributions(&mut self, cells: &[Cell<'b>], lines: &[Vec<(String, usize)>; 2], gaps: [f32; 2], cw: f32, rows: Option<(&[Track], Option<f32>, f32)>, min_only: bool) -> Vec<Contribution> {
        let mut contributions = Vec::with_capacity(cells.len());
        for c in cells {
            // A subgrid's items size the parent's columns, as if they were
            // its items; the subgrid's margin, border and padding add to
            // those at its edges (CSS Grid 2 §9.4).
            if is_subgrid(c.item, 0) {
                let st = &c.item.style;
                let info = sub_axes(c, lines, gaps);
                let own = [if st.column_gap_normal { gaps[0] } else { st.column_gap.resolve(cw) }, if st.row_gap_normal { gaps[1] } else { st.row_gap.resolve(0.0) }];
                let children = grid_children(c.item);
                let (left, right) = subgrid_edges(st, 0, cw);
                // Half the difference of the gaps is margin on the sides
                // inside the subgrid (CSS Grid 2 §9.4).
                let d = (own[0] - gaps[0]) / 2.0;
                let inner = if st.grid_lanes {
                    // Column lanes: an item placed automatically counts in
                    // every place it could go.
                    let ax = info[0].as_ref().expect("a column subgrid has a column axis");
                    let mut names = subgrid_names(&st.grid_template_columns, ax.count);
                    names.extend(ax.names.iter().cloned());
                    let lines = Lines { names, areas: Default::default(), explicit: ax.count + 1 };
                    let n = ax.count.max(1);
                    let mut out = Vec::new();
                    for item in children {
                        let (col, span) = resolve(&item.style.grid_column, &lines);
                        let span = span.clamp(1, n);
                        let (min, max) = self.intrinsic(item);
                        match col {
                            Some(k) => out.push(Contribution::new(k.min(n - span), span, min, max)),
                            None => out.extend((0..=(n - span)).map(|k| Contribution::new(k, span, min, max))),
                        }
                    }
                    out
                } else {
                    let p = grid_placement(&children, st, [(None, 0.0); 2], own[0], own[1], [info[0].as_ref(), info[1].as_ref()]);
                    self.column_contributions(&p.cells, &p.lines, own, cw, Some((&p.rows, None, own[1])), false)
                };
                for k in inner {
                    let edge = if k.start == 0 { left } else { d } + if k.start + k.span >= c.col_span { right } else { d };
                    contributions.push(Contribution {
                        start: c.col + k.start,
                        span: k.span,
                        min: (k.min + edge).max(0.0),
                        max: (k.max + edge).max(0.0),
                        minimum: (k.minimum + edge).max(0.0),
                        floor: (k.floor + edge).max(0.0),
                        ..k
                    });
                }
                contributions.extend(edge_contributions(c.col, c.col_span, (left, right), d));
                continue;
            }
            // When the caller only consults `Contribution::minimum` (e.g. `1fr 1fr`
            // under a definite container width), a non-table, non-replaced item
            // with explicit `min-width` or `overflow-x: hidden/auto/scroll/clip`
            // has a content-independent minimum contribution — skip `intrinsic()`.
            if min_only {
                let st = &c.item.style;
                let auto_pref = (st.width.is_auto() && !st.width_fit && (st.width_intrinsic == 0 || st.width_intrinsic == 5))
                    || matches!(&st.width, Size::Len(l) if l.has_percentage());
                let is_rep = matches!(&c.item.content, Content::Inline(items) if matches!(items.as_slice(), [crate::boxes::Item::Replaced(_)]));
                if !is_rep
                    && !matches!(c.item.kind, Kind::Table { .. })
                    && st.orthogonal == 0
                    && (st.min_width_intrinsic == 0 || st.min_width_intrinsic == 5)
                    && auto_pref
                    && (!st.min_width_auto || st.overflow_sc_x)
                {
                    let hb0 = st.padding[1].resolve(0.0) + st.padding[3].resolve(0.0) + st.border_width[1] + st.border_width[3];
                    let mh0 = margin(&st.margin[1], 0.0) + margin(&st.margin[3], 0.0);
                    let min_w = if !st.min_width_auto { st.min_width.resolve(0.0) } else { 0.0 };
                    let m = mh0 + if st.border_box { min_w.max(hb0) } else { min_w + hb0 };
                    contributions.push(Contribution::new(c.col, c.col_span, m, m));
                    continue;
                }
            }
            // If this item is a row-only subgrid, provide its spanned row count
            // so `grid_intrinsic` places its children into the right number of
            // rows (CSS Grid 2 §9.4, e.g. `grid-auto-flow: column`).
            let row_sub_key = is_subgrid(c.item, 1).then(|| subgrid_key(c.item));
            let prev_sub = row_sub_key.map(|k| {
                let info = sub_axes(c, lines, gaps);
                (k, self.subgrids.insert(k, info))
            });
            // While the columns are sized, rows with a definite maximum have
            // that size and the others are infinite (CSS Grid 1 §11.1): the
            // item's percentage heights resolve against such rows.
            let area_h = rows.and_then(|(tracks, avail_h, gap)| fixed_extent(tracks, c.row, c.row_span, gap, avail_h));
            let outer_ch = self.inline_ch;
            if area_h.is_some() {
                self.inline_ch = area_h;
            }
            let (mut min, max) = self.intrinsic(c.item);
            self.inline_ch = outer_ch;
            if let Some((k, prev)) = prev_sub {
                match prev {
                    Some(v) => { self.subgrids.insert(k, v); }
                    None => { self.subgrids.remove(&k); }
                }
            }
            let st = &c.item.style;
            // Percentages of the area being sized count as zero here, as in
            // the min-content contribution.
            let hb0 = st.padding[1].resolve(0.0) + st.padding[3].resolve(0.0) + st.border_width[1] + st.border_width[3];
            let mh0 = margin(&st.margin[1], 0.0) + margin(&st.margin[3], 0.0);
            let at_min = |min_w: f32| mh0 + if st.border_box { min_w.max(hb0) } else { min_w + hb0 };
            // Only for an item whose preferred width is `auto` or a
            // percentage; for others it is the min-content contribution.
            let auto_pref = (st.width.is_auto() && !st.width_fit && (st.width_intrinsic == 0 || st.width_intrinsic == 5)) || matches!(&st.width, Size::Len(l) if l.has_percentage());
            if st.overflow_sc_x && auto_pref {
                min = min.min(at_min(st.min_width.resolve(0.0)));
            }
            // The minimum contribution (CSS Grid 1 §6.6, §11.5): the outer
            // size at `min-width`, or for `min-width: auto` the
            // content-based minimum (none for a scroll container in this axis).
            let mut k = Contribution::new(c.col, c.col_span, min, max);
            if st.orthogonal == 0 && (st.min_width_intrinsic == 0 || st.min_width_intrinsic == 5) && auto_pref {
                if !st.min_width_auto {
                    k.minimum = at_min(st.min_width.resolve(0.0));
                } else if st.overflow_sc_x {
                    k.minimum = at_min(0.0).min(min);
                } else {
                    k.auto_min = true;
                    k.floor = at_min(0.0).min(min);
                    // CSS Grid 1 §6.6: transferred min/max size from `aspect-ratio`
                    // when a definite `min-height` or `max-height` is present.
                    if let Some(ratio) = st.aspect_ratio.filter(|r| *r > 0.0 && r.is_finite()) {
                        let vb0 = st.padding[0].resolve(0.0) + st.padding[2].resolve(0.0) + st.border_width[0] + st.border_width[2];
                        let transfer_h = |h_val: f32| -> f32 {
                            mh0 + match (st.border_box, st.aspect_auto) {
                                (true, false) => (h_val * ratio).max(hb0),
                                (true, true) => (h_val - vb0).max(0.0) * ratio + hb0,
                                (false, _) => (h_val * ratio).max(0.0) + hb0,
                            }
                        };
                        let max_w_cap = match &st.max_width {
                            Size::Len(l) if !l.has_percentage() => Some(at_min(l.resolve(0.0))),
                            _ => None,
                        };
                        if !st.min_height_auto && (!st.min_height.has_percentage() || area_h.is_some()) {
                            let mut tr = transfer_h(st.min_height.resolve(area_h.unwrap_or(0.0)));
                            if let Some(cap) = max_w_cap {
                                tr = tr.min(cap);
                            }
                            k.minimum = k.minimum.max(tr);
                            k.min = k.min.max(tr);
                            k.max = k.max.max(tr);
                        }
                        if let Size::Len(mh) = &st.max_height {
                            if !mh.has_percentage() || area_h.is_some() {
                                let tr_max = transfer_h(mh.resolve(area_h.unwrap_or(0.0)));
                                k.minimum = k.minimum.min(tr_max).max(k.floor);
                            }
                        }
                    }
                }
            }
            contributions.push(k);
        }
        contributions
    }

    /// A grid container's min-content and max-content widths: its columns
    /// sized under each constraint (CSS Grid 1 §12, §12.7.1 for `fr`).
    pub(crate) fn grid_intrinsic(&mut self, all: &'b [BlockBox], s: &ComputedStyle) -> (f32, f32) {
        let mut items: Vec<&'b BlockBox> = all.iter().filter(|i| !i.style.is_out_of_flow()).collect();
        items.sort_by_key(|i| i.style.order);
        // Percentage gaps resolve against the size being found: as zero.
        let col_gap = s.column_gap.resolve(0.0);
        // Auto repetitions fill the max-width if it is definite, else
        // reach the min-width.
        let hb = s.padding[1].resolve(0.0) + s.padding[3].resolve(0.0) + s.border_width[1] + s.border_width[3];
        let content = |w: f32| (w - if s.border_box { hb } else { 0.0 }).max(0.0);
        let max_w = match &s.max_width {
            Size::Len(l) if !l.has_percentage() => Some(content(l.resolve(0.0))),
            _ => None,
        };
        let mut min_w = if s.min_width_auto || s.min_width.has_percentage() { 0.0 } else { content(s.min_width.resolve(0.0)) };
        if min_w == 0.0 {
            if let Some(ratio) = s.aspect_ratio.filter(|r| *r > 0.0 && r.is_finite()) {
                if !s.min_height_auto && !s.min_height.has_percentage() {
                    let vb = s.padding[0].resolve(0.0) + s.padding[2].resolve(0.0) + s.border_width[0] + s.border_width[2];
                    let mh = s.min_height.resolve(0.0);
                    let tr = if s.border_box { (mh - vb).max(0.0) * ratio } else { mh * ratio };
                    min_w = min_w.max(tr);
                }
            }
        }
        let info: SubgridInfo = self.subgrids.get(&(all.as_ptr() as usize)).cloned().unwrap_or_default();
        let sub_cols = info[0].as_ref().filter(|_| s.grid_template_columns.subgrid);
        let sub_rows = info[1].as_ref().filter(|_| s.grid_template_rows.subgrid);
        if s.grid_lanes {
            let row_lanes = if !s.grid_template_columns.is_empty() {
                false
            } else if !s.grid_template_rows.is_empty() {
                true
            } else {
                s.grid_lanes_direction == 2 || (s.grid_lanes_direction == 0 && s.grid_flow_column)
            };
            return if row_lanes {
                self.row_lanes_intrinsic(&items, s, col_gap, sub_rows)
            } else {
                self.column_lanes_intrinsic(&items, s, col_gap, max_w, min_w, sub_cols)
            };
        }
        let p = grid_placement(&items, s, [(max_w, min_w), (None, 0.0)], col_gap, 0.0, [sub_cols, sub_rows]);
        let collapsed: Vec<bool> = (0..p.cols.len()).map(|i| p.fit_cols.contains(&i) && !p.cells.iter().any(|c| c.col <= i && i < c.col + c.col_span)).collect();
        let max = self.column_contributions(&p.cells, &p.lines, [col_gap, 0.0], 0.0, Some((&p.rows, None, s.row_gap.resolve(0.0))), false);
        let min: Vec<Contribution> = max.iter().map(|c| Contribution { max: c.min, ..*c }).collect();
        (intrinsic_width(&p.cols, &min, &collapsed, col_gap, Space::MinContent), intrinsic_width(&p.cols, &max, &collapsed, col_gap, Space::MaxContent))
    }

    /// Intrinsic block size of a grid container treated as having no items
    /// (for `contain: size` without `contain-intrinsic-height`, CSS Containment 2 §3.2).
    pub(crate) fn grid_empty_height(&self, s: &ComputedStyle, min_h: f32, max_h: Option<f32>) -> f32 {
        let row_gap = s.row_gap.resolve(0.0);
        let p = grid_placement(&[], s, [(None, 0.0), (max_h, min_h)], 0.0, row_gap, [None, None]);
        let collapsed: Vec<bool> = (0..p.rows.len()).map(|i| p.fit_rows.contains(&i)).collect();
        intrinsic_width(&p.rows, &[], &collapsed, row_gap, Space::MaxContent)
    }

    /// A grid-lanes container's intrinsic widths: its columns sized as in
    /// layout, an item placed automatically counting in every place it
    /// could go.
    fn column_lanes_intrinsic(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, col_gap: f32, max_w: Option<f32>, min_w: f32, sub: Option<&SubAxis>) -> (f32, f32) {
        let (cols, fit_cols, col_names) = match sub {
            Some(ax) => {
                let mut names = subgrid_names(&s.grid_template_columns, ax.count);
                names.extend(ax.names.iter().cloned());
                (vec![Track::AUTO; ax.count], 0..0, names)
            }
            None => {
                let intr = if s.grid_template_columns.auto_repeat.is_some() {
                    let sizes: Vec<(f32, f32, usize)> = items
                        .iter()
                        .map(|item| {
                            let (mn, mx) = self.intrinsic(item);
                            (mn, mx, estimate_item_span(&item.style.grid_column, item, 0))
                        })
                        .collect();
                    intrinsic_auto_repeat_size(&s.grid_template_columns, max_w, col_gap, &sizes)
                } else {
                    None
                };
                expand_in(&s.grid_template_columns, max_w, min_w, col_gap, intr)
            }
        };
        let n = cols.len().max(1);
        let col_lines = Lines { names: col_names, areas: areas(&s.grid_template_areas).iter().map(|(&k, a)| (k, (a.2, a.3))).collect(), explicit: cols.len() + 1 };
        let placement: Vec<(Option<usize>, usize)> = items
            .iter()
            .map(|&item| {
                let (col, mut span) = resolve(&item.style.grid_column, &col_lines);
                if is_subgrid(item, 0) {
                    if let Some(k) = subgrid_span(&item.style.grid_column, &item.style.grid_template_columns) {
                        span = k;
                    }
                }
                let span = span.clamp(1, n);
                (col.map(|c| c.min(n - span)), span)
            })
            .collect();
        let collapsed = lanes_collapsed(cols.len(), &fit_cols, &placement);
        let mut cells = Vec::new();
        for (&item, &(col, span)) in items.iter().zip(&placement) {
            match col {
                Some(c) => cells.push(Cell { item, col: c, col_span: span, row: 0, row_span: 1 }),
                None => {
                    let open: Vec<usize> = (0..=(n - span))
                        .filter(|&c| !(c..c + span).any(|k| collapsed.get(k).copied().unwrap_or(false)))
                        .collect();
                    if open.is_empty() {
                        cells.extend((0..=(n - span)).map(|c| Cell { item, col: c, col_span: span, row: 0, row_span: 1 }));
                    } else {
                        cells.extend(open.into_iter().map(|c| Cell { item, col: c, col_span: span, row: 0, row_span: 1 }));
                    }
                }
            }
        }
        let lines = [col_lines.names.clone(), Vec::new()];
        let max = self.column_contributions(&cells, &lines, [col_gap, 0.0], 0.0, None, false);
        let min: Vec<Contribution> = max.iter().map(|c| Contribution { max: c.min, ..*c }).collect();
        (intrinsic_width(&cols, &min, &collapsed, col_gap, Space::MinContent), intrinsic_width(&cols, &max, &collapsed, col_gap, Space::MaxContent))
    }

    /// A row-lanes container's intrinsic widths: its items run along the
    /// rows as in layout, at their min-content or max-content widths.
    fn row_lanes_intrinsic(&mut self, items: &[&'b BlockBox], s: &ComputedStyle, col_gap: f32, sub: Option<&SubAxis>) -> (f32, f32) {
        let (rows, fit_rows, row_names) = match sub {
            Some(ax) => {
                let mut names = subgrid_names(&s.grid_template_rows, ax.count);
                names.extend(ax.names.iter().cloned());
                (vec![Track::AUTO; ax.count], 0..0, names)
            }
            None => expand_sized(&s.grid_template_rows, None, 0.0, None),
        };
        let n = rows.len().max(1);
        let row_lines = Lines { names: row_names, areas: areas(&s.grid_template_areas).iter().map(|(&k, a)| (k, (a.0, a.1))).collect(), explicit: rows.len() + 1 };
        let row_gap = match sub {
            Some(ax) if s.row_gap_normal => ax.gap,
            _ => s.row_gap.resolve(0.0),
        };
        let tolerance = s.fit_tolerance.as_ref().map_or(s.font_size, |l| l.resolve(0.0));
        let mut placement: Vec<(Option<usize>, usize)> = Vec::with_capacity(items.len());
        let mut placed: Vec<(Option<usize>, usize, (f32, f32))> = Vec::with_capacity(items.len());
        for &item in items {
            let (row, mut span) = resolve(&item.style.grid_row, &row_lines);
            let sub_item = is_subgrid(item, 1);
            if sub_item {
                if let Some(k) = subgrid_span(&item.style.grid_row, &item.style.grid_template_rows) {
                    span = k;
                }
            }
            let span = span.clamp(1, n);
            let row = row.map(|r| r.min(n - span));
            let prev_sub = if sub_item {
                let k = subgrid_key(item);
                let inherited_names = match row {
                    Some(r) => row_lines.names.iter().filter(|(_, i)| (r..=r + span).contains(i)).map(|(nm, i)| (nm.clone(), i - r)).collect(),
                    None => Vec::new(),
                };
                let ax = SubAxis { count: span, names: inherited_names, gap: row_gap, ..SubAxis::default() };
                Some((k, self.subgrids.insert(k, [None, Some(ax)])))
            } else {
                None
            };
            let sizes = self.intrinsic(item);
            if let Some((k, prev)) = prev_sub {
                match prev {
                    Some(v) => { self.subgrids.insert(k, v); }
                    None => { self.subgrids.remove(&k); }
                }
            }
            placement.push((row, span));
            placed.push((row, span, sizes));
        }
        let collapsed = lanes_collapsed(rows.len(), &fit_rows, &placement);
        let run = |pick: fn((f32, f32)) -> f32| {
            let mut running = vec![0.0f32; n];
            let mut cursor = 0usize;
            for &(row, span, sizes) in &placed {
                let start = row.unwrap_or_else(|| lane(&running, &collapsed, span, tolerance, cursor));
                cursor = (start + span) % n;
                let x = running[start..start + span].iter().copied().fold(0.0f32, f32::max);
                for e in &mut running[start..start + span] {
                    *e = x + pick(sizes) + col_gap;
                }
            }
            (running.iter().copied().fold(0.0f32, f32::max) - if placed.is_empty() { 0.0 } else { col_gap }).max(0.0)
        };
        (run(|s| s.0), run(|s| s.1))
    }

    /// `display: grid-lanes` with column lanes (CSS Grid 3): the columns
    /// are sized as a grid's, an item placed automatically counting in
    /// every place it could go; then each item goes, in order, where the
    /// lanes it spans are shortest so far.
    #[allow(clippy::too_many_arguments)]
    fn layout_column_lanes(
        &mut self,
        items: &[&'b BlockBox],
        s: &ComputedStyle,
        cx: f32,
        cy: f32,
        cw: f32,
        avail_h: Option<f32>,
        col_gap: f32,
        row_gap: f32,
        sub: Option<&SubAxis>,
    ) -> (f32, Option<f32>, Option<f32>, Vec<f32>, Vec<(String, usize)>, usize) {
        // Repeated intrinsic columns divide spanning items' contributions across their span.
        let intr = if sub.is_none() && s.grid_template_columns.auto_repeat.is_some() {
            let item_sizes: Vec<(f32, f32, usize)> = items
                .iter()
                .map(|i| {
                    let (mn, mx) = self.intrinsic(i);
                    (mn, mx, estimate_item_span(&i.style.grid_column, i, 0))
                })
                .collect();
            intrinsic_auto_repeat_size(&s.grid_template_columns, Some(cw), col_gap, &item_sizes)
        } else {
            None
        };
        // A subgrid's columns are its parent's.
        let (mut cols, fit_cols, col_names) = match sub {
            Some(ax) => {
                let mut names = subgrid_names(&s.grid_template_columns, ax.count);
                names.extend(ax.names.iter().cloned());
                (vec![Track::AUTO; ax.count], 0..0, names)
            }
            None => expand_sized(&s.grid_template_columns, Some(cw), col_gap, intr),
        };
        let explicit_cols = cols.len();
        let col_lines = Lines { names: col_names, areas: areas(&s.grid_template_areas).iter().map(|(&k, a)| (k, (a.2, a.3))).collect(), explicit: explicit_cols + 1 };
        // Ensure implicit tracks exist if items explicitly reference tracks beyond explicit_cols (or when template is empty).
        let mut needed_cols = explicit_cols.max(1);
        for item in items {
            let (col, mut span) = resolve(&item.style.grid_column, &col_lines);
            if is_subgrid(item, 0) {
                if let Some(k) = subgrid_span(&item.style.grid_column, &item.style.grid_template_columns) {
                    span = k;
                }
            }
            if let Some(c) = col {
                needed_cols = needed_cols.max(c + span);
            } else {
                needed_cols = needed_cols.max(span);
            }
        }
        if sub.is_none() {
            while cols.len() < needed_cols {
                let i = cols.len().saturating_sub(explicit_cols);
                cols.push(if s.grid_auto_columns.is_empty() { Track::AUTO } else { s.grid_auto_columns[i % s.grid_auto_columns.len()].clone() });
            }
        }
        let n = cols.len().max(1);
        let placement: Vec<(Option<usize>, usize)> = items
            .iter()
            .map(|item| {
                let (col, mut span) = resolve(&item.style.grid_column, &col_lines);
                if is_subgrid(item, 0) {
                    // Measured as an ordinary grid until its columns are known.
                    self.subgrids.remove(&subgrid_key(item));
                    if let Some(k) = subgrid_span(&item.style.grid_column, &item.style.grid_template_columns) {
                        span = k;
                    }
                }
                let span = span.clamp(1, n);
                (col.map(|c| c.min(n - span)), span)
            })
            .collect();
        let collapsed = lanes_collapsed(cols.len(), &fit_cols, &placement);
        // An item placed automatically counts in every open place it could go;
        // a subgrid's items count in its stead.
        let mut cells = Vec::new();
        for (&item, &(col, span)) in items.iter().zip(&placement) {
            match col {
                Some(c) => cells.push(Cell { item, col: c, col_span: span, row: 0, row_span: 1 }),
                None => {
                    let open: Vec<usize> = (0..=(n - span))
                        .filter(|&c| !(c..c + span).any(|k| collapsed.get(k).copied().unwrap_or(false)))
                        .collect();
                    if open.is_empty() {
                        cells.extend((0..=(n - span)).map(|c| Cell { item, col: c, col_span: span, row: 0, row_span: 1 }));
                    } else {
                        cells.extend(open.into_iter().map(|c| Cell { item, col: c, col_span: span, row: 0, row_span: 1 }));
                    }
                }
            }
        }
        let lines = [col_lines.names.clone(), Vec::new()];
        let contributions = if sub.is_some_and(|ax| ax.tracks.is_some()) || tracks_need_no_contributions(&cols) {
            Vec::new()
        } else {
            let min_only = tracks_need_only_minimum(&cols);
            self.column_contributions(&cells, &lines, [col_gap, row_gap], cw, None, min_only)
        };
        let stretch = s.justify_content_stretch;
        let (sizes, xs) = match sub {
            Some(ax) if ax.tracks.is_some() => shared_tracks(ax, col_gap),
            _ => {
                let sizes = size_tracks(&cols, Some(cw), col_gap, &contributions, &collapsed, stretch);
                let xs = offsets(&sizes, col_gap, &collapsed, Some(cw), s.justify_content, s.justify_content_safe);
                (sizes, xs)
            }
        };
        let rtl = s.direction.is_rtl();
        let dense_pack = s.grid_flow_dense || s.grid_lanes_dense;
        let mut running = vec![0.0f32; n];
        let tolerance = s.fit_tolerance.as_ref().map_or(s.font_size, |l| l.resolve(cw));
        let mut cursor = 0usize;
        // What each lane holds, as (top, bottom) spans, for dense packing.
        let mut taken: Vec<Vec<(f32, f32)>> = vec![Vec::new(); n];
        struct LaneItem<'b> {
            item: &'b BlockBox,
            start: usize,
            span: usize,
            y: f32,
            outer_h: f32,
            mt: f32,
            mb: f32,
            area_w: f32,
            area_x: f32,
            dx: f32,
            width: f32,
            mark_start: Mark,
            mark_end: Mark,
            r: BlockResult,
            dy_shift: f32,
        }
        let lanes_begin = self.mark();
        let mut placed_items: Vec<LaneItem<'b>> = Vec::with_capacity(items.len());
        for (&item, &(col, span)) in items.iter().zip(&placement) {
            let st = &item.style;
            let (justify, j_safe, j_normal) = resolve_grid_justify_pair(s, st);
            let auto_h_margin = st.margin[1].is_auto() || st.margin[3].is_auto();
            let is_rep = matches!(&item.content, Content::Inline(its) if matches!(its.as_slice(), [crate::boxes::Item::Replaced(_)]));
            let sub_item = is_subgrid(item, 0);
            let item_width_for = |this: &mut Self, area_w: f32| -> (f32, f32, f32, f32) {
                let (ml, mr) = (margin(&st.margin[3], area_w), margin(&st.margin[1], area_w));
                let can_stretch = sub_item
                    || st.width_intrinsic == 5
                    || (justify == Align::Stretch
                        && !auto_h_margin
                        && st.width.is_auto()
                        && !st.width_fit
                        && st.width_intrinsic == 0
                        && !(j_normal && (is_rep || crate::block::ratio_width(st, area_w).is_some())));
                if can_stretch {
                    let hb = st.padding[1].resolve(area_w) + st.padding[3].resolve(area_w) + st.border_width[1] + st.border_width[3];
                    let raw_w = (area_w - ml - mr).max(0.0);
                    let w = if sub_item {
                        raw_w
                    } else {
                        (crate::block::clamp_width(st, (raw_w - hb).max(0.0), hb, area_w) + hb).max(0.0)
                    };
                    let free = area_w - w - ml - mr;
                    let dx = if rtl { free } else { 0.0 };
                    (w, dx, ml, mr)
                } else {
                    let w = this.fit_width(item, area_w);
                    let free = area_w - w - ml - mr;
                    let dx = match (st.margin[3].is_auto(), st.margin[1].is_auto()) {
                        (true, true) => free.max(0.0) / 2.0,
                        (true, false) => free.max(0.0),
                        (false, true) => 0.0,
                        (false, false) => {
                            let j_frac = match justify {
                                Align::End | Align::LastBaseline => 1.0,
                                Align::Center => 0.5,
                                _ => 0.0,
                            };
                            let fx = if rtl { 1.0 - j_frac } else { j_frac };
                            let mut d = free * fx;
                            if j_safe {
                                if rtl {
                                    if d < free { d = free; }
                                    if d > 0.0 && free < 0.0 { d = free; }
                                } else if d < 0.0 {
                                    d = 0.0;
                                }
                            }
                            d
                        }
                    };
                    (w, dx, ml, mr)
                }
            };
            // Dense packing (CSS Grid 3 §3.1): search strictly interior openings
            // across eligible tracks (including explicitly placed tracks!), respecting
            // row_gap on both sides and fit-tolerance across eligible openings.
            let dense = if dense_pack && !sub_item {
                let c_start = col.unwrap_or(0);
                let c_end = col.unwrap_or(n - span);
                let mut openings: Vec<(usize, f32)> = Vec::new();
                for c in c_start..=c_end {
                    if col.is_none() && (c..c + span).any(|k| collapsed.get(k).copied().unwrap_or(false)) {
                        continue;
                    }
                    let run_max = running[c..c + span].iter().copied().fold(0.0f32, f32::max);
                    if run_max <= 0.01 {
                        continue;
                    }
                    let area_w = extent(&sizes, &xs, c, span);
                    let (width, _, _, _) = item_width_for(self, area_w);
                    let mark = self.mark();
                    self.measuring += 1;
                    let r = self.layout_block(item, Place { x: cx, y: cy, cw: area_w, forced_width: Some(width), bfc: true, item: true, ..Place::default() });
                    self.measuring -= 1;
                    self.rewind(mark);
                    let h = margin(&st.margin[0], area_w) + r.height + margin(&st.margin[2], area_w);
                    let mut candidates: Vec<f32> = vec![0.0];
                    for l in c..c + span {
                        candidates.extend(taken[l].iter().map(|&(_, b)| b + row_gap));
                    }
                    candidates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    candidates.dedup_by(|a, b| (*a - *b).abs() < 0.01);
                    let fits = |y: f32| {
                        y < run_max - 0.01
                            && (c..c + span).all(|l| taken[l].iter().all(|&(a, b)| y + h + row_gap <= a + 0.01 || y >= b + row_gap - 0.01))
                    };
                    if let Some(&y) = candidates.iter().find(|&&y| fits(y)) {
                        openings.push((c, y));
                    }
                }
                if let Some(min_y) = openings.iter().map(|&(_, y)| y).reduce(f32::min) {
                    openings.into_iter().find(|&(_, y)| y <= min_y + tolerance + 0.01).map(|(c, y)| (y, c))
                } else {
                    None
                }
            } else {
                None
            };
            let (start, y) = match dense {
                Some((y, c)) => (c, y),
                None => {
                    let c = col.unwrap_or_else(|| lane(&running, &collapsed, span, tolerance, cursor));
                    cursor = (c + span) % n;
                    let y = running[c..c + span].iter().copied().fold(0.0f32, f32::max);
                    (c, y)
                }
            };
            let area_w = extent(&sizes, &xs, start, span);
            let (mt, mb) = (margin(&st.margin[0], area_w), margin(&st.margin[2], area_w));
            // A subgrid shares the columns it spans, and fills them.
            if sub_item {
                let info = lane_subgrid(item, 0, &sizes, &xs, start, span, &col_lines.names, col_gap, cw);
                self.subgrids.insert(subgrid_key(item), info);
            }
            let (width, dx, _, _) = item_width_for(self, area_w);
            let area_x = if rtl { cw - xs[start] - area_w } else { xs[start] };
            let mark_start = self.mark();
            let r = self.layout_block(item, Place { x: cx + area_x + dx, y: cy + y + mt, cw: area_w, forced_width: Some(width), bfc: true, item: true, ..Place::default() });
            let mark_end = self.mark();
            let outer_h = mt + r.height + mb;
            let bottom = y + outer_h + row_gap;
            for l in start..start + span {
                running[l] = running[l].max(bottom);
                taken[l].push((y, y + outer_h));
            }
            placed_items.push(LaneItem { item, start, span, y, outer_h, mt, mb, area_w, area_x, dx, width, mark_start, mark_end, r, dy_shift: 0.0 });
        }
        let height = running.iter().copied().fold(0.0f32, f32::max);
        let used_h = (height - if items.is_empty() { 0.0 } else { row_gap }).max(0.0);

        // Stacking-axis item alignment (CSS Grid 3 §4): each item aligns within
        // the free space between its placement `y` and the next item in any of
        // its lanes (or the container's definite height / `used_h` if last).
        let stack_end = if matches!(s.align_content, ContentAlign::Start | ContentAlign::Stretch | ContentAlign::SpaceBetween) {
            avail_h.map_or(used_h, |ah| ah.max(used_h))
        } else {
            used_h
        };
        let n_items = placed_items.len();
        let limits: Vec<f32> = (0..n_items)
            .map(|i| {
                let a = &placed_items[i];
                let mut lim = stack_end;
                for (j, b) in placed_items.iter().enumerate() {
                    if i == j {
                        continue;
                    }
                    let overlaps = b.start < a.start + a.span && a.start < b.start + b.span;
                    if overlaps && b.y >= a.y + a.outer_h - 0.01 {
                        lim = lim.min((b.y - row_gap).max(a.y + a.outer_h));
                    }
                }
                lim
            })
            .collect();
        let mut relayout_targets: Vec<Option<(f32, f32)>> = Vec::with_capacity(n_items);
        let mut dy_shifts: Vec<f32> = Vec::with_capacity(n_items);
        let mut need_relayout = false;
        for (item_rec, lim) in placed_items.iter().zip(&limits) {
            let st = &item_rec.item.style;
            let avail = (lim - item_rec.y).max(0.0);
            let free = avail - item_rec.outer_h;
            let (align, a_safe, a_normal) = resolve_grid_align_pair(s, st);
            let auto_v = st.margin[0].is_auto() || st.margin[2].is_auto();
            let is_rep = matches!(&item_rec.item.content, Content::Inline(its) if matches!(its.as_slice(), [crate::boxes::Item::Replaced(_)]));
            let has_ratio = st.aspect_ratio.is_some() || is_rep;
            let mut stretch_h: Option<(f32, f32)> = None;
            let dy = match (st.margin[0].is_auto(), st.margin[2].is_auto()) {
                (true, true) => free.max(0.0) / 2.0,
                (true, false) => free.max(0.0),
                (false, true) => 0.0,
                (false, false) => match align {
                    Align::Stretch => {
                        if st.height.is_auto() && !(a_normal && has_ratio) && !a_normal {
                            let target_h = clamp_grid_height(st, avail - item_rec.mt - item_rec.mb, item_rec.area_w, avail);
                            if target_h > item_rec.r.height + 0.01 {
                                stretch_h = Some((target_h, avail));
                                let has_pct_child = matches!(&item_rec.item.content, Content::Blocks(children) if children.iter().any(|k| {
                                    matches!(&k.style.height, Size::Len(l) if l.has_percentage())
                                        || matches!(&k.style.max_height, Size::Len(l) if l.has_percentage())
                                        || k.style.min_height.has_percentage()
                                }));
                                if has_pct_child || matches!(item_rec.item.kind, Kind::Grid | Kind::Flex) {
                                    need_relayout = true;
                                }
                            }
                        }
                        0.0
                    }
                    Align::Center => free / 2.0,
                    Align::End => free,
                    _ => 0.0,
                },
            };
            let dy = if auto_v || a_safe { dy.max(0.0) } else { dy };
            relayout_targets.push(stretch_h);
            dy_shifts.push(dy);
        }
        if need_relayout {
            self.rewind(lanes_begin);
            for ((item_rec, stretch_h), &dy) in placed_items.iter_mut().zip(&relayout_targets).zip(&dy_shifts) {
                if is_subgrid(item_rec.item, 0) {
                    let info = lane_subgrid(item_rec.item, 0, &sizes, &xs, item_rec.start, item_rec.span, &col_lines.names, col_gap, cw);
                    self.subgrids.insert(subgrid_key(item_rec.item), info);
                }
                let (forced_height, ch) = match *stretch_h {
                    Some((th, av)) => (Some(th), Some(av)),
                    None => (None, None),
                };
                item_rec.mark_start = self.mark();
                item_rec.r = self.layout_block(
                    item_rec.item,
                    Place {
                        x: cx + item_rec.area_x + item_rec.dx,
                        y: cy + item_rec.y + item_rec.mt + dy,
                        cw: item_rec.area_w,
                        ch,
                        forced_width: Some(item_rec.width),
                        forced_height,
                        bfc: true,
                        item: true,
                        ..Place::default()
                    },
                );
                item_rec.mark_end = self.mark();
                item_rec.y += dy;
                item_rec.dy_shift = 0.0;
            }
        } else {
            for ((item_rec, stretch_h), &dy) in placed_items.iter_mut().zip(&relayout_targets).zip(&dy_shifts) {
                if let Some((target_h, _)) = *stretch_h {
                    self.set_height(&mut item_rec.r, target_h);
                }
                if dy.abs() > 0.01 {
                    self.translate(item_rec.mark_start, item_rec.mark_end, 0.0, dy);
                    item_rec.dy_shift = dy;
                }
            }
        }

        // Stacking-axis content alignment (`align-content`, CSS Grid 3 §4).
        let dy_content = if let Some(ah) = avail_h {
            let free = ah - used_h;
            let raw = match s.align_content {
                ContentAlign::End => free,
                ContentAlign::Center | ContentAlign::SpaceAround | ContentAlign::SpaceEvenly => free / 2.0,
                ContentAlign::Start | ContentAlign::Stretch | ContentAlign::SpaceBetween => 0.0,
            };
            if s.align_content_safe { raw.max(0.0) } else { raw }
        } else {
            0.0
        };
        if dy_content.abs() > 0.01 {
            let end_mark = self.mark();
            self.translate(lanes_begin, end_mark, 0.0, dy_content);
        }

        if self.measuring == 0 && (s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden")) {
            let mut col_map: Vec<Option<usize>> = vec![None; sizes.len()];
            let mut col_tracks: Vec<(f32, f32)> = Vec::with_capacity(sizes.len());
            for i in 0..sizes.len() {
                if !collapsed.get(i).copied().unwrap_or(false) {
                    col_map[i] = Some(col_tracks.len());
                    let (x0, x1) = if rtl {
                        (cx + cw - xs[i] - sizes[i], cx + cw - xs[i])
                    } else {
                        (cx + xs[i], cx + xs[i] + sizes[i])
                    };
                    col_tracks.push((x0, x1));
                }
            }
            let mut gl_items: Vec<crate::gaps::GridLanesItem> = Vec::with_capacity(placed_items.len());
            for rec in &placed_items {
                let dense: Vec<usize> = (rec.start..(rec.start + rec.span).min(col_map.len()))
                    .filter_map(|i| col_map[i])
                    .collect();
                if let (Some(&l0), Some(&l1)) = (dense.iter().min(), dense.iter().max()) {
                    let y0 = cy + rec.y + rec.dy_shift + dy_content;
                    let y1 = y0 + rec.mt + rec.r.height + rec.mb;
                    gl_items.push(crate::gaps::GridLanesItem {
                        lane_start: l0,
                        lane_span: l1 - l0 + 1,
                        stack_start: y0,
                        stack_end: y1,
                    });
                }
            }
            let stack_cap_end = cy + avail_h.map_or(used_h, |ah| ah.max(used_h));
            let rules = crate::gaps::grid_lanes_gap_rules(s, true, &col_tracks, cy, stack_cap_end, &gl_items);
            if !rules.is_empty() {
                self.splice_items(lanes_begin, rules);
            }
        }

        // Container baselines (CSS Grid 3 §7): first baseline is the highest
        // first baseline among items at the start of their lane; last baseline
        // is the lowest last baseline among items at the end of their lane,
        // synthesizing from the border box when an item has none.
        let mut first_baseline: Option<f32> = None;
        let mut last_baseline: Option<f32> = None;
        for (i, rec) in placed_items.iter().enumerate() {
            let is_first = !placed_items.iter().enumerate().any(|(j, o)| {
                j != i && o.start < rec.start + rec.span && rec.start < o.start + o.span && o.y + o.outer_h <= rec.y + 0.01
            });
            let is_last = !placed_items.iter().enumerate().any(|(j, o)| {
                j != i && o.start < rec.start + rec.span && rec.start < o.start + o.span && o.y >= rec.y + rec.outer_h - 0.01
            });
            let synth = cy + rec.y + rec.mt + rec.r.height;
            if is_first {
                let b = rec.r.first_baseline.unwrap_or(synth) + rec.dy_shift + dy_content;
                first_baseline = Some(first_baseline.map_or(b, |cur| cur.min(b)));
            }
            if is_last {
                let b = rec.r.last_baseline.or(rec.r.first_baseline).unwrap_or(synth) + rec.dy_shift + dy_content;
                last_baseline = Some(last_baseline.map_or(b, |cur| cur.max(b)));
            }
        }
        if first_baseline.is_none() {
            first_baseline = placed_items.iter().find_map(|rec| rec.r.first_baseline.map(|b| b + rec.dy_shift + dy_content));
        }
        if last_baseline.is_none() {
            last_baseline = placed_items.iter().rev().find_map(|rec| rec.r.last_baseline.or(rec.r.first_baseline).map(|b| b + rec.dy_shift + dy_content));
        }

        let mut names_out = vec![String::new(); sizes.len() + 1];
        for (name, i) in &col_lines.names {
            if let Some(slot) = names_out.get_mut(*i) {
                if !slot.is_empty() {
                    slot.push(' ');
                }
                slot.push_str(name);
            }
        }
        if self.measuring == 0 {
            self.last_grid_tracks = Some(crate::GridTracks {
                sizes: [sizes.iter().map(|x| x.max(0.0)).collect(), Vec::new()],
                names: [names_out, Vec::new()],
                subgrid: [sub.is_some(), false],
            });
        }
        (used_h, first_baseline, last_baseline, xs, col_lines.names, explicit_cols)
    }

    /// `display: grid-lanes` with row lanes: rows sized as a grid's from
    /// the items' heights at their max-content widths, then each item goes,
    /// in order, where the rows it spans end soonest so far.
    #[allow(clippy::too_many_arguments)]
    fn layout_row_lanes(
        &mut self,
        items: &[&'b BlockBox],
        s: &ComputedStyle,
        cx: f32,
        cy: f32,
        cw: f32,
        avail_h: Option<f32>,
        min_h: f32,
        max_h: Option<f32>,
        col_gap: f32,
        row_gap: f32,
        sub: Option<&SubAxis>,
        sub_key: usize,
    ) -> (f32, Option<f32>, Option<f32>, Vec<f32>, Vec<(String, usize)>, usize) {
        // Repeated intrinsic rows divide spanning items' heights across their span.
        let intr = if sub.is_none() && s.grid_template_rows.auto_repeat.is_some() {
            let mut item_sizes: Vec<(f32, f32, usize)> = Vec::with_capacity(items.len());
            for item in items {
                if is_subgrid(item, 1) {
                    self.subgrids.remove(&subgrid_key(item));
                }
                let width = self.fit_width(item, 1.0e6);
                let mark = self.mark();
                self.measuring += 1;
                let r = self.layout_block(item, Place { x: cx, y: cy, cw, forced_width: Some(width), bfc: true, item: true, ..Place::default() });
                self.measuring -= 1;
                self.rewind(mark);
                let h = r.height + margin(&item.style.margin[0], cw) + margin(&item.style.margin[2], cw);
                item_sizes.push((h, h, estimate_item_span(&item.style.grid_row, item, 1)));
            }
            intrinsic_auto_repeat_size(&s.grid_template_rows, avail_h.or(max_h), row_gap, &item_sizes)
        } else {
            None
        };
        // A subgrid's rows are its parent's.
        let (mut rows, fit_rows, row_names) = match sub {
            Some(ax) => {
                let mut names = subgrid_names(&s.grid_template_rows, ax.count);
                names.extend(ax.names.iter().cloned());
                (vec![Track::AUTO; ax.count], 0..0, names)
            }
            None => expand_in(&s.grid_template_rows, avail_h.or(max_h), min_h, row_gap, intr),
        };
        let explicit_rows = rows.len();
        let row_lines = Lines { names: row_names, areas: areas(&s.grid_template_areas).iter().map(|(&k, a)| (k, (a.0, a.1))).collect(), explicit: explicit_rows + 1 };
        let mut needed_rows = explicit_rows.max(1);
        for item in items {
            let (row, mut span) = resolve(&item.style.grid_row, &row_lines);
            if is_subgrid(item, 1) {
                if let Some(k) = subgrid_span(&item.style.grid_row, &item.style.grid_template_rows) {
                    span = k;
                }
            }
            if let Some(r) = row {
                needed_rows = needed_rows.max(r + span);
            } else {
                needed_rows = needed_rows.max(span);
            }
        }
        if sub.is_none() {
            while rows.len() < needed_rows {
                let i = rows.len().saturating_sub(explicit_rows);
                rows.push(if s.grid_auto_rows.is_empty() { Track::AUTO } else { s.grid_auto_rows[i % s.grid_auto_rows.len()].clone() });
            }
        }
        let n = rows.len().max(1);
        // Each item at its max-content width; its height and baselines measured there.
        struct MeasuredRow {
            row: Option<usize>,
            span: usize,
            width: f32,
            outer_h: f32,
            first_base: Option<f32>,
            last_base: Option<f32>,
        }
        let placement: Vec<(Option<usize>, usize)> = items
            .iter()
            .map(|item| {
                let (row, mut span) = resolve(&item.style.grid_row, &row_lines);
                if is_subgrid(item, 1) {
                    if let Some(k) = subgrid_span(&item.style.grid_row, &item.style.grid_template_rows) {
                        span = k;
                    }
                }
                let span = span.clamp(1, n);
                (row.map(|r| r.min(n - span)), span)
            })
            .collect();
        let collapsed = lanes_collapsed(rows.len(), &fit_rows, &placement);
        let open_starts = |row: Option<usize>, span: usize| -> Vec<usize> {
            match row {
                Some(r) => vec![r],
                None => {
                    let open: Vec<usize> = (0..=(n - span))
                        .filter(|&r| !(r..r + span).any(|k| collapsed.get(k).copied().unwrap_or(false)))
                        .collect();
                    if open.is_empty() { (0..=(n - span)).collect() } else { open }
                }
            }
        };
        let mut measured: Vec<MeasuredRow> = Vec::with_capacity(items.len());
        let mut contributions = Vec::new();
        for (&item, &(row, span)) in items.iter().zip(&placement) {
            let st = &item.style;
            // A row subgrid needs its spanned row count and inherited line names
            // BEFORE `fit_width` so its intrinsic width reflects its subgrid rows.
            let sub_item = is_subgrid(item, 1);
            let k = subgrid_key(item);
            if sub_item {
                let inherited_names = match row {
                    Some(r) => row_lines.names.iter().filter(|(_, i)| (r..=r + span).contains(i)).map(|(nm, i)| (nm.clone(), i - r)).collect(),
                    None => Vec::new(),
                };
                let ax = SubAxis { count: span, names: inherited_names, gap: row_gap, ..SubAxis::default() };
                self.subgrids.insert(k, [None, Some(ax)]);
            }
            // Percentage heights resolve against the row lanes the item is
            // in if their size is fixed; an auto-placed item's against the
            // first lanes, when all are the same. (Only for the item's own
            // percentage height: others would take it as a stretch size.)
            let own_pct = matches!(&st.height, Size::Len(l) if l.has_percentage());
            let area_h = if !own_pct {
                None
            } else {
                match row {
                    Some(r) => fixed_extent(&rows, r, span, row_gap, avail_h),
                    None => fixed_extent(&rows, 0, span, row_gap, avail_h).filter(|_| rows.windows(2).all(|w| w[0].max == w[1].max)),
                }
            };
            let outer_ch = self.inline_ch;
            if area_h.is_some() {
                self.inline_ch = area_h;
            }
            let width = self.fit_width(item, 1.0e6);
            self.inline_ch = outer_ch;
            let mark = self.mark();
            let mt = margin(&st.margin[0], cw);
            let mb = margin(&st.margin[2], cw);
            self.measuring += 1;
            let r = self.layout_block(item, Place { x: cx, y: cy + mt, cw, forced_width: Some(width), bfc: true, item: true, ..Place::default() });
            self.measuring -= 1;
            self.rewind(mark);
            let outer = mt + r.height + mb;
            let fb = r.first_baseline.map(|b| b - cy);
            let lb = r.last_baseline.map(|b| b - cy);
            if let Some(inner) = sub_item.then(|| self.subgrid_heights.remove(&k)).flatten() {
                let (top, bottom) = subgrid_edges(st, 1, cw);
                let own = if st.row_gap_normal { row_gap } else { st.row_gap.resolve(avail_h.unwrap_or(0.0)) };
                let d = (own - row_gap) / 2.0;
                for at in open_starts(row, span) {
                    for c in &inner {
                        let edge = if c.start == 0 { top } else { d } + if c.start + c.span >= span { bottom } else { d };
                        contributions.push(Contribution {
                            start: at + c.start,
                            span: c.span,
                            min: (c.min + edge).max(0.0),
                            max: (c.max + edge).max(0.0),
                            minimum: (c.minimum + edge).max(0.0),
                            floor: (c.floor + edge).max(0.0),
                            ..*c
                        });
                    }
                    contributions.extend(edge_contributions(at, span, (top, bottom), d));
                }
                measured.push(MeasuredRow { row, span, width, outer_h: outer, first_base: fb, last_base: lb });
                continue;
            }
            measured.push(MeasuredRow { row, span, width, outer_h: outer, first_base: fb, last_base: lb });
        }
        // Compute per-row baseline ascent/descent groups for row-track sizing & alignment.
        let mut row_ascents: Vec<f32> = vec![0.0; n];
        let mut row_descents: Vec<f32> = vec![0.0; n];
        let mut row_last_descents: Vec<f32> = vec![0.0; n];
        let mut row_last_ascents: Vec<f32> = vec![0.0; n];
        for (item, m) in items.iter().zip(&measured) {
            if m.span != 1 {
                continue;
            }
            let st = &item.style;
            if st.margin[0].is_auto() || st.margin[2].is_auto() {
                continue;
            }
            let (align, _, _) = resolve_grid_align_pair(s, st);
            let rows_iter: Vec<usize> = match m.row {
                Some(r) => vec![r],
                None => (0..n).collect(),
            };
            if align == Align::Baseline {
                let asc = m.first_base.unwrap_or(m.outer_h);
                let desc = (m.outer_h - asc).max(0.0);
                for r in rows_iter {
                    row_ascents[r] = row_ascents[r].max(asc);
                    row_descents[r] = row_descents[r].max(desc);
                }
            } else if align == Align::LastBaseline {
                let lb = m.last_base.unwrap_or(m.outer_h);
                let desc = (m.outer_h - lb).max(0.0);
                for r in rows_iter {
                    row_last_ascents[r] = row_last_ascents[r].max(lb);
                    row_last_descents[r] = row_last_descents[r].max(desc);
                }
            }
        }
        for (item, m) in items.iter().zip(&measured) {
            if is_subgrid(item, 1) {
                continue;
            }
            let st = &item.style;
            let (align, _, _) = resolve_grid_align_pair(s, st);
            let auto_v = st.margin[0].is_auto() || st.margin[2].is_auto();
            for start in open_starts(m.row, m.span) {
                let mut h = m.outer_h;
                if m.span == 1 && !auto_v {
                    if align == Align::Baseline {
                        h = h.max(row_ascents[start] + row_descents[start]);
                    } else if align == Align::LastBaseline {
                        h = h.max(row_last_ascents[start] + row_last_descents[start]);
                    }
                }
                let mut k = Contribution::new(start, m.span, h, h);
                row_minimum(&mut k, item, margin(&st.margin[0], m.width) + margin(&st.margin[2], m.width), m.width);
                contributions.push(k);
            }
        }
        let stretch = s.align_content == ContentAlign::Stretch;
        let mut intrinsic_row_h: Option<f32> = None;
        let (sizes, ys) = match sub {
            Some(ax) if ax.tracks.is_some() => shared_tracks(ax, row_gap),
            _ => {
                if sub.is_some() {
                    // The parent sizes the rows: it takes what the items ask.
                    self.subgrid_heights.insert(sub_key, contributions.clone());
                }
                let mut sizes = size_tracks(&rows, avail_h, row_gap, &contributions, &collapsed, stretch);
                let mut ys_avail = avail_h;
                if avail_h.is_none() && sub.is_none() {
                    let live = (0..rows.len()).filter(|&i| !collapsed.get(i).copied().unwrap_or(false)).count();
                    let raw_h = sizes.iter().sum::<f32>() + row_gap * live.saturating_sub(1) as f32;
                    intrinsic_row_h = Some(raw_h);
                    let clamped_h = max_h.map_or(raw_h, |m| raw_h.min(m)).max(min_h);
                    let has_flex = rows.iter().any(|t| matches!(t.max, TrackSize::Fr(_)));
                    if has_percentage(&rows) || has_flex || (clamped_h - raw_h).abs() > 0.01 {
                        sizes = size_tracks(&rows, Some(clamped_h), row_gap, &contributions, &collapsed, stretch);
                        ys_avail = Some(clamped_h);
                    }
                }
                let ys = offsets(&sizes, row_gap, &collapsed, ys_avail, content_justify(s.align_content), s.align_content_safe);
                (sizes, ys)
            }
        };
        let rtl = s.direction.is_rtl();
        let dense_pack = s.grid_flow_dense || s.grid_lanes_dense;
        let tolerance = s.fit_tolerance.as_ref().map_or(s.font_size, |l| l.resolve(avail_h.unwrap_or(0.0)));
        // Pass 1: determine each item's row lane `start` and stacking coordinate `x`.
        let mut running = vec![0.0f32; n];
        let mut taken: Vec<Vec<(f32, f32)>> = vec![Vec::new(); n];
        let mut cursor = 0usize;
        struct RowPlan<'b> {
            item: &'b BlockBox,
            start: usize,
            span: usize,
            x: f32,
            width: f32,
            outer_w: f32,
            ml: f32,
            mr: f32,
        }
        let mut plans: Vec<RowPlan<'b>> = Vec::with_capacity(items.len());
        for (&item, m) in items.iter().zip(&measured) {
            let st = &item.style;
            let (ml, mr) = (margin(&st.margin[3], cw), margin(&st.margin[1], cw));
            let outer_w = ml + m.width + mr;
            let dense = if dense_pack && !is_subgrid(item, 1) {
                let r_start = m.row.unwrap_or(0);
                let r_end = m.row.unwrap_or(n - m.span);
                let mut openings: Vec<(usize, f32)> = Vec::new();
                for r in r_start..=r_end {
                    if m.row.is_none() && (r..r + m.span).any(|k| collapsed.get(k).copied().unwrap_or(false)) {
                        continue;
                    }
                    let run_max = running[r..r + m.span].iter().copied().fold(0.0f32, f32::max);
                    if run_max <= 0.01 {
                        continue;
                    }
                    let mut candidates: Vec<f32> = vec![0.0];
                    for l in r..r + m.span {
                        candidates.extend(taken[l].iter().map(|&(_, b)| b + col_gap));
                    }
                    candidates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    candidates.dedup_by(|a, b| (*a - *b).abs() < 0.01);
                    let fits = |x: f32| {
                        x < run_max - 0.01
                            && (r..r + m.span).all(|l| taken[l].iter().all(|&(a, b)| x + outer_w + col_gap <= a + 0.01 || x >= b + col_gap - 0.01))
                    };
                    if let Some(&x) = candidates.iter().find(|&&x| fits(x)) {
                        openings.push((r, x));
                    }
                }
                if let Some(min_x) = openings.iter().map(|&(_, x)| x).reduce(f32::min) {
                    openings.into_iter().find(|&(_, x)| x <= min_x + tolerance + 0.01).map(|(r, x)| (x, r))
                } else {
                    None
                }
            } else {
                None
            };
            let (start, x) = match dense {
                Some((x, r)) => (r, x),
                None => {
                    let r = m.row.unwrap_or_else(|| lane(&running, &collapsed, m.span, tolerance, cursor));
                    cursor = (r + m.span) % n;
                    let x = running[r..r + m.span].iter().copied().fold(0.0f32, f32::max);
                    (r, x)
                }
            };
            let end = x + outer_w + col_gap;
            for l in start..start + m.span {
                running[l] = running[l].max(end);
                taken[l].push((x, x + outer_w));
            }
            plans.push(RowPlan { item, start, span: m.span, x, width: m.width, outer_w, ml, mr });
        }
        let used_w = (running.iter().copied().fold(0.0f32, f32::max) - if items.is_empty() { 0.0 } else { col_gap }).max(0.0);
        // Stacking-axis alignment limits along X for each item.
        let stack_end_x = if matches!(s.justify_content, Justify::Start | Justify::SpaceBetween) {
            cw.max(used_w)
        } else {
            used_w
        };
        let n_items = plans.len();
        let x_limits: Vec<f32> = (0..n_items)
            .map(|i| {
                let a = &plans[i];
                let mut lim = stack_end_x;
                for (j, b) in plans.iter().enumerate() {
                    if i == j {
                        continue;
                    }
                    let overlaps = b.start < a.start + a.span && a.start < b.start + b.span;
                    if overlaps && b.x >= a.x + a.outer_w - 0.01 {
                        lim = lim.min((b.x - col_gap).max(a.x + a.outer_w));
                    }
                }
                lim
            })
            .collect();
        // Stacking-axis content alignment (`justify-content`) along X.
        let free_w = cw - used_w;
        let dx_content = {
            let raw = match s.justify_content {
                Justify::End => free_w,
                Justify::Center | Justify::SpaceAround | Justify::SpaceEvenly => free_w / 2.0,
                Justify::Start | Justify::SpaceBetween => 0.0,
            };
            let d = if s.justify_content_safe { raw.max(0.0) } else { raw };
            if rtl { -d } else { d }
        };

        let lanes_begin = self.mark();
        let mut first_baseline: Option<f32> = None;
        let mut last_baseline: Option<f32> = None;
        let record_row_lane_gaps = self.measuring == 0 && (s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden"));
        let mut row_lane_item_spans: Vec<(usize, usize, f32, f32)> = if record_row_lane_gaps {
            Vec::with_capacity(plans.len())
        } else {
            Vec::new()
        };
        // The container's baselines come from the first and last lanes
        // that hold items, as a grid's from its first and last rows
        // (CSS Grid 1 §10.8): from the first item there (the last, for
        // the last baseline); one without a baseline has it synthesized
        // from its border box.
        let first_lane = plans.iter().map(|p| p.start).min().unwrap_or(0);
        let last_lane = plans.iter().map(|p| p.start + p.span).max().unwrap_or(n);
        // Pass 2: lay out every item with final stacking-axis width/offset and track-axis alignment.
        for (plan, lim) in plans.iter().zip(x_limits) {
            let item = plan.item;
            let st = &item.style;
            let area_h = extent(&sizes, &ys, plan.start, plan.span);
            let (mt, mb) = (margin(&st.margin[0], cw), margin(&st.margin[2], cw));
            let sub_item = is_subgrid(item, 1);
            if sub_item {
                let info = lane_subgrid(item, 1, &sizes, &ys, plan.start, plan.span, &row_lines.names, row_gap, cw);
                self.subgrids.insert(subgrid_key(item), info);
            }
            // Stacking-axis (X) self alignment (`justify-items` / `justify-self`).
            let avail_x = (lim - plan.x).max(0.0);
            let (justify, j_safe, j_normal) = resolve_grid_justify_pair(s, st);
            let auto_h = st.margin[1].is_auto() || st.margin[3].is_auto();
            let is_rep = matches!(&item.content, Content::Inline(its) if matches!(its.as_slice(), [crate::boxes::Item::Replaced(_)]));
            let (final_w, dx_logical) = if !sub_item && justify == Align::Stretch && !j_normal && !auto_h && st.width.is_auto() && !is_rep {
                let hb = st.padding[1].resolve(cw) + st.padding[3].resolve(cw) + st.border_width[1] + st.border_width[3];
                let raw_w = (avail_x - plan.ml - plan.mr).max(0.0);
                let w = (crate::block::clamp_width(st, (raw_w - hb).max(0.0), hb, cw) + hb).max(plan.width);
                (w, 0.0)
            } else {
                let free_x = avail_x - plan.outer_w;
                let d = match (if rtl { st.margin[1].is_auto() } else { st.margin[3].is_auto() }, if rtl { st.margin[3].is_auto() } else { st.margin[1].is_auto() }) {
                    (true, true) => free_x.max(0.0) / 2.0,
                    (true, false) => free_x.max(0.0),
                    (false, true) => 0.0,
                    (false, false) => match justify {
                        Align::Center => free_x / 2.0,
                        Align::End => free_x,
                        _ => 0.0,
                    },
                };
                (plan.width, if auto_h || j_safe { d.max(0.0) } else { d })
            };
            let phys_x = if rtl {
                cx + cw - (plan.x + dx_logical + final_w + plan.mr) - plan.ml
            } else {
                cx + plan.x + dx_logical
            };
            if record_row_lane_gaps {
                let outer_x0 = phys_x - plan.ml + dx_content;
                let outer_x1 = phys_x + final_w + plan.mr + dx_content;
                row_lane_item_spans.push((plan.start, plan.span, outer_x0, outer_x1));
            }
            // Track-axis (Y) alignment (`align-items` / `align-self`).
            let (align, a_safe, a_normal) = resolve_grid_align_pair(s, st);
            let auto_v = st.margin[0].is_auto() || st.margin[2].is_auto();
            let has_ratio = st.aspect_ratio.is_some() || is_rep;
            let stretched = sub_item
                || (align == Align::Stretch
                    && st.height.is_auto()
                    && !(a_normal && has_ratio)
                    && !auto_v);
            let forced_height = stretched.then(|| {
                if sub_item {
                    (area_h - mt - mb).max(0.0)
                } else {
                    clamp_grid_height(st, area_h - mt - mb, cw, area_h)
                }
            });
            let start_mark = self.mark();
            let r = self.layout_block(
                item,
                Place {
                    x: phys_x,
                    y: cy + ys[plan.start] + mt,
                    cw,
                    ch: Some(area_h),
                    forced_width: Some(final_w),
                    forced_height,
                    bfc: true,
                    item: true,
                    ..Place::default()
                },
            );
            let outer_h = mt + r.height + mb;
            let dy = if stretched {
                0.0
            } else {
                match (st.margin[0].is_auto(), st.margin[2].is_auto()) {
                    (true, true) => (area_h - outer_h).max(0.0) / 2.0,
                    (true, false) => (area_h - outer_h).max(0.0),
                    (false, true) => 0.0,
                    (false, false) => match align {
                        Align::Center => (area_h - outer_h) / 2.0,
                        Align::End => area_h - outer_h,
                        Align::Baseline if plan.span == 1 => {
                            let base = r.first_baseline.map_or(mt + r.height, |b| b - (cy + ys[plan.start]));
                            row_ascents[plan.start] - base
                        }
                        Align::LastBaseline if plan.span == 1 => {
                            let lb = r.last_baseline.map_or(mt + r.height, |b| b - (cy + ys[plan.start]));
                            (area_h - row_last_descents[plan.start]) - lb
                        }
                        Align::LastBaseline => area_h - outer_h,
                        _ => 0.0,
                    },
                }
            };
            let dy = if auto_v || a_safe || align == Align::Baseline { dy.max(0.0) } else { dy };
            if dy.abs() > 0.01 {
                let end_mark = self.mark();
                self.translate(start_mark, end_mark, 0.0, dy);
            }
            let synth = cy + ys[plan.start] + mt + r.height;
            // The first item placed in the first lane, the last in the last.
            if plan.start == first_lane && first_baseline.is_none() {
                first_baseline = Some(r.first_baseline.unwrap_or(synth) + dy);
            }
            if plan.start + plan.span == last_lane {
                last_baseline = Some(r.last_baseline.or(r.first_baseline).unwrap_or(synth) + dy);
            }
        }
        if dx_content.abs() > 0.01 {
            let end_mark = self.mark();
            self.translate(lanes_begin, end_mark, dx_content, 0.0);
        }
        if record_row_lane_gaps {
            let mut row_map: Vec<Option<usize>> = vec![None; sizes.len()];
            let mut row_tracks: Vec<(f32, f32)> = Vec::with_capacity(sizes.len());
            for i in 0..sizes.len() {
                if !collapsed.get(i).copied().unwrap_or(false) {
                    row_map[i] = Some(row_tracks.len());
                    row_tracks.push((cy + ys[i], cy + ys[i] + sizes[i]));
                }
            }
            let mut gl_items: Vec<crate::gaps::GridLanesItem> = Vec::with_capacity(row_lane_item_spans.len());
            for (start, span, x0, x1) in row_lane_item_spans {
                let dense: Vec<usize> = (start..(start + span).min(row_map.len()))
                    .filter_map(|i| row_map[i])
                    .collect();
                if let (Some(&l0), Some(&l1)) = (dense.iter().min(), dense.iter().max()) {
                    gl_items.push(crate::gaps::GridLanesItem {
                        lane_start: l0,
                        lane_span: l1 - l0 + 1,
                        stack_start: x0,
                        stack_end: x1,
                    });
                }
            }
            let stack_cap_end = cx + cw.max(used_w);
            let rules = crate::gaps::grid_lanes_gap_rules(s, false, &row_tracks, cx, stack_cap_end, &gl_items);
            if !rules.is_empty() {
                self.splice_items(lanes_begin, rules);
            }
        }
        let height = intrinsic_row_h.unwrap_or_else(|| if sizes.is_empty() { 0.0 } else { ys[sizes.len()] - ys[0] - row_gap });
        let used_h = height.max(0.0);
        let mut names_out = vec![String::new(); sizes.len() + 1];
        for (name, i) in &row_lines.names {
            if let Some(slot) = names_out.get_mut(*i) {
                if !slot.is_empty() {
                    slot.push(' ');
                }
                slot.push_str(name);
            }
        }
        if self.measuring == 0 {
            self.last_grid_tracks = Some(crate::GridTracks {
                sizes: [Vec::new(), sizes.iter().map(|x| x.max(0.0)).collect()],
                names: [Vec::new(), names_out],
                subgrid: [false, sub.is_some()],
            });
        }
        (used_h, first_baseline, last_baseline, ys, row_lines.names, explicit_rows)
    }

    /// `min_h` and `max_h` are the grid's content-box min and max heights.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_grid(&mut self, all: &'b [BlockBox], s: &ComputedStyle, cx: f32, cy: f32, cw: f32, avail_h: Option<f32>, min_h: f32, max_h: Option<f32>) -> (f32, Option<f32>, Option<f32>) {
        let grid_mark = self.mark();
        let mut items: Vec<&'b BlockBox> = Vec::with_capacity(all.len());
        let mut absolute: Vec<(&'b BlockBox, u32, bool)> = Vec::new();
        for item in all {
            let contains = (s.is_positioned() || s.has_transform() || s.perspective.is_some() || s.will_change_abspos_cb) && item.style.position != slop_style::Position::Fixed;
            if item.style.is_out_of_flow() {
                // Record document order where met in flow, defer after layout
                // once the grid's content box and track lines are known.
                let order = self.next_order();
                absolute.push((item, order, contains));
            } else {
                items.push(item);
            }
        }
        items.sort_by_key(|i| i.style.order);
        // Resolve inline-axis (`justify`) and block-axis (`align`) self/items
        // alignment for a child of this grid container (CSS Align 3 §4.2).
        let resolve_grid_justify = |st: &ComputedStyle| -> (Align, bool, bool) {
            let rtl = s.direction.is_rtl();
            let child_rtl = st.direction.is_rtl();
            let pw = s.writing_mode;
            let ow = st.writing_mode;
            let same_orient = (pw == crate::orient::HORIZONTAL) == (ow == crate::orient::HORIZONTAL);
            let raw_j = st.justify_self.unwrap_or(s.justify_items);
            let j_safe = if st.justify_self.is_some() { st.justify_self_safe } else { s.justify_items_safe };
            let j_normal = if st.justify_self.is_some() { st.justify_self_normal } else { s.justify_items_normal };
            let j_align = if same_orient && pw != crate::orient::SIDEWAYS_LR && ow != crate::orient::SIDEWAYS_LR {
                raw_j.logical(rtl, child_rtl)
            } else {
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
                match raw_j {
                    Align::SelfStart => if opp { Align::End } else { Align::Start },
                    Align::SelfEnd => if opp { Align::Start } else { Align::End },
                    other => other.logical(rtl, child_rtl),
                }
            };
            (j_align, j_safe, j_normal)
        };
        let resolve_grid_align = |st: &ComputedStyle| -> (Align, bool, bool) {
            let child_rtl = st.direction.is_rtl();
            let pw = s.writing_mode;
            let ow = st.writing_mode;
            let same_orient = (pw == crate::orient::HORIZONTAL) == (ow == crate::orient::HORIZONTAL);
            let raw_a = st.align_self.unwrap_or(s.align_items);
            let a_safe = if st.align_self.is_some() { st.align_self_safe } else { s.align_items_safe };
            let a_normal = if st.align_self.is_some() { st.align_self_normal } else { s.align_items_normal };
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
            let a_align = match raw_a {
                Align::SelfStart => if opp_block { Align::End } else { Align::Start },
                Align::SelfEnd => if opp_block { Align::Start } else { Align::End },
                Align::Left => match pw {
                    crate::orient::VERTICAL_RL | crate::orient::SIDEWAYS_RL => Align::End,
                    _ => Align::Start,
                },
                Align::Right => match pw {
                    crate::orient::VERTICAL_LR | crate::orient::SIDEWAYS_LR => Align::End,
                    _ => Align::Start,
                },
                other => other,
            };
            (a_align, a_safe, a_normal)
        };
        let grid_abspos_align = |st: &ComputedStyle| -> (f32, f32, Option<f32>, Option<f32>) {
            let rtl = s.direction.is_rtl();
            let (j_align, j_safe, _) = resolve_grid_justify(st);
            let j_frac = match j_align {
                Align::End | Align::LastBaseline => 1.0,
                Align::Center => 0.5,
                _ => 0.0,
            };
            let fx = if rtl { 1.0 - j_frac } else { j_frac };
            let safe_fx = j_safe.then_some(if rtl { 1.0 } else { 0.0 });
            let (a_align, a_safe, _) = resolve_grid_align(st);
            let fy = match a_align {
                Align::End | Align::LastBaseline => 1.0,
                Align::Center => 0.5,
                _ => 0.0,
            };
            let safe_fy = a_safe.then_some(0.0);
            (fx, fy, safe_fx, safe_fy)
        };
        // A subgrid: what its parent says of the axes it shares.
        let key = all.as_ptr() as usize;
        let info: SubgridInfo = self.subgrids.get(&key).cloned().unwrap_or_default();
        let sub_cols = info[0].clone().filter(|_| s.grid_template_columns.subgrid);
        let sub_rows = info[1].clone().filter(|_| s.grid_template_rows.subgrid);
        // A subgrid's `normal` gap is its parent's (CSS Grid 2 §9.3).
        let col_gap = match &sub_cols {
            Some(ax) if s.column_gap_normal => ax.gap,
            _ => s.column_gap.resolve(cw),
        };
        let row_gap = match &sub_rows {
            Some(ax) if s.row_gap_normal => ax.gap,
            _ => s.row_gap.resolve(avail_h.unwrap_or(0.0)),
        };
        // Masonry with column or row lanes (CSS Grid 3): dispatch with abspos track line resolution.
        if s.grid_lanes {
            let row_lanes = if !s.grid_template_columns.is_empty() {
                false
            } else if !s.grid_template_rows.is_empty() {
                true
            } else {
                s.grid_lanes_direction == 2 || (s.grid_lanes_direction == 0 && s.grid_flow_column)
            };
            let pad = |i: usize| s.padding[i].resolve(cw);
            let rtl = s.direction.is_rtl();
            let named_areas = areas(&s.grid_template_areas);
            let resolve_abs_axis = |lines: &[slop_style::grid::GridLine; 2], at: &[f32], gap: f32, before: f32, after: f32, explicit: usize, ln: &Lines| -> (f32, f32) {
                use slop_style::grid::GridLine as L;
                let n = at.len().saturating_sub(1) as i32;
                let line = |l: &L, is_end: bool| -> Option<usize> {
                    let i: i32 = match l {
                        L::Line(k) => if *k > 0 { *k - 1 } else { explicit as i32 + 1 + *k },
                        L::Named(name) => ln.named(name, is_end)? as i32,
                        L::NamedNth(name, k) => {
                            let all = ln.all(name);
                            let idx = if *k > 0 { all.get((*k - 1) as usize).copied()? } else { all.get(all.len().checked_sub(k.unsigned_abs() as usize)?).copied()? };
                            idx as i32
                        }
                        _ => return None,
                    };
                    (0..=n).contains(&i).then_some(i as usize)
                };
                let mut start = line(&lines[0], false);
                let mut end = line(&lines[1], true);
                if let (Some(st_i), L::Span(k)) = (start, &lines[1]) {
                    let e = st_i + *k as usize;
                    end = (e <= n as usize).then_some(e);
                } else if let (L::Span(k), Some(en_i)) = (&lines[0], end) {
                    start = en_i.checked_sub(*k as usize);
                } else if let (Some(st_i), L::SpanNamed(name, k)) = (start, &lines[1]) {
                    let hits: Vec<usize> = ln.all(name).into_iter().filter(|&i| i > st_i).collect();
                    end = hits.get((*k as usize).saturating_sub(1)).copied().filter(|&i| i <= n as usize);
                } else if let (L::SpanNamed(name, k), Some(en_i)) = (&lines[0], end) {
                    let hits: Vec<usize> = ln.all(name).into_iter().rev().filter(|&i| i < en_i).collect();
                    start = hits.get((*k as usize).saturating_sub(1)).copied();
                }
                let end = end.filter(|e| start.is_none_or(|s| *e >= s));
                let x0 = start.map_or(-before, |s| at[s]);
                let x1 = end.map_or(after, |e| {
                    if start == Some(e) {
                        at[e]
                    } else {
                        at[e] - if e < n as usize && e > 0 { gap } else { 0.0 }
                    }
                });
                (x0, (x1 - x0).max(0.0))
            };
            let auto_lines = |l: &[slop_style::grid::GridLine; 2]| l.iter().all(|g| matches!(g, slop_style::grid::GridLine::Auto));
            if !row_lanes {
                let (h, fb, lb, xs, col_names, explicit_cols) = self.layout_column_lanes(&items, s, cx, cy, cw, avail_h, col_gap, row_gap, sub_cols.as_ref());
                let rows_end = avail_h.unwrap_or(h);
                let col_ln = Lines {
                    names: col_names,
                    areas: named_areas.iter().map(|(&k, a)| (k, (a.2, a.3))).collect(),
                    explicit: explicit_cols + 1,
                };
                for (item, order, contains) in absolute.drain(..) {
                    let (fx, fy, safe_fx, safe_fy) = grid_abspos_align(&item.style);
                    if !contains || auto_lines(&item.style.grid_column) {
                        let rect = if contains {
                            [cx - pad(3), cy - pad(0), cw + pad(1) + pad(3), rows_end + pad(0) + pad(2)]
                        } else {
                            [cx, cy, cw, rows_end]
                        };
                        self.defer_in_aligned(item, rect[0], rect[1], None, order, Some((rect, fx, fy, safe_fx, safe_fy)));
                    } else {
                        let (x, w) = resolve_abs_axis(&item.style.grid_column, &xs, col_gap, pad(3), cw + pad(1), explicit_cols, &col_ln);
                        let x = if rtl { cw - x - w } else { x };
                        let rect = [cx + x, cy - pad(0), w, rows_end + pad(0) + pad(2)];
                        self.defer_in_aligned(item, rect[0], rect[1], Some(rect), order, Some((rect, fx, fy, safe_fx, safe_fy)));
                    }
                }
                return (h, fb, lb);
            } else {
                let (h, fb, lb, ys, row_names, explicit_rows) = self.layout_row_lanes(&items, s, cx, cy, cw, avail_h, min_h, max_h, col_gap, row_gap, sub_rows.as_ref(), key);
                let rows_end = avail_h.unwrap_or(h);
                let row_ln = Lines {
                    names: row_names,
                    areas: named_areas.iter().map(|(&k, a)| (k, (a.0, a.1))).collect(),
                    explicit: explicit_rows + 1,
                };
                for (item, order, contains) in absolute.drain(..) {
                    let (fx, fy, safe_fx, safe_fy) = grid_abspos_align(&item.style);
                    if !contains || auto_lines(&item.style.grid_row) {
                        let rect = if contains {
                            [cx - pad(3), cy - pad(0), cw + pad(1) + pad(3), rows_end + pad(0) + pad(2)]
                        } else {
                            [cx, cy, cw, rows_end]
                        };
                        self.defer_in_aligned(item, rect[0], rect[1], None, order, Some((rect, fx, fy, safe_fx, safe_fy)));
                    } else {
                        let (y, ah) = resolve_abs_axis(&item.style.grid_row, &ys, row_gap, pad(0), rows_end + pad(2), explicit_rows, &row_ln);
                        let rect = [cx - pad(3), cy + y, cw + pad(1) + pad(3), ah];
                        self.defer_in_aligned(item, rect[0], rect[1], Some(rect), order, Some((rect, fx, fy, safe_fx, safe_fy)));
                    }
                }
                return (h, fb, lb);
            }
        }

        let Placement { cells, cols, rows, fit_cols, fit_rows, col_off, row_off, explicit_cols, explicit_rows, col_names: col_names_list, row_names: row_names_list, lines: placed_lines } = grid_placement(&items, s, [(Some(cw), 0.0), (avail_h.or(max_h), min_h)], col_gap, row_gap, [sub_cols.as_ref(), sub_rows.as_ref()]);
        // auto-fit: repeated columns that ended up empty collapse.
        let collapsed_cols: Vec<bool> = if fit_cols.is_empty() {
            Vec::new()
        } else {
            (0..cols.len()).map(|i| fit_cols.contains(&i) && !cells.iter().any(|c| c.col <= i && i < c.col + c.col_span)).collect()
        };

        // Column sizes come from the items' intrinsic widths; a subgrid's
        // are its parent's.
        let (col_sizes, xs) = match &sub_cols {
            Some(ax) if ax.tracks.is_some() => shared_tracks(ax, col_gap),
            _ => {
                let contributions = if tracks_need_no_contributions(&cols) {
                    Vec::new()
                } else {
                    let min_only = tracks_need_only_minimum(&cols);
                    self.column_contributions(&cells, &placed_lines, [col_gap, row_gap], cw, Some((&rows, avail_h, row_gap)), min_only)
                };
                // `justify-content: normal` stretches auto tracks; any other value
                // leaves them at their size and distributes the free space instead.
                let stretch_cols = s.justify_content_stretch;
                let col_sizes = size_tracks(&cols, Some(cw), col_gap, &contributions, &collapsed_cols, stretch_cols);
                let xs = offsets(&col_sizes, col_gap, &collapsed_cols, Some(cw), s.justify_content, s.justify_content_safe);
                (col_sizes, xs)
            }
        };

        // Subgrids among the items: tell each what it shares, the columns
        // already sized (CSS Grid 2 §9).
        let subs: Vec<[bool; 2]> = cells.iter().map(|c| [is_subgrid(c.item, 0), is_subgrid(c.item, 1)]).collect();
        for (c, sub) in cells.iter().zip(&subs) {
            if !sub[0] && !sub[1] {
                continue;
            }
            let mut axes = sub_axes(c, &placed_lines, [col_gap, row_gap]);
            if let Some(ax) = &mut axes[0] {
                let (left, right) = subgrid_edges(&c.item.style, 0, cw);
                let origin = xs[c.col] + left;
                let range = c.col..c.col + c.col_span;
                ax.tracks = Some((col_sizes[range.clone()].to_vec(), range.map(|i| xs[i] - origin).collect()));
                ax.end = extent(&col_sizes, &xs, c.col, c.col_span) - left - right;
                ax.edges = (left, right);
            }
            self.subgrids.insert(subgrid_key(c.item), axes);
        }

        // Lay the items out in their columns at the top; rows move them down.
        struct Placed {
            r: BlockResult,
            start: Mark,
            end: Mark,
            mt: f32,
            mb: f32,
        }
        // Lay the items out in their columns, at forced heights if given.
        let begin = self.mark();
        let rtl = s.direction.is_rtl();
        let trim_bs = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_START) != 0;
        let trim_be = (s.margin_trim & slop_style::MARGIN_TRIM_BLOCK_END) != 0;
        let total_rows = rows.len();
        let place = |this: &mut Self, forced: Option<&[(Option<f32>, Option<f32>)]>| -> Vec<Placed> {
            let mut placed: Vec<Placed> = Vec::with_capacity(cells.len());
            for (idx, (c, sub)) in cells.iter().zip(&subs).enumerate() {
            let (forced_height, forced_ch) = forced.map_or((None, None), |f| f[idx]);
            let st = &c.item.style;
            let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
            let (ml, mr) = (margin(&st.margin[3], area_w), margin(&st.margin[1], area_w));
            let mt = if trim_bs && c.row == 0 { 0.0 } else { margin(&st.margin[0], area_w) };
            let mb = if trim_be && c.row + c.row_span >= total_rows { 0.0 } else { margin(&st.margin[2], area_w) };
            let (justify, j_safe, j_normal) = resolve_grid_justify(st);
            let auto_margin = st.margin[1].is_auto() || st.margin[3].is_auto();
            let is_rep = matches!(&c.item.content, Content::Inline(items) if matches!(items.as_slice(), [crate::boxes::Item::Replaced(_)]));
            // A subgrid always fills the tracks it shares (CSS Grid 2 §9.3).
            // Explicit `justify-self: stretch` stretches even items with an aspect ratio
            // (only `normal` behaves as `start` for them, CSS Grid 1 §6.6).
            let can_stretch_w = sub[0]
                || st.width_intrinsic == 5
                || (justify == Align::Stretch
                    && !auto_margin
                    && st.width.is_auto()
                    && !st.width_fit
                    && st.width_intrinsic == 0
                    && !(j_normal && (is_rep || crate::block::ratio_width(st, area_w).is_some())));
            let (width, dx) = if can_stretch_w {
                let hb = st.padding[1].resolve(area_w) + st.padding[3].resolve(area_w) + st.border_width[1] + st.border_width[3];
                let raw_w = (area_w - ml - mr).max(0.0);
                let w = if sub[0] {
                    raw_w
                } else {
                    (crate::block::clamp_width(st, (raw_w - hb).max(0.0), hb, area_w) + hb).max(0.0)
                };
                let free = area_w - w - ml - mr;
                let dx = if rtl { free } else { 0.0 };
                (w, dx)
            } else {
                let w = this.fit_width(c.item, area_w);
                let free = area_w - w - ml - mr;
                let dx = match (st.margin[3].is_auto(), st.margin[1].is_auto()) {
                    (true, true) => free.max(0.0) / 2.0,
                    (true, false) => free.max(0.0),
                    (false, true) => 0.0,
                    (false, false) => {
                        let j_frac = match justify {
                            Align::End | Align::LastBaseline => 1.0,
                            Align::Center => 0.5,
                            _ => 0.0,
                        };
                        let fx = if rtl { 1.0 - j_frac } else { j_frac };
                        let mut d = free * fx;
                        if j_safe {
                            if rtl {
                                if d < free { d = free; }
                                if d > 0.0 && free < 0.0 { d = free; }
                            } else if d < 0.0 {
                                d = 0.0;
                            }
                        }
                        d
                    }
                };
                (w, dx)
            };
            let start = this.mark();
            // Columns run from the right in a right-to-left grid.
            let area_x = if rtl { cw - xs[c.col] - area_w } else { xs[c.col] };
            let r = this.layout_block(c.item, Place { x: cx + area_x + dx, y: cy + mt, cw: area_w, ch: forced_ch, forced_width: Some(width), forced_height, bfc: true, item: true, ..Place::default() });
            placed.push(Placed { r, start, end: this.mark(), mt, mb });
            }
            placed
        };
        // auto-fit rows that no item is in collapse, as columns do.
        let collapsed_rows: Vec<bool> = if fit_rows.is_empty() {
            Vec::new()
        } else {
            (0..rows.len()).map(|i| fit_rows.contains(&i) && !cells.iter().any(|c| c.row <= i && i < c.row + c.row_span)).collect()
        };
        let clamp_grid_h = |st: &ComputedStyle, raw_h: f32, area_w: f32, area_h: f32| -> f32 {
            let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
            let stretch_h = (area_h - margin(&st.margin[0], area_w) - margin(&st.margin[2], area_w)).max(vb);
            let mut h = raw_h.max(vb);
            if st.max_height_intrinsic == 5 {
                h = h.min(stretch_h);
            } else if let Size::Len(mh) = &st.max_height {
                let m = mh.resolve(area_h);
                let cap = if st.border_box { m.max(vb) } else { m + vb };
                h = h.min(cap);
            }
            if st.min_height_intrinsic == 5 {
                h = h.max(stretch_h);
            } else if !st.min_height_auto {
                let m = st.min_height.resolve(area_h);
                let floor = if st.border_box { m.max(vb) } else { m + vb };
                h = h.max(floor);
            }
            h
        };
        // When the grid has a definite height, no row subgrids, no baseline
        // alignment, and its row tracks are either all non-intrinsic (fixed/fr)
        // or a single stretched `auto` row whose items all have bounded
        // content-independent row minimums (`<= avail_h`), the final row sizes
        // are known upfront — lay items out directly at their final heights in
        // a single pass without Pass-1 + rewind + Pass-2.
        let subgrid_pass0 = subs.iter().any(|sub| sub[1]);
        let has_any_baseline = cells.iter().any(|c| {
            let st = &c.item.style;
            matches!(resolve_grid_align(st).0, Align::Baseline | Align::LastBaseline)
                && !st.margin[0].is_auto()
                && !st.margin[2].is_auto()
        });
        let pre_sized_rows: Option<Vec<f32>> = if let Some(ah) = avail_h
            && sub_rows.is_none()
            && !subgrid_pass0
            && !has_any_baseline
            && !rows.is_empty()
        {
            if tracks_need_no_contributions(&rows)
                && cells.iter().all(|c| {
                    let spanned = c.row..c.row + c.row_span;
                    let fixed_r = spanned.clone().all(|k| rows.get(k).is_some_and(|t| matches!(t.min, TrackSize::Len(_))))
                        || spanned.clone().all(|k| rows.get(k).is_some_and(|t| matches!(t.max, TrackSize::Len(_))));
                    fixed_r || !c.item.style.min_height_auto || c.item.style.overflow_sc_y
                })
            {
                Some(size_tracks(&rows, Some(ah), row_gap, &[], &collapsed_rows, s.align_content == ContentAlign::Stretch))
            } else if rows.len() == 1
                && rows[0] == Track::AUTO
                && s.align_content == ContentAlign::Stretch
                && !collapsed_rows.first().copied().unwrap_or(false)
                && cells.iter().all(|c| {
                    let st = &c.item.style;
                    let auto_pref_h = (st.height.is_auto() && !st.height_fit) || matches!(&st.height, Size::Len(l) if l.has_percentage());
                    if matches!(c.item.kind, Kind::Table { .. })
                        || st.orthogonal != 0
                        || st.min_height_intrinsic != 0
                        || !auto_pref_h
                        || (st.min_height_auto && !st.overflow_sc_y)
                    {
                        return false;
                    }
                    let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
                    let mt = if trim_bs && c.row == 0 { 0.0 } else { margin(&st.margin[0], area_w) };
                    let mb = if trim_be && c.row + c.row_span >= total_rows { 0.0 } else { margin(&st.margin[2], area_w) };
                    let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
                    let mh = if !st.min_height_auto { st.min_height.resolve(0.0) } else { 0.0 };
                    let at_min = mt + mb + if st.border_box { mh.max(vb) } else { mh + vb };
                    at_min <= ah + 1e-4
                })
            {
                Some(vec![ah.max(0.0)])
            } else {
                None
            }
        } else {
            None
        };
        let pre_ys = pre_sized_rows
            .as_ref()
            .map(|rs| offsets(rs, row_gap, &collapsed_rows, avail_h, content_justify(s.align_content), s.align_content_safe));
        let pre_forced: Option<Vec<(Option<f32>, Option<f32>)>> = match (&pre_sized_rows, &pre_ys) {
            (Some(rs), Some(pys)) => Some(
                cells
                    .iter()
                    .map(|c| {
                        let st = &c.item.style;
                        let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
                        let area_h = extent(rs, pys, c.row, c.row_span);
                        let mt = if trim_bs && c.row == 0 { 0.0 } else { margin(&st.margin[0], area_w) };
                        let mb = if trim_be && c.row + c.row_span >= total_rows { 0.0 } else { margin(&st.margin[2], area_w) };
                        let (align, _, a_normal) = resolve_grid_align(st);
                        let is_rep = matches!(&c.item.content, Content::Inline(items) if matches!(items.as_slice(), [crate::boxes::Item::Replaced(_)]));
                        let has_ratio = st.aspect_ratio.is_some() || is_rep;
                        let stretched = st.height_intrinsic == 5
                            || (align == Align::Stretch
                                && st.height.is_auto()
                                && !(a_normal && has_ratio)
                                && !st.margin[0].is_auto()
                                && !st.margin[2].is_auto());
                        if let Size::Len(l) = &st.height {
                            if l.has_percentage() {
                                let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
                                let raw_h = l.resolve(area_h);
                                let raw_h = if st.border_box { raw_h.max(vb) } else { raw_h + vb };
                                return (Some(clamp_grid_h(st, raw_h, area_w, area_h)), Some(area_h));
                            }
                        }
                        if stretched {
                            let h = clamp_grid_h(st, area_h - mt - mb, area_w, area_h);
                            (Some(h), Some(area_h))
                        } else {
                            (None, Some(area_h))
                        }
                    })
                    .collect(),
            ),
            _ => None,
        };
        if subgrid_pass0 {
            self.measuring += 1;
        }
        let mut placed = place(self, pre_forced.as_deref());
        if subgrid_pass0 {
            self.measuring -= 1;
        }

        // Baseline alignment (CSS Grid 1 §10.6 / CSS Box Alignment 3 §9.3):
        // items aligned to `first baseline` share the baseline of their first
        // spanned row; items aligned to `last baseline` share the last baseline
        // of their last spanned row. Both contribute their shims to intrinsic
        // row sizing so each row holds `max_ascent + max_descent`.
        let clamp_sc = |c: &Cell, p: &Placed, b: f32| {
            if c.item.style.overflow_sc_y {
                b.clamp(p.mt, p.mt + p.r.height)
            } else {
                b
            }
        };
        let baseline_of = |c: &Cell, p: &Placed| {
            let synth = p.mt + p.r.height;
            if c.item.style.orthogonal != 0 {
                synth
            } else {
                p.r.first_baseline.map_or(synth, |b| clamp_sc(c, p, b - cy))
            }
        };
        let last_base_of = |c: &Cell, p: &Placed| {
            let synth = p.mt + p.r.height;
            if c.item.style.orthogonal != 0 {
                synth
            } else {
                p.r.last_baseline.or(p.r.first_baseline).map_or(synth, |b| clamp_sc(c, p, b - cy))
            }
        };
        let is_first_baseline = |c: &Cell| {
            let st = &c.item.style;
            resolve_grid_align(st).0 == Align::Baseline && !st.margin[0].is_auto() && !st.margin[2].is_auto()
        };
        let is_last_baseline = |c: &Cell| {
            let st = &c.item.style;
            resolve_grid_align(st).0 == Align::LastBaseline && !st.margin[0].is_auto() && !st.margin[2].is_auto()
        };
        let mut ascents: HashMap<usize, f32> = HashMap::new();
        let mut last_descents: HashMap<usize, f32> = HashMap::new();
        if let Some(ax) = sub_rows.as_ref().filter(|ax| ax.tracks.is_some()) {
            for (&r, &a) in &ax.ascents {
                ascents.insert(r, a);
            }
            for (&r, &d) in &ax.last_descents {
                last_descents.insert(r, d);
            }
        }
        for ((c, p), sub) in cells.iter().zip(&placed).zip(&subs) {
            if sub[1] {
                if let Some((sub_asc, sub_desc)) = SUBGRID_BASELINES.with(|m| m.borrow_mut().remove(&subgrid_key(c.item))) {
                    let (top, bottom) = subgrid_edges(&c.item.style, 1, cw);
                    for (r, a) in sub_asc {
                        let pr = c.row + r;
                        let adj = a + if r == 0 { top } else { 0.0 };
                        let entry = ascents.entry(pr).or_insert(0.0);
                        *entry = entry.max(adj);
                    }
                    for (r, d) in sub_desc {
                        let pr = c.row + r;
                        let adj = d + if r + 1 >= c.row_span { bottom } else { 0.0 };
                        let entry = last_descents.entry(pr).or_insert(0.0);
                        *entry = entry.max(adj);
                    }
                }
            }
            if is_first_baseline(c) {
                let a = ascents.entry(c.row).or_insert(0.0);
                *a = a.max(baseline_of(c, p));
            } else if is_last_baseline(c) {
                let last_row = c.row + c.row_span.saturating_sub(1);
                let outer = p.mt + p.r.height + p.mb;
                let desc = (outer - last_base_of(c, p)).max(0.0);
                let d = last_descents.entry(last_row).or_insert(0.0);
                *d = d.max(desc);
            }
        }
        if sub_rows.as_ref().is_some_and(|ax| ax.tracks.is_none()) {
            SUBGRID_BASELINES.with(|m| {
                m.borrow_mut().insert(key, (ascents.clone(), last_descents.clone()));
            });
        }
        let first_shift = |c: &Cell, p: &Placed| {
            if is_first_baseline(c) {
                ascents.get(&c.row).map_or(0.0, |a| (a - baseline_of(c, p)).max(0.0))
            } else {
                0.0
            }
        };
        let sizing_shift = |c: &Cell, p: &Placed| {
            if is_first_baseline(c) {
                first_shift(c, p)
            } else if is_last_baseline(c) {
                let last_row = c.row + c.row_span.saturating_sub(1);
                let outer = p.mt + p.r.height + p.mb;
                let desc = (outer - last_base_of(c, p)).max(0.0);
                last_descents.get(&last_row).map_or(0.0, |d| (d - desc).max(0.0))
            } else {
                0.0
            }
        };

        // Row sizes come from the heights the items turned out to have (unless
        // already known upfront via `pre_sized_rows`).
        let mut eff_row_gap = row_gap;
        let mut intrinsic_total_h: Option<f32> = None;
        let (row_sizes, ys) = if let (Some(rs), Some(pys)) = (pre_sized_rows, pre_ys) {
            (rs, pys)
        } else {
        let mut heights: Vec<Contribution> = Vec::with_capacity(cells.len());
        for ((c, p), sub) in cells.iter().zip(&placed).zip(&subs) {
            // A subgrid's items size the parent's rows (CSS Grid 2 §9.4).
            if sub[1] {
                if let Some(inner) = self.subgrid_heights.remove(&subgrid_key(c.item)) {
                    let st = &c.item.style;
                    let (top, bottom) = subgrid_edges(st, 1, cw);
                    let own = if st.row_gap_normal { row_gap } else { st.row_gap.resolve(avail_h.unwrap_or(0.0)) };
                    let d = (own - row_gap) / 2.0;
                    for k in inner {
                        let edge = if k.start == 0 { top } else { d } + if k.start + k.span >= c.row_span { bottom } else { d };
                        heights.push(Contribution {
                            start: c.row + k.start,
                            span: k.span,
                            min: (k.min + edge).max(0.0),
                            max: (k.max + edge).max(0.0),
                            minimum: (k.minimum + edge).max(0.0),
                            floor: (k.floor + edge).max(0.0),
                            ..k
                        });
                    }
                    heights.extend(edge_contributions(c.row, c.row_span, (top, bottom), d));
                    continue;
                }
            }
            let h = p.mt + p.r.height + p.mb + sizing_shift(c, p);
            let mut k = Contribution::new(c.row, c.row_span, h, h);
            let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
            row_minimum(&mut k, c.item, p.mt + p.mb, area_w);
            heights.push(k);
        }
        match &sub_rows {
            Some(ax) if ax.tracks.is_some() => shared_tracks(ax, eff_row_gap),
            _ => {
                if sub_rows.is_some() {
                    // The parent sizes the rows: it takes what the items ask.
                    self.subgrid_heights.insert(key, heights.clone());
                }
                let mut row_sizes = size_tracks(&rows, avail_h, eff_row_gap, &heights, &collapsed_rows, s.align_content == ContentAlign::Stretch);
                let mut ys_avail = avail_h;
                // Indefinite height: compute the grid's intrinsic height from
                // Pass 1, clamp by min/max-height, and re-run row sizing
                // against that definite height when rows have percentages,
                // flexible tracks, or min/max clamping (CSS Grid 1 §7.2.1, §11.7).
                if avail_h.is_none() && sub_rows.is_none() {
                    let live = (0..rows.len()).filter(|&i| !collapsed_rows.get(i).copied().unwrap_or(false)).count();
                    let raw_h = row_sizes.iter().sum::<f32>() + eff_row_gap * live.saturating_sub(1) as f32;
                    intrinsic_total_h = Some(raw_h);
                    let clamped_h = max_h.map_or(raw_h, |m| raw_h.min(m)).max(min_h);
                    let has_flex = rows.iter().any(|t| matches!(t.max, TrackSize::Fr(_)));
                    if has_percentage(&rows) || has_flex || (clamped_h - raw_h).abs() > 0.01 {
                        if s.row_gap.has_percentage() {
                            eff_row_gap = s.row_gap.resolve(clamped_h);
                        }
                        row_sizes = size_tracks(&rows, Some(clamped_h), eff_row_gap, &heights, &collapsed_rows, s.align_content == ContentAlign::Stretch);
                        ys_avail = Some(clamped_h);
                    }
                }
                let ys = offsets(&row_sizes, eff_row_gap, &collapsed_rows, ys_avail, content_justify(s.align_content), s.align_content_safe);
                (row_sizes, ys)
            }
        }
        };
        // Row subgrids get the rows they share, and are laid out again in them.
        for (c, sub) in cells.iter().zip(&subs) {
            if sub[1] {
                let k = subgrid_key(c.item);
                let (top, bottom) = subgrid_edges(&c.item.style, 1, cw);
                let origin = ys[c.row] + top;
                let range = c.row..c.row + c.row_span;
                if let Some(Some(ax)) = self.subgrids.get_mut(&k).map(|a| &mut a[1]) {
                    ax.tracks = Some((row_sizes[range.clone()].to_vec(), range.map(|i| ys[i] - origin).collect()));
                    ax.end = extent(&row_sizes, &ys, c.row, c.row_span) - top - bottom;
                    ax.edges = (top, bottom);
                    ax.ascents.clear();
                    ax.last_descents.clear();
                    for r in 0..c.row_span {
                        if let Some(&a) = ascents.get(&(c.row + r)) {
                            ax.ascents.insert(r, (a - if r == 0 { top } else { 0.0 }).max(0.0));
                        }
                        if let Some(&d) = last_descents.get(&(c.row + r)) {
                            ax.last_descents.insert(r, (d - if r + 1 >= c.row_span { bottom } else { 0.0 }).max(0.0));
                        }
                    }
                }
            }
        }

        // A stretched item's height counts as definite (CSS Grid 1, 11.8):
        // when its children size against it (`height: 100%`), lay the items
        // out again at their stretched heights (already done in pass 1 when
        // `pre_forced` was used).
        if pre_forced.is_none() {
        let forced: Vec<(Option<f32>, Option<f32>)> = cells
            .iter()
            .zip(&placed)
            .zip(&subs)
            .map(|((c, p), sub)| {
                let st = &c.item.style;
                let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
                let area_h = extent(&row_sizes, &ys, c.row, c.row_span);
                if sub[1] {
                    return (Some((area_h - p.mt - p.mb).max(0.0)), Some(area_h));
                }
                let (align, _, a_normal) = resolve_grid_align(st);
                let is_rep = matches!(&c.item.content, Content::Inline(items) if matches!(items.as_slice(), [crate::boxes::Item::Replaced(_)]));
                let has_ratio = st.aspect_ratio.is_some() || is_rep;
                let stretched = st.height_intrinsic == 5
                    || (align == Align::Stretch
                        && st.height.is_auto()
                        && !(a_normal && has_ratio)
                        && !st.margin[0].is_auto()
                        && !st.margin[2].is_auto());
                let has_pct_child = matches!(&c.item.content, Content::Blocks(children) if children.iter().any(|k| {
                    matches!(&k.style.height, Size::Len(l) if l.has_percentage())
                        || matches!(&k.style.max_height, Size::Len(l) if l.has_percentage())
                        || k.style.min_height.has_percentage()
                        || (k.style.position == slop_style::Position::Relative
                            && (matches!(&k.style.top, Size::Len(l) if l.has_percentage())
                                || matches!(&k.style.bottom, Size::Len(l) if l.has_percentage())))
                }));
                let has_pct_own_constraint = matches!(&st.max_height, Size::Len(l) if l.has_percentage())
                    || st.min_height.has_percentage()
                    || st.height_intrinsic == 5
                    || st.min_height_intrinsic == 5
                    || st.max_height_intrinsic == 5
                    || matches!(&c.item.content, Content::Inline(items) if items.iter().any(|i| matches!(i, crate::boxes::Item::Replaced(r) if
                        matches!(&r.style.height, Size::Len(l) if l.has_percentage())
                            || matches!(&r.style.max_height, Size::Len(l) if l.has_percentage())
                            || r.style.min_height.has_percentage()
                            || r.style.height_intrinsic == 5
                            || r.style.min_height_intrinsic == 5
                            || r.style.max_height_intrinsic == 5
                    )));
                let h = clamp_grid_h(st, area_h - p.mt - p.mb, area_w, area_h);
                let is_stretch_invariant_flex = matches!(c.item.kind, Kind::Flex)
                    && h >= p.r.height - 0.5
                    && flex_column_stretch_invariant(c.item, p.r.height);
                let wants = c.item.node.is_some_and(|n| self.buttons.contains(&n))
                    // An orthogonal item stretched in its inline axis lays its lines out again
                    // (a subgrid keeps the tracks it was given).
                    || (st.orthogonal != 0 && !is_subgrid(c.item, 0) && !is_subgrid(c.item, 1))
                    || matches!(c.item.kind, Kind::Grid)
                    || (matches!(c.item.kind, Kind::Flex) && !is_stretch_invariant_flex)
                    || has_pct_child
                    || (st.aspect_ratio.is_some() && !a_normal)
                    // A replaced item stretched by `align-self: stretch`.
                    || matches!(&c.item.content, Content::Inline(items) if items.iter().any(|i| matches!(i, crate::boxes::Item::Replaced(r) if r.stretch)));
                // A percentage height is of the grid area (CSS Grid 1 §6.2).
                if let Size::Len(l) = &st.height {
                    if l.has_percentage() {
                        let vb = st.padding[0].resolve(area_w) + st.padding[2].resolve(area_w) + st.border_width[0] + st.border_width[2];
                        let raw_h = l.resolve(area_h);
                        let raw_h = if st.border_box { raw_h.max(vb) } else { raw_h + vb };
                        let h = clamp_grid_h(st, raw_h, area_w, area_h);
                        if (h - p.r.height).abs() > 0.5 || has_pct_child || has_pct_own_constraint {
                            return (Some(h), Some(area_h));
                        }
                        return (None, None);
                    }
                }
                if has_pct_own_constraint {
                    let fh = if stretched { Some(clamp_grid_h(st, area_h - p.mt - p.mb, area_w, area_h)) } else { None };
                    return (fh, Some(area_h));
                }
                // Over fixed rows the automatic minimum height is zero
                // (CSS Grid 1, 6.6): a stretched item is the area's height
                // even when its content is taller.
                // So it is over rows that all have a fixed maximum: there the
                // content-based minimum is clamped to the area.
                let spanned = c.row..c.row + c.row_span;
                let fixed_rows = spanned.clone().all(|k| rows.get(k).is_some_and(|t| matches!(t.min, TrackSize::Len(_))))
                    || spanned.clone().all(|k| rows.get(k).is_some_and(|t| matches!(t.max, TrackSize::Len(_))));
                if stretched && (fixed_rows || !st.min_height_auto || st.overflow_sc_y) && h >= 0.0 && h < p.r.height - 0.5 {
                    return (Some(h), Some(area_h));
                }
                let grid_needs_h = matches!(c.item.kind, Kind::Grid)
                    && !sub[1]
                    && (has_percentage(&st.grid_template_rows.tracks) || st.grid_template_rows.auto_repeat.is_some());
                if stretched && wants && ((h - p.r.height).abs() > 0.5 || (h > 0.0 && (has_pct_child || grid_needs_h))) {
                    (Some(h), Some(area_h))
                } else {
                    (None, None)
                }
            })
            .collect();
        if forced.iter().any(|(fh, ch)| fh.is_some() || ch.is_some()) {
            self.rewind(begin);
            placed = place(self, Some(&forced));
        }
        }

        // Defer direct absolutely positioned children AFTER any pass-2 rewind so
        // `self.rewind(begin)` never discards them.
        let pad = |i: usize| s.padding[i].resolve(cw);
        let total_h = intrinsic_total_h.unwrap_or_else(|| if row_sizes.is_empty() { 0.0 } else { (ys[row_sizes.len()] - ys[0] - eff_row_gap).max(0.0) });
        let rows_end = avail_h.unwrap_or_else(|| max_h.map_or(total_h, |m| total_h.min(m)).max(min_h));
        let named_areas = areas(&s.grid_template_areas);
        let col_lines = Lines {
            names: col_names_list.clone(),
            areas: named_areas.iter().map(|(&k, a)| (k, (a.2, a.3))).collect(),
            explicit: explicit_cols + 1,
        };
        let row_lines = Lines {
            names: row_names_list.clone(),
            areas: named_areas.iter().map(|(&k, a)| (k, (a.0, a.1))).collect(),
            explicit: explicit_rows + 1,
        };
        for (item, order, contains) in absolute.drain(..) {
            let (fx, fy, safe_fx, safe_fy) = grid_abspos_align(&item.style);
            if !contains {
                let rect = [cx, cy, cw, rows_end];
                self.defer_in_aligned(item, cx, cy, None, order, Some((rect, fx, fy, safe_fx, safe_fy)));
                continue;
            }
            let st = &item.style;
            let auto = |l: &[slop_style::grid::GridLine; 2]| l.iter().all(|g| matches!(g, slop_style::grid::GridLine::Auto));
            if auto(&st.grid_column) && auto(&st.grid_row) {
                let rect = [cx - pad(3), cy - pad(0), cw + pad(1) + pad(3), rows_end + pad(0) + pad(2)];
                self.defer_in_aligned(item, rect[0], rect[1], None, order, Some((rect, fx, fy, safe_fx, safe_fy)));
                continue;
            }
            let (col_before, col_after) = if rtl { (pad(1), cw + pad(3)) } else { (pad(3), cw + pad(1)) };
            let (cx0, cx1) = resolve_abs_axis_lines(&st.grid_column, &col_sizes, &xs, col_off, explicit_cols, &col_lines);
            let x = cx0.unwrap_or(-col_before);
            let w = (cx1.unwrap_or(col_after) - x).max(0.0);
            let (ry0, ry1) = resolve_abs_axis_lines(&st.grid_row, &row_sizes, &ys, row_off, explicit_rows, &row_lines);
            let y = ry0.unwrap_or(-pad(0));
            let h = (ry1.unwrap_or(rows_end + pad(2)) - y).max(0.0);
            let x = if rtl { cw - x - w } else { x };
            let rect = [cx + x, cy + y, w, h];
            self.defer_in_aligned(item, rect[0], rect[1], Some(rect), order, Some((rect, fx, fy, safe_fx, safe_fy)));
        }

        let shifts: Vec<f32> = cells.iter().zip(&placed).map(|(c, p)| first_shift(c, p)).collect();
        let mut first_baseline = None;
        let mut last_baseline = None;
        let mut baselines: Vec<(f32, f32, bool, bool)> = Vec::with_capacity(cells.len());
        for ((c, p), baseline_shift) in cells.iter().zip(&mut placed).zip(shifts) {
            let st = &c.item.style;
            let area_w = extent(&col_sizes, &xs, c.col, c.col_span);
            let area_h = extent(&row_sizes, &ys, c.row, c.row_span);
            let outer = p.mt + p.r.height + p.mb;
            let (align, a_safe, a_normal) = resolve_grid_align(st);
            let auto_v = st.margin[0].is_auto() || st.margin[2].is_auto();
            let is_rep = matches!(&c.item.content, Content::Inline(items) if matches!(items.as_slice(), [crate::boxes::Item::Replaced(_)]));
            let has_ratio = st.aspect_ratio.is_some() || is_rep;
            let dy = match (st.margin[0].is_auto(), st.margin[2].is_auto()) {
                (true, true) => (area_h - outer).max(0.0) / 2.0,
                (true, false) => (area_h - outer).max(0.0),
                (false, true) => 0.0,
                (false, false) => match align {
                    Align::Center => (area_h - outer) / 2.0,
                    Align::End => area_h - outer,
                    // An item with an aspect ratio keeps it under `normal`;
                    // explicit `stretch` stretches it (CSS Grid 6.6).
                    Align::Stretch => {
                        if st.height.is_auto() && !(a_normal && has_ratio) {
                            let h = clamp_grid_h(st, area_h - p.mt - p.mb, area_w, area_h);
                            if h > p.r.height + 0.01 {
                                self.set_height(&mut p.r, h);
                            }
                        }
                        0.0
                    }
                    Align::Baseline => baseline_shift,
                    Align::LastBaseline => {
                        let last_row = c.row + c.row_span.saturating_sub(1);
                        if let Some(&ld) = last_descents.get(&last_row) {
                            (area_h - ld) - last_base_of(c, p)
                        } else {
                            area_h - outer
                        }
                    }
                    Align::Start | Align::Left | Align::Right | Align::SelfStart | Align::SelfEnd => 0.0,
                },
            };
            let dy = ys[c.row.min(ys.len() - 1)] + if auto_v || a_safe || align == Align::Baseline { dy.max(0.0) } else { dy };
            self.translate(p.start, p.end, 0.0, dy);
            if self.multicol_collecting && self.measuring == 0 {
                let item_top = cy + p.mt + dy;
                let item_bot = item_top + p.r.height;
                let eff_bb = crate::block::effective_break_before(c.item);
                let eff_ba = crate::block::effective_break_after(c.item);
                if crate::block::is_forced_col_break(eff_bb) && c.row > 0 {
                    self.multicol_forced_breaks.push(cy + ys[c.row.min(ys.len() - 1)]);
                }
                if crate::block::is_avoid_col_break(c.item.style.break_inside) {
                    self.multicol_avoid.push((item_top, item_bot));
                }
                if crate::block::is_monolithic_block(c.item) {
                    self.multicol_monolithic.push((item_top, item_bot));
                }
                if crate::block::is_forced_col_break(eff_ba) {
                    self.multicol_forced_breaks.push(item_bot);
                }
            }
            // A baseline synthesized from the border box: its bottom edge.
            let synth = cy + p.mt + dy + p.r.height;
            let first = p.r.first_baseline.map(|b| b + dy);
            let last = p.r.last_baseline.or(p.r.first_baseline).map(|b| b + dy);
            let orthogonal = st.orthogonal != 0;
            baselines.push((first.filter(|_| !orthogonal).unwrap_or(synth), last.filter(|_| !orthogonal).unwrap_or(synth), align == Align::Baseline && !auto_v, align == Align::LastBaseline && !auto_v));
        }
        // The grid container's baselines (CSS Grid 1 §10.8): those of the
        // items in its first (last) row that take part in baseline
        // alignment, else of the first (last) item there in grid order, its
        // baseline synthesized if it has none.
        if !cells.is_empty() {
            let order = |rev: bool| {
                let mut v: Vec<usize> = (0..cells.len()).collect();
                v.sort_by_key(|&i| (cells[i].row, cells[i].col));
                if rev {
                    v.sort_by_key(|&i| (std::cmp::Reverse(cells[i].row + cells[i].row_span), std::cmp::Reverse(cells[i].col)));
                }
                v
            };
            let first_row = cells.iter().map(|c| c.row).min().unwrap_or(0);
            let in_first: Vec<usize> = order(false).into_iter().filter(|&i| cells[i].row == first_row).collect();
            first_baseline = in_first
                .iter()
                .find(|&&i| baselines[i].2)
                .or_else(|| in_first.iter().find(|&&i| baselines[i].3))
                .or(in_first.first())
                .map(|&i| baselines[i].0);
            let last_row = cells.iter().map(|c| c.row + c.row_span).max().unwrap_or(1) - 1;
            let in_last: Vec<usize> = order(true).into_iter().filter(|&i| cells[i].row + cells[i].row_span - 1 == last_row).collect();
            last_baseline = in_last
                .iter()
                .find(|&&i| baselines[i].3)
                .or_else(|| in_last.iter().find(|&&i| baselines[i].2))
                .or(in_last.first())
                .map(|&i| baselines[i].1);
        }
        let total = intrinsic_total_h.unwrap_or_else(|| if row_sizes.is_empty() { 0.0 } else { ys[row_sizes.len()] - ys[0] - eff_row_gap });
        if self.measuring == 0 {
            if s.gaps.is_some() || !matches!(s.column_rule_style, "none" | "hidden") {
                // Build dense lists of live (non-collapsed) tracks, in logical order
                // (left-to-right in LTR, right-to-left in RTL; top-to-bottom for rows).
                let mut col_map: Vec<Option<usize>> = vec![None; col_sizes.len()];
                let mut live_cols: Vec<usize> = Vec::with_capacity(col_sizes.len());
                for i in 0..col_sizes.len() {
                    if !collapsed_cols.get(i).copied().unwrap_or(false) {
                        live_cols.push(i);
                    }
                }
                let mut col_tracks: Vec<(f32, f32)> = Vec::with_capacity(live_cols.len());
                for (dense, &orig) in live_cols.iter().enumerate() {
                    col_map[orig] = Some(dense);
                    let (x0, x1) = if rtl {
                        (cx + cw - xs[orig] - col_sizes[orig], cx + cw - xs[orig])
                    } else {
                        (cx + xs[orig], cx + xs[orig] + col_sizes[orig])
                    };
                    col_tracks.push((x0, x1));
                }

                let mut row_map: Vec<Option<usize>> = vec![None; row_sizes.len()];
                let mut row_tracks: Vec<(f32, f32)> = Vec::with_capacity(row_sizes.len());
                for i in 0..row_sizes.len() {
                    if !collapsed_rows.get(i).copied().unwrap_or(false) {
                        row_map[i] = Some(row_tracks.len());
                        row_tracks.push((cy + ys[i], cy + ys[i] + row_sizes[i]));
                    }
                }

                let mut spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(cells.len());
                for c in &cells {
                    let c_dense: Vec<usize> = (c.col..(c.col + c.col_span).min(col_map.len()))
                        .filter_map(|i| col_map[i])
                        .collect();
                    let r_dense: Vec<usize> = (c.row..(c.row + c.row_span).min(row_map.len()))
                        .filter_map(|i| row_map[i])
                        .collect();
                    if let (Some(&c0), Some(&c1), Some(&r0), Some(&r1)) =
                        (c_dense.iter().min(), c_dense.iter().max(), r_dense.iter().min(), r_dense.iter().max())
                    {
                        spans.push((c0, c1 + 1, r0, r1 + 1));
                    }
                }

                let rules = crate::gaps::grid_gap_rules(s, &col_tracks, &row_tracks, &spans);
                if !rules.is_empty() {
                    self.splice_items(grid_mark, rules);
                }
            }
            self.grid_areas.reserve(cells.len());
            for c in &cells {
                if let Some(n) = c.item.node {
                    self.grid_areas.insert(n, (extent(&col_sizes, &xs, c.col, c.col_span), extent(&row_sizes, &ys, c.row, c.row_span)));
                }
            }
            // Each line's names, for the resolved track list: only explicit
            // lines have them, counted from the first implicit track.
            let line_names = |names: &[(String, usize)], off: usize, count: usize| {
                let mut out = vec![String::new(); count + 1];
                for (n, i) in names {
                    if let Some(line) = out.get_mut(i + off) {
                        if !line.is_empty() {
                            line.push(' ');
                        }
                        line.push_str(n);
                    }
                }
                out
            };
            // A subgrid lists only its own names, on the lines it spans.
            let own_names = |list: &TrackList, ax: &Option<SubAxis>, names: &[(String, usize)], off: usize, count: usize| match ax {
                Some(ax) => line_names(&subgrid_names(list, ax.count), 0, ax.count),
                None => line_names(names, off, count),
            };
            self.last_grid_tracks = Some(crate::GridTracks {
                sizes: [col_sizes.iter().map(|x| x.max(0.0)).collect(), row_sizes.iter().map(|x| x.max(0.0)).collect()],
                names: [own_names(&s.grid_template_columns, &sub_cols, &col_names_list, col_off, col_sizes.len()), own_names(&s.grid_template_rows, &sub_rows, &row_names_list, row_off, row_sizes.len())],
                subgrid: [sub_cols.is_some(), sub_rows.is_some()],
            });
            self.grid_lines = Some(GridLines {
                xs: xs.iter().map(|x| cx + x).collect(),
                ys: ys.iter().map(|y| cy + y).collect(),
                col_sizes,
                row_sizes,
                col_names: col_names_list,
                row_names: row_names_list,
                areas: std::sync::Arc::clone(&s.grid_template_areas),
                left: cx,
                right: cx + cw,
                rtl,
                offsets: [col_off, row_off],
                explicit: [explicit_cols, explicit_rows],
            });
        }
        (total.max(0.0), first_baseline, last_baseline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slop_style::Length;

    fn fr(f: f32) -> Track {
        Track { min: TrackSize::Auto, max: TrackSize::Fr(f) }
    }

    fn px(v: f32) -> Track {
        Track { min: TrackSize::Len(Length::px(v)), max: TrackSize::Len(Length::px(v)) }
    }

    #[test]
    fn fr_tracks_share_leftover() {
        let sizes = size_tracks(&[px(100.0), fr(1.0), fr(2.0)], Some(420.0), 10.0, &[], &[], true);
        assert_eq!(sizes, vec![100.0, 100.0, 200.0]);
        // A flexible track never goes below its content.
        let wide = [Contribution::new(1, 1, 250.0, 300.0)];
        let sizes = size_tracks(&[px(100.0), fr(1.0), fr(1.0)], Some(420.0), 10.0, &wide, &[], true);
        assert_eq!(sizes, vec![100.0, 250.0, 50.0]);
    }

    #[test]
    fn spanning_items_leave_fixed_tracks_alone() {
        let fixed = Track { min: TrackSize::Len(Length::px(0.0)), max: TrackSize::Len(Length::px(50.0)) };
        let wide = [Contribution::new(0, 3, 900.0, 900.0)];
        let sizes = size_tracks(&[fixed.clone(), fixed.clone(), fixed], Some(400.0), 0.0, &wide, &[], true);
        assert_eq!(sizes, vec![50.0, 50.0, 50.0]);
    }

    #[test]
    fn auto_tracks_fit_content_then_stretch() {
        let items = [Contribution::new(0, 1, 40.0, 80.0), Contribution::new(1, 1, 20.0, 50.0)];
        let sizes = size_tracks(&[Track::AUTO, Track::AUTO], Some(100.0), 0.0, &items, &[], true);
        assert!((sizes[0] + sizes[1] - 100.0).abs() < 0.01);
        assert!(sizes[0] >= 40.0 && sizes[1] >= 20.0);
        let sizes = size_tracks(&[Track::AUTO, Track::AUTO], None, 0.0, &items, &[], true);
        assert_eq!(sizes, vec![80.0, 50.0]);
    }

    #[test]
    fn spanning_item_shares_by_flex_factor() {
        // An item spanning `1fr 3fr` gives its size to them by factor
        // (CSS Grid 2 §11.5 step 4), even with no room to spare.
        let item = [Contribution::new(0, 2, 100.0, 100.0)];
        let sizes = size_tracks(&[fr(1.0), fr(3.0)], Some(50.0), 0.0, &item, &[], true);
        assert_eq!(sizes, vec![25.0, 75.0]);
    }

    #[test]
    fn automatic_minimum_clamped_by_fixed_maximum() {
        // minmax(auto, 40px): a tall item's automatic minimum is clamped to
        // the area, so the track stays at 40px (CSS Grid 1 §6.6).
        let track = Track { min: TrackSize::Auto, max: TrackSize::Len(Length::px(40.0)) };
        let mut item = Contribution::new(0, 1, 100.0, 100.0);
        item.auto_min = true;
        assert_eq!(size_tracks(&[track.clone()], None, 0.0, &[item], &[], true), vec![40.0]);
        // A specified minimum is not clamped.
        let item = Contribution::new(0, 1, 100.0, 100.0);
        assert_eq!(size_tracks(&[track], None, 0.0, &[item], &[], true), vec![100.0]);
    }

    #[test]
    fn fit_content_rows_stop_at_their_argument() {
        let track = Track { min: TrackSize::Auto, max: TrackSize::FitContent(Length::px(40.0)) };
        let mut item = Contribution::new(0, 2, 200.0, 200.0);
        item.minimum = 0.0;
        assert_eq!(size_tracks(&[track.clone(), track], Some(300.0), 0.0, &[item], &[], true), vec![40.0, 40.0]);
    }

    #[test]
    fn auto_placement_and_spans() {
        let auto = |span| Spec { major: None, major_span: 1, minor: None, minor_span: span };
        let fixed = Spec { major: Some(0), major_span: 1, minor: Some(1), minor_span: 1 };
        // Three columns: the fixed item takes (0, 1); a two-wide item cannot fit beside it.
        let p = place(&[fixed, auto(1), auto(2), auto(1)], 3, false);
        assert_eq!(p, vec![(0, 1), (0, 0), (1, 0), (1, 2)]);
        // Items locked to row 0 of a three-column grid: the fourth makes an
        // implicit column, and an auto-placed item then has four to use.
        let row0 = Spec { major: Some(0), major_span: 1, minor: None, minor_span: 1 };
        let p = place(&[row0, row0, row0, row0, auto(4)], 3, false);
        assert_eq!(p, vec![(0, 0), (0, 1), (0, 2), (0, 3), (1, 0)]);
    }

    #[test]
    fn dense_placement_fills_holes() {
        let auto = |span| Spec { major: None, major_span: 1, minor: None, minor_span: span };
        // Three columns: a one-wide item, then a three-wide one that must go
        // to row 2, then a small item.
        let items = [auto(1), auto(3), auto(1)];
        // Sparse: the cursor only moves forward, so the last item follows the wide one.
        assert_eq!(place(&items, 3, false), vec![(0, 0), (1, 0), (2, 0)]);
        // Dense: it goes back to the hole beside the first.
        assert_eq!(place(&items, 3, true), vec![(0, 0), (1, 0), (0, 1)]);
    }

    #[test]
    fn subgrid_tracks_and_names() {
        // Two parent tracks of 100px with a 10px gap; the subgrid has 5px
        // of edge on each side and a 30px gap of its own.
        let ax = SubAxis { count: 2, tracks: Some((vec![100.0, 100.0], vec![-5.0, 105.0])), end: 200.0, edges: (5.0, 5.0), gap: 10.0, ..SubAxis::default() };
        let (sizes, at) = shared_tracks(&ax, 30.0);
        assert_eq!(sizes, vec![85.0, 85.0]);
        assert_eq!(at, vec![0.0, 115.0, 230.0]);
        let list = TrackList { subgrid: true, subgrid_lines: 2, subgrid_fill: Some((1, vec![vec!["x".into()]])), names: vec![("a".into(), 0), ("z".into(), 1)], ..TrackList::default() };
        // Lines 0..=3: a, then x x, then z.
        let mut names = subgrid_names(&list, 3);
        names.sort_by_key(|n| n.1);
        assert_eq!(names, vec![("a".into(), 0), ("x".into(), 1), ("x".into(), 2), ("z".into(), 3)]);
    }

    #[test]
    fn line_resolution() {
        let plain = |explicit: usize| Lines { names: vec![], areas: HashMap::new(), explicit: explicit + 1 };
        assert_eq!(resolve(&[GridLine::Line(2), GridLine::Span(2)], &plain(4)), (Some(1), 2));
        assert_eq!(resolve(&[GridLine::Line(1), GridLine::Line(-1)], &plain(4)), (Some(0), 4));
        assert_eq!(resolve(&[GridLine::Auto, GridLine::Auto], &plain(4)), (None, 1));
        // Lines before the explicit grid give tracks before it.
        assert_eq!(resolve_signed(&[GridLine::Line(-5), GridLine::Auto], &plain(1)), (Some(-3), 1));
        assert_eq!(resolve_signed(&[GridLine::Line(-10), GridLine::Line(1)], &plain(3)), (Some(-6), 6));
        let area = Lines { names: vec![], areas: [("main", (1, 3))].into_iter().collect(), explicit: 5 };
        assert_eq!(resolve(&[GridLine::Named("main".into()), GridLine::Named("main".into())], &area), (Some(1), 2));
        // Named lines, and the implicit area that -start/-end lines make.
        let names = vec![("content-start".to_string(), 2), ("content-end".to_string(), 5), ("side".to_string(), 6)];
        let by_line = Lines { names, areas: HashMap::new(), explicit: 9 };
        assert_eq!(resolve(&[GridLine::Named("content".into()), GridLine::Named("content".into())], &by_line), (Some(2), 3));
        assert_eq!(resolve(&[GridLine::Named("side".into()), GridLine::Auto], &by_line), (Some(6), 1));
        // `col N` and `span col N` with repeated `[col]` lines at 0, 2, 4.
        let cols = Lines { names: vec![("col".into(), 0), ("col".into(), 2), ("col".into(), 4)], areas: HashMap::new(), explicit: 6 };
        assert_eq!(resolve(&[GridLine::NamedNth("col".into(), 2), GridLine::Auto], &cols), (Some(2), 1));
        assert_eq!(resolve(&[GridLine::NamedNth("col".into(), -1), GridLine::Auto], &cols), (Some(4), 1));
        assert_eq!(resolve(&[GridLine::Line(1), GridLine::SpanNamed("col".into(), 2)], &cols), (Some(0), 4));
        assert_eq!(resolve(&[GridLine::SpanNamed("col".into(), 1), GridLine::Line(5)], &cols), (Some(2), 2));
        // Past the explicit grid every implicit line has every name.
        assert_eq!(resolve(&[GridLine::NamedNth("col".into(), 4), GridLine::Auto], &cols), (Some(6), 1));
    }
}

/// Resolve an abspos item's start/end grid lines along one axis (CSS Grid 1 §9.1):
/// first resolve lines (including unknown named lines and spans) and swap if
/// `start > end`, then clamp out-of-bounds lines to `None` (the padding edge).
fn resolve_abs_axis_lines(
    lines: &[slop_style::grid::GridLine; 2],
    sizes: &[f32],
    at: &[f32],
    off: usize,
    explicit: usize,
    ln: &Lines,
) -> (Option<f32>, Option<f32>) {
    use slop_style::grid::GridLine as L;
    let n = at.len().saturating_sub(1) as i64;
    let off = off as i64;
    let explicit = explicit as i64;
    let raw_line = |l: &L, is_end: bool| -> Option<i64> {
        match l {
            L::Line(k) => Some(if *k > 0 { off + *k as i64 - 1 } else { off + explicit + 1 + *k as i64 }),
            L::Named(name) => Some(off + ln.named(name, is_end).map_or_else(|| ln.nth(name, 1), |i| i as i64)),
            L::NamedNth(name, k) => Some(off + ln.nth(name, *k)),
            _ => None,
        }
    };
    let mut start = raw_line(&lines[0], false);
    let mut end = raw_line(&lines[1], true);
    if let (Some(st_i), L::Span(k)) = (start, &lines[1]) {
        end = Some(st_i + *k as i64);
    } else if let (L::Span(k), Some(en_i)) = (&lines[0], end) {
        start = Some(en_i - *k as i64);
    } else if let (Some(st_i), L::SpanNamed(name, k)) = (start, &lines[1]) {
        let span = ln.span_to(name, *k, st_i - off, true) as i64;
        end = Some(st_i + span);
    } else if let (L::SpanNamed(name, k), Some(en_i)) = (&lines[0], end) {
        let span = ln.span_to(name, *k, en_i - off, false) as i64;
        start = Some(en_i - span);
    }
    let (start, end) = match (start, end) {
        (Some(s), Some(e)) if s > e => (Some(e), Some(s)),
        pair => pair,
    };
    let in_bounds = |v: Option<i64>| v.filter(|&i| (0..=n).contains(&i)).map(|i| i as usize);
    let start = in_bounds(start);
    let end = in_bounds(end);
    let x0 = start.map(|s| at[s]);
    let x1 = end.map(|e| {
        if start == Some(e) || e == 0 {
            at[e]
        } else if e <= sizes.len() {
            at[e - 1] + sizes[e - 1]
        } else {
            at[e]
        }
    });
    (x0, x1)
}

/// A laid-out grid's lines, for the absolutely positioned descendants it
/// is the containing block of (CSS Grid 1 §9.1).
#[derive(Clone, Debug)]
pub(crate) struct GridLines {
    xs: Vec<f32>,
    ys: Vec<f32>,
    col_sizes: Vec<f32>,
    row_sizes: Vec<f32>,
    col_names: Vec<(String, usize)>,
    row_names: Vec<(String, usize)>,
    areas: std::sync::Arc<Vec<Vec<String>>>,
    left: f32,
    right: f32,
    rtl: bool,
    /// Implicit columns and rows before the explicit grid.
    offsets: [usize; 2],
    /// Explicit columns and rows.
    explicit: [usize; 2],
}

impl GridLines {
    /// The containing block that a box's grid-placement properties give,
    /// within the padding box `cb`; `auto` lines stand for its edges.
    /// None when every line is `auto`.
    pub(crate) fn area(&self, st: &ComputedStyle, cb: crate::block::Rect) -> Option<crate::block::Rect> {
        use slop_style::grid::GridLine as L;
        let auto = |l: &[L; 2]| matches!(l, [L::Auto, L::Auto]);
        if auto(&st.grid_column) && auto(&st.grid_row) {
            return None;
        }
        let named_areas = areas(&self.areas);
        let col_lines = Lines {
            names: self.col_names.clone(),
            areas: named_areas.iter().map(|(&k, a)| (k, (a.2, a.3))).collect(),
            explicit: self.explicit[0] + 1,
        };
        let row_lines = Lines {
            names: self.row_names.clone(),
            areas: named_areas.iter().map(|(&k, a)| (k, (a.0, a.1))).collect(),
            explicit: self.explicit[1] + 1,
        };
        let (x0, x1) = resolve_abs_axis_lines(&st.grid_column, &self.col_sizes, &self.xs, self.offsets[0], self.explicit[0], &col_lines);
        let (y0, y1) = resolve_abs_axis_lines(&st.grid_row, &self.row_sizes, &self.ys, self.offsets[1], self.explicit[1], &row_lines);
        // Columns run from the right in a right-to-left grid.
        let mirror = |x: f32| self.left + self.right - x;
        let (x0, x1) = if self.rtl { (x1.map(mirror), x0.map(mirror)) } else { (x0, x1) };
        let x0 = x0.unwrap_or(cb.x);
        let x1 = x1.unwrap_or(cb.x + cb.w);
        let y0 = y0.unwrap_or(cb.y);
        let y1 = y1.unwrap_or(cb.y + cb.h);
        Some(crate::block::Rect { x: x0, y: y0, w: (x1 - x0).max(0.0), h: (y1 - y0).max(0.0) })
    }
}
