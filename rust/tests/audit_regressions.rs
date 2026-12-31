#![cfg(unix)]
//! Regression tests proving concrete faults found during the second-look audit.

mod common;

use chrono::{Duration, TimeZone, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};
use tempfile::TempDir;
use tmos_ai_usage::agy_usage;
use tmos_ai_usage::collectors::{collect_claude_code_with_fetcher, BUILTIN_IDS};
use tmos_ai_usage::definitions::{
    definition_url, definitions_dirs, parse_definition, validate_definition,
};
use tmos_ai_usage::http_guard::{http_json, read_bounded, HttpError};
use tmos_ai_usage::outcomes;
use tmos_ai_usage::parsers::{parse_clinepass, parse_codex};
use tmos_ai_usage::pi_activity::{self, parse_pi_time};
use tmos_ai_usage::pilotdeck::{ParseOptions, PilotDeckParser};
use tmos_ai_usage::private_file::{ensure_private_dir, write_atomic};
use tmos_ai_usage::ranking::{rank_activity, rank_providers};
use tmos_ai_usage::report::{
    billing, console, ingest as report_ingest, offers, provider, FetchError, Fetcher,
};
use tmos_ai_usage::schema::{display_path, parse_iso_str, round_1, round_2, sha256_hex};
use tmos_ai_usage::stats::{
    claude_contribution, cline_contribution, codex_local_rate_limits, command_code_contribution,
    scan_opencode_stats, scan_transcripts, FileContribution,
};
use tmos_ai_usage::tasks::{ingest as task_ingest, ledger, runner};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn fixed_now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 21, 20, 0, 0).unwrap()
}

struct StubFetcher {
    responses: std::cell::RefCell<std::collections::VecDeque<Result<Vec<u8>, FetchError>>>,
    urls: std::cell::RefCell<Vec<String>>,
}

impl StubFetcher {
    fn new(items: Vec<Result<Value, FetchError>>) -> Self {
        Self {
            responses: std::cell::RefCell::new(
                items
                    .into_iter()
                    .map(|r| r.map(|v| v.to_string().into_bytes()))
                    .collect(),
            ),
            urls: std::cell::RefCell::new(Vec::new()),
        }
    }
}

impl Fetcher for StubFetcher {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _limit: usize,
    ) -> Result<Vec<u8>, FetchError> {
        self.urls.borrow_mut().push(url.to_string());
        self.responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Err(FetchError::Http))
    }
}

#[test]
fn fault_01_codex_and_definition_duration_reset_overflow_does_not_panic() {
    let now = fixed_now();
    let codex_payload = json!({
        "rate_limit": {
            "primary_window": {
                "used_percent": 15.0,
                "limit_window_seconds": 18000,
                "reset_after_seconds": 1e15
            }
        }
    });
    let row = parse_codex(&codex_payload, Some(now));
    assert_eq!(row["status"], "ok");
    assert_eq!(row["windows"][0]["resets_at"], Value::Null);

    let def_doc = json!({
        "definition_version": 1,
        "id": "overflow-test",
        "endpoint": {
            "url": "https://api.example.invalid/usage",
            "credential": {"kind": "none"}
        },
        "windows": [{
            "kind": "percent",
            "window": "5h",
            "path": "used",
            "reset": {"path": "after", "format": "duration_s"}
        }]
    });
    let spec = validate_definition(&def_doc, "overflow.json").unwrap();
    let parsed = parse_definition(&spec, &json!({"used": 20.0, "after": 1e15}), Some(now));
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["windows"][0]["resets_at"], Value::Null);
}

#[test]
fn fault_02_http_guard_timeout_no_gzip_and_case_insensitive_headers() {
    // 1. Infinite timeout must not panic.
    let err = read_bounded("file:///etc/passwd", &HashMap::new(), f64::INFINITY, 64);
    assert!(matches!(err, Err(HttpError::InvalidScheme(_))));

    // 2. Request must not advertise Accept-Encoding: gzip and lowercase extra header must
    // deterministically override default User-Agent across repeated requests.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let mut seen_requests = Vec::new();
        for _ in 0..8 {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                seen_requests.push(req);
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                let _ = stream.write_all(resp.as_bytes());
            }
        }
        seen_requests
    });
    let mut extra = HashMap::new();
    extra.insert("user-agent".to_string(), "custom-agent/9".to_string());
    for _ in 0..8 {
        let val = http_json(
            &format!("http://{addr}/usage"),
            None,
            Some(&extra),
            Some(2.0),
        )
        .unwrap();
        assert_eq!(val, json!({}));
    }
    let reqs = server.join().unwrap();
    assert_eq!(reqs.len(), 8);
    for req in reqs {
        let lower = req.to_ascii_lowercase();
        assert!(
            !lower.contains("accept-encoding: gzip"),
            "unexpected gzip advertisement in request:\n{req}"
        );
        assert!(
            lower.contains("user-agent: custom-agent/9")
                && !lower.contains("user-agent: tmos-usage-collector"),
            "lowercase extra header did not cleanly replace default User-Agent:\n{req}"
        );
    }

    // 3. Unsolicited gzip body whose compressed wire bytes exceed limit must be rejected.
    let listener_gz = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_gz = listener_gz.local_addr().unwrap();
    let srv_gz = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener_gz.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            // Valid gzip header with huge FCOMMENT (4096 bytes) + empty payload -> > 64 wire bytes.
            let mut gz = vec![0x1f, 0x8b, 0x08, 0x10, 0, 0, 0, 0, 0, 255];
            gz.extend(std::iter::repeat_n(b'a', 4096));
            gz.push(0); // end FCOMMENT
            gz.extend_from_slice(&[0x03, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                gz.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&gz);
            let _ = stream.write_all(b"\r\n0\r\n\r\n");
        }
    });
    let gz_err = read_bounded(&format!("http://{addr_gz}/gz"), &HashMap::new(), 2.0, 64);
    let _ = srv_gz.join();
    assert!(
        matches!(gz_err, Err(HttpError::ResponseTooLarge(_))),
        "expected ResponseTooLarge for oversized gzip wire stream, got {gz_err:?}"
    );
}

