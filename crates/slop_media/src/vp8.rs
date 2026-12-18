//! VP8 video decoding (RFC 6386): key frames and inter frames.
//!
//! Feed [`Decoder::decode`] one compressed frame at a time (a WebM
//! `SimpleBlock` payload, for instance) and it returns the picture to show
//! as planar YUV 4:2:0 ([`Frame`]); [`Frame::to_rgba`] converts it.
//!
//! What lives where:
//!
//! - Shared with the WebP decoder in `slop_image` (`slop_image::vp8`): the
//!   boolean decoder (section 7), coefficient tokens and dequantisation
//!   (sections 13-14), inverse transforms (14.3-14.4), intra prediction (12),
//!   the loop filters (15) and YUV to RGBA.
//! - Here: the frame header with everything that persists between frames
//!   (section 9: probabilities saved or kept, segmentation, loop filter
//!   deltas, reference frame updates and sign biases), macroblock modes and
//!   motion vectors ([`modes`], sections 16-17), motion compensation with the
//!   six-tap and bilinear filters ([`inter`], section 18), and running it
//!   all frame after frame with the last, golden and altref references.
//!
//! Where the RFC's prose and libvpx could be read differently, this follows
//! libvpx, which is what streams are encoded against: intra prediction in
//! inter frames uses unfiltered neighbours and the same 127/129 frame edges
//! as key frames; the loop filter's high edge variance threshold differs
//! between key and inter frames; `copy_buffer_to_arf` is applied before
//! `copy_buffer_to_gf`.
//!
//! Not supported: the horizontal and vertical scaling hints of the key frame
//! header (the frame is returned at its coded size; scaling is the
//! player's business), and error concealment of damaged frames: a frame
//! whose partitions are cut short is an error, and missing bits within a
//! partition read as zeros.

mod inter;
mod modes;
#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;

use slop_image::vp8::{
    AC_TABLE, BPS, BoolDecoder, COEFF_UPDATE_PROBS, DC_PRED, DC_TABLE, DEFAULT_COEFF_PROBS,
    FilterInfo, Probs, Quant, UV_ORIGIN, Y_ORIGIN, add_residual, check_mode, normal_filter_mb,
    predict_4x4, predict_large, read_residuals, simple_filter_mb, yuv420_to_rgba,
};

use inter::{Filter, RefPlane};
use modes::{ALTREF_FRAME, GOLDEN_FRAME, HeaderProbs, INTRA_FRAME, MbInfo, MbMode, Neighbourhood};

/// Frames with more pixels than this are refused (8K is about 33 million).
pub const MAX_PIXELS: usize = 36 * 1024 * 1024;

/// Why a frame could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The frame ends before its headers or partitions do.
    Truncated,
    /// The frame breaks the format's rules.
    Invalid(&'static str),
    /// A valid frame using something not implemented.
    Unsupported(&'static str),
    /// An inter frame came before any key frame.
    NoKeyFrame,
    /// Zero-sized, or more than [`MAX_PIXELS`].
    BadDimensions,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Truncated => write!(f, "VP8 frame is truncated"),
            Error::Invalid(what) => write!(f, "invalid VP8 frame: {what}"),
            Error::Unsupported(what) => write!(f, "unsupported VP8 feature: {what}"),
            Error::NoKeyFrame => write!(f, "VP8 inter frame without a preceding key frame"),
            Error::BadDimensions => write!(f, "VP8 frame size out of range"),
        }
    }
}

impl std::error::Error for Error {}

/// A decoded picture: 8-bit YUV 4:2:0, BT.601 limited range.
///
/// The planes are macroblock-aligned: `y` has `y_stride` (the width rounded
/// up to 16) bytes per row and as many rows as the height rounded up to 16;
/// `u` and `v` have half of each. Only the top-left `width` x `height` (and
/// `width.div_ceil(2)` x `height.div_ceil(2)` of chroma) is the picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

impl Frame {
    fn blank(width: usize, height: usize) -> Frame {
        let (mb_w, mb_h) = (width.div_ceil(16), height.div_ceil(16));
        Frame {
            width,
            height,
            y: vec![0; mb_w * 16 * mb_h * 16],
            u: vec![0; mb_w * 8 * mb_h * 8],
            v: vec![0; mb_w * 8 * mb_h * 8],
            y_stride: mb_w * 16,
            uv_stride: mb_w * 8,
        }
    }

    /// Convert to 8-bit RGBA (alpha 255), `width * height * 4` bytes, with
    /// the same chroma upsampling and colour maths as lossy WebP.
    pub fn to_rgba(&self) -> Vec<u8> {
        let mut out = vec![0; self.width * self.height * 4];
        self.to_rgba_into(&mut out);
        out
    }

