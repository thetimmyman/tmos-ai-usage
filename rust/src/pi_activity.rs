use crate::schema::{display_path, expand_tilde, home_dir, now_utc, parse_iso_str, read_json};
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub const HEADER_MAX: usize = 64 * 1024;
pub const LINEAGE_MAX: usize = 16;
pub const SCAN_MAX_FILES: usize = 600;

pub fn pi_alias(raw: &str) -> Option<&'static str> {
    match raw {
        "commandcode" | "command-code" => Some("command-code"),
        "clinepass" => Some("clinepass"),
        "opencode-go" => Some("opencode-go"),
        "openai-codex" => Some("codex"),
        "google-ai-ultra" => Some("antigravity"),
        _ => None,
    }
}

pub fn is_pi_aliased_provider(provider: &str) -> bool {
    matches!(
        provider,
        "command-code" | "clinepass" | "opencode-go" | "codex" | "antigravity"
    )
}

fn absolute_expanded(value: &str) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    let candidate = expand_tilde(value);
    if candidate.is_absolute() {
        Some(candidate)
    } else {
        None
    }
}

pub fn agent_dir() -> (PathBuf, &'static str) {
    let default = home_dir().join(".pi").join("agent");
    let configured = env::var("PI_CODING_AGENT_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    if configured.is_empty() {
        return (default, "using the default Pi agent directory");
    }
    if let Some(candidate) = absolute_expanded(&configured) {
        return (candidate, "using configured absolute Pi agent directory");
    }
    (
        default,
        "PI_CODING_AGENT_DIR is not absolute; using the default Pi agent directory",
    )
}

