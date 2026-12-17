//! The SILK layer of Opus (RFC 6716 section 4.2): a linear-prediction
//! speech codec running at 8, 12 or 16 kHz.
//!
//! Each 10 or 20 ms SILK frame carries (RFC 6716 Table 5): stereo
//! prediction weights, a frame type, quantised gains per 5 ms subframe,
//! normalized LSFs (two-stage VQ, 4.2.7.5), pitch lags and 5-tap LTP
//! filters for voiced frames (4.2.7.6), a seed and the excitation, coded
//! with a pulse count per 16-sample block split down a binary "shell"
//! tree (4.2.7.8). Synthesis (4.2.7.9) runs the excitation through the
//! long-term (pitch) predictor and the short-term LPC filter. Stereo is
//! coded as mid/side with prediction of the side from the mid (4.2.8);
//! the result is resampled to 48 kHz (4.2.9).
//!
//! The code follows the fixed-point reference decoder (`silk_Decode`,
//! `silk_decode_frame`, `silk_decode_core`, ...), so the decoded samples
//! match libopus exactly. Packet loss concealment, comfort noise and the
//! low bit-rate redundancy (FEC) data are not used: LBRR frames are parsed
//! and skipped, and the Opus layer conceals lost packets with silence.

pub(crate) mod lpc;
pub(crate) mod resampler;
pub(crate) mod tables;

use crate::opus::range::RangeDecoder;
use lpc::*;
use resampler::Resampler;
use tables::*;

const MAX_LPC_ORDER: usize = 16;
/// 20 ms at 16 kHz.
const MAX_FRAME_LENGTH: usize = 320;
const LTP_ORDER: usize = 5;
/// Output buffer: 20 ms of history plus two subframes of look-ahead
/// written during re-whitening.
const OUT_BUF_LEN: usize = 480;

const TYPE_NO_VOICE_ACTIVITY: i32 = 0;
const TYPE_VOICED: i32 = 2;

/// How a frame's parameters relate to the previous frame's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CondCoding {
    /// First frame of a packet: absolute gain, LTP scaling coded.
    Independently,
    /// Absolute gain, but no LTP scaling (side channel after mid-only).
    IndependentlyNoLtpScaling,
    /// Delta-coded gain and pitch lag.
    Conditionally,
}

/// The quantisation indices of one SILK frame (RFC 6716 Table 5).
#[derive(Clone, Debug, Default)]
struct Indices {
    signal_type: i32,
    quant_offset_type: i32,
    gains: [i32; 4],
    nlsf: [i32; MAX_LPC_ORDER + 1],
    nlsf_interp_q2: i32,
    lag_index: i32,
    contour_index: usize,
    per_index: usize,
    ltp_index: [usize; 4],
    ltp_scale_index: usize,
    seed: i32,
}

/// Decoded parameters of one frame (`silk_decoder_control`).
struct Control {
    pitch_l: [i32; 4],
    gains_q16: [i32; 4],
    /// LPC coefficients for the first and second half of the frame.
    pred_coef_q12: [[i16; MAX_LPC_ORDER]; 2],
    ltp_coef_q14: [i16; 4 * LTP_ORDER],
    ltp_scale_q14: i32,
}

/// Per-channel decoder state (`silk_decoder_state`).
#[derive(Clone)]
struct ChannelState {
    fs_khz: usize,
    fs_api_hz: u32,
    nb_subfr: usize,
    frame_length: usize,
    subfr_length: usize,
    ltp_mem_length: usize,
    lpc_order: usize,
    prev_nlsf_q15: [i16; MAX_LPC_ORDER],
    first_frame_after_reset: bool,
    last_gain_index: i32,
    lag_prev: i32,
    prev_signal_type: i32,
    ec_prev_signal_type: i32,
    ec_prev_lag_index: i32,
    prev_gain_q16: i32,
    out_buf: [i16; OUT_BUF_LEN],
    slpc_q14_buf: [i32; MAX_LPC_ORDER],
    vad_flags: [bool; 3],
    lbrr_flag: bool,
    lbrr_flags: [bool; 3],
    n_frames_decoded: usize,
    n_frames_per_packet: usize,
    resampler: Resampler,
}

impl ChannelState {
    /// A freshly initialised (or reset) channel (`silk_init_decoder`).
    fn new() -> ChannelState {
        ChannelState {
            fs_khz: 0,
            fs_api_hz: 0,
            nb_subfr: 0,
            frame_length: 0,
            subfr_length: 0,
            ltp_mem_length: 0,
            lpc_order: 0,
            prev_nlsf_q15: [0; MAX_LPC_ORDER],
            first_frame_after_reset: true,
            last_gain_index: 0,
            lag_prev: 0,
            prev_signal_type: 0,
            ec_prev_signal_type: 0,
            ec_prev_lag_index: 0,
            prev_gain_q16: 65536,
            out_buf: [0; OUT_BUF_LEN],
            slpc_q14_buf: [0; MAX_LPC_ORDER],
            vad_flags: [false; 3],
            lbrr_flag: false,
            lbrr_flags: [false; 3],
            n_frames_decoded: 0,
            n_frames_per_packet: 0,
            resampler: Resampler::new(16000, 48000),
        }
    }

