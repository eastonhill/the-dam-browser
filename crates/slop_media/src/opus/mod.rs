//! Opus audio decoder (RFC 6716), with the Ogg/WebM stream parameters of
//! RFC 7845 (`OpusHead`: channel count, pre-skip, output gain).
//!
//! # Status
//!
//! * Packet parsing (TOC byte, frame packing codes 0-3, padding), RFC 6716
//!   section 3: complete.
//! * Range decoder, RFC 6716 4.1: complete.
//! * CELT layer, RFC 6716 4.3: complete for CELT-only packets
//!   (TOC configurations 16-31), mono and stereo, all frame sizes
//!   (2.5-20 ms), including transients, TF changes, spreading, intensity
//!   and dual stereo, anti-collapse and the pitch post-filter.
//! * SILK layer, RFC 6716 4.2 (module `silk`): NB, MB and WB, mono and
//!   stereo (mid/side prediction, mid-only frames), 10 to 60 ms, LBRR
//!   data parsed and skipped. It follows the fixed-point reference
//!   decoder, including the libopus resampler to 48 kHz.
//! * Hybrid frames (configurations 12-15, RFC 6716 4.5): SILK at 16 kHz
//!   plus CELT from band 17, sharing one range decoder; redundant 5 ms
//!   CELT frames at mode switches and the cross-fades between modes.
//! * Packet loss concealment is plain silence (no SILK or CELT PLC), and
//!   the in-band FEC (LBRR) data is not used.
//! * Multistream packets (module `multistream`, [`MultistreamDecoder`]):
//!   self-delimiting framing (RFC 6716 Appendix B) and the channel
//!   mapping families 0, 1 (up to 8 channels in Vorbis order) and 255 of
//!   RFC 7845 section 5.1.1. The ambisonics families 2 and 3 (RFC 8486)
//!   are not supported.
//!
//! Output is always 48 kHz, interleaved.
//!
//! ```
//! # fn main() -> Result<(), slop_media::opus::Error> {
//! let mut dec = slop_media::opus::Decoder::new(2)?;
//! // Each packet decodes to interleaved samples in -1.0..1.0; an empty
//! // packet stands for a lost one and gives silence (20 ms by default).
//! let pcm: Vec<f32> = dec.decode_float(&[])?;
//! assert_eq!(pcm.len(), 960 * 2);
//! # Ok(())
//! # }
//! ```

pub(crate) mod celt;
pub mod multistream;
pub(crate) mod range;
pub(crate) mod silk;
#[cfg(test)]
pub(crate) mod test_encoder;
#[cfg(test)]
mod tests_ref;

pub use multistream::MultistreamDecoder;

use std::fmt;

/// Decoding errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The decoder was asked for something other than 1 or 2 channels.
    BadChannelCount(usize),
    /// The packet violates RFC 6716 section 3.4.
    Malformed(&'static str),
    /// A valid feature this decoder does not implement yet.
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadChannelCount(n) => write!(f, "opus: unsupported channel count {n}"),
            Error::Malformed(why) => write!(f, "opus: malformed packet: {why}"),
            Error::Unsupported(what) => write!(f, "opus: unsupported: {what}"),
        }
    }
}

impl std::error::Error for Error {}

/// Coding mode of a packet (RFC 6716 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Linear prediction (speech), configurations 0-11.
    Silk,
    /// SILK below 8 kHz plus CELT above, configurations 12-15.
    Hybrid,
    /// MDCT only, configurations 16-31.
    Celt,
}

/// Audio bandwidth of a packet (RFC 6716 Table 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bandwidth {
    /// 4 kHz.
    Narrow,
    /// 6 kHz.
    Medium,
    /// 8 kHz.
    Wide,
    /// 12 kHz.
    SuperWide,
    /// 20 kHz.
    Full,
}

impl Bandwidth {
    /// The number of CELT bands coded at this bandwidth.
    fn celt_end_band(self) -> usize {
        match self {
            Bandwidth::Narrow => 13,
            Bandwidth::Medium | Bandwidth::Wide => 17,
            Bandwidth::SuperWide => 19,
            Bandwidth::Full => 21,
        }
    }
}

/// The table-of-contents byte (RFC 6716 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toc {
    /// Configuration number 0-31.
    pub config: u8,
    pub mode: Mode,
    pub bandwidth: Bandwidth,
    /// Samples per frame per channel at 48 kHz.
    pub frame_size: usize,
    /// True if the frames are coded in stereo.
    pub stereo: bool,
    /// Frame count code 0-3.
    pub code: u8,
}

