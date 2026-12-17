//! CABAC (H.265 9.3): the arithmetic decoding engine and the context
//! variables of intra slices.

/// rangeTabLps (Table 9-52), by pStateIdx and qRangeIdx.
static RANGE_LPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240], [128, 167, 197, 227], [128, 158, 187, 216], [123, 150, 178, 205],
    [116, 142, 169, 195], [111, 135, 160, 185], [105, 128, 152, 175], [100, 122, 144, 166],
    [95, 116, 137, 158], [90, 110, 130, 150], [85, 104, 123, 142], [81, 99, 117, 135],
    [77, 94, 111, 128], [73, 89, 105, 122], [69, 85, 100, 116], [66, 80, 95, 110],
    [62, 76, 90, 104], [59, 72, 86, 99], [56, 69, 81, 94], [53, 65, 77, 89],
    [51, 62, 73, 85], [48, 59, 69, 80], [46, 56, 66, 76], [43, 53, 63, 72],
    [41, 50, 59, 69], [39, 48, 56, 65], [37, 45, 54, 62], [35, 43, 51, 59],
    [33, 41, 48, 56], [32, 39, 46, 53], [30, 37, 43, 50], [29, 35, 41, 48],
    [27, 33, 39, 45], [26, 31, 37, 43], [24, 30, 35, 41], [23, 28, 33, 39],
    [22, 27, 32, 37], [21, 26, 30, 35], [20, 24, 29, 33], [19, 23, 27, 31],
    [18, 22, 26, 30], [17, 21, 25, 28], [16, 20, 23, 27], [15, 19, 22, 25],
    [14, 18, 21, 24], [14, 17, 20, 23], [13, 16, 19, 22], [12, 15, 18, 21],
    [12, 14, 17, 20], [11, 14, 16, 19], [11, 13, 15, 18], [10, 12, 15, 17],
    [10, 12, 14, 16], [9, 11, 13, 15], [9, 11, 12, 14], [8, 10, 12, 14],
    [8, 9, 11, 13], [7, 9, 11, 12], [7, 9, 10, 12], [7, 8, 10, 11],
    [6, 8, 9, 11], [6, 7, 9, 10], [6, 7, 8, 9], [2, 2, 2, 2],
];

/// transIdxLps (Table 9-53).
static TRANS_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21, 21,
    22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34, 34,
    35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

/// State transitions of a context `pStateIdx << 1 | valMps`: index
/// `state | 128` after an LPS, `state` after an MPS (Table 9-53).
static NEXT_STATE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut s = 0;
    while s < 128 {
        let state = s >> 1;
        let mps = s & 1;
        t[s] = if state < 62 { (s + 2) as u8 } else { s as u8 };
        t[s | 128] = if state == 0 { (mps ^ 1) as u8 } else { (TRANS_LPS[state] << 1) | mps as u8 };
        s += 1;
    }
    t
};

/// The arithmetic decoder (9.3.4.3). `value` holds ivlOffset followed by
/// `bits` bits read ahead; ivlOffset is `value >> bits`.
#[derive(Clone, Copy)]
pub(super) struct Engine<'a> {
    data: &'a [u8],
    pos: usize,
    value: u64,
    bits: i32,
    range: u32,
}

#[cold]
#[inline(never)]
fn refill(data: &[u8], mut pos: usize, mut value: u64, mut bits: i32) -> (usize, u64, i32) {
    if bits <= 40 && pos + 6 <= data.len() {
        // Whole bytes up to 48 bits ahead, in one load.
        let n = (((47 - bits) / 8) as usize).min(6);
        let w = u64::from_be_bytes([0, 0, data[pos], data[pos + 1], data[pos + 2], data[pos + 3], data[pos + 4], data[pos + 5]]);
        value = (value << (8 * n)) | (w >> (8 * (6 - n)));
        pos += n;
        bits += 8 * n as i32;
    }
    while bits <= 40 {
        let b = if pos < data.len() { data[pos] } else { 0 };
        pos += 1;
        value = (value << 8) | u64::from(b);
        bits += 8;
    }
    (pos, value, bits)
}

impl<'a> Engine<'a> {
    /// Starts decoding at byte `pos` of `data` (9.3.2.5).
    pub fn new(data: &'a [u8], pos: usize) -> Self {
        let mut e = Engine { data, pos, value: 0, bits: -9, range: 510 };
        e.refill();
        e
    }

    /// Restarts the engine at byte `pos` (after PCM samples, at a new
    /// substream).
    pub fn restart(&mut self, pos: usize) {
        *self = Engine::new(self.data, pos);
    }

    /// True once the decoder has read past the end of the data (the data
    /// is then decoded as if followed by zeros).
    pub fn overrun(&self) -> bool {
        self.pos > self.data.len() + 8
    }

    #[inline(always)]
    fn refill(&mut self) {
        // By value, so that an engine copied into a local stays in registers.
        (self.pos, self.value, self.bits) = refill(self.data, self.pos, self.value, self.bits);
    }

