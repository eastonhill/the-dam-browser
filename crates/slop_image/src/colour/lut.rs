//! LUT-based ICC profiles: the `AToB` tags of ICC.1:2010 (v2, v4.3) and
//! ICC.1:2022 (v4.4), for RGB, grey and CMYK sources.
//!
//! A tag is parsed into a [`Pipeline`] of stages that is evaluated in double
//! precision, then sampled once on a grid over the device values ([`Grid`]);
//! pixels are interpolated in that grid. The grid holds sRGB, so all the
//! non-linear steps after the profile (PCS decoding, Lab to XYZ, the sRGB
//! curve) cost nothing per pixel. Notes and measurements against littleCMS:
//! `research/images/icc.md`.
//!
//! Tag types (section numbers of ICC.1:2022):
//! - `lut8Type` (`mft1`, 10.11) and `lut16Type` (`mft2`, 10.12): input
//!   tables, a CLUT with the same number of grid points in each dimension,
//!   output tables. The 3x3 matrix applies only when the input is PCSXYZ,
//!   which an `AToB` tag's input never is, so it is ignored.
//! - `lutAtoBType` (`mAB `, 10.13): A curves, CLUT (its own grid points per
//!   dimension, 8- or 16-bit), M curves, a 3x3 matrix with offsets, B
//!   curves, applied in that order; any but the B curves may be absent.
//! - curves are `curveType` (`curv`, 10.6) or `parametricCurveType`
//!   (`para`, 10.18), both domain and range 0..1.
//!
//! PCS encodings (6.3.4 and annex A of ICC.1:2022):
//! - PCSXYZ: 16-bit 0x8000 is 1.0, so a normalised value `v` is `v * 65535 / 32768`.
//! - PCSLab, v4 (and `lut8Type`, `lutAtoBType`): L* = 100 v, a* = 255 v - 128.
//! - PCSLab, legacy 16-bit (`lut16Type`, in v2 and v4 profiles alike):
//!   0xFF00 is L* 100 and a* 127, so L* = 100 v 65535/65280 and
//!   a* = v 65535/256 - 128.
//!
//! The PCS is D50 and media-relative for the perceptual and relative
//! colorimetric intents, so it goes to sRGB through the same Bradford-adapted
//! D50 matrix as matrix/TRC profiles; the `chad` tag is only needed to undo
//! that adaptation for absolute colorimetry, which images do not ask for.
//!
//! The CLUT interpolation is not specified by ICC.1. Three inputs are
//! interpolated tetrahedrally; more inputs linearly along the first
//! dimension between tetrahedral interpolations of the last three; fewer,
//! (bi)linearly.

use super::{Curve, D50, SRGB_TO_D50, encode_lookup, encode_table, invert, linear_to_srgb, mul_vec, parse_curve, s15f16};

/// The most CLUT entries (grid points times outputs) accepted: far more
/// than real profiles use (a 33^4 CMYK table has 3.6 million values).
const MAX_CLUT: usize = 1 << 22;

/// A parsed profile header with its tag table (ICC.1:2022 7.2, 7.3).
pub(super) struct Icc<'a> {
    pub(super) data: &'a [u8],
    pub(super) space: [u8; 4],
    pub(super) pcs: [u8; 4],
    count: usize,
}

impl<'a> Icc<'a> {
    pub(super) fn parse(icc: &'a [u8]) -> Option<Icc<'a>> {
        if icc.len() < 132 || icc.get(36..40)? != b"acsp" {
            return None;
        }
        let size = (crate::u32be(icc, 0)? as usize).min(icc.len());
        let data = &icc[..size];
        let four = |at: usize| -> Option<[u8; 4]> { data.get(at..at + 4)?.try_into().ok() };
        Some(Icc {
            data,
            space: four(16)?,
            pcs: four(20)?,
            count: crate::u32be(data, 128)? as usize,
        })
    }

    /// The data of the tag with this signature.
    pub(super) fn tag(&self, sig: &[u8; 4]) -> Option<&'a [u8]> {
        let icc = self.data;
        (0..self.count.min(256)).find_map(|i| {
            let at = 132 + i * 12;
            let entry = icc.get(at..at + 12)?;
            if &entry[..4] != sig {
                return None;
            }
            let off = crate::u32be(entry, 4)? as usize;
            let len = crate::u32be(entry, 8)? as usize;
            icc.get(off..off.checked_add(len)?)
        })
    }

    /// The device channels of the colour space, for the spaces handled here.
    pub(super) fn channels(&self) -> Option<usize> {
        match &self.space {
            b"GRAY" => Some(1),
            b"RGB " => Some(3),
            b"CMYK" => Some(4),
            _ => None,
        }
    }

