//! Import OpenCode request-log JSON exports into a private, deduplicated ledger.
//! Record hashes match Python `json.dumps(..., sort_keys=True, separators=(",", ":"), allow_nan=False)`.

use crate::private_file::{self, LockMode, PrivateFileError, ReadMode};
use crate::schema::{py_json_compact, sha256_hex};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const MAX_IMPORT_BYTES: usize = 64 * 1024 * 1024;

pub const TOKEN_FIELDS: [&str; 5] = [
    "inputTokens",
    "outputTokens",
    "reasoningTokens",
    "cacheReadTokens",
    "cacheWriteTokens",
];

const RECORD_FIELDS: [&str; 26] = [
    "account_key",
    "app",
    "attemptCount",
    "attempts",
    "correlation_key",
    "cost_unit",
    "durationMs",
    "finishedAt",
    "model",
    "outcome",
    "product",
    "protocol",
    "provider",
    "record_hash",
    "reported_cost",
    "request_key",
    "requested_model",
    "session_key",
    "source",
    "startedAt",
    "statusCode",
    "task_id",
    "timeToFirstTokenMs",
    "tokens",
    "usage_path",
    "validation_outcome",
];
const ATTEMPT_FIELDS: [&str; 4] = ["durationMs", "model", "provider", "statusCode"];
const SUMMARY_NOTE: &str = "Request success is not task validation. Cost units and billing semantics need provider verification. Token categories are not summed because provider inclusion semantics differ.";

#[derive(Debug, thiserror::Error)]
pub enum RequestLogError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("{0}: {1}")]
    Field(&'static str, &'static str),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
}

pub fn canonical_json(value: &Value) -> Result<String, RequestLogError> {
    py_json_compact(value).ok_or(RequestLogError::Invalid("non-finite number is not allowed"))
}

pub fn digest(value: &Value) -> Result<String, RequestLogError> {
    Ok(sha256_hex(canonical_json(value)?.as_bytes()))
}

fn req_text<'a>(val: Option<&'a Value>, field: &'static str) -> Result<&'a str, RequestLogError> {
    match val.and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s),
        _ => Err(RequestLogError::Field(field, "expected nonempty string")),
    }
}

fn opt_text<'a>(
    val: Option<&'a Value>,
    field: &'static str,
) -> Result<Option<&'a str>, RequestLogError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => req_text(Some(v), field).map(Some),
    }
}

fn opt_uint(val: Option<&Value>, field: &'static str) -> Result<Option<u64>, RequestLogError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                Ok(Some(u))
            } else if n.as_i64().is_none() && n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0)
            {
                Err(RequestLogError::Field(field, "expected integer"))
            } else {
                Err(RequestLogError::Field(
                    field,
                    "expected finite nonnegative number or null",
                ))
            }
        }
        Some(_) => Err(RequestLogError::Field(
            field,
            "expected finite nonnegative number or null",
        )),
    }
}

fn opt_nonneg_num(
    val: Option<&Value>,
    field: &'static str,
) -> Result<Option<Number>, RequestLogError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n))
            if n.as_u64().is_some() || n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) =>
        {
            Ok(Some(n.clone()))
        }
        Some(_) => Err(RequestLogError::Field(
            field,
            "expected finite nonnegative number or null",
        )),
    }
}

