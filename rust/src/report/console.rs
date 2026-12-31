//! Optional OpenCode Console CSV reports. Workspace charges are separate from
//! personal Go subscription spend and are computed in exact microcents (10^-8 USD).

use crate::private_file::{self, PrivateFileError};
use crate::report::{iso_utc_offset, parse_timestamp_utc, FetchError, Fetcher};
use crate::schema::sha256_hex;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;
use std::env;
use std::path::Path;

pub const URL: &str =
    "https://opencode.ai/console/api/v1/usage/export?scope=organization&range=30d";
pub const MAX_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_RECORDS: usize = 100_000;
const MICROCENTS_PER_USD: u128 = 100_000_000;

pub const TOKEN_FIELDS: [&str; 6] = [
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "cache_read_tokens",
    "cache_write_5m_tokens",
    "cache_write_1h_tokens",
];

const REQUIRED_HEADERS: [&str; 12] = [
    "id",
    "provider",
    "model",
    "billing_source",
    "cost_micro_cents",
    "created_at",
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "cache_read_tokens",
    "cache_write_5m_tokens",
    "cache_write_1h_tokens",
];

const CONSOLE_NOTE: &str = "Workspace export snapshot, which may include other members, API products and web search. Console microcents converted at 100,000,000 per USD. Zero charges may include free, BYOK or unclassified usage. These are not Go subscription payments or validated tasks.";

#[derive(Debug, thiserror::Error)]
pub enum ConsoleError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("fetch failed: {0}")]
    Fetch(#[from] FetchError),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    provider: String,
    model: String,
    service: String,
    funding: String,
    at: DateTime<Utc>,
    at_iso: String,
    microcents: u128,
    tokens: [Option<u64>; 6],
}

fn parse_csv(text: &str) -> Result<Vec<Vec<String>>, ConsoleError> {
    let (mut rows, mut row, mut field) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut started, mut has_content) = (false, false, false);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if !started => {
                quoted = true;
                started = true;
                has_content = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                started = false;
                has_content = true;
            }
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                if has_content {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                field.clear();
                started = false;
                has_content = false;
            }
            c => {
                field.push(c);
                started = true;
                has_content = true;
            }
        }
    }
    if quoted {
        return Err(ConsoleError::Invalid("malformed CSV syntax"));
    }
    if has_content {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

fn ascii_uint(raw: Option<&str>, optional: bool) -> Result<Option<u128>, ConsoleError> {
    let s = raw.ok_or(ConsoleError::Invalid("invalid CSV count"))?;
    if optional && s.is_empty() {
        return Ok(None);
    }
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConsoleError::Invalid("invalid CSV count"));
    }
    s.parse::<u128>()
        .map(Some)
        .map_err(|_| ConsoleError::Invalid("invalid CSV count"))
}

fn microcents_to_usd(total: u128) -> Result<Value, ConsoleError> {
    let text = format!(
        "{}.{:08}",
        total / MICROCENTS_PER_USD,
        total % MICROCENTS_PER_USD
    );
    let val: f64 = text
        .parse()
        .map_err(|_| ConsoleError::Invalid("numeric overflow"))?;
    Number::from_f64(val)
        .map(Value::Number)
        .ok_or(ConsoleError::Invalid("numeric overflow"))
}

