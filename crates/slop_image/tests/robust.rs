//! Malformed input: nothing may panic, hang or allocate absurdly, and
//! damaged files should still show what they can.

use slop_image::{Format, Image, ImageError, decode, decode_animation, sniff};
use std::path::PathBuf;

fn data(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

fn all_fixtures() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if !name.ends_with(".rgba") && !name.ends_with(".py") {
            out.push((name, std::fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

/// Runs `test` on every fixture, the fixtures shared out over the
/// machine's threads (hundreds of files, each cut or mutated hundreds of
/// times, took minutes on one thread). A failed assertion in any of them
/// fails the test.
fn for_each_fixture(test: impl Fn(&str, &[u8]) + Sync) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixtures = all_fixtures();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some((name, bytes)) = fixtures.get(next.fetch_add(1, Ordering::Relaxed)) {
                    test(name, bytes);
                }
            });
        }
    });
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize
    }
}

/// Whatever comes back must be self-consistent.
fn check(result: Result<Image, ImageError>) {
    if let Ok(image) = result {
        assert!(image.width > 0 && image.height > 0);
        assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4);
    }
}

/// Both the still image and the animation must be self-consistent.
fn check_all(bytes: &[u8]) {
    check(decode(bytes));
    if let Ok(anim) = decode_animation(bytes) {
        assert!(!anim.frames.is_empty());
        for frame in anim.frames {
            assert_eq!((frame.image.width, frame.image.height), (anim.width, anim.height));
            check(Ok(frame.image));
        }
    }
}

#[test]
fn truncated_files_do_not_panic() {
    for_each_fixture(|name, bytes| {
        let step = bytes.len() / 300 + 1;
        for cut in (0..bytes.len()).step_by(step).chain(0..bytes.len().min(64)) {
            let result = std::panic::catch_unwind(|| check_all(&bytes[..cut]));
            assert!(result.is_ok(), "{name} cut at {cut}");
        }
    });
}

#[test]
fn corrupted_files_do_not_panic() {
    // Set SLOP_FUZZ_ROUNDS for a longer run.
    let rounds = std::env::var("SLOP_FUZZ_ROUNDS").ok().and_then(|r| r.parse().ok()).unwrap_or(500);
    for_each_fixture(|name, bytes| {
        // Each file has its own sequence, so the result does not depend on
        // which thread takes which file.
        let seed = name.bytes().fold(0x9e37_79b9_7f4a_7c15_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        let mut rng = Rng(seed | 1);
        for round in 0..rounds {
            let mut bad = bytes.to_vec();
            // Mostly near the start, where the headers and tables are.
            let span = if round % 3 == 0 { bad.len() } else { bad.len().min(700) };
            for _ in 0..1 + round % 3 {
                let at = rng.next() % span;
                match rng.next() % 4 {
                    0 => bad[at] ^= 1 << (rng.next() % 8),
                    1 => bad[at] = rng.next() as u8,
                    2 => bad[at] = 0xff,
                    _ => bad[at] = 0,
                }
            }
            let result = std::panic::catch_unwind(|| check_all(&bad));
            assert!(result.is_ok(), "{name} round {round}: {bad:02x?}");
        }
    });
}

#[test]
fn noise_after_a_magic_number() {
    let mut rng = Rng(42);
    let magics: [&[u8]; 11] = [
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x10\0\0\0\x10\x08\x06\0\0\0",
        b"\xff\xd8\xff\xe0\0\x10JFIF\0",
        b"\xff\xd8\xff\xc2\0\x11\x08\0\x10\0\x10\x03\x01\x22\0\x02\x11\x01\x03\x11\x01",
        b"GIF89a\x10\0\x10\0\xf7\0\0",
        b"GIF89a\x10\0\x10\0\0\0\0\x2c\0\0\0\0\x10\0\x10\0\0\x08",
        b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x10\0\0\0\x10\0\0\0\x01\0",
        b"\0\0\x01\0\x01\0\x10\x10\0\0\x01\0\x20\0",
        b"RIFF\0\0\0\0WEBPVP8 ",
        b"RIFF\xff\xff\0\0WEBPVP8 \xff\xff\0\0\x50\x04\0\x9d\x01\x2a\x20\0\x18\0",
        b"RIFF\xff\xff\0\0WEBPVP8L\xff\xff\0\0\x2f\x1f\xc0\x05\0",
        b"RIFF\xff\xff\0\0WEBPVP8X\x0a\0\0\0\x10\0\0\0\x1f\0\0\x17\0\0ALPH\xff\0\0\0\x01",
    ];
    for round in 0..4000 {
        let mut bytes = magics[round % magics.len()].to_vec();
        bytes.extend((0..rng.next() % 600).map(|_| rng.next() as u8));
        check_all(&bytes);
    }
}

#[test]
fn oversized_images_are_refused() {
    // 100000 x 100000 PNG.
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&[0, 1, 0x86, 0xa0, 0, 1, 0x86, 0xa0, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(decode(&png), Err(ImageError::BadDimensions));
    // 16000 x 16000 is under the per-side limit but over the pixel budget.
    png[16..24].copy_from_slice(&[0, 0, 0x3e, 0x80, 0, 0, 0x3e, 0x80]);
    assert_eq!(decode(&png), Err(ImageError::BadDimensions));
    // Zero width.
    png[16..24].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(decode(&png), Err(ImageError::BadDimensions));

    let mut jpeg = data("jpeg_444.jpg");
    let sof = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    jpeg[sof + 5..sof + 9].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
    assert_eq!(decode(&jpeg), Err(ImageError::BadDimensions));

    let mut gif = data("gif_plain.gif");
    gif[6..10].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
    assert_eq!(decode(&gif), Err(ImageError::BadDimensions));

    let mut bmp = data("bmp_24.bmp");
    bmp[18..26].copy_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0]);
    assert_eq!(decode(&bmp), Err(ImageError::BadDimensions));

    // WebP: VP8 of 16383 x 16383, VP8L of 16384 x 16384, VP8X canvas of
    // 2^24 x 2^24, and a VP8 frame of zero width.
    let mut lossy = data("webp_lossy_q90.webp");
    lossy[26..30].copy_from_slice(&[0xff, 0x3f, 0xff, 0x3f]);
    assert_eq!(decode(&lossy), Err(ImageError::BadDimensions));
    lossy[26..30].copy_from_slice(&[0, 0, 10, 0]);
    assert_eq!(decode(&lossy), Err(ImageError::BadDimensions));
    let mut lossless = data("webp_lossless_photo.webp");
    lossless[21..25].copy_from_slice(&[0xff, 0xff, 0xff, 0x0f]);
    assert_eq!(decode(&lossless), Err(ImageError::BadDimensions));
    let mut extended = data("webp_lossy_alpha.webp");
    assert_eq!(&extended[12..16], b"VP8X");
    extended[24..30].copy_from_slice(&[0xff; 6]);
    assert_eq!(decode(&extended), Err(ImageError::BadDimensions));
}

