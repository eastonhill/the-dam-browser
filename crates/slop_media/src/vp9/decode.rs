//! Tile, partition and block decoding (VP9 specification sections 6.4 and
//! 9.3, with reconstruction from section 8.5 to 8.7).
//!
//! A frame is split into tiles; each tile is a sequence of 64x64
//! superblocks, each recursively split into blocks by the partition tree.
//! For every block the decoder reads its mode info (segment, skip flag,
//! transform size, prediction modes, and for inter blocks the reference
//! frames and motion vectors), then predicts each plane, intra blocks one
//! transform block at a time, inter blocks as a whole from the reference
//! frames, and adds the decoded residual.
//!
//! Every symbol read in an inter frame is also counted, for the backward
//! adaptation of the probabilities after the frame (section 8.4).

use super::bits::BoolDecoder;
use super::header::{
    FrameHeader, LoopFilterParams, SegmentationParams, SEG_LVL_ALT_L, SEG_LVL_ALT_Q, SEG_LVL_REF_FRAME, SEG_LVL_SKIP,
};
use super::inter::{self, BlockPos, RefPlane, Scale};
use super::intra::{self, Edges};
use super::mvref::{Mv, MvRefContext, PrevMv};
use super::probs::{
    CompressedHeader, Counts, FrameContext, ALTREF_FRAME, COMPOUND_REFERENCE, GOLDEN_FRAME, INTRA_FRAME, LAST_FRAME,
    NONE_FRAME, REFERENCE_MODE_SELECT, SWITCHABLE, TX_MODE_SELECT, TX_MODE_TO_BIGGEST_TX_SIZE,
};
use super::tables::{
    AC_QLOOKUP, CAT1_PROB, CAT2_PROB, CAT3_PROB, CAT4_PROB, CAT5_PROB, CAT6_PROB, COEFBAND_4X4, COEFBAND_8X8PLUS,
    COEF_CON_TREE, DC_QLOOKUP, ENERGY_CLASS, INTERP_FILTER_TREE, INTER_MODE_TREE, INTRA_MODE_TREE, KF_PARTITION_PROBS,
    KF_UV_MODE_PROBS, KF_Y_MODE_PROBS, MV_CLASS_TREE, MV_FP_TREE, MV_JOINT_TREE, NEARESTMV, NEARMV, NEWMV,
    PARETO8_FULL, PARTITION_TREE, SEGMENT_TREE, SIZE_GROUP, ZEROMV,
};
use super::transform::{self, ADST_ADST, ADST_DCT, DCT_ADST, DCT_DCT};
use super::Error;
use std::sync::OnceLock;

/// Block sizes (`BLOCK_4X4` .. `BLOCK_64X64`).
pub(crate) const BLOCK_4X4: u8 = 0;
pub(crate) const BLOCK_8X8: u8 = 3;
pub(crate) const BLOCK_64X64: u8 = 12;

/// Width and height of each block size in 4x4 units.
pub(crate) const NUM_4X4_W: [u8; 13] = [1, 1, 2, 2, 2, 4, 4, 4, 8, 8, 8, 16, 16];
pub(crate) const NUM_4X4_H: [u8; 13] = [1, 2, 1, 2, 4, 2, 4, 8, 4, 8, 16, 8, 16];
/// Width and height in 8x8 (mode info) units, at least one.
pub(crate) const NUM_8X8_W: [u8; 13] = [1, 1, 1, 1, 1, 2, 2, 2, 4, 4, 4, 8, 8];
pub(crate) const NUM_8X8_H: [u8; 13] = [1, 1, 1, 1, 2, 1, 2, 4, 2, 4, 8, 4, 8];
const B_WIDTH_LOG2: [u8; 13] = [0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4];
const B_HEIGHT_LOG2: [u8; 13] = [0, 1, 0, 1, 2, 1, 2, 3, 2, 3, 4, 3, 4];
const MI_WIDTH_LOG2: [u8; 13] = [0, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3];
/// Largest transform that fits in each block size.
pub(crate) const MAX_TX_SIZE: [u8; 13] = [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 3];

const PARTITION_NONE: u8 = 0;
const PARTITION_HORZ: u8 = 1;
const PARTITION_VERT: u8 = 2;
const PARTITION_SPLIT: u8 = 3;

/// `interp_filter` of intra blocks (SWITCHABLE_FILTERS): counts as "no
/// filter" in the filter context.
const NO_FILTER: u8 = 3;

/// `subsize_lookup[partition][bsize]` for the square sizes that can be
/// partitioned (8x8, 16x16, 32x32, 64x64).
fn subsize(partition: u8, bsize: u8) -> u8 {
    // Square sizes are 3, 6, 9, 12; the horizontal/vertical halves sit
    // right after/before them and the split size three below.
    match partition {
        PARTITION_NONE => bsize,
        PARTITION_HORZ => {
            if bsize == BLOCK_8X8 {
                2 // BLOCK_8X4
            } else {
                bsize - 1 // e.g. 16x16 (6) -> 16x8 (5)
            }
        }
        PARTITION_VERT => {
            if bsize == BLOCK_8X8 {
                1 // BLOCK_4X8
            } else {
                bsize - 2 // e.g. 16x16 (6) -> 8x16 (4)
            }
        }
        _ => bsize - 3,
    }
}

/// Transform type implied by an intra mode (`mode2txfm_map`).
const MODE_TO_TX_TYPE: [u8; 10] = [
    DCT_DCT,   // DC
    ADST_DCT,  // V
    DCT_ADST,  // H
    DCT_DCT,   // D45
    ADST_ADST, // D135
    ADST_DCT,  // D117
    DCT_ADST,  // D153
    DCT_ADST,  // D207
    ADST_DCT,  // D63
    ADST_ADST, // TM
];

/// Everything later blocks, the loop filter and the next frame need to
/// know about one 8x8 mode info unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModeInfo {
    pub(crate) sb_size: u8,
    /// Prediction modes of the four 4x4 quarters (all equal for 8x8 and
    /// larger): intra modes 0..9 for intra blocks, NEARESTMV..NEWMV for
    /// inter blocks.
    pub(crate) sub_modes: [u8; 4],
    pub(crate) uv_mode: u8,
    pub(crate) skip: bool,
    pub(crate) tx_size: u8,
    pub(crate) segment_id: u8,
    pub(crate) is_inter: bool,
    /// Reference frames: `[INTRA_FRAME, NONE]` for intra blocks,
    /// `[ref, NONE]` for single prediction, two references for compound.
    pub(crate) ref_frame: [i8; 2],
    /// Motion vectors of the four 4x4 quarters for each reference (all
    /// equal for 8x8 and larger blocks); `mv[3]` is the block's vector.
    pub(crate) mv: [[Mv; 2]; 4],
    /// EIGHTTAP, EIGHTTAP_SMOOTH, EIGHTTAP_SHARP, BILINEAR, or 3 for intra.
    pub(crate) interp_filter: u8,
    /// The segment id was taken from the previous segmentation map.
    pub(crate) seg_id_predicted: bool,
    /// Loop filter level of the block (0 disables filtering).
    pub(crate) filter_level: u8,
    /// Position of this unit inside its block, in 8x8 units.
    pub(crate) col_offset: u8,
    pub(crate) row_offset: u8,
}

impl ModeInfo {
    /// Transform size used by the chroma planes (4:2:0).
    pub(crate) fn uv_tx_size(&self) -> u8 {
        uv_tx_size(self.sb_size, self.tx_size)
    }

    /// The block's mode (`y_mode`): the mode of the last 4x4 quarter.
    pub(crate) fn mode(&self) -> u8 {
        self.sub_modes[3]
    }

    fn has_second_ref(&self) -> bool {
        self.ref_frame[1] > INTRA_FRAME
    }
}

/// `get_uv_tx_size()` for 4:2:0: the luma size, limited to what fits in
/// the half-size chroma block.
pub(crate) fn uv_tx_size(bsize: u8, tx_size: u8) -> u8 {
    if bsize < BLOCK_8X8 {
        return 0;
    }
    let w4 = NUM_4X4_W[usize::from(bsize)] >> 1;
    let h4 = NUM_4X4_H[usize::from(bsize)] >> 1;
    let max_uv = w4.min(h4).trailing_zeros() as u8;
    tx_size.min(max_uv)
}

/// The decoded picture: three planes padded to whole superblocks so that
/// blocks crossing the right or bottom edge can be reconstructed in full.
#[derive(Clone, Debug)]
pub(crate) struct FrameBuffer {
    pub(crate) planes: [Vec<u8>; 3],
    pub(crate) strides: [usize; 3],
}

