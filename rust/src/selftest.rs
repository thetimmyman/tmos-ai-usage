use crate::definitions::{load_definitions, parse_definition, resolve_credential};
use crate::parsers::{
    parse_claude_code, parse_clinepass, parse_clinepass_limits, parse_codex, parse_command_code,
    parse_opencode,
};
use crate::schema::{find_plugin_asset, read_json, scrub};
use crate::stats::{
    claude_contribution, cline_contribution, codex_contribution, codex_local_rate_limits,
    command_code_contribution, scan_claude_stats, scan_cline_stats, scan_codex_stats,
    scan_command_code_stats, stats_for,
};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, SystemTime, UNIX_EPOCH};

fn find_fixtures_dir() -> Option<PathBuf> {
    find_plugin_asset("collector/fixtures").filter(|p| p.is_dir())
}

fn load_fixture(path: &Path) -> Option<Value> {
    read_json(path)
}

fn stage_dir_with_mtime(src: &Path, dst: &Path, stamp: DateTime<Utc>) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    let target_time: SystemTime =
        UNIX_EPOCH + StdDuration::from_secs(stamp.timestamp().max(0) as u64);
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        if sp.is_dir() {
            stage_dir_with_mtime(&sp, &dp, stamp)?;
        } else if sp.is_file() {
            fs::copy(&sp, &dp)?;
            let _ = fs::File::open(&dp).and_then(|f| f.set_modified(target_time));
        }
    }
    Ok(())
}

fn find_window<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    row.get("windows")?
        .as_array()?
        .iter()
        .find(|w| w.get("name").and_then(|v| v.as_str()) == Some(name))
}

