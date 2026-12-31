//! The Pi extension owns the deadline. This process owns one task lock and
//! receives only the hashed observation, never the conversation.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_EVENTS: usize = 5000;
const ERROR_KIND: &str = "pi_assistant_errors_not_verified_upstream";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    task_id: String,
    event_id: String,
    provider: String,
    occurred_at: String,
    errors: u8,
    assistant_error: bool,
}

#[derive(Deserialize)]
struct Errors {
    schema_version: u8,
    kind: String,
    event_ids: Vec<String>,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn check(ok: bool) -> io::Result<()> {
    ok.then_some(()).ok_or_else(invalid)
}

fn identity(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn current_euid() -> io::Result<u32> {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(euid) = rest.split_whitespace().nth(1).and_then(|s| s.parse().ok()) {
                    return Ok(euid);
                }
            }
        }
    }
    Ok(tempfile::tempfile()?.metadata()?.uid())
}

fn timestamp(s: &str) -> io::Result<DateTime<Utc>> {
    let dt = DateTime::parse_from_rfc3339(s)
        .map_err(|_| invalid())?
        .with_timezone(&Utc);
    Ok(DateTime::from_timestamp_micros(dt.timestamp_micros()).unwrap_or(dt))
}

fn format_ts(dt: DateTime<Utc>) -> String {
    let precision = if dt.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    dt.to_rfc3339_opts(precision, true)
}

fn private_file(path: &Path, lock: bool, euid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(lock)
        .create(lock)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    check(meta.is_file() && meta.uid() == euid && meta.mode() & 0o077 == 0)?;
    Ok(file)
}

fn read(path: &Path, euid: u32) -> io::Result<Option<Vec<u8>>> {
    let file = match private_file(path, false, euid) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    check(bytes.len() <= MAX_BYTES)?;
    Ok(Some(bytes))
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    check(bytes.len() <= MAX_BYTES)?;
    let parent = path.parent().ok_or_else(invalid)?;
    let parent_dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    let mut tmp = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    parent_dir.sync_all()
}

fn line(buf: &mut Vec<u8>, value: Value) -> io::Result<()> {
    serde_json::to_writer(&mut *buf, &value)?;
    buf.push(b'\n');
    check(buf.len() <= MAX_BYTES)
}

fn prepare_error_update(path: &Path, event: &str, euid: u32) -> io::Result<Option<Vec<u8>>> {
    let mut ids = match read(path, euid)? {
        Some(bytes) => {
            let previous: Errors = serde_json::from_slice(&bytes)?;
            check(
                previous.schema_version == 1
                    && previous.kind == ERROR_KIND
                    && previous.event_ids.len() <= MAX_EVENTS
                    && previous.event_ids.iter().all(|id| identity(id, "pi-turn:")),
            )?;
            previous.event_ids
        }
        None => Vec::new(),
    };
    if ids.iter().any(|id| id == event) {
        return Ok(None);
    }
    check(ids.len() < MAX_EVENTS)?;
    ids.push(event.to_owned());
    let mut raw = Vec::new();
    line(
        &mut raw,
        json!({"schema_version": 1, "kind": ERROR_KIND, "event_ids": ids}),
    )?;
    Ok(Some(raw))
}

fn normalize_abs(path: &Path) -> io::Result<PathBuf> {
    check(path.is_absolute())?;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::RootDir => out.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
            Component::Prefix(_) => return Err(invalid()),
        }
    }
    check(!out.as_os_str().is_empty())?;
    Ok(out)
}

fn resolve_existing_prefix(abs: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(abs) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cursor = abs;
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else { break };
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cursor = parent;
    }
    abs.to_path_buf()
}

