//! A software canvas: rectangles and anti-aliased, shaped text, plus font
//! loading, font families and fallback.

mod fonts;
mod yuv_simd;

pub use fonts::{FamilyId, FontFileBroker, FontKey, FontLibrary, set_font_file_broker, system_font_dirs};
use slop_font::{ColorGlyph, Font, GlyphBitmap};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, Mutex};

/// Fast non-cryptographic integer hasher for glyph cache keys `(u16, u32, u8)`.
#[derive(Default)]
struct GlyphHasher(u64);

impl Hasher for GlyphHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type GlyphCache = HashMap<(u16, u32, u8), GlyphBitmap, BuildHasherDefault<GlyphHasher>>;

/// 0x00RRGGBB.
pub type Color = u32;

pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    ((r as u32) << 16) | ((g as u32) << 8) | b as u32
}

/// Exact `(x + 127) / 255` for `0 <= x <= 255 * 255` without integer division.
#[inline(always)]
const fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Porter-Duff SrcOver of straight `(sr, sg, sb)` at alpha `a` over `dst`,
/// where `dst`'s top byte stores `inv_alpha = 255 - alpha` (0 for opaque pixels,
/// 255 for transparent `VIDEO_HOLE`) and its RGB channels are premultiplied.
#[inline(always)]
fn blend_over(dst: u32, sr: u32, sg: u32, sb: u32, a: u32) -> u32 {
    let inv = 255 - a;
    let dr = (dst >> 16) & 0xff;
    let dg = (dst >> 8) & 0xff;
    let db = dst & 0xff;
    let da = dst >> 24;
    let out_a = if da == 0 { 0 } else { div255(da * inv) };
    (out_a << 24) | (div255(sr * a + dr * inv) << 16) | (div255(sg * a + dg * inv) << 8) | div255(sb * a + db * inv)
}

/// Porter-Duff SrcOver of an opaque `0x00RRGGBB` pixel at straight `alpha`
/// over `dst` (matching `draw_rgba` bit-for-bit).
#[inline(always)]
pub fn blend_over_rgb(dst: u32, src_rgb: Color, alpha: u8) -> u32 {
    match alpha {
        0 => dst,
        255 => src_rgb,
        a => blend_over(dst, (src_rgb >> 16) & 0xff, (src_rgb >> 8) & 0xff, src_rgb & 0xff, a as u32),
    }
}

#[inline(always)]
fn yuv_rgb(y: i32, cr: i32, cg: i32, cb: i32) -> Color {
    let r = ((y + cr) >> 8).clamp(0, 255) as u8;
    let g = ((y + cg) >> 8).clamp(0, 255) as u8;
    let b = ((y + cb) >> 8).clamp(0, 255) as u8;
    rgb(r, g, b)
}

#[inline(always)]
fn yuv_blend(dst: u32, y: i32, cr: i32, cg: i32, cb: i32, alpha: u32) -> u32 {
    let r = ((y + cr) >> 8).clamp(0, 255) as u32;
    let g = ((y + cg) >> 8).clamp(0, 255) as u32;
    let b = ((y + cb) >> 8).clamp(0, 255) as u32;
    blend_over(dst, r, g, b, alpha)
}

pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    /// Drawing is limited to this rectangle: (x0, y0, x1, y1), end-exclusive.
    clip: (i32, i32, i32, i32),
    /// Every clip is limited to this rectangle too (same form): the part
    /// of the canvas being repainted.
    limit: (i32, i32, i32, i32),
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        let whole = (0, 0, width as i32, height as i32);
        Canvas { width, height, pixels: vec![0; width * height], clip: whole, limit: whole }
    }

    /// Build a canvas reusing an existing pixel buffer of length `width * height`.
    pub fn from_pixels(width: usize, height: usize, pixels: Vec<u32>) -> Self {
        debug_assert_eq!(pixels.len(), width * height);
        let whole = (0, 0, width as i32, height as i32);
        Canvas { width, height, pixels, clip: whole, limit: whole }
    }

    /// Limit all drawing to a rectangle (intersected with the canvas);
    /// `None` removes the limit.
    pub fn set_clip(&mut self, rect: Option<(i32, i32, i32, i32)>) {
        let (lx0, ly0, lx1, ly1) = self.limit;
        self.clip = match rect {
            Some((x, y, cw, ch)) => {
                let (x0, y0) = (x.clamp(lx0, lx1), y.clamp(ly0, ly1));
                (x0, y0, x.saturating_add(cw).clamp(x0, lx1), y.saturating_add(ch).clamp(y0, ly1))
            }
            None => self.limit,
        };
    }

    /// Limit all drawing, whatever the clip, to a rectangle (x, y, w, h)
    /// (intersected with the canvas), to repaint only that part; `None`
    /// lifts the limit. The clip is reset to the limit.
    pub fn set_limit(&mut self, rect: Option<(i32, i32, i32, i32)>) {
        let (w, h) = (self.width as i32, self.height as i32);
        self.limit = (0, 0, w, h);
        self.set_clip(rect);
        self.limit = self.clip;
    }

    /// The rectangle drawing is limited to, as (x, y, width, height).
    pub fn limit(&self) -> (i32, i32, i32, i32) {
        (self.limit.0, self.limit.1, self.limit.2 - self.limit.0, self.limit.3 - self.limit.1)
    }

    /// The current clip rectangle as (x, y, width, height).
    pub fn clip(&self) -> (i32, i32, i32, i32) {
        (self.clip.0, self.clip.1, self.clip.2 - self.clip.0, self.clip.3 - self.clip.1)
    }

    /// The part of a rectangle inside the clip, as index ranges.
    fn clipped(&self, x: i32, y: i32, w: i32, h: i32) -> (usize, usize, usize, usize) {
        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = x.clamp(cx0, cx1);
        let y0 = y.clamp(cy0, cy1);
        (x0 as usize, x.saturating_add(w).clamp(x0, cx1) as usize, y0 as usize, y.saturating_add(h).clamp(y0, cy1) as usize)
    }

    /// Blend `color` through per-pixel coverage (0..=1, `w * h` values) with
    /// its top-left corner at (x, y), at an overall `alpha`.
    #[allow(clippy::too_many_arguments)]
    pub fn blend_coverage(&mut self, coverage: &[f32], w: usize, h: usize, x: i32, y: i32, color: Color, alpha: u8) {
        if coverage.len() < w * h || alpha == 0 {
            return;
        }
        let (sr, sg, sb) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        let (x0, x1, y0, y1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let len = x1 - x0;
        let alpha_f = alpha as f32;
        for py in y0..y1 {
            let cy = (py as i32 - y) as usize;
            let cov_row = &coverage[cy * w + sx0..cy * w + sx0 + len];
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            for (&c, dst) in cov_row.iter().zip(dst_row.iter_mut()) {
                if c <= 0.0 {
                    continue;
                }
                let a = (c.min(1.0) * alpha_f + 0.5) as u32;
                if a == 0 {
                    continue;
                }
                if a >= 255 {
                    *dst = color;
                    continue;
                }
                *dst = blend_over(*dst, sr, sg, sb, a);
            }
        }
    }

    /// Blend `color` through 8-bit per-pixel coverage (`0..=255`, `w * h`
    /// values) with its top-left corner at (x, y), at an overall `alpha`.
    /// When `skip` is `Some((sx0, sy0, sx1, sy1))` (mask coordinates), that
    /// empty interior rectangle is skipped without reading it.
    #[allow(clippy::too_many_arguments)]
    pub fn blend_coverage_u8(&mut self, coverage: &[u8], w: usize, h: usize, x: i32, y: i32, color: Color, alpha: u8, skip: Option<(usize, usize, usize, usize)>) {
        if coverage.len() < w * h || alpha == 0 {
            return;
        }
        let (sr, sg, sb) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        let (x0, x1, y0, y1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let len = x1 - x0;
        if alpha == 255 {
            let blend_span_opaque = |cov_slice: &[u8], dst_slice: &mut [u32]| {
                let mut i = 0;
                let n = cov_slice.len();
                while i + 8 <= n {
                    let word = u64::from_ne_bytes(cov_slice[i..i + 8].try_into().unwrap());
                    if word == 0 {
                        i += 8;
                        continue;
                    }
                    if word == u64::MAX {
                        dst_slice[i..i + 8].fill(color);
                        i += 8;
                        continue;
                    }
                    for k in 0..8 {
                        let c = cov_slice[i + k];
                        if c == 0 {
                            continue;
                        }
                        if c == 255 {
                            dst_slice[i + k] = color;
                            continue;
                        }
                        dst_slice[i + k] = blend_over(dst_slice[i + k], sr, sg, sb, c as u32);
                    }
                    i += 8;
                }
                while i < n {
                    let c = cov_slice[i];
                    if c == 255 {
                        dst_slice[i] = color;
                    } else if c != 0 {
                        dst_slice[i] = blend_over(dst_slice[i], sr, sg, sb, c as u32);
                    }
                    i += 1;
                }
            };
            for py in y0..y1 {
                let cy = (py as i32 - y) as usize;
                let cov_row = &coverage[cy * w + sx0..cy * w + sx0 + len];
                let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                if let Some((kx0, ky0, kx1, ky1)) = skip
                    && cy >= ky0
                    && cy < ky1
                {
                    let left = kx0.saturating_sub(sx0).min(len);
                    let right = kx1.saturating_sub(sx0).min(len);
                    if left > 0 {
                        blend_span_opaque(&cov_row[..left], &mut dst_row[..left]);
                    }
                    if right < len {
                        blend_span_opaque(&cov_row[right..], &mut dst_row[right..]);
                    }
                } else {
                    blend_span_opaque(cov_row, dst_row);
                }
            }
            return;
        }
        let alpha_u = alpha as u32;
        // Small masks (such as individual glyph bitmaps) have fewer pixels
        // than the 256-entry LUT setup; compute `div255(c * alpha_u)` directly.
        if (x1 - x0).saturating_mul(y1 - y0) <= 256 {
            for py in y0..y1 {
                let cy = (py as i32 - y) as usize;
                let cov_row = &coverage[cy * w + sx0..cy * w + sx0 + len];
                let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                let blend_small = |cov_slice: &[u8], dst_slice: &mut [u32]| {
                    for (&c, dst) in cov_slice.iter().zip(dst_slice.iter_mut()) {
                        if c == 0 {
                            continue;
                        }
                        let a = div255(c as u32 * alpha_u);
                        if a == 0 {
                            continue;
                        }
                        *dst = blend_over(*dst, sr, sg, sb, a);
                    }
                };
                if let Some((kx0, ky0, kx1, ky1)) = skip
                    && cy >= ky0
                    && cy < ky1
                {
                    let left = kx0.saturating_sub(sx0).min(len);
                    let right = kx1.saturating_sub(sx0).min(len);
                    if left > 0 {
                        blend_small(&cov_row[..left], &mut dst_row[..left]);
                    }
                    if right < len {
                        blend_small(&cov_row[right..], &mut dst_row[right..]);
                    }
                } else {
                    blend_small(cov_row, dst_row);
                }
            }
            return;
        }
        if color == 0 {
            #[inline(always)]
            fn scale_black_shadow(dst: u32, inv: u32) -> u32 {
                if dst == 0xff00_0000 {
                    return inv << 24;
                }
                let da = dst >> 24;
                let rb_p = (dst & 0x00ff_00ff) * inv + 0x0080_0080;
                let rb = ((rb_p + ((rb_p >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
                let g = div255(((dst >> 8) & 0xff) * inv) << 8;
                if da == 0 {
                    rb | g
                } else {
                    (div255(da * inv) << 24) | rb | g
                }
            }
            let mut inv_lut = [255u32; 256];
            for c in 1..256 {
                inv_lut[c] = 255 - div255(c as u32 * alpha_u);
            }
            let blend_span_black = |cov_slice: &[u8], dst_slice: &mut [u32]| {
                let mut i = 0;
                let n = cov_slice.len();
                while i + 8 <= n {
                    let word = u64::from_ne_bytes(cov_slice[i..i + 8].try_into().unwrap());
                    if word == 0 {
                        i += 8;
                        continue;
                    }
                    for k in 0..8 {
                        let c = cov_slice[i + k];
                        if c == 0 {
                            continue;
                        }
                        let inv = inv_lut[c as usize];
                        if inv == 255 {
                            continue;
                        }
                        dst_slice[i + k] = scale_black_shadow(dst_slice[i + k], inv);
                    }
                    i += 8;
                }
                while i < n {
                    let c = cov_slice[i];
                    if c != 0 {
                        let inv = inv_lut[c as usize];
                        if inv != 255 {
                            dst_slice[i] = scale_black_shadow(dst_slice[i], inv);
                        }
                    }
                    i += 1;
                }
            };
            for py in y0..y1 {
                let cy = (py as i32 - y) as usize;
                let cov_row = &coverage[cy * w + sx0..cy * w + sx0 + len];
                let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                if let Some((kx0, ky0, kx1, ky1)) = skip
                    && cy >= ky0
                    && cy < ky1
                {
                    let left = kx0.saturating_sub(sx0).min(len);
                    let right = kx1.saturating_sub(sx0).min(len);
                    if left > 0 {
                        blend_span_black(&cov_row[..left], &mut dst_row[..left]);
                    }
                    if right < len {
                        blend_span_black(&cov_row[right..], &mut dst_row[right..]);
                    }
                } else {
                    blend_span_black(cov_row, dst_row);
                }
            }
            return;
        }
        let mut alpha_lut = [0u32; 256];
        for c in 1..256 {
            alpha_lut[c] = div255(c as u32 * alpha_u);
        }
        let blend_span = |cov_slice: &[u8], dst_slice: &mut [u32]| {
            let mut i = 0;
            let n = cov_slice.len();
            while i + 8 <= n {
                let word = u64::from_ne_bytes(cov_slice[i..i + 8].try_into().unwrap());
                if word == 0 {
                    i += 8;
                    continue;
                }
                for k in 0..8 {
                    let c = cov_slice[i + k];
                    if c == 0 {
                        continue;
                    }
                    let a = alpha_lut[c as usize];
                    if a == 0 {
                        continue;
                    }
                    dst_slice[i + k] = blend_over(dst_slice[i + k], sr, sg, sb, a);
                }
                i += 8;
            }
            while i < n {
                let c = cov_slice[i];
                if c != 0 {
                    let a = alpha_lut[c as usize];
                    if a != 0 {
                        dst_slice[i] = blend_over(dst_slice[i], sr, sg, sb, a);
                    }
                }
                i += 1;
            }
        };
        for py in y0..y1 {
            let cy = (py as i32 - y) as usize;
            let cov_row = &coverage[cy * w + sx0..cy * w + sx0 + len];
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            if let Some((kx0, ky0, kx1, ky1)) = skip
                && cy >= ky0
                && cy < ky1
            {
                let left = kx0.saturating_sub(sx0).min(len);
                let right = kx1.saturating_sub(sx0).min(len);
                if left > 0 {
                    blend_span(&cov_row[..left], &mut dst_row[..left]);
                }
                if right < len {
                    blend_span(&cov_row[right..], &mut dst_row[right..]);
                }
            } else {
                blend_span(cov_row, dst_row);
            }
        }
    }

    /// Draw 8-bit RGBA pixels (straight alpha, `w * h * 4` bytes) with their
    /// top-left corner at (x, y), unscaled, at an overall `alpha`.
    pub fn draw_rgba(&mut self, rgba: &[u8], w: usize, h: usize, x: i32, y: i32, alpha: u8) {
        if rgba.len() < w * h * 4 || alpha == 0 {
            return;
        }
        let (x0, x1, y0, y1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let len = x1 - x0;
        if alpha == 255 {
            for py in y0..y1 {
                let sy = (py as i32 - y) as usize;
                let src_row = &rgba[(sy * w + sx0) * 4..(sy * w + sx0 + len) * 4];
                let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                let mut i = 0;
                while i + 4 <= len {
                    let s = &src_row[i * 4..i * 4 + 16];
                    let (a0, a1, a2, a3) = (s[3], s[7], s[11], s[15]);
                    if (a0 & a1 & a2 & a3) == 255 {
                        dst_row[i] = rgb(s[0], s[1], s[2]);
                        dst_row[i + 1] = rgb(s[4], s[5], s[6]);
                        dst_row[i + 2] = rgb(s[8], s[9], s[10]);
                        dst_row[i + 3] = rgb(s[12], s[13], s[14]);
                    } else if (a0 | a1 | a2 | a3) != 0 {
                        for k in 0..4 {
                            let p = &s[k * 4..k * 4 + 4];
                            let a = p[3];
                            if a == 255 {
                                dst_row[i + k] = rgb(p[0], p[1], p[2]);
                            } else if a != 0 {
                                dst_row[i + k] = blend_over(dst_row[i + k], p[0] as u32, p[1] as u32, p[2] as u32, a as u32);
                            }
                        }
                    }
                    i += 4;
                }
                while i < len {
                    let s = &src_row[i * 4..i * 4 + 4];
                    let a = s[3];
                    if a == 255 {
                        dst_row[i] = rgb(s[0], s[1], s[2]);
                    } else if a != 0 {
                        dst_row[i] = blend_over(dst_row[i], s[0] as u32, s[1] as u32, s[2] as u32, a as u32);
                    }
                    i += 1;
                }
            }
        } else {
            let alpha_u = alpha as u32;
            for py in y0..y1 {
                let sy = (py as i32 - y) as usize;
                let src_row = &rgba[(sy * w + sx0) * 4..(sy * w + sx0 + len) * 4];
                let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                for (s, dst) in src_row.chunks_exact(4).zip(dst_row.iter_mut()) {
                    if s[3] == 0 {
                        continue;
                    }
                    let a = div255(s[3] as u32 * alpha_u);
                    if a == 0 {
                        continue;
                    }
                    *dst = blend_over(*dst, s[0] as u32, s[1] as u32, s[2] as u32, a);
                }
            }
        }
    }

    /// Draw an 8-bit planar YUV 4:2:0 video frame (BT.601 limited range) directly
    /// onto the canvas, scaling `(src_w, src_h)` to `(full_w, full_h)` placed at
    /// `(full_x, full_y)` and clipped to `(dst_x, dst_y, dst_w, dst_h)` plus the
    /// active canvas clip and damage limit — zero intermediate RGBA allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_yuv420_scaled(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        u_plane: &[u8],
        v_plane: &[u8],
        uv_stride: usize,
        src_w: usize,
        src_h: usize,
        full_x: i32,
        full_y: i32,
        full_w: usize,
        full_h: usize,
        dst_x: i32,
        dst_y: i32,
        dst_w: usize,
        dst_h: usize,
        alpha: u8,
    ) {
        if src_w == 0 || src_h == 0 || full_w == 0 || full_h == 0 || dst_w == 0 || dst_h == 0 || alpha == 0 {
            return;
        }
        let (dx0, dx1, dy0, dy1) = self.clipped(dst_x, dst_y, dst_w.min(i32::MAX as usize) as i32, dst_h.min(i32::MAX as usize) as i32);
        let (fx0, fx1, fy0, fy1) = self.clipped(full_x, full_y, full_w.min(i32::MAX as usize) as i32, full_h.min(i32::MAX as usize) as i32);
        let (x0, x1, y0, y1) = (dx0.max(fx0), dx1.min(fx1), dy0.max(fy0), dy1.min(fy1));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx_start = (x0 as i32 - full_x) as usize;
        let len = x1 - x0;
        let alpha_u = alpha as u32;

        if src_w == full_w && src_h == full_h {
            let sy_end = (y1 as i32 - full_y) as usize;
            let sx_end = sx_start + len;
            let y_ok = (sy_end - 1) * y_stride + sx_end <= y_plane.len();
            let c_need = ((sy_end - 1) >> 1) * uv_stride + ((sx_end + 1) >> 1);
            let uv_ok = c_need <= u_plane.len().min(v_plane.len());
            if y_ok && uv_ok {
                for py in y0..y1 {
                    let sy = (py as i32 - full_y) as usize;
                    let yr = &y_plane[sy * y_stride + sx_start..sy * y_stride + sx_end];
                    let crow = (sy >> 1) * uv_stride;
                    let ur = &u_plane[crow..];
                    let vr = &v_plane[crow..];
                    let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                    let mut i = 0usize;
                    if ((sx_start + i) & 1) != 0 && i < len {
                        let c = (sx_start + i) >> 1;
                        let u = i32::from(ur[c]) - 128;
                        let v = i32::from(vr[c]) - 128;
                        let y = (i32::from(yr[i]) - 16) * 298;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                        i += 1;
                    }
                    if alpha == 255 {
                        #[cfg(target_arch = "x86_64")]
                        if i < len {
                            let c0 = (sx_start + i) >> 1;
                            i += yuv_simd::yuv420_row_unscaled_opaque(&yr[i..], &ur[c0..], &vr[c0..], &mut dst_row[i..]);
                        }
                        while i + 1 < len {
                            let c = (sx_start + i) >> 1;
                            let u = i32::from(ur[c]) - 128;
                            let v = i32::from(vr[c]) - 128;
                            let cr = 409 * v + 128;
                            let cg = -100 * u - 208 * v + 128;
                            let cb = 516 * u + 128;
                            let yl0 = (i32::from(yr[i]) - 16) * 298;
                            let yl1 = (i32::from(yr[i + 1]) - 16) * 298;
                            dst_row[i] = yuv_rgb(yl0, cr, cg, cb);
                            dst_row[i + 1] = yuv_rgb(yl1, cr, cg, cb);
                            i += 2;
                        }
                    } else {
                        while i + 1 < len {
                            let c = (sx_start + i) >> 1;
                            let u = i32::from(ur[c]) - 128;
                            let v = i32::from(vr[c]) - 128;
                            let cr = 409 * v + 128;
                            let cg = -100 * u - 208 * v + 128;
                            let cb = 516 * u + 128;
                            let yl0 = (i32::from(yr[i]) - 16) * 298;
                            let yl1 = (i32::from(yr[i + 1]) - 16) * 298;
                            dst_row[i] = yuv_blend(dst_row[i], yl0, cr, cg, cb, alpha_u);
                            dst_row[i + 1] = yuv_blend(dst_row[i + 1], yl1, cr, cg, cb, alpha_u);
                            i += 2;
                        }
                    }
                    if i < len {
                        let c = (sx_start + i) >> 1;
                        let u = i32::from(ur[c]) - 128;
                        let v = i32::from(vr[c]) - 128;
                        let y = (i32::from(yr[i]) - 16) * 298;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                    }
                }
            } else {
                for py in y0..y1 {
                    let sy = (py as i32 - full_y) as usize;
                    let (yrow, crow) = (sy * y_stride, (sy >> 1) * uv_stride);
                    let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                    for (i, dst) in dst_row.iter_mut().enumerate() {
                        let sx = sx_start + i;
                        let y = (i32::from(y_plane.get(yrow + sx).copied().unwrap_or(128)) - 16) * 298;
                        let u = i32::from(u_plane.get(crow + (sx >> 1)).copied().unwrap_or(128)) - 128;
                        let v = i32::from(v_plane.get(crow + (sx >> 1)).copied().unwrap_or(128)) - 128;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        *dst = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(*dst, y, cr, cg, cb, alpha_u) };
                    }
                }
            }
            return;
        }

        let max_fy = ((src_h - 1) as u64) * 256;
        let x_lut = yuv_simd::ScaledXLut::new(sx_start, len, src_w, full_w, false);
        let c_min_row = (src_w + 1) >> 1;
        let uv_len = u_plane.len().min(v_plane.len());
        for py in y0..y1 {
            let dy = (py as i32 - full_y) as usize;
            let fy = ((dy as u64 * (src_h as u64) * 256) / (full_h as u64)).min(max_fy) as usize;
            let sy0 = fy >> 8;
            let sy1 = (sy0 + 1).min(src_h - 1);
            let yf = (fy & 0xff) as i32;
            let yrow0 = sy0 * y_stride;
            let yrow1 = sy1 * y_stride;
            let crow = (sy0 >> 1) * uv_stride;
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            if yrow1 + src_w <= y_plane.len() && crow + c_min_row <= uv_len {
                let yr0 = &y_plane[yrow0..yrow0 + src_w];
                let yr1 = &y_plane[yrow1..yrow1 + src_w];
                let ur = &u_plane[crow..];
                let vr = &v_plane[crow..];
                if alpha == 255 {
                    #[cfg(target_arch = "x86_64")]
                    let mut i = yuv_simd::yuv420_row_scaled_opaque(yr0, yr1, ur, vr, &x_lut, yf, dst_row);
                    #[cfg(not(target_arch = "x86_64"))]
                    let mut i = 0usize;
                    while i < len {
                        let sx0 = x_lut.sx0[i] as usize;
                        let sx1 = x_lut.sx1[i] as usize;
                        let xf = i32::from(x_lut.xf_weights[i * 2 + 1]);
                        let cx = x_lut.cx[i] as usize;
                        let y00 = i32::from(yr0[sx0]);
                        let y01 = i32::from(yr0[sx1]);
                        let y10 = i32::from(yr1[sx0]);
                        let y11 = i32::from(yr1[sx1]);
                        let top = (y00 << 8) + (y01 - y00) * xf;
                        let bot = (y10 << 8) + (y11 - y10) * xf;
                        let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                        let y = (y_sample - 16) * 298;
                        let u = i32::from(ur[cx]) - 128;
                        let v = i32::from(vr[cx]) - 128;
                        dst_row[i] = yuv_rgb(y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        i += 1;
                    }
                } else {
                    for i in 0..len {
                        let sx0 = x_lut.sx0[i] as usize;
                        let sx1 = x_lut.sx1[i] as usize;
                        let xf = i32::from(x_lut.xf_weights[i * 2 + 1]);
                        let cx = x_lut.cx[i] as usize;
                        let y00 = i32::from(yr0[sx0]);
                        let y01 = i32::from(yr0[sx1]);
                        let y10 = i32::from(yr1[sx0]);
                        let y11 = i32::from(yr1[sx1]);
                        let top = (y00 << 8) + (y01 - y00) * xf;
                        let bot = (y10 << 8) + (y11 - y10) * xf;
                        let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                        let y = (y_sample - 16) * 298;
                        let u = i32::from(ur[cx]) - 128;
                        let v = i32::from(vr[cx]) - 128;
                        dst_row[i] = yuv_blend(dst_row[i], y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128, alpha_u);
                    }
                }
            } else {
                for i in 0..len {
                    let sx0 = x_lut.sx0[i] as usize;
                    let cx = x_lut.cx[i] as usize;
                    let y = (i32::from(y_plane.get(yrow0 + sx0).copied().unwrap_or(16)) - 16) * 298;
                    let u = i32::from(u_plane.get(crow + cx).copied().unwrap_or(128)) - 128;
                    let v = i32::from(v_plane.get(crow + cx).copied().unwrap_or(128)) - 128;
                    let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                    dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                }
            }
        }
    }

    /// Draw an 8-bit semi-planar NV12 video frame (BT.601 limited range) directly
    /// onto the canvas, scaling `(src_w, src_h)` to `(full_w, full_h)` placed at
    /// `(full_x, full_y)` and clipped to `(dst_x, dst_y, dst_w, dst_h)` plus the
    /// active canvas clip and damage limit — zero intermediate RGBA allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_nv12_scaled(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        src_w: usize,
        src_h: usize,
        full_x: i32,
        full_y: i32,
        full_w: usize,
        full_h: usize,
        dst_x: i32,
        dst_y: i32,
        dst_w: usize,
        dst_h: usize,
        alpha: u8,
    ) {
        if src_w == 0 || src_h == 0 || full_w == 0 || full_h == 0 || dst_w == 0 || dst_h == 0 || alpha == 0 {
            return;
        }
        let (dx0, dx1, dy0, dy1) = self.clipped(dst_x, dst_y, dst_w.min(i32::MAX as usize) as i32, dst_h.min(i32::MAX as usize) as i32);
        let (fx0, fx1, fy0, fy1) = self.clipped(full_x, full_y, full_w.min(i32::MAX as usize) as i32, full_h.min(i32::MAX as usize) as i32);
        let (x0, x1, y0, y1) = (dx0.max(fx0), dx1.min(fx1), dy0.max(fy0), dy1.min(fy1));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx_start = (x0 as i32 - full_x) as usize;
        let len = x1 - x0;
        let alpha_u = alpha as u32;

        if src_w == full_w && src_h == full_h {
            let sy_end = (y1 as i32 - full_y) as usize;
            let sx_end = sx_start + len;
            let y_ok = (sy_end - 1) * y_stride + sx_end <= y_plane.len();
            let uv_need = ((sy_end - 1) >> 1) * uv_stride + ((sx_end + 1) & !1);
            if y_ok && uv_need <= uv_plane.len() {
                for py in y0..y1 {
                    let sy = (py as i32 - full_y) as usize;
                    let yr = &y_plane[sy * y_stride + sx_start..sy * y_stride + sx_end];
                    let uvr = &uv_plane[(sy >> 1) * uv_stride..];
                    let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                    let mut i = 0usize;
                    if ((sx_start + i) & 1) != 0 && i < len {
                        let uvx = ((sx_start + i) >> 1) * 2;
                        let u = i32::from(uvr[uvx]) - 128;
                        let v = i32::from(uvr[uvx + 1]) - 128;
                        let y = (i32::from(yr[i]) - 16) * 298;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                        i += 1;
                    }
                    if alpha == 255 {
                        #[cfg(target_arch = "x86_64")]
                        if i < len {
                            let uv0 = ((sx_start + i) >> 1) * 2;
                            i += yuv_simd::nv12_row_unscaled_opaque(&yr[i..], &uvr[uv0..], &mut dst_row[i..]);
                        }
                        while i + 1 < len {
                            let uvx = ((sx_start + i) >> 1) * 2;
                            let u = i32::from(uvr[uvx]) - 128;
                            let v = i32::from(uvr[uvx + 1]) - 128;
                            let cr = 409 * v + 128;
                            let cg = -100 * u - 208 * v + 128;
                            let cb = 516 * u + 128;
                            let yl0 = (i32::from(yr[i]) - 16) * 298;
                            let yl1 = (i32::from(yr[i + 1]) - 16) * 298;
                            dst_row[i] = yuv_rgb(yl0, cr, cg, cb);
                            dst_row[i + 1] = yuv_rgb(yl1, cr, cg, cb);
                            i += 2;
                        }
                    } else {
                        while i + 1 < len {
                            let uvx = ((sx_start + i) >> 1) * 2;
                            let u = i32::from(uvr[uvx]) - 128;
                            let v = i32::from(uvr[uvx + 1]) - 128;
                            let cr = 409 * v + 128;
                            let cg = -100 * u - 208 * v + 128;
                            let cb = 516 * u + 128;
                            let yl0 = (i32::from(yr[i]) - 16) * 298;
                            let yl1 = (i32::from(yr[i + 1]) - 16) * 298;
                            dst_row[i] = yuv_blend(dst_row[i], yl0, cr, cg, cb, alpha_u);
                            dst_row[i + 1] = yuv_blend(dst_row[i + 1], yl1, cr, cg, cb, alpha_u);
                            i += 2;
                        }
                    }
                    if i < len {
                        let uvx = ((sx_start + i) >> 1) * 2;
                        let u = i32::from(uvr[uvx]) - 128;
                        let v = i32::from(uvr[uvx + 1]) - 128;
                        let y = (i32::from(yr[i]) - 16) * 298;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                    }
                }
            } else {
                for py in y0..y1 {
                    let sy = (py as i32 - full_y) as usize;
                    let (yrow, crow) = (sy * y_stride, (sy >> 1) * uv_stride);
                    let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
                    for (i, dst) in dst_row.iter_mut().enumerate() {
                        let sx = sx_start + i;
                        let y = (i32::from(y_plane.get(yrow + sx).copied().unwrap_or(128)) - 16) * 298;
                        let uv_idx = crow + (sx >> 1) * 2;
                        let u = i32::from(uv_plane.get(uv_idx).copied().unwrap_or(128)) - 128;
                        let v = i32::from(uv_plane.get(uv_idx + 1).copied().unwrap_or(128)) - 128;
                        let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        *dst = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(*dst, y, cr, cg, cb, alpha_u) };
                    }
                }
            }
            return;
        }

        let max_fy = ((src_h - 1) as u64) * 256;
        let x_lut = yuv_simd::ScaledXLut::new(sx_start, len, src_w, full_w, true);
        let uv_min_row = (src_w + 1) & !1;
        for py in y0..y1 {
            let dy = (py as i32 - full_y) as usize;
            let fy = ((dy as u64 * (src_h as u64) * 256) / (full_h as u64)).min(max_fy) as usize;
            let sy0 = fy >> 8;
            let sy1 = (sy0 + 1).min(src_h - 1);
            let yf = (fy & 0xff) as i32;
            let yrow0 = sy0 * y_stride;
            let yrow1 = sy1 * y_stride;
            let crow = (sy0 >> 1) * uv_stride;
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            if yrow1 + src_w <= y_plane.len() && crow + uv_min_row <= uv_plane.len() {
                let yr0 = &y_plane[yrow0..yrow0 + src_w];
                let yr1 = &y_plane[yrow1..yrow1 + src_w];
                let uvr = &uv_plane[crow..];
                if alpha == 255 {
                    #[cfg(target_arch = "x86_64")]
                    let mut i = yuv_simd::nv12_row_scaled_opaque(yr0, yr1, uvr, &x_lut, yf, dst_row);
                    #[cfg(not(target_arch = "x86_64"))]
                    let mut i = 0usize;
                    while i < len {
                        let sx0 = x_lut.sx0[i] as usize;
                        let sx1 = x_lut.sx1[i] as usize;
                        let xf = i32::from(x_lut.xf_weights[i * 2 + 1]);
                        let uvx = x_lut.cx[i] as usize;
                        let y00 = i32::from(yr0[sx0]);
                        let y01 = i32::from(yr0[sx1]);
                        let y10 = i32::from(yr1[sx0]);
                        let y11 = i32::from(yr1[sx1]);
                        let top = (y00 << 8) + (y01 - y00) * xf;
                        let bot = (y10 << 8) + (y11 - y10) * xf;
                        let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                        let y = (y_sample - 16) * 298;
                        let u = i32::from(uvr[uvx]) - 128;
                        let v = i32::from(uvr[uvx + 1]) - 128;
                        dst_row[i] = yuv_rgb(y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                        i += 1;
                    }
                } else {
                    for i in 0..len {
                        let sx0 = x_lut.sx0[i] as usize;
                        let sx1 = x_lut.sx1[i] as usize;
                        let xf = i32::from(x_lut.xf_weights[i * 2 + 1]);
                        let uvx = x_lut.cx[i] as usize;
                        let y00 = i32::from(yr0[sx0]);
                        let y01 = i32::from(yr0[sx1]);
                        let y10 = i32::from(yr1[sx0]);
                        let y11 = i32::from(yr1[sx1]);
                        let top = (y00 << 8) + (y01 - y00) * xf;
                        let bot = (y10 << 8) + (y11 - y10) * xf;
                        let y_sample = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                        let y = (y_sample - 16) * 298;
                        let u = i32::from(uvr[uvx]) - 128;
                        let v = i32::from(uvr[uvx + 1]) - 128;
                        dst_row[i] = yuv_blend(dst_row[i], y, 409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128, alpha_u);
                    }
                }
            } else {
                for i in 0..len {
                    let sx0 = x_lut.sx0[i] as usize;
                    let uvx = x_lut.cx[i] as usize;
                    let y = (i32::from(y_plane.get(yrow0 + sx0).copied().unwrap_or(16)) - 16) * 298;
                    let u = i32::from(uv_plane.get(crow + uvx).copied().unwrap_or(128)) - 128;
                    let v = i32::from(uv_plane.get(crow + uvx + 1).copied().unwrap_or(128)) - 128;
                    let (cr, cg, cb) = (409 * v + 128, -100 * u - 208 * v + 128, 516 * u + 128);
                    dst_row[i] = if alpha == 255 { yuv_rgb(y, cr, cg, cb) } else { yuv_blend(dst_row[i], y, cr, cg, cb, alpha_u) };
                }
            }
        }
    }

    /// Blend `color` at `alpha` through the alpha channel of an RGBA image
    /// placed at `(x, y)` (for single-tile `mask-image` backgrounds).
    #[allow(clippy::too_many_arguments)]
    pub fn blend_rgba_alpha(&mut self, mask_rgba: &[u8], w: usize, h: usize, x: i32, y: i32, color: Color, alpha: u8) {
        if mask_rgba.len() < w * h * 4 || alpha == 0 {
            return;
        }
        let (sr, sg, sb) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
        let (x0, x1, y0, y1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let len = x1 - x0;
        let alpha_u = alpha as u32;
        for py in y0..y1 {
            let sy = (py as i32 - y) as usize;
            let src_row = &mask_rgba[(sy * w + sx0) * 4..(sy * w + sx0 + len) * 4];
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            for (s, dst) in src_row.chunks_exact(4).zip(dst_row.iter_mut()) {
                let c = s[3];
                if c == 0 {
                    continue;
                }
                let a = if alpha == 255 { c as u32 } else { div255(c as u32 * alpha_u) };
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    *dst = color;
                    continue;
                }
                *dst = blend_over(*dst, sr, sg, sb, a);
            }
        }
    }

    /// Draw an RGBA image at `(x, y)` masked by an 8-bit coverage buffer
    /// placed at `(mx, my)` of size `(mw, mh)` (zero extra allocations).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_rgba_masked(&mut self, rgba: &[u8], w: usize, h: usize, x: i32, y: i32, alpha: u8, mask: &[u8], mw: usize, mh: usize, mx: i32, my: i32) {
        if rgba.len() < w * h * 4 || mask.len() < mw * mh || alpha == 0 {
            return;
        }
        let (ax0, ax1, ay0, ay1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        let (bx0, bx1, by0, by1) = self.clipped(mx, my, mw.min(i32::MAX as usize) as i32, mh.min(i32::MAX as usize) as i32);
        let (x0, x1, y0, y1) = (ax0.max(bx0), ax1.min(bx1), ay0.max(by0), ay1.min(by1));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let msx0 = (x0 as i32 - mx) as usize;
        let len = x1 - x0;
        let alpha_u = alpha as u32;
        for py in y0..y1 {
            let sy = (py as i32 - y) as usize;
            let msy = (py as i32 - my) as usize;
            let src_row = &rgba[(sy * w + sx0) * 4..(sy * w + sx0 + len) * 4];
            let mask_row = &mask[msy * mw + msx0..msy * mw + msx0 + len];
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            for ((s, &mc), dst) in src_row.chunks_exact(4).zip(mask_row.iter()).zip(dst_row.iter_mut()) {
                let sa = s[3];
                if sa == 0 || mc == 0 {
                    continue;
                }
                let mut a = div255(sa as u32 * mc as u32);
                if alpha < 255 {
                    a = div255(a * alpha_u);
                }
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    *dst = rgb(s[0], s[1], s[2]);
                    continue;
                }
                *dst = blend_over(*dst, s[0] as u32, s[1] as u32, s[2] as u32, a);
            }
        }
    }

    /// Draw an RGBA image at `(x, y)` masked by the alpha channel of a second
    /// RGBA image placed at `(mx, my)` of size `(mw, mh)` (zero allocations).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_rgba_masked_by_rgba(&mut self, rgba: &[u8], w: usize, h: usize, x: i32, y: i32, alpha: u8, mask_rgba: &[u8], mw: usize, mh: usize, mx: i32, my: i32) {
        if rgba.len() < w * h * 4 || mask_rgba.len() < mw * mh * 4 || alpha == 0 {
            return;
        }
        let (ax0, ax1, ay0, ay1) = self.clipped(x, y, w.min(i32::MAX as usize) as i32, h.min(i32::MAX as usize) as i32);
        let (bx0, bx1, by0, by1) = self.clipped(mx, my, mw.min(i32::MAX as usize) as i32, mh.min(i32::MAX as usize) as i32);
        let (x0, x1, y0, y1) = (ax0.max(bx0), ax1.min(bx1), ay0.max(by0), ay1.min(by1));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let sx0 = (x0 as i32 - x) as usize;
        let msx0 = (x0 as i32 - mx) as usize;
        let len = x1 - x0;
        let alpha_u = alpha as u32;
        for py in y0..y1 {
            let sy = (py as i32 - y) as usize;
            let msy = (py as i32 - my) as usize;
            let src_row = &rgba[(sy * w + sx0) * 4..(sy * w + sx0 + len) * 4];
            let mask_row = &mask_rgba[(msy * mw + msx0) * 4..(msy * mw + msx0 + len) * 4];
            let dst_row = &mut self.pixels[py * self.width + x0..py * self.width + x1];
            for ((s, m), dst) in src_row.chunks_exact(4).zip(mask_row.chunks_exact(4)).zip(dst_row.iter_mut()) {
                let sa = s[3];
                if sa == 0 {
                    continue;
                }
                let mc = m[3];
                if mc == 0 {
                    continue;
                }
                let mut a = if sa == 255 { mc as u32 } else if mc == 255 { sa as u32 } else { div255(sa as u32 * mc as u32) };
                if alpha < 255 {
                    a = div255(a * alpha_u);
                }
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    *dst = rgb(s[0], s[1], s[2]);
                    continue;
                }
                *dst = blend_over(*dst, s[0] as u32, s[1] as u32, s[2] as u32, a);
            }
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if width != self.width || height != self.height {
            self.width = width;
            self.height = height;
            self.pixels = vec![0; width * height];
            self.clip = (0, 0, width as i32, height as i32);
            self.limit = self.clip;
        }
    }

    pub fn clear(&mut self, color: Color) {
        self.pixels.fill(color);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        let (x0, x1, y0, y1) = self.clipped(x, y, w, h);
        for row in y0..y1 {
            self.pixels[row * self.width + x0..row * self.width + x1].fill(color);
        }
    }

    /// A 1-pixel outline.
    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        self.fill_rect(x, y, w, 1, color);
        self.fill_rect(x, y + h - 1, w, 1, color);
        self.fill_rect(x, y, 1, h, color);
        self.fill_rect(x + w - 1, y, 1, h, color);
    }

    /// A rectangle blended at `alpha` (0–255).
    pub fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color, alpha: u8) {
        if alpha == 255 {
            return self.fill_rect(x, y, w, h, color);
        }
        if alpha == 0 {
            return;
        }
        let a = alpha as u32;
        let inv = 255 - a;
        let (sr, sg, sb) = (((color >> 16) & 0xff) * a, ((color >> 8) & 0xff) * a, (color & 0xff) * a);
        let (x0, x1, y0, y1) = self.clipped(x, y, w, h);
        for row in y0..y1 {
            for dst in &mut self.pixels[row * self.width + x0..row * self.width + x1] {
                let d = *dst;
                let da = d >> 24;
                let out_a = if da == 0 { 0 } else { div255(da * inv) };
                let (dr, dg, db) = ((d >> 16) & 0xff, (d >> 8) & 0xff, d & 0xff);
                *dst = (out_a << 24) | (div255(sr + dr * inv) << 16) | (div255(sg + dg * inv) << 8) | div255(sb + db * inv);
            }
        }
    }

    /// Blend `color` through a coverage mask with its top-left at (x, y).
    pub fn draw_mask(&mut self, mask: &GlyphBitmap, x: i32, y: i32, color: Color) {
        self.draw_mask_alpha(mask, x, y, color, 255);
    }

    pub fn draw_mask_alpha(&mut self, mask: &GlyphBitmap, x: i32, y: i32, color: Color, alpha: u8) {
        self.blend_coverage_u8(&mask.coverage, mask.width, mask.height, x, y, color, alpha, None);
    }
}

