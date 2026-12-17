//! HEVC (ITU-T H.265) decoding of intra pictures, for HEIC still images.
//!
//! What is implemented, from the specification:
//! - `hvcC` (ISO/IEC 14496-15 8.3.3) and length-prefixed NAL units, with
//!   emulation prevention (7.3.1, 7.4.2);
//! - SPS and PPS with their range extensions, VUI colour description,
//!   scaling lists (default and explicit);
//! - slice segment headers: several slices, dependent slice segments,
//!   tiles and wavefront parallel processing (entropy coding sync);
//! - CABAC with the context tables of I slices;
//! - coding quadtree, intra modes, PCM, transform skip, transquant bypass,
//!   sign data hiding, cu_qp_delta and chroma QP offsets (also the CU-level
//!   lists of the range extensions), cross-component prediction, implicit
//!   RDPCM, transform-skip rotation and contexts, persistent Rice adaptation,
//!   CABAC bypass alignment;
//! - intra prediction (planar, DC, angular; reference substitution and
//!   smoothing, strong intra smoothing), 4x4 DST and 4..32 DCT;
//! - deblocking and SAO;
//! - 4:0:0, 4:2:0, 4:2:2 and 4:4:4, 8 to 16 bits.
//!
//! Not supported: inter slices (P/B), separate colour planes, extended
//! precision processing, screen content coding, layers other than the base
//! layer.
//!
//! Tests: `tests/data/hevc_generate.py` (x265 streams) and
//! `tests/data/hevc_writer.py` (our own bitstream writer, for tiles, PCM,
//! dependent slices and the range extensions); notes and the deviations
//! found in the reference decoders are in `research/images/hevc.md`.

// The sample loops index several arrays with the same position.
#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

mod bits;
mod cabac;
mod decode;
mod filter;
mod intra;
mod params;
mod slice;
mod transform;
#[cfg(test)]
mod tests;

use crate::ImageError;
use crate::yuv::{Chroma, Planes};
use params::{Pps, Sps};

/// NAL units of an `hvcC` box payload, and the size of the NAL length
/// fields of the samples.
fn parse_hvcc(config: &[u8]) -> Result<(Vec<&[u8]>, usize), ImageError> {
    const BAD: ImageError = ImageError::Invalid("hvcC");
    if config.len() < 23 {
        return Err(ImageError::Truncated);
    }
    if config[0] != 1 {
        return Err(BAD);
    }
    let length_size = usize::from(config[21] & 3) + 1;
    if length_size == 3 {
        return Err(BAD);
    }
    let arrays = config[22];
    let mut pos = 23;
    let mut nals = Vec::new();
    for _ in 0..arrays {
        if pos + 3 > config.len() {
            return Err(ImageError::Truncated);
        }
        let count = usize::from(u16::from_be_bytes([config[pos + 1], config[pos + 2]]));
        pos += 3;
        for _ in 0..count {
            if pos + 2 > config.len() {
                return Err(ImageError::Truncated);
            }
            let len = usize::from(u16::from_be_bytes([config[pos], config[pos + 1]]));
            pos += 2;
            if pos + len > config.len() {
                return Err(ImageError::Truncated);
            }
            nals.push(&config[pos..pos + len]);
            pos += len;
        }
    }
    Ok((nals, length_size))
}

/// Splits length-prefixed NAL units; a truncated last one is kept as far
/// as it goes.
fn split_nals(data: &[u8], length_size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + length_size <= data.len() {
        let mut len = 0usize;
        for &b in &data[pos..pos + length_size] {
            len = (len << 8) | usize::from(b);
        }
        pos += length_size;
        let end = pos.saturating_add(len).min(data.len());
        out.push(&data[pos..end]);
        pos = end;
    }
    out
}

