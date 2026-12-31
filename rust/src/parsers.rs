use crate::schema::{
    add_duration_secs, from_epoch, json_int, json_num, now_utc, parse_iso, record, round_2, scrub,
    unknown, window, window_for_duration, window_order, Balance, QuotaGroup, Window,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// `{"usage": {"rolling"|"weekly"|"monthly": {percent, resetsAt, status}}} -> record.`
pub fn parse_opencode(payload: &Value, now: Option<DateTime<Utc>>) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let Some(usage) = payload.get("usage").and_then(|v| v.as_object()) else {
        return unknown(
            "opencode-go",
            "usage endpoint returned no `usage` object",
            "api",
            "unknown",
        );
    };
    let mut rows = Vec::new();
    let mut rate_limited = Vec::new();
    for (key, name) in [("rolling", "5h"), ("weekly", "week"), ("monthly", "month")] {
        let Some(win) = usage.get(key).and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(percent) = win.get("percent").and_then(json_num) else {
            continue;
        };
        let resets_at = win.get("resetsAt").and_then(parse_iso);
        rows.push(window(name, percent, resets_at, now));
        if let Some(status_val) = win.get("status") {
            if !status_val.is_null() && status_val.as_str() != Some("ok") {
                let status_str = match status_val.as_str() {
                    Some(s) => s.to_string(),
                    None => status_val.to_string(),
                };
                rate_limited.push(format!("{name}:{}", scrub(&status_str)));
            }
        }
    }
    if rows.is_empty() {
        return unknown(
            "opencode-go",
            "no window carried a numeric percent",
            "api",
            "unknown",
        );
    }
    record(
        "opencode-go",
        "ok",
        "api",
        Some("OpenCode Go".to_string()),
        rows,
        &rate_limited.join("; "),
        Some(now),
    )
}

/// `/users/me/plan/usage-limits -> data {limits: [{type, percentUsed, resetsAt}]}`.
pub fn parse_clinepass_limits(payload: &Value, now: Option<DateTime<Utc>>) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let data = payload
        .as_object()
        .and_then(|o| o.get("data"))
        .unwrap_or(payload);
    let Some(data_obj) = data.as_object() else {
        return unknown(
            "clinepass",
            "usage-limits endpoint returned no `data` object",
            "api",
            "unknown",
        );
    };
    let Some(limits) = data_obj.get("limits").and_then(|v| v.as_array()) else {
        return unknown(
            "clinepass",
            "usage-limits endpoint returned no `limits` array",
            "api",
            "unknown",
        );
    };
    let mut rows = Vec::new();
    for item in limits {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = match obj.get("type").and_then(|v| v.as_str()) {
            Some("five_hour") => "5h",
            Some("weekly") => "week",
            Some("monthly") => "month",
            _ => continue,
        };
        let Some(percent) = obj.get("percentUsed").and_then(json_num) else {
            continue;
        };
        let resets_at = obj.get("resetsAt").and_then(parse_iso);
        rows.push(window(name, percent, resets_at, now));
    }
    if rows.is_empty() {
        return unknown(
            "clinepass",
            "no limit carried a numeric percentUsed",
            "api",
            "unknown",
        );
    }
    record(
        "clinepass",
        "ok",
        "api",
        None,
        rows,
        "Cline's own usage-limits meter (percentUsed per window)",
        Some(now),
    )
}

