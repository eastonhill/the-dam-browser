//! A tiny CELT encoder used only by the tests, so the decoder can be
//! checked on real bitstreams without downloading fixtures.
//!
//! It makes the simplest legal choices: no post-filter, no dynamic
//! allocation boosts, default trim and spreading, no TF changes chosen by
//! analysis (the TF table still applies), no band skipping, intensity
//! stereo off. The band-shape coding is the decoder's own generic code
//! run in encoding mode, as in the reference implementation, so these
//! tests check the bitstream syntax round trip, the energy and PVQ
//! coding, the MDCT/overlap-add and the stereo paths end to end.

use super::celt::alloc::{compute_allocation, mode};
use super::celt::bands::{BandCoder, BandParams, quant_all_bands};
use super::celt::mdct::mdct_forward_direct;
use super::celt::tables::*;
use super::celt::vq::{self, SPREAD_NORMAL};
use super::range::{BITRES, Coder, LAPLACE_MINP, ilog, laplace_freq1, tell_frac};

const CODE_TOP: u32 = 1 << 31;
const CODE_BOT: u32 = CODE_TOP >> 8;
const CODE_SHIFT: u32 = 32 - 8 - 1;

/// Range encoder (`ec_enc`, RFC 6716 5.1) writing into a fixed-size frame.
pub struct RangeEncoder {
    buf: Vec<u8>,
    offs: usize,
    end_offs: usize,
    end_window: u32,
    nend_bits: u32,
    nbits_total: i32,
    low: u32,
    rng: u32,
    rem: i32,
    ext: u32,
    error: bool,
}

impl RangeEncoder {
    pub fn new(size: usize) -> RangeEncoder {
        RangeEncoder {
            buf: vec![0; size],
            offs: 0,
            end_offs: 0,
            end_window: 0,
            nend_bits: 0,
            nbits_total: 33,
            low: 0,
            rng: CODE_TOP,
            rem: -1,
            ext: 0,
            error: false,
        }
    }

    pub fn rng(&self) -> u32 {
        self.rng
    }

    fn write_byte(&mut self, v: u32) {
        if self.offs + self.end_offs >= self.buf.len() {
            self.error = true;
        } else {
            self.buf[self.offs] = v as u8;
            self.offs += 1;
        }
    }

    fn write_byte_at_end(&mut self, v: u32) {
        if self.offs + self.end_offs >= self.buf.len() {
            self.error = true;
        } else {
            self.end_offs += 1;
            let at = self.buf.len() - self.end_offs;
            self.buf[at] = v as u8;
        }
    }

    /// Outputs a byte, propagating carries through pending 0xFF bytes.
    fn carry_out(&mut self, c: u32) {
        if c != 255 {
            let carry = c >> 8;
            if self.rem >= 0 {
                self.write_byte(self.rem as u32 + carry);
            }
            if self.ext > 0 {
                let sym = (255 + carry) & 255;
                while self.ext > 0 {
                    self.write_byte(sym);
                    self.ext -= 1;
                }
            }
            self.rem = (c & 255) as i32;
        } else {
            self.ext += 1;
        }
    }

    fn normalize(&mut self) {
        while self.rng <= CODE_BOT {
            self.carry_out(self.low >> CODE_SHIFT);
            self.low = (self.low << 8) & (CODE_TOP - 1);
            self.rng <<= 8;
            self.nbits_total += 8;
        }
    }

    pub fn encode(&mut self, fl: u32, fh: u32, ft: u32) {
        let r = self.rng / ft;
        if fl > 0 {
            self.low += self.rng - r * (ft - fl);
            self.rng = r * (fh - fl);
        } else {
            self.rng -= r * (ft - fh);
        }
        self.normalize();
    }

    pub fn enc_bit_logp(&mut self, val: bool, logp: u32) {
        let r = self.rng;
        let s = r >> logp;
        let r = r - s;
        if val {
            self.low += r;
            self.rng = s;
        } else {
            self.rng = r;
        }
        self.normalize();
    }

    pub fn enc_icdf(&mut self, s: usize, icdf: &[u8], ftb: u32) {
        let r = self.rng >> ftb;
        if s > 0 {
            self.low += self.rng - r * icdf[s - 1] as u32;
            self.rng = r * (icdf[s - 1] as u32 - icdf[s] as u32);
        } else {
            self.rng -= r * icdf[s] as u32;
        }
        self.normalize();
    }

    pub fn enc_uint(&mut self, fl: u32, ft: u32) {
        let ftm = ft - 1;
        let mut ftb = ilog(ftm);
        if ftb > 8 {
            ftb -= 8;
            let ft1 = (ftm >> ftb) + 1;
            let f = fl >> ftb;
            self.encode(f, f + 1, ft1);
            self.enc_bits(fl & ((1 << ftb) - 1), ftb);
        } else {
            self.encode(fl, fl + 1, ft);
        }
    }

