//! Exif orientation in PNG (`eXIf`) and WebP (`EXIF`), as for JPEG.

use slop_image::{Image, decode};
use std::path::PathBuf;

/// A TIFF block with one IFD holding just the Orientation tag.
fn tiff(orientation: u16, big_endian: bool) -> Vec<u8> {
    let u16b = |v: u16| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
    let u32b = |v: u32| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
    let mut t = if big_endian { b"MM".to_vec() } else { b"II".to_vec() };
    t.extend(u16b(42));
    t.extend(u32b(8));
    t.extend(u16b(1));
    t.extend(u16b(0x0112));
    t.extend(u16b(3));
    t.extend(u32b(1));
    t.extend(u16b(orientation));
    t.extend([0, 0]);
    t.extend(u32b(0));
    t
}

fn chunk(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut c = (body.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(kind);
    c.extend_from_slice(body);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(body);
    c.extend_from_slice(&slop_deflate::crc32(&crc_input).to_be_bytes());
    c
}

/// A 3x2 RGBA PNG with pixels A B C / D E F, and an eXIf chunk.
fn png(exif: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in 0..2u8 {
        raw.push(0);
        for col in 0..3u8 {
            raw.extend_from_slice(&[row * 3 + col, 0, 0, 255]);
        }
    }
    let mut p = b"\x89PNG\r\n\x1a\n".to_vec();
    p.extend(chunk(b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    p.extend(chunk(b"eXIf", exif));
    p.extend(chunk(b"IDAT", &slop_deflate::zlib_compress(&raw)));
    p.extend(chunk(b"IEND", &[]));
    p
}

/// The red channels of an image, row by row.
fn reds(image: &Image) -> Vec<Vec<u8>> {
    image.rgba.chunks(image.width as usize * 4).map(|row| row.iter().step_by(4).copied().collect()).collect()
}

#[test]
fn png_exif_orientation() {
    // Orientation 6: turned a quarter clockwise.
    let image = decode(&png(&tiff(6, false))).unwrap();
    assert_eq!((image.width, image.height), (2, 3));
    assert_eq!(reds(&image), [[3, 0], [4, 1], [5, 2]]);
    // Big-endian, upside down.
    let image = decode(&png(&tiff(3, true))).unwrap();
    assert_eq!(reds(&image), [[5, 4, 3], [2, 1, 0]]);
    // Mirrored, with the JPEG-style header in front.
    let mut prefixed = b"Exif\0\0".to_vec();
    prefixed.extend(tiff(2, false));
    assert_eq!(reds(&decode(&png(&prefixed)).unwrap()), [[2, 1, 0], [5, 4, 3]]);
    // Nonsense is ignored.
    assert_eq!(reds(&decode(&png(&tiff(9, false))).unwrap()), [[0, 1, 2], [3, 4, 5]]);
    assert_eq!(reds(&decode(&png(b"junk")).unwrap()), [[0, 1, 2], [3, 4, 5]]);
}

fn riff_chunk(fourcc: &[u8], body: &[u8]) -> Vec<u8> {
    let mut c = fourcc.to_vec();
    c.extend_from_slice(&(body.len() as u32).to_le_bytes());
    c.extend_from_slice(body);
    if body.len() % 2 == 1 {
        c.push(0);
    }
    c
}

#[test]
fn webp_exif_orientation() {
    let still = std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/webp_lossless_alpha.webp"))
        .unwrap();
    let plain = decode(&still).unwrap();
    let (w, h) = (plain.width, plain.height);
    let len = u32::from_le_bytes(still[16..20].try_into().unwrap()) as usize;
    let mut vp8x = vec![0x08, 0, 0, 0];
    vp8x.extend_from_slice(&(w - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(h - 1).to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    body.extend(riff_chunk(b"VP8X", &vp8x));
    body.extend(riff_chunk(b"VP8L", &still[20..20 + len]));
    body.extend(riff_chunk(b"EXIF", &tiff(8, false)));
    let mut file = b"RIFF".to_vec();
    file.extend_from_slice(&(body.len() as u32).to_le_bytes());
    file.extend(body);

    // Orientation 8: turned a quarter counter-clockwise.
    let image = decode(&file).unwrap();
    assert_eq!((image.width, image.height), (h, w));
    for y in 0..w as usize {
        for x in 0..h as usize {
            let (sx, sy) = (w as usize - 1 - y, x);
            assert_eq!(
                image.rgba[(y * h as usize + x) * 4..][..4],
                plain.rgba[(sy * w as usize + sx) * 4..][..4],
                "({x}, {y})"
            );
        }
    }
}
