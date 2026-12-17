//! Never-panic fuzzing over mutated reference-encoder streams: bit flips,
//! byte overwrites, insertions, deletions, truncation, splices between
//! streams and damage concentrated in the stream and meta-block headers.
//! Every call must return; limited decoding must respect its limit and
//! decoding must be deterministic.

use std::path::Path;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

fn seeds() -> Vec<Vec<u8>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "br"))
        .collect();
    names.sort();
    names.iter().map(|p| std::fs::read(p).unwrap()).collect()
}

fn mutate(rng: &mut Rng, seed: &[u8], other: &[u8]) -> Vec<u8> {
    let mut d = seed.to_vec();
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(d.len());
        match rng.below(7) {
            0 if !d.is_empty() => d[at] ^= 1 << rng.below(8),
            1 if !d.is_empty() => d[at] = rng.next() as u8,
            2 => d.insert(at, rng.next() as u8),
            3 if !d.is_empty() => {
                d.remove(at);
            }
            4 => d.truncate(at),
            5 if !other.is_empty() => {
                let from = rng.below(other.len());
                let len = rng.below(48).min(other.len() - from);
                d.splice(at..at, other[from..from + len].iter().copied());
            }
            _ if !d.is_empty() => {
                // The headers and prefix code descriptions live up front.
                let h = rng.below(d.len().min(24));
                d[h] ^= 1 << rng.below(8);
            }
            _ => {}
        }
    }
    d
}

#[test]
fn mutated_streams_never_panic() {
    let seeds = seeds();
    assert!(seeds.len() >= 25);
    let mut rng = Rng(0x5eed_0fb2_0711);
    let mut ok = 0;
    for round in 0..8000 {
        let seed = &seeds[round % seeds.len()];
        let other = &seeds[rng.below(seeds.len())];
        let d = mutate(&mut rng, seed, other);
        let limit = rng.below(200_000);
        if let Ok(out) = slop_brotli::decompress_limited(&d, limit) {
            assert!(out.len() <= limit, "round {round}");
            ok += 1;
        }
        let full = slop_brotli::decompress_limited(&d, 1 << 22);
        assert_eq!(full, slop_brotli::decompress_limited(&d, 1 << 22), "round {round}");
    }
    assert!(ok > 0);
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(7);
    for i in 0..5000 {
        let len = rng.below(400);
        let mut d: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if let Some(first) = d.first_mut() {
            // Cycle through window sizes and the ISLAST/ISLASTEMPTY bits.
            *first = (i % 256) as u8;
        }
        let _ = slop_brotli::decompress_limited(&d, 1 << 20);
    }
}
