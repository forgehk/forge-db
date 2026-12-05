//! Sorted string tables: immutable files of sorted keys.
//!
//! ```text
//! data block 0 | crc     entries: shared, unshared, vlen + 1 (varints), key suffix, value
//! data block 1 | crc              (vlen + 1 = 0 marks a deletion)
//! ...
//! bloom block  | crc     k u32, bit array
//! index block  | crc     smallest key, largest key, entry count,
//!                        then per data block: offset, length, last key
//! footer (32 bytes)      bloom offset and length, index offset and length, magic
//! ```
//!
//! The index and the Bloom filter are read once when the table is opened. A point
//! lookup asks the filter, binary-searches the index for the one block that could
//! hold the key, reads that block and checks its checksum.
//!
//! Keys inside a block are prefix-compressed: each entry stores how many leading
//! bytes it shares with the key before it and only the rest. The first entry of
//! every block shares nothing, so each block decodes on its own. Tables written
//! before this format (magic `FORGEDB1`, fixed `klen u32, vlen u32` entries with
//! vlen 0xFFFFFFFF as the deletion marker) are still read.

use std::sync::Arc;

use crate::bloom::{self, Bloom};
use crate::fs::{RandomAccessFile, WritableFile};
use crate::util::{crc32, put_bytes, put_u32, put_u64, put_varint, Cursor};
use crate::{Error, Op, Result};

const MAGIC: u64 = 0x3242_4445_4752_4F46; // "FORGEDB2" read as little-endian bytes
const MAGIC_V1: u64 = 0x3142_4445_4752_4F46; // "FORGEDB1": fixed-width entries, no prefix compression
const FOOTER_LEN: usize = 32;
const TOMBSTONE_V1: u32 = u32::MAX;

pub struct TableBuilder {
    file: Box<dyn WritableFile>,
    block: Vec<u8>,
    block_bytes: usize,
    bits_per_key: usize,
    offset: u64,
    index: Vec<(u64, u32, Vec<u8>)>,
    hashes: Vec<u64>,
    smallest: Vec<u8>,
    largest: Vec<u8>,
    entries: u64,
    prefixed: bool,
}

impl TableBuilder {
    pub fn new(file: Box<dyn WritableFile>, block_bytes: usize, bits_per_key: usize) -> TableBuilder {
        TableBuilder {
            file,
            block: Vec::with_capacity(block_bytes + 256),
            block_bytes,
            bits_per_key,
            offset: 0,
            index: Vec::new(),
            hashes: Vec::new(),
            smallest: Vec::new(),
            largest: Vec::new(),
            entries: 0,
            prefixed: true,
        }
    }

    /// A builder for the old fixed-width format, so tests can check it still reads.
    #[cfg(test)]
    fn legacy(file: Box<dyn WritableFile>, block_bytes: usize, bits_per_key: usize) -> TableBuilder {
        TableBuilder { prefixed: false, ..TableBuilder::new(file, block_bytes, bits_per_key) }
    }

    /// Append an entry. Keys must arrive in strictly ascending order.
    pub fn add(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        debug_assert!(self.entries == 0 || key > self.largest.as_slice(), "keys must be added in ascending order");
        if self.entries == 0 {
            self.smallest = key.to_vec();
        }
        if self.prefixed {
            // `largest` is the previous key; a fresh block starts from nothing.
            let shared = if self.block.is_empty() { 0 } else { key.iter().zip(&self.largest).take_while(|(a, b)| a == b).count() };
            put_varint(&mut self.block, shared as u32);
            put_varint(&mut self.block, (key.len() - shared) as u32);
            put_varint(&mut self.block, value.map_or(0, |v| v.len() as u32 + 1));
            self.block.extend_from_slice(&key[shared..]);
        } else {
            put_u32(&mut self.block, key.len() as u32);
            put_u32(&mut self.block, value.map_or(TOMBSTONE_V1, |v| v.len() as u32));
            self.block.extend_from_slice(key);
        }
        self.block.extend_from_slice(value.unwrap_or_default());
        self.hashes.push(bloom::hash(key));
        self.largest = key.to_vec();
        self.entries += 1;
        if self.block.len() >= self.block_bytes {
            self.flush_block()?;
        }
        Ok(())
    }

