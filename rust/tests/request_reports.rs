#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::{Command, Output},
};

fn run(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .args(["reports", "2026-12-30T12:00:00Z"])
        .arg(dir)
        .output()
        .unwrap()
}

#[test]
fn request_summary_matches_importer_and_detects_stale_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ledger = dir.join("request-ledger.json");
    let export = dir.join("input.json");
    let published = dir.join("request-summary.json");
    for batch in 0..=3 {
        let mut items = Vec::new();
        for i in 0..batch * 17 {
            let mut r = json!({
                "category":"inference", "workspaceID":format!("account-{}",i%2),
                "id": format!("log-{i}"), "requestID":"repeat", "startedAt":1000+i,
                "provider":"upstream", "product":"plan", "model":format!("model-{}", i%3),
                "app": if i%2==0 {Some("console")} else {None},
                "outcome":"succeeded", "statusCode": if i%5==0 {500} else {200},
                "inputTokens":i, "cacheReadTokens":0, "durationMs": 500-i,
                "cost": if i%3==0 {1e12} else {0.00001}, "requestHeaders":{"private":"absent-fixture"}
            });
            if i % 3 == 1 {
                r["attempts"] = json!([]);
                r["timeToFirstTokenMs"] = json!(i);
            } else if i % 3 == 2 {
                r["attempts"] = json!([Some(429), Some(500), Some(200), None]
                    .map(|status| json!({"provider":"upstream","model":"a","statusCode":status})));
            }
            items.push(r);
        }
        let raw = json!({"items":items,"truncated":batch==2,"until":if batch==0 {None} else {Some(3000)}});
        fs::write(&export, raw.to_string()).unwrap();
        let reference = Command::new("python3")
            .args(["-B", "../collector/request_log_import.py"])
            .arg(&export)
            .arg("--ledger")
            .arg(&ledger)
            .env_remove("TMOS_USAGE_NATIVE_STATS")
            .output()
            .unwrap();
        assert!(reference.status.success(), "{:?}", reference.stderr);
        let expected: Value = serde_json::from_slice(&reference.stdout).unwrap();
        let result = run(dir);
        assert!(result.status.success(), "{:?}", result.status);
        let out: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(out, expected);
        assert!(!out.to_string().contains("absent-fixture"));
        assert_eq!(out["totals"]["validated_tasks"], Value::Null);
        fs::write(&published, reference.stdout).unwrap();
        fs::set_permissions(&published, fs::Permissions::from_mode(0o600)).unwrap();
        let fresh = run(dir);
        assert!(fresh.status.success());
        assert!(fresh.stdout.is_empty());
        fs::write(&published, b"{").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&run(dir).stdout).unwrap(),
            expected
        );
    }
}

#[test]
fn invalid_ledgers_cannot_publish_or_expose_input() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ledger = root.join("request-ledger.json");
    for bytes in [
        r#"{"sources":[],"records":[{"provider":"secret-fixture"}]}"#,
        "[]",
        "{",
    ] {
        fs::write(&ledger, bytes).unwrap();
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).unwrap();
        let result = run(root);
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty() && result.stderr.is_empty());
    }
    fs::rename(&ledger, root.join("fixture")).unwrap();
    fs::write(
        root.join("fixture"),
        br#"{"schema_version":1,"sources":[],"records":[]}"#,
    )
    .unwrap();
    symlink("fixture", ledger).unwrap();
    assert_eq!(run(root).status.code(), Some(1));
}
