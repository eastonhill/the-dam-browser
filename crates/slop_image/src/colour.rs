//! Colour management: images are shown on an sRGB display, so samples in
//! another colour space are converted to sRGB.
//!
//! Supported sources, which cover what is found on the web:
//! - ICC profiles (ICC.1:2010 / ICC v2) of the matrix/TRC kind, RGB or grey,
//!   with XYZ as the profile connection space: `rXYZ`/`gXYZ`/`bXYZ` columns
//!   and `rTRC`/`gTRC`/`bTRC` (or `kTRC`) curves of type `curv` or `para`.
//!   This covers Display P3, Adobe RGB, ProPhoto, Rec. 2020 and the various
//!   sRGB profiles.
//! - LUT-based ICC profiles (v2 and v4: `lut8Type`, `lut16Type`,
//!   `lutAtoBType`) with an XYZ or Lab PCS, for RGB, grey and CMYK sources:
//!   see [`lut`]. Their `A2B0` (perceptual) tag, else `A2B1`, is used in
//!   preference to matrix/TRC tags when a profile has both, as ICC.1 asks.
//!   CMYK has its own entry point, [`cmyk_icc_transform`].
//! - PNG `cHRM` chromaticities with a `gAMA` exponent, and `cICP` code points.
//!
//! Profiles of other colour spaces (Lab, multichannel, ...) and the
//! floating-point `D2Bx` tags are ignored: the image is taken to be sRGB.
//!
//! The matrix/TRC conversion is colorimetric: decode the transfer curve to
//! linear light, multiply by a 3x3 matrix to linear sRGB (via the D50 PCS),
//! clamp, encode with the sRGB curve.

mod lut;

use std::sync::{Arc, Mutex, OnceLock};

/// A transfer curve: encoded sample (0..=1) to linear light (0..=1).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Curve {
    /// `y = x ^ g`.
    Gamma(f64),
    /// ICC `para` (section 10.18), with its seven parameters (unused ones
    /// zero) `g a b c d e f`, in the general form of function type 4.
    Parametric([f64; 7]),
    /// ICC `curv` table, linearly interpolated.
    Table(Vec<u16>),
    /// The sRGB curve (IEC 61966-2-1).
    Srgb,
    /// SMPTE ST 2084 (PQ) EOTF, tone-mapped to SDR linear light (203 cd/m² reference white).
    Pq,
    /// ARIB STD-B67 (HLG) OETF+OOTF, tone-mapped to SDR linear light (203 cd/m² reference white).
    Hlg,
}

impl Curve {
    pub(crate) fn eval(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        let y = match self {
            Curve::Gamma(g) => x.powf(*g),
            Curve::Parametric([g, a, b, c, d, e, f]) => {
                if x >= *d {
                    let base = a * x + b;
                    (if base > 0.0 { base.powf(*g) } else { 0.0 }) + e
                } else {
                    c * x + f
                }
            }
            Curve::Table(t) => match t.len() {
                0 => x,
                1 => x,
                n => {
                    let pos = x * (n - 1) as f64;
                    let i = (pos.floor() as usize).min(n - 2);
                    let frac = pos - i as f64;
                    (f64::from(t[i]) * (1.0 - frac) + f64::from(t[i + 1]) * frac) / 65535.0
                }
            },
            Curve::Srgb => srgb_to_linear(x),
            Curve::Pq => tone_map(pq_to_linear(x)),
            Curve::Hlg => tone_map(hlg_to_linear(x)),
        };
        if y.is_nan() { 0.0 } else { y.clamp(0.0, 1.0) }
    }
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

fn srgb_to_linear(x: f64) -> f64 {
    if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb(y: f64) -> f64 {
    if y <= 0.003_130_8 { 12.92 * y } else { 1.055 * y.powf(1.0 / 2.4) - 0.055 }
}

type Matrix = [[f64; 3]; 3];

const IDENTITY: Matrix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Linear sRGB to XYZ, Bradford-adapted to the D50 white of the ICC PCS (the
/// `rXYZ`/`gXYZ`/`bXYZ` columns of the ICC's own sRGB profile).
const SRGB_TO_D50: Matrix = [
    [0.436_074_7, 0.385_064_9, 0.143_080_4],
    [0.222_504_5, 0.716_878_6, 0.060_616_9],
    [0.013_932_2, 0.097_104_5, 0.714_173_3],
];

const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

fn mul(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

fn mul_vec(a: &Matrix, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i][0] * v[0] + a[i][1] * v[1] + a[i][2] * v[2])
}

fn invert(m: &Matrix) -> Option<Matrix> {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let c = |r1: usize, c1: usize, r2: usize, c2: usize| m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1];
    Some([
        [c(1, 1, 2, 2) / det, -c(0, 1, 2, 2) / det, c(0, 1, 1, 2) / det],
        [-c(1, 0, 2, 2) / det, c(0, 0, 2, 2) / det, -c(0, 0, 1, 2) / det],
        [c(1, 0, 2, 1) / det, -c(0, 0, 2, 1) / det, c(0, 0, 1, 1) / det],
    ])
}

/// RGB to XYZ (relative to the white point) from chromaticities, Bradford-
/// adapted to D50. `xy` is white, red, green, blue.
pub(crate) fn matrix_from_chromaticities(xy: [(f64, f64); 4]) -> Option<Matrix> {
    let xyz = |(x, y): (f64, f64)| -> Option<[f64; 3]> {
        if y <= 0.0 || x < 0.0 || x + y > 1.0 + 1e-9 { None } else { Some([x / y, 1.0, (1.0 - x - y) / y]) }
    };
    let w = xyz(xy[0])?;
    let (r, g, b) = (xyz(xy[1])?, xyz(xy[2])?, xyz(xy[3])?);
    let p: Matrix = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let s = mul_vec(&invert(&p)?, w);
    let m: Matrix = std::array::from_fn(|i| std::array::from_fn(|j| p[i][j] * s[j]));
    Some(mul(&adapt_to_d50(w)?, &m))
}

/// Bradford chromatic adaptation from white `w` to D50.
fn adapt_to_d50(w: [f64; 3]) -> Option<Matrix> {
    const B: Matrix = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    let (src, dst) = (mul_vec(&B, w), mul_vec(&B, D50));
    if src.iter().any(|&v| v.abs() < 1e-9) {
        return None;
    }
    let scale: Matrix = std::array::from_fn(|i| std::array::from_fn(|j| if i == j { dst[i] / src[i] } else { 0.0 }));
    Some(mul(&invert(&B)?, &mul(&scale, &B)))
}

/// A colour space, as an image file describes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Profile {
    /// Linear device RGB to PCS XYZ (D50).
    pub(crate) to_xyz: Matrix,
    pub(crate) curves: [Curve; 3],
}

