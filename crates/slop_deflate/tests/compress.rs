//! The compressor: round trips at every level, block type selection and
//! compression ratio against zlib's own output.

use slop_deflate::*;

fn text(n: usize) -> Vec<u8> {
    // Something HTML-ish with repetition at many distances.
    let mut out = Vec::new();
    let mut x = 12345u64;
    while out.len() < n {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let k = (x >> 40) as usize;
        let piece = match k % 9 {
            0 => format!("<div class=\"item-{}\">", k % 50),
            1 => "</div>\n".to_string(),
            2 => format!("<a href=\"/wiki/Page_{}\">link {}</a> ", k % 300, k % 7),
            3 => "the quick brown fox jumps over the lazy dog. ".to_string(),
            4 => format!("{} ", k % 100000),
            5 => "<p>Lorem ipsum dolor sit amet, consectetur adipiscing elit.</p>\n".to_string(),
            6 => "    ".to_string(),
            7 => format!("<span id=\"s{k}\">"),
            _ => "</span>".to_string(),
        };
        out.extend_from_slice(piece.as_bytes());
    }
    out.truncate(n);
    out
}

fn noise(n: usize, mut x: u64) -> Vec<u8> {
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A raster like a PNG's filtered scanlines: smooth gradients and flat areas.
fn image_rows(w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..h {
        out.push(1); // "Sub" filter byte
        for x in 0..w {
            let v = if (x / 40 + y / 40) % 2 == 0 { 0 } else { ((x * 3 + y) % 7) as u8 };
            out.extend_from_slice(&[v, v.wrapping_add(1), 0, 0]);
        }
    }
    out
}

#[test]
fn every_level_round_trips() {
    let mut mixed = text(30_000);
    mixed.extend_from_slice(&noise(20_000, 7));
    mixed.extend_from_slice(&vec![b'z'; 100_000]);
    mixed.extend_from_slice(&text(70_000));
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        b"a".to_vec(),
        b"abcabcabcabcabcabc".to_vec(),
        vec![0; 1000],
        text(300_000),
        noise(100_000, 3),
        mixed,
        image_rows(300, 200),
    ];
    for level in 0..=9u8 {
        for (i, case) in cases.iter().enumerate() {
            let raw = deflate_compress_level(case, level);
            assert!(inflate(&raw).as_deref() == Ok(&case[..]), "level {level} case {i}");
            let z = zlib_compress_level(case, level);
            assert!(zlib_decompress(&z).as_deref() == Ok(&case[..]), "zlib level {level} case {i}");
            let gz = gzip_compress(case, level);
            assert!(gunzip(&gz).as_deref() == Ok(&case[..]), "gzip level {level} case {i}");
        }
    }
}

#[test]
fn levels_trade_size_for_effort() {
    let data = text(500_000);
    let sizes: Vec<usize> = (0..=9).map(|l| deflate_compress_level(&data, l).len()).collect();
    assert!(sizes[0] > data.len(), "level 0 stores");
    assert!(sizes[1] < data.len() / 3, "{sizes:?}");
    assert!(sizes[9] <= sizes[1], "{sizes:?}");
    assert!(sizes[6] <= sizes[4] + sizes[4] / 50, "{sizes:?}");
}

#[test]
fn dynamic_blocks_beat_fixed_and_match_zlib() {
    // The fixture corpus as compressed by zlib at level 6, see data/generate.py.
    let zz = include_bytes!("data/small.6.zz");
    let small = zlib_decompress(zz).unwrap();
    let ours = zlib_compress(&small);
    // Within 5% of zlib -6.
    assert!(ours.len() * 100 <= zz.len() * 105, "ours {} vs zlib {}", ours.len(), zz.len());
    // The first block of compressible text uses a dynamic code (BTYPE = 2).
    assert_eq!((ours[2] >> 1) & 3, 2);
    // The fixed-Huffman stream for the same data is noticeably larger.
    let fixed = include_bytes!("data/small.fixed.raw");
    assert!(ours.len() < fixed.len() * 95 / 100, "ours {} fixed {}", ours.len(), fixed.len());
    println!("zlib -6: {} bytes, ours: {}, fixed-only: {}", zz.len(), ours.len(), fixed.len());
}

#[test]
fn incompressible_data_is_stored() {
    let rand = noise(200_000, 99);
    let raw = deflate_compress(&rand);
    // Five bytes of header per 64 KiB stored block, plus a little slack for a
    // block boundary falling inside a chunk.
    assert!(raw.len() <= rand.len() + 5 * 8, "{}", raw.len());
    assert_eq!(inflate(&raw).unwrap(), rand);
}

#[test]
fn long_runs_and_window_edges() {
    // Matches exactly at the 32 KiB window edge and maximal-length runs.
    let block = noise(32768, 5);
    let mut data = block.clone();
    data.extend_from_slice(&block);
    data.extend_from_slice(&block[..1000]);
    data.extend_from_slice(&vec![7u8; 258 * 10 + 1]);
    for level in [1, 6, 9] {
        let raw = deflate_compress_level(&data, level);
        assert!(raw.len() < data.len() / 2 + 200, "level {level}: {}", raw.len());
        assert!(inflate(&raw).unwrap() == data, "level {level}");
    }
}

#[test]
fn gzip_header_crc_is_verified() {
    let body = gzip_compress(b"hello hello hello", 6);
    // Rebuild the header with FNAME and FHCRC set.
    let mut header = vec![0x1f, 0x8b, 8, 0x08 | 0x02, 0, 0, 0, 0, 0, 255];
    header.extend_from_slice(b"x.txt\0");
    let hcrc = crc32(&header) as u16;
    let mut good = header.clone();
    good.extend_from_slice(&hcrc.to_le_bytes());
    good.extend_from_slice(&body[10..]);
    assert_eq!(gunzip(&good).unwrap(), b"hello hello hello");
    let mut bad = header;
    bad.extend_from_slice(&(hcrc ^ 1).to_le_bytes());
    bad.extend_from_slice(&body[10..]);
    assert!(matches!(gunzip(&bad), Err(InflateError::BadHeader(_))));
    assert_eq!(crc32_update(crc32(b"hello "), b"world"), crc32(b"hello world"));
}
