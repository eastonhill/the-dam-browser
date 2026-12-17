//! The uncompressed frame header (VP9 specification section 6.2, semantics
//! in section 7.2).
//!
//! The header is read with plain bit fields. Some of its state outlives the
//! frame (loop filter deltas and segmentation parameters persist until a
//! later header changes them or a reset happens), so those parts are kept in
//! [`PersistentParams`] owned by the decoder and updated in place here.

use super::bits::BitReader;
use super::Error;

/// Number of reference frame slots (`NUM_REF_FRAMES`).
pub(crate) const NUM_REF_FRAMES: usize = 8;
/// Number of segments (`MAX_SEGMENTS`).
pub(crate) const MAX_SEGMENTS: usize = 8;
/// Segment features (`SEG_LVL_*`).
pub(crate) const SEG_LVL_ALT_Q: usize = 0;
pub(crate) const SEG_LVL_ALT_L: usize = 1;
/// Reference frame feature: the segment's blocks all use one reference.
pub(crate) const SEG_LVL_REF_FRAME: usize = 2;
pub(crate) const SEG_LVL_SKIP: usize = 3;
const SEGMENTATION_FEATURE_BITS: [u32; 4] = [8, 6, 2, 0];
const SEGMENTATION_FEATURE_SIGNED: [bool; 4] = [true, true, false, false];
const SEGMENTATION_FEATURE_MAX: [i32; 4] = [255, 63, 3, 0];

/// `color_space` value meaning RGB (`CS_RGB`).
const CS_RGB: u32 = 7;

/// Loop filter parameters (`loop_filter_params()`). The deltas persist across frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoopFilterParams {
    pub(crate) level: u8,
    pub(crate) sharpness: u8,
    pub(crate) delta_enabled: bool,
    /// Indexed by reference frame: INTRA, LAST, GOLDEN, ALTREF.
    pub(crate) ref_deltas: [i8; 4],
    /// Indexed by `mode_lf_lut` (0 for ZEROMV and intra modes, 1 otherwise).
    pub(crate) mode_deltas: [i8; 2],
}

impl Default for LoopFilterParams {
    fn default() -> Self {
        LoopFilterParams {
            level: 0,
            sharpness: 0,
            delta_enabled: true,
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0, 0],
        }
    }
}

/// Segmentation parameters (`segmentation_params()`). Feature data persists until it
/// is updated or reset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SegmentationParams {
    pub(crate) enabled: bool,
    pub(crate) update_map: bool,
    pub(crate) temporal_update: bool,
    pub(crate) tree_probs: [u8; 7],
    pub(crate) pred_probs: [u8; 3],
    pub(crate) abs_or_delta_update: bool,
    pub(crate) feature_enabled: [[bool; 4]; MAX_SEGMENTS],
    pub(crate) feature_data: [[i16; 4]; MAX_SEGMENTS],
}

impl SegmentationParams {
    /// `seg_feature_active(feature)` for a given segment.
    pub(crate) fn feature_active(&self, segment: usize, feature: usize) -> bool {
        self.enabled && self.feature_enabled[segment & 7][feature]
    }
}

/// State read by the header that outlives a single frame.
#[derive(Clone, Debug, Default)]
pub(crate) struct PersistentParams {
    pub(crate) loop_filter: LoopFilterParams,
    pub(crate) segmentation: SegmentationParams,
}

impl PersistentParams {
    /// The parts of the specification's `setup_past_independence` process
    /// that live in the header state.
    fn reset(&mut self) {
        self.loop_filter = LoopFilterParams::default();
        let seg = &mut self.segmentation;
        seg.feature_enabled = [[false; 4]; MAX_SEGMENTS];
        seg.feature_data = [[0; 4]; MAX_SEGMENTS];
        seg.abs_or_delta_update = false;
    }
}

