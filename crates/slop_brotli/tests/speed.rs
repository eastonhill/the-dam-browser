//! Decoder throughput over the reference fixtures. Ignored by default; run
//! with optimisations:
//!
//! ```sh
//! CARGO_PROFILE_DEV_OPT_LEVEL=3 cargo test -p slop_brotli --test speed -- --ignored --nocapture
//! ```

use std::path::Path;
use std::time::Instant;

#[test]
#[ignore]
fn decode_speed() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut files: Vec<_> = ["big_q1_w24", "big_q5_w10", "big_q9_w16", "gpl_q11", "mixed_q11", "zeros"]
        .iter()
        .map(|n| dir.join(format!("{n}.br")))
        .collect();
    // Extra (larger) streams: SLOP_BROTLI_BENCH=a.br:b.br
    if let Ok(extra) = std::env::var("SLOP_BROTLI_BENCH") {
        files.extend(extra.split(':').map(std::path::PathBuf::from));
    }
    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let data = std::fs::read(&path).unwrap();
        let len = slop_brotli::decompress(&data).unwrap().len();
        // Best of several runs: the machine may be busy.
        let mut secs = f64::MAX;
        for _ in 0..30 {
            let start = Instant::now();
            assert_eq!(slop_brotli::decompress(&data).unwrap().len(), len);
            secs = secs.min(start.elapsed().as_secs_f64());
        }
        println!("{name}: {} -> {len} bytes, {:.0} MB/s", data.len(), len as f64 / secs / 1e6);
    }
}
