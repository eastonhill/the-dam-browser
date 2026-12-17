//! AV1 (AV1 Bitstream & Decoding Process Specification, with errata, as
//! published at <https://aomediacodec.github.io/av1-spec/>) for still images:
//! key frames and intra-only frames, with every coding tool those can use.
//! Section numbers in comments are the specification's.
//!
//! The decoder follows the specification's processes closely, so that the
//! output is bit-exact: OBU parsing (5.3), sequence header (5.5), frame
//! header (5.9), tile groups (5.11) with the symbol decoder (8.2), intra
//! prediction including filter intra, CFL, palette and intra block copy
//! (7.11), dequantisation with quantizer matrices and the inverse transforms
//! (7.12, 7.13), the loop filter (7.14), CDEF (7.15), super-resolution
//! (7.16), loop restoration (7.17) and film grain synthesis (7.18.3).
//!
//! Inter frames are not decoded: an image item holds one intra frame.
// The decoding processes follow the specification's pseudo-code, which
// indexes arrays with loop counters throughout.
#![allow(clippy::needless_range_loop)]

mod bits;
mod cdf;
#[rustfmt::skip]
mod cdfs;
mod decode;
mod grain;
mod postfilter;
mod predict;
#[rustfmt::skip]
mod tables;
mod transform;

use crate::ImageError;
use crate::yuv::{Chroma, Planes};
use bits::{BitReader, leb128};

const OBU_SEQUENCE_HEADER: u32 = 1;
const OBU_TEMPORAL_DELIMITER: u32 = 2;
const OBU_FRAME_HEADER: u32 = 3;
const OBU_TILE_GROUP: u32 = 4;
const OBU_FRAME: u32 = 6;
const OBU_REDUNDANT_FRAME_HEADER: u32 = 7;

pub(crate) const KEY_FRAME: u32 = 0;
pub(crate) const INTRA_ONLY_FRAME: u32 = 2;

/// The sequence header (5.5) fields the decoder needs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Sequence {
    pub profile: u32,
    pub reduced_still_picture_header: bool,
    pub decoder_model_info_present: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length: u32,
    pub frame_presentation_time_length: u32,
    pub operating_points: Vec<(u32, bool)>, // (idc, decoder model present)
    pub operating_point_idc: u32,
    pub frame_width_bits: u32,
    pub frame_height_bits: u32,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length: u32,
    pub additional_frame_id_length: u32,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_order_hint: bool,
    pub order_hint_bits: u32,
    pub force_screen_content_tools: u32,
    pub force_integer_mv: u32,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub bit_depth: u32,
    pub mono_chrome: bool,
    pub subsampling_x: u32,
    pub subsampling_y: u32,
    pub color_primaries: u32,
    pub transfer_characteristics: u32,
    pub matrix_coefficients: u32,
    pub color_description_present: bool,
    pub color_range: bool,
    pub separate_uv_delta_q: bool,
    pub film_grain_params_present: bool,
}

const SELECT: u32 = 2;

