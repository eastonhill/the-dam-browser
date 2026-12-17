//! TIFF: every `tiff_*` fixture (see `data/generate_tiff.py`) against its
//! expected pixels, and damaged copies of them.

use slop_image::{Format, Image, ImageError, decode, sniff};
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

fn fixtures(prefix: &str) -> Vec<(String, Vec<u8>, Image)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(data_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_str().unwrap().to_string();
        if !name.starts_with(prefix) || name.ends_with(".rgba") || name.ends_with(".py") {
            continue;
        }
        let expected = std::fs::read(data_dir().join(format!("{name}.rgba"))).unwrap();
        let width = u32::from_le_bytes(expected[0..4].try_into().unwrap());
        let height = u32::from_le_bytes(expected[4..8].try_into().unwrap());
        let bytes = std::fs::read(data_dir().join(&name)).unwrap();
        out.push((name, bytes, Image { width, height, rgba: expected[8..].to_vec() }));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Largest difference in any channel, and the mean.
fn difference(a: &Image, b: &Image) -> (u8, f64) {
    let (mut max, mut sum) = (0u8, 0u64);
    for (&x, &y) in a.rgba.iter().zip(&b.rgba) {
        max = max.max(x.abs_diff(y));
        sum += u64::from(x.abs_diff(y));
    }
    (max, sum as f64 / a.rgba.len() as f64)
}

/// How far each kind of fixture may be from the expected pixels: integer
/// samples are exact up to rounding; JPEG is decoded by another IDCT and
/// colour converter. The L*a*b* files are compared with the sRGB picture
/// they were made from: one step of 8-bit a* moves a saturated green's red
/// by several levels where sRGB's curve is steep near zero.
fn tolerance(name: &str) -> (u8, f64) {
    if name.contains("jpeg") {
        (2, 0.1)
    } else if name.contains("icc_cmyk") || name.contains("icc_rgb") {
        // LUT profiles: our interpolation is not LittleCMS's, and some
        // saturated colours of the test picture sit on sharp gamut edges.
        (16, 1.0)
    } else if name.contains("lab") {
        (16, 1.2)
    } else {
        (1, 0.05)
    }
}

#[test]
fn every_fixture() {
    let all = fixtures("tiff_");
    assert!(all.len() >= 60, "only {} fixtures", all.len());
    let mut failures = Vec::new();
    for (name, data, expected) in &all {
        assert_eq!(sniff(data), Some(Format::Tiff), "{name}");
        let image = match decode(data) {
            Ok(image) => image,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        if (image.width, image.height) != (expected.width, expected.height) {
            failures.push(format!("{name}: {}x{}", image.width, image.height));
            continue;
        }
        let (max, mean) = difference(&image, expected);
        let (tmax, tmean) = tolerance(name);
        if max > 0 {
            println!("{name}: max {max}, mean {mean:.3}");
        }
        if max > tmax || mean > tmean {
            failures.push(format!("{name}: max {max}, mean {mean:.3}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A download cut short shows the rows that arrived; the rest is
/// transparent. (This fixture has its directory before the strips, of
/// seven rows each.)
#[test]
fn truncated_file_shows_its_top() {
    let (_, data, expected) = fixtures("tiff_lzw_pred2.tif").remove(0);
    let image = decode(&data[..data.len() * 6 / 10]).unwrap();
    let row = 23 * 4;
    assert_eq!(image.rgba[..7 * row], expected.rgba[..7 * row]);
    assert!(image.rgba[16 * row..].iter().all(|&v| v == 0));
}

#[test]
fn not_a_tiff() {
    assert_eq!(decode(b"II*\0"), Err(ImageError::Truncated));
    assert_eq!(decode(b"MM\0*\0\0\0\x08\0\0"), Err(ImageError::BadDimensions));
    assert_eq!(decode(b"II+\0\x04\0\0\0"), Err(ImageError::Unsupported("BigTIFF offset size")));
}

/// Every fixture cut at many points, and with bytes flipped: no panics, and
/// any image that comes out has the right buffer size.
#[test]
fn damaged_fixtures_do_not_panic() {
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for (name, data, _) in fixtures("tiff_") {
        let check = |bytes: &[u8], what: &str| {
            let result = std::panic::catch_unwind(|| decode(bytes));
            match result {
                Ok(Ok(image)) => {
                    assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4, "{name} {what}")
                }
                Ok(Err(_)) => {}
                Err(_) => panic!("{name} {what}: panicked"),
            }
        };
        let step = (data.len() / 40).max(1);
        for cut in (0..data.len()).step_by(step) {
            check(&data[..cut], &format!("cut at {cut}"));
        }
        // A damaged LUT profile is a new one to build (some 50 ms each):
        // fewer rounds for those files.
        let rounds = if name.contains("icc_") { 15 } else { 120 };
        for round in 0..rounds {
            let mut bad = data.clone();
            for _ in 0..1 + next() % 4 {
                let at = (next() as usize) % bad.len();
                bad[at] = match next() % 4 {
                    0 => 0,
                    1 => 0xff,
                    _ => next() as u8,
                };
            }
            check(&bad, &format!("round {round}"));
        }
    }
}
