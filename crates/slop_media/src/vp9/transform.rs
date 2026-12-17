//! Inverse transforms (VP9 specification section 8.7) and the
//! reconstruction step that adds the residual to the prediction (also section 8.7).
//!
//! The specification defines the DCT and ADST as butterfly networks with a
//! rounding step after every multiplication by a 14-bit constant; the
//! result must be bit exact, so the code below follows the same structure
//! operation by operation. Intermediate values are kept to 16 bits the way
//! the 8-bit reference decoder stores them (`WRAPLOW`); for conformant
//! streams this never changes a value, and for corrupt ones it keeps the
//! arithmetic bounded instead of overflowing.
//!
//! The N-point inverse DCT is built recursively: its even-indexed inputs go
//! through the N/2-point inverse DCT, its odd inputs through an "odd half"
//! network specific to N, and the two halves are combined with a final
//! butterfly. This is exactly how the specification's butterfly sequence
//! decomposes.

use super::tables::{COSPI, SINPI_9};

/// Transform types (`TxType`): the first word is the vertical (column)
/// transform, the second the horizontal (row) one.
pub(crate) const DCT_DCT: u8 = 0;
pub(crate) const ADST_DCT: u8 = 1;
pub(crate) const DCT_ADST: u8 = 2;
pub(crate) const ADST_ADST: u8 = 3;

/// Keeps the low 16 bits, sign extended (`WRAPLOW`).
#[inline]
fn wrap(x: i64) -> i64 {
    i64::from(x as i16)
}

/// Multiplication result rounded back by the 14 fractional bits of the
/// cosine constants (`Round2(x, 14)`), then wrapped.
#[inline]
fn rs(x: i64) -> i64 {
    wrap((x + (1 << 13)) >> 14)
}

#[inline]
fn c(n: usize) -> i64 {
    COSPI[n]
}

/// Inverse DCT of `input.len()` points (4, 8, 16 or 32) into `out`.
fn idct(input: &[i64], out: &mut [i64]) {
    let n = input.len();
    if n == 4 {
        let (i0, i1, i2, i3) = (input[0], input[1], input[2], input[3]);
        let s0 = rs((i0 + i2) * c(16));
        let s1 = rs((i0 - i2) * c(16));
        let s2 = rs(i1 * c(24) - i3 * c(8));
        let s3 = rs(i1 * c(8) + i3 * c(24));
        out[0] = wrap(s0 + s3);
        out[1] = wrap(s1 + s2);
        out[2] = wrap(s1 - s2);
        out[3] = wrap(s0 - s3);
        return;
    }
    let half = n / 2;
    let mut even_in = [0i64; 16];
    let mut odd_in = [0i64; 16];
    for i in 0..half {
        even_in[i] = input[2 * i];
        odd_in[i] = input[2 * i + 1];
    }
    let mut even = [0i64; 16];
    idct(&even_in[..half], &mut even[..half]);
    let mut odd = [0i64; 16];
    match n {
        8 => idct8_odd(&odd_in, &mut odd),
        16 => idct16_odd(&odd_in, &mut odd),
        _ => idct32_odd(&odd_in, &mut odd),
    }
    for i in 0..half {
        out[i] = wrap(even[i] + odd[half - 1 - i]);
        out[n - 1 - i] = wrap(even[i] - odd[half - 1 - i]);
    }
}

/// Odd half of the 8-point inverse DCT. `x[k]` is input `2k + 1`; the
/// result holds the values combined with outputs 3, 2, 1, 0.
fn idct8_odd(x: &[i64; 16], o: &mut [i64; 16]) {
    let (i1, i3, i5, i7) = (x[0], x[1], x[2], x[3]);
    let s4 = rs(i1 * c(28) - i7 * c(4));
    let s7 = rs(i1 * c(4) + i7 * c(28));
    let s5 = rs(i5 * c(12) - i3 * c(20));
    let s6 = rs(i5 * c(20) + i3 * c(12));
    let t4 = wrap(s4 + s5);
    let t5 = wrap(s4 - s5);
    let t6 = wrap(-s6 + s7);
    let t7 = wrap(s6 + s7);
    o[0] = t4;
    o[1] = rs((t6 - t5) * c(16));
    o[2] = rs((t5 + t6) * c(16));
    o[3] = t7;
}

