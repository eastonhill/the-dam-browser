//! Motion vector prediction: the specification's motion vector prediction
//! processes (`find_mv_refs`, `find_best_ref_mvs`, `append_sub8x8_mvs`,
//! called from `inter_block_mode_info` in section 6.4).
//!
//! Every inter block builds, for each of its reference frames, a list of
//! up to two candidate motion vectors from the blocks around it in this
//! frame and from the co-located block of the previous frame. The first
//! entry is NEARESTMV, the second NEARMV, and NEWMV is coded as a
//! difference from NEARESTMV. The two nearest neighbours also give the
//! context for reading the inter mode.
//!
//! Motion vectors are in eighth-pel units of the luma plane.

use super::decode::{ModeInfo, BLOCK_8X8, NUM_8X8_H, NUM_8X8_W};
use super::probs::INTRA_FRAME;
use super::tables::{NEARESTMV, NEARMV, NEWMV, ZEROMV};

/// A motion vector (row, column) in eighth-pel luma units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mv {
    pub(crate) row: i16,
    pub(crate) col: i16,
}

impl Mv {
    pub(crate) const ZERO: Mv = Mv { row: 0, col: 0 };

    fn negated(self) -> Mv {
        Mv { row: self.row.wrapping_neg(), col: self.col.wrapping_neg() }
    }

    /// `use_mv_hp`: high precision is only allowed for small vectors
    /// (both components below COMPANDED_MVREF_THRESH = 8 whole pixels).
    pub(crate) fn allows_hp(self) -> bool {
        (i32::from(self.row).abs() >> 3) < 8 && (i32::from(self.col).abs() >> 3) < 8
    }

    /// `lower_mv_precision`: without high precision, odd (eighth-pel)
    /// components move one step toward zero.
    pub(crate) fn lower_precision(self, allow_hp: bool) -> Mv {
        if allow_hp && self.allows_hp() {
            return self;
        }
        let fix = |v: i16| if v & 1 != 0 { if v > 0 { v - 1 } else { v + 1 } } else { v };
        Mv { row: fix(self.row), col: fix(self.col) }
    }
}

/// The motion information of one 8x8 unit kept for the next frame
/// (`PrevMvs` and `PrevRefFrames`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PrevMv {
    pub(crate) ref_frame: [i8; 2],
    pub(crate) mv: [Mv; 2],
}

impl PrevMv {
    pub(crate) fn of(m: &ModeInfo) -> PrevMv {
        PrevMv { ref_frame: m.ref_frame, mv: m.mv[3] }
    }
}

/// `mv_ref_blocks`: the neighbours searched for each block size, as
/// (row, column) offsets in 8x8 units from the block's top-left unit.
const MV_REF_BLOCKS: [[(i8, i8); 8]; 13] = [
    [(-1, 0), (0, -1), (-1, -1), (-2, 0), (0, -2), (-2, -1), (-1, -2), (-2, -2)],
    [(-1, 0), (0, -1), (-1, -1), (-2, 0), (0, -2), (-2, -1), (-1, -2), (-2, -2)],
    [(-1, 0), (0, -1), (-1, -1), (-2, 0), (0, -2), (-2, -1), (-1, -2), (-2, -2)],
    [(-1, 0), (0, -1), (-1, -1), (-2, 0), (0, -2), (-2, -1), (-1, -2), (-2, -2)],
    [(0, -1), (-1, 0), (1, -1), (-1, -1), (0, -2), (-2, 0), (-2, -1), (-1, -2)],
    [(-1, 0), (0, -1), (-1, 1), (-1, -1), (-2, 0), (0, -2), (-1, -2), (-2, -1)],
    [(-1, 0), (0, -1), (-1, 1), (1, -1), (-1, -1), (-3, 0), (0, -3), (-3, -3)],
    [(0, -1), (-1, 0), (2, -1), (-1, -1), (-1, 1), (0, -3), (-3, 0), (-3, -3)],
    [(-1, 0), (0, -1), (-1, 2), (-1, -1), (1, -1), (-3, 0), (0, -3), (-3, -3)],
    [(-1, 1), (1, -1), (-1, 2), (2, -1), (-1, -1), (-3, 0), (0, -3), (-3, -3)],
    [(0, -1), (-1, 0), (4, -1), (-1, 2), (-1, -1), (0, -3), (-3, 0), (2, -1)],
    [(-1, 0), (0, -1), (-1, 4), (2, -1), (-1, -1), (-3, 0), (0, -3), (-1, 2)],
    [(-1, 3), (3, -1), (-1, 4), (4, -1), (-1, -1), (-1, 0), (0, -1), (-1, 6)],
];

