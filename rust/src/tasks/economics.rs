//! Allowlisted economics projections and content-addressed leaf verification
//! (ports `verify_leaf`, `economics_projection`, and the `economics.json` block of `attach_local`).
use crate::private_file::{read_bounded, ReadMode};
use crate::tasks::format::{is_context_value, is_hex64, sha256_hex, ExactDecimal};
use crate::tasks::TaskError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

pub const SPEND_BASIS: &str = "recognized_subscription_and_metered_usd";
pub const MAX_EVIDENCE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EconomicsContext {
    pub period: String,
    pub cohort: String,
}

#[derive(Deserialize)]
struct ProviderRefs {
    outcomes_sha256: String,
    spend_sha256: String,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct OutcomeTaskRow {
    id: String,
    status: String,
    turns: u64,
    reworked: bool,
    evidence_sha256: String,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct OutcomeReceipt {
    period: String,
    cohort: String,
    provider: String,
    coverage_complete: bool,
    population_task_ids: Vec<String>,
    tasks: Vec<OutcomeTaskRow>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct SpendCharge {
    id: String,
    recognized_usd: Value,
    evidence_sha256: String,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct SpendReceipt {
    period: String,
    cohort: String,
    provider: String,
    coverage_complete: bool,
    basis: String,
    charges: Vec<SpendCharge>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

fn read_checked_leaf(state_dir: &Path, digest: &str) -> Result<Vec<u8>, TaskError> {
    if !is_hex64(digest) {
        return Err(TaskError::Economics("invalid leaf evidence reference"));
    }
    // The checksum vouches for the content, so the file may have ordinary rights.
    let raw = read_bounded(
        &state_dir.join("evidence").join(format!("{digest}.json")),
        MAX_EVIDENCE_BYTES,
        ReadMode::Regular,
    )
    .map_err(|_| TaskError::Economics("leaf evidence missing or unsafe"))?;
    if raw.is_empty() || sha256_hex(&raw) != digest {
        return Err(TaskError::Economics("leaf evidence missing or changed"));
    }
    Ok(raw)
}

pub fn verify_leaf(state_dir: &Path, digest: &str) -> Result<(), TaskError> {
    let raw = read_checked_leaf(state_dir, digest)?;
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&raw) else {
        return Ok(());
    };
    if let Some(v) = obj.get("source_ledger_sha256") {
        let s = v
            .as_str()
            .ok_or(TaskError::Economics("invalid leaf evidence reference"))?;
        read_checked_leaf(state_dir, s)?;
    }
    if let Some(v) = obj.get("validation_evidence_sha256") {
        for item in v
            .as_array()
            .ok_or(TaskError::Economics("invalid leaf evidence reference"))?
        {
            let s = item
                .as_str()
                .ok_or(TaskError::Economics("invalid leaf evidence reference"))?;
            read_checked_leaf(state_dir, s)?;
        }
    }
    if let Some(v) = obj.get("allocations") {
        for item in v
            .as_array()
            .ok_or(TaskError::Economics("invalid leaf evidence reference"))?
        {
            let s = item
                .as_object()
                .and_then(|o| o.get("source_sha256"))
                .and_then(Value::as_str)
                .ok_or(TaskError::Economics("invalid leaf evidence reference"))?;
            read_checked_leaf(state_dir, s)?;
        }
    }
    Ok(())
}

pub fn economics_projection(
    state_dir: &Path,
    refs: &Value,
    context: &EconomicsContext,
    provider: &str,
) -> Result<Value, TaskError> {
    let refs: ProviderRefs = serde_json::from_value(refs.clone())
        .map_err(|_| TaskError::Economics("invalid evidence reference"))?;
    let outcome: OutcomeReceipt =
        serde_json::from_slice(&read_checked_leaf(state_dir, &refs.outcomes_sha256)?)
            .map_err(|_| TaskError::Economics("invalid outcome receipt"))?;
    let spend: SpendReceipt =
        serde_json::from_slice(&read_checked_leaf(state_dir, &refs.spend_sha256)?)
            .map_err(|_| TaskError::Economics("invalid spend receipt"))?;

    let scope_ok = |p: &str, c: &str, prov: &str, complete: bool| {
        p == context.period && c == context.cohort && prov == provider && complete
    };
    if !scope_ok(
        &outcome.period,
        &outcome.cohort,
        &outcome.provider,
        outcome.coverage_complete,
    ) || !scope_ok(
        &spend.period,
        &spend.cohort,
        &spend.provider,
        spend.coverage_complete,
    ) {
        return Err(TaskError::Economics(
            "evidence scope or completeness mismatch",
        ));
    }

    let task_ids: HashSet<&str> = outcome.tasks.iter().map(|t| t.id.as_str()).collect();
    let expected_ids: HashSet<&str> = outcome
        .population_task_ids
        .iter()
        .map(String::as_str)
        .collect();
    if task_ids.len() != outcome.tasks.len()
        || expected_ids.len() != outcome.population_task_ids.len()
        || task_ids != expected_ids
    {
        return Err(TaskError::Economics(
            "incomplete or duplicated task population",
        ));
    }

    let (mut validated, mut failed, mut rework, mut turns) = (0u64, 0u64, 0u64, 0u64);
    for t in &outcome.tasks {
        if !matches!(t.status.as_str(), "validated" | "failed" | "abandoned") {
            return Err(TaskError::Economics("unfinished task population"));
        }
        verify_leaf(state_dir, &t.evidence_sha256)?;
        validated += u64::from(t.status == "validated");
        failed += u64::from(t.status == "failed");
        rework += u64::from(t.reworked);
        turns = turns
            .checked_add(t.turns)
            .ok_or(TaskError::Economics("invalid task metrics"))?;
    }

    if spend.basis != SPEND_BASIS || spend.charges.is_empty() {
        return Err(TaskError::Economics(
            "invalid spend basis or missing charges",
        ));
    }
    let mut charge_ids = HashSet::with_capacity(spend.charges.len());
    let mut total_spend = ExactDecimal::zero();
    for c in &spend.charges {
        if !charge_ids.insert(c.id.as_str()) {
            return Err(TaskError::Economics("duplicate spend receipts"));
        }
        let num = c
            .recognized_usd
            .as_number()
            .filter(|n| n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0))
            .ok_or(TaskError::Economics("invalid spend evidence"))?;
        verify_leaf(state_dir, &c.evidence_sha256)?;
        let dec = ExactDecimal::parse_nonneg(&num.to_string())
            .map_err(|_| TaskError::Economics("invalid spend evidence"))?;
        total_spend = total_spend.add(&dec, 0);
    }

    Ok(json!({
        "period": context.period,
        "cohort": context.cohort,
        "coverage_complete": true,
        "evidence_verified": true,
        "outcomes_sha256": refs.outcomes_sha256,
        "spend_sha256": refs.spend_sha256,
        "validated_tasks": validated,
        "reworked_tasks": rework,
        "turns": turns,
        "failed_tasks": failed,
        "spend_basis": SPEND_BASIS,
        "spend_usd": total_spend.to_f64().map_err(|_| TaskError::Economics("non-finite spend"))?,
    }))
}

pub fn attach_economics(document: &mut Value, state_dir: &Path) {
    let Ok(raw) = read_bounded(
        &state_dir.join("economics.json"),
        MAX_EVIDENCE_BYTES,
        ReadMode::Regular,
    ) else {
        return;
    };
    let Ok(Value::Object(ev)) = serde_json::from_slice::<Value>(&raw) else {
        return;
    };
    let Some(ctx_obj) = ev.get("context").and_then(Value::as_object) else {
        return;
    };
    let (Some(period), Some(cohort)) = (
        ctx_obj.get("period").and_then(Value::as_str),
        ctx_obj.get("cohort").and_then(Value::as_str),
    ) else {
        return;
    };
    if !is_context_value(period) || !is_context_value(cohort) {
        return;
    }
    let providers_refs = match ev.get("providers") {
        None => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return,
    };
    let ctx = EconomicsContext {
        period: period.to_string(),
        cohort: cohort.to_string(),
    };
    if let Some(doc) = document.as_object_mut() {
        doc.insert("economics_context".to_string(), json!(&ctx));
    }
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    let empty = json!({});
    for row in providers {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let Some(pid) = obj.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let refs = providers_refs.and_then(|m| m.get(pid)).unwrap_or(&empty);
        let val = economics_projection(state_dir, refs, &ctx, pid).unwrap_or(Value::Null);
        obj.insert("economics".to_string(), val);
    }
}