    pub fn enc_bits(&mut self, fl: u32, bits: u32) {
        let mut window = self.end_window;
        let mut used = self.nend_bits;
        if used + bits > 32 {
            loop {
                self.write_byte_at_end(window & 255);
                window >>= 8;
                used -= 8;
                if used < 8 {
                    break;
                }
            }
        }
        window |= fl << used;
        used += bits;
        self.end_window = window;
        self.nend_bits = used;
        self.nbits_total += bits as i32;
    }

    /// Laplace encoder (`ec_laplace_encode`); returns the value actually
    /// coded (huge values are clamped).
    pub fn enc_laplace(&mut self, value: i32, fs0: u32, decay: u32) -> i32 {
        let mut val = value;
        let mut fl = 0u32;
        let mut fs = fs0;
        let mut coded = value;
        if val != 0 {
            let s: i32 = if val < 0 { -1 } else { 0 };
            val = (val + s) ^ s;
            fl = fs;
            fs = laplace_freq1(fs, decay);
            let mut i = 1;
            while fs > 0 && i < val {
                fs *= 2;
                fl += fs + 2 * LAPLACE_MINP;
                fs = (fs * decay) >> 15;
                i += 1;
            }
            if fs == 0 {
                let ndi_max = ((32768 - fl + LAPLACE_MINP - 1) as i32 - s) >> 1;
                let di = (val - i).min(ndi_max - 1);
                fl = (fl as i32 + (2 * di + 1 + s) * LAPLACE_MINP as i32) as u32;
                fs = LAPLACE_MINP.min(32768 - fl);
                coded = (i + di + s) ^ s;
            } else {
                fs += LAPLACE_MINP;
                fl += fs & !(s as u32);
            }
        }
        self.encode(fl, fl + fs, 32768);
        coded
    }

    pub fn tell(&self) -> i32 {
        self.nbits_total - ilog(self.rng) as i32
    }

    pub fn tell_frac(&self) -> i32 {
        tell_frac(self.nbits_total, self.rng)
    }

    /// Flushes the coder (`ec_enc_done`) and returns the frame.
    pub fn finish(mut self) -> Vec<u8> {
        let mut l = 32 - ilog(self.rng) as i32;
        let mut msk = (CODE_TOP - 1) >> l;
        let mut end = (self.low + msk) & !msk;
        if (end | msk) >= self.low + self.rng {
            l += 1;
            msk >>= 1;
            end = (self.low + msk) & !msk;
        }
        while l > 0 {
            self.carry_out(end >> CODE_SHIFT);
            end = (end << 8) & (CODE_TOP - 1);
            l -= 8;
        }
        if self.rem >= 0 || self.ext > 0 {
            self.carry_out(0);
        }
        let mut window = self.end_window;
        let mut used = self.nend_bits as i32;
        while used >= 8 {
            self.write_byte_at_end(window & 255);
            window >>= 8;
            used -= 8;
        }
        if !self.error {
            let storage = self.buf.len();
            for b in self.buf[self.offs..storage - self.end_offs].iter_mut() {
                *b = 0;
            }
            if used > 0 {
                if self.end_offs >= storage {
                    self.error = true;
                } else {
                    let l = -l;
                    if self.offs + self.end_offs >= storage && l < used {
                        window &= (1 << l) - 1;
                        self.error = true;
                    }
                    self.buf[storage - self.end_offs - 1] |= window as u8;
                }
            }
        }
        assert!(!self.error, "test encoder overflowed its frame");
        self.buf
    }
}

impl Coder for RangeEncoder {
    fn tell_frac(&self) -> i32 {
        RangeEncoder::tell_frac(self)
    }
    fn bit_logp(&mut self, val: bool, logp: u32) -> bool {
        self.enc_bit_logp(val, logp);
        val
    }

    fn uint(&mut self, val: u32, ft: u32) -> u32 {
        self.enc_uint(val, ft);
        val
    }
    fn bits(&mut self, val: u32, n: u32) -> u32 {
        self.enc_bits(val, n);
        val
    }
    fn freq_symbol(
        &mut self,
        val: u32,
        ft: u32,
        range: &dyn Fn(u32) -> (u32, u32),
        _find: &dyn Fn(u32) -> u32,
    ) -> u32 {
        let (fl, fh) = range(val);
        self.encode(fl, fh, ft);
        val
    }

}

/// The band-shape encoder: a range encoder plus the band energies that
/// intensity stereo needs.
struct BandEncoder<'a> {
    enc: &'a mut RangeEncoder,
    band_e: [f32; 2 * NB_EBANDS],
}

impl Coder for BandEncoder<'_> {
    fn tell_frac(&self) -> i32 {
        self.enc.tell_frac()
    }
    fn bit_logp(&mut self, val: bool, logp: u32) -> bool {
        self.enc.bit_logp(val, logp)
    }

    fn uint(&mut self, val: u32, ft: u32) -> u32 {
        self.enc.uint(val, ft)
    }
    fn bits(&mut self, val: u32, n: u32) -> u32 {
        self.enc.bits(val, n)
    }
    fn freq_symbol(
        &mut self,
        val: u32,
        ft: u32,
        range: &dyn Fn(u32) -> (u32, u32),
        find: &dyn Fn(u32) -> u32,
    ) -> u32 {
        self.enc.freq_symbol(val, ft, range, find)
    }

}

