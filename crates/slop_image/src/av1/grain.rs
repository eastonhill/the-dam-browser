//! Film grain synthesis (7.18.3), applied to the output planes.

use super::Sequence;
use super::decode::FilmGrain;
use super::tables::GAUSSIAN_SEQUENCE;

struct Rng(u32);

impl Rng {
    fn bits(&mut self, bits: u32) -> u32 {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        let r = (r >> 1) | (bit << 15);
        self.0 = r;
        (r >> (16 - bits)) & ((1 << bits) - 1)
    }
}

#[inline]
fn round2(x: i32, n: u32) -> i32 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

/// Adds film grain to `planes` (Y, then U and V when present), each stored
/// without padding: Y is w x h, chroma Round2(w, subX) x Round2(h, subY).
pub(crate) fn apply(seq: &Sequence, g: &FilmGrain, w: usize, h: usize, planes: &mut [Vec<u16>]) {
    let bd = seq.bit_depth;
    let sx = seq.subsampling_x as usize;
    let sy = seq.subsampling_y as usize;
    let num_planes = planes.len();
    let grain_center = 128i32 << (bd - 8);
    let grain_min = -grain_center;
    let grain_max = (256i32 << (bd - 8)) - 1 - grain_center;
    // Generate grain (7.18.3.3).
    let mut rng = Rng(g.seed);
    let mut luma = vec![[0i32; 82]; 73];
    let shift = 12 - bd + g.grain_scale_shift;
    let num_y = g.y_points.len();
    for row in luma.iter_mut() {
        for v in row.iter_mut() {
            let gs = if num_y > 0 { i32::from(GAUSSIAN_SEQUENCE[rng.bits(11) as usize]) } else { 0 };
            *v = round2(gs, shift);
        }
    }
    let lag = g.ar_coeff_lag as i32;
    let ar_shift = g.ar_coeff_shift;
    for y in 3..73 {
        for x in 3..82 - 3 {
            let mut s = 0;
            let mut pos = 0;
            'outer: for dr in -lag..=0 {
                for dc in -lag..=lag {
                    if dr == 0 && dc == 0 {
                        break 'outer;
                    }
                    s += luma[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * g.ar_coeffs_y[pos];
                    pos += 1;
                }
            }
            luma[y][x] = (luma[y][x] + round2(s, ar_shift)).clamp(grain_min, grain_max);
        }
    }
    let chroma_w = if sx == 1 { 44 } else { 82 };
    let chroma_h = if sy == 1 { 38 } else { 73 };
    let mut cb = vec![[0i32; 82]; 73];
    let mut cr = vec![[0i32; 82]; 73];
    if num_planes > 1 {
        let gen_noise = |seed: u32, on: bool, arr: &mut Vec<[i32; 82]>| {
            let mut rng = Rng(seed);
            for row in arr.iter_mut().take(chroma_h) {
                for v in row.iter_mut().take(chroma_w) {
                    let gs = if on { i32::from(GAUSSIAN_SEQUENCE[rng.bits(11) as usize]) } else { 0 };
                    *v = round2(gs, shift);
                }
            }
        };
        gen_noise(g.seed ^ 0xb524, !g.cb_points.is_empty() || g.chroma_scaling_from_luma, &mut cb);
        gen_noise(g.seed ^ 0x49d8, !g.cr_points.is_empty() || g.chroma_scaling_from_luma, &mut cr);
        for y in 3..chroma_h {
            for x in 3..chroma_w - 3 {
                let mut s0 = 0;
                let mut s1 = 0;
                let mut pos = 0;
                'outer2: for dr in -lag..=0 {
                    for dc in -lag..=lag {
                        let c0 = g.ar_coeffs_cb[pos];
                        let c1 = g.ar_coeffs_cr[pos];
                        if dr == 0 && dc == 0 {
                            if num_y > 0 {
                                let mut l = 0;
                                let lx = ((x - 3) << sx) + 3;
                                let ly = ((y - 3) << sy) + 3;
                                for i in 0..=sy {
                                    for j in 0..=sx {
                                        l += luma[ly + i][lx + j];
                                    }
                                }
                                let l = round2(l, (sx + sy) as u32);
                                s0 += l * c0;
                                s1 += l * c1;
                            }
                            break 'outer2;
                        }
                        let (yy, xx) = ((y as i32 + dr) as usize, (x as i32 + dc) as usize);
                        s0 += cb[yy][xx] * c0;
                        s1 += cr[yy][xx] * c1;
                        pos += 1;
                    }
                }
                cb[y][x] = (cb[y][x] + round2(s0, ar_shift)).clamp(grain_min, grain_max);
                cr[y][x] = (cr[y][x] + round2(s1, ar_shift)).clamp(grain_min, grain_max);
            }
        }
    }
    // Scaling lookup tables (7.18.3.4).
    let mut lut = [[0i32; 256]; 3];
    for (plane, l) in lut.iter_mut().enumerate().take(num_planes) {
        let points: &[(u8, u8)] = if plane == 0 || g.chroma_scaling_from_luma {
            &g.y_points
        } else if plane == 1 {
            &g.cb_points
        } else {
            &g.cr_points
        };
        if points.is_empty() {
            continue;
        }
        for x in 0..points[0].0 as usize {
            l[x] = i32::from(points[0].1);
        }
        for i in 0..points.len() - 1 {
            let dy = i32::from(points[i + 1].1) - i32::from(points[i].1);
            let dx = i32::from(points[i + 1].0) - i32::from(points[i].0);
            if dx <= 0 {
                continue;
            }
            let delta = dy * ((65536 + (dx >> 1)) / dx);
            for x in 0..dx {
                let v = i32::from(points[i].1) + ((x * delta + 32768) >> 16);
                let at = points[i].0 as usize + x as usize;
                if at < 256 {
                    l[at] = v;
                }
            }
        }
        for x in points[points.len() - 1].0 as usize..256 {
            l[x] = i32::from(points[points.len() - 1].1);
        }
    }
    let scale_lut = |plane: usize, index: i32| -> i32 {
        let shift = bd - 8;
        let x = (index >> shift).clamp(0, 255);
        let rem = index - (x << shift);
        if bd == 8 || x == 255 {
            lut[plane][x as usize]
        } else {
            let start = lut[plane][x as usize];
            let end = lut[plane][x as usize + 1];
            start + round2((end - start) * rem, shift)
        }
    };
    // Noise stripes (7.18.3.5).
    let stripes = h.div_ceil(2).div_ceil(16);
    let stripe_w = [w + 64, (w + sx) / (1 + sx) + 64, (w + sx) / (1 + sx) + 64];
    let mut noise_stripes: Vec<[Vec<i32>; 3]> = Vec::with_capacity(stripes);
    for luma_num in 0..stripes {
        let mut rng = Rng(g.seed);
        rng.0 ^= (((luma_num * 37 + 178) & 255) << 8) as u32;
        rng.0 ^= ((luma_num * 173 + 105) & 255) as u32;
        let mut st: [Vec<i32>; 3] = std::array::from_fn(|p| if p < num_planes { vec![0i32; 34 * stripe_w[p]] } else { Vec::new() });
        let mut x = 0;
        while x < w.div_ceil(2) {
            let rand = rng.bits(8) as usize;
            let off_x = rand >> 4;
            let off_y = rand & 15;
            for plane in 0..num_planes {
                let (psx, psy) = if plane > 0 { (sx, sy) } else { (0, 0) };
                let pox = if psx == 1 { 6 + off_x } else { 9 + off_x * 2 };
                let poy = if psy == 1 { 6 + off_y } else { 9 + off_y * 2 };
                let src = match plane {
                    0 => &luma,
                    1 => &cb,
                    _ => &cr,
                };
                let sw = stripe_w[plane];
                let s = &mut st[plane];
                for i in 0..34 >> psy {
                    for j in 0..34 >> psx {
                        let mut gv = src[poy + i][pox + j];
                        let col = if psx == 0 { x * 2 + j } else { x + j };
                        if col >= sw {
                            continue;
                        }
                        if psx == 0 {
                            if j < 2 && g.overlap && x > 0 {
                                let old = s[i * sw + col];
                                gv = if j == 0 { old * 27 + gv * 17 } else { old * 17 + gv * 27 };
                                gv = round2(gv, 5).clamp(grain_min, grain_max);
                            }
                        } else if j == 0 && g.overlap && x > 0 {
                            let old = s[i * sw + col];
                            gv = round2(old * 23 + gv * 22, 5).clamp(grain_min, grain_max);
                        }
                        s[i * sw + col] = gv;
                    }
                }
            }
            x += 16;
        }
        noise_stripes.push(st);
    }
    // Noise image and blending.
    let noise_at = |plane: usize, y: usize, x: usize| -> i32 {
        let psy = if plane > 0 { sy } else { 0 };
        let sw = stripe_w[plane];
        let luma_num = y >> (5 - psy);
        let i = y - (luma_num << (5 - psy));
        let Some(st) = noise_stripes.get(luma_num) else { return 0 };
        let mut gv = st[plane][i * sw + x];
        if psy == 0 {
            if i < 2 && luma_num > 0 && g.overlap {
                let old = noise_stripes[luma_num - 1][plane][(i + 32) * sw + x];
                gv = if i == 0 { old * 27 + gv * 17 } else { old * 17 + gv * 27 };
                gv = round2(gv, 5).clamp(grain_min, grain_max);
            }
        } else if i < 1 && luma_num > 0 && g.overlap {
            let old = noise_stripes[luma_num - 1][plane][(i + 16) * sw + x];
            gv = round2(old * 23 + gv * 22, 5).clamp(grain_min, grain_max);
        }
        gv
    };
    let (min_value, max_luma, max_chroma) = if g.clip_to_restricted_range {
        let ml = 235 << (bd - 8);
        (16 << (bd - 8), ml, if seq.matrix_coefficients == 0 { ml } else { 240 << (bd - 8) })
    } else {
        let m = (256 << (bd - 8)) - 1;
        (0, m, m)
    };
    let scaling_shift = g.scaling_shift;
    let pixel_max = (1i32 << bd) - 1;
    if num_planes > 1 {
        let cw = (w + sx) >> sx;
        let ch = (h + sy) >> sy;
        let (y_plane, rest) = planes.split_at_mut(1);
        let y_plane = &y_plane[0];
        let (u_plane, v_plane) = rest.split_at_mut(1);
        let (u_plane, v_plane) = (&mut u_plane[0], &mut v_plane[0]);
        for y in 0..ch {
            for x in 0..cw {
                let lx = x << sx;
                let ly = y << sy;
                let lnx = (lx + 1).min(w - 1);
                let avg = if sx == 1 {
                    round2(i32::from(y_plane[ly * w + lx]) + i32::from(y_plane[ly * w + lnx]), 1)
                } else {
                    i32::from(y_plane[ly * w + lx])
                };
                for (plane, out, points, mult, luma_mult, offset) in [
                    (1usize, &mut *u_plane, &g.cb_points, g.cb_mult, g.cb_luma_mult, g.cb_offset),
                    (2usize, &mut *v_plane, &g.cr_points, g.cr_mult, g.cr_luma_mult, g.cr_offset),
                ] {
                    if points.is_empty() && !g.chroma_scaling_from_luma {
                        continue;
                    }
                    let orig = i32::from(out[y * cw + x]);
                    let merged = if g.chroma_scaling_from_luma {
                        avg
                    } else {
                        let combined = avg * (luma_mult - 128) + orig * (mult - 128);
                        ((combined >> 6) + ((offset - 256) << (bd - 8))).clamp(0, pixel_max)
                    };
                    let noise = round2(scale_lut(plane, merged) * noise_at(plane, y, x), scaling_shift);
                    out[y * cw + x] = (orig + noise).clamp(min_value, max_chroma) as u16;
                }
            }
        }
    }
    if num_y > 0 {
        let yp = &mut planes[0];
        for y in 0..h {
            for x in 0..w {
                let orig = i32::from(yp[y * w + x]);
                let noise = round2(scale_lut(0, orig) * noise_at(0, y, x), scaling_shift);
                yp[y * w + x] = (orig + noise).clamp(min_value, max_luma) as u16;
            }
        }
    }
}
