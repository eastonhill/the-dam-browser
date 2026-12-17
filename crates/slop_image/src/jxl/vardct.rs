//! VarDCT frames (ISO/IEC 18181-1 annexes C, F, G, I): the quantised LF
//! image, the block layout (transform type, quantisation, chroma from
//! luma), the entropy-coded HF coefficients, dequantisation and the
//! inverse transforms.

use std::sync::{Arc, OnceLock};

use super::Result;
use super::bits::{BitReader, BitsOffset, Bits, Val, unpack_signed};
use super::dct;
use super::entropy::{Histograms, read_context_map};
use super::frame::Planes;
use super::header::{FLAG_SKIP_ADAPTIVE_LF_SMOOTHING, FrameHeader, ImageHeader, Restoration};
use super::modular::{self, Channel, Extent, Tree};
use super::quant::{self, Matrices};
use crate::ImageError;

fn invalid(what: &'static str) -> ImageError {
    ImageError::Invalid(what)
}

fn ceil_log2(x: usize) -> u32 {
    if x <= 1 { 0 } else { usize::BITS - (x - 1).leading_zeros() }
}

/// Per transform type: blocks wide, blocks tall, coefficient order kind,
/// dequantisation table.
const STRATEGY: [(usize, usize, usize, usize); 27] = [
    (1, 1, 0, 0),
    (1, 1, 1, 1),
    (1, 1, 1, 2),
    (1, 1, 1, 3),
    (2, 2, 2, 4),
    (4, 4, 3, 5),
    (1, 2, 4, 6),
    (2, 1, 4, 6),
    (1, 4, 5, 7),
    (4, 1, 5, 7),
    (2, 4, 6, 8),
    (4, 2, 6, 8),
    (1, 1, 1, 9),
    (1, 1, 1, 9),
    (1, 1, 1, 10),
    (1, 1, 1, 10),
    (1, 1, 1, 10),
    (1, 1, 1, 10),
    (8, 8, 7, 11),
    (4, 8, 8, 12),
    (8, 4, 8, 12),
    (16, 16, 9, 13),
    (8, 16, 10, 14),
    (16, 8, 10, 14),
    (32, 32, 11, 15),
    (16, 32, 12, 16),
    (32, 16, 12, 16),
];

/// Coefficient matrix (rows, columns), wide, of each order kind.
const ORDER_SIZE: [(usize, usize); 13] =
    [(8, 8), (8, 8), (16, 16), (32, 32), (8, 16), (8, 32), (16, 32), (64, 64), (32, 64), (128, 128), (64, 128), (256, 256), (128, 256)];

/// Not a top-left block of a varblock.
const COVERED: u8 = 254;
const UNSET: u8 = 255;

/// The natural coefficient order of an order kind: LLF first in raster
/// order, then the rest by anti-diagonals (as indices into the wide matrix).
/// Natural coefficient order for transform `kind`: the low-frequency block
/// in raster order, then the rest by anti-diagonals (as indices into the wide matrix).
fn natural_order_ref(kind: usize) -> &'static [u32] {
    static T: [OnceLock<Box<[u32]>>; 13] = [const { OnceLock::new() }; 13];
    T[kind].get_or_init(|| compute_natural_order(kind).into_boxed_slice())
}

fn compute_natural_order(kind: usize) -> Vec<u32> {
    let (rows, cols) = ORDER_SIZE[kind];
    let (cy, cx) = (rows / 8, cols / 8);
    let mut llf = Vec::new();
    let mut hf = Vec::new();
    for y in 0..rows {
        for x in 0..cols {
            if y < cy && x < cx {
                llf.push((y * cols + x) as u32);
            } else {
                let sy = y * cx / cy;
                let key1 = x + sy;
                let key2 = if key1 % 2 == 0 { x as i64 - sy as i64 } else { sy as i64 - x as i64 };
                hf.push((key1, key2, (y * cols + x) as u32));
            }
        }
    }
    hf.sort_unstable();
    llf.extend(hf.into_iter().map(|t| t.2));
    llf
}

/// Non-zero HF coefficients of a group, per channel: (index, value).
pub(crate) type GroupCoeffs = [Vec<(u32, i32)>; 3];

pub(crate) struct BlockCtx {
    lf_thr: [Vec<i32>; 3],
    qf_thr: Vec<u32>,
    map: Vec<u8>,
    num: usize,
}

impl BlockCtx {
    fn read(br: &mut BitReader) -> Result<BlockCtx> {
        if br.bit() {
            const DEFAULT: [u8; 39] = [
                0, 1, 2, 2, 3, 3, 4, 5, 6, 6, 6, 6, 6, 7, 8, 9, 9, 10, 11, 12, 13, 14, 14, 14, 14, 14, 7, 8, 9, 9, 10, 11, 12,
                13, 14, 14, 14, 14, 14,
            ];
            return Ok(BlockCtx { lf_thr: [Vec::new(), Vec::new(), Vec::new()], qf_thr: Vec::new(), map: DEFAULT.to_vec(), num: 15 });
        }
        let mut lf_thr: [Vec<i32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for t in lf_thr.iter_mut() {
            let n = br.read(4);
            for _ in 0..n {
                t.push(unpack_signed(br.u32([Bits(4), BitsOffset(8, 16), BitsOffset(16, 272), BitsOffset(32, 65808)])));
            }
        }
        let nq = br.read(4);
        let qf_thr: Vec<u32> =
            (0..nq).map(|_| 1 + br.u32([Bits(2), BitsOffset(3, 4), BitsOffset(5, 12), BitsOffset(8, 44)])).collect();
        let size = 39 * (qf_thr.len() + 1) * lf_thr.iter().map(|t| t.len() + 1).product::<usize>();
        if size > 39 * 64 {
            return Err(invalid("JPEG XL: block context map too large"));
        }
        let (map, num) = read_context_map(br, size)?;
        if num > 16 {
            return Err(invalid("JPEG XL: too many block contexts"));
        }
        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
            eprintln!("jxl: block context lf {lf_thr:?} qf {qf_thr:?} map {map:?} num {num}");
        }
        Ok(BlockCtx { lf_thr, qf_thr, map, num })
    }

