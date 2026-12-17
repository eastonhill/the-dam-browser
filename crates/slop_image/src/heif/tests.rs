use super::*;

fn img(w: u32, h: u32) -> Image {
    // Each pixel's red is its index, so moves are easy to follow.
    let rgba = (0..w * h).flat_map(|i| [i as u8, 0, 0, 255]).collect();
    Image { width: w, height: h, rgba }
}

fn reds(i: &Image) -> Vec<u8> {
    i.rgba.chunks(4).map(|p| p[0]).collect()
}

#[test]
fn rotations_and_mirrors() {
    // 0 1 2
    // 3 4 5
    let a = img(3, 2);
    let r = rotate(a.clone(), 1);
    assert_eq!((r.width, r.height), (2, 3));
    assert_eq!(reds(&r), [2, 5, 1, 4, 0, 3]);
    let r = rotate(a.clone(), 3);
    assert_eq!(reds(&r), [3, 0, 4, 1, 5, 2]);
    assert_eq!(reds(&rotate(a.clone(), 2)), [5, 4, 3, 2, 1, 0]);
    assert_eq!(reds(&mirror(a.clone(), 0)), [2, 1, 0, 5, 4, 3]);
    assert_eq!(reds(&mirror(a.clone(), 1)), [3, 4, 5, 0, 1, 2]);
}

#[test]
fn clean_aperture() {
    let a = img(4, 4);
    // 2x2 centred.
    let c = clap(a.clone(), [(2, 1), (2, 1), (0, 1), (0, 1)]);
    assert_eq!((c.width, c.height), (2, 2));
    assert_eq!(reds(&c), [5, 6, 9, 10]);
    // 2x2 moved one right and one up.
    let c = clap(a.clone(), [(2, 1), (2, 1), (1, 1), (-1, 1)]);
    assert_eq!(reds(&c), [2, 3, 6, 7]);
    // Outside the image: ignored.
    let c = clap(a, [(4, 1), (4, 1), (3, 1), (0, 1)]);
    assert_eq!(c.width, 4);
}

#[test]
fn damaged_boxes_do_not_panic() {
    let mut f = Vec::new();
    f.extend_from_slice(&[0, 0, 0, 20]);
    f.extend_from_slice(b"ftypavif\0\0\0\0avif");
    f.extend_from_slice(&[0, 0, 0, 1]);
    f.extend_from_slice(b"meta");
    f.extend_from_slice(&u64::MAX.to_be_bytes());
    assert!(decode(&f).is_err());
    for n in 0..f.len() {
        let _ = decode(&f[..n]);
    }
}

/// Writes the planes of a HEIF file's primary item, as u16 LE Y, U, V:
/// `HEIF_PLANES=in.heic,out.yuv cargo test -p slop_image --lib dump_planes -- --ignored`.
#[test]
#[ignore]
fn dump_planes() {
    let Ok(arg) = std::env::var("HEIF_PLANES") else { return };
    let (src, dst) = arg.split_once(',').unwrap();
    let data = std::fs::read(src).unwrap();
    let (config, item) = primary_coded_item(&data).unwrap();
    let p = if data.windows(4).any(|w| w == b"hvcC") {
        crate::hevc::decode_image(&config, &item).unwrap()
    } else {
        crate::av1::decode_image(&config, &item).unwrap()
    };
    println!("{}x{} {:?} {:?}", p.width, p.height, p.chroma, p.colour);
    let bytes: Vec<u8> = p.y.iter().chain(&p.u).chain(&p.v).flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(dst, bytes).unwrap();
}
