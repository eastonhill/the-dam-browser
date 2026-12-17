//! Probability contexts, the compressed header that updates them, and
//! backward adaptation (VP9 specification sections 6.3, 7.3 and 8.4).
//!
//! A decoder keeps four saved contexts. Each frame starts from one of them,
//! applies the forward updates coded in its compressed header, decodes, and
//! may then adapt the probabilities to the symbol counts it saw and save the
//! result back.
//!
//! Intra frames only update and adapt the transform-size, skip and
//! coefficient probabilities. Inter frames also update the mode, reference
//! selection, interpolation filter, partition and motion vector
//! probabilities (section 6.3) and adapt all of them afterwards
//! (`adapt_noncoef_probs`, section 8.4.3).

use super::bits::BoolDecoder;
use super::header::FrameHeader;
use super::tables::{
    self, CoefProbs, DEFAULT_COEF_PROBS, DEFAULT_COMP_MODE_PROBS, DEFAULT_COMP_REF_PROBS, DEFAULT_INTERP_FILTER_PROBS,
    DEFAULT_INTER_MODE_PROBS, DEFAULT_IS_INTER_PROBS, DEFAULT_MV_BITS_PROBS, DEFAULT_MV_CLASS0_BIT_PROBS,
    DEFAULT_MV_CLASS0_FR_PROBS, DEFAULT_MV_CLASS0_HP_PROBS, DEFAULT_MV_CLASS_PROBS, DEFAULT_MV_FR_PROBS,
    DEFAULT_MV_HP_PROBS, DEFAULT_MV_JOINT_PROBS, DEFAULT_MV_SIGN_PROBS, DEFAULT_PARTITION_PROBS,
    DEFAULT_SINGLE_REF_PROBS, DEFAULT_SKIP_PROBS, DEFAULT_TX_PROBS_16X16, DEFAULT_TX_PROBS_32X32,
    DEFAULT_TX_PROBS_8X8, DEFAULT_UV_MODE_PROBS, DEFAULT_Y_MODE_PROBS, INTERP_FILTER_TREE, INTER_MODE_TREE,
    INTRA_MODE_TREE, MV_CLASS0_TREE, MV_CLASS_TREE, MV_FP_TREE, MV_JOINT_TREE, PARTITION_TREE,
};
use super::Error;

/// `tx_mode` values (section 7.3).
pub(crate) const ONLY_4X4: u8 = 0;
pub(crate) const ALLOW_32X32: u8 = 3;
pub(crate) const TX_MODE_SELECT: u8 = 4;

/// Largest transform size allowed by each `tx_mode`.
pub(crate) const TX_MODE_TO_BIGGEST_TX_SIZE: [u8; 5] = [0, 1, 2, 3, 3];

/// `reference_mode` values (section 7.3).
pub(crate) const SINGLE_REFERENCE: u8 = 0;
pub(crate) const COMPOUND_REFERENCE: u8 = 1;
pub(crate) const REFERENCE_MODE_SELECT: u8 = 2;

/// `interp_filter` value meaning "chosen per block".
pub(crate) const SWITCHABLE: u8 = 4;

/// Reference frames (`ref_frame` semantics, section 7.4.12): INTRA_FRAME
/// is 0, the three inter references follow and NONE (no second
/// reference) is -1.
pub(crate) const INTRA_FRAME: i8 = 0;
pub(crate) const NONE_FRAME: i8 = -1;
pub(crate) const LAST_FRAME: i8 = 1;
pub(crate) const GOLDEN_FRAME: i8 = 2;
pub(crate) const ALTREF_FRAME: i8 = 3;

/// Probabilities of one motion vector component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MvComponentProbs {
    pub(crate) sign: u8,
    pub(crate) classes: [u8; 10],
    pub(crate) class0: [u8; 1],
    pub(crate) bits: [u8; 10],
    pub(crate) class0_fr: [[u8; 3]; 2],
    pub(crate) fr: [u8; 3],
    pub(crate) class0_hp: u8,
    pub(crate) hp: u8,
}