impl Toc {
    /// Interprets a TOC byte.
    pub fn parse(b: u8) -> Toc {
        let config = b >> 3;
        let (mode, bandwidth, frame_size) = match config {
            0..=11 => {
                let bw = match config / 4 {
                    0 => Bandwidth::Narrow,
                    1 => Bandwidth::Medium,
                    _ => Bandwidth::Wide,
                };
                (Mode::Silk, bw, [480, 960, 1920, 2880][(config % 4) as usize])
            }
            12..=15 => {
                let bw = if config < 14 { Bandwidth::SuperWide } else { Bandwidth::Full };
                (Mode::Hybrid, bw, [480, 960][(config % 2) as usize])
            }
            _ => {
                let bw = match (config - 16) / 4 {
                    0 => Bandwidth::Narrow,
                    1 => Bandwidth::Wide,
                    2 => Bandwidth::SuperWide,
                    _ => Bandwidth::Full,
                };
                (Mode::Celt, bw, [120, 240, 480, 960][(config % 4) as usize])
            }
        };
        Toc { config, mode, bandwidth, frame_size, stereo: b & 0x4 != 0, code: b & 3 }
    }
}

/// Largest frame (RFC 6716 3.4, R2).
const MAX_FRAME_BYTES: usize = 1275;
/// Most audio one packet may hold: 120 ms at 48 kHz (R5).
const MAX_PACKET_SAMPLES: usize = 5760;

/// Reads a frame length (one or two bytes, RFC 6716 3.2.1).
fn frame_length(data: &[u8], pos: &mut usize) -> Result<usize, Error> {
    let b0 = *data.get(*pos).ok_or(Error::Malformed("truncated frame length"))? as usize;
    *pos += 1;
    if b0 < 252 {
        return Ok(b0);
    }
    let b1 = *data.get(*pos).ok_or(Error::Malformed("truncated frame length"))? as usize;
    *pos += 1;
    Ok(b0 + 4 * b1)
}

/// Splits a packet into its TOC and frames (RFC 6716 section 3.2),
/// checking the requirements of section 3.4.
pub fn parse_packet(packet: &[u8]) -> Result<(Toc, Vec<&[u8]>), Error> {
    let first = *packet.first().ok_or(Error::Malformed("empty packet"))?;
    let toc = Toc::parse(first);
    let body = &packet[1..];
    let mut frames: Vec<&[u8]> = Vec::new();
    match toc.code {
        0 => frames.push(body),
        1 => {
            if body.len() % 2 != 0 {
                return Err(Error::Malformed("code 1 packet with odd length"));
            }
            let h = body.len() / 2;
            frames.push(&body[..h]);
            frames.push(&body[h..]);
        }
        2 => {
            let mut pos = 0;
            let n1 = frame_length(body, &mut pos)?;
            if n1 > body.len() - pos {
                return Err(Error::Malformed("code 2 frame longer than packet"));
            }
            frames.push(&body[pos..pos + n1]);
            frames.push(&body[pos + n1..]);
        }
        _ => {
            let fc = *body.first().ok_or(Error::Malformed("code 3 packet without frame count"))?;
            let vbr = fc & 0x80 != 0;
            let padded = fc & 0x40 != 0;
            let count = (fc & 0x3f) as usize;
            if count == 0 {
                return Err(Error::Malformed("code 3 packet with zero frames"));
            }
            if count * toc.frame_size > MAX_PACKET_SAMPLES {
                return Err(Error::Malformed("packet longer than 120 ms"));
            }
            let mut pos = 1;
            let mut padding = 0usize;
            if padded {
                // Padding length: bytes of 255 add 254 and continue.
                loop {
                    let p = *body.get(pos).ok_or(Error::Malformed("truncated padding length"))? as usize;
                    pos += 1;
                    if p == 255 {
                        padding += 254;
                    } else {
                        padding += p;
                        break;
                    }
                }
            }
            if pos + padding > body.len() {
                return Err(Error::Malformed("padding longer than packet"));
            }
            let data_end = body.len() - padding;
            if vbr {
                let mut lens = Vec::with_capacity(count);
                for _ in 0..count - 1 {
                    lens.push(frame_length(&body[..data_end], &mut pos)?);
                }
                if pos > data_end {
                    return Err(Error::Malformed("truncated frame lengths"));
                }
                let mut rest = data_end - pos;
                for &l in &lens {
                    if l > rest {
                        return Err(Error::Malformed("frame lengths exceed packet"));
                    }
                    frames.push(&body[pos..pos + l]);
                    pos += l;
                    rest -= l;
                }
                frames.push(&body[pos..data_end]);
            } else {
                let rest = data_end - pos;
                if rest % count != 0 {
                    return Err(Error::Malformed("CBR frames of unequal size"));
                }
                let l = rest / count;
                for k in 0..count {
                    frames.push(&body[pos + k * l..pos + (k + 1) * l]);
                }
            }
        }
    }
    if frames.iter().any(|f| f.len() > MAX_FRAME_BYTES) {
        return Err(Error::Malformed("frame longer than 1275 bytes"));
    }
    Ok((toc, frames))
}

