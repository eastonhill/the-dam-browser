//! Multistream Opus (RFC 7845 section 5.1.1, RFC 6716 Appendix B).
//!
//! A stream with more than two channels carries `N` elementary Opus
//! streams in every packet: the first `M` of them coupled (stereo), the
//! rest mono. All but the last use the self-delimiting framing of RFC
//! 6716 Appendix B ([`super::parse_self_delimited`]), so each one's end
//! is known; the last uses the regular framing and takes the rest of the
//! packet. All streams of a packet must have the same duration.
//!
//! The `N + M` decoded channels (left and right of each coupled stream,
//! then each mono stream) are assigned to the output channels by the
//! channel mapping table of the `OpusHead`: output channel `i` takes
//! decoded channel `mapping[i]`, or silence when that is 255. For mapping
//! family 1 the output is in Vorbis channel order (RFC 7845 5.1.1.2,
//! [`super::ChannelOrder::Vorbis`]); family 255 leaves the meaning of the
//! channels to the application; family 0 is the one-stream case.

use super::{Decoder, Error, OpusHead, Toc, parse_packet, parse_self_delimited, MAX_PACKET_SAMPLES};

/// A decoder for the packets of a multistream Opus stream (any of
/// mapping families 0, 1 and 255), producing `channels` interleaved
/// output channels at 48 kHz. It applies neither the pre-skip nor the
/// output gain; [`super::StreamDecoder`] adds those.
pub struct MultistreamDecoder {
    channels: usize,
    coupled: usize,
    /// One decoder per stream: `coupled` stereo ones, then mono ones.
    streams: Vec<Decoder>,
    mapping: Vec<u8>,
    /// Duration of the last packet, the length of a lost one.
    last_packet_samples: usize,
}

impl MultistreamDecoder {
    /// Creates a decoder for the streams and channel mapping of `head`.
    /// The mapping is checked again (the fields of an [`OpusHead`] are
    /// public), so an inconsistent header is an error, never a panic.
    pub fn new(head: &OpusHead) -> Result<MultistreamDecoder, Error> {
        if !matches!(head.mapping_family, 0 | 1 | 255) {
            return Err(Error::Unsupported("channel mapping family"));
        }
        let channels = head.channels as usize;
        let streams = head.stream_count as usize;
        let coupled = head.coupled_count as usize;
        if channels == 0 || head.mapping.len() != channels {
            return Err(Error::BadChannelCount(channels));
        }
        if streams == 0 || coupled > streams {
            return Err(Error::Malformed("bad stream counts"));
        }
        let decoded = streams + coupled;
        if decoded > 255 || head.mapping.iter().any(|&m| m != 255 && m as usize >= decoded) {
            return Err(Error::Malformed("channel mapping entry out of range"));
        }
        let mut decoders = Vec::with_capacity(streams);
        for s in 0..streams {
            decoders.push(Decoder::new(if s < coupled { 2 } else { 1 })?);
        }
        Ok(MultistreamDecoder { channels, coupled, streams: decoders, mapping: head.mapping.clone(), last_packet_samples: 960 })
    }

    /// Number of output channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Number of elementary streams in each packet.
    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    /// Forgets all decoder history (after a seek).
    pub fn reset(&mut self) {
        for d in &mut self.streams {
            d.reset();
        }
    }

