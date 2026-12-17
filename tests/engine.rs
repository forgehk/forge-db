//! Behaviour of the engine through its public API, on the simulated disk and on a real one.

use std::collections::BTreeMap;
use std::sync::Arc;

use forgedb::fs::{Fs, SimFs};
use forgedb::torture::{run, small_options, Config};
use forgedb::{Batch, Db, Error, Options, Recovery};

fn open(fs: &SimFs, options: Options) -> Db {
    Db::open(Arc::new(fs.clone()), options).unwrap()
}

fn key(index: u32) -> String {
    format!("key/{index:05}")
}

fn all(db: &Db) -> Vec<(String, String)> {
    db.scan("", None)
        .map(|entry| {
            let (key, value) = entry.unwrap();
            (String::from_utf8(key).unwrap(), String::from_utf8(value).unwrap())
        })
        .collect()
}

type ScanFn<'a> = dyn Fn(&str, Option<&str>) -> Vec<(String, String)> + 'a;

fn tables(fs: &SimFs) -> Vec<String> {
    fs.list().unwrap().into_iter().filter(|name| name.ends_with(".sst")).collect()
}

#[test]
fn put_get_overwrite_delete() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    assert_eq!(db.get("a").unwrap(), None);
    db.put("a", "1").unwrap();
    db.put("b", "2").unwrap();
    db.put("a", "3").unwrap();
    assert_eq!(db.get("a").unwrap(), Some(b"3".to_vec()));
    db.delete("a").unwrap();
    db.delete("never-existed").unwrap();
    assert_eq!(db.get("a").unwrap(), None);
    assert_eq!(all(&db), vec![("b".to_string(), "2".to_string())]);
}

#[test]
fn an_empty_value_is_not_a_deletion_and_an_empty_key_is_a_key() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("empty", "").unwrap();
    db.put("", "the empty key").unwrap();
    for _ in 0..2 {
        assert_eq!(db.get("empty").unwrap(), Some(Vec::new()));
        assert_eq!(db.get("").unwrap(), Some(b"the empty key".to_vec()));
        assert_eq!(all(&db).len(), 2);
        db.flush().unwrap(); // check again once the entries live in a table
    }
}

#[test]
fn data_survives_a_reopen_whether_or_not_it_was_flushed() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("flushed", "1").unwrap();
    db.flush().unwrap();
    db.put("only in the log", "2").unwrap();
    db.delete("flushed").unwrap();
    drop(db);

    let db = open(&fs, Options::default());
    assert_eq!(db.get("flushed").unwrap(), None);
    assert_eq!(db.get("only in the log").unwrap(), Some(b"2".to_vec()));
    assert_eq!(db.stats().memtable_entries, 0, "recovery moves the log's contents into a table");
}

#[test]
fn a_batch_is_applied_as_a_unit_and_later_operations_in_it_win() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("gone", "x").unwrap();
    let mut batch = Batch::new();
    batch.put("a", "1").put("b", "2").delete("gone").put("a", "final");
    assert_eq!(batch.len(), 4);
    db.write(batch).unwrap();
    db.write(Batch::new()).unwrap();
    assert_eq!(all(&db), vec![("a".to_string(), "final".to_string()), ("b".to_string(), "2".to_string())]);
}

#[test]
fn oversized_keys_are_refused_without_harming_the_handle() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    let huge = vec![b'k'; forgedb::db::MAX_KEY_BYTES + 1];
    assert!(matches!(db.put(&huge, "v"), Err(Error::InvalidArgument(_))));
    let mut batch = Batch::new();
    batch.put("fine", "1").delete(&huge);
    assert!(matches!(db.write(batch), Err(Error::InvalidArgument(_))));
    assert_eq!(db.get("fine").unwrap(), None, "a refused batch applies nothing");
    db.put("fine", "2").unwrap();
}

