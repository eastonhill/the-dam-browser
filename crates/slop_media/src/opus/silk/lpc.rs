//! From normalized LSF indices to LPC filter coefficients (RFC 6716
//! 4.2.7.5.2 to 4.2.7.5.8), plus the fixed-point helpers that SILK is
//! written in.
//!
//! SILK is specified in integer arithmetic so that every decoder produces
//! the same output. The helpers below are the `silk_SMULWB` family of the
//! reference implementation; they use wrapping arithmetic where the
//! reference relies on two's complement wrap-around, so that malformed
//! streams cannot cause overflow panics.

use super::tables::{LSF_COS_Q12, LSF_ORDERING_10, LSF_ORDERING_16, NlsfCodebook};

/// `(a * (b as i16)) >> 16`.
#[inline]
pub(crate) fn smulwb(a: i32, b: i32) -> i32 {
    ((a as i64 * (b as i16) as i64) >> 16) as i32
}

/// `a + smulwb(b, c)`.
#[inline]
pub(crate) fn smlawb(a: i32, b: i32, c: i32) -> i32 {
    a.wrapping_add(smulwb(b, c))
}

/// `(a * b) >> 16` with a 64-bit product.
#[inline]
pub(crate) fn smulww(a: i32, b: i32) -> i32 {
    ((a as i64 * b as i64) >> 16) as i32
}

/// `(a * b) >> 32` with a 64-bit product.
#[inline]
pub(crate) fn smmul(a: i32, b: i32) -> i32 {
    ((a as i64 * b as i64) >> 32) as i32
}

/// Product of the low 16 bits of both arguments.
#[inline]
pub(crate) fn smulbb(a: i32, b: i32) -> i32 {
    (a as i16 as i32) * (b as i16 as i32)
}

/// Rounding right shift (`silk_RSHIFT_ROUND`).
#[inline]
pub(crate) fn rshift_round(a: i32, shift: u32) -> i32 {
    if shift == 1 { (a >> 1) + (a & 1) } else { ((a >> (shift - 1)) + 1) >> 1 }
}

/// Rounding right shift of a 64-bit value.
#[inline]
pub(crate) fn rshift_round64(a: i64, shift: u32) -> i64 {
    if shift == 1 { (a >> 1) + (a & 1) } else { ((a >> (shift - 1)) + 1) >> 1 }
}

