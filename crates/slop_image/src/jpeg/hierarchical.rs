//! Full-precision reconstruction (12-bit DCT, and every frame of the
//! hierarchical mode), and the hierarchical mode itself (T.81 annex J).
//!
//! A hierarchical image starts with a DHP segment giving the size and
//! components of the finished image. Its first frame for each component is
//! an ordinary (non-differential) one, perhaps at a lower resolution; the
//! differential frames after it (SOF5-7, SOF13-15) each code the difference
//! between the image and the reconstruction so far, which an EXP segment
//! may first ask to be doubled in width or height. Differential DCT frames
//! have no level shift and no DC prediction; differential lossless frames
//! no prediction at all; the differences are added modulo 2^16 (J.2.1).

use super::{Component, Decoder};
use crate::{ImageError, check_size};

/// The DHP segment, and the reconstruction of each of its components so far.
pub(super) struct Hierarchy {
    pub precision: u32,
    width: usize,
    height: usize,
    /// (component id, sampling factors) of the finished image.
    components: Vec<(u8, usize, usize)>,
    references: Vec<Option<Reference>>,
    /// Whether the last frame of each component was lossless.
    lossless: Vec<bool>,
    /// The EXP segment for the next frame, and the one of the current frame.
    pending: (bool, bool),
    current: (bool, bool),
}

/// A component's reconstructed samples, modulo 2^16.
struct Reference {
    width: usize,
    height: usize,
    samples: Vec<i32>,
}

impl Reference {
    fn at(&self, x: usize, y: usize) -> i32 {
        self.samples[y.min(self.height - 1) * self.width + x.min(self.width - 1)]
    }

    /// J.1.1.2: double the width and/or the height by bilinear interpolation.
    /// The new samples between two old ones are their mean, truncated; the
    /// last column and line are repeated to make the ones after them.
    fn expand(self, (h, v): (bool, bool)) -> Reference {
        let mut r = self;
        if h {
            let mut samples = Vec::with_capacity(r.width * 2 * r.height);
            for y in 0..r.height {
                for x in 0..r.width {
                    let (a, b) = (r.at(x, y), r.at(x + 1, y));
                    samples.push(a);
                    samples.push((a + b) >> 1);
                }
            }
            r = Reference { width: r.width * 2, height: r.height, samples };
        }
        if v {
            let mut samples = Vec::with_capacity(r.width * r.height * 2);
            for y in 0..r.height {
                samples.extend_from_slice(&r.samples[y * r.width..][..r.width]);
                for x in 0..r.width {
                    samples.push((r.at(x, y) + r.at(x, y + 1)) >> 1);
                }
            }
            r = Reference { width: r.width, height: r.height * 2, samples };
        }
        r
    }
}

