//! Resampling of the SILK output (8, 12 or 16 kHz) to the 48 kHz Opus
//! output rate.
//!
//! RFC 6716 4.2.9 leaves the resampler to the implementation, only asking
//! for a small delay. This follows the libopus decoder (`silk_resampler`
//! with `silk_resampler_private_IIR_FIR`), so that output matches libopus
//! sample for sample: a 2x upsampler made of all-pass filters, followed
//! by an 8-tap polyphase FIR interpolator with 12 phases. A fixed input
//! delay (Table 54 of the RFC gives the same values in ms) aligns SILK
//! with the CELT layer.

use super::lpc::{rshift_round, sat16, smlawb, smulwb, smulww};
use super::tables::{RESAMPLER_FRAC_FIR_12, RESAMPLER_UP2_HQ_0, RESAMPLER_UP2_HQ_1};

/// Taps of the interpolation FIR.
const ORDER_FIR: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Copy,
    IirFir,
}

/// Resampler state for one channel.
#[derive(Clone, Debug)]
pub(crate) struct Resampler {
    kind: Kind,
    s_iir: [i32; 6],
    s_fir: [i16; ORDER_FIR],
    delay_buf: [i16; 48],
    input_delay: usize,
    fs_in_khz: usize,
    batch_size: usize,
    inv_ratio_q16: i32,
}

impl Resampler {
    /// A resampler from `fs_in` (8000, 12000 or 16000) to `fs_out`
    /// (48000, or `fs_in` itself).
    pub(crate) fn new(fs_in: u32, fs_out: u32) -> Resampler {
        // Input delay in samples by input and output rate (libopus
        // `delay_matrix_dec`), outputs 8, 12, 16, 24, 48 kHz.
        const DELAY: [[u8; 5]; 3] = [[4, 0, 2, 0, 0], [0, 9, 4, 7, 4], [0, 3, 12, 7, 7]];
        let rate_id = |r: u32| -> usize {
            match r {
                8000 => 0,
                12000 => 1,
                16000 => 2,
                24000 => 3,
                _ => 4,
            }
        };
        let fs_in_khz = (fs_in / 1000) as usize;
        let kind = if fs_out > fs_in { Kind::IirFir } else { Kind::Copy };
        let up2x = if kind == Kind::IirFir { 1 } else { 0 };
        let mut inv_ratio_q16 = (((fs_in as i64) << (14 + up2x)) / fs_out as i64) as i32 * 4;
        // Round the ratio up.
        while smulww(inv_ratio_q16, fs_out as i32) < (fs_in << up2x) as i32 {
            inv_ratio_q16 += 1;
        }
        Resampler {
            kind,
            s_iir: [0; 6],
            s_fir: [0; ORDER_FIR],
            delay_buf: [0; 48],
            input_delay: DELAY[rate_id(fs_in).min(2)][rate_id(fs_out)] as usize,
            fs_in_khz,
            batch_size: fs_in_khz * 10,
            inv_ratio_q16,
        }
    }

    /// Resamples `input` (at least 1 ms) and appends the result to `out`.
    pub(crate) fn process(&mut self, out: &mut Vec<i16>, input: &[i16]) {
        let in_len = input.len();
        if in_len < self.fs_in_khz {
            return;
        }
        let n = self.fs_in_khz - self.input_delay;
        // The first millisecond goes through the delay buffer.
        self.delay_buf[self.input_delay..self.fs_in_khz].copy_from_slice(&input[..n]);
        match self.kind {
            Kind::Copy => {
                out.extend_from_slice(&self.delay_buf[..self.fs_in_khz]);
                out.extend_from_slice(&input[n..in_len - self.input_delay]);
            }
            Kind::IirFir => {
                let first: Vec<i16> = self.delay_buf[..self.fs_in_khz].to_vec();
                self.iir_fir(out, &first);
                self.iir_fir(out, &input[n..in_len - self.input_delay]);
            }
        }
        self.delay_buf[..self.input_delay].copy_from_slice(&input[in_len - self.input_delay..]);
    }

