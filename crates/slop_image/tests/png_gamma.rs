//! PNG `gAMA`: samples are brought to sRGB, unless `sRGB` or `iCCP` says
//! otherwise.

use slop_image::decode;

fn chunk(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut c = (body.len() as u32).to_be_bytes().to_vec();
    c.extend_from_slice(kind);
    c.extend_from_slice(body);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(body);
    c.extend_from_slice(&slop_deflate::crc32(&crc_input).to_be_bytes());
    c
}

/// A 4x1 RGBA PNG with grey levels 0, 64, 128, 255 at alpha 200, after
/// the given chunks.
fn png(extra: &[Vec<u8>]) -> Vec<u8> {
    let mut raw = vec![0];
    for v in [0u8, 64, 128, 255] {
        raw.extend_from_slice(&[v, v, v, 200]);
    }
    let mut p = b"\x89PNG\r\n\x1a\n".to_vec();
    p.extend(chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 1, 8, 6, 0, 0, 0]));
    for c in extra {
        p.extend_from_slice(c);
    }
    p.extend(chunk(b"IDAT", &slop_deflate::zlib_compress(&raw)));
    p.extend(chunk(b"IEND", &[]));
    p
}

fn greys(data: &[u8]) -> Vec<u8> {
    let image = decode(data).unwrap();
    assert!(image.rgba.iter().skip(3).step_by(4).all(|&a| a == 200), "alpha is left alone");
    image.rgba.iter().step_by(4).copied().collect()
}

#[test]
fn gamma_is_applied() {
    let gama = |g: u32| chunk(b"gAMA", &g.to_be_bytes());
    // No gAMA, and the usual 1/2.2: unchanged.
    assert_eq!(greys(&png(&[])), [0, 64, 128, 255]);
    assert_eq!(greys(&png(&[gama(45455)])), [0, 64, 128, 255]);
    // Linear samples (gamma 1.0) come out lighter in sRGB: 128 is 0.502
    // linear, which sRGB encodes as 188.
    assert_eq!(greys(&png(&[gama(100_000)])), [0, 137, 188, 255]);
    // Gamma 1/1.8 (old Macs): a little lighter.
    let mac = greys(&png(&[gama(55556)]));
    assert!((75..90).contains(&mac[1]) && (140..150).contains(&mac[2]), "{mac:?}");
    // sRGB or an ICC profile override gAMA.
    assert_eq!(greys(&png(&[gama(100_000), chunk(b"sRGB", &[0])])), [0, 64, 128, 255]);
    assert_eq!(greys(&png(&[chunk(b"iCCP", b"x\0\0"), gama(100_000)])), [0, 64, 128, 255]);
    // Zero is meaningless.
    assert_eq!(greys(&png(&[gama(0)])), [0, 64, 128, 255]);
}
