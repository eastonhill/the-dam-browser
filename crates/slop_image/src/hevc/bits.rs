//! NAL unit payloads (H.265 7.3.1, 7.4.2): emulation prevention removal and
//! a bit reader with Exp-Golomb codes (9.2).

/// The RBSP of a NAL unit payload: every `00 00 03` loses its `03`.
pub(super) fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Reads bits MSB first. Reading past the end gives zeros and sets
/// `overrun`, so parsers never panic on truncated data.
pub(super) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    pub overrun: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, overrun: false }
    }

    /// Position in bits from the start.
    pub fn bit_pos(&self) -> usize {
        self.pos
    }

    pub fn bit(&mut self) -> u32 {
        let byte = self.pos >> 3;
        let v = if byte < self.data.len() {
            (self.data[byte] >> (7 - (self.pos & 7))) & 1
        } else {
            self.overrun = true;
            0
        };
        self.pos += 1;
        u32::from(v)
    }

    pub fn flag(&mut self) -> bool {
        self.bit() != 0
    }

    /// `u(n)` for n <= 32.
    pub fn bits(&mut self, n: u32) -> u32 {
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit());
        }
        v as u32
    }

    pub fn skip(&mut self, n: usize) {
        self.pos += n;
        if self.pos > self.data.len() * 8 {
            self.overrun = true;
        }
    }

    /// `ue(v)`, saturating at u32::MAX for absurd codes.
    pub fn ue(&mut self) -> u32 {
        let mut zeros = 0;
        while self.bit() == 0 {
            zeros += 1;
            if zeros > 32 || self.overrun {
                self.overrun = true;
                return u32::MAX;
            }
        }
        if zeros == 0 {
            return 0;
        }
        let rest = u64::from(self.bits(zeros));
        ((1u64 << zeros) - 1 + rest).min(u64::from(u32::MAX)) as u32
    }

    /// `se(v)`.
    pub fn se(&mut self) -> i32 {
        let k = self.ue();
        if k == u32::MAX {
            return 0;
        }
        let k = i64::from(k);
        let v = if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) };
        v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }

    pub fn byte_align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }
}
