//! Slice segment data (H.265 7.3.8) of intra pictures, parsed and
//! reconstructed in one pass: coding quadtree, intra modes, transform tree,
//! residual coding, dequantisation and inverse transform, PCM.

use super::bits::BitReader;
use super::cabac::{self, Engine, NUM_CTX};
use super::intra::{self, Refs};
use super::params::{Pps, ScalingFactors, Sps, diag_scan, tile_sizes};
use super::slice::{SegmentHeader, SliceHeader};
use super::transform;
use crate::ImageError;

/// Per 4x4 luma block flags.
pub(super) const EDGE_V: u8 = 1;
pub(super) const EDGE_H: u8 = 2;
/// PCM with pcm_loop_filter_disabled_flag, or cu_transquant_bypass: the
/// loop filters leave these samples alone.
pub(super) const NO_FILTER: u8 = 4;

/// SAO parameters of one CTB (7.4.9.3): per component the type (0 off,
/// 1 band, 2 edge), the band position or edge class, and SaoOffsetVal[1..5].
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Sao {
    pub kind: [u8; 3],
    pub pos_or_class: [u8; 3],
    pub offsets: [[i32; 4]; 3],
}

/// The picture being decoded and what the loop filters need to know
/// about it.
pub(super) struct Frame {
    pub planes: [Vec<u16>; 3],
    pub width: [usize; 3],
    pub height: [usize; 3],
    /// Size of the 4x4 block maps.
    pub w4: usize,
    pub h4: usize,
    /// QpY as i8.
    pub qp: Vec<u8>,
    pub mode: Vec<u8>,
    pub depth: Vec<u8>,
    /// Decoding region (slice and tile) a 4x4 block was decoded in; 0 = not
    /// yet decoded.
    pub tag: Vec<u32>,
    pub flags: Vec<u8>,
    pub any_no_filter: bool,
    /// Per CTB (raster order): slice index (into `slices`) or u16::MAX.
    pub ctb_slice: Vec<u16>,
    pub sao: Vec<Sao>,
    pub slices: Vec<SliceHeader>,
    // CTB layout (6.5.1).
    pub ctb_log2: u32,
    pub w_ctb: usize,
    pub h_ctb: usize,
    pub rs_to_ts: Vec<u32>,
    pub ts_to_rs: Vec<u32>,
    /// Tile id by raster address.
    pub tile_of_rs: Vec<u16>,
    /// First CTB column of the tile column of each CTB column.
    pub tile_col_start: Vec<u32>,
}

impl Frame {
    pub fn new(sps: &Sps, pps: &Pps) -> Result<Frame, ImageError> {
        let (w, h) = (sps.width as usize, sps.height as usize);
        let cw = if sps.chroma_array_type == 0 { 0 } else { w / sps.sub_width as usize };
        let ch = if sps.chroma_array_type == 0 { 0 } else { h / sps.sub_height as usize };
        let (w4, h4) = (w.div_ceil(4), h.div_ceil(4));
        let n4 = w4 * h4;
        let (w_ctb, h_ctb) = (sps.pic_width_in_ctbs as usize, sps.pic_height_in_ctbs as usize);
        let (cols, rows) = tile_sizes(pps, sps)?;
        let mut col_bd = vec![0u32];
        for &c in &cols {
            col_bd.push(col_bd.last().unwrap() + c);
        }
        let mut row_bd = vec![0u32];
        for &r in &rows {
            row_bd.push(row_bd.last().unwrap() + r);
        }
        let n_ctb = w_ctb * h_ctb;
        let mut rs_to_ts = vec![0u32; n_ctb];
        let mut tile_of_rs = vec![0u16; n_ctb];
        let mut tile_col_start = vec![0u32; w_ctb];
        for (x, t) in tile_col_start.iter_mut().enumerate() {
            let i = col_bd.iter().rposition(|&b| b as usize <= x).unwrap_or(0);
            *t = col_bd[i];
        }
        for rs in 0..n_ctb {
            let (tbx, tby) = ((rs % w_ctb) as u32, (rs / w_ctb) as u32);
            let tx = col_bd.iter().rposition(|&b| b <= tbx).unwrap_or(0).min(cols.len() - 1);
            let ty = row_bd.iter().rposition(|&b| b <= tby).unwrap_or(0).min(rows.len() - 1);
            let mut v = 0u32;
            for i in 0..tx {
                v += rows[ty] * cols[i];
            }
            for j in 0..ty {
                v += sps.pic_width_in_ctbs * rows[j];
            }
            v += (tby - row_bd[ty]) * cols[tx] + tbx - col_bd[tx];
            rs_to_ts[rs] = v;
            tile_of_rs[rs] = (ty * cols.len() + tx) as u16;
        }
        let mut ts_to_rs = vec![0u32; n_ctb];
        for (rs, &ts) in rs_to_ts.iter().enumerate() {
            ts_to_rs[ts as usize] = rs as u32;
        }
        let mid_y = 1u16 << (sps.bit_depth_y - 1);
        let mid_c = 1u16 << (sps.bit_depth_c - 1);
        Ok(Frame {
            planes: [vec![mid_y; w * h], vec![mid_c; cw * ch], vec![mid_c; cw * ch]],
            width: [w, cw, cw],
            height: [h, ch, ch],
            w4,
            h4,
            qp: vec![0; n4],
            mode: vec![1; n4],
            depth: vec![0; n4],
            tag: vec![0; n4],
            flags: vec![0; n4],
            any_no_filter: false,
            ctb_slice: vec![u16::MAX; n_ctb],
            sao: vec![Sao::default(); n_ctb],
            slices: Vec::new(),
            ctb_log2: sps.ctb_log2,
            w_ctb,
            h_ctb,
            rs_to_ts,
            ts_to_rs,
            tile_of_rs,
            tile_col_start,
        })
    }
}

/// Scan orders (6.5.3 to 6.5.5): `[scanIdx]` lists of (x, y).
struct Scans {
    /// Within a 4x4 sub-block.
    pos4: [[(u8, u8); 16]; 3],
    /// Sub-block scans for 1x1, 2x2, 4x4 and 8x8 sub-blocks.
    sub: [[Vec<(u8, u8)>; 3]; 4],
    /// sigCtx (before offsets) in scan order: `[scanIdx][k][n]`, k = prevCsbf
    /// for blocks of 8x8 and more, k = 4 for 4x4 blocks (ctxIdxMap).
    sig: [[[u8; 16]; 5]; 3],
}

fn scans() -> Scans {
    let make = |size: usize, idx: usize| -> Vec<(u8, u8)> {
        match idx {
            0 => diag_scan(size),
            1 => (0..size * size).map(|i| ((i % size) as u8, (i / size) as u8)).collect(),
            _ => (0..size * size).map(|i| ((i / size) as u8, (i % size) as u8)).collect(),
        }
    };
    let mut pos4 = [[(0, 0); 16]; 3];
    for (idx, p) in pos4.iter_mut().enumerate() {
        p.copy_from_slice(&make(4, idx));
    }
    let sub = [0, 1, 2, 3].map(|l| [0, 1, 2].map(|idx| make(1 << l, idx)));
    let mut sig = [[[0u8; 16]; 5]; 3];
    for idx in 0..3 {
        for (n, &(x, y)) in pos4[idx].iter().enumerate() {
            let p = (y as usize) * 4 + x as usize;
            for k in 0..4 {
                sig[idx][k][n] = SIG_PATTERN[k][p];
            }
            sig[idx][4][n] = CTX_IDX_MAP[p];
        }
    }
    Scans { pos4, sub, sig }
}