    /// Splits a multistream packet into the TOC and frames of each
    /// stream, checking that all streams last equally long (RFC 7845
    /// 5.1.1). Returns them and that duration in samples per channel.
    pub fn split_packet<'a>(&self, packet: &'a [u8]) -> Result<(Vec<(Toc, Vec<&'a [u8]>)>, usize), Error> {
        split_multistream(packet, self.streams.len())
    }

    /// Decodes a packet to interleaved samples in -1.0..1.0 at 48 kHz,
    /// in the channel order of the mapping table. An empty packet means a
    /// lost packet: silence as long as the previous packet. A packet whose
    /// framing is malformed (or whose streams differ in duration) is an
    /// error found before any stream is decoded, so it leaves the
    /// decoders' state unchanged.
    pub fn decode_float(&mut self, packet: &[u8]) -> Result<Vec<f32>, Error> {
        if packet.is_empty() {
            let samples = self.last_packet_samples;
            let outs: Vec<Vec<f32>> = self.streams.iter_mut().map(|d| d.decode_lost(samples)).collect();
            return Ok(self.assemble(&outs, samples));
        }
        let (parsed, samples) = split_multistream(packet, self.streams.len())?;
        let mut outs = Vec::with_capacity(parsed.len());
        for (d, (toc, frames)) in self.streams.iter_mut().zip(&parsed) {
            outs.push(d.decode_frames(toc, frames)?);
        }
        self.last_packet_samples = samples;
        // The one-stream case with the identity mapping (family 0) needs
        // no copy.
        let identity = self.mapping.iter().enumerate().all(|(i, &m)| m as usize == i);
        if outs.len() == 1 && identity && self.streams[0].channels() == self.channels {
            return Ok(outs.pop().unwrap_or_default());
        }
        Ok(self.assemble(&outs, samples))
    }

    /// Like [`MultistreamDecoder::decode_float`], converted to 16-bit
    /// samples.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, Error> {
        Ok(super::to_i16(&self.decode_float(packet)?))
    }

    /// Interleaves the streams' outputs (`samples` per channel each) into
    /// the output channels through the mapping table
    /// (`opus_multistream_decode_native` of the reference decoder).
    fn assemble(&self, outs: &[Vec<f32>], samples: usize) -> Vec<f32> {
        let ch = self.channels;
        let mut out = vec![0f32; samples * ch];
        for (c, &m) in self.mapping.iter().enumerate() {
            if m == 255 {
                continue;
            }
            let m = m as usize;
            let (stream, stride, offset) =
                if m < 2 * self.coupled { (m / 2, 2, m % 2) } else { (m - self.coupled, 1, 0) };
            let Some(src) = outs.get(stream) else { continue };
            for (i, frame) in out.chunks_exact_mut(ch).enumerate() {
                frame[c] = src.get(i * stride + offset).copied().unwrap_or(0.0);
            }
        }
        out
    }
}

