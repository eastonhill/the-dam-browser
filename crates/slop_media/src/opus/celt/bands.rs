//! Band shape coding (RFC 6716 4.3.4, `bands.c`): recursive splitting of
//! bands into halves with a coded energy ratio "theta", PVQ for the
//! leaves, mid/side stereo, time-frequency resolution changes (Haar
//! transforms), spectral folding for bands without pulses, and
//! anti-collapse.
//!
//! The code is generic over [`BandCoder`] so the test encoder can run the
//! very same decisions; every place where encoding differs from decoding
//! goes through a trait method whose decoder version lives here.

use super::alloc::{get_pulses, mode};
use super::tables::*;
use super::vq::{self, SPREAD_AGGRESSIVE};
use crate::opus::range::{BITRES, Coder, RangeDecoder, ilog};

/// What the band coder needs on top of the entropy coder.
pub(crate) trait BandCoder: Coder {
    /// True for the (test-only) encoder.
    const ENCODE: bool;
    /// Codes the shape of `x` with `k` pulses: the decoder reads it and
    /// writes the decoded, normalised vector to `x`. Returns the collapse
    /// mask.
    fn pvq(&mut self, x: &mut [f32], k: usize, spread: usize, blocks: usize, gain: f32) -> u32;
    /// Encoder only: the angle between the two halves (0..=16384).
    fn measure_itheta(&self, _x: &[f32], _y: &[f32], _stereo: bool) -> i32 {
        0
    }
    /// Encoder only: turns L/R into M/S once a stereo theta is chosen.
    fn stereo_prepare(&mut self, _band: usize, _x: &mut [f32], _y: &mut [f32], _itheta: i32) {}
    /// Encoder only: intensity stereo; returns whether to invert phase.
    fn intensity_prepare(
        &mut self,
        _band: usize,
        _x: &mut [f32],
        _y: &mut [f32],
        _itheta: i32,
        _disable_inv: bool,
    ) -> bool {
        false
    }
}

impl BandCoder for RangeDecoder<'_> {
    const ENCODE: bool = false;
    fn pvq(&mut self, x: &mut [f32], k: usize, spread: usize, blocks: usize, gain: f32) -> u32 {
        let n = x.len();
        vq::alg_unquant(x, n, k, spread, blocks, self, gain)
    }
}

/// `1 + 32767*cos(pi/2 * x/16384)` with a bit-exact polynomial
/// (`bitexact_cos`, RFC 6716 4.3.4.3): theta must give identical bit
/// splits on all platforms.
pub fn bitexact_cos(x: i32) -> i32 {
    let tmp = (4096 + x * x) >> 13;
    let x2 = tmp;
    let x2 = (32767 - x2) + frac_mul16(x2, -7651 + frac_mul16(x2, 8277 + frac_mul16(-626, x2)));
    1 + x2
}

/// Q15 multiply with rounding on 16-bit inputs (`FRAC_MUL16`).
fn frac_mul16(a: i32, b: i32) -> i32 {
    (16384 + (a as i16 as i32) * (b as i16 as i32)) >> 15
}

/// log2(isin/icos) in Q11, bit-exact (`bitexact_log2tan`).
pub fn bitexact_log2tan(isin: i32, icos: i32) -> i32 {
    let lc = ilog(icos as u32) as i32;
    let ls = ilog(isin as u32) as i32;
    let icos = icos << (15 - lc);
    let isin = isin << (15 - ls);
    (ls - lc) * (1 << 11) + frac_mul16(isin, frac_mul16(isin, -2597) + 7932)
        - frac_mul16(icos, frac_mul16(icos, -2597) + 7932)
}

/// Integer square root, rounded down.
fn isqrt32(v: u32) -> u32 {
    let mut r = (v as f64).sqrt() as u32;
    while (r as u64) * (r as u64) > v as u64 {
        r -= 1;
    }
    while ((r + 1) as u64) * ((r + 1) as u64) <= v as u64 {
        r += 1;
    }
    r
}

/// Haar transform of pairs `stride` apart (`haar1`): changes time vs
/// frequency resolution.
pub fn haar1(x: &mut [f32], n0: usize, stride: usize) {
    let s = std::f32::consts::FRAC_1_SQRT_2;
    for i in 0..stride {
        for j in 0..n0 / 2 {
            let a = stride * 2 * j + i;
            let b = stride * (2 * j + 1) + i;
            let t1 = s * x[a];
            let t2 = s * x[b];
            x[a] = t1 + t2;
            x[b] = t1 - t2;
        }
    }
}

