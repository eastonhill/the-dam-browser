//! The range decoder of RFC 6716 section 4.1 ("ec_dec" in the reference
//! implementation).
//!
//! Opus entropy-codes almost everything with a range coder that reads
//! symbols from the front of the frame, and reads "raw bits" (bits that are
//! not worth modelling) from the back of the frame. Both ends share the same
//! byte budget, so the decoder keeps a single bit counter (`tell`) that the
//! CELT layer uses to decide which optional symbols are present.
//!
//! The decoder never fails: reading past the end of the buffer yields zero
//! bytes, exactly as RFC 6716 4.1 requires, and a corrupt stream merely
//! decodes to a garbage (but bounded) signal. An `error` flag records the
//! one detectable inconsistency (an out-of-range `ec_dec_uint` value).

/// Bits of precision in a symbol (RFC 6716 4.1: 8-bit "digits").
const SYM_BITS: u32 = 8;
/// Bits in the state registers.
const CODE_BITS: u32 = 32;
const SYM_MAX: u32 = (1 << SYM_BITS) - 1;
const CODE_TOP: u32 = 1 << (CODE_BITS - 1);
const CODE_BOT: u32 = CODE_TOP >> SYM_BITS;
/// Bits of the first byte that do not fit in the first normalisation step.
const CODE_EXTRA: u32 = (CODE_BITS - 2) % SYM_BITS + 1;
/// `ec_dec_uint` codes values above 2^UINT_BITS partly as raw bits.
const UINT_BITS: u32 = 8;
/// Resolution of `tell_frac`: 1/8 bit.
pub(crate) const BITRES: u32 = 3;

/// Number of bits needed to represent `x` (0 for 0), the `EC_ILOG` of the
/// reference code.
#[inline]
pub(crate) fn ilog(x: u32) -> u32 {
    32 - x.leading_zeros()
}

/// The operations the CELT layer needs from an entropy coder.
///
/// The bit-allocation and band-shape code of CELT is written once and run
/// both by the decoder and (in tests) by a small encoder, as the reference
/// implementation does with its `encode` flag. Every method takes the value
/// an encoder should write and returns the value that was coded: a decoder
/// ignores the argument and returns what it read.
pub(crate) trait Coder {
    /// Bits used so far in 1/8 bit units, rounded up (RFC 6716 4.1.6.2).
    fn tell_frac(&self) -> i32;
    /// A binary symbol whose "1" has probability 2^-logp (4.1.3.2).
    fn bit_logp(&mut self, val: bool, logp: u32) -> bool;

    /// A uniformly distributed integer in `0..ft` (4.1.5).
    fn uint(&mut self, val: u32, ft: u32) -> u32;
    /// `n` raw bits from the end of the frame (4.1.4).
    fn bits(&mut self, val: u32, n: u32) -> u32;
    /// A symbol with an arbitrary frequency table of total `ft`.
    /// `range(s)` gives the `[fl, fh)` interval of symbol `s` and
    /// `find(f)` the symbol whose interval contains the frequency `f`.
    fn freq_symbol(
        &mut self,
        val: u32,
        ft: u32,
        range: &dyn Fn(u32) -> (u32, u32),
        find: &dyn Fn(u32) -> u32,
    ) -> u32;

}

/// Range decoder state over one Opus frame.
pub struct RangeDecoder<'a> {
    buf: &'a [u8],
    /// Read position for range-coded bytes (from the front).
    offs: usize,
    /// Number of bytes consumed from the back by raw bits.
    end_offs: usize,
    /// Raw bits buffered from the back.
    end_window: u32,
    nend_bits: u32,
    /// Total bits consumed, used by `tell`.
    nbits_total: i32,
    /// Size of the current range.
    rng: u32,
    /// Difference between the top of the range and the coded value.
    val: u32,
    /// The last byte read, part of which belongs to the next symbol.
    rem: u32,
    error: bool,
}

