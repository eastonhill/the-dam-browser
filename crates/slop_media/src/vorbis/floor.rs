//! Floors: the coarse spectral envelope of each channel (Vorbis I
//! specification, sections 6 and 7).
//!
//! The decoded residue is multiplied by the floor curve to give the MDCT
//! spectrum. Floor 0 describes the curve with LSP (line spectral pair)
//! coefficients on a Bark-scale frequency axis; floor 1, which every modern
//! encoder uses, describes it as a piecewise-linear curve in a logarithmic
//! (dB) amplitude domain.
//!
//! A floor can also be "unused" for a packet, meaning the channel is silent
//! in that block.

use std::f64::consts::PI;
use std::sync::OnceLock;

use super::VorbisError;
use super::bits::BitReader;
use super::codebook::{Codebook, ilog};

/// A floor configuration from the setup header.
pub(crate) enum Floor {
    Zero(Floor0),
    One(Floor1),
}

impl Floor {
    /// Decode this floor's data for one channel from an audio packet and
    /// return its curve for `n` = blocksize/2 spectral lines, or `None` when
    /// the floor is unused (the channel is silent in this block).
    ///
    /// End-of-packet while reading floor data is defined to mean "unused"
    /// (sections 6.2.2 and 7.2.3), as is any undecodable codeword.
    pub(crate) fn decode_curve(
        &self,
        r: &mut BitReader,
        books: &[Codebook],
        n: usize,
    ) -> Result<Option<Vec<f32>>, VorbisError> {
        match self {
            Floor::Zero(f) => match f.decode(r, books) {
                Ok(Some((amp, coeffs))) => Ok(Some(f.curve(amp, &coeffs, n))),
                Ok(None) => Ok(None),
                Err(VorbisError::EndOfPacket) | Err(VorbisError::InvalidCodeword) => Ok(None),
                Err(e) => Err(e),
            },
            Floor::One(f) => match f.decode(r, books) {
                Ok(Some(y)) => Ok(Some(f.curve(&y, n))),
                Ok(None) => Ok(None),
                Err(VorbisError::EndOfPacket) | Err(VorbisError::InvalidCodeword) => Ok(None),
                Err(e) => Err(e),
            },
        }
    }
}

/// Floor type 0 configuration (section 6.2.1).
pub(crate) struct Floor0 {
    order: usize,
    rate: u32,
    bark_map_size: u32,
    amplitude_bits: u32,
    amplitude_offset: u32,
    books: Vec<usize>,
}

impl Floor0 {
    /// Read the floor 0 header (section 6.2.1).
    pub(crate) fn read(r: &mut BitReader, book_count: usize) -> Result<Floor0, VorbisError> {
        let order = r.read(8)? as usize;
        let rate = r.read(16)?;
        let bark_map_size = r.read(16)?;
        let amplitude_bits = r.read(6)?;
        let amplitude_offset = r.read(8)?;
        let number_of_books = r.read(4)? as usize + 1;
        let mut books = Vec::with_capacity(number_of_books);
        for _ in 0..number_of_books {
            let b = r.read(8)? as usize;
            if b >= book_count {
                return Err(VorbisError::BadHeader("floor 0 book out of range"));
            }
            books.push(b);
        }
        if order == 0 || rate == 0 || bark_map_size == 0 {
            return Err(VorbisError::BadHeader("floor 0 with zero order, rate or map size"));
        }
        Ok(Floor0 {
            order,
            rate,
            bark_map_size,
            amplitude_bits,
            amplitude_offset,
            books,
        })
    }

    /// Read the packet data (section 6.2.2): an amplitude and, if it is not
    /// zero, `order` LSP coefficients read as VQ vectors, each vector offset
    /// by the last scalar of the previous one.
    pub(crate) fn decode(
        &self,
        r: &mut BitReader,
        books: &[Codebook],
    ) -> Result<Option<(u32, Vec<f32>)>, VorbisError> {
        let amplitude = r.read(self.amplitude_bits)?;
        if amplitude == 0 {
            return Ok(None);
        }
        let booknumber = r.read(ilog(self.books.len() as i64))? as usize;
        let book = self
            .books
            .get(booknumber)
            .map(|&b| &books[b])
            .ok_or(VorbisError::BadPacket("floor 0 book number out of range"))?;
        if book.dimensions == 0 {
            return Err(VorbisError::BadPacket("floor 0 book has no dimensions"));
        }
        let mut coefficients = Vec::with_capacity(self.order + book.dimensions);
        let mut last = 0.0f32;
        while coefficients.len() < self.order {
            let v = book.decode_vector(r)?;
            for &x in v {
                coefficients.push(x + last);
            }
            last = *coefficients.last().unwrap_or(&0.0);
        }
        coefficients.truncate(self.order);
        Ok(Some((amplitude, coefficients)))
    }