impl MvComponentProbs {
    fn default_for(comp: usize) -> Self {
        MvComponentProbs {
            sign: DEFAULT_MV_SIGN_PROBS[comp],
            classes: DEFAULT_MV_CLASS_PROBS[comp],
            class0: [DEFAULT_MV_CLASS0_BIT_PROBS[comp]],
            bits: DEFAULT_MV_BITS_PROBS[comp],
            class0_fr: DEFAULT_MV_CLASS0_FR_PROBS[comp],
            fr: DEFAULT_MV_FR_PROBS[comp],
            class0_hp: DEFAULT_MV_CLASS0_HP_PROBS[comp],
            hp: DEFAULT_MV_HP_PROBS[comp],
        }
    }
}

/// One set of adaptive probabilities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrameContext {
    pub(crate) tx_8x8: [[u8; 1]; 2],
    pub(crate) tx_16x16: [[u8; 2]; 2],
    pub(crate) tx_32x32: [[u8; 3]; 2],
    pub(crate) skip: [u8; 3],
    pub(crate) coef: CoefProbs,
    pub(crate) inter_mode: [[u8; 3]; 7],
    pub(crate) interp_filter: [[u8; 2]; 4],
    pub(crate) is_inter: [u8; 4],
    pub(crate) comp_mode: [u8; 5],
    pub(crate) single_ref: [[u8; 2]; 5],
    pub(crate) comp_ref: [u8; 5],
    pub(crate) y_mode: [[u8; 9]; 4],
    pub(crate) uv_mode: [[u8; 9]; 10],
    pub(crate) partition: [[u8; 3]; 16],
    pub(crate) mv_joint: [u8; 3],
    /// Index 0 is the vertical (row) component, 1 the horizontal one.
    pub(crate) mv: [MvComponentProbs; 2],
}

impl Default for FrameContext {
    /// The default probabilities loaded by `setup_past_independence`.
    fn default() -> Self {
        FrameContext {
            tx_8x8: DEFAULT_TX_PROBS_8X8,
            tx_16x16: DEFAULT_TX_PROBS_16X16,
            tx_32x32: DEFAULT_TX_PROBS_32X32,
            skip: DEFAULT_SKIP_PROBS,
            coef: DEFAULT_COEF_PROBS,
            inter_mode: DEFAULT_INTER_MODE_PROBS,
            interp_filter: DEFAULT_INTERP_FILTER_PROBS,
            is_inter: DEFAULT_IS_INTER_PROBS,
            comp_mode: DEFAULT_COMP_MODE_PROBS,
            single_ref: DEFAULT_SINGLE_REF_PROBS,
            comp_ref: DEFAULT_COMP_REF_PROBS,
            y_mode: DEFAULT_Y_MODE_PROBS,
            uv_mode: DEFAULT_UV_MODE_PROBS,
            partition: DEFAULT_PARTITION_PROBS,
            mv_joint: DEFAULT_MV_JOINT_PROBS,
            mv: [MvComponentProbs::default_for(0), MvComponentProbs::default_for(1)],
        }
    }
}

impl FrameContext {
    /// The transform-size probabilities for blocks whose largest allowed
    /// transform is `max_tx` (1 = 8x8, 2 = 16x16, 3 = 32x32).
    pub(crate) fn tx_probs(&self, max_tx: u8, ctx: usize) -> &[u8] {
        match max_tx {
            1 => &self.tx_8x8[ctx],
            2 => &self.tx_16x16[ctx],
            _ => &self.tx_32x32[ctx],
        }
    }
}

/// Per transform size, plane type and reference type: [band][context].
type PerContext<T> = [[[[[T; 6]; 6]; 2]; 2]; 4];

/// Symbol counts of one motion vector component.
#[derive(Clone, Default)]
pub(crate) struct MvComponentCounts {
    pub(crate) sign: [u32; 2],
    pub(crate) classes: [u32; 11],
    pub(crate) class0: [u32; 2],
    pub(crate) bits: [[u32; 2]; 10],
    pub(crate) class0_fr: [[u32; 4]; 2],
    pub(crate) fr: [u32; 4],
    pub(crate) class0_hp: [u32; 2],
    pub(crate) hp: [u32; 2],
}

