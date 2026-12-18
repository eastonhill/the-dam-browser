//! Tests. Key frames come from the lossy WebP fixtures in slop_image (made
//! by libwebp and libvpx). Inter frames are written here by a small encoder
//! that exists only for the tests: it writes the headers, modes, vectors
//! and a few coefficient tokens it is told to, so each test knows exactly
//! what the decoder should produce.

use std::path::PathBuf;
use std::sync::Arc;

use slop_image::vp8::{BMODE_TREE, COEFF_UPDATE_PROBS, DC_PRED, DC_TABLE, FilterInfo, Probs};

use super::inter::split_chroma_mv;
use super::modes::{
    self, ALTREF_FRAME, B_MODE_PROBS, B_PRED, GOLDEN_FRAME, INTRA_FRAME, LAST_FRAME,
    MB_SPLIT_COUNT, MB_SPLITS, MV_PROB_COUNT, MV_UPDATE_PROBS, MbInfo, MbMode, Mv, Neighbourhood,
    SMALL_MV_TREE, SUB_MV_REF_PROBS, UV_MODE_TREE, YMODE_TREE, find_near_mvs, sub_mv_context,
};
use super::{Decoder, EntropyProbs, Error, Frame, filter_info};

// ---------------------------------------------------------------------------
// Fixtures

