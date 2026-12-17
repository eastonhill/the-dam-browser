//! Audio time stretching for `playbackRate` != 1 with the pitch preserved.
//!
//! HTML says that when the playback rate is not 1 the user agent "may apply
//! pitch adjustments to the audio as necessary to render it faithfully"
//! (HTML 4.8.11.7, `preservesPitch`, which defaults to true). Resampling would
//! change the pitch together with the speed; this module changes only the
//! speed, with **WSOLA**, waveform-similarity overlap-add (W. Verhelst and
//! M. Roelands, "An overlap-add technique based on waveform similarity (WSOLA)
//! for high quality time-scale modification of speech", ICASSP 1993).
//!
//! # The algorithm
//!
//! The output is built from windows of `N` input frames laid down every
//! `H = N / 2` output frames and summed (overlap-add). A periodic Hann window
//! at 50 % overlap sums to exactly 1, so where neighbouring windows hold the
//! same waveform the output is that waveform unchanged.
//!
//! * Window `k` *nominally* starts at input frame `nominal_k`, which advances
//!   by `H * rate` per window: output advances `H`, input `H * rate`, so the
//!   duration changes by `1 / rate` while each window is played at its
//!   original speed (and so pitch).
//! * Taking the window exactly at `nominal_k` would cross-fade two unrelated
//!   phases of the waveform and sound rough. WSOLA instead looks within
//!   `nominal_k ± S` for the start whose first `H` frames look most like the
//!   *natural continuation* of the previous window (the `H` input frames that
//!   follow where the previous window's overlapping half came from), by
//!   normalised cross-correlation, so the cross-fade joins matching waveforms.
//!   When the natural continuation itself lies within the search range it is
//!   the perfect match and is taken without searching; at rate 1 that makes
//!   the stretcher an exact pass-through.
//! * The search runs on a mono downmix, first with a step of
//!   [`COARSE_STEP`] frames and then frame by frame around the best coarse
//!   match; the chosen window is then overlap-added on every channel, so the
//!   channels stay in step.
//!
//! Defaults: `N` = [`WINDOW_SECONDS`] (25 ms, 1200 frames at 48 kHz) and
//! `S` = [`SEARCH_SECONDS`] (10 ms). 25 ms is long enough to hold a few
//! periods of speech or music fundamentals (so splices land on a matching
//! period) and short enough that transients do not audibly repeat or vanish;
//! a ±10 ms search covers periods down to 50 Hz.
//!
//! # Use from `media.rs`
//!
//! `media.rs` (`Speed`, `RateMap`) does what follows, with one
//! simplification: every rate change re-anchors the sound like a seek to
//! the current position (output flushed to frame 0, stretcher reset), so a
//! stretcher only ever runs at one rate between resets, and at rate exactly
//! 1 it is bypassed. It uses [`TimeStretcher::finish_into`] at the end of
//! the stream, which keeps the time map for the output still queued.
//!
//! The stretcher sits between the decoder and the [`crate::audio::AudioSink`],
//! in the audio decode thread:
//!
//! ```text
//! decoder ──pcm (source rate, interleaved)──▶ TimeStretcher ──▶ AudioSink::push ──▶ device
//! ```
//!
//! * Create one per track with the track's rate and channel count, and call
//!   [`TimeStretcher::set_rate`] whenever `playbackRate` changes (the clamped
//!   value it returns is the rate actually used; outside 0.25..4 a browser may
//!   also just mute, as Chrome and Firefox do). The new rate applies from the
//!   next window, i.e. to everything not yet consumed ([`TimeStretcher::latency`]
//!   input frames, about 35 ms).
//! * Push every decoded packet through [`TimeStretcher::push`] (any chunk size;
//!   the output does not depend on how the input is chunked) and push what it
//!   returns to the sink. At the end of the stream call
//!   [`TimeStretcher::flush`] and push that too; on a seek call
//!   [`TimeStretcher::reset`] together with `AudioOutput::flush`.
//! * Rate 1 is an exact pass-through apart from the latency, so the stretcher
//!   can stay in the path all the time; bypassing it at rate 1 is also fine as
//!   long as it is [`reset`](TimeStretcher::reset) when it is put back.
//! * **Media clock.** The sink then counts *stretched* frames, so its
//!   position is no longer media time. Flush the output to frame 0 at a seek
//!   (instead of `time * rate`) so that its position counts stretcher output
//!   frames since the seek, and map that back with
//!   [`TimeStretcher::input_position_at`]:
//!   `media_time = seek_time + input_position_at(output_frames_heard) / rate_hz`.
//!   The map is piecewise linear (slope = the rate in force) and exact for the
//!   nominal window positions; the samples actually heard can be up to the
//!   search range plus half a window (about 22 ms) away from it, which is well
//!   under a video frame at the rates where it matters. The `MediaClock`'s own
//!   wall-clock rate should be set to the playback rate as it already is.

