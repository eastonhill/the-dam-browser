//! Lossless JPEG (SOF3), written here: every predictor, precisions from 4 to
//! 16 bits, point transforms, restart intervals, interleaved and separate
//! scans.

use slop_image::decode;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u32, len: u32) {
        for i in (0..len).rev() {
            self.acc = self.acc << 1 | (value >> i & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                if self.acc == 0xff {
                    self.out.push(0);
                }
                (self.acc, self.n) = (0, 0);
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while self.n != 0 {
            self.put(1, 1);
        }
        self.out
    }
}

/// One component's samples, already reduced by the point transform.
type Plane = Vec<u32>;

struct Scan<'a> {
    planes: Vec<&'a Plane>,
    predictor: u32,
    pt: u32,
}

/// Write the samples of `scan` (interleaved if several) with the Huffman
/// table that gives every category a 5-bit code.
fn encode(scan: &Scan, w: usize, h: usize, precision: u32, restart: usize, out: &mut Vec<u8>) {
    let mut bits = Bits { out: Vec::new(), acc: 0, n: 0 };
    let middle = 1i64 << (precision - scan.pt - 1);
    let (mut first, mut first_row, mut rst) = (true, 0, 0);
    for i in 0..w * h {
        if restart > 0 && i > 0 && i % restart == 0 {
            out.extend(std::mem::replace(&mut bits, Bits { out: Vec::new(), acc: 0, n: 0 }).finish());
            out.extend_from_slice(&[0xff, 0xd0 + rst % 8]);
            rst += 1;
            first = true;
            first_row = i / w;
        }
        let (x, y) = (i % w, i / w);
        for s in &scan.planes {
            let at = |j: usize| i64::from(s[j]);
            let p = if first {
                middle
            } else if y == first_row {
                at(i - 1)
            } else if x == 0 {
                at(i - w)
            } else {
                let (ra, rb, rc) = (at(i - 1), at(i - w), at(i - w - 1));
                match scan.predictor {
                    1 => ra,
                    2 => rb,
                    3 => rc,
                    4 => ra + rb - rc,
                    5 => ra + ((rb - rc) >> 1),
                    6 => rb + ((ra - rc) >> 1),
                    _ => (ra + rb) >> 1,
                }
            };
            let diff = (i64::from(s[i]) - p).rem_euclid(65536);
            if diff == 32768 {
                bits.put(16, 5);
                continue;
            }
            let d = if diff > 32768 { diff - 65536 } else { diff } as i32;
            let t = 32 - d.unsigned_abs().leading_zeros();
            bits.put(t, 5);
            let raw = if d < 0 { d - 1 + (1 << t) } else { d };
            bits.put(raw as u32, t);
        }
        first = false;
    }
    out.extend(bits.finish());
}

/// A file of components named `ids` whose samples are `planes`, coded in
/// the given scans (lists of component indices).
fn file(
    (w, h, precision): (usize, usize, u32),
    ids: &[u8],
    planes: &[Plane],
    scans: &[&[usize]],
    (predictor, pt, restart): (u32, u32, usize),
) -> Vec<u8> {
    let mut f = vec![0xff, 0xd8];
    let n = ids.len();
    f.extend_from_slice(&[0xff, 0xc3, 0, (8 + 3 * n) as u8, precision as u8]);
    f.extend_from_slice(&(h as u16).to_be_bytes());
    f.extend_from_slice(&(w as u16).to_be_bytes());
    f.push(n as u8);
    for &id in ids {
        f.extend_from_slice(&[id, 0x11, 0]);
    }
    f.extend_from_slice(&[0xff, 0xc4, 0, 2 + 17 + 17, 0x00, 0, 0, 0, 0, 17]);
    f.extend_from_slice(&[0; 11]);
    f.extend(0..17u8);
    if restart > 0 {
        f.extend_from_slice(&[0xff, 0xdd, 0, 4]);
        f.extend_from_slice(&(restart as u16).to_be_bytes());
    }
    for which in scans {
        f.extend_from_slice(&[0xff, 0xda, 0, (6 + 2 * which.len()) as u8, which.len() as u8]);
        for &c in *which {
            f.extend_from_slice(&[ids[c], 0]);
        }
        f.extend_from_slice(&[predictor as u8, 0, pt as u8]);
        let reduced: Vec<Plane> = which.iter().map(|&c| planes[c].iter().map(|&v| v >> pt).collect()).collect();
        let scan = Scan { planes: reduced.iter().collect(), predictor, pt };
        encode(&scan, w, h, precision, restart, &mut f);
    }
    f.extend_from_slice(&[0xff, 0xd9]);
    f
}

