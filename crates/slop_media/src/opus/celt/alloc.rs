//! CELT bit allocation (RFC 6716 4.3.3, `rate.c`).
//!
//! Both encoder and decoder must derive exactly the same allocation from
//! the few parameters in the bitstream, so this is integer arithmetic
//! copied step by step from the specification. The PVQ "pulse cache"
//! (how many 1/8 bits it costs to code K pulses in N dimensions) and the
//! per-band caps are computed at start-up instead of being copied as large
//! tables: the reference implementation generates its static tables with
//! the same code (`compute_pulse_cache`).

use super::tables::*;
use super::vq::pvq_v_row;
use crate::opus::range::{BITRES, Coder, ilog};
use std::sync::OnceLock;

/// Largest pseudo-pulse index in the cache (K up to `get_pulses(40)` = 128).
const MAX_PSEUDO: usize = 40;
const LOG_MAX_PSEUDO: usize = 6;
/// Interpolation steps between allocation vectors.
const ALLOC_STEPS: u32 = 6;

/// Derived mode data: log2 of band widths, the PVQ bit cache and caps.
pub struct Mode {
    /// log2 of each band's width (at LM=0) in 1/8 bits.
    pub log_n: [i32; NB_EBANDS],
    /// For each LM+1 (0..=4) and band, start of that band size's entry in
    /// `cache_bits`, or -1.
    cache_index: Vec<i32>,
    /// Concatenated entries: `[K_max, bits(1)-1, ..., bits(K_max)-1]` where
    /// bits(k) is the cost of `get_pulses(k)` pulses in 1/8 bits.
    cache_bits: Vec<u8>,
    /// Maximum useful allocation per (LM, channels, band), see `init_caps`.
    caps: Vec<u8>,
}

/// The shared mode, built once.
pub fn mode() -> &'static Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    MODE.get_or_init(Mode::new)
}

/// The number of pulses for pseudo-pulse index `i`: exact up to 8, then
/// growing geometrically (RFC 6716 4.3.4.1).
pub fn get_pulses(i: usize) -> usize {
    if i < 8 { i } else { (8 + (i & 7)) << ((i >> 3) - 1) }
}

/// log2(val) with `frac` fractional bits, rounded up (`log2_frac`).
pub fn log2_frac(val: u32, frac: u32) -> i32 {
    let mut l = ilog(val) as i32;
    if val & val.wrapping_sub(1) != 0 {
        // Normalise to 16+ bits, rounding up.
        let mut v: u32 = if l > 16 { ((val - 1) >> (l - 16)) + 1 } else { val << (16 - l) };
        l = (l - 1) << frac;
        // Always one iteration more than `frac`, since the rounding above
        // may push the integer part up.
        let mut f = frac as i32;
        loop {
            let b = (v >> 16) as i32;
            l += b << f;
            v = (v + b as u32) >> b;
            v = (v * v + 0x7FFF) >> 15;
            if f == 0 {
                break;
            }
            f -= 1;
        }
        l + (v > 0x8000) as i32
    } else {
        // Exact powers of two need no rounding.
        (l - 1) << frac
    }
}

