use chrono::{DateTime, Local, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tempfile::NamedTempFile;

pub const SCHEMA_VERSION: u32 = 3;
pub const TIMEOUT_S: f64 = 8.0;
pub const USER_AGENT: &str = "tmos-usage-collector/0.1 (+shell/plugins/tmos.usage)";
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const STATS_DAYS: i64 = 30;
pub const STATS_CACHE_VERSION: u32 = 7;
pub const LIMIT_SNAPSHOT_MAX_FILES: usize = 600;

pub const DURATION_WINDOWS: [(f64, &str); 3] = [
    (18_000.0, "5h"),
    (604_800.0, "week"),
    (2_592_000.0, "month"),
];

pub fn window_order(name: &str) -> usize {
    match name {
        "5h" => 0,
        "week" => 1,
        "month" => 2,
        _ => 99,
    }
}

pub fn is_valid_window_name(name: &str) -> bool {
    matches!(name, "5h" | "week" | "month")
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9_\-]{24,}|(?:sk|pk|eyJ|cline|usr)[A-Za-z0-9_\-\.]{12,}")
            .expect("valid token regex")
    })
}

/// One short line, with any key-shaped run replaced. Every `note` goes through here.
pub fn scrub(text: &str) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = token_re().replace_all(&collapsed, "<redacted>");
    redacted.chars().take(180).collect()
}

pub fn now_utc() -> DateTime<Utc> {
    Utc::now()
}

/// Format a UTC timestamp matching Python's `dt.astimezone(timezone.utc).isoformat().replace("+00:00", "Z")`.
pub fn iso(dt: DateTime<Utc>) -> String {
    if dt.timestamp_subsec_micros() == 0 {
        dt.to_rfc3339_opts(SecondsFormat::Secs, true)
    } else {
        dt.to_rfc3339_opts(SecondsFormat::Micros, true)
    }
}

pub fn iso_opt(dt: Option<DateTime<Utc>>) -> Option<String> {
    dt.map(iso)
}

/// ISO-8601 with Z, offsets, or fractional seconds; None on anything else.
pub fn parse_iso(value: &Value) -> Option<DateTime<Utc>> {
    let s = value.as_str()?.trim();
    parse_iso_str(s)
}

pub fn parse_iso_str(s: &str) -> Option<DateTime<Utc>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    // Try ISO-8601 with space separator or without timezone (naive -> UTC)
    let normalized = trimmed.replace(' ', "T");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    None
}

/// Convert epoch seconds or milliseconds to UTC DateTime.
pub fn from_epoch(value: &Value, unit: &str) -> Option<DateTime<Utc>> {
    let raw = json_num(value)?;
    let seconds = if unit == "ms" { raw / 1000.0 } else { raw };
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let whole = seconds.floor() as i64;
    let nanos = ((seconds - seconds.floor()) * 1_000_000_000.0).round() as u32;
    Utc.timestamp_opt(whole, nanos.min(999_999_999)).single()
}

/// A finite float from a JSON number, or None for bool/non-number.
pub fn json_num(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// An integer from whatever a transcript held: never panics, never invents.
pub fn json_int(value: &Value) -> i64 {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                u.min(i64::MAX as u64) as i64
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| f.trunc() as i64)
            .unwrap_or(0),
        _ => 0,
    }
}

