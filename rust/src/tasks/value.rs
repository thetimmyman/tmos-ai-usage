//! Observed model outcomes and prorated fee-per-validation estimates
//! Cannot publish certified receipts.
use crate::private_file::{read_bounded, PrivateFileError, ReadMode};
use crate::tasks::format::{is_hex64, is_model_name, nullable, parse_utc};
use crate::tasks::TaskError;
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub const MIN_VALIDATED: u64 = 5;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_TURNS: u64 = 1_000_000_000;

#[derive(Deserialize)]
struct Snapshot {
    version: u64,
    start: String,
    end: String,
    activity: Vec<ActivityRow>,
    events: Vec<EventRow>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct ActivityRow {
    provider: String,
    model: String,
    #[serde(deserialize_with = "nullable")]
    turns: Option<u64>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct EventRow {
    task_id: String,
    provider: String,
    model: String,
    started_at: String,
    #[serde(deserialize_with = "nullable")]
    finished_at: Option<String>,
    outcome: String,
    #[serde(deserialize_with = "nullable")]
    validation_kind: Option<String>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Clone)]
struct ModelGroup {
    model: String,
    turns: Option<u64>,
    sample: u64,
    validated: u64,
    allocated_usd: Option<f64>,
}

fn days_in_month(year: i32, month: u32) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 30,
    }
}

pub fn monthly_fraction(mut start: DateTime<Utc>, end: DateTime<Utc>) -> Result<f64, TaskError> {
    let mut fraction = 0.0f64;
    while start < end {
        let days = days_in_month(start.year(), start.month());
        let boundary = Utc
            .with_ymd_and_hms(start.year(), start.month(), 1, 0, 0, 0)
            .single()
            .ok_or(TaskError::InvalidTimestamp)?
            + Duration::days(days);
        let stop = end.min(boundary);
        let secs = (stop - start)
            .num_microseconds()
            .ok_or(TaskError::InvalidTimestamp)? as f64
            / 1_000_000.0;
        fraction += secs / ((days as f64) * 86_400.0);
        start = stop;
    }
    Ok(fraction)
}

fn ratios_json(
    model: Option<&str>,
    providers: Option<usize>,
    turns: Option<u64>,
    sample: u64,
    validated: u64,
    allocated_usd: Option<f64>,
) -> Value {
    let usd_per = (validated > 0)
        .then(|| allocated_usd.map(|a| a / validated as f64))
        .flatten();
    let turns_per = (validated > 0)
        .then(|| turns.map(|t| t as f64 / validated as f64))
        .flatten();
    let mut obj = serde_json::Map::new();
    if let Some(m) = model {
        obj.insert("model".into(), json!(m));
    }
    if let Some(p) = providers {
        obj.insert("providers".into(), json!(p));
    }
    for (k, v) in [
        ("turns", json!(turns)),
        ("sample", json!(sample)),
        ("validated", json!(validated)),
        ("allocated_usd", json!(allocated_usd)),
        ("usd_per_validated", json!(usd_per)),
        ("turns_per_validated", json!(turns_per)),
        ("provisional", json!(validated < MIN_VALIDATED)),
    ] {
        obj.insert(k.into(), v);
    }
    Value::Object(obj)
}

fn valid_kind(outcome: &str, kind: Option<&str>) -> bool {
    match outcome {
        "validated" => matches!(
            kind,
            Some("merged-and-reviewed" | "verified-close" | "audit-upheld")
        ),
        "rejected" => matches!(kind, Some("audit-reopened" | "review-blocked")),
        "abandoned" | "pending" => kind.is_none(),
        _ => false,
    }
}

type ProviderProjections = HashMap<String, (Value, Vec<ModelGroup>)>;

