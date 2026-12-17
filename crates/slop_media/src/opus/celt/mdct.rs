//! Inverse MDCT for CELT (RFC 6716 4.3.7).
//!
//! The IMDCT of M coefficients gives 2M samples:
//!
//! ```text
//! y[n] = sum_k X[k] * cos(pi/M * (n + 1/2 + M/2) * (k + 1/2))
//! ```
//!
//! without scaling: the reference encoder's forward MDCT is scaled by 2/M
//! (its FFT divides by M/2), and with a power-complementary window the
//! pair then reconstructs the input exactly after overlap-add.
//! It is computed as a DCT-IV of size M, itself computed with a complex FFT
//! of size M/2 and pre/post twiddles. CELT sizes are 120 * 2^k, so the FFT
//! is a small mixed-radix (2, 3, 5) one.

use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    fn new(re: f32, im: f32) -> Complex {
        Complex { re, im }
    }
    fn mul(self, o: Complex) -> Complex {
        Complex::new(self.re * o.re - self.im * o.im, self.re * o.im + self.im * o.re)
    }
    fn add(self, o: Complex) -> Complex {
        Complex::new(self.re + o.re, self.im + o.im)
    }
}

/// `e^(-i * angle)`.
fn expi(angle: f64) -> Complex {
    Complex::new(angle.cos() as f32, -angle.sin() as f32)
}

/// A recursive mixed-radix decimation-in-time FFT plan.
struct Fft {
    n: usize,
    /// Radices, smallest first.
    factors: Vec<usize>,
    /// `e^(-2 pi i k / n)`.
    twiddles: Vec<Complex>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let mut factors = Vec::new();
        let mut rest = n;
        for p in [4usize, 2, 3, 5] {
            while rest % p == 0 && rest > 1 {
                factors.push(p);
                rest /= p;
            }
        }
        // Any other prime factor is handled by the generic butterfly.
        let mut p = 7;
        while rest > 1 {
            while rest % p == 0 {
                factors.push(p);
                rest /= p;
            }
            p += 2;
        }
        let twiddles = (0..n).map(|k| expi(2.0 * PI * k as f64 / n as f64)).collect();
        Fft { n, factors, twiddles }
    }

    /// Forward DFT: `out[k] = sum_j in[j] e^(-2 pi i jk/n)`.
    fn run(&self, input: &[Complex], out: &mut [Complex]) {
        self.rec(input, 1, out, self.n, 0);
    }

    fn rec(&self, input: &[Complex], stride: usize, out: &mut [Complex], n: usize, fi: usize) {
        if n == 1 {
            out[0] = input[0];
            return;
        }
        let p = self.factors[fi];
        let m = n / p;
        for q in 0..p {
            self.rec(&input[q * stride..], stride * p, &mut out[q * m..(q + 1) * m], m, fi + 1);
        }
        let step = self.n / n;
        let mut tmp = [Complex::default(); 8];
        let mut big;
        let tmp: &mut [Complex] = if p <= 8 {
            &mut tmp[..p]
        } else {
            big = vec![Complex::default(); p];
            &mut big[..]
        };
        for k in 0..m {
            for q in 0..p {
                tmp[q] = out[q * m + k].mul(self.twiddles[(q * k * step) % self.n]);
            }
            for r in 0..p {
                let mut s = tmp[0];
                for (q, t) in tmp.iter().enumerate().skip(1) {
                    // e^(-2 pi i qr/p)
                    s = s.add(t.mul(self.twiddles[((q * r) % p) * (self.n / p)]));
                }
                out[k + r * m] = s;
            }
        }
    }
}

/// An inverse MDCT of a fixed size.
pub struct Imdct {
    /// Number of coefficients (M).
    m: usize,
    fft: Fft,
    pre: Vec<Complex>,
    post: Vec<Complex>,
}

impl Imdct {
    /// Plan for `m` coefficients (`m` must be a multiple of 4).
    pub fn new(m: usize) -> Imdct {
        let h = m / 2;
        let pre = (0..h).map(|j| expi(PI * j as f64 / m as f64)).collect();
        let post = (0..h).map(|p| expi(PI * (p as f64 + 0.25) / m as f64)).collect();
        Imdct { m, fft: Fft::new(h), pre, post }
    }


    /// Computes the 2M output samples from `input[k * stride]`,
    /// `k` in `0..M`.
    pub fn inverse(&self, input: &[f32], stride: usize, out: &mut [f32]) {
        let m = self.m;
        let h = m / 2;
        // DCT-IV: u[n] = sum_k X[k] cos(pi/M (n + 1/2)(k + 1/2)), computed
        // from c[j] = X[2j] + i X[M-1-2j] (see the derivation in the
        // module tests).
        let x = |k: usize| input[k * stride];
        let t: Vec<Complex> =
            (0..h).map(|j| Complex::new(x(2 * j), x(m - 1 - 2 * j)).mul(self.pre[j])).collect();
        let mut s = vec![Complex::default(); h];
        self.fft.run(&t, &mut s);
        let mut u = vec![0f32; m];
        for p in 0..h {
            let v = s[p].mul(self.post[p]);
            u[2 * p] = v.re;
            u[m - 1 - 2 * p] = -v.im;
        }
        // Unfold the DCT-IV into the time-aliased 2M-sample output.
        for n in 0..2 * m {
            let v = if n < h {
                u[n + h]
            } else if n < 3 * h {
                -u[3 * h - 1 - n]
            } else {
                -u[n - 3 * h]
            };
            out[n] = v;
        }
    }
}

