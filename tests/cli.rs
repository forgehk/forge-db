//! The command line, run as a real process against a real directory.

use std::path::PathBuf;
use std::process::{Command, Output};

fn forge_db(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forge-db")).args(args).output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn scratch(name: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("forge-db-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let text = dir.to_str().unwrap().to_string();
    (dir, text)
}

#[test]
fn a_shell_session_keeps_its_data_between_commands() {
    let (dir, d) = scratch("shell");
    for (key, value) in [("fruit/apple", "red"), ("fruit/banana", "yellow"), ("veg/kale", "green")] {
        assert!(forge_db(&[&d, "put", key, value]).status.success());
    }
    assert!(forge_db(&[&d, "del", "fruit/apple"]).status.success());

    assert_eq!(stdout(&forge_db(&[&d, "get", "fruit/banana"])), "yellow\n");
    let missing = forge_db(&[&d, "get", "fruit/apple"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("not found"));

    assert_eq!(stdout(&forge_db(&[&d, "scan"])), "fruit/banana\tyellow\nveg/kale\tgreen\n");
    assert_eq!(stdout(&forge_db(&[&d, "scan", "--from", "veg/"])), "veg/kale\tgreen\n");
    assert_eq!(stdout(&forge_db(&[&d, "scan", "--to", "veg/"])), "fruit/banana\tyellow\n");
    assert_eq!(stdout(&forge_db(&[&d, "scan", "--limit", "1"])), "fruit/banana\tyellow\n");

    assert!(forge_db(&[&d, "compact"]).status.success());
    let check = forge_db(&[&d, "check"]);
    assert!(check.status.success());
    assert!(stdout(&check).starts_with("ok: 2 entries in 1 tables"), "{}", stdout(&check));
    assert!(stdout(&forge_db(&[&d, "stats"])).contains("level 1"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_benchmark_runs_and_checks_its_own_results() {
    let (dir, d) = scratch("bench");
    let output = forge_db(&[&d, "bench", "--keys", "3000", "--value-bytes", "40"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = stdout(&output);
    for line in ["write", "read hit", "read miss", "scan"] {
        assert!(text.contains(line), "{text}");
    }
    let again = forge_db(&[&d, "bench", "--keys", "10"]);
    assert!(!again.status.success(), "the benchmark must not write into a directory that has data");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_crash_simulator_reports_from_the_command_line() {
    let output = forge_db(&["torture", "--seeds", "5", "--ops", "200"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = stdout(&output);
    assert!(text.contains("power cuts during recovery") && text.contains("no violation"), "{text}");
    assert!(text.contains("       0 acknowledged writes lost"), "{text}");
}

#[test]
fn bad_usage_fails_with_help() {
    assert!(stdout(&forge_db(&[])).contains("usage:"));
    let (dir, d) = scratch("usage");
    let output = forge_db(&[&d, "frobnicate"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown command"));
    assert!(!forge_db(&["torture", "--seeds"]).status.success());
    let _ = std::fs::remove_dir_all(dir);
}
