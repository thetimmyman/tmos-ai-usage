//! Observed task activity, computed from a single private schema-v3 snapshot.
//! This path never ingests an event or supplies certified comparison evidence.
use crate::private_file::{self, LockMode, ReadMode};
use crate::schema::{is_hex64, iso, parse_utc_aware, sha256_hex};
use crate::tasks::ledger::MAX_LEDGER_BYTES;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

const MAX_EVIDENCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;

const PROVIDERS: [&str; 6] = [
    "claude-code",
    "codex",
    "clinepass",
    "command-code",
    "opencode-go",
    "antigravity",
];

#[derive(Deserialize)]
struct Ledger {
    schema_version: u32,
    tasks: BTreeMap<String, Task>,
    events: BTreeMap<String, String>,
    // Flatten keeps unknown fields compatible while requiring a JSON map.
    // Default derived structs also accept positional arrays.
    #[serde(flatten)]
    _other: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
enum Status {
    Pending,
    Validated,
    Failed,
    Abandoned,
}

impl TryFrom<String> for Status {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        match name.as_str() {
            "pending" => Ok(Self::Pending),
            "validated" => Ok(Self::Validated),
            "failed" => Ok(Self::Failed),
            "abandoned" => Ok(Self::Abandoned),
            _ => Err("unknown task status"),
        }
    }
}

fn parse_aware_dt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
    let raw = String::deserialize(d)?;
    parse_utc_aware(&raw).ok_or_else(|| serde::de::Error::custom("invalid timestamp"))
}

#[derive(Deserialize)]
struct Task {
    provider: String,
    cohort: String,
    #[serde(deserialize_with = "parse_aware_dt")]
    started_at: DateTime<Utc>,
    #[serde(deserialize_with = "parse_aware_dt")]
    last_event_at: DateTime<Utc>,
    status: Status,
    turns: u64,
    errors: u64,
    reopened_count: u64,
    validation_evidence: Vec<String>,
    // A missing timestamp is valid. A present one, including on a reopened
    // task, must parse as an offset-aware instant.
    #[serde(default, rename = "finalized_at", deserialize_with = "finalized")]
    _finalized: (),
    #[serde(flatten)]
    _other: BTreeMap<String, serde::de::IgnoredAny>,
}

fn finalized<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    parse_aware_dt(d).map(|_| ())
}

#[derive(Deserialize)]
struct Receipt {
    schema_version: u32,
    task_id: String,
    model_run_id: String,
    reviewer: String,
    blocking_checks_passed: bool,
    semantic_acceptance: bool,
    verification_sha256: String,
    attestation_sha256: String,
    #[serde(rename = "accepted_at", deserialize_with = "parse_aware_dt")]
    _accepted: DateTime<Utc>,
    #[serde(flatten)]
    _other: BTreeMap<String, serde::de::IgnoredAny>,
}

fn check_receipt(dir: &Path, key: &str, digest: &str) -> Option<()> {
    if !is_hex64(digest) || !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let data =
        private_file::read_private_bounded(&dir.join(format!("{digest}.bin")), MAX_EVIDENCE_BYTES)
            .ok()?;
    if sha256_hex(&data) != digest {
        return None;
    }
    let receipt: Receipt = serde_json::from_slice(&data).ok()?;
    (receipt.schema_version == 1
        && sha256_hex(receipt.task_id.as_bytes()) == key
        && !receipt.model_run_id.is_empty()
        && !receipt.reviewer.trim().is_empty()
        && receipt.blocking_checks_passed
        && receipt.semantic_acceptance
        && is_hex64(&receipt.verification_sha256)
        && is_hex64(&receipt.attestation_sha256))
    .then_some(())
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
    fn add(&mut self, t: &Task) -> Option<()> {
        self.tasks += 1;
        match t.status {
            Status::Pending => self.pending += 1,
            Status::Validated => self.validated += 1,
            Status::Failed => self.failed += 1,
            Status::Abandoned => self.abandoned += 1,
        }
        self.reworked += u64::from(t.reopened_count > 0);
        self.turns = self.turns.checked_add(t.turns)?;
        self.errors = self.errors.checked_add(t.errors)?;
        Some(())
    }
}

#[derive(Default)]
struct Observed {
    later_state: bool,
    counts: Counts,
    cohorts: BTreeMap<String, Counts>,
}