/// Order of the short blocks after a Hadamard reordering, per stride.
const ORDERY_TABLE: [usize; 30] = [
    1, 0, 3, 0, 2, 1, 7, 0, 4, 3, 6, 1, 5, 2, 15, 0, 8, 7, 12, 3, 11, 4, 14, 1, 9, 6, 13, 2, 10, 5,
];

/// Groups interleaved short-block coefficients block by block.
pub fn deinterleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = vec![0f32; n];
    for i in 0..stride {
        let dst = if hadamard && stride >= 2 { ORDERY_TABLE[stride - 2 + i] } else { i };
        for j in 0..n0 {
            tmp[dst * n0 + j] = x[j * stride + i];
        }
    }
    x[..n].copy_from_slice(&tmp);
}

/// The inverse of [`deinterleave_hadamard`].
pub fn interleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = vec![0f32; n];
    for i in 0..stride {
        let src = if hadamard && stride >= 2 { ORDERY_TABLE[stride - 2 + i] } else { i };
        for j in 0..n0 {
            tmp[j * stride + i] = x[src * n0 + j];
        }
    }
    x[..n].copy_from_slice(&tmp);
}

/// The CELT linear congruential generator (used for noise filling).
pub fn lcg_rand(seed: u32) -> u32 {
    seed.wrapping_mul(1664525).wrapping_add(1013904223)
}

/// Per-frame state shared by the band coding functions (`band_ctx`).
struct BandCtx {
    band: usize,
    intensity: usize,
    spread: usize,
    tf_change: i32,
    remaining_bits: i32,
    seed: u32,
    avoid_split_noise: bool,
    disable_inv: bool,
}

/// Result of coding a split angle.
struct Split {
    inv: bool,
    imid: i32,
    iside: i32,
    delta: i32,
    itheta: i32,
    qalloc: i32,
}

/// Resolution of the split angle (`compute_qn`).
fn compute_qn(n: usize, b: i32, offset: i32, pulse_cap: i32, stereo: bool) -> i32 {
    const EXP2_TABLE8: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let mut n2 = 2 * n as i32 - 1;
    if stereo && n == 2 {
        n2 -= 1;
    }
    // The upper limit guarantees enough bits for one pulse in the side of
    // a stereo split with itheta == 16384.
    let mut qb = (b + n2 * offset) / n2;
    qb = qb.min(b - pulse_cap - (4 << BITRES));
    qb = qb.min(8 << BITRES);
    if qb < (1 << BITRES >> 1) {
        1
    } else {
        let qn = EXP2_TABLE8[(qb & 7) as usize] >> (14 - (qb >> BITRES));
        (qn + 1) >> 1 << 1
    }
}