impl Profile {
    pub(crate) fn srgb() -> Profile {
        Profile { to_xyz: SRGB_TO_D50, curves: [Curve::Srgb, Curve::Srgb, Curve::Srgb] }
    }

    /// Display P3: DCI-P3 primaries, D65 white, the sRGB curve.
    #[cfg(test)]
    pub(crate) fn display_p3() -> Profile {
        let m = matrix_from_chromaticities([(0.3127, 0.3290), (0.680, 0.320), (0.265, 0.690), (0.150, 0.060)])
            .expect("valid primaries");
        Profile { to_xyz: m, curves: [Curve::Srgb, Curve::Srgb, Curve::Srgb] }
    }

    /// Build a profile from ITU-T H.273 (`cICP`) code points for RGB (`matrix == 0`).
    /// Returns `None` for non-RGB matrices or unrecognised primaries/transfer codes.
    pub(crate) fn from_cicp(primaries: u8, transfer: u8, matrix: u8, _full_range: u8) -> Option<Profile> {
        if matrix != 0 {
            return None;
        }
        const D65: (f64, f64) = (0.3127, 0.3290);
        let to_xyz = match primaries {
            1 => SRGB_TO_D50,
            4 => matrix_from_chromaticities([(0.310, 0.316), (0.67, 0.33), (0.21, 0.71), (0.14, 0.08)])?,
            5 => matrix_from_chromaticities([D65, (0.64, 0.33), (0.29, 0.60), (0.15, 0.06)])?,
            6 | 7 => matrix_from_chromaticities([D65, (0.630, 0.340), (0.310, 0.595), (0.155, 0.070)])?,
            8 => matrix_from_chromaticities([(0.310, 0.316), (0.681, 0.319), (0.243, 0.692), (0.145, 0.049)])?,
            9 => matrix_from_chromaticities([D65, (0.708, 0.292), (0.170, 0.797), (0.131, 0.046)])?,
            10 => matrix_from_chromaticities([(1.0 / 3.0, 1.0 / 3.0), (1.0, 0.0), (0.0, 1.0), (0.0, 0.0)])?,
            11 => matrix_from_chromaticities([(0.314, 0.351), (0.680, 0.320), (0.265, 0.690), (0.150, 0.060)])?,
            12 => matrix_from_chromaticities([D65, (0.680, 0.320), (0.265, 0.690), (0.150, 0.060)])?,
            22 => matrix_from_chromaticities([D65, (0.630, 0.340), (0.295, 0.605), (0.155, 0.077)])?,
            _ => return None,
        };
        let curve = match transfer {
            1 | 6 | 13 | 14 | 15 => Curve::Srgb,
            4 => Curve::Gamma(2.2),
            5 => Curve::Gamma(2.8),
            8 => Curve::Gamma(1.0),
            16 => Curve::Pq,
            18 => Curve::Hlg,
            _ => return None,
        };
        Some(Profile { to_xyz, curves: [curve.clone(), curve.clone(), curve] })
    }

    /// The conversion to sRGB, or None if there is (practically) nothing to do.
    pub(crate) fn transform(&self) -> Option<Transform> {
        let to_srgb = mul(&invert(&SRGB_TO_D50)?, &self.to_xyz);
        if to_srgb.iter().flatten().any(|v| !v.is_finite()) {
            return None;
        }
        // sRGB in all but name (within half a step everywhere): nothing to do.
        let near_identity = (0..3).all(|i| (0..3).all(|j| (to_srgb[i][j] - IDENTITY[i][j]).abs() < 2e-3));
        let srgb_curves = self.curves.iter().all(|c| {
            (0..256).all(|v| {
                let x = f64::from(v) / 255.0;
                (linear_to_srgb(c.eval(x)) - x).abs() < 0.5 / 255.0
            })
        });
        if near_identity && srgb_curves {
            return None;
        }
        Some(Transform(Kind::Matrix(Box::new(MatrixTransform::new(to_srgb, self.curves.clone())))))
    }

    /// Parse an ICC profile. None for profiles that are not matrix/TRC RGB
    /// or grey, or are damaged.
    pub(crate) fn from_icc(icc: &[u8]) -> Option<Profile> {
        let icc = lut::Icc::parse(icc)?;
        if &icc.pcs != b"XYZ " {
            return None;
        }
        let tag = |sig: &[u8; 4]| icc.tag(sig);
        match &icc.space {
            b"RGB " => {
                let col = |sig| tag(sig).and_then(parse_xyz);
                let (r, g, b) = (col(b"rXYZ")?, col(b"gXYZ")?, col(b"bXYZ")?);
                let to_xyz = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
                let curve = |sig| tag(sig).and_then(parse_curve);
                Some(Profile { to_xyz, curves: [curve(b"rTRC")?, curve(b"gTRC")?, curve(b"bTRC")?] })
            }
            b"GRAY" => {
                let k = tag(b"kTRC").and_then(parse_curve)?;
                // Grey is neutral: whatever the curve gives, as sRGB grey.
                Some(Profile { to_xyz: SRGB_TO_D50, curves: [k.clone(), k.clone(), k] })
            }
            _ => None,
        }
    }
}