/// Samples per channel (at 48 kHz) a packet decodes to. For a
/// multistream packet this is the duration of its first stream, which all
/// streams share (RFC 7845 section 5.1.1).
pub fn packet_samples(packet: &[u8]) -> Result<usize, Error> {
    let first = *packet.first().ok_or(Error::Malformed("empty packet"))?;
    let toc = Toc::parse(first);
    let count = match toc.code {
        0 => 1,
        1 | 2 => 2,
        _ => (*packet.get(1).ok_or(Error::Malformed("code 3 packet without frame count"))? & 0x3f) as usize,
    };
    if count == 0 || count * toc.frame_size > MAX_PACKET_SAMPLES {
        return Err(Error::Malformed("bad frame count"));
    }
    Ok(toc.frame_size * count)
}

/// Splits a packet in self-delimiting framing (RFC 6716 Appendix B) off
/// the front of `data`: its TOC, its frames, and the number of bytes it
/// occupies, padding included, so the next packet starts there.
///
/// Self-delimiting framing is the regular framing of section 3.2 with
/// the length of one more frame made explicit, so that the packet's end
/// is known without an outer container: code 0 and code 1 packets carry
/// the (common) frame length after the TOC; code 2 packets carry both
/// lengths; code 3 packets carry, after the frame count and padding
/// length, either the one length all CBR frames share or all the VBR
/// lengths including the last. Multistream packets (RFC 7845 5.1.1) use
/// it for every stream but the last.
pub fn parse_self_delimited(data: &[u8]) -> Result<(Toc, Vec<&[u8]>, usize), Error> {
    let first = *data.first().ok_or(Error::Malformed("empty packet"))?;
    let toc = Toc::parse(first);
    let mut pos = 1;
    let mut padding = 0usize;
    // Lengths read before the self-delimiting one, and whether all frames
    // share that one length.
    let mut sizes: Vec<usize> = Vec::new();
    let (count, cbr) = match toc.code {
        0 => (1, true),
        1 => (2, true),
        2 => {
            sizes.push(frame_length(data, &mut pos)?);
            (2, false)
        }
        _ => {
            let fc = *data.get(pos).ok_or(Error::Malformed("code 3 packet without frame count"))?;
            pos += 1;
            let count = (fc & 0x3f) as usize;
            if count == 0 {
                return Err(Error::Malformed("code 3 packet with zero frames"));
            }
            if count * toc.frame_size > MAX_PACKET_SAMPLES {
                return Err(Error::Malformed("packet longer than 120 ms"));
            }
            if fc & 0x40 != 0 {
                loop {
                    let p = *data.get(pos).ok_or(Error::Malformed("truncated padding length"))? as usize;
                    pos += 1;
                    if p == 255 {
                        padding += 254;
                    } else {
                        padding += p;
                        break;
                    }
                }
            }
            let vbr = fc & 0x80 != 0;
            if vbr {
                for _ in 0..count - 1 {
                    sizes.push(frame_length(data, &mut pos)?);
                }
            }
            (count, !vbr)
        }
    };
    let last = frame_length(data, &mut pos)?;
    if cbr {
        sizes = vec![last; count];
    } else {
        sizes.push(last);
    }
    if sizes.iter().any(|&l| l > MAX_FRAME_BYTES) {
        return Err(Error::Malformed("frame longer than 1275 bytes"));
    }
    let end = pos + sizes.iter().sum::<usize>() + padding;
    if end > data.len() {
        return Err(Error::Malformed("self-delimited packet longer than its data"));
    }
    let mut frames = Vec::with_capacity(count);
    for l in sizes {
        frames.push(&data[pos..pos + l]);
        pos += l;
    }
    Ok((toc, frames, end))
}

/// 2.5 ms at 48 kHz: the CELT overlap and the length of the cross-fades
/// at mode switches.
const F2_5: usize = 120;
/// 5 ms at 48 kHz: the length of a redundant CELT frame.
const F5: usize = 240;
/// 20 ms at 48 kHz: the longest CELT frame.
const F20: usize = 960;
/// First CELT band coded in hybrid frames (8 kHz and up).
const HYBRID_START_BAND: usize = 17;

/// An Opus decoder for a single (non-multistream) stream.
pub struct Decoder {
    channels: usize,
    celt: celt::CeltDecoder,
    silk: silk::SilkDecoder,
    /// Duration of the last packet, used for loss concealment.
    last_packet_samples: usize,
    /// Mode of the previous frame, `None` before the first one
    /// (`prev_mode` of the reference decoder).
    prev_mode: Option<Mode>,
    /// True if the previous frame ended with a redundant CELT frame
    /// (a SILK to CELT switch).
    prev_redundancy: bool,
    /// Final range coder state of the last frame (`rangeFinal`).
    range_final: u32,
    /// The CELT window, for the cross-fades.
    window: [f32; celt::tables::OVERLAP],
}

