//! Signal processing for the Web Audio nodes: an FFT, band-limited
//! periodic-wave tables, biquad coefficients and the compressor curve.

use std::f64::consts::PI;
use std::sync::Arc;

/// In-place radix-2 complex FFT. `inverse` computes the unscaled inverse.
pub fn fft(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2;
    while len <= n {
        let ang = sign * 2.0 * PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let a = start + k;
                let b = a + len / 2;
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
        }
        len <<= 1;
    }
}

/// Size of each wave table.
pub const TABLE_SIZE: usize = 4096;
/// Tables keep 2048, 1024, ... 1 partials.
const TABLE_COUNT: usize = 12;

/// A PeriodicWave turned into band-limited tables: table `r` holds the
/// partials up to `2048 >> r`, so a frequency uses the fullest table whose
/// highest partial stays below the Nyquist frequency.
#[derive(Debug)]
pub struct WaveTables {
    pub tables: Vec<Vec<f32>>,
}

impl WaveTables {
    /// From Fourier coefficients (`real` cosine terms, `imag` sine terms;
    /// index 0 ignored), normalized to a peak of 1 unless `normalize` is false.
    pub fn new(real: &[f32], imag: &[f32], normalize: bool) -> WaveTables {
        let len = real.len().max(imag.len());
        let n = TABLE_SIZE;
        let build = |limit: usize| -> Vec<f64> {
            let mut re = vec![0.0; n];
            let mut im = vec![0.0; n];
            // x(n) = sum a[k] cos(2πkn/N) + b[k] sin(2πkn/N): an inverse DFT of
            // X[k] = (a - i b)/2 and its mirror (a + i b)/2.
            for k in 1..len.min(limit + 1).min(n / 2) {
                let a = *real.get(k).unwrap_or(&0.0) as f64;
                let b = *imag.get(k).unwrap_or(&0.0) as f64;
                re[k] = a / 2.0;
                im[k] = -b / 2.0;
                re[n - k] = a / 2.0;
                im[n - k] = b / 2.0;
            }
            fft(&mut re, &mut im, true);
            re
        };
        let full = build(n / 2);
        let scale = if normalize {
            let peak = full.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            if peak > 0.0 { 1.0 / peak } else { 1.0 }
        } else {
            1.0
        };
        let tables = (0..TABLE_COUNT)
            .map(|r| {
                let t = if r == 0 { full.clone() } else { build(2048 >> r) };
                t.iter().map(|x| (x * scale) as f32).collect()
            })
            .collect();
        WaveTables { tables }
    }

    /// The table for a fundamental `freq` at sample rate `sr`, or `None`
    /// when even the fundamental is above the Nyquist frequency.
    pub fn table_for(&self, freq: f64, sr: f64) -> Option<&[f32]> {
        let f = freq.abs();
        if f == 0.0 {
            return Some(&self.tables[0]);
        }
        let partials = (sr / 2.0 / f).floor();
        if partials < 1.0 {
            return None;
        }
        for r in 0..TABLE_COUNT {
            if (2048 >> r) as f64 <= partials {
                return Some(&self.tables[r]);
            }
        }
        Some(&self.tables[TABLE_COUNT - 1])
    }
}

/// The built-in oscillator types' coefficients (spec "Oscillator
/// Coefficients"), `b[n]` for n < `len`.
pub fn builtin_coefficients(kind: &str, len: usize) -> Vec<f32> {
    let mut b = vec![0.0f32; len];
    for (n, x) in b.iter_mut().enumerate().skip(1) {
        let nf = n as f64;
        *x = match kind {
            "square" => (2.0 / (nf * PI) * (1.0 - if n % 2 == 0 { 1.0 } else { -1.0 })) as f32,
            "sawtooth" => ((if n % 2 == 1 { 1.0 } else { -1.0 }) * 2.0 / (nf * PI)) as f32,
            "triangle" => (8.0 * (nf * PI / 2.0).sin() / (PI * nf).powi(2)) as f32,
            _ => {
                if n == 1 {
                    1.0
                } else {
                    0.0
                }
            }
        };
    }
    b
}

/// Tables for the built-in types, made once per process.
pub fn builtin_tables(kind: &str) -> Arc<WaveTables> {
    use std::sync::OnceLock;
    static SQUARE: OnceLock<Arc<WaveTables>> = OnceLock::new();
    static SAW: OnceLock<Arc<WaveTables>> = OnceLock::new();
    static TRI: OnceLock<Arc<WaveTables>> = OnceLock::new();
    static SINE: OnceLock<Arc<WaveTables>> = OnceLock::new();
    let cell = match kind {
        "square" => &SQUARE,
        "sawtooth" => &SAW,
        "triangle" => &TRI,
        _ => &SINE,
    };
    cell.get_or_init(|| {
        let b = builtin_coefficients(kind, 2049);
        Arc::new(WaveTables::new(&vec![0.0; b.len()], &b, true))
    })
    .clone()
}

