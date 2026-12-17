//! Arithmetic-coded JPEG (SOF9, SOF10). The test writes the same quantised
//! coefficients once with Huffman coding and once with arithmetic coding (an
//! encoder after T.81 annex D and libjpeg's `jcarith.c`); both files must
//! decode to the same pixels.

use slop_image::decode;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54,
    47, 55, 62, 63,
];

/// Table D.2: (Qe, next after MPS, next after LPS, switch).
#[rustfmt::skip]
const STATES: [(i64, u8, u8, u8); 114] = [
    (0x5a1d, 1, 1, 1), (0x2586, 2, 14, 0), (0x1114, 3, 16, 0), (0x080b, 4, 18, 0), (0x03d8, 5, 20, 0), (0x01da, 6, 23, 0),
    (0x00e5, 7, 25, 0), (0x006f, 8, 28, 0), (0x0036, 9, 30, 0), (0x001a, 10, 33, 0), (0x000d, 11, 35, 0), (0x0006, 12, 9, 0),
    (0x0003, 13, 10, 0), (0x0001, 13, 12, 0), (0x5a7f, 15, 15, 1), (0x3f25, 16, 36, 0), (0x2cf2, 17, 38, 0), (0x207c, 18, 39, 0),
    (0x17b9, 19, 40, 0), (0x1182, 20, 42, 0), (0x0cef, 21, 43, 0), (0x09a1, 22, 45, 0), (0x072f, 23, 46, 0), (0x055c, 24, 48, 0),
    (0x0406, 25, 49, 0), (0x0303, 26, 51, 0), (0x0240, 27, 52, 0), (0x01b1, 28, 54, 0), (0x0144, 29, 56, 0), (0x00f5, 30, 57, 0),
    (0x00b7, 31, 59, 0), (0x008a, 32, 60, 0), (0x0068, 33, 62, 0), (0x004e, 34, 63, 0), (0x003b, 35, 32, 0), (0x002c, 9, 33, 0),
    (0x5ae1, 37, 37, 1), (0x484c, 38, 64, 0), (0x3a0d, 39, 65, 0), (0x2ef1, 40, 67, 0), (0x261f, 41, 68, 0), (0x1f33, 42, 69, 0),
    (0x19a8, 43, 70, 0), (0x1518, 44, 72, 0), (0x1177, 45, 73, 0), (0x0e74, 46, 74, 0), (0x0bfb, 47, 75, 0), (0x09f8, 48, 77, 0),
    (0x0861, 49, 78, 0), (0x0706, 50, 79, 0), (0x05cd, 51, 48, 0), (0x04de, 52, 50, 0), (0x040f, 53, 50, 0), (0x0363, 54, 51, 0),
    (0x02d4, 55, 52, 0), (0x025c, 56, 53, 0), (0x01f8, 57, 54, 0), (0x01a4, 58, 55, 0), (0x0160, 59, 56, 0), (0x0125, 60, 57, 0),
    (0x00f6, 61, 58, 0), (0x00cb, 62, 59, 0), (0x00ab, 63, 61, 0), (0x008f, 32, 61, 0), (0x5b12, 65, 65, 1), (0x4d04, 66, 80, 0),
    (0x412c, 67, 81, 0), (0x37d8, 68, 82, 0), (0x2fe8, 69, 83, 0), (0x293c, 70, 84, 0), (0x2379, 71, 86, 0), (0x1edf, 72, 87, 0),
    (0x1aa9, 73, 87, 0), (0x174e, 74, 72, 0), (0x1424, 75, 72, 0), (0x119c, 76, 74, 0), (0x0f6b, 77, 74, 0), (0x0d51, 78, 75, 0),
    (0x0bb6, 79, 77, 0), (0x0a40, 48, 77, 0), (0x5832, 81, 80, 1), (0x4d1c, 82, 88, 0), (0x438e, 83, 89, 0), (0x3bdd, 84, 90, 0),
    (0x34ee, 85, 91, 0), (0x2eae, 86, 92, 0), (0x299a, 87, 93, 0), (0x2516, 71, 86, 0), (0x5570, 89, 88, 1), (0x4ca9, 90, 95, 0),
    (0x44d9, 91, 96, 0), (0x3e22, 92, 97, 0), (0x3824, 93, 99, 0), (0x32b4, 94, 99, 0), (0x2e17, 86, 93, 0), (0x56a8, 96, 95, 1),
    (0x4f46, 97, 101, 0), (0x47e5, 98, 102, 0), (0x41cf, 99, 103, 0), (0x3c3d, 100, 104, 0), (0x375e, 93, 99, 0), (0x5231, 102, 105, 0),
    (0x4c0f, 103, 106, 0), (0x4639, 104, 107, 0), (0x415e, 99, 103, 0), (0x5627, 106, 105, 1), (0x50e7, 107, 108, 0), (0x4b85, 103, 109, 0),
    (0x5597, 109, 110, 0), (0x504f, 107, 111, 0), (0x5a10, 111, 110, 1), (0x5522, 109, 112, 0), (0x59eb, 111, 112, 1), (0x5a1d, 113, 113, 0),
];

