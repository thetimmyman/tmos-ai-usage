#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::{Command, Output},
};

fn run_reconcile(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .args(["reports", "2026-12-30T12:00:00Z"])
        .arg(dir)
        .output()
        .unwrap()
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn request_summary_matches_rust_importer_fixed_expectations_and_detects_stale_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ledger = dir.join("request-ledger.json");
    let export = dir.join("input.json");
    let published = dir.join("request-summary.json");

    struct BatchExpect {
        reqs: usize,
        ok_reqs: usize,
        trunc: bool,
        src_exports: usize,
        in_tokens: Option<u64>,
        p50_dur: Option<u64>,
    }

    // Fixed expected summary metrics for each cumulative batch (0, 17, 34, 51 items).
    let expected_batches = [
        BatchExpect {
            reqs: 0,
            ok_reqs: 0,
            trunc: false,
            src_exports: 1,
            in_tokens: None,
            p50_dur: None,
        },
        BatchExpect {
            reqs: 17,
            ok_reqs: 13,
            trunc: false,
            src_exports: 2,
            in_tokens: Some(136),
            p50_dur: Some(492),
        },
        BatchExpect {
            reqs: 34,
            ok_reqs: 27,
            trunc: true,
            src_exports: 3,
            in_tokens: Some(561),
            p50_dur: Some(483),
        },
        BatchExpect {
            reqs: 51,
            ok_reqs: 40,
            trunc: true,
            src_exports: 4,
            in_tokens: Some(1275),
            p50_dur: Some(475),
        },
    ];

    for (batch, exp) in expected_batches.iter().enumerate() {
        let mut items = Vec::new();
        for i in 0..batch * 17 {
            let mut r = json!({
                "category": "inference",
                "workspaceID": format!("account-{}", i % 2),
                "id": format!("log-{i}"),
                "requestID": "repeat",
                "startedAt": 1000 + i,
                "provider": "upstream",
                "product": "plan",
                "model": format!("model-{}", i % 3),
                "app": if i % 2 == 0 { Some("console") } else { None },
                "outcome": "succeeded",
                "statusCode": if i % 5 == 0 { 500 } else { 200 },
                "inputTokens": i,
                "cacheReadTokens": 0,
                "durationMs": 500 - i,
                "cost": if i % 3 == 0 { 1e12 } else { 0.00001 },
                "requestHeaders": {"private": "absent-fixture"}
            });
            if i % 3 == 1 {
                r["attempts"] = json!([]);
                r["timeToFirstTokenMs"] = json!(i);
            } else if i % 3 == 2 {
                r["attempts"] = json!([Some(429), Some(500), Some(200), None].map(
                    |status| json!({"provider": "upstream", "model": "a", "statusCode": status})
                ));
            }
            items.push(r);
        }
        let raw = json!({
            "items": items,
            "truncated": batch == 2,
            "until": if batch == 0 { None } else { Some(3000) }
        });
        fs::write(&export, raw.to_string()).unwrap();

        let imported = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
            .arg("import-requests")
            .arg(&export)
            .arg("--ledger")
            .arg(&ledger)
            .output()
            .unwrap();
        assert!(
            imported.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let expected: Value = serde_json::from_slice(&imported.stdout).unwrap();

        assert_eq!(expected["totals"]["requests"], exp.reqs);
        assert_eq!(expected["totals"]["successful_requests"], exp.ok_reqs);
        assert_eq!(expected["coverage"]["contains_truncated_export"], exp.trunc);
        assert_eq!(expected["coverage"]["source_exports"], exp.src_exports);
        assert_eq!(
            expected["totals"]["tokens"]["inputTokens"]["sum"],
            exp.in_tokens.map(Value::from).unwrap_or(Value::Null)
        );
        assert_eq!(
            expected["totals"]["duration_ms"]["p50"],
            exp.p50_dur.map(Value::from).unwrap_or(Value::Null)
        );
        if batch == 1 {
            assert_eq!(expected["totals"]["observed_attempts"], 20);
            assert_eq!(expected["totals"]["requests_with_attempt_details"], 11);
            assert_eq!(expected["totals"]["observed_retry_attempts"], 15);
            assert_eq!(expected["totals"]["attempt_http_errors"], 10);
            assert_eq!(expected["totals"]["attempt_server_errors"], 5);
            assert_eq!(expected["totals"]["attempt_rate_limits"], 5);
            assert_eq!(expected["totals"]["attempts_without_status"], 5);
            assert_eq!(expected["totals"]["ttft_ms"]["p50"], 7);
            assert_eq!(expected["totals"]["ttft_ms"]["p95"], 16);
            assert_eq!(expected["by_app"], json!({"console": 9, "unknown": 8}));
        }

        let result = run_reconcile(dir);
        assert!(result.status.success(), "{:?}", result.status);
        let out: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(out, expected);
        assert!(!out.to_string().contains("absent-fixture"));
        assert_eq!(out["totals"]["validated_tasks"], Value::Null);

        fs::write(&published, &imported.stdout).unwrap();
        fs::set_permissions(&published, fs::Permissions::from_mode(0o600)).unwrap();
        let fresh = run_reconcile(dir);
        assert!(fresh.status.success());
        assert!(fresh.stdout.is_empty());

        fs::write(&published, b"{").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&run_reconcile(dir).stdout).unwrap(),
            expected
        );
    }

    // Prove Shewchuk FSum preserves tiny charges after a large charge (naive f64 sum drops them).
    let fsum_dir = tempfile::tempdir().unwrap();
    let fsum_export = fsum_dir.path().join("fsum.json");
    let fsum_ledger = fsum_dir.path().join("request-ledger.json");
    let mut fsum_items = vec![json!({
        "category": "inference", "workspaceID": "acct", "id": "big", "requestID": "r-big",
        "startedAt": 1000, "provider": "upstream", "product": "plan", "model": "m",
        "outcome": "succeeded", "statusCode": 200, "cost": 1e12
    })];
    for i in 0..1000 {
        fsum_items.push(json!({
            "category": "inference", "workspaceID": "acct", "id": format!("tiny-{i}"),
            "requestID": format!("r-{i}"), "startedAt": 1001 + i, "provider": "upstream",
            "product": "plan", "model": "m", "outcome": "succeeded", "statusCode": 200,
            "cost": 0.00001
        }));
    }
    fs::write(
        &fsum_export,
        json!({"items": fsum_items, "truncated": false, "until": 3000}).to_string(),
    )
    .unwrap();
    let fsum_out = run_cli(&[
        "import-requests",
        fsum_export.to_str().unwrap(),
        "--ledger",
        fsum_ledger.to_str().unwrap(),
    ]);
    assert!(fsum_out.status.success());
    let fsum_doc: Value = serde_json::from_slice(&fsum_out.stdout).unwrap();
    let sum = fsum_doc["totals"]["reported_cost_sum"].as_f64().unwrap();
    assert!(
        (sum - 1_000_000_000_000.01).abs() < 1e-6,
        "FSum lost tiny charges after 1e12: got {sum}"
    );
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
        let result = run_reconcile(root);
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
    assert_eq!(run_reconcile(root).status.code(), Some(1));
}

