//! The crash simulator, run over many seeds in every durability mode.

use forgedb::torture::{run, run_many, Config, Report};

fn seeds() -> u64 {
    std::env::var("FORGEDB_SEEDS").ok().and_then(|value| value.parse().ok()).unwrap_or(150)
}

fn survive(config: Config) -> Report {
    let report = run_many(0..seeds(), &config).unwrap_or_else(|problem| panic!("{problem}"));
    assert!(report.crashes > seeds(), "the workload should be interrupted many times: {report:?}");
    assert!(report.crashes_in_recovery > 0, "some crashes should land inside recovery: {report:?}");
    assert!(report.flushes > seeds() && report.compactions > seeds(), "{report:?}");
    assert!(report.deepest_level >= 2, "the workload should reach deeper levels: {report:?}");
    report
}

#[test]
fn synced_writes_survive_every_crash() {
    let report = survive(Config::default());
    assert_eq!(report.unsynced_lost, 0, "an acknowledged write was lost: {report:?}");
    assert!(report.in_flight_kept > 0 && report.in_flight_lost > 0, "both fates of an in-flight write should occur: {report:?}");
}

#[test]
fn synced_writes_survive_on_a_disk_that_never_tears() {
    let report = survive(Config { torn_writes: false, ..Config::default() });
    assert_eq!(report.unsynced_lost, 0);
}

#[test]
fn unsynced_writes_lose_only_a_suffix() {
    let report = survive(Config { sync_writes: false, ..Config::default() });
    assert!(report.unsynced_lost > 0, "with syncing off some acknowledged writes should be lost: {report:?}");
}

#[test]
fn unsynced_writes_lose_only_a_suffix_on_a_disk_that_never_tears() {
    survive(Config { sync_writes: false, torn_writes: false, ..Config::default() });
}

#[test]
fn crashes_packed_close_together_are_survived() {
    // A crash every few storage operations: most of the time is spent in recovery.
    let config = Config { max_gap: 6, ops: 150, ..Config::default() };
    let report = run_many(0..seeds(), &config).unwrap_or_else(|problem| panic!("{problem}"));
    assert!(report.crashes_in_recovery > report.crashes, "{report:?}");
}

#[test]
fn runs_are_reproducible_from_the_seed() {
    let config = Config::default();
    assert_eq!(run(42, &config), run(42, &config));
    assert_ne!(run(42, &config), run(43, &config));
}

// The checker has to be able to fail. Give it a disk that lies about syncing and it must notice.

fn caught(config: Config) -> usize {
    (0..40).filter(|&seed| run(seed, &config).is_err()).count()
}

#[test]
fn a_disk_that_ignores_file_syncs_is_caught() {
    assert_eq!(caught(Config { ignore_file_sync: true, ..Config::default() }), 40);
}

#[test]
fn a_disk_that_ignores_directory_syncs_is_caught() {
    assert_eq!(caught(Config { ignore_dir_sync: true, ..Config::default() }), 40);
}
