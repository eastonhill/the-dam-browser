//! Streams produced by the reference encoder (python `brotli`) at several
//! qualities and window sizes; `manifest.txt` has each one's length and CRC-32.

use std::path::Path;

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[test]
fn reference_encoder_fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let manifest = std::fs::read_to_string(dir.join("manifest.txt")).unwrap();
    let mut count = 0;
    let mut failures = Vec::new();
    for line in manifest.lines() {
        let mut parts = line.split(' ');
        let name = parts.next().unwrap();
        let len: usize = parts.next().unwrap().parse().unwrap();
        let crc = u32::from_str_radix(parts.next().unwrap(), 16).unwrap();
        let compressed = std::fs::read(dir.join(format!("{name}.br"))).unwrap();
        let out = match slop_brotli::decompress(&compressed) {
            Ok(out) => out,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        if out.len() != len || crc32(&out) != crc {
            failures.push(format!("{name}: wrong output ({} bytes, expected {len})", out.len()));
        }

        // Truncated and corrupted copies must fail or succeed, never panic.
        for cut in [compressed.len() / 2, compressed.len().saturating_sub(1)] {
            let _ = slop_brotli::decompress(&compressed[..cut]);
        }
        let mut bad = compressed.clone();
        for i in (0..bad.len()).step_by(bad.len() / 50 + 1) {
            bad[i] ^= 0x55;
            let _ = slop_brotli::decompress_limited(&bad, 4 << 20);
            bad[i] ^= 0x55;
        }
        if len > 0 {
            assert_eq!(slop_brotli::decompress_limited(&compressed, len - 1), Err(slop_brotli::BrotliError::TooLarge));
        }
        count += 1;
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert!(count >= 20);
}
