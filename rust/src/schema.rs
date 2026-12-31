use chrono::{
    DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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

pub fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub fn truncate_micros(dt: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(dt.timestamp_micros()).unwrap_or(dt)
}

/// Strict `YYYY-MM-DD` date parser rejecting signed/short years and year 0000.
pub fn parse_iso_date(s: &str) -> Option<NaiveDate> {
    let b = s.as_bytes();
    if b.len() != 10
        || b.get(4) != Some(&b'-')
        || b.get(7) != Some(&b'-')
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return None;
    }
    let year: i32 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if year < 1 {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

/// Parse an offset-aware ISO-8601 timestamp into UTC at microsecond precision. Rejects naive
/// strings, and times outside the years 1 to 9999 in UTC, which no reader of our files accepts.
pub fn parse_utc_aware(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let utc = |dt: DateTime<FixedOffset>| {
        let when = truncate_micros(dt.with_timezone(&Utc));
        (1..=9999).contains(&when.year()).then_some(when)
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return utc(dt);
    }
    let mut normalized = trimmed.replace(' ', "T");
    if normalized.ends_with('z') {
        normalized.pop();
        normalized.push('Z');
    }
    DateTime::parse_from_rfc3339(&normalized)
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%#z"))
        .or_else(|_| DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M%#z"))
        .ok()
        .and_then(utc)
}

/// ISO-8601 with Z, offsets, fractional seconds, naive UTC, or date-only; None on anything else.
pub fn parse_iso(value: &Value) -> Option<DateTime<Utc>> {
    let s = value.as_str()?.trim();
    parse_iso_str(s)
}

pub fn parse_iso_str(s: &str) -> Option<DateTime<Utc>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(dt) = parse_utc_aware(trimmed) {
        return Some(dt);
    }
    let normalized = trimmed.replace(' ', "T");
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M"))
    {
        return Some(truncate_micros(Utc.from_utc_datetime(&naive)));
    }
    parse_iso_date(trimmed)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|naive| Utc.from_utc_datetime(&naive))
}

pub fn add_duration_secs(now: DateTime<Utc>, secs: f64) -> Option<DateTime<Utc>> {
    if !secs.is_finite() || secs.abs() > 1e12 {
        return None;
    }
    let millis = (secs * 1000.0).round();
    if !millis.is_finite() || millis < i64::MIN as f64 || millis >= i64::MAX as f64 {
        return None;
    }
    now.checked_add_signed(chrono::Duration::milliseconds(millis as i64))
}

/// Convert epoch seconds or milliseconds to UTC DateTime.
pub fn from_epoch(value: &Value, unit: &str) -> Option<DateTime<Utc>> {
    let raw = json_num(value)?;
    let seconds = if unit == "ms" { raw / 1000.0 } else { raw };
    if seconds <= 0.0 {
        return None;
    }
    epoch_seconds(seconds)
}

/// Epoch seconds as a time rounded to the microsecond, or None outside the years 1 to 9999.
pub fn epoch_seconds(seconds: f64) -> Option<DateTime<Utc>> {
    if !seconds.is_finite() || seconds.abs() > 1e12 {
        return None;
    }
    let whole = seconds.floor();
    let micros = ((seconds - whole) * 1_000_000.0).round_ties_even() as i64;
    let when = DateTime::from_timestamp_micros(whole as i64 * 1_000_000 + micros)?;
    (1..=9999).contains(&when.year()).then_some(when)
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
    let r = (value * 10.0).round_ties_even() / 10.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn round_2(value: f64) -> f64 {
    let r = (value * 100.0).round_ties_even() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub fn clamp_pct(value: f64) -> f64 {
    if value.is_nan() {
        return 0.0;
    }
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
        resets_at: resets_at.map(iso),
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

/// Build a provider record.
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
    let raw_home = home_dir().to_string_lossy().to_string();
    let home = if raw_home.len() > 1 {
        raw_home.trim_end_matches('/')
    } else {
        raw_home.as_str()
    };
    if !home.is_empty() && home != "/" && text.starts_with(&format!("{home}/")) {
        format!("~{}", &text[home.len()..])
    } else if !home.is_empty() && text == home {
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

/// Locate the plugin's own root directory from `$TMOS_USAGE_PLUGIN_DIR` or from
/// the canonicalized running executable path, never from the current directory.
pub fn plugin_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = env::var("TMOS_USAGE_PLUGIN_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            let expanded = expand_tilde(trimmed);
            return Some(fs::canonicalize(&expanded).unwrap_or(expanded));
        }
    }
    let exe = env::current_exe().ok()?;
    let resolved = fs::canonicalize(&exe).unwrap_or(exe);
    let parent = resolved.parent()?;
    if parent.file_name().and_then(|s| s.to_str()) == Some("bin") {
        return parent.parent().map(Path::to_path_buf);
    }
    let mut cursor = Some(parent);
    for _ in 0..5 {
        let Some(dir) = cursor else { break };
        if dir.join("manifest.json").is_file()
            || dir
                .join("collector")
                .join("offer-observations.json")
                .is_file()
            || dir.join("bin").join("tmos-ai-task").is_file()
        {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    parent.parent().map(Path::to_path_buf)
}

/// Locate a plugin-bundled asset (such as `collector/fixtures` or
/// `collector/offer-observations.json`) inside the plugin's own folder,
/// never falling back to the current working directory.
pub fn find_plugin_asset(rel: &str) -> Option<PathBuf> {
    let candidate = plugin_dir()?.join(rel);
    candidate
        .exists()
        .then(|| fs::canonicalize(&candidate).unwrap_or(candidate))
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

/// Atomic compact JSON write with 0600 permissions (for gate/cache files).
#[cfg(unix)]
pub fn write_private_json_atomic(document: &Value, path: &Path) -> std::io::Result<()> {
    crate::private_file::write_json_atomic(path, document, false)
        .map_err(|err| std::io::Error::other(err.to_string()))
}

/// Compute `document_totals(providers)`.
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
                today = today.saturating_add(json_int(t));
            }
        }
        if let Some(days) = stats.get("recent_days").and_then(|v| v.as_array()) {
            for day in days {
                if let Some(t) = day.get("tokens") {
                    week = week.saturating_add(json_int(t));
                }
            }
        }
        if let Some(days) = stats.get("daily").and_then(|v| v.as_array()) {
            for day in days {
                if let Some(t) = day.get("tokens") {
                    window_total = window_total.saturating_add(json_int(t));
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

pub fn token_fingerprint(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &hash[..8] {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Percent-encode one URL path segment (RFC 3986 unreserved characters pass through).
pub fn encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in hash {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Write a JSON string escaped identically to Python `json.dumps(s, ensure_ascii=True)`.
pub fn py_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (' '..='~').contains(&c) => out.push(c),
            c if (c as u32) <= 0xFFFF => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{u:04x}");
                }
            }
        }
    }
    out.push('"');
}

fn write_py_float(out: &mut String, f: f64) -> Option<()> {
    if !f.is_finite() {
        return None;
    }
    if f == 0.0 {
        out.push_str(if f.is_sign_negative() { "-0.0" } else { "0.0" });
        return Some(());
    }
    if f.is_sign_negative() {
        out.push('-');
    }
    let raw = serde_json::to_string(&f.abs()).ok()?;
    let (mant, exp) = match raw.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (raw.as_str(), 0),
    };
    let (mut digits, mut int_len, mut dot) = (String::new(), 0i32, false);
    for ch in mant.chars() {
        if ch == '.' {
            dot = true;
        } else {
            digits.push(ch);
            if !dot {
                int_len += 1;
            }
        }
    }
    let lo = digits.find(|c| c != '0')?;
    let hi = digits.rfind(|c| c != '0')?;
    let sig = digits.get(lo..=hi)?;
    let sci = exp + int_len - 1 - lo as i32;

    if !(-4..16).contains(&sci) {
        let mut chars = sig.chars();
        if let Some(first) = chars.next() {
            out.push(first);
            if !chars.as_str().is_empty() {
                out.push('.');
                out.push_str(chars.as_str());
            }
        }
        let _ = if sci < 0 {
            write!(out, "e-{:02}", -sci)
        } else {
            write!(out, "e+{sci:02}")
        };
    } else if sci < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-sci - 1) as usize));
        out.push_str(sig);
    } else {
        let n = (sci + 1) as usize;
        if n >= sig.len() {
            out.push_str(sig);
            out.extend(std::iter::repeat_n('0', n - sig.len()));
            out.push_str(".0");
        } else if let (Some(a), Some(b)) = (sig.get(..n), sig.get(n..)) {
            out.push_str(a);
            out.push('.');
            out.push_str(b);
        }
    }
    Some(())
}

fn write_py_json_value(out: &mut String, value: &Value) -> Option<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else {
                write_py_float(out, n.as_f64()?)?;
            }
        }
        Value::String(s) => py_json_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_py_json_value(out, item)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                py_json_string(out, k);
                out.push(':');
                write_py_json_value(out, v)?;
            }
            out.push('}');
        }
    }
    Some(())
}

/// Byte-for-byte match for Python `json.dumps(v, sort_keys=True, separators=(",", ":"), allow_nan=False)`.
pub fn py_json_compact(value: &Value) -> Option<String> {
    let mut out = String::new();
    write_py_json_value(&mut out, value)?;
    Some(out)
}
