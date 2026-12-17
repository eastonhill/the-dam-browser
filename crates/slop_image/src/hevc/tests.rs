//! Bit-exactness against FFmpeg's decoder on x265 streams
//! (`tests/data/hevc_generate.py`), and robustness on damaged input.

use super::decode_image;
use crate::yuv::{Chroma, Planes};
use std::path::{Path, PathBuf};

/// Leaves out deblocking and SAO (for comparing with FFmpeg's
/// `skip_loop_filter`).
/// 1: no deblocking and no SAO; 2: no SAO.
pub(super) static SKIP_FILTERS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `HEVC_DUMP=<fixture> HEVC_OUT=<raw> [HEVC_NOFILTER=1]`: writes the
/// decoded planes as u16 little-endian.
#[test]
#[ignore]
fn hevc_dump() {
    let fx = load(Path::new(&std::env::var("HEVC_DUMP").unwrap()));
    let skip = if std::env::var("HEVC_NOFILTER").is_ok() { 1 } else if std::env::var("HEVC_NOSAO").is_ok() { 2 } else { 0 };
    SKIP_FILTERS.store(skip, std::sync::atomic::Ordering::Relaxed);
    let out = decode_image(&fx.config, &fx.data).unwrap();
    let mut raw = Vec::new();
    for p in [&out.y, &out.u, &out.v] {
        for v in p.iter() {
            raw.extend_from_slice(&v.to_le_bytes());
        }
    }
    std::fs::write(std::env::var("HEVC_OUT").unwrap(), raw).unwrap();
}

struct Fixture {
    name: String,
    config: Vec<u8>,
    data: Vec<u8>,
    width: u32,
    height: u32,
    bit_depth: u8,
    chroma: u8,
    planes: Vec<Vec<u16>>,
}

fn u32le(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(b[p..p + 4].try_into().unwrap())
}

fn load(path: &Path) -> Fixture {
    let b = std::fs::read(path).unwrap();
    assert_eq!(&b[..8], b"HEVCFX01");
    let mut p = 8;
    let n = u32le(&b, p) as usize;
    let config = b[p + 4..p + 4 + n].to_vec();
    p += 4 + n;
    let n = u32le(&b, p) as usize;
    let data = b[p + 4..p + 4 + n].to_vec();
    p += 4 + n;
    let (width, height) = (u32le(&b, p), u32le(&b, p + 4));
    let (bit_depth, chroma) = (b[p + 8], b[p + 9]);
    p += 10;
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = match chroma {
        0 => (0, 0),
        1 => (w.div_ceil(2), h.div_ceil(2)),
        2 => (w.div_ceil(2), h),
        _ => (w, h),
    };
    let mut planes = Vec::new();
    for (pw, ph) in [(w, h), (cw, ch), (cw, ch)] {
        if pw == 0 {
            planes.push(Vec::new());
            continue;
        }
        let n = pw * ph;
        let v: Vec<u16> = if bit_depth == 8 {
            b[p..p + n].iter().map(|&x| u16::from(x)).collect()
        } else {
            b[p..p + 2 * n].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
        };
        p += n * if bit_depth == 8 { 1 } else { 2 };
        planes.push(v);
    }
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    Fixture { name, config, data, width, height, bit_depth, chroma, planes }
}

fn fixtures_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    v.retain(|p| p.extension().is_some_and(|e| e == "hevcfx"));
    v.sort();
    v
}

