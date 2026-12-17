//! Constant tables of the CELT layer for the only mode Opus uses
//! (48 kHz, 960-sample frames, 120-sample overlap), from RFC 6716
//! section 4.3 and the reference implementation it normatively includes.

/// Number of energy bands.
pub const NB_EBANDS: usize = 21;
/// Overlap between consecutive MDCT windows, in samples.
pub const OVERLAP: usize = 120;
/// Size of the shortest MDCT (2.5 ms at 48 kHz).
pub const SHORT_MDCT_SIZE: usize = 120;
/// Largest LM (log2 of the number of short MDCTs in a frame).
pub const MAX_LM: usize = 3;
/// Most fine-energy bits a band can get.
pub const MAX_FINE_BITS: i32 = 8;
/// Offsets (in 1/8 bit) used by the allocation and split decisions
/// (RFC 6716 4.3.3 and 4.3.4.3).
pub const FINE_OFFSET: i32 = 21;
pub const QTHETA_OFFSET: i32 = 4;
pub const QTHETA_OFFSET_TWOPHASE: i32 = 16;

/// Band edges in units of 2.5 ms MDCT bins (RFC 6716 Table 55): multiply
/// by 2^LM for longer frames.
pub const EBANDS: [usize; NB_EBANDS + 1] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
];

/// Mean band energies (log2 amplitude) removed before quantisation
/// (`eMeans`, RFC 6716 4.3.2).
pub const E_MEANS: [f32; 25] = [
    6.437500, 6.250000, 5.750000, 5.312500, 5.062500, 4.812500, 4.500000, 4.375000, 4.875000,
    4.687500, 4.562500, 4.437500, 4.875000, 4.625000, 4.312500, 4.500000, 4.375000, 4.625000,
    4.750000, 4.437500, 3.750000, 3.750000, 3.750000, 3.750000, 3.750000,
];

/// Inter-frame prediction coefficients for coarse energy, per LM
/// (RFC 6716 4.3.2.1), as Q15 values.
pub const PRED_COEF: [f32; 4] =
    [29440.0 / 32768.0, 26112.0 / 32768.0, 21248.0 / 32768.0, 16384.0 / 32768.0];
/// Inter-band prediction coefficients for coarse energy, per LM.
pub const BETA_COEF: [f32; 4] =
    [30147.0 / 32768.0, 22282.0 / 32768.0, 12124.0 / 32768.0, 6554.0 / 32768.0];
/// Inter-band prediction coefficient for intra frames.
pub const BETA_INTRA: f32 = 4915.0 / 32768.0;

/// Laplace parameters for coarse energy: per LM, inter/intra, pairs of
/// (probability of zero in 1/256, decay in 1/256) per band
/// (`e_prob_model`, RFC 6716 4.3.2.1).
pub const E_PROB_MODEL: [[[u8; 42]; 2]; 4] = [
    // 120-sample frames.
    [
        [
            72, 127, 65, 129, 66, 128, 65, 128, 64, 128, 62, 128, 64, 128, 64, 128, 92, 78, 92,
            79, 92, 78, 90, 79, 116, 41, 115, 40, 114, 40, 132, 26, 132, 26, 145, 17, 161, 12,
            176, 10, 177, 11,
        ],
        [
            24, 179, 48, 138, 54, 135, 54, 132, 53, 134, 56, 133, 55, 132, 55, 132, 61, 114, 70,
            96, 74, 88, 75, 88, 87, 74, 89, 66, 91, 67, 100, 59, 108, 50, 120, 40, 122, 37, 97,
            43, 78, 50,
        ],
    ],
    // 240-sample frames.
    [
        [
            83, 78, 84, 81, 88, 75, 86, 74, 87, 71, 90, 73, 93, 74, 93, 74, 109, 40, 114, 36,
            117, 34, 117, 34, 143, 17, 145, 18, 146, 19, 162, 12, 165, 10, 178, 7, 189, 6, 190,
            8, 177, 9,
        ],
        [
            23, 178, 54, 115, 63, 102, 66, 98, 69, 99, 74, 89, 71, 91, 73, 91, 78, 89, 86, 80,
            92, 66, 93, 64, 102, 59, 103, 60, 104, 60, 117, 52, 123, 44, 138, 35, 133, 31, 97,
            38, 77, 45,
        ],
    ],
    // 480-sample frames.
    [
        [
            61, 90, 93, 60, 105, 42, 107, 41, 110, 45, 116, 38, 113, 38, 112, 38, 124, 26, 132,
            27, 136, 19, 140, 20, 155, 14, 159, 16, 158, 18, 170, 13, 177, 10, 187, 8, 192, 6,
            175, 9, 159, 10,
        ],
        [
            21, 178, 59, 110, 71, 86, 75, 85, 84, 83, 91, 66, 88, 73, 87, 72, 92, 75, 98, 72,
            105, 58, 107, 54, 115, 52, 114, 55, 112, 56, 129, 51, 132, 40, 150, 33, 140, 29, 98,
            35, 77, 42,
        ],
    ],
    // 960-sample frames.
    [
        [
            42, 121, 96, 66, 108, 43, 111, 40, 117, 44, 123, 32, 120, 36, 119, 33, 127, 33, 134,
            34, 139, 21, 147, 23, 152, 20, 158, 25, 154, 26, 166, 21, 173, 16, 184, 13, 184, 10,
            150, 13, 139, 15,
        ],
        [
            22, 178, 63, 114, 74, 82, 84, 83, 92, 82, 103, 62, 96, 72, 96, 67, 101, 73, 107, 72,
            113, 55, 118, 52, 125, 52, 118, 52, 117, 55, 135, 49, 137, 39, 157, 32, 145, 29, 97,
            33, 77, 40,
        ],
    ],
];