/// ctxIdxMap for sig_coeff_flag in 4x4 blocks (9.3.4.2.5).
const CTX_IDX_MAP: [u8; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];

/// sigCtx by prevCsbf and position in the sub-block (9.3.4.2.5).
const SIG_PATTERN: [[u8; 16]; 4] = {
    let mut t = [[0u8; 16]; 4];
    let mut i = 0;
    while i < 16 {
        let (x, y) = (i % 4, i / 4);
        t[0][i] = if x + y == 0 { 2 } else if x + y < 3 { 1 } else { 0 };
        t[1][i] = if y == 0 { 2 } else if y == 1 { 1 } else { 0 };
        t[2][i] = if x == 0 { 2 } else if x == 1 { 1 } else { 0 };
        t[3][i] = 2;
        i += 1;
    }
    t
};

const ZERO16: [u8; 16] = [0; 16];

const LEVEL_SCALE: [i64; 6] = [40, 45, 51, 57, 64, 72];

/// QpC as a function of qPi for ChromaArrayType 1 (Table 8-10).
pub(super) fn chroma_qp_table(qpi: i32) -> i32 {
    const T: [i32; 14] = [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37];
    if qpi < 30 {
        qpi
    } else if qpi > 43 {
        qpi - 6
    } else {
        T[(qpi - 30) as usize]
    }
}

/// Intra prediction mode 4:2:2 mapping (Table 8-3).
const MODE_422: [u8; 35] = [
    0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24, 24, 25, 25, 26, 27, 27,
    28, 28, 29, 29, 30, 31,
];

struct Cu {
    x0: usize,
    y0: usize,
    log2: u32,
    bypass: bool,
    intra_split: bool,
    max_trafo_depth: u32,
    chroma_mode: [u8; 4],
    chroma_dm: [bool; 4],
}

/// Decodes the slice segments of one picture.
pub(super) struct PicDecoder<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    pub frame: Frame,
    scans: Scans,
    scaling: Option<&'a ScalingFactors>,
    wpp_store: ([u8; NUM_CTX], [u8; 4]),
    ds_store: ([u8; NUM_CTX], [u8; 4]),
    qp_prev: i32,
    region: u32,
    slice_idx: usize,
    slice_addr_rs: usize,
    sh: SliceHeader,
    // Per slice segment.
    ctx: [u8; NUM_CTX],
    stat_coeff: [u8; 4],
    // Quantisation state.
    qp_y: i32,
    qp_pred: i32,
    is_cu_qp_delta_coded: bool,
    cu_qp_delta: i32,
    is_cu_chroma_qp_offset_coded: bool,
    cu_qp_offset: [i32; 2],
    log2_min_cu_qp_delta: u32,
    log2_min_cu_chroma_qp_offset: u32,
    // Buffers.
    coeffs: Vec<i32>,
    res_y: Vec<i32>,
    refs: Refs,
    pub segments_decoded: usize,
}

const MAX_TAG_REGIONS: u32 = u32::MAX - 1;

impl<'a> PicDecoder<'a> {
    pub fn new(sps: &'a Sps, pps: &'a Pps) -> Result<Self, ImageError> {
        if sps.extended_precision {
            return Err(ImageError::Unsupported("HEVC extended precision"));
        }
        let frame = Frame::new(sps, pps)?;
        let scaling = if sps.scaling_list_enabled {
            pps.scaling.as_deref().or(sps.scaling.as_deref())
        } else {
            None
        };
        Ok(PicDecoder {
            sps,
            pps,
            frame,
            scans: scans(),
            scaling,
            wpp_store: ([0; NUM_CTX], [0; 4]),
            ds_store: ([0; NUM_CTX], [0; 4]),
            qp_prev: 26,
            region: 0,
            slice_idx: 0,
            slice_addr_rs: 0,
            sh: SliceHeader::default(),
            ctx: [0; NUM_CTX],
            stat_coeff: [0; 4],
            qp_y: 26,
            qp_pred: 26,
            is_cu_qp_delta_coded: false,
            cu_qp_delta: 0,
            is_cu_chroma_qp_offset_coded: false,
            cu_qp_offset: [0; 2],
            log2_min_cu_qp_delta: sps.ctb_log2 - pps.diff_cu_qp_delta_depth.min(sps.ctb_log2 - sps.min_cb_log2),
            log2_min_cu_chroma_qp_offset: sps.ctb_log2
                - pps.diff_cu_chroma_qp_offset_depth.min(sps.ctb_log2 - sps.min_cb_log2),
            coeffs: vec![0; 32 * 32],
            res_y: vec![0; 32 * 32],
            refs: Refs::new(),
            segments_decoded: 0,
        })
    }

    fn init_contexts(&mut self) {
        self.ctx = cabac::init_contexts(self.sh.qp_y);
        self.stat_coeff = [0; 4];
    }

    fn next_region(&mut self) {
        self.region = (self.region + 1).min(MAX_TAG_REGIONS);
    }

    /// Context set-up before a CTU that starts a slice segment, a tile or
    /// (with WPP) a CTB row (9.3.1, 9.3.2).
    fn start_ctu(&mut self, ts: usize, first_in_segment: bool, dependent: bool) {
        let f = &self.frame;
        let rs = f.ts_to_rs[ts] as usize;
        let x = rs % f.w_ctb;
        let first_in_tile = ts == 0 || f.tile_of_rs[rs] != f.tile_of_rs[f.ts_to_rs[ts - 1] as usize];
        if first_in_tile {
            self.next_region();
            self.init_contexts();
            self.qp_prev = self.sh.qp_y;
        } else if self.pps.entropy_coding_sync && x as u32 == f.tile_col_start[x] {
            self.qp_prev = self.sh.qp_y;
            let y = rs / f.w_ctb;
            let tr_available = y > 0 && x + 1 < f.w_ctb && {
                let xl = (x + 1) << f.ctb_log2;
                let yl = (y - 1) << f.ctb_log2;
                f.tag[(yl >> 2) * f.w4 + (xl >> 2)] == self.region
            };
            if tr_available {
                self.ctx = self.wpp_store.0;
                self.stat_coeff = self.wpp_store.1;
            } else {
                self.init_contexts();
            }
        } else if first_in_segment {
            if dependent {
                self.ctx = self.ds_store.0;
                self.stat_coeff = self.ds_store.1;
            } else {
                self.init_contexts();
            }
        }
    }