impl Decoder {
    /// DHP (B.3.2): laid out like a frame header, with no quantisation tables.
    pub(super) fn define_hierarchy(&mut self, seg: &[u8]) -> Result<(), ImageError> {
        if self.hierarchy.is_some() || !self.components.is_empty() {
            return Err(ImageError::Invalid("JPEG DHP after a frame"));
        }
        if seg.len() < 6 {
            return Err(ImageError::Truncated);
        }
        let precision = u32::from(seg[0]);
        if !(2..=16).contains(&precision) {
            return Err(ImageError::Unsupported("JPEG sample precision"));
        }
        let height = u32::from(u16::from_be_bytes([seg[1], seg[2]]));
        let width = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
        check_size(width, height)?;
        let n = usize::from(seg[5]);
        if !matches!(n, 1 | 3 | 4) {
            return Err(ImageError::Unsupported("JPEG component count"));
        }
        let spec = seg.get(6..6 + n * 3).ok_or(ImageError::Truncated)?;
        let mut components = Vec::new();
        for c in spec.as_chunks::<3>().0 {
            let (h, v) = (usize::from(c[1] >> 4), usize::from(c[1] & 15));
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                return Err(ImageError::Invalid("JPEG DHP component"));
            }
            components.push(if n == 1 { (c[0], 1, 1) } else { (c[0], h, v) });
        }
        self.hierarchy = Some(Hierarchy {
            precision,
            width: width as usize,
            height: height as usize,
            references: components.iter().map(|_| None).collect(),
            lossless: vec![false; n],
            components,
            pending: (false, false),
            current: (false, false),
        });
        Ok(())
    }

    /// EXP (B.3.3): expand the references for the next frame.
    pub(super) fn expand(&mut self, seg: &[u8]) -> Result<(), ImageError> {
        let h = self.hierarchy.as_mut().ok_or(ImageError::Invalid("JPEG EXP outside hierarchical mode"))?;
        let e = *seg.first().ok_or(ImageError::Truncated)?;
        h.pending = (e >> 4 != 0, e & 15 != 0);
        Ok(())
    }

    /// Called as a hierarchical frame starts: its EXP segment is the one
    /// read since the last frame.
    pub(super) fn start_hierarchical_frame(&mut self) {
        if let Some(h) = &mut self.hierarchy {
            h.current = std::mem::take(&mut h.pending);
        }
    }

    /// The frame is complete: its components become the references, the
    /// differences of a differential frame added to the old ones.
    pub(super) fn end_hierarchical_frame(&mut self) -> Result<(), ImageError> {
        for i in 0..self.components.len() {
            let samples = self.reconstruct(&self.components[i])?;
            let c = &self.components[i];
            let (differential, lossless) = (self.differential, self.lossless);
            let Some(h) = &mut self.hierarchy else { return Ok(()) };
            let Some(k) = h.components.iter().position(|&(id, _, _)| id == c.id) else { continue };
            let (width, height) = (c.width.max(1), c.height.max(1));
            let samples = if differential {
                // Without a reference there is nothing to add the differences to.
                let Some(old) = h.references[k].take() else { continue };
                let old = old.expand(h.current);
                let mut out = samples;
                for y in 0..height {
                    for x in 0..width {
                        let v = &mut out[y * width + x];
                        *v = old.at(x, y).wrapping_add(*v) & 0xffff;
                    }
                }
                out
            } else {
                samples
            };
            h.references[k] = Some(Reference { width, height, samples });
            h.lossless[k] = lossless;
        }
        self.components.clear();
        Ok(())
    }

    /// After the last frame: the references become the components of the
    /// image, as 8-bit planes at the size the DHP segment gives.
    pub(super) fn hierarchical_output(&mut self) -> Result<(), ImageError> {
        let Some(h) = self.hierarchy.take() else { return Ok(()) };
        (self.width, self.height) = (h.width, h.height);
        self.h_max = h.components.iter().map(|c| c.1).max().unwrap_or(1);
        self.v_max = h.components.iter().map(|c| c.2).max().unwrap_or(1);
        let max = (1i32 << h.precision) - 1;
        self.components.clear();
        for (k, &(id, ch, cv)) in h.components.iter().enumerate() {
            let width = (h.width * ch).div_ceil(self.h_max);
            let height = (h.height * cv).div_ceil(self.v_max);
            let blocks_w = width.div_ceil(8);
            let stride = blocks_w * 8;
            let mut plane = vec![128u8; stride * height];
            if let Some(r) = &h.references[k] {
                // A file cut short may end before the full-size frames: what
                // there is is stretched to fit, as a preview.
                for y in 0..height {
                    for x in 0..width {
                        let (sx, sy) = if (r.width, r.height) == (width, height) {
                            (x, y)
                        } else {
                            (x * r.width / width, y * r.height / height)
                        };
                        let mut v = r.at(sx, sy) & 0xffff;
                        // Below 16 bits, values past the top are negative
                        // ones that went round (a lossy last frame).
                        if h.precision < 16 && v >= 0x8000 {
                            v = 0;
                        }
                        plane[y * stride + x] = super::to_8_bits(v.min(max), h.precision, h.lossless[k]);
                    }
                }
            }
            self.components.push(Component { id, h: ch, v: cv, blocks_w, width, height, plane, ..Default::default() });
        }
        Ok(())
    }

    /// A component's samples at full precision, `width` by `height`: the
    /// inverse DCT of its coefficients (level-shifted and clamped, except in
    /// differential frames), or its lossless samples (modulo 2^16).
    pub(super) fn reconstruct(&self, c: &Component) -> Result<Vec<i32>, ImageError> {
        let (w, h) = (c.width.max(1), c.height.max(1));
        let mut out = vec![0i32; w * h];
        if self.lossless {
            for y in 0..h {
                for x in 0..w {
                    let v = c.samples.get(y * self.width + x).copied().unwrap_or(0);
                    out[y * w + x] = i32::from((u32::from(v) << c.point_transform) as u16);
                }
            }
            return Ok(out);
        }
        let (shift, max) =
            if self.differential { (0, None) } else { (1 << (self.precision - 1), Some((1 << self.precision) - 1)) };
        if c.coefs.is_empty() {
            out.fill(shift);
            return Ok(out);
        }
        let quant = c.quant.or(self.quant[c.tq]).ok_or(ImageError::Invalid("JPEG quantisation table missing"))?;
        let mut block = [0i64; 64];
        for by in 0..h.div_ceil(8) {
            for bx in 0..w.div_ceil(8) {
                let start = (by * c.blocks_w + bx) * 64;
                let Some(coefs) = c.coefs.get(start..start + 64) else { continue };
                for k in 0..64 {
                    block[k] = i64::from(coefs[k]) * i64::from(quant[k]);
                }
                let res = idct_wide(&block);
                for y in 0..8.min(h - by * 8) {
                    for x in 0..8.min(w - bx * 8) {
                        let v = res[y * 8 + x] + shift;
                        out[(by * 8 + y) * w + bx * 8 + x] = match max {
                            Some(max) => v.clamp(0, max),
                            None => v,
                        };
                    }
                }
            }
        }
        Ok(out)
    }
}