/// Codes the energy split between two halves (`compute_theta`,
/// RFC 6716 4.3.4.3).
#[allow(clippy::too_many_arguments)]
fn compute_theta<C: BandCoder>(
    ctx: &mut BandCtx,
    ec: &mut C,
    x: &mut [f32],
    y: &mut [f32],
    n: usize,
    b: &mut i32,
    blocks: usize,
    b0: usize,
    lm: i32,
    stereo: bool,
    fill: &mut u32,
) -> Split {
    let m = mode();
    let i = ctx.band;
    // Resolution given to theta.
    let pulse_cap = m.log_n[i] + lm * (1 << BITRES);
    let offset = (pulse_cap >> 1) - if stereo && n == 2 { QTHETA_OFFSET_TWOPHASE } else { QTHETA_OFFSET };
    let mut qn = compute_qn(n, *b, offset, pulse_cap, stereo);
    if stereo && i >= ctx.intensity {
        qn = 1;
    }
    let mut itheta = ec.measure_itheta(x, y, stereo);
    let tell = ec.tell_frac();
    let mut inv = false;
    if qn != 1 {
        if C::ENCODE {
            itheta = (itheta * qn + 8192) >> 14;
            if !stereo && ctx.avoid_split_noise && itheta > 0 && itheta < qn {
                // Avoid a theta that would make the allocation inject
                // noise on one side.
                let unq = itheta * 16384 / qn;
                let imid = bitexact_cos(unq);
                let iside = bitexact_cos(16384 - unq);
                let delta = frac_mul16((n as i32 - 1) << 7, bitexact_log2tan(iside, imid));
                if delta > *b {
                    itheta = qn;
                } else if delta < -*b {
                    itheta = 0;
                }
            }
        }
        let q = qn as u32;
        if stereo && n > 2 {
            // Step PDF: probability 3 up to itheta = 8192, 1 above.
            let p0 = 3u32;
            let x0 = q / 2;
            let ft = p0 * (x0 + 1) + x0;
            let range = move |x: u32| {
                if x <= x0 { (p0 * x, p0 * (x + 1)) } else { ((x - 1 - x0) + (x0 + 1) * p0, (x - x0) + (x0 + 1) * p0) }
            };
            let find = move |fs: u32| if fs < (x0 + 1) * p0 { fs / p0 } else { x0 + 1 + (fs - (x0 + 1) * p0) };
            itheta = ec.freq_symbol(itheta as u32, ft, &range, &find) as i32;
        } else if b0 > 1 || stereo {
            // Uniform PDF.
            itheta = ec.uint(itheta as u32, q + 1) as i32;
        } else {
            // Triangular PDF.
            let h = q >> 1;
            let ft = (h + 1) * (h + 1);
            let range = move |t: u32| {
                if t <= h {
                    let fl = t * (t + 1) >> 1;
                    (fl, fl + t + 1)
                } else {
                    let fs = q + 1 - t;
                    let fl = ft - ((q + 1 - t) * (q + 2 - t) >> 1);
                    (fl, fl + fs)
                }
            };
            let find = move |fm: u32| {
                if fm < (h * (h + 1) >> 1) {
                    (isqrt32(8 * fm + 1) - 1) >> 1
                } else {
                    let v = isqrt32(8 * (ft - fm - 1) + 1);
                    (2 * (q + 1)).saturating_sub(v) >> 1
                }
            };
            itheta = ec.freq_symbol(itheta as u32, ft, &range, &find) as i32;
        }
        itheta = itheta * 16384 / qn;
        if stereo {
            ec.stereo_prepare(i, x, y, itheta);
        }
    } else if stereo {
        inv = ec.intensity_prepare(i, x, y, itheta, ctx.disable_inv);
        inv = if *b > 2 << BITRES && ctx.remaining_bits > 2 << BITRES { ec.bit_logp(inv, 2) } else { false };
        // Phase inversion can be disabled to help downmixing.
        if ctx.disable_inv {
            inv = false;
        }
        itheta = 0;
    }
    let qalloc = ec.tell_frac() - tell;
    *b -= qalloc;

    let (imid, iside, delta);
    if itheta == 0 {
        imid = 32767;
        iside = 0;
        *fill &= (1 << blocks) - 1;
        delta = -16384;
    } else if itheta == 16384 {
        imid = 0;
        iside = 32767;
        *fill &= ((1 << blocks) - 1) << blocks;
        delta = 16384;
    } else {
        imid = bitexact_cos(itheta);
        iside = bitexact_cos(16384 - itheta);
        // The mid/side allocation that minimises the squared error.
        delta = frac_mul16((n as i32 - 1) << 7, bitexact_log2tan(iside, imid));
    }
    Split { inv, imid, iside, delta, itheta, qalloc }
}

/// Bands of a single coefficient: just a sign (`quant_band_n1`).
fn quant_band_n1<C: BandCoder>(
    ctx: &mut BandCtx,
    ec: &mut C,
    x: &mut [f32],
    y: Option<&mut [f32]>,
    lowband_out: Option<&mut [f32]>,
) -> u32 {
    let mut code = |v: &mut f32, ctx: &mut BandCtx| {
        let mut sign = 0;
        if ctx.remaining_bits >= 1 << BITRES {
            sign = ec.bits((*v < 0.0) as u32, 1);
            ctx.remaining_bits -= 1 << BITRES;
        }
        *v = if sign != 0 { -1.0 } else { 1.0 };
    };
    code(&mut x[0], ctx);
    if let Some(y) = y {
        code(&mut y[0], ctx);
    }
    if let Some(out) = lowband_out {
        out[0] = x[0];
    }
    1
}