    fn lf_index(&self, q: [i32; 3]) -> usize {
        let mut idx = 0;
        // X outermost, then B, then Y (checked: no other order decodes a
        // file that uses LF thresholds).
        for c in [0, 2, 1] {
            let t = &self.lf_thr[c];
            idx = idx * (t.len() + 1) + t.iter().filter(|&&v| q[c] > v).count();
        }
        idx
    }

    fn get(&self, c: usize, kind: usize, qf: u32, lf_idx: usize) -> usize {
        let qi = self.qf_thr.iter().filter(|&&t| qf > t).count();
        let nlf: usize = self.lf_thr.iter().map(|t| t.len() + 1).product();
        let c = if c < 2 { c ^ 1 } else { 2 };
        let idx = ((c * 13 + kind) * (self.qf_thr.len() + 1) + qi) * nlf + lf_idx;
        self.map.get(idx).copied().unwrap_or(0) as usize
    }
}

pub(crate) struct Global {
    pub lf_dequant: [f32; 3],
    global_scale: u32,
    quant_lf: u32,
    block_ctx: BlockCtx,
    colour_factor: u32,
    pub base_correlation_x: f32,
    pub base_correlation_b: f32,
    x_lf: i32,
    b_lf: i32,
}

impl Global {
    pub(crate) fn read(br: &mut BitReader, _f: &FrameHeader) -> Result<Global> {
        let global_scale = br.u32([BitsOffset(11, 1), BitsOffset(11, 2049), BitsOffset(12, 4097), BitsOffset(16, 8193)]);
        let quant_lf = br.u32([Val(16), BitsOffset(5, 1), BitsOffset(8, 1), BitsOffset(16, 1)]);
        let block_ctx = BlockCtx::read(br)?;
        let (mut colour_factor, mut bx, mut bb, mut x_lf, mut b_lf) = (84, 0.0, 1.0, 128, 128);
        if !br.bit() {
            colour_factor = br.u32([Val(84), Val(256), BitsOffset(8, 2), BitsOffset(16, 258)]);
            bx = br.f16()?;
            bb = br.f16()?;
            x_lf = br.read(8) as i32;
            b_lf = br.read(8) as i32;
        }
        br.check()?;
        if colour_factor == 0 {
            return Err(invalid("JPEG XL: bad colour factor"));
        }
        Ok(Global {
            lf_dequant: [1.0; 3],
            global_scale,
            quant_lf,
            block_ctx,
            colour_factor,
            base_correlation_x: bx,
            base_correlation_b: bb,
            x_lf: x_lf - 128,
            b_lf: b_lf - 128,
        })
    }
}

/// Per pass: coefficient orders and the HF histograms.
struct Pass {
    /// `orders[kind]`: custom permuted `[channel]` orders, or `None` for the
    /// lazily-computed process-cached natural order.
    orders: Vec<Option<[Arc<[u32]>; 3]>>,
    hist: Histograms,
}

pub(crate) struct VarDct {
    w: usize,
    h: usize,
    bw: usize,
    bh: usize,
    group_dim: usize,
    lf_cols: usize,
    group_cols: usize,
    global_scale: f32,
    quant_lf: f32,
    lf_dequant: [f32; 3],
    block_ctx: BlockCtx,
    colour_factor: f32,
    base_x: f32,
    base_b: f32,
    x_lf: f32,
    b_lf: f32,
    qm_mul: [f32; 3],
    quant_bias: [f32; 3],
    quant_bias_num: f32,
    skip_smoothing: bool,
    /// LF image (dequantised XYB) at block resolution.
    lf: [Vec<f32>; 3],
    lf_q: Option<Vec<[i32; 3]>>,
    strategy: Vec<u8>,
    qf: Vec<u16>,
    sharp: Vec<u8>,
    /// Chroma-from-luma factors per 64x64 tile.
    ytox: Vec<i32>,
    ytob: Vec<i32>,
    tiles_w: usize,
    coeffs: [Vec<i32>; 3],
    matrices: Option<Matrices>,
    num_presets: usize,
    passes: Vec<Pass>,
    pass_shift: Vec<u32>,
    have_lf_frame: bool,
    /// Per channel (X, Y, B): log2 of the subsampling, horizontal and
    /// vertical (JPEG chroma subsampling).
    shift: [(usize, usize); 3],
}