/// Greedy PVQ search: the integer vector with `k` pulses closest in angle
/// to `x`.
fn pvq_search(x: &[f32], k: usize) -> Vec<i32> {
    let n = x.len();
    let ax: Vec<f32> = x.iter().map(|v| v.abs()).collect();
    let sum: f32 = ax.iter().sum();
    let mut iy = vec![0i32; n];
    let mut placed = 0usize;
    if sum > 1e-9 && k > n / 2 {
        // Start from the scaled projection.
        let r = (k as f32 - 1.0) / sum;
        for j in 0..n {
            iy[j] = (ax[j] * r).floor() as i32;
            placed += iy[j] as usize;
        }
    }
    let mut xy: f32 = (0..n).map(|j| ax[j] * iy[j] as f32).sum();
    let mut yy: f32 = iy.iter().map(|&v| (v * v) as f32).sum();
    while placed < k {
        let mut best = 0;
        let mut best_score = f32::MIN;
        for j in 0..n {
            let nxy = xy + ax[j];
            let nyy = yy + 2.0 * iy[j] as f32 + 1.0;
            let score = nxy * nxy / nyy;
            if score > best_score {
                best_score = score;
                best = j;
            }
        }
        xy += ax[best];
        yy += 2.0 * iy[best] as f32 + 1.0;
        iy[best] += 1;
        placed += 1;
    }
    for j in 0..n {
        if x[j] < 0.0 {
            iy[j] = -iy[j];
        }
    }
    iy
}

impl BandCoder for BandEncoder<'_> {
    const ENCODE: bool = true;

    fn pvq(&mut self, x: &mut [f32], k: usize, spread: usize, blocks: usize, gain: f32) -> u32 {
        let n = x.len();
        vq::exp_rotation(x, n, 1, blocks, k, spread);
        let iy = pvq_search(x, k);
        let v = vq::pvq_v_row(n, k)[k];
        self.enc.enc_uint(vq::cwrs_encode(&iy) as u32, v as u32);
        let ryy: i32 = iy.iter().map(|v| v * v).sum();
        vq::normalise_residual(&iy, x, ryy as u32, gain);
        vq::exp_rotation(x, n, -1, blocks, k, spread);
        vq::extract_collapse_mask(&iy, n, blocks)
    }

    fn measure_itheta(&self, x: &[f32], y: &[f32], stereo: bool) -> i32 {
        let (mut emid, mut eside) = (1e-15f32, 1e-15f32);
        for (a, b) in x.iter().zip(y) {
            if stereo {
                let m = 0.5 * (a + b);
                let s = 0.5 * (a - b);
                emid += m * m;
                eside += s * s;
            } else {
                emid += a * a;
                eside += b * b;
            }
        }
        (0.5 + 16384.0 * 0.63662 * eside.sqrt().atan2(emid.sqrt())).floor() as i32
    }

    fn stereo_prepare(&mut self, band: usize, x: &mut [f32], y: &mut [f32], itheta: i32) {
        if itheta == 0 {
            self.intensity(band, x, y);
        } else {
            let s = std::f32::consts::FRAC_1_SQRT_2;
            for (a, b) in x.iter_mut().zip(y.iter_mut()) {
                let l = s * *a;
                let r = s * *b;
                *a = l + r;
                *b = r - l;
            }
        }
    }

    fn intensity_prepare(&mut self, band: usize, x: &mut [f32], y: &mut [f32], itheta: i32, disable_inv: bool) -> bool {
        let inv = itheta > 8192 && !disable_inv;
        if inv {
            for v in y.iter_mut() {
                *v = -*v;
            }
        }
        self.intensity(band, x, y);
        inv
    }
}

impl BandEncoder<'_> {
    fn intensity(&self, band: usize, x: &mut [f32], y: &[f32]) {
        let l = self.band_e[band];
        let r = self.band_e[band + NB_EBANDS];
        let norm = 1e-15 + (1e-15 + l * l + r * r).sqrt();
        let (a1, a2) = (l / norm, r / norm);
        for (a, b) in x.iter_mut().zip(y) {
            *a = a1 * *a + a2 * b;
        }
    }
}

/// Optional coding choices, to exercise more of the decoder.
#[derive(Clone)]
pub struct Options {
    /// Use short blocks.
    pub transient: bool,
    /// Post-filter (pitch period 15..=1022, gain index 0..=7, tap set).
    pub postfilter: Option<(usize, u32, usize)>,
    /// Per-band TF flag and the tf_select bit.
    pub tf: [bool; NB_EBANDS],
    pub tf_select: bool,
    pub spread: usize,
    /// Number of dynamic allocation boosts per band.
    pub boosts: [u32; NB_EBANDS],
    pub trim: usize,
    /// First band coded with intensity stereo.
    pub intensity: usize,
    pub dual_stereo: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            transient: false,
            postfilter: None,
            tf: [false; NB_EBANDS],
            tf_select: false,
            spread: SPREAD_NORMAL,
            boosts: [0; NB_EBANDS],
            trim: 5,
            intensity: NB_EBANDS,
            dual_stereo: false,
        }
    }
}