    /// The device-to-PCS pipeline for the perceptual intent: `A2B0`, or
    /// `A2B1` (relative colorimetric) when that is all there is. ICC.1:2022
    /// table 25 makes `A2B0` the one required tag of LUT-based input,
    /// display, output and colour space profiles, and the tag to use for an
    /// intent whose own tag is missing.
    ///
    /// A v4 perceptual tag puts the darkest colour at the perceptual
    /// reference medium's black (6.3.4.3 / 6.3.4.4); sRGB, a colorimetric
    /// display profile, has its black at zero, so the PCS is scaled from
    /// the one black to the other. v2 defines no such black and gets none.
    pub(super) fn a2b(&self) -> Option<Pipeline> {
        let inputs = self.channels()?;
        let pcs = match &self.pcs {
            b"XYZ " => Pcs::Xyz,
            b"Lab " => Pcs::Lab,
            _ => return None,
        };
        let v4 = *self.data.get(8)? >= 4;
        [(b"A2B0", v4), (b"A2B1", false)].iter().find_map(|&(sig, black_scaling)| {
            let mut p = Pipeline::parse(self.tag(sig)?, inputs, pcs)?;
            p.black_scaling = black_scaling;
            Some(p)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pcs {
    Xyz,
    Lab,
}

/// How the last stage's 0..1 outputs encode the PCS.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Encoding {
    Xyz,
    LabV4,
    LabLegacy16,
}

/// A multi-dimensional colour lookup table of normalised values.
#[derive(Debug)]
struct Clut {
    grid: Vec<usize>,
    /// Distance between neighbours along each dimension, in values.
    strides: Vec<usize>,
    outputs: usize,
    data: Vec<f64>,
}

impl Clut {
    /// `grid` points per input; `read(i)` gives the i-th stored value,
    /// normalised. None if a dimension has fewer than two points or the
    /// table is absurdly large.
    fn new(grid: Vec<usize>, outputs: usize, read: impl Fn(usize) -> Option<f64>) -> Option<Clut> {
        if grid.iter().any(|&g| g < 2) || outputs == 0 {
            return None;
        }
        let total = grid.iter().try_fold(outputs, |acc, &g| acc.checked_mul(g).filter(|&n| n <= MAX_CLUT))?;
        let data = (0..total).map(read).collect::<Option<Vec<f64>>>()?;
        let mut strides = vec![outputs; grid.len()];
        for d in (0..grid.len().saturating_sub(1)).rev() {
            strides[d] = strides[d + 1] * grid[d + 1];
        }
        Some(Clut { grid, strides, outputs, data })
    }

    fn eval(&self, x: &[f64], out: &mut [f64]) {
        self.interp(0, 0, x, out);
    }

    /// Interpolate dimensions `d..` at offset `base`.
    fn interp(&self, d: usize, base: usize, x: &[f64], out: &mut [f64]) {
        let n = self.outputs;
        let rem = self.grid.len() - d;
        if rem == 0 {
            out[..n].copy_from_slice(&self.data[base..base + n]);
            return;
        }
        let at = |d: usize| {
            let g = self.grid[d];
            let pos = x[d].clamp(0.0, 1.0) * (g - 1) as f64;
            let i = (pos.floor() as usize).min(g - 2);
            (i, pos - i as f64)
        };
        if rem == 3 {
            let (s0, s1, s2) = (self.strides[d], self.strides[d + 1], self.strides[d + 2]);
            let ((i0, rx), (i1, ry), (i2, rz)) = (at(d), at(d + 1), at(d + 2));
            let b = base + i0 * s0 + i1 * s1 + i2 * s2;
            let v = |off: usize, k: usize| self.data[b + off + k];
            let (a, bb, c) = tetra_corners(rx, ry, rz, s0, s1, s2);
            for (k, o) in out.iter_mut().enumerate().take(n) {
                let (c0, ca, cb, c1) = (v(0, k), v(a, k), v(bb, k), v(c, k));
                // Along the path 0 -> a -> bb -> 1 (= s0 + s1 + s2), with the
                // fractions sorted largest first.
                let (f1, f2, f3) = sorted3(rx, ry, rz);
                *o = c0 + (ca - c0) * f1 + (cb - ca) * f2 + (c1 - cb) * f3;
            }
            return;
        }
        let (i, f) = at(d);
        let lo = base + i * self.strides[d];
        self.interp(d + 1, lo, x, out);
        if f > 0.0 {
            let mut hi = [0.0; 16];
            self.interp(d + 1, lo + self.strides[d], x, &mut hi);
            for k in 0..n {
                out[k] += (hi[k] - out[k]) * f;
            }
        }
    }
}

/// The two inner vertices of the tetrahedron that holds `(rx, ry, rz)` in a
/// unit cube with these strides, as offsets from the low corner; the outer
/// vertex is `s0 + s1 + s2`.
fn tetra_corners(rx: f64, ry: f64, rz: f64, s0: usize, s1: usize, s2: usize) -> (usize, usize, usize) {
    let all = s0 + s1 + s2;
    let (a, b) = if rx >= ry {
        if ry >= rz {
            (s0, s0 + s1)
        } else if rx >= rz {
            (s0, s0 + s2)
        } else {
            (s2, s0 + s2)
        }
    } else if rx >= rz {
        (s1, s0 + s1)
    } else if ry >= rz {
        (s1, s1 + s2)
    } else {
        (s2, s1 + s2)
    };
    (a, b, all)
}

fn sorted3(a: f64, b: f64, c: f64) -> (f64, f64, f64) {
    let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
    if c >= hi {
        (c, hi, lo)
    } else if c >= lo {
        (hi, c, lo)
    } else {
        (hi, lo, c)
    }
}

#[derive(Debug)]
enum Stage {
    Curves(Vec<Curve>),
    /// Row-major 3x3, then three offsets (`lutAtoBType` matrix, 10.13.4).
    Matrix([f64; 12]),
    Clut(Clut),
}

/// A device-to-PCS transform, as the profile describes it.
#[derive(Debug)]
pub(super) struct Pipeline {
    pub(super) inputs: usize,
    stages: Vec<Stage>,
    encoding: Encoding,
    /// Scale the perceptual reference medium black to zero.
    black_scaling: bool,
    xyz_to_srgb: [[f64; 3]; 3],
}

impl Pipeline {
    fn parse(tag: &[u8], inputs: usize, pcs: Pcs) -> Option<Pipeline> {
        let (stages, encoding) = match tag.get(..4)? {
            b"mft1" => (parse_lut(tag, inputs, false)?, if pcs == Pcs::Lab { Encoding::LabV4 } else { Encoding::Xyz }),
            b"mft2" => {
                (parse_lut(tag, inputs, true)?, if pcs == Pcs::Lab { Encoding::LabLegacy16 } else { Encoding::Xyz })
            }
            b"mAB " => (parse_atob(tag, inputs)?, if pcs == Pcs::Lab { Encoding::LabV4 } else { Encoding::Xyz }),
            _ => return None,
        };
        Some(Pipeline { inputs, stages, encoding, black_scaling: false, xyz_to_srgb: invert(&SRGB_TO_D50)? })
    }

    /// Device values (0..1) to PCS values (0..1, encoded).
    fn pcs(&self, input: &[f64]) -> [f64; 3] {
        let mut v = [0.0f64; 16];
        let mut n = self.inputs.min(16);
        v[..n].copy_from_slice(&input[..n]);
        for stage in &self.stages {
            match stage {
                Stage::Curves(curves) => {
                    for (x, c) in v.iter_mut().zip(curves) {
                        *x = c.eval(*x);
                    }
                }
                Stage::Matrix(m) => {
                    let x = [v[0], v[1], v[2]];
                    for (i, o) in v.iter_mut().enumerate().take(3) {
                        *o = (m[i * 3] * x[0] + m[i * 3 + 1] * x[1] + m[i * 3 + 2] * x[2] + m[9 + i]).clamp(0.0, 1.0);
                    }
                }
                Stage::Clut(clut) => {
                    let mut out = [0.0; 16];
                    clut.eval(&v[..n], &mut out);
                    n = clut.outputs;
                    v = out;
                }
            }
        }
        [v[0], v[1], v[2]]
    }

    /// Device values (0..1) to linear sRGB, unclamped.
    pub(super) fn linear_srgb(&self, input: &[f64]) -> [f64; 3] {
        let [a, b, c] = self.pcs(input);
        let xyz = match self.encoding {
            Encoding::Xyz => [a, b, c].map(|v| v * 65535.0 / 32768.0),
            Encoding::LabV4 => lab_to_xyz([a * 100.0, b * 255.0 - 128.0, c * 255.0 - 128.0]),
            Encoding::LabLegacy16 => {
                let s = 65535.0 / 65280.0;
                lab_to_xyz([a * 100.0 * s, b * 65535.0 / 256.0 - 128.0, c * 65535.0 / 256.0 - 128.0])
            }
        };
        let xyz = if self.black_scaling { scale_black(xyz) } else { xyz };
        mul_vec(&self.xyz_to_srgb, xyz)
    }

    /// Device values (0..1) to encoded sRGB, 0..=255 for colours in the
    /// gamut (not rounded). Out of gamut, the sRGB curve is extended (odd
    /// symmetric below zero): the grid interpolates these values and clamps
    /// afterwards, which keeps the kink of the clamp out of the cells (a
    /// channel that crosses zero inside a cell would otherwise come out up
    /// to 15 steps too bright, since the curve is steep near zero).
    pub(super) fn srgb(&self, input: &[f64]) -> [f32; 3] {
        self.linear_srgb(input).map(|y| {
            let y = if y.is_nan() { 0.0 } else { y.clamp(-16.0, 16.0) };
            (linear_to_srgb(y.abs()).copysign(y) * 255.0) as f32
        })
    }
}

/// The perceptual reference medium black in the PCS (ICC.1:2022 6.3.4.4).
const PRM_BLACK: [f64; 3] = [0.003_36, 0.003_473_1, 0.002_87];

/// Linear black point scaling, per XYZ component, that takes the perceptual
/// reference medium black to zero and keeps the D50 white.
fn scale_black(xyz: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| (xyz[i] - PRM_BLACK[i]) * D50[i] / (D50[i] - PRM_BLACK[i]))
}

/// CIELAB (D50) to XYZ (CIE 15, the inverse of the Lab formulae).
fn lab_to_xyz([l, a, b]: [f64; 3]) -> [f64; 3] {
    let finv = |t: f64| {
        const E: f64 = 6.0 / 29.0;
        if t > E { t * t * t } else { 3.0 * E * E * (t - 4.0 / 29.0) }
    };
    let fy = (l + 16.0) / 116.0;
    [D50[0] * finv(fy + a / 500.0), D50[1] * finv(fy), D50[2] * finv(fy - b / 200.0)]
}

/// `lut8Type` or `lut16Type` with `inputs` input channels and three outputs.
fn parse_lut(tag: &[u8], inputs: usize, sixteen: bool) -> Option<Vec<Stage>> {
    let (i, o, g) = (usize::from(*tag.get(8)?), usize::from(*tag.get(9)?), usize::from(*tag.get(10)?));
    if i != inputs || o != 3 {
        return None;
    }
    let (n, m, mut at) = if sixteen {
        (usize::from(crate::u16be(tag, 48)?), usize::from(crate::u16be(tag, 50)?), 52)
    } else {
        (256, 256, 48)
    };
    if !(2..=4096).contains(&n) || !(2..=4096).contains(&m) {
        return None;
    }
    let width = if sixteen { 2 } else { 1 };
    let sample = |at: usize| -> Option<u16> {
        if sixteen { crate::u16be(tag, at) } else { tag.get(at).map(|&v| u16::from(v) * 257) }
    };
    let table = |len: usize, at: &mut usize| -> Option<Curve> {
        let t = (0..len).map(|k| sample(*at + k * width)).collect::<Option<Vec<u16>>>()?;
        *at += len * width;
        Some(Curve::Table(t))
    };
    let input_curves = (0..i).map(|_| table(n, &mut at)).collect::<Option<Vec<_>>>()?;
    let max = if sixteen { 65535.0 } else { 255.0 };
    let clut_at = at;
    let clut = Clut::new(vec![g; i], o, |k| {
        let at = clut_at + k * width;
        if sixteen { crate::u16be(tag, at).map(f64::from) } else { tag.get(at).map(|&v| f64::from(v)) }.map(|v| v / max)
    })?;
    at += clut.data.len() * width;
    let output_curves = (0..o).map(|_| table(m, &mut at)).collect::<Option<Vec<_>>>()?;
    Some(vec![Stage::Curves(input_curves), Stage::Clut(clut), Stage::Curves(output_curves)])
}

/// The bytes a `curv` or `para` element takes, padded to four.
fn curve_len(data: &[u8]) -> Option<usize> {
    let len = match data.get(..4)? {
        b"curv" => 12 + 2 * crate::u32be(data, 8)? as usize,
        b"para" => 12 + 4 * [1, 3, 4, 5, 7].get(usize::from(crate::u16be(data, 8)?))?,
        _ => return None,
    };
    Some(len.div_ceil(4) * 4)
}

/// `count` curves stored one after another from `at`.
fn parse_curves(tag: &[u8], at: usize, count: usize) -> Option<Vec<Curve>> {
    let mut at = at;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let data = tag.get(at..)?;
        // A `curv` with one entry is a gamma; zero entries the identity.
        out.push(parse_curve(data)?);
        at = at.checked_add(curve_len(data)?)?;
    }
    Some(out)
}

/// `lutAtoBType` (10.13) with `inputs` input channels and three outputs.
fn parse_atob(tag: &[u8], inputs: usize) -> Option<Vec<Stage>> {
    let (i, o) = (usize::from(*tag.get(8)?), usize::from(*tag.get(9)?));
    if i != inputs || o != 3 {
        return None;
    }
    let offset = |k: usize| crate::u32be(tag, 12 + 4 * k).map(|v| v as usize);
    let (b, matrix, m, clut, a) = (offset(0)?, offset(1)?, offset(2)?, offset(3)?, offset(4)?);
    if [b, matrix, m, clut, a].iter().any(|&o| o >= tag.len()) {
        return None;
    }
    // B curves are required, M curves come with the matrix, A curves with
    // the CLUT; without a CLUT there are as many inputs as outputs.
    if b == 0 || (matrix != 0 && m == 0) || (clut != 0) != (a != 0) || (clut == 0 && i != o) {
        return None;
    }
    let mut stages = Vec::new();
    if a != 0 {
        stages.push(Stage::Curves(parse_curves(tag, a, i)?));
    }
    if clut != 0 {
        let grid: Vec<usize> = (0..i).map(|k| tag.get(clut + k).map(|&g| usize::from(g))).collect::<Option<_>>()?;
        let precision = *tag.get(clut + 16)?;
        let data = clut + 20;
        let c = match precision {
            1 => Clut::new(grid, o, |k| tag.get(data + k).map(|&v| f64::from(v) / 255.0))?,
            2 => Clut::new(grid, o, |k| crate::u16be(tag, data + 2 * k).map(|v| f64::from(v) / 65535.0))?,
            _ => return None,
        };
        stages.push(Stage::Clut(c));
    }
    if m != 0 {
        stages.push(Stage::Curves(parse_curves(tag, m, o)?));
    }
    if matrix != 0 {
        let mut e = [0.0; 12];
        for (k, v) in e.iter_mut().enumerate() {
            *v = s15f16(tag, matrix + 4 * k)?;
        }
        stages.push(Stage::Matrix(e));
    }
    stages.push(Stage::Curves(parse_curves(tag, b, o)?));
    Some(stages)
}

/// Grid points per dimension of the precomputed tables.
const GRID_RGB: usize = 49;
const GRID_CMYK: usize = 21;
/// Entries of a grey table.
const GRID_GREY: usize = 4097;
/// Entries of the tables that place 16-bit samples in the grid.
const POS16_SIZE: usize = 4096;

/// A pipeline sampled on a grid. Each node holds the colour twice, as
/// encoded sRGB (0..=255) and as linear sRGB, both unclamped. A channel is
/// interpolated in the encoded values, which vary nearly linearly, unless
/// the cell crosses the edge of the gamut for it: the clamp puts a kink in
/// the encoded values there, and the sRGB curve is steep near zero, so a
/// channel that crosses zero within a cell came out up to 15 steps too
/// bright. Such cells interpolate the linear values and encode the result.
///
/// The nodes along each input are not evenly spaced: they are closer where
/// the output changes faster (near black, typically, where a 33-point
/// even grid is off by up to ten steps for a gamma-1.8 source), which
/// costs nothing per pixel since samples are placed by table lookup.
pub(super) struct Grid {
    inputs: usize,
    strides: [usize; 4],
    data: Vec<Node>,
    /// Linear R, G, B per node, read only in cells at the gamut's edge.
    linear: Vec<[f32; 3]>,
    /// Per input, the node positions (0..1).
    nodes: Vec<Vec<f64>>,
    /// Per input, 8-bit sample to (offset of the cell's low corner along
    /// that input, in nodes; fraction across the cell).
    at8: Vec<[(u32, f32); 256]>,
    /// Per input, `POS16_SIZE + 1` samples of the continuous grid position
    /// (cell + fraction), for 16-bit samples.
    pos16: Vec<Vec<f32>>,
    encode: &'static [u8],
    /// Per entry of `ORDER`, the offsets of a tetrahedron's other vertices.
    corners: [[usize; 3]; 8],
}

/// The axes of a cell sorted by fraction, largest first, indexed by
/// `(rx >= ry) | (ry >= rz) << 1 | (rx >= rz) << 2`. Indices 3 and 4 are
/// impossible.
const ORDER: [[usize; 3]; 8] = [[2, 1, 0], [2, 0, 1], [1, 2, 0], [0, 1, 2], [0, 1, 2], [0, 2, 1], [1, 0, 2], [0, 1, 2]];

#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct Node {
    /// Encoded R, G, B.
    enc: [f32; 3],
    /// Bit k: channel k is outside the gamut here.
    out: u32,
}

