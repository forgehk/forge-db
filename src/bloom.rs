//! A Bloom filter per table, so a lookup for a key the table does not hold can
//! skip the disk read. It can say "maybe" wrongly but never "no" wrongly.

use crate::util::{put_u32, Cursor};

pub struct Bloom {
    bits: Vec<u8>,
    k: u32,
}

/// 64-bit FNV-1a with a final avalanche, so short similar keys spread out.
pub fn hash(key: &[u8]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    for &byte in key {
        h ^= byte as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h
}

impl Bloom {
    /// Build a filter for these key hashes. Zero bits per key builds a filter that always says maybe.
    pub fn build(hashes: &[u64], bits_per_key: usize) -> Bloom {
        if bits_per_key == 0 || hashes.is_empty() {
            return Bloom { bits: Vec::new(), k: 0 };
        }
        let nbits = (hashes.len() * bits_per_key).max(64);
        let k = ((bits_per_key as f64 * 0.69).round() as u32).clamp(1, 30);
        let mut bloom = Bloom { bits: vec![0; nbits.div_ceil(8)], k };
        for &h in hashes {
            for bit in bloom.positions(h) {
                bloom.bits[bit / 8] |= 1 << (bit % 8);
            }
        }
        bloom
    }

    /// Double hashing: probe i is at h1 + i * h2.
    fn positions(&self, h: u64) -> impl Iterator<Item = usize> {
        let nbits = (self.bits.len() * 8) as u64;
        let (h1, h2) = (h & 0xFFFF_FFFF, (h >> 32) | 1);
        (0..self.k as u64).map(move |i| (h1.wrapping_add(i.wrapping_mul(h2)) % nbits) as usize)
    }

    pub fn may_contain(&self, key: &[u8]) -> bool {
        if self.bits.is_empty() {
            return true;
        }
        self.positions(hash(key)).all(|bit| self.bits[bit / 8] & (1 << (bit % 8)) != 0)
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        put_u32(buf, self.k);
        buf.extend_from_slice(&self.bits);
    }

    pub fn decode(data: &[u8]) -> Option<Bloom> {
        let mut cursor = Cursor::new(data);
        let k = cursor.u32()?;
        let bits = cursor.take(cursor.remaining())?.to_vec();
        ((k == 0) == bits.is_empty() && k <= 30).then_some(Bloom { bits, k })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(range: std::ops::Range<u32>) -> Vec<Vec<u8>> {
        range.map(|i| format!("key-{i:08}").into_bytes()).collect()
    }

    #[test]
    fn never_says_no_to_a_key_it_holds() {
        let present = keys(0..5000);
        let hashes: Vec<u64> = present.iter().map(|k| hash(k)).collect();
        let bloom = Bloom::build(&hashes, 10);
        assert!(present.iter().all(|k| bloom.may_contain(k)));
    }

    #[test]
    fn false_positive_rate_is_near_one_percent_at_ten_bits_per_key() {
        let hashes: Vec<u64> = keys(0..5000).iter().map(|k| hash(k)).collect();
        let bloom = Bloom::build(&hashes, 10);
        let absent = keys(100_000..120_000);
        let wrong = absent.iter().filter(|k| bloom.may_contain(k)).count();
        let rate = wrong as f64 / absent.len() as f64;
        assert!(rate < 0.02, "false positive rate {rate}");
        assert!(rate > 0.001, "suspiciously low false positive rate {rate}");
    }

    #[test]
    fn survives_encoding() {
        let present = keys(0..300);
        let hashes: Vec<u64> = present.iter().map(|k| hash(k)).collect();
        let mut buf = Vec::new();
        Bloom::build(&hashes, 10).encode(&mut buf);
        let decoded = Bloom::decode(&buf).unwrap();
        assert!(present.iter().all(|k| decoded.may_contain(k)));
        assert!(keys(9000..9400).iter().filter(|k| decoded.may_contain(k)).count() < 30);
    }

    #[test]
    fn a_disabled_filter_always_says_maybe() {
        let bloom = Bloom::build(&[hash(b"a")], 0);
        assert!(bloom.may_contain(b"anything"));
        let mut buf = Vec::new();
        bloom.encode(&mut buf);
        assert!(Bloom::decode(&buf).unwrap().may_contain(b"anything"));
        assert!(Bloom::decode(&[1, 0, 0, 0]).is_none());
    }
}
