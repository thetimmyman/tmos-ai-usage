//! Bounded automatic import from the user's private export inbox (`imports/`).

use crate::private_file::{self, LockMode, PrivateFileError, ReadMode};
use crate::report::{console, request_log};
use crate::schema::sha256_hex;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const MAX_FILES: usize = 20;
pub const MAX_BYTES: usize = 20 * 1024 * 1024;

const DEFAULT_NOTE: &str = "OpenCode request-log JSON and Console CSV inbox. Originals are retained; other schemas need an adapter.";
const NOT_DIR_NOTE: &str = "Import inbox must be a real directory.";

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("file error: {0}")]
    File(#[from] PrivateFileError),
}

fn validate_index(value: &Value) -> Result<(Map<String, Value>, String), IngestError> {
    let obj = value
        .as_object()
        .ok_or(IngestError::Invalid("invalid import index"))?;
    let cursor = match obj.get("cursor") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(IngestError::Invalid("invalid import cursor")),
    };
    let sources = match obj.get("sources") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(IngestError::Invalid("invalid import index")),
    };
    if sources.iter().any(|(k, v)| {
        k.len() != 64
            || !(matches!(v, Value::Bool(true)) || matches!(v.as_str(), Some("json" | "csv")))
    }) {
        return Err(IngestError::Invalid("invalid import index"));
    }
    Ok((sources, cursor))
}

fn exists_not_symlink(path: &Path) -> Result<bool, IngestError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(IngestError::File(PrivateFileError::Symlink)),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(IngestError::File(PrivateFileError::Io(e.kind()))),
    }
}

pub fn ingest_with_limits(
    state_dir: &Path,
    inbox: Option<&Path>,
    now: DateTime<Utc>,
    max_files: usize,
    max_bytes: usize,
) -> Result<Value, IngestError> {
    let inbox_path: PathBuf = inbox
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_dir.join("imports"));
    match fs::symlink_metadata(&inbox_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(json!({
                "imported": 0, "unchanged": 0, "rejected": 0, "deferred": 0, "note": DEFAULT_NOTE,
            }));
        }
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => {
            return Ok(json!({
                "imported": 0, "unchanged": 0, "rejected": 1, "deferred": 0, "note": NOT_DIR_NOTE,
            }));
        }
        Err(e) => return Err(IngestError::File(PrivateFileError::Io(e.kind()))),
    }

    private_file::ensure_private_dir(state_dir)?;
    let _lock =
        private_file::lock_file(&state_dir.join("report-ingest.lock"), LockMode::Exclusive)?;

    let index_path = state_dir.join("import-index.json");
    let ledger_path = state_dir.join("request-ledger.json");
    let summary_path = state_dir.join("request-summary.json");
    let console_path = state_dir.join("console-summary.json");

    let (mut sources, cursor) =
        match private_file::read_bounded(&index_path, MAX_BYTES, ReadMode::Regular) {
            Ok(bytes) => validate_index(
                &serde_json::from_slice(&bytes)
                    .map_err(|_| IngestError::Invalid("invalid import index"))?,
            )?,
            Err(PrivateFileError::NotFound) => (Map::new(), String::new()),
            Err(err) => return Err(IngestError::File(err)),
        };

    if exists_not_symlink(&ledger_path)? {
        let bytes = private_file::read_bounded(
            &ledger_path,
            request_log::MAX_IMPORT_BYTES,
            ReadMode::Regular,
        )?;
        let ledger: Value = serde_json::from_slice(&bytes)
            .map_err(|_| IngestError::Invalid("request ledger projection unavailable"))?;
        let rebuilt = request_log::summarize(&ledger)
            .map_err(|_| IngestError::Invalid("request ledger projection unavailable"))?;
        let current = private_file::read_bounded(
            &summary_path,
            request_log::MAX_IMPORT_BYTES,
            ReadMode::Regular,
        )
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        if current.as_ref() != Some(&rebuilt) {
            private_file::write_json_atomic(&summary_path, &rebuilt, false)?;
        }
    } else if !sources.is_empty() {
        sources.retain(|_, v| v.as_str() == Some("csv"));
    }
    if !exists_not_symlink(&console_path)? {
        sources.retain(|_, v| v.as_str() != Some("csv"));
    }

    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in
        fs::read_dir(&inbox_path).map_err(|e| IngestError::File(PrivateFileError::Io(e.kind())))?
    {
        let path = entry
            .map_err(|e| IngestError::File(PrivateFileError::Io(e.kind())))?
            .path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let is_csv = ext.eq_ignore_ascii_case("csv");
        if is_csv || ext.eq_ignore_ascii_case("json") {
            let name = name.to_string();
            entries.push((name, path, is_csv));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let (mut rotated, wrap): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(name, _, _)| name.as_str() > cursor.as_str());
    rotated.extend(wrap);

    let deferred = rotated.len().saturating_sub(max_files);
    let (mut imported, mut unchanged, mut rejected) = (0usize, 0usize, 0usize);
    let now_epoch = now.timestamp() as f64 + f64::from(now.timestamp_subsec_nanos()) / 1e9;

    for (name, path, is_csv) in rotated.into_iter().take(max_files) {
        match process_entry(
            &path,
            is_csv,
            max_bytes,
            now,
            now_epoch,
            &ledger_path,
            &summary_path,
            &console_path,
            &mut sources,
        ) {
            EntryOutcome::Imported => imported += 1,
            EntryOutcome::Unchanged => unchanged += 1,
            EntryOutcome::Rejected => rejected += 1,
        }
        private_file::write_json_atomic(
            &index_path,
            &json!({"sources": Value::Object(sources.clone()), "cursor": name}),
            false,
        )?;
    }

    Ok(json!({
        "imported": imported,
        "unchanged": unchanged,
        "rejected": rejected,
        "deferred": deferred,
        "note": DEFAULT_NOTE,
    }))
}

