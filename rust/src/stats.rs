use crate::agy_usage;
use crate::pi_activity::{self, parse_pi_time, pi_alias, resolved_path_str, Lineage};
use crate::schema::{
    display_path, expand_tilde, from_epoch, home_dir, json_int, json_num, local_day, parse_iso,
    read_json, scrub, window, window_for_duration, DayRow, ModelRow, StatsDocument, StatsTotals,
    LIMIT_SNAPSHOT_MAX_FILES, STATS_CACHE_VERSION, STATS_DAYS,
};
use crate::sqlite::ReadOnlyDb;
use chrono::{DateTime, Duration, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

pub const MAX_ROLLOUT_BYTES: usize = 1024 * 1024 * 1024;
const MAX_ROLLOUT_LINE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DAILY_HISTORY_BYTES: usize = 16 * 1024 * 1024;
const UNREADABLE_HISTORY_NOTE: &str =
    "Saved daily history could not be read; existing file left unchanged.";

enum StoredDailyHistory {
    Missing,
    Valid(Map<String, Value>),
    Unreadable,
}

fn load_daily_history(path: &Path) -> StoredDailyHistory {
    #[cfg(unix)]
    let raw = match crate::private_file::read_bounded(
        path,
        MAX_DAILY_HISTORY_BYTES,
        crate::private_file::ReadMode::Regular,
    ) {
        Ok(bytes) => bytes,
        Err(crate::private_file::PrivateFileError::NotFound) => return StoredDailyHistory::Missing,
        Err(_) => return StoredDailyHistory::Unreadable,
    };
    #[cfg(not(unix))]
    let raw = match fs::read(path) {
        Ok(bytes) if bytes.len() <= MAX_DAILY_HISTORY_BYTES => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return StoredDailyHistory::Missing,
        _ => return StoredDailyHistory::Unreadable,
    };
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&raw) else {
        return StoredDailyHistory::Unreadable;
    };
    let valid_rows = obj.values().all(|row| {
        row.as_object()
            .and_then(|robj| robj.get("sessions"))
            .and_then(|v| v.as_array())
            .is_some()
    });
    if !valid_rows {
        return StoredDailyHistory::Unreadable;
    }
    StoredDailyHistory::Valid(obj)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenBucket {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub total_tokens: i64,
}

impl TokenBucket {
    pub fn add(&mut self, other: &TokenBucket) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

#[derive(Debug, Clone, Default)]
pub struct DayAccumulator {
    pub tokens: i64,
    pub prompts: i64,
    pub sessions: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct StatsAccumulator {
    pub source: String,
    pub scan: Map<String, Value>,
    pub days: BTreeMap<String, DayAccumulator>,
    pub models: HashMap<String, TokenBucket>,
}

impl StatsAccumulator {
    pub fn new(source: &str) -> Self {
        Self {
            source: source.to_string(),
            scan: Map::new(),
            days: BTreeMap::new(),
            models: HashMap::new(),
        }
    }

    fn day_mut(&mut self, when: DateTime<Utc>, session: &str) -> &mut DayAccumulator {
        let key = local_day(when);
        let entry = self.days.entry(key).or_default();
        entry.sessions.insert(session.to_string());
        entry
    }

    pub fn add_tokens(
        &mut self,
        when: DateTime<Utc>,
        session: &str,
        model: Option<&str>,
        bucket: &TokenBucket,
        total: i64,
    ) {
        if total <= 0 {
            return;
        }
        let day = self.day_mut(when, session);
        day.tokens = day.tokens.saturating_add(total);
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            self.models.entry(m.to_string()).or_default().add(bucket);
        }
    }

    pub fn add_prompt(&mut self, when: DateTime<Utc>, session: &str) {
        self.day_mut(when, session).prompts += 1;
    }

    /// Persist observed days in `daily-{provider}.json` (90-day retention) and produce the
    /// `StatsDocument` JSON matching Python's `_Stats.finish`.
    pub fn finish(
        mut self,
        now: DateTime<Utc>,
        provider: &str,
        state_dir: &Path,
        incomplete: bool,
    ) -> Value {
        let path = state_dir.join(format!("daily-{provider}.json"));
        let stored = load_daily_history(&path);
        let history_unreadable = matches!(stored, StoredDailyHistory::Unreadable);
        let stored_obj = match stored {
            StoredDailyHistory::Valid(obj) => Some(obj),
            StoredDailyHistory::Missing | StoredDailyHistory::Unreadable => None,
        };

        let calendar_day = now.with_timezone(&Local).date_naive();
        let today = calendar_day.format("%Y-%m-%d").to_string();
        let keep = (calendar_day - Duration::days(90))
            .format("%Y-%m-%d")
            .to_string();
        let start = (calendar_day - Duration::days(STATS_DAYS - 1))
            .format("%Y-%m-%d")
            .to_string();

        let mut history: BTreeMap<String, Value> = BTreeMap::new();
        if let Some(ref obj) = stored_obj {
            for (date, row) in obj {
                if date.as_str() >= keep.as_str() && date.as_str() <= today.as_str() {
                    if let Some(robj) = row.as_object() {
                        if robj.get("sessions").and_then(|v| v.as_array()).is_some() {
                            history.insert(date.clone(), row.clone());
                        }
                    }
                }
            }
        }

        let mut refreshed: HashSet<String> = HashSet::new();
        for (date, row) in &self.days {
            if date.as_str() < start.as_str() || date.as_str() > today.as_str() {
                continue;
            }
            if incomplete {
                if let Some(old) = history.get(date).and_then(|v| v.as_object()) {
                    let old_tokens = old.get("tokens").map(json_int).unwrap_or(0);
                    let old_prompts = old.get("prompts").map(json_int).unwrap_or(0);
                    let old_sessions = old
                        .get("sessions")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    if row.tokens < old_tokens
                        || row.prompts < old_prompts
                        || row.sessions.len() < old_sessions
                    {
                        continue;
                    }
                }
            }
            let mut sessions_sorted: Vec<String> = row.sessions.iter().cloned().collect();
            sessions_sorted.sort();
            history.insert(
                date.clone(),
                json!({
                    "tokens": row.tokens,
                    "prompts": row.prompts,
                    "sessions": sessions_sorted,
                }),
            );
            refreshed.insert(date.clone());
        }

        let history_val = Value::Object(
            history
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let stored_cmp = stored_obj.map(Value::Object).unwrap_or_else(|| json!({}));
        let mut write_failed = false;
        #[cfg(unix)]
        if !history_unreadable
            && history_val != stored_cmp
            && crate::private_file::write_json_atomic(&path, &history_val, true).is_err()
        {
            write_failed = true;
        }

        let visible: BTreeMap<String, Value> = history
            .into_iter()
            .filter(|(date, _)| date.as_str() >= start.as_str())
            .collect();
        let retained = visible
            .keys()
            .filter(|date| !refreshed.contains(*date))
            .count();
        if retained > 0 {
            self.scan
                .insert("retained_days".to_string(), json!(retained));
        }

        let mut union_sessions: HashSet<String> = HashSet::new();
        let mut day_rows: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
        for (date, row) in &visible {
            let tokens = row.get("tokens").map(json_int).unwrap_or(0);
            let prompts = row.get("prompts").map(json_int).unwrap_or(0);
            let mut sess_count = 0i64;
            if let Some(arr) = row.get("sessions").and_then(|v| v.as_array()) {
                sess_count = arr.len() as i64;
                for s in arr {
                    if let Some(s_str) = s.as_str() {
                        union_sessions.insert(s_str.to_string());
                    }
                }
            }
            day_rows.insert(date.clone(), (tokens, prompts, sess_count));
        }

        let mut result = stats_document(
            &self.source,
            &day_rows,
            &self.models,
            Value::Object(self.scan),
            now,
            Some(union_sessions.len() as i64),
        );
        if retained > 0 {
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "note".to_string(),
                    Value::String(format!(
                        "{retained} day(s) from stored rollups. Models reflect current sources."
                    )),
                );
            }
        }
        if history_unreadable {
            if let Some(obj) = result.as_object_mut() {
                let prev = obj
                    .get("note")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let combined = format!("{prev} {UNREADABLE_HISTORY_NOTE}")
                    .trim()
                    .to_string();
                obj.insert("note".to_string(), Value::String(combined));
            }
        }
        if write_failed {
            if let Some(obj) = result.as_object_mut() {
                let prev = obj
                    .get("note")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let combined = format!("{prev} Could not save daily rollups.")
                    .trim()
                    .to_string();
                obj.insert("note".to_string(), Value::String(combined));
            }
        }
        result
    }
}

pub fn no_stats(source: &str, scan: Value, reason: &str) -> Value {
    let doc = StatsDocument {
        available: false,
        source: source.to_string(),
        coverage_days: STATS_DAYS,
        daily: vec![],
        recent_days: vec![],
        today: DayRow {
            date: String::new(),
            tokens: 0,
            prompts: 0,
            sessions: 0,
        },
        totals: StatsTotals {
            tokens: 0,
            prompts: 0,
            sessions: 0,
            active_days: 0,
            first_date: String::new(),
            last_date: String::new(),
        },
        models: vec![],
        scan,
        note: Some(scrub(reason)),
    };
    serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
}

pub fn stats_document(
    source: &str,
    days: &BTreeMap<String, (i64, i64, i64)>,
    models: &HashMap<String, TokenBucket>,
    scan: Value,
    now: DateTime<Utc>,
    sessions_total: Option<i64>,
) -> Value {
    let ordered: Vec<DayRow> = days
        .iter()
        .map(|(date, &(tokens, prompts, sessions))| DayRow {
            date: date.clone(),
            tokens,
            prompts,
            sessions,
        })
        .collect();
    if ordered.is_empty() {
        return no_stats(
            source,
            scan,
            &format!("no transcript in the last {STATS_DAYS} days carried a token or prompt count"),
        );
    }

    let mut model_rows: Vec<ModelRow> = models
        .iter()
        .map(|(id, b)| ModelRow {
            id: id.clone(),
            input_tokens: b.input_tokens,
            output_tokens: b.output_tokens,
            cache_read_tokens: b.cache_read_tokens,
            cache_write_tokens: b.cache_write_tokens,
            total_tokens: b.total_tokens,
        })
        .collect();
    model_rows.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.id.cmp(&b.id))
    });

    let today_key = local_day(now);
    let today_row = ordered
        .iter()
        .find(|r| r.date == today_key)
        .cloned()
        .unwrap_or(DayRow {
            date: today_key,
            tokens: 0,
            prompts: 0,
            sessions: 0,
        });
    let recent_start = ordered.len().saturating_sub(7);
    let recent_days = ordered[recent_start..].to_vec();
    let total_tokens: i64 = ordered
        .iter()
        .fold(0i64, |acc, r| acc.saturating_add(r.tokens));
    let total_prompts: i64 = ordered
        .iter()
        .fold(0i64, |acc, r| acc.saturating_add(r.prompts));
    let total_sessions: i64 = sessions_total.unwrap_or_else(|| {
        ordered
            .iter()
            .fold(0i64, |acc, r| acc.saturating_add(r.sessions))
    });
    let active_days = ordered
        .iter()
        .filter(|r| r.tokens > 0 || r.prompts > 0)
        .count();
    let first_date = ordered.first().map(|r| r.date.clone()).unwrap_or_default();
    let last_date = ordered.last().map(|r| r.date.clone()).unwrap_or_default();

    let doc = StatsDocument {
        available: true,
        source: source.to_string(),
        coverage_days: STATS_DAYS,
        daily: ordered,
        recent_days,
        today: today_row,
        totals: StatsTotals {
            tokens: total_tokens,
            prompts: total_prompts,
            sessions: total_sessions,
            active_days,
            first_date,
            last_date,
        },
        models: model_rows,
        scan,
        note: None,
    };
    serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
}

