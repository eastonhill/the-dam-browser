//! Inverse transforms (H.265 8.6.4): the 4x4 DST and the 4- to 32-point
//! DCTs, computed by even/odd decomposition of transMatrix (8-319 ff.).

/// cos(m * pi / 64) as the integer of the HEVC transform matrix, m = 0..32
/// (transMatrix coefficients; m = 0 is only used by the DC row, which is 64).
const COS: [i32; 33] = [
    64, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46, 43, 38, 36, 31,
    25, 22, 18, 13, 9, 4, 0,
];

/// transMatrix for nTbS = 32: `MAT[k][n]`, row k = coefficient (frequency)
/// index, column n = sample.
static MAT: [[i8; 32]; 32] = build_matrix();

const fn build_matrix() -> [[i8; 32]; 32] {
    let mut m = [[0i8; 32]; 32];
    let mut k = 0;
    while k < 32 {
        let mut n = 0;
        while n < 32 {
            let v = if k == 0 {
                64
            } else {
                let a = ((2 * n + 1) * k) % 128;
                if a <= 32 {
                    COS[a]
                } else if a <= 64 {
                    -COS[64 - a]
                } else if a <= 96 {
                    -COS[a - 64]
                } else {
                    COS[128 - a]
                }
            };
            m[k][n] = v as i8;
            n += 1;
        }
        k += 1;
    }
    m
}

const DST: [[i32; 4]; 4] = [[29, 55, 74, 84], [74, 74, 0, -74], [84, -29, -74, 55], [55, -84, 74, -29]];

/// One-dimensional inverse DCT of `n` points: `out[i] = sum_k MAT_n[k][i] *
/// input[k]`. Coefficients at and after `nz` are zero.
fn idct(n: usize, input: &[i32], out: &mut [i32], nz: usize) {
    if n == 4 {
        let (a, b, c, d) = (input[0], input[1], input[2], input[3]);
        let e0 = 64 * (a + c);
        let e1 = 64 * (a - c);
        let o0 = 83 * b + 36 * d;
        let o1 = 36 * b - 83 * d;
        out[0] = e0 + o0;
        out[1] = e1 + o1;
        out[2] = e1 - o1;
        out[3] = e0 - o0;
        return;
    }
    let half = n / 2;
    let step = 32 / n;
    let mut even_in = [0i32; 16];
    for k in 0..half {
        even_in[k] = input[2 * k];
    }
    let mut even = [0i32; 16];
    idct(half, &even_in[..half], &mut even[..half], nz.div_ceil(2).max(1));
    let mut odd = [0i32; 16];
    let mut k = 1;
    while k < nz.min(n) {
        let c = input[k];
        if c != 0 {
            let row = &MAT[k * step];
            for (i, o) in odd[..half].iter_mut().enumerate() {
                *o += i32::from(row[i]) * c;
            }
        }
        k += 2;
    }
    for i in 0..half {
        out[i] = even[i] + odd[i];
        out[n - 1 - i] = even[i] - odd[i];
    }
}

fn idst(input: &[i32], out: &mut [i32]) {
    for (i, o) in out[..4].iter_mut().enumerate() {
        *o = DST[0][i] * input[0] + DST[1][i] * input[1] + DST[2][i] * input[2] + DST[3][i] * input[3];
    }
}

/// The two-stage inverse transform (8.6.4.2) of the scaled coefficients
/// `d` (rows, `n` x `n`) in place, leaving the residual. Only the
/// coefficients with x <= `max_x` and y <= `max_y` may be non-zero.
// Not inlined: its large stack frame would otherwise be set up on every call
// of the residual parser.
#[inline(never)]
pub(super) fn inverse(d: &mut [i32], n: usize, dst: bool, max_x: usize, max_y: usize, bd_shift: u32) {
    if dst || n < 8 {
        return inverse_scalar(d, n, dst, max_x, max_y, bd_shift);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has AVX2 (checked just above).
            unsafe { inverse_avx2(d, n, max_x, max_y, bd_shift) };
            return;
        }
    }
    inverse_rows(d, n, max_x, max_y, bd_shift);
}

/// [`inverse_rows`] compiled for AVX2: the same code, which the compiler
/// vectorises eight lanes wide.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn inverse_avx2(d: &mut [i32], n: usize, max_x: usize, max_y: usize, bd_shift: u32) {
    inverse_rows(d, n, max_x, max_y, bd_shift);
}

#[inline(always)]
fn inverse_rows(d: &mut [i32], n: usize, max_x: usize, max_y: usize, bd_shift: u32) {
    match n {
        8 => inverse_n::<8>(d, max_x, max_y, bd_shift),
        16 => inverse_n::<16>(d, max_x, max_y, bd_shift),
        _ => inverse_n::<32>(d, max_x, max_y, bd_shift),
    }
}