    pub fn entries(&self) -> u64 {
        self.entries
    }

    pub fn estimated_size(&self) -> u64 {
        self.offset + self.block.len() as u64
    }

    fn flush_block(&mut self) -> Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let mut block = std::mem::take(&mut self.block);
        self.index.push((self.offset, block.len() as u32, self.largest.clone()));
        self.write_with_crc(&mut block)?;
        block.clear();
        self.block = block;
        Ok(())
    }

    /// Append a block followed by its checksum, as one write.
    fn write_with_crc(&mut self, block: &mut Vec<u8>) -> Result<()> {
        let crc = crc32(block);
        put_u32(block, crc);
        self.file.append(block)?;
        self.offset += block.len() as u64;
        Ok(())
    }

    /// Write the filter, the index and the footer, sync the file, and return its size.
    pub fn finish(mut self) -> Result<u64> {
        self.flush_block()?;

        let mut filter = Vec::new();
        Bloom::build(&self.hashes, self.bits_per_key).encode(&mut filter);
        let (bloom_offset, bloom_len) = (self.offset, filter.len() as u32);
        self.write_with_crc(&mut filter)?;

        let mut index = Vec::new();
        put_bytes(&mut index, &self.smallest);
        put_bytes(&mut index, &self.largest);
        put_u64(&mut index, self.entries);
        put_u32(&mut index, self.index.len() as u32);
        for (offset, len, last_key) in &self.index {
            put_u64(&mut index, *offset);
            put_u32(&mut index, *len);
            put_bytes(&mut index, last_key);
        }
        let (index_offset, index_len) = (self.offset, index.len() as u32);
        self.write_with_crc(&mut index)?;

        let mut footer = Vec::with_capacity(FOOTER_LEN);
        put_u64(&mut footer, bloom_offset);
        put_u32(&mut footer, bloom_len);
        put_u64(&mut footer, index_offset);
        put_u32(&mut footer, index_len);
        put_u64(&mut footer, if self.prefixed { MAGIC } else { MAGIC_V1 });
        self.file.append(&footer)?;
        self.file.sync()?;
        Ok(self.offset + FOOTER_LEN as u64)
    }
}

struct IndexEntry {
    offset: u64,
    len: u32,
    last_key: Vec<u8>,
}

pub struct Table {
    pub number: u64,
    pub size: u64,
    pub smallest: Vec<u8>,
    pub largest: Vec<u8>,
    pub entries: u64,
    file: Arc<dyn RandomAccessFile>,
    index: Vec<IndexEntry>,
    bloom: Bloom,
    prefixed: bool,
}

impl Table {
    pub fn open(file: Arc<dyn RandomAccessFile>, number: u64) -> Result<Table> {
        let bad = |why: &str| Error::Corruption(format!("table {number:06}: {why}"));
        let size = file.size()?;
        if size < FOOTER_LEN as u64 {
            return Err(bad("the file is shorter than a footer"));
        }
        let footer = file.read_at(size - FOOTER_LEN as u64, FOOTER_LEN)?;
        let mut cursor = Cursor::new(&footer);
        let (bloom_offset, bloom_len) = (cursor.u64().unwrap(), cursor.u32().unwrap());
        let (index_offset, index_len) = (cursor.u64().unwrap(), cursor.u32().unwrap());
        let prefixed = match cursor.u64() {
            Some(MAGIC) => true,
            Some(MAGIC_V1) => false,
            _ => return Err(bad("the footer does not end with the magic number")),
        };
        let body = size - FOOTER_LEN as u64;
        let fits = |offset: u64, len: u32| offset.checked_add(len as u64 + 4).is_some_and(|end| end <= body);
        if !fits(bloom_offset, bloom_len) || !fits(index_offset, index_len) {
            return Err(bad("the footer points outside the file"));
        }

        let filter = read_checked(file.as_ref(), bloom_offset, bloom_len).map_err(|_| bad("the filter block fails its checksum"))?;
        let bloom = Bloom::decode(&filter).ok_or_else(|| bad("the filter block is malformed"))?;
        let raw = read_checked(file.as_ref(), index_offset, index_len).map_err(|_| bad("the index block fails its checksum"))?;

        let parsed = (|| {
            let mut cursor = Cursor::new(&raw);
            let smallest = cursor.bytes()?.to_vec();
            let largest = cursor.bytes()?.to_vec();
            let entries = cursor.u64()?;
            let count = cursor.u32()?;
            let mut index = Vec::with_capacity(count.min(1 << 20) as usize);
            for _ in 0..count {
                let (offset, len) = (cursor.u64()?, cursor.u32()?);
                let last_key = cursor.bytes()?.to_vec();
                if !fits(offset, len) {
                    return None;
                }
                index.push(IndexEntry { offset, len, last_key });
            }
            (cursor.remaining() == 0).then_some((smallest, largest, entries, index))
        })();
        let (smallest, largest, entries, index) = parsed.ok_or_else(|| bad("the index block is malformed"))?;
        Ok(Table { number, size, smallest, largest, entries, file, index, bloom, prefixed })
    }