/// The `VP8 ` chunk of a lossy WebP fixture from slop_image's tests.
fn webp_vp8(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../slop_image/tests/data")
        .join(name);
    let file = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(&file[..4], b"RIFF");
    let mut pos = 12;
    while pos + 8 <= file.len() {
        let size = u32::from_le_bytes(file[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = &file[pos + 8..pos + 8 + size];
        if &file[pos..pos + 4] == b"VP8 " {
            return body.to_vec();
        }
        pos += 8 + size + (size & 1);
    }
    panic!("{name} has no VP8 chunk");
}

/// A decoder that has seen the key frame of `webp_lossy_q90.webp` (a
/// photo, 3 by 3 macroblocks or so), and that frame.
fn keyed() -> (Decoder, Arc<Frame>) {
    let mut d = Decoder::new();
    let frame = d.decode(&webp_vp8("webp_lossy_q90.webp")).unwrap().unwrap();
    (d, frame)
}

// ---------------------------------------------------------------------------
// A boolean encoder (RFC 6386 section 7.3) and a writer for inter frames.

struct BoolEncoder {
    out: Vec<u8>,
    range: u32,
    bottom: u32,
    bit_count: i32,
}

impl BoolEncoder {
    fn new() -> Self {
        BoolEncoder {
            out: Vec::new(),
            range: 255,
            bottom: 0,
            bit_count: 24,
        }
    }

    fn put(&mut self, prob: u8, bit: bool) {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        if bit {
            self.bottom = self.bottom.wrapping_add(split);
            self.range -= split;
        } else {
            self.range = split;
        }
        while self.range < 128 {
            self.range <<= 1;
            if self.bottom & (1 << 31) != 0 {
                // Carry into the bytes already written.
                for b in self.out.iter_mut().rev() {
                    if *b == 255 {
                        *b = 0;
                    } else {
                        *b += 1;
                        break;
                    }
                }
            }
            self.bottom <<= 1;
            self.bit_count -= 1;
            if self.bit_count == 0 {
                self.out.push((self.bottom >> 24) as u8);
                self.bottom &= (1 << 24) - 1;
                self.bit_count = 8;
            }
        }
    }

    fn flag(&mut self, bit: bool) {
        self.put(128, bit);
    }

    fn literal(&mut self, n: u32, v: i32) {
        for i in (0..n).rev() {
            self.flag((v >> i) & 1 == 1);
        }
    }

    fn signed(&mut self, n: u32, v: i32) {
        self.literal(n, v.abs());
        self.flag(v < 0);
    }

    fn optional_signed(&mut self, n: u32, v: i32) {
        self.flag(v != 0);
        if v != 0 {
            self.signed(n, v);
        }
    }

    /// Write `value` with a tree (section 8.1).
    fn tree(&mut self, tree: &[i8], probs: &[u8], value: usize) {
        fn path(tree: &[i8], i: usize, value: usize, acc: &mut Vec<(usize, bool)>) -> bool {
            for bit in [false, true] {
                let next = tree[i + usize::from(bit)];
                acc.push((i, bit));
                if next <= 0 {
                    if usize::from(next.unsigned_abs()) == value {
                        return true;
                    }
                } else if path(tree, next as usize, value, acc) {
                    return true;
                }
                acc.pop();
            }
            false
        }
        let mut acc = Vec::new();
        assert!(path(tree, 0, value, &mut acc), "value {value} not in tree");
        for (i, bit) in acc {
            self.put(probs[i >> 1], bit);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..32 {
            self.flag(false);
        }
        self.out
    }
}

/// Write one motion vector component (inverse of section 17.2's reader).
fn write_mv_component(e: &mut BoolEncoder, v: i32, p: &[u8; MV_PROB_COUNT]) {
    let a = v.abs();
    assert!(a < 1024);
    if a < 8 {
        e.put(p[0], false);
        e.tree(&SMALL_MV_TREE, &p[2..9], a as usize);
    } else {
        e.put(p[0], true);
        for i in 0..3 {
            e.put(p[9 + i], (a >> i) & 1 == 1);
        }
        for i in (4..10).rev() {
            e.put(p[9 + i], (a >> i) & 1 == 1);
        }
        if a & !15 != 0 {
            e.put(p[9 + 3], (a >> 3) & 1 == 1);
        }
    }
    if a != 0 {
        e.put(p[1], v < 0);
    }
}

fn write_mv(e: &mut BoolEncoder, mv: Mv, probs: &[[u8; MV_PROB_COUNT]; 2]) {
    write_mv_component(e, mv.row, &probs[0]);
    write_mv_component(e, mv.col, &probs[1]);
}

#[derive(Clone, Debug)]
enum Sub {
    Left,
    Above,
    Zero,
    New(Mv),
}

#[derive(Clone, Debug)]
enum Inter {
    Zero,
    Nearest,
    Near,
    /// An absolute vector (written relative to the best candidate).
    New(Mv),
    /// The split (0 = 16x8, 1 = 8x16, 2 = 8x8, 3 = 4x4) and one entry per
    /// partition.
    Split(usize, Vec<Sub>),
}

#[derive(Clone, Debug)]
enum Kind {
    /// 16x16 mode (or `B_PRED`, with every 4x4 block `B_DC_PRED`) and the
    /// chroma mode.
    Intra(u8, u8),
    Inter(usize, Inter),
}

#[derive(Clone, Debug)]
struct Mb {
    segment: u8,
    skip: bool,
    kind: Kind,
    /// The value of the Y2 block's DC token (0: no tokens), for
    /// macroblocks that have one and are not skipped.
    y2_dc: i32,
}

impl Mb {
    fn inter(r: usize, m: Inter) -> Mb {
        Mb {
            segment: 0,
            skip: true,
            kind: Kind::Inter(r, m),
            y2_dc: 0,
        }
    }
}

struct Segmentation {
    update_map: bool,
    /// Absolute values?, quantizer, filter level.
    data: Option<(bool, [i32; 4], [i32; 4])>,
    tree_probs: [u8; 3],
}

/// An inter frame to write.
struct Spec {
    version: u32,
    show: bool,
    segmentation: Option<Segmentation>,
    simple_filter: bool,
    filter_level: i32,
    sharpness: i32,
    /// Enabled, with an update of all eight deltas (reference frames, then
    /// modes) or not.
    lf_delta: Option<Option<[i32; 8]>>,
    base_q: i32,
    refresh_golden: bool,
    refresh_altref: bool,
    copy_to_golden: i32,
    copy_to_altref: i32,
    sign_bias: [bool; 2],
    refresh_entropy: bool,
    refresh_last: bool,
    /// (type, band, context, node, new probability).
    coeff_updates: Vec<(usize, usize, usize, usize, u8)>,
    prob_skip: Option<u8>,
    prob_intra: u8,
    prob_last: u8,
    prob_golden: u8,
    ymode_probs: Option<[u8; 4]>,
    uv_mode_probs: Option<[u8; 3]>,
    /// (component, index, 7-bit value).
    mv_updates: Vec<(usize, usize, i32)>,
    mbs: Vec<Mb>,
}

impl Spec {
    /// Every macroblock the same; no filter, nothing refreshed but `last`.
    fn uniform(enc: &Encoder, mb: Mb) -> Spec {
        Spec {
            version: 0,
            show: true,
            segmentation: None,
            simple_filter: false,
            filter_level: 0,
            sharpness: 0,
            lf_delta: None,
            base_q: 60,
            refresh_golden: false,
            refresh_altref: false,
            copy_to_golden: 0,
            copy_to_altref: 0,
            sign_bias: [false, false],
            refresh_entropy: true,
            refresh_last: true,
            coeff_updates: Vec::new(),
            prob_skip: Some(128),
            prob_intra: 128,
            prob_last: 128,
            prob_golden: 128,
            ymode_probs: None,
            uv_mode_probs: None,
            mv_updates: Vec::new(),
            mbs: vec![mb; enc.mb_w * enc.mb_h],
        }
    }
}

/// Keeps the probabilities the decoder will have, frame to frame.
struct Encoder {
    probs: EntropyProbs,
    mb_w: usize,
    mb_h: usize,
    /// The last frame's macroblock headers, as the decoder sees them.
    infos: Vec<MbInfo>,
}

impl Encoder {
    /// For the stream a decoder is in the middle of (after a key frame,
    /// which may have changed the probabilities for good).
    fn new(d: &Decoder) -> Encoder {
        let (mb_w, mb_h) = (d.mb_w, d.mb_h);
        Encoder {
            probs: d.state.probs.clone(),
            mb_w,
            mb_h,
            infos: vec![MbInfo::OUTSIDE; mb_w * mb_h],
        }
    }

    fn encode(&mut self, f: &Spec) -> Vec<u8> {
        let saved = (!f.refresh_entropy).then(|| self.probs.clone());
        let mut e = BoolEncoder::new();
        match &f.segmentation {
            None => e.flag(false),
            Some(s) => {
                e.flag(true);
                e.flag(s.update_map);
                e.flag(s.data.is_some());
                if let Some((abs, quant, filter)) = s.data {
                    e.flag(abs);
                    for v in quant {
                        e.optional_signed(7, v);
                    }
                    for v in filter {
                        e.optional_signed(6, v);
                    }
                }
                if s.update_map {
                    for p in s.tree_probs {
                        e.flag(p != 255);
                        if p != 255 {
                            e.literal(8, i32::from(p));
                        }
                    }
                }
            }
        }
        e.flag(f.simple_filter);
        e.literal(6, f.filter_level);
        e.literal(3, f.sharpness);
        match f.lf_delta {
            None => e.flag(false),
            Some(None) => {
                e.flag(true);
                e.flag(false);
            }
            Some(Some(deltas)) => {
                e.flag(true);
                e.flag(true);
                for d in deltas {
                    e.flag(true);
                    e.signed(6, d);
                }
            }
        }
        e.literal(2, 0); // one token partition
        e.literal(7, f.base_q);
        for _ in 0..5 {
            e.flag(false);
        }
        e.flag(f.refresh_golden);
        e.flag(f.refresh_altref);
        if !f.refresh_golden {
            e.literal(2, f.copy_to_golden);
        }
        if !f.refresh_altref {
            e.literal(2, f.copy_to_altref);
        }
        e.flag(f.sign_bias[0]);
        e.flag(f.sign_bias[1]);
        e.flag(f.refresh_entropy);
        e.flag(f.refresh_last);
        for t in 0..4 {
            for b in 0..8 {
                for c in 0..3 {
                    for p in 0..11 {
                        let update = f
                            .coeff_updates
                            .iter()
                            .find(|u| (u.0, u.1, u.2, u.3) == (t, b, c, p));
                        e.put(COEFF_UPDATE_PROBS[t][b][c][p], update.is_some());
                        if let Some(u) = update {
                            e.literal(8, i32::from(u.4));
                            self.probs.coeff[t][b][c][p] = u.4;
                        }
                    }
                }
            }
        }
        e.flag(f.prob_skip.is_some());
        if let Some(p) = f.prob_skip {
            e.literal(8, i32::from(p));
        }
        e.literal(8, i32::from(f.prob_intra));
        e.literal(8, i32::from(f.prob_last));
        e.literal(8, i32::from(f.prob_golden));
        e.flag(f.ymode_probs.is_some());
        if let Some(p) = f.ymode_probs {
            p.iter().for_each(|&v| e.literal(8, i32::from(v)));
            self.probs.ymode = p;
        }
        e.flag(f.uv_mode_probs.is_some());
        if let Some(p) = f.uv_mode_probs {
            p.iter().for_each(|&v| e.literal(8, i32::from(v)));
            self.probs.uv_mode = p;
        }
        for comp in 0..2 {
            for i in 0..MV_PROB_COUNT {
                let update = f.mv_updates.iter().find(|u| (u.0, u.1) == (comp, i));
                e.put(MV_UPDATE_PROBS[comp][i], update.is_some());
                if let Some(&(_, _, v)) = update {
                    e.literal(7, v);
                    self.probs.mv[comp][i] = if v == 0 { 1 } else { (v << 1) as u8 };
                }
            }
        }

        // Macroblock headers here, tokens in the one token partition.
        let mut tokens = BoolEncoder::new();
        let sign_bias = [false, false, f.sign_bias[0], f.sign_bias[1]];
        let (mb_w, mb_h) = (self.mb_w, self.mb_h);
        let mut infos = vec![MbInfo::OUTSIDE; mb_w * mb_h];
        let mut y2_above = vec![false; mb_w];
        for mb_y in 0..mb_h {
            let mut y2_left = false;
            for mb_x in 0..mb_w {
                let i = mb_y * mb_w + mb_x;
                let mb = &f.mbs[i];
                if let Some(s) = &f.segmentation
                    && s.update_map
                {
                    let p = s.tree_probs;
                    e.put(p[0], mb.segment >= 2);
                    e.put(
                        if mb.segment >= 2 { p[2] } else { p[1] },
                        mb.segment & 1 == 1,
                    );
                }
                match f.prob_skip {
                    Some(p) => e.put(p, mb.skip),
                    None => assert!(!mb.skip),
                }
                let mut info = MbInfo::OUTSIDE;
                match &mb.kind {
                    Kind::Intra(y, uv) => {
                        e.put(f.prob_intra, false);
                        e.tree(&YMODE_TREE, &self.probs.ymode, usize::from(*y));
                        if *y == B_PRED {
                            for _ in 0..16 {
                                e.tree(&BMODE_TREE, &B_MODE_PROBS, 0);
                            }
                            info.mode = MbMode::BPred;
                        } else {
                            info.mode = MbMode::Intra16(*y);
                        }
                        e.tree(&UV_MODE_TREE, &self.probs.uv_mode, usize::from(*uv));
                    }
                    Kind::Inter(r, m) => {
                        e.put(f.prob_intra, true);
                        e.put(f.prob_last, *r != LAST_FRAME);
                        if *r != LAST_FRAME {
                            e.put(f.prob_golden, *r == ALTREF_FRAME);
                        }
                        info.ref_frame = *r;
                        let n = Neighbourhood {
                            infos: &infos,
                            mb_w,
                            mb_h,
                            mb_x,
                            mb_y,
                        };
                        let near = find_near_mvs(&n, *r, sign_bias);
                        let p = near.probs();
                        let best = n.clamp(near.best);
                        let (mode, mv) = match m {
                            Inter::Zero => {
                                e.put(p[0], false);
                                (MbMode::Zero, Mv::ZERO)
                            }
                            Inter::Nearest => {
                                e.put(p[0], true);
                                e.put(p[1], false);
                                (MbMode::Nearest, n.clamp(near.nearest))
                            }
                            Inter::Near => {
                                [true, true, false]
                                    .iter()
                                    .zip(p)
                                    .for_each(|(&b, p)| e.put(p, b));
                                (MbMode::Near, n.clamp(near.near))
                            }
                            Inter::New(mv) => {
                                [true, true, true, false]
                                    .iter()
                                    .zip(p)
                                    .for_each(|(&b, p)| e.put(p, b));
                                write_mv(
                                    &mut e,
                                    Mv {
                                        row: mv.row - best.row,
                                        col: mv.col - best.col,
                                    },
                                    &self.probs.mv,
                                );
                                (MbMode::New, *mv)
                            }
                            Inter::Split(split, subs) => {
                                [true, true, true, true]
                                    .iter()
                                    .zip(p)
                                    .for_each(|(&b, p)| e.put(p, b));
                                e.put(110, *split != 3);
                                if *split != 3 {
                                    e.put(111, *split != 2);
                                    if *split != 2 {
                                        e.put(150, *split == 1);
                                    }
                                }
                                assert_eq!(subs.len(), MB_SPLIT_COUNT[*split]);
                                let left_mb = if mb_x > 0 {
                                    infos[i - 1]
                                } else {
                                    MbInfo::OUTSIDE
                                };
                                let above_mb = if mb_y > 0 {
                                    infos[i - mb_w]
                                } else {
                                    MbInfo::OUTSIDE
                                };
                                let mut mvs = [Mv::ZERO; 16];
                                for (part, sub) in subs.iter().enumerate() {
                                    let k = MB_SPLITS[*split]
                                        .iter()
                                        .position(|&p| usize::from(p) == part)
                                        .unwrap();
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
                                    let p = SUB_MV_REF_PROBS[sub_mv_context(left, above)];
                                    let mv = match sub {
                                        Sub::Left => {
                                            e.put(p[0], false);
                                            left
                                        }
                                        Sub::Above => {
                                            e.put(p[0], true);
                                            e.put(p[1], false);
                                            above
                                        }
                                        Sub::Zero => {
                                            [true, true, false]
                                                .iter()
                                                .zip(p)
                                                .for_each(|(&b, p)| e.put(p, b));
                                            Mv::ZERO
                                        }
                                        Sub::New(mv) => {
                                            [true, true, true]
                                                .iter()
                                                .zip(p)
                                                .for_each(|(&b, p)| e.put(p, b));
                                            let d = Mv {
                                                row: mv.row - best.row,
                                                col: mv.col - best.col,
                                            };
                                            write_mv(&mut e, d, &self.probs.mv);
                                            *mv
                                        }
                                    };
                                    for (b, &p) in MB_SPLITS[*split].iter().enumerate() {
                                        if usize::from(p) == part {
                                            mvs[b] = mv;
                                        }
                                    }
                                }
                                info.mvs = mvs;
                                info.mv = mvs[15];
                                info.mode = MbMode::Split;
                                infos[i] = info;
                                (MbMode::Split, mvs[15])
                            }
                        };
                        if mode != MbMode::Split {
                            info.mode = mode;
                            info.mv = mv;
                            info.mvs = [mv; 16];
                        }
                    }
                }
                infos[i] = info;

                // Tokens: at most a Y2 DC value, every other block empty.
                let has_y2 = info.mode.has_y2();
                if mb.skip {
                    if has_y2 {
                        y2_above[mb_x] = false;
                        y2_left = false;
                    }
                    continue;
                }
                let coeff = &self.probs.coeff;
                if has_y2 {
                    let ctx = usize::from(y2_above[mb_x]) + usize::from(y2_left);
                    write_dc_block(&mut tokens, &coeff[1], ctx, mb.y2_dc);
                    y2_above[mb_x] = mb.y2_dc != 0;
                    y2_left = mb.y2_dc != 0;
                    for _ in 0..16 {
                        tokens.put(coeff[0][1][0][0], false); // EOB at position 1
                    }
                } else {
                    for _ in 0..16 {
                        tokens.put(coeff[3][0][0][0], false);
                    }
                }
                for _ in 0..8 {
                    tokens.put(coeff[2][0][0][0], false);
                }
            }
        }
        self.infos = infos;
        if let Some(saved) = saved {
            self.probs = saved;
        }

        let first = e.finish();
        let tokens = tokens.finish();
        let tag = 1 | f.version << 1 | u32::from(f.show) << 4 | (first.len() as u32) << 5;
        let mut out = tag.to_le_bytes()[..3].to_vec();
        out.extend(first);
        out.extend(tokens);
        out
    }
}

/// A block whose only token is `dc` at position 0 (or no token).
fn write_dc_block(e: &mut BoolEncoder, probs: &Probs, ctx: usize, dc: i32) {
    let p = &probs[0][ctx];
    if dc == 0 {
        e.put(p[0], false);
        return;
    }
    e.put(p[0], true);
    e.put(p[1], true);
    let a = dc.abs();
    match a {
        1 => e.put(p[2], false),
        2 => [true, false, false]
            .iter()
            .zip([p[2], p[3], p[4]])
            .for_each(|(&b, p)| e.put(p, b)),
        3 | 4 => [true, false, true, a == 4]
            .iter()
            .zip([p[2], p[3], p[4], p[5]])
            .for_each(|(&b, p)| e.put(p, b)),
        _ => panic!("unsupported test coefficient {dc}"),
    }
    e.flag(dc < 0);
    // End of block at position 1 (band 1), context from the size of dc.
    e.put(probs[1][if a == 1 { 1 } else { 2 }][0], false);
}

/// What a Y2 DC token alone adds to every luma pixel: dequantised, through
/// the DC-only inverse WHT and the DC-only inverse DCT (section 14).
fn y2_dc_offset(dc: i32, q: i32) -> i32 {
    let y2dc = i32::from(DC_TABLE[q as usize]) * 2;
    (((dc * y2dc + 3) >> 3) + 4) >> 3
}

// ---------------------------------------------------------------------------
// Expected results, computed directly from the definitions.

/// Section 18.3, the filter taps (repeated here so the expectation does
/// not share code with the decoder).
const SIXTAP: [[i32; 6]; 8] = [
    [0, 0, 128, 0, 0, 0],
    [0, -6, 123, 12, -1, 0],
    [2, -11, 108, 36, -8, 1],
    [0, -9, 93, 50, -6, 0],
    [3, -16, 77, 77, -16, 3],
    [0, -6, 50, 93, -9, 0],
    [1, -8, 36, 108, -11, 2],
    [0, -1, 12, 123, -6, 0],
];

/// One pixel of a plane (macroblock-aligned size `w` x `h`), seen at
/// position (`x8`, `y8`) in eighth pixels, with edges repeated.
fn sample(plane: &[u8], stride: usize, w: usize, h: usize, x8: i32, y8: i32, bilinear: bool) -> u8 {
    let px = |x: i32, y: i32| {
        i32::from(
            plane[y.clamp(0, h as i32 - 1) as usize * stride + x.clamp(0, w as i32 - 1) as usize],
        )
    };
    let (ix, iy, fx, fy) = (x8 >> 3, y8 >> 3, (x8 & 7) as usize, (y8 & 7) as usize);
    if fx == 0 && fy == 0 {
        return px(ix, iy) as u8;
    }
    if bilinear {
        let row = |y: i32| {
            ((px(ix, y) * (128 - 16 * fx as i32) + px(ix + 1, y) * 16 * fx as i32) + 64) >> 7
        };
        return ((row(iy) * (128 - 16 * fy as i32) + row(iy + 1) * 16 * fy as i32 + 64) >> 7) as u8;
    }
    let row = |y: i32| {
        let v: i32 = (0..6)
            .map(|t| px(ix - 2 + t as i32, y) * SIXTAP[fx][t])
            .sum();
        ((v + 64) >> 7).clamp(0, 255)
    };
    let v: i32 = (0..6).map(|t| row(iy - 2 + t as i32) * SIXTAP[fy][t]).sum();
    ((v + 64) >> 7).clamp(0, 255) as u8
}

/// The frame motion compensation should give: each luma pixel moved by
/// `luma_mv(x, y)` (quarter pixels), each chroma pixel by `chroma_mv(x, y)`
/// (eighths, in chroma pixel coordinates).
fn moved(
    r: &Frame,
    luma_mv: impl Fn(usize, usize) -> Mv,
    chroma_mv: impl Fn(usize, usize) -> Mv,
    bilinear: bool,
) -> Frame {
    let mut f = r.clone();
    let (lh, ch) = (r.y.len() / r.y_stride, r.u.len() / r.uv_stride);
    for y in 0..lh {
        for x in 0..r.y_stride {
            let mv = luma_mv(x, y);
            let (x8, y8) = (x as i32 * 8 + mv.col * 2, y as i32 * 8 + mv.row * 2);
            f.y[y * r.y_stride + x] = sample(&r.y, r.y_stride, r.y_stride, lh, x8, y8, bilinear);
        }
    }
    for y in 0..ch {
        for x in 0..r.uv_stride {
            let mv = chroma_mv(x, y);
            let (x8, y8) = (x as i32 * 8 + mv.col, y as i32 * 8 + mv.row);
            f.u[y * r.uv_stride + x] = sample(&r.u, r.uv_stride, r.uv_stride, ch, x8, y8, bilinear);
            f.v[y * r.uv_stride + x] = sample(&r.v, r.uv_stride, r.uv_stride, ch, x8, y8, bilinear);
        }
    }
    f
}

fn same_planes(a: &Frame, b: &Frame) -> bool {
    a.y == b.y && a.u == b.u && a.v == b.v
}

/// Index of the first differing luma sample, for failure messages.
fn first_diff(a: &Frame, b: &Frame) -> Option<(usize, usize, u8, u8)> {
    let i = a.y.iter().zip(&b.y).position(|(p, q)| p != q)?;
    Some((i % a.y_stride, i / a.y_stride, a.y[i], b.y[i]))
}

// ---------------------------------------------------------------------------
// Key frames

/// Key frames decode exactly as the WebP decoder they share code with
/// (which matches libwebp bit for bit).
#[test]
fn key_frames_match_the_webp_decoder() {
    for name in [
        "webp_lossy_q90.webp",
        "webp_lossy_q40.webp",
        "webp_lossy_q5.webp",
        "webp_lossy_flat.webp",
        "webp_lossy_1x1.webp",
        "webp_lossy_partitions.webp",
        "webp_lossy_libvpx_4_partitions.webp",
        "webp_lossy_libvpx_8_partitions.webp",
        "webp_lossy_sharp_filter.webp",
        "webp_lossy_simple_filter.webp",
    ] {
        let data = webp_vp8(name);
        let expected = slop_image::vp8::decode(&data).unwrap();
        let mut d = Decoder::new();
        let frame = d.decode(&data).unwrap().expect("key frames are shown");
        assert_eq!(
            (frame.width, frame.height),
            (expected.width, expected.height),
            "{name}"
        );
        assert_eq!(frame.y_stride, expected.y_stride, "{name}");
        assert!(
            frame.y == expected.y && frame.u == expected.u && frame.v == expected.v,
            "{name}: planes differ"
        );
        // And through RGBA too.
        let image = slop_image::decode(
            &std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../slop_image/tests/data")
                    .join(name),
            )
            .unwrap(),
        )
        .unwrap();
        if !name.contains("alpha") {
            assert_eq!(frame.to_rgba(), image.rgba, "{name}: RGBA differs");
        }
    }
}

#[test]
fn a_second_key_frame_resets_everything() {
    let mut d = Decoder::new();
    let a = d.decode(&webp_vp8("webp_lossy_q90.webp")).unwrap().unwrap();
    let b = d
        .decode(&webp_vp8("webp_lossy_flat.webp"))
        .unwrap()
        .unwrap();
    let a2 = d.decode(&webp_vp8("webp_lossy_q90.webp")).unwrap().unwrap();
    assert_eq!(*a, *a2);
    assert_ne!(*a, *b);
    assert_eq!(d.dimensions(), (a.width, a.height));
}

// ---------------------------------------------------------------------------
// Inter frames

#[test]
fn zero_motion_without_residual_repeats_the_reference() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    for _ in 0..3 {
        let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
        assert!(same_planes(&frame, &key), "{:?}", first_diff(&frame, &key));
    }
    // The same with no skip flags at all: every block codes end-of-block.
    let mut spec = Spec::uniform(
        &enc,
        Mb {
            skip: false,
            ..Mb::inter(LAST_FRAME, Inter::Zero)
        },
    );
    spec.prob_skip = None;
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    assert!(same_planes(&frame, &key));
}

#[test]
fn empty_frames_repeat_the_last_picture() {
    let (mut d, key) = keyed();
    assert_eq!(*d.decode(&[]).unwrap().unwrap(), *key);
    assert_eq!(Decoder::new().decode(&[]), Err(Error::NoKeyFrame));
}

#[test]
fn whole_pixel_motion_moves_the_picture() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    // 3 pixels right and 2 up: the picture moves left and down.
    let mv = Mv { row: -8, col: 12 };
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Nearest));
    spec.mbs[0] = Mb::inter(LAST_FRAME, Inter::New(mv));
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    // NEARESTMV everywhere else picks up the first macroblock's vector.
    assert!(enc.infos.iter().all(|i| i.mv == mv));
    let expected = moved(&key, |_, _| mv, |_, _| mv, false);
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn sub_pixel_motion_six_tap_and_bilinear() {
    for (version, bilinear) in [(0, false), (1, true), (2, true)] {
        for mv in [
            Mv { row: 1, col: 2 },
            Mv { row: -3, col: 5 },
            Mv { row: 6, col: -1 },
            Mv { row: 0, col: 3 },
        ] {
            let (mut d, key) = keyed();
            let mut enc = Encoder::new(&d);
            let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::New(mv)));
            spec.version = version;
            let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
            let expected = moved(&key, |_, _| mv, |_, _| mv, bilinear);
            assert!(
                same_planes(&frame, &expected),
                "version {version} {mv:?}: {:?}",
                first_diff(&frame, &expected)
            );
        }
    }
}