/// The QM encoder, as libjpeg's `arith_encode` and `finish_pass`.
struct Encoder {
    out: Vec<u8>,
    c: i64,
    a: i64,
    sc: i64,
    zc: i64,
    ct: i32,
    buffer: i64,
}

impl Encoder {
    fn new() -> Encoder {
        Encoder { out: Vec::new(), c: 0, a: 0x10000, sc: 0, zc: 0, ct: 11, buffer: -1 }
    }

    fn emit(&mut self, b: i64) {
        self.out.push(b as u8);
    }

    fn flush_zeros(&mut self) {
        while self.zc > 0 {
            self.emit(0);
            self.zc -= 1;
        }
    }

    fn encode(&mut self, st: &mut u8, val: bool) {
        let sv = *st;
        let (qe, nm, nl, switch) = STATES[usize::from(sv & 0x7f)];
        let nl = nl | (switch << 7);
        self.a -= qe;
        if u8::from(val) != sv >> 7 {
            if self.a >= qe {
                self.c += self.a;
                self.a = qe;
            }
            *st = (sv & 0x80) ^ nl;
        } else {
            if self.a >= 0x8000 {
                return;
            }
            if self.a < qe {
                self.c += self.a;
                self.a = qe;
            }
            *st = (sv & 0x80) ^ nm;
        }
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if self.ct == 0 {
                let temp = self.c >> 19;
                if temp > 0xff {
                    if self.buffer >= 0 {
                        self.flush_zeros();
                        self.emit(self.buffer + 1);
                        if self.buffer + 1 == 0xff {
                            self.emit(0);
                        }
                    }
                    self.zc += self.sc;
                    self.sc = 0;
                    self.buffer = temp & 0xff;
                } else if temp == 0xff {
                    self.sc += 1;
                } else {
                    if self.buffer == 0 {
                        self.zc += 1;
                    } else if self.buffer >= 0 {
                        self.flush_zeros();
                        self.emit(self.buffer);
                    }
                    if self.sc > 0 {
                        self.flush_zeros();
                        while self.sc > 0 {
                            self.emit(0xff);
                            self.emit(0);
                            self.sc -= 1;
                        }
                    }
                    self.buffer = temp & 0xff;
                }
                self.c &= 0x7ffff;
                self.ct += 8;
            }
            if self.a >= 0x8000 {
                break;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let temp = (self.a - 1 + self.c) & 0xffff_0000;
        self.c = if temp < self.c { temp + 0x8000 } else { temp };
        self.c <<= self.ct;
        if self.c & 0xf800_0000 != 0 {
            if self.buffer >= 0 {
                self.flush_zeros();
                self.emit(self.buffer + 1);
                if self.buffer + 1 == 0xff {
                    self.emit(0);
                }
            }
            self.zc += self.sc;
            self.sc = 0;
        } else {
            if self.buffer == 0 {
                self.zc += 1;
            } else if self.buffer >= 0 {
                self.flush_zeros();
                self.emit(self.buffer);
            }
            if self.sc > 0 {
                self.flush_zeros();
                while self.sc > 0 {
                    self.emit(0xff);
                    self.emit(0);
                    self.sc -= 1;
                }
            }
        }
        if self.c & 0x7ff_f800 != 0 {
            self.flush_zeros();
            let b = (self.c >> 19) & 0xff;
            self.emit(b);
            if b == 0xff {
                self.emit(0);
            }
            if self.c & 0x7_f800 != 0 {
                let b = (self.c >> 11) & 0xff;
                self.emit(b);
                if b == 0xff {
                    self.emit(0);
                }
            }
        }
        self.out
    }
}

/// Statistics of one scan (or restart interval).
struct Model {
    dc: [[u8; 64]; 4],
    ac: [[u8; 256]; 4],
    fixed: u8,
    dc_context: [usize; 4],
    last_dc: [i32; 4],
}

impl Model {
    fn new() -> Model {
        Model { dc: [[0; 64]; 4], ac: [[0; 256]; 4], fixed: 113, dc_context: [0; 4], last_dc: [0; 4] }
    }

