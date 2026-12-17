//! Restart markers in unexpected places (T.81 annex B.2.1 / E.1.4):
//! missing, stale, duplicated, preceded by fill bytes, or reached early.
//! Damage costs at most the intervals it touches.

use slop_image::decode;
use std::path::PathBuf;

const NAME: &str = "jpeg_444_restart_rows.jpg";

fn data(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name)).unwrap()
}

/// Offsets of the RSTn markers (the `FF` byte) in the first scan.
fn restart_markers(bytes: &[u8]) -> Vec<usize> {
    let sos = bytes.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    (sos..bytes.len() - 1).filter(|&i| bytes[i] == 0xff && (0xd0..=0xd7).contains(&bytes[i + 1])).collect()
}

/// The fixture has one restart interval per MCU row (8 pixel rows), 51 pixels wide.
fn rows(image: &[u8], intervals: std::ops::Range<usize>) -> &[u8] {
    let row = 51 * 4 * 8;
    &image[intervals.start * row..(intervals.end * row).min(image.len())]
}

fn worst(a: &[u8], b: &[u8]) -> u8 {
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

#[test]
fn the_fixture_has_restart_rows() {
    let bytes = data(NAME);
    let rst = restart_markers(&bytes);
    assert_eq!(rst.len(), 4, "five MCU rows, four markers");
    assert_eq!(bytes[rst[0] + 1], 0xd0);
    assert_eq!(bytes[rst[1] + 1], 0xd1);
}

#[test]
fn a_lost_interval_does_not_shift_the_rest() {
    let bytes = data(NAME);
    let good = decode(&bytes).unwrap().rgba;
    let rst = restart_markers(&bytes);
    // Cut out RST0 and the second interval's data: RST1 now comes where RST0
    // was expected. The second interval is lost; the rest stays in place.
    let mut bad = bytes[..rst[0]].to_vec();
    bad.extend_from_slice(&bytes[rst[1]..]);
    let image = decode(&bad).unwrap().rgba;
    assert_eq!(rows(&image, 0..1), rows(&good, 0..1));
    assert!(rows(&image, 1..2).iter().enumerate().all(|(i, &v)| i % 4 == 3 || v == 128), "lost: mid-grey");
    assert_eq!(rows(&image, 2..5), rows(&good, 2..5));
    // Two intervals lost.
    let mut bad = bytes[..rst[0]].to_vec();
    bad.extend_from_slice(&bytes[rst[2]..]);
    let image = decode(&bad).unwrap().rgba;
    assert_eq!(rows(&image, 3..5), rows(&good, 3..5));
}

#[test]
fn stale_and_duplicate_markers_are_skipped() {
    let bytes = data(NAME);
    let good = decode(&bytes).unwrap().rgba;
    let rst = restart_markers(&bytes);
    // A repeated RST0 just before RST1, and an old RST0 before RST2.
    let mut bad = bytes[..rst[1]].to_vec();
    bad.extend_from_slice(&[0xff, 0xd0]);
    bad.extend_from_slice(&bytes[rst[1]..rst[2]]);
    bad.extend_from_slice(&[0xff, 0xd0]);
    bad.extend_from_slice(&bytes[rst[2]..]);
    assert_eq!(decode(&bad).unwrap().rgba, good);
}

#[test]
fn fill_bytes_before_markers() {
    let bytes = data(NAME);
    let good = decode(&bytes).unwrap().rgba;
    let mut padded = Vec::new();
    let rst = restart_markers(&bytes);
    let mut last = 0;
    for &at in &rst {
        padded.extend_from_slice(&bytes[last..at]);
        padded.extend_from_slice(&[0xff, 0xff, 0xff]);
        last = at;
    }
    padded.extend_from_slice(&bytes[last..]);
    assert_eq!(decode(&padded).unwrap().rgba, good);
}

#[test]
fn an_interval_cut_short_loses_only_itself() {
    let bytes = data(NAME);
    let good = decode(&bytes).unwrap().rgba;
    let rst = restart_markers(&bytes);
    // Drop most of the second interval's data, keeping its marker: the
    // decoder runs into RST1 early, and must not give up on the scan.
    let mut bad = bytes[..rst[0] + 2 + 4].to_vec();
    bad.extend_from_slice(&bytes[rst[1]..]);
    let image = decode(&bad).unwrap().rgba;
    assert_eq!(rows(&image, 0..1), rows(&good, 0..1));
    assert_ne!(rows(&image, 1..2), rows(&good, 1..2));
    assert_eq!(rows(&image, 2..5), rows(&good, 2..5));
}

#[test]
fn a_marker_with_the_wrong_number_far_off_is_taken_as_the_expected_one() {
    // RST4 where RST1 belongs (three ahead): libjpeg takes it as RST1.
    let bytes = data(NAME);
    let good = decode(&bytes).unwrap().rgba;
    let rst = restart_markers(&bytes);
    let mut bad = bytes.clone();
    bad[rst[1] + 1] = 0xd4;
    assert_eq!(decode(&bad).unwrap().rgba, good);
}

#[test]
fn progressive_scans_resynchronise_too() {
    let name = "jpeg_progressive_422_restart.jpg";
    let bytes = data(name);
    let good = decode(&bytes).unwrap().rgba;
    // Every scan's RST0 renamed to RST1: in each scan the first boundary
    // looks lost, later ones are found again. The picture is damaged but
    // most of it survives.
    let mut bad = bytes.clone();
    let mut in_scan = false;
    for i in 0..bad.len() - 1 {
        if bad[i] == 0xff {
            match bad[i + 1] {
                0xda => in_scan = true,
                0xd0 if in_scan => bad[i + 1] = 0xd1,
                0xd1..=0xd7 => {}
                0x00 | 0xff => {}
                _ => in_scan = false,
            }
        }
    }
    let image = decode(&bad).unwrap().rgba;
    let close = image.chunks(4).zip(good.chunks(4)).filter(|(a, b)| worst(a, b) <= 2).count();
    assert!(close * 2 > good.len() / 4, "{close} of {}", good.len() / 4);
}