#[derive(Debug, Clone)]
pub struct FileContribution {
    pub session_id: Option<String>,
    pub days: BTreeMap<String, DayAccumulator>,
    pub models: HashMap<String, TokenBucket>,
    pub cacheable: bool,
    pub partial: bool,
}

impl Default for FileContribution {
    fn default() -> Self {
        Self {
            session_id: None,
            days: BTreeMap::new(),
            models: HashMap::new(),
            cacheable: true,
            partial: false,
        }
    }
}

pub fn contribution_to_json(c: &FileContribution) -> Value {
    let mut days_obj = Map::new();
    for (date, row) in &c.days {
        let mut sessions: Vec<String> = row.sessions.iter().cloned().collect();
        sessions.sort();
        days_obj.insert(
            date.clone(),
            json!({
                "tokens": row.tokens,
                "prompts": row.prompts,
                "sessions": sessions,
            }),
        );
    }
    let mut models_obj = Map::new();
    for (model, bucket) in &c.models {
        models_obj.insert(
            model.clone(),
            json!({
                "input_tokens": bucket.input_tokens,
                "output_tokens": bucket.output_tokens,
                "cache_read_tokens": bucket.cache_read_tokens,
                "cache_write_tokens": bucket.cache_write_tokens,
                "total_tokens": bucket.total_tokens,
            }),
        );
    }
    let mut out = Map::new();
    out.insert("days".to_string(), Value::Object(days_obj));
    out.insert("models".to_string(), Value::Object(models_obj));
    if let Some(ref sid) = c.session_id {
        out.insert("session_id".to_string(), Value::String(sid.clone()));
    }
    if c.partial {
        out.insert("partial".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}

pub fn absorb(parts: &[Value], now: DateTime<Utc>) -> StatsAccumulator {
    let mut stats = StatsAccumulator::new("");
    let cutoff = local_day(now - Duration::days(STATS_DAYS));
    for part in parts {
        if let Some(days) = part.get("days").and_then(|v| v.as_object()) {
            for (date, row) in days {
                if date.as_str() < cutoff.as_str() {
                    continue;
                }
                let day = stats.days.entry(date.clone()).or_default();
                if let Some(t) = row.get("tokens") {
                    day.tokens = day.tokens.saturating_add(json_int(t));
                }
                if let Some(p) = row.get("prompts") {
                    day.prompts = day.prompts.saturating_add(json_int(p));
                }
                if let Some(sessions) = row.get("sessions").and_then(|v| v.as_array()) {
                    for s in sessions {
                        if let Some(s_str) = s.as_str() {
                            day.sessions.insert(s_str.to_string());
                        }
                    }
                }
            }
        }
        if let Some(models) = part.get("models").and_then(|v| v.as_object()) {
            for (model, bucket) in models {
                let acc = stats.models.entry(model.clone()).or_default();
                acc.input_tokens = acc
                    .input_tokens
                    .saturating_add(bucket.get("input_tokens").map(json_int).unwrap_or(0));
                acc.output_tokens = acc
                    .output_tokens
                    .saturating_add(bucket.get("output_tokens").map(json_int).unwrap_or(0));
                acc.cache_read_tokens = acc
                    .cache_read_tokens
                    .saturating_add(bucket.get("cache_read_tokens").map(json_int).unwrap_or(0));
                acc.cache_write_tokens = acc
                    .cache_write_tokens
                    .saturating_add(bucket.get("cache_write_tokens").map(json_int).unwrap_or(0));
                acc.total_tokens = acc
                    .total_tokens
                    .saturating_add(bucket.get("total_tokens").map(json_int).unwrap_or(0));
            }
        }
    }
    stats
}

pub fn file_mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn file_mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn stat_signature(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            match fs::metadata(p) {
                Ok(meta) => format!("{name}:{}:{}", meta.len(), file_mtime_ns(&meta)),
                Err(_) => format!("{name}:absent"),
            }
        })
        .collect::<Vec<_>>()
        .join("|")
}

