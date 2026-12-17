//! The inverse transforms of VarDCT blocks (ISO/IEC 18181-1 I.2): DCTs of
//! sizes 2 to 256 (with the DC coefficient the mean of the samples), and the
//! special 8x8 transforms (identity, DCT2x2, DCT4x4, DCT4x8, DCT8x4, AFV).

use std::sync::OnceLock;

/// Cosine tables: for size n, `t[k * n + i] = s(k) * cos(pi * (2i + 1) * k / 2n)`
/// with s(0) = 1 and s(k) = sqrt(2).
fn table(n: usize) -> &'static [f32] {
    static T: [OnceLock<Vec<f32>>; 9] = [const { OnceLock::new() }; 9];
    let log = n.trailing_zeros() as usize;
    T[log].get_or_init(|| {
        let mut t = vec![0f32; n * n];
        for k in 0..n {
            let s = if k == 0 { 1.0 } else { std::f64::consts::SQRT_2 };
            for i in 0..n {
                t[k * n + i] =
                    (s * (std::f64::consts::PI * (2 * i + 1) as f64 * k as f64 / (2 * n) as f64).cos()) as f32;
            }
        }
        t
    })
}

/// Odd-part matrices: for size n, `o[i * n/2 + j] = sqrt(2) cos(pi (2i + 1) (2j + 1) / 2n)`.
fn odd_table(n: usize) -> &'static [f32] {
    static T: [OnceLock<Vec<f32>>; 9] = [const { OnceLock::new() }; 9];
    let log = n.trailing_zeros() as usize;
    T[log].get_or_init(|| {
        let h = n / 2;
        let mut t = vec![0f32; h * h];
        for i in 0..h {
            for j in 0..h {
                let a = std::f64::consts::PI * (2 * i + 1) as f64 * (2 * j + 1) as f64 / (2 * n) as f64;
                t[i * h + j] = (std::f64::consts::SQRT_2 * a.cos()) as f32;
            }
        }
        t
    })
}

/// 1-D forward DCT (the inverse of `idct_lanes`).
fn dct1d(input: &[f32], n: usize) -> Vec<f32> {
    let t = table(n);
    (0..n)
        .map(|k| {
            // t holds sqrt(2) cos for k > 0, and sum(cos^2) = n / 2.
            let s: f32 = (0..n).map(|i| input[i] * t[k * n + i]).sum();
            s / n as f32
        })
        .collect()
}

/// Reusable buffers for `idct2d_with`.
#[derive(Default)]
pub(crate) struct Scratch {
    a: Vec<f32>,
    b: Vec<f32>,
    tmp: Vec<f32>,
}

/// Inverse DCT along the rows of `data` (`n` rows of `lanes` values) into
/// `out`, all lanes at once: the same even/odd split as `idct_rec`, with
/// each row a vector.
fn idct_lanes(data: &[f32], n: usize, lanes: usize, out: &mut [f32], scratch: &mut [f32]) {
    match n {
        1 => out[..lanes].copy_from_slice(&data[..lanes]),
        2 => {
            let (c0, c1) = (&data[..lanes], &data[lanes..2 * lanes]);
            let (o0, o1) = out[..2 * lanes].split_at_mut(lanes);
            for l in 0..lanes {
                o0[l] = c0[l] + c1[l];
                o1[l] = c0[l] - c1[l];
            }
        }
        _ => {
            let h = n / 2;
            let (even, rest) = scratch.split_at_mut(h * lanes);
            let (e, rest) = rest.split_at_mut(h * lanes);
            let (o, rest) = rest.split_at_mut(lanes);
            for j in 0..h {
                even[j * lanes..(j + 1) * lanes].copy_from_slice(&data[2 * j * lanes..(2 * j + 1) * lanes]);
            }
            idct_lanes(even, h, lanes, e, rest);
            let t = odd_table(n);
            let mut nonzero = [0u8; 128];
            let mut nnz = 0;
            for j in 0..h {
                if data[(2 * j + 1) * lanes..(2 * j + 2) * lanes].iter().any(|&v| v != 0.0) {
                    nonzero[nnz] = j as u8;
                    nnz += 1;
                }
            }
            for i in 0..h {
                o.fill(0.0);
                for &j in &nonzero[..nnz] {
                    let j = j as usize;
                    let k = t[i * h + j];
                    let row = &data[(2 * j + 1) * lanes..(2 * j + 2) * lanes];
                    for (a, &b) in o.iter_mut().zip(row) {
                        *a += k * b;
                    }
                }
                let er = &e[i * lanes..(i + 1) * lanes];
                let (lo, hi) = out.split_at_mut((n - 1 - i) * lanes);
                let top = &mut lo[i * lanes..(i + 1) * lanes];
                let bottom = &mut hi[..lanes];
                for l in 0..lanes {
                    top[l] = er[l] + o[l];
                    bottom[l] = er[l] - o[l];
                }
            }
        }
    }
}

