//! The engine: a memtable in front of leveled sorted tables.
//!
//! # Write path
//!
//! A write is appended to the log, optionally synced, then applied to the
//! memtable. When the memtable is full it is written out as a level-0 table.
//!
//! # The order that makes a flush crash-safe
//!
//! 1. Write the new table and sync it.
//! 2. Create the next log, empty.
//! 3. Sync the directory, so both names are durable.
//! 4. Replace the manifest (write a temporary file, sync it, rename, sync the directory).
//! 5. Only now switch to the new log and delete the old one.
//!
//! The manifest replacement in step 4 is the commit point. A crash before it
//! leaves the old manifest, which still points at the old log, and the old log
//! still holds every write. A crash after it leaves the new manifest, which
//! lists the new table. Nothing is deleted until nothing durable refers to it.
//! Compaction commits the same way.
//!
//! # Recovery
//!
//! Open reads the manifest, replays every log it has not marked obsolete,
//! writes what it recovered as a level-0 table, and starts a fresh log. Files
//! the manifest does not mention are leftovers from an interrupted flush or
//! compaction and are removed.
//!
//! Replaying a log stops at its first bad record. A power cut leaves at most a
//! bad tail, but [`Db::recovery`] also says when intact records follow the bad
//! one, and [`Options::refuse_damaged_log`] turns that into an error.
//!
//! # Levels
//!
//! Level 0 holds flushed memtables, newest first, and its tables may overlap.
//! Every deeper level is one sorted run of tables that do not overlap, each
//! level about ten times the size of the one above. When level 0 has too many
//! tables they are all merged into level 1. When a deeper level is over its
//! size, one of its tables is merged into the level below. A deletion marker
//! is dropped once no deeper table could hold an older value for its key.
//!
//! The engine is synchronous and single-writer: a flush or compaction runs
//! inside the write that triggers it. Wrap the handle in a mutex to share it.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::Arc;

use crate::fs::{Fs, RealFs, WritableFile};
use crate::manifest::{self, Manifest};
use crate::merge::{MergeIter, Source};
use crate::sstable::{Table, TableBuilder};
use crate::{wal, Error, Op, Result};

/// The number of levels, counting level 0.
pub const LEVELS: usize = 7;
pub const MAX_KEY_BYTES: usize = 64 * 1024;
pub const MAX_VALUE_BYTES: usize = 256 * 1024 * 1024;

type Memtable = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
type Levels = Vec<Vec<Arc<Table>>>;

#[derive(Debug, Clone)]
pub struct Options {
    /// Sync the log on every write. With this on, a write that returned `Ok`
    /// survives a power cut. With it off, a power cut can lose the most recent
    /// writes, but never reorders them and never loses older ones.
    pub sync_writes: bool,
    /// Flush the memtable once it holds about this many bytes.
    pub memtable_bytes: usize,
    /// Target size of a data block inside a table.
    pub block_bytes: usize,
    /// Bloom filter bits per key. Zero turns filters off.
    pub bloom_bits_per_key: usize,
    /// Merge level 0 into level 1 once it has this many tables.
    pub l0_compaction_trigger: usize,
    /// Size level 1 may reach before it spills into level 2.
    pub level_base_bytes: u64,
    /// How much larger each level may be than the one above it.
    pub level_multiplier: u64,
    /// Compaction starts a new output table at about this size.
    pub target_table_bytes: u64,
    /// Fail to open, changing nothing on disk, if a log has intact records after a bad one.
    /// Off, those records are dropped with the log and only [`Db::recovery`] tells.
    ///
    /// With `sync_writes` on, a power cut cannot cause this, so it means the file was
    /// damaged and acknowledged writes are gone. With `sync_writes` off it can also
    /// happen when the writes a power cut lost were not the very last ones.
    pub refuse_damaged_log: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            sync_writes: true,
            memtable_bytes: 4 << 20,
            block_bytes: 4096,
            bloom_bits_per_key: 10,
            l0_compaction_trigger: 4,
            level_base_bytes: 16 << 20,
            level_multiplier: 10,
            target_table_bytes: 4 << 20,
            refuse_damaged_log: false,
        }
    }
}

/// A group of writes that is applied atomically: after a crash either all of it is there or none.
#[derive(Debug, Clone, Default)]
pub struct Batch {
    ops: Vec<Op>,
}