/// The scheduled importer holds the ingest lock and has just published its
/// index. Only take the shortcut if every file is accounted for. Otherwise
/// let the importer classify missing, pending, rejected and interrupted files.
pub fn stable_inbox(directory: &Path, now: DateTime<Utc>) -> Option<()> {
    const MAX_FILES: usize = 1_000;
    const MAX_FILE: u64 = 10 * 1024 * 1024;
    const MAX_TOTAL: u64 = 100 * 1024 * 1024;
    let index: Value = serde_json::from_slice(
        &private_file::read_private_bounded(
            &directory.join("outcome-ingest-index.json"),
            MAX_INDEX_BYTES,
        )
        .ok()?,
    )
    .ok()?;
    if index["version"] != 1 || !index["cursor"].is_string() {
        return None;
    }
    let rows = index["files"].as_object()?;
    if rows.is_empty() || rows.len() > MAX_FILES {
        return None;
    }
    let inbox = directory.join("outcome-events");
    private_file::check_dir(&inbox, false, false).ok()?;
    let mut remaining = MAX_TOTAL;
    let mut seen = 0;
    for entry in inbox.read_dir().ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            continue;
        }
        let name = path.file_name()?.to_str()?;
        seen += 1;
        if seen > rows.len() {
            return None;
        }
        let row = rows.get(name)?;
        if row["status"] != "complete" || !entry.file_type().ok()?.is_file() {
            return None;
        }
        let limit = remaining.min(MAX_FILE);
        let bytes = private_file::read_bounded(&path, limit as usize, ReadMode::Regular).ok()?;
        let read = bytes.len() as u64;
        if read == 0 || read > limit {
            return None;
        }
        remaining -= read;
        if row["sha256"].as_str()? != sha256_hex(&bytes) {
            return None;
        }
        for line in bytes.split(|c| matches!(c, b'\r' | b'\n')) {
            if !line.trim_ascii().is_empty() {
                serde_json::from_slice::<Value>(line).ok()?;
            }
        }
    }
    if seen != rows.len() {
        return None;
    }
    // Missing or invalid ledger evidence must still block publication.
    summarize(directory, now).map(|_| ())
}

/// Return only counts and cohort names. A bad snapshot invalidates all rows,
/// but a historical request affects only the providers whose tasks changed.
pub fn summarize(directory: &Path, end: DateTime<Utc>) -> Option<Value> {
    let start = end.checked_sub_signed(Duration::days(30))?;
    let _lock = private_file::lock_file(
        &directory.join("outcome-ledger.json.lock"),
        LockMode::Shared,
    )
    .ok()?;
    let ledger: Ledger = serde_json::from_slice(
        &private_file::read_private_bounded(
            &directory.join("outcome-ledger.json"),
            MAX_LEDGER_BYTES,
        )
        .ok()?,
    )
    .ok()?;
    if ledger.schema_version != 3
        || ledger
            .events
            .iter()
            .any(|(k, v)| !is_hex64(k) || !is_hex64(v))
    {
        return None;
    }
    let evidence = directory.join("outcome-ledger.json.evidence");
    let mut owners = HashMap::new();
    let mut providers: BTreeMap<_, _> = PROVIDERS
        .into_iter()
        .map(|p| (p, Observed::default()))
        .collect();
    for (key, t) in &ledger.tasks {
        let row = providers.get_mut(t.provider.as_str())?;
        if !is_hex64(key)
            || t.last_event_at < t.started_at
            || (matches!(t.status, Status::Validated) && t.validation_evidence.is_empty())
        {
            return None;
        }
        // Check every receipt, including out-of-window and reopened tasks.
        // Its task_id binds each digest to one owner. Never reuse a digest
        // for another task, even when their providers differ.
        for digest in &t.validation_evidence {
            match owners.insert(digest, key) {
                None => check_receipt(&evidence, key, digest)?,
                Some(owner) if owner == key => (),
                Some(_) => return None,
            }
        }
        if (start..end).contains(&t.started_at) {
            row.later_state |= t.last_event_at > end;
            row.counts.add(t)?;
            row.cohorts.entry(t.cohort.clone()).or_default().add(t)?;
        }
    }
    let interval = json!({"start":iso(start),"end":iso(end),"semantics":"half-open"});
    let mut result = json!({});
    for (provider, row) in providers {
        if !row.later_state {
            result[provider] = json!({"provider":provider,"interval":interval,
                "coverage":{"kind":"observed ledger events","complete":false},
                "available":row.counts.tasks>0,"counts":row.counts,"by_cohort":row.cohorts});
        }
    }
    Some(result)
}
