//! End-to-end tests: streams from the test encoder, through the Ogg reader,
//! into the decoder.

use super::test_encoder::{Config, Encoded, encode};
use super::*;
use crate::ogg;

/// Decode every audio packet of an encoded stream via the Ogg layer,
/// checking that each page's granule position matches the samples produced.
fn decode_all(enc: &Encoded) -> (Decoder, Vec<f32>) {
    let packets = ogg::read_packets(&enc.ogg);
    assert_eq!(packets.len(), 3 + enc.audio.len());
    assert_eq!(packets[0].data, enc.headers[0]);
    let mut dec = Decoder::new(&packets[0].data, &packets[1].data, &packets[2].data).unwrap();
    let ch = dec.channels();
    let mut out = Vec::new();
    for (i, p) in packets[3..].iter().enumerate() {
        let samples = dec.decode(&p.data).unwrap();
        if i == 0 {
            assert!(samples.is_empty(), "the first audio packet yields nothing");
        }
        out.extend(samples);
        if let Some(g) = p.granule_position {
            assert_eq!(g as usize * ch, out.len(), "granule after packet {i}");
        }
    }
    (dec, out)
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
}

fn snr_db(signal: &[f32], decoded: &[f32]) -> f64 {
    let p: f64 = signal.iter().map(|&s| (s as f64).powi(2)).sum();
    let e: f64 = signal
        .iter()
        .zip(decoded)
        .map(|(&s, &d)| (s as f64 - d as f64).powi(2))
        .sum();
    10.0 * (p / e.max(1e-30)).log10()
}

/// Long and short blocks, with every transition (long-long, long-short,
/// short-short, short-long).
fn pattern() -> Vec<bool> {
    let (l, s) = (true, false);
    vec![l, l, s, s, l, l, s, l, s, s, s, l, l, l]
}

fn tone(freq: f64, amp: f64, t: usize) -> f32 {
    (amp * (2.0 * std::f64::consts::PI * freq * t as f64 / 8000.0).sin()) as f32
}

#[test]
fn headers_parse() {
    let enc = encode(
        &Config {
            channels: 2,
            residue_type: 2,
            vq_dims: 1,
            blocks: vec![true, true],
        },
        |_, _| 0.0,
    );
    let id = Identification::parse(&enc.headers[0]).unwrap();
    assert_eq!(id.channels, 2);
    assert_eq!(id.sample_rate, 8000);
    assert_eq!(id.bitrate_nominal, 64000);
    assert_eq!(id.blocksize, [128, 256]);
    let c = Comments::parse(&enc.headers[1]).unwrap();
    assert_eq!(c.vendor, "slop test encoder");
    assert_eq!(c.get("title").collect::<Vec<_>>(), vec!["Test tone"]);
    assert_eq!(c.get("ARTIST").collect::<Vec<_>>(), vec!["Slop"]);
    let dec = Decoder::new(&enc.headers[0], &enc.headers[1], &enc.headers[2]).unwrap();
    assert_eq!(dec.setup.codebooks.len(), 3);
    assert_eq!(dec.setup.modes.len(), 2);
    assert_eq!(dec.setup.mappings[0].coupling, vec![(0, 1)]);
    assert_eq!(dec.packet_blocksize(&enc.audio[0]), Some(256));
}

#[test]
fn header_errors() {
    let enc = encode(
        &Config {
            channels: 1,
            residue_type: 1,
            vq_dims: 1,
            blocks: vec![true],
        },
        |_, _| 0.0,
    );
    let [id, comment, setup] = &enc.headers;
    // Headers in the wrong slots.
    assert!(matches!(
        Decoder::new(comment, id, setup),
        Err(VorbisError::NotHeader(_))
    ));
    // Every truncation of every header is rejected without panicking.
    for cut in 0..id.len() {
        assert!(Identification::parse(&id[..cut]).is_err());
    }
    for cut in 0..comment.len() {
        assert!(Comments::parse(&comment[..cut]).is_err());
    }
    for cut in 0..setup.len() {
        assert!(Decoder::new(id, comment, &setup[..cut]).is_err(), "cut {cut}");
    }
    // Block size exponent out of range.
    let mut bad = id.clone();
    bad[28] = 0x55; // blocksize_0 = blocksize_1 = 2^5
    assert!(matches!(
        Identification::parse(&bad),
        Err(VorbisError::BadHeader(_))
    ));
    // Framing bit cleared.
    let mut bad = id.clone();
    bad[29] = 0;
    assert!(Identification::parse(&bad).is_err());
}

#[test]
fn decode_silence() {
    let enc = encode(
        &Config {
            channels: 1,
            residue_type: 1,
            vq_dims: 1,
            blocks: pattern(),
        },
        |_, _| 0.0,
    );
    assert_eq!(enc.unused_floors, pattern().len());
    let (_, out) = decode_all(&enc);
    assert_eq!(out.len(), enc.original.len());
    assert!(out.iter().all(|&s| s == 0.0));
}

#[test]
fn decode_mono_tone_residue1() {
    let enc = encode(
        &Config {
            channels: 1,
            residue_type: 1,
            vq_dims: 1,
            blocks: pattern(),
        },
        |_, t| tone(440.0, 0.4, t) + tone(1250.0, 0.1, t),
    );
    assert_eq!(enc.clamped, 0);
    let (dec, out) = decode_all(&enc);
    assert_eq!(dec.channels(), 1);
    assert_eq!(out.len(), enc.reference.len());
    let diff = max_diff(&out, &enc.reference);
    assert!(diff < 1e-4, "decoder vs reference: {diff}");
    let snr = snr_db(&enc.original, &out);
    assert!(snr > 24.0, "SNR {snr} dB");
}

