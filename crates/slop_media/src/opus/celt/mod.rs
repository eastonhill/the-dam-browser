//! The CELT layer of Opus (RFC 6716 section 4.3): an MDCT codec that
//! codes band energies explicitly and band shapes with pyramid vector
//! quantisation.
//!
//! [`CeltDecoder::decode_frame`] follows `celt_decode_with_ec` of the
//! reference implementation step by step: header flags, coarse energy,
//! time-frequency flags, spreading, dynamic allocation, trim, the bit
//! allocation, fine energy, band shapes, anti-collapse, final energy
//! bits, then synthesis (denormalisation, inverse MDCT, overlap-add), the
//! pitch post-filter and de-emphasis.

pub(crate) mod alloc;
pub(crate) mod bands;
pub(crate) mod energy;
pub(crate) mod mdct;
pub(crate) mod tables;
pub(crate) mod vq;

use crate::opus::range::{BITRES, RangeDecoder};
use alloc::mode;
use bands::{BandParams, quant_all_bands};
use tables::*;

/// Samples of past output kept per channel (for the post-filter, whose
/// period can reach 1022 samples, plus the current frame).
const DECODE_BUFFER_SIZE: usize = 2048;

/// CELT decoder state for one Opus stream (`CELTDecoder`).
pub struct CeltDecoder {
    /// Output channels (1 or 2).
    channels: usize,
    /// Last band to decode (exclusive), set from the Opus bandwidth.
    end: usize,
    /// Per channel: `DECODE_BUFFER_SIZE` samples of history and current
    /// frame, then `OVERLAP` samples of the next frame's overlap-add.
    mem: Vec<Vec<f32>>,
    /// Band energies of the previous frame (log2 amplitude), 2 channels.
    old_band_e: [f32; 2 * NB_EBANDS],
    old_log_e: [f32; 2 * NB_EBANDS],
    old_log_e2: [f32; 2 * NB_EBANDS],
    background_log_e: [f32; 2 * NB_EBANDS],
    postfilter_period: usize,
    postfilter_period_old: usize,
    postfilter_gain: f32,
    postfilter_gain_old: f32,
    postfilter_tapset: usize,
    postfilter_tapset_old: usize,
    /// De-emphasis filter state per channel.
    preemph_mem: [f32; 2],
    /// Final range of the last frame (for conformance checks).
    rng: u32,
    loss_count: u32,
    /// IMDCT plans for 120, 240, 480 and 960 coefficients.
    imdct: Vec<mdct::Imdct>,
    window: [f32; OVERLAP],
}

impl CeltDecoder {
    /// A decoder producing `channels` (1 or 2) output channels.
    pub fn new(channels: usize) -> CeltDecoder {
        let channels = channels.clamp(1, 2);
        CeltDecoder {
            channels,
            end: NB_EBANDS,
            mem: vec![vec![0f32; DECODE_BUFFER_SIZE + OVERLAP]; channels],
            old_band_e: [0.0; 2 * NB_EBANDS],
            old_log_e: [-28.0; 2 * NB_EBANDS],
            old_log_e2: [-28.0; 2 * NB_EBANDS],
            background_log_e: [0.0; 2 * NB_EBANDS],
            postfilter_period: 0,
            postfilter_period_old: 0,
            postfilter_gain: 0.0,
            postfilter_gain_old: 0.0,
            postfilter_tapset: 0,
            postfilter_tapset_old: 0,
            preemph_mem: [0.0; 2],
            rng: 0,
            loss_count: 0,
            imdct: (0..=MAX_LM).map(|lm| mdct::Imdct::new(SHORT_MDCT_SIZE << lm)).collect(),
            window: window(),
        }
    }

    /// Sets the number of coded bands from the Opus bandwidth
    /// (13, 17, 19 or 21).
    pub fn set_end_band(&mut self, end: usize) {
        self.end = end.clamp(1, NB_EBANDS);
    }

    /// The final state of the range decoder after the last frame.
    pub fn final_range(&self) -> u32 {
        self.rng
    }

    /// Forgets all history, as after a seek.
    pub fn reset(&mut self) {
        let fresh = CeltDecoder::new(self.channels);
        let end = self.end;
        *self = fresh;
        self.end = end;
    }