enum EntryOutcome {
    Imported,
    Unchanged,
    Rejected,
}

#[allow(clippy::too_many_arguments)]
fn process_entry(
    path: &Path,
    is_csv: bool,
    max_bytes: usize,
    now: DateTime<Utc>,
    now_epoch: f64,
    ledger_path: &Path,
    summary_path: &Path,
    console_path: &Path,
    sources: &mut Map<String, Value>,
) -> EntryOutcome {
    let Ok((raw, mtime)) =
        private_file::read_bounded_with_mtime(path, max_bytes, ReadMode::Regular)
    else {
        return EntryOutcome::Rejected;
    };
    let digest = sha256_hex(&raw);
    if sources.contains_key(&digest) {
        return EntryOutcome::Unchanged;
    }

    if is_csv {
        let Ok(mut report) = console::parse(&raw, now) else {
            return EntryOutcome::Rejected;
        };
        if mtime > now_epoch + 300.0 {
            return EntryOutcome::Rejected;
        }
        let effective = mtime.min(now_epoch);
        if let Some(obj) = report.as_object_mut() {
            obj.insert("source_modified_at".to_string(), json!(effective));
        }
        let prior_mtime =
            match private_file::read_bounded(console_path, MAX_BYTES, ReadMode::Regular) {
                Ok(bytes) => {
                    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                        return EntryOutcome::Rejected;
                    };
                    let Some(obj) = val.as_object() else {
                        return EntryOutcome::Rejected;
                    };
                    let prior = match obj.get("source_modified_at") {
                        None => 0.0,
                        Some(v) => match v.as_f64().filter(|f| f.is_finite()) {
                            Some(m) => m,
                            None => return EntryOutcome::Rejected,
                        },
                    };
                    prior
                }
                Err(PrivateFileError::NotFound) => 0.0,
                Err(_) => return EntryOutcome::Rejected,
            };
        if effective >= prior_mtime
            && private_file::write_json_atomic(console_path, &report, false).is_err()
        {
            return EntryOutcome::Rejected;
        }
        sources.insert(digest, Value::String("csv".to_string()));
        return EntryOutcome::Imported;
    }

    let Ok(summary) = request_log::import_bytes(&raw, ledger_path) else {
        return EntryOutcome::Rejected;
    };
    if private_file::write_json_atomic(summary_path, &summary, false).is_err() {
        return EntryOutcome::Rejected;
    }
    sources.insert(digest, Value::String("json".to_string()));
    EntryOutcome::Imported
}

