//! Stream Cline pages over a callback or the collector's private stdio channel.
//! Only hashed identifiers and five selected fields survive a refresh. The
//! checkpoint lock covers the entire cursor walk.
use crate::private_file::{self, LockMode, PrivateFileError, ReadMode};
use crate::schema::{is_hex64, iso, sha256_hex};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Read, Write};
use std::path::Path;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECORDS: usize = 100_000;
const FIELDS: [&str; 4] = [
    "promptTokens",
    "completionTokens",
    "cachedTokens",
    "costUsd",
];
const LIMIT: &str = "Local history storage limit reached; partial history retained.";
const UNAVAILABLE: &str =
    "History page unavailable; retained records remain available. Backfill retries next refresh.";
const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

pub enum PageStep {
    Page(Value),
    Unavailable,
    Abort(io::Error),
}

fn number(v: &Value) -> bool {
    v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.)
}

fn cursor(v: &Value) -> io::Result<Option<&str>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.chars().count() <= 8192 => Ok(Some(s)),
        _ => Err(INVALID.into()),
    }
}

fn valid(key: &str, item: &Value) -> bool {
    is_hex64(key)
        && item.as_object().is_some_and(|m| m.len() == 5)
        && item
            .get("aiModelName")
            .and_then(Value::as_str)
            .is_some_and(|s| s.chars().count() <= 120)
        && FIELDS
            .iter()
            .all(|f| item.get(*f).is_some_and(|v| v.is_null() || number(v)))
}

fn map_file_err(err: PrivateFileError) -> io::Error {
    match err {
        PrivateFileError::Symlink
        | PrivateFileError::NotRegular
        | PrivateFileError::NotDirectory
        | PrivateFileError::NotOwned
        | PrivateFileError::UnsafePermissions
        | PrivateFileError::UnsafeAncestor
        | PrivateFileError::TooLarge
        | PrivateFileError::InvalidPath
        | PrivateFileError::Json => INVALID.into(),
        PrivateFileError::NotFound => io::ErrorKind::NotFound.into(),
        PrivateFileError::WouldBlock => io::ErrorKind::WouldBlock.into(),
        PrivateFileError::Io(kind) => kind.into(),
    }
}

fn read_state(path: &Path, cap: usize) -> io::Result<Value> {
    let raw = match private_file::read_bounded(path, MAX_BYTES, ReadMode::Regular) {
        Ok(bytes) => bytes,
        Err(PrivateFileError::NotFound) => {
            return Ok(
                json!({"schema":1, "records":{}, "cursor":null, "endpoint_exhausted":false}),
            );
        }
        Err(err) => return Err(map_file_err(err)),
    };
    let state: Value = serde_json::from_slice(&raw).map_err(|_| INVALID)?;
    let records = state
        .get("records")
        .and_then(Value::as_object)
        .ok_or(INVALID)?;
    if state.get("schema").and_then(Value::as_u64) != Some(1)
        || records.len() > cap
        || records.iter().any(|(k, v)| !valid(k, v))
    {
        return Err(INVALID.into());
    }
    let cur = state.get("cursor").ok_or(INVALID)?;
    cursor(cur)?;
    Ok(state)
}

fn page(input: &Value) -> Option<(Map<String, Value>, Option<&str>)> {
    let items = input.get("items")?.as_array()?;
    if items.len() > 100 {
        return None;
    }
    let next = match input.get("nextToken") {
        None | Some(Value::Null) => None,
        Some(v) => cursor(v).ok()?,
    };
    let mut incoming = Map::new();
    for item in items {
        let id = item.get("id")?.as_str().filter(|s| !s.is_empty())?;
        let name = item
            .get("aiModelName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown model");
        let mut row = Map::new();
        row.insert(
            "aiModelName".to_string(),
            Value::String(name.chars().take(120).collect()),
        );
        for field in FIELDS {
            let val = match item.get(field) {
                Some(v) if number(v) => v.clone(),
                _ => Value::Null,
            };
            row.insert(field.to_string(), val);
        }
        incoming.insert(sha256_hex(id.as_bytes()), Value::Object(row));
    }
    Some((incoming, next))
}

#[derive(Default)]
pub(crate) struct MetricSum {
    missing: bool,
    whole: u128,
    fractional: bool,
    high: f64,
    low: f64,
}

