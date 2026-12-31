#![cfg(unix)]
//! Comprehensive rule-by-rule verification tests covering Codex deduplication,
//! Command Code credential failover, extra accounts, Pi activity, Cline history
//! edge cases, HTTP guard invariants, usage history retention/archives,
//! Antigravity CLI/transcript/Pi/OpenCode edge cases, and full CLI `--once`.

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration as StdDuration, Instant, UNIX_EPOCH};
use tempfile::TempDir;
use tmos_ai_usage::agy_usage::{self, scan_stats as scan_antigravity_stats, CliError};
use tmos_ai_usage::cline::{self, PageStep};
use tmos_ai_usage::collectors::{collect_claude_code_with_fetcher, load_extra_accounts};
use tmos_ai_usage::http_guard::{http_json, read_bounded, HttpError};
use tmos_ai_usage::parsers::parse_antigravity;
use tmos_ai_usage::pi_activity;
use tmos_ai_usage::private_file::{lock_file, write_atomic, LockMode};
use tmos_ai_usage::report::{self, console, subscription, FetchError, Fetcher, HttpFetcher};
use tmos_ai_usage::schema::{iso, sha256_hex};
use tmos_ai_usage::stats::{codex_contribution, scan_opencode_stats};

fn now_oct() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 14, 18, 0, 0).unwrap()
}

fn set_mtime_secs(path: &Path, secs: i64, nanos: u32) {
    let ts = UNIX_EPOCH + StdDuration::new(secs.max(0) as u64, nanos);
    File::open(path).unwrap().set_modified(ts).unwrap();
}

// =========================================================================
// 1. Codex stats deduplication (3 rules)
// =========================================================================

fn codex_totals(rows: &[Value]) -> (i64, i64, i64, HashMap<String, Value>) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("rollout-test.jsonl");
    let mut raw = String::new();
    for r in rows {
        raw.push_str(&r.to_string());
        raw.push('\n');
    }
    fs::write(&path, raw).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 9, 24, 18, 0, 0).unwrap();
    let c = codex_contribution(&path, now).unwrap();
    let day_tokens: i64 = c.days.values().map(|d| d.tokens).sum();
    let prompts: i64 = c.days.values().map(|d| d.prompts).sum();
    let model_tokens: i64 = c.models.values().map(|m| m.total_tokens).sum();
    let models: HashMap<String, Value> = c
        .models
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                json!({
                    "input_tokens": v.input_tokens,
                    "output_tokens": v.output_tokens,
                    "cache_read_tokens": v.cache_read_tokens,
                    "cache_write_tokens": v.cache_write_tokens,
                    "total_tokens": v.total_tokens,
                }),
            )
        })
        .collect();
    (day_tokens, prompts, model_tokens, models)
}

#[test]
fn codex_response_usage_records_win_over_repeated_token_count_snapshots() {
    let usage1 = json!({"input_tokens": 100, "output_tokens": 10, "cached_input_tokens": 30,
        "cache_write_input_tokens": 5, "total_tokens": 110});
    let usage2 = json!({"input_tokens": 80, "output_tokens": 20, "cached_input_tokens": 25,
        "cache_write_input_tokens": 3, "total_tokens": 100});
    let cumulative = json!({"total_tokens": 210});
    let rows = vec![
        json!({"type": "turn_context", "timestamp": "2026-09-24T12:00:00Z", "payload": {"model": "test-model"}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:01Z", "payload": {"type": "task_started"}}),
        json!({"type": "token_usage_record", "timestamp": "2026-09-24T12:00:02Z", "payload": {
            "response_id": "response-a", "usage": usage1, "turn_token_usage": usage1,
            "thread_token_usage": {"total_tokens": 110}}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:02Z", "payload": {"type": "token_count", "info": {
            "last_token_usage": usage1, "total_token_usage": {"total_tokens": 110}}}}),
        json!({"type": "token_usage_record", "timestamp": "2026-09-24T12:00:03Z", "payload": {
            "response_id": "response-b", "usage": usage2,
            "turn_token_usage": cumulative, "thread_token_usage": cumulative}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:03Z", "payload": {"type": "token_count", "info": {
            "last_token_usage": usage2, "total_token_usage": cumulative}}}),
        json!({"type": "token_usage_record", "timestamp": "2026-09-24T12:00:04Z", "payload": {
            "response_id": "response-b", "usage": usage2}}),
    ];
    let (day_tokens, prompts, model_tokens, models) = codex_totals(&rows);
    assert_eq!((day_tokens, prompts, model_tokens), (210, 1, 210));
    let m = &models["test-model"];
    assert_eq!(m["input_tokens"], 180);
    assert_eq!(m["cache_read_tokens"], 55);
    assert_eq!(m["cache_write_tokens"], 8);
}

#[test]
fn codex_legacy_snapshots_skip_duplicate_cumulative_total() {
    let first = json!({"input_tokens": 90, "output_tokens": 10, "total_tokens": 100});
    let second = json!({"input_tokens": 120, "output_tokens": 15, "total_tokens": 135});
    let rows = vec![
        json!({"type": "turn_context", "timestamp": "2026-09-24T12:00:00Z", "payload": {"model": "legacy-model"}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:01Z", "payload": {"type": "task_started"}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:02Z", "payload": {"type": "token_count", "info": {
            "last_token_usage": first, "total_token_usage": {"total_tokens": 100}}}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:03Z", "payload": {"type": "token_count", "info": {
            "last_token_usage": first, "total_token_usage": {"total_tokens": 100}}}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:04Z", "payload": {"type": "token_count", "info": {
            "last_token_usage": second, "total_token_usage": {"total_tokens": 235}}}}),
    ];
    let (day_tokens, prompts, model_tokens, _) = codex_totals(&rows);
    assert_eq!((day_tokens, prompts, model_tokens), (235, 1, 235));
}

#[test]
fn codex_legacy_snapshots_without_running_total_deduplicate_adjacent_repeat() {
    let usage = json!({"input_tokens": 12, "output_tokens": 3, "total_tokens": 15});
    let rows = vec![
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:01Z", "payload": {"type": "token_count", "info": {"last_token_usage": usage}}}),
        json!({"type": "event_msg", "timestamp": "2026-09-24T12:00:02Z", "payload": {"type": "token_count", "info": {"last_token_usage": usage}}}),
    ];
    let (day_tokens, prompts, model_tokens, _) = codex_totals(&rows);
    assert_eq!((day_tokens, prompts, model_tokens), (15, 0, 0));
}

// =========================================================================
// 2. Command Code credential failover (9 rules)
// =========================================================================

const CC_STALE: &str = "synthetic-stale-key-0000000000000000";
const CC_FRESH: &str = "synthetic-fresh-key-0000000000000000";

