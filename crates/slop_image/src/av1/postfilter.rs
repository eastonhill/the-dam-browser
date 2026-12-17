//! The in-loop filters run once a frame is decoded (7.14 to 7.17): the
//! deblocking loop filter, CDEF, super-resolution upscaling and loop
//! restoration.

use super::decode::*;
use super::tables::*;

/// decode_frame_wrapup( ): the filters in the specification's order.
pub(crate) fn run(fd: &mut FrameDecoder) {
    let timing = std::env::var_os("SLOP_AV1_TIMING").is_some();
    let t = std::time::Instant::now();
    if fd.hdr.loop_filter_level[0] != 0 || fd.hdr.loop_filter_level[1] != 0 {
        loop_filter(fd);
    }
    let t_lf = t.elapsed();
    let cdef_active = fd.seq.enable_cdef
        && !fd.hdr.coded_lossless
        && !fd.hdr.allow_intrabc
        && fd.cdef_idx.iter().any(|&i| i >= 0)
        && (0..1usize << fd.hdr.cdef_bits).any(|i| {
            fd.hdr.cdef_y_pri[i] != 0 || fd.hdr.cdef_y_sec[i] != 0 || fd.hdr.cdef_uv_pri[i] != 0 || fd.hdr.cdef_uv_sec[i] != 0
        });
    let cdef_frame = if cdef_active { Some(cdef(fd)) } else { None };
    let t_cdef = t.elapsed();
    let uses_lr = fd.hdr.uses_lr;
    // UpscaledCurrFrame is needed only by loop restoration (and only when
    // CDEF changed something).
    let (mut cur, cdef_planes) = match cdef_frame {
        Some(c) => (if uses_lr { Some(std::mem::take(&mut fd.planes)) } else { None }, c),
        None => (None, std::mem::take(&mut fd.planes)),
    };
    let mut cdef_planes = cdef_planes;
    if fd.hdr.use_superres {
        cdef_planes = upscale(fd, &cdef_planes);
        if let Some(c) = cur.as_ref() {
            cur = Some(upscale(fd, c));
        }
    }
    let t_up = t.elapsed();
    if uses_lr {
        let lr = loop_restoration(fd, cur.as_ref().unwrap_or(&cdef_planes), &cdef_planes);
        fd.planes = lr;
    } else {
        fd.planes = cdef_planes;
    }
    if timing {
        eprintln!(
            "av1 post filters: loop filter {:?}, cdef {:?}, superres {:?}, restoration {:?}",
            t_lf,
            t_cdef - t_lf,
            t_up - t_cdef,
            t.elapsed() - t_up
        );
    }
}

// ----- Loop filter (7.14) ---------------------------------------------------

fn filter_level(fd: &FrameDecoder, row: usize, col: usize, plane: usize, pass: usize) -> (i32, i32, i32, i32) {
    let h = &fd.hdr;
    let m = fd.mi_at(row, col);
    let i = if plane == 0 { pass } else { plane + 1 };
    let delta_lf = if h.delta_lf_multi { i32::from(m.delta_lf[i]) } else { i32::from(m.delta_lf[0]) };
    let base = (delta_lf + i32::from(h.loop_filter_level[i])).clamp(0, 63);
    let mut lvl = base;
    let feature = 1 + i;
    let seg = m.segment_id as usize;
    if h.segmentation_enabled && h.feature_enabled[seg][feature] {
        lvl = (lvl + h.feature_data[seg][feature]).clamp(0, 63);
    }
    if h.loop_filter_delta_enabled {
        let n_shift = lvl >> 5;
        // Every block of an intra frame has RefFrame[ 0 ] == INTRA_FRAME.
        lvl += i32::from(h.loop_filter_ref_deltas[0]) << n_shift;
        lvl = lvl.clamp(0, 63);
    }
    let sharp = i32::from(h.loop_filter_sharpness);
    let shift = if sharp > 4 {
        2
    } else if sharp > 0 {
        1
    } else {
        0
    };
    let limit = if sharp > 0 { (lvl >> shift).clamp(1, 9 - sharp) } else { (lvl >> shift).max(1) };
    let blimit = 2 * (lvl + 2) + limit;
    let thresh = lvl >> 4;
    (lvl, limit, blimit, thresh)
}