/// A point in a tetrahedron of the grid: the low corner, the offsets of the
/// three other vertices, and their weights.
struct Tetra {
    base: usize,
    corners: [usize; 3],
    weights: [f32; 3],
}

impl Grid {
    pub(super) fn new(p: &Pipeline) -> Grid {
        let inputs = p.inputs;
        let n = match inputs {
            1 => GRID_GREY,
            3 => GRID_RGB,
            _ => GRID_CMYK,
        };
        let nodes: Vec<Vec<f64>> = (0..inputs)
            .map(|c| if inputs == 1 { (0..n).map(|i| i as f64 / (n - 1) as f64).collect() } else { nodes(p, c, n) })
            .collect();
        let mut strides = [0; 4];
        for (d, s) in strides.iter_mut().enumerate().take(inputs) {
            *s = n.pow((inputs - 1 - d) as u32);
        }
        let total = n.pow(inputs as u32);
        let mut x = [0.0f64; 4];
        let mut data = Vec::with_capacity(total);
        let mut linear = Vec::with_capacity(total);
        for k in 0..total {
            for d in 0..inputs {
                x[d] = nodes[d][(k / strides[d]) % n];
            }
            let lin = p.linear_srgb(&x[..inputs]).map(|v| if v.is_nan() { 0.0 } else { v.clamp(-16.0, 16.0) });
            let enc = lin.map(|v| (linear_to_srgb(v.abs()).copysign(v) * 255.0) as f32);
            let out = (0..3).filter(|&k| !(0.0..=1.0).contains(&lin[k])).fold(0, |m, k| m | 1 << k);
            data.push(Node { enc, out });
            linear.push(lin.map(|v| v as f32));
        }
        let at8 = (0..inputs)
            .map(|c| {
                std::array::from_fn(|v| {
                    let (i, f) = cell(&nodes[c], v as f64 / 255.0);
                    (i * strides[c] as u32, f)
                })
            })
            .collect();
        let pos16 = nodes
            .iter()
            .map(|nd| {
                (0..=POS16_SIZE)
                    .map(|i| {
                        let (c, f) = cell(nd, i as f64 / POS16_SIZE as f64);
                        c as f32 + f
                    })
                    .collect()
            })
            .collect();
        // The vertices of the six tetrahedra, for the strides of the last
        // three dimensions, in the order of `ORDER`.
        let d = inputs.saturating_sub(3);
        let s = [strides[d], strides[d + 1], strides[d + 2]];
        let corners = ORDER.map(|[a, b, _]| [s[a], s[a] + s[b], s[0] + s[1] + s[2]]);
        Grid { inputs, strides, data, linear, nodes, at8, pos16, encode: encode_table(), corners }
    }