#[test]
fn scan_honours_its_bounds_across_the_memtable_and_every_level() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, small_options(true));
    let mut model = BTreeMap::new();
    for round in 0..6u32 {
        for index in (0..300).filter(|index| index % 6 == round) {
            db.put(key(index), format!("round {round}")).unwrap();
            model.insert(key(index), format!("round {round}"));
        }
        for index in (0..300).filter(|index| index % 11 == round) {
            db.delete(key(index)).unwrap();
            model.remove(&key(index));
        }
    }
    let stats = db.stats();
    assert!(stats.levels[1].tables > 0 && stats.levels[2].tables > 0, "the data should span levels: {stats:?}");
    assert!(stats.memtable_entries > 0, "some of it should still be in the memtable");

    let expected = |from: &str, to: Option<&str>| -> Vec<(String, String)> {
        model
            .iter()
            .filter(|(k, _)| k.as_str() >= from && to.is_none_or(|to| k.as_str() < to))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let text = |entry: forgedb::Result<(Vec<u8>, Vec<u8>)>| {
        entry.map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap())).unwrap()
    };
    let scan = |from: &str, to: Option<&str>| -> Vec<(String, String)> { db.scan(from, to.map(str::as_bytes)).map(text).collect() };
    let scan_rev = |from: &str, to: Option<&str>| -> Vec<(String, String)> { db.scan_rev(from, to.map(str::as_bytes)).map(text).collect() };
    assert_eq!(all(&db), expected("", None));
    for (from, to) in [
        (key(40), Some(key(41))),
        (key(100), Some(key(180))),
        (key(250), None),
        ("key/".to_string(), Some("key/00010".to_string())),
        (String::new(), None),
        (key(7), Some(key(299))),
    ] {
        let mut want = expected(&from, to.as_deref());
        assert_eq!(scan(&from, to.as_deref()), want, "{from}..{to:?}");
        want.reverse();
        assert_eq!(scan_rev(&from, to.as_deref()), want, "{from}..{to:?} reversed");
    }
    let both: [&ScanFn; 2] = [&scan, &scan_rev];
    for scan in both {
        assert!(scan(&key(180), Some(&key(100))).is_empty(), "an inverted range is empty");
        assert!(scan("zzz", None).is_empty());
        assert!(scan("", Some("a")).is_empty());
        assert_eq!(scan(&key(40), Some(&key(40))), vec![], "the end bound is exclusive");
    }
}

#[test]
fn flushes_stack_up_in_level_0_until_the_trigger_merges_them_down() {
    let fs = SimFs::new(1);
    let options = Options { l0_compaction_trigger: 3, ..Options::default() };
    let mut db = open(&fs, options);
    for round in 0..2 {
        db.put("shared", format!("round {round}")).unwrap();
        db.put(format!("only-{round}"), "x").unwrap();
        db.flush().unwrap();
    }
    assert_eq!((db.stats().levels[0].tables, db.stats().levels[1].tables), (2, 0));
    assert_eq!(db.get("shared").unwrap(), Some(b"round 1".to_vec()), "the newest level-0 table wins");

    db.put("shared", "round 2").unwrap();
    db.flush().unwrap();
    let stats = db.stats();
    assert_eq!((stats.levels[0].tables, stats.levels[1].tables), (0, 1), "{stats:?}");
    assert_eq!(stats.levels[1].entries, 3, "three versions of the shared key collapse to one");
    assert_eq!((stats.compactions, stats.versions_dropped), (1, 2));
    assert_eq!(db.get("shared").unwrap(), Some(b"round 2".to_vec()));
    assert_eq!(tables(&fs).len(), 1, "the merged inputs are deleted");
}

#[test]
fn a_deletion_marker_is_kept_while_older_data_sits_below_it_and_dropped_at_the_bottom() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("victim", "old").unwrap();
    db.put("bystander", "stays").unwrap();
    db.compact().unwrap(); // both now live in level 1
    db.delete("victim").unwrap();
    db.flush().unwrap(); // the marker is in level 0, above the old value
    assert_eq!(db.stats().levels[0].entries, 1);
    assert_eq!(db.get("victim").unwrap(), None);
    drop(db);
    let mut db = open(&fs, Options::default());
    assert_eq!(db.get("victim").unwrap(), None, "the marker still hides the old value after a reopen");

    db.compact().unwrap();
    let stats = db.stats();
    assert_eq!(stats.tombstones_dropped, 1);
    assert_eq!(db.verify().unwrap(), 1, "only the bystander is left on disk");
    assert_eq!(all(&db), vec![("bystander".to_string(), "stays".to_string())]);
}