impl Canvas {
    /// Encode as PNG. Uses uncompressed ("stored") deflate blocks: large
    /// files, but no compressor needed. Handy for screenshot tests.
    pub fn to_png(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity((self.width * 3 + 1) * self.height);
        for row in self.pixels.chunks(self.width.max(1)) {
            raw.push(0); // filter: none
            for &p in row {
                raw.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
            }
        }

        let mut zlib = vec![0x78, 0x01];
        let mut blocks = raw.chunks(65535).peekable();
        if blocks.peek().is_none() {
            zlib.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        }
        while let Some(block) = blocks.next() {
            let len = block.len() as u16;
            zlib.push(u8::from(blocks.peek().is_none()));
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(block);
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&(self.width as u32).to_be_bytes());
        ihdr.extend_from_slice(&(self.height as u32).to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in [(b"IHDR", &ihdr[..]), (b"IDAT", &zlib[..]), (b"IEND", &[][..])] {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = png.len();
            png.extend_from_slice(kind);
            png.extend_from_slice(data);
            let crc = crc32(&png[start..]);
            png.extend_from_slice(&crc.to_be_bytes());
        }
        png
    }
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A loaded font and its rasterised glyphs, shared by every renderer that
/// draws with it (as its own font or as a fallback).
pub(crate) struct Face {
    pub(crate) font: Font,
    /// Keyed by (glyph, size bits, quarter-pixel x offset).
    glyphs: Mutex<GlyphCache>,
    /// Colour glyphs (emoji), keyed by (glyph, size bits, text colour);
    /// `None` for glyphs drawn from their outline.
    color_glyphs: Mutex<ColorGlyphCache>,
}

type ColorGlyphCache = HashMap<(u16, u32, Color), Option<Arc<ColorGlyph>>>;

impl Face {
    pub(crate) fn new(font: Font) -> Self {
        Face { font, glyphs: Mutex::new(GlyphCache::default()), color_glyphs: Mutex::new(HashMap::new()) }
    }

    /// The colour image of `glyph`, if the font has one.
    fn color_glyph(&self, glyph: u16, size: f32, color: Color) -> Option<Arc<ColorGlyph>> {
        if !self.font.has_color_glyphs() {
            return None;
        }
        let mut cache = self.color_glyphs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.len() >= MAX_CACHED_GLYPHS {
            cache.clear();
        }
        let foreground = [(color >> 16) as u8, (color >> 8) as u8, color as u8, 255];
        cache
            .entry((glyph, size.to_bits(), color))
            .or_insert_with(|| self.font.rasterize_color(glyph, size, foreground).map(Arc::new))
            .clone()
    }
}

/// One glyph of a shaped piece of text.
struct RunGlyph {
    /// 0 for the renderer's own font, otherwise 1 + index into its fallback faces.
    face: u16,
    glyph: u16,
    x_advance: f32,
    x_offset: f32,
    y_offset: f32,
}

/// Shaped text: what both measuring and drawing work from.
struct Run {
    glyphs: Vec<RunGlyph>,
    width: f32,
}

/// Shaped runs kept per renderer before the cache is dropped and rebuilt.
const MAX_CACHED_RUNS: usize = 50_000;
const MAX_CACHED_GLYPHS: usize = 20_000;

/// Draws text with one font, shaping it (kerning, ligatures, combining
/// marks), borrowing glyphs from other fonts for characters the font lacks,
/// and caching shaped runs and rasterised glyphs.
pub struct TextRenderer {
    face: Arc<Face>,
    fallback: Option<fonts::Fallback>,
    /// Fonts that have stood in for missing characters so far.
    fallback_faces: Vec<Arc<Face>>,
    /// Which face draws a character missing from the font (as in [`RunGlyph::face`]).
    fallback_for: HashMap<char, u16>,
    glyph_ids: HashMap<char, u16>,
    /// Shaped text by size bits and whether it is a right-to-left run in
    /// display order, then by the text itself.
    runs: HashMap<(u32, bool), HashMap<Box<str>, Arc<Run>>>,
    run_count: usize,
}

impl TextRenderer {
    /// A renderer for one font, without fallback to other fonts.
    pub fn new(font: Font) -> Self {
        Self::build(Arc::new(Face::new(font)), None)
    }

    pub(crate) fn with_fallback(face: Arc<Face>, fallback: fonts::Fallback) -> Self {
        Self::build(face, Some(fallback))
    }

    fn build(face: Arc<Face>, fallback: Option<fonts::Fallback>) -> Self {
        TextRenderer {
            face,
            fallback,
            fallback_faces: Vec::new(),
            fallback_for: HashMap::new(),
            glyph_ids: HashMap::new(),
            runs: HashMap::new(),
            run_count: 0,
        }
    }

    pub fn font(&self) -> &Font {
        &self.face.font
    }

    fn glyph(&mut self, c: char) -> u16 {
        let font = &self.face.font;
        *self.glyph_ids.entry(c).or_insert_with(|| font.glyph_index(c))
    }

    /// The advance of a single character, without kerning against its neighbours.
    pub fn advance(&mut self, c: char, size: f32) -> f32 {
        let g = self.glyph(c);
        if g != 0 {
            return self.face.font.advance(g, size);
        }
        // Missing from the font: whatever shaping makes of it (a fallback
        // font's glyph, a space, nothing at all, or the missing-glyph box).
        self.measure(c.encode_utf8(&mut [0; 4]), size)
    }

    /// The width `text` is drawn with.
    pub fn measure(&mut self, text: &str, size: f32) -> f32 {
        if let Some(w) = self.face.font.measure_simple_width(text, size) {
            return w;
        }
        self.shape(text, size, false).width
    }

    /// The face (as in [`RunGlyph::face`]) that draws `c`, given the face of
    /// the text before it.
    fn face_for(&mut self, c: char, current: u16) -> u16 {
        let has = |this: &Self, face: u16| match face {
            0 => this.face.font.has_glyph(c),
            n => this.fallback_faces[n as usize - 1].font.has_glyph(c),
        };
        // Invisible characters never force a font switch, and combining marks
        // stay with their base when its font has them. Spaces stay with the
        // primary font when it has them (matching word-by-word layout, and
        // avoiding a huge em-wide space from an emoji fallback font after an
        // emoji).
        let combining = matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF);
        if (c.is_whitespace() && !has(self, 0)) || c.is_control() || slop_font::is_default_ignorable(c) || (combining && has(self, current)) {
            return current;
        }
        if self.glyph(c) != 0 {
            return 0;
        }
        if let Some(&face) = self.fallback_for.get(&c) {
            return face;
        }
        let found = self.fallback.as_ref().and_then(|f| f.find(c));
        let face = match found {
            Some(found) => match self.fallback_faces.iter().position(|f| Arc::ptr_eq(f, &found)) {
                Some(i) => i as u16 + 1,
                None if self.fallback_faces.len() < u16::MAX as usize - 1 => {
                    self.fallback_faces.push(found);
                    self.fallback_faces.len() as u16
                }
                None => 0,
            },
            None => 0,
        };
        self.fallback_for.insert(c, face);
        face
    }

    /// Shape `text`. With `display`, the text is in display order as
    /// layout's display list holds it: a right-to-left run (one with
    /// right-to-left letters) has its characters reversed, and is turned
    /// back into reading order to be shaped (Arabic letters join by their
    /// neighbours in reading order), then drawn reversed again.
    fn shape(&mut self, text: &str, size: f32, display: bool) -> Arc<Run> {
        let rtl = display && text.chars().any(is_rtl_letter);
        let key = (size.to_bits(), rtl);
        if let Some(run) = self.runs.get(&key).and_then(|runs| runs.get(text)) {
            return run.clone();
        }
        let shown = text;
        let reading;
        let text = if rtl {
            reading = reading_order(text);
            reading.as_str()
        } else {
            text
        };

        // Split the text into stretches drawn by one font each.
        let mut pieces: Vec<(u16, usize)> = Vec::new();
        let mut current = 0;
        for (i, c) in text.char_indices() {
            let face = self.face_for(c, current);
            if pieces.last().is_none_or(|&(last, _)| last != face) {
                pieces.push((face, i));
            }
            current = face;
        }
        let mut run = Run { glyphs: Vec::with_capacity(text.len()), width: 0.0 };
        // Right to left, each stretch's glyphs come back in display order,
        // and the stretches are laid out last to first.
        let mut stretches: Vec<Vec<RunGlyph>> = Vec::new();
        for (n, &(face, start)) in pieces.iter().enumerate() {
            let end = pieces.get(n + 1).map_or(text.len(), |&(_, next)| next);
            let font = if face == 0 { &self.face.font } else { &self.fallback_faces[face as usize - 1].font };
            // Spaces are shaped on their own: no kerning reaches across one,
            // so a run is as wide as layout, which measures word by word,
            // says it is.
            let piece = &text[start..end];
            let mut from = 0;
            let bounds = piece.char_indices().filter(|&(_, c)| c == ' ').flat_map(|(i, _)| [i, i + 1]).chain([piece.len()]);
            for to in bounds {
                if to <= from {
                    continue;
                }
                let shaped = if rtl { font.shape_rtl(&piece[from..to], size) } else { font.shape(&piece[from..to], size) };
                let glyphs = shaped.into_iter().map(|g| RunGlyph {
                    face,
                    glyph: g.glyph,
                    x_advance: g.x_advance,
                    x_offset: g.x_offset,
                    y_offset: g.y_offset,
                });
                if rtl {
                    stretches.push(glyphs.collect());
                } else {
                    run.glyphs.extend(glyphs);
                }
                from = to;
            }
        }
        for stretch in stretches.into_iter().rev() {
            run.glyphs.extend(stretch);
        }
        run.width = run.glyphs.iter().map(|g| g.x_advance).sum();

        if self.run_count >= MAX_CACHED_RUNS {
            self.runs.clear();
            self.run_count = 0;
        }
        let run = Arc::new(run);
        self.runs.entry(key).or_default().insert(shown.into(), run.clone());
        self.run_count += 1;
        run
    }

    /// Draw `text` with its baseline at `baseline`; returns the advance.
    pub fn draw(&mut self, canvas: &mut Canvas, text: &str, x: f32, baseline: f32, size: f32, color: Color) -> f32 {
        self.draw_clipped(canvas, text, x, baseline, size, color, f32::INFINITY)
    }

    /// Like [`draw`](Self::draw) but stops before glyphs that would pass `max_x`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_clipped(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: f32,
        baseline: f32,
        size: f32,
        color: Color,
        max_x: f32,
    ) -> f32 {
        self.draw_full(canvas, text, x, baseline, size, color, 255, max_x, false)
    }

