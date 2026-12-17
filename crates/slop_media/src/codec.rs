//! The interface to decoders this crate does not have itself.
//!
//! VP8, VP9, Opus and Vorbis are decoded by this crate. H.264 and AAC are
//! not: an application that wants to play them hands the work to something
//! else (the operating system's decoders, as `slopbrowse` does) through the
//! traits here, the way `slop_net` leaves TLS to a `TlsConnector`. A decoder
//! written in this crate later implements the same traits and takes the
//! place of the outside one without the callers changing.
//!
//! The traits deal in what the containers of this crate give (a sample's
//! bytes and times, and the codec configuration from the sample entry) and
//! what its own decoders produce (8-bit 4:2:0 pictures, interleaved `f32`
//! sound).

/// A codec decoded by an outside decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalCodec {
    /// H.264 / AVC (ITU-T H.264, ISO/IEC 14496-10) as stored in MP4
    /// (ISO/IEC 14496-15): length-prefixed NAL units, configured by the
    /// `AVCDecoderConfigurationRecord` of the `avcC` box.
    H264,
    /// MPEG-4 AAC (ISO/IEC 14496-3) as stored in MP4: raw access units,
    /// configured by an `AudioSpecificConfig`.
    Aac,
}

/// Pixel layout of a decoded [`VideoFrame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VideoPixelFormat {
    /// 3-plane 8-bit YUV 4:2:0 (`planes[0]=Y`, `planes[1]=U`, `planes[2]=V`).
    #[default]
    Yuv420p,
    /// 2-plane 8-bit semi-planar NV12 (`planes[0]=Y`, `planes[1]=interleaved UV`, `planes[2]=empty`).
    Nv12,
}

/// A decoded picture: 8-bit 4:2:0 planar (`Yuv420p`) or semi-planar (`Nv12`),
/// each plane with its own row length.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    /// Presentation time in seconds, as given with the sample it came from.
    pub pts: f64,
    pub width: usize,
    pub height: usize,
    pub format: VideoPixelFormat,
    /// For `Yuv420p`: Y, U, V. For `Nv12`: Y, interleaved UV, empty.
    pub planes: [Vec<u8>; 3],
    pub strides: [usize; 3],
}

/// One coded sample for a [`VideoDecoder`].
#[derive(Clone, Copy, Debug)]
pub struct VideoSample<'a> {
    pub data: &'a [u8],
    /// Presentation time in seconds.
    pub pts: f64,
    /// Decode time in seconds: samples are given in this order.
    pub dts: f64,
    pub keyframe: bool,
}

/// A video decoder that may reorder: samples go in in decode order, and
/// pictures come out in presentation order, any number per sample.
pub trait VideoDecoder: Send {
    /// Decode one sample and return the pictures that are ready.
    fn decode(&mut self, sample: VideoSample<'_>) -> Result<Vec<VideoFrame>, String>;
    /// No more samples follow: the pictures still held back.
    fn finish(&mut self) -> Vec<VideoFrame>;
}

/// An audio decoder: one coded sample in, interleaved samples out.
pub trait AudioDecoder: Send {
    /// Decode one sample to interleaved `f32` samples with
    /// [`AudioDecoder::channels`] channels in WAVE order (front left,
    /// front right, centre, LFE, back left, back right, ...).
    fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>, String>;
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
}

/// Where outside decoders come from.
pub trait CodecProvider: Send + Sync {
    /// Whether this provider decodes `codec` on this machine.
    fn supports(&self, codec: ExternalCodec) -> bool;
    /// A decoder for H.264 with this `avcC` record.
    fn video(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn VideoDecoder>, String>;
    /// A decoder for AAC with this `AudioSpecificConfig`.
    fn audio(&self, codec: ExternalCodec, config: &[u8]) -> Result<Box<dyn AudioDecoder>, String>;
}

/// What an MPEG-4 `AudioSpecificConfig` (ISO/IEC 14496-3 1.6.2.1) says
/// about the sound: the rate and channel count a decoder outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacConfig {
    /// Audio object type (2: AAC LC, 5: SBR, 29: PS).
    pub object_type: u8,
    /// Output sampling rate: the extension rate when SBR is signalled.
    pub sample_rate: u32,
    /// Output channels (two for parametric stereo).
    pub channels: u16,
}

impl AacConfig {
    /// Parse the start of an `AudioSpecificConfig`.
    pub fn parse(data: &[u8]) -> Option<AacConfig> {
        const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];
        let mut bits = Bits { data, at: 0 };
        let object_type = |b: &mut Bits| -> Option<u8> {
            let t = b.read(5)?;
            Some(if t == 31 { 32 + b.read(6)? as u8 } else { t as u8 })
        };
        let rate = |b: &mut Bits| -> Option<u32> {
            match b.read(4)? {
                15 => b.read(24),
                i => RATES.get(i as usize).copied(),
            }
        };
        let kind = object_type(&mut bits)?;
        let mut sample_rate = rate(&mut bits)?;
        let channel_config = bits.read(4)?;
        let mut channels = match channel_config {
            1..=6 => channel_config as u16,
            7 => 8,
            _ => return None,
        };
        // Explicit SBR (5) or parametric stereo (29): the output rate
        // follows, then the object type of the core coder.
        if kind == 5 || kind == 29 {
            if kind == 29 {
                channels = 2;
            }
            sample_rate = rate(&mut bits)?;
            let _core = object_type(&mut bits)?;
        }
        (sample_rate > 0).then_some(AacConfig { object_type: kind, sample_rate, channels })
    }