    /// Decodes one slice segment; `rbsp` is the NAL payload after the
    /// two-byte header.
    pub fn decode_segment(&mut self, hdr: &SegmentHeader, rbsp: &[u8]) -> Result<(), ImageError> {
        let n_ctb = self.frame.w_ctb * self.frame.h_ctb;
        if let Some(sh) = &hdr.slice {
            if self.frame.slices.len() >= u16::MAX as usize - 1 {
                return Err(ImageError::Invalid("HEVC: too many slices"));
            }
            self.frame.slices.push(sh.clone());
            self.slice_idx = self.frame.slices.len() - 1;
            self.slice_addr_rs = hdr.address as usize;
            self.sh = sh.clone();
            self.next_region();
            self.qp_prev = sh.qp_y;
        } else if self.frame.slices.is_empty() {
            return Err(ImageError::Invalid("HEVC: dependent slice segment first"));
        }
        let mut ts = self.frame.rs_to_ts[hdr.address as usize] as usize;
        let mut e = Engine::new(rbsp, hdr.data_offset);
        self.start_ctu(ts, true, hdr.dependent);
        loop {
            let rs = self.frame.ts_to_rs[ts] as usize;
            if self.frame.ctb_slice[rs] != u16::MAX {
                return Err(ImageError::Invalid("HEVC: CTB decoded twice"));
            }
            self.ctu(&mut e, rs, rbsp);
            let end = e.terminate() == 1;
            let x = rs % self.frame.w_ctb;
            if self.pps.entropy_coding_sync && x as u32 == self.frame.tile_col_start[x] + 1 {
                self.wpp_store = (self.ctx, self.stat_coeff);
            }
            ts += 1;
            if end {
                if self.pps.dependent_slice_segments_enabled {
                    self.ds_store = (self.ctx, self.stat_coeff);
                }
                break;
            }
            if ts >= n_ctb || e.overrun() {
                break;
            }
            let f = &self.frame;
            let next_rs = f.ts_to_rs[ts] as usize;
            let nx = next_rs % f.w_ctb;
            if f.tile_of_rs[next_rs] != f.tile_of_rs[rs]
                || (self.pps.entropy_coding_sync && nx as u32 == f.tile_col_start[nx])
            {
                let _end_of_subset = e.terminate();
                let pos = e.aligned_pos();
                e.restart(pos);
                self.start_ctu(ts, false, false);
            }
        }
        self.segments_decoded += 1;
        Ok(())
    }

    fn ctu(&mut self, e: &mut Engine, rs: usize, rbsp: &[u8]) {
        let f = &mut self.frame;
        f.ctb_slice[rs] = self.slice_idx as u16;
        let rx = rs % f.w_ctb;
        let ry = rs / f.w_ctb;
        if self.sh.sao_luma || self.sh.sao_chroma {
            self.sao_syntax(e, rs, rx, ry);
        }
        let log2 = self.frame.ctb_log2;
        self.coding_quadtree(e, rx << log2, ry << log2, log2, 0, rbsp);
    }

    fn sao_syntax(&mut self, e: &mut Engine, rs: usize, rx: usize, ry: usize) {
        let f = &self.frame;
        let w = f.w_ctb;
        let tile = f.tile_of_rs[rs];
        let mut merge_left = false;
        if rx > 0 && rs > self.slice_addr_rs && f.tile_of_rs[rs - 1] == tile {
            merge_left = e.decision(&mut self.ctx[cabac::SAO_MERGE]) == 1;
        }
        let mut merge_up = false;
        if ry > 0 && !merge_left && rs - w >= self.slice_addr_rs && f.tile_of_rs[rs - w] == tile {
            merge_up = e.decision(&mut self.ctx[cabac::SAO_MERGE]) == 1;
        }
        if merge_left {
            self.frame.sao[rs] = self.frame.sao[rs - 1];
            return;
        }
        if merge_up {
            self.frame.sao[rs] = self.frame.sao[rs - w];
            return;
        }
        let mut sao = Sao::default();
        let ncomp = if self.sps.chroma_array_type != 0 { 3 } else { 1 };
        for c in 0..ncomp {
            if !((self.sh.sao_luma && c == 0) || (self.sh.sao_chroma && c > 0)) {
                continue;
            }
            if c < 2 {
                let kind = if e.decision(&mut self.ctx[cabac::SAO_TYPE]) == 0 {
                    0
                } else if e.bypass() == 0 {
                    1
                } else {
                    2
                };
                sao.kind[c] = kind;
            } else {
                sao.kind[2] = sao.kind[1];
            }
            if sao.kind[c] == 0 {
                continue;
            }
            let bd = if c == 0 { self.sps.bit_depth_y } else { self.sps.bit_depth_c };
            let cmax = (1u32 << (bd.min(10) - 5)) - 1;
            let mut abs = [0i32; 4];
            for a in abs.iter_mut() {
                let mut v = 0;
                while v < cmax && e.bypass() == 1 {
                    v += 1;
                }
                *a = v as i32;
            }
            let scale = if c == 0 { self.pps.log2_sao_offset_scale_luma } else { self.pps.log2_sao_offset_scale_chroma };
            if sao.kind[c] == 1 {
                for a in abs.iter_mut() {
                    if *a != 0 && e.bypass() == 1 {
                        *a = -*a;
                    }
                }
                sao.pos_or_class[c] = e.bypass_bits(5) as u8;
                for i in 0..4 {
                    sao.offsets[c][i] = abs[i] << scale;
                }
            } else {
                if c == 0 {
                    sao.pos_or_class[0] = e.bypass_bits(2) as u8;
                } else if c == 1 {
                    sao.pos_or_class[1] = e.bypass_bits(2) as u8;
                } else {
                    sao.pos_or_class[2] = sao.pos_or_class[1];
                }
                sao.offsets[c] = [abs[0] << scale, abs[1] << scale, -(abs[2] << scale), -(abs[3] << scale)];
            }
        }
        self.frame.sao[rs] = sao;
    }

    #[inline]
    fn available(&self, x: isize, y: isize) -> bool {
        if x < 0 || y < 0 || x as usize >= self.frame.width[0] || y as usize >= self.frame.height[0] {
            return false;
        }
        let f = &self.frame;
        f.tag[(y as usize >> 2) * f.w4 + (x as usize >> 2)] == self.region
    }

    fn coding_quadtree(&mut self, e: &mut Engine, x0: usize, y0: usize, log2: u32, depth: u32, rbsp: &[u8]) {
        let size = 1usize << log2;
        let (w, h) = (self.frame.width[0], self.frame.height[0]);
        let split = if x0 + size <= w && y0 + size <= h && log2 > self.sps.min_cb_log2 {
            let f = &self.frame;
            let mut inc = 0;
            if self.available(x0 as isize - 1, y0 as isize)
                && u32::from(f.depth[(y0 >> 2) * f.w4 + ((x0 - 1) >> 2)]) > depth
            {
                inc += 1;
            }
            if self.available(x0 as isize, y0 as isize - 1)
                && u32::from(f.depth[((y0 - 1) >> 2) * f.w4 + (x0 >> 2)]) > depth
            {
                inc += 1;
            }
            e.decision(&mut self.ctx[cabac::SPLIT_CU + inc]) == 1
        } else {
            log2 > self.sps.min_cb_log2
        };
        if log2 >= self.log2_min_cu_qp_delta {
            self.is_cu_qp_delta_coded = false;
            self.cu_qp_delta = 0;
            self.start_quant_group(x0, y0);
        }
        if self.sh.cu_chroma_qp_offset_enabled && log2 >= self.log2_min_cu_chroma_qp_offset {
            self.is_cu_chroma_qp_offset_coded = false;
        }
        if split {
            let half = size >> 1;
            let (x1, y1) = (x0 + half, y0 + half);
            self.coding_quadtree(e, x0, y0, log2 - 1, depth + 1, rbsp);
            if x1 < w {
                self.coding_quadtree(e, x1, y0, log2 - 1, depth + 1, rbsp);
            }
            if y1 < h {
                self.coding_quadtree(e, x0, y1, log2 - 1, depth + 1, rbsp);
            }
            if x1 < w && y1 < h {
                self.coding_quadtree(e, x1, y1, log2 - 1, depth + 1, rbsp);
            }
        } else {
            self.coding_unit(e, x0, y0, log2, depth, rbsp);
        }
    }

