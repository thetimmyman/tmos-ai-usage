//! Opt-in strict comparison publisher, with invoice
//! normalization.
use crate::private_file::{
    check_dir, current_euid, ensure_dir, ensure_private_dir, lock_file, read_private_bounded,
    write_atomic, LockMode, PrivateFileError,
};
use crate::tasks::economics::{
    economics_projection, EconomicsContext, MAX_EVIDENCE_BYTES, SPEND_BASIS,
};
use crate::tasks::format::{
    format_utc_z, is_context_value, is_supported_provider, millionths_to_f64, now_utc_micros,
    parse_utc, parse_utc_field, py_json_bytes, sha256_hex, ExactDecimal,
};
use crate::tasks::ingest::{self, LedgerCheck};
use crate::tasks::ledger::{self, TaskRecord, TaskStatus};
use crate::tasks::TaskError;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const DECIMAL_PREC: usize = 50;

#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub state_dir: PathBuf,
    pub start: String,
    pub end: String,
    pub period: String,
    pub cohort: String,
    pub providers: Vec<String>,
    pub attest_complete: bool,
    pub attested_by: Option<String>,
}

#[derive(Deserialize)]
struct BillingLedger {
    version: u64,
    invoices: Vec<Value>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

struct NormalizedInvoice {
    id: String,
    paid_cents: u64,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    start_iso: String,
    end_iso: String,
    source_sha256: String,
}

fn current_username() -> Result<String, TaskError> {
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(v) = env::var(var) {
            if !v.trim().is_empty() {
                return Ok(v);
            }
        }
    }
    let euid = current_euid()
        .map_err(|_| TaskError::Publish("invalid attestor"))?
        .to_string();
    let passwd =
        fs::read_to_string("/etc/passwd").map_err(|_| TaskError::Publish("invalid attestor"))?;
    for line in passwd.lines() {
        let mut parts = line.split(':');
        if let (Some(name), Some(_), Some(uid)) = (parts.next(), parts.next(), parts.next()) {
            if uid == euid && !name.trim().is_empty() {
                return Ok(name.to_string());
            }
        }
    }
    Err(TaskError::Publish("invalid attestor"))
}

fn normalize_invoice(raw_val: &Value) -> Result<NormalizedInvoice, TaskError> {
    let inv = crate::report::billing::normalize(raw_val)
        .map_err(|_| TaskError::Publish("billing invoice is malformed"))?;
    let (Some(start), Some(end), Some(start_iso), Some(end_iso)) = (
        inv.service_start,
        inv.service_end,
        inv.service_start_iso,
        inv.service_end_iso,
    ) else {
        return Err(TaskError::Publish("invoice has unknown service interval"));
    };
    Ok(NormalizedInvoice {
        id: inv.id,
        paid_cents: inv.paid_cents,
        start,
        end,
        start_iso,
        end_iso,
        source_sha256: inv.source_sha256,
    })
}

fn read_nonempty_private(path: &Path) -> Result<Vec<u8>, TaskError> {
    let raw = read_private_bounded(path, MAX_EVIDENCE_BYTES)
        .map_err(|_| TaskError::Publish("source evidence must be a private regular file"))?;
    if raw.is_empty() {
        return Err(TaskError::Publish("source evidence cannot be empty"));
    }
    Ok(raw)
}

fn add_leaf(leaves: &mut BTreeMap<String, Vec<u8>>, raw: Vec<u8>) -> Result<String, TaskError> {
    let digest = sha256_hex(&raw);
    if leaves.get(&digest).is_some_and(|old| old != &raw) {
        return Err(TaskError::Publish("content-address collision"));
    }
    leaves.insert(digest.clone(), raw);
    Ok(digest)
}

fn select_outcomes<'a>(
    ledger: &'a ledger::Ledger,
    provider: &str,
    cohort: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<(&'a str, &'a TaskRecord)>, TaskError> {
    let mut selected = Vec::new();
    for (hash, task) in &ledger.tasks {
        if task.provider != provider || task.cohort != cohort {
            continue;
        }
        let started = parse_utc(&task.started_at)?;
        if !(started >= start && started < end) {
            continue;
        }
        if parse_utc(&task.last_event_at)? >= end {
            return Err(TaskError::Publish(
                "outcome task changed after comparison end; current state is not historical",
            ));
        }
        if task.status == TaskStatus::Pending {
            return Err(TaskError::Publish(
                "cohort includes pending task; outcomes are incomplete",
            ));
        }
        selected.push((hash.as_str(), task));
    }
    if selected.is_empty() {
        return Err(TaskError::NoObservedTasks(provider.to_string()));
    }
    Ok(selected)
}