#[test]
fn version_3_uses_whole_pixel_chroma() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let mv = Mv { row: 5, col: -11 };
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::New(mv)));
    spec.version = 3;
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let chroma = Mv {
        row: 5 & !7,
        col: -11 & !7,
    };
    let expected = moved(&key, |_, _| mv, |_, _| chroma, true);
    assert!(same_planes(&frame, &expected));
}

#[test]
fn vectors_far_outside_the_frame_repeat_its_edges() {
    for mv in [
        Mv { row: -900, col: 37 },
        Mv {
            row: 1000,
            col: -1001,
        },
        Mv { row: 3, col: 1022 },
    ] {
        let (mut d, key) = keyed();
        let mut enc = Encoder::new(&d);
        let spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::New(mv)));
        let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
        let expected = moved(&key, |_, _| mv, |_, _| mv, false);
        assert!(
            same_planes(&frame, &expected),
            "{mv:?}: {:?}",
            first_diff(&frame, &expected)
        );
    }
}

#[test]
fn near_and_nearest_are_clamped_near_the_edges() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    // A long vector in the first macroblock; NEARESTMV copies it, clamped
    // so that no macroblock points more than 16 pixels outside the frame.
    let mv = Mv { row: 0, col: 1000 };
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Nearest));
    spec.mbs[0] = Mb::inter(LAST_FRAME, Inter::New(mv));
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let mb_w = enc.mb_w as i32;
    // Every candidate comes from this column or ones to the left, so it is
    // at least this column's limit.
    let clamped = |x: usize| Mv {
        row: 0,
        col: mv.col.min((mb_w - 1 - (x / 16) as i32) * 64 + 64),
    };
    // The first macroblock is NEWMV (not clamped); every other one is
    // NEARESTMV of a neighbour.
    let luma = |x: usize, y: usize| if x < 16 && y < 16 { mv } else { clamped(x) };
    let chroma = |x: usize, y: usize| luma(x * 2, y * 2);
    let expected = moved(&key, luma, chroma, false);
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn split_vectors_per_quarter() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let quarters = [
        Mv { row: 4, col: 0 },
        Mv { row: 0, col: -6 },
        Mv { row: -3, col: 2 },
        Mv { row: 7, col: 9 },
    ];
    let subs = quarters.iter().map(|&m| Sub::New(m)).collect();
    let spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Split(2, subs)));
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let quarter = |x: usize, y: usize, size: usize| {
        quarters[(x % (2 * size)) / size + 2 * ((y % (2 * size)) / size)]
    };
    let expected = moved(
        &key,
        |x, y| quarter(x, y, 8),
        |x, y| quarter(x, y, 4),
        false,
    );
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn split_halves_and_inherited_vectors() {
    // 16x8 and 8x16 splits; and a 4x4 split whose first block is coded and
    // the rest copy their left or above neighbour, so the whole macroblock
    // ends up with one vector.
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let (a, b) = (Mv { row: 2, col: 6 }, Mv { row: -5, col: 1 });
    for split in [0, 1] {
        let spec = Spec::uniform(
            &enc,
            Mb::inter(
                LAST_FRAME,
                Inter::Split(split, vec![Sub::New(a), Sub::New(b)]),
            ),
        );
        let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
        let pick = |x: usize, y: usize, half: usize| {
            let second = if split == 0 {
                y % (2 * half) >= half
            } else {
                x % (2 * half) >= half
            };
            if second { b } else { a }
        };
        let expected = moved(&key, |x, y| pick(x, y, 8), |x, y| pick(x, y, 4), false);
        assert!(
            same_planes(&frame, &expected),
            "split {split}: {:?}",
            first_diff(&frame, &expected)
        );
        d = keyed().0;
    }
    let subs = (0..16)
        .map(|k| {
            if k == 0 {
                Sub::New(a)
            } else if k < 4 {
                Sub::Left
            } else {
                Sub::Above
            }
        })
        .collect();
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    spec.mbs[0] = Mb::inter(LAST_FRAME, Inter::Split(3, subs));
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let expected = moved(
        &key,
        |x, y| if x < 16 && y < 16 { a } else { Mv::ZERO },
        |x, y| {
            if x < 8 && y < 8 { a } else { Mv::ZERO }
        },
        false,
    );
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn split_chroma_vectors_average_four_luma_vectors() {
    let m = |row, col| Mv { row, col };
    // Sums in eighths (twice the quarters) over 8, rounded half away from
    // zero.
    assert_eq!(
        split_chroma_mv([m(1, 1), m(1, 1), m(1, 1), m(1, 1)], false),
        m(1, 1)
    );
    assert_eq!(
        split_chroma_mv([m(1, -1), m(0, 0), m(0, 0), m(1, -1)], false),
        m(1, -1)
    ); // 4/8 -> 1
    assert_eq!(
        split_chroma_mv([m(1, -1), m(0, 0), m(0, 0), m(0, 0)], false),
        m(0, 0)
    ); // 2/8 -> 0
    assert_eq!(
        split_chroma_mv([m(3, -3), m(3, -3), m(3, -3), m(3, -2)], false),
        m(3, -3)
    );
    assert_eq!(
        split_chroma_mv([m(9, -9), m(9, -9), m(9, -9), m(9, -9)], true),
        m(8, -16)
    );
}

#[test]
fn golden_and_altref_references() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let zero = |enc: &Encoder, r| {
        let mut s = Spec::uniform(enc, Mb::inter(r, Inter::Zero));
        s.refresh_last = false;
        s
    };
    // Intra DC prediction with no residual, everywhere: a flat 128 frame.
    let mut flat = Spec::uniform(
        &enc,
        Mb {
            segment: 0,
            skip: true,
            kind: Kind::Intra(DC_PRED, DC_PRED),
            y2_dc: 0,
        },
    );
    flat.refresh_last = false;
    flat.refresh_golden = true;
    let f = d.decode(&enc.encode(&flat)).unwrap().unwrap();
    assert!(f.y.iter().chain(&f.u).chain(&f.v).all(|&p| p == 128));
    let is_flat = |fr: &Frame| same_planes(fr, &f);
    let is_key = |fr: &Frame| same_planes(fr, &key);

    // last = key, golden = flat, altref = key.
    assert!(is_flat(
        &d.decode(&enc.encode(&zero(&enc, GOLDEN_FRAME)))
            .unwrap()
            .unwrap()
    ));
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, LAST_FRAME)))
            .unwrap()
            .unwrap()
    ));
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));

    // Copy golden to altref and last to golden.
    let mut s = zero(&enc, LAST_FRAME);
    (s.copy_to_altref, s.copy_to_golden) = (2, 1);
    assert!(is_key(&d.decode(&enc.encode(&s)).unwrap().unwrap()));
    assert!(is_flat(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, GOLDEN_FRAME)))
            .unwrap()
            .unwrap()
    ));

    // Both copies at once: altref is copied first (from last, the key
    // frame), and golden then gets the new altref (libvpx's order), not
    // the old one (flat), nor this frame (also flat: it copies altref).
    let mut s = zero(&enc, ALTREF_FRAME);
    (s.copy_to_altref, s.copy_to_golden) = (1, 2);
    assert!(is_flat(&d.decode(&enc.encode(&s)).unwrap().unwrap()));
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, GOLDEN_FRAME)))
            .unwrap()
            .unwrap()
    ));
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));

    // A hidden frame updates the altref without being shown.
    let mut hidden = Spec::uniform(
        &enc,
        Mb {
            segment: 0,
            skip: true,
            kind: Kind::Intra(DC_PRED, DC_PRED),
            y2_dc: 0,
        },
    );
    hidden.show = false;
    (hidden.refresh_last, hidden.refresh_altref) = (false, true);
    assert_eq!(d.decode(&enc.encode(&hidden)), Ok(None));
    assert!(is_flat(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));
    // An empty frame now repeats that last shown picture.
    assert!(is_flat(&d.decode(&[]).unwrap().unwrap()));

    // The reference updated by default is last.
    let mut s = Spec::uniform(&enc, Mb::inter(ALTREF_FRAME, Inter::Zero));
    s.refresh_last = true;
    d.decode(&enc.encode(&s)).unwrap();
    assert!(is_flat(
        &d.decode(&enc.encode(&zero(&enc, LAST_FRAME)))
            .unwrap()
            .unwrap()
    ));

    // last = flat, golden = key. Refresh altref with the key frame, then
    // copy last (flat) over it.
    let mut s = zero(&enc, GOLDEN_FRAME);
    s.refresh_altref = true;
    d.decode(&enc.encode(&s)).unwrap();
    assert!(is_key(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));
    let mut s = zero(&enc, GOLDEN_FRAME);
    s.copy_to_altref = 1;
    assert!(is_key(&d.decode(&enc.encode(&s)).unwrap().unwrap()));
    assert!(is_flat(
        &d.decode(&enc.encode(&zero(&enc, ALTREF_FRAME)))
            .unwrap()
            .unwrap()
    ));
}

