//! Decoded video-codec pictures (planes of samples) as used by HEIF/AVIF,
//! and their conversion to 8-bit sRGB.
//!
//! The conversion follows ITU-T H.273 (code points) and the matrices of
//! ITU-R BT.601, BT.709 and BT.2020 (non-constant luminance; the constant
//! luminance code points are treated as non-constant, a small error):
//!
//! 1. Samples are normalised: Y to 0..1 and Cb/Cr to -0.5..0.5, for limited
//!    ("video") range by the 219/224 x 2^(bitdepth-8) scales, otherwise by
//!    2^bitdepth - 1.
//! 2. Chroma is upsampled to luma resolution with a linear (triangle) filter,
//!    each chroma sample taken to sit in the middle of the luma samples it
//!    covers (weights 3/4 and 1/4 per direction).
//! 3. The matrix gives non-linear R'G'B'. Identity (GBR) and YCgCo are
//!    supported; unknown or unspecified matrices use BT.601.
//! 4. If the primaries or the transfer function are not sRGB's, the colour
//!    is converted colorimetrically by [`crate::colour`]. BT.709, BT.601
//!    and unspecified transfer functions are taken to be sRGB-like (what
//!    browsers do). An ICC profile, when the file has one, replaces the
//!    primaries and transfer function.
//! 5. HDR (PQ, SMPTE ST 2084; HLG, ARIB STD-B67) is tone mapped simply: the
//!    signal is turned into linear light with HDR reference white (203
//!    cd/m², ITU-R BT.2408) at 1.0, then highlights above 0.6 are rolled
//!    off with `y = 0.6 + 0.4 * t / (t + 1)`, `t = (x - 0.6) / 0.4`, so that
//!    everything up to the peak fits under 1.0.

use crate::colour::{Curve, Profile, Transform, matrix_from_chromaticities};
use crate::{Image, ImageError};

/// Chroma sampling of a [`Planes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chroma {
    /// Luma only; `u` and `v` are empty.
    Mono,
    Yuv420,
    Yuv422,
    Yuv444,
}

impl Chroma {
    /// Horizontal and vertical subsampling shifts.
    pub(crate) fn shifts(self) -> (usize, usize) {
        match self {
            Chroma::Yuv420 => (1, 1),
            Chroma::Yuv422 => (1, 0),
            _ => (0, 0),
        }
    }
}

/// A decoded intra picture, cropped to its display size: samples of
/// `bit_depth` bits in `u16`s, rows from the top, no padding. Chroma planes
/// are `ceil(width / sx) x ceil(height / sy)` for the sampling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Planes {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub chroma: Chroma,
    pub y: Vec<u16>,
    pub u: Vec<u16>,
    pub v: Vec<u16>,
    /// Colour description from the bitstream itself, if it has one
    /// (ITU-T H.273 code points): (primaries, transfer, matrix, full range).
    pub colour: Option<(u8, u8, u8, bool)>,
}

impl Planes {
    /// Width and height of the chroma planes.
    pub(crate) fn chroma_size(&self) -> (usize, usize) {
        let (sx, sy) = self.chroma.shifts();
        if self.chroma == Chroma::Mono {
            return (0, 0);
        }
        ((self.width as usize + sx) >> sx, (self.height as usize + sy) >> sy)
    }

    /// Whether the plane sizes agree with the dimensions.
    pub(crate) fn is_consistent(&self) -> bool {
        let n = self.width as usize * self.height as usize;
        let (cw, ch) = self.chroma_size();
        self.y.len() == n && self.u.len() == cw * ch && self.v.len() == cw * ch && (1..=16).contains(&self.bit_depth)
    }
}

/// How samples are to be interpreted: H.273 code points (a container's
/// `colr` nclx box or the bitstream's own) and an optional ICC profile.
#[derive(Debug, Clone, Default)]
pub(crate) struct ColourInfo<'a> {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
    pub icc: Option<&'a [u8]>,
}