/// Normalized biquad coefficients `[b0, b1, b2, a1, a2]` (a0 = 1).
pub type Coefs = [f64; 5];

fn norm(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Coefs {
    let s = 1.0 / a0;
    [b0 * s, b1 * s, b2 * s, a1 * s, a2 * s]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BiquadType {
    Lowpass,
    Highpass,
    Bandpass,
    Lowshelf,
    Highshelf,
    Peaking,
    Notch,
    Allpass,
}

impl BiquadType {
    pub fn parse(s: &str) -> Option<BiquadType> {
        Some(match s {
            "lowpass" => BiquadType::Lowpass,
            "highpass" => BiquadType::Highpass,
            "bandpass" => BiquadType::Bandpass,
            "lowshelf" => BiquadType::Lowshelf,
            "highshelf" => BiquadType::Highshelf,
            "peaking" => BiquadType::Peaking,
            "notch" => BiquadType::Notch,
            "allpass" => BiquadType::Allpass,
            _ => return None,
        })
    }
}

/// The spec's biquad coefficients (BiquadFilterNode, "Filters
/// characteristics", from the Audio EQ Cookbook) for `f0` Hz, with the
/// limits at 0 Hz, the Nyquist frequency and Q = 0 taken as their limits.
pub fn biquad_coefs(kind: BiquadType, f0: f64, q: f64, gain: f64, sr: f64) -> Coefs {
    let nyquist = sr / 2.0;
    let freq = (f0 / nyquist).clamp(0.0, 1.0);
    let a = 10f64.powf(gain / 40.0);
    let w0 = PI * freq;
    let (sin, cos) = (w0.sin(), w0.cos());
    let unit = [1.0, 0.0, 0.0, 0.0, 0.0];
    let gain_only = |g: f64| [g, 0.0, 0.0, 0.0, 0.0];
    match kind {
        BiquadType::Lowpass => {
            if freq == 1.0 {
                return unit;
            }
            if freq == 0.0 {
                return gain_only(0.0);
            }
            let alpha = sin / (2.0 * 10f64.powf(q / 20.0));
            let beta = (1.0 - cos) / 2.0;
            norm(beta, 2.0 * beta, beta, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
        }
        BiquadType::Highpass => {
            if freq == 1.0 {
                return gain_only(0.0);
            }
            if freq == 0.0 {
                return unit;
            }
            let alpha = sin / (2.0 * 10f64.powf(q / 20.0));
            let beta = (1.0 + cos) / 2.0;
            norm(beta, -2.0 * beta, beta, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
        }
        BiquadType::Bandpass => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let alpha = sin / (2.0 * q);
                    norm(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
                } else {
                    unit
                }
            } else {
                gain_only(0.0)
            }
        }
        BiquadType::Lowshelf => {
            if freq == 1.0 {
                return gain_only(a * a);
            }
            if freq == 0.0 {
                return unit;
            }
            let alpha = 0.5 * sin * 2f64.sqrt();
            let k2 = 2.0 * a.sqrt() * alpha;
            let (ap1, am1) = (a + 1.0, a - 1.0);
            norm(a * (ap1 - am1 * cos + k2), 2.0 * a * (am1 - ap1 * cos), a * (ap1 - am1 * cos - k2), ap1 + am1 * cos + k2, -2.0 * (am1 + ap1 * cos), ap1 + am1 * cos - k2)
        }
        BiquadType::Highshelf => {
            if freq == 1.0 {
                return unit;
            }
            if freq == 0.0 {
                return gain_only(a * a);
            }
            let alpha = 0.5 * sin * 2f64.sqrt();
            let k2 = 2.0 * a.sqrt() * alpha;
            let (ap1, am1) = (a + 1.0, a - 1.0);
            norm(a * (ap1 + am1 * cos + k2), -2.0 * a * (am1 + ap1 * cos), a * (ap1 + am1 * cos - k2), ap1 - am1 * cos + k2, 2.0 * (am1 - ap1 * cos), ap1 - am1 * cos - k2)
        }
        BiquadType::Peaking => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let alpha = sin / (2.0 * q);
                    norm(1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a)
                } else {
                    gain_only(a * a)
                }
            } else {
                unit
            }
        }
        BiquadType::Notch => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let alpha = sin / (2.0 * q);
                    norm(1.0, -2.0 * cos, 1.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
                } else {
                    gain_only(0.0)
                }
            } else {
                unit
            }
        }
        BiquadType::Allpass => {
            if freq > 0.0 && freq < 1.0 {
                if q > 0.0 {
                    let alpha = sin / (2.0 * q);
                    norm(1.0 - alpha, -2.0 * cos, 1.0 + alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
                } else {
                    gain_only(-1.0)
                }
            } else {
                unit
            }
        }
    }
}