pub fn recent_files(
    base: &Path,
    suffix: &str,
    since_secs: f64,
    include: Option<&dyn Fn(&Path) -> bool>,
    limit: Option<usize>,
) -> Vec<PathBuf> {
    if !base.is_dir() {
        return Vec::new();
    }
    let mut found: Vec<(f64, PathBuf)> = Vec::new();
    for entry in WalkDir::new(base).into_iter().filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.ends_with(suffix) {
            continue;
        }
        let Ok(meta) = path.metadata() else {
            continue;
        };
        let mtime = file_mtime_secs(&meta);
        if mtime >= since_secs && include.is_none_or(|f| f(path)) {
            found.push((mtime, path.to_path_buf()));
        }
    }
    found.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    if let Some(lim) = limit {
        found.truncate(lim);
    }
    found.into_iter().map(|(_, p)| p).collect()
}

fn stats_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("stats-cache.json")
}

pub fn load_stats_cache(state_dir: &Path) -> Value {
    if let Some(mut raw) = read_json(&stats_cache_path(state_dir)) {
        if raw.get("schema_version").and_then(|v| v.as_u64()) == Some(STATS_CACHE_VERSION as u64) {
            if !raw.get("files").is_some_and(|v| v.is_object()) {
                if let Some(obj) = raw.as_object_mut() {
                    obj.insert("files".to_string(), json!({}));
                }
            }
            return raw;
        }
    }
    json!({
        "schema_version": STATS_CACHE_VERSION,
        "files": {}
    })
}

pub fn save_stats_cache(cache: &Value, state_dir: &Path) {
    let path = stats_cache_path(state_dir);
    let _ = crate::schema::write_private_json_atomic(cache, &path);
}

pub type SiblingsFn<'a> = &'a dyn Fn(&Path) -> Vec<PathBuf>;

#[allow(clippy::too_many_arguments)]
pub fn scan_transcripts<F>(
    base: &Path,
    now: DateTime<Utc>,
    mut contribution: F,
    state_dir: &Path,
    suffix: &str,
    include: Option<&dyn Fn(&Path) -> bool>,
    siblings: Option<SiblingsFn<'_>>,
    candidates: Option<Vec<PathBuf>>,
) -> (Vec<Value>, Map<String, Value>)
where
    F: FnMut(&Path, DateTime<Utc>) -> FileContribution,
{
    let mut cache = load_stats_cache(state_dir);
    let entries = cache
        .as_object_mut()
        .and_then(|o| o.get_mut("files"))
        .and_then(|f| f.as_object_mut());
    let mut owned_entries = entries.map(std::mem::take).unwrap_or_default();

    let cutoff = (now - Duration::days(STATS_DAYS)).timestamp() as f64;
    let files = candidates.unwrap_or_else(|| recent_files(base, suffix, cutoff, include, None));
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut scanned: u64 = 0;
    let mut cached: u64 = 0;

    for path in files {
        let key = path.to_string_lossy().to_string();
        seen.insert(key.clone());
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let size = meta.len();
        let mtime = file_mtime_secs(&meta);
        let sig = siblings.map(|s| stat_signature(&s(&path)));

        let is_hit = owned_entries.get(&key).is_some_and(|hit| {
            let hit_size = hit.get("size").and_then(|v| v.as_u64());
            let hit_mtime = hit.get("mtime").and_then(|v| v.as_f64());
            let hit_sig = hit.get("siblings").and_then(|v| v.as_str());
            hit_size == Some(size) && hit_mtime == Some(mtime) && hit_sig == sig.as_deref()
        });
        if is_hit {
            if let Some(hit) = owned_entries.get(&key) {
                out.push(hit.clone());
                cached += 1;
                continue;
            }
        }

        let raw = contribution(&path, now);
        let mut fresh = contribution_to_json(&raw);
        if let Some(obj) = fresh.as_object_mut() {
            obj.insert("size".to_string(), json!(size));
            obj.insert("mtime".to_string(), json!(mtime));
            if let Some(s) = sig {
                obj.insert("siblings".to_string(), Value::String(s));
            }
        }
        if raw.cacheable {
            owned_entries.insert(key, fresh.clone());
        } else {
            owned_entries.remove(&key);
        }
        out.push(fresh);
        scanned += 1;
    }

    let base_str = base.to_string_lossy();
    let trimmed_base = base_str.trim_end_matches('/');
    let prefix = format!("{trimmed_base}/");
    let before = owned_entries.len();
    owned_entries.retain(|k, _| !k.starts_with(&prefix) || seen.contains(k));
    if scanned > 0 || before != owned_entries.len() {
        cache["files"] = Value::Object(owned_entries);
        save_stats_cache(&cache, state_dir);
    }

    let mut scan_map = Map::new();
    scan_map.insert("files_scanned".to_string(), json!(scanned));
    scan_map.insert("files_cached".to_string(), json!(cached));
    (out, scan_map)
}

// ------------------------------------------------------------------ Claude Code

fn is_claude_prompt(row: &Map<String, Value>) -> bool {
    if row.get("type").and_then(|v| v.as_str()) != Some("user") {
        return false;
    }
    let Some(content) = row
        .get("message")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get("content"))
    else {
        return false;
    };
    if let Some(s) = content.as_str() {
        return !s.trim().is_empty();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .any(|part| part.get("type").and_then(|v| v.as_str()) == Some("text"));
    }
    false
}

pub fn claude_contribution(path: &Path, _now: DateTime<Utc>) -> FileContribution {
    let mut stats = StatsAccumulator::new("");
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let mut session = stem.clone();
    let mut replies: HashMap<String, (DateTime<Utc>, Option<String>, TokenBucket, i64)> =
        HashMap::new();
    let mut prompts: Vec<DateTime<Utc>> = Vec::new();

    if let Ok(file) = File::open(path) {
        let reader = BufReader::new(file);
        for (index, raw_line) in reader.split(b'\n').map_while(Result::ok).enumerate() {
            let line = String::from_utf8_lossy(&raw_line);
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(sid) = row.get("sessionId").and_then(|v| v.as_str()) {
                if !sid.is_empty() {
                    session = sid.to_string();
                }
            }
            let Some(when) = row.get("timestamp").and_then(parse_iso) else {
                continue;
            };
            if let Some(message) = row.get("message").and_then(|v| v.as_object()) {
                if let Some(usage) = message.get("usage").and_then(|v| v.as_object()) {
                    let inp = usage.get("input_tokens").and_then(json_num).unwrap_or(0.0);
                    let out = usage.get("output_tokens").and_then(json_num).unwrap_or(0.0);
                    let cr = usage
                        .get("cache_read_input_tokens")
                        .and_then(json_num)
                        .unwrap_or(0.0);
                    let cw = usage
                        .get("cache_creation_input_tokens")
                        .and_then(json_num)
                        .unwrap_or(0.0);
                    let total = (inp + out + cr + cw).trunc() as i64;
                    let bucket = TokenBucket {
                        input_tokens: inp.trunc() as i64,
                        output_tokens: out.trunc() as i64,
                        cache_read_tokens: cr.trunc() as i64,
                        cache_write_tokens: cw.trunc() as i64,
                        total_tokens: total,
                    };
                    let key = message
                        .get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            row.get("uuid")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                        })
                        .or_else(|| {
                            row.get("requestId")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                        })
                        .map(String::from)
                        .unwrap_or_else(|| format!("row:{index}"));
                    let model = message
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    replies.insert(key, (when, model, bucket, total));
                }
            }
            if is_claude_prompt(&row) {
                prompts.push(when);
            }
        }
    }

    if stem.starts_with("agent-") {
        session = format!("{session}/{stem}");
    }
    for (when, model, bucket, total) in replies.into_values() {
        stats.add_tokens(when, &session, model.as_deref(), &bucket, total);
    }
    for when in prompts {
        stats.add_prompt(when, &session);
    }
    FileContribution {
        session_id: Some(session),
        days: stats.days,
        models: stats.models,
        cacheable: true,
        partial: false,
    }
}