/// Quantizer parameters (`quantization_params()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct QuantParams {
    pub(crate) base_q_idx: u8,
    pub(crate) delta_q_y_dc: i8,
    pub(crate) delta_q_uv_dc: i8,
    pub(crate) delta_q_uv_ac: i8,
}

impl QuantParams {
    /// Lossless mode: every quantizer is the smallest one and the frame uses
    /// the Walsh-Hadamard transform.
    pub(crate) fn lossless(&self) -> bool {
        self.base_q_idx == 0 && self.delta_q_y_dc == 0 && self.delta_q_uv_dc == 0 && self.delta_q_uv_ac == 0
    }
}

/// A decoded uncompressed header.
#[derive(Clone, Debug, Default)]
pub(crate) struct FrameHeader {
    pub(crate) profile: u8,
    pub(crate) show_existing_frame: bool,
    pub(crate) frame_to_show: u8,
    pub(crate) key_frame: bool,
    pub(crate) show_frame: bool,
    pub(crate) error_resilient_mode: bool,
    pub(crate) intra_only: bool,
    pub(crate) reset_frame_context: u8,
    pub(crate) bit_depth: u8,
    pub(crate) color_space: u8,
    pub(crate) color_range: bool,
    pub(crate) subsampling_x: bool,
    pub(crate) subsampling_y: bool,
    pub(crate) refresh_frame_flags: u8,
    pub(crate) ref_frame_idx: [u8; 3],
    /// Indexed by reference frame (LAST = 1 .. ALTREF = 3).
    pub(crate) ref_frame_sign_bias: [bool; 4],
    pub(crate) allow_high_precision_mv: bool,
    /// 0 EIGHTTAP, 1 EIGHTTAP_SMOOTH, 2 EIGHTTAP_SHARP, 3 BILINEAR,
    /// 4 SWITCHABLE.
    pub(crate) interp_filter: u8,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) render_width: u32,
    pub(crate) render_height: u32,
    pub(crate) refresh_frame_context: bool,
    pub(crate) frame_parallel_decoding_mode: bool,
    pub(crate) frame_context_idx: u8,
    /// Set when the probability contexts must be reset
    /// (`setup_past_independence`); the decoder applies the reset.
    pub(crate) reset_probabilities: bool,
    pub(crate) quant: QuantParams,
    pub(crate) tile_cols_log2: u32,
    pub(crate) tile_rows_log2: u32,
    /// Size in bytes of the compressed header that follows.
    pub(crate) compressed_header_size: usize,
    /// Size in bytes of this uncompressed header.
    pub(crate) uncompressed_header_size: usize,
}

impl FrameHeader {
    /// `FrameIsIntra`.
    pub(crate) fn is_intra(&self) -> bool {
        self.key_frame || self.intra_only
    }
    pub(crate) fn mi_cols(&self) -> u32 {
        (self.width + 7) >> 3
    }
    pub(crate) fn mi_rows(&self) -> u32 {
        (self.height + 7) >> 3
    }
    pub(crate) fn sb64_cols(&self) -> u32 {
        (self.mi_cols() + 7) >> 3
    }
    pub(crate) fn sb64_rows(&self) -> u32 {
        (self.mi_rows() + 7) >> 3
    }
}