/// Odd half of the 16-point inverse DCT (`x[k]` is input `2k + 1`).
fn idct16_odd(x: &[i64; 16], o: &mut [i64; 16]) {
    let i = |k: usize| x[(k - 1) / 2];
    // Stage 2: rotations of the odd inputs.
    let s8 = rs(i(1) * c(30) - i(15) * c(2));
    let s15 = rs(i(1) * c(2) + i(15) * c(30));
    let s9 = rs(i(9) * c(14) - i(7) * c(18));
    let s14 = rs(i(9) * c(18) + i(7) * c(14));
    let s10 = rs(i(5) * c(22) - i(11) * c(10));
    let s13 = rs(i(5) * c(10) + i(11) * c(22));
    let s11 = rs(i(13) * c(6) - i(3) * c(26));
    let s12 = rs(i(13) * c(26) + i(3) * c(6));
    // Stage 3.
    let t8 = wrap(s8 + s9);
    let t9 = wrap(s8 - s9);
    let t10 = wrap(-s10 + s11);
    let t11 = wrap(s10 + s11);
    let t12 = wrap(s12 + s13);
    let t13 = wrap(s12 - s13);
    let t14 = wrap(-s14 + s15);
    let t15 = wrap(s14 + s15);
    // Stage 4.
    let u9 = rs(-t9 * c(8) + t14 * c(24));
    let u14 = rs(t9 * c(24) + t14 * c(8));
    let u10 = rs(-t10 * c(24) - t13 * c(8));
    let u13 = rs(-t10 * c(8) + t13 * c(24));
    // Stage 5.
    let v8 = wrap(t8 + t11);
    let v9 = wrap(u9 + u10);
    let v10 = wrap(u9 - u10);
    let v11 = wrap(t8 - t11);
    let v12 = wrap(-t12 + t15);
    let v13 = wrap(-u13 + u14);
    let v14 = wrap(u13 + u14);
    let v15 = wrap(t12 + t15);
    // Stage 6.
    o[0] = v8;
    o[1] = v9;
    o[2] = rs((-v10 + v13) * c(16));
    o[3] = rs((-v11 + v12) * c(16));
    o[4] = rs((v11 + v12) * c(16));
    o[5] = rs((v10 + v13) * c(16));
    o[6] = v14;
    o[7] = v15;
}

/// Odd half of the 32-point inverse DCT (`x[k]` is input `2k + 1`). The
/// local array `s` is indexed like the specification's `T[16..31]`.
fn idct32_odd(x: &[i64; 16], o: &mut [i64; 16]) {
    let i = |k: usize| x[(k - 1) / 2];
    let mut s = [0i64; 32];
    // Stage 1: rotations pairing input a with input 32 - a.
    let rot = |a: i64, b: i64, ca: usize, cb: usize| (rs(a * c(ca) - b * c(cb)), rs(a * c(cb) + b * c(ca)));
    (s[16], s[31]) = rot(i(1), i(31), 31, 1);
    (s[17], s[30]) = rot(i(17), i(15), 15, 17);
    (s[18], s[29]) = rot(i(9), i(23), 23, 9);
    (s[19], s[28]) = rot(i(25), i(7), 7, 25);
    (s[20], s[27]) = rot(i(5), i(27), 27, 5);
    (s[21], s[26]) = rot(i(21), i(11), 11, 21);
    (s[22], s[25]) = rot(i(13), i(19), 19, 13);
    (s[23], s[24]) = rot(i(29), i(3), 3, 29);
    // Stage 2.
    let mut t = [0i64; 32];
    for base in [16, 20, 24, 28] {
        t[base] = wrap(s[base] + s[base + 1]);
        t[base + 1] = wrap(s[base] - s[base + 1]);
        t[base + 2] = wrap(-s[base + 2] + s[base + 3]);
        t[base + 3] = wrap(s[base + 2] + s[base + 3]);
    }
    // Stage 3.
    let mut u = t;
    u[17] = rs(-t[17] * c(4) + t[30] * c(28));
    u[30] = rs(t[17] * c(28) + t[30] * c(4));
    u[18] = rs(-t[18] * c(28) - t[29] * c(4));
    u[29] = rs(-t[18] * c(4) + t[29] * c(28));
    u[21] = rs(-t[21] * c(20) + t[26] * c(12));
    u[26] = rs(t[21] * c(12) + t[26] * c(20));
    u[22] = rs(-t[22] * c(12) - t[25] * c(20));
    u[25] = rs(-t[22] * c(20) + t[25] * c(12));
    // Stage 4.
    let mut v = [0i64; 32];
    for base in [16, 24] {
        v[base] = wrap(u[base] + u[base + 3]);
        v[base + 1] = wrap(u[base + 1] + u[base + 2]);
        v[base + 2] = wrap(u[base + 1] - u[base + 2]);
        v[base + 3] = wrap(u[base] - u[base + 3]);
        v[base + 4] = wrap(-u[base + 4] + u[base + 7]);
        v[base + 5] = wrap(-u[base + 5] + u[base + 6]);
        v[base + 6] = wrap(u[base + 5] + u[base + 6]);
        v[base + 7] = wrap(u[base + 4] + u[base + 7]);
    }
    // Stage 5.
    let mut w = v;
    w[18] = rs(-v[18] * c(8) + v[29] * c(24));
    w[29] = rs(v[18] * c(24) + v[29] * c(8));
    w[19] = rs(-v[19] * c(8) + v[28] * c(24));
    w[28] = rs(v[19] * c(24) + v[28] * c(8));
    w[20] = rs(-v[20] * c(24) - v[27] * c(8));
    w[27] = rs(-v[20] * c(8) + v[27] * c(24));
    w[21] = rs(-v[21] * c(24) - v[26] * c(8));
    w[26] = rs(-v[21] * c(8) + v[26] * c(24));
    // Stage 6.
    let mut y = [0i64; 32];
    for k in 0..4 {
        y[16 + k] = wrap(w[16 + k] + w[23 - k]);
        y[23 - k] = wrap(w[16 + k] - w[23 - k]);
        y[24 + k] = wrap(-w[24 + k] + w[31 - k]);
        y[31 - k] = wrap(w[24 + k] + w[31 - k]);
    }
    // Stage 7.
    let mut z = y;
    for k in 20..24 {
        let m = 47 - k; // partner: 27, 26, 25, 24
        z[k] = rs((-y[k] + y[m]) * c(16));
        z[m] = rs((y[k] + y[m]) * c(16));
    }
    o[..16].copy_from_slice(&z[16..32]);
}