#[test]
fn decode_mono_residue0_lookup2() {
    let enc = encode(
        &Config {
            channels: 1,
            residue_type: 0,
            vq_dims: 2,
            blocks: pattern(),
        },
        |_, t| tone(600.0, 0.4, t),
    );
    let (_, out) = decode_all(&enc);
    let diff = max_diff(&out, &enc.reference);
    assert!(diff < 1e-4, "decoder vs reference: {diff}");
    // Coarse quantisation (steps of 1/8), but still clearly the tone.
    let snr = snr_db(&enc.original, &out);
    assert!(snr > 12.0, "SNR {snr} dB");
}

#[test]
fn decode_stereo_coupled_residue2() {
    // The right channel is silent for the first blocks (its floor is coded
    // as unused), then a second tone starts.
    let enc = encode(
        &Config {
            channels: 2,
            residue_type: 2,
            vq_dims: 1,
            blocks: pattern(),
        },
        |c, t| match c {
            0 => tone(440.0, 0.3, t),
            _ if t < 700 => 0.0,
            _ => tone(990.0, 0.25, t),
        },
    );
    assert_eq!(enc.clamped, 0);
    assert!(enc.unused_floors >= 2, "right channel starts silent");
    let (dec, out) = decode_all(&enc);
    assert_eq!(dec.channels(), 2);
    let diff = max_diff(&out, &enc.reference);
    assert!(diff < 1e-4, "decoder vs reference: {diff}");
    let left: Vec<f32> = out.iter().step_by(2).copied().collect();
    let right: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
    let left_in: Vec<f32> = enc.original.iter().step_by(2).copied().collect();
    let right_in: Vec<f32> = enc.original.iter().skip(1).step_by(2).copied().collect();
    let (snr_l, snr_r) = (snr_db(&left_in, &left), snr_db(&right_in, &right));
    // The coarse test quantiser (and the abrupt onset on the right) limits
    // fidelity; exactness is checked against the reference above.
    assert!(snr_l > 24.0, "left SNR {snr_l} dB");
    assert!(snr_r > 20.0, "right SNR {snr_r} dB");
    // Silent start of the right channel decodes to exact zeros.
    assert!(right[..300].iter().all(|&s| s == 0.0));
}

#[test]
fn reset_restarts_overlap() {
    let enc = encode(
        &Config {
            channels: 1,
            residue_type: 1,
            vq_dims: 1,
            blocks: pattern(),
        },
        |_, t| tone(440.0, 0.4, t),
    );
    let [id, comment, setup] = &enc.headers;
    let mut dec = Decoder::new(id, comment, setup).unwrap();
    assert!(dec.decode(&enc.audio[0]).unwrap().is_empty());
    assert_eq!(dec.decode(&enc.audio[1]).unwrap().len(), 128);
    dec.reset();
    assert!(dec.decode(&enc.audio[2]).unwrap().is_empty());
    // Short (128) after short: 32 + 32 samples.
    assert_eq!(dec.decode(&enc.audio[3]).unwrap().len(), 64);
    // Long after short: 32 + 64.
    assert_eq!(dec.decode(&enc.audio[4]).unwrap().len(), 96);
}

#[test]
fn malformed_audio_packets_do_not_panic() {
    let enc = encode(
        &Config {
            channels: 2,
            residue_type: 2,
            vq_dims: 1,
            blocks: pattern(),
        },
        |c, t| tone(300.0 + 200.0 * c as f64, 0.3, t),
    );
    let [id, comment, setup] = &enc.headers;
    let mut dec = Decoder::new(id, comment, setup).unwrap();
    // Header packets and empty packets are not audio.
    assert!(dec.decode(id).is_err());
    assert!(dec.decode(&[]).is_err());
    let mut seed = 12345u32;
    for packet in &enc.audio {
        // Every truncation.
        for cut in 0..packet.len() {
            let _ = dec.decode(&packet[..cut]);
        }
        // Random bit flips.
        for _ in 0..20 {
            let mut p = packet.clone();
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let bit = (seed >> 8) as usize % (p.len() * 8);
            p[bit / 8] ^= 1 << (bit % 8);
            if let Ok(samples) = dec.decode(&p) {
                assert!(samples.iter().all(|s| s.is_finite()));
            }
        }
    }
    // Random setup header corruption is rejected or accepted, never a panic.
    for _ in 0..300 {
        let mut s = setup.clone();
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let bit = (seed >> 8) as usize % (s.len() * 8);
        s[bit / 8] ^= 1 << (bit % 8);
        if let Ok(mut d) = Decoder::new(id, comment, &s) {
            for packet in &enc.audio[..3] {
                let _ = d.decode(packet);
            }
        }
    }
}

#[test]
fn window_slopes_are_power_complementary() {
    for len in [32usize, 64, 4096] {
        let s = window_slope(len);
        for i in 0..len {
            let a = s[i] as f64;
            let b = s[len - 1 - i] as f64;
            assert!((a * a + b * b - 1.0).abs() < 1e-6);
        }
    }
}