    /// [`Frame::to_rgba`] into a buffer of at least `width * height * 4`
    /// bytes (does nothing if it is smaller).
    pub fn to_rgba_into(&self, out: &mut [u8]) {
        let planes = [&self.y[..], &self.u[..], &self.v[..]];
        yuv420_to_rgba(
            planes,
            [self.y_stride, self.uv_stride],
            self.width,
            self.height,
            self.height,
            out,
        );
    }

    fn plane(&self, i: usize) -> RefPlane<'_> {
        let (data, stride) = match i {
            0 => (&self.y, self.y_stride),
            1 => (&self.u, self.uv_stride),
            _ => (&self.v, self.uv_stride),
        };
        RefPlane {
            data,
            stride,
            width: stride,
            height: data.len() / stride,
        }
    }
}

/// Probabilities that carry over from frame to frame (section 9.7): kept
/// after a frame that sets `refresh_entropy_probs`, restored to what they
/// were before it otherwise.
#[derive(Clone)]
struct EntropyProbs {
    coeff: [Probs; 4],
    ymode: [u8; 4],
    uv_mode: [u8; 3],
    mv: [[u8; modes::MV_PROB_COUNT]; 2],
}

impl Default for EntropyProbs {
    fn default() -> Self {
        EntropyProbs {
            coeff: DEFAULT_COEFF_PROBS,
            ymode: modes::DEFAULT_YMODE_PROBS,
            uv_mode: modes::DEFAULT_UV_MODE_PROBS,
            mv: modes::DEFAULT_MV_PROBS,
        }
    }
}

/// Header state that persists between frames until a frame changes it; a
/// key frame resets it (libvpx `init_frame`).
#[derive(Clone, Default)]
struct State {
    probs: EntropyProbs,
    /// Section 9.3: segment quantizer and filter level values, and whether
    /// they replace the frame's (absolute) or add to them.
    segment_absolute: bool,
    segment_quant: [i32; 4],
    segment_filter: [i32; 4],
    /// Section 9.6: loop filter adjustments by reference frame and mode.
    ref_lf_delta: [i32; 4],
    mode_lf_delta: [i32; 4],
    /// Section 9.7, `sign_bias_golden` and `sign_bias_alternate`.
    sign_bias: [bool; 4],
}

/// Everything read from one frame header.
struct Header {
    key_frame: bool,
    show: bool,
    filter: Filter,
    full_pixel: bool,
    segmentation: bool,
    update_segment_map: bool,
    segment_tree_probs: [u8; 3],
    simple_filter: bool,
    filter_level: i32,
    sharpness: i32,
    lf_delta_enabled: bool,
    quants: [Quant; 4],
    refresh_golden: bool,
    refresh_altref: bool,
    copy_to_golden: u8,
    copy_to_altref: u8,
    refresh_last: bool,
    prob_skip: Option<u8>,
    prob_intra: u8,
    prob_last: u8,
    prob_golden: u8,
}

/// A VP8 decoder: keeps the reference frames and the persistent header
/// state between calls to [`Decoder::decode`].
#[derive(Default)]
pub struct Decoder {
    width: usize,
    height: usize,
    mb_w: usize,
    mb_h: usize,
    state: State,
    /// Each macroblock's segment, which persists until a frame updates the
    /// map (or a key frame resets it).
    segment_map: Vec<u8>,
    /// This frame's macroblock headers (above and left neighbours).
    infos: Vec<MbInfo>,
    /// The last, golden and altref frames, indexed by `*_FRAME - 1`.
    refs: [Option<Arc<Frame>>; 3],
    /// The last frame returned for display.
    shown: Option<Arc<Frame>>,
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// The size from the last key frame, or `(0, 0)` before one.
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Decode one compressed frame. Returns the picture to display, or
    /// `None` for a frame that is only decoded as a reference (`show_frame`
    /// clear, typically an altref frame). An empty frame (a "dropped" frame
    /// in a container) shows the previous picture again.
    ///
    /// On error nothing changes, so the next key frame (or, with luck,
    /// inter frame) still decodes.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Arc<Frame>>, Error> {
        if data.is_empty() {
            return self.shown.clone().map(Some).ok_or(Error::NoKeyFrame);
        }
        // Section 9.1, the uncompressed data chunk: a 3-byte tag, and on key
        // frames a start code and the size.
        if data.len() < 3 {
            return Err(Error::Truncated);
        }
        let tag = u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16;
        let key_frame = tag & 1 == 0;
        let version = (tag >> 1) & 7;
        let show = (tag >> 4) & 1 == 1;
        let first_size = (tag >> 5) as usize;
        if version > 3 {
            return Err(Error::Unsupported("version above 3"));
        }
        let mut rest = &data[3..];
        let mut size = (self.width, self.height);
        let references = if key_frame {
            if rest.len() < 7 {
                return Err(Error::Truncated);
            }
            if rest[..3] != [0x9d, 0x01, 0x2a] {
                return Err(Error::Invalid("start code"));
            }
            // The top two bits of each are scaling hints, ignored.
            let width = usize::from(u16::from_le_bytes([rest[3], rest[4]]) & 0x3fff);
            let height = usize::from(u16::from_le_bytes([rest[5], rest[6]]) & 0x3fff);
            if width == 0 || height == 0 || width * height > MAX_PIXELS {
                return Err(Error::BadDimensions);
            }
            size = (width, height);
            rest = &rest[7..];
            None
        } else {
            // A key frame sets all three references, so they are all there
            // or none is.
            match &self.refs {
                [Some(last), Some(golden), Some(altref)] => {
                    Some([last.clone(), golden.clone(), altref.clone()])
                }
                _ => return Err(Error::NoKeyFrame),
            }
        };
        if first_size == 0 || first_size > rest.len() {
            return Err(Error::Truncated);
        }
        // Keyframe macroblock modes use fixed RFC 6386 probabilities (~1.67 bits/MB
        // minimum), so a tiny first partition cannot encode a huge frame. Reject
        // before allocating multi-megabyte frame buffers.
        if key_frame {
            let mb_count = size.0.div_ceil(16) * size.1.div_ceil(16);
            if first_size.saturating_add(16) < mb_count / 16 {
                return Err(Error::Truncated);
            }
        }
        let (first, rest) = rest.split_at(first_size);
        let mut br = BoolDecoder::new(first);

