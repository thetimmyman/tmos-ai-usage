//! End-to-end tests for the `pilotdeck-import` binary and PilotDeck importer rules.

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("collector")
        .join("fixtures")
        .join("pilotdeck")
}

fn jsonl(records: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for rec in records {
        out.extend_from_slice(rec.to_string().as_bytes());
        out.push(b'\n');
    }
    out
}

fn run_cli(args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
    let out = Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
        .args(args)
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), out.stdout, out.stderr)
}

#[test]
fn cli_imports_fixture_writes_private_ledger_and_summary_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("private/ledger.json");
    let summary = dir.path().join("private/summary.json");
    let alpha = fixtures_dir().join("session-alpha.jsonl");

    let (code, stdout, stderr) = run_cli(&[
        "--log",
        alpha.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--summary",
        summary.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    assert!(stderr.is_empty());

    let report: Value = serde_json::from_slice(&stdout).unwrap();
    let summary_doc: Value = serde_json::from_slice(&fs::read(&summary).unwrap()).unwrap();
    assert_eq!(report["ledger"], summary_doc);
    assert_eq!(summary_doc["coverage"]["sessions"], 1);
    assert_eq!(summary_doc["coverage"]["complete"], false);
    assert_eq!(summary_doc["totals"]["records"], 9);
    assert_eq!(summary_doc["totals"]["hidden_calls"], 6);
    assert_eq!(summary_doc["totals"]["input_tokens"]["sum"], 2010);
    assert!(summary_doc["note"]
        .as_str()
        .unwrap()
        .contains("not observable"));

    assert_eq!(
        fs::symlink_metadata(dir.path().join("private"))
            .unwrap()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(fs::symlink_metadata(&ledger).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::symlink_metadata(&summary).unwrap().mode() & 0o777,
        0o600
    );

    // Determinism across independent ledgers.
    let ledger_b = dir.path().join("other.json");
    let (code_b, stdout_b, _) = run_cli(&[
        "--log",
        alpha.to_str().unwrap(),
        "--ledger",
        ledger_b.to_str().unwrap(),
    ]);
    assert_eq!(code_b, 0);
    assert_eq!(stdout, stdout_b);
}

#[test]
fn cli_refuses_summary_overwriting_source_or_ledger_and_names_missing_log() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger.json");
    let alpha = fixtures_dir().join("session-alpha.jsonl");

    let (code, _, stderr) = run_cli(&[
        "--log",
        alpha.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--summary",
        alpha.to_str().unwrap(),
    ]);
    assert_eq!(code, 2);
    assert!(String::from_utf8_lossy(&stderr).contains("must not overwrite"));

    let (code2, _, _) = run_cli(&[
        "--log",
        alpha.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--summary",
        ledger.to_str().unwrap(),
    ]);
    assert_eq!(code2, 2);

    let missing = dir.path().join("absent.jsonl");
    let (code3, _, stderr3) = run_cli(&[
        "--log",
        missing.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
    ]);
    assert_eq!(code3, 2);
    assert!(String::from_utf8_lossy(&stderr3).contains("cannot read absent.jsonl"));
}

#[test]
fn cli_strict_refuses_truncated_log_without_creating_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("ledger.json");
    let truncated = fixtures_dir().join("session-truncated.jsonl");

    let (code, _, stderr) = run_cli(&[
        "--log",
        truncated.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--strict",
    ]);
    assert_eq!(code, 2);
    assert!(String::from_utf8_lossy(&stderr).contains("TRUNCATED_JSON_AT_EOF"));
    assert!(!ledger.exists());
}