/// Symbol counts gathered while decoding a frame, used for adaptation.
#[derive(Clone)]
pub(crate) struct Counts {
    /// `[tx][plane_type][ref][band][ctx][ZERO, ONE, TWO_OR_MORE, EOB]`
    pub(crate) coef: Box<PerContext<[u32; 4]>>,
    /// How often the "more coefficients" bool was read in each context.
    pub(crate) eob_branch: Box<PerContext<u32>>,
    /// Chosen transform sizes, by largest allowed size and context.
    pub(crate) tx_8x8: [[u32; 2]; 2],
    pub(crate) tx_16x16: [[u32; 3]; 2],
    pub(crate) tx_32x32: [[u32; 4]; 2],
    pub(crate) skip: [[u32; 2]; 3],
    /// Inter modes by context, indexed by mode minus NEARESTMV.
    pub(crate) inter_mode: [[u32; 4]; 7],
    pub(crate) interp_filter: [[u32; 3]; 4],
    pub(crate) is_inter: [[u32; 2]; 4],
    pub(crate) comp_mode: [[u32; 2]; 5],
    pub(crate) single_ref: [[[u32; 2]; 2]; 5],
    pub(crate) comp_ref: [[u32; 2]; 5],
    pub(crate) y_mode: [[u32; 10]; 4],
    pub(crate) uv_mode: [[u32; 10]; 10],
    pub(crate) partition: [[u32; 4]; 16],
    pub(crate) mv_joint: [u32; 4],
    pub(crate) mv: [MvComponentCounts; 2],
}

impl Default for Counts {
    fn default() -> Self {
        Counts {
            coef: Box::new([[[[[[0; 4]; 6]; 6]; 2]; 2]; 4]),
            eob_branch: Box::new([[[[[0; 6]; 6]; 2]; 2]; 4]),
            tx_8x8: [[0; 2]; 2],
            tx_16x16: [[0; 3]; 2],
            tx_32x32: [[0; 4]; 2],
            skip: [[0; 2]; 3],
            inter_mode: [[0; 4]; 7],
            interp_filter: [[0; 3]; 4],
            is_inter: [[0; 2]; 4],
            comp_mode: [[0; 2]; 5],
            single_ref: [[[0; 2]; 2]; 5],
            comp_ref: [[0; 2]; 5],
            y_mode: [[0; 10]; 4],
            uv_mode: [[0; 10]; 10],
            partition: [[0; 4]; 16],
            mv_joint: [0; 4],
            mv: Default::default(),
        }
    }
}

/// What the compressed header says besides probability updates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompressedHeader {
    pub(crate) tx_mode: u8,
    /// SINGLE_REFERENCE, COMPOUND_REFERENCE or REFERENCE_MODE_SELECT
    /// (always single for intra frames).
    pub(crate) reference_mode: u8,
    /// `CompFixedRef` and `CompVarRef[2]` (`setup_compound_reference_mode`).
    pub(crate) comp_fixed_ref: i8,
    pub(crate) comp_var_ref: [i8; 2],
}

