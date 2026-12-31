//! Private schema-v3 task outcome ledger.
//! Request success is never a validation signal; validation requires retained
//! task-bound semantic acceptance evidence verified by SHA-256.
use crate::private_file::{
    check_dir, ensure_private_dir, lock_file, read_bounded, read_private_bounded, write_atomic,
    LockMode, PrivateFileError, ReadMode,
};
use crate::tasks::format::{
    format_utc_z, is_atom, is_hex64, is_supported_provider, parse_utc, parse_utc_field,
    py_json_bytes, py_json_dumps, sha256_hex,
};
use crate::tasks::TaskError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u32 = 3;
/// Event ids are never dropped, so the ledger only grows. The collector reads it with the same limit.
pub const MAX_LEDGER_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_EVIDENCE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_EVENTS_FILE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Pending,
    Validated,
    Failed,
    Abandoned,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Validated => "validated",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
        }
    }
}

fn reject_null_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub provider: String,
    pub cohort: String,
    pub started_at: String,
    pub status: TaskStatus,
    pub turns: u64,
    pub errors: u64,
    pub reopened_count: u64,
    pub validation_evidence: Vec<String>,
    pub last_event_at: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "reject_null_string"
    )]
    pub finalized_at: Option<String>,
    // Flatten forces JSON object (rejecting positional arrays) while keeping extra fields readable.
    #[serde(flatten, skip_serializing)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ledger {
    pub schema_version: u32,
    pub tasks: BTreeMap<String, TaskRecord>,
    pub events: BTreeMap<String, String>,
    #[serde(flatten, skip_serializing)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