fn read_billing(
    state_dir: &Path,
    rows: &[Value],
    provider: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    owners: &mut HashMap<String, String>,
) -> Result<Vec<(NormalizedInvoice, Vec<u8>)>, TaskError> {
    let (mut ids, mut ev_ids, mut out) = (HashSet::new(), HashSet::new(), Vec::new());
    for source in rows {
        let obj = source
            .as_object()
            .ok_or(TaskError::Publish("billing ledger has malformed invoice"))?;
        if obj.get("provider").and_then(Value::as_str) != Some(provider) {
            continue;
        }
        let inv = normalize_invoice(source)?;
        if !ids.insert(inv.id.clone()) || !ev_ids.insert(inv.source_sha256.clone()) {
            return Err(TaskError::Publish(
                "duplicate invoice or duplicate evidence for provider",
            ));
        }
        if owners
            .get(&inv.source_sha256)
            .is_some_and(|o| o != provider)
        {
            return Err(TaskError::Publish(
                "one invoice evidence leaf cannot be attributed to multiple providers",
            ));
        }
        owners.insert(inv.source_sha256.clone(), provider.to_string());
        let raw =
            read_nonempty_private(&state_dir.join("billing-evidence").join(&inv.source_sha256))?;
        if sha256_hex(&raw) != inv.source_sha256 {
            return Err(TaskError::Publish("billing source evidence hash mismatch"));
        }
        out.push((inv, raw));
    }
    if out.is_empty() {
        return Err(TaskError::Publish("no billing invoices for provider"));
    }
    let mut intervals: Vec<_> = out.iter().map(|(r, _)| (r.start, r.end)).collect();
    intervals.sort();
    let mut cursor = start;
    for (a, b) in intervals {
        if b <= cursor {
            continue;
        }
        if a > cursor {
            break;
        }
        cursor = cursor.max(b);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        return Err(TaskError::Publish(
            "known service intervals have a gap or do not cover the full comparison period",
        ));
    }
    Ok(out)
}

struct PublishScope<'a> {
    provider: &'a str,
    cohort: &'a str,
    period: &'a str,
    actor: &'a str,
    now: DateTime<Utc>,
}

fn build_outcome_receipt(
    leaves: &mut BTreeMap<String, Vec<u8>>,
    state_dir: &Path,
    scope: &PublishScope<'_>,
    tasks: &[(&str, &TaskRecord)],
    ledger_raw: &[u8],
) -> Result<Value, TaskError> {
    let ledger_digest = add_leaf(leaves, ledger_raw.to_vec())?;
    let mut projected = Vec::with_capacity(tasks.len());
    let mut pop_ids = Vec::with_capacity(tasks.len());
    for &(hash, task) in tasks {
        let mut proofs = Vec::with_capacity(task.validation_evidence.len());
        for proof_hash in &task.validation_evidence {
            let raw = read_nonempty_private(
                &state_dir
                    .join("outcome-ledger.json.evidence")
                    .join(format!("{proof_hash}.bin")),
            )?;
            if sha256_hex(&raw) != *proof_hash {
                return Err(TaskError::Publish(
                    "outcome semantic evidence hash mismatch",
                ));
            }
            proofs.push(add_leaf(leaves, raw)?);
        }
        let leaf = json!({
            "schema_version": 1, "task_id_sha256": hash, "provider": scope.provider, "cohort": scope.cohort,
            "started_at": task.started_at, "last_event_at": task.last_event_at,
            "status": task.status.as_str(), "turns": task.turns, "errors": task.errors,
            "reopened_count": task.reopened_count, "validation_evidence_sha256": proofs,
            "source_ledger_sha256": ledger_digest,
        });
        let leaf_hash = add_leaf(leaves, py_json_bytes(&leaf, true)?)?;
        projected.push(json!({
            "id": hash, "status": task.status.as_str(), "turns": task.turns,
            "reworked": task.reopened_count > 0, "evidence_sha256": leaf_hash,
        }));
        pop_ids.push(hash.to_string());
    }
    pop_ids.sort();
    Ok(json!({
        "period": scope.period, "cohort": scope.cohort, "provider": scope.provider, "coverage_complete": true,
        "population_task_ids": pop_ids, "tasks": projected,
        "producer_attestation": {
            "explicit_complete_flag": true, "attested_by": scope.actor, "attested_at": format_utc_z(scope.now),
            "scope": "all registered tasks matching provider/cohort/start interval; operator asserts population completeness",
            "limitations": "hashes establish snapshot integrity; they cannot establish task quality or prove omitted work does not exist",
        }
    }))
}