pub fn round_1(value: f64) -> f64 {
    let r = (value * 10.0).round() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn round_2(value: f64) -> f64 {
    let r = (value * 100.0).round() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn clamp_pct(value: f64) -> f64 {
    round_1(value.clamp(0.0, 100.0))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Window {
    pub name: String,
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub resets_at: Option<String>,
    pub resets_in_s: Option<i64>,
}

/// One window row. `remaining_pct` and `resets_in_s` are derived here and nowhere else.
pub fn window(
    name: &str,
    used_pct: f64,
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Window {
    let used = clamp_pct(used_pct);
    let remaining = round_1(100.0 - used);
    let resets_in_s = resets_at.map(|r| {
        let diff_secs = (r - now).num_milliseconds() as f64 / 1000.0;
        (diff_secs.trunc() as i64).max(0)
    });
    Window {
        name: name.to_string(),
        used_pct: used,
        remaining_pct: remaining,
        resets_at: iso_opt(resets_at),
        resets_in_s,
    }
}

pub fn window_for_duration(seconds: &Value) -> Option<&'static str> {
    let val = json_num(seconds)?;
    for (length, name) in DURATION_WINDOWS {
        if (val - length).abs() <= length * 0.2 {
            return Some(name);
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Balance {
    pub remaining: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funded: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spent: Option<f64>,
    pub currency: String,
    pub estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaGroup {
    pub name: String,
    pub windows: Vec<Window>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DayRow {
    pub date: String,
    pub tokens: i64,
    pub prompts: i64,
    pub sessions: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRow {
    pub id: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub total_tokens: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatsTotals {
    pub tokens: i64,
    pub prompts: i64,
    pub sessions: i64,
    pub active_days: usize,
    pub first_date: String,
    pub last_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatsDocument {
    pub available: bool,
    pub source: String,
    pub coverage_days: i64,
    pub daily: Vec<DayRow>,
    pub recent_days: Vec<DayRow>,
    pub today: DayRow,
    pub totals: StatsTotals,
    pub models: Vec<ModelRow>,
    pub scan: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Build a provider record matching `usage_collector.py::record(...)`.
pub fn record(
    provider: &str,
    status: &str,
    source: &str,
    plan: Option<String>,
    mut windows: Vec<Window>,
    note: &str,
    observed_at: Option<DateTime<Utc>>,
) -> Value {
    windows.sort_by_key(|w| window_order(&w.name));
    let mut obj = Map::new();
    obj.insert("provider".to_string(), Value::String(provider.to_string()));
    obj.insert(
        "plan".to_string(),
        match plan {
            Some(p) => Value::String(p),
            None => Value::Null,
        },
    );
    obj.insert(
        "windows".to_string(),
        serde_json::to_value(windows).unwrap_or_else(|_| Value::Array(vec![])),
    );
    obj.insert("source".to_string(), Value::String(source.to_string()));
    obj.insert(
        "observed_at".to_string(),
        Value::String(iso(observed_at.unwrap_or_else(now_utc))),
    );
    obj.insert("status".to_string(), Value::String(status.to_string()));
    obj.insert(
        "note".to_string(),
        Value::String(if note.is_empty() {
            String::new()
        } else {
            scrub(note)
        }),
    );
    Value::Object(obj)
}

pub fn unknown(provider: &str, reason: &str, source: &str, status: &str) -> Value {
    record(provider, status, source, None, vec![], reason, None)
}

pub fn local_day(when: DateTime<Utc>) -> String {
    when.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    let home = home_dir().to_string_lossy().to_string();
    if !home.is_empty() && text.starts_with(&(home.clone() + "/")) {
        format!("~{}", &text[home.len()..])
    } else if text == home {
        "~".to_string()
    } else {
        text
    }
}

pub fn default_state_dir() -> PathBuf {
    for name in ["TMOS_USAGE_STATE_DIR", "TMOS_STATE_DIR"] {
        if let Ok(val) = env::var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return expand_tilde(trimmed);
            }
        }
    }
    expand_tilde("~/.local/state/tmos-ai-usage")
}

pub fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// `$NAME`, else `NAME=...` from a shell-style env file (`~/secrets/*.env`). Never printed.
pub fn env_or_file_key(env_name: &str, env_files: &[PathBuf]) -> Option<String> {
    if let Ok(val) = env::var(env_name) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let prefix = format!("{env_name}=");
    for path in env_files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for raw_line in text.lines() {
            let mut line = raw_line.trim();
            if let Some(stripped) = line.strip_prefix("export ") {
                line = stripped.trim();
            }
            if !line.starts_with(&prefix) {
                continue;
            }
            if let Some((_, rhs)) = line.split_once('=') {
                let candidate = rhs.trim().trim_matches(|c| c == '\'' || c == '"');
                if !candidate.is_empty() {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    None
}

/// Atomic JSON write: temp file in same dir + fsync + rename.
pub fn write_cache_atomic(document: &Value, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::with_prefix_in(".usage-", parent)?;
    let serialized = serde_json::to_string_pretty(document)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    tmp.write_all(serialized.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Atomic JSON write with 0600 permissions (for gate/lock files).
pub fn write_private_json_atomic(document: &Value, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::with_prefix_in(".gate-", parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    }
    let serialized = serde_json::to_string(document)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    tmp.write_all(serialized.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Compute `document_totals(providers)` matching Python's `usage_collector.py`.
pub fn document_totals(providers: &[Value]) -> Value {
    let mut today: i64 = 0;
    let mut week: i64 = 0;
    let mut window_total: i64 = 0;
    let mut with_limits: usize = 0;
    let mut with_stats: usize = 0;

    for row in providers {
        if row
            .get("windows")
            .and_then(|w| w.as_array())
            .is_some_and(|arr| !arr.is_empty())
        {
            with_limits += 1;
        }
        let Some(stats) = row.get("stats").and_then(|s| s.as_object()) else {
            continue;
        };
        if stats.get("available").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        with_stats += 1;
        if let Some(current) = stats.get("today").and_then(|v| v.as_object()) {
            if let Some(t) = current.get("tokens") {
                today += json_int(t);
            }
        }
        if let Some(days) = stats.get("recent_days").and_then(|v| v.as_array()) {
            for day in days {
                if let Some(t) = day.get("tokens") {
                    week += json_int(t);
                }
            }
        }
        if let Some(days) = stats.get("daily").and_then(|v| v.as_array()) {
            for day in days {
                if let Some(t) = day.get("tokens") {
                    window_total += json_int(t);
                }
            }
        }
    }

    json!({
        "tokens_today": today,
        "tokens_7d": week,
        "tokens_window": window_total,
        "providers_reported": providers.len(),
        "providers_with_limits": with_limits,
        "providers_with_stats": with_stats,
    })
}

/// Acquire a non-blocking exclusive flock on `path` (returning `Ok(None)` if already locked).
#[cfg(unix)]
pub fn try_lock_exclusive(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(Some(file))
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock
            || err.raw_os_error() == Some(libc::EWOULDBLOCK)
        {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

pub fn token_fingerprint(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &hash[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in hash {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn blank_bucket() -> HashMap<String, i64> {
    let mut m = HashMap::new();
    m.insert("input_tokens".to_string(), 0);
    m.insert("output_tokens".to_string(), 0);
    m.insert("cache_read_tokens".to_string(), 0);
    m.insert("cache_write_tokens".to_string(), 0);
    m.insert("total_tokens".to_string(), 0);
    m
}
