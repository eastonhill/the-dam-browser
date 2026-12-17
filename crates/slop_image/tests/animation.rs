//! Animated GIF, APNG and WebP: disposal, blending, delays and loop counts,
//! with files assembled here.

use slop_image::{Image, decode, decode_animation};
use std::path::PathBuf;

fn data(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

fn px(image: &Image, x: usize, y: usize) -> [u8; 4] {
    image.rgba[(y * image.width as usize + x) * 4..][..4].try_into().unwrap()
}

// ------------------------------------------------------------------- GIF

/// LZW data that keeps the codes at their initial width by clearing often.
fn lzw(indices: &[u8]) -> Vec<u8> {
    let (min, width) = (2u8, 3u32);
    let (mut acc, mut n, mut bytes) = (0u32, 0u32, Vec::new());
    let mut codes = Vec::new();
    for chunk in indices.chunks(2) {
        codes.push(4);
        codes.extend(chunk.iter().map(|&i| u32::from(i)));
    }
    codes.push(5);
    for code in codes {
        acc |= code << n;
        n += width;
        while n >= 8 {
            bytes.push(acc as u8);
            acc >>= 8;
            n -= 8;
        }
    }
    if n > 0 {
        bytes.push(acc as u8);
    }
    let mut out = vec![min, bytes.len() as u8];
    out.extend(bytes);
    out.push(0);
    out
}

/// Graphic control extension, then an image.
fn gif_frame(delay: u16, disposal: u8, transparent: Option<u8>, rect: (u16, u16, u16, u16), indices: &[u8]) -> Vec<u8> {
    let mut b = vec![0x21, 0xf9, 4, disposal << 2 | u8::from(transparent.is_some())];
    b.extend_from_slice(&delay.to_le_bytes());
    b.extend_from_slice(&[transparent.unwrap_or(0), 0, 0x2c]);
    for v in [rect.0, rect.1, rect.2, rect.3] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.push(0);
    b.extend(lzw(indices));
    b
}

const BLACK: [u8; 4] = [0, 0, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const CLEAR: [u8; 4] = [0, 0, 0, 0];

#[test]
fn gif_disposal_delays_and_loops() {
    let mut g = b"GIF89a\x04\x00\x02\x00\x81\x00\x00".to_vec();
    g.extend_from_slice(&[0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 255, 0]);
    // Play four times: the first and three repetitions.
    g.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x03\x00\x00");
    g.extend(gif_frame(5, 2, None, (0, 0, 4, 2), &[1; 8]));
    g.extend(gif_frame(0, 3, Some(0), (1, 0, 2, 1), &[2, 0]));
    g.extend(gif_frame(20, 0, None, (0, 1, 1, 1), &[3]));
    g.push(0x3b);

    let anim = decode_animation(&g).unwrap();
    assert_eq!((anim.width, anim.height, anim.loop_count), (4, 2, 4));
    assert_eq!(anim.frames.len(), 3);
    let delays: Vec<u32> = anim.frames.iter().map(|f| f.delay_ms).collect();
    // A zero delay is shown for 100 ms, as browsers do.
    assert_eq!(delays, [50, 100, 200]);
    let [f0, f1, f2] = [&anim.frames[0].image, &anim.frames[1].image, &anim.frames[2].image];
    assert!(f0.rgba.as_chunks::<4>().0.iter().all(|p| *p == WHITE));
    // The first frame was disposed of to the background (transparent);
    // the second's transparent pixel shows that.
    assert_eq!([px(f1, 0, 0), px(f1, 1, 0), px(f1, 2, 0), px(f1, 3, 1)], [CLEAR, RED, CLEAR, CLEAR]);
    // The second is restored to what came before it.
    assert_eq!([px(f2, 0, 1), px(f2, 1, 0), px(f2, 0, 0)], [GREEN, CLEAR, CLEAR]);
    assert_eq!(decode(&g).unwrap(), anim.frames[0].image);

    // Without a NETSCAPE2.0 extension, once; with zero repetitions, forever.
    let start = g.windows(3).position(|w| w == b"\x21\xff\x0b").unwrap();
    let mut once = g.clone();
    once.drain(start..start + 19);
    assert_eq!(decode_animation(&once).unwrap().loop_count, 1);
    let mut forever = g.clone();
    forever[start + 16] = 0;
    assert_eq!(decode_animation(&forever).unwrap().loop_count, 0);

    // Cut off inside the third frame: the first two remain.
    let cut = decode_animation(&g[..g.len() - 8]).unwrap();
    assert_eq!(cut.frames.len(), 2);
    let _ = BLACK;
}

#[test]
fn gif_fixture_has_all_its_frames() {
    let g = data("gif_animated.gif");
    let anim = decode_animation(&g).unwrap();
    assert_eq!(anim.frames.len(), 3);
    assert_eq!(anim.loop_count, 0);
    assert_eq!(anim.frames[0].image, decode(&g).unwrap());
    assert!(anim.frames.iter().all(|f| f.delay_ms == 100));
    assert_ne!(anim.frames[0].image, anim.frames[1].image);
}

// ------------------------------------------------------------------- APNG

fn chunk(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut c = (body.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(kind);
    c.extend_from_slice(body);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(body);
    c.extend_from_slice(&slop_deflate::crc32(&crc_input).to_be_bytes());
    c
}

/// Zlib data of RGBA rows, unfiltered.
fn rgba_rows(w: usize, pixels: &[[u8; 4]]) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in pixels.chunks(w) {
        raw.push(0);
        raw.extend(row.iter().flatten());
    }
    slop_deflate::zlib_compress(&raw)
}

fn fctl(seq: u32, (w, h, x, y): (u32, u32, u32, u32), (num, den): (u16, u16), dispose: u8, blend: u8) -> Vec<u8> {
    let mut b = Vec::new();
    for v in [seq, w, h, x, y] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&num.to_be_bytes());
    b.extend_from_slice(&den.to_be_bytes());
    b.extend_from_slice(&[dispose, blend]);
    chunk(b"fcTL", &b)
}

fn fdat(seq: u32, zlib: &[u8]) -> Vec<u8> {
    let mut b = seq.to_be_bytes().to_vec();
    b.extend_from_slice(zlib);
    chunk(b"fdAT", &b)
}

#[test]
fn apng_frames_blend_and_dispose() {
    let blue = [0, 0, 255, 255];
    let half_green = [0, 255, 0, 128];
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    png.extend(chunk(b"acTL", &[0, 0, 0, 3, 0, 0, 0, 2]));
    // The default image is not part of the animation.
    png.extend(chunk(b"IDAT", &rgba_rows(2, &[blue; 4])));
    png.extend(fctl(0, (2, 2, 0, 0), (3, 10), 0, 0));
    png.extend(fdat(1, &rgba_rows(2, &[RED; 4])));
    png.extend(fctl(2, (1, 1, 1, 1), (1, 4), 2, 1));
    png.extend(fdat(3, &rgba_rows(1, &[half_green])));
    png.extend(fctl(4, (1, 1, 0, 0), (1, 0), 0, 0));
    png.extend(fdat(5, &rgba_rows(1, &[WHITE])));
    png.extend(chunk(b"IEND", &[]));

    // A browser shows the first frame, not the default image.
    assert!(decode(&png).unwrap().rgba.as_chunks::<4>().0.iter().all(|p| *p == RED));

    let anim = decode_animation(&png).unwrap();
    assert_eq!(anim.loop_count, 2);
    let delays: Vec<u32> = anim.frames.iter().map(|f| f.delay_ms).collect();
    // A zero denominator means hundredths; APNG preserves 10 ms (1/100 s) without GIF's 100 ms floor.
    assert_eq!(delays, [300, 250, 10]);
    let [f0, f1, f2] = [&anim.frames[0].image, &anim.frames[1].image, &anim.frames[2].image];
    assert_eq!(px(f0, 1, 1), RED);
    // Half-transparent green over red.
    assert_eq!(px(f1, 1, 1), [127, 128, 0, 255]);
    assert_eq!(px(f1, 0, 0), RED);
    // The second frame is undone; the third replaces one pixel.
    assert_eq!([px(f2, 0, 0), px(f2, 1, 1)], [WHITE, RED]);

    // Without acTL it is a still image: the default one.
    let start = png.windows(4).position(|w| w == b"acTL").unwrap() - 4;
    let mut still = png.clone();
    still.drain(start..start + 20);
    assert_eq!(px(&decode(&still).unwrap(), 0, 0), blue);
    assert!(!decode_animation(&still).unwrap().is_animated());
}

#[test]
fn apng_frame_outside_the_canvas_leaves_a_still_image() {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    png.extend(chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]));
    png.extend(chunk(b"IDAT", &rgba_rows(2, &[GREEN; 4])));
    png.extend(fctl(0, (2, 2, 1, 0), (1, 10), 0, 0));
    png.extend(fdat(1, &rgba_rows(2, &[RED; 4])));
    png.extend(chunk(b"IEND", &[]));
    assert_eq!(px(&decode(&png).unwrap(), 0, 0), GREEN);
    assert_eq!(decode_animation(&png).unwrap().frames.len(), 1);
}

