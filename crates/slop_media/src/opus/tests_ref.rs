//! Checks against streams encoded by libopus and decoded by ffmpeg.
//!
//! `testdata/` holds four one-second Ogg Opus fixtures made with
//! `ffmpeg -c:a libopus -application voip` from synthetic speech-like
//! signals (glottal pulse trains through formant resonators, noise
//! segments and pauses), and for each a short excerpt of ffmpeg's own
//! decoding (`*.ref`, raw 16-bit little-endian):
//!
//! | fixture | coding | excerpt |
//! |---|---|---|
//! | `silk_wb` | SILK WB mono, 20 ms, 16 kb/s | 1920 samples from 12000 |
//! | `silk_mb_10ms` | SILK MB mono, 10 ms, 10 kb/s | 1920 samples from 12000 |
//! | `silk_nb_stereo_60ms` | SILK NB stereo, 60 ms, 12 kb/s | 1920 samples from 12000 |
//! | `hybrid_fb` | hybrid FB mono, 20 ms, 32 kb/s, then CELT | 3840 samples from 9600 |
//!
//! `surround51` (0.5 s of 5.1, mapping family 1, all CELT) checks
//! multistream decoding and the channel mapping; see its test.
//!
//! Longer streams can be checked with `reference_streams_from_env`: set
//! `SLOP_OPUS_REF_DIR` to a directory of `NAME.opus` files with
//! `NAME.dec.wav` reference decodings (`ffmpeg -i NAME.opus NAME.dec.wav`).
//!
//! ffmpeg's native Opus decoder is a floating-point port of the
//! reference decoder that resamples SILK output with its own resampler.
//! Its SILK output is therefore not sample-exact with libopus (whose
//! resampler this decoder follows): it differs by a short linear filter
//! and a delay of a few samples (2 at 48 kHz for WB, 3-4 for MB/NB). So:
//!
//! * SILK output is compared at its own best alignment, both directly and
//!   after the best 33-tap linear filter from ours to the reference. The
//!   second number is high (40-50 dB) only if the decoded SILK signals
//!   agree up to that filter; a decoding error would not be linear.
//! * CELT output must match almost exactly (the CELT layer is shared).
//! * Hybrid output is split: below 6 kHz (SILK) and above 12 kHz (CELT),
//!   each at its own alignment.

use super::*;
use crate::ogg;

/// Decodes an Ogg Opus stream to interleaved f32 after pre-skip. Also
/// returns, for every packet, its mode and its sample range in the output.
pub(crate) fn decode_ogg_opus(bytes: &[u8]) -> (usize, Vec<f32>, Vec<(Mode, usize, usize)>) {
    let packets = ogg::read_packets(bytes);
    let head = OpusHead::parse(&packets[0].data).expect("OpusHead");
    let mut dec = StreamDecoder::new(&head).expect("decoder");
    let ch = head.channels as usize;
    let mut out = Vec::new();
    let mut ranges = Vec::new();
    for p in packets.iter().skip(2) {
        let before = out.len() / ch;
        out.extend(dec.decode(&p.data).expect("decode"));
        if let Some(&b) = p.data.first() {
            ranges.push((Toc::parse(b).mode, before, out.len() / ch));
        }
    }
    (ch, out, ranges)
}

/// Reads a 16-bit PCM WAV file: channel count and interleaved samples.
fn read_wav(bytes: &[u8]) -> (usize, Vec<i16>) {
    let mut pos = 12;
    let mut channels = 1;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = &bytes[pos + 8..(pos + 8 + len).min(bytes.len())];
        if id == b"fmt " {
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
        } else if id == b"data" {
            return (channels, body.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect());
        }
        pos += 8 + len + (len & 1);
    }
    (channels, Vec::new())
}

/// SNR in dB of `ours` against `reference` over the given ranges (in
/// samples per channel, reference positions), after shifting `ours` by
/// the lag within `max_lag` that matches best. `ours` starts `offset`
/// samples before `reference`. Returns (snr, lag).
fn aligned_snr(
    ours: &[f32],
    reference: &[f32],
    offset: usize,
    ch: usize,
    max_lag: isize,
    ranges: &[(usize, usize)],
) -> (f64, isize) {
    let mut best = (f64::NEG_INFINITY, 0isize);
    let n_ours = (ours.len() / ch) as isize;
    for lag in -max_lag..=max_lag {
        let (mut sig, mut err) = (0f64, 0f64);
        for &(s, e) in ranges {
            for i in s..e.min(reference.len() / ch) {
                let j = (i + offset) as isize + lag;
                if j < 0 || j >= n_ours {
                    continue;
                }
                for c in 0..ch {
                    let r = reference[i * ch + c] as f64;
                    let o = ours[j as usize * ch + c] as f64;
                    sig += r * r;
                    err += (r - o) * (r - o);
                }
            }
        }
        let snr = 10.0 * (sig / err.max(1e-12)).log10();
        if snr > best.0 {
            best = (snr, lag);
        }
    }
    best
}