    /// 2x upsampling followed by fractional interpolation
    /// (`silk_resampler_private_IIR_FIR`).
    fn iir_fir(&mut self, out: &mut Vec<i16>, mut input: &[i16]) {
        let mut buf = vec![0i16; 2 * self.batch_size + ORDER_FIR];
        buf[..ORDER_FIR].copy_from_slice(&self.s_fir);
        let inc = self.inv_ratio_q16;
        let mut n_in;
        loop {
            n_in = input.len().min(self.batch_size);
            up2_hq(&mut self.s_iir, &mut buf[ORDER_FIR..ORDER_FIR + 2 * n_in], &input[..n_in]);
            let max_index_q16 = (n_in as i32) << 17;
            let mut index_q16 = 0i32;
            while index_q16 < max_index_q16 {
                let t = smulwb(index_q16 & 0xffff, 12) as usize;
                let b = &buf[(index_q16 >> 16) as usize..];
                let f0 = &RESAMPLER_FRAC_FIR_12[t];
                let f1 = &RESAMPLER_FRAC_FIR_12[11 - t];
                let mut res_q15 = b[0] as i32 * f0[0];
                res_q15 += b[1] as i32 * f0[1];
                res_q15 += b[2] as i32 * f0[2];
                res_q15 += b[3] as i32 * f0[3];
                res_q15 += b[4] as i32 * f1[3];
                res_q15 += b[5] as i32 * f1[2];
                res_q15 += b[6] as i32 * f1[1];
                res_q15 += b[7] as i32 * f1[0];
                out.push(sat16(rshift_round(res_q15, 15)));
                index_q16 += inc;
            }
            input = &input[n_in..];
            if input.is_empty() {
                break;
            }
            buf.copy_within(2 * n_in..2 * n_in + ORDER_FIR, 0);
        }
        self.s_fir.copy_from_slice(&buf[2 * n_in..2 * n_in + ORDER_FIR]);
    }
}

/// Upsamples by two with two chains of three all-pass sections
/// (`silk_resampler_private_up2_HQ`).
fn up2_hq(s: &mut [i32; 6], out: &mut [i16], input: &[i16]) {
    let allpass = |s: &mut [i32; 6], base: usize, c: &[i32; 3], x: i32| -> i32 {
        let y = x.wrapping_sub(s[base]);
        let xx = smulwb(y, c[0]);
        let o1 = s[base].wrapping_add(xx);
        s[base] = x.wrapping_add(xx);
        let y = o1.wrapping_sub(s[base + 1]);
        let xx = smulwb(y, c[1]);
        let o2 = s[base + 1].wrapping_add(xx);
        s[base + 1] = o1.wrapping_add(xx);
        let y = o2.wrapping_sub(s[base + 2]);
        let xx = smlawb(y, y, c[2]);
        let o3 = s[base + 2].wrapping_add(xx);
        s[base + 2] = o2.wrapping_add(xx);
        o3
    };
    for (k, &v) in input.iter().enumerate() {
        let in32 = (v as i32) << 10;
        let even = allpass(s, 0, &RESAMPLER_UP2_HQ_0, in32);
        out[2 * k] = sat16(rshift_round(even, 10));
        let odd = allpass(s, 3, &RESAMPLER_UP2_HQ_1, in32);
        out[2 * k + 1] = sat16(rshift_round(odd, 10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_lengths_and_dc_gain() {
        for fs in [8000u32, 12000, 16000] {
            let mut r = Resampler::new(fs, 48000);
            let n = (fs / 50) as usize;
            let mut out = Vec::new();
            for _ in 0..5 {
                r.process(&mut out, &vec![10000i16; n]);
            }
            assert_eq!(out.len(), 5 * 960);
            // After settling, a constant passes through at unit gain.
            let last = out[out.len() - 1] as i32;
            assert!((last - 10000).abs() < 30, "{fs}: {last}");
        }
    }
}
