//! In-loop filters of intra pictures: deblocking (H.265 8.7.2) and sample
//! adaptive offset (8.7.3).

use super::decode::{EDGE_H, EDGE_V, Frame, NO_FILTER, chroma_qp_table};
use super::params::{Pps, Sps};

/// β′ (Table 8-12) for Q = 0..51.
const BETA: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24,
    26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];

/// tC′ (Table 8-12) for Q = 0..53.
const TC: [u8; 54] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4,
    4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11, 13, 14, 16, 18, 20, 22, 24,
];

impl Frame {
    fn qp_at(&self, xl: usize, yl: usize) -> i32 {
        i32::from(self.qp[(yl >> 2) * self.w4 + (xl >> 2)] as i8)
    }

    fn no_filter_at(&self, xl: usize, yl: usize) -> bool {
        self.any_no_filter && self.flags[(yl >> 2) * self.w4 + (xl >> 2)] & NO_FILTER != 0
    }

    /// Slice header of the slice containing luma sample (xl, yl).
    fn slice_at(&self, xl: usize, yl: usize) -> Option<&super::slice::SliceHeader> {
        let rs = (yl >> self.ctb_log2) * self.w_ctb + (xl >> self.ctb_log2);
        self.slices.get(self.ctb_slice[rs] as usize)
    }
}

/// Filters one luma edge segment of four lines (8.7.2.5.3, 8.7.2.5.6,
/// 8.7.2.5.7). `q0` is the index of q0 on the first line, `across` the
/// step from q0 to q1, `along` the step between lines.
#[allow(clippy::too_many_arguments)]
fn luma_segment(
    p: &mut [u16],
    q0: usize,
    across: usize,
    along: usize,
    beta: i32,
    tc: i32,
    no_p: bool,
    no_q: bool,
    max: i32,
) {
    let s = |p: &[u16], line: usize, i: isize| -> i32 {
        i32::from(p[(q0 as isize + (line * along) as isize + i * across as isize) as usize])
    };
    let dp0 = (s(p, 0, -3) - 2 * s(p, 0, -2) + s(p, 0, -1)).abs();
    let dp3 = (s(p, 3, -3) - 2 * s(p, 3, -2) + s(p, 3, -1)).abs();
    let dq0 = (s(p, 0, 2) - 2 * s(p, 0, 1) + s(p, 0, 0)).abs();
    let dq3 = (s(p, 3, 2) - 2 * s(p, 3, 1) + s(p, 3, 0)).abs();
    let dpq0 = dp0 + dq0;
    let dpq3 = dp3 + dq3;
    let dp = dp0 + dp3;
    let dq = dq0 + dq3;
    let d = dpq0 + dpq3;
    if d >= beta {
        return;
    }
    let strong_line = |p: &[u16], line: usize, dpq: i32| -> bool {
        let p0 = s(p, line, -1);
        let p3 = s(p, line, -4);
        let q0 = s(p, line, 0);
        let q3 = s(p, line, 3);
        2 * dpq < (beta >> 2) && (p3 - p0).abs() + (q0 - q3).abs() < (beta >> 3) && (p0 - q0).abs() < ((5 * tc + 1) >> 1)
    };
    let strong = strong_line(p, 0, dpq0) && strong_line(p, 3, dpq3);
    let de_p = dp < ((beta + (beta >> 1)) >> 3);
    let de_q = dq < ((beta + (beta >> 1)) >> 3);
    for line in 0..4 {
        let base = q0 + line * along;
        let at = |i: isize| (base as isize + i * across as isize) as usize;
        let (p0, p1, p2, p3) = (i32::from(p[at(-1)]), i32::from(p[at(-2)]), i32::from(p[at(-3)]), i32::from(p[at(-4)]));
        let (q0v, q1, q2, q3) = (i32::from(p[at(0)]), i32::from(p[at(1)]), i32::from(p[at(2)]), i32::from(p[at(3)]));
        if strong {
            let t2 = 2 * tc;
            if !no_p {
                p[at(-1)] = ((p2 + 2 * p1 + 2 * p0 + 2 * q0v + q1 + 4) >> 3).clamp(p0 - t2, p0 + t2) as u16;
                p[at(-2)] = ((p2 + p1 + p0 + q0v + 2) >> 2).clamp(p1 - t2, p1 + t2) as u16;
                p[at(-3)] = ((2 * p3 + 3 * p2 + p1 + p0 + q0v + 4) >> 3).clamp(p2 - t2, p2 + t2) as u16;
            }
            if !no_q {
                p[at(0)] = ((p1 + 2 * p0 + 2 * q0v + 2 * q1 + q2 + 4) >> 3).clamp(q0v - t2, q0v + t2) as u16;
                p[at(1)] = ((p0 + q0v + q1 + q2 + 2) >> 2).clamp(q1 - t2, q1 + t2) as u16;
                p[at(2)] = ((p0 + q0v + q1 + 3 * q2 + 2 * q3 + 4) >> 3).clamp(q2 - t2, q2 + t2) as u16;
            }
        } else {
            let mut delta = (9 * (q0v - p0) - 3 * (q1 - p1) + 8) >> 4;
            if delta.abs() >= tc * 10 {
                continue;
            }
            delta = delta.clamp(-tc, tc);
            if !no_p {
                p[at(-1)] = (p0 + delta).clamp(0, max) as u16;
            }
            if !no_q {
                p[at(0)] = (q0v - delta).clamp(0, max) as u16;
            }
            let half = tc >> 1;
            if de_p && !no_p {
                let dp = ((((p2 + p0 + 1) >> 1) - p1 + delta) >> 1).clamp(-half, half);
                p[at(-2)] = (p1 + dp).clamp(0, max) as u16;
            }
            if de_q && !no_q {
                let dq = ((((q2 + q0v + 1) >> 1) - q1 - delta) >> 1).clamp(-half, half);
                p[at(1)] = (q1 + dq).clamp(0, max) as u16;
            }
        }
    }
}

