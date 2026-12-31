//! Allowlisted inference report projections for Command Code and Cline.
//! Completed inference requests are never treated as validated tasks.

use crate::cline::{self, MetricSum, PageStep};
use crate::report::{numeric_nonneg, unwrap_data, FetchError, Fetcher};
use crate::schema::{
    encode_path_segment, iso, py_json_string, sha256_hex, MAX_RESPONSE_BYTES, USER_AGENT,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const CLINE_MAX_RECORDS: usize = 100_000;

#[derive(Debug, thiserror::Error)]
pub enum ProviderReportError {
    #[error("fetch failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("invalid JSON response")]
    InvalidJson,
    #[error("history checkpoint failed")]
    Checkpoint,
}

fn fetch_json(fetcher: &dyn Fetcher, url: &str, token: &str) -> Result<Value, ProviderReportError> {
    let auth = format!("Bearer {token}");
    let raw = fetcher.get(
        url,
        &[
            ("Accept", "application/json"),
            ("Content-Type", "application/json"),
            ("User-Agent", USER_AGENT),
            ("Authorization", auth.as_str()),
        ],
        MAX_RESPONSE_BYTES,
    )?;
    serde_json::from_slice(&raw).map_err(|_| ProviderReportError::InvalidJson)
}

pub fn command_report(
    fetcher: &dyn Fetcher,
    key: &str,
    base: &str,
    subscription: &Value,
    now: DateTime<Utc>,
) -> Result<Value, ProviderReportError> {
    let Some(since) = unwrap_data(subscription)
        .get("currentPeriodStart")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(json!({"note": "Provider did not return a billing-period start."}));
    };

    let who_raw = fetch_json(fetcher, &format!("{base}/alpha/whoami?limits=1"), key)?;
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("since", since);
    match unwrap_data(&who_raw).get("org").and_then(|o| o.get("id")) {
        Some(Value::String(s)) if !s.is_empty() => {
            query.append_pair("orgId", s);
        }
        Some(Value::Number(n)) => {
            query.append_pair("orgId", &n.to_string());
        }
        _ => {}
    }
    let summary_raw = fetch_json(
        fetcher,
        &format!("{base}/alpha/usage/summary?{}", query.finish()),
        key,
    )?;
    let data = unwrap_data(&summary_raw);

    let metrics: Map<String, Value> = [
        ("Requests", "totalCount"),
        ("Successful requests", "completedCount"),
        ("Failed requests", "failedCount"),
        ("Input tokens", "totalTokensIn"),
        ("Output tokens", "totalTokensOut"),
        ("Credits consumed", "totalCredits"),
    ]
    .into_iter()
    .map(|(label, field)| {
        (
            label.to_string(),
            data.get(field)
                .and_then(numeric_nonneg)
                .unwrap_or(Value::Null),
        )
    })
    .collect();

    Ok(json!({
        "source": "Command Code usage summary",
        "period_start": since,
        "observed_at": iso(now),
        "note": "Billing-period request summary. Completed requests are not validated tasks.",
        "metrics": Value::Object(metrics),
    }))
}