/// One-dimensional inverse DCT of `N` points applied to every lane of a set
/// of row vectors: `out[i][j] = sum_k MAT_N[k][i] * inp[k][j]` for lanes
/// `j < w`, where only rows `k < nz` of `inp` are read (the others are
/// zero). One even/odd split, then direct sums: the lane loops vectorise.
#[inline(always)]
fn idct_lanes<const N: usize>(inp: &[[i32; N]; N], nz: usize, out: &mut [[i32; N]; N], w: usize) {
    let half = N / 2;
    let step = 32 / N;
    // even[i] in rows 0..half, odd[i] in rows half..N.
    let mut acc = [[0i32; N]; N];
    for k in 0..nz.min(N) {
        let src = &inp[k][..w];
        let coefs = &MAT[k * step];
        let base = if k & 1 == 0 { 0 } else { half };
        for i in 0..half {
            let c = i32::from(coefs[i]);
            for (x, &v) in acc[base + i][..w].iter_mut().zip(src) {
                *x += c * v;
            }
        }
    }
    for i in 0..half {
        let (e, o) = (&acc[i][..w], &acc[half + i][..w]);
        let (lo, hi) = out.split_at_mut(N - 1 - i);
        for ((a, b), (&ev, &ov)) in lo[i][..w].iter_mut().zip(hi[0][..w].iter_mut()).zip(e.iter().zip(o)) {
            *a = ev + ov;
            *b = ev - ov;
        }
    }
}

/// [`inverse`] for an `N`-point DCT (8 to 32), one stage at a time on row
/// vectors: the vertical stage on the rows of `d`, the horizontal stage on
/// the transposed intermediate.
#[inline(always)]
fn inverse_n<const N: usize>(d: &mut [i32], max_x: usize, max_y: usize, bd_shift: u32) {
    let d = &mut d[..N * N];
    let mut a = [[0i32; N]; N];
    let mut b = [[0i32; N]; N];
    // Lanes: the non-zero columns, rounded up to 8 (zero columns are free to
    // compute along).
    let w = ((max_x + 8) & !7).min(N);
    for k in 0..=max_y {
        a[k][..w].copy_from_slice(&d[k * N..k * N + w]);
    }
    idct_lanes::<N>(&a, max_y + 1, &mut b, w);
    // Clip, and transpose into `a`: a[x][y] = b[y][x].
    for y in 0..N {
        for x in 0..w {
            a[x][y] = ((b[y][x] + 64) >> 7).clamp(-32768, 32767);
        }
    }
    idct_lanes::<N>(&a, max_x + 1, &mut b, N);
    let round = 1 << (bd_shift - 1);
    for (y, row) in d.as_chunks_mut::<N>().0.iter_mut().enumerate() {
        for (x, r) in row.iter_mut().enumerate() {
            *r = (b[x][y] + round) >> bd_shift;
        }
    }
}

/// The scalar two-stage transform, for the DST and as the reference.
fn inverse_scalar(d: &mut [i32], n: usize, dst: bool, max_x: usize, max_y: usize, bd_shift: u32) {
    let mut col = [0i32; 32];
    let mut res = [0i32; 32];
    // Vertical: columns 0..=max_x.
    for x in 0..=max_x {
        for y in 0..n {
            col[y] = d[y * n + x];
        }
        if dst {
            idst(&col, &mut res);
        } else {
            idct(n, &col[..n], &mut res[..n], max_y + 1);
        }
        for y in 0..n {
            d[y * n + x] = ((res[y] + 64) >> 7).clamp(-32768, 32767);
        }
    }
    // Horizontal: each row, of which only 0..=max_x are non-zero.
    let round = 1 << (bd_shift - 1);
    for y in 0..n {
        let row = &mut d[y * n..y * n + n];
        col[..n].copy_from_slice(row);
        if dst {
            idst(&col, &mut res);
        } else {
            idct(n, &col[..n], &mut res[..n], max_x + 1);
        }
        for (r, &v) in row.iter_mut().zip(res[..n].iter()) {
            *r = (v + round) >> bd_shift;
        }
    }
}

#[inline(always)]
fn dct4(a: i32, b: i32, c: i32, d: i32) -> [i32; 4] {
    let e0 = 64 * (a + c);
    let e1 = 64 * (a - c);
    let o0 = 83 * b + 36 * d;
    let o1 = 36 * b - 83 * d;
    [e0 + o0, e1 + o1, e1 - o1, e0 - o0]
}

#[inline(always)]
fn dst4(a: i32, b: i32, c: i32, d: i32) -> [i32; 4] {
    [
        29 * a + 74 * b + 84 * c + 55 * d,
        55 * a + 74 * b - 29 * c - 84 * d,
        74 * a - 74 * c + 74 * d,
        84 * a - 74 * b + 55 * c - 29 * d,
    ]
}

/// [`inverse`] for 4x4 blocks.
pub(super) fn inverse4(d: &mut [i32], dst: bool, bd_shift: u32) {
    // One copy per kernel, so that it is inlined (not called through a
    // function pointer).
    if dst {
        inverse4_with(d, dst4, bd_shift);
    } else {
        inverse4_with(d, dct4, bd_shift);
    }
}