use std::collections::VecDeque;

/// The slowest supported rate (HTML lets user agents mute outside a
/// "useful range"; 0.25..4 is what Chrome and Firefox play audibly).
pub const MIN_RATE: f64 = 0.25;
/// The fastest supported rate.
pub const MAX_RATE: f64 = 4.0;
/// Overlap-add window length (`N`), in seconds.
pub const WINDOW_SECONDS: f64 = 0.025;
/// Half-width of the similarity search around the nominal position (`S`),
/// in seconds.
pub const SEARCH_SECONDS: f64 = 0.010;
/// Step of the coarse similarity search, in frames; the best coarse match
/// is then refined frame by frame within ± this step.
pub const COARSE_STEP: usize = 4;
/// How many rate changes [`TimeStretcher::input_position_at`] remembers.
const MAX_SEGMENTS: usize = 64;

/// A stretch of output played at one rate: output frame `out0` corresponds
/// to input frame `in0`, and each later output frame to `rate` input frames
/// more.
#[derive(Clone, Copy, Debug)]
struct Segment {
    out0: u64,
    in0: f64,
    rate: f64,
}

/// A streaming WSOLA time stretcher for interleaved `f32` audio (see the
/// module docs).
pub struct TimeStretcher {
    channels: usize,
    /// Window length `N` in frames (even).
    window: usize,
    /// Hop `H = N / 2` in frames.
    hop: usize,
    /// Search half-width `S` in frames.
    search: usize,
    /// Periodic Hann window of length `N`.
    hann: Vec<f32>,
    /// The rate the next window will use.
    rate: f64,

    /// Buffered input, interleaved; `input[0]` is frame `base`.
    input: Vec<f32>,
    base: u64,
    /// Input frames pushed since the last reset.
    pushed: u64,
    /// The samples of an incomplete trailing frame from the last push.
    partial: Vec<f32>,

    /// Nominal input position of the next window.
    nominal: f64,
    /// Natural continuation of the previous window (its start plus `H`), or
    /// `None` before the first window.
    natural: Option<u64>,
    /// Overlap-add accumulator, `N` frames; frame 0 is output frame `emitted`.
    acc: Vec<f32>,
    /// Output frames produced since the last reset.
    emitted: u64,
    /// Rate history for [`Self::input_position_at`]; never empty.
    segments: VecDeque<Segment>,

    // Scratch for the search.
    mono: Vec<f32>,
    template: Vec<f32>,
    energy: Vec<f64>,
}

