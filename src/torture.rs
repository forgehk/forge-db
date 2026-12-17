//! Run the engine on a disk that keeps losing power, and check what comes back.
//!
//! One run applies a random workload to a database on [`SimFs`]. A crash is armed
//! to hit at a random storage operation. When it hits, the power is cut, the
//! database is reopened, and its entire contents are compared against a model
//! that knows which writes were acknowledged. Then the workload carries on and
//! the next crash is armed, including crashes in the middle of recovery itself.
//!
//! # What is checked
//!
//! Number the write batches 1, 2, 3 and so on in the order they were issued.
//! After every recovery the database must hold exactly the result of batches
//! `1..=k` for some `k`, with nothing missing in the middle and no batch half
//! applied. And `k` is bounded:
//!
//! * `k` is at most the number of batches issued, counting the one that was in
//!   flight when the power went. That one may or may not have made it.
//! * With `sync_writes` on, `k` is at least the number of acknowledged batches.
//!   Nothing acknowledged is ever lost.
//! * With `sync_writes` off, `k` is at least the number of batches that had been
//!   acknowledged at the last flush.
//!
//! With `sync_writes` on, only the last record of a log can be torn, so recovery
//! must never report intact records after a bad one. Every open in such a run
//! refuses a damaged log, and a refusal counts as a violation.
//!
//! While the database is running, every read is also compared against the model.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::fs::SimFs;
use crate::util::Rng;
use crate::{Batch, Db, Op, Options};

#[derive(Debug, Clone)]
pub struct Config {
    /// Operations per run, reads included.
    pub ops: usize,
    pub sync_writes: bool,
    /// Whether a crash may leave partial writes and partial directory changes behind.
    pub torn_writes: bool,
    /// A crash is armed between zero and this many storage operations ahead.
    pub max_gap: u64,
    /// Number of distinct keys the workload touches.
    pub keys: u64,
    /// Make the simulated disk ignore file syncs. A correct checker must then report lost data.
    pub ignore_file_sync: bool,
    /// Make the simulated disk ignore directory syncs.
    pub ignore_dir_sync: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config { ops: 400, sync_writes: true, torn_writes: true, max_gap: 60, keys: 160, ignore_file_sync: false, ignore_dir_sync: false }
    }
}

/// Small tables and levels, so a few hundred writes exercise flushes and several levels of compaction.
pub fn small_options(sync_writes: bool) -> Options {
    Options {
        sync_writes,
        memtable_bytes: 700,
        block_bytes: 160,
        bloom_bits_per_key: 10,
        l0_compaction_trigger: 3,
        level_base_bytes: 2_500,
        level_multiplier: 3,
        target_table_bytes: 900,
        refuse_damaged_log: sync_writes,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Write batches acknowledged.
    pub writes: u64,
    pub reads: u64,
    /// Power cuts while the database was running.
    pub crashes: u64,
    /// Power cuts that landed in the middle of crash recovery.
    pub crashes_in_recovery: u64,
    /// Writes that were in flight at a crash and turned out to have been saved.
    pub in_flight_kept: u64,
    /// Writes that were in flight at a crash and were not saved.
    pub in_flight_lost: u64,
    /// Acknowledged writes lost to a crash. Only possible with `sync_writes` off.
    pub unsynced_lost: u64,
    pub flushes: u64,
    pub compactions: u64,
    pub deepest_level: usize,
}

impl Report {
    pub fn add(&mut self, other: &Report) {
        self.writes += other.writes;
        self.reads += other.reads;
        self.crashes += other.crashes;
        self.crashes_in_recovery += other.crashes_in_recovery;
        self.in_flight_kept += other.in_flight_kept;
        self.in_flight_lost += other.in_flight_lost;
        self.unsynced_lost += other.unsynced_lost;
        self.flushes += other.flushes;
        self.compactions += other.compactions;
        self.deepest_level = self.deepest_level.max(other.deepest_level);
    }
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Why an operation did not succeed.
enum Problem {
    /// The engine returned an error. Expected when the power has just been cut, a bug otherwise.
    Refused(String),
    /// The engine returned an answer the model disagrees with. Always a bug.
    Wrong(String),
}

fn apply(model: &mut Model, batch: &[Op]) {
    for (key, value) in batch {
        match value {
            Some(value) => model.insert(key.clone(), value.clone()),
            None => model.remove(key),
        };
    }
}

fn key(index: u64) -> Vec<u8> {
    format!("key/{index:05}").into_bytes()
}

fn show(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(24)]).into_owned();
    if bytes.len() > 24 {
        format!("{text}.. ({} bytes)", bytes.len())
    } else {
        text
    }
}