/// Reads the compressed header (section 6.3), applying its probability
/// updates to `fc`.
pub(crate) fn read_compressed_header(data: &[u8], hdr: &FrameHeader, fc: &mut FrameContext) -> Result<CompressedHeader, Error> {
    let mut bd = BoolDecoder::new(data)?;
    let inv_map = tables::inv_map_table();
    let upd = |bd: &mut BoolDecoder, p: &mut u8| diff_update_prob(bd, &inv_map, p);
    // read_tx_mode()
    let tx_mode = if hdr.quant.lossless() {
        ONLY_4X4
    } else {
        let mut m = bd.read_literal(2) as u8;
        if m == ALLOW_32X32 {
            m += bd.read_literal(1) as u8;
        }
        m
    };
    if tx_mode == TX_MODE_SELECT {
        // tx_mode_probs()
        for p in fc.tx_8x8.iter_mut().flatten() {
            upd(&mut bd, p);
        }
        for p in fc.tx_16x16.iter_mut().flatten() {
            upd(&mut bd, p);
        }
        for p in fc.tx_32x32.iter_mut().flatten() {
            upd(&mut bd, p);
        }
    }
    // read_coef_probs()
    let max_tx = TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(tx_mode)];
    for tx in 0..=usize::from(max_tx) {
        if bd.read_literal(1) == 1 {
            for plane in fc.coef[tx].iter_mut() {
                for reference in plane.iter_mut() {
                    for (band, contexts) in reference.iter_mut().enumerate() {
                        let n = if band == 0 { 3 } else { 6 };
                        for ctx in contexts.iter_mut().take(n) {
                            for p in ctx.iter_mut() {
                                upd(&mut bd, p);
                            }
                        }
                    }
                }
            }
        }
    }
    // read_skip_prob()
    for p in fc.skip.iter_mut() {
        upd(&mut bd, p);
    }
    let mut ch = CompressedHeader { tx_mode, reference_mode: SINGLE_REFERENCE, comp_fixed_ref: 0, comp_var_ref: [0; 2] };
    if !hdr.is_intra() {
        // read_inter_mode_probs()
        for p in fc.inter_mode.iter_mut().flatten() {
            upd(&mut bd, p);
        }
        if hdr.interp_filter == SWITCHABLE {
            for p in fc.interp_filter.iter_mut().flatten() {
                upd(&mut bd, p);
            }
        }
        for p in fc.is_inter.iter_mut() {
            upd(&mut bd, p);
        }
        // frame_reference_mode(): compound prediction needs two references
        // with different sign bias.
        let bias = &hdr.ref_frame_sign_bias;
        let compound_allowed = bias[2] != bias[1] || bias[3] != bias[1];
        ch.reference_mode = if compound_allowed && bd.read_literal(1) == 1 {
            if bd.read_literal(1) == 1 {
                REFERENCE_MODE_SELECT
            } else {
                COMPOUND_REFERENCE
            }
        } else {
            SINGLE_REFERENCE
        };
        if ch.reference_mode != SINGLE_REFERENCE {
            // setup_compound_reference_mode()
            (ch.comp_fixed_ref, ch.comp_var_ref) = if bias[1] == bias[2] {
                (ALTREF_FRAME, [LAST_FRAME, GOLDEN_FRAME])
            } else if bias[1] == bias[3] {
                (GOLDEN_FRAME, [LAST_FRAME, ALTREF_FRAME])
            } else {
                (LAST_FRAME, [GOLDEN_FRAME, ALTREF_FRAME])
            };
        }
        // frame_reference_mode_probs()
        if ch.reference_mode == REFERENCE_MODE_SELECT {
            for p in fc.comp_mode.iter_mut() {
                upd(&mut bd, p);
            }
        }
        if ch.reference_mode != COMPOUND_REFERENCE {
            for p in fc.single_ref.iter_mut().flatten() {
                upd(&mut bd, p);
            }
        }
        if ch.reference_mode != SINGLE_REFERENCE {
            for p in fc.comp_ref.iter_mut() {
                upd(&mut bd, p);
            }
        }
        for p in fc.y_mode.iter_mut().flatten() {
            upd(&mut bd, p);
        }
        for p in fc.partition.iter_mut().flatten() {
            upd(&mut bd, p);
        }
        read_mv_probs(&mut bd, fc, hdr.allow_high_precision_mv);
    }
    if bd.overran() {
        return Err(Error::Invalid("compressed header overruns its size"));
    }
    Ok(ch)
}

/// `mv_probs()` (section 6.3.17): motion vector probabilities are replaced
/// by a 7-bit value rather than delta coded.
fn read_mv_probs(bd: &mut BoolDecoder, fc: &mut FrameContext, allow_hp: bool) {
    fn update(bd: &mut BoolDecoder, p: &mut u8) {
        // update_mv_prob: MV_UPDATE_PROB is 252.
        if bd.read_bool(252) {
            *p = ((bd.read_literal(7) << 1) | 1) as u8;
        }
    }
    for p in fc.mv_joint.iter_mut() {
        update(bd, p);
    }
    for comp in fc.mv.iter_mut() {
        update(bd, &mut comp.sign);
        for p in comp.classes.iter_mut() {
            update(bd, p);
        }
        update(bd, &mut comp.class0[0]);
        for p in comp.bits.iter_mut() {
            update(bd, p);
        }
    }
    for comp in fc.mv.iter_mut() {
        for p in comp.class0_fr.iter_mut().flatten() {
            update(bd, p);
        }
        for p in comp.fr.iter_mut() {
            update(bd, p);
        }
    }
    if allow_hp {
        for comp in fc.mv.iter_mut() {
            update(bd, &mut comp.class0_hp);
            update(bd, &mut comp.hp);
        }
    }
}

