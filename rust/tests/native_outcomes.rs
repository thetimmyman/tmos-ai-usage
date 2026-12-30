#![cfg(unix)]
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

fn project(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .args(["outcomes", "2026-10-01T01:00:00.000123+01:00"])
        .arg(root)
        .output()
        .unwrap()
}

fn task(provider: &str, at: &str) -> Value {
    json!({"provider":provider,"cohort":"maintenance","status":"pending",
           "started_at":at,"last_event_at":at,"validation_evidence":[],
           "turns":3,"errors":1,"reopened_count":2})
}

fn private(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn one_snapshot_separates_provider_windows_without_exporting_identifiers() {
    let tmp = tempfile::tempdir().unwrap();
    let start = "2026-09-01T00:00:00.000123Z";
    let end = "2026-10-01T00:00:00.000123Z";
    let mut later = task("clinepass", start);
    later["last_event_at"] = json!("2026-10-01T00:00:00.000124Z");
    let id = "a".repeat(64);
    let ledger = json!({"schema_version":3,"events":{},"tasks":{
        (id.clone()):task("codex",start),
        ("b".repeat(64)):task("codex",end),
        ("c".repeat(64)):later,
        ("d".repeat(64)):task("codex","2026-09-01T00:00:00.000122Z")
    }});
    let file = tmp.path().join("outcome-ledger.json");
    private(&file, &ledger);
    let output = project(tmp.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    let codex = &rows["codex"];
    assert_eq!(
        codex["counts"],
        json!({"tasks":1,"pending":1,"validated":0,"failed":0,"abandoned":0,"reworked":1,"turns":3,"errors":1})
    );
    assert_eq!(codex["counts"], codex["by_cohort"]["maintenance"]);
    assert_eq!(
        codex["coverage"],
        json!({"kind":"observed ledger events","complete":false})
    );
    assert_eq!(
        codex["interval"],
        json!({"start":start,"end":end,"semantics":"half-open"})
    );
    assert_eq!(codex["available"], true);
    assert_eq!(rows["opencode-go"]["available"], false);
    assert!(rows["clinepass"].is_null());
    assert!(!rows.to_string().contains(&id));
    assert!(output.stderr.is_empty());
    assert_eq!(
        fs::read(file).unwrap(),
        serde_json::to_vec(&ledger).unwrap()
    );
}

fn hash(raw: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(raw))
}

#[test]
fn verify_evidence_before_filtering_or_emitting_counts() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("outcome-ledger.json");
    let dir = root.join("outcome-ledger.json.evidence");
    fs::create_dir(&dir).unwrap();
    let item = json!({"schema_version":1, "task_id":"synthetic-task", "model_run_id":"synthetic-run",
        "reviewer":"fixture","blocking_checks_passed":true,"semantic_acceptance":true,
        "verification_sha256":"1".repeat(64),"attestation_sha256":"2".repeat(64),
        "accepted_at":"2026-06-03T02:00:00Z"});
    let digest = hash(serde_json::to_vec(&item).unwrap());
    let evidence = dir.join(format!("{digest}.bin"));
    let mut old = task("claude-code", "2026-06-01T00:00:00Z");
    old["status"] = json!("validated");
    old["validation_evidence"] = json!([digest]);
    let ledger = json!({"schema_version":3,"events":{},"tasks":{
        (hash("synthetic-task")):old, ("e".repeat(64)):task("codex","2026-09-10T12:00:00Z")
    }});
    private(&path, &ledger);
    let reject = || {
        let output = project(root);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    };
    reject();
    private(&evidence, &item);
    assert!(project(root).status.success());
    fs::set_permissions(&evidence, Permissions::from_mode(0o644)).unwrap();
    reject();
    private(&evidence, &json!({}));
    reject();
    let target = root.join("outside");
    fs::rename(&evidence, &target).unwrap();
    private(&target, &item);
    symlink(&target, &evidence).unwrap();
    reject();
    fs::remove_file(&evidence).unwrap();
    private(&evidence, &item);
    let mut reused = ledger.clone();
    reused["tasks"]["e".repeat(64)]["validation_evidence"] = json!([digest]);
    private(&path, &reused);
    reject();
    let mut altered = ledger.clone();
    altered["tasks"]["e".repeat(64)]["status"] = json!({"pending":null});
    private(&path, &altered);
    reject();
    private(&path, &json!([3, {}, {}]));
    reject();
    private(&path, &ledger);
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    reject();
}
