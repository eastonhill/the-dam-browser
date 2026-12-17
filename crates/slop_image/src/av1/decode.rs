//! Frame header (5.9), tile groups and everything inside a tile (5.11):
//! partitions, mode info, palette, transform sizes and types, and the
//! coefficients; then the frame is handed to the post filters.

use super::bits::{BitReader, SymbolDecoder};
use super::cdf::Cdfs;
use super::tables::*;
use super::{INTRA_ONLY_FRAME, KEY_FRAME, Sequence};
use crate::ImageError;
use crate::yuv::Planes;

// Block sizes (the order of the spec's BLOCK_* names).
pub(crate) const BLOCK_4X4: u8 = 0;
pub(crate) const BLOCK_8X8: u8 = 3;
pub(crate) const BLOCK_64X64: u8 = 12;
pub(crate) const BLOCK_128X128: u8 = 15;
pub(crate) const BLOCK_INVALID: u8 = 22;

// Transform sizes.
pub(crate) const TX_4X4: u8 = 0;
pub(crate) const TX_32X32: u8 = 3;
pub(crate) const TX_64X64: u8 = 4;
pub(crate) const TX_16X32: u8 = 9;
pub(crate) const TX_32X16: u8 = 10;
pub(crate) const TX_16X64: u8 = 17;
pub(crate) const TX_64X16: u8 = 18;

// Transform types.
pub(crate) const DCT_DCT: u8 = 0;
pub(crate) const IDTX: u8 = 9;
pub(crate) const V_DCT: u8 = 10;
pub(crate) const H_DCT: u8 = 11;
pub(crate) const V_ADST: u8 = 12;
pub(crate) const H_ADST: u8 = 13;
pub(crate) const V_FLIPADST: u8 = 14;
pub(crate) const H_FLIPADST: u8 = 15;

// Intra modes.
pub(crate) const DC_PRED: u8 = 0;
pub(crate) const V_PRED: u8 = 1;
pub(crate) const D67_PRED: u8 = 8;
pub(crate) const SMOOTH_PRED: u8 = 9;
pub(crate) const SMOOTH_V_PRED: u8 = 10;
pub(crate) const SMOOTH_H_PRED: u8 = 11;
#[allow(dead_code)]
pub(crate) const PAETH_PRED: u8 = 12;
pub(crate) const UV_CFL_PRED: u8 = 13;

pub(crate) const RESTORE_NONE: u8 = 0;
pub(crate) const RESTORE_WIENER: u8 = 1;
pub(crate) const RESTORE_SGRPROJ: u8 = 2;
#[allow(dead_code)]
pub(crate) const RESTORE_SWITCHABLE: u8 = 3;

const TX_MODE_LARGEST: u8 = 1;
const TX_MODE_SELECT: u8 = 2;

const SEG_LVL_ALT_Q: usize = 0;
const SEG_LVL_REF_FRAME: usize = 5;
const SEG_LVL_SKIP: usize = 6;

pub(crate) fn block_width(b: u8) -> usize {
    4 * NUM_4X4_BLOCKS_WIDE[b as usize] as usize
}
pub(crate) fn block_height(b: u8) -> usize {
    4 * NUM_4X4_BLOCKS_HIGH[b as usize] as usize
}

/// Film grain parameters (5.9.30).
#[derive(Clone, Debug, Default)]
pub(crate) struct FilmGrain {
    pub apply: bool,
    pub seed: u32,
    pub y_points: Vec<(u8, u8)>,
    pub chroma_scaling_from_luma: bool,
    pub cb_points: Vec<(u8, u8)>,
    pub cr_points: Vec<(u8, u8)>,
    pub scaling_shift: u32,
    pub ar_coeff_lag: u32,
    pub ar_coeffs_y: [i32; 24],
    pub ar_coeffs_cb: [i32; 25],
    pub ar_coeffs_cr: [i32; 25],
    pub ar_coeff_shift: u32,
    pub grain_scale_shift: u32,
    pub cb_mult: i32,
    pub cb_luma_mult: i32,
    pub cb_offset: i32,
    pub cr_mult: i32,
    pub cr_luma_mult: i32,
    pub cr_offset: i32,
    pub overlap: bool,
    pub clip_to_restricted_range: bool,
}

/// The uncompressed frame header (5.9.2) of an intra frame.
#[derive(Clone, Debug, Default)]
pub(crate) struct FrameHeader {
    pub frame_type: u32,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub frame_width: u32,
    pub frame_height: u32,
    pub upscaled_width: u32,
    pub use_superres: bool,
    pub superres_denom: u32,
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub allow_intrabc: bool,
    pub disable_frame_end_update_cdf: bool,
    // tile_info( )
    pub mi_col_starts: Vec<usize>,
    pub mi_row_starts: Vec<usize>,
    pub tile_cols_log2: u32,
    pub tile_rows_log2: u32,
    pub tile_size_bytes: u32,
    // quantization_params( )
    pub base_q_idx: i32,
    pub delta_q_y_dc: i32,
    pub delta_q_u_dc: i32,
    pub delta_q_u_ac: i32,
    pub delta_q_v_dc: i32,
    pub delta_q_v_ac: i32,
    pub using_qmatrix: bool,
    pub seg_qm_level: [[u8; 8]; 3],
    // segmentation_params( )
    pub segmentation_enabled: bool,
    pub feature_enabled: [[bool; 8]; 8],
    pub feature_data: [[i32; 8]; 8],
    pub seg_id_pre_skip: bool,
    pub last_active_seg_id: u8,
    pub delta_q_present: bool,
    pub delta_q_res: u32,
    pub delta_lf_present: bool,
    pub delta_lf_res: u32,
    pub delta_lf_multi: bool,
    pub coded_lossless: bool,
    pub all_lossless: bool,
    pub lossless_array: [bool; 8],
    // loop_filter_params( )
    pub loop_filter_level: [u8; 4],
    pub loop_filter_sharpness: u8,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_ref_deltas: [i8; 8],
    pub loop_filter_mode_deltas: [i8; 2],
    // cdef_params( )
    pub cdef_damping: u32,
    pub cdef_bits: u32,
    pub cdef_y_pri: [u8; 8],
    pub cdef_y_sec: [u8; 8],
    pub cdef_uv_pri: [u8; 8],
    pub cdef_uv_sec: [u8; 8],
    // lr_params( )
    pub frame_restoration_type: [u8; 3],
    pub loop_restoration_size: [usize; 3],
    pub uses_lr: bool,
    pub tx_mode: u8,
    pub reduced_tx_set: bool,
    pub film_grain: FilmGrain,
}

