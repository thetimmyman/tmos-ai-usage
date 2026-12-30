//! Observed task activity, computed from a single private schema-v3 snapshot.
//! This path never ingests an event or supplies certified comparison evidence.
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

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

#[derive(Deserialize)]
struct Task {
    provider: String,
    cohort: String,
    started_at: DateTime<Utc>,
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
    DateTime::<Utc>::deserialize(d).map(|_| ())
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
    #[serde(rename = "accepted_at")]
    _accepted: DateTime<Utc>,
    #[serde(flatten)]
    _other: BTreeMap<String, serde::de::IgnoredAny>,
}

fn hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn private(path: &Path) -> Option<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return None;
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    Some(data)
}

fn check_receipt(dir: &Path, key: &str, digest: &str) -> Option<()> {
    if !hex64(digest) || !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let data = private(&dir.join(format!("{digest}.bin")))?;
    if format!("{:x}", Sha256::digest(&data)) != digest {
        return None;
    }
    let receipt: Receipt = serde_json::from_slice(&data).ok()?;
    (receipt.schema_version == 1
        && format!("{:x}", Sha256::digest(receipt.task_id.as_bytes())) == key
        && !receipt.model_run_id.is_empty()
        && !receipt.reviewer.trim().is_empty()
        && receipt.blocking_checks_passed
        && receipt.semantic_acceptance
        && hex64(&receipt.verification_sha256)
        && hex64(&receipt.attestation_sha256))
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

fn utc(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(
        if t.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        },
        true,
    )
}

fn read_lock(directory: &Path) -> Option<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("outcome-ledger.json.lock"))
        .ok()?;
    if !lock.metadata().ok()?.is_file() {
        return None;
    }
    File::lock_shared(&lock).ok()?;
    Some(lock)
}

/// Return only counts and cohort names. A bad snapshot invalidates all rows,
/// but a historical request affects only the providers whose tasks changed.
pub fn summarize(directory: &Path, end: DateTime<Utc>) -> Option<Value> {
    let start = end.checked_sub_signed(Duration::days(30))?;
    let _lock = read_lock(directory)?;
    let ledger: Ledger =
        serde_json::from_slice(&private(&directory.join("outcome-ledger.json"))?).ok()?;
    if ledger.schema_version != 3 || ledger.events.iter().any(|(k, v)| !hex64(k) || !hex64(v)) {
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
        if !hex64(key)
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
    let interval = json!({"start":utc(start),"end":utc(end),"semantics":"half-open"});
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
