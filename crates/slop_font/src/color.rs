//! Colour glyphs: layered `COLR` (version 0 and version 1 paint graphs)
//! glyphs painted with `CPAL` palette colours, and the embedded PNG bitmaps
//! of `CBDT`/`CBLC` (Google's colour emoji) and `sbix` (Apple's). Bitmaps
//! are scaled from the nearest strike to the size asked for.

use std::f32::consts::PI;

use crate::{Font, Point, Segment, Transform, raster, rd_i16, rd_u16, rd_u24, rd_u32, var};

/// A colour glyph image: straight-alpha RGBA, `width * height * 4` bytes.
/// Draw it with its top-left corner at `(pen_x + left, baseline_y - top)`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColorGlyph {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub rgba: Vec<u8>,
}

/// Where a font keeps its colour glyphs.
#[derive(Clone, Copy, Default)]
pub(crate) struct ColorTables {
    colr: Option<usize>,
    cpal: Option<usize>,
    cblc: Option<usize>,
    cbdt: Option<usize>,
    sbix: Option<usize>,
}

impl ColorTables {
    pub(crate) fn new(table: impl Fn(&'static str) -> Option<usize>) -> ColorTables {
        ColorTables {
            colr: table("COLR"),
            cpal: table("CPAL"),
            cblc: table("CBLC"),
            cbdt: table("CBDT"),
            sbix: table("sbix"),
        }
    }

    fn any(&self) -> bool {
        (self.colr.is_some() && self.cpal.is_some()) || (self.cblc.is_some() && self.cbdt.is_some()) || self.sbix.is_some()
    }
}

/// The largest bitmap edge we decode or produce.
const MAX_EDGE: u32 = 1024;

impl Font {
    /// Whether the font has colour glyphs (`COLR`/`CPAL`, `CBDT` or `sbix`).
    pub fn has_color_glyphs(&self) -> bool {
        self.color.any()
    }

    /// The colour image of `glyph` at `px_size`, or `None` if the glyph has
    /// no colour version (draw its outline then). `foreground` is the text
    /// colour (RGBA), which `COLR` layers may ask for. Uses CPAL palette 0.
    pub fn rasterize_color(&self, glyph: u16, px_size: f32, foreground: [u8; 4]) -> Option<ColorGlyph> {
        self.rasterize_color_with_palette(glyph, px_size, foreground, 0)
    }

    /// Like [`rasterize_color`](Self::rasterize_color), selecting CPAL palette
    /// `palette_index` (falling back to palette 0 if out of range).
    pub fn rasterize_color_with_palette(
        &self,
        glyph: u16,
        px_size: f32,
        foreground: [u8; 4],
        palette_index: u16,
    ) -> Option<ColorGlyph> {
        if !(px_size > 0.0 && px_size <= MAX_EDGE as f32) {
            return None;
        }
        let d = &self.data[..];
        if let (Some(colr), Some(cpal)) = (self.color.colr, self.color.cpal) {
            if let Some(header) = ColrV1Header::parse(d, colr)
                && let Some(paint_off) = header.base_glyph_paint(d, glyph)
            {
                return Some(self.rasterize_colr_v1(d, &header, cpal, glyph, paint_off, px_size, foreground, palette_index));
            }
            if let Some(layers) = colr_layers(d, colr, glyph) {
                return Some(self.paint_layers(d, cpal, palette_index, &layers, px_size, foreground));
            }
        }
        let bitmap = match (self.color.cblc, self.color.cbdt) {
            (Some(cblc), Some(cbdt)) => cbdt_bitmap(d, cblc, cbdt, glyph, px_size),
            _ => None,
        };
        let bitmap = bitmap.or_else(|| sbix_bitmap(d, self.color.sbix?, glyph, self.num_glyphs, px_size))?;
        let image = slop_image::decode(bitmap.png).ok()?;
        if image.width == 0 || image.height == 0 || image.width > MAX_EDGE || image.height > MAX_EDGE {
            return None;
        }
        let (width, height, scale) = scaled_size(image.width, image.height, bitmap.ppem, px_size)?;
        Some(ColorGlyph {
            width,
            height,
            left: (bitmap.left as f32 * scale).round() as i32,
            top: (bitmap.top as f32 * scale).round() as i32,
            rgba: resample(&image.rgba, image.width as usize, image.height as usize, width, height),
        })
    }