    /// Sets the internal sampling rate (`silk_decoder_set_fs`); `nb_subfr`
    /// must already be set.
    fn set_fs(&mut self, fs_khz: usize, fs_api_hz: u32) {
        self.subfr_length = 5 * fs_khz;
        let frame_length = self.nb_subfr * self.subfr_length;
        if self.fs_khz != fs_khz || self.fs_api_hz != fs_api_hz {
            self.resampler = Resampler::new(fs_khz as u32 * 1000, fs_api_hz);
            self.fs_api_hz = fs_api_hz;
        }
        if self.fs_khz != fs_khz || frame_length != self.frame_length {
            if self.fs_khz != fs_khz {
                self.ltp_mem_length = 20 * fs_khz;
                self.lpc_order = if fs_khz == 16 { 16 } else { 10 };
                self.first_frame_after_reset = true;
                self.lag_prev = 100;
                self.last_gain_index = 10;
                self.prev_signal_type = TYPE_NO_VOICE_ACTIVITY;
                self.out_buf = [0; OUT_BUF_LEN];
                self.slpc_q14_buf = [0; MAX_LPC_ORDER];
            }
            self.fs_khz = fs_khz;
            self.frame_length = frame_length;
        }
    }

    fn nlsf_cb(&self) -> &'static NlsfCodebook {
        if self.fs_khz == 16 { &NLSF_CB_WB } else { &NLSF_CB_NB_MB }
    }

    /// Inverse CDF of the pitch contour index for this rate and frame size.
    fn pitch_contour_icdf(&self) -> &'static [u8] {
        match (self.fs_khz == 8, self.nb_subfr == 4) {
            (true, true) => &PITCH_CONTOUR_NB_20_ICDF,
            (true, false) => &PITCH_CONTOUR_NB_10_ICDF,
            (false, true) => &PITCH_CONTOUR_20_ICDF,
            (false, false) => &PITCH_CONTOUR_10_ICDF,
        }
    }

    /// Reads the side information of one frame (RFC 6716 4.2.7.3 to
    /// 4.2.7.7, `silk_decode_indices`).
    fn decode_indices(
        &mut self,
        dec: &mut RangeDecoder,
        frame_index: usize,
        decode_lbrr: bool,
        cond: CondCoding,
    ) -> Indices {
        let mut ix = Indices::default();
        // Frame type: signal type and quantisation offset type.
        let t = if decode_lbrr || self.vad_flags.get(frame_index).copied().unwrap_or(false) {
            dec.dec_icdf(&TYPE_OFFSET_VAD_ICDF, 8) + 2
        } else {
            dec.dec_icdf(&TYPE_OFFSET_NO_VAD_ICDF, 8)
        };
        ix.signal_type = (t >> 1) as i32;
        ix.quant_offset_type = (t & 1) as i32;

        // Gains (4.2.7.4).
        if cond == CondCoding::Conditionally {
            ix.gains[0] = dec.dec_icdf(&DELTA_GAIN_ICDF, 8) as i32;
        } else {
            ix.gains[0] = (dec.dec_icdf(&GAIN_MSB_ICDF[ix.signal_type as usize], 8) as i32) << 3;
            ix.gains[0] += dec.dec_icdf(&UNIFORM8_ICDF, 8) as i32;
        }
        for i in 1..self.nb_subfr {
            ix.gains[i] = dec.dec_icdf(&DELTA_GAIN_ICDF, 8) as i32;
        }

        // Normalized LSF indices (4.2.7.5.1 and 4.2.7.5.2).
        let cb = self.nlsf_cb();
        let i1 = dec.dec_icdf(&cb.cb1_icdf[(ix.signal_type >> 1) as usize], 8);
        ix.nlsf[0] = i1 as i32;
        for i in 0..cb.order {
            let sel = (cb.cb2_select[i1][i] - cb.first_letter) as usize;
            let mut v = dec.dec_icdf(&cb.cb2_icdf[sel], 8) as i32;
            if v == 0 {
                v -= dec.dec_icdf(&NLSF_EXT_ICDF, 8) as i32;
            } else if v == 8 {
                v += dec.dec_icdf(&NLSF_EXT_ICDF, 8) as i32;
            }
            ix.nlsf[i + 1] = v - 4;
        }
        // Interpolation factor (4.2.7.5.5), only in 20 ms frames.
        ix.nlsf_interp_q2 = if self.nb_subfr == 4 { dec.dec_icdf(&NLSF_INTERP_ICDF, 8) as i32 } else { 4 };

        if ix.signal_type == TYPE_VOICED {
            // Pitch lag (4.2.7.6.1): relative to the previous frame's when
            // possible.
            let mut absolute = true;
            if cond == CondCoding::Conditionally && self.ec_prev_signal_type == TYPE_VOICED {
                let delta = dec.dec_icdf(&PITCH_DELTA_ICDF, 8) as i32;
                if delta > 0 {
                    ix.lag_index = self.ec_prev_lag_index + delta - 9;
                    absolute = false;
                }
            }
            if absolute {
                ix.lag_index = dec.dec_icdf(&PITCH_LAG_ICDF, 8) as i32 * (self.fs_khz as i32 >> 1);
                let low: &[u8] = match self.fs_khz {
                    16 => &UNIFORM8_ICDF,
                    12 => &UNIFORM6_ICDF,
                    _ => &UNIFORM4_ICDF,
                };
                ix.lag_index += dec.dec_icdf(low, 8) as i32;
            }
            self.ec_prev_lag_index = ix.lag_index;
            ix.contour_index = dec.dec_icdf(self.pitch_contour_icdf(), 8);
            // LTP filter (4.2.7.6.2) and scaling (4.2.7.6.3).
            ix.per_index = dec.dec_icdf(&LTP_PER_INDEX_ICDF, 8);
            let gain_icdf: &[u8] = match ix.per_index {
                0 => &LTP_GAIN_0_ICDF,
                1 => &LTP_GAIN_1_ICDF,
                _ => &LTP_GAIN_2_ICDF,
            };
            for k in 0..self.nb_subfr {
                ix.ltp_index[k] = dec.dec_icdf(gain_icdf, 8);
            }
            ix.ltp_scale_index = if cond == CondCoding::Independently { dec.dec_icdf(&LTP_SCALE_ICDF, 8) } else { 0 };
        }
        self.ec_prev_signal_type = ix.signal_type;
        // Seed of the excitation's pseudo-random sign flips (4.2.7.7).
        ix.seed = dec.dec_icdf(&UNIFORM4_ICDF, 8) as i32;
        ix
    }

    /// Turns indices into filter parameters (`silk_decode_parameters`).
    fn decode_parameters(&mut self, ix: &mut Indices, cond: CondCoding) -> Control {
        let mut ctrl = Control {
            pitch_l: [0; 4],
            gains_q16: [0; 4],
            pred_coef_q12: [[0; MAX_LPC_ORDER]; 2],
            ltp_coef_q14: [0; 4 * LTP_ORDER],
            ltp_scale_q14: 0,
        };
        gains_dequant(
            &mut ctrl.gains_q16,
            &ix.gains,
            &mut self.last_gain_index,
            cond == CondCoding::Conditionally,
            self.nb_subfr,
        );

        let d = self.lpc_order;
        let nlsf = lpc::nlsf_decode(self.nlsf_cb(), ix.nlsf[0] as usize, &ix.nlsf[1..]);
        ctrl.pred_coef_q12[1] = nlsf2a(&nlsf[..d]);
        // No interpolation right after a reset.
        if self.first_frame_after_reset {
            ix.nlsf_interp_q2 = 4;
        }
        if ix.nlsf_interp_q2 < 4 {
            let mut nlsf0 = [0i16; MAX_LPC_ORDER];
            for i in 0..d {
                let prev = self.prev_nlsf_q15[i] as i32;
                nlsf0[i] = (prev + ((ix.nlsf_interp_q2 * (nlsf[i] as i32 - prev)) >> 2)) as i16;
            }
            ctrl.pred_coef_q12[0] = nlsf2a(&nlsf0[..d]);
        } else {
            ctrl.pred_coef_q12[0] = ctrl.pred_coef_q12[1];
        }
        self.prev_nlsf_q15[..d].copy_from_slice(&nlsf[..d]);

        if ix.signal_type == TYPE_VOICED {
            ctrl.pitch_l = decode_pitch(ix.lag_index, ix.contour_index, self.fs_khz, self.nb_subfr);
            for k in 0..self.nb_subfr {
                let taps = match ix.per_index {
                    0 => LTP_VQ_0_Q7[ix.ltp_index[k].min(7)],
                    1 => LTP_VQ_1_Q7[ix.ltp_index[k].min(15)],
                    _ => LTP_VQ_2_Q7[ix.ltp_index[k].min(31)],
                };
                for i in 0..LTP_ORDER {
                    ctrl.ltp_coef_q14[k * LTP_ORDER + i] = (taps[i] as i16) << 7;
                }
            }
            ctrl.ltp_scale_q14 = LTP_SCALES_Q14[ix.ltp_scale_index.min(2)];
        } else {
            ix.per_index = 0;
        }
        ctrl
    }

    /// Decodes one frame into `out` (`frame_length` samples,
    /// `silk_decode_frame`).
    fn decode_frame(&mut self, dec: &mut RangeDecoder, out: &mut [i16], cond: CondCoding) {
        let l = self.frame_length;
        let mut ix = self.decode_indices(dec, self.n_frames_decoded, false, cond);
        let pulses = decode_pulses(dec, ix.signal_type, ix.quant_offset_type, l);
        let ctrl = self.decode_parameters(&mut ix, cond);
        self.decode_core(&ix, &ctrl, &mut out[..l], &pulses);
        self.prev_signal_type = ix.signal_type;
        self.first_frame_after_reset = false;
        self.lag_prev = ctrl.pitch_l[self.nb_subfr - 1];
        // Keep the last 20 ms of output for the LTP.
        let mv = self.ltp_mem_length - l;
        self.out_buf.copy_within(l..l + mv, 0);
        self.out_buf[mv..mv + l].copy_from_slice(&out[..l]);
    }

    /// Excitation, long-term and short-term synthesis (RFC 6716 4.2.7.8.6
    /// and 4.2.7.9, `silk_decode_core`).
    fn decode_core(&mut self, ix: &Indices, ctrl: &Control, xq: &mut [i16], pulses: &[i32; MAX_FRAME_LENGTH]) {
        let ltp_mem = self.ltp_mem_length;
        let flen = self.frame_length;
        let sublen = self.subfr_length;
        let order = self.lpc_order;
        let mut s_ltp = vec![0i16; ltp_mem];
        let mut s_ltp_q15 = vec![0i32; ltp_mem + flen];
        let mut res_q14 = vec![0i32; sublen];
        let mut s_lpc_q14 = vec![0i32; sublen + MAX_LPC_ORDER];

        let offset_q10 = QUANT_OFFSETS_Q10[(ix.signal_type >> 1) as usize][ix.quant_offset_type as usize];
        let nlsf_interpolation = ix.nlsf_interp_q2 < 4;

        // Excitation: pulses moved towards zero, plus the offset, with
        // pseudo-random sign flips.
        let mut exc_q14 = vec![0i32; flen];
        let mut rand_seed = ix.seed;
        for i in 0..flen {
            rand_seed = 907633515i32.wrapping_add(rand_seed.wrapping_mul(196314165));
            let mut e = pulses[i].wrapping_shl(14);
            if e > 0 {
                e -= 80 << 4;
            } else if e < 0 {
                e += 80 << 4;
            }
            e = e.wrapping_add(offset_q10 << 4);
            if rand_seed < 0 {
                e = e.wrapping_neg();
            }
            exc_q14[i] = e;
            rand_seed = rand_seed.wrapping_add(pulses[i]);
        }

        s_lpc_q14[..MAX_LPC_ORDER].copy_from_slice(&self.slpc_q14_buf);
        let mut s_ltp_buf_idx = ltp_mem;
        for k in 0..self.nb_subfr {
            let a_q12 = &ctrl.pred_coef_q12[k >> 1];
            let b_q14 = &ctrl.ltp_coef_q14[k * LTP_ORDER..(k + 1) * LTP_ORDER];
            let signal_type = ix.signal_type;
            let gain = ctrl.gains_q16[k];
            let gain_q10 = gain >> 6;
            let mut inv_gain_q31 = inverse32_varq(gain, 47);

            // Rescale the LPC state when the gain changes.
            let gain_adj_q16 = if gain != self.prev_gain_q16 {
                let adj = div32_varq(self.prev_gain_q16, gain, 16);
                for v in s_lpc_q14[..MAX_LPC_ORDER].iter_mut() {
                    *v = smulww(adj, *v);
                }
                adj
            } else {
                1 << 16
            };
            self.prev_gain_q16 = gain;

            let exc = &exc_q14[k * sublen..(k + 1) * sublen];
            if signal_type == TYPE_VOICED {
                let lag = ctrl.pitch_l[k].max(0) as usize;
                if k == 0 || (k == 2 && nlsf_interpolation) {
                    // Re-whiten the past output with the current LPC filter
                    // to get the LTP state.
                    let start_idx = ltp_mem.saturating_sub(lag + order + LTP_ORDER / 2).max(1);
                    if k == 2 {
                        self.out_buf[ltp_mem..ltp_mem + 2 * sublen].copy_from_slice(&xq[..2 * sublen]);
                    }
                    let n = ltp_mem - start_idx;
                    let src_at = start_idx + k * sublen;
                    lpc_analysis_filter(
                        &mut s_ltp[start_idx..ltp_mem],
                        &self.out_buf[src_at..src_at + n],
                        &a_q12[..order],
                    );
                    if k == 0 {
                        // LTP down-scaling to limit error propagation.
                        inv_gain_q31 = smulwb(inv_gain_q31, ctrl.ltp_scale_q14).wrapping_shl(2);
                    }
                    for i in 0..(lag + LTP_ORDER / 2).min(s_ltp_buf_idx).min(ltp_mem) {
                        s_ltp_q15[s_ltp_buf_idx - i - 1] = smulwb(inv_gain_q31, s_ltp[ltp_mem - i - 1] as i32);
                    }
                } else if gain_adj_q16 != 1 << 16 {
                    for i in 0..(lag + LTP_ORDER / 2).min(s_ltp_buf_idx) {
                        let p = s_ltp_buf_idx - i - 1;
                        s_ltp_q15[p] = smulww(gain_adj_q16, s_ltp_q15[p]);
                    }
                }

                // Long-term prediction.
                for i in 0..sublen {
                    let base = (s_ltp_buf_idx + LTP_ORDER / 2).wrapping_sub(lag);
                    let mut pred_q13 = 2i32;
                    for (j, &b) in b_q14.iter().enumerate() {
                        let at = base.wrapping_sub(j);
                        let v = s_ltp_q15.get(at).copied().unwrap_or(0);
                        pred_q13 = smlawb(pred_q13, v, b as i32);
                    }
                    res_q14[i] = exc[i].wrapping_add(pred_q13.wrapping_shl(1));
                    s_ltp_q15[s_ltp_buf_idx] = res_q14[i].wrapping_shl(1);
                    s_ltp_buf_idx += 1;
                }
            } else {
                res_q14.copy_from_slice(exc);
            }

            // Short-term prediction and gain.
            for i in 0..sublen {
                let mut pred_q10 = (order >> 1) as i32;
                for j in 0..order {
                    pred_q10 = smlawb(pred_q10, s_lpc_q14[MAX_LPC_ORDER + i - 1 - j], a_q12[j] as i32);
                }
                let v = res_q14[i].saturating_add(lshift_sat32(pred_q10, 4));
                s_lpc_q14[MAX_LPC_ORDER + i] = v;
                xq[k * sublen + i] = sat16(rshift_round(smulww(v, gain_q10), 8));
            }
            s_lpc_q14.copy_within(sublen..sublen + MAX_LPC_ORDER, 0);
        }
        self.slpc_q14_buf.copy_from_slice(&s_lpc_q14[..MAX_LPC_ORDER]);
    }
}

