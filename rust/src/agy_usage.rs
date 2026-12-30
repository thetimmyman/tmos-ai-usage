use crate::parsers::parse_antigravity;
use crate::schema::{
    expand_tilde, home_dir, parse_iso_str, read_json, sha256_hex, unknown, STATS_DAYS,
};
use crate::stats::{
    absorb, file_mtime_secs, no_stats, pi_followed, pi_share, pi_source, scan_pi_transcripts,
    scan_transcripts, FileContribution, StatsAccumulator, TokenBucket,
};
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration as StdDuration, Instant};

pub const MIN_VERSION: (u32, u32, u32) = (1, 3, 5);
pub const MAX_OUTPUT: usize = 256 * 1024;
pub const MAX_LINE: usize = 2 * 1024 * 1024;
pub const MAX_TRANSCRIPT: usize = 32 * 1024 * 1024;
pub const LOG_NAME: &str = "agy-cli.log";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    Unavailable,
    OldVersion,
    NoLogFile,
    Unauthenticated,
    Timeout,
    Oversized,
    InvalidJson,
    Failed,
}

impl CliError {
    pub fn reason(&self) -> &'static str {
        match self {
            CliError::Unavailable => "Install the official Antigravity CLI (agy) to read its quota",
            CliError::OldVersion => "Update agy to 1.3.5 or newer for read-only JSON quota checks",
            CliError::NoLogFile => "Update agy to read its quota: this release has no --log-file, so every check would leave another log file",
            CliError::Unauthenticated => "Run agy interactively and sign in with your Google subscription account",
            CliError::Timeout => "Official agy quota check timed out; retry after checking agy",
            CliError::Oversized | CliError::InvalidJson | CliError::Failed => {
                "Official agy quota check failed; check agy interactively"
            }
        }
    }
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(\d+)\.(\d+)\.(\d+)\s*$").expect("valid regex"))
}

fn which(bin: &str) -> Option<PathBuf> {
    let p = PathBuf::from(bin);
    if p.components().count() > 1 {
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run_cli(binary: &Path, args: &[&str], timeout_s: u64) -> Result<(i32, Vec<u8>), CliError> {
    let mut child = Command::new(binary)
        .args(args)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| CliError::Unavailable)?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.take((MAX_OUTPUT + 1) as u64).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.take(MAX_OUTPUT as u64).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + StdDuration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CliError::Timeout);
                }
                std::thread::sleep(StdDuration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                return Err(CliError::Failed);
            }
        }
    };

    let raw = stdout_thread.join().unwrap_or_default();
    let diag = stderr_thread.join().unwrap_or_default();
    if raw.len() > MAX_OUTPUT {
        return Err(CliError::Oversized);
    }
    let code = status.code().unwrap_or(1);
    if code != 0 {
        let err_lower = String::from_utf8_lossy(&diag).to_ascii_lowercase();
        if err_lower.contains("authentication required")
            || err_lower.contains("unauthenticated")
            || err_lower.contains("sign in")
            || err_lower.contains("login required")
        {
            return Err(CliError::Unauthenticated);
        }
        if err_lower.contains("flag provided but not defined") && err_lower.contains("log-file") {
            return Err(CliError::NoLogFile);
        }
    }
    Ok((code, raw))
}

