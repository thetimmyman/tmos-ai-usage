//! Incremental, restart-safe inbox ingestion from `outcome-events/*.jsonl`.
//! Stores optional newline-aligned prefix checkpoints inside the backward-compatible index
//! so large growing files parse only newly appended lines per round.
use crate::outcomes;
use crate::private_file::{
    check_dir, ensure_dir, lock_file, read_bounded, read_private_bounded, write_atomic, LockMode,
    PrivateFileError, ReadMode,
};
use crate::tasks::format::{is_hex64, py_json_bytes, sha256_hex};
use crate::tasks::ledger;
use crate::tasks::TaskError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_FILES: usize = 10;
pub const MAX_STATUS_FILES: usize = 1_000;
pub const MAX_STATUS_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;
pub const INDEX_VERSION: u32 = 1;

const IMPORT_NOTE: &str = "Rejected or interrupted exports remain unresolved until corrected or restored under the same filename; missing ledgers are rebuilt by replaying retained exports.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Complete,
    Pending,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexRow {
    pub sha256: String,
    pub status: FileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_lines: Option<u64>,
    #[serde(flatten, skip_serializing)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

impl IndexRow {
    fn plain(sha256: String, status: FileStatus) -> Self {
        Self {
            sha256,
            status,
            offset: None,
            prefix_sha256: None,
            applied_lines: None,
            _extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestIndex {
    pub version: u32,
    pub cursor: String,
    pub files: BTreeMap<String, IndexRow>,
    #[serde(flatten, skip_serializing)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct InboxStatus {
    pub pending_files: usize,
    pub rejected_files: usize,
    pub unresolved_files: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ImportReport {
    pub applied: usize,
    pub duplicates: usize,
    pub rejected_files: usize,
    pub pending_files: usize,
    pub note: &'static str,
}

enum Inspected {
    Complete(String),
    Pending,
    Rejected,
}

pub fn ingest_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("outcome-ingest.lock")
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\0')
        && Path::new(name).file_name().and_then(|s| s.to_str()) == Some(name)
}

pub fn load_index(state_dir: &Path) -> Result<IngestIndex, TaskError> {
    let raw = match read_private_bounded(
        &state_dir.join("outcome-ingest-index.json"),
        MAX_INDEX_BYTES,
    ) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => {
            return Ok(IngestIndex {
                version: INDEX_VERSION,
                cursor: String::new(),
                files: BTreeMap::new(),
                _extra: BTreeMap::new(),
            });
        }
        Err(_) => {
            return Err(TaskError::Ingest(
                "outcome import index must be a private regular file",
            ))
        }
    };
    let mut idx: IngestIndex = serde_json::from_slice(&raw)
        .map_err(|_| TaskError::Ingest("outcome import index is malformed"))?;
    if idx.version != INDEX_VERSION {
        return Err(TaskError::Ingest("outcome import index is malformed"));
    }
    for (name, row) in &mut idx.files {
        if !is_plain_name(name) || !is_hex64(&row.sha256) {
            return Err(TaskError::Ingest("outcome import index is malformed"));
        }
        let cp_ok = row.offset.is_some_and(|o| o > 0)
            && row.prefix_sha256.as_deref().is_some_and(is_hex64)
            && row.applied_lines.is_some();
        if !cp_ok {
            row.offset = None;
            row.prefix_sha256 = None;
            row.applied_lines = None;
        }
    }
    Ok(idx)
}

pub fn current_files(inbox: &Path) -> Result<Vec<(String, PathBuf)>, TaskError> {
    match check_dir(inbox, false, false) {
        Ok(()) => {}
        Err(PrivateFileError::NotFound) => return Ok(Vec::new()),
        Err(_) => return Err(TaskError::Ingest("outcome inbox must be a real directory")),
    }
    let mut files = Vec::new();
    for entry in
        fs::read_dir(inbox).map_err(|_| TaskError::Ingest("outcome inbox cannot be read"))?
    {
        let path = entry
            .map_err(|_| TaskError::Ingest("outcome inbox cannot be read"))?
            .path();
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
        {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or(TaskError::Ingest("invalid filename in outcome inbox"))?;
            files.push((name.to_string(), path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// Split bytes on `\r\n`, `\n`, `\r` identically to Python `bytes.splitlines()`.
fn split_lines(bytes: &[u8]) -> Vec<(&[u8], usize, bool)> {
    let (mut out, mut start, mut i) = (Vec::new(), 0usize, 0usize);
    while i < bytes.len() {
        match bytes.get(i).copied() {
            Some(b'\n') => {
                out.push((bytes.get(start..i).unwrap_or(&[]), i + 1, true));
                i += 1;
                start = i;
            }
            Some(b'\r') => {
                let slice = bytes.get(start..i).unwrap_or(&[]);
                let crlf = bytes.get(i + 1) == Some(&b'\n');
                i += if crlf { 2 } else { 1 };
                out.push((slice, i, crlf));
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        out.push((bytes.get(start..).unwrap_or(&[]), bytes.len(), false));
    }
    out
}

struct ParsedChunk {
    events: Vec<Value>,
    incomplete: bool,
    lf_end: usize,
    lf_events: u64,
}

fn parse_chunk(chunk: &[u8]) -> Result<ParsedChunk, TaskError> {
    let mut lines = split_lines(chunk);
    let mut incomplete = false;
    if !chunk.is_empty() && !chunk.ends_with(b"\n") {
        if let Some((last, _, _)) = lines.last().copied() {
            if serde_json::from_slice::<Value>(last).is_err() {
                incomplete = true;
                lines.pop();
            }
        }
    }
    let (mut events, mut lf_end, mut lf_events) = (Vec::new(), 0usize, 0u64);
    for (slice, end_pos, ended_lf) in lines {
        if !slice.trim_ascii().is_empty() {
            let v: Value = serde_json::from_slice(slice)
                .map_err(|_| TaskError::Ingest("malformed complete event line"))?;
            events.push(v);
            if ended_lf {
                lf_events += 1;
            }
        }
        if ended_lf {
            lf_end = end_pos;
        }
    }
    Ok(ParsedChunk {
        events,
        incomplete,
        lf_end,
        lf_events,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LedgerCheck {
    Valid,
    Missing,
    Invalid,
}

pub(crate) fn unresolved_unlocked(
    state_dir: &Path,
    index: &IngestIndex,
    files: &[(String, PathBuf)],
    ledger_check: Option<LedgerCheck>,
) -> (usize, usize) {
    count_unresolved(state_dir, index, files, None, ledger_check)
}

fn count_unresolved(
    state_dir: &Path,
    index: &IngestIndex,
    files: &[(String, PathBuf)],
    inspected: Option<&HashMap<String, Inspected>>,
    ledger_check: Option<LedgerCheck>,
) -> (usize, usize) {
    if files.len() > MAX_STATUS_FILES {
        return (1, 0);
    }
    let mut total_size = 0u64;
    for (_, path) in files {
        if let Ok(meta) = fs::symlink_metadata(path) {
            total_size = total_size.saturating_add(meta.len());
            if total_size > MAX_STATUS_BYTES {
                return (1, 0);
            }
        }
    }
    let present: HashSet<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    let (mut pending, mut rejected) = (0usize, 0usize);

    for (name, path) in files {
        let Some(prev) = index.files.get(name) else {
            pending += 1;
            continue;
        };
        let digest = match inspected.and_then(|m| m.get(name)) {
            Some(Inspected::Rejected) => {
                rejected += 1;
                continue;
            }
            Some(Inspected::Pending) => {
                pending += 1;
                continue;
            }
            Some(Inspected::Complete(d)) => d.clone(),
            None => {
                let Ok(raw) = read_bounded(path, MAX_BYTES, ReadMode::Regular) else {
                    rejected += 1;
                    continue;
                };
                if parse_chunk(&raw).is_err() {
                    rejected += 1;
                    continue;
                }
                sha256_hex(&raw)
            }
        };
        if digest != prev.sha256 || prev.status == FileStatus::Pending {
            pending += 1;
        } else if prev.status == FileStatus::Rejected {
            rejected += 1;
        }
    }
    for (name, row) in &index.files {
        if !present.contains(name.as_str())
            && matches!(row.status, FileStatus::Pending | FileStatus::Rejected)
        {
            rejected += 1;
        }
    }
    if index
        .files
        .values()
        .any(|r| r.status == FileStatus::Complete)
    {
        match ledger_check {
            Some(LedgerCheck::Valid) => {}
            Some(LedgerCheck::Missing) => pending += 1,
            Some(LedgerCheck::Invalid) => rejected += 1,
            None => {
                let lp = state_dir.join("outcome-ledger.json");
                match fs::symlink_metadata(&lp) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => pending += 1,
                    Err(_) => rejected += 1,
                    Ok(_) if ledger::load_shared(&lp).is_err() => rejected += 1,
                    Ok(_) => {}
                }
            }
        }
    }
    (pending, rejected)
}

pub fn status(state_dir: &Path) -> Result<InboxStatus, TaskError> {
    let _guard = lock_file(&ingest_lock_path(state_dir), LockMode::Shared)?;
    let index = load_index(state_dir)?;
    let files = current_files(&state_dir.join("outcome-events"))?;
    let (pending, rejected) = count_unresolved(state_dir, &index, &files, None, None);
    Ok(InboxStatus {
        pending_files: pending,
        rejected_files: rejected,
        unresolved_files: pending + rejected,
    })
}

pub fn ingest(state_dir: &Path) -> Result<ImportReport, TaskError> {
    ensure_dir(state_dir)?;
    let _guard = lock_file(&ingest_lock_path(state_dir), LockMode::Exclusive)?;
    let mut index = load_index(state_dir)?;
    let files = current_files(&state_dir.join("outcome-events"))?;
    let lp = state_dir.join("outcome-ledger.json");
    let ledger_exists =
        !matches!(fs::symlink_metadata(&lp), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !ledger_exists {
        for row in index.files.values_mut() {
            if row.status == FileStatus::Complete {
                row.status = FileStatus::Pending;
            }
            row.offset = None;
            row.prefix_sha256 = None;
            row.applied_lines = None;
        }
    }

    let order: Vec<&(String, PathBuf)> = files
        .iter()
        .filter(|(n, _)| n.as_str() > index.cursor.as_str())
        .chain(
            files
                .iter()
                .filter(|(n, _)| n.as_str() <= index.cursor.as_str()),
        )
        .collect();

    let (mut applied, mut duplicates) = (0usize, 0usize);
    let mut inspected: HashMap<String, Inspected> = HashMap::new();

    for (name, path) in order.into_iter().take(MAX_FILES) {
        let prior = index.files.get(name).cloned();
        match process_file(&lp, ledger_exists, path, prior.as_ref()) {
            Ok((a, d, row_opt, state)) => {
                applied += a;
                duplicates += d;
                if let Some(row) = row_opt {
                    index.files.insert(name.clone(), row);
                }
                inspected.insert(name.clone(), state);
            }
            Err(_) => {
                let digest = sha256_hex(format!("rejected:{name}").as_bytes());
                index
                    .files
                    .insert(name.clone(), IndexRow::plain(digest, FileStatus::Rejected));
                inspected.insert(name.clone(), Inspected::Rejected);
            }
        }
        index.cursor = name.clone();
    }

    let idx_val = serde_json::to_value(&index).map_err(|_| TaskError::InvalidJson)?;
    write_atomic(
        &state_dir.join("outcome-ingest-index.json"),
        &py_json_bytes(&idx_val, true)?,
    )?;
    let (pending_files, rejected_files) =
        count_unresolved(state_dir, &index, &files, Some(&inspected), None);
    Ok(ImportReport {
        applied,
        duplicates,
        rejected_files,
        pending_files,
        note: IMPORT_NOTE,
    })
}

fn process_file(
    lp: &Path,
    ledger_exists: bool,
    path: &Path,
    prior: Option<&IndexRow>,
) -> Result<(usize, usize, Option<IndexRow>, Inspected), TaskError> {
    let raw = read_bounded(path, MAX_BYTES, ReadMode::Regular)?;
    if raw.is_empty() {
        return Err(TaskError::Ingest("empty event export"));
    }

    let checkpoint = prior.and_then(|p| {
        if !ledger_exists || p.status == FileStatus::Rejected {
            return None;
        }
        let off = usize::try_from(p.offset?).ok()?;
        let psha = p.prefix_sha256.as_deref()?;
        let plines = p.applied_lines?;
        (off > 0 && off <= raw.len() && raw.get(off - 1) == Some(&b'\n'))
            .then_some((off, psha, plines))
    });

    if let Some((off, expected_psha, prev_lines)) = checkpoint {
        let mut h = Sha256::new();
        h.update(raw.get(..off).unwrap_or(&[]));
        let actual_psha = format!("{:x}", h.clone().finalize());
        let tail = raw.get(off..).unwrap_or(&[]);
        let mut full_h = h.clone();
        full_h.update(tail);
        let full_digest = format!("{:x}", full_h.finalize());

        if prior.is_some_and(|p| p.status == FileStatus::Complete && p.sha256 == full_digest) {
            return Ok((0, 1, None, Inspected::Complete(full_digest)));
        }
        if actual_psha == expected_psha {
            let parsed = parse_chunk(tail)?;
            let (a, d) = if parsed.events.is_empty() {
                let _ = ledger::load_shared(lp)?;
                (0, 0)
            } else {
                let c = ledger::ingest(lp, &parsed.events)?;
                (c.applied, c.duplicates)
            };
            let new_off = off + parsed.lf_end;
            let new_psha = if parsed.lf_end > 0 {
                h.update(tail.get(..parsed.lf_end).unwrap_or(&[]));
                format!("{:x}", h.finalize())
            } else {
                actual_psha
            };
            let status = if parsed.incomplete {
                FileStatus::Pending
            } else {
                FileStatus::Complete
            };
            let state = if parsed.incomplete {
                Inspected::Pending
            } else {
                Inspected::Complete(full_digest.clone())
            };
            let dup = d.saturating_add(usize::try_from(prev_lines).unwrap_or(usize::MAX));
            return Ok((
                a,
                dup,
                Some(IndexRow {
                    sha256: full_digest,
                    status,
                    offset: Some(new_off as u64),
                    prefix_sha256: Some(new_psha),
                    applied_lines: Some(prev_lines.saturating_add(parsed.lf_events)),
                    _extra: BTreeMap::new(),
                }),
                state,
            ));
        }
    }

    let full_digest = sha256_hex(&raw);
    let parsed = parse_chunk(&raw)?;
    let (off, psha, plines) = if parsed.lf_end > 0 {
        (
            Some(parsed.lf_end as u64),
            Some(sha256_hex(raw.get(..parsed.lf_end).unwrap_or(&[]))),
            Some(parsed.lf_events),
        )
    } else {
        (None, None, None)
    };
    if prior.is_some_and(|p| {
        ledger_exists && p.status == FileStatus::Complete && p.sha256 == full_digest
    }) {
        let upgraded = off.map(|_| IndexRow {
            sha256: full_digest.clone(),
            status: FileStatus::Complete,
            offset: off,
            prefix_sha256: psha,
            applied_lines: plines,
            _extra: BTreeMap::new(),
        });
        return Ok((0, 1, upgraded, Inspected::Complete(full_digest)));
    }
    let c = ledger::ingest(lp, &parsed.events)?;
    let status = if parsed.incomplete {
        FileStatus::Pending
    } else {
        FileStatus::Complete
    };
    let state = if parsed.incomplete {
        Inspected::Pending
    } else {
        Inspected::Complete(full_digest.clone())
    };
    Ok((
        c.applied,
        c.duplicates,
        Some(IndexRow {
            sha256: full_digest,
            status,
            offset: off,
            prefix_sha256: psha,
            applied_lines: plines,
            _extra: BTreeMap::new(),
        }),
        state,
    ))
}

pub fn attach(document: &mut Value, state_dir: &Path, now: DateTime<Utc>) {
    let present = !matches!(
        fs::symlink_metadata(state_dir.join("outcome-ledger.json")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    let native = present
        .then(|| outcomes::summarize(state_dir, now))
        .flatten();
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return;
    };
    for row in providers {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let pid = obj.get("provider").and_then(Value::as_str).unwrap_or("");
        let val = if !present {
            json!({
                "available": false,
                "coverage": { "complete": false },
                "note": "No validated-task source connected for this subscription.",
            })
        } else {
            native
                .as_ref()
                .and_then(|m| m.get(pid))
                .cloned()
                .unwrap_or_else(|| {
                    json!({
                        "available": false,
                        "coverage": { "complete": false },
                        "note": "Outcome evidence unavailable or invalid; not ranked.",
                    })
                })
        };
        obj.insert("outcomes".to_string(), val);
    }
}

pub fn attach_import(document: &mut Value, state_dir: &Path, now: DateTime<Utc>) {
    let val = ingest(state_dir)
        .ok()
        .and_then(|r| serde_json::to_value(r).ok())
        .unwrap_or_else(|| json!({ "rejected_files": 1 }));
    if let Some(obj) = document.as_object_mut() {
        obj.insert("outcome_import".to_string(), val);
    }
    attach(document, state_dir, now);
}
