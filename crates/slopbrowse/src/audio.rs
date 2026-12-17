//! Audio output: the sink that `<video>` and `<audio>` will play through, and
//! the clock they will sync to (piece 7 of docs/video-plan.md).
//!
//! ```text
//!  decoder thread ──push(f32 interleaved)──▶ queue ─▶ resampler ─▶ channel map ─▶ gain ─▶ device
//!                                                         │
//!                              timeline: device frame ↔ source frame ◀── device clock (as heard)
//! ```
//!
//! * [`AudioOutput::open`] opens the default output device; [`AudioOutput::open_null`]
//!   makes a device-less output that consumes samples at real time (or, for tests,
//!   only when [`AudioOutput::pump`] is called).
//! * The decoder pushes interleaved `f32` samples at the *source* rate and channel
//!   count through an [`AudioSink`] (cheap to clone, `Send`), from any thread.
//! * The render side converts them to the device rate with a windowed-sinc
//!   resampler ([`Resampler`]), maps channels, applies volume/mute with a short
//!   ramp (no clicks), and writes the device buffer. When the queue runs dry it
//!   writes silence (an underrun) and the clock does not move.
//! * [`AudioOutput::position_frames`] / [`AudioOutput::position_seconds`] give the
//!   playback position *as heard*: the device reports how far its output has got
//!   (WASAPI `IAudioClock::GetPosition`, which already accounts for the samples
//!   still sitting in the device buffer and the stream latency), and a timeline
//!   of what was written maps that device frame back to a source frame. Silence
//!   written during underruns maps to a stopped clock. This is the media clock.
//!
//! # Platforms
//!
//! Windows talks to WASAPI (shared mode, event driven) through the small COM
//! layer in `mod wasapi` below instead of the `cpal` crate: cpal on Windows
//! pulls in the large `windows` crate family and its own threading model, while
//! the eleven COM methods we need fit in about 250 lines of documented FFI and
//! keep the dependency footprint at zero. Linux plays through PulseAudio's
//! simple API (`mod pulse`, also served by PipeWire), loaded at run time.
//! Other platforms have no device backend yet: [`AudioOutput::open`] returns [`AudioError::Unsupported`] and
//! callers use [`AudioOutput::open_or_null`], so the workspace still builds and
//! media still plays (silently, on a real-time clock).
//!
//! # Manual check
//!
//! `slopbrowse --play-tone <hz> <seconds>` plays a sine through the real
//! device at a 44.1 kHz source rate (so the resampler is exercised on the
//! usual 48 kHz device), prints the device format and the position as heard
//! while it plays, and the underrun count at the end. It is not run by the
//! automated tests.
//!
//! The media element (`crate::media`) plays its audio tracks through this
//! output and uses [`AudioOutput::position_seconds`] as its clock. A few
//! accessors are only used by the tests, `--play-tone` or other platforms;
//! they carry their own `allow(dead_code)`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Process-wide broker used by sandboxed renderer processes to play rendered
/// PCM audio through the privileged browser process's native audio device
/// (PulseAudio/PipeWire/WASAPI) without exposing sound sockets or libraries
/// inside the renderer sandbox.
pub trait AudioBroker: Send + Sync {
    /// Open a native audio output stream in the broker. Returns
    /// `(stream_id, device_rate, device_channels)`.
    fn open(&self, preferred_rate: u32, channels: u16) -> Result<(u64, u32, u16), String>;
    /// Push interleaved `f32` device-format samples (empty slice polls status)
    /// and return `(queued_frames, heard_frames)`.
    fn write(&self, stream_id: u64, samples: &[f32]) -> Result<(u64, u64), String>;
    /// Start or pause playback on the brokered stream.
    fn set_playing(&self, stream_id: u64, playing: bool);
    /// Drop queued/device-buffered samples (seeking).
    fn flush(&self, stream_id: u64);
    /// Close and release the brokered stream.
    fn close(&self, stream_id: u64);
}

static AUDIO_BROKER: OnceLock<Arc<dyn AudioBroker>> = OnceLock::new();

/// Install the process-wide audio broker (called once by `--renderer-process`
/// before loading web content).
pub fn set_broker(broker: Arc<dyn AudioBroker>) {
    let _ = AUDIO_BROKER.set(broker);
}

/// Largest channel count accepted from a decoder (Opus/Vorbis allow 255, but
/// nothing we decode maps more than 8 to speakers).
pub const MAX_CHANNELS: u16 = 8;
/// Sample rates outside this range are refused as nonsense.
const MIN_RATE: u32 = 1000;
const MAX_RATE: u32 = 768_000;
/// Time for a full-scale volume change, to avoid clicks.
const GAIN_RAMP_SECONDS: f64 = 0.005;

/// Why an output could not be opened.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioError {
    /// Rate or channel count out of range.
    InvalidFormat(String),
    /// No audio backend on this platform.
    #[cfg_attr(windows, allow(dead_code))]
    Unsupported,
    /// The platform API failed: what we were doing and its error code.
    Device { context: &'static str, code: i32 },
    /// The device's native format is one we cannot write.
    UnsupportedDeviceFormat(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::InvalidFormat(s) => write!(f, "invalid audio format: {s}"),
            AudioError::Unsupported => write!(f, "no audio backend on this platform"),
            AudioError::Device { context, code } => write!(f, "audio device error in {context}: 0x{:08X}", *code as u32),
            AudioError::UnsupportedDeviceFormat(s) => write!(f, "unsupported device format: {s}"),
        }
    }
}

impl std::error::Error for AudioError {}

fn check_format(rate: u32, channels: u16) -> Result<(), AudioError> {
    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err(AudioError::InvalidFormat(format!("sample rate {rate}")));
    }
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(AudioError::InvalidFormat(format!("{channels} channels")));
    }
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic on another thread must not take audio down with it.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Resampler
// ---------------------------------------------------------------------------

/// Streaming sample-rate converter: band-limited (windowed-sinc) interpolation.
///
/// The choice: a polyphase windowed-sinc filter, the textbook method for
/// arbitrary-ratio conversion (J. O. Smith, "Digital Audio Resampling Home
/// Page", ccrma.stanford.edu/~jos/resample; the same scheme as libsamplerate's
/// sinc converters and libsoxr's). Linear interpolation alone images and
/// aliases audibly (about -30 dB), and a linear+lowpass chain needs a filter
/// as long as this one anyway, so the sinc filter is both simpler and better.
///
/// * The kernel is `h(t) = k·r · sinc(k·r·t) · w(t / W)`, `t` in input samples,
///   where `r = min(1, out/in)` moves the cutoff below the output Nyquist when
///   downsampling, `k = 0.91` leaves room for the transition band, and `w` is
///   a Kaiser window (β = 8.5, about 85 dB stopband) of half-width `W` =
///   32 zero crossings (scaled by `1/r` when downsampling, capped at 128).
///   With 64 taps at 48 kHz the passband is flat to about 19.5 kHz.
/// * The kernel is tabulated at 256 phases per input sample; between phases the
///   coefficients are interpolated linearly (error around -100 dB). Each phase
///   is normalized to unit DC gain.
/// * The input position advances by exact integer arithmetic (`frac` counts in
///   units of `1/out_rate`), so long streams do not drift.
/// * Equal rates are a pass-through: samples are copied bit-exactly.
///
/// The filter is centred, so output frame `n` is the input signal sampled at
/// input time [`Resampler::time`] with no added delay; the price is that the
/// last `W` input frames are only output once more input (or the end-of-stream
/// padding from [`Resampler::flush_tail`]) arrives.
#[allow(dead_code)] // `in_rate`/`out_rate` are read by tests only.
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    /// `in_rate / out_rate` reduced by their gcd.
    step_num: u64,
    step_den: u64,
    channels: usize,
    taps: usize,
    phases: usize,
    /// `(phases + 1) × taps` coefficients; row `p` is the kernel at fractional
    /// position `p / phases`.
    table: Vec<f32>,
    /// Input frames kept before the current one (filter history).
    pre: usize,
    /// Input frames needed after the current one (filter lookahead).
    ahead: usize,
    /// Interleaved input frames, starting with `pre` frames of history.
    buf: Vec<f32>,
    /// Index in `buf` (frames) of the input frame at or before the next output.
    pos: usize,
    /// Fractional position past `pos`, in units of `1 / step_den`.
    frac: u64,
    /// Frames dropped from the front of `buf` so far.
    dropped: u64,
}

const SINC_ZERO_CROSSINGS: usize = 32;
const SINC_PHASES: usize = 256;
const KAISER_BETA: f64 = 8.5;
const CUTOFF_FRACTION: f64 = 0.91;

/// Modified Bessel function of the first kind, order 0 (power series).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

impl Resampler {
    /// A converter from `in_rate` to `out_rate` for `channels` interleaved
    /// channels. Rates and channels are clamped to at least 1.
    pub fn new(in_rate: u32, out_rate: u32, channels: usize) -> Resampler {
        let in_rate = in_rate.max(1);
        let out_rate = out_rate.max(1);
        let channels = channels.max(1);
        let g = gcd(in_rate as u64, out_rate as u64);
        let mut r = Resampler {
            in_rate,
            out_rate,
            step_num: in_rate as u64 / g,
            step_den: out_rate as u64 / g,
            channels,
            taps: 0,
            phases: 0,
            table: Vec::new(),
            pre: 0,
            ahead: 0,
            buf: Vec::new(),
            pos: 0,
            frac: 0,
            dropped: 0,
        };
        if in_rate != out_rate {
            let ratio = (out_rate as f64 / in_rate as f64).min(1.0);
            let half = ((SINC_ZERO_CROSSINGS as f64 / ratio).ceil() as usize).clamp(SINC_ZERO_CROSSINGS, 128);
            r.taps = 2 * half;
            r.phases = SINC_PHASES;
            r.pre = half - 1;
            r.ahead = half;
            let cutoff = CUTOFF_FRACTION * ratio;
            let norm = bessel_i0(KAISER_BETA);
            r.table = Vec::with_capacity((r.phases + 1) * r.taps);
            for p in 0..=r.phases {
                let f = p as f64 / r.phases as f64;
                let start = r.table.len();
                for j in 0..r.taps {
                    // Tap j reads input frame pos - pre + j; its distance from the
                    // output instant (pos + f) is t = f + pre - j.
                    let t = f + r.pre as f64 - j as f64;
                    let x = cutoff * t;
                    let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                    let u = t / half as f64;
                    let w = if u.abs() >= 1.0 { 0.0 } else { bessel_i0(KAISER_BETA * (1.0 - u * u).sqrt()) / norm };
                    r.table.push((cutoff * sinc * w) as f32);
                }
                let sum: f32 = r.table[start..].iter().sum();
                if sum.abs() > 1e-6 {
                    for c in &mut r.table[start..] {
                        *c /= sum;
                    }
                }
            }
        }
        r.reset();
        r
    }

