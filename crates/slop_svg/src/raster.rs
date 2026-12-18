//! An anti-aliased polygon rasterizer: exact area coverage accumulated per
//! cell (the signed-area method), then a running sum along each row.

use crate::geom::{Point, Transform};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

/// Coverage for a `width` x `height` region; `cover(x, y)` is 0..=1.
pub struct Mask {
    pub width: usize,
    pub height: usize,
    acc: Vec<f32>,
    /// Inclusive-start / exclusive-end active x-span written per row.
    row_x0: Vec<usize>,
    row_x1: Vec<usize>,
    /// Number of rows currently containing non-zero deltas (lets `reset` skip scanning when 0).
    dirty_rows: usize,
}

impl Mask {
    pub fn new(width: usize, height: usize) -> Mask {
        // One spare cell per row: lines ending at the right edge write there.
        Mask {
            width,
            height,
            acc: vec![0.0; (width + 2) * height],
            row_x0: vec![usize::MAX; height],
            row_x1: vec![0; height],
            dirty_rows: 0,
        }
    }

    /// Reuse the underlying buffer for a new `width` x `height` region.
    /// Any rows previously written via [`Self::edge`] that were not cleared
    /// by [`Self::clear_row`] are cleared here (O(1) when all rows were cleared).
    pub fn reset(&mut self, width: usize, height: usize) {
        if self.dirty_rows > 0 {
            let old_row = self.width + 2;
            for y in 0..self.height {
                let x0 = self.row_x0[y];
                let x1 = self.row_x1[y];
                if x0 < x1 {
                    let line = y * old_row;
                    let end = (line + x1).min(self.acc.len());
                    self.acc[line + x0..end].fill(0.0);
                    self.row_x0[y] = usize::MAX;
                    self.row_x1[y] = 0;
                }
            }
            self.dirty_rows = 0;
        }
        self.width = width;
        self.height = height;
        let needed = (width + 2) * height;
        if self.acc.len() < needed {
            self.acc.resize(needed, 0.0);
        }
        if self.row_x0.len() < height {
            self.row_x0.resize(height, usize::MAX);
            self.row_x1.resize(height, 0);
        }
    }

    /// Active `(x0, x1)` range on row `y` (clamped to `0..=self.width`), or
    /// `None` if no edge touched row `y`.
    #[inline]
    pub fn row_span(&self, y: usize) -> Option<(usize, usize)> {
        let x0 = self.row_x0[y];
        let x1 = self.row_x1[y];
        if x0 < x1 {
            let start = x0.min(self.width);
            let end = x1.min(self.width);
            (start < end).then_some((start, end))
        } else {
            None
        }
    }

    /// Raw per-pixel edge deltas for row `y` (length `self.width`).
    #[inline]
    pub fn row_acc(&self, y: usize) -> &[f32] {
        let start = y * (self.width + 2);
        &self.acc[start..start + self.width]
    }

    /// Clear row `y`'s dirty cells in-place right after scanning it so the
    /// next [`Self::reset`] touches zero memory for this row.
    #[inline]
    pub fn clear_row(&mut self, y: usize) {
        let x0 = self.row_x0[y];
        let x1 = self.row_x1[y];
        if x0 < x1 {
            let line = y * (self.width + 2);
            let end = (line + x1).min(self.acc.len());
            self.acc[line + x0..end].fill(0.0);
            self.row_x0[y] = usize::MAX;
            self.row_x1[y] = 0;
            self.dirty_rows = self.dirty_rows.saturating_sub(1);
        }
    }

    fn row(&self) -> usize {
        self.width + 2
    }

    /// Add a closed polygon (the last point joins the first).
    pub fn polygon(&mut self, points: &[Point]) {
        if points.len() < 2 {
            return;
        }
        for i in 0..points.len() {
            self.line(points[i], points[(i + 1) % points.len()]);
        }
    }

    /// Add a closed polygon shifted by `-offset` without allocating a copy.
    pub fn polygon_offset(&mut self, points: &[Point], offset: Point) {
        let n = points.len();
        if n < 2 {
            return;
        }
        for i in 0..n {
            let next = if i + 1 < n { i + 1 } else { 0 };
            self.line(points[i] - offset, points[next] - offset);
        }
    }

