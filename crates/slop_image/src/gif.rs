//! GIF (GIF89a specification): every frame, composited as browsers do.

use crate::anim::{Animation, Composer, Dispose, RawFrame};
use crate::{Image, ImageError, check_size, u16le};

/// The first frame, on its own.
pub(crate) fn decode(data: &[u8]) -> Result<Image, ImageError> {
    let mut first = None;
    frames(data, &mut |frame, width, height| {
        first = Some(Composer::first(width, height, frame));
        false
    })?;
    first.ok_or(ImageError::Invalid("GIF without an image"))?
}

pub(crate) fn decode_animation(data: &[u8]) -> Result<Animation, ImageError> {
    let mut composer = None;
    let mut error = None;
    let (_, _, loop_count) = frames(data, &mut |frame, width, height| {
        let c = match &mut composer {
            Some(c) => c,
            None => match Composer::new(width, height) {
                Ok(c) => composer.insert(c),
                Err(e) => {
                    error = Some(e);
                    return false;
                }
            },
        };
        if !c.has_room() {
            return false;
        }
        c.push(frame);
        true
    })?;
    match (composer, error) {
        (_, Some(e)) => Err(e),
        (Some(c), None) => Ok(c.finish(loop_count)),
        (None, None) => Err(ImageError::Invalid("GIF without an image")),
    }
}

/// Walk the blocks of a GIF, handing each frame and the screen size to
/// `each` until it returns false. Returns the screen size (grown to fit the first frame, as in
/// browsers) and how many times the animation plays (0: forever).
/// Damage after the first frame ends the walk quietly.
fn frames(data: &[u8], each: &mut dyn FnMut(RawFrame, u32, u32) -> bool) -> Result<(u32, u32, u32), ImageError> {
    // Logical screen descriptor (section 18).
    let (Some(screen_w), Some(screen_h), Some(&flags)) = (u16le(data, 6), u16le(data, 8), data.get(10)) else {
        return Err(ImageError::Truncated);
    };
    let (mut width, mut height) = (usize::from(screen_w), usize::from(screen_h));
    let mut pos = 13;
    let mut global: &[u8] = &[];
    if flags & 0x80 != 0 {
        let len = 3 << ((flags & 7) + 1);
        global = data.get(pos..pos + len).ok_or(ImageError::Truncated)?;
        pos += len;
    }

    // Without a NETSCAPE2.0 extension the animation plays once.
    let mut loop_count = 1;
    let mut count = 0;
    // From the graphic control extension (section 23), for the next image only.
    let (mut transparent, mut delay, mut disposal) = (None, 0u32, 0u8);
    let fail = |count: usize, e: ImageError| if count == 0 { Err(e) } else { Ok(()) };
    loop {
        let Some(&block) = data.get(pos) else {
            fail(count, ImageError::Truncated)?;
            break;
        };
        match block {
            // Extension: label, then data sub-blocks.
            0x21 => {
                match data.get(pos + 1..pos + 7) {
                    Some(&[0xf9, 4, gflags, lo, hi, index]) => {
                        transparent = (gflags & 1 != 0).then_some(index);
                        delay = u32::from(u16::from_le_bytes([lo, hi])) * 10;
                        disposal = (gflags >> 2) & 7;
                    }
                    // Application extension: NETSCAPE2.0 (or ANIMEXTS1.0)
                    // with sub-block 1 giving the number of repetitions.
                    Some(&[0xff, 11, ..]) => {
                        if let Some(&[3, 1, lo, hi]) = data.get(pos + 14..pos + 18)
                            && matches!(data.get(pos + 3..pos + 14), Some(b"NETSCAPE2.0" | b"ANIMEXTS1.0"))
                        {
                            let n = u32::from(u16::from_le_bytes([lo, hi]));
                            loop_count = if n == 0 { 0 } else { n + 1 };
                        }
                    }
                    _ => {}
                }
                pos += 2;
                loop {
                    let Some(&len) = data.get(pos) else { break };
                    pos += 1 + usize::from(len);
                    if len == 0 {
                        break;
                    }
                }
            }
            0x2c => {
                let frame = match image(data, &mut pos, global, transparent, count == 0) {
                    Ok(f) => f,
                    Err(e) => {
                        fail(count, e)?;
                        break;
                    }
                };
                let (fw, fh, left, top, pixels) = frame;
                if count == 0 {
                    width = width.max(fw + left);
                    height = height.max(fh + top);
                    check_size(width.min(65535) as u32, height.min(65535) as u32)?;
                }
                count += 1;
                let dispose = match disposal {
                    2 => Dispose::Background,
                    3 => Dispose::Previous,
                    _ => Dispose::Keep,
                };
                let raw = RawFrame {
                    image: Image { width: fw as u32, height: fh as u32, rgba: pixels },
                    x: left as u32,
                    y: top as u32,
                    delay_ms: if delay <= 10 { 100 } else { delay },
                    blend: true,
                    dispose,
                };
                (transparent, delay, disposal) = (None, 0, 0);
                if !each(raw, width.min(65535) as u32, height.min(65535) as u32) {
                    break;
                }
            }
            0x3b => {
                fail(count, ImageError::Invalid("GIF without an image"))?;
                break;
            }
            _ => {
                fail(count, ImageError::Invalid("GIF block type"))?;
                break;
            }
        }
    }
    Ok((width.min(65535) as u32, height.min(65535) as u32, loop_count))
}