    /// The byte after the last bit read by the 9-bit decoder model, rounded
    /// up to a byte boundary: where data continues after a terminating bin
    /// of 1 and byte alignment.
    pub fn aligned_pos(&self) -> usize {
        let consumed = self.pos as i64 * 8 - i64::from(self.bits);
        ((consumed + 7) / 8) as usize
    }

    /// DecodeDecision (9.3.4.3.2). `ctx` is `pStateIdx << 1 | valMps`.
    #[inline(always)]
    pub fn decision(&mut self, ctx: &mut u8) -> u32 {
        let s = *ctx as usize & 127;
        let lps = u32::from(RANGE_LPS[s >> 1][((self.range >> 6) & 3) as usize]);
        let rmps = self.range - lps;
        let scaled = u64::from(rmps) << self.bits;
        let is_lps = self.value >= scaled;
        // Branch-free: the bins of sig_coeff_flag and friends are close to
        // random, and mispredicted branches cost more than the selects.
        self.value -= scaled & 0u64.wrapping_sub(u64::from(is_lps));
        let range = if is_lps { lps } else { rmps };
        let shift = range.leading_zeros() as i32 - 23;
        self.range = range << shift;
        self.bits -= shift;
        *ctx = NEXT_STATE[s | (usize::from(is_lps) << 7)];
        if self.bits < 0 {
            self.refill();
        }
        (s as u32 & 1) ^ u32::from(is_lps)
    }

    /// DecodeBypass (9.3.4.3.4).
    #[inline(always)]
    pub fn bypass(&mut self) -> u32 {
        self.bits -= 1;
        if self.bits < 0 {
            self.refill();
        }
        let scaled = u64::from(self.range) << self.bits;
        // Branch-free: sign bins are random.
        let bin = u64::from(self.value >= scaled);
        self.value -= scaled & 0u64.wrapping_sub(bin);
        bin as u32
    }

    /// `n` bypass bins as an unsigned number, first bin most significant.
    ///
    /// Bypass decoding is binary long division of ivlOffset by ivlCurrRange,
    /// so `n` bins are the quotient of one division (no branch per bin).
    #[inline]
    pub fn bypass_bits(&mut self, n: u32) -> u32 {
        if n > 16 {
            let hi = self.bypass_bits(n - 16);
            return (hi << 16) | self.bypass_bits(16);
        }
        if self.bits < n as i32 {
            self.refill();
        }
        self.bits -= n as i32;
        let s = self.bits as u32;
        // value < range << (bits + n), so the shifted value has at most 25
        // bits and q < 2^n; the min only matters for damaged streams, where
        // ivlOffset may start at or above ivlCurrRange.
        let q = ((self.value >> s) as u32 / self.range).min((1 << n) - 1);
        self.value -= u64::from(q * self.range) << s;
        q
    }

    /// Bypass bins up to the first 0 or `max` 1s: the number of 1s
    /// (a unary prefix). The 0 is consumed. (Bin by bin: the prefixes are
    /// short, and one division per prefix measured no faster.)
    #[inline]
    pub fn bypass_ones(&mut self, max: u32) -> u32 {
        let mut ones = 0;
        while ones < max && self.bypass() == 1 {
            ones += 1;
        }
        ones
    }

    /// The alignment before bypass bins when
    /// cabac_bypass_alignment_enabled_flag is 1 (9.3.4.3.6): ivlCurrRange
    /// becomes 256, so that each bypass bin is one bit of the data.
    pub fn align_bypass(&mut self) {
        self.range = 256;
    }

    /// DecodeTerminate (9.3.4.3.5).
    pub fn terminate(&mut self) -> u32 {
        self.range -= 2;
        let scaled = u64::from(self.range) << self.bits;
        if self.value >= scaled {
            1
        } else {
            if self.range < 256 {
                self.range <<= 1;
                self.bits -= 1;
                if self.bits < 0 {
                    self.refill();
                }
            }
            0
        }
    }

}

// Context variable layout: offsets into one array.
pub(super) const SAO_MERGE: usize = 0;
pub(super) const SAO_TYPE: usize = 1;
pub(super) const SPLIT_CU: usize = 2; // 3
pub(super) const TRANSQUANT_BYPASS: usize = 5;
pub(super) const PART_MODE: usize = 6;
pub(super) const PREV_INTRA_LUMA: usize = 7;
pub(super) const INTRA_CHROMA: usize = 8;
pub(super) const SPLIT_TRANSFORM: usize = 9; // 3
pub(super) const CBF_LUMA: usize = 12; // 2
pub(super) const CBF_CHROMA: usize = 14; // 5
pub(super) const CU_QP_DELTA: usize = 19; // 2
pub(super) const CHROMA_QP_OFFSET_FLAG: usize = 21;
pub(super) const CHROMA_QP_OFFSET_IDX: usize = 22;
pub(super) const TRANSFORM_SKIP: usize = 23; // 2
pub(super) const LAST_X: usize = 25; // 18
pub(super) const LAST_Y: usize = 43; // 18
pub(super) const CODED_SUB_BLOCK: usize = 61; // 4
pub(super) const SIG_COEFF: usize = 65; // 44
pub(super) const GREATER1: usize = 109; // 24
pub(super) const GREATER2: usize = 133; // 6
pub(super) const LOG2_RES_SCALE: usize = 139; // 8
pub(super) const RES_SCALE_SIGN: usize = 147; // 2
pub(super) const NUM_CTX: usize = 149;