    /// Add a closed polygon transformed by `ctm` and shifted by `-offset`
    /// without allocating an intermediate `Vec<Point>`.
    pub fn polygon_transformed(&mut self, points: &[Point], ctm: Transform, offset: Point) {
        let n = points.len();
        if n < 2 {
            return;
        }
        let first = ctm.apply(points[0]) - offset;
        let mut prev = first;
        for &p in &points[1..] {
            let cur = ctm.apply(p) - offset;
            self.line(prev, cur);
            prev = cur;
        }
        self.line(prev, first);
    }

    /// Add one edge, clipped to the region horizontally (the parts left and
    /// right of it are moved onto the edge, which keeps the winding).
    pub fn line(&mut self, a: Point, b: Point) {
        if !(a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite()) {
            return;
        }
        let h = self.height as f32;
        // Entirely above or below: nothing to add.
        if (a.y <= 0.0 && b.y <= 0.0) || (a.y >= h && b.y >= h) || a.y == b.y {
            return;
        }
        let w = self.width as f32;
        if a.x >= 0.0 && a.x <= w && b.x >= 0.0 && b.x <= w {
            self.edge(a, b);
            return;
        }
        let clamp = |p: Point| Point { x: p.x.clamp(0.0, w), y: p.y };
        // Split where the edge crosses x = 0 and x = w (at most twice).
        let cross = |edge: f32| {
            ((a.x < edge) != (b.x < edge) && (b.x - a.x).abs() > 1e-9).then(|| {
                let t = (edge - a.x) / (b.x - a.x);
                (t, Point { x: edge, y: a.y + (b.y - a.y) * t })
            })
        };
        let (c0, c1) = (cross(0.0), cross(w));
        let mut cuts = [c0, c1];
        if let [Some((t0, _)), Some((t1, _))] = cuts {
            if t1 < t0 {
                cuts.swap(0, 1);
            }
        }
        let mut from = a;
        for (_, m) in cuts.into_iter().flatten() {
            self.edge(clamp(from), clamp(m));
            from = m;
        }
        self.edge(clamp(from), clamp(b));
    }

    fn edge(&mut self, p0: Point, p1: Point) {
        if (p0.y - p1.y).abs() < 1e-9 {
            return;
        }
        let (dir, p0, p1) = if p0.y < p1.y { (1.0f32, p0, p1) } else { (-1.0, p1, p0) };
        let h = self.height as f32;
        if p1.y <= 0.0 || p0.y >= h {
            return;
        }
        let dxdy = (p1.x - p0.x) / (p1.y - p0.y);
        let mut x = p0.x;
        if p0.y < 0.0 {
            x -= p0.y * dxdy;
        }
        let row = self.row();
        let y_start = p0.y.max(0.0) as usize;
        let y_end = (p1.y.min(h)).ceil() as usize;
        let maxx = self.width as f32;
        let row_x0 = &mut self.row_x0[y_start..y_end];
        let row_x1 = &mut self.row_x1[y_start..y_end];
        let mut line = y_start * row;
        for idx in 0..(y_end - y_start) {
            let y = y_start + idx;
            let acc = &mut self.acc[line..line + row];
            line += row;
            let dy = ((y + 1) as f32).min(p1.y) - (y as f32).max(p0.y);
            let xnext = (x + dxdy * dy).clamp(0.0, maxx);
            let d = dy * dir;
            let (x0, x1) = if x < xnext { (x, xnext) } else { (xnext, x) };
            let x0floor = x0.floor();
            let x0i = x0floor as usize;
            let x1ceil = x1.ceil();
            let x1i = x1ceil as usize;
            let end = if x1i <= x0i + 1 {
                let xmf = 0.5 * (x + xnext) - x0floor;
                acc[x0i] += d - d * xmf;
                acc[x0i + 1] += d * xmf;
                (x0i + 2).min(row)
            } else {
                let s = (x1 - x0).recip();
                let x0f = x0 - x0floor;
                let a0 = 0.5 * s * (1.0 - x0f) * (1.0 - x0f);
                let x1f = x1 - x1ceil + 1.0;
                let am = 0.5 * s * x1f * x1f;
                acc[x0i] += d * a0;
                if x1i == x0i + 2 {
                    acc[x0i + 1] += d * (1.0 - a0 - am);
                } else {
                    let a1 = s * (1.5 - x0f);
                    acc[x0i + 1] += d * (a1 - a0);
                    let ds = d * s;
                    for slot in &mut acc[x0i + 2..x1i - 1] {
                        *slot += ds;
                    }
                    let a2 = a1 + (x1i - x0i - 3) as f32 * s;
                    acc[x1i - 1] += d * (1.0 - a2 - am);
                }
                acc[x1i] += d * am;
                (x1i + 1).min(row)
            };
            let r0 = &mut row_x0[idx];
            let r1 = &mut row_x1[idx];
            if *r0 >= *r1 {
                self.dirty_rows += 1;
            }
            if x0i < *r0 {
                *r0 = x0i;
            }
            if end > *r1 {
                *r1 = end;
            }
            x = xnext;
        }
    }

