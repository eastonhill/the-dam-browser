//! Decoder throughput. Ignored by default; run with optimisations:
//!
//! ```sh
//! CARGO_PROFILE_DEV_OPT_LEVEL=3 cargo test -p slop_deflate --test speed -- --ignored --nocapture
//! ```

use slop_deflate::*;
use std::time::Instant;

fn data_sets() -> Vec<(&'static str, Vec<u8>)> {
    let small = zlib_decompress(include_bytes!("data/small.6.zz")).unwrap();
    let big = gunzip(include_bytes!("data/big.6.gz")).unwrap();
    let mut text = Vec::new();
    for i in 0..60 {
        text.extend_from_slice(&small[(i * 7919) % 30000..][..30000]);
    }
    let mut image = Vec::new();
    for y in 0..1200usize {
        image.push(1);
        for x in 0..1200usize {
            let v = ((x / 9) ^ (y / 7)) as u8 & 0x1f;
            image.extend_from_slice(&[v, v / 2, 255 - v, 255]);
        }
    }
    vec![("repetitive 4 MB", big), ("text 1.8 MB", text), ("image 5.8 MB", image)]
}

/// Best time of several runs, in seconds: the machine may be busy.
fn best_of(mut f: impl FnMut()) -> f64 {
    let mut secs = f64::MAX;
    for _ in 0..15 {
        let start = Instant::now();
        f();
        secs = secs.min(start.elapsed().as_secs_f64());
    }
    secs
}

#[test]
#[ignore]
fn inflate_speed() {
    for (name, data) in data_sets() {
        for level in [1u8, 6] {
            let z = deflate_compress_level(&data, level);
            let secs = best_of(|| assert_eq!(inflate(&z).unwrap().len(), data.len()));
            println!(
                "{name} level {level}: {} -> {} bytes, {:.0} MB/s",
                z.len(),
                data.len(),
                data.len() as f64 / secs / 1e6
            );
        }
        let secs = best_of(|| assert_ne!(adler32(&data), 0));
        println!("{name} adler32: {:.0} MB/s", data.len() as f64 / secs / 1e6);
        let secs = best_of(|| assert_ne!(crc32(&data), 0));
        println!("{name} crc32: {:.0} MB/s", data.len() as f64 / secs / 1e6);
    }
}