    /// Decodes one CELT frame of `120 << lm` samples per channel coded
    /// with `stream_channels` channels, writing interleaved samples
    /// (nominal range -1..1) to `out`.
    #[cfg(test)]
    pub fn decode_frame(&mut self, data: &[u8], lm: usize, stream_channels: usize, out: &mut [f32]) {
        self.decode_frame_from(data, lm, stream_channels, 0, out);
    }

    /// Like [`CeltDecoder::decode_frame`], coding only bands `start..`
    /// (Opus uses `start = 0` for its redundant 5 ms CELT frames).
    pub fn decode_frame_from(&mut self, data: &[u8], lm: usize, stream_channels: usize, start: usize, out: &mut [f32]) {
        let lm = lm.min(MAX_LM);
        let n = SHORT_MDCT_SIZE << lm;
        if data.len() <= 1 {
            // RFC 6716 4.3: a frame of 0 or 1 bytes is a lost frame.
            self.decode_lost(n, out);
            return;
        }
        let mut dec = RangeDecoder::new(data);
        self.decode_with(&mut dec, data.len(), lm, stream_channels.clamp(1, 2), start, out);
    }

    /// Decodes the CELT part of a hybrid frame (RFC 6716 4.3 with
    /// `start = 17`): the range decoder is shared with the SILK layer that
    /// read the start of the frame, and `len` is the frame size in bytes
    /// without any redundant CELT frame at its end.
    pub fn decode_hybrid(
        &mut self,
        dec: &mut RangeDecoder,
        len: usize,
        lm: usize,
        stream_channels: usize,
        start: usize,
        out: &mut [f32],
    ) {
        let lm = lm.min(MAX_LM);
        if len <= 1 {
            self.decode_lost(SHORT_MDCT_SIZE << lm, out);
            return;
        }
        self.decode_with(dec, len, lm, stream_channels.clamp(1, 2), start.min(self.end - 1), out);
    }

    /// Packet loss: output silence of the right length and clear the
    /// signal memories so the next frame starts cleanly.
    pub fn decode_lost(&mut self, n: usize, out: &mut [f32]) {
        let cc = self.channels;
        for v in out.iter_mut().take(n * cc) {
            *v = 0.0;
        }
        for m in self.mem.iter_mut() {
            m.fill(0.0);
        }
        self.preemph_mem = [0.0; 2];
        self.postfilter_gain = 0.0;
        self.postfilter_gain_old = 0.0;
        self.loss_count = self.loss_count.saturating_add(1);
    }

