//! `decodeAudioData`: a whole audio file to planar `f32` at the context's
//! sample rate. WAV (PCM and IEEE float) is read here; WebM, MP4 and Ogg go
//! through the media element's demuxers and decoders (Opus, Vorbis, and AAC
//! where the system has a decoder).

/// Decoded audio: planar channels at `rate`.
pub struct Decoded {
    pub rate: u32,
    pub channels: Vec<Vec<f32>>,
}

pub fn decode(data: &[u8], target_rate: u32) -> Result<Decoded, String> {
    let (rate, channels, interleaved) = if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        wav(data)?
    } else {
        let media = crate::media::demux(data).map_err(|e| e.1)?;
        let track = media.audio.ok_or_else(|| "no audio track we can decode".to_string())?;
        let pcm = crate::media::decode_track(&track)?;
        (track.rate, usize::from(track.channels.max(1)), pcm)
    };
    if channels == 0 || rate == 0 {
        return Err("no audio".into());
    }
    let frames = interleaved.len() / channels;
    let interleaved = if rate != target_rate && frames > 0 {
        let mut r = crate::audio::Resampler::new(rate, target_rate, channels);
        r.process_all(&interleaved)
    } else {
        interleaved
    };
    let frames = interleaved.len() / channels;
    let mut out = vec![Vec::with_capacity(frames); channels];
    for f in interleaved.chunks_exact(channels) {
        for (c, x) in f.iter().enumerate() {
            out[c].push(*x);
        }
    }
    Ok(Decoded { rate: target_rate, channels: out })
}

/// A RIFF WAVE file: integer PCM of 8 to 32 bits, or 32/64-bit float
/// (format tags 1 and 3, or WAVE_FORMAT_EXTENSIBLE carrying either).
fn wav(data: &[u8]) -> Result<(u32, usize, Vec<f32>), String> {
    let u16le = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
    let u32le = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let mut pos = 12;
    let mut fmt: Option<(u16, usize, u32, u16)> = None;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32le(&data[pos + 4..]) as usize;
        let body = &data[pos + 8..(pos + 8 + size).min(data.len())];
        if id == b"fmt " && body.len() >= 16 {
            let mut tag = u16le(body);
            if tag == 0xFFFE && body.len() >= 26 {
                tag = u16le(&body[24..]);
            }
            fmt = Some((tag, u16le(&body[2..]) as usize, u32le(&body[4..]), u16le(&body[14..])));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = fmt.ok_or("WAV data before its format")?;
            if channels == 0 {
                return Err("WAV with no channels".into());
            }
            let bytes = (bits as usize).div_ceil(8);
            let samples: Vec<f32> = match (tag, bits) {
                (1, 8) => body.iter().map(|b| (*b as f32 - 128.0) / 128.0).collect(),
                (1, 16) => body.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect(),
                (1, 24) => body.chunks_exact(3).map(|b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0).collect(),
                (1, 32) => body.chunks_exact(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0).collect(),
                (3, 32) => body.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
                (3, 64) => body.chunks_exact(8).map(|b| f64::from_le_bytes(b.try_into().unwrap()) as f32).collect(),
                _ => return Err(format!("unsupported WAV format {tag}/{bits} bits")),
            };
            let _ = bytes;
            let whole = samples.len() / channels * channels;
            let mut samples = samples;
            samples.truncate(whole);
            return Ok((rate, channels, samples));
        }
        pos += 8 + size + (size & 1);
    }
    Err("WAV without data".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_16_bit_wav() {
        let mut f = Vec::new();
        f.extend_from_slice(b"RIFF\0\0\0\0WAVEfmt ");
        f.extend_from_slice(&16u32.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&2u16.to_le_bytes());
        f.extend_from_slice(&8000u32.to_le_bytes());
        f.extend_from_slice(&32000u32.to_le_bytes());
        f.extend_from_slice(&4u16.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f.extend_from_slice(b"data");
        f.extend_from_slice(&8u32.to_le_bytes());
        for s in [16384i16, -16384, 0, 32767] {
            f.extend_from_slice(&s.to_le_bytes());
        }
        let d = super::decode(&f, 8000).unwrap();
        assert_eq!(d.channels.len(), 2);
        assert_eq!(d.channels[0], vec![0.5, 0.0]);
        assert_eq!(d.channels[1][0], -0.5);
    }
}