/// White, red, green, blue chromaticities of H.273 colour primaries.
fn primaries_xy(p: u16) -> Option<[(f64, f64); 4]> {
    const D65: (f64, f64) = (0.3127, 0.3290);
    Some(match p {
        4 => [(0.310, 0.316), (0.67, 0.33), (0.21, 0.71), (0.14, 0.08)],
        5 => [D65, (0.64, 0.33), (0.29, 0.60), (0.15, 0.06)],
        6 | 7 => [D65, (0.630, 0.340), (0.310, 0.595), (0.155, 0.070)],
        8 => [(0.310, 0.316), (0.681, 0.319), (0.243, 0.692), (0.145, 0.049)],
        9 => [D65, (0.708, 0.292), (0.170, 0.797), (0.131, 0.046)],
        10 => [(1.0 / 3.0, 1.0 / 3.0), (1.0, 0.0), (0.0, 1.0), (0.0, 0.0)],
        11 => [(0.314, 0.351), (0.680, 0.320), (0.265, 0.690), (0.150, 0.060)],
        12 => [D65, (0.680, 0.320), (0.265, 0.690), (0.150, 0.060)],
        22 => [D65, (0.630, 0.340), (0.295, 0.605), (0.155, 0.077)],
        _ => return None,
    })
}

/// Kr and Kb of an H.273 matrix (BT.601's for unknown ones).
fn matrix_k(m: u16, primaries: u16) -> (f64, f64) {
    match m {
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        12 | 13 => match primaries {
            // Chromaticity-derived: from the primaries' luminances.
            1 => (0.2126, 0.0722),
            9 => (0.2627, 0.0593),
            p => primaries_xy(p)
                .and_then(|xy| {
                    let m = matrix_from_chromaticities(xy)?;
                    let y = [m[1][0], m[1][1], m[1][2]];
                    let s: f64 = y.iter().sum();
                    Some((y[0] / s, y[2] / s))
                })
                .unwrap_or((0.299, 0.114)),
        },
        _ => (0.299, 0.114),
    }
}

/// HDR transfer functions, to linear light with reference white at 1.0.
#[derive(Clone, Copy, PartialEq)]
enum Hdr {
    Pq,
    Hlg,
}

fn pq_to_linear(e: f64) -> f64 {
    let (m1, m2) = (2610.0 / 16384.0, 2523.0 / 4096.0 * 128.0);
    let (c1, c2, c3) = (3424.0 / 4096.0, 2413.0 / 4096.0 * 32.0, 2392.0 / 4096.0 * 32.0);
    let p = e.clamp(0.0, 1.0).powf(1.0 / m2);
    let nits = 10000.0 * ((p - c1).max(0.0) / (c2 - c3 * p)).powf(1.0 / m1);
    nits / 203.0
}

fn hlg_to_linear(e: f64) -> f64 {
    let (a, b, c) = (0.178_832_77, 0.284_668_92, 0.559_910_73);
    let e = e.clamp(0.0, 1.0);
    let scene = if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 };
    // Display light for a 1000 cd/m² display (system gamma 1.2, applied per
    // channel: a simplification), reference white at 203 cd/m².
    1000.0 * scene.powf(1.2) / 203.0
}

fn tone_map(x: f64) -> f64 {
    if x <= 0.6 {
        x.max(0.0)
    } else {
        let t = (x - 0.6) / 0.4;
        0.6 + 0.4 * t / (t + 1.0)
    }
}

/// What to do after the matrix: nothing (sRGB already), a colour transform
/// of non-linear RGB, or HDR to linear and then a transform of linear RGB.
enum Post {
    None,
    Transform(Transform),
    Hdr(Hdr, Option<Transform>),
}

fn post_process(c: &ColourInfo) -> Post {
    if let Some(icc) = c.icc
        && let Some(t) = crate::colour::icc_transform(icc)
    {
        return Post::Transform(t);
    }
    if c.icc.is_some() {
        // A profile we can't use (or sRGB): leave the colour alone.
        return Post::None;
    }
    let to_xyz = primaries_xy(c.primaries).and_then(matrix_from_chromaticities);
    let hdr = match c.transfer {
        16 => Some(Hdr::Pq),
        18 => Some(Hdr::Hlg),
        _ => None,
    };
    if let Some(h) = hdr {
        let to_xyz = to_xyz.unwrap_or(Profile::srgb().to_xyz);
        let lin = Curve::Gamma(1.0);
        let t = Profile { to_xyz, curves: [lin.clone(), lin.clone(), lin] }.transform();
        return Post::Hdr(h, t);
    }
    let curve = match c.transfer {
        4 => Curve::Gamma(2.2),
        5 => Curve::Gamma(2.8),
        8 => Curve::Gamma(1.0),
        _ => Curve::Srgb,
    };
    let to_xyz = to_xyz.unwrap_or(Profile::srgb().to_xyz);
    match (Profile { to_xyz, curves: [curve.clone(), curve.clone(), curve] }).transform() {
        Some(t) => Post::Transform(t),
        None => Post::None,
    }
}