/// 2-D inverse DCT of an `h` x `w` coefficient matrix (row `ky`, column
/// `kx`) into `out` (row stride `ostride`).
pub(crate) fn idct2d(coeffs: &[f32], h: usize, w: usize, out: &mut [f32], ostride: usize) {
    idct2d_with(coeffs, h, w, out, ostride, &mut Scratch::default());
}

/// `idct2d` with caller-owned buffers.
pub(crate) fn idct2d_with(coeffs: &[f32], h: usize, w: usize, out: &mut [f32], ostride: usize, s: &mut Scratch) {
    let n = h * w;
    s.a.resize(n, 0.0);
    s.b.resize(n, 0.0);
    s.tmp.resize(4 * n + 2 * h.max(w), 0.0);
    // Columns: the rows of coefficients are the lanes.
    idct_lanes(&coeffs[..n], h, w, &mut s.a, &mut s.tmp);
    // Transpose, then the rows.
    for y in 0..h {
        for x in 0..w {
            s.b[x * h + y] = s.a[y * w + x];
        }
    }
    idct_lanes(&s.b, w, h, &mut s.a, &mut s.tmp);
    for y in 0..h {
        let row = &mut out[y * ostride..y * ostride + w];
        for (x, v) in row.iter_mut().enumerate() {
            *v = s.a[x * h + y];
        }
    }
}

/// 2-D forward DCT of an `h` x `w` sample matrix.
pub(crate) fn dct2d(samples: &[f32], h: usize, w: usize) -> Vec<f32> {
    let mut rows = vec![0f32; h * w];
    for y in 0..h {
        let r = dct1d(&samples[y * w..y * w + w], w);
        rows[y * w..y * w + w].copy_from_slice(&r);
    }
    let mut out = vec![0f32; h * w];
    for x in 0..w {
        let col: Vec<f32> = (0..h).map(|y| rows[y * w + x]).collect();
        let c = dct1d(&col, h);
        for y in 0..h {
            out[y * w + x] = c[y];
        }
    }
    out
}

/// The scale from the DCT coefficient of block averages to the DCT
/// coefficient of the full block: `8 sin(a) / sin(8a)`, a = pi k / 2n, for
/// a block of `n` samples (n = 8 * blocks).
pub(crate) fn llf_scale(k: usize, n: usize) -> f32 {
    if k == 0 {
        return 1.0;
    }
    let a = std::f64::consts::PI * k as f64 / (2 * n) as f64;
    (8.0 * a.sin() / (8.0 * a).sin()) as f32
}

/// `AuxIDCT2x2` on the top `s` x `s` corner of an 8x8 block.
fn aux_idct2x2(block: &mut [f32; 64], s: usize) {
    let n = s / 2;
    let mut out = [0f32; 64];
    for y in 0..n {
        for x in 0..n {
            let c00 = block[y * 8 + x];
            let c01 = block[y * 8 + n + x];
            let c10 = block[(y + n) * 8 + x];
            let c11 = block[(y + n) * 8 + n + x];
            out[2 * y * 8 + 2 * x] = c00 + c01 + c10 + c11;
            out[2 * y * 8 + 2 * x + 1] = c00 + c01 - c10 - c11;
            out[(2 * y + 1) * 8 + 2 * x] = c00 - c01 + c10 - c11;
            out[(2 * y + 1) * 8 + 2 * x + 1] = c00 - c01 - c10 + c11;
        }
    }
    for y in 0..s {
        for x in 0..s {
            block[y * 8 + x] = out[y * 8 + x];
        }
    }
}

pub(crate) fn idct2x2(c: &[f32; 64], out: &mut [f32], stride: usize) {
    let mut b = *c;
    aux_idct2x2(&mut b, 2);
    aux_idct2x2(&mut b, 4);
    aux_idct2x2(&mut b, 8);
    for y in 0..8 {
        out[y * stride..y * stride + 8].copy_from_slice(&b[y * 8..y * 8 + 8]);
    }
}

