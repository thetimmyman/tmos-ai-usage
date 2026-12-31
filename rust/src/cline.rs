//! Stream Cline pages over the collector's private stdio channel. The caller
//! owns authentication. Only hashed identifiers and five selected fields
//! survive a refresh. The checkpoint lock covers the entire cursor walk.
use crate::schema::{iso, write_private_json_atomic};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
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

fn digest(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
    digest(key)
        && item.as_object().is_some_and(|m| m.len() == 5)
        && item["aiModelName"]
            .as_str()
            .is_some_and(|s| s.chars().count() <= 120)
        && FIELDS
            .iter()
            .all(|f| item.get(*f).is_some_and(|v| v.is_null() || number(v)))
}

fn read_state(path: &Path, cap: usize) -> io::Result<Value> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(
                json!({"schema":1, "records":{}, "cursor":null, "endpoint_exhausted":false}),
            );
        }
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(INVALID.into());
    }
    let mut raw = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut raw)?;
    if raw.len() > MAX_BYTES {
        return Err(INVALID.into());
    }
    let state: Value = serde_json::from_slice(&raw).map_err(|_| INVALID)?;
    let records = state["records"].as_object().ok_or(INVALID)?;
    if state["schema"] != 1
        || records.len() > cap
        || records.iter().any(|(k, v)| !valid(k, v))
        || state.get("cursor").is_none()
    {
        return Err(INVALID.into());
    }
    cursor(&state["cursor"])?;
    Ok(state)
}

fn page(input: &Value) -> Option<(Map<String, Value>, Option<&str>)> {
    let items = input["items"].as_array()?;
    if items.len() > 100 {
        return None;
    }
    let next = cursor(&input["nextToken"]).ok()?;
    let mut incoming = Map::new();
    for item in items {
        let id = item["id"].as_str().filter(|s| !s.is_empty())?;
        let name = item["aiModelName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown model");
        let mut row = json!({"aiModelName": name.chars().take(120).collect::<String>()});
        for field in FIELDS {
            row[field] = if number(&item[field]) {
                item[field].clone()
            } else {
                Value::Null
            };
        }
        incoming.insert(format!("{:x}", Sha256::digest(id.as_bytes())), row);
    }
    Some((incoming, next))
}

#[derive(Default)]
struct Sum {
    missing: bool,
    whole: u128,
    fractional: bool,
    high: f64,
    low: f64,
}

impl Sum {
    fn add(&mut self, value: &Value) {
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
    fn value(&self) -> Value {
        if self.missing {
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
    fields: [Sum; 4],
}

impl Totals {
    fn add(&mut self, row: &Value) {
        self.count += 1;
        for (total, field) in self.fields.iter_mut().zip(FIELDS) {
            total.add(&row[field]);
        }
    }
    fn get(&self, index: usize) -> Value {
        if self.count == 0 {
            Value::Null
        } else {
            self.fields[index].value()
        }
    }
}

fn report(state: &Value, pages: usize, max_pages: usize, reason: &str) -> Value {
    let records = state["records"].as_object().expect("validated records");
    let exhausted = state["endpoint_exhausted"] == true;
    let mut all = Totals::default();
    let mut groups: BTreeMap<&str, Totals> = BTreeMap::new();
    for row in records.values() {
        all.add(row);
        let name = row["aiModelName"].as_str().expect("validated model");
        groups.entry(name).or_default().add(row);
    }
    let models: Vec<Value> = groups.into_iter().map(|(model, totals)| json!({
        "name":model, "requests":totals.count, "input":totals.get(0), "output":totals.get(1),
        "cache_read":totals.get(2)
    })).collect();
    let max = max_pages * 100;
    json!({
        "source":"Cline paginated usage API", "observed_at":state["observed_at"],
        "metrics":{"Observed billing records":all.count, "Pages collected":pages,
                   "Input tokens":all.get(0),"Output tokens":all.get(1),"Cached tokens":all.get(2),
                   "Reported cost (unverified units)":all.get(3)},
        "models":models,
        "coverage":{"kind":"accumulated_provider_history","complete":false,
            "endpoint_exhausted":exhausted, "stored_records":all.count, "backfill_pending":!exhausted},
        "collection":{"pages":pages,"endpoint_exhausted":exhausted,"bounded":true,"max_records":max},
        "note":format!("{reason} At most {max} records fetched per refresh; previously captured records are retained when persistent history is enabled. Provider cost units are unverified and not subscription spend. Task outcomes unavailable.")
    })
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

pub fn capture(dir: &Path, at: chrono::DateTime<chrono::Utc>) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let config = message(&mut input)?;
    let scope = config["scope"]
        .as_str()
        .filter(|s| digest(s))
        .ok_or(INVALID)?;
    let max_pages = config["max_pages"]
        .as_u64()
        .filter(|&n| n <= 100)
        .ok_or(INVALID)? as usize;
    let cap = config["max_records"]
        .as_u64()
        .filter(|&n| n <= MAX_RECORDS as u64)
        .ok_or(INVALID)? as usize;
    let path = dir.join(format!("cline-history-{scope}.json"));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("cline-history.lock"))?;
    if !lock.metadata()?.is_file() {
        return Err(INVALID.into());
    }
    lock.lock()?;
    let mut state = read_state(&path, cap)?;
    let mut records = match state["records"].take() {
        Value::Object(m) => m,
        _ => return Err(INVALID.into()),
    };
    let mut current = cursor(&state["cursor"])?.map(str::to_owned);
    let mut seen = BTreeSet::new();
    if let Some(key) = &current {
        seen.insert(key.clone());
    }
    let mut pages = 0;
    let mut exhausted = false;
    let mut reason = "History backfill continues on the next refresh.";
    let mut stored = record_bytes(&records)?;
    for _ in 0..max_pages {
        send(&mut output, &json!({"cursor":current}))?;
        let response = match message(&mut input) {
            Ok(page) => page,
            // A bad provider page is retryable. A disconnected caller or a
            // broken pipe aborts the transaction without moving its cursor.
            Err(e) if e.kind() == INVALID => {
                reason = UNAVAILABLE;
                break;
            }
            Err(e) => return Err(e),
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
    let mut checkpoint = json!({"schema":1,"cursor":current,
        "endpoint_exhausted":exhausted,"observed_at":iso(at)});
    checkpoint["records"] = Value::Object(records);
    write_private_json_atomic(&checkpoint, &path)?;
    let summary = report(&checkpoint, pages, max_pages, reason);
    send(&mut output, &json!({"report":summary}))
}