#[test]
fn sign_bias_flips_neighbouring_vectors() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    // Golden is the key frame too; with its sign bias set, a NEARESTMV
    // macroblock on golden next to a last-frame vector gets it negated.
    let mv = Mv { row: 6, col: -10 };
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    spec.sign_bias = [true, false];
    spec.mbs[0] = Mb::inter(LAST_FRAME, Inter::New(mv));
    spec.mbs[1] = Mb::inter(GOLDEN_FRAME, Inter::Nearest);
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let neg = Mv {
        row: -mv.row,
        col: -mv.col,
    };
    let pick = |x: usize, y: usize, s: usize| match (x / s, y / s) {
        (0, 0) => mv,
        (1, 0) => neg,
        _ => Mv::ZERO,
    };
    let expected = moved(&key, |x, y| pick(x, y, 16), |x, y| pick(x, y, 8), false);
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn near_picks_the_second_candidate() {
    // Top-left 2x2 macroblocks: a, b / a, NEARMV. For the last one, above
    // gives b (weight 2), left and above-left a (2 + 1): a is the nearest
    // and b the near vector.
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let (a, b) = (Mv { row: 3, col: -5 }, Mv { row: -6, col: 2 });
    let mb_w = enc.mb_w;
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    spec.mbs[0] = Mb::inter(LAST_FRAME, Inter::New(a));
    spec.mbs[1] = Mb::inter(LAST_FRAME, Inter::New(b));
    spec.mbs[mb_w] = Mb::inter(LAST_FRAME, Inter::New(a));
    spec.mbs[mb_w + 1] = Mb::inter(LAST_FRAME, Inter::Near);
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let pick = |x: usize, y: usize, s: usize| match (x / s, y / s) {
        (0, 0) | (0, 1) => a,
        (1, 0) | (1, 1) => b,
        _ => Mv::ZERO,
    };
    let expected = moved(&key, |x, y| pick(x, y, 16), |x, y| pick(x, y, 8), false);
    assert!(
        same_planes(&frame, &expected),
        "{:?}",
        first_diff(&frame, &expected)
    );
}