pub(crate) fn idct4x4(c: &[f32; 64], out: &mut [f32], stride: usize) {
    let mut dcs = *c;
    aux_idct2x2(&mut dcs, 2);
    for y in 0..2 {
        for x in 0..2 {
            let mut block = [0f32; 16];
            for iy in 0..4 {
                for ix in 0..4 {
                    // Stored transposed, like the 4x4 part of AFV.
                    block[ix * 4 + iy] = c[(y + iy * 2) * 8 + x + ix * 2];
                }
            }
            block[0] = dcs[y * 8 + x];
            let mut s = [0f32; 16];
            idct2d(&block, 4, 4, &mut s, 4);
            for iy in 0..4 {
                for ix in 0..4 {
                    out[(4 * y + iy) * stride + 4 * x + ix] = s[iy * 4 + ix];
                }
            }
        }
    }
}

pub(crate) fn identity(c: &[f32; 64], out: &mut [f32], stride: usize) {
    let mut dcs = *c;
    aux_idct2x2(&mut dcs, 2);
    for y in 0..2 {
        for x in 0..2 {
            let dc = dcs[y * 8 + x];
            let mut residual_sum = 0.0;
            for iy in 0..4 {
                for ix in 0..4 {
                    if ix == 0 && iy == 0 {
                        continue;
                    }
                    residual_sum += c[(y + iy * 2) * 8 + x + ix * 2];
                }
            }
            let s11 = dc - residual_sum / 16.0;
            let mut s = [0f32; 16];
            s[5] = s11;
            for iy in 0..4 {
                for ix in 0..4 {
                    if ix == 1 && iy == 1 {
                        continue;
                    }
                    s[iy * 4 + ix] = c[(y + iy * 2) * 8 + x + ix * 2] + s11;
                }
            }
            s[0] = c[(y + 2) * 8 + x + 2] + s11;
            for iy in 0..4 {
                for ix in 0..4 {
                    out[(4 * y + iy) * stride + 4 * x + ix] = s[iy * 4 + ix];
                }
            }
        }
    }
}

/// DCT4x8: two 4-row by 8-column halves, one above the other.
pub(crate) fn idct4x8(c: &[f32; 64], out: &mut [f32], stride: usize) {
    let (c0, c1) = (c[0], c[8]);
    let dcs = [c0 + c1, c0 - c1];
    for (y, &dc) in dcs.iter().enumerate() {
        let mut block = [0f32; 32];
        for iy in 0..4 {
            for ix in 0..8 {
                block[iy * 8 + ix] = c[(y + iy * 2) * 8 + ix];
            }
        }
        block[0] = dc;
        idct2d(&block, 4, 8, &mut out[4 * y * stride..], stride);
    }
}

/// DCT8x4: two 8-row by 4-column halves, side by side.
pub(crate) fn idct8x4(c: &[f32; 64], out: &mut [f32], stride: usize) {
    let (c0, c1) = (c[0], c[8]);
    let dcs = [c0 + c1, c0 - c1];
    for (x, &dc) in dcs.iter().enumerate() {
        // The coefficients are stored transposed (as 4x8).
        let mut block = [0f32; 32];
        for iy in 0..4 {
            for ix in 0..8 {
                block[ix * 4 + iy] = c[(x + iy * 2) * 8 + ix];
            }
        }
        block[0] = dc;
        idct2d(&block, 8, 4, &mut out[4 * x..], stride);
    }
}