pub fn sessions_location() -> (PathBuf, Option<&'static str>) {
    let agent = agent_dir().0;
    let default = agent.join("sessions");
    let configured = env::var("PI_CODING_AGENT_SESSION_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !configured.is_empty() {
        return match absolute_expanded(&configured) {
            Some(found) => (found, None),
            None => (default, Some("PI_CODING_AGENT_SESSION_DIR")),
        };
    }
    let configured_agent = env::var("PI_CODING_AGENT_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !configured_agent.is_empty() && absolute_expanded(&configured_agent).is_none() {
        return (default, Some("PI_CODING_AGENT_DIR"));
    }
    let settings = read_json(&agent.join("settings.json"));
    let session_dir_val = settings
        .as_ref()
        .and_then(|v| v.get("sessionDir"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if session_dir_val.is_empty() {
        return (default, None);
    }
    match absolute_expanded(session_dir_val) {
        Some(found) => (found, None),
        None => (default, Some("sessionDir")),
    }
}

pub fn sessions_dir() -> PathBuf {
    sessions_location().0
}

pub fn unfollowed_note(setting: &str) -> String {
    let label = match setting {
        "PI_CODING_AGENT_SESSION_DIR" => "Pi's session directory variable",
        "PI_CODING_AGENT_DIR" => "Pi's agent directory variable",
        "sessionDir" => "Pi's sessionDir setting",
        _ => "a Pi directory setting",
    };
    format!("Incomplete: {label} is relative; sessions Pi wrote there are not counted.")
}

pub fn display(path: &Path) -> String {
    display_path(path)
}

pub fn resolved_path_str(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub struct Lineage {
    files: HashMap<String, PathBuf>,
    names: HashMap<String, PathBuf>,
    links: HashMap<String, Option<String>>,
    ids_cache: HashMap<String, HashSet<String>>,
}

impl Lineage {
    pub fn new(files: &[PathBuf]) -> Self {
        let mut map = HashMap::new();
        let mut by_name: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for p in files {
            map.insert(resolved_path_str(p), p.clone());
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                by_name.entry(name.to_string()).or_default().push(p.clone());
            }
        }
        let names = by_name
            .into_iter()
            .filter_map(|(k, mut v)| if v.len() == 1 { Some((k, v.remove(0))) } else { None })
            .collect();
        Self {
            files: map,
            names,
            links: HashMap::new(),
            ids_cache: HashMap::new(),
        }
    }

    fn link(&mut self, path: &Path) -> Option<String> {
        let key = resolved_path_str(path);
        if let Some(cached) = self.links.get(&key) {
            return cached.clone();
        }
        let mut parent = None;
        if let Ok(file) = File::open(path) {
            let mut reader = BufReader::new(file).take(HEADER_MAX as u64 + 1);
            let mut buf = Vec::new();
            if let Ok(n) = reader.read_until(b'\n', &mut buf) {
                if n > 0 && n <= HEADER_MAX {
                    if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) {
                        if obj.get("type").and_then(|v| v.as_str()) == Some("session") {
                            if let Some(ps) = obj.get("parentSession").and_then(|v| v.as_str()) {
                                let trimmed = ps.trim();
                                if !trimmed.is_empty() {
                                    parent = Some(trimmed.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        self.links.insert(key, parent.clone());
        parent
    }

    fn locate(&self, link: &str) -> Option<PathBuf> {
        let candidate = PathBuf::from(link);
        if candidate.is_absolute() {
            if let Some(found) = self.files.get(&resolved_path_str(&candidate)) {
                return Some(found.clone());
            }
        }
        if let Some(name) = candidate.file_name().and_then(|n| n.to_str()) {
            if let Some(found) = self.names.get(name) {
                return Some(found.clone());
            }
        }
        if candidate.is_absolute() && candidate.is_file() {
            Some(candidate)
        } else {
            None
        }
    }

    pub fn ancestors(&mut self, path: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(resolved_path_str(path));
        let mut current = path.to_path_buf();
        for _ in 0..LINEAGE_MAX {
            let Some(link) = self.link(&current) else {
                break;
            };
            let Some(target) = self.locate(&link) else {
                break;
            };
            let key = resolved_path_str(&target);
            if !seen.insert(key.clone()) {
                break;
            }
            if let Some(scanned) = self.files.get(&key) {
                found.push(scanned.clone());
            }
            current = target;
        }
        found
    }

    pub fn ids(&mut self, path: &Path) -> HashSet<String> {
        let key = resolved_path_str(path);
        if let Some(cached) = self.ids_cache.get(&key) {
            return cached.clone();
        }
        let mut ids = HashSet::new();
        if let Ok(file) = File::open(path) {
            let reader = BufReader::new(file);
            for line in reader.split(b'\n').map_while(Result::ok) {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) {
                    if obj.get("type").and_then(|v| v.as_str()) != Some("session") {
                        if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                            ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
        self.ids_cache.insert(key, ids.clone());
        ids
    }

    pub fn inherited(&mut self, ancestors: &[PathBuf]) -> HashSet<String> {
        let mut found = HashSet::new();
        for path in ancestors {
            found.extend(self.ids(path));
        }
        found
    }
}

pub fn with_ancestors(files: Vec<PathBuf>, candidates: &[PathBuf]) -> Vec<PathBuf> {
    if files.len() >= candidates.len() {
        return files;
    }
    let mut lineage = Lineage::new(candidates);
    let mut kept: HashSet<String> = files.iter().map(|p| resolved_path_str(p)).collect();
    let mut out = files.clone();
    for path in &files {
        for ancestor in lineage.ancestors(path) {
            let key = resolved_path_str(&ancestor);
            if kept.insert(key) {
                out.push(ancestor);
            }
        }
    }
    out
}

pub fn parse_pi_time(raw: &Value) -> Option<DateTime<Utc>> {
    match raw {
        Value::Number(n) => {
            let ms = n.as_f64()?;
            if !ms.is_finite() {
                return None;
            }
            let secs = ms / 1000.0;
            let whole = secs.floor() as i64;
            let nanos = ((secs - secs.floor()) * 1_000_000_000.0).round() as u32;
            Utc.timestamp_opt(whole, nanos.min(999_999_999)).single()
        }
        Value::String(s) => {
            // Pi timestamps must be timezone-aware when ISO strings.
            let trimmed = s.trim();
            if !(trimmed.ends_with('Z')
                || trimmed.contains('+')
                || trimmed.get(19..).is_some_and(|s| s.contains('-')))
            {
                return None;
            }
            parse_iso_str(trimmed)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct PiProviderCounts {
    pub turns: usize,
    pub sessions: usize,
}

pub fn scan(root: Option<&Path>, now: Option<DateTime<Utc>>) -> HashMap<String, PiProviderCounts> {
    let root = root.map(PathBuf::from).unwrap_or_else(sessions_dir);
    let now = now.unwrap_or_else(now_utc);
    let cutoff = now - Duration::days(30);
    let mut result: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    if !root.is_dir() {
        return HashMap::new();
    }

    let mut candidates: Vec<(i128, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&root).into_iter().filter_map(Result::ok) {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            if let Ok(meta) = path.metadata() {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i128)
                    .unwrap_or(0);
                candidates.push((mtime, path.to_path_buf()));
            }
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    let ordered: Vec<PathBuf> = candidates.into_iter().map(|(_, p)| p).collect();
    let head: Vec<PathBuf> = ordered.iter().take(SCAN_MAX_FILES).cloned().collect();
    let files = with_ancestors(head, &ordered);
    let mut lineage = Lineage::new(&files);

    for path in &files {
        let mut pending: Vec<(String, String)> = Vec::new();
        let mut session = resolved_path_str(path);
        let ancestors = lineage.ancestors(path);
        let copied = lineage.inherited(&ancestors);
        let Ok(file) = File::open(path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for (index, line) in reader.split(b'\n').map_while(Result::ok).enumerate() {
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) else {
                continue;
            };
            if row.get("type").and_then(|v| v.as_str()) == Some("session") {
                if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                    if !id.is_empty() {
                        session = id.to_string();
                    }
                }
                continue;
            }
            if row.get("type").and_then(|v| v.as_str()) != Some("message") {
                continue;
            }
            let Some(m) = row.get("message").and_then(|v| v.as_object()) else {
                continue;
            };
            if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                if copied.contains(id) {
                    continue;
                }
            }
            let raw_ts = row.get("timestamp").or_else(|| m.get("timestamp"));
            let Some(when) = raw_ts.and_then(parse_pi_time) else {
                continue;
            };
            match m.get("role").and_then(|v| v.as_str()) {
                Some("user") => {
                    if when >= cutoff && when <= now {
                        let key_id = row
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| index.to_string());
                        pending.push((session.clone(), key_id));
                    }
                }
                Some("assistant") if !pending.is_empty() => {
                    if let Some(provider) = m
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .and_then(pi_alias)
                    {
                        let entry = result
                            .entry(provider.to_string())
                            .or_insert_with(|| (0, HashSet::new()));
                        for key in &pending {
                            if seen.insert(key.clone()) {
                                entry.0 += 1;
                                entry.1.insert(session.clone());
                            }
                        }
                    }
                    pending.clear();
                }
                _ => {}
            }
        }
    }

    result
        .into_iter()
        .map(|(k, (turns, sessions))| {
            (
                k,
                PiProviderCounts {
                    turns,
                    sessions: sessions.len(),
                },
            )
        })
        .collect()
}
