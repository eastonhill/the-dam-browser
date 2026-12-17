//! Band energy decoding (RFC 6716 4.3.2, `quant_bands.c`).
//!
//! Energies are log2 amplitudes per band and channel. They are coded in
//! three stages: a coarse 6 dB resolution value with time and frequency
//! prediction and Laplace-distributed residuals, fine bits from the
//! allocation, and a few final bits left over at the end of the frame.

use super::tables::*;
use crate::opus::range::RangeDecoder;

/// Decodes the coarse energies into `old_e` (which holds the previous
/// frame's energies on entry, used for prediction). Layout: channel-major,
/// `NB_EBANDS` per channel.
#[allow(clippy::too_many_arguments)]
pub fn unquant_coarse_energy(
    start: usize,
    end: usize,
    old_e: &mut [f32],
    intra: bool,
    dec: &mut RangeDecoder,
    c: usize,
    lm: usize,
) {
    let prob = &E_PROB_MODEL[lm][intra as usize];
    let mut prev = [0f32; 2];
    let (coef, beta) = if intra { (0.0, BETA_INTRA) } else { (PRED_COEF[lm], BETA_COEF[lm]) };
    let budget = dec.storage() as i32 * 8;
    for i in start..end {
        for ch in 0..c {
            let tell = dec.tell();
            let qi = if budget - tell >= 15 {
                let pi = 2 * i.min(20);
                crate::opus::range::laplace_decode(dec, (prob[pi] as u32) << 7, (prob[pi + 1] as u32) << 6)
            } else if budget - tell >= 2 {
                let q = dec.dec_icdf(&SMALL_ENERGY_ICDF, 2) as i32;
                (q >> 1) ^ -(q & 1)
            } else if budget - tell >= 1 {
                -(dec.dec_bit_logp(1) as i32)
            } else {
                -1
            };
            let q = qi as f32;
            let e = &mut old_e[i + ch * NB_EBANDS];
            *e = e.max(-9.0);
            let tmp = coef * *e + prev[ch] + q;
            *e = tmp;
            prev[ch] = prev[ch] + q - beta * q;
        }
    }
}

/// Adds the fine energy bits (RFC 6716 4.3.2.2).
pub fn unquant_fine_energy(
    start: usize,
    end: usize,
    old_e: &mut [f32],
    fine_quant: &[i32; NB_EBANDS],
    dec: &mut RangeDecoder,
    c: usize,
) {
    for i in start..end {
        let f = fine_quant[i];
        if f <= 0 {
            continue;
        }
        for ch in 0..c {
            let q2 = dec.dec_bits(f as u32);
            let offset = (q2 as f32 + 0.5) * (1 << (14 - f)) as f32 / 16384.0 - 0.5;
            old_e[i + ch * NB_EBANDS] += offset;
        }
    }
}

/// Spends the bits left at the end of the frame on one more fine energy
/// bit per band, by priority (RFC 6716 4.3.2.2).
#[allow(clippy::too_many_arguments)]
pub fn unquant_energy_finalise(
    start: usize,
    end: usize,
    old_e: &mut [f32],
    fine_quant: &[i32; NB_EBANDS],
    fine_priority: &[i32; NB_EBANDS],
    mut bits_left: i32,
    dec: &mut RangeDecoder,
    c: usize,
) {
    for prio in 0..2 {
        let mut i = start;
        while i < end && bits_left >= c as i32 {
            if fine_quant[i] >= MAX_FINE_BITS || fine_priority[i] != prio {
                i += 1;
                continue;
            }
            for ch in 0..c {
                let q2 = dec.dec_bits(1);
                let offset = (q2 as f32 - 0.5) * (1 << (14 - fine_quant[i] - 1)) as f32 / 16384.0;
                old_e[i + ch * NB_EBANDS] += offset;
                bits_left -= 1;
            }
            i += 1;
        }
    }
}