fn build_spend_receipt(
    leaves: &mut BTreeMap<String, Vec<u8>>,
    scope: &PublishScope<'_>,
    interval: (DateTime<Utc>, DateTime<Utc>),
    invoices: Vec<(NormalizedInvoice, Vec<u8>)>,
    billing_raw: &[u8],
) -> Result<Value, TaskError> {
    let (start, end) = interval;
    let ledger_digest = add_leaf(leaves, billing_raw.to_vec())?;
    let mut allocations = Vec::new();
    let mut exact_total = ExactDecimal::zero();
    for (row, raw) in invoices {
        let overlap = end.min(row.end) - start.max(row.start);
        if overlap <= Duration::zero() {
            continue;
        }
        let overlap_us = overlap
            .num_microseconds()
            .and_then(|v| u128::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or(TaskError::Publish("invalid service overlap"))?;
        let total_us = (row.end - row.start)
            .num_microseconds()
            .and_then(|v| u128::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or(TaskError::Publish("invalid service duration"))?;
        let alloc =
            ExactDecimal::from_cents_ratio(row.paid_cents, overlap_us, total_us, DECIMAL_PREC)?;
        exact_total = exact_total.add(&alloc, DECIMAL_PREC);
        if add_leaf(leaves, raw)? != row.source_sha256 {
            return Err(TaskError::Publish("billing source evidence changed"));
        }
        allocations.push(json!({
            "invoice_id_sha256": sha256_hex(format!("{}:{}", scope.provider, row.id).as_bytes()),
            "source_sha256": row.source_sha256,
            "service_start": row.start_iso, "service_end": row.end_iso,
            "paid_usd": format!("{}.{:02}", row.paid_cents / 100, row.paid_cents % 100),
            "overlap_microseconds": overlap_us, "service_microseconds": total_us,
            "allocated_usd": alloc.format_f(),
        }));
    }
    if allocations.is_empty() {
        return Err(TaskError::Publish(
            "no invoice service expense overlaps comparison period",
        ));
    }
    let recognized_usd = millionths_to_f64(exact_total.round_millionths_half_up()?)?;
    let (start_z, end_z) = (format_utc_z(start), format_utc_z(end));
    let alloc_leaf = json!({
        "schema_version": 1, "provider": scope.provider, "period": scope.period,
        "period_start": start_z, "period_end": end_z, "allocations": allocations,
        "exact_allocated_usd": exact_total.format_f(), "source_ledger_sha256": ledger_digest,
    });
    let alloc_hash = add_leaf(leaves, py_json_bytes(&alloc_leaf, true)?)?;
    let cid_sha =
        sha256_hex(format!("{}:{}:{start_z}:{end_z}", scope.provider, scope.period).as_bytes());
    let charge_id = format!(
        "subscription-expense-{}",
        cid_sha.get(..32).unwrap_or(&cid_sha)
    );
    Ok(json!({
        "period": scope.period, "cohort": scope.cohort, "provider": scope.provider, "coverage_complete": true,
        "basis": SPEND_BASIS,
        "charges": [{ "id": charge_id, "recognized_usd": recognized_usd, "evidence_sha256": alloc_hash }],
        "producer_attestation": {
            "explicit_complete_flag": true, "attested_by": scope.actor, "attested_at": format_utc_z(scope.now),
            "scope": "all recognized invoices with continuous known service coverage; operator asserts no omitted spend",
            "limitations": "expense includes invoice discounts, taxes and fees and allocates idle subscription cost; API list prices and promotional face value are excluded",
        }
    }))
}

fn existing_refs(
    state_dir: &Path,
    context: &EconomicsContext,
    replacing: &HashSet<String>,
) -> Result<BTreeMap<String, Value>, TaskError> {
    let raw = match read_private_bounded(&state_dir.join("economics.json"), MAX_EVIDENCE_BYTES) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => return Ok(BTreeMap::new()),
        Err(_) => {
            return Err(TaskError::Publish(
                "existing economics document must be a private regular file",
            ))
        }
    };
    let old: Value = serde_json::from_slice(&raw).map_err(|_| {
        TaskError::Publish("existing economics document is invalid; leave it unchanged")
    })?;
    let (Some(old_ctx), Some(old_provs)) = (
        old.get("context").and_then(Value::as_object),
        old.get("providers").and_then(Value::as_object),
    ) else {
        return Err(TaskError::Publish(
            "existing economics document is malformed; leave it unchanged",
        ));
    };
    if old_ctx.len() != 2
        || old_ctx.get("period").and_then(Value::as_str) != Some(context.period.as_str())
        || old_ctx.get("cohort").and_then(Value::as_str) != Some(context.cohort.as_str())
    {
        return Ok(BTreeMap::new());
    }
    let mut keep = BTreeMap::new();
    for (p, refs) in old_provs {
        if !replacing.contains(p) && economics_projection(state_dir, refs, context, p).is_ok() {
            if let (Some(o), Some(s)) = (
                refs.get("outcomes_sha256").and_then(Value::as_str),
                refs.get("spend_sha256").and_then(Value::as_str),
            ) {
                keep.insert(
                    p.clone(),
                    json!({ "outcomes_sha256": o, "spend_sha256": s }),
                );
            }
        }
    }
    Ok(keep)
}

fn store_leaves(state_dir: &Path, leaves: &BTreeMap<String, Vec<u8>>) -> Result<(), TaskError> {
    let dir = state_dir.join("evidence");
    ensure_private_dir(&dir)
        .map_err(|_| TaskError::Publish("evidence directory must not be a symlink"))?;
    for (digest, raw) in leaves {
        if sha256_hex(raw) != *digest {
            return Err(TaskError::Publish("prepared evidence hash mismatch"));
        }
        let target = dir.join(format!("{digest}.json"));
        match fs::symlink_metadata(&target) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(TaskError::Publish(
                    "existing evidence leaf must not be a symlink",
                ));
            }
            Ok(_) => {
                let old = read_private_bounded(&target, MAX_EVIDENCE_BYTES)
                    .map_err(|_| TaskError::Publish("existing evidence leaf is not private"))?;
                if old != *raw {
                    return Err(TaskError::Publish("existing evidence leaf changed"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(&target, raw)
                    .map_err(|_| TaskError::Publish("failed to write evidence leaf"))?;
            }
            Err(_) => {
                return Err(TaskError::Publish(
                    "failed to inspect existing evidence leaf",
                ))
            }
        }
    }
    Ok(())
}

pub fn publish(req: &PublishRequest) -> Result<Value, TaskError> {
    publish_at(req, now_utc_micros())
}

pub fn publish_at(req: &PublishRequest, now: DateTime<Utc>) -> Result<Value, TaskError> {
    if !req.attest_complete {
        return Err(TaskError::Publish(
            "--attest-complete is required to publish strict rankings",
        ));
    }
    if !is_context_value(&req.period) || !is_context_value(&req.cohort) {
        return Err(TaskError::Publish("invalid period or cohort"));
    }
    let (start_dt, end_dt) = (
        parse_utc_field("start", &req.start)?,
        parse_utc_field("end", &req.end)?,
    );
    if start_dt >= end_dt || end_dt > now {
        return Err(TaskError::Publish(
            "comparison interval must be positive and end no later than now",
        ));
    }
    let uniq: HashSet<&str> = req.providers.iter().map(String::as_str).collect();
    if req.providers.is_empty() || uniq.len() != req.providers.len() {
        return Err(TaskError::Publish(
            "at least one unique provider is required",
        ));
    }
    if req.providers.iter().any(|p| !is_supported_provider(p)) {
        return Err(TaskError::Publish("unsupported provider"));
    }
    let actor = match req.attested_by.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => current_username()?,
    };
    if actor.trim().is_empty() || actor.chars().count() > 120 {
        return Err(TaskError::Publish("invalid attestor"));
    }

    ensure_dir(&req.state_dir)?;
    let _econ_lock = lock_file(&req.state_dir.join("economics.lock"), LockMode::Exclusive)?;
    let _ingest_lock = lock_file(&ingest::ingest_lock_path(&req.state_dir), LockMode::Shared)?;
    let outcome_path = req.state_dir.join("outcome-ledger.json");
    let _outcome_lock = lock_file(&ledger::lock_path(&outcome_path), LockMode::Shared)?;

    let idx = ingest::load_index(&req.state_dir)?;
    let inbox_files = ingest::current_files(&req.state_dir.join("outcome-events"))?;
    let loaded = ledger::load_unlocked(&outcome_path);
    let ledger_check = match &loaded {
        Ok((_, Some(_))) => LedgerCheck::Valid,
        Ok((_, None)) => LedgerCheck::Missing,
        Err(_) => LedgerCheck::Invalid,
    };
    let (pending, rejected) =
        ingest::unresolved_unlocked(&req.state_dir, &idx, &inbox_files, Some(ledger_check));
    if pending > 0 || rejected > 0 {
        return Err(TaskError::Publish(
            "outcome inbox has unresolved pending or rejected event files",
        ));
    }

    let (outcome_ledger, outcome_raw_opt) = loaded?;
    let outcome_raw = outcome_raw_opt
        .filter(|b| !b.is_empty())
        .ok_or(TaskError::Publish("outcome ledger missing"))?;

    let _billing_lock = lock_file(&req.state_dir.join("billing.lock"), LockMode::Shared)?;
    let billing_raw = read_private_bounded(
        &req.state_dir.join("billing-ledger.json"),
        MAX_EVIDENCE_BYTES,
    )
    .map_err(|_| TaskError::Publish("billing ledger missing or not private"))?;
    let billing: BillingLedger = serde_json::from_slice(&billing_raw)
        .map_err(|_| TaskError::Publish("billing ledger schema invalid"))?;
    if billing.version != 1 {
        return Err(TaskError::Publish("billing ledger schema invalid"));
    }
    check_dir(&req.state_dir.join("billing-evidence"), true, false)
        .map_err(|_| TaskError::Publish("billing evidence directory missing or not private"))?;

    let (mut leaves, mut new_refs, mut owners) = (BTreeMap::new(), BTreeMap::new(), HashMap::new());
    let (mut out_shas, mut spend_shas) = (BTreeMap::new(), BTreeMap::new());
    for provider in &req.providers {
        let tasks = select_outcomes(&outcome_ledger, provider, &req.cohort, start_dt, end_dt)?;
        let invoices = read_billing(
            &req.state_dir,
            &billing.invoices,
            provider,
            start_dt,
            end_dt,
            &mut owners,
        )?;
        let scope = PublishScope {
            provider,
            cohort: &req.cohort,
            period: &req.period,
            actor: &actor,
            now,
        };
        let outcome =
            build_outcome_receipt(&mut leaves, &req.state_dir, &scope, &tasks, &outcome_raw)?;
        let spend = build_spend_receipt(
            &mut leaves,
            &scope,
            (start_dt, end_dt),
            invoices,
            &billing_raw,
        )?;
        let o_sha = add_leaf(&mut leaves, py_json_bytes(&outcome, true)?)?;
        let s_sha = add_leaf(&mut leaves, py_json_bytes(&spend, true)?)?;
        new_refs.insert(
            provider.clone(),
            json!({ "outcomes_sha256": o_sha, "spend_sha256": s_sha }),
        );
        out_shas.insert(provider.clone(), o_sha);
        spend_shas.insert(provider.clone(), s_sha);
    }

    let ctx = EconomicsContext {
        period: req.period.clone(),
        cohort: req.cohort.clone(),
    };
    let preserved = existing_refs(&req.state_dir, &ctx, &new_refs.keys().cloned().collect())?;
    store_leaves(&req.state_dir, &leaves)?;
    let mut full_refs = preserved.clone();
    full_refs.extend(new_refs.iter().map(|(k, v)| (k.clone(), v.clone())));
    for provider in &req.providers {
        let r = full_refs
            .get(provider)
            .ok_or(TaskError::Publish("missing prepared reference"))?;
        economics_projection(&req.state_dir, r, &ctx, provider)?;
    }

    let doc = json!({ "context": &ctx, "providers": full_refs });
    write_atomic(
        &req.state_dir.join("economics.json"),
        &py_json_bytes(&doc, true)?,
    )?;
    Ok(json!({
        "context": ctx,
        "providers": new_refs.keys().collect::<Vec<_>>(),
        "preserved": preserved.keys().collect::<Vec<_>>(),
        "outcomes_sha256": out_shas,
        "spend_sha256": spend_shas,
        "attested_by": actor,
        "coverage_complete": true,
    }))
}
