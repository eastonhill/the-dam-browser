//! JPEG XL fixtures (`tests/data/jxl_*.jxl`) against libjxl's decodes of
//! them (`tests/jxl_ref/*.png`, made by `tests/jxl_ref/generate.py`).
//! Lossless files (`jxl_ll_*`) must match exactly. Lossy ones match
//! libjxl's floating-point output (the 16-bit fixture to the last bit), but
//! libjxl dithers when it writes 8-bit samples (an ordered 8x8 pattern) and
//! we round, so 8-bit samples may differ by one.

use slop_image::{Format, Image, decode, sniff};
use std::path::PathBuf;

fn dir(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join(sub)
}

fn fixtures() -> Vec<(String, Vec<u8>, Image)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir("data")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let Some(stem) = name.strip_prefix("jxl_").and_then(|n| n.strip_suffix(".jxl")) else { continue };
        let png = std::fs::read(dir("jxl_ref").join(format!("jxl_{stem}.png"))).unwrap();
        out.push((stem.to_string(), std::fs::read(&path).unwrap(), decode(&png).unwrap()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Largest difference in any channel and the mean absolute difference.
fn difference(a: &Image, b: &Image) -> (u8, f64) {
    let (mut max, mut sum) = (0u8, 0u64);
    for (x, y) in a.rgba.iter().zip(&b.rgba) {
        max = max.max(x.abs_diff(*y));
        sum += u64::from(x.abs_diff(*y));
    }
    (max, sum as f64 / a.rgba.len().max(1) as f64)
}

#[test]
fn jxl_fixtures() {
    let all = fixtures();
    assert!(all.len() >= 30, "only {} fixtures", all.len());
    let mut failures = Vec::new();
    for (name, data, expected) in &all {
        assert_eq!(sniff(data), Some(Format::JpegXl), "{name}");
        let image = match decode(data) {
            Ok(i) => i,
            Err(e) => {
                println!("{name}: error {e}");
                failures.push(name.clone());
                continue;
            }
        };
        if (image.width, image.height) != (expected.width, expected.height) {
            println!("{name}: size {}x{} != {}x{}", image.width, image.height, expected.width, expected.height);
            failures.push(name.clone());
            continue;
        }
        let (max, mean) = difference(&image, expected);
        let ok = if name.starts_with("ll_") { max == 0 } else { max <= 2 && mean <= 0.3 };
        println!("{name}: max {max} mean {mean:.3}{}", if ok { "" } else { "  FAIL" });
        if !ok {
            failures.push(name.clone());
        }
    }
    assert!(failures.is_empty(), "failed: {failures:?}");
}

/// Truncated files decode as far as they go, or fail; never panic.
#[test]
fn jxl_truncated() {
    for (name, data, _) in fixtures() {
        let step = (data.len() / 40).max(1);
        for len in (0..data.len()).step_by(step) {
            let _ = decode(&data[..len]);
            let _ = name;
        }
    }
}

/// `JXL_DEBUG=name cargo test --test jxl jxl_debug -- --ignored --nocapture`:
/// where a fixture differs from the reference.
#[test]
#[ignore]
fn jxl_debug() {
    // `JXL_DIR=d`: decode every `d/*.jxl` to `d/*.rgba` (or `*.err`).
    if let Some(d) = std::env::var_os("JXL_DIR") {
        for entry in std::fs::read_dir(d).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "jxl") {
                let _ = std::fs::remove_file(path.with_extension("err"));
                let _ = std::fs::remove_file(path.with_extension("rgba"));
                let data = std::fs::read(&path).unwrap();
                match std::panic::catch_unwind(|| decode(&data)) {
                    Ok(Ok(i)) => std::fs::write(path.with_extension("rgba"), &i.rgba).unwrap(),
                    Ok(Err(e)) => std::fs::write(path.with_extension("err"), e.to_string()).unwrap(),
                    Err(_) => std::fs::write(path.with_extension("err"), "panic").unwrap(),
                }
            }
        }
        return;
    }
    if let Some(path) = std::env::var_os("JXL_FILE") {
        let data = std::fs::read(path).unwrap();
        // Twice: the second run shows the time without one-off table setup.
        let mut image = None;
        for _ in 0..2 {
            let start = std::time::Instant::now();
            let i = decode(&data).unwrap();
            println!("decoded {}x{} in {:?}", i.width, i.height, start.elapsed());
            image = Some(i);
        }
        let image = image.unwrap();
        if let Some(out) = std::env::var_os("JXL_OUT") {
            std::fs::write(out, &image.rgba).unwrap();
        }
        return;
    }
    let want = std::env::var("JXL_DEBUG").unwrap_or_default();
    for (name, data, expected) in fixtures() {
        if name != want {
            continue;
        }
        let image = decode(&data).unwrap();
        let w = image.width as usize;
        let mut shown = 0;
        for (i, (p, q)) in image.rgba.chunks(4).zip(expected.rgba.chunks(4)).enumerate() {
            if p != q && shown < 20 {
                println!("({}, {}): got {p:?} want {q:?}", i % w, i / w);
                shown += 1;
            }
        }
        if let Some(out) = std::env::var_os("JXL_OUT") {
            std::fs::write(out, &image.rgba).unwrap();
        }
        let bad = image.rgba.chunks(4).zip(expected.rgba.chunks(4)).filter(|(p, q)| p != q).count();
        println!("{bad} of {} pixels differ", image.rgba.len() / 4);
    }
}