/// Parses the uncompressed header at the start of `data` (section 6.2).
///
/// `ref_sizes` holds the dimensions of the frames in the eight reference
/// slots, needed by inter frames that copy their size from a reference.
pub(crate) fn parse_uncompressed_header(
    data: &[u8],
    persistent: &mut PersistentParams,
    ref_sizes: &[Option<(u32, u32)>; NUM_REF_FRAMES],
) -> Result<FrameHeader, Error> {
    let mut r = BitReader::new(data);
    let mut h = FrameHeader::default();
    if r.f(2)? != 2 {
        return Err(Error::Invalid("bad frame marker"));
    }
    let low = r.f(1)?;
    let high = r.f(1)?;
    h.profile = ((high << 1) | low) as u8;
    if h.profile == 3 && r.bit()? {
        return Err(Error::Invalid("reserved bit set after profile"));
    }
    h.show_existing_frame = r.bit()?;
    if h.show_existing_frame {
        h.frame_to_show = r.f(3)? as u8;
        h.show_frame = true;
        h.uncompressed_header_size = r.byte_align();
        return Ok(h);
    }
    h.key_frame = !r.bit()?; // frame_type: 0 is KEY_FRAME
    h.show_frame = r.bit()?;
    h.error_resilient_mode = r.bit()?;
    if h.key_frame {
        frame_sync_code(&mut r)?;
        color_config(&mut r, &mut h)?;
        frame_size(&mut r, &mut h)?;
        render_size(&mut r, &mut h)?;
        h.refresh_frame_flags = 0xff;
    } else {
        h.intra_only = if h.show_frame { false } else { r.bit()? };
        h.reset_frame_context = if h.error_resilient_mode { 0 } else { r.f(2)? as u8 };
        if h.intra_only {
            frame_sync_code(&mut r)?;
            if h.profile > 0 {
                color_config(&mut r, &mut h)?;
            } else {
                // Profile 0 intra-only frames are always 8-bit 4:2:0 BT.601.
                h.color_space = 1;
                h.subsampling_x = true;
                h.subsampling_y = true;
                h.bit_depth = 8;
            }
            h.refresh_frame_flags = r.f(8)? as u8;
            frame_size(&mut r, &mut h)?;
            render_size(&mut r, &mut h)?;
        } else {
            h.refresh_frame_flags = r.f(8)? as u8;
            for i in 0..3 {
                h.ref_frame_idx[i] = r.f(3)? as u8;
                h.ref_frame_sign_bias[1 + i] = r.bit()?;
            }
            // frame_size_with_refs()
            let mut found = false;
            for i in 0..3 {
                if r.bit()? {
                    let (w, ht) = ref_sizes[usize::from(h.ref_frame_idx[i])]
                        .ok_or(Error::MissingReference)?;
                    h.width = w;
                    h.height = ht;
                    found = true;
                    break;
                }
            }
            if !found {
                frame_size(&mut r, &mut h)?;
            }
            render_size(&mut r, &mut h)?;
            h.allow_high_precision_mv = r.bit()?;
            // read_interpolation_filter()
            h.interp_filter = if r.bit()? {
                4
            } else {
                const LITERAL_TO_TYPE: [u8; 4] = [1, 0, 2, 3];
                LITERAL_TO_TYPE[r.f(2)? as usize]
            };
        }
    }
    if !h.error_resilient_mode {
        h.refresh_frame_context = r.bit()?;
        h.frame_parallel_decoding_mode = r.bit()?;
    } else {
        h.refresh_frame_context = false;
        h.frame_parallel_decoding_mode = true;
    }
    h.frame_context_idx = r.f(2)? as u8;
    if h.is_intra() || h.error_resilient_mode {
        // setup_past_independence(): the probability part is applied by the
        // decoder, which owns the saved contexts.
        h.reset_probabilities = true;
        persistent.reset();
    }
    loop_filter_params(&mut r, &mut persistent.loop_filter)?;
    h.quant = quantization_params(&mut r)?;
    segmentation_params(&mut r, &mut persistent.segmentation)?;
    tile_info(&mut r, &mut h)?;
    h.compressed_header_size = r.f(16)? as usize;
    h.uncompressed_header_size = r.byte_align();
    if h.compressed_header_size == 0 {
        return Err(Error::Invalid("compressed header size is zero"));
    }
    Ok(h)
}

fn frame_sync_code(r: &mut BitReader) -> Result<(), Error> {
    if r.f(8)? != 0x49 || r.f(8)? != 0x83 || r.f(8)? != 0x42 {
        return Err(Error::Invalid("bad frame sync code"));
    }
    Ok(())
}