pub fn normalize(row: &Value) -> Result<Value, RequestLogError> {
    let obj = row
        .as_object()
        .ok_or(RequestLogError::Invalid("request must be an object"))?;
    if obj.get("category").and_then(Value::as_str) != Some("inference") {
        return Err(RequestLogError::Invalid(
            "only inference request exports are supported",
        ));
    }
    let workspace = req_text(obj.get("workspaceID"), "workspaceID")?;
    let request = req_text(obj.get("requestID"), "requestID")?;
    let row_id = req_text(obj.get("id"), "id")?;
    let session = opt_text(obj.get("sessionID"), "sessionID")?;

    let mut tokens = Map::new();
    for field in TOKEN_FIELDS {
        tokens.insert(field.to_string(), json!(opt_uint(obj.get(field), field)?));
    }

    let started = opt_uint(obj.get("startedAt"), "startedAt")?
        .ok_or(RequestLogError::Invalid("startedAt is required"))?;
    let finished = opt_uint(obj.get("finishedAt"), "finishedAt")?;
    if finished.is_some_and(|fin| fin < started) {
        return Err(RequestLogError::Invalid("finishedAt precedes startedAt"));
    }
    let status = opt_uint(obj.get("statusCode"), "statusCode")?;
    let attempt_count = opt_uint(obj.get("attemptCount"), "attemptCount")?;

    let attempts = match obj.get("attempts") {
        None | Some(Value::Null) => None,
        Some(Value::Array(list)) => {
            let mut normalized = Vec::with_capacity(list.len());
            for item in list {
                let a = item
                    .as_object()
                    .ok_or(RequestLogError::Invalid("attempt must be an object"))?;
                normalized.push(json!({
                    "provider": req_text(a.get("provider"), "attempt.provider")?,
                    "model": req_text(a.get("model"), "attempt.model")?,
                    "statusCode": opt_uint(a.get("statusCode"), "attempt.statusCode")?,
                    "durationMs": opt_uint(a.get("durationMs"), "attempt.durationMs")?,
                }));
            }
            Some(normalized)
        }
        Some(_) => return Err(RequestLogError::Invalid("attempts must be a list or null")),
    };

    if let (Some(list), Some(count)) = (&attempts, attempt_count) {
        if list.len() as u64 != count {
            return Err(RequestLogError::Invalid(
                "attemptCount does not match exported attempts",
            ));
        }
    }
    if let (Some(list), Some(sc)) = (&attempts, status) {
        if list
            .last()
            .and_then(|v| v.get("statusCode"))
            .and_then(Value::as_u64)
            .is_some_and(|last| last != sc)
        {
            return Err(RequestLogError::Invalid(
                "final attempt status does not match request status",
            ));
        }
    }

    let mut out = json!({
        "request_key": digest(&json!(["opencode-export-v1", workspace, row_id]))?,
        "correlation_key": digest(&json!(["opencode", workspace, request]))?,
        "account_key": digest(&json!(["opencode", workspace]))?,
        "session_key": match session { Some(s) => Some(digest(&json!(["opencode", workspace, s]))?), None => None },
        "source": "opencode-request-export",
        "provider": req_text(obj.get("provider"), "provider")?,
        "model": req_text(obj.get("model"), "model")?,
        "requested_model": opt_text(obj.get("requestedModel"), "requestedModel")?,
        "product": req_text(obj.get("product"), "product")?,
        "usage_path": opt_text(obj.get("path"), "path")?,
        "protocol": opt_text(obj.get("protocol"), "protocol")?,
        "app": opt_text(obj.get("app"), "app")?,
        "outcome": req_text(obj.get("outcome"), "outcome")?,
        "reported_cost": opt_nonneg_num(obj.get("cost"), "cost")?.map(Value::Number).unwrap_or(Value::Null),
        "cost_unit": "unverified-provider-cost-unit",
        "tokens": Value::Object(tokens),
        "task_id": null,
        "validation_outcome": null,
        "startedAt": started,
        "finishedAt": finished,
        "durationMs": opt_uint(obj.get("durationMs"), "durationMs")?,
        "timeToFirstTokenMs": opt_uint(obj.get("timeToFirstTokenMs"), "timeToFirstTokenMs")?,
        "statusCode": status,
        "attemptCount": attempt_count,
        "attempts": attempts,
    });
    let hash = digest(&out)?;
    if let Some(map) = out.as_object_mut() {
        map.insert("record_hash".to_string(), Value::String(hash));
    }
    Ok(out)
}

pub fn parse_export(raw: &[u8]) -> Result<(Value, Vec<Value>), RequestLogError> {
    let payload: Value = serde_json::from_slice(raw)
        .map_err(|_| RequestLogError::Invalid("invalid JSON payload"))?;
    let obj = payload.as_object().ok_or(RequestLogError::Invalid(
        "expected OpenCode export object with items array",
    ))?;
    let items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or(RequestLogError::Invalid(
            "expected OpenCode export object with items array",
        ))?;
    let truncated =
        obj.get("truncated")
            .and_then(Value::as_bool)
            .ok_or(RequestLogError::Invalid(
                "export must declare truncated true/false",
            ))?;
    let until = opt_uint(obj.get("until"), "until")?;
    let records: Vec<Value> = items.iter().map(normalize).collect::<Result<_, _>>()?;
    Ok((
        json!({
            "sha256": sha256_hex(raw),
            "truncated": truncated,
            "until": until,
            "exported_rows": records.len(),
        }),
        records,
    ))
}

