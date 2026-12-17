//! Inter prediction (VP9 specification section 8.5.2): motion vector
//! scaling for references of another size, and the separable 8-tap
//! sub-pixel interpolation.
//!
//! A block is predicted by filtering the reference picture horizontally
//! into an intermediate buffer (rounded to 8 bits) and then vertically.
//! Positions are in sixteenth-pel units of the plane; reference pixels
//! outside the picture are replaced by the nearest edge pixel, as if the
//! reference were extended infinitely. When the reference has another size
//! than the current frame, positions advance by a scaled step instead of
//! 16 per pixel.

use super::mvref::Mv;
use super::tables::SUBPEL_FILTERS;

/// `REF_SCALE_SHIFT`: scale factors are fixed point with 14 fraction bits.
const REF_SCALE_SHIFT: u32 = 14;

/// One plane of a reference frame.
#[derive(Clone, Copy)]
pub(crate) struct RefPlane<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) stride: usize,
    /// Size of the picture in this plane (the cropped size; pixels beyond
    /// it are never read).
    pub(crate) width: usize,
    pub(crate) height: usize,
}

/// Scale factors between a reference frame and the current frame
/// (`xScale`, `yScale` and the steps of section 8.5.2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scale {
    x_scale: i64,
    y_scale: i64,
    x_step: i32,
    y_step: i32,
}

impl Scale {
    /// Scale factors for a reference of `ref_w x ref_h` used by a frame of
    /// `cur_w x cur_h`, or `None` when the ratio is outside what VP9
    /// allows (the reference at most twice as large and at most sixteen
    /// times smaller in each dimension).
    pub(crate) fn new(ref_w: u32, ref_h: u32, cur_w: u32, cur_h: u32) -> Option<Scale> {
        if cur_w == 0 || cur_h == 0 || ref_w == 0 || ref_h == 0 {
            return None;
        }
        if 2 * cur_w < ref_w || 2 * cur_h < ref_h || cur_w > 16 * ref_w || cur_h > 16 * ref_h {
            return None;
        }
        let x_scale = (i64::from(ref_w) << REF_SCALE_SHIFT) / i64::from(cur_w);
        let y_scale = (i64::from(ref_h) << REF_SCALE_SHIFT) / i64::from(cur_h);
        Some(Scale {
            x_scale,
            y_scale,
            x_step: ((16 * x_scale) >> REF_SCALE_SHIFT) as i32,
            y_step: ((16 * y_scale) >> REF_SCALE_SHIFT) as i32,
        })
    }

    pub(crate) fn is_scaled(&self) -> bool {
        self.x_scale != 1 << REF_SCALE_SHIFT || self.y_scale != 1 << REF_SCALE_SHIFT
    }

    fn sx(&self, v: i64) -> i64 {
        (v * self.x_scale) >> REF_SCALE_SHIFT
    }

    fn sy(&self, v: i64) -> i64 {
        (v * self.y_scale) >> REF_SCALE_SHIFT
    }
}

/// Where a prediction block sits, for the motion vector clamping and
/// scaling of section 8.5.2.3.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BlockPos {
    /// Top-left 8x8 unit of the whole prediction block, and its size in
    /// 8x8 units (at least one).
    pub(crate) mi_row: usize,
    pub(crate) mi_col: usize,
    pub(crate) mi_w: usize,
    pub(crate) mi_h: usize,
    /// Frame size in 8x8 units.
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    /// Plane subsampling (1 for 4:2:0 chroma).
    pub(crate) ss_x: u32,
    pub(crate) ss_y: u32,
    /// Size of the whole block in this plane, in pixels.
    pub(crate) plane_w: usize,
    pub(crate) plane_h: usize,
}