    fn at16(&self, c: usize, v: u16) -> (u32, f32) {
        let t = &self.pos16[c];
        let x = u32::from(v) * POS16_SIZE as u32;
        let (i, frac) = ((x / 65535) as usize, (x % 65535) as f32 / 65535.0);
        let pos = t[i] + (t[(i + 1).min(POS16_SIZE)] - t[i]) * frac;
        let last = (self.nodes[c].len() - 2) as f32;
        let cell = pos.floor().clamp(0.0, last);
        (cell as u32 * self.strides[c] as u32, (pos - cell).clamp(0.0, 1.0))
    }

    /// The tetrahedron that holds a point of the last three dimensions,
    /// chosen without branches: the three comparisons of the fractions
    /// index `ORDER`, which sorts the axes by fraction, largest first.
    #[inline(always)]
    fn tetra(&self, at: [(u32, f32); 3]) -> Tetra {
        let r = [at[0].1, at[1].1, at[2].1];
        let idx = usize::from(r[0] >= r[1]) | usize::from(r[1] >= r[2]) << 1 | usize::from(r[0] >= r[2]) << 2;
        let [a, b, c] = ORDER[idx];
        Tetra { base: (at[0].0 + at[1].0 + at[2].0) as usize, corners: self.corners[idx], weights: [r[a], r[b], r[c]] }
    }

