//! Constant tables of the SILK decoder, transcribed from RFC 6716
//! section 4.2.7 (table numbers below refer to the RFC).
//!
//! The RFC gives each symbol distribution as a PDF in 1/256 units. The
//! range decoder wants an inverse CDF (`ec_dec_icdf`, RFC 6716 4.1.3.3), so
//! the PDFs are kept as printed and converted at compile time by [`icdf`].
//! A PDF that does not sum to 256 fails to compile.

/// Converts a PDF (in 1/256) to the inverse CDF the range decoder reads:
/// `icdf[k] = 256 - (pdf[0] + ... + pdf[k])`.
pub(crate) const fn icdf<const N: usize>(pdf: [u8; N]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut acc: u32 = 256;
    let mut i = 0;
    while i < N {
        acc -= pdf[i] as u32;
        out[i] = acc as u8;
        i += 1;
    }
    assert!(acc == 0, "PDF does not sum to 256");
    out
}

/// Like [`icdf`] for a table of rows of equal length.
const fn icdf_rows<const R: usize, const N: usize>(pdf: [[u8; N]; R]) -> [[u8; N]; R] {
    let mut out = [[0u8; N]; R];
    let mut r = 0;
    while r < R {
        out[r] = icdf(pdf[r]);
        r += 1;
    }
    out
}

/// Converts the 16 concatenated pulse-split PDFs of one partition size
/// (rows for 1..=16 pulses, of 2..=17 entries) to inverse CDFs.
const fn shell_icdf(pdf: [u8; 152]) -> [u8; 152] {
    let mut out = [0u8; 152];
    let mut p = 1;
    let mut at = 0;
    while p <= 16 {
        let mut acc: u32 = 256;
        let mut k = 0;
        while k <= p {
            acc -= pdf[at + k] as u32;
            out[at + k] = acc as u8;
            k += 1;
        }
        assert!(acc == 0, "split PDF does not sum to 256");
        at += p + 1;
        p += 1;
    }
    out
}

/// Start of the row for `p` pulses in a [`shell_icdf`] table.
pub(crate) const fn shell_offset(p: usize) -> usize {
    (p - 1) * (p + 2) / 2
}

// ---------------------------------------------------------------------
// Header bits (RFC 6716 4.2.3 and 4.2.4).

/// Table 4: LBRR flags of a 40 ms frame (symbol + 1 is the flag mask).
pub(crate) const LBRR_FLAGS_40_ICDF: [u8; 3] = icdf([53, 53, 150]);
/// Table 4: LBRR flags of a 60 ms frame (symbol + 1 is the flag mask).
pub(crate) const LBRR_FLAGS_60_ICDF: [u8; 7] = icdf([41, 20, 29, 41, 15, 28, 82]);

// ---------------------------------------------------------------------
// Stereo (RFC 6716 4.2.7.1).

/// Table 6, stage 1: the joint high part of both prediction weights.
pub(crate) const STEREO_PRED_JOINT_ICDF: [u8; 25] =
    icdf([7, 2, 1, 1, 1, 10, 24, 8, 1, 1, 3, 23, 92, 23, 3, 1, 1, 8, 24, 10, 1, 1, 1, 2, 7]);
/// Table 6, stage 2.
pub(crate) const UNIFORM3_ICDF: [u8; 3] = icdf([85, 86, 85]);
/// Table 6, stage 3.
pub(crate) const UNIFORM5_ICDF: [u8; 5] = icdf([51, 51, 52, 51, 51]);
/// Table 7: stereo prediction weight quantisation levels, Q13.
pub(crate) const STEREO_PRED_QUANT_Q13: [i32; 16] = [
    -13732, -10050, -8266, -7526, -6500, -5000, -2950, -820, 820, 2950, 5000, 6500, 7526, 8266, 10050, 13732,
];
/// Table 8: the mid-only flag.
pub(crate) const STEREO_ONLY_MID_ICDF: [u8; 2] = icdf([192, 64]);

// ---------------------------------------------------------------------
// Frame type and gains (RFC 6716 4.2.7.3 and 4.2.7.4).

/// Table 9, inactive frames: signal type 0, offset type 0 or 1.
pub(crate) const TYPE_OFFSET_NO_VAD_ICDF: [u8; 2] = icdf([26, 230]);
/// Table 9, active frames, starting at symbol 2 (the two symbols before it
/// have zero probability).
pub(crate) const TYPE_OFFSET_VAD_ICDF: [u8; 4] = icdf([24, 74, 148, 10]);

/// Table 11: most significant bits of the first gain, by signal type.
pub(crate) const GAIN_MSB_ICDF: [[u8; 8]; 3] = icdf_rows([
    [32, 112, 68, 29, 12, 1, 1, 1],
    [2, 17, 45, 60, 62, 47, 19, 4],
    [1, 3, 26, 71, 94, 50, 9, 2],
]);
/// Table 12 and others: uniform over 8.
pub(crate) const UNIFORM8_ICDF: [u8; 8] = icdf([32; 8]);
/// Table 30 (MB pitch low bits): uniform over 6.
pub(crate) const UNIFORM6_ICDF: [u8; 6] = icdf([43, 42, 43, 43, 42, 43]);
/// Table 30 (NB pitch low bits) and Table 43 (seed): uniform over 4.
pub(crate) const UNIFORM4_ICDF: [u8; 4] = icdf([64; 4]);

/// Table 13: delta gain indices.
pub(crate) const DELTA_GAIN_ICDF: [u8; 41] = icdf([
    6, 5, 11, 31, 132, 21, 8, 4, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1,
]);

// ---------------------------------------------------------------------
// Normalized LSFs (RFC 6716 4.2.7.5).

