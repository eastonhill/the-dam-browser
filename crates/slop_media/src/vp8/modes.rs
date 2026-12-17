//! Macroblock headers: segment, skip flag, prediction modes, reference frame
//! and motion vectors (RFC 6386 sections 10, 11, 16, 17 and 19.3).
//!
//! Motion vectors are kept in quarter pixels of luma, as they are coded.
//! Where the RFC's prose and libvpx (the reference implementation that real
//! streams are made with) could be read differently, this follows libvpx.

use slop_image::vp8::{BMODE_TREE, BoolDecoder, DC_PRED, H_PRED, KF_BMODE_PROBS, TM_PRED, V_PRED};

/// The reference frames (section 9.7). The index is the one coded in the
/// stream and used by the loop filter deltas.
pub const INTRA_FRAME: usize = 0;
pub const LAST_FRAME: usize = 1;
pub const GOLDEN_FRAME: usize = 2;
pub const ALTREF_FRAME: usize = 3;

/// A motion vector in quarter pixels; `row` is vertical, `col` horizontal.
/// Positive values point down and right.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub row: i32,
    pub col: i32,
}

impl Mv {
    pub const ZERO: Mv = Mv { row: 0, col: 0 };

    fn is_zero(self) -> bool {
        self == Mv::ZERO
    }
}

/// How a macroblock is predicted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MbMode {
    /// 16x16 intra prediction; the mode is one of slop_image's `DC_PRED`,
    /// `V_PRED`, `H_PRED`, `TM_PRED`.
    Intra16(u8),
    /// Sixteen 4x4 intra predictions (`B_PRED`).
    BPred,
    /// Inter prediction with no motion (`ZEROMV`).
    Zero,
    /// The nearest neighbouring motion vector (`NEARESTMV`).
    Nearest,
    /// The next nearest (`NEARMV`).
    Near,
    /// A coded vector, relative to the best neighbouring one (`NEWMV`).
    New,
    /// A vector per 4x4 block (`SPLITMV`, section 17.3).
    Split,
}

impl MbMode {
    /// Whether the macroblock has a Y2 (second order luma DC) block: all but
    /// `B_PRED` and `SPLITMV` (section 13).
    pub fn has_y2(self) -> bool {
        !matches!(self, MbMode::BPred | MbMode::Split)
    }

    /// The `mode_lf_delta` that applies (section 9.6): 0 for `B_PRED`, 1 for
    /// `ZEROMV`, 2 for the other whole-macroblock vectors, 3 for `SPLITMV`;
    /// none for the 16x16 intra modes.
    pub fn lf_delta_index(self) -> Option<usize> {
        match self {
            MbMode::Intra16(_) => None,
            MbMode::BPred => Some(0),
            MbMode::Zero => Some(1),
            MbMode::Nearest | MbMode::Near | MbMode::New => Some(2),
            MbMode::Split => Some(3),
        }
    }
}

/// Everything decoded from one macroblock header.
#[derive(Clone, Copy, Debug)]
pub struct MbInfo {
    pub mode: MbMode,
    /// One of the `*_FRAME` constants.
    pub ref_frame: usize,
    /// The macroblock's vector: for `SPLITMV` that of the last block, for
    /// intra macroblocks zero (both are what neighbours see, section 16.3).
    pub mv: Mv,
    /// The vector of each 4x4 luma block in raster order; all equal to `mv`
    /// unless the mode is `SPLITMV`.
    pub mvs: [Mv; 16],
    /// Chroma intra mode (intra macroblocks only).
    pub uv_mode: u8,
    /// 4x4 intra modes (`B_PRED` only).
    pub bmodes: [u8; 16],
    pub segment: u8,
    /// The `mb_skip_coeff` flag: no residual data follows.
    pub skip: bool,
    /// Whether any block (Y2 included) had coefficient tokens.
    pub has_coeffs: bool,
}

impl MbInfo {
    /// What lies outside the frame for the purposes of motion vector
    /// prediction: an intra macroblock with no motion (section 16.3).
    pub const OUTSIDE: MbInfo = MbInfo {
        mode: MbMode::Intra16(DC_PRED),
        ref_frame: INTRA_FRAME,
        mv: Mv::ZERO,
        mvs: [Mv::ZERO; 16],
        uv_mode: DC_PRED,
        bmodes: [0; 16],
        segment: 0,
        skip: false,
        has_coeffs: false,
    };
}