#[test]
fn fault_03_definition_url_invalid_base_env_never_falls_back_to_live_url() {
    let doc = json!({
        "definition_version": 1,
        "id": "acme-env-test",
        "endpoint": {
            "url": "https://live.example.invalid/v1/usage",
            "base_url_env": "TMOS_TEST_BAD_BASE_OVERRIDE",
            "credential": {"kind": "none"}
        },
        "windows": [{"kind": "percent", "window": "5h", "path": "pct"}]
    });
    let spec = validate_definition(&doc, "acme.json").unwrap();
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMOS_TEST_BAD_BASE_OVERRIDE", "127.0.0.1:9");
    let resolved = definition_url(&spec);
    std::env::remove_var("TMOS_TEST_BAD_BASE_OVERRIDE");
    assert!(
        !resolved.contains("live.example.invalid"),
        "invalid base_url_env fell back to live URL: {resolved}"
    );
}

#[test]
fn fault_04_definitions_unicode_label_null_timeout_debug_errors_and_plugin_dir() {
    // 1. 31-character non-ASCII label (93 UTF-8 bytes) must be accepted (<= 60 chars).
    let uni_doc = json!({
        "definition_version": 1,
        "id": "uni-prov",
        "label": "é".repeat(31),
        "endpoint": {"url": "https://example.invalid/u", "credential": {"kind": "none"}},
        "windows": [{"kind": "percent", "window": "5h", "path": "p"}]
    });
    assert!(
        validate_definition(&uni_doc, "uni.json").is_ok(),
        "31-char non-ASCII label rejected as >60 chars"
    );

    // 2. Explicit `"timeout_s": null` must be rejected (matches Python).
    let null_to = json!({
        "definition_version": 1,
        "id": "null-to",
        "endpoint": {"url": "https://example.invalid/u", "credential": {"kind": "none"}, "timeout_s": null},
        "windows": [{"kind": "percent", "window": "5h", "path": "p"}]
    });
    assert!(
        validate_definition(&null_to, "null-to.json").is_err(),
        "explicit timeout_s: null should be rejected"
    );

    // 3. Error messages must not leak Rust Debug wrappers (`Some(...)` / `Number(...)`).
    let bad_kind = json!({
        "definition_version": 1,
        "id": "bad-kind",
        "endpoint": {"url": "https://example.invalid/u", "credential": {"kind": "none"}},
        "windows": [{"kind": "graphql", "window": "5h", "path": "p"}]
    });
    let err = validate_definition(&bad_kind, "bad.json").unwrap_err();
    assert!(
        err.contains("windows[0].kind is 'graphql'") && !err.contains("Some("),
        "unexpected Debug format in error: {err}"
    );

    // 4. definitions_dirs() must include <plugin_dir>/providers.d when TMOS_USAGE_PROVIDERS_DIR is unset.
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let plugin_defs = tmp.path().join("providers.d");
    fs::create_dir(&plugin_defs).unwrap();
    let canon_plugin_defs = fs::canonicalize(&plugin_defs).unwrap();
    std::env::remove_var("TMOS_USAGE_PROVIDERS_DIR");
    std::env::set_var("TMOS_USAGE_PLUGIN_DIR", tmp.path());
    let dirs = definitions_dirs();
    std::env::remove_var("TMOS_USAGE_PLUGIN_DIR");
    assert!(
        dirs.iter()
            .any(|d| d == &canon_plugin_defs || d == &plugin_defs),
        "definitions_dirs omitted plugin providers.d: {dirs:?}"
    );
}

#[test]
fn fault_05_claude_stale_reading_preserves_valid_windows_when_another_has_null_reset() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let creds = tmp.path().join("creds.json");
    let cfg = tmp.path().join("claude.json");
    let t0 = fixed_now();

    fs::write(
        &creds,
        json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat01-null-reset-test-token-1234567890",
                "subscriptionType": "max",
                "expiresAt": (t0 + Duration::hours(2)).timestamp_millis()
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &cfg,
        json!({"oauthAccount": {"accountUuid": "acct-null-reset"}}).to_string(),
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let c1 = calls.clone();
    let ok_with_null = move |_u: &str, _t: &str, _h: &HashMap<String, String>| {
        c1.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "five_hour": {"utilization": 0.0, "resets_at": null},
            "seven_day": {"utilization": 42.0, "resets_at": "2026-09-25T00:00:00Z"}
        }))
    };
    let r1 = collect_claude_code_with_fetcher(
        t0,
        &state,
        Some(&creds),
        Some(&cfg),
        Some(&ok_with_null),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r1["status"], "ok");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Within 600s call interval: must reuse cached `week` window without firing another API call.
    let r2 = collect_claude_code_with_fetcher(
        t0 + Duration::seconds(120),
        &state,
        Some(&creds),
        Some(&cfg),
        Some(&ok_with_null),
        "claude-code",
        None,
        None,
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "re-fetched inside 600s interval"
    );
    assert_eq!(r2["status"], "ok");
    assert_eq!(r2["windows"].as_array().unwrap().len(), 1);
    assert_eq!(r2["windows"][0]["name"], "week");

    // On 429 after 600s: must serve `week` as stale, not empty estimate.
    let c2 = calls.clone();
    let rate_limited = move |_u: &str, _t: &str, _h: &HashMap<String, String>| {
        c2.fetch_add(1, Ordering::SeqCst);
        Err(HttpError::HttpStatus {
            code: 429,
            retry_after: Some("900".to_string()),
        })
    };
    let r3 = collect_claude_code_with_fetcher(
        t0 + Duration::seconds(700),
        &state,
        Some(&creds),
        Some(&cfg),
        Some(&rate_limited),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r3["status"], "stale", "got: {r3}");
    assert_eq!(r3["windows"][0]["name"], "week");
}

