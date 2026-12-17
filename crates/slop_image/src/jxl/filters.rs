//! Restoration filters (ISO/IEC 18181-1 annex J: Gaborish and the
//! edge-preserving filter) and the upsampling of frames and extra channels
//! (annex K.?).

use super::frame::Planes;
use super::header::{ImageHeader, Restoration};
use super::vardct::VarDct;

/// Mirror an out-of-range coordinate back into `0..n` (6.5).
#[inline(always)]
pub(crate) fn mirror(mut i: isize, n: usize) -> usize {
    let n = n as isize;
    if n <= 1 {
        return 0;
    }
    loop {
        if i < 0 {
            i = -i - 1;
        } else if i >= n {
            i = 2 * n - 1 - i;
        } else {
            return i as usize;
        }
    }
}

/// Gaborish: a 3x3 convolution of each colour channel.
pub(crate) fn gaborish(p: &mut Planes, weights: &[(f32, f32); 3]) {
    let (w, h) = (p.w, p.h);
    for (c, &(w1, w2)) in weights.iter().enumerate() {
        let norm = 1.0 / (1.0 + 4.0 * w1 + 4.0 * w2);
        let (w0, w1, w2) = (norm, w1 * norm, w2 * norm);
        let src = p.planes[c].clone();
        let rows_per_job = if w * h < 65_536 { h.max(1) } else { 64 };
        let jobs: Vec<_> = p.planes[c].chunks_mut(rows_per_job * w).enumerate().collect();
        super::parallel(jobs, |(band, dst)| {
            for (j, row) in dst.chunks_mut(w).enumerate() {
                let y = band * rows_per_job + j;
                let up = &src[mirror(y as isize - 1, h) * w..][..w];
                let mid = &src[y * w..][..w];
                let down = &src[mirror(y as isize + 1, h) * w..][..w];
                let at = |x: usize| {
                    let l = mirror(x as isize - 1, w);
                    let r = mirror(x as isize + 1, w);
                    let sides = up[x] + down[x] + mid[l] + mid[r];
                    let corners = up[l] + up[r] + down[l] + down[r];
                    w0 * mid[x] + w1 * sides + w2 * corners
                };
                row[0] = at(0);
                for x in 1..w.saturating_sub(1) {
                    let sides = up[x] + down[x] + mid[x - 1] + mid[x + 1];
                    let corners = up[x - 1] + up[x + 1] + down[x - 1] + down[x + 1];
                    row[x] = w0 * mid[x] + w1 * sides + w2 * corners;
                }
                if w > 1 {
                    row[w - 1] = at(w - 1);
                }
            }
        });
    }
}

/// Numerator of the inverse sigma. The remembered value, -1.1715729
/// (4 - 2 sqrt 2), filters too strongly: libjxl's output is matched exactly
/// only with the inverse sigma 1.65 times larger (measured on frames whose
/// restoration filter was rewritten to 1, 2 and 3 passes and other quant
/// multipliers; see research/images/jxl.md).
const INV_SIGMA_NUM: f32 = -1.171_572_9 * 1.65;
/// Blocks whose sigma is below 0.3 (before the factor above) are not filtered.
const MIN_SIGMA: f32 = 0.3;