/// Splits a packet of `streams` elementary streams (RFC 7845 5.1.1): the
/// first `streams - 1` self-delimited, the last in regular framing.
fn split_multistream(packet: &[u8], streams: usize) -> Result<(Vec<(Toc, Vec<&[u8]>)>, usize), Error> {
    let mut parsed = Vec::with_capacity(streams);
    let mut rest = packet;
    let mut samples = None;
    for s in 0..streams {
        let (toc, frames) = if s + 1 < streams {
            let (toc, frames, used) = parse_self_delimited(rest)?;
            rest = &rest[used..];
            (toc, frames)
        } else {
            parse_packet(rest)?
        };
        let n = toc.frame_size * frames.len();
        if n > MAX_PACKET_SAMPLES {
            return Err(Error::Malformed("packet longer than 120 ms"));
        }
        if *samples.get_or_insert(n) != n {
            return Err(Error::Malformed("streams of different durations"));
        }
        parsed.push((toc, frames));
    }
    Ok((parsed, samples.unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::super::test_encoder::CeltEncoder;
    use super::super::{ChannelOrder, packet_samples};
    use super::*;

    /// Writes a frame length (RFC 6716 3.2.1).
    fn put_len(out: &mut Vec<u8>, l: usize) {
        if l < 252 {
            out.push(l as u8);
        } else {
            let b0 = 252 + (l - 252) % 4;
            out.push(b0 as u8);
            out.push(((l - b0) / 4) as u8);
        }
    }

    /// Rewrites a packet in regular framing into self-delimiting framing
    /// (RFC 6716 Appendix B), keeping its frame packing code. Code 3
    /// padding is kept as `padding` bytes of padding.
    fn self_delimit(packet: &[u8], padding: usize) -> Vec<u8> {
        let (toc, frames) = parse_packet(packet).unwrap();
        let mut out = vec![packet[0]];
        match toc.code {
            0 | 1 => put_len(&mut out, frames[0].len()),
            2 => {
                put_len(&mut out, frames[0].len());
                put_len(&mut out, frames[1].len());
            }
            _ => {
                let vbr = packet[1] & 0x80 != 0;
                out.push((packet[1] & 0xbf) | if padding > 0 { 0x40 } else { 0 });
                if padding > 0 {
                    let mut p = padding;
                    while p >= 255 {
                        out.push(255);
                        p -= 254;
                    }
                    out.push(p as u8);
                }
                if vbr {
                    for f in &frames {
                        put_len(&mut out, f.len());
                    }
                } else {
                    put_len(&mut out, frames[0].len());
                }
            }
        }
        for f in &frames {
            out.extend_from_slice(f);
        }
        out.extend(std::iter::repeat_n(0u8, if toc.code == 3 { padding } else { 0 }));
        out
    }

    #[test]
    fn self_delimited_framing() {
        // Code 0: TOC, length 3, frame, then the next packet's bytes.
        let (toc, f, used) = parse_self_delimited(&[0xF8, 3, 1, 2, 3, 99, 98]).unwrap();
        assert_eq!((toc.code, f, used), (0, vec![&[1u8, 2, 3][..]], 5));
        // Code 1: one length for both frames.
        let (_, f, used) = parse_self_delimited(&[0xF9, 2, 1, 1, 2, 2, 7]).unwrap();
        assert_eq!((f, used), (vec![&[1u8, 1][..], &[2, 2][..]], 6));
        // Code 2: both lengths.
        let (_, f, used) = parse_self_delimited(&[0xFA, 1, 2, 9, 8, 8, 5]).unwrap();
        assert_eq!((f, used), (vec![&[9u8][..], &[8, 8][..]], 6));
        // Code 3 CBR with 2 bytes of padding: 3 frames of 2 bytes.
        let (_, f, used) = parse_self_delimited(&[0xFB, 0x43, 2, 2, 1, 1, 2, 2, 3, 3, 0, 0, 42]).unwrap();
        assert_eq!((f, used), (vec![&[1u8, 1][..], &[2, 2][..], &[3, 3][..]], 12));
        // Code 3 VBR: all three lengths.
        let (_, f, used) = parse_self_delimited(&[0xFB, 0x83, 1, 2, 3, 9, 8, 8, 7, 7, 7]).unwrap();
        assert_eq!((f, used), (vec![&[9u8][..], &[8, 8][..], &[7, 7, 7][..]], 11));
        // Two-byte length 256 = 252 + 4 * 1.
        let mut p = vec![0xF8, 252, 1];
        p.extend(std::iter::repeat_n(5u8, 256));
        let (_, f, used) = parse_self_delimited(&p).unwrap();
        assert_eq!((f[0].len(), used), (256, 259));
        // Truncated: frame, padding, lengths; too long; zero frames.
        assert!(parse_self_delimited(&[0xF8, 3, 1, 2]).is_err());
        assert!(parse_self_delimited(&[0xFB, 0x41, 5, 1, 1]).is_err());
        assert!(parse_self_delimited(&[0xFB, 0x83, 1]).is_err());
        assert!(parse_self_delimited(&[0xFB, 0x07, 0]).is_err());
        assert!(parse_self_delimited(&[0xFB, 0x00, 0]).is_err());
        assert!(parse_self_delimited(&[0xF8, 255, 255]).is_err());
        assert!(parse_self_delimited(&[]).is_err());
        // The helper's output parses back to the same frames.
        for packet in [&[0xF8u8, 1, 2, 3][..], &[0xF9, 1, 2, 3, 4], &[0xFA, 1, 9, 7, 8], &[0xFB, 0x83, 1, 2, 9, 8, 8, 7, 7, 7]] {
            let (_, want) = parse_packet(packet).unwrap();
            let sd = self_delimit(packet, 300);
            let (_, got, used) = parse_self_delimited(&sd).unwrap();
            assert_eq!((got, used), (want, sd.len()));
        }
    }

    /// A 5.1 header as libopus makes it: 4 streams, 2 coupled (FL/FR and
    /// RL/RR), then C and LFE mono; Vorbis order FL C FR RL RR LFE.
    fn head_51() -> OpusHead {
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 6, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 1, 4, 2, 0, 4, 1, 2, 3, 5]);
        OpusHead::parse(&h).unwrap()
    }

    fn tone(f: f32, n: usize, start: usize, channels: usize) -> Vec<f32> {
        (0..n * channels)
            .map(|k| {
                let (i, c) = (k / channels, k % channels);
                0.2 * ((start + i) as f32 * 2.0 * std::f32::consts::PI * (f + 110.0 * c as f32) / 48000.0).sin()
            })
            .collect()
    }

    /// One 20 ms packet per stream of a 5.1 stream, in different frame
    /// packings: stream 0 one 20 ms frame (code 0), stream 1 two 10 ms
    /// CBR frames (code 1), stream 2 two 10 ms VBR frames (code 3, with
    /// padding), stream 3 two 10 ms frames of different sizes (code 2).
    fn stream_packets(encs: &mut [CeltEncoder; 4], k: usize) -> [Vec<u8>; 4] {
        let at = k * 960;
        // TOC configurations 31 (FB 20 ms) and 30 (FB 10 ms); 0x4 is stereo.
        let mut p0 = vec![0xF8 | 0x4];
        p0.extend(encs[0].encode(&tone(300.0, 960, at, 2), 3, 160, false));
        let mut p1 = vec![0xF0 | 0x4 | 1];
        for h in 0..2 {
            p1.extend(encs[1].encode(&tone(500.0, 480, at + h * 480, 2), 2, 70, false));
        }
        let a = encs[2].encode(&tone(700.0, 480, at, 1), 2, 40, false);
        let b = encs[2].encode(&tone(700.0, 480, at + 480, 1), 2, 55, false);
        let mut p2 = vec![0xF0 | 3, 0x82, a.len() as u8];
        p2.extend(&a);
        p2.extend(&b);
        let a = encs[3].encode(&tone(60.0, 480, at, 1), 2, 30, false);
        let b = encs[3].encode(&tone(60.0, 480, at + 480, 1), 2, 20, false);
        let mut p3 = vec![0xF0 | 2, a.len() as u8];
        p3.extend(&a);
        p3.extend(&b);
        [p0, p1, p2, p3]
    }

    fn new_encoders() -> [CeltEncoder; 4] {
        [CeltEncoder::new(2), CeltEncoder::new(2), CeltEncoder::new(1), CeltEncoder::new(1)]
    }

    #[test]
    fn multistream_matches_its_streams_decoded_alone() {
        let head = head_51();
        assert_eq!(head.channel_order(), ChannelOrder::Vorbis);
        let mut ms = MultistreamDecoder::new(&head).unwrap();
        assert_eq!((ms.channels(), ms.stream_count()), (6, 4));
        let mut alone = [Decoder::new(2).unwrap(), Decoder::new(2).unwrap(), Decoder::new(1).unwrap(), Decoder::new(1).unwrap()];
        let mut encs = new_encoders();
        for k in 0..6 {
            let packets = stream_packets(&mut encs, k);
            let mut packet = Vec::new();
            for (s, p) in packets.iter().enumerate() {
                if s < 3 {
                    packet.extend(self_delimit(p, if s == 2 { 3 } else { 0 }));
                } else {
                    packet.extend(p);
                }
            }
            assert_eq!(packet_samples(&packet).unwrap(), 960);
            let out = ms.decode_float(&packet).unwrap();
            assert_eq!(out.len(), 960 * 6);
            let refs: Vec<Vec<f32>> = alone.iter_mut().zip(&packets).map(|(d, p)| d.decode_float(p).unwrap()).collect();
            // Vorbis order FL C FR RL RR LFE from decoded channels
            // 0 4 1 2 3 5: stream 0 left, stream 2, stream 0 right,
            // stream 1 left and right, stream 3.
            for i in 0..960 {
                let want = [refs[0][2 * i], refs[2][i], refs[0][2 * i + 1], refs[1][2 * i], refs[1][2 * i + 1], refs[3][i]];
                assert_eq!(&out[i * 6..i * 6 + 6], &want, "sample {i} of packet {k}");
            }
            // The tones are there (not all silence).
            assert!(out.iter().map(|v| v.abs()).fold(0.0, f32::max) > 0.05);
        }
        // A lost packet: silence on all channels, as long as the last.
        let lost = ms.decode_float(&[]).unwrap();
        assert_eq!(lost.len(), 960 * 6);
        assert!(lost.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn silent_channels_family_255_and_family_0() {
        // Family 255, 3 output channels from one mono stream: the stream,
        // silence, the stream again.
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 3, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 255, 1, 0, 0, 255, 0]);
        let head = OpusHead::parse(&h).unwrap();
        assert_eq!(head.channel_order(), ChannelOrder::Unspecified);
        let mut ms = MultistreamDecoder::new(&head).unwrap();
        let mut alone = Decoder::new(1).unwrap();
        let mut enc = CeltEncoder::new(1);
        let mut packet = vec![0xF8];
        packet.extend(enc.encode(&tone(440.0, 960, 0, 1), 3, 100, false));
        let out = ms.decode_float(&packet).unwrap();
        let want = alone.decode_float(&packet).unwrap();
        for i in 0..960 {
            assert_eq!(&out[i * 3..i * 3 + 3], &[want[i], 0.0, want[i]]);
        }
        // Family 0 stereo is one coupled stream, unchanged.
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        let mut ms = MultistreamDecoder::new(&OpusHead::parse(&h).unwrap()).unwrap();
        let mut alone = Decoder::new(2).unwrap();
        assert_eq!(ms.decode_float(&packet).unwrap(), alone.decode_float(&packet).unwrap());
    }

    #[test]
    fn bad_headers_and_packets_are_errors() {
        // Family 1 with 9 channels; a mapping entry past N + M = 3.
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 9, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 1, 9, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(OpusHead::parse(&h).is_err());
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 1, 2, 1, 0, 3]);
        assert!(OpusHead::parse(&h).is_err());
        // Inconsistent hand-made headers and unsupported families.
        let mut head = head_51();
        head.mapping.pop();
        assert!(MultistreamDecoder::new(&head).is_err());
        let mut head = head_51();
        head.mapping[0] = 7;
        assert!(MultistreamDecoder::new(&head).is_err());
        let mut head = head_51();
        head.mapping_family = 2;
        assert!(matches!(MultistreamDecoder::new(&head), Err(Error::Unsupported(_))));

        let mut ms = MultistreamDecoder::new(&head_51()).unwrap();
        let mut encs = new_encoders();
        let packets = stream_packets(&mut encs, 0);
        let mut good = Vec::new();
        for (s, p) in packets.iter().enumerate() {
            good.extend(if s < 3 { self_delimit(p, 0) } else { p.clone() });
        }
        // Too few streams: the last one is missing.
        let short: Vec<u8> = packets[..3].iter().enumerate().flat_map(|(s, p)| if s < 2 { self_delimit(p, 0) } else { p.clone() }).collect();
        assert!(ms.decode_float(&short).is_err());
        // A stream of a different duration (the first one a 10 ms frame).
        let mut odd = good.clone();
        odd[0] = 0xF0 | 0x4;
        assert_eq!(ms.decode_float(&odd), Err(Error::Malformed("streams of different durations")));
        // Every truncation is an error or decodes; none panics.
        for n in 0..good.len() {
            if let Ok(pcm) = ms.decode_float(&good[..n]) {
                assert_eq!(pcm.len() % 6, 0);
            }
        }
        assert_eq!(ms.decode_float(&good).unwrap().len(), 960 * 6);
    }

    #[test]
    fn garbage_multistream_packets_do_not_panic() {
        let mut ms = MultistreamDecoder::new(&head_51()).unwrap();
        let mut seed = 999u32;
        for n in 0..2000usize {
            let mut p = vec![0u8; 2 + n % 400];
            for b in p.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *b = (seed >> 16) as u8;
            }
            // Small self-delimited lengths now and then, so later streams
            // are reached.
            if n % 2 == 0 {
                p[1] = (n % 40) as u8;
            }
            if let Ok(pcm) = ms.decode_float(&p) {
                assert_eq!(pcm.len(), packet_samples(&p).unwrap() * 6);
                assert!(pcm.iter().all(|v| v.is_finite()));
            }
        }
    }
}