    /// Look a key up. `Ok(None)` means this table says nothing about the key;
    /// `Ok(Some(None))` means the table records that the key was deleted.
    pub fn get(&self, key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        if self.entries == 0 || key < self.smallest.as_slice() || key > self.largest.as_slice() || !self.bloom.may_contain(key) {
            return Ok(None);
        }
        let block = self.index.partition_point(|entry| entry.last_key.as_slice() < key);
        if block == self.index.len() {
            return Ok(None);
        }
        // Walk the block in place: a lookup should not copy thirty entries to return one.
        let bad = |why: &str| Error::Corruption(format!("table {:06}, block {block}: {why}", self.number));
        let entry = &self.index[block];
        let raw = read_checked(self.file.as_ref(), entry.offset, entry.len).map_err(|_| bad("checksum mismatch"))?;
        let mut entries = BlockReader::new(&raw, self.prefixed);
        while entries.remaining() > 0 {
            let value = entries.next().ok_or_else(|| bad("an entry is malformed or runs past the end of the block"))?;
            match entries.key.as_slice().cmp(key) {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal => return Ok(Some(value.map(<[u8]>::to_vec))),
                std::cmp::Ordering::Greater => break,
            }
        }
        Ok(None)
    }

    pub fn overlaps(&self, low: &[u8], high: &[u8]) -> bool {
        self.entries > 0 && self.smallest.as_slice() <= high && self.largest.as_slice() >= low
    }

    fn read_block(&self, block: usize) -> Result<Vec<Op>> {
        let bad = |why: &str| Error::Corruption(format!("table {:06}, block {block}: {why}", self.number));
        let entry = &self.index[block];
        let raw = read_checked(self.file.as_ref(), entry.offset, entry.len).map_err(|_| bad("checksum mismatch"))?;
        let mut entries = BlockReader::new(&raw, self.prefixed);
        let mut out = Vec::new();
        while entries.remaining() > 0 {
            let value = entries.next().ok_or_else(|| bad("an entry is malformed or runs past the end of the block"))?;
            out.push((entries.key.clone(), value.map(<[u8]>::to_vec)));
        }
        Ok(out)
    }

    /// Iterate entries in key order, starting at the first key at or after `start`.
    pub fn iter(self: &Arc<Table>, start: Option<&[u8]>) -> TableIter {
        let next_block = match start {
            Some(key) => self.index.partition_point(|entry| entry.last_key.as_slice() < key),
            None => 0,
        };
        TableIter { table: self.clone(), next_block, current: Vec::new().into_iter(), start: start.map(<[u8]>::to_vec), failed: false }
    }

    /// Iterate entries in reverse key order, starting at the last key before `end`.
    pub fn iter_rev(self: &Arc<Table>, end: Option<&[u8]>) -> TableRevIter {
        // The first block whose last key reaches `end` may still hold keys below it, so start there.
        let blocks_left = match end {
            Some(key) => (self.index.partition_point(|entry| entry.last_key.as_slice() < key) + 1).min(self.index.len()),
            None => self.index.len(),
        };
        TableRevIter { table: self.clone(), blocks_left, current: Vec::new().into_iter(), end: end.map(<[u8]>::to_vec), failed: false }
    }
}

/// Walks the entries of one data block in either format, rebuilding each full key in `key`.
struct BlockReader<'a> {
    cursor: Cursor<'a>,
    key: Vec<u8>,
    prefixed: bool,
}

