//! The inverse transforms (7.13.2 and 7.13.3): DCT 4 to 64, ADST 4 to 16,
//! identity, and the Walsh-Hadamard transform of lossless blocks, written as
//! the specification's sequences of butterflies so that rounding is exact.

use super::decode::{H_ADST, H_DCT, H_FLIPADST, V_ADST, V_DCT, V_FLIPADST};
use super::tables::{COS128_LOOKUP, TRANSFORM_ROW_SHIFT, TX_HEIGHT_LOG2, TX_WIDTH_LOG2};

#[inline]
fn round2(x: i64, n: u32) -> i64 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

#[inline]
fn cos128(angle: i32) -> i64 {
    let a = (angle & 255) as usize;
    i64::from(match a {
        0..=64 => COS128_LOOKUP[a] as i32,
        65..=128 => -(COS128_LOOKUP[128 - a] as i32),
        129..=192 => -(COS128_LOOKUP[a - 128] as i32),
        _ => COS128_LOOKUP[256 - a] as i32,
    })
}

#[inline]
fn sin128(angle: i32) -> i64 {
    cos128(angle - 64)
}

struct T {
    t: [i32; 64],
    lo: i32,
    hi: i32,
}

impl T {
    /// B( a, b, angle, flip ).
    #[inline]
    fn b(&mut self, a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (i64::from(self.t[a]), i64::from(self.t[b]));
        let (c, s) = (cos128(angle), sin128(angle));
        let x = ta * c - tb * s;
        let y = ta * s + tb * c;
        let (x, y) = (round2(x, 12) as i32, round2(y, 12) as i32);
        if flip {
            self.t[a] = y;
            self.t[b] = x;
        } else {
            self.t[a] = x;
            self.t[b] = y;
        }
    }

    /// H( a, b, flip ).
    #[inline]
    fn h(&mut self, a: usize, b: usize, flip: bool) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (self.t[a], self.t[b]);
        self.t[a] = x.saturating_add(y).clamp(self.lo, self.hi);
        self.t[b] = x.saturating_sub(y).clamp(self.lo, self.hi);
    }

    fn set_range(&mut self, r: u32) {
        self.lo = -(1 << (r - 1));
        self.hi = (1 << (r - 1)) - 1;
    }
}

fn brev(bits: u32, x: usize) -> usize {
    let mut t = 0;
    for i in 0..bits {
        let bit = (x >> i) & 1;
        t += bit << (bits - 1 - i);
    }
    t
}

