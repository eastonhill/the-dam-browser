#![allow(unsafe_op_in_unsafe_fn)]
//! Bit-exact x86_64 SIMD (AVX2 + SSE2) kernels for BT.601 limited-range
//! YUV 4:2:0 and NV12 conversion directly into `Canvas::pixels` (`0x00RRGGBB`).
//!
//! Every kernel matches the scalar fixed-point equations in `lib.rs` bit-for-bit:
//! - Unscaled: `y = (Y - 16) * 298`, `u = U - 128`, `v = V - 128`,
//!   `r = ((y + 409*v + 128) >> 8).clamp(0, 255)`,
//!   `g = ((y - 100*u - 208*v + 128) >> 8).clamp(0, 255)`,
//!   `b = ((y + 516*u + 128) >> 8).clamp(0, 255)`.
//! - Scaled bilinear Y:
//!   `top = (y00 << 8) + (y01 - y00) * xf`,
//!   `bot = (y10 << 8) + (y11 - y10) * xf`,
//!   `y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8`.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// Precomputed per-output-pixel horizontal sampling tables for scaled YUV/NV12 rows.
pub(crate) struct ScaledXLut {
    pub sx0: Vec<u32>,
    pub sx1: Vec<u32>,
    /// Interleaved `[256 - xf, xf]` pairs (`len * 2` elements) for `_mm*_madd_epi16`.
    pub xf_weights: Vec<i16>,
    /// Chroma index (`sx0 >> 1` for planar YUV420, `(sx0 >> 1) * 2` for NV12).
    pub cx: Vec<u32>,
}

impl ScaledXLut {
    pub(crate) fn new(sx_start: usize, len: usize, src_w: usize, full_w: usize, nv12: bool) -> Self {
        let max_fx = ((src_w - 1) as u64) * 256;
        let mut sx0 = Vec::with_capacity(len);
        let mut sx1 = Vec::with_capacity(len);
        let mut xf_weights = Vec::with_capacity(len * 2);
        let mut cx = Vec::with_capacity(len);
        for dx in sx_start..sx_start + len {
            let fx = ((dx as u64 * (src_w as u64) * 256) / (full_w as u64)).min(max_fx) as usize;
            let x0 = fx >> 8;
            let x1 = (x0 + 1).min(src_w - 1);
            let xf = (fx & 0xff) as i16;
            sx0.push(x0 as u32);
            sx1.push(x1 as u32);
            xf_weights.push(256 - xf);
            xf_weights.push(xf);
            let c = if nv12 { (x0 >> 1) * 2 } else { x0 >> 1 };
            cx.push(c as u32);
        }
        Self { sx0, sx1, xf_weights, cx }
    }
}

/// Convert an even-aligned span of planar YUV 4:2:0 pixels (`alpha == 255`) using
/// AVX2 (16 px/iter) or SSE2 (8 px/iter). Returns the number of pixels written
/// (always a multiple of 8).
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn yuv420_row_unscaled_opaque(yr: &[u8], ur: &[u8], vr: &[u8], dst: &mut [u32]) -> usize {
    let n = yr.len().min(dst.len());
    if n < 8 {
        return 0;
    }
    debug_assert!(ur.len() >= n / 2 && vr.len() >= n / 2);
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 verified via runtime CPUID check; lengths checked above.
        unsafe { yuv420_row_unscaled_avx2(yr, ur, vr, dst, n) }
    } else {
        // SAFETY: SSE2 is guaranteed on all x86_64 targets; lengths checked above.
        unsafe { yuv420_row_unscaled_sse2(yr, ur, vr, dst, n) }
    }
}

/// Convert an even-aligned span of semi-planar NV12 pixels (`alpha == 255`) using
/// AVX2 (16 px/iter) or SSE2 (8 px/iter). Returns the number of pixels written
/// (always a multiple of 8).
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn nv12_row_unscaled_opaque(yr: &[u8], uvr: &[u8], dst: &mut [u32]) -> usize {
    let n = yr.len().min(dst.len());
    if n < 8 {
        return 0;
    }
    debug_assert!(uvr.len() >= (n / 2) * 2);
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 verified via runtime CPUID check; lengths checked above.
        unsafe { nv12_row_unscaled_avx2(yr, uvr, dst, n) }
    } else {
        // SAFETY: SSE2 is guaranteed on all x86_64 targets; lengths checked above.
        unsafe { nv12_row_unscaled_sse2(yr, uvr, dst, n) }
    }
}