/// The inverse DCT of [`super::idct`] in 64-bit arithmetic, which has room
/// for 12-bit samples and for differences, without the level shift.
pub(super) fn idct_wide(block: &[i64; 64]) -> [i32; 64] {
    let mut ws = [0i64; 64];
    for x in 0..8 {
        let col = idct_1d_wide(std::array::from_fn(|y| block[y * 8 + x]));
        for y in 0..8 {
            ws[y * 8 + x] = (col[y] + (1 << 10)) >> 11;
        }
    }
    let mut out = [0i32; 64];
    for y in 0..8 {
        let row = idct_1d_wide(std::array::from_fn(|x| ws[y * 8 + x]));
        for x in 0..8 {
            out[y * 8 + x] = ((row[x] + (1 << 17)) >> 18).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        }
    }
    out
}

/// [`super::idct_1d`] in 64 bits.
fn idct_1d_wide(v: [i64; 8]) -> [i64; 8] {
    const fn fix(x: f64) -> i64 {
        (x * 8192.0 + 0.5) as i64
    }
    // Wrapping, so that absurd coefficients cannot overflow.
    let m = |a: i64, b: i64| a.wrapping_mul(b);
    let z1 = m(v[2].wrapping_add(v[6]), fix(0.541196100));
    let t2 = z1.wrapping_sub(m(v[6], fix(1.847759065)));
    let t3 = z1.wrapping_add(m(v[2], fix(0.765366865)));
    let t0 = v[0].wrapping_add(v[4]).wrapping_shl(13);
    let t1 = v[0].wrapping_sub(v[4]).wrapping_shl(13);
    let (e0, e3, e1, e2) = (t0.wrapping_add(t3), t0.wrapping_sub(t3), t1.wrapping_add(t2), t1.wrapping_sub(t2));
    let (z1, z2, z3, z4) =
        (v[7].wrapping_add(v[1]), v[5].wrapping_add(v[3]), v[7].wrapping_add(v[3]), v[5].wrapping_add(v[1]));
    let z5 = m(z3.wrapping_add(z4), fix(1.175875602));
    let z1 = m(z1, -fix(0.899976223));
    let z2 = m(z2, -fix(2.562915447));
    let z3 = m(z3, -fix(1.961570560)).wrapping_add(z5);
    let z4 = m(z4, -fix(0.390180644)).wrapping_add(z5);
    let o0 = m(v[7], fix(0.298631336)).wrapping_add(z1).wrapping_add(z3);
    let o1 = m(v[5], fix(2.053119869)).wrapping_add(z2).wrapping_add(z4);
    let o2 = m(v[3], fix(3.072711026)).wrapping_add(z2).wrapping_add(z3);
    let o3 = m(v[1], fix(1.501321110)).wrapping_add(z1).wrapping_add(z4);
    [
        e0.wrapping_add(o3),
        e1.wrapping_add(o2),
        e2.wrapping_add(o1),
        e3.wrapping_add(o0),
        e3.wrapping_sub(o0),
        e2.wrapping_sub(o1),
        e1.wrapping_sub(o2),
        e0.wrapping_sub(o3),
    ]
}