fn s15f16(data: &[u8], at: usize) -> Option<f64> {
    Some(f64::from(crate::u32be(data, at)? as i32) / 65536.0)
}

/// An `XYZ ` tag (section 10.31): one XYZNumber.
fn parse_xyz(tag: &[u8]) -> Option<[f64; 3]> {
    if tag.get(..4)? != b"XYZ " {
        return None;
    }
    Some([s15f16(tag, 8)?, s15f16(tag, 12)?, s15f16(tag, 16)?])
}

/// A `curv` (section 10.6) or `para` (section 10.18) tag.
fn parse_curve(tag: &[u8]) -> Option<Curve> {
    match tag.get(..4)? {
        b"curv" => {
            let n = crate::u32be(tag, 8)? as usize;
            match n {
                0 => Some(Curve::Gamma(1.0)),
                1 => {
                    let g = f64::from(crate::u16be(tag, 12)?) / 256.0;
                    (g > 0.0).then_some(Curve::Gamma(g))
                }
                _ => {
                    let raw = tag.get(12..12 + n.checked_mul(2)?)?;
                    Some(Curve::Table(raw.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect()))
                }
            }
        }
        b"para" => {
            let kind = crate::u16be(tag, 8)?;
            let n = [1, 3, 4, 5, 7].get(usize::from(kind)).copied()?;
            let mut p = [0f64; 7];
            for (i, v) in p.iter_mut().enumerate().take(n) {
                *v = s15f16(tag, 12 + i * 4)?;
            }
            let [g, a, b, c, d, e, f] = p;
            // Everything in the form of type 4: (a x + b)^g + e for x >= d, else c x + f.
            let general = match kind {
                0 => [g, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                1 => {
                    if a == 0.0 {
                        return None;
                    }
                    [g, a, b, 0.0, -b / a, 0.0, 0.0]
                }
                2 => {
                    if a == 0.0 {
                        return None;
                    }
                    // Type 2's c is the offset of both pieces.
                    [g, a, b, 0.0, -b / a, c, c]
                }
                3 => [g, a, b, c, d, 0.0, 0.0],
                _ => [g, a, b, c, d, e, f],
            };
            Some(Curve::Parametric(general))
        }
        _ => None,
    }
}

/// Entries in the table that encodes linear light as sRGB.
const ENCODE_SIZE: usize = 16384;
/// Entries in the tables that linearise 16-bit samples (interpolated).
const FINE_SIZE: usize = 4096;

/// A ready-to-use conversion to sRGB of RGB (or grey, as equal RGB) samples.
pub(crate) struct Transform(Kind);

enum Kind {
    Matrix(Box<MatrixTransform>),
    /// An RGB or grey `AToB` pipeline, sampled on a grid.
    Lut(Arc<lut::Grid>),
}

impl Transform {
    #[allow(dead_code, reason = "for decoders that convert pixel by pixel")]
    pub(crate) fn rgb8(&self, rgb: [u8; 3]) -> [u8; 3] {
        match &self.0 {
            Kind::Matrix(t) => t.rgb8(rgb),
            Kind::Lut(g) => g.eval8(&rgb),
        }
    }

    pub(crate) fn rgb16(&self, rgb: [u16; 3]) -> [u8; 3] {
        match &self.0 {
            Kind::Matrix(t) => t.rgb16(rgb),
            Kind::Lut(g) => g.eval16(&rgb),
        }
    }

    /// Convert the colour of every pixel of an RGBA buffer, in place.
    pub(crate) fn apply(&self, rgba: &mut [u8]) {
        match &self.0 {
            Kind::Matrix(t) => t.apply(rgba),
            Kind::Lut(g) => g.apply_rgba(rgba),
        }
    }
}

/// A conversion of CMYK samples to sRGB, from the `AToB` tag of a CMYK ICC
/// profile. Samples are ICC device values: 0 is no ink, 255 (65535) full.
pub(crate) struct CmykTransform(Arc<lut::Grid>);

impl CmykTransform {
    /// One 8-bit CMYK pixel to 8-bit sRGB.
    #[inline]
    pub(crate) fn apply_cmyk(&self, cmyk: [u8; 4]) -> [u8; 3] {
        self.0.eval8(&cmyk)
    }

    /// One 16-bit CMYK pixel to 8-bit sRGB.
    #[allow(dead_code, reason = "for TIFF")]
    pub(crate) fn apply_cmyk16(&self, cmyk: [u16; 4]) -> [u8; 3] {
        self.0.eval16(&cmyk)
    }

    /// Convert packed 8-bit CMYK (four bytes a pixel) into the RGB of RGBA
    /// pixels (four bytes a pixel), leaving alpha alone. Stops at the end of
    /// the shorter buffer.
    #[allow(dead_code, reason = "for TIFF")]
    pub(crate) fn convert(&self, cmyk: &[u8], rgba: &mut [u8]) {
        self.0.cmyk_to_rgba(cmyk, rgba);
    }
}

/// The CMYK transform an ICC profile describes: one whose colour space is
/// CMYK (of any class, typically output `prtr`), with an `A2B0` or `A2B1`
/// tag. None for anything else, or a damaged profile.
pub(crate) fn cmyk_icc_transform(icc: &[u8]) -> Option<CmykTransform> {
    let icc = lut::Icc::parse(icc)?;
    if &icc.space != b"CMYK" {
        return None;
    }
    Some(CmykTransform(cached_grid(icc.data, || icc.a2b())?))
}

/// An Adobe (APP14) CMYK pixel, stored inverted (255 is no ink), to sRGB:
/// through the profile if there is one, else by the naive formula
/// `R = (1 - C)(1 - K)` and so on.
#[inline]
pub(crate) fn adobe_cmyk(profile: Option<&CmykTransform>, stored: [u8; 4]) -> [u8; 3] {
    match profile {
        Some(t) => t.apply_cmyk(stored.map(|v| 255 - v)),
        None => {
            let k = u32::from(stored[3]);
            [0, 1, 2].map(|i| ((u32::from(stored[i]) * k + 127) / 255) as u8)
        }
    }
}

/// The matrix/TRC conversion.
struct MatrixTransform {
    /// Linear source RGB to linear sRGB.
    matrix: [[f32; 3]; 3],
    /// Whether `matrix` is the identity: then each channel is a lookup.
    diagonal: bool,
    /// Per channel, 8-bit sample to linear light.
    lin8: [[f32; 256]; 3],
    /// Per channel, `FINE_SIZE + 1` samples of the curve, for 16-bit input
    /// (made when first needed).
    fine: OnceLock<[Vec<f32>; 3]>,
    curves: [Curve; 3],
    /// Per channel, when `diagonal`: 8-bit in, 8-bit sRGB out, exact.
    direct: [[u8; 256]; 3],
    /// Linear light (`ENCODE_SIZE - 1` steps) to 8-bit sRGB.
    encode: &'static [u8],
}

/// Shared by all transforms.
static ENCODE: OnceLock<Box<[u8]>> = OnceLock::new();

fn encode8(y: f64) -> u8 {
    (linear_to_srgb(y.clamp(0.0, 1.0)) * 255.0).round() as u8
}

/// Linear light (`ENCODE_SIZE - 1` steps) to 8-bit sRGB.
fn encode_table() -> &'static [u8] {
    ENCODE.get_or_init(|| (0..ENCODE_SIZE).map(|i| encode8(i as f64 / (ENCODE_SIZE - 1) as f64)).collect())
}