    /// The Bark-scale map from spectral line to curve position (section
    /// 6.2.3): `map[i] = min(bark_map_size - 1, floor(bark(rate * i / 2n) *
    /// bark_map_size / bark(rate / 2)))`.
    fn bark_map(&self, n: usize) -> Vec<i32> {
        fn bark(x: f64) -> f64 {
            13.1 * (0.00074 * x).atan() + 2.24 * (0.000_000_018_5 * x * x).atan() + 0.0001 * x
        }
        let rate = self.rate as f64;
        let size = self.bark_map_size as f64;
        let scale = size / bark(0.5 * rate);
        (0..n)
            .map(|i| {
                let v = (bark(rate * i as f64 / (2.0 * n as f64)) * scale).floor();
                (v as i32).min(self.bark_map_size as i32 - 1)
            })
            .collect()
    }

    /// Compute the floor 0 curve (section 6.2.3) from the LSP coefficients:
    /// the LSP polynomial is evaluated at each map position and turned into a
    /// linear amplitude.
    pub(crate) fn curve(&self, amplitude: u32, coefficients: &[f32], n: usize) -> Vec<f32> {
        let map = self.bark_map(n);
        let cos_coef: Vec<f64> = coefficients.iter().map(|&c| (c as f64).cos()).collect();
        let order = self.order.min(cos_coef.len());
        let max_amp = ((1u64 << self.amplitude_bits) - 1).max(1) as f64;
        let offset = self.amplitude_offset as f64;
        let mut out = vec![0.0f32; n];
        let mut i = 0;
        while i < n {
            let omega = PI * map[i] as f64 / self.bark_map_size as f64;
            let cw = omega.cos();
            let (mut p, mut q);
            if order % 2 == 1 {
                p = 1.0 - cw * cw;
                for j in 0..(order - 1) / 2 {
                    p *= 4.0 * (cos_coef[2 * j + 1] - cw).powi(2);
                }
                q = 0.25;
                for j in 0..order.div_ceil(2) {
                    q *= 4.0 * (cos_coef[2 * j] - cw).powi(2);
                }
            } else {
                p = (1.0 - cw) / 2.0;
                q = (1.0 + cw) / 2.0;
                for j in 0..order / 2 {
                    p *= 4.0 * (cos_coef[2 * j + 1] - cw).powi(2);
                    q *= 4.0 * (cos_coef[2 * j] - cw).powi(2);
                }
            }
            let root = (p + q).sqrt().max(1e-30);
            let value =
                (0.115_129_25 * (amplitude as f64 * offset / (max_amp * root) - offset)).exp();
            let value = if value.is_finite() { value as f32 } else { 0.0 };
            let cond = map[i];
            while i < n && map[i] == cond {
                out[i] = value;
                i += 1;
            }
        }
        out
    }
}

/// Floor type 1 configuration (section 7.2.2).
pub(crate) struct Floor1 {
    /// Class of each partition.
    partition_class: Vec<usize>,
    class_dimensions: Vec<usize>,
    class_subclasses: Vec<u32>,
    class_masterbook: Vec<usize>,
    /// Book per class and subclass, or -1 for "no book: value 0".
    subclass_books: Vec<Vec<i32>>,
    multiplier: i64,
    /// X coordinates of the curve points, in stream order.
    xs: Vec<i64>,
    /// Indices of `xs` in ascending X order.
    sorted: Vec<usize>,
    /// For each point from 2 on, its low and high neighbours (section 9.2.4
    /// and 9.2.5): the closest earlier points to the left and right.
    low: Vec<usize>,
    high: Vec<usize>,
}