/// `B_PRED` in the 16x16 mode trees (a value no 16x16 mode uses).
pub const B_PRED: u8 = 4;

/// Section 11.2, `kf_ymode_tree` and `kf_ymode_prob`.
const KF_YMODE_TREE: [i8; 8] = [
    -(B_PRED as i8),
    2,
    4,
    6,
    -(DC_PRED as i8),
    -(V_PRED as i8),
    -(H_PRED as i8),
    -(TM_PRED as i8),
];
const KF_YMODE_PROBS: [u8; 4] = [145, 156, 163, 128];
/// Section 16.1, `ymode_tree` (inter frames).
pub const YMODE_TREE: [i8; 8] = [
    -(DC_PRED as i8),
    2,
    4,
    6,
    -(V_PRED as i8),
    -(H_PRED as i8),
    -(TM_PRED as i8),
    -(B_PRED as i8),
];
/// Section 11.2, `uv_mode_tree`, shared by key and inter frames.
pub const UV_MODE_TREE: [i8; 6] = [
    -(DC_PRED as i8),
    2,
    -(V_PRED as i8),
    4,
    -(H_PRED as i8),
    -(TM_PRED as i8),
];
const KF_UV_MODE_PROBS: [u8; 3] = [142, 114, 183];
/// Section 16.2, `B_mode_prob`: 4x4 intra modes in inter frames have fixed
/// probabilities, with no contexts.
pub const B_MODE_PROBS: [u8; 9] = [120, 90, 79, 133, 87, 85, 80, 111, 151];

/// Section 16.1, the defaults of the updatable intra mode probabilities.
pub const DEFAULT_YMODE_PROBS: [u8; 4] = [112, 86, 140, 37];
pub const DEFAULT_UV_MODE_PROBS: [u8; 3] = [162, 101, 204];

/// Section 16.3, `vp8_mode_contexts[6][4]`: the probabilities of the
/// `mv_ref_tree` branches, chosen by the neighbour counts.
const MODE_CONTEXTS: [[u8; 4]; 6] = [
    [7, 1, 1, 143],
    [14, 18, 14, 107],
    [135, 64, 57, 68],
    [60, 56, 128, 65],
    [159, 134, 128, 34],
    [234, 188, 128, 28],
];

/// Section 17.2, motion vector probability layout: `is_short`, `sign`, the
/// seven `short` tree probabilities, then the ten `long` bit probabilities.
pub const MV_PROB_COUNT: usize = 19;
const MVP_IS_SHORT: usize = 0;
const MVP_SIGN: usize = 1;
const MVP_SHORT: usize = 2;
const MVP_BITS: usize = 9;
const MV_LONG_BITS: usize = 10;

/// Section 17.2, `default_mv_context`: rows, then columns.
pub const DEFAULT_MV_PROBS: [[u8; MV_PROB_COUNT]; 2] = [
    [
        162, 128, 225, 146, 172, 147, 214, 39, 156, 128, 129, 132, 75, 145, 178, 206, 239, 254, 254,
    ],
    [
        164, 128, 204, 170, 119, 235, 140, 230, 228, 128, 130, 130, 74, 148, 180, 203, 236, 254,
        254,
    ],
];

/// Section 17.2, `vp8_mv_update_probs`.
pub const MV_UPDATE_PROBS: [[u8; MV_PROB_COUNT]; 2] = [
    [
        237, 246, 253, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 250, 250, 252, 254,
        254,
    ],
    [
        231, 243, 245, 253, 254, 254, 254, 254, 254, 254, 254, 254, 254, 254, 251, 251, 254, 254,
        254,
    ],
];

/// Section 17.2, `small_mvtree`: magnitudes 0-7.
pub const SMALL_MV_TREE: [i8; 14] = [2, 8, 4, 6, -0, -1, -2, -3, 10, 12, -4, -5, -6, -7];

/// Section 17.3, `mbsplits`: which partition each 4x4 block belongs to, for
/// the four ways of splitting (16x8, 8x16, 8x8, 4x4).
pub const MB_SPLITS: [[u8; 16]; 4] = [
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
    [0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1, 1],
    [0, 0, 1, 1, 0, 0, 1, 1, 2, 2, 3, 3, 2, 2, 3, 3],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
];
pub const MB_SPLIT_COUNT: [usize; 4] = [2, 2, 4, 16];
/// Section 17.3, `mbsplit_probs` for `mbsplit_tree`.
pub const MB_SPLIT_PROBS: [u8; 3] = [110, 111, 150];