/// Fallback: ClinePass caps + spend transactions -> derived rolling windows (`status="estimate"`).
pub fn parse_clinepass(
    plan_payload: &Value,
    usage_items: &Value,
    now: Option<DateTime<Utc>>,
) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let Some(plan) = plan_payload.get("plan").and_then(|v| v.as_object()) else {
        return unknown(
            "clinepass",
            "plan endpoint returned no `plan` object",
            "api",
            "unknown",
        );
    };
    let caps = plan
        .get("entitlements")
        .and_then(|v| v.get("cline_pass"))
        .and_then(|v| v.get("inferenceCapThreshold"))
        .and_then(|v| v.as_object());

    let mut charges: Vec<(DateTime<Utc>, f64)> = Vec::new();
    if let Some(items) = usage_items.as_array() {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let when = obj.get("createdAt").and_then(parse_iso);
            let cost = obj.get("costUsd").and_then(json_num);
            if let (Some(w), Some(c)) = (when, cost) {
                charges.push((w, c));
            }
        }
    }

    let specs = [
        ("5h", "last5HoursUsageCostUSDPerUser", Duration::hours(5)),
        ("week", "last7daysUsageCostUSDPerUser", Duration::days(7)),
        ("month", "last30daysUsageCostUSDPerUser", Duration::days(30)),
    ];
    let mut rows = Vec::new();
    if let Some(caps_obj) = caps {
        for (name, cap_key, span) in specs {
            let Some(cap) = caps_obj.get(cap_key).and_then(json_num) else {
                continue;
            };
            if cap <= 0.0 {
                continue;
            }
            let start = now - span;
            let mut spent = 0.0;
            let mut oldest: Option<DateTime<Utc>> = None;
            for &(when, cost) in &charges {
                if when >= start {
                    spent += cost;
                    oldest = Some(match oldest {
                        Some(prev) => prev.min(when),
                        None => when,
                    });
                }
            }
            let resets_at = oldest.map(|o| o + span);
            rows.push(window(name, spent / cap * 100.0, resets_at, now));
        }
    }
    if rows.is_empty() {
        return unknown(
            "clinepass",
            "plan carries no ClinePass inference caps",
            "api",
            "unknown",
        );
    }
    let name = plan
        .get("displayName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            plan.get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .map(scrub);
    record(
        "clinepass",
        "estimate",
        "api",
        name,
        rows,
        "derived by TMOS: in-window spend / plan cap. Cline publishes no meter; the cap/charge unit is unverified and the ledger read is bounded, so treat these as a floor. Rolling windows: `resets in` is when the oldest charge ages out",
        Some(now),
    )
}

/// Plan id prefix -> (display name, monthly credit allowance), sorted longest-prefix-first.
const COMMAND_CODE_PLANS: &[(&str, &str, f64)] = &[
    ("individual-provider", "Provider", 15.0),
    ("individual-pro-v1", "Pro", 80.0),
    ("individual-ultra", "Ultra", 300.0),
    ("individual-goat", "GOAT", 70.0),
    ("individual-pro", "Pro", 30.0),
    ("individual-max", "Max", 150.0),
    ("individual-go", "Go", 10.0),
    ("teams-pro", "Teams Pro", 40.0),
];

pub fn command_code_plan(plan_id: Option<&str>) -> (Option<String>, Option<f64>) {
    let Some(id) = plan_id.filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let key = id.to_ascii_lowercase().replace('_', "-");
    for &(prefix, name, credits) in COMMAND_CODE_PLANS {
        if key.starts_with(prefix) {
            return (Some(name.to_string()), Some(credits));
        }
    }
    (None, None)
}