impl Floor1 {
    /// Read the floor 1 header (section 7.2.2).
    pub(crate) fn read(r: &mut BitReader, book_count: usize) -> Result<Floor1, VorbisError> {
        let partitions = r.read(5)? as usize;
        let mut partition_class = Vec::with_capacity(partitions);
        for _ in 0..partitions {
            partition_class.push(r.read(4)? as usize);
        }
        let classes = partition_class.iter().map(|&c| c + 1).max().unwrap_or(0);
        let mut class_dimensions = Vec::with_capacity(classes);
        let mut class_subclasses = Vec::with_capacity(classes);
        let mut class_masterbook = Vec::with_capacity(classes);
        let mut subclass_books = Vec::with_capacity(classes);
        for _ in 0..classes {
            class_dimensions.push(r.read(3)? as usize + 1);
            let sub = r.read(2)?;
            class_subclasses.push(sub);
            let master = if sub > 0 {
                let b = r.read(8)? as usize;
                if b >= book_count {
                    return Err(VorbisError::BadHeader("floor 1 master book out of range"));
                }
                b
            } else {
                0
            };
            class_masterbook.push(master);
            let mut books = Vec::with_capacity(1 << sub);
            for _ in 0..(1u32 << sub) {
                let b = r.read(8)? as i32 - 1;
                if b >= book_count as i32 {
                    return Err(VorbisError::BadHeader("floor 1 subclass book out of range"));
                }
                books.push(b);
            }
            subclass_books.push(books);
        }
        let multiplier = r.read(2)? as i64 + 1;
        let rangebits = r.read(4)?;
        let mut xs: Vec<i64> = vec![0, 1 << rangebits];
        for &c in &partition_class {
            for _ in 0..class_dimensions[c] {
                xs.push(r.read(rangebits)? as i64);
                if xs.len() > 65 {
                    return Err(VorbisError::BadHeader("floor 1 has more than 65 points"));
                }
            }
        }
        let mut sorted: Vec<usize> = (0..xs.len()).collect();
        sorted.sort_by_key(|&i| xs[i]);
        if sorted.windows(2).any(|w| xs[w[0]] == xs[w[1]]) {
            return Err(VorbisError::BadHeader("floor 1 X values are not unique"));
        }
        let mut low = vec![0; xs.len()];
        let mut high = vec![1; xs.len()];
        for i in 2..xs.len() {
            let (mut lo_x, mut hi_x) = (-1i64, i64::MAX);
            for j in 0..i {
                if xs[j] < xs[i] && xs[j] > lo_x {
                    lo_x = xs[j];
                    low[i] = j;
                }
                if xs[j] > xs[i] && xs[j] < hi_x {
                    hi_x = xs[j];
                    high[i] = j;
                }
            }
        }
        Ok(Floor1 {
            partition_class,
            class_dimensions,
            class_subclasses,
            class_masterbook,
            subclass_books,
            multiplier,
            xs,
            sorted,
            low,
            high,
        })
    }

    /// The Y range implied by the multiplier (section 7.2.3).
    fn range(&self) -> i64 {
        [256, 128, 86, 64][(self.multiplier - 1) as usize]
    }

    /// Read the packet data (section 7.2.3): the raw Y values of every
    /// point, or `None` if the floor is unused in this packet.
    pub(crate) fn decode(
        &self,
        r: &mut BitReader,
        books: &[Codebook],
    ) -> Result<Option<Vec<i64>>, VorbisError> {
        if !r.read_flag()? {
            return Ok(None);
        }
        let bits = ilog(self.range() - 1);
        let mut y = Vec::with_capacity(self.xs.len());
        y.push(r.read(bits)? as i64);
        y.push(r.read(bits)? as i64);
        for &class in &self.partition_class {
            let cdim = self.class_dimensions[class];
            let cbits = self.class_subclasses[class];
            let csub = (1u32 << cbits) - 1;
            let mut cval = if cbits > 0 {
                books[self.class_masterbook[class]].decode_scalar(r)?
            } else {
                0
            };
            for _ in 0..cdim {
                let book = self.subclass_books[class][(cval & csub) as usize];
                cval >>= cbits;
                y.push(if book >= 0 {
                    books[book as usize].decode_scalar(r)? as i64
                } else {
                    0
                });
            }
        }
        Ok(Some(y))
    }