impl Ledger {
    pub fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            tasks: BTreeMap::new(),
            events: BTreeMap::new(),
            _extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IngestCounts {
    pub applied: usize,
    pub duplicates: usize,
}

#[derive(Deserialize)]
struct AttestationReceipt {
    schema_version: u32,
    task_id: String,
    model_run_id: String,
    reviewer: String,
    blocking_checks_passed: bool,
    semantic_acceptance: bool,
    verification_sha256: String,
    attestation_sha256: String,
    accepted_at: String,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RawEvent {
    TaskRegistered {
        event_id: String,
        task_id: String,
        provider: String,
        cohort: String,
        started_at: String,
    },
    TurnsRecorded {
        event_id: String,
        task_id: String,
        turns: u64,
        errors: u64,
        occurred_at: String,
    },
    TaskFinalized {
        event_id: String,
        task_id: String,
        status: String,
        occurred_at: String,
        #[serde(default)]
        evidence_path: Option<Value>,
        #[serde(default)]
        evidence_sha256: Option<Value>,
    },
    TaskReopened {
        event_id: String,
        task_id: String,
        occurred_at: String,
    },
}

enum EventPayload {
    Registered {
        provider: String,
        cohort: String,
        started_at: String,
    },
    Turns {
        turns: u64,
        errors: u64,
        occurred_at: String,
    },
    Finalized {
        status: TaskStatus,
        occurred_at: String,
        evidence_path: Option<String>,
        evidence_sha256: Option<String>,
    },
    Reopened {
        occurred_at: String,
    },
}

struct NormalizedEvent {
    event_id: String,
    task_id: String,
    payload: EventPayload,
    canonical_digest: String,
}

#[derive(Default, Serialize)]
struct Counts {
    tasks: u64,
    pending: u64,
    validated: u64,
    failed: u64,
    abandoned: u64,
    reworked: u64,
    turns: u64,
    errors: u64,
}

impl Counts {
    fn add(&mut self, t: &TaskRecord) -> Result<(), TaskError> {
        self.tasks += 1;
        match t.status {
            TaskStatus::Pending => self.pending += 1,
            TaskStatus::Validated => self.validated += 1,
            TaskStatus::Failed => self.failed += 1,
            TaskStatus::Abandoned => self.abandoned += 1,
        }
        self.reworked += u64::from(t.reopened_count > 0);
        self.turns = self
            .turns
            .checked_add(t.turns)
            .ok_or(TaskError::Ledger("turn counter overflow"))?;
        self.errors = self
            .errors
            .checked_add(t.errors)
            .ok_or(TaskError::Ledger("error counter overflow"))?;
        Ok(())
    }
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

pub fn lock_path(ledger_path: &Path) -> PathBuf {
    suffixed_path(ledger_path, ".lock")
}

pub fn evidence_dir(ledger_path: &Path) -> PathBuf {
    suffixed_path(ledger_path, ".evidence")
}

fn normalize_event(raw: &Value) -> Result<NormalizedEvent, TaskError> {
    let parsed: RawEvent = serde_json::from_value(raw.clone())
        .map_err(|_| TaskError::Ledger("invalid or unsupported event"))?;
    let (event_id, task_id, canonical, payload) = match parsed {
        RawEvent::TaskRegistered {
            event_id,
            task_id,
            provider,
            cohort,
            started_at,
        } => {
            if !is_atom(&provider) || !is_supported_provider(&provider) || !is_atom(&cohort) {
                return Err(TaskError::Ledger("unsupported provider or cohort"));
            }
            let ts = format_utc_z(parse_utc_field("started_at", &started_at)?);
            let c = json!({
                "type": "task_registered", "event_id": event_id, "task_id": task_id,
                "provider": provider, "cohort": cohort, "started_at": ts,
            });
            (
                event_id,
                task_id,
                c,
                EventPayload::Registered {
                    provider,
                    cohort,
                    started_at: ts,
                },
            )
        }
        RawEvent::TurnsRecorded {
            event_id,
            task_id,
            turns,
            errors,
            occurred_at,
        } => {
            let ts = format_utc_z(parse_utc_field("occurred_at", &occurred_at)?);
            let c = json!({
                "type": "turns_recorded", "event_id": event_id, "task_id": task_id,
                "turns": turns, "errors": errors, "occurred_at": ts,
            });
            (
                event_id,
                task_id,
                c,
                EventPayload::Turns {
                    turns,
                    errors,
                    occurred_at: ts,
                },
            )
        }
        RawEvent::TaskFinalized {
            event_id,
            task_id,
            status,
            occurred_at,
            evidence_path,
            evidence_sha256,
        } => {
            let st = match status.as_str() {
                "validated" => TaskStatus::Validated,
                "failed" => TaskStatus::Failed,
                "abandoned" => TaskStatus::Abandoned,
                _ => return Err(TaskError::Ledger("invalid final status")),
            };
            let ts = format_utc_z(parse_utc_field("occurred_at", &occurred_at)?);
            let (ep, es, c) = if st == TaskStatus::Validated {
                let p = evidence_path
                    .as_ref()
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(TaskError::Ledger(
                        "validated status requires an evidence path and SHA-256",
                    ))?
                    .to_string();
                let d = evidence_sha256
                    .as_ref()
                    .and_then(Value::as_str)
                    .filter(|s| is_hex64(s))
                    .ok_or(TaskError::Ledger(
                        "validated status requires an evidence path and SHA-256",
                    ))?
                    .to_string();
                let val = json!({
                    "type": "task_finalized", "event_id": event_id, "task_id": task_id,
                    "status": status, "occurred_at": ts,
                    "evidence_path": p, "evidence_sha256": d,
                });
                (Some(p), Some(d), val)
            } else {
                let val = json!({
                    "type": "task_finalized", "event_id": event_id, "task_id": task_id,
                    "status": status, "occurred_at": ts,
                });
                (None, None, val)
            };
            (
                event_id,
                task_id,
                c,
                EventPayload::Finalized {
                    status: st,
                    occurred_at: ts,
                    evidence_path: ep,
                    evidence_sha256: es,
                },
            )
        }
        RawEvent::TaskReopened {
            event_id,
            task_id,
            occurred_at,
        } => {
            let ts = format_utc_z(parse_utc_field("occurred_at", &occurred_at)?);
            let c = json!({
                "type": "task_reopened", "event_id": event_id, "task_id": task_id,
                "occurred_at": ts,
            });
            (
                event_id,
                task_id,
                c,
                EventPayload::Reopened { occurred_at: ts },
            )
        }
    };
    if !is_atom(&event_id) {
        return Err(TaskError::Ledger("invalid event_id"));
    }
    if !is_atom(&task_id) {
        return Err(TaskError::Ledger("invalid task_id"));
    }
    let canonical_digest = sha256_hex(py_json_dumps(&canonical)?.as_bytes());
    Ok(NormalizedEvent {
        event_id,
        task_id,
        payload,
        canonical_digest,
    })
}

fn verify_attestation(
    data: &[u8],
    expected_task_key: &str,
    exact_task_id: Option<&str>,
    max_occurred_at: Option<&str>,
) -> Result<(), TaskError> {
    if data.is_empty() {
        return Err(TaskError::Ledger("validation evidence cannot be empty"));
    }
    let r: AttestationReceipt = serde_json::from_slice(data)
        .map_err(|_| TaskError::Ledger("validation evidence is malformed JSON"))?;
    let id_ok = match exact_task_id {
        Some(tid) => r.task_id == tid,
        None => sha256_hex(r.task_id.as_bytes()) == expected_task_key,
    };
    if r.schema_version != 1
        || !id_ok
        || r.model_run_id.is_empty()
        || r.reviewer.trim().is_empty()
        || !r.blocking_checks_passed
        || !r.semantic_acceptance
        || !is_hex64(&r.verification_sha256)
        || !is_hex64(&r.attestation_sha256)
    {
        return Err(TaskError::Ledger(
            "validation attestation is malformed or mismatched",
        ));
    }
    let accepted = parse_utc_field("attestation accepted_at", &r.accepted_at)?;
    if let Some(final_at) = max_occurred_at {
        if accepted > parse_utc(final_at)? {
            return Err(TaskError::Ledger(
                "validation attestation postdates task finalization",
            ));
        }
    }
    Ok(())
}

fn verify_retained(ledger_path: &Path, task_key: &str, digest: &str) -> Result<(), TaskError> {
    let dir = evidence_dir(ledger_path);
    check_dir(&dir, false, false).map_err(|_| TaskError::Ledger("invalid evidence directory"))?;
    let data = read_private_bounded(&dir.join(format!("{digest}.bin")), MAX_EVIDENCE_BYTES)
        .map_err(|_| TaskError::Ledger("retained validation evidence is missing or unsafe"))?;
    if sha256_hex(&data) != digest {
        return Err(TaskError::Ledger("retained validation evidence changed"));
    }
    verify_attestation(&data, task_key, None, None)
}

fn read_incoming_evidence(
    ledger_path: &Path,
    task_id: &str,
    occurred_at: &str,
    evidence_path: &str,
    digest: &str,
) -> Result<Vec<u8>, TaskError> {
    let retained = evidence_dir(ledger_path).join(format!("{digest}.bin"));
    let data = match read_private_bounded(&retained, MAX_EVIDENCE_BYTES) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => read_bounded(
            Path::new(evidence_path),
            MAX_EVIDENCE_BYTES,
            ReadMode::Regular,
        )
        .map_err(|_| TaskError::Ledger("validation evidence cannot be read"))?,
        Err(_) => {
            return Err(TaskError::Ledger(
                "retained validation evidence must be private (mode 0600)",
            ));
        }
    };
    if sha256_hex(&data) != digest {
        return Err(TaskError::Ledger("validation evidence SHA-256 mismatch"));
    }
    verify_attestation(
        &data,
        &sha256_hex(task_id.as_bytes()),
        Some(task_id),
        Some(occurred_at),
    )?;
    Ok(data)
}

fn store_evidence(ledger_path: &Path, digest: &str, data: &[u8]) -> Result<(), TaskError> {
    let dir = evidence_dir(ledger_path);
    ensure_private_dir(&dir).map_err(|_| TaskError::Ledger("evidence directory is unsafe"))?;
    let dest = dir.join(format!("{digest}.bin"));
    match fs::symlink_metadata(&dest) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(TaskError::Ledger("retained evidence must not be a symlink"));
        }
        Ok(_) => {
            let existing = read_private_bounded(&dest, MAX_EVIDENCE_BYTES)
                .map_err(|_| TaskError::Ledger("retained evidence is unreadable or unsafe"))?;
            if existing != data {
                return Err(TaskError::Ledger(
                    "retained evidence digest collision or tampering",
                ));
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(TaskError::Ledger("failed to inspect retained evidence")),
    }
    write_atomic(&dest, data).map_err(|_| TaskError::Ledger("failed to store retained evidence"))
}

pub fn load_unlocked(ledger_path: &Path) -> Result<(Ledger, Option<Vec<u8>>), TaskError> {
    let raw = match read_private_bounded(ledger_path, MAX_LEDGER_BYTES) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => return Ok((Ledger::empty(), None)),
        Err(PrivateFileError::TooLarge) => {
            return Err(TaskError::Ledger("ledger file is larger than 256 MiB"));
        }
        Err(_) => {
            return Err(TaskError::Ledger(
                "ledger file must be a private regular file (mode 0600)",
            ));
        }
    };
    let ledger: Ledger = serde_json::from_slice(&raw)
        .map_err(|_| TaskError::Ledger("unsupported or malformed ledger"))?;
    if ledger.schema_version != SCHEMA_VERSION
        || ledger
            .events
            .iter()
            .any(|(k, v)| !is_hex64(k) || !is_hex64(v))
    {
        return Err(TaskError::Ledger("unsupported or malformed ledger"));
    }
    let mut owners: HashMap<&str, &str> = HashMap::new();
    for (key, t) in &ledger.tasks {
        if !is_hex64(key)
            || !is_supported_provider(&t.provider)
            || t.validation_evidence.iter().any(|d| !is_hex64(d))
            || (t.status == TaskStatus::Validated && t.validation_evidence.is_empty())
        {
            return Err(TaskError::Ledger("malformed task record"));
        }
        if parse_utc(&t.last_event_at)? < parse_utc(&t.started_at)? {
            return Err(TaskError::Ledger("malformed task chronology"));
        }
        if let Some(ref fin) = t.finalized_at {
            parse_utc(fin)?;
        }
        for digest in &t.validation_evidence {
            if owners
                .insert(digest.as_str(), key.as_str())
                .is_some_and(|p| p != key.as_str())
            {
                return Err(TaskError::Ledger(
                    "validation evidence is reused across tasks",
                ));
            }
            verify_retained(ledger_path, key, digest)?;
        }
    }
    Ok((ledger, Some(raw)))
}

pub fn load_shared(ledger_path: &Path) -> Result<Ledger, TaskError> {
    let _guard = lock_file(&lock_path(ledger_path), LockMode::Shared)?;
    Ok(load_unlocked(ledger_path)?.0)
}

pub fn read_task(ledger_path: &Path, task_id: &str) -> Result<Option<TaskRecord>, TaskError> {
    Ok(load_shared(ledger_path)?
        .tasks
        .get(&sha256_hex(task_id.as_bytes()))
        .cloned())
}

fn apply_event(ledger: &mut Ledger, event: &NormalizedEvent) -> Result<bool, TaskError> {
    let event_key = sha256_hex(event.event_id.as_bytes());
    if let Some(prior) = ledger.events.get(&event_key) {
        return if prior == &event.canonical_digest {
            Ok(false)
        } else {
            Err(TaskError::Ledger(
                "event_id was reused with different content",
            ))
        };
    }
    let task_key = sha256_hex(event.task_id.as_bytes());
    match &event.payload {
        EventPayload::Registered {
            provider,
            cohort,
            started_at,
        } => {
            if ledger.tasks.contains_key(&task_key) {
                return Err(TaskError::Ledger("task_id is already registered"));
            }
            ledger.tasks.insert(
                task_key,
                TaskRecord {
                    provider: provider.clone(),
                    cohort: cohort.clone(),
                    started_at: started_at.clone(),
                    status: TaskStatus::Pending,
                    turns: 0,
                    errors: 0,
                    reopened_count: 0,
                    validation_evidence: Vec::new(),
                    last_event_at: started_at.clone(),
                    finalized_at: None,
                    _extra: BTreeMap::new(),
                },
            );
        }
        EventPayload::Turns {
            turns,
            errors,
            occurred_at,
        } => {
            let task = checked_existing_task(ledger, &task_key, occurred_at)?;
            if task.status != TaskStatus::Pending {
                return Err(TaskError::Ledger(
                    "reopen a terminal task before recording more turns",
                ));
            }
            task.turns = task
                .turns
                .checked_add(*turns)
                .ok_or(TaskError::Ledger("turn counter overflow"))?;
            task.errors = task
                .errors
                .checked_add(*errors)
                .ok_or(TaskError::Ledger("error counter overflow"))?;
            task.last_event_at = occurred_at.clone();
        }
        EventPayload::Finalized {
            status,
            occurred_at,
            evidence_sha256,
            ..
        } => {
            if *status == TaskStatus::Validated {
                if let Some(digest) = evidence_sha256 {
                    if ledger.tasks.iter().any(|(k, t)| {
                        k != &task_key && t.validation_evidence.iter().any(|d| d == digest)
                    }) {
                        return Err(TaskError::Ledger(
                            "validation evidence cannot validate distinct tasks",
                        ));
                    }
                }
            }
            let task = checked_existing_task(ledger, &task_key, occurred_at)?;
            if task.status != TaskStatus::Pending {
                return Err(TaskError::Ledger("task is already terminal"));
            }
            task.status = *status;
            task.finalized_at = Some(occurred_at.clone());
            if *status == TaskStatus::Validated {
                if let Some(d) = evidence_sha256 {
                    task.validation_evidence.push(d.clone());
                }
            }
            task.last_event_at = occurred_at.clone();
        }
        EventPayload::Reopened { occurred_at } => {
            let task = checked_existing_task(ledger, &task_key, occurred_at)?;
            if task.status == TaskStatus::Pending {
                return Err(TaskError::Ledger("only a terminal task can be reopened"));
            }
            task.status = TaskStatus::Pending;
            task.reopened_count = task
                .reopened_count
                .checked_add(1)
                .ok_or(TaskError::Ledger("reopen counter overflow"))?;
            task.finalized_at = None;
            task.last_event_at = occurred_at.clone();
        }
    }
    ledger
        .events
        .insert(event_key, event.canonical_digest.clone());
    Ok(true)
}

fn checked_existing_task<'a>(
    ledger: &'a mut Ledger,
    task_key: &str,
    occurred_at: &str,
) -> Result<&'a mut TaskRecord, TaskError> {
    let task = ledger
        .tasks
        .get_mut(task_key)
        .ok_or(TaskError::Ledger("task_id has not been registered"))?;
    if parse_utc(occurred_at)? < parse_utc(&task.last_event_at)? {
        return Err(TaskError::Ledger("task event timestamps must be monotonic"));
    }
    Ok(task)
}