fn parse_sequence_header(r: &mut BitReader) -> Result<Sequence, ImageError> {
    let mut s = Sequence { profile: r.f(3), ..Default::default() };
    if s.profile > 2 {
        return Err(ImageError::Unsupported("AV1 profile"));
    }
    let _still_picture = r.flag();
    s.reduced_still_picture_header = r.flag();
    if s.reduced_still_picture_header {
        r.f(5); // seq_level_idx[0]
        s.operating_points.push((0, false));
    } else {
        let timing_info_present = r.flag();
        let mut buffer_delay_length = 0;
        if timing_info_present {
            r.f(32);
            r.f(32);
            s.equal_picture_interval = r.flag();
            if s.equal_picture_interval {
                r.uvlc();
            }
            s.decoder_model_info_present = r.flag();
            if s.decoder_model_info_present {
                buffer_delay_length = r.f(5) + 1;
                r.f(32);
                s.buffer_removal_time_length = r.f(5) + 1;
                s.frame_presentation_time_length = r.f(5) + 1;
            }
        }
        let initial_display_delay_present = r.flag();
        let count = r.f(5) + 1;
        for _ in 0..count {
            let idc = r.f(12);
            let level = r.f(5);
            if level > 7 {
                r.f(1);
            }
            let mut model = false;
            if s.decoder_model_info_present {
                model = r.flag();
                if model {
                    r.f(buffer_delay_length);
                    r.f(buffer_delay_length);
                    r.f(1);
                }
            }
            if initial_display_delay_present && r.flag() {
                r.f(4);
            }
            s.operating_points.push((idc, model));
        }
    }
    // choose_operating_point(): the first (highest quality) one.
    s.operating_point_idc = s.operating_points[0].0;
    s.frame_width_bits = r.f(4) + 1;
    s.frame_height_bits = r.f(4) + 1;
    s.max_frame_width = r.f(s.frame_width_bits) + 1;
    s.max_frame_height = r.f(s.frame_height_bits) + 1;
    if !s.reduced_still_picture_header {
        s.frame_id_numbers_present = r.flag();
    }
    if s.frame_id_numbers_present {
        s.delta_frame_id_length = r.f(4) + 2;
        s.additional_frame_id_length = r.f(3) + 1;
    }
    s.use_128x128_superblock = r.flag();
    s.enable_filter_intra = r.flag();
    s.enable_intra_edge_filter = r.flag();
    if s.reduced_still_picture_header {
        s.force_screen_content_tools = SELECT;
        s.force_integer_mv = SELECT;
    } else {
        r.f(4); // interintra, masked compound, warped motion, dual filter
        s.enable_order_hint = r.flag();
        if s.enable_order_hint {
            r.f(2); // jnt_comp, ref_frame_mvs
        }
        s.force_screen_content_tools = if r.flag() { SELECT } else { r.f(1) };
        s.force_integer_mv = if s.force_screen_content_tools > 0 {
            if r.flag() { SELECT } else { r.f(1) }
        } else {
            SELECT
        };
        if s.enable_order_hint {
            s.order_hint_bits = r.f(3) + 1;
        }
    }
    s.enable_superres = r.flag();
    s.enable_cdef = r.flag();
    s.enable_restoration = r.flag();
    // color_config( )
    let high_bitdepth = r.flag();
    s.bit_depth = if s.profile == 2 && high_bitdepth {
        if r.flag() { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    s.mono_chrome = if s.profile == 1 { false } else { r.flag() };
    s.color_description_present = r.flag();
    if s.color_description_present {
        s.color_primaries = r.f(8);
        s.transfer_characteristics = r.f(8);
        s.matrix_coefficients = r.f(8);
    } else {
        s.color_primaries = 2;
        s.transfer_characteristics = 2;
        s.matrix_coefficients = 2;
    }
    if s.mono_chrome {
        s.color_range = r.flag();
        s.subsampling_x = 1;
        s.subsampling_y = 1;
        s.separate_uv_delta_q = false;
    } else {
        if s.color_primaries == 1 && s.transfer_characteristics == 13 && s.matrix_coefficients == 0 {
            s.color_range = true;
        } else {
            s.color_range = r.flag();
            match s.profile {
                0 => (s.subsampling_x, s.subsampling_y) = (1, 1),
                1 => (s.subsampling_x, s.subsampling_y) = (0, 0),
                _ => {
                    if s.bit_depth == 12 {
                        s.subsampling_x = r.f(1);
                        s.subsampling_y = if s.subsampling_x == 1 { r.f(1) } else { 0 };
                    } else {
                        s.subsampling_x = 1;
                        s.subsampling_y = 0;
                    }
                }
            }
            if s.subsampling_x == 1 && s.subsampling_y == 1 {
                r.f(2); // chroma_sample_position
            }
        }
        s.separate_uv_delta_q = r.flag();
    }
    s.film_grain_params_present = r.flag();
    if r.overrun {
        return Err(ImageError::Truncated);
    }
    Ok(s)
}

/// One OBU: (type, temporal id, spatial id, payload).
struct Obu<'a> {
    kind: u32,
    extension: Option<(u32, u32)>,
    payload: &'a [u8],
}

fn next_obu<'a>(data: &mut &'a [u8]) -> Result<Option<Obu<'a>>, ImageError> {
    if data.is_empty() {
        return Ok(None);
    }
    let header = data[0];
    if header & 0x80 != 0 {
        return Err(ImageError::Invalid("AV1 OBU forbidden bit"));
    }
    let kind = u32::from(header >> 3) & 15;
    let has_extension = header & 4 != 0;
    let has_size = header & 2 != 0;
    let mut at = 1;
    let mut extension = None;
    if has_extension {
        let e = *data.get(1).ok_or(ImageError::Truncated)?;
        extension = Some((u32::from(e >> 5), u32::from(e >> 3) & 3));
        at = 2;
    }
    let size = if has_size {
        let (v, n) = leb128(&data[at.min(data.len())..]).ok_or(ImageError::Truncated)?;
        at += n;
        usize::try_from(v).map_err(|_| ImageError::Truncated)?
    } else {
        data.len().saturating_sub(at)
    };
    let end = at.checked_add(size).ok_or(ImageError::Truncated)?;
    if at > data.len() {
        return Err(ImageError::Truncated);
    }
    // A truncated last OBU keeps what there is: a partial tile still
    // decodes its top rows.
    let payload = &data[at..end.min(data.len())];
    *data = &data[end.min(data.len())..];
    Ok(Some(Obu { kind, extension, payload }))
}