/// Convert planes to an RGBA image (alpha 255).
pub(crate) fn to_rgba(p: &Planes, c: &ColourInfo) -> Result<Image, ImageError> {
    if !p.is_consistent() {
        return Err(ImageError::Invalid("inconsistent planes"));
    }
    let (w, h) = (p.width as usize, p.height as usize);
    crate::check_size(p.width, p.height)?;
    let bd = i32::from(p.bit_depth);
    let max = f64::from((1u32 << bd) - 1);
    let identity = c.matrix == 0;
    let ycgco = c.matrix == 8;
    let (kr, kb) = matrix_k(c.matrix, c.primaries);
    let kg = 1.0 - kr - kb;
    let scale = f64::from(1u32 << (bd - 8).max(0));
    // Normalisation: y' = (y - y_off) * y_mul; c' = (c - c_off) * c_mul.
    let (y_off, y_mul, c_off, c_mul) = if c.full_range {
        (0.0, 1.0 / max, f64::from(1u32 << (bd - 1)), 1.0 / max)
    } else {
        (16.0 * scale, 1.0 / (219.0 * scale), 128.0 * scale, 1.0 / (224.0 * scale))
    };
    let post = post_process(c);
    let (sx, sy) = p.chroma.shifts();
    let (cw, ch) = p.chroma_size();
    let mono = p.chroma == Chroma::Mono;
    let mut rgba = vec![255u8; w * h * 4];
    // Vertically interpolated chroma rows (x4), then horizontally (x4).
    let mut urow = vec![0i32; cw];
    let mut vrow = vec![0i32; cw];
    let mut ufull = vec![0f32; w];
    let mut vfull = vec![0f32; w];
    for y in 0..h {
        if !mono {
            let (r0, r1, w0, w1) = if sy == 1 {
                let cy = y >> 1;
                let other = if y & 1 == 0 { cy.saturating_sub(1) } else { (cy + 1).min(ch - 1) };
                (cy, other, 3, 1)
            } else {
                (y, y, 4, 0)
            };
            for x in 0..cw {
                urow[x] = w0 * i32::from(p.u[r0 * cw + x]) + w1 * i32::from(p.u[r1 * cw + x]);
                vrow[x] = w0 * i32::from(p.v[r0 * cw + x]) + w1 * i32::from(p.v[r1 * cw + x]);
            }
            for x in 0..w {
                let (uu, vv) = if sx == 1 {
                    let cx = x >> 1;
                    let other = if x & 1 == 0 { cx.saturating_sub(1) } else { (cx + 1).min(cw - 1) };
                    (3 * urow[cx] + urow[other], 3 * vrow[cx] + vrow[other])
                } else {
                    (4 * urow[x], 4 * vrow[x])
                };
                ufull[x] = uu as f32 / 16.0;
                vfull[x] = vv as f32 / 16.0;
            }
        }
        let out = &mut rgba[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let yy = (f64::from(p.y[y * w + x]) - y_off) * y_mul;
            let (r, g, b) = if mono {
                (yy, yy, yy)
            } else {
                let cb = (f64::from(ufull[x]) - c_off) * c_mul;
                let cr = (f64::from(vfull[x]) - c_off) * c_mul;
                if identity {
                    // GBR: Y is G, Cb is B, Cr is R, all with luma's range.
                    let n = |v: f32| (f64::from(v) - y_off) * y_mul;
                    (n(vfull[x]), yy, n(ufull[x]))
                } else if ycgco {
                    let t = yy - cb;
                    (t + cr, yy + cb, t - cr)
                } else {
                    let r = yy + 2.0 * (1.0 - kr) * cr;
                    let b = yy + 2.0 * (1.0 - kb) * cb;
                    (r, (yy - kr * r - kb * b) / kg, b)
                }
            };
            let px = &mut out[x * 4..x * 4 + 3];
            match &post {
                Post::None => {
                    px[0] = to8(r);
                    px[1] = to8(g);
                    px[2] = to8(b);
                }
                Post::Transform(t) => px.copy_from_slice(&t.rgb16([to16(r), to16(g), to16(b)])),
                Post::Hdr(kind, t) => {
                    let f = |e: f64| {
                        let lin = match kind {
                            Hdr::Pq => pq_to_linear(e),
                            Hdr::Hlg => hlg_to_linear(e),
                        };
                        tone_map(lin)
                    };
                    let (lr, lg, lb) = (f(r), f(g), f(b));
                    match t {
                        Some(t) => px.copy_from_slice(&t.rgb16([to16(lr), to16(lg), to16(lb)])),
                        None => {
                            let enc = |v: f64| to8(if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 });
                            px[0] = enc(lr);
                            px[1] = enc(lg);
                            px[2] = enc(lb);
                        }
                    }
                }
            }
        }
    }
    Ok(Image { width: p.width, height: p.height, rgba })
}

