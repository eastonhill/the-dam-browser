//! Modular mode (ISO/IEC 18181-1 annex H): channels of integers coded with
//! a meta-adaptive (MA) context tree and predictors, under reversible
//! transforms (RCT, palette, squeeze).

use super::Result;
use super::bits::{BitReader, Bits, BitsOffset, Val, unpack_signed};
use super::entropy::{Decoder, Histograms};
use crate::ImageError;

fn invalid(what: &'static str) -> ImageError {
    ImageError::Invalid(what)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Channel {
    pub w: usize,
    pub h: usize,
    pub hshift: i32,
    pub vshift: i32,
    pub data: Vec<i32>,
}

impl Channel {
    pub(crate) fn new(w: usize, h: usize, hshift: i32, vshift: i32) -> Channel {
        Channel { w, h, hshift, vshift, data: Vec::new() }
    }

    /// Allocate the samples (zeros) if that has not been done.
    pub(crate) fn alloc(&mut self) -> Result<()> {
        if self.data.len() != self.w * self.h {
            let n = self.w.checked_mul(self.h).filter(|&n| n <= 1 << 28).ok_or(ImageError::BadDimensions)?;
            self.data = vec![0; n];
        }
        Ok(())
    }

    #[inline(always)]
    fn at(&self, x: usize, y: usize) -> i32 {
        self.data[y * self.w + x]
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WpParams {
    p1c: i64,
    p2c: i64,
    p3c: [i64; 5],
    w: [u32; 4],
}

impl Default for WpParams {
    fn default() -> Self {
        WpParams { p1c: 16, p2c: 10, p3c: [7, 7, 7, 0, 0], w: [13, 12, 12, 12] }
    }
}

impl WpParams {
    fn read(br: &mut BitReader) -> WpParams {
        if br.bit() {
            return WpParams::default();
        }
        let p1c = i64::from(br.read(5));
        let p2c = i64::from(br.read(5));
        let p3c = std::array::from_fn(|_| i64::from(br.read(5)));
        let w = std::array::from_fn(|_| br.read(4));
        WpParams { p1c, p2c, p3c, w }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Transform {
    Rct { begin: usize, kind: u32 },
    Palette { begin: usize, num_c: usize, nb_colours: usize, nb_deltas: usize, predictor: u8 },
    Squeeze { steps: Vec<SqueezeStep> },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SqueezeStep {
    horizontal: bool,
    in_place: bool,
    begin: usize,
    num_c: usize,
}

#[derive(Clone, Copy, Debug)]
enum Node {
    Split { property: u32, value: i32, left: u32, right: u32 },
    Leaf { ctx: u32, predictor: u8, offset: i32, multiplier: u32 },
}

/// An MA tree with the distributions for its leaves.
pub(crate) struct Tree {
    nodes: Vec<Node>,
    pub histograms: Histograms,
}

const NUM_PROPS: usize = 16;

impl Tree {
    /// Read a tree (with at most `max_nodes` nodes) and its histograms.
    pub(crate) fn read(br: &mut BitReader, max_nodes: usize) -> Result<Tree> {
        let h = Histograms::read(br, 6)?;
        let mut dec = h.decoder(br)?;
        let mut nodes = Vec::new();
        let mut to_decode = 1usize;
        let mut leaves = 0u32;
        while to_decode > 0 {
            if nodes.len() >= max_nodes || br.overrun() {
                return Err(if br.overrun() { ImageError::Truncated } else { invalid("JPEG XL: MA tree too large") });
            }
            to_decode -= 1;
            let property = dec.read(br, 1);
            if property == 0 {
                let predictor = dec.read(br, 2);
                if predictor > 13 {
                    return Err(invalid("JPEG XL: unknown predictor"));
                }
                let offset = unpack_signed(dec.read(br, 3));
                let mul_log = dec.read(br, 4);
                if mul_log > 30 {
                    return Err(invalid("JPEG XL: bad multiplier"));
                }
                let mul_bits = dec.read(br, 5);
                if u64::from(mul_bits) + 1 > (1u64 << (31 - mul_log)) - 1 {
                    return Err(invalid("JPEG XL: bad multiplier"));
                }
                nodes.push(Node::Leaf { ctx: leaves, predictor: predictor as u8, offset, multiplier: (mul_bits + 1) << mul_log });
                leaves += 1;
            } else {
                let property = property - 1;
                if property > (NUM_PROPS as u32 + 4 * 256) {
                    return Err(invalid("JPEG XL: unknown property"));
                }
                let value = unpack_signed(dec.read(br, 0));
                let left = (nodes.len() + to_decode + 1) as u32;
                nodes.push(Node::Split { property, value, left, right: left + 1 });
                to_decode += 2;
            }
        }
        if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
            eprintln!("tree of {} nodes: {:?}", nodes.len(), &nodes[nodes.len().saturating_sub(42)..]);
        }
        dec.check_final()?;
        let histograms = Histograms::read(br, leaves as usize)?;
        Ok(Tree { nodes, histograms })
    }

    /// The subtree that applies to a channel and stream (properties 0 and
    /// 1 are fixed for it), as a list of nodes with fixed splits removed.
    fn specialise(&self, channel: i32, stream: i32) -> Vec<Node> {
        let mut out = Vec::new();
        let mut map = vec![u32::MAX; self.nodes.len()];
        let mut stack = vec![0u32];
        // Resolve the root of each kept node through fixed splits.
        let resolve = |mut n: u32| -> u32 {
            loop {
                match self.nodes[n as usize] {
                    Node::Split { property: 0, value, left, right } => n = if channel > value { left } else { right },
                    Node::Split { property: 1, value, left, right } => n = if stream > value { left } else { right },
                    _ => return n,
                }
            }
        };
        let root = resolve(0);
        stack[0] = root;
        let mut order = Vec::new();
        while let Some(n) = stack.pop() {
            if map[n as usize] != u32::MAX {
                continue;
            }
            map[n as usize] = order.len() as u32;
            order.push(n);
            if let Node::Split { left, right, .. } = self.nodes[n as usize] {
                stack.push(resolve(right));
                stack.push(resolve(left));
            }
        }
        for &n in &order {
            out.push(match self.nodes[n as usize] {
                Node::Split { property, value, left, right } => Node::Split {
                    property,
                    value,
                    left: map[resolve(left) as usize],
                    right: map[resolve(right) as usize],
                },
                leaf => leaf,
            });
        }
        out
    }

    fn validate(&self) -> Result<()> {
        if self.nodes.iter().any(|n| matches!(n, Node::Split { left, right, .. } if *left as usize >= self.nodes.len() || *right as usize >= self.nodes.len())) {
            return Err(invalid("JPEG XL: broken MA tree"));
        }
        Ok(())
    }
}

/// The weighted (self-correcting) predictor, per channel: four
/// sub-predictors weighted by their recent errors.
struct Wp {
    p: WpParams,
    w: usize,
    /// Sub-predictor errors of the previous and the current row.
    sub_prev: [Vec<u32>; 4],
    sub_cur: [Vec<u32>; 4],
    /// Errors of the weighted prediction itself.
    true_prev: Vec<i32>,
    true_cur: Vec<i32>,
    row: usize,
    prediction: [i64; 4],
    pred: i64,
}

fn div_lookup(i: usize) -> u32 {
    (1u32 << 24) / (i as u32 + 1)
}

fn floor_log2(x: u32) -> u32 {
    31 - x.leading_zeros()
}

impl Wp {
    fn new(p: WpParams, w: usize) -> Wp {
        Wp {
            p,
            w,
            sub_prev: std::array::from_fn(|_| vec![0; w]),
            sub_cur: std::array::from_fn(|_| vec![0; w]),
            true_prev: vec![0; w],
            true_cur: vec![0; w],
            row: 0,
            prediction: [0; 4],
            pred: 0,
        }
    }

    #[inline(always)]
    fn error_weight(x: u32, maxweight: u32) -> u32 {
        let shift = (floor_log2(x.wrapping_add(1).max(1)) as i32 - 5).max(0) as u32;
        4 + ((maxweight * div_lookup((x >> shift).min(63) as usize)) >> shift)
    }

    fn start_row(&mut self, y: usize) {
        if y != self.row {
            std::mem::swap(&mut self.sub_prev, &mut self.sub_cur);
            std::mem::swap(&mut self.true_prev, &mut self.true_cur);
            self.row = y;
        }
    }

    /// Returns the prediction and the "max error" property.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn predict(&mut self, x: usize, y: usize, n: i64, w: i64, ne: i64, nw: i64, nn: i64) -> (i64, i64) {
        self.start_row(y);
        let xs = self.w;
        let mut weights = [0u32; 4];
        for (i, wt) in weights.iter_mut().enumerate() {
            let (prev, cur) = (&self.sub_prev[i], &self.sub_cur[i]);
            let e_n = if y > 0 { prev[x] } else { 0 };
            let e_w = if x > 0 { cur[x - 1] } else { 0 };
            let e_ww = if x > 1 { cur[x - 2] } else { 0 };
            let e_nw = if x > 0 && y > 0 { prev[x - 1] } else { e_n };
            let e_ne = if x + 1 < xs && y > 0 { prev[x + 1] } else { e_n };
            let mut s = e_n.wrapping_add(e_w).wrapping_add(e_nw).wrapping_add(e_ww).wrapping_add(e_ne);
            if x + 1 == xs {
                s = s.wrapping_add(e_w);
            }
            *wt = Wp::error_weight(s, self.p.w[i]);
        }
        let (n, w, ne, nw, nn) = (n << 3, w << 3, ne << 3, nw << 3, nn << 3);
        let te_w = if x > 0 { i64::from(self.true_cur[x - 1]) } else { 0 };
        let te_n = if y > 0 { i64::from(self.true_prev[x]) } else { 0 };
        let te_nw = if x > 0 && y > 0 { i64::from(self.true_prev[x - 1]) } else { te_n };
        let te_ne = if x + 1 < xs && y > 0 { i64::from(self.true_prev[x + 1]) } else { te_n };
        let sum_wn = te_n + te_w;
        let mut max_err = te_w;
        if te_n.abs() > max_err.abs() {
            max_err = te_n;
        }
        if te_nw.abs() > max_err.abs() {
            max_err = te_nw;
        }
        if te_ne.abs() > max_err.abs() {
            max_err = te_ne;
        }
        let p = &self.p;
        self.prediction[0] = w + ne - n;
        self.prediction[1] = n - (((sum_wn + te_ne) * p.p1c) >> 5);
        self.prediction[2] = w - (((sum_wn + te_nw) * p.p2c) >> 5);
        self.prediction[3] =
            n - ((te_nw * p.p3c[0] + te_n * p.p3c[1] + te_ne * p.p3c[2] + (nn - n) * p.p3c[3] + (nw - w) * p.p3c[4]) >> 5);
        // Weighted average.
        let total: u32 = weights.iter().fold(0u32, |a, &b| a.wrapping_add(b));
        let log_weight = floor_log2(total.max(1));
        let shift = log_weight.saturating_sub(4);
        for wt in weights.iter_mut() {
            *wt >>= shift;
        }
        let total: u32 = weights.iter().sum::<u32>().max(1);
        let mut sum = i64::from(total >> 1) - 1;
        for i in 0..4 {
            sum = sum.wrapping_add(self.prediction[i].wrapping_mul(i64::from(weights[i])));
        }
        let mut pred = sum.wrapping_mul(i64::from(div_lookup((total - 1).min(63) as usize))) >> 24;
        if ((te_n ^ te_w) | (te_n ^ te_nw)) <= 0 {
            let mx = w.max(ne).max(n);
            let mn = w.min(ne).min(n);
            pred = pred.clamp(mn, mx);
        }
        self.pred = pred;
        ((pred + 3) >> 3, max_err)
    }

    #[inline(always)]
    fn update(&mut self, x: usize, _y: usize, val: i64) {
        let val = val << 3;
        self.true_cur[x] = (self.pred - val).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        for i in 0..4 {
            self.sub_cur[i][x] = ((self.prediction[i] - val).unsigned_abs().wrapping_add(3) >> 3) as u32;
        }
    }
}

/// The neighbours of a sample (with the edge rules of H.?).
#[derive(Clone, Copy)]
struct Neighbours {
    n: i64,
    w: i64,
    nw: i64,
    ne: i64,
    nn: i64,
    ww: i64,
    nee: i64,
}

#[inline(always)]
fn neighbours(data: &[i32], width: usize, x: usize, y: usize) -> Neighbours {
    let row = y * width;
    let w = if x > 0 {
        data[row + x - 1]
    } else if y > 0 {
        data[row - width + x]
    } else {
        0
    } as i64;
    if y == 0 {
        let ww = if x > 1 { data[row + x - 2] as i64 } else { w };
        return Neighbours { n: w, w, nw: w, ne: w, nn: w, ww, nee: w };
    }
    let up = row - width;
    let n = data[up + x] as i64;
    let nw = if x > 0 { data[up + x - 1] as i64 } else { w };
    let ne = if x + 1 < width { data[up + x + 1] as i64 } else { n };
    let nn = if y > 1 { data[up - width + x] as i64 } else { n };
    let ww = if x > 1 { data[row + x - 2] as i64 } else { w };
    let nee = if x + 2 < width { data[up + x + 2] as i64 } else { ne };
    Neighbours { n, w, nw, ne, nn, ww, nee }
}

#[inline(always)]
fn clamped_gradient(n: i64, w: i64, nw: i64) -> i64 {
    let (lo, hi) = if n < w { (n, w) } else { (w, n) };
    (n + w - nw).clamp(lo, hi)
}

#[inline(always)]
fn predict(p: u8, nb: &Neighbours, wp: i64) -> i64 {
    match p {
        0 => 0,
        1 => nb.w,
        2 => nb.n,
        3 => (nb.w + nb.n) / 2,
        4 => {
            let pa = (nb.w - nb.nw).abs();
            let pb = (nb.n - nb.nw).abs();
            if pa < pb { nb.n } else { nb.w }
        }
        5 => clamped_gradient(nb.n, nb.w, nb.nw),
        6 => wp,
        7 => nb.ne,
        8 => nb.nw,
        9 => nb.ww,
        10 => (nb.w + nb.nw) / 2,
        11 => (nb.n + nb.nw) / 2,
        12 => (nb.n + nb.ne) / 2,
        _ => (6 * nb.n - 2 * nb.nn + 7 * nb.w + nb.ww + nb.nee + 3 * nb.ne + 8) / 16,
    }
}

/// A modular image: its channels (the first `nb_meta` of them meta
/// channels such as palettes) and the transforms still to be undone.
#[derive(Clone, Debug, Default)]
pub(crate) struct Image {
    pub channels: Vec<Channel>,
    pub nb_meta: usize,
    pub transforms: Vec<Transform>,
    pub bit_depth: u32,
    pub wp: WpParams,
}

fn read_transform(br: &mut BitReader) -> Result<Transform> {
    let begin_d = [Bits(3), BitsOffset(6, 8), BitsOffset(10, 72), BitsOffset(13, 1096)];
    match br.u32([Val(0), Val(1), Val(2), Val(3)]) {
        0 => {
            let begin = br.u32(begin_d) as usize;
            // rct_type: 6, u(2), 2 + u(4), 10 + u(6); 42 kinds in all.
            let kind = br.u32([Val(6), Bits(2), BitsOffset(4, 2), BitsOffset(6, 10)]);
            if kind >= 42 {
                return Err(invalid("JPEG XL: unknown RCT"));
            }
            Ok(Transform::Rct { begin, kind })
        }
        1 => {
            let begin = br.u32(begin_d) as usize;
            let num_c = br.u32([Val(1), Val(3), Val(4), BitsOffset(13, 1)]) as usize;
            let nb_colours = br.u32([BitsOffset(8, 0), BitsOffset(10, 256), BitsOffset(12, 1280), BitsOffset(16, 5376)]) as usize;
            let nb_deltas = br.u32([Val(0), BitsOffset(8, 1), BitsOffset(10, 257), BitsOffset(16, 1281)]) as usize;
            let predictor = br.read(4) as u8;
            if predictor > 13 {
                return Err(invalid("JPEG XL: unknown palette predictor"));
            }
            Ok(Transform::Palette { begin, num_c, nb_colours, nb_deltas, predictor })
        }
        2 => {
            let num = br.u32([Val(0), BitsOffset(4, 1), BitsOffset(6, 9), BitsOffset(8, 41)]);
            let mut steps = Vec::new();
            for _ in 0..num {
                let horizontal = br.bit();
                let in_place = br.bit();
                let begin = br.u32(begin_d) as usize;
                let num_c = br.u32([Val(1), Val(2), Val(3), BitsOffset(4, 4)]) as usize;
                steps.push(SqueezeStep { horizontal, in_place, begin, num_c });
            }
            Ok(Transform::Squeeze { steps })
        }
        _ => Err(invalid("JPEG XL: unknown modular transform")),
    }
}

fn default_squeeze(img: &Image) -> Vec<SqueezeStep> {
    let mut steps = Vec::new();
    let nb = img.channels.len() - img.nb_meta;
    let first = img.nb_meta;
    let Some(c0) = img.channels.get(first) else { return steps };
    let (mut w, mut h) = (c0.w, c0.h);
    if nb > 2 && img.channels[first + 1].w == w && img.channels[first + 1].h == h {
        steps.push(SqueezeStep { horizontal: true, in_place: false, begin: first + 1, num_c: 2 });
        steps.push(SqueezeStep { horizontal: false, in_place: false, begin: first + 1, num_c: 2 });
    }
    let wide = w > h;
    let mut s = SqueezeStep { horizontal: true, in_place: true, begin: first, num_c: nb };
    if !wide && h > 8 {
        s.horizontal = false;
        steps.push(s);
        h = h.div_ceil(2);
    }
    while w > 8 || h > 8 {
        if w > 8 {
            s.horizontal = true;
            steps.push(s);
            w = w.div_ceil(2);
        }
        if h > 8 {
            s.horizontal = false;
            steps.push(s);
            h = h.div_ceil(2);
        }
    }
    steps
}

impl Image {
    pub(crate) fn new(channels: Vec<Channel>, bit_depth: u32) -> Image {
        Image { channels, nb_meta: 0, transforms: Vec::new(), bit_depth, wp: WpParams::default() }
    }

    /// Change the channel list as a transform does when it is applied
    /// (H.6 "meta" step), so that the coded channels are known.
    fn apply_meta(&mut self, t: &mut Transform) -> Result<()> {
        let n = self.channels.len();
        match t {
            Transform::Rct { begin, .. } => {
                let b = *begin;
                if b + 3 > n || b < self.nb_meta {
                    return Err(invalid("JPEG XL: RCT channels out of range"));
                }
                let c = &self.channels[b];
                if self.channels[b + 1..b + 3].iter().any(|d| d.w != c.w || d.h != c.h || d.hshift != c.hshift || d.vshift != c.vshift) {
                    return Err(invalid("JPEG XL: RCT channels differ in size"));
                }
            }
            Transform::Palette { begin, num_c, nb_colours, .. } => {
                let (b, nc) = (*begin, *num_c);
                if nc == 0 || b + nc > n {
                    return Err(invalid("JPEG XL: palette channels out of range"));
                }
                let c = &self.channels[b];
                if self.channels[b + 1..b + nc].iter().any(|d| d.w != c.w || d.h != c.h || d.hshift != c.hshift || d.vshift != c.vshift) {
                    return Err(invalid("JPEG XL: palette channels differ in size"));
                }
                if b < self.nb_meta {
                    if b + nc > self.nb_meta {
                        return Err(invalid("JPEG XL: palette across meta channels"));
                    }
                    self.nb_meta = self.nb_meta + 2 - nc;
                } else {
                    self.nb_meta += 1;
                }
                self.channels.drain(b + 1..b + nc);
                if (*nb_colours as u64) * (nc as u64) > 1 << 26 {
                    return Err(invalid("JPEG XL: palette too large"));
                }
                self.channels.insert(0, Channel::new(*nb_colours, nc, -1, -1));
            }
            Transform::Squeeze { steps } => {
                if steps.is_empty() {
                    *steps = default_squeeze(self);
                }
                for s in steps.iter() {
                    let (b, nc) = (s.begin, s.num_c);
                    let end = b + nc;
                    if nc == 0 || end > self.channels.len() || b < self.nb_meta {
                        return Err(invalid("JPEG XL: squeeze channels out of range"));
                    }
                    let offset = if s.in_place { end } else { self.channels.len() };
                    for c in b..end {
                        let ch = &mut self.channels[c];
                        if ch.hshift > 30 || ch.vshift > 30 {
                            return Err(invalid("JPEG XL: squeezed too often"));
                        }
                        let residual = if s.horizontal {
                            let r = Channel::new(ch.w / 2, ch.h, ch.hshift + 1, ch.vshift);
                            ch.w = ch.w.div_ceil(2);
                            ch.hshift += 1;
                            r
                        } else {
                            let r = Channel::new(ch.w, ch.h / 2, ch.hshift, ch.vshift + 1);
                            ch.h = ch.h.div_ceil(2);
                            ch.vshift += 1;
                            r
                        };
                        self.channels.insert(offset + (c - b), residual);
                    }
                    if self.channels.len() > 1 << 16 {
                        return Err(invalid("JPEG XL: too many channels"));
                    }
                }
            }
        }
        Ok(())
    }

    /// Undo the transforms, last first.
    pub(crate) fn undo_transforms(&mut self) -> Result<()> {
        while let Some(t) = self.transforms.pop() {
            match t {
                Transform::Rct { begin, kind } => self.inverse_rct(begin, kind),
                Transform::Palette { begin, num_c, nb_colours, nb_deltas, predictor } => {
                    self.inverse_palette(begin, num_c, nb_colours, nb_deltas, predictor)?
                }
                Transform::Squeeze { steps } => {
                    for s in steps.iter().rev() {
                        self.inverse_squeeze(s)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn inverse_rct(&mut self, begin: usize, kind: u32) {
        let permutation = kind / 7;
        let t = kind % 7;
        let [c0, c1, c2] = &mut self.channels[begin..begin + 3] else { return };
        let n = c0.data.len().min(c1.data.len()).min(c2.data.len());
        for i in 0..n {
            let (a, b, c) = (c0.data[i], c1.data[i], c2.data[i]);
            let (r, g, bl) = if t == 6 {
                let tmp = a.wrapping_sub(c >> 1);
                let e = c.wrapping_add(tmp);
                let f = tmp.wrapping_sub(b >> 1);
                (f.wrapping_add(b), e, f)
            } else {
                let o2 = if t & 1 == 1 { c.wrapping_add(a) } else { c };
                let o1 = match t >> 1 {
                    1 => b.wrapping_add(a),
                    2 => b.wrapping_add(((i64::from(a) + i64::from(o2)) >> 1) as i32),
                    _ => b,
                };
                (a, o1, o2)
            };
            c0.data[i] = r;
            c1.data[i] = g;
            c2.data[i] = bl;
        }
        if permutation != 0 {
            let p = permutation as usize;
            let order = [p % 3, (p + 1 + p / 3) % 3, (p + 2 - p / 3) % 3];
            let taken: Vec<Channel> = self.channels[begin..begin + 3].iter_mut().map(std::mem::take).collect();
            for (i, ch) in taken.into_iter().enumerate() {
                self.channels[begin + order[i]] = ch;
            }
        }
    }

    fn inverse_palette(&mut self, begin: usize, num_c: usize, nb_colours: usize, nb_deltas: usize, predictor: u8) -> Result<()> {
        if self.channels.len() < begin + 2 {
            return Err(invalid("JPEG XL: palette channels missing"));
        }
        let palette = self.channels.remove(0);
        let index = std::mem::take(&mut self.channels[begin]);
        let bit_depth = self.bit_depth.min(24);
        let (w, h) = (index.w, index.h);
        let mut outs = Vec::with_capacity(num_c);
        for c in 0..num_c {
            let mut out = Channel::new(w, h, index.hshift, index.vshift);
            out.alloc()?;
            let mut wp = (predictor == 6 && nb_deltas > 0).then(|| Wp::new(WpParams::default(), w));
            for y in 0..h {
                for x in 0..w {
                    let i = index.data.get(y * w + x).copied().unwrap_or(0);
                    let mut v = palette_value(&palette, i, c, nb_colours, bit_depth);
                    if (i as i64) < nb_deltas as i64 {
                        let nb = neighbours(&out.data, w, x, y);
                        let wpp = match wp.as_mut() {
                            Some(wp) => wp.predict(x, y, nb.n, nb.w, nb.ne, nb.nw, nb.nn).0,
                            None => 0,
                        };
                        v = (i64::from(v) + predict(predictor, &nb, wpp)) as i32;
                    } else if let Some(wp) = wp.as_mut() {
                        let nb = neighbours(&out.data, w, x, y);
                        wp.predict(x, y, nb.n, nb.w, nb.ne, nb.nw, nb.nn);
                    }
                    if let Some(wp) = wp.as_mut() {
                        wp.update(x, y, i64::from(v));
                    }
                    out.data[y * w + x] = v;
                }
            }
            outs.push(out);
        }
        self.channels.splice(begin..begin + 1, outs);
        Ok(())
    }

    fn inverse_squeeze(&mut self, s: &SqueezeStep) -> Result<()> {
        let (b, nc) = (s.begin, s.num_c);
        let end = b + nc;
        let offset = if s.in_place { end } else { self.channels.len().checked_sub(nc).ok_or(invalid("JPEG XL: squeeze"))? };
        if end > self.channels.len() || offset + nc > self.channels.len() || offset < end {
            return Err(invalid("JPEG XL: squeeze channels missing"));
        }
        for c in b..end {
            let residual = std::mem::take(&mut self.channels[offset + c - b]);
            let avg = &mut self.channels[c];
            *avg = if s.horizontal { unsqueeze_h(avg, &residual)? } else { unsqueeze_v(avg, &residual)? };
        }
        self.channels.drain(offset..offset + nc);
        Ok(())
    }
}

fn palette_value(palette: &Channel, index: i32, c: usize, nb_colours: usize, bit_depth: u32) -> i32 {
    const DELTA: [[i16; 3]; 72] = [
        [0, 0, 0], [4, 4, 4], [11, 0, 0], [0, 0, -13], [0, -12, 0], [-10, -10, -10],
        [-18, -18, -18], [-27, -27, -27], [-18, -18, 0], [0, 0, -32], [-32, 0, 0], [-37, -37, -37],
        [0, -32, -32], [24, 24, 45], [50, 50, 50], [-45, -24, -24], [-24, -45, -45], [0, -24, -24],
        [-34, -34, 0], [-24, 0, -24], [-45, -45, -24], [64, 64, 64], [-32, 0, -32], [0, -32, 0],
        [-32, 0, 32], [-24, -45, -24], [45, 24, 45], [24, -24, -45], [-45, -24, 24], [80, 80, 80],
        [64, 0, 0], [0, 0, -64], [0, -64, -64], [-24, -24, 45], [96, 96, 96], [64, 64, 0],
        [45, -24, -24], [34, -34, 0], [112, 112, 112], [24, -45, -45], [45, 45, -24], [0, -32, 32],
        [24, -24, 45], [0, 96, 96], [45, -24, 24], [24, -45, -24], [-24, -45, 24], [0, -64, 0],
        [96, 0, 0], [128, 128, 128], [64, 0, 64], [144, 144, 144], [96, 96, 0], [-36, -36, 36],
        [45, -24, -45], [45, -45, -24], [0, 0, -96], [0, 128, 128], [0, 96, 0], [45, 24, -45],
        [-128, 0, 0], [24, -45, 24], [-45, 24, -45], [64, 0, -64], [64, -64, -64], [96, 0, 96],
        [45, -45, 45], [24, 45, -45], [64, 64, -64], [128, 128, 0], [0, 0, -128], [-24, 45, -45],
    ];
    let scale = |v: i64, denom: i64| -> i32 { (v * ((1i64 << bit_depth) - 1) / denom) as i32 };
    if index < 0 {
        if c >= 3 {
            return 0;
        }
        let mut i = -(i64::from(index) + 1);
        i %= 1 + 2 * (DELTA.len() as i64 - 1);
        let mut v = i32::from(DELTA[((i + 1) >> 1) as usize][c]);
        if i & 1 == 0 {
            v = -v;
        }
        if bit_depth > 8 {
            v = v.wrapping_mul(1 << (bit_depth - 8));
        }
        return v;
    }
    let index = index as usize;
    if index < nb_colours {
        return palette.data.get(c * palette.w + index).copied().unwrap_or(0);
    }
    if c >= 3 {
        return 0;
    }
    if index < nb_colours + 64 {
        let i = (index - nb_colours) >> (2 * c);
        return scale((i % 4) as i64, 4) + (1 << bit_depth.saturating_sub(3));
    }
    let mut i = index - nb_colours - 64;
    for _ in 0..c {
        i /= 5;
    }
    scale((i % 5) as i64, 4)
}

fn smooth_tendency(b: i64, a: i64, n: i64) -> i64 {
    let mut diff = 0;
    if b >= a && a >= n {
        diff = (4 * b - 3 * n - a + 6) / 12;
        if diff - (diff & 1) > 2 * (b - a) {
            diff = 2 * (b - a) + 1;
        }
        if diff + (diff & 1) > 2 * (a - n) {
            diff = 2 * (a - n);
        }
    } else if b <= a && a <= n {
        diff = (4 * b - 3 * n - a - 6) / 12;
        if diff + (diff & 1) < 2 * (b - a) {
            diff = 2 * (b - a) - 1;
        }
        if diff - (diff & 1) < 2 * (a - n) {
            diff = 2 * (a - n);
        }
    }
    diff
}

fn unsqueeze_h(avg: &Channel, res: &Channel) -> Result<Channel> {
    let w = avg.w + res.w;
    if res.h != avg.h || res.w > avg.w || avg.w > res.w + 1 {
        return Err(invalid("JPEG XL: squeeze residual size"));
    }
    let mut out = Channel::new(w, avg.h, avg.hshift - 1, avg.vshift);
    out.alloc()?;
    if avg.data.len() != avg.w * avg.h || res.data.len() != res.w * res.h {
        return Ok(out);
    }
    for y in 0..avg.h {
        let a = &avg.data[y * avg.w..][..avg.w];
        let r = &res.data[y * res.w..][..res.w];
        let o = &mut out.data[y * w..][..w];
        for x in 0..res.w {
            let av = i64::from(a[x]);
            let next = if x + 1 < avg.w { i64::from(a[x + 1]) } else { av };
            let left = if x > 0 { i64::from(o[2 * x - 1]) } else { av };
            let diff = i64::from(r[x]) + smooth_tendency(left, av, next);
            let first = av + diff / 2;
            o[2 * x] = first as i32;
            o[2 * x + 1] = (first - diff) as i32;
        }
        if avg.w > res.w {
            o[2 * res.w] = a[res.w];
        }
    }
    Ok(out)
}

fn unsqueeze_v(avg: &Channel, res: &Channel) -> Result<Channel> {
    let h = avg.h + res.h;
    let w = avg.w;
    if res.w != avg.w || res.h > avg.h || avg.h > res.h + 1 {
        return Err(invalid("JPEG XL: squeeze residual size"));
    }
    let mut out = Channel::new(w, h, avg.hshift, avg.vshift - 1);
    out.alloc()?;
    if avg.data.len() != avg.w * avg.h || res.data.len() != res.w * res.h {
        return Ok(out);
    }
    for y in 0..res.h {
        for x in 0..w {
            let av = i64::from(avg.data[y * w + x]);
            let next = if y + 1 < avg.h { i64::from(avg.data[(y + 1) * w + x]) } else { av };
            let top = if y > 0 { i64::from(out.data[(2 * y - 1) * w + x]) } else { av };
            let diff = i64::from(res.data[y * w + x]) + smooth_tendency(top, av, next);
            let first = av + diff / 2;
            out.data[2 * y * w + x] = first as i32;
            out.data[(2 * y + 1) * w + x] = (first - diff) as i32;
        }
    }
    if avg.h > res.h {
        let (src, dst) = (res.h * w, 2 * res.h * w);
        out.data[dst..dst + w].copy_from_slice(&avg.data[src..src + w]);
    }
    Ok(out)
}

/// How much of an image a stream holds: all of it, or (for the global
/// stream of a frame) channels up to the first that is larger than a group.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extent {
    All,
    UpToGroupSize(usize),
}

/// Read a modular stream for `img` (its channel sizes set): the header,
/// transforms, tree and samples. Returns how many of the (transformed)
/// channels were decoded.
pub(crate) fn read_stream(
    br: &mut BitReader,
    img: &mut Image,
    stream_id: u32,
    global: Option<&Tree>,
    extent: Extent,
    max_nodes: usize,
) -> Result<usize> {
    if img.channels.is_empty() {
        return Ok(0);
    }
    let use_global = br.bit();
    img.wp = WpParams::read(br);
    let nb_transforms = br.u32([Val(0), Val(1), BitsOffset(4, 2), BitsOffset(8, 18)]);
    if nb_transforms > 512 {
        return Err(invalid("JPEG XL: too many transforms"));
    }
    for _ in 0..nb_transforms {
        let mut t = read_transform(br)?;
        br.check()?;
        img.apply_meta(&mut t)?;
        img.transforms.push(t);
    }
    // Which channels are in this stream.
    let mut end = 0;
    let mut dist_multiplier = 0;
    let mut any = false;
    for (i, ch) in img.channels.iter().enumerate() {
        if let Extent::UpToGroupSize(g) = extent
            && i >= img.nb_meta
            && (ch.w > g || ch.h > g)
        {
            break;
        }
        end = i + 1;
        if ch.w > 0 && ch.h > 0 {
            any = true;
            dist_multiplier = dist_multiplier.max(ch.w);
        }
    }
    for ch in img.channels.iter_mut() {
        ch.alloc()?;
    }
    if !any {
        return Ok(end);
    }
    let own;
    let tree = if use_global {
        global.ok_or(invalid("JPEG XL: no global MA tree"))?
    } else {
        own = Tree::read(br, max_nodes)?;
        &own
    };
    tree.validate()?;
    if std::env::var_os("SLOP_DEBUG_JXL").is_some() {
        eprintln!(
            "modular stream {stream_id}: global tree {use_global}, wp {:?}, transforms {:?}, {} channels ({} decoded), tree {:?}",
            img.wp,
            img.transforms,
            img.channels.len(),
            end,
            &tree.nodes[..tree.nodes.len().min(40)]
        );
    }
    let mut dec = tree.histograms.decoder(br)?;
    dec.set_dist_multiplier(dist_multiplier as u32);
    for i in 0..end {
        if img.channels[i].w == 0 || img.channels[i].h == 0 {
            continue;
        }
        decode_channel(br, &mut dec, tree, img, i, stream_id)?;
        if br.overrun() {
            return Err(ImageError::Truncated);
        }
    }
    // A stream that decodes to the wrong values usually ends in the wrong
    // ANS state, so this catches misreads that stay inside the section.
    dec.check_final()?;
    Ok(end)
}

fn decode_channel(br: &mut BitReader, dec: &mut Decoder, tree: &Tree, img: &mut Image, index: usize, stream_id: u32) -> Result<()> {
    let nodes = tree.specialise(index as i32, stream_id as i32);
    let (before, rest) = img.channels.split_at_mut(index);
    let ch = &mut rest[0];
    let (w, h) = (ch.w, ch.h);
    // Single leaf: no properties needed.
    if let [Node::Leaf { ctx, predictor, offset, multiplier }] = nodes[..] {
        let ctx = ctx as usize;
        if predictor != 6 {
            let (offset, multiplier) = (i64::from(offset), i64::from(multiplier));
            if let Some(v) = tree.histograms.single_value(ctx) {
                let r = i64::from(unpack_signed(v)) * multiplier + offset;
                if predictor == 0 {
                    ch.data.fill(r as i32);
                    return Ok(());
                }
                for y in 0..h {
                    for x in 0..w {
                        let nb = neighbours(&ch.data, w, x, y);
                        ch.data[y * w + x] = (predict(predictor, &nb, 0) + r) as i32;
                    }
                }
                return Ok(());
            }
            match predictor {
                0 => {
                    for v in ch.data.iter_mut() {
                        *v = (i64::from(unpack_signed(dec.read(br, ctx))) * multiplier + offset) as i32;
                    }
                }
                5 => {
                    for y in 0..h {
                        for x in 0..w {
                            let r = i64::from(unpack_signed(dec.read(br, ctx))) * multiplier + offset;
                            let p = if y == 0 {
                                if x > 0 { i64::from(ch.data[x - 1]) } else { 0 }
                            } else if x == 0 {
                                i64::from(ch.data[(y - 1) * w])
                            } else {
                                let i = y * w + x;
                                clamped_gradient(i64::from(ch.data[i - w]), i64::from(ch.data[i - 1]), i64::from(ch.data[i - w - 1]))
                            };
                            ch.data[y * w + x] = (p + r) as i32;
                        }
                    }
                }
                _ => {
                    for y in 0..h {
                        for x in 0..w {
                            let r = i64::from(unpack_signed(dec.read(br, ctx))) * multiplier + offset;
                            let nb = neighbours(&ch.data, w, x, y);
                            ch.data[y * w + x] = (predict(predictor, &nb, 0) + r) as i32;
                        }
                    }
                }
            }
            return Ok(());
        }
    }
    // General case.
    let mut max_prop = 0usize;
    let mut uses_wp = false;
    for n in &nodes {
        match *n {
            Node::Split { property, .. } => {
                max_prop = max_prop.max(property as usize);
                uses_wp |= property == 15;
            }
            Node::Leaf { predictor, .. } => uses_wp |= predictor == 6,
        }
    }
    // Reference channels for properties 16 and up.
    let num_refs = if max_prop >= NUM_PROPS { (max_prop - NUM_PROPS) / 4 + 1 } else { 0 };
    let mut refs: Vec<&Channel> = Vec::new();
    for j in (0..index).rev() {
        if refs.len() >= num_refs {
            break;
        }
        let r = &before[j];
        if r.w == w && r.h == h && r.hshift == ch.hshift && r.vshift == ch.vshift && r.data.len() == w * h {
            refs.push(r);
        }
    }
    let mut props = vec![0i64; NUM_PROPS + 4 * num_refs.max(refs.len())];
    props[0] = index as i64;
    props[1] = i64::from(stream_id);
    let mut wp = uses_wp.then(|| Wp::new(img.wp, w));
    for y in 0..h {
        props[2] = y as i64;
        props[9] = 0;
        for x in 0..w {
            let nb = neighbours(&ch.data, w, x, y);
            props[3] = x as i64;
            props[4] = nb.n.abs();
            props[5] = nb.w.abs();
            props[6] = nb.n;
            props[7] = nb.w;
            props[8] = nb.w - props[9];
            props[9] = nb.w + nb.n - nb.nw;
            props[10] = nb.w - nb.nw;
            props[11] = nb.nw - nb.n;
            props[12] = nb.n - nb.ne;
            props[13] = nb.n - nb.nn;
            props[14] = nb.w - nb.ww;
            let mut wp_pred = 0;
            if let Some(wp) = wp.as_mut() {
                let (p, e) = wp.predict(x, y, nb.n, nb.w, nb.ne, nb.nw, nb.nn);
                wp_pred = p;
                props[15] = e;
            }
            for (k, r) in refs.iter().enumerate() {
                let v = i64::from(r.at(x, y));
                let left = if x > 0 { i64::from(r.at(x - 1, y)) } else { 0 };
                let top = if y > 0 { i64::from(r.at(x, y - 1)) } else { left };
                let tl = if x > 0 && y > 0 { i64::from(r.at(x - 1, y - 1)) } else { left };
                let pred = clamped_gradient(top, left, tl);
                let base = NUM_PROPS + 4 * k;
                props[base] = v.abs();
                props[base + 1] = v;
                props[base + 2] = (v - pred).abs();
                props[base + 3] = v - pred;
            }
            let mut n = 0usize;
            let (ctx, predictor, offset, multiplier) = loop {
                match nodes[n] {
                    Node::Split { property, value, left, right } => {
                        let p = props.get(property as usize).copied().unwrap_or(0);
                        n = if p > i64::from(value) { left as usize } else { right as usize };
                    }
                    Node::Leaf { ctx, predictor, offset, multiplier } => break (ctx, predictor, offset, multiplier),
                }
            };
            let r = i64::from(unpack_signed(dec.read(br, ctx as usize))) * i64::from(multiplier) + i64::from(offset);
            let v = (predict(predictor, &nb, wp_pred) + r) as i32;
            ch.data[y * w + x] = v;
            if let Some(wp) = wp.as_mut() {
                wp.update(x, y, i64::from(v));
            }
        }
    }
    Ok(())
}
