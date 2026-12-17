//! AVIF files (tests/data/avif_*.avif) decoded to RGBA and compared with the
//! pixels a reference decoder gave (see research/images/avif_fixtures.py).
//! YUV to RGB conversion differs a little between implementations (chroma
//! upsampling, rounding), so small differences are allowed. The AV1 planes
//! themselves are checked exactly by the unit tests in src/av1.

use slop_image::{Format, Image, decode, sniff};
use std::path::PathBuf;

/// Largest and mean difference of the premultiplied samples (colour under
/// near-transparent alpha says little after premultiplication).
fn compare(a: &Image, b: &Image) -> (u8, f64) {
    let (mut max, mut sum) = (0u8, 0u64);
    let pm = |p: &[u8], c: usize| if c == 3 { p[3] } else { ((u32::from(p[c]) * u32::from(p[3]) + 127) / 255) as u8 };
    for (p, q) in a.rgba.as_chunks::<4>().0.iter().zip(b.rgba.as_chunks::<4>().0) {
        for c in 0..4 {
            let d = pm(p, c).abs_diff(pm(q, c));
            max = max.max(d);
            sum += u64::from(d);
        }
    }
    (max, sum as f64 / a.rgba.len() as f64)
}

#[test]
fn avif_fixtures() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| (n.starts_with("avif_") && n.ends_with(".avif")) || (n.starts_with("heif_") && n.ends_with(".heic")))
        .collect();
    names.sort();
    let mut checked = 0;
    let mut bad = Vec::new();
    for name in &names {
        let data = std::fs::read(dir.join(name)).unwrap();
        let heic = name.ends_with(".heic");
        assert_eq!(sniff(&data), Some(if heic { Format::Heic } else { Format::Avif }), "{name}");
        let got = decode(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
        let Ok(want) = std::fs::read(dir.join(format!("{name}.rgba"))) else { continue };
        let (w, h) = (u32::from_le_bytes(want[0..4].try_into().unwrap()), u32::from_le_bytes(want[4..8].try_into().unwrap()));
        let want = Image { width: w, height: h, rgba: want[8..].to_vec() };
        assert_eq!((got.width, got.height), (w, h), "{name}");
        let (max, mean) = compare(&got, &want);
        println!("{name}: max {max} mean {mean:.3}");
        // HEIC references use nearest-neighbour chroma: see below.
        if (!heic && max > 12) || mean > if heic { 3.0 } else { 1.0 } {
            bad.push(format!("{name}: max {max} mean {mean:.3}"));
        }
        checked += 1;
    }
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(checked >= 20, "only {checked} fixtures with pixels");
}

/// The real AVIF and HEIC files of the image gallery (tools/image-gallery),
/// against their reference PNGs.
#[test]
fn gallery_heif_files() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/image-gallery/images");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".avif") || n.ends_with(".heic"))
        .collect();
    names.sort();
    let mut bad = Vec::new();
    for name in &names {
        let data = std::fs::read(dir.join(name)).unwrap();
        let stem = name.rsplit_once('.').unwrap().0;
        let Ok(png) = std::fs::read(dir.join(format!("{stem}.ref.png"))) else { continue };
        let want = decode(&png).unwrap();
        let t = std::time::Instant::now();
        let got = match decode(&data) {
            Ok(g) => g,
            Err(e) => {
                bad.push(format!("{name}: {e}"));
                continue;
            }
        };
        if (got.width, got.height) != (want.width, want.height) {
            bad.push(format!("{name}: {}x{} want {}x{}", got.width, got.height, want.width, want.height));
            continue;
        }
        if let Some(d) = std::env::var_os("SLOP_DUMP_DIR") {
            let _ = std::fs::write(PathBuf::from(d).join(format!("{name}.rgba")), &got.rgba);
        }
        let (max, mean) = compare(&got, &want);
        println!("{name}: max {max} mean {mean:.3} ({:?})", t.elapsed());
        // The HEIC references were converted with nearest-neighbour chroma
        // (the decoded planes are identical to FFmpeg's; measured), which
        // differs from our linear upsampling by up to ~124 at sharp colour
        // edges of the test pattern; so only the mean is held for them.
        let heic_ref = name.ends_with(".heic");
        if (!heic_ref && max > 16) || mean > if heic_ref { 3.0 } else { 1.0 } {
            bad.push(format!("{name}: max {max} mean {mean:.3}"));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}