pub fn ingest(
    state_dir: &Path,
    inbox: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<Value, IngestError> {
    ingest_with_limits(state_dir, inbox, now, MAX_FILES, MAX_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::fs::File;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, UNIX_EPOCH};

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap()
    }

    fn export_json(id: &str) -> Vec<u8> {
        json!({
            "items": [{
                "id": id, "requestID": "req-shared", "workspaceID": "ws-test",
                "sessionID": "sess-test", "category": "inference", "provider": "opencode",
                "model": "demo-model", "product": "go", "app": "pi", "outcome": "succeeded",
                "startedAt": 1000, "finishedAt": 2000, "durationMs": 1000, "statusCode": 200,
                "cost": 0.0, "inputTokens": 10, "outputTokens": 5,
                "requestHeaders": {"authorization": "private-value"}
            }],
            "truncated": false, "until": 3000
        })
        .to_string()
        .into_bytes()
    }

    fn sample_csv() -> Vec<u8> {
        b"id,provider,model,billing_source,cost_micro_cents,created_at,input_tokens,output_tokens,reasoning_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens\nrow-1,opencode,demo,managed,125000000,2026-11-04T12:00:00Z,10,10,0,0,0,0\n".to_vec()
    }

    #[test]
    fn idempotent_private_import_and_summary_repair() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        let file = inbox.join("one.json");
        let original = export_json("row-one");
        fs::write(&file, &original).unwrap();

        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["imported"],
            1
        );
        fs::remove_file(dir.path().join("request-summary.json")).unwrap();
        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["unchanged"],
            1
        );

        let summary: Value =
            serde_json::from_slice(&fs::read(dir.path().join("request-summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["totals"]["requests"], 1);
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(
            fs::metadata(dir.path().join("import-index.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(dir.path().join("request-ledger.json"))
            .unwrap()
            .contains("private-value"));
    }

    #[test]
    fn malformed_bad_utf8_symlink_and_size_limit_do_not_block_valid_files() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        let valid = inbox.join("valid.json");
        fs::write(&valid, export_json("valid-1")).unwrap();
        fs::write(inbox.join("bad.json"), b"oops").unwrap();
        fs::write(inbox.join("bad-utf8.csv"), [0xff, 0xfe]).unwrap();
        symlink(&valid, inbox.join("link.json")).unwrap();

        let res = ingest(dir.path(), None, fixed_now()).unwrap();
        assert_eq!(res["imported"], 1);
        assert_eq!(res["rejected"], 3);

        let payload = export_json("big-1");
        fs::write(inbox.join("big.json"), &payload).unwrap();
        let limited =
            ingest_with_limits(dir.path(), None, fixed_now(), MAX_FILES, payload.len() - 1)
                .unwrap();
        assert!(limited["rejected"].as_u64().unwrap() > 0);
    }

    #[test]
    fn bounded_batch_rotation_makes_progress_across_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        for n in 0..5 {
            fs::write(
                inbox.join(format!("{n}.json")),
                export_json(&format!("id-{n}")),
            )
            .unwrap();
        }
        let first = ingest_with_limits(dir.path(), None, fixed_now(), 2, MAX_BYTES).unwrap();
        assert_eq!(first["imported"], 2);
        assert_eq!(first["deferred"], 3);
        let _ = ingest_with_limits(dir.path(), None, fixed_now(), 2, MAX_BYTES).unwrap();
        let _ = ingest_with_limits(dir.path(), None, fixed_now(), 2, MAX_BYTES).unwrap();

        let summary: Value =
            serde_json::from_slice(&fs::read(dir.path().join("request-summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["totals"]["requests"], 5);
    }

    #[test]
    fn interrupted_ledger_write_without_summary_recovers_on_next_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        let raw = export_json("crash-row");
        fs::write(inbox.join("one.json"), &raw).unwrap();
        let _ = request_log::import_bytes(&raw, &dir.path().join("request-ledger.json")).unwrap();
        assert!(!dir.path().join("request-summary.json").exists());

        let res = ingest(dir.path(), None, fixed_now()).unwrap();
        assert_eq!(res["imported"], 1);
        let summary: Value =
            serde_json::from_slice(&fs::read(dir.path().join("request-summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary["totals"]["requests"], 1);
    }

    #[test]
    fn csv_with_bad_json_is_idempotent_and_recovers_when_summary_removed() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        let csv_path = inbox.join("usage.csv");
        fs::write(&csv_path, sample_csv()).unwrap();
        File::open(&csv_path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_762_300_000))
            .unwrap();
        fs::write(inbox.join("bad.json"), b"invalid").unwrap();

        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["imported"],
            1
        );
        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["unchanged"],
            1
        );
        fs::remove_file(dir.path().join("console-summary.json")).unwrap();
        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["imported"],
            1
        );
    }

    #[test]
    fn older_csv_does_not_overwrite_newer_api_snapshot_and_future_csv_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = dir.path().join("imports");
        fs::create_dir(&inbox).unwrap();
        let csv_path = inbox.join("usage.csv");
        fs::write(&csv_path, sample_csv()).unwrap();
        File::open(&csv_path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();

        let prior = json!({"source_modified_at": 200.0, "metrics": {"Console records": 42}});
        private_file::write_json_atomic(&dir.path().join("console-summary.json"), &prior, false)
            .unwrap();
        assert_eq!(
            ingest(dir.path(), None, fixed_now()).unwrap()["imported"],
            1
        );
        let stored: Value =
            serde_json::from_slice(&fs::read(dir.path().join("console-summary.json")).unwrap())
                .unwrap();
        assert_eq!(stored, prior);

        let dir2 = tempfile::tempdir().unwrap();
        let inbox2 = dir2.path().join("imports");
        fs::create_dir(&inbox2).unwrap();
        let future_csv = inbox2.join("future.csv");
        fs::write(&future_csv, sample_csv()).unwrap();
        let future_secs = (fixed_now().timestamp() + 86_400) as u64;
        File::open(&future_csv)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(future_secs))
            .unwrap();
        assert_eq!(
            ingest(dir2.path(), None, fixed_now()).unwrap()["rejected"],
            1
        );
        assert!(!dir2.path().join("console-summary.json").exists());
    }

    #[test]
    fn symlink_inbox_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        symlink(&real, dir.path().join("imports")).unwrap();
        let res = ingest(dir.path(), None, fixed_now()).unwrap();
        assert_eq!(res["rejected"], 1);
        assert_eq!(res["note"], NOT_DIR_NOTE);
    }
}