    #[allow(dead_code)]
    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    #[allow(dead_code)]
    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Drop all input and history: the next input starts a new signal at time 0.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf.resize(self.pre * self.channels, 0.0);
        self.pos = self.pre;
        self.frac = 0;
        self.dropped = 0;
    }

    /// Append interleaved input samples (whole frames).
    pub fn push(&mut self, samples: &[f32]) {
        self.buf.extend_from_slice(samples);
    }

    /// Append `frames` frames of silence: at the end of a stream, this lets
    /// the lookahead-limited last frames out.
    pub fn flush_tail(&mut self) {
        self.buf.resize(self.buf.len() + self.ahead * self.channels, 0.0);
    }

    /// The input time (in input frames since the last reset) of the next
    /// output frame.
    pub fn time(&self) -> f64 {
        (self.dropped + self.pos as u64) as f64 - self.pre as f64 + self.frac as f64 / self.step_den as f64
    }

    /// Input frames still needed before the next output frame can be made.
    pub fn frames_needed(&self) -> usize {
        let have = self.buf.len() / self.channels;
        (self.pos + self.ahead + 1).saturating_sub(have)
    }

    /// Input frames buffered but not yet passed by the output position.
    pub fn frames_pending(&self) -> usize {
        (self.buf.len() / self.channels).saturating_sub(self.pos)
    }

    /// Make one output frame into `out` (`channels` samples). Returns false,
    /// leaving `out` alone, when more input is needed first.
    pub fn next_frame(&mut self, out: &mut [f32]) -> bool {
        let ch = self.channels;
        if self.frames_needed() > 0 || out.len() < ch {
            return false;
        }
        if self.taps == 0 {
            out[..ch].copy_from_slice(&self.buf[self.pos * ch..(self.pos + 1) * ch]);
        } else {
            let phase = self.frac as f64 * self.phases as f64 / self.step_den as f64;
            let p = (phase as usize).min(self.phases - 1);
            let a = (phase - p as f64) as f32;
            let row0 = &self.table[p * self.taps..(p + 1) * self.taps];
            let row1 = &self.table[(p + 1) * self.taps..(p + 2) * self.taps];
            let start = (self.pos - self.pre) * ch;
            for (c, o) in out[..ch].iter_mut().enumerate() {
                let mut acc = 0.0f32;
                for j in 0..self.taps {
                    let coef = row0[j] + a * (row1[j] - row0[j]);
                    acc += coef * self.buf[start + j * ch + c];
                }
                *o = acc;
            }
        }
        self.frac += self.step_num;
        self.pos += (self.frac / self.step_den) as usize;
        self.frac %= self.step_den;
        // Keep the buffer short: drop frames the filter can no longer reach.
        if self.pos > self.pre + 4096 {
            let drop = self.pos - self.pre;
            self.buf.drain(..drop * ch);
            self.pos -= drop;
            self.dropped += drop as u64;
        }
        true
    }

    /// Convert a whole buffer at once (tests and offline use): pushes `input`,
    /// flushes the tail, and returns every output frame.
    #[allow(dead_code)]
    pub fn process_all(&mut self, input: &[f32]) -> Vec<f32> {
        self.push(input);
        self.flush_tail();
        let mut out = Vec::new();
        let mut frame = vec![0.0; self.channels];
        while self.next_frame(&mut frame) {
            out.extend_from_slice(&frame);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Channel mapping
// ---------------------------------------------------------------------------

/// Map one frame from `src.len()` to `dst.len()` channels. Input is expected
/// in WAVE/SMPTE order (FL FR FC LFE BL BR SL SR), which is what Opus and
/// Vorbis decoders produce after their own channel-mapping step.
///
/// * Same count: copied.
/// * Mono to many: front left and right (or the single channel).
/// * Many to mono: average of the stereo downmix.
/// * 5.1/7.1 to stereo: ITU-R BS.775 downmix (centre and surrounds at -3 dB,
///   LFE dropped), normalized so a full-scale input cannot clip.
/// * Otherwise: the first channels in common are copied, extra ones are silent.
pub fn map_channels(src: &[f32], dst: &mut [f32]) {
    let (s, d) = (src.len(), dst.len());
    if s == d {
        dst.copy_from_slice(src);
        return;
    }
    dst.fill(0.0);
    if s == 0 || d == 0 {
        return;
    }
    let stereo = |src: &[f32]| -> (f32, f32) {
        const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
        match src.len() {
            1 => (src[0], src[0]),
            6 | 8 => {
                let (mut l, mut r) = (src[0] + M3DB * src[2] + M3DB * src[4], src[1] + M3DB * src[2] + M3DB * src[5]);
                let mut norm = 1.0 + 2.0 * M3DB;
                if src.len() == 8 {
                    l += M3DB * src[6];
                    r += M3DB * src[7];
                    norm += M3DB;
                }
                (l / norm, r / norm)
            }
            _ => (src[0], src[1]),
        }
    };
    if d == 1 {
        let (l, r) = stereo(src);
        dst[0] = 0.5 * (l + r);
    } else if s == 1 {
        dst[0] = src[0];
        dst[1] = src[0];
    } else if d == 2 {
        let (l, r) = stereo(src);
        dst[0] = l;
        dst[1] = r;
    } else {
        let n = s.min(d);
        dst[..n].copy_from_slice(&src[..n]);
    }
}

// ---------------------------------------------------------------------------
// Engine: queue, conversion, bookkeeping (shared by every backend)
// ---------------------------------------------------------------------------

/// A run of device frames and the source positions they came from.
#[derive(Clone, Copy, Debug)]
struct Segment {
    dev_start: u64,
    dev_end: u64,
    src_start: f64,
    src_end: f64,
    /// Underrun or end-of-stream silence: the source position stands still.
    silent: bool,
}

/// Everything behind the lock: written by the decoder and controls, read and
/// advanced by the backend's render thread.
struct Engine {
    src_rate: u32,
    src_channels: usize,
    dev_rate: u32,
    dev_channels: usize,
    /// Interleaved source samples waiting to be converted.
    queue: VecDeque<f32>,
    resampler: Resampler,
    playing: bool,
    /// The decoder has pushed its last samples.
    ended: bool,
    /// End-of-stream padding has been fed to the resampler.
    tail_flushed: bool,
    /// Everything pushed has been rendered (and `ended` is set).
    exhausted: bool,
    volume: f32,
    muted: bool,
    /// Current gain, ramping towards the target.
    gain: f32,
    /// Source frame of resampler time 0 (set by `flush`).
    base: f64,
    /// Device frames written, since the output was opened.
    dev_written: u64,
    /// `dev_written` at the last device reset: the device's own clock counts
    /// from here.
    dev_epoch: u64,
    /// Device frames heard at `heard_at`.
    heard: u64,
    heard_at: Option<Instant>,
    /// The device is running (its clock moves between reports).
    device_running: bool,
    /// Ask the backend to drop what the device has buffered (after `flush`).
    reset_request: bool,
    timeline: VecDeque<Segment>,
    /// Device frame just after the last frame that carried source audio.
    last_data_dev_end: u64,
    underrun_frames: u64,
    scratch_src: Vec<f32>,
}

impl Engine {
    fn new(src_rate: u32, src_channels: usize) -> Engine {
        Engine {
            src_rate,
            src_channels,
            dev_rate: src_rate,
            dev_channels: src_channels,
            queue: VecDeque::new(),
            resampler: Resampler::new(src_rate, src_rate, src_channels),
            playing: false,
            ended: false,
            tail_flushed: false,
            exhausted: false,
            volume: 1.0,
            muted: false,
            gain: 1.0,
            base: 0.0,
            dev_written: 0,
            dev_epoch: 0,
            heard: 0,
            heard_at: None,
            device_running: false,
            reset_request: false,
            timeline: VecDeque::new(),
            last_data_dev_end: 0,
            underrun_frames: 0,
            scratch_src: vec![0.0; src_channels],
        }
    }

    /// Set the device format, once the backend knows it.
    fn configure(&mut self, dev_rate: u32, dev_channels: usize) {
        self.dev_rate = dev_rate.max(1);
        self.dev_channels = dev_channels.max(1);
        self.resampler = Resampler::new(self.src_rate, self.dev_rate, self.src_channels);
    }

    fn src_time(&self) -> f64 {
        self.base + self.resampler.time()
    }

    fn push(&mut self, samples: &[f32]) {
        // Malformed decoder output must not poison the filter state.
        self.queue.extend(samples.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
        self.exhausted = false;
    }

    /// Feed the resampler from the queue and make one source-channel frame.
    fn produce(&mut self) -> bool {
        let ch = self.src_channels;
        loop {
            if self.resampler.next_frame(&mut self.scratch_src) {
                return true;
            }
            let whole = self.queue.len() / ch;
            if whole > 0 {
                let take = whole.min(self.resampler.frames_needed().max(256));
                let samples: Vec<f32> = self.queue.drain(..take * ch).collect();
                self.resampler.push(&samples);
                continue;
            }
            if self.ended && !self.tail_flushed {
                // A trailing partial frame can never complete: drop it.
                self.queue.clear();
                self.resampler.flush_tail();
                self.tail_flushed = true;
                continue;
            }
            if self.ended {
                self.exhausted = true;
            }
            return false;
        }
    }

    fn note(&mut self, src_start: f64, src_end: f64, silent: bool) {
        let d = self.dev_written;
        if let Some(last) = self.timeline.back_mut()
            && last.dev_end == d
            && last.silent == silent
            && (last.src_end - src_start).abs() < 1e-6
        {
            last.dev_end = d + 1;
            last.src_end = src_end;
            return;
        }
        self.timeline.push_back(Segment { dev_start: d, dev_end: d + 1, src_start, src_end, silent });
    }

    /// Render `out.len() / dev_channels` device frames. Called by backends while
    /// playing; every frame written advances the device-frame count.
    fn render(&mut self, out: &mut [f32]) {
        let dch = self.dev_channels;
        let target = if self.muted { 0.0 } else { self.volume };
        let step = (1.0 / (GAIN_RAMP_SECONDS * self.dev_rate as f64)) as f32;
        for frame in out.chunks_exact_mut(dch) {
            let t0 = self.src_time();
            if self.produce() {
                let t1 = self.src_time();
                map_channels(&self.scratch_src, frame);
                self.gain += (target - self.gain).clamp(-step, step);
                if self.gain != 1.0 {
                    for s in frame.iter_mut() {
                        *s *= self.gain;
                    }
                }
                self.note(t0, t1, false);
                self.last_data_dev_end = self.dev_written + 1;
            } else {
                frame.fill(0.0);
                if !self.exhausted {
                    self.underrun_frames += 1;
                }
                self.note(t0, t0, true);
            }
            self.dev_written += 1;
        }
        // Bound the bookkeeping even if a backend never reports a position.
        while self.timeline.len() > 4096 {
            self.timeline.pop_front();
        }
    }

    /// The backend's device clock: `local` frames heard since the last reset.
    fn report_heard(&mut self, local: u64, running: bool) {
        self.heard = (self.dev_epoch + local).min(self.dev_written);
        self.heard_at = Some(Instant::now());
        self.device_running = running;
        while self.timeline.len() > 1 && self.timeline.front().is_some_and(|s| s.dev_end <= self.heard) {
            self.timeline.pop_front();
        }
    }

    /// The backend has dropped the device buffer: its clock restarts at 0.
    fn device_reset(&mut self) {
        self.dev_epoch = self.dev_written;
        self.heard = self.dev_written;
        self.heard_at = None;
        self.reset_request = false;
        self.timeline.clear();
    }

    /// Device frames heard by now, extrapolated between device reports.
    fn heard_estimate(&self) -> f64 {
        let mut h = self.heard as f64;
        if self.playing && self.device_running
            && let Some(at) = self.heard_at
        {
            h += at.elapsed().as_secs_f64() * self.dev_rate as f64;
        }
        h.min(self.dev_written as f64)
    }

    /// Source frame playing at device frame `d`.
    fn source_at(&self, d: f64) -> f64 {
        let Some(last) = self.timeline.back() else { return self.src_time() };
        if d >= last.dev_end as f64 {
            return last.src_end;
        }
        for seg in self.timeline.iter().rev() {
            if d >= seg.dev_start as f64 {
                let span = (seg.dev_end - seg.dev_start) as f64;
                let u = ((d - seg.dev_start as f64) / span).clamp(0.0, 1.0);
                return seg.src_start + u * (seg.src_end - seg.src_start);
            }
        }
        self.timeline.front().map_or(self.src_time(), |s| s.src_start)
    }

    fn position(&self) -> f64 {
        self.source_at(self.heard_estimate())
    }

    fn flush(&mut self, position: f64) {
        self.queue.clear();
        self.resampler.reset();
        self.base = position;
        self.ended = false;
        self.tail_flushed = false;
        self.exhausted = false;
        self.timeline.clear();
        self.heard = self.dev_written;
        self.heard_at = None;
        self.last_data_dev_end = self.dev_written;
        self.reset_request = true;
    }
}

struct Shared {
    engine: Mutex<Engine>,
    shutdown: AtomicBool,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// How a null output consumes samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullClock {
    /// A thread renders at the device rate in real time.
    RealTime,
    /// Nothing moves until [`AudioOutput::pump`] is called (tests).
    Manual,
}

/// The device format chosen when the output was opened.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceInfo {
    /// `"wasapi"`, `"pulse"` or `"null"`.
    pub backend: &'static str,
    pub rate: u32,
    pub channels: u16,
    /// The device's sample format, for diagnostics (e.g. `"f32"`).
    pub sample_format: &'static str,
    /// Size of the device buffer we fill, in device frames.
    pub buffer_frames: u32,
}

/// An open audio output. Starts paused; dropping it stops the device.
pub struct AudioOutput {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    info: DeviceInfo,
    #[allow(dead_code)]
    manual: bool,
    src_rate: u32,
    src_channels: u16,
}

/// The decoder's handle: push samples from any thread.
#[derive(Clone)]
pub struct AudioSink {
    shared: Arc<Shared>,
    channels: usize,
    rate: u32,
}

impl AudioSink {
    /// Queue interleaved samples at the source rate and channel count.
    /// Non-finite samples are replaced by silence.
    pub fn push(&self, samples: &[f32]) {
        lock(&self.shared.engine).push(samples);
    }

    /// No more samples will come: the end is played out instead of being an
    /// underrun, and [`AudioOutput::is_drained`] becomes true once heard.
    pub fn end_of_stream(&self) {
        lock(&self.shared.engine).ended = true;
    }

    /// Source frames queued and not yet played to the device.
    pub fn queued_frames(&self) -> usize {
        let e = lock(&self.shared.engine);
        e.queue.len() / self.channels + e.resampler.frames_pending()
    }

    /// [`AudioSink::queued_frames`] in seconds: decoders keep this around a
    /// target (a few hundred milliseconds) to bound memory and latency.
    pub fn queued_seconds(&self) -> f64 {
        self.queued_frames() as f64 / self.rate as f64
    }
}

impl AudioOutput {
    /// Open the default output device for a stream of `preferred_rate` Hz and
    /// `channels` channels (the decoder's format). The device keeps its own
    /// format; we resample and map channels to it.
    pub fn open(preferred_rate: u32, channels: u16) -> Result<AudioOutput, AudioError> {
        check_format(preferred_rate, channels)?;
        if let Some(broker) = AUDIO_BROKER.get() {
            return Self::open_with_broker(preferred_rate, channels, Arc::clone(broker));
        }
        let shared = Arc::new(Shared {
            engine: Mutex::new(Engine::new(preferred_rate, channels as usize)),
            shutdown: AtomicBool::new(false),
        });
        let (thread, info) = platform_open(shared.clone())?;
        Ok(AudioOutput { shared, thread: Some(thread), info, manual: false, src_rate: preferred_rate, src_channels: channels })
    }

    fn open_with_broker(
        preferred_rate: u32,
        channels: u16,
        broker: Arc<dyn AudioBroker>,
    ) -> Result<AudioOutput, AudioError> {
        check_format(preferred_rate, channels)?;
        let shared = Arc::new(Shared {
            engine: Mutex::new(Engine::new(preferred_rate, channels as usize)),
            shutdown: AtomicBool::new(false),
        });
        let (thread, info) = open_brokered(shared.clone(), broker, preferred_rate, channels)?;
        Ok(AudioOutput { shared, thread: Some(thread), info, manual: false, src_rate: preferred_rate, src_channels: channels })
    }

    /// An output with no device that consumes samples at `device_rate` with
    /// `channels` device channels as decided by `clock`.
    pub fn open_null(preferred_rate: u32, channels: u16, device_rate: u32, clock: NullClock) -> Result<AudioOutput, AudioError> {
        check_format(preferred_rate, channels)?;
        check_format(device_rate, 2)?;
        let mut engine = Engine::new(preferred_rate, channels as usize);
        engine.configure(device_rate, 2);
        let shared = Arc::new(Shared { engine: Mutex::new(engine), shutdown: AtomicBool::new(false) });
        let thread = match clock {
            NullClock::Manual => None,
            NullClock::RealTime => {
                let s = shared.clone();
                Some(
                    std::thread::Builder::new()
                        .name("audio-null".into())
                        .spawn(move || run_null(&s, device_rate))
                        .map_err(|_| AudioError::Device { context: "spawn", code: 0 })?,
                )
            }
        };
        let info = DeviceInfo { backend: "null", rate: device_rate, channels: 2, sample_format: "f32", buffer_frames: 0 };
        Ok(AudioOutput { shared, thread, info, manual: clock == NullClock::Manual, src_rate: preferred_rate, src_channels: channels })
    }

    /// The real device if there is one, else a real-time null output at 48 kHz
    /// so the media clock still runs.
    pub fn open_or_null(preferred_rate: u32, channels: u16) -> Result<AudioOutput, AudioError> {
        match AudioOutput::open(preferred_rate, channels) {
            Ok(o) => Ok(o),
            Err(AudioError::InvalidFormat(s)) => Err(AudioError::InvalidFormat(s)),
            Err(_) => AudioOutput::open_null(preferred_rate, channels, 48_000, NullClock::RealTime),
        }
    }

    pub fn device(&self) -> &DeviceInfo {
        &self.info
    }

    #[allow(dead_code)]
    pub fn source_rate(&self) -> u32 {
        self.src_rate
    }

    #[allow(dead_code)]
    pub fn source_channels(&self) -> u16 {
        self.src_channels
    }

    /// A handle for the decoder thread.
    pub fn sink(&self) -> AudioSink {
        AudioSink { shared: self.shared.clone(), channels: self.src_channels as usize, rate: self.src_rate }
    }

    /// Shorthand for `sink().push(samples)`.
    #[allow(dead_code)]
    pub fn push(&self, samples: &[f32]) {
        lock(&self.shared.engine).push(samples);
    }

    #[allow(dead_code)]
    pub fn end_of_stream(&self) {
        lock(&self.shared.engine).ended = true;
    }

    pub fn play(&self) {
        lock(&self.shared.engine).playing = true;
    }

    /// Stop consuming; what the device already holds plays on resume.
    pub fn pause(&self) {
        let mut e = lock(&self.shared.engine);
        // Freeze the clock where it is now, not at the last device report.
        let h = e.heard_estimate().floor() as u64;
        e.heard = h.max(e.heard);
        e.heard_at = Some(Instant::now());
        e.playing = false;
    }

    #[allow(dead_code)]
    pub fn is_playing(&self) -> bool {
        lock(&self.shared.engine).playing
    }

    /// Drop everything queued and buffered (seeking): the next samples pushed
    /// start at source frame `position`, which is also the position reported
    /// until they are heard.
    pub fn flush(&self, position: f64) {
        lock(&self.shared.engine).flush(position);
    }

    /// Linear amplitude, as `HTMLMediaElement.volume` (clamped to 0..=1).
    pub fn set_volume(&self, volume: f32) {
        lock(&self.shared.engine).volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 1.0 };
    }

    #[allow(dead_code)]
    pub fn volume(&self) -> f32 {
        lock(&self.shared.engine).volume
    }

    pub fn set_muted(&self, muted: bool) {
        lock(&self.shared.engine).muted = muted;
    }

    #[allow(dead_code)]
    pub fn muted(&self) -> bool {
        lock(&self.shared.engine).muted
    }

    /// The source frame being heard now (fractional), counting from the last
    /// `flush` position (0 at open). This is the media clock.
    pub fn position_frames(&self) -> f64 {
        lock(&self.shared.engine).position()
    }

    pub fn position_seconds(&self) -> f64 {
        self.position_frames() / self.src_rate as f64
    }

    /// Device frames of silence written because the queue was empty while
    /// playing (not counting the end of the stream).
    pub fn underrun_frames(&self) -> u64 {
        lock(&self.shared.engine).underrun_frames
    }

    #[allow(dead_code)]
    pub fn queued_frames(&self) -> usize {
        self.sink().queued_frames()
    }

    /// The stream has ended and its last sample has been heard.
    pub fn is_drained(&self) -> bool {
        let e = lock(&self.shared.engine);
        e.ended && e.exhausted && e.heard_estimate() >= e.last_data_dev_end as f64
    }

    /// Manual null outputs only: consume `frames` device frames now, as if the
    /// device had played them (instantly heard, no latency). Does nothing
    /// while paused or on other outputs.
    #[allow(dead_code)]
    pub fn pump(&self, frames: usize) {
        self.pump_samples(frames);
    }

    /// [`AudioOutput::pump`], returning what the device would have played:
    /// interleaved samples in the device format (empty when nothing was
    /// consumed).
    #[allow(dead_code)]
    pub fn pump_samples(&self, frames: usize) -> Vec<f32> {
        if !self.manual {
            return Vec::new();
        }
        let mut e = lock(&self.shared.engine);
        if e.reset_request {
            e.device_reset();
        }
        if !e.playing {
            return Vec::new();
        }
        let mut buf = vec![0.0; frames * e.dev_channels];
        e.render(&mut buf);
        let local = e.dev_written - e.dev_epoch;
        e.report_heard(local, false);
        buf
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The null backend: render at `rate` frames per second of wall time.
fn run_null(shared: &Shared, rate: u32) {
    let mut last = Instant::now();
    let mut carry = 0.0f64;
    let mut buf = Vec::new();
    while !shared.shutdown.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
        let now = Instant::now();
        let mut e = lock(&shared.engine);
        if e.reset_request {
            e.device_reset();
        }
        if e.playing {
            carry += (now - last).as_secs_f64() * rate as f64;
            // After a long stall (debugger, suspended machine) do not race to
            // catch up more than a quarter second.
            carry = carry.min(rate as f64 / 4.0);
            let n = carry.floor() as usize;
            carry -= n as f64;
            buf.clear();
            buf.resize(n * e.dev_channels, 0.0);
            e.render(&mut buf);
        }
        let local = e.dev_written - e.dev_epoch;
        let playing = e.playing;
        e.report_heard(local, playing);
        last = now;
    }
}

/// Stream rendered device-format PCM chunks to the privileged browser process
/// over [`AudioBroker`], keeping a short (~40-65 ms) queue ahead of the host
/// audio device while reporting hardware-latency-compensated heard frames back
/// to the renderer's media clock.
fn open_brokered(
    shared: Arc<Shared>,
    broker: Arc<dyn AudioBroker>,
    preferred_rate: u32,
    channels: u16,
) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
    let (stream_id, dev_rate, dev_channels) = broker
        .open(preferred_rate, channels)
        .map_err(|_| AudioError::Device { context: "broker", code: 0 })?;
    if check_format(dev_rate, dev_channels).is_err() {
        broker.close(stream_id);
        return Err(AudioError::Device { context: "broker-format", code: 0 });
    }
    lock(&shared.engine).configure(dev_rate, usize::from(dev_channels));
    let chunk = (dev_rate as usize / 100).max(128);
    let target_low = (u64::from(dev_rate) * 35 / 1000).max(chunk as u64);
    let target_high = (u64::from(dev_rate) * 65 / 1000).max(chunk as u64 * 2);
    let info = DeviceInfo {
        backend: "broker",
        rate: dev_rate,
        channels: dev_channels,
        sample_format: "f32",
        buffer_frames: target_high as u32,
    };
    let thread = std::thread::Builder::new()
        .name("audio-broker".into())
        .spawn(move || {
            let mut scratch = vec![0.0f32; chunk * usize::from(dev_channels)];
            let (mut written, mut queued, mut heard) = (0u64, 0u64, 0u64);
            let mut last_playing = false;
            while !shared.shutdown.load(Ordering::SeqCst) {
                let mut e = lock(&shared.engine);
                if e.reset_request {
                    drop(e);
                    broker.flush(stream_id);
                    lock(&shared.engine).device_reset();
                    (written, queued, heard) = (0, 0, 0);
                    continue;
                }
                let playing = e.playing;
                if playing != last_playing {
                    drop(e);
                    broker.set_playing(stream_id, playing);
                    last_playing = playing;
                    continue;
                }
                if !playing {
                    e.report_heard(heard.min(written), false);
                    drop(e);
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                if queued >= target_high {
                    e.report_heard(heard.min(written), true);
                    drop(e);
                    std::thread::sleep(Duration::from_millis(8));
                    match broker.write(stream_id, &[]) {
                        Ok((q, h)) => {
                            queued = q;
                            heard = h;
                        }
                        Err(_) => {
                            broker.close(stream_id);
                            lock(&shared.engine).device_reset();
                            run_null(&shared, dev_rate);
                            return;
                        }
                    }
                    continue;
                }
                scratch.fill(0.0);
                e.render(&mut scratch);
                written += chunk as u64;
                e.report_heard(heard.min(written), true);
                drop(e);
                match broker.write(stream_id, &scratch) {
                    Ok((q, h)) => {
                        queued = q;
                        heard = h;
                    }
                    Err(_) => {
                        broker.close(stream_id);
                        lock(&shared.engine).device_reset();
                        run_null(&shared, dev_rate);
                        return;
                    }
                }
                if queued >= target_low {
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
            broker.close(stream_id);
        })
        .map_err(|_| AudioError::Device { context: "spawn", code: 0 })?;
    Ok((thread, info))
}

#[cfg(windows)]
fn platform_open(shared: Arc<Shared>) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
    wasapi::open(shared)
}

#[cfg(target_os = "linux")]
fn platform_open(shared: Arc<Shared>) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
    pulse::open(shared)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn platform_open(_shared: Arc<Shared>) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
    Err(AudioError::Unsupported)
}

// ---------------------------------------------------------------------------
// PulseAudio backend
// ---------------------------------------------------------------------------

/// The PulseAudio "simple" API (`pulse/simple.h`), which PipeWire's
/// `pipewire-pulse` serves too: one blocking playback stream.
///
/// References: the PulseAudio documentation of `pa_simple_new`,
/// `pa_simple_write`, `pa_simple_get_latency` and `pa_simple_flush`
/// (simple.h), `pa_sample_spec` (sample.h) and `pa_buffer_attr` (def.h).
/// The library is loaded at run time (`dlopen`), so the browser builds and
/// starts on machines without it and then plays silently, as before.
///
/// The stream is 48 kHz stereo `f32` (the server converts to what the
/// device wants) with a target buffer of [`BUFFER_MS`]: `pa_simple_write`
/// blocks while the buffer is full, which paces the render thread. The
/// device clock is what has been written less the latency the server
/// reports (the buffer and the path to the speaker).
#[cfg(target_os = "linux")]
mod pulse {
    use super::{AudioError, DeviceInfo, Shared, lock, run_null};
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;
    /// How much sound the server holds for us: short enough that pause and
    /// volume are heard at once, long enough to ride out a busy moment.
    const BUFFER_MS: u32 = 100;
    /// Frames rendered per write (10 ms).
    const CHUNK: usize = 480;

    // dlfcn.h (in glibc itself since 2.34).
    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    /// `pa_sample_spec`.
    #[repr(C)]
    struct SampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }
    /// `PA_SAMPLE_FLOAT32LE`.
    const SAMPLE_FLOAT32LE: c_int = 5;
    /// `PA_STREAM_PLAYBACK`.
    const STREAM_PLAYBACK: c_int = 1;

    /// `pa_buffer_attr`; `u32::MAX` leaves a field to the server.
    #[repr(C)]
    struct BufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    type NewFn = unsafe extern "C" fn(*const c_char, *const c_char, c_int, *const c_char, *const c_char, *const SampleSpec, *const c_void, *const BufferAttr, *mut c_int) -> *mut c_void;
    type WriteFn = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
    type LatencyFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64;
    type FlushFn = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
    type FreeFn = unsafe extern "C" fn(*mut c_void);

    struct Device {
        stream: *mut c_void,
        write: WriteFn,
        latency: LatencyFn,
        flush: FlushFn,
        free: FreeFn,
    }

    impl Drop for Device {
        fn drop(&mut self) {
            // SAFETY: a live stream, freed once.
            unsafe { (self.free)(self.stream) }
        }
    }

    impl Device {
        fn open() -> Result<Device, AudioError> {
            fn symbol(lib: *mut c_void, name: &CStr) -> Result<*mut c_void, AudioError> {
                // SAFETY: a live library handle and a NUL-terminated name.
                let p = unsafe { dlsym(lib, name.as_ptr()) };
                if p.is_null() { Err(AudioError::Device { context: "dlsym", code: 0 }) } else { Ok(p) }
            }
            // SAFETY: a NUL-terminated name. The handle is never closed: the
            // library stays loaded for the life of the process.
            let lib = unsafe { dlopen(c"libpulse-simple.so.0".as_ptr(), RTLD_NOW) };
            if lib.is_null() {
                return Err(AudioError::Unsupported);
            }
            // SAFETY: the symbols have these C signatures (pulse/simple.h).
            let (new, write, latency, flush, free) = unsafe {
                (
                    std::mem::transmute::<*mut c_void, NewFn>(symbol(lib, c"pa_simple_new")?),
                    std::mem::transmute::<*mut c_void, WriteFn>(symbol(lib, c"pa_simple_write")?),
                    std::mem::transmute::<*mut c_void, LatencyFn>(symbol(lib, c"pa_simple_get_latency")?),
                    std::mem::transmute::<*mut c_void, FlushFn>(symbol(lib, c"pa_simple_flush")?),
                    std::mem::transmute::<*mut c_void, FreeFn>(symbol(lib, c"pa_simple_free")?),
                )
            };
            let spec = SampleSpec { format: SAMPLE_FLOAT32LE, rate: RATE, channels: CHANNELS as u8 };
            let bytes_per_ms = RATE / 1000 * u32::from(CHANNELS) * 4;
            let attr = BufferAttr { maxlength: u32::MAX, tlength: BUFFER_MS * bytes_per_ms, prebuf: u32::MAX, minreq: u32::MAX, fragsize: u32::MAX };
            let mut error: c_int = 0;
            // SAFETY: valid pointers for the call; null server, device and
            // channel map mean the defaults.
            let stream = unsafe { new(std::ptr::null(), c"SlopBrowse".as_ptr(), STREAM_PLAYBACK, std::ptr::null(), c"Media".as_ptr(), &spec, std::ptr::null(), &attr, &mut error) };
            if stream.is_null() {
                return Err(AudioError::Device { context: "pa_simple_new", code: error });
            }
            Ok(Device { stream, write, latency, flush, free })
        }

        /// Frames written that have not been heard yet.
        fn pending_frames(&self) -> u64 {
            let mut error: c_int = 0;
            // SAFETY: a live stream and a valid out-pointer.
            let usec = unsafe { (self.latency)(self.stream, &mut error) };
            if error != 0 { 0 } else { usec * u64::from(RATE) / 1_000_000 }
        }

        fn run(&self, shared: &Shared) -> Result<(), AudioError> {
            let mut scratch = vec![0.0f32; CHUNK * usize::from(CHANNELS)];
            // Frames written since the last reset, and how many of them
            // were still on their way out at the last look.
            let (mut written, mut pending) = (0u64, 0u64);
            while !shared.shutdown.load(Ordering::SeqCst) {
                let mut e = lock(&shared.engine);
                if e.reset_request {
                    let mut error: c_int = 0;
                    // SAFETY: a live stream and a valid out-pointer.
                    unsafe { (self.flush)(self.stream, &mut error) };
                    e.device_reset();
                    (written, pending) = (0, 0);
                }
                let playing = e.playing;
                if playing {
                    scratch.fill(0.0);
                    e.render(&mut scratch);
                    written += CHUNK as u64;
                }
                e.report_heard(written.saturating_sub(pending), playing);
                drop(e);
                if playing {
                    let mut error: c_int = 0;
                    // SAFETY: `scratch` holds that many bytes of f32 samples.
                    let r = unsafe { (self.write)(self.stream, scratch.as_ptr().cast(), std::mem::size_of_val(scratch.as_slice()), &mut error) };
                    if r < 0 {
                        return Err(AudioError::Device { context: "pa_simple_write", code: error });
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
                pending = self.pending_frames().min(written);
            }
            Ok(())
        }
    }

    /// Open the stream on a new render thread and wait until it is ready.
    pub(super) fn open(shared: Arc<Shared>) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("audio-pulse".into())
            .spawn(move || {
                let device = match Device::open() {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                lock(&shared.engine).configure(RATE, usize::from(CHANNELS));
                let _ = tx.send(Ok(DeviceInfo { backend: "pulse", rate: RATE, channels: CHANNELS, sample_format: "f32", buffer_frames: BUFFER_MS * RATE / 1000 }));
                if let Err(err) = device.run(&shared) {
                    // The server went away: keep the media clock running
                    // without it, as the WASAPI backend does.
                    if std::env::var_os("SLOP_DEBUG_AUDIO").is_some_and(|v| !v.is_empty() && v != "0") {
                        eprintln!("audio: pulse device error ({err}), falling back to null output");
                    }
                    drop(device);
                    lock(&shared.engine).device_reset();
                    run_null(&shared, RATE);
                }
            })
            .map_err(|_| AudioError::Device { context: "spawn", code: 0 })?;
        match rx.recv() {
            Ok(Ok(info)) => Ok((thread, info)),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(AudioError::Device { context: "render thread", code: 0 })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WASAPI backend
// ---------------------------------------------------------------------------

/// The Windows Audio Session API, shared mode, event driven.
///
/// References: "Core Audio APIs" on learn.microsoft.com: `IMMDeviceEnumerator`
/// (mmdeviceapi.h), `IAudioClient`, `IAudioRenderClient`, `IAudioClock`
/// (audioclient.h), `WAVEFORMATEX(TENSIBLE)` (mmreg.h). COM objects are raw
/// pointers to a pointer to a vtable; we declare each vtable only up to the
/// last method we call, in header order, and release every object we get.
///
/// Every COM object lives on the render thread, which initializes COM in the
/// multithreaded apartment, so no cross-thread marshalling is involved.
#[cfg(windows)]
mod wasapi {
    use super::{AudioError, DeviceInfo, Shared, lock, run_null};
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;

    type Hresult = i32;
    type Fn0 = unsafe extern "system" fn(*mut c_void) -> Hresult;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid(u32, u16, u16, [u8; 8]);

    const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid(0xBCDE0395, 0xE52F, 0x467C, [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E]);
    const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid(0xA95664D2, 0x9614, 0x4F35, [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6]);
    const IID_IAUDIO_CLIENT: Guid = Guid(0x1CB9AD4C, 0xDBFA, 0x4C32, [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2]);
    const IID_IAUDIO_RENDER_CLIENT: Guid = Guid(0xF294ACFC, 0x3146, 0x4483, [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2]);
    const IID_IAUDIO_CLOCK: Guid = Guid(0xCD63314F, 0x3FBA, 0x4A1B, [0x81, 0x2C, 0xEF, 0x96, 0x35, 0x87, 0x28, 0xE7]);
    /// KSDATAFORMAT_SUBTYPE_PCM and _IEEE_FLOAT (ksmedia.h): the format tag in
    /// the first field, then the fixed base GUID.
    const SUBTYPE_PCM: Guid = Guid(1, 0, 0x10, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
    const SUBTYPE_FLOAT: Guid = Guid(3, 0, 0x10, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);

    const COINIT_MULTITHREADED: u32 = 0;
    const CLSCTX_ALL: u32 = 0x17;
    const E_RENDER: i32 = 0;
    const E_CONSOLE: i32 = 0;
    const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
    const AUDCLNT_STREAMFLAGS_EVENTCALLBACK: u32 = 0x0004_0000;
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    /// Requested buffer: 100 ms, in 100-ns units.
    const BUFFER_HNS: i64 = 1_000_000;
    const WAIT_TIMEOUT_MS: u32 = 20;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> Hresult;
        fn CoUninitialize();
        fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, ctx: u32, iid: *const Guid, out: *mut *mut c_void) -> Hresult;
        fn CoTaskMemFree(p: *mut c_void);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateEventW(attrs: *mut c_void, manual_reset: i32, initial_state: i32, name: *const u16) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IMMDeviceEnumeratorVtbl {
        base: IUnknownVtbl,
        enum_audio_endpoints: usize,
        get_default_audio_endpoint: unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct IMMDeviceVtbl {
        base: IUnknownVtbl,
        activate: unsafe extern "system" fn(*mut c_void, *const Guid, u32, *mut c_void, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct IAudioClientVtbl {
        base: IUnknownVtbl,
        initialize: unsafe extern "system" fn(*mut c_void, i32, u32, i64, i64, *const c_void, *const Guid) -> Hresult,
        get_buffer_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hresult,
        get_stream_latency: unsafe extern "system" fn(*mut c_void, *mut i64) -> Hresult,
        get_current_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hresult,
        is_format_supported: usize,
        get_mix_format: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult,
        get_device_period: unsafe extern "system" fn(*mut c_void, *mut i64, *mut i64) -> Hresult,
        start: Fn0,
        stop: Fn0,
        reset: Fn0,
        set_event_handle: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Hresult,
        get_service: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct IAudioRenderClientVtbl {
        base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> Hresult,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> Hresult,
    }

    #[repr(C)]
    struct IAudioClockVtbl {
        base: IUnknownVtbl,
        get_frequency: unsafe extern "system" fn(*mut c_void, *mut u64) -> Hresult,
        get_position: unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> Hresult,
    }

    /// An owned COM interface pointer whose vtable starts like `V`.
    struct Com<V> {
        ptr: *mut c_void,
        _v: std::marker::PhantomData<V>,
    }

    impl<V> Com<V> {
        /// Take ownership of `ptr` (one reference), if it is not null.
        fn new(ptr: *mut c_void) -> Option<Com<V>> {
            (!ptr.is_null()).then_some(Com { ptr, _v: std::marker::PhantomData })
        }

        fn vtbl(&self) -> &V {
            // SAFETY: `ptr` is a live COM object (we hold a reference), whose
            // first field points at a vtable laid out as `V` begins.
            unsafe { &**(self.ptr as *const *const V) }
        }
    }

    impl<V> Drop for Com<V> {
        fn drop(&mut self) {
            // SAFETY: every vtable starts with IUnknown; we own one reference.
            unsafe {
                let unknown = &**(self.ptr as *const *const IUnknownVtbl);
                (unknown.release)(self.ptr);
            }
        }
    }

    /// Balances a successful `CoInitializeEx`.
    struct ComInit;

    impl Drop for ComInit {
        fn drop(&mut self) {
            // SAFETY: only built after CoInitializeEx succeeded on this thread.
            unsafe { CoUninitialize() }
        }
    }

    struct Event(*mut c_void);

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: a handle from CreateEventW, closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn check(context: &'static str, hr: Hresult) -> Result<(), AudioError> {
        if hr < 0 { Err(AudioError::Device { context, code: hr }) } else { Ok(()) }
    }

    #[derive(Clone, Copy)]
    enum SampleFormat {
        F32,
        I16,
        I24,
        I32,
    }

    impl SampleFormat {
        fn name(self) -> &'static str {
            match self {
                SampleFormat::F32 => "f32",
                SampleFormat::I16 => "i16",
                SampleFormat::I24 => "i24",
                SampleFormat::I32 => "i32",
            }
        }

        fn bytes(self) -> usize {
            match self {
                SampleFormat::I16 => 2,
                SampleFormat::I24 => 3,
                SampleFormat::F32 | SampleFormat::I32 => 4,
            }
        }
    }

    /// Read the device mix format (a `WAVEFORMATEX`, packed, 18 bytes, maybe
    /// followed by the `WAVEFORMATEXTENSIBLE` tail: valid bits u16 at 18,
    /// channel mask u32 at 20, sub-format GUID at 24).
    ///
    /// # Safety
    /// `fmt` must point at a valid `WAVEFORMATEX` whose `cbSize` is truthful.
    unsafe fn parse_format(fmt: *const u8) -> Result<(u32, u16, SampleFormat), AudioError> {
        // SAFETY: the caller guarantees the 18-byte header, and the tail when
        // cbSize says it is there; unaligned reads match the packed layout.
        unsafe {
            let tag = std::ptr::read_unaligned(fmt as *const u16);
            let channels = std::ptr::read_unaligned(fmt.add(2) as *const u16);
            let rate = std::ptr::read_unaligned(fmt.add(4) as *const u32);
            let bits = std::ptr::read_unaligned(fmt.add(14) as *const u16);
            let cb_size = std::ptr::read_unaligned(fmt.add(16) as *const u16);
            let float = match tag {
                WAVE_FORMAT_IEEE_FLOAT => true,
                WAVE_FORMAT_PCM => false,
                WAVE_FORMAT_EXTENSIBLE if cb_size >= 22 => {
                    let sub = std::ptr::read_unaligned(fmt.add(24) as *const Guid);
                    if sub == SUBTYPE_FLOAT {
                        true
                    } else if sub == SUBTYPE_PCM {
                        false
                    } else {
                        return Err(AudioError::UnsupportedDeviceFormat("unknown sub-format".into()));
                    }
                }
                _ => return Err(AudioError::UnsupportedDeviceFormat(format!("format tag {tag:#x}"))),
            };
            let sample = match (float, bits) {
                (true, 32) => SampleFormat::F32,
                (false, 16) => SampleFormat::I16,
                (false, 24) => SampleFormat::I24,
                (false, 32) => SampleFormat::I32,
                _ => return Err(AudioError::UnsupportedDeviceFormat(format!("{bits}-bit {}", if float { "float" } else { "PCM" }))),
            };
            if channels == 0 || rate == 0 {
                return Err(AudioError::UnsupportedDeviceFormat("empty format".into()));
            }
            Ok((rate, channels, sample))
        }
    }

    /// An initialized shared-mode stream on the default render endpoint.
    /// Fields drop in order: the interfaces, then the event, then COM.
    struct Device {
        clock: Com<IAudioClockVtbl>,
        render: Com<IAudioRenderClientVtbl>,
        client: Com<IAudioClientVtbl>,
        _device: Com<IMMDeviceVtbl>,
        _enumerator: Com<IMMDeviceEnumeratorVtbl>,
        event: Event,
        _com: ComInit,
        rate: u32,
        channels: u16,
        format: SampleFormat,
        #[allow(dead_code)]
        buffer_frames: u32,
        /// Frames we keep in the device buffer: enough to ride out a late wake-up.
        target_frames: u32,
        clock_frequency: u64,
    }

    impl Device {
        fn open() -> Result<Device, AudioError> {
            // SAFETY: plain Win32/COM calls with valid out-pointers; every
            // returned interface is wrapped in `Com` (released on drop) before
            // anything else can fail.
            unsafe {
                check("CoInitializeEx", CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED))?;
                let com = ComInit;
                let mut p = std::ptr::null_mut();
                check(
                    "CoCreateInstance(MMDeviceEnumerator)",
                    CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, std::ptr::null_mut(), CLSCTX_ALL, &IID_IMM_DEVICE_ENUMERATOR, &mut p),
                )?;
                let enumerator = Com::<IMMDeviceEnumeratorVtbl>::new(p).ok_or(AudioError::Device { context: "enumerator", code: 0 })?;
                let mut p = std::ptr::null_mut();
                check("GetDefaultAudioEndpoint", (enumerator.vtbl().get_default_audio_endpoint)(enumerator.ptr, E_RENDER, E_CONSOLE, &mut p))?;
                let device = Com::<IMMDeviceVtbl>::new(p).ok_or(AudioError::Device { context: "endpoint", code: 0 })?;
                let mut p = std::ptr::null_mut();
                check("Activate(IAudioClient)", (device.vtbl().activate)(device.ptr, &IID_IAUDIO_CLIENT, CLSCTX_ALL, std::ptr::null_mut(), &mut p))?;
                let client = Com::<IAudioClientVtbl>::new(p).ok_or(AudioError::Device { context: "client", code: 0 })?;

                let mut fmt = std::ptr::null_mut();
                check("GetMixFormat", (client.vtbl().get_mix_format)(client.ptr, &mut fmt))?;
                if fmt.is_null() {
                    return Err(AudioError::Device { context: "GetMixFormat", code: 0 });
                }
                let parsed = parse_format(fmt as *const u8);
                let init = match parsed {
                    Ok(_) => check(
                        "IAudioClient::Initialize",
                        (client.vtbl().initialize)(client.ptr, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, BUFFER_HNS, 0, fmt, std::ptr::null()),
                    ),
                    Err(_) => Ok(()),
                };
                CoTaskMemFree(fmt);
                let (rate, channels, format) = parsed?;
                init?;

                let event = CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null());
                if event.is_null() {
                    return Err(AudioError::Device { context: "CreateEventW", code: 0 });
                }
                let event = Event(event);
                check("SetEventHandle", (client.vtbl().set_event_handle)(client.ptr, event.0))?;
                let mut buffer_frames = 0u32;
                check("GetBufferSize", (client.vtbl().get_buffer_size)(client.ptr, &mut buffer_frames))?;
                let (mut default_period, mut min_period) = (0i64, 0i64);
                check("GetDevicePeriod", (client.vtbl().get_device_period)(client.ptr, &mut default_period, &mut min_period))?;
                let mut p = std::ptr::null_mut();
                check("GetService(IAudioRenderClient)", (client.vtbl().get_service)(client.ptr, &IID_IAUDIO_RENDER_CLIENT, &mut p))?;
                let render = Com::<IAudioRenderClientVtbl>::new(p).ok_or(AudioError::Device { context: "render client", code: 0 })?;
                let mut p = std::ptr::null_mut();
                check("GetService(IAudioClock)", (client.vtbl().get_service)(client.ptr, &IID_IAUDIO_CLOCK, &mut p))?;
                let clock = Com::<IAudioClockVtbl>::new(p).ok_or(AudioError::Device { context: "clock", code: 0 })?;
                let mut clock_frequency = 0u64;
                check("IAudioClock::GetFrequency", (clock.vtbl().get_frequency)(clock.ptr, &mut clock_frequency))?;
                if clock_frequency == 0 {
                    return Err(AudioError::Device { context: "IAudioClock::GetFrequency", code: 0 });
                }
                // Three device periods (typically 30 ms), at least 40 ms.
                let period_frames = (default_period.max(0) as u64 * rate as u64 / 10_000_000) as u32;
                let target_frames = (3 * period_frames).max(rate / 25).min(buffer_frames);
                Ok(Device {
                    clock,
                    render,
                    client,
                    _device: device,
                    _enumerator: enumerator,
                    event,
                    _com: com,
                    rate,
                    channels,
                    format,
                    buffer_frames,
                    target_frames,
                    clock_frequency,
                })
            }
        }

        fn call(&self, context: &'static str, f: Fn0) -> Result<(), AudioError> {
            // SAFETY: `f` is a method of `client` taking only `this`.
            check(context, unsafe { f(self.client.ptr) })
        }

        /// Device frames played so far (since the last reset), as heard.
        fn heard_frames(&self) -> Result<u64, AudioError> {
            let (mut pos, mut qpc) = (0u64, 0u64);
            // SAFETY: valid out-pointers on a live IAudioClock.
            check("IAudioClock::GetPosition", unsafe { (self.clock.vtbl().get_position)(self.clock.ptr, &mut pos, &mut qpc) })?;
            Ok((pos as u128 * self.rate as u128 / self.clock_frequency as u128) as u64)
        }

        fn padding(&self) -> Result<u32, AudioError> {
            let mut padding = 0u32;
            // SAFETY: valid out-pointer on a live IAudioClient.
            check("GetCurrentPadding", unsafe { (self.client.vtbl().get_current_padding)(self.client.ptr, &mut padding) })?;
            Ok(padding)
        }

        /// Render `frames` frames from the engine into the device buffer.
        fn write(&self, frames: u32, samples: &[f32]) -> Result<(), AudioError> {
            let mut data = std::ptr::null_mut();
            // SAFETY: GetBuffer gives `frames * block_align` writable bytes
            // until ReleaseBuffer, which we always call with the same count.
            unsafe {
                check("GetBuffer", (self.render.vtbl().get_buffer)(self.render.ptr, frames, &mut data))?;
                if data.is_null() {
                    return Err(AudioError::Device { context: "GetBuffer", code: 0 });
                }
                let n = frames as usize * self.channels as usize;
                let bytes = std::slice::from_raw_parts_mut(data, n * self.format.bytes());
                for (i, &s) in samples.iter().take(n).enumerate() {
                    let s = s.clamp(-1.0, 1.0);
                    match self.format {
                        SampleFormat::F32 => bytes[i * 4..i * 4 + 4].copy_from_slice(&s.to_le_bytes()),
                        SampleFormat::I16 => bytes[i * 2..i * 2 + 2].copy_from_slice(&((s * 32767.0) as i16).to_le_bytes()),
                        SampleFormat::I24 => bytes[i * 3..i * 3 + 3].copy_from_slice(&((s * 8_388_607.0) as i32).to_le_bytes()[..3]),
                        SampleFormat::I32 => bytes[i * 4..i * 4 + 4].copy_from_slice(&((s as f64 * 2_147_483_647.0) as i32).to_le_bytes()),
                    }
                }
                check("ReleaseBuffer", (self.render.vtbl().release_buffer)(self.render.ptr, frames, 0))
            }
        }

        /// The render loop: wake on the device event (or every 20 ms to see
        /// commands), apply play/pause/flush, report the clock, top up the buffer.
        fn run(&self, shared: &Shared) -> Result<(), AudioError> {
            let mut started = false;
            let mut scratch = Vec::new();
            let result = (|| -> Result<(), AudioError> {
                while !shared.shutdown.load(Ordering::SeqCst) {
                    let mut e = lock(&shared.engine);
                    if e.reset_request {
                        if started {
                            self.call("Stop", self.client.vtbl().stop)?;
                            started = false;
                        }
                        self.call("Reset", self.client.vtbl().reset)?;
                        e.device_reset();
                    }
                    if e.playing {
                        let free = self.target_frames.saturating_sub(self.padding()?);
                        if free > 0 {
                            scratch.clear();
                            scratch.resize(free as usize * self.channels as usize, 0.0);
                            e.render(&mut scratch);
                            self.write(free, &scratch)?;
                        }
                        if !started {
                            self.call("Start", self.client.vtbl().start)?;
                            started = true;
                        }
                    } else if started {
                        self.call("Stop", self.client.vtbl().stop)?;
                        started = false;
                    }
                    let local = self.heard_frames()?;
                    e.report_heard(local, started);
                    drop(e);
                    // SAFETY: a live event handle.
                    unsafe {
                        WaitForSingleObject(self.event.0, WAIT_TIMEOUT_MS);
                    }
                }
                Ok(())
            })();
            if started {
                // SAFETY: a live client; failure here is moot.
                unsafe {
                    (self.client.vtbl().stop)(self.client.ptr);
                }
            }
            result
        }
    }

    /// Open the device on a new render thread and wait until it is ready.
    pub(super) fn open(shared: Arc<Shared>) -> Result<(JoinHandle<()>, DeviceInfo), AudioError> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("audio-wasapi".into())
            .spawn(move || {
                let device = match Device::open() {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                lock(&shared.engine).configure(device.rate, device.channels as usize);
                let info = DeviceInfo {
                    backend: "wasapi",
                    rate: device.rate,
                    channels: device.channels,
                    sample_format: device.format.name(),
                    buffer_frames: device.target_frames,
                };
                let _ = tx.send(Ok(info));
                let rate = device.rate;
                if device.run(&shared).is_err() {
                    // The device went away (unplugged, format changed). Keep
                    // the media clock running without it; what the device had
                    // buffered is lost, so the clock skips ahead that much.
                    drop(device);
                    lock(&shared.engine).device_reset();
                    run_null(&shared, rate);
                }
            })
            .map_err(|_| AudioError::Device { context: "spawn", code: 0 })?;
        match rx.recv() {
            Ok(Ok(info)) => Ok((thread, info)),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(AudioError::Device { context: "render thread", code: 0 })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// --play-tone
// ---------------------------------------------------------------------------

/// `slopbrowse --play-tone <hz> <seconds>`: play a sine through the real
/// device, reporting the clock. Returns the process exit code.
pub fn play_tone_cli(args: &[String]) -> i32 {
    let hz: Option<f64> = args.first().and_then(|s| s.parse().ok());
    let seconds: Option<f64> = args.get(1).and_then(|s| s.parse().ok());
    let (Some(hz), Some(seconds)) = (hz, seconds) else {
        eprintln!("usage: slopbrowse --play-tone <hz> <seconds>");
        return 2;
    };
    if !(hz > 0.0 && hz < 20_000.0 && seconds > 0.0 && seconds <= 600.0) {
        eprintln!("--play-tone: want 0 < hz < 20000 and 0 < seconds <= 600");
        return 2;
    }
    const RATE: u32 = 44_100;
    let out = match AudioOutput::open(RATE, 2) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("could not open the audio device: {e}");
            return 1;
        }
    };
    let d = out.device();
    println!("device: {} {} Hz, {} channels, {}, buffer {} frames; source {RATE} Hz stereo", d.backend, d.rate, d.channels, d.sample_format, d.buffer_frames);
    let total = (seconds * RATE as f64) as u64;
    let sink = out.sink();
    let mut n = 0u64;
    let mut chunk = Vec::new();
    let mut fill = |n: &mut u64| {
        while *n < total && sink.queued_seconds() < 0.2 {
            chunk.clear();
            for _ in 0..1024.min(total - *n) {
                // 20 ms fade in and out so the tone does not click.
                let t = *n as f64 / RATE as f64;
                let env = (t / 0.02).min((seconds - t) / 0.02).clamp(0.0, 1.0);
                let s = (0.2 * env * (2.0 * std::f64::consts::PI * hz * t).sin()) as f32;
                chunk.push(s);
                chunk.push(s);
                *n += 1;
            }
            sink.push(&chunk);
        }
        if *n >= total {
            sink.end_of_stream();
        }
    };
    fill(&mut n);
    out.play();
    let started = Instant::now();
    let mut last_print = Instant::now();
    while !out.is_drained() {
        fill(&mut n);
        if last_print.elapsed() >= Duration::from_millis(500) {
            last_print = Instant::now();
            println!("  heard {:.3} s (wall {:.3} s)", out.position_seconds(), started.elapsed().as_secs_f64());
        }
        if started.elapsed().as_secs_f64() > seconds + 5.0 {
            eprintln!("playback did not finish in time");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("done: heard {:.3} s in {:.3} s wall, {} underrun frames", out.position_seconds(), started.elapsed().as_secs_f64(), out.underrun_frames());
    0
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn sine(rate: u32, hz: f64, frames: usize, channels: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let s = (2.0 * PI * hz * i as f64 / rate as f64).sin() as f32 * 0.5;
            for c in 0..channels {
                v.push(if c == 0 { s } else { -s });
            }
        }
        v
    }

    /// SNR in dB of `out` (output rate) against the ideal sine, skipping the
    /// edges where the filter sees the zero padding.
    fn snr_db(out: &[f32], channels: usize, in_rate: u32, out_rate: u32, hz: f64) -> f64 {
        let frames = out.len() / channels;
        let skip = (out_rate as usize / 100).max(200);
        let (mut sig, mut err) = (0.0f64, 0.0f64);
        for i in skip..frames - skip {
            // Output frame i is the input signal at input time i·in/out.
            let t = i as f64 * in_rate as f64 / out_rate as f64 / in_rate as f64;
            let ideal = (2.0 * PI * hz * t).sin() * 0.5;
            for c in 0..channels {
                let want = if c == 0 { ideal } else { -ideal };
                let got = out[i * channels + c] as f64;
                sig += want * want;
                err += (got - want) * (got - want);
            }
        }
        10.0 * (sig / err.max(1e-30)).log10()
    }

    #[test]
    fn resampler_44100_to_48000_sine() {
        let input = sine(44_100, 1000.0, 44_100, 2);
        let out = Resampler::new(44_100, 48_000, 2).process_all(&input);
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "{frames} frames");
        let snr = snr_db(&out, 2, 44_100, 48_000, 1000.0);
        assert!(snr > 90.0, "SNR {snr:.1} dB");
    }

    #[test]
    fn resampler_high_frequency_and_downsampling() {
        for (rin, rout, hz) in [(44_100, 48_000, 15_000.0), (48_000, 44_100, 12_000.0), (96_000, 48_000, 5_000.0), (8_000, 48_000, 3_000.0), (48_000, 22_050, 7_000.0)] {
            let input = sine(rin, hz, rin as usize / 2, 1);
            let out = Resampler::new(rin, rout, 1).process_all(&input);
            let snr = snr_db(&out, 1, rin, rout, hz);
            assert!(snr > 85.0, "{rin}->{rout} {hz} Hz: SNR {snr:.1} dB");
        }
    }

    #[test]
    fn resampler_rejects_aliases() {
        // 30 kHz at 96 kHz cannot exist at 48 kHz: it must be filtered, not
        // folded down to 18 kHz.
        let input = sine(96_000, 30_000.0, 48_000, 1);
        let out = Resampler::new(96_000, 48_000, 1).process_all(&input);
        let n = out.len();
        let rms = (out[1000..n - 1000].iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / (n - 2000) as f64).sqrt();
        let db = 20.0 * (rms / (0.5 / 2f64.sqrt())).log10();
        assert!(db < -70.0, "alias at {db:.1} dB");
    }

    #[test]
    fn resampler_passthrough_is_exact() {
        let input = sine(48_000, 440.0, 1000, 2);
        let out = Resampler::new(48_000, 48_000, 2).process_all(&input);
        assert_eq!(out, input);
    }

    #[test]
    fn resampler_streaming_matches_one_shot() {
        let input = sine(44_100, 3000.0, 10_000, 2);
        let whole = Resampler::new(44_100, 48_000, 2).process_all(&input);
        let mut r = Resampler::new(44_100, 48_000, 2);
        let mut out = Vec::new();
        let mut frame = [0.0; 2];
        for chunk in input.chunks(2 * 37) {
            r.push(chunk);
            while r.next_frame(&mut frame) {
                out.extend_from_slice(&frame);
            }
        }
        r.flush_tail();
        while r.next_frame(&mut frame) {
            out.extend_from_slice(&frame);
        }
        assert_eq!(out, whole);
    }

    #[test]
    fn channel_mapping() {
        let mut st = [0.0; 2];
        map_channels(&[0.5], &mut st);
        assert_eq!(st, [0.5, 0.5]);
        let mut mono = [0.0; 1];
        map_channels(&[0.2, 0.6], &mut mono);
        assert!((mono[0] - 0.4).abs() < 1e-6);
        // Full-scale 5.1 cannot clip after the downmix.
        map_channels(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0], &mut st);
        assert!(st.iter().all(|&s| (s - 1.0).abs() < 1e-6));
        let mut six = [9.0; 6];
        map_channels(&[0.1, 0.2], &mut six);
        assert_eq!(six, [0.1, 0.2, 0.0, 0.0, 0.0, 0.0]);
    }

    fn manual(src_rate: u32, dev_rate: u32) -> AudioOutput {
        AudioOutput::open_null(src_rate, 2, dev_rate, NullClock::Manual).unwrap()
    }

    #[test]
    fn position_follows_consumed_frames() {
        let out = manual(48_000, 48_000);
        out.push(&vec![0.1; 2 * 4800]);
        assert_eq!(out.position_frames(), 0.0);
        out.pump(1000);
        assert_eq!(out.position_frames(), 0.0, "paused: nothing consumed");
        out.play();
        out.pump(1000);
        assert_eq!(out.position_frames(), 1000.0);
        assert_eq!(out.queued_frames(), 3800);
        out.pause();
        out.pump(500);
        assert_eq!(out.position_frames(), 1000.0);
        out.play();
        out.pump(3800);
        assert_eq!(out.position_frames(), 4800.0);
        assert!((out.position_seconds() - 0.1).abs() < 1e-9);
        assert_eq!(out.underrun_frames(), 0);
    }

    #[test]
    fn underrun_inserts_silence_and_stops_clock() {
        let out = manual(48_000, 48_000);
        out.push(&vec![0.1; 2 * 100]);
        out.play();
        out.pump(300);
        assert_eq!(out.position_frames(), 100.0);
        assert_eq!(out.underrun_frames(), 200);
        out.push(&vec![0.1; 2 * 100]);
        out.pump(50);
        assert_eq!(out.position_frames(), 150.0);
        assert!(!out.is_drained());
        out.end_of_stream();
        out.pump(100);
        assert_eq!(out.position_frames(), 200.0);
        assert_eq!(out.underrun_frames(), 200, "the end is not an underrun");
        assert!(out.is_drained());
    }

    #[test]
    fn position_through_resampler() {
        // 44.1 kHz source on a 48 kHz device: 4800 device frames are 0.1 s.
        let out = manual(44_100, 48_000);
        out.push(&sine(44_100, 440.0, 44_100, 2));
        out.play();
        out.pump(4800);
        let pos = out.position_frames();
        assert!((pos - 4410.0).abs() < 1e-6, "{pos}");
        out.pump(40_000);
        let pos = out.position_frames();
        assert!((pos - 41_160.0).abs() < 1e-6, "{pos}");
        // The filter's lookahead holds the last frames back until the end of
        // the stream is known; then exactly one second comes out.
        out.end_of_stream();
        out.pump(4000);
        assert!((out.position_seconds() - 1.0).abs() < 1e-9, "{}", out.position_seconds());
        assert!(out.is_drained());
        assert_eq!(out.underrun_frames(), 0);
    }

    #[test]
    fn flush_restarts_at_position() {
        let out = manual(48_000, 48_000);
        out.push(&vec![0.1; 2 * 1000]);
        out.play();
        out.pump(500);
        out.flush(96_000.0);
        assert_eq!(out.position_frames(), 96_000.0);
        assert_eq!(out.queued_frames(), 0);
        out.push(&vec![0.1; 2 * 1000]);
        out.pump(250);
        assert_eq!(out.position_frames(), 96_250.0);
        assert!((out.position_seconds() - 96_250.0 / 48_000.0).abs() < 1e-12);
    }

    #[test]
    fn volume_and_mute_ramp() {
        // Render into a recording backend by reaching into the engine.
        let out = manual(48_000, 48_000);
        out.push(&vec![0.5; 2 * 48_000]);
        out.play();
        out.set_volume(0.5);
        let mut e = lock(&out.shared.engine);
        let mut buf = vec![0.0; 2 * 1000];
        e.render(&mut buf);
        // Ramps down over 5 ms (240 frames), then holds.
        assert!(buf[0] > 0.49 && buf[0] <= 0.5);
        assert!((buf[2 * 999] - 0.25).abs() < 1e-6);
        e.muted = true;
        e.render(&mut buf);
        assert!(buf[2 * 999].abs() < 1e-6);
        let steps: Vec<f32> = buf.chunks(2).map(|f| f[0]).collect();
        assert!(steps.windows(2).all(|w| w[0] - w[1] < 0.01), "no jumps");
        drop(e);
        out.set_volume(f32::NAN);
        assert_eq!(out.volume(), 1.0);
    }

    #[test]
    fn malformed_input_is_harmless() {
        assert!(AudioOutput::open_null(0, 2, 48_000, NullClock::Manual).is_err());
        assert!(AudioOutput::open_null(48_000, 0, 48_000, NullClock::Manual).is_err());
        assert!(AudioOutput::open_null(48_000, 200, 48_000, NullClock::Manual).is_err());
        let out = manual(44_100, 48_000);
        // NaN and infinities become silence; a partial frame never plays.
        out.push(&[f32::NAN, f32::INFINITY, 0.1]);
        out.play();
        let mut e = lock(&out.shared.engine);
        let mut buf = vec![0.0; 2 * 200];
        e.render(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite()));
        drop(e);
        out.end_of_stream();
        out.pump(1000);
        assert!(out.is_drained());
    }

    #[test]
    fn real_time_null_consumes_at_rate() {
        let out = AudioOutput::open_null(48_000, 2, 48_000, NullClock::RealTime).unwrap();
        let sink = out.sink();
        let feeder = std::thread::spawn(move || sink.push(&vec![0.0; 2 * 48_000]));
        feeder.join().unwrap();
        let start = Instant::now();
        out.play();
        std::thread::sleep(Duration::from_millis(200));
        let pos = out.position_seconds();
        let wall = start.elapsed().as_secs_f64();
        // Generous bounds: CI machines and the 15 ms Windows timer are coarse.
        assert!(pos > 0.1 && pos <= wall + 0.01, "pos {pos} wall {wall}");
        out.pause();
        let paused = out.position_seconds();
        std::thread::sleep(Duration::from_millis(50));
        assert!((out.position_seconds() - paused).abs() < 0.03);
    }

    #[test]
    fn brokered_output_streams_pcm_pauses_flushes_and_closes() {
        struct MockState {
            samples: Vec<f32>,
            playing_events: Vec<bool>,
            flushes: usize,
            closed: bool,
            heard: u64,
        }
        struct MockBroker(Arc<Mutex<MockState>>);
        impl AudioBroker for MockBroker {
            fn open(&self, _rate: u32, _ch: u16) -> Result<(u64, u32, u16), String> {
                Ok((7, 48_000, 2))
            }
            fn write(&self, id: u64, samples: &[f32]) -> Result<(u64, u64), String> {
                assert_eq!(id, 7);
                let mut st = self.0.lock().unwrap();
                st.samples.extend_from_slice(samples);
                let frames = (samples.len() / 2) as u64;
                st.heard += frames;
                // Report queue above target_low so the thread paces cleanly.
                Ok((2000, st.heard))
            }
            fn set_playing(&self, id: u64, playing: bool) {
                assert_eq!(id, 7);
                self.0.lock().unwrap().playing_events.push(playing);
            }
            fn flush(&self, id: u64) {
                assert_eq!(id, 7);
                let mut st = self.0.lock().unwrap();
                st.flushes += 1;
                st.heard = 0;
            }
            fn close(&self, id: u64) {
                assert_eq!(id, 7);
                self.0.lock().unwrap().closed = true;
            }
        }

        let state = Arc::new(Mutex::new(MockState {
            samples: Vec::new(),
            playing_events: Vec::new(),
            flushes: 0,
            closed: false,
            heard: 0,
        }));
        let out = AudioOutput::open_with_broker(48_000, 2, Arc::new(MockBroker(Arc::clone(&state)))).unwrap();
        assert_eq!(out.device().backend, "broker");
        assert_eq!(out.device().rate, 48_000);
        assert_eq!(out.device().channels, 2);

        out.push(&vec![0.5f32; 2 * 4800]);
        out.play();
        std::thread::sleep(Duration::from_millis(60));
        assert!(out.position_frames() > 0.0, "media clock should advance via broker");
        {
            let st = state.lock().unwrap();
            assert!(st.samples.iter().any(|&s| s > 0.1), "non-zero PCM must reach broker");
            assert_eq!(st.playing_events.first().copied(), Some(true));
        }

        out.flush(1000.0);
        std::thread::sleep(Duration::from_millis(30));
        assert!(state.lock().unwrap().flushes >= 1, "seek flush must reach broker");

        out.pause();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(state.lock().unwrap().playing_events.last().copied(), Some(false));

        drop(out);
        assert!(state.lock().unwrap().closed, "drop must close brokered stream");
    }
}