    /// Paint `COLR` v0 layers (glyph, palette entry) over each other.
    fn paint_layers(
        &self,
        d: &[u8],
        cpal: usize,
        palette_index: u16,
        layers: &[(u16, u16)],
        px_size: f32,
        foreground: [u8; 4],
    ) -> ColorGlyph {
        let masks: Vec<_> = layers.iter().map(|&(g, _)| self.rasterize(g, px_size, 0.0)).collect();
        let left = masks.iter().filter(|m| m.width > 0).map(|m| m.left).min().unwrap_or(0);
        let top = masks.iter().filter(|m| m.width > 0).map(|m| m.top).max().unwrap_or(0);
        let right = masks.iter().filter(|m| m.width > 0).map(|m| m.left + m.width as i32).max().unwrap_or(0);
        let bottom = masks.iter().filter(|m| m.width > 0).map(|m| m.top - m.height as i32).min().unwrap_or(0);
        let (width, height) = ((right - left).max(0) as usize, (top - bottom).max(0) as usize);
        // Premultiplied while compositing.
        let mut acc = vec![[0f32; 4]; width * height];
        for (mask, &(_, entry)) in masks.iter().zip(layers) {
            let color = if entry == 0xFFFF {
                foreground
            } else {
                palette_color_in(d, cpal, palette_index, entry).unwrap_or(foreground)
            };
            let alpha = color[3] as f32 / 255.0;
            for y in 0..mask.height {
                let row = (top - mask.top) as usize + y;
                for x in 0..mask.width {
                    let a = mask.coverage[y * mask.width + x] as f32 / 255.0 * alpha;
                    if a == 0.0 {
                        continue;
                    }
                    let px = &mut acc[row * width + (mask.left - left) as usize + x];
                    for c in 0..3 {
                        px[c] = color[c] as f32 / 255.0 * a + px[c] * (1.0 - a);
                    }
                    px[3] = a + px[3] * (1.0 - a);
                }
            }
        }
        ColorGlyph { width, height, left, top, rgba: unpremultiply(&acc) }
    }
}

/// The size to draw a `width` x `height` bitmap (both above 0) of a strike
/// of `ppem` pixels per em at `px_size`, and the scale that takes it
/// there. The font gives `ppem`: 0 is refused, and a tiny one cannot blow
/// the output up past `MAX_EDGE`.
fn scaled_size(width: u32, height: u32, ppem: u16, px_size: f32) -> Option<(usize, usize, f32)> {
    if ppem == 0 {
        return None;
    }
    let scale = (px_size / ppem as f32).min(MAX_EDGE as f32 / width.max(height) as f32);
    let edge = |v: u32| ((v as f32 * scale).round() as usize).clamp(1, MAX_EDGE as usize);
    Some((edge(width), edge(height), scale))
}

fn unpremultiply(acc: &[[f32; 4]]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(acc.len() * 4);
    for px in acc {
        let a = px[3];
        for &v in &px[..3] {
            rgba.push(if a > 0.0 { (v / a * 255.0).round().clamp(0.0, 255.0) as u8 } else { 0 });
        }
        rgba.push((a * 255.0).round().clamp(0.0, 255.0) as u8);
    }
    rgba
}

/// Box-filter `src` (straight-alpha RGBA) to `dw` x `dh`, averaging in
/// premultiplied space so transparent pixels do not darken edges.
fn resample(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if (sw, sh) == (dw, dh) {
        return src.to_vec();
    }
    let mut acc = vec![[0f32; 4]; dw * dh];
    let (fx, fy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
    for (dy, row) in acc.chunks_mut(dw).enumerate() {
        let y0 = (dy as f32 * fy) as usize;
        let y1 = (((dy + 1) as f32 * fy).ceil() as usize).clamp(y0 + 1, sh);
        for (dx, px) in row.iter_mut().enumerate() {
            let x0 = (dx as f32 * fx) as usize;
            let x1 = (((dx + 1) as f32 * fx).ceil() as usize).clamp(x0 + 1, sw);
            let mut sum = [0f32; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let s = &src[(y * sw + x) * 4..(y * sw + x) * 4 + 4];
                    let a = s[3] as f32 / 255.0;
                    for c in 0..3 {
                        sum[c] += s[c] as f32 / 255.0 * a;
                    }
                    sum[3] += a;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as f32;
            *px = sum.map(|v| v / n);
        }
    }
    unpremultiply(&acc)
}

/// The layers of `glyph` in a `COLR` table (version 0 records, which
/// version 1 fonts keep for compatibility): (glyph, palette entry).
fn colr_layers(d: &[u8], t: usize, glyph: u16) -> Option<Vec<(u16, u16)>> {
    let count = rd_u16(d, t + 2)? as usize;
    let bases = t + rd_u32(d, t + 4)? as usize;
    let layers = t + rd_u32(d, t + 8)? as usize;
    let layer_count = rd_u16(d, t + 12)? as usize;
    let (mut lo, mut hi) = (0, count);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rec = bases + 6 * mid;
        let g = rd_u16(d, rec)?;
        if g < glyph {
            lo = mid + 1;
        } else if g > glyph {
            hi = mid;
        } else {
            let first = rd_u16(d, rec + 2)? as usize;
            let n = rd_u16(d, rec + 4)? as usize;
            if n == 0 || first + n > layer_count {
                return None;
            }
            return (first..first + n).map(|i| Some((rd_u16(d, layers + 4 * i)?, rd_u16(d, layers + 4 * i + 2)?))).collect();
        }
    }
    None
}

/// Entry `entry` of the first `CPAL` palette, as RGBA.
#[cfg(test)]
fn palette_color(d: &[u8], t: usize, entry: u16) -> Option<[u8; 4]> {
    palette_color_in(d, t, 0, entry)
}

/// Entry `entry` of `CPAL` palette `palette_index` (falling back to palette 0
/// if `palette_index >= numPalettes`), as RGBA.
fn palette_color_in(d: &[u8], t: usize, palette_index: u16, entry: u16) -> Option<[u8; 4]> {
    if entry >= rd_u16(d, t + 2)? {
        return None;
    }
    let num_palettes = rd_u16(d, t + 4)?;
    if num_palettes == 0 {
        return None;
    }
    let pal = if palette_index < num_palettes { palette_index } else { 0 };
    let records = t + rd_u32(d, t + 8)? as usize;
    let first = rd_u16(d, t + 12 + 2 * pal as usize)? as usize;
    let at = records + 4 * (first + entry as usize);
    let bgra = d.get(at..at + 4)?;
    Some([bgra[2], bgra[1], bgra[0], bgra[3]])
}

// ============================================================================
// COLR v1 paint graph parser and software rasterizer
// ============================================================================

const COLR_V1_MAX_DEPTH: u32 = 64;
const COLR_V1_MAX_OPS: u32 = 4096;

struct ColrV1Header {
    base_glyph_list: usize,
    layer_list: Option<usize>,
    clip_list: Option<usize>,
    var_idx_map: Option<usize>,
    var_store: Option<usize>,
}

impl ColrV1Header {
    fn parse(d: &[u8], colr: usize) -> Option<ColrV1Header> {
        if rd_u16(d, colr)? != 1 {
            return None;
        }
        let bgl_off = rd_u32(d, colr + 14)? as usize;
        if bgl_off == 0 {
            return None;
        }
        let opt = |off: u32| (off != 0).then_some(colr + off as usize);
        Some(ColrV1Header {
            base_glyph_list: colr + bgl_off,
            layer_list: opt(rd_u32(d, colr + 18)?),
            clip_list: opt(rd_u32(d, colr + 22)?),
            var_idx_map: opt(rd_u32(d, colr + 26)?),
            var_store: opt(rd_u32(d, colr + 30)?),
        })
    }

    fn base_glyph_paint(&self, d: &[u8], glyph: u16) -> Option<usize> {
        let bgl = self.base_glyph_list;
        let count = rd_u32(d, bgl)? as usize;
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let rec = bgl + 4 + 6 * mid;
            let g = rd_u16(d, rec)?;
            if g < glyph {
                lo = mid + 1;
            } else if g > glyph {
                hi = mid;
            } else {
                let paint_off = rd_u32(d, rec + 2)? as usize;
                return Some(bgl + paint_off);
            }
        }
        None
    }

    fn layer_paint(&self, d: &[u8], index: u32) -> Option<usize> {
        let ll = self.layer_list?;
        let count = rd_u32(d, ll)?;
        if index >= count {
            return None;
        }
        let off = rd_u32(d, ll + 4 + 4 * index as usize)? as usize;
        Some(ll + off)
    }

    fn var_delta(&self, d: &[u8], var_index_base: u32, offset: u32, coords: &[f32]) -> f32 {
        if coords.is_empty() || var_index_base == 0xFFFF_FFFF {
            return 0.0;
        }
        let Some(store) = self.var_store else { return 0.0 };
        let idx = var_index_base.wrapping_add(offset);
        let (outer, inner) = match self.var_idx_map {
            Some(map) => match var::delta_set_index(d, map, idx) {
                Some(pair) => pair,
                None => return 0.0,
            },
            None => ((idx >> 16) as u16, (idx & 0xFFFF) as u16),
        };
        var::item_delta(d, store, outer, inner, coords).unwrap_or(0.0)
    }

    /// Look up `ClipBox` (format 1 or 2) for `glyph` in `ClipList`, in font units.
    fn clip_box(&self, d: &[u8], glyph: u16, coords: &[f32]) -> Option<(f32, f32, f32, f32)> {
        let cl = self.clip_list?;
        if *d.get(cl)? != 1 {
            return None;
        }
        let count = rd_u32(d, cl + 1)? as usize;
        let (mut lo, mut hi) = (0, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let rec = cl + 5 + 7 * mid;
            let start = rd_u16(d, rec)?;
            let end = rd_u16(d, rec + 2)?;
            if glyph < start {
                hi = mid;
            } else if glyph > end {
                lo = mid + 1;
            } else {
                let cb = cl + rd_u24(d, rec + 4)? as usize;
                let format = *d.get(cb)?;
                let mut x_min = rd_i16(d, cb + 1)? as f32;
                let mut y_min = rd_i16(d, cb + 3)? as f32;
                let mut x_max = rd_i16(d, cb + 5)? as f32;
                let mut y_max = rd_i16(d, cb + 7)? as f32;
                match format {
                    1 => {}
                    2 => {
                        let vb = rd_u32(d, cb + 9)?;
                        x_min += self.var_delta(d, vb, 0, coords);
                        y_min += self.var_delta(d, vb, 1, coords);
                        x_max += self.var_delta(d, vb, 2, coords);
                        y_max += self.var_delta(d, vb, 3, coords);
                    }
                    _ => return None,
                }
                return Some((x_min, y_min, x_max, y_max));
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Extend {
    Pad,
    Repeat,
    Reflect,
}

#[derive(Clone, Copy)]
struct ColorStop {
    offset: f32,
    /// Premultiplied RGBA in `[0.0, 1.0]`.
    color: [f32; 4],
}

struct ColorLine {
    extend: Extend,
    stops: Vec<ColorStop>,
}

impl ColorLine {
    fn sample(&self, t: f32) -> [f32; 4] {
        if self.stops.is_empty() || !t.is_finite() {
            return [0.0; 4];
        }
        if self.stops.len() == 1 {
            return self.stops[0].color;
        }
        let t_min = self.stops[0].offset;
        let t_max = self.stops[self.stops.len() - 1].offset;
        let t_eff = if t_max > t_min {
            let u = (t - t_min) / (t_max - t_min);
            let u = match self.extend {
                Extend::Pad => u.clamp(0.0, 1.0),
                Extend::Repeat => u.rem_euclid(1.0),
                Extend::Reflect => {
                    let m = u.rem_euclid(2.0);
                    if m <= 1.0 { m } else { 2.0 - m }
                }
            };
            t_min + u * (t_max - t_min)
        } else {
            return if t < t_min { self.stops[0].color } else { self.stops[self.stops.len() - 1].color };
        };
        if t_eff <= t_min {
            return self.stops[0].color;
        }
        if t_eff >= t_max {
            return self.stops[self.stops.len() - 1].color;
        }
        for w in self.stops.windows(2) {
            let (a, b) = (w[0], w[1]);
            if t_eff >= a.offset && t_eff <= b.offset {
                let span = b.offset - a.offset;
                if span <= 1e-7 {
                    return b.color;
                }
                let f = (t_eff - a.offset) / span;
                return [
                    a.color[0] + (b.color[0] - a.color[0]) * f,
                    a.color[1] + (b.color[1] - a.color[1]) * f,
                    a.color[2] + (b.color[2] - a.color[2]) * f,
                    a.color[3] + (b.color[3] - a.color[3]) * f,
                ];
            }
        }
        self.stops[self.stops.len() - 1].color
    }
}

struct ColrV1Ctx<'a> {
    d: &'a [u8],
    header: &'a ColrV1Header,
    cpal: usize,
    palette_index: u16,
    foreground: [u8; 4],
    coords: &'a [f32],
    scale: f32,
    left: i32,
    top: i32,
    width: usize,
    height: usize,
}

impl<'a> ColrV1Ctx<'a> {
    fn resolve_color(&self, palette_entry: u16, alpha_f: f32) -> [f32; 4] {
        let rgba = if palette_entry == 0xFFFF {
            self.foreground
        } else {
            palette_color_in(self.d, self.cpal, self.palette_index, palette_entry).unwrap_or(self.foreground)
        };
        let a = (rgba[3] as f32 / 255.0 * alpha_f).clamp(0.0, 1.0);
        [
            rgba[0] as f32 / 255.0 * a,
            rgba[1] as f32 / 255.0 * a,
            rgba[2] as f32 / 255.0 * a,
            a,
        ]
    }

    fn parse_color_line(&self, off: usize, is_var: bool) -> Option<ColorLine> {
        let extend = match *self.d.get(off)? {
            0 => Extend::Pad,
            1 => Extend::Repeat,
            2 => Extend::Reflect,
            _ => return None,
        };
        let count = (rd_u16(self.d, off + 1)? as usize).min(1024);
        let stride = if is_var { 10 } else { 6 };
        let mut stops = Vec::with_capacity(count);
        for i in 0..count {
            let rec = off + 3 + i * stride;
            let mut stop_off = rd_i16(self.d, rec)? as f32 / 16384.0;
            let entry = rd_u16(self.d, rec + 2)?;
            let mut alpha = rd_i16(self.d, rec + 4)? as f32 / 16384.0;
            if is_var {
                let vb = rd_u32(self.d, rec + 6)?;
                stop_off += self.header.var_delta(self.d, vb, 0, self.coords) / 16384.0;
                alpha += self.header.var_delta(self.d, vb, 1, self.coords) / 16384.0;
            }
            stops.push(ColorStop { offset: stop_off, color: self.resolve_color(entry, alpha.clamp(0.0, 1.0)) });
        }
        stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        Some(ColorLine { extend, stops })
    }

    /// Parse transform paint formats 12..=31, returning `(child_paint_off, local_transform)`.
    fn parse_transform_paint(&self, paint: usize, format: u8) -> Option<(usize, Transform)> {
        let child = paint + rd_u24(self.d, paint + 1)? as usize;
        let f2dot14 = |o: usize| -> Option<f32> { Some(rd_i16(self.d, o)? as f32 / 16384.0) };
        let fixed = |o: usize| -> Option<f32> { Some(rd_u32(self.d, o)? as i32 as f32 / 65536.0) };
        let vd = |vb: u32, off: u32| self.header.var_delta(self.d, vb, off, self.coords);

        let m = match format {
            12 | 13 => {
                let tr = paint + rd_u24(self.d, paint + 4)? as usize;
                let mut a = fixed(tr)?;
                let mut b = fixed(tr + 4)?;
                let mut c = fixed(tr + 8)?;
                let mut d = fixed(tr + 12)?;
                let mut e = fixed(tr + 16)?;
                let mut f = fixed(tr + 20)?;
                if format == 13 {
                    let vb = rd_u32(self.d, tr + 24)?;
                    a += vd(vb, 0) / 65536.0;
                    b += vd(vb, 1) / 65536.0;
                    c += vd(vb, 2) / 65536.0;
                    d += vd(vb, 3) / 65536.0;
                    e += vd(vb, 4) / 65536.0;
                    f += vd(vb, 5) / 65536.0;
                }
                Transform { a, b, c, d, e, f }
            }
            14 | 15 => {
                let mut dx = rd_i16(self.d, paint + 4)? as f32;
                let mut dy = rd_i16(self.d, paint + 6)? as f32;
                if format == 15 {
                    let vb = rd_u32(self.d, paint + 8)?;
                    dx += vd(vb, 0);
                    dy += vd(vb, 1);
                }
                Transform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: dx, f: dy }
            }
            16 | 17 => {
                let mut sx = f2dot14(paint + 4)?;
                let mut sy = f2dot14(paint + 6)?;
                if format == 17 {
                    let vb = rd_u32(self.d, paint + 8)?;
                    sx += vd(vb, 0) / 16384.0;
                    sy += vd(vb, 1) / 16384.0;
                }
                Transform { a: sx, b: 0.0, c: 0.0, d: sy, e: 0.0, f: 0.0 }
            }
            18 | 19 => {
                let mut sx = f2dot14(paint + 4)?;
                let mut sy = f2dot14(paint + 6)?;
                let mut cx = rd_i16(self.d, paint + 8)? as f32;
                let mut cy = rd_i16(self.d, paint + 10)? as f32;
                if format == 19 {
                    let vb = rd_u32(self.d, paint + 12)?;
                    sx += vd(vb, 0) / 16384.0;
                    sy += vd(vb, 1) / 16384.0;
                    cx += vd(vb, 2);
                    cy += vd(vb, 3);
                }
                around_center(cx, cy, Transform { a: sx, b: 0.0, c: 0.0, d: sy, e: 0.0, f: 0.0 })
            }
            20 | 21 => {
                let mut s = f2dot14(paint + 4)?;
                if format == 21 {
                    let vb = rd_u32(self.d, paint + 6)?;
                    s += vd(vb, 0) / 16384.0;
                }
                Transform { a: s, b: 0.0, c: 0.0, d: s, e: 0.0, f: 0.0 }
            }
            22 | 23 => {
                let mut s = f2dot14(paint + 4)?;
                let mut cx = rd_i16(self.d, paint + 6)? as f32;
                let mut cy = rd_i16(self.d, paint + 8)? as f32;
                if format == 23 {
                    let vb = rd_u32(self.d, paint + 10)?;
                    s += vd(vb, 0) / 16384.0;
                    cx += vd(vb, 1);
                    cy += vd(vb, 2);
                }
                around_center(cx, cy, Transform { a: s, b: 0.0, c: 0.0, d: s, e: 0.0, f: 0.0 })
            }
            24 | 25 => {
                let mut angle = f2dot14(paint + 4)?;
                if format == 25 {
                    let vb = rd_u32(self.d, paint + 6)?;
                    angle += vd(vb, 0) / 16384.0;
                }
                let (sin, cos) = (angle * PI).sin_cos();
                Transform { a: cos, b: sin, c: -sin, d: cos, e: 0.0, f: 0.0 }
            }
            26 | 27 => {
                let mut angle = f2dot14(paint + 4)?;
                let mut cx = rd_i16(self.d, paint + 6)? as f32;
                let mut cy = rd_i16(self.d, paint + 8)? as f32;
                if format == 27 {
                    let vb = rd_u32(self.d, paint + 10)?;
                    angle += vd(vb, 0) / 16384.0;
                    cx += vd(vb, 1);
                    cy += vd(vb, 2);
                }
                let (sin, cos) = (angle * PI).sin_cos();
                around_center(cx, cy, Transform { a: cos, b: sin, c: -sin, d: cos, e: 0.0, f: 0.0 })
            }
            28 | 29 => {
                let mut x_skew = f2dot14(paint + 4)?;
                let mut y_skew = f2dot14(paint + 6)?;
                if format == 29 {
                    let vb = rd_u32(self.d, paint + 8)?;
                    x_skew += vd(vb, 0) / 16384.0;
                    y_skew += vd(vb, 1) / 16384.0;
                }
                Transform { a: 1.0, b: (y_skew * PI).tan(), c: -(x_skew * PI).tan(), d: 1.0, e: 0.0, f: 0.0 }
            }
            30 | 31 => {
                let mut x_skew = f2dot14(paint + 4)?;
                let mut y_skew = f2dot14(paint + 6)?;
                let mut cx = rd_i16(self.d, paint + 8)? as f32;
                let mut cy = rd_i16(self.d, paint + 10)? as f32;
                if format == 31 {
                    let vb = rd_u32(self.d, paint + 12)?;
                    x_skew += vd(vb, 0) / 16384.0;
                    y_skew += vd(vb, 1) / 16384.0;
                    cx += vd(vb, 2);
                    cy += vd(vb, 3);
                }
                around_center(
                    cx,
                    cy,
                    Transform { a: 1.0, b: (y_skew * PI).tan(), c: -(x_skew * PI).tan(), d: 1.0, e: 0.0, f: 0.0 },
                )
            }
            _ => return None,
        };
        Some((child, m))
    }
}

fn around_center(cx: f32, cy: f32, m: Transform) -> Transform {
    let to_origin = Transform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: -cx, f: -cy };
    let back = Transform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: cx, f: cy };
    back.then(&m.then(&to_origin))
}

fn src_over(dst: &mut [f32; 4], src: [f32; 4]) {
    let inv = 1.0 - src[3];
    for c in 0..4 {
        dst[c] = src[c] + dst[c] * inv;
    }
}

/// Composite premultiplied `s` (source) over `d` (backdrop) using OpenType
/// `COLR` v1 `CompositeMode`.
fn composite_pixel(mode: u8, s: [f32; 4], d: [f32; 4]) -> [f32; 4] {
    let sa = s[3].clamp(0.0, 1.0);
    let da = d[3].clamp(0.0, 1.0);
    match mode {
        0 => [0.0; 4],                                                              // Clear
        1 => s,                                                                     // Src
        2 => d,                                                                     // Dest
        3 => [s[0] + d[0] * (1.0 - sa), s[1] + d[1] * (1.0 - sa), s[2] + d[2] * (1.0 - sa), sa + da * (1.0 - sa)], // SrcOver
        4 => [d[0] + s[0] * (1.0 - da), d[1] + s[1] * (1.0 - da), d[2] + s[2] * (1.0 - da), da + sa * (1.0 - da)], // DestOver
        5 => [s[0] * da, s[1] * da, s[2] * da, sa * da],                            // SrcIn
        6 => [d[0] * sa, d[1] * sa, d[2] * sa, da * sa],                            // DestIn
        7 => [s[0] * (1.0 - da), s[1] * (1.0 - da), s[2] * (1.0 - da), sa * (1.0 - da)], // SrcOut
        8 => [d[0] * (1.0 - sa), d[1] * (1.0 - sa), d[2] * (1.0 - sa), da * (1.0 - sa)], // DestOut
        9 => [
            s[0] * da + d[0] * (1.0 - sa),
            s[1] * da + d[1] * (1.0 - sa),
            s[2] * da + d[2] * (1.0 - sa),
            da,
        ], // SrcAtop
        10 => [
            d[0] * sa + s[0] * (1.0 - da),
            d[1] * sa + s[1] * (1.0 - da),
            d[2] * sa + s[2] * (1.0 - da),
            sa,
        ], // DestAtop
        11 => [
            s[0] * (1.0 - da) + d[0] * (1.0 - sa),
            s[1] * (1.0 - da) + d[1] * (1.0 - sa),
            s[2] * (1.0 - da) + d[2] * (1.0 - sa),
            sa * (1.0 - da) + da * (1.0 - sa),
        ], // Xor
        12 => [
            (s[0] + d[0]).min(1.0),
            (s[1] + d[1]).min(1.0),
            (s[2] + d[2]).min(1.0),
            (sa + da).min(1.0),
        ], // Plus
        13..=23 => {
            let cs = if sa > 0.0 { [(s[0] / sa).clamp(0.0, 1.0), (s[1] / sa).clamp(0.0, 1.0), (s[2] / sa).clamp(0.0, 1.0)] } else { [0.0; 3] };
            let cb = if da > 0.0 { [(d[0] / da).clamp(0.0, 1.0), (d[1] / da).clamp(0.0, 1.0), (d[2] / da).clamp(0.0, 1.0)] } else { [0.0; 3] };
            let ao = (sa + da - sa * da).clamp(0.0, 1.0);
            let mut out = [0.0; 4];
            for c in 0..3 {
                let b = blend_separable(mode, cb[c], cs[c]);
                out[c] = ((1.0 - da) * s[c] + (1.0 - sa) * d[c] + sa * da * b).clamp(0.0, 1.0);
            }
            out[3] = ao;
            out
        }
        24..=27 => {
            let cs = if sa > 0.0 { [(s[0] / sa).clamp(0.0, 1.0), (s[1] / sa).clamp(0.0, 1.0), (s[2] / sa).clamp(0.0, 1.0)] } else { [0.0; 3] };
            let cb = if da > 0.0 { [(d[0] / da).clamp(0.0, 1.0), (d[1] / da).clamp(0.0, 1.0), (d[2] / da).clamp(0.0, 1.0)] } else { [0.0; 3] };
            let ao = (sa + da - sa * da).clamp(0.0, 1.0);
            let b = blend_hsl(mode, cb, cs);
            [
                ((1.0 - da) * s[0] + (1.0 - sa) * d[0] + sa * da * b[0]).clamp(0.0, 1.0),
                ((1.0 - da) * s[1] + (1.0 - sa) * d[1] + sa * da * b[1]).clamp(0.0, 1.0),
                ((1.0 - da) * s[2] + (1.0 - sa) * d[2] + sa * da * b[2]).clamp(0.0, 1.0),
                ao,
            ]
        }
        _ => [s[0] + d[0] * (1.0 - sa), s[1] + d[1] * (1.0 - sa), s[2] + d[2] * (1.0 - sa), sa + da * (1.0 - sa)],
    }
}

fn blend_separable(mode: u8, cb: f32, cs: f32) -> f32 {
    match mode {
        13 => cb + cs - cb * cs,                                                        // Screen
        14 => blend_separable(19, cs, cb),                                              // Overlay
        15 => cb.min(cs),                                                               // Darken
        16 => cb.max(cs),                                                               // Lighten
        17 => if cb == 0.0 { 0.0 } else if cs >= 1.0 { 1.0 } else { (cb / (1.0 - cs)).min(1.0) }, // ColorDodge
        18 => if cb >= 1.0 { 1.0 } else if cs == 0.0 { 0.0 } else { 1.0 - ((1.0 - cb) / cs).min(1.0) }, // ColorBurn
        19 => {
            // HardLight
            if cs <= 0.5 {
                cb * 2.0 * cs
            } else {
                let x = 2.0 * cs - 1.0;
                cb + x - cb * x
            }
        }
        20 => {
            // SoftLight
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 { ((16.0 * cb - 12.0) * cb + 4.0) * cb } else { cb.sqrt() };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        21 => (cb - cs).abs(),                                                          // Difference
        22 => cb + cs - 2.0 * cb * cs,                                                  // Exclusion
        23 => cb * cs,                                                                  // Multiply
        _ => cs,
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 && (l - n) > 1e-6 {
        for ch in &mut c {
            *ch = l + ((*ch - l) * l) / (l - n);
        }
    }
    if x > 1.0 && (x - l) > 1e-6 {
        for ch in &mut c {
            *ch = l + ((*ch - l) * (1.0 - l)) / (x - l);
        }
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    if c[idx[0]] > c[idx[1]] {
        idx.swap(0, 1);
    }
    if c[idx[1]] > c[idx[2]] {
        idx.swap(1, 2);
    }
    if c[idx[0]] > c[idx[1]] {
        idx.swap(0, 1);
    }
    let mut out = [0.0f32; 3];
    let span = c[idx[2]] - c[idx[0]];
    if span > 1e-6 {
        out[idx[1]] = (c[idx[1]] - c[idx[0]]) * s / span;
        out[idx[2]] = s;
    }
    out
}

fn blend_hsl(mode: u8, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    match mode {
        24 => set_lum(set_sat(cs, sat(cb)), lum(cb)), // HslHue
        25 => set_lum(set_sat(cb, sat(cs)), lum(cb)), // HslSaturation
        26 => set_lum(cs, lum(cb)),                   // HslColor
        27 => set_lum(cb, lum(cs)),                   // HslLuminosity
        _ => cs,
    }
}

impl Font {
    #[allow(clippy::too_many_arguments)]
    fn rasterize_colr_v1(
        &self,
        d: &[u8],
        header: &ColrV1Header,
        cpal: usize,
        glyph: u16,
        paint_off: usize,
        px_size: f32,
        foreground: [u8; 4],
        palette_index: u16,
    ) -> ColorGlyph {
        let scale = px_size / self.units_per_em as f32;
        let mut ctx = ColrV1Ctx {
            d,
            header,
            cpal,
            palette_index,
            foreground,
            coords: &self.coords,
            scale,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
        };
        let (left, right, bottom, top) = if let Some((x_min, y_min, x_max, y_max)) = header.clip_box(d, glyph, &self.coords) {
            (
                (x_min * scale).floor() as i32,
                (x_max * scale).ceil() as i32,
                (y_min * scale).floor() as i32,
                (y_max * scale).ceil() as i32,
            )
        } else {
            let mut bounds = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            let mut visited = Vec::new();
            let mut ops = 0u32;
            self.colr_v1_bounds(&ctx, paint_off, Transform::IDENTITY, &mut bounds, &mut visited, 0, &mut ops);
            if !(bounds[2] > bounds[0] && bounds[3] > bounds[1]) || !bounds.iter().all(|v| v.is_finite()) {
                return ColorGlyph::default();
            }
            (
                (bounds[0] * scale).floor() as i32 - 1,
                (bounds[2] * scale).ceil() as i32 + 1,
                (bounds[1] * scale).floor() as i32 - 1,
                (bounds[3] * scale).ceil() as i32 + 1,
            )
        };
        let width = (right - left).clamp(0, MAX_EDGE as i32) as usize;
        let height = (top - bottom).clamp(0, MAX_EDGE as i32) as usize;
        if width == 0 || height == 0 {
            return ColorGlyph::default();
        }
        ctx.left = left;
        ctx.top = top;
        ctx.width = width;
        ctx.height = height;

        let mut target = vec![[0.0f32; 4]; width * height];
        let mut visited = Vec::new();
        let mut ops = 0u32;
        self.render_colr_v1_paint(&ctx, paint_off, Transform::IDENTITY, None, &mut target, &mut visited, 0, &mut ops);
        ColorGlyph { width, height, left, top, rgba: unpremultiply(&target) }
    }

    #[allow(clippy::too_many_arguments)]
    fn colr_v1_bounds(
        &self,
        ctx: &ColrV1Ctx<'_>,
        paint: usize,
        t: Transform,
        bounds: &mut [f32; 4],
        visited: &mut Vec<usize>,
        depth: u32,
        ops: &mut u32,
    ) {
        if depth > COLR_V1_MAX_DEPTH || *ops >= COLR_V1_MAX_OPS || visited.contains(&paint) {
            return;
        }
        let Some(&format) = ctx.d.get(paint) else { return };
        *ops += 1;
        visited.push(paint);
        match format {
            1 => {
                if let (Some(&num), Some(first)) = (ctx.d.get(paint + 1), rd_u32(ctx.d, paint + 2)) {
                    for i in 0..num as u32 {
                        if let Some(lp) = ctx.header.layer_paint(ctx.d, first.saturating_add(i)) {
                            self.colr_v1_bounds(ctx, lp, t, bounds, visited, depth + 1, ops);
                        }
                    }
                }
            }
            10 => {
                if let (Some(child_off), Some(gid)) = (rd_u24(ctx.d, paint + 1), rd_u16(ctx.d, paint + 4)) {
                    let outline = self.outline(gid);
                    let mut extend = |p: Point| {
                        let q = t.apply(p.x, p.y);
                        bounds[0] = bounds[0].min(q.x);
                        bounds[1] = bounds[1].min(q.y);
                        bounds[2] = bounds[2].max(q.x);
                        bounds[3] = bounds[3].max(q.y);
                    };
                    for seg in outline {
                        match seg {
                            Segment::Line(a, b) => [a, b].into_iter().for_each(&mut extend),
                            Segment::Quad(a, c, b) => [a, c, b].into_iter().for_each(&mut extend),
                            Segment::Cubic(a, c1, c2, b) => [a, c1, c2, b].into_iter().for_each(&mut extend),
                        }
                    }
                    self.colr_v1_bounds(ctx, paint + child_off as usize, t, bounds, visited, depth + 1, ops);
                }
            }
            11 => {
                if let Some(gid) = rd_u16(ctx.d, paint + 1)
                    && let Some(sub) = ctx.header.base_glyph_paint(ctx.d, gid)
                {
                    self.colr_v1_bounds(ctx, sub, t, bounds, visited, depth + 1, ops);
                }
            }
            12..=31 => {
                if let Some((child, m)) = ctx.parse_transform_paint(paint, format) {
                    self.colr_v1_bounds(ctx, child, t.then(&m), bounds, visited, depth + 1, ops);
                }
            }
            32 => {
                if let (Some(src_off), Some(bg_off)) = (rd_u24(ctx.d, paint + 1), rd_u24(ctx.d, paint + 5)) {
                    self.colr_v1_bounds(ctx, paint + bg_off as usize, t, bounds, visited, depth + 1, ops);
                    self.colr_v1_bounds(ctx, paint + src_off as usize, t, bounds, visited, depth + 1, ops);
                }
            }
            _ => {}
        }
        visited.pop();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_colr_v1_paint(
        &self,
        ctx: &ColrV1Ctx<'_>,
        paint: usize,
        t: Transform,
        clip_mask: Option<&[u8]>,
        target: &mut [[f32; 4]],
        visited: &mut Vec<usize>,
        depth: u32,
        ops: &mut u32,
    ) {
        if depth > COLR_V1_MAX_DEPTH || *ops >= COLR_V1_MAX_OPS || visited.contains(&paint) {
            return;
        }
        let Some(&format) = ctx.d.get(paint) else { return };
        *ops += 1;
        visited.push(paint);
        let vd = |vb: u32, off: u32| ctx.header.var_delta(ctx.d, vb, off, ctx.coords);
        match format {
            // PaintColrLayers
            1 => {
                if let (Some(&num), Some(first)) = (ctx.d.get(paint + 1), rd_u32(ctx.d, paint + 2)) {
                    for i in 0..num as u32 {
                        if let Some(lp) = ctx.header.layer_paint(ctx.d, first.saturating_add(i)) {
                            self.render_colr_v1_paint(ctx, lp, t, clip_mask, target, visited, depth + 1, ops);
                        }
                    }
                }
            }
            // PaintSolid / PaintVarSolid
            2 | 3 => {
                if let (Some(entry), Some(alpha_raw)) = (rd_u16(ctx.d, paint + 1), rd_i16(ctx.d, paint + 3)) {
                    let mut alpha = alpha_raw as f32 / 16384.0;
                    if format == 3
                        && let Some(vb) = rd_u32(ctx.d, paint + 5)
                    {
                        alpha += vd(vb, 0) / 16384.0;
                    }
                    let col = ctx.resolve_color(entry, alpha.clamp(0.0, 1.0));
                    if col[3] > 0.0 {
                        for (idx, dst) in target.iter_mut().enumerate() {
                            let cov = clip_mask.map_or(1.0, |m| m[idx] as f32 / 255.0);
                            if cov > 0.0 {
                                src_over(dst, [col[0] * cov, col[1] * cov, col[2] * cov, col[3] * cov]);
                            }
                        }
                    }
                }
            }
            // PaintLinearGradient / PaintVarLinearGradient
            4 | 5 => {
                let is_var = format == 5;
                if let (Some(cl_off), Some(x0), Some(y0), Some(x1), Some(y1), Some(x2), Some(y2)) = (
                    rd_u24(ctx.d, paint + 1),
                    rd_i16(ctx.d, paint + 4),
                    rd_i16(ctx.d, paint + 6),
                    rd_i16(ctx.d, paint + 8),
                    rd_i16(ctx.d, paint + 10),
                    rd_i16(ctx.d, paint + 12),
                    rd_i16(ctx.d, paint + 14),
                ) && let (Some(line), Some(t_inv)) = (ctx.parse_color_line(paint + cl_off as usize, is_var), t.invert())
                {
                    let (mut x0, mut y0) = (x0 as f32, y0 as f32);
                    let (mut x1, mut y1) = (x1 as f32, y1 as f32);
                    let (mut x2, mut y2) = (x2 as f32, y2 as f32);
                    if is_var
                        && let Some(vb) = rd_u32(ctx.d, paint + 16)
                    {
                        x0 += vd(vb, 0);
                        y0 += vd(vb, 1);
                        x1 += vd(vb, 2);
                        y1 += vd(vb, 3);
                        x2 += vd(vb, 4);
                        y2 += vd(vb, 5);
                    }
                    // Normal to (p2 - p0): lines parallel to (p2 - p0) have constant color.
                    let nx = -(y2 - y0);
                    let ny = x2 - x0;
                    let denom = (x1 - x0) * nx + (y1 - y0) * ny;
                    if denom.abs() > 1e-6 {
                        for iy in 0..ctx.height {
                            let fy = (ctx.top as f32 - (iy as f32 + 0.5)) / ctx.scale;
                            for ix in 0..ctx.width {
                                let idx = iy * ctx.width + ix;
                                let cov = clip_mask.map_or(1.0, |m| m[idx] as f32 / 255.0);
                                if cov == 0.0 {
                                    continue;
                                }
                                let fx = (ctx.left as f32 + ix as f32 + 0.5) / ctx.scale;
                                let p = t_inv.apply(fx, fy);
                                let param = ((p.x - x0) * nx + (p.y - y0) * ny) / denom;
                                let col = line.sample(param);
                                if col[3] > 0.0 {
                                    src_over(&mut target[idx], [col[0] * cov, col[1] * cov, col[2] * cov, col[3] * cov]);
                                }
                            }
                        }
                    }
                }
            }
            // PaintRadialGradient / PaintVarRadialGradient
            6 | 7 => {
                let is_var = format == 7;
                if let (Some(cl_off), Some(x0), Some(y0), Some(r0), Some(x1), Some(y1), Some(r1)) = (
                    rd_u24(ctx.d, paint + 1),
                    rd_i16(ctx.d, paint + 4),
                    rd_i16(ctx.d, paint + 6),
                    rd_u16(ctx.d, paint + 8),
                    rd_i16(ctx.d, paint + 10),
                    rd_i16(ctx.d, paint + 12),
                    rd_u16(ctx.d, paint + 14),
                ) && let (Some(line), Some(t_inv)) = (ctx.parse_color_line(paint + cl_off as usize, is_var), t.invert())
                {
                    let (mut x0, mut y0, mut r0) = (x0 as f32, y0 as f32, r0 as f32);
                    let (mut x1, mut y1, mut r1) = (x1 as f32, y1 as f32, r1 as f32);
                    if is_var
                        && let Some(vb) = rd_u32(ctx.d, paint + 16)
                    {
                        x0 += vd(vb, 0);
                        y0 += vd(vb, 1);
                        r0 = (r0 + vd(vb, 2)).max(0.0);
                        x1 += vd(vb, 3);
                        y1 += vd(vb, 4);
                        r1 = (r1 + vd(vb, 5)).max(0.0);
                    }
                    let (dx, dy, dr) = (x1 - x0, y1 - y0, r1 - r0);
                    let a = dx * dx + dy * dy - dr * dr;
                    for iy in 0..ctx.height {
                        let fy = (ctx.top as f32 - (iy as f32 + 0.5)) / ctx.scale;
                        for ix in 0..ctx.width {
                            let idx = iy * ctx.width + ix;
                            let cov = clip_mask.map_or(1.0, |m| m[idx] as f32 / 255.0);
                            if cov == 0.0 {
                                continue;
                            }
                            let fx = (ctx.left as f32 + ix as f32 + 0.5) / ctx.scale;
                            let p = t_inv.apply(fx, fy);
                            let (px, py) = (p.x - x0, p.y - y0);
                            let b = -(px * dx + py * dy + r0 * dr);
                            let c = px * px + py * py - r0 * r0;
                            let param = if a.abs() < 1e-6 {
                                if b.abs() < 1e-6 {
                                    None
                                } else {
                                    let root = -c / (2.0 * b);
                                    (r0 + root * dr >= 0.0).then_some(root)
                                }
                            } else {
                                let disc = b * b - a * c;
                                if disc < 0.0 {
                                    None
                                } else {
                                    let sd = disc.sqrt();
                                    let (t1, t2) = ((-b + sd) / a, (-b - sd) / a);
                                    let (hi_t, lo_t) = if t1 >= t2 { (t1, t2) } else { (t2, t1) };
                                    if r0 + hi_t * dr >= 0.0 {
                                        Some(hi_t)
                                    } else if r0 + lo_t * dr >= 0.0 {
                                        Some(lo_t)
                                    } else {
                                        None
                                    }
                                }
                            };
                            if let Some(param) = param {
                                let col = line.sample(param);
                                if col[3] > 0.0 {
                                    src_over(&mut target[idx], [col[0] * cov, col[1] * cov, col[2] * cov, col[3] * cov]);
                                }
                            }
                        }
                    }
                }
            }
            // PaintSweepGradient / PaintVarSweepGradient
            8 | 9 => {
                let is_var = format == 9;
                if let (Some(cl_off), Some(cx), Some(cy), Some(sa), Some(ea)) = (
                    rd_u24(ctx.d, paint + 1),
                    rd_i16(ctx.d, paint + 4),
                    rd_i16(ctx.d, paint + 6),
                    rd_i16(ctx.d, paint + 8),
                    rd_i16(ctx.d, paint + 10),
                ) && let (Some(line), Some(t_inv)) = (ctx.parse_color_line(paint + cl_off as usize, is_var), t.invert())
                {
                    let (mut cx, mut cy) = (cx as f32, cy as f32);
                    let mut start_angle = sa as f32 / 16384.0;
                    let mut end_angle = ea as f32 / 16384.0;
                    if is_var
                        && let Some(vb) = rd_u32(ctx.d, paint + 12)
                    {
                        cx += vd(vb, 0);
                        cy += vd(vb, 1);
                        start_angle += vd(vb, 2) / 16384.0;
                        end_angle += vd(vb, 3) / 16384.0;
                    }
                    let a0 = start_angle * PI;
                    let a1 = end_angle * PI;
                    let span = a1 - a0;
                    if span.abs() > 1e-6 {
                        let tau = 2.0 * PI;
                        for iy in 0..ctx.height {
                            let fy = (ctx.top as f32 - (iy as f32 + 0.5)) / ctx.scale;
                            for ix in 0..ctx.width {
                                let idx = iy * ctx.width + ix;
                                let cov = clip_mask.map_or(1.0, |m| m[idx] as f32 / 255.0);
                                if cov == 0.0 {
                                    continue;
                                }
                                let fx = (ctx.left as f32 + ix as f32 + 0.5) / ctx.scale;
                                let p = t_inv.apply(fx, fy);
                                let angle = (p.y - cy).atan2(p.x - cx);
                                let param = if span > 0.0 {
                                    (angle - a0).rem_euclid(tau) / span
                                } else {
                                    (a0 - angle).rem_euclid(tau) / (-span)
                                };
                                let col = line.sample(param);
                                if col[3] > 0.0 {
                                    src_over(&mut target[idx], [col[0] * cov, col[1] * cov, col[2] * cov, col[3] * cov]);
                                }
                            }
                        }
                    }
                }
            }
            // PaintGlyph
            10 => {
                if let (Some(child_off), Some(gid)) = (rd_u24(ctx.d, paint + 1), rd_u16(ctx.d, paint + 4)) {
                    let outline = self.outline(gid);
                    let to_px = |p: Point| {
                        let q = t.apply(p.x, p.y);
                        Point { x: q.x * ctx.scale - ctx.left as f32, y: ctx.top as f32 - q.y * ctx.scale }
                    };
                    let segs: Vec<Segment> = outline
                        .into_iter()
                        .map(|seg| match seg {
                            Segment::Line(a, b) => Segment::Line(to_px(a), to_px(b)),
                            Segment::Quad(a, c, b) => Segment::Quad(to_px(a), to_px(c), to_px(b)),
                            Segment::Cubic(a, c1, c2, b) => Segment::Cubic(to_px(a), to_px(c1), to_px(c2), to_px(b)),
                        })
                        .collect();
                    let mut mask = raster::rasterize_into(&segs, ctx.width, ctx.height);
                    if let Some(outer) = clip_mask {
                        for (m, &o) in mask.iter_mut().zip(outer) {
                            *m = ((*m as u16 * o as u16 + 127) / 255) as u8;
                        }
                    }
                    self.render_colr_v1_paint(ctx, paint + child_off as usize, t, Some(&mask), target, visited, depth + 1, ops);
                }
            }
            // PaintColrGlyph
            11 => {
                if let Some(gid) = rd_u16(ctx.d, paint + 1)
                    && let Some(sub) = ctx.header.base_glyph_paint(ctx.d, gid)
                {
                    self.render_colr_v1_paint(ctx, sub, t, clip_mask, target, visited, depth + 1, ops);
                }
            }
            // Transform paints (formats 12..=31)
            12..=31 => {
                if let Some((child, m)) = ctx.parse_transform_paint(paint, format) {
                    self.render_colr_v1_paint(ctx, child, t.then(&m), clip_mask, target, visited, depth + 1, ops);
                }
            }
            // PaintComposite
            32 => {
                if let (Some(src_off), Some(&mode), Some(bg_off)) =
                    (rd_u24(ctx.d, paint + 1), ctx.d.get(paint + 4), rd_u24(ctx.d, paint + 5))
                {
                    let len = ctx.width * ctx.height;
                    let mut bg = vec![[0.0f32; 4]; len];
                    let mut src = vec![[0.0f32; 4]; len];
                    self.render_colr_v1_paint(ctx, paint + bg_off as usize, t, None, &mut bg, visited, depth + 1, ops);
                    self.render_colr_v1_paint(ctx, paint + src_off as usize, t, None, &mut src, visited, depth + 1, ops);
                    for idx in 0..len {
                        let cov = clip_mask.map_or(1.0, |m| m[idx] as f32 / 255.0);
                        if cov == 0.0 {
                            continue;
                        }
                        let out = composite_pixel(mode, src[idx], bg[idx]);
                        if out[3] > 0.0 {
                            src_over(&mut target[idx], [out[0] * cov, out[1] * cov, out[2] * cov, out[3] * cov]);
                        }
                    }
                }
            }
            _ => {}
        }
        visited.pop();
    }
}

/// An embedded bitmap: PNG data drawn at `ppem` pixels per em, with its
/// top-left corner `left` right of and `top` above the glyph origin, in
/// the strike's pixels.
struct Bitmap<'a> {
    png: &'a [u8],
    ppem: u16,
    left: i32,
    top: i32,
}

/// Pick the strike to scale from: the smallest at least as big as wanted,
/// or else the biggest. Strikes of 0 pixels per em cannot be scaled.
fn pick_strike(sizes: impl Iterator<Item = (usize, u16)>, px_size: f32) -> Vec<usize> {
    let mut sizes: Vec<(usize, u16)> = sizes.filter(|&(_, ppem)| ppem != 0).collect();
    sizes.sort_by_key(|&(_, ppem)| ppem);
    let first_big = sizes.iter().position(|&(_, ppem)| ppem as f32 >= px_size).unwrap_or(sizes.len().saturating_sub(1));
    // The preferred strike first, then the others as fallbacks (a glyph may
    // be missing from some strikes).
    let mut order: Vec<usize> = sizes[first_big..].iter().map(|s| s.0).collect();
    order.extend(sizes[..first_big].iter().rev().map(|s| s.0));
    order
}

fn cbdt_bitmap<'a>(d: &'a [u8], cblc: usize, cbdt: usize, glyph: u16, px_size: f32) -> Option<Bitmap<'a>> {
    let count = (rd_u32(d, cblc + 4)? as usize).min(256);
    let strikes = (0..count).filter_map(|i| {
        let rec = cblc + 8 + 48 * i;
        Some((rec, *d.get(rec + 45)? as u16))
    });
    pick_strike(strikes, px_size).into_iter().find_map(|rec| cbdt_in_strike(d, cblc, cbdt, rec, glyph))
}

fn cbdt_in_strike<'a>(d: &'a [u8], cblc: usize, cbdt: usize, rec: usize, glyph: u16) -> Option<Bitmap<'a>> {
    let ppem = *d.get(rec + 45)? as u16;
    if glyph < rd_u16(d, rec + 40)? || glyph > rd_u16(d, rec + 42)? {
        return None;
    }
    let array = cblc + rd_u32(d, rec)? as usize;
    let subtables = (rd_u32(d, rec + 8)? as usize).min(4096);
    for k in 0..subtables {
        let entry = array + 8 * k;
        let (first, last) = (rd_u16(d, entry)?, rd_u16(d, entry + 2)?);
        if glyph < first || glyph > last {
            continue;
        }
        let sub = array + rd_u32(d, entry + 4)? as usize;
        let index_format = rd_u16(d, sub)?;
        let image_format = rd_u16(d, sub + 2)?;
        let data = cbdt + rd_u32(d, sub + 4)? as usize;
        let i = (glyph - first) as usize;
        // (image offset, length, big metrics shared by the subtable)
        let (start, end, shared) = match index_format {
            1 => (rd_u32(d, sub + 8 + 4 * i)? as usize, rd_u32(d, sub + 12 + 4 * i)? as usize, None),
            3 => (rd_u16(d, sub + 8 + 2 * i)? as usize, rd_u16(d, sub + 10 + 2 * i)? as usize, None),
            2 => {
                let size = rd_u32(d, sub + 8)? as usize;
                (size * i, size * (i + 1), Some(sub + 12))
            }
            4 | 5 => {
                let (pairs, shared) = if index_format == 4 { (sub + 12, None) } else { (sub + 24, Some(sub + 12)) };
                let n = rd_u32(d, pairs - 4)? as usize;
                if index_format == 4 {
                    let k = (0..n).find(|&k| rd_u16(d, pairs + 4 * k) == Some(glyph))?;
                    (rd_u16(d, pairs + 4 * k + 2)? as usize, rd_u16(d, pairs + 4 * k + 6)? as usize, None)
                } else {
                    let size = rd_u32(d, sub + 8)? as usize;
                    let k = (0..n).find(|&k| rd_u16(d, pairs + 2 * k) == Some(glyph))?;
                    (size * k, size * (k + 1), shared)
                }
            }
            _ => return None,
        };
        if end <= start {
            return None;
        }
        let image = d.get(data + start..data + end)?;
        let big = |m: &[u8]| -> Option<(i32, i32)> { Some((*m.get(2)? as i8 as i32, *m.get(3)? as i8 as i32)) };
        let (left, top, png) = match image_format {
            17 => {
                let (left, top) = big(image)?;
                (left, top, image.get(9..9 + rd_u32(image, 5)? as usize)?)
            }
            18 => {
                let (left, top) = big(image)?;
                (left, top, image.get(12..12 + rd_u32(image, 8)? as usize)?)
            }
            19 => {
                let (left, top) = big(d.get(shared?..shared? + 8)?)?;
                (left, top, image.get(4..4 + rd_u32(image, 0)? as usize)?)
            }
            _ => return None,
        };
        return Some(Bitmap { png, ppem, left, top });
    }
    None
}

