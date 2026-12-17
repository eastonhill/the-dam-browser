//! End-to-end tests on bitstreams assembled in code.
//!
//! [`TestEncoder`] is a small VP9 intra encoder written only for these
//! tests. It makes random (but seeded) choices for partitions, modes,
//! transform sizes and coefficients, writes them with the same contexts
//! the decoder uses, and keeps its own reconstruction. In lossless mode it
//! derives the coefficients from a target picture with the forward
//! Walsh-Hadamard transform, so the decoder must reproduce that picture
//! exactly; in lossy mode the decoder must match the encoder's
//! reconstruction bit for bit.

use super::bits::test_writer::{BitWriter, BoolEncoder};
use super::decode::{
    scan_orders, uv_tx_size, FrameBuffer, ModeInfo, BLOCK_4X4, BLOCK_64X64, BLOCK_8X8, MAX_TX_SIZE, NUM_4X4_H,
    NUM_4X4_W, NUM_8X8_H, NUM_8X8_W,
};
use super::intra::{self, Edges};
use super::loopfilter;
use super::header::{FrameHeader, SegmentationParams};
use super::mvref::Mv;
use super::probs::{CompressedHeader, Counts, FrameContext, TX_MODE_SELECT, TX_MODE_TO_BIGGEST_TX_SIZE};
use super::tables::*;
use super::transform::{self, tests::fwht4x4, ADST_ADST, ADST_DCT, DCT_ADST, DCT_DCT};
use super::{split_superframe, Decoder, Error, Frame};

/// Which features a decoded stream used, gathered by the decoder in test
/// builds so that tests can check what a reference comparison covered.
#[derive(Clone, Debug, Default)]
pub(crate) struct StreamStats {
    pub(crate) frames: u32,
    pub(crate) hidden: u32,
    pub(crate) intra_only: u32,
    pub(crate) inter: u32,
    pub(crate) error_resilient: u32,
    pub(crate) frame_parallel: u32,
    pub(crate) high_precision_mv: u32,
    pub(crate) switchable_filter: u32,
    pub(crate) scaled_reference: u32,
    /// Largest tile layout seen: (columns, rows).
    pub(crate) max_tiles: (u32, u32),
    pub(crate) segmentation: u32,
    /// Segmentation maps: coded with temporal prediction, coded without,
    /// kept from the previous frame.
    pub(crate) segment_map: [u32; 3],
    /// Frames with reference mode single, compound and select.
    pub(crate) reference_mode: [u32; 3],
    /// Blocks: intra in inter frames, single reference, compound.
    pub(crate) intra_blocks: u64,
    pub(crate) single_blocks: u64,
    pub(crate) compound_blocks: u64,
    /// NEARESTMV, NEARMV, ZEROMV, NEWMV.
    pub(crate) inter_modes: [u64; 4],
    /// Switchable filter choices: regular, smooth, sharp.
    pub(crate) filters: [u64; 3],
    /// Fixed frame filters: regular, smooth, sharp, bilinear.
    pub(crate) frame_filters: [u32; 4],
    /// Motion vector classes read.
    pub(crate) mv_classes: [u64; 11],
}

impl StreamStats {
    pub(crate) fn add(&mut self, hdr: &FrameHeader, ch: &CompressedHeader, counts: &Counts, scaled: bool, seg: &SegmentationParams) {
        self.frames += 1;
        self.hidden += u32::from(!hdr.show_frame);
        self.intra_only += u32::from(hdr.intra_only);
        self.error_resilient += u32::from(hdr.error_resilient_mode);
        self.frame_parallel += u32::from(hdr.frame_parallel_decoding_mode);
        self.max_tiles.0 = self.max_tiles.0.max(1 << hdr.tile_cols_log2);
        self.max_tiles.1 = self.max_tiles.1.max(1 << hdr.tile_rows_log2);
        if seg.enabled {
            self.segmentation += 1;
            let kind = if !seg.update_map {
                2
            } else {
                usize::from(!seg.temporal_update)
            };
            self.segment_map[kind] += 1;
        }
        if hdr.is_intra() {
            return;
        }
        self.inter += 1;
        self.high_precision_mv += u32::from(hdr.allow_high_precision_mv);
        self.scaled_reference += u32::from(scaled);
        self.reference_mode[usize::from(ch.reference_mode.min(2))] += 1;
        if hdr.interp_filter == 4 {
            self.switchable_filter += 1;
        } else {
            self.frame_filters[usize::from(hdr.interp_filter & 3)] += 1;
        }
        let pairs = |c: &[[u32; 2]]| c.iter().map(|p| (u64::from(p[0]), u64::from(p[1]))).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        self.intra_blocks += pairs(&counts.is_inter).0;
        let compound: u64 = counts.comp_ref.iter().map(|p| u64::from(p[0] + p[1])).sum();
        self.compound_blocks += compound;
        self.single_blocks += pairs(&counts.is_inter).1.saturating_sub(compound);
        for ctx in &counts.inter_mode {
            for (total, &n) in self.inter_modes.iter_mut().zip(ctx) {
                *total += u64::from(n);
            }
        }
        for ctx in &counts.interp_filter {
            for (total, &n) in self.filters.iter_mut().zip(ctx) {
                *total += u64::from(n);
            }
        }
        for comp in &counts.mv {
            for (total, &n) in self.mv_classes.iter_mut().zip(&comp.classes) {
                *total += u64::from(n);
            }
        }
    }
}

/// Frame-level choices of a test stream.
#[derive(Clone)]
struct Params {
    width: u32,
    height: u32,
    base_q: u8,
    tx_mode: u8,
    lf_level: u8,
    sharpness: u8,
    tile_cols_log2: u32,
    seed: u32,
    /// Keyframe (true) or intra-only frame (false).
    key_frame: bool,
    refresh_frame_flags: u8,
    show_frame: bool,
    reset_frame_context: u8,
}

impl Params {
    fn new(width: u32, height: u32) -> Self {
        Params {
            width,
            height,
            base_q: 0,
            tx_mode: 0,
            lf_level: 0,
            sharpness: 0,
            tile_cols_log2: 0,
            seed: 1,
            key_frame: true,
            refresh_frame_flags: 0xff,
            show_frame: true,
            reset_frame_context: 0,
        }
    }
    fn lossless(&self) -> bool {
        self.base_q == 0
    }
    fn mi_cols(&self) -> usize {
        self.width.div_ceil(8) as usize
    }
    fn mi_rows(&self) -> usize {
        self.height.div_ceil(8) as usize
    }
}

