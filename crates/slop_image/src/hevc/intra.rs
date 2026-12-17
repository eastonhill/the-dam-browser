//! Intra sample prediction (H.265 8.4.4.2).
//!
//! The neighbouring samples are kept in one line, `line[0..=4n]`:
//! `line[2n - 1 - y]` is p[-1][y] (y = -1 .. 2n-1, so `line[2n]` is the
//! corner p[-1][-1]) and `line[2n + 1 + x]` is p[x][-1].

/// intraPredAngle (Table 8-5) for modes 0..34.
const ANGLE: [i32; 35] = [
    0, 0, 32, 26, 21, 17, 13, 9, 5, 2, 0, -2, -5, -9, -13, -17, -21, -26, -32, -26, -21, -17, -13, -9, -5,
    -2, 0, 2, 5, 9, 13, 17, 21, 26, 32,
];

/// invAngle (Table 8-6) for modes 11..25.
const INV_ANGLE: [i32; 15] = [-4096, -1638, -910, -630, -482, -390, -315, -256, -315, -390, -482, -630, -910, -1638, -4096];

pub(super) struct Refs {
    pub line: [u16; 4 * 64 + 1],
    pub avail: [bool; 4 * 64 + 1],
}

impl Refs {
    pub fn new() -> Self {
        Refs { line: [0; 257], avail: [false; 257] }
    }
}

/// Substitutes unavailable samples (8.4.4.2.2).
pub(super) fn substitute(r: &mut Refs, n: usize, bit_depth: u32) {
    let len = 4 * n + 1;
    let line = &mut r.line[..len];
    let avail = &r.avail[..len];
    match avail.iter().position(|&a| a) {
        None => line.fill(1 << (bit_depth - 1)),
        Some(first) => {
            let v = line[first];
            line[..first].fill(v);
            for i in first + 1..len {
                if !avail[i] {
                    line[i] = line[i - 1];
                }
            }
        }
    }
}

/// Filters the neighbouring samples (8.4.4.2.3) if the mode and size call
/// for it. `strong` allows bi-linear smoothing (luma, 32x32, SPS flag).
pub(super) fn filter(r: &mut Refs, n: usize, mode: u32, strong: bool, bit_depth: u32) {
    if mode == 1 || n == 4 {
        return;
    }
    let min_dist = (mode as i32 - 26).abs().min((mode as i32 - 10).abs());
    let thres = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    if min_dist <= thres {
        return;
    }
    let len = 4 * n + 1;
    let c = 2 * n;
    let line = &mut r.line[..len];
    if strong && n == 32 {
        let corner = i32::from(line[c]);
        let bottom = i32::from(line[0]); // p[-1][63]
        let right = i32::from(line[len - 1]); // p[63][-1]
        let lim = 1 << (bit_depth - 5);
        if (corner + right - 2 * i32::from(line[c + n])).abs() < lim
            && (corner + bottom - 2 * i32::from(line[c - n])).abs() < lim
        {
            for i in 0..63 {
                // p[-1][i] and p[i][-1]
                let w = i as i32 + 1;
                line[c - 1 - i] = (((63 - i as i32) * corner + w * bottom + 32) >> 6) as u16;
                line[c + 1 + i] = (((63 - i as i32) * corner + w * right + 32) >> 6) as u16;
            }
            return;
        }
    }
    let mut prev = line[0];
    for i in 1..len - 1 {
        let cur = line[i];
        line[i] = ((u32::from(prev) + 2 * u32::from(cur) + u32::from(line[i + 1]) + 2) >> 2) as u16;
        prev = cur;
    }
}