    fn dc(&mut self, e: &mut Encoder, slot: usize, tbl: usize, value: i32, (l, u): (u8, u8)) {
        let stats = &mut self.dc[tbl];
        let s0 = self.dc_context[slot];
        let mut v = value - self.last_dc[slot];
        if v == 0 {
            e.encode(&mut stats[s0], false);
            self.dc_context[slot] = 0;
            return;
        }
        self.last_dc[slot] = value;
        e.encode(&mut stats[s0], true);
        let mut st;
        if v > 0 {
            e.encode(&mut stats[s0 + 1], false);
            st = s0 + 2;
            self.dc_context[slot] = 4;
        } else {
            v = -v;
            e.encode(&mut stats[s0 + 1], true);
            st = s0 + 3;
            self.dc_context[slot] = 8;
        }
        let mut m = 0;
        v -= 1;
        if v != 0 {
            e.encode(&mut stats[st], true);
            m = 1;
            let mut v2 = v;
            st = 20;
            loop {
                v2 >>= 1;
                if v2 == 0 {
                    break;
                }
                e.encode(&mut stats[st], true);
                m <<= 1;
                st += 1;
            }
        }
        e.encode(&mut stats[st], false);
        if m < (1 << l) >> 1 {
            self.dc_context[slot] = 0;
        } else if m > (1 << u) >> 1 {
            self.dc_context[slot] += 8;
        }
        st += 14;
        loop {
            m >>= 1;
            if m == 0 {
                break;
            }
            e.encode(&mut stats[st], m & v != 0);
        }
    }

    /// First coding of `ss..=se`, point-transformed by `al`.
    fn ac_first(&mut self, e: &mut Encoder, tbl: usize, kx: usize, block: &[i32; 64], (ss, se, al): (usize, usize, u32)) {
        let t = |k: usize| {
            let c = block[ZIGZAG[k]];
            c.signum() * (c.abs() >> al)
        };
        let stats = &mut self.ac[tbl];
        let ke = (ss..=se).rev().find(|&k| t(k) != 0).unwrap_or(0);
        let mut k = ss;
        while k <= ke {
            let mut st = 3 * (k - 1);
            e.encode(&mut stats[st], false);
            let v;
            loop {
                let x = t(k);
                if x != 0 {
                    e.encode(&mut stats[st + 1], true);
                    e.encode(&mut self.fixed, x < 0);
                    v = x.abs();
                    break;
                }
                e.encode(&mut stats[st + 1], false);
                st += 3;
                k += 1;
            }
            st += 2;
            let v = v - 1;
            let mut m = 0;
            if v != 0 {
                e.encode(&mut stats[st], true);
                m = 1;
                let mut v2 = v >> 1;
                if v2 != 0 {
                    e.encode(&mut stats[st], true);
                    m <<= 1;
                    st = if k <= kx { 189 } else { 217 };
                    loop {
                        v2 >>= 1;
                        if v2 == 0 {
                            break;
                        }
                        e.encode(&mut stats[st], true);
                        m <<= 1;
                        st += 1;
                    }
                }
            }
            e.encode(&mut stats[st], false);
            st += 14;
            loop {
                m >>= 1;
                if m == 0 {
                    break;
                }
                e.encode(&mut stats[st], m & v != 0);
            }
            k += 1;
        }
        if k <= se {
            e.encode(&mut stats[3 * (k - 1)], true);
        }
    }