impl Mode {
    fn new() -> Mode {
        let mut log_n = [0i32; NB_EBANDS];
        for (i, l) in log_n.iter_mut().enumerate() {
            *l = log2_frac((EBANDS[i + 1] - EBANDS[i]) as u32, BITRES);
        }
        let nb = NB_EBANDS;
        let lm = MAX_LM;
        let mut cache_index = vec![-1i32; nb * (lm + 2)];
        let mut entries: Vec<(usize, usize, usize)> = Vec::new(); // (N, K, start)
        let mut curr = 0usize;
        // Find all unique band sizes (N = width << i >> 1 for LM = i - 1).
        for i in 0..=lm + 1 {
            for j in 0..nb {
                let n = (EBANDS[j + 1] - EBANDS[j]) << i >> 1;
                let mut found = -1;
                'search: for k in 0..=i {
                    for m in 0..nb {
                        if k == i && m >= j {
                            break;
                        }
                        if n == (EBANDS[m + 1] - EBANDS[m]) << k >> 1 {
                            found = cache_index[k * nb + m];
                            break 'search;
                        }
                    }
                }
                cache_index[i * nb + j] = found;
                if found == -1 && n != 0 {
                    // The largest K whose codebook size fits in 32 bits.
                    let row = pvq_v_row(n, get_pulses(MAX_PSEUDO));
                    let mut k = 0;
                    while k < MAX_PSEUDO && row[get_pulses(k + 1)] <= u32::MAX as u64 {
                        k += 1;
                    }
                    cache_index[i * nb + j] = curr as i32;
                    entries.push((n, k, curr));
                    curr += k + 1;
                }
            }
        }
        let mut cache_bits = vec![0u8; curr];
        for &(n, kmax, start) in &entries {
            let row = pvq_v_row(n, get_pulses(kmax));
            cache_bits[start] = kmax as u8;
            for j in 1..=kmax {
                let v = row[get_pulses(j)] as u32;
                cache_bits[start + j] = (log2_frac(v, BITRES) - 1) as u8;
            }
        }
        let mut m = Mode { log_n, cache_index, cache_bits, caps: Vec::new() };
        m.caps = m.compute_caps();
        m
    }

    /// The cache entry for band `band` at `lm` (which may be -1 for
    /// half-size splits).
    pub fn cache(&self, lm: i32, band: usize) -> &[u8] {
        let idx = self.cache_index[(lm + 1) as usize * NB_EBANDS + band];
        if idx < 0 {
            return &[0];
        }
        let start = idx as usize;
        let len = self.cache_bits[start] as usize + 1;
        &self.cache_bits[start..start + len]
    }

    /// Maximum rate per band at which PVQ still uses all the bits it is
    /// given (the `caps` part of `compute_pulse_cache`).
    fn compute_caps(&self) -> Vec<u8> {
        let nb = NB_EBANDS;
        let mut caps = Vec::with_capacity((MAX_LM + 1) * 2 * nb);
        for i in 0..=MAX_LM as i32 {
            for c in 1..=2i32 {
                for j in 0..nb {
                    let mut n0 = (EBANDS[j + 1] - EBANDS[j]) as i32;
                    let mut max_bits: i32;
                    if n0 << i == 1 {
                        // N=1 bands only have a sign bit and fine bits.
                        max_bits = c * (1 + MAX_FINE_BITS) << BITRES;
                    } else {
                        let mut lm0 = 0i32;
                        if n0 > 2 {
                            // Even bands bigger than 2 can be split once more.
                            n0 >>= 1;
                            lm0 -= 1;
                        } else if n0 <= 1 {
                            // N0=1 bands cannot be split below N=2.
                            lm0 = i.min(1);
                            n0 <<= lm0;
                        }
                        // Cost of the lowest-level PVQ of a fully split band.
                        let pcache = self.cache(lm0, j);
                        max_bits = pcache[pcache[0] as usize] as i32 + 1;
                        // Add the cost of coding the regular splits.
                        let mut n = n0;
                        for k in 0..(i - lm0) {
                            max_bits <<= 1;
                            let offset = ((self.log_n[j] + ((lm0 + k) << BITRES)) >> 1) - QTHETA_OFFSET;
                            // Average cost of theta is 459/512 of qb.
                            let num = 459 * ((2 * n - 1) * offset + max_bits);
                            let den = ((2 * n - 1) << 9) - 459;
                            let qb = ((num + (den >> 1)) / den).min(57);
                            max_bits += qb;
                            n <<= 1;
                        }
                        // And of a stereo split.
                        if c == 2 {
                            max_bits <<= 1;
                            let offset = ((self.log_n[j] + (i << BITRES)) >> 1)
                                - if n == 2 { QTHETA_OFFSET_TWOPHASE } else { QTHETA_OFFSET };
                            let ndof = 2 * n - 1 - (n == 2) as i32;
                            let p = if n == 2 { 512 } else { 487 };
                            let num = p * (max_bits + ndof * offset);
                            let den = (ndof << 9) - p;
                            let qb = ((num + (den >> 1)) / den).min(if n == 2 { 64 } else { 61 });
                            max_bits += qb;
                        }
                        // And the fine energy bits.
                        let ndof = c * n + if c == 2 && n > 2 { 1 } else { 0 };
                        let mut offset = ((self.log_n[j] + (i << BITRES)) >> 1) - FINE_OFFSET;
                        if n == 2 {
                            offset += 1 << BITRES >> 2;
                        }
                        let num = max_bits + ndof * offset;
                        let den = (ndof - 1) << BITRES;
                        let qb = ((num + (den >> 1)) / den).min(MAX_FINE_BITS);
                        max_bits += c * qb << BITRES;
                    }
                    let width = ((EBANDS[j + 1] - EBANDS[j]) as i32) << i;
                    let v = (4 * max_bits / (c * width)) - 64;
                    caps.push(v.clamp(0, 255) as u8);
                }
            }
        }
        caps
    }

    /// Per-band allocation caps in 1/8 bits (`init_caps`).
    pub fn init_caps(&self, lm: usize, c: usize) -> [i32; NB_EBANDS] {
        let mut cap = [0i32; NB_EBANDS];
        for (i, v) in cap.iter_mut().enumerate() {
            let n = ((EBANDS[i + 1] - EBANDS[i]) << lm) as i32;
            let raw = self.caps[NB_EBANDS * (2 * lm + c - 1) + i] as i32;
            *v = (raw + 64) * c as i32 * n >> 2;
        }
        cap
    }

    /// Number of pseudo-pulses that best uses `bits` 1/8 bits
    /// (`bits2pulses`).
    pub fn bits2pulses(&self, band: usize, lm: i32, bits: i32) -> usize {
        let cache = self.cache(lm, band);
        let mut lo = 0usize;
        let mut hi = cache[0] as usize;
        let bits = bits - 1;
        for _ in 0..LOG_MAX_PSEUDO {
            let mid = (lo + hi + 1) >> 1;
            if cache[mid] as i32 >= bits {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let lo_bits = if lo == 0 { -1 } else { cache[lo] as i32 };
        if bits - lo_bits <= cache[hi] as i32 - bits { lo } else { hi }
    }

    /// Cost in 1/8 bits of `pulses` pseudo-pulses (`pulses2bits`).
    pub fn pulses2bits(&self, band: usize, lm: i32, pulses: usize) -> i32 {
        if pulses == 0 { 0 } else { self.cache(lm, band)[pulses] as i32 + 1 }
    }
}

/// Result of the allocation.
pub struct Allocation {
    /// PVQ bits per band (1/8 bits).
    pub pulses: [i32; NB_EBANDS],
    /// Fine energy bits per band.
    pub fine_quant: [i32; NB_EBANDS],
    /// Which bands get a final fine bit first.
    pub fine_priority: [i32; NB_EBANDS],
    /// Bands above this one are skipped (only fine energy).
    pub coded_bands: usize,
    /// First band coded with intensity stereo.
    pub intensity: usize,
    pub dual_stereo: bool,
    /// Bits left over above the caps, rebalanced while coding bands.
    pub balance: i32,
}

/// Computes the allocation and codes the skip / intensity / dual stereo
/// decisions (`clt_compute_allocation`, RFC 6716 4.3.3).
///
/// `intensity` and `dual_stereo` are the encoder's wishes (ignored by the
/// decoder).
#[allow(clippy::too_many_arguments)]
pub fn compute_allocation<C: Coder>(
    m: &Mode,
    start: usize,
    end: usize,
    offsets: &[i32; NB_EBANDS],
    cap: &[i32; NB_EBANDS],
    alloc_trim: i32,
    intensity: usize,
    dual_stereo: bool,
    total: i32,
    c: usize,
    lm: usize,
    ec: &mut C,
) -> Allocation {
    let cc = c as i32;
    let lmi = lm as i32;
    let mut total = total.max(0);
    let mut skip_start = start;
    // Reserve a bit to signal the end of manually skipped bands.
    let skip_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
    total -= skip_rsv;
    // Reserve bits for the intensity and dual stereo parameters.
    let mut intensity_rsv = 0;
    let mut dual_stereo_rsv = 0;
    if c == 2 {
        intensity_rsv = LOG2_FRAC_TABLE[end - start] as i32;
        if intensity_rsv > total {
            intensity_rsv = 0;
        } else {
            total -= intensity_rsv;
            dual_stereo_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
            total -= dual_stereo_rsv;
        }
    }
    let mut bits1 = [0i32; NB_EBANDS];
    let mut bits2 = [0i32; NB_EBANDS];
    let mut thresh = [0i32; NB_EBANDS];
    let mut trim_offset = [0i32; NB_EBANDS];
    let width = |j: usize| (EBANDS[j + 1] - EBANDS[j]) as i32;
    for j in start..end {
        // Below this threshold no PVQ bits are allocated.
        thresh[j] = (cc << BITRES).max((3 * width(j) << lmi << BITRES) >> 4);
        // Tilt of the allocation curve.
        trim_offset[j] = cc * width(j) * (alloc_trim - 5 - lmi) * (end - j - 1) as i32
            * (1 << (lmi + BITRES as i32))
            >> 6;
        // Single-coefficient bands benefit more from coarse energy.
        if width(j) << lmi == 1 {
            trim_offset[j] -= cc << BITRES;
        }
    }
    let alloc = |lvl: usize, j: usize| (cc * width(j) * (BAND_ALLOCATION[lvl][j] as i32)) << lmi >> 2;
    let nb_vectors = BAND_ALLOCATION.len();
    let mut lo = 1usize;
    let mut hi = nb_vectors - 1;
    // Binary search for the highest static allocation that fits.
    loop {
        let mut done = false;
        let mut psum = 0;
        let mid = (lo + hi) >> 1;
        for j in (start..end).rev() {
            let mut bitsj = alloc(mid, j);
            if bitsj > 0 {
                bitsj = (bitsj + trim_offset[j]).max(0);
            }
            bitsj += offsets[j];
            if bitsj >= thresh[j] || done {
                done = true;
                psum += bitsj.min(cap[j]);
            } else if bitsj >= cc << BITRES {
                psum += cc << BITRES;
            }
        }
        if psum > total {
            if mid == 0 {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
        if lo > hi {
            break;
        }
    }
    let hi = lo;
    let lo = lo - 1;
    for j in start..end {
        let mut bits1j = alloc(lo, j);
        let mut bits2j = if hi >= nb_vectors { cap[j] } else { alloc(hi, j) };
        if bits1j > 0 {
            bits1j = (bits1j + trim_offset[j]).max(0);
        }
        if bits2j > 0 {
            bits2j = (bits2j + trim_offset[j]).max(0);
        }
        if lo > 0 {
            bits1j += offsets[j];
        }
        bits2j += offsets[j];
        if offsets[j] > 0 {
            skip_start = j;
        }
        bits2j = (bits2j - bits1j).max(0);
        bits1[j] = bits1j;
        bits2[j] = bits2j;
    }
    interp_bits2pulses(
        m,
        start,
        end,
        skip_start,
        &bits1,
        &bits2,
        &thresh,
        cap,
        total,
        skip_rsv,
        intensity,
        intensity_rsv,
        dual_stereo,
        dual_stereo_rsv,
        c,
        lm,
        ec,
    )
}

#[allow(clippy::too_many_arguments)]
fn interp_bits2pulses<C: Coder>(
    m: &Mode,
    start: usize,
    end: usize,
    skip_start: usize,
    bits1: &[i32; NB_EBANDS],
    bits2: &[i32; NB_EBANDS],
    thresh: &[i32; NB_EBANDS],
    cap: &[i32; NB_EBANDS],
    mut total: i32,
    skip_rsv: i32,
    want_intensity: usize,
    mut intensity_rsv: i32,
    want_dual: bool,
    mut dual_stereo_rsv: i32,
    c: usize,
    lm: usize,
    ec: &mut C,
) -> Allocation {
    let cc = c as i32;
    let alloc_floor = cc << BITRES;
    let stereo = (c > 1) as i32;
    let log_m = (lm as i32) << BITRES;
    let eb = |j: usize| EBANDS[j] as i32;
    let mut bits = [0i32; NB_EBANDS];
    let mut ebits = [0i32; NB_EBANDS];
    let mut fine_priority = [0i32; NB_EBANDS];

    // Bisection between the two allocation vectors, in 1/64 steps.
    let mut lo = 0i32;
    let mut hi = 1i32 << ALLOC_STEPS;
    for _ in 0..ALLOC_STEPS {
        let mid = (lo + hi) >> 1;
        let mut psum = 0;
        let mut done = false;
        for j in (start..end).rev() {
            let tmp = bits1[j] + (mid * bits2[j] >> ALLOC_STEPS);
            if tmp >= thresh[j] || done {
                done = true;
                psum += tmp.min(cap[j]);
            } else if tmp >= alloc_floor {
                psum += alloc_floor;
            }
        }
        if psum > total {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let mut psum = 0;
    let mut done = false;
    for j in (start..end).rev() {
        let mut tmp = bits1[j] + (lo * bits2[j] >> ALLOC_STEPS);
        if tmp < thresh[j] && !done {
            tmp = if tmp >= alloc_floor { alloc_floor } else { 0 };
        } else {
            done = true;
        }
        tmp = tmp.min(cap[j]);
        bits[j] = tmp;
        psum += tmp;
    }

    // Decide which bands to skip, working backwards from the end.
    let mut coded_bands = end;
    loop {
        let j = coded_bands - 1;
        // Never skip the first band, nor a band boosted by dynalloc.
        if j <= skip_start {
            // Give back the bit reserved to end skipping.
            total += skip_rsv;
            break;
        }
        // Left-over bits this band would get, including bits taken back
        // from higher, skipped bands.
        let mut left = total - psum;
        let span = eb(coded_bands) - eb(start);
        let percoeff = left / span;
        left -= span * percoeff;
        let rem = (left - (eb(j) - eb(start))).max(0);
        let band_width = eb(coded_bands) - eb(j);
        let mut band_bits = bits[j] + percoeff * band_width + rem;
        // Only code a skip decision above the threshold; below it the band
        // is skipped without spending a bit.
        if band_bits >= thresh[j].max(alloc_floor + (1 << BITRES)) {
            // The test encoder never skips bands on its own: it always
            // writes "stop here".
            if ec.bit_logp(true, 1) {
                break;
            }
            // A bit was used to skip this band.
            psum += 1 << BITRES;
            band_bits -= 1 << BITRES;
        }
        // Reclaim the bits originally allocated to this band.
        psum -= bits[j] + intensity_rsv;
        if intensity_rsv > 0 {
            intensity_rsv = LOG2_FRAC_TABLE[j - start] as i32;
        }
        psum += intensity_rsv;
        if band_bits >= alloc_floor {
            // Enough for a fine energy bit per channel.
            psum += alloc_floor;
            bits[j] = alloc_floor;
        } else {
            bits[j] = 0;
        }
        coded_bands -= 1;
    }

    // Code the intensity and dual stereo parameters.
    let intensity = if intensity_rsv > 0 {
        let want = want_intensity.clamp(start, coded_bands);
        start + ec.uint((want - start) as u32, (coded_bands + 1 - start) as u32) as usize
    } else {
        0
    };
    if intensity <= start {
        total += dual_stereo_rsv;
        dual_stereo_rsv = 0;
    }
    let dual_stereo = if dual_stereo_rsv > 0 { ec.bit_logp(want_dual, 1) } else { false };

    // Allocate the remaining bits.
    let mut left = total - psum;
    let span = eb(coded_bands) - eb(start);
    let percoeff = left / span;
    left -= span * percoeff;
    for j in start..coded_bands {
        bits[j] += percoeff * (eb(j + 1) - eb(j));
    }
    for j in start..coded_bands {
        let tmp = left.min(eb(j + 1) - eb(j));
        bits[j] += tmp;
        left -= tmp;
    }

    let mut balance = 0;
    let mut j = start;
    while j < coded_bands {
        let n0 = eb(j + 1) - eb(j);
        let n = n0 << lm;
        let bit = bits[j] + balance;
        let mut excess;
        if n > 1 {
            excess = (bit - cap[j]).max(0);
            bits[j] = bit - excess;
            // Compensate for the extra degree of freedom in stereo.
            let den = cc * n + if c == 2 && n > 2 && !dual_stereo && j < intensity { 1 } else { 0 };
            let nclogn = den * (m.log_n[j] + log_m);
            // Fine bits offset by log2(N)/2 + FINE_OFFSET relative to the
            // "fair share" of total/N.
            let mut offset = (nclogn >> 1) - den * FINE_OFFSET;
            // N=2 is the only point that doesn't match the curve.
            if n == 2 {
                offset += den << BITRES >> 2;
            }
            // Changing the offset for the second and third fine bits.
            if bits[j] + offset < den * 2 << BITRES {
                offset += nclogn >> 2;
            } else if bits[j] + offset < den * 3 << BITRES {
                offset += nclogn >> 3;
            }
            // Divide with rounding.
            ebits[j] = (bits[j] + offset + (den << (BITRES - 1))).max(0);
            ebits[j] = (ebits[j] / den) >> BITRES;
            // Make sure not to bust.
            if cc * ebits[j] > (bits[j] >> BITRES) {
                ebits[j] = bits[j] >> stereo >> BITRES;
            }
            // More is useless: that's about as far as PVQ can go.
            ebits[j] = ebits[j].min(MAX_FINE_BITS);
            // Bands rounded down or capped get priority in the final pass.
            fine_priority[j] = (ebits[j] * (den << BITRES) >= bits[j] + offset) as i32;
            // The rest goes to PVQ.
            bits[j] -= cc * ebits[j] << BITRES;
        } else {
            // N=1: all bits go to fine energy except a sign bit.
            excess = (bit - (cc << BITRES)).max(0);
            bits[j] = bit - excess;
            ebits[j] = 0;
            fine_priority[j] = 1;
        }
        // Fine energy can't use the rebalancing in quant_all_bands, so
        // rebalance here.
        if excess > 0 {
            let extra_fine = (excess >> (stereo + BITRES as i32)).min(MAX_FINE_BITS - ebits[j]);
            ebits[j] += extra_fine;
            let extra_bits = extra_fine * cc << BITRES;
            fine_priority[j] = (extra_bits >= excess - balance) as i32;
            excess -= extra_bits;
        }
        balance = excess;
        j += 1;
    }
    // Skipped bands use all their bits for fine energy.
    while j < end {
        ebits[j] = bits[j] >> stereo >> BITRES;
        bits[j] = 0;
        fine_priority[j] = (ebits[j] < 1) as i32;
        j += 1;
    }
    Allocation {
        pulses: bits,
        fine_quant: ebits,
        fine_priority,
        coded_bands,
        intensity,
        dual_stereo,
        balance,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log2_frac_values() {
        assert_eq!(log2_frac(1, 3), 0);
        assert_eq!(log2_frac(2, 3), 8);
        assert_eq!(log2_frac(8, 3), 24);
        // log2(6) = 2.585 -> 20.68 eighths, rounded up.
        assert_eq!(log2_frac(6, 3), 21);
        assert_eq!(log2_frac(22, 3), 36);
    }

    #[test]
    fn log_n_matches_reference() {
        // `logN400` of the reference implementation.
        let expected = [0, 0, 0, 0, 0, 0, 0, 0, 8, 8, 8, 8, 16, 16, 16, 21, 21, 24, 29, 34, 36];
        assert_eq!(mode().log_n, expected);
    }

    #[test]
    fn caps_match_reference_start() {
        // The first row of the reference `cache_caps50` table (LM=0, mono),
        // which this module recomputes instead of copying.
        let expected = [
            224, 224, 224, 224, 224, 224, 224, 224, 160, 160, 160, 160, 185, 185, 185, 178, 178,
            168, 134, 61, 37,
        ];
        assert_eq!(&mode().caps[..21], &expected);
    }

    #[test]
    fn pulse_cache_is_monotonic() {
        let m = mode();
        for lm in -1..=3 {
            for band in 0..NB_EBANDS {
                let c = m.cache(lm, band);
                if (EBANDS[band + 1] - EBANDS[band]) << (lm + 1) >> 1 < 2 {
                    // N=1: every K costs just the sign bit.
                    assert!(c[1..].iter().all(|&v| v == 7));
                    continue;
                }
                // Costs never decrease with more pulses (at the top end of
                // N=2 two pulse counts can round to the same cost).
                for w in c[1..].windows(2) {
                    assert!(w[0] <= w[1], "lm {lm} band {band}");
                }
                // bits2pulses picks a pulse count costing exactly what
                // pulses2bits says.
                for k in 1..c.len() {
                    let b = m.pulses2bits(band, lm, k);
                    let k2 = m.bits2pulses(band, lm, b);
                    assert_eq!(m.pulses2bits(band, lm, k2), b, "lm {lm} band {band} k {k}");
                }
            }
        }
    }
}
