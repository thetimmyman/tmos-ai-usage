//! Report layer: inbox ingestion, optional Console export, public offer refresh,
//! OpenCode request-summary projection, private billing ledger, and subscription pricing.

pub mod billing;
pub mod console;
pub mod ingest;
pub mod offers;
pub mod provider;
pub mod request_log;
pub mod subscription;

use crate::http_guard::{self, HttpError};
use crate::private_file::{self, ReadMode};
use crate::schema::{parse_utc_aware, TIMEOUT_S};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, Default)]
pub struct AttachOptions {
    pub refresh_offers: bool,
    pub refresh_console: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("HTTP request failed")]
    Http,
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("response too large")]
    TooLarge,
    #[error("request timed out")]
    Timeout,
    #[error("invalid URL scheme")]
    InvalidScheme,
}

pub trait Fetcher {
    fn get(&self, url: &str, headers: &[(&str, &str)], limit: usize)
        -> Result<Vec<u8>, FetchError>;
}

pub struct HttpFetcher {
    pub timeout_s: f64,
}

impl HttpFetcher {
    pub fn new(timeout_s: f64) -> Self {
        Self { timeout_s }
    }
}

impl Default for HttpFetcher {
    fn default() -> Self {
        Self {
            timeout_s: TIMEOUT_S,
        }
    }
}

impl Fetcher for HttpFetcher {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        limit: usize,
    ) -> Result<Vec<u8>, FetchError> {
        let map: HashMap<String, String> = headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        http_guard::read_bounded(url, &map, self.timeout_s, limit).map_err(|err| match err {
            HttpError::InvalidScheme(_) => FetchError::InvalidScheme,
            HttpError::HttpStatus { code, .. } => FetchError::Status(code),
            HttpError::ResponseTooLarge(_) => FetchError::TooLarge,
            HttpError::Timeout(_) => FetchError::Timeout,
            HttpError::Network(_) | HttpError::InvalidJson(_) => FetchError::Http,
        })
    }
}

/// Format UTC timestamp matching Python's `datetime(..., tzinfo=timezone.utc).isoformat()`.
pub(crate) fn iso_utc_offset(dt: DateTime<Utc>) -> String {
    let fmt = if dt.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    dt.to_rfc3339_opts(fmt, false)
}

/// Parse an offset-aware ISO-8601 timestamp into UTC at microsecond precision.
pub(crate) fn parse_timestamp_utc(raw: &str) -> Option<DateTime<Utc>> {
    parse_utc_aware(raw)
}

pub(crate) fn numeric_nonneg(value: &Value) -> Option<Value> {
    match value {
        Value::Number(n)
            if n.as_u64().is_some() || n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) =>
        {
            Some(Value::Number(n.clone()))
        }
        _ => None,
    }
}

pub(crate) fn unwrap_data(value: &Value) -> &Value {
    value
        .as_object()
        .and_then(|obj| obj.get("data"))
        .unwrap_or(value)
}

fn project_opencode_request_summary(state: &Path) -> Option<Value> {
    let bytes = private_file::read_bounded(
        &state.join("request-summary.json"),
        request_log::MAX_IMPORT_BYTES,
        ReadMode::Regular,
    )
    .ok()?;
    let report: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = report.as_object()?;
    let t = obj.get("totals")?.as_object()?;
    let note = obj.get("note")?.as_str()?;
    let dur = t.get("duration_ms")?.as_object()?;
    let tokens = t.get("tokens")?.as_object()?;
    let cov = obj.get("coverage")?.as_object()?;

    let tok_sum = |map: &Map<String, Value>, field: &str| -> Option<Value> {
        Some(
            map.get(field)?
                .as_object()?
                .get("sum")
                .and_then(numeric_nonneg)
                .unwrap_or(Value::Null),
        )
    };

    let metrics = json!({
        "Requests": t.get("requests")?,
        "Successful requests": t.get("successful_requests")?,
        "Attempts": t.get("observed_attempts")?,
        "Retry attempts": t.get("observed_retry_attempts")?,
        "Upstream HTTP errors": t.get("attempt_http_errors")?,
        "Rate limits": t.get("attempt_rate_limits")?,
        "Server errors": t.get("attempt_server_errors")?,
        "Latency p50 (ms)": dur.get("p50")?,
        "Latency p95 (ms)": dur.get("p95")?,
        "Input tokens": tok_sum(tokens, "inputTokens")?,
        "Output tokens": tok_sum(tokens, "outputTokens")?,
        "Cache-read tokens": tok_sum(tokens, "cacheReadTokens")?,
        "Reasoning tokens": tok_sum(tokens, "reasoningTokens")?,
    });

    let mut models = Vec::new();
    if let Some(arr) = obj.get("by_model") {
        for item in arr.as_array()? {
            let m = item.as_object()?;
            let name: String = match m.get("model")? {
                Value::String(s) => s.chars().take(120).collect(),
                other => other.to_string().chars().take(120).collect(),
            };
            let mt = m.get("tokens")?.as_object()?;
            models.push(json!({
                "name": name,
                "requests": m.get("requests").and_then(numeric_nonneg).unwrap_or(Value::Null),
                "input": tok_sum(mt, "inputTokens")?,
                "output": tok_sum(mt, "outputTokens")?,
                "cache_read": tok_sum(mt, "cacheReadTokens")?,
            }));
        }
    }

    Some(json!({
        "source": "Imported OpenCode request log",
        "note": format!("{note} Imported sample; incomplete period."),
        "metrics": metrics,
        "coverage": {
            "contains_truncated_export": cov.get("contains_truncated_export").cloned().unwrap_or(Value::Null),
            "first_started_at_ms": cov.get("first_started_at_ms").cloned().unwrap_or(Value::Null),
            "last_started_at_ms": cov.get("last_started_at_ms").cloned().unwrap_or(Value::Null),
        },
        "models": models,
    }))
}