impl VarDct {
    pub(crate) fn new(img: &ImageHeader, f: &FrameHeader, g: &Global, lf_frame: Option<&Planes>) -> Result<VarDct> {
        // The header gives each channel's sampling factor (as in JPEG); a
        // channel is subsampled by its distance from the largest.
        let (mh, mv) = f.chroma_shift.iter().fold((0, 0), |(h, v), &(a, b)| (h.max(a), v.max(b)));
        let shift: [(usize, usize); 3] = std::array::from_fn(|c| ((mh - f.chroma_shift[c].0) as usize, (mv - f.chroma_shift[c].1) as usize));
        let (w, h) = f.coded_size();
        let (w, h) = (w as usize, h as usize);
        // With subsampling the block grid covers whole blocks of every channel.
        let (bw, bh) = (w.div_ceil(8 << mh) << mh, h.div_ceil(8 << mv) << mv);
        let n = bw * bh;
        let mut lf = [vec![0f32; n], vec![0f32; n], vec![0f32; n]];
        if let Some(p) = lf_frame {
            for c in 0..3 {
                for by in 0..bh.min(p.h) {
                    for bx in 0..bw.min(p.w) {
                        lf[c][by * bw + bx] = p.planes[c][by * p.w + bx];
                    }
                }
            }
        }
        let gdim = f.group_dim as usize;
        let tiles_w = w.div_ceil(64);
        let tiles = tiles_w * h.div_ceil(64);
        let o = &img.opsin;
        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
            eprintln!(
                "vardct: x_qm {} b_qm {} gs {} qlf {} cf {} base ({}, {}) lf ({}, {}) flags {:x} restoration {:?}",
                f.x_qm_scale, f.b_qm_scale, g.global_scale, g.quant_lf, g.colour_factor, g.base_correlation_x,
                g.base_correlation_b, g.x_lf, g.b_lf, f.flags, f.restoration
            );
        }
        Ok(VarDct {
            w,
            h,
            bw,
            bh,
            group_dim: gdim,
            lf_cols: w.div_ceil(gdim * 8),
            group_cols: w.div_ceil(gdim),
            global_scale: g.global_scale as f32,
            quant_lf: g.quant_lf as f32,
            lf_dequant: g.lf_dequant,
            block_ctx: BlockCtx {
                lf_thr: g.block_ctx.lf_thr.clone(),
                qf_thr: g.block_ctx.qf_thr.clone(),
                map: g.block_ctx.map.clone(),
                num: g.block_ctx.num,
            },
            colour_factor: g.colour_factor as f32,
            base_x: g.base_correlation_x,
            base_b: g.base_correlation_b,
            x_lf: g.x_lf as f32,
            b_lf: g.b_lf as f32,
            qm_mul: if img.xyb { [0.8f32.powi(f.x_qm_scale as i32 - 2), 1.0, 0.8f32.powi(f.b_qm_scale as i32 - 2)] } else { [1.0; 3] },
            quant_bias: o.quant_bias,
            quant_bias_num: o.quant_bias_numerator,
            skip_smoothing: f.flags & FLAG_SKIP_ADAPTIVE_LF_SMOOTHING != 0 || shift != [(0, 0); 3],
            lf,
            lf_q: if g.block_ctx.lf_thr.iter().any(|t| !t.is_empty()) { Some(vec![[0; 3]; n]) } else { None },
            strategy: vec![UNSET; n],
            qf: vec![1; n],
            sharp: vec![0; n],
            ytox: vec![0; tiles],
            ytob: vec![0; tiles],
            tiles_w,
            coeffs: [vec![0; n * 64], vec![0; n * 64], vec![0; n * 64]],
            matrices: None,
            num_presets: 1,
            passes: Vec::new(),
            pass_shift: f.passes.shift.clone(),
            have_lf_frame: lf_frame.is_some(),
            shift,
        })
    }

    /// Block rectangle of an LF group: (bx0, by0, bw, bh).
    fn lf_group_rect(&self, lg: usize) -> (usize, usize, usize, usize) {
        let d = self.group_dim;
        let (x0, y0) = ((lg % self.lf_cols) * d, (lg / self.lf_cols) * d);
        (x0, y0, d.min(self.bw.saturating_sub(x0)), d.min(self.bh.saturating_sub(y0)))
    }

    pub(crate) fn read_lf_group(&mut self, br: &mut BitReader, lg: usize, tree: Option<&Tree>, max_nodes: usize) -> Result<()> {
        if self.have_lf_frame {
            return Ok(());
        }
        let (bx0, by0, gw, gh) = self.lf_group_rect(lg);
        let extra_precision = br.read(2);
        // Channel order in the stream: Y, X, B.
        const ORDER: [usize; 3] = [1, 0, 2];
        let dims = |c: usize| {
            let (hs, vs) = self.shift[c];
            (gw.div_ceil(1 << hs), gh.div_ceil(1 << vs), hs, vs)
        };
        let chans = ORDER
            .iter()
            .map(|&c| {
                let (w, h, hs, vs) = dims(c);
                Channel::new(w, h, hs as i32, vs as i32)
            })
            .collect();
        let mut img = modular::Image::new(chans, 8);
        let stream = 1 + lg as u32;
        modular::read_stream(br, &mut img, stream, tree, Extent::All, max_nodes)?;
        img.undo_transforms()?;
        let inv_gs = 65536.0 / self.global_scale;
        let base = inv_gs / self.quant_lf / (1u32 << extra_precision) as f32;
        let mul: [f32; 3] = std::array::from_fn(|c| self.lf_dequant[c] * base);
        let xf = self.base_x + self.x_lf / self.colour_factor;
        let bf = self.base_b + self.b_lf / self.colour_factor;
        for (i, ch) in img.channels.iter().enumerate().take(3) {
            let c = ORDER[i];
            let (cw, chh, hs, vs) = dims(c);
            if ch.w != cw || ch.h != chh || ch.data.len() != cw * chh {
                return Err(invalid("JPEG XL: LF channel size"));
            }
            // Subsampled channels are kept at their own block coordinates.
            for y in 0..chh {
                for x in 0..cw {
                    let q = ch.data[y * cw + x];
                    let i = ((by0 >> vs) + y) * self.bw + (bx0 >> hs) + x;
                    self.lf[c][i] = q as f32 * mul[c];
                    if let Some(lq) = self.lf_q.as_mut() {
                        lq[i][c] = q;
                    }
                }
            }
        }
        if self.shift != [(0, 0); 3] {
            // No chroma from luma between planes of different sizes.
            return Ok(());
        }
        for y in by0..by0 + gh {
            for x in bx0..bx0 + gw {
                let i = y * self.bw + x;
                let yv = self.lf[1][i];
                self.lf[0][i] += xf * yv;
                self.lf[2][i] += bf * yv;
            }
        }
        Ok(())
    }

    pub(crate) fn read_hf_metadata(&mut self, br: &mut BitReader, lg: usize, tree: Option<&Tree>, max_nodes: usize) -> Result<()> {
        let (bx0, by0, gw, gh) = self.lf_group_rect(lg);
        let nb = 1 + br.read(ceil_log2(gw * gh)) as usize;
        let (tw, th) = (gw.div_ceil(8), gh.div_ceil(8));
        let chans = vec![Channel::new(tw, th, 0, 0), Channel::new(tw, th, 0, 0), Channel::new(nb, 2, 0, 0), Channel::new(gw, gh, 0, 0)];
        let mut img = modular::Image::new(chans, 8);
        let stream = 1 + 2 * self.lf_groups() as u32 + lg as u32;
        modular::read_stream(br, &mut img, stream, tree, Extent::All, max_nodes)?;
        img.undo_transforms()?;
        let ch = &img.channels;
        if ch.len() < 4 || ch[2].w != nb || ch[3].w != gw || ch[0].w != tw {
            return Err(invalid("JPEG XL: HF metadata channels"));
        }
        let (tx0, ty0) = (bx0 / 8, by0 / 8);
        for y in 0..th {
            for x in 0..tw {
                let t = (ty0 + y) * self.tiles_w + tx0 + x;
                if let Some(v) = self.ytox.get_mut(t) {
                    *v = ch[0].data[y * tw + x];
                }
                if let Some(v) = self.ytob.get_mut(t) {
                    *v = ch[1].data[y * tw + x];
                }
            }
        }
        // Place the varblocks in raster order of their top-left blocks.
        let info = &ch[2].data;
        let mut next = 0usize;
        for y in 0..gh {
            for x in 0..gw {
                let i = (by0 + y) * self.bw + bx0 + x;
                if self.strategy[i] != UNSET {
                    continue;
                }
                if next >= nb {
                    return Err(invalid("JPEG XL: too few varblocks"));
                }
                let s = info[next];
                let q = info[nb + next];
                next += 1;
                if !(0..27).contains(&s) {
                    return Err(invalid("JPEG XL: unknown transform"));
                }
                let (cx, cy, _, _) = STRATEGY[s as usize];
                if x + cx > gw || y + cy > gh {
                    return Err(invalid("JPEG XL: varblock out of bounds"));
                }
                let qf = q.checked_add(1).filter(|&v| (1..=1 << 16).contains(&v)).ok_or(invalid("JPEG XL: bad HF multiplier"))?;
                for dy in 0..cy {
                    for dx in 0..cx {
                        let j = (by0 + y + dy) * self.bw + bx0 + x + dx;
                        if self.strategy[j] != UNSET {
                            return Err(invalid("JPEG XL: overlapping varblocks"));
                        }
                        self.strategy[j] = COVERED;
                        self.qf[j] = (qf - 1) as u16;
                    }
                }
                self.strategy[i] = s as u8;
            }
        }
        for y in 0..gh {
            for x in 0..gw {
                let v = ch[3].data[y * gw + x];
                if !(0..8).contains(&v) {
                    return Err(invalid("JPEG XL: bad sharpness"));
                }
                self.sharp[(by0 + y) * self.bw + bx0 + x] = v as u8;
            }
        }
        Ok(())
    }

    fn lf_groups(&self) -> usize {
        self.lf_cols * self.bh.div_ceil(self.group_dim)
    }

    pub(crate) fn lf_group_missing(&mut self, lg: usize) {
        // Blocks of a missing group: plain 8x8 DCTs of a flat LF.
        let (bx0, by0, gw, gh) = self.lf_group_rect(lg);
        for y in by0..by0 + gh {
            for x in bx0..bx0 + gw {
                let i = y * self.bw + x;
                if self.strategy[i] == UNSET {
                    self.strategy[i] = 0;
                }
            }
        }
    }

    pub(crate) fn finish_lf(&mut self) {
        for s in self.strategy.iter_mut() {
            if *s == UNSET {
                *s = 0;
            }
        }
        if self.skip_smoothing {
            return;
        }
        // Adaptive LF smoothing (G.?): blend each LF sample with a weighted
        // average of its neighbours where they are close to it.
        let (bw, bh) = (self.bw, self.bh);
        if bw < 3 || bh < 3 {
            return;
        }
        const W0: f32 = 0.052_262_735;
        const W1: f32 = 0.203_451_4;
        const W2: f32 = 0.033_482_92;
        let inv_gs = 65536.0 / self.global_scale;
        let mul: [f32; 3] = std::array::from_fn(|c| self.lf_dequant[c] * inv_gs / self.quant_lf);
        let src = self.lf.clone();
        let wa = |c: usize, x: usize, y: usize| -> f32 {
            let p = &src[c];
            let at = |xx: usize, yy: usize| p[yy * bw + xx];
            W0 * at(x, y)
                + W1 * (at(x - 1, y) + at(x + 1, y) + at(x, y - 1) + at(x, y + 1))
                + W2 * (at(x - 1, y - 1) + at(x + 1, y - 1) + at(x - 1, y + 1) + at(x + 1, y + 1))
        };
        for y in 1..bh - 1 {
            for x in 1..bw - 1 {
                let i = y * bw + x;
                let avg: [f32; 3] = std::array::from_fn(|c| wa(c, x, y));
                let gap = (0..3).map(|c| (avg[c] - src[c][i]).abs() / mul[c]).fold(0.5f32, f32::max);
                let factor = (3.0 - 4.0 * gap).max(0.0);
                for c in 0..3 {
                    self.lf[c][i] = (avg[c] - src[c][i]) * factor + src[c][i];
                }
            }
        }
    }

    pub(crate) fn read_hf_global(&mut self, br: &mut BitReader, _img: &ImageHeader, f: &FrameHeader, tree: Option<&modular::Tree>, max_nodes: usize) -> Result<()> {
        let num_lf = self.lf_groups() as u32;
        self.matrices = Some(Matrices::read(br, |br, i, rows, cols| {
            let chans = (0..3).map(|_| Channel::new(cols, rows, 0, 0)).collect();
            let mut img = modular::Image::new(chans, 8);
            modular::read_stream(br, &mut img, 1 + 3 * num_lf + i as u32, tree, Extent::All, max_nodes)?;
            img.undo_transforms()?;
            Ok(img.channels.into_iter().map(|c| c.data).collect())
        })?);
        let num_groups = self.group_cols * self.h.div_ceil(self.group_dim);
        self.num_presets = 1 + br.read(ceil_log2(num_groups)) as usize;
        let nctx = 495 * self.block_ctx.num * self.num_presets;
        for _ in 0..f.passes.num_passes {
            let used = br.u32([Val(0x5F), Val(0x13), Val(0), Bits(13)]);
            let mut orders: Vec<Option<[Arc<[u32]>; 3]>> = vec![None; 13];
            if used != 0 {
                let h = Histograms::read(br, 8)?;
                let mut dec = h.decoder(br)?;
                for (kind, slot) in orders.iter_mut().enumerate() {
                    if used & (1 << kind) == 0 {
                        continue;
                    }
                    let (rows, cols) = ORDER_SIZE[kind];
                    let size = rows * cols;
                    let nat = natural_order_ref(kind);
                    let mut per: [Arc<[u32]>; 3] = std::array::from_fn(|_| Arc::from([]));
                    for ch in per.iter_mut() {
                        let perm = super::header::read_permutation(br, &mut dec, size, size / 64)?;
                        *ch = perm.iter().map(|&p| nat.get(p as usize).copied().unwrap_or(0)).collect();
                    }
                    *slot = Some(per);
                }
                dec.check_final()?;
            }
            let hist = Histograms::read(br, nctx)?;
            br.check()?;
            self.passes.push(Pass { orders, hist });
        }
        Ok(())
    }

    pub(crate) fn read_pass_group(&mut self, br: &mut BitReader, p: usize, g: usize) -> Result<()> {
        let coeffs = self.decode_pass_group(br, p, g)?;
        self.add_pass_group(p, &coeffs);
        Ok(())
    }

    /// Add the coefficients `decode_pass_group` returned.
    pub(crate) fn add_pass_group(&mut self, p: usize, coeffs: &GroupCoeffs) {
        let shift = self.pass_shift.get(p).copied().unwrap_or(0);
        for (dst, list) in self.coeffs.iter_mut().zip(coeffs) {
            for &(j, v) in list {
                if let Some(d) = dst.get_mut(j as usize) {
                    *d = d.wrapping_add(v.wrapping_shl(shift));
                }
            }
        }
    }

    /// Decode the HF coefficients of pass `p` of group `g`: per channel, the
    /// index and value of each non-zero coefficient.
    pub(crate) fn decode_pass_group(&self, br: &mut BitReader, p: usize, g: usize) -> Result<GroupCoeffs> {
        let mut found: GroupCoeffs = [Vec::new(), Vec::new(), Vec::new()];
        let gd = self.group_dim / 8;
        let (gbx, gby) = ((g % self.group_cols) * gd, (g / self.group_cols) * gd);
        let gw = gd.min(self.bw.saturating_sub(gbx));
        let gh = gd.min(self.bh.saturating_sub(gby));
        let preset = br.read(ceil_log2(self.num_presets)) as usize;
        if preset >= self.num_presets {
            return Err(invalid("JPEG XL: bad HF preset"));
        }
        let Some(pass) = self.passes.get(p) else { return Err(invalid("JPEG XL: pass without HF global")) };
        let nbc = self.block_ctx.num;
        let offset = 495 * nbc * preset;
        let mut dec = pass.hist.decoder(br)?;
        let mut nzmap = [vec![0u32; gw * gh], vec![0u32; gw * gh], vec![0u32; gw * gh]];
        let subsampled = self.shift != [(0, 0); 3];
        let mut coeffs = vec![0i32; 64 * 32 * 32];
        for y in 0..gh {
            for x in 0..gw {
                let i = (gby + y) * self.bw + gbx + x;
                let s = self.strategy[i];
                if s >= 27 {
                    continue;
                }
                let (cx, cy, kind, _) = STRATEGY[s as usize];
                if subsampled && cx * cy != 1 {
                    return Err(ImageError::Unsupported("JPEG XL: large transforms with chroma subsampling"));
                }
                let ncov = cx * cy;
                let log2c = ncov.trailing_zeros();
                let size = 64 * ncov;
                let qf = u32::from(self.qf[i]) + 1;
                // Each channel's quantised LF at its own block position.
                let lf_idx = self.lf_q.as_ref().map_or(0, |q| {
                    let (bx, by) = (gbx + x, gby + y);
                    let at = |c: usize| (by >> self.shift[c].1) * self.bw + (bx >> self.shift[c].0);
                    self.block_ctx.lf_index([q[at(0)][0], q[at(1)][1], q[at(2)][2]])
                });
                for c in [1, 0, 2] {
                    // A subsampled channel has a block only where the luma
                    // block is aligned to its grid; it works in its own block
                    // coordinates.
                    let (hs, vs) = self.shift[c];
                    if ((gbx + x) & ((1 << hs) - 1)) != 0 || ((gby + y) & ((1 << vs) - 1)) != 0 {
                        continue;
                    }
                    let (x, y, gw) = (x >> hs, y >> vs, gw.div_ceil(1 << hs));
                    let gh = gh.div_ceil(1 << vs);
                    let (abx, aby) = ((gbx >> hs) + x, (gby >> vs) + y);
                    let bctx = self.block_ctx.get(c, kind, qf, lf_idx);
                    let nz = &mut nzmap[c];
                    let top = (y > 0).then(|| nz[(y - 1) * gw + x]);
                    let left = (x > 0).then(|| nz[y * gw + x - 1]);
                    let pred = match (top, left) {
                        (Some(t), Some(l)) => (t + l).div_ceil(2),
                        (Some(t), None) => t,
                        (None, Some(l)) => l,
                        (None, None) => 32,
                    };
                    let bucket = if pred < 8 {
                        pred as usize
                    } else if pred >= 64 {
                        36
                    } else {
                        4 + pred as usize / 2
                    };
                    let mut left_nz = dec.read(br, offset + bucket * nbc + bctx) as usize;
                    if left_nz > size - ncov {
                        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
                            eprintln!("jxl: group {g} block ({x},{y}) strategy {s} channel {c} non-zeros {left_nz} qf {qf} bctx {bctx} pred {pred}");
                        }
                        return Err(invalid("JPEG XL: too many non-zero coefficients"));
                    }
                    for dy in 0..cy {
                        for dx in 0..cx {
                            if y + dy < gh && x + dx < gw {
                                nz[(y + dy) * gw + x + dx] = (left_nz as u32 + ncov as u32 - 1) >> log2c;
                            }
                        }
                    }
                    if left_nz == 0 {
                        continue;
                    }
                    let zdc = offset + nbc * 37 + bctx * 458;
                    let order: &[u32] = match &pass.orders[kind] {
                        Some(custom) => &custom[c],
                        None => natural_order_ref(kind),
                    };
                    let mut prev = usize::from(left_nz <= size / 16);
                    let block = &mut coeffs[..size];
                    block.fill(0);
                    for k in ncov..size {
                        if left_nz > size - k {
                            // More non-zeros left than places for them (and contexts
                            // past the end).
                            return Err(invalid("JPEG XL: non-zero count not reached"));
                        }
                        let nzl = (left_nz + ncov - 1) >> log2c;
                        let kk = k >> log2c;
                        let ctx = (COEFF_NUM_NONZERO_CTX[nzl.min(63)] as usize + COEFF_FREQ_CTX[kk.min(63)] as usize) * 2 + prev;
                        let u = dec.read(br, zdc + ctx);
                        let v = unpack_signed(u);
                        block[order[k] as usize] = v;
                        prev = usize::from(u != 0);
                        if v != 0 {
                            left_nz -= 1;
                            if left_nz == 0 {
                                break;
                            }
                        }
                    }
                    if left_nz != 0 {
                        return Err(invalid("JPEG XL: non-zero count not reached"));
                    }
                    for (k, &v) in block.iter().enumerate() {
                        if v != 0 {
                            found[c].push((coeff_index(self.bw, abx, aby, cx, k) as u32, v));
                        }
                    }
                }
                if br.overrun() {
                    return Err(ImageError::Truncated);
                }
            }
        }
        br.check()?;
        dec.check_final()?;
        Ok(found)
    }

    /// Dequantise, add chroma from luma and the LLF, and invert the
    /// transforms into `p` (XYB).
    pub(crate) fn reconstruct(&mut self, p: &mut Planes) -> Result<()> {
        let m = self.matrices.as_ref().ok_or(invalid("JPEG XL: no dequantisation matrices"))?;
        if let Some(path) = std::env::var_os("SLOP_DEBUG_JXL_BLOCKS") {
            let mut t = format!("{} {}\n", self.bw, self.bh);
            for (i, s) in self.strategy.iter().enumerate() {
                t += &format!("{} {} {}\n", s, self.qf[i], self.sharp[i]);
            }
            let _ = std::fs::write(path, t);
        }
        // Varblocks never cross a group, so groups are independent: each is
        // reconstructed into its own buffer.
        let mut clock = std::time::Instant::now();
        let gd = (self.group_dim / 8).max(1);
        let (gcols, grows) = (self.bw.div_ceil(gd), self.bh.div_ceil(gd));
        let results: Vec<std::sync::Mutex<Option<[Vec<f32>; 3]>>> =
            (0..gcols * grows).map(|_| std::sync::Mutex::new(None)).collect();
        super::parallel((0..gcols * grows).collect(), |g| {
            let (bx0, by0) = ((g % gcols) * gd, (g / gcols) * gd);
            let (bx1, by1) = ((bx0 + gd).min(self.bw), (by0 + gd).min(self.bh));
            let stride = (bx1 - bx0) * 8;
            let n = stride * (by1 - by0) * 8;
            let mut o = [vec![0f32; n], vec![0f32; n], vec![0f32; n]];
            self.reconstruct_group(m, (bx0, bx1), (by0, by1), &mut o, stride);
            if let Ok(mut slot) = results[g].lock() {
                *slot = Some(o);
            }
        });
        super::lap("  groups", &mut clock);
        // Subsampled channels at their own resolution: (plane, width, height).
        let mut small: [Option<(Vec<f32>, usize, usize)>; 3] = std::array::from_fn(|c| {
            let (hs, vs) = self.shift[c];
            ((hs, vs) != (0, 0)).then(|| {
                let (w, h) = (self.bw.div_ceil(1 << hs) * 8, self.bh.div_ceil(1 << vs) * 8);
                (vec![0f32; w * h], w, h)
            })
        });
        for (g, slot) in results.into_iter().enumerate() {
            let Some(o) = slot.into_inner().ok().flatten() else { continue };
            let (bx0, by0) = ((g % gcols) * gd, (g / gcols) * gd);
            let stride = ((bx0 + gd).min(self.bw) - bx0) * 8;
            for (c, sm) in small.iter_mut().enumerate() {
                let Some((plane, sw, sh)) = sm.as_mut() else { continue };
                let (hs, vs) = self.shift[c];
                let (bx1, by1) = ((bx0 + gd).min(self.bw), (by0 + gd).min(self.bh));
                let (x0, y0) = ((bx0 >> hs) * 8, (by0 >> vs) * 8);
                let n = (bx1.div_ceil(1 << hs) * 8).min(*sw) - x0;
                let rows = (by1.div_ceil(1 << vs) * 8).min(*sh) - y0;
                for j in 0..rows {
                    plane[(y0 + j) * *sw + x0..(y0 + j) * *sw + x0 + n].copy_from_slice(&o[c][j * stride..j * stride + n]);
                }
            }
            // Into the planes, cut to the frame.
            let (x0, y0) = (bx0 * 8, by0 * 8);
            let fw = p.w.min(self.w);
            if x0 >= fw {
                continue;
            }
            let n = stride.min(fw - x0);
            for c in 0..3 {
                if small[c].is_some() {
                    continue;
                }
                for (j, row) in o[c].chunks(stride).enumerate() {
                    let y = y0 + j;
                    if y >= p.h.min(self.h) {
                        break;
                    }
                    p.planes[c][y * p.w + x0..y * p.w + x0 + n].copy_from_slice(&row[..n]);
                }
            }
        }
        for (c, sm) in small.into_iter().enumerate() {
            let Some((plane, sw, _)) = sm else { continue };
            let (hs, vs) = self.shift[c];
            // The channel's own size: the frame's, rounded up.
            let (cw, ch) = (self.w.div_ceil(1 << hs), self.h.div_ceil(1 << vs));
            let mut v: Vec<f32> = (0..ch).flat_map(|y| plane[y * sw..y * sw + cw].iter().copied()).collect();
            let (mut w, mut h) = (cw, ch);
            for _ in 0..hs {
                v = upsample2(&v, w, h, true);
                w *= 2;
            }
            for _ in 0..vs {
                v = upsample2(&v, w, h, false);
                h *= 2;
            }
            let (fw, fh) = (p.w.min(self.w).min(w), p.h.min(self.h).min(h));
            for y in 0..fh {
                p.planes[c][y * p.w..y * p.w + fw].copy_from_slice(&v[y * w..y * w + fw]);
            }
        }
        Ok(())
    }

    /// Reconstruct the varblocks of the group with blocks `bx0..bx1` x
    /// `by0..by1` into `out` (row stride `pw`), which starts at its corner.
    fn reconstruct_group(
        &self,
        m: &quant::Matrices,
        (bx0, bx1): (usize, usize),
        (by0, by1): (usize, usize),
        out: &mut [Vec<f32>; 3],
        pw: usize,
    ) {
        let inv_gs = 65536.0 / self.global_scale;
        let subsampled = self.shift != [(0, 0); 3];
        if subsampled {
            self.reconstruct_subsampled(m, (bx0, bx1), (by0, by1), out, pw);
        }
        let mut max_size = 64usize;
        for by in by0..by1 {
            for bx in bx0..bx1 {
                let s = self.strategy[by * self.bw + bx];
                if s < 27 {
                    let (cx, cy, _, _) = STRATEGY[s as usize];
                    max_size = max_size.max(64 * cx * cy);
                }
            }
        }
        let mut buf = [vec![0f32; max_size], vec![0f32; max_size], vec![0f32; max_size]];
        let mut tmp = vec![0f32; max_size];
        let mut scratch = dct::Scratch::default();
        for by in by0..by1 {
            for bx in bx0..bx1 {
                let i = by * self.bw + bx;
                let s = self.strategy[i];
                if s >= 27 {
                    continue;
                }
                let (cx, cy, _, table) = STRATEGY[s as usize];
                if bx + cx > bx1 || by + cy > by1 {
                    continue;
                }
                let size = 64 * cx * cy;
                let inv_qf = inv_gs / (f32::from(self.qf[i]) + 1.0);
                let tile = (by / 8) * self.tiles_w + bx / 8;
                let xf = self.base_x + self.ytox[tile] as f32 / self.colour_factor;
                let bf = self.base_b + self.ytob[tile] as f32 / self.colour_factor;
                for c in [1, 0, 2] {
                    if self.shift[c] != (0, 0) {
                        continue;
                    }
                    let b = &mut buf[c][..size];
                    let mat = &m.table(table)[c];
                    let src = &self.coeffs[c];
                    let mul = inv_qf * self.qm_mul[c];
                    let (bias1, bias_num) = (self.quant_bias[c], self.quant_bias_num);
                    for (j, (bj, mj)) in b.as_chunks_mut::<64>().0.iter_mut().zip(mat.as_chunks::<64>().0).enumerate() {
                        let at = coeff_index(self.bw, bx, by, cx, j * 64);
                        for ((v, &q), &w) in bj.iter_mut().zip(&src[at..at + 64]).zip(mj) {
                            *v = match q {
                                0 => 0.0,
                                1 | -1 => q as f32 * bias1 * w * mul,
                                _ => (q as f32 - bias_num / q as f32) * w * mul,
                            };
                        }
                    }
                }
                if !subsampled {
                    let [bx_, by_, bb_] = &mut buf;
                    for k in 0..size {
                        let y = by_[k];
                        bx_[k] += xf * y;
                        bb_[k] += bf * y;
                    }
                }
                // Coefficients are stored with the horizontal frequency as the
                // row (transposed) unless the block is wider than tall.
                let tall = cy >= cx;
                for c in 0..3 {
                    if self.shift[c] != (0, 0) {
                        continue;
                    }
                    let b = &mut buf[c][..size];
                    // LLF from the LF image.
                    if cx == 1 && cy == 1 {
                        b[0] = self.lf[c][i];
                    } else {
                        let lfb: Vec<f32> = (0..cy)
                            .flat_map(|y| (0..cx).map(move |x| (y, x)))
                            .map(|(y, x)| self.lf[c][(by + y) * self.bw + bx + x])
                            .collect();
                        let d = dct::dct2d(&lfb, cy, cx);
                        let wcols = 8 * cx.max(cy);
                        for ky in 0..cy {
                            for kx in 0..cx {
                                let v = d[ky * cx + kx] * dct::llf_scale(ky, 8 * cy) * dct::llf_scale(kx, 8 * cx);
                                let (r, col) = if tall { (kx, ky) } else { (ky, kx) };
                                b[r * wcols + col] = v;
                            }
                        }
                    }
                    let base = (by - by0) * 8 * pw + (bx - bx0) * 8;
                    let o = &mut out[c][base..];
                    let blk: &[f32; 64] = b[..64.min(size)].try_into().unwrap_or(&[0f32; 64]);
                    match s {
                        1 => dct::identity(blk, o, pw),
                        2 => dct::idct2x2(blk, o, pw),
                        3 => dct::idct4x4(blk, o, pw),
                        12 => dct::idct4x8(blk, o, pw),
                        13 => dct::idct8x4(blk, o, pw),
                        14..=17 => dct::afv(blk, s as usize - 14, o, pw),
                        _ => {
                            let (h8, w8) = (8 * cy, 8 * cx);
                            if tall {
                                // Stored transposed.
                                let (r, cl) = (8 * cx, 8 * cy);
                                let t = &mut tmp[..size];
                                for yy in 0..r {
                                    for xx in 0..cl {
                                        t[xx * r + yy] = b[yy * cl + xx];
                                    }
                                }
                                dct::idct2d_with(t, h8, w8, o, pw, &mut scratch);
                            } else {
                                dct::idct2d_with(b, h8, w8, o, pw, &mut scratch);
                            }
                        }
                    }
                }
            }
        }
    }

    /// The subsampled channels of a group (8x8 transforms only), at their
    /// own resolution, into the top-left corner of `out`.
    fn reconstruct_subsampled(
        &self,
        m: &quant::Matrices,
        (bx0, bx1): (usize, usize),
        (by0, by1): (usize, usize),
        out: &mut [Vec<f32>; 3],
        pw: usize,
    ) {
        let inv_gs = 65536.0 / self.global_scale;
        let mut blk = [0f32; 64];
        let mut scratch = dct::Scratch::default();
        for c in 0..3 {
            let (hs, vs) = self.shift[c];
            if (hs, vs) == (0, 0) {
                continue;
            }
            let (cbx0, cby0) = (bx0 >> hs, by0 >> vs);
            for cby in cby0..by1.div_ceil(1 << vs) {
                for cbx in cbx0..bx1.div_ceil(1 << hs) {
                    // The luma block that carries its transform and quantiser.
                    let i = (cby << vs) * self.bw + (cbx << hs);
                    let s = self.strategy[i];
                    if s >= 27 || STRATEGY[s as usize].0 != 1 || STRATEGY[s as usize].1 != 1 {
                        continue;
                    }
                    let table = STRATEGY[s as usize].3;
                    let mat = &m.table(table)[c];
                    let mul = inv_gs / (f32::from(self.qf[i]) + 1.0) * self.qm_mul[c];
                    let at = coeff_index(self.bw, cbx, cby, 1, 0);
                    let (bias1, bias_num) = (self.quant_bias[c], self.quant_bias_num);
                    let dequant = |q: i32, w: f32, bias1: f32, mul: f32| match q {
                        0 => 0.0,
                        1 | -1 => q as f32 * bias1 * w * mul,
                        _ => (q as f32 - bias_num / q as f32) * w * mul,
                    };
                    for ((v, &q), &w) in blk.iter_mut().zip(&self.coeffs[c][at..at + 64]).zip(mat.iter()) {
                        *v = dequant(q, w, bias1, mul);
                    }
                    // Chroma from luma: the coefficients of the luma block
                    // at the same (top-left) position, as libjxl does (the
                    // LF has none: see read_lf_group).
                    let (lbx, lby) = (cbx << hs, cby << vs);
                    let tile = (lby / 8) * self.tiles_w + lbx / 8;
                    let f = match c {
                        0 => self.base_x + self.ytox[tile] as f32 / self.colour_factor,
                        2 => self.base_b + self.ytob[tile] as f32 / self.colour_factor,
                        _ => 0.0,
                    };
                    if f != 0.0 && self.shift[1] == (0, 0) {
                        let lat = coeff_index(self.bw, lbx, lby, 1, 0);
                        let lmat = &m.table(table)[1];
                        let lmul = inv_gs / (f32::from(self.qf[i]) + 1.0) * self.qm_mul[1];
                        for ((v, &q), &w) in blk.iter_mut().zip(&self.coeffs[1][lat..lat + 64]).zip(lmat.iter()) {
                            *v += f * dequant(q, w, self.quant_bias[1], lmul);
                        }
                    }
                    blk[0] = self.lf[c][cby * self.bw + cbx];
                    let o = &mut out[c][(cby - cby0) * 8 * pw + (cbx - cbx0) * 8..];
                    match s {
                        1 => dct::identity(&blk, o, pw),
                        2 => dct::idct2x2(&blk, o, pw),
                        3 => dct::idct4x4(&blk, o, pw),
                        12 => dct::idct4x8(&blk, o, pw),
                        13 => dct::idct8x4(&blk, o, pw),
                        14..=17 => dct::afv(&blk, s as usize - 14, o, pw),
                        _ => {
                            // Stored transposed, as for full-resolution channels.
                            let t: [f32; 64] = std::array::from_fn(|k| blk[(k % 8) * 8 + k / 8]);
                            dct::idct2d_with(&t, 8, 8, o, pw, &mut scratch)
                        }
                    }
                }
            }
        }
    }

    /// Sigma of the edge-preserving filter for the 8x8 block (bx, by).
    pub(crate) fn epf_sigma(&self, bx: usize, by: usize, r: &Restoration) -> f32 {
        let Some(&s) = self.sharp.get(by * self.bw + bx) else { return 0.0 };
        let qf = f32::from(self.qf[by * self.bw + bx]) + 1.0;
        r.epf_quant_mul * r.epf_sharp_lut[s as usize] * 65536.0 / (self.global_scale * qf)
    }
}