impl Batch {
    pub fn new() -> Batch {
        Batch::default()
    }

    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> &mut Batch {
        self.ops.push((key.as_ref().to_vec(), Some(value.as_ref().to_vec())));
        self
    }

    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> &mut Batch {
        self.ops.push((key.as_ref().to_vec(), None));
        self
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn ops(&self) -> &[Op] {
        &self.ops
    }
}

impl From<Vec<Op>> for Batch {
    fn from(ops: Vec<Op>) -> Batch {
        Batch { ops }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LevelStats {
    pub tables: usize,
    pub bytes: u64,
    pub entries: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub memtable_entries: usize,
    pub memtable_bytes: usize,
    pub levels: Vec<LevelStats>,
    /// Counters below are since this handle was opened.
    pub flushes: u64,
    pub compactions: u64,
    pub tables_moved: u64,
    pub entries_compacted: u64,
    pub tombstones_dropped: u64,
    pub versions_dropped: u64,
}

impl Stats {
    /// The deepest level that holds a table, if any does.
    pub fn deepest_level(&self) -> Option<usize> {
        self.levels.iter().rposition(|level| level.tables > 0)
    }

    pub fn table_bytes(&self) -> u64 {
        self.levels.iter().map(|level| level.bytes).sum()
    }
}

/// What opening the database found in its log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recovery {
    /// Batches read back from the log.
    pub batches: usize,
    /// Bytes ignored from the first bad record on. A write that was in flight when the
    /// power went leaves some, and losing it is expected.
    pub dropped_bytes: usize,
    /// Intact batches that were dropped because an earlier record was bad. See
    /// [`Options::refuse_damaged_log`] for what a number above zero means.
    pub stranded_batches: usize,
}

pub struct Db {
    fs: Arc<dyn Fs>,
    options: Options,
    mem: Memtable,
    mem_bytes: usize,
    wal: Box<dyn WritableFile>,
    wal_number: u64,
    levels: Levels,
    next_file: u64,
    /// Where the last size-triggered compaction of each level stopped, so the next one moves on.
    cursors: Vec<Option<Vec<u8>>>,
    counters: Stats,
    recovery: Recovery,
    failed: bool,
}

fn table_name(number: u64) -> String {
    format!("{number:06}.sst")
}

fn wal_name(number: u64) -> String {
    format!("{number:06}.wal")
}

#[derive(PartialEq)]
enum Kind {
    Table,
    Wal,
}

fn parse_name(name: &str) -> Option<(u64, Kind)> {
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let kind = match extension {
        "sst" => Kind::Table,
        "wal" => Kind::Wal,
        _ => return None,
    };
    Some((stem.parse().ok()?, kind))
}

fn allocate(next_file: &mut u64) -> u64 {
    let number = *next_file;
    *next_file += 1;
    number
}

fn new_table(fs: &dyn Fs, options: &Options, number: u64) -> Result<TableBuilder> {
    Ok(TableBuilder::new(fs.create(&table_name(number))?, options.block_bytes.max(1), options.bloom_bits_per_key))
}

fn open_table(fs: &dyn Fs, number: u64) -> Result<Arc<Table>> {
    let file = fs.open(&table_name(number)).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => Error::Corruption(format!("table {number:06} is listed in the manifest but its file is missing")),
        _ => Error::Io(err),
    })?;
    Ok(Arc::new(Table::open(file, number)?))
}

fn save_manifest(fs: &dyn Fs, levels: &Levels, next_file: u64, log_number: u64) -> Result<()> {
    let tables =
        levels.iter().enumerate().flat_map(|(level, tables)| tables.iter().map(move |table| (level as u32, table.number))).collect();
    Manifest { next_file, log_number, tables }.save(fs)
}

/// Write the memtable out as a level-0 table, start the next log, and commit both in the manifest.
/// Returns the new log. On error nothing the caller holds has changed.
fn checkpoint(
    fs: &dyn Fs,
    options: &Options,
    mem: &Memtable,
    levels: &mut Levels,
    next_file: &mut u64,
) -> Result<(u64, Box<dyn WritableFile>)> {
    let mut next = *next_file;
    let mut new_levels = levels.clone();
    if !mem.is_empty() {
        let number = allocate(&mut next);
        let mut builder = new_table(fs, options, number)?;
        for (key, value) in mem {
            builder.add(key, value.as_deref())?;
        }
        builder.finish()?;
        new_levels[0].insert(0, open_table(fs, number)?);
    }
    let wal_number = allocate(&mut next);
    let wal = fs.create(&wal_name(wal_number))?;
    fs.sync_dir()?;
    save_manifest(fs, &new_levels, next, wal_number)?;
    *levels = new_levels;
    *next_file = next;
    Ok((wal_number, wal))
}

