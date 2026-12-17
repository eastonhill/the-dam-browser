//! Inter prediction: fetching a block from a reference frame at a
//! sub-pixel position (RFC 6386 section 18).
//!
//! Luma vectors are in quarter pixels; chroma vectors, derived from them, in
//! eighth pixels of the half-resolution planes. The fractional part (in
//! eighths) picks one of eight filters, applied horizontally then
//! vertically, each pass rounded and clamped to 8 bits.
//!
//! Vectors may point outside the reference frame. The frame is treated as
//! if its edge pixels repeated forever, which is what libvpx's 32-pixel
//! border plus its vector clamping amount to.

use super::modes::Mv;

/// Section 18.3, `subpixel_filters`: six-tap filters, indexed by the
/// fractional position in eighths. Luma only uses the even ones.
const SIXTAP: [[i32; 6]; 8] = [
    [0, 0, 128, 0, 0, 0],
    [0, -6, 123, 12, -1, 0],
    [2, -11, 108, 36, -8, 1],
    [0, -9, 93, 50, -6, 0],
    [3, -16, 77, 77, -16, 3],
    [0, -6, 50, 93, -9, 0],
    [1, -8, 36, 108, -11, 2],
    [0, -1, 12, 123, -6, 0],
];

/// Section 18.3, `BilinearFilters` (versions 1 to 3).
const BILINEAR: [[i32; 2]; 8] = [
    [128, 0],
    [112, 16],
    [96, 32],
    [80, 48],
    [64, 64],
    [48, 80],
    [32, 96],
    [16, 112],
];

/// The interpolation filter of a stream version (section 9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    SixTap,
    Bilinear,
}

/// One plane of a reference frame.
pub struct RefPlane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// The largest block predicted at once (16x16) plus the filter's reach:
/// two pixels before and three after.
const WIN: usize = 16 + 5;

/// Predict a `w` x `h` block (at most 16x16) whose top-left corner, moved by
/// the vector, lands at full-pixel `(x, y)` plus `(fx, fy)` eighths in
/// `plane`, writing it to `out` at `at` with stride `stride`.
#[allow(clippy::too_many_arguments)]
pub fn predict_block(
    plane: &RefPlane,
    x: i32,
    y: i32,
    fx: usize,
    fy: usize,
    w: usize,
    h: usize,
    filter: Filter,
    out: &mut [u8],
    at: usize,
    stride: usize,
) {
    debug_assert!(w <= 16 && h <= 16 && fx < 8 && fy < 8);
    // Gather the source window, rows y-2..y+h+3 and columns x-2..x+w+3,
    // repeating edge pixels where it falls outside the plane.
    let mut win = [0u8; WIN * WIN];
    let (pw, ph) = (plane.width as i32, plane.height as i32);
    let x0 = x - 2;
    let inside_x = x0 >= 0 && x0 + w as i32 + 5 <= pw;
    for r in 0..h + 5 {
        let sy = (y - 2 + r as i32).clamp(0, ph - 1) as usize;
        let row = &plane.data[sy * plane.stride..sy * plane.stride + plane.width];
        let dst = &mut win[r * WIN..r * WIN + w + 5];
        if inside_x {
            dst.copy_from_slice(&row[x0 as usize..x0 as usize + w + 5]);
        } else {
            for (c, d) in dst.iter_mut().enumerate() {
                *d = row[(x0 + c as i32).clamp(0, pw - 1) as usize];
            }
        }
    }
    // The block itself starts at row 2, column 2 of the window.
    let origin = 2 * WIN + 2;
    if fx == 0 && fy == 0 {
        for r in 0..h {
            out[at + r * stride..at + r * stride + w]
                .copy_from_slice(&win[origin + r * WIN..origin + r * WIN + w]);
        }
        return;
    }
    let mut mid = [0u8; WIN * WIN];
    match filter {
        Filter::SixTap => {
            // First pass: horizontal, over every window row the vertical
            // pass needs.
            let f = &SIXTAP[fx];
            for r in 0..h + 5 {
                for c in 0..w {
                    let s = &win[r * WIN + c..r * WIN + c + 6];
                    let v: i32 = s.iter().zip(f).map(|(&p, &t)| i32::from(p) * t).sum();
                    mid[r * WIN + c] = ((v + 64) >> 7).clamp(0, 255) as u8;
                }
            }
            let f = &SIXTAP[fy];
            for r in 0..h {
                for c in 0..w {
                    let v: i32 = (0..6)
                        .map(|t| i32::from(mid[(r + t) * WIN + c]) * f[t])
                        .sum();
                    out[at + r * stride + c] = ((v + 64) >> 7).clamp(0, 255) as u8;
                }
            }
        }
        Filter::Bilinear => {
            // First pass over h + 1 rows from the block's own top row.
            let f = &BILINEAR[fx];
            for r in 0..h + 1 {
                for c in 0..w {
                    let p = origin + r * WIN + c;
                    let v = i32::from(win[p]) * f[0] + i32::from(win[p + 1]) * f[1];
                    mid[r * WIN + c] = ((v + 64) >> 7) as u8;
                }
            }
            let f = &BILINEAR[fy];
            for r in 0..h {
                for c in 0..w {
                    let v = i32::from(mid[r * WIN + c]) * f[0]
                        + i32::from(mid[(r + 1) * WIN + c]) * f[1];
                    out[at + r * stride + c] = ((v + 64) >> 7) as u8;
                }
            }
        }
    }
}

