//! PNG (ISO/IEC 15948, <https://www.w3.org/TR/png-3/>), with APNG animation.

use crate::anim::{Animation, Composer, Dispose, RawFrame};
use crate::colour::{Curve, Profile, Transform, icc_transform, matrix_from_chromaticities};
use crate::exif;
use crate::{Image, ImageError, check_size, u16be, u32be};
use std::sync::Arc;

#[derive(Clone)]
struct Header {
    width: usize,
    height: usize,
    depth: usize,
    colour_type: u8,
    interlaced: bool,
    /// The conversion to sRGB, from `iCCP`, `cICP` or `cHRM` / `gAMA`.
    colour: Option<Arc<Transform>>,
}

impl Header {
    /// Samples per pixel (section 11.2.1).
    fn channels(&self) -> usize {
        match self.colour_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        }
    }

    /// Bytes in a scanline `width` pixels wide, without the filter byte.
    fn row_bytes(&self, width: usize) -> usize {
        (width * self.channels() * self.depth).div_ceil(8)
    }
}

/// Adam7 (section 8.1 / 13.10): per pass, first column/row, step, and progressive block size.
const ADAM7: [(usize, usize, usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8, 8, 8),
    (4, 0, 8, 8, 4, 8),
    (0, 4, 4, 8, 4, 4),
    (2, 0, 4, 4, 2, 4),
    (0, 2, 2, 4, 2, 2),
    (1, 0, 2, 2, 1, 2),
    (0, 1, 1, 2, 1, 1),
];

/// An APNG frame control chunk (`fcTL`).
struct FrameControl {
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    delay_ms: u32,
    dispose: Dispose,
    blend: bool,
}

/// The chunks that matter, gathered from a file.
struct Chunks<'a> {
    header: Header,
    palette: &'a [u8],
    trns: &'a [u8],
    idat: Vec<u8>,
    /// From `acTL`: how many times the animation plays.
    plays: Option<u32>,
    /// Frames from `fcTL` and the `fdAT` data that follows.
    frames: Vec<(FrameControl, Vec<u8>)>,
    /// The default image (`IDAT`) is the first frame.
    idat_is_frame: bool,
    /// The `eXIf` chunk.
    exif: &'a [u8],
}