pub fn parse_with_limits(
    raw: &[u8],
    observed_at: DateTime<Utc>,
    max_bytes: usize,
    max_records: usize,
) -> Result<Value, ConsoleError> {
    if raw.len() > max_bytes {
        return Err(ConsoleError::Invalid("CSV exceeds safe report limit"));
    }
    let decoded =
        std::str::from_utf8(raw).map_err(|_| ConsoleError::Invalid("invalid UTF-8 in CSV"))?;
    let rows = parse_csv(decoded.strip_prefix('\u{FEFF}').unwrap_or(decoded))?;
    let Some((header, data_rows)) = rows.split_first() else {
        return Err(ConsoleError::Invalid("unsupported Console CSV schema"));
    };
    let columns: HashMap<&str, usize> = header
        .iter()
        .enumerate()
        .map(|(i, h)| (h.as_str(), i))
        .collect();
    if REQUIRED_HEADERS.iter().any(|h| !columns.contains_key(h)) {
        return Err(ConsoleError::Invalid("unsupported Console CSV schema"));
    }

    fn col<'a>(cols: &HashMap<&str, usize>, r: &'a [String], name: &str) -> Option<&'a str> {
        cols.get(name).and_then(|&i| r.get(i)).map(String::as_str)
    }

    let mut records: HashMap<String, Row> = HashMap::new();
    for r in data_rows {
        if records.len() >= max_records {
            return Err(ConsoleError::Invalid("CSV record limit exceeded"));
        }
        let id = col(&columns, r, "id")
            .filter(|s| !s.is_empty())
            .ok_or(ConsoleError::Invalid("missing record identity"))?;
        let at = col(&columns, r, "created_at")
            .and_then(parse_timestamp_utc)
            .ok_or(ConsoleError::Invalid("invalid CSV timestamp"))?;
        let microcents = ascii_uint(col(&columns, r, "cost_micro_cents"), false)?
            .ok_or(ConsoleError::Invalid("invalid CSV count"))?;
        let mut tokens = [None; 6];
        for (slot, field) in tokens.iter_mut().zip(TOKEN_FIELDS) {
            *slot = match ascii_uint(col(&columns, r, field), true)? {
                None => None,
                Some(v) => {
                    Some(u64::try_from(v).map_err(|_| ConsoleError::Invalid("invalid CSV count"))?)
                }
            };
        }
        let parsed = Row {
            provider: col(&columns, r, "provider")
                .ok_or(ConsoleError::Invalid("unsupported Console CSV schema"))?
                .to_string(),
            model: col(&columns, r, "model")
                .ok_or(ConsoleError::Invalid("unsupported Console CSV schema"))?
                .to_string(),
            service: col(&columns, r, "service")
                .filter(|s| !s.is_empty())
                .unwrap_or("inference")
                .to_string(),
            funding: col(&columns, r, "billing_source")
                .ok_or(ConsoleError::Invalid("unsupported Console CSV schema"))?
                .to_string(),
            at,
            at_iso: iso_utc_offset(at),
            microcents,
            tokens,
        };
        if let Some(prev) = records.get(id) {
            if prev != &parsed {
                return Err(ConsoleError::Invalid("conflicting CSV record"));
            }
        } else {
            records.insert(id.to_string(), parsed);
        }
    }

    let mut total_microcents = 0u128;
    let mut first_at: Option<(DateTime<Utc>, String)> = None;
    let mut last_at: Option<(DateTime<Utc>, String)> = None;
    let mut sums = [(0u64, false, false); 6];
    for rec in records.values() {
        total_microcents = total_microcents
            .checked_add(rec.microcents)
            .ok_or(ConsoleError::Invalid("numeric overflow"))?;
        if first_at.as_ref().is_none_or(|(p, _)| rec.at < *p) {
            first_at = Some((rec.at, rec.at_iso.clone()));
        }
        if last_at.as_ref().is_none_or(|(p, _)| rec.at > *p) {
            last_at = Some((rec.at, rec.at_iso.clone()));
        }
        if rec.service == "inference" {
            for (slot, val) in sums.iter_mut().zip(rec.tokens) {
                slot.1 = true;
                match val {
                    Some(v) => {
                        slot.0 = slot
                            .0
                            .checked_add(v)
                            .ok_or(ConsoleError::Invalid("numeric overflow"))?;
                    }
                    None => slot.2 = true,
                }
            }
        }
    }

    let mut metrics = Map::new();
    metrics.insert("Console records".to_string(), json!(records.len()));
    metrics.insert(
        "Console billed USD (workspace)".to_string(),
        microcents_to_usd(total_microcents)?,
    );
    for (field, (sum, any_inf, missing)) in TOKEN_FIELDS.iter().zip(sums) {
        let val = if any_inf && !missing {
            json!(sum)
        } else {
            Value::Null
        };
        metrics.insert(format!("Console {}", field.replace('_', " ")), val);
    }

    Ok(json!({
        "source": "OpenCode Console workspace CSV",
        "observed_at": iso_utc_offset(observed_at),
        "source_sha256": sha256_hex(raw),
        "metrics": Value::Object(metrics),
        "first_record_at": first_at.map(|(_, s)| s),
        "last_record_at": last_at.map(|(_, s)| s),
        "note": CONSOLE_NOTE,
    }))
}

pub fn parse(raw: &[u8], observed_at: DateTime<Utc>) -> Result<Value, ConsoleError> {
    parse_with_limits(raw, observed_at, MAX_BYTES, MAX_RECORDS)
}

pub fn fetch_with_key(
    state_dir: &Path,
    key: Option<&str>,
    now: DateTime<Utc>,
    fetcher: &dyn Fetcher,
) -> Result<Option<Value>, ConsoleError> {
    let Some(token) = key.filter(|k| !k.is_empty()) else {
        return Ok(None);
    };
    let auth = format!("Bearer {token}");
    let raw = fetcher.get(
        URL,
        &[
            ("Authorization", auth.as_str()),
            ("Accept", "text/csv"),
            ("User-Agent", "TMOS-AI-Usage/0.3"),
        ],
        MAX_BYTES,
    )?;
    let mut report = parse(&raw, now)?;
    let mtime = now.timestamp() as f64 + f64::from(now.timestamp_subsec_nanos()) / 1e9;
    if let Some(obj) = report.as_object_mut() {
        obj.insert("source_modified_at".to_string(), json!(mtime));
    }
    private_file::ensure_private_dir(state_dir)?;
    private_file::write_json_atomic(&state_dir.join("console-summary.json"), &report, false)?;
    Ok(Some(report))
}