impl Decoder {
    /// Creates a decoder with 1 or 2 output channels. Mono streams are
    /// duplicated to stereo output and stereo streams downmixed to mono
    /// output as needed.
    pub fn new(channels: usize) -> Result<Decoder, Error> {
        if !(1..=2).contains(&channels) {
            return Err(Error::BadChannelCount(channels));
        }
        Ok(Decoder {
            channels,
            celt: celt::CeltDecoder::new(channels),
            silk: silk::SilkDecoder::new(),
            last_packet_samples: 960,
            prev_mode: None,
            prev_redundancy: false,
            range_final: 0,
            window: celt::tables::window(),
        })
    }

    /// Number of output channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Forgets all decoder history (after a seek).
    pub fn reset(&mut self) {
        self.celt.reset();
        self.silk.reset();
        self.prev_mode = None;
        self.prev_redundancy = false;
    }

    /// The range decoder's final state after the last frame (XORed with
    /// that of a redundant CELT frame, if any), which the reference test
    /// vectors use to check bit-exactness.
    pub fn final_range(&self) -> u32 {
        self.range_final
    }

    /// Decodes a packet to interleaved samples in -1.0..1.0 at 48 kHz.
    /// An empty packet means a lost packet: silence as long as the
    /// previous packet is returned.
    pub fn decode_float(&mut self, packet: &[u8]) -> Result<Vec<f32>, Error> {
        if packet.is_empty() {
            return Ok(self.decode_lost(self.last_packet_samples));
        }
        let (toc, frames) = parse_packet(packet)?;
        self.decode_frames(&toc, &frames)
    }

    /// Decodes the frames of one already parsed packet (from
    /// [`parse_packet`] or [`parse_self_delimited`]).
    pub(crate) fn decode_frames(&mut self, toc: &Toc, frames: &[&[u8]]) -> Result<Vec<f32>, Error> {
        let total = toc.frame_size * frames.len();
        let mut out = vec![0f32; total * self.channels];
        for (k, frame) in frames.iter().enumerate() {
            let at = k * toc.frame_size * self.channels;
            self.decode_frame(frame, toc, &mut out[at..at + toc.frame_size * self.channels])?;
        }
        self.last_packet_samples = total;
        Ok(out)
    }