/// Doubles a plane's width (`horizontal`) or height: each new sample is
/// 3/4 of the nearer old sample and 1/4 of the next one, repeating the edge.
fn upsample2(v: &[f32], w: usize, h: usize, horizontal: bool) -> Vec<f32> {
    if horizontal {
        let mut out = vec![0f32; w * 2 * h];
        for y in 0..h {
            let row = &v[y * w..y * w + w];
            let o = &mut out[y * 2 * w..(y + 1) * 2 * w];
            for x in 0..w {
                let (l, r) = (row[x.saturating_sub(1)], row[(x + 1).min(w - 1)]);
                o[2 * x] = 0.75 * row[x] + 0.25 * l;
                o[2 * x + 1] = 0.75 * row[x] + 0.25 * r;
            }
        }
        out
    } else {
        let mut out = vec![0f32; w * 2 * h];
        for y in 0..h {
            let (u, d) = (y.saturating_sub(1), (y + 1).min(h - 1));
            for x in 0..w {
                let m = v[y * w + x];
                out[2 * y * w + x] = 0.75 * m + 0.25 * v[u * w + x];
                out[(2 * y + 1) * w + x] = 0.75 * m + 0.25 * v[d * w + x];
            }
        }
        out
    }
}

/// Where coefficient `k` (in the wide matrix of a varblock `cx` blocks wide
/// with its top-left block at (bx, by)) is kept.
#[inline]
fn coeff_index(bw: usize, bx: usize, by: usize, cx: usize, k: usize) -> usize {
    let j = k >> 6;
    ((by + j / cx) * bw + bx + j % cx) * 64 + (k & 63)
}

const COEFF_FREQ_CTX: [u16; 64] = [
    0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 15, 16, 16, 17, 17, 18, 18, 19, 19, 20, 20, 21, 21, 22, 22, 23, 23,
    23, 23, 24, 24, 24, 24, 25, 25, 25, 25, 26, 26, 26, 26, 27, 27, 27, 27, 28, 28, 28, 28, 29, 29, 29, 29, 30, 30, 30, 30,
];

const COEFF_NUM_NONZERO_CTX: [u16; 64] = [
    0, 0, 31, 62, 62, 93, 93, 93, 93, 123, 123, 123, 123, 152, 152, 152, 152, 152, 152, 152, 152, 180, 180, 180, 180, 180, 180,
    180, 180, 180, 180, 180, 180, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206,
    206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206, 206,
];