impl FrameBuffer {
    pub(crate) fn new(sb64_cols: usize, sb64_rows: usize) -> Self {
        let (w, h) = (sb64_cols * 64, sb64_rows * 64);
        FrameBuffer {
            planes: [vec![0; w * h], vec![0; (w / 2) * (h / 2)], vec![0; (w / 2) * (h / 2)]],
            strides: [w, w / 2, w / 2],
        }
    }
}

/// A reference frame as seen by the frame being decoded.
#[derive(Clone, Copy)]
pub(crate) struct RefSlot<'a> {
    pub(crate) buffer: &'a FrameBuffer,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// `None` when the reference size is not usable from this frame size.
    pub(crate) scale: Option<Scale>,
}

/// Inputs of an inter frame besides the headers.
#[derive(Clone, Copy, Default)]
pub(crate) struct InterInputs<'a> {
    /// LAST, GOLDEN and ALTREF (`ref_frame_idx` already applied).
    pub(crate) refs: [Option<RefSlot<'a>>; 3],
    /// The previous frame's motion vectors, when `UsePrevFrameMvs` holds.
    pub(crate) prev_mvs: Option<&'a [PrevMv]>,
    /// The previous segmentation map (`PrevSegmentIds`), one entry per
    /// 8x8 unit of this frame size, or empty when there is none.
    pub(crate) prev_segment_ids: &'a [u8],
}

/// A scan order with the two neighbours (already decoded positions) whose
/// token energy forms the context of each later coefficient (the
/// specification's coefficient context process in section 9.3).
pub(crate) struct ScanOrder {
    pub(crate) scan: &'static [u16],
    pub(crate) neighbors: Vec<[u16; 2]>,
}

/// The ten scan orders: `[tx_size][kind]` with kind 0 = default, 1 = row
/// (for ADST_DCT), 2 = column (for DCT_ADST); 32x32 only has the default.
pub(crate) fn scan_orders() -> &'static [[ScanOrder; 3]; 4] {
    use super::tables::*;
    static ORDERS: OnceLock<[[ScanOrder; 3]; 4]> = OnceLock::new();
    ORDERS.get_or_init(|| {
        let make = |scan: &'static [u16], kind: u8| {
            let n = (scan.len() as f64).sqrt() as usize;
            let mut neighbors = vec![[0u16; 2]; scan.len() + 1];
            for (c, nb) in neighbors.iter_mut().enumerate().take(scan.len()).skip(1) {
                let pos = usize::from(scan[c]);
                let (i, j) = (pos / n, pos % n);
                let above = (pos.saturating_sub(n)) as u16;
                let left = (pos.saturating_sub(1)) as u16;
                *nb = if i > 0 && j > 0 {
                    match kind {
                        1 => [left, left],   // row scan: left neighbour only
                        2 => [above, above], // column scan: above neighbour only
                        _ => [above, left],
                    }
                } else if i > 0 {
                    [above, above]
                } else {
                    [left, left]
                };
            }
            ScanOrder { scan, neighbors }
        };
        [
            [make(&DEFAULT_SCAN_4X4, 0), make(&ROW_SCAN_4X4, 1), make(&COL_SCAN_4X4, 2)],
            [make(&DEFAULT_SCAN_8X8, 0), make(&ROW_SCAN_8X8, 1), make(&COL_SCAN_8X8, 2)],
            [make(&DEFAULT_SCAN_16X16, 0), make(&ROW_SCAN_16X16, 1), make(&COL_SCAN_16X16, 2)],
            [make(&DEFAULT_SCAN_32X32, 0), make(&DEFAULT_SCAN_32X32, 0), make(&DEFAULT_SCAN_32X32, 0)],
        ]
    })
}

/// Tile boundaries in mode info units.
#[derive(Clone, Copy)]
struct Tile {
    mi_col_start: usize,
    mi_col_end: usize,
}

/// `get_tile_offset()`: start of tile `idx` out of `1 << log2` along an
/// axis of `mis` mode info units, in whole superblocks.
fn tile_offset(idx: usize, mis: usize, log2: u32) -> usize {
    let sbs = (mis + 7) >> 3;
    let offset = ((idx * sbs) >> log2) << 3;
    offset.min(mis)
}

/// Per-frame decoding state.
pub(crate) struct FrameDecoder<'a> {
    hdr: &'a FrameHeader,
    seg: &'a SegmentationParams,
    fc: &'a FrameContext,
    ch: CompressedHeader,
    inputs: InterInputs<'a>,
    pub(crate) counts: Counts,
    tx_mode: u8,
    lossless: bool,
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    /// Mode info for every 8x8 unit of the frame, row major.
    pub(crate) mi: Vec<ModeInfo>,
    pub(crate) frame: FrameBuffer,
    /// The segmentation map of this frame (`SegmentIds`), meaningful when
    /// segmentation is enabled.
    pub(crate) segment_ids: Vec<u8>,
    /// Whether the last transform block touching each 4x4 column (above)
    /// or row (left, within the superblock row) had coefficients.
    above_nonzero: [Vec<u8>; 3],
    left_nonzero: [[u8; 16]; 3],
    /// Partition contexts: how finely the blocks above and to the left were
    /// split (section 9.3, partition context).
    above_partition: Vec<u8>,
    left_partition: [u8; 8],
    /// `[segment][plane > 0][dc, ac]` dequantization factors.
    dequant: [[[i32; 2]; 2]; 8],
    /// Loop filter level for each segment, reference frame and mode class
    /// (`lvl[segment][ref][mode_lf_lut]`, section 8.8.1).
    filter_levels: [[[u8; 2]; 4]; 8],
    coefs: Vec<i32>,
    token_cache: Vec<u8>,
    /// Prediction scratch for the second reference of compound blocks.
    pred: Vec<u8>,
    /// First error met inside the tile data (the block functions keep
    /// going so that they need no error plumbing; the frame is rejected).
    error: Option<Error>,
}

impl<'a> FrameDecoder<'a> {
    pub(crate) fn new(
        hdr: &'a FrameHeader,
        seg: &'a SegmentationParams,
        lf: &LoopFilterParams,
        fc: &'a FrameContext,
        ch: CompressedHeader,
        inputs: InterInputs<'a>,
    ) -> Self {
        let mi_cols = hdr.mi_cols() as usize;
        let mi_rows = hdr.mi_rows() as usize;
        let aligned_cols = hdr.sb64_cols() as usize * 8;
        let mut dequant = [[[0i32; 2]; 2]; 8];
        let mut filter_levels = [[[0u8; 2]; 4]; 8];
        let q = hdr.quant;
        for (segment, dq) in dequant.iter_mut().enumerate() {
            // vp9_get_qindex(): per-segment quantizer.
            let mut qindex = i32::from(q.base_q_idx);
            if seg.feature_active(segment, SEG_LVL_ALT_Q) {
                let data = i32::from(seg.feature_data[segment][SEG_LVL_ALT_Q]);
                qindex = if seg.abs_or_delta_update { data } else { qindex + data };
            }
            let qindex = qindex.clamp(0, 255);
            let look = |table: &[i16; 256], delta: i8| i32::from(table[(qindex + i32::from(delta)).clamp(0, 255) as usize]);
            dq[0] = [look(&DC_QLOOKUP, q.delta_q_y_dc), look(&AC_QLOOKUP, 0)];
            dq[1] = [look(&DC_QLOOKUP, q.delta_q_uv_dc), look(&AC_QLOOKUP, q.delta_q_uv_ac)];
            filter_levels[segment] = segment_filter_levels(lf, seg, segment);
        }
        FrameDecoder {
            hdr,
            seg,
            fc,
            ch,
            inputs,
            counts: Counts::default(),
            tx_mode: ch.tx_mode,
            lossless: q.lossless(),
            mi_rows,
            mi_cols,
            mi: vec![ModeInfo::default(); mi_rows * mi_cols],
            frame: FrameBuffer::new(hdr.sb64_cols() as usize, hdr.sb64_rows() as usize),
            segment_ids: vec![0; mi_rows * mi_cols],
            above_nonzero: [vec![0; aligned_cols * 2], vec![0; aligned_cols], vec![0; aligned_cols]],
            left_nonzero: [[0; 16]; 3],
            above_partition: vec![0; aligned_cols],
            left_partition: [0; 8],
            dequant,
            filter_levels,
            coefs: vec![0; 1024],
            token_cache: vec![0; 1024],
            pred: vec![0; 64 * 64],
            error: None,
        }
    }

    fn fail(&mut self, e: Error) {
        if self.error.is_none() {
            self.error = Some(e);
        }
    }