fn chunks(data: &[u8]) -> Result<Chunks<'_>, ImageError> {
    let mut header: Option<Header> = None;
    let (mut palette, mut trns, mut exif): (&[u8], &[u8], &[u8]) = (&[], &[], &[]);
    let mut idat = Vec::new();
    let mut actl: Option<(u32, u32)> = None;
    let mut apng_valid = true;
    let mut next_seq: u32 = 0;
    let mut frames: Vec<(FrameControl, Vec<u8>)> = Vec::new();
    let mut idat_is_frame = false;
    let mut seen_idat = false;
    let mut space = ColourChunks::default();
    // Chunks: length, type, data, CRC. The CRCs are not checked: a bit flip
    // in the pixels is better shown than refused, and zlib has its own check.
    let mut pos = 8;
    while let (Some(len), Some(kind)) = (u32be(data, pos), data.get(pos + 4..pos + 8)) {
        let len = len as usize;
        let start = pos + 8;
        let body = &data[start..start.saturating_add(len).min(data.len())];
        match kind {
            b"IHDR" if header.is_none() => header = Some(parse_header(body)?),
            b"PLTE" => palette = body,
            b"tRNS" => trns = body,
            // PNG spec §11.3.7: `eXIf` must appear before `IDAT`; late `eXIf` chunks are ignored.
            b"eXIf" if !seen_idat && exif.is_empty() => exif = body,
            b"gAMA" if !seen_idat => space.gama = u32be(body, 0),
            b"cHRM" if !seen_idat && body.len() >= 32 => {
                space.chrm = Some(std::array::from_fn(|i| {
                    let v = |at| f64::from(u32be(body, at).unwrap_or(0)) / 100_000.0;
                    (v(i * 8), v(i * 8 + 4))
                }))
            }
            b"sRGB" if !seen_idat => space.srgb = true,
            b"iCCP" if !seen_idat && space.iccp.is_none() => space.iccp = Some(body),
            b"cICP" if !seen_idat && body.len() >= 4 => space.cicp = Some([body[0], body[1], body[2], body[3]]),
            b"IDAT" => {
                if !seen_idat && !frames.is_empty() {
                    idat_is_frame = true;
                }
                seen_idat = true;
                idat.extend_from_slice(body);
            }
            b"acTL" => {
                if seen_idat || body.len() != 8 || actl.is_some() {
                    apng_valid = false;
                } else {
                    let nf = u32be(body, 0).unwrap_or(0);
                    let np = u32be(body, 4).unwrap_or(0);
                    if nf == 0 {
                        apng_valid = false;
                    } else {
                        actl = Some((nf, np));
                    }
                }
            }
            b"fcTL" if apng_valid => {
                let Some(h) = &header else { break };
                if body.len() != 26 || (!seen_idat && !frames.is_empty()) {
                    apng_valid = false;
                } else {
                    let u = |at| u32be(body, at).unwrap_or(0);
                    let seq = u(0);
                    if seq != next_seq || body[24] > 2 || body[25] > 1 {
                        apng_valid = false;
                    } else {
                        next_seq = next_seq.wrapping_add(1);
                        let num = u32::from(u16be(body, 20).unwrap_or(0));
                        let den = u32::from(u16be(body, 22).unwrap_or(0));
                        let den = if den == 0 { 100 } else { den };
                        let delay_ms = ((u64::from(num) * 1000 / u64::from(den)) as u32).max(10);
                        let fc = FrameControl {
                            width: u(4),
                            height: u(8),
                            x: u(12),
                            y: u(16),
                            delay_ms,
                            dispose: match body[24] {
                                1 => Dispose::Background,
                                // A first frame has nothing to restore but the empty canvas.
                                2 if frames.is_empty() => Dispose::Background,
                                2 => Dispose::Previous,
                                _ => Dispose::Keep,
                            },
                            blend: body[25] == 1,
                        };
                        // Frames lie inside the canvas, and the default image as a
                        // frame fills it. Otherwise browsers show the default image.
                        let fits = fc.width > 0
                            && fc.height > 0
                            && u64::from(fc.x) + u64::from(fc.width) <= h.width as u64
                            && u64::from(fc.y) + u64::from(fc.height) <= h.height as u64
                            && (seen_idat || (fc.x, fc.y, fc.width as usize, fc.height as usize) == (0, 0, h.width, h.height));
                        if !fits {
                            apng_valid = false;
                        } else {
                            frames.push((fc, Vec::new()));
                        }
                    }
                }
            }
            b"fdAT" if apng_valid => {
                if !seen_idat || body.len() < 4 || frames.is_empty() || (frames.len() == 1 && idat_is_frame) {
                    apng_valid = false;
                } else {
                    let seq = u32be(body, 0).unwrap_or(u32::MAX);
                    if seq != next_seq {
                        apng_valid = false;
                    } else {
                        next_seq = next_seq.wrapping_add(1);
                        if let Some(last) = frames.last_mut() {
                            last.1.extend_from_slice(&body[4..]);
                        }
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        pos = start.saturating_add(len).saturating_add(4);
    }
    let mut header = header.ok_or(ImageError::Invalid("PNG without IHDR"))?;
    header.colour = space.transform().map(Arc::new);
    if header.colour_type == 3 && palette.is_empty() {
        return Err(ImageError::Invalid("PNG palette missing"));
    }
    let plays = if apng_valid
        && let Some((num_frames, num_plays)) = actl
        && !frames.is_empty()
    {
        frames.truncate(num_frames as usize);
        Some(num_plays)
    } else {
        frames.clear();
        idat_is_frame = false;
        None
    };
    Ok(Chunks { header, palette, trns, idat, plays, frames, idat_is_frame, exif })
}

/// The default image, or of an animation whose default image is not part
/// of it, the first frame (which is what browsers show). Turned as the
/// Exif orientation says.
pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    let c = chunks(data)?;
    let orientation = exif::orientation(c.exif).unwrap_or(1);
    if !c.idat_is_frame
        && let Some((fc, frame)) = c.frames.first()
        && let Ok(image) = frame_image(&c.header, c.palette, c.trns, fc, frame)
    {
        let image = Composer::first(c.header.width as u32, c.header.height as u32, raw(fc, image))?;
        return Ok(exif::orient(image, orientation));
    }
    Ok(exif::orient(decode_pixels(&c.header, c.palette, c.trns, &c.idat)?, orientation))
}

pub(crate) fn decode_animation(data: &[u8]) -> Result<Animation, ImageError> {
    let c = chunks(data)?;
    let Some(plays) = c.plays.filter(|_| !c.frames.is_empty()) else {
        return decode(data).map(Animation::still);
    };
    let mut composer = Composer::new(c.header.width as u32, c.header.height as u32)?;
    for (i, (fc, frame)) in c.frames.iter().enumerate() {
        if !composer.has_room() {
            break;
        }
        let image = if i == 0 && c.idat_is_frame {
            decode_pixels(&c.header, c.palette, c.trns, &c.idat)
        } else {
            frame_image(&c.header, c.palette, c.trns, fc, frame)
        };
        match image {
            Ok(image) => composer.push(raw(fc, image)),
            // If the first fdAT frame is corrupt, fall back to the default IDAT image.
            Err(_) if i == 0 && !c.idat_is_frame => {
                return decode_pixels(&c.header, c.palette, c.trns, &c.idat).map(Animation::still);
            }
            // A broken first frame breaks the image; a later one ends the animation.
            Err(e) if i == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(composer.finish(plays))
}

fn raw(fc: &FrameControl, image: Image) -> RawFrame {
    RawFrame { image, x: fc.x, y: fc.y, delay_ms: fc.delay_ms, blend: fc.blend, dispose: fc.dispose }
}

fn frame_image(h: &Header, palette: &[u8], trns: &[u8], fc: &FrameControl, data: &[u8]) -> Result<Image, ImageError> {
    let h = Header { width: fc.width as usize, height: fc.height as usize, ..h.clone() };
    decode_pixels(&h, palette, trns, data)
}

/// Inflate, unfilter and convert one image's data (`IDAT` or `fdAT`).
fn decode_pixels(h: &Header, palette: &[u8], trns: &[u8], idat: &[u8]) -> Result<Image, ImageError> {
    // The passes of the image: (x0, y0, dx, dy, bw, bh, width, height).
    let passes: Vec<_> = if h.interlaced {
        ADAM7
            .iter()
            .map(|&(x0, y0, dx, dy, bw, bh)| {
                (x0, y0, dx, dy, bw, bh, (h.width + dx - 1 - x0) / dx, (h.height + dy - 1 - y0) / dy)
            })
            .filter(|p| p.6 > 0 && p.7 > 0)
            .collect()
    } else {
        vec![(0, 0, 1, 1, 1, 1, h.width, h.height)]
    };
    let raw_len: usize = passes.iter().map(|p| p.7 * (1 + h.row_bytes(p.6))).sum();
    // A truncated or damaged stream still yields its first rows.
    let mut raw = slop_deflate::zlib_decompress_lossy(idat, raw_len);
    if raw.len() < 1 + h.row_bytes(passes[0].6) {
        // Not even one scanline.
        return Err(if idat.is_empty() { ImageError::Truncated } else { ImageError::Invalid("PNG data is corrupt") });
    }
    let partial_interlaced = h.interlaced && raw.len() < raw_len;

    let mut image = Image::blank(h.width as u32, h.height as u32)?;
    // Bytes per complete pixel, at least one: the distance filters look back.
    let bpp = (h.channels() * h.depth).div_ceil(8);
    let mut scratch = vec![0u8; if h.interlaced { h.width * 4 } else { 0 }];
    // 16-bit samples, kept at full precision until colour conversion.
    let mut wide = vec![0u16; if h.depth == 16 { h.width * 4 } else { 0 }];
    let mut offset = 0;
    'passes: for (x0, y0, dx, dy, bw, bh, pw, ph) in passes {
        let row_bytes = h.row_bytes(pw);
        let zeros = vec![0u8; row_bytes];
        for py in 0..ph {
            if offset + 1 + row_bytes > raw.len() {
                break 'passes;
            }
            let (before, rest) = raw.split_at_mut(offset);
            let prev = if py == 0 { &zeros[..] } else { &before[offset - row_bytes..] };
            let (filter, row) = (rest[0], &mut rest[1..1 + row_bytes]);
            unfilter(filter, bpp, prev, row)?;
            let y = y0 + py * dy;
            if h.interlaced {
                let dest = &mut scratch[..pw * 4];
                if h.depth == 16 {
                    expand_row16(h, trns, row, &mut wide[..pw * 4]);
                    narrow(h.colour.as_deref(), &wide[..pw * 4], dest);
                } else {
                    expand_row(h, palette, trns, row, dest);
                }
                if partial_interlaced && (bw > 1 || bh > 1) {
                    let y_end = (y + bh).min(h.height);
                    for (px, pixel) in scratch[..pw * 4].as_chunks::<4>().0.iter().enumerate() {
                        let x = x0 + px * dx;
                        let x_end = (x + bw).min(h.width);
                        for ry in y..y_end {
                            let row_out = &mut image.rgba[ry * h.width * 4..(ry + 1) * h.width * 4];
                            for rx in x..x_end {
                                row_out[rx * 4..rx * 4 + 4].copy_from_slice(pixel);
                            }
                        }
                    }
                } else {
                    let out = &mut image.rgba[y * h.width * 4..(y + 1) * h.width * 4];
                    for (px, pixel) in scratch[..pw * 4].as_chunks::<4>().0.iter().enumerate() {
                        let x = x0 + px * dx;
                        out[x * 4..x * 4 + 4].copy_from_slice(pixel);
                    }
                }
            } else {
                let out = &mut image.rgba[y * h.width * 4..(y + 1) * h.width * 4];
                if h.depth == 16 {
                    expand_row16(h, trns, row, &mut wide[..pw * 4]);
                    narrow(h.colour.as_deref(), &wide[..pw * 4], out);
                } else {
                    expand_row(h, palette, trns, row, out);
                }
            }
            offset += 1 + row_bytes;
        }
    }
    if h.depth <= 8
        && let Some(t) = &h.colour
    {
        t.apply(&mut image.rgba);
    }
    Ok(image)
}

/// The colour-space chunks of a PNG (section 4.3 of the 3rd edition gives
/// their precedence: `cICP`, then `iCCP`, then `sRGB`, then `cHRM` + `gAMA`).
#[derive(Default)]
struct ColourChunks<'a> {
    cicp: Option<[u8; 4]>,
    iccp: Option<&'a [u8]>,
    srgb: bool,
    chrm: Option<[(f64, f64); 4]>,
    gama: Option<u32>,
}

impl ColourChunks<'_> {
    fn transform(&self) -> Option<Transform> {
        if let Some([primaries, transfer, matrix, full_range]) = self.cicp
            && let Some(profile) = Profile::from_cicp(primaries, transfer, matrix, full_range)
        {
            return profile.transform();
        }
        if let Some(body) = self.iccp {
            // Profile name, a zero, the compression method (0 = zlib), the profile.
            let name_end = body.iter().position(|&b| b == 0)?;
            if body.get(name_end + 1) != Some(&0) {
                return None;
            }
            let icc = slop_deflate::zlib_decompress_lossy(body.get(name_end + 2..)?, 4 << 20);
            return icc_transform(&icc);
        }
        if self.srgb || (self.gama.is_none() && self.chrm.is_none()) {
            return None;
        }
        // Section 12.2: samples were encoded as `linear ^ gamma`, with
        // `gamma` in hundred-thousandths. The usual 1/2.2 (45455) is taken
        // to mean the sRGB curve, as browsers do; so is a missing gAMA.
        let curve = match self.gama {
            Some(g) if g != 0 && (f64::from(g) / 100_000.0 * 2.2 - 1.0).abs() >= 0.01 => {
                Curve::Gamma(100_000.0 / f64::from(g))
            }
            _ => Curve::Srgb,
        };
        let to_xyz = self.chrm.and_then(matrix_from_chromaticities).unwrap_or(Profile::srgb().to_xyz);
        Profile { to_xyz, curves: [curve.clone(), curve.clone(), curve] }.transform()
    }
}

fn parse_header(body: &[u8]) -> Result<Header, ImageError> {
    if body.len() < 13 {
        return Err(ImageError::Truncated);
    }
    let (width, height) = (u32be(body, 0).unwrap_or(0), u32be(body, 4).unwrap_or(0));
    check_size(width, height)?;
    let (depth, colour_type) = (body[8], body[9]);
    // Table 11.1: the allowed combinations.
    let ok = match colour_type {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !ok {
        return Err(ImageError::Invalid("PNG colour type / bit depth"));
    }
    if body[10] != 0 || body[11] != 0 || body[12] > 1 {
        return Err(ImageError::Invalid("PNG compression, filter or interlace method"));
    }
    Ok(Header {
        width: width as usize,
        height: height as usize,
        depth: usize::from(depth),
        colour_type,
        interlaced: body[12] == 1,
        colour: None,
    })
}

/// Undo a scanline filter (section 9.2). `prev` is the unfiltered scanline above.
fn unfilter(filter: u8, bpp: usize, prev: &[u8], cur: &mut [u8]) -> Result<(), ImageError> {
    let n = cur.len();
    match filter {
        0 => {}
        1 => {
            for i in bpp..n {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
        }
        2 => {
            for (c, &up) in cur.iter_mut().zip(prev) {
                *c = c.wrapping_add(up);
            }
        }
        3 => {
            for i in 0..bpp.min(n) {
                cur[i] = cur[i].wrapping_add(prev[i] >> 1);
            }
            for i in bpp..n {
                let avg = (u16::from(cur[i - bpp]) + u16::from(prev[i])) >> 1;
                cur[i] = cur[i].wrapping_add(avg as u8);
            }
        }
        4 => {
            for i in 0..bpp.min(n) {
                cur[i] = cur[i].wrapping_add(prev[i]);
            }
            for i in bpp..n {
                let (a, b, c) = (i16::from(cur[i - bpp]), i16::from(prev[i]), i16::from(prev[i - bpp]));
                // Paeth: whichever of left, above, upper-left is closest to a + b - c.
                let p = a + b - c;
                let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                let pred = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                };
                cur[i] = cur[i].wrapping_add(pred as u8);
            }
        }
        _ => return Err(ImageError::Invalid("PNG filter type")),
    }
    Ok(())
}

/// Convert one unfiltered scanline of 16-bit samples (colour types 0, 2, 4
/// and 6) to 16-bit RGBA. `out` holds exactly the pixels of the row.
fn expand_row16(h: &Header, trns: &[u8], row: &[u8], out: &mut [u16]) {
    let pixels = out.as_chunks_mut::<4>().0.iter_mut();
    let samples: Vec<u16> = row.as_chunks::<2>().0.iter().map(|s| u16::from_be_bytes(*s)).collect();
    match h.colour_type {
        0 => {
            let key = u16be(trns, 0);
            for (px, &g) in pixels.zip(&samples) {
                *px = [g, g, g, if key == Some(g) { 0 } else { 0xffff }];
            }
        }
        2 => {
            let key = (trns.len() >= 6).then(|| [0, 2, 4].map(|at| u16be(trns, at).unwrap_or(0)));
            for (px, s) in pixels.zip(samples.as_chunks::<3>().0) {
                *px = [s[0], s[1], s[2], if key == Some(*s) { 0 } else { 0xffff }];
            }
        }
        4 => {
            for (px, s) in pixels.zip(samples.as_chunks::<2>().0) {
                *px = [s[0], s[0], s[0], s[1]];
            }
        }
        _ => {
            for (px, s) in pixels.zip(samples.as_chunks::<4>().0) {
                *px = *s;
            }
        }
    }
}

/// 16-bit RGBA to 8-bit, rounding to the nearest value (as libpng's
/// `png_set_scale_16`) rather than dropping the low byte, and converting the
/// colour to sRGB from the full-precision samples when a profile asks for it.
fn narrow(colour: Option<&Transform>, wide: &[u16], out: &mut [u8]) {
    let round = |v: u16| ((u32::from(v) * 255 + 32767) / 65535) as u8;
    for (px, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(wide.as_chunks::<4>().0) {
        let rgb = match colour {
            Some(t) => t.rgb16([w[0], w[1], w[2]]),
            None => [round(w[0]), round(w[1]), round(w[2])],
        };
        *px = [rgb[0], rgb[1], rgb[2], round(w[3])];
    }
}

/// Convert one unfiltered scanline of up to 8-bit samples to RGBA. `out`
/// holds exactly the pixels of the row.
fn expand_row(h: &Header, palette: &[u8], trns: &[u8], row: &[u8], out: &mut [u8]) {
    let pixels = out.as_chunks_mut::<4>().0.iter_mut();
    match (h.colour_type, h.depth) {
        (0, depth) => {
            // Samples of 1, 2 or 4 bits are packed from the high bits down
            // and scale to 0..=255 by replication.
            let mask = (1u16 << depth) - 1;
            let key = u16be(trns, 0).map(|k| k & mask);
            let scale = 255 / mask;
            for (x, px) in pixels.enumerate() {
                let v = packed(row, x, depth);
                let g = (v * scale) as u8;
                px.copy_from_slice(&[g, g, g, if key == Some(v) { 0 } else { 255 }]);
            }
        }
        (3, depth) => {
            for (x, px) in pixels.enumerate() {
                let i = usize::from(packed(row, x, depth));
                match palette.get(i * 3..i * 3 + 3) {
                    Some(rgb) => px.copy_from_slice(&[rgb[0], rgb[1], rgb[2], trns.get(i).copied().unwrap_or(255)]),
                    None => px.copy_from_slice(&[0, 0, 0, 255]),
                }
            }
        }
        (2, 8) => {
            let key = trns.get(..6).map(|k| [k[1], k[3], k[5]]);
            for (px, s) in pixels.zip(row.as_chunks::<3>().0.iter()) {
                px.copy_from_slice(&[s[0], s[1], s[2], if key == Some([s[0], s[1], s[2]]) { 0 } else { 255 }]);
            }
        }
        (4, 8) => {
            for (px, s) in pixels.zip(row.as_chunks::<2>().0.iter()) {
                px.copy_from_slice(&[s[0], s[0], s[0], s[1]]);
            }
        }
        (6, 8) => out.copy_from_slice(&row[..out.len()]),
        // 16-bit samples go through `expand_row16`.
        _ => {}
    }
}

/// Sample `x` of a scanline of `depth`-bit samples (`depth` <= 8).
fn packed(row: &[u8], x: usize, depth: usize) -> u16 {
    let bit = x * depth;
    let byte = row.get(bit / 8).copied().unwrap_or(0);
    u16::from(byte >> (8 - depth - bit % 8)) & ((1 << depth) - 1)
}