/// Recursively splits a band until its PVQ codebook is small enough, then
/// codes the leaves (`quant_partition`).
#[allow(clippy::too_many_arguments)]
fn quant_partition<C: BandCoder>(
    ctx: &mut BandCtx,
    ec: &mut C,
    x: &mut [f32],
    n: usize,
    mut b: i32,
    blocks: usize,
    lowband: Option<&mut [f32]>,
    lm: i32,
    gain: f32,
    mut fill: u32,
) -> u32 {
    let m = mode();
    let i = ctx.band;
    let cache = m.cache(lm, i);
    let b0 = blocks;
    // Split when we need 1.5 more bits than the largest codebook gives.
    if lm != -1 && b > cache[cache[0] as usize] as i32 + 12 && n > 2 {
        let n = n >> 1;
        let (x, y) = x.split_at_mut(n);
        let lm = lm - 1;
        if blocks == 1 {
            fill = (fill & 1) | (fill << 1);
        }
        let blocks = (blocks + 1) >> 1;
        let sp = compute_theta(ctx, ec, x, y, n, &mut b, blocks, b0, lm, false, &mut fill);
        let mid = sp.imid as f32 / 32768.0;
        let side = sp.iside as f32 / 32768.0;
        let mut delta = sp.delta;
        // Give more bits to low-energy MDCTs than they would otherwise get.
        if b0 > 1 && (sp.itheta & 0x3fff) != 0 {
            if sp.itheta > 8192 {
                // Rough approximation of pre-echo masking.
                delta -= delta >> (4 - lm);
            } else {
                // Forward masking slope of 1.5 dB per 10 ms.
                delta = 0.min(delta + ((n as i32) << BITRES >> (5 - lm)));
            }
        }
        let mut mbits = 0.max(b.min((b - delta) / 2));
        let mut sbits = b - mbits;
        ctx.remaining_bits -= sp.qalloc;
        let (lb1, lb2) = match lowband {
            Some(l) => {
                let (a, c) = l.split_at_mut(n);
                (Some(a), Some(c))
            }
            None => (None, None),
        };
        let mut rebalance = ctx.remaining_bits;
        let mut cm;
        if mbits >= sbits {
            cm = quant_partition(ctx, ec, x, n, mbits, blocks, lb1, lm, gain * mid, fill);
            rebalance = mbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && sp.itheta != 0 {
                sbits += rebalance - (3 << BITRES);
            }
            cm |= quant_partition(ctx, ec, y, n, sbits, blocks, lb2, lm, gain * side, fill >> blocks)
                << (b0 >> 1);
        } else {
            cm = quant_partition(ctx, ec, y, n, sbits, blocks, lb2, lm, gain * side, fill >> blocks)
                << (b0 >> 1);
            rebalance = sbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && sp.itheta != 16384 {
                mbits += rebalance - (3 << BITRES);
            }
            cm |= quant_partition(ctx, ec, x, n, mbits, blocks, lb1, lm, gain * mid, fill);
        }
        return cm;
    }

    // The basic no-split case.
    let mut q = m.bits2pulses(i, lm, b);
    let mut curr_bits = m.pulses2bits(i, lm, q);
    ctx.remaining_bits -= curr_bits;
    // Never bust the budget.
    while ctx.remaining_bits < 0 && q > 0 {
        ctx.remaining_bits += curr_bits;
        q -= 1;
        curr_bits = m.pulses2bits(i, lm, q);
        ctx.remaining_bits -= curr_bits;
    }
    let x = &mut x[..n];
    if q != 0 {
        let k = get_pulses(q);
        return ec.pvq(x, k, ctx.spread, blocks, gain);
    }
    // No pulses: fill the band anyway (RFC 6716 4.3.4.4, folding).
    let cm_mask = ((1u64 << blocks) - 1) as u32;
    fill &= cm_mask;
    if fill == 0 {
        x.fill(0.0);
        return 0;
    }
    let cm;
    match lowband {
        None => {
            // Noise.
            for v in x.iter_mut() {
                ctx.seed = lcg_rand(ctx.seed);
                *v = ((ctx.seed as i32) >> 20) as f32;
            }
            cm = cm_mask;
        }
        Some(lb) => {
            // Folded spectrum, plus noise about 48 dB down.
            for (v, l) in x.iter_mut().zip(lb.iter()) {
                ctx.seed = lcg_rand(ctx.seed);
                let tmp = if ctx.seed & 0x8000 != 0 { 1.0 / 256.0 } else { -1.0 / 256.0 };
                *v = l + tmp;
            }
            cm = fill;
        }
    }
    vq::renormalise_vector(x, gain);
    cm
}