    /// Draw at `alpha` (0–255), for CSS `opacity`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_alpha(&mut self, canvas: &mut Canvas, text: &str, x: f32, baseline: f32, size: f32, color: Color, alpha: u8) -> f32 {
        self.draw_full(canvas, text, x, baseline, size, color, alpha, f32::INFINITY, false)
    }

    /// Like [`draw_alpha`](Self::draw_alpha) for text in display order, as
    /// layout's display list holds it: a right-to-left run comes reversed,
    /// and is shaped in reading order (so Arabic letters join).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_display(&mut self, canvas: &mut Canvas, text: &str, x: f32, baseline: f32, size: f32, color: Color, alpha: u8) -> f32 {
        self.draw_full(canvas, text, x, baseline, size, color, alpha, f32::INFINITY, true)
    }

    /// Shape `text` and visit every rasterised glyph in paint order (including
    /// fallback faces, quarter-pixel x phases and colour emoji). Used by GPU
    /// renderers (`slop_gpu`) so text layout and rasterisation stay 100%
    /// identical to CPU [`Canvas`].
    #[allow(clippy::too_many_arguments)]
    pub fn for_each_glyph<F>(&mut self, text: &str, x: f32, baseline: f32, size: f32, color: Color, max_x: f32, emit: F) -> f32
    where
        F: FnMut(PlacedGlyph<'_>),
    {
        self.for_each_glyph_in(text, false, x, baseline, size, color, max_x, emit)
    }

    /// Like [`for_each_glyph`](Self::for_each_glyph) for text in display
    /// order (see [`draw_display`](Self::draw_display)).
    #[allow(clippy::too_many_arguments)]
    pub fn for_each_display_glyph<F>(&mut self, text: &str, x: f32, baseline: f32, size: f32, color: Color, max_x: f32, emit: F) -> f32
    where
        F: FnMut(PlacedGlyph<'_>),
    {
        self.for_each_glyph_in(text, true, x, baseline, size, color, max_x, emit)
    }

    #[allow(clippy::too_many_arguments)]
    fn for_each_glyph_in<F>(
        &mut self,
        text: &str,
        display: bool,
        x: f32,
        baseline: f32,
        size: f32,
        color: Color,
        max_x: f32,
        mut emit: F,
    ) -> f32
    where
        F: FnMut(PlacedGlyph<'_>),
    {
        let run = self.shape(text, size, display);
        let mut pen = x;
        let base = baseline.round() as i32;
        let size_bits = size.to_bits();
        for g in &run.glyphs {
            if pen + g.x_advance > max_x {
                break;
            }
            let face = if g.face == 0 { &self.face } else { &self.fallback_faces[g.face as usize - 1] };
            let face_id = Arc::as_ptr(face) as usize;
            let glyph_x = pen + g.x_offset;
            if let Some(image) = face.color_glyph(g.glyph, size, color) {
                let top = base - image.top - g.y_offset.round() as i32;
                emit(PlacedGlyph {
                    face_id,
                    glyph: g.glyph,
                    size_bits,
                    quarter: 0,
                    x: glyph_x.round() as i32 + image.left,
                    y: top,
                    kind: PlacedGlyphKind::Color(&image),
                });
                pen += g.x_advance;
                continue;
            }
            let whole = glyph_x.floor();
            let quarter = (((glyph_x - whole) * 4.0) as u8).min(3);
            let mut cache = face.glyphs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.len() >= MAX_CACHED_GLYPHS {
                cache.clear();
            }
            let bitmap = cache
                .entry((g.glyph, size_bits, quarter))
                .or_insert_with(|| face.font.rasterize(g.glyph, size, quarter as f32 * 0.25));
            if bitmap.width > 0 {
                let top = base - bitmap.top - g.y_offset.round() as i32;
                emit(PlacedGlyph {
                    face_id,
                    glyph: g.glyph,
                    size_bits,
                    quarter,
                    x: whole as i32 + bitmap.left,
                    y: top,
                    kind: PlacedGlyphKind::Mask(bitmap),
                });
            }
            pen += g.x_advance;
        }
        pen - x
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_full(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: f32,
        baseline: f32,
        size: f32,
        color: Color,
        alpha: u8,
        max_x: f32,
        display: bool,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let base = baseline.round() as i32;
        let size_bits = size.to_bits();
        let (cx0, _, cw, ch) = canvas.clip();
        let can_draw = alpha > 0 && cw > 0 && ch > 0;
        let clip_left = cx0 as f32 - size * 2.0;
        let clip_right = (cx0 + cw) as f32 + size * 2.0;

        // Zero-allocation fast path for simple LTR runs (ASCII, Latin-1, common
        // punctuation) without color glyphs: skips `self.shape()` / `Arc<Run>`
        // allocation and locks `self.face.glyphs` once for the entire line.
        if !self.face.font.has_color_glyphs() {
            let mut pen = x;
            let mut cache = self.face.glyphs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let font = &self.face.font;
            let fast = font.for_each_simple_glyph(text, size, |glyph, adv| {
                if pen + adv > max_x {
                    return false;
                }
                if can_draw && pen + adv >= clip_left && pen <= clip_right {
                    let whole = pen.floor();
                    let quarter = (((pen - whole) * 4.0) as u8).min(3);
                    if cache.len() >= MAX_CACHED_GLYPHS {
                        cache.clear();
                    }
                    let bitmap = cache
                        .entry((glyph, size_bits, quarter))
                        .or_insert_with(|| font.rasterize(glyph, size, quarter as f32 * 0.25));
                    if bitmap.width > 0 {
                        let top = base - bitmap.top;
                        canvas.draw_mask_alpha(bitmap, whole as i32 + bitmap.left, top, color, alpha);
                    }
                }
                pen += adv;
                true
            });
            if fast.is_some() {
                return pen - x;
            }
        }

        let run = self.shape(text, size, display);
        let mut pen = x;
        let primary_has_color = self.face.font.has_color_glyphs();
        let mut primary_cache = None;
        for g in &run.glyphs {
            if pen + g.x_advance > max_x {
                break;
            }
            if !can_draw {
                pen += g.x_advance;
                continue;
            }
            let glyph_x = pen + g.x_offset;
            if glyph_x + g.x_advance < clip_left || glyph_x > clip_right {
                pen += g.x_advance;
                continue;
            }
            if g.face == 0 && !primary_has_color {
                let cache = primary_cache.get_or_insert_with(|| {
                    self.face.glyphs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                });
                let whole = glyph_x.floor();
                let quarter = (((glyph_x - whole) * 4.0) as u8).min(3);
                if cache.len() >= MAX_CACHED_GLYPHS {
                    cache.clear();
                }
                let bitmap = cache
                    .entry((g.glyph, size_bits, quarter))
                    .or_insert_with(|| self.face.font.rasterize(g.glyph, size, quarter as f32 * 0.25));
                if bitmap.width > 0 {
                    let top = base - bitmap.top - g.y_offset.round() as i32;
                    canvas.draw_mask_alpha(bitmap, whole as i32 + bitmap.left, top, color, alpha);
                }
                pen += g.x_advance;
                continue;
            }
            primary_cache = None;
            let face = if g.face == 0 { &self.face } else { &self.fallback_faces[g.face as usize - 1] };
            if let Some(image) = face.color_glyph(g.glyph, size, color) {
                let top = base - image.top - g.y_offset.round() as i32;
                canvas.draw_rgba(&image.rgba, image.width, image.height, glyph_x.round() as i32 + image.left, top, alpha);
                pen += g.x_advance;
                continue;
            }
            let whole = glyph_x.floor();
            let quarter = (((glyph_x - whole) * 4.0) as u8).min(3);
            let mut cache = face.glyphs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.len() >= MAX_CACHED_GLYPHS {
                cache.clear();
            }
            let bitmap = cache
                .entry((g.glyph, size_bits, quarter))
                .or_insert_with(|| face.font.rasterize(g.glyph, size, quarter as f32 * 0.25));
            if bitmap.width > 0 {
                let top = base - bitmap.top - g.y_offset.round() as i32;
                canvas.draw_mask_alpha(bitmap, whole as i32 + bitmap.left, top, color, alpha);
            }
            pen += g.x_advance;
        }
        pen - x
    }
}

/// Whether `c` is a right-to-left letter (bidi class R or AL, leaving out
/// Arabic digits and marks): text in display order that holds one is a
/// reversed right-to-left run.
fn is_rtl_letter(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFE | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF)
        && c.is_alphabetic()
        && !is_bidi_nsm(c)
}

/// Characters of bidi class NSM, and the joiners and variation selectors
/// that stay with the character before them when layout reverses a
/// right-to-left run. This must match `reverse_rtl` in `slop_layout::bidi`,
/// so that reversing again gives the reading order back.
fn is_bidi_nsm(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1
            | 0x05C2
            | 0x05C4
            | 0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7
            | 0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x07FD
            | 0x0816..=0x082D
            | 0x0859..=0x085B
            | 0x0898..=0x089F
            | 0x08CA..=0x08E1
            | 0x08E3..=0x08FF
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFB1E
            | 0x200C
            | 0x200D
    )
}

/// A right-to-left run in display order back in reading order: the
/// characters reversed, each base keeping the marks after it. (Mirrored
/// brackets stay mirrored: they are drawn as they are.)
fn reading_order(text: &str) -> String {
    let mut clusters: Vec<&str> = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if i > 0 && !is_bidi_nsm(c) {
            clusters.push(&text[start..i]);
            start = i;
        }
    }
    clusters.push(&text[start..]);
    clusters.into_iter().rev().collect()
}