pub fn ingest(ledger_path: &Path, events: &[Value]) -> Result<IngestCounts, TaskError> {
    let normalized: Vec<NormalizedEvent> = events
        .iter()
        .map(normalize_event)
        .collect::<Result<_, _>>()?;
    let _guard = lock_file(&lock_path(ledger_path), LockMode::Exclusive)?;
    let (mut candidate, _) = load_unlocked(ledger_path)?;

    let mut evidence: HashMap<&str, (&str, Vec<u8>)> = HashMap::new();
    for ev in &normalized {
        if let EventPayload::Finalized {
            status: TaskStatus::Validated,
            occurred_at,
            evidence_path: Some(p),
            evidence_sha256: Some(d),
        } = &ev.payload
        {
            let bytes = read_incoming_evidence(ledger_path, &ev.task_id, occurred_at, p, d)?;
            evidence.insert(ev.event_id.as_str(), (d.as_str(), bytes));
        }
    }

    let mut applied_ids = Vec::new();
    for ev in &normalized {
        if apply_event(&mut candidate, ev)? {
            applied_ids.push(ev.event_id.as_str());
        }
    }
    if !applied_ids.is_empty() {
        for eid in &applied_ids {
            if let Some((digest, bytes)) = evidence.get(eid) {
                store_evidence(ledger_path, digest, bytes)?;
            }
        }
        let val = serde_json::to_value(&candidate).map_err(|_| TaskError::InvalidJson)?;
        write_atomic(ledger_path, &py_json_bytes(&val, true)?)?;
    }
    Ok(IngestCounts {
        applied: applied_ids.len(),
        duplicates: normalized.len().saturating_sub(applied_ids.len()),
    })
}