fn exact_keys(map: &Map<String, Value>, expected: &[&str]) -> bool {
    map.len() == expected.len() && expected.iter().all(|k| map.contains_key(*k))
}

fn validate_record(record: &Value) -> Result<(u64, String), RequestLogError> {
    let err_fields = RequestLogError::Invalid("unexpected or missing ledger fields");
    let obj = record.as_object().ok_or(RequestLogError::Invalid(
        "unexpected or missing ledger fields",
    ))?;
    let tokens = obj
        .get("tokens")
        .and_then(Value::as_object)
        .ok_or(RequestLogError::Invalid(
            "unexpected or missing ledger fields",
        ))?;
    if !exact_keys(obj, &RECORD_FIELDS) || !exact_keys(tokens, &TOKEN_FIELDS) {
        return Err(err_fields);
    }
    match obj.get("attempts") {
        Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for a in arr {
                if !a
                    .as_object()
                    .is_some_and(|m| exact_keys(m, &ATTEMPT_FIELDS))
                {
                    return Err(RequestLogError::Invalid(
                        "unexpected or missing attempt fields",
                    ));
                }
            }
        }
        _ => return Err(err_fields),
    }
    let expected = obj
        .get("record_hash")
        .and_then(Value::as_str)
        .ok_or(RequestLogError::Invalid("ledger record hash mismatch"))?;
    let mut stripped = obj.clone();
    stripped.remove("record_hash");
    if digest(&Value::Object(stripped))? != expected {
        return Err(RequestLogError::Invalid("ledger record hash mismatch"));
    }
    let key = obj
        .get("request_key")
        .and_then(Value::as_str)
        .ok_or(RequestLogError::Invalid(
            "unexpected or missing ledger fields",
        ))?
        .to_string();
    let started = obj
        .get("startedAt")
        .and_then(Value::as_u64)
        .ok_or(RequestLogError::Invalid(
            "unexpected or missing ledger fields",
        ))?;
    Ok((started, key))
}

pub fn merge(ledger: &Value, source: &Value, records: &[Value]) -> Result<Value, RequestLogError> {
    let bad = || RequestLogError::Invalid("unsupported ledger schema");
    let obj = ledger.as_object().ok_or_else(bad)?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(bad());
    }
    let existing = obj
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let existing_sources = obj
        .get("sources")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;

    let mut by_id: BTreeMap<String, (u64, Value)> = BTreeMap::new();
    for r in existing.iter().chain(records.iter()) {
        let (started, key) = validate_record(r)?;
        if let Some((_, prev)) = by_id.get(&key) {
            if prev != r {
                return Err(RequestLogError::Invalid(
                    "conflicting observations of one request; reconciliation required",
                ));
            }
        } else {
            by_id.insert(key, (started, r.clone()));
        }
    }

    let mut order = Vec::new();
    let mut src_map = BTreeMap::new();
    for s in existing_sources.iter().chain(std::iter::once(source)) {
        let sha = s
            .as_object()
            .and_then(|m| m.get("sha256"))
            .and_then(Value::as_str)
            .ok_or_else(bad)?
            .to_string();
        if !src_map.contains_key(&sha) {
            order.push(sha.clone());
        }
        src_map.insert(sha, s.clone());
    }
    let merged_sources: Vec<Value> = order
        .into_iter()
        .filter_map(|k| src_map.remove(&k))
        .collect();

    let mut sorted: Vec<(u64, String, Value)> =
        by_id.into_iter().map(|(k, (s, r))| (s, k, r)).collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(json!({
        "schema_version": 1,
        "sources": merged_sources,
        "records": sorted.into_iter().map(|(_, _, r)| r).collect::<Vec<_>>(),
    }))
}

fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

