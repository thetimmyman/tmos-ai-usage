use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tmos_ai_usage::agy_usage;
use tmos_ai_usage::collectors::{
    collect_claude_code_with_fetcher, load_extra_accounts, retry_after_s, BUILTIN_IDS,
};
use tmos_ai_usage::definitions::{
    load_definitions, parse_definition, resolve_credential, validate_definition,
};
use tmos_ai_usage::http_guard::{http_json, read_bounded, HttpError};
use tmos_ai_usage::parsers::{
    command_code_plan, parse_antigravity, parse_claude_code, parse_claude_local, parse_clinepass,
    parse_clinepass_limits, parse_codex, parse_command_code, parse_opencode,
};
use tmos_ai_usage::pi_activity;
use tmos_ai_usage::ranking::{
    attach_subscription_value, headroom_tone, rank_activity, rank_providers, tightest_headroom,
};
use tmos_ai_usage::schema::{
    document_totals, iso, parse_iso_str, read_json, scrub, window, window_for_duration,
};
use tmos_ai_usage::stats::{
    claude_contribution, cline_contribution, codex_contribution, codex_local_rate_limits,
    command_code_contribution, scan_claude_stats, scan_cline_stats, scan_codex_stats,
    scan_command_code_stats, scan_opencode_stats,
};

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../collector/fixtures")
}

fn load_fixture(rel: &str) -> Value {
    read_json(&fixtures_root().join(rel)).expect("fixture should exist and be valid JSON")
}

fn find_win<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    row.get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("name").and_then(|v| v.as_str()) == Some(name))
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 21, 20, 0, 0).unwrap()
}

// ------------------------------------------------------------------ 1. Built-in Parsers

#[test]
fn test_parse_opencode_fixture() {
    let now = fixed_now();
    let oc = parse_opencode(&load_fixture("usage/opencode-go.json"), Some(now));
    assert_eq!(oc["provider"], "opencode-go");
    assert_eq!(oc["status"], "ok");
    assert_eq!(oc["plan"], "OpenCode Go");
    assert_eq!(oc["windows"].as_array().unwrap().len(), 3);
    assert_eq!(find_win(&oc, "5h").unwrap()["used_pct"], 4.0);
    assert_eq!(find_win(&oc, "5h").unwrap()["remaining_pct"], 96.0);
    assert_eq!(find_win(&oc, "week").unwrap()["used_pct"], 12.0);
    assert_eq!(find_win(&oc, "month").unwrap()["used_pct"], 33.0);
    assert_eq!(find_win(&oc, "month").unwrap()["remaining_pct"], 67.0);
}

#[test]
fn test_parse_clinepass_limits_and_fallback() {
    let now = fixed_now();
    let lim = parse_clinepass_limits(&load_fixture("usage/clinepass-limits.json"), Some(now));
    assert_eq!(lim["status"], "ok");
    assert_eq!(find_win(&lim, "5h").unwrap()["resets_in_s"], 9000);
    assert_eq!(find_win(&lim, "week").unwrap()["remaining_pct"], 40.0);
    assert_eq!(find_win(&lim, "month").unwrap()["used_pct"], 85.0);

    let plan = load_fixture("usage/clinepass-plan.json");
    let usages = load_fixture("usage/clinepass-usages.json");
    let fb = parse_clinepass(&plan, &usages["items"], Some(now));
    assert_eq!(fb["status"], "estimate");
    assert_eq!(fb["plan"], "Cline Pass (Annual)");
    assert_eq!(find_win(&fb, "5h").unwrap()["used_pct"], 25.0);
    assert_eq!(find_win(&fb, "week").unwrap()["used_pct"], 10.0);
    assert_eq!(find_win(&fb, "month").unwrap()["used_pct"], 5.0);
}

#[test]
fn test_parse_command_code_fixture() {
    let now = fixed_now();
    let cc = parse_command_code(
        &load_fixture("usage/command-code-credits.json"),
        &load_fixture("usage/command-code-subscription.json"),
        Some(now),
    );
    assert_eq!(cc["status"], "ok");
    assert_eq!(cc["plan"], "GOAT");
    assert_eq!(find_win(&cc, "5h").unwrap()["used_pct"], 1.0);
    assert_eq!(find_win(&cc, "week").unwrap()["used_pct"], 28.0);
    assert_eq!(find_win(&cc, "month").unwrap()["used_pct"], 13.9);
    assert_eq!(cc["balance"]["remaining"], 60.3);
    assert_eq!(cc["balance"]["funded"], 70.0);
    assert_eq!(cc["balance"]["spent"], 9.7);
    assert_eq!(cc["balance"]["currency"], "USD");
    assert_eq!(cc["balance"]["estimated"], true);

    assert_eq!(
        command_code_plan(Some("individual_pro_v1_annual")),
        (Some("Pro".to_string()), Some(80.0))
    );
    assert_eq!(
        command_code_plan(Some("individual-pro-monthly")),
        (Some("Pro".to_string()), Some(30.0))
    );
}