/// Writes the prediction of an `n` x `n` block to `dst` (row stride
/// `stride`). `edge` enables the DC / horizontal / vertical boundary
/// smoothing (luma blocks smaller than 32 whose boundary filters are not
/// disabled).
#[allow(clippy::too_many_arguments)]
pub(super) fn predict(r: &Refs, n: usize, mode: u32, dst: &mut [u16], stride: usize, edge: bool, bit_depth: u32) {
    let c = 2 * n;
    let line = &r.line;
    let left = |y: usize| i32::from(line[c - 1 - y]);
    let top = |x: usize| i32::from(line[c + 1 + x]);
    let max = (1i32 << bit_depth) - 1;
    let log2n = n.trailing_zeros();
    match mode {
        0 => {
            let tr = top(n);
            let bl = left(n);
            let mut t = [0i32; 32];
            for (x, t) in t[..n].iter_mut().enumerate() {
                *t = top(x);
            }
            for y in 0..n {
                let row = &mut dst[y * stride..y * stride + n];
                let l = left(y);
                let (wy, wb) = (n as i32 - 1 - y as i32, y as i32 + 1);
                for (x, (d, &tx)) in row.iter_mut().zip(&t[..n]).enumerate() {
                    let v = (n as i32 - 1 - x as i32) * l + (x as i32 + 1) * tr + wy * tx + wb * bl + n as i32;
                    *d = (v >> (log2n + 1)) as u16;
                }
            }
        }
        1 => {
            let mut sum = n as i32;
            for i in 0..n {
                sum += top(i) + left(i);
            }
            let dc = sum >> (log2n + 1);
            for y in 0..n {
                dst[y * stride..y * stride + n].fill(dc as u16);
            }
            if edge {
                dst[0] = ((left(0) + 2 * dc + top(0) + 2) >> 2) as u16;
                for x in 1..n {
                    dst[x] = ((top(x) + 3 * dc + 2) >> 2) as u16;
                }
                for y in 1..n {
                    dst[y * stride] = ((left(y) + 3 * dc + 2) >> 2) as u16;
                }
            }
        }
        _ => {
            let angle = ANGLE[mode as usize];
            // ref[] with index offset n: refb[n + i] is ref[i], i = -n .. 2n.
            let mut refb = [0i32; 3 * 32 + 2]; // +1: read with weight 0 at angle 32
            let vertical = mode >= 18;
            // main(i) is p[-1 + i][-1] (vertical) or p[-1][-1 + i] (horizontal).
            let main = |i: usize| if vertical { i32::from(line[c + i]) } else { i32::from(line[c - i]) };
            let side = |i: i32| {
                // p[-1][-1 + i] (vertical) or p[-1 + i][-1] (horizontal)
                if vertical { i32::from(line[(c as i32 - i) as usize]) } else { i32::from(line[(c as i32 + i) as usize]) }
            };
            for i in 0..=n {
                refb[n + i] = main(i);
            }
            if angle < 0 {
                let last = (n as i32 * angle) >> 5;
                if last < -1 {
                    let inv = INV_ANGLE[mode as usize - 11];
                    let mut x = last;
                    while x <= -1 {
                        refb[(n as i32 + x) as usize] = side((x * inv + 128) >> 8);
                        x += 1;
                    }
                }
            } else {
                for i in n + 1..=2 * n {
                    refb[n + i] = main(i);
                }
            }
            // Along the main direction k (y for vertical, x for horizontal),
            // across it j.
            if vertical {
                for k in 0..n {
                    let pos = (k as i32 + 1) * angle;
                    let (idx, fact) = (pos >> 5, pos & 31);
                    let base = (n as i32 + idx + 1) as usize;
                    let out = &mut dst[k * stride..k * stride + n];
                    let a = &refb[base..base + n];
                    if fact != 0 {
                        let b = &refb[base + 1..base + n + 1];
                        for ((o, &a), &b) in out.iter_mut().zip(a).zip(b) {
                            *o = (((32 - fact) * a + fact * b + 16) >> 5) as u16;
                        }
                    } else {
                        for (o, &a) in out.iter_mut().zip(a) {
                            *o = a as u16;
                        }
                    }
                }
            } else {
                // Column k of the prediction: per column offsets, written by rows.
                let mut base = [0usize; 32];
                let mut fact = [0i32; 32];
                for k in 0..n {
                    let pos = (k as i32 + 1) * angle;
                    base[k] = (n as i32 + (pos >> 5) + 1) as usize;
                    fact[k] = pos & 31;
                }
                for j in 0..n {
                    let out = &mut dst[j * stride..j * stride + n];
                    for ((o, &b), &f) in out.iter_mut().zip(&base[..n]).zip(&fact[..n]) {
                        *o = (((32 - f) * refb[b + j] + f * refb[b + j + 1] + 16) >> 5) as u16;
                    }
                }
            }
            if edge && angle == 0 {
                let corner = i32::from(line[c]);
                if mode == 26 {
                    for y in 0..n {
                        dst[y * stride] = (top(0) + ((left(y) - corner) >> 1)).clamp(0, max) as u16;
                    }
                } else {
                    for x in 0..n {
                        dst[x] = (left(0) + ((top(x) - corner) >> 1)).clamp(0, max) as u16;
                    }
                }
            }
        }
    }
}