fn loop_filter(fd: &mut FrameDecoder) {
    let bd = fd.seq.bit_depth;
    let mi_rows = fd.hdr.mi_rows;
    let mi_cols = fd.hdr.mi_cols;
    let mut planes = std::mem::take(&mut fd.planes);
    for (plane, p) in planes.iter_mut().enumerate().take(fd.num_planes) {
        if plane > 0 && fd.hdr.loop_filter_level[1 + plane] == 0 {
            continue;
        }
        let (sx, sy) = fd.sub(plane);
        for pass in 0..2 {
            let row_step = 1 << sy;
            let col_step = 1 << sx;
            let mut row = 0;
            while row < mi_rows {
                let mut col = 0;
                while col < mi_cols {
                    edge(fd, p, plane, pass, row, col, sx, sy, bd);
                    col += col_step;
                }
                row += row_step;
            }
        }
    }
    fd.planes = planes;
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn edge(fd: &FrameDecoder, p: &mut Plane, plane: usize, pass: usize, row: usize, col: usize, sx: usize, sy: usize, bd: u32) {
    let x = col * 4;
    let y = row * 4;
    let row = row | sy;
    let col = col | sx;
    if x >= fd.hdr.frame_width as usize || y >= fd.hdr.frame_height as usize {
        return;
    }
    if (pass == 0 && x == 0) || (pass == 1 && y == 0) {
        return;
    }
    let xp = x >> sx;
    let yp = y >> sy;
    let (prev_row, prev_col) = if pass == 0 { (row, col - (1 << sx)) } else { (row - (1 << sy), col) };
    let m = fd.mi_at(row, col);
    let lf_stride = fd.lf_stride[plane];
    let tx_sz = fd.lf_tx_sizes[plane][(row >> sy) * lf_stride + (col >> sx)] as usize;
    let prev_tx = fd.lf_tx_sizes[plane][(prev_row >> sy) * lf_stride + (prev_col >> sx)] as usize;
    let plane_size = fd.residual_size(m.mi_size, plane);
    if plane_size >= BLOCK_INVALID {
        return;
    }
    let (is_block_edge, is_tx_edge) = if pass == 0 {
        (xp.is_multiple_of(block_width(plane_size)), xp.is_multiple_of(TX_WIDTH[tx_sz] as usize))
    } else {
        (yp.is_multiple_of(block_height(plane_size)), yp.is_multiple_of(TX_HEIGHT[tx_sz] as usize))
    };
    // Every block is intra (isIntra is 1), so any transform edge is filtered.
    let _ = is_block_edge;
    if !is_tx_edge {
        return;
    }
    let base = if pass == 0 {
        (TX_WIDTH[prev_tx]).min(TX_WIDTH[tx_sz]) as usize
    } else {
        (TX_HEIGHT[prev_tx]).min(TX_HEIGHT[tx_sz]) as usize
    };
    let filter_size = if plane == 0 { base.min(16) } else { base.min(8) };
    let (mut lvl, mut limit, mut blimit, mut thresh) = filter_level(fd, row, col, plane, pass);
    if lvl == 0 {
        (lvl, limit, blimit, thresh) = filter_level(fd, prev_row, prev_col, plane, pass);
    }
    if lvl == 0 {
        return;
    }
    let (step_along, step_across) = if pass == 0 { (p.stride as isize, 1isize) } else { (1isize, p.stride as isize) };
    let origin = (yp * p.stride + xp) as isize;
    for i in 0..4 {
        let at = origin + step_along * i;
        sample_filter(&mut p.data, at, step_across, plane, limit, blimit, thresh, filter_size, bd);
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn sample_filter(d: &mut [u16], at: isize, step: isize, plane: usize, limit: i32, blimit: i32, thresh: i32, filter_size: usize, bd: u32) {
    let g = |k: isize| i32::from(d[(at + k * step) as usize]);
    let q0 = g(0);
    let q1 = g(1);
    let p0 = g(-1);
    let p1 = g(-2);
    let sh = bd - 8;
    let thresh_bd = thresh << sh;
    let hev = (p1 - p0).abs() > thresh_bd || (q1 - q0).abs() > thresh_bd;
    let filter_len = if filter_size == 4 {
        4
    } else if plane != 0 {
        6
    } else if filter_size == 8 {
        8
    } else {
        16
    };
    let limit_bd = limit << sh;
    let blimit_bd = blimit << sh;
    let mut mask = (p1 - p0).abs() > limit_bd || (q1 - q0).abs() > limit_bd || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit_bd;
    let (mut q2, mut p2, mut q3, mut p3) = (0, 0, 0, 0);
    if filter_len >= 6 {
        q2 = g(2);
        p2 = g(-3);
        mask |= (p2 - p1).abs() > limit_bd || (q2 - q1).abs() > limit_bd;
    }
    if filter_len >= 8 {
        q3 = g(3);
        p3 = g(-4);
        mask |= (p3 - p2).abs() > limit_bd || (q3 - q2).abs() > limit_bd;
    }
    if mask {
        return;
    }
    let one = 1 << sh;
    let mut flat = false;
    if filter_size >= 8 {
        let mut m = (p1 - p0).abs() > one || (q1 - q0).abs() > one || (p2 - p0).abs() > one || (q2 - q0).abs() > one;
        if filter_len >= 8 {
            m |= (p3 - p0).abs() > one || (q3 - q0).abs() > one;
        }
        flat = !m;
    }
    let mut flat2 = false;
    if filter_size >= 16 {
        let m = (g(-7) - p0).abs() > one
            || (g(6) - q0).abs() > one
            || (g(-6) - p0).abs() > one
            || (g(5) - q0).abs() > one
            || (g(-5) - p0).abs() > one
            || (g(4) - q0).abs() > one;
        flat2 = !m;
    }
    if filter_size == 4 || !flat {
        // Narrow filter.
        let half = 0x80 << sh;
        let lo = -(1 << (bd - 1));
        let hi = (1 << (bd - 1)) - 1;
        let c = |v: i32| v.clamp(lo, hi);
        let ps1 = p1 - half;
        let ps0 = p0 - half;
        let qs0 = q0 - half;
        let qs1 = q1 - half;
        let mut filter = if hev { c(ps1 - qs1) } else { 0 };
        filter = c(filter + 3 * (qs0 - ps0));
        let filter1 = c(filter + 4) >> 3;
        let filter2 = c(filter + 3) >> 3;
        d[at as usize] = (c(qs0 - filter1) + half) as u16;
        d[(at - step) as usize] = (c(ps0 + filter2) + half) as u16;
        if !hev {
            let f = (filter1 + 1) >> 1;
            d[(at + step) as usize] = (c(qs1 - f) + half) as u16;
            d[(at - 2 * step) as usize] = (c(ps1 + f) + half) as u16;
        }
    } else {
        let log2 = if filter_size == 8 || !flat2 { 3 } else { 4 };
        let n: isize = if log2 == 4 {
            6
        } else if plane == 0 {
            3
        } else {
            2
        };
        let n2: isize = if log2 == 3 && plane == 0 { 0 } else { 1 };
        let mut src = [0i32; 14];
        for k in -(n + 1)..=n {
            src[(k + 7) as usize] = g(k);
        }
        let mut f = [0i32; 12];
        for i in -n..n {
            let mut t = 0;
            for j in -n..=n {
                let pp = (i + j).clamp(-(n + 1), n);
                let tap = if j.abs() <= n2 { 2 } else { 1 };
                t += src[(pp + 7) as usize] * tap;
            }
            f[(i + 6) as usize] = (t + (1 << (log2 - 1))) >> log2;
        }
        for i in -n..n {
            d[(at + i * step) as usize] = f[(i + 6) as usize] as u16;
        }
    }
}

// ----- CDEF (7.15) ----------------------------------------------------------

fn cdef(fd: &FrameDecoder) -> Vec<Plane> {
    let mut out = fd.planes.clone();
    let mi_rows = fd.hdr.mi_rows;
    let mi_cols = fd.hdr.mi_cols;
    let mut r = 0;
    while r < mi_rows {
        let mut c = 0;
        while c < mi_cols {
            let idx = fd.cdef_idx[(r >> 4) * fd.cdef_stride + (c >> 4)];
            if idx >= 0 {
                cdef_block(fd, &mut out, r, c, idx as usize);
            }
            c += 2;
        }
        r += 2;
    }
    out
}

fn cdef_block(fd: &FrameDecoder, out: &mut [Plane], r: usize, c: usize, idx: usize) {
    let skip = fd.mi_at(r, c).skip && fd.mi_at(r + 1, c).skip && fd.mi_at(r, c + 1).skip && fd.mi_at(r + 1, c + 1).skip;
    if skip {
        return;
    }
    let bd = fd.seq.bit_depth;
    let coeff_shift = bd - 8;
    let h = &fd.hdr;
    // The direction is needed only for the primary filter.
    let (y_dir, var) =
        if h.cdef_y_pri[idx] != 0 || (fd.num_planes > 1 && h.cdef_uv_pri[idx] != 0) { cdef_direction(fd, r, c) } else { (0, 0) };
    let pri = i32::from(h.cdef_y_pri[idx]) << coeff_shift;
    let sec = i32::from(h.cdef_y_sec[idx]) << coeff_shift;
    let dir = if pri == 0 { 0 } else { y_dir };
    let var_str = if (var >> 6) != 0 { (31 - ((var >> 6) as u32).leading_zeros()).min(12) as i32 } else { 0 };
    let pri_adj = if var != 0 { (pri * (4 + var_str) + 8) >> 4 } else { 0 };
    let damping = h.cdef_damping as i32 + coeff_shift as i32;
    cdef_filter(fd, out, 0, r, c, pri_adj, sec, damping, dir);
    if fd.num_planes == 1 {
        return;
    }
    let pri = i32::from(h.cdef_uv_pri[idx]) << coeff_shift;
    let sec = i32::from(h.cdef_uv_sec[idx]) << coeff_shift;
    let dir = if pri == 0 { 0 } else { CDEF_UV_DIR[fd.seq.subsampling_x as usize][fd.seq.subsampling_y as usize][y_dir] as usize };
    let damping = h.cdef_damping as i32 + coeff_shift as i32 - 1;
    cdef_filter(fd, out, 1, r, c, pri, sec, damping, dir);
    cdef_filter(fd, out, 2, r, c, pri, sec, damping, dir);
}

fn cdef_direction(fd: &FrameDecoder, r: usize, c: usize) -> (usize, i32) {
    let mut cost = [0i32; 8];
    let mut partial = [[0i32; 15]; 8];
    let x0 = c << 2;
    let y0 = r << 2;
    let sh = fd.seq.bit_depth - 8;
    let p = &fd.planes[0];
    for i in 0..8 {
        for j in 0..8 {
            let x = (i32::from(p.get(x0 + j, y0 + i)) >> sh) - 128;
            partial[0][i + j] += x;
            partial[1][i + j / 2] += x;
            partial[2][i] += x;
            partial[3][3 + i - j / 2] += x;
            partial[4][7 + i - j] += x;
            partial[5][3 - i / 2 + j] += x;
            partial[6][j] += x;
            partial[7][i / 2 + j] += x;
        }
    }
    let div = |k: usize| i32::from(DIV_TABLE[k]);
    for i in 0..8 {
        cost[2] += partial[2][i] * partial[2][i];
        cost[6] += partial[6][i] * partial[6][i];
    }
    cost[2] *= div(8);
    cost[6] *= div(8);
    for i in 0..7 {
        cost[0] += (partial[0][i] * partial[0][i] + partial[0][14 - i] * partial[0][14 - i]) * div(i + 1);
        cost[4] += (partial[4][i] * partial[4][i] + partial[4][14 - i] * partial[4][14 - i]) * div(i + 1);
    }
    cost[0] += partial[0][7] * partial[0][7] * div(8);
    cost[4] += partial[4][7] * partial[4][7] * div(8);
    let mut i = 1;
    while i < 8 {
        for j in 0..5 {
            cost[i] += partial[i][3 + j] * partial[i][3 + j];
        }
        cost[i] *= div(8);
        for j in 0..3 {
            cost[i] += (partial[i][j] * partial[i][j] + partial[i][10 - j] * partial[i][10 - j]) * div(2 * j + 2);
        }
        i += 2;
    }
    let mut best = 0;
    let mut dir = 0;
    for (i, &c) in cost.iter().enumerate() {
        if c > best {
            best = c;
            dir = i;
        }
    }
    (dir, (best - cost[(dir + 4) & 7]) >> 10)
}

#[inline]
fn floor_log2(x: i32) -> i32 {
    31 - (x as u32).leading_zeros() as i32
}

/// constrain() of 7.15.2 with its shift, `Max(0, damping - FloorLog2(threshold))`,
/// worked out beforehand.
#[inline]
fn constrain(diff: i32, threshold: i32, shift: i32) -> i32 {
    // With a zero threshold the result is zero, as the specification's
    // early return gives.
    let a = diff.abs();
    let mag = (threshold - (a >> shift)).max(0).min(a);
    if diff < 0 { -mag } else { mag }
}

/// A sample outside the frame (CdefAvailable is 0).
const UNAVAILABLE: i32 = i32::MAX;

#[allow(clippy::too_many_arguments)]
fn cdef_filter(fd: &FrameDecoder, out: &mut [Plane], plane: usize, r: usize, c: usize, pri: i32, sec: i32, damping: i32, dir: usize) {
    if pri == 0 && sec == 0 {
        // Nothing to add: the output is the input.
        return;
    }
    let coeff_shift = fd.seq.bit_depth - 8;
    let (sx, sy) = fd.sub(plane);
    let x0 = (c * 4) >> sx;
    let y0 = (r * 4) >> sy;
    let w = 8 >> sx;
    let h = 8 >> sy;
    let src = &fd.planes[plane];
    let lim_x = ((fd.hdr.mi_cols * 4) >> sx) as isize;
    let lim_y = ((fd.hdr.mi_rows * 4) >> sy) as isize;
    // The block with a border of 2 (the reach of the taps), samples outside
    // the frame marked.
    const S: usize = 12;
    let mut buf = [UNAVAILABLE; S * S];
    for i in 0..h + 4 {
        let y = (y0 + i) as isize - 2;
        if y < 0 || y >= lim_y {
            continue;
        }
        for j in 0..w + 4 {
            let x = (x0 + j) as isize - 2;
            if x >= 0 && x < lim_x {
                buf[i * S + j] = i32::from(src.get(x as usize, y as usize));
            }
        }
    }
    let pri_taps = &CDEF_PRI_TAPS[((pri >> coeff_shift) & 1) as usize];
    let sec_taps = &CDEF_SEC_TAPS[((pri >> coeff_shift) & 1) as usize];
    let pri_shift = if pri > 0 { (damping - floor_log2(pri)).max(0) } else { 0 };
    let sec_shift = if sec > 0 { (damping - floor_log2(sec)).max(0) } else { 0 };
    let offset = |d: usize, k: usize| -> isize {
        CDEF_DIRECTIONS[d][k][0] as isize * S as isize + CDEF_DIRECTIONS[d][k][1] as isize
    };
    let pri_off = [offset(dir, 0), offset(dir, 1)];
    let sec_off = [offset((dir + 2) & 7, 0), offset((dir + 2) & 7, 1), offset((dir + 6) & 7, 0), offset((dir + 6) & 7, 1)];
    let all_available = buf[..(h + 4) * S].chunks(S).all(|row| row[..w + 4].iter().all(|&v| v != UNAVAILABLE));
    let t = Taps {
        pri_off,
        sec_off,
        pri_taps: [i32::from(pri_taps[0]), i32::from(pri_taps[1])],
        sec_taps: [i32::from(sec_taps[0]), i32::from(sec_taps[1])],
        pri,
        sec,
        pri_shift,
        sec_shift,
    };
    let dst = &mut out[plane];
    if all_available {
        // Row by row, tap by tap, so that the compiler can vectorise.
        for i in 0..h {
            let row = if w == 8 { t.row::<8>(&buf, i) } else { t.row::<4>(&buf, i) };
            for j in 0..w {
                dst.set(x0 + j, y0 + i, row[j] as u16);
            }
        }
        return;
    }
    for i in 0..h {
        for j in 0..w {
            let at = ((i + 2) * S + j + 2) as isize;
            dst.set(x0 + j, y0 + i, t.filter::<true>(&buf, at) as u16);
        }
    }
}

struct Taps {
    pri_off: [isize; 2],
    sec_off: [isize; 4],
    pri_taps: [i32; 2],
    sec_taps: [i32; 2],
    pri: i32,
    sec: i32,
    pri_shift: i32,
    sec_shift: i32,
}

impl Taps {
    /// Row `i` of a block whose surroundings are all available, `W` wide.
    #[inline(always)]
    fn row<const W: usize>(&self, buf: &[i32; 144], i: usize) -> [i32; 8] {
        const S: isize = 12;
        let base = (i as isize + 2) * S + 2;
        // Samples are at most 12 bits and the sums stay below 2^12, so
        // 16-bit lanes are enough (and twice as many fit in a vector).
        let mut x = [0i16; W];
        for j in 0..W {
            x[j] = buf[base as usize + j] as i16;
        }
        let mut sum = [0i16; W];
        let mut max = x;
        let mut min = x;
        let taps = [
            (self.pri_off[0], self.pri, self.pri_shift, self.pri_taps[0]),
            (self.pri_off[1], self.pri, self.pri_shift, self.pri_taps[1]),
            (self.sec_off[0], self.sec, self.sec_shift, self.sec_taps[0]),
            (self.sec_off[1], self.sec, self.sec_shift, self.sec_taps[1]),
            (self.sec_off[2], self.sec, self.sec_shift, self.sec_taps[0]),
            (self.sec_off[3], self.sec, self.sec_shift, self.sec_taps[1]),
        ];
        for (off, thr, shift, weight) in taps {
            let (thr, shift, weight) = (thr as i16, shift as u32, weight as i16);
            for sign in [-1isize, 1] {
                let start = (base + sign * off) as usize;
                let mut p = [0i16; W];
                for j in 0..W {
                    p[j] = buf[start + j] as i16;
                }
                for j in 0..W {
                    let d = p[j] - x[j];
                    let a = d.abs();
                    let mag = (thr - (a >> shift)).max(0).min(a);
                    sum[j] += weight * if d < 0 { -mag } else { mag };
                    max[j] = max[j].max(p[j]);
                    min[j] = min[j].min(p[j]);
                }
            }
        }
        let mut out = [0i32; 8];
        for j in 0..W {
            out[j] = i32::from((x[j] + ((8 + sum[j] - i16::from(sum[j] < 0)) >> 4)).clamp(min[j], max[j]));
        }
        out
    }

    /// One output sample of 7.15.2; `CHECK` says whether some samples of
    /// the block's surroundings are unavailable.
    #[inline(always)]
    fn filter<const CHECK: bool>(&self, buf: &[i32], at: isize) -> i32 {
        let x = buf[at as usize];
        let mut sum = 0;
        let mut max = x;
        let mut min = x;
        let mut add = |p: i32, thr: i32, shift: i32, tap: i32| {
            if CHECK && p == UNAVAILABLE {
                return;
            }
            sum += tap * constrain(p - x, thr, shift);
            max = max.max(p);
            min = min.min(p);
        };
        for k in 0..2 {
            for sign in [-1isize, 1] {
                add(buf[(at + sign * self.pri_off[k]) as usize], self.pri, self.pri_shift, self.pri_taps[k]);
                add(buf[(at + sign * self.sec_off[k]) as usize], self.sec, self.sec_shift, self.sec_taps[k]);
                add(buf[(at + sign * self.sec_off[2 + k]) as usize], self.sec, self.sec_shift, self.sec_taps[k]);
            }
        }
        (x + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min, max)
    }
}

// ----- Super-resolution (7.16) ------------------------------------------------

fn upscale(fd: &FrameDecoder, input: &[Plane]) -> Vec<Plane> {
    let bd = fd.seq.bit_depth;
    let max = (1i32 << bd) - 1;
    let mut out = Vec::with_capacity(input.len());
    for (plane, src) in input.iter().enumerate() {
        let (sx, sy) = fd.sub(plane);
        let down_w = ((fd.hdr.frame_width as usize) + sx) >> sx;
        let up_w = ((fd.hdr.upscaled_width as usize) + sx) >> sx;
        let plane_h = ((fd.hdr.frame_height as usize) + sy) >> sy;
        let step = (((down_w as i64) << 14) + (up_w as i64 / 2)) / up_w as i64;
        let err = up_w as i64 * step - ((down_w as i64) << 14);
        let mut initial = (-(((up_w - down_w) as i64) << 13) + up_w as i64 / 2) / up_w as i64 + (1 << 7) - err / 2;
        initial &= (1 << 14) - 1;
        let mi_w = fd.hdr.mi_cols >> sx;
        let max_x = (mi_w * 4) as i64 - 1;
        // Keep the allocation of the input: rows below plane_h stay zero.
        let stride = up_w + 32;
        let mut dst = Plane { data: vec![0; stride * src.height], stride, height: src.height };
        for y in 0..plane_h.min(src.height) {
            let row = &src.data[y * src.stride..];
            for x in 0..up_w {
                let src_x = -(1i64 << 14) + initial + x as i64 * step;
                let px = src_x >> 14;
                let subpel = ((src_x & ((1 << 14) - 1)) >> 8) as usize;
                let f = &UPSCALE_FILTER[subpel];
                let mut sum = 0i32;
                for k in 0..8 {
                    let sxp = (px + k as i64 - 3).clamp(0, max_x) as usize;
                    sum += i32::from(row[sxp]) * i32::from(f[k]);
                }
                dst.data[y * stride + x] = ((sum + 64) >> 7).clamp(0, max) as u16;
            }
        }
        out.push(dst);
    }
    out
}

// ----- Loop restoration (7.17) -------------------------------------------------

struct Source<'a> {
    cur: &'a Plane,
    cdef: &'a Plane,
    end_x: isize,
    end_y: isize,
    stripe_start: isize,
    stripe_end: isize,
}

impl Source<'_> {
    #[inline]
    fn get(&self, x: isize, y: isize) -> i32 {
        let x = x.clamp(0, self.end_x) as usize;
        let y = y.clamp(0, self.end_y);
        if y < self.stripe_start {
            let y = y.max(self.stripe_start - 2) as usize;
            i32::from(self.cur.get(x, y))
        } else if y > self.stripe_end {
            let y = y.min(self.stripe_end + 2) as usize;
            i32::from(self.cur.get(x, y))
        } else {
            i32::from(self.cdef.get(x, y as usize))
        }
    }
}

fn loop_restoration(fd: &FrameDecoder, cur: &[Plane], cdef: &[Plane]) -> Vec<Plane> {
    let mut out: Vec<Plane> = cdef.to_vec();
    for plane in 0..fd.num_planes {
        if fd.hdr.frame_restoration_type[plane] == RESTORE_NONE {
            continue;
        }
        let (sx, sy) = fd.sub(plane);
        let unit_size = fd.hdr.loop_restoration_size[plane];
        let unit_rows = fd.lr_rows[plane];
        let unit_cols = fd.lr_cols[plane];
        let plane_w = ((fd.hdr.upscaled_width as usize) + sx) >> sx;
        let plane_h = ((fd.hdr.frame_height as usize) + sy) >> sy;
        let mut stripe = 0usize;
        loop {
            let luma_start = (stripe * 64) as isize - 8;
            let stripe_start = luma_start >> sy;
            let stripe_end = stripe_start + (64 >> sy) - 1;
            let y0 = stripe_start.max(0) as usize;
            if y0 >= plane_h {
                break;
            }
            let y1 = ((stripe_end + 1) as usize).min(plane_h);
            // The unit row of every block in this stripe.
            let unit_row = (unit_rows - 1).min((((luma_start.max(0) as usize) + 8) >> sy) / unit_size);
            for unit_col in 0..unit_cols {
                let x0 = unit_col * unit_size;
                if x0 >= plane_w {
                    break;
                }
                let x1 = if unit_col == unit_cols - 1 { plane_w } else { ((unit_col + 1) * unit_size).min(plane_w) };
                let unit = fd.lr_units[plane][unit_row * unit_cols + unit_col];
                let src = Source {
                    cur: &cur[plane],
                    cdef: &cdef[plane],
                    end_x: plane_w as isize - 1,
                    end_y: plane_h as isize - 1,
                    stripe_start,
                    stripe_end,
                };
                match unit.kind {
                    RESTORE_WIENER => wiener(fd, &src, &mut out[plane], &unit, x0, y0, x1 - x0, y1 - y0),
                    RESTORE_SGRPROJ => self_guided(fd, &src, &cdef[plane], &mut out[plane], &unit, x0, y0, x1 - x0, y1 - y0),
                    _ => {}
                }
            }
            stripe += 1;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn wiener(fd: &FrameDecoder, src: &Source, out: &mut Plane, unit: &LrUnit, x: usize, y: usize, w: usize, h: usize) {
    let bd = fd.seq.bit_depth as i32;
    let round0 = if bd == 12 { 5 } else { 3 };
    let round1 = if bd == 12 { 9 } else { 11 };
    let coef = |c: &[i32; 3]| {
        let mut f = [0i32; 7];
        f[3] = 128;
        for i in 0..3 {
            f[i] = c[i];
            f[6 - i] = c[i];
            f[3] -= 2 * c[i];
        }
        f
    };
    let vfilter = coef(&unit.wiener[0]);
    let hfilter = coef(&unit.wiener[1]);
    let offset = 1i32 << (bd + 7 - round0 - 1);
    let limit = (1i32 << (bd + 1 + 7 - round0)) - 1;
    let max = (1i32 << bd) - 1;
    let mut inter = vec![0i32; (h + 6) * w];
    for r in 0..h + 6 {
        let yy = y as isize + r as isize - 3;
        for c in 0..w {
            let mut s = 0;
            for t in 0..7 {
                s += hfilter[t] * src.get(x as isize + c as isize + t as isize - 3, yy);
            }
            let v = (s + (1 << (round0 - 1))) >> round0;
            inter[r * w + c] = v.clamp(-offset, limit - offset);
        }
    }
    for r in 0..h {
        for c in 0..w {
            let mut s = 0;
            for t in 0..7 {
                s += vfilter[t] * inter[(r + t) * w + c];
            }
            let v = (s + (1 << (round1 - 1))) >> round1;
            out.set(x + c, y + r, v.clamp(0, max) as u16);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn self_guided(fd: &FrameDecoder, src: &Source, cdef: &Plane, out: &mut Plane, unit: &LrUnit, x: usize, y: usize, w: usize, h: usize) {
    let bd = fd.seq.bit_depth;
    let set = unit.sgr_set as usize;
    let max = (1i32 << bd) - 1;
    // Source samples with a margin of 4 (r + 1 for r up to 3) around.
    const M: usize = 4;
    let pw = w + 2 * M;
    let ph = h + 2 * M;
    let mut patch = vec![0i32; pw * ph];
    for i in 0..ph {
        let yy = y as isize + i as isize - M as isize;
        for j in 0..pw {
            patch[i * pw + j] = src.get(x as isize + j as isize - M as isize, yy);
        }
    }
    // Integral images of the samples and their squares.
    let iw = pw + 1;
    let mut s1 = vec![0i64; iw * (ph + 1)];
    let mut s2 = vec![0i64; iw * (ph + 1)];
    for i in 0..ph {
        let mut row1 = 0i64;
        let mut row2 = 0i64;
        for j in 0..pw {
            let v = i64::from(patch[i * pw + j]);
            row1 += v;
            row2 += v * v;
            s1[(i + 1) * iw + j + 1] = s1[i * iw + j + 1] + row1;
            s2[(i + 1) * iw + j + 1] = s2[i * iw + j + 1] + row2;
        }
    }
    let rect = |s: &[i64], i0: usize, j0: usize, i1: usize, j1: usize| s[i1 * iw + j1] - s[i0 * iw + j1] - s[i1 * iw + j0] + s[i0 * iw + j0];
    let mut flt = [vec![0i32; w * h], vec![0i32; w * h]];
    for pass in 0..2 {
        let r = SGR_PARAMS[set][pass * 2] as usize;
        if r == 0 {
            continue;
        }
        let eps = i64::from(SGR_PARAMS[set][pass * 2 + 1]);
        let n = ((2 * r + 1) * (2 * r + 1)) as i64;
        let n2e = n * n * eps;
        let s = ((1i64 << 20) + n2e / 2) / n2e;
        let one_over_n = ((1i64 << 12) + n / 2) / n;
        let aw = w + 2;
        let mut a_arr = vec![0i32; aw * (h + 2)];
        let mut b_arr = vec![0i32; aw * (h + 2)];
        for i in 0..h + 2 {
            if pass == 0 && i % 2 == 1 {
                // Rows with even i (spec index i - 1 even) are never used.
                continue;
            }
            for j in 0..aw {
                // Spec position (i - 1, j - 1); the box around it in the
                // patch, whose origin is (-M, -M).
                let ci = i + M - 1;
                let cj = j + M - 1;
                let a = rect(&s2, ci - r, cj - r, ci + r + 1, cj + r + 1);
                let b = rect(&s1, ci - r, cj - r, ci + r + 1, cj + r + 1);
                let sh2 = 2 * (bd - 8);
                let a = if sh2 == 0 { a } else { (a + (1 << (sh2 - 1))) >> sh2 };
                let sh1 = bd - 8;
                let d = if sh1 == 0 { b } else { (b + (1 << (sh1 - 1))) >> sh1 };
                let p = (a * n - d * d).max(0);
                let z = (p * s + (1 << 19)) >> 20;
                let a2: i64 = if z >= 255 {
                    256
                } else if z == 0 {
                    1
                } else {
                    ((z << 8) + z / 2) / (z + 1)
                };
                let b2 = (256 - a2) * b * one_over_n;
                a_arr[i * aw + j] = a2 as i32;
                b_arr[i * aw + j] = ((b2 + (1 << 11)) >> 12) as i32;
            }
        }
        let f = &mut flt[pass];
        for i in 0..h {
            let shift = if pass == 0 && i & 1 == 1 { 4 } else { 5 };
            for j in 0..w {
                let mut a = 0i64;
                let mut b = 0i64;
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        let weight = if pass == 0 {
                            if (i as isize + dy) & 1 != 0 {
                                if dx == 0 { 6 } else { 5 }
                            } else {
                                0
                            }
                        } else if dx == 0 || dy == 0 {
                            4
                        } else {
                            3
                        };
                        if weight == 0 {
                            continue;
                        }
                        let ai = ((i as isize + 1 + dy) as usize) * aw + (j as isize + 1 + dx) as usize;
                        a += weight * i64::from(a_arr[ai]);
                        b += weight * i64::from(b_arr[ai]);
                    }
                }
                let v = a * i64::from(cdef.get(x + j, y + i)) + b;
                let sh = 8 + shift - 4;
                f[i * w + j] = ((v + (1 << (sh - 1))) >> sh) as i32;
            }
        }
    }
    let w0 = unit.sgr_xqd[0];
    let w1 = unit.sgr_xqd[1];
    let w2 = (1 << 7) - w0 - w1;
    let r0 = SGR_PARAMS[set][0];
    let r1 = SGR_PARAMS[set][2];
    for i in 0..h {
        for j in 0..w {
            let u = i64::from(cdef.get(x + j, y + i)) << 4;
            let mut v = i64::from(w1) * u;
            v += if r0 != 0 { i64::from(w0) * i64::from(flt[0][i * w + j]) } else { i64::from(w0) * u };
            v += if r1 != 0 { i64::from(w2) * i64::from(flt[1][i * w + j]) } else { i64::from(w2) * u };
            let s = (v + (1 << 10)) >> 11;
            out.set(x + j, y + i, s.clamp(0, i64::from(max)) as u16);
        }
    }
}
