//! A tiny Vorbis encoder, for tests only.
//!
//! It produces real, spec-conforming streams so the decoder can be tested
//! end to end without fixture files. It is deliberately simple:
//!
//! * block sizes 128 and 256, a fixed pattern of long and short blocks;
//! * three codebooks: a residue value book (scalar steps with lookup type 1,
//!   or 2-dimensional pairs with lookup type 2), a residue class book, and a
//!   floor 1 Y-value book;
//! * one floor 1 with a fixed shape (four points), so the residue is just
//!   the MDCT spectrum divided by that curve and quantised;
//! * residue type 0, 1 or 2 with two classes ("all zero" and "coded");
//! * for stereo, one square-polar coupling step (the inverse of section
//!   4.3.5).
//!
//! Besides the Ogg stream it returns a *reference* reconstruction computed
//! independently of the decoder's fast paths (direct inverse MDCT from the
//! definition, the window written out from section 4.3.1, overlap-add at
//! absolute sample positions), which the decoder's output must match closely.

use std::f64::consts::PI;

use super::Decoder;
use super::codebook::assign_codewords;
use super::floor::Floor;
use crate::ogg::StreamWriter;

/// Packs values LSB first, the inverse of [`super::bits::BitReader`].
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    /// Bits used in the last byte (0 means start a new byte).
    used: u32,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        BitWriter {
            bytes: Vec::new(),
            used: 0,
        }
    }

    /// Write the low `bits` bits of `value`, least significant first.
    pub(crate) fn write(&mut self, value: u32, bits: u32) {
        for i in 0..bits {
            if self.used == 0 {
                self.bytes.push(0);
            }
            if (value >> i) & 1 == 1 {
                let last = self.bytes.len() - 1;
                self.bytes[last] |= 1 << self.used;
            }
            self.used = (self.used + 1) % 8;
        }
    }

    /// Write a Huffman codeword, most significant bit first.
    pub(crate) fn write_code(&mut self, code: u32, len: u32) {
        for i in (0..len).rev() {
            self.write((code >> i) & 1, 1);
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write(b as u32, 8);
        }
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Encode a float in the codebook format (section 9.2.2), exactly for the
/// values the tests use (small integers times powers of two).
pub(crate) fn float32_pack(v: f64) -> u32 {
    if v == 0.0 {
        return 0;
    }
    let sign = if v < 0.0 { 0x8000_0000 } else { 0 };
    let a = v.abs();
    let exp2 = a.log2().floor() as i32 - 20;
    let mantissa = (a / 2f64.powi(exp2)).round() as u32;
    let exponent = (exp2 + 788) as u32;
    assert!(mantissa < (1 << 21) && exponent < 1024);
    sign | (exponent << 21) | mantissa
}

pub(crate) const SHORT: usize = 128;
pub(crate) const LONG: usize = 256;
/// Raw floor 1 Y values written in every packet. With the floor of
/// [`write_test_floor1`] they give final Y values 126, 122, 120, 125.
pub(crate) const FLOOR_Y: [u32; 4] = [126, 122, 7, 4];
/// Class book codeword lengths: entry = class(p) * 2 + class(p + 1).
const CLASS_LENGTHS: [u8; 4] = [1, 3, 3, 2];
const PARTITION: usize = 16;

/// Write the floor 1 configuration used by the test streams (everything
/// after the 16-bit floor type): one partition of class 0 (2 dimensions, no
/// subclasses, Y values from book 2), multiplier 2, X = [0, 128, 64, 32].
pub(crate) fn write_test_floor1(w: &mut BitWriter) {
    w.write(1, 5); // partitions
    w.write(0, 4); // partition 0 is class 0
    w.write(1, 3); // class 0: 2 dimensions
    w.write(0, 2); // no subclasses
    w.write(3, 8); // subclass book 0 is codebook 2 (stored + 1)
    w.write(1, 2); // multiplier 2
    w.write(7, 4); // rangebits 7
    w.write(64, 7);
    w.write(32, 7);
}

/// What to encode.
pub(crate) struct Config {
    pub(crate) channels: usize,
    pub(crate) residue_type: u16,
    /// 1: scalar value book (lookup type 1, values -128..=127 steps of
    /// 1/64); 2: pair book (lookup type 2, values -8..=7 steps of 1/8).
    pub(crate) vq_dims: usize,
    /// Block pattern: true for long blocks.
    pub(crate) blocks: Vec<bool>,
}

/// An encoded stream and what decoding it should give.
pub(crate) struct Encoded {
    pub(crate) ogg: Vec<u8>,
    pub(crate) headers: [Vec<u8>; 3],
    pub(crate) audio: Vec<Vec<u8>>,
    /// Expected decoder output, interleaved.
    pub(crate) reference: Vec<f32>,
    /// The input signal, interleaved.
    pub(crate) original: Vec<f32>,
    /// Number of residue values that had to be clamped to the book's range.
    pub(crate) clamped: usize,
    /// Number of (packet, channel) floors coded as unused.
    pub(crate) unused_floors: usize,
}

impl Config {
    fn quant(&self) -> (f64, i32, i32) {
        if self.vq_dims == 1 {
            (1.0 / 64.0, -128, 127)
        } else {
            (1.0 / 8.0, -8, 7)
        }
    }

    fn value_entry(&self, vals: &[i32]) -> usize {
        if self.vq_dims == 1 {
            (vals[0] + 128) as usize
        } else {
            (((vals[0] + 8) << 4) | (vals[1] + 8)) as usize
        }
    }
}

fn write_codebook(w: &mut BitWriter, dims: u32, lengths: &[u8], lookup: Option<(u32, f64, f64, u32, Vec<u32>)>) {
    w.write(0x56_4342, 24);
    w.write(dims, 16);
    w.write(lengths.len() as u32, 24);
    w.write(0, 1); // not ordered
    w.write(0, 1); // not sparse
    for &l in lengths {
        w.write(l as u32 - 1, 5);
    }
    match lookup {
        None => w.write(0, 4),
        Some((kind, min, delta, bits, mults)) => {
            w.write(kind, 4);
            w.write(float32_pack(min), 32);
            w.write(float32_pack(delta), 32);
            w.write(bits - 1, 4);
            w.write(0, 1); // sequence_p
            for m in mults {
                w.write(m, bits);
            }
        }
    }
}

fn ident_header(channels: usize) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write(1, 8);
    w.write_bytes(b"vorbis");
    w.write(0, 32); // version
    w.write(channels as u32, 8);
    w.write(8000, 32);
    w.write(0, 32);
    w.write(64000, 32);
    w.write(0, 32);
    w.write(7, 4); // 128
    w.write(8, 4); // 256
    w.write(1, 1);
    w.into_bytes()
}