/// `mode_2_counter`: weight of a neighbour's mode in the inter mode
/// context (9 for intra, 0 for NEARESTMV/NEARMV, 3 for ZEROMV, 1 for NEWMV).
fn mode_2_counter(mode: u8) -> usize {
    match mode {
        NEARESTMV | NEARMV => 0,
        ZEROMV => 3,
        NEWMV => 1,
        _ => 9,
    }
}

/// `counter_to_context`: maps the summed weights of the two nearest
/// neighbours to one of the seven inter mode contexts. Impossible sums
/// (INVALID_CASE) are mapped to context 0 so that corrupt data cannot index
/// out of bounds.
const COUNTER_TO_CONTEXT: [u8; 19] = [2, 3, 4, 1, 3, 0, 0, 0, 0, 5, 5, 0, 5, 0, 0, 0, 0, 0, 6];

/// `idx_n_column_to_subblock`: which 4x4 sub-block of a sub-8x8 neighbour
/// lies next to sub-block `block` of the current block, for the neighbour
/// to the left (column 0) or above (column 1).
const IDX_N_COLUMN_TO_SUBBLOCK: [[usize; 2]; 4] = [[1, 2], [1, 3], [3, 2], [3, 3]];

/// Motion vector clamping margin for candidates (MV_BORDER: 16 pixels in
/// eighth-pel units).
const MV_BORDER: i32 = 16 << 3;

/// What the candidate search needs to know about the frame.
pub(crate) struct MvRefContext<'a> {
    /// Mode info of the frame being decoded (row major, `mi_cols` wide).
    pub(crate) mi: &'a [ModeInfo],
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    /// Columns of the current tile, `[start, end)`.
    pub(crate) tile_start: usize,
    pub(crate) tile_end: usize,
    /// The previous frame's motion vectors when `UsePrevFrameMvs` holds.
    pub(crate) prev: Option<&'a [PrevMv]>,
    /// `ref_frame_sign_bias`, indexed by reference frame.
    pub(crate) sign_bias: [bool; 4],
}