    /// Step 1 of curve computation (section 7.2.4, "amplitude value
    /// synthesis"): turn the coded Y values, which are offsets from a
    /// prediction made by the neighbouring points, into final Y values, and
    /// flag which points take part in the curve.
    pub(crate) fn synthesize(&self, y: &[i64]) -> (Vec<i64>, Vec<bool>) {
        let count = self.xs.len().min(y.len());
        let range = self.range();
        let mut final_y = vec![0i64; count];
        let mut step2 = vec![false; count];
        if count < 2 {
            return (final_y, step2);
        }
        final_y[0] = y[0];
        final_y[1] = y[1];
        step2[0] = true;
        step2[1] = true;
        for i in 2..count {
            let lo = self.low[i];
            let hi = self.high[i];
            let predicted =
                render_point(self.xs[lo], final_y[lo], self.xs[hi], final_y[hi], self.xs[i]);
            let val = y[i];
            let highroom = range - predicted;
            let lowroom = predicted;
            let room = if highroom < lowroom { highroom * 2 } else { lowroom * 2 };
            if val != 0 {
                step2[lo] = true;
                step2[hi] = true;
                step2[i] = true;
                final_y[i] = if val >= room {
                    if highroom > lowroom {
                        val - lowroom + predicted
                    } else {
                        predicted - val + highroom - 1
                    }
                } else if val & 1 == 1 {
                    predicted - (val + 1) / 2
                } else {
                    predicted + val / 2
                };
            } else {
                step2[i] = false;
                final_y[i] = predicted;
            }
        }
        (final_y, step2)
    }

    /// Step 2 of curve computation (section 7.2.4, "curve synthesis"): draw
    /// lines between the flagged points, in X order, into `n` integer
    /// values (indices into the dB table, before lookup).
    pub(crate) fn render(&self, final_y: &[i64], step2: &[bool], n: usize) -> Vec<i64> {
        let mut out = vec![0i64; n];
        if final_y.len() < 2 {
            return out;
        }
        let mut lx = 0i64;
        let mut ly = final_y[self.sorted[0]] * self.multiplier;
        let mut hx = 0i64;
        let mut hy = 0i64;
        for &idx in &self.sorted[1..] {
            if idx < final_y.len() && step2[idx] {
                hy = final_y[idx] * self.multiplier;
                hx = self.xs[idx];
                render_line(lx, ly, hx, hy, &mut out);
                lx = hx;
                ly = hy;
            }
        }
        if hx < n as i64 {
            render_line(hx, hy, n as i64, hy, &mut out);
        }
        out
    }

    /// The linear floor curve for `n` spectral lines from the raw Y values:
    /// steps 1 and 2, then the inverse dB table.
    pub(crate) fn curve(&self, y: &[i64], n: usize) -> Vec<f32> {
        let (final_y, step2) = self.synthesize(y);
        let table = inverse_db_table();
        self.render(&final_y, &step2, n)
            .into_iter()
            .map(|v| table[v.clamp(0, 255) as usize])
            .collect()
    }
}

/// `render_point` (section 9.2.6): the Y value at `x` on the line from
/// (x0, y0) to (x1, y1), using integer arithmetic that rounds toward y0.
pub(crate) fn render_point(x0: i64, y0: i64, x1: i64, y1: i64, x: i64) -> i64 {
    let dy = y1 - y0;
    let adx = x1 - x0;
    if adx <= 0 {
        return y0;
    }
    let ady = dy.abs();
    let err = ady * (x - x0);
    let off = err / adx;
    if dy < 0 { y0 - off } else { y0 + off }
}

/// `render_line` (section 9.2.7): an integer Bresenham-style line from
/// (x0, y0) up to but not including x1. Points at or beyond the end of `v`
/// are not drawn, which implements the truncation of step 2.
pub(crate) fn render_line(x0: i64, y0: i64, x1: i64, y1: i64, v: &mut [i64]) {
    let dy = y1 - y0;
    let adx = x1 - x0;
    if adx <= 0 || x0 < 0 {
        return;
    }
    let base = dy / adx;
    let sy = if dy < 0 { base - 1 } else { base + 1 };
    let ady = dy.abs() - base.abs() * adx;
    let len = v.len() as i64;
    let mut y = y0;
    let mut err = 0;
    if x0 < len {
        v[x0 as usize] = y;
    }
    for x in x0 + 1..x1.min(len) {
        err += ady;
        if err >= adx {
            err -= adx;
            y += sy;
        } else {
            y += base;
        }
        v[x as usize] = y;
    }
}