    /// Rewrite an explicit SBR `AudioSpecificConfig` (`object_type == 5`) whose
    /// extension sample rate equals its core sample rate and whose core coder
    /// is AAC-LC (`2`) into a plain AAC-LC `AudioSpecificConfig`.
    ///
    /// Players such as `hls.js` emit this 4-byte config (e.g. `2A 12 08 00` for
    /// 44.1 kHz stereo or `29 91 88 00` for 48 kHz stereo) for Chrome MSE even
    /// on plain AAC-LC streams without SBR data. Passing it directly to FFmpeg
    /// enables downsampled 1:1 SBR, which stretches each AAC-LC frame to half
    /// pitch and truncates it to 1024 samples with discontinuities every frame.
    /// Genuine dual-rate HE-AAC (`ext_rate != core_rate`, e.g. 22.05 -> 44.1 kHz)
    /// is left untouched.
    pub fn strip_same_rate_sbr(data: &[u8]) -> Option<Vec<u8>> {
        const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];
        let mut bits = Bits { data, at: 0 };
        let read_aot = |b: &mut Bits| -> Option<u8> {
            let t = b.read(5)?;
            Some(if t == 31 { 32 + b.read(6)? as u8 } else { t as u8 })
        };
        let read_rate = |b: &mut Bits| -> Option<(u32, u32)> {
            let idx = b.read(4)?;
            let hz = if idx == 15 { b.read(24)? } else { *RATES.get(idx as usize)? };
            Some((idx, hz))
        };
        if read_aot(&mut bits)? != 5 {
            return None;
        }
        let (core_idx, core_rate) = read_rate(&mut bits)?;
        let channel_config = bits.read(4)?;
        let (_, ext_rate) = read_rate(&mut bits)?;
        let core_aot = read_aot(&mut bits)?;
        if core_aot != 2 || core_rate == 0 || core_rate != ext_rate {
            return None;
        }

        let mut writer = BitWriter::default();
        writer.write(u32::from(core_aot), 5);
        writer.write(core_idx, 4);
        if core_idx == 15 {
            writer.write(core_rate, 24);
        }
        writer.write(channel_config, 4);
        let mut tail = Vec::with_capacity((data.len() * 8).saturating_sub(bits.at));
        while let Some(bit) = bits.read(1) {
            tail.push(bit);
        }
        let last_one = tail.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        let keep = last_one.max(3);
        for i in 0..keep {
            writer.write(tail.get(i).copied().unwrap_or(0), 1);
        }
        Some(writer.finish())
    }
}

/// The `AudioSpecificConfig` inside an MP4 `esds` box payload (the box
/// body after its header, starting with version and flags): the
/// `DecoderSpecificInfo` (tag 5) of the `DecoderConfigDescriptor` (tag 4)
/// of the `ES_Descriptor` (tag 3), ISO/IEC 14496-1 7.2.6.
pub fn audio_specific_config(esds: &[u8]) -> Option<&[u8]> {
    // A descriptor: its tag, a length of up to four 7-bit groups, the body.
    fn descriptor(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, mut rest) = data.split_first()?;
        let mut len = 0usize;
        for _ in 0..4 {
            let (&b, tail) = rest.split_first()?;
            rest = tail;
            len = (len << 7) | usize::from(b & 0x7f);
            if b & 0x80 == 0 {
                break;
            }
        }
        (len <= rest.len()).then(|| (tag, &rest[..len], &rest[len..]))
    }
    let (tag, es, _) = descriptor(esds.get(4..)?)?;
    if tag != 3 {
        return None;
    }
    // ES_ID (2 bytes), flags (1), and the optional fields they announce.
    let flags = *es.get(2)?;
    let mut skip = 3;
    if flags & 0x80 != 0 {
        skip += 2;
    }
    if flags & 0x40 != 0 {
        skip += 1 + usize::from(*es.get(skip)?);
    }
    if flags & 0x20 != 0 {
        skip += 2;
    }
    let mut rest = es.get(skip..)?;
    while let Some((tag, body, tail)) = descriptor(rest) {
        if tag == 4 {
            // objectTypeIndication, streamType, bufferSize, two bitrates: 13 bytes.
            let mut inner = body.get(13..)?;
            while let Some((tag, info, tail)) = descriptor(inner) {
                if tag == 5 {
                    return Some(info);
                }
                inner = tail;
            }
            return None;
        }
        rest = tail;
    }
    None
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.at / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(v)
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bits: u8,
    cur: u8,
}

