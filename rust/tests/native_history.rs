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

#[test]
fn extra_claude_account_uses_its_own_root_and_reuses_the_shared_cache() {
    let home = tempdir().unwrap();
    let state = home.path().join("state");
    let primary = home.path().join(".claude/projects");
    let projects = home.path().join("another profile/projects");
    for dir in [&state, &primary, &projects] {
        fs::create_dir_all(dir).unwrap();
    }
    let line = r#"{"timestamp":"2026-02-10T12:00:00Z","message":{"usage":{"input_tokens":23}}}"#;
    fs::write(primary.join("primary.jsonl"), line).unwrap();
    fs::write(projects.join("secondary.jsonl"), line).unwrap();
    let run = |kind: &str, id: &str| {
        Command::new(env!("CARGO_BIN_EXE_usage-stats"))
            .env("HOME", home.path())
            .env("TZ", "UTC")
            .args([kind, "2026-02-10T15:00:00Z"])
            .arg(&state)
            .args(["--account", id, "--root"])
            .arg(&projects)
            .output()
            .unwrap()
    };
    for id in ["../escape", "codex", "claude-code", "not an id", ""] {
        assert!(!run("claude-code", id).status.success());
    }
    assert!(!run("codex", "alternate").status.success());
    assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    let collect = || {
        let out = run("claude-code", "alternate");
        assert!(out.status.success(), "{:?}", out.stderr);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let first = collect();
    assert_eq!(first["today"]["tokens"], 23);
    assert_eq!(first["scan"]["files_scanned"], 1);
    assert!(state.join("daily-alternate.json").is_file());
    assert!(!state.join("daily-claude-code.json").exists());
    let cache = state.join("stats-cache.json");
    let encoded = fs::read(&cache).unwrap();
    assert_eq!(encoded.iter().filter(|&&c| c == b'\n').count(), 1);
    assert!(serde_json::from_slice::<Value>(&encoded).is_ok());
    let file = fs::File::open(&cache).unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    let warm = collect();
    assert_eq!(warm["today"], first["today"]);
    assert_eq!(warm["scan"]["files_cached"], 1);
    assert_eq!(warm["scan"]["files_scanned"], 0);
    let mtime = fs::metadata(&cache).unwrap().modified().unwrap();
    assert_eq!(mtime, std::time::UNIX_EPOCH);
}
