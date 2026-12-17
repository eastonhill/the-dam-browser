//! Prediction (7.11): intra prediction with its edge filters, filter intra,
//! chroma from luma, palette, and intra block copy with the motion vector
//! search it needs (7.10.2).

use super::bits::SymbolDecoder;
use super::cdf::Cdfs;
use super::decode::*;
use super::tables::*;

const O: usize = 16;
const EDGE: usize = 2 * 128 + 2 * O;

#[inline]
fn round2(x: i32, n: u32) -> i32 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

#[inline]
fn round2_signed(x: i32, n: u32) -> i32 {
    if x >= 0 { round2(x, n) } else { -round2(-x, n) }
}

fn sm_weights(log2: usize) -> &'static [u8] {
    match log2 {
        2 => &SM_WEIGHTS_TX_4X4,
        3 => &SM_WEIGHTS_TX_8X8,
        4 => &SM_WEIGHTS_TX_16X16,
        5 => &SM_WEIGHTS_TX_32X32,
        _ => &SM_WEIGHTS_TX_64X64,
    }
}

fn is_smooth_mode(m: u8) -> bool {
    m == SMOOTH_PRED || m == SMOOTH_V_PRED || m == SMOOTH_H_PRED
}

/// get_filter_type( plane ) (7.11.2.8).
fn filter_type(fd: &FrameDecoder, plane: usize) -> bool {
    let b = &fd.b;
    let (ssx, ssy) = (fd.seq.subsampling_x == 1, fd.seq.subsampling_y == 1);
    let smooth_at = |r: usize, c: usize| {
        let m = fd.mi_at(r, c);
        if plane == 0 { is_smooth_mode(m.y_mode) } else { is_smooth_mode(m.uv_mode) }
    };
    let mut above = false;
    let mut left = false;
    if if plane == 0 { b.avail_u } else { b.avail_u_chroma } {
        let mut r = b.mi_row - 1;
        let mut c = b.mi_col;
        if plane > 0 {
            if ssx && b.mi_col & 1 == 0 {
                c += 1;
            }
            if ssy && b.mi_row & 1 == 1 {
                r -= 1;
            }
        }
        above = smooth_at(r, c.min(fd.hdr.mi_cols - 1));
    }
    if if plane == 0 { b.avail_l } else { b.avail_l_chroma } {
        let mut r = b.mi_row;
        let mut c = b.mi_col - 1;
        if plane > 0 {
            if ssx && b.mi_col & 1 == 1 {
                c -= 1;
            }
            if ssy && b.mi_row & 1 == 0 {
                r += 1;
            }
        }
        left = smooth_at(r.min(fd.hdr.mi_rows - 1), c);
    }
    above || left
}

