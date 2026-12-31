#![cfg(unix)]
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(dir: &Path, key: &str, pages: Vec<Value>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .args(["cline-history", "2026-10-02T12:00:00Z"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let config = json!({"scope":key, "max_pages":pages.len(), "max_records":100000});
    for message in std::iter::once(config).chain(pages) {
        if writeln!(input, "{message}").is_err() {
            break;
        }
    }
    drop(input);
    child.wait_with_output().unwrap()
}

fn responses(out: Output) -> Vec<Value> {
    assert!(
        out.status.success(),
        "history reader failed: {:?}",
        out.status
    );
    assert!(out.stderr.is_empty());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn resume_without_replaying_or_exposing_records() {
    let dir = tempfile::tempdir().unwrap();
    let scope = "a".repeat(64);
    let path = dir.path().join(format!("cline-history-{scope}.json"));
    let page = json!({"items":[{"id":"opaque-id","promptTokens":8,"aiModelName":"small",
                                 "prompt":"never retain me"}],"nextToken":"resume"});
    let first = responses(run(dir.path(), &scope, vec![page.clone(), Value::Null]));
    assert_eq!(first.len(), 3);
    assert_eq!(first[0], json!({"cursor":null}));
    assert_eq!(first[1], json!({"cursor":"resume"}));
    assert_eq!(first[2]["report"]["metrics"]["Input tokens"], 8);
    assert!(first[2]["report"]["note"]
        .as_str()
        .unwrap()
        .contains("unavailable"));
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert!(!bytes.contains("opaque-id") && !bytes.contains("never retain"));
    let second = responses(run(dir.path(), &scope, vec![page]));
    assert_eq!(second[0], first[1]);
    assert_eq!(
        second[1]["report"]["metrics"]["Observed billing records"],
        1
    );
    assert!(second[1]["report"]["note"]
        .as_str()
        .unwrap()
        .contains("Repeated"));
    let revised = json!({"items":[{"id":"opaque-id", "promptTokens":7, "aiModelName":"small"},
        {"id":"another", "promptTokens":2, "aiModelName":"other", "costUsd":1.23}]});
    let third = responses(run(dir.path(), &scope, vec![revised]));
    assert_eq!(third[0], first[0]);
    let report = &third[1]["report"];
    assert_eq!(report["metrics"]["Input tokens"], 9);
    assert_eq!(
        report["metrics"]["Reported cost (unverified units)"],
        Value::Null
    );
    assert_eq!(report["models"][0]["name"], "other");
    assert_eq!(report["coverage"]["endpoint_exhausted"], true);
    assert_eq!(report["coverage"]["complete"], false);
}

#[test]
fn reject_bad_scope_and_corrupt_checkpoints_before_fetching() {
    let dir = tempfile::tempdir().unwrap();
    let scope = "f".repeat(64);
    let path = dir.path().join(format!("cline-history-{scope}.json"));
    let bad = run(dir.path(), "../escape", vec![Value::Null]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty() && bad.stderr.is_empty());
    let output = responses(run(dir.path(), &scope, vec![json!({"items":[]})]));
    assert_eq!(output[1]["report"]["metrics"]["Input tokens"], Value::Null);
    let bytes = std::fs::read(&path).unwrap();
    let mut state: Value = serde_json::from_slice(&bytes).unwrap();
    state["records"]["0".repeat(64)] = json!({"aiModelName":"x","promptTokens":null,
        "completionTokens":0,"cachedTokens":2,"costUsd":1,"extra":"private"});
    let corrupt = serde_json::to_vec(&state).unwrap();
    std::fs::write(&path, &corrupt).unwrap();
    let bad = run(dir.path(), &scope, vec![Value::Null]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty() && bad.stderr.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), corrupt);
}

#[test]
fn never_advance_the_cursor_when_a_whole_page_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let scope = "c".repeat(64);
    let valid = json!({"items":[{"id":"a","promptTokens":4}],"nextToken":"retry"});
    let invalid = json!({"items":[{"id":"b"}, {"id":""}],"nextToken":"drop"});
    let receipt = responses(run(dir.path(), &scope, vec![valid, invalid]));
    assert_eq!(receipt[2]["report"]["coverage"]["stored_records"], 1);
    assert_eq!(receipt[2]["report"]["collection"]["pages"], 1);
    let next = responses(run(dir.path(), &scope, vec![Value::Null]));
    assert_eq!(next[0], json!({"cursor":"retry"}));
}

#[test]
fn preserve_the_last_complete_page_when_later_metadata_cannot_be_decoded() {
    let dir = tempfile::tempdir().unwrap();
    let scope = "b".repeat(64);
    let valid = json!({"items":[{"id":"a","promptTokens":4}],"nextToken":"retry"});
    let mut invalid = json!({"items":[]});
    let nested = (0..150).fold(Value::Null, |value, _| Value::Array(vec![value]));
    invalid["metadata"] = nested;
    let receipt = responses(run(dir.path(), &scope, vec![valid, invalid]));
    assert_eq!(receipt[2]["report"]["coverage"]["stored_records"], 1);
    assert_eq!(receipt[2]["report"]["collection"]["pages"], 1);
    let next = responses(run(dir.path(), &scope, vec![Value::Null]));
    assert_eq!(next[0], json!({"cursor":"retry"}));
}

#[test]
fn merge_ten_pages_into_an_existing_large_history() {
    let dir = tempfile::tempdir().unwrap();
    let scope = "d".repeat(64);
    let path = dir.path().join(format!("cline-history-{scope}.json"));
    let mut checkpoint =
        json!({"schema":1,"cursor":"first","records":{},"endpoint_exhausted":false});
    for i in 0..42_000 {
        checkpoint["records"][format!("{i:064x}")] = json!({
            "promptTokens":4,"completionTokens":1,"cachedTokens":2,
            "aiModelName":"original","costUsd":0.125
        });
    }
    std::fs::write(&path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
    drop(checkpoint);
    let pages = (0..10)
        .map(|page| {
            let items: Vec<_> = (0..100)
                .map(|i| {
                    json!({
                        "id":format!("unique-{page}-{i}"), "aiModelName":"next", "costUsd":0.25,
                        "promptTokens":1,"completionTokens":0,"cachedTokens":0
                    })
                })
                .collect();
            json!({"items":items, "nextToken":format!("after-{page}")})
        })
        .collect();
    let receipt = responses(run(dir.path(), &scope, pages));
    assert_eq!(receipt[0], json!({"cursor":"first"}));
    assert_eq!(receipt[9], json!({"cursor":"after-8"}));
    let report = &receipt[10]["report"];
    assert_eq!(report["coverage"]["stored_records"], 43_000);
    assert_eq!(report["metrics"]["Input tokens"], 169_000);
    assert_eq!(
        report["metrics"]["Reported cost (unverified units)"],
        5500.0
    );
    assert_eq!(report["coverage"]["backfill_pending"], true);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["cursor"], "after-9");
    assert_eq!(saved["records"].as_object().unwrap().len(), 43_000);
}