#[test]
fn intra_macroblocks_in_inter_frames() {
    // A B_PRED macroblock among inter ones, every 4x4 block B_DC_PRED, no
    // residual, in the top-left corner: it predicts from the frame edges
    // (127 above, 129 left) and its own blocks, never from the reference.
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    spec.mbs[0] = Mb {
        segment: 0,
        skip: true,
        kind: Kind::Intra(B_PRED, DC_PRED),
        y2_dc: 0,
    };
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    // First row of blocks: (4 * 127 + 4 * 129 + 4) >> 3 = 128, then 128
    // on the left too: 128. Below, 128 above and 129 left give 129, and
    // from then on 129.
    for y in 0..frame.y.len() / frame.y_stride {
        for x in 0..frame.y_stride {
            let at = y * frame.y_stride + x;
            let want = match (x < 16, y) {
                (true, 0..4) => 128,
                (true, 4..16) => 129,
                _ => key.y[at],
            };
            assert_eq!(frame.y[at], want, "({x}, {y})");
        }
    }
    // Chroma DC with no edges: 128.
    for y in 0..8 {
        assert!(
            frame.u[y * frame.uv_stride..y * frame.uv_stride + 8]
                .iter()
                .all(|&p| p == 128)
        );
    }

    // Flat intra macroblocks everywhere give a flat frame, whatever the
    // reference.
    let flat = Spec::uniform(
        &enc,
        Mb {
            segment: 0,
            skip: true,
            kind: Kind::Intra(DC_PRED, DC_PRED),
            y2_dc: 0,
        },
    );
    let frame = d.decode(&enc.encode(&flat)).unwrap().unwrap();
    assert!(
        frame
            .y
            .iter()
            .chain(&frame.u)
            .chain(&frame.v)
            .all(|&p| p == 128)
    );
    // TM_PRED from flat neighbours stays flat; H_PRED and V_PRED too.
    let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
    let modes = [
        slop_image::vp8::TM_PRED,
        slop_image::vp8::H_PRED,
        slop_image::vp8::V_PRED,
    ];
    // (Away from the frame's left and top edges, which are not flat.)
    let mb_w = enc.mb_w;
    for (i, mb) in spec
        .mbs
        .iter_mut()
        .enumerate()
        .filter(|(i, _)| i % mb_w != 0 && *i >= mb_w)
    {
        mb.kind = Kind::Intra(modes[i % 3], modes[(i + 1) % 3]);
    }
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    assert!(
        frame
            .y
            .iter()
            .chain(&frame.u)
            .chain(&frame.v)
            .all(|&p| p == 128)
    );
}

