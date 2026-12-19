//! Resampling, each axis on its own (separable), with a choice of filter:
//! area averaging (box), bilinear (a tent, widened when shrinking) and
//! Lanczos-3 (a windowed sinc, the sharpest of the three, as used by
//! Skia's and Pillow's high-quality paths). By default [`Image::resize`]
//! averages areas when shrinking and interpolates bilinearly when
//! enlarging. Colours are weighted by alpha so that transparent pixels do
//! not bleed their colour.

use crate::Image;

/// How [`Image::resize_with`] computes each output pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResizeFilter {
    /// Area averaging when shrinking, bilinear when enlarging (what
    /// [`Image::resize`] does).
    #[default]
    Auto,
    /// Area averaging (each output pixel is the mean of the input area it
    /// covers); when enlarging, nearest-neighbour with blended seams.
    Box,
    /// Bilinear: a triangle filter, as wide as an output pixel when
    /// shrinking so that every input pixel contributes.
    Bilinear,
    /// Lanczos with three lobes: sharp, with slight ringing at hard edges
    /// (clamped). Best for photos, especially when shrinking a lot.
    Lanczos3,
    /// Nearest-neighbour sampling (CSS `image-rendering: pixelated` / `crisp-edges`).
    Nearest,
}

/// For each output sample: the first input sample and the weights of it and
/// its successors. Weights sum to one.
struct Taps {
    start: Vec<usize>,
    /// Index of each output's first weight in `weights`, plus a final end.
    offset: Vec<usize>,
    weights: Vec<f32>,
}

impl Taps {
    fn with_capacity(dst: usize) -> Taps {
        Taps { start: Vec::with_capacity(dst), offset: Vec::with_capacity(dst + 1), weights: Vec::new() }
    }
}

/// Area averaging: the output sample covers the input interval [lo, hi).
fn box_taps(src: usize, dst: usize) -> Taps {
    let mut t = Taps::with_capacity(dst);
    let scale = src as f64 / dst as f64;
    for i in 0..dst {
        t.offset.push(t.weights.len());
        let (lo, hi) = (i as f64 * scale, (i + 1) as f64 * scale);
        let first = (lo.floor() as usize).min(src - 1);
        let last = (hi.ceil() as usize).clamp(first + 1, src);
        t.start.push(first);
        for j in first..last {
            let w = (hi.min((j + 1) as f64) - lo.max(j as f64)).max(0.0);
            t.weights.push((w / scale) as f32);
        }
    }
    t.offset.push(t.weights.len());
    t
}