fn prepare_log_file(path: Option<&Path>) -> (PathBuf, Option<tempfile::TempDir>) {
    if let Some(p) = path {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        #[cfg(unix)]
        let opened = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(p)
        };
        #[cfg(not(unix))]
        let opened = OpenOptions::new().write(true).create(true).truncate(true).open(p);
        if opened.is_ok() {
            return (p.to_path_buf(), None);
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("tmos-agy-")
        .tempdir()
        .expect("tempdir");
    let log_path = dir.path().join(LOG_NAME);
    (log_path, Some(dir))
}

pub fn cli_json(log_file: Option<&Path>, binary: Option<&str>) -> Result<Value, CliError> {
    let resolved: Option<PathBuf> = if let Some(b) = binary {
        let expanded = expand_tilde(b);
        if expanded.is_file() {
            Some(expanded)
        } else {
            which(b)
        }
    } else if let Ok(env_bin) = env::var("TMOS_AGY_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                Some(p)
            } else {
                which(trimmed)
            }
        } else {
            which("agy").or_else(|| {
                let fb = home_dir().join(".local/bin/agy");
                fb.is_file().then_some(fb)
            })
        }
    } else {
        which("agy").or_else(|| {
            let fb = home_dir().join(".local/bin/agy");
            fb.is_file().then_some(fb)
        })
    };

    let Some(bin_path) = resolved else {
        return Err(CliError::Unavailable);
    };

    let (code, raw) = run_cli(&bin_path, &["--version"], 3)?;
    let ver_str = String::from_utf8_lossy(&raw);
    let Some(caps) = version_re().captures(&ver_str) else {
        return Err(CliError::OldVersion);
    };
    let parsed_ver = (
        caps[1].parse::<u32>().unwrap_or(0),
        caps[2].parse::<u32>().unwrap_or(0),
        caps[3].parse::<u32>().unwrap_or(0),
    );
    if code != 0 || parsed_ver < MIN_VERSION {
        return Err(CliError::OldVersion);
    }

    let (log_path, _guard) = prepare_log_file(log_file);
    let log_str = log_path.to_string_lossy().to_string();
    let (code, raw) = run_cli(
        &bin_path,
        &[
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "15s",
            "--log-file",
            &log_str,
        ],
        18,
    )?;

    let payload: Value = serde_json::from_slice(&raw)
        .map_err(|_| if code != 0 { CliError::Failed } else { CliError::InvalidJson })?;
    if !payload.is_object() {
        return Err(CliError::InvalidJson);
    }
    if code != 0 || payload.get("status").and_then(|v| v.as_str()) != Some("SUCCESS") {
        let err = payload
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if err.contains("authentication")
            || err.contains("sign in")
            || err.contains("unauthenticated")
            || err.contains("login")
        {
            return Err(CliError::Unauthenticated);
        }
        return Err(CliError::Failed);
    }
    Ok(payload)
}

pub fn collect(
    state_dir: &Path,
    provider: &str,
    binary: Option<&str>,
    log_name: &str,
    label: Option<&str>,
) -> Value {
    let settings_path = home_dir().join(".gemini/antigravity-cli/settings.json");
    if let Some(settings) = read_json(&settings_path) {
        if settings.get("modelProvider").and_then(|v| v.as_str()) == Some("gemini") {
            let mut out = unknown(
                provider,
                "agy is configured for Gemini API billing; use its Google subscription sign-in for quota",
                "cli",
                "unknown",
            );
            if let Some(lbl) = label {
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("label".to_string(), Value::String(lbl.to_string()));
                }
            }
            return out;
        }
    }

    let log_file = state_dir.join(log_name);
    let mut out = match cli_json(Some(&log_file), binary) {
        Ok(payload) => parse_antigravity(&payload, None, provider),
        Err(err) => {
            let status = if err == CliError::Unauthenticated {
                "unauthenticated"
            } else {
                "unknown"
            };
            unknown(provider, err.reason(), "cli", status)
        }
    };
    if let Some(lbl) = label {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("label".to_string(), Value::String(lbl.to_string()));
        }
    }
    out
}

// ------------------------------------------------------------------ Antigravity transcripts

const TRANSCRIPTS: [&str; 2] = ["transcript_full.jsonl", "transcript.jsonl"];