/// `diff_update_prob`: with probability 252/256 nothing changes; otherwise
/// a sub-exponentially coded delta moves the probability (the
/// specification's `decode_term_subexp` and `inv_remap_prob`).
fn diff_update_prob(bd: &mut BoolDecoder, inv_map: &[u8; 255], prob: &mut u8) {
    if bd.read_bool(252) {
        let delta = decode_term_subexp(bd);
        *prob = inv_remap_prob(inv_map, delta, *prob);
    }
}

fn decode_term_subexp(bd: &mut BoolDecoder) -> usize {
    if bd.read_literal(1) == 0 {
        return bd.read_literal(4) as usize;
    }
    if bd.read_literal(1) == 0 {
        return bd.read_literal(4) as usize + 16;
    }
    if bd.read_literal(1) == 0 {
        return bd.read_literal(5) as usize + 32;
    }
    let v = bd.read_literal(7) as usize;
    if v < 65 {
        return v + 64;
    }
    let bit = bd.read_literal(1) as usize;
    (v << 1) - 1 + bit
}

fn inv_remap_prob(inv_map: &[u8; 255], delta: usize, prob: u8) -> u8 {
    let v = usize::from(inv_map[delta.min(254)]);
    let m = usize::from(prob).saturating_sub(1);
    let result = if (m << 1) <= 255 {
        1 + inv_recenter_nonneg(v, m)
    } else {
        255 - inv_recenter_nonneg(v, 255 - 1 - m)
    };
    result.clamp(1, 255) as u8
}

fn inv_recenter_nonneg(v: usize, m: usize) -> usize {
    if v > 2 * m {
        v
    } else if v & 1 == 1 {
        m - ((v + 1) >> 1)
    } else {
        m + (v >> 1)
    }
}

/// `merge_prob` (section 8.4.2): blends the previous probability with the
/// one observed in this frame, trusting the observation more the more
/// often the bool was coded.
fn merge_prob(pre_prob: u8, ct0: u32, ct1: u32, count_sat: u32, max_update_factor: u32) -> u8 {
    let den = ct0 + ct1;
    let prob = if den == 0 {
        128
    } else {
        let p = (u64::from(ct0) * 256 + u64::from(den >> 1)) / u64::from(den);
        p.clamp(1, 255) as u32
    };
    let count = den.min(count_sat);
    let factor = max_update_factor * count / count_sat;
    ((u32::from(pre_prob) * (256 - factor) + prob * factor + 128) >> 8) as u8
}

/// `merge_prob` with the mode and motion vector constants
/// (MODE_MV_COUNT_SAT 20, MODE_MV_MAX_UPDATE_FACTOR 128).
fn merge_mode(pre_prob: u8, ct: [u32; 2]) -> u8 {
    merge_prob(pre_prob, ct[0], ct[1], 20, 128)
}

/// `merge_probs` (section 8.4.2): adapts every node probability of a tree
/// from the counts of the symbols below each branch. Returns the total
/// count under node `i`.
fn merge_tree(tree: &[i8], i: usize, pre: &[u8], counts: &[u32], out: &mut [u8]) -> u32 {
    let mut side = |child: i8| -> u32 {
        if child <= 0 {
            counts[(-child) as usize]
        } else {
            merge_tree(tree, child as usize, pre, counts, out)
        }
    };
    let left = side(tree[i]);
    let right = side(tree[i + 1]);
    out[i >> 1] = merge_mode(pre[i >> 1], [left, right]);
    left + right
}

fn adapt_tree(tree: &[i8], pre: &[u8], counts: &[u32], out: &mut [u8]) {
    merge_tree(tree, 0, pre, counts, out);
}