/// One rasterised glyph emitted by [`TextRenderer::for_each_glyph`].
pub struct PlacedGlyph<'a> {
    pub face_id: usize,
    pub glyph: u16,
    pub size_bits: u32,
    pub quarter: u8,
    pub x: i32,
    pub y: i32,
    pub kind: PlacedGlyphKind<'a>,
}

pub enum PlacedGlyphKind<'a> {
    Mask(&'a GlyphBitmap),
    Color(&'a ColorGlyph),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontKind {
    Regular,
    Bold,
    Monospace,
}

/// Read the raw TrueType bytes of a system font from disk.
fn read_system_font_bytes(kind: FontKind) -> Option<Vec<u8>> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let win = |name: &str| format!("{windir}\\Fonts\\{name}");
    let candidates: Vec<String> = match kind {
        FontKind::Regular => vec![
            win("segoeui.ttf"),
            win("arial.ttf"),
            "/System/Library/Fonts/Supplemental/Arial.ttf".into(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".into(),
            "/usr/share/fonts/TTF/DejaVuSans.ttf".into(),
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf".into(),
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf".into(),
        ],
        FontKind::Bold => vec![
            win("segoeuib.ttf"),
            win("arialbd.ttf"),
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf".into(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf".into(),
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf".into(),
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf".into(),
            "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf".into(),
        ],
        FontKind::Monospace => vec![
            win("consola.ttf"),
            win("cour.ttf"),
            "/System/Library/Fonts/Supplemental/Courier New.ttf".into(),
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf".into(),
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf".into(),
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf".into(),
            "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf".into(),
        ],
    };
    candidates.iter().find_map(|path| std::fs::read(path).ok())
}

fn cached_system_font_bytes() -> &'static [Option<Vec<u8>>; 3] {
    static BYTES: std::sync::OnceLock<[Option<Vec<u8>>; 3]> = std::sync::OnceLock::new();
    BYTES.get_or_init(|| {
        [
            read_system_font_bytes(FontKind::Regular),
            read_system_font_bytes(FontKind::Bold),
            read_system_font_bytes(FontKind::Monospace),
        ]
    })
}