    fn decode_with(&mut self, dec: &mut RangeDecoder, len: usize, lm: usize, c: usize, start: usize, out: &mut [f32]) {
        let m = mode();
        let cc = self.channels;
        let end = self.end;
        let start = start.min(end - 1);
        let n = SHORT_MDCT_SIZE << lm;
        let big_m = 1usize << lm;

        if c == 1 {
            for i in 0..NB_EBANDS {
                self.old_band_e[i] = self.old_band_e[i].max(self.old_band_e[NB_EBANDS + i]);
            }
        }

        let mut total_bits = (len * 8) as i32;
        let mut tell = dec.tell();
        let silence = if tell >= total_bits {
            true
        } else if tell == 1 {
            dec.dec_bit_logp(15)
        } else {
            false
        };
        if silence {
            // Pretend all remaining bits were read.
            dec.skip_to(total_bits);
            tell = total_bits;
        }

        // Pitch post-filter parameters (RFC 6716 4.3.7.1).
        let mut postfilter_gain = 0.0;
        let mut postfilter_pitch = 0usize;
        let mut postfilter_tapset = 0usize;
        if start == 0 && tell + 16 <= total_bits {
            if dec.dec_bit_logp(1) {
                let octave = dec.dec_uint(6);
                postfilter_pitch = ((16u32 << octave) + dec.dec_bits(4 + octave) - 1) as usize;
                let qg = dec.dec_bits(3);
                if dec.tell() + 2 <= total_bits {
                    postfilter_tapset = dec.dec_icdf(&TAPSET_ICDF, 2);
                }
                postfilter_gain = 0.09375 * (qg + 1) as f32;
            }
            tell = dec.tell();
        }

        let is_transient = if lm > 0 && tell + 3 <= total_bits {
            let t = dec.dec_bit_logp(3);
            tell = dec.tell();
            t
        } else {
            false
        };
        let short_blocks = is_transient;

        // Coarse energy (RFC 6716 4.3.2.1).
        let intra = if tell + 3 <= total_bits { dec.dec_bit_logp(3) } else { false };
        energy::unquant_coarse_energy(start, end, &mut self.old_band_e, intra, dec, c, lm);

        let tf_res = tf_decode(start, end, is_transient, lm, dec);

        tell = dec.tell();
        let spread = if tell + 4 <= total_bits { dec.dec_icdf(&SPREAD_ICDF, 5) } else { vq::SPREAD_NORMAL };

        let cap = m.init_caps(lm, c);

        // Dynamic allocation boosts (RFC 6716 4.3.3).
        let mut offsets = [0i32; NB_EBANDS];
        let mut dynalloc_logp = 6;
        total_bits <<= BITRES;
        let mut tell_frac = dec.tell_frac();
        for i in start..end {
            let width = (c * (EBANDS[i + 1] - EBANDS[i]) << lm) as i32;
            // Quanta of 6 bits, but at most 1 bit/sample and at least
            // 1/8 bit/sample.
            let quanta = (width << BITRES).min((6 << BITRES).max(width));
            let mut loop_logp = dynalloc_logp;
            let mut boost = 0;
            while tell_frac + ((loop_logp as i32) << BITRES) < total_bits && boost < cap[i] {
                let flag = dec.dec_bit_logp(loop_logp);
                tell_frac = dec.tell_frac();
                if !flag {
                    break;
                }
                boost += quanta;
                total_bits -= quanta;
                loop_logp = 1;
            }
            offsets[i] = boost;
            if boost > 0 {
                dynalloc_logp = 2.max(dynalloc_logp - 1);
            }
        }

        let alloc_trim =
            if tell_frac + (6 << BITRES) <= total_bits { dec.dec_icdf(&TRIM_ICDF, 7) as i32 } else { 5 };

        let mut bits = ((len * 8) as i32) << BITRES;
        bits -= dec.tell_frac() + 1;
        let anti_collapse_rsv =
            if is_transient && lm >= 2 && bits >= ((lm as i32 + 2) << BITRES) { 1 << BITRES } else { 0 };
        bits -= anti_collapse_rsv;

        let a = alloc::compute_allocation(m, start, end, &offsets, &cap, alloc_trim, 0, false, bits, c, lm, dec);

        energy::unquant_fine_energy(start, end, &mut self.old_band_e, &a.fine_quant, dec, c);

        // Shift the signal memory by one frame.
        for mem in self.mem.iter_mut() {
            mem.copy_within(n.., 0);
            let len = mem.len();
            mem[DECODE_BUFFER_SIZE - n + OVERLAP..len].fill(0.0);
        }

        // Band shapes (RFC 6716 4.3.4). The noise-folding LCG continues from
        // the previous frame's final range.
        let mut x = vec![0f32; c * n];
        let mut collapse_masks = vec![0u8; c * NB_EBANDS];
        let params = BandParams {
            start,
            end,
            pulses: &a.pulses,
            short_blocks,
            spread,
            dual_stereo: a.dual_stereo,
            intensity: a.intensity,
            tf_res: &tf_res,
            total_bits: ((len * 8) as i32) * (1 << BITRES) - anti_collapse_rsv,
            balance: a.balance,
            lm,
            coded_bands: a.coded_bands,
            disable_inv: false,
        };
        let mut seed = self.rng;
        {
            let (xl, xr) = x.split_at_mut(n);
            let y = if c == 2 { Some(xr) } else { None };
            quant_all_bands(dec, &params, xl, y, &mut collapse_masks, &mut seed);
        }

        let anti_collapse_on = anti_collapse_rsv > 0 && dec.dec_bits(1) != 0;

        let bits_left = (len * 8) as i32 - dec.tell();
        energy::unquant_energy_finalise(
            start,
            end,
            &mut self.old_band_e,
            &a.fine_quant,
            &a.fine_priority,
            bits_left,
            dec,
            c,
        );

        if anti_collapse_on {
            bands::anti_collapse(
                &mut x,
                &collapse_masks,
                lm,
                c,
                n,
                start,
                end,
                &self.old_band_e,
                &self.old_log_e,
                &self.old_log_e2,
                &a.pulses,
                // The reference passes the band-coding LCG state here.
                seed,
            );
        }

        if silence {
            for v in self.old_band_e.iter_mut().take(c * NB_EBANDS) {
                *v = -28.0;
            }
        }

        self.synthesis(&x, n, lm, c, start, end, is_transient, silence);

        // Post-filter, in two parts: the first short block cross-fades from
        // the previous frame's filter, the rest from this frame's.
        let pos = DECODE_BUFFER_SIZE - n;
        self.postfilter_period = self.postfilter_period.max(COMBFILTER_MINPERIOD);
        self.postfilter_period_old = self.postfilter_period_old.max(COMBFILTER_MINPERIOD);
        for ch in 0..cc {
            let mem = &mut self.mem[ch];
            comb_filter(
                mem,
                pos,
                self.postfilter_period_old,
                self.postfilter_period,
                SHORT_MDCT_SIZE,
                self.postfilter_gain_old,
                self.postfilter_gain,
                self.postfilter_tapset_old,
                self.postfilter_tapset,
                &self.window,
            );
            if lm != 0 {
                comb_filter(
                    mem,
                    pos + SHORT_MDCT_SIZE,
                    self.postfilter_period,
                    postfilter_pitch,
                    n - SHORT_MDCT_SIZE,
                    self.postfilter_gain,
                    postfilter_gain,
                    self.postfilter_tapset,
                    postfilter_tapset,
                    &self.window,
                );
            }
        }
        self.postfilter_period_old = self.postfilter_period;
        self.postfilter_gain_old = self.postfilter_gain;
        self.postfilter_tapset_old = self.postfilter_tapset;
        self.postfilter_period = postfilter_pitch;
        self.postfilter_gain = postfilter_gain;
        self.postfilter_tapset = postfilter_tapset;
        if lm != 0 {
            self.postfilter_period_old = self.postfilter_period;
            self.postfilter_gain_old = self.postfilter_gain;
            self.postfilter_tapset_old = self.postfilter_tapset;
        }

        if c == 1 {
            let (a0, a1) = self.old_band_e.split_at_mut(NB_EBANDS);
            a1.copy_from_slice(a0);
        }

        // Energy history for anti-collapse and noise estimation.
        if !is_transient {
            self.old_log_e2 = self.old_log_e;
            self.old_log_e = self.old_band_e;
            let max_increase = if self.loss_count < 10 { big_m as f32 * 0.001 } else { 1.0 };
            for i in 0..2 * NB_EBANDS {
                self.background_log_e[i] =
                    (self.background_log_e[i] + max_increase).min(self.old_band_e[i]);
            }
        } else {
            for i in 0..2 * NB_EBANDS {
                self.old_log_e[i] = self.old_log_e[i].min(self.old_band_e[i]);
            }
        }
        for ch in 0..2 {
            for i in (0..start).chain(end..NB_EBANDS) {
                self.old_band_e[ch * NB_EBANDS + i] = 0.0;
                self.old_log_e[ch * NB_EBANDS + i] = -28.0;
                self.old_log_e2[ch * NB_EBANDS + i] = -28.0;
            }
        }
        self.rng = dec.rng();

        // De-emphasis (the inverse of the encoder's pre-emphasis) and
        // scaling to the nominal -1..1 range.
        for ch in 0..cc {
            let mut mm = self.preemph_mem[ch];
            let mem = &self.mem[ch];
            for j in 0..n {
                let tmp = mem[pos + j] + 1e-30 + mm;
                mm = PREEMPH * tmp;
                if let Some(o) = out.get_mut(j * cc + ch) {
                    *o = tmp * (1.0 / 32768.0);
                }
            }
            self.preemph_mem[ch] = mm;
        }
        self.loss_count = 0;
    }