impl<'a> RangeDecoder<'a> {
    /// Starts decoding `buf` (RFC 6716 4.1.1).
    pub fn new(buf: &'a [u8]) -> Self {
        let mut d = RangeDecoder {
            buf,
            offs: 0,
            end_offs: 0,
            end_window: 0,
            nend_bits: 0,
            nbits_total: (CODE_BITS + 1 - ((CODE_BITS - CODE_EXTRA) / SYM_BITS) * SYM_BITS) as i32,
            rng: 1 << CODE_EXTRA,
            val: 0,
            rem: 0,
            error: false,
        };
        d.rem = d.read_byte();
        d.val = d.rng - 1 - (d.rem >> (SYM_BITS - CODE_EXTRA));
        d.normalize();
        d
    }

    /// Size of the buffer in bytes.
    pub fn storage(&self) -> usize {
        self.buf.len()
    }

    /// The final range, which an encoder exposes for conformance checks.
    pub fn rng(&self) -> u32 {
        self.rng
    }

    /// True if an impossible value was decoded.
    #[cfg(test)]
    pub fn had_error(&self) -> bool {
        self.error
    }

    fn read_byte(&mut self) -> u32 {
        if self.offs < self.buf.len() {
            let b = self.buf[self.offs];
            self.offs += 1;
            b as u32
        } else {
            0
        }
    }

    fn read_byte_from_end(&mut self) -> u32 {
        if self.end_offs < self.buf.len() {
            self.end_offs += 1;
            self.buf[self.buf.len() - self.end_offs] as u32
        } else {
            0
        }
    }

    /// Keeps `rng` above 2^23 by shifting in new bytes (4.1.2.1).
    fn normalize(&mut self) {
        while self.rng <= CODE_BOT {
            self.nbits_total += SYM_BITS as i32;
            self.rng <<= SYM_BITS;
            let mut sym = self.rem;
            self.rem = self.read_byte();
            sym = (sym << SYM_BITS | self.rem) >> (SYM_BITS - CODE_EXTRA);
            self.val = ((self.val << SYM_BITS).wrapping_add(SYM_MAX & !sym)) & (CODE_TOP - 1);
        }
    }

    /// First half of decoding a symbol with total frequency `ft`
    /// (`ec_decode`, 4.1.2): returns a frequency in `0..ft`.
    pub fn decode(&mut self, ft: u32) -> u32 {
        let ext = self.rng / ft;
        let s = self.val / ext;
        ft - (s + 1).min(ft)
    }

    /// `decode` for a power-of-two total `2^bits` (`ec_decode_bin`).
    pub fn decode_bin(&mut self, bits: u32) -> u32 {
        let ft = 1u32 << bits;
        let ext = self.rng >> bits;
        let s = self.val / ext;
        ft - (s + 1).min(ft)
    }

    /// Second half of decoding a symbol: consumes the interval
    /// `[fl, fh)` of `ft` (`ec_dec_update`).
    pub fn update(&mut self, fl: u32, fh: u32, ft: u32) {
        let ext = self.rng / ft;
        let s = ext * (ft - fh);
        self.val = self.val.wrapping_sub(s);
        self.rng = if fl > 0 { ext * (fh - fl) } else { self.rng - s };
        self.normalize();
    }

    /// Decodes a bit whose probability of being 1 is 2^-logp
    /// (`ec_dec_bit_logp`, 4.1.3.2).
    pub fn dec_bit_logp(&mut self, logp: u32) -> bool {
        let r = self.rng;
        let d = self.val;
        let s = r >> logp;
        let ret = d < s;
        if !ret {
            self.val = d - s;
        }
        self.rng = if ret { s } else { r - s };
        self.normalize();
        ret
    }