/// Saturates to 16 bits.
#[inline]
pub(crate) fn sat16(a: i32) -> i16 {
    a.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Left shift with saturation (`silk_LSHIFT_SAT32`).
#[inline]
pub(crate) fn lshift_sat32(a: i32, shift: u32) -> i32 {
    let lo = i32::MIN >> shift;
    let hi = i32::MAX >> shift;
    a.clamp(lo, hi) << shift
}

/// Count of leading zeros, 32 for zero (`silk_CLZ32`).
#[inline]
pub(crate) fn clz32(a: i32) -> i32 {
    (a as u32).leading_zeros() as i32
}

/// `silk_LIMIT`: clamps `a` between two limits given in either order.
#[inline]
pub(crate) fn limit(a: i32, l1: i32, l2: i32) -> i32 {
    if l1 > l2 { a.clamp(l2, l1) } else { a.clamp(l1, l2) }
}

/// `a32 / b32` in Q`qres` with about 32 bits of precision
/// (`silk_DIV32_varQ`).
pub(crate) fn div32_varq(a32: i32, b32: i32, qres: i32) -> i32 {
    if b32 == 0 {
        return 0;
    }
    let a_headrm = clz32(a32.wrapping_abs()) - 1;
    let mut a32_nrm = a32.wrapping_shl(a_headrm.max(0) as u32);
    let b_headrm = clz32(b32.wrapping_abs()) - 1;
    let b32_nrm = b32.wrapping_shl(b_headrm.max(0) as u32);
    let den = b32_nrm >> 16;
    if den == 0 {
        return 0;
    }
    // Inverse of b32 with 14 bits of precision.
    let b32_inv = (i32::MAX >> 2) / den;
    // First approximation, then one refinement step.
    let mut result = smulwb(a32_nrm, b32_inv);
    a32_nrm = a32_nrm.wrapping_sub(smmul(b32_nrm, result).wrapping_shl(3));
    result = smlawb(result, a32_nrm, b32_inv);
    let lshift = 29 + a_headrm - b_headrm - qres;
    if lshift < 0 {
        lshift_sat32(result, (-lshift).min(31) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

/// `1 / b32` in Q`qres` (`silk_INVERSE32_varQ`).
pub(crate) fn inverse32_varq(b32: i32, qres: i32) -> i32 {
    if b32 == 0 {
        return i32::MAX;
    }
    let b_headrm = clz32(b32.wrapping_abs()) - 1;
    let b32_nrm = b32.wrapping_shl(b_headrm.max(0) as u32);
    let den = b32_nrm >> 16;
    if den == 0 {
        return 0;
    }
    let b32_inv = (i32::MAX >> 2) / den;
    let mut result = b32_inv.wrapping_shl(16);
    let err_q32 = ((1i32 << 29).wrapping_sub(smulwb(b32_nrm, b32_inv))).wrapping_shl(3);
    result = result.wrapping_add(smulww(err_q32, b32_inv));
    let lshift = 61 - b_headrm - qres;
    if lshift <= 0 {
        lshift_sat32(result, (-lshift).min(31) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

/// `2^(in_log_q7 / 128)`, approximated piecewise (`silk_log2lin`).
pub(crate) fn log2lin(in_log_q7: i32) -> i32 {
    if in_log_q7 < 0 {
        return 0;
    }
    if in_log_q7 >= 3967 {
        return i32::MAX;
    }
    let mut out = 1i32 << (in_log_q7 >> 7);
    let frac_q7 = in_log_q7 & 0x7f;
    let poly = smlawb(frac_q7, smulbb(frac_q7, 128 - frac_q7), -174);
    if in_log_q7 < 2048 {
        out = out.wrapping_add(out.wrapping_mul(poly) >> 7);
    } else {
        out = out.wrapping_add((out >> 7).wrapping_mul(poly));
    }
    out
}

/// Decodes the normalized LSFs (Q15) of one frame from the stage-1 index
/// `i1` and the stage-2 residual indices `i2` (RFC 6716 4.2.7.5.3), then
/// stabilizes them (4.2.7.5.4).
pub(crate) fn nlsf_decode(cb: &NlsfCodebook, i1: usize, i2: &[i32]) -> [i16; 16] {
    let d = cb.order;
    let i1 = i1.min(31);
    let cb1 = &cb.cb1_q8[i1 * d..(i1 + 1) * d];
    let sel = cb.pred_select[i1];

    // Stage-2 residual, from the last coefficient backwards, each
    // predicted from the next one.
    let mut res_q10 = [0i32; 16];
    let mut out_q10 = 0i32;
    for k in (0..d).rev() {
        let pred_q10 = if k + 1 < d {
            let w = cb.pred_q8[(sel[k] - cb.first_pred_letter) as usize][k] as i32;
            smulbb(out_q10, w) >> 8
        } else {
            0
        };
        let mut v = i2[k] << 10;
        if v > 0 {
            v -= 102;
        } else if v < 0 {
            v += 102;
        }
        out_q10 = smlawb(pred_q10, v, cb.step_q16);
        res_q10[k] = out_q10;
    }

    // Inverse-harmonic-mean weights of the stage-1 vector, then the
    // weighted residual added to it.
    let mut nlsf = [0i16; 16];
    for k in 0..d {
        let prev = if k == 0 { 0 } else { cb1[k - 1] as i32 };
        let next = if k + 1 == d { 256 } else { cb1[k + 1] as i32 };
        let cur = cb1[k] as i32;
        let w2_q18 = ((1024 / (cur - prev)) + (1024 / (next - cur))) << 16;
        let i = 32 - (w2_q18 as u32).leading_zeros() as i32;
        let f = (w2_q18 >> (i - 8)) & 127;
        let y = (if i & 1 != 0 { 32768 } else { 46214 }) >> ((32 - i) >> 1);
        let w_q9 = y + ((213 * f * y) >> 16);
        let v = (cur << 7) + (res_q10[k] << 14) / w_q9;
        nlsf[k] = v.clamp(0, 32767) as i16;
    }
    nlsf_stabilize(&mut nlsf[..d], cb.delta_min_q15);
    nlsf
}

/// Enforces the minimum spacing between LSFs (RFC 6716 4.2.7.5.4,
/// `silk_NLSF_stabilize`).
pub(crate) fn nlsf_stabilize(nlsf: &mut [i16], delta_min: &[i32]) {
    let l = nlsf.len();
    for _ in 0..20 {
        // Find the smallest (most negative) spacing violation.
        let mut min_diff = nlsf[0] as i32 - delta_min[0];
        let mut idx = 0;
        for i in 1..l {
            let diff = nlsf[i] as i32 - (nlsf[i - 1] as i32 + delta_min[i]);
            if diff < min_diff {
                min_diff = diff;
                idx = i;
            }
        }
        let diff = (1 << 15) - (nlsf[l - 1] as i32 + delta_min[l]);
        if diff < min_diff {
            min_diff = diff;
            idx = l;
        }
        if min_diff >= 0 {
            return;
        }
        if idx == 0 {
            nlsf[0] = delta_min[0] as i16;
        } else if idx == l {
            nlsf[l - 1] = ((1 << 15) - delta_min[l]) as i16;
        } else {
            let mut min_center = 0;
            for &v in &delta_min[..idx] {
                min_center += v;
            }
            min_center += delta_min[idx] >> 1;
            let mut max_center = 1 << 15;
            for &v in &delta_min[idx + 1..=l] {
                max_center -= v;
            }
            max_center -= delta_min[idx] >> 1;
            let center =
                limit(rshift_round(nlsf[idx - 1] as i32 + nlsf[idx] as i32, 1), min_center, max_center);
            nlsf[idx - 1] = (center - (delta_min[idx] >> 1)) as i16;
            nlsf[idx] = (nlsf[idx - 1] as i32 + delta_min[idx]) as i16;
        }
    }
    // Fallback after 20 rounds: sort and push apart.
    nlsf.sort_unstable();
    nlsf[0] = (nlsf[0] as i32).max(delta_min[0]) as i16;
    for i in 1..l {
        let lo = (nlsf[i - 1] as i32 + delta_min[i]).min(i16::MAX as i32);
        nlsf[i] = (nlsf[i] as i32).max(lo) as i16;
    }
    nlsf[l - 1] = (nlsf[l - 1] as i32).min((1 << 15) - delta_min[l]) as i16;
    for i in (0..l - 1).rev() {
        nlsf[i] = (nlsf[i] as i32).min(nlsf[i + 1] as i32 - delta_min[i + 1]) as i16;
    }
}

/// One of the two polynomials of the LSF to LPC conversion
/// (`silk_NLSF2A_find_poly`): the product of `1 - c z^-1 + z^-2` over
/// every other cosine, Q16.
fn find_poly(out: &mut [i32; 9], c: &[i32], dd: usize) {
    out[0] = 1 << 16;
    out[1] = -c[0];
    for k in 1..dd {
        let f = c[2 * k] as i64;
        out[k + 1] = out[k - 1].wrapping_shl(1).wrapping_sub(rshift_round64(f * out[k] as i64, 16) as i32);
        for n in (2..=k).rev() {
            out[n] = out[n].wrapping_add(out[n - 2].wrapping_sub(rshift_round64(f * out[n - 1] as i64, 16) as i32));
        }
        out[1] = out[1].wrapping_sub(c[2 * k]);
    }
}

/// Bandwidth expansion of 32-bit coefficients (`silk_bwexpander_32`):
/// multiplies coefficient `k` by `chirp^(k+1)`.
fn bwexpander_32(a: &mut [i32], mut chirp_q16: i32) {
    let d = a.len();
    let chirp_minus_one = chirp_q16 - 65536;
    for v in a.iter_mut().take(d - 1) {
        *v = smulww(chirp_q16, *v);
        chirp_q16 += rshift_round(chirp_q16.wrapping_mul(chirp_minus_one), 16);
    }
    a[d - 1] = smulww(chirp_q16, a[d - 1]);
}

/// Converts Q17 coefficients to Q12, bandwidth-expanding them until they
/// fit in 16 bits (RFC 6716 4.2.7.5.7, `silk_LPC_fit`).
fn lpc_fit(out: &mut [i16], a: &mut [i32]) {
    let d = a.len();
    let mut round = 0;
    while round < 10 {
        let mut maxabs = 0i32;
        let mut idx = 0;
        for (k, &v) in a.iter().enumerate() {
            let absval = v.wrapping_abs();
            if absval > maxabs {
                maxabs = absval;
                idx = k;
            }
        }
        maxabs = rshift_round(maxabs, 5);
        if maxabs > i16::MAX as i32 {
            maxabs = maxabs.min(163838);
            let chirp_q16 = 65470 - ((maxabs - i16::MAX as i32) << 14) / ((maxabs * (idx as i32 + 1)) >> 2);
            bwexpander_32(a, chirp_q16);
        } else {
            break;
        }
        round += 1;
    }
    if round == 10 {
        for k in 0..d {
            out[k] = sat16(rshift_round(a[k], 5));
            a[k] = (out[k] as i32) << 5;
        }
    } else {
        for k in 0..d {
            out[k] = rshift_round(a[k], 5) as i16;
        }
    }
}

/// Q24 coefficient limit of the stability check (0.99975).
const A_LIMIT: i32 = 16773022;
/// Smallest inverse prediction gain accepted (1/1e4 in Q30).
const MIN_INV_GAIN_Q30: i32 = 107374;

/// The inverse prediction gain of a Q12 filter in Q30, or 0 if the filter
/// is unstable or its gain too large (RFC 6716 4.2.7.5.8,
/// `silk_LPC_inverse_pred_gain`).
pub(crate) fn lpc_inverse_pred_gain(a_q12: &[i16]) -> i32 {
    let order = a_q12.len();
    let mut a = [0i32; 16];
    let mut dc_resp = 0i32;
    for k in 0..order {
        dc_resp += a_q12[k] as i32;
        a[k] = (a_q12[k] as i32) << 12;
    }
    if dc_resp >= 4096 {
        return 0;
    }
    let mut inv_gain_q30 = 1i32 << 30;
    for k in (1..order).rev() {
        if a[k] > A_LIMIT || a[k] < -A_LIMIT {
            return 0;
        }
        let rc_q31 = -(a[k] << 7);
        let rc_mult1_q30 = (1 << 30) - smmul(rc_q31, rc_q31);
        inv_gain_q30 = smmul(inv_gain_q30, rc_mult1_q30) << 2;
        if inv_gain_q30 < MIN_INV_GAIN_Q30 {
            return 0;
        }
        let mult2q = 32 - clz32(rc_mult1_q30.wrapping_abs());
        let rc_mult2 = inverse32_varq(rc_mult1_q30, mult2q + 30);
        for n in 0..(k + 1) >> 1 {
            let tmp1 = a[n];
            let tmp2 = a[k - n - 1];
            let t = tmp1.saturating_sub(rshift_round64(tmp2 as i64 * rc_q31 as i64, 31) as i32);
            let v1 = rshift_round64(t as i64 * rc_mult2 as i64, mult2q as u32);
            if v1 > i32::MAX as i64 || v1 < i32::MIN as i64 {
                return 0;
            }
            let t = tmp2.saturating_sub(rshift_round64(tmp1 as i64 * rc_q31 as i64, 31) as i32);
            let v2 = rshift_round64(t as i64 * rc_mult2 as i64, mult2q as u32);
            if v2 > i32::MAX as i64 || v2 < i32::MIN as i64 {
                return 0;
            }
            a[n] = v1 as i32;
            a[k - n - 1] = v2 as i32;
        }
    }
    if a[0] > A_LIMIT || a[0] < -A_LIMIT {
        return 0;
    }
    let rc_q31 = -(a[0] << 7);
    let rc_mult1_q30 = (1 << 30) - smmul(rc_q31, rc_q31);
    inv_gain_q30 = smmul(inv_gain_q30, rc_mult1_q30) << 2;
    if inv_gain_q30 < MIN_INV_GAIN_Q30 {
        return 0;
    }
    inv_gain_q30
}

/// Converts normalized LSFs (Q15) to Q12 LPC coefficients, limited in
/// range and in prediction gain (RFC 6716 4.2.7.5.6 to 4.2.7.5.8,
/// `silk_NLSF2A`).
pub(crate) fn nlsf2a(nlsf: &[i16]) -> [i16; 16] {
    let d = nlsf.len();
    let ordering: &[usize] = if d == 16 { &LSF_ORDERING_16 } else { &LSF_ORDERING_10 };
    // 2 cos(LSF) in Q16 (the RFC's c_Q17), by linear interpolation.
    let mut c = [0i32; 16];
    for k in 0..d {
        let n = nlsf[k].max(0) as i32;
        let i = (n >> 8) as usize;
        let f = n & 255;
        let cos = LSF_COS_Q12[i.min(127)];
        let delta = LSF_COS_Q12[(i + 1).min(128)] - cos;
        c[ordering[k]] = ((cos << 8) + delta * f + 4) >> 3;
    }
    let dd = d / 2;
    let mut p = [0i32; 9];
    let mut q = [0i32; 9];
    find_poly(&mut p, &c[0..], dd);
    find_poly(&mut q, &c[1..], dd);
    let mut a32 = [0i32; 16];
    for k in 0..dd {
        let ptmp = p[k + 1].wrapping_add(p[k]);
        let qtmp = q[k + 1].wrapping_sub(q[k]);
        a32[k] = qtmp.wrapping_neg().wrapping_sub(ptmp);
        a32[d - k - 1] = qtmp.wrapping_sub(ptmp);
    }
    let mut a_q12 = [0i16; 16];
    lpc_fit(&mut a_q12[..d], &mut a32[..d]);
    let mut i = 0;
    while lpc_inverse_pred_gain(&a_q12[..d]) == 0 && i < 16 {
        // Too close to unstable: expand the bandwidth further.
        bwexpander_32(&mut a32[..d], 65536 - (2 << i));
        for k in 0..d {
            a_q12[k] = rshift_round(a32[k], 5) as i16;
        }
        i += 1;
    }
    a_q12
}

/// The prediction gain check exactly as RFC 6716 4.2.7.5.8 writes it
/// (the libopus 1.0 form); used by the tests to cross-check
/// [`lpc_inverse_pred_gain`].
#[cfg(test)]
pub(crate) fn rfc_is_stable(a_q12: &[i16]) -> bool {
    let d = a_q12.len();
    let dc: i32 = a_q12.iter().map(|&v| v as i32).sum();
    if dc > 4096 {
        return false;
    }
    let mut a = [0i64; 16];
    for n in 0..d {
        a[n] = (a_q12[n] as i64) << 12;
    }
    let mut inv_gain: i64 = 1 << 30;
    for k in (0..d).rev() {
        if a[k].abs() > 16773022 {
            return false;
        }
        let rc = -(a[k] << 7);
        let div = (1i64 << 30) - ((rc * rc) >> 32);
        inv_gain = ((inv_gain * div) >> 32) << 2;
        if inv_gain < 107374 {
            return false;
        }
        if k > 0 {
            let b1 = 64 - (div as u64).leading_zeros() as i64;
            let b2 = b1 - 16;
            let inv_qb2 = ((1i64 << 29) - 1) / (div >> (b2 + 1));
            let err_q29 = (1i64 << 29) - (((div << (15 - b2)) * inv_qb2) >> 16);
            let gain_qb1 = (inv_qb2 << 16) + ((err_q29 * inv_qb2) >> 13);
            let mut next = [0i64; 16];
            for n in 0..k {
                let num = a[n] - ((a[k - n - 1] * rc + (1 << 30)) >> 31);
                next[n] = (num * gain_qb1 + (1i64 << (b1 - 1))) >> b1;
            }
            a[..k].copy_from_slice(&next[..k]);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_helpers() {
        assert_eq!(rshift_round(5, 1), 3);
        assert_eq!(rshift_round(-5, 1), -2);
        assert_eq!(rshift_round(0x18000, 16), 2);
        assert_eq!(smulwb(1 << 16, -3), -3);
        assert_eq!(log2lin(0), 1);
        assert_eq!(log2lin(128 * 10), 1024);
        assert_eq!(log2lin(128 * 20), 1 << 20);
        // 1/x and a/b against floating point.
        let inv = inverse32_varq(3 << 16, 47) as f64;
        assert!((inv - 2f64.powi(47) / (3.0 * 65536.0)).abs() / inv < 1e-6);
        let q = div32_varq(65536, 3 * 65536, 16) as f64;
        assert!((q - 65536.0 / 3.0).abs() < 2.0);
    }

    #[test]
    fn evenly_spaced_lsfs_give_a_flat_filter() {
        // Evenly spaced LSFs belong to the trivial predictor A(z) = 1.
        let nlsf: Vec<i16> = (1..=10).map(|k| (k * 32768 / 11) as i16).collect();
        let a = nlsf2a(&nlsf);
        assert!(a[..10].iter().all(|&v| v.abs() < 40), "{a:?}");
        assert!(lpc_inverse_pred_gain(&a[..10]) > 1 << 29);
    }

    #[test]
    fn stability_check_agrees_with_rfc_form() {
        // libopus 1.3 computes the inverse prediction gain with a
        // different division than RFC 6716 4.2.7.5.8; both must make the
        // same decisions.
        let mut seed = 7u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        let mut unstable = 0;
        for t in 0..20000 {
            let d = if t % 2 == 0 { 10 } else { 16 };
            let mut a = [0i16; 16];
            // Coefficients of a filter with random poles of radius up to
            // just above 1, multiplied out, in Q12.
            let mut poly = vec![1f64];
            for _ in 0..d / 2 {
                let r = 0.80 + 0.21 * (rnd() % 1000) as f64 / 1000.0;
                let w = std::f64::consts::PI * (rnd() % 1000) as f64 / 1000.0;
                let f = [1.0, -2.0 * r * w.cos(), r * r];
                let mut next = vec![0f64; poly.len() + 2];
                for (i, &p) in poly.iter().enumerate() {
                    for (j, &q) in f.iter().enumerate() {
                        next[i + j] += p * q;
                    }
                }
                poly = next;
            }
            for k in 0..d {
                a[k] = (-poly[k + 1] * 4096.0).round().clamp(-32768.0, 32767.0) as i16;
            }
            let ours = lpc_inverse_pred_gain(&a[..d]) == 0;
            let rfc = !rfc_is_stable(&a[..d]);
            assert_eq!(ours, rfc, "{:?}", &a[..d]);
            unstable += ours as usize;
        }
        // Both outcomes were exercised.
        assert!(unstable > 1000 && unstable < 19000, "{unstable}");
    }

    #[test]
    fn stabilize_enforces_spacing() {
        let delta = [250, 3, 6, 3, 3, 3, 4, 3, 3, 3, 461];
        let mut n = [100i16, 90, 5000, 5001, 9000, 12000, 15000, 20000, 25000, 32700];
        nlsf_stabilize(&mut n, &delta);
        assert!(n[0] as i32 >= 250);
        for i in 1..10 {
            assert!(n[i] as i32 - n[i - 1] as i32 >= delta[i], "{n:?}");
        }
        assert!(32768 - n[9] as i32 >= 461);
    }
}