fn compare(fx: &Fixture, out: &Planes) -> Result<(), String> {
    if (out.width, out.height, out.bit_depth) != (fx.width, fx.height, fx.bit_depth) {
        return Err(format!(
            "size/depth {}x{}@{} != {}x{}@{}",
            out.width, out.height, out.bit_depth, fx.width, fx.height, fx.bit_depth
        ));
    }
    let chroma = match fx.chroma {
        0 => Chroma::Mono,
        1 => Chroma::Yuv420,
        2 => Chroma::Yuv422,
        _ => Chroma::Yuv444,
    };
    if out.chroma != chroma {
        return Err(format!("chroma {:?} != {chroma:?}", out.chroma));
    }
    let cw = match fx.chroma {
        0 => 0,
        3 => fx.width as usize,
        _ => (fx.width as usize).div_ceil(2),
    };
    for (i, (got, want)) in [&out.y, &out.u, &out.v].into_iter().zip(&fx.planes).enumerate() {
        let w = if i == 0 { fx.width as usize } else { cw };
        if got.len() != want.len() {
            return Err(format!("plane {i}: {} samples, expected {}", got.len(), want.len()));
        }
        let diffs = got.iter().zip(want).filter(|(a, b)| a != b).count();
        if let Some(k) = got.iter().zip(want).position(|(a, b)| a != b) {
            return Err(format!(
                "plane {i}: {diffs} samples differ, first at ({}, {}): {} != {}",
                k % w,
                k / w,
                got[k],
                want[k]
            ));
        }
    }
    Ok(())
}

fn run_dir(dir: &Path, at_least: usize) {
    let all = fixtures_in(dir);
    assert!(all.len() >= at_least, "only {} fixtures in {}", all.len(), dir.display());
    let mut failures = Vec::new();
    for path in all {
        let fx = load(&path);
        match decode_image(&fx.config, &fx.data) {
            Ok(out) => {
                if let Err(e) = compare(&fx, &out) {
                    failures.push(format!("{}: {e}", fx.name));
                }
            }
            Err(e) => failures.push(format!("{}: {e}", fx.name)),
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// The x265 streams of `hevc_generate.py` and the streams of our own
/// writer, `hevc_writer.py` (`hevc_w_*`), against their reference decodes.
#[test]
fn bit_exact_on_fixtures() {
    run_dir(&data_dir(), 50);
}

/// `HEVC_FIXTURES=<dir> cargo test -p slop_image --release hevc_dir -- --ignored`
#[test]
#[ignore]
fn hevc_dir() {
    let dir = std::env::var("HEVC_FIXTURES").expect("HEVC_FIXTURES");
    run_dir(Path::new(&dir), 1);
}

/// Times decoding of the fixtures in `HEVC_FIXTURES` (release build).
#[test]
#[ignore]
fn hevc_speed() {
    let dir = std::env::var("HEVC_FIXTURES").expect("HEVC_FIXTURES");
    let skip = if std::env::var("HEVC_NOFILTER").is_ok() { 1 } else if std::env::var("HEVC_NOSAO").is_ok() { 2 } else { 0 };
    SKIP_FILTERS.store(skip, std::sync::atomic::Ordering::Relaxed);
    for path in fixtures_in(Path::new(&dir)) {
        let fx = load(&path);
        let mut best = f64::MAX;
        for _ in 0..30 {
            let t = std::time::Instant::now();
            let _ = std::hint::black_box(decode_image(&fx.config, &fx.data));
            best = best.min(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!("{}: {}x{} {:.2} ms (best of 30)", fx.name, fx.width, fx.height, best);

    }
}

/// Damaged streams: truncated, bytes flipped. Must not panic.
#[test]
fn damaged_streams_do_not_panic() {
    let mut seed = 0x1234_5678u32;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for path in fixtures_in(&data_dir()) {
        let fx = load(&path);
        for cut in [0, 1, 5, fx.data.len() / 3, fx.data.len() / 2, fx.data.len() - 1] {
            let _ = decode_image(&fx.config, &fx.data[..cut]);
        }
        for cut in [0, 10, 23, 30, fx.config.len() / 2, fx.config.len() - 1] {
            let _ = decode_image(&fx.config[..cut.min(fx.config.len())], &fx.data);
        }
        for _ in 0..40 {
            let mut d = fx.data.clone();
            let mut c = fx.config.clone();
            for _ in 0..1 + rand() % 4 {
                let i = rand() as usize % d.len();
                d[i] ^= 1 << (rand() % 8);
            }
            if rand() % 3 == 0 {
                let i = rand() as usize % c.len();
                c[i] ^= 1 << (rand() % 8);
            }
            let _ = decode_image(&c, &d);
        }
    }
}