struct Run<'a> {
    config: &'a Config,
    fs: SimFs,
    rng: Rng,
    /// Every write batch that has been acknowledged, in order.
    history: Vec<Vec<Op>>,
    /// The state the acknowledged batches add up to.
    model: Model,
    /// How many batches of `history` are known to be on disk for good.
    durable: usize,
    /// The batch that was being written when the power went, if any.
    in_flight: Option<Vec<Op>>,
    report: Report,
}

/// Run one seed. `Err` describes the first thing that went wrong.
pub fn run(seed: u64, config: &Config) -> Result<Report, String> {
    let fs = SimFs::new(seed);
    fs.set_torn_writes(config.torn_writes);
    fs.set_ignore_file_sync(config.ignore_file_sync);
    fs.set_ignore_dir_sync(config.ignore_dir_sync);
    let mut run = Run {
        config,
        fs,
        rng: Rng::new(seed ^ 0x5EED_F00D),
        history: Vec::new(),
        model: Model::new(),
        durable: 0,
        in_flight: None,
        report: Report::default(),
    };
    run.execute().map_err(|problem| format!("seed {seed}: {problem}"))?;
    Ok(run.report)
}

impl Run<'_> {
    fn execute(&mut self) -> Result<(), String> {
        let options = small_options(self.config.sync_writes);
        let mut remaining = self.config.ops;
        let mut gap = self.config.max_gap;
        while remaining > 0 {
            self.fs.crash_after(self.rng.below(gap + 1));
            let mut db = match Db::open(Arc::new(self.fs.clone()), options.clone()) {
                Ok(db) => db,
                Err(_) if self.fs.crashed() => {
                    // Recovery was interrupted. Give the next attempt more room, or a
                    // recovery longer than the gap could never finish.
                    self.fs.crash();
                    self.report.crashes_in_recovery += 1;
                    gap = gap * 2 + 1;
                    continue;
                }
                Err(err) => return Err(format!("recovery failed: {err}")),
            };
            gap = self.config.max_gap;
            self.settle(&db)?;

            while remaining > 0 {
                remaining -= 1;
                match self.operate(&mut db) {
                    Ok(()) => {}
                    Err(Problem::Refused(_)) if self.fs.crashed() => break,
                    Err(Problem::Refused(what)) => return Err(format!("{what}, and no crash explains it")),
                    Err(Problem::Wrong(what)) => return Err(what),
                }
            }
            self.collect(&db);
            drop(db);
            if self.fs.crashed() {
                self.report.crashes += 1;
            }
            // Cut the power even after a clean run: whatever was not synced is still at risk.
            self.fs.crash();
        }

        // One last recovery with no crash armed, then a full compaction, which must change nothing.
        let mut db = Db::open(Arc::new(self.fs.clone()), options).map_err(|err| format!("final recovery failed: {err}"))?;
        self.settle(&db)?;
        db.compact().map_err(|err| format!("final compaction failed: {err}"))?;
        self.compare(&db, &self.model, "after the final compaction")?;
        let live = db.verify().map_err(|err| format!("verification failed: {err}"))?;
        if live != self.model.len() as u64 {
            return Err(format!("a full compaction left {live} entries on disk for {} live keys", self.model.len()));
        }
        self.collect(&db);
        Ok(())
    }

    fn collect(&mut self, db: &Db) {
        let stats = db.stats();
        self.report.flushes += stats.flushes;
        self.report.compactions += stats.compactions;
        self.report.deepest_level = self.report.deepest_level.max(stats.deepest_level().unwrap_or(0));
    }

    /// After a recovery: work out which prefix of the history survived, and check it is an allowed one.
    fn settle(&mut self, db: &Db) -> Result<(), String> {
        let found = contents(db)?;
        let mut candidate = Model::new();
        for batch in &self.history[..self.durable] {
            apply(&mut candidate, batch);
        }
        let attempted: Vec<&Vec<Op>> = self.history[self.durable..].iter().chain(self.in_flight.as_ref()).collect();
        let mut survived = None;
        if candidate == found {
            survived = Some(self.durable);
        }
        for (index, batch) in attempted.iter().enumerate() {
            apply(&mut candidate, batch);
            if candidate == found {
                survived = Some(self.durable + index + 1);
            }
        }
        let Some(survived) = survived else {
            return Err(self.explain(&found));
        };

        let acknowledged = self.history.len();
        if survived > acknowledged {
            self.history.push(self.in_flight.take().expect("only an in-flight batch can exceed the history"));
            self.report.in_flight_kept += 1;
            self.report.writes += 1;
        } else {
            self.report.in_flight_lost += self.in_flight.take().is_some() as u64;
            self.report.unsynced_lost += (acknowledged - survived) as u64;
            self.report.writes -= (acknowledged - survived) as u64;
            self.history.truncate(survived);
        }
        self.model = found;
        // Recovery wrote everything it found into a table, so all of it is durable now.
        self.durable = self.history.len();
        self.compare(db, &self.model, "after recovery")
    }

    fn explain(&self, found: &Model) -> String {
        let mut expected = Model::new();
        for batch in &self.history {
            apply(&mut expected, batch);
        }
        let mut differences = Vec::new();
        for key in expected.keys().chain(found.keys()) {
            let (want, got) = (expected.get(key), found.get(key));
            if want != got && differences.len() < 4 {
                let side = |value: Option<&Vec<u8>>| value.map_or("absent".to_string(), |value| show(value));
                differences.push(format!("{} is {} but the acknowledged value is {}", show(key), side(got), side(want)));
            }
        }
        differences.dedup();
        format!(
            "after a crash the database matches no allowed prefix of the write history \
             ({} batches acknowledged, {} known durable, {} in flight). For example: {}",
            self.history.len(),
            self.durable,
            self.in_flight.is_some() as u8,
            differences.join("; ")
        )
    }

    /// Check point lookups for every key the workload can touch, then the engine's own invariants.
    fn compare(&self, db: &Db, model: &Model, when: &str) -> Result<(), String> {
        let found = contents(db)?;
        if found != *model {
            return Err(format!("{when}: a scan returns {} entries, the model holds {}", found.len(), model.len()));
        }
        for index in 0..self.config.keys {
            let key = key(index);
            let got = db.get(&key).map_err(|err| format!("{when}: get failed: {err}"))?;
            if got.as_ref() != model.get(&key) {
                return Err(format!("{when}: get({}) disagrees with the model", show(&key)));
            }
        }
        db.verify().map(|_| ()).map_err(|err| format!("{when}: {err}"))
    }

    fn random_value(&mut self) -> Vec<u8> {
        let len = match self.rng.below(20) {
            0 => 0,
            1 => 600 + self.rng.below(900), // spans several blocks
            _ => 1 + self.rng.below(90),
        };
        let fill = b'a' + self.rng.below(26) as u8;
        let mut value = format!("{}:", self.history.len()).into_bytes();
        value.resize(len as usize, fill);
        value
    }

    fn random_batch(&mut self) -> Vec<Op> {
        let size = if self.rng.chance(1, 5) { 2 + self.rng.below(6) } else { 1 };
        (0..size)
            .map(|_| {
                let key = key(self.rng.below(self.config.keys));
                if self.rng.chance(1, 4) {
                    (key, None)
                } else {
                    (key, Some(self.random_value()))
                }
            })
            .collect()
    }

    /// A key range for a scan or a range delete, start inclusive, end exclusive.
    fn random_range(&mut self) -> (Vec<u8>, Vec<u8>) {
        let (a, b) = (self.rng.below(self.config.keys + 4), self.rng.below(self.config.keys + 4));
        (key(a.min(b)), key(a.max(b)))
    }

    /// Record a batch the engine accepted. `flushes` is the flush count from before the write.
    fn acknowledge(&mut self, db: &Db, batch: Vec<Op>, flushes: u64) {
        apply(&mut self.model, &batch);
        self.history.push(batch);
        self.report.writes += 1;
        if self.config.sync_writes || db.stats().flushes != flushes {
            self.durable = self.history.len();
        }
    }

    /// One random operation against the database and the model.
    fn operate(&mut self, db: &mut Db) -> Result<(), Problem> {
        match self.rng.below(100) {
            0..=67 => {
                let batch = self.random_batch();
                let flushes = db.stats().flushes;
                if let Err(err) = db.write(Batch::from(batch.clone())) {
                    self.in_flight = Some(batch);
                    return Err(Problem::Refused(format!("write failed: {err}")));
                }
                self.acknowledge(db, batch, flushes);
            }
            68..=69 => {
                // A range delete is one batch holding a deletion for each live key in the range.
                let (start, end) = self.random_range();
                let batch: Vec<Op> = self.model.range(start.clone()..end.clone()).map(|(key, _)| (key.clone(), None)).collect();
                let flushes = db.stats().flushes;
                match db.delete_range(&start, Some(&end)) {
                    Err(err) => {
                        self.in_flight = (!batch.is_empty()).then_some(batch);
                        return Err(Problem::Refused(format!("range delete failed: {err}")));
                    }
                    Ok(deleted) if deleted != batch.len() => {
                        let (from, to) = (show(&start), show(&end));
                        return Err(Problem::Wrong(format!(
                            "delete_range({from}..{to}) deleted {deleted} keys, the model has {}",
                            batch.len()
                        )));
                    }
                    Ok(_) if batch.is_empty() => {}
                    Ok(_) => self.acknowledge(db, batch, flushes),
                }
            }
            70..=72 => {
                db.flush().map_err(|err| Problem::Refused(format!("flush failed: {err}")))?;
                self.durable = self.history.len();
            }
            73 => {
                db.compact().map_err(|err| Problem::Refused(format!("compaction failed: {err}")))?;
                self.durable = self.history.len();
            }
            74..=91 => {
                let key = key(self.rng.below(self.config.keys + 4));
                let got = db.get(&key).map_err(|err| Problem::Wrong(format!("get failed: {err}")))?;
                if got.as_ref() != self.model.get(&key) {
                    return Err(Problem::Wrong(format!("get({}) returned a value the model does not hold", show(&key))));
                }
                self.report.reads += 1;
            }
            _ => {
                let (start, end) = self.random_range();
                let got: Result<Vec<(Vec<u8>, Vec<u8>)>, _> = db.scan(&start, Some(&end)).collect();
                let got = got.map_err(|err| Problem::Wrong(format!("scan failed: {err}")))?;
                let want: Vec<(Vec<u8>, Vec<u8>)> =
                    self.model.range(start.clone()..end.clone()).map(|(key, value)| (key.clone(), value.clone())).collect();
                if got != want {
                    let (from, to) = (show(&start), show(&end));
                    return Err(Problem::Wrong(format!("scan({from}..{to}) returned {} entries, the model has {}", got.len(), want.len())));
                }
                self.report.reads += 1;
            }
        }
        Ok(())
    }
}

fn contents(db: &Db) -> Result<Model, String> {
    db.scan(b"", None).collect::<Result<Model, _>>().map_err(|err| format!("scan failed: {err}"))
}

/// Run a range of seeds and total the reports. Stops at the first failure.
pub fn run_many(seeds: std::ops::Range<u64>, config: &Config) -> Result<Report, String> {
    let mut total = Report::default();
    for seed in seeds {
        total.add(&run(seed, config)?);
    }
    Ok(total)
}
