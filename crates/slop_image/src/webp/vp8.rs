//! VP8 key frames, the lossy format (RFC 6386). Section numbers below are
//! the RFC's. Where the RFC leaves room (edge pixels, rounding), this follows
//! libwebp so that results match it bit for bit.
//!
//! The building blocks (boolean decoder, tables, residual tokens, inverse
//! transforms, intra prediction, loop filters, YUV to RGBA) are public, as
//! `slop_image::vp8`, so that the VP8 video decoder in `slop_media` shares
//! them instead of keeping a second copy.

use crate::ImageError;

/// Boolean entropy decoder (section 7). `range` is kept minus one and `bits`
/// counts the unread bits in `value` beyond the 8 being decoded; past the end
/// of the data it reads zeros.
pub struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    value: u64,
    range: u32,
    bits: i32,
}

impl<'a> BoolDecoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BoolDecoder { data, pos: 0, value: 0, range: 254, bits: -8 }
    }

    /// True once well past the end of the data (two bytes of made-up zeros
    /// consumed, beyond what an encoder's final flush can account for).
    pub fn exhausted(&self) -> bool {
        self.pos > self.data.len() + 10
    }

    #[cold]
    fn load(&mut self) {
        if let Some(bytes) = self.data.get(self.pos..self.pos + 7) {
            let mut v = 0u64;
            for &b in bytes {
                v = v << 8 | u64::from(b);
            }
            self.value = self.value << 56 | v;
            self.bits += 56;
            self.pos += 7;
        } else {
            self.value = self.value << 8 | u64::from(self.data.get(self.pos).copied().unwrap_or(0));
            self.bits += 8;
            self.pos += 1;
        }
    }

    #[inline]
    pub fn bit(&mut self, prob: u8) -> bool {
        if self.bits < 0 {
            self.load();
        }
        let pos = self.bits as u32;
        let split = (self.range * u32::from(prob)) >> 8;
        let value = (self.value >> pos) as u32;
        let bit = value > split;
        let mut range = if bit {
            self.value -= u64::from(split + 1) << pos;
            self.range - split
        } else {
            split + 1
        };
        let shift = range.leading_zeros() - 24;
        range <<= shift;
        self.bits -= shift as i32;
        self.range = range - 1;
        bit
    }

    pub fn flag(&mut self) -> bool {
        self.bit(128)
    }

    /// `L(n)`: an n-bit unsigned literal, most significant bit first.
    pub fn literal(&mut self, n: u32) -> i32 {
        (0..n).fold(0, |v, _| v << 1 | i32::from(self.flag()))
    }

    /// A magnitude followed by a sign bit.
    pub fn signed(&mut self, n: u32) -> i32 {
        let v = self.literal(n);
        if self.flag() { -v } else { v }
    }

    /// An optional signed value behind a flag; zero when absent.
    pub fn optional_signed(&mut self, n: u32) -> i32 {
        if self.flag() { self.signed(n) } else { 0 }
    }

    /// Walk a tree (section 8.1).
    pub fn tree(&mut self, tree: &[i8], probs: &[u8]) -> usize {
        let mut i = 0usize;
        loop {
            let next = tree[i + usize::from(self.bit(probs[i >> 1]))];
            if next <= 0 {
                return usize::from(next.unsigned_abs());
            }
            i = next as usize;
        }
    }
}

// Intra prediction modes. The 16x16 and chroma modes share the numbers of
// their 4x4 counterparts, which is how they serve as 4x4 mode contexts.
pub const B_DC_PRED: u8 = 0;
pub const B_TM_PRED: u8 = 1;
pub const B_VE_PRED: u8 = 2;
pub const B_HE_PRED: u8 = 3;
pub const B_LD_PRED: u8 = 4;
pub const B_RD_PRED: u8 = 5;
pub const B_VR_PRED: u8 = 6;
pub const B_VL_PRED: u8 = 7;
pub const B_HD_PRED: u8 = 8;
pub const B_HU_PRED: u8 = 9;
pub const DC_PRED: u8 = B_DC_PRED;
pub const TM_PRED: u8 = B_TM_PRED;
pub const V_PRED: u8 = B_VE_PRED;
pub const H_PRED: u8 = B_HE_PRED;

/// Section 11.2.
#[rustfmt::skip]
pub const BMODE_TREE: [i8; 18] = [
    -(B_DC_PRED as i8), 2,
    -(B_TM_PRED as i8), 4,
    -(B_VE_PRED as i8), 6,
    8, 12,
    -(B_HE_PRED as i8), 10,
    -(B_RD_PRED as i8), -(B_VR_PRED as i8),
    -(B_LD_PRED as i8), 14,
    -(B_VL_PRED as i8), 16,
    -(B_HD_PRED as i8), -(B_HU_PRED as i8),
];

/// Section 11.5, `kf_bmode_probs[above][left]`.
#[rustfmt::skip]
pub const KF_BMODE_PROBS: [[[u8; 9]; 10]; 10] = [
    [
        [231, 120, 48, 89, 115, 113, 120, 152, 112], [152, 179, 64, 126, 170, 118, 46, 70, 95],
        [175, 69, 143, 80, 85, 82, 72, 155, 103], [56, 58, 10, 171, 218, 189, 17, 13, 152],
        [144, 71, 10, 38, 171, 213, 144, 34, 26], [114, 26, 17, 163, 44, 195, 21, 10, 173],
        [121, 24, 80, 195, 26, 62, 44, 64, 85], [170, 46, 55, 19, 136, 160, 33, 206, 71],
        [63, 20, 8, 114, 114, 208, 12, 9, 226], [81, 40, 11, 96, 182, 84, 29, 16, 36],
    ],
    [
        [134, 183, 89, 137, 98, 101, 106, 165, 148], [72, 187, 100, 130, 157, 111, 32, 75, 80],
        [66, 102, 167, 99, 74, 62, 40, 234, 128], [41, 53, 9, 178, 241, 141, 26, 8, 107],
        [104, 79, 12, 27, 217, 255, 87, 17, 7], [74, 43, 26, 146, 73, 166, 49, 23, 157],
        [65, 38, 105, 160, 51, 52, 31, 115, 128], [87, 68, 71, 44, 114, 51, 15, 186, 23],
        [47, 41, 14, 110, 182, 183, 21, 17, 194], [66, 45, 25, 102, 197, 189, 23, 18, 22],
    ],
    [
        [88, 88, 147, 150, 42, 46, 45, 196, 205], [43, 97, 183, 117, 85, 38, 35, 179, 61],
        [39, 53, 200, 87, 26, 21, 43, 232, 171], [56, 34, 51, 104, 114, 102, 29, 93, 77],
        [107, 54, 32, 26, 51, 1, 81, 43, 31], [39, 28, 85, 171, 58, 165, 90, 98, 64],
        [34, 22, 116, 206, 23, 34, 43, 166, 73], [68, 25, 106, 22, 64, 171, 36, 225, 114],
        [34, 19, 21, 102, 132, 188, 16, 76, 124], [62, 18, 78, 95, 85, 57, 50, 48, 51],
    ],
    [
        [193, 101, 35, 159, 215, 111, 89, 46, 111], [60, 148, 31, 172, 219, 228, 21, 18, 111],
        [112, 113, 77, 85, 179, 255, 38, 120, 114], [40, 42, 1, 196, 245, 209, 10, 25, 109],
        [100, 80, 8, 43, 154, 1, 51, 26, 71], [88, 43, 29, 140, 166, 213, 37, 43, 154],
        [61, 63, 30, 155, 67, 45, 68, 1, 209], [142, 78, 78, 16, 255, 128, 34, 197, 171],
        [41, 40, 5, 102, 211, 183, 4, 1, 221], [51, 50, 17, 168, 209, 192, 23, 25, 82],
    ],
    [
        [125, 98, 42, 88, 104, 85, 117, 175, 82], [95, 84, 53, 89, 128, 100, 113, 101, 45],
        [75, 79, 123, 47, 51, 128, 81, 171, 1], [57, 17, 5, 71, 102, 57, 53, 41, 49],
        [115, 21, 2, 10, 102, 255, 166, 23, 6], [38, 33, 13, 121, 57, 73, 26, 1, 85],
        [41, 10, 67, 138, 77, 110, 90, 47, 114], [101, 29, 16, 10, 85, 128, 101, 196, 26],
        [57, 18, 10, 102, 102, 213, 34, 20, 43], [117, 20, 15, 36, 163, 128, 68, 1, 26],
    ],
    [
        [138, 31, 36, 171, 27, 166, 38, 44, 229], [67, 87, 58, 169, 82, 115, 26, 59, 179],
        [63, 59, 90, 180, 59, 166, 93, 73, 154], [40, 40, 21, 116, 143, 209, 34, 39, 175],
        [57, 46, 22, 24, 128, 1, 54, 17, 37], [47, 15, 16, 183, 34, 223, 49, 45, 183],
        [46, 17, 33, 183, 6, 98, 15, 32, 183], [65, 32, 73, 115, 28, 128, 23, 128, 205],
        [40, 3, 9, 115, 51, 192, 18, 6, 223], [87, 37, 9, 115, 59, 77, 64, 21, 47],
    ],
    [
        [104, 55, 44, 218, 9, 54, 53, 130, 226], [64, 90, 70, 205, 40, 41, 23, 26, 57],
        [54, 57, 112, 184, 5, 41, 38, 166, 213], [30, 34, 26, 133, 152, 116, 10, 32, 134],
        [75, 32, 12, 51, 192, 255, 160, 43, 51], [39, 19, 53, 221, 26, 114, 32, 73, 255],
        [31, 9, 65, 234, 2, 15, 1, 118, 73], [88, 31, 35, 67, 102, 85, 55, 186, 85],
        [56, 21, 23, 111, 59, 205, 45, 37, 192], [55, 38, 70, 124, 73, 102, 1, 34, 98],
    ],
    [
        [102, 61, 71, 37, 34, 53, 31, 243, 192], [69, 60, 71, 38, 73, 119, 28, 222, 37],
        [68, 45, 128, 34, 1, 47, 11, 245, 171], [62, 17, 19, 70, 146, 85, 55, 62, 70],
        [75, 15, 9, 9, 64, 255, 184, 119, 16], [37, 43, 37, 154, 100, 163, 85, 160, 1],
        [63, 9, 92, 136, 28, 64, 32, 201, 85], [86, 6, 28, 5, 64, 255, 25, 248, 1],
        [56, 8, 17, 132, 137, 255, 55, 116, 128], [58, 15, 20, 82, 135, 57, 26, 121, 40],
    ],
    [
        [164, 50, 31, 137, 154, 133, 25, 35, 218], [51, 103, 44, 131, 131, 123, 31, 6, 158],
        [86, 40, 64, 135, 148, 224, 45, 183, 128], [22, 26, 17, 131, 240, 154, 14, 1, 209],
        [83, 12, 13, 54, 192, 255, 68, 47, 28], [45, 16, 21, 91, 64, 222, 7, 1, 197],
        [56, 21, 39, 155, 60, 138, 23, 102, 213], [85, 26, 85, 85, 128, 128, 32, 146, 171],
        [18, 11, 7, 63, 144, 171, 4, 4, 246], [35, 27, 10, 146, 174, 171, 12, 26, 128],
    ],
    [
        [190, 80, 35, 99, 180, 80, 126, 54, 45], [85, 126, 47, 87, 176, 51, 41, 20, 32],
        [101, 75, 128, 139, 118, 146, 116, 128, 85], [56, 41, 15, 176, 236, 85, 37, 9, 62],
        [146, 36, 19, 30, 171, 255, 97, 27, 20], [71, 30, 17, 119, 118, 255, 17, 18, 138],
        [101, 38, 60, 138, 55, 70, 43, 26, 142], [138, 45, 61, 62, 219, 1, 81, 188, 64],
        [32, 41, 20, 117, 151, 142, 20, 21, 163], [112, 19, 12, 61, 195, 128, 48, 4, 24],
    ],
];

