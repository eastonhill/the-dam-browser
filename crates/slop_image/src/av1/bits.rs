//! Reading the uncompressed parts of the bitstream (spec 4.10 and 8.1) and
//! the symbol decoder used for everything inside tiles (spec 8.2).

/// MSB-first bit reader over a byte slice. Reads past the end return zeros
/// and set `overrun`, so that a damaged header gives an error instead of a
/// panic.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    pub overrun: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, overrun: false }
    }

    /// Position in bits.
    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn bit(&mut self) -> u32 {
        let byte = self.pos >> 3;
        let v = match self.data.get(byte) {
            Some(&b) => u32::from((b >> (7 - (self.pos & 7))) & 1),
            None => {
                self.overrun = true;
                0
            }
        };
        self.pos += 1;
        v
    }

    /// f(n), n <= 32.
    pub fn f(&mut self, n: u32) -> u32 {
        let mut v = 0u64;
        for _ in 0..n {
            v = v << 1 | u64::from(self.bit());
        }
        v as u32
    }

    pub fn flag(&mut self) -> bool {
        self.bit() != 0
    }

    /// su(n): signed n-bit value.
    pub fn su(&mut self, n: u32) -> i32 {
        let value = self.f(n) as i64;
        let sign_mask = 1i64 << (n - 1);
        (if value & sign_mask != 0 { value - 2 * sign_mask } else { value }) as i32
    }

    /// ns(n): a value in 0..n.
    pub fn ns(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = 32 - n.leading_zeros(); // FloorLog2(n) + 1
        let m = (1u32 << w) - n;
        let v = self.f(w - 1);
        if v < m {
            return v;
        }
        let extra = self.bit();
        (v << 1) - m + extra
    }

    pub fn uvlc(&mut self) -> u32 {
        let mut leading = 0;
        loop {
            if self.overrun {
                return 0;
            }
            if self.bit() != 0 {
                break;
            }
            leading += 1;
        }
        if leading >= 32 {
            return u32::MAX;
        }
        let value = self.f(leading);
        value.wrapping_add((1u32 << leading).wrapping_sub(1))
    }

    pub fn byte_align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }
}

/// leb128() from a byte slice: (value, bytes used).
pub(crate) fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for i in 0..8 {
        let b = *data.get(i)?;
        value |= u64::from(b & 0x7f) << (i * 7);
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// The arithmetic decoder of spec 8.2, implemented as written there: a 15-bit
/// window `value` and `range`, refilled bit by bit (here a few bits at a time)
/// from the tile data, with zeros once the data has run out.
pub(crate) struct SymbolDecoder<'a> {
    data: &'a [u8],
    /// Next byte to load into `cache`.
    pos: usize,
    /// Bits not yet consumed, MSB first, `cache_bits` of them valid at the top.
    cache: u64,
    cache_bits: u32,
    value: u32,
    range: u32,
    /// SymbolMaxBits.
    max_bits: i64,
    pub disable_update: bool,
}

impl<'a> SymbolDecoder<'a> {
    /// init_symbol( sz ) over all of `data`.
    pub fn new(data: &'a [u8], disable_update: bool) -> Self {
        let mut sd = SymbolDecoder {
            data,
            pos: 0,
            cache: 0,
            cache_bits: 0,
            value: 0,
            range: 1 << 15,
            max_bits: 8 * data.len() as i64 - 15,
            disable_update,
        };
        let num_bits = (data.len() * 8).min(15) as u32;
        let buf = sd.read_bits(num_bits);
        let padded = buf << (15 - num_bits);
        sd.value = ((1 << 15) - 1) ^ padded;
        sd
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if self.cache_bits < n {
            while self.cache_bits <= 56 {
                let b = self.data.get(self.pos).copied().unwrap_or(0);
                self.pos += 1;
                self.cache |= u64::from(b) << (56 - self.cache_bits);
                self.cache_bits += 8;
            }
        }
        let v = (self.cache >> (64 - n)) as u32;
        self.cache <<= n;
        self.cache_bits -= n;
        v
    }

    /// True once the decoder has consumed far more padding than any
    /// encoder can produce: the tile data is damaged or truncated.
    pub fn exhausted(&self) -> bool {
        self.max_bits < -(1 << 14)
    }

    #[inline]
    fn renormalize(&mut self) {
        let bits = 15 - (31 - self.range.leading_zeros());
        if bits == 0 {
            return;
        }
        self.range <<= bits;
        let num_bits = (bits as i64).min(self.max_bits.max(0)) as u32;
        let new_data = self.read_bits(num_bits);
        let padded = new_data << (bits - num_bits);
        self.value = padded ^ (((self.value + 1) << bits) - 1);
        self.max_bits -= i64::from(bits);
    }

    /// read_symbol( cdf ): `cdf` has N + 1 entries, the last being the
    /// adaptation counter.
    #[inline]
    pub fn symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        let mut cur = self.range;
        let mut prev;
        let mut symbol = 0usize;
        let r8 = self.range >> 8;
        #[cfg(test)]
        let before: Vec<u16> = cdf[..n].to_vec();
        loop {
            prev = cur;
            let f = (1u32 << 15) - u32::from(cdf[symbol]);
            cur = ((r8 * (f >> 6)) >> 1) + 4 * (n - symbol - 1) as u32;
            if self.value >= cur {
                break;
            }
            symbol += 1;
        }
        self.range = prev - cur;
        self.value -= cur;
        self.renormalize();
        #[cfg(test)]
        super::trace::push(|| {
            let c: Vec<String> = before.iter().map(|v| v.to_string()).collect();
            format!("S {symbol} {}", c.join(" "))
        });
        if !self.disable_update {
            let count = cdf[n];
            let rate = 3 + u32::from(count > 15) + u32::from(count > 31) + (31 - (n as u32).leading_zeros()).min(2);
            for (i, c) in cdf[..n - 1].iter_mut().enumerate() {
                if i >= symbol {
                    *c += ((32768 - u32::from(*c)) >> rate) as u16;
                } else {
                    *c -= (u32::from(*c) >> rate) as u16;
                }
            }
            cdf[n] += u16::from(count < 32);
        }
        symbol
    }

    /// read_bool(): a symbol with a fixed, non-adapting even CDF.
    #[inline]
    pub fn bool(&mut self) -> bool {
        let mut cdf = [1u16 << 14, 1 << 15, 0];
        let save = self.disable_update;
        self.disable_update = true;
        let b = self.symbol(&mut cdf) == 1;
        self.disable_update = save;
        b
    }

    /// L(n) / read_literal( n ).
    pub fn literal(&mut self, n: u32) -> u32 {
        let mut x = 0;
        for _ in 0..n {
            x = 2 * x + u32::from(self.bool());
        }
        x
    }

    /// NS(n).
    pub fn ns(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = 32 - n.leading_zeros();
        let m = (1u32 << w) - n;
        let v = self.literal(w - 1);
        if v < m {
            return v;
        }
        let extra = self.literal(1);
        (v << 1) - m + extra
    }
}