pub fn scan_claude_stats(
    now: DateTime<Utc>,
    root: Option<&Path>,
    state_dir: &Path,
    provider: &str,
) -> Value {
    let mut roots: Vec<PathBuf> = if let Some(r) = root {
        vec![r.to_path_buf()]
    } else {
        let mut list = vec![home_dir().join(".claude").join("projects")];
        if let Ok(cfg) = env::var("CLAUDE_CONFIG_DIR") {
            let trimmed = cfg.trim();
            if !trimmed.is_empty() {
                list.push(expand_tilde(trimmed).join("projects"));
            }
        }
        if let Some(settings) = read_json(&state_dir.join("history-sources.json")) {
            if let Some(extras) = settings.get("claude_projects").and_then(|v| v.as_array()) {
                for p in extras {
                    if let Some(s) = p.as_str().filter(|s| !s.is_empty()) {
                        list.push(expand_tilde(s));
                    }
                }
            }
        }
        list
    };
    // Deduplicate preserving order
    let mut seen_roots = HashSet::new();
    roots.retain(|p| seen_roots.insert(p.clone()));

    let mut sessions: HashMap<String, Value> = HashMap::new();
    let mut total_scanned: u64 = 0;
    let mut total_cached: u64 = 0;

    for base in &roots {
        let (parts, counts) = scan_transcripts(
            base,
            now,
            claude_contribution,
            state_dir,
            ".jsonl",
            None,
            None,
            None,
        );
        total_scanned += counts
            .get("files_scanned")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        total_cached += counts
            .get("files_cached")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        for part in parts {
            let sid = part
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mtime = part.get("mtime").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let replace = sessions.get(&sid).is_none_or(|prev| {
                mtime > prev.get("mtime").and_then(|v| v.as_f64()).unwrap_or(0.0)
            });
            if replace {
                sessions.insert(sid, part);
            }
        }
    }

    let parts: Vec<Value> = sessions.into_values().collect();
    let mut stats = absorb(&parts, now);
    stats.source = if let Some(r) = root {
        display_path(r)
    } else if roots.len() == 1 {
        "~/.claude/projects".to_string()
    } else {
        "Claude Code project directories".to_string()
    };
    stats
        .scan
        .insert("files_scanned".to_string(), json!(total_scanned));
    stats
        .scan
        .insert("files_cached".to_string(), json!(total_cached));
    stats.finish(now, provider, state_dir, false)
}

/// An explicit root excludes the primary user's history and shared Pi sessions.
pub fn secondary_history(
    kind: &str,
    account: &str,
    root: &Path,
    now: DateTime<Utc>,
    state_dir: &Path,
) -> Option<Value> {
    if !crate::collectors::is_extra_account_id(account) || root.as_os_str().is_empty() {
        return None;
    }
    match kind {
        "claude-code" => Some(scan_claude_stats(now, Some(root), state_dir, account)),
        "antigravity" => Some(crate::agy_usage::account_stats(
            now,
            Some(root),
            state_dir,
            account,
        )),
        _ => None,
    }
}

// ------------------------------------------------------------------ Codex

mod archive_limits;

#[derive(Debug)]
pub enum CodexReadError {
    DecodeLimit,
    ZstdNotFound,
    Io,
}

fn read_rows<R: BufRead>(
    mut reader: R,
    max_bytes: Option<usize>,
    max_line: usize,
    mut on_row: impl FnMut(Map<String, Value>),
) -> Result<(), CodexReadError> {
    let mut remaining = max_bytes.unwrap_or(usize::MAX);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // Detect an oversized unterminated record after one excess byte.
        // Uncompressed sources retain their existing line semantics.
        let limit = max_bytes.map_or(u64::MAX, |_| (remaining.min(max_line) + 1) as u64);
        let n = reader
            .by_ref()
            .take(limit)
            .read_until(b'\n', &mut buf)
            .map_err(|_| CodexReadError::Io)?;
        if n == 0 {
            break;
        }
        if max_bytes.is_some() {
            if n > remaining || n > max_line {
                return Err(CodexReadError::DecodeLimit);
            }
            remaining -= n;
        }
        if let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&buf) {
            on_row(row);
        }
    }
    Ok(())
}

pub fn codex_contribution(
    path: &Path,
    _now: DateTime<Utc>,
) -> Result<FileContribution, CodexReadError> {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let without_zst = file_name.strip_suffix(".zst").unwrap_or(file_name);
    let session = without_zst
        .strip_suffix(".jsonl")
        .unwrap_or(without_zst)
        .to_string();

    let mut model: Option<String> = None;
    let mut canonical = StatsAccumulator::new("");
    let mut legacy = StatsAccumulator::new("");
    let mut has_usage_records = false;
    let mut seen_responses: HashSet<String> = HashSet::new();
    let mut previous_cumulative: Option<i64> = None;
    let mut previous_legacy_sig: Option<String> = None;

    let process_row = |row: Map<String, Value>| {
        let Some(when) = row.get("timestamp").and_then(parse_iso) else {
            return;
        };
        let kind = row.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let payload = row.get("payload").and_then(|v| v.as_object());
        if kind == "turn_context" {
            if let Some(m) = payload
                .and_then(|p| p.get("model"))
                .and_then(|v| v.as_str())
            {
                model = Some(m.to_string());
            }
            return;
        }
        let add_usage = |target: &mut StatsAccumulator,
                         when: DateTime<Utc>,
                         usage: &Map<String, Value>,
                         model: Option<&str>| {
            let inp = usage.get("input_tokens").and_then(json_num).unwrap_or(0.0);
            let out = usage.get("output_tokens").and_then(json_num).unwrap_or(0.0);
            let cr = usage
                .get("cached_input_tokens")
                .and_then(json_num)
                .unwrap_or(0.0);
            let cw = usage
                .get("cache_write_input_tokens")
                .and_then(json_num)
                .unwrap_or(0.0);
            let raw_total = usage.get("total_tokens").map(json_int).unwrap_or(0);
            let total = if raw_total != 0 {
                raw_total
            } else {
                (inp + out).trunc() as i64
            };
            let bucket = TokenBucket {
                input_tokens: inp.trunc() as i64,
                output_tokens: out.trunc() as i64,
                cache_read_tokens: cr.trunc() as i64,
                cache_write_tokens: cw.trunc() as i64,
                total_tokens: total,
            };
            target.add_tokens(when, &session, model, &bucket, total);
        };

        if kind == "token_usage_record" {
            let Some(p) = payload else {
                return;
            };
            let Some(usage) = p.get("usage").and_then(|v| v.as_object()) else {
                return;
            };
            has_usage_records = true;
            if let Some(rid) = p.get("response_id").and_then(|v| v.as_str()) {
                if !rid.is_empty() && !seen_responses.insert(rid.to_string()) {
                    return;
                }
            }
            add_usage(&mut canonical, when, usage, model.as_deref());
            return;
        }
        if kind != "event_msg" {
            return;
        }
        let Some(p) = payload else {
            return;
        };
        let event = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if event == "task_started" {
            canonical.add_prompt(when, &session);
            legacy.add_prompt(when, &session);
            return;
        }
        if event != "token_count" || has_usage_records {
            return;
        }
        let Some(info) = p.get("info").and_then(|v| v.as_object()) else {
            return;
        };
        let last = info.get("last_token_usage").and_then(|v| v.as_object());
        let Some(last_obj) = last else {
            return;
        };
        let cumulative_total = info
            .get("total_token_usage")
            .and_then(|v| v.as_object())
            .map(|c| c.get("total_tokens").map(json_int).unwrap_or(0));
        let mut sorted_keys: Vec<&String> = last_obj.keys().collect();
        sorted_keys.sort();
        let sig: String = sorted_keys
            .iter()
            .map(|k| format!("{k}={}", last_obj.get(*k).unwrap_or(&Value::Null)))
            .collect::<Vec<_>>()
            .join(",");

        if let Some(ct) = cumulative_total {
            if previous_cumulative == Some(ct) {
                return;
            }
            previous_cumulative = Some(ct);
        } else if previous_legacy_sig.as_deref() == Some(sig.as_str()) {
            return;
        }
        previous_legacy_sig = Some(sig);
        add_usage(&mut legacy, when, last_obj, model.as_deref());
    };

    if path.extension().and_then(|e| e.to_str()) == Some("zst") {
        let mut child = Command::new("zstd")
            .args(["-dcq", "-M128MB", "--"])
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    CodexReadError::ZstdNotFound
                } else {
                    CodexReadError::Io
                }
            })?;
        let stdout = child.stdout.take().ok_or(CodexReadError::Io)?;
        let res = read_rows(
            BufReader::new(stdout.take((MAX_ROLLOUT_BYTES + 1) as u64)),
            Some(MAX_ROLLOUT_BYTES),
            MAX_ROLLOUT_LINE_BYTES,
            process_row,
        );
        if res.is_err() {
            let _ = child.kill();
        }
        let status = child.wait();
        res?;
        if !status.is_ok_and(|s| s.success()) {
            return Err(CodexReadError::Io);
        }
    } else {
        let file = File::open(path).map_err(|_| CodexReadError::Io)?;
        read_rows(
            BufReader::new(file),
            None,
            MAX_ROLLOUT_LINE_BYTES,
            process_row,
        )?;
    }

    let chosen = if has_usage_records { canonical } else { legacy };
    Ok(FileContribution {
        session_id: None,
        days: chosen.days,
        models: chosen.models,
        cacheable: true,
        partial: false,
    })
}