#[test]
fn test_parse_claude_code_and_codex_and_antigravity() {
    let now = fixed_now();
    let claude = parse_claude_code(
        &load_fixture("usage/claude-code-usage.json"),
        Some("max".to_string()),
        Some(now),
        "claude-code",
    );
    assert_eq!(claude["status"], "ok");
    assert_eq!(claude["plan"], "max");
    assert_eq!(find_win(&claude, "5h").unwrap()["used_pct"], 23.0);
    assert_eq!(find_win(&claude, "5h").unwrap()["resets_in_s"], 9000);
    assert_eq!(find_win(&claude, "week").unwrap()["used_pct"], 95.0);

    let codex = parse_codex(&load_fixture("usage/codex-usage.json"), Some(now));
    assert_eq!(codex["status"], "ok");
    assert_eq!(codex["plan"], "plus");
    assert_eq!(find_win(&codex, "5h").unwrap()["used_pct"], 1.0);
    assert_eq!(find_win(&codex, "week").unwrap()["used_pct"], 100.0);

    let agy_payload = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-09-21T22:30:00Z"},
                            {"window": "weekly", "remaining_fraction": 0.5, "reset_time": "2026-09-28T00:00:00Z"}
                        ]
                    },
                    {
                        "name": "Claude / GPT",
                        "buckets": [
                            {"window": "5h", "remaining_fraction": 0.9, "reset_time": "2026-09-21T22:30:00Z"}
                        ]
                    }
                ]
            }
        }
    });
    let agy = parse_antigravity(&agy_payload, Some(now), "antigravity");
    assert_eq!(agy["status"], "ok");
    assert_eq!(agy["source"], "cli");
    assert_eq!(find_win(&agy, "5h").unwrap()["used_pct"], 25.0);
    assert_eq!(find_win(&agy, "week").unwrap()["used_pct"], 50.0);
    assert_eq!(agy["quota_groups"].as_array().unwrap().len(), 2);
}

#[test]
fn test_malformed_and_scrub_and_window_helpers() {
    let now = fixed_now();
    let mal = load_fixture("usage/malformed.json");
    assert_eq!(parse_opencode(&mal, Some(now))["status"], "unknown");
    assert_eq!(parse_clinepass_limits(&mal, Some(now))["status"], "unknown");
    assert_eq!(parse_clinepass(&mal, &mal, Some(now))["status"], "unknown");
    assert_eq!(parse_command_code(&mal, &mal, Some(now))["status"], "unknown");
    assert_eq!(
        parse_claude_code(&mal, None, Some(now), "claude-code")["status"],
        "unknown"
    );
    assert_eq!(parse_codex(&mal, Some(now))["status"], "unknown");
    assert_eq!(
        parse_antigravity(&mal, Some(now), "antigravity")["status"],
        "unknown"
    );

    let note = scrub("Authorization failed: sk-ant-oat01-abcdefghij1234567890klmnop\nnext line");
    assert!(!note.contains("abcdefghij"));
    assert!(note.contains("<redacted>"));
    assert!(!note.contains('\n'));

    assert_eq!(window_for_duration(&json!(18000)), Some("5h"));
    assert_eq!(window_for_duration(&json!(604800)), Some("week"));
    assert_eq!(window_for_duration(&json!(2592000)), Some("month"));
    assert_eq!(window_for_duration(&json!(60)), None);

    let w = window("5h", 120.5, Some(now - Duration::seconds(10)), now);
    assert_eq!(w.used_pct, 100.0);
    assert_eq!(w.remaining_pct, 0.0);
    assert_eq!(w.resets_in_s, Some(0));

    let local = parse_claude_local(
        &[
            json!({"timestamp": "2026-09-21T19:00:00Z", "tokens": 1200}),
            json!({"timestamp": "2026-09-21T10:00:00Z", "tokens": 99999}),
        ],
        Some(now),
        "claude-code",
    );
    assert_eq!(local["status"], "estimate");
    assert_eq!(local["source"], "local");
    assert!(local["note"].as_str().unwrap().contains("~1200 tokens"));
}

// ------------------------------------------------------------------ 2. Provider Definitions