pub fn read_events_file(path: &Path) -> Result<Vec<Value>, TaskError> {
    let raw = read_bounded(path, MAX_EVENTS_FILE_BYTES, ReadMode::Regular)
        .map_err(|_| TaskError::Ledger("events file cannot be read"))?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| TaskError::Ledger("events file is not valid UTF-8"))?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            serde_json::from_str(l).map_err(|_| TaskError::InvalidEventLine(i.saturating_add(1)))
        })
        .collect()
}

fn select_interval<'a>(
    ledger: &'a Ledger,
    provider: &str,
    start_dt: DateTime<Utc>,
    end_dt: DateTime<Utc>,
    cohort: Option<&str>,
) -> Result<Vec<&'a TaskRecord>, TaskError> {
    if start_dt >= end_dt {
        return Err(TaskError::Ledger("start must precede end"));
    }
    let mut selected = Vec::new();
    for t in ledger.tasks.values() {
        if t.provider != provider || cohort.is_some_and(|c| t.cohort != c) {
            continue;
        }
        let started = parse_utc(&t.started_at)?;
        if started >= start_dt && started < end_dt {
            if parse_utc(&t.last_event_at)? > end_dt {
                return Err(TaskError::Ledger(
                    "summary end predates current task state; historical state is not retained",
                ));
            }
            selected.push(t);
        }
    }
    Ok(selected)
}