/// Section 17.3, `sub_mv_ref_prob[5][3]`, indexed by [`sub_mv_context`].
pub const SUB_MV_REF_PROBS: [[u8; 3]; 5] = [
    [147, 136, 18],
    [106, 145, 1],
    [179, 121, 1],
    [223, 1, 34],
    [208, 1, 1],
];

/// Section 17.3: the context of a split vector from the vectors of the
/// blocks to its left and above.
pub fn sub_mv_context(left: Mv, above: Mv) -> usize {
    match (left == above, left.is_zero(), above.is_zero()) {
        (true, true, _) => 4,      // both zero
        (true, false, _) => 3,     // equal
        (false, _, true) => 2,     // above zero
        (false, true, false) => 1, // left zero
        _ => 0,
    }
}

/// The probabilities a macroblock header is read with, from the frame
/// header.
pub struct HeaderProbs<'a> {
    /// `prob_last` and `prob_gf` (inter frames).
    pub last: u8,
    pub golden: u8,
    pub ymode: &'a [u8; 4],
    pub uv_mode: &'a [u8; 3],
    pub mv: &'a [[u8; MV_PROB_COUNT]; 2],
    /// `ref_frame_sign_bias`, indexed by reference frame.
    pub sign_bias: [bool; 4],
}

/// Where a macroblock is, and the headers decoded so far this frame (in
/// raster order: everything above and to the left is there).
pub struct Neighbourhood<'a> {
    pub infos: &'a [MbInfo],
    pub mb_w: usize,
    pub mb_h: usize,
    pub mb_x: usize,
    pub mb_y: usize,
}

impl Neighbourhood<'_> {
    fn above(&self) -> &MbInfo {
        if self.mb_y > 0 {
            &self.infos[(self.mb_y - 1) * self.mb_w + self.mb_x]
        } else {
            &MbInfo::OUTSIDE
        }
    }

    fn left(&self) -> &MbInfo {
        if self.mb_x > 0 {
            &self.infos[self.mb_y * self.mb_w + self.mb_x - 1]
        } else {
            &MbInfo::OUTSIDE
        }
    }

    fn above_left(&self) -> &MbInfo {
        if self.mb_x > 0 && self.mb_y > 0 {
            &self.infos[(self.mb_y - 1) * self.mb_w + self.mb_x - 1]
        } else {
            &MbInfo::OUTSIDE
        }
    }

    /// Clamp a vector so that the macroblock it moves lies at most 16
    /// pixels beyond the frame's (macroblock-aligned) edges (libvpx
    /// `vp8_clamp_mv2`; section 16.3 `clamp_mv`).
    pub fn clamp(&self, mv: Mv) -> Mv {
        let (x, y) = (self.mb_x as i32 * 64, self.mb_y as i32 * 64);
        let right = (self.mb_w as i32 - 1) * 64 - x;
        let bottom = (self.mb_h as i32 - 1) * 64 - y;
        Mv {
            row: mv.row.clamp(-y - 64, bottom + 64),
            col: mv.col.clamp(-x - 64, right + 64),
        }
    }
}

/// The candidate vectors from the neighbours (section 16.3,
/// `vp8_find_near_mvs`), before clamping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NearMvs {
    pub best: Mv,
    pub nearest: Mv,
    pub near: Mv,
    /// Weights of zero/intra, nearest, near and split neighbours; they pick
    /// the `mv_ref_tree` probabilities.
    pub counts: [usize; 4],
}

impl NearMvs {
    /// The `mv_ref_tree` probabilities (section 16.3, `vp8_mv_ref_probs`).
    pub fn probs(&self) -> [u8; 4] {
        [
            MODE_CONTEXTS[self.counts[0]][0],
            MODE_CONTEXTS[self.counts[1]][1],
            MODE_CONTEXTS[self.counts[2]][2],
            MODE_CONTEXTS[self.counts[3]][3],
        ]
    }
}