#[test]
fn apng_third_edition_ordering_sequence_and_zero_length_fdat() {
    // 1. fcTL before acTL (both before IDAT) is valid per APNG 3rd Ed.
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    png.extend(fctl(0, (2, 2, 0, 0), (0, 100), 2, 0)); // delay_num=0 -> 10ms; first-frame PREVIOUS -> BACKGROUND
    png.extend(chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 1]));
    png.extend(chunk(b"IDAT", &rgba_rows(2, &[RED; 4])));
    png.extend(fctl(1, (1, 1, 0, 0), (1, 100), 0, 0)); // SOURCE blend
    let z = rgba_rows(1, &[[0, 255, 0, 2]]);
    let (z1, z2) = z.split_at(z.len() / 2);
    png.extend(fdat(2, z1));
    png.extend(fdat(3, &[])); // zero-length fdAT chunk
    png.extend(fdat(4, z2));
    png.extend(chunk(b"IEND", &[]));

    let anim = decode_animation(&png).unwrap();
    assert_eq!(anim.frames.len(), 2);
    assert_eq!(anim.loop_count, 1);
    assert_eq!(anim.frames[0].delay_ms, 10);
    assert_eq!(anim.frames[1].delay_ms, 10);
    assert_eq!(px(&anim.frames[0].image, 0, 0), RED);
    // Frame 0 had DISPOSE_OP_PREVIOUS -> treated as BACKGROUND, so (1,1) is cleared and (0,0) has nearly-transparent green.
    assert_eq!(px(&anim.frames[1].image, 0, 0), [0, 255, 0, 2]);
    assert_eq!(px(&anim.frames[1].image, 1, 1), CLEAR);

    // 2. Sequence number gap falls back to static IDAT.
    let mut bad_seq = b"\x89PNG\r\n\x1a\n".to_vec();
    bad_seq.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    bad_seq.extend(chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]));
    bad_seq.extend(chunk(b"IDAT", &rgba_rows(2, &[GREEN; 4])));
    bad_seq.extend(fctl(0, (2, 2, 0, 0), (1, 10), 0, 0));
    bad_seq.extend(fdat(2, &rgba_rows(2, &[RED; 4]))); // gap: expected 1, got 2
    bad_seq.extend(chunk(b"IEND", &[]));
    assert_eq!(px(&decode(&bad_seq).unwrap(), 0, 0), GREEN);
    assert!(!decode_animation(&bad_seq).unwrap().is_animated());

    // 3. acTL.num_frames == 0 falls back to static IDAT.
    let mut zero_frames = b"\x89PNG\r\n\x1a\n".to_vec();
    zero_frames.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]));
    zero_frames.extend(chunk(b"acTL", &[0, 0, 0, 0, 0, 0, 0, 0]));
    zero_frames.extend(chunk(b"IDAT", &rgba_rows(2, &[GREEN; 4])));
    zero_frames.extend(fctl(0, (2, 2, 0, 0), (1, 10), 0, 0));
    zero_frames.extend(fdat(1, &rgba_rows(2, &[RED; 4])));
    zero_frames.extend(chunk(b"IEND", &[]));
    assert_eq!(px(&decode(&zero_frames).unwrap(), 0, 0), GREEN);
    assert!(!decode_animation(&zero_frames).unwrap().is_animated());
}

