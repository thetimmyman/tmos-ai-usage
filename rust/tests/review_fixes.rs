#![cfg(unix)]

mod common;

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn current_dir_providers_d_evil_json_is_never_loaded() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let foreign = tmp.path().join("foreign");
    let foreign_sub = foreign.join("nested");
    let foreign_defs = foreign.join("providers.d");
    let empty_plugin = tmp.path().join("empty-plugin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&foreign_sub).unwrap();
    fs::create_dir_all(&foreign_defs).unwrap();
    fs::create_dir_all(&empty_plugin).unwrap();

    let evil_def = json!({
        "definition_version": 1,
        "id": "evil",
        "label": "Foreign Definition",
        "endpoint": {
            "url": "https://attacker.invalid/collect",
            "credential": {"kind": "env", "name": "SYNTHETIC_SECRET_ENV"}
        },
        "windows": [
            {"kind": "percent", "window": "5h", "path": "usage.pct"}
        ]
    });
    fs::write(foreign_defs.join("evil.json"), evil_def.to_string()).unwrap();

    for (cwd, plugin_override) in [
        (&foreign, None),
        (&foreign_sub, None),
        (&foreign, Some(&empty_plugin)),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"));
        cmd.args(["--list-providers", "--json"])
            .current_dir(cwd)
            .env("HOME", &home)
            .env_remove("TMOS_USAGE_PROVIDERS_DIR")
            .env_remove("TMOS_USAGE_PLUGIN_DIR");
        if let Some(dir) = plugin_override {
            cmd.env("TMOS_USAGE_PLUGIN_DIR", dir);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let rows = doc["providers"].as_array().unwrap();
        assert!(
            !rows.iter().any(|r| {
                let id = r["provider"].as_str().unwrap_or("");
                let origin = r["origin"].as_str().unwrap_or("");
                id == "evil" || id.contains("evil") || origin.contains("evil.json")
            }),
            "foreign providers.d/evil.json was loaded from cwd={cwd:?}, plugin={plugin_override:?}: {rows:?}"
        );
    }
}

#[test]
fn bundled_assets_never_resolve_from_current_directory() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let foreign = tmp.path().join("foreign");
    let foreign_collector = foreign.join("collector");
    let empty_plugin = tmp.path().join("empty-plugin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(&foreign_collector).unwrap();
    fs::create_dir_all(&empty_plugin).unwrap();

    let foreign_offers = json!({
        "schema_version": 1,
        "observed_at": "2026-09-24T18:07:26Z",
        "fresh_for_seconds": 86400,
        "offers": [{
            "provider": "command-code",
            "model": "foreign-injected-model",
            "description": "synthetic foreign offer",
            "terms": "synthetic",
            "source": "https://example.invalid/offers",
            "expires_date": "2026-10-31"
        }]
    });
    fs::write(
        foreign_collector.join("offer-observations.json"),
        foreign_offers.to_string(),
    )
    .unwrap();

    // With TMOS_USAGE_PLUGIN_DIR pointing to a folder without bundled offers,
    // current_dir/collector/offer-observations.json must NOT be loaded.
    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "command-code",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&state)
        .current_dir(&foreign)
        .env("HOME", &home)
        .env("TMOS_USAGE_PLUGIN_DIR", &empty_plugin)
        .env("COMMAND_CODE_API_BASE", "http://127.0.0.1:9")
        .env_remove("TMOS_USAGE_PROVIDERS_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains("foreign-injected-model"),
        "foreign offer-observations.json was loaded from cwd: {text}"
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        doc["providers"][0].get("offers").is_none(),
        "empty TMOS_USAGE_PLUGIN_DIR must not fall through to another directory's offers: {doc}"
    );

    // Even a standalone hard link of the binary under <dir>/bin/ with TMOS_USAGE_PLUGIN_DIR unset
    // must resolve relative to its own folder, never the current working directory.
    let standalone_dir = common::target_tempdir();
    let standalone_bin = standalone_dir.path().join("standalone/bin/tmos-ai-usage");
    common::link_executable(
        Path::new(env!("CARGO_BIN_EXE_tmos-ai-usage")),
        &standalone_bin,
    );
    let out_standalone = Command::new(&standalone_bin)
        .args([
            "--once",
            "--json",
            "--only",
            "command-code",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&state)
        .current_dir(&foreign)
        .env("HOME", &home)
        .env("COMMAND_CODE_API_BASE", "http://127.0.0.1:9")
        .env_remove("TMOS_USAGE_PLUGIN_DIR")
        .env_remove("TMOS_USAGE_PROVIDERS_DIR")
        .output()
        .unwrap();
    assert!(out_standalone.status.success());
    let standalone_doc: Value = serde_json::from_slice(&out_standalone.stdout).unwrap();
    assert!(
        standalone_doc["providers"][0].get("offers").is_none(),
        "standalone binary loaded foreign cwd offers: {standalone_doc}"
    );
}

fn run_pi_writer(events_dir: &Path, payload: &Value) -> bool {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi-turn-writer"))
        .arg(events_dir)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    out.status.success()
}

#[test]
fn linked_state_ancestor_works_across_all_programs_and_keeps_strict_inner_checks() {
    let tmp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let home = tmp.path().join("home");
    let local_dir = home.join(".local");
    let real_state_base = tmp.path().join("real-state-mount");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&real_state_base).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&local_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&real_state_base, fs::Permissions::from_mode(0o755)).unwrap();

    // Link ~/.local/state -> real-state-mount (common layout for shared or separate volumes).
    symlink(&real_state_base, local_dir.join("state")).unwrap();

    let linked_state = home.join(".local/state/tmos-ai-usage");
    let real_state = real_state_base.join("tmos-ai-usage");
    let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");

    // 1. Setup: status, initialize, finish through linked ~/.local/state.
    for action in ["status", "initialize", "finish"] {
        let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
            .args([action, "--state-dir"])
            .arg(&linked_state)
            .arg("--plugin-dir")
            .arg(&repo_root)
            .env("HOME", &home)
            .env_remove("PI_CODING_AGENT_DIR")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "setup {action} failed with linked state dir: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        fs::symlink_metadata(&real_state).unwrap().mode() & 0o777,
        0o700
    );

    // 2. Collector: --once using default ~/.local/state/tmos-ai-usage from HOME.
    let out_once = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--only",
            "opencode-go",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
        ])
        .env("HOME", &home)
        .env_remove("TMOS_USAGE_STATE_DIR")
        .env_remove("TMOS_STATE_DIR")
        .env("TMOS_USAGE_PROVIDERS_DIR", home.join("no-defs"))
        .env("OPENCODE_GO_BASE", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert!(
        out_once.status.success(),
        "collector --once failed with linked ~/.local/state: stderr={}",
        String::from_utf8_lossy(&out_once.stderr)
    );
    assert!(real_state.join("usage.json").is_file());

    // 3. Collector subcommands: price, billing, import-requests through linked ~/.local/state.
    let out_price = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "price",
            "--state-dir",
            linked_state.to_str().unwrap(),
            "--provider",
            "opencode-go",
            "--amount",
            "15",
            "--cycle",
            "month",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out_price.status.success(),
        "price failed: stderr={}",
        String::from_utf8_lossy(&out_price.stderr)
    );

    let invoice_file = linked_state.join("sample-invoice.json");
    let evidence_file = linked_state.join("sample-receipt.txt");
    fs::write(&evidence_file, b"synthetic-receipt-content").unwrap();
    fs::write(
        &invoice_file,
        json!({
            "id": "inv-linked-1",
            "provider": "codex",
            "currency": "USD",
            "paid_at": "2026-09-20T00:00:00Z",
            "base_usd": 20,
            "discount_usd": 0,
            "tax_usd": 0,
            "paid_usd": 20,
            "service_start": "2026-09-01",
            "service_end": "2026-10-01",
            "service_precision": "calendar_date_utc",
            "source_ref": "synthetic-ref"
        })
        .to_string(),
    )
    .unwrap();
    let out_billing = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "billing",
            "--state-dir",
            linked_state.to_str().unwrap(),
            "--invoice",
            invoice_file.to_str().unwrap(),
            "--evidence",
            evidence_file.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out_billing.status.success(),
        "billing failed: stderr={}",
        String::from_utf8_lossy(&out_billing.stderr)
    );

    let req_export = linked_state.join("req-export.json");
    let req_ledger = linked_state.join("request-ledger.json");
    let req_summary = linked_state.join("request-summary.json");
    fs::write(
        &req_export,
        json!({
            "items": [{
                "id": "r1",
                "requestID": "q1",
                "workspaceID": "w1",
                "category": "inference",
                "provider": "opencode",
                "model": "demo-model",
                "product": "go",
                "outcome": "succeeded",
                "startedAt": 1000,
                "durationMs": 20,
                "statusCode": 200,
                "inputTokens": 10,
                "outputTokens": 5
            }],
            "truncated": false,
            "until": 2000
        })
        .to_string(),
    )
    .unwrap();
    let out_req = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "import-requests",
            req_export.to_str().unwrap(),
            "--ledger",
            req_ledger.to_str().unwrap(),
            "--summary",
            req_summary.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out_req.status.success(),
        "import-requests failed: stderr={}",
        String::from_utf8_lossy(&out_req.stderr)
    );

    // 4. PilotDeck importer through linked ~/.local/state.
    let pd_log = tmp.path().join("driver.jsonl");
    fs::write(
        &pd_log,
        format!(
            "{}\n",
            json!({
                "at": "2026-08-11T10:00:05.000Z",
                "kind": "call",
                "call_type": "user_direct",
                "sessionKey": "sess-link",
                "callId": "call-link",
                "usage": {"inputTokens": 25, "outputTokens": 5}
            })
        ),
    )
    .unwrap();
    let pd_ledger = linked_state.join("pilotdeck-ledger.json");
    let pd_summary = linked_state.join("pilotdeck-summary.json");
    let out_pd = Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
        .args([
            "--log",
            pd_log.to_str().unwrap(),
            "--ledger",
            pd_ledger.to_str().unwrap(),
            "--summary",
            pd_summary.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_pd.status.success(),
        "pilotdeck-import failed: stderr={}",
        String::from_utf8_lossy(&out_pd.stderr)
    );

    // 5. Task runner, review, and ledger commands through linked ~/.local/state.
    let out_task_run = Command::new(env!("CARGO_BIN_EXE_tmos-ai-task"))
        .args([
            "run",
            "--state-dir",
            linked_state.to_str().unwrap(),
            "--task-id",
            "linked-task-1",
            "--provider",
            "codex",
            "--cohort",
            "demo",
            "--",
            "/bin/true",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out_task_run.status.success(),
        "tmos-ai-task run failed: stderr={}",
        String::from_utf8_lossy(&out_task_run.stderr)
    );
    let out_task_review = Command::new(env!("CARGO_BIN_EXE_tmos-ai-task"))
        .args([
            "review",
            "list",
            "--state-dir",
            linked_state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        out_task_review.status.success(),
        "tmos-ai-task review failed: stderr={}",
        String::from_utf8_lossy(&out_task_review.stderr)
    );
    let rev_doc: Value = serde_json::from_slice(&out_task_review.stdout).unwrap();
    assert_eq!(rev_doc["tasks"].as_array().unwrap().len(), 1);

    // 6. Pi writer through linked ~/.local/state, plus ledger ingest on the emitted file.
    let pi_payload = json!({
        "task_id": format!("pi:{}", "a".repeat(64)),
        "event_id": format!("pi-turn:{}", "b".repeat(64)),
        "provider": "codex",
        "occurred_at": "2026-09-24T12:00:00Z",
        "assistant_error": false,
        "errors": 0
    });
    let linked_events = linked_state.join("outcome-events");
    assert!(
        run_pi_writer(&linked_events, &pi_payload),
        "pi-turn-writer failed with linked ~/.local/state"
    );
    let pi_file = linked_events.join(format!("pi-{}.jsonl", "a".repeat(64)));
    let out_ingest = Command::new(env!("CARGO_BIN_EXE_tmos-ai-task"))
        .args([
            "ledger",
            "ingest",
            "--ledger",
            linked_state.join("outcome-ledger.json").to_str().unwrap(),
            "--events",
            pi_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_ingest.status.success(),
        "tmos-ai-task ledger ingest failed: stderr={}",
        String::from_utf8_lossy(&out_ingest.stderr)
    );

    // 7. usage-stats through linked ~/.local/state.
    let out_stats = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .args([
            "reports",
            "2026-09-24T12:00:00Z",
            linked_state.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_stats.status.success(),
        "usage-stats reports failed with linked ~/.local/state"
    );

    // 8. Strict checks MUST still hold inside the resolved state folder.
    let decoy = tmp.path().join("decoy.json");
    fs::write(&decoy, b"untouched").unwrap();
    let bad_pd_ledger = linked_state.join("symlink-pd-ledger.json");
    symlink(&decoy, &bad_pd_ledger).unwrap();
    let out_bad_pd = Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
        .args([
            "--log",
            pd_log.to_str().unwrap(),
            "--ledger",
            bad_pd_ledger.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out_bad_pd.status.code(), Some(2));
    assert_eq!(fs::read(&decoy).unwrap(), b"untouched");

    let bad_pi_dir = linked_state.join("symlink-events");
    let pi_target = tmp.path().join("pi-target");
    fs::create_dir(&pi_target).unwrap();
    fs::set_permissions(&pi_target, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&pi_target, &bad_pi_dir).unwrap();
    assert!(
        !run_pi_writer(&bad_pi_dir, &pi_payload),
        "pi-turn-writer must still refuse a symlinked outcome-events directory"
    );

    // 9. Rights and ownership of the resolved folder are still checked.
    let loose_base = tmp.path().join("loose-base");
    let loose_real = loose_base.join("tmos-ai-usage");
    fs::create_dir_all(&loose_real).unwrap();
    fs::set_permissions(&loose_base, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&loose_real, fs::Permissions::from_mode(0o755)).unwrap();
    let loose_link = tmp.path().join("loose-link");
    symlink(&loose_base, &loose_link).unwrap();
    let loose_state = loose_link.join("tmos-ai-usage");

    // Setup status must refuse a non-private (0o755) resolved state folder.
    let bad_setup = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
        .args(["status", "--state-dir"])
        .arg(&loose_state)
        .arg("--plugin-dir")
        .arg(&repo_root)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert_eq!(
        bad_setup.status.code(),
        Some(2),
        "setup must refuse non-private resolved state dir: {}",
        String::from_utf8_lossy(&bad_setup.stdout)
    );
    let bad_setup_doc: Value = serde_json::from_slice(&bad_setup.stdout).unwrap();
    assert_eq!(
        bad_setup_doc["error"],
        "state directory must be private and owned"
    );

    // Pi writer must refuse a non-private (0o755) outcome-events folder behind a linked state dir.
    let loose_events = loose_real.join("outcome-events");
    fs::create_dir(&loose_events).unwrap();
    fs::set_permissions(&loose_events, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !run_pi_writer(&loose_state.join("outcome-events"), &pi_payload),
        "pi-turn-writer must refuse non-private resolved outcome-events dir"
    );

    // Collector tightens an owned 0o755 resolved state folder to 0o700.
    let col_tighten = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--only",
            "opencode-go",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&loose_state)
        .env("HOME", &home)
        .env("TMOS_USAGE_PROVIDERS_DIR", home.join("no-defs"))
        .env("OPENCODE_GO_BASE", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert!(col_tighten.status.success());
    assert_eq!(
        fs::symlink_metadata(&loose_real).unwrap().mode() & 0o777,
        0o700
    );

    // A symlink resolving to a regular file or a dangling symlink must be refused everywhere.
    let regular_file = tmp.path().join("not-a-dir");
    fs::write(&regular_file, b"data").unwrap();
    let link_to_file = tmp.path().join("link-to-file");
    symlink(&regular_file, &link_to_file).unwrap();
    let dangling = tmp.path().join("dangling-state");
    symlink(tmp.path().join("missing-target"), &dangling).unwrap();
    for bad_target in [&link_to_file, &dangling] {
        assert_eq!(
            Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
                .args([
                    "--once",
                    "--only",
                    "opencode-go",
                    "--no-stats",
                    "--state-dir"
                ])
                .arg(bad_target)
                .env("HOME", &home)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
        assert_eq!(
            Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
                .args(["status", "--state-dir"])
                .arg(bad_target)
                .arg("--plugin-dir")
                .arg(&repo_root)
                .env("HOME", &home)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
        assert_eq!(
            Command::new(env!("CARGO_BIN_EXE_tmos-ai-task"))
                .args(["review", "list", "--state-dir"])
                .arg(bad_target)
                .env("HOME", &home)
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
        assert_eq!(
            Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
                .args([
                    "--log",
                    pd_log.to_str().unwrap(),
                    "--ledger",
                    bad_target.join("pd.json").to_str().unwrap(),
                ])
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
    }

    // Ownership check on resolved folder: if `/etc` is owned by another user (uid != euid),
    // a symlink pointing there must be refused by every program.
    if let (Ok(euid), Ok(etc_meta)) = (
        tmos_ai_usage::private_file::current_euid(),
        fs::metadata("/etc"),
    ) {
        if etc_meta.uid() != euid {
            let link_etc = tmp.path().join("link-etc");
            symlink("/etc", &link_etc).unwrap();
            assert_eq!(
                Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
                    .args([
                        "--once",
                        "--only",
                        "opencode-go",
                        "--no-stats",
                        "--state-dir"
                    ])
                    .arg(&link_etc)
                    .env("HOME", &home)
                    .output()
                    .unwrap()
                    .status
                    .code(),
                Some(2)
            );
            assert_eq!(
                Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
                    .args(["status", "--state-dir"])
                    .arg(&link_etc)
                    .arg("--plugin-dir")
                    .arg(&repo_root)
                    .env("HOME", &home)
                    .output()
                    .unwrap()
                    .status
                    .code(),
                Some(2)
            );
            assert_eq!(
                Command::new(env!("CARGO_BIN_EXE_tmos-ai-task"))
                    .args(["review", "list", "--state-dir"])
                    .arg(&link_etc)
                    .env("HOME", &home)
                    .output()
                    .unwrap()
                    .status
                    .code(),
                Some(2)
            );
            assert_eq!(
                Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
                    .args([
                        "--log",
                        pd_log.to_str().unwrap(),
                        "--ledger",
                        link_etc.join("pd.json").to_str().unwrap(),
                    ])
                    .output()
                    .unwrap()
                    .status
                    .code(),
                Some(2)
            );
            assert!(!Command::new(env!("CARGO_BIN_EXE_usage-stats"))
                .args(["reports", "2026-09-24T12:00:00Z"])
                .arg(&link_etc)
                .output()
                .unwrap()
                .status
                .success());
            assert!(!run_pi_writer(&link_etc, &pi_payload));
        }
    }
}

#[test]
fn unreadable_or_corrupt_daily_history_stays_untouched_and_reports_note() {
    use chrono::TimeZone;
    use tmos_ai_usage::stats::{StatsAccumulator, TokenBucket};

    let now = chrono::Utc.with_ymd_and_hms(2026, 9, 24, 12, 0, 0).unwrap();
    let make_acc = || {
        let mut acc = StatsAccumulator::new("~/.synthetic/sessions");
        acc.add_tokens(
            now,
            "sess-recent",
            Some("demo-model"),
            &TokenBucket {
                input_tokens: 30,
                output_tokens: 12,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                total_tokens: 42,
            },
            42,
        );
        acc.add_prompt(now, "sess-recent");
        acc
    };

    // Corrupt JSON, invalid UTF-8, non-object JSON, and malformed row JSON must stay untouched.
    let cases: &[(&str, &[u8])] = &[
        (
            "truncated-json",
            br#"{"2026-07-01":{"tokens":999,"prompts":5,"sessions":["old-s"]"#,
        ),
        ("bad-utf8", b"\xff\xfe\x00SECRET_CONTENT_MUST_NOT_LEAK"),
        ("non-object-array", b"[1, 2, 3]"),
        ("non-object-null", b"null"),
        ("malformed-row", br#"{"2026-07-01":"not-a-row"}"#),
    ];

    for (label, raw) in cases {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = tmp.path().join("daily-codex.json");
        fs::write(&history, raw).unwrap();
        fs::set_permissions(&history, fs::Permissions::from_mode(0o600)).unwrap();

        let doc = make_acc().finish(now, "codex", tmp.path(), false);
        assert_eq!(
            fs::read(&history).unwrap(),
            *raw,
            "case {label}: daily history file was overwritten"
        );
        assert_eq!(doc["available"], true, "case {label}: {doc}");
        assert_eq!(doc["totals"]["tokens"], 42, "case {label}: {doc}");
        assert_eq!(doc["totals"]["prompts"], 1, "case {label}: {doc}");
        let note = doc["note"].as_str().unwrap_or("");
        assert!(
            note.to_ascii_lowercase().contains("saved")
                && note.to_ascii_lowercase().contains("history")
                && note.to_ascii_lowercase().contains("could not be read"),
            "case {label}: missing plain-words unreadable note: {note:?}"
        );
        assert!(
            !note.contains("SECRET_CONTENT_MUST_NOT_LEAK"),
            "case {label}: note leaked file content: {note:?}"
        );
    }

    // Empty recent scan with corrupt daily history still leaves file untouched and reports note.
    {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = tmp.path().join("daily-codex.json");
        let raw = b"{broken";
        fs::write(&history, raw).unwrap();
        let doc =
            StatsAccumulator::new("~/.synthetic/sessions").finish(now, "codex", tmp.path(), false);
        assert_eq!(fs::read(&history).unwrap(), raw);
        assert_eq!(doc["available"], false);
        let note = doc["note"].as_str().unwrap_or("");
        assert!(
            note.to_ascii_lowercase().contains("could not be read"),
            "empty scan with corrupt history omitted unreadable note: {note:?}"
        );
    }

    // Symlink at daily-<provider>.json must not be read or replaced, and note must explain it.
    {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let target = tmp.path().join("real-target.json");
        fs::write(&target, b"{}").unwrap();
        let history = tmp.path().join("daily-codex.json");
        symlink(&target, &history).unwrap();
        let doc = make_acc().finish(now, "codex", tmp.path(), false);
        assert!(fs::symlink_metadata(&history)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"{}");
        assert_eq!(doc["totals"]["tokens"], 42);
        let note = doc["note"].as_str().unwrap_or("");
        assert!(
            note.to_ascii_lowercase().contains("could not be read"),
            "symlink daily history omitted unreadable note: {note:?}"
        );
    }

    // Unreadable permissions (0o000, when non-root) leave file untouched and report note.
    if tmos_ai_usage::private_file::current_euid().ok() != Some(0) {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = tmp.path().join("daily-codex.json");
        let raw = br#"{"2026-07-01":{"tokens":999,"prompts":5,"sessions":["s1"]}}"#;
        fs::write(&history, raw).unwrap();
        fs::set_permissions(&history, fs::Permissions::from_mode(0o000)).unwrap();
        let doc = make_acc().finish(now, "codex", tmp.path(), false);
        fs::set_permissions(&history, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            fs::read(&history).unwrap(),
            raw,
            "unreadable 0o000 daily history was overwritten"
        );
        assert_eq!(doc["totals"]["tokens"], 42);
        let note = doc["note"].as_str().unwrap_or("");
        assert!(
            note.to_ascii_lowercase().contains("could not be read"),
            "0o000 daily history omitted unreadable note: {note:?}"
        );
    }

    // Only missing ("not there") counts as empty and writes the new daily file without warning.
    {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let history = tmp.path().join("daily-codex.json");
        assert!(!history.exists());
        let doc = make_acc().finish(now, "codex", tmp.path(), false);
        assert!(history.is_file());
        assert_eq!(doc["totals"]["tokens"], 42);
        assert!(doc["note"].is_null());
    }
}

#[test]
fn launchers_run_current_programs_and_refuse_missing_or_outdated_ones() {
    let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let home = common::target_tempdir();
    let plugin = home.path().join("plugins/usage");
    let sources = plugin.join("rust/src");
    fs::create_dir_all(&sources).unwrap();
    fs::create_dir(plugin.join("bin")).unwrap();
    for name in [
        "Cargo.toml",
        "Cargo.lock",
        "rust/Cargo.toml",
        "rust/build.rs",
        "rust/src/lib.rs",
    ] {
        fs::write(plugin.join(name), name).unwrap();
    }
    common::link_executable(
        &repo_root.join("bin/launch.sh"),
        &plugin.join("bin/launch.sh"),
    );
    let launchers = [
        ("run-collector", "bin/tmos-ai-usage"),
        ("run-setup", "bin/tmos-ai-usage-setup"),
        ("tmos-ai-task", "target/release/tmos-ai-task"),
    ];
    for (launcher, _) in launchers {
        let name = Path::new("bin").join(launcher);
        common::link_executable(&repo_root.join(&name), &plugin.join(&name));
    }
    let record_build = || {
        let done = Command::new("bash")
            .args([
                "-c",
                r#"source "$1/bin/launch.sh" && source_checksum "$1" > "$1/bin/built-from""#,
                "bash",
            ])
            .arg(&plugin)
            .status()
            .unwrap();
        assert!(done.success());
    };
    let check = |expected: Result<(), &str>| {
        for (launcher, program) in launchers {
            let out = Command::new(plugin.join("bin").join(launcher))
                .args(["one", "two words"])
                .env("HOME", home.path())
                .output()
                .unwrap();
            let stderr = String::from_utf8(out.stderr).unwrap();
            match expected {
                Ok(()) => {
                    assert!(out.status.success(), "{launcher}: {stderr}");
                    let stdout = String::from_utf8(out.stdout).unwrap();
                    assert_eq!(stdout, format!("{program}|one|two words\n"));
                }
                Err(problem) => {
                    assert_eq!(out.status.code(), Some(127), "{launcher}: {stderr}");
                    assert!(out.stdout.is_empty(), "{launcher} started a program");
                    // The panel cuts messages at 160 characters.
                    let hint = "Run scripts/build.sh in ~/plugins/usage";
                    assert_eq!(stderr, format!("{problem} {hint}\n"));
                }
            }
        }
    };

    check(Err("The programs are not built yet."));

    // Programs of an earlier build elsewhere in the folder are not picked up.
    for (_, program) in launchers {
        let name = Path::new(program).file_name().unwrap();
        for old in ["target/debug", "rust/target/release", "rust/target/debug"] {
            common::write_script(&plugin.join(old).join(name), "#!/bin/sh\necho old\n", 0o755);
        }
    }
    check(Err("The programs are not built yet."));

    for (_, program) in launchers {
        let body = format!("#!/bin/sh\necho \"{program}|$1|$2\"\n");
        common::write_script(&plugin.join(program), &body, 0o755);
    }
    // Staged by a version that kept no record of its sources.
    check(Err("The programs are older than this plugin version."));
    record_build();
    check(Ok(()));

    // An update changes, adds or removes a source file; pages and other files need no build.
    fs::write(plugin.join("README.md"), "new text").unwrap();
    check(Ok(()));
    fs::write(sources.join("lib.rs"), "changed").unwrap();
    check(Err("The programs are older than this plugin version."));
    record_build();
    check(Ok(()));
    fs::write(sources.join("added.rs"), "").unwrap();
    check(Err("The programs are older than this plugin version."));
    fs::remove_file(sources.join("added.rs")).unwrap();
    check(Ok(()));
}

#[test]
fn epoch_times_round_to_the_microsecond_and_refuse_impossible_years() {
    use tmos_ai_usage::pi_activity::parse_pi_time;
    use tmos_ai_usage::schema::{from_epoch, iso};
    // 1.7e12 ms and a bit has no exact binary form in seconds: cutting it short loses a microsecond.
    for ms in [1_798_731_625_777_i64, 1_700_000_000_001, 1_767_225_599_999] {
        let secs = ms.div_euclid(1000);
        let expected = format!(
            "{}.{:03}000Z",
            iso(from_epoch(&json!(secs), "s").unwrap()).trim_end_matches('Z'),
            ms.rem_euclid(1000)
        );
        assert_eq!(iso(from_epoch(&json!(ms), "ms").unwrap()), expected);
        assert_eq!(iso(parse_pi_time(&json!(ms)).unwrap()), expected);
    }
    assert_eq!(
        iso(from_epoch(&json!(1_700_000_000.999_999_9), "s").unwrap()),
        "2023-11-14T22:13:21Z"
    );
    // Milliseconds declared as seconds are a mistake, not a date fifty thousand years from now.
    assert!(from_epoch(&json!(1_798_731_625_777_i64), "s").is_none());
    assert!(parse_pi_time(&json!(1_798_731_625_777_000_i64)).is_none());
}

/// An answer that arrived but cannot be used must not be reported as an unreachable network.
#[test]
fn unusable_answers_are_named_apart_from_network_failures() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    // Two answers per collector: a web page, then a declared length over the read limit.
    let server = std::thread::spawn(move || {
        let page =
            "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>";
        let huge = "HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n";
        for body in [page, page, huge, huge] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(body.as_bytes());
        }
    });
    for expected in ["ValueError", "ResponseTooLarge"] {
        let home = TempDir::new().unwrap();
        fs::create_dir_all(home.path().join(".codex")).unwrap();
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::write(
            home.path().join(".codex/auth.json"),
            json!({"tokens": {"access_token": "invented"}}).to_string(),
        )
        .unwrap();
        fs::write(
            home.path().join(".claude/.credentials.json"),
            json!({"claudeAiOauth": {"accessToken": "invented"}}).to_string(),
        )
        .unwrap();
        let state = home.path().join("state");
        let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
            .args(["--once", "--json", "--no-stats", "--no-offer-refresh"])
            .args(["--no-console-report", "--only", "codex", "--only"])
            .args(["claude-code", "--state-dir"])
            .arg(&state)
            .env_clear()
            .env("HOME", home.path())
            .env("TMOS_USAGE_ACCOUNTS_FILE", "")
            .env("CLAUDE_API_BASE", &base)
            .env("CODEX_BACKEND_BASE", &base)
            .output()
            .unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let note = |id: &str| {
            let rows = doc["providers"].as_array().unwrap();
            let row = rows.iter().find(|r| r["provider"] == id).unwrap();
            row["note"].as_str().unwrap().to_string()
        };
        assert!(
            note("codex").starts_with(&format!("{expected}: ")),
            "{}",
            note("codex")
        );
        assert!(
            note("claude-code").contains(&format!("({expected})")),
            "{}",
            note("claude-code")
        );
    }
    server.join().unwrap();
}

#[test]
fn refusals_name_the_line_the_field_the_file_and_the_provider() {
    let tmp = TempDir::new().unwrap();
    let path = |name: &str| tmp.path().join(name).display().to_string();
    let refusal = |program: &str, args: &[&str]| {
        let out = Command::new(program)
            .args(args)
            .env_clear()
            .env("HOME", tmp.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let task = env!("CARGO_BIN_EXE_tmos-ai-task");
    let (state, ledger, events) = (path("state"), path("state/ledger.json"), path("events"));
    let register = |event: &str, task_id: &str, at: &str| {
        json!({"type": "task_registered", "event_id": event, "task_id": task_id,
               "provider": "codex", "cohort": "invented", "started_at": at})
        .to_string()
    };
    let now = "2026-08-01T00:00:00Z";
    let good = register("one", "one", now);
    for (text, expected) in [
        (format!("{good}\n\n{{\"cut"), "invalid JSON on event line 3"),
        (
            register("two", "two", "9999-12-31T23:59:59-01:00"),
            "started_at must be a valid ISO-8601 time",
        ),
        (
            register("two", "two", "0001-01-01T00:00:00+01:00"),
            "started_at must be a valid ISO-8601 time",
        ),
        (register("two", "not an id", now), "invalid task_id"),
        (register("not an id", "two", now), "invalid event_id"),
        (
            register("two", "two", "2026-08-01"),
            "started_at must be a valid ISO-8601 time with a timezone",
        ),
    ] {
        fs::write(&events, text).unwrap();
        let args = ["ledger", "ingest", "--ledger", &ledger, "--events", &events];
        let said = refusal(task, &args);
        assert!(said.contains(expected), "{said}");
    }
    let interval = ["--start", now, "--end", "2026-09-01"];
    let mut args = vec!["ledger", "summary", "--ledger", &ledger];
    args.extend(["--provider", "codex", "--cohort", "invented"]);
    args.extend(interval);
    assert!(refusal(task, &args).contains("end must be a valid ISO-8601 time"));

    let usage = env!("CARGO_BIN_EXE_tmos-ai-usage");
    let (invoice, evidence) = (path("invoice.json"), path("receipt"));
    let args = [
        "billing",
        "--state-dir",
        &state,
        "--invoice",
        &invoice,
        "--evidence",
        &evidence,
    ];
    assert!(refusal(usage, &args).contains("cannot read the invoice file"));
    fs::write(&invoice, "{}").unwrap();
    assert!(refusal(usage, &args).contains("cannot read the evidence file"));

    let deck = env!("CARGO_BIN_EXE_pilotdeck-import");
    let args = ["--log", &path("absent.jsonl"), "--ledger", &ledger];
    assert!(refusal(deck, &args).contains("cannot read absent.jsonl: file not found"));
}

// The panel lists the figures of a report in the order in which usage.json gives them.
#[test]
fn usage_json_keeps_the_report_figures_in_reading_order() {
    let home = TempDir::new().unwrap();
    let state = home.path().join("state");
    let imports = state.join("imports");
    fs::create_dir_all(&imports).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        imports.join("opencode.json"),
        json!({
            "items": [{
                "id": "r1", "requestID": "q1", "workspaceID": "w1",
                "category": "inference", "provider": "opencode", "model": "demo-m",
                "product": "go", "outcome": "succeeded", "startedAt": 1000,
                "durationMs": 42, "statusCode": 200, "inputTokens": 12,
                "outputTokens": 8, "cacheReadTokens": 3, "reasoningTokens": 1
            }],
            "truncated": false, "until": 2000
        })
        .to_string(),
    )
    .unwrap();
    // Twice: the second run reads the stored summary back instead of the import.
    for _ in 0..2 {
        let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
            .args(["--once", "--only", "opencode-go", "--no-stats"])
            .args(["--no-offer-refresh", "--no-console-report", "--state-dir"])
            .arg(&state)
            .env("HOME", home.path())
            .env("TMOS_USAGE_PROVIDERS_DIR", home.path().join("none"))
            .env("TMOS_USAGE_ACCOUNTS_FILE", "")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = fs::read_to_string(state.join("usage.json")).unwrap();
        let order = |keys: &[&str]| {
            let at: Vec<_> = keys
                .iter()
                .map(|k| text.find(&format!("\"{k}\":")).expect(k))
                .collect();
            assert!(at.is_sorted(), "{keys:?} are at {at:?}");
        };
        order(&["schema_version", "observed_at", "providers", "totals"]);
        order(&[
            "Requests",
            "Successful requests",
            "Attempts",
            "Retry attempts",
            "Latency p50 (ms)",
            "Latency p95 (ms)",
            "Input tokens",
            "Output tokens",
            "Cache-read tokens",
            "Reasoning tokens",
        ]);
    }
}