/// Writes the uncompressed header of a profile 0 intra frame.
fn uncompressed_header(p: &Params, compressed_size: usize) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(2, 2); // frame_marker
    w.put(0, 2); // profile 0
    w.put(0, 1); // show_existing_frame
    w.put(u32::from(!p.key_frame), 1); // frame_type
    w.put(u32::from(p.show_frame), 1);
    w.put(0, 1); // error_resilient_mode
    if !p.key_frame {
        if !p.show_frame {
            w.put(1, 1); // intra_only
        }
        w.put(u32::from(p.reset_frame_context), 2);
    }
    w.put(0x49, 8);
    w.put(0x83, 8);
    w.put(0x42, 8);
    if p.key_frame {
        w.put(1, 3); // color_space BT.601
        w.put(0, 1); // color_range
    } else {
        w.put(u32::from(p.refresh_frame_flags), 8);
    }
    w.put(p.width - 1, 16);
    w.put(p.height - 1, 16);
    w.put(0, 1); // render size equals frame size
    w.put(1, 1); // refresh_frame_context
    w.put(0, 1); // frame_parallel_decoding_mode
    w.put(0, 2); // frame_context_idx
    w.put(u32::from(p.lf_level), 6);
    w.put(u32::from(p.sharpness), 3);
    w.put(1, 1); // loop_filter_delta_enabled (default deltas)
    w.put(0, 1); // no delta update
    w.put(u32::from(p.base_q), 8);
    w.put(0, 3); // no quantizer deltas
    w.put(0, 1); // segmentation disabled
    // tile_info()
    let sb_cols = (p.mi_cols() as u32).div_ceil(8);
    let mut min_log2 = 0;
    while (64 << min_log2) < sb_cols {
        min_log2 += 1;
    }
    let mut max_log2 = 1;
    while (sb_cols >> max_log2) >= 4 {
        max_log2 += 1;
    }
    max_log2 -= 1;
    let mut log2 = min_log2;
    while log2 < max_log2 {
        if log2 < p.tile_cols_log2 {
            w.put(1, 1);
            log2 += 1;
        } else {
            w.put(0, 1);
            break;
        }
    }
    assert_eq!(log2, p.tile_cols_log2, "tile layout not allowed for this width");
    w.put(0, 1); // tile_rows_log2 = 0
    w.put(compressed_size as u32, 16);
    w.bytes
}

/// Writes a compressed header with no probability updates.
fn compressed_header(p: &Params) -> Vec<u8> {
    let mut e = BoolEncoder::new();
    let tx_mode = if p.lossless() { 0 } else { p.tx_mode };
    if !p.lossless() {
        e.write_literal(u32::from(tx_mode.min(3)), 2);
        if tx_mode >= 3 {
            e.write_literal(u32::from(tx_mode - 3), 1);
        }
    }
    if tx_mode == TX_MODE_SELECT {
        for _ in 0..12 {
            e.write_bool(false, 252);
        }
    }
    for _ in 0..=TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(tx_mode)] {
        e.write_literal(0, 1);
    }
    for _ in 0..3 {
        e.write_bool(false, 252);
    }
    e.finish()
}

struct TestEncoder {
    p: Params,
    tx_mode: u8,
    mi_cols: usize,
    mi_rows: usize,
    fc: FrameContext,
    recon: FrameBuffer,
    target: FrameBuffer,
    mi: Vec<ModeInfo>,
    above_nz: [Vec<u8>; 3],
    left_nz: [[u8; 16]; 3],
    above_part: Vec<u8>,
    left_part: [u8; 8],
    cache: [u8; 1024],
    rng: u32,
    /// Count of each intra mode used, to check coverage.
    mode_use: [u32; 10],
    tx_use: [u32; 4],
}

impl TestEncoder {
    fn new(p: &Params) -> Self {
        let sb_cols = p.mi_cols().div_ceil(8);
        let sb_rows = p.mi_rows().div_ceil(8);
        let mut target = FrameBuffer::new(sb_cols, sb_rows);
        // A target picture with gradients, edges and noise.
        let mut rng = p.seed.wrapping_mul(2_654_435_761) | 1;
        for plane in 0..3 {
            let stride = target.strides[plane];
            for (i, px) in target.planes[plane].iter_mut().enumerate() {
                let (x, y) = (i % stride, i / stride);
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let noise = (rng % 23) as usize;
                let edge = if (x / 13 + y / 7) % 3 == 0 { 90 } else { 0 };
                *px = ((x * 3 + y * 2 + plane * 40 + noise + edge) % 256) as u8;
            }
        }
        let aligned = sb_cols * 8;
        TestEncoder {
            p: p.clone(),
            tx_mode: if p.lossless() { 0 } else { p.tx_mode },
            mi_cols: p.mi_cols(),
            mi_rows: p.mi_rows(),
            fc: FrameContext::default(),
            recon: FrameBuffer::new(sb_cols, sb_rows),
            target,
            mi: vec![ModeInfo::default(); p.mi_cols() * p.mi_rows()],
            above_nz: [vec![0; aligned * 2], vec![0; aligned], vec![0; aligned]],
            left_nz: [[0; 16]; 3],
            above_part: vec![0; aligned],
            left_part: [0; 8],
            cache: [0; 1024],
            rng: p.seed | 1,
            mode_use: [0; 10],
            tx_use: [0; 4],
        }
    }

