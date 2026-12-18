#![no_main]
use libfuzzer_sys::fuzz_target;

const LIMIT: usize = 256 * 1024;

fuzz_target!(|data: &[u8]| {
    // Brotli decompression (bounded) + round-trip compression
    let _ = slop_brotli::decompress_limited_exact(data, LIMIT);
    if data.len() <= 8192 {
        let compressed = slop_brotli::compress(data);
        let decoded = slop_brotli::decompress_limited(&compressed, data.len() + 64)
            .expect("brotli compress output must decompress");
        assert_eq!(decoded, data);
    }

    // Deflate / zlib / gzip decompression (bounded lossy + streaming)
    let _ = slop_deflate::zlib_decompress_lossy(data, LIMIT);
    for fmt in [
        slop_deflate::Format::DeflateRaw,
        slop_deflate::Format::Zlib,
        slop_deflate::Format::Gzip,
    ] {
        let mut s = slop_deflate::DecompressStream::new(fmt);
        let mid = data.len() / 2;
        if let Ok((out1, _)) = s.push(&data[..mid]) {
            if out1.len() < LIMIT {
                if let Ok((out2, _)) = s.push(&data[mid..]) {
                    if out1.len() + out2.len() < LIMIT {
                        let _ = s.finish();
                    }
                }
            }
        }
    }

    // Round-trip deflate/gzip/zlib streaming compression on small inputs
    if data.len() <= 4096 {
        let gz = slop_deflate::gzip_compress(data, slop_deflate::DEFAULT_LEVEL);
        let dec = slop_deflate::gunzip(&gz).expect("gzip_compress output must gunzip");
        assert_eq!(dec, data);
    }
});