    /// `decode_tiles()`: `data` holds the tile data that follows the
    /// compressed header.
    pub(crate) fn decode_tiles(&mut self, data: &[u8]) -> Result<(), Error> {
        let tile_cols = 1usize << self.hdr.tile_cols_log2;
        let tile_rows = 1usize << self.hdr.tile_rows_log2;
        let mut pos = 0usize;
        for tile_row in 0..tile_rows {
            for tile_col in 0..tile_cols {
                let last = tile_row == tile_rows - 1 && tile_col == tile_cols - 1;
                let size = if last {
                    data.len() - pos
                } else {
                    let b = data.get(pos..pos + 4).ok_or(Error::Truncated)?;
                    pos += 4;
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize
                };
                let end = pos.checked_add(size).ok_or(Error::Truncated)?;
                let tile_data = data.get(pos..end).ok_or(Error::Truncated)?;
                pos = end;
                let row_start = tile_offset(tile_row, self.mi_rows, self.hdr.tile_rows_log2);
                let row_end = tile_offset(tile_row + 1, self.mi_rows, self.hdr.tile_rows_log2);
                let tile = Tile {
                    mi_col_start: tile_offset(tile_col, self.mi_cols, self.hdr.tile_cols_log2),
                    mi_col_end: tile_offset(tile_col + 1, self.mi_cols, self.hdr.tile_cols_log2),
                };
                let mut bd = BoolDecoder::new(tile_data)?;
                for mi_row in (row_start..row_end).step_by(8) {
                    // clear_left_context()
                    self.left_nonzero = [[0; 16]; 3];
                    self.left_partition = [0; 8];
                    for mi_col in (tile.mi_col_start..tile.mi_col_end).step_by(8) {
                        self.decode_partition(&mut bd, tile, mi_row, mi_col, BLOCK_64X64);
                    }
                }
                if let Some(e) = self.error.take() {
                    return Err(e);
                }
                if bd.overran() {
                    return Err(Error::Invalid("tile data ended early"));
                }
            }
        }
        Ok(())
    }

    /// `decode_partition()` (section 6.4).
    fn decode_partition(&mut self, bd: &mut BoolDecoder, tile: Tile, r: usize, c: usize, bsize: u8) {
        if r >= self.mi_rows || c >= self.mi_cols || self.error.is_some() {
            return;
        }
        let num8 = usize::from(NUM_8X8_W[usize::from(bsize)]);
        let half = num8 >> 1;
        let has_rows = r + half < self.mi_rows;
        let has_cols = c + half < self.mi_cols;
        // Partition context: are the neighbours split finer than this size?
        let bsl = MI_WIDTH_LOG2[usize::from(bsize)];
        let boffset = 3 - bsl;
        let mut above = 0u8;
        let mut left = 0u8;
        for i in 0..num8 {
            above |= self.above_partition.get(c + i).copied().unwrap_or(0);
            left |= self.left_partition[(r + i) & 7];
        }
        let above = usize::from((above >> boffset) & 1);
        let left = usize::from((left >> boffset) & 1);
        let ctx = usize::from(bsl) * 4 + left * 2 + above;
        let probs = if self.hdr.is_intra() { &KF_PARTITION_PROBS[ctx] } else { &self.fc.partition[ctx] };
        let partition = if has_rows && has_cols {
            bd.read_tree(&PARTITION_TREE, probs)
        } else if has_cols {
            if bd.read_bool(probs[1]) {
                PARTITION_SPLIT
            } else {
                PARTITION_HORZ
            }
        } else if has_rows {
            if bd.read_bool(probs[2]) {
                PARTITION_SPLIT
            } else {
                PARTITION_VERT
            }
        } else {
            PARTITION_SPLIT
        };
        self.counts.partition[ctx][usize::from(partition)] += 1;
        let sub = subsize(partition, bsize);
        if sub < BLOCK_8X8 || partition == PARTITION_NONE {
            self.decode_block(bd, tile, r, c, sub);
        } else if partition == PARTITION_HORZ {
            self.decode_block(bd, tile, r, c, sub);
            if has_rows {
                self.decode_block(bd, tile, r + half, c, sub);
            }
        } else if partition == PARTITION_VERT {
            self.decode_block(bd, tile, r, c, sub);
            if has_cols {
                self.decode_block(bd, tile, r, c + half, sub);
            }
        } else {
            self.decode_partition(bd, tile, r, c, sub);
            self.decode_partition(bd, tile, r, c + half, sub);
            self.decode_partition(bd, tile, r + half, c, sub);
            self.decode_partition(bd, tile, r + half, c + half, sub);
        }
        if bsize == BLOCK_8X8 || partition != PARTITION_SPLIT {
            let a = 15 >> B_WIDTH_LOG2[usize::from(sub)];
            let l = 15 >> B_HEIGHT_LOG2[usize::from(sub)];
            for i in 0..num8 {
                if let Some(v) = self.above_partition.get_mut(c + i) {
                    *v = a;
                }
                self.left_partition[(r + i) & 7] = l;
            }
        }
    }

    /// `decode_block()` (section 6.4).
    fn decode_block(&mut self, bd: &mut BoolDecoder, tile: Tile, r: usize, c: usize, bsize: u8) {
        let cols = self.mi_cols;
        let above = if r > 0 { Some(self.mi[(r - 1) * cols + c]) } else { None };
        let left = if c > tile.mi_col_start { Some(self.mi[r * cols + c - 1]) } else { None };
        let bw = usize::from(NUM_8X8_W[usize::from(bsize)]).min(cols - c);
        let bh = usize::from(NUM_8X8_H[usize::from(bsize)]).min(self.mi_rows - r);
        let mut info = if self.hdr.is_intra() {
            self.intra_frame_mode_info(bd, bsize, above.as_ref(), left.as_ref())
        } else {
            self.inter_frame_mode_info(bd, tile, r, c, bsize, above.as_ref(), left.as_ref())
        };
        // Segmentation map: the block's id, or (without a map update) a
        // copy of the previous map.
        if self.seg.enabled {
            for y in 0..bh {
                for x in 0..bw {
                    let i = (r + y) * cols + c + x;
                    self.segment_ids[i] = if self.seg.update_map {
                        info.segment_id
                    } else {
                        self.inputs.prev_segment_ids.get(i).copied().unwrap_or(0)
                    };
                }
            }
        }
        // Store the mode info for every 8x8 unit the block covers.
        self.store(r, c, bw, bh, &info);
        let any_coefs = self.residual(bd, r, c, bsize, &info, above.is_some(), left.is_some());
        // An inter block of 8x8 or more without coefficients counts as
        // skipped for the loop filter and the later skip contexts.
        if info.is_inter && bsize >= BLOCK_8X8 && !info.skip && !any_coefs {
            info.skip = true;
            self.store(r, c, bw, bh, &info);
        }
    }

    fn store(&mut self, r: usize, c: usize, bw: usize, bh: usize, info: &ModeInfo) {
        for y in 0..bh {
            for x in 0..bw {
                let mut m = *info;
                m.col_offset = x as u8;
                m.row_offset = y as u8;
                self.mi[(r + y) * self.mi_cols + c + x] = m;
            }
        }
    }

    /// `read_skip()`.
    fn read_skip(&mut self, bd: &mut BoolDecoder, segment_id: u8, above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> bool {
        if self.seg.feature_active(usize::from(segment_id), SEG_LVL_SKIP) {
            return true;
        }
        let ctx = usize::from(above.is_some_and(|m| m.skip)) + usize::from(left.is_some_and(|m| m.skip));
        let skip = bd.read_bool(self.fc.skip[ctx]);
        self.counts.skip[ctx][usize::from(skip)] += 1;
        skip
    }

    /// `read_tx_size(allowSelect)`.
    fn read_tx_size(
        &mut self,
        bd: &mut BoolDecoder,
        bsize: u8,
        allow_select: bool,
        above: Option<&ModeInfo>,
        left: Option<&ModeInfo>,
    ) -> u8 {
        let max_tx = MAX_TX_SIZE[usize::from(bsize)];
        if !(allow_select && self.tx_mode == TX_MODE_SELECT && bsize >= BLOCK_8X8) {
            return max_tx.min(TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(self.tx_mode)]);
        }
        let ctx_of = |m: Option<&ModeInfo>| m.map(|m| if m.skip { max_tx } else { m.tx_size });
        let (mut a, mut l) = (ctx_of(above), ctx_of(left));
        if l.is_none() {
            l = a;
        }
        if a.is_none() {
            a = l;
        }
        let (a, l) = (a.unwrap_or(max_tx), l.unwrap_or(max_tx));
        let ctx = usize::from(a + l > max_tx);
        let probs = self.fc.tx_probs(max_tx, ctx);
        let mut tx = u8::from(bd.read_bool(probs[0]));
        if tx != 0 && max_tx >= 2 {
            tx += u8::from(bd.read_bool(probs[1]));
            if tx != 1 && max_tx >= 3 {
                tx += u8::from(bd.read_bool(probs[2]));
            }
        }
        match max_tx {
            1 => self.counts.tx_8x8[ctx][usize::from(tx)] += 1,
            2 => self.counts.tx_16x16[ctx][usize::from(tx)] += 1,
            _ => self.counts.tx_32x32[ctx][usize::from(tx)] += 1,
        }
        tx
    }

