use crate::agy_usage;
use crate::http_guard::{http_json, try_json, HttpError};
use crate::parsers::{
    parse_claude_code, parse_claude_local, parse_clinepass, parse_clinepass_limits, parse_codex,
    parse_command_code, parse_opencode,
};
use crate::pi_activity;
use crate::schema::{
    encode_path_segment, env_or_file_key, expand_tilde, from_epoch, home_dir, iso, json_num,
    now_utc, parse_iso, read_json, record, scrub, token_fingerprint, unknown, window,
    write_private_json_atomic,
};
use crate::stats::{codex_local_rate_limits, file_mtime_secs, no_stats, scan_claude_stats};
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

pub const BUILTIN_IDS: [&str; 6] = [
    "claude-code",
    "codex",
    "clinepass",
    "command-code",
    "opencode-go",
    "antigravity",
];

pub fn builtin_source(provider_id: &str) -> (&'static str, &'static str) {
    match provider_id {
        "antigravity" => (
            "Official agy CLI saved Google sign-in (credentials stay inside agy)",
            "official agy -p /usage --output-format json (no model turn)",
        ),
        "claude-code" => (
            "~/.claude/.credentials.json [claudeAiOauth.accessToken]",
            "https://api.anthropic.com/api/oauth/usage ($CLAUDE_API_BASE overrides it)",
        ),
        "codex" => (
            "~/.codex/auth.json [tokens.access_token]",
            "https://chatgpt.com/backend-api/wham/usage ($CODEX_BACKEND_BASE overrides it)",
        ),
        "clinepass" => (
            "$CLINE_API_KEY or ~/secrets/cline.env, else ~/.cline/data/settings/providers.json",
            "https://api.cline.bot/api/v1/users/me/plan/usage-limits ($CLINE_API_BASE overrides it)",
        ),
        "command-code" => (
            "$COMMAND_CODE_API_KEY or ~/secrets/command-code.env, else ~/.commandcode/auth.json or Pi's ~/.pi/agent/auth.json (an absolute $PI_CODING_AGENT_DIR replaces ~/.pi/agent)",
            "https://api.commandcode.ai/alpha/billing/credits ($COMMAND_CODE_API_BASE overrides it)",
        ),
        "opencode-go" => (
            "$OPENCODE_GO_API_KEY or ~/secrets/opencode-go.env, else ~/.local/share/opencode/auth.json or Pi's ~/.pi/agent/auth.json (an absolute $PI_CODING_AGENT_DIR replaces ~/.pi/agent)",
            "https://opencode.ai/zen/go/v1/usage ($OPENCODE_GO_BASE overrides it)",
        ),
        _ => ("", ""),
    }
}

// ------------------------------------------------------------------ OpenCode Go