impl MvRefContext<'_> {
    /// The neighbour at offset `(dr, dc)` from unit `(r, c)` if it lies in
    /// the frame and, horizontally, in the current tile (`is_inside`).
    fn neighbour(&self, r: usize, c: usize, (dr, dc): (i8, i8)) -> Option<&ModeInfo> {
        let nr = r as isize + isize::from(dr);
        let nc = c as isize + isize::from(dc);
        if nr < 0 || nr >= self.mi_rows as isize || nc < self.tile_start as isize || nc >= self.tile_end as isize {
            return None;
        }
        self.mi.get(nr as usize * self.mi_cols + nc as usize)
    }

    /// The inter mode context of a block (`ModeContext`), from the modes
    /// of its two nearest neighbours.
    pub(crate) fn mode_context(&self, r: usize, c: usize, bsize: u8) -> usize {
        let mut counter = 0;
        for &pos in &MV_REF_BLOCKS[usize::from(bsize)][..2] {
            if let Some(m) = self.neighbour(r, c, pos) {
                counter += mode_2_counter(m.mode());
            }
        }
        usize::from(COUNTER_TO_CONTEXT[counter.min(18)])
    }

    /// `find_mv_refs` for `ref_frame`: the candidate list of the block at
    /// unit `(r, c)`, or of its sub-block `block` (0..3) when `block` is
    /// given, clamped with `clamp_mv_ref`. Missing entries are zero.
    pub(crate) fn find_mv_refs(&self, r: usize, c: usize, bsize: u8, ref_frame: i8, block: Option<usize>) -> [Mv; 2] {
        let mut list = [Mv::ZERO; 2];
        let mut count = 0usize;
        // ADD_MV_REF_LIST: returns true when the list is full.
        let mut add = |mv: Mv, list: &mut [Mv; 2]| -> bool {
            if count == 0 {
                list[0] = mv;
                count = 1;
                false
            } else if mv != list[0] {
                list[1] = mv;
                true
            } else {
                false
            }
        };
        let search = &MV_REF_BLOCKS[usize::from(bsize)];
        let bias = |f: i8| self.sign_bias[(f.max(0) as usize) & 3];
        // A candidate from another reference, negated when that reference
        // lies on the other side in time (`scale_mv`).
        let scaled = |m: &ModeInfo, which: usize| -> Mv {
            let mv = m.mv[3][which];
            if bias(m.ref_frame[which]) != bias(ref_frame) {
                mv.negated()
            } else {
                mv
            }
        };
        let prev = self.prev.and_then(|p| p.get(r * self.mi_cols + c));
        let mut found_any = false;
        'done: {
            // The two nearest neighbours, using the adjacent sub-block of a
            // sub-8x8 neighbour when predicting a sub-block.
            for (i, &pos) in search.iter().enumerate() {
                let Some(m) = self.neighbour(r, c, pos) else { continue };
                found_any = true;
                let sub_mv = |which: usize| -> Mv {
                    match block {
                        Some(b) if i < 2 && m.sb_size < BLOCK_8X8 => {
                            m.mv[IDX_N_COLUMN_TO_SUBBLOCK[b][usize::from(pos.1 == 0)]][which]
                        }
                        _ => m.mv[3][which],
                    }
                };
                if m.ref_frame[0] == ref_frame {
                    if add(sub_mv(0), &mut list) {
                        break 'done;
                    }
                } else if m.ref_frame[1] == ref_frame && add(sub_mv(1), &mut list) {
                    break 'done;
                }
            }
            // The co-located block of the previous frame.
            if let Some(p) = prev {
                if p.ref_frame[0] == ref_frame {
                    if add(p.mv[0], &mut list) {
                        break 'done;
                    }
                } else if p.ref_frame[1] == ref_frame && add(p.mv[1], &mut list) {
                    break 'done;
                }
            }
            // Neighbours that use other references.
            if found_any {
                for &pos in search.iter() {
                    let Some(m) = self.neighbour(r, c, pos) else { continue };
                    if m.ref_frame[0] <= INTRA_FRAME {
                        continue;
                    }
                    if m.ref_frame[0] != ref_frame && add(scaled(m, 0), &mut list) {
                        break 'done;
                    }
                    if m.ref_frame[1] > INTRA_FRAME
                        && m.ref_frame[1] != ref_frame
                        && m.mv[3][1] != m.mv[3][0]
                        && add(scaled(m, 1), &mut list)
                    {
                        break 'done;
                    }
                }
            }
            // The previous frame's vectors for other references.
            if let Some(p) = prev {
                if p.ref_frame[0] != ref_frame && p.ref_frame[0] > INTRA_FRAME {
                    let mv = if bias(p.ref_frame[0]) != bias(ref_frame) { p.mv[0].negated() } else { p.mv[0] };
                    if add(mv, &mut list) {
                        break 'done;
                    }
                }
                if p.ref_frame[1] > INTRA_FRAME && p.ref_frame[1] != ref_frame && p.mv[1] != p.mv[0] {
                    let mv = if bias(p.ref_frame[1]) != bias(ref_frame) { p.mv[1].negated() } else { p.mv[1] };
                    add(mv, &mut list);
                }
            }
        }
        // clamp_mv_ref: keep candidates within 16 pixels of the frame.
        let bw = i32::from(NUM_8X8_W[usize::from(bsize)]);
        let bh = i32::from(NUM_8X8_H[usize::from(bsize)]);
        let (r, c) = (r as i32, c as i32);
        let (rows, cols) = (self.mi_rows as i32, self.mi_cols as i32);
        let left = -(c * 64) - MV_BORDER;
        let right = (cols - bw - c) * 64 + MV_BORDER;
        let top = -(r * 64) - MV_BORDER;
        let bottom = (rows - bh - r) * 64 + MV_BORDER;
        for mv in list.iter_mut() {
            mv.col = clamp_i16(mv.col, left, right);
            mv.row = clamp_i16(mv.row, top, bottom);
        }
        list
    }

    /// `append_sub8x8_mvs` for sub-block `block` of a sub-8x8 block: its
    /// (NEARESTMV, NEARMV) pair for reference `ref_list`, given the vectors
    /// already chosen for the earlier sub-blocks in `bmi`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sub8x8_mvs(
        &self,
        r: usize,
        c: usize,
        bsize: u8,
        ref_frame: i8,
        ref_list: usize,
        block: usize,
        bmi: &[[Mv; 2]; 4],
    ) -> (Mv, Mv) {
        let list = self.find_mv_refs(r, c, bsize, ref_frame, Some(block));
        let first_different = |nearest: Mv, candidates: &[Mv]| candidates.iter().copied().find(|&m| m != nearest).unwrap_or(Mv::ZERO);
        match block {
            0 => (list[0], list[1]),
            1 | 2 => {
                let nearest = bmi[0][ref_list];
                (nearest, first_different(nearest, &list))
            }
            _ => {
                let nearest = bmi[2][ref_list];
                let candidates = [bmi[1][ref_list], bmi[0][ref_list], list[0], list[1]];
                (nearest, first_different(nearest, &candidates))
            }
        }
    }
}

/// `Clip3`-style clamp with the reference decoder's order of tests, which
/// matters when a block larger than a tiny frame makes `lo > hi`. `lo` is
/// always negative and `hi` at least -320, so the result fits.
pub(crate) fn clamp_i16(v: i16, lo: i32, hi: i32) -> i16 {
    let v = i32::from(v);
    (if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }) as i16
}

#[cfg(test)]
mod tests {
    use super::super::probs::{GOLDEN_FRAME, LAST_FRAME, NONE_FRAME};
    use super::*;