    /// `intra_frame_mode_info()` (section 6.4).
    fn intra_frame_mode_info(
        &mut self,
        bd: &mut BoolDecoder,
        bsize: u8,
        above: Option<&ModeInfo>,
        left: Option<&ModeInfo>,
    ) -> ModeInfo {
        let seg = self.seg;
        // intra_segment_id()
        let segment_id = if seg.enabled && seg.update_map { bd.read_tree(&SEGMENT_TREE, &seg.tree_probs) } else { 0 };
        let skip = self.read_skip(bd, segment_id, above, left);
        let tx_size = self.read_tx_size(bd, bsize, true, above, left);
        // Luma modes, with contexts from the neighbouring 4x4 modes.
        let above_mode = |m: &[u8; 4], b: usize| -> u8 {
            if b >= 2 {
                m[b - 2]
            } else {
                above.map_or(super::tables::DC_PRED, |a| if a.is_inter { 0 } else { a.sub_modes[b + 2] })
            }
        };
        let left_mode = |m: &[u8; 4], b: usize| -> u8 {
            if b & 1 == 1 {
                m[b - 1]
            } else {
                left.map_or(super::tables::DC_PRED, |l| if l.is_inter { 0 } else { l.sub_modes[b + 1] })
            }
        };
        let read_mode = |bd: &mut BoolDecoder, m: &[u8; 4], b: usize| {
            let probs = &KF_Y_MODE_PROBS[usize::from(above_mode(m, b))][usize::from(left_mode(m, b))];
            bd.read_tree(&INTRA_MODE_TREE, probs)
        };
        let sub_modes = read_sub_modes(bd, bsize, read_mode);
        let uv_mode = bd.read_tree(&INTRA_MODE_TREE, &KF_UV_MODE_PROBS[usize::from(sub_modes[3])]);
        ModeInfo {
            sb_size: bsize,
            sub_modes,
            uv_mode,
            skip,
            tx_size,
            segment_id,
            is_inter: false,
            ref_frame: [INTRA_FRAME, NONE_FRAME],
            interp_filter: NO_FILTER,
            filter_level: self.filter_levels[usize::from(segment_id & 7)][0][0],
            ..Default::default()
        }
    }

    /// `inter_frame_mode_info()` (section 6.4).
    #[allow(clippy::too_many_arguments)]
    fn inter_frame_mode_info(
        &mut self,
        bd: &mut BoolDecoder,
        tile: Tile,
        r: usize,
        c: usize,
        bsize: u8,
        above: Option<&ModeInfo>,
        left: Option<&ModeInfo>,
    ) -> ModeInfo {
        let seg = self.seg;
        // inter_segment_id()
        let mut seg_id_predicted = false;
        let segment_id = if !seg.enabled {
            0
        } else {
            let predicted = self.predicted_segment_id(r, c, bsize);
            if !seg.update_map {
                predicted
            } else if seg.temporal_update {
                let ctx = usize::from(above.is_some_and(|m| m.seg_id_predicted))
                    + usize::from(left.is_some_and(|m| m.seg_id_predicted));
                seg_id_predicted = bd.read_bool(seg.pred_probs[ctx]);
                if seg_id_predicted {
                    predicted
                } else {
                    bd.read_tree(&SEGMENT_TREE, &seg.tree_probs)
                }
            } else {
                bd.read_tree(&SEGMENT_TREE, &seg.tree_probs)
            }
        };
        let skip = self.read_skip(bd, segment_id, above, left);
        // read_is_inter()
        let seg_ref = seg.feature_active(usize::from(segment_id), SEG_LVL_REF_FRAME);
        let is_inter = if seg_ref {
            seg.feature_data[usize::from(segment_id) & 7][SEG_LVL_REF_FRAME] != 0
        } else {
            let ctx = match (above, left) {
                (Some(a), Some(l)) => {
                    let (ai, li) = (!a.is_inter, !l.is_inter);
                    if ai && li {
                        3
                    } else {
                        usize::from(ai || li)
                    }
                }
                (Some(m), None) | (None, Some(m)) => 2 * usize::from(!m.is_inter),
                (None, None) => 0,
            };
            let v = bd.read_bool(self.fc.is_inter[ctx]);
            self.counts.is_inter[ctx][usize::from(v)] += 1;
            v
        };
        let tx_size = self.read_tx_size(bd, bsize, !skip || !is_inter, above, left);
        let mut info = ModeInfo {
            sb_size: bsize,
            skip,
            tx_size,
            segment_id,
            is_inter,
            seg_id_predicted,
            ref_frame: [INTRA_FRAME, NONE_FRAME],
            interp_filter: NO_FILTER,
            ..Default::default()
        };
        if is_inter {
            self.inter_block_mode_info(bd, tile, r, c, &mut info, above, left);
            let mode_class = usize::from(info.mode() != ZEROMV);
            info.filter_level =
                self.filter_levels[usize::from(segment_id & 7)][(info.ref_frame[0].clamp(1, 3)) as usize][mode_class];
        } else {
            // intra_block_mode_info()
            let fc = self.fc;
            let counts = &mut self.counts;
            let group = usize::from(SIZE_GROUP[usize::from(bsize)]);
            let read_mode = |bd: &mut BoolDecoder, _: &[u8; 4], _: usize| {
                let g = if bsize < BLOCK_8X8 { 0 } else { group };
                let m = bd.read_tree(&INTRA_MODE_TREE, &fc.y_mode[g]);
                counts.y_mode[g][usize::from(m)] += 1;
                m
            };
            info.sub_modes = read_sub_modes(bd, bsize, read_mode);
            let y = usize::from(info.sub_modes[3]);
            info.uv_mode = bd.read_tree(&INTRA_MODE_TREE, &fc.uv_mode[y]);
            self.counts.uv_mode[y][usize::from(info.uv_mode)] += 1;
            info.filter_level = self.filter_levels[usize::from(segment_id & 7)][0][0];
        }
        info
    }

    /// `get_segment_id()`: the smallest id of the previous map over the
    /// block.
    fn predicted_segment_id(&self, r: usize, c: usize, bsize: u8) -> u8 {
        let prev = self.inputs.prev_segment_ids;
        if prev.is_empty() {
            return 0;
        }
        let bw = usize::from(NUM_8X8_W[usize::from(bsize)]).min(self.mi_cols - c);
        let bh = usize::from(NUM_8X8_H[usize::from(bsize)]).min(self.mi_rows - r);
        let mut id = 7u8;
        for y in 0..bh {
            for x in 0..bw {
                id = id.min(prev.get((r + y) * self.mi_cols + c + x).copied().unwrap_or(0));
            }
        }
        id
    }