#[inline]
fn to8(v: f64) -> u8 {
    (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[inline]
fn to16(v: f64) -> u16 {
    (v * 65535.0 + 0.5).clamp(0.0, 65535.0) as u16
}

/// Put the luma of `alpha` (scaled to 8 bits; limited range expanded) into
/// the alpha channel of `img`, resampling (nearest) if the sizes differ.
/// With `premultiplied`, the colour is divided by alpha.
pub(crate) fn apply_alpha(img: &mut Image, alpha: &Planes, full_range: bool, premultiplied: bool) {
    let (w, h) = (img.width as usize, img.height as usize);
    let (aw, ah) = (alpha.width as usize, alpha.height as usize);
    if aw == 0 || ah == 0 || alpha.y.len() < aw * ah {
        return;
    }
    let bd = u32::from(alpha.bit_depth).clamp(1, 16);
    let max = f64::from((1u32 << bd) - 1);
    let scale = f64::from(1u32 << bd.saturating_sub(8));
    for y in 0..h {
        let ay = y * ah / h;
        for x in 0..w {
            let ax = x * aw / w;
            let s = f64::from(alpha.y[ay * aw + ax]);
            let a = if full_range { s / max } else { (s - 16.0 * scale) / (219.0 * scale) };
            let a8 = to8(a);
            let px = &mut img.rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
            px[3] = a8;
            if premultiplied {
                for c in &mut px[..3] {
                    *c = if a8 == 0 { 0 } else { ((u32::from(*c) * 255 + u32::from(a8) / 2) / u32::from(a8)).min(255) as u8 };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planes(y: u16, u: u16, v: u16, bd: u8) -> Planes {
        Planes { width: 2, height: 2, bit_depth: bd, chroma: Chroma::Yuv420, y: vec![y; 4], u: vec![u], v: vec![v], colour: None }
    }

    fn rgb(p: &Planes, c: &ColourInfo) -> [u8; 3] {
        let img = to_rgba(p, c).unwrap();
        [img.rgba[0], img.rgba[1], img.rgba[2]]
    }

    #[test]
    fn matrices() {
        let full = ColourInfo { primaries: 1, transfer: 13, matrix: 6, full_range: true, icc: None };
        assert_eq!(rgb(&planes(128, 128, 128, 8), &full), [128, 128, 128]);
        // BT.601 full-range red: Y 76, Cb 85, Cr 255.
        let red = rgb(&planes(76, 85, 255, 8), &full);
        assert!(red[0] >= 253 && red[1] <= 2 && red[2] <= 2, "{red:?}");
        // Limited range white and black, 10-bit.
        let lim = ColourInfo { full_range: false, matrix: 1, ..full.clone() };
        assert_eq!(rgb(&planes(940, 512, 512, 10), &lim), [255, 255, 255]);
        assert_eq!(rgb(&planes(64, 512, 512, 10), &lim), [0, 0, 0]);
        // Identity: G, B, R.
        let id = ColourInfo { matrix: 0, ..full.clone() };
        assert_eq!(rgb(&planes(10, 20, 30, 8), &id), [30, 10, 20]);
    }

    #[test]
    fn bt2020_pq_is_tone_mapped() {
        let c = ColourInfo { primaries: 9, transfer: 16, matrix: 9, full_range: true, icc: None };
        // PQ 0.58 is about 203 cd/m²: reference white.
        let v = (0.58 * 1023.0) as u16;
        let out = rgb(&planes(v, 512, 512, 10), &c);
        assert!(out.iter().all(|&x| x > 200), "{out:?}");
        let peak = rgb(&planes(1023, 512, 512, 10), &c);
        assert!(peak.iter().all(|&x| x >= 250), "{peak:?}");
    }
}