#[test]
fn test_provider_definitions_valid_and_rejected() {
    let now = fixed_now();
    let (specs, errs) = load_definitions(Some(&[fixtures_root().join("providers.d")]), &BUILTIN_IDS);
    assert!(errs.is_empty(), "unexpected errors: {errs:?}");
    assert_eq!(specs.len(), 5);

    for spec in &specs {
        let resp = load_fixture(&format!("providers.responses/{}.json", spec.id));
        let parsed = parse_definition(spec, &resp, Some(now));
        assert_eq!(parsed["status"], "ok", "spec {} failed: {parsed}", spec.id);
        assert!(parsed["definition"].as_str().is_some());
        if spec.id == "acme" {
            assert_eq!(parsed["label"], "Acme AI");
            assert_eq!(parsed["balance"]["currency"], "USD");
            assert!(parsed["balance"]["funded"].is_number());
        }
        if spec.id == "orbital" {
            assert!(parsed["note"].as_str().unwrap().contains("week:rate_limited"));
        }
    }

    let (rej_specs, rej_errs) = load_definitions(
        Some(&[fixtures_root().join("providers.reject.d")]),
        &BUILTIN_IDS,
    );
    assert_eq!(rej_errs.len(), 4);
    assert!(rej_errs
        .iter()
        .any(|r| r["note"].as_str().unwrap().contains("inlines")));
    assert!(rej_errs
        .iter()
        .any(|r| r["note"].as_str().unwrap().contains("collision")));
    assert!(rej_errs
        .iter()
        .any(|r| r["note"].as_str().unwrap().contains("supported mappings")));
    assert!(rej_errs
        .iter()
        .any(|r| r["note"].as_str().unwrap().contains("not JSON")));

    let absent = rej_specs.iter().find(|s| s.id == "absent").unwrap();
    assert!(resolve_credential(&absent.credential).is_err());

    // Header deny list check
    let bad_hdr = json!({
        "definition_version": 1,
        "id": "hdrtest",
        "endpoint": {
            "url": "https://example.com/usage",
            "credential": {"kind": "none"},
            "headers": {"Authorization": "Bearer nope"}
        },
        "windows": [{"kind": "percent", "window": "5h", "path": "pct"}]
    });
    let err = validate_definition(&bad_hdr, "test.json").unwrap_err();
    assert!(err.contains("Authorization"));
}

// ------------------------------------------------------------------ 3. Local Transcript & SQLite Scanners

#[test]
fn test_transcript_scanners_and_caching() {
    let tmp = TempDir::new().unwrap();
    let scan_now = Utc.with_ymd_and_hms(2026, 9, 23, 0, 0, 0).unwrap();
    let tdir = fixtures_root().join("usage/transcripts");

    // Claude: first scan parses, second scan hits cache
    let c1 = scan_claude_stats(scan_now, Some(&tdir.join("claude")), tmp.path(), "claude-code");
    assert_eq!(c1["available"], true);
    assert!(c1["scan"]["files_scanned"].as_u64().unwrap() >= 2);
    assert_eq!(c1["scan"]["files_cached"].as_u64().unwrap(), 0);
    let c2 = scan_claude_stats(scan_now, Some(&tdir.join("claude")), tmp.path(), "claude-code");
    assert_eq!(c2["scan"]["files_scanned"].as_u64().unwrap(), 0);
    assert!(c2["scan"]["files_cached"].as_u64().unwrap() >= 2);
    assert_eq!(c1["totals"], c2["totals"]);
    assert_eq!(c1["models"], c2["models"]);

    // Verify claude message.id deduplication directly
    let claude_a = claude_contribution(&tdir.join("claude/session-a.jsonl"), scan_now);
    assert_eq!(claude_a.days.len(), 2);

    // Codex
    let codex_s = scan_codex_stats(scan_now, Some(&tdir.join("codex")), tmp.path());
    assert_eq!(codex_s["available"], true);
    let codex_c = codex_contribution(&tdir.join("codex/rollout-1.jsonl"), scan_now).unwrap();
    assert!(!codex_c.days.is_empty());
    let local_limits = codex_local_rate_limits(scan_now, Some(&tdir.join("codex")));
    assert!(!local_limits["windows"].as_array().unwrap().is_empty());

    // Command Code + checkpoints negative control
    let cc_s = scan_command_code_stats(scan_now, Some(&tdir.join("command-code")), tmp.path());
    assert_eq!(cc_s["available"], true);
    let cc_ckpt = command_code_contribution(
        &tdir.join("command-code/aaaa-bbbb.checkpoints.jsonl"),
        scan_now,
    );
    assert!(cc_ckpt.days.is_empty());

    // Cline + messages negative control
    let cline_s = scan_cline_stats(scan_now, Some(&tdir.join("clinepass")), tmp.path());
    assert_eq!(cline_s["available"], true);
    let cline_msg = cline_contribution(
        &tdir.join("clinepass/1790017816235_k9ukm.messages.json"),
        scan_now,
    );
    assert!(cline_msg.days.is_empty());
    assert_eq!(cline_s["totals"]["prompts"], 0);

    // Document totals
    let totals = document_totals(&[
        json!({"provider": "claude-code", "windows": [{"name": "5h"}], "stats": c1}),
        json!({"provider": "codex", "windows": [], "stats": codex_s}),
    ]);
    assert_eq!(totals["providers_reported"], 2);
    assert_eq!(totals["providers_with_limits"], 1);
    assert_eq!(totals["providers_with_stats"], 2);
}

