use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn scan(home: &Path, day: &str) -> Value {
    let state = home.join("state");
    let run = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .env("HOME", home)
        .env("TZ", "UTC")
        .args(["codex", day])
        .arg(&state)
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(!state.join("usage.json").exists());
    assert!(!state.join("collector.lock").exists());
    serde_json::from_slice(&run.stdout).unwrap()
}

#[test]
fn only_local_history_is_returned_and_bad_archives_do_not_erase_a_day() {
    let scratch = tempdir().unwrap();
    let home = scratch.path();
    let data = home.join(".codex/sessions");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir(home.join("state")).unwrap();
    let line = r#"{"type":"token_usage_record","timestamp":"2026-02-10T13:00:00Z","payload":{"usage":{"total_tokens":19}}}"#;
    let now = "2026-02-10T15:00:00Z";
    let first = data.join("one.jsonl");
    fs::write(&first, line).unwrap();
    let second = data.join("two.jsonl");
    fs::write(&second, line).unwrap();
    fs::write(data.join("one.jsonl.zst"), "duplicate").unwrap();
    assert_eq!(scan(home, now)["today"]["tokens"], 38);
    assert_eq!(scan(home, now)["scan"]["files_cached"], 2);
    fs::remove_file(second).unwrap();
    fs::write(data.join("two.jsonl.zst"), "incomplete").unwrap();
    let incomplete = scan(home, now);
    assert_eq!(incomplete["today"]["tokens"], 38);
    assert_eq!(incomplete["coverage_days"], 0);
    assert!(incomplete["note"]
        .as_str()
        .unwrap()
        .contains("Incomplete history"));
    fs::remove_file(data.join("two.jsonl.zst")).unwrap();
    assert_eq!(scan(home, now)["today"]["tokens"], 19);
    assert_eq!(scan(home, now)["coverage_days"], 30);
}