/// The edge-preserving filter: `epf_iters` passes over the colour planes.
/// One iteration is pass 1; two are passes 1 and 2; three are passes 0, 1
/// and 2.
pub(crate) fn epf(p: &mut Planes, r: &Restoration, vd: Option<&VarDct>) {
    let (w, h) = (p.w, p.h);
    let (bw, bh) = (w.div_ceil(8), h.div_ceil(8));
    // Inverse sigma (negative) per 8x8 block, or 0 where the block is not
    // filtered.
    let inv_sigma: Vec<f32> = (0..bw * bh)
        .map(|i| {
            let sigma = match vd {
                Some(vd) => vd.epf_sigma(i % bw, i / bw, r),
                None => r.epf_sigma_for_modular,
            };
            if sigma >= MIN_SIGMA { INV_SIGMA_NUM / sigma } else { 0.0 }
        })
        .collect();
    if inv_sigma.iter().all(|&v| v == 0.0) {
        return;
    }
    let passes: &[usize] = match r.epf_iters {
        0 => &[],
        1 => &[1],
        2 => &[1, 2],
        _ => &[0, 1, 2],
    };
    const PASS0: [(isize, isize); 12] =
        [(0, -2), (-1, -1), (0, -1), (1, -1), (-2, 0), (-1, 0), (1, 0), (2, 0), (-1, 1), (0, 1), (1, 1), (0, 2)];
    const PASS1: [(isize, isize); 4] = [(0, -1), (-1, 0), (1, 0), (0, 1)];
    const PLUS: [(isize, isize); 5] = [(0, 0), (0, -1), (-1, 0), (1, 0), (0, 1)];
    const CENTRE: [(isize, isize); 1] = [(0, 0)];
    let cs = r.epf_channel_scale;
    // Rows are padded by 3 mirrored samples on every side so the inner loop
    // needs no bounds logic.
    const PAD: usize = 3;
    let pw = w + 2 * PAD;
    let ph = h + 2 * PAD;
    let mut src: [Vec<f32>; 3] = std::array::from_fn(|_| vec![0f32; pw * ph]);
    for &pass in passes {
        let scale = match pass {
            0 => r.epf_pass0_sigma_scale,
            1 => 1.0,
            _ => r.epf_pass2_sigma_scale,
        };
        for (c, s) in src.iter_mut().enumerate() {
            let plane = &p.planes[c];
            for y in 0..ph {
                let sy = mirror(y as isize - PAD as isize, h);
                let from = &plane[sy * w..sy * w + w];
                let row = &mut s[y * pw..y * pw + pw];
                row[PAD..PAD + w].copy_from_slice(from);
                for x in (0..PAD).chain(PAD + w..pw) {
                    row[x] = from[mirror(x as isize - PAD as isize, w)];
                }
            }
        }
        let neighbours: &[(isize, isize)] = if pass == 0 { &PASS0 } else { &PASS1 };
        let shape: &[(isize, isize)] = if pass == 2 { &CENTRE } else { &PLUS };
        let offs: Vec<isize> = neighbours.iter().map(|&(dx, dy)| dy * pw as isize + dx).collect();
        let shape_offs: Vec<isize> = shape.iter().map(|&(dx, dy)| dy * pw as isize + dx).collect();
        let rows_per_job = if w * h < 65_536 { h.max(1) } else { 32 };
        let [p0, p1, p2] = &mut p.planes[..3] else { return };
        let jobs: Vec<_> = p0.chunks_mut(rows_per_job * w).zip(p1.chunks_mut(rows_per_job * w)).zip(p2.chunks_mut(rows_per_job * w)).enumerate().collect();
        let src = &src;
        let (offs, shape_offs, inv_sigma) = (&offs, &shape_offs, &inv_sigma);
        super::parallel(jobs, |(band, ((d0, d1), d2))| {
            let dst = [d0, d1, d2];
            let rows = dst[0].len() / w;
            for j in 0..rows {
                let y = band * rows_per_job + j;
                let border_y = y.is_multiple_of(8) || y % 8 == 7;
                for x in 0..w {
                    let inv = inv_sigma[(y / 8) * bw + x / 8];
                    if inv == 0.0 {
                        continue;
                    }
                    let border = border_y || x % 8 == 0 || x % 8 == 7;
                    let vsm = inv * if border { scale * r.epf_border_sad_mul } else { scale };
                    let at = ((y + PAD) * pw + x + PAD) as isize;
                    let mut sum = [src[0][at as usize], src[1][at as usize], src[2][at as usize]];
                    let mut total = 1.0f32;
                    for &o in offs {
                        let mut sad = 0.0;
                        for c in 0..3 {
                            let s = &src[c];
                            let mut d = 0.0;
                            for &k in shape_offs {
                                d += (s[(at + k) as usize] - s[(at + o + k) as usize]).abs();
                            }
                            sad += cs[c] * d;
                        }
                        let wgt = sad * vsm + 1.0;
                        if wgt > 0.0 {
                            total += wgt;
                            for (c, v) in sum.iter_mut().enumerate() {
                                *v += wgt * src[c][(at + o) as usize];
                            }
                        }
                    }
                    let inv_total = 1.0 / total;
                    for (c, v) in sum.iter().enumerate() {
                        dst[c][j * w + x] = v * inv_total;
                    }
                }
            }
        });
    }
}