#[inline(always)]
fn inverse4_with(d: &mut [i32], f: impl Fn(i32, i32, i32, i32) -> [i32; 4], bd_shift: u32) {
    let d: &mut [i32; 16] = (&mut d[..16]).try_into().unwrap();
    let mut t = [0i32; 16];
    for x in 0..4 {
        let r = f(d[x], d[4 + x], d[8 + x], d[12 + x]);
        for y in 0..4 {
            t[y * 4 + x] = ((r[y] + 64) >> 7).clamp(-32768, 32767);
        }
    }
    let round = 1 << (bd_shift - 1);
    for y in 0..4 {
        let r = f(t[y * 4], t[y * 4 + 1], t[y * 4 + 2], t[y * 4 + 3]);
        for x in 0..4 {
            d[y * 4 + x] = (r[x] + round) >> bd_shift;
        }
    }
}

/// Only a DC coefficient: every residual sample is the same.
pub(super) fn inverse_dc(d: &mut [i32], n: usize, bd_shift: u32) {
    let g = ((d[0] * 64 + 64) >> 7).clamp(-32768, 32767);
    let v = (g * 64 + (1 << (bd_shift - 1))) >> bd_shift;
    d[..n * n].fill(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_rows_match_the_known_ones() {
        assert_eq!(&MAT[8][..4], &[83, 36, -36, -83]);
        assert_eq!(&MAT[4][..8], &[89, 75, 50, 18, -18, -50, -75, -89]);
        assert_eq!(&MAT[1][..4], &[90, 90, 88, 85]);
        assert_eq!(MAT[31][31], -4);
        assert_eq!(&MAT[2][..8], &[90, 87, 80, 70, 57, 43, 25, 9]);
    }

    #[test]
    fn row_transform_matches_the_scalar_one() {
        let mut seed = 7u32;
        for &n in &[8usize, 16, 32] {
            for trial in 0..40 {
                let (mx, my) = if trial < 4 { (n - 1, n - 1) } else { ((trial * 7) % n, (trial * 3) % n) };
                let mut input = vec![0i32; n * n];
                for y in 0..=my {
                    for x in 0..=mx {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        if seed >> 30 != 0 {
                            input[y * n + x] = ((seed >> 8) % 65536) as i32 - 32768;
                        }
                    }
                }
                let mut a = input.clone();
                let mut b = input.clone();
                inverse_scalar(&mut a, n, false, mx, my, 12);
                inverse(&mut b, n, false, mx, my, 12);
                assert_eq!(a, b, "n={n} trial={trial}");
                let mut c = input.clone();
                inverse_rows(&mut c, n, mx, my, 12);
                assert_eq!(a, c, "n={n} trial={trial} (portable)");
            }
        }
    }

    #[test]
    #[ignore]
    fn transform_speed() {
        for &n in &[8usize, 16, 32] {
            for &(mx, my) in &[(n - 1, n - 1), (3, 3), (1, 0)] {
                let input: Vec<i32> = (0..n * n)
                    .map(|i| if i % n <= mx && i / n <= my { (i as i32 * 37) % 200 - 100 } else { 0 })
                    .collect();
                let reps = 200_000 / n;
                let mut t = [0f64; 2];
                for (v, tt) in t.iter_mut().enumerate() {
                    let start = std::time::Instant::now();
                    for _ in 0..reps {
                        let mut d = input.clone();
                        if v == 0 {
                            inverse_scalar(&mut d, n, false, mx, my, 12);
                        } else {
                            inverse(&mut d, n, false, mx, my, 12);
                        }
                        std::hint::black_box(&d);
                    }
                    *tt = start.elapsed().as_nanos() as f64 / reps as f64;
                }
                println!("n={n} max=({mx},{my}): scalar {:.0} ns, rows {:.0} ns", t[0], t[1]);
            }
        }
    }

    #[test]
    fn fast_4x4_matches_the_general_transform() {
        for dst in [false, true] {
            let input: Vec<i32> = (0..16).map(|i| (i * 53 % 41) - 20).collect();
            let mut a = input.clone();
            let mut b = input.clone();
            inverse(&mut a, 4, dst, 3, 3, 12);
            inverse4(&mut b, dst, 12);
            assert_eq!(a, b);
        }
    }

    #[test]
    fn idct_matches_the_matrix() {
        for &n in &[4usize, 8, 16, 32] {
            let input: Vec<i32> = (0..n as i32).map(|i| (i * 37 % 23) - 11).collect();
            let mut out = vec![0; n];
            idct(n, &input, &mut out, n);
            for i in 0..n {
                let mut s = 0;
                for k in 0..n {
                    s += i32::from(MAT[k * (32 / n)][i]) * input[k];
                }
                assert_eq!(out[i], s, "n={n} i={i}");
            }
        }
    }
}