#[derive(Deserialize)]
struct LedgerView {
    schema_version: u64,
    sources: Vec<SourceView>,
    records: Vec<RecordView>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct SourceView {
    truncated: bool,
    #[serde(deserialize_with = "nullable")]
    until: Option<u64>,
}

#[derive(Deserialize)]
struct AttemptView {
    #[serde(rename = "statusCode", deserialize_with = "nullable")]
    status: Option<u64>,
}

#[derive(Deserialize)]
struct RecordView {
    provider: String,
    product: String,
    account_key: String,
    model: String,
    outcome: String,
    #[serde(rename = "startedAt")]
    start: u64,
    #[serde(deserialize_with = "nullable")]
    app: Option<String>,
    #[serde(rename = "statusCode", deserialize_with = "nullable")]
    status: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    reported_cost: Option<f64>,
    #[serde(rename = "durationMs", deserialize_with = "nullable")]
    duration: Option<u64>,
    #[serde(rename = "timeToFirstTokenMs", deserialize_with = "nullable")]
    ttft: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    attempts: Option<Vec<AttemptView>>,
    tokens: BTreeMap<String, Option<u64>>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

/// Shewchuk adaptive floating-point sum matching Python's `math.fsum`.
#[derive(Default)]
struct FSum(Vec<f64>);

impl FSum {
    fn add(&mut self, mut x: f64) -> Result<(), RequestLogError> {
        if !x.is_finite() || x < 0.0 {
            return Err(RequestLogError::Invalid("invalid reported_cost"));
        }
        let mut next = Vec::with_capacity(self.0.len() + 1);
        for &prev in &self.0 {
            let mut y = prev;
            if y.abs() > x.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                next.push(lo);
            }
            x = hi;
        }
        if !x.is_finite() {
            return Err(RequestLogError::Invalid("non-finite cost sum"));
        }
        next.push(x);
        self.0 = next;
        Ok(())
    }

    fn total(mut self) -> Option<f64> {
        let mut rounded = self.0.pop()?;
        while let Some(term) = self.0.pop() {
            let prev = rounded;
            rounded += term;
            let rem = term - (rounded - prev);
            if rem != 0.0 {
                if self.0.last().is_some_and(|v| v.signum() == rem.signum()) {
                    let adj = rounded + 2.0 * rem;
                    if adj - rounded == 2.0 * rem {
                        rounded = adj;
                    }
                }
                break;
            }
        }
        Some(rounded)
    }
}

fn percentiles(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let n = values.len();
    let rank = |p: usize| {
        (n * p)
            .div_ceil(100)
            .checked_sub(1)
            .and_then(|i| values.get(i).copied())
    };
    json!({"p50": rank(50), "p95": rank(95), "known_requests": n})
}

fn summarize_group(rows: &[&RecordView]) -> Result<Value, RequestLogError> {
    let mut outcomes: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut success, mut with_attempts, mut retries, mut attempts) = (0, 0, 0, 0);
    let (mut errors, mut server, mut limits, mut unknown) = (0, 0, 0, 0);
    let mut costs = FSum::default();
    let mut known_costs = 0usize;
    let mut counts = [(0u64, 0usize); 5];
    let (mut durations, mut ttfts) = (Vec::new(), Vec::new());

    for r in rows {
        *outcomes.entry(r.outcome.as_str()).or_insert(0) += 1;
        success += usize::from(r.outcome == "succeeded" && matches!(r.status, Some(200..=299)));
        durations.extend(r.duration);
        ttfts.extend(r.ttft);
        if let Some(c) = r.reported_cost {
            costs.add(c)?;
            known_costs += 1;
        }
        for (field, (sum, n)) in TOKEN_FIELDS.iter().zip(&mut counts) {
            let opt = r.tokens.get(*field).ok_or(RequestLogError::Invalid(
                "unexpected or missing ledger fields",
            ))?;
            if let Some(val) = opt {
                *sum = sum
                    .checked_add(*val)
                    .ok_or(RequestLogError::Invalid("numeric overflow"))?;
                *n += 1;
            }
        }
        if let Some(details) = &r.attempts {
            with_attempts += 1;
            retries += details.len().saturating_sub(1);
            attempts += details.len();
            for a in details {
                match a.status {
                    None => unknown += 1,
                    Some(code) => {
                        errors += usize::from(code >= 400);
                        server += usize::from(code >= 500);
                        limits += usize::from(code == 429);
                    }
                }
            }
        }
    }

