pub mod agy_usage;
#[cfg(unix)]
pub mod cline;
pub mod collectors;
pub mod definitions;
pub mod http_guard;
#[cfg(unix)]
pub mod outcomes;
pub mod parsers;
pub mod pi_activity;
pub mod ranking;
#[cfg(unix)]
pub mod reports;
pub mod schema;
pub mod selftest;
pub mod sqlite;
pub mod stats;

use crate::collectors::{
    collect_extra_account, load_extra_accounts, run_builtin_collector, BUILTIN_IDS,
};
use crate::definitions::{collect_definition, definition_failure, load_definitions};
use crate::http_guard::HttpError;
use crate::schema::{document_totals, iso, now_utc, unknown, SCHEMA_VERSION};
use crate::stats::{no_stats, stats_for};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Instant;

/// Collect all built-in providers, extra accounts, and definition-based providers into one
/// merged JSON document matching `usage_collector.py::collect_all`.
pub fn collect_all(only: Option<&[String]>, local_stats: bool, state_dir: &Path) -> Value {
    let mut providers: Vec<Value> = Vec::new();
    let now = now_utc();
    let def_reason = "definition-based provider: TMOS reads no local transcript for it";
    let (specs, definition_rows) = load_definitions(None, &BUILTIN_IDS);

    let matches_only = |id: &str| -> bool {
        match only {
            None | Some([]) => true,
            Some(list) => list.iter().any(|item| item == id),
        }
    };

    for mut row in definition_rows {
        let pid = row
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !matches_only(&pid) {
            continue;
        }
        let st = if local_stats {
            stats_for(&pid, now, state_dir, Some(def_reason))
        } else {
            no_stats("", json!({}), "local scan skipped (--no-stats)")
        };
        if let Some(obj) = row.as_object_mut() {
            obj.insert("elapsed_ms".to_string(), json!(0));
            obj.insert("stats".to_string(), st);
        }
        providers.push(row);
    }

    for &name in &BUILTIN_IDS {
        if !matches_only(name) {
            continue;
        }
        let started = Instant::now();
        let mut row = match run_builtin_collector(name, state_dir) {
            Ok(r) => r,
            Err(HttpError::HttpStatus { code, .. }) => unknown(
                name,
                &format!("HTTP {code} from the usage endpoint"),
                "api",
                "unknown",
            ),
            Err(HttpError::Network(msg)) => unknown(
                name,
                &format!("network unreachable ({msg})"),
                "api",
                "unknown",
            ),
            Err(HttpError::Timeout(msg)) => unknown(
                name,
                &format!("TimeoutError: {msg}"),
                "api",
                "error",
            ),
            Err(other) => unknown(name, &other.to_string(), "api", "error"),
        };
        let elapsed_ms = started.elapsed().as_millis() as i64;
        let st = if local_stats {
            stats_for(name, now, state_dir, None)
        } else {
            no_stats("", json!({}), "local scan skipped (--no-stats)")
        };
        if let Some(obj) = row.as_object_mut() {
            obj.insert("elapsed_ms".to_string(), json!(elapsed_ms));
            obj.insert("stats".to_string(), st);
        }
        providers.push(row);
    }

    for spec in load_extra_accounts(None) {
        if !matches_only(&spec.id) {
            continue;
        }
        providers.push(collect_extra_account(&spec, now, state_dir, local_stats));
    }

    for spec in &specs {
        if !matches_only(&spec.id) {
            continue;
        }
        let started = Instant::now();
        let mut row = match collect_definition(spec) {
            Ok(r) => r,
            Err(HttpError::HttpStatus { code, .. }) => definition_failure(
                spec,
                &format!("HTTP {code} from the definition endpoint"),
                "unknown",
            ),
            Err(HttpError::Network(msg)) => definition_failure(
                spec,
                &format!("network unreachable ({msg})"),
                "unknown",
            ),
            Err(other) => definition_failure(spec, &other.to_string(), "error"),
        };
        let elapsed_ms = started.elapsed().as_millis() as i64;
        let st = if local_stats {
            stats_for(&spec.id, now, state_dir, Some(def_reason))
        } else {
            no_stats("", json!({}), "local scan skipped (--no-stats)")
        };
        if let Some(obj) = row.as_object_mut() {
            obj.insert("elapsed_ms".to_string(), json!(elapsed_ms));
            obj.insert("stats".to_string(), st);
        }
        providers.push(row);
    }

    let totals = document_totals(&providers);
    json!({
        "schema_version": SCHEMA_VERSION,
        "observed_at": iso(now),
        "providers": providers,
        "totals": totals,
    })
}
