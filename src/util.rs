//! Checksums and the fixed-width little-endian encoding every file format here uses.

/// Eight lookup tables, so the checksum can consume eight bytes per step instead of one.
const fn crc_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            bit += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut table = 1;
        while table < 8 {
            let previous = tables[table - 1][i];
            tables[table][i] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            table += 1;
        }
        i += 1;
    }
    tables
}

static CRC: [[u32; 256]; 8] = crc_tables();

/// CRC-32 (IEEE 802.3), the same polynomial zlib and PNG use.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let low = c ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        c = CRC[7][(low & 0xFF) as usize]
            ^ CRC[6][((low >> 8) & 0xFF) as usize]
            ^ CRC[5][((low >> 16) & 0xFF) as usize]
            ^ CRC[4][(low >> 24) as usize]
            ^ CRC[3][chunk[4] as usize]
            ^ CRC[2][chunk[5] as usize]
            ^ CRC[1][chunk[6] as usize]
            ^ CRC[0][chunk[7] as usize];
    }
    for &byte in chunks.remainder() {
        c = CRC[0][((c ^ byte as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

pub fn put_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

pub fn put_u64(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

/// A u32 in one to five bytes, seven bits at a time, low bits first. Small numbers take one byte.
pub fn put_varint(buf: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        buf.push(value as u8 | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

/// A length-prefixed byte string.
pub fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(buf, bytes.len() as u32);
    buf.extend_from_slice(bytes);
}

/// Reads the encoding above. Every method returns None instead of reading past the end.
pub struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8]) -> Cursor<'a> {
        Cursor { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    /// Reads `put_varint`. Refuses encodings longer than five bytes or above `u32::MAX`.
    pub fn varint(&mut self) -> Option<u32> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = self.u8()?;
            if shift == 28 && byte > 0x0F {
                return None;
            }
            value |= ((byte & 0x7F) as u32) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

/// A small deterministic generator (xorshift64*), so every simulated run can be replayed from its seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }

    pub fn draw(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..bound`. A bound of zero yields zero.
    pub fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.draw() % bound
        }
    }

    /// True `numerator` times out of `denominator`.
    pub fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.below(denominator) < numerator
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_standard_check_values() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"The quick brown fox jumps over the lazy dog"), 0x414F_A339);
    }

    #[test]
    fn crc32_agrees_with_the_bitwise_definition_at_every_length() {
        fn bitwise(data: &[u8]) -> u32 {
            let mut c = 0xFFFF_FFFFu32;
            for &byte in data {
                c ^= byte as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            c ^ 0xFFFF_FFFF
        }
        let mut rng = Rng::new(3);
        let data: Vec<u8> = (0..300).map(|_| rng.below(256) as u8).collect();
        for len in 0..data.len() {
            assert_eq!(crc32(&data[..len]), bitwise(&data[..len]), "length {len}");
        }
    }

    #[test]
    fn crc32_changes_when_one_bit_flips() {
        let mut data = vec![7u8; 4096];
        let before = crc32(&data);
        data[2000] ^= 0x10;
        assert_ne!(before, crc32(&data));
    }

    #[test]
    fn cursor_round_trips_and_refuses_to_overrun() {
        let mut buf = Vec::new();
        put_u32(&mut buf, 0xDEAD_BEEF);
        put_u64(&mut buf, u64::MAX - 5);
        put_bytes(&mut buf, b"key");
        let mut cursor = Cursor::new(&buf);
        assert_eq!(cursor.u32(), Some(0xDEAD_BEEF));
        assert_eq!(cursor.u64(), Some(u64::MAX - 5));
        assert_eq!(cursor.bytes(), Some(&b"key"[..]));
        assert_eq!(cursor.remaining(), 0);
        assert_eq!(cursor.u8(), None);

        // A length prefix that points past the end must not panic or wrap.
        let mut lying = Vec::new();
        put_u32(&mut lying, u32::MAX);
        lying.extend_from_slice(b"short");
        assert_eq!(Cursor::new(&lying).bytes(), None);
    }

    #[test]
    fn varints_round_trip_and_reject_overlong_encodings() {
        let values = [0, 1, 0x7F, 0x80, 300, 0x3FFF, 0x4000, 0x1F_FFFF, 0x20_0000, 0x0FFF_FFFF, 0x1000_0000, u32::MAX];
        let mut buf = Vec::new();
        for &value in &values {
            let before = buf.len();
            put_varint(&mut buf, value);
            let expected = match value {
                0..=0x7F => 1,
                0x80..=0x3FFF => 2,
                0x4000..=0x1F_FFFF => 3,
                0x20_0000..=0x0FFF_FFFF => 4,
                _ => 5,
            };
            assert_eq!(buf.len() - before, expected, "{value:#x}");
        }
        let mut cursor = Cursor::new(&buf);
        for &value in &values {
            assert_eq!(cursor.varint(), Some(value));
        }
        assert_eq!(cursor.remaining(), 0);

        // Cut short, more than 32 bits, or six bytes long: all refused rather than wrapped.
        assert_eq!(Cursor::new(&[0x80, 0x80]).varint(), None);
        assert_eq!(Cursor::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0x10]).varint(), None);
        assert_eq!(Cursor::new(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]).varint(), None);
    }

    #[test]
    fn rng_is_repeatable_and_stays_in_bounds() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        let first: Vec<u64> = (0..400).map(|_| a.below(10)).collect();
        assert_eq!(first, (0..400).map(|_| b.below(10)).collect::<Vec<_>>());
        assert!(first.iter().all(|&v| v < 10));
        assert!((0..10).all(|digit| first.contains(&digit)), "four hundred draws should hit every digit");
        assert_ne!(Rng::new(7).draw(), Rng::new(8).draw());
        assert_eq!(Rng::new(1).below(0), 0);
    }
}
