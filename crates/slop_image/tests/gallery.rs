//! Decodes every picture of `tools/image-gallery` and compares it with the
//! reference PNG beside it (made by another library; see `generate.py`
//! there), within the tolerance the gallery gives it. Animated files are
//! compared by their first frame.

use slop_image::{Image, decode};
use std::path::PathBuf;

/// The gallery lives in the workshop repository since the repo split
/// (`SlopBrowse/tools/image-gallery`). `SLOP_IMAGE_GALLERY` points at its
/// `images` directory; otherwise the old in-tree path and the sibling
/// checkout `../SlopBrowse` are tried.
fn dir() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        std::env::var_os("SLOP_IMAGE_GALLERY").map(PathBuf::from),
        Some(root.join("../../tools/image-gallery/images")),
        Some(root.join("../../../SlopBrowse/tools/image-gallery/images")),
    ];
    candidates.into_iter().flatten().find(|d| d.join("manifest.txt").is_file())
}

/// Largest difference in any channel and the mean, skipping pixels that
/// are fully transparent in both.
fn difference(a: &Image, b: &Image) -> (u8, f64) {
    let (mut max, mut sum) = (0u8, 0u64);
    for (p, q) in a.rgba.as_chunks::<4>().0.iter().zip(b.rgba.as_chunks::<4>().0) {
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

#[test]
fn every_gallery_picture_matches_its_reference() {
    let Some(dir) = dir() else {
        eprintln!("skipped: image gallery not found (set SLOP_IMAGE_GALLERY to SlopBrowse/tools/image-gallery/images)");
        return;
    };
    let manifest = std::fs::read_to_string(dir.join("manifest.txt")).expect("run tools/image-gallery/generate.py");
    let mut failures = Vec::new();
    let mut count = 0;
    for line in manifest.lines() {
        let mut parts = line.split(' ');
        let (Some(file), Some(reference), Some(tol)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let tol: u8 = tol.parse().unwrap();
        count += 1;
        let expected = decode(&std::fs::read(dir.join(reference)).unwrap()).unwrap();
        let result = match decode(&std::fs::read(dir.join(file)).unwrap()) {
            Err(e) => Err(format!("{e}")),
            Ok(image) if (image.width, image.height) != (expected.width, expected.height) => {
                Err(format!("{}x{}, expected {}x{}", image.width, image.height, expected.width, expected.height))
            }
            Ok(image) => {
                let (max, mean) = difference(&image, &expected);
                if max > tol { Err(format!("max {max}, mean {mean:.2}, tolerance {tol}")) } else { Ok(()) }
            }
        };
        if let Err(why) = result {
            failures.push(format!("{file}: {why}"));
        }
    }
    assert!(count >= 45, "only {count} pictures in the manifest");
    assert!(failures.is_empty(), "{} of {count} differ:\n{}", failures.len(), failures.join("\n"));
}