/// Decode the key frame of an AVIF item. `config` is the `av1C` box payload
/// (it may hold sequence header OBUs), `data` the item's OBUs.
pub(crate) fn decode_image(config: &[u8], data: &[u8]) -> Result<Planes, ImageError> {
    decode_frame(config, data)?.finish()
}

/// Everything up to the post filters.
fn decode_frame(config: &[u8], data: &[u8]) -> Result<decode::FrameDecoder, ImageError> {
    let mut seq: Option<Sequence> = None;
    // av1C: marker/version, profile/level, flags, presentation delay; then
    // configOBUs.
    if config.len() > 4 {
        let mut obus = &config[4..];
        while let Ok(Some(obu)) = next_obu(&mut obus) {
            if obu.kind == OBU_SEQUENCE_HEADER {
                seq = parse_sequence_header(&mut BitReader::new(obu.payload)).ok();
            }
        }
    }
    let mut obus = data;
    let mut frame: Option<decode::FrameDecoder> = None;
    while let Some(obu) = next_obu(&mut obus)? {
        if let (Some((temporal, spatial)), Some(s)) = (obu.extension, seq.as_ref())
            && obu.kind != OBU_SEQUENCE_HEADER
            && obu.kind != OBU_TEMPORAL_DELIMITER
            && s.operating_point_idc != 0
        {
            let in_temporal = (s.operating_point_idc >> temporal) & 1 != 0;
            let in_spatial = (s.operating_point_idc >> (spatial + 8)) & 1 != 0;
            if !in_temporal || !in_spatial {
                continue;
            }
        }
        match obu.kind {
            OBU_SEQUENCE_HEADER => {
                let s = parse_sequence_header(&mut BitReader::new(obu.payload))?;
                if frame.is_none() {
                    seq = Some(s);
                }
            }
            OBU_FRAME_HEADER | OBU_REDUNDANT_FRAME_HEADER | OBU_FRAME => {
                if frame.is_some() {
                    // A redundant copy of the header, or the next frame.
                    if obu.kind == OBU_FRAME {
                        break;
                    }
                    continue;
                }
                let s = seq.as_ref().ok_or(ImageError::Invalid("AV1 frame before sequence header"))?;
                let mut r = BitReader::new(obu.payload);
                let header = decode::FrameHeader::parse(&mut r, s, obu.extension)?;
                let mut f = decode::FrameDecoder::new(s.clone(), header)?;
                if obu.kind == OBU_FRAME {
                    #[cfg(test)]
                    trace::push(|| format!("A {}", r.position()));
                    r.byte_align();
                    let at = r.position() / 8;
                    #[cfg(test)]
                    trace::push(|| format!("H {at}"));
                    f.tile_group(&obu.payload[at.min(obu.payload.len())..])?;
                }
                frame = Some(f);
            }
            OBU_TILE_GROUP => {
                if let Some(f) = frame.as_mut() {
                    if f.complete() {
                        break;
                    }
                    f.tile_group(obu.payload)?;
                }
            }
            _ => {}
        }
        if frame.as_ref().is_some_and(|f| f.complete()) {
            break;
        }
    }
    frame.ok_or(ImageError::Invalid("AV1 data without a frame"))
}

/// The planes the decoder outputs, in the crate's common form.
pub(crate) fn make_planes(seq: &Sequence, width: u32, height: u32, y: Vec<u16>, u: Vec<u16>, v: Vec<u16>) -> Planes {
    let chroma = if seq.mono_chrome {
        Chroma::Mono
    } else {
        match (seq.subsampling_x, seq.subsampling_y) {
            (1, 1) => Chroma::Yuv420,
            (1, 0) => Chroma::Yuv422,
            _ => Chroma::Yuv444,
        }
    };
    let colour = seq.color_description_present.then_some((
        seq.color_primaries as u8,
        seq.transfer_characteristics as u8,
        seq.matrix_coefficients as u8,
        seq.color_range,
    ));
    // Without a colour description only the range is known.
    let colour = colour.or(Some((2, 2, 2, seq.color_range)));
    Planes { width, height, bit_depth: seq.bit_depth as u8, chroma, y, u, v, colour }
}

#[cfg(test)]
mod tests;

/// A log of what the decoder read, for tests that rewrite bitstreams:
/// every symbol with its CDF before adaptation (`S symbol cdf...`), the bit
/// position of `delta_lf_multi` in the frame header (`B`), the byte where
/// an OBU_FRAME's tile data starts (`H`) and where its header ends (`A`,
/// in bits), where error_resilient_mode (`E`) and refresh_frame_flags (`R`)
/// are or would be read, and around each delta lf read (`D begin`, `D end`).
#[cfg(test)]
pub(crate) mod trace {
    use std::cell::RefCell;

    thread_local! {
        pub static LOG: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    pub fn push(f: impl FnOnce() -> String) {
        LOG.with(|l| {
            if let Some(v) = l.borrow_mut().as_mut() {
                v.push(f());
            }
        });
    }
}