/// Encoder-side state of the pitch pre-filter (the inverse of the
/// decoder's post-filter).
#[derive(Clone, Copy)]
struct Prefilter {
    period: usize,
    gain: f32,
    tapset: usize,
}

/// History kept for the pre-filter (longest period plus taps).
const PREFILTER_HISTORY: usize = 1024 + 4;

/// The test CELT encoder.
pub struct CeltEncoder {
    channels: usize,
    /// Last `OVERLAP` pre-emphasised (and pre-filtered) samples per
    /// channel.
    in_mem: Vec<Vec<f32>>,
    /// Pre-emphasised samples before the pre-filter, per channel.
    pf_hist: Vec<Vec<f32>>,
    pf: Prefilter,
    preemph: [f32; 2],
    old_band_e: [f32; 2 * NB_EBANDS],
    rng: u32,
    first: bool,
}

/// `y = x - g * taps(x[i - T])`, the FIR inverse of the decoder's comb
/// filter, with the same cross-fade over the first `OVERLAP` samples.
/// `hist` holds at least `PREFILTER_HISTORY` samples before `x`.
fn prefilter(hist: &[f32], x: &[f32], old: Prefilter, new: Prefilter) -> Vec<f32> {
    let win = window();
    let all: Vec<f32> = hist.iter().chain(x.iter()).copied().collect();
    let h = hist.len();
    let taps = |i: usize, p: Prefilter| -> f32 {
        if p.gain == 0.0 {
            return 0.0;
        }
        let t = p.period.max(COMBFILTER_MINPERIOD);
        let g = &COMB_GAINS[p.tapset];
        let at = |k: isize| all[((h + i) as isize - t as isize + k) as usize];
        p.gain * (g[0] * at(0) + g[1] * (at(1) + at(-1)) + g[2] * (at(2) + at(-2)))
    };
    let changed = old.gain != new.gain || old.period != new.period || old.tapset != new.tapset;
    (0..x.len())
        .map(|i| {
            let f = if changed && i < OVERLAP { win[i] * win[i] } else { 1.0 };
            x[i] - (1.0 - f) * taps(i, old) - f * taps(i, new)
        })
        .collect()
}

impl CeltEncoder {
    pub fn new(channels: usize) -> CeltEncoder {
        CeltEncoder {
            channels,
            in_mem: vec![vec![0.0; OVERLAP]; channels],
            pf_hist: vec![vec![0.0; PREFILTER_HISTORY]; channels],
            pf: Prefilter { period: 0, gain: 0.0, tapset: 0 },
            preemph: [0.0; 2],
            old_band_e: [0.0; 2 * NB_EBANDS],
            rng: 0,
            first: true,
        }
    }

    /// The final range of the last frame (must equal the decoder's).
    pub fn final_range(&self) -> u32 {
        self.rng
    }

    /// Encodes `120 << lm` interleaved samples into exactly `nbytes`.
    pub fn encode(&mut self, pcm: &[f32], lm: usize, nbytes: usize, transient: bool) -> Vec<u8> {
        self.encode_with(pcm, lm, nbytes, &Options { transient, ..Options::default() })
    }