/// 4-point inverse ADST (section 8.7), built on `sin(k * pi / 9)`.
fn iadst4(input: &[i64], out: &mut [i64]) {
    let (x0, x1, x2, x3) = (input[0], input[1], input[2], input[3]);
    let s0 = SINPI_9[1] * x0;
    let s1 = SINPI_9[2] * x0;
    let s2 = SINPI_9[3] * x1;
    let s3 = SINPI_9[4] * x2;
    let s4 = SINPI_9[1] * x2;
    let s5 = SINPI_9[2] * x3;
    let s6 = SINPI_9[4] * x3;
    let s7 = wrap(x0 - x2 + x3);
    let a0 = s0 + s3 + s5;
    let a1 = s1 - s4 - s6;
    let a3 = s2;
    let a2 = SINPI_9[3] * s7;
    out[0] = rs(a0 + a3);
    out[1] = rs(a1 + a3);
    out[2] = rs(a2);
    out[3] = rs(a0 + a1 - a3);
}

/// 8-point inverse ADST (section 8.7).
fn iadst8(input: &[i64], out: &mut [i64]) {
    let r = |x: i64| wrap((x + (1 << 13)) >> 14);
    let (x0, x1, x2, x3) = (input[7], input[0], input[5], input[2]);
    let (x4, x5, x6, x7) = (input[3], input[4], input[1], input[6]);
    // Stage 1.
    let s0 = c(2) * x0 + c(30) * x1;
    let s1 = c(30) * x0 - c(2) * x1;
    let s2 = c(10) * x2 + c(22) * x3;
    let s3 = c(22) * x2 - c(10) * x3;
    let s4 = c(18) * x4 + c(14) * x5;
    let s5 = c(14) * x4 - c(18) * x5;
    let s6 = c(26) * x6 + c(6) * x7;
    let s7 = c(6) * x6 - c(26) * x7;
    let (x0, x1, x2, x3) = (r(s0 + s4), r(s1 + s5), r(s2 + s6), r(s3 + s7));
    let (x4, x5, x6, x7) = (r(s0 - s4), r(s1 - s5), r(s2 - s6), r(s3 - s7));
    // Stage 2.
    let s4 = c(8) * x4 + c(24) * x5;
    let s5 = c(24) * x4 - c(8) * x5;
    let s6 = -c(24) * x6 + c(8) * x7;
    let s7 = c(8) * x6 + c(24) * x7;
    let (y0, y1, y2, y3) = (wrap(x0 + x2), wrap(x1 + x3), wrap(x0 - x2), wrap(x1 - x3));
    let (y4, y5, y6, y7) = (r(s4 + s6), r(s5 + s7), r(s4 - s6), r(s5 - s7));
    // Stage 3.
    let z2 = r(c(16) * (y2 + y3));
    let z3 = r(c(16) * (y2 - y3));
    let z6 = r(c(16) * (y6 + y7));
    let z7 = r(c(16) * (y6 - y7));
    out[0] = y0;
    out[1] = wrap(-y4);
    out[2] = z6;
    out[3] = wrap(-z2);
    out[4] = z3;
    out[5] = wrap(-z7);
    out[6] = y5;
    out[7] = wrap(-y1);
}