impl BitWriter {
    fn write(&mut self, value: u32, count: usize) {
        for shift in (0..count).rev() {
            self.cur = (self.cur << 1) | (((value >> shift) & 1) as u8);
            self.bits += 1;
            if self.bits == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.bytes.push(self.cur << (8 - self.bits));
        }
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_same_rate_sbr_rewrites_hlsjs_chrome_config() {
        // hls.js Chrome workaround: SBR (5), 44.1 kHz stereo, ext 44.1 kHz, core AAC-LC (2).
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x2A, 0x12, 0x08, 0x00]), Some(vec![0x12, 0x10]));
        // hls.js Chrome workaround: SBR (5), 48 kHz stereo, ext 48 kHz, core AAC-LC (2).
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x29, 0x91, 0x88, 0x00]), Some(vec![0x11, 0x90]));
        // Preserves non-zero GASpecificConfig bits (e.g. frameLengthFlag = 1).
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x2A, 0x12, 0x0A, 0x00]), Some(vec![0x12, 0x14]));
        // Genuine dual-rate HE-AAC (24 -> 48 kHz and 22.05 -> 44.1 kHz) is untouched.
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x2B, 0x11, 0x88]), None);
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x2B, 0x92, 0x08, 0x00]), None);
        // Plain AAC-LC is untouched.
        assert_eq!(AacConfig::strip_same_rate_sbr(&[0x12, 0x10]), None);
    }

    #[test]
    fn audio_specific_config_gives_rate_and_channels() {
        // AAC LC, 44.1 kHz, stereo: 00010 0100 0010 000.
        assert_eq!(AacConfig::parse(&[0x12, 0x10]), Some(AacConfig { object_type: 2, sample_rate: 44_100, channels: 2 }));
        // AAC LC, 48 kHz, 5.1.
        assert_eq!(AacConfig::parse(&[0x11, 0xB0]), Some(AacConfig { object_type: 2, sample_rate: 48_000, channels: 6 }));
        // Explicit SBR: object type 5, core 24 kHz, stereo, output 48 kHz, core AAC LC.
        // 00101 0110 0010 0011 00010 ...
        assert_eq!(AacConfig::parse(&[0x2B, 0x11, 0x88]), Some(AacConfig { object_type: 5, sample_rate: 48_000, channels: 2 }));
        assert_eq!(AacConfig::parse(&[0x12]), None);
        assert_eq!(AacConfig::parse(&[]), None);
    }

    #[test]
    fn esds_holds_the_audio_specific_config() {
        // Version and flags, ES_Descriptor (ES_ID 1, no flags) holding a
        // DecoderConfigDescriptor (MPEG-4 audio) with a 2-byte
        // DecoderSpecificInfo, then an SLConfigDescriptor.
        let esds = [
            0, 0, 0, 0, 0x03, 0x19, 0x00, 0x01, 0x00, 0x04, 0x11, 0x40, 0x15, 0, 0, 0, 0, 0, 0xFA, 0x00, 0, 0, 0xFA, 0x00, 0x05, 0x02, 0x12, 0x10, 0x06, 0x01, 0x02,
        ];
        assert_eq!(audio_specific_config(&esds), Some(&[0x12, 0x10][..]));
        // Lengths written with the 0x80 continuation bytes some muxers use.
        let long = [0, 0, 0, 0, 0x03, 0x80, 0x80, 0x80, 0x1C, 0x00, 0x01, 0x00, 0x04, 0x80, 0x80, 0x80, 0x14, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05, 0x80, 0x80, 0x80, 0x02, 0x11, 0x90];
        assert_eq!(audio_specific_config(&long), Some(&[0x11, 0x90][..]));
        assert_eq!(audio_specific_config(&[0, 0, 0, 0, 0x04, 0x00]), None);
    }
}
