//! Pyramid vector quantisation (RFC 6716 4.3.4): the codebook of integer
//! vectors with N components whose absolute values sum to K, its
//! enumeration ("CWRS", 4.3.4.2), and the spreading rotation (4.3.4.3).

use crate::opus::range::RangeDecoder;

/// Spreading strengths (RFC 6716 4.3.4.3).
pub const SPREAD_NONE: usize = 0;
#[allow(dead_code)] // never named by the decoder: only decoded as a number
pub const SPREAD_LIGHT: usize = 1;
pub const SPREAD_NORMAL: usize = 2;
pub const SPREAD_AGGRESSIVE: usize = 3;

/// `V(n, k)` for `k` in `0..=kmax`: the number of PVQ codewords with `n`
/// dimensions and `k` pulses, saturating at `u64::MAX`.
///
/// Uses `V(n,k) = V(n-1,k) + V(n,k-1) + V(n-1,k-1)` with `V(0,0) = 1`,
/// `V(0,k>0) = 0` (RFC 6716 4.3.4.2).
pub fn pvq_v_row(n: usize, kmax: usize) -> Vec<u64> {
    let mut row = vec![0u64; kmax + 1];
    row[0] = 1;
    for _ in 0..n {
        // In place: new[k] = old[k] + new[k-1] + old[k-1].
        let mut prev_old = row[0];
        for k in 1..=kmax {
            let old = row[k];
            row[k] = old.saturating_add(row[k - 1]).saturating_add(prev_old);
            prev_old = old;
        }
    }
    row
}

/// A table of `V(m, k)` for `m` in `0..=n` and `k` in `0..=kmax`.
struct VTable {
    kmax: usize,
    v: Vec<u64>,
}

impl VTable {
    fn new(n: usize, kmax: usize) -> VTable {
        let mut v = vec![0u64; (n + 1) * (kmax + 1)];
        v[0] = 1;
        for m in 1..=n {
            v[m * (kmax + 1)] = 1;
            for k in 1..=kmax {
                let a = v[(m - 1) * (kmax + 1) + k];
                let b = v[m * (kmax + 1) + k - 1];
                let c = v[(m - 1) * (kmax + 1) + k - 1];
                v[m * (kmax + 1) + k] = a.saturating_add(b).saturating_add(c);
            }
        }
        VTable { kmax, v }
    }
    fn get(&self, m: usize, k: usize) -> u64 {
        self.v[m * (self.kmax + 1) + k]
    }
}

/// Turns a codeword index into a vector (RFC 6716 4.3.4.2): for each
/// position, first the sign, then the magnitude, by counting how many
/// codewords precede it. Returns the sum of squares of the vector.
pub fn cwrs_decode(index: u64, n: usize, k: usize, y: &mut [i32]) -> u32 {
    let t = VTable::new(n, k);
    let mut i = index;
    let mut k = k;
    let mut yy = 0u32;
    for (j, out) in y.iter_mut().enumerate().take(n) {
        let rest = n - j - 1;
        // Codewords with a non-negative value here.
        let mut p = (t.get(rest, k) + t.get(rest + 1, k)) / 2;
        let negative = i >= p;
        if negative {
            i -= p;
        }
        let k0 = k;
        p -= t.get(rest, k);
        while p > i && k > 0 {
            k -= 1;
            p -= t.get(rest, k);
        }
        i = i.saturating_sub(p);
        let mag = (k0 - k) as i32;
        *out = if negative { -mag } else { mag };
        yy += (mag * mag) as u32;
    }
    yy
}

/// The inverse of `cwrs_decode` (used by the test encoder and the tests).
#[cfg(test)]
pub fn cwrs_encode(y: &[i32]) -> u64 {
    let n = y.len();
    let ktot: usize = y.iter().map(|v| v.unsigned_abs() as usize).sum();
    let t = VTable::new(n, ktot);
    let mut index = 0u64;
    let mut k = ktot;
    for (j, &v) in y.iter().enumerate() {
        let rest = n - j - 1;
        let half = (t.get(rest, k) + t.get(rest + 1, k)) / 2;
        if v < 0 {
            index += half;
        }
        let kf = k - v.unsigned_abs() as usize;
        // The decoder subtracts V(rest, t) for t from k down to kf.
        let mut p = half;
        for kk in kf..=k {
            p -= t.get(rest, kk);
        }
        index += p;
        k = kf;
    }
    index
}