    fn ac_refine(&mut self, e: &mut Encoder, tbl: usize, block: &[i32; 64], (ss, se, al): (usize, usize, u32)) {
        let stats = &mut self.ac[tbl];
        let abs = |k: usize, sh: u32| block[ZIGZAG[k]].abs() >> sh;
        let ke = (ss..=se).rev().find(|&k| abs(k, al) != 0).unwrap_or(0);
        let kex = (ss..=se).rev().find(|&k| abs(k, al + 1) != 0).unwrap_or(0);
        let mut k = ss;
        while k <= ke {
            let mut st = 3 * (k - 1);
            if k > kex {
                e.encode(&mut stats[st], false);
            }
            loop {
                let v = abs(k, al);
                if v != 0 {
                    if v >> 1 != 0 {
                        e.encode(&mut stats[st + 2], v & 1 != 0);
                    } else {
                        e.encode(&mut stats[st + 1], true);
                        e.encode(&mut self.fixed, block[ZIGZAG[k]] < 0);
                    }
                    break;
                }
                e.encode(&mut stats[st + 1], false);
                st += 3;
                k += 1;
            }
            k += 1;
        }
        if k <= se {
            e.encode(&mut stats[3 * (k - 1)], true);
        }
    }
}

/// MSB-first bit writer with byte stuffing, for the Huffman version.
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
                self.acc = 0;
                self.n = 0;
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

/// The AC symbols of the Huffman table: EOB, ZRL and every run/size up to
/// size 10, all with 8-bit codes (their index).
fn ac_symbols() -> Vec<u8> {
    let mut s = vec![0x00, 0xf0];
    for r in 0..16u8 {
        for size in 1..=10u8 {
            s.push(r << 4 | size);
        }
    }
    s
}

fn category(v: i32) -> u32 {
    32 - v.unsigned_abs().leading_zeros()
}

fn huffman_value(bits: &mut Bits, v: i32) {
    let s = category(v);
    let raw = if v < 0 { v - 1 + (1 << s) } else { v };
    bits.put(raw as u32, s);
}

fn huffman_block(bits: &mut Bits, block: &[i32; 64], pred: &mut i32, symbols: &[u8]) {
    let diff = block[0] - *pred;
    *pred = block[0];
    bits.put(category(diff), 4);
    huffman_value(bits, diff);
    let code = |rs: u8| symbols.iter().position(|&s| s == rs).unwrap() as u32;
    let mut run = 0;
    for k in 1..64 {
        let v = block[ZIGZAG[k]];
        if v == 0 {
            run += 1;
            continue;
        }
        while run >= 16 {
            bits.put(code(0xf0), 8);
            run -= 16;
        }
        bits.put(code((run << 4) as u8 | category(v) as u8), 8);
        huffman_value(bits, v);
        run = 0;
    }
    if run > 0 {
        bits.put(code(0), 8);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> i32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as i32
    }
}

/// A test picture: components (id, h, v) and their quantised blocks, in
/// rows of whole MCUs.
struct Picture {
    width: usize,
    height: usize,
    comps: Vec<(u8, usize, usize)>,
    blocks: Vec<Vec<[i32; 64]>>,
    blocks_w: Vec<usize>,
}

impl Picture {
    fn new(width: usize, height: usize, comps: &[(u8, usize, usize)], seed: u64) -> Picture {
        let mut rng = Rng(seed);
        let h_max = comps.iter().map(|c| c.1).max().unwrap();
        let v_max = comps.iter().map(|c| c.2).max().unwrap();
        let (mcus_x, mcus_y) = (width.div_ceil(8 * h_max), height.div_ceil(8 * v_max));
        let mut blocks = Vec::new();
        let mut blocks_w = Vec::new();
        for &(_, h, v) in comps {
            let n = mcus_x * h * mcus_y * v;
            blocks_w.push(mcus_x * h);
            blocks.push(
                (0..n)
                    .map(|_| {
                        let mut b = [0i32; 64];
                        b[0] = rng.next() % 241 - 120;
                        for k in 1..64 {
                            if rng.next() % 100 < 35 {
                                let scale = 300 / (k as i32 + 2) + 1;
                                b[ZIGZAG[k]] = rng.next() % (2 * scale + 1) - scale;
                            }
                        }
                        b
                    })
                    .collect(),
            );
        }
        Picture { width, height, comps: comps.to_vec(), blocks, blocks_w }
    }

    /// Blocks in scan order: interleaved MCUs for several components, the
    /// component's own (cropped) block grid for one: (component, block index).
    fn order(&self, which: &[usize]) -> Vec<(usize, usize, usize)> {
        let h_max = self.comps.iter().map(|c| c.1).max().unwrap();
        let v_max = self.comps.iter().map(|c| c.2).max().unwrap();
        let mut out = Vec::new();
        if let [ci] = which {
            let (_, h, v) = self.comps[*ci];
            let w = (self.width * h).div_ceil(h_max).div_ceil(8);
            let hh = (self.height * v).div_ceil(v_max).div_ceil(8);
            for by in 0..hh {
                for bx in 0..w {
                    out.push((0, *ci, by * self.blocks_w[*ci] + bx));
                }
            }
            return out;
        }
        let (mcus_x, mcus_y) = (self.width.div_ceil(8 * h_max), self.height.div_ceil(8 * v_max));
        for my in 0..mcus_y {
            for mx in 0..mcus_x {
                for (slot, &ci) in which.iter().enumerate() {
                    let (_, h, v) = self.comps[ci];
                    for sub in 0..h * v {
                        let (bx, by) = (mx * h + sub % h, my * v + sub / h);
                        out.push((slot, ci, by * self.blocks_w[ci] + bx));
                    }
                }
            }
        }
        out
    }