#[derive(Debug, Clone, PartialEq)]
struct StepInfo {
    kind: Option<String>,
    source: Option<String>,
    created_at: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

fn exports_in(logs_dir: &Path) -> Vec<PathBuf> {
    TRANSCRIPTS
        .iter()
        .map(|name| logs_dir.join(name))
        .filter(|p| p.is_file())
        .collect()
}

fn is_anchor(path: &Path) -> bool {
    let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !TRANSCRIPTS.contains(&fname) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    // Match `*/.system_generated/logs/transcript*.jsonl`
    let in_logs = parent.file_name().and_then(|n| n.to_str()) == Some("logs")
        && parent
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(".system_generated");
    if !in_logs {
        return false;
    }
    let mut newest: Option<(f64, PathBuf)> = None;
    for exp in exports_in(parent) {
        let Ok(meta) = fs::metadata(&exp) else {
            continue;
        };
        let mtime = file_mtime_secs(&meta);
        if newest.as_ref().is_none_or(|(t, _)| mtime > *t) {
            newest = Some((mtime, exp));
        }
    }
    newest.is_some_and(|(_, p)| p == path)
}

fn read_steps(path: &Path) -> Option<(BTreeMap<i64, StepInfo>, bool)> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len() as usize;
    let mut partial = false;
    let mut read_bytes: usize = 0;

    if size > MAX_TRANSCRIPT {
        partial = true;
        let seek_pos = (size - MAX_TRANSCRIPT - 1) as u64;
        file.seek(SeekFrom::Start(seek_pos)).ok()?;
        let mut one = [0u8; 1];
        file.read_exact(&mut one).ok()?;
        let mut reader = BufReader::new(file);
        if one[0] != b'\n' {
            let mut skip = Vec::new();
            while read_bytes < MAX_TRANSCRIPT {
                skip.clear();
                let n = reader
                    .by_ref()
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut skip)
                    .ok()?;
                read_bytes += n;
                if n == 0 || skip.ends_with(b"\n") {
                    break;
                }
            }
        }
        return Some((read_steps_loop(reader, &mut read_bytes)?, partial));
    }

    let reader = BufReader::new(file);
    Some((read_steps_loop(reader, &mut read_bytes)?, partial))
}

fn read_steps_loop(mut reader: impl BufRead, read_bytes: &mut usize) -> Option<BTreeMap<i64, StepInfo>> {
    let mut steps = BTreeMap::new();
    let mut buf = Vec::new();
    while *read_bytes < MAX_TRANSCRIPT {
        buf.clear();
        let n = reader
            .by_ref()
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut buf)
            .ok()?;
        if n == 0 {
            break;
        }
        *read_bytes += n;
        if n > MAX_LINE {
            while !buf.ends_with(b"\n") && *read_bytes < MAX_TRANSCRIPT {
                buf.clear();
                match reader
                    .by_ref()
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut buf)
                {
                    Ok(0) => break,
                    Err(_) => return None,
                    Ok(m) => *read_bytes += m,
                }
            }
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        if row.get("status").and_then(|v| v.as_str()) != Some("DONE") {
            continue;
        }
        let Some(step_idx) = row
            .get("step_index")
            .and_then(|v| v.as_i64())
            .filter(|&i| i >= 0)
        else {
            continue;
        };
        if steps.contains_key(&step_idx) {
            continue;
        }
        let input_tokens = row
            .get("input_tokens")
            .filter(|v| !v.is_boolean())
            .and_then(|v| v.as_i64());
        let output_tokens = row
            .get("output_tokens")
            .filter(|v| !v.is_boolean())
            .and_then(|v| v.as_i64());
        steps.insert(
            step_idx,
            StepInfo {
                kind: row.get("type").and_then(|v| v.as_str()).map(String::from),
                source: row.get("source").and_then(|v| v.as_str()).map(String::from),
                created_at: row
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                input_tokens,
                output_tokens,
            },
        );
    }
    Some(steps)
}