/// Section 13.4, `coeff_update_probs`.
#[rustfmt::skip]
pub const COEFF_UPDATE_PROBS: [[[[u8; 11]; 3]; 8]; 4] = [
    [
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[176, 246, 255, 255, 255, 255, 255, 255, 255, 255, 255], [223, 241, 252, 255, 255, 255, 255, 255, 255, 255, 255], [249, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 244, 252, 255, 255, 255, 255, 255, 255, 255, 255], [234, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 246, 254, 255, 255, 255, 255, 255, 255, 255, 255], [239, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 248, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 253, 255, 254, 255, 255, 255, 255, 255, 255], [250, 255, 254, 255, 254, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[217, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [225, 252, 241, 253, 255, 255, 254, 255, 255, 255, 255], [234, 250, 241, 250, 253, 255, 253, 254, 255, 255, 255]],
        [[255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [223, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [238, 253, 254, 254, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 248, 254, 255, 255, 255, 255, 255, 255, 255, 255], [249, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 255, 255, 255, 255, 255, 255, 255, 255, 255], [247, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [252, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 253, 255, 255, 255, 255, 255, 255, 255, 255], [250, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[186, 251, 250, 255, 255, 255, 255, 255, 255, 255, 255], [234, 251, 244, 254, 255, 255, 255, 255, 255, 255, 255], [251, 251, 243, 253, 254, 255, 254, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [236, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 253, 253, 254, 254, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[248, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [250, 254, 252, 254, 255, 255, 255, 255, 255, 255, 255], [248, 254, 249, 253, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255], [246, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255], [252, 254, 251, 254, 254, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 252, 255, 255, 255, 255, 255, 255, 255, 255], [248, 254, 253, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 254, 254, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 251, 254, 255, 255, 255, 255, 255, 255, 255, 255], [245, 251, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 251, 253, 255, 255, 255, 255, 255, 255, 255, 255], [252, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 252, 255, 255, 255, 255, 255, 255, 255, 255, 255], [249, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 253, 255, 255, 255, 255, 255, 255, 255, 255], [250, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
];

/// Section 13.5, `default_coeff_probs`.
#[rustfmt::skip]
pub const DEFAULT_COEFF_PROBS: [[[[u8; 11]; 3]; 8]; 4] = [
    [
        [[128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[253, 136, 254, 255, 228, 219, 128, 128, 128, 128, 128], [189, 129, 242, 255, 227, 213, 255, 219, 128, 128, 128], [106, 126, 227, 252, 214, 209, 255, 255, 128, 128, 128]],
        [[1, 98, 248, 255, 236, 226, 255, 255, 128, 128, 128], [181, 133, 238, 254, 221, 234, 255, 154, 128, 128, 128], [78, 134, 202, 247, 198, 180, 255, 219, 128, 128, 128]],
        [[1, 185, 249, 255, 243, 255, 128, 128, 128, 128, 128], [184, 150, 247, 255, 236, 224, 128, 128, 128, 128, 128], [77, 110, 216, 255, 236, 230, 128, 128, 128, 128, 128]],
        [[1, 101, 251, 255, 241, 255, 128, 128, 128, 128, 128], [170, 139, 241, 252, 236, 209, 255, 255, 128, 128, 128], [37, 116, 196, 243, 228, 255, 255, 255, 128, 128, 128]],
        [[1, 204, 254, 255, 245, 255, 128, 128, 128, 128, 128], [207, 160, 250, 255, 238, 128, 128, 128, 128, 128, 128], [102, 103, 231, 255, 211, 171, 128, 128, 128, 128, 128]],
        [[1, 152, 252, 255, 240, 255, 128, 128, 128, 128, 128], [177, 135, 243, 255, 234, 225, 128, 128, 128, 128, 128], [80, 129, 211, 255, 194, 224, 128, 128, 128, 128, 128]],
        [[1, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [246, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [255, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
    [
        [[198, 35, 237, 223, 193, 187, 162, 160, 145, 155, 62], [131, 45, 198, 221, 172, 176, 220, 157, 252, 221, 1], [68, 47, 146, 208, 149, 167, 221, 162, 255, 223, 128]],
        [[1, 149, 241, 255, 221, 224, 255, 255, 128, 128, 128], [184, 141, 234, 253, 222, 220, 255, 199, 128, 128, 128], [81, 99, 181, 242, 176, 190, 249, 202, 255, 255, 128]],
        [[1, 129, 232, 253, 214, 197, 242, 196, 255, 255, 128], [99, 121, 210, 250, 201, 198, 255, 202, 128, 128, 128], [23, 91, 163, 242, 170, 187, 247, 210, 255, 255, 128]],
        [[1, 200, 246, 255, 234, 255, 128, 128, 128, 128, 128], [109, 178, 241, 255, 231, 245, 255, 255, 128, 128, 128], [44, 130, 201, 253, 205, 192, 255, 255, 128, 128, 128]],
        [[1, 132, 239, 251, 219, 209, 255, 165, 128, 128, 128], [94, 136, 225, 251, 218, 190, 255, 255, 128, 128, 128], [22, 100, 174, 245, 186, 161, 255, 199, 128, 128, 128]],
        [[1, 182, 249, 255, 232, 235, 128, 128, 128, 128, 128], [124, 143, 241, 255, 227, 234, 128, 128, 128, 128, 128], [35, 77, 181, 251, 193, 211, 255, 205, 128, 128, 128]],
        [[1, 157, 247, 255, 236, 231, 255, 255, 128, 128, 128], [121, 141, 235, 255, 225, 227, 255, 255, 128, 128, 128], [45, 99, 188, 251, 195, 217, 255, 224, 128, 128, 128]],
        [[1, 1, 251, 255, 213, 255, 128, 128, 128, 128, 128], [203, 1, 248, 255, 255, 128, 128, 128, 128, 128, 128], [137, 1, 177, 255, 224, 255, 128, 128, 128, 128, 128]],
    ],
    [
        [[253, 9, 248, 251, 207, 208, 255, 192, 128, 128, 128], [175, 13, 224, 243, 193, 185, 249, 198, 255, 255, 128], [73, 17, 171, 221, 161, 179, 236, 167, 255, 234, 128]],
        [[1, 95, 247, 253, 212, 183, 255, 255, 128, 128, 128], [239, 90, 244, 250, 211, 209, 255, 255, 128, 128, 128], [155, 77, 195, 248, 188, 195, 255, 255, 128, 128, 128]],
        [[1, 24, 239, 251, 218, 219, 255, 205, 128, 128, 128], [201, 51, 219, 255, 196, 186, 128, 128, 128, 128, 128], [69, 46, 190, 239, 201, 218, 255, 228, 128, 128, 128]],
        [[1, 191, 251, 255, 255, 128, 128, 128, 128, 128, 128], [223, 165, 249, 255, 213, 255, 128, 128, 128, 128, 128], [141, 124, 248, 255, 255, 128, 128, 128, 128, 128, 128]],
        [[1, 16, 248, 255, 255, 128, 128, 128, 128, 128, 128], [190, 36, 230, 255, 236, 255, 128, 128, 128, 128, 128], [149, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[1, 226, 255, 128, 128, 128, 128, 128, 128, 128, 128], [247, 192, 255, 128, 128, 128, 128, 128, 128, 128, 128], [240, 128, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[1, 134, 252, 255, 255, 128, 128, 128, 128, 128, 128], [213, 62, 250, 255, 255, 128, 128, 128, 128, 128, 128], [55, 93, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
    [
        [[202, 24, 213, 235, 186, 191, 220, 160, 240, 175, 255], [126, 38, 182, 232, 169, 184, 228, 174, 255, 187, 128], [61, 46, 138, 219, 151, 178, 240, 170, 255, 216, 128]],
        [[1, 112, 230, 250, 199, 191, 247, 159, 255, 255, 128], [166, 109, 228, 252, 211, 215, 255, 174, 128, 128, 128], [39, 77, 162, 232, 172, 180, 245, 178, 255, 255, 128]],
        [[1, 52, 220, 246, 198, 199, 249, 220, 255, 255, 128], [124, 74, 191, 243, 183, 193, 250, 221, 255, 255, 128], [24, 71, 130, 219, 154, 170, 243, 182, 255, 255, 128]],
        [[1, 182, 225, 249, 219, 240, 255, 224, 128, 128, 128], [149, 150, 226, 252, 216, 205, 255, 171, 128, 128, 128], [28, 108, 170, 242, 183, 194, 254, 223, 255, 255, 128]],
        [[1, 81, 230, 252, 204, 203, 255, 192, 128, 128, 128], [123, 102, 209, 247, 188, 196, 255, 233, 128, 128, 128], [20, 95, 153, 243, 164, 173, 255, 203, 128, 128, 128]],
        [[1, 222, 248, 255, 216, 213, 128, 128, 128, 128, 128], [168, 175, 246, 252, 235, 205, 255, 255, 128, 128, 128], [47, 116, 215, 255, 211, 212, 255, 255, 128, 128, 128]],
        [[1, 121, 236, 253, 212, 214, 255, 255, 128, 128, 128], [141, 84, 213, 252, 201, 202, 255, 219, 128, 128, 128], [42, 80, 160, 240, 162, 185, 255, 205, 128, 128, 128]],
        [[1, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [244, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [238, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
];

/// Section 14.1, `dc_qlookup`.
#[rustfmt::skip]
pub const DC_TABLE: [u8; 128] = [
    4, 5, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16, 17, 17, 18, 19, 20, 20, 21, 21, 22, 22, 23, 23, 24, 25, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 46, 47, 48, 49, 50, 51, 52,
    53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 76, 77, 78, 79,
    80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 91, 93, 95, 96, 98, 100, 101, 102, 104, 106, 108, 110, 112, 114, 116, 118,
    122, 124, 126, 128, 130, 132, 134, 136, 138, 140, 143, 145, 148, 151, 154, 157,
];

/// Section 14.1, `ac_qlookup`.
#[rustfmt::skip]
pub const AC_TABLE: [u16; 128] = [
    4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33,
    34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 60, 62, 64,
    66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 86, 88, 90, 92, 94, 96, 98, 100, 102, 104, 106, 108, 110, 112, 114, 116,
    119, 122, 125, 128, 131, 134, 137, 140, 143, 146, 149, 152, 155, 158, 161, 164, 167, 170, 173, 177, 181, 185, 189,
    193, 197, 201, 205, 209, 213, 217, 221, 225, 229, 234, 239, 245, 249, 254, 259, 264, 269, 274, 279, 284,
];

/// Coefficient position to band (section 13.3); the 17th entry serves the
/// context after a coefficient in the last position.
const BANDS: [usize; 17] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 0];
const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// Extra bits of the `dct_cat3`..`dct_cat6` tokens (section 13.2).
const CAT3: &[u8] = &[173, 148, 140];
const CAT4: &[u8] = &[176, 155, 140, 135];
const CAT5: &[u8] = &[180, 157, 141, 134, 130];
const CAT6: &[u8] = &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129];

pub type Probs = [[[u8; 11]; 3]; 8];

/// Dequantization factors, `[dc, ac]` (section 14.1).
#[derive(Clone, Copy, Default)]
pub struct Quant {
    pub y1: [i32; 2],
    pub y2: [i32; 2],
    pub uv: [i32; 2],
}

/// Loop filter parameters of one macroblock (section 15.2, following
/// libwebp's precomputation).
#[derive(Clone, Copy, Default)]
pub struct FilterInfo {
    /// Edge limit for inner edges; zero means no filtering.
    pub limit: i32,
    /// Interior limit (section 15.2, `interior_limit`).
    pub interior: i32,
    /// High edge variance threshold (section 15.3, `hev_threshold`).
    pub hev_threshold: i32,
    /// Whether the edges between the 4x4 blocks are filtered too.
    pub inner: bool,
}

/// The decoded planes, macroblock-aligned.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    /// Rows actually decoded: fewer than `height` when the data ran out.
    pub rows: usize,
    /// Planes, macroblock-aligned (`y_stride` is the width rounded up to 16).
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

/// Prediction work area stride, after libwebp: each macroblock is predicted
/// with its left column, top row and top-right pixels in place.
pub const BPS: usize = 32;
/// Offsets of the luma and chroma origins in their work areas.
pub const Y_ORIGIN: usize = BPS + 8;
pub const UV_ORIGIN: usize = BPS + 8;

/// Decode a `VP8 ` chunk.
pub fn decode(data: &[u8]) -> Result<Frame, ImageError> {
    // Section 9.1, the uncompressed data chunk.
    if data.len() < 10 {
        return Err(ImageError::Truncated);
    }
    let tag = u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16;
    if tag & 1 != 0 {
        return Err(ImageError::Invalid("VP8 interframe in a still image"));
    }
    if (tag >> 1) & 7 > 3 {
        return Err(ImageError::Unsupported("VP8 profile"));
    }
    if data[3..6] != [0x9d, 0x01, 0x2a] {
        return Err(ImageError::Invalid("VP8 start code"));
    }
    let first_size = (tag >> 5) as usize;
    let width = usize::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
    let height = usize::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
    crate::check_size(width as u32, height as u32)?;
    let rest = &data[10..];
    if first_size > rest.len() {
        return Err(ImageError::Truncated);
    }
    let (first, rest) = rest.split_at(first_size);
    let mut br = BoolDecoder::new(first);

    // Section 9.2 onwards, the frame header.
    let _colour_space = br.flag();
    let _clamping = br.flag();

    // Section 9.3, segmentation.
    let use_segment = br.flag();
    let mut update_map = false;
    let mut absolute_delta = true;
    let mut segment_quant = [0i32; 4];
    let mut segment_filter = [0i32; 4];
    let mut segment_probs = [255u8; 3];
    if use_segment {
        update_map = br.flag();
        if br.flag() {
            absolute_delta = br.flag();
            for q in &mut segment_quant {
                *q = br.optional_signed(7);
            }
            for f in &mut segment_filter {
                *f = br.optional_signed(6);
            }
        }
        if update_map {
            for p in &mut segment_probs {
                *p = if br.flag() { br.literal(8) as u8 } else { 255 };
            }
        }
    }

    // Section 9.6, loop filter.
    let simple_filter = br.flag();
    let filter_level = br.literal(6);
    let sharpness = br.literal(3);
    let mut ref_lf_delta = [0i32; 4];
    let mut mode_lf_delta = [0i32; 4];
    let use_lf_delta = br.flag();
    if use_lf_delta && br.flag() {
        for d in &mut ref_lf_delta {
            if br.flag() {
                *d = br.signed(6);
            }
        }
        for d in &mut mode_lf_delta {
            if br.flag() {
                *d = br.signed(6);
            }
        }
    }
    let filter_type = if filter_level == 0 {
        0
    } else if simple_filter {
        1
    } else {
        2
    };

    // Section 9.5, token partitions: sizes of all but the last up front.
    let num_parts = 1usize << br.literal(2);
    let sizes_len = 3 * (num_parts - 1);
    if rest.len() < sizes_len {
        return Err(ImageError::Truncated);
    }
    let (sizes, mut part_data) = rest.split_at(sizes_len);
    let mut parts = Vec::with_capacity(num_parts);
    for i in 0..num_parts {
        let size = if i + 1 < num_parts {
            let s = &sizes[3 * i..3 * i + 3];
            (usize::from(s[0]) | usize::from(s[1]) << 8 | usize::from(s[2]) << 16).min(part_data.len())
        } else {
            part_data.len()
        };
        let (part, after) = part_data.split_at(size);
        parts.push(BoolDecoder::new(part));
        part_data = after;
    }

    // Section 9.6, dequantization indices.
    let base_q = br.literal(7);
    let y1_dc = br.optional_signed(4);
    let y2_dc = br.optional_signed(4);
    let y2_ac = br.optional_signed(4);
    let uv_dc = br.optional_signed(4);
    let uv_ac = br.optional_signed(4);
    let mut quants = [Quant::default(); 4];
    for (s, quant) in quants.iter_mut().enumerate() {
        let q = if use_segment { segment_quant[s] + if absolute_delta { 0 } else { base_q } } else { base_q };
        let dc = |delta: i32, max: i32| i32::from(DC_TABLE[(q + delta).clamp(0, max) as usize]);
        let ac = |delta: i32| i32::from(AC_TABLE[(q + delta).clamp(0, 127) as usize]);
        quant.y1 = [dc(y1_dc, 127), ac(0)];
        // Section 14.1: Y2 DC doubled, AC times 155/100 but at least 8.
        quant.y2 = [dc(y2_dc, 127) * 2, ((ac(y2_ac) * 101581) >> 16).max(8)];
        quant.uv = [dc(uv_dc, 117), ac(uv_ac)];
    }

    // Section 9.7-9.11: refresh_entropy_probs (meaningless for a still
    // image), then the coefficient probability updates.
    let _refresh = br.flag();
    let mut probs = DEFAULT_COEFF_PROBS;
    for (t, bands) in probs.iter_mut().enumerate() {
        for (b, contexts) in bands.iter_mut().enumerate() {
            for (c, nodes) in contexts.iter_mut().enumerate() {
                for (p, prob) in nodes.iter_mut().enumerate() {
                    if br.bit(COEFF_UPDATE_PROBS[t][b][c][p]) {
                        *prob = br.literal(8) as u8;
                    }
                }
            }
        }
    }
    let skip_prob = if br.flag() { Some(br.literal(8) as u8) } else { None };

    // Loop filter strengths per segment and per "has 4x4 modes".
    let mut filters = [[FilterInfo::default(); 2]; 4];
    if filter_type > 0 {
        for (s, per_mode) in filters.iter_mut().enumerate() {
            let mut base = filter_level;
            if use_segment {
                base = segment_filter[s] + if absolute_delta { 0 } else { filter_level };
            }
            for (i4x4, info) in per_mode.iter_mut().enumerate() {
                let mut level = base;
                if use_lf_delta {
                    // Key frames only have the intra reference frame.
                    level += ref_lf_delta[0];
                    if i4x4 == 1 {
                        level += mode_lf_delta[0];
                    }
                }
                let level = level.clamp(0, 63);
                if level > 0 {
                    let mut interior = level;
                    if sharpness > 0 {
                        interior >>= if sharpness > 4 { 2 } else { 1 };
                        interior = interior.min(9 - sharpness);
                    }
                    let interior = interior.max(1);
                    info.limit = 2 * level + interior;
                    info.interior = interior;
                    info.hev_threshold = if level >= 40 {
                        2
                    } else if level >= 15 {
                        1
                    } else {
                        0
                    };
                }
                info.inner = i4x4 == 1;
            }
        }
    }

    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let y_stride = mb_w * 16;
    let uv_stride = mb_w * 8;
    let mut frame = Frame {
        width,
        height,
        rows: height,
        y: vec![0; y_stride * mb_h * 16],
        u: vec![0; uv_stride * mb_h * 8],
        v: vec![0; uv_stride * mb_h * 8],
        y_stride,
        uv_stride,
    };
    let mut filter_infos = vec![FilterInfo::default(); if filter_type > 0 { mb_w * mb_h } else { 0 }];

    // Contexts carried between macroblocks: 4x4 modes above and to the left,
    // and which blocks above and to the left had non-zero coefficients (bits
    // 0-3 luma columns or rows, 4-5 U, 6-7 V, 8 Y2).
    let mut modes_above = vec![B_DC_PRED; mb_w * 4];
    let mut nz_above = vec![0u32; mb_w];
    // Bottom rows of the previous macroblock row, before loop filtering:
    // intra prediction works on unfiltered pixels.
    let mut top_y = vec![0u8; y_stride];
    let mut top_u = vec![0u8; uv_stride];
    let mut top_v = vec![0u8; uv_stride];
    let mut ybuf = [0u8; BPS * 17];
    let mut ubuf = [0u8; BPS * 9];
    let mut vbuf = [0u8; BPS * 9];
    let mut coeffs = [0i16; 384];

    // Macroblock rows that were decoded; a truncated file stops early rather
    // than spend time decoding (possibly millions of) macroblocks from zeros.
    let mut mb_rows = mb_h;
    for mb_y in 0..mb_h {
        let tokens = &mut parts[mb_y & (num_parts - 1)];
        if br.exhausted() || tokens.exhausted() {
            if mb_y == 0 {
                return Err(ImageError::Truncated);
            }
            mb_rows = mb_y;
            frame.rows = (mb_y * 16).min(height);
            break;
        }
        let mut modes_left = [B_DC_PRED; 4];
        let mut nz_left = 0u32;

        // Left edge 129, top edge 127 (section 12.2, and libwebp for the corner).
        for j in 0..16 {
            ybuf[Y_ORIGIN + j * BPS - 1] = 129;
        }
        for j in 0..8 {
            ubuf[UV_ORIGIN + j * BPS - 1] = 129;
            vbuf[UV_ORIGIN + j * BPS - 1] = 129;
        }
        if mb_y > 0 {
            ybuf[Y_ORIGIN - BPS - 1] = 129;
            ubuf[UV_ORIGIN - BPS - 1] = 129;
            vbuf[UV_ORIGIN - BPS - 1] = 129;
        } else {
            ybuf[Y_ORIGIN - BPS - 1..Y_ORIGIN - BPS + 20].fill(127);
            ubuf[UV_ORIGIN - BPS - 1..UV_ORIGIN - BPS + 8].fill(127);
            vbuf[UV_ORIGIN - BPS - 1..UV_ORIGIN - BPS + 8].fill(127);
        }

        for mb_x in 0..mb_w {
            // Section 19.3, macroblock header (in the first partition).
            let segment = if update_map {
                if !br.bit(segment_probs[0]) {
                    usize::from(br.bit(segment_probs[1]))
                } else {
                    2 + usize::from(br.bit(segment_probs[2]))
                }
            } else {
                0
            };
            let skip = skip_prob.is_some_and(|p| br.bit(p));
            let is_i4x4 = !br.bit(145);
            let mut modes = [DC_PRED; 16];
            let above = &mut modes_above[mb_x * 4..mb_x * 4 + 4];
            if !is_i4x4 {
                let mode = if br.bit(156) {
                    if br.bit(128) { TM_PRED } else { H_PRED }
                } else if br.bit(163) {
                    V_PRED
                } else {
                    DC_PRED
                };
                modes[0] = mode;
                above.fill(mode);
                modes_left.fill(mode);
            } else {
                for y in 0..4 {
                    let mut left = modes_left[y];
                    for x in 0..4 {
                        let probs = &KF_BMODE_PROBS[usize::from(above[x])][usize::from(left)];
                        let mode = br.tree(&BMODE_TREE, probs) as u8;
                        modes[y * 4 + x] = mode;
                        above[x] = mode;
                        left = mode;
                    }
                    modes_left[y] = left;
                }
            }
            let uv_mode = if !br.bit(142) {
                DC_PRED
            } else if !br.bit(114) {
                V_PRED
            } else if br.bit(183) {
                TM_PRED
            } else {
                H_PRED
            };

            // Section 13, the residual coefficients (in a token partition).
            let quant = &quants[segment];
            coeffs.fill(0);
            // Bit per block: luma 0-15, U 16-19, V 20-23, plus whether more
            // than the DC coefficient may be set (bits 32+).
            let mut nonzero = 0u64;
            if !skip {
                nonzero =
                    read_residuals(tokens, &probs, quant, is_i4x4, &mut nz_above[mb_x], &mut nz_left, &mut coeffs);
            } else {
                // Y2 contexts are left alone by 4x4 macroblocks, which have none.
                let keep = if is_i4x4 { 1 << 8 } else { 0 };
                nz_above[mb_x] &= keep;
                nz_left &= keep;
            }
            if filter_type > 0 {
                let mut info = filters[segment][usize::from(is_i4x4)];
                info.inner |= nonzero & 0xff_ffff != 0;
                filter_infos[mb_y * mb_w + mb_x] = info;
            }

            // Section 12, prediction and reconstruction.
            if mb_x > 0 {
                for j in 0..17 {
                    let row = j * BPS + 8;
                    ybuf.copy_within(row + 12..row + 16, row - 4);
                }
                for j in 0..9 {
                    let row = j * BPS + 8;
                    ubuf.copy_within(row + 4..row + 8, row - 4);
                    vbuf.copy_within(row + 4..row + 8, row - 4);
                }
            }
            if mb_y > 0 {
                ybuf[Y_ORIGIN - BPS..Y_ORIGIN - BPS + 16].copy_from_slice(&top_y[mb_x * 16..mb_x * 16 + 16]);
                ubuf[UV_ORIGIN - BPS..UV_ORIGIN - BPS + 8].copy_from_slice(&top_u[mb_x * 8..mb_x * 8 + 8]);
                vbuf[UV_ORIGIN - BPS..UV_ORIGIN - BPS + 8].copy_from_slice(&top_v[mb_x * 8..mb_x * 8 + 8]);
            }
            if is_i4x4 {
                let top_right = Y_ORIGIN - BPS + 16;
                if mb_y > 0 {
                    if mb_x + 1 == mb_w {
                        ybuf[top_right..top_right + 4].fill(top_y[mb_x * 16 + 15]);
                    } else {
                        ybuf[top_right..top_right + 4].copy_from_slice(&top_y[mb_x * 16 + 16..mb_x * 16 + 20]);
                    }
                }
                // Blocks on the right column below the first use the same
                // top-right pixels.
                for row in [4, 8, 12] {
                    ybuf.copy_within(top_right..top_right + 4, top_right + row * BPS);
                }
                for (n, &mode) in modes.iter().enumerate() {
                    let at = Y_ORIGIN + (n & 3) * 4 + (n >> 2) * 4 * BPS;
                    predict_4x4(&mut ybuf, at, mode);
                    add_residual(&mut ybuf, at, &coeffs[n * 16..n * 16 + 16], nonzero, n);
                }
            } else {
                predict_large(&mut ybuf, Y_ORIGIN, 16, check_mode(modes[0], mb_x, mb_y));
                for n in 0..16 {
                    let at = Y_ORIGIN + (n & 3) * 4 + (n >> 2) * 4 * BPS;
                    add_residual(&mut ybuf, at, &coeffs[n * 16..n * 16 + 16], nonzero, n);
                }
            }
            let uv_mode = check_mode(uv_mode, mb_x, mb_y);
            predict_large(&mut ubuf, UV_ORIGIN, 8, uv_mode);
            predict_large(&mut vbuf, UV_ORIGIN, 8, uv_mode);
            for n in 0..4 {
                let at = UV_ORIGIN + (n & 1) * 4 + (n >> 1) * 4 * BPS;
                add_residual(&mut ubuf, at, &coeffs[(16 + n) * 16..(17 + n) * 16], nonzero, 16 + n);
                add_residual(&mut vbuf, at, &coeffs[(20 + n) * 16..(21 + n) * 16], nonzero, 20 + n);
            }

            top_y[mb_x * 16..mb_x * 16 + 16].copy_from_slice(&ybuf[Y_ORIGIN + 15 * BPS..Y_ORIGIN + 15 * BPS + 16]);
            top_u[mb_x * 8..mb_x * 8 + 8].copy_from_slice(&ubuf[UV_ORIGIN + 7 * BPS..UV_ORIGIN + 7 * BPS + 8]);
            top_v[mb_x * 8..mb_x * 8 + 8].copy_from_slice(&vbuf[UV_ORIGIN + 7 * BPS..UV_ORIGIN + 7 * BPS + 8]);
            for j in 0..16 {
                let dst = (mb_y * 16 + j) * y_stride + mb_x * 16;
                frame.y[dst..dst + 16].copy_from_slice(&ybuf[Y_ORIGIN + j * BPS..Y_ORIGIN + j * BPS + 16]);
            }
            for j in 0..8 {
                let dst = (mb_y * 8 + j) * uv_stride + mb_x * 8;
                frame.u[dst..dst + 8].copy_from_slice(&ubuf[UV_ORIGIN + j * BPS..UV_ORIGIN + j * BPS + 8]);
                frame.v[dst..dst + 8].copy_from_slice(&vbuf[UV_ORIGIN + j * BPS..UV_ORIGIN + j * BPS + 8]);
            }
        }
    }

    // Section 15, the loop filter, macroblock by macroblock in raster order.
    if filter_type > 0 {
        for mb_y in 0..mb_rows {
            for mb_x in 0..mb_w {
                let info = filter_infos[mb_y * mb_w + mb_x];
                if info.limit == 0 {
                    continue;
                }
                let y_at = mb_y * 16 * y_stride + mb_x * 16;
                if filter_type == 1 {
                    simple_filter_mb(&mut frame.y, y_at, y_stride, mb_x, mb_y, &info);
                } else {
                    let uv_at = mb_y * 8 * uv_stride + mb_x * 8;
                    let planes = [&mut frame.y[..], &mut frame.u[..], &mut frame.v[..]];
                    normal_filter_mb(planes, [y_stride, uv_stride], y_at, uv_at, mb_x, mb_y, &info);
                }
            }
        }
    }
    Ok(frame)
}

/// Read the coefficients of one macroblock (section 13) into `coeffs`,
/// dequantized and with the Y2 block already inverse transformed into the
/// luma DCs. `is_i4x4` means "no Y2 block" (B_PRED, and SPLITMV in inter
/// frames). `above` and `left` are the non-zero contexts (bits 0-3 luma
/// columns or rows, 4-5 U, 6-7 V, 8 Y2).
///
/// Returns a bit per block that needs an inverse transform (luma 0-15, U
/// 16-19, V 20-23), bit 24 when the Y2 block had any token, and bits 32+
/// for blocks that may have more than a DC coefficient (see [`add_residual`]).
pub fn read_residuals(
    br: &mut BoolDecoder,
    probs: &[Probs; 4],
    quant: &Quant,
    is_i4x4: bool,
    above: &mut u32,
    left: &mut u32,
    coeffs: &mut [i16; 384],
) -> u64 {
    let mut nonzero = 0u64;
    let (first, luma_probs) = if !is_i4x4 {
        // Section 13.3: the Y2 block, type 1.
        let mut dc = [0i16; 16];
        let ctx = ((*above >> 8) & 1) + ((*left >> 8) & 1);
        let n = read_coefficients(br, &probs[1], ctx as usize, quant.y2, 0, &mut dc);
        let flag = u32::from(n > 0);
        *above = (*above & !(1 << 8)) | flag << 8;
        *left = (*left & !(1 << 8)) | flag << 8;
        nonzero |= u64::from(flag) << 24;
        if n > 1 {
            inverse_wht(&dc, coeffs);
        } else {
            let dc0 = ((i32::from(dc[0]) + 3) >> 3) as i16;
            for i in 0..16 {
                coeffs[i * 16] = dc0;
            }
        }
        (1, &probs[0])
    } else {
        (0, &probs[3])
    };

    for y in 0..4 {
        for x in 0..4 {
            let block = y * 4 + x;
            let ctx = ((*above >> x) & 1) + ((*left >> y) & 1);
            let out = &mut coeffs[block * 16..block * 16 + 16];
            let n = read_coefficients(br, luma_probs, ctx as usize, quant.y1, first, out);
            let flag = u32::from(n > first);
            *above = (*above & !(1 << x)) | flag << x;
            *left = (*left & !(1 << y)) | flag << y;
            nonzero |= block_bits(n, out[0] != 0, block);
        }
    }
    for (plane, shift) in [(0, 4), (1, 6)] {
        for y in 0..2 {
            for x in 0..2 {
                let block = 16 + plane * 4 + y * 2 + x;
                let ctx = ((*above >> (shift + x)) & 1) + ((*left >> (shift + y)) & 1);
                let out = &mut coeffs[block * 16..block * 16 + 16];
                let n = read_coefficients(br, &probs[2], ctx as usize, quant.uv, 0, out);
                let flag = u32::from(n > 0);
                *above = (*above & !(1 << (shift + x))) | flag << (shift + x);
                *left = (*left & !(1 << (shift + y))) | flag << (shift + y);
                nonzero |= block_bits(n, out[0] != 0, block);
            }
        }
    }
    nonzero
}

/// Whether a block needs an inverse DCT (bit `block`) and whether it may have
/// more than a DC coefficient (bit `32 + block`).
fn block_bits(n: usize, dc_nonzero: bool, block: usize) -> u64 {
    let any = n > 1 || dc_nonzero;
    u64::from(any) << block | u64::from(n > 1) << (32 + block)
}

/// Read one block's tokens (section 13.2) from position `first`, storing
/// dequantized values in natural order. Returns the position after the last
/// token that was not end-of-block.
fn read_coefficients(
    br: &mut BoolDecoder,
    probs: &Probs,
    ctx: usize,
    dq: [i32; 2],
    first: usize,
    out: &mut [i16],
) -> usize {
    let mut n = first;
    let mut p = &probs[BANDS[n]][ctx];
    while n < 16 {
        if !br.bit(p[0]) {
            return n; // end of block
        }
        while !br.bit(p[1]) {
            // DCT_0
            n += 1;
            if n == 16 {
                return 16;
            }
            p = &probs[BANDS[n]][0];
        }
        let (v, next_ctx) = if !br.bit(p[2]) { (1, 1) } else { (large_value(br, p), 2) };
        let v = if br.flag() { -v } else { v };
        // libwebp keeps coefficients in 16 bits; absurd values wrap the same way.
        out[ZIGZAG[n]] = (v * dq[usize::from(n > 0)]) as i16;
        n += 1;
        p = &probs[BANDS[n]][next_ctx];
    }
    16
}

/// Tokens `dct_cat`... above one (section 13.2).
fn large_value(br: &mut BoolDecoder, p: &[u8; 11]) -> i32 {
    if !br.bit(p[3]) {
        if !br.bit(p[4]) { 2 } else { 3 + i32::from(br.bit(p[5])) }
    } else if !br.bit(p[6]) {
        if !br.bit(p[7]) { 5 + i32::from(br.bit(159)) } else { 7 + 2 * i32::from(br.bit(165)) + i32::from(br.bit(145)) }
    } else {
        let bit1 = usize::from(br.bit(p[8]));
        let bit0 = usize::from(br.bit(p[9 + bit1]));
        let cat = 2 * bit1 + bit0;
        let extra = [CAT3, CAT4, CAT5, CAT6][cat];
        let v = extra.iter().fold(0, |v, &prob| v * 2 + i32::from(br.bit(prob)));
        v + 3 + (8 << cat)
    }
}

/// Section 14.3, inverse Walsh-Hadamard transform of the Y2 block into the
/// DC coefficient of each luma block.
fn inverse_wht(input: &[i16; 16], coeffs: &mut [i16; 384]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let a0 = i32::from(input[i]) + i32::from(input[12 + i]);
        let a1 = i32::from(input[4 + i]) + i32::from(input[8 + i]);
        let a2 = i32::from(input[4 + i]) - i32::from(input[8 + i]);
        let a3 = i32::from(input[i]) - i32::from(input[12 + i]);
        tmp[i] = a0 + a1;
        tmp[8 + i] = a0 - a1;
        tmp[4 + i] = a3 + a2;
        tmp[12 + i] = a3 - a2;
    }
    for i in 0..4 {
        let dc = tmp[i * 4] + 3;
        let a0 = dc + tmp[3 + i * 4];
        let a1 = tmp[1 + i * 4] + tmp[2 + i * 4];
        let a2 = tmp[1 + i * 4] - tmp[2 + i * 4];
        let a3 = dc - tmp[3 + i * 4];
        let out = &mut coeffs[i * 64..];
        out[0] = ((a0 + a1) >> 3) as i16;
        out[16] = ((a3 + a2) >> 3) as i16;
        out[32] = ((a0 - a1) >> 3) as i16;
        out[48] = ((a3 - a2) >> 3) as i16;
    }
}

#[inline]
fn mul1(a: i32) -> i32 {
    (a.wrapping_mul(20091) >> 16).wrapping_add(a)
}

#[inline]
fn mul2(a: i32) -> i32 {
    a.wrapping_mul(35468) >> 16
}

/// Section 14.4, inverse DCT of block `block` of `nonzero` (as returned by
/// [`read_residuals`]) added to the prediction at `at` (stride [`BPS`]).
pub fn add_residual(buf: &mut [u8], at: usize, input: &[i16], nonzero: u64, block: usize) {
    if nonzero >> block & 1 == 0 {
        return;
    }
    if nonzero >> (32 + block) & 1 == 0 {
        let dc = (i32::from(input[0]) + 4) >> 3;
        for y in 0..4 {
            for p in &mut buf[at + y * BPS..at + y * BPS + 4] {
                *p = (i32::from(*p) + dc).clamp(0, 255) as u8;
            }
        }
        return;
    }
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        // Vertical pass over column i.
        let (i0, i4, i8, i12) =
            (i32::from(input[i]), i32::from(input[4 + i]), i32::from(input[8 + i]), i32::from(input[12 + i]));
        let a = i0 + i8;
        let b = i0 - i8;
        let c = mul2(i4).wrapping_sub(mul1(i12));
        let d = mul1(i4).wrapping_add(mul2(i12));
        tmp[i * 4] = a.wrapping_add(d);
        tmp[i * 4 + 1] = b.wrapping_add(c);
        tmp[i * 4 + 2] = b.wrapping_sub(c);
        tmp[i * 4 + 3] = a.wrapping_sub(d);
    }
    for i in 0..4 {
        // Horizontal pass, producing row i.
        let dc = tmp[i].wrapping_add(4);
        let a = dc.wrapping_add(tmp[8 + i]);
        let b = dc.wrapping_sub(tmp[8 + i]);
        let c = mul2(tmp[4 + i]).wrapping_sub(mul1(tmp[12 + i]));
        let d = mul1(tmp[4 + i]).wrapping_add(mul2(tmp[12 + i]));
        let row = &mut buf[at + i * BPS..at + i * BPS + 4];
        for (p, v) in row.iter_mut().zip([a.wrapping_add(d), b.wrapping_add(c), b.wrapping_sub(c), a.wrapping_sub(d)]) {
            *p = (i32::from(*p) + (v >> 3)).clamp(0, 255) as u8;
        }
    }
}

// DC prediction without the top and/or left edge, for the frame's first
// row and column (libwebp's `CheckMode`).
const DC_NO_TOP: u8 = 10;
const DC_NO_LEFT: u8 = 11;
const DC_NO_TOP_LEFT: u8 = 12;

pub fn check_mode(mode: u8, mb_x: usize, mb_y: usize) -> u8 {
    if mode != DC_PRED {
        mode
    } else if mb_x == 0 {
        if mb_y == 0 { DC_NO_TOP_LEFT } else { DC_NO_LEFT }
    } else if mb_y == 0 {
        DC_NO_TOP
    } else {
        DC_PRED
    }
}

/// Section 12.2: 16x16 luma or 8x8 chroma prediction at `at`.
pub fn predict_large(buf: &mut [u8], at: usize, size: usize, mode: u8) {
    let shift = size.trailing_zeros(); // log2(size)
    let top_sum = || buf[at - BPS..at - BPS + size].iter().map(|&p| u32::from(p)).sum::<u32>();
    let left_sum = || (0..size).map(|j| u32::from(buf[at + j * BPS - 1])).sum::<u32>();
    let fill = |buf: &mut [u8], v: u32| {
        for j in 0..size {
            buf[at + j * BPS..at + j * BPS + size].fill(v as u8);
        }
    };
    match mode {
        DC_PRED => {
            let v = (top_sum() + left_sum() + size as u32) >> (shift + 1);
            fill(buf, v);
        }
        DC_NO_TOP => {
            let v = (left_sum() * 2 + size as u32) >> (shift + 1);
            fill(buf, v);
        }
        DC_NO_LEFT => {
            let v = (top_sum() * 2 + size as u32) >> (shift + 1);
            fill(buf, v);
        }
        DC_NO_TOP_LEFT => fill(buf, 128),
        V_PRED => {
            for j in 0..size {
                buf.copy_within(at - BPS..at - BPS + size, at + j * BPS);
            }
        }
        H_PRED => {
            for j in 0..size {
                let left = buf[at + j * BPS - 1];
                buf[at + j * BPS..at + j * BPS + size].fill(left);
            }
        }
        _ => true_motion(buf, at, size),
    }
}

/// TM_PRED: left + above - above-left, clamped (section 12.2).
fn true_motion(buf: &mut [u8], at: usize, size: usize) {
    let corner = i32::from(buf[at - BPS - 1]);
    for j in 0..size {
        let left = i32::from(buf[at + j * BPS - 1]) - corner;
        for i in 0..size {
            let top = i32::from(buf[at - BPS + i]);
            buf[at + j * BPS + i] = (top + left).clamp(0, 255) as u8;
        }
    }
}

/// Section 12.3: 4x4 luma subblock prediction at `at`.
pub fn predict_4x4(buf: &mut [u8], at: usize, mode: u8) {
    let top = |i: usize| i32::from(buf[at - BPS + i]);
    let (a, b, c, d) = (top(0), top(1), top(2), top(3));
    let (e, f, g, h) = (top(4), top(5), top(6), top(7));
    let x = i32::from(buf[at - BPS - 1]);
    let left = |j: usize| i32::from(buf[at + j * BPS - 1]);
    let (i, j, k, l) = (left(0), left(1), left(2), left(3));
    let avg3 = |a: i32, b: i32, c: i32| ((a + 2 * b + c + 2) >> 2) as u8;
    let avg2 = |a: i32, b: i32| ((a + b + 1) >> 1) as u8;
    let mut out = [[0u8; 4]; 4]; // out[y][x]
    match mode {
        B_DC_PRED => {
            let dc = ((a + b + c + d + i + j + k + l + 4) >> 3) as u8;
            out = [[dc; 4]; 4];
        }
        B_TM_PRED => {
            true_motion(buf, at, 4);
            return;
        }
        B_VE_PRED => {
            let row = [avg3(x, a, b), avg3(a, b, c), avg3(b, c, d), avg3(c, d, e)];
            out = [row; 4];
        }
        B_HE_PRED => {
            out = [[avg3(x, i, j); 4], [avg3(i, j, k); 4], [avg3(j, k, l); 4], [avg3(k, l, l); 4]];
        }
        B_LD_PRED => {
            let v = [
                avg3(a, b, c),
                avg3(b, c, d),
                avg3(c, d, e),
                avg3(d, e, f),
                avg3(e, f, g),
                avg3(f, g, h),
                avg3(g, h, h),
            ];
            for (y, row) in out.iter_mut().enumerate() {
                for (xx, p) in row.iter_mut().enumerate() {
                    *p = v[xx + y];
                }
            }
        }
        B_RD_PRED => {
            // Along the down-right diagonals, from bottom-left to top-right.
            let v = [
                avg3(j, k, l),
                avg3(i, j, k),
                avg3(x, i, j),
                avg3(a, x, i),
                avg3(b, a, x),
                avg3(c, b, a),
                avg3(d, c, b),
            ];
            for (y, row) in out.iter_mut().enumerate() {
                for (xx, p) in row.iter_mut().enumerate() {
                    *p = v[3 + xx - y];
                }
            }
        }
        B_VR_PRED => {
            out[0] = [avg2(x, a), avg2(a, b), avg2(b, c), avg2(c, d)];
            out[1] = [avg3(i, x, a), avg3(x, a, b), avg3(a, b, c), avg3(b, c, d)];
            out[2] = [avg3(j, i, x), avg2(x, a), avg2(a, b), avg2(b, c)];
            out[3] = [avg3(k, j, i), avg3(i, x, a), avg3(x, a, b), avg3(a, b, c)];
        }
        B_VL_PRED => {
            out[0] = [avg2(a, b), avg2(b, c), avg2(c, d), avg2(d, e)];
            out[1] = [avg3(a, b, c), avg3(b, c, d), avg3(c, d, e), avg3(d, e, f)];
            out[2] = [avg2(b, c), avg2(c, d), avg2(d, e), avg3(e, f, g)];
            out[3] = [avg3(b, c, d), avg3(c, d, e), avg3(d, e, f), avg3(f, g, h)];
        }
        B_HD_PRED => {
            out[0] = [avg2(i, x), avg3(i, x, a), avg3(x, a, b), avg3(a, b, c)];
            out[1] = [avg2(j, i), avg3(j, i, x), avg2(i, x), avg3(i, x, a)];
            out[2] = [avg2(k, j), avg3(k, j, i), avg2(j, i), avg3(j, i, x)];
            out[3] = [avg2(l, k), avg3(l, k, j), avg2(k, j), avg3(k, j, i)];
        }
        _ => {
            // B_HU_PRED
            let l8 = l as u8;
            out[0] = [avg2(i, j), avg3(i, j, k), avg2(j, k), avg3(j, k, l)];
            out[1] = [avg2(j, k), avg3(j, k, l), avg2(k, l), avg3(k, l, l)];
            out[2] = [avg2(k, l), avg3(k, l, l), l8, l8];
            out[3] = [l8; 4];
        }
    }
    for (y, row) in out.iter().enumerate() {
        buf[at + y * BPS..at + y * BPS + 4].copy_from_slice(row);
    }
}

// Section 15: the loop filters. `p` is the index of the first pixel past
// the edge (q0); `step` crosses the edge.

#[inline]
fn clamp_s8(v: i32) -> i32 {
    v.clamp(-128, 127)
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline]
fn px(buf: &[u8], i: usize) -> i32 {
    i32::from(buf[i])
}

/// Adjust p0 and q0 (`common_adjust` with outer taps).
#[inline]
fn filter2(buf: &mut [u8], p: usize, step: usize) {
    let (p1, p0, q0, q1) = (px(buf, p - 2 * step), px(buf, p - step), px(buf, p), px(buf, p + step));
    let a = 3 * (q0 - p0) + clamp_s8(p1 - q1);
    let a1 = ((a + 4) >> 3).clamp(-16, 15);
    let a2 = ((a + 3) >> 3).clamp(-16, 15);
    buf[p - step] = clamp_u8(p0 + a2);
    buf[p] = clamp_u8(q0 - a1);
}

/// Inner edge filter, adjusting p1..q1.
#[inline]
fn filter4(buf: &mut [u8], p: usize, step: usize) {
    let (p1, p0, q0, q1) = (px(buf, p - 2 * step), px(buf, p - step), px(buf, p), px(buf, p + step));
    let a = 3 * (q0 - p0);
    let a1 = ((a + 4) >> 3).clamp(-16, 15);
    let a2 = ((a + 3) >> 3).clamp(-16, 15);
    let a3 = (a1 + 1) >> 1;
    buf[p - 2 * step] = clamp_u8(p1 + a3);
    buf[p - step] = clamp_u8(p0 + a2);
    buf[p] = clamp_u8(q0 - a1);
    buf[p + step] = clamp_u8(q1 - a3);
}

/// Macroblock edge filter, adjusting p2..q2.
#[inline]
fn filter6(buf: &mut [u8], p: usize, step: usize) {
    let (p2, p1, p0) = (px(buf, p - 3 * step), px(buf, p - 2 * step), px(buf, p - step));
    let (q0, q1, q2) = (px(buf, p), px(buf, p + step), px(buf, p + 2 * step));
    let a = clamp_s8(3 * (q0 - p0) + clamp_s8(p1 - q1));
    let a1 = (27 * a + 63) >> 7;
    let a2 = (18 * a + 63) >> 7;
    let a3 = (9 * a + 63) >> 7;
    buf[p - 3 * step] = clamp_u8(p2 + a3);
    buf[p - 2 * step] = clamp_u8(p1 + a2);
    buf[p - step] = clamp_u8(p0 + a1);
    buf[p] = clamp_u8(q0 - a1);
    buf[p + step] = clamp_u8(q1 - a2);
    buf[p + 2 * step] = clamp_u8(q2 - a3);
}

#[inline]
fn high_edge_variance(buf: &[u8], p: usize, step: usize, threshold: i32) -> bool {
    let (p1, p0, q0, q1) = (px(buf, p - 2 * step), px(buf, p - step), px(buf, p), px(buf, p + step));
    (p1 - p0).abs() > threshold || (q1 - q0).abs() > threshold
}

#[inline]
fn needs_filter(buf: &[u8], p: usize, step: usize, limit: i32) -> bool {
    let (p1, p0, q0, q1) = (px(buf, p - 2 * step), px(buf, p - step), px(buf, p), px(buf, p + step));
    4 * (p0 - q0).abs() + (p1 - q1).abs() <= limit
}

#[inline]
fn needs_filter2(buf: &[u8], p: usize, step: usize, limit: i32, interior: i32) -> bool {
    let at = |k: isize| px(buf, (p as isize + k * step as isize) as usize);
    let (p3, p2, p1, p0) = (at(-4), at(-3), at(-2), at(-1));
    let (q0, q1, q2, q3) = (at(0), at(1), at(2), at(3));
    if 4 * (p0 - q0).abs() + (p1 - q1).abs() > limit {
        return false;
    }
    (p3 - p2).abs() <= interior
        && (p2 - p1).abs() <= interior
        && (p1 - p0).abs() <= interior
        && (q3 - q2).abs() <= interior
        && (q2 - q1).abs() <= interior
        && (q1 - q0).abs() <= interior
}

/// Filter `count` pixels along an edge. `step` crosses the edge, `along`
/// follows it; `mb_edge` picks the stronger macroblock-edge filter.
#[allow(clippy::too_many_arguments)]
fn filter_edge(
    buf: &mut [u8],
    mut p: usize,
    step: usize,
    along: usize,
    count: usize,
    limit: i32,
    info: &FilterInfo,
    mb_edge: bool,
) {
    let limit = 2 * limit + 1;
    for _ in 0..count {
        if needs_filter2(buf, p, step, limit, info.interior) {
            if high_edge_variance(buf, p, step, info.hev_threshold) {
                filter2(buf, p, step);
            } else if mb_edge {
                filter6(buf, p, step);
            } else {
                filter4(buf, p, step);
            }
        }
        p += along;
    }
}

fn simple_edge(buf: &mut [u8], mut p: usize, step: usize, along: usize, limit: i32) {
    let limit = 2 * limit + 1;
    for _ in 0..16 {
        if needs_filter(buf, p, step, limit) {
            filter2(buf, p, step);
        }
        p += along;
    }
}

/// Section 15.2: left edge, inner vertical edges, top edge, inner horizontal.
pub fn simple_filter_mb(y: &mut [u8], at: usize, stride: usize, mb_x: usize, mb_y: usize, info: &FilterInfo) {
    if mb_x > 0 {
        simple_edge(y, at, 1, stride, info.limit + 4);
    }
    if info.inner {
        for i in [4, 8, 12] {
            simple_edge(y, at + i, 1, stride, info.limit);
        }
    }
    if mb_y > 0 {
        simple_edge(y, at, stride, 1, info.limit + 4);
    }
    if info.inner {
        for i in [4, 8, 12] {
            simple_edge(y, at + i * stride, stride, 1, info.limit);
        }
    }
}

/// Sections 15.3 and 15.4, luma and both chroma planes (`[y, u, v]`, with
/// strides `[luma, chroma]`); `y_at` and `uv_at` index the macroblock's
/// top-left pixel.
pub fn normal_filter_mb(
    planes: [&mut [u8]; 3],
    strides: [usize; 2],
    y_at: usize,
    uv_at: usize,
    mb_x: usize,
    mb_y: usize,
    info: &FilterInfo,
) {
    let [y, u, v] = planes;
    let [ys, uvs] = strides;
    let mb_limit = info.limit + 4;
    if mb_x > 0 {
        filter_edge(y, y_at, 1, ys, 16, mb_limit, info, true);
        filter_edge(u, uv_at, 1, uvs, 8, mb_limit, info, true);
        filter_edge(v, uv_at, 1, uvs, 8, mb_limit, info, true);
    }
    if info.inner {
        for i in [4, 8, 12] {
            filter_edge(y, y_at + i, 1, ys, 16, info.limit, info, false);
        }
        filter_edge(u, uv_at + 4, 1, uvs, 8, info.limit, info, false);
        filter_edge(v, uv_at + 4, 1, uvs, 8, info.limit, info, false);
    }
    if mb_y > 0 {
        filter_edge(y, y_at, ys, 1, 16, mb_limit, info, true);
        filter_edge(u, uv_at, uvs, 1, 8, mb_limit, info, true);
        filter_edge(v, uv_at, uvs, 1, 8, mb_limit, info, true);
    }
    if info.inner {
        for i in [4, 8, 12] {
            filter_edge(y, y_at + i * ys, ys, 1, 16, info.limit, info, false);
        }
        filter_edge(u, uv_at + 4 * uvs, uvs, 1, 8, info.limit, info, false);
        filter_edge(v, uv_at + 4 * uvs, uvs, 1, 8, info.limit, info, false);
    }
}

// YUV to RGB as libwebp does it (14-bit fixed point, BT.601 limited range).

#[inline]
fn mult_hi(v: i32, coeff: i32) -> i32 {
    (v * coeff) >> 8
}

#[inline]
fn clip8(v: i32) -> u8 {
    if v & !16383 == 0 {
        (v >> 6) as u8
    } else if v < 0 {
        0
    } else {
        255
    }
}

#[inline]
fn yuv_to_rgb(y: u8, u: u32, v: u32, out: &mut [u8]) {
    let (y, u, v) = (i32::from(y), u as i32, v as i32);
    let luma = mult_hi(y, 19077);
    out[0] = clip8(luma + mult_hi(v, 26149) - 14234);
    out[1] = clip8(luma - mult_hi(u, 6419) - mult_hi(v, 13320) + 8708);
    out[2] = clip8(luma + mult_hi(u, 33050) - 17685);
}

impl Frame {
    /// Convert to RGBA (alpha 255) with [`yuv420_to_rgba`]; rows that were
    /// never decoded stay as they are.
    pub(super) fn to_rgba(&self, out: &mut [u8]) {
        let planes = [&self.y[..], &self.u[..], &self.v[..]];
        let strides = [self.y_stride, self.uv_stride];
        yuv420_to_rgba(planes, strides, self.width, self.height, self.rows, out);
    }
}

/// Convert the first `rows` rows of a 4:2:0 picture of `width` x `height` to
/// RGBA (alpha 255) in `out` (`width * 4` bytes per row), upsampling chroma
/// like libwebp's "fancy" upsampler: each output pixel blends the four
/// nearest chroma samples 9:3:3:1. Colours are BT.601 limited range.
///
/// `planes` are `[y, u, v]` and `strides` `[luma, chroma]`; the chroma planes
/// must hold `height.div_ceil(2)` rows of `width.div_ceil(2)` samples. Does
/// nothing if `out` or a plane is too small for that.
pub fn yuv420_to_rgba(
    planes: [&[u8]; 3],
    strides: [usize; 2],
    width: usize,
    height: usize,
    rows: usize,
    out: &mut [u8],
) {
    let [y_plane, u_plane, v_plane] = planes;
    let [y_stride, s] = strides;
    let (w, h) = (width, height);
    let rows = rows.min(h);
    if w == 0 || rows == 0 {
        return;
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    if out.len() < w * rows * 4
        || y_stride < w
        || s < cw
        || y_plane.len() < (rows - 1) * y_stride + w
        || u_plane.len() < (ch - 1) * s + cw
        || v_plane.len() < (ch - 1) * s + cw
    {
        return;
    }
    let last_uv_row = (h - 1) / 2;
    for y in 0..rows {
        // The chroma row nearest to this output row and the other one
        // it blends with (clamped at the edges).
        let (near, far) = if y == 0 {
            (0, 0)
        } else if y % 2 == 1 {
            (y / 2, (y / 2 + 1).min(last_uv_row))
        } else {
            (y / 2, y / 2 - 1)
        };
        let (nu, nv) = (&u_plane[near * s..], &v_plane[near * s..]);
        let (fu, fv) = (&u_plane[far * s..], &v_plane[far * s..]);
        let luma = &y_plane[y * y_stride..y * y_stride + w];
        let dst = &mut out[y * w * 4..(y + 1) * w * 4];
        // Chroma components packed as u | v << 16 to do both at once.
        let load = |u: &[u8], v: &[u8], x: usize| u32::from(u[x]) | u32::from(v[x]) << 16;
        let mut tl = load(nu, nv, 0); // near row
        let mut l = load(fu, fv, 0); // far row
        let first = (3 * tl + l + 0x00020002) >> 2;
        yuv_to_rgb(luma[0], first & 0xff, first >> 16, &mut dst[0..4]);
        for x in 1..=(w - 1) / 2 {
            let t = load(nu, nv, x);
            let c = load(fu, fv, x);
            let avg = tl + t + l + c + 0x00080008;
            let diag_12 = (avg + 2 * (t + l)) >> 3;
            let diag_03 = (avg + 2 * (tl + c)) >> 3;
            let uv0 = (diag_12 + tl) >> 1;
            let uv1 = (diag_03 + t) >> 1;
            yuv_to_rgb(luma[2 * x - 1], uv0 & 0xff, (uv0 >> 16) & 0xff, &mut dst[(2 * x - 1) * 4..]);
            yuv_to_rgb(luma[2 * x], uv1 & 0xff, (uv1 >> 16) & 0xff, &mut dst[2 * x * 4..]);
            tl = t;
            l = c;
        }
        if w % 2 == 0 {
            let uv = (3 * tl + l + 0x00020002) >> 2;
            yuv_to_rgb(luma[w - 1], uv & 0xff, (uv >> 16) & 0xff, &mut dst[(w - 1) * 4..]);
        }
        for p in dst.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
    }
}
