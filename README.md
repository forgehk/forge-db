# forge-db

> An embedded, ordered key-value store in Rust, built on a log-structured merge tree, with a simulated disk that cuts the power at any storage operation and a checker that says exactly what a crash is allowed to lose. No dependencies.

[![CI](https://github.com/forgehk/forge-db/actions/workflows/ci.yml/badge.svg)](https://github.com/forgehk/forge-db/actions/workflows/ci.yml)
[![Rust 1.82+](https://img.shields.io/badge/rust-1.82+-B7410E.svg)]()
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Writing a storage engine that works is the easy half. The hard half is the instant the power goes: a log record half written, a table on disk that no index mentions yet, a rename the file system had not got round to. Those states cannot be reached with ordinary tests and cannot be reproduced on real hardware.

So the engine never touches the file system directly. Everything goes through one small trait, and one implementation of that trait is a disk that can lose power at any operation and remembers what would really have survived. Each run is a pure function of its seed, so a failing seed is a bug report that replays.

## Show it

```console
$ forge-db ./data put fruit/apple red
$ forge-db ./data put fruit/banana yellow
$ forge-db ./data put veg/kale green
$ forge-db ./data del fruit/apple
$ forge-db ./data scan --from fruit/
fruit/banana    yellow
veg/kale        green
$ forge-db ./data check
ok: 2 entries in 1 tables
```

The crash simulator, 2,000 seeds with a sync after every write:

```console
$ forge-db torture --seeds 2000
2000 seeds, 400 operations each, log sync on, torn writes on
    535187 writes acknowledged, 208468 reads checked against the model
     73427 power cuts while running
     51884 power cuts during recovery
     37066 in-flight writes kept, 23088 lost
         0 acknowledged writes lost
    112543 flushes, 71929 compactions, deepest level 3
no violation in 17.9s
```

## Run it

Needs Rust 1.82 or newer and nothing else.

```bash
git clone https://github.com/forgehk/forge-db && cd forge-db
cargo test --release                              # 78 tests, about ten seconds
cargo run --release -- torture --seeds 500        # the crash simulator
cargo run --release -- /tmp/bench-dir bench       # the benchmark, in a fresh directory
```

As a library:

```rust
use forgedb::{Batch, Db, Options};

let mut db = Db::open_dir("./data", Options::default())?;
db.put("user/1", "ada")?;

let mut batch = Batch::new();
batch.put("user/2", "grace").delete("user/1");
db.write(batch)?;                                  // all of it or none of it

assert_eq!(db.get("user/2")?, Some(b"grace".to_vec()));
for entry in db.scan("user/", Some(b"user0")) {    // ordered, start inclusive, end exclusive
    let (key, value) = entry?;
}
let newest = db.scan_rev("user/", Some(b"user0")).next(); // same bounds, last key first
let gone = db.delete_range("user/", Some(b"user0"))?; // one atomic batch, returns the count
```

## How it works

```text
          put / delete / batch
                  |
      +-----------v-----------+
      |   write-ahead log     |  appended first, synced when sync_writes is on
      +-----------+-----------+
                  |
      +-----------v-----------+
      |   memtable            |  the newest data, sorted, in memory
      +-----------+-----------+
                  |  full: written out as a table, committed in the manifest
      +-----------v-----------+
      |   level 0             |  flushed memtables, newest first, may overlap
      +-----------+-----------+
                  |  four tables: all merged into level 1
      +-----------v-----------+
      |   levels 1 to 6       |  one sorted run each, every level 10x the last
      +-----------------------+
```

A read checks the memtable, then level 0 from newest to oldest, then one table per deeper level. A scan merges all of them in key order, forwards or backwards; going backwards, each table reads its blocks from the end of the range down. Each table carries a Bloom filter and an index of its blocks, so a lookup for a key the table does not hold usually costs no disk read, and a lookup that hits reads exactly one block.

| File | What it holds | Code |
| --- | --- | --- |
| `NNNNNN.wal` | One checksummed record per batch. Replay stops at the first record that is cut short or fails its checksum, and counts any intact ones after it. | [`wal.rs`](src/wal.rs) |
| `NNNNNN.sst` | Sorted entries in checksummed blocks, each key stored as the bytes it does not share with the key before it, then a Bloom filter, a block index and a footer. Never modified once written. | [`sstable.rs`](src/sstable.rs), [`bloom.rs`](src/bloom.rs) |
| `MANIFEST` | Which tables are live, at which level, and which log is current. Replaced whole, never edited. | [`manifest.rs`](src/manifest.rs) |
| `LOCK` | Empty. Held with an exclusive lock while a handle has the directory open, so a second handle, in the same process or another, is refused. | [`fs.rs`](src/fs.rs) |

The engine itself, including flush, recovery and compaction, is [`db.rs`](src/db.rs). The simulated disk is in [`fs.rs`](src/fs.rs) and the checker is [`torture.rs`](src/torture.rs).

### The order that makes it crash-safe

A flush does these steps in this order:

1. Write the new table and sync it.
2. Create the next log, empty.
3. Sync the directory.
4. Replace the manifest: write a temporary file, sync it, rename it over the old one, sync the directory.
5. Only then switch to the new log and delete the old one.

Step 4 is the commit point. A crash before it leaves the old manifest, which still points at the old log, which still holds every write. A crash after it leaves the new manifest, which lists the new table. Nothing is deleted while anything durable still refers to it. Compaction commits the same way, and recovery is just a flush of whatever the log held.

## Proof

### What the simulated disk does

- Bytes appended to a file are lost in a crash unless the file was synced.
- Creating, renaming and deleting names is lost unless the directory was synced.
- With torn writes on, a random prefix of the unsynced bytes survives, a third of the time with one bit flipped, and a random prefix of the unsynced directory changes survives too.
- A crash is armed to land at a random storage operation. That operation fails part way, and so does every one after it, until the power comes back.

### What the checker demands

Number the write batches in the order they were issued. After every recovery the whole database is compared with a model, and it must equal the result of batches `1..=k` for some `k`, with nothing missing from the middle and no batch half applied. Then `k` is bounded:

- It is at most the number of batches issued, counting the one in flight when the power went.
- With `sync_writes` on, it is at least the number of batches acknowledged. Nothing acknowledged is lost.
- With `sync_writes` off, it is at least the number acknowledged at the last flush. Recent writes can go, older ones cannot, and the order never changes.

With `sync_writes` on there is one more rule. Only the last record of a log can be torn, so a recovery that finds intact records after a bad one is a violation too.

Every read while the database is running is checked against the same model, and after each recovery every table is read end to end to check checksums, key order and the level invariants.

### Does the checker have teeth

A checker that never fails proves nothing, so I broke the engine twelve ways, one at a time, and ran 500 seeds against each break in both modes. The numbers are how many of the 500 seeds reported a violation.

| Deliberate bug | Synced writes | Unsynced writes |
| --- | --- | --- |
| The log is never synced | 500 | not applicable |
| A table is not synced before the manifest names it | 500 | 500 |
| The manifest is renamed into place before it is synced | 500 | 500 |
| The manifest is overwritten in place instead of renamed | 452 | 435 |
| The old log is deleted before the manifest commit | 498 | 0 |
| Deletion markers are dropped even when older data sits below | 500 | 500 |
| Compaction keeps the older version of a key | 500 | 500 |
| Level 0 is searched oldest first | 430 | 363 |
| A deletion is logged as an empty value | 500 | 499 |
| The log checksum is ignored | 8 | 400 |
| Logs already marked obsolete are replayed | 0 | 138 |
| No directory sync before the manifest commit (step 3) | 0 | 0 |

Three of those need explaining.

- **Old log deleted early, unsynced: 0.** The only writes that bug can lose are ones made since the last flush, and with syncing off those were never promised.
- **Obsolete logs replayed, synced: 0.** A complete old log replays to a state the tables already hold, so it does no harm. It only goes wrong when the old log is torn, which needs unsynced writes.
- **Step 3 removed: 0.** The simulator cannot tell. Its disk makes directory changes durable in the order they happened, so the directory sync inside step 4 covers the table too. I kept step 3 because it costs one sync per flush and means the manifest can never become durable ahead of a file it names, whatever order a real file system picks. That is an argument, not a test result.

The suite also turns the disk into a liar: one that reports success for file syncs and does nothing, and one that does the same for directory syncs. Both must be caught on every seed, and are.

### Tests

78 tests: 43 unit tests beside the code, 22 on the engine through its public API, 8 crash-simulator runs, 4 that drive the command line as a real process, and a doc test. CI runs them on Linux and Windows, then 1,000 seeds of the simulator in each durability mode, and checks that the dependency tree is exactly one crate.

### Benchmark

One million keys with 100-byte values, inserted in scattered order, default options, three runs. The machine is a cloud VM with 2 virtual cores (Intel Xeon, 2.1 GHz) on ext4, Rust 1.97, Linux 6.18.

| Operation | Per second |
| --- | --- |
| Write, log sync off, including the flushes and compactions it triggers | 236,000 to 239,000 |
| Point read of a present key | 180,000 to 192,000 |
| Point read of an absent key that sorts between present ones | 1,226,000 to 1,272,000 |
| Scan | 3.5 to 3.7 million entries |
| Write, log sync on (20,000 keys) | 7,700 |

The table predates prefix compression of keys inside blocks. Run before and after that change on the same VM, the million-key benchmark's files shrank from 125 MB to 107 MB, present-key reads got about 7% slower, and the other rows moved no more than run-to-run noise.

The synced figure measures that VM's disk more than this code. I have not compared any of this against RocksDB or LevelDB, and would expect to lose. Reproduce with `forge-db <empty dir> bench --keys 1000000`, and add `--sync` for the last row.

## Tradeoffs and limits

- **One writer, no background work.** A flush or a compaction runs inside the write that triggers it, so that write stalls for as long as the merge takes. Sharing the handle between threads means a mutex around all of it.
- **No snapshots, no transactions.** A batch is atomic and that is all. A scan borrows the handle, so nothing can be written while it is open.
- **Range deletes are point deletes underneath.** `delete_range` scans the range and writes one deletion marker per live key in a single batch, so it costs as much as deleting those keys one by one and holds their names in memory until the batch is written. There are no range tombstones.
- **No block cache, no value compression.** Keys inside a block are stored as the suffix they do not share with the key before it, and that is the only compression. Every lookup that reaches a table reads a block and checks its checksum again, leaning on the operating system's page cache.
- **Every table's index and filter stay in memory** for as long as the table is live.
- **One handle per directory.** Opening takes an exclusive lock on a `LOCK` file (`flock` on Unix, an unshared handle on Windows), and a second open fails until the first handle is dropped. The lock is advisory on Unix: it stops another forge-db, not a program that edits the files by hand. Network file systems may not honour it.
- **Log replay stops at the first bad record.** That is right for a torn tail. Damage in the middle of a log also cuts off the good records after it: they are not applied, because a write before them is missing. By default the database still opens, `Db::recovery()` says how many were dropped, and the damaged log is deleted. With `refuse_damaged_log` set, opening fails instead and leaves every file as it was. The option is off by default because with `sync_writes` off a power cut can leave the same picture. The command line uses the default and does not print the count.
- **Corruption is detected, not repaired.** A bad block in a table or a bad manifest is an error, and there is no repair tool.
- **The disk model has limits.** It never damages synced bytes, never reorders directory changes, and does not model a sync that fails and leaves the cache in an unknown state. After any storage error the handle refuses further writes and has to be reopened, which is the conservative answer to that last case.
- **On Windows the directory sync does nothing,** because the platform offers no way to do it.

## Status

A complete engine built to study storage correctness. It has not carried a production workload.

## License

MIT
