//! Anti-aliased scanline rasterisation by signed-area accumulation.
//!
//! Every line segment adds the area it covers (signed by direction) into an
//! accumulation buffer; a running sum along each row then gives exact pixel
//! coverage for the non-zero fill of the outline. Curves are flattened into
//! lines first. This is the same idea as font-rs and stb_truetype v2.

use crate::{Point, Segment};

/// An 8-bit coverage mask. Draw it with its top-left corner at
/// `(pen_x + left, baseline_y - top)`.
#[derive(Debug, Clone, Default)]
pub struct GlyphBitmap {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub coverage: Vec<u8>,
}

/// Rasterise an outline given in font units (y up) at `scale` pixels per unit.
pub fn rasterize(segments: &[Segment], scale: f32, x_shift: f32) -> GlyphBitmap {
    if segments.is_empty() {
        return GlyphBitmap::default();
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut extend = |p: &Point| {
        let (x, y) = (p.x * scale + x_shift, p.y * scale);
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    };
    for seg in segments {
        match seg {
            Segment::Line(a, b) => [a, b].into_iter().for_each(&mut extend),
            Segment::Quad(a, c, b) => [a, c, b].into_iter().for_each(&mut extend),
            Segment::Cubic(a, c1, c2, b) => [a, c1, c2, b].into_iter().for_each(&mut extend),
        }
    }

    // One pixel of padding on every side keeps all writes inside the buffer.
    let left = min_x.floor() as i32 - 1;
    let right = max_x.ceil() as i32 + 1;
    let bottom = min_y.floor() as i32 - 1;
    let top = max_y.ceil() as i32 + 1;
    let width = (right - left).max(0) as usize;
    let height = (top - bottom).max(0) as usize;
    if width == 0 || height == 0 || width * height > 16 * 1024 * 1024 {
        return GlyphBitmap::default();
    }

    let to_pixels = |p: Point| Point { x: p.x * scale + x_shift - left as f32, y: top as f32 - p.y * scale };
    let mut acc = Accumulator::new(width, height);
    for seg in segments {
        match *seg {
            Segment::Line(a, b) => acc.line(to_pixels(a), to_pixels(b)),
            Segment::Quad(a, c, b) => acc.quad(to_pixels(a), to_pixels(c), to_pixels(b)),
            Segment::Cubic(a, c1, c2, b) => acc.cubic(to_pixels(a), to_pixels(c1), to_pixels(c2), to_pixels(b)),
        }
    }
    GlyphBitmap { width, height, left, top, coverage: acc.finish() }
}

/// Rasterise `segments` (already in pixel coordinates, y-down, relative to
/// `(0, 0)` of a `width` x `height` canvas) into an 8-bit coverage mask.
pub(crate) fn rasterize_into(segments: &[Segment], width: usize, height: usize) -> Vec<u8> {
    if segments.is_empty() || width == 0 || height == 0 || width.saturating_mul(height) > 16 * 1024 * 1024 {
        return vec![0u8; width.saturating_mul(height).min(16 * 1024 * 1024)];
    }
    let mut acc = Accumulator::new(width, height);
    for seg in segments {
        match *seg {
            Segment::Line(a, b) => acc.line(a, b),
            Segment::Quad(a, c, b) => acc.quad(a, c, b),
            Segment::Cubic(a, c1, c2, b) => acc.cubic(a, c1, c2, b),
        }
    }
    acc.finish()
}

struct Accumulator {
    width: usize,
    height: usize,
    area: Vec<f32>,
}

impl Accumulator {
    fn new(width: usize, height: usize) -> Self {
        Accumulator { width, height, area: vec![0.0; width * height] }
    }

    fn add(&mut self, row: usize, x: isize, value: f32) {
        if x >= 0 && (x as usize) < self.width {
            self.area[row + x as usize] += value;
        }
    }

    fn quad(&mut self, p0: Point, c: Point, p1: Point) {
        // Pick the number of line pieces from how far the curve bends.
        let dev_x = p0.x - 2.0 * c.x + p1.x;
        let dev_y = p0.y - 2.0 * c.y + p1.y;
        let dev_sq = dev_x * dev_x + dev_y * dev_y;
        if dev_sq < 0.333 {
            self.line(p0, p1);
            return;
        }
        let pieces = 1 + (3.0 * dev_sq).sqrt().sqrt().floor() as usize;
        let mut prev = p0;
        for i in 1..=pieces {
            let t = i as f32 / pieces as f32;
            let mt = 1.0 - t;
            let next = Point {
                x: mt * mt * p0.x + 2.0 * mt * t * c.x + t * t * p1.x,
                y: mt * mt * p0.y + 2.0 * mt * t * c.y + t * t * p1.y,
            };
            self.line(prev, next);
            prev = next;
        }
    }

    fn cubic(&mut self, p0: Point, c1: Point, c2: Point, p1: Point) {
        // The second differences bound how far the curve strays from its chord.
        let dev = |a: Point, b: Point, c: Point| {
            let (x, y) = (a.x - 2.0 * b.x + c.x, a.y - 2.0 * b.y + c.y);
            x * x + y * y
        };
        let dev_sq = dev(p0, c1, c2).max(dev(c1, c2, p1));
        if dev_sq < 0.1 {
            self.line(p0, p1);
            return;
        }
        let pieces = (1 + (9.0 * dev_sq).sqrt().sqrt().floor() as usize).min(64);
        let mut prev = p0;
        for i in 1..=pieces {
            let t = i as f32 / pieces as f32;
            let mt = 1.0 - t;
            let (a, b, c, d) = (mt * mt * mt, 3.0 * mt * mt * t, 3.0 * mt * t * t, t * t * t);
            let next = Point {
                x: a * p0.x + b * c1.x + c * c2.x + d * p1.x,
                y: a * p0.y + b * c1.y + c * c2.y + d * p1.y,
            };
            self.line(prev, next);
            prev = next;
        }
    }

    fn line(&mut self, p0: Point, p1: Point) {
        if (p0.y - p1.y).abs() < 1e-6 {
            return; // horizontal edges add no area
        }
        let (dir, p0, p1) = if p0.y < p1.y { (1.0, p0, p1) } else { (-1.0, p1, p0) };
        let dx_dy = (p1.x - p0.x) / (p1.y - p0.y);
        let y_start = p0.y.max(0.0);
        let mut x = p0.x + (y_start - p0.y) * dx_dy;
        let row_end = (p1.y.ceil().max(0.0) as usize).min(self.height);

        for y in (y_start as usize)..row_end {
            let row = y * self.width;
            let dy = ((y + 1) as f32).min(p1.y) - (y as f32).max(p0.y);
            let x_next = x + dx_dy * dy;
            let d = dy * dir;
            let (x0, x1) = if x < x_next { (x, x_next) } else { (x_next, x) };
            let x0_floor = x0.floor();
            let x0i = x0_floor as isize;
            let x1_ceil = x1.ceil();
            let x1i = x1_ceil as isize;

            if x1i <= x0i + 1 {
                // The edge stays within one pixel column on this row.
                let x_mid = 0.5 * (x + x_next) - x0_floor;
                self.add(row, x0i, d - d * x_mid);
                self.add(row, x0i + 1, d * x_mid);
            } else {
                // The edge crosses several columns: split its area between them.
                let inv = 1.0 / (x1 - x0);
                let x0_frac = x0 - x0_floor;
                let a0 = 0.5 * inv * (1.0 - x0_frac) * (1.0 - x0_frac);
                let x1_frac = x1 - x1_ceil + 1.0;
                let a_end = 0.5 * inv * x1_frac * x1_frac;
                self.add(row, x0i, d * a0);
                if x1i == x0i + 2 {
                    self.add(row, x0i + 1, d * (1.0 - a0 - a_end));
                } else {
                    let a1 = inv * (1.5 - x0_frac);
                    self.add(row, x0i + 1, d * (a1 - a0));
                    for xi in (x0i + 2)..(x1i - 1) {
                        self.add(row, xi, d * inv);
                    }
                    let a2 = a1 + (x1i - x0i - 3) as f32 * inv;
                    self.add(row, x1i - 1, d * (1.0 - a2 - a_end));
                }
                self.add(row, x1i, d * a_end);
            }
            x = x_next;
        }
    }

    fn finish(self) -> Vec<u8> {
        let mut out = vec![0u8; self.area.len()];
        for (row_in, row_out) in self.area.chunks(self.width).zip(out.chunks_mut(self.width)) {
            let mut sum = 0.0f32;
            for (a, o) in row_in.iter().zip(row_out.iter_mut()) {
                sum += a;
                *o = (sum.abs().min(1.0) * 255.0 + 0.5) as u8;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_is_fully_covered_inside_and_half_on_edges() {
        let p = |x: f32, y: f32| Point { x, y };
        // A 4x4 square from (0.5, 0) to (4.5, 4): its left and right columns are half covered.
        let sq = [
            Segment::Line(p(0.5, 0.0), p(4.5, 0.0)),
            Segment::Line(p(4.5, 0.0), p(4.5, 4.0)),
            Segment::Line(p(4.5, 4.0), p(0.5, 4.0)),
            Segment::Line(p(0.5, 4.0), p(0.5, 0.0)),
        ];
        let bmp = rasterize(&sq, 1.0, 0.0);
        let at = |x: i32, y: i32| bmp.coverage[((bmp.top - 1 - y) as usize) * bmp.width + (x - bmp.left) as usize];
        assert_eq!(at(2, 2), 255);
        assert!((at(0, 2) as i32 - 128).abs() <= 1);
        assert!((at(4, 2) as i32 - 128).abs() <= 1);
        assert_eq!(at(6, 2), 0);
    }
}