/// Predict a luma block of `w` x `h` at pixel `(bx, by)` of the frame,
/// moved by `mv` (quarter pixels).
#[allow(clippy::too_many_arguments)]
pub fn predict_luma(
    plane: &RefPlane,
    bx: usize,
    by: usize,
    mv: Mv,
    w: usize,
    h: usize,
    filter: Filter,
    out: &mut [u8],
    at: usize,
    stride: usize,
) {
    let x = bx as i32 + (mv.col >> 2);
    let y = by as i32 + (mv.row >> 2);
    let (fx, fy) = (((mv.col & 3) * 2) as usize, ((mv.row & 3) * 2) as usize);
    predict_block(plane, x, y, fx, fy, w, h, filter, out, at, stride);
}

/// Predict a chroma block at pixel `(bx, by)` of a chroma plane, moved by
/// `mv` in eighth pixels.
#[allow(clippy::too_many_arguments)]
pub fn predict_chroma(
    plane: &RefPlane,
    bx: usize,
    by: usize,
    mv: Mv,
    w: usize,
    h: usize,
    filter: Filter,
    out: &mut [u8],
    at: usize,
    stride: usize,
) {
    let x = bx as i32 + (mv.col >> 3);
    let y = by as i32 + (mv.row >> 3);
    predict_block(
        plane,
        x,
        y,
        (mv.col & 7) as usize,
        (mv.row & 7) as usize,
        w,
        h,
        filter,
        out,
        at,
        stride,
    );
}

/// The chroma vector of a whole macroblock: the luma vector at half the
/// resolution, which in eighth pixels is the same number (libvpx
/// `vp8_build_inter16x16_predictors_mb`). Version 3 streams use full
/// pixels only.
pub fn chroma_mv(mv: Mv, full_pixel: bool) -> Mv {
    if full_pixel {
        Mv {
            row: mv.row & !7,
            col: mv.col & !7,
        }
    } else {
        mv
    }
}

/// The chroma vector of a 4x4 chroma block in a `SPLITMV` macroblock: the
/// average of the four luma vectors covering the same area, rounded half
/// away from zero (section 17.4; libvpx `build_uvmvs`).
pub fn split_chroma_mv(mvs: [Mv; 4], full_pixel: bool) -> Mv {
    // libvpx sums vectors in eighth pixels (twice ours) and divides by 8.
    let avg = |sum: i32| {
        let s = 2 * sum;
        let s = if s < 0 { s - 4 } else { s + 4 };
        s / 8
    };
    let mv = Mv {
        row: avg(mvs.iter().map(|m| m.row).sum()),
        col: avg(mvs.iter().map(|m| m.col).sum()),
    };
    chroma_mv(mv, full_pixel)
}