    /// Decodes one Opus frame of any mode (RFC 6716 4.5,
    /// `opus_decode_frame`), writing `toc.frame_size` interleaved
    /// samples per channel to `out`.
    fn decode_frame(&mut self, data: &[u8], toc: &Toc, out: &mut [f32]) -> Result<(), Error> {
        let ch = self.channels;
        let frame_size = toc.frame_size;
        let mode = toc.mode;
        let stream_channels = if toc.stereo { 2 } else { 1 };
        if data.len() <= 1 {
            // RFC 6716 4.3 and 4.5: 0 or 1 byte frames are lost frames.
            out.fill(0.0);
            self.celt.decode_lost(frame_size.min(F20), out);
            return Ok(());
        }
        let mut dec = range::RangeDecoder::new(data);
        let mut len = data.len() as i32;

        // A switch between CELT and the LP modes without a redundant
        // frame is smoothed by a cross-fade from the previous mode's
        // concealment (which is silence here).
        let mut transition = match self.prev_mode {
            Some(prev) => {
                (mode == Mode::Celt && prev != Mode::Celt && !self.prev_redundancy)
                    || (mode != Mode::Celt && prev == Mode::Celt)
            }
            None => false,
        };

        // SILK layer (RFC 6716 4.2), producing 48 kHz 16-bit samples.
        let mut pcm_silk: Vec<i16> = Vec::new();
        if mode != Mode::Celt {
            if self.prev_mode == Some(Mode::Celt) {
                self.silk.reset();
            }
            let payload_ms = (frame_size / 48).max(10);
            let internal_rate = match (mode, toc.bandwidth) {
                (Mode::Silk, Bandwidth::Narrow) => 8000,
                (Mode::Silk, Bandwidth::Medium) => 12000,
                _ => 16000,
            };
            let mut decoded = 0;
            while decoded < frame_size {
                let n = self
                    .silk
                    .decode(&mut dec, ch, stream_channels, internal_rate, payload_ms, decoded == 0, &mut pcm_silk)
                    .map_err(|_| Error::Malformed("bad SILK frame configuration"))?;
                if n == 0 {
                    break;
                }
                decoded += n;
            }
            pcm_silk.resize(frame_size * ch, 0);
        }

        // Redundant CELT frame flags (RFC 6716 4.5.1).
        let mut redundancy = false;
        let mut celt_to_silk = false;
        let mut redundancy_bytes = 0i32;
        let hybrid_bits = if mode == Mode::Hybrid { 20 } else { 0 };
        if mode != Mode::Celt && dec.tell() + 17 + hybrid_bits <= 8 * len {
            redundancy = if mode == Mode::Hybrid { dec.dec_bit_logp(12) } else { true };
            if redundancy {
                celt_to_silk = dec.dec_bit_logp(1);
                redundancy_bytes = if mode == Mode::Hybrid {
                    dec.dec_uint(256) as i32 + 2
                } else {
                    len - ((dec.tell() + 7) >> 3)
                };
                len -= redundancy_bytes;
                if len * 8 < dec.tell() {
                    len = 0;
                    redundancy_bytes = 0;
                    redundancy = false;
                }
                dec.shrink(len.max(0) as usize);
            }
        }
        let start_band = if mode != Mode::Celt { HYBRID_START_BAND } else { 0 };
        if redundancy {
            transition = false;
        }
        let pcm_transition = vec![0f32; F5.min(frame_size) * ch];

        self.celt.set_end_band(toc.bandwidth.celt_end_band());
        let len_u = len.max(0) as usize;
        let redundant_data = &data[len_u.min(data.len())..(len_u + redundancy_bytes.max(0) as usize).min(data.len())];
        let mut redundant_audio = vec![0f32; F5 * ch];
        let mut redundant_rng = 0u32;
        if redundancy && celt_to_silk {
            self.celt.decode_frame_from(redundant_data, 1, stream_channels, 0, &mut redundant_audio);
            redundant_rng = self.celt.final_range();
        }

        if mode != Mode::Silk {
            let celt_frame_size = frame_size.min(F20);
            if self.prev_mode.is_some() && self.prev_mode != Some(mode) && !self.prev_redundancy {
                // Any previous CELT state is stale after a mode switch.
                self.celt.reset();
            }
            let lm = match celt_frame_size {
                120 => 0,
                240 => 1,
                480 => 2,
                _ => 3,
            };
            if mode == Mode::Celt {
                self.celt.decode_hybrid(&mut dec, len_u, lm, stream_channels, 0, out);
            } else {
                self.celt.decode_hybrid(&mut dec, len_u, lm, stream_channels, start_band, out);
            }
        } else {
            out.fill(0.0);
            // After hybrid, let the CELT MDCT fade out by decoding a
            // silence frame.
            if self.prev_mode == Some(Mode::Hybrid) && !(redundancy && celt_to_silk && self.prev_redundancy) {
                self.celt.decode_frame_from(&[0xff, 0xff], 0, stream_channels, 0, &mut out[..F2_5 * ch]);
            }
        }

        if mode != Mode::Celt {
            for (o, &s) in out.iter_mut().zip(&pcm_silk) {
                *o += s as f32 * (1.0 / 32768.0);
            }
        }

        if redundancy && !celt_to_silk {
            // SILK to CELT: a 5 ms CELT frame fades in at the end.
            self.celt.reset();
            self.celt.decode_frame_from(redundant_data, 1, stream_channels, 0, &mut redundant_audio);
            redundant_rng = self.celt.final_range();
            let at = ch * (frame_size - F2_5);
            let tail: Vec<f32> = out[at..].to_vec();
            smooth_fade(&tail, &redundant_audio[ch * F2_5..], &mut out[at..], ch, &self.window);
        }
        if redundancy && celt_to_silk {
            // CELT to SILK: the redundant frame continues the CELT signal
            // and fades out.
            out[..ch * F2_5].copy_from_slice(&redundant_audio[..ch * F2_5]);
            let head: Vec<f32> = out[ch * F2_5..ch * F5.min(frame_size)].to_vec();
            smooth_fade(&redundant_audio[ch * F2_5..], &head, &mut out[ch * F2_5..], ch, &self.window);
        }
        if transition {
            if frame_size >= F5 {
                out[..ch * F2_5].copy_from_slice(&pcm_transition[..ch * F2_5]);
                let head: Vec<f32> = out[ch * F2_5..ch * F5].to_vec();
                smooth_fade(&pcm_transition[ch * F2_5..], &head, &mut out[ch * F2_5..], ch, &self.window);
            } else {
                let head: Vec<f32> = out[..ch * F2_5].to_vec();
                smooth_fade(&pcm_transition, &head, out, ch, &self.window);
            }
        }

        self.range_final = if len <= 1 { 0 } else { dec.rng() ^ redundant_rng };
        self.prev_mode = Some(mode);
        self.prev_redundancy = redundancy && !celt_to_silk;
        Ok(())
    }

    /// Like [`Decoder::decode_float`], converted to 16-bit samples.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, Error> {
        Ok(to_i16(&self.decode_float(packet)?))
    }

    /// Packet loss: `samples` samples per channel of silence. The decoder
    /// state is cleared so the next good packet starts without clicks
    /// from stale overlap.
    pub fn decode_lost(&mut self, samples: usize) -> Vec<f32> {
        let samples = samples.min(MAX_PACKET_SAMPLES);
        let mut out = vec![0f32; samples * self.channels];
        self.celt.decode_lost(samples, &mut out);
        out
    }
}

