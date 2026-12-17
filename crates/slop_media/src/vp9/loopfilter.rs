//! The in-loop deblocking filter (VP9 specification section 8.8).
//!
//! The filter runs superblock by superblock in raster order. Inside a
//! superblock each plane is filtered in two passes: first every vertical
//! edge (left to right), then every horizontal edge (top to bottom). The
//! order matters because neighbouring edges share pixels, and it is the
//! order the specification (and every conforming decoder) uses.
//!
//! An edge is filtered when it is the edge of a prediction block or of a
//! transform block (the latter not for skipped inter blocks), it is not on
//! the picture border, and the block on its right/lower side has a nonzero
//! filter level. The filter length follows that block's transform size:
//! 4 taps for 4x4 (8 on 32-pixel boundaries), 8 for 8x8 and 16 for larger
//! transforms (8 for chroma blocks cut by the frame edge).

use super::decode::{FrameBuffer, ModeInfo};

/// Per-level thresholds (the limit computation of section 8.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Thresholds {
    limit: i32,
    blimit: i32,
    hev: i32,
}

fn thresholds(level: u8, sharpness: u8) -> Thresholds {
    let level = i32::from(level);
    let sharpness = i32::from(sharpness);
    let shift = i32::from(sharpness > 0) + i32::from(sharpness > 4);
    let mut limit = level >> shift;
    if sharpness > 0 && limit > 9 - sharpness {
        limit = 9 - sharpness;
    }
    limit = limit.max(1);
    Thresholds { limit, blimit: 2 * (level + 2) + limit, hev: level >> 4 }
}

/// Filters the whole frame in place.
pub(crate) fn filter_frame(
    frame: &mut FrameBuffer,
    mi: &[ModeInfo],
    mi_rows: usize,
    mi_cols: usize,
    frame_level: u8,
    sharpness: u8,
) {
    if frame_level == 0 {
        return;
    }
    let mut table = [Thresholds::default(); 64];
    for (level, t) in table.iter_mut().enumerate() {
        *t = thresholds(level as u8, sharpness);
    }
    let ctx = Ctx { mi, mi_rows, mi_cols, table: &table };
    for sb_row in (0..mi_rows).step_by(8) {
        for sb_col in (0..mi_cols).step_by(8) {
            for plane in 0..3 {
                let stride = frame.strides[plane];
                let buf = &mut frame.planes[plane];
                ctx.filter_superblock(buf, stride, plane, sb_row, sb_col, true);
                ctx.filter_superblock(buf, stride, plane, sb_row, sb_col, false);
            }
        }
    }
}

struct Ctx<'a> {
    mi: &'a [ModeInfo],
    mi_rows: usize,
    mi_cols: usize,
    table: &'a [Thresholds; 64],
}

impl Ctx<'_> {
    /// One pass (`vertical` edges or horizontal ones) over one plane of a
    /// superblock.
    fn filter_superblock(&self, buf: &mut [u8], stride: usize, plane: usize, sb_row: usize, sb_col: usize, vertical: bool) {
        let ss = usize::from(plane > 0);
        let blocks = 8 >> ss;
        // Extent of the decoded area of this plane, in pixels.
        let plane_w = (self.mi_cols * 8) >> ss;
        let plane_h = (self.mi_rows * 8) >> ss;
        for r in 0..blocks {
            for c in 0..blocks {
                let my = sb_row + (r << ss);
                let mx = sb_col + (c << ss);
                if my >= self.mi_rows || mx >= self.mi_cols {
                    continue;
                }
                // The block on the right/lower side of the edges owns them.
                let m = &self.mi[my * self.mi_cols + mx];
                if m.filter_level == 0 {
                    continue;
                }
                let t = &self.table[usize::from(m.filter_level & 63)];
                let tx = if plane == 0 { m.tx_size } else { m.uv_tx_size() };
                let skip_inter = m.skip && m.is_inter;
                let x = (mx * 8) >> ss;
                let y = (my * 8) >> ss;
                // Position across the edge, whether it starts a block, the
                // last mode info unit along that axis.
                let (pos, block_edge, last_unit, extent) = if vertical {
                    (x, m.col_offset == 0, mx + 1 >= self.mi_cols, plane_w)
                } else {
                    (y, m.row_offset == 0, my + 1 >= self.mi_rows, plane_h)
                };
                let tx_edge = pos % (4 << tx) == 0;
                if pos > 0 && (block_edge || (!skip_inter && tx_edge)) {
                    let mut size = match tx {
                        0 => 4,
                        1 => 8,
                        _ => 16,
                    };
                    if size == 4 && pos % 32 == 0 {
                        // At least an 8-tap filter on every 32-pixel line.
                        size = 8;
                    }
                    if plane > 0 && size == 16 && last_unit {
                        // A chroma block cut in half by the frame edge has
                        // only 4 pixels on the inside: use the 8-tap one.
                        size = 8;
                    }
                    filter_edge(buf, stride, x, y, vertical, size, t);
                }
                // Inner edge of a 4x4 transform, 4 pixels in. A chroma
                // block cut in half by the right frame edge (odd number of
                // 8x8 columns) has no inner edges in either direction: the
                // reference decoder removes that column from its inner 4x4
                // edge mask, which both passes share.
                let half_column = plane > 0 && mx + 1 >= self.mi_cols;
                if tx == 0 && !skip_inter && pos + 4 < extent && !half_column {
                    let (ex, ey) = if vertical { (x + 4, y) } else { (x, y + 4) };
                    filter_edge(buf, stride, ex, ey, vertical, 4, t);
                }
            }
        }
    }
}