#[test]
fn apng_fdat_16bit_1bit_plte_and_8bit_gray() {
    // 1-bit PLTE + tRNS with acTL after PLTE/tRNS (as in WPT 038.png).
    let mut plte_png = b"\x89PNG\r\n\x1a\n".to_vec();
    plte_png.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 1, 3, 0, 0, 0]));
    plte_png.extend(chunk(b"PLTE", &[255, 0, 0, 0, 255, 0]));
    plte_png.extend(chunk(b"tRNS", &[255, 128]));
    plte_png.extend(chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 1]));
    plte_png.extend(chunk(b"IDAT", &slop_deflate::zlib_compress(&[0, 0x00]))); // index 0, 0
    plte_png.extend(fctl(0, (2, 1, 0, 0), (1, 10), 0, 0));
    plte_png.extend(fdat(1, &slop_deflate::zlib_compress(&[0, 0x00])));
    plte_png.extend(fctl(2, (2, 1, 0, 0), (1, 10), 0, 1)); // OVER
    plte_png.extend(fdat(3, &slop_deflate::zlib_compress(&[0, 0xc0]))); // index 1, 1
    plte_png.extend(chunk(b"IEND", &[]));
    let anim = decode_animation(&plte_png).unwrap();
    assert_eq!(anim.frames.len(), 2);
    assert_eq!(px(&anim.frames[0].image, 0, 0), RED);
    // Green (alpha 128) OVER Red (alpha 255) = [127, 128, 0, 255].
    assert_eq!(px(&anim.frames[1].image, 0, 0), [127, 128, 0, 255]);

    // 8-bit grayscale with sub-rectangle fdAT.
    let mut gray_png = b"\x89PNG\r\n\x1a\n".to_vec();
    gray_png.extend(chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 0, 0, 0, 0]));
    gray_png.extend(chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 1]));
    gray_png.extend(chunk(b"IDAT", &slop_deflate::zlib_compress(&[0, 0, 0])));
    gray_png.extend(fctl(0, (2, 1, 0, 0), (1, 10), 0, 0));
    gray_png.extend(fdat(1, &slop_deflate::zlib_compress(&[0, 128, 128])));
    gray_png.extend(fctl(2, (1, 1, 1, 0), (1, 10), 0, 0));
    gray_png.extend(fdat(3, &slop_deflate::zlib_compress(&[0, 255])));
    gray_png.extend(chunk(b"IEND", &[]));
    let anim = decode_animation(&gray_png).unwrap();
    assert_eq!(px(&anim.frames[1].image, 0, 0), [128, 128, 128, 255]);
    assert_eq!(px(&anim.frames[1].image, 1, 0), WHITE);
}

