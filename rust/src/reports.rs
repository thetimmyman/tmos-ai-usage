//! Project private normalized request records without retaining unrelated fields.
//! The caller holds the ingestion lock and owns atomic replacement of stale summaries.
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const TOKENS: [&str; 5] = [
    "inputTokens",
    "outputTokens",
    "reasoningTokens",
    "cacheReadTokens",
    "cacheWriteTokens",
];

// Missing and explicitly unknown have different meanings in normalized records.
fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

#[derive(Deserialize)]
struct Ledger {
    schema_version: u64,
    sources: Vec<Source>,
    records: Vec<Record>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}
#[derive(Deserialize)]
struct Source {
    truncated: bool,
    #[serde(deserialize_with = "nullable")]
    until: Option<u64>,
}
#[derive(Deserialize)]
struct Attempt {
    #[serde(rename = "statusCode", deserialize_with = "nullable")]
    status: Option<u64>,
}
#[derive(Deserialize)]
struct Record {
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
    attempts: Option<Vec<Attempt>>,
    tokens: BTreeMap<String, Option<u64>>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

fn percentiles(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let n = values.len();
    let rank = |percent: usize| {
        (n * percent)
            .div_ceil(100)
            .checked_sub(1)
            .map(|i| values[i])
    };
    json!({"p50":rank(50),"p95":rank(95),"known_requests":n})
}

// Keep rounding residues across requests. Tiny charges must survive a much
// larger charge in the same group, matching the importer's accurate sum.
#[derive(Default)]
struct Cost(Vec<f64>);
impl Cost {
    fn add(&mut self, mut x: f64) -> Option<()> {
        if !x.is_finite() || x < 0.0 {
            return None;
        }
        let mut kept = 0;
        for i in 0..self.0.len() {
            let mut y = self.0[i];
            if y.abs() > x.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                self.0[kept] = lo;
                kept += 1;
            }
            x = hi;
        }
        self.0.truncate(kept);
        self.0.push(x);
        x.is_finite().then_some(())
    }
    fn total(mut self) -> Option<f64> {
        let mut rounded = self.0.pop()?;
        while let Some(term) = self.0.pop() {
            let previous = rounded;
            rounded += term;
            let leftover = term - (rounded - previous);
            if leftover != 0.0 {
                // Lower terms on the same side resolve a halfway tie.
                if self
                    .0
                    .last()
                    .is_some_and(|v| v.signum() == leftover.signum())
                {
                    let adjusted = rounded + 2.0 * leftover;
                    if adjusted - rounded == 2.0 * leftover {
                        rounded = adjusted;
                    }
                }
                break;
            }
        }
        Some(rounded)
    }
}

fn metrics(rows: &[&Record]) -> Option<Value> {
    let mut outcomes = BTreeMap::new();
    let (mut success, mut with_attempts, mut retries, mut attempts) =
        (0usize, 0usize, 0usize, 0usize);
    let (mut errors, mut server, mut limits, mut unknown) = (0usize, 0usize, 0usize, 0usize);
    let mut costs = Cost::default();
    let mut known_costs = 0usize;
    let mut counts = [(0u64, 0usize); 5];
    let mut durations = Vec::new();
    let mut first_tokens = Vec::new();
    for r in rows {
        *outcomes.entry(&r.outcome).or_insert(0usize) += 1;
        success += usize::from(r.outcome == "succeeded" && matches!(r.status, Some(200..=299)));
        durations.extend(r.duration);
        first_tokens.extend(r.ttft);
        if let Some(value) = r.reported_cost {
            costs.add(value)?;
            known_costs += 1;
        }
        for (key, (sum, n)) in TOKENS.iter().zip(&mut counts) {
            if let Some(value) = r.tokens.get(*key)? {
                *sum = sum.checked_add(*value)?;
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
    let tokens: BTreeMap<_, _> = TOKENS
        .into_iter()
        .zip(counts)
        .map(|(key, (sum, n))| (key, json!({"sum":(n>0).then_some(sum),"known_requests":n})))
        .collect();
    Some(json!({
        "requests":rows.len(),"successful_requests":success,"request_outcomes":outcomes,
        "observed_attempts":attempts,"requests_with_attempt_details":with_attempts,
        "observed_retry_attempts":retries,"attempt_http_errors":errors,"attempt_server_errors":server,
        "attempt_rate_limits":limits,"attempts_without_status":unknown,
        "reported_cost_sum":costs.total(),"requests_with_cost":known_costs,
        "cost_unit":"unverified-provider-cost-unit","tokens":tokens,
        "duration_ms":percentiles(durations),"ttft_ms":percentiles(first_tokens),
        "validated_tasks":null,"reworked_tasks":null,"cost_per_validated_task":null
    }))
}

fn project(ledger: Ledger) -> Option<Value> {
    if ledger.schema_version != 1 {
        return None;
    }
    let mut groups = BTreeMap::new();
    let mut apps = BTreeMap::new();
    for r in &ledger.records {
        groups
            .entry((&r.provider, &r.product, &r.account_key, &r.model))
            .or_insert_with(Vec::new)
            .push(r);
        let app = r
            .app
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        *apps.entry(app).or_insert(0usize) += 1;
    }
    let mut models = Vec::with_capacity(groups.len());
    for ((provider, product, account, model), rows) in groups {
        let mut item = metrics(&rows)?;
        item["provider"] = json!(provider);
        item["product"] = json!(product);
        item["account_key"] = json!(account);
        item["model"] = json!(model);
        models.push(item);
    }
    let until: BTreeSet<_> = ledger.sources.iter().filter_map(|s| s.until).collect();
    let starts = ledger.records.iter().map(|r| r.start);
    let all: Vec<_> = ledger.records.iter().collect();
    let totals = metrics(&all)?;
    Some(json!({
        "schema_version":1,
        "coverage":{"complete_period":false,"scope":"imported request observations only",
            "contains_truncated_export":ledger.sources.iter().any(|s|s.truncated),
            "source_exports":ledger.sources.len(),"export_until_ms":until,
            "first_started_at_ms":starts.clone().min(),"last_started_at_ms":starts.max()},
        "by_model":models,"by_app":apps,"totals":totals,
        "note":"Request success is not task validation. Cost units and billing semantics need provider verification. Token categories are not summed because provider inclusion semantics differ."
    }))
}

pub enum Publication {
    Current,
    Replace(Value),
}

pub fn reconcile(directory: &Path) -> Option<Publication> {
    let ledger = crate::outcomes::private(&directory.join("request-ledger.json"))?;
    let report = project(serde_json::from_slice(&ledger).ok()?)?;
    let existing = crate::outcomes::private(&directory.join("request-summary.json"))
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    Some(if existing.as_ref() == Some(&report) {
        Publication::Current
    } else {
        Publication::Replace(report)
    })
}