pub fn scan_codex_stats(now: DateTime<Utc>, root: Option<&Path>, state_dir: &Path) -> Value {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.codex/sessions"));
    let cutoff = (now - Duration::days(STATS_DAYS)).timestamp() as f64;
    let mut files = recent_files(&base, ".jsonl", cutoff, None, None);
    let plain: HashSet<PathBuf> = files.iter().cloned().collect();
    for zst in recent_files(&base, ".jsonl.zst", cutoff, None, None) {
        let stripped = zst.with_extension("");
        if !plain.contains(&stripped) {
            files.push(zst);
        }
    }

    let mut limits =
        archive_limits::ArchiveLimits::load(state_dir, now.timestamp().div_euclid(86_400));
    let mut failures: BTreeMap<&'static str, usize> = BTreeMap::new();
    let (parts, scan) = scan_transcripts(
        &base,
        now,
        |path, when| match limits.read(path, || codex_contribution(path, when)) {
            Ok(c) => c,
            Err(err) => {
                let reason = match err {
                    CodexReadError::DecodeLimit => "exceeded the decompression limit",
                    CodexReadError::ZstdNotFound => {
                        "could not be decoded because zstd was not found"
                    }
                    CodexReadError::Io => "could not be decoded",
                };
                *failures.entry(reason).or_insert(0) += 1;
                FileContribution {
                    cacheable: false,
                    ..Default::default()
                }
            }
        },
        state_dir,
        ".jsonl",
        None,
        None,
        Some(files),
    );
    limits.save();
    let mut stats = absorb(&parts, now);
    stats.source = "~/.codex/sessions".to_string();
    stats.scan = scan;
    let mut result = stats.finish(now, "codex", state_dir, !failures.is_empty());
    if !failures.is_empty() {
        let detail: String = failures
            .iter()
            .map(|(reason, count)| format!("{count} rollout(s) {reason}"))
            .collect::<Vec<_>>()
            .join(". ");
        if let Some(obj) = result.as_object_mut() {
            let prev = obj
                .get("note")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            obj.insert(
                "note".to_string(),
                Value::String(
                    format!("Incomplete history: {detail}. {prev}")
                        .trim()
                        .to_string(),
                ),
            );
            obj.insert("coverage_days".to_string(), json!(0));
        }
    }
    result
}

fn has_codex_window(limits: &Map<String, Value>) -> bool {
    for key in ["primary", "secondary"] {
        if let Some(win) = limits.get(key).and_then(|v| v.as_object()) {
            if win.get("used_percent").and_then(json_num).is_some() {
                return true;
            }
        }
    }
    false
}

/// The limit reading the Codex CLI itself last received, from its own rollout files.
pub fn codex_local_rate_limits(now: DateTime<Utc>, root: Option<&Path>) -> Value {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.codex/sessions"));
    let cutoff = (now - Duration::days(7)).timestamp() as f64;
    let mut newest: Option<(DateTime<Utc>, Map<String, Value>)> = None;
    let mut newest_with_windows: Option<(DateTime<Utc>, Map<String, Value>)> = None;

    for path in recent_files(
        &base,
        ".jsonl",
        cutoff,
        None,
        Some(LIMIT_SNAPSHOT_MAX_FILES),
    ) {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for raw_line in reader.split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&raw_line);
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if row.get("type").and_then(|v| v.as_str()) != Some("event_msg") {
                continue;
            }
            let Some(payload) = row.get("payload").and_then(|v| v.as_object()) else {
                continue;
            };
            if payload.get("type").and_then(|v| v.as_str()) != Some("token_count") {
                continue;
            }
            let Some(limits) = payload.get("rate_limits").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(when) = row.get("timestamp").and_then(parse_iso) else {
                continue;
            };
            if newest.as_ref().is_none_or(|(t, _)| when > *t) {
                newest = Some((when, limits.clone()));
            }
            if has_codex_window(limits)
                && newest_with_windows.as_ref().is_none_or(|(t, _)| when > *t)
            {
                newest_with_windows = Some((when, limits.clone()));
            }
        }
    }

    let Some((when, limits)) = newest_with_windows.or(newest) else {
        return json!({});
    };
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for key in ["primary", "secondary"] {
        let Some(win) = limits.get(key).and_then(|v| v.as_object()) else {
            continue;
        };
        let Some(used) = win.get("used_percent").and_then(json_num) else {
            continue;
        };
        let mins = win.get("window_minutes").and_then(json_num).unwrap_or(0.0);
        let Some(name) = window_for_duration(&json!(mins * 60.0)) else {
            continue;
        };
        if !seen.insert(name) {
            continue;
        }
        let resets_at = win.get("resets_at").and_then(|v| from_epoch(v, "s"));
        rows.push(window(name, used, resets_at, now));
    }
    let credits = limits
        .get("credits")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    json!({
        "observed_at": crate::schema::iso(when),
        "windows": rows,
        "credits": credits,
    })
}

// ------------------------------------------------------------------ Command Code

pub fn command_code_contribution(path: &Path, _now: DateTime<Utc>) -> FileContribution {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if fname.contains(".checkpoints.") {
        return FileContribution::default();
    }
    let mut stats = StatsAccumulator::new("");
    let session = fname.split('.').next().unwrap_or("").to_string();
    if let Ok(file) = File::open(path) {
        let reader = BufReader::new(file);
        for raw_line in reader.split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&raw_line);
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(when) = row.get("timestamp").and_then(parse_iso) else {
                continue;
            };
            if let Some(usage) = row.get("usage").and_then(|v| v.as_object()) {
                let inp = usage.get("inputTokens").and_then(json_num).unwrap_or(0.0);
                let out = usage.get("outputTokens").and_then(json_num).unwrap_or(0.0);
                let cr = usage
                    .get("cacheReadTokens")
                    .and_then(json_num)
                    .unwrap_or(0.0);
                let cw = usage
                    .get("cacheWriteTokens")
                    .and_then(json_num)
                    .unwrap_or(0.0);
                let total = (inp + out + cr + cw).trunc() as i64;
                let bucket = TokenBucket {
                    input_tokens: inp.trunc() as i64,
                    output_tokens: out.trunc() as i64,
                    cache_read_tokens: cr.trunc() as i64,
                    cache_write_tokens: cw.trunc() as i64,
                    total_tokens: total,
                };
                let model = row.get("model").and_then(|v| v.as_str());
                stats.add_tokens(when, &session, model, &bucket, total);
            }
            if row
                .get("message")
                .and_then(|v| v.get("role"))
                .and_then(|v| v.as_str())
                == Some("user")
            {
                stats.add_prompt(when, &session);
            }
        }
    }
    FileContribution {
        session_id: None,
        days: stats.days,
        models: stats.models,
        cacheable: true,
        partial: false,
    }
}