/// Decodes K pulses in N dimensions (`decode_pulses`).
pub fn decode_pulses(y: &mut [i32], n: usize, k: usize, dec: &mut RangeDecoder) -> u32 {
    let v = pvq_v_row(n, k)[k];
    // Allocation guarantees V(N,K) < 2^32; clamp anyway for safety.
    let ft = v.min(u32::MAX as u64) as u32;
    let index = dec.dec_uint(ft) as u64;
    cwrs_decode(index, n, k, y)
}

/// One pass of the spreading rotation over pairs `stride` apart.
fn exp_rotation1(x: &mut [f32], len: usize, stride: usize, c: f32, s: f32) {
    if len <= stride {
        return;
    }
    let ms = -s;
    for i in 0..len - stride {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 + ms * x2;
    }
    if len < 2 * stride + 1 {
        return;
    }
    let mut i = len - 2 * stride - 1;
    loop {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 + ms * x2;
        if i == 0 {
            break;
        }
        i -= 1;
    }
}

/// Spreading rotation (RFC 6716 4.3.4.3): a series of 2-D rotations that
/// spreads the energy of sparse PVQ vectors over the band. `dir` is +1 in
/// the encoder and -1 in the decoder; `stride` is the number of short
/// blocks.
pub fn exp_rotation(x: &mut [f32], len: usize, dir: i32, stride: usize, k: usize, spread: usize) {
    const SPREAD_FACTOR: [usize; 3] = [15, 10, 5];
    if 2 * k >= len || spread == SPREAD_NONE {
        return;
    }
    let factor = SPREAD_FACTOR[spread - 1];
    let gain = len as f32 / (len + factor * k) as f32;
    let theta = 0.5 * gain * gain;
    let c = (0.5 * std::f32::consts::PI * theta).cos();
    let s = (0.5 * std::f32::consts::PI * (1.0 - theta)).cos();
    let mut stride2 = 0;
    if len >= 8 * stride {
        stride2 = 1;
        // sqrt(len/stride) with rounding.
        while (stride2 * stride2 + stride2) * stride + (stride >> 2) < len {
            stride2 += 1;
        }
    }
    let l = len / stride;
    for i in 0..stride {
        let xs = &mut x[i * l..(i + 1) * l];
        if dir < 0 {
            if stride2 != 0 {
                exp_rotation1(xs, l, stride2, s, c);
            }
            exp_rotation1(xs, l, 1, c, s);
        } else {
            exp_rotation1(xs, l, 1, c, -s);
            if stride2 != 0 {
                exp_rotation1(xs, l, stride2, s, -c);
            }
        }
    }
}

/// Scales the integer pulse vector to norm `gain` (`normalise_residual`).
pub fn normalise_residual(iy: &[i32], x: &mut [f32], ryy: u32, gain: f32) {
    let g = gain / (ryy.max(1) as f32).sqrt();
    for (o, &v) in x.iter_mut().zip(iy) {
        *o = g * v as f32;
    }
}

/// Which of the `b` short blocks received at least one pulse
/// (`extract_collapse_mask`), used by anti-collapse.
pub fn extract_collapse_mask(iy: &[i32], n: usize, b: usize) -> u32 {
    if b <= 1 {
        return 1;
    }
    let n0 = n / b;
    let mut mask = 0;
    for i in 0..b {
        if iy[i * n0..(i + 1) * n0].iter().any(|&v| v != 0) {
            mask |= 1 << i;
        }
    }
    mask
}

/// Decodes a band shape (`alg_unquant`): pulses, normalisation, inverse
/// spreading. Returns the collapse mask.
pub fn alg_unquant(
    x: &mut [f32],
    n: usize,
    k: usize,
    spread: usize,
    b: usize,
    dec: &mut RangeDecoder,
    gain: f32,
) -> u32 {
    let mut iy = vec![0i32; n];
    let ryy = decode_pulses(&mut iy, n, k, dec);
    normalise_residual(&iy, &mut x[..n], ryy, gain);
    exp_rotation(x, n, -1, b, k, spread);
    extract_collapse_mask(&iy, n, b)
}