fn comment_header() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write(3, 8);
    w.write_bytes(b"vorbis");
    let vendor = b"slop test encoder";
    w.write(vendor.len() as u32, 32);
    w.write_bytes(vendor);
    let comments: [&[u8]; 2] = [b"TITLE=Test tone", b"artist=Slop"];
    w.write(comments.len() as u32, 32);
    for c in comments {
        w.write(c.len() as u32, 32);
        w.write_bytes(c);
    }
    w.write(1, 1);
    w.into_bytes()
}

fn setup_header(cfg: &Config) -> Vec<u8> {
    let (q, lo, _) = cfg.quant();
    let mut w = BitWriter::new();
    w.write(5, 8);
    w.write_bytes(b"vorbis");

    w.write(2, 8); // three codebooks
    if cfg.vq_dims == 1 {
        let mults = (0..256).collect();
        write_codebook(&mut w, 1, &[8; 256], Some((1, lo as f64 * q, q, 8, mults)));
    } else {
        let mults = (0..256u32).flat_map(|e| [e >> 4, e & 15]).collect();
        write_codebook(&mut w, 2, &[8; 256], Some((2, lo as f64 * q, q, 4, mults)));
    }
    write_codebook(&mut w, 2, &CLASS_LENGTHS, None);
    write_codebook(&mut w, 1, &[7; 128], None);

    w.write(0, 6); // one time domain transform
    w.write(0, 16);

    w.write(0, 6); // one floor
    w.write(1, 16);
    write_test_floor1(&mut w);

    w.write(0, 6); // one residue
    w.write(cfg.residue_type as u32, 16);
    w.write(0, 24); // begin
    let end = if cfg.residue_type == 2 { LONG / 2 * cfg.channels } else { LONG / 2 };
    w.write(end as u32, 24);
    w.write(PARTITION as u32 - 1, 24);
    w.write(1, 6); // two classifications
    w.write(1, 8); // class book
    w.write(0, 3); // class 0: no passes
    w.write(0, 1);
    w.write(1, 3); // class 1: pass 0
    w.write(0, 1);
    w.write(0, 8); // class 1 pass 0 uses book 0

    w.write(0, 6); // one mapping
    w.write(0, 16);
    w.write(0, 1); // one submap
    if cfg.channels == 2 {
        w.write(1, 1);
        w.write(0, 8); // one coupling step
        w.write(0, 1); // magnitude: channel 0
        w.write(1, 1); // angle: channel 1
    } else {
        w.write(0, 1);
    }
    w.write(0, 2);
    w.write(0, 8); // submap time (unused)
    w.write(0, 8); // floor 0
    w.write(0, 8); // residue 0

    w.write(1, 6); // two modes
    for long in [0, 1] {
        w.write(long, 1);
        w.write(0, 16);
        w.write(0, 16);
        w.write(0, 8);
    }
    w.write(1, 1);
    w.into_bytes()
}