/// SNR after the best (least squares) `TAPS`-tap linear filter from the
/// first channel of `ours` (shifted by `lag`) to that of `reference`.
fn linear_fit_snr(
    ours: &[f32],
    reference: &[f32],
    offset: usize,
    ch: usize,
    lag: isize,
    ranges: &[(usize, usize)],
) -> f64 {
    const TAPS: usize = 33;
    let half = (TAPS / 2) as isize;
    let x = |i: isize| -> f64 {
        let j = i + offset as isize + lag;
        if j < 0 || j as usize >= ours.len() / ch { 0.0 } else { ours[j as usize * ch] as f64 }
    };
    let mut a = vec![vec![0f64; TAPS + 1]; TAPS];
    let points: Vec<usize> =
        ranges.iter().flat_map(|&(s, e)| s..e.min(reference.len() / ch)).collect();
    for &i in &points {
        let y = reference[i * ch] as f64;
        for p in 0..TAPS {
            let xp = x(i as isize + p as isize - half);
            for q in 0..TAPS {
                a[p][q] += xp * x(i as isize + q as isize - half);
            }
            a[p][TAPS] += xp * y;
        }
    }
    // Gauss-Jordan elimination (the system is symmetric positive
    // definite for any non-silent signal).
    for p in 0..TAPS {
        let piv = a[p][p];
        if piv.abs() < 1e-18 {
            return f64::NEG_INFINITY;
        }
        for q in p..=TAPS {
            a[p][q] /= piv;
        }
        for r in 0..TAPS {
            if r != p {
                let f = a[r][p];
                for q in p..=TAPS {
                    a[r][q] -= f * a[p][q];
                }
            }
        }
    }
    let (mut sig, mut err) = (0f64, 0f64);
    for &i in &points {
        let y = reference[i * ch] as f64;
        let est: f64 = (0..TAPS).map(|p| a[p][TAPS] * x(i as isize + p as isize - half)).sum();
        sig += y * y;
        err += (y - est) * (y - est);
    }
    10.0 * (sig / err.max(1e-12)).log10()
}

/// Low-pass filters interleaved samples (Blackman-windowed sinc, 255
/// taps, cutoff `fc` Hz at 48 kHz).
fn lowpass(x: &[f32], ch: usize, fc: f64) -> Vec<f32> {
    const TAPS: isize = 255;
    let pi = std::f64::consts::PI;
    let h: Vec<f64> = (0..TAPS)
        .map(|k| {
            let t = (k - TAPS / 2) as f64;
            let w = 0.42 - 0.5 * (2.0 * pi * k as f64 / (TAPS - 1) as f64).cos()
                + 0.08 * (4.0 * pi * k as f64 / (TAPS - 1) as f64).cos();
            let wc = 2.0 * fc / 48000.0;
            let s = if t == 0.0 { wc } else { (pi * wc * t).sin() / (pi * t) };
            s * w
        })
        .collect();
    let n = x.len() / ch;
    let mut out = vec![0f32; x.len()];
    for c in 0..ch {
        for i in 0..n {
            let mut acc = 0.0;
            for (k, &hk) in h.iter().enumerate() {
                let j = i as isize + k as isize - TAPS / 2;
                if j >= 0 && (j as usize) < n {
                    acc += hk * x[j as usize * ch + c] as f64;
                }
            }
            out[i * ch + c] = acc as f32;
        }
    }
    out
}

fn highpass(x: &[f32], ch: usize, fc: f64) -> Vec<f32> {
    x.iter().zip(lowpass(x, ch, fc)).map(|(a, b)| a - b).collect()
}

/// Results of comparing one mode's output with the reference.
#[derive(Debug)]
struct ModeResult {
    what: &'static str,
    snr: f64,
    lag: isize,
    /// SNR after the best linear filter (SILK only).
    fitted: Option<f64>,
}