#[test]
fn unknown_and_unsupported() {
    assert_eq!(decode(b""), Err(ImageError::UnknownFormat));
    assert_eq!(decode(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), Err(ImageError::UnknownFormat));
    assert_eq!(sniff(b"RIFF\x24\0\0\0WEBPVP8L"), Some(Format::WebP));
    assert_eq!(decode(b"RIFF\x24\0\0\0WEBPVP8L"), Err(ImageError::Truncated));
    assert_eq!(decode(b"RIFF\x0c\0\0\0WEBPJUNK\0\0\0\0"), Err(ImageError::Invalid("WebP chunk type")));
    // A VP8 interframe, and a VP8L stream of a future version.
    let mut lossy = data("webp_lossy_q90.webp");
    lossy[20] |= 1;
    assert!(matches!(decode(&lossy), Err(ImageError::Invalid(_))));
    let mut lossless = data("webp_lossless_photo.webp");
    lossless[24] |= 0xe0;
    assert!(matches!(decode(&lossless), Err(ImageError::Unsupported(_))));
    assert_eq!(sniff(b"RIFF\x24\0\0\0WAVEfmt "), None);
    assert_eq!(sniff(b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"), None);
    assert_eq!(decode(b"\x89PNG\r\n\x1a\n"), Err(ImageError::Invalid("PNG without IHDR")));
    assert_eq!(decode(b"\xff\xd8\xff"), Err(ImageError::Truncated));
    // A differential frame (SOF5) outside hierarchical mode (no DHP).
    let mut jpeg = data("jpeg_444.jpg");
    let sof = jpeg.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    jpeg[sof + 1] = 0xc5;
    assert!(matches!(decode(&jpeg), Err(ImageError::Invalid(_))));
    // DCT samples of 16 bits, which T.81 does not have.
    jpeg[sof + 1] = 0xc1;
    jpeg[sof + 4] = 16;
    assert!(matches!(decode(&jpeg), Err(ImageError::Unsupported(_))));
    let _: &dyn std::error::Error = &ImageError::Truncated;
    assert_eq!(ImageError::Unsupported("WebP").to_string(), "unsupported image: WebP");
}

fn expected(name: &str) -> Vec<u8> {
    data(&format!("{name}.rgba"))[8..].to_vec()
}

/// Half a download shows the top of the picture.
#[test]
fn truncated_png_keeps_its_first_rows() {
    let bytes = data("png_pillow_rgba.png");
    let want = expected("png_pillow_rgba.png");
    let image = decode(&bytes[..bytes.len() * 2 / 3]).unwrap();
    assert_eq!((image.width, image.height), (64, 48));
    let rows = 20 * 64 * 4;
    assert_eq!(image.rgba[..rows], want[..rows]);
    // The missing bottom is transparent.
    assert_eq!(image.rgba[47 * 64 * 4..], [0u8; 64 * 4]);
    // A wrong checksum at the very end changes nothing.
    let mut bad = bytes.clone();
    let idat_end = bad.len() - 12 - 4;
    bad[idat_end - 1] ^= 0xff;
    assert_eq!(decode(&bad).unwrap().rgba, want);
}

#[test]
fn truncated_jpeg_keeps_its_first_rows() {
    for name in ["jpeg_444.jpg", "jpeg_420_restart.jpg", "jpeg_progressive_444.jpg"] {
        let bytes = data(name);
        let want = expected(name);
        let image = decode(&bytes[..bytes.len() * 3 / 4]).unwrap();
        assert_eq!((image.width, image.height), (51, 37), "{name}");
        if !name.contains("progressive") {
            let rows = 8 * 51 * 4;
            let worst = image.rgba[..rows].iter().zip(&want[..rows]).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(worst <= Some(1), "{name}: {worst:?}");
        }
    }
    // Only the headers: an error, not an empty picture.
    let bytes = data("jpeg_444.jpg");
    let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    assert_eq!(decode(&bytes[..sos]), Err(ImageError::Truncated));
}

/// Pixels before the point where a truncated WebP ends are still there.
#[test]
fn truncated_webp_keeps_its_first_rows() {
    for (name, keep_rows) in [("webp_lossless_big.webp", 30), ("webp_lossy_q90.webp", 12)] {
        let bytes = data(name);
        let want = expected(name);
        let image = decode(&bytes[..bytes.len() * 2 / 3]).unwrap();
        let rows = keep_rows * image.width as usize * 4;
        assert_eq!(image.rgba[..rows], want[..rows], "{name}");
        assert_ne!(image.rgba, want, "{name}");
    }
}

/// A damaged restart interval costs only that interval.
#[test]
fn jpeg_resynchronises_at_restart_markers() {
    let name = "jpeg_444_restart_rows.jpg";
    let mut bytes = data(name);
    let want = expected(name);
    let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    // Trash a few bytes early in the entropy-coded data (not creating markers).
    for b in &mut bytes[sos + 20..sos + 26] {
        *b = 0x55;
    }
    let image = decode(&bytes).unwrap();
    let last_rows = 30 * 51 * 4;
    let worst = image.rgba[last_rows..].iter().zip(&want[last_rows..]).map(|(a, b)| a.abs_diff(*b)).max();
    assert!(worst <= Some(1), "{worst:?}");
    assert_ne!(image.rgba, want);
}

#[test]
fn resize() {
    let px = |r, g, b, a| [r, g, b, a];
    let image = Image {
        width: 2,
        height: 2,
        rgba: [px(255, 0, 0, 255), px(0, 255, 0, 255), px(0, 0, 255, 255), px(255, 255, 255, 255)].concat(),
    };
    assert_eq!(image.resize(2, 2), image);
    // Box filter: the average.
    assert_eq!(image.resize(1, 1).rgba, [128, 128, 128, 255]);
    // Colour is weighted by alpha: a transparent black pixel does not darken its neighbour.
    let fade = Image { width: 2, height: 1, rgba: [px(200, 100, 50, 255), px(0, 0, 0, 0)].concat() };
    assert_eq!(fade.resize(1, 1).rgba, [200, 100, 50, 128]);
    // Bilinear: ends keep their value, the middle blends.
    let ramp = Image { width: 2, height: 1, rgba: [px(0, 0, 0, 255), px(200, 200, 200, 255)].concat() };
    let big = ramp.resize(4, 2);
    assert_eq!((big.width, big.height, big.rgba.len()), (4, 2, 32));
    let reds: Vec<u8> = big.rgba.chunks(4).take(4).map(|p| p[0]).collect();
    assert_eq!(reds, [0, 50, 150, 200]);
    assert_eq!(big.rgba[..16], big.rgba[16..]);
    // A flat colour stays flat at any size, either direction, odd ratios.
    let flat = Image { width: 37, height: 23, rgba: px(10, 200, 77, 190).repeat(37 * 23) };
    for (w, h) in [(5, 3), (36, 22), (38, 24), (100, 7), (7, 100), (1, 1), (370, 230)] {
        let out = flat.resize(w, h);
        assert_eq!((out.width, out.height), (w, h));
        assert!(out.rgba.chunks(4).all(|p| p == px(10, 200, 77, 190)), "{w}x{h}");
    }
    // Shrinking by a non-integer factor keeps the overall brightness.
    let photo = decode(&data("jpeg_444.jpg")).unwrap();
    let small = photo.resize(20, 15);
    let mean = |i: &Image| i.rgba.iter().map(|&v| f64::from(v)).sum::<f64>() / i.rgba.len() as f64;
    assert!((mean(&photo) - mean(&small)).abs() < 1.0);
    // Degenerate sizes.
    assert_eq!(photo.resize(0, 10).rgba.len(), 0);
    assert_eq!(Image { width: 0, height: 0, rgba: vec![] }.resize(3, 3).rgba, vec![0; 36]);
}