/// The window of section 4.3.1, written out literally.
fn reference_window(n: usize, long: bool, prev: bool, next: bool) -> Vec<f64> {
    let s = SHORT;
    let (ls, le, ln) = if long && !prev {
        (n / 4 - s / 4, n / 4 + s / 4, s / 2)
    } else {
        (0, n / 2, n / 2)
    };
    let (rs, re, rn) = if long && !next {
        (n * 3 / 4 - s / 4, n * 3 / 4 + s / 4, s / 2)
    } else {
        (n / 2, n, n / 2)
    };
    (0..n)
        .map(|i| {
            if i < ls {
                0.0
            } else if i < le {
                let x = (i - ls) as f64 + 0.5;
                (PI / 2.0 * (x / ln as f64 * PI / 2.0).sin().powi(2)).sin()
            } else if i < rs {
                1.0
            } else if i < re {
                let x = (i - rs) as f64 + 0.5;
                (PI / 2.0 * (x / rn as f64 * PI / 2.0 + PI / 2.0).sin().powi(2)).sin()
            } else {
                0.0
            }
        })
        .collect()
}

/// `cos(2 pi / n (i + 1/2 + n/4)(k + 1/2))`, the MDCT kernel, as a table.
fn kernel(n: usize) -> Vec<f64> {
    let mut t = Vec::with_capacity(n * n / 2);
    for i in 0..n {
        for k in 0..n / 2 {
            t.push((2.0 * PI / n as f64 * (i as f64 + 0.5 + n as f64 / 4.0) * (k as f64 + 0.5)).cos());
        }
    }
    t
}

/// The forward step of square-polar coupling: magnitude and angle values
/// that section 4.3.5's inverse turns back into (l, r).
fn couple(l: i32, r: i32) -> (i32, i32) {
    if l > 0 && l > r {
        (l, l - r)
    } else if r > 0 && l <= r {
        (r, l - r)
    } else if l <= 0 && r > l {
        (l, r - l)
    } else {
        (r, r - l)
    }
}