/// Decode an HEVC coded image item. `config` is the `hvcC` box payload
/// (it holds the VPS, SPS and PPS NAL units), `data` the item's NAL units,
/// each prefixed by its length (of `lengthSizeMinusOne + 1` bytes).
#[allow(dead_code)] // called by the HEIF container
pub(crate) fn decode_image(config: &[u8], data: &[u8]) -> Result<Planes, ImageError> {
    let (config_nals, length_size) = parse_hvcc(config)?;
    let mut nals = config_nals;
    nals.extend(split_nals(data, length_size));

    let mut spss: Vec<Option<Sps>> = vec![None; 16];
    let mut ppss: Vec<Option<Pps>> = vec![None; 64];
    // Parameter sets first (they may also come in-band, before the slices).
    for nal in &nals {
        if nal.len() < 2 || nal[0] & 0x80 != 0 || (nal[0] & 1) != 0 || nal[1] >> 3 != 0 {
            continue; // forbidden bit, or not the base layer
        }
        let kind = (nal[0] >> 1) & 63;
        if kind == 33 {
            let sps = params::parse_sps(&bits::unescape(&nal[2..]))?;
            let id = sps.id as usize;
            spss[id] = Some(sps);
        }
    }
    for nal in &nals {
        if nal.len() < 2 || nal[0] & 0x80 != 0 || (nal[0] & 1) != 0 || nal[1] >> 3 != 0 {
            continue;
        }
        if (nal[0] >> 1) & 63 == 34 {
            let pps = params::parse_pps(&bits::unescape(&nal[2..]))?;
            let id = pps.id as usize;
            ppss[id] = Some(pps);
        }
    }

    let mut decoder: Option<decode::PicDecoder> = None;
    let mut pic_pps: Option<u32> = None;
    let mut first_error = None;
    for nal in &nals {
        if nal.len() < 3 || nal[0] & 0x80 != 0 || (nal[0] & 1) != 0 || nal[1] >> 3 != 0 {
            continue;
        }
        let kind = (nal[0] >> 1) & 63;
        if kind > 21 || (10..16).contains(&kind) {
            continue; // not a slice segment of a known type
        }
        let rbsp = bits::unescape(&nal[2..]);
        let pps_id = slice::peek_pps_id(&rbsp, kind);
        let Some(pps) = ppss.get(pps_id as usize).and_then(|p| p.as_ref()) else {
            first_error.get_or_insert(ImageError::Invalid("HEVC: missing PPS"));
            continue;
        };
        let Some(sps) = spss[pps.sps_id as usize].as_ref() else {
            first_error.get_or_insert(ImageError::Invalid("HEVC: missing SPS"));
            continue;
        };
        let header = match slice::parse(&rbsp, kind, sps, pps) {
            Ok(h) => h,
            Err(e) => {
                first_error.get_or_insert(e);
                continue;
            }
        };
        if header.first_in_pic && decoder.is_some() {
            break; // a second picture: only the first one is wanted
        }
        if decoder.is_none() {
            if !header.first_in_pic {
                first_error.get_or_insert(ImageError::Invalid("HEVC: picture does not start with its first slice"));
                continue;
            }
            let pixels = u64::from(sps.width) * u64::from(sps.height);
            if pixels > crate::MAX_PIXELS {
                return Err(ImageError::BadDimensions);
            }
            decoder = Some(decode::PicDecoder::new(sps, pps)?);
            pic_pps = Some(pps_id);
        } else if pic_pps != Some(pps_id) {
            first_error.get_or_insert(ImageError::Unsupported("HEVC: slices with different PPSs"));
            continue;
        }
        let dec = decoder.as_mut().unwrap();
        if let Err(e) = dec.decode_segment(&header, &rbsp) {
            first_error.get_or_insert(e);
        }

    }
    let Some(mut dec) = decoder else {
        return Err(first_error.unwrap_or(ImageError::Invalid("HEVC: no picture")));
    };
    if dec.segments_decoded == 0 {
        return Err(first_error.unwrap_or(ImageError::Invalid("HEVC: no picture")));
    }
    let pps = ppss[pic_pps.unwrap() as usize].as_ref().unwrap();
    let sps = spss[pps.sps_id as usize].as_ref().unwrap();
    #[cfg(test)]
    let skip = tests::SKIP_FILTERS.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(test))]
    let skip = 0;
    if skip != 1 {
        filter::deblock(&mut dec.frame, sps, pps);
    }
    if sps.sao_enabled && skip == 0 {
        filter::sao(&mut dec.frame, sps, pps);
    }
    Ok(crop(dec.frame, sps))
}

/// Cuts the conformance window out of the decoded planes.
fn crop(frame: decode::Frame, sps: &Sps) -> Planes {
    let [left, right, top, bottom] = sps.conf_win;
    let width = sps.width - left - right;
    let height = sps.height - top - bottom;
    let chroma = match sps.chroma_array_type {
        0 => Chroma::Mono,
        1 => Chroma::Yuv420,
        2 => Chroma::Yuv422,
        _ => Chroma::Yuv444,
    };
    let cut = |plane: &[u16], stride: usize, x0: usize, y0: usize, w: usize, h: usize| -> Vec<u16> {
        let mut out = Vec::with_capacity(w * h);
        for y in y0..y0 + h {
            out.extend_from_slice(&plane[y * stride + x0..y * stride + x0 + w]);
        }
        out
    };
    let [py, pu, pv] = &frame.planes;
    let y = cut(py, frame.width[0], left as usize, top as usize, width as usize, height as usize);
    let (u, v) = if chroma == Chroma::Mono {
        (Vec::new(), Vec::new())
    } else {
        let (sw, sh) = (sps.sub_width, sps.sub_height);
        let (x0, y0, w, h) = ((left / sw) as usize, (top / sh) as usize, (width / sw) as usize, (height / sh) as usize);
        (cut(pu, frame.width[1], x0, y0, w, h), cut(pv, frame.width[2], x0, y0, w, h))
    };
    Planes {
        width,
        height,
        bit_depth: sps.bit_depth_y.max(sps.bit_depth_c) as u8,
        chroma,
        y,
        u,
        v,
        colour: sps.colour,
    }
}