#[test]
fn test_opencode_sqlite_v1_and_v2_and_cache() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("opencode.db");
    let now = Utc.with_ymd_and_hms(2026, 9, 22, 12, 0, 0).unwrap();
    let ts_ms = (now - Duration::hours(2)).timestamp_millis();

    // Create a synthetic OpenCode SQLite DB with both v1 (message) and v2 (session_message) tables
    let py = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import sqlite3, json, sys
db, ts = sys.argv[1], int(sys.argv[2])
con = sqlite3.connect(db)
con.execute("CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT)")
con.execute("CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)")
# v2 prompt + opencode-go reply
con.execute("INSERT INTO session_message VALUES ('m1','s1',1,?,'user',?)", (ts, json.dumps({"role":"user"})))
con.execute("INSERT INTO session_message VALUES ('m2','s1',2,?,'assistant',?)", (ts+1000, json.dumps({
    "role":"assistant","model":{"id":"kimi-k2","providerID":"opencode-go"},
    "tokens":{"input":100,"output":50,"reasoning":25,"cache":{"read":10,"write":5},"total":190}
})))
# v1 migrated duplicate (should NOT double count)
con.execute("INSERT INTO message VALUES ('m2','s1',?,?)", (ts+1000, json.dumps({
    "role":"assistant","modelID":"kimi-k2","providerID":"opencode-go",
    "tokens":{"input":100,"output":50,"total":150}
})))
# v1-only non-opencode-go reply (should be ignored)
con.execute("INSERT INTO message VALUES ('m3','s2',?,?)", (ts+2000, json.dumps({
    "role":"assistant","modelID":"local-qwen","providerID":"ollama",
    "tokens":{"input":9999,"output":9999,"total":19998}
})))
con.commit()
con.close()
"#,
        )
        .arg(&db_path)
        .arg(ts_ms.to_string())
        .status()
        .expect("python3 should build test sqlite db");
    assert!(py.success());

    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let s1 = scan_opencode_stats(now, Some(&db_path), &state);
    assert_eq!(s1["available"], true);
    assert_eq!(s1["totals"]["tokens"], 190);
    assert_eq!(s1["totals"]["prompts"], 1);
    assert_eq!(s1["models"][0]["id"], "kimi-k2");
    assert_eq!(s1["models"][0]["output_tokens"], 75); // output 50 + reasoning 25
    assert_eq!(s1["scan"]["files_scanned"], 1);
    assert_eq!(s1["scan"]["files_cached"], 0);

    // Second scan should hit cache
    let s2 = scan_opencode_stats(now, Some(&db_path), &state);
    assert_eq!(s2["scan"]["files_scanned"], 0);
    assert_eq!(s2["scan"]["files_cached"], 1);
    assert_eq!(s2["totals"]["tokens"], 190);

    let run = Command::new(env!("CARGO_BIN_EXE_usage-stats"))
        .env("HOME", tmp.path())
        .env("OPENCODE_DB", &db_path)
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .args(["opencode-go", &now.to_rfc3339()])
        .arg(&state)
        .output()
        .unwrap();
    assert!(run.status.success());
    let native: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(native["totals"], s2["totals"]);
    assert_eq!(native["scan"]["files_cached"], 1);
}

#[test]
fn test_antigravity_dual_export_transcript_merge() {
    let tmp = TempDir::new().unwrap();
    let brain = tmp.path().join("brain");
    let logs = brain.join("conv-1/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 9, 22, 12, 0, 0).unwrap();
    let t1 = iso(now - Duration::hours(3));
    let t2 = iso(now - Duration::hours(2));
    let t3 = iso(now - Duration::hours(1));

    // transcript_full.jsonl has steps 0 and 1; transcript.jsonl has steps 1 and 2
    fs::write(
        logs.join("transcript_full.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"step_index": 0, "status": "DONE", "type": "USER_INPUT", "source": "USER_EXPLICIT", "created_at": t1}),
            json!({"step_index": 1, "status": "DONE", "type": "PLANNER_RESPONSE", "source": "MODEL", "created_at": t2, "input_tokens": 100, "output_tokens": 40})
        ),
    )
    .unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"step_index": 1, "status": "DONE", "type": "PLANNER_RESPONSE", "source": "MODEL", "created_at": t2, "input_tokens": 100, "output_tokens": 40}),
            json!({"step_index": 2, "status": "DONE", "type": "PLANNER_RESPONSE", "source": "MODEL", "created_at": t3, "input_tokens": 200, "output_tokens": 60})
        ),
    )
    .unwrap();

    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let stats = agy_usage::scan_stats(now, Some(&brain), &state);
    assert_eq!(stats["available"], true);
    assert_eq!(stats["totals"]["prompts"], 1);
    assert_eq!(stats["totals"]["tokens"], 400); // 140 + 260, step 1 counted ONCE
    assert_eq!(stats["totals"]["sessions"], 1);
}