/// Section 16.3: survey the macroblocks above, left and above-left. Each
/// distinct non-zero vector becomes a candidate, weighted 2, 2 and 1; zero
/// vectors and intra neighbours count for "zero". A neighbour whose
/// reference frame has the other sign bias has its vector negated.
pub fn find_near_mvs(n: &Neighbourhood, ref_frame: usize, sign_bias: [bool; 4]) -> NearMvs {
    let mut mvs = [Mv::ZERO; 4];
    let mut counts = [0usize; 4];
    let mut last = 0; // index of the last candidate in mvs
    let neighbours = [(n.above(), 2), (n.left(), 2), (n.above_left(), 1)];
    for (i, &(mb, weight)) in neighbours.iter().enumerate() {
        if mb.ref_frame == INTRA_FRAME {
            continue;
        }
        if mb.mv.is_zero() {
            counts[0] += weight;
            continue;
        }
        let mut mv = mb.mv;
        if sign_bias[mb.ref_frame] != sign_bias[ref_frame] {
            mv = Mv {
                row: -mv.row,
                col: -mv.col,
            };
        }
        // The first candidate is always new; later ones merge with the
        // previous candidate when equal.
        if i == 0 || mv != mvs[last] {
            last += 1;
            mvs[last] = mv;
        }
        counts[last] += weight;
    }
    // A third distinct candidate equal to the nearest strengthens it.
    if counts[3] > 0 && mvs[3] == mvs[1] {
        counts[1] += 1;
    }
    let is_split = |mb: &MbInfo| usize::from(mb.mode == MbMode::Split);
    counts[3] = (is_split(n.above()) + is_split(n.left())) * 2 + is_split(n.above_left());
    if counts[2] > counts[1] {
        counts.swap(1, 2);
        mvs.swap(1, 2);
    }
    if counts[1] >= counts[0] {
        mvs[0] = mvs[1];
    }
    NearMvs {
        best: mvs[0],
        nearest: mvs[1],
        near: mvs[2],
        counts,
    }
}

/// Section 17.2: one motion vector component.
fn read_mv_component(br: &mut BoolDecoder, p: &[u8; MV_PROB_COUNT]) -> i32 {
    let a = if br.bit(p[MVP_IS_SHORT]) {
        // Long form: bits 0-2, then 9 down to 4, then bit 3, which is
        // implicit (set) when nothing above it is.
        let mut a = 0i32;
        for i in 0..3 {
            a += i32::from(br.bit(p[MVP_BITS + i])) << i;
        }
        for i in (4..MV_LONG_BITS).rev() {
            a += i32::from(br.bit(p[MVP_BITS + i])) << i;
        }
        if a & !15 == 0 || br.bit(p[MVP_BITS + 3]) {
            a += 8;
        }
        a
    } else {
        br.tree(&SMALL_MV_TREE, &p[MVP_SHORT..MVP_SHORT + 7]) as i32
    };
    if a != 0 && br.bit(p[MVP_SIGN]) { -a } else { a }
}

/// Section 17.2: a motion vector, row first.
pub fn read_mv(br: &mut BoolDecoder, probs: &[[u8; MV_PROB_COUNT]; 2]) -> Mv {
    let row = read_mv_component(br, &probs[0]);
    let col = read_mv_component(br, &probs[1]);
    Mv { row, col }
}

/// The segment id tree (section 9.3, `mb_segment_tree`).
pub fn read_segment(br: &mut BoolDecoder, probs: &[u8; 3]) -> u8 {
    if !br.bit(probs[0]) {
        u8::from(br.bit(probs[1]))
    } else {
        2 + u8::from(br.bit(probs[2]))
    }
}

/// Key frame modes (section 11): contextual 4x4 modes. `above` holds the
/// 4x4 modes along the bottom of the macroblock above, `left` those along
/// the right of the macroblock to the left; both are updated.
pub fn read_kf_modes(br: &mut BoolDecoder, above: &mut [u8], left: &mut [u8; 4], mb: &mut MbInfo) {
    let ymode = br.tree(&KF_YMODE_TREE, &KF_YMODE_PROBS) as u8;
    if ymode == B_PRED {
        mb.mode = MbMode::BPred;
        for (y, l) in left.iter_mut().enumerate() {
            for x in 0..4 {
                let probs = &KF_BMODE_PROBS[usize::from(above[x])][usize::from(*l)];
                let mode = br.tree(&BMODE_TREE, probs) as u8;
                mb.bmodes[y * 4 + x] = mode;
                above[x] = mode;
                *l = mode;
            }
        }
    } else {
        // The 16x16 modes share numbers with the 4x4 modes they imply for
        // the contexts.
        mb.mode = MbMode::Intra16(ymode);
        above[..4].fill(ymode);
        left.fill(ymode);
    }
    mb.uv_mode = br.tree(&UV_MODE_TREE, &KF_UV_MODE_PROBS) as u8;
    mb.ref_frame = INTRA_FRAME;
    mb.mv = Mv::ZERO;
    mb.mvs = [Mv::ZERO; 16];
}