/// 16-point inverse ADST (section 8.7).
fn iadst16(input: &[i64], out: &mut [i64]) {
    let r = |x: i64| wrap((x + (1 << 13)) >> 14);
    const ORDER: [usize; 16] = [15, 0, 13, 2, 11, 4, 9, 6, 7, 8, 5, 10, 3, 12, 1, 14];
    let mut x = [0i64; 16];
    for (k, &o) in ORDER.iter().enumerate() {
        x[k] = input[o];
    }
    // Stage 1: eight rotations with odd cosine constants.
    const ROT1: [(usize, usize); 8] = [(1, 31), (5, 27), (9, 23), (13, 19), (17, 15), (21, 11), (25, 7), (29, 3)];
    let mut s = [0i64; 16];
    for (k, &(ca, cb)) in ROT1.iter().enumerate() {
        s[2 * k] = x[2 * k] * c(ca) + x[2 * k + 1] * c(cb);
        s[2 * k + 1] = x[2 * k] * c(cb) - x[2 * k + 1] * c(ca);
    }
    for k in 0..8 {
        x[k] = r(s[k] + s[k + 8]);
        x[k + 8] = r(s[k] - s[k + 8]);
    }
    // Stage 2.
    let s8 = x[8] * c(4) + x[9] * c(28);
    let s9 = x[8] * c(28) - x[9] * c(4);
    let s10 = x[10] * c(20) + x[11] * c(12);
    let s11 = x[10] * c(12) - x[11] * c(20);
    let s12 = -x[12] * c(28) + x[13] * c(4);
    let s13 = x[12] * c(4) + x[13] * c(28);
    let s14 = -x[14] * c(12) + x[15] * c(20);
    let s15 = x[14] * c(20) + x[15] * c(12);
    let mut y = [0i64; 16];
    for k in 0..4 {
        y[k] = wrap(x[k] + x[k + 4]);
        y[k + 4] = wrap(x[k] - x[k + 4]);
    }
    y[8] = r(s8 + s12);
    y[9] = r(s9 + s13);
    y[10] = r(s10 + s14);
    y[11] = r(s11 + s15);
    y[12] = r(s8 - s12);
    y[13] = r(s9 - s13);
    y[14] = r(s10 - s14);
    y[15] = r(s11 - s15);
    // Stage 3.
    let mut z = [0i64; 16];
    for base in [0, 8] {
        let s4 = y[base + 4] * c(8) + y[base + 5] * c(24);
        let s5 = y[base + 4] * c(24) - y[base + 5] * c(8);
        let s6 = -y[base + 6] * c(24) + y[base + 7] * c(8);
        let s7 = y[base + 6] * c(8) + y[base + 7] * c(24);
        z[base] = wrap(y[base] + y[base + 2]);
        z[base + 1] = wrap(y[base + 1] + y[base + 3]);
        z[base + 2] = wrap(y[base] - y[base + 2]);
        z[base + 3] = wrap(y[base + 1] - y[base + 3]);
        z[base + 4] = r(s4 + s6);
        z[base + 5] = r(s5 + s7);
        z[base + 6] = r(s4 - s6);
        z[base + 7] = r(s5 - s7);
    }
    // Stage 4.
    let w2 = r(-c(16) * (z[2] + z[3]));
    let w3 = r(c(16) * (z[2] - z[3]));
    let w6 = r(c(16) * (z[6] + z[7]));
    let w7 = r(c(16) * (-z[6] + z[7]));
    let w10 = r(c(16) * (z[10] + z[11]));
    let w11 = r(c(16) * (-z[10] + z[11]));
    let w14 = r(-c(16) * (z[14] + z[15]));
    let w15 = r(c(16) * (z[14] - z[15]));
    out[0] = z[0];
    out[1] = wrap(-z[8]);
    out[2] = z[12];
    out[3] = wrap(-z[4]);
    out[4] = w6;
    out[5] = w14;
    out[6] = w10;
    out[7] = w2;
    out[8] = w3;
    out[9] = w11;
    out[10] = w15;
    out[11] = w7;
    out[12] = z[5];
    out[13] = wrap(-z[13]);
    out[14] = z[9];
    out[15] = wrap(-z[1]);
}