    /// Denormalises the bands, runs the inverse MDCTs and overlap-adds into
    /// the signal memory (`celt_synthesis`).
    #[allow(clippy::too_many_arguments)]
    fn synthesis(
        &mut self,
        x: &[f32],
        n: usize,
        lm: usize,
        c: usize,
        start: usize,
        end: usize,
        is_transient: bool,
        silence: bool,
    ) {
        let cc = self.channels;
        let blocks = if is_transient { 1usize << lm } else { 1 };
        let nb = n / blocks;
        let mut freq = vec![0f32; n];
        let add_channel = |dst: usize, freq: &[f32], this: &mut CeltDecoder| {
            let plan = &this.imdct[if is_transient { 0 } else { lm }];
            let mut y = vec![0f32; 2 * nb];
            let pad = (nb - OVERLAP) / 2;
            let mem = &mut this.mem[dst];
            let base = DECODE_BUFFER_SIZE - n;
            for b in 0..blocks {
                plan.inverse(&freq[b..], blocks, &mut y);
                let o = base + nb * b;
                for t in 0..nb + OVERLAP {
                    let w = if t < OVERLAP {
                        this.window[t]
                    } else if t < nb {
                        1.0
                    } else {
                        this.window[nb + OVERLAP - 1 - t]
                    };
                    mem[o + t] += y[pad + t] * w;
                }
            }
        };
        if cc == 2 && c == 1 {
            denormalise_bands(&x[..n], &mut freq, &self.old_band_e[..NB_EBANDS], start, end, lm, silence);
            add_channel(0, &freq, self);
            add_channel(1, &freq, self);
        } else if cc == 1 && c == 2 {
            // Downmix a stereo stream to mono.
            let mut freq2 = vec![0f32; n];
            denormalise_bands(&x[..n], &mut freq, &self.old_band_e[..NB_EBANDS], start, end, lm, silence);
            denormalise_bands(&x[n..], &mut freq2, &self.old_band_e[NB_EBANDS..], start, end, lm, silence);
            for (a, b) in freq.iter_mut().zip(&freq2) {
                *a = 0.5 * *a + 0.5 * b;
            }
            add_channel(0, &freq, self);
        } else {
            for ch in 0..cc {
                denormalise_bands(
                    &x[ch * n..(ch + 1) * n],
                    &mut freq,
                    &self.old_band_e[ch * NB_EBANDS..(ch + 1) * NB_EBANDS],
                    start,
                    end,
                    lm,
                    silence,
                );
                add_channel(ch, &freq, self);
            }
        }
    }
}