        // Work on a copy of the persistent state, committed once the frame
        // is known to be whole. A key frame starts from the defaults.
        let mut state = if key_frame {
            State::default()
        } else {
            self.state.clone()
        };
        let (header, num_parts, saved_probs) =
            read_header(&mut br, &mut state, key_frame, version, show)?;
        let mut parts = split_partitions(rest, num_parts)?;

        if key_frame && (size != (self.width, self.height) || self.segment_map.is_empty()) {
            self.width = size.0;
            self.height = size.1;
            self.mb_w = size.0.div_ceil(16);
            self.mb_h = size.1.div_ceil(16);
            self.segment_map = vec![0; self.mb_w * self.mb_h];
            self.infos = vec![MbInfo::OUTSIDE; self.mb_w * self.mb_h];
        }
        let mut frame =
            self.decode_macroblocks(&header, &state, references.as_ref(), &mut br, &mut parts)?;
        loop_filter(&mut frame, &self.filter_infos(&header, &state));
        let frame = Arc::new(frame);

        // Section 9.7: keep this frame's probabilities, or go back to those
        // from before it.
        if let Some(saved) = saved_probs {
            state.probs = saved;
        }
        self.state = state;
        self.update_references(&header, &frame);
        if header.show {
            self.shown = Some(frame.clone());
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }

    /// Sections 9.7 and 9.8: which references the new frame replaces, after
    /// the copies between references (altref first, as libvpx does).
    fn update_references(&mut self, h: &Header, frame: &Arc<Frame>) {
        let [last, golden, altref] = &mut self.refs;
        if h.key_frame {
            for r in [last, golden, altref] {
                *r = Some(frame.clone());
            }
            return;
        }
        match h.copy_to_altref {
            1 => *altref = last.clone(),
            2 => *altref = golden.clone(),
            _ => {}
        }
        match h.copy_to_golden {
            1 => *golden = last.clone(),
            2 => *golden = altref.clone(),
            _ => {}
        }
        if h.refresh_golden {
            *golden = Some(frame.clone());
        }
        if h.refresh_altref {
            *altref = Some(frame.clone());
        }
        if h.refresh_last {
            *last = Some(frame.clone());
        }
    }

    /// Section 15.1 and 9.6: each macroblock's loop filter parameters, from
    /// the headers decoded this frame. Empty when the frame is not filtered.
    fn filter_infos(&self, h: &Header, st: &State) -> Vec<MbFilter> {
        if h.filter_level == 0 {
            return Vec::new();
        }
        self.infos
            .iter()
            .map(|mb| {
                let level = filter_level(h, st, usize::from(mb.segment), mb.ref_frame, mb.mode);
                // Edges between 4x4 blocks are skipped for whole-macroblock
                // predictions without coefficients (libvpx's rule).
                let inner = !mb.mode.has_y2() || mb.has_coeffs;
                filter_info(level, h.sharpness, h.key_frame, inner, h.simple_filter)
            })
            .collect()
    }

