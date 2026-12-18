//! Image features (ISO/IEC 18181-1 annex K / C.4): patches copied from
//! reference frames, splines drawn along centripetal Catmull-Rom curves,
//! and synthesised noise.

use super::Result;
use super::bits::{BitReader, unpack_signed};
use super::entropy::Histograms;
use super::frame::{Planes, Refs};
use super::header::{FrameHeader, ImageHeader};
use crate::ImageError;

fn invalid(what: &'static str) -> ImageError {
    ImageError::Invalid(what)
}

#[derive(Clone, Copy, Debug)]
struct PatchBlend {
    mode: u32,
    alpha: usize,
    clamp: bool,
}

#[derive(Clone, Debug)]
struct Patch {
    reference: usize,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    /// Positions and per-channel blending (colour, then each extra channel).
    at: Vec<(i64, i64, Vec<PatchBlend>)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Patches {
    patches: Vec<Patch>,
}

impl Patches {
    pub(crate) fn read(br: &mut BitReader, img: &ImageHeader) -> Result<Patches> {
        let h = Histograms::read(br, 10)?;
        let mut dec = h.decoder(br)?;
        let num = dec.read(br, 0) as usize;
        let limit = (img.width as usize * img.height as usize).div_ceil(16).max(1 << 16);
        if num > limit {
            return Err(invalid("JPEG XL: too many patches"));
        }
        let nec = img.extra.len();
        let mut patches = Vec::with_capacity(num.min(1024));
        let mut total = 0usize;
        for _ in 0..num {
            let reference = dec.read(br, 1) as usize;
            if reference >= 4 {
                return Err(invalid("JPEG XL: bad patch reference"));
            }
            let x0 = dec.read(br, 3) as usize;
            let y0 = dec.read(br, 3) as usize;
            let w = dec.read(br, 2) as usize + 1;
            let h = dec.read(br, 2) as usize + 1;
            let count = dec.read(br, 7) as usize + 1;
            total = total.saturating_add(count);
            if total > limit || br.overrun() {
                return Err(if br.overrun() { ImageError::Truncated } else { invalid("JPEG XL: too many patches") });
            }
            let mut at = Vec::with_capacity(count.min(1024));
            let (mut px, mut py) = (0i64, 0i64);
            for j in 0..count {
                if j == 0 {
                    px = i64::from(dec.read(br, 4));
                    py = i64::from(dec.read(br, 4));
                } else {
                    px += i64::from(unpack_signed(dec.read(br, 6)));
                    py += i64::from(unpack_signed(dec.read(br, 6)));
                }
                if px < 0 || py < 0 {
                    return Err(invalid("JPEG XL: patch outside the frame"));
                }
                let mut blends = Vec::with_capacity(1 + nec);
                for _ in 0..1 + nec {
                    let mode = dec.read(br, 5);
                    if mode >= 8 {
                        return Err(invalid("JPEG XL: bad patch blend mode"));
                    }
                    let mut b = PatchBlend { mode, alpha: 0, clamp: false };
                    let uses_alpha = (4..=7).contains(&mode);
                    if uses_alpha && nec > 1 {
                        b.alpha = dec.read(br, 8) as usize;
                        if b.alpha >= nec {
                            return Err(invalid("JPEG XL: bad patch alpha channel"));
                        }
                    }
                    if uses_alpha || mode == 3 {
                        b.clamp = dec.read(br, 9) != 0;
                    }
                    blends.push(b);
                }
                at.push((px, py, blends));
            }
            patches.push(Patch { reference, x0, y0, w, h, at });
        }
        dec.check_final()?;
        br.check()?;
        Ok(Patches { patches })
    }

