//! Lossless JPEG (T.81 annex H, SOF3): each sample is predicted from its
//! neighbours and the Huffman-coded difference added, at 2 to 16 bits per
//! sample. Only full-resolution components (sampling factors 1x1), which is
//! what lossless files use.

use super::{BitReader, Corrupt, Decoder, Huffman, Restart, next_marker};

impl Decoder {
    /// The entropy-coded data of a lossless scan, starting at `pos`, with
    /// predictor `predictor` (1..=7) and point transform `pt`. Returns where
    /// the data ends.
    pub(super) fn lossless_scan(
        &mut self,
        parts: &[(usize, usize, usize)],
        predictor: usize,
        pt: u32,
        data: &[u8],
        pos: usize,
    ) -> usize {
        let (w, h) = (self.width, self.height);
        // H.1.2.1: the first sample of the scan, and of each restart
        // interval, is predicted as the middle value.
        let middle = 1i32 << (self.precision - pt - 1);
        let mut rd = BitReader { data, pos, bits: 0, count: 0, at_marker: false, padding: 0 };
        let mut first = true;
        let mut first_row = 0;
        let (mut next_rst, mut lost) = (0u8, false);
        'scan: for i in 0..w * h {
            if self.restart_interval > 0 && i > 0 && i.is_multiple_of(self.restart_interval) {
                let outcome = rd.restart(next_rst);
                next_rst = (next_rst + 1) & 7;
                if outcome == Restart::End {
                    break;
                }
                lost = outcome == Restart::Lost;
                first = true;
                first_row = i / w;
            }
            if lost {
                continue;
            }
            if rd.exhausted() {
                if self.restart_interval > 0 && rd.at_restart_marker() {
                    lost = true;
                    continue;
                }
                break;
            }
            let (x, y) = (i % w, i / w);
            for &(index, td, _) in parts {
                let (Some(table), c) = (self.dc_tables[td].as_ref(), &mut self.components[index]) else {
                    break 'scan;
                };
                let s = &mut c.samples;
                let sample = |j: usize| i32::from(s[j]);
                // The first row of an interval predicts from the left, the
                // first column from above (H.1.2.1).
                let prediction = if predictor == 0 {
                    // Differential frames (J.2.3.2).
                    0
                } else if first {
                    middle
                } else if y == first_row {
                    sample(i - 1)
                } else if x == 0 {
                    sample(i - w)
                } else {
                    let (ra, rb, rc) = (sample(i - 1), sample(i - w), sample(i - w - 1));
                    match predictor {
                        1 => ra,
                        2 => rb,
                        3 => rc,
                        4 => ra + rb - rc,
                        5 => ra + ((rb - rc) >> 1),
                        6 => rb + ((ra - rc) >> 1),
                        _ => (ra + rb) >> 1,
                    }
                };
                let Ok(diff) = difference(&mut rd, table) else { break 'scan };
                s[i] = prediction.wrapping_add(diff) as u16;
            }
            first = false;
        }
        next_marker(data, rd.pos, true)
    }
}

/// H.1.2.2: a difference coded like a DC difference, where category 16
/// stands for 32768 with no extra bits.
fn difference(rd: &mut BitReader, table: &Huffman) -> Result<i32, Corrupt> {
    match rd.decode(table)? {
        16 => Ok(32768),
        t if t < 16 => Ok(rd.receive_extend(u32::from(t))),
        _ => Err(Corrupt),
    }
}

/// A sample of `precision` bits, scaled to 8.
pub(super) fn to_8_bits(v: u16, precision: u32) -> u8 {
    if precision >= 8 {
        (v >> (precision - 8)) as u8
    } else {
        (u32::from(v) * 255 / ((1 << precision) - 1)) as u8
    }
}