/// Short-term analysis (whitening) filter (`silk_LPC_analysis_filter`):
/// `out[i] = in[i] - sum a[j] in[i-1-j]`, zero for the first `order`
/// samples.
fn lpc_analysis_filter(out: &mut [i16], input: &[i16], a: &[i16]) {
    let d = a.len();
    let len = out.len().min(input.len());
    for ix in d..len {
        let mut acc = 0i32;
        for j in 0..d {
            acc = acc.wrapping_add(input[ix - 1 - j] as i32 * a[j] as i32);
        }
        let v = ((input[ix] as i32) << 12).wrapping_sub(acc);
        out[ix] = sat16(rshift_round(v, 12));
    }
    for v in out.iter_mut().take(d) {
        *v = 0;
    }
}

/// Gain indices to linear Q16 gains (RFC 6716 4.2.7.4,
/// `silk_gains_dequant`).
fn gains_dequant(gain_q16: &mut [i32; 4], ind: &[i32; 4], prev_ind: &mut i32, conditional: bool, nb_subfr: usize) {
    for k in 0..nb_subfr {
        if k == 0 && !conditional {
            // The gain may not drop more than 16 steps at once.
            *prev_ind = ind[k].max(*prev_ind - 16);
        } else {
            let ind_tmp = ind[k] - 4;
            let threshold = 8 + *prev_ind;
            if ind_tmp > threshold {
                *prev_ind += 2 * ind_tmp - threshold;
            } else {
                *prev_ind += ind_tmp;
            }
        }
        *prev_ind = (*prev_ind).clamp(0, 63);
        gain_q16[k] = log2lin((smulwb(1907825, *prev_ind) + 2090).min(3967));
    }
}