/// Runs the 1-D inverse transform selected by `adst` on `input`.
fn transform_1d(adst: bool, input: &[i64], out: &mut [i64]) {
    if adst {
        match input.len() {
            4 => iadst4(input, out),
            8 => iadst8(input, out),
            _ => iadst16(input, out),
        }
    } else {
        idct(input, out);
    }
}

/// Inverse transform of the `n x n` dequantized coefficients in `coefs`
/// (raster order) followed by adding the residual to `dst` (section 8.7).
/// `tx_size` is 0..=3 for 4x4..32x32. ADST is only used for sizes up to
/// 16x16; callers pass `DCT_DCT` for 32x32 and chroma.
pub(crate) fn reconstruct(coefs: &[i32], tx_size: u8, tx_type: u8, lossless: bool, dst: &mut [u8], stride: usize) {
    if lossless {
        iwht4x4_add(coefs, dst, stride);
        return;
    }
    let n = 4usize << tx_size;
    let row_adst = tx_type == DCT_ADST || tx_type == ADST_ADST;
    let col_adst = tx_type == ADST_DCT || tx_type == ADST_ADST;
    let mut tmp = [0i64; 1024];
    let mut input = [0i64; 32];
    let mut output = [0i64; 32];
    // Row transforms; an all-zero row stays zero.
    for i in 0..n {
        let row = &coefs[i * n..(i + 1) * n];
        if row.iter().all(|&v| v == 0) {
            continue;
        }
        for j in 0..n {
            input[j] = i64::from(row[j] as i16);
        }
        transform_1d(row_adst, &input[..n], &mut output[..n]);
        tmp[i * n..(i + 1) * n].copy_from_slice(&output[..n]);
    }
    // Column transforms, rounding and adding to the prediction.
    let shift = match tx_size {
        0 => 4,
        1 => 5,
        _ => 6,
    };
    for j in 0..n {
        for i in 0..n {
            input[i] = tmp[i * n + j];
        }
        transform_1d(col_adst, &input[..n], &mut output[..n]);
        for i in 0..n {
            let residual = (output[i] + (1 << (shift - 1))) >> shift;
            let p = &mut dst[i * stride + j];
            *p = (i64::from(*p) + residual).clamp(0, 255) as u8;
        }
    }
}

