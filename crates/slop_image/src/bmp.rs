//! Windows bitmaps (BMP) and the icon container built on them (ICO, CUR).

use crate::{Image, ImageError, png, u16le, u32le};

pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    // BITMAPFILEHEADER: "BM", file size, reserved, offset of the pixels.
    let offset = u32le(data, 10).ok_or(ImageError::Truncated)? as usize;
    decode_dib(&data[14..], Some(offset.saturating_sub(14)), false)
}

/// ICONDIR: reserved, type, count, then 16-byte entries. The largest image
/// (and of those, the deepest) is decoded; it is either a PNG or a BMP
/// without file header whose height covers a colour bitmap plus a 1-bit mask.
pub(crate) fn decode_ico(data: &[u8]) -> Result<Image, ImageError> {
    let count = usize::from(u16le(data, 4).ok_or(ImageError::Truncated)?);
    let mut best: Option<(u32, u16, &[u8])> = None;
    for entry in data[6..].as_chunks::<16>().0.iter().take(count) {
        let dim = |b: u8| if b == 0 { 256 } else { u32::from(b) };
        let area = dim(entry[0]) * dim(entry[1]);
        // In cursors this field is the hotspot instead; harmless as a tie-break.
        let depth = u16::from_le_bytes([entry[6], entry[7]]);
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let Some(body) = data.get(offset..) else { continue };
        let body = &body[..size.min(body.len())];
        if best.is_none_or(|(a, d, _)| (area, depth) > (a, d)) {
            best = Some((area, depth, body));
        }
    }
    let (_, _, body) = best.ok_or(ImageError::Invalid("icon without images"))?;
    if body.starts_with(b"\x89PNG") { png::decode(body) } else { decode_dib(body, None, true) }
}

/// A channel's bit mask, as (shift, largest value).
#[derive(Clone, Copy)]
struct Channel {
    shift: u32,
    max: u32,
}

impl Channel {
    fn new(mask: u32) -> Channel {
        if mask == 0 {
            return Channel { shift: 0, max: 0 };
        }
        let shift = mask.trailing_zeros();
        Channel { shift, max: mask >> shift }
    }

    /// Extract the channel from a pixel and scale it to 0..=255.
    fn get(self, pixel: u32, default: u8) -> u8 {
        if self.max == 0 {
            return default;
        }
        let v = (pixel >> self.shift) & self.max;
        (u64::from(v) * 255 / u64::from(self.max)) as u8
    }
}