    /// Decodes a symbol with an inverse CDF (`ec_dec_icdf`, 4.1.3.3).
    /// The table must end with 0 so the search always terminates.
    pub fn dec_icdf(&mut self, icdf: &[u8], ftb: u32) -> usize {
        let mut s = self.rng;
        let d = self.val;
        let r = s >> ftb;
        let mut ret = 0usize;
        let mut t;
        loop {
            t = s;
            let p = icdf.get(ret).copied().unwrap_or(0) as u32;
            s = r * p;
            if d >= s || ret + 1 >= icdf.len() {
                break;
            }
            ret += 1;
        }
        self.val = d.wrapping_sub(s);
        self.rng = t - s;
        self.normalize();
        ret
    }

    /// Decodes a uniform integer in `0..ft` (`ec_dec_uint`, 4.1.5).
    pub fn dec_uint(&mut self, ft: u32) -> u32 {
        if ft <= 1 {
            return 0;
        }
        let ftm = ft - 1;
        let mut ftb = ilog(ftm);
        if ftb > UINT_BITS {
            ftb -= UINT_BITS;
            let ft1 = (ftm >> ftb) + 1;
            let s = self.decode(ft1);
            self.update(s, s + 1, ft1);
            let t = (s << ftb) | self.dec_bits(ftb);
            if t <= ftm {
                return t;
            }
            self.error = true;
            ftm
        } else {
            let s = self.decode(ft);
            self.update(s, s + 1, ft);
            s
        }
    }

    /// Reads `bits` raw bits from the end of the frame (`ec_dec_bits`,
    /// 4.1.4). At most 25 bits at a time.
    pub fn dec_bits(&mut self, bits: u32) -> u32 {
        if bits == 0 {
            return 0;
        }
        let mut window = self.end_window;
        let mut available = self.nend_bits;
        if available < bits {
            loop {
                window |= self.read_byte_from_end() << available;
                available += SYM_BITS;
                if available > CODE_BITS - SYM_BITS {
                    break;
                }
            }
        }
        let ret = window & ((1u32 << bits) - 1);
        window >>= bits;
        available -= bits;
        self.end_window = window;
        self.nend_bits = available;
        self.nbits_total += bits as i32;
        ret
    }

    /// Bits used so far, rounded up (`ec_tell`).
    pub fn tell(&self) -> i32 {
        self.nbits_total - ilog(self.rng) as i32
    }

    /// Bits used so far in 1/8 bits (`ec_tell_frac`, RFC 6716 4.1.6.2).
    pub fn tell_frac(&self) -> i32 {
        tell_frac(self.nbits_total, self.rng)
    }

    /// Shortens the frame to its first `len` bytes, so raw bits are read
    /// from the new end. Opus uses this to set aside a trailing redundant
    /// CELT frame (RFC 6716 4.5.1, `dec.storage -= redundancy_bytes`); it
    /// must happen before any raw bits are read.
    pub(crate) fn shrink(&mut self, len: usize) {
        if len < self.buf.len() {
            self.buf = &self.buf[..len];
        }
    }

    /// Pretends that all bits up to `bits` have been read (used when CELT
    /// signals a silent frame).
    pub(crate) fn skip_to(&mut self, bits: i32) {
        let t = self.tell();
        self.nbits_total += bits - t;
    }
}

/// Shared by decoder and encoder: `tell` with 3 fractional bits, computed
/// exactly as RFC 6716 4.1.6.2 describes (squaring the normalised range
/// three times to extract fractional bits of log2).
pub(crate) fn tell_frac(nbits_total: i32, rng: u32) -> i32 {
    let nbits = nbits_total << BITRES;
    let mut l = ilog(rng) as i32;
    let mut r = rng >> (l - 16);
    for _ in 0..BITRES {
        r = (r * r) >> 15;
        let b = (r >> 16) as i32;
        l = (l << 1) | b;
        r >>= b;
    }
    nbits - l
}