#[test]
fn fault_06_transcript_scanners_survive_invalid_utf8_bytes() {
    let tmp = TempDir::new().unwrap();
    let now = fixed_now();

    // Claude Code JSONL with invalid UTF-8 on line 1, valid usage on line 2.
    let claude_path = tmp.path().join("claude.jsonl");
    let mut raw = b"{\"garbage\":\"\xff\xfe\"}\n".to_vec();
    raw.extend_from_slice(
        br#"{"timestamp":"2026-09-21T19:00:00Z","message":{"id":"m1","model":"c-test","usage":{"input_tokens":500,"output_tokens":100}}}"#,
    );
    raw.push(b'\n');
    fs::write(&claude_path, &raw).unwrap();
    let cc = claude_contribution(&claude_path, now);
    let claude_toks: i64 = cc.days.values().map(|d| d.tokens).sum();
    assert_eq!(
        claude_toks, 600,
        "invalid UTF-8 truncated Claude transcript"
    );

    // Command Code JSONL with invalid UTF-8 on line 1, valid usage on line 2.
    let cmd_path = tmp.path().join("cmd.jsonl");
    let mut cmd_raw = b"\xff\xfe\n".to_vec();
    cmd_raw.extend_from_slice(
        br#"{"timestamp":"2026-09-21T19:00:00Z","model":"m","usage":{"inputTokens":300,"outputTokens":50}}"#,
    );
    cmd_raw.push(b'\n');
    fs::write(&cmd_path, &cmd_raw).unwrap();
    let cmc = command_code_contribution(&cmd_path, now);
    let cmd_toks: i64 = cmc.days.values().map(|d| d.tokens).sum();
    assert_eq!(
        cmd_toks, 350,
        "invalid UTF-8 truncated Command Code transcript"
    );

    // Codex local rate limits JSONL with invalid UTF-8 on line 1, valid rate_limits on line 2.
    let codex_dir = tmp.path().join("codex");
    fs::create_dir(&codex_dir).unwrap();
    let mut codex_raw = b"\xff\xfe\n".to_vec();
    codex_raw.extend_from_slice(
        br#"{"timestamp":"2026-09-21T19:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":33,"window_minutes":300,"resets_at":1790030000}}}}"#,
    );
    codex_raw.push(b'\n');
    fs::write(codex_dir.join("rollout.jsonl"), &codex_raw).unwrap();
    let limits = codex_local_rate_limits(now, Some(&codex_dir));
    assert!(
        limits["windows"].as_array().is_some_and(|w| !w.is_empty()),
        "invalid UTF-8 truncated Codex local rate limits: {limits}"
    );
}

#[test]
fn fault_07_json_fallback_fields_ignore_explicit_null_and_empty_strings() {
    let tmp = TempDir::new().unwrap();
    let now = fixed_now();

    // 1. Cline session with aggregateUsage: null and usage populated.
    let cline_file = tmp.path().join("sess.json");
    fs::write(
        &cline_file,
        json!({
            "started_at": "2026-09-21T18:00:00Z",
            "model": "demo",
            "metadata": {"aggregateUsage": null, "usage": {"inputTokens": 400, "outputTokens": 100}}
        })
        .to_string(),
    )
    .unwrap();
    let cl = cline_contribution(&cline_file, now);
    assert_eq!(cl.days.values().map(|d| d.tokens).sum::<i64>(), 500);

    // 2. Pi scan with row.timestamp: null (falling back to message.timestamp) and empty id "".
    let pi_dir = tmp.path().join("pi");
    fs::create_dir(&pi_dir).unwrap();
    let ts = "2026-09-21T18:00:00Z";
    fs::write(
        pi_dir.join("s.jsonl"),
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"type": "session", "id": "s1"}),
            json!({"type": "message", "id": "", "timestamp": null, "message": {"role": "user", "timestamp": ts}}),
            json!({"type": "message", "id": "a1", "timestamp": ts, "message": {"role": "assistant", "provider": "commandcode"}}),
            json!({"type": "message", "id": "", "timestamp": "", "message": {"role": "user", "timestamp": ts}}),
            json!({"type": "message", "id": "a2", "timestamp": ts, "message": {"role": "assistant", "provider": "commandcode"}}),
        ),
    )
    .unwrap();
    let pi_counts = pi_activity::scan(Some(&pi_dir), Some(now));
    assert_eq!(
        pi_counts.get("command-code").map(|c| c.turns),
        Some(2),
        "Pi scan dropped null-timestamp or collided empty-id turns: {pi_counts:?}"
    );

    // 3. Claude contribution with message.id: null falling back to row.uuid for dedup.
    let claude_dup = tmp.path().join("claude-dup.jsonl");
    let row = json!({
        "uuid": "same-uuid",
        "timestamp": "2026-09-21T18:00:00Z",
        "message": {"id": null, "model": "m", "usage": {"input_tokens": 100, "output_tokens": 50}}
    });
    fs::write(&claude_dup, format!("{row}\n{row}\n")).unwrap();
    let cd = claude_contribution(&claude_dup, now);
    assert_eq!(cd.days.values().map(|d| d.tokens).sum::<i64>(), 150);

    // 4. parse_clinepass displayName: null falling back to name.
    let cp = parse_clinepass(
        &json!({
            "plan": {
                "displayName": null,
                "name": "Cline Pass",
                "entitlements": {"cline_pass": {"inferenceCapThreshold": {"last5HoursUsageCostUSDPerUser": 100}}}
            }
        }),
        &json!([]),
        Some(now),
    );
    assert_eq!(cp["plan"], "Cline Pass");

    // 5. rank_providers id: null falling back to provider.
    let ranked = rank_providers(&[json!({"id": null, "provider": "codex"})], None);
    assert_eq!(ranked[0].id, "codex");
}

#[test]
fn fault_08_cline_history_scope_matches_python_json_dumps_hash() {
    let tmp = TempDir::new().unwrap();
    let base = "https://api.cline.bot";
    let user = "acct-1";
    let f = StubFetcher::new(vec![
        Ok(json!({"id": user})),
        Ok(json!({"items": [{"id": "r1", "promptTokens": 10}]})),
    ]);
    let _ = provider::cline_report(&f, "k", base, 10, Some(tmp.path()), fixed_now()).unwrap();

    // The history files made before the move to Rust use: hashlib.sha256(json.dumps([base, str(user)]).encode()).hexdigest()
    let expected_scope = sha256_hex(format!("[\"{base}\", \"{user}\"]").as_bytes());
    let expected_path = tmp
        .path()
        .join(format!("cline-history-{expected_scope}.json"));
    assert!(
        expected_path.is_file(),
        "expected Python-compatible checkpoint filename {expected_path:?}"
    );
}