    let tokens: BTreeMap<_, _> = TOKEN_FIELDS
        .into_iter()
        .zip(counts)
        .map(|(k, (s, n))| (k, json!({"sum": (n > 0).then_some(s), "known_requests": n})))
        .collect();
    Ok(json!({
        "requests": rows.len(),
        "successful_requests": success,
        "request_outcomes": outcomes,
        "observed_attempts": attempts,
        "requests_with_attempt_details": with_attempts,
        "observed_retry_attempts": retries,
        "attempt_http_errors": errors,
        "attempt_server_errors": server,
        "attempt_rate_limits": limits,
        "attempts_without_status": unknown,
        "reported_cost_sum": costs.total(),
        "requests_with_cost": known_costs,
        "cost_unit": "unverified-provider-cost-unit",
        "tokens": tokens,
        "duration_ms": percentiles(durations),
        "ttft_ms": percentiles(ttfts),
        "validated_tasks": null,
        "reworked_tasks": null,
        "cost_per_validated_task": null,
    }))
}

type ModelGroupKey<'a> = (&'a str, &'a str, &'a str, &'a str);

pub fn summarize(ledger: &Value) -> Result<Value, RequestLogError> {
    let view: LedgerView = serde_json::from_value(ledger.clone())
        .map_err(|_| RequestLogError::Invalid("unsupported ledger schema"))?;
    if view.schema_version != 1 {
        return Err(RequestLogError::Invalid("unsupported ledger schema"));
    }
    let mut groups: BTreeMap<ModelGroupKey<'_>, Vec<&RecordView>> = BTreeMap::new();
    let mut apps: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &view.records {
        groups
            .entry((&r.provider, &r.product, &r.account_key, &r.model))
            .or_default()
            .push(r);
        let app = r
            .app
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        *apps.entry(app).or_insert(0) += 1;
    }

    let mut by_model = Vec::with_capacity(groups.len());
    for ((provider, product, account, model), rows) in groups {
        let mut item = summarize_group(&rows)?;
        if let Some(obj) = item.as_object_mut() {
            obj.insert("provider".to_string(), json!(provider));
            obj.insert("product".to_string(), json!(product));
            obj.insert("account_key".to_string(), json!(account));
            obj.insert("model".to_string(), json!(model));
        }
        by_model.push(item);
    }

    let untils: BTreeSet<u64> = view.sources.iter().filter_map(|s| s.until).collect();
    let starts = view.records.iter().map(|r| r.start);
    let all: Vec<&RecordView> = view.records.iter().collect();
    Ok(json!({
        "schema_version": 1,
        "coverage": {
            "complete_period": false,
            "scope": "imported request observations only",
            "contains_truncated_export": view.sources.iter().any(|s| s.truncated),
            "source_exports": view.sources.len(),
            "export_until_ms": untils.into_iter().collect::<Vec<_>>(),
            "first_started_at_ms": starts.clone().min(),
            "last_started_at_ms": starts.max(),
        },
        "totals": summarize_group(&all)?,
        "by_model": by_model,
        "by_app": apps,
        "note": SUMMARY_NOTE,
    }))
}

