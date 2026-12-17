//! Intra prediction (VP9 specification section 8.5).
//!
//! Each transform block is predicted from the reconstructed pixels just
//! above and to the left of it. Edges that are not available (frame or tile
//! border, not yet decoded) are replaced by fixed values: 127 above and 129
//! to the left for 8-bit video. Pixels past the right or bottom of the
//! decoded area are replaced by the last pixel inside it.

// The predictors are written with explicit row/column indices so that they
// read like the formulas of the specification.
#![allow(clippy::needless_range_loop)]

use super::tables::{
    D117_PRED, D135_PRED, D153_PRED, D207_PRED, D45_PRED, D63_PRED, DC_PRED, H_PRED, TM_PRED, V_PRED,
};

/// Where a transform block sits and which of its neighbours exist.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Edges {
    /// Top-left pixel of the block in the plane.
    pub(crate) x: usize,
    pub(crate) y: usize,
    /// The block row above / column to the left has been decoded and may
    /// be used (`haveAbove`, `haveLeft`).
    pub(crate) have_above: bool,
    pub(crate) have_left: bool,
    /// The block is not in the rightmost transform column of its
    /// prediction block (`notRightEdge`). Above-right pixels are only used
    /// for 4x4 blocks with this set; otherwise the last above pixel is
    /// repeated.
    pub(crate) have_right: bool,
    /// Last pixel column / row inside the decoded area of the plane
    /// (`maxX`, `maxY`: the frame size rounded up to 8 luma pixels).
    pub(crate) max_x: usize,
    pub(crate) max_y: usize,
}

/// `Round2(a + b, 1)`.
#[inline]
fn avg2(a: u8, b: u8) -> u8 {
    ((u16::from(a) + u16::from(b) + 1) >> 1) as u8
}

/// `Round2(a + 2 * b + c, 2)`.
#[inline]
fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((u16::from(a) + 2 * u16::from(b) + u16::from(c) + 2) >> 2) as u8
}

