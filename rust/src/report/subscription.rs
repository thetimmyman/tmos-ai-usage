//! Observed-activity comparisons and user-entered or receipt-derived subscription prices.
//! These are provisional utilization scores, never validated-task economics.

use crate::collectors::{load_extra_accounts, BUILTIN_IDS};
use crate::definitions::load_definitions;
use crate::pi_activity::{self, PiProviderCounts};
use crate::private_file::{self, LockMode, PrivateFileError, ReadMode};
use crate::report::iso_utc_offset;
use crate::schema::{is_hex64, json_num, parse_iso_str};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_SETTINGS_BYTES: usize = 2 * 1024 * 1024;
const REFERENCE_OBSERVED: &str = "2026-09-24T18:20:00Z";

#[derive(Debug, thiserror::Error)]
pub enum SubscriptionError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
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

fn is_supported_provider(provider: &str) -> bool {
    BUILTIN_IDS.contains(&provider)
        || load_extra_accounts(None).iter().any(|s| s.id == provider)
        || load_definitions(None, &BUILTIN_IDS)
            .0
            .iter()
            .any(|s| s.id == provider)
}

pub fn save_price(
    state_dir: &Path,
    provider: &str,
    price: f64,
    cycle: &str,
    source_kind: &str,
    source_sha256: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), SubscriptionError> {
    if cycle != "month" && cycle != "year" {
        return Err(SubscriptionError::Invalid("unsupported billing cycle"));
    }
    if !is_supported_provider(provider) {
        return Err(SubscriptionError::Invalid("unsupported provider"));
    }
    if !price.is_finite() || price < 0.0 {
        return Err(SubscriptionError::Invalid(
            "price must be a finite nonnegative USD amount",
        ));
    }
    if source_kind != "user" && source_kind != "receipt" {
        return Err(SubscriptionError::Invalid("unsupported price source"));
    }
    if source_kind == "receipt" {
        if !source_sha256.is_some_and(is_hex64) {
            return Err(SubscriptionError::Invalid(
                "receipt-derived price requires a SHA-256 source digest",
            ));
        }
    } else if source_sha256.is_some() {
        return Err(SubscriptionError::Invalid(
            "source digest is only valid for receipt-derived prices",
        ));
    }

    private_file::ensure_private_dir(state_dir)?;
    let _lock =
        private_file::lock_file(&state_dir.join("subscriptions.lock"), LockMode::Exclusive)?;
    let path = state_dir.join("subscriptions.json");
    let mut data: Map<String, Value> =
        match private_file::read_bounded(&path, MAX_SETTINGS_BYTES, ReadMode::Regular) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .ok_or(SubscriptionError::Invalid("invalid subscription settings"))?,
            Err(PrivateFileError::NotFound) => Map::new(),
            Err(err) => return Err(SubscriptionError::File(err)),
        };

    let mut entry = json!({
        "amount_usd": price,
        "cycle": cycle,
        "source_kind": source_kind,
        "recorded_at": iso_utc_offset(now),
    });
    if source_kind == "receipt" {
        if let (Some(map), Some(sha)) = (entry.as_object_mut(), source_sha256) {
            map.insert("source_sha256".to_string(), Value::String(sha.to_string()));
        }
    }
    data.insert(provider.to_string(), entry);
    private_file::write_json_atomic(&path, &Value::Object(data), false)?;
    Ok(())
}

