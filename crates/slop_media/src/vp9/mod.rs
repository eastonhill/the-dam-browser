//! VP9 video decoder.
//!
//! Implements the *VP9 Bitstream & Decoding Process Specification v0.6*
//! for profile 0 (8-bit, 4:2:0): key frames, intra-only frames and inter
//! frames.
//!
//! * superframe splitting (Annex B) and `show_existing_frame`;
//! * the uncompressed header (module `header`): frame and render size
//!   (also copied from a reference), reference selection and sign bias,
//!   interpolation filter, loop filter, quantizer, segmentation and tile
//!   parameters;
//! * the compressed header (module `probs`): transform mode, reference mode
//!   and forward updates of every probability (coefficients, modes,
//!   references, filters, partitions, motion vectors), backward adaptation
//!   of all of them after the frame, and the four saved probability
//!   contexts;
//! * tiles, the partition tree, intra and inter mode info, coefficient
//!   token decoding with its contexts (module `decode`);
//! * intra prediction with all ten modes (module `intra`);
//! * motion vector prediction from neighbouring blocks and the previous
//!   frame, NEARESTMV / NEARMV / ZEROMV / NEWMV, sub-8x8 vectors (module
//!   `mvref`);
//! * motion compensation with the regular, smooth and sharp 8-tap filters
//!   and the bilinear one, compound (two reference) prediction, and
//!   references of another size (module `inter`);
//! * the DCT/ADST inverse transforms from 4x4 to 32x32 and the lossless
//!   Walsh-Hadamard transform (module `transform`);
//! * the loop filter with reference and mode deltas (module `loopfilter`);
//! * segmentation (quantizer, loop filter level, reference and skip
//!   features, predicted segmentation maps).
//!
//! Profiles 1 to 3 (high bit depth, 4:4:4) return [`Error::Unsupported`].
//!
//! ```no_run
//! use slop_media::vp9::Decoder;
//! # let packets: Vec<Vec<u8>> = Vec::new();
//! let mut decoder = Decoder::new();
//! for packet in &packets {
//!     if let Some(frame) = decoder.decode(packet).unwrap() {
//!         println!("{}x{} frame, {} luma bytes", frame.width, frame.height, frame.y.len());
//!     }
//! }
//! ```

mod bits;
mod decode;
mod header;
mod inter;
mod intra;
mod loopfilter;
mod mvref;
mod probs;
mod tables;
mod transform;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;

use decode::{FrameBuffer, FrameDecoder, InterInputs, RefSlot};
use header::{FrameHeader, PersistentParams, NUM_REF_FRAMES};
use inter::Scale;
use mvref::PrevMv;
use probs::FrameContext;

/// Why a frame could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The data ended before the syntax did.
    Truncated,
    /// The bitstream breaks a rule of the specification.
    Invalid(&'static str),
    /// Valid VP9 that this decoder does not handle yet.
    Unsupported(&'static str),
    /// The frame refers to a reference slot that holds no frame.
    MissingReference,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated => write!(f, "VP9 frame is truncated"),
            Error::Invalid(why) => write!(f, "invalid VP9 bitstream: {why}"),
            Error::Unsupported(what) => write!(f, "unsupported VP9 feature: {what}"),
            Error::MissingReference => write!(f, "VP9 frame refers to an empty reference slot"),
        }
    }
}

impl std::error::Error for Error {}

/// A decoded picture in planar YUV 4:2:0.
///
/// The planes are tightly packed: `y` has `width * height` bytes, `u` and
/// `v` have `chroma_width() * chroma_height()` bytes each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Coded size in pixels.
    pub width: u32,
    pub height: u32,
    /// Size the frame is meant to be displayed at (`render_size()`); a
    /// player scales the picture to it.
    pub render_width: u32,
    pub render_height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Frame {
    /// Width of the chroma planes.
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }
    /// Height of the chroma planes.
    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }
}

/// A frame held in a reference slot, padded to whole superblocks.
#[derive(Debug)]
struct RefFrame {
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
    buffer: FrameBuffer,
}

impl RefFrame {
    fn to_output(&self) -> Frame {
        let crop = |plane: usize, w: usize, h: usize| {
            let stride = self.buffer.strides[plane];
            let mut out = Vec::with_capacity(w * h);
            for row in 0..h {
                out.extend_from_slice(&self.buffer.planes[plane][row * stride..row * stride + w]);
            }
            out
        };
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        Frame {
            width: self.width,
            height: self.height,
            render_width: self.render_width,
            render_height: self.render_height,
            y: crop(0, w, h),
            u: crop(1, cw, ch),
            v: crop(2, cw, ch),
        }
    }
}

/// Largest frame dimension accepted, to bound memory use on hostile input
/// (VP9 itself allows 65536).
const MAX_DIMENSION: u32 = 16384;