/// One of the two LSF codebook sets (NB/MB with order 10, WB with 16).
pub(crate) struct NlsfCodebook {
    /// LPC order.
    pub order: usize,
    /// Table 14: stage-1 index, for inactive/unvoiced and voiced frames.
    pub cb1_icdf: [[u8; 32]; 2],
    /// Tables 23/24: the 32 stage-1 vectors, Q8, `order` values each.
    pub cb1_q8: &'static [u8],
    /// Tables 15/16: the eight stage-2 residual distributions.
    pub cb2_icdf: [[u8; 9]; 8],
    /// Tables 17/18: which stage-2 distribution each coefficient uses,
    /// as a letter per coefficient.
    pub cb2_select: [&'static [u8]; 32],
    /// Table 20: the two backward-prediction weight lists, Q8.
    pub pred_q8: [&'static [u8]; 2],
    /// Tables 21/22: which weight list each coefficient uses.
    pub pred_select: [&'static [u8]; 32],
    /// Letter of the first stage-2 distribution (`b'a'` or `b'i'`).
    pub first_letter: u8,
    /// Letter of the first weight list (`b'A'` or `b'C'`).
    pub first_pred_letter: u8,
    /// Stage-2 quantisation step, Q16.
    pub step_q16: i32,
    /// Table 25: minimum spacing, `order + 1` values, Q15.
    pub delta_min_q15: &'static [i32],
}

/// Table 19: extension of the stage-2 residual beyond +-4.
pub(crate) const NLSF_EXT_ICDF: [u8; 7] = icdf([156, 60, 24, 9, 4, 2, 1]);

/// Table 26: LSF interpolation factor.
pub(crate) const NLSF_INTERP_ICDF: [u8; 5] = icdf([13, 22, 29, 11, 181]);

#[rustfmt::skip]
const NLSF_CB1_NB_MB_Q8: [u8; 320] = [
    12, 35, 60, 83, 108, 132, 157, 180, 206, 228,
    15, 32, 55, 77, 101, 125, 151, 175, 201, 225,
    19, 42, 66, 89, 114, 137, 162, 184, 209, 230,
    12, 25, 50, 72, 97, 120, 147, 172, 200, 223,
    26, 44, 69, 90, 114, 135, 159, 180, 205, 225,
    13, 22, 53, 80, 106, 130, 156, 180, 205, 228,
    15, 25, 44, 64, 90, 115, 142, 168, 196, 222,
    19, 24, 62, 82, 100, 120, 145, 168, 190, 214,
    22, 31, 50, 79, 103, 120, 151, 170, 203, 227,
    21, 29, 45, 65, 106, 124, 150, 171, 196, 224,
    30, 49, 75, 97, 121, 142, 165, 186, 209, 229,
    19, 25, 52, 70, 93, 116, 143, 166, 192, 219,
    26, 34, 62, 75, 97, 118, 145, 167, 194, 217,
    25, 33, 56, 70, 91, 113, 143, 165, 196, 223,
    21, 34, 51, 72, 97, 117, 145, 171, 196, 222,
    20, 29, 50, 67, 90, 117, 144, 168, 197, 221,
    22, 31, 48, 66, 95, 117, 146, 168, 196, 222,
    24, 33, 51, 77, 116, 134, 158, 180, 200, 224,
    21, 28, 70, 87, 106, 124, 149, 170, 194, 217,
    26, 33, 53, 64, 83, 117, 152, 173, 204, 225,
    27, 34, 65, 95, 108, 129, 155, 174, 210, 225,
    20, 26, 72, 99, 113, 131, 154, 176, 200, 219,
    34, 43, 61, 78, 93, 114, 155, 177, 205, 229,
    23, 29, 54, 97, 124, 138, 163, 179, 209, 229,
    30, 38, 56, 89, 118, 129, 158, 178, 200, 231,
    21, 29, 49, 63, 85, 111, 142, 163, 193, 222,
    27, 48, 77, 103, 133, 158, 179, 196, 215, 232,
    29, 47, 74, 99, 124, 151, 176, 198, 220, 237,
    33, 42, 61, 76, 93, 121, 155, 174, 207, 225,
    29, 53, 87, 112, 136, 154, 170, 188, 208, 227,
    24, 30, 52, 84, 131, 150, 166, 186, 203, 229,
    37, 48, 64, 84, 104, 118, 156, 177, 201, 230,
];

#[rustfmt::skip]
const NLSF_CB1_WB_Q8: [u8; 512] = [
    7, 23, 38, 54, 69, 85, 100, 116, 131, 147, 162, 178, 193, 208, 223, 239,
    13, 25, 41, 55, 69, 83, 98, 112, 127, 142, 157, 171, 187, 203, 220, 236,
    15, 21, 34, 51, 61, 78, 92, 106, 126, 136, 152, 167, 185, 205, 225, 240,
    10, 21, 36, 50, 63, 79, 95, 110, 126, 141, 157, 173, 189, 205, 221, 237,
    17, 20, 37, 51, 59, 78, 89, 107, 123, 134, 150, 164, 184, 205, 224, 240,
    10, 15, 32, 51, 67, 81, 96, 112, 129, 142, 158, 173, 189, 204, 220, 236,
    8, 21, 37, 51, 65, 79, 98, 113, 126, 138, 155, 168, 179, 192, 209, 218,
    12, 15, 34, 55, 63, 78, 87, 108, 118, 131, 148, 167, 185, 203, 219, 236,
    16, 19, 32, 36, 56, 79, 91, 108, 118, 136, 154, 171, 186, 204, 220, 237,
    11, 28, 43, 58, 74, 89, 105, 120, 135, 150, 165, 180, 196, 211, 226, 241,
    6, 16, 33, 46, 60, 75, 92, 107, 123, 137, 156, 169, 185, 199, 214, 225,
    11, 19, 30, 44, 57, 74, 89, 105, 121, 135, 152, 169, 186, 202, 218, 234,
    12, 19, 29, 46, 57, 71, 88, 100, 120, 132, 148, 165, 182, 199, 216, 233,
    17, 23, 35, 46, 56, 77, 92, 106, 123, 134, 152, 167, 185, 204, 222, 237,
    14, 17, 45, 53, 63, 75, 89, 107, 115, 132, 151, 171, 188, 206, 221, 240,
    9, 16, 29, 40, 56, 71, 88, 103, 119, 137, 154, 171, 189, 205, 222, 237,
    16, 19, 36, 48, 57, 76, 87, 105, 118, 132, 150, 167, 185, 202, 218, 236,
    12, 17, 29, 54, 71, 81, 94, 104, 126, 136, 149, 164, 182, 201, 221, 237,
    15, 28, 47, 62, 79, 97, 115, 129, 142, 155, 168, 180, 194, 208, 223, 238,
    8, 14, 30, 45, 62, 78, 94, 111, 127, 143, 159, 175, 192, 207, 223, 239,
    17, 30, 49, 62, 79, 92, 107, 119, 132, 145, 160, 174, 190, 204, 220, 235,
    14, 19, 36, 45, 61, 76, 91, 108, 121, 138, 154, 172, 189, 205, 222, 238,
    12, 18, 31, 45, 60, 76, 91, 107, 123, 138, 154, 171, 187, 204, 221, 236,
    13, 17, 31, 43, 53, 70, 83, 103, 114, 131, 149, 167, 185, 203, 220, 237,
    17, 22, 35, 42, 58, 78, 93, 110, 125, 139, 155, 170, 188, 206, 224, 240,
    8, 15, 34, 50, 67, 83, 99, 115, 131, 146, 162, 178, 193, 209, 224, 239,
    13, 16, 41, 66, 73, 86, 95, 111, 128, 137, 150, 163, 183, 206, 225, 241,
    17, 25, 37, 52, 63, 75, 92, 102, 119, 132, 144, 160, 175, 191, 212, 231,
    19, 31, 49, 65, 83, 100, 117, 133, 147, 161, 174, 187, 200, 213, 227, 242,
    18, 31, 52, 68, 88, 103, 117, 126, 138, 149, 163, 177, 192, 207, 223, 239,
    16, 29, 47, 61, 76, 90, 106, 119, 133, 147, 161, 176, 193, 209, 224, 240,
    15, 21, 35, 50, 61, 73, 86, 97, 110, 119, 129, 141, 175, 198, 218, 237,
];

/// The NB and MB codebook set (order 10).
pub(crate) const NLSF_CB_NB_MB: NlsfCodebook = NlsfCodebook {
    order: 10,
    cb1_icdf: icdf_rows([
        [
            44, 34, 30, 19, 21, 12, 11, 3, 3, 2, 16, 2, 2, 1, 5, 2, 1, 3, 3, 1, 1, 2, 2, 2, 3, 1, 9, 9, 2, 7, 2, 1,
        ],
        [
            1, 10, 1, 8, 3, 8, 8, 14, 13, 14, 1, 14, 12, 13, 11, 11, 12, 11, 10, 10, 11, 8, 9, 8, 7, 8, 1, 1, 6, 1, 6,
            5,
        ],
    ]),
    cb1_q8: &NLSF_CB1_NB_MB_Q8,
    cb2_icdf: icdf_rows([
        [1, 1, 1, 15, 224, 11, 1, 1, 1],
        [1, 1, 2, 34, 183, 32, 1, 1, 1],
        [1, 1, 4, 42, 149, 55, 2, 1, 1],
        [1, 1, 8, 52, 123, 61, 8, 1, 1],
        [1, 3, 16, 53, 101, 74, 6, 1, 1],
        [1, 3, 17, 55, 90, 73, 15, 1, 1],
        [1, 7, 24, 53, 74, 67, 26, 3, 1],
        [1, 1, 18, 63, 78, 58, 30, 6, 1],
    ]),
    // Table 17.
    cb2_select: [
        b"aaaaaaaaaa",
        b"bdbccbcbbb",
        b"cbbbbbbbbb",
        b"bccccbcbbb",
        b"cddddccccc",
        b"afddccccbb",
        b"accccccccb",
        b"cdgeeefeff",
        b"ceffefegee",
        b"ceehefeffe",
        b"edddcdcccc",
        b"bffgefefff",
        b"chegffffff",
        b"chfffffgfe",
        b"ddfeefefee",
        b"cddffeeeee",
        b"ceegefefff",
        b"cfegfffefe",
        b"chefefefff",
        b"cfeghgfgfe",
        b"dghegffgef",
        b"chgeeefeff",
        b"effeggfgfe",
        b"cffgfgegee",
        b"efffdheffe",
        b"cdeffgeffe",
        b"cdcddecddd",
        b"bbcccccdcc",
        b"effgggfgef",
        b"dffeeeeddc",
        b"cfdhffeefe",
        b"eefefgfgfe",
    ],
    pred_q8: [&[179, 138, 140, 148, 151, 149, 153, 151, 163], &[116, 67, 82, 59, 92, 72, 100, 89, 92]],
    // Table 21.
    pred_select: [
        b"ABAAAAAAA",
        b"BAAAAAAAA",
        b"AAAAAAAAA",
        b"BBBAAAABA",
        b"ABAAAAAAA",
        b"ABAAAAAAA",
        b"BABBAAABA",
        b"ABBAABBAA",
        b"AABBABABB",
        b"AABBAABBB",
        b"AAAAAAAAA",
        b"ABABBBBBA",
        b"ABABBBBBA",
        b"ABBBBBBBA",
        b"BABBABBBB",
        b"ABBBBBABA",
        b"AABBABABA",
        b"AABBBABBB",
        b"ABBAABBBA",
        b"AAABBBABA",
        b"ABBAABABA",
        b"ABBAAABBA",
        b"AAAAABBBB",
        b"AABBAAABB",
        b"AAABABBBB",
        b"ABBBBBBBA",
        b"AAAAAAAAA",
        b"AAAAAAAAA",
        b"AABABBABA",
        b"BAABAAAAA",
        b"AAABBABAB",
        b"BABBABBBB",
    ],
    first_letter: b'a',
    first_pred_letter: b'A',
    step_q16: 11796,
    delta_min_q15: &[250, 3, 6, 3, 3, 3, 4, 3, 3, 3, 461],
};

/// The WB codebook set (order 16).
pub(crate) const NLSF_CB_WB: NlsfCodebook = NlsfCodebook {
    order: 16,
    cb1_icdf: icdf_rows([
        [
            31, 21, 3, 17, 1, 8, 17, 4, 1, 18, 16, 4, 2, 3, 1, 10, 1, 3, 16, 11, 16, 2, 2, 3, 2, 11, 1, 4, 9, 8, 7, 3,
        ],
        [
            1, 4, 16, 5, 18, 11, 5, 14, 15, 1, 3, 12, 13, 14, 14, 6, 14, 12, 2, 6, 1, 12, 12, 11, 10, 3, 10, 5, 1, 1,
            1, 3,
        ],
    ]),
    cb1_q8: &NLSF_CB1_WB_Q8,
    cb2_icdf: icdf_rows([
        [1, 1, 1, 9, 232, 9, 1, 1, 1],
        [1, 1, 2, 28, 186, 35, 1, 1, 1],
        [1, 1, 3, 42, 152, 53, 2, 1, 1],
        [1, 1, 10, 49, 126, 65, 2, 1, 1],
        [1, 4, 19, 48, 100, 77, 5, 1, 1],
        [1, 1, 14, 54, 100, 72, 12, 1, 1],
        [1, 1, 15, 61, 87, 61, 25, 4, 1],
        [1, 7, 21, 50, 77, 81, 17, 1, 1],
    ]),
    // Table 18.
    cb2_select: [
        b"iiiiiiiiiiiiiiii",
        b"klllllkkkkkjjjil",
        b"knnlpmmnknmnnmll",
        b"ikjkkjjjjjiiiiij",
        b"ionmompnmmmnnmml",
        b"ilnnmllnllllllkm",
        b"iiiiiiiiiiiiiiii",
        b"ikolpknlmnnmllkl",
        b"iokoomnmonmmnlll",
        b"kjiiiiiiiiiiiiii",
        b"ijiiiiiiiiiiiiij",
        b"kklmnlllllllkkjl",
        b"kkllmllllllllkjl",
        b"lmmmommnlnmmnmlm",
        b"iomnmpnkonpmmlnl",
        b"ijijjjjjjjiiiiji",
        b"jonpnmnlmnmmmllm",
        b"jllmmllnkllnnnlm",
        b"kllkkklkjkjkjjjm",
        b"iklnllkkkjjiiiii",
        b"lmlnllkkjjjjjkkm",
        b"kolppmnmnlnllkll",
        b"klnoolnlmmllllkm",
        b"jllmmmmlnnnljjjj",
        b"knloompmmnlmmlll",
        b"iojjiiiiiiiiiiii",
        b"ioolnknnlmmppmmm",
        b"llplnmlllkklllkl",
        b"iijiiikjkjjkkkjj",
        b"ilknllklkjiijiij",
        b"lnnmpnllklkkjiji",
        b"klnlmlllkjkomiii",
    ],
    pred_q8: [
        &[175, 148, 160, 176, 178, 173, 174, 164, 177, 174, 196, 182, 198, 192, 182],
        &[68, 62, 66, 60, 72, 117, 85, 90, 118, 136, 151, 142, 160, 142, 155],
    ],
    // Table 22.
    pred_select: [
        b"CCCCCCCCCCCCCCD",
        b"CCCCCCCCCCCCCCC",
        b"CCDCCDDDCDDDDCC",
        b"CCCCCCCCCCCCDCC",
        b"CDDCDCDDCDDDDDC",
        b"CCDCCCCCCCCCCCC",
        b"DCCCCCCCCCCDCDC",
        b"CDDCCCDCDDDCDCD",
        b"CDCDDCDCDCDDDDD",
        b"CCCCCCCCCCCCCCD",
        b"CDCCCCCCCCCCCCC",
        b"CCDCDDDDDDDCDCC",
        b"CCDCCDCDCDCCDCC",
        b"CCCCDDCDCDDDDCC",
        b"CDCCCDDCDDDCDDD",
        b"CCDDCCCCCCCCDDC",
        b"CDDCDCDDDDDCDCC",
        b"CCDCCCCDCCDDDCC",
        b"CCCCCCCCCCCCCCD",
        b"CCCCCCCCCCCCDCC",
        b"CCCCCCCCCCCCCCC",
        b"CDCDCDDCDCDCDDC",
        b"CCDDDDCDDCCDDCC",
        b"CDDCDCDCDCCCCDC",
        b"CCCDDCDCDDDDDDD",
        b"CCCCCCCCCCCCCCD",
        b"CDDCCCDDCCDDDDD",
        b"CCCCCDCDDDDCDDD",
        b"CCCCCCCCCCCCCCD",
        b"CCCCCCCCCCCCCCD",
        b"DCCCCCCCCCCDCCC",
        b"CCDCCDDDCCDCCDC",
    ],
    first_letter: b'i',
    first_pred_letter: b'C',
    step_q16: 9830,
    delta_min_q15: &[100, 3, 40, 3, 3, 3, 5, 14, 14, 10, 11, 3, 8, 9, 7, 3, 347],
};

/// Table 27: the order in which the LSF cosines enter the polynomial
/// products, for order 10 and order 16.
pub(crate) const LSF_ORDERING_10: [usize; 10] = [0, 9, 6, 3, 4, 5, 8, 1, 2, 7];
pub(crate) const LSF_ORDERING_16: [usize; 16] = [0, 15, 8, 7, 4, 11, 12, 3, 2, 13, 10, 5, 6, 9, 14, 1];

/// Table 28: `cos(pi * i / 128)` in Q12.
#[rustfmt::skip]
pub(crate) const LSF_COS_Q12: [i32; 129] = [
    4096, 4095, 4091, 4085, 4076, 4065, 4052, 4036, 4017, 3997, 3973, 3948, 3920, 3889, 3857, 3822,
    3784, 3745, 3703, 3659, 3613, 3564, 3513, 3461, 3406, 3349, 3290, 3229, 3166, 3102, 3035, 2967,
    2896, 2824, 2751, 2676, 2599, 2520, 2440, 2359, 2276, 2191, 2106, 2019, 1931, 1842, 1751, 1660,
    1568, 1474, 1380, 1285, 1189, 1093, 995, 897, 799, 700, 601, 501, 401, 301, 201, 101,
    0, -101, -201, -301, -401, -501, -601, -700, -799, -897, -995, -1093, -1189, -1285, -1380, -1474,
    -1568, -1660, -1751, -1842, -1931, -2019, -2106, -2191, -2276, -2359, -2440, -2520, -2599, -2676, -2751, -2824,
    -2896, -2967, -3035, -3102, -3166, -3229, -3290, -3349, -3406, -3461, -3513, -3564, -3613, -3659, -3703, -3745,
    -3784, -3822, -3857, -3889, -3920, -3948, -3973, -3997, -4017, -4036, -4052, -4065, -4076, -4085, -4091, -4095,
    -4096,
];

// ---------------------------------------------------------------------
// Pitch lags (RFC 6716 4.2.7.6.1).

/// Table 29: the high part of an absolute pitch lag.
pub(crate) const PITCH_LAG_ICDF: [u8; 32] = icdf([
    3, 3, 6, 11, 21, 30, 32, 19, 11, 10, 12, 13, 13, 12, 11, 9, 8, 7, 6, 4, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1,
]);
/// Table 31: relative pitch lag (0 means "coded absolutely").
pub(crate) const PITCH_DELTA_ICDF: [u8; 21] =
    icdf([46, 2, 2, 3, 4, 6, 10, 15, 26, 38, 30, 22, 15, 10, 7, 6, 4, 4, 2, 2, 2]);
/// Table 32: pitch contour, NB 10 ms.
pub(crate) const PITCH_CONTOUR_NB_10_ICDF: [u8; 3] = icdf([143, 50, 63]);
/// Table 32: pitch contour, NB 20 ms.
pub(crate) const PITCH_CONTOUR_NB_20_ICDF: [u8; 11] = icdf([68, 12, 21, 17, 19, 22, 30, 24, 17, 16, 10]);
/// Table 32: pitch contour, MB/WB 10 ms.
pub(crate) const PITCH_CONTOUR_10_ICDF: [u8; 12] = icdf([91, 46, 39, 19, 14, 12, 8, 7, 6, 5, 5, 4]);
/// Table 32: pitch contour, MB/WB 20 ms.
pub(crate) const PITCH_CONTOUR_20_ICDF: [u8; 34] = icdf([
    33, 22, 18, 16, 15, 14, 14, 13, 13, 10, 9, 9, 8, 6, 6, 6, 5, 4, 4, 4, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1,
]);

/// Table 33: lag offsets per subframe, NB 10 ms.
pub(crate) const PITCH_CB_NB_10: [[i8; 2]; 3] = [[0, 0], [1, 0], [0, 1]];
/// Table 34: lag offsets per subframe, NB 20 ms.
pub(crate) const PITCH_CB_NB_20: [[i8; 4]; 11] = [
    [0, 0, 0, 0],
    [2, 1, 0, -1],
    [-1, 0, 1, 2],
    [-1, 0, 0, 1],
    [-1, 0, 0, 0],
    [0, 0, 0, 1],
    [0, 0, 1, 1],
    [1, 1, 0, 0],
    [1, 0, 0, 0],
    [0, 0, 0, -1],
    [1, 0, 0, -1],
];
/// Table 35: lag offsets per subframe, MB/WB 10 ms.
pub(crate) const PITCH_CB_10: [[i8; 2]; 12] =
    [[0, 0], [0, 1], [1, 0], [-1, 1], [1, -1], [-1, 2], [2, -1], [-2, 2], [2, -2], [-2, 3], [3, -2], [-3, 3]];
/// Table 36: lag offsets per subframe, MB/WB 20 ms.
pub(crate) const PITCH_CB_20: [[i8; 4]; 34] = [
    [0, 0, 0, 0],
    [0, 0, 1, 1],
    [1, 1, 0, 0],
    [-1, 0, 0, 0],
    [0, 0, 0, 1],
    [1, 0, 0, 0],
    [-1, 0, 0, 1],
    [0, 0, 0, -1],
    [-1, 0, 1, 2],
    [1, 0, 0, -1],
    [-2, -1, 1, 2],
    [2, 1, 0, -1],
    [-2, 0, 0, 2],
    [-2, 0, 1, 3],
    [2, 1, -1, -2],
    [-3, -1, 1, 3],
    [2, 0, 0, -2],
    [3, 1, 0, -2],
    [-3, -1, 2, 4],
    [-4, -1, 1, 4],
    [3, 1, -1, -3],
    [-4, -1, 2, 5],
    [4, 2, -1, -3],
    [4, 1, -1, -4],
    [-5, -1, 2, 6],
    [5, 2, -1, -4],
    [-6, -2, 2, 6],
    [-5, -2, 2, 5],
    [6, 2, -1, -5],
    [-7, -2, 3, 8],
    [6, 2, -2, -6],
    [5, 2, -2, -5],
    [8, 3, -2, -7],
    [-9, -3, 3, 9],
];

// ---------------------------------------------------------------------
// LTP filter (RFC 6716 4.2.7.6.2 and 4.2.7.6.3).

/// Table 37: periodicity index.
pub(crate) const LTP_PER_INDEX_ICDF: [u8; 3] = icdf([77, 80, 99]);
/// Table 38, periodicity 0.
pub(crate) const LTP_GAIN_0_ICDF: [u8; 8] = icdf([185, 15, 13, 13, 9, 9, 6, 6]);
/// Table 38, periodicity 1.
pub(crate) const LTP_GAIN_1_ICDF: [u8; 16] = icdf([57, 34, 21, 20, 15, 13, 12, 13, 10, 10, 9, 10, 9, 8, 7, 8]);
/// Table 38, periodicity 2.
pub(crate) const LTP_GAIN_2_ICDF: [u8; 32] = icdf([
    15, 16, 14, 12, 12, 12, 11, 11, 11, 10, 9, 9, 9, 9, 8, 8, 8, 8, 7, 7, 6, 6, 5, 4, 5, 4, 4, 4, 3, 4, 3, 2,
]);
/// Table 39: 5-tap LTP filters, periodicity 0, Q7.
pub(crate) const LTP_VQ_0_Q7: [[i8; 5]; 8] = [
    [4, 6, 24, 7, 5],
    [0, 0, 2, 0, 0],
    [12, 28, 41, 13, -4],
    [-9, 15, 42, 25, 14],
    [1, -2, 62, 41, -9],
    [-10, 37, 65, -4, 3],
    [-6, 4, 66, 7, -8],
    [16, 14, 38, -3, 33],
];
/// Table 40: periodicity 1.
pub(crate) const LTP_VQ_1_Q7: [[i8; 5]; 16] = [
    [13, 22, 39, 23, 12],
    [-1, 36, 64, 27, -6],
    [-7, 10, 55, 43, 17],
    [1, 1, 8, 1, 1],
    [6, -11, 74, 53, -9],
    [-12, 55, 76, -12, 8],
    [-3, 3, 93, 27, -4],
    [26, 39, 59, 3, -8],
    [2, 0, 77, 11, 9],
    [-8, 22, 44, -6, 7],
    [40, 9, 26, 3, 9],
    [-7, 20, 101, -7, 4],
    [3, -8, 42, 26, 0],
    [-15, 33, 68, 2, 23],
    [-2, 55, 46, -2, 15],
    [3, -1, 21, 16, 41],
];
/// Table 41: periodicity 2.
pub(crate) const LTP_VQ_2_Q7: [[i8; 5]; 32] = [
    [-6, 27, 61, 39, 5],
    [-11, 42, 88, 4, 1],
    [-2, 60, 65, 6, -4],
    [-1, -5, 73, 56, 1],
    [-9, 19, 94, 29, -9],
    [0, 12, 99, 6, 4],
    [8, -19, 102, 46, -13],
    [3, 2, 13, 3, 2],
    [9, -21, 84, 72, -18],
    [-11, 46, 104, -22, 8],
    [18, 38, 48, 23, 0],
    [-16, 70, 83, -21, 11],
    [5, -11, 117, 22, -8],
    [-6, 23, 117, -12, 3],
    [3, -8, 95, 28, 4],
    [-10, 15, 77, 60, -15],
    [-1, 4, 124, 2, -4],
    [3, 38, 84, 24, -25],
    [2, 13, 42, 13, 31],
    [21, -4, 56, 46, -1],
    [-1, 35, 79, -13, 19],
    [-7, 65, 88, -9, -14],
    [20, 4, 81, 49, -29],
    [20, 0, 75, 3, -17],
    [5, -9, 44, 92, -8],
    [1, -3, 22, 69, 31],
    [-6, 95, 41, -12, 5],
    [39, 67, 16, -4, 1],
    [0, -6, 120, 55, -36],
    [-13, 44, 122, 4, -24],
    [81, 5, 11, 3, 7],
    [2, 0, 9, 10, 88],
];
/// Table 42: LTP scaling.
pub(crate) const LTP_SCALE_ICDF: [u8; 3] = icdf([128, 64, 64]);
/// Table 42: the LTP scale factors, Q14.
pub(crate) const LTP_SCALES_Q14: [i32; 3] = [15565, 12288, 8192];

// ---------------------------------------------------------------------
// Excitation (RFC 6716 4.2.7.8).

/// Table 45: rate level, for inactive/unvoiced and voiced frames.
pub(crate) const RATE_LEVEL_ICDF: [[u8; 9]; 2] =
    icdf_rows([[15, 51, 12, 46, 45, 13, 33, 27, 14], [33, 30, 36, 17, 34, 49, 18, 21, 18]]);

/// Table 46: pulse count of a 16-sample block, for rate levels 0-8 and
/// (row 9) after an LSB escape. Row 9 read from its second entry gives
/// the table used after ten escapes.
pub(crate) const PULSE_COUNT_ICDF: [[u8; 18]; 10] = icdf_rows([
    [131, 74, 25, 8, 3, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
    [58, 93, 60, 23, 7, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
    [43, 51, 46, 33, 24, 16, 11, 8, 6, 3, 3, 3, 2, 1, 1, 2, 1, 2],
    [17, 52, 71, 57, 31, 12, 5, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1],
    [6, 21, 41, 53, 49, 35, 21, 11, 6, 3, 2, 2, 1, 1, 1, 1, 1, 1],
    [7, 14, 22, 28, 29, 28, 25, 20, 17, 13, 11, 9, 7, 5, 4, 4, 3, 10],
    [2, 5, 14, 29, 42, 46, 41, 31, 19, 11, 6, 3, 2, 1, 1, 1, 1, 1],
    [1, 2, 4, 10, 19, 29, 35, 37, 34, 28, 20, 14, 8, 5, 4, 2, 2, 2],
    [1, 2, 2, 5, 9, 14, 20, 24, 27, 28, 26, 23, 20, 15, 11, 8, 6, 15],
    [1, 1, 1, 6, 27, 58, 56, 39, 25, 14, 10, 6, 3, 3, 2, 1, 1, 2],
]);

/// Table 47: pulse split of 16-sample partitions (rows for 1..=16 pulses).
#[rustfmt::skip]
pub(crate) const SHELL_16_ICDF: [u8; 152] = shell_icdf([
    126, 130,
    56, 142, 58,
    25, 101, 104, 26,
    12, 60, 108, 64, 12,
    7, 35, 84, 87, 37, 6,
    4, 20, 59, 86, 63, 21, 3,
    3, 12, 38, 72, 75, 42, 12, 2,
    2, 8, 25, 54, 73, 59, 27, 7, 1,
    2, 5, 17, 39, 63, 65, 42, 18, 4, 1,
    1, 4, 12, 28, 49, 63, 54, 30, 11, 3, 1,
    1, 4, 8, 20, 37, 55, 57, 41, 22, 8, 2, 1,
    1, 3, 7, 15, 28, 44, 53, 48, 33, 16, 6, 1, 1,
    1, 2, 6, 12, 21, 35, 47, 48, 40, 25, 12, 5, 1, 1,
    1, 1, 4, 10, 17, 27, 37, 47, 43, 33, 21, 9, 4, 1, 1,
    1, 1, 1, 8, 14, 22, 33, 40, 43, 38, 28, 16, 8, 1, 1, 1,
    1, 1, 1, 1, 13, 18, 27, 36, 41, 41, 34, 24, 14, 1, 1, 1, 1,
]);
/// Table 48: pulse split of 8-sample partitions.
#[rustfmt::skip]
pub(crate) const SHELL_8_ICDF: [u8; 152] = shell_icdf([
    127, 129,
    53, 149, 54,
    22, 105, 106, 23,
    11, 61, 111, 63, 10,
    6, 35, 86, 88, 36, 5,
    4, 20, 59, 87, 62, 21, 3,
    3, 13, 40, 71, 73, 41, 13, 2,
    3, 9, 27, 53, 70, 56, 28, 9, 1,
    3, 8, 19, 37, 57, 61, 44, 20, 6, 1,
    3, 7, 15, 28, 44, 54, 49, 33, 17, 5, 1,
    1, 7, 13, 22, 34, 46, 48, 38, 28, 14, 4, 1,
    1, 1, 11, 22, 27, 35, 42, 47, 33, 25, 10, 1, 1,
    1, 1, 6, 14, 26, 37, 43, 43, 37, 26, 14, 6, 1, 1,
    1, 1, 4, 10, 20, 31, 40, 42, 40, 31, 20, 10, 4, 1, 1,
    1, 1, 3, 8, 16, 26, 35, 38, 38, 35, 26, 16, 8, 3, 1, 1,
    1, 1, 2, 6, 12, 21, 30, 36, 38, 36, 30, 21, 12, 6, 2, 1, 1,
]);
/// Table 49: pulse split of 4-sample partitions.
#[rustfmt::skip]
pub(crate) const SHELL_4_ICDF: [u8; 152] = shell_icdf([
    127, 129,
    49, 157, 50,
    20, 107, 109, 20,
    11, 60, 113, 62, 10,
    7, 36, 84, 87, 36, 6,
    6, 24, 57, 82, 60, 23, 4,
    5, 18, 39, 64, 68, 42, 16, 4,
    6, 14, 29, 47, 61, 52, 30, 14, 3,
    1, 15, 23, 35, 51, 50, 40, 30, 10, 1,
    1, 1, 21, 32, 42, 52, 46, 41, 18, 1, 1,
    1, 6, 16, 27, 36, 42, 42, 36, 27, 16, 6, 1,
    1, 5, 12, 21, 31, 38, 40, 38, 31, 21, 12, 5, 1,
    1, 3, 9, 17, 26, 34, 38, 38, 34, 26, 17, 9, 3, 1,
    1, 3, 7, 14, 22, 29, 34, 36, 34, 29, 22, 14, 7, 3, 1,
    1, 2, 5, 11, 18, 25, 31, 35, 35, 31, 25, 18, 11, 5, 2, 1,
    1, 1, 4, 9, 15, 21, 28, 32, 34, 32, 28, 21, 15, 9, 4, 1, 1,
]);
/// Table 50: pulse split of 2-sample partitions.
#[rustfmt::skip]
pub(crate) const SHELL_2_ICDF: [u8; 152] = shell_icdf([
    128, 128,
    42, 172, 42,
    21, 107, 107, 21,
    12, 60, 112, 61, 11,
    8, 34, 86, 86, 35, 7,
    8, 23, 55, 90, 55, 20, 5,
    5, 15, 38, 72, 72, 36, 15, 3,
    6, 12, 27, 52, 77, 47, 20, 10, 5,
    6, 19, 28, 35, 40, 40, 35, 28, 19, 6,
    4, 14, 22, 31, 37, 40, 37, 31, 22, 14, 4,
    3, 10, 18, 26, 33, 38, 38, 33, 26, 18, 10, 3,
    2, 8, 13, 21, 29, 36, 38, 36, 29, 21, 13, 8, 2,
    1, 5, 10, 17, 25, 32, 38, 38, 32, 25, 17, 10, 5, 1,
    1, 4, 7, 13, 21, 29, 35, 36, 35, 29, 21, 13, 7, 4, 1,
    1, 2, 5, 10, 17, 25, 32, 36, 36, 32, 25, 17, 10, 5, 2, 1,
    1, 2, 4, 7, 13, 21, 28, 34, 36, 34, 28, 21, 13, 7, 4, 2, 1,
]);

/// Table 51: excitation LSBs.
pub(crate) const LSB_ICDF: [u8; 2] = icdf([136, 120]);

/// Table 52: probability of a negative sign, as the first inverse-CDF
/// entry of a two-symbol table (`256 - P(negative)`), indexed by
/// `7 * (offset type + 2 * signal type) + min(pulses in block, 6)`.
#[rustfmt::skip]
pub(crate) const SIGN_ICDF: [u8; 42] = [
    254, 49, 67, 77, 82, 93, 99,
    198, 11, 18, 24, 31, 36, 45,
    255, 46, 66, 78, 87, 94, 104,
    208, 14, 21, 32, 42, 51, 66,
    255, 94, 104, 109, 112, 115, 118,
    248, 53, 69, 80, 88, 95, 102,
];

/// Table 53: quantisation offsets in Q10 (the RFC's Q23 values times 4),
/// by `signal type >> 1` and offset type.
pub(crate) const QUANT_OFFSETS_Q10: [[i32; 2]; 2] = [[100, 240], [32, 100]];

// ---------------------------------------------------------------------
// Resampler. RFC 6716 4.2.9 leaves resampling informative; these are the
// coefficients of the libopus `silk_resampler`, whose output the tests
// compare against.

/// All-pass coefficients of the even output phase of the 2x upsampler.
pub(crate) const RESAMPLER_UP2_HQ_0: [i32; 3] = [1746, 14986, 39083 - 65536];
/// All-pass coefficients of the odd output phase.
pub(crate) const RESAMPLER_UP2_HQ_1: [i32; 3] = [6854, 25769, 55542 - 65536];
/// Half of each of the 12 phases of the 8-tap interpolation filter (the
/// other half is the mirror image of phase `11 - k`).
pub(crate) const RESAMPLER_FRAC_FIR_12: [[i32; 4]; 12] = [
    [189, -600, 617, 30567],
    [117, -159, -1070, 29704],
    [52, 221, -2392, 28276],
    [-4, 529, -3350, 26341],
    [-48, 758, -3956, 23973],
    [-80, 905, -4235, 21254],
    [-99, 972, -4222, 18278],
    [-107, 967, -3957, 15143],
    [-103, 896, -3487, 11950],
    [-91, 773, -2865, 8798],
    [-71, 611, -2143, 5784],
    [-46, 425, -1375, 3000],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letter_tables_are_well_formed() {
        for cb in [&NLSF_CB_NB_MB, &NLSF_CB_WB] {
            assert_eq!(cb.cb1_q8.len(), 32 * cb.order);
            assert_eq!(cb.delta_min_q15.len(), cb.order + 1);
            for v in 0..32 {
                assert_eq!(cb.cb2_select[v].len(), cb.order, "vector {v}");
                assert!(cb.cb2_select[v].iter().all(|&l| (cb.first_letter..cb.first_letter + 8).contains(&l)));
                assert_eq!(cb.pred_select[v].len(), cb.order - 1, "vector {v}");
                assert!(cb.pred_select[v].iter().all(|&l| l == cb.first_pred_letter || l == cb.first_pred_letter + 1));
                // Stage-1 vectors are increasing.
                let row = &cb.cb1_q8[v * cb.order..(v + 1) * cb.order];
                assert!(row.windows(2).all(|w| w[0] < w[1]), "vector {v}");
            }
        }
    }

    #[test]
    fn icdf_tables_match_libopus_spot_values() {
        // A few inverse CDFs as libopus stores them (silk/tables_*.c).
        assert_eq!(TYPE_OFFSET_VAD_ICDF, [232, 158, 10, 0]);
        assert_eq!(TYPE_OFFSET_NO_VAD_ICDF, [230, 0]);
        assert_eq!(GAIN_MSB_ICDF[0], [224, 112, 44, 15, 3, 2, 1, 0]);
        assert_eq!(LBRR_FLAGS_40_ICDF, [203, 150, 0]);
        assert_eq!(LBRR_FLAGS_60_ICDF, [215, 195, 166, 125, 110, 82, 0]);
        assert_eq!(NLSF_INTERP_ICDF, [243, 221, 192, 181, 0]);
        assert_eq!(LTP_PER_INDEX_ICDF, [179, 99, 0]);
        assert_eq!(LSB_ICDF, [120, 0]);
        assert_eq!(&SHELL_16_ICDF[..9], &[130, 0, 200, 58, 0, 231, 130, 26, 0]);
        assert_eq!(shell_offset(1), 0);
        assert_eq!(shell_offset(16), 135);
    }
}