#[test]
fn deleting_everything_and_compacting_leaves_no_tables() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, small_options(true));
    for index in 0..400 {
        db.put(key(index), "some value that takes up room").unwrap();
    }
    assert!(db.stats().deepest_level().unwrap() >= 2);
    for index in 0..400 {
        db.delete(key(index)).unwrap();
    }
    db.compact().unwrap();
    assert_eq!(db.stats().table_bytes(), 0);
    assert!(tables(&fs).is_empty());
    assert!(all(&db).is_empty());
}

#[test]
fn delete_range_removes_exactly_the_live_keys_in_its_bounds() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, small_options(true));
    for index in 0..400 {
        db.put(key(index), "some value that takes up room").unwrap();
    }
    assert!(db.stats().deepest_level().unwrap() >= 1, "the range should span tables as well as the memtable");
    db.delete(key(120)).unwrap();
    db.put(key(130), "rewritten").unwrap();

    // 100..200 minus the key already deleted.
    assert_eq!(db.delete_range(key(100), Some(key(200).as_bytes())).unwrap(), 99);
    assert_eq!(db.delete_range(key(100), Some(key(200).as_bytes())).unwrap(), 0, "nothing is left to delete");
    assert_eq!(db.get(key(99)).unwrap(), Some(b"some value that takes up room".to_vec()));
    assert_eq!(db.get(key(130)).unwrap(), None);
    assert_eq!(db.get(key(200)).unwrap(), Some(b"some value that takes up room".to_vec()), "the end is exclusive");

    // No upper bound: everything from the start key on.
    assert_eq!(db.delete_range(key(350), None).unwrap(), 50);
    let expected: Vec<String> = (0..100).chain(200..350).map(key).collect();
    let found: Vec<String> = all(&db).into_iter().map(|(key, _)| key).collect();
    assert_eq!(found, expected);

    drop(db);
    let mut db = open(&fs, small_options(true));
    let found: Vec<String> = all(&db).into_iter().map(|(key, _)| key).collect();
    assert_eq!(found, expected, "the deletions survive a reopen");
    db.compact().unwrap();
    assert_eq!(db.verify().unwrap(), 250);
}

#[test]
fn a_range_delete_is_one_batch_across_a_crash() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    for index in 0..50 {
        db.put(key(index), "v").unwrap();
    }

    // The power goes before the batch reaches the log: every key is still there.
    fs.crash_after(0);
    assert!(matches!(db.delete_range(key(10), Some(key(40).as_bytes())), Err(Error::Io(_))));
    fs.disarm();
    assert!(matches!(db.delete_range(key(10), Some(key(40).as_bytes())), Err(Error::Failed)));
    drop(db);
    fs.crash();
    let mut db = open(&fs, Options::default());
    assert_eq!(all(&db).len(), 50);

    // An acknowledged range delete with synced writes survives the power going straight after.
    assert_eq!(db.delete_range(key(10), Some(key(40).as_bytes())).unwrap(), 30);
    drop(db);
    fs.crash();
    let db = open(&fs, Options::default());
    let found: Vec<String> = all(&db).into_iter().map(|(key, _)| key).collect();
    assert_eq!(found, (0..10).chain(40..50).map(key).collect::<Vec<_>>());
}

#[test]
fn values_larger_than_a_block_and_larger_than_the_memtable_round_trip() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, small_options(true));
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    db.put("big", &big).unwrap();
    db.put("small", "s").unwrap();
    assert_eq!(db.stats().memtable_entries, 1, "the big write should have forced a flush");
    drop(db);
    let mut db = open(&fs, small_options(true));
    assert_eq!(db.get("big").unwrap().as_deref(), Some(&big[..]));
    db.compact().unwrap();
    assert_eq!(db.get("big").unwrap().as_deref(), Some(&big[..]));
    assert_eq!(db.verify().unwrap(), 2);
}

#[test]
fn a_long_workload_builds_several_levels_that_keep_their_invariants() {
    // The crash simulator with the crashes switched off: a pure model check, and a longer one.
    let config = Config { ops: 4000, max_gap: 1 << 40, keys: 600, ..Config::default() };
    let report = run(7, &config).unwrap();
    assert_eq!((report.crashes, report.crashes_in_recovery), (0, 0));
    assert!(report.deepest_level >= 3, "{report:?}");
    assert!(report.compactions > 100, "{report:?}");
}