#[test]
fn fault_09_command_report_includes_numeric_org_id() {
    let f = StubFetcher::new(vec![
        Ok(json!({"org": {"id": 42}})),
        Ok(json!({"totalCount": 1, "completedCount": 1})),
    ]);
    let _ = provider::command_report(
        &f,
        "k",
        "https://api.example.invalid",
        &json!({"currentPeriodStart": "2026-09-01T00:00:00Z"}),
        fixed_now(),
    )
    .unwrap();
    assert!(
        f.urls.borrow().last().unwrap().contains("orgId=42"),
        "numeric org.id was dropped: {:?}",
        f.urls.borrow()
    );
}

#[test]
fn fault_10_billing_console_and_ledger_sub_microsecond_timestamps_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let ev = tmp.path().join("receipt.txt");
    fs::write(&ev, b"invoice-evidence-bytes").unwrap();

    // 1. Sub-microsecond paid_at must be idempotent on repeat import.
    let inv = json!({
        "id": "inv-ns-1",
        "provider": "codex",
        "currency": "USD",
        "paid_at": "2026-09-23T12:47:17.123456789Z",
        "base_usd": 20, "discount_usd": 0, "tax_usd": 0, "paid_usd": 20,
        "source_ref": "ref"
    });
    assert!(billing::import_invoice(tmp.path(), &inv, &ev).unwrap());
    assert!(
        !billing::import_invoice(tmp.path(), &inv, &ev).unwrap(),
        "idempotent re-import of sub-microsecond invoice failed"
    );

    // 2. Sub-microsecond service interval that truncates to start == end must be rejected, not poison ledger.
    let tmp2 = TempDir::new().unwrap();
    let ev2 = tmp2.path().join("r2.txt");
    fs::write(&ev2, b"ev2").unwrap();
    let tiny_interval = json!({
        "id": "inv-tiny",
        "provider": "codex",
        "currency": "USD",
        "paid_at": "2026-09-23T12:00:00Z",
        "base_usd": 20, "discount_usd": 0, "tax_usd": 0, "paid_usd": 20,
        "service_start": "2026-09-01T00:00:00.000000100Z",
        "service_end": "2026-09-01T00:00:00.000000900Z",
        "source_ref": "ref"
    });
    assert!(
        billing::import_invoice(tmp2.path(), &tiny_interval, &ev2).is_err(),
        "sub-microsecond interval truncated to start==end should be rejected"
    );

    // 3. Console CSV duplicate rows differing only in sub-microsecond nanoseconds deduplicate like Python.
    let csv = concat!(
        "id,provider,model,billing_source,cost_micro_cents,created_at,input_tokens,output_tokens,reasoning_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens\n",
        "r1,opencode,demo,managed,100,2026-09-24T12:00:00.123456100Z,1,1,0,0,0,0\n",
        "r1,opencode,demo,managed,100,2026-09-24T12:00:00.123456200Z,1,1,0,0,0,0\n"
    );
    let parsed_csv = console::parse(csv.as_bytes(), fixed_now()).unwrap();
    assert_eq!(parsed_csv["metrics"]["Console records"], 1);

    // 4. Outcome ledger summarize matches sub-microsecond start boundary after truncation.
    let lp = tmp.path().join("outcome-ledger.json");
    ledger::ingest(
        &lp,
        &[json!({
            "type": "task_registered", "event_id": "e-ns", "task_id": "t-ns",
            "provider": "codex", "cohort": "c", "started_at": "2026-09-01T00:00:00.000000500Z"
        })],
    )
    .unwrap();
    let sum = ledger::summarize(
        &lp,
        "codex",
        "c",
        "2026-09-01T00:00:00.000000500Z",
        "2026-09-02T00:00:00Z",
    )
    .unwrap();
    assert_eq!(sum["counts"]["tasks"], 1);
}

#[test]
fn fault_11_offers_script_fake_close_tag_year_validation_and_symlink_plugin_dir() {
    let now = fixed_now();
    // 1. `</script_fake>` inside <script> must NOT end the script block.
    let html =
        b"<script>const t = '</script_fake>'; const s = 'DEAL minimax-m3 2x usage.';</script>";
    assert!(
        offers::parse(html, now).is_err(),
        "fake </script_fake> prematurely exited <script> and emitted bogus offer"
    );

    // 2. Non-4-digit / year-0000 expiry date must be rejected.
    let bad_obs = json!({
        "schema_version": 1,
        "observed_at": "2026-09-21T19:00:00Z",
        "fresh_for_seconds": 3600,
        "offers": [{
            "provider": "command-code",
            "model": "minimax-m3",
            "description": "2x usage",
            "terms": "Ad",
            "source": offers::URL,
            "expires_date": "+2026-09-28"
        }]
    });
    assert!(offers::validate_observation(&bad_obs, now, false).is_err());

    // 3. Bundled offers must load when TMOS_USAGE_PLUGIN_DIR is a symlink.
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let link_plugin = tmp.path().join("plugin-link");
    symlink(&repo_root, &link_plugin).unwrap();
    std::env::set_var("TMOS_USAGE_PLUGIN_DIR", &link_plugin);
    let res = offers::bundled_offers();
    std::env::remove_var("TMOS_USAGE_PLUGIN_DIR");
    assert!(
        res.is_ok(),
        "symlinked TMOS_USAGE_PLUGIN_DIR failed: {res:?}"
    );
}

