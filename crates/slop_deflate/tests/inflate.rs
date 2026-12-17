//! Decoding streams written by zlib (see `data/generate.py`), round trips
//! through our own compressor, and malformed input.

use slop_deflate::*;

/// Deterministic, somewhat compressible data. Mirrors `corpus()` in `data/generate.py`.
fn corpus(n: usize, seed: u64) -> Vec<u8> {
    let words: [&[u8]; 20] = [
        b"the",
        b"quick",
        b"brown",
        b"fox",
        b"jumps",
        b"over",
        b"lazy",
        b"dog",
        b"GET",
        b"/index.html",
        b"HTTP/1.1",
        b"200",
        b"404",
        b"<div class=\"mw-body\">",
        b"</div>",
        b"\n",
        b"  ",
        b"0123456789",
        b"\xc3\xa5\xc3\xa4\xc3\xb6",
        b"SlopBrowse",
    ];
    let mut out = Vec::with_capacity(n + 32);
    let mut x = seed;
    while out.len() < n {
        x = (x * 1103515245 + 12345) & 0x7fff_ffff;
        let r = x >> 8;
        if r.is_multiple_of(7) {
            out.extend_from_slice(&[(r >> 3) as u8, (r >> 11) as u8]);
        } else {
            out.extend_from_slice(words[(r % 20) as usize]);
            out.push(b' ');
        }
    }
    out.truncate(n);
    out
}

fn big(small: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < 4_000_000 {
        let start = (i * 37) % 50000;
        out.extend_from_slice(format!("{i:08}").as_bytes());
        out.extend_from_slice(&small[start..start + 3000]);
        i += 1;
    }
    out
}

/// Random bytes: incompressible.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

#[test]
fn checksums() {
    assert_eq!(crc32(b""), 0);
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(adler32(b""), 1);
    assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    let small = corpus(60000, 1);
    assert_eq!(crc32(&small), 3083059279);
    assert_eq!(adler32(&small), 2377776726);
    // Lengths around the slicing-by-8 chunking.
    for n in 0..40 {
        let bitwise = small[..n].iter().fold(!0u32, |mut c, &b| {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            }
            c
        });
        assert_eq!(crc32(&small[..n]), !bitwise);
    }
    // The lane-parallel Adler-32 against the textbook definition, around the
    // 16-byte lanes and the 5552-byte chunks.
    let ff = vec![0xffu8; 12000];
    for n in (0..80).chain([5551, 5552, 5553, 5568, 11104, 11105, 11999]) {
        for d in [&small[..n], &ff[..n]] {
            let (mut a, mut b) = (1u32, 0u32);
            for &x in d {
                a = (a + u32::from(x)) % 65521;
                b = (b + a) % 65521;
            }
            assert_eq!(adler32(d), b << 16 | a, "n = {n}");
        }
    }
    // Enough 0xff bytes to overflow a naive Adler-32.
    assert_eq!(adler32(&vec![0xff; 1 << 20]), 0x8e88ef11);
}

#[test]
fn zlib_levels() {
    let small = corpus(60000, 1);
    for (name, data) in [
        ("0", &include_bytes!("data/small.0.zz")[..]),
        ("1", include_bytes!("data/small.1.zz")),
        ("6", include_bytes!("data/small.6.zz")),
        ("9", include_bytes!("data/small.9.zz")),
    ] {
        assert!(zlib_decompress(data).as_deref() == Ok(&small[..]), "level {name}");
    }
}

#[test]
fn raw_streams() {
    let small = corpus(60000, 1);
    assert!(inflate(include_bytes!("data/small.fixed.raw")).unwrap() == small);
    assert!(inflate(include_bytes!("data/small.flushed.raw")).unwrap() == small);
    // The classic hand-made examples.
    assert_eq!(inflate(&[0x01, 0x00, 0x00, 0xff, 0xff]).unwrap(), b"");
    assert_eq!(inflate(&[0x03, 0x00]).unwrap(), b"");
    assert_eq!(inflate(&[0x4b, 0x04, 0x00]).unwrap(), b"a");
    // "a" then a match of length 258 at distance 1, overlapping itself.
    assert_eq!(inflate(&[0x4b, 0x1c, 0x05, 0x00]).unwrap_or_default().first(), Some(&b'a'));
}