/// Encode `signal(channel, t)` with the given configuration.
pub(crate) fn encode(cfg: &Config, signal: impl Fn(usize, usize) -> f32) -> Encoded {
    let ch = cfg.channels;
    let (q, lo, hi) = cfg.quant();
    let ident = ident_header(ch);
    let comment = comment_header();
    let setup = setup_header(cfg);

    // The floor curve comes from the decoder's floor 1 code (tested on its
    // own against a hand-worked example).
    let dec = Decoder::new(&ident, &comment, &setup).expect("test headers must parse");
    let Floor::One(floor) = &dec.setup.floors[0] else {
        unreachable!("the test setup has a floor 1");
    };
    let y: Vec<i64> = FLOOR_Y.iter().map(|&v| v as i64).collect();
    let curve_for = |n: usize| -> Vec<f64> { floor.curve(&y, n / 2).iter().map(|&v| v as f64).collect() };
    let curves = [curve_for(SHORT), curve_for(LONG)];
    let kernels = [kernel(SHORT), kernel(LONG)];
    let floor_codes = assign_codewords(&[7; 128]).unwrap();
    let class_codes = assign_codewords(&CLASS_LENGTHS).unwrap();
    let value_codes = assign_codewords(&[8; 256]).unwrap();

    let sizes: Vec<usize> = cfg.blocks.iter().map(|&l| if l { LONG } else { SHORT }).collect();
    let mut centers = vec![0usize];
    for k in 1..sizes.len() {
        centers.push(centers[k - 1] + sizes[k - 1] / 4 + sizes[k] / 4);
    }
    let total = *centers.last().unwrap();
    let original: Vec<Vec<f64>> = (0..ch)
        .map(|c| (0..total).map(|t| signal(c, t) as f64).collect())
        .collect();
    let pad = LONG;
    let mut acc = vec![vec![0.0f64; total + 2 * pad]; ch];

    let mut ogg = StreamWriter::new(0x5107);
    ogg.add_packet(&ident, 0);
    ogg.flush_page();
    ogg.add_packet(&comment, 0);
    ogg.add_packet(&setup, 0);
    ogg.flush_page();

    let mut audio = Vec::new();
    let mut clamped = 0;
    let mut unused_floors = 0;
    for (k, &long) in cfg.blocks.iter().enumerate() {
        let n = sizes[k];
        let half = n / 2;
        let prev = if k == 0 { true } else { cfg.blocks[k - 1] };
        let next = cfg.blocks.get(k + 1).copied().unwrap_or(true);
        let win = reference_window(n, long, prev, next);
        let start = centers[k] as isize - half as isize;
        let curve = &curves[long as usize];
        let kern = &kernels[long as usize];

        // Forward MDCT, scaled by 4/n so the unscaled inverse reconstructs,
        // then division by the floor and quantisation.
        let mut ints = vec![vec![0i32; half]; ch];
        for c in 0..ch {
            let x: Vec<f64> = (0..n)
                .map(|i| {
                    let t = start + i as isize;
                    if t >= 0 && (t as usize) < total {
                        original[c][t as usize] * win[i]
                    } else {
                        0.0
                    }
                })
                .collect();
            for j in 0..half {
                let coef: f64 = (0..n).map(|i| x[i] * kern[i * half + j]).sum::<f64>() * 4.0 / n as f64;
                let v = (coef / curve[j] / q).round() as i32;
                if v < lo || v > hi {
                    clamped += 1;
                }
                ints[c][j] = v.clamp(lo, hi);
            }
        }
        let unused: Vec<bool> = ints.iter().map(|v| v.iter().all(|&x| x == 0)).collect();
        unused_floors += unused.iter().filter(|&&u| u).count();

        // What goes into the residue: coupled for stereo.
        let mut coded = ints.clone();
        let mut no_residue = unused.clone();
        if ch == 2 {
            for j in 0..half {
                let (m, a) = couple(ints[0][j], ints[1][j]);
                if m < lo || m > hi || a < lo || a > hi {
                    clamped += 1;
                }
                coded[0][j] = m.clamp(lo, hi);
                coded[1][j] = a.clamp(lo, hi);
            }
            if !unused[0] || !unused[1] {
                no_residue = vec![false, false];
            }
        }

        let mut w = BitWriter::new();
        w.write(0, 1); // audio packet
        w.write(long as u32, 1); // mode 0 short, mode 1 long
        if long {
            w.write(prev as u32, 1);
            w.write(next as u32, 1);
        }
        for &u in &unused {
            if u {
                w.write(0, 1);
            } else {
                w.write(1, 1);
                w.write(FLOOR_Y[0], 7);
                w.write(FLOOR_Y[1], 7);
                w.write_code(floor_codes[FLOOR_Y[2] as usize], 7);
                w.write_code(floor_codes[FLOOR_Y[3] as usize], 7);
            }
        }
        write_residue(&mut w, cfg, &coded, &no_residue, half, &class_codes, &value_codes);
        let packet = w.into_bytes();

        // Reference reconstruction.
        for c in 0..ch {
            let spec: Vec<f64> = (0..half)
                .map(|j| if unused[c] { 0.0 } else { ints[c][j] as f64 * q * curve[j] })
                .collect();
            for i in 0..n {
                let y: f64 = (0..half).map(|j| spec[j] * kern[i * half + j]).sum();
                let pos = (start + i as isize + pad as isize) as usize;
                acc[c][pos] += y * win[i];
            }
        }

        ogg.add_packet(&packet, centers[k] as i64);
        if k % 3 == 2 {
            ogg.flush_page();
        }
        audio.push(packet);
    }

    let interleave = |planes: &dyn Fn(usize, usize) -> f64| -> Vec<f32> {
        let mut out = Vec::with_capacity(total * ch);
        for t in 0..total {
            for c in 0..ch {
                out.push(planes(c, t) as f32);
            }
        }
        out
    };
    let reference = interleave(&|c, t| acc[c][t + pad]);
    let original_il = interleave(&|c, t| original[c][t]);
    Encoded {
        ogg: ogg.finish(),
        headers: [ident, comment, setup],
        audio,
        reference,
        original: original_il,
        clamped,
        unused_floors,
    }
}

