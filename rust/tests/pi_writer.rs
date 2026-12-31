//! Exercise the same bounded command used by the Pi extension.
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

fn observe(root: &Path, input: &[u8]) -> bool {
    let mut process = Command::new(env!("CARGO_BIN_EXE_pi-turn-writer"))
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

#[test]
fn resumes_a_legacy_export_and_stops_at_both_limits() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let log = root.join(format!("pi-{}.jsonl", "a".repeat(64)));
    let item = sample();
    let started = json!({
        "type": "task_registered", "task_id":item["task_id"],
        "event_id":format!("{}:registered",item["task_id"].as_str().unwrap()),
        "provider":item["provider"], "cohort":"pi-observed-provider-session",
        "started_at":item["occurred_at"]
    });
    let mut history = format!("{started}\n");
    for n in 0..4998 {
        let event = json!({
            "type":"turns_recorded", "task_id":item["task_id"],
            "event_id":format!("pi-turn:{n:064x}"), "turns":1,
            "errors":0,"occurred_at":item["occurred_at"]
        });
        history.push_str(&format!("{event}\n"));
    }
    fs::write(&log, &history).unwrap();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(observe(root, item.to_string().as_bytes()));
    let full = fs::read_to_string(&log).unwrap();
    assert!(full.starts_with(&history));
    assert_eq!(full.lines().count(), 5000);
    assert!(observe(root, item.to_string().as_bytes()));
    let mut next = item;
    next["event_id"] = json!(format!("pi-turn:{}", "d".repeat(64)));
    assert!(!observe(root, next.to_string().as_bytes()));
    assert_eq!(fs::read_to_string(&log).unwrap(), full);
    let too_large = vec![b' '; 2 * 1024 * 1024 + 1];
    fs::write(&log, &too_large).unwrap();
    assert!(!observe(root, next.to_string().as_bytes()));
    assert_eq!(fs::read(&log).unwrap(), too_large);
}

#[test]
fn setup_requires_an_executable_in_both_managed_and_copied_extensions() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = tmp.path();
    let plugin = root.join("plugin");
    let bundle = plugin.join("integration/pi");
    let installed = root.join("agent/extensions/tmos-ai-usage");
    fs::create_dir_all(&bundle).unwrap();
    for (name, fallback) in [
        (
            "package.json",
            r#"{"name":"tmos-ai-usage","main":"index.js"}"#,
        ),
        ("index.js", "// synthetic entrypoint\n"),
        ("observer.js", "// synthetic observer\n"),
    ] {
        let dest = bundle.join(name);
        let live = Path::new("../integration/pi").join(name);
        let legacy = Path::new("../old/integration/pi").join(name);
        if live.is_file() {
            fs::copy(&live, &dest).unwrap();
        } else if legacy.is_file() {
            fs::copy(&legacy, &dest).unwrap();
        } else {
            fs::write(&dest, fallback).unwrap();
        }
    }
    let writer = bundle.join("pi-turn-writer");
    fs::write(&writer, b"fixture").unwrap();
    let invoke = |action: &str, success: bool| {
        let result = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
            .args([action, "--state-dir"])
            .arg(root.join("state"))
            .arg("--plugin-dir")
            .arg(&plugin)
            .env("HOME", root)
            .env("PI_CODING_AGENT_DIR", root.join("agent"))
            .output()
            .unwrap();
        assert_eq!(result.status.success(), success, "{result:?}");
        assert!(result.stderr.is_empty(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let present = || invoke("status", true)["pi_observer"]["installed"] == true;
    invoke("install-pi-observer", false);
    assert!(!installed.is_symlink());
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o755)).unwrap();
    invoke("install-pi-observer", true);
    assert!(present());
    fs::remove_file(&writer).unwrap();
    assert!(!present());
    invoke("remove-pi-observer", true);
    assert!(!installed.is_symlink());
    fs::write(&writer, b"fixture").unwrap();
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(&installed).unwrap();
    for entry in fs::read_dir(&bundle).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), installed.join(entry.file_name())).unwrap();
    }
    assert!(present());
    fs::set_permissions(
        installed.join("pi-turn-writer"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(!present());
}