#[test]
fn gzip_members_and_header_fields() {
    let small = corpus(60000, 1);
    assert!(gunzip(include_bytes!("data/multi.gz")).unwrap() == small);
}

#[test]
fn multi_megabyte() {
    let data = big(&corpus(60000, 1));
    assert_eq!(data.len(), 4_000_640);
    assert!(gunzip(include_bytes!("data/big.6.gz")).unwrap() == data);
    let ours = zlib_compress(&data);
    assert!(ours.len() < data.len() / 10, "{}", ours.len());
    assert!(zlib_decompress(&ours).unwrap() == data);
}

#[test]
fn round_trips() {
    let text = corpus(200_000, 3);
    let rand = noise(150_000);
    let mut mixed = text[..5000].to_vec();
    mixed.extend_from_slice(&rand[..5000]);
    mixed.extend_from_slice(&vec![0u8; 70_000]);
    mixed.extend_from_slice(&text[..5000]);
    let cases: [&[u8]; 9] = [
        b"",
        b"a",
        b"ab",
        b"abc",
        b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        b"abcabcabcabcabcabcabcabcabcx",
        &text,
        &rand,
        &mixed,
    ];
    for (i, case) in cases.iter().enumerate() {
        let z = zlib_compress(case);
        assert!(zlib_decompress(&z).as_deref() == Ok(*case), "case {i}");
        assert!(inflate(&deflate_compress(case)).as_deref() == Ok(*case), "case {i}");
    }
    assert!(zlib_compress(&text).len() < text.len() / 2);
    // Incompressible data falls back to stored blocks: five bytes per block
    // of at most 32K symbols (here, bytes).
    assert!(zlib_compress(&rand).len() <= rand.len() + 6 + 5 * 5);
    // Every match length and a spread of distances.
    let mut tricky = Vec::new();
    for len in 3..=260usize {
        let seed = noise(len + 7);
        tricky.extend_from_slice(&seed[7..]);
        tricky.extend_from_slice(&noise(len * 131 % 40000)[..len * 131 % 40000 / 2]);
        tricky.extend_from_slice(&seed[7..]);
    }
    assert!(inflate(&deflate_compress(&tricky)).unwrap() == tricky);
}

#[test]
fn truncated_input_is_an_error() {
    for data in [
        &include_bytes!("data/small.9.zz")[..],
        include_bytes!("data/small.0.zz"),
        include_bytes!("data/small.fixed.raw"),
    ] {
        let step = data.len() / 211 + 1;
        for cut in (0..data.len()).step_by(step).chain(data.len() - 6..data.len()) {
            assert!(zlib_decompress(&data[..cut]).is_err(), "cut at {cut}");
        }
    }
    let gz = include_bytes!("data/multi.gz");
    for cut in (0..gz.len() - 17).step_by(97).chain(0..40) {
        assert!(gunzip(&gz[..cut]).is_err(), "cut at {cut}");
    }
    assert_eq!(inflate(&[]), Err(InflateError::Truncated));
    assert_eq!(zlib_decompress(&[0x78]), Err(InflateError::Truncated));
    let raw = include_bytes!("data/small.fixed.raw");
    for cut in (0..raw.len() - 1).step_by(53) {
        assert!(inflate(&raw[..cut]).is_err(), "cut at {cut}");
    }
}

#[test]
fn lossy_returns_the_decoded_prefix() {
    let small = corpus(60000, 1);
    let z = include_bytes!("data/small.6.zz");
    let part = zlib_decompress_lossy(&z[..z.len() / 2], usize::MAX);
    assert!(part.len() > 20000 && part.len() < 40000);
    assert!(small.starts_with(&part));
    assert!(zlib_decompress_lossy(z, usize::MAX) == small);
    assert!(zlib_decompress_lossy(z, 1234) == small[..1234]);
}