/// The inverse DCT (7.13.2.3) of length 1 << n.
fn idct(t: &mut T, n: u32) {
    let n0 = 1usize << n;
    let copy = t.t;
    for i in 0..n0 {
        t.t[i] = copy[brev(n, i)];
    }
    let bv = |bits: u32, x: usize| brev(bits, x) as i32;
    if n == 6 {
        for i in 0..16 {
            t.b(32 + i, 63 - i, 63 - 4 * bv(4, i), false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            t.b(16 + i, 31 - i, 6 + (bv(3, 7 - i) << 3), false);
        }
    }
    if n == 6 {
        for i in 0..16 {
            t.h(32 + i * 2, 33 + i * 2, i & 1 != 0);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            t.b(8 + i, 15 - i, 12 + (bv(2, 3 - i) << 4), false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            t.h(16 + 2 * i, 17 + 2 * i, i & 1 != 0);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..2 {
                t.b(62 - i * 4 - j, 33 + i * 4 + j, 60 - 16 * bv(2, i) + 64 * j as i32, true);
            }
        }
    }
    if n >= 3 {
        for i in 0..2 {
            t.b(4 + i, 7 - i, 56 - 32 * i as i32, false);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            t.h(8 + 2 * i, 9 + 2 * i, i & 1 != 0);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..2 {
                t.b(30 - 4 * i - j, 17 + 4 * i + j, 24 + ((j as i32) << 6) + ((1 - i as i32) << 5), true);
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            for j in 0..2 {
                t.h(32 + i * 4 + j, 35 + i * 4 - j, i & 1 != 0);
            }
        }
    }
    for i in 0..2 {
        t.b(2 * i, 2 * i + 1, 32 + 16 * i as i32, i == 0);
    }
    if n >= 3 {
        for i in 0..2 {
            t.h(4 + 2 * i, 5 + 2 * i, i != 0);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            t.b(14 - i, 9 + i, 48 + 64 * i as i32, true);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            for j in 0..2 {
                t.h(16 + 4 * i + j, 19 + 4 * i - j, i & 1 != 0);
            }
        }
    }
    if n == 6 {
        for i in 0..2 {
            for j in 0..4 {
                t.b(61 - i * 8 - j, 34 + i * 8 + j, 56 - i as i32 * 32 + (j as i32 >> 1) * 64, true);
            }
        }
    }
    for i in 0..2 {
        t.h(i, 3 - i, false);
    }
    if n >= 3 {
        t.b(6, 5, 32, true);
    }
    if n >= 4 {
        for i in 0..2 {
            for j in 0..2 {
                t.h(8 + 4 * i + j, 11 + 4 * i - j, i != 0);
            }
        }
    }
    if n >= 5 {
        for i in 0..4 {
            t.b(29 - i, 18 + i, 48 + (i as i32 >> 1) * 64, true);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..4 {
                t.h(32 + 8 * i + j, 39 + 8 * i - j, i & 1 != 0);
            }
        }
    }
    if n >= 3 {
        for i in 0..4 {
            t.h(i, 7 - i, false);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            t.b(13 - i, 10 + i, 32, true);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..4 {
                t.h(16 + i * 8 + j, 23 + i * 8 - j, i != 0);
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            t.b(59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
        }
    }
    if n >= 4 {
        for i in 0..8 {
            t.h(i, 15 - i, false);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            t.b(27 - i, 20 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..8 {
            t.h(32 + i, 47 - i, false);
            t.h(48 + i, 63 - i, true);
        }
    }
    if n >= 5 {
        for i in 0..16 {
            t.h(i, 31 - i, false);
        }
    }
    if n == 6 {
        for i in 0..8 {
            t.b(55 - i, 40 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..32 {
            t.h(i, 63 - i, false);
        }
    }
}

fn adst_in_permute(t: &mut T, n: u32) {
    let n0 = 1usize << n;
    let copy = t.t;
    for i in 0..n0 {
        let idx = if i & 1 != 0 { i - 1 } else { n0 - i - 1 };
        t.t[i] = copy[idx];
    }
}

fn adst_out_permute(t: &mut T, n: u32) {
    let n0 = 1usize << n;
    let copy = t.t;
    for i in 0..n0 {
        let a = (i >> 3) & 1;
        let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
        let c = ((i >> 1) & 1) ^ ((i >> 2) & 1);
        let d = (i & 1) ^ ((i >> 1) & 1);
        let idx = ((d << 3) | (c << 2) | (b << 1) | a) >> (4 - n);
        t.t[i] = if i & 1 != 0 { copy[idx].wrapping_neg() } else { copy[idx] };
    }
}

fn adst4(t: &mut T) {
    const S1: i64 = 1321;
    const S2: i64 = 2482;
    const S3: i64 = 3344;
    const S4: i64 = 3803;
    let (t0, t1, t2, t3) = (i64::from(t.t[0]), i64::from(t.t[1]), i64::from(t.t[2]), i64::from(t.t[3]));
    let mut s0 = S1 * t0;
    let mut s1 = S2 * t0;
    let mut s2 = S3 * t1;
    let mut s3 = S4 * t2;
    let s4 = S1 * t2;
    let s5 = S2 * t3;
    let s6 = S4 * t3;
    let a7 = t0 - t2;
    let b7 = a7 + t3;
    s0 += s3;
    s1 -= s4;
    s3 = s2;
    s2 = S3 * b7;
    s0 += s5;
    s1 -= s6;
    let x0 = s0 + s3;
    let x1 = s1 + s3;
    let x2 = s2;
    let x3 = s0 + s1 - s3;
    t.t[0] = round2(x0, 12) as i32;
    t.t[1] = round2(x1, 12) as i32;
    t.t[2] = round2(x2, 12) as i32;
    t.t[3] = round2(x3, 12) as i32;
}

fn adst8(t: &mut T) {
    adst_in_permute(t, 3);
    for i in 0..4 {
        t.b(2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
    }
    for i in 0..4 {
        t.h(i, 4 + i, false);
    }
    for i in 0..2 {
        t.b(4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
    }
    for i in 0..2 {
        for j in 0..2 {
            t.h(4 * j + i, 2 + 4 * j + i, false);
        }
    }
    for i in 0..2 {
        t.b(2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_permute(t, 3);
}

fn adst16(t: &mut T) {
    adst_in_permute(t, 4);
    for i in 0..8 {
        t.b(2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
    }
    for i in 0..8 {
        t.h(i, 8 + i, false);
    }
    for i in 0..2 {
        t.b(8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
        t.b(13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
    }
    for i in 0..4 {
        for j in 0..2 {
            t.h(8 * j + i, 4 + 8 * j + i, false);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            t.b(4 + 8 * j + 3 * i, 5 + 8 * j + i, 48 - 32 * i as i32, true);
        }
    }
    for i in 0..2 {
        for j in 0..4 {
            t.h(4 * j + i, 2 + 4 * j + i, false);
        }
    }
    for i in 0..4 {
        t.b(2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_permute(t, 4);
}

fn identity(t: &mut T, n: u32) {
    let n0 = 1usize << n;
    for v in &mut t.t[..n0] {
        let x = i64::from(*v);
        *v = match n {
            2 => round2(x * 5793, 12),
            3 => x * 2,
            4 => round2(x * 11586, 12),
            _ => x * 4,
        }
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    }
}

fn wht(t: &mut T, shift: u32) {
    let mut a = t.t[0] >> shift;
    let mut c = t.t[1] >> shift;
    let mut d = t.t[2] >> shift;
    let mut b = t.t[3] >> shift;
    a = a.wrapping_add(c);
    d = d.wrapping_sub(b);
    let e = a.wrapping_sub(d) >> 1;
    b = e.wrapping_sub(b);
    c = e.wrapping_sub(c);
    a = a.wrapping_sub(b);
    d = d.wrapping_add(c);
    t.t[0] = a;
    t.t[1] = b;
    t.t[2] = c;
    t.t[3] = d;
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Dct,
    Adst,
    Identity,
}

fn run(t: &mut T, kind: Kind, n: u32) {
    match kind {
        Kind::Dct => idct(t, n),
        Kind::Adst => match n {
            2 => adst4(t),
            3 => adst8(t),
            _ => adst16(t),
        },
        Kind::Identity => identity(t, n),
    }
}

/// The 2D inverse transform (7.13.3). `coefs` holds the dequantised
/// coefficients, `stride` (Min(32, w)) to a row; `residual` receives w x h
/// values, row by row.
pub(crate) fn inverse_transform_2d(
    coefs: &[i32],
    stride: usize,
    tx_sz: u8,
    tx_type: u8,
    lossless: bool,
    bit_depth: u32,
    residual: &mut [i32],
) {
    let log2w = u32::from(TX_WIDTH_LOG2[tx_sz as usize]);
    let log2h = u32::from(TX_HEIGHT_LOG2[tx_sz as usize]);
    let w = 1usize << log2w;
    let h = 1usize << log2h;
    let row_shift = if lossless { 0 } else { u32::from(TRANSFORM_ROW_SHIFT[tx_sz as usize]) };
    let col_shift = if lossless { 0 } else { 4 };
    let row_range = bit_depth + 8;
    let col_range = (bit_depth + 6).max(16);
    // Row kind: by the horizontal (second) half of the type name.
    let row_kind = match tx_type {
        0 | 1 | 4 | H_DCT => Kind::Dct,
        2 | 3 | 5 | 6 | 7 | 8 | H_ADST | H_FLIPADST => Kind::Adst,
        _ => Kind::Identity,
    };
    let col_kind = match tx_type {
        0 | 2 | 5 | V_DCT => Kind::Dct,
        1 | 3 | 4 | 6 | 7 | 8 | V_ADST | V_FLIPADST => Kind::Adst,
        _ => Kind::Identity,
    };
    let mut t = T { t: [0; 64], lo: 0, hi: 0 };
    let col_lo = -(1i32 << (col_range - 1));
    let col_hi = (1i32 << (col_range - 1)) - 1;
    let rect = log2w.abs_diff(log2h) == 1;
    let rows_with_data = h.min(32);
    for i in 0..h {
        let out = &mut residual[i * w..(i + 1) * w];
        if i >= rows_with_data || coefs[i * stride..i * stride + w.min(32)].iter().all(|&c| c == 0) {
            out.fill(0);
            continue;
        }
        t.set_range(row_range);
        t.t[..w].fill(0);
        for j in 0..w.min(32) {
            let v = coefs[i * stride + j];
            t.t[j] = if rect { round2(i64::from(v) * 2896, 12) as i32 } else { v };
        }
        if lossless {
            wht(&mut t, 2);
        } else {
            run(&mut t, row_kind, log2w);
        }
        for j in 0..w {
            out[j] = (round2(i64::from(t.t[j]), row_shift) as i32).clamp(col_lo, col_hi);
        }
    }
    t.set_range(col_range);
    for j in 0..w {
        for i in 0..h {
            t.t[i] = residual[i * w + j];
        }
        if lossless {
            wht(&mut t, 0);
        } else {
            run(&mut t, col_kind, log2h);
        }
        for i in 0..h {
            residual[i * w + j] = round2(i64::from(t.t[i]), col_shift) as i32;
        }
    }
}
