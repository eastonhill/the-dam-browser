//! Arithmetic entropy decoding (T.81 annex D, F.2.4 and G.1.3): the QM
//! coder and the context models for sequential and progressive DCT scans.
//! Laid out like libjpeg's `jdarith.c`, so that damaged data behaves alike.

use super::{Corrupt, ZIGZAG};

/// Table D.2: Qe, then the next state after an MPS and after an LPS, and
/// whether an LPS swaps the meaning of the symbols. Entry 113 is not in the
/// table: it is a fixed 50% estimate, used for signs and refinement bits.
#[rustfmt::skip]
const STATES: [(u16, u8, u8, bool); 114] = {
    const fn s(qe: u16, mps: u8, lps: u8, switch: u8) -> (u16, u8, u8, bool) {
        (qe, mps, lps, switch != 0)
    }
    [
        s(0x5a1d, 1, 1, 1), s(0x2586, 2, 14, 0), s(0x1114, 3, 16, 0), s(0x080b, 4, 18, 0), s(0x03d8, 5, 20, 0),
        s(0x01da, 6, 23, 0), s(0x00e5, 7, 25, 0), s(0x006f, 8, 28, 0), s(0x0036, 9, 30, 0), s(0x001a, 10, 33, 0),
        s(0x000d, 11, 35, 0), s(0x0006, 12, 9, 0), s(0x0003, 13, 10, 0), s(0x0001, 13, 12, 0), s(0x5a7f, 15, 15, 1),
        s(0x3f25, 16, 36, 0), s(0x2cf2, 17, 38, 0), s(0x207c, 18, 39, 0), s(0x17b9, 19, 40, 0), s(0x1182, 20, 42, 0),
        s(0x0cef, 21, 43, 0), s(0x09a1, 22, 45, 0), s(0x072f, 23, 46, 0), s(0x055c, 24, 48, 0), s(0x0406, 25, 49, 0),
        s(0x0303, 26, 51, 0), s(0x0240, 27, 52, 0), s(0x01b1, 28, 54, 0), s(0x0144, 29, 56, 0), s(0x00f5, 30, 57, 0),
        s(0x00b7, 31, 59, 0), s(0x008a, 32, 60, 0), s(0x0068, 33, 62, 0), s(0x004e, 34, 63, 0), s(0x003b, 35, 32, 0),
        s(0x002c, 9, 33, 0), s(0x5ae1, 37, 37, 1), s(0x484c, 38, 64, 0), s(0x3a0d, 39, 65, 0), s(0x2ef1, 40, 67, 0),
        s(0x261f, 41, 68, 0), s(0x1f33, 42, 69, 0), s(0x19a8, 43, 70, 0), s(0x1518, 44, 72, 0), s(0x1177, 45, 73, 0),
        s(0x0e74, 46, 74, 0), s(0x0bfb, 47, 75, 0), s(0x09f8, 48, 77, 0), s(0x0861, 49, 78, 0), s(0x0706, 50, 79, 0),
        s(0x05cd, 51, 48, 0), s(0x04de, 52, 50, 0), s(0x040f, 53, 50, 0), s(0x0363, 54, 51, 0), s(0x02d4, 55, 52, 0),
        s(0x025c, 56, 53, 0), s(0x01f8, 57, 54, 0), s(0x01a4, 58, 55, 0), s(0x0160, 59, 56, 0), s(0x0125, 60, 57, 0),
        s(0x00f6, 61, 58, 0), s(0x00cb, 62, 59, 0), s(0x00ab, 63, 61, 0), s(0x008f, 32, 61, 0), s(0x5b12, 65, 65, 1),
        s(0x4d04, 66, 80, 0), s(0x412c, 67, 81, 0), s(0x37d8, 68, 82, 0), s(0x2fe8, 69, 83, 0), s(0x293c, 70, 84, 0),
        s(0x2379, 71, 86, 0), s(0x1edf, 72, 87, 0), s(0x1aa9, 73, 87, 0), s(0x174e, 74, 72, 0), s(0x1424, 75, 72, 0),
        s(0x119c, 76, 74, 0), s(0x0f6b, 77, 74, 0), s(0x0d51, 78, 75, 0), s(0x0bb6, 79, 77, 0), s(0x0a40, 48, 77, 0),
        s(0x5832, 81, 80, 1), s(0x4d1c, 82, 88, 0), s(0x438e, 83, 89, 0), s(0x3bdd, 84, 90, 0), s(0x34ee, 85, 91, 0),
        s(0x2eae, 86, 92, 0), s(0x299a, 87, 93, 0), s(0x2516, 71, 86, 0), s(0x5570, 89, 88, 1), s(0x4ca9, 90, 95, 0),
        s(0x44d9, 91, 96, 0), s(0x3e22, 92, 97, 0), s(0x3824, 93, 99, 0), s(0x32b4, 94, 99, 0), s(0x2e17, 86, 93, 0),
        s(0x56a8, 96, 95, 1), s(0x4f46, 97, 101, 0), s(0x47e5, 98, 102, 0), s(0x41cf, 99, 103, 0), s(0x3c3d, 100, 104, 0),
        s(0x375e, 93, 99, 0), s(0x5231, 102, 105, 0), s(0x4c0f, 103, 106, 0), s(0x4639, 104, 107, 0), s(0x415e, 99, 103, 0),
        s(0x5627, 106, 105, 1), s(0x50e7, 107, 108, 0), s(0x4b85, 103, 109, 0), s(0x5597, 109, 110, 0), s(0x504f, 107, 111, 0),
        s(0x5a10, 111, 110, 1), s(0x5522, 109, 112, 0), s(0x59eb, 111, 112, 1), s(0x5a1d, 113, 113, 0),
    ]
};