impl<'a> BlockReader<'a> {
    fn new(raw: &'a [u8], prefixed: bool) -> BlockReader<'a> {
        BlockReader { cursor: Cursor::new(raw), key: Vec::new(), prefixed }
    }

    fn remaining(&self) -> usize {
        self.cursor.remaining()
    }

    /// Decode the next entry into `key` and return its value, `None` inside for a deletion.
    /// The outer `None` means the entry is malformed.
    fn next(&mut self) -> Option<Option<&'a [u8]>> {
        if self.prefixed {
            let (shared, unshared, vlen) = (self.cursor.varint()? as usize, self.cursor.varint()?, self.cursor.varint()?);
            if shared > self.key.len() {
                return None;
            }
            self.key.truncate(shared);
            self.key.extend_from_slice(self.cursor.take(unshared as usize)?);
            Some(if vlen == 0 { None } else { Some(self.cursor.take(vlen as usize - 1)?) })
        } else {
            let (klen, vlen) = (self.cursor.u32()?, self.cursor.u32()?);
            self.key.clear();
            self.key.extend_from_slice(self.cursor.take(klen as usize)?);
            Some(if vlen == TOMBSTONE_V1 { None } else { Some(self.cursor.take(vlen as usize)?) })
        }
    }
}

fn read_checked(file: &dyn RandomAccessFile, offset: u64, len: u32) -> std::result::Result<Vec<u8>, ()> {
    let mut raw = file.read_at(offset, len as usize + 4).map_err(|_| ())?;
    let stored = raw.split_off(len as usize);
    if crc32(&raw).to_le_bytes() == stored[..] {
        Ok(raw)
    } else {
        Err(())
    }
}

pub struct TableIter {
    table: Arc<Table>,
    next_block: usize,
    current: std::vec::IntoIter<Op>,
    start: Option<Vec<u8>>,
    failed: bool,
}

impl Iterator for TableIter {
    type Item = Result<Op>;