fn merge_exports(exports: &[(BTreeMap<i64, StepInfo>, f64)]) -> BTreeMap<i64, StepInfo> {
    let mut merged: BTreeMap<i64, StepInfo> = BTreeMap::new();
    for (steps, _) in exports {
        let diverged = steps.iter().any(|(idx, step)| {
            merged.get(idx).is_some_and(|prev| {
                prev.kind != step.kind
                    || prev.source != step.source
                    || prev.created_at != step.created_at
            })
        });
        if diverged {
            // max_by keeps the last equal element. The full export comes first
            // on disk and must win if step counts, timestamps and mtimes tie.
            let best = exports.iter().rev().max_by(|(a_steps, a_mtime), (b_steps, b_mtime)| {
                let a_newest = a_steps
                    .values()
                    .filter_map(|s| s.created_at.as_deref().and_then(parse_iso_str))
                    .map(|dt| dt.timestamp_micros())
                    .max()
                    .unwrap_or(i64::MIN);
                let b_newest = b_steps
                    .values()
                    .filter_map(|s| s.created_at.as_deref().and_then(parse_iso_str))
                    .map(|dt| dt.timestamp_micros())
                    .max()
                    .unwrap_or(i64::MIN);
                a_steps
                    .len()
                    .cmp(&b_steps.len())
                    .then_with(|| a_newest.cmp(&b_newest))
                    .then_with(|| {
                        a_mtime
                            .partial_cmp(b_mtime)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            return best.map(|(s, _)| s.clone()).unwrap_or_default();
        }
        for (idx, step) in steps {
            merged.entry(*idx).or_insert_with(|| step.clone());
        }
    }
    merged
}

fn agy_contribution(path: &Path, now: DateTime<Utc>) -> FileContribution {
    let mut stats = StatsAccumulator::new("");
    let conv_dir = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .unwrap_or(path);
    let session = sha256_hex(conv_dir.to_string_lossy().as_bytes());
    let cutoff = now - Duration::days(STATS_DAYS);
    let mut cacheable = true;
    let mut partial = false;
    let mut exports: Vec<(BTreeMap<i64, StepInfo>, f64)> = Vec::new();

    if let Some(parent) = path.parent() {
        for exp in exports_in(parent) {
            if let Some((steps, cut)) = read_steps(&exp) {
                let mtime = fs::metadata(&exp)
                    .map(|m| file_mtime_secs(&m))
                    .unwrap_or(f64::NEG_INFINITY);
                exports.push((steps, mtime));
                partial = partial || cut;
            } else {
                // A transient error cannot turn a truncated read into a cache hit.
                cacheable = false;
            }
        }
    }

    for (_, step) in merge_exports(&exports) {
        let Some(when) = step.created_at.as_deref().and_then(parse_iso_str) else {
            continue;
        };
        if when > now {
            cacheable = false;
            continue;
        }
        if when < cutoff {
            continue;
        }
        match (step.kind.as_deref(), step.source.as_deref()) {
            (Some("USER_INPUT"), Some("USER_EXPLICIT")) => {
                stats.add_prompt(when, &session);
            }
            (Some("PLANNER_RESPONSE"), Some("MODEL")) => {
                if let (Some(inp), Some(out)) = (step.input_tokens, step.output_tokens) {
                    if inp >= 0 && out >= 0 {
                        let total = inp + out;
                        let bucket = TokenBucket {
                            input_tokens: inp,
                            output_tokens: out,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            total_tokens: total,
                        };
                        stats.add_tokens(when, &session, None, &bucket, total);
                    }
                }
            }
            _ => {}
        }
    }

    FileContribution {
        session_id: None,
        days: stats.days,
        models: stats.models,
        cacheable,
        partial,
    }
}

#[test]
fn an_io_failure_discards_the_entire_export() {
    struct Interrupted;
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("input disappeared"))
        }
    }
    let line = b"{\"status\":\"DONE\",\"step_index\":1}\n";
    let input = BufReader::new(line.as_slice().chain(Interrupted));
    assert!(read_steps_loop(input, &mut 0).is_none());
}

pub fn scan_stats(now: DateTime<Utc>, root: Option<&Path>, state_dir: &Path) -> Value {
    account_stats(now, root, state_dir, "antigravity")
}

pub(crate) fn account_stats(
    now: DateTime<Utc>,
    root: Option<&Path>,
    state_dir: &Path,
    provider: &str,
) -> Value {
    let base = root
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".gemini/antigravity-cli/brain"));
    if let Some(parent) = base.parent() {
        if let Some(settings) = read_json(&parent.join("settings.json")) {
            if settings.get("modelProvider").and_then(|v| v.as_str()) == Some("gemini") {
                return no_stats(
                    "",
                    json!({}),
                    "agy is configured for Gemini API billing; subscription activity is unavailable",
                );
            }
        }
    }

    let siblings_fn = |p: &Path| -> Vec<PathBuf> {
        p.parent().map(exports_in).unwrap_or_default()
    };
    let (mut parts, mut scanned) = scan_transcripts(
        &base,
        now,
        agy_contribution,
        state_dir,
        ".jsonl",
        Some(&is_anchor),
        Some(&siblings_fn),
        None,
    );
    let partial = parts
        .iter()
        .filter(|p| p.get("partial").and_then(|v| v.as_bool()) == Some(true))
        .count();
    let agy_active = !absorb(&parts, now).days.is_empty();
    let mut pi_included = false;
    if root.is_none() {
        let (pi_parts, pi_scan) = scan_pi_transcripts("antigravity", now, state_dir, None);
        if !pi_parts.is_empty() {
            let share = pi_share(&pi_parts, now);
            let pi_prompts = share.get("pi_prompts").and_then(|v| v.as_i64()).unwrap_or(0);
            let pi_sessions = share
                .get("pi_sessions")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if pi_prompts > 0 || pi_sessions > 0 {
                parts.extend(pi_parts);
                let f_scanned = scanned
                    .get("files_scanned")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    + pi_scan
                        .get("files_scanned")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                let f_cached = scanned
                    .get("files_cached")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    + pi_scan
                        .get("files_cached")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                scanned.insert("files_scanned".to_string(), json!(f_scanned));
                scanned.insert("files_cached".to_string(), json!(f_cached));
                for (k, v) in share {
                    scanned.insert(k, v);
                }
                pi_included = true;
            }
        }
    }

    let mut stats = absorb(&parts, now);
    stats.source = if pi_included {
        format!("~/.gemini/antigravity-cli/brain + {}", pi_source())
    } else {
        "~/.gemini/antigravity-cli/brain".to_string()
    };
    scanned.insert("files_partial".to_string(), json!(partial));
    stats.scan = scanned;
    let mut result = stats.finish(now, provider, state_dir, false);
    if result.get("available").and_then(|v| v.as_bool()) == Some(true) {
        let retained_days = result
            .get("scan")
            .and_then(|s| s.get("retained_days"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if let Some(obj) = result.as_object_mut() {
            let prev = obj
                .get("note")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut note = if pi_included {
                let mut n = " Local activity only; includes Pi google-ai-ultra sessions (quota uses Google's separate third-party monthly allowance, not agy windows).".to_string();
                if agy_active || retained_days > 0 {
                    n.push_str(" agy transcripts report input + output tokens; cache overlap and model names are unspecified for agy. History may include other sign-ins.");
                }
                format!("{prev}{n}").trim().to_string()
            } else {
                format!("{prev} Local activity only. Tokens are reported input + output; cache overlap and model names are unspecified. History may include other sign-ins.")
                    .trim()
                    .to_string()
            };
            if partial > 0 {
                let mib = MAX_TRANSCRIPT / (1024 * 1024);
                note.push_str(&format!(
                    " Incomplete: {partial} transcript(s) over {mib} MiB; only the most recent {mib} MiB of each is counted."
                ));
            }
            obj.insert("note".to_string(), Value::String(note));
        }
    }
    if root.is_none() {
        pi_followed(result)
    } else {
        result
    }
}