fn project(
    snap: Snapshot,
    prices: &HashMap<String, Option<f64>>,
    now: DateTime<Utc>,
) -> Result<(String, String, ProviderProjections), TaskError> {
    let (start, end) = (parse_utc(&snap.start)?, parse_utc(&snap.end)?);
    if snap.version != 1 || !(start < end && end <= now) || end - start > Duration::days(31) {
        return Err(TaskError::Value("invalid interval"));
    }
    let mut groups: BTreeMap<(String, String), ModelGroup> = BTreeMap::new();
    for row in snap.activity {
        if !prices.contains_key(&row.provider)
            || !is_model_name(&row.model)
            || row.turns.is_some_and(|t| t > MAX_TURNS)
        {
            return Err(TaskError::Value("invalid activity"));
        }
        let key = (row.provider, row.model.clone());
        if groups.contains_key(&key) {
            return Err(TaskError::Value("duplicate activity row"));
        }
        groups.insert(
            key,
            ModelGroup {
                model: row.model,
                turns: row.turns,
                sample: 0,
                validated: 0,
                allocated_usd: None,
            },
        );
    }
    let mut seen = HashSet::with_capacity(snap.events.len());
    for ev in snap.events {
        let started = parse_utc(&ev.started_at)?;
        if !is_hex64(&ev.task_id)
            || !seen.insert(ev.task_id)
            || started > end
            || !valid_kind(&ev.outcome, ev.validation_kind.as_deref())
        {
            return Err(TaskError::Value("invalid outcome"));
        }
        if ev.outcome == "pending" {
            if ev.finished_at.is_some() {
                return Err(TaskError::Value("pending task has finish"));
            }
        } else {
            let fin = parse_utc(
                ev.finished_at
                    .as_deref()
                    .ok_or(TaskError::Value("missing finish"))?,
            )?;
            if !(start.max(started) <= fin && fin <= end) {
                return Err(TaskError::Value("outcome outside interval"));
            }
        }
        let g = groups
            .get_mut(&(ev.provider, ev.model))
            .ok_or(TaskError::Value("outcome model not in activity"))?;
        g.sample += 1;
        g.validated += u64::from(ev.outcome == "validated");
    }

    let fraction = monthly_fraction(start, end)?;
    let mut by_provider = HashMap::new();
    for (provider, fee_opt) in prices {
        let mut rows: Vec<ModelGroup> = groups
            .iter()
            .filter(|((p, _), _)| p == provider)
            .map(|(_, g)| g.clone())
            .collect();
        if rows.is_empty() {
            continue;
        }
        let total_turns = rows
            .iter()
            .try_fold(0u64, |acc, r| r.turns.and_then(|t| acc.checked_add(t)));
        let total_sample: u64 = rows.iter().map(|r| r.sample).sum();
        let total_validated: u64 = rows.iter().map(|r| r.validated).sum();
        let spend = fee_opt.map(|fee| fee * fraction);
        let total_val = ratios_json(
            None,
            None,
            total_turns,
            total_sample,
            total_validated,
            spend,
        );
        let mut model_vals = Vec::with_capacity(rows.len());
        for row in &mut rows {
            let amount = match (spend, *fee_opt, total_turns, row.turns) {
                (Some(s), _, Some(t), Some(rt)) if t > 0 => Some(s * (rt as f64) / (t as f64)),
                (Some(_), Some(0.0), Some(0), _) => Some(0.0),
                _ => None,
            };
            row.allocated_usd = amount;
            model_vals.push(ratios_json(
                Some(&row.model),
                None,
                row.turns,
                row.sample,
                row.validated,
                amount,
            ));
        }
        by_provider.insert(
            provider.clone(),
            (
                json!({
                    "status": "observed",
                    "start": snap.start,
                    "end": snap.end,
                    "total": total_val,
                    "models": model_vals,
                }),
                rows,
            ),
        );
    }
    Ok((snap.start, snap.end, by_provider))
}

fn pooled_models(by_provider: &HashMap<String, (Value, Vec<ModelGroup>)>) -> Vec<Value> {
    let mut grouped: BTreeMap<&str, Vec<&ModelGroup>> = BTreeMap::new();
    for (_, rows) in by_provider.values() {
        for r in rows {
            grouped.entry(r.model.as_str()).or_default().push(r);
        }
    }
    grouped
        .into_iter()
        .map(|(model, entries)| {
            let turns = entries
                .iter()
                .try_fold(0u64, |acc, e| e.turns.and_then(|t| acc.checked_add(t)));
            let sample = entries.iter().map(|e| e.sample).sum();
            let validated = entries.iter().map(|e| e.validated).sum();
            let amount = if entries.iter().any(|e| e.allocated_usd.is_none()) {
                None
            } else {
                Some(entries.iter().filter_map(|e| e.allocated_usd).sum())
            };
            ratios_json(
                Some(model),
                Some(entries.len()),
                turns,
                sample,
                validated,
                amount,
            )
        })
        .collect()
}

fn qualifying_fee(row: &Value) -> Option<f64> {
    let price = row.get("activity")?.get("price")?.as_object()?;
    if !matches!(price.get("source_kind")?.as_str()?, "user" | "receipt") {
        return None;
    }
    let v = price.get("monthly_usd")?;
    (!v.is_boolean())
        .then(|| v.as_f64())
        .flatten()
        .filter(|f| f.is_finite() && *f >= 0.0)
}

pub fn attach_value(document: &mut Value, state_dir: &Path, now: DateTime<Utc>) {
    let prices: HashMap<String, Option<f64>> = document
        .get("providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    r.get("provider")
                        .and_then(Value::as_str)
                        .map(|p| (p.to_string(), qualifying_fee(r)))
                })
                .collect()
        })
        .unwrap_or_default();

    let path = state_dir.join("outcome-events").join("model-outcomes.json");
    let (projected, missing) = match read_bounded(&path, MAX_BYTES, ReadMode::OwnerSnapshot) {
        Ok(raw) => match serde_json::from_slice::<Snapshot>(&raw)
            .map_err(|_| TaskError::InvalidJson)
            .and_then(|s| project(s, &prices, now))
        {
            Ok(p) => (Some(p), "empty"),
            Err(_) => (None, "invalid"),
        },
        Err(PrivateFileError::NotFound) => (None, "missing"),
        Err(_) => (None, "invalid"),
    };

    let outcome_models = match &projected {
        Some((start, end, by_provider)) if !by_provider.is_empty() => json!({
            "status": "observed", "start": start, "end": end,
            "models": pooled_models(by_provider),
        }),
        _ => json!({ "status": missing }),
    };
    if let Some(doc) = document.as_object_mut() {
        doc.insert("outcome_models".into(), outcome_models);
    }
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    for row in providers {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let pid = obj.get("provider").and_then(Value::as_str).unwrap_or("");
        let val = projected
            .as_ref()
            .and_then(|(_, _, m)| m.get(pid))
            .map(|(v, _)| v.clone())
            .unwrap_or_else(|| json!({ "status": missing }));
        obj.insert("outcome_value".into(), val);
    }
}