/// Pitch lags per subframe from the lag index and contour (RFC 6716
/// 4.2.7.6.1, `silk_decode_pitch`).
fn decode_pitch(lag_index: i32, contour: usize, fs_khz: usize, nb_subfr: usize) -> [i32; 4] {
    let min_lag = 2 * fs_khz as i32;
    let max_lag = 18 * fs_khz as i32;
    let lag = min_lag + lag_index;
    let mut out = [0i32; 4];
    for (k, o) in out.iter_mut().enumerate().take(nb_subfr) {
        let off = match (fs_khz == 8, nb_subfr == 4) {
            (true, true) => PITCH_CB_NB_20[contour.min(10)][k],
            (true, false) => PITCH_CB_NB_10[contour.min(2)][k],
            (false, true) => PITCH_CB_20[contour.min(33)][k],
            (false, false) => PITCH_CB_10[contour.min(11)][k],
        };
        *o = (lag + off as i32).clamp(min_lag, max_lag);
    }
    out
}

/// Splits `p` pulses between two halves of a partition.
fn decode_split(dec: &mut RangeDecoder, p: i32, table: &[u8; 152]) -> (i32, i32) {
    if p > 0 {
        let a = dec.dec_icdf(&table[shell_offset(p as usize)..], 8) as i32;
        (a, p - a)
    } else {
        (0, 0)
    }
}