pub fn summarize(
    ledger_path: &Path,
    provider: &str,
    cohort: &str,
    start: &str,
    end: &str,
) -> Result<Value, TaskError> {
    if !is_atom(provider) || !is_supported_provider(provider) || !is_atom(cohort) {
        return Err(TaskError::Ledger("unsupported provider or cohort"));
    }
    let (start_dt, end_dt) = (
        parse_utc_field("start", start)?,
        parse_utc_field("end", end)?,
    );
    let ledger = load_shared(ledger_path)?;
    let mut counts = Counts::default();
    for t in select_interval(&ledger, provider, start_dt, end_dt, Some(cohort))? {
        counts.add(t)?;
    }
    Ok(json!({
        "provider": provider, "cohort": cohort,
        "interval": { "start": format_utc_z(start_dt), "end": format_utc_z(end_dt), "semantics": "half-open" },
        "coverage": { "kind": "observed ledger events", "complete": false },
        "counts": counts,
    }))
}

pub fn summarize_all(
    ledger_path: &Path,
    provider: &str,
    start: &str,
    end: &str,
) -> Result<Value, TaskError> {
    if !is_atom(provider) || !is_supported_provider(provider) {
        return Err(TaskError::Ledger("unsupported provider"));
    }
    let (start_dt, end_dt) = (
        parse_utc_field("start", start)?,
        parse_utc_field("end", end)?,
    );
    let ledger = load_shared(ledger_path)?;
    let mut counts = Counts::default();
    let mut by_cohort: BTreeMap<String, Counts> = BTreeMap::new();
    for t in select_interval(&ledger, provider, start_dt, end_dt, None)? {
        counts.add(t)?;
        by_cohort.entry(t.cohort.clone()).or_default().add(t)?;
    }
    Ok(json!({
        "provider": provider,
        "interval": { "start": format_utc_z(start_dt), "end": format_utc_z(end_dt), "semantics": "half-open" },
        "coverage": { "kind": "observed ledger events", "complete": false },
        "counts": counts,
        "by_cohort": by_cohort,
    }))
}