#[test]
fn corrupt_input_is_an_error() {
    assert_eq!(inflate(&[0x07]), Err(InflateError::InvalidBlockType));
    assert_eq!(inflate(&[0x01, 0x01, 0x00, 0x00, 0x00, 0x41]), Err(InflateError::InvalidStoredLength));
    // Fixed block starting with a match: nothing to copy from.
    assert_eq!(inflate(&[0x03, 0x02]).err(), Some(InflateError::InvalidDistance));
    assert!(matches!(zlib_decompress(&[0x78, 0x9d, 0x03, 0x00, 0, 0, 0, 1]), Err(InflateError::BadHeader(_))));
    assert!(matches!(zlib_decompress(&[0x79, 0x9c]), Err(InflateError::BadHeader(_))));
    assert!(matches!(gunzip(b"<html>not gzip</html>"), Err(InflateError::BadHeader(_))));

    let mut z = include_bytes!("data/small.9.zz").to_vec();
    let n = z.len();
    z[n - 1] ^= 1;
    assert_eq!(zlib_decompress(&z), Err(InflateError::ChecksumMismatch));
    let mut gz = include_bytes!("data/big.6.gz").to_vec();
    let n = gz.len();
    gz[n - 6] ^= 0x80;
    assert_eq!(gunzip(&gz), Err(InflateError::ChecksumMismatch));

    // Flip bits all over valid streams: must return (anything) without panicking.
    let orig = include_bytes!("data/small.6.zz");
    let rand = noise(4096);
    for i in 0..3000usize {
        let mut z = orig.to_vec();
        let at = (i * 7919) % z.len().min(if i % 2 == 0 { 200 } else { usize::MAX });
        z[at] ^= 1 << (i % 8);
        z[(at + usize::from(rand[i])) % orig.len()] ^= rand[i + 1];
        let _ = zlib_decompress(&z);
        let _ = inflate(&z[2..]);
    }
    // And pure noise, as every block type.
    for i in 0..2000usize {
        let mut d = rand[i..i + 300 + i % 97].to_vec();
        d[0] = d[0] & !7 | [1, 3, 5, 4][i % 4];
        let _ = inflate(&d);
        let _ = gunzip(&d);
    }
}

#[test]
fn output_is_capped() {
    // The limit machinery, through the lossy path (the real limit is 1 GiB).
    let zeros = vec![0u8; 8 << 20];
    let z = zlib_compress(&zeros);
    assert!(z.len() < zeros.len() / 100);
    assert_eq!(zlib_decompress_lossy(&z, 1 << 20).len(), 1 << 20);
    assert!(zlib_decompress(&z).unwrap() == zeros);
}

/// Extra check against arbitrary files: point `SLOP_DEFLATE_CORPUS` at a
/// directory of `name` + `name.gz` / `name.zz` / `name.raw` files.
#[test]
fn external_corpus() {
    let Ok(dir) = std::env::var("SLOP_DEFLATE_CORPUS") else { return };
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let decode: fn(&[u8]) -> Result<Vec<u8>, InflateError> = match path.extension().and_then(|e| e.to_str()) {
            Some("gz") => gunzip,
            Some("zz") => zlib_decompress,
            Some("raw") => inflate,
            _ => continue,
        };
        let expected = std::fs::read(path.with_extension("")).unwrap();
        let start = std::time::Instant::now();
        let got = decode(&std::fs::read(&path).unwrap());
        let elapsed = start.elapsed();
        assert!(got.as_deref() == Ok(&expected[..]), "{}", path.display());
        println!("{}: {} bytes in {elapsed:?}", path.display(), expected.len());
        checked += 1;
    }
    assert!(checked > 0);
}