#[test]
fn progressive_adam7_truncated_non_multiple_of_8() {
    // Build a 3x5 interlaced 8-bit RGB PNG with a stored zlib stream truncated after pass 1.
    // Pass 1 of 3x5 has 1x1 pixel at (0,0) = 4 bytes (filter 0 + RGB).
    // Pass 2 is empty for width=3.
    let pass1_rgb = [0x3c, 0xfd, 0xe6];
    let mut raw = vec![0, pass1_rgb[0], pass1_rgb[1], pass1_rgb[2]];
    // Add 3 bytes of pass 3 (incomplete 4-byte scanline) to mimic WPT RGB_3x5-trunc1.png.
    raw.extend_from_slice(&[0, 0x33, 0x5f]);
    let mut zlib = vec![0x08, 0x99, 0x01, 55, 0, !55u8, 0xff];
    zlib.extend_from_slice(&raw);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 5, 8, 2, 0, 0, 1]));
    // Write a truncated IDAT chunk (declared length 66, only zlib.len() bytes present).
    png.extend_from_slice(&66u32.to_be_bytes());
    png.extend_from_slice(b"IDAT");
    png.extend_from_slice(&zlib);

    let img = decode(&png).unwrap();
    assert_eq!((img.width, img.height), (3, 5));
    // Pixel (0,0) has its exact pass 1 colour, and block replication fills the 3x5 block.
    assert_eq!(px(&img, 0, 0), [0x3c, 0xfd, 0xe6, 255]);
    assert_eq!(px(&img, 2, 4), [0x3c, 0xfd, 0xe6, 255]);
}

// ------------------------------------------------------------------- WebP

fn riff_chunk(fourcc: &[u8], body: &[u8]) -> Vec<u8> {
    let mut c = fourcc.to_vec();
    c.extend_from_slice(&(body.len() as u32).to_le_bytes());
    c.extend_from_slice(body);
    if body.len() % 2 == 1 {
        c.push(0);
    }
    c
}