/// The orthonormal basis of the 4x4 AFV transform (from the 2019 draft
/// of ISO/IEC 18181-1, I.2.2); entry (x, y) of a 4x4 block is 4y + x.
#[rustfmt::skip]
#[allow(clippy::excessive_precision, clippy::approx_constant)]
const AFV_BASIS: [[f32; 16]; 16] = [
    [0.25; 16],
    [0.876902929799142, 0.2206518106944235, -0.10140050393753763, -0.1014005039375375, 0.2206518106944236, -0.10140050393753777, -0.10140050393753772, -0.10140050393753763, -0.10140050393753758, -0.10140050393753769, -0.1014005039375375, -0.10140050393753768, -0.10140050393753768, -0.10140050393753759, -0.10140050393753763, -0.10140050393753741],
    [0.0, 0.0, 0.40670075830260755, 0.44444816619734445, 0.0, 0.0, 0.19574399372042936, 0.2929100136981264, -0.40670075830260716, -0.19574399372042872, 0.0, 0.11379074460448091, -0.44444816619734384, -0.29291001369812636, -0.1137907446044814, 0.0],
    [0.0, 0.0, -0.21255748058288748, 0.3085497062849767, 0.0, 0.4706702258572536, -0.1621205195722993, 0.0, -0.21255748058287047, -0.16212051957228327, -0.47067022585725277, -0.1464291867126764, 0.3085497062849487, 0.0, -0.14642918671266536, 0.4251149611657548],
    [0.0, -0.7071067811865474, 0.0, 0.0, 0.7071067811865476, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    [-0.4105377591765233, 0.6235485373547691, -0.06435071657946274, -0.06435071657946266, 0.6235485373547694, -0.06435071657946284, -0.0643507165794628, -0.06435071657946274, -0.06435071657946272, -0.06435071657946279, -0.06435071657946266, -0.06435071657946277, -0.06435071657946277, -0.06435071657946273, -0.06435071657946274, -0.0643507165794626],
    [0.0, 0.0, -0.4517556589999482, 0.15854503551840063, 0.0, -0.04038515160822202, 0.0074182263792423875, 0.39351034269210167, -0.45175565899994635, 0.007418226379244351, 0.1107416575309343, 0.08298163094882051, 0.15854503551839705, 0.3935103426921022, 0.0829816309488214, -0.45175565899994796],
    [0.0, 0.0, -0.304684750724869, 0.5112616136591823, 0.0, 0.0, -0.290480129728998, -0.06578701549142804, 0.304684750724884, 0.2904801297290076, 0.0, -0.23889773523344604, -0.5112616136592012, 0.06578701549142545, 0.23889773523345467, 0.0],
    [0.0, 0.0, 0.3017929516615495, 0.25792362796341184, 0.0, 0.16272340142866204, 0.09520022653475037, 0.0, 0.3017929516615503, 0.09520022653475055, -0.16272340142866173, -0.35312385449816297, 0.25792362796341295, 0.0, -0.3531238544981624, -0.6035859033230976],
    [0.0, 0.0, 0.40824829046386274, 0.0, 0.0, 0.0, 0.0, -0.4082482904638628, -0.4082482904638635, 0.0, 0.0, -0.40824829046386296, 0.0, 0.4082482904638634, 0.408248290463863, 0.0],
    [0.0, 0.0, 0.1747866975480809, 0.0812611176717539, 0.0, 0.0, -0.3675398009862027, -0.307882213957909, -0.17478669754808135, 0.3675398009862011, 0.0, 0.4826689115059883, -0.08126111767175039, 0.30788221395790305, -0.48266891150598584, 0.0],
    [0.0, 0.0, -0.21105601049335784, 0.18567180916109802, 0.0, 0.0, 0.49215859013738733, -0.38525013709251915, 0.21105601049335806, -0.49215859013738905, 0.0, 0.17419412659916217, -0.18567180916109904, 0.3852501370925211, -0.1741941265991621, 0.0],
    [0.0, 0.0, -0.14266084808807264, -0.3416446842253372, 0.0, 0.7367497537172237, 0.24627107722075148, -0.08574019035519306, -0.14266084808807344, 0.24627107722075137, 0.14883399227113567, -0.04768680350229251, -0.3416446842253373, -0.08574019035519267, -0.047686803502292804, -0.14266084808807242],
    [0.0, 0.0, -0.13813540350758585, 0.3302282550303788, 0.0, 0.08755115000587084, -0.07946706605909573, -0.4613374887461511, -0.13813540350758294, -0.07946706605910261, 0.49724647109535086, 0.12538059448563663, 0.3302282550303805, -0.4613374887461554, 0.12538059448564315, -0.13813540350758452],
    [0.0, 0.0, -0.17437602599651067, 0.0702790691196284, 0.0, -0.2921026642334881, 0.3623817333531167, 0.0, -0.1743760259965108, 0.36238173335311646, 0.29210266423348785, -0.4326608024727445, 0.07027906911962818, 0.0, -0.4326608024727457, 0.34875205199302267],
    [0.0, 0.0, 0.11354987314994337, -0.07417504595810355, 0.0, 0.19402893032594343, -0.435190496523228, 0.21918684838857466, 0.11354987314994257, -0.4351904965232251, 0.5550443808910661, -0.25468277124066463, -0.07417504595810233, 0.2191868483885728, -0.25468277124066413, 0.1135498731499429],
];

/// AFV (kind 0..3 picks the corner of the 4x4 AFV part: bit 0 right,
/// bit 1 bottom); the rest of its half is a 4x4 DCT, the other half a 4x8
/// DCT.
pub(crate) fn afv(c: &[f32; 64], kind: usize, out: &mut [f32], stride: usize) {
    let (ax, ay) = (kind & 1, kind >> 1);
    let (b00, b01, b10) = (c[0], c[1], c[8]);
    let dcs = [(b00 + b10 + b01) * 4.0, b00 + b10 - b01, b00 - b10];
    // The AFV corner.
    let mut coeff = [0f32; 16];
    for iy in 0..4 {
        for ix in 0..4 {
            coeff[iy * 4 + ix] = c[iy * 2 * 8 + ix * 2];
        }
    }
    coeff[0] = dcs[0];
    let mut s = [0f32; 16];
    for (j, &cj) in coeff.iter().enumerate() {
        if cj == 0.0 {
            continue;
        }
        for (i, sv) in s.iter_mut().enumerate() {
            *sv += cj * AFV_BASIS[j][i];
        }
    }
    for iy in 0..4 {
        for ix in 0..4 {
            let px = if ax == 1 { 3 - ix } else { ix };
            let py = if ay == 1 { 3 - iy } else { iy };
            out[(ay * 4 + py) * stride + ax * 4 + px] = s[iy * 4 + ix];
        }
    }
    // The 4x4 DCT beside it. Its coefficients (even rows, odd columns of
    // the block) are stored transposed, like those of the square DCTs.
    let mut block = [0f32; 16];
    for iy in 0..4 {
        for ix in 0..4 {
            block[ix * 4 + iy] = c[iy * 2 * 8 + ix * 2 + 1];
        }
    }
    block[0] = dcs[1];
    let mut s4 = [0f32; 16];
    idct2d(&block, 4, 4, &mut s4, 4);
    let x0 = if ax == 1 { 0 } else { 4 };
    for iy in 0..4 {
        for ix in 0..4 {
            out[(ay * 4 + iy) * stride + x0 + ix] = s4[iy * 4 + ix];
        }
    }
    // The 4x8 DCT in the other half.
    let mut block = [0f32; 32];
    for iy in 0..4 {
        for ix in 0..8 {
            block[iy * 8 + ix] = c[(iy * 2 + 1) * 8 + ix];
        }
    }
    block[0] = dcs[2];
    let y0 = if ay == 1 { 0 } else { 4 };
    idct2d(&block, 4, 8, &mut out[y0 * stride..], stride);
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn bench_idct32() {
        let c: Vec<f32> = (0..1024).map(|i| ((i * 7919) % 13) as f32 - 6.0).collect();
        let mut out = vec![0f32; 1024];
        let mut s = super::Scratch::default();
        let t = std::time::Instant::now();
        for _ in 0..2262 * 3 {
            super::idct2d_with(&c, 32, 32, &mut out, 32, &mut s);
        }
        println!("6786 idct 32x32: {:?}", t.elapsed());
        let c8: Vec<f32> = (0..64).map(|i| ((i * 7919) % 13) as f32 - 6.0).collect();
        let t = std::time::Instant::now();
        for _ in 0..9173 * 3 {
            super::idct2d_with(&c8, 8, 8, &mut out, 8, &mut s);
        }
        println!("27519 idct 8x8: {:?}", t.elapsed());
    }
    use super::*;

    #[test]
    fn dct_round_trip() {
        for (h, w) in [(8, 8), (4, 8), (16, 32), (2, 2)] {
            let samples: Vec<f32> = (0..h * w).map(|i| ((i * 37) % 11) as f32 - 5.0).collect();
            let c = dct2d(&samples, h, w);
            let mean = samples.iter().sum::<f32>() / (h * w) as f32;
            assert!((c[0] - mean).abs() < 1e-4);
            let mut back = vec![0f32; h * w];
            idct2d(&c, h, w, &mut back, w);
            for (a, b) in samples.iter().zip(&back) {
                assert!((a - b).abs() < 1e-3, "{h}x{w}: {a} {b}");
            }
        }
    }

    #[test]
    fn afv_basis_orthonormal() {
        for i in 0..16 {
            for j in 0..16 {
                let d: f32 = (0..16).map(|k| AFV_BASIS[i][k] * AFV_BASIS[j][k]).sum();
                assert!((d - if i == j { 1.0 } else { 0.0 }).abs() < 1e-4, "{i} {j} {d}");
            }
        }
    }
}