/// Predicts the `size x size` block (`size` = 4 << tx_size) at `e.x, e.y`
/// of `plane` (row pitch `stride`) with intra `mode`, writing the result
/// into the plane.
pub(crate) fn predict(plane: &mut [u8], stride: usize, e: &Edges, tx_size: u8, mode: u8) {
    let n = 4usize << tx_size;
    let (x, y) = (e.x, e.y);
    // Edge arrays: above[0] is the above-left pixel, above[1 + i] is
    // aboveRow[i] for i in 0..2n; left[i] is leftCol[i].
    let mut above = [0u8; 65];
    let mut left = [0u8; 32];
    if e.have_above {
        let row = &plane[(y - 1) * stride..];
        let use_right = n == 4 && e.have_right;
        for i in 0..2 * n {
            let col = if i < n || use_right { x + i } else { x + n - 1 };
            above[1 + i] = row[col.min(e.max_x)];
        }
        above[0] = if e.have_left { row[x - 1] } else { 129 };
    } else {
        above[..=2 * n].fill(127);
    }
    if e.have_left {
        for (i, l) in left.iter_mut().enumerate().take(n) {
            *l = plane[(y + i).min(e.max_y) * stride + x - 1];
        }
    } else {
        left[..n].fill(129);
    }
    let a = |i: isize| above[(i + 1) as usize];
    let mut pred = [0u8; 32 * 32];
    let mut set = |r: usize, c: usize, v: u8| pred[r * n + c] = v;
    match mode {
        V_PRED => {
            for r in 0..n {
                for c in 0..n {
                    set(r, c, a(c as isize));
                }
            }
        }
        H_PRED => {
            for r in 0..n {
                for c in 0..n {
                    set(r, c, left[r]);
                }
            }
        }
        D207_PRED => {
            // Pixels run down-left along the left edge, then stay at the
            // last left pixel.
            let mut p = [[0u8; 32]; 32];
            for r in 0..n - 1 {
                p[r][0] = avg2(left[r], left[r + 1]);
            }
            p[n - 1][0] = left[n - 1];
            for r in 0..n.saturating_sub(2) {
                p[r][1] = avg3(left[r], left[r + 1], left[r + 2]);
            }
            p[n - 2][1] = avg3(left[n - 2], left[n - 1], left[n - 1]);
            p[n - 1][1] = left[n - 1];
            for cell in p[n - 1].iter_mut().take(n).skip(2) {
                *cell = left[n - 1];
            }
            for r in (0..n - 1).rev() {
                for c in 2..n {
                    p[r][c] = p[r + 1][c - 2];
                }
            }
            for r in 0..n {
                for c in 0..n {
                    set(r, c, p[r][c]);
                }
            }
        }
        D45_PRED => {
            for r in 0..n {
                for c in 0..n {
                    let i = (r + c) as isize;
                    let v = if r + c + 2 < 2 * n { avg3(a(i), a(i + 1), a(i + 2)) } else { a(2 * n as isize - 1) };
                    set(r, c, v);
                }
            }
        }
        D63_PRED => {
            for r in 0..n {
                for c in 0..n {
                    let i = (r / 2 + c) as isize;
                    let v = if r & 1 == 1 { avg3(a(i), a(i + 1), a(i + 2)) } else { avg2(a(i), a(i + 1)) };
                    set(r, c, v);
                }
            }
        }
        D117_PRED => {
            let mut p = [[0u8; 32]; 32];
            for c in 0..n {
                p[0][c] = avg2(a(c as isize - 1), a(c as isize));
            }
            p[1][0] = avg3(left[0], a(-1), a(0));
            for c in 1..n {
                p[1][c] = avg3(a(c as isize - 2), a(c as isize - 1), a(c as isize));
            }
            p[2][0] = avg3(a(-1), left[0], left[1]);
            for r in 3..n {
                p[r][0] = avg3(left[r - 3], left[r - 2], left[r - 1]);
            }
            for r in 2..n {
                for c in 1..n {
                    p[r][c] = p[r - 2][c - 1];
                }
            }
            for r in 0..n {
                for c in 0..n {
                    set(r, c, p[r][c]);
                }
            }
        }
        D135_PRED => {
            // Edge running from the bottom-left pixel up to the above-left
            // corner and along the above row: E[n] is the corner.
            let mut edge = [0u8; 65];
            for i in 0..n {
                edge[n - 1 - i] = left[i];
                edge[n + 1 + i] = a(i as isize);
            }
            edge[n] = a(-1);
            for r in 0..n {
                for c in 0..n {
                    let k = n + c - r;
                    set(r, c, avg3(edge[k - 1], edge[k], edge[k + 1]));
                }
            }
        }
        D153_PRED => {
            let mut p = [[0u8; 32]; 32];
            p[0][0] = avg2(a(-1), left[0]);
            for r in 1..n {
                p[r][0] = avg2(left[r - 1], left[r]);
            }
            p[0][1] = avg3(left[0], a(-1), a(0));
            p[1][1] = avg3(a(-1), left[0], left[1]);
            for r in 2..n {
                p[r][1] = avg3(left[r - 2], left[r - 1], left[r]);
            }
            for c in 0..n - 2 {
                p[0][c + 2] = avg3(a(c as isize - 1), a(c as isize), a(c as isize + 1));
            }
            for r in 1..n {
                for c in 0..n - 2 {
                    p[r][c + 2] = p[r - 1][c];
                }
            }
            for r in 0..n {
                for c in 0..n {
                    set(r, c, p[r][c]);
                }
            }
        }
        TM_PRED => {
            for r in 0..n {
                for c in 0..n {
                    let v = i16::from(left[r]) + i16::from(a(c as isize)) - i16::from(a(-1));
                    set(r, c, v.clamp(0, 255) as u8);
                }
            }
        }
        _ => {
            // DC_PRED (and any out-of-range value, which the mode trees
            // cannot produce).
            debug_assert!(mode == DC_PRED);
            let sum_above: u32 = (0..n).map(|c| u32::from(a(c as isize))).sum();
            let sum_left: u32 = left[..n].iter().map(|&v| u32::from(v)).sum();
            let shift = n.trailing_zeros();
            let v = match (e.have_above, e.have_left) {
                (true, true) => (sum_above + sum_left + n as u32) >> (shift + 1),
                (true, false) => (sum_above + (n as u32 >> 1)) >> shift,
                (false, true) => (sum_left + (n as u32 >> 1)) >> shift,
                (false, false) => 128,
            };
            pred[..n * n].fill(v as u8);
        }
    }
    for r in 0..n {
        plane[(y + r) * stride + x..(y + r) * stride + x + n].copy_from_slice(&pred[r * n..r * n + n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16x16 plane whose row 3 and column 3 hold known edge pixels, with
    /// the 4x4 block at (4, 4) to predict... but placed at (4, 4) so that
    /// above is row 3 and left is column 3.
    fn plane_with_edges(above: &[u8], left: &[u8], corner: u8) -> Vec<u8> {
        let mut p = vec![0u8; 16 * 16];
        for (i, &v) in above.iter().enumerate() {
            p[3 * 16 + 4 + i] = v;
        }
        for (i, &v) in left.iter().enumerate() {
            p[(4 + i) * 16 + 3] = v;
        }
        p[3 * 16 + 3] = corner;
        p
    }

    fn edges(have_above: bool, have_left: bool, have_right: bool) -> Edges {
        Edges { x: 4, y: 4, have_above, have_left, have_right, max_x: 15, max_y: 15 }
    }

    fn block(p: &[u8]) -> [[u8; 4]; 4] {
        let mut b = [[0; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                b[r][c] = p[(4 + r) * 16 + 4 + c];
            }
        }
        b
    }

    const A: [u8; 8] = [10, 20, 30, 40, 50, 60, 70, 80];
    const L: [u8; 4] = [15, 25, 35, 45];
    const X: u8 = 5;

    fn run(mode: u8) -> [[u8; 4]; 4] {
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(true, true, true), 0, mode);
        block(&p)
    }

    #[test]
    fn simple_modes() {
        assert_eq!(run(V_PRED), [[10, 20, 30, 40]; 4]);
        assert_eq!(run(H_PRED), [[15; 4], [25; 4], [35; 4], [45; 4]]);
        // DC: (100 + 120 + 4) >> 3 = 28.
        assert_eq!(run(DC_PRED), [[28; 4]; 4]);
        // TM: left + above - corner.
        assert_eq!(run(TM_PRED)[1], [30, 40, 50, 60]);
    }

    #[test]
    fn directional_modes_follow_the_formulas() {
        // D45: avg3 along the above row, last pixel of the extended row
        // in the bottom-right corner.
        let d45 = run(D45_PRED);
        assert_eq!(d45[0], [20, 30, 40, 50]);
        assert_eq!(d45[3][3], 80);
        assert_eq!(d45[2][3], avg3(60, 70, 80));
        // D63: alternating avg2/avg3 rows shifting by one every two rows.
        let d63 = run(D63_PRED);
        assert_eq!(d63[0], [15, 25, 35, 45]);
        assert_eq!(d63[1], [20, 30, 40, 50]);
        assert_eq!(d63[2], [25, 35, 45, 55]);
        // D135: diagonal down-right through the corner.
        let d135 = run(D135_PRED);
        assert_eq!(d135[0][0], avg3(15, 5, 10));
        assert_eq!(d135[1][1], d135[0][0]);
        assert_eq!(d135[0][1], avg3(5, 10, 20));
        assert_eq!(d135[1][0], avg3(5, 15, 25));
        assert_eq!(d135[3][0], avg3(25, 35, 45));
        // D117
        let d117 = run(D117_PRED);
        assert_eq!(d117[0], [avg2(5, 10), 15, 25, 35]);
        assert_eq!(d117[1][0], avg3(15, 5, 10));
        assert_eq!(d117[2][0], avg3(5, 15, 25));
        assert_eq!(d117[3][0], avg3(15, 25, 35));
        assert_eq!(d117[2][1], d117[0][0]);
        // D153
        let d153 = run(D153_PRED);
        assert_eq!(d153[0][0], avg2(5, 15));
        assert_eq!(d153[0][1], avg3(15, 5, 10));
        assert_eq!(d153[0][2], avg3(5, 10, 20));
        assert_eq!(d153[1][0], avg2(15, 25));
        assert_eq!(d153[1][2], d153[0][0]);
        // D207: up-right along the left column.
        let d207 = run(D207_PRED);
        assert_eq!(d207[0][0], avg2(15, 25));
        assert_eq!(d207[0][1], avg3(15, 25, 35));
        assert_eq!(d207[3], [45; 4]);
        assert_eq!(d207[2][1], avg3(35, 45, 45));
        assert_eq!(d207[0][2], d207[1][0]);
    }

    #[test]
    fn unavailable_edges_use_fixed_values() {
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(false, false, false), 0, DC_PRED);
        assert_eq!(block(&p), [[128; 4]; 4]);
        predict(&mut p, 16, &edges(false, true, false), 0, V_PRED);
        assert_eq!(block(&p), [[127; 4]; 4]);
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(true, false, false), 0, H_PRED);
        assert_eq!(block(&p), [[129; 4]; 4]);
        // TM without left: 129 + above - 129 (corner is 129 when only the
        // above row exists).
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(true, false, false), 0, TM_PRED);
        assert_eq!(block(&p)[0], [10, 20, 30, 40]);
        // DC with only the above row.
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(true, false, false), 0, DC_PRED);
        assert_eq!(block(&p), [[25; 4]; 4]);
    }

    #[test]
    fn above_right_is_replicated_without_have_right_and_clamped_at_max_x() {
        let mut p = plane_with_edges(&A, &L, X);
        predict(&mut p, 16, &edges(true, true, false), 0, D45_PRED);
        // Without above-right, aboveRow[4..8] = 40.
        assert_eq!(block(&p)[3][3], 40);
        let mut p = plane_with_edges(&A, &L, X);
        let mut e = edges(true, true, true);
        e.max_x = 9; // only columns 4..=9 exist: aboveRow[6..8] = 60.
        predict(&mut p, 16, &e, 0, D45_PRED);
        assert_eq!(block(&p)[3][3], 60);
        // Left column clamped at max_y.
        let mut p = plane_with_edges(&A, &L, X);
        let mut e = edges(true, true, true);
        e.max_y = 5; // rows 4 and 5 exist
        predict(&mut p, 16, &e, 0, H_PRED);
        assert_eq!(block(&p)[3], [25; 4]);
    }

    #[test]
    fn large_blocks_fill_every_pixel() {
        for tx in 0..4u8 {
            let n = 4usize << tx;
            for mode in 0..10u8 {
                let stride = 80;
                let mut p: Vec<u8> = (0..stride * 80).map(|i| (i * 7 % 251) as u8).collect();
                let e = Edges { x: 8, y: 8, have_above: true, have_left: true, have_right: true, max_x: 79, max_y: 79 };
                predict(&mut p, stride, &e, tx, mode);
                // DC of a block is the rounded mean of its edges.
                if mode == DC_PRED {
                    let mut sum = 0u32;
                    for i in 0..n {
                        sum += u32::from(((7 * stride + 8 + i) * 7 % 251) as u8);
                        sum += u32::from((((8 + i) * stride + 7) * 7 % 251) as u8);
                    }
                    let expect = ((sum + n as u32) / (2 * n as u32)) as u8;
                    assert!(p[8 * stride + 8..8 * stride + 8 + n].iter().all(|&v| v == expect));
                }
            }
        }
    }
}