/// Distributes the pulses of a 16-sample block down the binary tree
/// (RFC 6716 4.2.7.8.3, `silk_shell_decoder`).
fn shell_decoder(out: &mut [i32], dec: &mut RangeDecoder, pulses4: i32) {
    let mut p3 = [0i32; 2];
    let mut p2 = [0i32; 4];
    let mut p1 = [0i32; 8];
    (p3[0], p3[1]) = decode_split(dec, pulses4, &SHELL_16_ICDF);
    (p2[0], p2[1]) = decode_split(dec, p3[0], &SHELL_8_ICDF);
    (p1[0], p1[1]) = decode_split(dec, p2[0], &SHELL_4_ICDF);
    (out[0], out[1]) = decode_split(dec, p1[0], &SHELL_2_ICDF);
    (out[2], out[3]) = decode_split(dec, p1[1], &SHELL_2_ICDF);
    (p1[2], p1[3]) = decode_split(dec, p2[1], &SHELL_4_ICDF);
    (out[4], out[5]) = decode_split(dec, p1[2], &SHELL_2_ICDF);
    (out[6], out[7]) = decode_split(dec, p1[3], &SHELL_2_ICDF);
    (p2[2], p2[3]) = decode_split(dec, p3[1], &SHELL_8_ICDF);
    (p1[4], p1[5]) = decode_split(dec, p2[2], &SHELL_4_ICDF);
    (out[8], out[9]) = decode_split(dec, p1[4], &SHELL_2_ICDF);
    (out[10], out[11]) = decode_split(dec, p1[5], &SHELL_2_ICDF);
    (p1[6], p1[7]) = decode_split(dec, p2[3], &SHELL_4_ICDF);
    (out[12], out[13]) = decode_split(dec, p1[6], &SHELL_2_ICDF);
    (out[14], out[15]) = decode_split(dec, p1[7], &SHELL_2_ICDF);
}