/// Laplace decoder for coarse energy (RFC 6716 4.3.2.1, `laplace.c`).
/// `fs` is the probability of a zero (in 1/32768) and `decay` the ratio
/// between successive magnitudes (in 1/16384).
pub(crate) fn laplace_decode(d: &mut RangeDecoder, fs0: u32, decay: u32) -> i32 {
    let mut val = 0i32;
    let fm = d.decode_bin(15);
    let mut fl = 0u32;
    let mut fs = fs0;
    if fm >= fs {
        val += 1;
        fl = fs;
        fs = laplace_freq1(fs, decay) + LAPLACE_MINP;
        // Walk down the geometrically decaying part of the PDF.
        while fs > LAPLACE_MINP && fm >= fl + 2 * fs {
            fs *= 2;
            fl += fs;
            fs = ((fs - 2 * LAPLACE_MINP) * decay) >> 15;
            fs += LAPLACE_MINP;
            val += 1;
        }
        // Everything beyond that has the minimum probability.
        if fs <= LAPLACE_MINP {
            let di = (fm - fl) >> 1;
            val += di as i32;
            fl += 2 * di * LAPLACE_MINP;
        }
        if fm < fl + fs {
            val = -val;
        } else {
            fl += fs;
        }
    }
    let fh = (fl + fs).min(32768);
    // A corrupt stream cannot produce an empty interval here: fm < fh
    // holds by construction, but stay defensive.
    let fl = fl.min(fh.saturating_sub(1));
    d.update(fl, fh, 32768);
    val
}

/// Smallest probability of any Laplace symbol.
pub(crate) const LAPLACE_MINP: u32 = 1;
/// Number of symbols on each side guaranteed the minimum probability.
pub(crate) const LAPLACE_NMIN: u32 = 16;

/// Probability of +1 (and of -1) given the probability of 0.
pub(crate) fn laplace_freq1(fs0: u32, decay: u32) -> u32 {
    let ft = 32768 - LAPLACE_MINP * (2 * LAPLACE_NMIN) - fs0;
    (ft * (16384 - decay)) >> 15
}