/// Fallback coarse energy coding when few bits remain: {0, -1, 1}.
pub const SMALL_ENERGY_ICDF: [u8; 3] = [2, 1, 0];

/// Static bit allocation per band in 1/32 bit per MDCT bin, 11 quality
/// levels (`band_allocation`, RFC 6716 Table 57).
pub const BAND_ALLOCATION: [[u8; NB_EBANDS]; 11] = [
    [0; NB_EBANDS],
    [90, 80, 75, 69, 63, 56, 49, 40, 34, 29, 20, 18, 10, 0, 0, 0, 0, 0, 0, 0, 0],
    [110, 100, 90, 84, 78, 71, 65, 58, 51, 45, 39, 32, 26, 20, 12, 0, 0, 0, 0, 0, 0],
    [118, 110, 103, 93, 86, 80, 75, 70, 65, 59, 53, 47, 40, 31, 23, 15, 4, 0, 0, 0, 0],
    [126, 119, 112, 104, 95, 89, 83, 78, 72, 66, 60, 54, 47, 39, 32, 25, 17, 12, 1, 0, 0],
    [134, 127, 120, 114, 103, 97, 91, 85, 78, 72, 66, 60, 54, 47, 41, 35, 29, 23, 16, 10, 1],
    [144, 137, 130, 124, 113, 107, 101, 95, 88, 82, 76, 70, 64, 57, 51, 45, 39, 33, 26, 15, 1],
    [152, 145, 138, 132, 123, 117, 111, 105, 98, 92, 86, 80, 74, 67, 61, 55, 49, 43, 36, 20, 1],
    [162, 155, 148, 142, 133, 127, 121, 115, 108, 102, 96, 90, 84, 77, 71, 65, 59, 53, 46, 30, 1],
    [172, 165, 158, 152, 143, 137, 131, 125, 118, 112, 106, 100, 94, 87, 81, 75, 69, 63, 56, 45, 20],
    [200, 200, 200, 200, 200, 200, 200, 200, 198, 193, 188, 183, 178, 173, 168, 163, 158, 153, 148, 129, 104],
];

/// Cost of signalling the intensity-stereo band, in 1/8 bits, indexed by
/// the number of candidate bands (`LOG2_FRAC_TABLE`).
pub const LOG2_FRAC_TABLE: [u8; 24] = [
    0, 8, 13, 16, 19, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 34, 35, 36, 36, 37, 37,
];

/// Post-filter tap set (RFC 6716 4.3.7.1, Table 53).
pub const TAPSET_ICDF: [u8; 3] = [2, 1, 0];
/// Spreading decision (RFC 6716 4.3.4.3, Table 56).
pub const SPREAD_ICDF: [u8; 4] = [25, 23, 2, 0];
/// Allocation trim (RFC 6716 4.3.3, Table 58).
pub const TRIM_ICDF: [u8; 11] = [126, 124, 119, 109, 87, 41, 19, 9, 4, 2, 0];

/// Time-frequency resolution changes per LM, transient flag, tf_select and
/// per-band tf flag (RFC 6716 4.3.4.5, Tables 60-63).
pub const TF_SELECT_TABLE: [[i8; 8]; 4] = [
    [0, -1, 0, -1, 0, -1, 0, -1],
    [0, -1, 0, -2, 1, 0, 1, -1],
    [0, -2, 0, -3, 2, 0, 1, -1],
    [0, -2, 0, -3, 3, 0, 1, -1],
];

/// Pre-emphasis coefficient (the decoder applies the inverse filter).
pub const PREEMPH: f32 = 0.850_006_1;

/// Post-filter tap gains for the three tap sets (RFC 6716 4.3.7.1).
pub const COMB_GAINS: [[f32; 3]; 3] = [
    [0.306_640_625, 0.217_041_015_6, 0.129_638_671_9],
    [0.463_867_187_5, 0.268_066_406_2, 0.0],
    [0.799_804_687_5, 0.100_097_656_2, 0.0],
];
/// Smallest post-filter period.
pub const COMBFILTER_MINPERIOD: usize = 15;

/// The 120-sample rising half of the low-overlap window
/// (RFC 6716 4.3.7): `sin(pi/2 * sin^2(pi/2 * (i + 1/2) / 120))`.
pub fn window() -> [f32; OVERLAP] {
    let mut w = [0f32; OVERLAP];
    for (i, v) in w.iter_mut().enumerate() {
        let s = (0.5 * std::f64::consts::PI * (i as f64 + 0.5) / OVERLAP as f64).sin();
        *v = (0.5 * std::f64::consts::PI * s * s).sin() as f32;
    }
    w
}