fn check_no_symlinks(abs: &Path) -> io::Result<()> {
    let mut cursor = PathBuf::new();
    for part in abs.components() {
        match part {
            Component::RootDir => cursor.push(part.as_os_str()),
            Component::Normal(s) => {
                cursor.push(s);
                match fs::symlink_metadata(&cursor) {
                    Ok(meta) if meta.file_type().is_symlink() => return Err(invalid()),
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Resolve the parent state folder once while keeping the leaf directory (`outcome-events`)
/// unresolved so a symlinked inbox directory is still refused.
fn resolve_events_root(root: &Path) -> io::Result<PathBuf> {
    let abs = normalize_abs(root)?;
    let name = abs.file_name().ok_or_else(invalid)?;
    let parent = abs.parent().ok_or_else(invalid)?;
    let resolved = resolve_existing_prefix(parent).join(name);
    check_no_symlinks(&resolved)?;
    Ok(resolved)
}

fn write(root: &Path, item: Observation) -> io::Result<()> {
    check(
        root.is_absolute()
            && item.errors == 0
            && identity(&item.task_id, "pi:")
            && identity(&item.event_id, "pi-turn:")
            && matches!(
                item.provider.as_str(),
                "command-code" | "clinepass" | "opencode-go" | "codex" | "antigravity"
            ),
    )?;
    let at = timestamp(&item.occurred_at)?;
    let euid = current_euid()?;
    let root = resolve_events_root(root)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let root_dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&root)?;
    let meta = root_dir.metadata()?;
    check(meta.is_dir() && meta.uid() == euid && meta.mode() & 0o077 == 0)?;
    let file = root.join(format!("pi-{}.jsonl", &item.task_id[3..]));
    let sidecar = file.with_extension("jsonl.assistant-errors.json");
    let lock = private_file(&file.with_extension("jsonl.lock"), true, euid)?;
    lock.lock()?;

    // Keep previously validated rows byte-for-byte, including those written by
    // older extensions. Only the next event needs serialization.
    let mut log = read(&file, euid)?.unwrap_or_default();
    let mut count = 0;
    let mut replay = false;
    let mut previous = None;
    for row in log.split(|b| *b == b'\n') {
        if row.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let event: Value = serde_json::from_slice(row)?;
        check(count < MAX_EVENTS && event["task_id"] == item.task_id)?;
        let time = if count == 0 {
            check(event["type"] == "task_registered" && event["provider"] == item.provider)?;
            &event["started_at"]
        } else {
            check(event["type"] == "turns_recorded")?;
            &event["occurred_at"]
        };
        previous = Some(timestamp(time.as_str().ok_or_else(invalid)?)?);
        replay |= event["event_id"] == item.event_id;
        count += 1;
    }
    if replay {
        if item.assistant_error {
            if let Some(raw) = prepare_error_update(&sidecar, &item.event_id, euid)? {
                replace(&sidecar, &raw)?;
            }
        }
        return Ok(());
    }
    check(count < MAX_EVENTS)?;
    if count == 0 {
        log.clear();
        line(
            &mut log,
            json!({
                "type":"task_registered", "event_id":format!("{}:registered", item.task_id),
                "task_id":item.task_id, "provider":item.provider,
                "cohort":"pi-observed-provider-session", "started_at":format_ts(at)
            }),
        )?;
    } else if !log.ends_with(b"\n") {
        log.push(b'\n');
    }
    let last = previous.unwrap_or(at).max(at);
    line(
        &mut log,
        json!({
            "type":"turns_recorded", "event_id":item.event_id, "task_id":item.task_id,
            "turns":1, "errors":0, "occurred_at":format_ts(last)
        }),
    )?;
    let sidecar_update = if item.assistant_error {
        prepare_error_update(&sidecar, &item.event_id, euid)?
    } else {
        None
    };
    replace(&file, &log)?;
    if let Some(raw) = sidecar_update {
        replace(&sidecar, &raw)?;
    }
    Ok(())
}

fn run() -> io::Result<()> {
    let mut raw = Vec::new();
    io::stdin().take(4097).read_to_end(&mut raw)?;
    check(raw.len() <= 4096)?;
    let path = std::env::args_os().nth(1).ok_or_else(invalid)?;
    write(Path::new(&path), serde_json::from_slice(&raw)?)
}

fn main() -> ExitCode {
    if run().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