#[test]
fn fault_12_report_ingest_malformed_mtime_and_dotfile_json() {
    let tmp = TempDir::new().unwrap();
    let inbox = tmp.path().join("imports");
    fs::create_dir(&inbox).unwrap();

    // 1. Existing console-summary.json with malformed `source_modified_at: "bad"` must NOT be overwritten.
    let prior = json!({"source_modified_at": "bad", "metrics": {"Console records": 99}});
    write_atomic(
        &tmp.path().join("console-summary.json"),
        serde_json::to_vec(&prior).unwrap().as_slice(),
    )
    .unwrap();
    let csv = b"id,provider,model,billing_source,cost_micro_cents,created_at,input_tokens,output_tokens,reasoning_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens\nr1,opencode,demo,managed,100,2026-09-21T12:00:00Z,1,1,0,0,0,0\n";
    let csv_path = inbox.join("sample.csv");
    fs::write(&csv_path, csv).unwrap();
    fs::File::open(&csv_path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + StdDuration::from_secs(1_790_000_000))
        .unwrap();
    let r = report_ingest::ingest(tmp.path(), None, fixed_now()).unwrap();
    assert_eq!(r["rejected"], 1);
    let kept: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("console-summary.json")).unwrap())
            .unwrap();
    assert_eq!(kept, prior);

    // 2. Dotfile `.json` is not a `.json` suffix export and must be ignored.
    let tmp2 = TempDir::new().unwrap();
    let inbox2 = tmp2.path().join("imports");
    fs::create_dir(&inbox2).unwrap();
    fs::write(inbox2.join(".json"), b"not an export").unwrap();
    let r2 = report_ingest::ingest(tmp2.path(), None, fixed_now()).unwrap();
    assert_eq!(r2["rejected"], 0);
}

#[test]
fn fault_13_tasks_ledger_rejects_explicit_null_finalized_at() {
    let tmp = TempDir::new().unwrap();
    let lp = tmp.path().join("outcome-ledger.json");
    let doc = json!({
        "schema_version": 3,
        "events": {},
        "tasks": {
            ("a".repeat(64)): {
                "provider": "codex",
                "cohort": "fixes",
                "started_at": "2026-09-10T00:00:00Z",
                "last_event_at": "2026-09-10T00:00:00Z",
                "status": "pending",
                "turns": 1,
                "errors": 0,
                "reopened_count": 0,
                "validation_evidence": [],
                "finalized_at": null
            }
        }
    });
    write_atomic(&lp, serde_json::to_vec(&doc).unwrap().as_slice()).unwrap();
    // outcomes::summarize already rejects `"finalized_at": null`; tasks::ledger must agree.
    assert!(outcomes::summarize(tmp.path(), fixed_now()).is_none());
    assert!(
        ledger::load_shared(&lp).is_err(),
        "tasks::ledger accepted explicit finalized_at: null while outcomes::summarize rejected it"
    );
}

#[test]
fn fault_14_tasks_ingest_fails_closed_on_non_utf8_jsonl_filename() {
    let tmp = TempDir::new().unwrap();
    let inbox = tmp.path().join("outcome-events");
    fs::create_dir(&inbox).unwrap();
    let bad_name = std::ffi::OsStr::from_bytes(b"bad-\xff.jsonl");
    fs::write(inbox.join(bad_name), b"{}\n").unwrap();
    let status = task_ingest::status(tmp.path());
    assert!(
        status.is_err() || status.as_ref().is_ok_and(|s| s.unresolved_files > 0),
        "non-UTF-8 .jsonl filename was silently ignored: {status:?}"
    );
}

#[test]
fn fault_15_tasks_runner_monotonic_pending_clock_empty_artifact_and_pre_exec_clear() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();

    // 1. Pending task whose last_event_at is slightly ahead of wall clock (NTP step backward).
    let future_ts = "2099-01-01T00:00:00Z";
    ledger::ingest(
        &state.join("outcome-ledger.json"),
        &[json!({
            "type": "task_registered",
            "event_id": "reg-future",
            "task_id": "task-clock",
            "provider": "codex",
            "cohort": "c",
            "started_at": future_ts
        })],
    )
    .unwrap();
    let rec = runner::run_task(
        state,
        "codex",
        "c",
        "task-clock",
        &["true".into()],
        None,
        None,
    );
    assert!(
        rec.is_ok(),
        "pending task with future timestamp failed: {rec:?}"
    );

    // 2. Empty `--artifact ""` should not bind an unavailable artifact.
    let empty_art = runner::run_task(
        state,
        "codex",
        "c",
        "task-empty-art",
        &["true".into()],
        Some(Path::new("")),
        None,
    )
    .unwrap();
    assert_eq!(empty_art["artifact_bound"], false);
}