#[test]
fn cli_reads_driver_and_egress_together_and_handles_labelled_and_declared_calls() {
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver.jsonl");
    let egress = dir.path().join("egress.jsonl");
    let ledger = dir.path().join("ledger.json");

    fs::write(
        &driver,
        jsonl(&[
            json!({"at":"2026-08-10T12:00:00.000Z","kind":"event","sessionKey":"sess-k","seq":0,"final":false,"event":{"type":"turn_started","runId":"rk-1"}}),
            json!({"at":"2026-08-10T12:00:00.500Z","kind":"event","sessionKey":"sess-k","seq":1,"final":false,"event":{"type":"judge_completed","model":"judge-m","usage":{"inputTokens":40,"outputTokens":4}}}),
            json!({"at":"2026-08-10T12:00:01.000Z","kind":"event","sessionKey":"sess-k","seq":2,"final":false,"event":{"type":"model_request_started","model":"main-m","provider":"ep","runId":"rk-1"}}),
            json!({"at":"2026-08-10T12:00:05.000Z","kind":"call","call_type":"user_direct","sessionKey":"sess-k","callId":"c-1","usage":{"inputTokens":100,"outputTokens":10}}),
            json!({"at":"2026-08-10T12:00:10.000Z","kind":"event","sessionKey":"sess-k","seq":3,"final":true,"event":{"type":"turn_completed","runId":"rk-1","finishReason":"completed","usage":{"inputTokens":100,"outputTokens":10}}}),
        ]),
    )
    .unwrap();
    fs::write(
        &egress,
        jsonl(&[
            json!({"at":"2026-08-10T12:00:00.300Z","port":9931,"method":"POST","path":"/v1/chat/completions","call_type":"memory_fetch","label_source":"response_format","model":"mem-m"}),
            json!({"at":"2026-08-10T12:00:01.020Z","port":9931,"method":"POST","path":"/v1/chat/completions"}),
            json!({"at":"2026-08-10T12:00:16.400Z","port":9931,"method":"POST","path":"/v1/chat/completions","body":"unread"}),
            json!({"at":"2026-08-10T12:00:25.000Z","port":9931,"method":"POST","path":"/v1/chat/completions","call_type":"title_generation","label_source":"metadata.purpose","model":"title-m"}),
        ]),
    )
    .unwrap();

    let (code, stdout, stderr) = run_cli(&[
        "--log",
        driver.to_str().unwrap(),
        "--log",
        egress.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    let report: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(report["receipt"]["egress_matched_to_gateway"], 1);
    assert_eq!(report["receipt"]["labelled_user_direct"], 1);
    assert_eq!(report["receipt"]["user_turns"], 1);
    assert_eq!(report["receipt"]["hidden_calls_detected"], 4);
    assert_eq!(report["receipt"]["input_tokens"], 140);
    assert_eq!(report["receipt"]["output_tokens"], 14);

    let stored: Value = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
    let rows = stored["records"].as_array().unwrap();
    let mem = rows
        .iter()
        .find(|r| r["call_type"] == "memory_fetch")
        .unwrap();
    assert_eq!(mem["model"], "mem-m");
    assert_eq!(mem["model_source"], "driver");
    assert_eq!(mem["label_source"], "response_format");

    let unread = rows
        .iter()
        .find(|r| r["call_type"] == "hidden_call")
        .unwrap();
    assert!(unread["model"].is_null());
}

#[test]
fn cli_handles_appended_log_declared_only_user_call_and_refuses_symlink_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let alpha = fixtures_dir().join("session-alpha.jsonl");
    let raw = fs::read_to_string(&alpha).unwrap();
    let all_lines: Vec<&str> = raw.lines().collect();

    let growing = dir.path().join("growing.jsonl");
    let ledger = dir.path().join("ledger.json");
    fs::write(
        &growing,
        format!("{}\n", all_lines[..all_lines.len() - 2].join("\n")),
    )
    .unwrap();
    let (c1, out1, _) = run_cli(&[
        "--log",
        growing.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
    ]);
    assert_eq!(c1, 0);
    let r1: Value = serde_json::from_slice(&out1).unwrap();
    assert_eq!(r1["receipt"]["records_new"], 7);
    assert_eq!(r1["receipt"]["turns_without_usage"], 1);

    fs::write(&growing, &raw).unwrap();
    let (c2, out2, _) = run_cli(&[
        "--log",
        growing.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
    ]);
    assert_eq!(c2, 0);
    let r2: Value = serde_json::from_slice(&out2).unwrap();
    assert_eq!(r2["receipt"]["records_new"], 2);
    assert_eq!(r2["receipt"]["records_known"], 7);
    assert_eq!(r2["receipt"]["turns_without_usage"], 0);
    assert_eq!(r2["receipt"]["records_in_ledger"], 9);

    // Declared user_direct without gateway turns still counts.
    let declared_only = dir.path().join("declared.jsonl");
    let ledger_d = dir.path().join("declared-ledger.json");
    fs::write(
        &declared_only,
        jsonl(&[json!({
            "at": "2026-08-11T10:00:05.000Z",
            "kind": "call",
            "call_type": "user_direct",
            "sessionKey": "sess-d",
            "callId": "call-d",
            "usage": {"inputTokens": 77, "outputTokens": 11}
        })]),
    )
    .unwrap();
    let (c3, out3, _) = run_cli(&[
        "--log",
        declared_only.to_str().unwrap(),
        "--ledger",
        ledger_d.to_str().unwrap(),
    ]);
    assert_eq!(c3, 0);
    let r3: Value = serde_json::from_slice(&out3).unwrap();
    assert_eq!(r3["receipt"]["user_turns"], 1);
    assert_eq!(r3["receipt"]["labelled_user_direct"], 0);

    // Ledger symlink is refused.
    let real_target = dir.path().join("target.json");
    fs::write(&real_target, b"{}").unwrap();
    fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
    let link_ledger = dir.path().join("link-ledger.json");
    symlink(&real_target, &link_ledger).unwrap();
    let (c4, _, _) = run_cli(&[
        "--log",
        declared_only.to_str().unwrap(),
        "--ledger",
        link_ledger.to_str().unwrap(),
    ]);
    assert_eq!(c4, 2);
    assert_eq!(fs::read(&real_target).unwrap(), b"{}");

    // Ensure session_id never attributes bare egress without turn windows.
    let bare_egress = dir.path().join("bare-egress.jsonl");
    let ledger_e = dir.path().join("egress-ledger.json");
    fs::write(
        &bare_egress,
        jsonl(&[json!({"at":"2026-08-11T10:00:00.000Z","port":9931,"method":"POST","path":"/v1/chat/completions"})]),
    )
    .unwrap();
    let (c5, out5, _) = run_cli(&[
        "--log",
        bare_egress.to_str().unwrap(),
        "--ledger",
        ledger_e.to_str().unwrap(),
        "--session-id",
        "sess-only-driver",
    ]);
    assert_eq!(c5, 0);
    let r5: Value = serde_json::from_slice(&out5).unwrap();
    assert_eq!(r5["receipt"]["records_in_ledger"], 0);
    assert_eq!(r5["receipt"]["egress_unattributed"], 1);
}

#[test]
fn cli_handles_unsessioned_with_session_per_log_and_custom_windows() {
    let dir = tempfile::tempdir().unwrap();
    let unsess = fixtures_dir().join("session-unsessioned.jsonl");
    let ledger = dir.path().join("ledger.json");

    let (code, stdout, stderr) = run_cli(&[
        "--log",
        unsess.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--session-per-log",
        "--hidden-window-seconds",
        "60",
        "--match-window-ms",
        "500",
    ]);
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&stderr));
    let report: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(report["receipt"]["lines_rejected"], 0);
    assert_eq!(report["receipt"]["user_turns"], 1);
    assert_eq!(report["receipt"]["egress_matched_to_gateway"], 1);

    let stored: Value = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
    assert_eq!(stored["records"][0]["session_id"], "session-unsessioned");
}

#[test]
fn cli_rejects_negative_hidden_window() {
    let dir = tempfile::tempdir().unwrap();
    let unsess = fixtures_dir().join("session-unsessioned.jsonl");
    let ledger = dir.path().join("ledger.json");
    let (code, _, _) = run_cli(&[
        "--log",
        unsess.to_str().unwrap(),
        "--ledger",
        ledger.to_str().unwrap(),
        "--hidden-window-seconds=-1",
    ]);
    assert_eq!(code, 2);
    assert!(!Path::new(&ledger).exists());
}