/// Rescales `x` to norm `gain` (`renormalise_vector`).
pub fn renormalise_vector(x: &mut [f32], gain: f32) {
    let e: f32 = 1e-15 + x.iter().map(|v| v * v).sum::<f32>();
    let g = gain / e.sqrt();
    for v in x.iter_mut() {
        *v *= g;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codebook_sizes() {
        // V(N,1) = 2N, V(1,K) = 2, V(2,K) = 4K, V(N,2) = 2N^2... (2N(N)
        // ... checked against direct enumeration below.
        assert_eq!(pvq_v_row(5, 1)[1], 10);
        assert_eq!(pvq_v_row(1, 7)[7], 2);
        assert_eq!(pvq_v_row(2, 9)[9], 36);
        assert_eq!(pvq_v_row(3, 2)[2], 18);
        // The boundary used by the reference `fits_in32`: V(1476,3) fits
        // in 32 bits, V(1477,3) does not.
        assert!(pvq_v_row(1476, 3)[3] <= u32::MAX as u64);
        assert!(pvq_v_row(1477, 3)[3] > u32::MAX as u64);
    }

    /// Enumerates all integer vectors of length n with L1 norm k.
    fn enumerate(n: usize, k: usize) -> Vec<Vec<i32>> {
        if n == 0 {
            return if k == 0 { vec![vec![]] } else { vec![] };
        }
        let mut out = Vec::new();
        for a in -(k as i32)..=k as i32 {
            for mut rest in enumerate(n - 1, k - a.unsigned_abs() as usize) {
                rest.insert(0, a);
                out.push(rest);
            }
        }
        out
    }

    #[test]
    fn codebook_is_a_bijection() {
        for n in 2..=5 {
            for k in 1..=5 {
                let all = enumerate(n, k);
                let v = pvq_v_row(n, k)[k];
                assert_eq!(all.len() as u64, v, "V({n},{k})");
                let mut seen = vec![false; v as usize];
                for vec in &all {
                    let idx = cwrs_encode(vec);
                    assert!(idx < v);
                    assert!(!seen[idx as usize], "duplicate index");
                    seen[idx as usize] = true;
                    let mut y = vec![0; n];
                    let yy = cwrs_decode(idx, n, k, &mut y);
                    assert_eq!(&y, vec);
                    assert_eq!(yy, vec.iter().map(|v| (v * v) as u32).sum::<u32>());
                }
            }
        }
    }

    #[test]
    fn large_codebooks_round_trip() {
        // Dimensions and pulse counts as used by real bands.
        let cases: [(usize, usize); 4] = [(16, 10), (40, 6), (8, 48), (2, 128)];
        for (n, k) in cases {
            let v = pvq_v_row(n, k)[k];
            for t in 0..50u64 {
                let idx = t.wrapping_mul(0x9E37_79B9_7F4A_7C15u64).wrapping_add(t * t) % v;
                let mut y = vec![0; n];
                cwrs_decode(idx, n, k, &mut y);
                assert_eq!(y.iter().map(|v| v.unsigned_abs() as usize).sum::<usize>(), k);
                assert_eq!(cwrs_encode(&y), idx);
            }
        }
    }

    #[test]
    fn rotation_is_orthogonal_and_inverts() {
        for &(len, stride, k, spread) in
            &[(16usize, 1usize, 2usize, SPREAD_NORMAL), (64, 4, 3, SPREAD_LIGHT), (96, 1, 5, SPREAD_AGGRESSIVE)]
        {
            let orig: Vec<f32> = (0..len).map(|i| ((i * 7 % 11) as f32 - 5.0) / 3.0).collect();
            let mut x = orig.clone();
            exp_rotation(&mut x, len, 1, stride, k, spread);
            let e0: f32 = orig.iter().map(|v| v * v).sum();
            let e1: f32 = x.iter().map(|v| v * v).sum();
            assert!((e0 - e1).abs() < 1e-3 * e0, "energy preserved");
            assert!(x.iter().zip(&orig).any(|(a, b)| (a - b).abs() > 1e-3), "rotation did something");
            exp_rotation(&mut x, len, -1, stride, k, spread);
            for (a, b) in x.iter().zip(&orig) {
                assert!((a - b).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn collapse_mask() {
        let iy = [0, 0, 1, 0, 0, 0, -2, 0];
        assert_eq!(extract_collapse_mask(&iy, 8, 4), 0b1010);
        assert_eq!(extract_collapse_mask(&iy, 8, 1), 1);
    }
}