/// Bilinear interpolation when enlarging: the output sample's centre falls
/// between two input centres (edges are held).
fn bilinear_taps(src: usize, dst: usize) -> Taps {
    let mut t = Taps::with_capacity(dst);
    let scale = src as f64 / dst as f64;
    for i in 0..dst {
        t.offset.push(t.weights.len());
        let c = ((i as f64 + 0.5) * scale - 0.5).clamp(0.0, (src - 1) as f64);
        let j = c.floor() as usize;
        let f = (c - j as f64) as f32;
        t.start.push(j);
        t.weights.push(1.0 - f);
        if j + 1 < src {
            t.weights.push(f);
        }
    }
    t.offset.push(t.weights.len());
    t
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

fn lanczos3(x: f64) -> f64 {
    if x.abs() < 3.0 { sinc(x) * sinc(x / 3.0) } else { 0.0 }
}

fn triangle(x: f64) -> f64 {
    (1.0 - x.abs()).max(0.0)
}

/// Taps of a convolution kernel `k` of the given `support` (radius, in
/// input pixels at scale 1), stretched by the scale factor when shrinking so
/// that it low-passes. Taps beyond the edges are dropped and the remaining
/// weights renormalised.
fn kernel_taps(src: usize, dst: usize, support: f64, k: fn(f64) -> f64) -> Taps {
    let mut t = Taps::with_capacity(dst);
    let scale = src as f64 / dst as f64;
    let stretch = scale.max(1.0);
    let radius = support * stretch;
    for i in 0..dst {
        t.offset.push(t.weights.len());
        let centre = (i as f64 + 0.5) * scale;
        let first = ((centre - radius).floor().max(0.0) as usize).min(src - 1);
        let last = ((centre + radius).ceil() as usize).clamp(first + 1, src);
        let at = t.weights.len();
        let mut sum = 0.0;
        for j in first..last {
            let w = k((j as f64 + 0.5 - centre) / stretch);
            sum += w;
            t.weights.push(w as f32);
        }
        if sum.abs() < 1e-9 {
            // Nothing in reach (cannot happen for these kernels): nearest.
            t.weights.truncate(at);
            t.start.push((centre as usize).min(src - 1));
            t.weights.push(1.0);
            continue;
        }
        for w in &mut t.weights[at..] {
            *w /= sum as f32;
        }
        t.start.push(first);
    }
    t.offset.push(t.weights.len());
    t
}

fn nearest_taps(src: usize, dst: usize) -> Taps {
    let mut t = Taps::with_capacity(dst);
    let scale = src as f64 / dst as f64;
    for i in 0..dst {
        t.offset.push(t.weights.len());
        let centre = (i as f64 + 0.5) * scale;
        t.start.push((centre.floor() as usize).min(src - 1));
        t.weights.push(1.0);
    }
    t.offset.push(t.weights.len());
    t
}

fn taps(src: usize, dst: usize, filter: ResizeFilter) -> Taps {
    match filter {
        ResizeFilter::Auto if dst < src => box_taps(src, dst),
        ResizeFilter::Auto => bilinear_taps(src, dst),
        ResizeFilter::Box => box_taps(src, dst),
        ResizeFilter::Bilinear if dst < src => kernel_taps(src, dst, 1.0, triangle),
        ResizeFilter::Bilinear => bilinear_taps(src, dst),
        ResizeFilter::Lanczos3 => kernel_taps(src, dst, 3.0, lanczos3),
        ResizeFilter::Nearest => nearest_taps(src, dst),
    }
}

struct FixedTaps {
    start: Vec<usize>,
    offset: Vec<usize>,
    weights: Vec<u16>,
    /// True when every output pixel has exactly 2 taps (e.g. bilinear enlarge),
    /// enabling a branchless 2-tap inner loop.
    all_two_taps: bool,
}

const FIXED_SHIFT: u32 = 14;
const FIXED_ONE: u32 = 1 << FIXED_SHIFT;
const FIXED_HALF: u32 = 1 << (FIXED_SHIFT - 1);

/// Convert non-negative float taps (summing to 1.0) into 14-bit fixed-point
/// weights whose sum for every output pixel is *exactly* `FIXED_ONE` (16384),
/// preserving flat colours bit-for-bit.
fn quantize_taps(t: &Taps) -> FixedTaps {
    let dst = t.start.len();
    let mut weights = Vec::with_capacity(t.weights.len());
    let mut all_two_taps = dst > 0;
    for i in 0..dst {
        let ws = &t.weights[t.offset[i]..t.offset[i + 1]];
        if ws.len() != 2 {
            all_two_taps = false;
        }
        let at = weights.len();
        let mut sum = 0i32;
        let mut max_idx = 0usize;
        let mut max_w = -1.0f32;
        for (k, &w) in ws.iter().enumerate() {
            if w > max_w {
                max_w = w;
                max_idx = k;
            }
            let q = (w.max(0.0) * FIXED_ONE as f32 + 0.5) as i32;
            sum += q;
            weights.push(q.clamp(0, FIXED_ONE as i32) as u16);
        }
        let diff = FIXED_ONE as i32 - sum;
        if diff != 0 && !ws.is_empty() {
            let slot = &mut weights[at + max_idx];
            *slot = (*slot as i32 + diff).clamp(0, FIXED_ONE as i32) as u16;
        }
    }
    FixedTaps { start: t.start.clone(), offset: t.offset.clone(), weights, all_two_taps }
}

/// Returns `true` iff every pixel in `rgba` has alpha == 255.
#[inline]
fn is_all_opaque(rgba: &[u8]) -> bool {
    #[cfg(target_endian = "little")]
    {
        const ALPHA_MASK: u64 = 0xFF00_0000_FF00_0000;
        let (chunks, rem) = rgba.as_chunks::<32>();
        for c in chunks {
            let a0 = u64::from_ne_bytes(c[0..8].try_into().unwrap());
            let a1 = u64::from_ne_bytes(c[8..16].try_into().unwrap());
            let a2 = u64::from_ne_bytes(c[16..24].try_into().unwrap());
            let a3 = u64::from_ne_bytes(c[24..32].try_into().unwrap());
            if (a0 & a1 & a2 & a3 & ALPHA_MASK) != ALPHA_MASK {
                return false;
            }
        }
        rem.chunks_exact(4).all(|p| p[3] == 255)
    }
    #[cfg(not(target_endian = "little"))]
    {
        rgba.chunks_exact(4).all(|p| p[3] == 255)
    }
}

/// Returns `true` iff every pixel in `rgba` has alpha == 0.
#[inline]
fn is_all_transparent(rgba: &[u8]) -> bool {
    #[cfg(target_endian = "little")]
    {
        const ALPHA_MASK: u64 = 0xFF00_0000_FF00_0000;
        let (chunks, rem) = rgba.as_chunks::<32>();
        for c in chunks {
            let a0 = u64::from_ne_bytes(c[0..8].try_into().unwrap());
            let a1 = u64::from_ne_bytes(c[8..16].try_into().unwrap());
            let a2 = u64::from_ne_bytes(c[16..24].try_into().unwrap());
            let a3 = u64::from_ne_bytes(c[24..32].try_into().unwrap());
            if ((a0 | a1 | a2 | a3) & ALPHA_MASK) != 0 {
                return false;
            }
        }
        rem.chunks_exact(4).all(|p| p[3] == 0)
    }
    #[cfg(not(target_endian = "little"))]
    {
        rgba.chunks_exact(4).all(|p| p[3] == 0)
    }
}

fn resize_nearest(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; dw * dh * 4];
    let sx_scale = sw as f64 / dw as f64;
    let sy_scale = sh as f64 / dh as f64;
    let xs: Vec<usize> = (0..dw).map(|x| ((((x as f64 + 0.5) * sx_scale).floor() as usize).min(sw - 1)) * 4).collect();
    for (y, dst_row) in rgba.chunks_exact_mut(dw * 4).enumerate() {
        let sy = (((y as f64 + 0.5) * sy_scale).floor() as usize).min(sh - 1);
        let src_row = &src[sy * sw * 4..(sy + 1) * sw * 4];
        for (out, &sx) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
            if src_row[sx + 3] != 0 {
                out.copy_from_slice(&src_row[sx..sx + 4]);
            }
        }
    }
    rgba
}

