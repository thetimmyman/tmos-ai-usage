//! Exercise the same bounded command used by the Pi extension.
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

fn observe(root: &Path, input: &[u8]) -> bool {
    let writer = option_env!("CARGO_BIN_EXE_pi-turn-writer").expect("native Pi writer");
    let mut process = Command::new(writer)
        .arg(root)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(input).unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    output.status.success()
}

fn sample() -> Value {
    json!({
        "task_id": format!("pi:{}", "a".repeat(64)),
        "event_id": format!("pi-turn:{}", "b".repeat(64)),
        "provider":"clinepass", "occurred_at":"2026-01-10T16:30:15.123Z",
        "assistant_error":false, "errors":0
    })
}

#[test]
fn preserves_pending_history_and_uses_the_later_time_across_offsets() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("events");
    let log = root.join(format!("pi-{}.jsonl", "a".repeat(64)));
    let sidecar = log.with_extension("jsonl.assistant-errors.json");
    let mut row = sample();
    assert!(observe(&root, row.to_string().as_bytes()));
    let initial = fs::read(&log).unwrap();
    row["assistant_error"] = json!(true);
    for _ in 0..2 {
        assert!(observe(&root, row.to_string().as_bytes()));
    }
    assert_eq!(initial, fs::read(&log).unwrap());
    let details: Value = serde_json::from_slice(&fs::read(&sidecar).unwrap()).unwrap();
    assert_eq!(details["event_ids"], json!([row["event_id"]]));
    assert_eq!(details["kind"], "pi_assistant_errors_not_verified_upstream");
    row["assistant_error"] = json!(false);
    row["occurred_at"] = json!("2026-01-10T19:00:00+03:00");
    row["event_id"] = json!(format!("pi-turn:{}", "c".repeat(64)));
    assert!(observe(&root, row.to_string().as_bytes()));
    let events: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["type"], "task_registered");
    for event in &events[1..] {
        assert_eq!(event["type"], "turns_recorded");
        assert_eq!(event["errors"], 0);
        assert_eq!(event["occurred_at"], "2026-01-10T16:30:15.123000Z");
    }
    for p in [&root, &sidecar, &log, &log.with_extension("jsonl.lock")] {
        assert_eq!(fs::metadata(p).unwrap().mode() & 0o077, 0);
    }
}

#[test]
fn rejects_untrusted_input_and_preserves_unsafe_files() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("events");
    for (key, value) in [
        ("provider", json!("other")),
        ("errors", json!(false)),
        ("errors", json!(1)),
        ("occurred_at", json!("2026-01-01T00:00:00")),
        ("assistant_error", json!(0)),
        ("task_id", json!("pi:../x")),
        ("unexpected", json!("private")),
    ] {
        let mut row = sample();
        row[key] = value;
        assert!(!observe(&root, row.to_string().as_bytes()));
    }
    let valid = sample().to_string();
    let large = format!("{valid:4097}");
    assert!(!observe(&root, large.as_bytes()));
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let log = root.join(format!("pi-{}.jsonl", "a".repeat(64)));
    let target = scratch.path().join("target");
    fs::write(&target, b"").unwrap();
    symlink(&target, &log).unwrap();
    assert!(!observe(&root, valid.as_bytes()));
    assert!(log.is_symlink());
    assert_eq!(fs::metadata(&target).unwrap().len(), 0);
    fs::remove_file(&log).unwrap();
    fs::write(&log, b"").unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!observe(&root, valid.as_bytes()));
    assert_eq!(fs::metadata(&log).unwrap().len(), 0);
}