#[test]
fn cli_subcommands_price_billing_and_import_requests_match_stdout_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let state_str = state.to_str().unwrap();

    // 1. `price` subcommand (user + receipt + secondary account + error exit 2)
    let ok_price = run_cli(&[
        "price",
        "--state-dir",
        state_str,
        "--provider",
        "opencode-go",
        "--amount",
        "96",
        "--cycle",
        "year",
    ]);
    assert_eq!(ok_price.status.code(), Some(0));
    assert!(ok_price.stdout.is_empty());

    let bad_price = run_cli(&[
        "price",
        "--state-dir",
        state_str,
        "--provider",
        "codex",
        "--amount",
        "-5",
        "--cycle",
        "month",
    ]);
    assert_eq!(bad_price.status.code(), Some(2));

    let accounts = tmp.path().join("accounts.json");
    fs::write(
        &accounts,
        json!({"accounts": [{"id": "claude-code-2", "type": "claude-code", "name": "Secondary", "config_dir": state_str}]})
            .to_string(),
    )
    .unwrap();
    let sec_ok = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "price",
            "--state-dir",
            state_str,
            "--provider",
            "claude-code-2",
            "--amount",
            "120",
            "--cycle",
            "year",
        ])
        .env("TMOS_USAGE_ACCOUNTS_FILE", &accounts)
        .output()
        .unwrap();
    assert_eq!(sec_ok.status.code(), Some(0));
    let sec_bad = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "price",
            "--state-dir",
            state_str,
            "--provider",
            "claude-code-3",
            "--amount",
            "120",
            "--cycle",
            "year",
        ])
        .env("TMOS_USAGE_ACCOUNTS_FILE", &accounts)
        .output()
        .unwrap();
    assert_eq!(sec_bad.status.code(), Some(2));

    // 2. `billing` subcommand (new -> Imported invoice, repeat -> Invoice already imported, bad -> exit 2)
    let invoice_file = tmp.path().join("invoice.json");
    let evidence_file = tmp.path().join("receipt.txt");
    fs::write(&evidence_file, b"synthetic-receipt-bytes").unwrap();
    fs::write(
        &invoice_file,
        json!({
            "id": "inv-cli-1",
            "provider": "codex",
            "currency": "USD",
            "paid_at": "2026-09-23T12:00:00Z",
            "base_usd": 20,
            "discount_usd": 0,
            "tax_usd": 0,
            "paid_usd": 20,
            "source_ref": "private-cli-receipt"
        })
        .to_string(),
    )
    .unwrap();

    let first_bill = run_cli(&[
        "billing",
        "--state-dir",
        state_str,
        "--invoice",
        invoice_file.to_str().unwrap(),
        "--evidence",
        evidence_file.to_str().unwrap(),
    ]);
    assert_eq!(first_bill.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&first_bill.stdout).trim(),
        "Imported invoice"
    );

    let second_bill = run_cli(&[
        "billing",
        "--state-dir",
        state_str,
        "--invoice",
        invoice_file.to_str().unwrap(),
        "--evidence",
        evidence_file.to_str().unwrap(),
    ]);
    assert_eq!(second_bill.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&second_bill.stdout).trim(),
        "Invoice already imported"
    );

    fs::write(&invoice_file, b"{\"bad\":true}").unwrap();
    let bad_bill = run_cli(&[
        "billing",
        "--state-dir",
        state_str,
        "--invoice",
        invoice_file.to_str().unwrap(),
        "--evidence",
        evidence_file.to_str().unwrap(),
    ]);
    assert_eq!(bad_bill.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_bill.stderr).starts_with("Invoice import failed:"));

    // 3. `import-requests` with --summary and error exit 2 when summary overwrites ledger
    let export_file = tmp.path().join("exp.json");
    let ledger_file = state.join("request-ledger.json");
    let summary_file = state.join("request-summary.json");
    fs::write(
        &export_file,
        json!({"items": [], "truncated": false, "until": null}).to_string(),
    )
    .unwrap();
    let ok_imp = run_cli(&[
        "import-requests",
        export_file.to_str().unwrap(),
        "--ledger",
        ledger_file.to_str().unwrap(),
        "--summary",
        summary_file.to_str().unwrap(),
    ]);
    assert_eq!(ok_imp.status.code(), Some(0));
    assert_eq!(
        fs::metadata(&summary_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let overwrite_imp = run_cli(&[
        "import-requests",
        export_file.to_str().unwrap(),
        "--ledger",
        ledger_file.to_str().unwrap(),
        "--summary",
        ledger_file.to_str().unwrap(),
    ]);
    assert_eq!(overwrite_imp.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&overwrite_imp.stderr).starts_with("Import failed:"));
}