    fn header(&self, sof: u8, extra: &[u8]) -> Vec<u8> {
        let mut f = vec![0xff, 0xd8];
        // One quantisation table, values 1..=7.
        f.extend_from_slice(&[0xff, 0xdb, 0, 67, 0]);
        f.extend((0..64).map(|k| 1 + (k % 7) as u8));
        f.extend_from_slice(extra);
        let n = self.comps.len();
        f.extend_from_slice(&[0xff, sof, 0, (8 + 3 * n) as u8, 8]);
        f.extend_from_slice(&(self.height as u16).to_be_bytes());
        f.extend_from_slice(&(self.width as u16).to_be_bytes());
        f.push(n as u8);
        for &(id, h, v) in &self.comps {
            f.extend_from_slice(&[id, (h << 4 | v) as u8, 0]);
        }
        f
    }

    fn sos(&self, f: &mut Vec<u8>, which: &[usize], (ss, se, ah, al): (u8, u8, u8, u8)) {
        f.extend_from_slice(&[0xff, 0xda, 0, (6 + 2 * which.len()) as u8, which.len() as u8]);
        for &ci in which {
            f.extend_from_slice(&[self.comps[ci].0, 0]);
        }
        f.extend_from_slice(&[ss, se, ah << 4 | al]);
    }

    fn huffman(&self) -> Vec<u8> {
        let mut f = self.header(0xc0, &[]);
        let symbols = ac_symbols();
        f.extend_from_slice(&[0xff, 0xc4, 0, (2 + 17 + 12) as u8, 0x00]);
        f.extend_from_slice(&[0, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        f.extend(0..12u8);
        f.extend_from_slice(&[0xff, 0xc4, 0, (2 + 17 + symbols.len()) as u8, 0x10]);
        f.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, symbols.len() as u8, 0, 0, 0, 0, 0, 0, 0, 0]);
        f.extend_from_slice(&symbols);
        let all: Vec<usize> = (0..self.comps.len()).collect();
        self.sos(&mut f, &all, (0, 63, 0, 0));
        let mut bits = Bits { out: Vec::new(), acc: 0, n: 0 };
        let mut pred = [0; 4];
        for (slot, ci, b) in self.order(&all) {
            huffman_block(&mut bits, &self.blocks[ci][b], &mut pred[slot], &symbols);
        }
        f.extend(bits.finish());
        f.extend_from_slice(&[0xff, 0xd9]);
        f
    }

    /// One arithmetic-coded scan; `code` codes a block. With a restart
    /// interval, the coder is flushed and reset every `restart` MCUs.
    fn arith_scan(
        &self,
        f: &mut Vec<u8>,
        which: &[usize],
        params: (u8, u8, u8, u8),
        restart: usize,
        mut code: impl FnMut(&mut Model, &mut Encoder, usize, &[i32; 64]),
    ) {
        self.sos(f, which, params);
        let blocks_per_mcu: usize =
            if which.len() == 1 { 1 } else { which.iter().map(|&c| self.comps[c].1 * self.comps[c].2).sum() };
        let mut e = Encoder::new();
        let mut m = Model::new();
        for (i, (slot, ci, b)) in self.order(which).into_iter().enumerate() {
            let mcu = i / blocks_per_mcu;
            if restart > 0 && mcu > 0 && i % blocks_per_mcu == 0 && mcu % restart == 0 {
                f.extend(std::mem::replace(&mut e, Encoder::new()).finish());
                f.extend_from_slice(&[0xff, 0xd0 + ((mcu / restart - 1) % 8) as u8]);
                m = Model::new();
            }
            code(&mut m, &mut e, slot, &self.blocks[ci][b]);
        }
        f.extend(e.finish());
    }