/// Decode a device-independent bitmap: a BITMAPCOREHEADER / BITMAPINFOHEADER
/// (or its V2-V5 extensions), colour masks, palette and pixels. `pixels_at`
/// is where the file header says the pixels start, if there is one.
fn decode_dib(dib: &[u8], pixels_at: Option<usize>, icon: bool) -> Result<Image, ImageError> {
    let header_size = u32le(dib, 0).ok_or(ImageError::Truncated)? as usize;
    let core = header_size == 12;
    let (width, height, bpp, compression, colours_used);
    if core {
        width = i32::from(u16le(dib, 4).ok_or(ImageError::Truncated)?);
        height = i32::from(u16le(dib, 6).ok_or(ImageError::Truncated)?);
        bpp = u16le(dib, 10).ok_or(ImageError::Truncated)?;
        compression = 0;
        colours_used = 0;
    } else if (40..=124).contains(&header_size) {
        width = u32le(dib, 4).ok_or(ImageError::Truncated)? as i32;
        height = u32le(dib, 8).ok_or(ImageError::Truncated)? as i32;
        bpp = u16le(dib, 14).ok_or(ImageError::Truncated)?;
        compression = u32le(dib, 16).ok_or(ImageError::Truncated)?;
        colours_used = u32le(dib, 32).ok_or(ImageError::Truncated)? as usize;
    } else {
        return Err(ImageError::Invalid("BMP header size"));
    }
    // A negative height means the rows run top to bottom.
    let top_down = height < 0;
    let mut height = height.unsigned_abs();
    if icon {
        height /= 2;
    }
    if width <= 0 {
        return Err(ImageError::BadDimensions);
    }
    let mut image = Image::blank(width as u32, height)?;
    let (w, h) = (width as usize, height as usize);
    if !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(ImageError::Invalid("BMP bit depth"));
    }

    // Colour masks: fixed, or given (BI_BITFIELDS = 3, BI_ALPHABITFIELDS = 6)
    // inside the newer headers or right after a 40-byte one.
    let mut masks = match bpp {
        16 => [0x7c00, 0x03e0, 0x001f, 0],
        _ => [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, if icon { 0xff00_0000 } else { 0 }],
    };
    let mut palette_at = header_size;
    if matches!(compression, 3 | 6) {
        let n = if header_size >= 56 || compression == 6 { 4 } else { 3 };
        for (i, mask) in masks.iter_mut().enumerate().take(n) {
            *mask = u32le(dib, 40 + i * 4).ok_or(ImageError::Truncated)?;
        }
        if header_size == 40 {
            palette_at += n * 4;
        }
    }
    let [r, g, b, a] = masks.map(Channel::new);

    let entry = if core { 3 } else { 4 };
    let colours = match (bpp <= 8, colours_used) {
        (true, 0) => 1 << bpp,
        (_, n) => n.min(256),
    };
    let palette = dib.get(palette_at..).unwrap_or(&[]);
    let palette = &palette[..palette.len().min(colours * entry)];
    let colour = |i: u8| -> [u8; 4] {
        match palette.get(usize::from(i) * entry..usize::from(i) * entry + 3) {
            Some(bgr) => [bgr[2], bgr[1], bgr[0], 255],
            None => [0, 0, 0, 255],
        }
    };
    let pixels = dib.get(pixels_at.unwrap_or(palette_at + colours * entry)..).unwrap_or(&[]);

    match compression {
        0 | 3 | 6 => {
            let stride = (w * usize::from(bpp)).div_ceil(32) * 4;
            for (i, row) in pixels.chunks_exact(stride).take(h).enumerate() {
                let y = if top_down { i } else { h - 1 - i };
                let out = image.rgba[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0.iter_mut();
                match bpp {
                    1 | 4 | 8 => {
                        let bpp = usize::from(bpp);
                        for (x, px) in out.enumerate() {
                            let index = (row[x * bpp / 8] >> (8 - bpp - x * bpp % 8)) & ((1u16 << bpp) - 1) as u8;
                            px.copy_from_slice(&colour(index));
                        }
                    }
                    16 => {
                        for (px, s) in out.zip(row.as_chunks::<2>().0.iter()) {
                            let v = u32::from(u16::from_le_bytes([s[0], s[1]]));
                            px.copy_from_slice(&[r.get(v, 0), g.get(v, 0), b.get(v, 0), a.get(v, 255)]);
                        }
                    }
                    24 => {
                        for (px, s) in out.zip(row.as_chunks::<3>().0.iter()) {
                            px.copy_from_slice(&[s[2], s[1], s[0], 255]);
                        }
                    }
                    _ => {
                        for (px, s) in out.zip(row.as_chunks::<4>().0.iter()) {
                            let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                            px.copy_from_slice(&[r.get(v, 0), g.get(v, 0), b.get(v, 0), a.get(v, 255)]);
                        }
                    }
                }
            }
        }
        1 | 2 if bpp == 8 || bpp == 4 => {
            let indices = unrle(pixels, w, h, compression == 2);
            for (i, row) in indices.chunks_exact(w).enumerate() {
                let y = if top_down { i } else { h - 1 - i };
                for (px, &index) in image.rgba[y * w * 4..(y + 1) * w * 4].as_chunks_mut::<4>().0.iter_mut().zip(row) {
                    px.copy_from_slice(&colour(index));
                }
            }
        }
        _ => return Err(ImageError::Unsupported("BMP compression")),
    }

    // Many 32-bit files leave the alpha byte zero and mean "opaque".
    let no_alpha = a.max != 0 && image.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0);
    if no_alpha {
        image.rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px[3] = 255);
    }
    if icon && (bpp < 32 || no_alpha) {
        // The AND mask: one bit per pixel, set where the icon is transparent.
        let xor_stride = (w * usize::from(bpp)).div_ceil(32) * 4;
        let stride = w.div_ceil(32) * 4;
        let mask = pixels.get(xor_stride * h..).unwrap_or(&[]);
        for (i, row) in mask.chunks_exact(stride).take(h).enumerate() {
            let y = h - 1 - i;
            for x in 0..w {
                if row[x / 8] & (0x80 >> (x % 8)) != 0 {
                    image.rgba[(y * w + x) * 4 + 3] = 0;
                }
            }
        }
    }
    Ok(image)
}

/// Run-length decoding for BI_RLE8 and BI_RLE4, into palette indices, rows
/// in file order.
fn unrle(data: &[u8], w: usize, h: usize, rle4: bool) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let (mut x, mut y) = (0usize, 0usize);
    let mut pos = 0;
    let mut put = |x: &mut usize, y: usize, v: u8| {
        if *x < w && y < h {
            out[y * w + *x] = v;
        }
        *x += 1;
    };
    while let Some(&[count, value]) = data.get(pos..pos + 2) {
        pos += 2;
        let count = usize::from(count);
        if count > 0 {
            // A run of one colour (RLE4: of two alternating colours).
            for i in 0..count {
                let v = if !rle4 {
                    value
                } else if i % 2 == 0 {
                    value >> 4
                } else {
                    value & 15
                };
                put(&mut x, y, v);
            }
            continue;
        }
        match value {
            0 => {
                x = 0;
                y += 1;
            }
            1 => break,
            2 => {
                let Some(&[dx, dy]) = data.get(pos..pos + 2) else { break };
                pos += 2;
                x += usize::from(dx);
                y += usize::from(dy);
            }
            n => {
                // Literal pixels, padded to a 16-bit boundary.
                let n = usize::from(n);
                let bytes = if rle4 { n.div_ceil(2) } else { n };
                let Some(lit) = data.get(pos..pos + bytes) else { break };
                for i in 0..n {
                    let v = if !rle4 {
                        lit[i]
                    } else if i % 2 == 0 {
                        lit[i / 2] >> 4
                    } else {
                        lit[i / 2] & 15
                    };
                    put(&mut x, y, v);
                }
                pos += bytes + bytes % 2;
            }
        }
        if y >= h {
            break;
        }
    }
    out
}
