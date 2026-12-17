//! WebP: the RIFF container (RFC 9649 section 2) around a VP8 (lossy) or
//! VP8L (lossless) bitstream. Extended files may add an `ALPH` alpha plane
//! to a lossy image, and an `EXIF` chunk an orientation. Animations are
//! composited onto a transparent canvas. Other metadata is ignored.

pub(crate) mod vp8;
mod vp8l;

use crate::anim::{Animation, Composer, Dispose, RawFrame};
use crate::exif;
use crate::{Image, ImageError, check_size, u32le};

/// The chunks in `data`, as (FourCC, payload). A chunk cut short by the end
/// of the data is returned with what there is.
fn chunks(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos >= data.len() {
            return None;
        }
        let fourcc: [u8; 4] = data.get(pos..pos + 4)?.try_into().ok()?;
        let size = u32le(data, pos + 4)? as usize;
        let start = pos + 8;
        let end = start.saturating_add(size).min(data.len());
        // Payloads are padded to an even size.
        pos = start.saturating_add(size).saturating_add(size & 1);
        Some((fourcc, &data[start..end]))
    })
}

/// The conversion to sRGB that an `ICCP` chunk (section 2.7.1.2) asks for.
fn colour_transform(body: &[u8]) -> Option<crate::colour::Transform> {
    let (_, icc) = chunks(body).find(|(fourcc, _)| fourcc == b"ICCP")?;
    crate::colour::icc_transform(icc)
}

fn u24le(data: &[u8], at: usize) -> u32 {
    u32::from(data[at]) | u32::from(data[at + 1]) << 8 | u32::from(data[at + 2]) << 16
}

pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    let body = body(data)?;
    let mut all = chunks(body);
    let (fourcc, first) = all.next().ok_or(ImageError::Truncated)?;
    match &fourcc {
        b"VP8 " | b"VP8L" => decode_frame(chunks(body)),
        b"VP8X" => {
            let (canvas_w, canvas_h, animated) = extended_header(first)?;
            let colour = colour_transform(body);
            if !animated {
                let mut image = decode_frame(all)?;
                if (image.width, image.height) != (canvas_w, canvas_h) {
                    return Err(ImageError::Invalid("WebP image size differs from the canvas"));
                }
                if let Some(t) = &colour {
                    t.apply(&mut image.rgba);
                }
                // The EXIF chunk comes after the image data.
                let exif = chunks(body).find(|(fourcc, _)| fourcc == b"EXIF");
                let orientation = exif.and_then(|(_, block)| exif::orientation(block)).unwrap_or(1);
                return Ok(exif::orient(image, orientation));
            }
            // Section 2.7.1.1: the first ANMF chunk holds the first frame.
            let (_, anmf) = all.find(|(fourcc, _)| fourcc == b"ANMF").ok_or(ImageError::Truncated)?;
            let mut image = Composer::first(canvas_w, canvas_h, frame(anmf, canvas_w, canvas_h)?)?;
            if let Some(t) = &colour {
                t.apply(&mut image.rgba);
            }
            Ok(image)
        }
        _ => Err(ImageError::Invalid("WebP chunk type")),
    }
}

/// Every frame of an animated WebP (section 2.7.1.1), composited.
pub(crate) fn decode_animation(data: &[u8]) -> Result<Animation, ImageError> {
    let body = body(data)?;
    let mut all = chunks(body);
    let animated = match all.next() {
        Some((fourcc, header)) if &fourcc == b"VP8X" => extended_header(header)?,
        _ => return decode(data).map(Animation::still),
    };
    let (canvas_w, canvas_h, true) = animated else {
        return decode(data).map(Animation::still);
    };
    let mut composer = Composer::new(canvas_w, canvas_h)?;
    // ANIM: background colour (which browsers ignore, as the format allows) and loop count.
    let mut loop_count = 0;
    let mut first = true;
    for (fourcc, chunk) in all {
        match &fourcc {
            b"ANIM" if chunk.len() >= 6 => loop_count = u32::from(u16::from_le_bytes([chunk[4], chunk[5]])),
            b"ANMF" => {
                if !composer.has_room() {
                    break;
                }
                match frame(chunk, canvas_w, canvas_h) {
                    Ok(f) => composer.push(f),
                    Err(e) if first => return Err(e),
                    Err(_) => break,
                }
                first = false;
            }
            _ => {}
        }
    }
    if first {
        return Err(ImageError::Truncated);
    }
    let mut animation = composer.finish(loop_count);
    if let Some(t) = colour_transform(body) {
        for f in &mut animation.frames {
            t.apply(&mut f.image.rgba);
        }
    }
    Ok(animation)
}

/// The chunks after the RIFF header, up to the size the header gives.
fn body(data: &[u8]) -> Result<&[u8], ImageError> {
    let riff_size = u32le(data, 4).ok_or(ImageError::Truncated)? as usize;
    let end = riff_size.saturating_add(8).min(data.len());
    data.get(12..end).ok_or(ImageError::Truncated)
}