#[test]
fn test_pi_activity_lineage_dedup() {
    let tmp = TempDir::new().unwrap();
    let now = Utc.with_ymd_and_hms(2026, 9, 22, 12, 0, 0).unwrap();
    let t1 = iso(now - Duration::hours(2));
    let t2 = iso(now - Duration::hours(1));

    let parent = tmp.path().join("parent.jsonl");
    let child = tmp.path().join("child.jsonl");
    fs::write(
        &parent,
        format!(
            "{}\n{}\n{}\n",
            json!({"type": "session", "id": "sess-parent"}),
            json!({"type": "message", "id": "e1", "timestamp": t1, "message": {"role": "user"}}),
            json!({"type": "message", "id": "e2", "timestamp": t1, "message": {"role": "assistant", "provider": "commandcode"}}),
        ),
    )
    .unwrap();
    fs::write(
        &child,
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"type": "session", "id": "sess-child", "parentSession": parent.to_string_lossy()}),
            json!({"type": "message", "id": "e1", "timestamp": t1, "message": {"role": "user"}}),
            json!({"type": "message", "id": "e2", "timestamp": t1, "message": {"role": "assistant", "provider": "commandcode"}}),
            json!({"type": "message", "id": "e3", "timestamp": t2, "message": {"role": "user"}}),
            json!({"type": "message", "id": "e4", "timestamp": t2, "message": {"role": "assistant", "provider": "commandcode"}}),
        ),
    )
    .unwrap();

    let counts = pi_activity::scan(Some(tmp.path()), Some(now));
    let cc = counts.get("command-code").expect("command-code turns");
    assert_eq!(cc.turns, 2); // e1 counted once in parent, e3 counted in child
    assert_eq!(cc.sessions, 2);
}

// ------------------------------------------------------------------ 4. Claude Rate-Limit Gate

#[test]
fn test_claude_gate_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let creds_path = tmp.path().join("creds.json");
    let cfg_path = tmp.path().join("claude.json");
    let t0 = Utc.with_ymd_and_hms(2026, 9, 21, 20, 0, 0).unwrap();

    fs::write(
        &creds_path,
        json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat01-supersecret-token-value-11111",
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x",
                "expiresAt": (t0 + Duration::hours(2)).timestamp_millis()
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &cfg_path,
        json!({"oauthAccount": {"accountUuid": "acct-uuid-secret-9999"}}).to_string(),
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let ok_fetcher = move |_url: &str, _tok: &str, _hdrs: &HashMap<String, String>| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        Ok(json!({
            "five_hour": {"utilization": 23.0, "resets_at": "2026-09-21T22:30:00Z"},
            "seven_day": {"utilization": 40.0, "resets_at": "2026-09-24T18:00:00Z"}
        }))
    };

    // 1. First read calls API and caches
    let r1 = collect_claude_code_with_fetcher(
        t0,
        &state,
        Some(&creds_path),
        Some(&cfg_path),
        Some(&ok_fetcher),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r1["status"], "ok");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Gate file must NOT contain raw token or account UUID
    let gate_text = fs::read_to_string(state.join("claude-usage-gate.json")).unwrap();
    assert!(!gate_text.contains("supersecret-token"));
    assert!(!gate_text.contains("acct-uuid-secret"));

    // 2. Second read within 600s reuses cache without calling API
    let r2 = collect_claude_code_with_fetcher(
        t0 + Duration::seconds(120),
        &state,
        Some(&creds_path),
        Some(&cfg_path),
        Some(&ok_fetcher),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r2["status"], "ok");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. After 600s, a 429 sets not_before and serves last_ok as stale
    let calls_429 = calls.clone();
    let fetcher_429 = move |_url: &str, _tok: &str, _hdrs: &HashMap<String, String>| {
        calls_429.fetch_add(1, Ordering::SeqCst);
        Err(HttpError::HttpStatus {
            code: 429,
            retry_after: Some("1800".to_string()),
        })
    };
    let r3 = collect_claude_code_with_fetcher(
        t0 + Duration::seconds(700),
        &state,
        Some(&creds_path),
        Some(&cfg_path),
        Some(&fetcher_429),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r3["status"], "stale");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 4. While rate-limited, no call is made
    let r4 = collect_claude_code_with_fetcher(
        t0 + Duration::seconds(800),
        &state,
        Some(&creds_path),
        Some(&cfg_path),
        Some(&fetcher_429),
        "claude-code",
        None,
        None,
    );
    assert_eq!(r4["status"], "stale");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Retry-After helper clamping
    assert_eq!(retry_after_s(Some("10"), t0), 60);
    assert_eq!(retry_after_s(Some("1200"), t0), 1200);
    assert_eq!(retry_after_s(None, t0), 900);
}

// ------------------------------------------------------------------ 5. HTTP Guard