    fn arith_sequential(&self, restart: usize, cond: Option<((u8, u8), usize)>) -> Vec<u8> {
        let mut extra = Vec::new();
        let ((l, u), kx) = cond.unwrap_or(((0, 1), 5));
        if cond.is_some() {
            extra.extend_from_slice(&[0xff, 0xcc, 0, 6, 0x00, u << 4 | l, 0x10, kx as u8]);
        }
        if restart > 0 {
            extra.extend_from_slice(&[0xff, 0xdd, 0, 4, 0, restart as u8]);
        }
        let mut f = self.header(0xc9, &extra);
        let all: Vec<usize> = (0..self.comps.len()).collect();
        self.arith_scan(&mut f, &all, (0, 63, 0, 0), restart, |m, e, slot, b| {
            m.dc(e, slot, 0, b[0], (l, u));
            m.ac_first(e, 0, kx, b, (1, 63, 0));
        });
        f.extend_from_slice(&[0xff, 0xd9]);
        f
    }

    fn arith_progressive(&self) -> Vec<u8> {
        let mut f = self.header(0xca, &[]);
        let all: Vec<usize> = (0..self.comps.len()).collect();
        self.arith_scan(&mut f, &all, (0, 0, 0, 1), 0, |m, e, slot, b| m.dc(e, slot, 0, b[0] >> 1, (0, 1)));
        for ci in 0..self.comps.len() {
            self.arith_scan(&mut f, &[ci], (1, 5, 0, 1), 0, |m, e, _, b| m.ac_first(e, 0, 5, b, (1, 5, 1)));
            self.arith_scan(&mut f, &[ci], (6, 63, 0, 2), 0, |m, e, _, b| m.ac_first(e, 0, 5, b, (6, 63, 2)));
        }
        self.arith_scan(&mut f, &all, (0, 0, 1, 0), 0, |m, e, _, b| e.encode(&mut m.fixed, b[0] & 1 != 0));
        for ci in 0..self.comps.len() {
            self.arith_scan(&mut f, &[ci], (1, 5, 1, 0), 0, |m, e, _, b| m.ac_refine(e, 0, b, (1, 5, 0)));
            self.arith_scan(&mut f, &[ci], (6, 63, 2, 1), 0, |m, e, _, b| m.ac_refine(e, 0, b, (6, 63, 1)));
            self.arith_scan(&mut f, &[ci], (6, 63, 1, 0), 0, |m, e, _, b| m.ac_refine(e, 0, b, (6, 63, 0)));
        }
        f.extend_from_slice(&[0xff, 0xd9]);
        f
    }
}

fn pictures() -> Vec<Picture> {
    vec![
        Picture::new(24, 16, &[(1, 1, 1)], 1),
        Picture::new(37, 21, &[(1, 2, 2), (2, 1, 1), (3, 1, 1)], 2),
        Picture::new(50, 18, &[(1, 2, 1), (2, 1, 1), (3, 1, 1)], 3),
    ]
}

#[test]
fn sequential_matches_huffman() {
    for p in pictures() {
        let reference = decode(&p.huffman()).unwrap();
        assert_eq!((reference.width, reference.height), (p.width as u32, p.height as u32));
        let image = decode(&p.arith_sequential(0, None)).unwrap();
        assert!(image == reference, "sequential {}x{}", p.width, p.height);
    }
}

#[test]
fn restart_intervals_and_conditioning() {
    for p in pictures() {
        let reference = decode(&p.huffman()).unwrap();
        for restart in [1, 2, 5] {
            assert!(decode(&p.arith_sequential(restart, None)).unwrap() == reference, "restart {restart}");
        }
        for cond in [((0, 0), 1), ((2, 5), 10), ((1, 15), 63)] {
            assert!(decode(&p.arith_sequential(0, Some(cond))).unwrap() == reference, "{cond:?}");
        }
    }
}

#[test]
fn progressive_matches_huffman() {
    for p in pictures() {
        let reference = decode(&p.huffman()).unwrap();
        let image = decode(&p.arith_progressive()).unwrap();
        assert!(image == reference, "progressive {}x{}", p.width, p.height);
    }
}

#[test]
fn damaged_arithmetic_data_does_not_panic() {
    let p = &pictures()[1];
    let mut rng = Rng(7);
    for file in [p.arith_sequential(2, None), p.arith_progressive()] {
        for cut in (0..file.len()).step_by(7) {
            let _ = decode(&file[..cut]);
        }
        for _ in 0..300 {
            let mut bad = file.clone();
            for _ in 0..3 {
                let at = rng.next() as usize % bad.len();
                bad[at] = rng.next() as u8;
            }
            if let Ok(image) = decode(&bad) {
                assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4);
            }
        }
    }
}