/// Cross-fades from `in1` to `in2` over 2.5 ms with the squared CELT
/// window (`smooth_fade` of the reference decoder), writing to `out`.
fn smooth_fade(in1: &[f32], in2: &[f32], out: &mut [f32], channels: usize, window: &[f32; celt::tables::OVERLAP]) {
    for c in 0..channels {
        for (i, &w) in window.iter().enumerate().take(F2_5) {
            let k = i * channels + c;
            if let (Some(&a), Some(&b), Some(o)) = (in1.get(k), in2.get(k), out.get_mut(k)) {
                let w = w * w;
                *o = w * b + (1.0 - w) * a;
            }
        }
    }
}

/// Converts float samples to 16-bit, with clipping.
pub fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|&v| (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16).collect()
}

/// The `OpusHead` identification header of Ogg and the `CodecPrivate` of
/// WebM (RFC 7845 section 5.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusHead {
    /// Output channel count (1-255; at most 8 for mapping family 1).
    pub channels: u8,
    /// Samples (at 48 kHz) to discard from the start of the decoded
    /// stream.
    pub pre_skip: u16,
    /// Sample rate of the original input (informational only).
    pub input_sample_rate: u32,
    /// Gain to apply to the output, in Q7.8 dB.
    pub output_gain: i16,
    /// Channel mapping family (RFC 7845 5.1.1): 0 (one mono or stereo
    /// stream), 1 (up to 8 channels in Vorbis order), 255 (any number of
    /// channels, order unspecified); 2 and 3 are the ambisonics families
    /// of RFC 8486.
    pub mapping_family: u8,
    /// Number of streams in each packet, `N` (implicitly 1 for family 0).
    pub stream_count: u8,
    /// How many of those streams are coupled (stereo), `M`; they come
    /// first.
    pub coupled_count: u8,
    /// The channel mapping table: for each output channel, the decoded
    /// channel it takes (`2j`/`2j+1`: left/right of coupled stream `j`;
    /// `M + k`: uncoupled stream `k`; 255: silence).
    pub mapping: Vec<u8>,
}

/// The order of the output channels of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelOrder {
    /// The Vorbis order of the Vorbis I specification section 4.3.9 (RFC
    /// 7845 5.1.1.2): mono; L R; L C R; FL FR RL RR; FL C FR RL RR;
    /// FL C FR RL RR LFE; FL C FR SL SR RC LFE; FL C FR SL SR RL RR LFE.
    /// Mapping families 0 and 1.
    Vorbis,
    /// No defined meaning (family 255, or an unrecognized family): the
    /// channels are application-specific.
    Unspecified,
}

impl OpusHead {
    /// Parses an `OpusHead` packet, checking the channel mapping table of
    /// families 1 and 255 (RFC 7845 5.1.1: every entry must name a
    /// decoded channel or be 255, and family 1 has 1 to 8 channels).
    pub fn parse(data: &[u8]) -> Result<OpusHead, Error> {
        if data.len() < 19 || &data[..8] != b"OpusHead" {
            return Err(Error::Malformed("not an OpusHead header"));
        }
        // Only the major version (upper nibble) must be 0.
        if data[8] >> 4 != 0 {
            return Err(Error::Unsupported("OpusHead major version"));
        }
        let channels = data[9];
        if channels == 0 {
            return Err(Error::Malformed("zero channels"));
        }
        let pre_skip = u16::from_le_bytes([data[10], data[11]]);
        let input_sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let output_gain = i16::from_le_bytes([data[16], data[17]]);
        let mapping_family = data[18];
        let (stream_count, coupled_count, mapping) = if mapping_family == 0 {
            if channels > 2 {
                return Err(Error::Malformed("mapping family 0 with more than 2 channels"));
            }
            (1, channels - 1, if channels == 1 { vec![0] } else { vec![0, 1] })
        } else {
            let need = 21 + channels as usize;
            if data.len() < need {
                return Err(Error::Malformed("truncated channel mapping table"));
            }
            let s = data[19];
            let c = data[20];
            if s == 0 || c > s {
                return Err(Error::Malformed("bad stream counts"));
            }
            let mapping = data[21..need].to_vec();
            if mapping_family == 1 || mapping_family == 255 {
                if mapping_family == 1 && channels > 8 {
                    return Err(Error::Malformed("mapping family 1 with more than 8 channels"));
                }
                // N + M decoded channels, at most 255 (RFC 7845 5.1.1).
                let decoded = s as usize + c as usize;
                if decoded > 255 {
                    return Err(Error::Malformed("more than 255 decoded channels"));
                }
                if mapping.iter().any(|&m| m != 255 && m as usize >= decoded) {
                    return Err(Error::Malformed("channel mapping entry out of range"));
                }
            }
            (s, c, mapping)
        };
        Ok(OpusHead {
            channels,
            pre_skip,
            input_sample_rate,
            output_gain,
            mapping_family,
            stream_count,
            coupled_count,
            mapping,
        })
    }

