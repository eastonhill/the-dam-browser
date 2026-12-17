//! Sequence and picture parameter sets (H.265 7.3.2.2, 7.3.2.3), with the
//! range extensions (7.3.2.2.2, 7.3.2.3.2), VUI (E.2.1) as far as needed
//! and scaling lists (7.3.4, 7.4.5).

use super::bits::BitReader;
use crate::ImageError;

const BAD: ImageError = ImageError::Invalid("HEVC parameter set");

/// ScalingFactor (7.4.5): `[sizeId][matrixId]`, `n * n` values in rows
/// (`[y * n + x]`), n = 4 << sizeId.
#[derive(Clone, Debug)]
pub(super) struct ScalingFactors {
    pub m: [[Vec<u8>; 6]; 4],
}

#[derive(Clone, Debug)]
pub(super) struct Sps {
    pub id: u32,
    /// ChromaArrayType: 0 mono, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub chroma_array_type: u32,
    pub sub_width: u32,
    pub sub_height: u32,
    pub width: u32,
    pub height: u32,
    /// Conformance window in luma samples: left, right, top, bottom.
    pub conf_win: [u32; 4],
    pub bit_depth_y: u32,
    pub bit_depth_c: u32,
    pub log2_max_poc_lsb: u32,
    pub min_cb_log2: u32,
    pub ctb_log2: u32,
    pub min_tb_log2: u32,
    pub max_tb_log2: u32,
    pub max_transform_hierarchy_depth_intra: u32,
    pub scaling_list_enabled: bool,
    /// The SPS lists (explicit or default) when scaling lists are enabled.
    pub scaling: Option<Box<ScalingFactors>>,
    pub sao_enabled: bool,
    pub pcm_enabled: bool,
    pub pcm_bit_depth_y: u32,
    pub pcm_bit_depth_c: u32,
    pub pcm_min_log2: u32,
    pub pcm_max_log2: u32,
    pub pcm_loop_filter_disabled: bool,
    pub num_short_term_ref_pic_sets: u32,
    /// NumDeltaPocs of each SPS short-term RPS (needed to parse slice RPSs).
    pub st_rps_num_delta_pocs: Vec<u32>,
    pub long_term_ref_pics_present: bool,
    pub num_long_term_ref_pics_sps: u32,
    pub temporal_mvp_enabled: bool,
    pub strong_intra_smoothing: bool,
    pub colour: Option<(u8, u8, u8, bool)>,
    // Range extension.
    pub transform_skip_rotation: bool,
    pub transform_skip_context: bool,
    pub implicit_rdpcm: bool,
    pub explicit_rdpcm: bool,
    pub extended_precision: bool,
    pub intra_smoothing_disabled: bool,
    pub high_precision_offsets: bool,
    pub persistent_rice_adaptation: bool,
    pub cabac_bypass_alignment: bool,
    // Derived.
    pub pic_width_in_ctbs: u32,
    pub pic_height_in_ctbs: u32,
}

#[derive(Clone, Debug)]
pub(super) struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub init_qp: i32,
    pub transform_skip_enabled: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub transquant_bypass_enabled: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync: bool,
    /// Tile column widths and row heights in CTBs (one tile when tiles are off;
    /// filled in by `resolve_tiles`).
    pub uniform_spacing: bool,
    pub num_tile_columns: u32,
    pub num_tile_rows: u32,
    pub column_widths: Vec<u32>,
    pub row_heights: Vec<u32>,
    pub loop_filter_across_tiles: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub scaling: Option<Box<ScalingFactors>>,
    pub slice_header_extension_present: bool,
    // Range extension.
    pub log2_max_transform_skip_size: u32,
    pub cross_component_prediction: bool,
    pub chroma_qp_offset_list_enabled: bool,
    pub diff_cu_chroma_qp_offset_depth: u32,
    pub cb_qp_offset_list: Vec<i32>,
    pub cr_qp_offset_list: Vec<i32>,
    pub log2_sao_offset_scale_luma: u32,
    pub log2_sao_offset_scale_chroma: u32,
}