    fn rand(&mut self, n: u32) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng % n
    }

    /// Encodes the whole frame and returns the packet.
    fn encode(&mut self) -> Vec<u8> {
        let tile_cols = 1usize << self.p.tile_cols_log2;
        let sbs = self.mi_cols.div_ceil(8);
        let mut tiles = Vec::new();
        for t in 0..tile_cols {
            let start = (((t * sbs) >> self.p.tile_cols_log2) << 3).min(self.mi_cols);
            let end = ((((t + 1) * sbs) >> self.p.tile_cols_log2) << 3).min(self.mi_cols);
            let mut e = BoolEncoder::new();
            for r in (0..self.mi_rows).step_by(8) {
                self.left_nz = [[0; 16]; 3];
                self.left_part = [0; 8];
                for c in (start..end).step_by(8) {
                    self.partition(&mut e, start, r, c, BLOCK_64X64);
                }
            }
            tiles.push(e.finish());
        }
        let level = intra_level(self.p.lf_level);
        for m in self.mi.iter_mut() {
            m.filter_level = level;
        }
        loopfilter::filter_frame(&mut self.recon, &self.mi, self.mi_rows, self.mi_cols, self.p.lf_level, self.p.sharpness);
        let comp = compressed_header(&self.p);
        let mut out = uncompressed_header(&self.p, comp.len());
        out.extend_from_slice(&comp);
        let n = tiles.len();
        for (i, t) in tiles.iter().enumerate() {
            if i + 1 < n {
                out.extend_from_slice(&(t.len() as u32).to_be_bytes());
            }
            out.extend_from_slice(t);
        }
        out
    }

    fn partition(&mut self, e: &mut BoolEncoder, tile_start: usize, r: usize, c: usize, bsize: u8) {
        if r >= self.mi_rows || c >= self.mi_cols {
            return;
        }
        let num8 = usize::from(NUM_8X8_W[usize::from(bsize)]);
        let half = num8 >> 1;
        let has_rows = r + half < self.mi_rows;
        let has_cols = c + half < self.mi_cols;
        let bsl = [0u8, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3][usize::from(bsize)];
        let mut above = 0;
        let mut left = 0;
        for i in 0..num8 {
            above |= self.above_part.get(c + i).copied().unwrap_or(0);
            left |= self.left_part[(r + i) & 7];
        }
        let ctx = usize::from(bsl) * 4 + usize::from((left >> (3 - bsl)) & 1) * 2 + usize::from((above >> (3 - bsl)) & 1);
        let probs = KF_PARTITION_PROBS[ctx];
        let partition = if has_rows && has_cols {
            // Prefer splitting big blocks so that small sizes show up.
            let p = if bsize == BLOCK_64X64 && self.rand(4) != 0 { 3 } else { self.rand(4) as u8 };
            e.write_tree(&PARTITION_TREE, &probs, p);
            p
        } else if has_cols {
            let split = self.rand(2) == 0;
            e.write_bool(split, probs[1]);
            if split {
                3
            } else {
                1
            }
        } else if has_rows {
            let split = self.rand(2) == 0;
            e.write_bool(split, probs[2]);
            if split {
                3
            } else {
                2
            }
        } else {
            3
        };
        let sub = match partition {
            0 => bsize,
            1 => {
                if bsize == BLOCK_8X8 {
                    2
                } else {
                    bsize - 1
                }
            }
            2 => {
                if bsize == BLOCK_8X8 {
                    1
                } else {
                    bsize - 2
                }
            }
            _ => bsize - 3,
        };
        if sub < BLOCK_8X8 || partition == 0 {
            self.block(e, tile_start, r, c, sub);
        } else if partition == 1 {
            self.block(e, tile_start, r, c, sub);
            if has_rows {
                self.block(e, tile_start, r + half, c, sub);
            }
        } else if partition == 2 {
            self.block(e, tile_start, r, c, sub);
            if has_cols {
                self.block(e, tile_start, r, c + half, sub);
            }
        } else {
            self.partition(e, tile_start, r, c, sub);
            self.partition(e, tile_start, r, c + half, sub);
            self.partition(e, tile_start, r + half, c, sub);
            self.partition(e, tile_start, r + half, c + half, sub);
        }
        if bsize == BLOCK_8X8 || partition != 3 {
            let bwl = [0u8, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4][usize::from(sub)];
            let bhl = [0u8, 1, 0, 1, 2, 1, 2, 3, 2, 3, 4, 3, 4][usize::from(sub)];
            for i in 0..num8 {
                if let Some(v) = self.above_part.get_mut(c + i) {
                    *v = 15 >> bwl;
                }
                self.left_part[(r + i) & 7] = 15 >> bhl;
            }
        }
    }

    fn block(&mut self, e: &mut BoolEncoder, tile_start: usize, r: usize, c: usize, bsize: u8) {
        let cols = self.mi_cols;
        let above = (r > 0).then(|| self.mi[(r - 1) * cols + c]);
        let left = (c > tile_start).then(|| self.mi[r * cols + c - 1]);
        // Skip flag: never in lossless mode (the residual is needed).
        let skip = !self.p.lossless() && self.rand(5) == 0;
        let skip_ctx = usize::from(above.is_some_and(|m| m.skip)) + usize::from(left.is_some_and(|m| m.skip));
        e.write_bool(skip, self.fc.skip[skip_ctx]);
        // Transform size.
        let max_tx = MAX_TX_SIZE[usize::from(bsize)];
        let tx_size = if self.tx_mode == TX_MODE_SELECT && bsize >= BLOCK_8X8 {
            let tx = self.rand(u32::from(max_tx) + 1) as u8;
            let ctx_of = |m: Option<ModeInfo>| m.map(|m| if m.skip { max_tx } else { m.tx_size });
            let (a, l) = (ctx_of(above), ctx_of(left));
            let (a, l) = (a.or(l).unwrap_or(max_tx), l.or(a).unwrap_or(max_tx));
            let probs = self.fc.tx_probs(max_tx, usize::from(a + l > max_tx)).to_vec();
            e.write_bool(tx > 0, probs[0]);
            if tx > 0 && max_tx >= 2 {
                e.write_bool(tx > 1, probs[1]);
                if tx > 1 && max_tx >= 3 {
                    e.write_bool(tx > 2, probs[2]);
                }
            }
            tx
        } else {
            max_tx.min(TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(self.tx_mode)])
        };
        self.tx_use[usize::from(tx_size)] += 1;
        // Modes.
        let mut sub_modes = [0u8; 4];
        let blocks: &[usize] = match bsize {
            BLOCK_4X4 => &[0, 1, 2, 3],
            1 => &[0, 1],
            2 => &[0, 2],
            _ => &[0],
        };
        for &b in blocks {
            let a_mode = if b >= 2 { sub_modes[b - 2] } else { above.map_or(DC_PRED, |m| m.sub_modes[b + 2]) };
            let l_mode = if b & 1 == 1 { sub_modes[b - 1] } else { left.map_or(DC_PRED, |m| m.sub_modes[b + 1]) };
            let mode = self.rand(10) as u8;
            self.mode_use[usize::from(mode)] += 1;
            e.write_tree(&INTRA_MODE_TREE, &KF_Y_MODE_PROBS[usize::from(a_mode)][usize::from(l_mode)], mode);
            match bsize {
                BLOCK_4X4 => sub_modes[b] = mode,
                1 => {
                    sub_modes[b] = mode;
                    sub_modes[b + 2] = mode;
                }
                2 => {
                    sub_modes[b] = mode;
                    sub_modes[b + 1] = mode;
                }
                _ => sub_modes = [mode; 4],
            }
        }
        let uv_mode = self.rand(10) as u8;
        e.write_tree(&INTRA_MODE_TREE, &KF_UV_MODE_PROBS[usize::from(sub_modes[3])], uv_mode);
        let info = ModeInfo { sb_size: bsize, sub_modes, uv_mode, skip, tx_size, ..Default::default() };
        let bw = usize::from(NUM_8X8_W[usize::from(bsize)]).min(cols - c);
        let bh = usize::from(NUM_8X8_H[usize::from(bsize)]).min(self.mi_rows - r);
        for y in 0..bh {
            for x in 0..bw {
                self.mi[(r + y) * cols + c + x] =
                    ModeInfo { col_offset: x as u8, row_offset: y as u8, ..info };
            }
        }
        self.residual(e, r, c, bsize, &info, above.is_some(), left.is_some());
    }

    #[allow(clippy::too_many_arguments)]
    fn residual(&mut self, e: &mut BoolEncoder, r: usize, c: usize, bsize: u8, info: &ModeInfo, avail_u: bool, avail_l: bool) {
        let bs8 = usize::from(bsize.max(BLOCK_8X8));
        let lossless = self.p.lossless();
        for plane in 0..3 {
            let ss = usize::from(plane > 0);
            let tx = if plane == 0 { info.tx_size } else { uv_tx_size(bsize, info.tx_size) };
            let step = 1usize << tx;
            let n = 4usize << tx;
            let n4w = usize::from(NUM_4X4_W[bs8]) >> ss;
            let n4h = usize::from(NUM_4X4_H[bs8]) >> ss;
            let max_x4 = (self.mi_cols * 2) >> ss;
            let max_y4 = (self.mi_rows * 2) >> ss;
            let stride = self.recon.strides[plane];
            for y in (0..n4h).step_by(step) {
                for x in (0..n4w).step_by(step) {
                    let x4 = ((c * 2) >> ss) + x;
                    let y4 = ((r * 2) >> ss) + y;
                    if x4 >= max_x4 || y4 >= max_y4 {
                        continue;
                    }
                    let mode = if plane > 0 {
                        info.uv_mode
                    } else if bsize < BLOCK_8X8 {
                        info.sub_modes[(y << 1) + x]
                    } else {
                        info.sub_modes[0]
                    };
                    let edges = Edges {
                        x: x4 * 4,
                        y: y4 * 4,
                        have_above: y > 0 || avail_u,
                        have_left: x > 0 || avail_l,
                        have_right: x + step < n4w,
                        max_x: ((self.mi_cols * 8) >> ss) - 1,
                        max_y: ((self.mi_rows * 8) >> ss) - 1,
                    };
                    intra::predict(&mut self.recon.planes[plane], stride, &edges, tx, mode);
                    let mut nonzero = false;
                    if !info.skip {
                        let tx_type = if plane > 0 || lossless || tx == 3 { DCT_DCT } else { mode_tx_type(mode) };
                        // Token values (before dequantization), raster order.
                        let mut values = vec![0i32; n * n];
                        let order = &scan_orders()[usize::from(tx)][match tx_type {
                            ADST_DCT => 1,
                            DCT_ADST => 2,
                            _ => 0,
                        }];
                        if lossless {
                            let offset = y4 * 4 * stride + x4 * 4;
                            let mut residual = [0i32; 16];
                            for i in 0..4 {
                                for j in 0..4 {
                                    let at = offset + i * stride + j;
                                    residual[i * 4 + j] =
                                        i32::from(self.target.planes[plane][at]) - i32::from(self.recon.planes[plane][at]);
                                }
                            }
                            let coefs = fwht4x4(&residual);
                            for i in 0..16 {
                                assert_eq!(coefs[i] % 4, 0);
                                values[i] = coefs[i] / 4;
                            }
                        } else {
                            // A few random coefficients early in the scan,
                            // sometimes one far out to exercise later bands.
                            let count = self.rand(5) as usize;
                            for _ in 0..count {
                                let max_c = if self.rand(4) == 0 { n * n } else { 12.min(n * n) };
                                let pos = usize::from(order.scan[self.rand(max_c as u32) as usize]);
                                let mag = match self.rand(8) {
                                    0 => 67 + self.rand(300) as i32, // category 6
                                    1 => 11 + self.rand(56) as i32,
                                    _ => 1 + self.rand(10) as i32,
                                };
                                values[pos] = if self.rand(2) == 0 { mag } else { -mag };
                            }
                            if self.rand(3) == 0 {
                                values[0] = 30 + self.rand(40) as i32;
                            }
                        }
                        let eob = self.write_tokens(e, plane, x4, y4, tx, order.scan, &order.neighbors, &values);
                        if eob > 0 {
                            nonzero = true;
                            // No quantizer deltas: luma and chroma share the
                            // same DC and AC steps.
                            let (dc_q, ac_q) = (DC_QLOOKUP[usize::from(self.p.base_q)], AC_QLOOKUP[usize::from(self.p.base_q)]);
                            let shift = u32::from(tx == 3);
                            let mut coefs = vec![0i32; n * n];
                            for (i, &v) in values.iter().enumerate() {
                                let q = if i == 0 { i32::from(dc_q) } else { i32::from(ac_q) };
                                let mag = (v.abs() * q) >> shift;
                                coefs[i] = if v < 0 { -mag } else { mag };
                            }
                            let offset = y4 * 4 * stride + x4 * 4;
                            transform::reconstruct(&coefs, tx, tx_type, lossless, &mut self.recon.planes[plane][offset..], stride);
                        }
                    }
                    for i in 0..step {
                        if x4 + i < max_x4 {
                            self.above_nz[plane][x4 + i] = u8::from(nonzero);
                        }
                        if y4 + i < max_y4 {
                            self.left_nz[plane][(y4 + i) & 15] = u8::from(nonzero);
                        }
                    }
                }
            }
        }
    }

    /// Writes the tokens of one transform block; returns the end of block.
    #[allow(clippy::too_many_arguments)]
    fn write_tokens(
        &mut self,
        e: &mut BoolEncoder,
        plane: usize,
        x4: usize,
        y4: usize,
        tx: u8,
        scan: &[u16],
        neighbors: &[[u16; 2]],
        values: &[i32],
    ) -> usize {
        let n = 1usize << tx;
        let max_eob = scan.len();
        let eob = (0..max_eob).rev().find(|&c| values[usize::from(scan[c])] != 0).map_or(0, |c| c + 1);
        let mut above = 0;
        let mut left = 0;
        for i in 0..n {
            above |= self.above_nz[plane].get(x4 + i).copied().unwrap_or(0);
            left |= self.left_nz[plane][(y4 + i) & 15];
        }
        let mut ctx = usize::from(above + left).min(2);
        let probs = &self.fc.coef[usize::from(tx)][usize::from(plane > 0)][0];
        let band_of = |c: usize| if tx == 0 { COEFBAND_4X4[c] } else if c < 21 { COEFBAND_8X8PLUS[c] } else { 5 };
        let mut check_eob = true;
        for c in 0..max_eob {
            let p = probs[usize::from(band_of(c))][ctx];
            if check_eob {
                if c == eob {
                    e.write_bool(false, p[0]);
                    return eob;
                }
                e.write_bool(true, p[0]);
            }
            let v = values[usize::from(scan[c])];
            let token;
            if v == 0 {
                e.write_bool(false, p[1]);
                token = 0;
                check_eob = false;
            } else {
                e.write_bool(true, p[1]);
                let mag = v.unsigned_abs();
                if mag == 1 {
                    e.write_bool(false, p[2]);
                    token = 1;
                } else {
                    e.write_bool(true, p[2]);
                    let (t, base, probs): (u8, u32, &[u8]) = match mag {
                        2..=4 => (mag as u8, mag, &[]),
                        5..=6 => (5, 5, &CAT1_PROB),
                        7..=10 => (6, 7, &CAT2_PROB),
                        11..=18 => (7, 11, &CAT3_PROB),
                        19..=34 => (8, 19, &CAT4_PROB),
                        35..=66 => (9, 35, &CAT5_PROB),
                        _ => (10, 67, &CAT6_PROB),
                    };
                    e.write_tree(&COEF_CON_TREE, &PARETO8_FULL[usize::from(p[2]) - 1], t);
                    let extra = mag - base;
                    for (i, &prob) in probs.iter().enumerate() {
                        e.write_bool((extra >> (probs.len() - 1 - i)) & 1 == 1, prob);
                    }
                    token = t;
                }
                e.write_bool(v < 0, 128);
                check_eob = true;
            }
            self.cache[usize::from(scan[c])] = ENERGY_CLASS[usize::from(token)];
            if c + 1 < max_eob {
                let nb = neighbors[c + 1];
                ctx = (1 + usize::from(self.cache[usize::from(nb[0])]) + usize::from(self.cache[usize::from(nb[1])])) >> 1;
            }
        }
        eob
    }

    /// The encoder's reconstruction, cropped like decoder output.
    fn output(&self) -> Frame {
        crop(&self.p, &self.recon)
    }

    /// The picture a lossless stream must reproduce.
    fn target_output(&self) -> Frame {
        crop(&self.p, &self.target)
    }
}