/// Single-pass 1D horizontal resample (`sh == dh`) with 14-bit fixed-point
/// non-negative weights (zero intermediate `mid` allocation).
fn resize_1d_h_fixed(src: &[u8], sw: usize, sh: usize, dw: usize, tx: &FixedTaps, all_opaque: bool) -> Vec<u8> {
    let mut rgba = vec![0u8; dw * sh * 4];
    for (src_row, dst_row) in src.chunks_exact(sw * 4).zip(rgba.chunks_exact_mut(dw * 4)) {
        if all_opaque || is_all_opaque(src_row) {
            if tx.all_two_taps {
                for (x, out) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let wi = tx.offset[x];
                    let w0 = u32::from(tx.weights[wi]);
                    let w1 = u32::from(tx.weights[wi + 1]);
                    let px = &src_row[tx.start[x] * 4..];
                    out[0] = ((u32::from(px[0]) * w0 + u32::from(px[4]) * w1 + FIXED_HALF) >> FIXED_SHIFT) as u8;
                    out[1] = ((u32::from(px[1]) * w0 + u32::from(px[5]) * w1 + FIXED_HALF) >> FIXED_SHIFT) as u8;
                    out[2] = ((u32::from(px[2]) * w0 + u32::from(px[6]) * w1 + FIXED_HALF) >> FIXED_SHIFT) as u8;
                    out[3] = 255;
                }
            } else {
                for (x, out) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let ws = &tx.weights[tx.offset[x]..tx.offset[x + 1]];
                    let px = &src_row[tx.start[x] * 4..];
                    let mut r = FIXED_HALF;
                    let mut g = FIXED_HALF;
                    let mut b = FIXED_HALF;
                    for (p, &wt) in px.as_chunks::<4>().0.iter().zip(ws) {
                        let w = u32::from(wt);
                        r += u32::from(p[0]) * w;
                        g += u32::from(p[1]) * w;
                        b += u32::from(p[2]) * w;
                    }
                    out[0] = (r >> FIXED_SHIFT) as u8;
                    out[1] = (g >> FIXED_SHIFT) as u8;
                    out[2] = (b >> FIXED_SHIFT) as u8;
                    out[3] = 255;
                }
            }
        } else if !is_all_transparent(src_row) {
            for (x, out) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let ws = &tx.weights[tx.offset[x]..tx.offset[x + 1]];
                let px = &src_row[tx.start[x] * 4..];
                let mut r = 0u32;
                let mut g = 0u32;
                let mut b = 0u32;
                let mut a = 0u32;
                for (p, &wt) in px.as_chunks::<4>().0.iter().zip(ws) {
                    let pa = u32::from(p[3]);
                    if pa == 0 {
                        continue;
                    }
                    let aw = pa * u32::from(wt);
                    r += u32::from(p[0]) * aw;
                    g += u32::from(p[1]) * aw;
                    b += u32::from(p[2]) * aw;
                    a += aw;
                }
                if a > 0 {
                    let half = a >> 1;
                    out[0] = ((r + half) / a).min(255) as u8;
                    out[1] = ((g + half) / a).min(255) as u8;
                    out[2] = ((b + half) / a).min(255) as u8;
                    out[3] = ((a + FIXED_HALF) >> FIXED_SHIFT).min(255) as u8;
                }
            }
        }
    }
    rgba
}