/// Compares `ours` (starting `offset` samples before `reference`) with
/// the reference over each mode's ranges, given in reference positions.
fn compare(
    ours: &[f32],
    reference: &[f32],
    offset: usize,
    ch: usize,
    ranges: &[(Mode, usize, usize)],
) -> Vec<ModeResult> {
    let of = |m: Mode| -> Vec<(usize, usize)> {
        ranges.iter().filter(|r| r.0 == m).map(|r| (r.1, r.2)).collect()
    };
    let mut out = Vec::new();
    let silk = of(Mode::Silk);
    if !silk.is_empty() {
        let (snr, lag) = aligned_snr(ours, reference, offset, ch, 8, &silk);
        let fitted = linear_fit_snr(ours, reference, offset, ch, lag, &silk);
        out.push(ModeResult { what: "SILK", snr, lag, fitted: Some(fitted) });
    }
    let celt = of(Mode::Celt);
    if !celt.is_empty() {
        let (snr, lag) = aligned_snr(ours, reference, offset, ch, 8, &celt);
        out.push(ModeResult { what: "CELT", snr, lag, fitted: None });
    }
    let hybrid = of(Mode::Hybrid);
    if !hybrid.is_empty() {
        let (snr, lag) =
            aligned_snr(&lowpass(ours, ch, 6000.0), &lowpass(reference, ch, 6000.0), offset, ch, 8, &hybrid);
        out.push(ModeResult { what: "hybrid below 6 kHz", snr, lag, fitted: None });
        // Only full-band streams have anything above 12 kHz.
        let hr = highpass(reference, ch, 12000.0);
        let energy: f64 = hr.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / hr.len().max(1) as f64;
        if energy > 1e-6 {
            let (snr, lag) = aligned_snr(&highpass(ours, ch, 12000.0), &hr, offset, ch, 8, &hybrid);
            out.push(ModeResult { what: "hybrid above 12 kHz", snr, lag, fitted: None });
        }
    }
    out
}

/// Packet modes and ranges, skipping the first two packets after a mode
/// switch (where the decoders' cross-fades and resampler start-up differ)
/// and the very first packet.
fn steady_ranges(packets: &[(Mode, usize, usize)]) -> Vec<(Mode, usize, usize)> {
    let mut r = Vec::new();
    for (k, &p) in packets.iter().enumerate() {
        let switched = (k > 0 && packets[k - 1].0 != p.0) || (k > 1 && packets[k - 2].0 != p.0);
        if k > 0 && !switched {
            r.push(p);
        }
    }
    r
}