/// `/alpha/billing/credits` windowLimits (5h, weekly) + the monthly credit pool.
pub fn parse_command_code(
    credits_payload: &Value,
    subscription_payload: &Value,
    now: Option<DateTime<Utc>>,
) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let Some(credits_obj) = credits_payload.as_object() else {
        return unknown(
            "command-code",
            "credits endpoint returned no object",
            "api",
            "unknown",
        );
    };
    let mut rows = Vec::new();
    if let Some(limits) = credits_obj.get("windowLimits").and_then(|v| v.as_object()) {
        for (key, name) in [("fiveHour", "5h"), ("weekly", "week")] {
            let Some(win) = limits.get(key).and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(used) = win.get("used").and_then(json_num) else {
                continue;
            };
            let Some(cap) = win.get("cap").and_then(json_num) else {
                continue;
            };
            if cap <= 0.0 {
                continue;
            }
            let resets_at = win.get("resetAt").and_then(|v| from_epoch(v, "ms"));
            rows.push(window(name, used / cap * 100.0, resets_at, now));
        }
    }

    let sub = subscription_payload.get("data").and_then(|v| v.as_object());
    let (plan_name, plan_credits) =
        command_code_plan(sub.and_then(|s| s.get("planId")).and_then(|v| v.as_str()));
    let credits = credits_obj.get("credits").and_then(|v| v.as_object());
    let monthly = credits
        .and_then(|c| c.get("monthlyCredits"))
        .and_then(json_num)
        .unwrap_or(0.0);
    let purchased = credits
        .and_then(|c| c.get("purchasedCredits"))
        .and_then(json_num)
        .unwrap_or(0.0);
    let free = credits
        .and_then(|c| c.get("freeCredits"))
        .and_then(json_num)
        .unwrap_or(0.0);
    let remaining = monthly + purchased + free;
    let is_active = sub.and_then(|s| s.get("status")).and_then(|v| v.as_str()) == Some("active");

    if let Some(pc) = plan_credits {
        if pc > 0.0 && is_active {
            let pool = pc.max(monthly) + purchased + free;
            if pool > 0.0 {
                let period_end = sub
                    .and_then(|s| s.get("currentPeriodEnd"))
                    .and_then(parse_iso);
                rows.push(window(
                    "month",
                    (pool - remaining) / pool * 100.0,
                    period_end,
                    now,
                ));
            }
        }
    }

    if rows.is_empty() {
        return unknown(
            "command-code",
            "no window meter and no plan credit pool in the response",
            "api",
            "unknown",
        );
    }

    let mut out = record(
        "command-code",
        "ok",
        "api",
        plan_name,
        rows,
        "month = billing-period credit pool consumed (plan allowance vs credits left)",
        Some(now),
    );

    let prepaid = purchased + free;
    let allowance = if plan_credits.is_some_and(|pc| pc > 0.0) && is_active {
        plan_credits.unwrap_or(0.0).max(monthly)
    } else {
        monthly
    };
    let funded = allowance + prepaid;
    if funded > 0.0 && funded.is_finite() && remaining.is_finite() {
        let balance = Balance {
            remaining: round_2(remaining),
            funded: Some(round_2(funded)),
            spent: Some(round_2((funded - remaining).max(0.0))),
            currency: "USD".to_string(),
            estimated: true,
        };
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "balance".to_string(),
                serde_json::to_value(balance).unwrap_or(Value::Null),
            );
        }
    }
    out
}

/// `/api/oauth/usage -> {five_hour|seven_day: {utilization, resets_at}}`.
pub fn parse_claude_code(
    payload: &Value,
    plan: Option<String>,
    now: Option<DateTime<Utc>>,
    provider: &str,
) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let Some(obj) = payload.as_object() else {
        return unknown(
            provider,
            "usage endpoint returned no object",
            "api",
            "unknown",
        );
    };
    let mut rows = Vec::new();
    for (key, name) in [("five_hour", "5h"), ("seven_day", "week")] {
        let Some(win) = obj.get(key).and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(utilization) = win.get("utilization").and_then(json_num) else {
            continue;
        };
        let resets_at = win.get("resets_at").and_then(parse_iso);
        rows.push(window(name, utilization, resets_at, now));
    }
    if rows.is_empty() {
        return unknown(
            provider,
            "no five_hour/seven_day utilization in the response",
            "api",
            "unknown",
        );
    }
    record(provider, "ok", "api", plan, rows, "", Some(now))
}

/// `/backend-api/wham/usage -> rate_limit.{primary,secondary}_window`.
pub fn parse_codex(payload: &Value, now: Option<DateTime<Utc>>) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let Some(obj) = payload.as_object() else {
        return unknown(
            "codex",
            "usage endpoint returned no object",
            "api",
            "unknown",
        );
    };
    let Some(limit) = obj.get("rate_limit").and_then(|v| v.as_object()) else {
        return unknown(
            "codex",
            "response carries no `rate_limit` object",
            "api",
            "unknown",
        );
    };
    let mut rows = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for key in ["primary_window", "secondary_window"] {
        let Some(win) = limit.get(key).and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(used) = win.get("used_percent").and_then(json_num) else {
            continue;
        };
        let Some(name) = win
            .get("limit_window_seconds")
            .and_then(window_for_duration)
        else {
            continue;
        };
        if !seen.insert(name) {
            continue;
        }
        let mut resets_at = win.get("reset_at").and_then(|v| from_epoch(v, "s"));
        if resets_at.is_none() {
            if let Some(after) = win.get("reset_after_seconds").and_then(json_num) {
                resets_at = add_duration_secs(now, after);
            }
        }
        rows.push(window(name, used, resets_at, now));
    }
    if rows.is_empty() {
        return unknown(
            "codex",
            "no primary/secondary window carried a used_percent",
            "api",
            "unknown",
        );
    }
    let plan = obj.get("plan_type").and_then(|v| v.as_str()).map(scrub);
    record("codex", "ok", "api", plan, rows, "", Some(now))
}