fn crop(p: &Params, buf: &FrameBuffer) -> Frame {
    let plane = |i: usize, w: usize, h: usize| {
        let stride = buf.strides[i];
        (0..h).flat_map(|r| buf.planes[i][r * stride..r * stride + w].to_vec()).collect::<Vec<u8>>()
    };
    let (w, h) = (p.width as usize, p.height as usize);
    Frame {
        width: p.width,
        height: p.height,
        render_width: p.width,
        render_height: p.height,
        y: plane(0, w, h),
        u: plane(1, w.div_ceil(2), h.div_ceil(2)),
        v: plane(2, w.div_ceil(2), h.div_ceil(2)),
    }
}
fn mode_tx_type(mode: u8) -> u8 {
    match mode {
        V_PRED | D117_PRED | D63_PRED => ADST_DCT,
        H_PRED | D153_PRED | D207_PRED => DCT_ADST,
        D135_PRED | TM_PRED => ADST_ADST,
        _ => DCT_DCT,
    }
}

/// Filter level of an intra block with the default deltas (+1 for intra).
fn intra_level(level: u8) -> u8 {
    let scale = 1 << (level >> 5);
    (i32::from(level) + scale).clamp(0, 63) as u8
}

fn assert_frames_equal(got: &Frame, want: &Frame) {
    assert_eq!((got.width, got.height), (want.width, want.height));
    for (name, g, w) in [("Y", &got.y, &want.y), ("U", &got.u, &want.u), ("V", &got.v, &want.v)] {
        if let Some(i) = (0..g.len()).find(|&i| g[i] != w[i]) {
            let stride = if name == "Y" { got.width as usize } else { got.chroma_width() as usize };
            panic!("{name} plane differs at ({}, {}): got {}, want {}", i % stride, i / stride, g[i], w[i]);
        }
    }
}

