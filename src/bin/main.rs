//! Command line for forge-db: a small shell over one database directory, a
//! benchmark, and the crash simulator.

use std::process::ExitCode;
use std::time::Instant;

use forgedb::torture::{self, Config, Report};
use forgedb::util::Rng;
use forgedb::{Db, Options, Stats};

const USAGE: &str = "\
forge-db: an embedded LSM-tree key-value store

usage:
  forge-db <dir> put <key> <value>
  forge-db <dir> get <key>
  forge-db <dir> del <key>
  forge-db <dir> scan [--from KEY] [--to KEY] [--limit N]
  forge-db <dir> stats
  forge-db <dir> compact            merge everything into one level
  forge-db <dir> check              read every block and verify checksums and ordering
  forge-db <dir> bench [--keys N] [--value-bytes N] [--sync]
  forge-db torture [--seeds N] [--first-seed N] [--ops N] [--no-sync] [--no-torn]
                                    run the crash simulator and report what it saw
";

type Outcome = Result<(), String>;

/// Pull `--name value` out of the arguments, if present.
fn option<T: std::str::FromStr>(args: &mut Vec<String>, name: &str) -> Result<Option<T>, String> {
    let Some(at) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if at + 1 >= args.len() {
        return Err(format!("{name} needs a value"));
    }
    let value = args.remove(at + 1);
    args.remove(at);
    value.parse().map(Some).map_err(|_| format!("{name}: cannot use {value:?}"))
}

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    match args.iter().position(|arg| arg == name) {
        Some(at) => {
            args.remove(at);
            true
        }
        None => false,
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn print_stats(stats: &Stats) {
    println!("memtable  {:>8} entries  {:>12} bytes", stats.memtable_entries, stats.memtable_bytes);
    for (level, info) in stats.levels.iter().enumerate().filter(|(_, info)| info.tables > 0) {
        println!("level {level}   {:>8} entries  {:>12} bytes  {:>4} tables", info.entries, info.bytes, info.tables);
    }
}

fn shell(dir: &str, mut args: Vec<String>) -> Outcome {
    let fail = |err: forgedb::Error| err.to_string();
    let command = if args.is_empty() { String::new() } else { args.remove(0) };
    if command == "bench" {
        return bench(dir, args);
    }
    let mut db = Db::open_dir(dir, Options::default()).map_err(fail)?;
    match (command.as_str(), args.len()) {
        ("put", 2) => db.put(&args[0], &args[1]).map_err(fail),
        ("del", 1) => db.delete(&args[0]).map_err(fail),
        ("get", 1) => match db.get(&args[0]).map_err(fail)? {
            Some(value) => {
                println!("{}", text(&value));
                Ok(())
            }
            None => Err("not found".into()),
        },
        ("scan", _) => {
            let from: String = option(&mut args, "--from")?.unwrap_or_default();
            let to: Option<String> = option(&mut args, "--to")?;
            let limit: usize = option(&mut args, "--limit")?.unwrap_or(usize::MAX);
            for entry in db.scan(&from, to.as_deref().map(str::as_bytes)).take(limit) {
                let (key, value) = entry.map_err(fail)?;
                println!("{}\t{}", text(&key), text(&value));
            }
            Ok(())
        }
        ("stats", 0) => {
            print_stats(&db.stats());
            Ok(())
        }
        ("compact", 0) => {
            let before = db.stats().table_bytes();
            db.compact().map_err(fail)?;
            println!("{before} bytes of tables before, {} after", db.stats().table_bytes());
            Ok(())
        }
        ("check", 0) => {
            let entries = db.verify().map_err(fail)?;
            println!("ok: {entries} entries in {} tables", db.stats().levels.iter().map(|level| level.tables).sum::<usize>());
            Ok(())
        }
        _ => Err(format!("unknown command\n\n{USAGE}")),
    }
}

fn rate(count: u64, start: Instant) -> String {
    let seconds = start.elapsed().as_secs_f64().max(1e-9);
    format!("{:>10.0} per second  ({:.2}s)", count as f64 / seconds, seconds)
}

fn bench(dir: &str, mut args: Vec<String>) -> Outcome {
    let fail = |err: forgedb::Error| err.to_string();
    let keys: u64 = option(&mut args, "--keys")?.unwrap_or(200_000);
    let value_bytes: usize = option(&mut args, "--value-bytes")?.unwrap_or(100);
    let sync_writes = flag(&mut args, "--sync");
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(format!("{dir} is not empty; the benchmark wants a fresh directory"));
    }
    let key = |index: u64| format!("key{index:012}");
    let mut db = Db::open_dir(dir, Options { sync_writes, ..Options::default() }).map_err(fail)?;
    let mut rng = Rng::new(1);
    let value = vec![b'v'; value_bytes];
    println!("{keys} keys, {value_bytes} byte values, log sync {}", if sync_writes { "on" } else { "off" });

    // Insert in a scrambled order, so compaction has real merging to do.
    let step = (0x9E37_79B9_7F4A_7C15u64 % keys.max(1)) | 1;
    let coprime = (0..).map(|bump| step + 2 * bump).find(|&candidate| gcd(candidate, keys) == 1).unwrap_or(1);
    let start = Instant::now();
    for index in 0..keys {
        db.put(key(index.wrapping_mul(coprime) % keys), &value).map_err(fail)?;
    }
    println!("write        {}", rate(keys, start));

    let reads = keys.min(200_000);
    let start = Instant::now();
    for _ in 0..reads {
        if db.get(key(rng.below(keys))).map_err(fail)?.is_none() {
            return Err("a key that was written is missing".into());
        }
    }
    println!("read hit     {}", rate(reads, start));

    // Absent keys that sort between present ones, so only the Bloom filters can rule them out.
    let start = Instant::now();
    for _ in 0..reads {
        if db.get(format!("{}x", key(rng.below(keys)))).map_err(fail)?.is_some() {
            return Err("a key that was never written was found".into());
        }
    }
    println!("read miss    {}", rate(reads, start));

    let start = Instant::now();
    let mut seen = 0;
    for entry in db.scan("", None) {
        entry.map_err(fail)?;
        seen += 1;
    }
    println!("scan         {}", rate(seen, start));
    if seen != keys {
        return Err(format!("the scan returned {seen} entries, expected {keys}"));
    }
    let stats = db.stats();
    println!("{} flushes, {} compactions, {} tables moved without rewriting", stats.flushes, stats.compactions, stats.tables_moved);
    print_stats(&stats);
    Ok(())
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn torture(mut args: Vec<String>) -> Outcome {
    let seeds: u64 = option(&mut args, "--seeds")?.unwrap_or(200);
    let first: u64 = option(&mut args, "--first-seed")?.unwrap_or(0);
    let mut config = Config::default();
    if let Some(ops) = option(&mut args, "--ops")? {
        config.ops = ops;
    }
    config.sync_writes = !flag(&mut args, "--no-sync");
    config.torn_writes = !flag(&mut args, "--no-torn");
    if let Some(extra) = args.first() {
        return Err(format!("unknown option {extra}\n\n{USAGE}"));
    }

    let start = Instant::now();
    let mut total = Report::default();
    for seed in first..first + seeds {
        total.add(&torture::run(seed, &config)?);
    }
    println!(
        "{seeds} seeds, {} operations each, log sync {}, torn writes {}",
        config.ops,
        if config.sync_writes { "on" } else { "off" },
        if config.torn_writes { "on" } else { "off" }
    );
    println!("  {:>8} writes acknowledged, {} reads checked against the model", total.writes, total.reads);
    println!("  {:>8} power cuts while running", total.crashes);
    println!("  {:>8} power cuts during recovery", total.crashes_in_recovery);
    println!("  {:>8} in-flight writes kept, {} lost", total.in_flight_kept, total.in_flight_lost);
    println!("  {:>8} acknowledged writes lost", total.unsynced_lost);
    println!("  {:>8} flushes, {} compactions, deepest level {}", total.flushes, total.compactions, total.deepest_level);
    println!("no violation in {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("torture") => torture(args.split_off(1)),
        Some(_) => {
            let dir = args.remove(0);
            shell(&dir, args)
        }
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("forge-db: {problem}");
            ExitCode::FAILURE
        }
    }
}