/// Claude Code local fallback: token counts from transcripts within the last 5h.
pub fn parse_claude_local(entries: &[Value], now: Option<DateTime<Utc>>, provider: &str) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let start = now - Duration::hours(5);
    let mut total: i64 = 0;
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let when = obj.get("timestamp").and_then(parse_iso);
        let tokens = obj.get("tokens").and_then(json_num);
        if let (Some(w), Some(t)) = (when, tokens) {
            if w >= start {
                total = total.saturating_add(json_int(&json!(t)));
            }
        }
    }
    let note = format!(
        "usage endpoint unreachable; local transcripts show ~{total} tokens in the last 5h — activity only, not a share of the account limit"
    );
    record(
        provider,
        "estimate",
        "local",
        None,
        vec![],
        &note,
        Some(now),
    )
}

/// Official `agy -p /usage --output-format json` parser.
pub fn parse_antigravity(payload: &Value, now: Option<DateTime<Utc>>, provider: &str) -> Value {
    let now = now.unwrap_or_else(now_utc);
    let is_success = payload.get("status").and_then(|v| v.as_str()) == Some("SUCCESS");
    let command = payload.get("command").and_then(|v| v.as_object());
    let data = command
        .filter(|c| c.get("name").and_then(|v| v.as_str()) == Some("usage"))
        .and_then(|c| c.get("data"))
        .and_then(|v| v.as_object());
    let groups = data
        .and_then(|d| d.get("groups"))
        .and_then(|v| v.as_array());

    let mut parsed: Vec<QuotaGroup> = Vec::new();
    if is_success {
        if let Some(group_list) = groups {
            for group in group_list.iter().take(32) {
                let Some(gobj) = group.as_object() else {
                    continue;
                };
                let Some(gname) = gobj.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let mut windows_map: HashMap<&str, Window> = HashMap::new();
                if let Some(buckets) = gobj.get("buckets").and_then(|v| v.as_array()) {
                    for bucket in buckets.iter().take(32) {
                        let Some(bobj) = bucket.as_object() else {
                            continue;
                        };
                        let name = match bobj.get("window").and_then(|v| v.as_str()) {
                            Some("weekly") => "week",
                            Some("5h") => "5h",
                            _ => continue,
                        };
                        let Some(fraction) = bobj.get("remaining_fraction").and_then(json_num)
                        else {
                            continue;
                        };
                        if !(0.0..=1.0).contains(&fraction) {
                            continue;
                        }
                        let reset_time = bobj.get("reset_time").and_then(parse_iso);
                        windows_map.insert(
                            name,
                            window(name, (1.0 - fraction) * 100.0, reset_time, now),
                        );
                    }
                }
                if !windows_map.is_empty() {
                    let mut wins: Vec<Window> = windows_map.into_values().collect();
                    wins.sort_by_key(|w| window_order(&w.name));
                    parsed.push(QuotaGroup {
                        name: scrub(gname),
                        windows: wins,
                    });
                }
            }
        }
    }

    if parsed.is_empty() {
        return unknown(
            provider,
            "Official agy /usage returned no readable quota groups",
            "cli",
            "unknown",
        );
    }

    let gemini_windows = parsed
        .iter()
        .find(|g| g.name == "Gemini Models")
        .map(|g| g.windows.clone())
        .unwrap_or_default();

    let mut out = record(
        provider,
        "ok",
        "cli",
        None,
        gemini_windows,
        "Meters show Gemini quota; other model groups have separate allowances. Subscription tier is not reported by agy.",
        Some(now),
    );
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "quota_groups".to_string(),
            serde_json::to_value(parsed).unwrap_or_else(|_| Value::Array(vec![])),
        );
    }
    out
}
