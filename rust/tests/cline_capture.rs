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