const BIT_INTERLEAVE_TABLE: [u32; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
const BIT_DEINTERLEAVE_TABLE: [u32; 16] = [
    0x00, 0x03, 0x0C, 0x0F, 0x30, 0x33, 0x3C, 0x3F, 0xC0, 0xC3, 0xCC, 0xCF, 0xF0, 0xF3, 0xFC, 0xFF,
];

/// Codes one band of one channel (or the mid of a stereo band), with the
/// time-frequency adjustments around the partition coder (`quant_band`).
#[allow(clippy::too_many_arguments)]
fn quant_band<C: BandCoder>(
    ctx: &mut BandCtx,
    ec: &mut C,
    x: &mut [f32],
    n: usize,
    b: i32,
    blocks: usize,
    mut lowband: Option<&mut [f32]>,
    lm: i32,
    lowband_out: Option<&mut [f32]>,
    gain: f32,
    mut fill: u32,
) -> u32 {
    let n0 = n;
    let mut n_b = n / blocks;
    let long_blocks = blocks == 1;
    let mut blocks = blocks;
    if n == 1 {
        return quant_band_n1(ctx, ec, x, None, lowband_out);
    }
    let mut tf_change = ctx.tf_change;
    let recombine = tf_change.max(0) as usize;
    // Band recombining to increase frequency resolution.
    for k in 0..recombine {
        if C::ENCODE {
            haar1(x, n >> k, 1 << k);
        }
        if let Some(l) = lowband.as_deref_mut() {
            haar1(l, n >> k, 1 << k);
        }
        fill = BIT_INTERLEAVE_TABLE[(fill & 0xF) as usize] | BIT_INTERLEAVE_TABLE[((fill >> 4) & 0xF) as usize] << 2;
    }
    blocks >>= recombine;
    n_b <<= recombine;
    // Increasing the time resolution.
    let mut time_divide = 0;
    while n_b & 1 == 0 && tf_change < 0 {
        if C::ENCODE {
            haar1(x, n_b, blocks);
        }
        if let Some(l) = lowband.as_deref_mut() {
            haar1(l, n_b, blocks);
        }
        fill |= fill << blocks;
        blocks <<= 1;
        n_b >>= 1;
        time_divide += 1;
        tf_change += 1;
    }
    let b0 = blocks;
    let n_b0 = n_b;
    // Reorganise the samples in time order instead of frequency order.
    if b0 > 1 {
        if C::ENCODE {
            deinterleave_hadamard(x, n_b >> recombine, b0 << recombine, long_blocks);
        }
        if let Some(l) = lowband.as_deref_mut() {
            deinterleave_hadamard(l, n_b >> recombine, b0 << recombine, long_blocks);
        }
    }
    let mut cm = quant_partition(ctx, ec, x, n, b, blocks, lowband, lm, gain, fill);

    // Undo the reorganisation (decoder and resynthesising encoder).
    if b0 > 1 {
        interleave_hadamard(x, n_b >> recombine, b0 << recombine, long_blocks);
    }
    n_b = n_b0;
    blocks = b0;
    for _ in 0..time_divide {
        blocks >>= 1;
        n_b <<= 1;
        cm |= cm >> blocks;
        haar1(x, n_b, blocks);
    }
    for k in 0..recombine {
        cm = BIT_DEINTERLEAVE_TABLE[(cm & 0xF) as usize];
        haar1(x, n0 >> k, 1 << k);
    }
    blocks <<= recombine;
    // Scale the output for later folding.
    if let Some(out) = lowband_out {
        let s = (n0 as f32).sqrt();
        for (o, v) in out.iter_mut().zip(x.iter()).take(n0) {
            *o = s * v;
        }
    }
    cm & (((1u64 << blocks) - 1) as u32)
}

/// Rebuilds L/R from the decoded mid and side (`stereo_merge`).
fn stereo_merge(x: &mut [f32], y: &mut [f32], mid: f32, n: usize) {
    let mut xp = 0f32;
    let mut side = 0f32;
    for j in 0..n {
        xp += y[j] * x[j];
        side += y[j] * y[j];
    }
    // Compensate for the mid normalisation.
    xp *= mid;
    let el = mid * mid + side - 2.0 * xp;
    let er = mid * mid + side + 2.0 * xp;
    if er < 6e-4 || el < 6e-4 {
        y[..n].copy_from_slice(&x[..n]);
        return;
    }
    let lgain = 1.0 / el.sqrt();
    let rgain = 1.0 / er.sqrt();
    for j in 0..n {
        let l = mid * x[j];
        let r = y[j];
        x[j] = lgain * (l - r);
        y[j] = rgain * (l + r);
    }
}

/// Codes a stereo band as mid/side (`quant_band_stereo`).
#[allow(clippy::too_many_arguments)]
fn quant_band_stereo<C: BandCoder>(
    ctx: &mut BandCtx,
    ec: &mut C,
    x: &mut [f32],
    y: &mut [f32],
    n: usize,
    mut b: i32,
    blocks: usize,
    lowband: Option<&mut [f32]>,
    lm: i32,
    lowband_out: Option<&mut [f32]>,
    mut fill: u32,
) -> u32 {
    if n == 1 {
        return quant_band_n1(ctx, ec, x, Some(y), lowband_out);
    }
    let orig_fill = fill;
    let sp = compute_theta(ctx, ec, x, y, n, &mut b, blocks, blocks, lm, true, &mut fill);
    let mid = sp.imid as f32 / 32768.0;
    let side = sp.iside as f32 / 32768.0;
    let mut cm;
    if n == 2 {
        // Mid and side are orthogonal, so the side needs just a sign.
        let mut mbits = b;
        let mut sbits = 0;
        if sp.itheta != 0 && sp.itheta != 16384 {
            sbits = 1 << BITRES;
        }
        mbits -= sbits;
        let swap = sp.itheta > 8192;
        ctx.remaining_bits -= sp.qalloc + sbits;
        {
            let (x2, y2): (&mut [f32], &mut [f32]) = if swap { (&mut *y, &mut *x) } else { (&mut *x, &mut *y) };
            let mut sign = 0;
            if sbits != 0 {
                let want = (x2[0] * y2[1] - x2[1] * y2[0] < 0.0) as u32;
                sign = ec.bits(want, 1);
            }
            let sign = 1.0 - 2.0 * sign as f32;
            // orig_fill: fold the side even if itheta == 16384 cleared fill.
            cm = quant_band(ctx, ec, x2, n, mbits, blocks, lowband, lm, lowband_out, 1.0, orig_fill);
            y2[0] = -sign * x2[1];
            y2[1] = sign * x2[0];
        }
        x[0] *= mid;
        x[1] *= mid;
        y[0] *= side;
        y[1] *= side;
        let t = x[0];
        x[0] = t - y[0];
        y[0] = t + y[0];
        let t = x[1];
        x[1] = t - y[1];
        y[1] = t + y[1];
    } else {
        let mut mbits = 0.max(b.min((b - sp.delta) / 2));
        let mut sbits = b - mbits;
        ctx.remaining_bits -= sp.qalloc;
        let mut rebalance = ctx.remaining_bits;
        if mbits >= sbits {
            // The mid is not scaled: it is needed normalised for folding.
            cm = quant_band(ctx, ec, x, n, mbits, blocks, lowband, lm, lowband_out, 1.0, fill);
            rebalance = mbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && sp.itheta != 0 {
                sbits += rebalance - (3 << BITRES);
            }
            // The high bits of fill are zero for a stereo split: the side
            // is never folded.
            cm |= quant_band(ctx, ec, y, n, sbits, blocks, None, lm, None, side, fill >> blocks);
        } else {
            cm = quant_band(ctx, ec, y, n, sbits, blocks, None, lm, None, side, fill >> blocks);
            rebalance = sbits - (rebalance - ctx.remaining_bits);
            if rebalance > 3 << BITRES && sp.itheta != 16384 {
                mbits += rebalance - (3 << BITRES);
            }
            cm |= quant_band(ctx, ec, x, n, mbits, blocks, lowband, lm, lowband_out, 1.0, fill);
        }
    }
    if n != 2 {
        stereo_merge(x, y, mid, n);
    }
    if sp.inv {
        for v in y[..n].iter_mut() {
            *v = -*v;
        }
    }
    cm
}

/// Parameters of [`quant_all_bands`] that come from the frame header and
/// the allocation.
pub(crate) struct BandParams<'a> {
    pub start: usize,
    pub end: usize,
    pub pulses: &'a [i32; NB_EBANDS],
    pub short_blocks: bool,
    pub spread: usize,
    pub dual_stereo: bool,
    pub intensity: usize,
    pub tf_res: &'a [i32; NB_EBANDS],
    /// Total bits in the frame (1/8 bits), minus the anti-collapse reserve.
    pub total_bits: i32,
    pub balance: i32,
    pub lm: usize,
    pub coded_bands: usize,
    pub disable_inv: bool,
}