/// Offline fixture selftest.
pub fn run_selftest() -> i32 {
    let Some(fixtures_root) = find_fixtures_dir() else {
        eprintln!("FAIL   could not locate collector/fixtures directory");
        return 1;
    };
    let usage_dir = fixtures_root.join("usage");
    let Some(now) = Utc.with_ymd_and_hms(2026, 9, 21, 20, 0, 0).single() else {
        eprintln!("FAIL   invalid fixed selftest timestamp");
        return 1;
    };
    let failures = std::cell::Cell::new(0);

    let check = |label: &str, ok: bool| {
        if ok {
            println!("PASS   {label}");
        } else {
            println!("FAIL   {label}");
            failures.set(failures.get() + 1);
        }
    };

    let req_fixture = |path: &Path| -> Value {
        match load_fixture(path) {
            Some(v) => v,
            None => {
                println!("FAIL   missing or invalid fixture {}", path.display());
                failures.set(failures.get() + 1);
                json!({})
            }
        }
    };

    // 1. opencode-go
    let oc = parse_opencode(&req_fixture(&usage_dir.join("opencode-go.json")), Some(now));
    check(
        "opencode-go: ok with 5h/week/month",
        oc.get("status").and_then(|v| v.as_str()) == Some("ok")
            && oc
                .get("windows")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                == Some(3),
    );
    check(
        "opencode-go: month 33% used -> 67% left",
        find_window(&oc, "month")
            .and_then(|w| w.get("remaining_pct"))
            .and_then(|v| v.as_f64())
            == Some(67.0),
    );

    // 2. clinepass limits
    let cl_lim = parse_clinepass_limits(
        &req_fixture(&usage_dir.join("clinepass-limits.json")),
        Some(now),
    );
    check(
        "clinepass: usage-limits meter is reported as ok, not an estimate",
        cl_lim.get("status").and_then(|v| v.as_str()) == Some("ok"),
    );
    check(
        "clinepass: percentUsed mapped to used/remaining",
        find_window(&cl_lim, "week")
            .and_then(|w| w.get("remaining_pct"))
            .and_then(|v| v.as_f64())
            == Some(40.0),
    );
    check(
        "clinepass: resets_in_s derived from resetsAt",
        find_window(&cl_lim, "5h")
            .and_then(|w| w.get("resets_in_s"))
            .and_then(|v| v.as_i64())
            == Some(9000),
    );

    // 3. clinepass fallback
    let cp_plan = req_fixture(&usage_dir.join("clinepass-plan.json"));
    let cp_usages = req_fixture(&usage_dir.join("clinepass-usages.json"));
    let cp_items = cp_usages.get("items").cloned().unwrap_or_else(|| json!([]));
    let cp = parse_clinepass(&cp_plan, &cp_items, Some(now));
    check(
        "clinepass fallback: derived windows are reported as an estimate, never as ok",
        cp.get("status").and_then(|v| v.as_str()) == Some("estimate"),
    );
    check(
        "clinepass fallback: 5h = 250/1000 of cap = 25%",
        find_window(&cp, "5h")
            .and_then(|w| w.get("used_pct"))
            .and_then(|v| v.as_f64())
            == Some(25.0),
    );

    // 4. command-code
    let cc = parse_command_code(
        &req_fixture(&usage_dir.join("command-code-credits.json")),
        &req_fixture(&usage_dir.join("command-code-subscription.json")),
        Some(now),
    );
    check(
        "command-code: plan resolved from planId prefix",
        cc.get("plan").and_then(|v| v.as_str()) == Some("GOAT"),
    );
    check(
        "command-code: weekly 28% from used/cap",
        find_window(&cc, "week")
            .and_then(|w| w.get("used_pct"))
            .and_then(|v| v.as_f64())
            == Some(28.0),
    );
    check(
        "command-code: month from credit pool (70 - 60.3)/70",
        find_window(&cc, "month")
            .and_then(|w| w.get("used_pct"))
            .and_then(|v| v.as_f64())
            == Some(13.9),
    );

    // 5. claude-code
    let claude = parse_claude_code(
        &req_fixture(&usage_dir.join("claude-code-usage.json")),
        Some("max".to_string()),
        Some(now),
        "claude-code",
    );
    check(
        "claude-code: five_hour + seven_day",
        claude.get("status").and_then(|v| v.as_str()) == Some("ok")
            && find_window(&claude, "5h")
                .and_then(|w| w.get("used_pct"))
                .and_then(|v| v.as_f64())
                == Some(23.0)
            && find_window(&claude, "week")
                .and_then(|w| w.get("used_pct"))
                .and_then(|v| v.as_f64())
                == Some(95.0),
    );
    check(
        "claude-code: resets_in_s derived from resets_at",
        find_window(&claude, "5h")
            .and_then(|w| w.get("resets_in_s"))
            .and_then(|v| v.as_i64())
            == Some(9000),
    );

    // 6. codex
    let codex = parse_codex(&req_fixture(&usage_dir.join("codex-usage.json")), Some(now));
    check(
        "codex: window names from limit_window_seconds",
        find_window(&codex, "5h").is_some() && find_window(&codex, "week").is_some(),
    );
    check(
        "codex: plan_type surfaced",
        codex.get("plan").and_then(|v| v.as_str()) == Some("plus"),
    );

    // 7. malformed negative controls
    let mal = req_fixture(&usage_dir.join("malformed.json"));
    check(
        "negative control: malformed opencode-go -> unknown, no exception",
        parse_opencode(&mal, Some(now))
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );
    check(
        "negative control: malformed clinepass-limits -> unknown, no exception",
        parse_clinepass_limits(&mal, Some(now))
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );
    check(
        "negative control: malformed clinepass -> unknown, no exception",
        parse_clinepass(&mal, &mal, Some(now))
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );
    check(
        "negative control: malformed command-code -> unknown, no exception",
        parse_command_code(&mal, &mal, Some(now))
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );
    check(
        "negative control: malformed claude-code -> unknown, no exception",
        parse_claude_code(&mal, None, Some(now), "claude-code")
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );
    check(
        "negative control: malformed codex -> unknown, no exception",
        parse_codex(&mal, Some(now))
            .get("status")
            .and_then(|v| v.as_str())
            == Some("unknown"),
    );

    // 8. token scrub negative control
    let scrubbed = scrub("failed with token sk-ant-oat01-1234567890abcdef1234567890");
    check(
        "negative control: key-shaped text is scrubbed out of a note",
        !scrubbed.contains("1234567890") && scrubbed.contains("<redacted>"),
    );

    // 9. transcript fixtures (staged to temp dir with fixed mtime so checkout age never invalidates them)
    let transcripts_dir = usage_dir.join("transcripts");
    match tempfile::tempdir() {
        Err(_) => {
            check("transcript selftest tempdir creation", false);
        }
        Ok(tmp) => {
            let Some(scan_now) = Utc.with_ymd_and_hms(2026, 9, 23, 12, 0, 0).single() else {
                eprintln!("FAIL   invalid fixed transcript timestamp");
                return 1;
            };
            let staged_root = tmp.path().join("staged");
            let state_root = tmp.path().join("state");
            let staged_ok = stage_dir_with_mtime(&transcripts_dir, &staged_root, now).is_ok()
                && fs::create_dir_all(&state_root).is_ok();
            check("transcript fixtures staged with fixed mtime", staged_ok);

            let claude_c = claude_contribution(&staged_root.join("claude/session-a.jsonl"), now);
            let claude_toks: i64 = claude_c.days.values().map(|d| d.tokens).sum();
            let claude_prompts: i64 = claude_c.days.values().map(|d| d.prompts).sum();
            check(
                "claude transcript: message.id deduplicated (1365 tokens, 2 prompts)",
                claude_toks == 1365 && claude_prompts == 2,
            );
            let claude_stats = scan_claude_stats(
                scan_now,
                Some(&staged_root.join("claude")),
                &state_root,
                "claude-code",
            );
            check(
                "claude scan: end-to-end history, models ranked by size",
                claude_stats.get("available").and_then(|v| v.as_bool()) == Some(true)
                    && claude_stats
                        .get("models")
                        .and_then(|v| v.as_array())
                        .is_some_and(|m| !m.is_empty()),
            );

            let codex_c = codex_contribution(&staged_root.join("codex/rollout-1.jsonl"), now);
            let codex_toks: i64 = codex_c
                .as_ref()
                .map(|c| c.days.values().map(|d| d.tokens).sum())
                .unwrap_or(-1);
            check(
                "codex transcript: per-turn deltas summed (920 tokens)",
                codex_toks == 920,
            );
            let codex_stats =
                scan_codex_stats(scan_now, Some(&staged_root.join("codex")), &state_root);
            check(
                "codex scan: end-to-end history from rollout fixtures",
                codex_stats.get("available").and_then(|v| v.as_bool()) == Some(true)
                    && codex_stats
                        .get("totals")
                        .and_then(|t| t.get("tokens"))
                        .and_then(|v| v.as_i64())
                        == Some(920),
            );
            let local_limits = codex_local_rate_limits(scan_now, Some(&staged_root.join("codex")));
            check(
                "codex local rate limits: reads windows from rollout fixtures",
                local_limits
                    .get("windows")
                    .and_then(|v| v.as_array())
                    .is_some_and(|w| !w.is_empty()),
            );
            let empty_codex_dir = tmp.path().join("codex-empty-only");
            let empty_rollout = staged_root.join("codex/rollout-empty.jsonl");
            let empty_rollout_ok = empty_rollout.is_file()
                && fs::create_dir_all(&empty_codex_dir).is_ok()
                && fs::copy(&empty_rollout, empty_codex_dir.join("rollout-empty.jsonl")).is_ok();
            let empty_limits = codex_local_rate_limits(scan_now, Some(&empty_codex_dir));
            check(
                "negative control: empty rollout carries no local rate-limit windows",
                empty_rollout_ok
                    && empty_limits
                        .get("windows")
                        .and_then(|v| v.as_array())
                        .is_none_or(|w| w.is_empty()),
            );

            let cc_stats = scan_command_code_stats(
                scan_now,
                Some(&staged_root.join("command-code")),
                &state_root,
            );
            check(
                "command-code scan: end-to-end history from a rollout tree (1820 tokens)",
                cc_stats.get("available").and_then(|v| v.as_bool()) == Some(true)
                    && cc_stats
                        .get("totals")
                        .and_then(|t| t.get("tokens"))
                        .and_then(|v| v.as_i64())
                        == Some(1820),
            );
            let cline_stats =
                scan_cline_stats(scan_now, Some(&staged_root.join("clinepass")), &state_root);
            check(
                "cline scan: end-to-end history from a session directory",
                cline_stats.get("available").and_then(|v| v.as_bool()) == Some(true),
            );
            let empty_dir = tmp.path().join("empty");
            let empty_state = tmp.path().join("empty-state");
            let _ = fs::create_dir_all(&empty_dir);
            let _ = fs::create_dir_all(&empty_state);
            let empty_stats =
                scan_claude_stats(scan_now, Some(&empty_dir), &empty_state, "claude-code");
            check(
                "negative control: an empty transcript tree reports available=false, not zeroes",
                empty_stats.get("available").and_then(|v| v.as_bool()) == Some(false),
            );
            let cc_ckpt = staged_root.join("command-code/aaaa-bbbb.checkpoints.jsonl");
            let cc_ckpt_c = command_code_contribution(&cc_ckpt, scan_now);
            check(
                "negative control: a checkpoints file contributes no day and no model",
                cc_ckpt.is_file() && cc_ckpt_c.days.is_empty() && cc_ckpt_c.models.is_empty(),
            );
            let cline_msgs = staged_root.join("clinepass/1790017816235_k9ukm.messages.json");
            let cline_msgs_c = cline_contribution(&cline_msgs, scan_now);
            check(
                "negative control: a Cline transcript file contributes nothing, so nothing double counts",
                cline_msgs.is_file()
                    && cline_msgs_c.days.is_empty()
                    && cline_msgs_c.models.is_empty(),
            );
            let unknown_stats = stats_for("no-such-provider", scan_now, &empty_state, None);
            check(
                "negative control: unknown provider stats reports available=false",
                unknown_stats.get("available").and_then(|v| v.as_bool()) == Some(false),
            );
        }
    }

    // 10. provider definitions
    let defs_dir = fixtures_root.join("providers.d");
    let reject_dir = fixtures_root.join("providers.reject.d");
    let resp_dir = fixtures_root.join("providers.responses");
    let (specs, errs) = load_definitions(Some(&[defs_dir]), &crate::collectors::BUILTIN_IDS);
    check(
        "definitions: every example under fixtures/providers.d loads",
        specs.len() == 5 && errs.is_empty(),
    );
    for spec in &specs {
        let resp = req_fixture(&resp_dir.join(format!("{}.json", spec.id)));
        let parsed = parse_definition(spec, &resp, Some(now));
        check(
            &format!("definition {}: parses fixture response to ok", spec.id),
            parsed.get("status").and_then(|v| v.as_str()) == Some("ok")
                && parsed
                    .get("windows")
                    .and_then(|v| v.as_array())
                    .is_some_and(|a| !a.is_empty()),
        );
    }

    let (rej_specs, rej_errs) =
        load_definitions(Some(&[reject_dir]), &crate::collectors::BUILTIN_IDS);
    check(
        "definitions: reject fixtures surface errors without crashing",
        rej_errs.len() == 4
            && rej_specs
                .iter()
                .all(|s| s.id == "absent" || s.id == "refused"),
    );
    if let Some(mc) = rej_specs.iter().find(|s| s.id == "absent") {
        check(
            "negative control: a credential that is not there -> unauthenticated",
            resolve_credential(&mc.credential).is_err(),
        );
    }

    println!("selftest: {} failure(s)", failures.get());
    if failures.get() > 0 {
        1
    } else {
        0
    }
}