/// FNV-1a hash of 16-bit samples.
fn fnv(samples: &[i16]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &s in samples {
        for b in s.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// Checks one fixture against its reference excerpt; returns the
/// decoded 16-bit output.
fn check_fixture(name: &str, opus: &[u8], reference: &[u8], start: usize, min: &[(&str, f64)]) -> Vec<i16> {
    let (ch, pcm, packets) = decode_ogg_opus(opus);
    // One second of audio (the encoder pads the last packet).
    assert!(pcm.len() / ch >= 48000, "{name}: {} samples", pcm.len() / ch);
    let ours16 = to_i16(&pcm);
    let ours: Vec<f32> = ours16.iter().map(|&v| v as f32 / 32768.0).collect();
    let reference: Vec<f32> =
        reference.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect();
    let n = reference.len() / ch;
    // Packet ranges inside the excerpt, in excerpt positions, leaving out
    // 150 samples at each end for the band-splitting filters.
    let ranges: Vec<(Mode, usize, usize)> = steady_ranges(&packets)
        .into_iter()
        .filter_map(|(m, s, e)| {
            let s = s.max(start + 150).checked_sub(start)?;
            let e = e.min(start + n - 150).checked_sub(start)?;
            (s < e).then_some((m, s, e))
        })
        .collect();
    let results = compare(&ours, &reference, start, ch, &ranges);
    for r in &results {
        println!("{name} {}: SNR {:.1} dB at lag {}, fitted {:?}", r.what, r.snr, r.lag, r.fitted);
    }
    println!("{name} hash {:#x}", fnv(&ours16));
    for &(what, min_snr) in min {
        let key = what.strip_suffix(" fitted").unwrap_or(what);
        let r = results.iter().find(|r| r.what == key).unwrap_or_else(|| panic!("{name}: no {what} output"));
        let got = if what == "SILK fitted" { r.fitted.unwrap() } else { r.snr };
        assert!(got >= min_snr, "{name} {what}: {got:.1} dB < {min_snr} dB");
    }
    ours16
}

#[test]
fn silk_wb_matches_reference() {
    let out = check_fixture(
        "silk_wb",
        include_bytes!("testdata/silk_wb.opus"),
        include_bytes!("testdata/silk_wb.ref"),
        12000,
        &[("SILK", 33.0), ("SILK fitted", 45.0)],
    );
    // SILK output is integer arithmetic throughout (only the final
    // division by 32768 is floating point, and exact), so it is the same
    // on every platform. The hash guards against regressions; it was
    // taken when the numbers above were checked against ffmpeg.
    assert_eq!(fnv(&out), 0x0924_0676_2916_6a9e);
}

#[test]
fn silk_mb_10ms_matches_reference() {
    let out = check_fixture(
        "silk_mb_10ms",
        include_bytes!("testdata/silk_mb_10ms.opus"),
        include_bytes!("testdata/silk_mb_10ms.ref"),
        12000,
        &[("SILK", 27.0), ("SILK fitted", 42.0)],
    );
    assert_eq!(fnv(&out), 0x48d9_1389_9ee3_6a28);
}

#[test]
fn silk_nb_stereo_60ms_matches_reference() {
    let out = check_fixture(
        "silk_nb_stereo_60ms",
        include_bytes!("testdata/silk_nb_stereo_60ms.opus"),
        include_bytes!("testdata/silk_nb_stereo_60ms.ref"),
        12000,
        &[("SILK", 28.0), ("SILK fitted", 42.0)],
    );
    assert_eq!(fnv(&out), 0xd4bd_6758_1de6_5cc9);
}

#[test]
fn hybrid_fb_matches_reference() {
    check_fixture(
        "hybrid_fb",
        include_bytes!("testdata/hybrid_fb.opus"),
        include_bytes!("testdata/hybrid_fb.ref"),
        9600,
        &[("hybrid below 6 kHz", 28.0), ("hybrid above 12 kHz", 55.0)],
    );
}

/// `surround51.opus`: 0.5 s of 5.1 made with
/// `ffmpeg -f s16le -ar 48000 -ch_layout 5.1 -i in.raw -c:a libopus -b:a 128k -application lowdelay`
/// from one sine per channel (FL 440, FR 660, FC 880 Hz with a noise
/// burst at 0.25 s, LFE 60 Hz, BL 1100 and BR 1320 Hz with a tremolo).
/// libopus codes it as mapping family 1 with 4 streams, 2 coupled
/// (FL/FR, RL/RR, then C and LFE). `lowdelay` keeps every stream CELT
/// (full band and super-wideband), where we match ffmpeg to the last bit
/// of 16-bit output; with `-application audio` libopus codes some streams
/// as SILK or hybrid, which differ from ffmpeg as explained above.
/// `surround51.ref` is ffmpeg's
/// decoding of samples 11520..12960 (s16le), which ffmpeg puts in WAVE
/// order (FL FR FC LFE BL BR); ours is in Vorbis order (FL C FR RL RR
/// LFE) and is reordered before the comparison.
#[test]
fn surround_51_matches_reference() {
    let (ch, pcm, packets) = decode_ogg_opus(include_bytes!("testdata/surround51.opus"));
    assert_eq!(ch, 6);
    assert_eq!(packets.len(), 26);
    let ogg_packets = ogg::read_packets(include_bytes!("testdata/surround51.opus"));
    let head = OpusHead::parse(&ogg_packets[0].data).unwrap();
    assert_eq!((head.mapping_family, head.stream_count, head.coupled_count), (1, 4, 2));
    assert_eq!(head.mapping, [0, 4, 1, 2, 3, 5]);
    let ms = MultistreamDecoder::new(&head).unwrap();
    for p in ogg_packets.iter().skip(2) {
        let (streams, samples) = ms.split_packet(&p.data).unwrap();
        assert_eq!(samples, 960);
        assert!(streams.iter().all(|(toc, _)| toc.mode == Mode::Celt));
    }
    // Encoder delay removed and the last packet trimmed by the end
    // granule (which we do not apply): at least 0.5 s.
    assert!(pcm.len() / ch >= 24000, "{} samples", pcm.len() / ch);
    let ours = to_i16(&pcm);
    let reference: Vec<i16> =
        include_bytes!("testdata/surround51.ref").chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
    const START: usize = 11520;
    // For each WAVE channel, the Vorbis channel it is.
    const VORBIS_OF_WAVE: [usize; 6] = [0, 2, 1, 5, 3, 4];
    let n = reference.len() / 6;
    for (w, &v) in VORBIS_OF_WAVE.iter().enumerate() {
        let (mut sig, mut err, mut max_diff) = (0f64, 0f64, 0i32);
        for i in 0..n {
            let r = reference[i * 6 + w] as i32;
            let o = ours[(START + i) * 6 + v] as i32;
            sig += (r * r) as f64;
            err += ((r - o) * (r - o)) as f64;
            max_diff = max_diff.max((r - o).abs());
        }
        let snr = 10.0 * (sig / err.max(1e-12)).log10();
        println!("surround51 channel {w}: SNR {snr:.1} dB, max difference {max_diff}");
        assert!(max_diff <= 1, "channel {w}: max difference {max_diff}, SNR {snr:.1} dB");
    }
}

#[test]
fn corrupted_fixtures_do_not_panic() {
    // Real packets with a few bytes changed reach deeper into the
    // decoder than random ones.
    let fixtures: [&[u8]; 4] = [
        include_bytes!("testdata/silk_wb.opus"),
        include_bytes!("testdata/silk_mb_10ms.opus"),
        include_bytes!("testdata/silk_nb_stereo_60ms.opus"),
        include_bytes!("testdata/hybrid_fb.opus"),
    ];
    let mut seed = 77u32;
    let mut rnd = move || {
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        seed >> 8
    };
    for (k, f) in fixtures.iter().enumerate() {
        let packets = ogg::read_packets(f);
        for round in 0..4 {
            let mut dec = Decoder::new(1 + (k + round) % 2).unwrap();
            for p in packets.iter().skip(2) {
                let mut data = p.data.clone();
                for _ in 0..1 + rnd() % 3 {
                    let at = 1 + rnd() as usize % (data.len() - 1).max(1);
                    if at < data.len() {
                        data[at] ^= 1 << (rnd() % 8);
                    }
                }
                if rnd() % 5 == 0 {
                    data.truncate(1 + rnd() as usize % data.len());
                }
                let pcm = dec.decode_float(&data).expect("still a valid packet layout");
                assert!(pcm.iter().all(|v| v.is_finite()));
            }
        }
    }
}

#[test]
fn reference_streams_from_env() {
    let Ok(dir) = std::env::var("SLOP_OPUS_REF_DIR") else {
        return;
    };
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let n = e.ok()?.file_name().into_string().ok()?;
            n.strip_suffix(".opus").map(|s| s.to_string())
        })
        .collect();
    names.sort();
    let mut failed = Vec::new();
    for name in names {
        let opus = std::fs::read(format!("{dir}/{name}.opus")).unwrap();
        let Ok(wav) = std::fs::read(format!("{dir}/{name}.dec.wav")) else {
            continue;
        };
        let (ch, ours, packets) = decode_ogg_opus(&opus);
        let (rch, reference) = read_wav(&wav);
        assert_eq!(ch, rch, "{name}: channel count");
        let reference: Vec<f32> = reference.iter().map(|&v| v as f32 / 32768.0).collect();
        let ours: Vec<f32> = to_i16(&ours).iter().map(|&v| v as f32 / 32768.0).collect();
        for r in compare(&ours, &reference, 0, ch, &steady_ranges(&packets)) {
            println!(
                "{name} {}: SNR {:.1} dB at lag {}{}",
                r.what,
                r.snr,
                r.lag,
                r.fitted.map(|f| format!(", {f:.1} dB after linear fit")).unwrap_or_default()
            );
            let bad = match r.fitted {
                Some(f) => f < 38.0,
                None => r.snr < 30.0,
            };
            if bad {
                failed.push(format!("{name} {}", r.what));
            }
        }
        // Mode switches: SNR around each, for information.
        for k in 1..packets.len() {
            if packets[k].0 != packets[k - 1].0 {
                let s = packets[k].1.saturating_sub(240);
                let (snr, lag) = aligned_snr(&ours, &reference, 0, ch, 8, &[(s, s + 1200)]);
                println!("{name} switch {:?} -> {:?} at {s}: {snr:.1} dB at lag {lag}", packets[k - 1].0, packets[k].0);
            }
        }
    }
    assert!(failed.is_empty(), "low SNR: {failed:?}");
}