/// Deblocking of the whole picture: vertical edges, then horizontal ones.
pub(super) fn deblock(f: &mut Frame, sps: &Sps, pps: &Pps) {
    let (w, h) = (f.width[0], f.height[0]);
    let bd = sps.bit_depth_y;
    let max = (1i32 << bd) - 1;
    for vertical in [true, false] {
        let mut planes = std::mem::take(&mut f.planes);
        let edge = if vertical { EDGE_V } else { EDGE_H };
        // Luma.
        for by in 0..f.h4 {
            for bx in 0..f.w4 {
                if f.flags[by * f.w4 + bx] & edge == 0 {
                    continue;
                }
                let (x, y) = (bx * 4, by * 4);
                if y + 4 > h || x + 4 > w {
                    continue;
                }
                let (xp, yp) = if vertical { (x - 1, y) } else { (x, y - 1) };
                let Some(sh) = f.slice_at(x, y) else { continue };
                let qpl = (f.qp_at(x, y) + f.qp_at(xp, yp) + 1) >> 1;
                let scale = 1 << (bd - 8);
                let beta = i32::from(BETA[(qpl + 2 * sh.beta_offset_div2).clamp(0, 51) as usize]) * scale;
                let tc = i32::from(TC[(qpl + 2 + 2 * sh.tc_offset_div2).clamp(0, 53) as usize]) * scale;
                let (across, along) = if vertical { (1, w) } else { (w, 1) };
                luma_segment(
                    &mut planes[0],
                    y * w + x,
                    across,
                    along,
                    beta,
                    tc,
                    f.no_filter_at(xp, yp),
                    f.no_filter_at(x, y),
                    max,
                );
            }
        }
        // Chroma: edges on the 8x8 chroma grid, four lines at a time.
        if sps.chroma_array_type != 0 {
            let (sw, shc) = (sps.sub_width as usize, sps.sub_height as usize);
            let (cw, ch) = (f.width[1], f.height[1]);
            let bdc = sps.bit_depth_c;
            let maxc = (1i32 << bdc) - 1;
            let (step_x, step_y) = if vertical { (8, 4) } else { (4, 8) };
            for c in 1..3 {
                let pic_offset = if c == 1 { pps.cb_qp_offset } else { pps.cr_qp_offset };
                let mut yc = if vertical { 0 } else { 8 };
                while yc < ch {
                    let mut xc = if vertical { 8 } else { 0 };
                    while xc < cw {
                        let (xl, yl) = (xc * sw, yc * shc);
                        if f.flags[(yl >> 2) * f.w4 + (xl >> 2)] & edge != 0 {
                            let (xpl, ypl) = if vertical { (xl - 1, yl) } else { (xl, yl - 1) };
                            if let Some(sh) = f.slice_at(xl, yl) {
                                let qpi = ((f.qp_at(xl, yl) + f.qp_at(xpl, ypl) + 1) >> 1) + pic_offset;
                                let qpc = if sps.chroma_array_type == 1 { chroma_qp_table(qpi) } else { qpi.min(51) };
                                let tc = i32::from(TC[(qpc + 2 + 2 * sh.tc_offset_div2).clamp(0, 53) as usize])
                                    * (1 << (bdc - 8));
                                let no_p = f.no_filter_at(xpl, ypl);
                                let no_q = f.no_filter_at(xl, yl);
                                let plane = &mut planes[c];
                                let lines = if vertical { (ch - yc).min(4) } else { (cw - xc).min(4) };
                                for k in 0..lines {
                                    let (qi, across) = if vertical {
                                        ((yc + k) * cw + xc, 1)
                                    } else {
                                        (yc * cw + xc + k, cw)
                                    };
                                    let p0 = i32::from(plane[qi - across]);
                                    let p1 = i32::from(plane[qi - 2 * across]);
                                    let q0 = i32::from(plane[qi]);
                                    let q1 = i32::from(plane[qi + across]);
                                    let delta = ((((q0 - p0) << 2) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
                                    if !no_p {
                                        plane[qi - across] = (p0 + delta).clamp(0, maxc) as u16;
                                    }
                                    if !no_q {
                                        plane[qi] = (q0 - delta).clamp(0, maxc) as u16;
                                    }
                                }
                            }
                        }
                        xc += step_x;
                    }
                    yc += step_y;
                }
            }
        }
        f.planes = planes;
    }
}

/// Sample adaptive offset (8.7.3) of the whole (deblocked) picture.
pub(super) fn sao(f: &mut Frame, sps: &Sps, pps: &Pps) {
    let ncomp = if sps.chroma_array_type == 0 { 1 } else { 3 };
    let n_ctb = f.w_ctb * f.h_ctb;
    for c in 0..ncomp {
        if !f.sao.iter().any(|s| s.kind[c] != 0) {
            continue;
        }
        let (sw, sh) = if c == 0 { (1, 1) } else { (sps.sub_width as usize, sps.sub_height as usize) };
        let bd = if c == 0 { sps.bit_depth_y } else { sps.bit_depth_c };
        let max = (1i32 << bd) - 1;
        let (pw, ph) = (f.width[c], f.height[c]);
        let src = f.planes[c].clone();
        let mut dst = std::mem::take(&mut f.planes[c]);
        let ctb = 1usize << f.ctb_log2;
        let (cw, chh) = (ctb / sw, ctb / sh);
        for rs in 0..n_ctb {
            let s = f.sao[rs];
            if s.kind[c] == 0 || f.ctb_slice[rs] == u16::MAX {
                continue;
            }
            let (rx, ry) = (rs % f.w_ctb, rs / f.w_ctb);
            let (x0, y0) = (rx * cw, ry * chh);
            let (x1, y1) = ((x0 + cw).min(pw), (y0 + chh).min(ph));
            let offs = s.offsets[c];
            let skip_at = |x: usize, y: usize| f.no_filter_at(x * sw, y * sh);
            if s.kind[c] == 1 {
                let mut table = [0i32; 32];
                for k in 0..4 {
                    table[(k + s.pos_or_class[c] as usize) & 31] = offs[k];
                }
                let shift = bd - 5;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let v = i32::from(src[y * pw + x]);
                        let o = table[(v >> shift) as usize & 31];
                        if o != 0 && !skip_at(x, y) {
                            dst[y * pw + x] = (v + o).clamp(0, max) as u16;
                        }
                    }
                }
                continue;
            }
            // Edge offset: which of the eight neighbouring CTBs may be used.
            let mut nb_ok = [[true; 3]; 3];
            let cur_slice = f.ctb_slice[rs];
            for dy in 0..3 {
                for dx in 0..3 {
                    let (nx, ny) = (rx as isize + dx as isize - 1, ry as isize + dy as isize - 1);
                    if nx < 0 || ny < 0 || nx as usize >= f.w_ctb || ny as usize >= f.h_ctb {
                        nb_ok[dy][dx] = false;
                        continue;
                    }
                    let nrs = ny as usize * f.w_ctb + nx as usize;
                    let ns = f.ctb_slice[nrs];
                    if ns == u16::MAX {
                        continue;
                    }
                    if ns != cur_slice {
                        // The slice decoded later decides.
                        let later = ns.max(cur_slice) as usize;
                        if !f.slices[later].loop_filter_across_slices {
                            nb_ok[dy][dx] = false;
                        }
                    }
                    if !pps.loop_filter_across_tiles && f.tile_of_rs[nrs] != f.tile_of_rs[rs] {
                        nb_ok[dy][dx] = false;
                    }
                }
            }
            let (hx, hy): ([isize; 2], [isize; 2]) = match s.pos_or_class[c] {
                0 => ([-1, 1], [0, 0]),
                1 => ([0, 0], [-1, 1]),
                2 => ([-1, 1], [-1, 1]),
                _ => ([1, -1], [-1, 1]),
            };
            let region = |v: isize, lo: usize, hi: usize| -> usize {
                if v < lo as isize {
                    0
                } else if v >= hi as isize {
                    2
                } else {
                    1
                }
            };
            for y in y0..y1 {
                for x in x0..x1 {
                    let mut ok = true;
                    let mut nbv = [0i32; 2];
                    for k in 0..2 {
                        let (nx, ny) = (x as isize + hx[k], y as isize + hy[k]);
                        if nx < 0 || ny < 0 || nx as usize >= pw || ny as usize >= ph {
                            ok = false;
                            break;
                        }
                        if !nb_ok[region(ny, y0, y0 + chh)][region(nx, x0, x0 + cw)] {
                            ok = false;
                            break;
                        }
                        nbv[k] = i32::from(src[ny as usize * pw + nx as usize]);
                    }
                    if !ok || skip_at(x, y) {
                        continue;
                    }
                    let v = i32::from(src[y * pw + x]);
                    let edge = 2 + (v - nbv[0]).signum() + (v - nbv[1]).signum();
                    let o = match edge {
                        0 => offs[0],
                        1 => offs[1],
                        3 => offs[2],
                        4 => offs[3],
                        _ => 0,
                    };
                    if o != 0 {
                        dst[y * pw + x] = (v + o).clamp(0, max) as u16;
                    }
                }
            }
        }
        f.planes[c] = dst;
    }
}