pub fn scan_command_code_stats(now: DateTime<Utc>, root: Option<&Path>, state_dir: &Path) -> Value {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.commandcode/projects"));
    let (mut parts, mut scan) = scan_transcripts(
        &base,
        now,
        command_code_contribution,
        state_dir,
        ".jsonl",
        None,
        None,
        None,
    );
    let mut pi_included = false;
    if root.is_none() {
        pi_included = merge_pi_stats("command-code", now, state_dir, &mut parts, &mut scan, false);
    }
    let mut stats = absorb(&parts, now);
    stats.source = if pi_included {
        format!("~/.commandcode/projects + {}", pi_source())
    } else {
        "~/.commandcode/projects".to_string()
    };
    stats.scan = scan;
    let result = stats.finish(now, "command-code", state_dir, false);
    if root.is_none() {
        pi_followed(result)
    } else {
        result
    }
}

// ------------------------------------------------------------------ OpenCode (SQLite)

const OPENCODE_GO: &str = "opencode-go";

pub fn opencode_db_path() -> PathBuf {
    if let Ok(ov) = env::var("OPENCODE_DB") {
        let trimmed = ov.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    expand_tilde("~/.local/share/opencode/opencode.db")
}

fn opencode_bucket(tokens: &Map<String, Value>) -> (TokenBucket, i64) {
    let cache = tokens.get("cache").and_then(|v| v.as_object());
    let inp = tokens.get("input").and_then(json_num).unwrap_or(0.0);
    let out = tokens.get("output").and_then(json_num).unwrap_or(0.0)
        + tokens.get("reasoning").and_then(json_num).unwrap_or(0.0);
    let cr = cache
        .and_then(|c| c.get("read"))
        .and_then(json_num)
        .unwrap_or(0.0);
    let cw = cache
        .and_then(|c| c.get("write"))
        .and_then(json_num)
        .unwrap_or(0.0);
    let raw_total = tokens.get("total").map(json_int).unwrap_or(0);
    let total = if raw_total != 0 {
        raw_total
    } else {
        (inp + out + cr + cw).trunc() as i64
    };
    let bucket = TokenBucket {
        input_tokens: inp.trunc() as i64,
        output_tokens: out.trunc() as i64,
        cache_read_tokens: cr.trunc() as i64,
        cache_write_tokens: cw.trunc() as i64,
        total_tokens: total,
    };
    (bucket, total)
}

fn opencode_provider(payload: &Map<String, Value>) -> Option<&str> {
    if let Some(p) = payload.get("providerID").and_then(|v| v.as_str()) {
        if !p.is_empty() {
            return Some(p);
        }
    }
    payload
        .get("model")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get("providerID"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn opencode_model(payload: &Map<String, Value>) -> Option<&str> {
    if let Some(m) = payload.get("modelID").and_then(|v| v.as_str()) {
        if !m.is_empty() {
            return Some(m);
        }
    }
    let model = payload.get("model")?;
    [Some(model), model.get("id"), model.get("modelID")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
}

#[test]
fn read_both_opencode_model_shapes() {
    for row in [
        json!({"model":"first"}),
        json!({"model":{"id":"","modelID":"first"}}),
        json!({"modelID":"first","model":{"id":"second"}}),
    ] {
        assert_eq!(opencode_model(row.as_object().unwrap()), Some("first"));
    }
}

fn opencode_kind(msg_type: Option<&str>, role: Option<&str>) -> Option<&'static str> {
    if msg_type == Some("user") || role == Some("user") {
        Some("user")
    } else if msg_type == Some("assistant") || role == Some("assistant") {
        Some("assistant")
    } else {
        None
    }
}

fn opencode_count(
    stats: &mut StatsAccumulator,
) -> impl FnMut(crate::sqlite::OpencodeMessageRow) + '_ {
    let mut current: Option<String> = None;
    let mut waiting: Vec<DateTime<Utc>> = Vec::new();
    move |(session, created_ms, msg_type, data)| {
        let Some(when) = from_epoch(&json!(created_ms), "ms") else {
            return;
        };
        let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&data) else {
            return;
        };
        let kind = opencode_kind(
            msg_type.as_deref(),
            payload.get("role").and_then(|v| v.as_str()),
        );
        if current.as_deref() != Some(session.as_str()) {
            current = Some(session.clone());
            waiting.clear();
        }
        let provider = opencode_provider(&payload);
        match kind {
            Some("user") => {
                if provider.is_none() {
                    waiting.push(when);
                } else if provider == Some(OPENCODE_GO) {
                    stats.add_prompt(when, &session);
                }
            }
            Some("assistant") => {
                if provider == Some(OPENCODE_GO) {
                    for asked in &waiting {
                        stats.add_prompt(*asked, &session);
                    }
                    if let Some(raw_tokens) = payload.get("tokens").and_then(|v| v.as_object()) {
                        let (bucket, total) = opencode_bucket(raw_tokens);
                        stats.add_tokens(when, &session, opencode_model(&payload), &bucket, total);
                    }
                }
                waiting.clear();
            }
            _ => {}
        }
    }
}

pub fn opencode_contribution(path: &Path, now: DateTime<Utc>) -> Result<FileContribution, String> {
    let mut stats = StatsAccumulator::new("");
    let cutoff_ms = (now - Duration::days(STATS_DAYS)).timestamp_millis();
    let now_ms = now.timestamp_millis();
    let mut deferred = false;

    let db = ReadOnlyDb::open_readonly(path)?;
    let tables: HashSet<String> = db.query_table_names()?.into_iter().collect();

    if tables.contains("session_message") {
        let sql = "SELECT session_id, time_created, type, data FROM session_message WHERE time_created >= ? AND time_created <= ? ORDER BY session_id, seq";
        db.visit_opencode_messages(sql, cutoff_ms, now_ms, opencode_count(&mut stats))?;
        deferred = db.query_exists_after(
            "SELECT EXISTS (SELECT 1 FROM session_message WHERE time_created > ?)",
            now_ms,
        )?;
    }

    if tables.contains("message") || !tables.contains("session_message") {
        let sql = if tables.contains("session_message") {
            "SELECT session_id, time_created, NULL, data FROM message WHERE time_created >= ? AND time_created <= ? AND id NOT IN (SELECT id FROM session_message) ORDER BY session_id, time_created, id"
        } else {
            "SELECT session_id, time_created, NULL, data FROM message WHERE time_created >= ? AND time_created <= ? ORDER BY session_id, time_created, id"
        };
        db.visit_opencode_messages(sql, cutoff_ms, now_ms, opencode_count(&mut stats))?;
        deferred = deferred
            || db.query_exists_after(
                "SELECT EXISTS (SELECT 1 FROM message WHERE time_created > ?)",
                now_ms,
            )?;
    }

    Ok(FileContribution {
        session_id: None,
        days: stats.days,
        models: stats.models,
        cacheable: !deferred,
        partial: false,
    })
}

pub fn scan_opencode_stats(now: DateTime<Utc>, root: Option<&Path>, state_dir: &Path) -> Value {
    let db = root.map(PathBuf::from).unwrap_or_else(opencode_db_path);
    if !db.is_file() {
        if root.is_none() {
            let (pi_parts, mut pi_scan) = scan_pi_transcripts("opencode-go", now, state_dir, None);
            if !pi_parts.is_empty() {
                let mut stats = absorb(&pi_parts, now);
                stats.source = pi_source();
                for (k, v) in pi_share(&pi_parts, now) {
                    pi_scan.insert(k, v);
                }
                stats.scan = pi_scan;
                return pi_followed(stats.finish(now, "opencode-go", state_dir, false));
            }
        }
        let mut missing = StatsAccumulator::new("").finish(now, "opencode-go", state_dir, false);
        if let Some(obj) = missing.as_object_mut() {
            let prev = obj.get("note").and_then(|v| v.as_str()).unwrap_or("");
            obj.insert(
                "note".to_string(),
                Value::String(format!(
                    "OpenCode keeps its sessions in {}, which does not exist on this machine. {prev}",
                    db.display()
                )),
            );
        }
        return if root.is_none() {
            pi_followed(missing)
        } else {
            missing
        };
    }

    let mut cache = load_stats_cache(state_dir);
    let key = db.to_string_lossy().to_string();
    let wal = PathBuf::from(format!("{}-wal", db.to_string_lossy()));
    let signature = stat_signature(&[db.clone(), wal]);

    let hit = cache
        .get("files")
        .and_then(|f| f.get(&key))
        .filter(|e| e.get("signature").and_then(|v| v.as_str()) == Some(signature.as_str()))
        .cloned();

    let (contribution, mut scan) = if let Some(entry) = hit {
        let mut sm = Map::new();
        sm.insert("files_scanned".to_string(), json!(0));
        sm.insert("files_cached".to_string(), json!(1));
        (entry, sm)
    } else {
        let raw = match opencode_contribution(&db, now) {
            Ok(c) => c,
            Err(_) => {
                return no_stats(
                    "~/.local/share/opencode/opencode.db",
                    json!({}),
                    "could not read OpenCode database",
                );
            }
        };
        let mut contrib = contribution_to_json(&raw);
        if let Some(obj) = contrib.as_object_mut() {
            obj.insert("signature".to_string(), Value::String(signature));
        }
        if let Some(files) = cache.get_mut("files").and_then(|v| v.as_object_mut()) {
            if raw.cacheable {
                files.insert(key, contrib.clone());
            } else {
                files.remove(&key);
            }
        }
        save_stats_cache(&cache, state_dir);
        let mut sm = Map::new();
        sm.insert("files_scanned".to_string(), json!(1));
        sm.insert("files_cached".to_string(), json!(0));
        (contrib, sm)
    };

    drop(cache);
    let mut parts = vec![contribution];
    let mut pi_included = false;
    if root.is_none() {
        pi_included = merge_pi_stats("opencode-go", now, state_dir, &mut parts, &mut scan, false);
    }
    let mut stats = absorb(&parts, now);
    stats.source = if pi_included {
        format!("~/.local/share/opencode/opencode.db + {}", pi_source())
    } else {
        "~/.local/share/opencode/opencode.db".to_string()
    };
    stats.scan = scan;
    let result = stats.finish(now, "opencode-go", state_dir, false);
    if root.is_none() {
        pi_followed(result)
    } else {
        result
    }
}

// ------------------------------------------------------------------ Cline

pub fn cline_contribution(path: &Path, _now: DateTime<Utc>) -> FileContribution {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if fname.contains(".messages.") {
        return FileContribution::default();
    }
    let Some(doc) = read_json(path) else {
        return FileContribution::default();
    };
    let Some(obj) = doc.as_object() else {
        return FileContribution::default();
    };
    let Some(when) = obj.get("started_at").and_then(parse_iso) else {
        return FileContribution::default();
    };
    let metadata = obj.get("metadata").and_then(|v| v.as_object());
    let usage = metadata.and_then(|m| {
        m.get("aggregateUsage")
            .and_then(|v| v.as_object())
            .filter(|u| !u.is_empty())
            .or_else(|| m.get("usage").and_then(|v| v.as_object()))
    });
    let (inp, out, cr, cw) = if let Some(u) = usage {
        (
            u.get("inputTokens").and_then(json_num).unwrap_or(0.0),
            u.get("outputTokens").and_then(json_num).unwrap_or(0.0),
            u.get("cacheReadTokens").and_then(json_num).unwrap_or(0.0),
            u.get("cacheWriteTokens").and_then(json_num).unwrap_or(0.0),
        )
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    let total = (inp + out + cr + cw).trunc() as i64;
    let bucket = TokenBucket {
        input_tokens: inp.trunc() as i64,
        output_tokens: out.trunc() as i64,
        cache_read_tokens: cr.trunc() as i64,
        cache_write_tokens: cw.trunc() as i64,
        total_tokens: total,
    };
    let mut stats = StatsAccumulator::new("");
    let session = obj
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        });
    let model = obj.get("model").and_then(|v| v.as_str());
    stats.add_tokens(when, &session, model, &bucket, total);
    FileContribution {
        session_id: None,
        days: stats.days,
        models: stats.models,
        cacheable: true,
        partial: false,
    }
}