fn edge_strength(w: usize, h: usize, filter_type: bool, delta: i32) -> usize {
    let d = delta.abs();
    let blk = w + h;
    let mut s = 0;
    if !filter_type {
        if blk <= 8 {
            if d >= 56 {
                s = 1;
            }
        } else if blk <= 16 {
            if d >= 40 {
                s = 1;
            }
        } else if blk <= 24 {
            if d >= 8 {
                s = 1;
            }
            if d >= 16 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else if blk <= 32 {
            s = 1;
            if d >= 4 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else {
            s = 3;
        }
    } else if blk <= 8 {
        if d >= 40 {
            s = 1;
        }
        if d >= 64 {
            s = 2;
        }
    } else if blk <= 16 {
        if d >= 20 {
            s = 1;
        }
        if d >= 48 {
            s = 2;
        }
    } else if blk <= 24 {
        if d >= 4 {
            s = 3;
        }
    } else {
        s = 3;
    }
    s
}

fn use_upsample(w: usize, h: usize, filter_type: bool, delta: i32) -> bool {
    let d = delta.abs();
    let blk = w + h;
    if d <= 0 || d >= 40 {
        false
    } else if !filter_type {
        blk <= 16
    } else {
        blk <= 8
    }
}

/// The intra edge filter (7.11.2.12) on buf[-1 .. sz-2].
fn edge_filter(buf: &mut [i32; EDGE], sz: usize, strength: usize) {
    if strength == 0 || sz == 0 {
        return;
    }
    let mut edge = [0i32; 136];
    for i in 0..sz {
        edge[i] = buf[O + i - 1];
    }
    let k = &INTRA_EDGE_KERNEL[strength - 1];
    for i in 1..sz {
        let mut s = 0;
        for j in 0..5 {
            let kk = (i as isize - 2 + j as isize).clamp(0, sz as isize - 1) as usize;
            s += i32::from(k[j]) * edge[kk];
        }
        buf[O + i - 1] = (s + 8) >> 4;
    }
}

fn upsample(buf: &mut [i32; EDGE], num_px: usize, max: i32) {
    let mut dup = [0i32; 70];
    dup[0] = buf[O - 1];
    for i in -1..num_px as isize {
        dup[(i + 2) as usize] = buf[(O as isize + i) as usize];
    }
    dup[num_px + 2] = buf[O + num_px - 1];
    buf[O - 2] = dup[0];
    for i in 0..num_px {
        let s = -dup[i] + 9 * dup[i + 1] + 9 * dup[i + 2] - dup[i + 3];
        let s = round2(s, 4).clamp(0, max);
        buf[O + 2 * i - 1] = s;
        buf[O + 2 * i] = dup[i + 2];
    }
}

/// predict_intra (7.11.2).
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_intra(
    fd: &mut FrameDecoder,
    plane: usize,
    x: usize,
    y: usize,
    have_left: bool,
    have_above: bool,
    have_above_right: bool,
    have_below_left: bool,
    mode: u8,
    log2w: usize,
    log2h: usize,
) {
    let bd = fd.seq.bit_depth;
    let max = (1i32 << bd) - 1;
    let w = 1usize << log2w;
    let h = 1usize << log2h;
    let (sx, sy) = fd.sub(plane);
    let max_x = ((fd.hdr.mi_cols * 4) >> sx) - 1;
    let max_y = ((fd.hdr.mi_rows * 4) >> sy) - 1;
    let mut above = [0i32; EDGE];
    let mut left = [0i32; EDGE];
    let n = w + h;
    {
        let p = &fd.planes[plane];
        let get = |xx: usize, yy: usize| i32::from(p.get(xx, yy));
        if !have_above && have_left {
            let v = get(x - 1, y);
            above[O..O + n].fill(v);
        } else if !have_above {
            above[O..O + n].fill((1 << (bd - 1)) - 1);
        } else {
            let limit = max_x.min(x + if have_above_right { 2 * w } else { w } - 1);
            let row = &p.data[(y - 1) * p.stride..];
            for i in 0..n {
                above[O + i] = i32::from(row[limit.min(x + i)]);
            }
        }
        if !have_left && have_above {
            let v = get(x, y - 1);
            left[O..O + n].fill(v);
        } else if !have_left {
            left[O..O + n].fill((1 << (bd - 1)) + 1);
        } else {
            let limit = max_y.min(y + if have_below_left { 2 * h } else { h } - 1);
            for i in 0..n {
                left[O + i] = get(x - 1, limit.min(y + i));
            }
        }
        above[O - 1] = if have_above && have_left {
            get(x - 1, y - 1)
        } else if have_above {
            get(x, y - 1)
        } else if have_left {
            get(x - 1, y)
        } else {
            1 << (bd - 1)
        };
        left[O - 1] = above[O - 1];
    }
    let mut pred = [0u16; 64 * 64];
    let set = |pred: &mut [u16; 4096], i: usize, j: usize, v: i32| pred[i * w + j] = v as u16;
    if plane == 0 && fd.b.use_filter_intra {
        let taps = &INTRA_FILTER_TAPS[fd.b.filter_intra_mode as usize];
        let w4 = w >> 2;
        let h2 = h >> 1;
        for i2 in 0..h2 {
            for j4 in 0..w4 {
                let mut p = [0i32; 7];
                for (i, pv) in p.iter_mut().enumerate() {
                    *pv = if i < 5 {
                        if i2 == 0 {
                            above[O + (j4 << 2) + i - 1]
                        } else if j4 == 0 && i == 0 {
                            left[O + (i2 << 1) - 1]
                        } else {
                            i32::from(pred[((i2 << 1) - 1) * w + (j4 << 2) + i - 1])
                        }
                    } else if j4 == 0 {
                        left[O + (i2 << 1) + i - 5]
                    } else {
                        i32::from(pred[((i2 << 1) + i - 5) * w + (j4 << 2) - 1])
                    };
                }
                for i1 in 0..2 {
                    for j1 in 0..4 {
                        let t = &taps[(i1 << 2) + j1];
                        let mut pr = 0;
                        for i in 0..7 {
                            pr += i32::from(t[i]) * p[i];
                        }
                        set(&mut pred, (i2 << 1) + i1, (j4 << 2) + j1, round2_signed(pr, 4).clamp(0, max));
                    }
                }
            }
        }
    } else if is_directional(mode) {
        let angle_delta = if plane == 0 { fd.b.angle_delta_y } else { fd.b.angle_delta_uv };
        let p_angle = i32::from(MODE_TO_ANGLE[mode as usize]) + angle_delta * 3;
        let mut up_above = 0u32;
        let mut up_left = 0u32;
        if fd.seq.enable_intra_edge_filter {
            let ft = filter_type(fd, plane);
            if p_angle != 90 && p_angle != 180 {
                if p_angle > 90 && p_angle < 180 && w + h >= 24 {
                    let s = left[O] * 5 + above[O - 1] * 6 + above[O] * 5;
                    let v = round2(s, 4);
                    above[O - 1] = v;
                    left[O - 1] = v;
                }
                if have_above {
                    let strength = edge_strength(w, h, ft, p_angle - 90);
                    let num_px = w.min(max_x - x + 1) + if p_angle < 90 { h } else { 0 } + 1;
                    edge_filter(&mut above, num_px, strength);
                }
                if have_left {
                    let strength = edge_strength(w, h, ft, p_angle - 180);
                    let num_px = h.min(max_y - y + 1) + if p_angle > 180 { w } else { 0 } + 1;
                    edge_filter(&mut left, num_px, strength);
                }
            }
            if use_upsample(w, h, ft, p_angle - 90) {
                up_above = 1;
                let num_px = w + if p_angle < 90 { h } else { 0 };
                upsample(&mut above, num_px, max);
            }
            if use_upsample(w, h, ft, p_angle - 180) {
                up_left = 1;
                let num_px = h + if p_angle > 180 { w } else { 0 };
                upsample(&mut left, num_px, max);
            }
        }
        let dr = |a: i32| i32::from(DR_INTRA_DERIVATIVE[a.clamp(0, 89) as usize]);
        let at = |buf: &[i32; EDGE], i: i32| buf[(O as i32 + i).clamp(0, EDGE as i32 - 1) as usize];
        if p_angle < 90 {
            let dx = dr(p_angle);
            let max_base_x = ((w + h - 1) << up_above) as i32;
            for i in 0..h {
                let idx = (i as i32 + 1) * dx;
                let shift = ((idx << up_above) >> 1) & 0x1f;
                for j in 0..w {
                    let base = (idx >> (6 - up_above)) + ((j as i32) << up_above);
                    let v = if base < max_base_x {
                        round2(at(&above, base) * (32 - shift) + at(&above, base + 1) * shift, 5)
                    } else {
                        at(&above, max_base_x)
                    };
                    set(&mut pred, i, j, v);
                }
            }
        } else if p_angle > 90 && p_angle < 180 {
            let dx = dr(180 - p_angle);
            let dy = dr(p_angle - 90);
            for i in 0..h {
                for j in 0..w {
                    let idx = ((j as i32) << 6) - (i as i32 + 1) * dx;
                    let base = idx >> (6 - up_above);
                    let v = if base >= -(1 << up_above) {
                        let shift = ((idx << up_above) >> 1) & 0x1f;
                        round2(at(&above, base) * (32 - shift) + at(&above, base + 1) * shift, 5)
                    } else {
                        let idx = ((i as i32) << 6) - (j as i32 + 1) * dy;
                        let base = idx >> (6 - up_left);
                        let shift = ((idx << up_left) >> 1) & 0x1f;
                        round2(at(&left, base) * (32 - shift) + at(&left, base + 1) * shift, 5)
                    };
                    set(&mut pred, i, j, v);
                }
            }
        } else if p_angle > 180 {
            let dy = dr(270 - p_angle);
            for j in 0..w {
                let idx = (j as i32 + 1) * dy;
                let shift = ((idx << up_left) >> 1) & 0x1f;
                for i in 0..h {
                    let base = (idx >> (6 - up_left)) + ((i as i32) << up_left);
                    let v = round2(at(&left, base) * (32 - shift) + at(&left, base + 1) * shift, 5);
                    set(&mut pred, i, j, v);
                }
            }
        } else if p_angle == 90 {
            for i in 0..h {
                for j in 0..w {
                    set(&mut pred, i, j, above[O + j]);
                }
            }
        } else {
            for i in 0..h {
                for j in 0..w {
                    set(&mut pred, i, j, left[O + i]);
                }
            }
        }
    } else if mode == SMOOTH_PRED {
        let wx = sm_weights(log2w);
        let wy = sm_weights(log2h);
        for i in 0..h {
            for j in 0..w {
                let (wyi, wxj) = (i32::from(wy[i]), i32::from(wx[j]));
                let s = wyi * above[O + j]
                    + (256 - wyi) * left[O + h - 1]
                    + wxj * left[O + i]
                    + (256 - wxj) * above[O + w - 1];
                set(&mut pred, i, j, round2(s, 9));
            }
        }
    } else if mode == SMOOTH_V_PRED {
        let wy = sm_weights(log2h);
        for i in 0..h {
            for j in 0..w {
                let wyi = i32::from(wy[i]);
                set(&mut pred, i, j, round2(wyi * above[O + j] + (256 - wyi) * left[O + h - 1], 8));
            }
        }
    } else if mode == SMOOTH_H_PRED {
        let wx = sm_weights(log2w);
        for i in 0..h {
            for j in 0..w {
                let wxj = i32::from(wx[j]);
                set(&mut pred, i, j, round2(wxj * left[O + i] + (256 - wxj) * above[O + w - 1], 8));
            }
        }
    } else if mode == DC_PRED {
        let v = if have_left && have_above {
            let mut sum: i32 = left[O..O + h].iter().sum::<i32>() + above[O..O + w].iter().sum::<i32>();
            sum += ((w + h) >> 1) as i32;
            sum / (w + h) as i32
        } else if have_left {
            let sum: i32 = left[O..O + h].iter().sum();
            ((sum + (h >> 1) as i32) >> log2h).clamp(0, max)
        } else if have_above {
            let sum: i32 = above[O..O + w].iter().sum();
            ((sum + (w >> 1) as i32) >> log2w).clamp(0, max)
        } else {
            1 << (bd - 1)
        };
        pred[..w * h].fill(v as u16);
    } else {
        // PAETH_PRED
        let tl = above[O - 1];
        for i in 0..h {
            for j in 0..w {
                let (a, l) = (above[O + j], left[O + i]);
                let base = a + l - tl;
                let p_left = (base - l).abs();
                let p_top = (base - a).abs();
                let p_tl = (base - tl).abs();
                let v = if p_left <= p_top && p_left <= p_tl {
                    l
                } else if p_top <= p_tl {
                    a
                } else {
                    tl
                };
                set(&mut pred, i, j, v);
            }
        }
    }
    let p = &mut fd.planes[plane];
    for i in 0..h {
        let at = (y + i) * p.stride + x;
        p.data[at..at + w].copy_from_slice(&pred[i * w..(i + 1) * w]);
    }
}

/// predict_chroma_from_luma (7.11.5).
pub(crate) fn predict_cfl(fd: &mut FrameDecoder, plane: usize, start_x: usize, start_y: usize, tx_sz: u8) {
    let w = TX_WIDTH[tx_sz as usize] as usize;
    let h = TX_HEIGHT[tx_sz as usize] as usize;
    let sx = fd.seq.subsampling_x as usize;
    let sy = fd.seq.subsampling_y as usize;
    let alpha = if plane == 1 { fd.b.cfl_alpha_u } else { fd.b.cfl_alpha_v };
    let max = (1i32 << fd.seq.bit_depth) - 1;
    let mut l = [0i32; 32 * 32];
    let mut avg: i32 = 0;
    let luma = &fd.planes[0];
    let max_w = fd.b.max_luma_w.max(1 << sx);
    let max_h = fd.b.max_luma_h.max(1 << sy);
    for i in 0..h {
        let ly = ((start_y + i) << sy).min(max_h - (1 << sy));
        for j in 0..w {
            let lx = ((start_x + j) << sx).min(max_w - (1 << sx));
            let mut t = 0i32;
            for dy in 0..=sy {
                for dx in 0..=sx {
                    t += i32::from(luma.get(lx + dx, ly + dy));
                }
            }
            let v = t << (3 - sx - sy);
            l[i * w + j] = v;
            avg += v;
        }
    }
    let avg = round2(avg, u32::from(TX_WIDTH_LOG2[tx_sz as usize] + TX_HEIGHT_LOG2[tx_sz as usize]));
    let p = &mut fd.planes[plane];
    for i in 0..h {
        for j in 0..w {
            let dc = i32::from(p.get(start_x + j, start_y + i));
            let scaled = round2_signed(alpha * (l[i * w + j] - avg), 6);
            p.set(start_x + j, start_y + i, (dc + scaled).clamp(0, max) as u16);
        }
    }
}

/// predict_palette (7.11.4).
pub(crate) fn predict_palette(fd: &mut FrameDecoder, plane: usize, start_x: usize, start_y: usize, x: usize, y: usize, tx_sz: u8) {
    let w = TX_WIDTH[tx_sz as usize] as usize;
    let h = TX_HEIGHT[tx_sz as usize] as usize;
    let palette = fd.b.palette_colors[plane];
    for i in 0..h {
        for j in 0..w {
            let idx = fd.color_map(plane)[(y * 4 + i) * 64 + x * 4 + j] as usize;
            let v = palette[idx & 7];
            fd.planes[plane].set(start_x + j, start_y + i, v);
        }
    }
}

// ----- Intra block copy ---------------------------------------------------

const REF_CAT_LEVEL: i32 = 640;

struct MvStack {
    mvs: [[i32; 2]; 8],
    weights: [i32; 8],
    num: usize,
    found_match: bool,
}

fn lower_precision(mv: &mut [i32; 2]) {
    // force_integer_mv is 1 in intra frames.
    for v in mv.iter_mut() {
        let a = v.abs();
        let a_int = (a + 3) >> 3;
        *v = if *v > 0 { a_int << 3 } else { -(a_int << 3) };
    }
}

fn add_ref_mv_candidate(fd: &FrameDecoder, st: &mut MvStack, r: usize, c: usize, weight: i32) {
    let m = fd.mi_at(r, c);
    if !m.is_inter {
        return;
    }
    // RefFrames[ 0 ] of an intra block copy block is INTRA_FRAME and
    // RefFrames[ 1 ] is NONE: only list 0 matches.
    let mut cand = m.mv;
    lower_precision(&mut cand);
    st.found_match = true;
    if let Some(i) = (0..st.num).find(|&i| st.mvs[i] == cand) {
        st.weights[i] += weight;
    } else if st.num < 8 {
        st.mvs[st.num] = cand;
        st.weights[st.num] = weight;
        st.num += 1;
    }
}

fn scan_row(fd: &FrameDecoder, st: &mut MvStack, mut delta_row: isize) {
    let b = &fd.b;
    let bw4 = b.bw4;
    let end4 = bw4.min(fd.hdr.mi_cols - b.mi_col).min(16);
    let mut delta_col = 0isize;
    let use_step16 = bw4 >= 16;
    if delta_row.abs() > 1 {
        delta_row += (b.mi_row & 1) as isize;
        delta_col = 1 - (b.mi_col & 1) as isize;
    }
    let mut i = 0;
    while i < end4 {
        let r = b.mi_row as isize + delta_row;
        let c = b.mi_col as isize + delta_col + i as isize;
        if !fd.inside(r, c) {
            break;
        }
        let (r, c) = (r as usize, c as usize);
        let mut len = bw4.min(NUM_4X4_BLOCKS_WIDE[fd.mi_at(r, c).mi_size as usize] as usize);
        if delta_row.abs() > 1 {
            len = len.max(2);
        }
        if use_step16 {
            len = len.max(4);
        }
        add_ref_mv_candidate(fd, st, r, c, len as i32 * 2);
        i += len;
    }
}

fn scan_col(fd: &FrameDecoder, st: &mut MvStack, mut delta_col: isize) {
    let b = &fd.b;
    let bh4 = b.bh4;
    let end4 = bh4.min(fd.hdr.mi_rows - b.mi_row).min(16);
    let mut delta_row = 0isize;
    let use_step16 = bh4 >= 16;
    if delta_col.abs() > 1 {
        delta_row = 1 - (b.mi_row & 1) as isize;
        delta_col += (b.mi_col & 1) as isize;
    }
    let mut i = 0;
    while i < end4 {
        let r = b.mi_row as isize + delta_row + i as isize;
        let c = b.mi_col as isize + delta_col;
        if !fd.inside(r, c) {
            break;
        }
        let (r, c) = (r as usize, c as usize);
        let mut len = bh4.min(NUM_4X4_BLOCKS_HIGH[fd.mi_at(r, c).mi_size as usize] as usize);
        if delta_col.abs() > 1 {
            len = len.max(2);
        }
        if use_step16 {
            len = len.max(4);
        }
        add_ref_mv_candidate(fd, st, r, c, len as i32 * 2);
        i += len;
    }
}

fn scan_point(fd: &FrameDecoder, st: &mut MvStack, delta_row: isize, delta_col: isize) {
    let r = fd.b.mi_row as isize + delta_row;
    let c = fd.b.mi_col as isize + delta_col;
    if fd.inside(r, c) && fd.mi_at(r as usize, c as usize).written {
        add_ref_mv_candidate(fd, st, r as usize, c as usize, 4);
    }
}

fn sort_stack(st: &mut MvStack, start: usize, mut end: usize) {
    while end > start {
        let mut new_end = start;
        for idx in start + 1..end {
            if st.weights[idx - 1] < st.weights[idx] {
                st.weights.swap(idx - 1, idx);
                st.mvs.swap(idx - 1, idx);
                new_end = idx;
            }
        }
        end = new_end;
    }
}

/// find_mv_stack( 0 ) and assign_mv( 0 ) for an intra block copy block.
pub(crate) fn find_mv_and_assign(fd: &mut FrameDecoder, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
    let mut st = MvStack { mvs: [[0; 2]; 8], weights: [0; 8], num: 0, found_match: false };
    let (bw4, bh4) = (fd.b.bw4, fd.b.bh4);
    scan_row(fd, &mut st, -1);
    st.found_match = false;
    scan_col(fd, &mut st, -1);
    st.found_match = false;
    if bw4.max(bh4) <= 16 {
        scan_point(fd, &mut st, -1, bw4 as isize);
    }
    let num_nearest = st.num;
    for w in st.weights.iter_mut().take(num_nearest) {
        *w += REF_CAT_LEVEL;
    }
    // use_ref_frame_mvs is 0 in intra frames.
    scan_point(fd, &mut st, -1, -1);
    scan_row(fd, &mut st, -3);
    scan_col(fd, &mut st, -3);
    if bh4 > 1 {
        scan_row(fd, &mut st, -5);
    }
    if bw4 > 1 {
        scan_col(fd, &mut st, -5);
    }
    sort_stack(&mut st, 0, num_nearest);
    let num = st.num;
    sort_stack(&mut st, num_nearest, num);
    // Extra search: no candidate in an intra frame refers to another
    // frame, so only the global (zero) motion vectors are added.
    for idx in st.num..2 {
        st.mvs[idx] = [0, 0];
    }
    // Clamping.
    let bw = block_width(fd.b.mi_size) as i32;
    let bh = block_height(fd.b.mi_size) as i32;
    let (mi_row, mi_col) = (fd.b.mi_row as i32, fd.b.mi_col as i32);
    let (mi_rows, mi_cols) = (fd.hdr.mi_rows as i32, fd.hdr.mi_cols as i32);
    for idx in 0..st.num {
        let mv = &mut st.mvs[idx];
        let border = 128 + bh * 8;
        let to_top = -(mi_row * 4 * 8);
        let to_bottom = (mi_rows - bh4 as i32 - mi_row) * 4 * 8;
        mv[0] = mv[0].clamp(to_top - border, (to_bottom + border).max(to_top - border));
        let border = 128 + bw * 8;
        let to_left = -(mi_col * 4 * 8);
        let to_right = (mi_cols - bw4 as i32 - mi_col) * 4 * 8;
        mv[1] = mv[1].clamp(to_left - border, (to_right + border).max(to_left - border));
    }
    // assign_mv( 0 )
    let mut pred = st.mvs[0];
    if pred == [0, 0] {
        pred = st.mvs[1];
    }
    if pred == [0, 0] {
        let sb_size4 = if fd.seq.use_128x128_superblock { 32 } else { 16 };
        if (fd.b.mi_row as isize - sb_size4 as isize) < fd.tile_row_start() as isize {
            pred = [0, -(sb_size4 * 4 + 256) * 8];
        } else {
            pred = [-(sb_size4 * 4 * 8), 0];
        }
    }
    // read_mv( 0 ) with MvCtx = MV_INTRABC_CONTEXT.
    let joint = sd.symbol(&mut cdf.mv_joint);
    let mut diff = [0i32; 2];
    if joint == 2 || joint == 3 {
        diff[0] = read_mv_component(sd, cdf, 0);
    }
    if joint == 1 || joint == 3 {
        diff[1] = read_mv_component(sd, cdf, 1);
    }
    fd.b.mv = [pred[0] + diff[0], pred[1] + diff[1]];
}

fn read_mv_component(sd: &mut SymbolDecoder, cdf: &mut Cdfs, comp: usize) -> i32 {
    let sign = sd.symbol(&mut cdf.mv_sign[comp]) == 1;
    let class = sd.symbol(&mut cdf.mv_class[comp]);
    // force_integer_mv: the fraction is 3 and high precision 1.
    let mag = if class == 0 {
        let bit = sd.symbol(&mut cdf.mv_class0_bit[comp]) as i32;
        ((bit << 3) | (3 << 1) | 1) + 1
    } else {
        let mut d = 0i32;
        for i in 0..class {
            let bit = sd.symbol(&mut cdf.mv_bit[comp][i]) as i32;
            d |= bit << i;
        }
        (2 << (class + 2)) + ((d << 3) | (3 << 1) | 1) + 1
    };
    if sign { -mag } else { mag }
}

/// The prediction of an intra block copy block (7.11.3 with the current
/// frame as reference, no scaling, and the bilinear filter).
pub(crate) fn predict_intrabc(fd: &mut FrameDecoder) {
    let planes = if fd.b.has_chroma { 3 } else { 1 };
    let bd = fd.seq.bit_depth;
    let round0 = if bd == 12 { 5 } else { 3 };
    let round1 = if bd == 12 { 9 } else { 11 };
    let max = (1i32 << bd) - 1;
    let mv = fd.b.mv;
    let filter = &SUBPEL_FILTERS[3];
    let mut out = vec![0u16; 128 * 128];
    let mut inter = vec![0i32; (128 + 8) * 128];
    for plane in 0..planes {
        let (sx, sy) = fd.sub(plane);
        let plane_sz = fd.residual_size(fd.b.mi_size, plane);
        if plane_sz >= BLOCK_INVALID {
            continue;
        }
        let w = NUM_4X4_BLOCKS_WIDE[plane_sz as usize] as usize * 4;
        let h = NUM_4X4_BLOCKS_HIGH[plane_sz as usize] as usize * 4;
        let base_x = (fd.b.mi_col >> sx) * 4;
        let base_y = (fd.b.mi_row >> sy) * 4;
        // Motion vector scaling (7.11.3.3) with a scale of 1 << 14.
        let orig_x = ((base_x as i64) << 4) + ((2 * i64::from(mv[1])) >> sx) + 8;
        let orig_y = ((base_y as i64) << 4) + ((2 * i64::from(mv[0])) >> sy) + 8;
        let bx = orig_x * (1 << 14) - (8 << 14);
        let by = orig_y * (1 << 14) - (8 << 14);
        let r2s = |v: i64| if v >= 0 { (v + 128) >> 8 } else { -((-v + 128) >> 8) };
        let start_x = r2s(bx) + 32;
        let start_y = r2s(by) + 32;
        let last_x = (((fd.hdr.mi_cols * 4) + sx) >> sx) as i64 - 1;
        let last_y = (((fd.hdr.mi_rows * 4) + sy) >> sy) as i64 - 1;
        let p = &fd.planes[plane];
        let ih = h + 7;
        for r in 0..ih {
            let yy = ((start_y >> 10) + r as i64 - 3).clamp(0, last_y) as usize;
            for c in 0..w {
                let pos = start_x + 1024 * c as i64;
                let f = &filter[((pos >> 6) & 15) as usize];
                let mut s = 0i32;
                for t in 0..8 {
                    let xx = ((pos >> 10) + t as i64 - 3).clamp(0, last_x) as usize;
                    s += i32::from(f[t]) * i32::from(p.get(xx, yy));
                }
                inter[r * w + c] = round2(s, round0);
            }
        }
        for r in 0..h {
            let pos = (start_y & 1023) + 1024 * r as i64;
            let f = &filter[((pos >> 6) & 15) as usize];
            for c in 0..w {
                let mut s = 0i32;
                for t in 0..8 {
                    s += i32::from(f[t]) * inter[(((pos >> 10) as usize) + t) * w + c];
                }
                out[r * w + c] = round2(s, round1).clamp(0, max) as u16;
            }
        }
        let p = &mut fd.planes[plane];
        for r in 0..h {
            let at = (base_y + r) * p.stride + base_x;
            p.data[at..at + w].copy_from_slice(&out[r * w..(r + 1) * w]);
        }
    }
}