#[test]
fn fault_16_pi_turn_writer_atomic_sidecar_and_sub_microsecond_started_at() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("events");
    let task_id = format!("pi:{}", "a".repeat(64));
    let log = root.join(format!("pi-{}.jsonl", "a".repeat(64)));
    let sidecar = log.with_extension("jsonl.assistant-errors.json");

    // 1. Sub-microsecond occurred_at must not emit occurred_at < started_at.
    let obs = json!({
        "task_id": task_id,
        "event_id": format!("pi-turn:{}", "b".repeat(64)),
        "provider": "clinepass",
        "occurred_at": "2026-01-10T16:30:15.000000500Z",
        "assistant_error": false,
        "errors": 0
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_pi-turn-writer"))
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(obs.to_string().as_bytes())
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    let rows: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let t_start =
        chrono::DateTime::parse_from_rfc3339(rows[0]["started_at"].as_str().unwrap()).unwrap();
    let t_turn =
        chrono::DateTime::parse_from_rfc3339(rows[1]["occurred_at"].as_str().unwrap()).unwrap();
    assert!(
        t_turn >= t_start,
        "turns_recorded.occurred_at ({t_turn}) < task_registered.started_at ({t_start})"
    );

    // 2. Rejected observation at 5000-line limit must NOT mutate assistant-errors sidecar.
    let mut history = format!("{}\n", rows[0]);
    for n in 0..4999 {
        let ev = json!({
            "type": "turns_recorded", "task_id": task_id,
            "event_id": format!("pi-turn:{n:064x}"), "turns": 1, "errors": 0,
            "occurred_at": "2026-01-10T16:30:15Z"
        });
        history.push_str(&format!("{ev}\n"));
    }
    fs::write(&log, &history).unwrap();
    fs::set_permissions(&log, Permissions::from_mode(0o600)).unwrap();
    let rejected = json!({
        "task_id": task_id,
        "event_id": format!("pi-turn:{}", "f".repeat(64)),
        "provider": "clinepass",
        "occurred_at": "2026-01-10T16:30:16Z",
        "assistant_error": true,
        "errors": 0
    });
    let mut child2 = Command::new(env!("CARGO_BIN_EXE_pi-turn-writer"))
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(rejected.to_string().as_bytes())
        .unwrap();
    assert!(!child2.wait_with_output().unwrap().status.success());
    assert!(
        !sidecar.exists(),
        "rejected observation created assistant-errors sidecar"
    );
}

#[test]
fn fault_17_setup_shebang_check_and_symlinked_plugin_dir() {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = dir.path();
    let plugin = root.join("real-plugin");
    let bin_dir = plugin.join("bin");
    let pi_dir = plugin.join("integration/pi");
    let home = root.join("home");
    let state = root.join("state");
    let empty_path = root.join("empty-bin");
    for d in [&bin_dir, &pi_dir, &home, &empty_path] {
        fs::create_dir_all(d).unwrap();
    }
    fs::set_permissions(&home, Permissions::from_mode(0o700)).unwrap();
    let task_script = bin_dir.join("tmos-ai-task");
    fs::write(&task_script, "#!/usr/bin/env bash\nexit 0\n").unwrap();
    fs::set_permissions(&task_script, Permissions::from_mode(0o755)).unwrap();
    for (name, body) in [
        ("index.js", "// index\n"),
        ("observer.js", "// obs\n"),
        ("package.json", "{}\n"),
        ("pi-turn-writer", "#!/bin/sh\nexit 0\n"),
    ] {
        let p = pi_dir.join(name);
        fs::write(&p, body).unwrap();
        if name == "pi-turn-writer" {
            fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
        }
    }

    // 1. With a >2 byte `#!` script and empty PATH (no bash/readlink), task_command.available must be false.
    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
        .args(["status", "--state-dir"])
        .arg(&state)
        .arg("--plugin-dir")
        .arg(&plugin)
        .env("HOME", &home)
        .env("PATH", &empty_path)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doc["task_command"]["available"], false,
        "setup missed shebang script when bash/readlink absent: {doc}"
    );

    // 2. Symlinked --plugin-dir with copied Pi tree must succeed and report installed: true.
    let dest_pi = home.join(".pi/agent/extensions/tmos-ai-usage");
    fs::create_dir_all(&dest_pi).unwrap();
    for rel in [
        ".pi",
        ".pi/agent",
        ".pi/agent/extensions",
        ".pi/agent/extensions/tmos-ai-usage",
    ] {
        fs::set_permissions(home.join(rel), Permissions::from_mode(0o700)).unwrap();
    }
    for entry in fs::read_dir(&pi_dir).unwrap() {
        let entry = entry.unwrap();
        let target = dest_pi.join(entry.file_name());
        fs::copy(entry.path(), &target).unwrap();
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&target, Permissions::from_mode(mode)).unwrap();
    }
    let link_plugin = root.join("plugin-symlink");
    symlink(&plugin, &link_plugin).unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage-setup"))
        .args(["status", "--state-dir"])
        .arg(&state)
        .arg("--plugin-dir")
        .arg(&link_plugin)
        .env("HOME", &home)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "symlinked --plugin-dir failed: {}",
        String::from_utf8_lossy(&out2.stdout)
    );
    let doc2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(doc2["pi_observer"]["installed"], true);
}

#[test]
fn fault_18_pilotdeck_subagent_id_hash_blank_session_id_iso_and_u64_overflow() {
    // 1. Untrimmed subagentId must hash identically to Python.
    let line = json!({
        "at": "2026-01-15T10:00:00.000Z",
        "sessionKey": "s1",
        "event": {
            "type": "agent_status",
            "event": "subagent_started",
            "detail": {"subagentId": " sub-1 "}
        }
    })
    .to_string()
        + "\n";
    let mut parser = PilotDeckParser::new(ParseOptions::default());
    parser
        .read_stream(line.as_bytes(), "sub.jsonl", None)
        .unwrap();
    let out = parser.finish();
    let expected_hash = sha256_hex(br#"["pilotdeck-subagent-v1","s1"," sub-1 "]"#);
    assert_eq!(out.records[0].call_hash, expected_hash);

    // 2. Compact ISO offset (+0000) accepted; 2^64 float timestamp rejected.
    let compact = json!({
        "at": "2026-01-15T10:00:00+0000",
        "kind": "call", "call_type": "memory_fetch", "sessionKey": "s1",
        "usage": {"inputTokens": 5}
    })
    .to_string()
        + "\n";
    let mut p2 = PilotDeckParser::new(ParseOptions::default());
    p2.read_stream(compact.as_bytes(), "c.jsonl", None).unwrap();
    let o2 = p2.finish();
    assert_eq!(o2.records.len(), 1);
    assert!(o2.rejections.is_empty());

    let overflow_ts = r#"{"at":18446744073709551616.0,"kind":"call","call_type":"memory_fetch","sessionKey":"s1","usage":{"inputTokens":5}}"#.to_string() + "\n";
    let mut p3 = PilotDeckParser::new(ParseOptions::default());
    p3.read_stream(overflow_ts.as_bytes(), "ov.jsonl", None)
        .unwrap();
    let o3 = p3.finish();
    assert_eq!(o3.records.len(), 0);
    assert_eq!(o3.rejections.len(), 1);

    // 3. CLI rejects blank --session-id and >= 2^64 ms --hidden-window-seconds without creating lock.
    let tmp = TempDir::new().unwrap();
    let log = tmp.path().join("u.jsonl");
    let ledger_path = tmp.path().join("ledger.json");
    fs::write(&log, &compact).unwrap();
    let blank = Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
        .args([
            "--log",
            log.to_str().unwrap(),
            "--ledger",
            ledger_path.to_str().unwrap(),
            "--session-id",
            "   ",
        ])
        .output()
        .unwrap();
    assert_eq!(blank.status.code(), Some(2));
    assert!(!ledger_path.exists());

    let big_win = Command::new(env!("CARGO_BIN_EXE_pilotdeck-import"))
        .args([
            "--log",
            log.to_str().unwrap(),
            "--ledger",
            ledger_path.to_str().unwrap(),
            "--hidden-window-seconds",
            "18446744073709552",
        ])
        .output()
        .unwrap();
    assert_eq!(big_win.status.code(), Some(2));
}

#[test]
fn fault_19_agy_which_executable_large_stderr_inherited_fd_and_object_error() {
    let tmp = TempDir::new().unwrap();
    let dir1 = tmp.path().join("dir1");
    let dir2 = tmp.path().join("dir2");
    fs::create_dir(&dir1).unwrap();
    fs::create_dir(&dir2).unwrap();

    // Non-executable file earlier on PATH; executable agy later on PATH.
    fs::write(dir1.join("agy"), "#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(dir1.join("agy"), Permissions::from_mode(0o644)).unwrap();

    let payload = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {"groups": [{"name": "Gemini Models", "buckets": [{"window": "5h", "remaining_fraction": 0.8}]}]}
        }
    });
    // Also writes >256 KiB to stderr AND spawns a background child that inherits FDs.
    let good_script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 1.4.0; exit 0; fi\n(sleep 2) &\ndd if=/dev/zero bs=300000 count=1 2>/dev/null | tr '\\0' 'e' >&2\nprintf '%s\\n' '{}'\n",
        payload
    );
    let agy2 = dir2.join("agy");
    common::write_script(&agy2, &good_script, 0o755);

    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let test_path = format!(
        "{}:{}:{}",
        dir1.display(),
        dir2.display(),
        old_path.to_string_lossy()
    );
    std::env::set_var("PATH", &test_path);
    std::env::remove_var("TMOS_AGY_BIN");
    let started = Instant::now();
    let res = agy_usage::cli_json(Some(&tmp.path().join("state/agy.log")), None);
    let elapsed = started.elapsed();
    std::env::set_var("PATH", old_path);
    assert!(
        res.is_ok(),
        "agy failed (non-exec PATH shadow or large stderr SIGPIPE): {res:?}"
    );
    assert!(
        elapsed < StdDuration::from_millis(1500),
        "run_cli blocked on background descendant holding inherited stdio FD ({elapsed:?})"
    );

    // Structured JSON error object indicating unauthenticated must classify as Unauthenticated.
    let unauth = tmp.path().join("unauth-obj");
    common::write_script(
        &unauth,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 1.4.0; exit 0; fi\nprintf '%s\\n' '{\"status\":\"ERROR\",\"error\":{\"code\":\"UNAUTHENTICATED\",\"message\":\"Please sign in\"}}'\nexit 1\n",
        0o755,
    );
    let err = agy_usage::cli_json(None, Some(unauth.to_str().unwrap()));
    assert_eq!(err, Err(agy_usage::CliError::Unauthenticated));
}