#[test]
fn test_http_guard_refuses_redirects_and_oversize_and_non_http() {
    // Non-http scheme refused
    assert!(matches!(
        http_json("file:///etc/passwd", None, None, Some(1.0)),
        Err(HttpError::InvalidScheme(_))
    ));

    // Local TCP server returning 302 redirect
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let err = http_json(&format!("http://{addr}/usage"), Some("tok"), None, Some(2.0)).unwrap_err();
    assert!(matches!(err, HttpError::HttpStatus { code: 302, .. }));
    let _ = handle.join();

    // Local TCP server returning oversize body
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let handle2 = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener2.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = vec![b'a'; 200];
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    let err2 = read_bounded(&format!("http://{addr2}/big"), &HashMap::new(), 2.0, 50).unwrap_err();
    assert!(matches!(err2, HttpError::ResponseTooLarge(_)));
    let _ = handle2.join();
}

// ------------------------------------------------------------------ 6. Ranking & Value Parity

#[test]
fn test_ranking_validated_and_activity_and_headroom() {
    let sha = "a".repeat(64);
    let ctx = json!({"period": "2026-09", "cohort": "coding"});
    let providers = vec![
        json!({
            "id": "claude-code", "name": "Claude Code",
            "economics": {
                "period": "2026-09", "cohort": "coding",
                "coverage_complete": true, "evidence_verified": true,
                "outcomes_sha256": sha, "spend_sha256": sha,
                "spend_basis": "recognized_subscription_and_metered_usd",
                "spend_usd": 100.0, "validated_tasks": 50
            }
        }),
        json!({
            "id": "codex", "name": "Codex",
            "economics": {
                "period": "2026-09", "cohort": "coding",
                "coverage_complete": true, "evidence_verified": true,
                "outcomes_sha256": sha, "spend_sha256": sha,
                "spend_basis": "recognized_subscription_and_metered_usd",
                "spend_usd": 20.0, "validated_tasks": 40
            }
        }),
        json!({
            "id": "opencode-go", "name": "OpenCode Go",
            "economics": null
        }),
    ];
    let ranked = rank_providers(&providers, Some(&ctx));
    assert_eq!(ranked[0].id, "codex");
    assert_eq!(ranked[0].value_label, "#1");
    assert_eq!(ranked[0].tasks_per_dollar, Some(2.0));
    assert_eq!(ranked[1].id, "claude-code");
    assert_eq!(ranked[1].value_label, "#2");
    assert_eq!(ranked[1].tasks_per_dollar, Some(0.5));
    assert_eq!(ranked[2].id, "opencode-go");
    assert_eq!(ranked[2].value_label, "Unranked");

    // Activity ranking
    let act_providers = vec![
        json!({"id": "a", "name": "Alpha", "activity": {"observed_turns": 100, "window_days": 30, "price": {"monthly_usd": 10.0}}}),
        json!({"id": "b", "name": "Beta", "activity": {"observed_turns": 50, "window_days": 30, "price": {"monthly_usd": 0.0}}}),
        json!({"id": "c", "name": "Gamma", "activity": {"observed_turns": 20, "window_days": 30}}),
    ];
    let ar = rank_activity(&act_providers);
    assert_eq!(ar[0].id, "a");
    assert_eq!(ar[0].value_label, "#1*");
    assert_eq!(ar[1].id, "b");
    assert_eq!(ar[1].value_label, "Free*");
    assert_eq!(ar[2].id, "c");
    assert_eq!(ar[2].value_label, "Set price");

    // Headroom & tone
    let tight = tightest_headroom(&[
        json!({"provider": "claude-code", "windows": [{"name": "5h", "remaining_pct": 42.0}]}),
        json!({"provider": "codex", "windows": [{"name": "week", "remaining_pct": 12.0}]}),
    ]);
    assert_eq!(
        tight,
        Some(("codex".to_string(), "week".to_string(), 12.0))
    );
    assert_eq!(headroom_tone(12.0, 35.0, 15.0), "urgent");
    assert_eq!(headroom_tone(25.0, 35.0, 15.0), "warn");
    assert_eq!(headroom_tone(80.0, 35.0, 15.0), "ok");
    assert_eq!(headroom_tone(-1.0, 35.0, 15.0), "muted");

    // attach_subscription_value
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("subscriptions.json"),
        json!({"claude-code": {"amount_usd": 100, "cycle": "month", "source_kind": "user"}})
            .to_string(),
    )
    .unwrap();
    let mut doc = json!({
        "providers": [
            {
                "provider": "claude-code",
                "stats": {
                    "available": true,
                    "source": "~/.claude/projects",
                    "coverage_days": 30,
                    "totals": {"prompts": 40, "sessions": 3, "first_date": "2026-09-01", "last_date": "2026-09-21"},
                    "scan": {}
                }
            }
        ]
    });
    attach_subscription_value(&mut doc, tmp.path(), Some(fixed_now()));
    assert_eq!(doc["comparison_mode"], "activity");
    assert_eq!(doc["providers"][0]["activity"]["price"]["monthly_usd"], 100.0);
    assert_eq!(doc["providers"][0]["activity"]["observed_turns"], 40);
}

// ------------------------------------------------------------------ 7. Extra Accounts & CLI E2E