/// An intra macroblock in an inter frame (section 16.1).
pub fn read_intra_modes(br: &mut BoolDecoder, probs: &HeaderProbs, mb: &mut MbInfo) {
    let ymode = br.tree(&YMODE_TREE, probs.ymode) as u8;
    if ymode == B_PRED {
        mb.mode = MbMode::BPred;
        for m in &mut mb.bmodes {
            *m = br.tree(&BMODE_TREE, &B_MODE_PROBS) as u8;
        }
    } else {
        mb.mode = MbMode::Intra16(ymode);
    }
    mb.uv_mode = br.tree(&UV_MODE_TREE, probs.uv_mode) as u8;
    mb.ref_frame = INTRA_FRAME;
    mb.mv = Mv::ZERO;
    mb.mvs = [Mv::ZERO; 16];
}

/// An inter macroblock (sections 16.3 and 17): its reference frame, mode
/// and vectors. Called after the `is_inter_mb` flag.
pub fn read_inter_modes(
    br: &mut BoolDecoder,
    probs: &HeaderProbs,
    n: &Neighbourhood,
    mb: &mut MbInfo,
) {
    mb.ref_frame = if br.bit(probs.last) {
        if br.bit(probs.golden) {
            ALTREF_FRAME
        } else {
            GOLDEN_FRAME
        }
    } else {
        LAST_FRAME
    };
    let near = find_near_mvs(n, mb.ref_frame, probs.sign_bias);
    let p = near.probs();
    // mv_ref_tree: ZERO, NEAREST, NEAR, then NEW or SPLIT.
    let (mode, mv) = if !br.bit(p[0]) {
        (MbMode::Zero, Mv::ZERO)
    } else if !br.bit(p[1]) {
        (MbMode::Nearest, n.clamp(near.nearest))
    } else if !br.bit(p[2]) {
        (MbMode::Near, n.clamp(near.near))
    } else {
        let best = n.clamp(near.best);
        if !br.bit(p[3]) {
            let d = read_mv(br, probs.mv);
            (
                MbMode::New,
                Mv {
                    row: best.row + d.row,
                    col: best.col + d.col,
                },
            )
        } else {
            read_split_mvs(br, probs, n, best, mb);
            mb.mode = MbMode::Split;
            mb.mv = mb.mvs[15];
            return;
        }
    };
    mb.mode = mode;
    mb.mv = mv;
    mb.mvs = [mv; 16];
}

/// Section 17.3: the split, then one vector per partition, each coded
/// relative to the blocks left of and above its first block (in this or
/// the neighbouring macroblock).
fn read_split_mvs(
    br: &mut BoolDecoder,
    probs: &HeaderProbs,
    n: &Neighbourhood,
    best: Mv,
    mb: &mut MbInfo,
) {
    // mbsplit_tree: 4x4 (16 parts), 8x8 (4), then 16x8 or 8x16 (2).
    let split = if !br.bit(MB_SPLIT_PROBS[0]) {
        3
    } else if !br.bit(MB_SPLIT_PROBS[1]) {
        2
    } else {
        usize::from(br.bit(MB_SPLIT_PROBS[2]))
    };
    let (left_mb, above_mb) = (n.left(), n.above());
    let mut mvs = [Mv::ZERO; 16];
    for part in 0..MB_SPLIT_COUNT[split] {
        let Some(k) = MB_SPLITS[split]
            .iter()
            .position(|&p| usize::from(p) == part)
        else {
            continue;
        };
        let left = if k & 3 != 0 {
            mvs[k - 1]
        } else {
            left_mb.mvs[k + 3]
        };
        let above = if k >= 4 {
            mvs[k - 4]
        } else {
            above_mb.mvs[k + 12]
        };
        let p = &SUB_MV_REF_PROBS[sub_mv_context(left, above)];
        // sub_mv_ref_tree: LEFT4X4, ABOVE4X4, ZERO4X4, NEW4X4.
        let mv = if !br.bit(p[0]) {
            left
        } else if !br.bit(p[1]) {
            above
        } else if !br.bit(p[2]) {
            Mv::ZERO
        } else {
            let d = read_mv(br, probs.mv);
            Mv {
                row: best.row + d.row,
                col: best.col + d.col,
            }
        };
        for (b, &p) in MB_SPLITS[split].iter().enumerate() {
            if usize::from(p) == part {
                mvs[b] = mv;
            }
        }
    }
    mb.mvs = mvs;
}