/// Largest frame area accepted, the same as the VP8 decoder's: a few header
/// bytes can declare 16384x16384, which would mean a 400 MB frame buffer
/// (times up to eight reference slots) plus per-block state.
const MAX_PIXELS: usize = crate::vp8::MAX_PIXELS;

/// A VP9 decoder. Feed it one compressed frame (or superframe) at a time,
/// in decode order.
pub struct Decoder {
    refs: [Option<Arc<RefFrame>>; NUM_REF_FRAMES],
    /// The four saved probability contexts.
    contexts: Box<[FrameContext; 4]>,
    persistent: PersistentParams,
    last_frame_was_key: bool,
    /// Size and visibility of the previously decoded frame (`LastWidth`,
    /// `LastHeight`, `last_show_frame`); `show_existing_frame` does not
    /// change them.
    last_size: Option<(u32, u32)>,
    last_show_frame: bool,
    /// Motion vectors and references of the previously decoded frame, one
    /// entry per 8x8 unit (`PrevMvs`, `PrevRefFrames`).
    prev_mvs: Vec<PrevMv>,
    /// The segmentation map carried between frames (`PrevSegmentIds`).
    segment_ids: Vec<u8>,
    /// What the decoded stream used, for the tests to check coverage.
    #[cfg(test)]
    stats: tests::StreamStats,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Decoder {
            refs: Default::default(),
            contexts: Box::new(std::array::from_fn(|_| FrameContext::default())),
            persistent: PersistentParams::default(),
            last_frame_was_key: false,
            last_size: None,
            last_show_frame: false,
            prev_mvs: Vec::new(),
            segment_ids: Vec::new(),
            #[cfg(test)]
            stats: Default::default(),
        }
    }

    /// Decodes one packet (a frame or a superframe) and returns the frame
    /// to show, if any. Superframes usually carry hidden frames followed
    /// by one shown frame; the last shown frame is returned.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>, Error> {
        let mut shown = None;
        for frame in split_superframe(data)? {
            if let Some(f) = self.decode_frame(frame)? {
                shown = Some(f);
            }
        }
        Ok(shown)
    }

    fn decode_frame(&mut self, data: &[u8]) -> Result<Option<Frame>, Error> {
        let ref_sizes = std::array::from_fn(|i| self.refs[i].as_ref().map(|r| (r.width, r.height)));
        let hdr = header::parse_uncompressed_header(data, &mut self.persistent, &ref_sizes)?;
        if hdr.show_existing_frame {
            let frame = self.refs[usize::from(hdr.frame_to_show)].as_ref().ok_or(Error::MissingReference)?;
            return Ok(Some(frame.to_output()));
        }
        if hdr.profile != 0 {
            return Err(Error::Unsupported("profiles other than 0 (high bit depth or 4:4:4)"));
        }
        if hdr.width > MAX_DIMENSION || hdr.height > MAX_DIMENSION {
            return Err(Error::Unsupported("frame larger than 16384 pixels"));
        }
        if hdr.width as usize * hdr.height as usize > MAX_PIXELS {
            return Err(Error::Unsupported("frame has too many pixels"));
        }
        // The references of an inter frame (LAST, GOLDEN, ALTREF), held
        // here so that the frame buffers stay alive while decoding.
        let mut ref_frames: [Option<Arc<RefFrame>>; 3] = Default::default();
        if !hdr.is_intra() {
            for (i, slot) in ref_frames.iter_mut().enumerate() {
                let frame = self.refs[usize::from(hdr.ref_frame_idx[i])].as_ref().ok_or(Error::MissingReference)?;
                *slot = Some(Arc::clone(frame));
            }
        }
        let mi_count = (hdr.mi_rows() * hdr.mi_cols()) as usize;
        let same_size = self.last_size == Some((hdr.width, hdr.height));
        // The segmentation map starts over on a size change and in
        // `setup_past_independence`.
        if !same_size || hdr.is_intra() || hdr.error_resilient_mode || self.segment_ids.len() != mi_count {
            self.segment_ids = vec![0; mi_count];
        }
        // UsePrevFrameMvs: the previous frame had the same size, was shown
        // and this frame does not reset its state.
        let use_prev_mvs = same_size
            && self.last_show_frame
            && !hdr.error_resilient_mode
            && !hdr.is_intra()
            && self.prev_mvs.len() == mi_count;

        let ctx_idx = self.setup_contexts(&hdr);
        let start = hdr.uncompressed_header_size;
        let end = start + hdr.compressed_header_size;
        let compressed = data.get(start..end).ok_or(Error::Truncated)?;
        let mut fc = self.contexts[ctx_idx].clone();
        let ch = probs::read_compressed_header(compressed, &hdr, &mut fc)?;

        let lf = self.persistent.loop_filter.clone();
        let seg = self.persistent.segmentation.clone();
        let mut inputs = InterInputs { prev_segment_ids: &self.segment_ids, ..Default::default() };
        if use_prev_mvs {
            inputs.prev_mvs = Some(&self.prev_mvs);
        }
        for (slot, frame) in inputs.refs.iter_mut().zip(&ref_frames) {
            if let Some(f) = frame {
                *slot = Some(RefSlot {
                    buffer: &f.buffer,
                    width: f.width,
                    height: f.height,
                    scale: Scale::new(f.width, f.height, hdr.width, hdr.height),
                });
            }
        }
        let (buffer, counts, mi, segment_ids) = {
            let mut fd = FrameDecoder::new(&hdr, &seg, &lf, &fc, ch, inputs);
            fd.decode_tiles(&data[end..])?;
            loopfilter::filter_frame(&mut fd.frame, &fd.mi, fd.mi_rows, fd.mi_cols, lf.level, lf.sharpness);
            (fd.frame, fd.counts, fd.mi, fd.segment_ids)
        };

        // Backward adaptation (refresh_probs) and saving of the context.
        if hdr.refresh_frame_context {
            if !hdr.error_resilient_mode && !hdr.frame_parallel_decoding_mode {
                let pre = &self.contexts[ctx_idx];
                let mut adapted = fc.clone();
                probs::adapt_coef_probs(&mut adapted, pre, &counts, hdr.is_intra(), self.last_frame_was_key);
                if !hdr.is_intra() {
                    probs::adapt_noncoef_probs(&mut adapted, pre, &counts, &hdr, ch.tx_mode);
                }
                fc = adapted;
            }
            self.contexts[ctx_idx] = fc;
        }
        self.last_frame_was_key = hdr.key_frame;
        self.last_size = Some((hdr.width, hdr.height));
        self.last_show_frame = hdr.show_frame;
        self.prev_mvs = mi.iter().map(PrevMv::of).collect();
        if seg.enabled {
            self.segment_ids = segment_ids;
        }
        #[cfg(test)]
        self.stats.add(
            &hdr,
            &ch,
            &counts,
            ref_frames.iter().flatten().any(|f| (f.width, f.height) != (hdr.width, hdr.height)),
            &seg,
        );

        let frame = Arc::new(RefFrame {
            width: hdr.width,
            height: hdr.height,
            render_width: hdr.render_width,
            render_height: hdr.render_height,
            buffer,
        });
        for (i, slot) in self.refs.iter_mut().enumerate() {
            if hdr.refresh_frame_flags & (1 << i) != 0 {
                *slot = Some(Arc::clone(&frame));
            }
        }
        Ok(hdr.show_frame.then(|| frame.to_output()))
    }

    /// The probability half of `setup_past_independence` and the context
    /// resets requested by the header. Returns the context index to use.
    fn setup_contexts(&mut self, hdr: &FrameHeader) -> usize {
        if !hdr.reset_probabilities {
            return usize::from(hdr.frame_context_idx);
        }
        if hdr.key_frame || hdr.error_resilient_mode || hdr.reset_frame_context == 3 {
            for c in self.contexts.iter_mut() {
                *c = FrameContext::default();
            }
        } else if hdr.reset_frame_context == 2 {
            self.contexts[usize::from(hdr.frame_context_idx)] = FrameContext::default();
        }
        // Frames that reset their state always use context 0.
        0
    }
}