/// The state of the fixed 50% estimate.
const FIXED: u8 = 113;

/// Conditioning parameters from the DAC segment (B.2.4.3), per table.
#[derive(Clone, Copy)]
pub(super) struct Conditioning {
    /// DC: differences below 2^(L-1) count as "zero", above 2^(U-1) as "large".
    pub dc_l: [u8; 4],
    pub dc_u: [u8; 4],
    /// AC: the band limit Kx between the two sets of magnitude bins.
    pub ac_k: [u8; 4],
}

impl Default for Conditioning {
    fn default() -> Conditioning {
        Conditioning { dc_l: [0; 4], dc_u: [1; 4], ac_k: [5; 4] }
    }
}

/// The QM decoder (D.2) over entropy-coded data. Undoes byte stuffing; at a
/// marker (or the end of the data) it supplies zero bytes, which is how a
/// valid stream ends too: the encoder leaves out trailing zeros.
pub(super) struct Decoder<'a> {
    data: &'a [u8],
    pub pos: usize,
    c: u64,
    a: u64,
    ct: i32,
    at_marker: bool,
}

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8], pos: usize) -> Decoder<'a> {
        // Two bytes are read into C before the first decision (D.2.7).
        Decoder { data, pos, c: 0, a: 0, ct: -16, at_marker: false }
    }

    fn byte(&mut self) -> u64 {
        if self.at_marker {
            return 0;
        }
        match self.data.get(self.pos) {
            None => {
                self.at_marker = true;
                0
            }
            Some(0xff) => {
                let mut p = self.pos + 1;
                while self.data.get(p) == Some(&0xff) {
                    p += 1;
                }
                if self.data.get(p) == Some(&0) {
                    self.pos = p + 1;
                    0xff
                } else {
                    // Leave the position on the marker for whoever looks next.
                    self.pos = p - 1;
                    self.at_marker = true;
                    0
                }
            }
            Some(&b) => {
                self.pos += 1;
                u64::from(b)
            }
        }
    }

    /// Decode one binary decision with the adaptive estimate in `st` (bit 7
    /// the more probable symbol, the rest an index into [`STATES`]).
    pub fn decode(&mut self, st: &mut u8) -> bool {
        // Renormalisation and byte input (D.2.6).
        while self.a < 0x8000 {
            self.ct -= 1;
            if self.ct < 0 {
                self.c = (self.c << 8 | self.byte()) & 0xffff_ffff_ffff;
                self.ct += 8;
                if self.ct < 0 {
                    self.ct += 1;
                    if self.ct == 0 {
                        // The two initial bytes are in.
                        self.a = 0x8000;
                    }
                }
            }
            self.a <<= 1;
        }
        let sv = *st;
        let (qe, next_mps, next_lps, switch) = STATES[usize::from(sv & 0x7f).min(113)];
        let qe = u64::from(qe);
        let mps = sv & 0x80;
        let after_lps = (mps ^ if switch { 0x80 } else { 0 }) | next_lps;
        let after_mps = mps | next_mps;
        // D.2.4 and D.2.5, with the conditional exchanges.
        self.a -= qe;
        let split = self.a << self.ct;
        let lps = if self.c >= split {
            self.c -= split;
            let exchange = self.a < qe;
            self.a = qe;
            if exchange {
                *st = after_mps;
                false
            } else {
                *st = after_lps;
                true
            }
        } else if self.a < 0x8000 {
            if self.a < qe {
                *st = after_lps;
                true
            } else {
                *st = after_mps;
                false
            }
        } else {
            false
        };
        (mps != 0) != lps
    }

    /// At a restart interval boundary: step over the RSTn marker numbered
    /// `expected` and start afresh (see [`super::find_restart`]).
    pub fn restart(&mut self, expected: u8) -> super::Restart {
        let (outcome, pos) = super::find_restart(self.data, self.pos, expected);
        *self = Decoder::new(self.data, pos);
        self.at_marker = outcome != super::Restart::Resync;
        outcome
    }
}