    /// Encodes with explicit coding choices.
    pub fn encode_with(&mut self, pcm: &[f32], lm: usize, nbytes: usize, opts: &Options) -> Vec<u8> {
        let c = self.channels;
        let n = SHORT_MDCT_SIZE << lm;
        let m = 1usize << lm;
        let transient = opts.transient && lm > 0;
        // The post-filter parameters change at the start of each frame
        // (with a cross-fade); for 2.5 ms frames the decoder's schedule
        // differs, so the test encoder only uses it for longer frames.
        let new_pf = match opts.postfilter {
            Some((period, qg, tapset)) if lm > 0 => Prefilter { period, gain: 0.09375 * (qg + 1) as f32, tapset },
            _ => Prefilter { period: 0, gain: 0.0, tapset: 0 },
        };
        let blocks = if transient { m } else { 1 };
        let nb = n / blocks;
        let pad = (nb - OVERLAP) as isize / 2;
        let win = window();

        // Pre-emphasis and MDCT (interleaved short blocks).
        let mut freq = vec![0f32; c * n];
        for ch in 0..c {
            let mut emph = Vec::with_capacity(n);
            for i in 0..n {
                let s = pcm[i * c + ch] * 32768.0;
                emph.push(s - self.preemph[ch]);
                self.preemph[ch] = PREEMPH * s;
            }
            let filtered = prefilter(&self.pf_hist[ch], &emph, self.pf, new_pf);
            let hist = &mut self.pf_hist[ch];
            hist.extend_from_slice(&emph);
            let cut = hist.len() - PREFILTER_HISTORY;
            hist.drain(..cut);
            let mut buf = self.in_mem[ch].clone();
            buf.extend_from_slice(&filtered);
            let mut frame = vec![0f32; 2 * nb];
            let mut coeffs = vec![0f32; nb];
            for b in 0..blocks {
                for (t, f) in frame.iter_mut().enumerate() {
                    let u = t as isize - pad;
                    let idx = (b * nb) as isize + u;
                    *f = if u < 0 || u >= (nb + OVERLAP) as isize || idx < 0 || idx as usize >= buf.len() {
                        0.0
                    } else {
                        let u = u as usize;
                        let w = if u < OVERLAP {
                            win[u]
                        } else if u < nb {
                            1.0
                        } else {
                            win[nb + OVERLAP - 1 - u]
                        };
                        buf[idx as usize] * w
                    };
                }
                mdct_forward_direct(&frame, &mut coeffs);
                for k in 0..nb {
                    freq[ch * n + k * blocks + b] = coeffs[k];
                }
            }
            self.in_mem[ch] = buf[n..n + OVERLAP].to_vec();
        }

        // Band energies and normalisation.
        let mut band_e = [0f32; 2 * NB_EBANDS];
        let mut band_log_e = [0f32; 2 * NB_EBANDS];
        let mut x = freq.clone();
        for ch in 0..c {
            for i in 0..NB_EBANDS {
                let r = ch * n + m * EBANDS[i]..ch * n + m * EBANDS[i + 1];
                let e = (1e-27 + freq[r.clone()].iter().map(|v| v * v).sum::<f32>()).sqrt();
                band_e[ch * NB_EBANDS + i] = e;
                band_log_e[ch * NB_EBANDS + i] = e.log2() - E_MEANS[i];
                for v in x[r].iter_mut() {
                    *v /= 1e-27 + e;
                }
            }
        }

        let end = NB_EBANDS;
        let total_bits = (nbytes * 8) as i32;
        let mut enc = RangeEncoder::new(nbytes);
        if enc.tell() == 1 {
            enc.enc_bit_logp(false, 15); // not silent
        }
        assert!(enc.tell() + 16 <= total_bits, "frame too small for the test encoder");
        enc.enc_bit_logp(new_pf.gain > 0.0, 1);
        if let (true, Some((period, qg, tapset))) = (new_pf.gain > 0.0, opts.postfilter) {
            let p1 = period as u32 + 1;
            let octave = ilog(p1) - 5;
            enc.enc_uint(octave, 6);
            enc.enc_bits(p1 - (16 << octave), 4 + octave);
            enc.enc_bits(qg, 3);
            assert!(enc.tell() + 2 <= total_bits);
            enc.enc_icdf(tapset, &TAPSET_ICDF, 2);
        }
        self.pf = new_pf;
        if lm > 0 {
            enc.enc_bit_logp(transient, 3);
        }
        let intra = self.first;
        self.first = false;
        enc.enc_bit_logp(intra, 3);

        // Coarse energy.
        let mut error = [0f32; 2 * NB_EBANDS];
        {
            let prob = &E_PROB_MODEL[lm][intra as usize];
            let (coef, beta) = if intra { (0.0, BETA_INTRA) } else { (PRED_COEF[lm], BETA_COEF[lm]) };
            let mut prev = [0f32; 2];
            let budget = total_bits;
            for i in 0..end {
                for ch in 0..c {
                    let k = ch * NB_EBANDS + i;
                    let old = self.old_band_e[k].max(-9.0);
                    let f = band_log_e[k] - coef * old - prev[ch];
                    let mut qi = (0.5 + f).floor() as i32;
                    let tell = enc.tell();
                    if budget - tell >= 15 {
                        let pi = 2 * i.min(20);
                        qi = enc.enc_laplace(qi, (prob[pi] as u32) << 7, (prob[pi + 1] as u32) << 6);
                    } else if budget - tell >= 2 {
                        qi = qi.clamp(-1, 1);
                        enc.enc_icdf((2 * qi ^ -((qi < 0) as i32)) as usize, &SMALL_ENERGY_ICDF, 2);
                    } else if budget - tell >= 1 {
                        qi = qi.min(0);
                        enc.enc_bit_logp(qi != 0, 1);
                    } else {
                        qi = -1;
                    }
                    error[k] = f - qi as f32;
                    let q = qi as f32;
                    self.old_band_e[k] = coef * old + prev[ch] + q;
                    prev[ch] = prev[ch] + q - beta * q;
                }
            }
        }

        // TF changes (RFC 6716 4.3.4.5), coded as in `tf_encode`.
        let mut tf_res = [0i32; NB_EBANDS];
        {
            let mut budget = total_bits;
            let mut tell = enc.tell();
            let mut logp = if transient { 2 } else { 4 };
            let rsv = lm > 0 && tell + logp + 1 <= budget;
            budget -= rsv as i32;
            let mut curr = 0;
            let mut tf_changed = 0;
            for (i, v) in tf_res.iter_mut().enumerate().take(end) {
                if tell + logp <= budget {
                    let want = opts.tf[i] as i32;
                    enc.enc_bit_logp(want != curr, logp as u32);
                    tell = enc.tell();
                    curr = want;
                    tf_changed |= curr;
                }
                *v = curr;
                logp = if transient { 4 } else { 5 };
            }
            let t = 4 * transient as usize;
            let mut tf_select = 0;
            if rsv
                && TF_SELECT_TABLE[lm][t + tf_changed as usize] != TF_SELECT_TABLE[lm][t + 2 + tf_changed as usize]
            {
                tf_select = opts.tf_select as usize;
                enc.enc_bit_logp(opts.tf_select, 1);
            }
            for v in tf_res.iter_mut() {
                *v = TF_SELECT_TABLE[lm][t + 2 * tf_select + *v as usize] as i32;
            }
        }

        let spread = if enc.tell() + 4 <= total_bits {
            enc.enc_icdf(opts.spread, &SPREAD_ICDF, 5);
            opts.spread
        } else {
            SPREAD_NORMAL
        };
        let cap = mode().init_caps(lm, c);
        let mut total_frac = total_bits << BITRES;
        let mut offsets = [0i32; NB_EBANDS];
        let mut dynalloc_logp = 6;
        for i in 0..end {
            let width = (c * (EBANDS[i + 1] - EBANDS[i]) << lm) as i32;
            let quanta = (width << BITRES).min((6 << BITRES).max(width));
            let mut loop_logp = dynalloc_logp;
            let mut boost = 0;
            let mut j = 0;
            while enc.tell_frac() + (loop_logp << BITRES) < total_frac && boost < cap[i] {
                let flag = j < opts.boosts[i];
                enc.enc_bit_logp(flag, loop_logp as u32);
                if !flag {
                    break;
                }
                boost += quanta;
                total_frac -= quanta;
                loop_logp = 1;
                j += 1;
            }
            offsets[i] = boost;
            if boost > 0 {
                dynalloc_logp = 2.max(dynalloc_logp - 1);
            }
        }
        let trim = if enc.tell_frac() + (6 << BITRES) <= total_frac {
            enc.enc_icdf(opts.trim, &TRIM_ICDF, 7);
            opts.trim as i32
        } else {
            5
        };
        let total_frac = total_bits << BITRES;
        let mut bits = total_frac - enc.tell_frac() - 1;
        let anti_collapse_rsv = if transient && lm >= 2 && bits >= ((lm as i32 + 2) << BITRES) { 1 << BITRES } else { 0 };
        bits -= anti_collapse_rsv;
        let a = compute_allocation(
            mode(),
            0,
            end,
            &offsets,
            &cap,
            trim,
            opts.intensity,
            opts.dual_stereo,
            bits,
            c,
            lm,
            &mut enc,
        );

        // Fine energy.
        for i in 0..end {
            let f = a.fine_quant[i];
            if f <= 0 {
                continue;
            }
            for ch in 0..c {
                let k = ch * NB_EBANDS + i;
                let q2 = ((error[k] + 0.5) * (1 << f) as f32).floor().clamp(0.0, ((1 << f) - 1) as f32) as u32;
                enc.enc_bits(q2, f as u32);
                let offset = (q2 as f32 + 0.5) * (1 << (14 - f)) as f32 / 16384.0 - 0.5;
                self.old_band_e[k] += offset;
                error[k] -= offset;
            }
        }

        // Band shapes.
        let mut collapse = vec![0u8; c * NB_EBANDS];
        let params = BandParams {
            start: 0,
            end,
            pulses: &a.pulses,
            short_blocks: transient,
            spread,
            dual_stereo: a.dual_stereo,
            intensity: a.intensity,
            tf_res: &tf_res,
            total_bits: total_frac - anti_collapse_rsv,
            balance: a.balance,
            lm,
            coded_bands: a.coded_bands,
            disable_inv: false,
        };
        let mut seed = self.rng;
        {
            let mut be = BandEncoder { enc: &mut enc, band_e };
            let (xl, xr) = x.split_at_mut(n);
            let y = if c == 2 { Some(xr) } else { None };
            quant_all_bands(&mut be, &params, xl, y, &mut collapse, &mut seed);
        }
        if anti_collapse_rsv > 0 {
            enc.enc_bits(1, 1);
        }

        // Final fine energy bits.
        let mut bits_left = total_bits - enc.tell();
        for prio in 0..2 {
            for i in 0..end {
                if bits_left < c as i32 {
                    break;
                }
                if a.fine_quant[i] >= MAX_FINE_BITS || a.fine_priority[i] != prio {
                    continue;
                }
                for ch in 0..c {
                    let k = ch * NB_EBANDS + i;
                    let q2 = (error[k] >= 0.0) as u32;
                    enc.enc_bits(q2, 1);
                    let offset = (q2 as f32 - 0.5) * (1 << (14 - a.fine_quant[i] - 1)) as f32 / 16384.0;
                    self.old_band_e[k] += offset;
                    error[k] -= offset;
                    bits_left -= 1;
                }
            }
        }
        if c == 1 {
            let (a0, a1) = self.old_band_e.split_at_mut(NB_EBANDS);
            a1.copy_from_slice(a0);
        }
        self.rng = enc.rng();
        enc.finish()
    }
}