fn color_config(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Error> {
    h.bit_depth = if h.profile >= 2 {
        if r.bit()? {
            12
        } else {
            10
        }
    } else {
        8
    };
    let color_space = r.f(3)?;
    h.color_space = color_space as u8;
    if color_space != CS_RGB {
        h.color_range = r.bit()?;
        if h.profile == 1 || h.profile == 3 {
            h.subsampling_x = r.bit()?;
            h.subsampling_y = r.bit()?;
            if r.bit()? {
                return Err(Error::Invalid("reserved bit set in color config"));
            }
        } else {
            h.subsampling_x = true;
            h.subsampling_y = true;
        }
    } else {
        h.color_range = true;
        if h.profile == 1 || h.profile == 3 {
            h.subsampling_x = false;
            h.subsampling_y = false;
            if r.bit()? {
                return Err(Error::Invalid("reserved bit set in color config"));
            }
        } else {
            return Err(Error::Invalid("RGB is not allowed in profiles 0 and 2"));
        }
    }
    Ok(())
}

fn frame_size(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Error> {
    h.width = r.f(16)? + 1;
    h.height = r.f(16)? + 1;
    Ok(())
}

fn render_size(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Error> {
    if r.bit()? {
        h.render_width = r.f(16)? + 1;
        h.render_height = r.f(16)? + 1;
    } else {
        h.render_width = h.width;
        h.render_height = h.height;
    }
    Ok(())
}

fn loop_filter_params(r: &mut BitReader, lf: &mut LoopFilterParams) -> Result<(), Error> {
    lf.level = r.f(6)? as u8;
    lf.sharpness = r.f(3)? as u8;
    lf.delta_enabled = r.bit()?;
    if lf.delta_enabled && r.bit()? {
        for i in 0..4 {
            if r.bit()? {
                lf.ref_deltas[i] = r.su(6)? as i8;
            }
        }
        for i in 0..2 {
            if r.bit()? {
                lf.mode_deltas[i] = r.su(6)? as i8;
            }
        }
    }
    Ok(())
}

fn quantization_params(r: &mut BitReader) -> Result<QuantParams, Error> {
    let base_q_idx = r.f(8)? as u8;
    let mut delta = || -> Result<i8, Error> { Ok(if r.bit()? { r.su(4)? as i8 } else { 0 }) };
    let delta_q_y_dc = delta()?;
    let delta_q_uv_dc = delta()?;
    let delta_q_uv_ac = delta()?;
    Ok(QuantParams { base_q_idx, delta_q_y_dc, delta_q_uv_dc, delta_q_uv_ac })
}

fn segmentation_params(r: &mut BitReader, seg: &mut SegmentationParams) -> Result<(), Error> {
    seg.update_map = false;
    seg.temporal_update = false;
    seg.enabled = r.bit()?;
    if !seg.enabled {
        return Ok(());
    }
    seg.update_map = r.bit()?;
    if seg.update_map {
        for i in 0..7 {
            seg.tree_probs[i] = read_prob(r)?;
        }
        seg.temporal_update = r.bit()?;
        for i in 0..3 {
            seg.pred_probs[i] = if seg.temporal_update { read_prob(r)? } else { 255 };
        }
    }
    if r.bit()? {
        // segmentation_update_data
        seg.abs_or_delta_update = r.bit()?;
        for i in 0..MAX_SEGMENTS {
            for j in 0..4 {
                let mut value = 0i32;
                let enabled = r.bit()?;
                if enabled {
                    value = (r.f(SEGMENTATION_FEATURE_BITS[j])? as i32).min(SEGMENTATION_FEATURE_MAX[j]);
                    if SEGMENTATION_FEATURE_SIGNED[j] && r.bit()? {
                        value = -value;
                    }
                }
                seg.feature_enabled[i][j] = enabled;
                seg.feature_data[i][j] = value as i16;
            }
        }
    }
    Ok(())
}

fn read_prob(r: &mut BitReader) -> Result<u8, Error> {
    Ok(if r.bit()? { r.f(8)? as u8 } else { 255 })
}

fn tile_info(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Error> {
    let sb_cols = h.sb64_cols();
    // calc_min_log2_tile_cols / calc_max_log2_tile_cols: tiles are at most
    // 64 and at least 4 superblocks wide.
    let mut min_log2 = 0;
    while (64u32 << min_log2) < sb_cols {
        min_log2 += 1;
    }
    let mut max_log2 = 1;
    while (sb_cols >> max_log2) >= 4 {
        max_log2 += 1;
    }
    max_log2 -= 1;
    h.tile_cols_log2 = min_log2;
    while h.tile_cols_log2 < max_log2 {
        if r.bit()? {
            h.tile_cols_log2 += 1;
        } else {
            break;
        }
    }
    h.tile_rows_log2 = r.f(1)?;
    if h.tile_rows_log2 == 1 {
        h.tile_rows_log2 += r.f(1)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::bits::test_writer::BitWriter;
    use super::*;

    /// Writes the start of a profile 0 keyframe header up to and including
    /// the frame size.
    fn keyframe_prefix(w: &mut BitWriter, width: u32, height: u32) {
        w.put(2, 2); // frame marker
        w.put(0, 2); // profile 0
        w.put(0, 1); // show_existing_frame
        w.put(0, 1); // KEY_FRAME
        w.put(1, 1); // show_frame
        w.put(0, 1); // error_resilient_mode
        w.put(0x49, 8);
        w.put(0x83, 8);
        w.put(0x42, 8);
        w.put(2, 3); // color_space BT.709
        w.put(0, 1); // studio range
        w.put(width - 1, 16);
        w.put(height - 1, 16);
    }

    #[test]
    fn parses_keyframe_header_with_render_size_lf_quant_and_segmentation() {
        let mut w = BitWriter::default();
        keyframe_prefix(&mut w, 352, 288);
        w.put(1, 1); // render_and_frame_size_different
        w.put(319, 16);
        w.put(239, 16);
        w.put(1, 1); // refresh_frame_context
        w.put(0, 1); // frame_parallel_decoding_mode
        w.put(2, 2); // frame_context_idx
        // loop filter
        w.put(36, 6);
        w.put(3, 3);
        w.put(1, 1); // delta enabled
        w.put(1, 1); // delta update
        w.put(1, 1);
        w.put(2, 6);
        w.put(1, 1); // ref delta 0 = -2
        w.put(0, 3); // ref deltas 1..3 unchanged
        w.put(1, 1);
        w.put(5, 6);
        w.put(0, 1); // mode delta 0 = +5
        w.put(0, 1);
        // quantizer
        w.put(60, 8);
        w.put(1, 1);
        w.put(3, 4);
        w.put(1, 1); // delta_q_y_dc = -3
        w.put(0, 1);
        w.put(0, 1);
        // segmentation: enabled, update map with two coded probs
        w.put(1, 1);
        w.put(1, 1);
        for i in 0..7 {
            if i < 2 {
                w.put(1, 1);
                w.put(100 + i, 8);
            } else {
                w.put(0, 1);
            }
        }
        w.put(0, 1); // temporal update
        w.put(1, 1); // update data
        w.put(1, 1); // absolute values
        for seg in 0..8 {
            for feature in 0..4 {
                if seg == 3 && feature == 0 {
                    w.put(1, 1);
                    w.put(200, 8);
                    w.put(0, 1);
                } else if seg == 5 && feature == 1 {
                    w.put(1, 1);
                    w.put(10, 6);
                    w.put(1, 1);
                } else {
                    w.put(0, 1);
                }
            }
        }
        // tile info: 352 px = 6 superblocks -> max_log2 = 0, so only rows.
        w.put(1, 1);
        w.put(1, 1); // tile_rows_log2 = 2
        w.put(1234, 16);
        let mut p = PersistentParams::default();
        let h = parse_uncompressed_header(&w.bytes, &mut p, &Default::default()).unwrap();
        assert!(h.key_frame && h.show_frame && h.is_intra());
        assert_eq!((h.width, h.height, h.render_width, h.render_height), (352, 288, 320, 240));
        assert_eq!((h.mi_cols(), h.mi_rows(), h.sb64_cols()), (44, 36, 6));
        assert_eq!(h.refresh_frame_flags, 0xff);
        assert!(h.reset_probabilities);
        assert_eq!(h.frame_context_idx, 2);
        assert_eq!(p.loop_filter.level, 36);
        assert_eq!(p.loop_filter.sharpness, 3);
        assert_eq!(p.loop_filter.ref_deltas, [-2, 0, -1, -1]);
        assert_eq!(p.loop_filter.mode_deltas, [5, 0]);
        assert_eq!(h.quant.base_q_idx, 60);
        assert_eq!(h.quant.delta_q_y_dc, -3);
        assert!(!h.quant.lossless());
        let seg = &p.segmentation;
        assert!(seg.enabled && seg.update_map && seg.abs_or_delta_update);
        assert_eq!(seg.tree_probs, [100, 101, 255, 255, 255, 255, 255]);
        assert!(seg.feature_active(3, SEG_LVL_ALT_Q));
        assert_eq!(seg.feature_data[3][SEG_LVL_ALT_Q], 200);
        assert_eq!(seg.feature_data[5][SEG_LVL_ALT_L], -10);
        assert_eq!((h.tile_cols_log2, h.tile_rows_log2), (0, 2));
        assert_eq!(h.compressed_header_size, 1234);
        assert_eq!(h.uncompressed_header_size, w.bytes.len());
    }

    #[test]
    fn rejects_bad_marker_sync_code_and_truncation() {
        let mut p = PersistentParams::default();
        assert!(parse_uncompressed_header(&[0x00], &mut p, &Default::default()).is_err());
        let mut w = BitWriter::default();
        keyframe_prefix(&mut w, 16, 16);
        let mut bytes = w.bytes.clone();
        bytes[2] ^= 0x10; // corrupt the sync code
        assert!(parse_uncompressed_header(&bytes, &mut p, &Default::default()).is_err());
        // Truncated right after the frame size.
        assert_eq!(
            parse_uncompressed_header(&w.bytes, &mut p, &Default::default()).unwrap_err(),
            Error::Truncated
        );
    }

    #[test]
    fn show_existing_frame_header_is_short() {
        let mut w = BitWriter::default();
        w.put(2, 2);
        w.put(0, 2);
        w.put(1, 1); // show_existing_frame
        w.put(5, 3);
        let mut p = PersistentParams::default();
        let h = parse_uncompressed_header(&w.bytes, &mut p, &Default::default()).unwrap();
        assert!(h.show_existing_frame);
        assert_eq!(h.frame_to_show, 5);
        assert_eq!(h.uncompressed_header_size, 1);
    }

    #[test]
    fn tile_column_bounds_follow_frame_width() {
        // 4096 px wide = 64 superblocks: min_log2 0, max_log2 4.
        let mut w = BitWriter::default();
        keyframe_prefix(&mut w, 4096, 64);
        w.put(0, 1); // render size same
        w.put(0, 2); // refresh ctx, parallel
        w.put(0, 2); // frame_context_idx
        w.put(0, 6);
        w.put(0, 3);
        w.put(0, 1); // lf
        w.put(0, 8);
        w.put(0, 3); // quant
        w.put(0, 1); // segmentation off
        w.put(0b1111, 4); // four increments, then no stop bit needed
        w.put(0, 1); // tile rows
        w.put(1, 16);
        let mut p = PersistentParams::default();
        let h = parse_uncompressed_header(&w.bytes, &mut p, &Default::default()).unwrap();
        assert_eq!(h.tile_cols_log2, 4);
        assert!(h.quant.lossless());
    }
}