/// Lossless 4x4 inverse Walsh-Hadamard transform plus reconstruction
/// (section 8.7). Coefficients carry two extra fractional bits
/// (`UNIT_QUANT_SHIFT`) that are removed first.
fn iwht4x4_add(coefs: &[i32], dst: &mut [u8], stride: usize) {
    let mut tmp = [0i64; 16];
    for i in 0..4 {
        let row = &coefs[i * 4..i * 4 + 4];
        let mut a = i64::from(row[0] as i16) >> 2;
        let mut c1 = i64::from(row[1] as i16) >> 2;
        let mut d = i64::from(row[2] as i16) >> 2;
        let mut b = i64::from(row[3] as i16) >> 2;
        a += c1;
        d -= b;
        let e = (a - d) >> 1;
        b = e - b;
        c1 = e - c1;
        a -= b;
        d += c1;
        tmp[i * 4] = wrap(a);
        tmp[i * 4 + 1] = wrap(b);
        tmp[i * 4 + 2] = wrap(c1);
        tmp[i * 4 + 3] = wrap(d);
    }
    for j in 0..4 {
        let mut a = tmp[j];
        let mut c1 = tmp[4 + j];
        let mut d = tmp[8 + j];
        let mut b = tmp[12 + j];
        a += c1;
        d -= b;
        let e = (a - d) >> 1;
        b = e - b;
        c1 = e - c1;
        a -= b;
        d += c1;
        for (i, v) in [a, b, c1, d].into_iter().enumerate() {
            let p = &mut dst[i * stride + j];
            *p = (i64::from(*p) + wrap(v)).clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Forward 4x4 Walsh-Hadamard transform, the exact inverse of
    /// [`iwht4x4_add`] (used by tests to build lossless fixtures).
    pub(crate) fn fwht4x4(residual: &[i32; 16]) -> [i32; 16] {
        let mut out = [0i64; 16];
        for j in 0..4 {
            let mut a = i64::from(residual[j]);
            let mut b = i64::from(residual[4 + j]);
            let mut c1 = i64::from(residual[8 + j]);
            let mut d = i64::from(residual[12 + j]);
            a += b;
            d -= c1;
            let e = (a - d) >> 1;
            b = e - b;
            c1 = e - c1;
            a -= c1;
            d += b;
            out[j] = a;
            out[4 + j] = c1;
            out[8 + j] = d;
            out[12 + j] = b;
        }
        let mut res = [0i32; 16];
        for i in 0..4 {
            let mut a = out[i * 4];
            let mut b = out[i * 4 + 1];
            let mut c1 = out[i * 4 + 2];
            let mut d = out[i * 4 + 3];
            a += b;
            d -= c1;
            let e = (a - d) >> 1;
            b = e - b;
            c1 = e - c1;
            a -= c1;
            d += b;
            res[i * 4] = (a * 4) as i32;
            res[i * 4 + 1] = (c1 * 4) as i32;
            res[i * 4 + 2] = (d * 4) as i32;
            res[i * 4 + 3] = (b * 4) as i32;
        }
        res
    }

    fn lcg(seed: &mut u32) -> i64 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        i64::from((*seed >> 16) as i16)
    }

    #[test]
    fn cosine_and_sine_constants_follow_their_formulas() {
        for (n, &v) in COSPI.iter().enumerate() {
            let expect = (16384.0 * (n as f64 * std::f64::consts::PI / 64.0).cos()).round() as i64;
            assert_eq!(v, expect, "cospi_{n}_64");
        }
        for (n, &v) in SINPI_9.iter().enumerate().skip(1) {
            let k = 2.0 * 2f64.sqrt() / 3.0;
            let expect = (16384.0 * k * (n as f64 * std::f64::consts::PI / 9.0).sin()).round() as i64;
            assert_eq!(v, expect, "sinpi_{n}_9");
        }
    }

    /// Compares each 1-D transform with its real-valued definition:
    /// DCT: `out[n] = in[0] / sqrt(2) + sum in[k] cos(pi (2n+1) k / 2N)`;
    /// ADST (8, 16): `out[n] = sum in[k] sin(pi (2n+1)(2k+1) / 4N)`;
    /// ADST (4): `out[n] = sum in[k] (2 sqrt 2 / 3) sin(pi (n+1)(2k+1) / 9)`.
    #[test]
    fn one_dimensional_transforms_match_their_definitions() {
        use std::f64::consts::PI;
        let mut seed = 7u32;
        for &(n, adst) in &[(4, false), (8, false), (16, false), (32, false), (4, true), (8, true), (16, true)] {
            for trial in 0..200 {
                let mut input = [0i64; 32];
                for v in input.iter_mut().take(n) {
                    // Moderate magnitudes: large enough to exercise every
                    // path, small enough that the 14-bit constants' own
                    // rounding stays well below the tolerance.
                    *v = lcg(&mut seed) / 128;
                }
                // The first n trials are impulses: each one checks a whole
                // basis function, so the network must be exact up to the
                // rounding of a few stages.
                let impulse = trial < n;
                if impulse {
                    input = [0; 32];
                    input[trial] = 1000;
                }
                let mut out = [0i64; 32];
                transform_1d(adst, &input[..n], &mut out[..n]);
                for (i, &got) in out.iter().enumerate().take(n) {
                    let mut expect = 0.0;
                    for (k, &x) in input.iter().enumerate().take(n) {
                        let x = x as f64;
                        let (i, k, nf) = (i as f64, k as f64, n as f64);
                        expect += if !adst {
                            let scale = if k == 0.0 { 1.0 / 2f64.sqrt() } else { 1.0 };
                            x * scale * (PI * (2.0 * i + 1.0) * k / (2.0 * nf)).cos()
                        } else if n == 4 {
                            x * (2.0 * 2f64.sqrt() / 3.0) * (PI * (i + 1.0) * (2.0 * k + 1.0) / 9.0).sin()
                        } else {
                            x * (PI * (2.0 * i + 1.0) * (2.0 * k + 1.0) / (4.0 * nf)).sin()
                        };
                    }
                    // Random inputs accumulate the rounding of every stage.
                    let tolerance = if impulse { 1.5 } else { [2.0, 3.0, 5.0, 8.0][n.trailing_zeros() as usize - 2] };
                    assert!(
                        (got as f64 - expect).abs() <= tolerance,
                        "n={n} adst={adst} trial={trial} out[{i}]: got {got}, expected {expect:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn dc_only_dct_matches_closed_form() {
        // A lone DC coefficient d gives every pixel
        // Round2(R(R(d * c16) * c16), shift) where R rounds 14 bits.
        for tx_size in 0..4u8 {
            let n = 4usize << tx_size;
            for &d in &[1i32, 7, -9, 100, -1000, 2047] {
                let mut coefs = vec![0i32; n * n];
                coefs[0] = d;
                let mut dst = vec![128u8; n * n];
                reconstruct(&coefs, tx_size, DCT_DCT, false, &mut dst, n);
                let r = |x: i64| (x + 8192) >> 14;
                let shift = [4, 5, 6, 6][tx_size as usize];
                let v = r(r(i64::from(d) * 11585) * 11585);
                let expect = (128 + ((v + (1 << (shift - 1))) >> shift)).clamp(0, 255) as u8;
                assert!(dst.iter().all(|&p| p == expect), "tx {tx_size} d {d}");
            }
        }
    }

    #[test]
    fn walsh_hadamard_round_trips_exactly() {
        let mut seed = 99u32;
        for _ in 0..500 {
            let mut residual = [0i32; 16];
            let mut pred = [0u8; 16];
            for i in 0..16 {
                pred[i] = (lcg(&mut seed) & 0xff) as u8;
                let target = (lcg(&mut seed) & 0xff) as i32;
                residual[i] = target - i32::from(pred[i]);
            }
            let coefs = fwht4x4(&residual);
            let mut dst = pred;
            reconstruct(&coefs, 0, DCT_DCT, true, &mut dst, 4);
            for i in 0..16 {
                assert_eq!(i32::from(dst[i]), i32::from(pred[i]) + residual[i]);
            }
        }
    }

    #[test]
    fn two_dimensional_dct_inverts_a_float_forward_dct() {
        // Build coefficients with a float forward DCT of a smooth block,
        // scaled like the codec (gain sqrt(2)^log2(n) per dimension pair),
        // and check reconstruction gets close to the source.
        use std::f64::consts::PI;
        for tx_size in 0..4u8 {
            let n = 4usize << tx_size;
            let src: Vec<f64> = (0..n * n).map(|i| ((i % n) * 3 + (i / n) * 2) as f64 % 50.0).collect();
            let shift: i32 = [4, 5, 6, 6][tx_size as usize];
            // out = rows+cols of idct (gain N/2 overall for unit-gain 1-D
            // definitions with in[0]/sqrt 2), then >> shift.
            let gain = (n as f64 / 2.0) / f64::from(1 << shift);
            let mut coefs = vec![0i32; n * n];
            for u in 0..n {
                for v in 0..n {
                    let mut acc = 0.0;
                    for y in 0..n {
                        for x in 0..n {
                            acc += src[y * n + x]
                                * (PI * (2 * x + 1) as f64 * v as f64 / (2 * n) as f64).cos()
                                * (PI * (2 * y + 1) as f64 * u as f64 / (2 * n) as f64).cos();
                        }
                    }
                    let su = if u == 0 { 1.0 / 2f64.sqrt() } else { 1.0 };
                    let sv = if v == 0 { 1.0 / 2f64.sqrt() } else { 1.0 };
                    // Orthonormal 2-D DCT-II, divided by the decoder's gain.
                    coefs[u * n + v] = (acc * su * sv * (2.0 / n as f64) / gain).round() as i32;
                }
            }
            let mut dst = vec![0u8; n * n];
            reconstruct(&coefs, tx_size, DCT_DCT, false, &mut dst, n);
            for i in 0..n * n {
                assert!((f64::from(dst[i]) - src[i]).abs() <= 2.0,"tx {tx_size} pixel {i}: {} vs {}", dst[i], src[i]);
            }
        }
    }
}