impl TimeStretcher {
    /// A stretcher for audio at `rate_hz` frames per second with `channels`
    /// interleaved channels, at rate 1. Zero values are treated as 1.
    pub fn new(rate_hz: u32, channels: usize) -> TimeStretcher {
        let rate_hz = f64::from(rate_hz.max(1));
        let window = (((rate_hz * WINDOW_SECONDS).round() as usize) & !1).max(2);
        let hop = window / 2;
        let search = (rate_hz * SEARCH_SECONDS).round() as usize;
        let hann = (0..window)
            .map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / window as f64).cos()) as f32)
            .collect();
        let channels = channels.max(1);
        let mut s = TimeStretcher {
            channels,
            window,
            hop,
            search,
            hann,
            rate: 1.0,
            input: Vec::new(),
            base: 0,
            pushed: 0,
            partial: Vec::new(),
            nominal: 0.0,
            natural: None,
            acc: vec![0.0; window * channels],
            emitted: 0,
            segments: VecDeque::new(),
            mono: Vec::new(),
            template: Vec::new(),
            energy: Vec::new(),
        };
        s.reset();
        s
    }

    /// Number of interleaved channels.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The rate in use (input frames per output frame).
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Set the playback rate, clamped to [`MIN_RATE`]..=[`MAX_RATE`]; a
    /// non-finite rate is ignored. Returns the rate in use. It applies from
    /// the next window, i.e. to all input not yet consumed.
    pub fn set_rate(&mut self, rate: f64) -> f64 {
        if rate.is_finite() {
            self.rate = rate.clamp(MIN_RATE, MAX_RATE);
        }
        self.rate
    }

    /// Forget all buffered audio and timing (for a seek); the rate is kept.
    /// Input and output frame counts start again from 0.
    pub fn reset(&mut self) {
        self.input.clear();
        self.partial.clear();
        self.base = 0;
        self.pushed = 0;
        self.nominal = 0.0;
        self.natural = None;
        self.acc.iter_mut().for_each(|v| *v = 0.0);
        self.emitted = 0;
        self.segments.clear();
        self.segments.push_back(Segment { out0: 0, in0: 0.0, rate: self.rate });
    }

    /// Push interleaved samples; returns the output that became ready (a
    /// whole number of frames, interleaved, possibly empty). Non-finite
    /// samples are treated as silence; a trailing incomplete frame is kept
    /// for the next push.
    #[cfg_attr(not(test), allow(dead_code))] // Used by the tests; media.rs uses the `_into` forms.
    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        self.push_into(samples, &mut out);
        out
    }

    /// [`Self::push`], appending the output to `out`.
    pub fn push_into(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        let clean = |v: &f32| if v.is_finite() { *v } else { 0.0 };
        let mut rest = samples;
        if !self.partial.is_empty() {
            let need = (ch - self.partial.len()).min(rest.len());
            self.partial.extend(rest[..need].iter().map(clean));
            rest = &rest[need..];
            if self.partial.len() == ch {
                self.input.append(&mut self.partial);
                self.pushed += 1;
            }
        }
        let whole = rest.len() / ch * ch;
        self.input.extend(rest[..whole].iter().map(clean));
        self.partial.extend(rest[whole..].iter().map(clean));
        self.pushed += (whole / ch) as u64;
        while self.ready() {
            self.process_window(out);
        }
    }

    /// End of stream: return the rest of the output, so that the total
    /// output corresponds to all input pushed (`pushed / rate` frames at a
    /// constant rate), then [`reset`](Self::reset). An incomplete trailing
    /// frame is dropped.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flush(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        self.flush_into(&mut out);
        out
    }

    /// [`Self::flush`], appending the output to `out`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flush_into(&mut self, out: &mut Vec<f32>) {
        self.finish_into(out);
        self.reset();
    }

    /// End of stream like [`Self::flush_into`], but without the reset: the
    /// time map ([`Self::input_position_at`]) stays valid for the output
    /// still being played. Push nothing more until the next
    /// [`reset`](Self::reset).
    pub fn finish_into(&mut self, out: &mut Vec<f32>) {
        let target = self.output_frame_for_input(self.pushed as f64);
        let start = out.len();
        let first = self.emitted;
        while self.emitted < target {
            // Past the end the input reads as silence.
            self.process_window(out);
        }
        let keep = target.saturating_sub(first) as usize * self.channels;
        out.truncate(start + keep);
        self.emitted = self.emitted.min(target.max(first));
    }

    /// Input frames pushed but not yet represented in the output (by the
    /// nominal time map): the delay the stretcher adds, in input frames.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn latency(&self) -> f64 {
        (self.pushed as f64 - self.input_position_at(self.emitted)).max(0.0)
    }

    /// Output frames produced since the last reset.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn output_frames(&self) -> u64 {
        self.emitted
    }

    /// Input frames pushed since the last reset.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn input_frames(&self) -> u64 {
        self.pushed
    }

    /// The input frame position (fractional) that output frame `out` (counted
    /// from the last reset) plays, by the nominal time map: piecewise linear
    /// with the slope of the rate in force. For the media clock, see the
    /// module docs. Positions earlier than the last 64 rate changes are
    /// extrapolated from the oldest one remembered.
    pub fn input_position_at(&self, out: u64) -> f64 {
        let seg = self.segments.iter().rev().find(|s| s.out0 <= out).or(self.segments.front());
        match seg {
            Some(s) => (s.in0 + (out as f64 - s.out0 as f64) * s.rate).max(0.0),
            None => out as f64,
        }
    }

    /// The first output frame whose nominal input position reaches `input`.
    fn output_frame_for_input(&self, input: f64) -> u64 {
        let seg = self.segments.iter().rev().find(|s| s.in0 <= input).or(self.segments.front());
        match seg {
            Some(s) => s.out0 + ((input - s.in0).max(0.0) / s.rate).round() as u64,
            None => input.round() as u64,
        }
    }

    /// Input frames currently buffered (complete frames only).
    fn buffered_end(&self) -> u64 {
        self.base + (self.input.len() / self.channels) as u64
    }

    /// The candidate window starts for the next window, inclusive, and
    /// whether the natural continuation lies among them (then no search is
    /// needed).
    fn candidates(&self) -> (u64, u64, Option<u64>) {
        let c = self.nominal.round().max(0.0) as u64;
        let lo = c.saturating_sub(self.search as u64);
        let hi = c + self.search as u64;
        match self.natural {
            None => (c, c, Some(c)),
            Some(n) if (lo..=hi).contains(&n) => (n, n, Some(n)),
            Some(_) => (lo, hi, None),
        }
    }

    /// Whether enough input is buffered for the next window: every frame it
    /// may read, and input up to the nominal position after it (so that the
    /// output never runs ahead of the input in the time map).
    fn ready(&self) -> bool {
        let (_, hi, _) = self.candidates();
        let mut need = hi + self.window as u64;
        if let Some(n) = self.natural {
            need = need.max(n + self.window as u64);
        }
        let next_nominal = (self.nominal + self.hop as f64 * self.rate).ceil() as u64;
        self.buffered_end() >= need.max(next_nominal)
    }

    /// Sample `ch` of input frame `frame`, or silence outside the buffer.
    fn sample(&self, frame: u64, ch: usize) -> f32 {
        if frame < self.base {
            return 0.0;
        }
        let i = (frame - self.base) as usize * self.channels + ch;
        self.input.get(i).copied().unwrap_or(0.0)
    }

    /// Mono downmix of input frame `frame`.
    fn mono_at(&self, frame: u64) -> f32 {
        let sum: f32 = (0..self.channels).map(|c| self.sample(frame, c)).sum();
        sum / self.channels as f32
    }

    /// Choose the start of the next window in `lo..=hi` whose first `H`
    /// frames best match the natural continuation `natural` (normalised
    /// cross-correlation on the mono downmix); ties and silence go to the
    /// candidate nearest the nominal position.
    fn search_best(&mut self, lo: u64, hi: u64, natural: u64) -> u64 {
        let h = self.hop;
        let span = (hi - lo) as usize + 1;
        let mut template = std::mem::take(&mut self.template);
        let mut mono = std::mem::take(&mut self.mono);
        let mut energy = std::mem::take(&mut self.energy);
        template.clear();
        template.extend((0..h as u64).map(|i| self.mono_at(natural + i)));
        mono.clear();
        mono.extend((0..(span + h) as u64).map(|i| self.mono_at(lo + i)));
        // energy[i] = sum of squares of mono[..i].
        energy.clear();
        energy.push(0.0);
        let mut e = 0.0f64;
        for v in &mono {
            e += f64::from(*v) * f64::from(*v);
            energy.push(e);
        }
        let template_energy: f64 = template.iter().map(|v| f64::from(*v) * f64::from(*v)).sum();
        let c = self.nominal.round().max(0.0) as u64;
        let center = (c.clamp(lo, hi) - lo) as usize;
        let best = if template_energy < 1e-12 {
            center
        } else {
            let score = |off: usize| -> f64 {
                let dot: f32 = template.iter().zip(&mono[off..off + h]).map(|(a, b)| a * b).sum();
                let en = (energy[off + h] - energy[off]).max(0.0);
                f64::from(dot) / (en + 1e-9).sqrt()
            };
            let better = |s: f64, off: usize, best: (f64, usize)| {
                s > best.0 || (s == best.0 && off.abs_diff(center) < best.1.abs_diff(center))
            };
            let mut best = (score(center), center);
            for off in (0..span).step_by(COARSE_STEP) {
                let s = score(off);
                if better(s, off, best) {
                    best = (s, off);
                }
            }
            let coarse = best.1;
            for off in coarse.saturating_sub(COARSE_STEP - 1)..=(coarse + COARSE_STEP - 1).min(span - 1) {
                let s = score(off);
                if better(s, off, best) {
                    best = (s, off);
                }
            }
            best.1
        };
        self.template = template;
        self.mono = mono;
        self.energy = energy;
        lo + best as u64
    }

    /// Lay down the next window, append the `H` output frames it completes,
    /// and drop input no later window can read.
    fn process_window(&mut self, out: &mut Vec<f32>) {
        let last = self.segments.back().copied();
        if last.map_or(true, |s| s.rate != self.rate) {
            if last.is_some_and(|s| s.out0 == self.emitted) {
                self.segments.pop_back();
            }
            self.segments.push_back(Segment { out0: self.emitted, in0: self.nominal, rate: self.rate });
            while self.segments.len() > MAX_SEGMENTS {
                self.segments.pop_front();
            }
        }
        let (lo, hi, natural_pick) = self.candidates();
        let start = match (natural_pick, self.natural) {
            (Some(p), _) => p,
            (None, Some(n)) => self.search_best(lo, hi, n),
            (None, None) => lo,
        };
        let first = self.natural.is_none();
        let ch = self.channels;
        for i in 0..self.window {
            // The very first window has nothing to fade in from.
            let w = if first && i < self.hop { 1.0 } else { self.hann[i] };
            for c in 0..ch {
                self.acc[i * ch + c] += w * self.sample(start + i as u64, c);
            }
        }
        let done = self.hop * ch;
        out.extend_from_slice(&self.acc[..done]);
        self.acc.copy_within(done.., 0);
        let len = self.acc.len();
        self.acc[len - done..].iter_mut().for_each(|v| *v = 0.0);
        self.emitted += self.hop as u64;
        self.natural = Some(start + self.hop as u64);
        self.nominal += self.hop as f64 * self.rate;

        // Later windows read from the natural continuation or from the
        // search range around the nominal position, whichever is earlier.
        let keep = (self.nominal.floor().max(0.0) as u64)
            .saturating_sub(self.search as u64)
            .min(start + self.hop as u64);
        if keep > self.base {
            let drop = ((keep - self.base) as usize * ch).min(self.input.len());
            self.input.drain(..drop);
            self.base += (drop / ch) as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const FS: u32 = 48_000;

    fn sine(freq: f64, amp: f64, frames: usize) -> Vec<f32> {
        (0..frames).map(|n| (amp * (2.0 * PI * freq * n as f64 / f64::from(FS)).sin()) as f32).collect()
    }

    fn stretch_all(input: &[f32], channels: usize, rate: f64) -> Vec<f32> {
        let mut ts = TimeStretcher::new(FS, channels);
        ts.set_rate(rate);
        let mut out = ts.push(input);
        out.extend(ts.flush());
        out
    }

    /// Frequency by counting upward zero crossings of channel `c` over
    /// `range` (output frames).
    fn frequency(x: &[f32], channels: usize, c: usize, range: std::ops::Range<usize>) -> f64 {
        let s = |i: usize| x[i * channels + c];
        let (mut first, mut last, mut count) = (None, 0.0, 0usize);
        for i in range.start + 1..range.end {
            let (a, b) = (s(i - 1), s(i));
            if a < 0.0 && b >= 0.0 {
                let t = (i - 1) as f64 + f64::from(-a / (b - a));
                if first.is_none() {
                    first = Some(t);
                } else {
                    count += 1;
                }
                last = t;
            }
        }
        f64::from(FS) * count as f64 / (last - first.unwrap_or(0.0))
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
    }

    /// Deterministic pseudo-random noise in -1..1.
    fn noise(n: usize, seed: &mut u64) -> Vec<f32> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((*seed >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
            })
            .collect()
    }

    #[test]
    fn sine_keeps_frequency_and_scales_duration() {
        let frames = FS as usize * 2;
        let input = sine(440.0, 0.5, frames);
        for rate in [0.5, 0.75, 1.5, 2.0, 3.0] {
            let out = stretch_all(&input, 1, rate);
            let expect = frames as f64 / rate;
            assert!((out.len() as f64 - expect).abs() <= 1.0, "rate {rate}: {} frames, want {expect}", out.len());
            let margin = 2400;
            let f = frequency(&out, 1, 0, margin..out.len() - margin);
            assert!((f - 440.0).abs() < 440.0 * 0.005, "rate {rate}: {f} Hz");
            let level = rms(&out[margin..out.len() - margin]);
            assert!((level - 0.5 / 2f64.sqrt()).abs() < 0.02, "rate {rate}: rms {level}");
        }
    }

    #[test]
    fn stereo_channels_keep_their_own_frequencies() {
        let frames = FS as usize;
        let (l, r) = (sine(300.0, 0.4, frames), sine(1000.0, 0.4, frames));
        let input: Vec<f32> = l.iter().zip(&r).flat_map(|(a, b)| [*a, *b]).collect();
        let out = stretch_all(&input, 2, 1.5);
        let n = out.len() / 2;
        assert!((n as f64 - frames as f64 / 1.5).abs() <= 1.0);
        let fl = frequency(&out, 2, 0, 2400..n - 2400);
        let fr = frequency(&out, 2, 1, 2400..n - 2400);
        assert!((fl - 300.0).abs() < 300.0 * 0.01, "left {fl}");
        assert!((fr - 1000.0).abs() < 1000.0 * 0.01, "right {fr}");
    }

    #[test]
    fn rate_one_is_pass_through() {
        let mut seed = 7;
        let input: Vec<f32> = noise(30_000, &mut seed);
        let out = stretch_all(&input, 2, 1.0);
        assert_eq!(out.len(), input.len());
        let worst = out.iter().zip(&input).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(worst < 1e-5, "max error {worst}");
    }

    #[test]
    fn chunked_input_equals_one_shot() {
        let mut seed = 42;
        let frames = 40_000;
        let tone = sine(220.0, 0.3, frames * 2);
        let n = noise(frames * 2, &mut seed);
        let input: Vec<f32> = tone.iter().zip(&n).map(|(a, b)| a + 0.1 * b).collect();
        for rate in [0.6, 1.0, 1.37, 2.5] {
            let whole = stretch_all(&input, 2, rate);
            let mut ts = TimeStretcher::new(FS, 2);
            ts.set_rate(rate);
            let mut chunked = Vec::new();
            let mut at = 0;
            while at < input.len() {
                // Odd sizes too, so frames are split across pushes.
                let size = (noise(1, &mut seed)[0].abs() * 3000.0) as usize % 3001;
                let end = (at + size).min(input.len());
                ts.push_into(&input[at..end], &mut chunked);
                at = end;
            }
            ts.flush_into(&mut chunked);
            assert_eq!(whole.len(), chunked.len(), "rate {rate}");
            assert!(whole == chunked, "rate {rate}: chunked output differs");
        }
    }

    #[test]
    fn no_clicks_on_a_sine() {
        let input = sine(440.0, 0.5, FS as usize);
        // The largest step of the sine itself.
        let natural = 0.5 * 2.0 * PI * 440.0 / f64::from(FS);
        for rate in [0.25, 0.5, 0.8, 1.5, 2.0, 4.0] {
            let out = stretch_all(&input, 1, rate);
            let worst = out.windows(2).map(|w| f64::from((w[1] - w[0]).abs())).fold(0.0, f64::max);
            assert!(worst < natural * 1.25, "rate {rate}: step {worst} vs {natural}");
        }
    }

    #[test]
    fn rate_change_mid_stream_keeps_the_time_map() {
        let input = sine(500.0, 0.5, FS as usize);
        let mut ts = TimeStretcher::new(FS, 1);
        let mut out = ts.push(&input);
        assert!(ts.latency() < 0.05 * f64::from(FS), "latency {}", ts.latency());
        let before = ts.output_frames();
        assert_eq!(ts.set_rate(2.0), 2.0);
        ts.push_into(&input, &mut out);
        // The time map is continuous and has the new slope.
        let p = ts.input_position_at(ts.output_frames());
        assert!(p > ts.input_position_at(before));
        let tail = ts.input_position_at(ts.output_frames() + 100) - p;
        assert!((tail - 200.0).abs() < 1e-9);
        let pushed = ts.input_frames() as f64;
        ts.flush_into(&mut out);
        // 1 s at rate 1 then 1 s at rate 2, except the part of the first
        // second still buffered when the rate changed, which also plays at 2.
        let n = out.len() as f64;
        assert!(n <= 72_000.0 + 1.0 && n >= 72_000.0 - 2400.0, "{n} frames");
        let f = frequency(&out, 1, 0, 2400..out.len() - 2400);
        assert!((f - 500.0).abs() < 2.5, "{f} Hz");
        assert_eq!(ts.input_frames(), 0, "flush resets");
        assert!(pushed == 96_000.0);
    }

    #[test]
    fn rates_are_clamped_and_bad_input_is_harmless() {
        let mut ts = TimeStretcher::new(FS, 2);
        assert_eq!(ts.set_rate(10.0), MAX_RATE);
        assert_eq!(ts.set_rate(0.0), MIN_RATE);
        assert_eq!(ts.set_rate(f64::NAN), MIN_RATE);
        assert_eq!(ts.set_rate(-1.0), MIN_RATE);
        ts.set_rate(1.3);
        let mut out = ts.push(&[f32::NAN, f32::INFINITY, 0.5]);
        out.extend(ts.push(&[f32::NEG_INFINITY; 4001]));
        out.extend(ts.flush());
        assert!(out.iter().all(|v| v.is_finite()));
        assert_eq!(out.len() % 2, 0);
        // Nothing in, nothing out; odd configurations do not panic.
        assert!(TimeStretcher::new(FS, 1).flush().is_empty());
        let mut tiny = TimeStretcher::new(0, 0);
        tiny.set_rate(4.0);
        let o = tiny.push(&[0.1; 64]);
        assert!(o.len() + tiny.flush().len() <= 64);
    }

    #[test]
    fn reset_starts_a_new_stream() {
        let input = sine(440.0, 0.5, 20_000);
        let mut ts = TimeStretcher::new(FS, 1);
        ts.set_rate(1.5);
        ts.push(&input);
        ts.reset();
        assert_eq!(ts.output_frames(), 0);
        assert_eq!(ts.rate(), 1.5);
        let mut a = ts.push(&input);
        a.extend(ts.flush());
        assert_eq!(a, stretch_all(&input, 1, 1.5));
    }
}