    fn mv_ref_context(&self, tile: Tile) -> MvRefContext<'_> {
        MvRefContext {
            mi: &self.mi,
            mi_rows: self.mi_rows,
            mi_cols: self.mi_cols,
            tile_start: tile.mi_col_start,
            tile_end: tile.mi_col_end,
            prev: self.inputs.prev_mvs,
            sign_bias: self.hdr.ref_frame_sign_bias,
        }
    }

    /// `inter_block_mode_info()` (section 6.4): reference frames, inter
    /// mode, interpolation filter and motion vectors.
    #[allow(clippy::too_many_arguments)]
    fn inter_block_mode_info(
        &mut self,
        bd: &mut BoolDecoder,
        tile: Tile,
        r: usize,
        c: usize,
        info: &mut ModeInfo,
        above: Option<&ModeInfo>,
        left: Option<&ModeInfo>,
    ) {
        let bsize = info.sb_size;
        info.ref_frame = self.read_ref_frames(bd, info.segment_id, above, left);
        let compound = info.ref_frame[1] > INTRA_FRAME;
        let refs = 1 + usize::from(compound);
        let allow_hp = self.hdr.allow_high_precision_mv;
        // Candidate lists for the whole block (find_mv_refs and
        // find_best_ref_mvs).
        let mut nearest = [Mv::ZERO; 2];
        let mut near = [Mv::ZERO; 2];
        let mode_ctx;
        {
            let mrc = self.mv_ref_context(tile);
            mode_ctx = mrc.mode_context(r, c, bsize);
            for l in 0..refs {
                let list = mrc.find_mv_refs(r, c, bsize, info.ref_frame[l], None);
                nearest[l] = list[0].lower_precision(allow_hp);
                near[l] = list[1].lower_precision(allow_hp);
            }
        }
        let seg_skip = self.seg.feature_active(usize::from(info.segment_id), SEG_LVL_SKIP);
        let mut mode = ZEROMV;
        if seg_skip {
            if bsize < BLOCK_8X8 {
                self.fail(Error::Invalid("segment skip feature on a block smaller than 8x8"));
            }
        } else if bsize >= BLOCK_8X8 {
            mode = self.read_inter_mode(bd, mode_ctx);
        }
        // read_interp_filter()
        info.interp_filter = if self.hdr.interp_filter == SWITCHABLE {
            let type_of = |m: Option<&ModeInfo>| m.map_or(NO_FILTER, |m| if m.is_inter { m.interp_filter } else { NO_FILTER });
            let (lt, at) = (type_of(left), type_of(above));
            let ctx = if lt == at {
                lt
            } else if lt == NO_FILTER {
                at
            } else if at == NO_FILTER {
                lt
            } else {
                NO_FILTER
            };
            let ctx = usize::from(ctx.min(3));
            let f = bd.read_tree(&INTERP_FILTER_TREE, &self.fc.interp_filter[ctx]);
            self.counts.interp_filter[ctx][usize::from(f)] += 1;
            f
        } else {
            self.hdr.interp_filter & 3
        };
        if bsize >= BLOCK_8X8 {
            let mut mv = [Mv::ZERO; 2];
            for l in 0..refs {
                mv[l] = match mode {
                    NEARESTMV => nearest[l],
                    NEARMV => near[l],
                    NEWMV => self.read_mv(bd, nearest[l]),
                    _ => Mv::ZERO,
                };
            }
            info.mv = [mv; 4];
            info.sub_modes = [mode; 4];
            return;
        }
        // Sub-8x8 blocks: a mode and vectors per 4x4 (or 4x8 / 8x4) part.
        let n4w = usize::from(NUM_4X4_W[usize::from(bsize)]);
        let n4h = usize::from(NUM_4X4_H[usize::from(bsize)]);
        let mut bmi = [[Mv::ZERO; 2]; 4];
        let mut modes = [ZEROMV; 4];
        for idy in (0..2).step_by(n4h) {
            for idx in (0..2).step_by(n4w) {
                let j = idy * 2 + idx;
                let b_mode = self.read_inter_mode(bd, mode_ctx);
                let mut mv = [Mv::ZERO; 2];
                for l in 0..refs {
                    mv[l] = match b_mode {
                        NEARESTMV | NEARMV => {
                            let (n0, n1) =
                                self.mv_ref_context(tile).sub8x8_mvs(r, c, bsize, info.ref_frame[l], l, j, &bmi);
                            if b_mode == NEARESTMV {
                                n0
                            } else {
                                n1
                            }
                        }
                        NEWMV => self.read_mv(bd, nearest[l]),
                        _ => Mv::ZERO,
                    };
                }
                bmi[j] = mv;
                modes[j] = b_mode;
                if n4h == 2 {
                    bmi[j + 2] = mv;
                    modes[j + 2] = b_mode;
                }
                if n4w == 2 {
                    bmi[j + 1] = mv;
                    modes[j + 1] = b_mode;
                }
            }
        }
        info.mv = bmi;
        info.sub_modes = modes;
    }

    fn read_inter_mode(&mut self, bd: &mut BoolDecoder, ctx: usize) -> u8 {
        let m = bd.read_tree(&INTER_MODE_TREE, &self.fc.inter_mode[ctx]);
        self.counts.inter_mode[ctx][usize::from(m & 3)] += 1;
        NEARESTMV + (m & 3)
    }

    /// `read_ref_frames()` with the reference contexts of section 9.3.
    fn read_ref_frames(&mut self, bd: &mut BoolDecoder, segment_id: u8, above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> [i8; 2] {
        let seg = self.seg;
        if seg.feature_active(usize::from(segment_id), SEG_LVL_REF_FRAME) {
            let f = seg.feature_data[usize::from(segment_id) & 7][SEG_LVL_REF_FRAME].clamp(1, 3) as i8;
            return [f, NONE_FRAME];
        }
        let ch = self.ch;
        let compound = if ch.reference_mode == REFERENCE_MODE_SELECT {
            let ctx = comp_mode_ctx(&ch, above, left);
            let v = bd.read_bool(self.fc.comp_mode[ctx]);
            self.counts.comp_mode[ctx][usize::from(v)] += 1;
            v
        } else {
            ch.reference_mode == COMPOUND_REFERENCE
        };
        if compound {
            let fix_idx = usize::from(self.hdr.ref_frame_sign_bias[ch.comp_fixed_ref as usize & 3]);
            let ctx = comp_ref_ctx(&ch, fix_idx, above, left);
            let bit = bd.read_bool(self.fc.comp_ref[ctx]);
            self.counts.comp_ref[ctx][usize::from(bit)] += 1;
            let mut refs = [0i8; 2];
            refs[fix_idx] = ch.comp_fixed_ref;
            refs[1 - fix_idx] = ch.comp_var_ref[usize::from(bit)];
            refs
        } else {
            let ctx0 = single_ref_p1_ctx(above, left);
            let bit0 = bd.read_bool(self.fc.single_ref[ctx0][0]);
            self.counts.single_ref[ctx0][0][usize::from(bit0)] += 1;
            if bit0 {
                let ctx1 = single_ref_p2_ctx(above, left);
                let bit1 = bd.read_bool(self.fc.single_ref[ctx1][1]);
                self.counts.single_ref[ctx1][1][usize::from(bit1)] += 1;
                [if bit1 { ALTREF_FRAME } else { GOLDEN_FRAME }, NONE_FRAME]
            } else {
                [LAST_FRAME, NONE_FRAME]
            }
        }
    }

    /// `read_mv()`: a new motion vector coded as a difference from `best`
    /// (section 6.4.19 and the `mv_*` semantics).
    fn read_mv(&mut self, bd: &mut BoolDecoder, best: Mv) -> Mv {
        let use_hp = self.hdr.allow_high_precision_mv && best.allows_hp();
        let joint = bd.read_tree(&MV_JOINT_TREE, &self.fc.mv_joint);
        self.counts.mv_joint[usize::from(joint & 3)] += 1;
        let mut diff = [0i32; 2];
        if joint == 2 || joint == 3 {
            diff[0] = self.read_mv_component(bd, 0, use_hp);
        }
        if joint == 1 || joint == 3 {
            diff[1] = self.read_mv_component(bd, 1, use_hp);
        }
        let row = i32::from(best.row) + diff[0];
        let col = i32::from(best.col) + diff[1];
        // is_mv_valid(): components must stay within (-2^14, 2^14).
        const MV_UPP: i32 = (1 << 14) - 1;
        if row <= -MV_UPP || row >= MV_UPP || col <= -MV_UPP || col >= MV_UPP {
            self.fail(Error::Invalid("motion vector out of range"));
            return Mv::ZERO;
        }
        Mv { row: row as i16, col: col as i16 }
    }

    /// `read_mv_component()`: sign, magnitude class, integer bits, quarter
    /// pel fraction and (if allowed) the eighth pel bit.
    fn read_mv_component(&mut self, bd: &mut BoolDecoder, comp: usize, use_hp: bool) -> i32 {
        let p = &self.fc.mv[comp];
        let cnt = &mut self.counts.mv[comp];
        let sign = bd.read_bool(p.sign);
        cnt.sign[usize::from(sign)] += 1;
        let class = usize::from(bd.read_tree(&MV_CLASS_TREE, &p.classes)).min(10);
        cnt.classes[class] += 1;
        let mag = if class == 0 {
            let d = usize::from(bd.read_bool(p.class0[0]));
            cnt.class0[d] += 1;
            let fr = usize::from(bd.read_tree(&MV_FP_TREE, &p.class0_fr[d]) & 3);
            cnt.class0_fr[d][fr] += 1;
            // Without high precision the bit is implied 1, and the
            // reference decoder still counts it.
            let hp = if use_hp { usize::from(bd.read_bool(p.class0_hp)) } else { 1 };
            cnt.class0_hp[hp] += 1;
            ((d << 3) | (fr << 1) | hp) + 1
        } else {
            let mut d = 0usize;
            for i in 0..class {
                let bit = usize::from(bd.read_bool(p.bits[i]));
                cnt.bits[i][bit] += 1;
                d |= bit << i;
            }
            let fr = usize::from(bd.read_tree(&MV_FP_TREE, &p.fr) & 3);
            cnt.fr[fr] += 1;
            let hp = if use_hp { usize::from(bd.read_bool(p.hp)) } else { 1 };
            cnt.hp[hp] += 1;
            (2 << (class + 2)) + ((d << 3) | (fr << 1) | hp) + 1
        };
        if sign {
            -(mag as i32)
        } else {
            mag as i32
        }
    }

    /// Inter prediction of a whole block into the frame (section 8.5.2):
    /// per plane, from one reference or the rounded average of two.
    fn predict_inter(&mut self, r: usize, c: usize, info: &ModeInfo) {
        let bsize = info.sb_size;
        let bs8 = usize::from(bsize.max(BLOCK_8X8));
        let refs = 1 + usize::from(info.has_second_ref());
        for l in 0..refs {
            let slot_idx = (info.ref_frame[l] - 1).clamp(0, 2) as usize;
            let Some(slot) = self.inputs.refs[slot_idx] else {
                self.fail(Error::MissingReference);
                return;
            };
            let Some(scale) = slot.scale else {
                self.fail(Error::Invalid("reference frame has an unusable size"));
                return;
            };
            for plane in 0..3 {
                let ss = u32::from(plane > 0);
                let plane_w = (usize::from(NUM_4X4_W[bs8]) * 4) >> ss;
                let plane_h = (usize::from(NUM_4X4_H[bs8]) * 4) >> ss;
                let refp = RefPlane {
                    data: &slot.buffer.planes[plane],
                    stride: slot.buffer.strides[plane],
                    width: ((slot.width + ss) >> ss) as usize,
                    height: ((slot.height + ss) >> ss) as usize,
                };
                let pos = BlockPos {
                    mi_row: r,
                    mi_col: c,
                    mi_w: usize::from(NUM_8X8_W[bs8]),
                    mi_h: usize::from(NUM_8X8_H[bs8]),
                    mi_rows: self.mi_rows,
                    mi_cols: self.mi_cols,
                    ss_x: ss,
                    ss_y: ss,
                    plane_w,
                    plane_h,
                };
                let stride = self.frame.strides[plane];
                let base = ((r * 8) >> ss) * stride + ((c * 8) >> ss);
                if bsize < BLOCK_8X8 {
                    // One vector per 4x4 luma block; chroma (4x4 for the
                    // whole 8x8) uses the average of the four.
                    let n4w = plane_w / 4;
                    let n4h = plane_h / 4;
                    for y in 0..n4h {
                        for x in 0..n4w {
                            let mv = if plane == 0 { info.mv[y * n4w + x][l] } else { average_mv(&info.mv, l) };
                            inter::predict(&refp, &scale, &pos, 4 * x, 4 * y, 4, 4, mv, info.interp_filter, &mut self.pred);
                            let dst = &mut self.frame.planes[plane][base + 4 * y * stride + 4 * x..];
                            write_pred(dst, stride, &self.pred, 4, 4, l > 0);
                        }
                    }
                } else {
                    let mv = info.mv[3][l];
                    inter::predict(&refp, &scale, &pos, 0, 0, plane_w, plane_h, mv, info.interp_filter, &mut self.pred);
                    let dst = &mut self.frame.planes[plane][base..];
                    write_pred(dst, stride, &self.pred, plane_w, plane_h, l > 0);
                }
            }
        }
    }

    /// `residual()` (section 6.4) fused with prediction and
    /// reconstruction. Returns whether any transform block had
    /// coefficients.
    #[allow(clippy::too_many_arguments)]
    fn residual(
        &mut self,
        bd: &mut BoolDecoder,
        r: usize,
        c: usize,
        bsize: u8,
        info: &ModeInfo,
        avail_u: bool,
        avail_l: bool,
    ) -> bool {
        if info.is_inter {
            self.predict_inter(r, c, info);
        }
        let bs8 = usize::from(bsize.max(BLOCK_8X8));
        let reference = usize::from(info.is_inter);
        let mut any = false;
        for plane in 0..3 {
            let ss = usize::from(plane > 0);
            let tx = if plane == 0 { info.tx_size } else { info.uv_tx_size() };
            let step = 1usize << tx;
            let n4w = usize::from(NUM_4X4_W[bs8]) >> ss;
            let n4h = usize::from(NUM_4X4_H[bs8]) >> ss;
            let base_x4 = (c * 2) >> ss;
            let base_y4 = (r * 2) >> ss;
            let max_x4 = (self.mi_cols * 2) >> ss;
            let max_y4 = (self.mi_rows * 2) >> ss;
            let max_x = ((self.mi_cols * 8) >> ss) - 1;
            let max_y = ((self.mi_rows * 8) >> ss) - 1;
            let dq = self.dequant[usize::from(info.segment_id & 7)][ss];
            let stride = self.frame.strides[plane];
            for y in (0..n4h).step_by(step) {
                for x in (0..n4w).step_by(step) {
                    let x4 = base_x4 + x;
                    let y4 = base_y4 + y;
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
                    if !info.is_inter {
                        let edges = Edges {
                            x: x4 * 4,
                            y: y4 * 4,
                            have_above: y > 0 || avail_u,
                            have_left: x > 0 || avail_l,
                            have_right: x + step < n4w,
                            max_x,
                            max_y,
                        };
                        intra::predict(&mut self.frame.planes[plane], stride, &edges, tx, mode.min(9));
                    }
                    let mut nonzero = false;
                    if !info.skip {
                        let tx_type = if info.is_inter || plane > 0 || self.lossless || tx == 3 {
                            DCT_DCT
                        } else {
                            MODE_TO_TX_TYPE[usize::from(mode.min(9))]
                        };
                        let eob = self.read_coefs(bd, plane, reference, x4, y4, tx, tx_type, dq);
                        if eob > 0 {
                            let n = 4usize << tx;
                            let offset = y4 * 4 * stride + x4 * 4;
                            transform::reconstruct(
                                &self.coefs[..n * n],
                                tx,
                                tx_type,
                                self.lossless,
                                &mut self.frame.planes[plane][offset..],
                                stride,
                            );
                            self.coefs[..n * n].fill(0);
                            nonzero = true;
                            any = true;
                        }
                    }
                    let nz = u8::from(nonzero);
                    for i in 0..step {
                        if x4 + i < max_x4 {
                            self.above_nonzero[plane][x4 + i] = nz;
                        }
                        if y4 + i < max_y4 {
                            self.left_nonzero[plane][(y4 + i) & 15] = nz;
                        }
                    }
                }
            }
        }
        any
    }

    /// Reads the tokens of one transform block (`tokens()` in section 6.4 and the
    /// coefficient contexts of 9.3), storing dequantized coefficients in
    /// raster order in `self.coefs`. Returns the end of block position.
    #[allow(clippy::too_many_arguments)]
    fn read_coefs(
        &mut self,
        bd: &mut BoolDecoder,
        plane: usize,
        reference: usize,
        x4: usize,
        y4: usize,
        tx: u8,
        tx_type: u8,
        dq: [i32; 2],
    ) -> usize {
        let txi = usize::from(tx);
        let ptype = usize::from(plane > 0);
        let probs = &self.fc.coef[txi][ptype][reference];
        let counts_coef = &mut self.counts.coef[txi][ptype][reference];
        let counts_eob = &mut self.counts.eob_branch[txi][ptype][reference];
        let kind = match tx_type {
            ADST_DCT => 1,
            DCT_ADST => 2,
            _ => 0,
        };
        let order = &scan_orders()[txi][kind];
        let max_eob = 16usize << (2 * txi);
        let n = 1usize << tx;
        let mut above = 0u8;
        let mut left = 0u8;
        for i in 0..n {
            above |= self.above_nonzero[plane].get(x4 + i).copied().unwrap_or(0);
            left |= self.left_nonzero[plane][(y4 + i) & 15];
        }
        let mut ctx = usize::from(above) + usize::from(left);
        let band_of = |c: usize| -> usize {
            if tx == 0 {
                usize::from(COEFBAND_4X4[c])
            } else if c < 21 {
                usize::from(COEFBAND_8X8PLUS[c])
            } else {
                5
            }
        };
        let dq_shift = u32::from(tx == 3);
        let cache = &mut self.token_cache;
        let coefs = &mut self.coefs;
        let mut c = 0usize;
        'tokens: while c < max_eob {
            let mut band = band_of(c);
            let mut p = &probs[band][ctx];
            counts_eob[band][ctx] += 1;
            if !bd.read_bool(p[0]) {
                counts_coef[band][ctx][3] += 1;
                break;
            }
            // Runs of ZERO_TOKEN carry no end-of-block check.
            while !bd.read_bool(p[1]) {
                counts_coef[band][ctx][0] += 1;
                cache[usize::from(order.scan[c])] = 0;
                c += 1;
                if c >= max_eob {
                    break 'tokens;
                }
                let nb = order.neighbors[c];
                ctx = (1 + usize::from(cache[usize::from(nb[0])]) + usize::from(cache[usize::from(nb[1])])) >> 1;
                band = band_of(c);
                p = &probs[band][ctx];
            }
            let (token, value) = if !bd.read_bool(p[2]) {
                counts_coef[band][ctx][1] += 1;
                (1u8, 1i32)
            } else {
                counts_coef[band][ctx][2] += 1;
                let pareto = &PARETO8_FULL[usize::from(p[2].max(1)) - 1];
                let token = bd.read_tree(&COEF_CON_TREE, pareto);
                let extra = |bd: &mut BoolDecoder, probs: &[u8]| -> i32 {
                    probs.iter().fold(0, |v, &p| (v << 1) | i32::from(bd.read_bool(p)))
                };
                let value = match token {
                    2..=4 => i32::from(token),
                    5 => 5 + extra(bd, &CAT1_PROB),
                    6 => 7 + extra(bd, &CAT2_PROB),
                    7 => 11 + extra(bd, &CAT3_PROB),
                    8 => 19 + extra(bd, &CAT4_PROB),
                    9 => 35 + extra(bd, &CAT5_PROB),
                    _ => 67 + extra(bd, &CAT6_PROB),
                };
                (token, value)
            };
            let q = if c == 0 { dq[0] } else { dq[1] };
            let v = (value * q) >> dq_shift;
            let pos = usize::from(order.scan[c]);
            coefs[pos] = if bd.read_bool(128) { -v } else { v };
            cache[pos] = ENERGY_CLASS[usize::from(token)];
            c += 1;
            if c < max_eob {
                let nb = order.neighbors[c];
                ctx = (1 + usize::from(cache[usize::from(nb[0])]) + usize::from(cache[usize::from(nb[1])])) >> 1;
            }
        }
        c
    }
}