fn sbix_bitmap(d: &[u8], t: usize, glyph: u16, num_glyphs: u16, px_size: f32) -> Option<Bitmap<'_>> {
    if glyph >= num_glyphs {
        return None;
    }
    let count = (rd_u32(d, t + 4)? as usize).min(256);
    let strikes = (0..count).filter_map(|i| {
        let strike = t + rd_u32(d, t + 8 + 4 * i)? as usize;
        Some((strike, rd_u16(d, strike)?))
    });
    pick_strike(strikes, px_size).into_iter().find_map(|strike| {
        let ppem = rd_u16(d, strike)?;
        let start = rd_u32(d, strike + 4 + 4 * glyph as usize)? as usize;
        let end = rd_u32(d, strike + 8 + 4 * glyph as usize)? as usize;
        if end < start + 8 {
            return None;
        }
        let data = d.get(strike + start..strike + end)?;
        if &data[4..8] != b"png " {
            return None;
        }
        let png = &data[8..];
        // The origin offset places the image's bottom-left corner.
        let height = rd_u32(png, 20)? as i32;
        let (x, y) = (rd_i16(data, 0)? as i32, rd_i16(data, 2)? as i32);
        Some(Bitmap { png, ppem, left: x, top: y + height })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colr_layers_and_palette() {
        // COLR v0: base glyph 5 -> layers (7, entry 1), (8, foreground).
        let colr: Vec<u8> = [0u16, 1, 0, 14, 0, 20, 2, 5, 0, 2, 7, 1, 8, 0xFFFF]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        assert_eq!(colr_layers(&colr, 0, 5), Some(vec![(7, 1), (8, 0xFFFF)]));
        assert_eq!(colr_layers(&colr, 0, 6), None);
        // CPAL: 2 entries, 1 palette; records stored as BGRA.
        let mut cpal: Vec<u8> = [0u16, 2, 1, 2, 0, 14, 0].iter().flat_map(|v| v.to_be_bytes()).collect();
        cpal.extend([0, 0, 255, 255, 255, 0, 0, 128]);
        assert_eq!(palette_color(&cpal, 0, 0), Some([255, 0, 0, 255]));
        assert_eq!(palette_color(&cpal, 0, 1), Some([0, 0, 255, 128]));
        assert_eq!(palette_color(&cpal, 0, 2), None);
    }

    #[test]
    fn resampling_averages_with_alpha() {
        // 2x1 -> 1x1: opaque red next to transparent black stays red, half alpha.
        let src = [255, 0, 0, 255, 0, 0, 0, 0];
        assert_eq!(resample(&src, 2, 1, 1, 1), vec![255, 0, 0, 128]);
        // Strikes: smallest one at least as big as asked, then the rest.
        assert_eq!(pick_strike([(0, 20), (1, 109), (2, 40)].into_iter(), 30.0), [2, 1, 0]);
        assert_eq!(pick_strike([(0, 20), (1, 109)].into_iter(), 200.0), [1, 0]);
    }

    #[test]
    fn bitmap_scaling_is_bounded() {
        // A 136 px emoji of the 109 ppem strike drawn at 20 px.
        assert_eq!(scaled_size(136, 128, 109, 20.0).map(|s| (s.0, s.1)), Some((25, 23)));
        // A strike claiming 0 pixels per em is never picked nor scaled.
        assert_eq!(pick_strike([(0, 0), (1, 109)].into_iter(), 20.0), [1]);
        assert_eq!(scaled_size(136, 128, 0, 20.0), None);
        // 1 ppem with a 1024 px image at 1024 px would be a million pixels wide.
        let (w, h, scale) = scaled_size(1024, 512, 1, 1024.0).unwrap();
        assert_eq!((w, h, scale), (1024, 512, 1.0));
    }

    fn u24_bytes(v: u32) -> [u8; 3] {
        [(v >> 16) as u8, (v >> 8) as u8, v as u8]
    }

    /// Build a minimal valid TrueType font with `units_per_em = 100` and
    /// 3 glyphs (glyph 1 and 2 are 100x100 squares at `(0,0)..(100,100)`),
    /// plus custom `COLR` and `CPAL` tables.
    fn make_colr_font(colr: Vec<u8>, cpal: Vec<u8>) -> Font {
        let mut head = vec![0u8; 54];
        head[18..20].copy_from_slice(&100u16.to_be_bytes());
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // long loca

        let mut hhea = vec![0u8; 36];
        hhea[4..6].copy_from_slice(&100i16.to_be_bytes());
        hhea[34..36].copy_from_slice(&3u16.to_be_bytes());

        let mut maxp = vec![0u8; 6];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&3u16.to_be_bytes());

        let mut hmtx = Vec::new();
        for _ in 0..3 {
            hmtx.extend(100u16.to_be_bytes());
            hmtx.extend(0i16.to_be_bytes());
        }

        let cmap: Vec<u8> = [
            0u16, 1, 3, 1, 0, 12, // header + record
            4, 24, 0, 2, 2, 0, 0, 0xFFFF, 0, 0xFFFF, 1, 0, // format 4
        ]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();

        let make_square = || -> Vec<u8> {
            let mut g = Vec::new();
            for v in [1i16, 0, 0, 100, 100, 3, 0] {
                g.extend(v.to_be_bytes());
            }
            g.extend([0x01u8; 4]); // 4 on-curve points, 16-bit deltas
            for x in [0i16, 100, 0, -100] {
                g.extend(x.to_be_bytes());
            }
            for y in [0i16, 0, 100, 0] {
                g.extend(y.to_be_bytes());
            }
            g.resize(36, 0);
            g
        };
        let mut glyf = make_square();
        glyf.extend(make_square());
        let loca: Vec<u8> = [0u32, 0, 36, 72].iter().flat_map(|v| v.to_be_bytes()).collect();

        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"COLR", colr),
            (*b"CPAL", cpal),
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let mut sfnt = Vec::new();
        sfnt.extend(0x0001_0000u32.to_be_bytes());
        sfnt.extend((tables.len() as u16).to_be_bytes());
        sfnt.extend([0u8; 6]);
        let mut off = 12 + 16 * tables.len();
        for (tag, data) in &tables {
            sfnt.extend(tag);
            sfnt.extend(0u32.to_be_bytes());
            sfnt.extend((off as u32).to_be_bytes());
            sfnt.extend((data.len() as u32).to_be_bytes());
            off += (data.len() + 3) & !3;
        }
        for (_, data) in &tables {
            sfnt.extend(data);
            while sfnt.len() % 4 != 0 {
                sfnt.push(0);
            }
        }
        Font::from_bytes(sfnt).unwrap()
    }

    /// Build a CPAL table with 2 palettes of 2 entries each:
    /// Palette 0: [red (255,0,0,255), blue (0,0,255,255)]
    /// Palette 1: [green (0,255,0,255), yellow (255,255,0,255)]
    fn make_two_palette_cpal() -> Vec<u8> {
        let mut cpal = Vec::new();
        for w in [0u16, 2, 2, 4] {
            cpal.extend(w.to_be_bytes());
        }
        cpal.extend(16u32.to_be_bytes()); // colorRecordsArrayOffset
        cpal.extend(0u16.to_be_bytes()); // palette 0 start
        cpal.extend(2u16.to_be_bytes()); // palette 1 start
        // BGRA records:
        cpal.extend([0, 0, 255, 255]); // red
        cpal.extend([255, 0, 0, 255]); // blue
        cpal.extend([0, 255, 0, 255]); // green
        cpal.extend([0, 255, 255, 255]); // yellow
        cpal
    }

    /// Wrap a single base glyph (glyph 1) paint table into a COLR v1 table,
    /// with optional `ClipList` (clip box for glyph 1) and optional `LayerList`.
    fn make_colr_v1(paint: &[u8], clip_box: Option<(i16, i16, i16, i16)>) -> Vec<u8> {
        let mut colr = vec![0u8; 34];
        colr[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
        let bgl_off = 34u32;
        colr[14..18].copy_from_slice(&bgl_off.to_be_bytes());
        // BaseGlyphList: count=1, record=(glyph=1, paint_off=10)
        colr.extend(1u32.to_be_bytes());
        colr.extend(1u16.to_be_bytes());
        colr.extend(10u32.to_be_bytes());
        colr.extend(paint);
        if let Some((x0, y0, x1, y1)) = clip_box {
            let cl_off = colr.len() as u32;
            colr[22..26].copy_from_slice(&cl_off.to_be_bytes());
            // ClipList format 1: numClips=1, Clip(1..=1, cb_off=12)
            colr.push(1);
            colr.extend(1u32.to_be_bytes());
            colr.extend(1u16.to_be_bytes());
            colr.extend(1u16.to_be_bytes());
            colr.extend(u24_bytes(12));
            // ClipBox format 1
            colr.push(1);
            for v in [x0, y0, x1, y1] {
                colr.extend(v.to_be_bytes());
            }
        }
        colr
    }

    #[test]
    fn colr_v1_solid_palette_and_clipbox() {
        // PaintGlyph(gid=1, PaintSolid(entry=0, alpha=1.0))
        let mut paint = vec![10];
        paint.extend(u24_bytes(6)); // child at +6
        paint.extend(1u16.to_be_bytes()); // glyph 1
        paint.push(2); // PaintSolid
        paint.extend(0u16.to_be_bytes()); // entry 0
        paint.extend(0x4000i16.to_be_bytes()); // alpha = 1.0

        let colr = make_colr_v1(&paint, Some((0, 0, 100, 100)));
        let font = make_colr_font(colr, make_two_palette_cpal());

        // Palette 0: red
        let img0 = font.rasterize_color_with_palette(1, 20.0, [10, 20, 30, 255], 0).unwrap();
        assert_eq!((img0.width, img0.height), (20, 20));
        let center = (10 * img0.width + 10) * 4;
        assert_eq!(&img0.rgba[center..center + 4], &[255, 0, 0, 255]);

        // Palette 1: green
        let img1 = font.rasterize_color_with_palette(1, 20.0, [10, 20, 30, 255], 1).unwrap();
        assert_eq!(&img1.rgba[center..center + 4], &[0, 255, 0, 255]);

        // Out-of-range palette falls back to palette 0 (red).
        let img_fb = font.rasterize_color_with_palette(1, 20.0, [10, 20, 30, 255], 99).unwrap();
        assert_eq!(&img_fb.rgba[center..center + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn colr_v1_linear_radial_sweep_gradients() {
        // 1. Linear gradient: red at x=0 -> blue at x=100 (p0=(0,0), p1=(100,0), p2=(0,100)).
        let mut paint = vec![10];
        paint.extend(u24_bytes(6));
        paint.extend(1u16.to_be_bytes());
        // PaintLinearGradient (format 4) at +6, size 16, ColorLine at +16 from PaintLinearGradient.
        paint.push(4);
        paint.extend(u24_bytes(16));
        for v in [0i16, 0, 100, 0, 0, 100] {
            paint.extend(v.to_be_bytes());
        }
        // ColorLine: extend=Pad(0), numStops=2, stop0=(0.0, entry 0, 1.0), stop1=(1.0, entry 1, 1.0)
        paint.push(0);
        paint.extend(2u16.to_be_bytes());
        for (off, entry) in [(0i16, 0u16), (0x4000, 1)] {
            paint.extend(off.to_be_bytes());
            paint.extend(entry.to_be_bytes());
            paint.extend(0x4000i16.to_be_bytes());
        }
        let font = make_colr_font(make_colr_v1(&paint, Some((0, 0, 100, 100))), make_two_palette_cpal());
        let img = font.rasterize_color(1, 20.0, [0, 0, 0, 255]).unwrap();
        let px = |x: usize, y: usize| &img.rgba[(y * img.width + x) * 4..(y * img.width + x) * 4 + 4];
        assert!(px(1, 10)[0] > 200 && px(1, 10)[2] < 50, "left should be red: {:?}", px(1, 10));
        assert!(px(18, 10)[2] > 200 && px(18, 10)[0] < 50, "right should be blue: {:?}", px(18, 10));

        // 2. Radial gradient: red at (50,50) r0=0 -> blue at (50,50) r1=50.
        let mut rpaint = vec![10];
        rpaint.extend(u24_bytes(6));
        rpaint.extend(1u16.to_be_bytes());
        rpaint.push(6);
        rpaint.extend(u24_bytes(16));
        rpaint.extend(50i16.to_be_bytes());
        rpaint.extend(50i16.to_be_bytes());
        rpaint.extend(0u16.to_be_bytes());
        rpaint.extend(50i16.to_be_bytes());
        rpaint.extend(50i16.to_be_bytes());
        rpaint.extend(50u16.to_be_bytes());
        rpaint.extend(&paint[22..]); // reuse same ColorLine
        let rfont = make_colr_font(make_colr_v1(&rpaint, Some((0, 0, 100, 100))), make_two_palette_cpal());
        let rimg = rfont.rasterize_color(1, 20.0, [0, 0, 0, 255]).unwrap();
        let rpx = |x: usize, y: usize| &rimg.rgba[(y * rimg.width + x) * 4..(y * rimg.width + x) * 4 + 4];
        assert!(rpx(10, 10)[0] > 200, "center should be red: {:?}", rpx(10, 10));
        assert!(rpx(1, 1)[2] > 200, "corner should be blue: {:?}", rpx(1, 1));

        // 3. Sweep gradient: red at 0° -> blue at 360° centered at (50,50).
        let mut spaint = vec![10];
        spaint.extend(u24_bytes(6));
        spaint.extend(1u16.to_be_bytes());
        spaint.push(8);
        spaint.extend(u24_bytes(12));
        spaint.extend(50i16.to_be_bytes());
        spaint.extend(50i16.to_be_bytes());
        spaint.extend(0i16.to_be_bytes()); // 0 deg
        spaint.extend(0x7FFFi16.to_be_bytes()); // ~360 deg (just under 2.0 in F2Dot14)
        spaint.extend(&paint[22..]);
        let sfont = make_colr_font(make_colr_v1(&spaint, Some((0, 0, 100, 100))), make_two_palette_cpal());
        let simg = sfont.rasterize_color(1, 20.0, [0, 0, 0, 255]).unwrap();
        let spx = |x: usize, y: usize| &simg.rgba[(y * simg.width + x) * 4..(y * simg.width + x) * 4 + 4];
        // Just above +x axis (small positive angle) -> near red; -x axis (~180°) -> purple.
        assert!(spx(18, 9)[0] > 200, "near 0 deg should be red: {:?}", spx(18, 9));
        assert!(spx(2, 10)[0] > 90 && spx(2, 10)[2] > 90, "near 180 deg should be purple: {:?}", spx(2, 10));
    }

    #[test]
    fn colr_v1_transform_composite_and_cycle_guard() {
        // PaintTranslate(dx=100, dy=0, PaintGlyph(1, PaintSolid(entry=0xFFFF, alpha=1.0)))
        let mut tpaint = vec![14];
        tpaint.extend(u24_bytes(8)); // child at +8
        tpaint.extend(100i16.to_be_bytes());
        tpaint.extend(0i16.to_be_bytes());
        tpaint.push(10);
        tpaint.extend(u24_bytes(6));
        tpaint.extend(1u16.to_be_bytes());
        tpaint.push(2);
        tpaint.extend(0xFFFFu16.to_be_bytes()); // foreground
        tpaint.extend(0x4000i16.to_be_bytes());

        let tfont = make_colr_font(make_colr_v1(&tpaint, None), make_two_palette_cpal());
        let timg = tfont.rasterize_color(1, 20.0, [42, 100, 200, 255]).unwrap();
        // Translated right by 100 font units = 20 px at px_size=20, upem=100 (with 1 px padding -> left=19).
        assert_eq!(timg.left, 19);
        let center = (timg.height / 2 * timg.width + timg.width / 2) * 4;
        assert_eq!(&timg.rgba[center..center + 4], &[42, 100, 200, 255]);

        // PaintComposite: Screen(red, blue) -> magenta (255, 0, 255, 255).
        let mut cpaint = vec![32];
        cpaint.extend(u24_bytes(8)); // source at +8 (length 11)
        cpaint.push(13); // Screen
        cpaint.extend(u24_bytes(19)); // backdrop at +19
        // source: PaintGlyph(1, PaintSolid(0 = red))
        cpaint.push(10);
        cpaint.extend(u24_bytes(6));
        cpaint.extend(1u16.to_be_bytes());
        cpaint.push(2);
        cpaint.extend(0u16.to_be_bytes());
        cpaint.extend(0x4000i16.to_be_bytes());
        // backdrop: PaintGlyph(1, PaintSolid(1 = blue))
        cpaint.push(10);
        cpaint.extend(u24_bytes(6));
        cpaint.extend(1u16.to_be_bytes());
        cpaint.push(2);
        cpaint.extend(1u16.to_be_bytes());
        cpaint.extend(0x4000i16.to_be_bytes());

        let cfont = make_colr_font(make_colr_v1(&cpaint, Some((0, 0, 100, 100))), make_two_palette_cpal());
        let cimg = cfont.rasterize_color(1, 20.0, [0, 0, 0, 255]).unwrap();
        let c = (10 * cimg.width + 10) * 4;
        assert_eq!(&cimg.rgba[c..c + 4], &[255, 0, 255, 255]);

        // Cycle guard: PaintColrGlyph(1) referencing itself must terminate safely.
        let mut cycle_paint = vec![11];
        cycle_paint.extend(1u16.to_be_bytes());
        let cyc_font = make_colr_font(make_colr_v1(&cycle_paint, Some((0, 0, 100, 100))), make_two_palette_cpal());
        let cyc_img = cyc_font.rasterize_color(1, 20.0, [0, 0, 0, 255]).unwrap();
        assert!(cyc_img.rgba.iter().all(|&b| b == 0));
    }
}