/// The adaptive statistics of a scan (F.1.4.4 and G.1.3.2), reset at its
/// start and at every restart marker.
pub(super) struct Model {
    dc: [[u8; 64]; 4],
    ac: [[u8; 256]; 4],
    fixed: u8,
    /// Per scan component: which of the DC contexts (0, 4, 8, 12, 16) is in
    /// force, and the DC prediction.
    dc_context: [usize; 4],
    last_dc: [i32; 4],
}

impl Model {
    pub fn new() -> Model {
        Model { dc: [[0; 64]; 4], ac: [[0; 256]; 4], fixed: FIXED, dc_context: [0; 4], last_dc: [0; 4] }
    }

    /// F.2.4.1: the next DC value of scan component `slot`, using table `tbl`.
    pub fn dc(&mut self, d: &mut Decoder, slot: usize, tbl: usize, cond: &Conditioning) -> Result<i32, Corrupt> {
        let stats = &mut self.dc[tbl];
        let s0 = self.dc_context[slot];
        if !d.decode(&mut stats[s0]) {
            self.dc_context[slot] = 0;
            return Ok(self.last_dc[slot]);
        }
        let sign = d.decode(&mut stats[s0 + 1]);
        let mut st = s0 + 2 + usize::from(sign);
        // Magnitude category (figure F.23), then the bits below the top one.
        let mut m = i32::from(d.decode(&mut stats[st]));
        if m != 0 {
            st = 20;
            while d.decode(&mut stats[st]) {
                m <<= 1;
                if m == 0x8000 {
                    return Err(Corrupt);
                }
                st += 1;
            }
        }
        let (l, u) = (cond.dc_l[tbl], cond.dc_u[tbl]);
        self.dc_context[slot] = if m < (1 << l) >> 1 {
            0
        } else if m > (1 << u) >> 1 {
            12 + 4 * usize::from(sign)
        } else {
            4 + 4 * usize::from(sign)
        };
        let v = magnitude_bits(d, stats, st + 14, m) + 1;
        self.last_dc[slot] = self.last_dc[slot].wrapping_add(if sign { -v } else { v });
        Ok(self.last_dc[slot])
    }

