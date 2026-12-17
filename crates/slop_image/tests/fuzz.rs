//! Structure-aware mutation fuzzing of every fixture: besides flipped bytes
//! (see robust.rs), whole runs are inserted, deleted, duplicated and
//! swapped, format markers are spliced in, and length fields are bent.
//! Nothing may panic or take absurdly long.
//!
//! `SLOP_FUZZ_ROUNDS` sets the rounds per fixture (default 150); a failure
//! prints the fixture, the round and the seed so it can be replayed.

use slop_image::{decode, decode_animation};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn all_fixtures() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if !name.ends_with(".rgba") && !name.ends_with(".py") {
            out.push((name, std::fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { self.next() % n }
    }
}

/// Byte sequences that mean something to one of the decoders.
const TOKENS: &[&[u8]] = &[
    // JPEG markers: restarts, tables, frames, scans, end, fill bytes.
    &[0xff, 0xd0],
    &[0xff, 0xd3],
    &[0xff, 0xd7],
    &[0xff, 0xff, 0xff],
    &[0xff, 0x00],
    &[0xff, 0xc4],
    &[0xff, 0xdb],
    &[0xff, 0xda],
    &[0xff, 0xdd, 0x00, 0x04, 0x00, 0x01],
    &[0xff, 0xd9],
    &[0xff, 0xc2],
    &[0xff, 0xe2, 0x00, 0x10, b'I', b'C', b'C', b'_', b'P', b'R', b'O', b'F', b'I', b'L', b'E', 0, 1, 1],
    // PNG chunk types.
    b"IDAT",
    b"IEND",
    b"fcTL",
    b"iCCP",
    b"\0\0\0\x04gAMA\0\0\xff\xff",
    // RIFF / WebP.
    b"VP8 ",
    b"VP8L",
    b"ANMF",
    b"ALPH",
    b"ICCP",
    // GIF blocks.
    &[0x21, 0xf9, 0x04],
    &[0x2c],
    &[0x3b],
    // Extremes.
    &[0xff, 0xff, 0xff, 0xff],
    &[0, 0, 0, 0],
    &[0x7f, 0xff, 0xff, 0xff],
];

fn mutate(rng: &mut Rng, bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    for _ in 0..1 + rng.below(4) {
        if out.is_empty() {
            break;
        }
        // Bias towards the headers.
        let span = if rng.below(2) == 0 { out.len() } else { out.len().min(512) };
        let at = rng.below(span);
        let len = 1 + rng.below(32);
        match rng.below(8) {
            // Delete a run.
            0 => {
                let end = (at + len).min(out.len());
                out.drain(at..end);
            }
            // Duplicate a run in place.
            1 => {
                let end = (at + len).min(out.len());
                let run = out[at..end].to_vec();
                out.splice(at..at, run);
            }
            // Insert a token.
            2 => {
                let token = TOKENS[rng.below(TOKENS.len())];
                out.splice(at..at, token.iter().copied());
            }
            // Overwrite with a token.
            3 => {
                let token = TOKENS[rng.below(TOKENS.len())];
                for (i, &b) in token.iter().enumerate() {
                    if let Some(slot) = out.get_mut(at + i) {
                        *slot = b;
                    }
                }
            }
            // Swap two runs.
            4 => {
                let other = rng.below(out.len());
                for i in 0..len {
                    if at + i < out.len() && other + i < out.len() {
                        out.swap(at + i, other + i);
                    }
                }
            }
            // Bend a 16- or 32-bit field (lengths, sizes) up or down.
            5 => {
                let delta = [1u32, 2, 4, 255, 0x100, 0x7fff, 0xffff][rng.below(7)];
                let up = rng.below(2) == 0;
                for i in (0..2 + 2 * rng.below(2)).rev() {
                    if let Some(b) = out.get_mut(at + i) {
                        let d = (delta >> (8 * (i % 4))) as u8;
                        *b = if up { b.wrapping_add(d) } else { b.wrapping_sub(d) };
                    }
                }
            }
            // Truncate, and maybe append junk.
            6 => {
                out.truncate(at.max(1));
                for _ in 0..rng.below(3) * 16 {
                    out.push(rng.next() as u8);
                }
            }
            // Random bytes.
            _ => {
                for i in 0..len.min(4) {
                    if let Some(b) = out.get_mut(at + i) {
                        *b = rng.next() as u8;
                    }
                }
            }
        }
    }
    out
}

fn check(bytes: &[u8]) {
    if let Ok(image) = decode(bytes) {
        assert!(image.width > 0 && image.height > 0);
        assert_eq!(image.rgba.len(), image.width as usize * image.height as usize * 4);
    }
    if let Ok(anim) = decode_animation(bytes) {
        assert!(!anim.frames.is_empty());
        for frame in anim.frames {
            assert_eq!((frame.image.width, frame.image.height), (anim.width, anim.height));
            assert_eq!(frame.image.rgba.len(), anim.width as usize * anim.height as usize * 4);
        }
    }
}

#[test]
fn structural_mutations_do_not_panic() {
    let rounds = std::env::var("SLOP_FUZZ_ROUNDS").ok().and_then(|r| r.parse().ok()).unwrap_or(150);
    // Generous: debug builds on a busy machine. A hang would blow far past it.
    let limit = Duration::from_secs(10);
    // The fixtures are shared out over the machine's threads; each keeps the
    // seed of its place in the sorted list, so a failure is reproducible.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixtures = all_fixtures();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((name, bytes)) = fixtures.get(index) else { break };
                    let seed = 0x2545_f491_4f6c_dd1d ^ (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let mut rng = Rng(seed);
                    for round in 0..rounds {
                        let bad = mutate(&mut rng, bytes);
                        let start = Instant::now();
                        let result = std::panic::catch_unwind(|| check(&bad));
                        assert!(result.is_ok(), "{name} round {round} (seed {seed:#x}): panicked");
                        assert!(start.elapsed() < limit, "{name} round {round} (seed {seed:#x}): took {:?}", start.elapsed());
                    }
                }
            });
        }
    });
}

