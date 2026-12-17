//! Inverse MDCT (Vorbis I specification, section 4.3.7, which defers to the
//! standard modified discrete cosine transform).
//!
//! For a block of `n` samples the decoder has `n/2` spectral coefficients
//! `X[k]`, and the inverse transform is
//!
//! ```text
//! y[i] = sum_{k=0}^{n/2-1} X[k] * cos(2*pi/n * (i + 1/2 + n/4) * (k + 1/2))
//! ```
//!
//! with no normalising factor (the encoder's forward transform carries it).
//! This is the same transform, and scale, as the reference decoder.
//!
//! The fast path rewrites the IMDCT as a DCT-IV of size `m = n/2`, unfolded
//! by its symmetries, and computes the DCT-IV with one complex FFT of size
//! `n/4`:
//!
//! * `u[m'] = sum_k X[k] cos(pi/m (m' + 1/2)(k + 1/2))` (DCT-IV); then
//!   `y[i] = u[i + m/2]`, using `u[2m-1-j] = -u[j]` and `u[j+2m] = -u[j]` for
//!   indices outside `0..m`;
//! * pairing even and reversed odd inputs as `z[p] = X[2p] + i X[m-1-2p]`,
//!   multiplying by `exp(-i pi (p + 1/8) / m)` before and after an FFT of
//!   size `m/2` yields `t[p]` with `u[2p] = Re t[p]` and
//!   `u[m-1-2p] = -Im t[p]`.

use std::f64::consts::PI;

/// Precomputed tables for one block size.
pub(crate) struct Imdct {
    n: usize,
    /// `exp(-i pi (p + 1/8) / m)` for `p` in `0..n/4`, as (re, im).
    twiddle: Vec<(f64, f64)>,
    /// FFT roots `exp(-2 pi i k / (n/4))` for `k` in `0..n/8`.
    roots: Vec<(f64, f64)>,
    /// Bit-reversal permutation for the FFT of size `n/4`.
    bitrev: Vec<usize>,
}

impl Imdct {
    /// Tables for blocks of `n` samples; `n` is a power of two of at least 8
    /// (Vorbis block sizes are 64 to 8192).
    pub(crate) fn new(n: usize) -> Imdct {
        let m = n / 2;
        let q = n / 4;
        let twiddle = (0..q)
            .map(|p| {
                let a = PI * (p as f64 + 0.125) / m as f64;
                (a.cos(), -a.sin())
            })
            .collect();
        let roots = (0..q / 2)
            .map(|k| {
                let a = 2.0 * PI * k as f64 / q as f64;
                (a.cos(), -a.sin())
            })
            .collect();
        let bits = q.trailing_zeros();
        let bitrev = (0..q)
            .map(|i| if bits == 0 { 0 } else { i.reverse_bits() >> (usize::BITS - bits) })
            .collect();
        Imdct {
            n,
            twiddle,
            roots,
            bitrev,
        }
    }

    /// Inverse transform `input` (`n/2` coefficients) into `output` (`n`
    /// samples).
    pub(crate) fn inverse(&self, input: &[f32], output: &mut [f32]) {
        let n = self.n;
        let m = n / 2;
        let q = n / 4;
        debug_assert!(input.len() >= m && output.len() >= n);

        let mut z: Vec<(f64, f64)> = (0..q)
            .map(|p| {
                let x = (input[2 * p] as f64, input[m - 1 - 2 * p] as f64);
                mul(x, self.twiddle[p])
            })
            .collect();
        self.fft(&mut z);

        let mut u = vec![0.0f64; m];
        for p in 0..q {
            let t = mul(z[p], self.twiddle[p]);
            u[2 * p] = t.0;
            u[m - 1 - 2 * p] = -t.1;
        }

        for (i, out) in output.iter_mut().take(n).enumerate() {
            let j = i + m / 2;
            let v = if j < m {
                u[j]
            } else if j < 2 * m {
                -u[2 * m - 1 - j]
            } else {
                -u[j - 2 * m]
            };
            *out = v as f32;
        }
    }

    /// In-place iterative radix-2 FFT (forward, `exp(-2 pi i jk / N)`).
    fn fft(&self, z: &mut [(f64, f64)]) {
        let size = z.len();
        for i in 0..size {
            let j = self.bitrev[i];
            if j > i {
                z.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= size {
            let half = len / 2;
            let step = size / len;
            for start in (0..size).step_by(len) {
                for k in 0..half {
                    let w = self.roots[k * step];
                    let a = z[start + k];
                    let b = mul(z[start + k + half], w);
                    z[start + k] = (a.0 + b.0, a.1 + b.1);
                    z[start + k + half] = (a.0 - b.0, a.1 - b.1);
                }
            }
            len *= 2;
        }
    }
}

fn mul(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 * b.0 - a.1 * b.1, a.0 * b.1 + a.1 * b.0)
}

/// The inverse MDCT straight from its definition, O(n^2). A test reference.
#[cfg(test)]
pub(crate) fn imdct_direct(input: &[f32], n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| {
            input[..n / 2]
                .iter()
                .enumerate()
                .map(|(k, &x)| {
                    x as f64
                        * (2.0 * PI / n as f64
                            * (i as f64 + 0.5 + n as f64 / 4.0)
                            * (k as f64 + 0.5))
                            .cos()
                })
                .sum()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random values in [-1, 1).
    fn noise(len: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1 << 23) as f32 - 1.0
            })
            .collect()
    }

    #[test]
    fn fast_matches_direct() {
        for (n, seed) in [(8, 1), (16, 2), (64, 3), (256, 4), (2048, 5)] {
            let input = noise(n / 2, seed);
            let want = imdct_direct(&input, n);
            let mut got = vec![0.0f32; n];
            Imdct::new(n).inverse(&input, &mut got);
            let peak = want.iter().fold(0.0f64, |a, &b| a.max(b.abs()));
            for i in 0..n {
                assert!(
                    (got[i] as f64 - want[i]).abs() < 1e-5 * peak.max(1.0),
                    "n={n} i={i}: {} vs {}",
                    got[i],
                    want[i]
                );
            }
        }
    }

    #[test]
    fn single_coefficient_is_a_cosine() {
        let n = 64;
        let mut input = vec![0.0f32; n / 2];
        input[3] = 1.0;
        let mut got = vec![0.0f32; n];
        Imdct::new(n).inverse(&input, &mut got);
        for (i, &g) in got.iter().enumerate() {
            let want = (2.0 * PI / n as f64 * (i as f64 + 0.5 + 16.0) * 3.5).cos();
            assert!((g as f64 - want).abs() < 1e-6);
        }
    }

    #[test]
    fn time_domain_aliasing_symmetries() {
        // The IMDCT output is odd-symmetric in its first half and
        // even-symmetric in its second half: the aliasing that overlap-add
        // cancels (TDAC).
        let n = 128;
        let input = noise(n / 2, 9);
        let mut y = vec![0.0f32; n];
        Imdct::new(n).inverse(&input, &mut y);
        for i in 0..n / 4 {
            assert!((y[i] + y[n / 2 - 1 - i]).abs() < 1e-4);
            assert!((y[n / 2 + i] - y[n - 1 - i]).abs() < 1e-4);
        }
    }
}