fn tile_log2(blk_size: usize, target: usize) -> u32 {
    let mut k = 0;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

impl FrameHeader {
    pub fn parse(r: &mut BitReader, seq: &Sequence, extension: Option<(u32, u32)>) -> Result<FrameHeader, ImageError> {
        let mut h = FrameHeader::default();
        let id_len = seq.additional_frame_id_length + seq.delta_frame_id_length + 1;
        let show_frame;
        let error_resilient_mode;
        if seq.reduced_still_picture_header {
            h.frame_type = KEY_FRAME;
            show_frame = true;
            error_resilient_mode = true;
        } else {
            if r.flag() {
                // show_existing_frame: nothing has been decoded to show.
                return Err(ImageError::Unsupported("AV1 show_existing_frame without a reference"));
            }
            h.frame_type = r.f(2);
            if h.frame_type != KEY_FRAME && h.frame_type != INTRA_ONLY_FRAME {
                return Err(ImageError::Unsupported("AV1 inter frame"));
            }
            show_frame = r.flag();
            if show_frame && seq.decoder_model_info_present && !seq.equal_picture_interval {
                r.f(seq.frame_presentation_time_length);
            }
            if !show_frame {
                r.f(1); // showable_frame
            }
            #[cfg(test)]
            super::trace::push(|| format!("E {}", r.position()));
            error_resilient_mode = if h.frame_type == KEY_FRAME && show_frame { true } else { r.flag() };
        }
        h.disable_cdf_update = r.flag();
        h.allow_screen_content_tools =
            if seq.force_screen_content_tools == super::SELECT { r.flag() } else { seq.force_screen_content_tools != 0 };
        if h.allow_screen_content_tools && seq.force_integer_mv == super::SELECT {
            r.f(1); // force_integer_mv: 1 for intra frames anyway
        }
        if seq.frame_id_numbers_present {
            r.f(id_len); // current_frame_id
        }
        let frame_size_override = if seq.reduced_still_picture_header { false } else { r.flag() };
        r.f(seq.order_hint_bits); // order_hint
        // primary_ref_frame is PRIMARY_REF_NONE for intra frames.
        if seq.decoder_model_info_present && r.flag() {
            for &(idc, model) in &seq.operating_points {
                if model {
                    let (temporal, spatial) = extension.unwrap_or((0, 0));
                    let in_temporal = (idc >> temporal) & 1 != 0;
                    let in_spatial = (idc >> (spatial + 8)) & 1 != 0;
                    if idc == 0 || (in_temporal && in_spatial) {
                        r.f(seq.buffer_removal_time_length);
                    }
                }
            }
        }
        #[cfg(test)]
        super::trace::push(|| format!("R {}", r.position()));
        if !(h.frame_type == KEY_FRAME && show_frame) {
            let refresh_frame_flags = r.f(8);
            if refresh_frame_flags != 0xff && error_resilient_mode && seq.enable_order_hint {
                for _ in 0..8 {
                    r.f(seq.order_hint_bits);
                }
            }
        }
        // frame_size( )
        if frame_size_override {
            h.frame_width = r.f(seq.frame_width_bits) + 1;
            h.frame_height = r.f(seq.frame_height_bits) + 1;
        } else {
            h.frame_width = seq.max_frame_width;
            h.frame_height = seq.max_frame_height;
        }
        // superres_params( )
        h.use_superres = seq.enable_superres && r.flag();
        h.superres_denom = if h.use_superres { r.f(3) + 9 } else { 8 };
        h.upscaled_width = h.frame_width;
        h.frame_width = (h.upscaled_width * 8 + h.superres_denom / 2) / h.superres_denom;
        h.mi_cols = 2 * ((h.frame_width as usize + 7) >> 3);
        h.mi_rows = 2 * ((h.frame_height as usize + 7) >> 3);
        // render_size( ): the render size is not used for still images.
        if r.flag() {
            r.f(16);
            r.f(16);
        }
        if h.allow_screen_content_tools && h.upscaled_width == h.frame_width {
            h.allow_intrabc = r.flag();
        }
        h.disable_frame_end_update_cdf = seq.reduced_still_picture_header || h.disable_cdf_update || r.flag();
        // setup_past_independence( )
        h.loop_filter_delta_enabled = true;
        h.loop_filter_ref_deltas = [1, 0, 0, 0, -1, 0, -1, -1];
        h.tile_info(r, seq);
        // quantization_params( )
        h.base_q_idx = r.f(8) as i32;
        let read_delta_q = |r: &mut BitReader| if r.flag() { r.su(7) } else { 0 };
        h.delta_q_y_dc = read_delta_q(r);
        if !seq.mono_chrome {
            let diff_uv_delta = seq.separate_uv_delta_q && r.flag();
            h.delta_q_u_dc = read_delta_q(r);
            h.delta_q_u_ac = read_delta_q(r);
            if diff_uv_delta {
                h.delta_q_v_dc = read_delta_q(r);
                h.delta_q_v_ac = read_delta_q(r);
            } else {
                h.delta_q_v_dc = h.delta_q_u_dc;
                h.delta_q_v_ac = h.delta_q_u_ac;
            }
        }
        h.using_qmatrix = r.flag();
        let (mut qm_y, mut qm_u, mut qm_v) = (0, 0, 0);
        if h.using_qmatrix {
            qm_y = r.f(4) as u8;
            qm_u = r.f(4) as u8;
            qm_v = if !seq.separate_uv_delta_q { qm_u } else { r.f(4) as u8 };
        }
        // segmentation_params( ): every segment's data is sent for intra
        // frames.
        h.segmentation_enabled = r.flag();
        if h.segmentation_enabled {
            for i in 0..8 {
                for j in 0..8 {
                    let enabled = r.flag();
                    h.feature_enabled[i][j] = enabled;
                    let mut clipped = 0;
                    if enabled {
                        let bits = u32::from(SEGMENTATION_FEATURE_BITS[j]);
                        let limit = i32::from(SEGMENTATION_FEATURE_MAX[j]);
                        if SEGMENTATION_FEATURE_SIGNED[j] == 1 {
                            clipped = r.su(1 + bits).clamp(-limit, limit);
                        } else {
                            clipped = (r.f(bits) as i32).clamp(0, limit);
                        }
                    }
                    h.feature_data[i][j] = clipped;
                }
            }
        }
        for i in 0..8 {
            for j in 0..8 {
                if h.feature_enabled[i][j] {
                    h.last_active_seg_id = i as u8;
                    if j >= SEG_LVL_REF_FRAME {
                        h.seg_id_pre_skip = true;
                    }
                }
            }
        }
        // delta_q_params( ), delta_lf_params( )
        if h.base_q_idx > 0 {
            h.delta_q_present = r.flag();
        }
        if h.delta_q_present {
            h.delta_q_res = r.f(2);
            if !h.allow_intrabc {
                h.delta_lf_present = r.flag();
            }
            if h.delta_lf_present {
                h.delta_lf_res = r.f(2);
                h.delta_lf_multi = r.flag();
                #[cfg(test)]
                super::trace::push(|| format!("B {}", r.position() - 1));
            }
        }
        h.coded_lossless = true;
        for seg in 0..8 {
            let qindex = h.qindex(true, seg, 0);
            let lossless = qindex == 0
                && h.delta_q_y_dc == 0
                && h.delta_q_u_ac == 0
                && h.delta_q_u_dc == 0
                && h.delta_q_v_ac == 0
                && h.delta_q_v_dc == 0;
            h.lossless_array[seg] = lossless;
            if !lossless {
                h.coded_lossless = false;
            }
            if h.using_qmatrix {
                h.seg_qm_level = [[0; 8]; 3];
            }
        }
        for seg in 0..8 {
            let l = h.lossless_array[seg];
            h.seg_qm_level[0][seg] = if l { 15 } else { qm_y };
            h.seg_qm_level[1][seg] = if l { 15 } else { qm_u };
            h.seg_qm_level[2][seg] = if l { 15 } else { qm_v };
        }
        h.all_lossless = h.coded_lossless && h.frame_width == h.upscaled_width;
        // loop_filter_params( )
        if !(h.coded_lossless || h.allow_intrabc) {
            #[cfg(test)]
            super::trace::push(|| format!("L {}", r.position()));
            h.loop_filter_level[0] = r.f(6) as u8;
            h.loop_filter_level[1] = r.f(6) as u8;
            if !seq.mono_chrome && (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0) {
                h.loop_filter_level[2] = r.f(6) as u8;
                h.loop_filter_level[3] = r.f(6) as u8;
            }
            h.loop_filter_sharpness = r.f(3) as u8;
            h.loop_filter_delta_enabled = r.flag();
            if h.loop_filter_delta_enabled && r.flag() {
                for i in 0..8 {
                    if r.flag() {
                        h.loop_filter_ref_deltas[i] = r.su(7) as i8;
                    }
                }
                for i in 0..2 {
                    if r.flag() {
                        h.loop_filter_mode_deltas[i] = r.su(7) as i8;
                    }
                }
            }
        }
        // cdef_params( )
        if h.coded_lossless || h.allow_intrabc || !seq.enable_cdef {
            h.cdef_damping = 3;
        } else {
            h.cdef_damping = r.f(2) + 3;
            h.cdef_bits = r.f(2);
            for i in 0..1 << h.cdef_bits {
                h.cdef_y_pri[i] = r.f(4) as u8;
                h.cdef_y_sec[i] = r.f(2) as u8;
                if h.cdef_y_sec[i] == 3 {
                    h.cdef_y_sec[i] += 1;
                }
                if !seq.mono_chrome {
                    h.cdef_uv_pri[i] = r.f(4) as u8;
                    h.cdef_uv_sec[i] = r.f(2) as u8;
                    if h.cdef_uv_sec[i] == 3 {
                        h.cdef_uv_sec[i] += 1;
                    }
                }
            }
        }
        // lr_params( )
        if !(h.all_lossless || h.allow_intrabc || !seq.enable_restoration) {
            let planes = if seq.mono_chrome { 1 } else { 3 };
            let mut uses_chroma_lr = false;
            for i in 0..planes {
                let t = REMAP_LR_TYPE[r.f(2) as usize];
                h.frame_restoration_type[i] = t;
                if t != RESTORE_NONE {
                    h.uses_lr = true;
                    if i > 0 {
                        uses_chroma_lr = true;
                    }
                }
            }
            if h.uses_lr {
                let mut shift = r.f(1);
                if seq.use_128x128_superblock {
                    shift += 1;
                } else if shift != 0 {
                    shift += r.f(1);
                }
                h.loop_restoration_size[0] = 256 >> (2 - shift);
                let uv_shift = if seq.subsampling_x == 1 && seq.subsampling_y == 1 && uses_chroma_lr { r.f(1) } else { 0 };
                h.loop_restoration_size[1] = h.loop_restoration_size[0] >> uv_shift;
                h.loop_restoration_size[2] = h.loop_restoration_size[0] >> uv_shift;
            }
        }
        // read_tx_mode( )
        h.tx_mode = if h.coded_lossless {
            0
        } else if r.flag() {
            TX_MODE_SELECT
        } else {
            TX_MODE_LARGEST
        };
        // frame_reference_mode( ), skip_mode_params( ): nothing for intra
        // frames; allow_warped_motion is 0.
        h.reduced_tx_set = r.flag();
        // global_motion_params( ): nothing for intra frames.
        h.film_grain = if seq.film_grain_params_present { film_grain_params(r, seq) } else { FilmGrain::default() };
        if r.overrun {
            return Err(ImageError::Truncated);
        }
        crate::check_size(h.upscaled_width, h.frame_height)?;
        Ok(h)
    }

    fn tile_info(&mut self, r: &mut BitReader, seq: &Sequence) {
        let sb128 = seq.use_128x128_superblock;
        let sb_cols = if sb128 { (self.mi_cols + 31) >> 5 } else { (self.mi_cols + 15) >> 4 };
        let sb_rows = if sb128 { (self.mi_rows + 31) >> 5 } else { (self.mi_rows + 15) >> 4 };
        let sb_shift = if sb128 { 5 } else { 4 };
        let sb_size = sb_shift + 2;
        let max_tile_width_sb = 4096 >> sb_size;
        let mut max_tile_area_sb = (4096 * 2304) >> (2 * sb_size);
        let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
        let max_log2_tile_cols = tile_log2(1, sb_cols.min(64));
        let max_log2_tile_rows = tile_log2(1, sb_rows.min(64));
        let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
        self.mi_col_starts.clear();
        self.mi_row_starts.clear();
        if r.flag() {
            self.tile_cols_log2 = min_log2_tile_cols;
            while self.tile_cols_log2 < max_log2_tile_cols && r.flag() {
                self.tile_cols_log2 += 1;
            }
            let tile_width_sb = (sb_cols + (1 << self.tile_cols_log2) - 1) >> self.tile_cols_log2;
            let mut start = 0;
            while start < sb_cols {
                self.mi_col_starts.push(start << sb_shift);
                start += tile_width_sb;
            }
            self.mi_col_starts.push(self.mi_cols);
            let min_log2_tile_rows = min_log2_tiles.saturating_sub(self.tile_cols_log2);
            self.tile_rows_log2 = min_log2_tile_rows;
            while self.tile_rows_log2 < max_log2_tile_rows && r.flag() {
                self.tile_rows_log2 += 1;
            }
            let tile_height_sb = (sb_rows + (1 << self.tile_rows_log2) - 1) >> self.tile_rows_log2;
            let mut start = 0;
            while start < sb_rows {
                self.mi_row_starts.push(start << sb_shift);
                start += tile_height_sb;
            }
            self.mi_row_starts.push(self.mi_rows);
        } else {
            let mut widest_tile_sb = 0;
            let mut start = 0;
            while start < sb_cols && !r.overrun {
                self.mi_col_starts.push(start << sb_shift);
                let max_width = (sb_cols - start).min(max_tile_width_sb);
                let size = r.ns(max_width as u32) as usize + 1;
                widest_tile_sb = widest_tile_sb.max(size);
                start += size;
            }
            self.mi_col_starts.push(self.mi_cols);
            self.tile_cols_log2 = tile_log2(1, self.mi_col_starts.len() - 1);
            if min_log2_tiles > 0 {
                max_tile_area_sb = (sb_rows * sb_cols) >> (min_log2_tiles + 1);
            } else {
                max_tile_area_sb = sb_rows * sb_cols;
            }
            let max_tile_height_sb = (max_tile_area_sb / widest_tile_sb.max(1)).max(1);
            let mut start = 0;
            while start < sb_rows && !r.overrun {
                self.mi_row_starts.push(start << sb_shift);
                let max_height = (sb_rows - start).min(max_tile_height_sb);
                start += r.ns(max_height as u32) as usize + 1;
            }
            self.mi_row_starts.push(self.mi_rows);
            self.tile_rows_log2 = tile_log2(1, self.mi_row_starts.len() - 1);
        }
        // Tile edges past the frame (from a damaged header) are pulled in.
        for s in self.mi_col_starts.iter_mut() {
            *s = (*s).min(self.mi_cols);
        }
        for s in self.mi_row_starts.iter_mut() {
            *s = (*s).min(self.mi_rows);
        }
        if self.tile_cols_log2 > 0 || self.tile_rows_log2 > 0 {
            r.f(self.tile_rows_log2 + self.tile_cols_log2); // context_update_tile_id
            self.tile_size_bytes = r.f(2) + 1;
        }
    }

    /// get_qindex( ignoreDeltaQ, segmentId ) (7.12.2).
    pub fn qindex(&self, ignore_delta_q: bool, segment: usize, current_q_index: i32) -> i32 {
        if self.segmentation_enabled && self.feature_enabled[segment][SEG_LVL_ALT_Q] {
            let data = self.feature_data[segment][SEG_LVL_ALT_Q];
            let mut q = self.base_q_idx + data;
            if !ignore_delta_q && self.delta_q_present {
                q = current_q_index + data;
            }
            q.clamp(0, 255)
        } else if !ignore_delta_q && self.delta_q_present {
            current_q_index
        } else {
            self.base_q_idx
        }
    }
}

fn film_grain_params(r: &mut BitReader, seq: &Sequence) -> FilmGrain {
    // show_frame or showable_frame is always set for the frames decoded here.
    let mut g = FilmGrain { apply: r.flag(), ..FilmGrain::default() };
    if !g.apply {
        return FilmGrain::default();
    }
    g.seed = r.f(16);
    // update_grain is 1 for intra frames.
    let num_y = r.f(4);
    for _ in 0..num_y {
        g.y_points.push((r.f(8) as u8, r.f(8) as u8));
    }
    g.chroma_scaling_from_luma = if seq.mono_chrome { false } else { r.flag() };
    if !(seq.mono_chrome
        || g.chroma_scaling_from_luma
        || (seq.subsampling_x == 1 && seq.subsampling_y == 1 && num_y == 0))
    {
        let num_cb = r.f(4);
        for _ in 0..num_cb {
            g.cb_points.push((r.f(8) as u8, r.f(8) as u8));
        }
        let num_cr = r.f(4);
        for _ in 0..num_cr {
            g.cr_points.push((r.f(8) as u8, r.f(8) as u8));
        }
    }
    g.scaling_shift = r.f(2) + 8;
    g.ar_coeff_lag = r.f(2);
    let num_pos_luma = (2 * g.ar_coeff_lag * (g.ar_coeff_lag + 1)) as usize;
    let num_pos_chroma = if num_y > 0 {
        for i in 0..num_pos_luma {
            g.ar_coeffs_y[i] = r.f(8) as i32 - 128;
        }
        num_pos_luma + 1
    } else {
        num_pos_luma
    };
    if g.chroma_scaling_from_luma || !g.cb_points.is_empty() {
        for i in 0..num_pos_chroma {
            g.ar_coeffs_cb[i] = r.f(8) as i32 - 128;
        }
    }
    if g.chroma_scaling_from_luma || !g.cr_points.is_empty() {
        for i in 0..num_pos_chroma {
            g.ar_coeffs_cr[i] = r.f(8) as i32 - 128;
        }
    }
    g.ar_coeff_shift = r.f(2) + 6;
    g.grain_scale_shift = r.f(2);
    if !g.cb_points.is_empty() {
        g.cb_mult = r.f(8) as i32;
        g.cb_luma_mult = r.f(8) as i32;
        g.cb_offset = r.f(9) as i32;
    }
    if !g.cr_points.is_empty() {
        g.cr_mult = r.f(8) as i32;
        g.cr_luma_mult = r.f(8) as i32;
        g.cr_offset = r.f(9) as i32;
    }
    g.overlap = r.flag();
    g.clip_to_restricted_range = r.flag();
    g
}

/// A plane of samples with room for blocks that run past the frame edge.
#[derive(Clone)]
pub(crate) struct Plane {
    pub data: Vec<u16>,
    pub stride: usize,
    pub height: usize,
}

impl Plane {
    fn new(width: usize, height: usize) -> Plane {
        Plane { data: vec![0; width * height], stride: width, height }
    }
    #[inline]
    pub fn get(&self, x: usize, y: usize) -> u16 {
        self.data[y * self.stride + x]
    }
    #[inline]
    pub fn set(&mut self, x: usize, y: usize, v: u16) {
        self.data[y * self.stride + x] = v;
    }
}

/// Counts of the coding tools a frame used, to check that test vectors
/// exercise what they are meant to.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stats {
    pub blocks: u32,
    pub palette: u32,
    pub intrabc: u32,
    pub filter_intra: u32,
    pub cfl: u32,
    pub angle_delta: u32,
    pub lossless: u32,
    pub segment: u32,
    pub y_modes: [u32; 16],
    pub tx_types: [u32; 16],
    pub tx_sizes: [u32; 19],
    pub lr: [u32; 3],
    /// Blocks whose loop filter delta (any of the four) is not zero.
    pub delta_lf: u32,
}

/// Per 4x4 (mode info) block state that later blocks and the filters read.
#[derive(Clone, Copy, Default)]
pub(crate) struct ModeInfo {
    pub mi_size: u8,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub is_inter: bool,
    pub skip: bool,
    pub segment_id: u8,
    pub inter_tx_size: u8,
    pub palette_size: [u8; 2],
    pub delta_lf: [i8; 4],
    pub tx_type: u8,
    pub written: bool,
    pub mv: [i32; 2],
}

/// The state of the block being decoded (5.11.5 onwards).
#[derive(Default)]
pub(crate) struct Block {
    pub mi_row: usize,
    pub mi_col: usize,
    pub mi_size: u8,
    pub bw4: usize,
    pub bh4: usize,
    pub has_chroma: bool,
    pub avail_u: bool,
    pub avail_l: bool,
    pub avail_u_chroma: bool,
    pub avail_l_chroma: bool,
    pub skip: bool,
    pub segment_id: u8,
    pub lossless: bool,
    pub is_inter: bool,
    pub use_intrabc: bool,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub angle_delta_y: i32,
    pub angle_delta_uv: i32,
    pub use_filter_intra: bool,
    pub filter_intra_mode: u8,
    pub cfl_alpha_u: i32,
    pub cfl_alpha_v: i32,
    pub palette_size_y: usize,
    pub palette_size_uv: usize,
    pub palette_colors: [[u16; 8]; 3],
    pub tx_size: u8,
    pub mv: [i32; 2],
    pub max_luma_w: usize,
    pub max_luma_h: usize,
}

