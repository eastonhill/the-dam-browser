//! 12-bit JPEG (T.81 extended sequential and progressive DCT, Huffman and
//! arithmetic coded): the `jpeg12_*` fixtures (see
//! `data/generate_jpeg12_hier.py`) against libjpeg-turbo's decodes, rounded
//! to 8 bits.

use slop_image::{Image, decode};
use std::path::PathBuf;

fn fixtures(prefix: &str) -> Vec<(String, Vec<u8>, Image)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_str().unwrap().to_string();
        if !name.starts_with(prefix) || !name.ends_with(".jpg") {
            continue;
        }
        let expected = std::fs::read(dir.join(format!("{name}.rgba"))).unwrap();
        let width = u32::from_le_bytes(expected[0..4].try_into().unwrap());
        let height = u32::from_le_bytes(expected[4..8].try_into().unwrap());
        out.push((name.clone(), std::fs::read(dir.join(&name)).unwrap(), Image {
            width,
            height,
            rgba: expected[8..].to_vec(),
        }));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Largest difference in any channel, and the mean.
pub fn difference(a: &Image, b: &Image) -> (u8, f64) {
    let (mut max, mut sum) = (0u8, 0u64);
    for (&x, &y) in a.rgba.iter().zip(&b.rgba) {
        max = max.max(x.abs_diff(y));
        sum += u64::from(x.abs_diff(y));
    }
    (max, sum as f64 / a.rgba.len() as f64)
}

/// libjpeg-turbo upsamples and converts colour at 12 bits and is rounded
/// afterwards; we round each component to 8 bits first, and use another
/// IDCT. So up to three steps of difference, half a step on average in
/// colour (where the YCbCr conversion rounds 8-bit values).
#[test]
fn against_libjpeg() {
    let all = fixtures("jpeg12_");
    assert!(all.len() >= 13, "only {} fixtures", all.len());
    let mut failures = Vec::new();
    for (name, data, expected) in &all {
        let image = match decode(data) {
            Ok(image) => image,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        assert_eq!((image.width, image.height), (expected.width, expected.height), "{name}");
        let (max, mean) = difference(&image, expected);
        println!("{name}: max {max}, mean {mean:.3}");
        if max > 3 || mean > 0.6 {
            failures.push(format!("{name}: max {max}, mean {mean:.3}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The same coefficients, written with Huffman or arithmetic coding,
/// sequentially or progressively, give the same pixels.
#[test]
fn every_coding_gives_the_same_pixels() {
    let all = fixtures("jpeg12_");
    let get = |name: &str| decode(&all.iter().find(|f| f.0 == name).unwrap().1).unwrap();
    for set in [
        &["jpeg12_progressive_420.jpg", "jpeg12_arith_sequential_420.jpg", "jpeg12_arith_progressive_420.jpg"][..],
        &["jpeg12_progressive_420_restart.jpg", "jpeg12_arith_sequential_restart.jpg"][..],
        &["jpeg12_progressive_grey.jpg", "jpeg12_arith_sequential_grey.jpg", "jpeg12_arith_progressive_grey.jpg"][..],
    ] {
        let first = get(set[0]);
        for name in &set[1..] {
            assert!(get(name) == first, "{name} differs from {}", set[0]);
        }
    }
}

/// Damaged and truncated 12-bit files do not panic.
#[test]
fn damaged_files_do_not_panic() {
    let mut seed = 99u64;
    for (name, data, _) in fixtures("jpeg12_") {
        for cut in (0..data.len()).step_by(13) {
            let _ = decode(&data[..cut]);
        }
        for _ in 0..200 {
            let mut bad = data.clone();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = seed as usize % bad.len();
                bad[at] = (seed >> 32) as u8;
            }
            if let Ok(image) = decode(&bad) {
                assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4, "{name}");
            }
        }
    }
}