#[test]
fn fault_20_sqlite_opens_paths_with_hash_and_percent() {
    let tmp = TempDir::new().unwrap();
    let weird_dir = tmp.path().join("dir#1%20test");
    fs::create_dir(&weird_dir).unwrap();
    let db = weird_dir.join("opencode.db");
    let now = fixed_now();
    let ts_ms = (now - Duration::hours(1)).timestamp_millis();
    let sql = format!(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);\
         INSERT INTO message VALUES ('m1','s1',{ts_ms},'{{\"role\":\"assistant\",\"providerID\":\"opencode-go\",\"modelID\":\"k2\",\"tokens\":{{\"input\":10,\"output\":5,\"total\":15}}}}');"
    );
    assert!(Command::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .unwrap()
        .success());
    let state = tmp.path().join("state");
    fs::create_dir(&state).unwrap();
    let stats = scan_opencode_stats(now, Some(&db), &state);
    assert_eq!(
        stats["available"], true,
        "failed to open path with #/%: {stats}"
    );
    assert_eq!(stats["totals"]["tokens"], 15);
}

#[test]
fn fault_21_ranking_activity_labels_and_overflow_match_value_js() {
    let rows = vec![
        json!({"id": "a", "name": "Alpha", "activity": {"observed_turns": null, "window_days": 30, "price": {"monthly_usd": 20.0}}}),
        json!({"id": "b", "name": "Beta", "activity": {"observed_turns": 40, "window_days": 0, "price": {"monthly_usd": 20.0}}}),
        json!({"id": "c", "name": "Gamma", "activity": {"observed_turns": 40, "window_days": 30, "price": {"monthly_usd": -5.0}}}),
    ];
    let ranked = rank_activity(&rows);
    let by_id: HashMap<&str, &str> = ranked
        .iter()
        .map(|r| (r.id.as_str(), r.value_label.as_str()))
        .collect();
    assert_eq!(by_id["a"], "No local turns");
    assert_eq!(by_id["b"], "Partial history");
    assert_eq!(by_id["c"], "Set price");

    let sha = "a".repeat(64);
    let ctx = json!({"period": "2026-09", "cohort": "c"});
    let overflow = rank_providers(
        &[json!({
            "id": "codex",
            "economics": {
                "period": "2026-09", "cohort": "c",
                "coverage_complete": true, "evidence_verified": true,
                "outcomes_sha256": sha, "spend_sha256": sha,
                "spend_basis": "recognized_subscription_and_metered_usd",
                "spend_usd": 1e-308, "validated_tasks": 1e100
            }
        })],
        Some(&ctx),
    );
    assert_eq!(overflow[0].value_status, "unranked");
    assert_eq!(overflow[0].value_score, None);
}