pub fn scan_cline_stats(now: DateTime<Utc>, root: Option<&Path>, state_dir: &Path) -> Value {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(|| expand_tilde("~/.cline/data/sessions"));
    let (parts, scan) = scan_transcripts(
        &base,
        now,
        cline_contribution,
        state_dir,
        ".json",
        None,
        None,
        None,
    );
    let mut stats = absorb(&parts, now);
    stats.source = "~/.cline/data/sessions".to_string();
    stats.scan = scan;
    stats.finish(now, "clinepass", state_dir, false)
}

// ------------------------------------------------------------------ Pi Transcripts

fn pi_usage(
    u: &Map<String, Value>,
    model: Option<&str>,
    when: DateTime<Utc>,
    session_id: &str,
    stats: &mut StatsAccumulator,
) {
    let inp = u.get("input").and_then(json_num).unwrap_or(0.0);
    let out = u.get("output").and_then(json_num).unwrap_or(0.0);
    let cr = u.get("cacheRead").and_then(json_num).unwrap_or(0.0);
    let cw = u.get("cacheWrite").and_then(json_num).unwrap_or(0.0);
    let total = u
        .get("totalTokens")
        .and_then(json_num)
        .filter(|v| *v != 0.0)
        .unwrap_or(inp + out + cr + cw)
        .trunc() as i64;
    let bucket = TokenBucket {
        input_tokens: inp.trunc() as i64,
        output_tokens: out.trunc() as i64,
        cache_read_tokens: cr.trunc() as i64,
        cache_write_tokens: cw.trunc() as i64,
        total_tokens: total,
    };
    let clean_model = model.map(|m| m.split_once('/').map_or(m, |(_, rhs)| rhs));
    stats.add_tokens(when, session_id, clean_model, &bucket, total);
}