#[test]
fn a_flipped_bit_in_a_table_is_reported_not_returned() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    for index in 0..200 {
        db.put(key(index), "value").unwrap();
    }
    db.flush().unwrap();
    let name = tables(&fs).pop().unwrap();
    assert!(fs.corrupt(&name, 100)); // inside the first data block
    assert!(matches!(db.get(key(0)), Err(Error::Corruption(_))));
    assert!(matches!(db.verify(), Err(Error::Corruption(_))));
    assert!(matches!(db.scan("", None).next(), Some(Err(Error::Corruption(_)))));
    assert_eq!(db.get("key/99999").unwrap(), None, "a key outside the table's range needs no block");
}

#[test]
fn open_refuses_a_damaged_manifest_and_a_missing_table() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("a", "1").unwrap();
    db.flush().unwrap();
    drop(db);

    assert!(fs.corrupt("MANIFEST", 9));
    assert!(matches!(Db::open(Arc::new(fs.clone()), Options::default()), Err(Error::Corruption(_))));
    assert!(fs.corrupt("MANIFEST", 9));

    fs.remove(&tables(&fs)[0]).unwrap();
    match Db::open(Arc::new(fs.clone()), Options::default()) {
        Err(Error::Corruption(why)) => assert!(why.contains("missing"), "{why}"),
        other => panic!("opened with a table missing: {:?}", other.map(|_| ())),
    }
}

#[test]
fn damage_in_the_middle_of_the_log_is_reported_and_can_be_refused() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    let log = fs.list().unwrap().into_iter().find(|name| name.ends_with(".wal")).unwrap();
    db.put("a", "1").unwrap();
    let second = fs.file_len(&log).unwrap();
    for (key, value) in [("b", "2"), ("c", "3"), ("d", "4")] {
        db.put(key, value).unwrap();
    }
    let end = fs.file_len(&log).unwrap();
    drop(db);
    assert!(fs.corrupt(&log, second + 10));

    // Refusing leaves the log alone, so it can be refused again or copied away.
    let before = fs.read_all(&log).unwrap();
    for _ in 0..2 {
        match Db::open(Arc::new(fs.clone()), Options { refuse_damaged_log: true, ..Options::default() }) {
            Err(Error::Corruption(what)) => assert!(what.contains("2 intact ones"), "{what}"),
            other => panic!("expected a corruption error, got {:?}", other.map(|_| "a database")),
        }
    }
    assert_eq!(fs.read_all(&log).unwrap(), before);

    let db = open(&fs, Options::default());
    assert_eq!(all(&db), vec![("a".to_string(), "1".to_string())]);
    assert_eq!(*db.recovery(), Recovery { batches: 1, dropped_bytes: end - second, stranded_batches: 2 });
    drop(db);

    // The damaged log is gone now, so the next open has nothing to report.
    let db = open(&fs, Options { refuse_damaged_log: true, ..Options::default() });
    assert_eq!(*db.recovery(), Recovery::default());
}

#[test]
fn a_write_cut_short_by_a_crash_is_not_taken_for_damage() {
    let mut torn = 0;
    for seed in 0..50 {
        let fs = SimFs::new(seed);
        let mut db = open(&fs, Options::default());
        db.put("kept", "1").unwrap();
        fs.crash_after(0);
        assert!(db.put("in flight", "2").is_err());
        drop(db);
        fs.crash();

        let db = open(&fs, Options { refuse_damaged_log: true, ..Options::default() });
        assert_eq!(db.get("kept").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.recovery().stranded_batches, 0);
        torn += (db.recovery().dropped_bytes > 0) as u32;
    }
    assert!(torn > 0, "some seeds should leave part of the write behind");
}