/// Reads the luma modes of a block: four for 4x4, two for 4x8 and 8x4
/// (copied to the quarters they cover), one otherwise. `read_mode` gets
/// the modes read so far and the quarter index.
fn read_sub_modes(bd: &mut BoolDecoder, bsize: u8, mut read_mode: impl FnMut(&mut BoolDecoder, &[u8; 4], usize) -> u8) -> [u8; 4] {
    let mut sub_modes = [0u8; 4];
    match bsize {
        BLOCK_4X4 => {
            for b in 0..4 {
                sub_modes[b] = read_mode(bd, &sub_modes, b);
            }
        }
        1 => {
            // BLOCK_4X8: two columns.
            let m0 = read_mode(bd, &sub_modes, 0);
            sub_modes[0] = m0;
            sub_modes[2] = m0;
            let m1 = read_mode(bd, &sub_modes, 1);
            sub_modes[1] = m1;
            sub_modes[3] = m1;
        }
        2 => {
            // BLOCK_8X4: two rows.
            let m0 = read_mode(bd, &sub_modes, 0);
            sub_modes[0] = m0;
            sub_modes[1] = m0;
            let m2 = read_mode(bd, &sub_modes, 2);
            sub_modes[2] = m2;
            sub_modes[3] = m2;
        }
        _ => {
            let m = read_mode(bd, &sub_modes, 0);
            sub_modes = [m; 4];
        }
    }
    sub_modes
}