type RecordedCalls = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct MockCcServer {
    base: String,
    calls: RecordedCalls,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockCcServer {
    fn start(accepted: Vec<String>, reject_code: u16, fail_code: Option<u16>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = calls.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_ref = stop.clone();

        let credits_body = json!({
            "windowLimits": {"fiveHour": {"used": 25, "cap": 100, "resetAt": 4102444800000_i64}},
            "credits": {"monthlyCredits": 0, "purchasedCredits": 0, "freeCredits": 0}
        })
        .to_string();
        let sub_body =
            json!({"data": {"planId": "synthetic-plan", "status": "inactive"}}).to_string();

        let handle = thread::spawn(move || {
            while !stop_ref.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .split('?')
                            .next()
                            .unwrap_or("/")
                            .to_string();
                        let token = req.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("authorization") {
                                v.trim().strip_prefix("Bearer ").map(str::to_string)
                            } else {
                                None
                            }
                        });
                        calls_ref
                            .lock()
                            .unwrap()
                            .push((path.clone(), token.clone()));

                        let (code, body) = if let Some(fc) = fail_code {
                            (fc, "{}".to_string())
                        } else if !token.as_ref().is_some_and(|t| accepted.contains(t)) {
                            (reject_code, "{}".to_string())
                        } else if path.ends_with("/billing/credits") {
                            (200, credits_body.clone())
                        } else if path.ends_with("/billing/subscriptions") {
                            (200, sub_body.clone())
                        } else {
                            (200, "{}".to_string())
                        };
                        let resp = format!(
                            "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(StdDuration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base: format!("http://{addr}"),
            calls,
            stop,
            handle: Some(handle),
        }
    }

    fn keys_for(&self, suffix: &str) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p.ends_with(suffix))
            .filter_map(|(_, t)| t.clone())
            .collect()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl Drop for MockCcServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_cc_once(home: &Path, base: &str, extra_env: &[(&str, &str)]) -> Value {
    let state = home.join("state");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"));
    cmd.args([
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
    .env("HOME", home)
    .env("COMMAND_CODE_API_BASE", base)
    .env("TMOS_USAGE_PROVIDERS_DIR", home.join("no-defs"))
    .env("TMOS_USAGE_ACCOUNTS_FILE", "")
    .env_remove("COMMAND_CODE_API_KEY")
    .env_remove("PI_CODING_AGENT_DIR");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    doc["providers"][0].clone()
}

fn write_cc_secrets(home: &Path, key: &str) {
    let p = home.join("secrets/command-code.env");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, format!("COMMAND_CODE_API_KEY={key}\n")).unwrap();
}

fn write_cc_cli(home: &Path, key: &str) {
    let p = home.join(".commandcode/auth.json");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(
        p,
        json!({"apiKey": key, "userId": "synthetic-user"}).to_string(),
    )
    .unwrap();
}

fn write_cc_pi(agent_dir: &Path, key: &str) {
    let p = agent_dir.join("auth.json");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(
        p,
        json!({"commandcode": {"type": "oauth", "access": key, "refresh": key, "expires": 4102444800000_i64}})
            .to_string(),
    )
    .unwrap();
}

#[test]
fn command_code_credential_failover_precedence_and_error_handling() {
    // 1. Dead key in secrets file does not hide a fresh Pi login (401).
    let d1 = TempDir::new().unwrap();
    write_cc_secrets(d1.path(), CC_STALE);
    write_cc_pi(&d1.path().join(".pi/agent"), CC_FRESH);
    let srv1 = MockCcServer::start(vec![CC_FRESH.into()], 401, None);
    let r1 = run_cc_once(d1.path(), &srv1.base, &[]);
    assert_eq!(r1["status"], "ok");
    assert_eq!(r1["windows"][0]["name"], "5h");
    assert_eq!(srv1.keys_for("/billing/credits"), vec![CC_STALE, CC_FRESH]);

    // 2. 403 Forbidden is also treated as a dead credential.
    let d2 = TempDir::new().unwrap();
    write_cc_secrets(d2.path(), CC_STALE);
    write_cc_pi(&d2.path().join(".pi/agent"), CC_FRESH);
    let srv2 = MockCcServer::start(vec![CC_FRESH.into()], 403, None);
    let r2 = run_cc_once(d2.path(), &srv2.base, &[]);
    assert_eq!(r2["status"], "ok");
    assert_eq!(srv2.keys_for("/billing/credits"), vec![CC_STALE, CC_FRESH]);

    // 3. 500 endpoint failure is NOT retried with another credential.
    let d3 = TempDir::new().unwrap();
    write_cc_secrets(d3.path(), CC_STALE);
    write_cc_pi(&d3.path().join(".pi/agent"), CC_FRESH);
    let srv3 = MockCcServer::start(vec![], 401, Some(500));
    let r3 = run_cc_once(d3.path(), &srv3.base, &[]);
    assert_eq!(r3["status"], "unknown");
    assert!(r3["note"].as_str().unwrap().contains("HTTP 500"));
    assert_eq!(srv3.call_count(), 1);

    // 4. First accepted source still wins.
    let d4 = TempDir::new().unwrap();
    write_cc_secrets(d4.path(), CC_STALE);
    write_cc_pi(&d4.path().join(".pi/agent"), CC_FRESH);
    let srv4 = MockCcServer::start(vec![CC_STALE.into(), CC_FRESH.into()], 401, None);
    let r4 = run_cc_once(d4.path(), &srv4.base, &[]);
    assert_eq!(r4["status"], "ok");
    assert_eq!(srv4.keys_for("/billing/credits"), vec![CC_STALE]);

    // 5. Environment key is read before secrets file.
    let d5 = TempDir::new().unwrap();
    write_cc_secrets(d5.path(), CC_STALE);
    let srv5 = MockCcServer::start(vec![CC_FRESH.into()], 401, None);
    let r5 = run_cc_once(d5.path(), &srv5.base, &[("COMMAND_CODE_API_KEY", CC_FRESH)]);
    assert_eq!(r5["status"], "ok");
    assert_eq!(srv5.keys_for("/billing/credits"), vec![CC_FRESH]);

    // 6. Command Code CLI login is a credential source.
    let d6 = TempDir::new().unwrap();
    write_cc_cli(d6.path(), CC_FRESH);
    let srv6 = MockCcServer::start(vec![CC_FRESH.into()], 401, None);
    let r6 = run_cc_once(d6.path(), &srv6.base, &[]);
    assert_eq!(r6["status"], "ok");
    assert_eq!(srv6.keys_for("/billing/credits"), vec![CC_FRESH]);

    // 7. Pi credential follows configured PI_CODING_AGENT_DIR.
    let d7 = TempDir::new().unwrap();
    let agent = d7.path().join("worker");
    write_cc_pi(&agent, CC_FRESH);
    let srv7 = MockCcServer::start(vec![CC_FRESH.into()], 401, None);
    let r7 = run_cc_once(
        d7.path(),
        &srv7.base,
        &[("PI_CODING_AGENT_DIR", agent.to_str().unwrap())],
    );
    assert_eq!(r7["status"], "ok");
    assert_eq!(srv7.keys_for("/billing/credits"), vec![CC_FRESH]);

    // 8. Every rejected credential asks for sign-in, names sources, leaks no key, <= 180 chars, preserves 403 status.
    let d8 = TempDir::new().unwrap();
    write_cc_secrets(d8.path(), CC_STALE);
    write_cc_cli(d8.path(), CC_STALE);
    write_cc_pi(&d8.path().join(".pi/agent"), CC_STALE);
    let srv8 = MockCcServer::start(vec![], 403, None);
    let r8 = run_cc_once(d8.path(), &srv8.base, &[]);
    assert_eq!(r8["status"], "unauthenticated");
    assert_eq!(srv8.keys_for("/billing/credits").len(), 3);
    let note8 = r8["note"].as_str().unwrap();
    assert!(note8.contains("HTTP 403"), "note={note8}");
    assert!(note8.contains("cmd login"));
    assert!(note8.contains("~/secrets/command-code.env"));
    assert!(note8.contains("~/.commandcode/auth.json"));
    assert!(note8.contains("~/.pi/agent/auth.json"));
    assert!(!note8.contains(CC_STALE));
    assert!(note8.chars().count() <= 180);

    // 9. No credential anywhere asks for sign-in without network calls.
    let d9 = TempDir::new().unwrap();
    let srv9 = MockCcServer::start(vec![], 401, None);
    let r9 = run_cc_once(d9.path(), &srv9.base, &[]);
    assert_eq!(r9["status"], "unauthenticated");
    assert!(r9["note"].as_str().unwrap().contains("cmd login"));
    assert_eq!(srv9.call_count(), 0);
}

// =========================================================================
// 3. Extra accounts (3 rules)
// =========================================================================

#[test]
fn extra_accounts_validation_isolated_claude_gate_and_secondary_antigravity() {
    let dir = TempDir::new().unwrap();
    let acct_path = dir.path().join("accounts.json");
    fs::write(
        &acct_path,
        json!({
            "accounts": [
                {"id": "claude-code-2", "name": "Claude Code (2)", "type": "claude-code", "config_dir": "~/.claude-account2"},
                {"id": "antigravity-2", "name": "Antigravity (2)", "type": "antigravity", "binary": "~/.local/bin/agy2"},
                {"id": "claude-code", "name": "Dup Builtin", "type": "claude-code", "config_dir": "/tmp/x"},
                {"id": "claude-code-2", "name": "Dup Extra", "type": "claude-code", "config_dir": "/tmp/y"},
                {"id": "../bad", "name": "Bad", "type": "antigravity", "binary": "/bin/true"},
                {"id": "codex-2", "name": "Codex 2", "type": "codex", "config_dir": "/tmp/z"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let loaded = load_extra_accounts(Some(&acct_path));
    let ids: Vec<&str> = loaded.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["claude-code-2", "antigravity-2"]);
    assert_eq!(loaded[0].name, "Claude Code (2)");
    assert_eq!(loaded[1].name, "Antigravity (2)");

    // Secondary Claude uses isolated provider id, label, and gate file.
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 11, 23, 12, 0, 0).unwrap();
    let creds = dir.path().join(".credentials.json");
    fs::write(
        &creds,
        json!({"claudeAiOauth": {"accessToken": "tok-secondary", "subscriptionType": "max",
            "expiresAt": (now + Duration::hours(2)).timestamp_millis()}})
        .to_string(),
    )
    .unwrap();
    let cfg = dir.path().join(".claude.json");
    fs::write(
        &cfg,
        json!({"oauthAccount": {"accountUuid": "acct-2"}}).to_string(),
    )
    .unwrap();
    let fetch = |_url: &str, _tok: &str, _hdrs: &HashMap<String, String>| {
        Ok(json!({
            "five_hour": {"utilization": 15.0, "resets_at": "2026-11-23T17:00:00Z"},
            "seven_day": {"utilization": 30.0, "resets_at": "2026-11-30T00:00:00Z"}
        }))
    };
    let out = collect_claude_code_with_fetcher(
        now,
        &state,
        Some(&creds),
        Some(&cfg),
        Some(&fetch),
        "claude-code-2",
        Some(&dir.path().join("projects")),
        Some("Claude Code (2)"),
    );
    assert_eq!(out["provider"], "claude-code-2");
    assert_eq!(out["label"], "Claude Code (2)");
    assert_eq!(out["status"], "ok");
    assert!(state.join("claude-code-2-usage-gate.json").is_file());
    assert!(!state.join("claude-usage-gate.json").exists());

    // Secondary Antigravity uses custom binary, provider id, log file, and label.
    let fake_agy2 = dir.path().join("fake-agy2");
    common::write_script(
        &fake_agy2,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "1.4.3"; exit 0; fi
printf '%s\n' '{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.9,"reset_time":"2026-11-23T17:00:00Z"}]}]}}}'
"#,
        0o700,
    );
    let agy_out = agy_usage::collect(
        &state,
        "antigravity-2",
        Some(fake_agy2.to_str().unwrap()),
        "agy-antigravity-2.log",
        Some("Antigravity (2)"),
    );
    assert_eq!(agy_out["provider"], "antigravity-2");
    assert_eq!(agy_out["label"], "Antigravity (2)");
    assert_eq!(agy_out["status"], "ok");
    assert_eq!(agy_out["windows"][0]["remaining_pct"], 90.0);
    assert!(state.join("agy-antigravity-2.log").is_file());
}

// =========================================================================
// 4. Pi activity attribution, dedupe, google-ai-ultra, damaged UTF-8 (3 rules)
// =========================================================================

#[test]
fn pi_activity_attribution_google_ai_ultra_and_damaged_utf8() {
    let now = Utc.with_ymd_and_hms(2026, 9, 24, 13, 0, 0).unwrap();
    let msg = |id: &str, role: &str, provider: Option<&str>| {
        json!({"id": id, "type": "message", "timestamp": "2026-09-24T12:00:00Z",
            "message": {"role": role, "provider": provider, "content": "SECRET never projected"}})
    };

    // 1. Attribution, copy dedupe, unknown provider ignored, secret excluded.
    let d1 = TempDir::new().unwrap();
    let rows1 = [
        json!({"type": "session", "id": "one"}),
        msg("u", "user", None),
        msg("a", "assistant", Some("commandcode")),
        msg("b", "assistant", Some("commandcode")),
        msg("v", "user", None),
        msg("c", "assistant", Some("openrouter")),
    ];
    let text1 = rows1
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(d1.path().join("one.jsonl"), &text1).unwrap();
    fs::write(d1.path().join("copy.jsonl"), &text1).unwrap();
    let out1 = pi_activity::scan(Some(d1.path()), Some(now));
    assert_eq!(out1.len(), 1);
    assert_eq!(out1["command-code"].turns, 1);
    assert_eq!(out1["command-code"].sessions, 1);

    // 2. google-ai-ultra attribution + copy + fork dedupe, plain "google" ignored.
    let d2 = TempDir::new().unwrap();
    let parent_rows = [
        json!({"type": "session", "id": "ultra-1"}),
        msg("u1", "user", None),
        msg("a1", "assistant", Some("google-ai-ultra")),
        msg("a2", "assistant", Some("google-ai-ultra")),
        msg("u2", "user", None),
        msg("a3", "assistant", Some("google-ai-ultra")),
        msg("u3", "user", None),
        msg("a4", "assistant", Some("google")),
    ];
    let parent_text = parent_rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let parent_path = d2.path().join("ultra-1.jsonl");
    fs::write(&parent_path, &parent_text).unwrap();
    fs::write(d2.path().join("ultra-1-copy.jsonl"), &parent_text).unwrap();
    let fork_rows = [
        json!({"type": "session", "id": "ultra-fork", "parentSession": parent_path.to_string_lossy()}),
        msg("u1", "user", None),
        msg("a1", "assistant", Some("google-ai-ultra")),
        msg("u4", "user", None),
        msg("a5", "assistant", Some("google-ai-ultra")),
    ];
    let fork_text = fork_rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(d2.path().join("ultra-fork.jsonl"), &fork_text).unwrap();
    let out2 = pi_activity::scan(Some(d2.path()), Some(now));
    assert_eq!(out2.len(), 1);
    assert_eq!(out2["antigravity"].turns, 3);
    assert_eq!(out2["antigravity"].sessions, 2);

    // 3. Damaged UTF-8 does not abort collection.
    let d3 = TempDir::new().unwrap();
    fs::write(d3.path().join("damaged.jsonl"), b"\xff\xfe\n").unwrap();
    assert!(pi_activity::scan(Some(d3.path()), Some(now)).is_empty());
}

// =========================================================================
// 5. Cline history remaining edge cases (all 6 rules)
// =========================================================================

#[test]
fn cline_history_account_isolation_storage_limit_symlink_and_field_validation() {
    let dir = TempDir::new().unwrap();
    let now = now_oct();
    let scope_a = sha256_hex(b"account-a");
    let scope_b = sha256_hex(b"account-b");

    // Account A saves 1 record with cursor "next".
    let r_a = cline::collect_history(dir.path(), now, &scope_a, 1, 100, |cur| {
        assert_eq!(cur, None);
        PageStep::Page(json!({"items": [{"id": "a", "promptTokens": 5, "aiModelName": "m"}], "nextToken": "next"}))
    })
    .unwrap();
    assert_eq!(r_a["coverage"]["backfill_pending"], true);

    // Account B has isolated checkpoint (cursor starts at None, not "next").
    let r_b = cline::collect_history(dir.path(), now, &scope_b, 1, 100, |cur| {
        assert_eq!(cur, None);
        PageStep::Page(json!({"items": [{"id": "b", "promptTokens": 5, "aiModelName": "m"}]}))
    })
    .unwrap();
    assert_eq!(r_b["metrics"]["Observed billing records"], 1);

    // Storage limit (cap = 1) stops without losing existing record and keeps backfill pending.
    let r_lim = cline::collect_history(dir.path(), now, &scope_a, 1, 1, |cur| {
        assert_eq!(cur, Some("next"));
        PageStep::Page(json!({"items": [{"id": "b", "promptTokens": 5, "aiModelName": "m"}]}))
    })
    .unwrap();
    assert_eq!(r_lim["metrics"]["Observed billing records"], 1);
    assert!(r_lim["note"].as_str().unwrap().contains("storage limit"));
    assert_eq!(r_lim["coverage"]["backfill_pending"], true);

    // Checkpoint validation: cursor > 8192, bool token, extra field, {}, symlink all fail closed.
    let path = dir.path().join(format!("cline-history-{scope_b}.json"));
    let orig: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let check_reject = |doc: &Value| {
        write_atomic(&path, serde_json::to_vec(doc).unwrap().as_slice()).unwrap();
        assert!(
            cline::collect_history(dir.path(), now, &scope_b, 1, 100, |_| {
                PageStep::Page(json!({"items": []}))
            })
            .is_err()
        );
    };
    check_reject(&json!({}));
    let mut bad_cur = orig.clone();
    bad_cur["cursor"] = json!("x".repeat(8193));
    check_reject(&bad_cur);
    let mut bad_bool = orig.clone();
    bad_bool["records"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["promptTokens"] = json!(true);
    check_reject(&bad_bool);
    let mut bad_extra = orig.clone();
    bad_extra["records"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["prompt"] = json!("not allowed");
    check_reject(&bad_extra);

    fs::remove_file(&path).unwrap();
    symlink("/dev/null", &path).unwrap();
    assert!(
        cline::collect_history(dir.path(), now, &scope_b, 1, 100, |_| {
            PageStep::Page(json!({"items": []}))
        })
        .is_err()
    );
}

// =========================================================================
// 6. HTTP guard invariants (all 17 rules)
// =========================================================================

struct RawRoute {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    close_delimited: bool,
    delay_ms: u64,
    drip_ms: u64,
    stall_ms: u64,
}

type SeenRequests = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

struct LoopbackOrigin {
    base: String,
    port: u16,
    routes: Arc<Mutex<HashMap<String, RawRoute>>>,
    seen: SeenRequests,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackOrigin {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let routes: Arc<Mutex<HashMap<String, RawRoute>>> = Arc::new(Mutex::new(HashMap::new()));
        let seen: SeenRequests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (r_ref, s_ref, st_ref) = (routes.clone(), seen.clone(), stop.clone());

        let handle = thread::spawn(move || {
            while !st_ref.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (r_ref, s_ref) = (r_ref.clone(), s_ref.clone());
                        thread::spawn(move || {
                            let mut stream = stream;
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let text = String::from_utf8_lossy(&buf[..n]);
                            let path = text
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/")
                                .to_string();
                            let mut hdrs = HashMap::new();
                            for line in text.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    hdrs.insert(
                                        k.trim().to_ascii_lowercase(),
                                        v.trim().to_string(),
                                    );
                                }
                            }
                            s_ref.lock().unwrap().push((path.clone(), hdrs));
                            let route = {
                                let map = r_ref.lock().unwrap();
                                map.get(&path).map(|r| {
                                    (
                                        r.status,
                                        r.headers.clone(),
                                        r.body.clone(),
                                        r.close_delimited,
                                        r.delay_ms,
                                        r.drip_ms,
                                        r.stall_ms,
                                    )
                                })
                            };
                            let (status, r_hdrs, body, close_delim, delay, drip, stall) =
                                route.unwrap_or((404, vec![], b"{}".to_vec(), false, 0, 0, 0));
                            if delay > 0 {
                                thread::sleep(StdDuration::from_millis(delay));
                            }
                            let mut head = format!("HTTP/1.1 {status} OK\r\n");
                            let mut has_len = false;
                            let mut has_te = false;
                            for (k, v) in &r_hdrs {
                                if k.eq_ignore_ascii_case("content-length") {
                                    has_len = true;
                                }
                                if k.eq_ignore_ascii_case("transfer-encoding") {
                                    has_te = true;
                                }
                                head.push_str(&format!("{k}: {v}\r\n"));
                            }
                            if !close_delim && !has_len && !has_te {
                                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
                            }
                            head.push_str("Connection: close\r\n\r\n");
                            if stream.write_all(head.as_bytes()).is_err() {
                                return;
                            }
                            if stall > 0 {
                                let _ = stream.write_all(&body[..1.min(body.len())]);
                                let _ = stream.flush();
                                thread::sleep(StdDuration::from_millis(600));
                                let _ =
                                    stream.write_all(&body[1.min(body.len())..2.min(body.len())]);
                                let _ = stream.flush();
                                thread::sleep(StdDuration::from_millis(stall));
                                let _ = stream.write_all(&body[2.min(body.len())..]);
                            } else if drip > 0 {
                                for &b in &body {
                                    if stream.write_all(&[b]).is_err() {
                                        break;
                                    }
                                    let _ = stream.flush();
                                    thread::sleep(StdDuration::from_millis(drip));
                                }
                            } else {
                                let _ = stream.write_all(&body);
                            }
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(StdDuration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base: format!("http://{addr}"),
            port: addr.port(),
            routes,
            seen,
            stop,
            handle: Some(handle),
        }
    }

    fn route(&self, path: &str, r: RawRoute) {
        self.routes.lock().unwrap().insert(path.to_string(), r);
    }

    fn clear_seen(&self) {
        self.seen.lock().unwrap().clear();
    }

    fn seen_paths(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }
}

impl Drop for LoopbackOrigin {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn padded_json(size: usize) -> Vec<u8> {
    let mut b = b"{\"p\": \"".to_vec();
    b.resize(size - 2, b'x');
    b.extend_from_slice(b"\"}");
    assert_eq!(b.len(), size);
    b
}

#[test]
fn http_guard_auth_redirects_size_limits_and_error_privacy() {
    let a = LoopbackOrigin::start();
    let b = LoopbackOrigin::start();
    let token = "synthetic-test-token-0000000000000000";
    b.route(
        "/steal",
        RawRoute {
            status: 200,
            headers: vec![],
            body: br#"{"stolen":true}"#.to_vec(),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );

    // 1. Normal response carries Bearer token to origin A only.
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body: br#"{"usage":{"rolling":{"percent":12}}}"#.to_vec(),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let ok = http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)).unwrap();
    assert_eq!(ok["usage"]["rolling"]["percent"], 12);
    assert_eq!(
        a.seen.lock().unwrap()[0]
            .1
            .get("authorization")
            .map(String::as_str),
        Some(format!("Bearer {token}").as_str())
    );
    assert!(b.seen_paths().is_empty());

    // 2. Cross-origin redirects (301/302/303/307/308) never reach origin B.
    for code in [301, 302, 303, 307, 308] {
        a.route(
            "/usage",
            RawRoute {
                status: code,
                headers: vec![("Location".into(), format!("{}/steal", b.base))],
                body: vec![],
                close_delimited: false,
                delay_ms: 0,
                drip_ms: 0,
                stall_ms: 0,
            },
        );
        let err =
            http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)).unwrap_err();
        assert!(matches!(err, HttpError::HttpStatus { code: c, .. } if c == code));
        let txt = format!("{err} {err:?}");
        assert!(!txt.contains(token));
        assert!(!txt.contains("/steal"));
        assert!(b.seen_paths().is_empty());
    }

    // 3. Every Location form is refused at the first hop.
    a.route(
        "/elsewhere",
        RawRoute {
            status: 200,
            headers: vec![],
            body: br#"{"followed":true}"#.to_vec(),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let locs = [
        "/elsewhere".to_string(),
        "elsewhere".to_string(),
        format!("//127.0.0.1:{}/steal", b.port),
        format!("http://127.0.0.1:{}/steal", b.port),
        "/usage".to_string(),
        "http://[::1/steal".to_string(),
        "file:///etc/passwd".to_string(),
        String::new(),
    ];
    for loc in locs {
        a.clear_seen();
        b.clear_seen();
        a.route(
            "/usage",
            RawRoute {
                status: 302,
                headers: vec![("Location".into(), loc)],
                body: vec![],
                close_delimited: false,
                delay_ms: 0,
                drip_ms: 0,
                stall_ms: 0,
            },
        );
        assert!(matches!(
            http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)),
            Err(HttpError::HttpStatus { code: 302, .. })
        ));
        assert_eq!(a.seen_paths(), vec!["/usage"]);
        assert!(b.seen_paths().is_empty());
    }

    // 4. Redirect chain stops at first hop.
    a.clear_seen();
    a.route(
        "/usage",
        RawRoute {
            status: 302,
            headers: vec![("Location".into(), "/hop1".into())],
            body: vec![],
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    a.route(
        "/hop1",
        RawRoute {
            status: 302,
            headers: vec![("Location".into(), format!("{}/steal", b.base))],
            body: vec![],
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert!(matches!(
        http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)),
        Err(HttpError::HttpStatus { code: 302, .. })
    ));
    assert_eq!(a.seen_paths(), vec!["/usage"]);
    assert!(b.seen_paths().is_empty());

    // 5. Bodies below/at limit succeed; limit+1 refused without leaking body.
    for size in [1023, 1024] {
        a.route(
            "/usage",
            RawRoute {
                status: 200,
                headers: vec![],
                body: padded_json(size),
                close_delimited: false,
                delay_ms: 0,
                drip_ms: 0,
                stall_ms: 0,
            },
        );
        let bytes = read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024).unwrap();
        assert_eq!(bytes.len(), size);
    }
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body: padded_json(1025),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let over_err =
        read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024).unwrap_err();
    assert!(matches!(over_err, HttpError::ResponseTooLarge(_)));
    assert!(over_err.to_string().contains("1024"));
    assert!(!over_err.to_string().contains("xxxx"));

    // 6. Close-delimited (no Content-Length) bounded while read.
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body: padded_json(1024),
            close_delimited: true,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert_eq!(
        read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024)
            .unwrap()
            .len(),
        1024
    );
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body: padded_json(64 * 1024),
            close_delimited: true,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert!(matches!(
        read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024),
        Err(HttpError::ResponseTooLarge(_))
    ));

    // 7. Chunked body bounded while read.
    let big = padded_json(64 * 1024);
    let mut chunked = format!("{:x}\r\n", big.len()).into_bytes();
    chunked.extend_from_slice(&big);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![("Transfer-Encoding".into(), "chunked".into())],
            body: chunked,
            close_delimited: true,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert!(matches!(
        read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024),
        Err(HttpError::ResponseTooLarge(_))
    ));

    // 8. Declared oversize Content-Length refused without reading.
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![("Content-Length".into(), "1000000000000".into())],
            body: b"{}".to_vec(),
            close_delimited: true,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert!(matches!(
        read_bounded(&format!("{}/usage", a.base), &HashMap::new(), 2.0, 1024),
        Err(HttpError::ResponseTooLarge(_))
    ));

    // 9. Malformed JSON & HTTP 500 never leak body.
    a.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body: b"<html>secret-body-marker</html>".to_vec(),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let bad_json =
        http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)).unwrap_err();
    assert!(matches!(bad_json, HttpError::InvalidJson(_)));
    assert!(bad_json.to_string().contains("not JSON"));
    assert!(!bad_json.to_string().contains("secret-body-marker"));

    a.route(
        "/usage",
        RawRoute {
            status: 500,
            headers: vec![],
            body: b"secret-body-marker".repeat(512),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let err500 = http_json(&format!("{}/usage", a.base), Some(token), None, Some(2.0)).unwrap_err();
    assert!(matches!(err500, HttpError::HttpStatus { code: 500, .. }));
    assert!(!format!("{err500} {err500:?}").contains("secret-body-marker"));

    // 10. Console fetch follows no redirect and keeps previous snapshot intact.
    struct UrlOverrideFetcher {
        url: String,
        limit: usize,
        inner: HttpFetcher,
    }
    impl Fetcher for UrlOverrideFetcher {
        fn get(
            &self,
            _url: &str,
            headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            self.inner.get(&self.url, headers, self.limit)
        }
    }
    let state = TempDir::new().unwrap();
    let summary = state.path().join("console-summary.json");
    write_atomic(&summary, b"{\"kept\":true}\n").unwrap();
    a.route(
        "/export",
        RawRoute {
            status: 302,
            headers: vec![("Location".into(), format!("{}/steal", b.base))],
            body: vec![],
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let fetcher = UrlOverrideFetcher {
        url: format!("{}/export", a.base),
        limit: 1024,
        inner: HttpFetcher::new(2.0),
    };
    assert!(console::fetch_with_key(state.path(), Some(token), now_oct(), &fetcher).is_err());
    assert!(b.seen_paths().is_empty());
    a.route(
        "/export",
        RawRoute {
            status: 200,
            headers: vec![("Content-Type".into(), "text/csv".into())],
            body: vec![b'a'; 4096],
            close_delimited: true,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    assert!(console::fetch_with_key(state.path(), Some(token), now_oct(), &fetcher).is_err());
    assert_eq!(fs::read(&summary).unwrap(), b"{\"kept\":true}\n");
}

#[test]
fn http_guard_deadlines_and_collect_all_redirect_degradation() {
    let a = LoopbackOrigin::start();
    let b = LoopbackOrigin::start();
    let token = "synthetic-test-token-0000000000000000";

    // Stalled server times out before delay.
    a.route(
        "/stall-hdr",
        RawRoute {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            close_delimited: false,
            delay_ms: 1500,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let t0 = Instant::now();
    let err0 = http_json(
        &format!("{}/stall-hdr", a.base),
        Some(token),
        None,
        Some(0.3),
    )
    .unwrap_err();
    assert!(matches!(err0, HttpError::Timeout(_)), "got {err0:?}");
    assert!(t0.elapsed() < StdDuration::from_millis(1400));

    // Slow drip cannot outlast total timeout.
    a.route(
        "/drip",
        RawRoute {
            status: 200,
            headers: vec![],
            body: padded_json(200),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 50,
            stall_ms: 0,
        },
    );
    let t1 = Instant::now();
    let err1 = http_json(&format!("{}/drip", a.base), Some(token), None, Some(0.3)).unwrap_err();
    assert!(matches!(err1, HttpError::Timeout(_)), "got {err1:?}");
    assert!(t1.elapsed() < StdDuration::from_millis(1800));

    // Stall after first bytes ends at the global deadline.
    a.route(
        "/stall-body",
        RawRoute {
            status: 200,
            headers: vec![],
            body: padded_json(200),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 3000,
        },
    );
    let t2 = Instant::now();
    let err = http_json(
        &format!("{}/stall-body", a.base),
        Some(token),
        None,
        Some(1.0),
    )
    .unwrap_err();
    assert!(matches!(err, HttpError::Timeout(_)), "got {err:?}");
    assert!(t2.elapsed() < StdDuration::from_millis(2500));

    // collect_all degrades a redirected provider without leaking token or hitting origin B.
    let home = TempDir::new().unwrap();
    let auth = home.path().join(".local/share/opencode/auth.json");
    fs::create_dir_all(auth.parent().unwrap()).unwrap();
    fs::write(&auth, json!({"opencode-go": {"key": token}}).to_string()).unwrap();
    a.route(
        "/usage",
        RawRoute {
            status: 302,
            headers: vec![("Location".into(), format!("{}/steal", b.base))],
            body: vec![],
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "opencode-go",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(home.path().join("state"))
        .env("HOME", home.path())
        .env("OPENCODE_GO_BASE", &a.base)
        .env("TMOS_USAGE_PROVIDERS_DIR", home.path().join("no-defs"))
        .env("TMOS_USAGE_ACCOUNTS_FILE", "")
        .env_remove("OPENCODE_GO_API_KEY")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    let row = &doc["providers"][0];
    assert_eq!(row["status"], "unknown");
    assert!(row["note"].as_str().unwrap().contains("HTTP 302"));
    assert!(!text.contains(token));
    assert!(b.seen_paths().is_empty());
}

// =========================================================================
// 7. Usage history & archives (all 9 rules)
// =========================================================================

fn run_stats_cli(
    home: &Path,
    state: &Path,
    provider: &str,
    at: DateTime<Utc>,
    extra_env: &[(&str, &str)],
) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_usage-stats"));
    cmd.args([provider, &iso(at)])
        .arg(state)
        .env("HOME", home)
        .env("TZ", "UTC")
        .env("CLAUDE_CONFIG_DIR", "")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "usage-stats failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn write_claude_session(root: &Path, name: &str, when: DateTime<Utc>, tokens: i64) -> PathBuf {
    fs::create_dir_all(root).unwrap();
    let p = root.join(format!("{name}.jsonl"));
    fs::write(
        &p,
        format!(
            "{}\n",
            json!({"timestamp": iso(when), "message": {"usage": {"input_tokens": tokens}}})
        ),
    )
    .unwrap();
    set_mtime_secs(&p, when.timestamp(), 0);
    p
}

fn zstd_compress(data: &[u8]) -> Vec<u8> {
    let mut child = Command::new("zstd")
        .args(["-qc"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(data).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

#[test]
fn usage_history_busy_window_multi_root_pruning_and_retention() {
    let now = Utc.with_ymd_and_hms(2026, 6, 30, 12, 0, 0).unwrap();

    // 1. Busy window includes older sessions within 30d despite 600 recent files.
    let h1 = TempDir::new().unwrap();
    let s1 = h1.path().join("state");
    fs::create_dir(&s1).unwrap();
    let p1 = h1.path().join(".claude/projects");
    write_claude_session(&p1, "outside", now - Duration::days(32), 10000);
    write_claude_session(&p1, "older", now - Duration::days(29), 27);
    for i in 0..600 {
        write_claude_session(&p1, &format!("recent-{i}"), now, 1);
    }
    let stats1 = run_stats_cli(h1.path(), &s1, "claude-code", now, &[]);
    let pairs: Vec<(String, i64)> = stats1["daily"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["date"].as_str().unwrap().to_string(),
                r["tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("2026-06-01".to_string(), 27),
            ("2026-06-30".to_string(), 600)
        ]
    );

    // 2. Claude roots share sessions and keep distinct agents.
    let h2 = TempDir::new().unwrap();
    let s2 = h2.path().join("state");
    fs::create_dir(&s2).unwrap();
    let primary = h2.path().join(".claude/projects");
    let secondary = h2.path().join("alternative/projects");
    let configured = h2.path().join("configured");
    let shared_time = now - Duration::days(2);
    let mut row = json!({"timestamp": iso(shared_time), "sessionId": "shared-session", "message": {"usage": {"input_tokens": 70}}});
    fs::create_dir_all(&primary).unwrap();
    fs::create_dir_all(&secondary).unwrap();
    fs::write(primary.join("original.jsonl"), row.to_string()).unwrap();
    fs::write(secondary.join("renamed-copy.jsonl"), row.to_string()).unwrap();
    row["agentId"] = json!("child");
    row["message"]["usage"]["input_tokens"] = json!(5);
    fs::write(secondary.join("agent-child.jsonl"), row.to_string()).unwrap();
    write_claude_session(&secondary, "separate", now - Duration::days(1), 11);
    write_claude_session(
        &configured.join("projects"),
        "another",
        now - Duration::days(1),
        2,
    );
    fs::write(
        s2.join("history-sources.json"),
        json!({"claude_projects": [secondary.to_string_lossy(), primary.to_string_lossy()]})
            .to_string(),
    )
    .unwrap();
    let stats2 = run_stats_cli(
        h2.path(),
        &s2,
        "claude-code",
        now,
        &[("CLAUDE_CONFIG_DIR", configured.to_str().unwrap())],
    );
    assert_eq!(stats2["totals"]["tokens"], 88);
    assert_eq!(stats2["totals"]["sessions"], 4);

    // 3. Pruned days survive while recomputed days replace stored counts.
    let h3 = TempDir::new().unwrap();
    let s3 = h3.path().join("state");
    fs::create_dir(&s3).unwrap();
    let p3 = h3.path().join(".claude/projects");
    let pruned = write_claude_session(&p3, "older", now - Duration::days(29), 45);
    write_claude_session(&p3, "current", now, 24);
    let first3 = run_stats_cli(h3.path(), &s3, "claude-code", now, &[]);
    assert_eq!(first3["totals"]["tokens"], 69);
    fs::remove_file(pruned).unwrap();
    write_claude_session(&p3, "current", now, 4);
    let second3 = run_stats_cli(h3.path(), &s3, "claude-code", now, &[]);
    assert_eq!(second3["totals"]["tokens"], 49);
    assert_eq!(second3["daily"][0], first3["daily"][0]);
    assert_eq!(second3["today"]["tokens"], 4);
    assert_eq!(
        run_stats_cli(h3.path(), &s3, "codex", now, &[])["available"],
        false
    );
    let later3 = run_stats_cli(h3.path(), &s3, "claude-code", now + Duration::days(2), &[]);
    assert_eq!(
        later3["daily"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["tokens"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![4]
    );

    // 4. Stored history outlives the 30-day chart window (kept at 89d, pruned at 91d).
    let h4 = TempDir::new().unwrap();
    let s4 = h4.path().join("state");
    fs::create_dir(&s4).unwrap();
    let p4 = h4.path().join(".claude/projects");
    let src4 = write_claude_session(&p4, "older", now, 7);
    run_stats_cli(h4.path(), &s4, "claude-code", now, &[]);
    fs::remove_file(src4).unwrap();
    let at89 = run_stats_cli(h4.path(), &s4, "claude-code", now + Duration::days(89), &[]);
    assert_eq!(at89["available"], false);
    let hist89: Value =
        serde_json::from_slice(&fs::read(s4.join("daily-claude-code.json")).unwrap()).unwrap();
    assert_eq!(hist89["2026-06-30"]["tokens"], 7);
    run_stats_cli(h4.path(), &s4, "claude-code", now + Duration::days(91), &[]);
    let hist91: Value =
        serde_json::from_slice(&fs::read(s4.join("daily-claude-code.json")).unwrap()).unwrap();
    assert_eq!(hist91, json!({}));
}

#[test]
fn usage_history_zstd_archives_twins_and_missing_decoder() {
    let now = Utc.with_ymd_and_hms(2026, 6, 30, 12, 0, 0).unwrap();

    // 1. Compressed rollout + plain twin count once; bad archive marks incomplete.
    let h1 = TempDir::new().unwrap();
    let s1 = h1.path().join("state");
    fs::create_dir(&s1).unwrap();
    let root1 = h1.path().join(".codex/sessions");
    fs::create_dir_all(&root1).unwrap();
    let data = format!(
        "{}\n",
        json!({"type": "token_usage_record", "timestamp": iso(now), "payload": {"usage": {"total_tokens": 19}}})
    );
    let packed = zstd_compress(data.as_bytes());
    fs::write(root1.join("rollout-archived.jsonl.zst"), &packed).unwrap();
    fs::write(root1.join("rollout-active.jsonl.zst"), &packed).unwrap();
    fs::write(root1.join("rollout-active.jsonl"), data.as_bytes()).unwrap();
    fs::write(
        root1.join("rollout-bad.jsonl.zst"),
        &packed[..packed.len() - 2],
    )
    .unwrap();
    let stats1 = run_stats_cli(h1.path(), &s1, "codex", now, &[]);
    assert_eq!(stats1["totals"]["tokens"], 38);
    assert_eq!(stats1["totals"]["sessions"], 2);
    let note1 = stats1["note"].as_str().unwrap();
    assert!(note1.to_ascii_lowercase().contains("incomplete"));
    assert!(note1.contains("could not be decoded"));

    // 2. Missing zstd decoder is reported separately from decompression limit.
    let h2 = TempDir::new().unwrap();
    let s2 = h2.path().join("state");
    fs::create_dir(&s2).unwrap();
    let root2 = h2.path().join(".codex/sessions");
    fs::create_dir_all(&root2).unwrap();
    fs::write(root2.join("rollout-recent.jsonl.zst"), b"").unwrap();
    let stats2 = run_stats_cli(
        h2.path(),
        &s2,
        "codex",
        now,
        &[("PATH", h2.path().to_str().unwrap())],
    );
    assert_eq!(stats2["available"], false);
    assert_eq!(stats2["coverage_days"], 0);
    let note2 = stats2["note"].as_str().unwrap();
    assert!(note2.contains("zstd was not found"), "note={note2}");
    assert!(!note2.contains("decompression limit"));
}

// =========================================================================
// 8. Antigravity CLI, dual exports, OpenCode, and Pi rules
// =========================================================================

fn agy_quota_json() -> Value {
    json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
        {"name": "Gemini Models", "buckets": [
            {"window": "weekly", "remaining_fraction": 0.8, "reset_time": "2026-10-21T18:00:00Z"},
            {"window": "5h", "remaining_fraction": 0.6, "reset_time": "2026-10-14T23:00:00Z"}
        ]},
        {"name": "Claude and GPT models", "buckets": [
            {"window": "5h", "remaining_fraction": 0.1, "reset_time": "2026-10-14T23:00:00Z"}
        ]}
    ]}}})
}

#[test]
fn antigravity_quota_validation_cli_flags_version_log_and_api_mode() {
    let now = now_oct();
    // Invalid quota payloads & fractions return unknown, never zero.
    for payload in [
        json!({}),
        json!({"status": "SUCCESS", "command": {"name": "usage", "data": {}}}),
    ] {
        let r = parse_antigravity(&payload, Some(now), "antigravity");
        assert_eq!(r["status"], "unknown");
        assert_eq!(r["windows"], json!([]));
    }
    for bad in [
        Value::Null,
        json!(true),
        json!(-0.1),
        json!(1.1),
        json!("0.8"),
    ] {
        let mut p = agy_quota_json();
        p["command"]["data"]["groups"] = json!([p["command"]["data"]["groups"][0]]);
        for b in p["command"]["data"]["groups"][0]["buckets"]
            .as_array_mut()
            .unwrap()
        {
            b["remaining_fraction"] = bad.clone();
        }
        assert_eq!(
            parse_antigravity(&p, Some(now), "antigravity")["status"],
            "unknown"
        );
    }
    // Non-Gemini group only keeps quota_groups without inventing top-level Gemini windows.
    let mut no_gemini = agy_quota_json();
    no_gemini["command"]["data"]["groups"] = json!([no_gemini["command"]["data"]["groups"][1]]);
    let ng = parse_antigravity(&no_gemini, Some(now), "antigravity");
    assert_eq!(ng["windows"], json!([]));
    assert_eq!(ng["quota_groups"].as_array().unwrap().len(), 1);

    // Fake agy CLI verifies exact args, AGY_CLI_DISABLE_AUTO_UPDATE=true, single truncated 0600 log, temp cleanup.
    let dir = TempDir::new().unwrap();
    let args_log = dir.path().join("args.txt");
    let env_log = dir.path().join("env.txt");
    let fake_agy = dir.path().join("fake-agy");
    let quota_str = agy_quota_json().to_string();
    common::write_script(
        &fake_agy,
        &format!(
            r#"#!/bin/sh
echo "AGY_CLI_DISABLE_AUTO_UPDATE=$AGY_CLI_DISABLE_AUTO_UPDATE" >> "{}"
if [ "$1" = "--version" ]; then echo "1.4.3"; exit 0; fi
printf '%s\n' "$@" > "{}"
logfile=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--log-file" ]; then logfile="$arg"; fi
    prev="$arg"
done
if [ -n "$logfile" ]; then echo "run-entry" >> "$logfile"; fi
printf '%s\n' '{}'
"#,
            env_log.display(),
            args_log.display(),
            quota_str
        ),
        0o700,
    );

    let state = dir.path().join("state");
    let log_file = state.join("agy-cli.log");
    for _ in 0..2 {
        let res = agy_usage::cli_json(Some(&log_file), Some(fake_agy.to_str().unwrap())).unwrap();
        assert_eq!(res["status"], "SUCCESS");
    }
    assert_eq!(fs::read_to_string(&log_file).unwrap(), "run-entry\n");
    assert_eq!(
        fs::metadata(&log_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let recorded_args: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        &recorded_args[..7],
        &[
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "15s",
            "--log-file"
        ]
    );
    let recorded_envs = fs::read_to_string(&env_log).unwrap();
    assert!(recorded_envs
        .lines()
        .all(|l| l == "AGY_CLI_DISABLE_AUTO_UPDATE=true"));

    // Temp log directory cleaned up when log_file is None.
    agy_usage::cli_json(None, Some(fake_agy.to_str().unwrap())).unwrap();
    let spare_args: Vec<String> = fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let spare_log = PathBuf::from(&spare_args[7]);
    assert_ne!(spare_log, log_file);
    assert!(!spare_log.parent().unwrap().exists());

    // Old agy (< 1.3.5) is refused after --version alone (never sends /usage).
    let old_count = dir.path().join("old-count.txt");
    let old_agy = dir.path().join("old-agy");
    common::write_script(
        &old_agy,
        &format!(
            "#!/bin/sh\necho call >> \"{}\"\necho 1.2.0\n",
            old_count.display()
        ),
        0o700,
    );
    assert_eq!(
        agy_usage::cli_json(Some(&log_file), Some(old_agy.to_str().unwrap())),
        Err(CliError::OldVersion)
    );
    assert_eq!(fs::read_to_string(&old_count).unwrap().lines().count(), 1);

    // agy without --log-file flag fails with CliError::NoLogFile and never retries without --log-file.
    let no_log_calls = dir.path().join("nolog-calls.txt");
    let no_log_agy = dir.path().join("nolog-agy");
    common::write_script(
        &no_log_agy,
        &format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "1.3.5"; exit 0; fi
echo "$@" >> "{}"
echo "flag provided but not defined: -log-file" >&2
exit 2
"#,
            no_log_calls.display()
        ),
        0o700,
    );
    assert_eq!(
        agy_usage::cli_json(Some(&log_file), Some(no_log_agy.to_str().unwrap())),
        Err(CliError::NoLogFile)
    );
    let nl_res = agy_usage::collect(
        &state,
        "antigravity",
        Some(no_log_agy.to_str().unwrap()),
        "agy-cli.log",
        None,
    );
    assert_eq!(nl_res["status"], "unknown");
    assert!(nl_res["note"].as_str().unwrap().contains("--log-file"));
    for line in fs::read_to_string(&no_log_calls).unwrap().lines() {
        assert!(line.contains("--log-file"));
    }

    // API mode (settings.json modelProvider=gemini) refuses subscription stats and CLI call.
    let api_home = TempDir::new().unwrap();
    let api_brain = api_home.path().join(".gemini/antigravity-cli/brain");
    fs::create_dir_all(&api_brain).unwrap();
    fs::write(
        api_brain.parent().unwrap().join("settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .unwrap();
    let api_stats = scan_antigravity_stats(now, Some(&api_brain), &api_home.path().join("state"));
    assert_eq!(api_stats["available"], false);
    assert!(api_stats["note"].as_str().unwrap().contains("API billing"));

    // Collector subprocess in API mode never runs agy and returns unknown.
    let api_out = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "antigravity",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(api_home.path().join("state"))
        .env("HOME", api_home.path())
        .env("TMOS_AGY_BIN", &fake_agy)
        .env("TMOS_USAGE_PROVIDERS_DIR", api_home.path().join("no-defs"))
        .env("TMOS_USAGE_ACCOUNTS_FILE", "")
        .output()
        .unwrap();
    assert!(api_out.status.success());
    let api_doc: Value = serde_json::from_slice(&api_out.stdout).unwrap();
    assert_eq!(api_doc["providers"][0]["status"], "unknown");
    assert_eq!(api_doc["providers"][0]["stats"]["available"], false);
}

#[test]
fn antigravity_dual_exports_chunks_stale_full_and_subsecond_sibling_updates() {
    let now = now_oct();
    let prompt = |step: i64, when: DateTime<Utc>| {
        json!({"step_index": step, "type": "USER_INPUT", "source": "USER_EXPLICIT", "status": "DONE",
               "created_at": iso(when), "content": "PRIVATE_PROMPT"})
    };
    let reply = |step: i64, when: DateTime<Utc>, inp: i64, out: i64| {
        json!({"step_index": step, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE",
               "created_at": iso(when), "input_tokens": inp, "output_tokens": out, "cache_read_tokens": 70,
               "content": "PRIVATE_RESPONSE"})
    };
    let write_conv = |root: &Path, name: &str, full: Option<&[Value]>, short: Option<&[Value]>| {
        let logs = root.join(name).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        if let Some(rows) = full {
            fs::write(
                logs.join("transcript_full.jsonl"),
                rows.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n",
            )
            .unwrap();
        }
        if let Some(rows) = short {
            fs::write(
                logs.join("transcript.jsonl"),
                rows.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n",
            )
            .unwrap();
        }
        logs
    };

    // 1. Canonical dedup, chunks exclusion, cache_read not summed, no secrets leaked, empty -> unavailable.
    let d1 = TempDir::new().unwrap();
    assert_eq!(
        scan_antigravity_stats(now, Some(&d1.path().join("empty")), &d1.path().join("s0"))
            ["available"],
        false
    );
    let rows = vec![
        prompt(0, now),
        reply(1, now, 100, 20),
        prompt(2, Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()),
        json!({"step_index": 3, "type": "GENERIC", "source": "MODEL", "status": "DONE", "created_at": iso(now), "input_tokens": 1000}),
        reply(1, now, 100, 20),
    ];
    let logs1 = write_conv(&d1.path().join("brain"), "s1", Some(&rows), Some(&rows));
    let chunks = logs1.join("chunks/transcript_full");
    fs::create_dir_all(&chunks).unwrap();
    fs::copy(
        logs1.join("transcript_full.jsonl"),
        chunks.join("00000000.jsonl"),
    )
    .unwrap();
    let st1 = d1.path().join("state1");
    let first = scan_antigravity_stats(now, Some(&d1.path().join("brain")), &st1);
    let second = scan_antigravity_stats(now, Some(&d1.path().join("brain")), &st1);
    assert_eq!(first["totals"]["prompts"], 1);
    assert_eq!(first["totals"]["tokens"], 120);
    assert_eq!(first["scan"]["files_partial"], 0);
    assert_eq!(second["scan"]["files_cached"], 1);
    let exposed = format!(
        "{}{}",
        first,
        fs::read_to_string(st1.join("stats-cache.json")).unwrap()
    );
    assert!(!exposed.contains("PRIVATE_"));

    // 2. Full export stale (>30d) while short export active stays in window.
    let d2 = TempDir::new().unwrap();
    let old = now - Duration::days(40);
    let full2 = vec![prompt(0, old), reply(1, old, 100, 20)];
    let short2 = vec![
        prompt(0, old),
        reply(1, old, 100, 20),
        prompt(2, now),
        reply(3, now, 50, 10),
    ];
    let logs2 = write_conv(
        &d2.path().join("brain"),
        "conv",
        Some(&full2),
        Some(&short2),
    );
    set_mtime_secs(&logs2.join("transcript_full.jsonl"), old.timestamp(), 0);
    set_mtime_secs(&logs2.join("transcript.jsonl"), now.timestamp(), 0);
    let st2 = scan_antigravity_stats(
        now,
        Some(&d2.path().join("brain")),
        &d2.path().join("state"),
    );
    assert_eq!(st2["available"], true);
    assert_eq!(st2["totals"]["prompts"], 1);
    assert_eq!(st2["totals"]["tokens"], 60);

    // 3. Each conversation counts once across all exports; sibling change refreshes cache; subsecond rewrite refreshes.
    let d3 = TempDir::new().unwrap();
    let at = now - Duration::hours(1);
    let logs3 = write_conv(
        &d3.path().join("brain"),
        "conv",
        Some(&[prompt(0, at)]),
        Some(&[prompt(0, at), reply(1, at, 7, 3)]),
    );
    set_mtime_secs(
        &logs3.join("transcript_full.jsonl"),
        at.timestamp(),
        900_000_000,
    );
    set_mtime_secs(&logs3.join("transcript.jsonl"), at.timestamp(), 100_000_000);
    let st3_dir = d3.path().join("state");
    let before = scan_antigravity_stats(now, Some(&d3.path().join("brain")), &st3_dir);
    assert_eq!(before["totals"]["tokens"], 10);
    write_conv(
        &d3.path().join("brain"),
        "conv",
        None,
        Some(&[prompt(0, at), reply(1, at, 8, 4)]),
    );
    set_mtime_secs(&logs3.join("transcript.jsonl"), at.timestamp(), 200_000_000);
    let after = scan_antigravity_stats(now, Some(&d3.path().join("brain")), &st3_dir);
    assert_eq!(after["totals"]["tokens"], 12);

    // 4. Divergent exports with same newest step count the one written last.
    let d4 = TempDir::new().unwrap();
    let logs4 = write_conv(
        &d4.path().join("brain"),
        "conv",
        Some(&[prompt(0, at), reply(1, at, 100, 20)]),
        Some(&[prompt(0, at), reply(1, at - Duration::minutes(5), 7, 3)]),
    );
    set_mtime_secs(&logs4.join("transcript_full.jsonl"), at.timestamp(), 0);
    set_mtime_secs(&logs4.join("transcript.jsonl"), now.timestamp(), 0);
    let st4 = scan_antigravity_stats(
        now,
        Some(&d4.path().join("brain")),
        &d4.path().join("state"),
    );
    assert_eq!(st4["totals"]["tokens"], 10);
}

#[test]
fn opencode_mid_session_provider_switch_and_future_rows() {
    let now = now_oct();
    let later = now + Duration::days(1);
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("opencode.db");
    let ms_now = now.timestamp_millis();
    let ms_later = later.timestamp_millis();

    let sql = format!(
        r#"CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT);
INSERT INTO session_message VALUES ('s0','switch',0,{ms_now},'user','{{"text":"x"}}');
INSERT INTO session_message VALUES ('s1','switch',1,{ms_now},'assistant','{{"model":{{"id":"claude-x","providerID":"anthropic"}},"tokens":{{"input":100,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}}}}');
INSERT INTO session_message VALUES ('s2','switch',2,{ms_now},'user','{{"text":"y"}}');
INSERT INTO session_message VALUES ('s3','switch',3,{ms_now},'assistant','{{"model":{{"id":"m1","providerID":"opencode-go"}},"tokens":{{"input":7,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}}}}');
INSERT INTO session_message VALUES ('w0','waiting',0,{ms_now},'user','{{"text":"unanswered"}}');
INSERT INTO session_message VALUES ('f0','fut',0,{ms_later},'user','{{"text":"future"}}');
INSERT INTO session_message VALUES ('f1','fut',1,{ms_later},'assistant','{{"model":{{"id":"m1","providerID":"opencode-go"}},"tokens":{{"input":20,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}}}}');"#
    );
    assert!(Command::new("sqlite3")
        .arg(&db)
        .arg(sql)
        .status()
        .unwrap()
        .success());

    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    let first = scan_opencode_stats(now, Some(&db), &state);
    assert_eq!(first["totals"]["prompts"], 1);
    assert_eq!(first["totals"]["tokens"], 7);
    assert_eq!(first["totals"]["sessions"], 1);
    // Future rows prevented caching; re-scan re-reads and after later arrives, counts them.
    let again = scan_opencode_stats(now, Some(&db), &state);
    assert_eq!(again["scan"]["files_scanned"], 1);
    assert_eq!(again["scan"]["files_cached"], 0);
    let after = scan_opencode_stats(later + Duration::minutes(1), Some(&db), &state);
    assert_eq!(after["totals"]["prompts"], 2);
    assert_eq!(after["totals"]["tokens"], 27);
}

#[test]
fn pi_non_assistant_usage_configured_dirs_relative_warning_future_and_google_ai_ultra() {
    let now = now_oct();
    let later = now + Duration::days(1);

    // 1. Non-assistant usage (compaction, usage, model_change, branch_summary) & configured PI_CODING_AGENT_DIR.
    let h1 = TempDir::new().unwrap();
    let s1 = h1.path().join("state");
    fs::create_dir(&s1).unwrap();
    let worker_sessions = h1.path().join("worker/sessions/--project--");
    fs::create_dir_all(&worker_sessions).unwrap();
    let at = iso(now);
    let pi_rows = vec![
        json!({"type": "session", "id": "pi-s1"}),
        json!({"type": "model_change", "timestamp": at, "provider": "commandcode", "modelId": "cc/m1"}),
        json!({"type": "message", "id": "u1", "timestamp": at, "message": {"role": "user", "content": "x"}}),
        json!({"type": "message", "id": "a1", "timestamp": at, "message": {
            "role": "assistant", "provider": "commandcode", "model": "cc/m1",
            "usage": {"input": 10, "output": 5, "totalTokens": 15}}}),
        json!({"type": "compaction", "timestamp": at, "summary": "s", "firstKeptEntryId": "a",
            "usage": {"input": 90, "output": 10, "totalTokens": 100}}),
        json!({"type": "usage", "kind": "cache_warm", "timestamp": at, "provider": "commandcode", "model": "cc/m1",
            "usage": {"input": 0, "output": 0, "cacheRead": 50, "cacheWrite": 0, "totalTokens": 50}}),
        json!({"type": "usage", "kind": "cache_warm", "timestamp": at, "provider": "openrouter", "model": "x/y",
            "usage": {"input": 1000, "totalTokens": 1000}}),
        json!({"type": "model_change", "timestamp": at, "provider": "openrouter", "modelId": "x/y"}),
        json!({"type": "branch_summary", "timestamp": at, "fromId": "b", "summary": "s",
            "usage": {"input": 7, "totalTokens": 7}}),
    ];
    fs::write(
        worker_sessions.join("s.jsonl"),
        pi_rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    // Default dir has different data that must be ignored while PI_CODING_AGENT_DIR is set.
    let def_sessions = h1.path().join(".pi/agent/sessions/--project--");
    fs::create_dir_all(&def_sessions).unwrap();
    fs::write(
        def_sessions.join("d.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            json!({"type": "session", "id": "d"}),
            json!({"type": "message", "id": "du1", "timestamp": at, "message": {"role": "user"}}),
            json!({"type": "message", "id": "da1", "timestamp": at, "message": {"role": "assistant", "provider": "commandcode", "model": "cc/m1", "usage": {"input": 99, "totalTokens": 99}}})
        ),
    )
    .unwrap();
    let st1 = run_stats_cli(
        h1.path(),
        &s1,
        "command-code",
        now,
        &[(
            "PI_CODING_AGENT_DIR",
            h1.path().join("worker").to_str().unwrap(),
        )],
    );
    assert_eq!(st1["totals"]["tokens"], 165);
    assert_eq!(st1["totals"]["prompts"], 1);
    assert_eq!(st1["scan"]["pi_prompts"], 1);
    assert_eq!(st1["source"], "~/.commandcode/projects + ~/worker/sessions");
    let m1 = st1["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "m1")
        .unwrap();
    assert_eq!(m1["total_tokens"], 165);
    assert_eq!(m1["cache_read_tokens"], 50);

    // 2. Relative sessionDir reported via pi_unfollowed for both command-code and antigravity.
    let h2 = TempDir::new().unwrap();
    let s2 = h2.path().join("state");
    fs::create_dir(&s2).unwrap();
    let agent2 = h2.path().join(".pi/agent");
    fs::create_dir_all(&agent2).unwrap();
    fs::write(
        agent2.join("settings.json"),
        r#"{"sessionDir":".pi/sessions"}"#,
    )
    .unwrap();
    let cc2 = run_stats_cli(h2.path(), &s2, "command-code", now, &[]);
    assert_eq!(cc2["scan"]["pi_unfollowed"], "sessionDir");
    assert!(cc2["note"].as_str().unwrap().contains("not counted"));
    let ag2 = run_stats_cli(h2.path(), &s2, "antigravity", now, &[]);
    assert_eq!(ag2["scan"]["pi_unfollowed"], "sessionDir");
    assert!(ag2["note"].as_str().unwrap().contains("not counted"));

    // 3. Pi-only google-ai-ultra when brain dir is empty, unrelated Pi does not pollute, future Pi rows wait.
    let h3 = TempDir::new().unwrap();
    let s3 = h3.path().join("state");
    fs::create_dir(&s3).unwrap();
    let p3 = h3.path().join(".pi/agent/sessions/project");
    fs::create_dir_all(&p3).unwrap();
    let later_iso = iso(later);
    fs::write(
        p3.join("ultra.jsonl"),
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"type": "session", "id": "pi-ultra-only"}),
            json!({"type": "message", "id": "u1", "timestamp": at, "message": {"role": "user"}}),
            json!({"type": "message", "id": "a1", "timestamp": at, "message": {"role": "assistant", "provider": "google-ai-ultra", "model": "gemini-4-neon", "usage": {"input": 100, "output": 50, "totalTokens": 150}}}),
            json!({"type": "message", "id": "u2", "timestamp": later_iso, "message": {"role": "user"}}),
            json!({"type": "message", "id": "a2", "timestamp": later_iso, "message": {"role": "assistant", "provider": "google-ai-ultra", "model": "gemini-4-neon", "usage": {"input": 20, "output": 10, "totalTokens": 30}}}),
        ),
    )
    .unwrap();
    let ag_now = run_stats_cli(h3.path(), &s3, "antigravity", now, &[]);
    assert_eq!(ag_now["available"], true);
    assert_eq!(ag_now["totals"]["prompts"], 1);
    assert_eq!(ag_now["totals"]["tokens"], 150);
    assert_eq!(ag_now["scan"]["pi_prompts"], 1);
    // Future rows were not cached; after `later`, both count.
    let ag_again = run_stats_cli(h3.path(), &s3, "antigravity", now, &[]);
    assert_eq!(ag_again["scan"]["files_cached"], 0);
    let ag_later = run_stats_cli(
        h3.path(),
        &s3,
        "antigravity",
        later + Duration::minutes(1),
        &[],
    );
    assert_eq!(ag_later["totals"]["prompts"], 2);
    assert_eq!(ag_later["totals"]["tokens"], 180);

    // 4. OpenCode Go key is read from configured PI_CODING_AGENT_DIR.
    let h4 = TempDir::new().unwrap();
    let agent4 = h4.path().join("worker");
    fs::create_dir_all(&agent4).unwrap();
    fs::write(
        agent4.join("auth.json"),
        json!({"opencode-go": {"key": "synthetic-pi-oc-key"}}).to_string(),
    )
    .unwrap();
    let srv4 = LoopbackOrigin::start();
    srv4.route(
        "/usage",
        RawRoute {
            status: 200,
            headers: vec![],
            body:
                json!({"usage": {"rolling": {"percent": 10, "resetsAt": "2026-09-21T22:00:00Z"}}})
                    .to_string()
                    .into_bytes(),
            close_delimited: false,
            delay_ms: 0,
            drip_ms: 0,
            stall_ms: 0,
        },
    );
    let out4 = Command::new(env!("CARGO_BIN_EXE_tmos-ai-usage"))
        .args([
            "--once",
            "--json",
            "--only",
            "opencode-go",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(h4.path().join("state"))
        .env("HOME", h4.path())
        .env("OPENCODE_GO_BASE", &srv4.base)
        .env("PI_CODING_AGENT_DIR", &agent4)
        .env("TMOS_USAGE_PROVIDERS_DIR", h4.path().join("no-defs"))
        .env("TMOS_USAGE_ACCOUNTS_FILE", "")
        .env_remove("OPENCODE_GO_API_KEY")
        .output()
        .unwrap();
    assert!(out4.status.success());
    let doc4: Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert_eq!(doc4["providers"][0]["status"], "ok");
    assert_eq!(
        srv4.seen.lock().unwrap()[0]
            .1
            .get("authorization")
            .map(String::as_str),
        Some("Bearer synthetic-pi-oc-key")
    );

    // 5. Pi sessionDir precedence (env > settings.json > default), orphaned fork, and Antigravity isolation.
    let h5 = TempDir::new().unwrap();
    let s5 = h5.path().join("state");
    fs::create_dir(&s5).unwrap();
    let agent5 = h5.path().join("worker");
    fs::create_dir_all(&agent5).unwrap();
    let from_settings = h5.path().join("from-settings");
    let from_env = h5.path().join("from-env");
    fs::create_dir_all(&from_settings).unwrap();
    fs::create_dir_all(&from_env).unwrap();
    fs::write(
        agent5.join("settings.json"),
        json!({"sessionDir": "~/from-settings"}).to_string(),
    )
    .unwrap();
    let pi_cc_row = |id: &str, tok: i64| {
        format!(
            "{}\n{}\n{}\n",
            json!({"type": "session", "id": id}),
            json!({"type": "message", "id": format!("u-{id}"), "timestamp": at, "message": {"role": "user"}}),
            json!({"type": "message", "id": format!("a-{id}"), "timestamp": at, "message": {"role": "assistant", "provider": "commandcode", "model": "cc/m1", "usage": {"input": tok, "totalTokens": tok}}}),
        )
    };
    fs::write(from_settings.join("s.jsonl"), pi_cc_row("set", 11)).unwrap();
    fs::write(from_env.join("e.jsonl"), pi_cc_row("env", 22)).unwrap();
    let via_settings = run_stats_cli(
        h5.path(),
        &s5,
        "command-code",
        now,
        &[("PI_CODING_AGENT_DIR", agent5.to_str().unwrap())],
    );
    assert_eq!(via_settings["totals"]["tokens"], 11);
    let via_env = run_stats_cli(
        h5.path(),
        &s5,
        "command-code",
        now,
        &[
            ("PI_CODING_AGENT_DIR", agent5.to_str().unwrap()),
            ("PI_CODING_AGENT_SESSION_DIR", "~/from-env"),
        ],
    );
    assert_eq!(via_env["totals"]["tokens"], 22);

    // Orphaned parent fork: once parent is deleted, child's copied entries still count once.
    let fork_dir = h5.path().join("forks");
    fs::create_dir_all(&fork_dir).unwrap();
    let parent_p = fork_dir.join("p.jsonl");
    let turn1 = format!(
        "{}\n{}\n",
        json!({"type": "message", "id": "u1", "timestamp": at, "message": {"role": "user"}}),
        json!({"type": "message", "id": "a1", "timestamp": at, "message": {"role": "assistant", "provider": "commandcode", "model": "cc/m1", "usage": {"input": 15, "totalTokens": 15}}}),
    );
    let turn2 = format!(
        "{}\n{}\n",
        json!({"type": "message", "id": "u2", "timestamp": at, "message": {"role": "user"}}),
        json!({"type": "message", "id": "a2", "timestamp": at, "message": {"role": "assistant", "provider": "commandcode", "model": "cc/m1", "usage": {"input": 20, "totalTokens": 20}}}),
    );
    let turn3 = format!(
        "{}\n{}\n",
        json!({"type": "message", "id": "u3", "timestamp": at, "message": {"role": "user"}}),
        json!({"type": "message", "id": "a3", "timestamp": at, "message": {"role": "assistant", "provider": "commandcode", "model": "cc/m1", "usage": {"input": 25, "totalTokens": 25}}}),
    );
    fs::write(
        &parent_p,
        format!("{}\n{turn1}", json!({"type": "session", "id": "p"})),
    )
    .unwrap();
    let child_p = fork_dir.join("c.jsonl");
    fs::write(
        &child_p,
        format!(
            "{}\n{turn1}{turn2}",
            json!({"type": "session", "id": "c", "parentSession": parent_p.to_string_lossy()})
        ),
    )
    .unwrap();
    fs::write(
        fork_dir.join("g.jsonl"),
        format!(
            "{}\n{turn1}{turn2}{turn3}",
            json!({"type": "session", "id": "g", "parentSession": child_p.to_string_lossy()})
        ),
    )
    .unwrap();
    assert_eq!(
        pi_activity::scan(Some(&fork_dir), Some(now))["command-code"].turns,
        3
    );
    fs::remove_file(&parent_p).unwrap();
    let orphaned = pi_activity::scan(Some(&fork_dir), Some(now));
    assert_eq!(orphaned["command-code"].turns, 3);
    assert_eq!(orphaned["command-code"].sessions, 2);

    // Forks of an ancestor left out by SCAN_MAX_FILES still count its history once.
    let sib_dir = h5.path().join("sib-forks");
    fs::create_dir_all(&sib_dir).unwrap();
    let anc = sib_dir.join("p.jsonl");
    fs::write(
        &anc,
        format!("{}\n{turn1}", json!({"type": "session", "id": "sp"})),
    )
    .unwrap();
    set_mtime_secs(&anc, (now - Duration::hours(3)).timestamp(), 0);
    let pad_ts = (now - Duration::minutes(150)).timestamp();
    for i in 0..pi_activity::SCAN_MAX_FILES.saturating_sub(2) {
        let pad = sib_dir.join(format!("pad-{i:04}.jsonl"));
        fs::write(
            &pad,
            format!("{}\n", json!({"type": "session", "id": format!("pad-{i}")})),
        )
        .unwrap();
        set_mtime_secs(&pad, pad_ts, 0);
    }
    let fork_a = sib_dir.join("a.jsonl");
    fs::write(
        &fork_a,
        format!(
            "{}\n{turn1}{turn2}",
            json!({"type": "session", "id": "sa", "parentSession": anc.to_string_lossy()})
        ),
    )
    .unwrap();
    set_mtime_secs(&fork_a, (now - Duration::hours(2)).timestamp(), 0);
    let fork_b = sib_dir.join("b.jsonl");
    fs::write(
        &fork_b,
        format!(
            "{}\n{turn1}{turn3}",
            json!({"type": "session", "id": "sb", "parentSession": anc.to_string_lossy()})
        ),
    )
    .unwrap();
    set_mtime_secs(&fork_b, (now - Duration::hours(1)).timestamp(), 0);
    let capped = pi_activity::scan(Some(&sib_dir), Some(now));
    assert_eq!(capped["command-code"].turns, 3);
    assert_eq!(capped["command-code"].sessions, 3);
    let sib_state = h5.path().join("sib-state");
    fs::create_dir(&sib_state).unwrap();
    let sib_stats = run_stats_cli(
        h5.path(),
        &sib_state,
        "command-code",
        now,
        &[("PI_CODING_AGENT_SESSION_DIR", sib_dir.to_str().unwrap())],
    );
    assert_eq!(sib_stats["totals"]["prompts"], 3);
    assert_eq!(sib_stats["totals"]["tokens"], 60);

    // Unrelated Pi sessions do not pollute Antigravity; explicit root ignores Pi google-ai-ultra.
    let h6 = TempDir::new().unwrap();
    let s6 = h6.path().join("state");
    fs::create_dir(&s6).unwrap();
    let p6 = h6.path().join(".pi/agent/sessions/project");
    fs::create_dir_all(&p6).unwrap();
    fs::write(p6.join("cc.jsonl"), pi_cc_row("only-cc", 50)).unwrap();
    let empty_ag = run_stats_cli(h6.path(), &s6, "antigravity", now, &[]);
    assert_eq!(empty_ag["available"], false);
    assert!(empty_ag["scan"].get("pi_prompts").is_none());
    let explicit_ag = scan_antigravity_stats(now, Some(&h6.path().join("isolated-brain")), &s6);
    assert_eq!(explicit_ag["available"], false);
    assert!(explicit_ag["scan"].get("pi_prompts").is_none());
}

// =========================================================================
// 9. Full `--once` round & asset discovery from another directory
// =========================================================================

#[test]
fn cli_once_from_other_dir_runs_complete_pipeline_locks_and_selftest() {
    let bin = env!("CARGO_BIN_EXE_tmos-ai-usage");
    let home = TempDir::new().unwrap();
    let state = home.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, Permissions::from_mode(0o700)).unwrap();

    // Seed imports/, outcome-events/, model-outcomes.json, subscriptions.json.
    let imports = state.join("imports");
    fs::create_dir(&imports).unwrap();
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
    let outcomes_dir = state.join("outcome-events");
    fs::create_dir(&outcomes_dir).unwrap();
    fs::set_permissions(&outcomes_dir, Permissions::from_mode(0o700)).unwrap();
    fs::write(
        outcomes_dir.join("ev.jsonl"),
        format!(
            "{}\n",
            json!({"type": "task_registered", "event_id": "e1", "task_id": "t1",
                   "provider": "codex", "cohort": "fixes", "started_at": iso(Utc::now() - Duration::hours(1))})
        ),
    )
    .unwrap();
    subscription::save_price(&state, "codex", 20.0, "month", "user", None, now_oct()).unwrap();

    // Run `--selftest` from /tmp (a completely different working directory).
    let selftest = Command::new(bin)
        .arg("--selftest")
        .current_dir("/tmp")
        .output()
        .unwrap();
    assert!(
        selftest.status.success(),
        "selftest from /tmp failed: {}",
        String::from_utf8_lossy(&selftest.stdout)
    );

    // Run `--once --json` from /tmp; verify bundled offers, report_import, outcome_import, outcomes,
    // billing, comparison_mode, activity, outcome_models, outcome_value, usage.json 0600.
    let once = Command::new(bin)
        .args([
            "--once",
            "--json",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&state)
        .current_dir("/tmp")
        .env("HOME", home.path())
        .env("TMOS_AGY_BIN", home.path().join("missing-agy"))
        .env("TMOS_USAGE_PROVIDERS_DIR", home.path().join("no-defs"))
        .env("TMOS_USAGE_ACCOUNTS_FILE", "")
        .output()
        .unwrap();
    assert!(
        once.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&once.stderr)
    );
    let doc: Value = serde_json::from_slice(&once.stdout).unwrap();
    assert_eq!(doc["report_import"]["imported"], 1);
    assert_eq!(doc["outcome_import"]["applied"], 1);
    assert_eq!(doc["comparison_mode"], "activity");
    assert_eq!(doc["outcome_models"]["status"], "missing");

    let providers = doc["providers"].as_array().unwrap();
    let cc = providers
        .iter()
        .find(|p| p["provider"] == "command-code")
        .unwrap();
    assert_eq!(cc["offers"].as_array().unwrap().len(), 3);
    let oc = providers
        .iter()
        .find(|p| p["provider"] == "opencode-go")
        .unwrap();
    assert_eq!(oc["report"]["metrics"]["Requests"], 1);
    let cx = providers.iter().find(|p| p["provider"] == "codex").unwrap();
    assert_eq!(cx["outcomes"]["counts"]["pending"], 1);
    assert_eq!(cx["billing"]["coverage_complete"], false);
    assert_eq!(cx["activity"]["price"]["monthly_usd"], 20.0);
    assert_eq!(cx["outcome_value"]["status"], "missing");
    assert_eq!(
        fs::metadata(state.join("usage.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Unknown --only provider exits 2.
    let bad_only = Command::new(bin)
        .args(["--once", "--only", "does-not-exist", "--state-dir"])
        .arg(&state)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(bad_only.status.code(), Some(2));

    // Held collector.lock causes --once to exit 0 without overwriting usage.json.
    let sentinel = br#"{"sentinel":true}"#;
    write_atomic(&state.join("usage.json"), sentinel).unwrap();
    let guard = lock_file(&state.join("collector.lock"), LockMode::Exclusive).unwrap();
    let locked = Command::new(bin)
        .args([
            "--once",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&state)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(locked.status.success());
    assert_eq!(fs::read(state.join("usage.json")).unwrap(), sentinel);
    drop(guard);

    // Symlink collector.lock is refused with exit 2.
    fs::remove_file(state.join("collector.lock")).unwrap();
    symlink(state.join("usage.json"), state.join("collector.lock")).unwrap();
    let sym_lock = Command::new(bin)
        .args([
            "--once",
            "--no-stats",
            "--no-offer-refresh",
            "--no-console-report",
            "--state-dir",
        ])
        .arg(&state)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(sym_lock.status.code(), Some(2));
}

#[test]
fn report_attach_end_to_end_verifies_and_rejects_tampered_economics() {
    let dir = TempDir::new().unwrap();
    let state = dir.path();
    let ev_dir = state.join("evidence");
    fs::create_dir(&ev_dir).unwrap();
    fs::set_permissions(&ev_dir, Permissions::from_mode(0o700)).unwrap();

    let ctx = json!({"period": "2026-09", "cohort": "fixes"});
    let mut t1 = json!({"id": "one", "status": "validated", "turns": 3, "reworked": true});
    let mut t2 = json!({"id": "two", "status": "failed", "turns": 1, "reworked": false});
    let mut ch = json!({"id": "bill", "recognized_usd": 10});
    for (entry, tag) in [(&mut t1, "one"), (&mut t2, "two"), (&mut ch, "bill")] {
        let raw = json!({"synthetic_evidence_for": tag}).to_string();
        let sha = sha256_hex(raw.as_bytes());
        write_atomic(&ev_dir.join(format!("{sha}.json")), raw.as_bytes()).unwrap();
        entry["evidence_sha256"] = json!(sha);
    }
    let outcomes = json!({"period": "2026-09", "cohort": "fixes", "provider": "codex",
        "coverage_complete": true, "population_task_ids": ["one", "two"], "tasks": [t1, t2]});
    let spend = json!({"period": "2026-09", "cohort": "fixes", "provider": "codex",
        "coverage_complete": true, "basis": "recognized_subscription_and_metered_usd", "charges": [ch]});
    let out_raw = outcomes.to_string();
    let out_sha = sha256_hex(out_raw.as_bytes());
    let sp_raw = spend.to_string();
    let sp_sha = sha256_hex(sp_raw.as_bytes());
    write_atomic(&ev_dir.join(format!("{out_sha}.json")), out_raw.as_bytes()).unwrap();
    write_atomic(&ev_dir.join(format!("{sp_sha}.json")), sp_raw.as_bytes()).unwrap();
    write_atomic(
        &state.join("economics.json"),
        json!({
            "context": {"period": "2026-09", "cohort": "fixes", "secret": "not-exported"},
            "providers": {"codex": {"outcomes_sha256": out_sha, "spend_sha256": sp_sha, "secret": "not-exported"}}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    let mut doc = json!({"providers": [{"provider": "codex"}]});
    let fetcher = HttpFetcher::new(1.0);
    report::attach(
        &mut doc,
        state,
        report::AttachOptions {
            refresh_offers: false,
            refresh_console: false,
        },
        now_oct(),
        &fetcher,
    );
    assert_eq!(doc["economics_context"], ctx);
    let e = &doc["providers"][0]["economics"];
    assert_eq!(e["validated_tasks"], 1);
    assert_eq!(e["failed_tasks"], 1);
    assert_eq!(e["reworked_tasks"], 1);
    assert_eq!(e["turns"], 4);
    assert_eq!(e["spend_usd"], 10.0);
    assert!(!doc.to_string().contains("not-exported"));

    // Tampered spend leaf sets economics to null.
    write_atomic(&ev_dir.join(format!("{sp_sha}.json")), b"{}").unwrap();
    report::attach(
        &mut doc,
        state,
        report::AttachOptions {
            refresh_offers: false,
            refresh_console: false,
        },
        now_oct(),
        &fetcher,
    );
    assert_eq!(doc["providers"][0]["economics"], Value::Null);
}