    /// Differential frames code DC values directly, without prediction
    /// (T.81 J.2.3.1): the next one starts from zero.
    pub fn forget_dc(&mut self, slot: usize) {
        self.last_dc[slot] = 0;
    }

    /// F.2.4.2 / G.1.3.2: coefficients `ss..=se` of a block, first coding,
    /// scaled up by `al`, into `coefs` (natural order).
    pub fn ac_first(
        &mut self,
        d: &mut Decoder,
        tbl: usize,
        kx: u8,
        (ss, se, al): (usize, usize, u32),
        coefs: &mut [i16],
    ) -> Result<(), Corrupt> {
        let stats = &mut self.ac[tbl];
        let mut k = ss;
        while k <= se {
            let mut st = 3 * (k - 1);
            if d.decode(&mut stats[st]) {
                break; // end of block
            }
            while !d.decode(&mut stats[st + 1]) {
                st += 3;
                k += 1;
                if k > se {
                    return Err(Corrupt);
                }
            }
            let sign = d.decode(&mut self.fixed);
            st += 2;
            let mut m = i32::from(d.decode(&mut stats[st]));
            if m != 0 && d.decode(&mut stats[st]) {
                m <<= 1;
                st = if k <= usize::from(kx) { 189 } else { 217 };
                while d.decode(&mut stats[st]) {
                    m <<= 1;
                    if m == 0x8000 {
                        return Err(Corrupt);
                    }
                    st += 1;
                }
            }
            let v = magnitude_bits(d, stats, st + 14, m) + 1;
            coefs[usize::from(ZIGZAG[k])] = (if sign { -v } else { v }).wrapping_shl(al) as i16;
            k += 1;
        }
        Ok(())
    }

    /// G.1.3.1: a DC refinement bit.
    pub fn dc_refine(&mut self, d: &mut Decoder, al: u32, coefs: &mut [i16]) {
        if d.decode(&mut self.fixed) {
            coefs[0] |= 1 << al;
        }
    }

    /// G.1.3.3: one more bit of the coefficients `ss..=se`.
    pub fn ac_refine(
        &mut self,
        d: &mut Decoder,
        tbl: usize,
        (ss, se, al): (usize, usize, u32),
        coefs: &mut [i16],
    ) -> Result<(), Corrupt> {
        let stats = &mut self.ac[tbl];
        let (p1, m1) = (1i16 << al, -1i16 << al);
        // Where the block ended after the previous stage.
        let kex = (1..=se).rev().find(|&k| coefs[usize::from(ZIGZAG[k])] != 0).unwrap_or(0);
        let mut k = ss;
        while k <= se {
            let mut st = 3 * (k - 1);
            if k > kex && d.decode(&mut stats[st]) {
                break; // end of block
            }
            loop {
                let c = &mut coefs[usize::from(ZIGZAG[k])];
                if *c != 0 {
                    if d.decode(&mut stats[st + 2]) {
                        *c = c.wrapping_add(if *c < 0 { m1 } else { p1 });
                    }
                    break;
                }
                if d.decode(&mut stats[st + 1]) {
                    *c = if d.decode(&mut self.fixed) { m1 } else { p1 };
                    break;
                }
                st += 3;
                k += 1;
                if k > se {
                    return Err(Corrupt);
                }
            }
            k += 1;
        }
        Ok(())
    }
}

/// Figure F.24: the bits of a magnitude below its top bit `m`.
fn magnitude_bits(d: &mut Decoder, stats: &mut [u8], st: usize, mut m: i32) -> i32 {
    let mut v = m;
    loop {
        m >>= 1;
        if m == 0 {
            return v;
        }
        if d.decode(&mut stats[st]) {
            v |= m;
        }
    }
}