    /// Sections 19.3, 13, 12 and 18: every macroblock's header, residual
    /// and prediction, into a new (unfiltered) frame.
    fn decode_macroblocks(
        &mut self,
        h: &Header,
        st: &State,
        refs: Option<&[Arc<Frame>; 3]>,
        br: &mut BoolDecoder,
        parts: &mut [BoolDecoder],
    ) -> Result<Frame, Error> {
        let (mb_w, mb_h) = (self.mb_w, self.mb_h);
        let mut frame = Frame::blank(self.width, self.height);
        let (ys, uvs) = (frame.y_stride, frame.uv_stride);
        let probs = HeaderProbs {
            last: h.prob_last,
            golden: h.prob_golden,
            ymode: &st.probs.ymode,
            uv_mode: &st.probs.uv_mode,
            mv: &st.probs.mv,
            sign_bias: st.sign_bias,
        };

        // Contexts carried between macroblocks, as in slop_image's key frame
        // decoder: 4x4 modes above (key frames), non-zero flags above and
        // left, and the unfiltered bottom rows of the macroblock row above.
        let mut modes_above = vec![0u8; mb_w * 4];
        let mut nz_above = vec![0u32; mb_w];
        let mut top_y = vec![0u8; ys];
        let mut top_u = vec![0u8; uvs];
        let mut top_v = vec![0u8; uvs];
        // Prediction work areas (stride BPS) with the left column and top
        // row in place around the macroblock.
        let mut ybuf = [0u8; BPS * 17];
        let mut ubuf = [0u8; BPS * 9];
        let mut vbuf = [0u8; BPS * 9];
        let mut coeffs = [0i16; 384];
        let num_parts = parts.len();

        for mb_y in 0..mb_h {
            let tokens = &mut parts[mb_y & (num_parts - 1)];
            let mut modes_left = [0u8; 4];
            let mut nz_left = 0u32;
            // Section 12.2: left edge 129, top edge 127 (the corner as
            // libvpx and libwebp have it).
            for j in 0..16 {
                ybuf[Y_ORIGIN + j * BPS - 1] = 129;
            }
            for j in 0..8 {
                ubuf[UV_ORIGIN + j * BPS - 1] = 129;
                vbuf[UV_ORIGIN + j * BPS - 1] = 129;
            }
            if mb_y > 0 {
                ybuf[Y_ORIGIN - BPS - 1] = 129;
                ubuf[UV_ORIGIN - BPS - 1] = 129;
                vbuf[UV_ORIGIN - BPS - 1] = 129;
            } else {
                ybuf[Y_ORIGIN - BPS - 1..Y_ORIGIN - BPS + 20].fill(127);
                ubuf[UV_ORIGIN - BPS - 1..UV_ORIGIN - BPS + 8].fill(127);
                vbuf[UV_ORIGIN - BPS - 1..UV_ORIGIN - BPS + 8].fill(127);
            }

            for mb_x in 0..mb_w {
                if br.exhausted() || tokens.exhausted() {
                    return Err(Error::Truncated);
                }
                let i = mb_y * mb_w + mb_x;
                // Section 19.3, the macroblock header.
                let mut mb = MbInfo::OUTSIDE;
                mb.segment = if h.update_segment_map {
                    modes::read_segment(br, &h.segment_tree_probs)
                } else if h.key_frame {
                    0
                } else {
                    self.segment_map[i]
                };
                self.segment_map[i] = mb.segment;
                mb.skip = h.prob_skip.is_some_and(|p| br.bit(p));
                if h.key_frame {
                    modes::read_kf_modes(
                        br,
                        &mut modes_above[mb_x * 4..mb_x * 4 + 4],
                        &mut modes_left,
                        &mut mb,
                    );
                } else if br.bit(h.prob_intra) {
                    let n = Neighbourhood {
                        infos: &self.infos,
                        mb_w,
                        mb_h,
                        mb_x,
                        mb_y,
                    };
                    modes::read_inter_modes(br, &probs, &n, &mut mb);
                } else {
                    modes::read_intra_modes(br, &probs, &mut mb);
                }

                // Section 13, the residual (in a token partition).
                let has_y2 = mb.mode.has_y2();
                coeffs.fill(0);
                let nonzero = if !mb.skip {
                    let quant = &h.quants[usize::from(mb.segment)];
                    read_residuals(
                        tokens,
                        &st.probs.coeff,
                        quant,
                        !has_y2,
                        &mut nz_above[mb_x],
                        &mut nz_left,
                        &mut coeffs,
                    )
                } else {
                    // Skipped: no coefficients, but the Y2 context is left
                    // alone by macroblocks that have no Y2 block.
                    let keep = if has_y2 { 0 } else { 1 << 8 };
                    nz_above[mb_x] &= keep;
                    nz_left &= keep;
                    0
                };
                // Any block, Y2 included, with a token.
                mb.has_coeffs = nonzero & 0x1ff_ffff != 0;
                self.infos[i] = mb;

                // Sections 12 and 18, prediction, then the residual on top.
                if mb_x > 0 {
                    for j in 0..17 {
                        let row = j * BPS + 8;
                        ybuf.copy_within(row + 12..row + 16, row - 4);
                    }
                    for j in 0..9 {
                        let row = j * BPS + 8;
                        ubuf.copy_within(row + 4..row + 8, row - 4);
                        vbuf.copy_within(row + 4..row + 8, row - 4);
                    }
                }
                if mb_y > 0 {
                    ybuf[Y_ORIGIN - BPS..Y_ORIGIN - BPS + 16]
                        .copy_from_slice(&top_y[mb_x * 16..mb_x * 16 + 16]);
                    ubuf[UV_ORIGIN - BPS..UV_ORIGIN - BPS + 8]
                        .copy_from_slice(&top_u[mb_x * 8..mb_x * 8 + 8]);
                    vbuf[UV_ORIGIN - BPS..UV_ORIGIN - BPS + 8]
                        .copy_from_slice(&top_v[mb_x * 8..mb_x * 8 + 8]);
                }
                let luma_at = |n: usize| Y_ORIGIN + (n & 3) * 4 + (n >> 2) * 4 * BPS;
                let chroma_at = |n: usize| UV_ORIGIN + (n & 1) * 4 + (n >> 1) * 4 * BPS;
                let reference = match refs {
                    Some(refs) if mb.ref_frame != INTRA_FRAME => Some(&*refs[mb.ref_frame - 1]),
                    _ => None,
                };
                match (mb.mode, reference) {
                    (MbMode::BPred, _) => {
                        let top_right = Y_ORIGIN - BPS + 16;
                        if mb_y > 0 {
                            if mb_x + 1 == mb_w {
                                ybuf[top_right..top_right + 4].fill(top_y[mb_x * 16 + 15]);
                            } else {
                                ybuf[top_right..top_right + 4]
                                    .copy_from_slice(&top_y[mb_x * 16 + 16..mb_x * 16 + 20]);
                            }
                        }
                        // Blocks on the right column below the first use the
                        // same top-right pixels.
                        for row in [4, 8, 12] {
                            ybuf.copy_within(top_right..top_right + 4, top_right + row * BPS);
                        }
                        // Each block predicts from its reconstructed
                        // neighbours, so the residual goes on block by block.
                        for (n, &mode) in mb.bmodes.iter().enumerate() {
                            predict_4x4(&mut ybuf, luma_at(n), mode);
                            add_residual(
                                &mut ybuf,
                                luma_at(n),
                                &coeffs[n * 16..n * 16 + 16],
                                nonzero,
                                n,
                            );
                        }
                    }
                    (MbMode::Intra16(_), _) | (_, None) => {
                        let mode = if let MbMode::Intra16(mode) = mb.mode {
                            mode
                        } else {
                            DC_PRED
                        };
                        predict_large(&mut ybuf, Y_ORIGIN, 16, check_mode(mode, mb_x, mb_y));
                        for n in 0..16 {
                            add_residual(
                                &mut ybuf,
                                luma_at(n),
                                &coeffs[n * 16..n * 16 + 16],
                                nonzero,
                                n,
                            );
                        }
                    }
                    (_, Some(r)) => {
                        let plane = r.plane(0);
                        let (x0, y0) = (mb_x * 16, mb_y * 16);
                        if mb.mode == MbMode::Split {
                            for (n, &mv) in mb.mvs.iter().enumerate() {
                                let (bx, by) = (x0 + (n & 3) * 4, y0 + (n >> 2) * 4);
                                inter::predict_luma(
                                    &plane,
                                    bx,
                                    by,
                                    mv,
                                    4,
                                    4,
                                    h.filter,
                                    &mut ybuf,
                                    luma_at(n),
                                    BPS,
                                );
                            }
                        } else {
                            inter::predict_luma(
                                &plane, x0, y0, mb.mv, 16, 16, h.filter, &mut ybuf, Y_ORIGIN, BPS,
                            );
                        }
                        for n in 0..16 {
                            add_residual(
                                &mut ybuf,
                                luma_at(n),
                                &coeffs[n * 16..n * 16 + 16],
                                nonzero,
                                n,
                            );
                        }
                    }
                }
                match reference {
                    None => {
                        let mode = check_mode(mb.uv_mode, mb_x, mb_y);
                        predict_large(&mut ubuf, UV_ORIGIN, 8, mode);
                        predict_large(&mut vbuf, UV_ORIGIN, 8, mode);
                    }
                    Some(r) => {
                        let (u, v) = (r.plane(1), r.plane(2));
                        let (x0, y0) = (mb_x * 8, mb_y * 8);
                        if mb.mode == MbMode::Split {
                            // One vector per 4x4 chroma block, from the four
                            // luma blocks over the same area.
                            for n in 0..4 {
                                let b = (n >> 1) * 8 + (n & 1) * 2;
                                let four = [mb.mvs[b], mb.mvs[b + 1], mb.mvs[b + 4], mb.mvs[b + 5]];
                                let mv = inter::split_chroma_mv(four, h.full_pixel);
                                let (bx, by) = (x0 + (n & 1) * 4, y0 + (n >> 1) * 4);
                                inter::predict_chroma(
                                    &u,
                                    bx,
                                    by,
                                    mv,
                                    4,
                                    4,
                                    h.filter,
                                    &mut ubuf,
                                    chroma_at(n),
                                    BPS,
                                );
                                inter::predict_chroma(
                                    &v,
                                    bx,
                                    by,
                                    mv,
                                    4,
                                    4,
                                    h.filter,
                                    &mut vbuf,
                                    chroma_at(n),
                                    BPS,
                                );
                            }
                        } else {
                            let mv = inter::chroma_mv(mb.mv, h.full_pixel);
                            inter::predict_chroma(
                                &u, x0, y0, mv, 8, 8, h.filter, &mut ubuf, UV_ORIGIN, BPS,
                            );
                            inter::predict_chroma(
                                &v, x0, y0, mv, 8, 8, h.filter, &mut vbuf, UV_ORIGIN, BPS,
                            );
                        }
                    }
                }
                for n in 0..4 {
                    add_residual(
                        &mut ubuf,
                        chroma_at(n),
                        &coeffs[(16 + n) * 16..(17 + n) * 16],
                        nonzero,
                        16 + n,
                    );
                    add_residual(
                        &mut vbuf,
                        chroma_at(n),
                        &coeffs[(20 + n) * 16..(21 + n) * 16],
                        nonzero,
                        20 + n,
                    );
                }

                // Keep the unfiltered bottom rows for the next macroblock
                // row's intra prediction, and store the macroblock.
                top_y[mb_x * 16..mb_x * 16 + 16]
                    .copy_from_slice(&ybuf[Y_ORIGIN + 15 * BPS..Y_ORIGIN + 15 * BPS + 16]);
                top_u[mb_x * 8..mb_x * 8 + 8]
                    .copy_from_slice(&ubuf[UV_ORIGIN + 7 * BPS..UV_ORIGIN + 7 * BPS + 8]);
                top_v[mb_x * 8..mb_x * 8 + 8]
                    .copy_from_slice(&vbuf[UV_ORIGIN + 7 * BPS..UV_ORIGIN + 7 * BPS + 8]);
                for j in 0..16 {
                    let dst = (mb_y * 16 + j) * ys + mb_x * 16;
                    frame.y[dst..dst + 16]
                        .copy_from_slice(&ybuf[Y_ORIGIN + j * BPS..Y_ORIGIN + j * BPS + 16]);
                }
                for j in 0..8 {
                    let dst = (mb_y * 8 + j) * uvs + mb_x * 8;
                    frame.u[dst..dst + 8]
                        .copy_from_slice(&ubuf[UV_ORIGIN + j * BPS..UV_ORIGIN + j * BPS + 8]);
                    frame.v[dst..dst + 8]
                        .copy_from_slice(&vbuf[UV_ORIGIN + j * BPS..UV_ORIGIN + j * BPS + 8]);
                }
            }
        }
        Ok(frame)
    }
}