/// Filters the 8 pixel lines crossing an edge that starts at `(x, y)`:
/// a vertical edge between columns `x - 1` and `x`, or a horizontal one
/// between rows `y - 1` and `y`.
fn filter_edge(buf: &mut [u8], stride: usize, x: usize, y: usize, vertical: bool, size: u8, t: &Thresholds) {
    let (across, along) = if vertical { (1, stride) } else { (stride, 1) };
    for i in 0..8 {
        let q0 = y * stride + x + i * along;
        // px[k] for k = 0..16 holds p7..p0 then q0..q7.
        let mut px = [0i32; 16];
        let reach = if size == 16 { 8 } else { 4 };
        for k in 0..reach {
            px[7 - k] = i32::from(buf[q0 - (k + 1) * across]);
            px[8 + k] = i32::from(buf[q0 + k * across]);
        }
        if !filter_line(&mut px, size, t) {
            continue;
        }
        for k in 0..reach {
            buf[q0 - (k + 1) * across] = px[7 - k] as u8;
            buf[q0 + k * across] = px[8 + k] as u8;
        }
    }
}

/// Applies the filter to one line `p7..p0 q0..q7` (indices 0..16, the edge
/// between 7 and 8). Returns whether any pixel changed.
fn filter_line(px: &mut [i32; 16], size: u8, t: &Thresholds) -> bool {
    let p = |k: usize| px[7 - k];
    let q = |k: usize| px[8 + k];
    // filter_mask: only filter where the edge looks like a blocking
    // artifact rather than real detail.
    let limit = t.limit;
    if (p(3) - p(2)).abs() > limit
        || (p(2) - p(1)).abs() > limit
        || (p(1) - p(0)).abs() > limit
        || (q(1) - q(0)).abs() > limit
        || (q(2) - q(1)).abs() > limit
        || (q(3) - q(2)).abs() > limit
        || (p(0) - q(0)).abs() * 2 + (p(1) - q(1)).abs() / 2 > t.blimit
    {
        return false;
    }
    let flat = size >= 8 && (1..4).all(|k| (p(k) - p(0)).abs() <= 1 && (q(k) - q(0)).abs() <= 1);
    let flat2 = size == 16 && flat && (4..8).all(|k| (p(k) - p(0)).abs() <= 1 && (q(k) - q(0)).abs() <= 1);
    if flat2 {
        // 15-tap filter over p6..q6.
        wide_filter(px, 0, 16, 4);
    } else if flat {
        // 7-tap filter over p2..q2 (indices 5..11 of p3..q3 = 4..12).
        wide_filter(px, 4, 8, 3);
    } else {
        filter4(px, t.hev);
    }
    true
}

/// The smoothing filters of the 8- and 16-wide modes: each output pixel
/// is the rounded average of a window of `2 * half_taps + 1` pixels with
/// itself counted twice, the window clamped to the line `start..start+len`.
fn wide_filter(px: &mut [i32; 16], start: usize, len: usize, shift: u32) {
    let src = *px;
    let half = (1usize << shift) / 2 - 1; // 3 for the 7-tap, 7 for the 15-tap
    for i in start + 1..start + len - 1 {
        let mut sum = src[i];
        for k in 0..=2 * half {
            let j = (i + k).saturating_sub(half).clamp(start, start + len - 1);
            sum += src[j];
        }
        px[i] = (sum + (1 << (shift - 1))) >> shift;
    }
}