/// Default weights of the 2x upsampler (annex K): the upper triangle of a
/// symmetric 5x5 matrix.
const UP2: [f32; 15] = [
    -0.01716200, -0.03452303, -0.04022174, -0.02921014, -0.00624645, 0.14111091, 0.28896755, 0.00278718, -0.01610267,
    0.56661550, 0.03777607, -0.01986694, -0.03144731, -0.01185068, -0.00213539,
];

/// Default 4x and 8x weights. The specification's tables were not at hand;
/// these were measured from libjxl 0.11.1 by least squares over the output
/// of frames upsampled with the default weights (16-bit samples, 3 x 11000
/// unclamped samples per sub-pixel; the fit reproduces the 2x table above to
/// 1e-6, and the residual is below 1e-5). See research/images/jxl.md.
const UP4: [f32; 55] = [
    -0.0241907, -0.0349200, -0.0369334, -0.0309428, -0.0052978, -0.0166344, -0.0355687, -0.0388890, -0.0351685,
    -0.0098947, 0.2365195, 0.3339294, -0.0107354, -0.0131319, -0.0355669, 0.1304818, 0.4010302, 0.0395115,
    -0.0207758, 0.4691420, -0.0020926, -0.0148460, -0.0406480, 0.1894252, 0.5627990, 0.0667440, -0.0233548,
    -0.0355168, -0.0075483, -0.0226792, -0.0236358, 0.0031580, -0.0339908, -0.0135952, -0.0009165, -0.0033547,
    -0.0116329, -0.0161029, -0.0097409, -0.0019163, -0.0109544, -0.0319846, -0.0445512, -0.0279979, -0.0064592,
    0.0639060, 0.2296389, 0.0063098, -0.0189734, 0.6753726, 0.0848337, -0.0253500, -0.0220519, -0.0166799,
    -0.0038444
];

const UP8: [f32; 210] = [
    -0.0292860, -0.0370635, -0.0378381, -0.0332457, -0.0044764, -0.0251941, -0.0375260, -0.0390152, -0.0366328,
    -0.0064664, -0.0206641, -0.0383863, -0.0400210, -0.0390004, -0.0090196, -0.0162639, -0.0395416, -0.0404663,
    -0.0397962, -0.0122448, 0.2989532, 0.3575771, -0.0244755, -0.0108174, -0.0431460, 0.2390322, 0.4111931,
    -0.0057304, -0.0145025, -0.0424685, 0.1756761, 0.4522064, 0.0228777, -0.0193679, -0.0358326, 0.1157248,
    0.4741673, 0.0628444, -0.0268507, 0.4272005, -0.0224895, -0.0115527, -0.0456276, 0.2868950, 0.4909387,
    -0.0000790, -0.0154592, -0.0456266, 0.2123892, 0.5398094, 0.0336947, -0.0207021, -0.0386699, 0.1422955,
    0.5659340, 0.0804519, -0.0288830, -0.0368091, -0.0054223, -0.0292048, -0.0278858, -0.0211818, -0.0394240,
    -0.0077555, -0.0243361, -0.0319395, -0.0203083, -0.0404401, -0.0107402, -0.0193082, -0.0362040, -0.0197412,
    -0.0391954, -0.0145609, -0.0004507, -0.0036012, -0.0102021, -0.0123190, -0.0063900, -0.0007159, -0.0027912,
    -0.0095712, -0.0128832, -0.0073094, -0.0010778, -0.0021016, -0.0089070, -0.0131767, -0.0081389, -0.0015348,
    -0.0212848, -0.0417305, -0.0483149, -0.0329319, -0.0052525, -0.0172033, -0.0405274, -0.0504572, -0.0360732,
    -0.0073802, -0.0134177, -0.0396562, -0.0515161, -0.0381488, -0.0100584, 0.1896828, 0.3306369, -0.0130010,
    -0.0137295, -0.0401746, 0.1372783, 0.3640223, 0.0102789, -0.0183211, -0.0336507, 0.0873452, 0.3819430,
    0.0433822, -0.0252600, 0.5640812, 0.0045836, -0.0164824, -0.0488786, 0.2458552, 0.6202615, 0.0431481,
    -0.0221374, -0.0415801, 0.1663729, 0.6502702, 0.0962164, -0.0310138, -0.0408276, -0.0090452, -0.0279092,
    -0.0211783, 0.0079866, -0.0399571, -0.0124343, -0.0223170, -0.0294627, 0.0099206, -0.0360029, -0.0168492,
    -0.0011167, -0.0041120, -0.0129712, -0.0172373, -0.0102255, -0.0016531, -0.0031311, -0.0121802, -0.0176327,
    -0.0112562, -0.0023167, -0.0137415, -0.0379763, -0.0514294, -0.0311731, -0.0058191, -0.0106400, -0.0360809,
    -0.0527217, -0.0337568, -0.0079559, 0.0962811, 0.2712999, -0.0035377, -0.0173416, -0.0315399, 0.0568622,
    0.2850100, 0.0223060, -0.0237496, 0.6821432, 0.0501805, -0.0232085, -0.0438361, 0.1845947, 0.7151798, 0.1080562,
    -0.0326368, -0.0363764, -0.0139436, -0.0251119, -0.0172864, 0.0540734, -0.0286757, -0.0189313, -0.0024085,
    -0.0044651, -0.0163619, -0.0237705, -0.0152286, -0.0033333, -0.0081997, -0.0296417, -0.0449929, -0.0274535,
    -0.0061240, 0.0272741, 0.1944660, 0.0015983, -0.0223248, 0.7498251, 0.1145261, -0.0334804, -0.0160569,
    -0.0207034, -0.0045822
];