/// |H| and phase of a biquad at `freq` Hz.
pub fn biquad_response(c: &Coefs, freq: f64, sr: f64) -> (f64, f64) {
    let w = 2.0 * PI * freq / sr;
    // H(z) with z = e^{jw}: (b0 + b1 z^-1 + b2 z^-2) / (1 + a1 z^-1 + a2 z^-2)
    let (c1, s1, c2, s2) = (w.cos(), -w.sin(), (2.0 * w).cos(), -(2.0 * w).sin());
    let nr = c[0] + c[1] * c1 + c[2] * c2;
    let ni = c[1] * s1 + c[2] * s2;
    let dr = 1.0 + c[3] * c1 + c[4] * c2;
    let di = c[3] * s1 + c[4] * s2;
    let d = dr * dr + di * di;
    let hr = (nr * dr + ni * di) / d;
    let hi = (ni * dr - nr * di) / d;
    ((hr * hr + hi * hi).sqrt(), hi.atan2(hr))
}

/// Response of a general IIR filter (feedforward `b`, feedback `a`, a[0]
/// already 1) at `freq` Hz.
pub fn iir_response(b: &[f64], a: &[f64], freq: f64, sr: f64) -> (f64, f64) {
    let w = 2.0 * PI * freq / sr;
    let eval = |c: &[f64]| {
        let (mut re, mut im) = (0.0, 0.0);
        for (k, x) in c.iter().enumerate() {
            let ang = -w * k as f64;
            re += x * ang.cos();
            im += x * ang.sin();
        }
        (re, im)
    };
    let (nr, ni) = eval(b);
    let (dr, di) = eval(a);
    let d = dr * dr + di * di;
    let hr = (nr * dr + ni * di) / d;
    let hi = (ni * dr - nr * di) / d;
    ((hr * hr + hi * hi).sqrt(), hi.atan2(hr))
}

pub fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

pub fn linear_to_db(v: f64) -> f64 {
    if v == 0.0 { -1000.0 } else { 20.0 * v.log10() }
}

/// The compressor's static curve in decibels: the identity below the
/// threshold, a quadratic soft knee over `knee` dB, then a slope of
/// 1/ratio (continuous and differentiable throughout).
pub fn compress_db(x: f64, threshold: f64, knee: f64, ratio: f64) -> f64 {
    let slope = 1.0 / ratio;
    if x <= threshold {
        x
    } else if knee > 0.0 && x < threshold + knee {
        let d = x - threshold;
        x + (slope - 1.0) * d * d / (2.0 * knee)
    } else {
        let end = threshold + knee;
        let end_out = end + (slope - 1.0) * knee / 2.0;
        end_out + (x - end) * slope
    }
}

/// The compression curve on linear values.
pub fn compress_linear(x: f64, threshold: f64, knee: f64, ratio: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    db_to_linear(compress_db(linear_to_db(x), threshold, knee, ratio))
}

/// Makeup gain (linear): (1 / curve(1.0))^0.6.
pub fn makeup_gain(threshold: f64, knee: f64, ratio: f64) -> f64 {
    let full = compress_linear(1.0, threshold, knee, ratio);
    if full <= 0.0 { 1.0 } else { (1.0 / full).powf(0.6) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_round_trip() {
        let mut re: Vec<f64> = (0..16).map(|i| (i as f64 * 0.7).sin()).collect();
        let orig = re.clone();
        let mut im = vec![0.0; 16];
        fft(&mut re, &mut im, false);
        fft(&mut re, &mut im, true);
        for (a, b) in re.iter().zip(&orig) {
            assert!((a / 16.0 - b).abs() < 1e-9);
        }
    }

    #[test]
    fn sine_table_is_a_sine() {
        let t = WaveTables::new(&[0.0, 0.0], &[0.0, 1.0], true);
        for (i, x) in t.tables[0].iter().enumerate().step_by(97) {
            let want = (2.0 * PI * i as f64 / TABLE_SIZE as f64).sin();
            assert!((*x as f64 - want).abs() < 1e-6);
        }
    }

    #[test]
    fn compressor_curve_is_continuous() {
        let a = compress_db(-24.0 + 30.0 - 1e-9, -24.0, 30.0, 12.0);
        let b = compress_db(-24.0 + 30.0 + 1e-9, -24.0, 30.0, 12.0);
        assert!((a - b).abs() < 1e-6);
        assert!(makeup_gain(-24.0, 30.0, 12.0) > 1.0);
    }
}
