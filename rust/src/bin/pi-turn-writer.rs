//! The Pi extension owns the deadline. This process owns one task lock and
//! receives only the hashed observation, never the conversation.
use chrono::{DateTime, FixedOffset, SecondsFormat};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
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

fn timestamp(s: &str) -> io::Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(s).map_err(|_| invalid())
}

fn private_file(path: &Path, lock: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(lock)
        .create(lock)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    check(meta.is_file() && meta.mode() & 0o077 == 0)?;
    Ok(file)
}

fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match private_file(path, false) {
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
    let mut tmp = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(path.parent().ok_or_else(invalid)?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn line(buf: &mut Vec<u8>, value: Value) -> io::Result<()> {
    serde_json::to_writer(&mut *buf, &value)?;
    buf.push(b'\n');
    check(buf.len() <= MAX_BYTES)
}

fn record_error(path: &Path, event: &str) -> io::Result<()> {
    let mut ids = match read(path)? {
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
    if !ids.iter().any(|id| id == event) {
        check(ids.len() < MAX_EVENTS)?;
        ids.push(event.to_owned());
        let mut raw = Vec::new();
        line(
            &mut raw,
            json!({"schema_version": 1, "kind": ERROR_KIND, "event_ids": ids}),
        )?;
        replace(path, &raw)?;
    }
    Ok(())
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
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    let meta = fs::symlink_metadata(root)?;
    check(meta.is_dir() && meta.mode() & 0o077 == 0)?;
    let file = root.join(format!("pi-{}.jsonl", &item.task_id[3..]));
    let lock = private_file(&file.with_extension("jsonl.lock"), true)?;
    lock.lock()?;

    // Keep previously validated rows byte-for-byte, including those written by
    // older extensions. Only the next event needs serialization.
    let mut log = read(&file)?.unwrap_or_default();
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
    if item.assistant_error {
        record_error(
            &file.with_extension("jsonl.assistant-errors.json"),
            &item.event_id,
        )?;
    }
    if replay {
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
                "cohort":"pi-observed-provider-session", "started_at":item.occurred_at
            }),
        )?;
    } else if !log.ends_with(b"\n") {
        log.push(b'\n');
    }
    let last = previous.unwrap_or(at).max(at);
    let precision = if last.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    line(
        &mut log,
        json!({
            "type":"turns_recorded", "event_id":item.event_id, "task_id":item.task_id,
            "turns":1, "errors":0, "occurred_at":last.to_rfc3339_opts(precision, true)
        }),
    )?;
    replace(&file, &log)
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