/// The chroma vector of a sub-8x8 block in 4:2:0: the average of the four
/// luma vectors, rounded away from zero (`round_mv_comp_q4`).
fn average_mv(mvs: &[[Mv; 2]; 4], l: usize) -> Mv {
    let avg = |f: fn(&Mv) -> i16| -> i16 {
        let sum: i32 = mvs.iter().map(|m| i32::from(f(&m[l]))).sum();
        ((if sum < 0 { sum - 2 } else { sum + 2 }) / 4) as i16
    };
    Mv { row: avg(|m| m.row), col: avg(|m| m.col) }
}

/// Copies a predicted block into the frame, or for the second reference
/// of a compound block averages it with what is there (`Round2(a + b, 1)`).
fn write_pred(dst: &mut [u8], stride: usize, pred: &[u8], w: usize, h: usize, average: bool) {
    for y in 0..h {
        let row = &mut dst[y * stride..y * stride + w];
        let src = &pred[y * w..y * w + w];
        if average {
            for (d, &s) in row.iter_mut().zip(src) {
                *d = ((u16::from(*d) + u16::from(s) + 1) >> 1) as u8;
            }
        } else {
            row.copy_from_slice(src);
        }
    }
}

/// Loop filter levels of one segment (section 8.8.1): the frame level,
/// changed by the segment feature, plus the reference and mode deltas.
/// Indexed `[ref_frame][mode class]`, mode class 0 for ZEROMV (and intra
/// blocks), 1 for the other inter modes.
fn segment_filter_levels(lf: &LoopFilterParams, seg: &SegmentationParams, segment: usize) -> [[u8; 2]; 4] {
    let mut level = i32::from(lf.level);
    if seg.feature_active(segment, SEG_LVL_ALT_L) {
        let data = i32::from(seg.feature_data[segment][SEG_LVL_ALT_L]);
        level = if seg.abs_or_delta_update { data } else { level + data };
        level = level.clamp(0, 63);
    }
    if !lf.delta_enabled {
        return [[level as u8; 2]; 4];
    }
    let scale = 1 << (level >> 5);
    let mut out = [[0u8; 2]; 4];
    let intra = level + i32::from(lf.ref_deltas[0]) * scale;
    out[0] = [intra.clamp(0, 63) as u8; 2];
    for (reference, levels) in out.iter_mut().enumerate().skip(1) {
        for (mode, l) in levels.iter_mut().enumerate() {
            let v = level + i32::from(lf.ref_deltas[reference]) * scale + i32::from(lf.mode_deltas[mode]) * scale;
            *l = v.clamp(0, 63) as u8;
        }
    }
    out
}

// Reference frame contexts (section 9.3, the contexts of comp_mode,
// comp_ref, single_ref_p1 and single_ref_p2). `None` is an unavailable
// neighbour.

