use crate::pi_activity;
use crate::schema::{json_num, now_utc, parse_iso_str, read_json};
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::OnceLock;

const REFERENCE_OBSERVED: &str = "2026-09-24T18:20:00Z";

fn sha256_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").expect("valid regex"))
}

fn reference_price(provider: &str, plan_key: &str) -> Option<(f64, &'static str)> {
    match (provider, plan_key) {
        ("claude-code", "default_claude_max_20x") => Some((
            200.0,
            "https://support.claude.com/en/articles/11049741-what-is-the-max-plan",
        )),
        ("claude-code", "default_claude_max_5x") => Some((
            100.0,
            "https://support.claude.com/en/articles/11049741-what-is-the-max-plan",
        )),
        ("command-code", "GOAT") => {
            Some((10.0, "https://commandcode.ai/docs/resources/pricing-limits"))
        }
        ("opencode-go", "OpenCode Go") => Some((10.0, "https://opencode.ai/go")),
        _ => None,
    }
}

fn valid_nonneg_amount(v: &Value) -> Option<f64> {
    let n = json_num(v)?;
    if n >= 0.0 {
        Some(n)
    } else {
        None
    }
}

pub fn price_for(row: &Value, configured: &Map<String, Value>, now: DateTime<Utc>) -> Option<Value> {
    let provider = row.get("provider")?.as_str()?;
    if let Some(p) = configured.get(provider).and_then(|v| v.as_object()) {
        let total = valid_nonneg_amount(p.get("amount_usd")?)?;
        let cycle = p.get("cycle")?.as_str()?;
        if cycle != "month" && cycle != "year" {
            return None;
        }
        let source_kind = p
            .get("source_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("user");
        if source_kind != "user" && source_kind != "receipt" {
            return None;
        }
        if source_kind == "receipt" {
            let digest = p.get("source_sha256").and_then(|v| v.as_str())?;
            if !sha256_re().is_match(digest) {
                return None;
            }
        }
        let (basis, source) = if source_kind == "receipt" {
            (
                "last invoice amount — not guaranteed future charge",
                "Local private invoice receipt",
            )
        } else {
            (
                "user-entered subscription fee",
                "Local subscription settings",
            )
        };
        let monthly_usd = if cycle == "year" { total / 12.0 } else { total };
        return Some(json!({
            "monthly_usd": monthly_usd,
            "amount_usd": total,
            "cycle": cycle,
            "basis": basis,
            "source": source,
            "source_kind": source_kind,
            "estimated": false,
            "recorded_at": p.get("recorded_at").cloned().unwrap_or(Value::Null),
        }));
    }

    if provider == "clinepass" {
        if let Some(quote) = row.get("subscription_quote").and_then(|v| v.as_object()) {
            let total = valid_nonneg_amount(quote.get("amount_usd")?)?;
            let cycle = quote.get("cycle")?.as_str()?;
            if cycle != "month" && cycle != "year" {
                return None;
            }
            let monthly_usd = if cycle == "year" { total / 12.0 } else { total };
            return Some(json!({
                "monthly_usd": monthly_usd,
                "amount_usd": total,
                "cycle": cycle,
                "basis": "provider plan quote — confirm actual fee",
                "source": "Cline plan API (USD cents per seat)",
                "estimated": true,
            }));
        }
    }

    let plan_key = row
        .get("plan_tier")
        .and_then(|v| v.as_str())
        .or_else(|| row.get("plan").and_then(|v| v.as_str()))?;
    let (ref_usd, ref_url) = reference_price(provider, plan_key)?;
    let observed = parse_iso_str(REFERENCE_OBSERVED)?;
    let age = now - observed;
    if age >= Duration::zero() && age <= Duration::days(30) {
        return Some(json!({
            "monthly_usd": ref_usd,
            "amount_usd": ref_usd,
            "cycle": "month",
            "basis": "published price estimate — confirm actual fee",
            "estimated": true,
            "source": ref_url,
            "observed_at": REFERENCE_OBSERVED,
        }));
    }
    None
}

/// Attach `comparison_mode`, `activity`, and `economics_reason` matching `subscription_value.py::attach`.
pub fn attach_subscription_value(document: &mut Value, state_dir: &Path, now: Option<DateTime<Utc>>) {
    let now = now.unwrap_or_else(now_utc);
    let configured = read_json(&state_dir.join("subscriptions.json"))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let pi = pi_activity::scan(None, Some(now));
    let unfollowed = pi_activity::sessions_location().1;

    let all_have_econ = document
        .get("providers")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty() && arr.iter().all(|r| r.get("economics").is_some_and(|e| !e.is_null())));

    if let Some(doc_obj) = document.as_object_mut() {
        doc_obj.insert(
            "comparison_mode".to_string(),
            Value::String(if all_have_econ { "validated" } else { "activity" }.to_string()),
        );
    }

    let Some(providers) = document
        .get_mut("providers")
        .and_then(|v| v.as_array_mut())
    else {
        return;
    };

    for row in providers.iter_mut() {
        let provider_id = row
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let price = price_for(row, &configured, now);
        let stats = row.get("stats").and_then(|v| v.as_object());
        let available = stats
            .and_then(|s| s.get("available"))
            .and_then(|v| v.as_bool())
            == Some(true);
        let total = stats.and_then(|s| s.get("totals")).and_then(|v| v.as_object());
        let mut turns: Option<i64> = if available {
            total
                .and_then(|t| t.get("prompts"))
                .filter(|v| !v.is_boolean())
                .and_then(|v| v.as_i64())
                .filter(|&n| n >= 0)
        } else {
            None
        };

        let pi_counts = pi.get(&provider_id);
        let scan = stats.and_then(|s| s.get("scan")).and_then(|v| v.as_object());
        let pi_prompts_in_scan = scan
            .and_then(|s| s.get("pi_prompts"))
            .filter(|v| !v.is_boolean())
            .and_then(|v| v.as_i64())
            .filter(|&n| n >= 0);
        let merged = available && pi_prompts_in_scan.is_some();

        let (pi_turns, cli_turns, sessions, source) = if merged {
            let pt = pi_prompts_in_scan.unwrap_or(0);
            let ct = turns.map(|t| (t - pt).max(0));
            let sess = total
                .and_then(|t| t.get("sessions"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let src = stats
                .and_then(|s| s.get("source"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            (pt, ct, Some(sess), src)
        } else {
            let pt = pi_counts.map(|c| c.turns as i64).unwrap_or(0);
            if pt > 0 {
                turns = Some(turns.unwrap_or(0) + pt);
            }
            let ct = if available {
                total.and_then(|t| t.get("prompts")).and_then(|v| v.as_i64())
            } else {
                None
            };
            let sess = if available || pi_counts.is_some() {
                let base_sess = total
                    .and_then(|t| t.get("sessions"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                Some(base_sess + pi_counts.map(|c| c.sessions as i64).unwrap_or(0))
            } else {
                None
            };
            let base_src = stats
                .and_then(|s| s.get("source"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let src = if pt > 0 {
                format!("{base_src} + {}", pi_activity::display(&pi_activity::sessions_dir()))
            } else {
                base_src.to_string()
            };
            (pt, ct, sess, src)
        };

        let mut reason = if price.is_none() {
            "Set your subscription price in this provider tab.".to_string()
        } else if turns.is_none() {
            "No observed local turns available.".to_string()
        } else {
            "Provisional: observed local turns / monthly subscription fee; incomplete harness coverage. Not task quality or cost per completed task.".to_string()
        };
        if let Some(setting) = unfollowed {
            if pi_activity::is_pi_aliased_provider(&provider_id) {
                reason.push(' ');
                reason.push_str(&pi_activity::unfollowed_note(setting));
            }
        }

        let mut coverage_days = stats.and_then(|s| s.get("coverage_days")).and_then(|v| v.as_i64());
        if coverage_days.is_none() && pi_counts.is_some() {
            coverage_days = Some(30);
        }
        let window_days = coverage_days.filter(|&d| d != 0);

        let first_date = total
            .and_then(|t| t.get("first_date"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_date = total
            .and_then(|t| t.get("last_date"))
            .cloned()
            .unwrap_or(Value::Null);

        let has_econ = row.get("economics").is_some_and(|e| !e.is_null());
        let econ_reason = if has_econ {
            "Validated outcome and recognized-spend receipts connected."
        } else {
            "Validated task outcomes and matched recognized spend are not connected. Request success does not establish task validation."
        };

        if let Some(obj) = row.as_object_mut() {
            obj.insert(
                "activity".to_string(),
                json!({
                    "observed_turns": turns,
                    "pi_turns": pi_turns,
                    "cli_turns": cli_turns,
                    "observed_sessions": sessions,
                    "window_days": window_days,
                    "price": price,
                    "source": source,
                    "first_date": first_date,
                    "last_date": last_date,
                    "reason": reason,
                }),
            );
            obj.insert(
                "economics_reason".to_string(),
                Value::String(econ_reason.to_string()),
            );
        }
    }
}

// ------------------------------------------------------------------ Value.js Ranking Parity

#[derive(Debug, Clone, PartialEq)]
pub struct RankedProvider {
    pub id: String,
    pub name: String,
    pub ranking_metric: String,
    pub value_status: String,
    pub value_score: Option<f64>,
    pub tasks_per_dollar: Option<f64>,
    pub value_rank: Option<usize>,
    pub value_label: String,
}

fn provider_display_name(provider: &Value) -> String {
    let id = provider
        .get("id")
        .or_else(|| provider.get("provider"))
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    if let Some(name) = provider.get("name").and_then(|v| v.as_str()) {
        return name.to_string();
    }
    match id {
        "claude-code" => "Claude Code".to_string(),
        "codex" => "Codex".to_string(),
        "clinepass" => "ClinePass".to_string(),
        "command-code" => "Command Code".to_string(),
        "opencode-go" => "OpenCode Go".to_string(),
        "antigravity" => "Google AI / Antigravity".to_string(),
        _ => provider
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string(),
    }
}

/// Exact port of `Value.js::rankProviders(providers, context)`.
pub fn rank_providers(providers: &[Value], context: Option<&Value>) -> Vec<RankedProvider> {
    let ctx_period = context
        .and_then(|c| c.get("period"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let ctx_cohort = context
        .and_then(|c| c.get("cohort"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    let mut rows: Vec<RankedProvider> = providers
        .iter()
        .map(|p| {
            let id = p
                .get("id")
                .or_else(|| p.get("provider"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let name = provider_display_name(p);
            let e = p.get("economics").and_then(|v| v.as_object());

            let valid = if let (Some(cp), Some(cc), Some(e)) = (ctx_period, ctx_cohort, e) {
                let period_ok = e.get("period").and_then(|v| v.as_str()) == Some(cp);
                let cohort_ok = e.get("cohort").and_then(|v| v.as_str()) == Some(cc);
                let cov_ok = e.get("coverage_complete").and_then(|v| v.as_bool()) == Some(true);
                let ev_ok = e.get("evidence_verified").and_then(|v| v.as_bool()) == Some(true);
                let out_sha = e
                    .get("outcomes_sha256")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| sha256_re().is_match(s));
                let sp_sha = e
                    .get("spend_sha256")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| sha256_re().is_match(s));
                let basis_ok = e.get("spend_basis").and_then(|v| v.as_str())
                    == Some("recognized_subscription_and_metered_usd");
                let spend_ok = e
                    .get("spend_usd")
                    .and_then(json_num)
                    .is_some_and(|s| s >= 0.0);
                let tasks_ok = e
                    .get("validated_tasks")
                    .and_then(json_num)
                    .is_some_and(|t| t >= 0.0 && t.floor() == t);
                period_ok
                    && cohort_ok
                    && cov_ok
                    && ev_ok
                    && out_sha
                    && sp_sha
                    && basis_ok
                    && spend_ok
                    && tasks_ok
            } else {
                false
            };

            let spend = e
                .and_then(|o| o.get("spend_usd"))
                .and_then(json_num)
                .unwrap_or(0.0);
            let tasks = e
                .and_then(|o| o.get("validated_tasks"))
                .and_then(json_num)
                .unwrap_or(0.0);

            let mut value_status = if valid {
                if spend == 0.0 {
                    "free"
                } else {
                    "ranked"
                }
            } else {
                "unranked"
            };
            let mut tpd = if valid && spend > 0.0 {
                Some(tasks / spend)
            } else {
                None
            };
            let value_score = tpd;
            if tpd.is_some_and(|v| !v.is_finite()) {
                value_status = "unranked";
                tpd = None;
            }
            let value_label = if value_status == "free" {
                "Free".to_string()
            } else {
                "Unranked".to_string()
            };

            RankedProvider {
                id,
                name,
                ranking_metric: "validated".to_string(),
                value_status: value_status.to_string(),
                value_score,
                tasks_per_dollar: tpd,
                value_rank: None,
                value_label,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        let group = |s: &str| match s {
            "ranked" => 0,
            "free" => 1,
            _ => 2,
        };
        group(&a.value_status)
            .cmp(&group(&b.value_status))
            .then_with(|| {
                if a.value_status == "ranked" {
                    let av = a.tasks_per_dollar.unwrap_or(0.0);
                    let bv = b.tasks_per_dollar.unwrap_or(0.0);
                    bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut previous: Option<f64> = None;
    let mut rank: usize = 0;
    for (idx, row) in rows.iter_mut().enumerate() {
        if row.value_status != "ranked" {
            continue;
        }
        if row.tasks_per_dollar != previous {
            rank = idx + 1;
        }
        row.value_rank = Some(rank);
        row.value_label = format!("#{rank}");
        previous = row.tasks_per_dollar;
    }
    rows
}

/// Exact port of `Value.js::rankActivity(providers)`.
pub fn rank_activity(providers: &[Value]) -> Vec<RankedProvider> {
    let mut rows: Vec<RankedProvider> = providers
        .iter()
        .map(|p| {
            let id = p
                .get("id")
                .or_else(|| p.get("provider"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let name = provider_display_name(p);
            let a = p.get("activity").and_then(|v| v.as_object());
            let price = a.and_then(|o| o.get("price")).and_then(|v| v.as_object());
            let n = a.and_then(|o| o.get("observed_turns")).and_then(json_num);
            let window_days = a
                .and_then(|o| o.get("window_days"))
                .and_then(|v| v.as_i64());
            let monthly_usd = price.and_then(|pr| pr.get("monthly_usd")).and_then(json_num);

            let valid = n.is_some_and(|v| v >= 0.0 && v.floor() == v)
                && window_days == Some(30)
                && monthly_usd.is_some_and(|m| m >= 0.0);

            let mut value_status = if valid {
                if monthly_usd.unwrap_or(0.0) > 0.0 {
                    "provisional"
                } else {
                    "free"
                }
            } else {
                "unranked"
            };
            let mut value_score = if valid && monthly_usd.unwrap_or(0.0) > 0.0 {
                Some(n.unwrap_or(0.0) / monthly_usd.unwrap_or(1.0))
            } else {
                None
            };
            if value_score.is_some_and(|v| !v.is_finite()) {
                value_status = "unranked";
                value_score = None;
            }
            let value_label = if value_status == "free" {
                "Free*".to_string()
            } else if monthly_usd.is_none() {
                "Set price".to_string()
            } else {
                "No activity".to_string()
            };

            RankedProvider {
                id,
                name,
                ranking_metric: "activity".to_string(),
                value_status: value_status.to_string(),
                value_score,
                tasks_per_dollar: None,
                value_rank: None,
                value_label,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        let group = |s: &str| match s {
            "provisional" => 0,
            "free" => 1,
            _ => 2,
        };
        group(&a.value_status)
            .cmp(&group(&b.value_status))
            .then_with(|| {
                let av = a.value_score.unwrap_or(0.0);
                let bv = b.value_score.unwrap_or(0.0);
                bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut previous: Option<f64> = None;
    let mut rank: usize = 0;
    for (idx, row) in rows.iter_mut().enumerate() {
        if row.value_status != "provisional" {
            continue;
        }
        if row.value_score != previous {
            rank = idx + 1;
        }
        row.value_rank = Some(rank);
        row.value_label = format!("#{rank}*");
        previous = row.value_score;
    }
    rows
}

/// Tightest remaining headroom across providers (`Model.js::tightest`).
pub fn tightest_headroom(providers: &[Value]) -> Option<(String, String, f64)> {
    let mut best: Option<(String, String, f64)> = None;
    for p in providers {
        let pid = p
            .get("provider")
            .or_else(|| p.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let Some(windows) = p.get("windows").and_then(|v| v.as_array()) else {
            continue;
        };
        for w in windows {
            let Some(wname) = w.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(rem) = w.get("remaining_pct").and_then(json_num) else {
                continue;
            };
            if rem < 0.0 {
                continue;
            }
            if best.as_ref().is_none_or(|(_, _, prev)| rem < *prev) {
                best = Some((pid.to_string(), wname.to_string(), rem));
            }
        }
    }
    best
}

pub fn headroom_tone(remaining_pct: f64, warn_pct: f64, low_pct: f64) -> &'static str {
    if remaining_pct < 0.0 {
        "muted"
    } else if remaining_pct <= low_pct {
        "urgent"
    } else if remaining_pct <= warn_pct {
        "warn"
    } else {
        "ok"
    }
}