/// Linear light to 8-bit sRGB, clamped, by `encode_table`.
#[inline]
fn encode_lookup(table: &[u8], y: f32) -> u8 {
    let i = (y * (ENCODE_SIZE - 1) as f32 + 0.5) as isize;
    table[i.clamp(0, ENCODE_SIZE as isize - 1) as usize]
}

impl MatrixTransform {
    fn new(matrix: Matrix, curves: [Curve; 3]) -> MatrixTransform {
        let diagonal = (0..3).all(|i| (0..3).all(|j| (matrix[i][j] - IDENTITY[i][j]).abs() < 1e-4));
        let encode = encode_table();
        let mut t = MatrixTransform {
            matrix: matrix.map(|row| row.map(|v| v as f32)),
            diagonal,
            lin8: [[0.0; 256]; 3],
            fine: OnceLock::new(),
            curves,
            direct: [[0; 256]; 3],
            encode,
        };
        for c in 0..3 {
            if c > 0 && t.curves[c] == t.curves[c - 1] {
                (t.lin8[c], t.direct[c]) = (t.lin8[c - 1], t.direct[c - 1]);
                continue;
            }
            for i in 0..256 {
                let y = t.curves[c].eval(i as f64 / 255.0);
                t.lin8[c][i] = y as f32;
                t.direct[c][i] = encode8(y);
            }
        }
        t
    }

    fn fine(&self) -> &[Vec<f32>; 3] {
        self.fine.get_or_init(|| {
            self.curves
                .clone()
                .map(|curve| (0..=FINE_SIZE).map(|i| curve.eval(i as f64 / FINE_SIZE as f64) as f32).collect())
        })
    }

    fn encode(&self, y: f32) -> u8 {
        let i = (y * (ENCODE_SIZE - 1) as f32 + 0.5) as isize;
        self.encode[i.clamp(0, ENCODE_SIZE as isize - 1) as usize]
    }

    fn encode_linear(&self, lin: [f32; 3]) -> [u8; 3] {
        let m = &self.matrix;
        std::array::from_fn(|i| self.encode(m[i][0] * lin[0] + m[i][1] * lin[1] + m[i][2] * lin[2]))
    }

    fn rgb8(&self, rgb: [u8; 3]) -> [u8; 3] {
        if self.diagonal {
            return std::array::from_fn(|c| self.direct[c][usize::from(rgb[c])]);
        }
        self.encode_linear(std::array::from_fn(|c| self.lin8[c][usize::from(rgb[c])]))
    }

    fn rgb16(&self, rgb: [u16; 3]) -> [u8; 3] {
        let fine = self.fine();
        let lin = std::array::from_fn(|c| {
            let pos = u32::from(rgb[c]) * FINE_SIZE as u32;
            let (i, frac) = ((pos / 65535) as usize, (pos % 65535) as f32 / 65535.0);
            let t = &fine[c];
            t[i] + (t[(i + 1).min(FINE_SIZE)] - t[i]) * frac
        });
        if self.diagonal {
            return lin.map(|y| self.encode(y));
        }
        self.encode_linear(lin)
    }

    /// Convert the colour of every pixel of an RGBA buffer, in place.
    fn apply(&self, rgba: &mut [u8]) {
        for px in rgba.as_chunks_mut::<4>().0 {
            let rgb = self.rgb8([px[0], px[1], px[2]]);
            px[..3].copy_from_slice(&rgb);
        }
    }
}