    /// Encoded values in a tetrahedron (its low corner moved by `shift`),
    /// and which channels have a vertex out of gamut.
    #[inline(always)]
    fn interp(&self, t: &Tetra, shift: usize) -> ([f32; 3], u32) {
        let b = t.base + shift;
        let [w1, w2, w3] = t.weights;
        let (c0, ca, cm, c1) =
            (self.data[b], self.data[b + t.corners[0]], self.data[b + t.corners[1]], self.data[b + t.corners[2]]);
        let (c0, ca, cm, c1, out) = (c0.enc, ca.enc, cm.enc, c1.enc, c0.out | ca.out | cm.out | c1.out);
        (std::array::from_fn(|k| c0[k] + (ca[k] - c0[k]) * w1 + (cm[k] - ca[k]) * w2 + (c1[k] - cm[k]) * w3), out)
    }

    /// Linear values in a tetrahedron.
    #[inline(never)]
    fn interp_linear(&self, t: &Tetra, shift: usize) -> [f32; 3] {
        let b = t.base + shift;
        let [w1, w2, w3] = t.weights;
        let l = &self.linear;
        let (c0, ca, cm, c1) = (l[b], l[b + t.corners[0]], l[b + t.corners[1]], l[b + t.corners[2]]);
        std::array::from_fn(|k| c0[k] + (ca[k] - c0[k]) * w1 + (cm[k] - ca[k]) * w2 + (c1[k] - cm[k]) * w3)
    }

    /// Round the encoded values, or for channels out of gamut in the cell,
    /// encode the linear ones.
    #[inline(always)]
    fn finish(&self, enc: [f32; 3], out: u32, linear: impl Fn() -> [f32; 3]) -> [u8; 3] {
        let mut rgb = enc.map(|v| (v + 0.5).clamp(0.0, 255.0) as u8);
        if out != 0 {
            let lin = linear();
            for k in 0..3 {
                if out & 1 << k != 0 {
                    rgb[k] = encode_lookup(self.encode, lin[k]);
                }
            }
        }
        rgb
    }

    #[inline(always)]
    fn eval1(&self, (i, f): (u32, f32)) -> [u8; 3] {
        let lerp = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { std::array::from_fn(|k| a[k] + (b[k] - a[k]) * f) };
        let i = i as usize;
        let (a, b) = (self.data[i], self.data[i + 1]);
        self.finish(lerp(a.enc, b.enc), a.out | b.out, || lerp(self.linear[i], self.linear[i + 1]))
    }

    #[inline(always)]
    fn eval3(&self, at: [(u32, f32); 3]) -> [u8; 3] {
        let t = self.tetra(at);
        let (enc, out) = self.interp(&t, 0);
        self.finish(enc, out, || self.interp_linear(&t, 0))
    }

    /// Four inputs: linear along the first between two tetrahedral
    /// interpolations of the other three.
    #[inline(always)]
    fn eval4(&self, at: [(u32, f32); 4]) -> [u8; 3] {
        let (shift, f) = (at[0].0 as usize, at[0].1);
        let lerp = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { std::array::from_fn(|k| a[k] + (b[k] - a[k]) * f) };
        let t = self.tetra([at[1], at[2], at[3]]);
        let next = shift + self.strides[0];
        let ((lo, lo_out), (hi, hi_out)) = (self.interp(&t, shift), self.interp(&t, next));
        self.finish(lerp(lo, hi), lo_out | hi_out, || lerp(self.interp_linear(&t, shift), self.interp_linear(&t, next)))
    }

    /// 8-bit device values in (as many as the grid has inputs), 8-bit sRGB out.
    #[inline]
    pub(super) fn eval8(&self, v: &[u8]) -> [u8; 3] {
        let at = |c: usize| self.at8[c][usize::from(v[c])];
        match self.inputs {
            1 => self.eval1(at(0)),
            3 => self.eval3([at(0), at(1), at(2)]),
            _ => self.eval4([at(0), at(1), at(2), at(3)]),
        }
    }

    /// 16-bit device values in, 8-bit sRGB out.
    pub(super) fn eval16(&self, v: &[u16]) -> [u8; 3] {
        let at = |c: usize| self.at16(c, v[c]);
        match self.inputs {
            1 => self.eval1(at(0)),
            3 => self.eval3([at(0), at(1), at(2)]),
            _ => self.eval4([at(0), at(1), at(2), at(3)]),
        }
    }