/// Signal-to-noise ratio in dB of `output` against `input` delayed by
/// `delay` samples, ignoring the first `skip` samples.
pub fn snr_db(input: &[f32], output: &[f32], channels: usize, delay: usize, skip: usize) -> f64 {
    let frames = input.len() / channels;
    let (mut s, mut e) = (0f64, 0f64);
    for i in skip..frames.saturating_sub(delay) {
        for ch in 0..channels {
            let a = input[i * channels + ch] as f64;
            let b = output[(i + delay) * channels + ch] as f64;
            s += a * a;
            e += (a - b) * (a - b);
        }
    }
    10.0 * (s / e.max(1e-30)).log10()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::celt::CeltDecoder;

    /// A test signal: a few partials with slowly changing amplitude, plus
    /// a click every `click` samples if non-zero.
    fn signal(len: usize, channels: usize, click: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(len * channels);
        for i in 0..len {
            let t = i as f32 / 48000.0;
            let env = 0.6 + 0.4 * (t * 3.0).sin();
            for ch in 0..channels {
                let f0 = 220.0 * (1.0 + ch as f32 * 0.5);
                let mut v = 0.2 * env * (2.0 * std::f32::consts::PI * f0 * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 1250.0 * t).sin()
                    + 0.05 * (2.0 * std::f32::consts::PI * 5300.0 * t + ch as f32).sin();
                if click != 0 && i % click < 8 {
                    v += 0.4;
                }
                out.push(v);
            }
        }
        out
    }

    /// Encodes and decodes `frames` frames; returns (input, output) and
    /// checks that encoder and decoder end every frame in the same range
    /// coder state.
    fn round_trip(
        enc_channels: usize,
        dec_channels: usize,
        lm: usize,
        nbytes: usize,
        transient: bool,
        frames: usize,
        click: usize,
    ) -> (Vec<f32>, Vec<f32>) {
        let opts = |_| Options { transient, ..Options::default() };
        round_trip_opts(enc_channels, dec_channels, lm, nbytes, frames, click, &opts)
    }

    /// Like `round_trip`, with per-frame coding options.
    fn round_trip_opts(
        enc_channels: usize,
        dec_channels: usize,
        lm: usize,
        nbytes: usize,
        frames: usize,
        click: usize,
        opts: &dyn Fn(usize) -> Options,
    ) -> (Vec<f32>, Vec<f32>) {
        let n = SHORT_MDCT_SIZE << lm;
        let input = signal(n * frames, enc_channels, click);
        let mut enc = CeltEncoder::new(enc_channels);
        let mut dec = CeltDecoder::new(dec_channels);
        let mut output = vec![0f32; n * frames * dec_channels];
        for f in 0..frames {
            let pcm = &input[f * n * enc_channels..(f + 1) * n * enc_channels];
            let data = enc.encode_with(pcm, lm, nbytes, &opts(f));
            assert_eq!(data.len(), nbytes);
            dec.decode_frame(&data, lm, enc_channels, &mut output[f * n * dec_channels..(f + 1) * n * dec_channels]);
            assert_eq!(dec.final_range(), enc.final_range(), "range state differs after frame {f}");
        }
        (input, output)
    }

    #[test]
    fn mono_20ms() {
        let (i, o) = round_trip(1, 1, 3, 160, false, 8, 0);
        let snr = snr_db(&i, &o, 1, OVERLAP, 960);
        assert!(snr > 20.0, "SNR {snr}");
    }

    #[test]
    fn mono_all_frame_sizes() {
        for lm in 0..=3 {
            let nbytes = [40, 60, 100, 160][lm];
            let (i, o) = round_trip(1, 1, lm, nbytes, false, 64 >> lm, 0);
            let snr = snr_db(&i, &o, 1, OVERLAP, 960);
            assert!(snr > 12.0, "LM {lm}: SNR {snr}");
        }
    }

    #[test]
    fn stereo_20ms() {
        let (i, o) = round_trip(2, 2, 3, 240, false, 8, 0);
        let snr = snr_db(&i, &o, 2, OVERLAP, 960);
        assert!(snr > 15.0, "SNR {snr}");
    }

    #[test]
    fn transients_and_anti_collapse() {
        for lm in 1..=3 {
            let n = SHORT_MDCT_SIZE << lm;
            let (i, o) = round_trip(1, 1, lm, [0, 80, 120, 200][lm], true, 4 * 960 / n, 700);
            let snr = snr_db(&i, &o, 1, OVERLAP, 960);
            assert!(snr > 8.0, "LM {lm}: SNR {snr}");
        }
        let (i, o) = round_trip(2, 2, 3, 300, true, 4, 700);
        let snr = snr_db(&i, &o, 2, OVERLAP, 960);
        assert!(snr > 8.0, "stereo transient SNR {snr}");
    }

    #[test]
    fn channel_conversion() {
        // A mono stream played in stereo: both channels equal.
        let (_, o) = round_trip(1, 2, 3, 120, false, 3, 0);
        assert!(o.chunks(2).all(|p| p[0] == p[1]));
        assert!(o.iter().any(|v| v.abs() > 0.01));
        // A stereo stream downmixed: close to the average of the inputs.
        let (i, o) = round_trip(2, 1, 3, 240, false, 6, 0);
        let mono_in: Vec<f32> = i.chunks(2).map(|p| 0.5 * (p[0] + p[1])).collect();
        let snr = snr_db(&mono_in, &o, 1, OVERLAP, 960);
        assert!(snr > 10.0, "downmix SNR {snr}");
    }

    #[test]
    fn low_bitrates_stay_in_sync() {
        // Few bits: band skipping, folding, small energy codes.
        for &(c, lm, nbytes) in &[(1usize, 3usize, 20usize), (2, 3, 24), (1, 0, 8), (2, 2, 16), (1, 1, 12)] {
            let (_, o) = round_trip(c, c, lm, nbytes, lm >= 2, 6, 500);
            assert!(o.iter().all(|v| v.is_finite() && v.abs() < 4.0));
        }
    }

    #[test]
    fn postfilter_round_trip() {
        // The encoder pre-filters with the inverse comb filter; the
        // decoder's post-filter must undo it, across parameter changes.
        for lm in 1..=3 {
            let n = SHORT_MDCT_SIZE << lm;
            let opts = |f: usize| Options {
                postfilter: match f % 4 {
                    0 => Some((240, 4, 0)),
                    1 => Some((300, 7, 1)),
                    2 => None,
                    _ => Some((97, 2, 2)),
                },
                ..Options::default()
            };
            let (i, o) = round_trip_opts(1, 1, lm, [0, 80, 120, 200][lm], 8 * 960 / n, 0, &opts);
            let snr = snr_db(&i, &o, 1, OVERLAP, 960);
            assert!(snr > 12.0, "LM {lm}: SNR {snr}");
        }
    }

    #[test]
    fn comb_filter_inverts_prefilter() {
        // Directly: FIR pre-filter then the decoder's in-place IIR comb
        // filter, with a parameter change, gives back the input.
        let old = Prefilter { period: 100, gain: 0.3, tapset: 1 };
        let new = Prefilter { period: 157, gain: 0.6, tapset: 2 };
        let sig: Vec<f32> = (0..PREFILTER_HISTORY + 480).map(|i| (i as f32 * 0.071).sin() * 1000.0).collect();
        let (hist, x) = sig.split_at(PREFILTER_HISTORY);
        let y = prefilter(hist, x, old, new);
        let mut buf: Vec<f32> = hist.iter().chain(y.iter()).copied().collect();
        crate::opus::celt::comb_filter(
            &mut buf,
            PREFILTER_HISTORY,
            old.period,
            new.period,
            480,
            old.gain,
            new.gain,
            old.tapset,
            new.tapset,
            &window(),
        );
        for (a, b) in buf[PREFILTER_HISTORY..].iter().zip(x) {
            assert!((a - b).abs() < 1e-2, "{a} vs {b}");
        }
    }

    #[test]
    fn coding_options_stay_in_sync() {
        // TF changes, every spreading mode, allocation boosts, trims,
        // intensity and dual stereo: the decoder must follow every
        // decision (same final range) and still reproduce the signal.
        for lm in 1..=3 {
            for &transient in &[false, true] {
                for &(c, intensity, dual) in &[(1usize, NB_EBANDS, false), (2, 8, false), (2, NB_EBANDS, true), (2, 12, true)] {
                    let opts = |f: usize| {
                        let mut o = Options { transient, ..Options::default() };
                        for (i, t) in o.tf.iter_mut().enumerate() {
                            *t = (i + f) % 3 == 0;
                        }
                        o.tf_select = f % 2 == 1;
                        o.spread = f % 4;
                        o.boosts[(3 * f) % NB_EBANDS] = 1 + (f % 3) as u32;
                        o.trim = (f * 3) % 11;
                        o.intensity = intensity;
                        o.dual_stereo = dual;
                        o
                    };
                    let n = SHORT_MDCT_SIZE << lm;
                    let nbytes = [0, 70, 110, 180][lm] * c;
                    let (i, o) = round_trip_opts(c, c, lm, nbytes, 8 * 960 / n, 600, &opts);
                    assert!(o.iter().all(|v| v.is_finite()));
                    let snr = snr_db(&i, &o, c, OVERLAP, 960);
                    assert!(snr > 5.0, "LM {lm} transient {transient} C {c} intensity {intensity} dual {dual}: SNR {snr}");
                }
            }
        }
    }

    #[test]
    fn silence_round_trip() {
        let mut enc = CeltEncoder::new(1);
        let mut dec = CeltDecoder::new(1);
        let mut out = vec![1f32; 960];
        for _ in 0..3 {
            let data = enc.encode(&[0.0; 960], 3, 60, false);
            dec.decode_frame(&data, 3, 1, &mut out);
            assert_eq!(dec.final_range(), enc.final_range());
        }
        assert!(out.iter().all(|v| v.abs() < 1e-3));
    }
}