fn check(cond: bool) -> Result<(), ImageError> {
    if cond { Ok(()) } else { Err(BAD) }
}

/// profile_tier_level(1, maxNumSubLayersMinus1) (7.3.3): skipped.
fn skip_profile_tier_level(r: &mut BitReader, max_sub_layers_minus1: u32) {
    r.skip(88 + 8);
    let mut profile_present = [false; 8];
    let mut level_present = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        profile_present[i] = r.flag();
        level_present[i] = r.flag();
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2);
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present[i] {
            r.skip(88);
        }
        if level_present[i] {
            r.skip(8);
        }
    }
}

/// Default scaling lists, Table 7-6 (8x8 and larger), in up-right
/// diagonal order.
const DEFAULT_INTRA: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20,
    21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31,
    29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];
const DEFAULT_INTER: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20,
    20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28,
    28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

/// Up-right diagonal scan of a `size` x `size` block (6.5.3): (x, y) pairs.
pub(super) fn diag_scan(size: usize) -> Vec<(u8, u8)> {
    let mut out = Vec::with_capacity(size * size);
    let (mut x, mut y) = (0i32, 0i32);
    while out.len() < size * size {
        while y >= 0 {
            if (x as usize) < size && (y as usize) < size {
                out.push((x as u8, y as u8));
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    out
}

/// ScalingList values (in scan order) and DC values as parsed, before
/// expansion to ScalingFactor.
struct Lists {
    list: [[[u8; 64]; 6]; 4],
    dc: [[u8; 6]; 4],
}

impl Lists {
    fn default_lists() -> Lists {
        let mut l = Lists { list: [[[16; 64]; 6]; 4], dc: [[16; 6]; 4] };
        for size_id in 1..4 {
            for m in 0..6 {
                l.list[size_id][m] = if m < 3 { DEFAULT_INTRA } else { DEFAULT_INTER };
            }
        }
        l
    }

    fn factors(&self) -> ScalingFactors {
        let d4 = diag_scan(4);
        let d8 = diag_scan(8);
        let mut out = ScalingFactors { m: Default::default() };
        for m in 0..6 {
            let mut f = vec![0u8; 16];
            for (i, &(x, y)) in d4.iter().enumerate() {
                f[y as usize * 4 + x as usize] = self.list[0][m][i];
            }
            out.m[0][m] = f;
            for size_id in 1..4usize {
                let n = 4usize << size_id;
                let rep = n / 8;
                // 32x32 chroma lists exist only in 4:4:4 and come from the
                // 16x16 ones (7.4.5, ChromaArrayType == 3).
                let src = if size_id == 3 && m % 3 != 0 { 2 } else { size_id };
                let mut f = vec![0u8; n * n];
                for (i, &(x, y)) in d8.iter().enumerate() {
                    let v = self.list[src][m][i];
                    for j in 0..rep {
                        for k in 0..rep {
                            f[(y as usize * rep + j) * n + x as usize * rep + k] = v;
                        }
                    }
                }
                if size_id >= 2 {
                    f[0] = self.dc[src][m];
                }
                out.m[size_id][m] = f;
            }
        }
        out
    }
}

/// scaling_list_data() (7.3.4).
fn parse_scaling_lists(r: &mut BitReader) -> Result<ScalingFactors, ImageError> {
    let mut l = Lists::default_lists();
    for size_id in 0..4usize {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let coef_num = 64.min(1usize << (4 + (size_id << 1)));
            if !r.flag() {
                let delta = r.ue() as usize;
                if delta != 0 {
                    let d = delta * step;
                    check(d <= matrix_id)?;
                    let ref_id = matrix_id - d;
                    l.list[size_id][matrix_id] = l.list[size_id][ref_id];
                    l.dc[size_id][matrix_id] = l.dc[size_id][ref_id];
                } else {
                    l.list[size_id][matrix_id] = if size_id == 0 {
                        [16; 64]
                    } else if matrix_id < 3 {
                        DEFAULT_INTRA
                    } else {
                        DEFAULT_INTER
                    };
                    l.dc[size_id][matrix_id] = 16;
                }
            } else {
                let mut next: i32 = 8;
                if size_id > 1 {
                    let dc = r.se();
                    check((-7..=247).contains(&dc))?;
                    next = dc + 8;
                    l.dc[size_id][matrix_id] = next as u8;
                }
                for i in 0..coef_num {
                    let delta = r.se();
                    check((-128..=127).contains(&delta))?;
                    next = (next + delta + 256).rem_euclid(256);
                    l.list[size_id][matrix_id][i] = next as u8;
                }
                if size_id <= 1 {
                    l.dc[size_id][matrix_id] = l.list[size_id][matrix_id][0];
                }
            }
            if r.overrun {
                return Err(BAD);
            }
            matrix_id += step;
        }
    }
    // 4:4:4 32x32 chroma lists (sizeId 3, matrixId 1, 2, 4, 5) follow the
    // 16x16 ones; `factors` does that.
    Ok(l.factors())
}

pub(super) fn default_scaling() -> ScalingFactors {
    Lists::default_lists().factors()
}

/// st_ref_pic_set(stRpsIdx) (7.3.7): parsed only to be skipped. Returns
/// NumDeltaPocs of the set.
pub(super) fn skip_st_ref_pic_set(
    r: &mut BitReader,
    idx: u32,
    num_sets: u32,
    num_delta_pocs: &[u32],
) -> Result<u32, ImageError> {
    let inter = idx != 0 && r.flag();
    if inter {
        let delta_idx = if idx == num_sets { r.ue().saturating_add(1) } else { 1 };
        check(delta_idx <= idx)?;
        let ref_idx = (idx - delta_idx) as usize;
        let ref_n = *num_delta_pocs.get(ref_idx).ok_or(BAD)?;
        r.skip(1); // delta_rps_sign
        let _ = r.ue(); // abs_delta_rps_minus1
        let mut n = 0;
        for _ in 0..=ref_n {
            let used = r.flag();
            let use_delta = if used { true } else { r.flag() };
            if use_delta {
                n += 1;
            }
        }
        Ok(n)
    } else {
        let neg = r.ue();
        let pos = r.ue();
        check(neg <= 16 && pos <= 16)?;
        for _ in 0..neg + pos {
            let _ = r.ue();
            r.skip(1);
        }
        Ok(neg + pos)
    }
}

fn skip_sub_layer_hrd(r: &mut BitReader, cpb_cnt: u32, sub_pic: bool) {
    for _ in 0..=cpb_cnt {
        let _ = r.ue();
        let _ = r.ue();
        if sub_pic {
            let _ = r.ue();
            let _ = r.ue();
        }
        r.skip(1);
    }
}

/// hrd_parameters(1, maxNumSubLayersMinus1) (E.2.2).
fn skip_hrd(r: &mut BitReader, max_sub_layers_minus1: u32) -> Result<(), ImageError> {
    let nal = r.flag();
    let vcl = r.flag();
    let mut sub_pic = false;
    if nal || vcl {
        sub_pic = r.flag();
        if sub_pic {
            r.skip(8 + 5 + 1 + 5);
        }
        r.skip(8);
        if sub_pic {
            r.skip(4);
        }
        r.skip(15);
    }
    for _ in 0..=max_sub_layers_minus1 {
        let fixed_general = r.flag();
        let fixed_cvs = if fixed_general { true } else { r.flag() };
        let mut low_delay = false;
        if fixed_cvs {
            let _ = r.ue();
        } else {
            low_delay = r.flag();
        }
        let mut cpb_cnt = 0;
        if !low_delay {
            cpb_cnt = r.ue();
            check(cpb_cnt <= 31)?;
        }
        if nal {
            skip_sub_layer_hrd(r, cpb_cnt, sub_pic);
        }
        if vcl {
            skip_sub_layer_hrd(r, cpb_cnt, sub_pic);
        }
        if r.overrun {
            return Err(BAD);
        }
    }
    Ok(())
}

/// vui_parameters() (E.2.1): returns the colour description.
fn parse_vui(r: &mut BitReader, max_sub_layers_minus1: u32) -> Result<Option<(u8, u8, u8, bool)>, ImageError> {
    let mut colour = None;
    if r.flag() {
        // aspect_ratio_info_present_flag
        if r.bits(8) == 255 {
            r.skip(32);
        }
    }
    if r.flag() {
        r.skip(1); // overscan_appropriate_flag
    }
    if r.flag() {
        // video_signal_type_present_flag
        r.skip(3);
        let full = r.flag();
        let (mut p, mut t, mut m) = (2, 2, 2);
        if r.flag() {
            p = r.bits(8) as u8;
            t = r.bits(8) as u8;
            m = r.bits(8) as u8;
        }
        colour = Some((p, t, m, full));
    }
    if r.flag() {
        let _ = r.ue();
        let _ = r.ue();
    }
    r.skip(3); // neutral_chroma_indication, field_seq, frame_field_info_present
    if r.flag() {
        // default_display_window_flag
        for _ in 0..4 {
            let _ = r.ue();
        }
    }
    if r.flag() {
        // vui_timing_info_present_flag
        r.skip(64);
        if r.flag() {
            let _ = r.ue();
        }
        if r.flag() {
            skip_hrd(r, max_sub_layers_minus1)?;
        }
    }
    if r.flag() {
        // bitstream_restriction_flag
        r.skip(3);
        for _ in 0..5 {
            let _ = r.ue();
        }
    }
    Ok(colour)
}

/// seq_parameter_set_rbsp() (7.3.2.2); `rbsp` starts after the NAL header.
pub(super) fn parse_sps(rbsp: &[u8]) -> Result<Sps, ImageError> {
    let mut r = BitReader::new(rbsp);
    r.skip(4); // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3);
    r.skip(1);
    skip_profile_tier_level(&mut r, max_sub_layers_minus1);
    let id = r.ue();
    check(id < 16)?;
    let chroma_format_idc = r.ue();
    check(chroma_format_idc <= 3)?;
    let separate = chroma_format_idc == 3 && r.flag();
    if separate {
        return Err(ImageError::Unsupported("HEVC separate colour planes"));
    }
    let width = r.ue();
    let height = r.ue();
    let mut conf = [0u32; 4];
    let (sub_width, sub_height) = match chroma_format_idc {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    if r.flag() {
        for c in conf.iter_mut() {
            *c = r.ue();
        }
    }
    let bit_depth_y = r.ue().saturating_add(8);
    let bit_depth_c = r.ue().saturating_add(8);
    check(bit_depth_y <= 16 && bit_depth_c <= 16)?;
    let log2_max_poc_lsb = r.ue().saturating_add(4);
    check(log2_max_poc_lsb <= 16)?;
    let ordering = r.flag();
    let start = if ordering { 0 } else { max_sub_layers_minus1 };
    for _ in start..=max_sub_layers_minus1 {
        let _ = r.ue();
        let _ = r.ue();
        let _ = r.ue();
    }
    let min_cb_log2 = r.ue().saturating_add(3);
    let ctb_log2 = min_cb_log2.saturating_add(r.ue());
    let min_tb_log2 = r.ue().saturating_add(2);
    let max_tb_log2 = min_tb_log2.saturating_add(r.ue());
    let _max_depth_inter = r.ue();
    let max_depth_intra = r.ue();
    check((3..=6).contains(&ctb_log2) && min_cb_log2 <= ctb_log2)?;
    check(min_tb_log2 < min_cb_log2 && max_tb_log2 <= ctb_log2.min(5) && min_tb_log2 >= 2)?;
    check(max_depth_intra <= ctb_log2 - min_tb_log2)?;
    check(width > 0 && height > 0 && width.is_multiple_of(1 << min_cb_log2) && height.is_multiple_of(1 << min_cb_log2))?;
    if width > crate::MAX_DIMENSION || height > crate::MAX_DIMENSION {
        return Err(ImageError::BadDimensions);
    }
    // Conformance window offsets are in chroma units.
    for (i, c) in conf.iter_mut().enumerate() {
        *c = c.saturating_mul(if i < 2 { sub_width } else { sub_height });
    }
    check(conf[0].saturating_add(conf[1]) < width && conf[2].saturating_add(conf[3]) < height)?;
    let scaling_list_enabled = r.flag();
    let mut scaling = None;
    let chroma_array_type = chroma_format_idc;
    if scaling_list_enabled {
        scaling = Some(Box::new(if r.flag() {
            parse_scaling_lists(&mut r)?
        } else {
            default_scaling()
        }));
    }
    let _amp = r.flag();
    let sao_enabled = r.flag();
    let pcm_enabled = r.flag();
    let (mut pcm_bit_depth_y, mut pcm_bit_depth_c, mut pcm_min_log2, mut pcm_max_log2, mut pcm_lf_disabled) =
        (8, 8, 0, 0, false);
    if pcm_enabled {
        pcm_bit_depth_y = r.bits(4) + 1;
        pcm_bit_depth_c = r.bits(4) + 1;
        pcm_min_log2 = r.ue().saturating_add(3);
        pcm_max_log2 = pcm_min_log2.saturating_add(r.ue());
        pcm_lf_disabled = r.flag();
        check(pcm_bit_depth_y <= bit_depth_y && pcm_bit_depth_c <= bit_depth_c)?;
        check(pcm_max_log2 <= ctb_log2.min(5))?;
    }
    let num_st = r.ue();
    check(num_st <= 64)?;
    let mut st_rps_num_delta_pocs = Vec::new();
    for i in 0..num_st {
        let n = skip_st_ref_pic_set(&mut r, i, num_st, &st_rps_num_delta_pocs)?;
        st_rps_num_delta_pocs.push(n);
        if r.overrun {
            return Err(BAD);
        }
    }
    let long_term_ref_pics_present = r.flag();
    let mut num_long_term_ref_pics_sps = 0;
    if long_term_ref_pics_present {
        num_long_term_ref_pics_sps = r.ue();
        check(num_long_term_ref_pics_sps <= 32)?;
        for _ in 0..num_long_term_ref_pics_sps {
            r.skip(log2_max_poc_lsb as usize + 1);
        }
    }
    let temporal_mvp_enabled = r.flag();
    let strong_intra_smoothing = r.flag();
    let mut colour = None;
    if r.flag() {
        colour = parse_vui(&mut r, max_sub_layers_minus1)?;
    }
    let mut sps = Sps {
        id,
        chroma_array_type,
        sub_width,
        sub_height,
        width,
        height,
        conf_win: conf,
        bit_depth_y,
        bit_depth_c,
        log2_max_poc_lsb,
        min_cb_log2,
        ctb_log2,
        min_tb_log2,
        max_tb_log2,
        max_transform_hierarchy_depth_intra: max_depth_intra,
        scaling_list_enabled,
        scaling,
        sao_enabled,
        pcm_enabled,
        pcm_bit_depth_y,
        pcm_bit_depth_c,
        pcm_min_log2,
        pcm_max_log2,
        pcm_loop_filter_disabled: pcm_lf_disabled,
        num_short_term_ref_pic_sets: num_st,
        st_rps_num_delta_pocs,
        long_term_ref_pics_present,
        num_long_term_ref_pics_sps,
        temporal_mvp_enabled,
        strong_intra_smoothing,
        colour,
        transform_skip_rotation: false,
        transform_skip_context: false,
        implicit_rdpcm: false,
        explicit_rdpcm: false,
        extended_precision: false,
        intra_smoothing_disabled: false,
        high_precision_offsets: false,
        persistent_rice_adaptation: false,
        cabac_bypass_alignment: false,
        pic_width_in_ctbs: width.div_ceil(1 << ctb_log2),
        pic_height_in_ctbs: height.div_ceil(1 << ctb_log2),
    };
    if r.flag() {
        // sps_extension_present_flag
        let range = r.flag();
        let _multilayer = r.flag();
        let _ext_3d = r.flag();
        let scc = r.flag();
        let _ext4 = r.bits(4);
        if range {
            sps.transform_skip_rotation = r.flag();
            sps.transform_skip_context = r.flag();
            sps.implicit_rdpcm = r.flag();
            sps.explicit_rdpcm = r.flag();
            sps.extended_precision = r.flag();
            sps.intra_smoothing_disabled = r.flag();
            sps.high_precision_offsets = r.flag();
            sps.persistent_rice_adaptation = r.flag();
            sps.cabac_bypass_alignment = r.flag();
        }
        if scc {
            return Err(ImageError::Unsupported("HEVC screen content coding"));
        }
    }
    if r.overrun {
        return Err(ImageError::Truncated);
    }
    Ok(sps)
}

/// pic_parameter_set_rbsp() (7.3.2.3).
pub(super) fn parse_pps(rbsp: &[u8]) -> Result<Pps, ImageError> {
    let mut r = BitReader::new(rbsp);
    let id = r.ue();
    check(id < 64)?;
    let sps_id = r.ue();
    check(sps_id < 16)?;
    let dependent_slice_segments_enabled = r.flag();
    let output_flag_present = r.flag();
    let num_extra_slice_header_bits = r.bits(3);
    let sign_data_hiding = r.flag();
    // cabac_init_present_flag only matters to P and B slices.
    r.flag();
    let _ = r.ue();
    let _ = r.ue();
    let init_qp = 26 + r.se();
    // constrained_intra_pred_flag: without inter CUs it changes nothing.
    r.flag();
    let transform_skip_enabled = r.flag();
    let cu_qp_delta_enabled = r.flag();
    let mut diff_cu_qp_delta_depth = 0;
    if cu_qp_delta_enabled {
        diff_cu_qp_delta_depth = r.ue();
        check(diff_cu_qp_delta_depth <= 3)?;
    }
    let cb_qp_offset = r.se();
    let cr_qp_offset = r.se();
    check((-12..=12).contains(&cb_qp_offset) && (-12..=12).contains(&cr_qp_offset))?;
    let slice_chroma_qp_offsets_present = r.flag();
    let _weighted_pred = r.flag();
    let _weighted_bipred = r.flag();
    let transquant_bypass_enabled = r.flag();
    let tiles_enabled = r.flag();
    let entropy_coding_sync = r.flag();
    let mut pps = Pps {
        id,
        sps_id,
        dependent_slice_segments_enabled,
        output_flag_present,
        num_extra_slice_header_bits,
        sign_data_hiding,
        init_qp,
        transform_skip_enabled,
        cu_qp_delta_enabled,
        diff_cu_qp_delta_depth,
        cb_qp_offset,
        cr_qp_offset,
        slice_chroma_qp_offsets_present,
        transquant_bypass_enabled,
        tiles_enabled,
        entropy_coding_sync,
        uniform_spacing: true,
        num_tile_columns: 1,
        num_tile_rows: 1,
        column_widths: Vec::new(),
        row_heights: Vec::new(),
        loop_filter_across_tiles: true,
        loop_filter_across_slices: false,
        deblocking_override_enabled: false,
        deblocking_disabled: false,
        beta_offset_div2: 0,
        tc_offset_div2: 0,
        scaling: None,
        slice_header_extension_present: false,
        log2_max_transform_skip_size: 2,
        cross_component_prediction: false,
        chroma_qp_offset_list_enabled: false,
        diff_cu_chroma_qp_offset_depth: 0,
        cb_qp_offset_list: Vec::new(),
        cr_qp_offset_list: Vec::new(),
        log2_sao_offset_scale_luma: 0,
        log2_sao_offset_scale_chroma: 0,
    };
    if tiles_enabled {
        pps.num_tile_columns = r.ue().saturating_add(1);
        pps.num_tile_rows = r.ue().saturating_add(1);
        check(pps.num_tile_columns <= 64 && pps.num_tile_rows <= 64)?;
        pps.uniform_spacing = r.flag();
        if !pps.uniform_spacing {
            for _ in 0..pps.num_tile_columns - 1 {
                pps.column_widths.push(r.ue().saturating_add(1));
            }
            for _ in 0..pps.num_tile_rows - 1 {
                pps.row_heights.push(r.ue().saturating_add(1));
            }
        }
        pps.loop_filter_across_tiles = r.flag();
    }
    pps.loop_filter_across_slices = r.flag();
    if r.flag() {
        // deblocking_filter_control_present_flag
        pps.deblocking_override_enabled = r.flag();
        pps.deblocking_disabled = r.flag();
        if !pps.deblocking_disabled {
            pps.beta_offset_div2 = r.se();
            pps.tc_offset_div2 = r.se();
            check((-6..=6).contains(&pps.beta_offset_div2) && (-6..=6).contains(&pps.tc_offset_div2))?;
        }
    }
    if r.flag() {
        pps.scaling = Some(Box::new(parse_scaling_lists(&mut r)?));
    }
    let _lists_modification = r.flag();
    let _ = r.ue(); // log2_parallel_merge_level_minus2
    pps.slice_header_extension_present = r.flag();
    if r.flag() {
        let range = r.flag();
        let _multilayer = r.flag();
        let _ext_3d = r.flag();
        let scc = r.flag();
        let _ = r.bits(4);
        if range {
            if pps.transform_skip_enabled {
                pps.log2_max_transform_skip_size = r.ue().saturating_add(2);
                check(pps.log2_max_transform_skip_size <= 5)?;
            }
            pps.cross_component_prediction = r.flag();
            pps.chroma_qp_offset_list_enabled = r.flag();
            if pps.chroma_qp_offset_list_enabled {
                pps.diff_cu_chroma_qp_offset_depth = r.ue();
                check(pps.diff_cu_chroma_qp_offset_depth <= 3)?;
                let len = r.ue().saturating_add(1);
                check(len <= 6)?;
                for _ in 0..len {
                    let cb = r.se();
                    let cr = r.se();
                    check((-12..=12).contains(&cb) && (-12..=12).contains(&cr))?;
                    pps.cb_qp_offset_list.push(cb);
                    pps.cr_qp_offset_list.push(cr);
                }
            }
            pps.log2_sao_offset_scale_luma = r.ue();
            pps.log2_sao_offset_scale_chroma = r.ue();
            check(pps.log2_sao_offset_scale_luma <= 6 && pps.log2_sao_offset_scale_chroma <= 6)?;
        }
        if scc {
            return Err(ImageError::Unsupported("HEVC screen content coding"));
        }
    }
    if r.overrun {
        return Err(ImageError::Truncated);
    }
    Ok(pps)
}

/// Tile geometry for a PPS and its SPS (6.5.1): column widths and row
/// heights in CTBs.
pub(super) fn tile_sizes(pps: &Pps, sps: &Sps) -> Result<(Vec<u32>, Vec<u32>), ImageError> {
    let (w, h) = (sps.pic_width_in_ctbs, sps.pic_height_in_ctbs);
    let (nc, nr) = (pps.num_tile_columns, pps.num_tile_rows);
    check(nc <= w && nr <= h)?;
    let split = |n: u32, total: u32, explicit: &[u32]| -> Result<Vec<u32>, ImageError> {
        if pps.uniform_spacing {
            Ok((0..n).map(|i| ((i + 1) * total) / n - (i * total) / n).collect())
        } else {
            let mut v = explicit.to_vec();
            let sum: u64 = v.iter().map(|&x| u64::from(x)).sum();
            check(sum < u64::from(total))?;
            v.push(total - sum as u32);
            Ok(v)
        }
    };
    Ok((split(nc, w, &pps.column_widths)?, split(nr, h, &pps.row_heights)?))
}