/// Assemble the ICC profile carried in JPEG APP2 `ICC_PROFILE` segments
/// (ICC.1 annex B.4): each is the tag, a one-based sequence number, the
/// count, and a piece of the profile.
pub(crate) fn join_jpeg_icc(segments: &[(u8, u8, &[u8])]) -> Option<Vec<u8>> {
    let count = segments.first()?.1;
    let mut out = Vec::new();
    for seq in 1..=count {
        let (_, _, piece) = segments.iter().find(|s| s.0 == seq && s.1 == count)?;
        out.extend_from_slice(piece);
    }
    Some(out)
}

/// The grids of the profiles used last: building one takes tens of
/// milliseconds, and the images of a page often share a profile.
static GRIDS: Mutex<Vec<(u64, Arc<lut::Grid>)>> = Mutex::new(Vec::new());
const GRIDS_KEPT: usize = 2;

/// The grid for a profile's `AToB` pipeline, from `GRIDS` or built.
fn cached_grid(icc: &[u8], pipeline: impl FnOnce() -> Option<lut::Pipeline>) -> Option<Arc<lut::Grid>> {
    // FNV-1a over the profile, with its length.
    let key = icc.iter().fold(0xcbf2_9ce4_8422_2325u64 ^ icc.len() as u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    if let Ok(mut grids) = GRIDS.lock()
        && let Some(i) = grids.iter().position(|(k, _)| *k == key)
    {
        let entry = grids.remove(i);
        let grid = entry.1.clone();
        grids.insert(0, entry);
        return Some(grid);
    }
    let grid = Arc::new(lut::Grid::new(&pipeline()?));
    if let Ok(mut grids) = GRIDS.lock() {
        grids.insert(0, (key, grid.clone()));
        grids.truncate(GRIDS_KEPT);
    }
    Some(grid)
}

/// The transform an RGB or grey ICC profile asks for, if any: by its
/// `AToB` tag if it has one that is understood, else by its matrix/TRC
/// tags. None for an sRGB profile in all but name, for other colour spaces
/// (CMYK: see [`cmyk_icc_transform`]) and for damaged profiles.
pub(crate) fn icc_transform(icc: &[u8]) -> Option<Transform> {
    let parsed = lut::Icc::parse(icc)?;
    if matches!(&parsed.space, b"RGB " | b"GRAY")
        && let Some(grid) = cached_grid(parsed.data, || parsed.a2b())
    {
        return (!grid.is_identity()).then_some(Transform(Kind::Lut(grid)));
    }
    Profile::from_icc(icc)?.transform()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Write a matrix/TRC ICC profile (v4 layout) for tests.
    pub(crate) fn icc(profile_space: &[u8; 4], to_xyz: Matrix, curve: &Curve) -> Vec<u8> {
        let mut tags: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        let fixed = |v: f64| ((v * 65536.0).round() as i32).to_be_bytes();
        let curve_tag = match curve {
            Curve::Gamma(g) => {
                let mut t = b"curv\0\0\0\0".to_vec();
                t.extend_from_slice(&1u32.to_be_bytes());
                t.extend_from_slice(&((g * 256.0).round() as u16).to_be_bytes());
                t.extend_from_slice(&[0, 0]);
                t
            }
            Curve::Table(v) => {
                let mut t = b"curv\0\0\0\0".to_vec();
                t.extend_from_slice(&(v.len() as u32).to_be_bytes());
                for x in v {
                    t.extend_from_slice(&x.to_be_bytes());
                }
                if !t.len().is_multiple_of(4) {
                    t.extend_from_slice(&[0, 0]);
                }
                t
            }
            Curve::Srgb | Curve::Parametric(_) | Curve::Pq | Curve::Hlg => {
                let mut t = b"para\0\0\0\0\0\x03\0\0".to_vec();
                for v in [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045] {
                    t.extend_from_slice(&fixed(v));
                }
                t
            }
        };
        if profile_space == b"GRAY" {
            tags.push((*b"kTRC", curve_tag));
        } else {
            for (i, sig) in [b"rXYZ", b"gXYZ", b"bXYZ"].iter().enumerate() {
                let mut t = b"XYZ \0\0\0\0".to_vec();
                for row in &to_xyz {
                    t.extend_from_slice(&fixed(row[i]));
                }
                tags.push((**sig, t));
            }
            for sig in [b"rTRC", b"gTRC", b"bTRC"] {
                tags.push((*sig, curve_tag.clone()));
            }
        }
        let mut header = vec![0u8; 128];
        header[8] = 4;
        header[12..16].copy_from_slice(b"mntr");
        header[16..20].copy_from_slice(profile_space);
        header[20..24].copy_from_slice(b"XYZ ");
        header[36..40].copy_from_slice(b"acsp");
        let mut table = (tags.len() as u32).to_be_bytes().to_vec();
        let mut body = Vec::new();
        let base = 128 + 4 + 12 * tags.len();
        for (sig, data) in &tags {
            table.extend_from_slice(sig);
            table.extend_from_slice(&((base + body.len()) as u32).to_be_bytes());
            table.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
        }
        let mut out = header;
        out.extend(table);
        out.extend(body);
        let len = out.len() as u32;
        out[..4].copy_from_slice(&len.to_be_bytes());
        out
    }

    pub(crate) fn adobe_rgb() -> Matrix {
        matrix_from_chromaticities([(0.3127, 0.3290), (0.64, 0.33), (0.21, 0.71), (0.15, 0.06)]).unwrap()
    }

    #[test]
    fn chromaticities_of_srgb_give_the_icc_srgb_matrix() {
        let m = matrix_from_chromaticities([(0.3127, 0.3290), (0.64, 0.33), (0.30, 0.60), (0.15, 0.06)]).unwrap();
        for (a, b) in m.iter().flatten().zip(SRGB_TO_D50.iter().flatten()) {
            assert!((a - b).abs() < 2e-3, "{m:?}");
        }
        assert!(Profile { to_xyz: m, curves: [Curve::Srgb, Curve::Srgb, Curve::Srgb] }.transform().is_none());
    }

    #[test]
    fn srgb_profiles_change_nothing() {
        assert!(Profile::srgb().transform().is_none());
        let icc = icc(b"RGB ", SRGB_TO_D50, &Curve::Srgb);
        let p = Profile::from_icc(&icc).unwrap();
        assert!(p.transform().is_none());
        // A 1024-entry table version of the sRGB curve, as in HP's profile.
        let table: Vec<u16> = (0..1024).map(|i| (srgb_to_linear(i as f64 / 1023.0) * 65535.0).round() as u16).collect();
        let p = Profile::from_icc(&super::tests::icc(b"RGB ", SRGB_TO_D50, &Curve::Table(table))).unwrap();
        assert!(p.transform().is_none());
    }

    #[test]
    fn display_p3_to_srgb() {
        let t = Profile::display_p3().transform().unwrap();
        // P3 pure red is outside sRGB: clamped to sRGB red.
        assert_eq!(t.rgb8([255, 0, 0]), [255, 0, 0]);
        // White and greys stay neutral.
        assert_eq!(t.rgb8([255, 255, 255]), [255, 255, 255]);
        assert_eq!(t.rgb8([128, 128, 128]), [128, 128, 128]);
        // A moderate P3 red is a more saturated sRGB red.
        let [r, g, b] = t.rgb8([200, 100, 100]);
        assert!(r > 210 && g < 100 && b < 100, "{r} {g} {b}");
        // Reference (double precision, D65 throughout): P3 (128, 200, 64)
        // is sRGB (103, 202, 19).
        let [r, g, b] = t.rgb8([128, 200, 64]);
        assert!(r.abs_diff(103) <= 2 && g.abs_diff(202) <= 2 && b.abs_diff(19) <= 3, "{r} {g} {b}");
        // Through an ICC profile, the same.
        let icc = icc(b"RGB ", Profile::display_p3().to_xyz, &Curve::Srgb);
        let t2 = icc_transform(&icc).unwrap();
        assert_eq!(t2.rgb8([200, 100, 100]), t.rgb8([200, 100, 100]));
    }

    #[test]
    fn adobe_rgb_to_srgb() {
        // Adobe RGB (1998): gamma 563/256 (about 2.2), wider greens.
        let icc = icc(b"RGB ", adobe_rgb(), &Curve::Gamma(563.0 / 256.0));
        let t = icc_transform(&icc).unwrap();
        assert_eq!(t.rgb8([0, 0, 0]), [0, 0, 0]);
        assert_eq!(t.rgb8([255, 255, 255]), [255, 255, 255]);
        let grey = t.rgb8([128, 128, 128]);
        assert!(grey.iter().all(|&v| v.abs_diff(grey[0]) <= 1) && grey[0].abs_diff(128) <= 2, "{grey:?}");
        // Adobe RGB (0, 128, 0) is a stronger green than sRGB's: in sRGB the
        // red goes negative (clamped) and green rises.
        let [r, g, b] = t.rgb8([0, 128, 0]);
        assert!(r == 0 && g > 128 && b < 40, "{r} {g} {b}");
        // Adobe RGB (200, 150, 100): reference sRGB (217, 151, 97).
        let [r, g, b] = t.rgb8([200, 150, 100]);
        assert!(r.abs_diff(217) <= 2 && g.abs_diff(151) <= 2 && b.abs_diff(97) <= 2, "{r} {g} {b}");
    }

    #[test]
    fn grey_profiles_apply_their_curve() {
        let icc = icc(b"GRAY", IDENTITY, &Curve::Gamma(1.0));
        let t = icc_transform(&icc).unwrap();
        // Linear grey 0.5 is sRGB 188.
        assert_eq!(t.rgb8([128, 128, 128]), [188, 188, 188]);
        assert!(icc_transform(&super::tests::icc(b"GRAY", IDENTITY, &Curve::Srgb)).is_none());
    }

    #[test]
    fn sixteen_bit_input_is_precise() {
        let t = Profile::display_p3().transform().unwrap();
        for v in [0u16, 1000, 30000, 65535] {
            let eight = t.rgb8([(v >> 8) as u8; 3]);
            let sixteen = t.rgb16([v; 3]);
            assert!(eight.iter().zip(sixteen).all(|(&a, b)| a.abs_diff(b) <= 1));
        }
    }

    #[test]
    fn parametric_curves() {
        // Type 0: plain gamma.
        assert!((Curve::Parametric([2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]).eval(0.5) - 0.25).abs() < 1e-9);
        // The sRGB curve in type 3 form.
        let icc = icc(b"RGB ", SRGB_TO_D50, &Curve::Parametric([0.0; 7]));
        let p = Profile::from_icc(&icc).unwrap();
        for x in [0.0, 0.01, 0.2, 0.7, 1.0] {
            assert!((p.curves[0].eval(x) - srgb_to_linear(x)).abs() < 1e-4);
        }
    }

    #[test]
    fn damaged_profiles_are_ignored() {
        let good = icc(b"RGB ", adobe_rgb(), &Curve::Gamma(2.2));
        assert!(Profile::from_icc(&good).is_some());
        for cut in 0..good.len() {
            let _ = Profile::from_icc(&good[..cut]);
        }
        let mut cmyk = good.clone();
        cmyk[16..20].copy_from_slice(b"CMYK");
        assert!(Profile::from_icc(&cmyk).is_none());
        let mut lab = good.clone();
        lab[20..24].copy_from_slice(b"Lab ");
        assert!(Profile::from_icc(&lab).is_none());
        // Every byte flipped somewhere: no panics.
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0xa5;
            if let Some(p) = Profile::from_icc(&bad) {
                let _ = p.transform().map(|t| t.rgb8([1, 2, 3]));
            }
        }
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
    }

    fn png_chunk(kind: &[u8], body: &[u8]) -> Vec<u8> {
        let mut c = (body.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(body);
        c.extend_from_slice(&slop_deflate::crc32(&c[4..]).to_be_bytes());
        c
    }

    /// A 3x1 PNG of 8-bit RGB (or 16-bit, each sample `v * 257`), after `extra` chunks.
    fn png(pixels: [[u8; 3]; 3], sixteen: bool, extra: &[Vec<u8>]) -> Vec<u8> {
        let mut raw = vec![0];
        for px in pixels {
            for v in px {
                raw.push(v);
                if sixteen {
                    raw.push(v);
                }
            }
        }
        let mut p = b"\x89PNG\r\n\x1a\n".to_vec();
        p.extend(png_chunk(b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 1, if sixteen { 16 } else { 8 }, 2, 0, 0, 0]));
        for c in extra {
            p.extend_from_slice(c);
        }
        p.extend(png_chunk(b"IDAT", &slop_deflate::zlib_compress(&raw)));
        p.extend(png_chunk(b"IEND", &[]));
        p
    }

    fn iccp(profile: &[u8]) -> Vec<u8> {
        let mut body = b"test\0\0".to_vec();
        body.extend(slop_deflate::zlib_compress(profile));
        png_chunk(b"iCCP", &body)
    }

    fn rgb(image: &crate::Image) -> Vec<[u8; 3]> {
        image.rgba.as_chunks::<4>().0.iter().map(|p| [p[0], p[1], p[2]]).collect()
    }

    const PIXELS: [[u8; 3]; 3] = [[200, 100, 100], [128, 200, 64], [255, 255, 255]];

    #[test]
    fn png_colour_chunks() {
        let plain = rgb(&crate::decode(&png(PIXELS, false, &[])).unwrap());
        assert_eq!(plain, PIXELS);
        // Display P3 by ICC profile and by cICP (12 = P3, 13 = sRGB transfer).
        let p3 = icc(b"RGB ", Profile::display_p3().to_xyz, &Curve::Srgb);
        let t = Profile::display_p3().transform().unwrap();
        let want: Vec<_> = PIXELS.iter().map(|&p| t.rgb8(p)).collect();
        assert_eq!(rgb(&crate::decode(&png(PIXELS, false, &[iccp(&p3)])).unwrap()), want);
        assert_eq!(rgb(&crate::decode(&png(PIXELS, false, &[png_chunk(b"cICP", &[12, 13, 0, 1])])).unwrap()), want);
        // cICP wins over iCCP, iCCP over sRGB.
        let srgb_cicp = png_chunk(b"cICP", &[1, 13, 0, 1]);
        assert_eq!(rgb(&crate::decode(&png(PIXELS, false, &[srgb_cicp, iccp(&p3)])).unwrap()), plain);
        assert_eq!(rgb(&crate::decode(&png(PIXELS, false, &[iccp(&p3), png_chunk(b"sRGB", &[0])])).unwrap()), want);
        // cHRM with P3 primaries and gAMA 1/2.2: the same, give or take
        // the difference between gamma 2.2 and the sRGB curve.
        let mut chrm = Vec::new();
        for v in [31270u32, 32900, 68000, 32000, 26500, 69000, 15000, 6000] {
            chrm.extend_from_slice(&v.to_be_bytes());
        }
        let chrm = [png_chunk(b"cHRM", &chrm), png_chunk(b"gAMA", &45455u32.to_be_bytes())];
        let got = rgb(&crate::decode(&png(PIXELS, false, &chrm)).unwrap());
        for (g, w) in got.iter().zip(&want) {
            assert!(g.iter().zip(w).all(|(a, b)| a.abs_diff(*b) <= 1), "{got:?} {want:?}");
        }
        // A damaged profile is ignored.
        let mut bad = p3.clone();
        bad[36] = b'x';
        assert_eq!(rgb(&crate::decode(&png(PIXELS, false, &[iccp(&bad)])).unwrap()), plain);
    }

    #[test]
    fn png_16_bit_is_converted_from_full_precision() {
        let p3 = icc(b"RGB ", Profile::display_p3().to_xyz, &Curve::Srgb);
        let t = Profile::display_p3().transform().unwrap();
        let image = crate::decode(&png(PIXELS, true, &[iccp(&p3)])).unwrap();
        let want: Vec<_> = PIXELS.iter().map(|&p| t.rgb16(p.map(|v| u16::from(v) * 257))).collect();
        assert_eq!(rgb(&image), want);
        // Without a profile, v * 257 comes back as v.
        assert_eq!(rgb(&crate::decode(&png(PIXELS, true, &[])).unwrap()), PIXELS);
    }

    #[test]
    fn jpeg_app2_profile_in_two_pieces() {
        let base = fixture("jpeg_16x16_444.jpg");
        let plain = crate::decode(&base).unwrap();
        // Linear-light RGB with sRGB primaries: every sample is brightened
        // to the sRGB encoding of its value.
        let profile = icc(b"RGB ", SRGB_TO_D50, &Curve::Gamma(1.0));
        let (a, b) = profile.split_at(100);
        let mut file = base[..2].to_vec();
        for (seq, piece) in [(2u8, b), (1, a)] {
            let mut seg = b"ICC_PROFILE\0".to_vec();
            seg.extend_from_slice(&[seq, 2]);
            seg.extend_from_slice(piece);
            file.extend_from_slice(&[0xff, 0xe2]);
            file.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
            file.extend(seg);
        }
        file.extend_from_slice(&base[2..]);
        let image = crate::decode(&file).unwrap();
        let encode = |v: u8| (linear_to_srgb(f64::from(v) / 255.0) * 255.0).round() as u8;
        for (got, was) in image.rgba.as_chunks::<4>().0.iter().zip(plain.rgba.as_chunks::<4>().0) {
            assert_eq!(got[..3], [encode(was[0]), encode(was[1]), encode(was[2])]);
        }
        // Missing a piece: ignored.
        let cut = file.windows(2).rposition(|w| w == [0xff, 0xe2]).unwrap();
        let mut one_piece = file[..cut].to_vec();
        let seg_len = usize::from(u16::from_be_bytes([file[cut + 2], file[cut + 3]]));
        one_piece.extend_from_slice(&file[cut + 2 + seg_len..]);
        assert_eq!(crate::decode(&one_piece).unwrap(), plain);
    }

    #[test]
    fn webp_iccp_chunk() {
        let base = fixture("webp_alpha_filter_1.webp");
        let plain = crate::decode(&base).unwrap();
        let profile = icc(b"RGB ", SRGB_TO_D50, &Curve::Gamma(1.0));
        // RIFF header, VP8X (with the ICC flag set), then ICCP.
        let vp8x_end = 12 + 8 + 10;
        let mut file = base[..vp8x_end].to_vec();
        file[20] |= 0x20;
        file.extend_from_slice(b"ICCP");
        file.extend_from_slice(&(profile.len() as u32).to_le_bytes());
        file.extend_from_slice(&profile);
        if profile.len() % 2 == 1 {
            file.push(0);
        }
        file.extend_from_slice(&base[vp8x_end..]);
        let size = (file.len() - 8) as u32;
        file[4..8].copy_from_slice(&size.to_le_bytes());
        let image = crate::decode(&file).unwrap();
        let encode = |v: u8| (linear_to_srgb(f64::from(v) / 255.0) * 255.0).round() as u8;
        for (got, was) in image.rgba.as_chunks::<4>().0.iter().zip(plain.rgba.as_chunks::<4>().0) {
            assert_eq!(*got, [encode(was[0]), encode(was[1]), encode(was[2]), was[3]]);
        }
    }

    #[test]
    fn jpeg_icc_pieces_are_joined_in_order() {
        let pieces = [(2u8, 2u8, &b"world"[..]), (1, 2, &b"hello "[..])];
        assert_eq!(join_jpeg_icc(&pieces).unwrap(), b"hello world");
        assert!(join_jpeg_icc(&pieces[..1]).is_none());
    }

    #[test]
    fn cicp_bt2020_pq_hlg_and_p3() {
        // sRGB cICP (1, 13, 0, 1) is an identity transform.
        assert!(Profile::from_cicp(1, 13, 0, 1).unwrap().transform().is_none());
        // Non-RGB matrix is rejected.
        assert!(Profile::from_cicp(1, 13, 1, 1).is_none());
        // Display P3 (12, 13, 0, 1): matches Profile::display_p3() and WPT cicp-chunk.html.
        let p3 = Profile::from_cicp(12, 13, 0, 1).unwrap().transform().unwrap();
        let [r, g, b] = p3.rgb8([51, 102, 153]);
        assert!(r.abs_diff(27) <= 2 && g.abs_diff(104) <= 2 && b.abs_diff(157) <= 2, "{r} {g} {b}");
        // BT.2020 SDR (9, 13, 0, 1): wider gamut than sRGB; white stays white, mid-red gets more saturated.
        let bt2020 = Profile::from_cicp(9, 13, 0, 1).unwrap().transform().unwrap();
        assert_eq!(bt2020.rgb8([255, 255, 255]), [255, 255, 255]);
        assert_eq!(bt2020.rgb8([0, 0, 0]), [0, 0, 0]);
        let [r, g, b] = bt2020.rgb8([200, 100, 100]);
        assert!(r > 220 && g < 100 && b < 100, "bt2020 red: {r} {g} {b}");
        // BT.2020 PQ (9, 16, 0, 1): black stays black, SDR white (~0.58 PQ = 203 nits) maps near bright grey/white.
        let pq = Profile::from_cicp(9, 16, 0, 1).unwrap().transform().unwrap();
        assert_eq!(pq.rgb8([0, 0, 0]), [0, 0, 0]);
        let pq_white = pq.rgb8([148, 148, 148]);
        assert!(pq_white[0] > 200 && pq_white[0] == pq_white[1] && pq_white[1] == pq_white[2], "pq white: {pq_white:?}");
        // BT.2020 HLG (9, 18, 0, 1): black stays black, neutral grey stays neutral.
        let hlg = Profile::from_cicp(9, 18, 0, 1).unwrap().transform().unwrap();
        assert_eq!(hlg.rgb8([0, 0, 0]), [0, 0, 0]);
        let hlg_mid = hlg.rgb8([191, 191, 191]);
        assert!(hlg_mid[0] > 180 && hlg_mid[0].abs_diff(hlg_mid[1]) <= 1, "hlg mid: {hlg_mid:?}");
        // PNG with BT.2020 PQ cICP chunk decodes with colour conversion applied.
        let got = rgb(&crate::decode(&png(PIXELS, false, &[png_chunk(b"cICP", &[9, 16, 0, 1])])).unwrap());
        let want: Vec<_> = PIXELS.iter().map(|&p| pq.rgb8(p)).collect();
        assert_eq!(got, want);
    }
}