/// Every pair of fixtures of the same format, spliced at a few points: the
/// headers of one with the data of another.
#[test]
fn spliced_fixtures_do_not_panic() {
    let fixtures = all_fixtures();
    let mut rng = Rng(7);
    for (a_name, a) in &fixtures {
        let ext = a_name.rsplit('.').next().unwrap();
        let partners: Vec<_> = fixtures.iter().filter(|(n, _)| n != a_name && n.ends_with(ext)).collect();
        for _ in 0..4 {
            if partners.is_empty() {
                break;
            }
            let (b_name, b) = partners[rng.below(partners.len())];
            let (cut_a, cut_b) = (rng.below(a.len()), rng.below(b.len()));
            let mut spliced = a[..cut_a].to_vec();
            spliced.extend_from_slice(&b[cut_b..]);
            let result = std::panic::catch_unwind(|| check(&spliced));
            assert!(result.is_ok(), "{a_name}[..{cut_a}] + {b_name}[{cut_b}..]");
        }
    }
}

/// Found by the fuzzer: a 1x1 lossy WebP whose frame header was bent to
/// claim 5633x3931 pixels. Its few bytes run out in the first macroblock
/// row; decoding millions of macroblocks from made-up zeros took seconds.
/// Now it stops there and the undecoded rows are transparent.
#[test]
fn a_tiny_vp8_claiming_a_huge_size_stops_early() {
    let mut bytes =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/webp_lossy_1x1.webp")).unwrap();
    bytes[26..30].copy_from_slice(&[0x01, 0x16, 0x5b, 0x0f]);
    let start = Instant::now();
    let image = decode(&bytes).unwrap();
    assert_eq!((image.width, image.height), (5633, 3931));
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    let last_row = &image.rgba[image.rgba.len() - 5633 * 4..];
    assert!(last_row.iter().all(|&v| v == 0));
}