/// Multiplies the unit-norm band shapes by the band amplitudes
/// (`denormalise_bands`, RFC 6716 4.3.6).
fn denormalise_bands(
    x: &[f32],
    freq: &mut [f32],
    band_log_e: &[f32],
    start: usize,
    end: usize,
    lm: usize,
    silence: bool,
) {
    let m = 1usize << lm;
    freq.fill(0.0);
    if silence {
        return;
    }
    for i in start..end {
        let lg = band_log_e[i] + E_MEANS[i];
        let g = lg.min(32.0).exp2();
        for j in m * EBANDS[i]..m * EBANDS[i + 1] {
            freq[j] = x[j] * g;
        }
    }
}

/// Decodes the per-band time-frequency resolution changes
/// (`tf_decode`, RFC 6716 4.3.4.5).
fn tf_decode(start: usize, end: usize, is_transient: bool, lm: usize, dec: &mut RangeDecoder) -> [i32; NB_EBANDS] {
    let mut tf_res = [0i32; NB_EBANDS];
    let mut budget = dec.storage() as i32 * 8;
    let mut tell = dec.tell();
    let mut logp = if is_transient { 2 } else { 4 };
    let tf_select_rsv = lm > 0 && tell + logp + 1 <= budget;
    budget -= tf_select_rsv as i32;
    let mut tf_changed = 0;
    let mut curr = 0;
    for v in tf_res.iter_mut().take(end).skip(start) {
        if tell + logp <= budget {
            curr ^= dec.dec_bit_logp(logp as u32) as i32;
            tell = dec.tell();
            tf_changed |= curr;
        }
        *v = curr;
        logp = if is_transient { 4 } else { 5 };
    }
    let t = 4 * is_transient as usize;
    let mut tf_select = 0;
    if tf_select_rsv
        && TF_SELECT_TABLE[lm][t + tf_changed as usize] != TF_SELECT_TABLE[lm][t + 2 + tf_changed as usize]
    {
        tf_select = dec.dec_bit_logp(1) as usize;
    }
    for v in tf_res.iter_mut().take(end).skip(start) {
        *v = TF_SELECT_TABLE[lm][t + 2 * tf_select + *v as usize] as i32;
    }
    tf_res
}