#[test]
fn y2_residual_on_inter_macroblocks() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let mut spec = Spec::uniform(
        &enc,
        Mb {
            y2_dc: 4,
            skip: false,
            ..Mb::inter(LAST_FRAME, Inter::Zero)
        },
    );
    // Alternate signs and sizes so the token contexts vary.
    for (i, mb) in spec.mbs.iter_mut().enumerate() {
        mb.y2_dc = [4, -3, 0, 2, 1][i % 5];
    }
    let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();
    let mb_w = enc.mb_w;
    for (i, mb) in spec.mbs.iter().enumerate() {
        let off = y2_dc_offset(mb.y2_dc, spec.base_q);
        let (x0, y0) = ((i % mb_w) * 16, (i / mb_w) * 16);
        for y in y0..y0 + 16 {
            for x in x0..x0 + 16 {
                let at = y * key.y_stride + x;
                assert_eq!(
                    i32::from(frame.y[at]),
                    (i32::from(key.y[at]) + off).clamp(0, 255),
                    "mb {i}"
                );
            }
        }
    }
    assert_eq!(
        (frame.u.clone(), frame.v.clone()),
        (key.u.clone(), key.v.clone())
    );
}

#[test]
fn probabilities_persist_only_when_refreshed() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let mv = Mv { row: 5, col: -6 };
    let content = |enc: &Encoder| {
        let mut s = Spec::uniform(
            enc,
            Mb {
                y2_dc: 3,
                skip: false,
                ..Mb::inter(LAST_FRAME, Inter::New(mv))
            },
        );
        s.refresh_last = false;
        s
    };
    let expected = moved(&key, |_, _| mv, |_, _| mv, false);
    let check = |frame: &Frame| {
        let off = y2_dc_offset(3, 60);
        let mut e = expected.clone();
        e.y.iter_mut()
            .for_each(|p| *p = (i32::from(*p) + off).clamp(0, 255) as u8);
        assert!(same_planes(frame, &e), "{:?}", first_diff(frame, &e));
    };
    let updates = |s: &mut Spec| {
        // Skewed probabilities for the Y2 tokens and the vector bits.
        s.coeff_updates = vec![
            (1, 0, 0, 0, 20),
            (1, 0, 0, 1, 30),
            (1, 0, 1, 2, 240),
            (1, 0, 2, 0, 9),
        ];
        s.mv_updates = vec![(0, 0, 3), (0, 2, 100), (1, 0, 0), (1, 9, 127)];
        s.ymode_probs = Some([1, 2, 3, 4]);
    };
    // Updated for one frame only, then back to the defaults.
    let mut s = content(&enc);
    updates(&mut s);
    s.refresh_entropy = false;
    check(&d.decode(&enc.encode(&s)).unwrap().unwrap());
    check(&d.decode(&enc.encode(&content(&enc))).unwrap().unwrap());
    // Updated for good.
    let mut s = content(&enc);
    updates(&mut s);
    check(&d.decode(&enc.encode(&s)).unwrap().unwrap());
    assert_eq!(enc.probs.coeff[1][0][0][0], 20);
    check(&d.decode(&enc.encode(&content(&enc))).unwrap().unwrap());
    // A key frame brings back its own (here: the defaults, or what it
    // kept).
    d.decode(&webp_vp8("webp_lossy_q90.webp")).unwrap();
    let mut enc = Encoder::new(&d);
    check(&d.decode(&enc.encode(&content(&enc))).unwrap().unwrap());
}

