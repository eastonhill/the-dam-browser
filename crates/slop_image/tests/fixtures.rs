//! Decodes every file in `tests/data` and compares with the expected pixels
//! next to it (see `data/generate.py`).

use slop_image::{Format, Image, decode, sniff};
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// All fixtures whose name starts with `prefix`: (name, file contents, expected image).
fn fixtures(prefix: &str) -> Vec<(String, Vec<u8>, Image)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(data_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if !name.starts_with(prefix) || name.ends_with(".rgba") {
            continue;
        }
        let expected = std::fs::read(data_dir().join(format!("{name}.rgba"))).unwrap();
        let width = u32::from_le_bytes(expected[0..4].try_into().unwrap());
        let height = u32::from_le_bytes(expected[4..8].try_into().unwrap());
        out.push((name, std::fs::read(&path).unwrap(), Image { width, height, rgba: expected[8..].to_vec() }));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Largest difference in any channel, and the mean absolute difference.
/// Colour is not compared where both images are fully transparent.
fn difference(a: &Image, b: &Image) -> (u8, f64) {
    assert_eq!((a.width, a.height), (b.width, b.height));
    assert_eq!(a.rgba.len(), b.rgba.len());
    let (mut max, mut sum) = (0u8, 0u64);
    for (p, q) in a.rgba.as_chunks::<4>().0.iter().zip(b.rgba.as_chunks::<4>().0.iter()) {
        if p[3] == 0 && q[3] == 0 {
            continue;
        }
        for (&x, &y) in p.iter().zip(q) {
            max = max.max(x.abs_diff(y));
            sum += u64::from(x.abs_diff(y));
        }
    }
    (max, sum as f64 / a.rgba.len() as f64)
}

fn check_exact(prefix: &str, format: Format, at_least: usize) {
    let all = fixtures(prefix);
    assert!(all.len() >= at_least, "only {} fixtures for {prefix}", all.len());
    for (name, data, expected) in all {
        assert_eq!(sniff(&data), Some(format), "{name}");
        let image = decode(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((image.width, image.height), (expected.width, expected.height), "{name}");
        assert_eq!(difference(&image, &expected).0, 0, "{name}");
    }
}

#[test]
fn png() {
    check_exact("png_", Format::Png, 55);
}

#[test]
fn gif() {
    check_exact("gif_", Format::Gif, 6);
}

#[test]
fn bmp() {
    check_exact("bmp_", Format::Bmp, 12);
}

#[test]
fn ico() {
    check_exact("ico_", Format::Ico, 3);
}

#[test]
fn webp_lossless() {
    check_exact("webp_lossless_", Format::WebP, 10);
}

/// Lossy WebP (also with alpha, and first frames of animations) against
/// libwebp's decode. Prediction, transforms, loop filter, upsampling and
/// colour conversion follow libwebp, so the result is identical; the
/// tolerance only allows for other libwebp versions' rounding.
#[test]
fn webp_lossy() {
    let all: Vec<_> = ["webp_lossy_", "webp_alpha_", "webp_anim"].iter().flat_map(|p| fixtures(p)).collect();
    assert!(all.len() >= 16, "only {} fixtures", all.len());
    for (name, data, expected) in all {
        assert_eq!(sniff(&data), Some(Format::WebP), "{name}");
        let image = decode(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((image.width, image.height), (expected.width, expected.height), "{name}");
        let (max, mean) = difference(&image, &expected);
        assert!(max <= 3 && mean < 0.2, "{name}: max {max}, mean {mean:.3}");
        // Alpha comes out of a lossless path either way.
        let alpha = |i: &Image| i.rgba.iter().skip(3).step_by(4).copied().collect::<Vec<u8>>();
        assert_eq!(alpha(&image), alpha(&expected), "{name}");
    }
}

/// Our IDCT, upsampling and colour conversion follow libjpeg's, so the
/// result should match Pillow's (libjpeg-turbo) decode; in fact it is
/// identical, but allow a rounding step in case the fixtures are regenerated
/// with another libjpeg.
#[test]
fn jpeg() {
    let all = fixtures("jpeg_");
    assert!(all.len() >= 30);
    for (name, data, expected) in all {
        assert_eq!(sniff(&data), Some(Format::Jpeg), "{name}");
        let image = decode(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((image.width, image.height), (expected.width, expected.height), "{name}");
        let (max, mean) = difference(&image, &expected);
        assert!(max <= 1 && mean < 0.1, "{name}: max {max}, mean {mean:.3}");
    }
}

/// Extra check against arbitrary files: point `SLOP_IMAGE_CORPUS` at a
/// directory of images with their `.rgba` expectations (see `data/generate.py`).
/// JPEGs may differ by `SLOP_IMAGE_TOLERANCE` (default 1).
#[test]
fn external_corpus() {
    let Ok(dir) = std::env::var("SLOP_IMAGE_CORPUS") else { return };
    let tolerance: u8 = std::env::var("SLOP_IMAGE_TOLERANCE").ok().and_then(|t| t.parse().ok()).unwrap_or(1);
    let mut failures = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.display().to_string();
        let Ok(expected) = std::fs::read(format!("{name}.rgba")) else { continue };
        let data = std::fs::read(&path).unwrap();
        let start = std::time::Instant::now();
        let image = match decode(&data) {
            Ok(image) => image,
            Err(e) => {
                println!("FAIL {name}: {e}");
                failures += 1;
                continue;
            }
        };
        let elapsed = start.elapsed();
        let width = u32::from_le_bytes(expected[0..4].try_into().unwrap());
        let height = u32::from_le_bytes(expected[4..8].try_into().unwrap());
        if (image.width, image.height) != (width, height) {
            println!("FAIL {name}: {}x{} instead of {width}x{height}", image.width, image.height);
            failures += 1;
            continue;
        }
        let (max, mean) = difference(&image, &Image { width, height, rgba: expected[8..].to_vec() });
        let allowed = if sniff(&data) == Some(Format::Jpeg) { tolerance } else { 0 };
        let verdict = if max <= allowed { "ok" } else { "FAIL" };
        println!("{verdict} {name}: {width}x{height} in {elapsed:?}, max {max}, mean {mean:.3}");
        failures += usize::from(max > allowed);
    }
    assert_eq!(failures, 0);
}