/// Predicts the `w x h` block whose top-left pixel is `(x_off, y_off)`
/// inside the prediction block `pos`, from `refp` with motion vector `mv`
/// and interpolation filter `filter`, writing `out` (row pitch `w`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict(
    refp: &RefPlane,
    scale: &Scale,
    pos: &BlockPos,
    x_off: usize,
    y_off: usize,
    w: usize,
    h: usize,
    mv: Mv,
    filter: u8,
    out: &mut [u8],
) {
    let kernels = &SUBPEL_FILTERS[usize::from(filter & 3)];
    let (ss_x, ss_y) = (pos.ss_x, pos.ss_y);
    // Position of the block in the plane.
    let x = ((pos.mi_col * 8) >> ss_x) + x_off;
    let y = ((pos.mi_row * 8) >> ss_y) + y_off;
    // The vector in sixteenth pels of this plane.
    let mut mv_x = i32::from(mv.col) * (1 << (1 - ss_x));
    let mut mv_y = i32::from(mv.row) * (1 << (1 - ss_y));
    let (start_x, start_y, step_x, step_y);
    if scale.is_scaled() {
        // Motion vector clamping (`clamp_mv_to_umv_border_sb`): a vector
        // pointing far outside the picture is pulled in to where it still
        // only sees edge pixels. Without scaling this changes nothing, so
        // it is only done here.
        let spel_left = ((4 + pos.plane_w) << 4) as i32;
        let spel_right = spel_left - 16;
        let spel_top = ((4 + pos.plane_h) << 4) as i32;
        let spel_bottom = spel_top - 16;
        let to_left = -((pos.mi_col * 64) as i32);
        let to_right = (pos.mi_cols as i32 - pos.mi_w as i32 - pos.mi_col as i32) * 64;
        let to_top = -((pos.mi_row * 64) as i32);
        let to_bottom = (pos.mi_rows as i32 - pos.mi_h as i32 - pos.mi_row as i32) * 64;
        mv_x = clamp_ordered(mv_x, to_left * (1 << (1 - ss_x)) - spel_left, to_right * (1 << (1 - ss_x)) + spel_right);
        mv_y = clamp_ordered(mv_y, to_top * (1 << (1 - ss_y)) - spel_top, to_bottom * (1 << (1 - ss_y)) + spel_bottom);
        // Scaled position: the block's integer position mapped into the
        // reference, plus the scaled vector and the fractional part of the
        // block position (computed from the luma position like the
        // reference decoder does).
        let base_x = scale.sx(x as i64);
        let base_y = scale.sy(y as i64);
        let frac_x = scale.sx(((pos.mi_col * 8 + x_off) as i64) << 4) & 15;
        let frac_y = scale.sy(((pos.mi_row * 8 + y_off) as i64) << 4) & 15;
        let dx = scale.sx(i64::from(mv_x)) + frac_x;
        let dy = scale.sy(i64::from(mv_y)) + frac_y;
        start_x = (base_x << 4) + dx;
        start_y = (base_y << 4) + dy;
        step_x = scale.x_step;
        step_y = scale.y_step;
    } else {
        start_x = ((x as i64) << 4) + i64::from(mv_x);
        start_y = ((y as i64) << 4) + i64::from(mv_y);
        step_x = 16;
        step_y = 16;
    }
    filter_block(refp, start_x, start_y, step_x, step_y, w, h, kernels, out);
}

