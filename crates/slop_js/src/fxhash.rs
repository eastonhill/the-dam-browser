//! A small, fast, non-cryptographic hasher (the "Fx" hash used by rustc and
//! Firefox) for the engine's internal tables: property indexes, the atom
//! table, Map/Set buckets. Keys there are short (atoms, symbols, numbers, short
//! strings), where SipHash's per-hash setup dominates.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

#[derive(Default, Clone, Copy)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.add(u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rest.len()].copy_from_slice(rest);
            // Mix in the length so that trailing zero bytes are not ignored.
            self.add(u64::from_le_bytes(buf) ^ ((rest.len() as u64) << 59));
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(i as u64);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        // The multiply only carries entropy upwards; fold the high half down so
        // that keys differing only in high bits (integral f64 bit patterns, for
        // example) still land in different buckets.
        // (MurmurHash3's 64-bit finaliser.)
        let mut h = self.hash;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ (h >> 33)
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<K> = HashSet<K, FxBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{BuildHasher, Hash};

    fn h<T: Hash>(v: T) -> u64 {
        FxBuildHasher::default().hash_one(v)
    }

    #[test]
    fn distinguishes_close_keys() {
        assert_ne!(h(1u32), h(2u32));
        assert_ne!(h([1u16, 2].as_slice()), h([2u16, 1].as_slice()));
        assert_ne!(h([0u16].as_slice()), h([0u16, 0].as_slice()));
        assert_ne!(h([7u8, 0, 0].as_slice()), h([7u8, 0].as_slice()));
        assert_eq!(h("abc"), h("abc"));
    }

    #[test]
    fn spreads_float_bit_patterns() {
        // Integral doubles differ only in their high bits; they must still spread
        // over the low bits that pick a bucket.
        let mut low: FxHashSet<u64> = FxHashSet::default();
        for i in 0..1024u32 {
            low.insert(h((i as f64).to_bits()) & 0x3ff);
        }
        assert!(low.len() > 512, "only {} distinct buckets", low.len());
    }

    #[test]
    fn works_as_map_hasher() {
        let mut m: FxHashMap<u32, u32> = FxHashMap::default();
        for i in 0..10_000 {
            m.insert(i * 7, i);
        }
        assert_eq!(m.len(), 10_000);
        assert!((0..10_000).all(|i| m[&(i * 7)] == i));
        let s: FxHashSet<&str> = ["a", "b", "a"].into_iter().collect();
        assert_eq!(s.len(), 2);
    }
}