    fn next(&mut self) -> Option<Result<Op>> {
        loop {
            if self.failed {
                return None;
            }
            if let Some(entry) = self.current.next() {
                if self.start.as_ref().is_some_and(|start| entry.0 < *start) {
                    continue;
                }
                self.start = None;
                return Some(Ok(entry));
            }
            if self.next_block >= self.table.index.len() {
                return None;
            }
            match self.table.read_block(self.next_block) {
                Ok(entries) => {
                    self.current = entries.into_iter();
                    self.next_block += 1;
                }
                Err(err) => {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
        }
    }
}

pub struct TableRevIter {
    table: Arc<Table>,
    /// Blocks not read yet; the next one to read is `blocks_left - 1`.
    blocks_left: usize,
    current: std::vec::IntoIter<Op>,
    end: Option<Vec<u8>>,
    failed: bool,
}

impl Iterator for TableRevIter {
    type Item = Result<Op>;

    fn next(&mut self) -> Option<Result<Op>> {
        loop {
            if self.failed {
                return None;
            }
            if let Some(entry) = self.current.next_back() {
                if self.end.as_ref().is_some_and(|end| entry.0 >= *end) {
                    continue;
                }
                self.end = None;
                return Some(Ok(entry));
            }
            if self.blocks_left == 0 {
                return None;
            }
            match self.table.read_block(self.blocks_left - 1) {
                Ok(entries) => {
                    self.current = entries.into_iter();
                    self.blocks_left -= 1;
                }
                Err(err) => {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fs, SimFs};

    fn key(i: u32) -> Vec<u8> {
        format!("key-{i:06}").into_bytes()
    }

    fn build(fs: &SimFs, name: &str, count: u32) -> Arc<Table> {
        let mut builder = TableBuilder::new(fs.create(name).unwrap(), 512, 10);
        for i in 0..count {
            // Every seventh key is a deletion marker.
            let value = format!("value-{i}").into_bytes();
            builder.add(&key(i * 2), if i % 7 == 3 { None } else { Some(&value) }).unwrap();
        }
        let size = builder.finish().unwrap();
        assert_eq!(size as usize, fs.file_len(name).unwrap());
        Arc::new(Table::open(fs.open(name).unwrap(), 1).unwrap())
    }

    #[test]
    fn every_key_is_found_and_absent_keys_are_not() {
        let fs = SimFs::new(1);
        let table = build(&fs, "t", 2000);
        assert_eq!(table.entries, 2000);
        assert_eq!((table.smallest.clone(), table.largest.clone()), (key(0), key(3998)));
        assert!(table.index.len() > 20, "the table should span many blocks");
        for i in 0..2000u32 {
            let got = table.get(&key(i * 2)).unwrap();
            if i % 7 == 3 {
                assert_eq!(got, Some(None), "key {i} should be a deletion marker");
            } else {
                assert_eq!(got, Some(Some(format!("value-{i}").into_bytes())));
            }
            assert_eq!(table.get(&key(i * 2 + 1)).unwrap(), None);
        }
        assert_eq!(table.get(b"a").unwrap(), None);
        assert_eq!(table.get(b"z").unwrap(), None);
    }

    #[test]
    fn iteration_is_sorted_complete_and_can_start_anywhere() {
        let fs = SimFs::new(1);
        let table = build(&fs, "t", 500);
        let all: Vec<Op> = table.iter(None).map(Result::unwrap).collect();
        assert_eq!(all.len(), 500);
        assert!(all.windows(2).all(|pair| pair[0].0 < pair[1].0));

        // Start at a key that exists, between two keys, before the first and after the last.
        for (start, expect_first) in
            [(key(400), Some(key(400))), (key(401), Some(key(402))), (b"a".to_vec(), Some(key(0))), (b"z".to_vec(), None)]
        {
            let first = table.iter(Some(&start)).next().map(|entry| entry.unwrap().0);
            assert_eq!(first, expect_first);
        }
        assert_eq!(table.iter(Some(&key(900))).count(), 50);
    }

    #[test]
    fn reverse_iteration_mirrors_forward_iteration_and_can_end_anywhere() {
        let fs = SimFs::new(1);
        let table = build(&fs, "t", 500);
        let mut forward: Vec<Op> = table.iter(None).map(Result::unwrap).collect();
        forward.reverse();
        let backward: Vec<Op> = table.iter_rev(None).map(Result::unwrap).collect();
        assert_eq!(backward, forward);

        // End at a key that exists (exclusive), between two keys, before the first and after the last.
        for (end, expect_first) in
            [(key(400), Some(key(398))), (key(401), Some(key(400))), (b"a".to_vec(), None), (b"z".to_vec(), Some(key(998)))]
        {
            let first = table.iter_rev(Some(&end)).next().map(|entry| entry.unwrap().0);
            assert_eq!(first, expect_first);
        }
        assert_eq!(table.iter_rev(Some(&key(100))).count(), 50);
        // Every block boundary: the entries below each block's last key, and below the key after it.
        for entry in &table.index {
            let below = forward.iter().filter(|(key, _)| *key < entry.last_key).count();
            assert_eq!(table.iter_rev(Some(&entry.last_key)).count(), below);
            let mut after = entry.last_key.clone();
            after.push(0);
            assert_eq!(table.iter_rev(Some(&after)).count(), below + 1);
        }
        assert_eq!(build(&fs, "empty", 0).iter_rev(None).count(), 0);
    }

    #[test]
    fn keys_are_prefix_compressed_and_old_tables_still_read() {
        let fs = SimFs::new(1);
        let fill = |mut builder: TableBuilder| {
            for i in 0..600u32 {
                let value = format!("value-{i}").into_bytes();
                builder.add(&key(i * 2), if i % 7 == 3 { None } else { Some(&value) }).unwrap();
            }
            builder.finish().unwrap()
        };
        let new_size = fill(TableBuilder::new(fs.create("new").unwrap(), 512, 10));
        let old_size = fill(TableBuilder::legacy(fs.create("old").unwrap(), 512, 10));
        // "key-000123" shares six or more bytes with its neighbour, and the lengths shrink to one byte each.
        assert!(new_size * 10 < old_size * 7, "{new_size} bytes prefixed, {old_size} without");

        let new = Arc::new(Table::open(fs.open("new").unwrap(), 1).unwrap());
        let old = Arc::new(Table::open(fs.open("old").unwrap(), 2).unwrap());
        assert!(new.prefixed && !old.prefixed);
        let all = |table: &Arc<Table>| table.iter(None).map(Result::unwrap).collect::<Vec<Op>>();
        assert_eq!(all(&new), all(&old));
        assert_eq!(all(&new).len(), 600);
        assert_eq!(
            new.iter_rev(Some(&key(500))).map(Result::unwrap).collect::<Vec<_>>(),
            old.iter_rev(Some(&key(500))).map(Result::unwrap).collect::<Vec<_>>()
        );
        for i in 0..1200u32 {
            assert_eq!(new.get(&key(i)).unwrap(), old.get(&key(i)).unwrap(), "key {i}");
        }
    }

    #[test]
    fn malformed_prefixes_are_refused() {
        let decode = |raw: &[u8]| -> Option<Vec<Op>> {
            let mut entries = BlockReader::new(raw, true);
            let mut out = Vec::new();
            while entries.remaining() > 0 {
                let value = entries.next()?;
                out.push((entries.key.clone(), value.map(<[u8]>::to_vec)));
            }
            Some(out)
        };
        // "apple" = "v", then "apricot" sharing "ap", then a deletion of "b".
        let good = [&[0, 5, 2][..], b"applev", &[2, 5, 0], b"ricot", &[0, 1, 0], b"b"].concat();
        assert_eq!(decode(&good), Some(vec![(b"apple".to_vec(), Some(b"v".to_vec())), (b"apricot".to_vec(), None), (b"b".to_vec(), None)]));
        // A first entry that claims to share bytes with a key that does not exist.
        assert_eq!(decode(&[&[3, 2, 1][..], b"ab"].concat()), None);
        // A later entry that claims more shared bytes than the previous key has.
        assert_eq!(decode(&[&[0, 1, 1][..], b"a", &[2, 1, 1], b"b"].concat()), None);
        // A value length that runs past the end.
        assert_eq!(decode(&[&[0, 1, 9][..], b"ab"].concat()), None);
    }

    #[test]
    fn an_empty_table_is_valid() {
        let fs = SimFs::new(1);
        let table = build(&fs, "t", 0);
        assert_eq!(table.entries, 0);
        assert_eq!(table.get(b"anything").unwrap(), None);
        assert_eq!(table.iter(None).count(), 0);
        assert!(!table.overlaps(b"a", b"z"));
    }

    #[test]
    fn overlap_is_inclusive_at_both_ends() {
        let fs = SimFs::new(1);
        let table = build(&fs, "t", 10); // keys 0, 2, ..., 18
        assert!(table.overlaps(&key(18), &key(99)));
        assert!(table.overlaps(b"a", &key(0)));
        assert!(table.overlaps(&key(5), &key(6)));
        assert!(!table.overlaps(&key(19), &key(99)));
        assert!(!table.overlaps(b"a", b"b"));
    }

    #[test]
    fn a_flipped_bit_anywhere_is_reported_as_corruption() {
        let fs = SimFs::new(1);
        build(&fs, "t", 300);
        let len = fs.file_len("t").unwrap();
        let mut detected_at_open = 0;
        for offset in (0..len).step_by(7) {
            assert!(fs.corrupt("t", offset));
            let outcome = Table::open(fs.open("t").unwrap(), 1).and_then(|table| {
                let table = Arc::new(table);
                for entry in table.iter(None) {
                    entry?;
                }
                Ok(())
            });
            match outcome {
                Err(Error::Corruption(_)) => detected_at_open += 1,
                other => panic!("a flipped bit at offset {offset} went unnoticed: {other:?}"),
            }
            assert!(fs.corrupt("t", offset)); // flip it back
        }
        assert!(detected_at_open > 100);
        assert!(Table::open(fs.open("t").unwrap(), 1).is_ok());
    }

    #[test]
    fn truncated_files_are_rejected() {
        let fs = SimFs::new(1);
        build(&fs, "t", 300);
        let data = fs.read_all("t").unwrap();
        for cut in [0, 10, FOOTER_LEN, data.len() / 2, data.len() - 1] {
            let mut file = fs.create("cut").unwrap();
            file.append(&data[..cut]).unwrap();
            assert!(matches!(Table::open(fs.open("cut").unwrap(), 2), Err(Error::Corruption(_))), "cut at {cut}");
        }
    }
}