/// A smooth-ish random plane: a gradient plus noise.
fn plane(rng: &mut Rng, w: usize, h: usize, precision: u32) -> Plane {
    let max = (1u32 << precision) - 1;
    (0..w * h)
        .map(|i| {
            let base = ((i % w + i / w) as u32 * max) / (w + h) as u32;
            let noise = rng.next() % (max / 8 + 1);
            (base + noise).min(max)
        })
        .collect()
}

fn expected(v: u32, pt: u32, precision: u32) -> u8 {
    let v = (v >> pt) << pt;
    if precision >= 8 { (v >> (precision - 8)) as u8 } else { (v * 255 / ((1 << precision) - 1)) as u8 }
}

#[test]
fn grey_every_predictor_and_precision() {
    let mut rng = Rng(5);
    let (w, h) = (13, 7);
    for precision in [4, 8, 12, 16] {
        let p = plane(&mut rng, w, h, precision);
        for predictor in 1..=7 {
            for (pt, restart) in [(0, 0), (1, w), (2, 2 * w)] {
                let f = file((w, h, precision), &[1], std::slice::from_ref(&p), &[&[0]], (predictor, pt, restart));
                let image = decode(&f).unwrap_or_else(|e| panic!("P{precision} predictor {predictor}: {e}"));
                assert_eq!((image.width, image.height), (w as u32, h as u32));
                for (i, &v) in p.iter().enumerate() {
                    let e = expected(v, pt, precision);
                    assert_eq!(
                        image.rgba[i * 4..i * 4 + 4],
                        [e, e, e, 255],
                        "P{precision} predictor {predictor} pt {pt} restart {restart} sample {i}"
                    );
                }
            }
        }
    }
}

#[test]
fn rgb_interleaved_and_separate() {
    let mut rng = Rng(9);
    let (w, h) = (9, 6);
    let planes: Vec<Plane> = (0..3).map(|_| plane(&mut rng, w, h, 8)).collect();
    let separate: [&[usize]; 3] = [&[0], &[1], &[2]];
    for scans in [&[&[0usize, 1, 2][..]][..], &separate[..]] {
        for restart in [0, w] {
            let f = file((w, h, 8), b"RGB", &planes, scans, (4, 0, restart));
            let image = decode(&f).unwrap();
            for i in 0..w * h {
                let want = [planes[0][i] as u8, planes[1][i] as u8, planes[2][i] as u8, 255];
                assert_eq!(image.rgba[i * 4..i * 4 + 4], want, "{} scans, sample {i}", scans.len());
            }
        }
    }
}

#[test]
fn damaged_lossless_data_does_not_panic() {
    let mut rng = Rng(3);
    let p = plane(&mut rng, 20, 10, 12);
    let f = file((20, 10, 12), &[1], std::slice::from_ref(&p), &[&[0]], (7, 1, 20));
    for cut in 0..f.len() {
        let _ = decode(&f[..cut]);
    }
    for _ in 0..500 {
        let mut bad = f.clone();
        let at = rng.next() as usize % bad.len();
        bad[at] = rng.next() as u8;
        if let Ok(image) = decode(&bad) {
            assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4);
        }
    }
}