/// Preload the core Regular/Bold/Monospace system font bytes into memory
/// before an OS sandbox locks down direct filesystem opens.
pub fn preload_system_fonts() {
    let _ = cached_system_font_bytes();
}

/// Find a TrueType font installed on this system.
pub fn load_system_font(kind: FontKind) -> Option<Font> {
    let idx = match kind {
        FontKind::Regular => 0,
        FontKind::Bold => 1,
        FontKind::Monospace => 2,
    };
    let bytes = cached_system_font_bytes()[idx].as_ref()?;
    Font::from_bytes(bytes.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_coverage_u8_chunked_fast_paths_match_scalar_blend_over() {
        let w = 23usize;
        let h = 5usize;
        let mut cov = vec![0u8; w * h];
        // Mix of 8-byte zero runs, full-255 runs, partial coverage, and tail bytes.
        for y in 0..h {
            for x in 0..w {
                cov[y * w + x] = match (x, y) {
                    (0..=7, 0) => 0,
                    (8..=15, 0) => 255,
                    (16..=22, 0) => ((x * 37) % 256) as u8,
                    _ => ((x * 29 + y * 53) % 256) as u8,
                };
            }
        }
        for (color, alpha) in [(rgb(0, 0, 0), 153), (rgb(0, 0, 0), 255), (rgb(40, 120, 220), 180), (rgb(40, 120, 220), 255)] {
            let mut got = Canvas::new(w, h);
            let mut expected = Canvas::new(w, h);
            for (i, p) in got.pixels.iter_mut().enumerate() {
                // Mix opaque pixels and translucent top-byte pixels.
                *p = if i % 7 == 0 { 0x8020_4060 } else { rgb((i * 11) as u8, (i * 19) as u8, (i * 23) as u8) };
            }
            expected.pixels.copy_from_slice(&got.pixels);

            got.blend_coverage_u8(&cov, w, h, 0, 0, color, alpha, None);

            let (sr, sg, sb) = ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff);
            for (&c, dst) in cov.iter().zip(expected.pixels.iter_mut()) {
                if c == 0 {
                    continue;
                }
                let a = if alpha == 255 { c as u32 } else { div255(c as u32 * alpha as u32) };
                if a == 0 {
                    continue;
                }
                *dst = if a == 255 { color } else { blend_over(*dst, sr, sg, sb, a) };
            }
            assert_eq!(got.pixels, expected.pixels, "mismatch for color={color:#08x} alpha={alpha}");
        }
    }

    #[test]
    fn simple_draw_fast_path_matches_shaped_draw() {
        let Some(font) = load_system_font(FontKind::Regular) else {
            return;
        };
        let samples = [
            "Hello, world! 0123456789",
            "AVATAR To Way Va Ty Wo",
            "Section 12 · Item 34 — checking sticky scroll smoothness",
            "Café naïve résumé — “smart quotes” … €19.99",
            "A   B  C",
        ];
        for text in samples {
            for alpha in [255u8, 170u8, 64u8] {
                for max_x in [f32::INFINITY, 140.0f32] {
                    let mut fast_tr = TextRenderer::new(font.clone());
                    let mut ref_tr = TextRenderer::new(font.clone());
                    let mut got = Canvas::new(420, 48);
                    let mut expected = Canvas::new(420, 48);
                    got.clear(rgb(20, 24, 32));
                    expected.clear(rgb(20, 24, 32));

                    let got_adv = fast_tr.draw_full(&mut got, text, 6.25, 30.0, 15.0, rgb(230, 237, 243), alpha, max_x, true);

                    // Reference: draw directly from `self.shape()` without the simple fast path.
                    let run = ref_tr.shape(text, 15.0, true);
                    let mut pen = 6.25f32;
                    let base = 30.0f32.round() as i32;
                    for g in &run.glyphs {
                        if pen + g.x_advance > max_x {
                            break;
                        }
                        let glyph_x = pen + g.x_offset;
                        let whole = glyph_x.floor();
                        let quarter = (((glyph_x - whole) * 4.0) as u8).min(3);
                        let bitmap = ref_tr.face.font.rasterize(g.glyph, 15.0, quarter as f32 * 0.25);
                        if bitmap.width > 0 {
                            let top = base - bitmap.top - g.y_offset.round() as i32;
                            expected.draw_mask_alpha(&bitmap, whole as i32 + bitmap.left, top, rgb(230, 237, 243), alpha);
                        }
                        pen += g.x_advance;
                    }
                    let exp_adv = pen - 6.25;
                    assert!((got_adv - exp_adv).abs() < 1e-4, "advance mismatch for {text:?}: got={got_adv} exp={exp_adv}");
                    assert_eq!(got.pixels, expected.pixels, "pixel mismatch for {text:?} alpha={alpha} max_x={max_x}");
                }
            }
        }
    }

    #[test]
    fn draw_yuv420_and_nv12_scaled_match_rgba_reference_bit_for_bit() {
        let (sw, sh) = (35usize, 23usize);
        let y_stride = sw + 5;
        let cw = (sw + 1) >> 1;
        let ch = (sh + 1) >> 1;
        let uv_stride = cw + 3;
        let nv12_uv_stride = cw * 2 + 4;

        let mut y_plane = vec![16u8; sh * y_stride];
        let mut u_plane = vec![128u8; ch * uv_stride];
        let mut v_plane = vec![128u8; ch * uv_stride];
        let mut nv12_uv = vec![128u8; ch * nv12_uv_stride];
        for r in 0..sh {
            for c in 0..sw {
                y_plane[r * y_stride + c] = ((r * 7 + c * 11 + 16) % 220 + 16) as u8;
            }
        }
        for r in 0..ch {
            for c in 0..cw {
                let u = ((r * 13 + c * 17 + 40) % 200 + 28) as u8;
                let v = ((r * 19 + c * 5 + 70) % 200 + 28) as u8;
                u_plane[r * uv_stride + c] = u;
                v_plane[r * uv_stride + c] = v;
                nv12_uv[r * nv12_uv_stride + c * 2] = u;
                nv12_uv[r * nv12_uv_stride + c * 2 + 1] = v;
            }
        }

        let make_ref_rgba = |dw: usize, dh: usize| -> Vec<u8> {
            let mut rgba = vec![255u8; dw * dh * 4];
            if dw == sw && dh == sh {
                for r in 0..sh {
                    for c in 0..sw {
                        let y = (i32::from(y_plane[r * y_stride + c]) - 16) * 298;
                        let u = i32::from(u_plane[(r >> 1) * uv_stride + (c >> 1)]) - 128;
                        let v = i32::from(v_plane[(r >> 1) * uv_stride + (c >> 1)]) - 128;
                        let o = (r * dw + c) * 4;
                        rgba[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                        rgba[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                        rgba[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                    }
                }
            } else {
                for dy in 0..dh {
                    let fy = ((dy as u64 * sh as u64 * 256) / dh as u64).min(((sh - 1) as u64) * 256) as usize;
                    let sy0 = fy >> 8;
                    let sy1 = (sy0 + 1).min(sh - 1);
                    let yf = (fy & 0xff) as i32;
                    for dx in 0..dw {
                        let fx = ((dx as u64 * sw as u64 * 256) / dw as u64).min(((sw - 1) as u64) * 256) as usize;
                        let sx0 = fx >> 8;
                        let sx1 = (sx0 + 1).min(sw - 1);
                        let xf = (fx & 0xff) as i32;
                        let y00 = i32::from(y_plane[sy0 * y_stride + sx0]);
                        let y01 = i32::from(y_plane[sy0 * y_stride + sx1]);
                        let y10 = i32::from(y_plane[sy1 * y_stride + sx0]);
                        let y11 = i32::from(y_plane[sy1 * y_stride + sx1]);
                        let top = (y00 << 8) + (y01 - y00) * xf;
                        let bot = (y10 << 8) + (y11 - y10) * xf;
                        let ys = (top + (((bot - top) * yf) >> 8) + 128) >> 8;
                        let y = (ys - 16) * 298;
                        let u = i32::from(u_plane[(sy0 >> 1) * uv_stride + (sx0 >> 1)]) - 128;
                        let v = i32::from(v_plane[(sy0 >> 1) * uv_stride + (sx0 >> 1)]) - 128;
                        let o = (dy * dw + dx) * 4;
                        rgba[o] = ((y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                        rgba[o + 1] = ((y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                        rgba[o + 2] = ((y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                    }
                }
            }
            rgba
        };

        for (full_w, full_h) in [(sw, sh), (60, 40), (19, 13)] {
            let ref_rgba = make_ref_rgba(full_w, full_h);
            for alpha in [255u8, 180u8] {
                for clip in [None, Some((7, 5, 29, 19))] {
                    let mut c_ref = Canvas::new(80, 60);
                    let mut c_yuv = Canvas::new(80, 60);
                    let mut c_nv12 = Canvas::new(80, 60);
                    for c in [&mut c_ref, &mut c_yuv, &mut c_nv12] {
                        c.clear(rgb(17, 33, 55));
                        c.set_clip(clip);
                    }
                    // Crop inside full rect to exercise odd/even sx_start offsets.
                    let (fx, fy) = (4i32, 3i32);
                    let (dx, dy, dw, dh) = (7i32, 5i32, full_w.saturating_sub(5), full_h.saturating_sub(4));
                    let cx = (dx - fx) as usize;
                    let cy = (dy - fy) as usize;
                    let mut cropped = vec![0u8; dw * dh * 4];
                    for r in 0..dh {
                        let s = ((cy + r) * full_w + cx) * 4;
                        cropped[r * dw * 4..(r + 1) * dw * 4].copy_from_slice(&ref_rgba[s..s + dw * 4]);
                    }
                    c_ref.draw_rgba(&cropped, dw, dh, dx, dy, alpha);
                    c_yuv.draw_yuv420_scaled(
                        &y_plane, y_stride, &u_plane, &v_plane, uv_stride,
                        sw, sh, fx, fy, full_w, full_h, dx, dy, dw, dh, alpha,
                    );
                    c_nv12.draw_nv12_scaled(
                        &y_plane, y_stride, &nv12_uv, nv12_uv_stride,
                        sw, sh, fx, fy, full_w, full_h, dx, dy, dw, dh, alpha,
                    );
                    assert_eq!(c_yuv.pixels, c_ref.pixels, "yuv420 mismatch {full_w}x{full_h} alpha={alpha} clip={clip:?}");
                    assert_eq!(c_nv12.pixels, c_ref.pixels, "nv12 mismatch {full_w}x{full_h} alpha={alpha} clip={clip:?}");
                }
            }
        }
    }
}