/// The floor 1 inverse dB table (section 10.1): 256 amplitudes spaced
/// evenly in the log domain, from 1.0649863e-07 for index 0 up to 1.0 for
/// index 255. The values are computed rather than transcribed; they agree
/// with the printed table to within float rounding.
pub(crate) fn inverse_db_table() -> &'static [f32; 256] {
    static TABLE: OnceLock<[f32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let ln_min = (1.064_986_3e-7f64).ln();
        let mut t = [0.0f32; 256];
        for (i, v) in t.iter_mut().enumerate() {
            *v = (ln_min * (255 - i) as f64 / 255.0).exp() as f32;
        }
        t
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vorbis::test_encoder::{BitWriter, write_test_floor1};

    fn test_floor() -> Floor1 {
        // The floor the test encoder uses: multiplier 2, rangebits 7, one
        // partition of class 0 (2 dimensions, no subclasses, book 2), so
        // X = [0, 128, 64, 32].
        let mut w = BitWriter::new();
        write_test_floor1(&mut w);
        let bytes = w.into_bytes();
        Floor1::read(&mut BitReader::new(&bytes), 3).unwrap()
    }

    #[test]
    fn inverse_db_table_ends() {
        let t = inverse_db_table();
        // Spot values of the printed table, to float precision.
        let close = |a: f32, b: f32| ((a - b) / b).abs() < 5e-6;
        assert!(close(t[0], 1.064_986_3e-7));
        assert!(close(t[1], 1.134_195_1e-7));
        assert!(close(t[252], 0.827_882_6));
        assert!(close(t[253], 0.881_683_07));
        assert!(close(t[254], 0.938_979_8));
        assert_eq!(t[255], 1.0);
    }

    #[test]
    fn neighbours() {
        let f = test_floor();
        assert_eq!(f.xs, vec![0, 128, 64, 32]);
        assert_eq!((f.low[2], f.high[2]), (0, 1));
        assert_eq!((f.low[3], f.high[3]), (0, 2));
        assert_eq!(f.sorted, vec![0, 3, 2, 1]);
    }

    #[test]
    fn render_point_examples() {
        assert_eq!(render_point(0, 126, 128, 122, 64), 124);
        assert_eq!(render_point(0, 126, 64, 120, 32), 123);
        assert_eq!(render_point(0, 0, 10, 5, 3), 1);
        assert_eq!(render_point(0, 10, 4, 0, 1), 8);
    }

    #[test]
    fn floor1_hand_example() {
        // Raw Y values [126, 122, 7, 4]:
        // point 2 (X=64) predicts 124 from (0,126)-(128,122); room is
        // 2*min(128-124, 124) = 8, and the odd value 7 means 124 - 4 = 120.
        // point 3 (X=32) predicts 123 from (0,126)-(64,120); room 10, the
        // even value 4 means 123 + 2 = 125.
        let f = test_floor();
        let (final_y, step2) = f.synthesize(&[126, 122, 7, 4]);
        assert_eq!(final_y, vec![126, 122, 120, 125]);
        assert_eq!(step2, vec![true; 4]);

        // With multiplier 2 the lines run through (0,252), (32,250),
        // (64,240), (128,244). Each segment has |dy| < dx, so the value
        // steps by one every dx/|dy| lines.
        let v = f.render(&final_y, &step2, 128);
        let expect = |x: usize| -> i64 {
            match x {
                0..=31 => 252 - (2 * x as i64) / 32,
                32..=63 => 250 - (10 * (x as i64 - 32)) / 32,
                _ => 240 + (4 * (x as i64 - 64)) / 64,
            }
        };
        for (x, &got) in v.iter().enumerate() {
            assert_eq!(got, expect(x), "x = {x}");
        }
        assert_eq!(&v[..2], &[252, 252]);
        assert_eq!(v[16], 251);
        assert_eq!(v[36], 249);
        assert_eq!(v[63], 241);
        assert_eq!(v[64], 240);
        assert_eq!(v[127], 243);

        // A short block (64 lines) sees the same curve, cut off.
        let short = f.render(&final_y, &step2, 64);
        assert_eq!(&short[..], &v[..64]);

        let curve = f.curve(&[126, 122, 7, 4], 128);
        let t = inverse_db_table();
        assert_eq!(curve[0], t[252]);
        assert_eq!(curve[127], t[243]);
    }

    #[test]
    fn floor1_zero_values_follow_prediction() {
        // All intermediate values zero: those points are skipped and the
        // curve is the straight line between X=0 and X=128.
        let f = test_floor();
        let (final_y, step2) = f.synthesize(&[100, 60, 0, 0]);
        assert_eq!(step2, vec![true, true, false, false]);
        let v = f.render(&final_y, &step2, 128);
        for (x, &got) in v.iter().enumerate() {
            assert_eq!(got, render_point(0, 200, 128, 120, x as i64));
        }
    }

    #[test]
    fn floor1_line_extends_past_last_point() {
        // When the last point's X is below n, the curve continues flat.
        let mut v = vec![0i64; 8];
        render_line(0, 10, 4, 14, &mut v);
        render_line(4, 14, 8, 14, &mut v);
        assert_eq!(v, vec![10, 11, 12, 13, 14, 14, 14, 14]);
        // Steep lines use the base step plus the error term.
        let mut v = vec![0i64; 4];
        render_line(0, 0, 4, -10, &mut v);
        assert_eq!(v, vec![0, -2, -5, -7]);
    }

    #[test]
    fn floor0_decode_and_curve() {
        // Floor 0: order 2, rate 8000, bark map 64, amplitude 6 bits,
        // offset 100, one book (a 2-dimensional VQ book with one entry).
        let mut w = BitWriter::new();
        w.write(2, 8);
        w.write(8000, 16);
        w.write(64, 16);
        w.write(6, 6);
        w.write(100, 8);
        w.write(0, 4);
        w.write(0, 8);
        let bytes = w.into_bytes();
        let f = Floor0::read(&mut BitReader::new(&bytes), 1).unwrap();
        let book = Codebook::from_lengths(&[1], 2, Some(vec![0.5, 1.0])).unwrap();

        // Amplitude 63, book number (0 bits: ilog(1) = 1 bit), one vector.
        let mut w = BitWriter::new();
        w.write(63, 6);
        w.write(0, 1);
        w.write(0, 1);
        let bytes = w.into_bytes();
        let (amp, coeffs) = f
            .decode(&mut BitReader::new(&bytes), std::slice::from_ref(&book))
            .unwrap()
            .unwrap();
        assert_eq!(amp, 63);
        assert_eq!(coeffs, vec![0.5, 1.0]);

        // Order 2 (even): p = (1-cos w)/2 * 4(cos c1 - cos w)^2,
        // q = (1+cos w)/2 * 4(cos c0 - cos w)^2, and with the maximum
        // amplitude the value is exp(0.11512925 * offset * (1/sqrt(p+q) - 1)).
        let curve = f.curve(amp, &coeffs, 32);
        let map = f.bark_map(32);
        assert_eq!(map[0], 0);
        for (i, &got) in curve.iter().enumerate() {
            let w = PI * map[i] as f64 / 64.0;
            let c = w.cos();
            let p = (1.0 - c) / 2.0 * 4.0 * (1.0f64.cos() - c).powi(2);
            let q = (1.0 + c) / 2.0 * 4.0 * (0.5f64.cos() - c).powi(2);
            let want = (0.115_129_25 * 100.0 * (1.0 / (p + q).sqrt() - 1.0)).exp();
            assert!(
                (got as f64 - want).abs() <= 1e-5 * want.max(1.0),
                "line {i}: {got} vs {want}"
            );
        }

        // Amplitude zero: unused.
        let bytes = [0u8];
        assert!(
            f.decode(&mut BitReader::new(&bytes), std::slice::from_ref(&book))
                .unwrap()
                .is_none()
        );
    }
}