#[test]
fn fault_22_rounding_nan_windows_iso_formats_trailing_slash_and_overflow() {
    // 1. Round half to even (Python round parity).
    assert_eq!(round_1(12.25), 12.2);
    assert_eq!(round_2(10.125), 10.12);

    // 2. NaN in clinepass spend must not silently wipe all windows.
    let cp = parse_clinepass(
        &json!({
            "plan": {
                "name": "Cline Pass",
                "entitlements": {"cline_pass": {"inferenceCapThreshold": {
                    "last5HoursUsageCostUSDPerUser": 100.0,
                    "last7daysUsageCostUSDPerUser": 100.0
                }}}
            }
        }),
        &json!([
            {"createdAt": "2026-09-21T19:00:00Z", "costUsd": 1e308},
            {"createdAt": "2026-09-21T19:01:00Z", "costUsd": 1e308},
            {"createdAt": "2026-09-21T19:02:00Z", "costUsd": -1e308},
            {"createdAt": "2026-09-21T19:03:00Z", "costUsd": -1e308},
        ]),
        Some(fixed_now()),
    );
    assert!(
        cp["status"] != "estimate" || !cp["windows"].as_array().unwrap().is_empty(),
        "NaN wiped windows while keeping status=estimate: {cp}"
    );

    // 3. Valid ISO-8601 forms accepted by Python.
    assert!(parse_iso_str("2026-09-21T20:00:00+0000").is_some());
    assert!(parse_iso_str("2026-09-21T20:00Z").is_some());
    assert!(parse_iso_str("2026-09-21").is_some());
    assert!(parse_pi_time(&json!("2026-09-21T20:00:00z")).is_some());
    assert!(parse_pi_time(&json!("2026-09-21T20:00-05:00")).is_some());

    // 4. Trailing slash on base must still prune deleted files from stats-cache.json.
    let tmp = TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    let state = tmp.path().join("state");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&state).unwrap();
    let f = proj.join("a.jsonl");
    fs::write(&f, "{}\n").unwrap();
    let base_slash = PathBuf::from(format!("{}/", proj.display()));
    let _ = scan_transcripts(
        &base_slash,
        Utc::now(),
        |_, _| FileContribution::default(),
        &state,
        ".jsonl",
        None,
        None,
        None,
    );
    fs::remove_file(&f).unwrap();
    let _ = scan_transcripts(
        &base_slash,
        Utc::now(),
        |_, _| FileContribution::default(),
        &state,
        ".jsonl",
        None,
        None,
        None,
    );
    let cache: Value =
        serde_json::from_slice(&fs::read(state.join("stats-cache.json")).unwrap()).unwrap();
    assert!(
        cache["files"].as_object().unwrap().is_empty(),
        "trailing slash prevented pruning deleted cache entry: {cache}"
    );

    // 5. display_path handles HOME with trailing slash.
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev_home = std::env::var_os("HOME");
    std::env::set_var("HOME", format!("{}/", tmp.path().display()));
    let shown = display_path(&tmp.path().join("sub/file"));
    match prev_home {
        Some(h) => std::env::set_var("HOME", h),
        None => std::env::remove_var("HOME"),
    }
    assert_eq!(shown, "~/sub/file");

    // 6. Huge Antigravity tokens must not overflow/panic on i64::MAX + 1.
    let brain = tmp.path().join("brain/c1/.system_generated/logs");
    fs::create_dir_all(&brain).unwrap();
    fs::write(
        brain.join("transcript_full.jsonl"),
        format!(
            "{}\n",
            json!({
                "step_index": 0, "status": "DONE", "type": "PLANNER_RESPONSE", "source": "MODEL",
                "created_at": "2026-09-21T19:00:00Z", "input_tokens": i64::MAX, "output_tokens": 1
            })
        ),
    )
    .unwrap();
    let agy_state = tmp.path().join("agy-state");
    fs::create_dir_all(&agy_state).unwrap();
    let agy_res = agy_usage::scan_stats(fixed_now(), Some(&tmp.path().join("brain")), &agy_state);
    assert_eq!(agy_res["available"], true);
}

#[test]
fn fault_23_collector_attach_uses_post_collection_clock() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let inbox = state.join("outcome-events");
    ensure_private_dir(&inbox).unwrap();

    // Fake agy script that sleeps 1.1s and writes a task event timestamped *during* collection.
    let fake_agy = tmp.path().join("fake-agy");
    let inbox_str = inbox.to_string_lossy();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 1.4.0; exit 0; fi
sleep 1
ts=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
printf '{{"type":"task_registered","event_id":"mid-1","task_id":"mid-task","provider":"codex","cohort":"live","started_at":"%s"}}\n' "$ts" > "{inbox_str}/mid.jsonl"
printf '{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"window":"5h","remaining_fraction":0.9}}]}}]}}}}}}\n'
"#
    );
    common::write_script(&fake_agy, &script, 0o755);

    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "antigravity",
            "--only",
            "codex",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
            state.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("TMOS_AGY_BIN", &fake_agy)
        .env("CODEX_BACKEND_BASE", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let codex = doc["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "codex")
        .unwrap();
    assert_eq!(
        codex["outcomes"]["available"], true,
        "event written during slow provider collection was dropped as future state: {codex}"
    );
    assert_eq!(codex["outcomes"]["counts"]["pending"], 1);
}

#[test]
fn fault_24_clinepass_fallback_handles_integer_user_id_and_encodes_segment() {
    // Integer user ID from /api/v1/users/me must still paginate /usages and never leak raw slash.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sp = seen_paths.clone();
    let srv = std::thread::spawn(move || {
        for _ in 0..4 {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                sp.lock().unwrap().push(path.clone());
                let (status, body) = if path.contains("usage-limits") {
                    ("404 Not Found", "{}".to_string())
                } else if path.ends_with("/users/me/plan") {
                    (
                        "200 OK",
                        json!({
                            "data": {
                                "plan": {
                                    "name": "Cline Pass",
                                    "entitlements": {"cline_pass": {"inferenceCapThreshold": {"last5HoursUsageCostUSDPerUser": 100}}}
                                }
                            }
                        })
                        .to_string(),
                    )
                } else if path.ends_with("/users/me") {
                    ("200 OK", json!({"data": {"id": 42}}).to_string())
                } else {
                    (
                        "200 OK",
                        json!({"data": {"items": [{"createdAt": Utc::now().to_rfc3339(), "costUsd": 25.0}]}})
                            .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });
    let tmp = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "clinepass",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
            tmp.path().to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("CLINE_API_KEY", "synthetic-cline-key")
        .env("CLINE_API_BASE", format!("http://{addr}"))
        .output()
        .unwrap();
    let _ = srv.join();
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = &doc["providers"][0];
    assert_eq!(row["status"], "estimate");
    assert_eq!(
        row["windows"][0]["used_pct"], 25.0,
        "integer user id skipped /usages pagination: {row}"
    );
    // Fallback estimate path must NOT attach a duplicate cline_report (matches Python).
    assert!(
        row.get("report").is_none(),
        "fallback estimate path unexpectedly attached report: {row}"
    );
    assert!(BUILTIN_IDS.contains(&"clinepass"));
}