fn lock_path_for(ledger_path: &Path) -> PathBuf {
    let mut name = OsString::from(ledger_path.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

pub fn import_bytes(raw: &[u8], ledger_path: &Path) -> Result<Value, RequestLogError> {
    let (source, records) = parse_export(raw)?;
    let _lock = private_file::lock_file(&lock_path_for(ledger_path), LockMode::Exclusive)?;
    let ledger = match private_file::read_bounded(ledger_path, MAX_IMPORT_BYTES, ReadMode::Regular)
    {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| RequestLogError::Invalid("invalid JSON payload"))?,
        Err(PrivateFileError::NotFound) => {
            json!({"schema_version": 1, "sources": [], "records": []})
        }
        Err(err) => return Err(RequestLogError::File(err)),
    };
    let updated = merge(&ledger, &source, &records)?;
    private_file::write_json_atomic(ledger_path, &updated, true)?;
    summarize(&updated)
}

pub fn import_file(export_path: &Path, ledger_path: &Path) -> Result<Value, RequestLogError> {
    if private_file::same_resolved_path(export_path, ledger_path) {
        return Err(RequestLogError::Invalid(
            "ledger must not overwrite the source export",
        ));
    }
    let raw = private_file::read_bounded(export_path, MAX_IMPORT_BYTES, ReadMode::Regular)?;
    import_bytes(&raw, ledger_path)
}

pub fn import_cli(
    export_path: &Path,
    ledger_path: &Path,
    summary_path: Option<&Path>,
) -> Result<Value, RequestLogError> {
    if let Some(summary) = summary_path {
        if private_file::same_resolved_path(summary, export_path)
            || private_file::same_resolved_path(summary, ledger_path)
        {
            return Err(RequestLogError::Invalid(
                "summary must not overwrite source or ledger",
            ));
        }
    }
    let result = import_file(export_path, ledger_path)?;
    if let Some(summary) = summary_path {
        private_file::write_json_atomic(summary, &result, true)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn sample_row() -> Value {
        json!({
            "id": "entry-alpha",
            "requestID": "shared-req-1",
            "workspaceID": "ws-sample",
            "sessionID": "sess-sample",
            "category": "inference",
            "provider": "opencode",
            "model": "demo-model",
            "requestedModel": "demo-model",
            "product": "go",
            "app": "pi",
            "outcome": "succeeded",
            "startedAt": 1000,
            "finishedAt": 2000,
            "durationMs": 1000,
            "timeToFirstTokenMs": 100,
            "statusCode": 200,
            "attemptCount": 2,
            "cost": 0.0,
            "inputTokens": 10,
            "outputTokens": 5,
            "reasoningTokens": 2,
            "cacheReadTokens": 100,
            "cacheWriteTokens": 0,
            "attempts": [
                {"provider": "upstream", "model": "demo-model", "statusCode": 429, "durationMs": 50},
                {"provider": "upstream", "model": "demo-model", "statusCode": 200, "durationMs": 950}
            ],
            "requestHeaders": {"authorization": "secret-token-value"},
            "metadata": {"prompt": "secret-prompt-value"}
        })
    }

    fn export_bytes(rows: Vec<Value>) -> Vec<u8> {
        json!({"items": rows, "truncated": true, "until": 3000})
            .to_string()
            .into_bytes()
    }

    fn ledger_from(rows: Vec<Value>) -> Value {
        let (src, recs) = parse_export(&export_bytes(rows)).unwrap();
        merge(
            &json!({"schema_version": 1, "sources": [], "records": []}),
            &src,
            &recs,
        )
        .unwrap()
    }

    #[test]
    fn canonical_json_matches_python_json_dumps_and_fixed_digests() {
        let v = json!({
            "z": 1,
            "a": "caf\u{00e9}\n\t\x08\x0c\r\x00\x7f\u{1f600}",
            "int_zero": 0,
            "float_zero": 0.0,
            "small_dec": 0.0001,
            "tiny_sci": 0.00001,
            "big_dec": 1e12,
            "huge_sci": 1e16
        });
        assert_eq!(
            canonical_json(&v).unwrap(),
            r#"{"a":"caf\u00e9\n\t\b\f\r\u0000\u007f\ud83d\ude00","big_dec":1000000000000.0,"float_zero":0.0,"huge_sci":1e+16,"int_zero":0,"small_dec":0.0001,"tiny_sci":1e-05,"z":1}"#
        );
        // Independent NIST/standard SHA-256 digests of canonical JSON `{}`, `[]`, and `null`.
        assert_eq!(
            digest(&json!({})).unwrap(),
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        assert_eq!(
            digest(&json!([])).unwrap(),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
        assert_eq!(
            digest(&Value::Null).unwrap(),
            "74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b"
        );
        assert_eq!(
            canonical_json(&json!(["opencode-export-v1", "ws-1", "row-1"])).unwrap(),
            r#"["opencode-export-v1","ws-1","row-1"]"#
        );
        assert_eq!(
            digest(&json!(["opencode-export-v1", "ws-1", "row-1"])).unwrap(),
            "d6d488a5da221923bb3f183b7398324211cd9976b151d663137fdc9bd67295ec"
        );
    }

    #[test]
    fn log_id_not_repeated_request_id_is_identity() {
        let mut second = sample_row();
        second["id"] = json!("entry-beta");
        let data = ledger_from(vec![sample_row(), second.clone()]);
        assert_eq!(data["records"].as_array().unwrap().len(), 2);
        let (src, recs) = parse_export(&export_bytes(vec![second])).unwrap();
        assert_eq!(
            merge(&data, &src, &recs).unwrap()["records"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn retry_errors_are_not_failed_task_or_request() {
        let report = summarize(&ledger_from(vec![sample_row()])).unwrap();
        let totals = &report["totals"];
        assert_eq!(totals["successful_requests"], 1);
        assert_eq!(totals["attempt_http_errors"], 1);
        assert_eq!(totals["attempt_rate_limits"], 1);
        assert_eq!(totals["observed_retry_attempts"], 1);
        assert_eq!(totals["validated_tasks"], Value::Null);
        assert_eq!(report["coverage"]["contains_truncated_export"], true);
        assert_eq!(report["coverage"]["complete_period"], false);
    }

    #[test]
    fn privacy_allowlist_strips_headers_metadata_and_raw_ids() {
        let text = serde_json::to_string(&ledger_from(vec![sample_row()])).unwrap();
        for private in [
            "secret-token-value",
            "secret-prompt-value",
            "requestHeaders",
            "metadata",
            "\"ws-sample\"",
            "\"sess-sample\"",
        ] {
            assert!(!text.contains(private), "leaked {private}");
        }
    }

    #[test]
    fn unknown_is_not_zero_and_tokens_are_not_summed() {
        let mut r = sample_row();
        r["cost"] = Value::Null;
        r["inputTokens"] = Value::Null;
        let totals = &summarize(&ledger_from(vec![r])).unwrap()["totals"];
        assert_eq!(totals["reported_cost_sum"], Value::Null);
        assert_eq!(totals["requests_with_cost"], 0);
        assert_eq!(totals["tokens"]["inputTokens"]["sum"], Value::Null);
        assert!(totals.get("total_tokens").is_none());

        let zero = &summarize(&ledger_from(vec![sample_row()])).unwrap()["totals"];
        assert_eq!(zero["reported_cost_sum"], 0.0);
        assert_eq!(zero["requests_with_cost"], 1);
    }

    #[test]
    fn conflict_tamper_and_contamination_fail() {
        let mut existing = ledger_from(vec![sample_row()]);
        let mut changed = sample_row();
        changed["cost"] = json!(2);
        let (src, recs) = parse_export(&export_bytes(vec![changed])).unwrap();
        assert!(merge(&existing, &src, &recs)
            .unwrap_err()
            .to_string()
            .contains("conflicting"));

        existing["records"][0]["reported_cost"] = json!(3);
        assert!(merge(&existing, &src, &[])
            .unwrap_err()
            .to_string()
            .contains("hash"));

        let mut contaminated = ledger_from(vec![sample_row()]);
        let rec = contaminated["records"][0].as_object_mut().unwrap();
        rec.insert("requestHeaders".to_string(), json!({"authorization": "x"}));
        rec.remove("record_hash");
        let h = digest(&Value::Object(rec.clone())).unwrap();
        rec.insert("record_hash".to_string(), Value::String(h));
        let (s2, r2) = parse_export(&export_bytes(vec![sample_row()])).unwrap();
        assert!(merge(&contaminated, &s2, &r2)
            .unwrap_err()
            .to_string()
            .contains("fields"));
    }

    #[test]
    fn bad_export_invalid_numbers_wrong_order_and_bad_utf8_fail() {
        for bad in [json!(-1), json!(true), json!("5")] {
            let mut r = sample_row();
            r["cost"] = bad;
            assert!(normalize(&r).is_err());
        }
        let mut bad_count = sample_row();
        bad_count["attemptCount"] = json!(3);
        assert!(normalize(&bad_count).is_err());
        assert!(parse_export(br#"{"items":[]}"#).is_err());
        assert!(parse_export(&[0xff, 0xfe]).is_err());

        let mut no_start = sample_row();
        no_start["startedAt"] = Value::Null;
        assert!(normalize(&no_start).is_err());

        let mut bad_order = sample_row();
        bad_order["finishedAt"] = json!(500);
        assert!(normalize(&bad_order).is_err());

        let mut bad_status = sample_row();
        bad_status["statusCode"] = json!(500);
        assert!(normalize(&bad_status)
            .unwrap_err()
            .to_string()
            .contains("final attempt"));
    }

    #[test]
    fn atomic_idempotent_import_preserves_source_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("export.json");
        let target = dir.path().join("ledger.json");
        let raw = export_bytes(vec![sample_row()]);
        fs::write(&source, &raw).unwrap();

        assert!(import_file(&source, &source).is_err());
        let first = import_file(&source, &target).unwrap();
        let second = import_file(&source, &target).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::read(&source).unwrap(), raw);
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let before = fs::read(&target).unwrap();
        let mut conflicting = sample_row();
        conflicting["cost"] = json!(2);
        fs::write(&source, export_bytes(vec![conflicting])).unwrap();
        assert!(import_file(&source, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), before);
    }
}