fn attach_console(
    document: &mut Value,
    state: &Path,
    refresh_console: bool,
    now: DateTime<Utc>,
    fetch: &dyn Fetcher,
) {
    let mut console_val = if refresh_console {
        match console::fetch(state, now, fetch) {
            Ok(Some(rep)) => Some(rep),
            Ok(None) => None,
            Err(_) => Some(json!({
                "note": "Console usage API unavailable; verify the explicitly configured service-account key."
            })),
        }
    } else {
        None
    };
    if console_val.is_none() {
        console_val = private_file::read_bounded(
            &state.join("console-summary.json"),
            console::MAX_BYTES,
            ReadMode::Regular,
        )
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    }
    let Some(console_obj) = console_val.as_ref().and_then(Value::as_object) else {
        return;
    };
    let projected: Map<String, Value> = [
        "source",
        "observed_at",
        "metrics",
        "note",
        "first_record_at",
        "last_record_at",
    ]
    .into_iter()
    .filter_map(|k| console_obj.get(k).map(|v| (k.to_string(), v.clone())))
    .collect();
    let val = Value::Object(projected);
    if let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) {
        for row in providers {
            if row.get("provider").and_then(Value::as_str) == Some("opencode-go") {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("console_report".to_string(), val.clone());
                }
            }
        }
    }
}

fn attach_offers(
    document: &mut Value,
    state: &Path,
    refresh_offers: bool,
    now: DateTime<Utc>,
    fetch: &dyn Fetcher,
) {
    let offers_doc = if refresh_offers {
        offers::load(state, now, fetch)
    } else {
        offers::bundled_offers()
    };
    let Ok(doc) = offers_doc else { return };
    let (Some(obs), Some(fresh), Some(list)) = (
        doc.get("observed_at"),
        doc.get("fresh_for_seconds"),
        doc.get("offers").and_then(Value::as_array),
    ) else {
        return;
    };
    if let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) {
        for row in providers {
            let Some(pid) = row
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let matched: Vec<Value> = list
                .iter()
                .filter_map(Value::as_object)
                .filter(|o| o.get("provider").and_then(Value::as_str) == Some(pid.as_str()))
                .map(|o| {
                    let mut item = o.clone();
                    item.insert("observed_at".to_string(), obs.clone());
                    item.insert("fresh_for_seconds".to_string(), fresh.clone());
                    Value::Object(item)
                })
                .collect();
            if let Some(obj) = row.as_object_mut() {
                obj.insert("offers".to_string(), Value::Array(matched));
            }
        }
    }
}

