//! Hierarchical JPEG (T.81 annex J): the `jpeghier_*` fixtures (see
//! `data/generate_jpeg12_hier.py`, whose encoder reconstructs with the same
//! integer IDCT, so the pixels must be identical), and hand-made edge cases.

use slop_image::{ImageError, decode};
use std::path::PathBuf;

fn data(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

fn names() -> Vec<String> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().to_string())
        .filter(|n| n.starts_with("jpeghier_") && n.ends_with(".jpg"))
        .collect();
    out.sort();
    out
}

#[test]
fn fixtures_decode_exactly() {
    let names = names();
    assert!(names.len() >= 8, "only {} fixtures", names.len());
    for name in names {
        let expected = data(&format!("{name}.rgba"));
        let image = decode(&data(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let width = u32::from_le_bytes(expected[0..4].try_into().unwrap());
        let height = u32::from_le_bytes(expected[4..8].try_into().unwrap());
        assert_eq!((image.width, image.height), (width, height), "{name}");
        let bad = image.rgba.iter().zip(&expected[8..]).filter(|(a, b)| a != b).count();
        assert_eq!(bad, 0, "{name}: {bad} samples differ");
    }
}

/// Byte offsets of the markers `marker` in a file.
fn find(file: &[u8], marker: u8) -> Vec<usize> {
    file.windows(2).enumerate().filter(|(_, w)| w[0] == 0xff && w[1] == marker).map(|(i, _)| i).collect()
}

/// A file cut off after its first frame shows that frame, stretched to
/// the full size: like a progressive JPEG's first scans.
#[test]
fn truncated_file_shows_the_first_frames() {
    let file = data("jpeghier_grey_dct_lossless.jpg");
    let expected = data("jpeghier_grey_dct_lossless.jpg.rgba");
    // Up to the second EXP: the first frame and the first differential one.
    let exp = find(&file, 0xdf);
    // The closer to the end, the closer to the full picture.
    for (cut, limit) in [(exp[0], 20.0), (exp[1], 12.0), (file.len() - 40, 4.0)] {
        let image = decode(&file[..cut]).unwrap();
        assert_eq!((image.width, image.height), (37, 23));
        let diff: u64 = image.rgba.iter().zip(&expected[8..]).map(|(&a, &b)| u64::from(a.abs_diff(b))).sum();
        let mean = diff as f64 / image.rgba.len() as f64;
        assert!(mean < limit, "cut at {cut}: mean difference {mean}");
    }
}

/// A differential frame without DHP, or a DHP after the first frame, is
/// invalid; EXP outside hierarchical mode too.
#[test]
fn markers_out_of_place() {
    let file = data("jpeghier_grey_progressive.jpg");
    let dhp = find(&file, 0xde)[0];
    // Turn the DHP into a COM segment: the frames are then on their own.
    let mut no_dhp = file.clone();
    no_dhp[dhp + 1] = 0xfe;
    assert!(matches!(decode(&no_dhp), Err(ImageError::Invalid(_))));
    // An EXP before any frame, without a DHP.
    let one = data("jpeg_444.jpg");
    let mut with_exp = one[..2].to_vec();
    with_exp.extend_from_slice(&[0xff, 0xdf, 0, 3, 0x11]);
    with_exp.extend_from_slice(&one[2..]);
    assert!(matches!(decode(&with_exp), Err(ImageError::Invalid(_))));
    // A second DHP.
    let mut twice = file[..dhp].to_vec();
    let len = usize::from(u16::from_be_bytes([file[dhp + 2], file[dhp + 3]]));
    twice.extend_from_slice(&file[dhp..dhp + 2 + len]);
    twice.extend_from_slice(&file[dhp..]);
    assert!(matches!(decode(&twice), Err(ImageError::Invalid(_))));
}

/// A differential frame whose reference was never made (its component
/// missing from the first frame) is skipped; the image is still shown.
#[test]
fn differential_frame_for_an_unknown_component() {
    let mut file = data("jpeghier_grey_dct_lossless.jpg");
    // The second frame (the first differential one) calls its component 9.
    let sof = find(&file, 0xc5)[0];
    assert_eq!(file[sof + 10], 1);
    file[sof + 10] = 9;
    // ...and so does its scan.
    let sos = find(&file[sof..], 0xda)[0] + sof;
    file[sos + 5] = 9;
    let image = decode(&file).unwrap();
    assert_eq!((image.width, image.height), (37, 23));
}

/// A differential frame bigger than its expanded reference: the reference's
/// last row and column carry on.
#[test]
fn frame_larger_than_its_reference() {
    let mut file = data("jpeghier_grey_dct_lossless.jpg");
    // Remove the second EXP: the last two frames then refer to a reference
    // of half their size, unexpanded.
    let exp = find(&file, 0xdf)[1];
    file.drain(exp..exp + 5);
    let image = decode(&file).unwrap();
    assert_eq!((image.width, image.height), (37, 23));
}

#[test]
fn damaged_files_do_not_panic() {
    let mut seed = 4242u64;
    for name in names() {
        let file = data(&name);
        for cut in (0..file.len()).step_by(11) {
            let _ = decode(&file[..cut]);
        }
        for _ in 0..300 {
            let mut bad = file.clone();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = seed as usize % bad.len();
                bad[at] = (seed >> 32) as u8;
            }
            if let Ok(image) = decode(&bad) {
                assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4, "{name}");
            }
        }
    }
}