fn apply(mem: &mut Memtable, mem_bytes: &mut usize, key: Vec<u8>, value: Option<Vec<u8>>) {
    let value_len = value.as_ref().map_or(0, Vec::len);
    let key_len = key.len();
    match mem.insert(key, value) {
        Some(old) => *mem_bytes = (*mem_bytes + value_len).saturating_sub(old.map_or(0, |old| old.len())),
        None => *mem_bytes += key_len + value_len + 32,
    }
}

impl Db {
    /// Open the database in a directory on disk, creating it if it does not exist.
    pub fn open_dir(dir: impl Into<PathBuf>, options: Options) -> Result<Db> {
        Db::open(Arc::new(RealFs::new(dir)?), options)
    }

    /// Open the database on any storage, running crash recovery first.
    pub fn open(fs: Arc<dyn Fs>, options: Options) -> Result<Db> {
        let manifest = Manifest::load(fs.as_ref())?.unwrap_or(Manifest { next_file: 1, log_number: 0, tables: Vec::new() });

        let mut levels: Levels = vec![Vec::new(); LEVELS];
        for &(level, number) in &manifest.tables {
            let Some(slot) = levels.get_mut(level as usize) else {
                return Err(Error::Corruption(format!("the manifest places table {number:06} at level {level}")));
            };
            slot.push(open_table(fs.as_ref(), number)?);
        }
        levels[0].sort_by_key(|table| std::cmp::Reverse(table.number));
        for (level, tables) in levels.iter_mut().enumerate().skip(1) {
            tables.sort_by(|a, b| a.smallest.cmp(&b.smallest));
            if let Some(pair) = tables.windows(2).find(|pair| pair[0].largest >= pair[1].smallest) {
                return Err(Error::Corruption(format!("tables {:06} and {:06} overlap at level {level}", pair[0].number, pair[1].number)));
            }
        }

        // Never reuse a file number, even one from an attempt that crashed before it was recorded.
        let mut next_file = manifest.next_file.max(1);
        let mut logs = Vec::new();
        for name in fs.list()? {
            if let Some((number, kind)) = parse_name(&name) {
                next_file = next_file.max(number + 1);
                if kind == Kind::Wal && number >= manifest.log_number {
                    logs.push(number);
                }
            }
        }
        logs.sort_unstable();

        let (mut mem, mut mem_bytes) = (Memtable::new(), 0);
        let mut recovery = Recovery::default();
        for number in logs {
            let log = wal::replay(&fs.read_all(&wal_name(number))?);
            if options.refuse_damaged_log && log.stranded_batches > 0 {
                return Err(Error::Corruption(format!(
                    "log {number:06} has a bad record after {} good ones, and {} intact ones after that",
                    log.batches.len(),
                    log.stranded_batches
                )));
            }
            recovery.batches += log.batches.len();
            recovery.dropped_bytes += log.dropped_bytes;
            recovery.stranded_batches += log.stranded_batches;
            for batch in log.batches {
                for (key, value) in batch {
                    apply(&mut mem, &mut mem_bytes, key, value);
                }
            }
        }

        let recovered = !mem.is_empty();
        let (wal_number, wal) = checkpoint(fs.as_ref(), &options, &mem, &mut levels, &mut next_file)?;
        let mut db = Db {
            fs,
            options,
            mem: Memtable::new(),
            mem_bytes: 0,
            wal,
            wal_number,
            levels,
            next_file,
            cursors: vec![None; LEVELS],
            counters: Stats::default(),
            recovery,
            failed: false,
        };
        db.counters.flushes += recovered as u64;
        db.remove_obsolete();
        db.compact_if_needed()?;
        Ok(db)
    }

    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        let mut batch = Batch::new();
        batch.put(key, value);
        self.write(batch)
    }

    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> Result<()> {
        let mut batch = Batch::new();
        batch.delete(key);
        self.write(batch)
    }

    /// Delete every live key from `start` (inclusive) to `end` (exclusive, or no
    /// upper bound if `None`) as one batch: after a crash either all of them are
    /// gone or none are. Returns how many keys were deleted.
    ///
    /// Each key gets its own deletion marker, so the cost grows with the number of
    /// live keys in the range, and their names are held in memory until the batch
    /// is written.
    pub fn delete_range(&mut self, start: impl AsRef<[u8]>, end: Option<&[u8]>) -> Result<usize> {
        if self.failed {
            return Err(Error::Failed);
        }
        let mut batch = Batch::new();
        for entry in self.scan(start, end) {
            batch.delete(entry?.0);
        }
        let deleted = batch.len();
        self.write(batch)?;
        Ok(deleted)
    }

    /// Apply a batch atomically.
    pub fn write(&mut self, batch: Batch) -> Result<()> {
        for (key, value) in &batch.ops {
            if key.len() > MAX_KEY_BYTES {
                return Err(Error::InvalidArgument(format!("a key of {} bytes is over the {MAX_KEY_BYTES} byte limit", key.len())));
            }
            if value.as_ref().is_some_and(|value| value.len() > MAX_VALUE_BYTES) {
                return Err(Error::InvalidArgument(format!("a value is over the {MAX_VALUE_BYTES} byte limit")));
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.mutate(|db| {
            db.wal.append(&wal::encode(&batch.ops))?;
            if db.options.sync_writes {
                db.wal.sync()?;
            }
            for (key, value) in batch.ops {
                apply(&mut db.mem, &mut db.mem_bytes, key, value);
            }
            if db.mem_bytes >= db.options.memtable_bytes {
                db.flush_memtable()?;
                db.compact_if_needed()?;
            }
            Ok(())
        })
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let key = key.as_ref();
        if let Some(value) = self.mem.get(key) {
            return Ok(value.clone());
        }
        for table in &self.levels[0] {
            if let Some(value) = table.get(key)? {
                return Ok(value);
            }
        }
        for tables in &self.levels[1..] {
            // Tables in a deeper level do not overlap, so at most one can hold the key.
            let at = tables.partition_point(|table| table.largest.as_slice() < key);
            if let Some(table) = tables.get(at) {
                if let Some(value) = table.get(key)? {
                    return Ok(value);
                }
            }
        }
        Ok(None)
    }

    /// Iterate live entries in key order from `start` (inclusive) to `end` (exclusive, or the last key).
    pub fn scan(&self, start: impl AsRef<[u8]>, end: Option<&[u8]>) -> Scan<'_> {
        let start = start.as_ref();
        let in_range = |table: &&Arc<Table>| table.largest.as_slice() >= start && end.is_none_or(|end| table.smallest.as_slice() < end);
        let memtable =
            self.mem.range::<[u8], _>((Bound::Included(start), Bound::Unbounded)).map(|(key, value)| Ok((key.clone(), value.clone())));
        let mut sources: Vec<Source<'_>> = vec![Box::new(memtable)];
        for table in self.levels.iter().flatten().filter(in_range) {
            sources.push(Box::new(table.iter(Some(start))));
        }
        Scan { merged: MergeIter::new(sources), stop: end.map(<[u8]>::to_vec), descending: false, done: false }
    }

    /// Iterate the same live entries as [`Db::scan`], in reverse key order: from the last
    /// key before `end` (or the last key) down to `start` (inclusive).
    pub fn scan_rev(&self, start: impl AsRef<[u8]>, end: Option<&[u8]>) -> Scan<'_> {
        let start = start.as_ref();
        let in_range = |table: &&Arc<Table>| table.largest.as_slice() >= start && end.is_none_or(|end| table.smallest.as_slice() < end);
        let upper = end.map_or(Bound::Unbounded, Bound::Excluded);
        let memtable = self.mem.range::<[u8], _>((Bound::Unbounded, upper)).rev().map(|(key, value)| Ok((key.clone(), value.clone())));
        let mut sources: Vec<Source<'_>> = vec![Box::new(memtable)];
        for table in self.levels.iter().flatten().filter(in_range) {
            sources.push(Box::new(table.iter_rev(end)));
        }
        Scan { merged: MergeIter::new_rev(sources), stop: Some(start.to_vec()), descending: true, done: false }
    }

    /// Write the memtable out as a table now.
    pub fn flush(&mut self) -> Result<()> {
        self.mutate(|db| {
            db.flush_memtable()?;
            db.compact_if_needed()
        })
    }

    /// Merge everything into a single level, dropping every overwritten value and deletion marker.
    pub fn compact(&mut self) -> Result<()> {
        self.mutate(|db| {
            db.flush_memtable()?;
            let Some(deepest) = db.levels.iter().rposition(|tables| !tables.is_empty()) else {
                return Ok(());
            };
            let target = deepest.max(1);
            for level in 0..target - 1 {
                if !db.levels[level].is_empty() {
                    let inputs = db.levels[level].clone();
                    db.compact_tables(level, inputs, false)?;
                }
            }
            // The last step rewrites the whole target level along with the level above it.
            // Merging in only the tables the level above overlaps would leave deletion
            // markers behind in the others.
            let inputs: Vec<Arc<Table>> = db.levels[target - 1].iter().chain(&db.levels[target]).cloned().collect();
            if !inputs.is_empty() {
                db.compact_tables(target - 1, inputs, false)?;
            }
            Ok(())
        })
    }

    pub fn stats(&self) -> Stats {
        let levels = self
            .levels
            .iter()
            .map(|tables| LevelStats {
                tables: tables.len(),
                bytes: tables.iter().map(|table| table.size).sum(),
                entries: tables.iter().map(|table| table.entries).sum(),
            })
            .collect();
        Stats { memtable_entries: self.mem.len(), memtable_bytes: self.mem_bytes, levels, ..self.counters.clone() }
    }

    /// What opening this handle read from the log, and what it had to drop.
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    /// Read every block of every table, checking checksums, key order and the level
    /// invariants. Returns the number of entries checked.
    pub fn verify(&self) -> Result<u64> {
        let mut checked = 0;
        for (level, tables) in self.levels.iter().enumerate() {
            for table in tables {
                let bad = |why: String| Error::Corruption(format!("table {:06} at level {level}: {why}", table.number));
                let mut previous: Option<Vec<u8>> = None;
                let mut count = 0;
                for entry in table.iter(None) {
                    let (key, _) = entry?;
                    if previous.as_ref().is_some_and(|previous| *previous >= key) {
                        return Err(bad("keys are out of order".into()));
                    }
                    if count == 0 && key != table.smallest {
                        return Err(bad("the first key does not match the index".into()));
                    }
                    previous = Some(key);
                    count += 1;
                }
                if count != table.entries || previous.as_deref() != Some(table.largest.as_slice()) {
                    return Err(bad(format!("the index promises {} entries, the blocks hold {count}", table.entries)));
                }
                checked += count;
            }
            if level > 0 {
                if let Some(pair) = tables.windows(2).find(|pair| pair[0].largest >= pair[1].smallest) {
                    return Err(Error::Corruption(format!(
                        "tables {:06} and {:06} overlap at level {level}",
                        pair[0].number, pair[1].number
                    )));
                }
            }
        }
        Ok(checked)
    }

    /// Run a mutation. If it fails the handle stops accepting writes, because the
    /// files may no longer match what this handle believes about them.
    fn mutate<T>(&mut self, operation: impl FnOnce(&mut Db) -> Result<T>) -> Result<T> {
        if self.failed {
            return Err(Error::Failed);
        }
        let result = operation(self);
        self.failed = result.is_err();
        result
    }

    fn flush_memtable(&mut self) -> Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        let (wal_number, wal) = checkpoint(self.fs.as_ref(), &self.options, &self.mem, &mut self.levels, &mut self.next_file)?;
        self.wal = wal;
        self.wal_number = wal_number;
        self.mem.clear();
        self.mem_bytes = 0;
        self.counters.flushes += 1;
        self.remove_obsolete();
        Ok(())
    }

    fn level_limit(&self, level: usize) -> u64 {
        let mut limit = self.options.level_base_bytes.max(1);
        for _ in 1..level {
            limit = limit.saturating_mul(self.options.level_multiplier.max(2));
        }
        limit
    }

    fn compact_if_needed(&mut self) -> Result<()> {
        loop {
            if self.levels[0].len() >= self.options.l0_compaction_trigger.max(1) {
                let inputs = self.levels[0].clone();
                self.compact_tables(0, inputs, true)?;
                continue;
            }
            let over =
                (1..LEVELS - 1).find(|&level| self.levels[level].iter().map(|table| table.size).sum::<u64>() > self.level_limit(level));
            let Some(level) = over else { return Ok(()) };
            // Take the first table past where this level's last compaction ended, wrapping around.
            let tables = &self.levels[level];
            let at = match &self.cursors[level] {
                Some(cursor) => tables.iter().position(|table| table.smallest > *cursor).unwrap_or(0),
                None => 0,
            };
            let table = tables[at].clone();
            self.cursors[level] = Some(table.largest.clone());
            self.compact_tables(level, vec![table], true)?;
        }
    }

    /// Merge `inputs`, which are tables of `level`, into the level below.
    /// For level 0 the inputs must be every table of the level, newest first.
    fn compact_tables(&mut self, level: usize, inputs: Vec<Arc<Table>>, may_move: bool) -> Result<()> {
        let low = inputs.iter().map(|table| &table.smallest).min().expect("a compaction needs an input").clone();
        let high = inputs.iter().map(|table| &table.largest).max().expect("a compaction needs an input").clone();
        let overlapped: Vec<Arc<Table>> = self.levels[level + 1]
            .iter()
            .filter(|table| table.overlaps(&low, &high) && !inputs.iter().any(|input| input.number == table.number))
            .cloned()
            .collect();
        let is_input = |table: &Arc<Table>| inputs.iter().chain(&overlapped).any(|input| input.number == table.number);

        let mut levels = self.levels.clone();
        levels[level].retain(|table| !is_input(table));
        levels[level + 1].retain(|table| !is_input(table));

        if may_move && level > 0 && overlapped.is_empty() {
            // Nothing below overlaps, so the tables can change level without being rewritten.
            self.counters.tables_moved += inputs.len() as u64;
            levels[level + 1].extend(inputs.iter().cloned());
        } else {
            // A deletion marker has to be kept while a deeper table might hold an older value.
            let deeper: Vec<Arc<Table>> = self.levels[level + 2..].iter().flatten().cloned().collect();
            let sources = inputs.iter().chain(&overlapped).map(|table| Box::new(table.iter(None)) as Source<'static>).collect();
            let read: u64 = inputs.iter().chain(&overlapped).map(|table| table.entries).sum();

            let mut written = 0;
            let mut outputs = Vec::new();
            let mut builder: Option<(u64, TableBuilder)> = None;
            for entry in MergeIter::new(sources) {
                let (key, value) = entry?;
                if value.is_none() && !deeper.iter().any(|table| table.overlaps(&key, &key)) {
                    self.counters.tombstones_dropped += 1;
                    continue;
                }
                if builder.is_none() {
                    let number = allocate(&mut self.next_file);
                    builder = Some((number, new_table(self.fs.as_ref(), &self.options, number)?));
                }
                let (_, table) = builder.as_mut().expect("just created");
                table.add(&key, value.as_deref())?;
                written += 1;
                if table.estimated_size() >= self.options.target_table_bytes {
                    let (number, table) = builder.take().expect("just used");
                    table.finish()?;
                    outputs.push(number);
                }
            }
            if let Some((number, table)) = builder {
                table.finish()?;
                outputs.push(number);
            }
            self.fs.sync_dir()?;
            for number in outputs {
                levels[level + 1].push(open_table(self.fs.as_ref(), number)?);
            }
            self.counters.compactions += 1;
            self.counters.entries_compacted += read;
            self.counters.versions_dropped += read - written;
        }

        levels[level + 1].sort_by(|a, b| a.smallest.cmp(&b.smallest));
        save_manifest(self.fs.as_ref(), &levels, self.next_file, self.wal_number)?;
        self.levels = levels;
        // Drop the handles before deleting: some systems will not remove an open file.
        drop(inputs);
        drop(overlapped);
        self.remove_obsolete();
        Ok(())
    }

    /// Delete files nothing refers to any more. Failure is harmless: the next open tries again.
    fn remove_obsolete(&mut self) {
        let Ok(names) = self.fs.list() else { return };
        for name in names {
            let obsolete = match parse_name(&name) {
                Some((number, Kind::Table)) => !self.levels.iter().flatten().any(|table| table.number == number),
                Some((number, Kind::Wal)) => number != self.wal_number,
                None => name == manifest::TEMP,
            };
            if obsolete && self.fs.remove(&name).is_err() {
                return;
            }
        }
    }
}

/// An ordered iterator over live entries. Created by [`Db::scan`] and [`Db::scan_rev`].
pub struct Scan<'a> {
    merged: MergeIter<'a>,
    /// The bound the scan runs towards: the exclusive end going forward, the inclusive start going back.
    stop: Option<Vec<u8>>,
    descending: bool,
    done: bool,
}

impl Scan<'_> {
    fn past_stop(&self, key: &[u8]) -> bool {
        self.stop.as_deref().is_some_and(|stop| if self.descending { key < stop } else { key >= stop })
    }
}

impl Iterator for Scan<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            match self.merged.next()? {
                Err(err) => {
                    self.done = true;
                    return Some(Err(err));
                }
                Ok((key, _)) if self.past_stop(&key) => self.done = true,
                Ok((key, Some(value))) => return Some(Ok((key, value))),
                Ok((_, None)) => {}
            }
        }
        None
    }
}