/// Write the residue of one packet (section 8.6.2, in reverse): class words
/// for each pair of partitions, then the coded partitions' VQ entries.
fn write_residue(
    w: &mut BitWriter,
    cfg: &Config,
    coded: &[Vec<i32>],
    no_residue: &[bool],
    half: usize,
    class_codes: &[u32],
    value_codes: &[u32],
) {
    let ch = coded.len();
    let (vectors, dnd, end): (Vec<Vec<i32>>, Vec<bool>, usize) = if cfg.residue_type == 2 {
        if no_residue.iter().all(|&d| d) {
            return;
        }
        let mut inter = vec![0i32; half * ch];
        for (i, v) in inter.iter_mut().enumerate() {
            *v = coded[i % ch][i / ch];
        }
        (vec![inter], vec![false], (LONG / 2 * ch).min(half * ch))
    } else {
        (coded.to_vec(), no_residue.to_vec(), (LONG / 2).min(half))
    };
    let parts = end / PARTITION;
    let classes: Vec<Vec<usize>> = vectors
        .iter()
        .map(|v| {
            (0..parts)
                .map(|p| v[p * PARTITION..(p + 1) * PARTITION].iter().any(|&x| x != 0) as usize)
                .collect()
        })
        .collect();
    let dims = cfg.vq_dims;
    let mut p = 0;
    while p < parts {
        for (v, cls) in classes.iter().enumerate() {
            if dnd[v] {
                continue;
            }
            let second = if p + 1 < parts { cls[p + 1] } else { 0 };
            let entry = cls[p] * 2 + second;
            w.write_code(class_codes[entry], CLASS_LENGTHS[entry] as u32);
        }
        for part in p..(p + 2).min(parts) {
            for (v, vec) in vectors.iter().enumerate() {
                if dnd[v] || classes[v][part] == 0 {
                    continue;
                }
                let off = part * PARTITION;
                let groups: Vec<Vec<i32>> = if cfg.residue_type == 0 {
                    let step = PARTITION / dims;
                    (0..step)
                        .map(|i| (0..dims).map(|j| vec[off + i + j * step]).collect())
                        .collect()
                } else {
                    (0..PARTITION / dims)
                        .map(|i| vec[off + i * dims..off + (i + 1) * dims].to_vec())
                        .collect()
                };
                for g in groups {
                    let e = cfg.value_entry(&g);
                    w.write_code(value_codes[e], 8);
                }
            }
        }
        p += 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without quantisation, MDCT analysis, inverse MDCT, windowing and
    /// overlap-add reconstruct the input exactly (time-domain aliasing
    /// cancellation), across every block size transition. This checks the
    /// encoder's maths that the end-to-end tests rely on.
    #[test]
    fn mdct_round_trip_reconstructs() {
        let blocks = [true, true, false, false, true, false, true, true];
        let sizes: Vec<usize> = blocks.iter().map(|&l| if l { LONG } else { SHORT }).collect();
        let mut centers = vec![0usize];
        for k in 1..sizes.len() {
            centers.push(centers[k - 1] + sizes[k - 1] / 4 + sizes[k] / 4);
        }
        let total = *centers.last().unwrap();
        let x: Vec<f64> = (0..total).map(|t| ((t * 7919) % 101) as f64 / 50.0 - 1.0).collect();
        let pad = LONG;
        let mut acc = vec![0.0f64; total + 2 * pad];
        for (k, &long) in blocks.iter().enumerate() {
            let n = sizes[k];
            let half = n / 2;
            let prev = if k == 0 { true } else { blocks[k - 1] };
            let next = blocks.get(k + 1).copied().unwrap_or(true);
            let win = reference_window(n, long, prev, next);
            let kern = kernel(n);
            let start = centers[k] as isize - half as isize;
            let xs: Vec<f64> = (0..n)
                .map(|i| {
                    let t = start + i as isize;
                    if t >= 0 && (t as usize) < total {
                        x[t as usize] * win[i]
                    } else {
                        0.0
                    }
                })
                .collect();
            let spec: Vec<f64> = (0..half)
                .map(|j| (0..n).map(|i| xs[i] * kern[i * half + j]).sum::<f64>() * 4.0 / n as f64)
                .collect();
            for i in 0..n {
                let y: f64 = (0..half).map(|j| spec[j] * kern[i * half + j]).sum();
                acc[(start + i as isize + pad as isize) as usize] += y * win[i];
            }
        }
        for t in 0..total {
            assert!(
                (acc[t + pad] - x[t]).abs() < 1e-9,
                "t={t}: {} vs {}",
                acc[t + pad],
                x[t]
            );
        }
    }
}