fn comp_mode_ctx(ch: &CompressedHeader, above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> usize {
    let fixed = ch.comp_fixed_ref;
    match (above, left) {
        (Some(a), Some(l)) => {
            if !a.has_second_ref() && !l.has_second_ref() {
                usize::from((a.ref_frame[0] == fixed) ^ (l.ref_frame[0] == fixed))
            } else if !a.has_second_ref() {
                2 + usize::from(a.ref_frame[0] == fixed || !a.is_inter)
            } else if !l.has_second_ref() {
                2 + usize::from(l.ref_frame[0] == fixed || !l.is_inter)
            } else {
                4
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.has_second_ref() {
                usize::from(e.ref_frame[0] == fixed)
            } else {
                3
            }
        }
        (None, None) => 1,
    }
}

fn comp_ref_ctx(ch: &CompressedHeader, fix_idx: usize, above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> usize {
    let var_idx = 1 - fix_idx;
    let var0 = ch.comp_var_ref[0];
    let var1 = ch.comp_var_ref[1];
    let fixed = ch.comp_fixed_ref;
    match (above, left) {
        (Some(a), Some(l)) => {
            let (ai, li) = (!a.is_inter, !l.is_inter);
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    1 + 2 * usize::from(e.ref_frame[0] != var1)
                } else {
                    1 + 2 * usize::from(e.ref_frame[var_idx] != var1)
                }
            } else {
                let l_sg = !l.has_second_ref();
                let a_sg = !a.has_second_ref();
                let vrfa = if a_sg { a.ref_frame[0] } else { a.ref_frame[var_idx] };
                let vrfl = if l_sg { l.ref_frame[0] } else { l.ref_frame[var_idx] };
                if vrfa == vrfl && var1 == vrfa {
                    0
                } else if l_sg && a_sg {
                    if (vrfa == fixed && vrfl == var0) || (vrfl == fixed && vrfa == var0) {
                        4
                    } else if vrfa == vrfl {
                        3
                    } else {
                        1
                    }
                } else if l_sg || a_sg {
                    let vrfc = if l_sg { vrfa } else { vrfl };
                    let rfs = if a_sg { vrfa } else { vrfl };
                    if vrfc == var1 && rfs != var1 {
                        1
                    } else if rfs == var1 && vrfc != var1 {
                        2
                    } else {
                        4
                    }
                } else if vrfa == vrfl {
                    4
                } else {
                    2
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter {
                2
            } else if e.has_second_ref() {
                4 * usize::from(e.ref_frame[var_idx] != var1)
            } else {
                3 * usize::from(e.ref_frame[0] != var1)
            }
        }
        (None, None) => 2,
    }
}

fn single_ref_p1_ctx(above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> usize {
    let last = LAST_FRAME;
    match (above, left) {
        (Some(a), Some(l)) => {
            let (ai, li) = (!a.is_inter, !l.is_inter);
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    4 * usize::from(e.ref_frame[0] == last)
                } else {
                    1 + usize::from(e.ref_frame[0] == last || e.ref_frame[1] == last)
                }
            } else {
                let (a2, l2) = (a.has_second_ref(), l.has_second_ref());
                let (a0, a1, l0, l1) = (a.ref_frame[0], a.ref_frame[1], l.ref_frame[0], l.ref_frame[1]);
                if a2 && l2 {
                    1 + usize::from(a0 == last || a1 == last || l0 == last || l1 == last)
                } else if a2 || l2 {
                    let rfs = if !a2 { a0 } else { l0 };
                    let (crf1, crf2) = if a2 { (a0, a1) } else { (l0, l1) };
                    if rfs == last {
                        3 + usize::from(crf1 == last || crf2 == last)
                    } else {
                        usize::from(crf1 == last || crf2 == last)
                    }
                } else {
                    2 * usize::from(a0 == last) + 2 * usize::from(l0 == last)
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter {
                2
            } else if !e.has_second_ref() {
                4 * usize::from(e.ref_frame[0] == last)
            } else {
                1 + usize::from(e.ref_frame[0] == last || e.ref_frame[1] == last)
            }
        }
        (None, None) => 2,
    }
}

fn single_ref_p2_ctx(above: Option<&ModeInfo>, left: Option<&ModeInfo>) -> usize {
    let (last, golden, altref) = (LAST_FRAME, GOLDEN_FRAME, ALTREF_FRAME);
    match (above, left) {
        (Some(a), Some(l)) => {
            let (ai, li) = (!a.is_inter, !l.is_inter);
            if ai && li {
                2
            } else if ai || li {
                let e = if ai { l } else { a };
                if !e.has_second_ref() {
                    if e.ref_frame[0] == last {
                        3
                    } else {
                        4 * usize::from(e.ref_frame[0] == golden)
                    }
                } else {
                    1 + 2 * usize::from(e.ref_frame[0] == golden || e.ref_frame[1] == golden)
                }
            } else {
                let (a2, l2) = (a.has_second_ref(), l.has_second_ref());
                let (a0, a1, l0, l1) = (a.ref_frame[0], a.ref_frame[1], l.ref_frame[0], l.ref_frame[1]);
                if a2 && l2 {
                    if a0 == l0 && a1 == l1 {
                        3 * usize::from(a0 == golden || a1 == golden || l0 == golden || l1 == golden)
                    } else {
                        2
                    }
                } else if a2 || l2 {
                    let rfs = if !a2 { a0 } else { l0 };
                    let (crf1, crf2) = if a2 { (a0, a1) } else { (l0, l1) };
                    if rfs == golden {
                        3 + usize::from(crf1 == golden || crf2 == golden)
                    } else if rfs == altref {
                        usize::from(crf1 == golden || crf2 == golden)
                    } else {
                        1 + 2 * usize::from(crf1 == golden || crf2 == golden)
                    }
                } else if a0 == last && l0 == last {
                    3
                } else if a0 == last || l0 == last {
                    let edge0 = if a0 == last { l0 } else { a0 };
                    4 * usize::from(edge0 == golden)
                } else {
                    2 * usize::from(a0 == golden) + 2 * usize::from(l0 == golden)
                }
            }
        }
        (Some(e), None) | (None, Some(e)) => {
            if !e.is_inter || (e.ref_frame[0] == last && !e.has_second_ref()) {
                2
            } else if !e.has_second_ref() {
                4 * usize::from(e.ref_frame[0] == golden)
            } else {
                3 * usize::from(e.ref_frame[0] == golden || e.ref_frame[1] == golden)
            }
        }
        (None, None) => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsizes_follow_the_lookup_table() {
        assert_eq!(subsize(PARTITION_SPLIT, BLOCK_64X64), 9);
        assert_eq!(subsize(PARTITION_HORZ, BLOCK_64X64), 11);
        assert_eq!(subsize(PARTITION_VERT, BLOCK_64X64), 10);
        assert_eq!(subsize(PARTITION_HORZ, 6), 5);
        assert_eq!(subsize(PARTITION_VERT, 6), 4);
        assert_eq!(subsize(PARTITION_HORZ, BLOCK_8X8), 2);
        assert_eq!(subsize(PARTITION_VERT, BLOCK_8X8), 1);
        assert_eq!(subsize(PARTITION_SPLIT, BLOCK_8X8), BLOCK_4X4);
    }

    #[test]
    fn uv_transform_size_fits_the_chroma_block() {
        assert_eq!(uv_tx_size(BLOCK_8X8, 1), 0);
        assert_eq!(uv_tx_size(6, 2), 1); // 16x16 -> 8x8 chroma
        assert_eq!(uv_tx_size(BLOCK_64X64, 3), 3);
        assert_eq!(uv_tx_size(10, 3), 2); // 32x64 -> 16x32 chroma: 16x16 at most
    }

    #[test]
    fn scan_neighbours_use_only_earlier_positions() {
        for sizes in scan_orders() {
            for order in sizes {
                let mut seen = vec![false; order.scan.len()];
                seen[usize::from(order.scan[0])] = true;
                for c in 1..order.scan.len() {
                    for nb in order.neighbors[c] {
                        assert!(seen[usize::from(nb)], "neighbour decoded later");
                    }
                    seen[usize::from(order.scan[c])] = true;
                }
            }
        }
        // Spot check against the 4x4 column scan: position 5 (row 1,
        // column 1) is decoded fifth and uses the coefficient above it.
        let col = &scan_orders()[0][2];
        assert_eq!(col.scan[5], 5);
        assert_eq!(col.neighbors[5], [1, 1]);
    }

    #[test]
    fn coefficient_bands_start_where_the_specification_says() {
        // Band k starts at scan position 0, 1, 3, 6, 10 and then 13 for 4x4
        // transforms or 21 for larger ones.
        let starts = |bands: &[u8]| (1..bands.len()).filter(|&i| bands[i] != bands[i - 1]).collect::<Vec<_>>();
        assert_eq!(starts(&COEFBAND_4X4), [1, 3, 6, 10, 13]);
        let mut large = COEFBAND_8X8PLUS.to_vec();
        large.push(5);
        assert_eq!(starts(&large), [1, 3, 6, 10, 21]);
    }

    #[test]
    fn tile_offsets_are_superblock_aligned() {
        assert_eq!(tile_offset(0, 100, 2), 0);
        assert_eq!(tile_offset(1, 100, 2), 24); // 13 superblocks * 1/4 = 3
        assert_eq!(tile_offset(4, 100, 2), 100);
    }

    #[test]
    fn chroma_vector_of_sub8x8_blocks_rounds_away_from_zero() {
        let m = |row, col| [Mv { row, col }, Mv::ZERO];
        let mvs = [m(1, -1), m(2, -2), m(2, -2), m(1, -1)];
        // Sums 6 and -6: (6 + 2) / 4 = 2, (-6 - 2) / 4 = -2.
        assert_eq!(average_mv(&mvs, 0), Mv { row: 2, col: -2 });
        let mvs = [m(1, -1), m(0, 0), m(0, 0), m(0, 0)];
        assert_eq!(average_mv(&mvs, 0), Mv { row: 0, col: 0 });
    }

    #[test]
    fn filter_levels_apply_reference_and_mode_deltas() {
        let lf = LoopFilterParams { level: 40, ..Default::default() };
        let seg = SegmentationParams::default();
        // Default deltas: intra +1, LAST 0, GOLDEN/ALTREF -1, modes 0;
        // level 40 doubles them.
        let l = segment_filter_levels(&lf, &seg, 0);
        assert_eq!(l[0][0], 42);
        assert_eq!(l[1], [40, 40]);
        assert_eq!(l[3], [38, 38]);
        let lf = LoopFilterParams { level: 10, mode_deltas: [0, 3], ..Default::default() };
        assert_eq!(segment_filter_levels(&lf, &seg, 0)[1], [10, 13]);
    }

    fn single(f: i8) -> ModeInfo {
        ModeInfo { is_inter: true, ref_frame: [f, NONE_FRAME], ..Default::default() }
    }

    #[test]
    fn single_reference_contexts() {
        let intra = ModeInfo { ref_frame: [INTRA_FRAME, NONE_FRAME], ..Default::default() };
        let last = single(LAST_FRAME);
        let golden = single(GOLDEN_FRAME);
        assert_eq!(single_ref_p1_ctx(None, None), 2);
        assert_eq!(single_ref_p1_ctx(Some(&last), Some(&last)), 4);
        assert_eq!(single_ref_p1_ctx(Some(&intra), Some(&last)), 4);
        assert_eq!(single_ref_p1_ctx(Some(&golden), None), 0);
        assert_eq!(single_ref_p2_ctx(Some(&last), Some(&golden)), 4);
        assert_eq!(single_ref_p2_ctx(Some(&last), None), 2);
        assert_eq!(single_ref_p2_ctx(Some(&golden), Some(&golden)), 4);
    }
}