/// An image descriptor (section 20) at `pos` and its data, as the frame's
/// size, position and RGBA pixels (transparent where the transparent index is).
fn image(
    data: &[u8],
    pos: &mut usize,
    global: &[u8],
    transparent: Option<u8>,
    first: bool,
) -> Result<(usize, usize, usize, usize, Vec<u8>), ImageError> {
    let desc = data.get(*pos..*pos + 10).ok_or(ImageError::Truncated)?;
    let le = |i: usize| usize::from(u16::from_le_bytes([desc[i], desc[i + 1]]));
    let (left, top, fw, fh, fflags) = (le(1), le(3), le(5), le(7), desc[9]);
    *pos += 10;
    let mut palette = global;
    if fflags & 0x80 != 0 {
        let len = 3 << ((fflags & 7) + 1);
        palette = data.get(*pos..*pos + len).ok_or(ImageError::Truncated)?;
        *pos += len;
    }
    check_size(fw.max(1) as u32, fh.max(1) as u32)?;
    let min_code = *data.get(*pos).ok_or(ImageError::Truncated)?;
    *pos += 1;
    let mut lzw = Vec::new();
    while let Some(&len) = data.get(*pos) {
        *pos += 1;
        if len == 0 {
            break;
        }
        let end = (*pos + usize::from(len)).min(data.len());
        lzw.extend_from_slice(&data[*pos..end]);
        *pos = end;
    }
    if !first && lzw.is_empty() {
        return Err(ImageError::Truncated);
    }
    let indices = unlzw(&lzw, min_code, fw * fh)?;

    // Interlaced frames store rows 0, 8, 16..., then 4, 12..., 2, 6..., 1, 3... (appendix E).
    let rows: Vec<usize> = if fflags & 0x40 != 0 {
        [(0, 8), (4, 8), (2, 4), (1, 2)].iter().flat_map(|&(start, step)| (start..fh).step_by(step)).collect()
    } else {
        (0..fh).collect()
    };
    // Pixels the data does not reach stay transparent.
    let mut rgba = vec![0u8; fw * fh * 4];
    for (src, &row) in indices.chunks(fw.max(1)).zip(&rows) {
        for (x, &index) in src.iter().enumerate() {
            if transparent == Some(index) {
                continue;
            }
            let i = usize::from(index) * 3;
            let rgb = palette.get(i..i + 3).unwrap_or(&[0, 0, 0]);
            rgba[(row * fw + x) * 4..][..4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    Ok((fw, fh, left, top, rgba))
}

/// Variable-code-size LZW (appendix F). Returns at most `count` palette
/// indices; a damaged stream gives the pixels before the damage.
fn unlzw(data: &[u8], min_code: u8, count: usize) -> Result<Vec<u8>, ImageError> {
    if !(1..=11).contains(&min_code) {
        return Err(ImageError::Invalid("GIF LZW code size"));
    }
    let clear = 1usize << min_code;
    let end = clear + 1;
    // Each code is its prefix code plus one byte; `first` caches a string's first byte.
    let mut prefix = [0u16; 4096];
    let mut suffix = [0u8; 4096];
    let mut first = [0u8; 4096];
    let mut length = [0u16; 4096];
    for i in 0..clear.min(256) {
        suffix[i] = i as u8;
        first[i] = i as u8;
        length[i] = 1;
    }
    let mut out = Vec::with_capacity(count);
    let mut next = end + 1;
    let mut width = u32::from(min_code) + 1;
    let mut prev: Option<usize> = None;
    let (mut bits, mut nbits) = (0u32, 0u32);
    for &byte in data {
        bits |= u32::from(byte) << nbits;
        nbits += 8;
        while nbits >= width {
            let code = (bits & ((1 << width) - 1)) as usize;
            bits >>= width;
            nbits -= width;
            if code == clear {
                next = end + 1;
                width = u32::from(min_code) + 1;
                prev = None;
                continue;
            }
            if code == end || out.len() >= count {
                return Ok(out);
            }
            let emit = match prev {
                None if code < clear => code,
                Some(p) if code <= next => {
                    // Add prev + first byte of this string. A code not yet in
                    // the table can only be that very entry.
                    if next < 4096 {
                        prefix[next] = p as u16;
                        suffix[next] = first[if code < next { code } else { p }];
                        first[next] = first[p];
                        length[next] = length[p] + 1;
                        next += 1;
                        if next == 1 << width && width < 12 {
                            width += 1;
                        }
                    } else if code == next {
                        return Ok(out);
                    }
                    code
                }
                _ => return Ok(out),
            };
            // Write the string back to front by walking the prefix chain.
            let len = usize::from(length[emit]);
            let start = out.len();
            out.resize(start + len, 0);
            let mut c = emit;
            for slot in out[start..].iter_mut().rev() {
                *slot = suffix[c];
                c = usize::from(prefix[c]);
            }
            out.truncate(count);
            prev = Some(emit);
        }
    }
    Ok(out)
}