/// Splits a packet into its frames using the superframe index (Annex B):
/// a trailing marker byte `0b110mmfff` repeated at both ends of a table of
/// `fff + 1` little-endian frame sizes of `mm + 1` bytes each.
pub fn split_superframe(data: &[u8]) -> Result<Vec<&[u8]>, Error> {
    let Some(&marker) = data.last() else {
        return Err(Error::Truncated);
    };
    if marker & 0xe0 == 0xc0 {
        let frames = usize::from(marker & 7) + 1;
        let mag = usize::from((marker >> 3) & 3) + 1;
        let index_size = 2 + mag * frames;
        if data.len() >= index_size && data[data.len() - index_size] == marker {
            let index = &data[data.len() - index_size + 1..data.len() - 1];
            let mut out = Vec::with_capacity(frames);
            let mut pos = 0usize;
            for i in 0..frames {
                let size = index[i * mag..(i + 1) * mag]
                    .iter()
                    .rev()
                    .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
                let end = pos.checked_add(size).ok_or(Error::Truncated)?;
                if end > data.len() - index_size {
                    return Err(Error::Invalid("superframe index larger than the packet"));
                }
                if size > 0 {
                    out.push(&data[pos..end]);
                }
                pos = end;
            }
            return Ok(out);
        }
    }
    Ok(vec![data])
}