/// `adapt_coef_probs` (section 8.4.3). `pre` is the saved context the frame
/// started from (before its forward updates); the result goes into `fc`.
pub(crate) fn adapt_coef_probs(fc: &mut FrameContext, pre: &FrameContext, counts: &Counts, is_intra: bool, last_frame_was_key: bool) {
    // COEF_MAX_UPDATE_FACTOR(_KEY/_AFTER_KEY) and COEF_COUNT_SAT(...).
    let update_factor = if is_intra {
        112
    } else if last_frame_was_key {
        128
    } else {
        112
    };
    let count_sat = 24;
    for tx in 0..4 {
        for plane in 0..2 {
            for reference in 0..2 {
                for band in 0..6 {
                    let n = if band == 0 { 3 } else { 6 };
                    for ctx in 0..n {
                        let c = &counts.coef[tx][plane][reference][band][ctx];
                        let (n0, n1, n2, neob) = (c[0], c[1], c[2], c[3]);
                        let eob_branch = counts.eob_branch[tx][plane][reference][band][ctx];
                        let branch = [(neob, eob_branch.saturating_sub(neob)), (n0, n1 + n2), (n1, n2)];
                        for (m, &(ct0, ct1)) in branch.iter().enumerate() {
                            fc.coef[tx][plane][reference][band][ctx][m] = merge_prob(
                                pre.coef[tx][plane][reference][band][ctx][m],
                                ct0,
                                ct1,
                                count_sat,
                                update_factor,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// `adapt_noncoef_probs` (section 8.4.4): the mode, reference, filter,
/// partition, transform size, skip and motion vector probabilities of an
/// inter frame.
pub(crate) fn adapt_noncoef_probs(fc: &mut FrameContext, pre: &FrameContext, counts: &Counts, hdr: &FrameHeader, tx_mode: u8) {
    for i in 0..4 {
        fc.is_inter[i] = merge_mode(pre.is_inter[i], counts.is_inter[i]);
    }
    for i in 0..5 {
        fc.comp_mode[i] = merge_mode(pre.comp_mode[i], counts.comp_mode[i]);
        fc.comp_ref[i] = merge_mode(pre.comp_ref[i], counts.comp_ref[i]);
        for j in 0..2 {
            fc.single_ref[i][j] = merge_mode(pre.single_ref[i][j], counts.single_ref[i][j]);
        }
    }
    for i in 0..7 {
        adapt_tree(&INTER_MODE_TREE, &pre.inter_mode[i], &counts.inter_mode[i], &mut fc.inter_mode[i]);
    }
    for i in 0..4 {
        adapt_tree(&INTRA_MODE_TREE, &pre.y_mode[i], &counts.y_mode[i], &mut fc.y_mode[i]);
    }
    for i in 0..10 {
        adapt_tree(&INTRA_MODE_TREE, &pre.uv_mode[i], &counts.uv_mode[i], &mut fc.uv_mode[i]);
    }
    for i in 0..16 {
        adapt_tree(&PARTITION_TREE, &pre.partition[i], &counts.partition[i], &mut fc.partition[i]);
    }
    if hdr.interp_filter == SWITCHABLE {
        for i in 0..4 {
            adapt_tree(&INTERP_FILTER_TREE, &pre.interp_filter[i], &counts.interp_filter[i], &mut fc.interp_filter[i]);
        }
    }
    if tx_mode == TX_MODE_SELECT {
        for i in 0..2 {
            let c = &counts.tx_8x8[i];
            fc.tx_8x8[i][0] = merge_mode(pre.tx_8x8[i][0], [c[0], c[1]]);
            let c = &counts.tx_16x16[i];
            fc.tx_16x16[i][0] = merge_mode(pre.tx_16x16[i][0], [c[0], c[1] + c[2]]);
            fc.tx_16x16[i][1] = merge_mode(pre.tx_16x16[i][1], [c[1], c[2]]);
            let c = &counts.tx_32x32[i];
            fc.tx_32x32[i][0] = merge_mode(pre.tx_32x32[i][0], [c[0], c[1] + c[2] + c[3]]);
            fc.tx_32x32[i][1] = merge_mode(pre.tx_32x32[i][1], [c[1], c[2] + c[3]]);
            fc.tx_32x32[i][2] = merge_mode(pre.tx_32x32[i][2], [c[2], c[3]]);
        }
    }
    for i in 0..3 {
        fc.skip[i] = merge_mode(pre.skip[i], counts.skip[i]);
    }
    // adapt_probs for motion vectors (section 8.4.4, last part).
    adapt_tree(&MV_JOINT_TREE, &pre.mv_joint, &counts.mv_joint, &mut fc.mv_joint);
    for i in 0..2 {
        let (p, c, out) = (&pre.mv[i], &counts.mv[i], &mut fc.mv[i]);
        out.sign = merge_mode(p.sign, c.sign);
        adapt_tree(&MV_CLASS_TREE, &p.classes, &c.classes, &mut out.classes);
        adapt_tree(&MV_CLASS0_TREE, &p.class0, &c.class0, &mut out.class0);
        for j in 0..10 {
            out.bits[j] = merge_mode(p.bits[j], c.bits[j]);
        }
        for j in 0..2 {
            adapt_tree(&MV_FP_TREE, &p.class0_fr[j], &c.class0_fr[j], &mut out.class0_fr[j]);
        }
        adapt_tree(&MV_FP_TREE, &p.fr, &c.fr, &mut out.fr);
        if hdr.allow_high_precision_mv {
            out.class0_hp = merge_mode(p.class0_hp, c.class0_hp);
            out.hp = merge_mode(p.hp, c.hp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::bits::test_writer::BoolEncoder;
    use super::*;

    #[test]
    fn inv_remap_matches_hand_computed_values() {
        let t = tables::inv_map_table();
        assert_eq!(&t[..21], &[7, 20, 33, 46, 59, 72, 85, 98, 111, 124, 137, 150, 163, 176, 189, 202, 215, 228, 241, 254, 1]);
        assert_eq!(t[26], 8);
        assert_eq!(t[253], 253);
        assert_eq!(t[254], 253);
        // delta 0 maps to v = 7: m = 127, (m << 1) <= 255, v odd -> m - 4.
        assert_eq!(inv_remap_prob(&t, 0, 128), 1 + 127 - 4);
        // delta 20 maps to v = 1. m = 199 is in the upper half, so the
        // result is 255 - inv_recenter_nonneg(1, 55) = 255 - 54 = 201.
        assert_eq!(inv_remap_prob(&t, 20, 200), 201);
        // v > 2m leaves v unchanged: prob 2 -> m = 1, v = 254 -> 255.
        assert_eq!(inv_remap_prob(&t, 19, 2), 255);
    }

    #[test]
    fn merge_prob_blends_toward_observation() {
        // No counts: unchanged.
        assert_eq!(merge_prob(100, 0, 0, 24, 112), 100);
        // Saturated counts all zero-bits: prob -> 255 side by factor 112.
        // (100 * 144 + 255 * 112 + 128) >> 8 = (14400 + 28560 + 128) >> 8 = 168
        assert_eq!(merge_prob(100, 50, 0, 24, 112), 168);
        // Half the saturation: factor 56; observed 128.
        // (100 * 200 + 128 * 56 + 128) >> 8 = (20000 + 7168 + 128) >> 8 = 106
        assert_eq!(merge_prob(100, 6, 6, 24, 112), 106);
        // Mode counts saturate at 20 with factor 128: count 10 -> 64.
        // (100 * 192 + 255 * 64 + 128) >> 8 = 139
        assert_eq!(merge_mode(100, [10, 0]), 139);
    }

    #[test]
    fn tree_merge_sums_the_counts_below_each_node() {
        // inter_mode tree: node 0 is ZEROMV against the rest, node 1 is
        // NEARESTMV against NEARMV/NEWMV, node 2 NEARMV against NEWMV.
        let pre = [128u8; 3];
        let counts = [5u32, 0, 20, 5]; // NEAREST, NEAR, ZERO, NEW
        let mut out = [0u8; 3];
        adapt_tree(&INTER_MODE_TREE, &pre, &counts, &mut out);
        assert_eq!(out[0], merge_mode(128, [20, 10]));
        assert_eq!(out[1], merge_mode(128, [5, 5]));
        assert_eq!(out[2], merge_mode(128, [0, 5]));
    }

    /// Writes a compressed header for an intra frame with `ALLOW_32X32`,
    /// one coefficient update and one skip update, and checks it is read.
    #[test]
    fn compressed_header_applies_updates() {
        let mut e = BoolEncoder::new();
        e.write_literal(3, 2); // ALLOW_32X32
        e.write_literal(0, 1); // not TX_MODE_SELECT
        // tx 4x4: update flag set, first probability gets delta 0, rest kept.
        e.write_literal(1, 1);
        let mut first = true;
        for _plane in 0..2 {
            for _ref in 0..2 {
                for band in 0..6 {
                    let n = if band == 0 { 3 } else { 6 };
                    for _ in 0..n * 3 {
                        if first {
                            e.write_bool(true, 252);
                            e.write_literal(0, 1); // first subexp bucket
                            e.write_literal(0, 4); // delta 0
                            first = false;
                        } else {
                            e.write_bool(false, 252);
                        }
                    }
                }
            }
        }
        for _ in 1..4 {
            e.write_literal(0, 1); // no updates for larger sizes
        }
        // skip probs: update the last one with delta 20 (v = 1).
        e.write_bool(false, 252);
        e.write_bool(false, 252);
        e.write_bool(true, 252);
        e.write_literal(1, 1);
        e.write_literal(0, 1);
        e.write_literal(4, 4); // 16 + 4 = 20
        let bytes = e.finish();
        let mut fc = FrameContext::default();
        let hdr = FrameHeader { key_frame: true, quant: super::super::header::QuantParams { base_q_idx: 10, ..Default::default() }, ..Default::default() };
        let ch = read_compressed_header(&bytes, &hdr, &mut fc).unwrap();
        assert_eq!(ch.tx_mode, ALLOW_32X32);
        let t = tables::inv_map_table();
        assert_eq!(fc.coef[0][0][0][0][0][0], inv_remap_prob(&t, 0, DEFAULT_COEF_PROBS[0][0][0][0][0][0]));
        assert_eq!(fc.coef[0][0][0][0][0][1], DEFAULT_COEF_PROBS[0][0][0][0][0][1]);
        assert_eq!(fc.skip[2], inv_remap_prob(&t, 20, 64));
        assert_eq!(fc.skip[..2], DEFAULT_SKIP_PROBS[..2]);
    }

    /// An inter frame header with compound prediction allowed (altref has
    /// the other sign bias), reference mode select, and a few updates of
    /// the inter probabilities including a motion vector probability.
    #[test]
    fn inter_compressed_header_reads_reference_mode_and_mv_updates() {
        let mut e = BoolEncoder::new();
        e.write_literal(0, 2); // ONLY_4X4
        e.write_literal(0, 1); // no coef update for 4x4
        for _ in 0..3 {
            e.write_bool(false, 252); // skip
        }
        for i in 0..21 {
            // inter mode probs: update the first one with delta 0.
            if i == 0 {
                e.write_bool(true, 252);
                e.write_literal(0, 1);
                e.write_literal(0, 4);
            } else {
                e.write_bool(false, 252);
            }
        }
        // Not switchable: no filter probs.
        for _ in 0..4 {
            e.write_bool(false, 252); // is_inter
        }
        e.write_literal(1, 1);
        e.write_literal(1, 1); // REFERENCE_MODE_SELECT
        for _ in 0..5 + 10 + 5 + 36 + 48 {
            e.write_bool(false, 252); // comp_mode, single_ref, comp_ref, y_mode, partition
        }
        // mv joints: first one replaced by (37 << 1) | 1.
        e.write_bool(true, 252);
        e.write_literal(37, 7);
        for _ in 0..2 + 2 * (1 + 10 + 1 + 10) + 2 * (6 + 3) {
            e.write_bool(false, 252);
        }
        let bytes = e.finish();
        let mut hdr = FrameHeader { interp_filter: 0, ..Default::default() };
        hdr.quant.base_q_idx = 40;
        hdr.ref_frame_sign_bias = [false, false, false, true];
        let mut fc = FrameContext::default();
        let ch = read_compressed_header(&bytes, &hdr, &mut fc).unwrap();
        assert_eq!(ch.reference_mode, REFERENCE_MODE_SELECT);
        assert_eq!((ch.comp_fixed_ref, ch.comp_var_ref), (ALTREF_FRAME, [LAST_FRAME, GOLDEN_FRAME]));
        let t = tables::inv_map_table();
        assert_eq!(fc.inter_mode[0][0], inv_remap_prob(&t, 0, DEFAULT_INTER_MODE_PROBS[0][0]));
        assert_eq!(fc.mv_joint, [75, 64, 96]);
        assert_eq!(fc.mv[1], FrameContext::default().mv[1]);
    }
}