impl Coder for RangeDecoder<'_> {
    fn tell_frac(&self) -> i32 {
        RangeDecoder::tell_frac(self)
    }
    fn bit_logp(&mut self, _val: bool, logp: u32) -> bool {
        self.dec_bit_logp(logp)
    }

    fn uint(&mut self, _val: u32, ft: u32) -> u32 {
        self.dec_uint(ft)
    }
    fn bits(&mut self, _val: u32, n: u32) -> u32 {
        self.dec_bits(n)
    }
    fn freq_symbol(
        &mut self,
        _val: u32,
        ft: u32,
        range: &dyn Fn(u32) -> (u32, u32),
        find: &dyn Fn(u32) -> u32,
    ) -> u32 {
        let f = self.decode(ft);
        let s = find(f);
        let (fl, fh) = range(s);
        // Guard against a `find` that disagrees with `range` on corrupt
        // input: keep the interval valid so the decoder state stays sane.
        let fh = fh.clamp(1, ft);
        let fl = fl.min(fh - 1);
        self.update(fl, fh, ft);
        s
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::test_encoder::RangeEncoder;

    #[test]
    fn initial_state_matches_rfc() {
        // RFC 6716 4.1.1: after initialisation rng = 2^31 (normalised from
        // 2^7) and exactly one bit is considered used.
        let d = RangeDecoder::new(&[0u8; 4]);
        assert_eq!(d.rng, 1 << 31);
        assert_eq!(d.tell(), 1);
        assert_eq!(d.tell_frac(), 8);
        // First byte 0x80: val = 127 - (0x80 >> 1) = 63, rng = 128. Three
        // normalisation steps (2^7 -> 2^15 -> 2^23 -> 2^31) each shift in
        // 8 complemented input bits. The first step sees the lowest bit of
        // 0x80 and the top seven bits of the next byte, all zero, so it adds
        // 255: 63 * 256 + 255 = 16383. Then 4194303 and finally 2^30 - 1.
        let d = RangeDecoder::new(&[0x80, 0, 0, 0]);
        assert_eq!(d.val, (1 << 30) - 1);
        // All zeros: val = 127, then all ones below: 2^31 - 1.
        let d = RangeDecoder::new(&[0, 0, 0, 0]);
        assert_eq!(d.val, (1 << 31) - 1);
    }
    #[test]
    fn bit_logp_round_trip() {
        let mut e = RangeEncoder::new(16);
        for i in 0..40 {
            e.enc_bit_logp(i % 3 == 0, 2);
        }
        let bytes = e.finish();
        let mut d = RangeDecoder::new(&bytes);
        for i in 0..40 {
            assert_eq!(d.dec_bit_logp(2), i % 3 == 0, "bit {i}");
        }
    }

    #[test]
    fn mixed_symbols_round_trip() {
        let icdf = [200u8, 120, 60, 10, 0];
        let mut e = RangeEncoder::new(64);
        for i in 0..20u32 {
            e.encode(i % 5, i % 5 + 1, 5);
            e.enc_icdf((i % 5) as usize, &icdf, 8);
            e.enc_uint(i * 977 % 1000, 1000);
            e.enc_uint(i * 3 % 7, 7);
            e.enc_bits(i & 0x1f, 5);
        }
        let bytes = e.finish();
        let mut d = RangeDecoder::new(&bytes);
        for i in 0..20u32 {
            let f = d.decode(5);
            assert_eq!(f, i % 5);
            d.update(f, f + 1, 5);
            assert_eq!(d.dec_icdf(&icdf, 8), (i % 5) as usize);
            assert_eq!(d.dec_uint(1000), i * 977 % 1000);
            assert_eq!(d.dec_uint(7), i * 3 % 7);
            assert_eq!(d.dec_bits(5), i & 0x1f);
        }
        assert!(!d.had_error());
        assert!(d.tell() <= 64 * 8);
    }

    #[test]
    fn tell_tracks_encoder() {
        // The decoder's bit count must equal the encoder's at every step:
        // CELT relies on this to agree on which symbols are present.
        let mut e = RangeEncoder::new(32);
        let mut tells = Vec::new();
        for i in 0..30u32 {
            e.enc_bit_logp(i % 4 == 1, 1 + i % 4);
            tells.push((e.tell(), e.tell_frac()));
        }
        let bytes = e.finish();
        let mut d = RangeDecoder::new(&bytes);
        for (i, t) in tells.into_iter().enumerate() {
            let i = i as u32;
            d.dec_bit_logp(1 + i % 4);
            assert_eq!((d.tell(), d.tell_frac()), t, "step {i}");
        }
    }

    #[test]
    fn laplace_round_trip() {
        // The last two values are beyond the coder's range and get clamped
        // to the largest codable magnitude, which must still decode.
        let vals = [0, 1, -1, 3, -7, 20, -24, 2, 0, 0, -2, 15, 1000, -1000];
        let mut e = RangeEncoder::new(64);
        let mut coded = Vec::new();
        for &v in &vals {
            coded.push(e.enc_laplace(v, 72 << 7, 127 << 6));
        }
        let bytes = e.finish();
        let mut d = RangeDecoder::new(&bytes);
        for &v in &coded {
            assert_eq!(laplace_decode(&mut d, 72 << 7, 127 << 6), v);
        }
        assert_eq!(coded[..12], vals[..12]);
        assert!(coded[12] > 20 && coded[13] < -20);
    }

    #[test]
    fn reading_past_end_is_harmless() {
        let mut d = RangeDecoder::new(&[0xff]);
        for _ in 0..100 {
            d.dec_bit_logp(1);
            d.dec_uint(1 << 20);
            d.dec_bits(13);
        }
        assert!(d.tell() > 8);
    }
}