/// Convert a scaled bilinear planar YUV 4:2:0 row (`alpha == 255`).
/// Returns the number of pixels written.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn yuv420_row_scaled_opaque(
    yr0: &[u8],
    yr1: &[u8],
    ur: &[u8],
    vr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
) -> usize {
    let n = dst.len().min(lut.sx0.len());
    if n < 4 {
        return 0;
    }
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 verified via runtime CPUID check; caller validated row slices.
        unsafe { yuv420_row_scaled_avx2(yr0, yr1, ur, vr, lut, yf, dst, n) }
    } else {
        // SAFETY: SSE2 is guaranteed on all x86_64 targets; caller validated row slices.
        unsafe { yuv420_row_scaled_sse2(yr0, yr1, ur, vr, lut, yf, dst, n) }
    }
}

/// Convert a scaled bilinear semi-planar NV12 row (`alpha == 255`).
/// Returns the number of pixels written.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn nv12_row_scaled_opaque(
    yr0: &[u8],
    yr1: &[u8],
    uvr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
) -> usize {
    let n = dst.len().min(lut.sx0.len());
    if n < 4 {
        return 0;
    }
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 verified via runtime CPUID check; caller validated row slices.
        unsafe { nv12_row_scaled_avx2(yr0, yr1, uvr, lut, yf, dst, n) }
    } else {
        // SAFETY: SSE2 is guaranteed on all x86_64 targets; caller validated row slices.
        unsafe { nv12_row_scaled_sse2(yr0, yr1, uvr, lut, yf, dst, n) }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn yuv_store8_sse2(
    y16: __m128i,
    cr4: __m128i,
    cg4: __m128i,
    cb4: __m128i,
    dst: *mut u32,
) {
    let zero = _mm_setzero_si128();
    let c1 = _mm_set1_epi16(1);
    let y_coeff = _mm_setr_epi16(298, 128, 298, 128, 298, 128, 298, 128);

    let y_lo = _mm_madd_epi16(_mm_unpacklo_epi16(y16, c1), y_coeff);
    let y_hi = _mm_madd_epi16(_mm_unpackhi_epi16(y16, c1), y_coeff);

    let cr_lo = _mm_unpacklo_epi32(cr4, cr4);
    let cr_hi = _mm_unpackhi_epi32(cr4, cr4);
    let cg_lo = _mm_unpacklo_epi32(cg4, cg4);
    let cg_hi = _mm_unpackhi_epi32(cg4, cg4);
    let cb_lo = _mm_unpacklo_epi32(cb4, cb4);
    let cb_hi = _mm_unpackhi_epi32(cb4, cb4);

    let r_lo = _mm_srai_epi32(_mm_add_epi32(y_lo, cr_lo), 8);
    let r_hi = _mm_srai_epi32(_mm_add_epi32(y_hi, cr_hi), 8);
    let g_lo = _mm_srai_epi32(_mm_add_epi32(y_lo, cg_lo), 8);
    let g_hi = _mm_srai_epi32(_mm_add_epi32(y_hi, cg_hi), 8);
    let b_lo = _mm_srai_epi32(_mm_add_epi32(y_lo, cb_lo), 8);
    let b_hi = _mm_srai_epi32(_mm_add_epi32(y_hi, cb_hi), 8);

    let r8 = _mm_packus_epi16(_mm_packs_epi32(r_lo, r_hi), zero);
    let g8 = _mm_packus_epi16(_mm_packs_epi32(g_lo, g_hi), zero);
    let b8 = _mm_packus_epi16(_mm_packs_epi32(b_lo, b_hi), zero);

    let bg = _mm_unpacklo_epi8(b8, g8);
    let r0 = _mm_unpacklo_epi8(r8, zero);
    let px0 = _mm_unpacklo_epi16(bg, r0);
    let px1 = _mm_unpackhi_epi16(bg, r0);
    _mm_storeu_si128(dst as *mut __m128i, px0);
    _mm_storeu_si128(dst.add(4) as *mut __m128i, px1);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn yuv420_row_unscaled_sse2(yr: &[u8], ur: &[u8], vr: &[u8], dst: &mut [u32], n: usize) -> usize {
    let zero = _mm_setzero_si128();
    let c16 = _mm_set1_epi16(16);
    let c128 = _mm_set1_epi16(128);
    let cr_coeff = _mm_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0);

    let mut i = 0usize;
    let y_ptr = yr.as_ptr();
    let u_ptr = ur.as_ptr();
    let v_ptr = vr.as_ptr();
    let d_ptr = dst.as_mut_ptr();
    while i + 8 <= n {
        let yv = _mm_loadl_epi64(y_ptr.add(i) as *const __m128i);
        let y16 = _mm_sub_epi16(_mm_unpacklo_epi8(yv, zero), c16);

        let u32_raw = (u_ptr.add(i >> 1) as *const i32).read_unaligned();
        let v32_raw = (v_ptr.add(i >> 1) as *const i32).read_unaligned();
        let uv8 = _mm_unpacklo_epi8(_mm_cvtsi32_si128(u32_raw), _mm_cvtsi32_si128(v32_raw));
        let uv16 = _mm_sub_epi16(_mm_unpacklo_epi8(uv8, zero), c128);

        let cr4 = _mm_madd_epi16(uv16, cr_coeff);
        let cg4 = _mm_madd_epi16(uv16, cg_coeff);
        let cb4 = _mm_madd_epi16(uv16, cb_coeff);

        yuv_store8_sse2(y16, cr4, cg4, cb4, d_ptr.add(i));
        i += 8;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn nv12_row_unscaled_sse2(yr: &[u8], uvr: &[u8], dst: &mut [u32], n: usize) -> usize {
    let zero = _mm_setzero_si128();
    let c16 = _mm_set1_epi16(16);
    let c128 = _mm_set1_epi16(128);
    let cr_coeff = _mm_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0);

    let mut i = 0usize;
    let y_ptr = yr.as_ptr();
    let uv_ptr = uvr.as_ptr();
    let d_ptr = dst.as_mut_ptr();
    while i + 8 <= n {
        let yv = _mm_loadl_epi64(y_ptr.add(i) as *const __m128i);
        let y16 = _mm_sub_epi16(_mm_unpacklo_epi8(yv, zero), c16);

        let uv8 = _mm_loadl_epi64(uv_ptr.add(i) as *const __m128i);
        let uv16 = _mm_sub_epi16(_mm_unpacklo_epi8(uv8, zero), c128);

        let cr4 = _mm_madd_epi16(uv16, cr_coeff);
        let cg4 = _mm_madd_epi16(uv16, cg_coeff);
        let cb4 = _mm_madd_epi16(uv16, cb_coeff);

        yuv_store8_sse2(y16, cr4, cg4, cb4, d_ptr.add(i));
        i += 8;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv_store8_avx2(y_plus_128: __m256i, cr: __m256i, cg: __m256i, cb: __m256i, dst: *mut u32) {
    let zero = _mm256_setzero_si256();
    let c255 = _mm256_set1_epi32(255);
    let r = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(y_plus_128, cr), 8), zero), c255);
    let g = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(y_plus_128, cg), 8), zero), c255);
    let b = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(y_plus_128, cb), 8), zero), c255);
    let px = _mm256_or_si256(_mm256_or_si256(_mm256_slli_epi32(r, 16), _mm256_slli_epi32(g, 8)), b);
    _mm256_storeu_si256(dst as *mut __m256i, px);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv420_row_unscaled_avx2(yr: &[u8], ur: &[u8], vr: &[u8], dst: &mut [u32], n: usize) -> usize {
    let c16 = _mm256_set1_epi32(16);
    let c128_16 = _mm256_set1_epi16(128);
    let c128_32 = _mm256_set1_epi32(128);
    let c298 = _mm256_set1_epi32(298);
    let cr_coeff = _mm256_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm256_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm256_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0);

    let mut i = 0usize;
    let y_ptr = yr.as_ptr();
    let u_ptr = ur.as_ptr();
    let v_ptr = vr.as_ptr();
    let d_ptr = dst.as_mut_ptr();
    while i + 16 <= n {
        let u8_lo = _mm_loadl_epi64(u_ptr.add(i >> 1) as *const __m128i);
        let v8_lo = _mm_loadl_epi64(v_ptr.add(i >> 1) as *const __m128i);
        // 8 pairs [u0,v0 .. u7,v7] as u8 -> i16x16
        let uv8 = _mm_unpacklo_epi8(u8_lo, v8_lo);
        let uv16 = _mm256_sub_epi16(_mm256_cvtepu8_epi16(uv8), c128_16);

        // 8 chroma i32s: low 128 has pairs 0..4 (pixels 0..8), high 128 has pairs 4..8 (pixels 8..16).
        let cr8 = _mm256_madd_epi16(uv16, cr_coeff);
        let cg8 = _mm256_madd_epi16(uv16, cg_coeff);
        let cb8 = _mm256_madd_epi16(uv16, cb_coeff);

        // Duplicate each chroma pair across its 2 luma pixels:
        // lane0: [c0,c0,c1,c1], lane1: [c2,c2,c3,c3] for first 8 pixels.
        let cr_a = _mm256_permutevar8x32_epi32(cr8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));
        let cg_a = _mm256_permutevar8x32_epi32(cg8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));
        let cb_a = _mm256_permutevar8x32_epi32(cb8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));

        let y_a8 = _mm_loadl_epi64(y_ptr.add(i) as *const __m128i);
        let y_a = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(_mm256_cvtepu8_epi32(y_a8), c16), c298), c128_32);
        yuv_store8_avx2(y_a, cr_a, cg_a, cb_a, d_ptr.add(i));

        let cr_b = _mm256_permutevar8x32_epi32(cr8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));
        let cg_b = _mm256_permutevar8x32_epi32(cg8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));
        let cb_b = _mm256_permutevar8x32_epi32(cb8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));

        let y_b8 = _mm_loadl_epi64(y_ptr.add(i + 8) as *const __m128i);
        let y_b = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(_mm256_cvtepu8_epi32(y_b8), c16), c298), c128_32);
        yuv_store8_avx2(y_b, cr_b, cg_b, cb_b, d_ptr.add(i + 8));

        i += 16;
    }
    if i + 8 <= n {
        i += yuv420_row_unscaled_sse2(&yr[i..], &ur[i >> 1..], &vr[i >> 1..], &mut dst[i..], n - i);
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn nv12_row_unscaled_avx2(yr: &[u8], uvr: &[u8], dst: &mut [u32], n: usize) -> usize {
    let c16 = _mm256_set1_epi32(16);
    let c128_16 = _mm256_set1_epi16(128);
    let c128_32 = _mm256_set1_epi32(128);
    let c298 = _mm256_set1_epi32(298);
    let cr_coeff = _mm256_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm256_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm256_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0);

    let mut i = 0usize;
    let y_ptr = yr.as_ptr();
    let uv_ptr = uvr.as_ptr();
    let d_ptr = dst.as_mut_ptr();
    while i + 16 <= n {
        let uv8 = _mm_loadu_si128(uv_ptr.add(i) as *const __m128i);
        let uv16 = _mm256_sub_epi16(_mm256_cvtepu8_epi16(uv8), c128_16);

        let cr8 = _mm256_madd_epi16(uv16, cr_coeff);
        let cg8 = _mm256_madd_epi16(uv16, cg_coeff);
        let cb8 = _mm256_madd_epi16(uv16, cb_coeff);

        let cr_a = _mm256_permutevar8x32_epi32(cr8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));
        let cg_a = _mm256_permutevar8x32_epi32(cg8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));
        let cb_a = _mm256_permutevar8x32_epi32(cb8, _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3));

        let y_a8 = _mm_loadl_epi64(y_ptr.add(i) as *const __m128i);
        let y_a = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(_mm256_cvtepu8_epi32(y_a8), c16), c298), c128_32);
        yuv_store8_avx2(y_a, cr_a, cg_a, cb_a, d_ptr.add(i));

        let cr_b = _mm256_permutevar8x32_epi32(cr8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));
        let cg_b = _mm256_permutevar8x32_epi32(cg8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));
        let cb_b = _mm256_permutevar8x32_epi32(cb8, _mm256_setr_epi32(4, 4, 5, 5, 6, 6, 7, 7));

        let y_b8 = _mm_loadl_epi64(y_ptr.add(i + 8) as *const __m128i);
        let y_b = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(_mm256_cvtepu8_epi32(y_b8), c16), c298), c128_32);
        yuv_store8_avx2(y_b, cr_b, cg_b, cb_b, d_ptr.add(i + 8));

        i += 16;
    }
    if i + 8 <= n {
        i += nv12_row_unscaled_sse2(&yr[i..], &uvr[i..], &mut dst[i..], n - i);
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv420_row_scaled_avx2(
    yr0: &[u8],
    yr1: &[u8],
    ur: &[u8],
    vr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
    n: usize,
) -> usize {
    let c16 = _mm256_set1_epi32(16);
    let c128_16 = _mm256_set1_epi16(128);
    let c128_32 = _mm256_set1_epi32(128);
    let c298 = _mm256_set1_epi32(298);
    let yf_v = _mm256_set1_epi32(yf);
    let cr_coeff = _mm256_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm256_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm256_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0);

    let y0p = yr0.as_ptr();
    let y1p = yr1.as_ptr();
    let up = ur.as_ptr();
    let vp = vr.as_ptr();
    let sx0p = lut.sx0.as_ptr();
    let sx1p = lut.sx1.as_ptr();
    let xfp = lut.xf_weights.as_ptr();
    let cxp = lut.cx.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut i = 0usize;
    while i + 8 <= n {
        let mut y0_arr = [0i16; 16];
        let mut y1_arr = [0i16; 16];
        let mut uv_arr = [0i16; 16];
        for k in 0..8 {
            let x0 = *sx0p.add(i + k) as usize;
            let x1 = *sx1p.add(i + k) as usize;
            let c = *cxp.add(i + k) as usize;
            y0_arr[k * 2] = *y0p.add(x0) as i16;
            y0_arr[k * 2 + 1] = *y0p.add(x1) as i16;
            if yf != 0 {
                y1_arr[k * 2] = *y1p.add(x0) as i16;
                y1_arr[k * 2 + 1] = *y1p.add(x1) as i16;
            }
            uv_arr[k * 2] = *up.add(c) as i16;
            uv_arr[k * 2 + 1] = *vp.add(c) as i16;
        }
        let xf_w = _mm256_loadu_si256(xfp.add(i * 2) as *const __m256i);
        let top = _mm256_madd_epi16(_mm256_loadu_si256(y0_arr.as_ptr() as *const __m256i), xf_w);
        let y_sample = if yf != 0 {
            let bot = _mm256_madd_epi16(_mm256_loadu_si256(y1_arr.as_ptr() as *const __m256i), xf_w);
            let diff = _mm256_sub_epi32(bot, top);
            let interp = _mm256_srai_epi32(_mm256_mullo_epi32(diff, yf_v), 8);
            _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(top, interp), c128_32), 8)
        } else {
            _mm256_srai_epi32(_mm256_add_epi32(top, c128_32), 8)
        };
        let y_plus_128 = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(y_sample, c16), c298), c128_32);
        let uv16 = _mm256_sub_epi16(_mm256_loadu_si256(uv_arr.as_ptr() as *const __m256i), c128_16);
        let cr = _mm256_madd_epi16(uv16, cr_coeff);
        let cg = _mm256_madd_epi16(uv16, cg_coeff);
        let cb = _mm256_madd_epi16(uv16, cb_coeff);
        yuv_store8_avx2(y_plus_128, cr, cg, cb, dp.add(i));
        i += 8;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn nv12_row_scaled_avx2(
    yr0: &[u8],
    yr1: &[u8],
    uvr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
    n: usize,
) -> usize {
    let c16 = _mm256_set1_epi32(16);
    let c128_16 = _mm256_set1_epi16(128);
    let c128_32 = _mm256_set1_epi32(128);
    let c298 = _mm256_set1_epi32(298);
    let yf_v = _mm256_set1_epi32(yf);
    let cr_coeff = _mm256_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm256_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm256_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0, 516, 0);

    let y0p = yr0.as_ptr();
    let y1p = yr1.as_ptr();
    let uvp = uvr.as_ptr();
    let sx0p = lut.sx0.as_ptr();
    let sx1p = lut.sx1.as_ptr();
    let xfp = lut.xf_weights.as_ptr();
    let cxp = lut.cx.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut i = 0usize;
    while i + 8 <= n {
        let mut y0_arr = [0i16; 16];
        let mut y1_arr = [0i16; 16];
        let mut uv_arr = [0i16; 16];
        for k in 0..8 {
            let x0 = *sx0p.add(i + k) as usize;
            let x1 = *sx1p.add(i + k) as usize;
            let c = *cxp.add(i + k) as usize;
            y0_arr[k * 2] = *y0p.add(x0) as i16;
            y0_arr[k * 2 + 1] = *y0p.add(x1) as i16;
            if yf != 0 {
                y1_arr[k * 2] = *y1p.add(x0) as i16;
                y1_arr[k * 2 + 1] = *y1p.add(x1) as i16;
            }
            uv_arr[k * 2] = *uvp.add(c) as i16;
            uv_arr[k * 2 + 1] = *uvp.add(c + 1) as i16;
        }
        let xf_w = _mm256_loadu_si256(xfp.add(i * 2) as *const __m256i);
        let top = _mm256_madd_epi16(_mm256_loadu_si256(y0_arr.as_ptr() as *const __m256i), xf_w);
        let y_sample = if yf != 0 {
            let bot = _mm256_madd_epi16(_mm256_loadu_si256(y1_arr.as_ptr() as *const __m256i), xf_w);
            let diff = _mm256_sub_epi32(bot, top);
            let interp = _mm256_srai_epi32(_mm256_mullo_epi32(diff, yf_v), 8);
            _mm256_srai_epi32(_mm256_add_epi32(_mm256_add_epi32(top, interp), c128_32), 8)
        } else {
            _mm256_srai_epi32(_mm256_add_epi32(top, c128_32), 8)
        };
        let y_plus_128 = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_sub_epi32(y_sample, c16), c298), c128_32);
        let uv16 = _mm256_sub_epi16(_mm256_loadu_si256(uv_arr.as_ptr() as *const __m256i), c128_16);
        let cr = _mm256_madd_epi16(uv16, cr_coeff);
        let cg = _mm256_madd_epi16(uv16, cg_coeff);
        let cb = _mm256_madd_epi16(uv16, cb_coeff);
        yuv_store8_avx2(y_plus_128, cr, cg, cb, dp.add(i));
        i += 8;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scaled_store4_sse2(
    top: __m128i,
    bot: __m128i,
    yf: i32,
    uv16: __m128i,
    dst: *mut u32,
) {
    let zero = _mm_setzero_si128();
    let c16 = _mm_set1_epi32(16);
    let c128 = _mm_set1_epi32(128);
    let y_coeff = _mm_setr_epi16(298, 128, 298, 128, 298, 128, 298, 128);
    let cr_coeff = _mm_setr_epi16(0, 409, 0, 409, 0, 409, 0, 409);
    let cg_coeff = _mm_setr_epi16(-100, -208, -100, -208, -100, -208, -100, -208);
    let cb_coeff = _mm_setr_epi16(516, 0, 516, 0, 516, 0, 516, 0);

    let y_sample = if yf != 0 {
        // Exact `diff * yf` in pure SSE2 via two's-complement split:
        // diff = (diff >> 8) * 256 + (diff & 0xff), where both halves fit in i16.
        let diff = _mm_sub_epi32(bot, top);
        let hi = _mm_srai_epi32(diff, 8);
        let lo = _mm_and_si128(diff, _mm_set1_epi32(0xff));
        let hi_lo = _mm_packs_epi32(hi, lo); // [h0,h1,h2,h3, l0,l1,l2,l3]
        let yf16 = _mm_set1_epi16(yf as i16);
        let hi_yf = _mm_madd_epi16(_mm_unpacklo_epi16(hi_lo, zero), _mm_unpacklo_epi16(yf16, zero));
        let lo_yf = _mm_madd_epi16(_mm_unpackhi_epi16(hi_lo, zero), _mm_unpacklo_epi16(yf16, zero));
        let prod = _mm_add_epi32(_mm_slli_epi32(hi_yf, 8), lo_yf);
        let interp = _mm_srai_epi32(prod, 8);
        _mm_srai_epi32(_mm_add_epi32(_mm_add_epi32(top, interp), c128), 8)
    } else {
        _mm_srai_epi32(_mm_add_epi32(top, c128), 8)
    };

    let y_m16 = _mm_packs_epi32(_mm_sub_epi32(y_sample, c16), zero);
    let y_plus_128 = _mm_madd_epi16(_mm_unpacklo_epi16(y_m16, _mm_set1_epi16(1)), y_coeff);

    let cr = _mm_madd_epi16(uv16, cr_coeff);
    let cg = _mm_madd_epi16(uv16, cg_coeff);
    let cb = _mm_madd_epi16(uv16, cb_coeff);

    let r = _mm_srai_epi32(_mm_add_epi32(y_plus_128, cr), 8);
    let g = _mm_srai_epi32(_mm_add_epi32(y_plus_128, cg), 8);
    let b = _mm_srai_epi32(_mm_add_epi32(y_plus_128, cb), 8);

    let r8 = _mm_packus_epi16(_mm_packs_epi32(r, zero), zero);
    let g8 = _mm_packus_epi16(_mm_packs_epi32(g, zero), zero);
    let b8 = _mm_packus_epi16(_mm_packs_epi32(b, zero), zero);

    let bg = _mm_unpacklo_epi8(b8, g8);
    let r0 = _mm_unpacklo_epi8(r8, zero);
    let px = _mm_unpacklo_epi16(bg, r0);
    _mm_storeu_si128(dst as *mut __m128i, px);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn yuv420_row_scaled_sse2(
    yr0: &[u8],
    yr1: &[u8],
    ur: &[u8],
    vr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
    n: usize,
) -> usize {
    let c128_16 = _mm_set1_epi16(128);
    let y0p = yr0.as_ptr();
    let y1p = yr1.as_ptr();
    let up = ur.as_ptr();
    let vp = vr.as_ptr();
    let sx0p = lut.sx0.as_ptr();
    let sx1p = lut.sx1.as_ptr();
    let xfp = lut.xf_weights.as_ptr();
    let cxp = lut.cx.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut i = 0usize;
    while i + 4 <= n {
        let mut y0_arr = [0i16; 8];
        let mut y1_arr = [0i16; 8];
        let mut uv_arr = [0i16; 8];
        for k in 0..4 {
            let x0 = *sx0p.add(i + k) as usize;
            let x1 = *sx1p.add(i + k) as usize;
            let c = *cxp.add(i + k) as usize;
            y0_arr[k * 2] = *y0p.add(x0) as i16;
            y0_arr[k * 2 + 1] = *y0p.add(x1) as i16;
            if yf != 0 {
                y1_arr[k * 2] = *y1p.add(x0) as i16;
                y1_arr[k * 2 + 1] = *y1p.add(x1) as i16;
            }
            uv_arr[k * 2] = *up.add(c) as i16;
            uv_arr[k * 2 + 1] = *vp.add(c) as i16;
        }
        let xf_w = _mm_loadu_si128(xfp.add(i * 2) as *const __m128i);
        let top = _mm_madd_epi16(_mm_loadu_si128(y0_arr.as_ptr() as *const __m128i), xf_w);
        let bot = if yf != 0 {
            _mm_madd_epi16(_mm_loadu_si128(y1_arr.as_ptr() as *const __m128i), xf_w)
        } else {
            top
        };
        let uv16 = _mm_sub_epi16(_mm_loadu_si128(uv_arr.as_ptr() as *const __m128i), c128_16);
        scaled_store4_sse2(top, bot, yf, uv16, dp.add(i));
        i += 4;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn nv12_row_scaled_sse2(
    yr0: &[u8],
    yr1: &[u8],
    uvr: &[u8],
    lut: &ScaledXLut,
    yf: i32,
    dst: &mut [u32],
    n: usize,
) -> usize {
    let c128_16 = _mm_set1_epi16(128);
    let y0p = yr0.as_ptr();
    let y1p = yr1.as_ptr();
    let uvp = uvr.as_ptr();
    let sx0p = lut.sx0.as_ptr();
    let sx1p = lut.sx1.as_ptr();
    let xfp = lut.xf_weights.as_ptr();
    let cxp = lut.cx.as_ptr();
    let dp = dst.as_mut_ptr();

    let mut i = 0usize;
    while i + 4 <= n {
        let mut y0_arr = [0i16; 8];
        let mut y1_arr = [0i16; 8];
        let mut uv_arr = [0i16; 8];
        for k in 0..4 {
            let x0 = *sx0p.add(i + k) as usize;
            let x1 = *sx1p.add(i + k) as usize;
            let c = *cxp.add(i + k) as usize;
            y0_arr[k * 2] = *y0p.add(x0) as i16;
            y0_arr[k * 2 + 1] = *y0p.add(x1) as i16;
            if yf != 0 {
                y1_arr[k * 2] = *y1p.add(x0) as i16;
                y1_arr[k * 2 + 1] = *y1p.add(x1) as i16;
            }
            uv_arr[k * 2] = *uvp.add(c) as i16;
            uv_arr[k * 2 + 1] = *uvp.add(c + 1) as i16;
        }
        let xf_w = _mm_loadu_si128(xfp.add(i * 2) as *const __m128i);
        let top = _mm_madd_epi16(_mm_loadu_si128(y0_arr.as_ptr() as *const __m128i), xf_w);
        let bot = if yf != 0 {
            _mm_madd_epi16(_mm_loadu_si128(y1_arr.as_ptr() as *const __m128i), xf_w)
        } else {
            top
        };
        let uv16 = _mm_sub_epi16(_mm_loadu_si128(uv_arr.as_ptr() as *const __m128i), c128_16);
        scaled_store4_sse2(top, bot, yf, uv16, dp.add(i));
        i += 4;
    }
    i
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::yuv_rgb;

    fn scalar_unscaled_yuv420(yr: &[u8], ur: &[u8], vr: &[u8]) -> Vec<u32> {
        let mut out = vec![0u32; yr.len()];
        for i in 0..yr.len() {
            let y = (i32::from(yr[i]) - 16) * 298;
            let u = i32::from(ur[i >> 1]) - 128;
            let v = i32::from(vr[i >> 1]) - 128;
            out[i] = yuv_rgb(y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
        }
        out
    }

    fn scalar_scaled_yuv420(yr0: &[u8], yr1: &[u8], ur: &[u8], vr: &[u8], lut: &ScaledXLut, yf: i32) -> Vec<u32> {
        let mut out = vec![0u32; lut.sx0.len()];
        for i in 0..out.len() {
            let sx0 = lut.sx0[i] as usize;
            let sx1 = lut.sx1[i] as usize;
            let xf = i32::from(lut.xf_weights[i * 2 + 1]);
            let cx = lut.cx[i] as usize;
            let y00 = i32::from(yr0[sx0]);
            let y01 = i32::from(yr0[sx1]);
            let y10 = i32::from(yr1[sx0]);
            let y11 = i32::from(yr1[sx1]);
            let top = (y00 << 8) + (y01 - y00) * xf;
            let bot = (y10 << 8) + (y11 - y10) * xf;
            let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
            let y = (y_sample - 16) * 298;
            let u = i32::from(ur[cx]) - 128;
            let v = i32::from(vr[cx]) - 128;
            out[i] = yuv_rgb(y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
        }
        out
    }

    #[test]
    fn sse2_and_avx2_match_scalar_bit_for_bit_across_full_range() {
        // Exercise full 0..=255 range (underflow/overflow clamping, odd/even lengths).
        let n = 256usize;
        let yr0: Vec<u8> = (0..n).map(|i| i as u8).collect();
        let yr1: Vec<u8> = (0..n).map(|i| (255 - i) as u8).collect();
        let ur: Vec<u8> = (0..n / 2).map(|i| ((i * 7 + 3) & 0xff) as u8).collect();
        let vr: Vec<u8> = (0..n / 2).map(|i| ((i * 13 + 251) & 0xff) as u8).collect();
        let mut uvr = Vec::with_capacity(n);
        for i in 0..n / 2 {
            uvr.push(ur[i]);
            uvr.push(vr[i]);
        }

        let expected = scalar_unscaled_yuv420(&yr0, &ur, &vr);
        for len in [8usize, 16, 24, 32, 64, 256] {
            let mut dst = vec![0u32; len];
            let done = unsafe { yuv420_row_unscaled_sse2(&yr0[..len], &ur[..len / 2], &vr[..len / 2], &mut dst, len) };
            assert_eq!(done, len);
            assert_eq!(&dst[..], &expected[..len], "yuv420 sse2 mismatch at len={len}");

            let mut dst_nv = vec![0u32; len];
            let done = unsafe { nv12_row_unscaled_sse2(&yr0[..len], &uvr[..len], &mut dst_nv, len) };
            assert_eq!(done, len);
            assert_eq!(&dst_nv[..], &expected[..len], "nv12 sse2 mismatch at len={len}");

            if std::is_x86_feature_detected!("avx2") {
                let mut dst_a = vec![0u32; len];
                let done = unsafe { yuv420_row_unscaled_avx2(&yr0[..len], &ur[..len / 2], &vr[..len / 2], &mut dst_a, len) };
                assert_eq!(done, len);
                assert_eq!(&dst_a[..], &expected[..len], "yuv420 avx2 mismatch at len={len}");

                let mut dst_anv = vec![0u32; len];
                let done = unsafe { nv12_row_unscaled_avx2(&yr0[..len], &uvr[..len], &mut dst_anv, len) };
                assert_eq!(done, len);
                assert_eq!(&dst_anv[..], &expected[..len], "nv12 avx2 mismatch at len={len}");
            }
        }

        // Scaled bilinear across yf = 0, 1, 128, 255 and upscale/downscale.
        for (full_w, sx_start, out_len) in [(320usize, 0usize, 160usize), (137, 13, 96), (960, 17, 128)] {
            let lut_yuv = ScaledXLut::new(sx_start, out_len, n, full_w, false);
            let lut_nv = ScaledXLut::new(sx_start, out_len, n, full_w, true);
            for yf in [0, 1, 64, 128, 255] {
                let exp = scalar_scaled_yuv420(&yr0, &yr1, &ur, &vr, &lut_yuv, yf);
                let mut dst = vec![0u32; out_len];
                let done = unsafe { yuv420_row_scaled_sse2(&yr0, &yr1, &ur, &vr, &lut_yuv, yf, &mut dst, out_len) };
                assert_eq!(done, out_len);
                assert_eq!(dst, exp, "yuv420 scaled sse2 mismatch full_w={full_w} yf={yf}");

                let mut dst_nv = vec![0u32; out_len];
                let done = unsafe { nv12_row_scaled_sse2(&yr0, &yr1, &uvr, &lut_nv, yf, &mut dst_nv, out_len) };
                assert_eq!(done, out_len);
                assert_eq!(dst_nv, exp, "nv12 scaled sse2 mismatch full_w={full_w} yf={yf}");

                if std::is_x86_feature_detected!("avx2") {
                    let mut dst_a = vec![0u32; out_len];
                    let done = unsafe { yuv420_row_scaled_avx2(&yr0, &yr1, &ur, &vr, &lut_yuv, yf, &mut dst_a, out_len) };
                    assert_eq!(done, out_len);
                    assert_eq!(dst_a, exp, "yuv420 scaled avx2 mismatch full_w={full_w} yf={yf}");

                    let mut dst_anv = vec![0u32; out_len];
                    let done = unsafe { nv12_row_scaled_avx2(&yr0, &yr1, &uvr, &lut_nv, yf, &mut dst_anv, out_len) };
                    assert_eq!(done, out_len);
                    assert_eq!(dst_anv, exp, "nv12 scaled avx2 mismatch full_w={full_w} yf={yf}");
                }
            }
        }
    }
}