#[test]
fn minimal_all_skip_keyframe_decodes_to_mid_grey() {
    // 8x8, one block, skip, DC prediction everywhere: every pixel is 128.
    let p = Params { base_q: 60, ..Params::new(8, 8) };
    let mut e = BoolEncoder::new();
    e.write_tree(&PARTITION_TREE, &KF_PARTITION_PROBS[0], 0); // PARTITION_NONE
    e.write_bool(true, 192); // skip
    e.write_tree(&INTRA_MODE_TREE, &KF_Y_MODE_PROBS[0][0], DC_PRED);
    e.write_tree(&INTRA_MODE_TREE, &KF_UV_MODE_PROBS[0], DC_PRED);
    let tile = e.finish();
    let comp = compressed_header(&p);
    let mut packet = uncompressed_header(&p, comp.len());
    packet.extend_from_slice(&comp);
    packet.extend_from_slice(&tile);
    let frame = Decoder::new().decode(&packet).unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (8, 8));
    assert_eq!(frame.y, vec![128; 64]);
    assert_eq!(frame.u, vec![128; 16]);
    assert_eq!(frame.v, vec![128; 16]);
}

#[test]
fn minimal_lossless_keyframe_reproduces_its_pixels() {
    // 8x8 lossless frame, one block, DC prediction: the decoder must
    // rebuild the target picture exactly from Walsh-Hadamard residuals.
    let p = Params::new(8, 8);
    let mut enc = TestEncoder::new(&p);
    let packet = enc.encode();
    let frame = Decoder::new().decode(&packet).unwrap().unwrap();
    assert_frames_equal(&frame, &enc.target_output());
}

#[test]
fn lossless_frames_of_odd_sizes_with_every_mode_are_exact() {
    let mut modes = [0u32; 10];
    for (i, &(w, h)) in [(8, 8), (16, 8), (31, 17), (64, 64), (72, 40), (130, 70), (9, 200)].iter().enumerate() {
        let p = Params { seed: 11 + i as u32, ..Params::new(w, h) };
        let mut enc = TestEncoder::new(&p);
        let packet = enc.encode();
        for (total, n) in modes.iter_mut().zip(enc.mode_use) {
            *total += n;
        }
        let frame = Decoder::new().decode(&packet).unwrap().unwrap();
        assert_frames_equal(&frame, &enc.target_output());
    }
    assert!(modes.iter().all(|&n| n > 0), "every intra mode was exercised: {modes:?}");
}

#[test]
fn lossy_frames_with_all_transform_sizes_match_the_encoder() {
    let mut tx_use = [0u32; 4];
    for (i, &(w, h, q)) in [(64, 64, 40), (100, 76, 120), (200, 130, 255), (33, 129, 1)].iter().enumerate() {
        let p = Params { base_q: q, tx_mode: TX_MODE_SELECT, seed: 100 + i as u32, ..Params::new(w, h) };
        let mut enc = TestEncoder::new(&p);
        let packet = enc.encode();
        for (total, n) in tx_use.iter_mut().zip(enc.tx_use) {
            *total += n;
        }
        let frame = Decoder::new().decode(&packet).unwrap().unwrap();
        assert_frames_equal(&frame, &enc.output());
    }
    assert!(tx_use.iter().all(|&n| n > 0), "every transform size was used: {tx_use:?}");
}

#[test]
fn fixed_transform_modes_and_the_loop_filter() {
    for (i, tx_mode) in [1u8, 2, 3].into_iter().enumerate() {
        let p = Params {
            base_q: 80,
            tx_mode,
            lf_level: [10, 36, 63][i],
            sharpness: [0, 2, 7][i],
            seed: 300 + i as u32,
            ..Params::new(96, 80)
        };
        let mut enc = TestEncoder::new(&p);
        let packet = enc.encode();
        let frame = Decoder::new().decode(&packet).unwrap().unwrap();
        assert_frames_equal(&frame, &enc.output());
    }
}

#[test]
fn two_tile_columns() {
    // 512 pixels = 8 superblocks: one tile column bit is coded.
    let p = Params { base_q: 30, tx_mode: TX_MODE_SELECT, tile_cols_log2: 1, seed: 7, ..Params::new(512, 24) };
    let mut enc = TestEncoder::new(&p);
    let packet = enc.encode();
    let frame = Decoder::new().decode(&packet).unwrap().unwrap();
    assert_frames_equal(&frame, &enc.output());
}

#[test]
fn intra_only_frame_refreshes_chosen_slots_and_show_existing_returns_it() {
    let mut dec = Decoder::new();
    let key = TestEncoder::new(&Params::new(16, 16)).encode();
    dec.decode(&key).unwrap().unwrap();
    // A hidden intra-only frame stored in slot 2 only. It resets all
    // probability contexts (reset_frame_context = 3), like the encoder
    // expects.
    let p = Params {
        key_frame: false,
        show_frame: false,
        refresh_frame_flags: 0b100,
        reset_frame_context: 3,
        seed: 5,
        ..Params::new(24, 16)
    };
    let mut enc = TestEncoder::new(&p);
    let packet = enc.encode();
    assert_eq!(dec.decode(&packet).unwrap(), None);
    // show_existing_frame of slot 2: frame marker, profile 0, show
    // existing, index 2.
    let mut w = BitWriter::default();
    w.put(2, 2);
    w.put(0, 2);
    w.put(1, 1);
    w.put(2, 3);
    let shown = dec.decode(&w.bytes).unwrap().unwrap();
    assert_frames_equal(&shown, &enc.target_output());
    // Slot 1 still holds the 16x16 key frame.
    let mut w = BitWriter::default();
    w.put(2, 2);
    w.put(0, 2);
    w.put(1, 1);
    w.put(1, 3);
    assert_eq!(dec.decode(&w.bytes).unwrap().unwrap().width, 16);
}

#[test]
fn superframe_with_hidden_frame_and_show_existing() {
    let p = Params { key_frame: true, show_frame: false, seed: 9, ..Params::new(40, 24) };
    let mut enc = TestEncoder::new(&p);
    let hidden = enc.encode();
    let mut w = BitWriter::default();
    w.put(2, 2);
    w.put(0, 2);
    w.put(1, 1);
    w.put(0, 3);
    let show = w.bytes;
    // Index: marker 0b110_01_001 (2-byte sizes, 2 frames).
    let marker = 0xc0 | (1 << 3) | 1;
    let mut packet = hidden.clone();
    packet.extend_from_slice(&show);
    packet.push(marker);
    packet.extend_from_slice(&(hidden.len() as u16).to_le_bytes());
    packet.extend_from_slice(&(show.len() as u16).to_le_bytes());
    packet.push(marker);
    assert_eq!(split_superframe(&packet).unwrap().len(), 2);
    let frame = Decoder::new().decode(&packet).unwrap().unwrap();
    assert_frames_equal(&frame, &enc.target_output());
}

#[test]
fn frame_area_is_bounded() {
    // Each side is within MAX_DIMENSION, but 16384x16384 is far more pixels
    // than any real stream; it must be refused before anything is allocated.
    let packet = |p: &Params| {
        let comp = compressed_header(p);
        let mut packet = uncompressed_header(p, comp.len());
        packet.extend_from_slice(&comp);
        packet.extend_from_slice(&[0; 64]);
        packet
    };
    let huge = Params { base_q: 60, tile_cols_log2: 2, ..Params::new(16384, 16384) };
    assert_eq!(Decoder::new().decode(&packet(&huge)), Err(Error::Unsupported("frame has too many pixels")));
    // A wide but short frame within the area limit is not refused for size.
    let wide = Params { base_q: 60, tile_cols_log2: 2, ..Params::new(16384, 8) };
    assert_ne!(Decoder::new().decode(&packet(&wide)), Err(Error::Unsupported("frame has too many pixels")));
}