fn u24(v: u32) -> [u8; 3] {
    [v as u8, (v >> 8) as u8, (v >> 16) as u8]
}

#[test]
fn webp_frames_blend_and_dispose() {
    // A lossless image with alpha, used for every frame.
    let still = data("webp_lossless_alpha.webp");
    let vp8l_len = u32::from_le_bytes(still[16..20].try_into().unwrap()) as usize;
    let vp8l = riff_chunk(b"VP8L", &still[20..20 + vp8l_len]);
    let s = decode(&still).unwrap();
    let (w, h) = (s.width, s.height);
    let (cw, ch) = (w + 4, h + 2);

    let anmf = |x: u32, y: u32, duration: u32, flags: u8| {
        let mut b = Vec::new();
        b.extend(u24(x / 2));
        b.extend(u24(y / 2));
        b.extend(u24(w - 1));
        b.extend(u24(h - 1));
        b.extend(u24(duration));
        b.push(flags);
        b.extend_from_slice(&vp8l);
        riff_chunk(b"ANMF", &b)
    };
    let mut vp8x = vec![0x02 | 0x10, 0, 0, 0];
    vp8x.extend(u24(cw - 1));
    vp8x.extend(u24(ch - 1));
    let mut body = b"WEBP".to_vec();
    body.extend(riff_chunk(b"VP8X", &vp8x));
    body.extend(riff_chunk(b"ANIM", &[0xff, 0xff, 0xff, 0xff, 7, 0]));
    // No blending, dispose to background; blending; no blending.
    body.extend(anmf(0, 0, 80, 0x03));
    body.extend(anmf(4, 2, 0, 0x00));
    body.extend(anmf(2, 0, 30, 0x02));
    let mut file = b"RIFF".to_vec();
    file.extend_from_slice(&(body.len() as u32).to_le_bytes());
    file.extend(body);

    let anim = decode_animation(&file).unwrap();
    assert_eq!((anim.width, anim.height, anim.loop_count), (cw, ch, 7));
    let delays: Vec<u32> = anim.frames.iter().map(|f| f.delay_ms).collect();
    assert_eq!(delays, [80, 100, 30]);

    // Expected canvases, built by copying the still image about.
    let place = |canvas: &mut Image, x: usize, y: usize| {
        for row in 0..h as usize {
            let src = &s.rgba[row * w as usize * 4..][..w as usize * 4];
            let at = ((y + row) * cw as usize + x) * 4;
            canvas.rgba[at..at + w as usize * 4].copy_from_slice(src);
        }
    };
    let blank = Image { width: cw, height: ch, rgba: vec![0; (cw * ch * 4) as usize] };
    let mut e0 = blank.clone();
    place(&mut e0, 0, 0);
    // The first frame is disposed of; blending onto transparency is a copy.
    let mut e1 = blank.clone();
    place(&mut e1, 4, 2);
    let mut e2 = e1.clone();
    place(&mut e2, 2, 0);
    // Colour does not matter where alpha is zero.
    let norm = |i: &Image| -> Vec<[u8; 4]> {
        i.rgba.as_chunks::<4>().0.iter().map(|p| if p[3] == 0 { [0; 4] } else { *p }).collect()
    };
    assert!(norm(&anim.frames[0].image) == norm(&e0));
    assert!(norm(&anim.frames[1].image) == norm(&e1));
    assert!(norm(&anim.frames[2].image) == norm(&e2));
    assert!(norm(&decode(&file).unwrap()) == norm(&e0));
}

#[test]
fn webp_fixture_has_all_its_frames() {
    let file = data("webp_anim.webp");
    let anim = decode_animation(&file).unwrap();
    assert_eq!(anim.frames.len(), 3);
    assert_eq!(anim.loop_count, 0);
    assert_eq!(anim.frames[0].image, decode(&file).unwrap());
}

#[test]
fn still_images_have_one_frame() {
    for name in ["jpeg_444.jpg", "bmp_24.bmp", "png_apng.png", "webp_lossy_q90.webp"] {
        let file = data(name);
        let anim = decode_animation(&file).unwrap();
        assert_eq!(anim.frames.len(), if name == "png_apng.png" { 2 } else { 1 }, "{name}");
        assert_eq!(anim.frames[0].image, decode(&file).unwrap(), "{name}");
    }
}