pub fn cline_report(
    fetcher: &dyn Fetcher,
    key: &str,
    base: &str,
    max_pages: usize,
    state_dir: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<Value, ProviderReportError> {
    let me_raw = fetch_json(fetcher, &format!("{base}/api/v1/users/me"), key)?;
    let user_id = match unwrap_data(&me_raw).get("id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return Ok(json!({"note": "Provider did not return an account ID."})),
    };
    let encoded_user = encode_path_segment(&user_id);

    let fetch_page = |cursor: Option<&str>| -> Result<Value, ProviderReportError> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("limit", "100");
        if let Some(c) = cursor.filter(|s| !s.is_empty()) {
            query.append_pair("cursor", c);
        }
        let raw = fetch_json(
            fetcher,
            &format!(
                "{base}/api/v1/users/{encoded_user}/usages?{}",
                query.finish()
            ),
            key,
        )?;
        Ok(unwrap_data(&raw).clone())
    };

    if let Some(dir) = state_dir {
        let mut scope_json = String::from("[");
        py_json_string(&mut scope_json, base);
        scope_json.push_str(", ");
        py_json_string(&mut scope_json, &user_id);
        scope_json.push(']');
        let scope = sha256_hex(scope_json.as_bytes());
        return cline::collect_history(dir, now, &scope, max_pages, CLINE_MAX_RECORDS, |cur| {
            match fetch_page(cur) {
                Ok(page) => PageStep::Page(page),
                Err(_) => PageStep::Unavailable,
            }
        })
        .map_err(|_| ProviderReportError::Checkpoint);
    }

    let (mut items, mut seen_ids, mut seen_cursors) = (Vec::new(), HashSet::new(), HashSet::new());
    let (mut cursor, mut pages, mut exhausted) = (None::<String>, 0usize, false);
    let mut reason = "Page limit reached; partial history.";

    for _ in 0..max_pages {
        let Ok(data) = fetch_page(cursor.as_deref()) else {
            reason = "History page unavailable; collected pages retained.";
            break;
        };
        let Some(page) = data.get("items").and_then(Value::as_array) else {
            reason = "History page unavailable; collected pages retained.";
            break;
        };
        let next_cursor = match data.get("nextToken") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                reason = "History page unavailable; collected pages retained.";
                break;
            }
        };
        if page
            .iter()
            .any(|i| i.get("id").and_then(Value::as_str).is_none())
        {
            reason = "History page unavailable; collected pages retained.";
            break;
        }
        pages += 1;
        let mut added = 0usize;
        for item in page {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                if seen_ids.insert(id.to_string()) {
                    items.push(item.clone());
                    added += 1;
                }
            }
        }
        let Some(next) = next_cursor.filter(|s| !s.is_empty()) else {
            exhausted = true;
            reason = "Reached the end of provider history returned by this endpoint.";
            break;
        };
        if seen_cursors.contains(&next) || (!page.is_empty() && added == 0) {
            reason = "Repeated provider page detected; partial history.";
            break;
        }
        seen_cursors.insert(next.clone());
        cursor = Some(next);
    }

    let token_fields = ["promptTokens", "completionTokens", "cachedTokens"];
    let metric_fields = [
        ("promptTokens", "Input tokens"),
        ("completionTokens", "Output tokens"),
        ("cachedTokens", "Cached tokens"),
        ("costUsd", "Reported cost (unverified units)"),
    ];
    let mut all_sums: [MetricSum; 4] = Default::default();
    let mut groups: BTreeMap<String, (usize, [MetricSum; 3])> = BTreeMap::new();
    for item in &items {
        for (sum, (field, _)) in all_sums.iter_mut().zip(metric_fields) {
            sum.add(item.get(field).unwrap_or(&Value::Null));
        }
        let name: String = item
            .get("aiModelName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown model")
            .chars()
            .take(120)
            .collect();
        let entry = groups.entry(name).or_default();
        entry.0 += 1;
        for (sum, field) in entry.1.iter_mut().zip(token_fields) {
            sum.add(item.get(field).unwrap_or(&Value::Null));
        }
    }

    let mut metrics = Map::new();
    metrics.insert("Observed billing records".to_string(), json!(items.len()));
    metrics.insert("Pages collected".to_string(), json!(pages));
    for (sum, (_, label)) in all_sums.iter().zip(metric_fields) {
        metrics.insert(label.to_string(), sum.finish(items.len()));
    }
    let models: Vec<Value> = groups
        .into_iter()
        .map(|(name, (count, [input, output, cache_read]))| {
            json!({
                "name": name,
                "requests": count,
                "input": input.finish(count),
                "output": output.finish(count),
                "cache_read": cache_read.finish(count),
            })
        })
        .collect();

    let max_records = max_pages.saturating_mul(100);
    Ok(json!({
        "source": "Cline paginated usage API",
        "observed_at": iso(now),
        "metrics": Value::Object(metrics),
        "models": models,
        "coverage": {
            "kind": "provider_snapshot",
            "complete": false,
            "endpoint_exhausted": exhausted,
            "stored_records": items.len(),
            "backfill_pending": !exhausted,
        },
        "collection": {
            "pages": pages,
            "endpoint_exhausted": exhausted,
            "bounded": true,
            "max_records": max_records,
        },
        "note": format!("{reason} At most {max_records} records fetched per refresh; previously captured records are retained when persistent history is enabled. Provider cost units are unverified and not subscription spend. Task outcomes unavailable."),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct QueueFetcher {
        urls: RefCell<Vec<String>>,
        responses: RefCell<VecDeque<Result<Vec<u8>, FetchError>>>,
    }

    impl QueueFetcher {
        fn new(items: Vec<Result<Value, FetchError>>) -> Self {
            Self {
                urls: RefCell::new(Vec::new()),
                responses: RefCell::new(
                    items
                        .into_iter()
                        .map(|r| r.map(|v| v.to_string().into_bytes()))
                        .collect(),
                ),
            }
        }
    }

    impl Fetcher for QueueFetcher {
        fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _limit: usize,
        ) -> Result<Vec<u8>, FetchError> {
            self.urls.borrow_mut().push(url.to_string());
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or(Err(FetchError::Http))
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 24, 12, 0, 0).unwrap()
    }

    #[test]
    fn command_report_allowlist_encoding_and_missing_period() {
        let missing = QueueFetcher::new(vec![]);
        let note_only = command_report(
            &missing,
            "k",
            "https://example.invalid",
            &json!({}),
            fixed_now(),
        )
        .unwrap();
        assert!(note_only["note"]
            .as_str()
            .unwrap()
            .contains("billing-period"));

        let f = QueueFetcher::new(vec![
            Ok(json!({"org": {"id": "a&b"}})),
            Ok(
                json!({"totalCount": 3, "completedCount": 2, "failedCount": 1, "totalCredits": 4, "secret": "never"}),
            ),
        ]);
        let r = command_report(
            &f,
            "secret-key",
            "https://example.invalid",
            &json!({"currentPeriodStart": "2026-09-01T00:00Z"}),
            fixed_now(),
        )
        .unwrap();
        assert!(f.urls.borrow().last().unwrap().contains("orgId=a%26b"));
        assert_eq!(r["metrics"]["Successful requests"], 2);
        assert!(!r.to_string().contains("never") && !r.to_string().contains("secret-key"));
        assert!(r.get("validated_tasks").is_none());
    }

    #[test]
    fn cline_snapshot_partial_metrics_url_encoding_and_privacy() {
        let missing = QueueFetcher::new(vec![Ok(json!({}))]);
        assert!(cline_report(
            &missing,
            "k",
            "https://example.invalid",
            10,
            None,
            fixed_now()
        )
        .unwrap()["note"]
            .as_str()
            .unwrap()
            .contains("account ID"));

        let f = QueueFetcher::new(vec![
            Ok(json!({"data": {"id": "a/b"}})),
            Ok(json!({"data": {"items": [
                {"id": "1", "promptTokens": 5, "costUsd": 0.2, "metadata": "secret-meta"},
                {"id": "2", "promptTokens": 6}
            ]}})),
        ]);
        let r = cline_report(&f, "key", "https://example.invalid", 10, None, fixed_now()).unwrap();
        assert!(f.urls.borrow().last().unwrap().contains("a%2Fb"));
        assert_eq!(r["metrics"]["Input tokens"], 11);
        assert_eq!(
            r["metrics"]["Reported cost (unverified units)"],
            Value::Null
        );
        assert!(!r.to_string().contains("secret-meta"));
    }

    #[test]
    fn cline_cursor_dedup_repeated_page_and_page_failure() {
        let page1 = json!({"items": [{"id": "1", "promptTokens": 5}], "nextToken": "a&b"});
        let f = QueueFetcher::new(vec![
            Ok(json!({"id": "u"})),
            Ok(page1),
            Ok(
                json!({"items": [{"id": "1", "promptTokens": 5}, {"id": "2", "promptTokens": 7}], "nextToken": "next"}),
            ),
            Ok(json!({"items": [{"id": "2", "promptTokens": 7}], "nextToken": "next"})),
        ]);
        let r = cline_report(&f, "key", "https://example.invalid", 10, None, fixed_now()).unwrap();
        assert!(f.urls.borrow()[2].contains("cursor=a%26b"));
        assert_eq!(r["metrics"]["Input tokens"], 12);
        assert_eq!(r["metrics"]["Observed billing records"], 2);
        assert_eq!(r["collection"]["endpoint_exhausted"], false);
        assert!(r["note"].as_str().unwrap().contains("Repeated"));

        let f2 = QueueFetcher::new(vec![
            Ok(json!({"id": "u"})),
            Ok(json!({"items": [{"id": "1", "promptTokens": 5}], "nextToken": "next"})),
            Err(FetchError::Http),
        ]);
        let r2 =
            cline_report(&f2, "key", "https://example.invalid", 10, None, fixed_now()).unwrap();
        assert_eq!(r2["metrics"]["Input tokens"], 5);
        assert_eq!(r2["collection"]["endpoint_exhausted"], false);
        assert!(r2["note"].as_str().unwrap().contains("unavailable"));
    }

    #[test]
    fn cline_persistent_history_checkpoint_accumulates_across_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = QueueFetcher::new(vec![
            Ok(json!({"id": "acct-1"})),
            Ok(
                json!({"items": [{"id": "r1", "promptTokens": 4, "aiModelName": "m1"}], "nextToken": "p2"}),
            ),
            Err(FetchError::Http),
        ]);
        let r1 = cline_report(
            &f1,
            "key",
            "https://example.invalid",
            10,
            Some(dir.path()),
            fixed_now(),
        )
        .unwrap();
        assert_eq!(r1["coverage"]["kind"], "accumulated_provider_history");
        assert_eq!(r1["coverage"]["stored_records"], 1);
        assert_eq!(r1["metrics"]["Input tokens"], 4);

        let f2 = QueueFetcher::new(vec![
            Ok(json!({"id": "acct-1"})),
            Ok(json!({"items": [{"id": "r2", "promptTokens": 6, "aiModelName": "m1"}]})),
        ]);
        let r2 = cline_report(
            &f2,
            "key",
            "https://example.invalid",
            10,
            Some(dir.path()),
            fixed_now(),
        )
        .unwrap();
        assert!(f2.urls.borrow()[1].contains("cursor=p2"));
        assert_eq!(r2["coverage"]["stored_records"], 2);
        assert_eq!(r2["coverage"]["endpoint_exhausted"], true);
        assert_eq!(r2["metrics"]["Input tokens"], 10);
    }
}