/// The pitch post-filter (RFC 6716 4.3.7.1, `comb_filter`), applied in
/// place to `buf[pos..pos + n]`. It is an IIR comb filter
/// `y[i] = x[i] + g * (taps around y[i - T])`; when the parameters change,
/// the first `OVERLAP` samples cross-fade between the old and new filters
/// with the squared window.
#[allow(clippy::too_many_arguments)]
pub(crate) fn comb_filter(
    buf: &mut [f32],
    pos: usize,
    t0: usize,
    t1: usize,
    n: usize,
    g0: f32,
    g1: f32,
    tapset0: usize,
    tapset1: usize,
    window: &[f32; OVERLAP],
) {
    if g0 == 0.0 && g1 == 0.0 {
        return;
    }
    // Periods below the minimum only happen with zero gain; clamp so we
    // never read before the buffer.
    let t0 = t0.clamp(COMBFILTER_MINPERIOD, pos.saturating_sub(2).max(COMBFILTER_MINPERIOD));
    let t1 = t1.clamp(COMBFILTER_MINPERIOD, pos.saturating_sub(2).max(COMBFILTER_MINPERIOD));
    if pos < t0.max(t1) + 2 {
        return;
    }
    let tapset0 = tapset0.min(2);
    let tapset1 = tapset1.min(2);
    let g00 = g0 * COMB_GAINS[tapset0][0];
    let g01 = g0 * COMB_GAINS[tapset0][1];
    let g02 = g0 * COMB_GAINS[tapset0][2];
    let g10 = g1 * COMB_GAINS[tapset1][0];
    let g11 = g1 * COMB_GAINS[tapset1][1];
    let g12 = g1 * COMB_GAINS[tapset1][2];
    let mut x1 = buf[pos + 1 - t1];
    let mut x2 = buf[pos - t1];
    let mut x3 = buf[pos - t1 - 1];
    let mut x4 = buf[pos - t1 - 2];
    // If the filter didn't change, no cross-fade is needed.
    let overlap = if g0 == g1 && t0 == t1 && tapset0 == tapset1 { 0 } else { OVERLAP.min(n) };
    let mut i = 0;
    while i < overlap {
        let p = pos + i;
        let x0 = buf[p + 2 - t1];
        let f = window[i] * window[i];
        let nf = 1.0 - f;
        buf[p] = buf[p]
            + nf * g00 * buf[p - t0]
            + nf * g01 * (buf[p + 1 - t0] + buf[p - t0 - 1])
            + nf * g02 * (buf[p + 2 - t0] + buf[p - t0 - 2])
            + f * g10 * x2
            + f * g11 * (x1 + x3)
            + f * g12 * (x0 + x4);
        x4 = x3;
        x3 = x2;
        x2 = x1;
        x1 = x0;
        i += 1;
    }
    if g1 == 0.0 {
        return;
    }
    // The constant part.
    let p0 = pos + i;
    let mut x4 = buf[p0 - t1 - 2];
    let mut x3 = buf[p0 - t1 - 1];
    let mut x2 = buf[p0 - t1];
    let mut x1 = buf[p0 + 1 - t1];
    for j in i..n {
        let p = pos + j;
        let x0 = buf[p + 2 - t1];
        buf[p] = buf[p] + g10 * x2 + g11 * (x1 + x3) + g12 * (x0 + x4);
        x4 = x3;
        x3 = x2;
        x2 = x1;
        x1 = x0;
    }
}