/// The narrow filter (`filter4`): adjusts p1, p0, q0, q1, the outer pair
/// only when the edge is not "high variance".
fn filter4(px: &mut [i32; 16], hev_thresh: i32) {
    let clamp = |v: i32| v.clamp(-128, 127);
    let ps1 = px[6] - 128;
    let ps0 = px[7] - 128;
    let qs0 = px[8] - 128;
    let qs1 = px[9] - 128;
    let hev = (px[6] - px[7]).abs() > hev_thresh || (px[9] - px[8]).abs() > hev_thresh;
    let mut filter = if hev { clamp(ps1 - qs1) } else { 0 };
    filter = clamp(filter + 3 * (qs0 - ps0));
    let filter1 = clamp(filter + 4) >> 3;
    let filter2 = clamp(filter + 3) >> 3;
    px[8] = clamp(qs0 - filter1) + 128;
    px[7] = clamp(ps0 + filter2) + 128;
    if !hev {
        let f = (filter1 + 1) >> 1;
        px[9] = clamp(qs1 - f) + 128;
        px[6] = clamp(ps1 + f) + 128;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_follow_sharpness() {
        assert_eq!(thresholds(0, 0), Thresholds { limit: 1, blimit: 5, hev: 0 });
        assert_eq!(thresholds(32, 0), Thresholds { limit: 32, blimit: 100, hev: 2 });
        // Sharpness 3 halves the limit and caps it at 6.
        assert_eq!(thresholds(32, 3), Thresholds { limit: 6, blimit: 74, hev: 2 });
        // Sharpness 5 quarters it and caps at 4.
        assert_eq!(thresholds(10, 5), Thresholds { limit: 2, blimit: 26, hev: 0 });
    }

    fn line(p: [i32; 8], q: [i32; 8]) -> [i32; 16] {
        // p is given as p0..p7, stored reversed.
        let mut l = [0; 16];
        for k in 0..8 {
            l[7 - k] = p[k];
            l[8 + k] = q[k];
        }
        l
    }

    #[test]
    fn seven_tap_filter_matches_its_formula() {
        // A small step on an otherwise flat line: flat, so the 7-tap
        // filter applies. p3..p0 = 10, q0..q3 = 11.
        let mut l = line([10; 8], [11; 8]);
        let t = thresholds(20, 0);
        assert!(filter_line(&mut l, 8, &t));
        // op2 = Round2(3*p3 + 2*p2 + p1 + p0 + q0, 3) = (30+20+10+10+11+4)>>3
        assert_eq!(l[5], (30 + 20 + 10 + 10 + 11 + 4) >> 3);
        // oq0 = Round2(p2 + p1 + p0 + 2*q0 + q1 + q2 + q3, 3)
        assert_eq!(l[8], (10 + 10 + 10 + 22 + 11 + 11 + 11 + 4) >> 3);
        // Pixels beyond p2/q2 are untouched.
        assert_eq!(l[4], 10);
        assert_eq!(l[11], 11);
    }

    #[test]
    fn fifteen_tap_filter_matches_its_formula() {
        let mut l = line([20; 8], [21; 8]);
        let t = thresholds(40, 0);
        assert!(filter_line(&mut l, 16, &t));
        // op6 = Round2(7*p7 + 2*p6 + p5 + p4 + p3 + p2 + p1 + p0 + q0, 4)
        assert_eq!(l[1], (7 * 20 + 2 * 20 + 6 * 20 + 21 + 8) >> 4);
        // oq0 = Round2(p6..p0 + 2*q0 + q1..q7, 4)
        assert_eq!(l[8], (7 * 20 + 2 * 21 + 7 * 21 + 8) >> 4);
        assert_eq!(l[0], 20);
        assert_eq!(l[15], 21);
    }

    #[test]
    fn narrow_filter_matches_its_formula() {
        // Not flat (p1 differs from p0 by 2), no high variance.
        let mut l = line([50, 52, 52, 52, 0, 0, 0, 0], [60, 58, 58, 58, 0, 0, 0, 0]);
        // Level 40: hev threshold 2, so |p1 - p0| = 2 is not "high".
        let t = thresholds(40, 0);
        assert!(filter_line(&mut l, 8, &t));
        // filter = 3 * (q0 - p0) = 30; filter1 = (30+4)>>3 = 4,
        // filter2 = (30+3)>>3 = 4; outer = (4+1)>>1 = 2.
        assert_eq!((l[6], l[7], l[8], l[9]), (54, 54, 56, 56));
    }

    #[test]
    fn real_edges_are_left_alone() {
        // A large step is texture, not a blocking artifact.
        let mut l = line([10; 8], [200; 8]);
        let before = l;
        assert!(!filter_line(&mut l, 16, &thresholds(63, 0)));
        assert_eq!(l, before);
    }

    #[test]
    fn frame_filter_smooths_a_block_boundary() {
        // Two 8x8 blocks side by side with 4x4 transforms and a step of 2
        // at x = 8: the vertical edge is filtered, x = 4 and 12 too.
        let mut frame = FrameBuffer::new(1, 1);
        let stride = frame.strides[0];
        for y in 0..64 {
            for x in 0..64 {
                frame.planes[0][y * stride + x] = if x < 8 { 100 } else { 102 };
            }
        }
        let block = ModeInfo { sb_size: 3, filter_level: 10, ..Default::default() };
        let mi = vec![block; 2];
        filter_frame(&mut frame, &mi, 1, 2, 10, 0);
        // The edge at x = 8 sits on neither the frame border nor a 32-pixel
        // line, so the 4-tap filter runs: filter = 3 * 2 = 6 -> filter1 =
        // 1, filter2 = 1, outer adjustment 1.
        let row: Vec<u8> = frame.planes[0][..16].to_vec();
        assert_eq!(&row[5..11], &[100, 101, 101, 101, 101, 102]);
        // Rows past the decoded height (8) are untouched.
        assert_eq!(frame.planes[0][8 * stride + 7], 100);
    }
}