pub(crate) struct FrameDecoder {
    pub seq: Sequence,
    pub hdr: FrameHeader,
    pub planes: Vec<Plane>,
    pub mi: Vec<ModeInfo>,
    pub mi_stride: usize,
    /// LoopfilterTxSizes per plane, in that plane's 4x4 units.
    pub lf_tx_sizes: [Vec<u8>; 3],
    pub lf_stride: [usize; 3],
    /// cdef_idx per 64x64 block.
    pub cdef_idx: Vec<i8>,
    pub cdef_stride: usize,
    /// Loop restoration units: (type, wiener coefficients, sgr set, sgr xqd).
    pub lr_units: [Vec<LrUnit>; 3],
    pub lr_cols: [usize; 3],
    pub lr_rows: [usize; 3],
    // Contexts.
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    /// BlockDecoded for the current superblock, offset by one.
    block_decoded: [[[bool; 36]; 36]; 3],
    // Tile state.
    tile_num: usize,
    mi_row_start: usize,
    mi_row_end: usize,
    mi_col_start: usize,
    mi_col_end: usize,
    current_q_index: i32,
    delta_lf: [i32; 4],
    read_deltas: bool,
    ref_lr_wiener: [[[i32; 3]; 2]; 3],
    ref_sgr_xqd: [[i32; 2]; 3],
    pub b: Block,
    color_map: [Vec<u8>; 2],
    /// Quant[] of the transform block being read (always zero between
    /// blocks).
    quant: Vec<i32>,
    plane_tx_type: u8,
    /// Palette colours per 4x4 block, for the palette cache.
    palette_colors: Vec<[[u16; 8]; 2]>,
    pub residual: Vec<i32>,
    pub num_planes: usize,
    /// Which coding tools the frame used (for tests).
    pub stats: Stats,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LrUnit {
    pub kind: u8,
    pub wiener: [[i32; 3]; 2],
    pub sgr_set: u8,
    pub sgr_xqd: [i32; 2],
}

impl FrameDecoder {
    pub fn new(seq: Sequence, hdr: FrameHeader) -> Result<FrameDecoder, ImageError> {
        let num_planes = if seq.mono_chrome { 1 } else { 3 };
        // Blocks never cross a superblock edge, so planes cover whole
        // superblocks (plus a margin).
        let sb = if seq.use_128x128_superblock { 128 } else { 64 };
        let w = (hdr.mi_cols * 4).div_ceil(sb) * sb + 32;
        let h = (hdr.mi_rows * 4).div_ceil(sb) * sb + 32;
        let mut planes = vec![Plane::new(w, h)];
        for _ in 1..num_planes {
            planes.push(Plane::new(w >> seq.subsampling_x, h >> seq.subsampling_y));
        }
        let mi_stride = hdr.mi_cols;
        let mut lf_stride = [0; 3];
        let lf_tx_sizes = std::array::from_fn(|p| {
            let (sx, sy) = if p == 0 { (0, 0) } else { (seq.subsampling_x, seq.subsampling_y) };
            if p >= num_planes {
                return Vec::new();
            }
            lf_stride[p] = (hdr.mi_cols >> sx) + 1;
            vec![0u8; lf_stride[p] * ((hdr.mi_rows >> sy) + 1)]
        });
        let cdef_stride = hdr.mi_cols.div_ceil(16);
        let cdef_idx = vec![-1i8; cdef_stride * hdr.mi_rows.div_ceil(16)];
        let mut lr_cols = [0; 3];
        let mut lr_rows = [0; 3];
        let lr_units = std::array::from_fn(|p| {
            if p >= num_planes || hdr.frame_restoration_type[p] == RESTORE_NONE {
                return Vec::new();
            }
            let (sx, sy) = if p == 0 { (0, 0) } else { (seq.subsampling_x, seq.subsampling_y) };
            let unit = hdr.loop_restoration_size[p];
            let count = |size: usize| ((size + (unit >> 1)) / unit).max(1);
            lr_rows[p] = count((hdr.frame_height as usize + sy as usize) >> sy);
            lr_cols[p] = count((hdr.upscaled_width as usize + sx as usize) >> sx);
            vec![LrUnit::default(); lr_rows[p] * lr_cols[p]]
        });
        let ctx_len = |p: usize| if p < num_planes { hdr.mi_cols + 64 } else { 0 };
        let ctx_len_rows = |p: usize| if p < num_planes { hdr.mi_rows + 64 } else { 0 };
        Ok(FrameDecoder {
            above_level: std::array::from_fn(|p| vec![0; ctx_len(p)]),
            above_dc: std::array::from_fn(|p| vec![0; ctx_len(p)]),
            left_level: std::array::from_fn(|p| vec![0; ctx_len_rows(p)]),
            left_dc: std::array::from_fn(|p| vec![0; ctx_len_rows(p)]),
            mi: vec![ModeInfo::default(); hdr.mi_cols * hdr.mi_rows],
            palette_colors: if hdr.allow_screen_content_tools {
                vec![[[0; 8]; 2]; hdr.mi_cols * hdr.mi_rows]
            } else {
                Vec::new()
            },
            mi_stride,
            lf_tx_sizes,
            lf_stride,
            cdef_idx,
            cdef_stride,
            lr_units,
            lr_cols,
            lr_rows,
            block_decoded: [[[false; 36]; 36]; 3],
            tile_num: 0,
            mi_row_start: 0,
            mi_row_end: 0,
            mi_col_start: 0,
            mi_col_end: 0,
            current_q_index: 0,
            delta_lf: [0; 4],
            read_deltas: false,
            ref_lr_wiener: [[[0; 3]; 2]; 3],
            ref_sgr_xqd: [[0; 2]; 3],
            b: Block::default(),
            color_map: [vec![0; 64 * 64], vec![0; 64 * 64]],
            quant: vec![0; 1024],
            plane_tx_type: 0,
            residual: vec![0; 64 * 64],
            planes,
            num_planes,
            stats: Stats::default(),
            seq,
            hdr,
        })
    }

    pub fn num_tiles(&self) -> usize {
        (self.hdr.mi_col_starts.len() - 1) * (self.hdr.mi_row_starts.len() - 1)
    }

    pub fn complete(&self) -> bool {
        self.tile_num >= self.num_tiles()
    }

    /// tile_group_obu( sz ) (5.11.1).
    pub fn tile_group(&mut self, data: &[u8]) -> Result<(), ImageError> {
        let num_tiles = self.num_tiles();
        let tile_cols = self.hdr.mi_col_starts.len() - 1;
        let mut r = BitReader::new(data);
        let (tg_start, tg_end) = if num_tiles > 1 && r.flag() {
            let bits = self.hdr.tile_cols_log2 + self.hdr.tile_rows_log2;
            (r.f(bits) as usize, r.f(bits) as usize)
        } else {
            (0, num_tiles - 1)
        };
        r.byte_align();
        let mut at = r.position() / 8;
        if tg_start != self.tile_num || tg_end >= num_tiles || tg_end < tg_start {
            return Err(ImageError::Invalid("AV1 tile group order"));
        }
        for tile_num in tg_start..=tg_end {
            let rest = data.get(at..).unwrap_or(&[]);
            let tile_size = if tile_num == tg_end {
                rest.len()
            } else {
                let n = self.hdr.tile_size_bytes as usize;
                let mut size = 0usize;
                for i in 0..n {
                    size |= usize::from(*rest.get(i).ok_or(ImageError::Truncated)?) << (8 * i);
                }
                at += n;
                size + 1
            };
            let tile_data = data.get(at..).unwrap_or(&[]);
            let tile_data = &tile_data[..tile_size.min(tile_data.len())];
            at += tile_size;
            let tile_row = tile_num / tile_cols;
            let tile_col = tile_num % tile_cols;
            self.mi_row_start = self.hdr.mi_row_starts[tile_row];
            self.mi_row_end = self.hdr.mi_row_starts[tile_row + 1];
            self.mi_col_start = self.hdr.mi_col_starts[tile_col];
            self.mi_col_end = self.hdr.mi_col_starts[tile_col + 1];
            self.current_q_index = self.hdr.base_q_idx;
            let result = self.decode_tile(tile_data);
            self.tile_num = tile_num + 1;
            result?;
        }
        Ok(())
    }

    /// decode_frame_wrapup( ) and the output process: the post filters,
    /// film grain, and the frame cropped to its size.
    pub fn finish(mut self) -> Result<Planes, ImageError> {
        if !self.complete() {
            return Err(ImageError::Truncated);
        }
        super::postfilter::run(&mut self);
        let w = self.hdr.upscaled_width as usize;
        let h = self.hdr.frame_height as usize;
        let mut out: Vec<Vec<u16>> = Vec::new();
        for p in 0..self.num_planes {
            let (sx, sy) = if p == 0 { (0, 0) } else { (self.seq.subsampling_x as usize, self.seq.subsampling_y as usize) };
            let pw = (w + sx) >> sx;
            let ph = (h + sy) >> sy;
            let plane = &self.planes[p];
            let mut v = Vec::with_capacity(pw * ph);
            for y in 0..ph {
                v.extend_from_slice(&plane.data[y * plane.stride..y * plane.stride + pw]);
            }
            out.push(v);
        }
        if self.hdr.film_grain.apply {
            super::grain::apply(&self.seq, &self.hdr.film_grain, w, h, &mut out);
        }
        let mut it = out.into_iter();
        let y = it.next().unwrap_or_default();
        let u = it.next().unwrap_or_default();
        let v = it.next().unwrap_or_default();
        Ok(super::make_planes(&self.seq, w as u32, h as u32, y, u, v))
    }

    // ----- Tiles -------------------------------------------------------

    fn decode_tile(&mut self, data: &[u8]) -> Result<(), ImageError> {
        let mut sd = SymbolDecoder::new(data, self.hdr.disable_cdf_update);
        let mut cdf = Cdfs::new(self.hdr.base_q_idx as u8);
        // clear_above_context( )
        for p in 0..self.num_planes {
            self.above_level[p].fill(0);
            self.above_dc[p].fill(0);
        }
        self.delta_lf = [0; 4];
        for p in 0..self.num_planes {
            for pass in 0..2 {
                self.ref_sgr_xqd[p][pass] = i32::from(SGRPROJ_XQD_MID[pass]);
                for i in 0..3 {
                    self.ref_lr_wiener[p][pass][i] = i32::from(WIENER_TAPS_MID[i]);
                }
            }
        }
        let sb_size = if self.seq.use_128x128_superblock { BLOCK_128X128 } else { BLOCK_64X64 };
        let sb_size4 = NUM_4X4_BLOCKS_WIDE[sb_size as usize] as usize;
        let mut r = self.mi_row_start;
        while r < self.mi_row_end {
            // clear_left_context( )
            for p in 0..self.num_planes {
                self.left_level[p].fill(0);
                self.left_dc[p].fill(0);
            }
            let mut c = self.mi_col_start;
            while c < self.mi_col_end {
                self.read_deltas = self.hdr.delta_q_present;
                self.clear_cdef(r, c);
                self.clear_block_decoded_flags(r, c, sb_size4);
                self.read_lr(&mut sd, &mut cdf, r, c, sb_size);
                self.decode_partition(&mut sd, &mut cdf, r, c, sb_size)?;
                if sd.exhausted() {
                    return Err(ImageError::Truncated);
                }
                c += sb_size4;
            }
            r += sb_size4;
        }
        Ok(())
    }

    fn clear_cdef(&mut self, r: usize, c: usize) {
        let (r, c) = (r >> 4, c >> 4);
        let n = if self.seq.use_128x128_superblock { 2 } else { 1 };
        for i in 0..n {
            for j in 0..n {
                if r + i < self.hdr.mi_rows.div_ceil(16) && c + j < self.cdef_stride {
                    self.cdef_idx[(r + i) * self.cdef_stride + c + j] = -1;
                }
            }
        }
    }

    fn clear_block_decoded_flags(&mut self, r: usize, c: usize, sb_size4: usize) {
        for plane in 0..self.num_planes {
            let (sx, sy) = self.sub(plane);
            let sb_width4 = ((self.mi_col_end - c) >> sx) as isize;
            let sb_height4 = ((self.mi_row_end - r) >> sy) as isize;
            let bd = &mut self.block_decoded[plane];
            for y in -1..=(sb_size4 >> sy) as isize {
                for x in -1..=(sb_size4 >> sx) as isize {
                    let v = if y < 0 && x < sb_width4 {
                        true
                    } else {
                        x < 0 && y < sb_height4
                    };
                    bd[(y + 1) as usize][(x + 1) as usize] = v;
                }
            }
            bd[(sb_size4 >> sy) + 1][0] = false;
        }
    }

    #[inline]
    pub fn sub(&self, plane: usize) -> (usize, usize) {
        if plane == 0 { (0, 0) } else { (self.seq.subsampling_x as usize, self.seq.subsampling_y as usize) }
    }

    #[inline]
    fn block_decoded(&self, plane: usize, y: isize, x: isize) -> bool {
        let (y, x) = ((y + 1) as usize, (x + 1) as usize);
        y < 36 && x < 36 && self.block_decoded[plane][y][x]
    }

    #[inline]
    fn is_inside(&self, r: isize, c: isize) -> bool {
        c >= self.mi_col_start as isize
            && c < self.mi_col_end as isize
            && r >= self.mi_row_start as isize
            && r < self.mi_row_end as isize
    }

    #[inline]
    pub fn inside(&self, r: isize, c: isize) -> bool {
        self.is_inside(r, c)
    }

    pub fn tile_row_start(&self) -> usize {
        self.mi_row_start
    }

    #[inline]
    pub fn mi_at(&self, r: usize, c: usize) -> &ModeInfo {
        &self.mi[r * self.mi_stride + c]
    }