/// Section 15: filter the frame in place, macroblock by macroblock in
/// raster order. `infos` is empty when the frame is not filtered.
fn loop_filter(frame: &mut Frame, infos: &[MbFilter]) {
    let (ys, uvs) = (frame.y_stride, frame.uv_stride);
    let mb_w = ys / 16;
    for (i, info) in infos.iter().enumerate() {
        if info.info.limit == 0 {
            continue;
        }
        let (mb_x, mb_y) = (i % mb_w, i / mb_w);
        let y_at = mb_y * 16 * ys + mb_x * 16;
        if info.simple {
            simple_filter_mb(&mut frame.y, y_at, ys, mb_x, mb_y, &info.info);
        } else {
            let uv_at = mb_y * 8 * uvs + mb_x * 8;
            let planes = [&mut frame.y[..], &mut frame.u[..], &mut frame.v[..]];
            normal_filter_mb(planes, [ys, uvs], y_at, uv_at, mb_x, mb_y, &info.info);
        }
    }
}

/// Section 9.6 (libvpx `vp8_loop_filter_frame`): a macroblock's filter
/// level, from the frame's, the segment's, and the deltas for its
/// reference frame and mode.
fn filter_level(h: &Header, st: &State, segment: usize, ref_frame: usize, mode: MbMode) -> i32 {
    let mut level = h.filter_level;
    if h.segmentation {
        level = st.segment_filter[segment] + if st.segment_absolute { 0 } else { level };
        level = level.clamp(0, 63);
    }
    if h.lf_delta_enabled {
        level += st.ref_lf_delta[ref_frame];
        if let Some(m) = mode.lf_delta_index() {
            level += st.mode_lf_delta[m];
        }
        level = level.clamp(0, 63);
    }
    level
}