fn pi_contribution(
    provider: &str,
    path: &Path,
    now: DateTime<Utc>,
    copied: &HashSet<String>,
) -> FileContribution {
    let cutoff = now - Duration::days(STATS_DAYS);
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let mut stats = StatsAccumulator::new("");
    let mut pending_prompts: Vec<DateTime<Utc>> = Vec::new();
    let mut deferred = false;
    let mut active: (Option<&'static str>, Option<String>) = (None, None);

    if let Ok(file) = File::open(path) {
        let reader = BufReader::new(file);
        for bytes in reader.split(b'\n') {
            let Ok(bytes) = bytes else {
                deferred = true;
                break;
            };
            let line = String::from_utf8_lossy(&bytes);
            if line.trim().is_empty() {
                continue;
            }
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let rtype = row.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if rtype == "session" {
                if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                    if !id.is_empty() {
                        session_id = id.to_string();
                    }
                }
                continue;
            }
            if rtype == "model_change" {
                active = (
                    row.get("provider")
                        .and_then(|v| v.as_str())
                        .and_then(pi_alias),
                    row.get("modelId")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                );
                continue;
            }
            let inherited = row
                .get("id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| copied.contains(id));

            if rtype != "message" {
                if let Some(usage) = row.get("usage").and_then(|v| v.as_object()) {
                    if inherited {
                        continue;
                    }
                    let (prov, model) =
                        if let Some(p) = row.get("provider").and_then(|v| v.as_str()) {
                            (
                                pi_alias(p),
                                row.get("model").and_then(|v| v.as_str()).map(String::from),
                            )
                        } else {
                            active.clone()
                        };
                    if let Some(when) = row.get("timestamp").and_then(parse_pi_time) {
                        if when > now {
                            deferred = true;
                        } else if prov == Some(provider) && when >= cutoff {
                            pi_usage(usage, model.as_deref(), when, &session_id, &mut stats);
                        }
                    }
                }
                continue;
            }

            let Some(m) = row.get("message").and_then(|v| v.as_object()) else {
                continue;
            };
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "assistant" {
                active = (
                    m.get("provider")
                        .and_then(|v| v.as_str())
                        .and_then(pi_alias),
                    m.get("model").and_then(|v| v.as_str()).map(String::from),
                );
            }
            if inherited {
                continue;
            }
            let Some(when) = row
                .get("timestamp")
                .filter(|v| {
                    !matches!(v, Value::Null | Value::Bool(false))
                        && v.as_str() != Some("")
                        && v.as_f64() != Some(0.0)
                })
                .or_else(|| m.get("timestamp"))
                .and_then(parse_pi_time)
            else {
                continue;
            };
            if when < cutoff {
                continue;
            }
            if when > now {
                deferred = true;
                if role == "assistant" {
                    pending_prompts.clear();
                }
                continue;
            }
            if role == "user" {
                pending_prompts.push(when);
            } else if role == "assistant" {
                if m.get("provider")
                    .and_then(|v| v.as_str())
                    .and_then(pi_alias)
                    == Some(provider)
                {
                    for pw in &pending_prompts {
                        stats.add_prompt(*pw, &session_id);
                    }
                    let empty = Map::new();
                    let u = m.get("usage").and_then(|v| v.as_object()).unwrap_or(&empty);
                    pi_usage(
                        u,
                        m.get("model").and_then(|v| v.as_str()),
                        when,
                        &session_id,
                        &mut stats,
                    );
                }
                pending_prompts.clear();
            }
        }
    }

    FileContribution {
        session_id: None,
        days: stats.days,
        models: stats.models,
        cacheable: !deferred,
        partial: false,
    }
}

pub fn pi_source() -> String {
    pi_activity::display(&pi_activity::sessions_dir())
}

pub fn pi_followed(mut result: Value) -> Value {
    let (_, setting) = pi_activity::sessions_location();
    let Some(setting_name) = setting else {
        return result;
    };
    let note = pi_activity::unfollowed_note(setting_name);
    if let Some(obj) = result.as_object_mut() {
        let existing = obj.get("note").and_then(|v| v.as_str()).unwrap_or("");
        let combined = if existing.is_empty() {
            note
        } else {
            format!("{note} {existing}")
        };
        obj.insert("note".to_string(), Value::String(scrub(&combined)));
        let mut scan = obj
            .get("scan")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        scan.insert(
            "pi_unfollowed".to_string(),
            Value::String(setting_name.to_string()),
        );
        obj.insert("scan".to_string(), Value::Object(scan));
    }
    result
}

pub fn merge_pi_stats(
    provider: &str,
    now: DateTime<Utc>,
    state_dir: &Path,
    parts: &mut Vec<Value>,
    scan: &mut Map<String, Value>,
    require_activity: bool,
) -> bool {
    let (pi_parts, pi_scan) = scan_pi_transcripts(provider, now, state_dir, None);
    if pi_parts.is_empty() {
        return false;
    }
    let share = pi_share(&pi_parts, now);
    if require_activity {
        let prompts = share
            .get("pi_prompts")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let sessions = share
            .get("pi_sessions")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if prompts == 0 && sessions == 0 {
            return false;
        }
    }
    parts.extend(pi_parts);
    for field in ["files_scanned", "files_cached"] {
        let total = scan.get(field).and_then(|v| v.as_u64()).unwrap_or(0)
            + pi_scan.get(field).and_then(|v| v.as_u64()).unwrap_or(0);
        scan.insert(field.to_string(), json!(total));
    }
    for (k, v) in share {
        scan.insert(k, v);
    }
    true
}

pub fn pi_share(pi_parts: &[Value], now: DateTime<Utc>) -> Map<String, Value> {
    let pi = absorb(pi_parts, now);
    let mut sessions = HashSet::new();
    let mut prompts: i64 = 0;
    for row in pi.days.values() {
        sessions.extend(row.sessions.iter().cloned());
        prompts += row.prompts;
    }
    let mut m = Map::new();
    m.insert("pi_prompts".to_string(), json!(prompts));
    m.insert("pi_sessions".to_string(), json!(sessions.len()));
    m
}

pub fn scan_pi_transcripts(
    provider: &str,
    now: DateTime<Utc>,
    state_dir: &Path,
    base: Option<&Path>,
) -> (Vec<Value>, Map<String, Value>) {
    let base = base
        .map(PathBuf::from)
        .unwrap_or_else(pi_activity::sessions_dir);
    let mut empty_scan = Map::new();
    empty_scan.insert("files_scanned".to_string(), json!(0));
    empty_scan.insert("files_cached".to_string(), json!(0));
    if !base.is_dir() {
        return (vec![], empty_scan);
    }

    let mut cache = load_stats_cache(state_dir);
    let mut entries = cache
        .get_mut("files")
        .and_then(Value::as_object_mut)
        .map(std::mem::take)
        .unwrap_or_default();

    let cutoff = (now - Duration::days(STATS_DAYS)).timestamp() as f64;
    let files = recent_files(&base, ".jsonl", cutoff, None, None);
    let mut lineage = Lineage::new(&files);

    let prefix = format!("pi:{provider}:");
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut scanned: u64 = 0;
    let mut cached: u64 = 0;

    for path in &files {
        let key = format!("{prefix}{}", path.to_string_lossy());
        seen.insert(key.clone());
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let size = meta.len();
        let mtime = file_mtime_secs(&meta);
        let ancestors = lineage.ancestors(path);
        let signature: String = ancestors
            .iter()
            .map(|a| {
                format!(
                    "{}:{}",
                    resolved_path_str(a),
                    stat_signature(std::slice::from_ref(a))
                )
            })
            .collect::<Vec<_>>()
            .join("|");

        let is_hit = entries.get(&key).is_some_and(|hit| {
            hit.get("size").and_then(|v| v.as_u64()) == Some(size)
                && hit
                    .get("mtime")
                    .and_then(|v| v.as_f64())
                    .is_some_and(|m| m == mtime)
                && hit.get("ancestors").and_then(|v| v.as_str()) == Some(signature.as_str())
        });
        if is_hit {
            if let Some(hit) = entries.get(&key) {
                out.push(hit.clone());
                cached += 1;
                continue;
            }
        }

        let inherited = lineage.inherited(&ancestors);
        let raw = pi_contribution(provider, path, now, &inherited);
        let mut fresh = contribution_to_json(&raw);
        if let Some(obj) = fresh.as_object_mut() {
            obj.insert("size".to_string(), json!(size));
            obj.insert("mtime".to_string(), json!(mtime));
            obj.insert("ancestors".to_string(), Value::String(signature));
        }
        if raw.cacheable {
            entries.insert(key, fresh.clone());
        } else {
            entries.remove(&key);
        }
        out.push(fresh);
        scanned += 1;
    }

    let before = entries.len();
    entries.retain(|k, _| !k.starts_with(&prefix) || seen.contains(k));
    if scanned > 0 || before != entries.len() {
        cache["files"] = Value::Object(entries);
        save_stats_cache(&cache, state_dir);
    }

    let mut scan_map = Map::new();
    scan_map.insert("files_scanned".to_string(), json!(scanned));
    scan_map.insert("files_cached".to_string(), json!(cached));
    (out, scan_map)
}

pub fn stats_for(
    provider: &str,
    now: DateTime<Utc>,
    state_dir: &Path,
    reason: Option<&str>,
) -> Value {
    match provider {
        "claude-code" => scan_claude_stats(now, None, state_dir, "claude-code"),
        "codex" => scan_codex_stats(now, None, state_dir),
        "command-code" => scan_command_code_stats(now, None, state_dir),
        "opencode-go" => scan_opencode_stats(now, None, state_dir),
        "clinepass" => scan_cline_stats(now, None, state_dir),
        "antigravity" => agy_usage::scan_stats(now, None, state_dir),
        _ => no_stats("", json!({}), reason.unwrap_or("no local transcript")),
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    #[test]
    fn limits_include_newlines_and_unterminated_records() {
        let scan = |data: &[u8], total, line| read_rows(data, Some(total), line, |_| {});
        assert!(scan(b"{}\n{}", 5, 3).is_ok());
        assert!(matches!(
            scan(b"{}\n{}", 4, 3),
            Err(CodexReadError::DecodeLimit)
        ));
        assert!(matches!(
            scan(b"{}\n", 5, 2),
            Err(CodexReadError::DecodeLimit)
        ));
        let mut data = &b"unterminated"[..];
        assert!(matches!(
            read_rows(&mut data, Some(20), 3, |_| {}),
            Err(CodexReadError::DecodeLimit)
        ));
        assert_eq!(data, b"rminated");
    }
}