/// Codes the shapes of all bands (`quant_all_bands`, RFC 6716 4.3.4).
///
/// `x` (and `y` for stereo) hold the normalised MDCT coefficients of the
/// whole frame (input for the encoder, output for the decoder).
/// `collapse_masks` receives one byte per band and channel.
pub(crate) fn quant_all_bands<C: BandCoder>(
    ec: &mut C,
    p: &BandParams,
    x: &mut [f32],
    mut y: Option<&mut [f32]>,
    collapse_masks: &mut [u8],
    seed: &mut u32,
) {
    let c = if y.is_some() { 2 } else { 1 };
    let m_ = 1usize << p.lm;
    let blocks = if p.short_blocks { m_ } else { 1 };
    let eb = |i: usize| m_ * EBANDS[i];
    let norm_offset = eb(p.start);
    let norm_len = eb(NB_EBANDS - 1) - norm_offset;
    let mut norm = vec![0f32; norm_len];
    let mut norm2 = vec![0f32; norm_len];
    let mut lowband_offset = 0usize;
    let mut update_lowband = true;
    let mut dual_stereo = p.dual_stereo;
    let mut balance = p.balance;
    let mut ctx = BandCtx {
        band: 0,
        intensity: p.intensity,
        spread: p.spread,
        tf_change: 0,
        remaining_bits: 0,
        seed: *seed,
        // Avoid injecting noise in the first band on transients.
        avoid_split_noise: blocks > 1,
        disable_inv: p.disable_inv,
    };
    for i in p.start..p.end {
        ctx.band = i;
        let last = i == p.end - 1;
        let n = eb(i + 1) - eb(i);
        let tell = ec.tell_frac();
        // How many bits this band gets.
        if i != p.start {
            balance -= tell;
        }
        let remaining_bits = p.total_bits - tell - 1;
        ctx.remaining_bits = remaining_bits;
        let b = if i < p.coded_bands {
            let curr_balance = balance / (3.min((p.coded_bands - i) as i32));
            0.max(16383.min((remaining_bits + 1).min(p.pulses[i] + curr_balance)))
        } else {
            0
        };
        if (eb(i) as i32 - n as i32 >= eb(p.start) as i32 || i == p.start + 1)
            && (update_lowband || lowband_offset == 0)
        {
            lowband_offset = i;
        }
        if i == p.start + 1 {
            // Hybrid mode: duplicate enough of the first band to fold the
            // second (copies nothing for CELT-only streams).
            let n1 = eb(p.start + 1) - eb(p.start);
            let n2 = eb(p.start + 2) - eb(p.start + 1);
            if n2 > n1 {
                norm.copy_within(2 * n1 - n2..n1, n1);
                if dual_stereo {
                    norm2.copy_within(2 * n1 - n2..n1, n1);
                }
            }
        }
        let tf_change = p.tf_res[i];
        ctx.tf_change = tf_change;

        // A conservative estimate of the collapse masks of the bands we
        // fold from.
        let mut effective_lowband: Option<usize> = None;
        let (mut x_cm, mut y_cm);
        if lowband_offset != 0 && (p.spread != SPREAD_AGGRESSIVE || blocks > 1 || tf_change < 0) {
            // Never repeat spectral content within one band.
            let eff = (eb(lowband_offset) as i32 - norm_offset as i32 - n as i32).max(0) as usize;
            effective_lowband = Some(eff);
            let mut fold_start = lowband_offset;
            loop {
                fold_start -= 1;
                if !(eb(fold_start) > eff + norm_offset) || fold_start == 0 {
                    break;
                }
            }
            let mut fold_end = lowband_offset - 1;
            loop {
                fold_end += 1;
                if !(fold_end < i && eb(fold_end) < eff + norm_offset + n) {
                    break;
                }
            }
            x_cm = 0u32;
            y_cm = 0u32;
            let mut fold_i = fold_start;
            loop {
                x_cm |= collapse_masks[fold_i * c] as u32;
                y_cm |= collapse_masks[fold_i * c + c - 1] as u32;
                fold_i += 1;
                if fold_i >= fold_end {
                    break;
                }
            }
        } else {
            // Folding from the LCG: all blocks will be non-zero.
            x_cm = ((1u64 << blocks) - 1) as u32;
            y_cm = x_cm;
        }

        if dual_stereo && i == p.intensity {
            // Switch off dual stereo to do intensity.
            dual_stereo = false;
            for j in 0..eb(i) - norm_offset {
                norm[j] = 0.5 * (norm[j] + norm2[j]);
            }
        }
        let band_x = &mut x[eb(i)..eb(i + 1)];
        let out_range = eb(i) - norm_offset..eb(i) - norm_offset + n;
        let mut lowband = effective_lowband.map(|e| norm[e..e + n].to_vec());
        if let (true, Some(yy)) = (dual_stereo, y.as_deref_mut()) {
            let band_y = &mut yy[eb(i)..eb(i + 1)];
            let mut lowband2 = effective_lowband.map(|e| norm2[e..e + n].to_vec());
            let out = if last { None } else { Some(&mut norm[out_range.clone()]) };
            x_cm = quant_band(&mut ctx, ec, band_x, n, b / 2, blocks, lowband.as_deref_mut(), p.lm as i32, out, 1.0, x_cm);
            let out2 = if last { None } else { Some(&mut norm2[out_range]) };
            y_cm =
                quant_band(&mut ctx, ec, band_y, n, b / 2, blocks, lowband2.as_deref_mut(), p.lm as i32, out2, 1.0, y_cm);
        } else {
            let out = if last { None } else { Some(&mut norm[out_range]) };
            if let Some(yy) = y.as_deref_mut() {
                let band_y = &mut yy[eb(i)..eb(i + 1)];
                x_cm = quant_band_stereo(
                    &mut ctx,
                    ec,
                    band_x,
                    band_y,
                    n,
                    b,
                    blocks,
                    lowband.as_deref_mut(),
                    p.lm as i32,
                    out,
                    x_cm | y_cm,
                );
            } else {
                x_cm = quant_band(
                    &mut ctx,
                    ec,
                    band_x,
                    n,
                    b,
                    blocks,
                    lowband.as_deref_mut(),
                    p.lm as i32,
                    out,
                    1.0,
                    x_cm | y_cm,
                );
            }
            y_cm = x_cm;
        }
        collapse_masks[i * c] = x_cm as u8;
        collapse_masks[i * c + c - 1] = y_cm as u8;
        balance += p.pulses[i] + tell;
        // Update the folding position only while we have 1 bit/sample.
        update_lowband = b > (n as i32) << BITRES;
        // Only the first band needs to avoid noise on a split.
        ctx.avoid_split_noise = false;
    }
    *seed = ctx.seed;
}