/// Single-pass 1D vertical resample (`sw == dw`) with 14-bit fixed-point
/// non-negative weights (zero intermediate `mid` allocation).
fn resize_1d_v_fixed(src: &[u8], sw: usize, dh: usize, ty: &FixedTaps, all_opaque: bool) -> Vec<u8> {
    let mut rgba = vec![0u8; sw * dh * 4];
    let mut row = vec![0u32; sw * 4];
    if all_opaque {
        for (y, dst_row) in rgba.chunks_exact_mut(sw * 4).enumerate() {
            row.fill(0);
            let ws = &ty.weights[ty.offset[y]..ty.offset[y + 1]];
            for (k, &wt) in ws.iter().enumerate() {
                let w = u32::from(wt);
                let srow = &src[(ty.start[y] + k) * sw * 4..][..sw * 4];
                for (acc, p) in row.as_chunks_mut::<4>().0.iter_mut().zip(srow.as_chunks::<4>().0) {
                    acc[0] += u32::from(p[0]) * w;
                    acc[1] += u32::from(p[1]) * w;
                    acc[2] += u32::from(p[2]) * w;
                }
            }
            for (out, acc) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                out[0] = ((acc[0] + FIXED_HALF) >> FIXED_SHIFT) as u8;
                out[1] = ((acc[1] + FIXED_HALF) >> FIXED_SHIFT) as u8;
                out[2] = ((acc[2] + FIXED_HALF) >> FIXED_SHIFT) as u8;
                out[3] = 255;
            }
        }
    } else {
        for (y, dst_row) in rgba.chunks_exact_mut(sw * 4).enumerate() {
            row.fill(0);
            let ws = &ty.weights[ty.offset[y]..ty.offset[y + 1]];
            for (k, &wt) in ws.iter().enumerate() {
                let w = u32::from(wt);
                let srow = &src[(ty.start[y] + k) * sw * 4..][..sw * 4];
                for (acc, p) in row.as_chunks_mut::<4>().0.iter_mut().zip(srow.as_chunks::<4>().0) {
                    let pa = u32::from(p[3]);
                    if pa == 0 {
                        continue;
                    }
                    let aw = pa * w;
                    acc[0] += u32::from(p[0]) * aw;
                    acc[1] += u32::from(p[1]) * aw;
                    acc[2] += u32::from(p[2]) * aw;
                    acc[3] += aw;
                }
            }
            for (out, acc) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                let a = acc[3];
                if a > 0 {
                    let half = a >> 1;
                    out[0] = ((acc[0] + half) / a).min(255) as u8;
                    out[1] = ((acc[1] + half) / a).min(255) as u8;
                    out[2] = ((acc[2] + half) / a).min(255) as u8;
                    out[3] = ((a + FIXED_HALF) >> FIXED_SHIFT).min(255) as u8;
                }
            }
        }
    }
    rgba
}