/// Section 2.7, the `VP8X` chunk: canvas size, and whether it is animated.
fn extended_header(header: &[u8]) -> Result<(u32, u32, bool), ImageError> {
    if header.len() < 10 {
        return Err(ImageError::Truncated);
    }
    let canvas_w = u24le(header, 4) + 1;
    let canvas_h = u24le(header, 7) + 1;
    check_size(canvas_w, canvas_h)?;
    Ok((canvas_w, canvas_h, header[0] & 0x02 != 0))
}

/// An `ANMF` chunk: the frame's place, duration, blending and disposal,
/// then its image.
fn frame(anmf: &[u8], canvas_w: u32, canvas_h: u32) -> Result<RawFrame, ImageError> {
    if anmf.len() < 16 {
        return Err(ImageError::Truncated);
    }
    let x = 2 * u24le(anmf, 0);
    let y = 2 * u24le(anmf, 3);
    let frame_w = u24le(anmf, 6) + 1;
    let frame_h = u24le(anmf, 9) + 1;
    if x + frame_w > canvas_w || y + frame_h > canvas_h {
        return Err(ImageError::Invalid("WebP frame outside the canvas"));
    }
    let image = decode_frame(chunks(&anmf[16..]))?;
    if (image.width, image.height) != (frame_w, frame_h) {
        return Err(ImageError::Invalid("WebP frame size differs from its header"));
    }
    let flags = anmf[15];
    let delay = u24le(anmf, 12);
    Ok(RawFrame {
        image,
        x,
        y,
        delay_ms: if delay <= 10 { 100 } else { delay },
        blend: flags & 0x02 == 0,
        dispose: if flags & 0x01 != 0 { Dispose::Background } else { Dispose::Keep },
    })
}

/// An image: an optional `ALPH` chunk and a `VP8 ` chunk, or a `VP8L` chunk.
/// Unknown chunks in between are skipped.
fn decode_frame<'a>(chunks: impl Iterator<Item = ([u8; 4], &'a [u8])>) -> Result<Image, ImageError> {
    let mut alpha = None;
    for (fourcc, data) in chunks {
        match &fourcc {
            b"ALPH" => alpha = alpha.or(Some(data)),
            b"VP8L" => {
                let (width, height, argb) = vp8l::decode(data)?;
                let mut image = Image::blank(width, height)?;
                for (out, p) in image.rgba.as_chunks_mut::<4>().0.iter_mut().zip(argb) {
                    out.copy_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
                }
                return Ok(image);
            }
            b"VP8 " => {
                let frame = vp8::decode(data)?;
                let mut image = Image::blank(frame.width as u32, frame.height as u32)?;
                frame.to_rgba(&mut image.rgba);
                if let Some(alpha) = alpha {
                    let plane = decode_alpha(alpha, frame.width, frame.height)?;
                    for (out, a) in image.rgba.as_chunks_mut::<4>().0.iter_mut().zip(plane) {
                        out[3] = a;
                    }
                    for out in image.rgba[frame.rows * frame.width * 4..].as_chunks_mut::<4>().0 {
                        out[3] = 0;
                    }
                }
                return Ok(image);
            }
            _ => {}
        }
    }
    Err(ImageError::Truncated)
}

/// Section 2.7.1.2, the `ALPH` chunk: a header byte, then the alpha values
/// raw or as a headerless VP8L stream, possibly run through a predictive
/// filter.
fn decode_alpha(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>, ImageError> {
    let (&header, body) = data.split_first().ok_or(ImageError::Truncated)?;
    let mut alpha = match header & 3 {
        0 => body.get(..width * height).ok_or(ImageError::Truncated)?.to_vec(),
        1 => vp8l::decode_alpha(body, width, height)?,
        _ => return Err(ImageError::Invalid("WebP alpha compression")),
    };
    let filter = (header >> 2) & 3;
    if filter == 0 {
        return Ok(alpha);
    }
    // The first row predicts from the left, the first column from above,
    // the rest by the filter: left, above, or gradient.
    for x in 1..width {
        alpha[x] = alpha[x].wrapping_add(alpha[x - 1]);
    }
    for y in 1..height {
        let (done, row) = alpha.split_at_mut(y * width);
        let above = &done[(y - 1) * width..];
        row[0] = row[0].wrapping_add(above[0]);
        for x in 1..width {
            let prediction = match filter {
                1 => row[x - 1],
                2 => above[x],
                _ => (i32::from(row[x - 1]) + i32::from(above[x]) - i32::from(above[x - 1])).clamp(0, 255) as u8,
            };
            row[x] = row[x].wrapping_add(prediction);
        }
    }
    Ok(alpha)
}