pub fn collect_opencode() -> Result<Value, HttpError> {
    let mut key = env_or_file_key(
        "OPENCODE_GO_API_KEY",
        &[expand_tilde("~/secrets/opencode-go.env")],
    );
    if key.is_none() {
        if let Some(auth) = read_json(&expand_tilde("~/.local/share/opencode/auth.json")) {
            key = auth
                .get("opencode-go")
                .and_then(|v| v.get("key"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
    }
    let pi_auth_path = pi_activity::agent_dir().0.join("auth.json");
    if key.is_none() {
        if let Some(pi_auth) = read_json(&pi_auth_path) {
            key = pi_auth
                .get("opencode-go")
                .and_then(|v| v.get("key"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
    }
    let Some(token) = key else {
        return Ok(unknown(
            "opencode-go",
            &format!(
                "no opencode-go key in ~/secrets/opencode-go.env, ~/.local/share/opencode/auth.json, or {}; run `opencode auth login`",
                pi_activity::display(&pi_auth_path)
            ),
            "api",
            "unauthenticated",
        ));
    };
    let base = env::var("OPENCODE_GO_BASE")
        .unwrap_or_else(|_| "https://opencode.ai/zen/go/v1".to_string());
    let payload = http_json(&format!("{base}/usage"), Some(&token), None, None)?;
    Ok(parse_opencode(&payload, None))
}

// ------------------------------------------------------------------ ClinePass

pub fn collect_clinepass_in(state_dir: Option<&Path>) -> Result<Value, HttpError> {
    let mut key = env_or_file_key("CLINE_API_KEY", &[expand_tilde("~/secrets/cline.env")]);
    if key.is_none() {
        if let Some(providers) = read_json(&expand_tilde("~/.cline/data/settings/providers.json")) {
            key = providers
                .get("providers")
                .and_then(|v| v.get("cline"))
                .and_then(|v| v.get("settings"))
                .and_then(|v| v.get("apiKey"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
        }
    }
    let Some(token) = key else {
        return Ok(unknown(
            "clinepass",
            "no CLINE_API_KEY and no stored Cline account key; run `cline auth login`",
            "api",
            "unauthenticated",
        ));
    };
    let base = env::var("CLINE_API_BASE").unwrap_or_else(|_| "https://api.cline.bot".to_string());

    if let Some(payload) = try_json(
        &format!("{base}/api/v1/users/me/plan/usage-limits"),
        Some(&token),
        None,
        None,
    ) {
        let mut out = parse_clinepass_limits(&payload, None);
        if out.get("status").and_then(|v| v.as_str()) == Some("ok") {
            if let Some(plan_resp) = try_json(
                &format!("{base}/api/v1/users/me/plan"),
                Some(&token),
                None,
                None,
            ) {
                let plan_data = plan_resp.get("data").unwrap_or(&plan_resp);
                if let Some(p) = plan_data.get("plan").and_then(|v| v.as_object()) {
                    if let Some(name) = p
                        .get("displayName")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            p.get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                        })
                    {
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("plan".to_string(), Value::String(scrub(name)));
                        }
                    }
                    if let (Some(cents), Some(interval)) = (
                        p.get("pricePerSeatCents").and_then(json_num),
                        p.get("interval").and_then(|v| v.as_str()),
                    ) {
                        if interval == "Annual" || interval == "Monthly" {
                            if let Some(obj) = out.as_object_mut() {
                                obj.insert(
                                    "subscription_quote".to_string(),
                                    json!({
                                        "amount_usd": cents / 100.0,
                                        "cycle": if interval == "Annual" { "year" } else { "month" },
                                    }),
                                );
                            }
                        }
                    }
                }
            }
            #[cfg(unix)]
            attach_cline_report(&mut out, &token, &base, state_dir);
            return Ok(out);
        }
    }

    let plan_raw = http_json(
        &format!("{base}/api/v1/users/me/plan"),
        Some(&token),
        None,
        None,
    )?;
    let plan = plan_raw.get("data").unwrap_or(&plan_raw);
    let me_raw = http_json(&format!("{base}/api/v1/users/me"), Some(&token), None, None)?;
    let me = me_raw.get("data").unwrap_or(&me_raw);
    let user_id = match me.get("id") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };

    let mut items: Vec<Value> = Vec::new();
    let mut truncated = false;
    if let Some(uid) = user_id {
        let encoded_uid = encode_path_segment(&uid);
        let cutoff = now_utc() - Duration::days(30);
        let mut url = format!("{base}/api/v1/users/{encoded_uid}/usages?limit=100");
        for page in 0..25 {
            let payload = http_json(&url, Some(&token), None, None)?;
            let data = payload.get("data").unwrap_or(&payload);
            let batch = data
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let oldest = batch
                .iter()
                .filter_map(|i| i.get("createdAt").and_then(parse_iso))
                .min();
            let is_empty = batch.is_empty();
            items.extend(batch);
            let next_token = data
                .get("nextToken")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            if is_empty || oldest.is_some_and(|o| o < cutoff) {
                break;
            }
            let Some(cursor) = next_token else {
                break;
            };
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("limit", "100")
                .append_pair("cursor", cursor)
                .finish();
            url = format!("{base}/api/v1/users/{encoded_uid}/usages?{encoded}");
            if page == 24 {
                truncated = true;
            }
        }
    }

    let mut out = parse_clinepass(plan, &Value::Array(items), None);
    if truncated
        && out
            .get("windows")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
    {
        if let Some(obj) = out.as_object_mut() {
            let prev = obj.get("note").and_then(|v| v.as_str()).unwrap_or("");
            obj.insert(
                "note".to_string(),
                Value::String(scrub(&format!(
                    "{prev}; ledger truncated at 2500 charges, so the week/month figures under-count"
                ))),
            );
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn attach_cline_report(row: &mut Value, token: &str, base: &str, state_dir: Option<&Path>) {
    let fetcher = crate::report::HttpFetcher::default();
    let report = match crate::report::provider::cline_report(
        &fetcher,
        token,
        base,
        10,
        state_dir,
        now_utc(),
    ) {
        Ok(rep) => rep,
        Err(_) => json!({"note": "Cline detailed report unavailable; quota reading retained."}),
    };
    if let Some(obj) = row.as_object_mut() {
        obj.insert("report".to_string(), report);
    }
}

// ------------------------------------------------------------------ Command Code

fn stored_credential_key(entry: Option<&Value>) -> Option<String> {
    let obj = entry?.as_object()?;
    for field in ["apiKey", "access", "key", "accessToken"] {
        if let Some(val) = obj.get(field).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn command_code_credentials() -> Vec<(String, String)> {
    let pi_auth_path = pi_activity::agent_dir().0.join("auth.json");
    let pi_auth = read_json(&pi_auth_path);
    let cc_auth = read_json(&expand_tilde("~/.commandcode/auth.json"));

    let candidates = [
        (
            "$COMMAND_CODE_API_KEY or ~/secrets/command-code.env".to_string(),
            env_or_file_key(
                "COMMAND_CODE_API_KEY",
                &[expand_tilde("~/secrets/command-code.env")],
            ),
        ),
        (
            "~/.commandcode/auth.json".to_string(),
            stored_credential_key(cc_auth.as_ref()),
        ),
        (
            pi_activity::display(&pi_auth_path),
            stored_credential_key(pi_auth.as_ref().and_then(|v| v.get("commandcode"))),
        ),
    ];
    candidates
        .into_iter()
        .filter_map(|(src, key)| key.map(|k| (src, k)))
        .collect()
}

pub fn collect_command_code() -> Result<Value, HttpError> {
    let base = env::var("COMMAND_CODE_API_BASE")
        .unwrap_or_else(|_| "https://api.commandcode.ai".to_string());
    let mut rejected = Vec::new();
    let mut first_status: Option<u16> = None;
    let mut accepted: Option<(String, Value)> = None;

    for (source, key) in command_code_credentials() {
        match http_json(
            &format!("{base}/alpha/billing/credits"),
            Some(&key),
            None,
            None,
        ) {
            Ok(credits) => {
                accepted = Some((key, credits));
                break;
            }
            Err(HttpError::HttpStatus {
                code: code @ (401 | 403),
                ..
            }) => {
                rejected.push(source);
                if first_status.is_none() {
                    first_status = Some(code);
                }
            }
            Err(e) => return Err(e),
        }
    }

    let Some((key, credits)) = accepted else {
        let reason = if rejected.is_empty() {
            "no Command Code credential in $COMMAND_CODE_API_KEY, ~/secrets/command-code.env, ~/.commandcode/auth.json or Pi's auth.json; run `cmd login`".to_string()
        } else {
            format!(
                "every Command Code credential was rejected (HTTP {}): {}; run `cmd login`",
                first_status.unwrap_or(401),
                rejected.join(", ")
            )
        };
        return Ok(unknown("command-code", &reason, "api", "unauthenticated"));
    };

    let subscription = http_json(
        &format!("{base}/alpha/billing/subscriptions"),
        Some(&key),
        None,
        None,
    )?;
    let mut out = parse_command_code(&credits, &subscription, None);
    #[cfg(unix)]
    {
        let fetcher = crate::report::HttpFetcher::default();
        let report = match crate::report::provider::command_report(
            &fetcher,
            &key,
            &base,
            &subscription,
            now_utc(),
        ) {
            Ok(rep) => rep,
            Err(_) => {
                json!({"note": "Command Code detailed report unavailable; quota reading retained."})
            }
        };
        if let Some(obj) = out.as_object_mut() {
            obj.insert("report".to_string(), report);
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ Claude Code

pub const CLAUDE_MIN_CALL_INTERVAL_S: i64 = 600;
pub const CLAUDE_DEFAULT_BACKOFF_S: i64 = 900;
pub const CLAUDE_MAX_BACKOFF_S: i64 = 6 * 3600;
const CLAUDE_TIERS: [&str; 2] = ["default_claude_max_20x", "default_claude_max_5x"];

fn claude_gate_path(state_dir: &Path, provider: &str) -> PathBuf {
    let filename = if provider == "claude-code" {
        "claude-usage-gate.json".to_string()
    } else {
        format!("{provider}-usage-gate.json")
    };
    state_dir.join(filename)
}

fn load_claude_gate(state_dir: &Path, provider: &str) -> Map<String, Value> {
    read_json(&claude_gate_path(state_dir, provider))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_claude_gate(gate: &Map<String, Value>, state_dir: &Path, provider: &str) {
    let path = claude_gate_path(state_dir, provider);
    let _ = write_private_json_atomic(&Value::Object(gate.clone()), &path);
}

pub fn retry_after_s(header_val: Option<&str>, now: DateTime<Utc>) -> i64 {
    let parsed_secs: Option<f64> = header_val.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            return trimmed.parse::<f64>().ok();
        }
        DateTime::parse_from_rfc2822(trimmed)
            .ok()
            .map(|dt| (dt.with_timezone(&Utc) - now).num_milliseconds() as f64 / 1000.0)
    });
    let secs = parsed_secs.unwrap_or(CLAUDE_DEFAULT_BACKOFF_S as f64);
    secs.clamp(60.0, CLAUDE_MAX_BACKOFF_S as f64).trunc() as i64
}

fn claude_account_id(config_path: &Path) -> Option<String> {
    let cfg = read_json(config_path)?;
    let uuid = cfg
        .get("oauthAccount")
        .and_then(|v| v.get("accountUuid"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    Some(token_fingerprint(uuid))
}

fn claude_local_entries(now: DateTime<Utc>, projects_root: Option<&Path>) -> Vec<Value> {
    let root = projects_root
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.claude/projects"));
    if !root.is_dir() {
        return Vec::new();
    }
    let cutoff = (now - Duration::hours(5)).timestamp() as f64;
    let mut files: Vec<(f64, PathBuf)> = Vec::new();
    if let Ok(projects) = fs::read_dir(&root) {
        for proj in projects.filter_map(Result::ok) {
            if !proj.path().is_dir() {
                continue;
            }
            if let Ok(children) = fs::read_dir(proj.path()) {
                for child in children.filter_map(Result::ok) {
                    let p = child.path();
                    if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    if let Ok(meta) = p.metadata() {
                        let mtime = file_mtime_secs(&meta);
                        if mtime >= cutoff {
                            files.push((mtime, p));
                        }
                    }
                }
            }
        }
    }
    files.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    files.truncate(40);

    let mut entries = Vec::new();
    for (_, path) in files {
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&raw);
        let all_lines: Vec<&str> = text.lines().collect();
        let start = all_lines.len().saturating_sub(4000);
        for line in &all_lines[start..] {
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(usage) = row
                .get("message")
                .and_then(|v| v.get("usage"))
                .and_then(|v| v.as_object())
            else {
                continue;
            };
            let tokens: f64 = [
                "input_tokens",
                "output_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ]
            .iter()
            .map(|k| usage.get(*k).and_then(json_num).unwrap_or(0.0))
            .sum();
            entries.push(json!({
                "timestamp": row.get("timestamp").cloned().unwrap_or(Value::Null),
                "tokens": tokens,
            }));
        }
    }
    entries
}

fn claude_stale_reading(
    gate: &Map<String, Value>,
    reason: &str,
    now: DateTime<Utc>,
    provider: &str,
) -> Option<Value> {
    let last = gate.get("last_ok").and_then(|v| v.as_object())?;
    let mut rows = Vec::new();
    if let Some(arr) = last.get("windows").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let (Some(resets_at), Some(used)) = (
                obj.get("resets_at").and_then(parse_iso),
                obj.get("used_pct").and_then(json_num),
            ) else {
                continue;
            };
            if resets_at <= now {
                continue;
            }
            let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            rows.push(window(name, used, Some(resets_at), now));
        }
    }
    let observed = last.get("observed_at").and_then(parse_iso)?;
    if rows.is_empty() {
        return None;
    }
    let age_min = ((now - observed).num_seconds() / 60).max(0);
    let plan = last.get("plan").and_then(|v| v.as_str()).map(String::from);
    let mut out = record(
        provider,
        "stale",
        "api",
        plan,
        rows,
        &format!("{reason}; showing the meter as read {age_min} min ago"),
        Some(now),
    );
    if let Some(obj) = out.as_object_mut() {
        obj.insert("read_at".to_string(), Value::String(iso(observed)));
    }
    Some(out)
}

fn claude_fallback(
    gate: &Map<String, Value>,
    reason: &str,
    plan: Option<&str>,
    now: DateTime<Utc>,
    provider: &str,
    projects_root: Option<&Path>,
) -> Value {
    let mut out = match claude_stale_reading(gate, reason, now, provider) {
        Some(stale) => stale,
        None => {
            let mut local = parse_claude_local(
                &claude_local_entries(now, projects_root),
                Some(now),
                provider,
            );
            if let Some(obj) = local.as_object_mut() {
                let prev = obj.get("note").and_then(|v| v.as_str()).unwrap_or("");
                let activity = prev
                    .strip_prefix("usage endpoint unreachable; ")
                    .unwrap_or(prev);
                obj.insert(
                    "note".to_string(),
                    Value::String(scrub(&format!("{reason}; {activity}"))),
                );
            }
            local
        }
    };
    if let Some(obj) = out.as_object_mut() {
        let has_plan = obj.get("plan").and_then(|v| v.as_str()).is_some();
        if !has_plan {
            if let Some(p) = plan {
                obj.insert("plan".to_string(), Value::String(p.to_string()));
            }
        }
    }
    out
}

pub type ClaudeFetcher<'a> =
    &'a dyn Fn(&str, &str, &HashMap<String, String>) -> Result<Value, HttpError>;

#[allow(clippy::too_many_arguments)]
pub fn collect_claude_code_with_fetcher(
    now: DateTime<Utc>,
    state_dir: &Path,
    creds_path: Option<&Path>,
    claude_config_path: Option<&Path>,
    fetcher: Option<ClaudeFetcher<'_>>,
    provider: &str,
    projects_root: Option<&Path>,
    label: Option<&str>,
) -> Value {
    let resolved_creds = creds_path
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.claude/.credentials.json"));
    let creds = read_json(&resolved_creds);
    let oauth = creds
        .as_ref()
        .and_then(|c| c.get("claudeAiOauth"))
        .and_then(|v| v.as_object());
    let token = oauth
        .and_then(|o| o.get("accessToken"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let plan = oauth
        .and_then(|o| o.get("subscriptionType"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let Some(token) = token else {
        let mut out = unknown(
            provider,
            &format!(
                "no OAuth credentials in {}; run `claude` and sign in",
                resolved_creds.display()
            ),
            "api",
            "unauthenticated",
        );
        if let Some(lbl) = label {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("label".to_string(), Value::String(lbl.to_string()));
            }
        }
        return out;
    };

    let tier = oauth
        .and_then(|o| o.get("rateLimitTier"))
        .and_then(|v| v.as_str())
        .filter(|t| CLAUDE_TIERS.contains(t))
        .map(String::from);

    let finish = |mut out: Value| -> Value {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "plan_tier".to_string(),
                match &tier {
                    Some(t) => Value::String(t.clone()),
                    None => Value::Null,
                },
            );
            if let Some(lbl) = label {
                obj.insert("label".to_string(), Value::String(lbl.to_string()));
            }
        }
        out
    };

    let mut gate = load_claude_gate(state_dir, provider);
    let fingerprint = token_fingerprint(token);
    let default_cfg = expand_tilde("~/.claude.json");
    let cfg_path = if claude_config_path.is_none() && creds_path.is_none() {
        Some(default_cfg.as_path())
    } else {
        claude_config_path
    };
    let account = cfg_path
        .and_then(claude_account_id)
        .unwrap_or_else(|| fingerprint.clone());

    if gate.get("account").and_then(|v| v.as_str()) != Some(account.as_str()) {
        gate.clear();
        gate.insert("account".to_string(), Value::String(account));
    }
    if gate
        .get("last_ok")
        .and_then(|v| v.get("token"))
        .and_then(|v| v.as_str())
        .is_some_and(|t| t != fingerprint)
    {
        gate.remove("last_ok");
    }

    if let Some(expires_at) = oauth
        .and_then(|o| o.get("expiresAt"))
        .and_then(|v| from_epoch(v, "ms"))
    {
        if expires_at <= now {
            return finish(claude_fallback(
                &gate,
                &format!(
                    "Claude Code token expired {}; run `claude` once to refresh it",
                    iso(expires_at)
                ),
                plan.as_deref(),
                now,
                provider,
                projects_root,
            ));
        }
    }

    if gate.get("rejected_token").and_then(|v| v.as_str()) == Some(fingerprint.as_str()) {
        return finish(claude_fallback(
            &gate,
            "Claude Code token was rejected; run `claude` and sign in again",
            plan.as_deref(),
            now,
            provider,
            projects_root,
        ));
    }

    if let Some(not_before) = gate.get("not_before").and_then(parse_iso) {
        if now < not_before {
            return finish(claude_fallback(
                &gate,
                &format!("usage endpoint rate-limited until {}", iso(not_before)),
                plan.as_deref(),
                now,
                provider,
                projects_root,
            ));
        }
    }

    if let Some(last_call) = gate.get("last_call_at").and_then(parse_iso) {
        if (now - last_call).num_seconds() < CLAUDE_MIN_CALL_INTERVAL_S {
            if let Some(last_failed) = gate.get("last_failed").and_then(|v| v.as_str()) {
                return finish(claude_fallback(
                    &gate,
                    last_failed,
                    plan.as_deref(),
                    now,
                    provider,
                    projects_root,
                ));
            }
            if let Some(mut cached) =
                claude_stale_reading(&gate, "reused within the call interval", now, provider)
            {
                if let Some(obj) = cached.as_object_mut() {
                    obj.insert("status".to_string(), Value::String("ok".to_string()));
                    obj.insert("note".to_string(), Value::String(String::new()));
                    if let Some(read_at) = obj.remove("read_at") {
                        obj.insert("observed_at".to_string(), read_at);
                    }
                }
                return finish(cached);
            }
        }
    }

    let base =
        env::var("CLAUDE_API_BASE").unwrap_or_else(|_| "https://api.anthropic.com".to_string());
    gate.insert("last_call_at".to_string(), Value::String(iso(now)));
    let url = format!("{base}/api/oauth/usage");
    let mut hdrs = HashMap::new();
    hdrs.insert("anthropic-beta".to_string(), "oauth-2025-04-20".to_string());

    let fetch_res = match fetcher {
        Some(f) => f(&url, token, &hdrs),
        None => http_json(&url, Some(token), Some(&hdrs), None),
    };

    let payload = match fetch_res {
        Ok(p) => p,
        Err(HttpError::HttpStatus { code, retry_after }) => {
            let reason = if code == 429 {
                let wait = retry_after_s(retry_after.as_deref(), now);
                let nb = iso(now + Duration::seconds(wait));
                gate.insert("not_before".to_string(), Value::String(nb.clone()));
                format!("usage endpoint rate-limited (429) until {nb}")
            } else if code == 401 || code == 403 {
                gate.insert("rejected_token".to_string(), Value::String(fingerprint));
                format!("Claude Code token rejected ({code}); run `claude` and sign in again")
            } else {
                format!("usage endpoint returned HTTP {code}")
            };
            gate.insert("last_failed".to_string(), Value::String(reason.clone()));
            save_claude_gate(&gate, state_dir, provider);
            return finish(claude_fallback(
                &gate,
                &reason,
                plan.as_deref(),
                now,
                provider,
                projects_root,
            ));
        }
        Err(err) => {
            let reason = format!("usage endpoint unreachable ({})", err.kind());
            gate.insert("last_failed".to_string(), Value::String(reason.clone()));
            save_claude_gate(&gate, state_dir, provider);
            return finish(claude_fallback(
                &gate,
                &reason,
                plan.as_deref(),
                now,
                provider,
                projects_root,
            ));
        }
    };

    let out = parse_claude_code(&payload, plan.clone(), Some(now), provider);
    gate.remove("not_before");
    gate.remove("rejected_token");
    gate.remove("last_failed");
    if out.get("status").and_then(|v| v.as_str()) == Some("ok") {
        let windows_snap: Vec<Value> = out
            .get("windows")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|w| {
                        json!({
                            "name": w.get("name"),
                            "used_pct": w.get("used_pct"),
                            "resets_at": w.get("resets_at"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        gate.insert(
            "last_ok".to_string(),
            json!({
                "token": fingerprint,
                "observed_at": out.get("observed_at"),
                "plan": plan,
                "windows": windows_snap,
            }),
        );
    }
    save_claude_gate(&gate, state_dir, provider);
    finish(out)
}

pub fn collect_claude_code(state_dir: &Path) -> Value {
    collect_claude_code_with_fetcher(
        now_utc(),
        state_dir,
        None,
        None,
        None,
        "claude-code",
        None,
        None,
    )
}

// ------------------------------------------------------------------ Codex

pub fn collect_codex() -> Value {
    let auth = read_json(&expand_tilde("~/.codex/auth.json"));
    let tokens = auth
        .as_ref()
        .and_then(|a| a.get("tokens"))
        .and_then(|v| v.as_object());
    let token = tokens
        .and_then(|t| t.get("access_token"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let account = tokens
        .and_then(|t| t.get("account_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    let Some(token) = token else {
        return unknown(
            "codex",
            "no ChatGPT tokens in ~/.codex/auth.json; run `codex login`",
            "api",
            "unauthenticated",
        );
    };
    let base = env::var("CODEX_BACKEND_BASE")
        .unwrap_or_else(|_| "https://chatgpt.com/backend-api".to_string());
    let mut headers = HashMap::new();
    headers.insert("User-Agent".to_string(), "codex-cli".to_string());
    if let Some(acct) = account {
        headers.insert("ChatGPT-Account-Id".to_string(), acct.to_string());
    }

    match http_json(
        &format!("{base}/wham/usage"),
        Some(token),
        Some(&headers),
        None,
    ) {
        Ok(payload) => parse_codex(&payload, None),
        Err(err) => {
            let err_kind = err.kind();
            let local = codex_local_rate_limits(now_utc(), None);
            let windows_arr = local
                .get("windows")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if !windows_arr.is_empty() {
                let observed = local.get("observed_at").and_then(parse_iso);
                let wins: Vec<crate::schema::Window> = windows_arr
                    .into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect();
                return record(
                    "codex",
                    "estimate",
                    "local",
                    None,
                    wins,
                    &format!(
                        "{err_kind}: usage endpoint unreachable; these are the limits the Codex CLI itself last recorded, not a live reading"
                    ),
                    observed,
                );
            }
            unknown(
                "codex",
                &format!(
                    "{err_kind}: usage endpoint unreachable and no Codex rollout in the last 7 days recorded a limit check"
                ),
                "api",
                "unknown",
            )
        }
    }
}

// ------------------------------------------------------------------ Extra Accounts

fn account_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,47}$").expect("valid regex"))
}

pub fn is_extra_account_id(id: &str) -> bool {
    account_id_re().is_match(id) && !BUILTIN_IDS.contains(&id)
}

#[derive(Debug, Clone)]
pub enum ExtraAccountKind {
    ClaudeCode {
        config_dir: PathBuf,
    },
    Antigravity {
        binary: String,
        brain_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub struct ExtraAccountSpec {
    pub id: String,
    pub name: String,
    pub kind: ExtraAccountKind,
}

fn extra_accounts_path() -> Option<PathBuf> {
    if let Ok(ov) = env::var("TMOS_USAGE_ACCOUNTS_FILE") {
        let trimmed = ov.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(expand_tilde(trimmed))
        };
    }
    Some(home_dir().join(".config/tmos-ai-usage/accounts.json"))
}

pub fn load_extra_accounts(path: Option<&Path>) -> Vec<ExtraAccountSpec> {
    let target = match path {
        Some(p) => Some(p.to_path_buf()),
        None => extra_accounts_path(),
    };
    let Some(target) = target.filter(|p| p.is_file()) else {
        return Vec::new();
    };
    let Some(raw) = read_json(&target) else {
        return Vec::new();
    };
    let Some(entries) = raw.get("accounts").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut seen = HashSet::<String>::new();
    let mut valid = Vec::new();
    for item in entries.iter().take(32) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(acct_id) = obj.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_extra_account_id(acct_id) || seen.contains(acct_id) {
            continue;
        }
        let Some(acct_type) = obj.get("type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(name) = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let kind = match acct_type {
            "claude-code" => {
                let Some(cfg) = obj
                    .get("config_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                ExtraAccountKind::ClaudeCode {
                    config_dir: expand_tilde(cfg),
                }
            }
            "antigravity" => {
                let Some(bin) = obj
                    .get("binary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let brain_dir = obj
                    .get("brain_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(expand_tilde);
                ExtraAccountKind::Antigravity {
                    binary: expand_tilde(bin).to_string_lossy().into_owned(),
                    brain_dir,
                }
            }
            _ => continue,
        };
        seen.insert(acct_id.to_string());
        valid.push(ExtraAccountSpec {
            id: acct_id.to_string(),
            name: scrub(name),
            kind,
        });
    }
    valid
}

pub fn collect_extra_account(
    spec: &ExtraAccountSpec,
    now: DateTime<Utc>,
    state_dir: &Path,
    local_stats: bool,
) -> Value {
    let started = Instant::now();
    let mut row = match &spec.kind {
        ExtraAccountKind::ClaudeCode { config_dir } => {
            let creds = config_dir.join(".credentials.json");
            let cfg = config_dir.join(".claude.json");
            let projects = config_dir.join("projects");
            collect_claude_code_with_fetcher(
                now,
                state_dir,
                Some(&creds),
                Some(&cfg),
                None,
                &spec.id,
                Some(&projects),
                Some(&spec.name),
            )
        }
        ExtraAccountKind::Antigravity { binary, .. } => {
            let log_name = format!("agy-{}.log", spec.id);
            agy_usage::collect(
                state_dir,
                &spec.id,
                Some(binary),
                &log_name,
                Some(&spec.name),
            )
        }
    };
    let elapsed_ms = started.elapsed().as_millis() as i64;
    let stats = if !local_stats {
        no_stats("", json!({}), "local scan skipped (--no-stats)")
    } else {
        match &spec.kind {
            ExtraAccountKind::ClaudeCode { config_dir } => {
                let projects = config_dir.join("projects");
                scan_claude_stats(now, Some(&projects), state_dir, &spec.id)
            }
            ExtraAccountKind::Antigravity {
                brain_dir: Some(bdir),
                ..
            } => agy_usage::account_stats(now, Some(bdir), state_dir, &spec.id),
            ExtraAccountKind::Antigravity {
                brain_dir: None, ..
            } => no_stats(
                "",
                json!({}),
                "shares local transcript folder with primary antigravity",
            ),
        }
    };
    if let Some(obj) = row.as_object_mut() {
        obj.insert("elapsed_ms".to_string(), json!(elapsed_ms));
        obj.insert("stats".to_string(), stats);
    }
    row
}

pub fn run_builtin_collector(provider_id: &str, state_dir: &Path) -> Result<Value, HttpError> {
    match provider_id {
        "claude-code" => Ok(collect_claude_code(state_dir)),
        "codex" => Ok(collect_codex()),
        "clinepass" => collect_clinepass_in(Some(state_dir)),
        "command-code" => collect_command_code(),
        "opencode-go" => collect_opencode(),
        "antigravity" => Ok(agy_usage::collect(
            state_dir,
            "antigravity",
            None,
            agy_usage::LOG_NAME,
            None,
        )),
        other => Ok(unknown(
            other,
            &format!("unknown built-in provider {other}"),
            "api",
            "error",
        )),
    }
}