#[test]
fn segment_map_and_values_persist() {
    let (mut d, key) = keyed();
    let mut enc = Encoder::new(&d);
    let quant = [10, 40, 80, 127];
    let mut spec = Spec::uniform(
        &enc,
        Mb {
            y2_dc: 2,
            skip: false,
            ..Mb::inter(LAST_FRAME, Inter::Zero)
        },
    );
    spec.refresh_last = false;
    for (i, mb) in spec.mbs.iter_mut().enumerate() {
        mb.segment = (i % 4) as u8;
    }
    spec.segmentation = Some(Segmentation {
        update_map: true,
        data: Some((true, quant, [0; 4])),
        tree_probs: [128, 100, 200],
    });
    let (mb_w, mb_h) = (enc.mb_w, enc.mb_h);
    let check = |frame: &Frame, q_of: &dyn Fn(usize) -> i32| {
        for i in 0..mb_w * mb_h {
            let off = y2_dc_offset(2, q_of(i));
            let (x, y) = ((i % mb_w) * 16, (i / mb_w) * 16);
            let at = y * key.y_stride + x;
            assert_eq!(
                i32::from(frame.y[at]),
                (i32::from(key.y[at]) + off).clamp(0, 255),
                "mb {i}"
            );
        }
    };
    check(&d.decode(&enc.encode(&spec)).unwrap().unwrap(), &|i| {
        quant[i % 4]
    });
    // No map and no values this time: both carry over. The macroblocks'
    // own segment fields are not written, so scramble them.
    spec.segmentation = Some(Segmentation {
        update_map: false,
        data: None,
        tree_probs: [255; 3],
    });
    spec.mbs.iter_mut().for_each(|m| m.segment = 0);
    check(&d.decode(&enc.encode(&spec)).unwrap().unwrap(), &|i| {
        quant[i % 4]
    });
    // Deltas relative to base_q (60).
    spec.segmentation = Some(Segmentation {
        update_map: false,
        data: Some((false, [-50, 0, 5, 100], [0; 4])),
        tree_probs: [255; 3],
    });
    check(&d.decode(&enc.encode(&spec)).unwrap().unwrap(), &|i| {
        [10, 60, 65, 127][i % 4]
    });
    // Segmentation off: everything at base_q, but the map is kept.
    spec.segmentation = None;
    check(&d.decode(&enc.encode(&spec)).unwrap().unwrap(), &|_| 60);
    spec.segmentation = Some(Segmentation {
        update_map: false,
        data: None,
        tree_probs: [255; 3],
    });
    check(&d.decode(&enc.encode(&spec)).unwrap().unwrap(), &|i| {
        [10, 60, 65, 127][i % 4]
    });
}

#[test]
fn loop_filter_on_inter_frames() {
    // Filter an inter frame that copies the key frame, with the normal and
    // the simple filter, and compare with the shared filters applied to
    // the key frame with the levels the deltas give.
    for simple in [false, true] {
        let (mut d, key) = keyed();
        let mut enc = Encoder::new(&d);
        let mut spec = Spec::uniform(&enc, Mb::inter(LAST_FRAME, Inter::Zero));
        spec.mbs[1] = Mb {
            y2_dc: 1,
            skip: false,
            ..Mb::inter(LAST_FRAME, Inter::Zero)
        };
        spec.mbs[2] = Mb::inter(GOLDEN_FRAME, Inter::New(Mv::ZERO));
        spec.mbs[3] = Mb::inter(
            ALTREF_FRAME,
            Inter::Split(2, vec![Sub::Zero, Sub::Zero, Sub::Zero, Sub::Zero]),
        );
        spec.simple_filter = simple;
        spec.filter_level = 30;
        spec.sharpness = 3;
        // Reference deltas (intra, last, golden, altref), mode deltas
        // (B_PRED, ZEROMV, other vectors, SPLITMV).
        spec.lf_delta = Some(Some([0, 4, -10, 8, 0, -6, 12, 20]));
        let frame = d.decode(&enc.encode(&spec)).unwrap().unwrap();

        let mut expected = (*key).clone();
        let off = y2_dc_offset(1, 60);
        for y in 0..16 {
            for x in 16..32 {
                let at = y * expected.y_stride + x;
                expected.y[at] = (i32::from(expected.y[at]) + off).clamp(0, 255) as u8;
            }
        }
        let levels: Vec<(i32, bool)> = (0..enc.mb_w * enc.mb_h)
            .map(|i| match i {
                1 => (30 + 4 - 6, true),    // last, zero, with coefficients
                2 => (30 - 10 + 12, false), // golden, NEWMV
                3 => (30 + 8 + 20, true),   // altref, split: inner edges always
                _ => (30 + 4 - 6, false),   // last, zero, skipped
            })
            .collect();
        let infos: Vec<_> = levels
            .iter()
            .map(|&(l, inner)| filter_info(l, 3, false, inner, simple))
            .collect();
        super::loop_filter(&mut expected, &infos);
        assert!(
            same_planes(&frame, &expected),
            "simple {simple}: {:?}",
            first_diff(&frame, &expected)
        );
    }
}

#[test]
fn inter_frame_filter_thresholds() {
    let info = |level, key| filter_info(level, 0, key, true, false).info;
    // High edge variance thresholds (section 15.3): 0/1/2 on key frames,
    // 0/1/2/3 on inter frames.
    let hev = |level, key| info(level, key).hev_threshold;
    assert_eq!(
        [hev(14, true), hev(15, true), hev(39, true), hev(40, true)],
        [0, 1, 1, 2]
    );
    assert_eq!(
        [
            hev(14, false),
            hev(15, false),
            hev(20, false),
            hev(40, false)
        ],
        [0, 1, 2, 3]
    );
    // Interior limit with sharpness (section 15.2).
    let interior = |level, sharpness| {
        filter_info(level, sharpness, false, true, false)
            .info
            .interior
    };
    assert_eq!(
        [
            interior(40, 0),
            interior(40, 1),
            interior(40, 5),
            interior(1, 7)
        ],
        [40, 8, 4, 1]
    );
    let FilterInfo { limit, .. } = info(10, false);
    assert_eq!(limit, 2 * 10 + 10);
    assert_eq!(info(0, false).limit, 0);
}

// ---------------------------------------------------------------------------
// Pieces

#[test]
fn motion_vectors_round_trip() {
    for probs in [
        modes::DEFAULT_MV_PROBS,
        [[128; MV_PROB_COUNT]; 2],
        [[1; MV_PROB_COUNT]; 2],
    ] {
        let values: Vec<i32> = (-1023..=1023)
            .step_by(7)
            .chain([-8, -7, 0, 7, 8, 15, 16, 1023])
            .collect();
        let mut e = BoolEncoder::new();
        for &v in &values {
            write_mv(&mut e, Mv { row: v, col: -v }, &probs);
        }
        let data = e.finish();
        let mut br = slop_image::vp8::BoolDecoder::new(&data);
        for &v in &values {
            assert_eq!(modes::read_mv(&mut br, &probs), Mv { row: v, col: -v });
        }
    }
}