impl MetricSum {
    pub(crate) fn add(&mut self, value: &Value) {
        if !number(value) {
            self.missing = true;
            return;
        }
        let Some(n) = value.as_f64() else {
            self.missing = true;
            return;
        };
        if let Some(int) = value.as_u64() {
            self.whole += u128::from(int);
        } else {
            self.fractional = true;
        }
        // Preserve small reported values when a long series mixes magnitudes.
        let next = self.high + n;
        self.low += if self.high >= n {
            (self.high - next) + n
        } else {
            (n - next) + self.high
        };
        self.high = next;
    }

    pub(crate) fn finish(&self, count: usize) -> Value {
        if count == 0 || self.missing {
            Value::Null
        } else if !self.fractional && self.whole <= u128::from(u64::MAX) {
            Value::from(self.whole as u64)
        } else {
            Value::from(self.high + self.low)
        }
    }
}

#[derive(Default)]
struct Totals {
    count: usize,
    fields: [MetricSum; 4],
}

impl Totals {
    fn add(&mut self, row: &Value) {
        self.count += 1;
        for (total, field) in self.fields.iter_mut().zip(FIELDS) {
            total.add(row.get(field).unwrap_or(&Value::Null));
        }
    }
    fn get(&self, index: usize) -> Value {
        self.fields
            .get(index)
            .map_or(Value::Null, |s| s.finish(self.count))
    }
}

fn report(state: &Value, pages: usize, max_pages: usize, reason: &str) -> io::Result<Value> {
    let records = state
        .get("records")
        .and_then(Value::as_object)
        .ok_or(INVALID)?;
    let exhausted = state.get("endpoint_exhausted") == Some(&Value::Bool(true));
    let mut all = Totals::default();
    let mut groups: BTreeMap<&str, Totals> = BTreeMap::new();
    for row in records.values() {
        all.add(row);
        let name = row
            .get("aiModelName")
            .and_then(Value::as_str)
            .ok_or(INVALID)?;
        groups.entry(name).or_default().add(row);
    }
    let models: Vec<Value> = groups
        .into_iter()
        .map(|(model, totals)| {
            json!({
                "name": model,
                "requests": totals.count,
                "input": totals.get(0),
                "output": totals.get(1),
                "cache_read": totals.get(2),
            })
        })
        .collect();
    let max = max_pages * 100;
    Ok(json!({
        "source": "Cline paginated usage API",
        "observed_at": state.get("observed_at").cloned().unwrap_or(Value::Null),
        "metrics": {
            "Observed billing records": all.count,
            "Pages collected": pages,
            "Input tokens": all.get(0),
            "Output tokens": all.get(1),
            "Cached tokens": all.get(2),
            "Reported cost (unverified units)": all.get(3),
        },
        "models": models,
        "coverage": {
            "kind": "accumulated_provider_history",
            "complete": false,
            "endpoint_exhausted": exhausted,
            "stored_records": all.count,
            "backfill_pending": !exhausted,
        },
        "collection": {
            "pages": pages,
            "endpoint_exhausted": exhausted,
            "bounded": true,
            "max_records": max,
        },
        "note": format!("{reason} At most {max} records fetched per refresh; previously captured records are retained when persistent history is enabled. Provider cost units are unverified and not subscription spend. Task outcomes unavailable."),
    }))
}