    fn read_lr(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, r: usize, c: usize, b_size: u8) {
        if self.hdr.allow_intrabc {
            return;
        }
        let w = NUM_4X4_BLOCKS_WIDE[b_size as usize] as usize;
        let h = NUM_4X4_BLOCKS_HIGH[b_size as usize] as usize;
        for plane in 0..self.num_planes {
            if self.hdr.frame_restoration_type[plane] == RESTORE_NONE {
                continue;
            }
            let (sx, sy) = self.sub(plane);
            let unit_size = self.hdr.loop_restoration_size[plane];
            let unit_rows = self.lr_rows[plane];
            let unit_cols = self.lr_cols[plane];
            let unit_row_start = (r * (4 >> sy)).div_ceil(unit_size);
            let unit_row_end = unit_rows.min(((r + h) * (4 >> sy)).div_ceil(unit_size));
            let (numerator, denominator) = if self.hdr.use_superres {
                ((4 >> sx) * self.hdr.superres_denom as usize, unit_size * 8)
            } else {
                (4 >> sx, unit_size)
            };
            let unit_col_start = (c * numerator).div_ceil(denominator);
            let unit_col_end = unit_cols.min(((c + w) * numerator).div_ceil(denominator));
            for unit_row in unit_row_start..unit_row_end {
                for unit_col in unit_col_start..unit_col_end {
                    self.read_lr_unit(sd, cdf, plane, unit_row, unit_col);
                }
            }
        }
    }

    fn read_lr_unit(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, plane: usize, unit_row: usize, unit_col: usize) {
        let kind = match self.hdr.frame_restoration_type[plane] {
            RESTORE_WIENER => {
                if sd.symbol(&mut cdf.use_wiener) == 1 {
                    RESTORE_WIENER
                } else {
                    RESTORE_NONE
                }
            }
            RESTORE_SGRPROJ => {
                if sd.symbol(&mut cdf.use_sgrproj) == 1 {
                    RESTORE_SGRPROJ
                } else {
                    RESTORE_NONE
                }
            }
            _ => sd.symbol(&mut cdf.restoration_type) as u8,
        };
        let mut unit = LrUnit { kind, ..Default::default() };
        if kind == RESTORE_WIENER {
            for pass in 0..2 {
                let first = if plane > 0 { 1 } else { 0 };
                for j in first..3 {
                    let min = i32::from(WIENER_TAPS_MIN[j]);
                    let max = i32::from(WIENER_TAPS_MAX[j]);
                    let k = u32::from(WIENER_TAPS_K[j]);
                    let v = decode_signed_subexp_with_ref_bool(sd, min, max + 1, k, self.ref_lr_wiener[plane][pass][j]);
                    unit.wiener[pass][j] = v;
                    self.ref_lr_wiener[plane][pass][j] = v;
                }
            }
        } else if kind == RESTORE_SGRPROJ {
            let set = sd.literal(4) as usize;
            unit.sgr_set = set as u8;
            for i in 0..2 {
                let radius = SGR_PARAMS[set][i * 2];
                let min = i32::from(SGRPROJ_XQD_MIN[i]);
                let max = i32::from(SGRPROJ_XQD_MAX[i]);
                let v = if radius != 0 {
                    decode_signed_subexp_with_ref_bool(sd, min, max + 1, 4, self.ref_sgr_xqd[plane][i])
                } else if i == 1 {
                    ((1 << 7) - self.ref_sgr_xqd[plane][0]).clamp(min, max)
                } else {
                    0
                };
                unit.sgr_xqd[i] = v;
                self.ref_sgr_xqd[plane][i] = v;
            }
        }
        self.stats.lr[usize::from(kind).min(2)] += 1;
        self.lr_units[plane][unit_row * self.lr_cols[plane] + unit_col] = unit;
    }

    // ----- Partitions and blocks ---------------------------------------