/// Attach local and optional network report projections in `attach_local` order.
pub fn attach(
    document: &mut Value,
    state: &Path,
    options: AttachOptions,
    now: DateTime<Utc>,
    fetch: &dyn Fetcher,
) {
    let report_import = ingest::ingest(state, None, now).unwrap_or_else(
        |_| json!({"note": "Report inbox unavailable or invalid; previous report retained."}),
    );
    if let Some(doc) = document.as_object_mut() {
        doc.insert("report_import".to_string(), report_import);
    }

    crate::tasks::attach_import(document, state, now);

    attach_console(document, state, options.refresh_console, now, fetch);
    attach_offers(document, state, options.refresh_offers, now, fetch);

    crate::tasks::attach_economics(document, state);

    if let Some(report_val) = project_opencode_request_summary(state) {
        if let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) {
            for row in providers {
                if row.get("provider").and_then(Value::as_str) == Some("opencode-go") {
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("report".to_string(), report_val.clone());
                    }
                }
            }
        }
    }

    billing::attach(document, state, now);
    subscription::attach(document, state, now);

    crate::tasks::attach_value(document, state, now);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;

    struct OfflineFetcher;
    impl Fetcher for OfflineFetcher {
        fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            Err(FetchError::Http)
        }
    }

    struct OfferBannerFetcher(Vec<u8>);
    impl Fetcher for OfferBannerFetcher {
        fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn attach_attaches_inbox_console_cache_offers_billing_and_activity_offline() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        fs::write(
            inbox.join("export.json"),
            json!({
                "items": [{
                    "id": "r1", "requestID": "q1", "workspaceID": "w1",
                    "category": "inference", "provider": "opencode", "model": "demo-m",
                    "product": "go", "outcome": "succeeded", "startedAt": 1000,
                    "durationMs": 42, "statusCode": 200, "inputTokens": 12,
                    "outputTokens": 8, "cacheReadTokens": 3, "reasoningTokens": 1
                }],
                "truncated": false, "until": 2000
            })
            .to_string(),
        )
        .unwrap();
        private_file::write_json_atomic(
            &dir.path().join("console-summary.json"),
            &json!({
                "source": "OpenCode Console workspace CSV",
                "observed_at": "2026-09-24T19:00:00+00:00",
                "metrics": {"Console records": 2},
                "note": "cached",
                "source_sha256": "must-not-appear"
            }),
            false,
        )
        .unwrap();

        let now = Utc.with_ymd_and_hms(2026, 9, 24, 20, 0, 0).unwrap();
        let mut doc = json!({
            "providers": [
                {"provider": "opencode-go", "plan": "OpenCode Go"},
                {"provider": "command-code", "plan": "GOAT"}
            ]
        });
        attach(
            &mut doc,
            dir.path(),
            AttachOptions {
                refresh_offers: false,
                refresh_console: false,
            },
            now,
            &OfflineFetcher,
        );

        assert_eq!(doc["report_import"]["imported"], 1);
        assert_eq!(doc["comparison_mode"], "activity");
        assert!(doc.get("economics_context").is_none());

        let oc = &doc["providers"][0];
        assert_eq!(oc["console_report"]["metrics"]["Console records"], 2);
        assert!(oc["console_report"].get("source_sha256").is_none());
        assert_eq!(oc["report"]["source"], "Imported OpenCode request log");
        assert_eq!(oc["report"]["metrics"]["Requests"], 1);
        assert_eq!(oc["report"]["metrics"]["Input tokens"], 12);
        assert_eq!(oc["report"]["models"][0]["name"], "demo-m");
        assert_eq!(oc["offers"].as_array().unwrap().len(), 0);
        assert_eq!(oc["billing"]["coverage_complete"], false);
        assert_eq!(oc["activity"]["price"]["monthly_usd"], 10.0);

        let cc = &doc["providers"][1];
        assert_eq!(cc["offers"].as_array().unwrap().len(), 3);
        assert_eq!(cc["offers"][0]["observed_at"], "2026-09-24T18:07:26Z");
    }

    #[test]
    fn attach_isolates_corrupt_index_and_uses_fetched_offers_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("imports")).unwrap();
        fs::write(dir.path().join("import-index.json"), b"{bad").unwrap();

        let now = Utc.with_ymd_and_hms(2026, 9, 24, 20, 0, 0).unwrap();
        let mut doc = json!({"providers": [{"provider": "command-code"}]});
        let fetcher = OfferBannerFetcher(b"DEAL minimax-m3 2x usage. How it works".to_vec());
        attach(
            &mut doc,
            dir.path(),
            AttachOptions {
                refresh_offers: true,
                refresh_console: false,
            },
            now,
            &fetcher,
        );

        assert!(doc["report_import"]["note"]
            .as_str()
            .unwrap()
            .contains("unavailable"));
        assert_eq!(doc["providers"][0]["offers"].as_array().unwrap().len(), 1);
        assert_eq!(doc["providers"][0]["offers"][0]["model"], "minimax-m3");
    }

    #[test]
    fn numeric_nonneg_rejects_bool_negative_and_strings() {
        assert!(numeric_nonneg(&json!(true)).is_none());
        assert!(numeric_nonneg(&json!(-1)).is_none());
        assert!(numeric_nonneg(&json!("3")).is_none());
        assert!(numeric_nonneg(&Value::Null).is_none());
        assert_eq!(numeric_nonneg(&json!(0)), Some(json!(0)));
        assert_eq!(numeric_nonneg(&json!(2.5)), Some(json!(2.5)));
    }
}