pub fn fetch(
    state_dir: &Path,
    now: DateTime<Utc>,
    fetcher: &dyn Fetcher,
) -> Result<Option<Value>, ConsoleError> {
    let key = env::var("OPENCODE_CONSOLE_SERVICE_KEY").ok();
    fetch_with_key(state_dir, key.as_deref(), now, fetcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn make_csv(extra_header: &str, rows: &[&str]) -> Vec<u8> {
        let mut out = format!(
            "id,provider,model,billing_source,cost_micro_cents,created_at,input_tokens,output_tokens,reasoning_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens{extra_header}\n"
        );
        for r in rows {
            out.push_str(r);
            out.push('\n');
        }
        out.into_bytes()
    }

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 14, 30, 0).unwrap()
    }

    struct StubFetcher(Vec<u8>);
    impl Fetcher for StubFetcher {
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
    fn exact_microcents_dedup_bom_non_inference_and_privacy() {
        let row = "rec-1,opencode,demo,managed-inference,125000000,2026-11-04T12:00:00Z,10,10,10,10,10,10,person@example.invalid";
        let mut blob = b"\xEF\xBB\xBF".to_vec();
        blob.extend_from_slice(&make_csv(",user_email", &[row, row]));
        let report = parse(&blob, fixed_now()).unwrap();
        assert_eq!(report["metrics"]["Console billed USD (workspace)"], 1.25);
        assert_eq!(report["metrics"]["Console records"], 1);
        assert_eq!(report["metrics"]["Console input tokens"], 10);
        assert!(!report.to_string().contains("person@example.invalid"));
        assert!(report.get("validated_tasks").is_none());

        // Non-inference service counts toward workspace billed USD, excluded from inference tokens.
        let search = "rec-2,opencode,web,managed,50000000,2026-11-04T13:00:00Z,,,,,,,web-search";
        let mixed = parse(&make_csv(",service", &[search]), fixed_now()).unwrap();
        assert_eq!(mixed["metrics"]["Console billed USD (workspace)"], 0.5);
        assert_eq!(mixed["metrics"]["Console input tokens"], Value::Null);

        // Header-only empty CSV.
        let empty = parse(&make_csv("", &[]), fixed_now()).unwrap();
        assert_eq!(empty["metrics"]["Console records"], 0);
        assert_eq!(empty["metrics"]["Console billed USD (workspace)"], 0.0);
        assert_eq!(empty["first_record_at"], Value::Null);
    }

    #[test]
    fn unknown_tokens_bad_schema_conflict_utf8_and_limits() {
        let missing = "rec-1,opencode,demo,managed,100,2026-11-04T12:00:00Z,,10,10,10,10,10";
        let report = parse(&make_csv("", &[missing]), fixed_now()).unwrap();
        assert_eq!(report["metrics"]["Console input tokens"], Value::Null);
        assert_eq!(report["metrics"]["Console output tokens"], 10);

        assert!(parse(b"wrong,headers\na,b\n", fixed_now()).is_err());
        assert!(parse(&[0xff, 0xfe], fixed_now()).is_err());
        let bad_cost = "rec-1,opencode,demo,managed,nan,2026-11-04T12:00:00Z,1,1,1,1,1,1";
        assert!(parse(&make_csv("", &[bad_cost]), fixed_now()).is_err());

        let r_a = "rec-1,opencode,demo,managed,100,2026-11-04T12:00:00Z,1,10,1,1,1,1";
        let r_b = "rec-1,opencode,demo,managed,100,2026-11-04T12:00:00Z,1,11,1,1,1,1";
        assert!(parse(&make_csv("", &[r_a, r_b]), fixed_now()).is_err());

        let one = make_csv("", &[r_a]);
        assert!(parse_with_limits(&one, fixed_now(), one.len(), 1).is_ok());
        assert!(parse_with_limits(&one, fixed_now(), one.len() - 1, 1).is_err());
        let two = make_csv(
            "",
            &[
                r_a,
                "rec-2,opencode,demo,managed,100,2026-11-04T12:00:00Z,1,10,1,1,1,1",
            ],
        );
        assert!(parse_with_limits(&two, fixed_now(), two.len(), 1).is_err());
    }

    #[test]
    fn api_snapshot_orders_against_manual_exports_without_retaining_key() {
        let dir = tempfile::tempdir().unwrap();
        let row = "rec-1,opencode,demo,managed,50000000,2026-11-04T12:00:00Z,5,5,0,0,0,0,private@example.invalid";
        let fetcher = StubFetcher(make_csv(",user_email", &[row]));
        let now = fixed_now();
        assert!(fetch_with_key(dir.path(), None, now, &fetcher)
            .unwrap()
            .is_none());

        let report = fetch_with_key(dir.path(), Some("svc-key-secret-value"), now, &fetcher)
            .unwrap()
            .unwrap();
        assert_eq!(report["source_modified_at"], now.timestamp() as f64);
        let stored_path = dir.path().join("console-summary.json");
        assert_eq!(
            fs::metadata(&stored_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let stored = fs::read_to_string(&stored_path).unwrap();
        assert!(!stored.contains("svc-key-secret-value"));
        assert!(!stored.contains("private@example.invalid"));
    }
}