fn message(reader: &mut impl BufRead) -> io::Result<Value> {
    let mut frame = Vec::new();
    reader
        .take((MAX_BYTES + 1) as u64)
        .read_until(b'\n', &mut frame)?;
    if frame.last() != Some(&b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if frame.len() > MAX_BYTES {
        return Err(INVALID.into());
    }
    serde_json::from_slice(&frame).map_err(|_| INVALID.into())
}

fn send(writer: &mut impl Write, data: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, data)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn size(v: &Value) -> io::Result<usize> {
    Ok(serde_json::to_vec(v)?.len())
}

// Each digest key is exactly 64 ASCII bytes, plus quotes, colon and comma.
// The empty object has no entries. Count its braces in the outer envelope.
fn record_bytes(records: &Map<String, Value>) -> io::Result<usize> {
    records
        .values()
        .try_fold(0, |total, v| Ok(total + 68 + size(v)?))
}

/// Walk up to `max_pages` pages into `dir/cline-history-{scope}.json` under `cline-history.lock`
/// and return the allowlisted report summary.
pub fn collect_history<F>(
    dir: &Path,
    at: chrono::DateTime<chrono::Utc>,
    scope: &str,
    max_pages: usize,
    cap: usize,
    mut fetch_page: F,
) -> io::Result<Value>
where
    F: FnMut(Option<&str>) -> PageStep,
{
    if !is_hex64(scope) || max_pages > 100 || cap > MAX_RECORDS {
        return Err(INVALID.into());
    }
    private_file::ensure_private_dir(dir).map_err(map_file_err)?;
    let path = dir.join(format!("cline-history-{scope}.json"));
    let _lock = private_file::lock_file(&dir.join("cline-history.lock"), LockMode::Exclusive)
        .map_err(map_file_err)?;

    let mut state = read_state(&path, cap)?;
    let mut records = match state.get_mut("records").map(Value::take) {
        Some(Value::Object(m)) => m,
        _ => return Err(INVALID.into()),
    };
    let mut current = cursor(state.get("cursor").ok_or(INVALID)?)?.map(str::to_owned);
    let mut seen = BTreeSet::new();
    if let Some(key) = &current {
        seen.insert(key.clone());
    }
    let mut pages = 0;
    let mut exhausted = false;
    let mut reason = "History backfill continues on the next refresh.";
    let mut stored = record_bytes(&records)?;

    for _ in 0..max_pages {
        let response = match fetch_page(current.as_deref()) {
            PageStep::Page(p) => p,
            PageStep::Unavailable => {
                reason = UNAVAILABLE;
                break;
            }
            PageStep::Abort(err) => return Err(err),
        };
        let Some((incoming, next)) = page(&response) else {
            reason = UNAVAILABLE;
            break;
        };
        let mut count = records.len();
        let mut proposed = stored + record_bytes(&incoming)?;
        for id in incoming.keys() {
            if let Some(old) = records.get(id) {
                proposed -= 68 + size(old)?;
            } else {
                count += 1;
            }
        }
        if count > cap {
            reason = LIMIT;
            break;
        }
        pages += 1;
        // Reserve space for schema, timestamp and flags. Only serialize the
        // page delta to check the limit; never clone the accumulated map.
        if proposed + size(&json!(next))? + 256 > MAX_BYTES - 1024 {
            reason = LIMIT;
            break;
        }
        records.extend(incoming);
        stored = proposed;
        let Some(next) = next.filter(|s| !s.is_empty()) else {
            exhausted = true;
            current = None;
            reason = "Reached the end of this provider history walk. The next refresh starts a new walk for updates.";
            break;
        };
        if !seen.insert(next.to_owned()) {
            current = None;
            reason = "Repeated provider cursor; retained records preserved and next refresh restarts the walk.";
            break;
        }
        current = Some(next.to_owned());
    }

    let mut checkpoint = json!({
        "schema": 1,
        "cursor": current,
        "endpoint_exhausted": exhausted,
        "observed_at": iso(at),
    });
    if let Some(obj) = checkpoint.as_object_mut() {
        obj.insert("records".to_string(), Value::Object(records));
    }
    private_file::write_json_atomic(&path, &checkpoint, false).map_err(map_file_err)?;
    report(&checkpoint, pages, max_pages, reason)
}

pub fn capture(dir: &Path, at: chrono::DateTime<chrono::Utc>) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let config = message(&mut input)?;
    let scope = config
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
        .ok_or(INVALID)?;
    let max_pages = config
        .get("max_pages")
        .and_then(Value::as_u64)
        .filter(|&n| n <= 100)
        .ok_or(INVALID)? as usize;
    let cap = config
        .get("max_records")
        .and_then(Value::as_u64)
        .filter(|&n| n <= MAX_RECORDS as u64)
        .ok_or(INVALID)? as usize;

    let summary = collect_history(dir, at, scope, max_pages, cap, |cur| {
        if let Err(err) = send(&mut output, &json!({"cursor": cur})) {
            return PageStep::Abort(err);
        }
        match message(&mut input) {
            Ok(page) => PageStep::Page(page),
            // A bad provider page is retryable. A disconnected caller or a
            // broken pipe aborts the transaction without moving its cursor.
            Err(e) if e.kind() == INVALID => PageStep::Unavailable,
            Err(e) => PageStep::Abort(e),
        }
    })?;
    send(&mut output, &json!({"report": summary}))
}