/// Fills blocks that received no pulses on transients with noise at a level
/// derived from the previous frames (`anti_collapse`, RFC 6716 4.3.5).
#[allow(clippy::too_many_arguments)]
pub fn anti_collapse(
    x: &mut [f32],
    collapse_masks: &[u8],
    lm: usize,
    c: usize,
    size: usize,
    start: usize,
    end: usize,
    log_e: &[f32],
    prev1: &[f32],
    prev2: &[f32],
    pulses: &[i32; NB_EBANDS],
    mut seed: u32,
) {
    for i in start..end {
        let n0 = EBANDS[i + 1] - EBANDS[i];
        // Depth in 1/8 bits.
        let depth = ((1 + pulses[i]) / n0 as i32) >> lm;
        let thresh = 0.5 * (-0.125 * depth as f32).exp2();
        let sqrt_1 = 1.0 / ((n0 << lm) as f32).sqrt();
        for ch in 0..c {
            let mut p1 = prev1[ch * NB_EBANDS + i];
            let mut p2 = prev2[ch * NB_EBANDS + i];
            if c == 1 {
                p1 = p1.max(prev1[NB_EBANDS + i]);
                p2 = p2.max(prev2[NB_EBANDS + i]);
            }
            let ediff = (log_e[ch * NB_EBANDS + i] - p1.min(p2)).max(0.0);
            let mut r = 2.0 * (-ediff).exp2();
            if lm == 3 {
                r *= std::f32::consts::SQRT_2;
            }
            r = thresh.min(r);
            r *= sqrt_1;
            let base = ch * size + (EBANDS[i] << lm);
            let xs = &mut x[base..base + (n0 << lm)];
            let mut renormalize = false;
            for k in 0..1usize << lm {
                // Blocks that collapsed get noise.
                if collapse_masks[i * c + ch] as u32 & (1 << k) == 0 {
                    for j in 0..n0 {
                        seed = lcg_rand(seed);
                        xs[(j << lm) + k] = if seed & 0x8000 != 0 { r } else { -r };
                    }
                    renormalize = true;
                }
            }
            if renormalize {
                vq::renormalise_vector(xs, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitexact_cos_endpoints() {
        // cos(0) and cos(pi/2) in the scaled integer domain.
        // (The coder never calls it at 0 or 16384: those are special cases.)
        assert!(bitexact_cos(100) >= 32760);
        for x in (64..16320).step_by(64) {
            let exact = 32768.0 * (std::f64::consts::PI * x as f64 / 32768.0).cos();
            assert!((bitexact_cos(x) as f64 - exact).abs() < 4.0, "x = {x}");
        }
        let mid = bitexact_cos(8192) as f64 / 32768.0;
        assert!((mid - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-3);
    }

    #[test]
    fn log2tan_is_antisymmetric() {
        let a = bitexact_log2tan(20000, 10000);
        let b = bitexact_log2tan(10000, 20000);
        assert_eq!(a, -b);
        // log2(2) = 1.0 in Q11.
        assert!((a - 2048).abs() < 16);
    }

    #[test]
    fn haar_and_hadamard_invert() {
        let orig: Vec<f32> = (0..32).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut x = orig.clone();
        haar1(&mut x, 32, 1);
        haar1(&mut x, 32, 1);
        for (a, b) in x.iter().zip(&orig) {
            assert!((a - b).abs() < 1e-5);
        }
        for &h in &[false, true] {
            for &stride in &[2usize, 4, 8] {
                let mut x = orig.clone();
                deinterleave_hadamard(&mut x, 32 / stride, stride, h);
                interleave_hadamard(&mut x, 32 / stride, stride, h);
                assert_eq!(x, orig);
            }
        }
    }

    #[test]
    fn qn_is_even_and_bounded() {
        for n in [2usize, 4, 8, 16, 48] {
            for b in (0..2000).step_by(37) {
                let q = compute_qn(n, b, 20, 40, false);
                assert!(q == 1 || (q % 2 == 0 && q <= 256));
            }
        }
    }
}