#[test]
fn near_mv_survey() {
    let mb_w = 3;
    let at = |mode, ref_frame, mv: Mv| MbInfo {
        mode,
        ref_frame,
        mv,
        mvs: [mv; 16],
        ..MbInfo::OUTSIDE
    };
    let (a, b) = (Mv { row: 4, col: 8 }, Mv { row: -2, col: 0 });
    // Above-left b, above a, left a: a twice (weight 4), b once (weight 1).
    let mut infos = vec![MbInfo::OUTSIDE; 6];
    infos[0] = at(MbMode::New, LAST_FRAME, b);
    infos[1] = at(MbMode::New, LAST_FRAME, a);
    infos[3] = at(MbMode::Nearest, LAST_FRAME, a);
    let n = Neighbourhood {
        infos: &infos,
        mb_w,
        mb_h: 2,
        mb_x: 1,
        mb_y: 1,
    };
    let near = find_near_mvs(&n, LAST_FRAME, [false; 4]);
    assert_eq!(
        (near.best, near.nearest, near.near, near.counts),
        (a, a, b, [0, 4, 1, 0])
    );
    // Intra and zero neighbours count for zero; split neighbours are
    // counted separately; on a tie the best is the nearest.
    infos[1] = at(MbMode::Split, LAST_FRAME, b);
    infos[3] = at(MbMode::Zero, GOLDEN_FRAME, Mv::ZERO);
    infos[0] = at(MbMode::Intra16(DC_PRED), INTRA_FRAME, Mv::ZERO);
    let n = Neighbourhood {
        infos: &infos,
        mb_w,
        mb_h: 2,
        mb_x: 1,
        mb_y: 1,
    };
    let near = find_near_mvs(&n, LAST_FRAME, [false; 4]);
    assert_eq!(
        (near.best, near.nearest, near.near, near.counts),
        (b, b, Mv::ZERO, [2, 2, 0, 2])
    );
    // With zero ahead, best is zero.
    infos[0] = at(MbMode::Zero, LAST_FRAME, Mv::ZERO);
    let n = Neighbourhood {
        infos: &infos,
        mb_w,
        mb_h: 2,
        mb_x: 1,
        mb_y: 1,
    };
    let near = find_near_mvs(&n, LAST_FRAME, [false; 4]);
    assert_eq!(
        (near.best, near.nearest, near.counts),
        (Mv::ZERO, b, [3, 2, 0, 2])
    );
    // Outside the frame there is nothing.
    let n = Neighbourhood {
        infos: &infos,
        mb_w,
        mb_h: 2,
        mb_x: 0,
        mb_y: 0,
    };
    assert_eq!(find_near_mvs(&n, LAST_FRAME, [false; 4]).counts, [0; 4]);
    // Clamping: at most 16 pixels (64 quarters) beyond the edges.
    let n = Neighbourhood {
        infos: &infos,
        mb_w,
        mb_h: 2,
        mb_x: 1,
        mb_y: 0,
    };
    assert_eq!(
        n.clamp(Mv {
            row: -500,
            col: 500
        }),
        Mv { row: -64, col: 128 }
    );
    assert_eq!(
        n.clamp(Mv {
            row: 500,
            col: -500
        }),
        Mv {
            row: 128,
            col: -128
        }
    );
}

#[test]
fn sub_mv_contexts() {
    let (z, a, b) = (Mv::ZERO, Mv { row: 1, col: 0 }, Mv { row: 0, col: 1 });
    assert_eq!(
        [
            sub_mv_context(a, b),
            sub_mv_context(z, b),
            sub_mv_context(a, z),
            sub_mv_context(a, a),
            sub_mv_context(z, z)
        ],
        [0, 1, 2, 3, 4]
    );
}

#[test]
fn rgba_conversion() {
    let mut f = Frame::blank(5, 3);
    f.y.fill(235);
    f.u.fill(128);
    f.v.fill(128);
    let rgba = f.to_rgba();
    assert_eq!(rgba.len(), 5 * 3 * 4);
    assert!(rgba.chunks(4).all(|p| p == [255, 255, 255, 255]));
    f.y.fill(16);
    assert!(f.to_rgba().chunks(4).all(|p| p == [0, 0, 0, 255]));
    // Too small a buffer is left alone.
    let mut small = vec![7u8; 10];
    f.to_rgba_into(&mut small);
    assert!(small.iter().all(|&b| b == 7));
}

// ---------------------------------------------------------------------------
// Malformed input

#[test]
fn bad_frames_are_errors_not_panics() {
    let mut d = Decoder::new();
    assert_eq!(d.decode(&[1, 0, 0]), Err(Error::NoKeyFrame));
    assert_eq!(d.decode(&[0, 0]), Err(Error::Truncated));
    assert_eq!(
        d.decode(&[0x10, 0, 0, 1, 2, 3, 0, 0, 0, 0]),
        Err(Error::Invalid("start code"))
    );
    assert_eq!(
        d.decode(&[0x10, 0, 0, 0x9d, 1, 0x2a, 0, 0, 1, 0]),
        Err(Error::BadDimensions)
    );
    assert_eq!(
        d.decode(&[0x0e, 0, 0]),
        Err(Error::Unsupported("version above 3"))
    );

    let key = webp_vp8("webp_lossy_q90.webp");
    // Every truncation of a key frame: an error or a picture, and the
    // decoder still works afterwards.
    for len in (0..key.len()).step_by(7) {
        let _ = d.decode(&key[..len]);
    }
    assert!(d.decode(&key).unwrap().is_some());

    // Inter frames: real ones cut short, and noise, after a key frame.
    let mut enc = Encoder::new(&d);
    let mut spec = Spec::uniform(
        &enc,
        Mb {
            y2_dc: 3,
            skip: false,
            ..Mb::inter(LAST_FRAME, Inter::New(Mv { row: 9, col: -30 }))
        },
    );
    spec.mbs[2] = Mb::inter(
        GOLDEN_FRAME,
        Inter::Split(
            3,
            (0..16).map(|i| Sub::New(Mv { row: i, col: -i })).collect(),
        ),
    );
    let inter = enc.encode(&spec);
    for len in 0..inter.len() {
        let _ = d.decode(&inter[..len]);
    }
    let mut seed = 0x1234_5678u32;
    for round in 0..300 {
        let mut noise = inter.clone();
        for _ in 0..1 + round % 8 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let i = seed as usize % noise.len();
            noise[i] ^= (seed >> 8) as u8 | 1;
        }
        let _ = d.decode(&noise);
        let mut random: Vec<u8> = (0..(seed % 200) as usize)
            .map(|i| (seed >> (i % 24)) as u8 ^ i as u8)
            .collect();
        if let Some(b) = random.first_mut() {
            *b |= 1; // an inter frame
        }
        let _ = d.decode(&random);
    }
    assert!(d.decode(&key).unwrap().is_some());
}

#[test]
fn tiny_huge_dimension_keyframe_rejected_immediately() {
    // 18-byte fuzz_media timeout repro: declares 3584x10087 keyframe with first_size=0.
    let bomb = [
        0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x00, 0x4e, 0x67, 0x67, 0x53, 0x00, 0x00, 0x53, 0x00,
        0x00, 0x00, 0x00,
    ];
    let mut d = Decoder::new();
    let t0 = std::time::Instant::now();
    assert_eq!(d.decode(&bomb), Err(Error::Truncated));
    // Same with non-zero tiny first_size=1.
    let mut bomb2 = bomb;
    bomb2[0] = 0x30; // first_size = 1
    assert_eq!(d.decode(&bomb2), Err(Error::Truncated));
    assert!(t0.elapsed() < std::time::Duration::from_secs(1));
}