/// Decodes the excitation pulses of one frame (RFC 6716 4.2.7.8.1 to
/// 4.2.7.8.5, `silk_decode_pulses`).
fn decode_pulses(
    dec: &mut RangeDecoder,
    signal_type: i32,
    quant_offset_type: i32,
    frame_length: usize,
) -> [i32; MAX_FRAME_LENGTH] {
    let mut pulses = [0i32; MAX_FRAME_LENGTH];
    let rate_level = dec.dec_icdf(&RATE_LEVEL_ICDF[(signal_type >> 1) as usize], 8);
    // 16-sample blocks; 10 ms at 12 kHz has a half block, padded.
    let blocks = frame_length.div_ceil(16).min(MAX_FRAME_LENGTH / 16);
    let mut sum_pulses = [0i32; MAX_FRAME_LENGTH / 16];
    let mut n_lshifts = [0i32; MAX_FRAME_LENGTH / 16];
    for i in 0..blocks {
        sum_pulses[i] = dec.dec_icdf(&PULSE_COUNT_ICDF[rate_level], 8) as i32;
        // 17 is an escape: one more LSB level per escape.
        while sum_pulses[i] == 17 {
            n_lshifts[i] += 1;
            let table = &PULSE_COUNT_ICDF[9][(n_lshifts[i] == 10) as usize..];
            sum_pulses[i] = dec.dec_icdf(table, 8) as i32;
            if n_lshifts[i] > 10 {
                // Not reachable with the shifted table; guard anyway.
                break;
            }
        }
    }
    for i in 0..blocks {
        if sum_pulses[i] > 0 {
            shell_decoder(&mut pulses[i * 16..i * 16 + 16], dec, sum_pulses[i].min(16));
        }
    }
    // Least significant bits.
    for i in 0..blocks {
        if n_lshifts[i] > 0 {
            for q in pulses[i * 16..i * 16 + 16].iter_mut() {
                let mut abs_q = *q;
                for _ in 0..n_lshifts[i] {
                    abs_q = (abs_q << 1) + dec.dec_icdf(&LSB_ICDF, 8) as i32;
                }
                *q = abs_q;
            }
            sum_pulses[i] |= n_lshifts[i] << 5;
        }
    }
    // Signs (4.2.7.8.5).
    let sign_base = 7 * (quant_offset_type + 2 * signal_type) as usize;
    for i in 0..blocks {
        let p = sum_pulses[i];
        if p > 0 {
            let icdf = [SIGN_ICDF[sign_base + (p & 0x1f).min(6) as usize], 0];
            for q in pulses[i * 16..i * 16 + 16].iter_mut() {
                if *q > 0 && dec.dec_icdf(&icdf, 8) == 0 {
                    *q = -*q;
                }
            }
        }
    }
    pulses
}

/// Mid/side stereo state (`stereo_dec_state`).
#[derive(Clone, Default)]
struct StereoState {
    pred_prev_q13: [i32; 2],
    s_mid: [i16; 2],
    s_side: [i16; 2],
}

/// Reads the two stereo prediction weights (RFC 6716 4.2.7.1,
/// `silk_stereo_decode_pred`).
fn stereo_decode_pred(dec: &mut RangeDecoder) -> [i32; 2] {
    let n = dec.dec_icdf(&STEREO_PRED_JOINT_ICDF, 8) as i32;
    let mut ix = [[0i32; 3]; 2];
    ix[0][2] = n / 5;
    ix[1][2] = n - 5 * ix[0][2];
    for v in ix.iter_mut() {
        v[0] = dec.dec_icdf(&UNIFORM3_ICDF, 8) as i32;
        v[1] = dec.dec_icdf(&UNIFORM5_ICDF, 8) as i32;
    }
    let mut pred = [0i32; 2];
    for n in 0..2 {
        let i = (ix[n][0] + 3 * ix[n][2]).min(14) as usize;
        let low = STEREO_PRED_QUANT_Q13[i];
        let step = smulwb(STEREO_PRED_QUANT_Q13[i + 1] - low, 6554);
        pred[n] = low + smulbb(step, 2 * ix[n][1] + 1);
    }
    pred[0] -= pred[1];
    pred
}

/// Converts mid/side to left/right, predicting the side from the mid
/// with weights interpolated over the first 8 ms (RFC 6716 4.2.8,
/// `silk_stereo_MS_to_LR`). Both buffers hold two samples of history
/// followed by `n` new samples.
fn stereo_ms_to_lr(st: &mut StereoState, x1: &mut [i16], x2: &mut [i16], pred_q13: [i32; 2], fs_khz: usize, n: usize) {
    x1[..2].copy_from_slice(&st.s_mid);
    x2[..2].copy_from_slice(&st.s_side);
    st.s_mid.copy_from_slice(&x1[n..n + 2]);
    st.s_side.copy_from_slice(&x2[n..n + 2]);

    let mut pred0 = st.pred_prev_q13[0];
    let mut pred1 = st.pred_prev_q13[1];
    let interp = 8 * fs_khz;
    let denom_q16 = (1 << 16) / interp as i32;
    let delta0 = rshift_round(smulbb(pred_q13[0] - st.pred_prev_q13[0], denom_q16), 16);
    let delta1 = rshift_round(smulbb(pred_q13[1] - st.pred_prev_q13[1], denom_q16), 16);
    for i in 0..n {
        if i < interp {
            pred0 += delta0;
            pred1 += delta1;
        } else {
            pred0 = pred_q13[0];
            pred1 = pred_q13[1];
        }
        let sum = (x1[i] as i32 + x1[i + 2] as i32 + ((x1[i + 1] as i32) << 1)) << 9;
        let sum = smlawb((x2[i + 1] as i32) << 8, sum, pred0);
        let sum = smlawb(sum, (x1[i + 1] as i32) << 11, pred1);
        x2[i + 1] = sat16(rshift_round(sum, 8));
    }
    st.pred_prev_q13 = pred_q13;
    for i in 0..n {
        let m = x1[i + 1] as i32;
        let s = x2[i + 1] as i32;
        x1[i + 1] = sat16(m + s);
        x2[i + 1] = sat16(m - s);
    }
}