pub fn price_for(
    row: &Value,
    configured: &Map<String, Value>,
    now: DateTime<Utc>,
) -> Option<Value> {
    let provider = row.get("provider")?.as_str()?;

    // A configured entry suppresses quotes/references even if malformed.
    if let Some(raw_entry) = configured.get(provider) {
        let p = raw_entry.as_object()?;
        let total = json_num(p.get("amount_usd")?).filter(|&n| n >= 0.0)?;
        let cycle = p.get("cycle")?.as_str()?;
        if cycle != "month" && cycle != "year" {
            return None;
        }
        let source_kind = match p.get("source_kind") {
            None => "user",
            Some(v) => v.as_str()?,
        };
        if source_kind != "user" && source_kind != "receipt" {
            return None;
        }
        if source_kind == "receipt"
            && !p
                .get("source_sha256")
                .and_then(Value::as_str)
                .is_some_and(is_hex64)
        {
            return None;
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
        return Some(json!({
            "monthly_usd": if cycle == "year" { total / 12.0 } else { total },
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
        if let Some(quote) = row.get("subscription_quote").and_then(Value::as_object) {
            let total = json_num(quote.get("amount_usd")?).filter(|&n| n >= 0.0)?;
            let cycle = quote.get("cycle")?.as_str()?;
            if cycle != "month" && cycle != "year" {
                return None;
            }
            return Some(json!({
                "monthly_usd": if cycle == "year" { total / 12.0 } else { total },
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
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            row.get("plan")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let (ref_usd, ref_url) = reference_price(provider, plan_key)?;
    let age = now - parse_iso_str(REFERENCE_OBSERVED)?;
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

fn has_truthy_economics(row: &Value) -> bool {
    match row.get("economics") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Bool(true)) => true,
    }
}

pub fn attach_with_pi(
    document: &mut Value,
    state_dir: &Path,
    now: DateTime<Utc>,
    pi: &HashMap<String, PiProviderCounts>,
    unfollowed: Option<&str>,
) {
    let configured = private_file::read_bounded(
        &state_dir.join("subscriptions.json"),
        MAX_SETTINGS_BYTES,
        ReadMode::Regular,
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    .and_then(|val| val.as_object().cloned())
    .unwrap_or_default();

    let all_have_econ = document
        .get("providers")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty() && arr.iter().all(has_truthy_economics));
    if let Some(doc_obj) = document.as_object_mut() {
        doc_obj.insert(
            "comparison_mode".to_string(),
            json!(if all_have_econ {
                "validated"
            } else {
                "activity"
            }),
        );
    }

    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    for row in providers.iter_mut() {
        let provider_id = row
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let price = price_for(row, &configured, now);
        let stats = row.get("stats").and_then(Value::as_object);
        let available = stats
            .and_then(|s| s.get("available"))
            .and_then(Value::as_bool)
            == Some(true);
        let total = stats
            .and_then(|s| s.get("totals"))
            .and_then(Value::as_object);
        let mut turns = available
            .then(|| {
                total
                    .and_then(|t| t.get("prompts"))
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                    .filter(|&n| n >= 0)
            })
            .flatten();

        let pi_counts = pi.get(&provider_id);
        let pi_prompts_in_scan = stats
            .and_then(|s| s.get("scan"))
            .and_then(Value::as_object)
            .and_then(|s| s.get("pi_prompts"))
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .filter(|&n| n >= 0);

        let base_src = stats
            .and_then(|s| s.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let base_sess = total
            .and_then(|t| t.get("sessions"))
            .and_then(Value::as_i64)
            .unwrap_or(0);

        let (pi_turns, cli_turns, sessions, source) = if available && pi_prompts_in_scan.is_some() {
            let pt = pi_prompts_in_scan.unwrap_or(0);
            (
                pt,
                turns.map(|t| (t - pt).max(0)),
                Some(base_sess),
                base_src.to_string(),
            )
        } else {
            let pt = pi_counts.map(|c| c.turns as i64).unwrap_or(0);
            if pt > 0 {
                turns = Some(turns.unwrap_or(0).saturating_add(pt));
            }
            let ct = available
                .then(|| total.and_then(|t| t.get("prompts")).and_then(Value::as_i64))
                .flatten();
            let sess = (available || pi_counts.is_some()).then(|| {
                base_sess.saturating_add(pi_counts.map(|c| c.sessions as i64).unwrap_or(0))
            });
            let src = if pt > 0 {
                format!(
                    "{base_src} + {}",
                    pi_activity::display(&pi_activity::sessions_dir())
                )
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

        let coverage_days = stats
            .and_then(|s| s.get("coverage_days"))
            .and_then(Value::as_i64)
            .or_else(|| pi_counts.map(|_| 30));
        let first_date = total
            .and_then(|t| t.get("first_date"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_date = total
            .and_then(|t| t.get("last_date"))
            .cloned()
            .unwrap_or(Value::Null);
        let econ_reason = if has_truthy_economics(row) {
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
                    "window_days": coverage_days.filter(|&d| d != 0),
                    "price": price,
                    "source": source,
                    "first_date": first_date,
                    "last_date": last_date,
                    "reason": reason,
                }),
            );
            obj.insert("economics_reason".to_string(), json!(econ_reason));
        }
    }
}

pub fn attach(document: &mut Value, state_dir: &Path, now: DateTime<Utc>) {
    let pi = pi_activity::scan(None, Some(now));
    let unfollowed = pi_activity::sessions_location().1;
    attach_with_pi(document, state_dir, now, &pi, unfollowed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn ref_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 24, 19, 0, 0).unwrap()
    }

    #[test]
    fn annual_price_override_and_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        save_price(
            dir.path(),
            "opencode-go",
            96.0,
            "year",
            "user",
            None,
            ref_now(),
        )
        .unwrap();
        let mut doc = json!({
            "providers": [{
                "provider": "opencode-go",
                "plan": "OpenCode Go",
                "stats": {"available": true, "coverage_days": 30, "totals": {"prompts": 40}}
            }]
        });
        attach_with_pi(&mut doc, dir.path(), ref_now(), &HashMap::new(), None);
        let a = &doc["providers"][0]["activity"];
        assert_eq!(a["price"]["monthly_usd"], 8.0);
        assert_eq!(a["price"]["estimated"], false);
        assert_eq!(a["observed_turns"], 40);
        assert!(a.get("validated_tasks").is_none());
        assert_eq!(
            fs::metadata(dir.path().join("subscriptions.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn reference_price_exact_tier_boundary_and_cline_quote() {
        let empty = Map::new();
        let obs = parse_iso_str(REFERENCE_OBSERVED).unwrap();
        let claude = price_for(
            &json!({"provider": "claude-code", "plan_tier": "default_claude_max_20x"}),
            &empty,
            obs + Duration::days(30),
        )
        .unwrap();
        assert_eq!(claude["monthly_usd"], 200.0);
        assert!(price_for(
            &json!({"provider": "claude-code", "plan_tier": "default_claude_max_20x"}),
            &empty,
            obs + Duration::days(30) + Duration::seconds(1),
        )
        .is_none());
        assert!(price_for(
            &json!({"provider": "claude-code", "plan": "max"}),
            &empty,
            ref_now(),
        )
        .is_none());

        let quote = price_for(
            &json!({"provider": "clinepass", "subscription_quote": {"amount_usd": 120, "cycle": "year"}}),
            &empty,
            ref_now(),
        )
        .unwrap();
        assert_eq!(quote["monthly_usd"], 10.0);
        assert_eq!(quote["estimated"], true);
    }

    #[test]
    fn invalid_config_entry_never_falls_back_to_reference() {
        let dir = tempfile::tempdir().unwrap();
        for bad_json in [
            r#"{"opencode-go":{"amount_usd":true,"cycle":"month"}}"#,
            r#"{"opencode-go":"not-an-object"}"#,
        ] {
            fs::write(dir.path().join("subscriptions.json"), bad_json).unwrap();
            let mut doc =
                json!({"providers": [{"provider": "opencode-go", "plan": "OpenCode Go"}]});
            attach_with_pi(&mut doc, dir.path(), ref_now(), &HashMap::new(), None);
            assert_eq!(doc["providers"][0]["activity"]["price"], Value::Null);
        }
    }

    #[test]
    fn pi_counts_respect_incomplete_window_and_merged_pi_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let mut pi = HashMap::new();
        pi.insert(
            "codex".to_string(),
            PiProviderCounts {
                turns: 3,
                sessions: 1,
            },
        );
        let mut doc = json!({
            "providers": [
                {"provider": "codex", "stats": {"available": true, "coverage_days": 0, "totals": {"prompts": 2}}},
                {"provider": "antigravity", "stats": {"available": true, "coverage_days": 30, "totals": {"prompts": 10, "sessions": 2}, "scan": {"pi_prompts": 4}}}
            ]
        });
        attach_with_pi(&mut doc, dir.path(), ref_now(), &pi, None);
        assert_eq!(doc["providers"][0]["activity"]["observed_turns"], 5);
        assert_eq!(doc["providers"][0]["activity"]["window_days"], Value::Null);
        assert_eq!(doc["providers"][1]["activity"]["observed_turns"], 10);
        assert_eq!(doc["providers"][1]["activity"]["pi_turns"], 4);
        assert_eq!(doc["providers"][1]["activity"]["cli_turns"], 6);

        // When all providers have economics, comparison_mode switches to validated.
        let mut validated =
            json!({"providers": [{"provider": "codex", "economics": {"validated_tasks": 1}}]});
        attach_with_pi(&mut validated, dir.path(), ref_now(), &HashMap::new(), None);
        assert_eq!(validated["comparison_mode"], "validated");
    }

    #[test]
    fn receipt_price_requires_digest_and_hides_invoice_metadata() {
        let dir = tempfile::tempdir().unwrap();
        assert!(save_price(
            dir.path(),
            "codex",
            12.34,
            "month",
            "receipt",
            None,
            ref_now()
        )
        .is_err());
        assert!(save_price(
            dir.path(),
            "codex",
            12.34,
            "month",
            "receipt",
            Some("bad"),
            ref_now()
        )
        .is_err());
        let digest = "a".repeat(64);
        assert!(save_price(
            dir.path(),
            "codex",
            12.34,
            "month",
            "user",
            Some(&digest),
            ref_now()
        )
        .is_err());
        save_price(
            dir.path(),
            "codex",
            12.34,
            "month",
            "receipt",
            Some(&digest),
            ref_now(),
        )
        .unwrap();

        let stored: Map<String, Value> =
            serde_json::from_slice(&fs::read(dir.path().join("subscriptions.json")).unwrap())
                .unwrap();
        let value = price_for(&json!({"provider": "codex"}), &stored, ref_now()).unwrap();
        assert_eq!(value["source_kind"], "receipt");
        assert_eq!(
            value["basis"],
            "last invoice amount — not guaranteed future charge"
        );
        let exposed = value.to_string().to_ascii_lowercase();
        assert!(!exposed.contains("http") && !exposed.contains('@') && !exposed.contains(&digest));
    }

    #[test]
    fn unknown_is_not_zero_and_invalid_amounts_fail() {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = json!({"providers": [{"provider": "codex", "stats": {"available": false}}]});
        attach_with_pi(&mut doc, dir.path(), ref_now(), &HashMap::new(), None);
        assert_eq!(doc["providers"][0]["activity"]["price"], Value::Null);
        assert_eq!(
            doc["providers"][0]["activity"]["observed_turns"],
            Value::Null
        );

        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(
                save_price(dir.path(), "codex", bad, "month", "user", None, ref_now()).is_err()
            );
        }
        assert!(save_price(
            dir.path(),
            "unknown-provider",
            10.0,
            "month",
            "user",
            None,
            ref_now()
        )
        .is_err());
    }
}