/// Direct O(M^2) IMDCT (the formula above), the reference for tests.
#[cfg(test)]
pub fn imdct_direct(input: &[f32], out: &mut [f32]) {
    let m = input.len();
    for (n, o) in out.iter_mut().enumerate().take(2 * m) {
        let mut acc = 0f64;
        for (k, &v) in input.iter().enumerate() {
            let a = PI / m as f64 * (n as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5);
            acc += v as f64 * a.cos();
        }
        *o = acc as f32;
    }
}

/// Direct forward MDCT of 2M windowed samples, scaled by 2/M so that it
/// inverts [`Imdct::inverse`] with a power-complementary window (the
/// scaling of the reference encoder). Used by the test encoder.
#[cfg(test)]
pub fn mdct_forward_direct(input: &[f32], out: &mut [f32]) {
    let m = out.len();
    for (k, o) in out.iter_mut().enumerate() {
        let mut acc = 0f64;
        for (n, &v) in input.iter().enumerate().take(2 * m) {
            let a = PI / m as f64 * (n as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5);
            acc += v as f64 * a.cos();
        }
        *o = (2.0 / m as f64 * acc) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_matches_dft() {
        for n in [1usize, 2, 3, 5, 6, 15, 60, 120] {
            let f = Fft::new(n);
            let input: Vec<Complex> =
                (0..n).map(|i| Complex::new((i as f32 * 0.7).sin(), (i as f32 * 1.3).cos())).collect();
            let mut out = vec![Complex::default(); n];
            f.run(&input, &mut out);
            for k in 0..n {
                let mut acc = (0f64, 0f64);
                for (j, v) in input.iter().enumerate() {
                    let a = -2.0 * PI * (j * k) as f64 / n as f64;
                    acc.0 += v.re as f64 * a.cos() - v.im as f64 * a.sin();
                    acc.1 += v.re as f64 * a.sin() + v.im as f64 * a.cos();
                }
                assert!((out[k].re as f64 - acc.0).abs() < 1e-3, "n={n} k={k}");
                assert!((out[k].im as f64 - acc.1).abs() < 1e-3, "n={n} k={k}");
            }
        }
    }

    #[test]
    fn imdct_matches_direct_reference() {
        for m in [120usize, 240, 480, 960] {
            let input: Vec<f32> = (0..m).map(|k| ((k * 37 % 101) as f32 - 50.0) / 7.0).collect();
            let mut fast = vec![0f32; 2 * m];
            let mut slow = vec![0f32; 2 * m];
            Imdct::new(m).inverse(&input, 1, &mut fast);
            imdct_direct(&input, &mut slow);
            let peak = slow.iter().fold(0f32, |a, &b| a.max(b.abs()));
            for (a, b) in fast.iter().zip(&slow) {
                assert!((a - b).abs() < 1e-4 * peak, "m={m}: {a} vs {b}");
            }
        }
    }

    #[test]
    fn imdct_reads_strided_input() {
        let m = 120;
        let stride = 4;
        let input: Vec<f32> = (0..m * stride).map(|k| (k as f32 * 0.11).sin()).collect();
        let picked: Vec<f32> = (0..m).map(|k| input[k * stride + 2]).collect();
        let mut a = vec![0f32; 2 * m];
        let mut b = vec![0f32; 2 * m];
        let plan = Imdct::new(m);
        plan.inverse(&input[2..], stride, &mut a);
        plan.inverse(&picked, 1, &mut b);
        assert_eq!(a, b);
    }

    #[test]
    fn tdac_reconstructs_with_sine_window() {
        // Forward then inverse with a power-complementary window and 50%
        // overlap-add gives back the input (time-domain alias
        // cancellation), which pins down the scaling convention.
        let m = 120;
        let win: Vec<f32> =
            (0..2 * m).map(|n| ((n as f64 + 0.5) * PI / (2 * m) as f64).sin() as f32).collect();
        let signal: Vec<f32> = (0..6 * m).map(|i| (i as f32 * 0.05).sin() * 1000.0).collect();
        let mut out = vec![0f32; 6 * m];
        let plan = Imdct::new(m);
        for f in 0..5 {
            let frame: Vec<f32> = (0..2 * m).map(|n| signal[f * m + n] * win[n]).collect();
            let mut coeffs = vec![0f32; m];
            mdct_forward_direct(&frame, &mut coeffs);
            let mut y = vec![0f32; 2 * m];
            plan.inverse(&coeffs, 1, &mut y);
            for n in 0..2 * m {
                out[f * m + n] += y[n] * win[n];
            }
        }
        for i in m..5 * m {
            assert!((out[i] - signal[i]).abs() < 0.05, "sample {i}: {} vs {}", out[i], signal[i]);
        }
    }
}