/// The SILK decoder for one Opus stream (`silk_decoder`), up to two
/// channels.
pub(crate) struct SilkDecoder {
    ch: [ChannelState; 2],
    stereo: StereoState,
    n_channels_api: usize,
    n_channels_internal: usize,
    prev_decode_only_middle: bool,
}

/// Errors reported to the Opus layer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SilkError {
    /// The frame duration is not 10, 20, 40 or 60 ms.
    BadFrameSize,
    /// The internal sampling rate is not 8, 12 or 16 kHz.
    BadSampleRate,
}

impl SilkDecoder {
    pub(crate) fn new() -> SilkDecoder {
        SilkDecoder {
            ch: [ChannelState::new(), ChannelState::new()],
            stereo: StereoState::default(),
            n_channels_api: 0,
            n_channels_internal: 0,
            prev_decode_only_middle: false,
        }
    }

    /// Clears all signal history (`silk_ResetDecoder`).
    pub(crate) fn reset(&mut self) {
        self.ch = [ChannelState::new(), ChannelState::new()];
        self.stereo = StereoState::default();
        self.prev_decode_only_middle = false;
    }

    /// Decodes one 10 or 20 ms SILK frame from `dec` (`silk_Decode`) and
    /// appends it to `out` as 48 kHz samples, interleaved over
    /// `channels_api` channels. `payload_ms` is the duration of the whole
    /// Opus frame (10 to 60 ms), `new_packet` is true for its first SILK
    /// frame. Returns the number of samples per channel produced.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decode(
        &mut self,
        dec: &mut RangeDecoder,
        channels_api: usize,
        channels_internal: usize,
        internal_rate: u32,
        payload_ms: usize,
        new_packet: bool,
        out: &mut Vec<i16>,
    ) -> Result<usize, SilkError> {
        let ca = channels_api.clamp(1, 2);
        let ci = channels_internal.clamp(1, 2);
        if new_packet {
            for c in self.ch.iter_mut() {
                c.n_frames_decoded = 0;
            }
        }
        if ci > self.n_channels_internal {
            self.ch[1] = ChannelState::new();
        }
        let stereo_to_mono =
            ci == 1 && self.n_channels_internal == 2 && internal_rate == 1000 * self.ch[0].fs_khz as u32;

        if self.ch[0].n_frames_decoded == 0 {
            let (frames, subfr) = match payload_ms {
                10 => (1, 2),
                20 => (1, 4),
                40 => (2, 4),
                60 => (3, 4),
                _ => return Err(SilkError::BadFrameSize),
            };
            let fs_khz = ((internal_rate >> 10) + 1) as usize;
            if ![8, 12, 16].contains(&fs_khz) {
                return Err(SilkError::BadSampleRate);
            }
            for c in self.ch.iter_mut().take(ci) {
                c.n_frames_per_packet = frames;
                c.nb_subfr = subfr;
                c.set_fs(fs_khz, 48000);
            }
        }
        if ca == 2 && ci == 2 && (self.n_channels_api == 1 || self.n_channels_internal == 1) {
            self.stereo.pred_prev_q13 = [0; 2];
            self.stereo.s_side = [0; 2];
            self.ch[1].resampler = self.ch[0].resampler.clone();
        }
        self.n_channels_api = ca;
        self.n_channels_internal = ci;

        if self.ch[0].n_frames_decoded == 0 {
            // VAD and LBRR flags of all frames of the packet (4.2.3, 4.2.4).
            for c in self.ch.iter_mut().take(ci) {
                for i in 0..c.n_frames_per_packet {
                    c.vad_flags[i] = dec.dec_bit_logp(1);
                }
                c.lbrr_flag = dec.dec_bit_logp(1);
            }
            for c in self.ch.iter_mut().take(ci) {
                c.lbrr_flags = [false; 3];
                if c.lbrr_flag {
                    if c.n_frames_per_packet == 1 {
                        c.lbrr_flags[0] = true;
                    } else {
                        let icdf: &[u8] =
                            if c.n_frames_per_packet == 2 { &LBRR_FLAGS_40_ICDF } else { &LBRR_FLAGS_60_ICDF };
                        let sym = dec.dec_icdf(icdf, 8) + 1;
                        for i in 0..c.n_frames_per_packet {
                            c.lbrr_flags[i] = (sym >> i) & 1 != 0;
                        }
                    }
                }
            }
            // Skip the LBRR (forward error correction) frames (4.2.5).
            for i in 0..self.ch[0].n_frames_per_packet {
                for n in 0..ci {
                    if self.ch[n].lbrr_flags[i] {
                        if ci == 2 && n == 0 {
                            stereo_decode_pred(dec);
                            if !self.ch[1].lbrr_flags[i] {
                                dec.dec_icdf(&STEREO_ONLY_MID_ICDF, 8);
                            }
                        }
                        let cond = if i > 0 && self.ch[n].lbrr_flags[i - 1] {
                            CondCoding::Conditionally
                        } else {
                            CondCoding::Independently
                        };
                        let ix = self.ch[n].decode_indices(dec, i, true, cond);
                        let len = self.ch[n].frame_length;
                        decode_pulses(dec, ix.signal_type, ix.quant_offset_type, len);
                    }
                }
            }
        }

        // Stereo prediction weights and the mid-only flag.
        let mut ms_pred_q13 = [0i32; 2];
        let mut decode_only_middle = false;
        if ci == 2 {
            ms_pred_q13 = stereo_decode_pred(dec);
            let idx = self.ch[0].n_frames_decoded.min(2);
            if !self.ch[1].vad_flags[idx] {
                decode_only_middle = dec.dec_icdf(&STEREO_ONLY_MID_ICDF, 8) != 0;
            }
        }
        // The side channel restarts after mid-only frames.
        if ci == 2 && !decode_only_middle && self.prev_decode_only_middle {
            let s = &mut self.ch[1];
            s.out_buf = [0; OUT_BUF_LEN];
            s.slpc_q14_buf = [0; MAX_LPC_ORDER];
            s.lag_prev = 100;
            s.last_gain_index = 10;
            s.prev_signal_type = TYPE_NO_VOICE_ACTIVITY;
            s.first_frame_after_reset = true;
        }

        let flen = self.ch[0].frame_length;
        let mut bufs = [vec![0i16; flen + 2], vec![0i16; flen + 2]];
        let has_side = !decode_only_middle;
        for n in 0..ci {
            if n == 0 || has_side {
                let frame_index = self.ch[0].n_frames_decoded as isize - n as isize;
                let cond = if frame_index <= 0 {
                    CondCoding::Independently
                } else if n > 0 && self.prev_decode_only_middle {
                    CondCoding::IndependentlyNoLtpScaling
                } else {
                    CondCoding::Conditionally
                };
                let len = self.ch[n].frame_length.min(flen);
                self.ch[n].decode_frame(dec, &mut bufs[n][2..2 + len], cond);
            }
            self.ch[n].n_frames_decoded += 1;
        }

        let [b0, b1] = &mut bufs;
        if ca == 2 && ci == 2 {
            stereo_ms_to_lr(&mut self.stereo, b0, b1, ms_pred_q13, self.ch[0].fs_khz, flen);
        } else {
            b0[..2].copy_from_slice(&self.stereo.s_mid);
            self.stereo.s_mid.copy_from_slice(&b0[flen..flen + 2]);
        }

        // Resample to 48 kHz and interleave.
        let mut res = [Vec::new(), Vec::new()];
        for n in 0..ca.min(ci) {
            let src = if n == 0 { &b0[1..1 + flen] } else { &b1[1..1 + flen] };
            self.ch[n].resampler.process(&mut res[n], src);
        }
        if ca == 2 && ci == 1 {
            if stereo_to_mono {
                let mut r = Vec::new();
                self.ch[1].resampler.process(&mut r, &b0[1..1 + flen]);
                res[1] = r;
            } else {
                res[1] = res[0].clone();
            }
        }
        let n_out = res[0].len();
        if ca == 1 {
            out.extend_from_slice(&res[0]);
        } else {
            for i in 0..n_out {
                out.push(res[0][i]);
                out.push(res[1].get(i).copied().unwrap_or(0));
            }
        }
        self.prev_decode_only_middle = decode_only_middle;
        Ok(n_out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains_dequant_matches_rfc_formula() {
        // Absolute index 0 with no history: the smallest gain, log2 of
        // about 16.3.
        let mut g = [0; 4];
        let mut prev = 10;
        gains_dequant(&mut g, &[0, 4, 4, 4], &mut prev, false, 4);
        // Index 10 - 16 clamps to 0; deltas of 4 mean "no change".
        assert_eq!(prev, 0);
        assert!(g.iter().all(|&v| v == g[0]));
        assert_eq!(g[0], log2lin(2090));
        // A delta above the threshold counts double.
        let mut prev = 0;
        gains_dequant(&mut g, &[0, 30, 4, 4], &mut prev, false, 2);
        assert_eq!(prev, 2 * 26 - 8);
        assert!(g[1] > g[0]);
    }

    #[test]
    fn pitch_lags_are_clamped() {
        let p = decode_pitch(0, 33, 16, 4);
        assert_eq!(p, [32, 32, 35, 41]);
        let p = decode_pitch(10_000, 0, 8, 2);
        assert_eq!(p[..2], [144, 144]);
    }

    #[test]
    fn garbage_frames_do_not_panic() {
        let mut seed = 99u32;
        for len in 1..400usize {
            let mut d = SilkDecoder::new();
            let mut data = vec![0u8; len % 120 + 1];
            for b in data.iter_mut() {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                *b = (seed >> 16) as u8;
            }
            let rate = [8000, 12000, 16000][len % 3];
            let ms = [10, 20, 40, 60][len % 4];
            let ci = 1 + len % 2;
            let ca = 1 + (len / 2) % 2;
            let mut dec = RangeDecoder::new(&data);
            let mut out = Vec::new();
            let frames = if ms > 20 { ms / 20 } else { 1 };
            for f in 0..frames {
                let n = d.decode(&mut dec, ca, ci, rate, ms, f == 0, &mut out).unwrap();
                assert_eq!(n, if ms == 10 { 480 } else { 960 });
            }
        }
    }
}