/// Fast 2D fixed-point resample for opaque images with non-negative weights
/// (`Auto`, `Box`, `Bilinear`): 4-lane aligned `u16` intermediate buffer (8.8
/// fixed point, half the size of `f32`) for clean SIMD vertical accumulation
/// and zero divisions.
fn resize_2d_opaque_fixed(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, tx: &FixedTaps, ty: &FixedTaps) -> Vec<u8> {
    let mut mid = vec![0u16; dw * sh * 4];
    if tx.all_two_taps {
        for (src_row, dst_row) in src.chunks_exact(sw * 4).zip(mid.chunks_exact_mut(dw * 4)) {
            for (x, out) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let wi = tx.offset[x];
                let w0 = u32::from(tx.weights[wi]);
                let w1 = u32::from(tx.weights[wi + 1]);
                let px = &src_row[tx.start[x] * 4..];
                out[0] = ((u32::from(px[0]) * w0 + u32::from(px[4]) * w1 + 32) >> 6) as u16;
                out[1] = ((u32::from(px[1]) * w0 + u32::from(px[5]) * w1 + 32) >> 6) as u16;
                out[2] = ((u32::from(px[2]) * w0 + u32::from(px[6]) * w1 + 32) >> 6) as u16;
            }
        }
    } else {
        for (src_row, dst_row) in src.chunks_exact(sw * 4).zip(mid.chunks_exact_mut(dw * 4)) {
            for (x, out) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let ws = &tx.weights[tx.offset[x]..tx.offset[x + 1]];
                let px = &src_row[tx.start[x] * 4..];
                let mut r = 32u32;
                let mut g = 32u32;
                let mut b = 32u32;
                for (p, &wt) in px.as_chunks::<4>().0.iter().zip(ws) {
                    let w = u32::from(wt);
                    r += u32::from(p[0]) * w;
                    g += u32::from(p[1]) * w;
                    b += u32::from(p[2]) * w;
                }
                out[0] = (r >> 6) as u16;
                out[1] = (g >> 6) as u16;
                out[2] = (b >> 6) as u16;
            }
        }
    }
    let mut rgba = vec![0u8; dw * dh * 4];
    let mut row = vec![0u32; dw * 4];
    const FINAL_SHIFT: u32 = FIXED_SHIFT + 8;
    const FINAL_HALF: u32 = 1 << (FINAL_SHIFT - 1);
    for (y, dst_row) in rgba.chunks_exact_mut(dw * 4).enumerate() {
        row.fill(0);
        let ws = &ty.weights[ty.offset[y]..ty.offset[y + 1]];
        for (k, &wt) in ws.iter().enumerate() {
            let w = u32::from(wt);
            let srow = &mid[(ty.start[y] + k) * dw * 4..][..dw * 4];
            for (acc, &v) in row.iter_mut().zip(srow) {
                *acc += u32::from(v) * w;
            }
        }
        for (out, acc) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
            out[0] = ((acc[0] + FINAL_HALF) >> FINAL_SHIFT) as u8;
            out[1] = ((acc[1] + FINAL_HALF) >> FINAL_SHIFT) as u8;
            out[2] = ((acc[2] + FINAL_HALF) >> FINAL_SHIFT) as u8;
            out[3] = 255;
        }
    }
    rgba
}

impl Image {
    /// Scale to `w` x `h` pixels: area averaging when shrinking, bilinear
    /// when enlarging ([`ResizeFilter::Auto`]).
    pub fn resize(&self, w: u32, h: u32) -> Image {
        self.resize_with(w, h, ResizeFilter::Auto)
    }