    /// Turn the accumulated edges into coverage, row by row.
    pub fn finish(mut self, rule: FillRule) -> Coverage {
        let row = self.row();
        let mut out = vec![0.0f32; self.width * self.height];
        if self.dirty_rows == 0 {
            self.acc.clear();
            return Coverage { data: out };
        }
        #[inline(always)]
        fn even_odd_cov(w: f32) -> f32 {
            if w <= 1.0 {
                w
            } else if w <= 2.0 {
                2.0 - w
            } else {
                let r = w - 2.0 * (w * 0.5).floor();
                if r > 1.0 { 2.0 - r } else { r }
            }
        }
        match rule {
            FillRule::NonZero => {
                for y in 0..self.height {
                    let x0 = self.row_x0[y];
                    let x1 = self.row_x1[y].min(self.width);
                    if x0 >= x1 {
                        continue;
                    }
                    let acc_row = &self.acc[y * row..y * row + self.width];
                    let out_row = &mut out[y * self.width..y * self.width + self.width];
                    let mut sum = 0.0f32;
                    for x in x0..x1 {
                        sum += acc_row[x];
                        out_row[x] = sum.abs().min(1.0);
                    }
                    let tail = sum.abs().min(1.0);
                    if tail > 0.0 && x1 < self.width {
                        out_row[x1..self.width].fill(tail);
                    }
                }
            }
            FillRule::EvenOdd => {
                for y in 0..self.height {
                    let x0 = self.row_x0[y];
                    let x1 = self.row_x1[y].min(self.width);
                    if x0 >= x1 {
                        continue;
                    }
                    let acc_row = &self.acc[y * row..y * row + self.width];
                    let out_row = &mut out[y * self.width..y * self.width + self.width];
                    let mut sum = 0.0f32;
                    for x in x0..x1 {
                        sum += acc_row[x];
                        out_row[x] = even_odd_cov(sum.abs());
                    }
                    let tail = even_odd_cov(sum.abs());
                    if tail > 0.0 && x1 < self.width {
                        out_row[x1..self.width].fill(tail);
                    }
                }
            }
        }
        self.acc.clear();
        Coverage { data: out }
    }
}

pub struct Coverage {
    pub data: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::pt;

    #[test]
    fn squares_and_rules() {
        let mut m = Mask::new(10, 10);
        m.polygon(&[pt(2.0, 2.0), pt(8.0, 2.0), pt(8.0, 8.0), pt(2.0, 8.0)]);
        let c = m.finish(FillRule::NonZero);
        assert_eq!(c.data[5 * 10 + 5], 1.0);
        assert_eq!(c.data[0], 0.0);
        assert_eq!(c.data[5 * 10 + 8], 0.0);
        // Half-covered pixel column.
        let mut m = Mask::new(4, 4);
        m.polygon(&[pt(0.0, 0.0), pt(1.5, 0.0), pt(1.5, 4.0), pt(0.0, 4.0)]);
        let c = m.finish(FillRule::NonZero);
        assert!((c.data[1] - 0.5).abs() < 1e-5, "{}", c.data[1]);
        // A square inside a square, same direction: even-odd leaves a hole.
        let outer = [pt(0.0, 0.0), pt(10.0, 0.0), pt(10.0, 10.0), pt(0.0, 10.0)];
        let inner = [pt(3.0, 3.0), pt(7.0, 3.0), pt(7.0, 7.0), pt(3.0, 7.0)];
        for (rule, want) in [(FillRule::NonZero, 1.0), (FillRule::EvenOdd, 0.0)] {
            let mut m = Mask::new(10, 10);
            m.polygon(&outer);
            m.polygon(&inner);
            assert_eq!(m.finish(rule).data[5 * 10 + 5], want);
        }
        // Shapes partly outside the region still fill what is inside.
        let mut m = Mask::new(4, 4);
        m.polygon(&[pt(-5.0, -5.0), pt(2.0, -5.0), pt(2.0, 9.0), pt(-5.0, 9.0)]);
        let c = m.finish(FillRule::NonZero);
        assert_eq!(c.data[2 * 4], 1.0);
        assert_eq!(c.data[2 * 4 + 3], 0.0);
    }
}