    fn inter(bsize: u8, ref_frame: i8, mv: Mv, mode: u8) -> ModeInfo {
        ModeInfo {
            sb_size: bsize,
            is_inter: true,
            ref_frame: [ref_frame, NONE_FRAME],
            mv: [[mv, Mv::ZERO]; 4],
            sub_modes: [mode; 4],
            ..Default::default()
        }
    }

    fn ctx<'a>(mi: &'a [ModeInfo], cols: usize, rows: usize, prev: Option<&'a [PrevMv]>) -> MvRefContext<'a> {
        MvRefContext { mi, mi_rows: rows, mi_cols: cols, tile_start: 0, tile_end: cols, prev, sign_bias: [false; 4] }
    }

    #[test]
    fn nearest_and_near_come_from_the_closest_neighbours() {
        // 3x3 units; block at (1, 1). Above has (4, 8), left (-2, 6),
        // both LAST.
        let mut mi = vec![ModeInfo::default(); 9];
        mi[1] = inter(BLOCK_8X8, LAST_FRAME, Mv { row: 4, col: 8 }, NEWMV);
        mi[3] = inter(BLOCK_8X8, LAST_FRAME, Mv { row: -2, col: 6 }, NEARESTMV);
        let c = ctx(&mi, 3, 3, None);
        assert_eq!(c.find_mv_refs(1, 1, BLOCK_8X8, LAST_FRAME, None), [Mv { row: 4, col: 8 }, Mv { row: -2, col: 6 }]);
        // NEWMV (1) + NEARESTMV (0) -> counter 1 -> NEW_PLUS_NON_INTRA (3).
        assert_eq!(c.mode_context(1, 1, BLOCK_8X8), 3);
        // For GOLDEN no neighbour matches; the LAST vectors are used as
        // they are (same sign bias).
        assert_eq!(c.find_mv_refs(1, 1, BLOCK_8X8, GOLDEN_FRAME, None), [Mv { row: 4, col: 8 }, Mv { row: -2, col: 6 }]);
    }

    #[test]
    fn other_references_with_opposite_sign_bias_are_negated() {
        let mut mi = vec![ModeInfo::default(); 4];
        mi[0] = inter(BLOCK_8X8, LAST_FRAME, Mv { row: 6, col: -10 }, NEWMV);
        let mut c = ctx(&mi, 2, 2, None);
        c.sign_bias[GOLDEN_FRAME as usize] = true;
        // Block (1, 1): neighbour (-1, -1) is unit 0.
        assert_eq!(c.find_mv_refs(1, 1, BLOCK_8X8, GOLDEN_FRAME, None), [Mv { row: -6, col: 10 }, Mv::ZERO]);
    }

    #[test]
    fn previous_frame_vectors_and_clamping() {
        let mi = vec![ModeInfo::default(); 4];
        let prev = vec![PrevMv { ref_frame: [LAST_FRAME, NONE_FRAME], mv: [Mv { row: -2000, col: 30 }, Mv::ZERO] }; 4];
        let c = ctx(&mi, 2, 2, Some(&prev));
        // Block (0, 0) of a 2x2 frame: up to 16 pixels (128) above.
        assert_eq!(c.find_mv_refs(0, 0, BLOCK_8X8, LAST_FRAME, None)[0], Mv { row: -128, col: 30 });
        // No neighbours: context BOTH_PREDICTED (2).
        assert_eq!(c.mode_context(0, 0, BLOCK_8X8), 2);
    }

    #[test]
    fn sub8x8_candidates_use_earlier_sub_blocks() {
        let mi = vec![ModeInfo::default(); 1];
        let c = ctx(&mi, 1, 1, None);
        let a = Mv { row: 2, col: 2 };
        let b = Mv { row: 4, col: -4 };
        let bmi = [[a, Mv::ZERO], [b, Mv::ZERO], [a, Mv::ZERO], [Mv::ZERO; 2]];
        // Block 1: nearest is block 0, near the first different candidate
        // of the (empty) list -> zero.
        assert_eq!(c.sub8x8_mvs(0, 0, 0, LAST_FRAME, 0, 1, &bmi), (a, Mv::ZERO));
        // Block 3: nearest is block 2 (a), near is block 1 (b).
        assert_eq!(c.sub8x8_mvs(0, 0, 0, LAST_FRAME, 0, 3, &bmi), (a, b));
    }

    #[test]
    fn precision_lowering_rounds_toward_zero() {
        let mv = Mv { row: 3, col: -5 };
        assert_eq!(mv.lower_precision(true), mv);
        assert_eq!(mv.lower_precision(false), Mv { row: 2, col: -4 });
        // Large vectors never keep the eighth-pel bit.
        assert_eq!(Mv { row: 65, col: 0 }.lower_precision(true), Mv { row: 64, col: 0 });
    }
}