    /// qPY_PRED for a quantisation group starting at (xQg, yQg) (8.6.1).
    fn start_quant_group(&mut self, xq: usize, yq: usize) {
        let mask = (1usize << self.frame.ctb_log2) - 1;
        let f = &self.frame;
        let a = if xq & mask != 0 { i32::from(f.qp[(yq >> 2) * f.w4 + ((xq - 1) >> 2)] as i8) } else { self.qp_prev };
        let b = if yq & mask != 0 { i32::from(f.qp[((yq - 1) >> 2) * f.w4 + (xq >> 2)] as i8) } else { self.qp_prev };
        self.qp_pred = (a + b + 1) >> 1;
        self.qp_y = self.qp_pred;
    }

    fn update_qp(&mut self) {
        let off = 6 * (self.sps.bit_depth_y as i32 - 8);
        // CuQpDeltaVal is limited to -(26 + off / 2) ..= 25 + off / 2 (7.4.9.14).
        let delta = self.cu_qp_delta.clamp(-(26 + off / 2), 25 + off / 2);
        self.qp_y = (self.qp_pred + delta + 52 + 2 * off).rem_euclid(52 + off) - off;
    }

    /// Fills a CU-sized region of a 4x4 map.
    fn fill_map(map: &mut [u8], w4: usize, x0: usize, y0: usize, wl: usize, hl: usize, v: u8, (fw, fh): (usize, usize)) {
        let x1 = ((x0 + wl).min(fw)).div_ceil(4);
        let y1 = ((y0 + hl).min(fh)).div_ceil(4);
        for by in y0 >> 2..y1 {
            map[by * w4 + (x0 >> 2)..by * w4 + x1].fill(v);
        }
    }

    fn coding_unit(&mut self, e: &mut Engine, x0: usize, y0: usize, log2: u32, depth: u32, rbsp: &[u8]) {
        let n = 1usize << log2;
        let bypass = self.pps.transquant_bypass_enabled && e.decision(&mut self.ctx[cabac::TRANSQUANT_BYPASS]) == 1;
        let mut intra_split = false;
        if log2 == self.sps.min_cb_log2 {
            intra_split = e.decision(&mut self.ctx[cabac::PART_MODE]) == 0;
        }
        let dims = (self.frame.width[0], self.frame.height[0]);
        let w4 = self.frame.w4;
        Self::fill_map(&mut self.frame.depth, w4, x0, y0, n, n, depth as u8, dims);
        let mut pcm = false;
        if !intra_split
            && self.sps.pcm_enabled
            && log2 >= self.sps.pcm_min_log2
            && log2 <= self.sps.pcm_max_log2
        {
            pcm = e.terminate() == 1;
        }
        let no_filter = bypass || (pcm && self.sps.pcm_loop_filter_disabled);
        if pcm {
            self.pcm_sample(e, x0, y0, log2, rbsp);
            Self::fill_map(&mut self.frame.mode, w4, x0, y0, n, n, 1, dims);
        } else {
            let mut cu = Cu {
                x0,
                y0,
                log2,
                bypass,
                intra_split,
                max_trafo_depth: self.sps.max_transform_hierarchy_depth_intra + u32::from(intra_split),
                chroma_mode: [0; 4],
                chroma_dm: [false; 4],
            };
            self.intra_modes(e, &mut cu);
            self.transform_tree(e, &cu, x0, y0, x0, y0, log2, 0, 0, [false; 2], [false; 2]);
        }
        // The CU's QpY (8.6.1) for deblocking and QP prediction.
        Self::fill_map(&mut self.frame.qp, w4, x0, y0, n, n, self.qp_y as i8 as u8, dims);
        self.qp_prev = self.qp_y;
        if no_filter {
            self.frame.any_no_filter = true;
            let x1 = (x0 + n).min(dims.0).div_ceil(4);
            let y1 = (y0 + n).min(dims.1).div_ceil(4);
            for by in y0 >> 2..y1 {
                for bx in x0 >> 2..x1 {
                    self.frame.flags[by * w4 + bx] |= NO_FILTER;
                }
            }
        }
        if pcm {
            self.tag_and_edges(x0, y0, n, true, true);
        }
    }

    fn pcm_sample(&mut self, e: &mut Engine, x0: usize, y0: usize, log2: u32, rbsp: &[u8]) {
        let pos = e.aligned_pos().min(rbsp.len());
        let mut r = BitReader::new(&rbsp[pos..]);
        let n = 1usize << log2;
        let comps = if self.sps.chroma_array_type == 0 { 1 } else { 3 };
        for c in 0..comps {
            let (pbd, bd, sw, sh) = if c == 0 {
                (self.sps.pcm_bit_depth_y, self.sps.bit_depth_y, 1, 1)
            } else {
                (self.sps.pcm_bit_depth_c, self.sps.bit_depth_c, self.sps.sub_width as usize, self.sps.sub_height as usize)
            };
            let (xc, yc, wc, hc) = (x0 / sw, y0 / sh, n / sw, n / sh);
            let stride = self.frame.width[c];
            let plane = &mut self.frame.planes[c];
            for y in 0..hc {
                for x in 0..wc {
                    let v = r.bits(pbd) << (bd - pbd);
                    if yc + y < self.frame.height[c] && xc + x < stride {
                        plane[(yc + y) * stride + xc + x] = v as u16;
                    }
                }
            }
        }
        let next = pos + r.bit_pos().div_ceil(8);
        e.restart(next);
    }