    pub(crate) fn apply(&self, p: &mut Planes, refs: &Refs, img: &ImageHeader) -> Result<()> {
        let nec = img.extra.len();
        for patch in &self.patches {
            let src = refs.frames[patch.reference].as_ref().ok_or(invalid("JPEG XL: patch from a missing frame"))?;
            if patch.x0.checked_add(patch.w).is_none_or(|e| e > src.w)
                || patch.y0.checked_add(patch.h).is_none_or(|e| e > src.h)
            {
                return Err(invalid("JPEG XL: patch outside its reference frame"));
            }
            for (px, py, blends) in &patch.at {
                let (px, py) = (*px as usize, *py as usize);
                if px >= p.w || py >= p.h {
                    continue;
                }
                for dy in 0..patch.h {
                    let Some(y) = py.checked_add(dy) else { break };
                    if y >= p.h {
                        break;
                    }
                    for dx in 0..patch.w {
                        let Some(x) = px.checked_add(dx) else { break };
                        if x >= p.w {
                            break;
                        }
                        let si = (patch.y0 + dy) * src.w + patch.x0 + dx;
                        let di = y * p.w + x;
                        let alpha_vals: Vec<(f32, f32)> = (0..nec)
                            .map(|e| (src.planes.get(3 + e).map_or(1.0, |pl| pl[si]), p.planes[3 + e][di]))
                            .collect();
                        for c in 0..p.planes.len().min(src.planes.len()) {
                            let b = blends[if c < 3 { 0 } else { c - 2 }];
                            let fg = src.planes[c][si];
                            let bg = p.planes[c][di];
                            let (mut fa, ba) = alpha_vals.get(b.alpha).copied().unwrap_or((1.0, 1.0));
                            if b.clamp {
                                fa = fa.clamp(0.0, 1.0);
                            }
                            let is_alpha = c >= 3 && c - 3 == b.alpha;
                            let assoc = img.extra.get(b.alpha).is_some_and(|e| e.alpha_associated);
                            let over = |fg: f32, fa: f32, bg: f32, ba: f32| -> f32 {
                                if is_alpha {
                                    fa + ba * (1.0 - fa)
                                } else if assoc {
                                    fg + bg * (1.0 - fa)
                                } else {
                                    let na = fa + ba * (1.0 - fa);
                                    if na > 0.0 { (fg * fa + bg * ba * (1.0 - fa)) / na } else { 0.0 }
                                }
                            };
                            p.planes[c][di] = match b.mode {
                                0 => bg,
                                1 => fg,
                                2 => bg + fg,
                                3 => bg * if b.clamp { fg.clamp(0.0, 1.0) } else { fg },
                                4 => over(fg, fa, bg, ba),
                                5 => over(bg, ba, fg, fa),
                                6 => bg + fg * fa,
                                _ => fg + bg * ba,
                            };
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Spline {
    points: Vec<(f32, f32)>,
    /// X, Y, B and sigma: 32 DCT coefficients each, dequantised.
    dct: [[f32; 32]; 4],
}

#[derive(Clone, Debug)]
pub(crate) struct Splines {
    splines: Vec<Spline>,
}

impl Splines {
    pub(crate) fn read(br: &mut BitReader, f: &FrameHeader) -> Result<Splines> {
        let h = Histograms::read(br, 6)?;
        let mut dec = h.decoder(br)?;
        let num = dec.read(br, 2) as usize + 1;
        let area = f.width as usize * f.height as usize;
        if num > (area / 4).clamp(1, 1 << 20) {
            return Err(invalid("JPEG XL: too many splines"));
        }
        let mut starts = Vec::with_capacity(num.min(4096));
        let (mut lx, mut ly) = (0i64, 0i64);
        for i in 0..num {
            let (x, y) = (dec.read(br, 1), dec.read(br, 1));
            if i == 0 {
                lx = i64::from(x);
                ly = i64::from(y);
            } else {
                lx = lx.wrapping_add(i64::from(unpack_signed(x)));
                ly = ly.wrapping_add(i64::from(unpack_signed(y)));
            }
            if br.overrun() {
                return Err(ImageError::Truncated);
            }
            starts.push((lx, ly));
        }
        let qa = unpack_signed(dec.read(br, 0)) as f32;
        let inv_qa = if qa >= 0.0 { 1.0 / (1.0 + qa / 8.0) } else { 1.0 - qa / 8.0 };
        const CHANNEL_WEIGHT: [f32; 4] = [0.0042, 0.075, 0.07, 0.3333];
        let mut splines = Vec::with_capacity(num.min(4096));
        let mut total_points = 0usize;
        for &(sx, sy) in &starts {
            let ncp = dec.read(br, 3) as usize;
            total_points = total_points.saturating_add(ncp + 1);
            if total_points > area.max(1 << 16) || br.overrun() {
                return Err(if br.overrun() { ImageError::Truncated } else { invalid("JPEG XL: too many spline points") });
            }
            let mut points = vec![(sx as f32, sy as f32)];
            let (mut cx, mut cy) = (sx, sy);
            let (mut dx, mut dy) = (0i64, 0i64);
            for _ in 0..ncp {
                dx += i64::from(unpack_signed(dec.read(br, 4)));
                dy += i64::from(unpack_signed(dec.read(br, 4)));
                cx += dx;
                cy += dy;
                points.push((cx as f32, cy as f32));
            }
            let mut dct = [[0f32; 32]; 4];
            for (c, row) in dct.iter_mut().enumerate() {
                for v in row.iter_mut() {
                    *v = unpack_signed(dec.read(br, 5)) as f32 * CHANNEL_WEIGHT[c] * inv_qa;
                }
            }
            splines.push(Spline { points, dct });
        }
        dec.check_final()?;
        br.check()?;
        Ok(Splines { splines })
    }

    pub(crate) fn draw(&self, p: &mut Planes, (y_to_x, y_to_b): (f32, f32)) {
        for s in &self.splines {
            let mut dct = s.dct;
            for i in 0..32 {
                dct[0][i] += y_to_x * dct[1][i];
                dct[2][i] += y_to_b * dct[1][i];
            }
            draw_spline(p, &s.points, &dct);
        }
    }
}

fn continuous_idct(dct: &[f32; 32], t: f32) -> f32 {
    let mut r = dct[0];
    for (k, &d) in dct.iter().enumerate().skip(1) {
        r += std::f32::consts::SQRT_2 * d * (k as f32 * std::f32::consts::PI / 32.0 * (t + 0.5)).cos();
    }
    r
}

fn erf(x: f32) -> f32 {
    // Abramowitz and Stegun 7.1.26.
    let s = x.signum();
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * (-x * x).exp();
    s * y
}

fn draw_spline(p: &mut Planes, cps: &[(f32, f32)], dct: &[[f32; 32]; 4]) {
    // Catmull-Rom (centripetal) through the control points.
    let mut pts = Vec::new();
    if cps.len() == 1 {
        pts.push(cps[0]);
    } else {
        let n = cps.len();
        let mut ext = Vec::with_capacity(n + 2);
        ext.push((2.0 * cps[0].0 - cps[1].0, 2.0 * cps[0].1 - cps[1].1));
        ext.extend_from_slice(cps);
        ext.push((2.0 * cps[n - 1].0 - cps[n - 2].0, 2.0 * cps[n - 1].1 - cps[n - 2].1));
        for win in ext.windows(4) {
            pts.push(win[1]);
            let mut t = [0f32; 4];
            for k in 1..4 {
                let d = ((win[k].0 - win[k - 1].0).powi(2) + (win[k].1 - win[k - 1].1).powi(2)).powf(0.25);
                t[k] = t[k - 1] + d;
            }
            if t[2] <= t[1] {
                continue;
            }
            for step in 1..16 {
                let tt = t[1] + (t[2] - t[1]) * step as f32 / 16.0;
                let lerp = |a: (f32, f32), b: (f32, f32), f: f32| (a.0 + f * (b.0 - a.0), a.1 + f * (b.1 - a.1));
                let frac = |num: f32, den: f32| if den.abs() < 1e-12 { 0.0 } else { num / den };
                let a: [(f32, f32); 3] = std::array::from_fn(|k| lerp(win[k], win[k + 1], frac(tt - t[k], t[k + 1] - t[k])));
                let b: [(f32, f32); 2] = std::array::from_fn(|k| lerp(a[k], a[k + 1], frac(tt - t[k], t[k + 2] - t[k])));
                pts.push(lerp(b[0], b[1], frac(tt - t[1], t[2] - t[1])));
            }
        }
        pts.push(cps[n - 1]);
    }
    // Sample the polyline every unit of arc length.
    let mut samples = vec![(pts[0], 1.0f32)];
    let mut carried = 0.0f32;
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let seg = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let mut pos = 1.0 - carried;
        while pos <= seg {
            let f = pos / seg;
            samples.push(((a.0 + f * (b.0 - a.0), a.1 + f * (b.1 - a.1)), 1.0));
            pos += 1.0;
        }
        carried = seg - (pos - 1.0);
        if samples.len() > 1 << 20 {
            break;
        }
    }
    if carried > 1e-3 {
        samples.push((*pts.last().unwrap(), carried));
    }
    // A spline of no length (one point) draws nothing, as in libjxl.
    if samples.len() < 2 {
        return;
    }
    // The arc length: unit steps, and the remainder to the last point.
    let total = samples.iter().skip(1).map(|s| s.1).sum::<f32>().max(1e-6);
    let mut arc = 0.0;
    for (i, &((x, y), d)) in samples.iter().enumerate() {
        if i > 0 {
            arc += d;
        }
        let t = 31.0 * (arc / total).min(1.0);
        let sigma = continuous_idct(&dct[3], t);
        // A negative sigma is used as it is: the spline then subtracts
        // (measured against libjxl; taking its magnitude does not match).
        if sigma.is_nan() || sigma.abs() <= 1e-6 {
            continue;
        }
        let colour = [continuous_idct(&dct[0], t), continuous_idct(&dct[1], t), continuous_idct(&dct[2], t)];
        let radius = (-2.0 * sigma * sigma * (0.1f32).ln()).sqrt() * 2.0;
        let s2s = std::f32::consts::SQRT_2 * sigma;
        let (x0, x1) = ((x - radius).floor().max(0.0) as usize, ((x + radius).ceil().max(0.0) as usize).min(p.w.saturating_sub(1)));
        let (y0, y1) = ((y - radius).floor().max(0.0) as usize, ((y + radius).ceil().max(0.0) as usize).min(p.h.saturating_sub(1)));
        if p.w == 0 || p.h == 0 || x0 > x1 || y0 > y1 {
            continue;
        }
        for py in y0..=y1 {
            let fy = erf((y - py as f32 + 0.5) / s2s) - erf((y - py as f32 - 0.5) / s2s);
            for px in x0..=x1 {
                let fx = erf((x - px as f32 + 0.5) / s2s) - erf((x - px as f32 - 0.5) / s2s);
                let v = d * sigma / 4.0 * fx * fy;
                for c in 0..3 {
                    p.planes[c][py * p.w + px] += colour[c] * v;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Noise {
    lut: [f32; 8],
}

impl Noise {
    pub(crate) fn read(br: &mut BitReader) -> Noise {
        Noise { lut: std::array::from_fn(|_| br.read(10) as f32 / 1024.0) }
    }

    fn strength(&self, v: f32) -> f32 {
        let s = (v * 6.0).clamp(0.0, 6.9999);
        let i = s as usize;
        let f = s - i as f32;
        (self.lut[i] * (1.0 - f) + self.lut[i + 1] * f).clamp(0.0, 1.0)
    }

    pub(crate) fn apply(&self, p: &mut Planes, f: &FrameHeader, (y_to_x, y_to_b): (f32, f32)) {
        let (w, h) = (p.w, p.h);
        // Three planes of random numbers, per 256x256 group.
        let mut rnd = vec![vec![0f32; w * h]; 3];
        for gy in (0..h).step_by(256) {
            for gx in (0..w).step_by(256) {
                let seed = ((gy as u64) << 32) + gx as u64 + (u64::from(f.x0 as u32) << 16);
                let mut rng = XorShift::new(seed);
                for plane in rnd.iter_mut() {
                    for y in gy..(gy + 256).min(h) {
                        for x in gx..(gx + 256).min(w) {
                            plane[y * w + x] = rng.next_f32();
                        }
                    }
                }
            }
        }
        // Laplacian-like 5x5 high-pass.
        let conv: Vec<Vec<f32>> = rnd
            .iter()
            .map(|src| {
                let mut out = vec![0f32; w * h];
                for y in 0..h {
                    for x in 0..w {
                        let mut others = 0.0;
                        for dy in -2isize..=2 {
                            for dx in -2isize..=2 {
                                if dx == 0 && dy == 0 {
                                    continue;
                                }
                                let sx = super::filters::mirror(x as isize + dx, w);
                                let sy = super::filters::mirror(y as isize + dy, h);
                                others += src[sy * w + sx];
                            }
                        }
                        out[y * w + x] = others * 0.16 - src[y * w + x] * 3.84;
                    }
                }
                out
            })
            .collect();
        const NORM: f32 = 0.22;
        const CORR: f32 = 0.9921875;
        const UNCORR: f32 = 0.0078125;
        for i in 0..w * h {
            let (x, y) = (p.planes[0][i], p.planes[1][i]);
            let sr = self.strength((y + x) * 0.5);
            let sg = self.strength((y - x) * 0.5);
            let (ar, ag, ac) = (conv[0][i] * NORM, conv[1][i] * NORM, conv[2][i] * NORM);
            let nr = UNCORR * ar * sr + CORR * ac * sr;
            let ng = UNCORR * ag * sg + CORR * ac * sg;
            p.planes[0][i] += nr - ng + y_to_x * (nr + ng);
            p.planes[1][i] += nr + ng;
            p.planes[2][i] += y_to_b * (nr + ng);
        }
    }
}

struct XorShift {
    s0: u64,
    s1: u64,
    buf: u64,
    have: bool,
}

fn split_mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

impl XorShift {
    fn new(seed: u64) -> XorShift {
        let s0 = split_mix(seed);
        let s1 = split_mix(s0);
        XorShift { s0, s1, buf: 0, have: false }
    }

    fn next_u32(&mut self) -> u32 {
        if self.have {
            self.have = false;
            return (self.buf >> 32) as u32;
        }
        let mut s1 = self.s0;
        let s0 = self.s1;
        let r = s0.wrapping_add(s1);
        self.s0 = s0;
        s1 ^= s1 << 23;
        self.s1 = s1 ^ s0 ^ (s1 >> 18) ^ (s0 >> 5);
        self.buf = r;
        self.have = true;
        r as u32
    }

    fn next_f32(&mut self) -> f32 {
        f32::from_bits((self.next_u32() >> 9) | 0x3F80_0000) - 1.0
    }
}