#[test]
fn open_clears_leftovers_from_interrupted_work_and_leaves_strangers_alone() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("a", "1").unwrap();
    drop(db);
    for name in ["000900.sst", "000901.wal", "MANIFEST.tmp", "notes.txt"] {
        fs.create(name).unwrap().append(b"left behind").unwrap();
    }
    let mut db = open(&fs, Options::default());
    let names = fs.list().unwrap();
    assert!(!names.iter().any(|name| name == "000900.sst" || name == "MANIFEST.tmp"), "{names:?}");
    assert!(names.contains(&"notes.txt".to_string()));
    assert_eq!(names.iter().filter(|name| name.ends_with(".wal")).count(), 1, "{names:?}");
    assert_eq!(db.get("a").unwrap(), Some(b"1".to_vec()));

    // File numbers are never reused, even ones only a leftover had claimed.
    db.put("b", "2").unwrap();
    db.flush().unwrap();
    assert!(tables(&fs).iter().all(|name| name.as_str() > "000901.sst"), "{:?}", tables(&fs));
}

#[test]
fn after_a_storage_failure_the_handle_reads_but_refuses_writes() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options::default());
    db.put("kept", "1").unwrap();
    fs.crash_after(0);
    assert!(matches!(db.put("lost", "2"), Err(Error::Io(_))));
    fs.disarm();
    assert!(matches!(db.put("later", "3"), Err(Error::Failed)));
    assert!(matches!(db.flush(), Err(Error::Failed)));
    assert_eq!(db.get("kept").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("lost").unwrap(), None);
}

#[test]
fn bloom_filters_can_be_turned_off() {
    let fs = SimFs::new(1);
    let mut db = open(&fs, Options { bloom_bits_per_key: 0, ..small_options(true) });
    for index in 0..300 {
        db.put(key(index), "v").unwrap();
    }
    db.flush().unwrap();
    assert!((0..300).all(|index| db.get(key(index)).unwrap().is_some()));
    assert!((300..400).all(|index| db.get(key(index)).unwrap().is_none()));
}

#[test]
fn a_real_directory_holds_the_data_between_runs() {
    let dir = std::env::temp_dir().join(format!("forge-db-engine-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let options = || Options { memtable_bytes: 4096, l0_compaction_trigger: 2, ..Options::default() };

    let mut db = Db::open_dir(&dir, options()).unwrap();
    for index in 0..500 {
        db.put(key(index), format!("value {index}")).unwrap();
    }
    for index in (0..500).step_by(3) {
        db.delete(key(index)).unwrap();
    }
    assert!(db.stats().compactions > 0);
    drop(db);

    let db = Db::open_dir(&dir, options()).unwrap();
    for index in 0..500 {
        let expected = (index % 3 != 0).then(|| format!("value {index}").into_bytes());
        assert_eq!(db.get(key(index)).unwrap(), expected, "key {index}");
    }
    assert_eq!(all(&db).len(), 333);
    db.verify().unwrap();
    drop(db);

    let names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.contains(&"MANIFEST".to_string()) && !names.contains(&"MANIFEST.tmp".to_string()), "{names:?}");
    assert_eq!(names.iter().filter(|name| name.ends_with(".wal")).count(), 1, "{names:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_directory_can_be_open_in_only_one_handle_at_a_time() {
    let dir = std::env::temp_dir().join(format!("forge-db-lock-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let mut db = Db::open_dir(&dir, Options::default()).unwrap();
    db.put("held", "yes").unwrap();

    // A second handle in the same process is refused, and so is another process.
    match Db::open_dir(&dir, Options::default()) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}"),
        Err(err) => panic!("expected a lock error, got {err}"),
        Ok(_) => panic!("a second handle opened a locked directory"),
    }
    let other = std::process::Command::new(env!("CARGO_BIN_EXE_forge-db")).arg(&dir).args(["get", "held"]).output().unwrap();
    assert!(!other.status.success());
    assert!(String::from_utf8_lossy(&other.stderr).contains("already open"), "{}", String::from_utf8_lossy(&other.stderr));

    // The refused attempts changed nothing, and closing the handle releases the lock.
    assert_eq!(db.get("held").unwrap(), Some(b"yes".to_vec()));
    drop(db);
    let db = Db::open_dir(&dir, Options::default()).unwrap();
    assert_eq!(db.get("held").unwrap(), Some(b"yes".to_vec()));
    drop(db);

    let names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    assert!(names.contains(&"LOCK".to_string()), "{names:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
