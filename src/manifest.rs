//! The manifest: the one file that says which tables are live.
//!
//! It is replaced, never edited. A new manifest is written to a temporary name,
//! synced, renamed over the old one, and the directory is synced. After a crash
//! the directory holds either the old manifest or the new one, whole.

use crate::fs::Fs;
use crate::util::{crc32, put_u32, put_u64, Cursor};
use crate::{Error, Result};

pub const NAME: &str = "MANIFEST";
pub const TEMP: &str = "MANIFEST.tmp";
const MAGIC: u32 = 0x4E41_4D46; // "FMAN"

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Manifest {
    /// The next unused file number.
    pub next_file: u64,
    /// Logs numbered below this are obsolete: their contents are in tables.
    pub log_number: u64,
    /// Every live table as (level, file number).
    pub tables: Vec<(u32, u64)>,
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        put_u32(&mut buf, MAGIC);
        put_u64(&mut buf, self.next_file);
        put_u64(&mut buf, self.log_number);
        put_u32(&mut buf, self.tables.len() as u32);
        for &(level, number) in &self.tables {
            put_u32(&mut buf, level);
            put_u64(&mut buf, number);
        }
        let crc = crc32(&buf);
        put_u32(&mut buf, crc);
        buf
    }

    pub fn decode(data: &[u8]) -> Result<Manifest> {
        let bad = |why: &str| Error::Corruption(format!("manifest: {why}"));
        if data.len() < 4 {
            return Err(bad("the file is too short"));
        }
        let (body, stored) = data.split_at(data.len() - 4);
        if crc32(body).to_le_bytes() != stored {
            return Err(bad("checksum mismatch"));
        }
        let mut cursor = Cursor::new(body);
        let parsed = (|| {
            if cursor.u32()? != MAGIC {
                return None;
            }
            let (next_file, log_number, count) = (cursor.u64()?, cursor.u64()?, cursor.u32()?);
            let mut tables = Vec::with_capacity(count.min(1 << 20) as usize);
            for _ in 0..count {
                tables.push((cursor.u32()?, cursor.u64()?));
            }
            (cursor.remaining() == 0).then_some(Manifest { next_file, log_number, tables })
        })();
        parsed.ok_or_else(|| bad("the contents are malformed"))
    }

    /// Read the manifest, or `None` if the directory has never held a database.
    pub fn load(fs: &dyn Fs) -> Result<Option<Manifest>> {
        if !fs.exists(NAME) {
            return Ok(None);
        }
        Manifest::decode(&fs.read_all(NAME)?).map(Some)
    }

    /// Atomically replace the manifest.
    pub fn save(&self, fs: &dyn Fs) -> Result<()> {
        let mut file = fs.create(TEMP)?;
        file.append(&self.encode())?;
        file.sync()?;
        drop(file);
        fs.rename(TEMP, NAME)?;
        fs.sync_dir()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SimFs;

    fn sample() -> Manifest {
        Manifest { next_file: 42, log_number: 40, tables: vec![(0, 39), (0, 37), (1, 30), (2, 11)] }
    }

    #[test]
    fn round_trips() {
        assert_eq!(Manifest::decode(&sample().encode()).unwrap(), sample());
        assert_eq!(Manifest::decode(&Manifest::default().encode()).unwrap(), Manifest::default());
    }

    #[test]
    fn any_damage_is_detected() {
        let data = sample().encode();
        for at in 0..data.len() {
            let mut damaged = data.clone();
            damaged[at] ^= 0x08;
            assert!(Manifest::decode(&damaged).is_err(), "damage at byte {at} went unnoticed");
        }
        for cut in 0..data.len() {
            assert!(Manifest::decode(&data[..cut]).is_err(), "truncation at byte {cut} went unnoticed");
        }
    }

    #[test]
    fn a_fresh_directory_has_no_manifest() {
        assert_eq!(Manifest::load(&SimFs::new(1)).unwrap(), None);
    }

    #[test]
    fn a_crash_at_any_point_during_save_leaves_the_old_or_the_new_manifest() {
        let old = Manifest { next_file: 5, log_number: 4, tables: vec![(0, 3)] };
        for crash_at in 0..8 {
            for seed in 0..10 {
                let fs = SimFs::new(seed);
                old.save(&fs).unwrap();
                fs.crash_after(crash_at);
                let finished = sample().save(&fs).is_ok();
                fs.crash();
                let found = Manifest::load(&fs).unwrap().expect("the manifest vanished");
                assert!(found == old || found == sample(), "crash at step {crash_at}: found {found:?}");
                if finished {
                    assert_eq!(found, sample(), "a save that returned Ok was lost");
                }
            }
        }
    }
}