    /// Scale to `w` x `h` pixels with the given filter.
    pub fn resize_with(&self, w: u32, h: u32, filter: ResizeFilter) -> Image {
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (w as usize, h as usize);
        if (w, h) == (self.width, self.height) {
            return self.clone();
        }
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 || self.rgba.len() < sw * sh * 4 {
            return Image { width: w, height: h, rgba: vec![0; dw * dh * 4] };
        }
        if filter == ResizeFilter::Nearest {
            return Image { width: w, height: h, rgba: resize_nearest(&self.rgba, sw, sh, dw, dh) };
        }
        // Non-negative kernels (`Auto`, `Box`, `Bilinear`): fixed-point integer
        // paths avoid intermediate buffer allocations for 1D resizes and avoid
        // premultiplication / float division for opaque images.
        if matches!(filter, ResizeFilter::Auto | ResizeFilter::Box | ResizeFilter::Bilinear) {
            let all_opaque = is_all_opaque(&self.rgba);
            if sh == dh {
                let tx = quantize_taps(&taps(sw, dw, filter));
                return Image { width: w, height: h, rgba: resize_1d_h_fixed(&self.rgba, sw, sh, dw, &tx, all_opaque) };
            }
            if sw == dw {
                let ty = quantize_taps(&taps(sh, dh, filter));
                return Image { width: w, height: h, rgba: resize_1d_v_fixed(&self.rgba, sw, dh, &ty, all_opaque) };
            }
            if all_opaque {
                let tx = quantize_taps(&taps(sw, dw, filter));
                let ty = quantize_taps(&taps(sh, dh, filter));
                return Image { width: w, height: h, rgba: resize_2d_opaque_fixed(&self.rgba, sw, sh, dw, dh, &tx, &ty) };
            }
        }

        // General path (Lanczos-3 with negative lobes, or 2D alpha-bearing images).
        // Horizontal pass, into premultiplied floats.
        let tx = taps(sw, dw, filter);
        let mut mid = vec![0f32; dw * sh * 4];
        for (src, dst) in self.rgba.chunks_exact(sw * 4).zip(mid.chunks_exact_mut(dw * 4)) {
            for (x, out) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let weights = &tx.weights[tx.offset[x]..tx.offset[x + 1]];
                let px = &src[tx.start[x] * 4..];
                let mut acc = [0f32; 4];
                for (p, &wt) in px.as_chunks::<4>().0.iter().zip(weights) {
                    let a = f32::from(p[3]) * wt;
                    acc[0] += f32::from(p[0]) * a;
                    acc[1] += f32::from(p[1]) * a;
                    acc[2] += f32::from(p[2]) * a;
                    acc[3] += a;
                }
                out.copy_from_slice(&acc);
            }
        }