    /// Convert the RGB (or, for grey, the R) of every RGBA pixel in place.
    pub(super) fn apply_rgba(&self, rgba: &mut [u8]) {
        let px = rgba.as_chunks_mut::<4>().0;
        if self.inputs == 1 {
            for p in px {
                let rgb = self.eval1(self.at8[0][usize::from(p[0])]);
                p[..3].copy_from_slice(&rgb);
            }
        } else {
            let (t0, t1, t2) = (&self.at8[0], &self.at8[1], &self.at8[2]);
            // Runs of one colour (flat areas) are converted once.
            let mut last: Option<([u8; 3], [u8; 3])> = None;
            for p in px {
                let key = [p[0], p[1], p[2]];
                let rgb = match last {
                    Some((k, v)) if k == key => v,
                    _ => {
                        let v = self.eval3([t0[usize::from(p[0])], t1[usize::from(p[1])], t2[usize::from(p[2])]]);
                        last = Some((key, v));
                        v
                    }
                };
                p[..3].copy_from_slice(&rgb);
            }
        }
    }

    /// Packed 8-bit CMYK to the RGB of RGBA pixels.
    pub(super) fn cmyk_to_rgba(&self, cmyk: &[u8], rgba: &mut [u8]) {
        let (t0, t1, t2, t3) = (&self.at8[0], &self.at8[1], &self.at8[2], &self.at8[3]);
        let mut last: Option<([u8; 4], [u8; 3])> = None;
        for (p, c) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(cmyk.as_chunks::<4>().0) {
            let rgb = match last {
                Some((k, v)) if k == *c => v,
                _ => {
                    let at = [t0[usize::from(c[0])], t1[usize::from(c[1])], t2[usize::from(c[2])], t3[usize::from(c[3])]];
                    let v = self.eval4(at);
                    last = Some((*c, v));
                    v
                }
            };
            p[..3].copy_from_slice(&rgb);
        }
    }

    /// Whether every grid point of an RGB or grey table maps to itself
    /// within half a step: an sRGB profile in all but name.
    pub(super) fn is_identity(&self) -> bool {
        let n = self.nodes[0].len();
        let close = |c: f32, x: f64| (f64::from(c) - x * 255.0).abs() < 0.5;
        match self.inputs {
            1 => self.data.iter().zip(&self.nodes[0]).all(|(v, &x)| v.enc.iter().all(|&c| close(c, x))),
            3 => self.data.iter().enumerate().all(|(k, v)| {
                let idx = [k / (n * n), (k / n) % n, k % n];
                (0..3).all(|c| close(v.enc[c], self.nodes[c][idx[c]]))
            }),
            _ => false,
        }
    }
}

/// The cell of `nodes` that holds `x`, and the fraction across it.
fn cell(nodes: &[f64], x: f64) -> (u32, f32) {
    let x = x.clamp(0.0, 1.0);
    let last = nodes.len() - 2;
    let i = nodes[1..=last].partition_point(|&p| p <= x);
    let (lo, hi) = (nodes[i], nodes[i + 1]);
    let f = if hi > lo { ((x - lo) / (hi - lo)).clamp(0.0, 1.0) } else { 0.0 };
    (i as u32, f as f32)
}