/// Section 15.2: the limits for a filter level. The high edge variance
/// threshold is higher in inter frames.
fn filter_info(level: i32, sharpness: i32, key_frame: bool, inner: bool, simple: bool) -> MbFilter {
    let mut info = FilterInfo {
        inner,
        ..FilterInfo::default()
    };
    if level > 0 {
        let mut interior = level;
        if sharpness > 0 {
            interior >>= if sharpness > 4 { 2 } else { 1 };
            interior = interior.min(9 - sharpness);
        }
        let interior = interior.max(1);
        info.limit = 2 * level + interior;
        info.interior = interior;
        info.hev_threshold = match (key_frame, level) {
            (_, 40..) => 2 + i32::from(!key_frame),
            (false, 20..) => 2,
            (_, 15..) => 1,
            _ => 0,
        };
    }
    MbFilter { info, simple }
}

/// Loop filter parameters of one macroblock.
#[derive(Clone, Copy, Default)]
struct MbFilter {
    info: FilterInfo,
    /// The simple filter (luma only, section 15.2) rather than the normal.
    simple: bool,
}

/// Sections 9.2 to 9.11 (and 19.2): the frame header at the start of the
/// first partition. Updates `st` and returns the header, the number of
/// token partitions, and the probabilities to restore after the frame when
/// `refresh_entropy_probs` is clear.
fn read_header(
    br: &mut BoolDecoder,
    st: &mut State,
    key_frame: bool,
    version: u32,
    show: bool,
) -> Result<(Header, usize, Option<EntropyProbs>), Error> {
    if key_frame {
        // Colour space (reserved) and clamping type: we always clamp, which
        // is right either way.
        let _colour_space = br.flag();
        let _clamping_type = br.flag();
    }

    // Section 9.3, segmentation. The segment values persist; the tree
    // probabilities only serve this frame's map.
    let segmentation = br.flag();
    let mut update_segment_map = false;
    let mut segment_tree_probs = [255u8; 3];
    if segmentation {
        update_segment_map = br.flag();
        if br.flag() {
            st.segment_absolute = br.flag();
            for q in &mut st.segment_quant {
                *q = br.optional_signed(7);
            }
            for f in &mut st.segment_filter {
                *f = br.optional_signed(6);
            }
        }
        if update_segment_map {
            for p in &mut segment_tree_probs {
                *p = if br.flag() { br.literal(8) as u8 } else { 255 };
            }
        }
    }

    // Section 9.6, loop filter type, level and sharpness, and the deltas
    // by reference frame and mode (which persist).
    let simple_filter = br.flag();
    let filter_level = br.literal(6);
    let sharpness = br.literal(3);
    let lf_delta_enabled = br.flag();
    if lf_delta_enabled && br.flag() {
        for d in st
            .ref_lf_delta
            .iter_mut()
            .chain(st.mode_lf_delta.iter_mut())
        {
            if br.flag() {
                *d = br.signed(6);
            }
        }
    }

    // Section 9.5, the number of token partitions.
    let num_parts = 1usize << br.literal(2);

    // Section 9.6, quantizer indices: the base, then deltas for Y DC, Y2
    // DC, Y2 AC, chroma DC and chroma AC (section 14.1).
    let base_q = br.literal(7);
    let deltas: [i32; 5] = std::array::from_fn(|_| br.optional_signed(4));
    let quants = std::array::from_fn(|s| {
        let q = if segmentation {
            st.segment_quant[s] + if st.segment_absolute { 0 } else { base_q }
        } else {
            base_q
        };
        let q = q.clamp(0, 127);
        let dc = |delta: i32| i32::from(DC_TABLE[(q + delta).clamp(0, 127) as usize]);
        let ac = |delta: i32| i32::from(AC_TABLE[(q + delta).clamp(0, 127) as usize]);
        Quant {
            y1: [dc(deltas[0]), ac(0)],
            // Y2 DC doubled, AC times 155/100 but at least 8.
            y2: [dc(deltas[1]) * 2, ((ac(deltas[2]) * 101581) >> 16).max(8)],
            // Chroma DC at most 132.
            uv: [dc(deltas[3]).min(132), ac(deltas[4])],
        }
    });

    // Sections 9.7 and 9.8, reference frame updates.
    let (
        refresh_golden,
        refresh_altref,
        copy_to_golden,
        copy_to_altref,
        refresh_entropy,
        refresh_last,
    );
    if key_frame {
        (
            refresh_golden,
            refresh_altref,
            copy_to_golden,
            copy_to_altref,
        ) = (true, true, 0, 0);
        refresh_entropy = br.flag();
        refresh_last = true;
    } else {
        refresh_golden = br.flag();
        refresh_altref = br.flag();
        copy_to_golden = if refresh_golden {
            0
        } else {
            br.literal(2) as u8
        };
        copy_to_altref = if refresh_altref {
            0
        } else {
            br.literal(2) as u8
        };
        st.sign_bias[GOLDEN_FRAME] = br.flag();
        st.sign_bias[ALTREF_FRAME] = br.flag();
        refresh_entropy = br.flag();
        refresh_last = br.flag();
        if copy_to_golden == 3 || copy_to_altref == 3 {
            return Err(Error::Invalid("reference buffer copy"));
        }
    }
    // Everything updated from here on is undone after the frame unless
    // refresh_entropy_probs is set.
    let saved = (!refresh_entropy).then(|| st.probs.clone());

    // Section 13.4, coefficient probability updates.
    for (t, bands) in st.probs.coeff.iter_mut().enumerate() {
        for (b, contexts) in bands.iter_mut().enumerate() {
            for (c, nodes) in contexts.iter_mut().enumerate() {
                for (p, prob) in nodes.iter_mut().enumerate() {
                    if br.bit(COEFF_UPDATE_PROBS[t][b][c][p]) {
                        *prob = br.literal(8) as u8;
                    }
                }
            }
        }
    }

    // Section 9.10, `mb_no_coeff_skip`; section 9.11 and 16.1-17.2, the
    // inter frame probabilities.
    let prob_skip = if br.flag() {
        Some(br.literal(8) as u8)
    } else {
        None
    };
    let (mut prob_intra, mut prob_last, mut prob_golden) = (0, 0, 0);
    if !key_frame {
        prob_intra = br.literal(8) as u8;
        prob_last = br.literal(8) as u8;
        prob_golden = br.literal(8) as u8;
        if br.flag() {
            for p in &mut st.probs.ymode {
                *p = br.literal(8) as u8;
            }
        }
        if br.flag() {
            for p in &mut st.probs.uv_mode {
                *p = br.literal(8) as u8;
            }
        }
        for (probs, updates) in st.probs.mv.iter_mut().zip(&modes::MV_UPDATE_PROBS) {
            for (p, &update) in probs.iter_mut().zip(updates) {
                if br.bit(update) {
                    // Seven bits, stored doubled; zero stands for 1.
                    let v = br.literal(7) as u8;
                    *p = if v == 0 { 1 } else { v << 1 };
                }
            }
        }
    }
    if br.exhausted() {
        return Err(Error::Truncated);
    }

    let header = Header {
        key_frame,
        show,
        // Section 9.1: version 0 uses the six-tap filter, 1 and 2 bilinear,
        // 3 bilinear with whole-pixel chroma vectors.
        filter: if version == 0 {
            Filter::SixTap
        } else {
            Filter::Bilinear
        },
        full_pixel: version == 3,
        segmentation,
        update_segment_map,
        segment_tree_probs,
        simple_filter,
        filter_level,
        sharpness,
        lf_delta_enabled,
        quants,
        refresh_golden,
        refresh_altref,
        copy_to_golden,
        copy_to_altref,
        refresh_last,
        prob_skip,
        prob_intra,
        prob_last,
        prob_golden,
    };
    Ok((header, num_parts, saved))
}

/// Section 9.5: the token partitions after the first one, preceded by the
/// 3-byte sizes of all but the last.
fn split_partitions(data: &[u8], count: usize) -> Result<Vec<BoolDecoder<'_>>, Error> {
    let sizes_len = 3 * (count - 1);
    if data.len() < sizes_len {
        return Err(Error::Truncated);
    }
    let (sizes, mut rest) = data.split_at(sizes_len);
    let mut parts = Vec::with_capacity(count);
    for i in 0..count {
        let size = if i + 1 < count {
            let s = &sizes[3 * i..3 * i + 3];
            usize::from(s[0]) | usize::from(s[1]) << 8 | usize::from(s[2]) << 16
        } else {
            rest.len()
        };
        if size > rest.len() {
            return Err(Error::Truncated);
        }
        let (part, after) = rest.split_at(size);
        parts.push(BoolDecoder::new(part));
        rest = after;
    }
    Ok(parts)
}