    /// prev_intra_luma_pred_flag, mpm_idx, rem_intra_luma_pred_mode and
    /// intra_chroma_pred_mode, with the mode derivation (8.4.2, 8.4.3).
    fn intra_modes(&mut self, e: &mut Engine, cu: &mut Cu) {
        let n = 1usize << cu.log2;
        let (npb, pb) = if cu.intra_split { (4, n / 2) } else { (1, n) };
        let mut prev = [false; 4];
        for p in prev.iter_mut().take(npb) {
            *p = e.decision(&mut self.ctx[cabac::PREV_INTRA_LUMA]) == 1;
        }
        let ctb_mask = !((1usize << self.frame.ctb_log2) - 1);
        let dims = (self.frame.width[0], self.frame.height[0]);
        let mut luma = [0u8; 4];
        for i in 0..npb {
            let xp = cu.x0 + (i & 1) * pb;
            let yp = cu.y0 + (i >> 1) * pb;
            let w4 = self.frame.w4;
            let cand = |s: &Self, xn: isize, yn: isize, above: bool| -> u8 {
                let inside_cu = xn >= cu.x0 as isize && yn >= cu.y0 as isize;
                if !inside_cu && !s.available(xn, yn) {
                    return 1;
                }
                if above && (yn as usize) < (yp & ctb_mask) {
                    return 1;
                }
                s.frame.mode[(yn as usize >> 2) * w4 + (xn as usize >> 2)]
            };
            let a = cand(self, xp as isize - 1, yp as isize, false);
            let b = cand(self, xp as isize, yp as isize - 1, true);
            let mut list = if a == b {
                if a < 2 { [0, 1, 26] } else { [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)] }
            } else {
                let c = if a != 0 && b != 0 {
                    0
                } else if a != 1 && b != 1 {
                    1
                } else {
                    26
                };
                [a, b, c]
            };
            let mode = if prev[i] {
                let idx = if e.bypass() == 0 { 0 } else if e.bypass() == 0 { 1 } else { 2 };
                list[idx]
            } else {
                let mut m = e.bypass_bits(5) as u8;
                list.sort_unstable();
                for &c in &list {
                    if m >= c {
                        m += 1;
                    }
                }
                m
            };
            luma[i] = mode;
            Self::fill_map(&mut self.frame.mode, w4, xp, yp, pb, pb, mode, dims);
        }
        let cat = self.sps.chroma_array_type;
        if cat == 0 {
            return;
        }
        let nchroma = if cat == 3 { npb } else { 1 };
        for i in 0..nchroma {
            let syntax = if e.decision(&mut self.ctx[cabac::INTRA_CHROMA]) == 0 { 4 } else { e.bypass_bits(2) };
            let lm = luma[i];
            let mut m = match syntax {
                0 => 0,
                1 => 26,
                2 => 10,
                3 => 1,
                _ => lm,
            };
            if syntax < 4 && m == lm {
                m = 34;
            }
            if cat == 2 {
                m = MODE_422[m as usize];
            }
            cu.chroma_mode[i] = m;
            cu.chroma_dm[i] = syntax == 4;
        }
    }

    /// Marks a decoded luma area for availability, and its left and top
    /// edges for deblocking (8.7.2.3).
    fn tag_and_edges(&mut self, x0: usize, y0: usize, n: usize, cu_left: bool, cu_top: bool) {
        let f = &mut self.frame;
        let (w, h) = (f.width[0], f.height[0]);
        let x1 = (x0 + n).min(w).div_ceil(4);
        let y1 = (y0 + n).min(h).div_ceil(4);
        let w4 = f.w4;
        for by in y0 >> 2..y1 {
            f.tag[by * w4 + (x0 >> 2)..by * w4 + x1].fill(self.region);
        }
        if self.sh.deblocking_disabled {
            return;
        }
        let ctb_mask = (1usize << f.ctb_log2) - 1;
        let edge_ok = |f: &Frame, xn: usize, yn: usize, at_cu: bool, ctb_edge: bool| -> bool {
            if !at_cu || !ctb_edge {
                return true;
            }
            let rs_cur = (y0 >> f.ctb_log2) * f.w_ctb + (x0 >> f.ctb_log2);
            let rs_nb = (yn >> f.ctb_log2) * f.w_ctb + (xn >> f.ctb_log2);
            if !self.pps.loop_filter_across_tiles && f.tile_of_rs[rs_cur] != f.tile_of_rs[rs_nb] {
                return false;
            }
            if !self.sh.loop_filter_across_slices && f.ctb_slice[rs_cur] != f.ctb_slice[rs_nb] {
                return false;
            }
            true
        };
        if x0 > 0 && x0.is_multiple_of(8) && edge_ok(f, x0 - 1, y0, cu_left, x0 & ctb_mask == 0) {
            for by in y0 >> 2..y1 {
                f.flags[by * w4 + (x0 >> 2)] |= EDGE_V;
            }
        }
        if y0 > 0 && y0.is_multiple_of(8) && edge_ok(f, x0, y0 - 1, cu_top, y0 & ctb_mask == 0) {
            for bx in x0 >> 2..x1 {
                f.flags[(y0 >> 2) * w4 + bx] |= EDGE_H;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_tree(
        &mut self,
        e: &mut Engine,
        cu: &Cu,
        x0: usize,
        y0: usize,
        xbase: usize,
        ybase: usize,
        log2: u32,
        depth: u32,
        blk: u32,
        parent_cb: [bool; 2],
        parent_cr: [bool; 2],
    ) {
        let sps = self.sps;
        let split = if log2 <= sps.max_tb_log2
            && log2 > sps.min_tb_log2
            && depth < cu.max_trafo_depth
            && !(cu.intra_split && depth == 0)
        {
            e.decision(&mut self.ctx[cabac::SPLIT_TRANSFORM + 5 - log2 as usize]) == 1
        } else {
            log2 > sps.max_tb_log2 || (cu.intra_split && depth == 0)
        };
        let cat = sps.chroma_array_type;
        let mut cb = [false; 2];
        let mut cr = [false; 2];
        if (log2 > 2 && cat != 0) || cat == 3 {
            let ctx = cabac::CBF_CHROMA + depth as usize;
            let two = cat == 2 && (!split || log2 == 3);
            if depth == 0 || parent_cb[0] {
                cb[0] = e.decision(&mut self.ctx[ctx]) == 1;
                if two {
                    cb[1] = e.decision(&mut self.ctx[ctx]) == 1;
                }
            }
            if depth == 0 || parent_cr[0] {
                cr[0] = e.decision(&mut self.ctx[ctx]) == 1;
                if two {
                    cr[1] = e.decision(&mut self.ctx[ctx]) == 1;
                }
            }
        }
        if split {
            let half = 1usize << (log2 - 1);
            for i in 0..4u32 {
                let x = x0 + (i as usize & 1) * half;
                let y = y0 + (i as usize >> 1) * half;
                self.transform_tree(e, cu, x, y, x0, y0, log2 - 1, depth + 1, i, cb, cr);
            }
        } else {
            let cbf_luma = e.decision(&mut self.ctx[cabac::CBF_LUMA + usize::from(depth == 0)]) == 1;
            self.transform_unit(e, cu, x0, y0, xbase, ybase, log2, blk, cbf_luma, cb, cr, parent_cb, parent_cr);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_unit(
        &mut self,
        e: &mut Engine,
        cu: &Cu,
        x0: usize,
        y0: usize,
        xbase: usize,
        ybase: usize,
        log2: u32,
        blk: u32,
        cbf_luma: bool,
        cb: [bool; 2],
        cr: [bool; 2],
        parent_cb: [bool; 2],
        parent_cr: [bool; 2],
    ) {
        let sps = self.sps;
        let cat = sps.chroma_array_type;
        let n = 1usize << log2;
        let small = cat != 3 && log2 == 2;
        let (ccb, ccr) = if small { (parent_cb, parent_cr) } else { (cb, cr) };
        let cbf_chroma = cat != 0 && (ccb[0] || ccr[0] || (cat == 2 && (ccb[1] || ccr[1])));
        if cbf_luma || cbf_chroma {
            if self.pps.cu_qp_delta_enabled && !self.is_cu_qp_delta_coded {
                let mut v = 0u32;
                while v < 5 && e.decision(&mut self.ctx[cabac::CU_QP_DELTA + usize::from(v > 0)]) == 1 {
                    v += 1;
                }
                if v == 5 {
                    // EG0 suffix.
                    let mut k = 0;
                    while k < 32 && e.bypass() == 1 {
                        v = v.saturating_add(1 << k);
                        k += 1;
                    }
                    v = v.saturating_add(e.bypass_bits(k));
                }
                let mut d = v.min(1000) as i32;
                if d != 0 && e.bypass() == 1 {
                    d = -d;
                }
                self.is_cu_qp_delta_coded = true;
                self.cu_qp_delta = d;
                self.update_qp();
            }
            if self.sh.cu_chroma_qp_offset_enabled && cbf_chroma && !cu.bypass && !self.is_cu_chroma_qp_offset_coded {
                let flag = e.decision(&mut self.ctx[cabac::CHROMA_QP_OFFSET_FLAG]) == 1;
                let len = self.pps.cb_qp_offset_list.len();
                let mut idx = 0;
                if flag && len > 1 {
                    while idx < len - 1 && e.decision(&mut self.ctx[cabac::CHROMA_QP_OFFSET_IDX]) == 1 {
                        idx += 1;
                    }
                }
                self.cu_qp_offset = if flag {
                    [self.pps.cb_qp_offset_list[idx], self.pps.cr_qp_offset_list[idx]]
                } else {
                    [0, 0]
                };
                self.is_cu_chroma_qp_offset_coded = true;
            }
        }
        // Luma.
        let f = &self.frame;
        let luma_mode = u32::from(f.mode[(y0 >> 2) * f.w4 + (x0 >> 2)]);
        self.predict(0, x0, y0, n, luma_mode, cu.bypass);
        let mut has_res_y = false;
        if cbf_luma {
            self.residual_coding(e, log2, 0, luma_mode, cu.bypass);
            self.add_residual(0, x0, y0, n);
            has_res_y = true;
        }
        self.tag_and_edges(x0, y0, n, x0 == cu.x0, y0 == cu.y0);
        if cat == 0 {
            return;
        }
        let (sw, sh) = (sps.sub_width as usize, sps.sub_height as usize);
        let pb_idx = if cu.intra_split && cat == 3 {
            usize::from(x0 >= cu.x0 + (1 << (cu.log2 - 1))) + 2 * usize::from(y0 >= cu.y0 + (1 << (cu.log2 - 1)))
        } else {
            0
        };
        let cmode = u32::from(cu.chroma_mode[pb_idx]);
        let parts = if cat == 2 { 2 } else { 1 };
        if !small {
            let log2c = if cat == 3 { log2 } else { log2 - 1 };
            let nc = 1usize << log2c;
            let (xc, yc) = (x0 / sw, y0 / sh);
            let ccp = self.pps.cross_component_prediction && cbf_luma && cu.chroma_dm[pb_idx];
            if has_res_y && ccp {
                self.res_y[..n * n].copy_from_slice(&self.coeffs[..n * n]);
            }
            for (c, flags) in [(1usize, cb), (2usize, cr)] {
                let mut scale = 0;
                if ccp {
                    scale = self.cross_comp_pred(e, c - 1);
                }
                for t in 0..parts {
                    let yt = yc + t * nc;
                    self.predict(c, xc, yt, nc, cmode, cu.bypass);
                    if flags[t] {
                        self.residual_coding(e, log2c, c, cmode, cu.bypass);
                        if scale != 0 {
                            self.add_cross(nc, scale);
                        }
                        self.add_residual(c, xc, yt, nc);
                    } else if scale != 0 {
                        self.coeffs[..nc * nc].fill(0);
                        self.add_cross(nc, scale);
                        self.add_residual(c, xc, yt, nc);
                    }
                }
            }
        } else if blk == 3 {
            let (xc, yc) = (xbase / sw, ybase / sh);
            for (c, flags) in [(1usize, parent_cb), (2usize, parent_cr)] {
                for t in 0..parts {
                    let yt = yc + t * 4;
                    self.predict(c, xc, yt, 4, cmode, cu.bypass);
                    if flags[t] {
                        self.residual_coding(e, 2, c, cmode, cu.bypass);
                        self.add_residual(c, xc, yt, 4);
                    }
                }
            }
        }
    }

    /// cross_comp_pred (7.3.8.12): ResScaleVal.
    fn cross_comp_pred(&mut self, e: &mut Engine, c: usize) -> i32 {
        let mut v = 0;
        while v < 4 && e.decision(&mut self.ctx[cabac::LOG2_RES_SCALE + 4 * c + v]) == 1 {
            v += 1;
        }
        if v == 0 {
            return 0;
        }
        let sign = e.decision(&mut self.ctx[cabac::RES_SCALE_SIGN + c]);
        (1 << (v - 1)) * (1 - 2 * sign as i32)
    }

    /// Cross-component prediction (7.3.8.12, 8.6.6): adds the scaled luma
    /// residual to the chroma residual in `coeffs`.
    fn add_cross(&mut self, n: usize, scale: i32) {
        let (bdy, bdc) = (self.sps.bit_depth_y, self.sps.bit_depth_c);
        for i in 0..n * n {
            self.coeffs[i] += (scale * ((self.res_y[i] << bdc) >> bdy)) >> 3;
        }
    }

    /// Intra prediction of one block of component `c` at (xc, yc) in that
    /// component's samples.
    fn predict(&mut self, c: usize, xc: usize, yc: usize, n: usize, mode: u32, bypass: bool) {
        let sps = self.sps;
        let (sw, sh) = if c == 0 { (1, 1) } else { (sps.sub_width as usize, sps.sub_height as usize) };
        let bd = if c == 0 { sps.bit_depth_y } else { sps.bit_depth_c };
        let f = &self.frame;
        let stride = f.width[c];
        let plane = &f.planes[c];
        let (ux, uy) = (4 / sw, 4 / sh);
        let center = 2 * n;
        let r = &mut self.refs;
        let w4 = f.w4;
        let (wl, hl) = (f.width[0], f.height[0]);
        let region = self.region;
        let avail = |xn: usize, yn: usize| -> bool {
            let (xl, yl) = (xn * sw, yn * sh);
            xl < wl && yl < hl && f.tag[(yl >> 2) * w4 + (xl >> 2)] == region
        };
        // Left column, bottom to top.
        if xc > 0 {
            let mut y = 0;
            while y < 2 * n {
                let a = avail(xc - 1, yc + y);
                for k in 0..uy {
                    let i = center - 1 - (y + k);
                    r.avail[i] = a;
                    if a {
                        r.line[i] = plane[(yc + y + k) * stride + xc - 1];
                    }
                }
                y += uy;
            }
        } else {
            r.avail[..center].fill(false);
        }
        let corner = xc > 0 && yc > 0 && avail(xc - 1, yc - 1);
        r.avail[center] = corner;
        if corner {
            r.line[center] = plane[(yc - 1) * stride + xc - 1];
        }
        if yc > 0 {
            let mut x = 0;
            let row = (yc - 1) * stride;
            while x < 2 * n {
                let a = avail(xc + x, yc - 1);
                for k in 0..ux {
                    let i = center + 1 + x + k;
                    r.avail[i] = a;
                    if a {
                        r.line[i] = plane[row + xc + x + k];
                    }
                }
                x += ux;
            }
        } else {
            r.avail[center + 1..=4 * n].fill(false);
        }
        intra::substitute(r, n, bd);
        if (c == 0 || sps.chroma_array_type == 3) && !sps.intra_smoothing_disabled {
            intra::filter(r, n, mode, c == 0 && sps.strong_intra_smoothing, bd);
        }
        let edge = c == 0 && n < 32 && !(sps.implicit_rdpcm && bypass && mode != 1);
        let plane = &mut self.frame.planes[c];
        intra::predict(&self.refs, n, mode, &mut plane[yc * stride + xc..], stride, edge, bd);
    }

    /// Adds the residual in `coeffs` to the prediction.
    fn add_residual(&mut self, c: usize, xc: usize, yc: usize, n: usize) {
        let bd = if c == 0 { self.sps.bit_depth_y } else { self.sps.bit_depth_c };
        let max = (1i32 << bd) - 1;
        let stride = self.frame.width[c];
        let plane = &mut self.frame.planes[c];
        for y in 0..n {
            let row = &mut plane[(yc + y) * stride + xc..(yc + y) * stride + xc + n];
            let res = &self.coeffs[y * n..y * n + n];
            for (p, &r) in row.iter_mut().zip(res) {
                *p = (i32::from(*p) + r).clamp(0, max) as u16;
            }
        }
    }

    /// Qp' of component `c` for the current CU (8.6.1).
    fn qp_prime(&self, c: usize) -> i32 {
        let sps = self.sps;
        let off_y = 6 * (sps.bit_depth_y as i32 - 8);
        if c == 0 {
            return self.qp_y + off_y;
        }
        let off_c = 6 * (sps.bit_depth_c as i32 - 8);
        let offset = if c == 1 {
            self.pps.cb_qp_offset + self.sh.cb_qp_offset + self.cu_qp_offset[0]
        } else {
            self.pps.cr_qp_offset + self.sh.cr_qp_offset + self.cu_qp_offset[1]
        };
        let qpi = (self.qp_y + offset).clamp(-off_c, 57);
        let qpc = if sps.chroma_array_type == 1 { chroma_qp_table(qpi) } else { qpi.min(51) };
        qpc + off_c
    }

    /// residual_coding (7.3.8.11) with scaling (8.6.2, 8.6.3) and the
    /// inverse transform: leaves the residual in `coeffs` (n x n, rows).
    fn residual_coding(&mut self, e: &mut Engine, log2: u32, c: usize, pred_mode: u32, bypass: bool) {
        // On a local copy of the engine, which the compiler keeps in registers.
        let mut local = *e;
        self.residual_coding_in(&mut local, log2, c, pred_mode, bypass);
        *e = local;
    }

    #[inline(always)]
    fn residual_coding_in(&mut self, e: &mut Engine, log2: u32, c: usize, pred_mode: u32, bypass: bool) {
        let sps = self.sps;
        let pps = self.pps;
        let n = 1usize << log2;
        self.coeffs[..n * n].fill(0);
        let chroma = c > 0;
        let tskip = pps.transform_skip_enabled
            && !bypass
            && log2 <= pps.log2_max_transform_skip_size
            && e.decision(&mut self.ctx[cabac::TRANSFORM_SKIP + usize::from(chroma)]) == 1;
        // last_sig_coeff_x/y_prefix and suffix.
        let (off, shift) = if !chroma {
            (3 * (log2 as usize - 2) + ((log2 as usize - 1) >> 2), (log2 as usize + 1) >> 2)
        } else {
            (15, log2 as usize - 2)
        };
        let max_prefix = (log2 << 1) - 1;
        let mut px = 0u32;
        while px < max_prefix && e.decision(&mut self.ctx[cabac::LAST_X + off + (px as usize >> shift)]) == 1 {
            px += 1;
        }
        let mut py = 0u32;
        while py < max_prefix && e.decision(&mut self.ctx[cabac::LAST_Y + off + (py as usize >> shift)]) == 1 {
            py += 1;
        }
        let suffix = |e: &mut Engine, p: u32| -> u32 {
            if p > 3 {
                let nb = (p >> 1) - 1;
                (1 << nb) * (2 + (p & 1)) + e.bypass_bits(nb)
            } else {
                p
            }
        };
        let mut lx = suffix(e, px) as usize;
        let mut ly = suffix(e, py) as usize;
        let cat = sps.chroma_array_type;
        let scan_idx = if log2 == 2 || (log2 == 3 && (c == 0 || cat == 3)) {
            if (6..=14).contains(&pred_mode) {
                2
            } else if (22..=30).contains(&pred_mode) {
                1
            } else {
                0
            }
        } else {
            0
        };
        if scan_idx == 2 {
            std::mem::swap(&mut lx, &mut ly);
        }
        let lx = lx.min(n - 1);
        let ly = ly.min(n - 1);
        let sb_log2 = log2 as usize - 2;
        let sb_w = 1usize << sb_log2;
        let pos4 = &self.scans.pos4[scan_idx];
        let sub = &self.scans.sub[sb_log2][scan_idx];
        let last_sb = sub.iter().position(|&(x, y)| x as usize == lx >> 2 && y as usize == ly >> 2).unwrap_or(0);
        let last_pos = pos4.iter().position(|&(x, y)| x as usize == lx & 3 && y as usize == ly & 3).unwrap_or(0);

        // Scaling (8.6.3).
        let bd = if c == 0 { sps.bit_depth_y } else { sps.bit_depth_c };
        let qp = self.qp_prime(c);
        let bd_shift = bd as i64 + log2 as i64 - 5;
        let add = 1i64 << (bd_shift - 1);
        let ls = LEVEL_SCALE[(qp % 6) as usize] << (qp / 6);
        let matrix: Option<&[u8]> = match self.scaling {
            Some(s) if !(tskip && n > 4) => Some(&s.m[log2 as usize - 2][c]),
            _ => None,
        };
        let ts_ctx = sps.transform_skip_context && (tskip || bypass);
        let rdpcm = sps.implicit_rdpcm && (tskip || bypass) && (pred_mode == 10 || pred_mode == 26);
        let sign_hiding_allowed = pps.sign_data_hiding && !bypass && !rdpcm;
        let sb_type = if c == 0 { 2 } else { 0 } + usize::from(tskip || bypass);

        let mut csbf = 0u64;
        let mut c1 = 1u32;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let ctx_chroma_sig = if chroma { 27 } else { 0 };
        for i in (0..=last_sb).rev() {
            let (xs, ys) = (sub[i].0 as usize, sub[i].1 as usize);
            let right = xs + 1 < sb_w && csbf >> (ys * 8 + xs + 1) & 1 == 1;
            let below = ys + 1 < sb_w && csbf >> ((ys + 1) * 8 + xs) & 1 == 1;
            let mut infer_dc = false;
            let coded = if i < last_sb && i > 0 {
                let inc = usize::from(right || below) + if chroma { 2 } else { 0 };
                infer_dc = true;
                e.decision(&mut self.ctx[cabac::CODED_SUB_BLOCK + inc]) == 1
            } else {
                true
            };
            if coded {
                csbf |= 1 << (ys * 8 + xs);
            }
            // sig_coeff_flag
            let mut sig = [0u8; 16];
            let mut nsig = 0;
            let start: isize = if i == last_sb {
                sig[0] = last_pos as u8;
                nsig = 1;
                last_pos as isize - 1
            } else {
                15
            };
            if coded && start >= 0 {
                let prev_csbf = usize::from(right) + 2 * usize::from(below);
                // sigCtx = base + pattern[n] (9.3.4.2.5).
                let (pattern, base) = if ts_ctx {
                    (&ZERO16, if chroma { 16 + 27 } else { 42 })
                } else if log2 == 2 {
                    (&self.scans.sig[scan_idx][4], ctx_chroma_sig)
                } else {
                    let base = if !chroma {
                        (if i > 0 { 3 } else { 0 }) + if log2 == 3 { if scan_idx == 0 { 9 } else { 15 } } else { 21 }
                    } else if log2 == 3 {
                        9 + 27
                    } else {
                        12 + 27
                    };
                    (&self.scans.sig[scan_idx][prev_csbf], base)
                };
                let ctx: &mut [u8; 44] = (&mut self.ctx[cabac::SIG_COEFF..cabac::SIG_COEFF + 44]).try_into().unwrap();
                let before = nsig;
                nsig = sig_flags(e, ctx, base, pattern, start as usize, &mut sig, nsig);
                if nsig != before {
                    infer_dc = false;
                }
                if infer_dc {
                    sig[nsig] = 0;
                    nsig += 1;
                } else {
                    let inc = if !ts_ctx && log2 > 2 && i == 0 { ctx_chroma_sig } else { base + pattern[0] as usize };
                    let bin = e.decision(&mut ctx[inc]) as usize;
                    sig[nsig] = 0;
                    nsig += bin;
                }
            }
            if nsig == 0 {
                continue;
            }
            // coeff_abs_level_greater1_flag / greater2.
            let mut ctx_set = if i == 0 || chroma { 0 } else { 2 };
            if c1 == 0 {
                ctx_set += 1;
            }
            c1 = 1;
            // Bit k: coeff_abs_level_greater1_flag[k].
            let mut g1_bits = 0u32;
            let g1_ctx = &mut self.ctx[cabac::GREATER1 + if chroma { 16 } else { 0 } + ctx_set * 4..][..4];
            for k in 0..nsig.min(8) {
                let f = e.decision(&mut g1_ctx[c1 as usize]);
                g1_bits |= f << k;
                // Branch-free greater1Ctx update: 0 after a 1, else 1 -> 2 -> 3 -> 3.
                c1 = C1_NEXT[(c1 as usize) * 2 + f as usize];
            }
            let mut g2 = false;
            if g1_bits != 0 {
                g2 = e.decision(&mut self.ctx[cabac::GREATER2 + ctx_set + if chroma { 4 } else { 0 }]) == 1;
            }
            // escapeDataPresent (7.3.8.11): some coeff_abs_level_remaining follows.
            if sps.cabac_bypass_alignment
                && (nsig > 8 || g2 || g1_bits.count_ones() > 1)
            {
                e.align_bypass();
            }
            let sign_hidden = sign_hiding_allowed && sig[0] as isize - sig[nsig - 1] as isize > 3;
            let nsigns = if sign_hidden { nsig - 1 } else { nsig };
            let signs = u64::from(e.bypass_bits(nsigns as u32)) << (64 - nsigns);
            // coeff_abs_level_remaining (9.3.3.11): cRiceParam starts at
            // StatCoeff / 4 with persistent_rice_adaptation_enabled_flag (else
            // 0) and grows after large levels, capped at 4 only without it.
            let mut levels = [0u32; 16];
            coeff_levels(e, nsig, g1_bits, g2, sps.persistent_rice_adaptation, &mut self.stat_coeff[sb_type], &mut levels);
            let mut sum_abs = 0u32;
            for k in 0..nsig {
                let level = levels[k];
                sum_abs = sum_abs.wrapping_add(level);
                let mut v = level.min(1 << 20) as i64;
                if k < nsigns && (signs << k) >> 63 != 0 {
                    v = -v;
                }
                if sign_hidden && k == nsig - 1 && sum_abs & 1 == 1 {
                    v = -v;
                }
                let np = sig[k] as usize;
                let xc = (xs << 2) + pos4[np].0 as usize;
                let yc = (ys << 2) + pos4[np].1 as usize;
                let idx = yc * n + xc;
                self.coeffs[idx] = if bypass {
                    v as i32
                } else {
                    let m = matrix.map_or(16, |m| i64::from(m[idx]));
                    ((v * m * ls + add) >> bd_shift).clamp(-32768, 32767) as i32
                };
                max_x = max_x.max(xc);
                max_y = max_y.max(yc);
            }
        }

        // Residual (8.6.2, 8.6.4).
        let rotate = sps.transform_skip_rotation && n == 4 && (tskip || bypass);
        if bypass || tskip {
            if rotate {
                self.coeffs[..16].reverse();
            }
            if tskip {
                let bd_shift2 = 20 - bd;
                let ts_shift = 5 + log2;
                let round = if bd_shift2 > 0 { 1 << (bd_shift2 - 1) } else { 0 };
                for v in self.coeffs[..n * n].iter_mut() {
                    *v = ((*v << ts_shift) + round) >> bd_shift2;
                }
            }
            if rdpcm {
                if pred_mode == 10 {
                    for y in 0..n {
                        for x in 1..n {
                            self.coeffs[y * n + x] += self.coeffs[y * n + x - 1];
                        }
                    }
                } else {
                    for y in 1..n {
                        for x in 0..n {
                            self.coeffs[y * n + x] += self.coeffs[(y - 1) * n + x];
                        }
                    }
                }
            }
            return;
        }
        let bd_shift2 = 20 - bd;
        let dst = c == 0 && n == 4;
        if !dst && max_x == 0 && max_y == 0 {
            transform::inverse_dc(&mut self.coeffs, n, bd_shift2);
        } else if n == 4 {
            transform::inverse4(&mut self.coeffs, dst, bd_shift2);
        } else {
            transform::inverse(&mut self.coeffs[..n * n], n, dst, max_x, max_y, bd_shift2);
        }
    }
}

/// sig_coeff_flag for the positions `start` down to 1 of a sub-block, with
/// sigCtx = `base + pattern[n]` (9.3.4.2.5): appends the positions whose
/// flag is 1 to `sig` after the first `nsig`, and returns the new count.
/// A function of its own, on a local copy of the engine, so that the
/// engine stays in registers in this loop.
#[inline(never)]
fn sig_flags(e: &mut Engine, ctx: &mut [u8; 44], base: usize, pattern: &[u8; 16], start: usize, sig: &mut [u8; 16], mut nsig: usize) -> usize {
    let mut l = *e;
    let mut np = start & 15;
    // Branch-free collection: these bins are close to random.
    while np > 0 {
        let bin = l.decision(&mut ctx[(base + pattern[np] as usize).min(43)]) as usize;
        sig[nsig & 15] = np as u8;
        nsig += bin;
        np -= 1;
    }
    *e = l;
    nsig
}

/// The absolute levels of the `nsig` significant coefficients of a
/// sub-block, from the greater1 flags (bit k of `g1_bits`), the greater2
/// flag and coeff_abs_level_remaining (7.3.8.11, 9.3.3.11), with the
/// StatCoeff update of persistent_rice_adaptation_enabled_flag. On a local
/// copy of the engine, like [`sig_flags`].
#[inline(never)]
fn coeff_levels(e: &mut Engine, nsig: usize, g1_bits: u32, g2: bool, persistent: bool, stat: &mut u8, levels: &mut [u32; 16]) {
    let mut l = *e;
    let first = g1_bits.isolate_lowest_one(); // the first greater1 flag
    // The coefficients with coeff_abs_level_remaining: those with greater1 = 1
    // except the first (unless its greater2 is 1), and all after the 8th.
    let escape = (g1_bits & !first) | if g2 { first } else { 0 } | (!0u32 << 8);
    let mut rice = if persistent { u32::from(*stat) / 4 } else { 0 };
    let mut first_rem = true;
    for (k, out) in levels.iter_mut().enumerate().take(nsig) {
        let bit = 1u32 << k;
        let base = 1 + u32::from(g1_bits & bit != 0) + u32::from(first & bit != 0 && g2);
        *out = if escape & bit != 0 {
            let rem = coeff_abs_level_remaining(&mut l, rice);
            if persistent && first_rem {
                let sh = u32::from(*stat) / 4;
                if rem >= (3 << sh) {
                    *stat += 1;
                } else if 2 * rem < (1 << sh) && *stat > 0 {
                    *stat -= 1;
                }
            }
            first_rem = false;
            let level = base.saturating_add(rem);
            if level > 3 * (1 << rice) {
                rice = if persistent { rice + 1 } else { (rice + 1).min(4) };
            }
            level
        } else {
            base
        };
    }
    *e = l;
}

/// greater1Ctx after a coeff_abs_level_greater1_flag: index `c1 * 2 + flag`.
const C1_NEXT: [u32; 8] = [0, 0, 2, 0, 3, 0, 3, 0];

/// coeff_abs_level_remaining (9.3.3.11).
#[inline]
fn coeff_abs_level_remaining(e: &mut Engine, rice: u32) -> u32 {
    let prefix = e.bypass_ones(32);
    if prefix <= 3 {
        (prefix << rice) + e.bypass_bits(rice)
    } else {
        let k = (prefix - 3 + rice).min(31);
        let base = ((1u64 << (prefix - 3).min(40)) + 2) << rice;
        (base + u64::from(e.bypass_bits(k))).min(1 << 30) as u32
    }
}