#[test]
fn test_extra_accounts_loader() {
    let tmp = TempDir::new().unwrap();
    let acct_file = tmp.path().join("accounts.json");
    fs::write(
        &acct_file,
        json!({
            "accounts": [
                {"id": "claude-work", "type": "claude-code", "name": "Claude Work", "config_dir": "/tmp/cw"},
                {"id": "claude-code", "type": "claude-code", "name": "Collision", "config_dir": "/tmp/cc"},
                {"id": "agy-alt", "type": "antigravity", "name": "Agy Alt", "binary": "/usr/bin/agy"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let accts = load_extra_accounts(Some(&acct_file));
    assert_eq!(accts.len(), 2);
    assert_eq!(accts[0].id, "claude-work");
    assert_eq!(accts[1].id, "agy-alt");
}

#[test]
fn test_cli_degraded_e2e_and_list_and_probe() {
    let bin = env!("CARGO_BIN_EXE_tmos-ai-usage");
    let tmp = TempDir::new().unwrap();
    let fix_defs = format!(
        "{}:{}",
        fixtures_root().join("providers.d").display(),
        fixtures_root().join("providers.reject.d").display()
    );
    let dead = "http://127.0.0.1:9";

    // Degraded --once run (matches scripts/check.sh)
    let out = Command::new(bin)
        .args(["--once", "--no-offer-refresh", "--no-console-report"])
        .env("TMOS_USAGE_STATE_DIR", tmp.path())
        .env("HOME", tmp.path())
        .env("TMOS_AGY_BIN", tmp.path().join("missing-agy"))
        .env("OPENCODE_GO_BASE", dead)
        .env("CLINE_API_BASE", dead)
        .env("COMMAND_CODE_API_BASE", dead)
        .env("CLAUDE_API_BASE", dead)
        .env("CODEX_BACKEND_BASE", dead)
        .env("TMOS_USAGE_PROVIDERS_DIR", &fix_defs)
        .output()
        .expect("run tmos-ai-usage --once");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let doc: Value = read_json(&tmp.path().join("usage.json")).expect("usage.json written");
    assert_eq!(doc["schema_version"], 3);
    let rows = doc["providers"].as_array().unwrap();
    for builtin in BUILTIN_IDS {
        assert!(
            rows.iter().any(|r| r["provider"] == builtin),
            "missing builtin {builtin}"
        );
    }
    assert!(rows.iter().all(|r| r["status"] != "ok"));
    assert!(rows.iter().all(|r| !r["note"].as_str().unwrap_or("").is_empty()));
    assert!(rows.iter().all(|r| r.get("stats").is_some()));
    assert!(rows
        .iter()
        .any(|r| r["provider"].as_str().unwrap_or("").starts_with("definition:")));

    // --list-providers
    let list_out = Command::new(bin)
        .args(["--list-providers", "--json"])
        .env("TMOS_USAGE_PROVIDERS_DIR", &fix_defs)
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_doc: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert!(list_doc["providers"].as_array().unwrap().len() >= 11);

    // --probe refused -> exit 0
    let probe_refused = Command::new(bin)
        .args(["--probe", "refused"])
        .env("TMOS_USAGE_PROVIDERS_DIR", &fix_defs)
        .output()
        .unwrap();
    assert_eq!(probe_refused.status.code(), Some(0));

    // --probe nobody -> exit 2
    let probe_nobody = Command::new(bin)
        .args(["--probe", "nobody"])
        .env("TMOS_USAGE_PROVIDERS_DIR", &fix_defs)
        .output()
        .unwrap();
    assert_eq!(probe_nobody.status.code(), Some(2));
}

// ------------------------------------------------------------------ 8. Direct Python vs Rust Parity

#[test]
fn test_direct_python_vs_rust_parser_parity() {
    let collector_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../collector");
    let py_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys
from datetime import datetime, timezone
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import usage_collector as uc
now = datetime(2026, 9, 21, 20, 0, 0, tzinfo=timezone.utc)
fix = Path(sys.argv[2]) / "usage"
res = {
    "opencode": uc.parse_opencode(json.loads((fix / "opencode-go.json").read_text()), now),
    "clinepass_limits": uc.parse_clinepass_limits(json.loads((fix / "clinepass-limits.json").read_text()), now),
    "clinepass_fallback": uc.parse_clinepass(
        json.loads((fix / "clinepass-plan.json").read_text()),
        json.loads((fix / "clinepass-usages.json").read_text())["items"],
        now,
    ),
    "command_code": uc.parse_command_code(
        json.loads((fix / "command-code-credits.json").read_text()),
        json.loads((fix / "command-code-subscription.json").read_text()),
        now,
    ),
    "claude_code": uc.parse_claude_code(json.loads((fix / "claude-code-usage.json").read_text()), "max", now),
    "codex": uc.parse_codex(json.loads((fix / "codex-usage.json").read_text()), now),
}
print(json.dumps(res))
"#,
        )
        .arg(&collector_dir)
        .arg(fixtures_root())
        .output()
        .expect("python3 parity runner");
    assert!(py_out.status.success(), "stderr: {}", String::from_utf8_lossy(&py_out.stderr));
    let py: Value = serde_json::from_slice(&py_out.stdout).unwrap();

    let now = parse_iso_str("2026-09-21T20:00:00Z").unwrap();
    let rust = json!({
        "opencode": parse_opencode(&load_fixture("usage/opencode-go.json"), Some(now)),
        "clinepass_limits": parse_clinepass_limits(&load_fixture("usage/clinepass-limits.json"), Some(now)),
        "clinepass_fallback": parse_clinepass(
            &load_fixture("usage/clinepass-plan.json"),
            &load_fixture("usage/clinepass-usages.json")["items"],
            Some(now),
        ),
        "command_code": parse_command_code(
            &load_fixture("usage/command-code-credits.json"),
            &load_fixture("usage/command-code-subscription.json"),
            Some(now),
        ),
        "claude_code": parse_claude_code(&load_fixture("usage/claude-code-usage.json"), Some("max".to_string()), Some(now), "claude-code"),
        "codex": parse_codex(&load_fixture("usage/codex-usage.json"), Some(now)),
    });

    for key in [
        "opencode",
        "clinepass_limits",
        "clinepass_fallback",
        "command_code",
        "claude_code",
        "codex",
    ] {
        assert_eq!(
            rust[key], py[key],
            "Python vs Rust parity mismatch for {key}:\nRust: {}\nPy:   {}",
            rust[key], py[key]
        );
    }
}

#[test]
fn test_direct_python_vs_rust_definitions_and_transcripts_parity() {
    let collector_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../collector");
    let py_tmp = TempDir::new().unwrap();
    let py_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys
from datetime import datetime, timezone
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import usage_collector as uc
now = datetime(2026, 9, 21, 20, 0, 0, tzinfo=timezone.utc)
scan_now = datetime(2026, 9, 23, 0, 0, 0, tzinfo=timezone.utc)
fix = Path(sys.argv[2])
state = Path(sys.argv[3])
specs, _ = uc.load_definitions([fix / "providers.d"])
defs = {}
for spec in specs:
    resp = json.loads((fix / "providers.responses" / f"{spec['id']}.json").read_text())
    defs[spec["id"]] = uc.parse_definition(spec, resp, now)
tdir = fix / "usage" / "transcripts"
scans = {
    "claude": uc.scan_claude_stats(scan_now, tdir / "claude", state),
    "codex": uc.scan_codex_stats(scan_now, tdir / "codex", state),
    "command_code": uc.scan_command_code_stats(scan_now, tdir / "command-code", state),
    "cline": uc.scan_cline_stats(scan_now, tdir / "clinepass", state),
}
print(json.dumps({"defs": defs, "scans": scans}))
"#,
        )
        .arg(&collector_dir)
        .arg(fixtures_root())
        .arg(py_tmp.path())
        .output()
        .expect("python3 definitions/transcripts parity runner");
    assert!(
        py_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&py_out.stderr)
    );
    let py: Value = serde_json::from_slice(&py_out.stdout).unwrap();

    // 1. Definitions parity
    let now = fixed_now();
    let (specs, _) = load_definitions(Some(&[fixtures_root().join("providers.d")]), &BUILTIN_IDS);
    for spec in &specs {
        let resp = load_fixture(&format!("providers.responses/{}.json", spec.id));
        let rust_def = parse_definition(spec, &resp, Some(now));
        assert_eq!(
            rust_def, py["defs"][&spec.id],
            "definition parity mismatch for {}",
            spec.id
        );
    }

    // 2. Transcript scans parity (totals, daily, recent_days, today, models)
    let rust_tmp = TempDir::new().unwrap();
    let scan_now = Utc.with_ymd_and_hms(2026, 9, 23, 0, 0, 0).unwrap();
    let tdir = fixtures_root().join("usage/transcripts");
    let rust_scans = json!({
        "claude": scan_claude_stats(scan_now, Some(&tdir.join("claude")), rust_tmp.path(), "claude-code"),
        "codex": scan_codex_stats(scan_now, Some(&tdir.join("codex")), rust_tmp.path()),
        "command_code": scan_command_code_stats(scan_now, Some(&tdir.join("command-code")), rust_tmp.path()),
        "cline": scan_cline_stats(scan_now, Some(&tdir.join("clinepass")), rust_tmp.path()),
    });
    for key in ["claude", "codex", "command_code", "cline"] {
        for field in ["available", "coverage_days", "daily", "recent_days", "today", "totals", "models"] {
            assert_eq!(
                rust_scans[key][field], py["scans"][key][field],
                "transcript scan parity mismatch for {key}.{field}:\nRust: {}\nPy:   {}",
                rust_scans[key][field], py["scans"][key][field]
            );
        }
    }
}