    /// The output gain as a linear factor (RFC 7845 5.1: dB = gain/256).
    pub fn gain_factor(&self) -> f32 {
        10f32.powf(self.output_gain as f32 / (20.0 * 256.0))
    }

    /// What the output channels mean (RFC 7845 5.1.1). A player that
    /// wants WAVE/SMPTE order reorders [`ChannelOrder::Vorbis`] output
    /// for 3, 5, 6, 7 and 8 channels.
    pub fn channel_order(&self) -> ChannelOrder {
        match self.mapping_family {
            0 | 1 => ChannelOrder::Vorbis,
            _ => ChannelOrder::Unspecified,
        }
    }
}

/// Decodes the packets of an Ogg or WebM Opus stream: applies the
/// header's output gain and drops the pre-skip samples (RFC 7845 4.2 and
/// 5.1). Channel mapping families 0, 1 and 255 are supported (through
/// [`MultistreamDecoder`]); the output is in the stream's own channel
/// order ([`OpusHead::channel_order`]).
pub struct StreamDecoder {
    decoder: MultistreamDecoder,
    gain: f32,
    skip_left: usize,
}

impl StreamDecoder {
    /// Creates a decoder from an `OpusHead`.
    pub fn new(head: &OpusHead) -> Result<StreamDecoder, Error> {
        Ok(StreamDecoder {
            decoder: MultistreamDecoder::new(head)?,
            gain: head.gain_factor(),
            skip_left: head.pre_skip as usize,
        })
    }

    /// Number of output channels.
    pub fn channels(&self) -> usize {
        self.decoder.channels()
    }

