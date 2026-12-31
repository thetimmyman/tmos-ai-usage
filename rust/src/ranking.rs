use crate::schema::{is_hex64, json_num};
use serde_json::Value;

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

fn non_empty_str<'a>(obj: &'a Value, primary: &str, fallback: &str) -> &'a str {
    obj.get(primary)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get(fallback)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("?")
}

fn provider_display_name(provider: &Value) -> String {
    let id = non_empty_str(provider, "id", "provider");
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
            let id = non_empty_str(p, "id", "provider").to_string();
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
                    .is_some_and(is_hex64);
                let sp_sha = e
                    .get("spend_sha256")
                    .and_then(|v| v.as_str())
                    .is_some_and(is_hex64);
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
            let mut value_score = tpd;
            if tpd.is_some_and(|v| !v.is_finite()) {
                value_status = "unranked";
                tpd = None;
                value_score = None;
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
            let id = non_empty_str(p, "id", "provider").to_string();
            let name = provider_display_name(p);
            let a = p.get("activity").and_then(|v| v.as_object());
            let price = a.and_then(|o| o.get("price")).and_then(|v| v.as_object());
            let n = a.and_then(|o| o.get("observed_turns")).and_then(json_num);
            let window_days = a
                .and_then(|o| o.get("window_days"))
                .and_then(|v| v.as_i64());
            let monthly_usd = price
                .and_then(|pr| pr.get("monthly_usd"))
                .and_then(json_num);

            let has_turns = n.is_some_and(|v| v >= 0.0 && v.floor() == v);
            let has_price = monthly_usd.is_some_and(|m| m >= 0.0);
            let valid = has_turns && window_days == Some(30) && has_price;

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
                "Free*"
            } else if !has_price {
                "Set price"
            } else if !has_turns {
                "No local turns"
            } else if window_days != Some(30) {
                "Partial history"
            } else {
                "Unranked"
            }
            .to_string();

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
        let pid = non_empty_str(p, "provider", "id");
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
