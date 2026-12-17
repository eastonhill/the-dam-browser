//! Exif metadata (CIPA DC-008): the Orientation tag, which says how a
//! picture is to be turned for display (CSS `image-orientation: from-image`,
//! the default). JPEG carries Exif in APP1, PNG in `eXIf`, WebP in `EXIF`.

use crate::Image;

/// The orientation (1..=8) in an Exif block, which is a TIFF file, possibly
/// after the `Exif\0\0` header of JPEG's APP1 segment.
pub(crate) fn orientation(block: &[u8]) -> Option<u8> {
    exif_orientation(block.strip_prefix(b"Exif\0\0").unwrap_or(block))
}

/// Find the Orientation tag (0x0112) in the first IFD of an Exif block,
/// which is a little TIFF file.
pub(crate) fn exif_orientation(tiff: &[u8]) -> Option<u8> {
    let big = match tiff.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16at = |at: usize| {
        let b = tiff.get(at..at + 2)?;
        Some(if big { u16::from_be_bytes([b[0], b[1]]) } else { u16::from_le_bytes([b[0], b[1]]) })
    };
    let u32at = |at: usize| {
        Some(if big {
            u32::from(u16at(at)?) << 16 | u32::from(u16at(at + 2)?)
        } else {
            u32::from(u16at(at + 2)?) << 16 | u32::from(u16at(at)?)
        })
    };
    let ifd = u32at(4)? as usize;
    let entries = usize::from(u16at(ifd)?);
    for i in 0..entries {
        let entry = ifd.checked_add(2 + i * 12)?;
        if u16at(entry)? == 0x0112 {
            return u8::try_from(u16at(entry + 8)?).ok().filter(|o| (1..=8).contains(o));
        }
    }
    None
}

/// Apply an Exif orientation (1..=8): which stored row/column is the
/// visual top/left.
pub(crate) fn orient(image: Image, orientation: u8) -> Image {
    if !(2..=8).contains(&orientation) {
        return image;
    }
    let (w, h) = (image.width as usize, image.height as usize);
    // Orientations 5-8 swap the axes.
    let swap = orientation >= 5;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let mut rgba = vec![0u8; image.rgba.len()];
    for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % ow, i / ow);
        let (sx, sy) = match orientation {
            2 => (w - 1 - x, y),
            3 => (w - 1 - x, h - 1 - y),
            4 => (x, h - 1 - y),
            5 => (y, x),
            6 => (y, h - 1 - x),
            7 => (w - 1 - y, h - 1 - x),
            _ => (w - 1 - y, x),
        };
        px.copy_from_slice(&image.rgba[(sy * w + sx) * 4..][..4]);
    }
    Image { width: ow as u32, height: oh as u32, rgba }
}

/// Undo an Exif orientation (`1..=8`) that was previously applied by [`orient`],
/// returning the image in its raw stored pixel orientation (CSS `image-orientation: none`).
pub fn unorient(image: &Image, orientation: u8) -> Image {
    let inv = match orientation {
        6 => 8,
        8 => 6,
        other => other,
    };
    orient(image.clone(), inv)
}

/// Extract the Exif orientation (`1..=8`, defaulting to `1`) from raw encoded
/// image bytes (JPEG APP1, PNG early `eXIf`, WebP `EXIF`, or TIFF).
pub fn sniff_orientation(data: &[u8]) -> u8 {
    match crate::sniff(data) {
        Some(crate::Format::Jpeg) => {
            let mut pos = 2usize;
            while pos + 4 <= data.len() {
                if data[pos] != 0xff {
                    break;
                }
                while pos < data.len() && data[pos] == 0xff {
                    pos += 1;
                }
                if pos >= data.len() {
                    break;
                }
                let marker = data[pos];
                pos += 1;
                if marker == 0xd9 || marker == 0xda {
                    break;
                }
                if (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
                    continue;
                }
                if pos + 2 > data.len() {
                    break;
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if len < 2 || pos + len > data.len() {
                    break;
                }
                let seg = &data[pos + 2..pos + len];
                if marker == 0xe1 && seg.starts_with(b"Exif\0\0") {
                    if let Some(o) = exif_orientation(&seg[6..]) {
                        return o;
                    }
                }
                pos += len;
            }
            1
        }
        Some(crate::Format::Png) => {
            let mut pos = 8usize;
            while pos + 8 <= data.len() {
                let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
                let kind = &data[pos + 4..pos + 8];
                let start = pos + 8;
                let end = start.saturating_add(len).min(data.len());
                if kind == b"IDAT" || kind == b"IEND" {
                    break;
                }
                if kind == b"eXIf" {
                    return orientation(&data[start..end]).unwrap_or(1);
                }
                pos = end.saturating_add(4);
            }
            1
        }
        Some(crate::Format::WebP) => {
            let mut pos = 12usize;
            while pos + 8 <= data.len() {
                let kind = &data[pos..pos + 4];
                let len = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
                let start = pos + 8;
                let end = start.saturating_add(len).min(data.len());
                if kind == b"EXIF" {
                    return orientation(&data[start..end]).unwrap_or(1);
                }
                pos = end.saturating_add(len & 1);
            }
            1
        }
        Some(crate::Format::Tiff) => exif_orientation(data).unwrap_or(1),
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unorient_roundtrips_all_orientations() {
        let mut rgba = Vec::with_capacity(2 * 3 * 4);
        for i in 0u8..6 {
            rgba.extend_from_slice(&[i * 40, i * 30, i * 20, 255]);
        }
        let orig = Image { width: 2, height: 3, rgba };
        for o in 1..=8 {
            let turned = orient(orig.clone(), o);
            let back = unorient(&turned, o);
            assert_eq!(back, orig, "round-trip failed for orientation {o}");
        }
    }
}