    /// Decodes one packet; returns interleaved samples after pre-skip.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<f32>, Error> {
        let mut pcm = self.decoder.decode_float(packet)?;
        let ch = self.decoder.channels();
        let drop = self.skip_left.min(pcm.len() / ch);
        self.skip_left -= drop;
        pcm.drain(..drop * ch);
        if self.gain != 1.0 {
            for v in pcm.iter_mut() {
                *v *= self.gain;
            }
        }
        Ok(pcm)
    }

    /// Restarts after a seek; `pre_roll` samples will be discarded (RFC
    /// 7845 recommends decoding at least 80 ms before the seek target).
    pub fn seek_reset(&mut self, pre_roll: usize) {
        self.decoder.reset();
        self.skip_left = pre_roll;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::test_encoder::CeltEncoder;

    #[test]
    fn toc_parsing() {
        let t = Toc::parse(0xF8);
        assert_eq!((t.config, t.mode, t.bandwidth, t.frame_size, t.stereo, t.code), (31, Mode::Celt, Bandwidth::Full, 960, false, 0));
        let t = Toc::parse((16 << 3) | 0x4 | 1);
        assert_eq!((t.mode, t.bandwidth, t.frame_size, t.stereo, t.code), (Mode::Celt, Bandwidth::Narrow, 120, true, 1));
        let t = Toc::parse(3 << 3);
        assert_eq!((t.mode, t.bandwidth, t.frame_size), (Mode::Silk, Bandwidth::Narrow, 2880));
        let t = Toc::parse(13 << 3);
        assert_eq!((t.mode, t.bandwidth, t.frame_size), (Mode::Hybrid, Bandwidth::SuperWide, 960));
    }

    #[test]
    fn frame_packing_codes() {
        // Code 0: one frame.
        let (_, f) = parse_packet(&[0xF8, 1, 2, 3]).unwrap();
        assert_eq!(f, vec![&[1u8, 2, 3][..]]);
        // Code 1: two equal frames.
        let (_, f) = parse_packet(&[0xF9, 1, 2, 3, 4]).unwrap();
        assert_eq!(f, vec![&[1u8, 2][..], &[3, 4][..]]);
        assert!(parse_packet(&[0xF9, 1, 2, 3]).is_err());
        // Code 2: explicit first length.
        let (_, f) = parse_packet(&[0xFA, 1, 9, 7, 8]).unwrap();
        assert_eq!(f, vec![&[9u8][..], &[7, 8][..]]);
        // Two-byte length: 252 + 4*1 = 256.
        let mut p = vec![0xFA, 252, 1];
        p.extend(std::iter::repeat_n(5u8, 256 + 3));
        let (_, f) = parse_packet(&p).unwrap();
        assert_eq!((f[0].len(), f[1].len()), (256, 3));
        // Code 3 CBR with padding: 3 frames of 2 bytes, 2 bytes padding.
        let (_, f) = parse_packet(&[0xFB, 0x43, 2, 1, 1, 2, 2, 3, 3, 0, 0]).unwrap();
        assert_eq!(f, vec![&[1u8, 1][..], &[2, 2][..], &[3, 3][..]]);
        // Code 3 VBR: lengths 1 and 2, last frame gets the rest.
        let (_, f) = parse_packet(&[0xFB, 0x83, 1, 2, 9, 8, 8, 7, 7, 7]).unwrap();
        assert_eq!(f, vec![&[9u8][..], &[8, 8][..], &[7, 7, 7][..]]);
        // Too long: 7 frames of 20 ms.
        assert!(parse_packet(&[0xFB, 0x07]).is_err());
        assert!(parse_packet(&[]).is_err());
        assert_eq!(packet_samples(&[0xFB, 0x03, 0, 0, 0]).unwrap(), 2880);
    }

    #[test]
    fn opus_head() {
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0x00, 0x01, 0]);
        let head = OpusHead::parse(&h).unwrap();
        assert_eq!(head.channels, 2);
        assert_eq!(head.pre_skip, 312);
        assert_eq!(head.input_sample_rate, 48000);
        assert_eq!(head.output_gain, 256);
        assert!((head.gain_factor() - 10f32.powf(1.0 / 20.0)).abs() < 1e-6);
        assert_eq!(head.mapping, vec![0, 1]);
        assert!(OpusHead::parse(&h[..10]).is_err());
    }

    #[test]
    fn lost_and_silk_packets() {
        let mut d = Decoder::new(2).unwrap();
        // Lost packet before anything: 20 ms of silence.
        let pcm = d.decode_float(&[]).unwrap();
        assert_eq!(pcm.len(), 960 * 2);
        assert!(pcm.iter().all(|&v| v == 0.0));
        // A SILK packet (configuration 2: NB, 40 ms) decodes, and loss
        // then follows its length.
        assert_eq!(d.decode_float(&[2 << 3, 0, 0]).unwrap().len(), 1920 * 2);
        assert_eq!(d.decode_float(&[]).unwrap().len(), 1920 * 2);
        // A hybrid packet (configuration 15: FB, 20 ms, stereo).
        assert_eq!(d.decode_float(&[(15 << 3) | 4, 0x55, 0xaa, 0x12, 0x34, 0x56]).unwrap().len(), 960 * 2);
        assert!(Decoder::new(3).is_err());
    }

    #[test]
    fn garbage_silk_and_hybrid_packets_do_not_panic() {
        let mut decoders = [Decoder::new(1).unwrap(), Decoder::new(2).unwrap()];
        let mut seed = 4321u32;
        // SLOP_FUZZ_ITERS runs a longer fuzz locally.
        let iters = std::env::var("SLOP_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000usize);
        for n in 0..iters {
            let d = &mut decoders[n % 2];
            let len = n % 200;
            let mut p = vec![0u8; len + 2];
            for b in p.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *b = (seed >> 16) as u8;
            }
            // Configurations 0-15 (SILK and hybrid), and now and then a
            // CELT one in between to exercise mode switches.
            if n % 7 != 0 {
                p[0] &= 0x7f;
            }
            if let Ok(pcm) = d.decode_float(&p) {
                assert_eq!(pcm.len(), packet_samples(&p).unwrap() * d.channels());
                assert!(pcm.iter().all(|v| v.is_finite()));
            }
        }
    }

    #[test]
    fn garbage_packets_do_not_panic() {
        let mut decoders = [Decoder::new(1).unwrap(), Decoder::new(2).unwrap()];
        let mut seed = 12345u32;
        for len in 0..1500usize {
            let d = &mut decoders[len % 2];
            let len = len % 300;
            let mut p = vec![0u8; len + 2];
            for b in p.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *b = (seed >> 16) as u8;
            }
            // Force CELT configurations, all frame sizes, mono and stereo.
            p[0] = 0x80 | (p[0] & 0x7f);
            if let Ok(pcm) = d.decode_float(&p) {
                assert!(pcm.iter().all(|v| v.is_finite()));
            }
        }
    }

    #[test]
    fn celt_packet_through_opus_layer() {
        // 20 ms full-band mono CELT frames from the test encoder, wrapped
        // in a code 0 packet (TOC config 31).
        let mut enc = CeltEncoder::new(1);
        let mut dec = Decoder::new(1).unwrap();
        let mut input = Vec::new();
        let mut output = Vec::new();
        for f in 0..6 {
            let pcm: Vec<f32> =
                (0..960).map(|i| 0.25 * ((f * 960 + i) as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48000.0).sin()).collect();
            let frame = enc.encode(&pcm, 3, 120, false);
            let mut packet = vec![0xF8];
            packet.extend_from_slice(&frame);
            output.extend(dec.decode_float(&packet).unwrap());
            input.extend(pcm);
        }
        let snr = crate::opus::test_encoder::snr_db(&input, &output, 1, 120, 960);
        assert!(snr > 15.0, "SNR {snr} dB");
    }
}