#[test]
fn errors_instead_of_panics() {
    let packet = TestEncoder::new(&Params { base_q: 50, tx_mode: TX_MODE_SELECT, ..Params::new(64, 48) }).encode();
    let mut dec = Decoder::new();
    // Every truncation either decodes (tile data past the end reads as
    // zeros) or fails cleanly.
    for len in 0..packet.len() {
        let _ = dec.decode(&packet[..len]);
    }
    // Header-only truncations are reported as such.
    assert_eq!(Decoder::new().decode(&packet[..5]), Err(Error::Truncated));
    // Random corruption of the payload never panics.
    let mut seed = 1u32;
    for _ in 0..300 {
        let mut bad = packet.clone();
        for _ in 0..4 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let i = 12 + (seed >> 8) as usize % (bad.len() - 12);
            bad[i] ^= (seed >> 24) as u8 | 1;
        }
        let _ = Decoder::new().decode(&bad);
    }
    // An inter frame without any decoded reference frame.
    let mut w = BitWriter::default();
    w.put(2, 2);
    w.put(0, 2);
    w.put(0, 1);
    w.put(1, 1); // non-key frame
    w.put(1, 1); // shown
    w.put(0, 1);
    w.put(0, 2); // reset_frame_context
    w.put(0xff, 8); // refresh flags
    for _ in 0..3 {
        w.put(0, 4); // ref index + sign bias
    }
    w.put(0, 3); // no found_ref
    w.put(15, 16);
    w.put(15, 16);
    w.put(0, 1);
    w.put(0, 1); // hp mv
    w.put(1, 1); // switchable filter
    w.put(0, 4);
    w.put(0, 6 + 3 + 1);
    w.put(0, 8 + 3);
    w.put(0, 1);
    w.put(0, 1);
    w.put(1, 16);
    w.bytes.push(0);
    assert_eq!(Decoder::new().decode(&w.bytes), Err(Error::MissingReference));
    // show_existing_frame of an empty slot.
    let mut w = BitWriter::default();
    w.put(2, 2);
    w.put(0, 2);
    w.put(1, 1);
    w.put(3, 3);
    assert_eq!(Decoder::new().decode(&w.bytes), Err(Error::MissingReference));
}

#[test]
fn coefficient_probabilities_adapt_after_a_frame() {
    // refresh_frame_context = 1 and frame_parallel_decoding_mode = 0, so
    // context 0 must have moved away from the defaults after decoding.
    let packet = TestEncoder::new(&Params { base_q: 50, tx_mode: TX_MODE_SELECT, ..Params::new(64, 64) }).encode();
    let mut dec = Decoder::new();
    dec.decode(&packet).unwrap();
    assert_ne!(dec.contexts[0].coef, FrameContext::default().coef);
    assert_eq!(dec.contexts[1], FrameContext::default());
}

/// A libvpx stream with inter frames: 136x104 (odd numbers of 8x8 rows
/// and columns), 24 shown frames, two-pass with hidden alternate
/// reference frames, compound prediction, switchable filters and
/// temporally predicted segmentation. Made with ffmpeg 7.1 and libvpx
/// from synthetic moving pictures (`-c:v libvpx-vp9 -b:v 60k
/// -frame-parallel 0 -auto-alt-ref 1 -lag-in-frames 10 -cpu-used 1
/// -aq-mode 2 -g 16`, two passes).
const LIBVPX_INTER_STREAM: &[u8] = include_bytes!("testdata/inter_136x104.webm");

/// FNV-1a hashes of the I420 frames libvpx decodes from
/// [`LIBVPX_INTER_STREAM`] (through ffmpeg, raw output).
const LIBVPX_INTER_HASHES: [u64; 24] = [
    0x79cc16b44fa2cbd9, 0xeeabdc85d4df0884, 0x11c652190dd65b32, 0x1243a4c6dec84b02,
    0x8dca42d6635bc8e2, 0xd5fec6e8db4b2cc8, 0x9d89d5c7e5b195d4, 0x6a3c802578cf6b71,
    0xf8ff9c67b929911a, 0xba45aef1ca3ba290, 0x3a9a26e81b4a8b7f, 0x43635a542149240d,
    0xb1a4b9f6f98834d0, 0x53deaea26d126fef, 0xcb1eb9a45b80da09, 0xf4acf28862a8db15,
    0x2a6818412e10c901, 0xbafb23d217fa14d3, 0x3f9dd058feda2384, 0x71855a1c3ed4c84a,
    0xf41d225fbc5e6342, 0x206cb30490622bf1, 0x327e2624d175cc4a, 0xf1b8ebeaf0167634,
];

fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for part in parts {
        for &b in *part {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

fn libvpx_packets() -> Vec<Vec<u8>> {
    let file = crate::webm::parse(LIBVPX_INTER_STREAM).unwrap();
    let track = file.tracks.iter().find(|t| t.codec_id == "V_VP9").unwrap().number;
    file.frames.into_iter().filter(|f| f.track == track).map(|f| f.data).collect()
}

#[test]
fn libvpx_inter_stream_matches_the_reference_decoder() {
    let mut decoder = Decoder::new();
    let mut hashes = Vec::new();
    for packet in libvpx_packets() {
        if let Some(f) = decoder.decode(&packet).unwrap() {
            assert_eq!((f.width, f.height), (136, 104));
            hashes.push(fnv1a(&[&f.y, &f.u, &f.v]));
        }
    }
    assert_eq!(hashes, LIBVPX_INTER_HASHES);
    // The stream really covers what it is meant to.
    let s = &decoder.stats;
    assert!(s.hidden >= 2 && s.inter >= 20, "{s:?}");
    assert!(s.compound_blocks > 0 && s.reference_mode[2] > 0, "{s:?}");
    assert!(s.inter_modes.iter().all(|&n| n > 0), "{s:?}");
    assert!(s.filters.iter().all(|&n| n > 0), "{s:?}");
    assert!(s.segment_map[0] > 0 && s.intra_blocks > 0, "{s:?}");
    assert_eq!(s.frame_parallel, 0);
}

/// Inter frames predicted from references of another size. libvpx
/// streams change size only at key frames here, so this one is spliced:
/// the first key frame of [`LIBVPX_INTER_STREAM`], three inter frames of
/// a 104x80 error-resilient libvpx stream (each resets its probabilities,
/// so it parses the same in any context) predicting from the 136x104
/// picture, then three inter frames of a 136x104 error-resilient stream
/// predicting from 104x80 pictures. The headers were rewritten to code
/// the frame size explicitly. The hashes are of libvpx's output for this
/// very stream.
const SCALED_REFS_STREAM: &[u8] = include_bytes!("testdata/scaled_refs.webm");
const SCALED_REFS_FRAMES: [(u32, u32, u64); 7] = [
    (136, 104, 0x79cc16b44fa2cbd9),
    (104, 80, 0xddd009a3fff4a6cd),
    (104, 80, 0xafb22b2f1de7894d),
    (104, 80, 0xfe53213b3e8a6d7e),
    (136, 104, 0xdccf850d6316c14e),
    (136, 104, 0x9127c13b714925cf),
    (136, 104, 0xd4f76918fcbaed6e),
];

#[test]
fn scaled_references_match_the_reference_decoder() {
    let file = crate::webm::parse(SCALED_REFS_STREAM).unwrap();
    let mut decoder = Decoder::new();
    let mut got = Vec::new();
    for frame in file.frames {
        if let Some(f) = decoder.decode(&frame.data).unwrap() {
            got.push((f.width, f.height, fnv1a(&[&f.y, &f.u, &f.v])));
        }
    }
    assert_eq!(got, SCALED_REFS_FRAMES);
    assert!(decoder.stats.scaled_reference >= 2);
}

#[test]
fn corrupt_inter_frames_never_panic() {
    let packets = libvpx_packets();
    let mut seed = 7u32;
    let mut rand = |n: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (seed >> 8) as usize % n.max(1)
    };
    for trial in 0..120 {
        let target = 1 + rand(packets.len() - 1);
        let mut decoder = Decoder::new();
        for (i, packet) in packets.iter().enumerate().take(target + 3) {
            let mut p = packet.clone();
            if i == target {
                if trial % 3 == 0 {
                    p.truncate(rand(p.len()));
                } else {
                    for _ in 0..1 + rand(6) {
                        let at = rand(p.len());
                        p[at] ^= 1 << rand(8);
                    }
                }
            }
            let _ = decoder.decode(&p);
        }
    }
}

/// Writes one motion vector component without high precision (the
/// inverse of `read_mv_component`); `v` must be even.
fn write_mv_component(e: &mut BoolEncoder, p: &super::probs::MvComponentProbs, v: i32) {
    let z = v.unsigned_abs() - 1;
    let class = if z < 16 { 0 } else { (31 - (z >> 3).leading_zeros()).min(10) };
    let offset = z - if class == 0 { 0 } else { 2 << (class + 2) };
    let (d, fr) = (offset >> 3, (offset >> 1) & 3);
    assert_eq!(offset & 1, 1, "without high precision the eighth-pel bit is 1");
    e.write_bool(v < 0, p.sign);
    e.write_tree(&MV_CLASS_TREE, &p.classes, class as u8);
    if class == 0 {
        e.write_bool(d == 1, p.class0[0]);
        e.write_tree(&MV_FP_TREE, &p.class0_fr[d as usize], fr as u8);
    } else {
        for i in 0..class {
            e.write_bool((d >> i) & 1 == 1, p.bits[i as usize]);
        }
        e.write_tree(&MV_FP_TREE, &p.fr, fr as u8);
    }
}

/// A 128x64 inter frame following a key frame: two 64x64 blocks, both
/// NEWMV from LAST with vectors `mvs` (quarter-pel, no high precision)
/// and no residual, no loop filter, and the fixed interpolation filter
/// coded by `filter_literal`. The second vector is coded relative to the
/// first (its NEARESTMV). LAST is reference slot `last_slot`.
fn hand_built_inter_frame(mvs: [Mv; 2], filter_literal: u32, last_slot: u32) -> Vec<u8> {
    let fc = FrameContext::default();
    let mut e = BoolEncoder::new();
    e.write_literal(0, 2); // ONLY_4X4
    e.write_literal(0, 1); // no coefficient updates
    // skip (3), inter mode (21), is_inter (4), single_ref (10), y_mode
    // (36), partition (48) probabilities, then the motion vector ones
    // (3 joints, 2 x 22, 2 x 9): no updates.
    for _ in 0..3 + 21 + 4 + 10 + 36 + 48 {
        e.write_bool(false, 252);
    }
    for _ in 0..3 + 2 * 22 + 2 * 9 {
        e.write_bool(false, 252);
    }
    let compressed = e.finish();

    let mut e = BoolEncoder::new();
    for (sb, mv) in mvs.iter().enumerate() {
        e.write_tree(&PARTITION_TREE, &DEFAULT_PARTITION_PROBS[12], 0); // PARTITION_NONE
        e.write_bool(true, fc.skip[sb]); // skip; the left block is skipped for the second
        e.write_bool(true, fc.is_inter[0]); // inter: no or inter neighbours
        let ref_ctx = if sb == 0 { 2 } else { 4 };
        e.write_bool(false, fc.single_ref[ref_ctx][0]); // LAST
        // Mode context: no neighbour (2), then a NEWMV neighbour (3).
        let mode_ctx = if sb == 0 { 2 } else { 3 };
        e.write_tree(&INTER_MODE_TREE, &fc.inter_mode[mode_ctx], NEWMV - NEARESTMV);
        let best = if sb == 0 { Mv::ZERO } else { mvs[0] };
        let diff = (i32::from(mv.row - best.row), i32::from(mv.col - best.col));
        let joint = u8::from(diff.0 != 0) * 2 + u8::from(diff.1 != 0);
        e.write_tree(&MV_JOINT_TREE, &fc.mv_joint, joint);
        if diff.0 != 0 {
            write_mv_component(&mut e, &fc.mv[0], diff.0);
        }
        if diff.1 != 0 {
            write_mv_component(&mut e, &fc.mv[1], diff.1);
        }
    }
    let tile = e.finish();

    let mut w = BitWriter::default();
    w.put(2, 2); // frame marker
    w.put(0, 2); // profile 0
    w.put(0, 1); // show_existing_frame
    w.put(1, 1); // inter frame
    w.put(1, 1); // show_frame
    w.put(0, 1); // error_resilient_mode
    w.put(0, 2); // reset_frame_context
    w.put(1, 8); // refresh LAST's slot
    for slot in [last_slot, 3, 4] {
        w.put(slot, 3); // ref_frame_idx
        w.put(0, 1); // sign bias
    }
    w.put(1, 1); // size from LAST
    w.put(0, 1); // render size equals frame size
    w.put(0, 1); // allow_high_precision_mv
    w.put(0, 1); // fixed filter...
    w.put(filter_literal, 2); // ...0 smooth, 1 regular, 2 sharp, 3 bilinear
    w.put(0, 1); // refresh_frame_context
    w.put(1, 1); // frame_parallel_decoding_mode
    w.put(1, 2); // frame_context_idx 1 (still the defaults)
    w.put(0, 6 + 3 + 1); // loop filter off, no deltas
    w.put(60, 8); // base_q_idx
    w.put(0, 3);
    w.put(0, 1); // no segmentation
    w.put(0, 1); // one tile row (two superblocks allow no tile columns)
    w.put(compressed.len() as u32, 16);
    let mut packet = w.bytes;
    packet.extend_from_slice(&compressed);
    packet.extend_from_slice(&tile);
    packet
}

/// Motion compensation written directly from the formulas of section
/// 8.5.2.4 for an unscaled reference: `src` is a `pw x ph` plane, the
/// picture is split in 64-luma-pixel-wide halves moved by `mvs`.
fn motion_compensate(src: &[u8], pw: usize, ph: usize, ss: usize, mvs: [Mv; 2], kernels: &[[i16; 8]; 16]) -> Vec<u8> {
    let px = |x: i64, y: i64| i32::from(src[y.clamp(0, ph as i64 - 1) as usize * pw + x.clamp(0, pw as i64 - 1) as usize]);
    let mut out = vec![0u8; pw * ph];
    for y in 0..ph {
        for x in 0..pw {
            let mv = mvs[(x << ss) / 64];
            // Sixteenth-pel position in this plane.
            let fx = (x as i64) * 16 + i64::from(mv.col) * (2 >> ss);
            let fy = (y as i64) * 16 + i64::from(mv.row) * (2 >> ss);
            let (ix, iy) = (fx >> 4, fy >> 4);
            let (kx, ky) = (&kernels[(fx & 15) as usize], &kernels[(fy & 15) as usize]);
            let mut sum = 0;
            for (r, &kyr) in ky.iter().enumerate() {
                let mut h = 0;
                for (t, &k) in kx.iter().enumerate() {
                    h += i32::from(k) * px(ix + t as i64 - 3, iy + r as i64 - 3);
                }
                let h = ((h + 64) >> 7).clamp(0, 255);
                sum += i32::from(kyr) * h;
            }
            out[y * pw + x] = ((sum + 64) >> 7).clamp(0, 255) as u8;
        }
    }
    out
}

/// Whole-pixel vectors: the output is the key frame shifted block by
/// block, with edge extension.
#[test]
fn hand_built_inter_frame_moves_whole_blocks() {
    let mut key_enc = TestEncoder::new(&Params::new(128, 64));
    let key = key_enc.encode();
    let reference = key_enc.target_output();
    // Multiples of 16 eighth pels: chroma moves by whole pixels too.
    let mvs = [Mv { row: -16, col: 32 }, Mv { row: 32, col: -48 }];
    let mut dec = Decoder::new();
    dec.decode(&key).unwrap().unwrap();
    let got = dec.decode(&hand_built_inter_frame(mvs, 1, 0)).unwrap().unwrap();
    let plane = |src: &[u8], pw: usize, ph: usize, ss: usize| -> Vec<u8> {
        let mut out = vec![0u8; pw * ph];
        for y in 0..ph {
            for x in 0..pw {
                let mv = mvs[(x << ss) / 64];
                let sy = (y as i32 + i32::from(mv.row) / (8 << ss)).clamp(0, ph as i32 - 1) as usize;
                let sx = (x as i32 + i32::from(mv.col) / (8 << ss)).clamp(0, pw as i32 - 1) as usize;
                out[y * pw + x] = src[sy * pw + sx];
            }
        }
        out
    };
    let want = Frame {
        y: plane(&reference.y, 128, 64, 0),
        u: plane(&reference.u, 64, 32, 1),
        v: plane(&reference.v, 64, 32, 1),
        ..reference.clone()
    };
    assert_frames_equal(&got, &want);
}

/// Sub-pixel vectors with each of the four fixed frame filters.
#[test]
fn hand_built_inter_frames_with_every_fixed_filter() {
    let mut key_enc = TestEncoder::new(&Params { seed: 3, ..Params::new(128, 64) });
    let key = key_enc.encode();
    let reference = key_enc.target_output();
    // Quarter-pel vectors (eighth-pel units, even), pointing partly
    // outside the picture.
    let mvs = [Mv { row: -22, col: 46 }, Mv { row: 14, col: -6 }];
    // Header literal -> filter type (EIGHTTAP_SMOOTH, EIGHTTAP,
    // EIGHTTAP_SHARP, BILINEAR).
    for (literal, filter) in [(0u32, 1usize), (1, 0), (2, 2), (3, 3)] {
        let mut dec = Decoder::new();
        dec.decode(&key).unwrap().unwrap();
        let got = dec.decode(&hand_built_inter_frame(mvs, literal, 0)).unwrap().unwrap();
        let k = &SUBPEL_FILTERS[filter];
        let want = Frame {
            y: motion_compensate(&reference.y, 128, 64, 0, mvs, k),
            u: motion_compensate(&reference.u, 64, 32, 1, mvs, k),
            v: motion_compensate(&reference.v, 64, 32, 1, mvs, k),
            ..reference.clone()
        };
        assert_frames_equal(&got, &want);
    }
}

/// Key frame, then a hidden intra-only frame stored in slot 5 only, then
/// an inter frame predicting from slot 5: the intra-only picture must be
/// the reference, and the hidden frame's (intra) motion vectors must not
/// be used as candidates.
#[test]
fn inter_frame_after_a_hidden_intra_only_frame() {
    let key = TestEncoder::new(&Params::new(128, 64)).encode();
    // The test encoder codes with the default probabilities, so the
    // intra-only frame resets all contexts (reset_frame_context = 3).
    let p = Params {
        key_frame: false,
        show_frame: false,
        refresh_frame_flags: 1 << 5,
        reset_frame_context: 3,
        seed: 21,
        ..Params::new(128, 64)
    };
    let mut intra_enc = TestEncoder::new(&p);
    let intra_only = intra_enc.encode();
    let reference = intra_enc.target_output();
    let mvs = [Mv { row: 6, col: -10 }, Mv { row: -4, col: 12 }];
    let mut dec = Decoder::new();
    dec.decode(&key).unwrap().unwrap();
    assert_eq!(dec.decode(&intra_only).unwrap(), None);
    let got = dec.decode(&hand_built_inter_frame(mvs, 2, 5)).unwrap().unwrap();
    let k = &SUBPEL_FILTERS[2];
    let want = Frame {
        y: motion_compensate(&reference.y, 128, 64, 0, mvs, k),
        u: motion_compensate(&reference.u, 64, 32, 1, mvs, k),
        v: motion_compensate(&reference.v, 64, 32, 1, mvs, k),
        ..reference.clone()
    };
    assert_frames_equal(&got, &want);
}

/// Developer check against a reference decoder; not run by default.
///
/// The stream comes from `SLOP_VP9_WEBM` (a WebM file; its first video
/// track is used) or `SLOP_VP9_FRAMES` (a file of `(u32 little-endian
/// size, frame)` records). `SLOP_VP9_YUV` names the reference decoder's
/// raw I420 output for the same stream (`ffmpeg -i in.webm -fps_mode
/// passthrough -f rawvideo -pix_fmt yuv420p out.yuv`). Every shown frame
/// must match the reference exactly.
#[test]
#[ignore]
fn compare_with_reference_decoder() {
    let Ok(yuv_path) = std::env::var("SLOP_VP9_YUV") else {
        eprintln!("set SLOP_VP9_WEBM or SLOP_VP9_FRAMES, and SLOP_VP9_YUV, to run this check");
        return;
    };
    let packets: Vec<Vec<u8>> = if let Ok(webm_path) = std::env::var("SLOP_VP9_WEBM") {
        let file = crate::webm::parse(&std::fs::read(webm_path).unwrap()).unwrap();
        let track = file.tracks.iter().find(|t| t.codec_id == "V_VP9").expect("no VP9 track").number;
        file.frames.into_iter().filter(|f| f.track == track).map(|f| f.data).collect()
    } else {
        let data = std::fs::read(std::env::var("SLOP_VP9_FRAMES").unwrap()).unwrap();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos + 4 <= data.len() {
            let size = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            out.push(data[pos + 4..pos + 4 + size].to_vec());
            pos += 4 + size;
        }
        out
    };
    let reference = std::fs::read(yuv_path).unwrap();
    let mut decoder = Decoder::new();
    let (mut ref_pos, mut shown) = (0usize, 0usize);
    let started = std::time::Instant::now();
    for packet in &packets {
        let frame = match decoder.decode(packet) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(e) => panic!("frame {shown}: {e}"),
        };
        if let Ok(dump) = std::env::var("SLOP_VP9_DUMP") {
            let mut out = std::fs::OpenOptions::new().create(true).append(true).open(dump).unwrap();
            std::io::Write::write_all(&mut out, &[&frame.y[..], &frame.u, &frame.v].concat()).unwrap();
        }
        let mut planes = Vec::new();
        for plane in [&frame.y, &frame.u, &frame.v] {
            let want = &reference[ref_pos..ref_pos + plane.len()];
            ref_pos += plane.len();
            let sse: f64 = plane.iter().zip(want).map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2)).sum();
            let mismatches = plane.iter().zip(want).filter(|(a, b)| a != b).count();
            planes.push((mismatches, 10.0 * (255.0f64.powi(2) * plane.len() as f64 / sse.max(1e-9)).log10()));
        }
        eprintln!("frame {shown} {}x{}: (mismatches, PSNR) per plane {planes:?}", frame.width, frame.height);
        assert!(planes.iter().all(|&(m, _)| m == 0), "frame {shown} differs from the reference");
        shown += 1;
    }
    eprintln!("{shown} frames match, decoded in {:?}", started.elapsed());
    eprintln!("{:#?}", decoder.stats);
    assert!(shown > 0, "no frame decoded");
    assert_eq!(ref_pos, reference.len(), "the reference has more frames");
}