    fn decode_partition(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, r: usize, c: usize, b_size: u8) -> Result<(), ImageError> {
        if r >= self.hdr.mi_rows || c >= self.hdr.mi_cols {
            return Ok(());
        }
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let num4x4 = NUM_4X4_BLOCKS_WIDE[b_size as usize] as usize;
        let half = num4x4 >> 1;
        let quarter = half >> 1;
        let has_rows = (r + half) < self.hdr.mi_rows;
        let has_cols = (c + half) < self.hdr.mi_cols;
        let partition = if b_size < BLOCK_8X8 {
            0
        } else {
            let bsl = MI_WIDTH_LOG2[b_size as usize];
            let above = avail_u && MI_WIDTH_LOG2[self.mi_at(r - 1, c).mi_size as usize] < bsl;
            let left = avail_l && MI_HEIGHT_LOG2[self.mi_at(r, c - 1).mi_size as usize] < bsl;
            let ctx = usize::from(left) * 2 + usize::from(above);
            let pcdf: &mut [u16] = match bsl {
                1 => &mut cdf.partition_w8[ctx],
                2 => &mut cdf.partition_w16[ctx],
                3 => &mut cdf.partition_w32[ctx],
                4 => &mut cdf.partition_w64[ctx],
                _ => &mut cdf.partition_w128[ctx],
            };
            if has_rows && has_cols {
                sd.symbol(pcdf)
            } else if has_cols {
                // split_or_horz
                let pc = |i: usize| i32::from(pcdf[i]) - i32::from(pcdf[i - 1]);
                let mut psum = pc(2) + pc(3) + pc(4) + pc(6) + pc(7);
                if b_size != BLOCK_128X128 {
                    psum += pc(9);
                }
                let mut c = [((1 << 15) - psum.clamp(0, 1 << 15)) as u16, 1 << 15, 0];
                if read_bool_cdf(sd, &mut c) { 3 } else { 1 }
            } else if has_rows {
                // split_or_vert
                let pc = |i: usize| i32::from(pcdf[i]) - i32::from(pcdf[i - 1]);
                let mut psum = pc(1) + pc(3) + pc(4) + pc(5) + pc(6);
                if b_size != BLOCK_128X128 {
                    psum += pc(8);
                }
                let mut c = [((1 << 15) - psum.clamp(0, 1 << 15)) as u16, 1 << 15, 0];
                if read_bool_cdf(sd, &mut c) { 3 } else { 2 }
            } else {
                3
            }
        };
        let sub_size = PARTITION_SUBSIZE[partition][b_size as usize];
        let split_size = PARTITION_SUBSIZE[3][b_size as usize];
        if sub_size == BLOCK_INVALID {
            return Err(ImageError::Invalid("AV1 partition"));
        }
        match partition {
            0 => self.decode_block(sd, cdf, r, c, sub_size)?,
            1 => {
                self.decode_block(sd, cdf, r, c, sub_size)?;
                if has_rows {
                    self.decode_block(sd, cdf, r + half, c, sub_size)?;
                }
            }
            2 => {
                self.decode_block(sd, cdf, r, c, sub_size)?;
                if has_cols {
                    self.decode_block(sd, cdf, r, c + half, sub_size)?;
                }
            }
            3 => {
                self.decode_partition(sd, cdf, r, c, sub_size)?;
                self.decode_partition(sd, cdf, r, c + half, sub_size)?;
                self.decode_partition(sd, cdf, r + half, c, sub_size)?;
                self.decode_partition(sd, cdf, r + half, c + half, sub_size)?;
            }
            4 => {
                self.decode_block(sd, cdf, r, c, split_size)?;
                self.decode_block(sd, cdf, r, c + half, split_size)?;
                self.decode_block(sd, cdf, r + half, c, sub_size)?;
            }
            5 => {
                self.decode_block(sd, cdf, r, c, sub_size)?;
                self.decode_block(sd, cdf, r + half, c, split_size)?;
                self.decode_block(sd, cdf, r + half, c + half, split_size)?;
            }
            6 => {
                self.decode_block(sd, cdf, r, c, split_size)?;
                self.decode_block(sd, cdf, r + half, c, split_size)?;
                self.decode_block(sd, cdf, r, c + half, sub_size)?;
            }
            7 => {
                self.decode_block(sd, cdf, r, c, sub_size)?;
                self.decode_block(sd, cdf, r, c + half, split_size)?;
                self.decode_block(sd, cdf, r + half, c + half, split_size)?;
            }
            8 => {
                for i in 0..4 {
                    if i < 3 || r + quarter * 3 < self.hdr.mi_rows {
                        self.decode_block(sd, cdf, r + quarter * i, c, sub_size)?;
                    }
                }
            }
            _ => {
                for i in 0..4 {
                    if i < 3 || c + quarter * 3 < self.hdr.mi_cols {
                        self.decode_block(sd, cdf, r, c + quarter * i, sub_size)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_block(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, r: usize, c: usize, sub_size: u8) -> Result<(), ImageError> {
        if r >= self.hdr.mi_rows || c >= self.hdr.mi_cols {
            return Ok(());
        }
        let bw4 = NUM_4X4_BLOCKS_WIDE[sub_size as usize] as usize;
        let bh4 = NUM_4X4_BLOCKS_HIGH[sub_size as usize] as usize;
        let (ssx, ssy) = (self.seq.subsampling_x == 1, self.seq.subsampling_y == 1);
        let has_chroma = if bh4 == 1 && ssy && (r & 1) == 0 || bw4 == 1 && ssx && (c & 1) == 0 {
            false
        } else {
            self.num_planes > 1
        };
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let mut avail_u_chroma = avail_u;
        let mut avail_l_chroma = avail_l;
        if has_chroma {
            if ssy && bh4 == 1 {
                avail_u_chroma = self.is_inside(r as isize - 2, c as isize);
            }
            if ssx && bw4 == 1 {
                avail_l_chroma = self.is_inside(r as isize, c as isize - 2);
            }
        } else {
            avail_u_chroma = false;
            avail_l_chroma = false;
        }
        self.b = Block {
            mi_row: r,
            mi_col: c,
            mi_size: sub_size,
            bw4,
            bh4,
            has_chroma,
            avail_u,
            avail_l,
            avail_u_chroma,
            avail_l_chroma,
            ..Default::default()
        };
        if has_chroma && self.residual_size(sub_size, 1) == BLOCK_INVALID {
            return Err(ImageError::Invalid("AV1 block size for the chroma subsampling"));
        }
        self.intra_frame_mode_info(sd, cdf);
        {
            let b = &self.b;
            let st = &mut self.stats;
            st.blocks += 1;
            st.palette += u32::from(b.palette_size_y > 0) + u32::from(b.palette_size_uv > 0);
            st.intrabc += u32::from(b.use_intrabc);
            st.filter_intra += u32::from(b.use_filter_intra);
            st.cfl += u32::from(b.has_chroma && b.uv_mode == UV_CFL_PRED);
            st.angle_delta += u32::from(b.angle_delta_y != 0 || b.angle_delta_uv != 0);
            st.lossless += u32::from(b.lossless);
            st.segment += u32::from(b.segment_id != 0);
            st.delta_lf += u32::from(self.delta_lf.iter().any(|&d| d != 0));
            st.y_modes[b.y_mode as usize & 15] += 1;
        }
        self.palette_tokens(sd, cdf);
        self.read_block_tx_size(sd, cdf);
        if self.b.skip {
            self.reset_block_context();
        }
        // Store the mode info for the blocks the filters and later blocks
        // read (clipped to the frame).
        let rows = bh4.min(self.hdr.mi_rows - r);
        let cols = bw4.min(self.hdr.mi_cols - c);
        let info = ModeInfo {
            mi_size: sub_size,
            y_mode: self.b.y_mode,
            uv_mode: self.b.uv_mode,
            is_inter: self.b.is_inter,
            skip: self.b.skip,
            segment_id: self.b.segment_id,
            inter_tx_size: 0,
            palette_size: [self.b.palette_size_y as u8, self.b.palette_size_uv as u8],
            delta_lf: [self.delta_lf[0] as i8, self.delta_lf[1] as i8, self.delta_lf[2] as i8, self.delta_lf[3] as i8],
            tx_type: 0,
            written: true,
            mv: self.b.mv,
        };
        for y in 0..rows {
            for x in 0..cols {
                let m = &mut self.mi[(r + y) * self.mi_stride + c + x];
                let (its, tt, uv) = (m.inter_tx_size, m.tx_type, m.uv_mode);
                *m = info;
                m.inter_tx_size = its;
                m.tx_type = tt;
                if !has_chroma {
                    m.uv_mode = uv;
                }
            }
        }
        if !self.palette_colors.is_empty() && (self.b.palette_size_y > 0 || self.b.palette_size_uv > 0) {
            let colors = [self.b.palette_colors[0], self.b.palette_colors[1]];
            for y in 0..rows {
                for x in 0..cols {
                    self.palette_colors[(r + y) * self.mi_stride + c + x] = colors;
                }
            }
        }
        if self.b.use_intrabc {
            super::predict::predict_intrabc(self);
        }
        self.residual(sd, cdf)?;
        Ok(())
    }

    fn reset_block_context(&mut self) {
        let planes = if self.b.has_chroma { 3 } else { 1 };
        for plane in 0..planes {
            let (sx, sy) = self.sub(plane);
            for i in (self.b.mi_col >> sx)..((self.b.mi_col + self.b.bw4) >> sx) {
                self.above_level[plane][i] = 0;
                self.above_dc[plane][i] = 0;
            }
            for i in (self.b.mi_row >> sy)..((self.b.mi_row + self.b.bh4) >> sy) {
                self.left_level[plane][i] = 0;
                self.left_dc[plane][i] = 0;
            }
        }
    }

    fn intra_frame_mode_info(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let h = &self.hdr;
        self.b.skip = false;
        if h.seg_id_pre_skip {
            self.intra_segment_id(sd, cdf);
        }
        // read_skip( )
        if self.hdr.seg_id_pre_skip && self.seg_feature_active(SEG_LVL_SKIP) {
            self.b.skip = true;
        } else {
            let mut ctx = 0;
            if self.b.avail_u {
                ctx += usize::from(self.mi_at(self.b.mi_row - 1, self.b.mi_col).skip);
            }
            if self.b.avail_l {
                ctx += usize::from(self.mi_at(self.b.mi_row, self.b.mi_col - 1).skip);
            }
            self.b.skip = sd.symbol(&mut cdf.skip[ctx]) == 1;
        }
        if !self.hdr.seg_id_pre_skip {
            self.intra_segment_id(sd, cdf);
        }
        self.read_cdef(sd);
        self.read_delta_qindex(sd, cdf);
        self.read_delta_lf(sd, cdf);
        self.read_deltas = false;
        let use_intrabc = self.hdr.allow_intrabc && sd.symbol(&mut cdf.intrabc) == 1;
        if use_intrabc {
            self.b.use_intrabc = true;
            self.b.is_inter = true;
            self.b.y_mode = DC_PRED;
            self.b.uv_mode = DC_PRED;
            super::predict::find_mv_and_assign(self, sd, cdf);
        } else {
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let above = if self.b.avail_u { self.mi_at(r - 1, c).y_mode } else { DC_PRED };
            let left = if self.b.avail_l { self.mi_at(r, c - 1).y_mode } else { DC_PRED };
            let a = INTRA_MODE_CONTEXT[above as usize] as usize;
            let l = INTRA_MODE_CONTEXT[left as usize] as usize;
            self.b.y_mode = sd.symbol(&mut cdf.intra_frame_y_mode[a][l]) as u8;
            // intra_angle_info_y( )
            if self.b.mi_size >= BLOCK_8X8 && is_directional(self.b.y_mode) {
                let v = sd.symbol(&mut cdf.angle_delta[(self.b.y_mode - V_PRED) as usize]);
                self.b.angle_delta_y = v as i32 - 3;
            }
            if self.b.has_chroma {
                let bw = block_width(self.b.mi_size);
                let bh = block_height(self.b.mi_size);
                let cfl_allowed = if self.b.lossless && self.residual_size(self.b.mi_size, 1) == BLOCK_4X4 {
                    true
                } else {
                    !self.b.lossless && bw.max(bh) <= 32
                };
                let ym = self.b.y_mode as usize;
                self.b.uv_mode = if cfl_allowed {
                    sd.symbol(&mut cdf.uv_mode_cfl_allowed[ym]) as u8
                } else {
                    sd.symbol(&mut cdf.uv_mode_cfl_not_allowed[ym]) as u8
                };
                if self.b.uv_mode == UV_CFL_PRED {
                    self.read_cfl_alphas(sd, cdf);
                }
                if self.b.mi_size >= BLOCK_8X8 && is_directional(self.b.uv_mode) {
                    let v = sd.symbol(&mut cdf.angle_delta[(self.b.uv_mode - V_PRED) as usize]);
                    self.b.angle_delta_uv = v as i32 - 3;
                }
            }
            if self.b.mi_size >= BLOCK_8X8
                && block_width(self.b.mi_size) <= 64
                && block_height(self.b.mi_size) <= 64
                && self.hdr.allow_screen_content_tools
            {
                self.palette_mode_info(sd, cdf);
            }
            // filter_intra_mode_info( )
            if self.seq.enable_filter_intra
                && self.b.y_mode == DC_PRED
                && self.b.palette_size_y == 0
                && block_width(self.b.mi_size).max(block_height(self.b.mi_size)) <= 32
            {
                self.b.use_filter_intra = sd.symbol(&mut cdf.filter_intra[self.b.mi_size as usize]) == 1;
                if self.b.use_filter_intra {
                    self.b.filter_intra_mode = sd.symbol(&mut cdf.filter_intra_mode) as u8;
                }
            }
        }
    }

    fn seg_feature_active(&self, feature: usize) -> bool {
        self.hdr.segmentation_enabled && self.hdr.feature_enabled[self.b.segment_id as usize][feature]
    }

    fn intra_segment_id(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        if self.hdr.segmentation_enabled {
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let (u, l) = (self.b.avail_u, self.b.avail_l);
            let prev_ul = if u && l { self.mi_at(r - 1, c - 1).segment_id as i32 } else { -1 };
            let prev_u = if u { self.mi_at(r - 1, c).segment_id as i32 } else { -1 };
            let prev_l = if l { self.mi_at(r, c - 1).segment_id as i32 } else { -1 };
            let pred = if prev_u == -1 {
                if prev_l == -1 { 0 } else { prev_l }
            } else if prev_l == -1 || prev_ul == prev_u {
                prev_u
            } else {
                prev_l
            };
            if self.b.skip {
                self.b.segment_id = pred as u8;
            } else {
                let ctx = if prev_ul < 0 {
                    0
                } else if prev_ul == prev_u && prev_ul == prev_l {
                    2
                } else if prev_ul == prev_u || prev_ul == prev_l || prev_u == prev_l {
                    1
                } else {
                    0
                };
                let v = sd.symbol(&mut cdf.segment_id[ctx]) as i32;
                let s = neg_deinterleave(v, pred, i32::from(self.hdr.last_active_seg_id) + 1);
                self.b.segment_id = s.clamp(0, 7) as u8;
            }
        } else {
            self.b.segment_id = 0;
        }
        self.b.lossless = self.hdr.lossless_array[self.b.segment_id as usize];
    }

    fn read_cdef(&mut self, sd: &mut SymbolDecoder) {
        if self.b.skip || self.hdr.coded_lossless || !self.seq.enable_cdef || self.hdr.allow_intrabc {
            return;
        }
        let r = self.b.mi_row >> 4;
        let c = self.b.mi_col >> 4;
        let idx = r * self.cdef_stride + c;
        if self.cdef_idx[idx] == -1 {
            let v = sd.literal(self.hdr.cdef_bits) as i8;
            let w4 = self.b.bw4.div_ceil(16);
            let h4 = self.b.bh4.div_ceil(16);
            for i in 0..h4 {
                for j in 0..w4 {
                    if r + i < self.hdr.mi_rows.div_ceil(16) && c + j < self.cdef_stride {
                        self.cdef_idx[(r + i) * self.cdef_stride + c + j] = v;
                    }
                }
            }
        }
    }

    fn read_delta_qindex(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let sb_size = if self.seq.use_128x128_superblock { BLOCK_128X128 } else { BLOCK_64X64 };
        if self.b.mi_size == sb_size && self.b.skip {
            return;
        }
        if self.read_deltas {
            let mut abs = sd.symbol(&mut cdf.delta_q) as i32;
            if abs == 3 {
                let rem_bits = sd.literal(3) + 1;
                let abs_bits = sd.literal(rem_bits) as i32;
                abs = abs_bits + (1 << rem_bits) + 1;
            }
            if abs != 0 {
                let sign = sd.literal(1) != 0;
                let reduced = if sign { -abs } else { abs };
                self.current_q_index = (self.current_q_index + (reduced << self.hdr.delta_q_res)).clamp(1, 255);
            }
        }
    }

    fn read_delta_lf(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let sb_size = if self.seq.use_128x128_superblock { BLOCK_128X128 } else { BLOCK_64X64 };
        if self.b.mi_size == sb_size && self.b.skip {
            return;
        }
        if self.read_deltas && self.hdr.delta_lf_present {
            let count = if self.hdr.delta_lf_multi {
                if self.num_planes > 1 { 4 } else { 2 }
            } else {
                1
            };
            #[cfg(test)]
            super::trace::push(|| "D begin".into());
            for i in 0..count {
                let c: &mut [u16] = if self.hdr.delta_lf_multi { &mut cdf.delta_lf_multi[i] } else { &mut cdf.delta_lf };
                let mut abs = sd.symbol(c) as i32;
                if abs == 3 {
                    let n = sd.literal(3) + 1;
                    let bits = sd.literal(n) as i32;
                    abs = bits + (1 << n) + 1;
                }
                if abs != 0 {
                    let sign = sd.literal(1) != 0;
                    let reduced = if sign { -abs } else { abs };
                    self.delta_lf[i] = (self.delta_lf[i] + (reduced << self.hdr.delta_lf_res)).clamp(-63, 63);
                }
            }
            #[cfg(test)]
            super::trace::push(|| "D end".into());
        }
    }

    fn read_cfl_alphas(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let signs = sd.symbol(&mut cdf.cfl_sign) as i32;
        let sign_u = (signs + 1) / 3;
        let sign_v = (signs + 1) % 3;
        self.b.cfl_alpha_u = if sign_u != 0 {
            let ctx = ((sign_u - 1) * 3 + sign_v) as usize;
            let a = 1 + sd.symbol(&mut cdf.cfl_alpha[ctx]) as i32;
            if sign_u == 1 { -a } else { a }
        } else {
            0
        };
        self.b.cfl_alpha_v = if sign_v != 0 {
            let ctx = ((sign_v - 1) * 3 + sign_u) as usize;
            let a = 1 + sd.symbol(&mut cdf.cfl_alpha[ctx]) as i32;
            if sign_v == 1 { -a } else { a }
        } else {
            0
        };
    }

    pub fn residual_size(&self, sub_size: u8, plane: usize) -> u8 {
        let (sx, sy) = self.sub(plane);
        SUBSAMPLED_SIZE[sub_size as usize][sx][sy]
    }

    fn palette_mode_info(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let bsize_ctx = (MI_WIDTH_LOG2[self.b.mi_size as usize] + MI_HEIGHT_LOG2[self.b.mi_size as usize] - 2) as usize;
        let bit_depth = self.seq.bit_depth;
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        if self.b.y_mode == DC_PRED {
            let mut ctx = 0;
            if self.b.avail_u && self.mi_at(r - 1, c).palette_size[0] > 0 {
                ctx += 1;
            }
            if self.b.avail_l && self.mi_at(r, c - 1).palette_size[0] > 0 {
                ctx += 1;
            }
            if sd.symbol(&mut cdf.palette_y_mode[bsize_ctx][ctx]) == 1 {
                let n = sd.symbol(&mut cdf.palette_y_size[bsize_ctx]) + 2;
                self.b.palette_size_y = n;
                let cache = self.palette_cache(0);
                let colors = read_palette_colors(sd, &cache, n, bit_depth, true);
                self.b.palette_colors[0] = colors;
            }
        }
        if self.b.has_chroma && self.b.uv_mode == DC_PRED {
            let ctx = usize::from(self.b.palette_size_y > 0);
            if sd.symbol(&mut cdf.palette_uv_mode[ctx]) == 1 {
                let n = sd.symbol(&mut cdf.palette_uv_size[bsize_ctx]) + 2;
                self.b.palette_size_uv = n;
                let cache = self.palette_cache(1);
                self.b.palette_colors[1] = read_palette_colors(sd, &cache, n, bit_depth, false);
                // V colours.
                let mut v = [0u16; 8];
                if sd.literal(1) != 0 {
                    let min_bits = bit_depth - 4;
                    let max_val = 1i32 << bit_depth;
                    let bits = min_bits + sd.literal(2);
                    v[0] = sd.literal(bit_depth) as u16;
                    for idx in 1..n {
                        let mut delta = sd.literal(bits) as i32;
                        if delta != 0 && sd.literal(1) != 0 {
                            delta = -delta;
                        }
                        let mut val = i32::from(v[idx - 1]) + delta;
                        if val < 0 {
                            val += max_val;
                        }
                        if val >= max_val {
                            val -= max_val;
                        }
                        v[idx] = val.clamp(0, max_val - 1) as u16;
                    }
                } else {
                    for item in v.iter_mut().take(n) {
                        *item = sd.literal(bit_depth) as u16;
                    }
                }
                self.b.palette_colors[2] = v;
            }
        }
    }

    /// get_palette_cache( plane ).
    fn palette_cache(&self, plane: usize) -> Vec<u16> {
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let above: &[u16] = if (r * 4) % 64 != 0 {
            let n = self.mi_at(r - 1, c).palette_size[plane] as usize;
            &self.palette_colors[(r - 1) * self.mi_stride + c][plane][..n]
        } else {
            &[]
        };
        let left: &[u16] = if self.b.avail_l {
            let n = self.mi_at(r, c - 1).palette_size[plane] as usize;
            &self.palette_colors[r * self.mi_stride + c - 1][plane][..n]
        } else {
            &[]
        };
        let (mut ai, mut li) = (0, 0);
        let mut out: Vec<u16> = Vec::with_capacity(16);
        while ai < above.len() && li < left.len() {
            let (a, l) = (above[ai], left[li]);
            if l < a {
                if out.last() != Some(&l) {
                    out.push(l);
                }
                li += 1;
            } else {
                if out.last() != Some(&a) {
                    out.push(a);
                }
                ai += 1;
                if l == a {
                    li += 1;
                }
            }
        }
        for &v in above[ai..].iter().chain(&left[li..]) {
            if out.last() != Some(&v) {
                out.push(v);
            }
        }
        out
    }

    fn palette_tokens(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let bh = block_height(self.b.mi_size);
        let bw = block_width(self.b.mi_size);
        let on_h = bh.min((self.hdr.mi_rows - self.b.mi_row) * 4);
        let on_w = bw.min((self.hdr.mi_cols - self.b.mi_col) * 4);
        if self.b.palette_size_y > 0 {
            let n = self.b.palette_size_y;
            let map = std::mem::take(&mut self.color_map[0]);
            let mut map = map;
            read_color_map(sd, cdf, &mut map, n, bw, bh, on_w, on_h, true);
            self.color_map[0] = map;
        }
        if self.b.palette_size_uv > 0 {
            let n = self.b.palette_size_uv;
            let (sx, sy) = (self.seq.subsampling_x as usize, self.seq.subsampling_y as usize);
            let (mut bw, mut bh, mut on_w, mut on_h) = (bw >> sx, bh >> sy, on_w >> sx, on_h >> sy);
            if bw < 4 {
                bw += 2;
                on_w += 2;
            }
            if bh < 4 {
                bh += 2;
                on_h += 2;
            }
            let mut map = std::mem::take(&mut self.color_map[1]);
            read_color_map(sd, cdf, &mut map, n, bw, bh, on_w, on_h, false);
            self.color_map[1] = map;
        }
    }

    pub fn color_map(&self, plane: usize) -> &[u8] {
        &self.color_map[usize::from(plane > 0)]
    }

    fn read_block_tx_size(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) {
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let bw4 = self.b.bw4;
        let bh4 = self.b.bh4;
        if self.hdr.tx_mode == TX_MODE_SELECT
            && self.b.mi_size > BLOCK_4X4
            && self.b.is_inter
            && !self.b.skip
            && !self.b.lossless
        {
            let max_tx = MAX_TX_SIZE_RECT[self.b.mi_size as usize];
            let tw4 = TX_WIDTH[max_tx as usize] as usize / 4;
            let th4 = TX_HEIGHT[max_tx as usize] as usize / 4;
            let mut row = r;
            while row < r + bh4 {
                let mut col = c;
                while col < c + bw4 {
                    self.read_var_tx_size(sd, cdf, row, col, max_tx, 0);
                    col += tw4;
                }
                row += th4;
            }
        } else {
            self.read_tx_size(sd, cdf, !self.b.skip || !self.b.is_inter);
            let rows = bh4.min(self.hdr.mi_rows - r);
            let cols = bw4.min(self.hdr.mi_cols - c);
            for y in 0..rows {
                for x in 0..cols {
                    self.mi[(r + y) * self.mi_stride + c + x].inter_tx_size = self.b.tx_size;
                }
            }
        }
    }

    fn read_var_tx_size(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, row: usize, col: usize, tx_sz: u8, depth: u32) {
        if row >= self.hdr.mi_rows || col >= self.hdr.mi_cols {
            return;
        }
        let split = if tx_sz == TX_4X4 || depth == 2 {
            false
        } else {
            let above = self.above_tx_width(row, col) < TX_WIDTH[tx_sz as usize] as usize;
            let left = self.left_tx_height(row, col) < TX_HEIGHT[tx_sz as usize] as usize;
            let size = 64.min(block_width(self.b.mi_size).max(block_height(self.b.mi_size)));
            let max_tx_sz = find_tx_size(size, size);
            let sqr_up = TX_SIZE_SQR_UP[tx_sz as usize];
            let ctx = usize::from(sqr_up != max_tx_sz) * 3 + (4 - max_tx_sz as usize) * 6 + usize::from(above) + usize::from(left);
            sd.symbol(&mut cdf.txfm_split[ctx.min(20)]) == 1
        };
        let w4 = TX_WIDTH[tx_sz as usize] as usize / 4;
        let h4 = TX_HEIGHT[tx_sz as usize] as usize / 4;
        if split {
            let sub = SPLIT_TX_SIZE[tx_sz as usize];
            let step_w = TX_WIDTH[sub as usize] as usize / 4;
            let step_h = TX_HEIGHT[sub as usize] as usize / 4;
            let mut i = 0;
            while i < h4 {
                let mut j = 0;
                while j < w4 {
                    self.read_var_tx_size(sd, cdf, row + i, col + j, sub, depth + 1);
                    j += step_w;
                }
                i += step_h;
            }
        } else {
            for i in 0..h4 {
                for j in 0..w4 {
                    if row + i < self.hdr.mi_rows && col + j < self.hdr.mi_cols {
                        self.mi[(row + i) * self.mi_stride + col + j].inter_tx_size = tx_sz;
                    }
                }
            }
            self.b.tx_size = tx_sz;
        }
    }

    fn above_tx_width(&self, row: usize, col: usize) -> usize {
        if row == self.b.mi_row {
            if !self.b.avail_u {
                return 64;
            }
            let m = self.mi_at(row - 1, col);
            if m.skip && m.is_inter {
                return block_width(m.mi_size);
            }
        }
        TX_WIDTH[self.mi_at(row - 1, col).inter_tx_size as usize] as usize
    }

    fn left_tx_height(&self, row: usize, col: usize) -> usize {
        if col == self.b.mi_col {
            if !self.b.avail_l {
                return 64;
            }
            let m = self.mi_at(row, col - 1);
            if m.skip && m.is_inter {
                return block_height(m.mi_size);
            }
        }
        TX_HEIGHT[self.mi_at(row, col - 1).inter_tx_size as usize] as usize
    }

    fn read_tx_size(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, allow_select: bool) {
        if self.b.lossless {
            self.b.tx_size = TX_4X4;
            return;
        }
        let max_rect = MAX_TX_SIZE_RECT[self.b.mi_size as usize];
        let max_depth = MAX_TX_DEPTH[self.b.mi_size as usize];
        self.b.tx_size = max_rect;
        if self.b.mi_size > BLOCK_4X4 && allow_select && self.hdr.tx_mode == TX_MODE_SELECT {
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let max_w = TX_WIDTH[max_rect as usize] as usize;
            let max_h = TX_HEIGHT[max_rect as usize] as usize;
            let above_w = if self.b.avail_u && self.mi_at(r - 1, c).is_inter {
                block_width(self.mi_at(r - 1, c).mi_size)
            } else if self.b.avail_u {
                self.above_tx_width(r, c)
            } else {
                0
            };
            let left_h = if self.b.avail_l && self.mi_at(r, c - 1).is_inter {
                block_height(self.mi_at(r, c - 1).mi_size)
            } else if self.b.avail_l {
                self.left_tx_height(r, c)
            } else {
                0
            };
            let ctx = usize::from(above_w >= max_w) + usize::from(left_h >= max_h);
            let depth = match max_depth {
                4 => sd.symbol(&mut cdf.tx_64x64[ctx]),
                3 => sd.symbol(&mut cdf.tx_32x32[ctx]),
                2 => sd.symbol(&mut cdf.tx_16x16[ctx]),
                _ => sd.symbol(&mut cdf.tx_8x8[ctx]),
            };
            for _ in 0..depth {
                self.b.tx_size = SPLIT_TX_SIZE[self.b.tx_size as usize];
            }
        }
    }

    // ----- Residual -----------------------------------------------------

    fn residual(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs) -> Result<(), ImageError> {
        let sb_mask = if self.seq.use_128x128_superblock { 31 } else { 15 };
        let _ = sb_mask;
        let bw = block_width(self.b.mi_size);
        let bh = block_height(self.b.mi_size);
        let width_chunks = (bw >> 6).max(1);
        let height_chunks = (bh >> 6).max(1);
        let mi_size_chunk = if width_chunks > 1 || height_chunks > 1 { BLOCK_64X64 } else { self.b.mi_size };
        let planes = if self.b.has_chroma { 3 } else { 1 };
        for chunk_y in 0..height_chunks {
            for chunk_x in 0..width_chunks {
                let mi_row_chunk = self.b.mi_row + (chunk_y << 4);
                let mi_col_chunk = self.b.mi_col + (chunk_x << 4);
                for plane in 0..planes {
                    let tx_sz = if self.b.lossless { TX_4X4 } else { self.get_tx_size(plane, self.b.tx_size) };
                    let step_x = TX_WIDTH[tx_sz as usize] as usize >> 2;
                    let step_y = TX_HEIGHT[tx_sz as usize] as usize >> 2;
                    let plane_sz = self.residual_size(mi_size_chunk, plane);
                    let num4x4_w = NUM_4X4_BLOCKS_WIDE[plane_sz as usize] as usize;
                    let num4x4_h = NUM_4X4_BLOCKS_HIGH[plane_sz as usize] as usize;
                    let (sx, sy) = self.sub(plane);
                    if self.b.is_inter && !self.b.lossless && plane == 0 {
                        let base_x = (mi_col_chunk >> sx) * 4;
                        let base_y = (mi_row_chunk >> sy) * 4;
                        self.transform_tree(sd, cdf, base_x, base_y, num4x4_w * 4, num4x4_h * 4)?;
                    } else {
                        let base_x_block = (self.b.mi_col >> sx) * 4;
                        let base_y_block = (self.b.mi_row >> sy) * 4;
                        let mut y = 0;
                        while y < num4x4_h {
                            let mut x = 0;
                            while x < num4x4_w {
                                self.transform_block(
                                    sd,
                                    cdf,
                                    plane,
                                    base_x_block,
                                    base_y_block,
                                    tx_sz,
                                    x + ((chunk_x << 4) >> sx),
                                    y + ((chunk_y << 4) >> sy),
                                )?;
                                x += step_x;
                            }
                            y += step_y;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn get_tx_size(&self, plane: usize, tx_sz: u8) -> u8 {
        if plane == 0 {
            return tx_sz;
        }
        let uv_tx = MAX_TX_SIZE_RECT[self.residual_size(self.b.mi_size, plane) as usize];
        let (w, h) = (TX_WIDTH[uv_tx as usize], TX_HEIGHT[uv_tx as usize]);
        if w == 64 || h == 64 {
            if w == 16 {
                return TX_16X32;
            }
            if h == 16 {
                return TX_32X16;
            }
            return TX_32X32;
        }
        uv_tx
    }

    fn transform_tree(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, x: usize, y: usize, w: usize, h: usize) -> Result<(), ImageError> {
        if x >= self.hdr.mi_cols * 4 || y >= self.hdr.mi_rows * 4 {
            return Ok(());
        }
        let luma_tx = self.mi_at(y >> 2, x >> 2).inter_tx_size;
        let lw = TX_WIDTH[luma_tx as usize] as usize;
        let lh = TX_HEIGHT[luma_tx as usize] as usize;
        if w <= lw && h <= lh {
            let tx_sz = find_tx_size(w, h);
            self.transform_block(sd, cdf, 0, x, y, tx_sz, 0, 0)?;
        } else if w > h {
            self.transform_tree(sd, cdf, x, y, w / 2, h)?;
            self.transform_tree(sd, cdf, x + w / 2, y, w / 2, h)?;
        } else if w < h {
            self.transform_tree(sd, cdf, x, y, w, h / 2)?;
            self.transform_tree(sd, cdf, x, y + h / 2, w, h / 2)?;
        } else {
            self.transform_tree(sd, cdf, x, y, w / 2, h / 2)?;
            self.transform_tree(sd, cdf, x + w / 2, y, w / 2, h / 2)?;
            self.transform_tree(sd, cdf, x, y + h / 2, w / 2, h / 2)?;
            self.transform_tree(sd, cdf, x + w / 2, y + h / 2, w / 2, h / 2)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_block(
        &mut self,
        sd: &mut SymbolDecoder,
        cdf: &mut Cdfs,
        plane: usize,
        base_x: usize,
        base_y: usize,
        tx_sz: u8,
        x: usize,
        y: usize,
    ) -> Result<(), ImageError> {
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = self.sub(plane);
        let row = (start_y << sy) >> 2;
        let col = (start_x << sx) >> 2;
        let sb_mask = if self.seq.use_128x128_superblock { 31 } else { 15 };
        let sub_row = ((row & sb_mask) >> sy) as isize;
        let sub_col = ((col & sb_mask) >> sx) as isize;
        let step_x = TX_WIDTH[tx_sz as usize] as usize >> 2;
        let step_y = TX_HEIGHT[tx_sz as usize] as usize >> 2;
        let max_x = (self.hdr.mi_cols * 4) >> sx;
        let max_y = (self.hdr.mi_rows * 4) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return Ok(());
        }
        if !self.b.is_inter {
            let palette = if plane == 0 { self.b.palette_size_y } else { self.b.palette_size_uv };
            if palette > 0 {
                super::predict::predict_palette(self, plane, start_x, start_y, x, y, tx_sz);
            } else {
                let is_cfl = plane > 0 && self.b.uv_mode == UV_CFL_PRED;
                let mode = if plane == 0 {
                    self.b.y_mode
                } else if is_cfl {
                    DC_PRED
                } else {
                    self.b.uv_mode
                };
                let log2w = TX_WIDTH_LOG2[tx_sz as usize] as usize;
                let log2h = TX_HEIGHT_LOG2[tx_sz as usize] as usize;
                let have_left = (if plane == 0 { self.b.avail_l } else { self.b.avail_l_chroma }) || x > 0;
                let have_above = (if plane == 0 { self.b.avail_u } else { self.b.avail_u_chroma }) || y > 0;
                let have_above_right = self.block_decoded(plane, sub_row - 1, sub_col + step_x as isize);
                let have_below_left = self.block_decoded(plane, sub_row + step_y as isize, sub_col - 1);
                super::predict::predict_intra(
                    self,
                    plane,
                    start_x,
                    start_y,
                    have_left,
                    have_above,
                    have_above_right,
                    have_below_left,
                    mode,
                    log2w,
                    log2h,
                );
                if is_cfl {
                    super::predict::predict_cfl(self, plane, start_x, start_y, tx_sz);
                }
            }
            if plane == 0 {
                self.b.max_luma_w = start_x + step_x * 4;
                self.b.max_luma_h = start_y + step_y * 4;
            }
        }
        if !self.b.skip {
            let eob = self.coeffs(sd, cdf, plane, start_x, start_y, tx_sz)?;
            if eob > 0 {
                self.reconstruct(plane, start_x, start_y, tx_sz, eob);
            }
        }
        let lf_rows = (self.hdr.mi_rows >> sy) + 1;
        for i in 0..step_y {
            for j in 0..step_x {
                let (ry, cx) = ((row >> sy) + i, (col >> sx) + j);
                if ry < lf_rows && cx < self.lf_stride[plane] {
                    self.lf_tx_sizes[plane][ry * self.lf_stride[plane] + cx] = tx_sz;
                }
                let (by, bx) = ((sub_row + 1) as usize + i, (sub_col + 1) as usize + j);
                if by < 36 && bx < 36 {
                    self.block_decoded[plane][by][bx] = true;
                }
            }
        }
        Ok(())
    }

    // ----- Coefficients (5.11.39) ---------------------------------------

    fn get_tx_set(&self, tx_sz: u8) -> usize {
        let sqr = TX_SIZE_SQR[tx_sz as usize];
        let sqr_up = TX_SIZE_SQR_UP[tx_sz as usize];
        if sqr_up > TX_32X32 {
            return 0;
        }
        if self.b.is_inter {
            if self.hdr.reduced_tx_set || sqr_up == TX_32X32 {
                3
            } else if sqr == 2 {
                2
            } else {
                1
            }
        } else if sqr_up == TX_32X32 {
            0
        } else if self.hdr.reduced_tx_set || sqr == 2 {
            2
        } else {
            1
        }
    }

    fn compute_tx_type(&self, plane: usize, tx_sz: u8, block_x: usize, block_y: usize) -> u8 {
        let sqr_up = TX_SIZE_SQR_UP[tx_sz as usize];
        if self.b.lossless || sqr_up > TX_32X32 {
            return DCT_DCT;
        }
        let set = self.get_tx_set(tx_sz);
        if plane == 0 {
            return self.tx_type_at(block_y, block_x);
        }
        let tx_type = if self.b.is_inter {
            let x4 = self.b.mi_col.max(block_x << self.seq.subsampling_x);
            let y4 = self.b.mi_row.max(block_y << self.seq.subsampling_y);
            self.tx_type_at(y4, x4)
        } else {
            MODE_TO_TXFM[self.b.uv_mode as usize]
        };
        let in_set = if self.b.is_inter {
            TX_TYPE_IN_SET_INTER[set][tx_type as usize]
        } else {
            TX_TYPE_IN_SET_INTRA[set][tx_type as usize]
        };
        if in_set == 0 { DCT_DCT } else { tx_type }
    }

    fn tx_type_at(&self, y4: usize, x4: usize) -> u8 {
        if y4 < self.hdr.mi_rows && x4 < self.hdr.mi_cols { self.mi_at(y4, x4).tx_type } else { DCT_DCT }
    }

    fn transform_type(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, x4: usize, y4: usize, tx_sz: u8) {
        let set = self.get_tx_set(tx_sz);
        let qidx = if self.hdr.segmentation_enabled {
            self.hdr.qindex(true, self.b.segment_id as usize, self.current_q_index)
        } else {
            self.hdr.base_q_idx
        };
        let sqr = TX_SIZE_SQR[tx_sz as usize] as usize;
        let tx_type = if set > 0 && qidx > 0 {
            if self.b.is_inter {
                match set {
                    1 => TX_TYPE_INTER_INV_SET1[sd.symbol(&mut cdf.inter_tx_set1[sqr.min(1)])],
                    2 => TX_TYPE_INTER_INV_SET2[sd.symbol(&mut cdf.inter_tx_set2)],
                    _ => TX_TYPE_INTER_INV_SET3[sd.symbol(&mut cdf.inter_tx_set3[sqr.min(3)])],
                }
            } else {
                let intra_dir = if self.b.use_filter_intra {
                    FILTER_INTRA_MODE_TO_INTRA_DIR[self.b.filter_intra_mode as usize]
                } else {
                    self.b.y_mode
                } as usize;
                if set == 1 {
                    TX_TYPE_INTRA_INV_SET1[sd.symbol(&mut cdf.intra_tx_set1[sqr.min(1)][intra_dir])]
                } else {
                    TX_TYPE_INTRA_INV_SET2[sd.symbol(&mut cdf.intra_tx_set2[sqr.min(2)][intra_dir])]
                }
            }
        } else {
            DCT_DCT
        };
        self.set_tx_types(x4, y4, tx_sz, tx_type);
    }

    fn set_tx_types(&mut self, x4: usize, y4: usize, tx_sz: u8, tx_type: u8) {
        let w4 = TX_WIDTH[tx_sz as usize] as usize >> 2;
        let h4 = TX_HEIGHT[tx_sz as usize] as usize >> 2;
        for j in 0..h4 {
            for i in 0..w4 {
                if y4 + j < self.hdr.mi_rows && x4 + i < self.hdr.mi_cols {
                    self.mi[(y4 + j) * self.mi_stride + x4 + i].tx_type = tx_type;
                }
            }
        }
    }

    fn coeffs(&mut self, sd: &mut SymbolDecoder, cdf: &mut Cdfs, plane: usize, start_x: usize, start_y: usize, tx_sz: u8) -> Result<usize, ImageError> {
        let t = tx_sz as usize;
        let x4 = start_x >> 2;
        let y4 = start_y >> 2;
        let w4 = TX_WIDTH[t] as usize >> 2;
        let h4 = TX_HEIGHT[t] as usize >> 2;
        let tx_sz_ctx = ((TX_SIZE_SQR[t] + TX_SIZE_SQR_UP[t] + 1) >> 1) as usize;
        let ptype = usize::from(plane > 0);
        let (sx, sy) = self.sub(plane);
        let max_x4 = self.hdr.mi_cols >> sx;
        let max_y4 = self.hdr.mi_rows >> sy;
        // all_zero
        let ctx = {
            let w = TX_WIDTH[t] as usize;
            let h = TX_HEIGHT[t] as usize;
            let bsize = self.residual_size(self.b.mi_size, plane);
            let bw = block_width(bsize);
            let bh = block_height(bsize);
            if plane == 0 {
                let mut top = 0u8;
                let mut left = 0u8;
                for k in 0..w4 {
                    if x4 + k < max_x4 {
                        top = top.max(self.above_level[plane][x4 + k]);
                    }
                }
                for k in 0..h4 {
                    if y4 + k < max_y4 {
                        left = left.max(self.left_level[plane][y4 + k]);
                    }
                }
                if bw == w && bh == h {
                    0
                } else if top == 0 && left == 0 {
                    1
                } else if top == 0 || left == 0 {
                    2 + usize::from(top.max(left) > 3)
                } else if top.max(left) <= 3 {
                    4
                } else if top.min(left) <= 3 {
                    5
                } else {
                    6
                }
            } else {
                let mut above = 0u8;
                let mut left = 0u8;
                for i in 0..w4 {
                    if x4 + i < max_x4 {
                        above |= self.above_level[plane][x4 + i] | self.above_dc[plane][x4 + i];
                    }
                }
                for i in 0..h4 {
                    if y4 + i < max_y4 {
                        left |= self.left_level[plane][y4 + i] | self.left_dc[plane][y4 + i];
                    }
                }
                let mut ctx = usize::from(above != 0) + usize::from(left != 0) + 7;
                if bw * bh > w * h {
                    ctx += 3;
                }
                ctx
            }
        };
        let all_zero = sd.symbol(&mut cdf.txb_skip[tx_sz_ctx][ctx]) == 1;
        let mut eob = 0usize;
        let mut cul_level = 0u32;
        let mut dc_category = 0u8;
        if all_zero {
            if plane == 0 {
                self.set_tx_types(x4, y4, tx_sz, DCT_DCT);
            }
        } else {
            if plane == 0 {
                self.transform_type(sd, cdf, x4, y4, tx_sz);
            }
            self.plane_tx_type = self.compute_tx_type(plane, tx_sz, x4, y4);
            self.stats.tx_types[self.plane_tx_type as usize & 15] += 1;
            self.stats.tx_sizes[tx_sz as usize] += 1;
            let tx_type = self.plane_tx_type;
            let tx_class = tx_class(tx_type);
            let scan = get_scan(tx_sz, tx_type);
            let eob_multisize = (TX_WIDTH_LOG2[t].min(5) + TX_HEIGHT_LOG2[t].min(5) - 4) as usize;
            let c2d = usize::from(tx_class != 0);
            let eob_pt = 1 + match eob_multisize {
                0 => sd.symbol(&mut cdf.eob_pt_16[ptype][c2d]),
                1 => sd.symbol(&mut cdf.eob_pt_32[ptype][c2d]),
                2 => sd.symbol(&mut cdf.eob_pt_64[ptype][c2d]),
                3 => sd.symbol(&mut cdf.eob_pt_128[ptype][c2d]),
                4 => sd.symbol(&mut cdf.eob_pt_256[ptype][c2d]),
                5 => sd.symbol(&mut cdf.eob_pt_512[ptype]),
                _ => sd.symbol(&mut cdf.eob_pt_1024[ptype]),
            };
            eob = if eob_pt < 2 { eob_pt } else { (1 << (eob_pt - 2)) + 1 };
            let eob_shift = eob_pt as i32 - 3;
            if eob_shift >= 0 {
                if sd.symbol(&mut cdf.eob_extra[tx_sz_ctx][ptype][eob_pt - 3]) == 1 {
                    eob += 1 << eob_shift;
                }
                for i in 1..(eob_pt as i32 - 2).max(0) {
                    let shift = (eob_pt as i32 - 2).max(0) - 1 - i;
                    if sd.literal(1) == 1 {
                        eob += 1 << shift;
                    }
                }
            }
            let eob_max = scan.len();
            if eob > eob_max {
                return Err(ImageError::Invalid("AV1 end of block"));
            }
            let adj = ADJUSTED_TX_SIZE[t] as usize;
            let bwl = TX_WIDTH_LOG2[adj] as usize;
            let width = 1usize << bwl;
            let height = TX_HEIGHT[adj] as usize;
            let quant = &mut self.quant;
            for c in (0..eob).rev() {
                let pos = scan[c] as usize;
                let mut level = if c == eob - 1 {
                    let ctx = if c == 0 {
                        0
                    } else if c <= (height << bwl) / 8 {
                        1
                    } else if c <= (height << bwl) / 4 {
                        2
                    } else {
                        3
                    };
                    sd.symbol(&mut cdf.coeff_base_eob[tx_sz_ctx][ptype][ctx]) as i32 + 1
                } else {
                    let ctx = coeff_base_ctx(quant, tx_sz, tx_class, bwl, width, height, pos);
                    sd.symbol(&mut cdf.coeff_base[tx_sz_ctx][ptype][ctx]) as i32
                };
                if level > 2 {
                    let ctx = coeff_br_ctx(quant, tx_class, bwl, height, pos);
                    let br_cdf = &mut cdf.coeff_br[tx_sz_ctx.min(3)][ptype][ctx];
                    for _ in 0..4 {
                        let br = sd.symbol(br_cdf) as i32;
                        level += br;
                        if br < 3 {
                            break;
                        }
                    }
                }
                quant[pos] = level;
            }
            for c in 0..eob {
                let pos = scan[c] as usize;
                let mut sign = false;
                if quant[pos] != 0 {
                    if c == 0 {
                        let mut dc_sign = 0i32;
                        for k in 0..w4 {
                            if x4 + k < max_x4 {
                                match self.above_dc[plane][x4 + k] {
                                    1 => dc_sign -= 1,
                                    2 => dc_sign += 1,
                                    _ => {}
                                }
                            }
                        }
                        for k in 0..h4 {
                            if y4 + k < max_y4 {
                                match self.left_dc[plane][y4 + k] {
                                    1 => dc_sign -= 1,
                                    2 => dc_sign += 1,
                                    _ => {}
                                }
                            }
                        }
                        let ctx = if dc_sign < 0 {
                            1
                        } else if dc_sign > 0 {
                            2
                        } else {
                            0
                        };
                        sign = sd.symbol(&mut cdf.dc_sign[ptype][ctx]) == 1;
                    } else {
                        sign = sd.literal(1) == 1;
                    }
                }
                let mut v = quant[pos];
                if v > 14 {
                    let mut length = 0;
                    loop {
                        length += 1;
                        if sd.literal(1) == 1 {
                            break;
                        }
                        if length > 32 {
                            for c in 0..eob {
                                quant[scan[c] as usize] = 0;
                            }
                            return Err(ImageError::Invalid("AV1 coefficient"));
                        }
                    }
                    let mut x = 1i64;
                    for _ in 0..length - 1 {
                        x = (x << 1) | i64::from(sd.literal(1));
                    }
                    v = (x + 14).min(i64::from(i32::MAX)) as i32;
                }
                if pos == 0 && v > 0 {
                    dc_category = if sign { 1 } else { 2 };
                }
                v &= 0xFFFFF;
                cul_level += v as u32;
                quant[pos] = if sign { -v } else { v };
            }
            cul_level = cul_level.min(63);
        }
        for i in 0..w4 {
            if let Some(a) = self.above_level[plane].get_mut(x4 + i) {
                *a = cul_level as u8;
                self.above_dc[plane][x4 + i] = dc_category;
            }
        }
        for i in 0..h4 {
            if let Some(l) = self.left_level[plane].get_mut(y4 + i) {
                *l = cul_level as u8;
                self.left_dc[plane][y4 + i] = dc_category;
            }
        }
        Ok(eob)
    }

    /// Dequantisation and the inverse transform (7.12.3), added to the
    /// prediction. Leaves Quant zero again.
    fn reconstruct(&mut self, plane: usize, x: usize, y: usize, tx_sz: u8, eob: usize) {
        let t = tx_sz as usize;
        let seg = self.b.segment_id as usize;
        let qindex = self.hdr.qindex(false, seg, self.current_q_index);
        let bd_idx = ((self.seq.bit_depth - 8) >> 1) as usize;
        let (dc_delta, ac_delta) = match plane {
            0 => (self.hdr.delta_q_y_dc, 0),
            1 => (self.hdr.delta_q_u_dc, self.hdr.delta_q_u_ac),
            _ => (self.hdr.delta_q_v_dc, self.hdr.delta_q_v_ac),
        };
        let dc_q = i64::from(DC_QLOOKUP[bd_idx][(qindex + dc_delta).clamp(0, 255) as usize]);
        let ac_q = i64::from(AC_QLOOKUP[bd_idx][(qindex + ac_delta).clamp(0, 255) as usize]);
        let dq_denom: i64 = match tx_sz {
            3 | 9 | 10 | 17 | 18 => 2,
            4 | 11 | 12 => 4,
            _ => 1,
        };
        let log2w = TX_WIDTH_LOG2[t] as usize;
        let log2h = TX_HEIGHT_LOG2[t] as usize;
        let tw = (1usize << log2w).min(32);
        let th = (1usize << log2h).min(32);
        let tx_type = self.plane_tx_type;
        let qm_level = self.hdr.seg_qm_level[plane][seg];
        let use_qm = self.hdr.using_qmatrix && tx_type < IDTX && qm_level < 15 && !self.b.lossless;
        let bd = self.seq.bit_depth;
        let max = (1i64 << (7 + bd)) - 1;
        let min = -(1i64 << (7 + bd));
        // Dequant into a tw x th coefficient block (the rest is zero).
        let mut coefs = [0i32; 1024];
        let scan = get_scan(tx_sz, tx_type);
        for &pos in &scan[..eob] {
            let pos = pos as usize;
            let qv = self.quant[pos];
            self.quant[pos] = 0;
            if qv == 0 {
                continue;
            }
            let (i, j) = (pos / tw, pos % tw);
            let _ = th;
            let mut q = if pos == 0 { dc_q } else { ac_q };
            if use_qm {
                let m = QUANTIZER_MATRIX[qm_level as usize][usize::from(plane > 0)][QM_OFFSET[t] as usize + i * tw + j];
                q = (q * i64::from(m) + 16) >> 5;
            }
            let dq = i64::from(qv) * q;
            let dq = if dq < 0 { -((-dq) & 0xFFFFFF) / dq_denom } else { (dq & 0xFFFFFF) / dq_denom };
            coefs[pos] = dq.clamp(min, max) as i32;
        }
        let lossless = self.b.lossless;
        super::transform::inverse_transform_2d(&coefs, tw, tx_sz, tx_type, lossless, bd, &mut self.residual);
        let w = 1usize << log2w;
        let h = 1usize << log2h;
        let flip_ud = matches!(tx_type, 4 | 8 | 14 | 6);
        let flip_lr = matches!(tx_type, 5 | 7 | 15 | 6);
        let pixel_max = (1i32 << bd) - 1;
        let p = &mut self.planes[plane];
        for i in 0..h {
            let yy = if flip_ud { h - i - 1 } else { i };
            let row = &mut p.data[(y + yy) * p.stride + x..(y + yy) * p.stride + x + w];
            for j in 0..w {
                let xx = if flip_lr { w - j - 1 } else { j };
                let v = i32::from(row[xx]) + self.residual[i * w + j];
                row[xx] = v.clamp(0, pixel_max) as u16;
            }
        }
    }
}

pub(crate) fn is_directional(mode: u8) -> bool {
    (V_PRED..=D67_PRED).contains(&mode)
}

fn neg_deinterleave(diff: i32, r: i32, max: i32) -> i32 {
    if r == 0 {
        return diff;
    }
    if r >= max - 1 {
        return max - diff - 1;
    }
    if 2 * r < max {
        if diff <= 2 * r {
            if diff & 1 != 0 {
                return r + ((diff + 1) >> 1);
            } else {
                return r - (diff >> 1);
            }
        }
        diff
    } else {
        if diff <= 2 * (max - r - 1) {
            if diff & 1 != 0 {
                return r + ((diff + 1) >> 1);
            } else {
                return r - (diff >> 1);
            }
        }
        max - (diff + 1)
    }
}

/// A one-off boolean read through a constructed CDF (split_or_horz and
/// split_or_vert); like read_bool, the CDF is not kept.
fn read_bool_cdf(sd: &mut SymbolDecoder, cdf: &mut [u16; 3]) -> bool {
    let save = sd.disable_update;
    sd.disable_update = true;
    let v = sd.symbol(cdf) == 1;
    sd.disable_update = save;
    v
}

pub(crate) fn find_tx_size(w: usize, h: usize) -> u8 {
    for t in 0..19 {
        if TX_WIDTH[t] as usize == w && TX_HEIGHT[t] as usize == h {
            return t as u8;
        }
    }
    TX_4X4
}

fn ceil_log2(x: u32) -> u32 {
    if x < 2 { 0 } else { 32 - (x - 1).leading_zeros() }
}

fn read_palette_colors(sd: &mut SymbolDecoder, cache: &[u16], n: usize, bit_depth: u32, is_y: bool) -> [u16; 8] {
    let mut colors = [0u16; 8];
    let mut idx = 0;
    let mut i = 0;
    while i < cache.len() && idx < n {
        if sd.literal(1) == 1 {
            colors[idx] = cache[i];
            idx += 1;
        }
        i += 1;
    }
    let max = (1i32 << bit_depth) - 1;
    if idx < n {
        colors[idx] = sd.literal(bit_depth) as u16;
        idx += 1;
    }
    let mut bits = 0;
    if idx < n {
        let min_bits = bit_depth - 3;
        bits = min_bits + sd.literal(2);
    }
    while idx < n {
        let mut delta = sd.literal(bits) as i32;
        if is_y {
            delta += 1;
        }
        let v = (i32::from(colors[idx - 1]) + delta).clamp(0, max);
        colors[idx] = v as u16;
        let range = (1i32 << bit_depth) - v - i32::from(is_y);
        bits = bits.min(ceil_log2(range.max(0) as u32));
        idx += 1;
    }
    colors[..n].sort_unstable();
    colors
}

#[allow(clippy::too_many_arguments)]
fn read_color_map(
    sd: &mut SymbolDecoder,
    cdf: &mut Cdfs,
    map: &mut [u8],
    n: usize,
    bw: usize,
    bh: usize,
    on_w: usize,
    on_h: usize,
    is_y: bool,
) {
    const S: usize = 64;
    map[0] = sd.ns(n as u32) as u8;
    for i in 1..on_h + on_w - 1 {
        let j_max = i.min(on_w - 1);
        let j_min = (i + 1).saturating_sub(on_h);
        let mut j = j_max as isize;
        while j >= j_min as isize {
            let (r, c) = (i - j as usize, j as usize);
            // get_palette_color_context( )
            let mut scores = [0u32; 8];
            let mut order = [0u8, 1, 2, 3, 4, 5, 6, 7];
            if c > 0 {
                scores[map[r * S + c - 1] as usize] += 2;
            }
            if r > 0 && c > 0 {
                scores[map[(r - 1) * S + c - 1] as usize] += 1;
            }
            if r > 0 {
                scores[map[(r - 1) * S + c] as usize] += 2;
            }
            for i in 0..3 {
                let mut max_score = scores[i];
                let mut max_idx = i;
                for (j, &s) in scores.iter().enumerate().take(n).skip(i + 1) {
                    if s > max_score {
                        max_score = s;
                        max_idx = j;
                    }
                }
                if max_idx != i {
                    let max_score = scores[max_idx];
                    let max_order = order[max_idx];
                    for k in (i + 1..=max_idx).rev() {
                        scores[k] = scores[k - 1];
                        order[k] = order[k - 1];
                    }
                    scores[i] = max_score;
                    order[i] = max_order;
                }
            }
            let hash = scores[0] + scores[1] * 2 + scores[2] * 2;
            let ctx = PALETTE_COLOR_CONTEXT[(hash as usize).min(8)].max(0) as usize;
            let idx = match (n, is_y) {
                (2, true) => sd.symbol(&mut cdf.palette_2_y[ctx]),
                (3, true) => sd.symbol(&mut cdf.palette_3_y[ctx]),
                (4, true) => sd.symbol(&mut cdf.palette_4_y[ctx]),
                (5, true) => sd.symbol(&mut cdf.palette_5_y[ctx]),
                (6, true) => sd.symbol(&mut cdf.palette_6_y[ctx]),
                (7, true) => sd.symbol(&mut cdf.palette_7_y[ctx]),
                (_, true) => sd.symbol(&mut cdf.palette_8_y[ctx]),
                (2, false) => sd.symbol(&mut cdf.palette_2_uv[ctx]),
                (3, false) => sd.symbol(&mut cdf.palette_3_uv[ctx]),
                (4, false) => sd.symbol(&mut cdf.palette_4_uv[ctx]),
                (5, false) => sd.symbol(&mut cdf.palette_5_uv[ctx]),
                (6, false) => sd.symbol(&mut cdf.palette_6_uv[ctx]),
                (7, false) => sd.symbol(&mut cdf.palette_7_uv[ctx]),
                (_, false) => sd.symbol(&mut cdf.palette_8_uv[ctx]),
            };
            map[r * S + c] = order[idx];
            j -= 1;
        }
    }
    for i in 0..on_h {
        for j in on_w..bw {
            map[i * S + j] = map[i * S + on_w - 1];
        }
    }
    for i in on_h..bh {
        for j in 0..bw {
            map[i * S + j] = map[(on_h - 1) * S + j];
        }
    }
}

fn decode_signed_subexp_with_ref_bool(sd: &mut SymbolDecoder, low: i32, high: i32, k: u32, r: i32) -> i32 {
    let x = decode_unsigned_subexp_with_ref_bool(sd, high - low, k, r - low);
    x + low
}

fn decode_unsigned_subexp_with_ref_bool(sd: &mut SymbolDecoder, mx: i32, k: u32, r: i32) -> i32 {
    let v = decode_subexp_bool(sd, mx, k);
    if (r << 1) <= mx { inverse_recenter(r, v) } else { mx - 1 - inverse_recenter(mx - 1 - r, v) }
}

fn decode_subexp_bool(sd: &mut SymbolDecoder, num_syms: i32, k: u32) -> i32 {
    let mut i = 0;
    let mut mk = 0;
    loop {
        let b2 = if i != 0 { k + i - 1 } else { k };
        let a = 1 << b2;
        if num_syms <= mk + 3 * a {
            return sd.ns((num_syms - mk).max(0) as u32) as i32 + mk;
        } else if sd.literal(1) != 0 {
            i += 1;
            mk += a;
            if i > 24 {
                return mk;
            }
        } else {
            return sd.literal(b2) as i32 + mk;
        }
    }
}

fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 != 0 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

/// get_tx_class( txType ): 0 2D, 1 horizontal, 2 vertical.
pub(crate) fn tx_class(t: u8) -> u8 {
    match t {
        V_DCT | V_ADST | V_FLIPADST => 2,
        H_DCT | H_ADST | H_FLIPADST => 1,
        _ => 0,
    }
}

/// get_scan( txSz ) for the plane's transform type.
pub(crate) fn get_scan(tx_sz: u8, tx_type: u8) -> &'static [u16] {
    if tx_sz == TX_16X64 {
        return &DEFAULT_SCAN_16X32;
    }
    if tx_sz == TX_64X16 {
        return &DEFAULT_SCAN_32X16;
    }
    if TX_SIZE_SQR_UP[tx_sz as usize] == TX_64X64 {
        return &DEFAULT_SCAN_32X32;
    }
    // mrow for V_* (vertical class), mcol for H_* (horizontal class).
    let class = if tx_type == IDTX { 0 } else { tx_class(tx_type) };
    match (tx_sz, class) {
        (0, 2) => &MROW_SCAN_4X4,
        (0, 1) => &MCOL_SCAN_4X4,
        (0, _) => &DEFAULT_SCAN_4X4,
        (1, 2) => &MROW_SCAN_8X8,
        (1, 1) => &MCOL_SCAN_8X8,
        (1, _) => &DEFAULT_SCAN_8X8,
        (2, 2) => &MROW_SCAN_16X16,
        (2, 1) => &MCOL_SCAN_16X16,
        (2, _) => &DEFAULT_SCAN_16X16,
        (5, 2) => &MROW_SCAN_4X8,
        (5, 1) => &MCOL_SCAN_4X8,
        (5, _) => &DEFAULT_SCAN_4X8,
        (6, 2) => &MROW_SCAN_8X4,
        (6, 1) => &MCOL_SCAN_8X4,
        (6, _) => &DEFAULT_SCAN_8X4,
        (7, 2) => &MROW_SCAN_8X16,
        (7, 1) => &MCOL_SCAN_8X16,
        (7, _) => &DEFAULT_SCAN_8X16,
        (8, 2) => &MROW_SCAN_16X8,
        (8, 1) => &MCOL_SCAN_16X8,
        (8, _) => &DEFAULT_SCAN_16X8,
        (9, _) => &DEFAULT_SCAN_16X32,
        (10, _) => &DEFAULT_SCAN_32X16,
        (13, 2) => &MROW_SCAN_4X16,
        (13, 1) => &MCOL_SCAN_4X16,
        (13, _) => &DEFAULT_SCAN_4X16,
        (14, 2) => &MROW_SCAN_16X4,
        (14, 1) => &MCOL_SCAN_16X4,
        (14, _) => &DEFAULT_SCAN_16X4,
        (15, _) => &DEFAULT_SCAN_8X32,
        (16, _) => &DEFAULT_SCAN_32X8,
        _ => &DEFAULT_SCAN_32X32,
    }
}

/// get_coeff_base_ctx( ) for a coefficient that is not the last one.
#[inline]
fn coeff_base_ctx(quant: &[i32], tx_sz: u8, tx_class: u8, bwl: usize, width: usize, height: usize, pos: usize) -> usize {
    let row = pos >> bwl;
    let col = pos - (row << bwl);
    let mut mag = 0i32;
    let offsets = &SIG_REF_DIFF_OFFSET[tx_class as usize];
    for o in offsets {
        let ref_row = row + o[0] as usize;
        let ref_col = col + o[1] as usize;
        if ref_row < height && ref_col < width {
            mag += quant[(ref_row << bwl) + ref_col].abs().min(3);
        }
    }
    let ctx = ((mag + 1) >> 1).min(4) as usize;
    if tx_class == 0 {
        if row == 0 && col == 0 {
            return 0;
        }
        return ctx + COEFF_BASE_CTX_OFFSET[tx_sz as usize][row.min(4)][col.min(4)] as usize;
    }
    let idx = if tx_class == 2 { row } else { col };
    ctx + COEFF_BASE_POS_CTX_OFFSET[idx.min(2)] as usize
}

#[inline]
fn coeff_br_ctx(quant: &[i32], tx_class: u8, bwl: usize, txh: usize, pos: usize) -> usize {
    let row = pos >> bwl;
    let col = pos - (row << bwl);
    let txw = 1usize << bwl;
    let mut mag = 0i32;
    for o in &MAG_REF_OFFSET_WITH_TX_CLASS[tx_class as usize] {
        let ref_row = row + o[0] as usize;
        let ref_col = col + o[1] as usize;
        if ref_row < txh && ref_col < txw {
            mag += quant[ref_row * txw + ref_col].min(15);
        }
    }
    let mag = ((mag + 1) >> 1).min(6) as usize;
    if pos == 0 {
        mag
    } else if tx_class == 0 {
        if row < 2 && col < 2 { mag + 7 } else { mag + 14 }
    } else if tx_class == 1 {
        if col == 0 { mag + 7 } else { mag + 14 }
    } else if row == 0 {
        mag + 7
    } else {
        mag + 14
    }
}