/// Upsample a plane `k` times (2, 4 or 8) with the image's (or default)
/// weights, cropped to `ow` x `oh`.
pub(crate) fn upsample(src: &[f32], w: usize, h: usize, k: u32, img: &ImageHeader, ow: usize, oh: usize) -> Vec<f32> {
    let custom = match k {
        2 => img.up2.as_deref(),
        4 => img.up4.as_deref(),
        8 => img.up8.as_deref(),
        _ => None,
    };
    let weights: &[f32] = match (k, custom) {
        (_, Some(c)) => c,
        (2, None) => &UP2,
        (4, None) => &UP4,
        (8, None) => &UP8,
        _ => return src.to_vec(),
    };
    upsample_with(src, w, h, k as usize, weights, ow, oh)
}

fn upsample_with(src: &[f32], w: usize, h: usize, k: usize, weights: &[f32], ow: usize, oh: usize) -> Vec<f32> {
    let m = 5 * k / 2;
    // Kernels per sub-pixel (iy, ix), 5x5 taps each.
    let mut kernels = vec![[[0f32; 5]; 5]; k * k];
    for iy in 0..k {
        for ix in 0..k {
            let kern = &mut kernels[iy * k + ix];
            for (j, krow) in kern.iter_mut().enumerate() {
                for (i, kv) in krow.iter_mut().enumerate() {
                    let (sx, tx) = if ix >= k / 2 { (k - 1 - ix, 4 - i) } else { (ix, i) };
                    let (sy, ty) = if iy >= k / 2 { (k - 1 - iy, 4 - j) } else { (iy, j) };
                    let row = 5 * sy + ty;
                    let col = 5 * sx + tx;
                    let (a, b) = (row.min(col), row.max(col));
                    let idx = m * a - a * (a.wrapping_sub(1)) / 2 + b - a;
                    let idx = if a == 0 { b } else { idx };
                    *kv = weights.get(idx).copied().unwrap_or(0.0);
                }
            }
        }
    }
    let mut out = vec![0.0; ow * oh];
    for y in 0..h {
        for x in 0..w {
            let mut win = [[0f32; 5]; 5];
            let (mut mn, mut mx) = (f32::INFINITY, f32::NEG_INFINITY);
            for (j, wrow) in win.iter_mut().enumerate() {
                let sy = mirror(y as isize + j as isize - 2, h);
                for (i, v) in wrow.iter_mut().enumerate() {
                    let sx = mirror(x as isize + i as isize - 2, w);
                    *v = src[sy * w + sx];
                    mn = mn.min(*v);
                    mx = mx.max(*v);
                }
            }
            for iy in 0..k {
                let oy = y * k + iy;
                if oy >= oh {
                    break;
                }
                for ix in 0..k {
                    let ox = x * k + ix;
                    if ox >= ow {
                        break;
                    }
                    let kern = &kernels[iy * k + ix];
                    let mut s = 0.0;
                    for j in 0..5 {
                        for i in 0..5 {
                            s += kern[j][i] * win[j][i];
                        }
                    }
                    out[oy * ow + ox] = s.clamp(mn, mx);
                }
            }
        }
    }
    out
}