/// initValue of every context for initType 0 (I slices), Tables 9-5 to
/// 9-37, in the layout above.
static INIT_VALUES: [u8; NUM_CTX] = [
    153, // sao_merge_left_flag / sao_merge_up_flag
    200, // sao_type_idx_luma / chroma
    139, 141, 157, // split_cu_flag
    154, // cu_transquant_bypass_flag
    184, // part_mode
    184, // prev_intra_luma_pred_flag
    63,  // intra_chroma_pred_mode
    153, 138, 138, // split_transform_flag
    111, 141, // cbf_luma
    94, 138, 182, 154, 154, // cbf_cb, cbf_cr
    154, 154, // cu_qp_delta_abs
    154, // cu_chroma_qp_offset_flag
    154, // cu_chroma_qp_offset_idx
    139, 139, // transform_skip_flag luma, chroma
    // last_sig_coeff_x_prefix
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
    // last_sig_coeff_y_prefix
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
    91, 171, 134, 141, // coded_sub_block_flag
    // sig_coeff_flag (42) and the two transform_skip_context ones
    111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179, 153,
    125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152, 136, 153, 136, 139, 111, 136,
    139, 111, 141, 111,
    // coeff_abs_level_greater1_flag
    140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179, 166, 182,
    140, 227, 122, 197,
    138, 153, 136, 167, 152, 152, // coeff_abs_level_greater2_flag
    154, 154, 154, 154, 154, 154, 154, 154, // log2_res_scale_abs_plus1
    154, 154, // res_scale_sign_flag
];

/// Context variables (9.3.2.2) for a slice QP: `pStateIdx << 1 | valMps`.
pub(super) fn init_contexts(qp: i32) -> [u8; NUM_CTX] {
    let mut out = [0u8; NUM_CTX];
    let qp = qp.clamp(0, 51);
    for (o, &v) in out.iter_mut().zip(INIT_VALUES.iter()) {
        let slope = i32::from(v >> 4) * 5 - 45;
        let offset = (i32::from(v & 15) << 3) - 16;
        let pre = (((slope * qp) >> 4) + offset).clamp(1, 126);
        *o = if pre <= 63 { ((63 - pre) << 1) as u8 } else { (((pre - 64) << 1) | 1) as u8 };
    }
    out
}

#[cfg(test)]
mod bypass_tests {
    use super::*;

    /// The batched bypass reads agree with bin-by-bin reads.
    #[test]
    fn batched_bypass_matches_single_bins() {
        let mut seed = 99u32;
        let data: Vec<u8> = (0..4000)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        for (start, ctx) in [(0usize, 40u8), (17, 3), (100, 125), (333, 80)] {
            let mut a = Engine::new(&data, start);
            let mut b = Engine::new(&data, start);
            let mut ctx_a = ctx;
            let mut ctx_b = ctx;
            for i in 0..3000u32 {
                let n = (i * 7) % 20;
                let mut v = 0;
                for _ in 0..n {
                    v = (v << 1) | a.bypass();
                }
                assert_eq!(v, b.bypass_bits(n), "bits n={n} i={i}");
                let max = 1 + (i * 5) % 34;
                let mut ones = 0;
                while ones < max && a.bypass() == 1 {
                    ones += 1;
                }
                assert_eq!(ones, b.bypass_ones(max), "ones max={max} i={i}");
                assert_eq!(a.decision(&mut ctx_a), b.decision(&mut ctx_b));
                // The same offset after the same number of bits (refills may differ).
                let at = |e: &Engine| (e.value >> e.bits, e.pos as i64 * 8 - i64::from(e.bits), e.range);
                assert_eq!(at(&a), at(&b), "i={i}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn engine_speed() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let mut ctx = init_contexts(30);
        let t = std::time::Instant::now();
        let mut e = Engine::new(&data, 0);
        let mut acc = 0;
        for i in 0..1_000_000usize {
            acc += e.decision(&mut ctx[i & 63]);
        }
        println!("1M decisions: {:?} ({acc})", t.elapsed());
        let t = std::time::Instant::now();
        let mut e = Engine::new(&data, 0);
        for _ in 0..1_000_000usize {
            acc += e.bypass();
        }
        println!("1M bypass: {:?} ({acc})", t.elapsed());
    }
}