/// Positions (0..1) of `n` grid nodes along input `c`, half evenly spaced
/// and half by the change of the output along a ramp of that input (from
/// black, or from white for CMYK), so that cells are shorter where the
/// output changes fast.
fn nodes(p: &Pipeline, c: usize, n: usize) -> Vec<f64> {
    const STEPS: usize = 512;
    let mut x = [0.0; 4];
    let mut length = Vec::with_capacity(STEPS + 1);
    let mut total = 0.0;
    let mut prev = p.srgb(&x[..p.inputs]);
    length.push(0.0);
    for s in 1..=STEPS {
        x[c] = s as f64 / STEPS as f64;
        let out = p.srgb(&x[..p.inputs]);
        total += (0..3).map(|k| f64::from((out[k] - prev[k]).abs())).sum::<f64>();
        length.push(total);
        prev = out;
    }
    let weight = |s: usize| {
        let even = s as f64 / STEPS as f64;
        if total > 1e-6 { 0.5 * even + 0.5 * length[s] / total } else { even }
    };
    let mut out = Vec::with_capacity(n);
    let mut s = 0;
    for i in 0..n {
        let target = i as f64 / (n - 1) as f64;
        while s < STEPS - 1 && weight(s + 1) < target {
            s += 1;
        }
        let (w0, w1) = (weight(s), weight(s + 1));
        let f = if w1 > w0 { ((target - w0) / (w1 - w0)).clamp(0.0, 1.0) } else { 0.0 };
        out.push(((s as f64 + f) / STEPS as f64).clamp(0.0, 1.0));
    }
    out[0] = 0.0;
    out[n - 1] = 1.0;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colour::{cmyk_icc_transform, icc_transform};

    type Converter = Box<dyn Fn(&[u8]) -> [u8; 3]>;

    fn data(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/icc").join(name)).unwrap()
    }

    /// `(device values, littleCMS sRGB)` lines of a reference file.
    fn reference(name: &str) -> Vec<(Vec<u8>, [u8; 3])> {
        let text = String::from_utf8(data(name)).unwrap();
        let nums = |s: &str| s.split(',').map(|v| v.parse::<u8>().unwrap()).collect::<Vec<u8>>();
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .map(|l| {
                let (a, b) = l.split_once(' ').unwrap();
                let out = nums(b);
                (nums(a), [out[0], out[1], out[2]])
            })
            .collect()
    }

    /// Max and mean of the per-channel differences.
    fn stats(diffs: impl Iterator<Item = f64>) -> (f64, f64) {
        let (mut max, mut sum, mut n) = (0.0f64, 0.0, 0);
        for d in diffs {
            max = max.max(d);
            sum += d;
            n += 1;
        }
        (max, sum / f64::from(n.max(1)))
    }

    /// Compare one generated profile with littleCMS (exact, unoptimised):
    /// the pipeline, unrounded, must be within a step everywhere; the grid
    /// the pixels go through within `grid_max` and `grid_mean` steps.
    /// (littleCMS's own optimised transforms are off from its exact ones by
    /// 5 to 22 steps on these profiles, mostly at the edge of the gamut.)
    fn check(name: &str, grid_max: u8, grid_mean: f64) {
        let icc = data(&format!("{name}.icc"));
        let refs = reference(&format!("{name}.icc.txt"));
        let parsed = Icc::parse(&icc).unwrap();
        let pipeline = parsed.a2b().unwrap_or_else(|| panic!("{name}: no pipeline"));
        let exact = stats(refs.iter().flat_map(|(dev, want)| {
            let x: Vec<f64> = dev.iter().map(|&v| f64::from(v) / 255.0).collect();
            let got = pipeline.srgb(&x).map(|v| v.clamp(0.0, 255.0));
            (0..3).map(move |k| (f64::from(got[k]) - f64::from(want[k])).abs())
        }));
        let fast: Converter = if &parsed.space == b"CMYK" {
            let t = cmyk_icc_transform(&icc).unwrap();
            Box::new(move |d| t.apply_cmyk([d[0], d[1], d[2], d[3]]))
        } else {
            let t = icc_transform(&icc).unwrap();
            Box::new(move |d| if d.len() == 1 { t.rgb8([d[0]; 3]) } else { t.rgb8([d[0], d[1], d[2]]) })
        };
        let grid = stats(refs.iter().flat_map(|(dev, want)| {
            let got = fast(dev);
            (0..3).map(move |k| f64::from(got[k].abs_diff(want[k])))
        }));
        eprintln!("{name}: exact max {:.3} mean {:.3}; 8-bit max {} mean {:.3}", exact.0, exact.1, grid.0, grid.1);
        if let Some((dev, want)) = refs.iter().max_by_key(|(dev, want)| {
            let got = fast(dev);
            (0..3).map(|k| got[k].abs_diff(want[k])).max()
        }) {
            let x: Vec<f64> = dev.iter().map(|&v| f64::from(v) / 255.0).collect();
            eprintln!("  worst {dev:?}: littleCMS {want:?}, grid {:?}, exact {:?}", fast(dev), pipeline.srgb(&x).map(|v| v.clamp(0.0, 255.0)));
        }
        assert!(exact.0 <= 1.0, "{name}: exact pipeline off by {} from littleCMS", exact.0);
        assert!(grid.0 <= f64::from(grid_max), "{name}: 8-bit transform off by {} from littleCMS", grid.0);
        assert!(grid.1 <= grid_mean, "{name}: 8-bit transform off by {} on average", grid.1);
    }

    #[test]
    fn rgb_lut16_lab_v2() {
        check("icc_rgb_lut16_lab_v2", 4, 0.2);
    }

    #[test]
    fn rgb_lut8_xyz_v2() {
        check("icc_rgb_lut8_xyz_v2", 20, 0.5);
    }

    #[test]
    fn rgb_mab_xyz_v4() {
        check("icc_rgb_mab_xyz_v4", 4, 0.2);
    }

    #[test]
    fn rgb_mab_lab_v4_uses_a2b0() {
        check("icc_rgb_mab_lab_v4", 4, 0.2);
    }

    #[test]
    fn rgb_mab_matrix_v4() {
        check("icc_rgb_mab_matrix_v4", 4, 0.2);
    }

    #[test]
    fn grey_mab_lab_v4() {
        check("icc_grey_mab_lab_v4", 4, 0.2);
    }

    #[test]
    fn cmyk_lut16_lab_v2() {
        check("icc_cmyk_lut16_lab_v2", 4, 0.2);
    }

    #[test]
    fn cmyk_mab_lab_v4() {
        check("icc_cmyk_mab_lab_v4", 4, 0.2);
    }

    #[test]
    fn cmyk_a2b1_only() {
        check("icc_cmyk_a2b1_lut8_v2", 4, 0.2);
    }

    #[test]
    fn srgb_as_a_lut_changes_nothing() {
        let icc = data("icc_rgb_srgb_mab_v2.icc");
        assert!(Icc::parse(&icc).unwrap().a2b().is_some());
        assert!(icc_transform(&icc).is_none());
        // Not a CMYK profile.
        assert!(cmyk_icc_transform(&icc).is_none());
    }

    /// A profile that comes with Windows, against littleCMS's results for
    /// it (written by icc_generate.py; the profile itself is not in the
    /// repository). Skipped where the profile is missing or different.
    fn check_system(path: &str, reference: &str) -> Option<((f64, f64), (f64, f64))> {
        let icc = std::fs::read(path).ok()?;
        let refs = self::reference(reference);
        let header = String::from_utf8(data(reference)).unwrap();
        if !header.lines().next().unwrap().contains(&format!("({} bytes)", icc.len())) {
            eprintln!("{path} is not the profile the reference was made from; skipped");
            return None;
        }
        let parsed = Icc::parse(&icc).unwrap();
        let pipeline = parsed.a2b().unwrap();
        let exact = stats(refs.iter().flat_map(|(dev, want)| {
            let x: Vec<f64> = dev.iter().map(|&v| f64::from(v) / 255.0).collect();
            let got = pipeline.srgb(&x).map(|v| v.clamp(0.0, 255.0));
            (0..3).map(move |k| (f64::from(got[k]) - f64::from(want[k])).abs())
        }));
        let fast: Converter = if &parsed.space == b"CMYK" {
            let t = cmyk_icc_transform(&icc).unwrap();
            Box::new(move |d| t.apply_cmyk([d[0], d[1], d[2], d[3]]))
        } else {
            let t = icc_transform(&icc).unwrap();
            Box::new(move |d| t.rgb8([d[0], d[1], d[2]]))
        };
        let grid = stats(refs.iter().flat_map(|(dev, want)| {
            let got = fast(dev);
            (0..3).map(move |k| f64::from(got[k].abs_diff(want[k])))
        }));
        eprintln!(
            "{path}: {} samples; exact max {:.3} mean {:.3}; 8-bit max {} mean {:.3}",
            refs.len(),
            exact.0,
            exact.1,
            grid.0,
            grid.1
        );
        Some((exact, grid))
    }

    #[test]
    fn system_rswop() {
        // Windows' "Recommended SWOP" (v2 output, CMYK, Lab, lut16).
        if let Some((exact, grid)) =
            check_system("C:/Windows/System32/spool/drivers/color/RSWOP.icm", "icc_system_rswop.txt")
        {
            assert!(exact.0 <= 1.0 && grid.0 <= 4.0 && grid.1 <= 0.2, "{exact:?} {grid:?}");
        }
    }

    #[test]
    fn system_canon_scanner() {
        // A Canon scanner profile (v2 input, RGB, Lab, lut16 with a 33-point grid).
        if let Some((exact, grid)) =
            check_system("C:/Windows/System32/spool/drivers/color/CNSR0E.ICC", "icc_system_cnsr0e.txt")
        {
            assert!(exact.0 <= 1.0 && grid.0 <= 4.0 && grid.1 <= 0.2, "{exact:?} {grid:?}");
        }
    }

    /// Cut, flipped and bent profiles: never a panic, and nothing huge.
    #[test]
    fn damaged_lut_profiles() {
        let names = [
            "icc_rgb_lut16_lab_v2.icc",
            "icc_rgb_lut8_xyz_v2.icc",
            "icc_rgb_mab_xyz_v4.icc",
            "icc_grey_mab_lab_v4.icc",
            "icc_cmyk_lut16_lab_v2.icc",
            "icc_cmyk_mab_lab_v4.icc",
        ];
        let try_one = |icc: &[u8], full: bool| {
            if let Some(p) = Icc::parse(icc).and_then(|i| i.a2b()) {
                for x in [[0.0; 4], [1.0; 4], [0.3, 0.7, 0.1, 0.9]] {
                    let _ = p.srgb(&x[..p.inputs]);
                }
            }
            if full {
                if let Some(t) = icc_transform(icc) {
                    let _ = (t.rgb8([1, 2, 3]), t.rgb16([0, 40000, 65535]));
                }
                if let Some(t) = cmyk_icc_transform(icc) {
                    let _ = (t.apply_cmyk([1, 2, 3, 4]), t.apply_cmyk16([0, 40000, 65535, 9]));
                }
            }
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 16) as usize % n.max(1)
        };
        for name in names {
            let good = data(name);
            for cut in (0..good.len()).step_by(7) {
                try_one(&good[..cut], cut % 1001 == 0);
            }
            for i in 0..good.len() {
                let mut bad = good.clone();
                bad[i] ^= 0xa5;
                try_one(&bad, i % 1009 == 0);
            }
            // Bent counts, offsets and sizes: big-endian words set to
            // extreme values.
            for round in 0..400 {
                let mut bad = good.clone();
                let at = rnd(bad.len().saturating_sub(4)) & !1;
                let v: [u8; 4] = match round % 4 {
                    0 => [0xff; 4],
                    1 => [0; 4],
                    2 => [0, 0, 0xff, 0xff],
                    _ => (rnd(1 << 30) as u32).to_be_bytes(),
                };
                bad[at..at + 4].copy_from_slice(&v);
                try_one(&bad, round % 100 == 0);
            }
        }
    }

    /// An Adobe CMYK JPEG with a CMYK profile: converted through the
    /// profile, as littleCMS does (from Pillow's decoding of the same file,
    /// whose IDCT may differ from ours by a step or so).
    #[test]
    fn jpeg_cmyk_with_profile() {
        let image = crate::decode(&data("icc_cmyk.jpg")).unwrap();
        let refs = reference("icc_cmyk.jpg.txt");
        assert_eq!(refs.len(), image.rgba.len() / 4);
        let got: Vec<[u8; 3]> = image.rgba.as_chunks::<4>().0.iter().map(|p| [p[0], p[1], p[2]]).collect();
        let d = stats(got.iter().zip(&refs).flat_map(|(g, (_, w))| (0..3).map(move |k| f64::from(g[k].abs_diff(w[k])))));
        eprintln!("icc_cmyk.jpg: max {} mean {:.3}", d.0, d.1);
        assert!(d.0 <= 6.0 && d.1 <= 1.0, "{d:?}");
        // The naive conversion, for comparison, is far off.
        let naive = stats(refs.iter().flat_map(|(ink, w)| {
            let rgb = crate::colour::adobe_cmyk(None, [ink[0], ink[1], ink[2], ink[3]].map(|v| 255 - v));
            (0..3).map(move |k| f64::from(rgb[k].abs_diff(w[k])))
        }));
        assert!(naive.1 > 10.0, "{naive:?}");
    }

    /// Time a 4000 x 3000 image through an RGB and a CMYK LUT profile.
    /// `cargo test --release -p slop_image lut_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn lut_speed() {
        let (w, h) = (4000usize, 3000usize);
        // Noise (every pixel a different cell: the worst case for caches),
        // and smooth gradients with a little noise, more like a photo.
        let noise: Vec<u8> = (0..w * h * 4).map(|i| ((i * 2_654_435_761) >> 13) as u8).collect();
        let smooth: Vec<u8> = (0..w * h * 4)
            .map(|i| {
                let (p, c) = (i / 4, i % 4);
                let (x, y) = (p % w, p / w);
                let n = ((i * 2_654_435_761) >> 20) % 5;
                ([x * 255 / w, y * 255 / h, (x + y) * 255 / (w + h), (x * y) % 256][c] + n).min(255) as u8
            })
            .collect();
        let time = |what: &str, f: &dyn Fn(&mut Vec<u8>, &[u8])| {
            for (kind, input) in [("noise", &noise), ("smooth", &smooth)] {
                let mut out = input.clone();
                let start = std::time::Instant::now();
                f(&mut out, input);
                eprintln!("{what}: {w}x{h} {kind} in {:?}", start.elapsed());
            }
        };
        let mut profiles = vec![("icc_rgb_mab_xyz_v4.icc", data("icc_rgb_mab_xyz_v4.icc"))];
        profiles.push(("icc_cmyk_lut16_lab_v2.icc", data("icc_cmyk_lut16_lab_v2.icc")));
        if let Ok(icc) = std::fs::read("C:/Windows/System32/spool/drivers/color/RSWOP.icm") {
            profiles.push(("RSWOP.icm", icc));
        }
        for (name, icc) in &profiles {
            let start = std::time::Instant::now();
            if let Some(t) = cmyk_icc_transform(icc) {
                eprintln!("{name}: build {:?}", start.elapsed());
                time(name, &|out, input| t.convert(input, out));
            } else {
                let t = icc_transform(icc).unwrap();
                eprintln!("{name}: build {:?}", start.elapsed());
                time(name, &|out, _| t.apply(out));
            }
        }
        let p3 = crate::colour::Profile::display_p3().transform().unwrap();
        time("Display P3 (matrix/TRC, for comparison)", &|out, _| p3.apply(out));
    }
}