        // Vertical pass, and back to straight alpha. Filters with negative
        // lobes can overshoot: alpha and colour are clamped.
        let ty = taps(sh, dh, filter);
        let mut rgba = vec![0u8; dw * dh * 4];
        let mut row = vec![0f32; dw * 4];
        for (y, dst) in rgba.chunks_exact_mut(dw * 4).enumerate() {
            row.fill(0.0);
            let weights = &ty.weights[ty.offset[y]..ty.offset[y + 1]];
            for (k, &wt) in weights.iter().enumerate() {
                let src = &mid[(ty.start[y] + k) * dw * 4..][..dw * 4];
                for (acc, &v) in row.iter_mut().zip(src) {
                    *acc += v * wt;
                }
            }
            for (out, acc) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0.iter()) {
                let a = acc[3];
                if a > 0.0 {
                    let inv_a = 1.0 / a;
                    out[0] = (acc[0] * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                    out[1] = (acc[1] * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                    out[2] = (acc[2] * inv_a + 0.5).clamp(0.0, 255.0) as u8;
                    out[3] = (a + 0.5).clamp(0.0, 255.0) as u8;
                }
            }
        }
        Image { width: w, height: h, rgba }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Image {
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&f(x, y));
            }
        }
        Image { width: w, height: h, rgba }
    }

    const ALL: [ResizeFilter; 4] =
        [ResizeFilter::Auto, ResizeFilter::Box, ResizeFilter::Bilinear, ResizeFilter::Lanczos3];

    #[test]
    fn weights_sum_to_one() {
        for (src, dst) in [(100, 7), (7, 100), (37, 36), (36, 37), (1, 5), (5, 1), (1000, 3)] {
            for filter in ALL {
                let t = taps(src, dst, filter);
                for i in 0..dst {
                    let w = &t.weights[t.offset[i]..t.offset[i + 1]];
                    let sum: f32 = w.iter().sum();
                    assert!((sum - 1.0).abs() < 1e-4, "{src}->{dst} {filter:?}: {sum}");
                    assert!(t.start[i] + w.len() <= src, "{src}->{dst} {filter:?}");
                }
            }
        }
    }

    #[test]
    fn flat_colours_stay_flat() {
        let flat = image(37, 23, |_, _| [10, 200, 77, 190]);
        for filter in ALL {
            for (w, h) in [(5, 3), (36, 22), (38, 24), (100, 7), (7, 100), (1, 1), (370, 230)] {
                let out = flat.resize_with(w, h, filter);
                assert_eq!((out.width, out.height), (w, h));
                assert!(out.rgba.chunks(4).all(|p| p == [10, 200, 77, 190]), "{filter:?} {w}x{h}");
            }
        }
    }

    #[test]
    fn fine_detail_averages_out_when_shrinking() {
        // One-pixel checkerboard, shrunk by a non-integer factor: every
        // output pixel should be close to the mean grey (no moire).
        let checker = image(200, 200, |x, y| if (x + y) % 2 == 0 { [255, 255, 255, 255] } else { [0, 0, 0, 255] });
        for filter in [ResizeFilter::Box, ResizeFilter::Bilinear, ResizeFilter::Lanczos3] {
            let out = checker.resize_with(73, 73, filter);
            let worst = out.rgba.chunks(4).map(|p| p[0].abs_diff(128)).max().unwrap();
            assert!(worst <= 12, "{filter:?}: {worst}");
        }
    }

    #[test]
    fn lanczos_keeps_edges_sharper_than_bilinear() {
        // A soft ramp from black to white over 40 pixels, shrunk 4x: the
        // transition stays about 10 pixels wide with Lanczos; a tent is softer.
        let ramp = image(400, 1, |x, _| {
            let v = ((x as i32 - 180) * 255 / 40).clamp(0, 255) as u8;
            [v, v, v, 255]
        });
        let width = |img: &Image| img.rgba.chunks(4).filter(|p| (20..236).contains(&p[0])).count();
        let lanczos = ramp.resize_with(100, 1, ResizeFilter::Lanczos3);
        let tent = ramp.resize_with(100, 1, ResizeFilter::Bilinear);
        assert!(width(&lanczos) <= width(&tent), "{} vs {}", width(&lanczos), width(&tent));
        // Monotonic apart from clamped ringing, and the ends are untouched.
        assert_eq!(lanczos.rgba[0], 0);
        assert_eq!(lanczos.rgba[99 * 4], 255);
    }

    #[test]
    fn ringing_is_clamped() {
        // A hard black/white edge enlarged: Lanczos overshoots, but stays in range,
        // and alpha stays opaque.
        let edge = image(4, 1, |x, _| if x < 2 { [0, 0, 0, 255] } else { [255, 255, 255, 255] });
        let out = edge.resize_with(32, 1, ResizeFilter::Lanczos3);
        assert!(out.rgba.chunks(4).all(|p| p[3] == 255));
        assert!(out.rgba[0] < 16 && out.rgba[31 * 4] > 240);
        // Just before the edge the sinc undershoots below black: clamped to 0.
        assert!(out.rgba.chunks(4).any(|p| p[0] == 0));
    }

    #[test]
    fn transparent_pixels_do_not_bleed() {
        let fade = image(8, 1, |x, _| if x % 2 == 0 { [200, 100, 50, 255] } else { [0, 0, 0, 0] });
        for filter in ALL {
            let out = fade.resize_with(3, 1, filter);
            for p in out.rgba.chunks(4) {
                assert!(
                    p[0].abs_diff(200) <= 1 && p[1].abs_diff(100) <= 1 && p[2].abs_diff(50) <= 1,
                    "{filter:?} {p:?}"
                );
            }
        }
    }

    #[test]
    fn box_enlarging_is_nearest_neighbour() {
        let two = image(2, 1, |x, _| [if x == 0 { 0 } else { 200 }, 0, 0, 255]);
        let out = two.resize_with(4, 1, ResizeFilter::Box);
        let reds: Vec<u8> = out.rgba.chunks(4).map(|p| p[0]).collect();
        assert_eq!(reds, [0, 0, 200, 200]);
    }

    #[test]
    fn auto_is_resize() {
        let photo = image(23, 17, |x, y| [(x * 11) as u8, (y * 15) as u8, ((x * y) % 256) as u8, 255]);
        for (w, h) in [(5, 4), (40, 30), (23, 40)] {
            assert_eq!(photo.resize(w, h), photo.resize_with(w, h, ResizeFilter::Auto));
        }
    }

    #[test]
    fn fixed_point_paths_match_f32_reference() {
        fn ref_resize(img: &Image, w: u32, h: u32, filter: ResizeFilter) -> Image {
            let (sw, sh) = (img.width as usize, img.height as usize);
            let (dw, dh) = (w as usize, h as usize);
            let tx = taps(sw, dw, filter);
            let mut mid = vec![0f32; dw * sh * 4];
            for (src, dst) in img.rgba.chunks_exact(sw * 4).zip(mid.chunks_exact_mut(dw * 4)) {
                for (x, out) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let weights = &tx.weights[tx.offset[x]..tx.offset[x + 1]];
                    let px = &src[tx.start[x] * 4..];
                    let mut acc = [0f32; 4];
                    for (p, &wt) in px.as_chunks::<4>().0.iter().zip(weights) {
                        let a = f32::from(p[3]) * wt;
                        acc[0] += f32::from(p[0]) * a;
                        acc[1] += f32::from(p[1]) * a;
                        acc[2] += f32::from(p[2]) * a;
                        acc[3] += a;
                    }
                    out.copy_from_slice(&acc);
                }
            }
            let ty = taps(sh, dh, filter);
            let mut rgba = vec![0u8; dw * dh * 4];
            let mut row = vec![0f32; dw * 4];
            for (y, dst) in rgba.chunks_exact_mut(dw * 4).enumerate() {
                row.fill(0.0);
                let weights = &ty.weights[ty.offset[y]..ty.offset[y + 1]];
                for (k, &wt) in weights.iter().enumerate() {
                    let src = &mid[(ty.start[y] + k) * dw * 4..][..dw * 4];
                    for (acc, &v) in row.iter_mut().zip(src) {
                        *acc += v * wt;
                    }
                }
                for (out, acc) in dst.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0.iter()) {
                    let a = acc[3];
                    if a > 0.0 {
                        out[0] = (acc[0] / a + 0.5).clamp(0.0, 255.0) as u8;
                        out[1] = (acc[1] / a + 0.5).clamp(0.0, 255.0) as u8;
                        out[2] = (acc[2] / a + 0.5).clamp(0.0, 255.0) as u8;
                        out[3] = (a + 0.5).clamp(0.0, 255.0) as u8;
                    }
                }
            }
            Image { width: w, height: h, rgba }
        }

        let opaque = image(64, 40, |x, y| [((x * 17 + y * 5) % 256) as u8, ((x * 3 + y * 19) % 256) as u8, ((x * y) % 256) as u8, 255]);
        let alpha = image(64, 40, |x, y| {
            let a = if (x + y) % 5 == 0 { 0 } else if (x * 3 + y) % 4 == 0 { 255 } else { ((x * 7 + y * 13) % 255) as u8 };
            [((x * 11 + 31) % 256) as u8, ((y * 13 + 7) % 256) as u8, ((x + y * 9) % 256) as u8, a]
        });
        for img in [&opaque, &alpha] {
            for filter in [ResizeFilter::Auto, ResizeFilter::Box, ResizeFilter::Bilinear, ResizeFilter::Nearest] {
                for (w, h) in [(48, 40), (96, 40), (64, 24), (64, 65), (37, 29), (90, 55)] {
                    let got = img.resize_with(w, h, filter);
                    let exp = ref_resize(img, w, h, filter);
                    let max_diff = got.rgba.iter().zip(&exp.rgba).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                    assert!(max_diff <= 1, "{filter:?} {w}x{h} max_diff={max_diff}");
                }
            }
        }
    }
}