/// Clamp with the reference decoder's order of tests (low bound first).
fn clamp_ordered(v: i32, lo: i32, hi: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Largest number of intermediate rows: 64 output rows at the largest
/// step (32, a reference twice as large) plus the filter taps.
const MAX_ROWS: usize = (63 * 32usize).div_ceil(16) + 8;
/// Largest number of reference pixels per row for the same reasons.
const MAX_COLS: usize = MAX_ROWS;

/// The 2D filtering of section 8.5.2.4 for a block starting at
/// `(start_x, start_y)` (sixteenth pels) with the given steps.
#[allow(clippy::too_many_arguments)]
fn filter_block(
    refp: &RefPlane,
    start_x: i64,
    start_y: i64,
    step_x: i32,
    step_y: i32,
    w: usize,
    h: usize,
    kernels: &[[i16; 8]; 16],
    out: &mut [u8],
) {
    let w = w.min(64);
    let h = h.min(64);
    let x0 = start_x >> 4;
    let y0 = start_y >> 4;
    let frac_x0 = (start_x & 15) as i32;
    let frac_y0 = (start_y & 15) as i32;
    let rows = ((((h as i32 - 1) * step_y + frac_y0) >> 4) + 8) as usize;
    let cols = ((((w as i32 - 1) * step_x + frac_x0) >> 4) + 8) as usize;
    if rows > MAX_ROWS || cols > MAX_COLS || refp.width == 0 || refp.height == 0 {
        return;
    }
    let last_x = refp.width as i64 - 1;
    let last_y = refp.height as i64 - 1;
    let mut inter = [0u8; MAX_ROWS * 64];
    let mut line = [0u8; MAX_COLS];
    let left = x0 - 3;
    let inside_x = left >= 0 && left + cols as i64 - 1 <= last_x;
    for r in 0..rows {
        let ry = (y0 - 3 + r as i64).clamp(0, last_y) as usize;
        let row = &refp.data[ry * refp.stride..];
        // Reference pixels x0 - 3 .. x0 - 3 + cols, edge-extended.
        let src: &[u8] = if inside_x {
            &row[left as usize..left as usize + cols]
        } else {
            for (i, px) in line[..cols].iter_mut().enumerate() {
                *px = row[(left + i as i64).clamp(0, last_x) as usize];
            }
            &line[..cols]
        };
        let dst = &mut inter[r * 64..r * 64 + w];
        if step_x == 16 && frac_x0 == 0 {
            dst.copy_from_slice(&src[3..3 + w]);
        } else {
            let mut p = frac_x0;
            for d in dst.iter_mut() {
                let k = &kernels[(p & 15) as usize];
                let s = &src[(p >> 4) as usize..];
                let mut sum = 0i32;
                for t in 0..8 {
                    sum += i32::from(k[t]) * i32::from(s[t]);
                }
                *d = ((sum + 64) >> 7).clamp(0, 255) as u8;
                p += step_x;
            }
        }
    }
    if step_y == 16 && frac_y0 == 0 {
        for r in 0..h {
            out[r * w..r * w + w].copy_from_slice(&inter[(r + 3) * 64..(r + 3) * 64 + w]);
        }
        return;
    }
    let mut p = frac_y0;
    for r in 0..h {
        let k = &kernels[(p & 15) as usize];
        let base = (p >> 4) as usize;
        for c in 0..w {
            let mut sum = 0i32;
            for t in 0..8 {
                sum += i32::from(k[t]) * i32::from(inter[(base + t) * 64 + c]);
            }
            out[r * w + c] = ((sum + 64) >> 7).clamp(0, 255) as u8;
        }
        p += step_y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernels_sum_to_128_and_mirror() {
        for (f, set) in SUBPEL_FILTERS.iter().enumerate() {
            for (i, k) in set.iter().enumerate() {
                assert_eq!(k.iter().map(|&v| i32::from(v)).sum::<i32>(), 128, "filter {f} position {i}");
                if i > 0 && f != 3 {
                    let mut mirrored = set[16 - i];
                    mirrored.reverse();
                    assert_eq!(*k, mirrored, "filter {f} position {i} is not the mirror of {}", 16 - i);
                }
            }
        }
    }

    fn picture(w: usize, h: usize) -> Vec<u8> {
        (0..w * h).map(|i| ((i % w) * 7 + (i / w) * 13 + (i * i) % 11) as u8).collect()
    }

    fn pos(mi_row: usize, mi_col: usize) -> BlockPos {
        BlockPos { mi_row, mi_col, mi_w: 1, mi_h: 1, mi_rows: 4, mi_cols: 4, ss_x: 0, ss_y: 0, plane_w: 8, plane_h: 8 }
    }

    #[test]
    fn whole_pixel_vectors_copy_with_edge_extension() {
        let data = picture(32, 32);
        let refp = RefPlane { data: &data, stride: 32, width: 32, height: 32 };
        let scale = Scale::new(32, 32, 32, 32).unwrap();
        assert!(!scale.is_scaled());
        let mut out = [0u8; 64];
        // Two pixels right, one down (eighth-pel units: 16, 8).
        predict(&refp, &scale, &pos(1, 1), 0, 0, 8, 8, Mv { row: 8, col: 16 }, 0, &mut out);
        for r in 0..8 {
            for c in 0..8 {
                assert_eq!(out[r * 8 + c], data[(8 + r + 1) * 32 + 8 + c + 2]);
            }
        }
        // Far up and left: every pixel is the top-left corner.
        predict(&refp, &scale, &pos(0, 0), 0, 0, 8, 8, Mv { row: -800, col: -800 }, 1, &mut out);
        assert!(out.iter().all(|&p| p == data[0]));
    }

    #[test]
    fn half_pel_bilinear_averages_neighbours() {
        let data = picture(32, 32);
        let refp = RefPlane { data: &data, stride: 32, width: 32, height: 32 };
        let scale = Scale::new(32, 32, 32, 32).unwrap();
        let mut out = [0u8; 16];
        // Half a pixel right: bilinear kernel 8 is (64, 64).
        predict(&refp, &scale, &pos(1, 1), 0, 0, 4, 4, Mv { row: 0, col: 4 }, 3, &mut out);
        for r in 0..4 {
            for c in 0..4 {
                let a = u32::from(data[(8 + r) * 32 + 8 + c]);
                let b = u32::from(data[(8 + r) * 32 + 9 + c]);
                assert_eq!(u32::from(out[r * 4 + c]), (a * 64 + b * 64 + 64) >> 7);
            }
        }
    }

    #[test]
    fn regular_filter_quarter_pel_matches_the_formula() {
        let data = picture(32, 32);
        let refp = RefPlane { data: &data, stride: 32, width: 32, height: 32 };
        let scale = Scale::new(32, 32, 32, 32).unwrap();
        let mut out = [0u8; 16];
        // A subsampled plane: an eighth luma pel is a sixteenth chroma pel,
        // so col 4 is kernel position 4 at chroma (8, 8).
        let p = BlockPos { ss_x: 1, ss_y: 1, ..pos(2, 2) };
        predict(&refp, &scale, &p, 0, 0, 4, 4, Mv { row: 0, col: 4 }, 0, &mut out);
        let k = SUBPEL_FILTERS[0][4];
        for c in 0..4 {
            let sum: i32 = (0..8).map(|t| i32::from(k[t]) * i32::from(data[8 * 32 + 8 + c + t - 3])).sum();
            assert_eq!(i32::from(out[c]), ((sum + 64) >> 7).clamp(0, 255));
        }
    }

    #[test]
    fn scaled_references_step_through_the_reference() {
        // A reference twice as wide and high: every output pixel advances
        // two reference pixels, so a zero vector samples even positions.
        let data = picture(64, 64);
        let refp = RefPlane { data: &data, stride: 64, width: 64, height: 64 };
        let scale = Scale::new(64, 64, 32, 32).unwrap();
        assert!(scale.is_scaled());
        assert_eq!((scale.x_step, scale.y_step), (32, 32));
        let mut out = [0u8; 16];
        predict(&refp, &scale, &pos(1, 1), 0, 0, 4, 4, Mv::ZERO, 0, &mut out);
        for r in 0..4 {
            for c in 0..4 {
                assert_eq!(out[r * 4 + c], data[(16 + 2 * r) * 64 + 16 + 2 * c]);
            }
        }
        assert!(Scale::new(65, 32, 32, 32).is_none());
        assert!(Scale::new(2, 2, 33, 32).is_none());
    }
}
