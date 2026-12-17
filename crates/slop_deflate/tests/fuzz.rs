//! Never-panic fuzzing: valid streams of every block type are mutated
//! (bit flips, byte overwrites, insertions, deletions, truncation, splices)
//! and fed to every decoder. Each call must return without panicking, the
//! lossy decoder must respect its limit, and decoding must be deterministic.

use slop_deflate::*;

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
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let text: Vec<u8> = (0..20_000)
        .map(|i| b"<p>the quick brown fox</p>\n jumps over 0123456789 lazy dogs"[(i * 7 + i / 13) % 58])
        .collect();
    let noise: Vec<u8> = (0..3000).map(|_| rng.next() as u8).collect();
    let mut out = vec![
        include_bytes!("data/small.6.zz").to_vec(),
        include_bytes!("data/small.0.zz").to_vec(),
        include_bytes!("data/multi.gz").to_vec(),
    ];
    for level in [0, 1, 4, 9] {
        out.push(zlib_compress_level(&text, level));
        out.push(gzip_compress(&text[..5000], level));
        out.push(deflate_compress_level(&noise, level));
    }
    out.push(include_bytes!("data/small.fixed.raw").to_vec());
    out
}

fn mutate(rng: &mut Rng, seed: &[u8], other: &[u8]) -> Vec<u8> {
    let mut d = seed.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(d.len());
        match rng.below(7) {
            0 if !d.is_empty() => d[at] ^= 1 << rng.below(8),
            1 if !d.is_empty() => d[at] = rng.next() as u8,
            2 => d.insert(at, rng.next() as u8),
            3 if !d.is_empty() => {
                d.remove(at);
            }
            4 => d.truncate(at),
            5 => {
                // Splice in a slice of another stream.
                let from = rng.below(other.len());
                let len = rng.below(64).min(other.len() - from);
                d.splice(at..at, other[from..from + len].iter().copied());
            }
            _ if at > 4 => {
                // Mutate only near the start, where the block headers are.
                let h = rng.below(at.min(16));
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
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    let mut decoded_ok = 0;
    for round in 0..30_000 {
        let seed = &seeds[round % seeds.len()];
        let other = &seeds[rng.below(seeds.len())];
        let d = mutate(&mut rng, seed, other);
        let a = zlib_decompress(&d);
        let _ = gunzip(&d);
        let raw = inflate(&d);
        if d.len() > 2 {
            let _ = inflate(&d[2..]);
        }
        let limit = rng.below(100_000);
        let lossy = zlib_decompress_lossy(&d, limit);
        assert!(lossy.len() <= limit);
        if let Ok(full) = &a {
            decoded_ok += 1;
            // The lossy decoder sees the same stream.
            assert!(full.starts_with(&lossy), "round {round}");
        }
        assert_eq!(inflate(&d), raw, "inflate is deterministic (round {round})");
    }
    // Some mutations are harmless (e.g. after the end); the rest must fail cleanly.
    assert!(decoded_ok > 0);
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = Rng(42);
    for i in 0..4000 {
        let len = rng.below(600);
        let mut d: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if let Some(first) = d.first_mut() {
            // Steer towards each block type, final or not.
            *first = *first & !7 | (i % 8) as u8;
        }
        let _ = inflate(&d);
        let mut z = vec![0x78, 0x9c];
        z.extend_from_slice(&d);
        let _ = zlib_decompress(&z);
        let _ = zlib_decompress_lossy(&z, 1 << 16);
        let mut g = vec![0x1f, 0x8b, 8, (i % 32) as u8, 0, 0, 0, 0, 0, 3];
        g.extend_from_slice(&d);
        let _ = gunzip(&g);
    }
}
