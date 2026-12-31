//! Explicit, private wrapper for recording native CLI task outcomes.
//! Commands run directly as argv arrays with no shell; only explicit acceptance validates a task.
use crate::private_file::{
    ensure_private_dir, lock_file, read_private_bounded, write_atomic, FileLock, LockMode,
    PrivateFileError,
};
use crate::schema::expand_tilde;
use crate::tasks::format::{
    format_utc_z, is_execution_id, is_hex64, new_uuid_v4, now_utc_micros, parse_utc, py_json_bytes,
    py_json_dumps, sha256_hex, validate_label,
};
use crate::tasks::ledger::{self, TaskStatus, MAX_EVIDENCE_BYTES};
use crate::tasks::TaskError;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const MAX_META_BYTES: usize = 64 * 1024;

pub(crate) struct VerifiedReceipts {
    pub execution_id: String,
    pub verification_sha256: String,
    pub artifact_bound: bool,
    pub artifact_sha256: Option<String>,
}

fn expand_path(path: &Path) -> PathBuf {
    path.to_str()
        .map(expand_tilde)
        .unwrap_or_else(|| path.to_path_buf())
}

fn runner_paths(state_dir: &Path, task_id: &str) -> Result<(PathBuf, PathBuf, String), TaskError> {
    let root = expand_path(state_dir);
    ensure_private_dir(&root)?;
    let runner_dir = root.join("task-runner");
    ensure_private_dir(&runner_dir)?;
    Ok((
        root.join("outcome-ledger.json"),
        runner_dir,
        sha256_hex(task_id.as_bytes()),
    ))
}

pub fn lock_task(runner_dir: &Path, key: &str, blocking: bool) -> Result<FileLock, TaskError> {
    let locks = runner_dir.join("locks");
    ensure_private_dir(&locks)?;
    let mode = if blocking {
        LockMode::Exclusive
    } else {
        LockMode::TryExclusive
    };
    lock_file(&locks.join(format!("{key}.lock")), mode).map_err(TaskError::from)
}

fn meta_path(runner_dir: &Path, key: &str) -> PathBuf {
    runner_dir.join(format!("task-{key}.json"))
}

pub(crate) fn read_private_json(path: &Path, max_bytes: usize) -> Result<Value, TaskError> {
    let raw = read_private_bounded(path, max_bytes).map_err(|_| {
        TaskError::Runner("private receipt is missing, nonregular, or has unsafe permissions")
    })?;
    serde_json::from_slice(&raw).map_err(|_| TaskError::Runner("private receipt is invalid JSON"))
}

fn read_meta(path: &Path, task_id: &str) -> Result<Map<String, Value>, TaskError> {
    let raw = match read_private_bounded(path, MAX_META_BYTES) {
        Ok(b) => b,
        Err(PrivateFileError::NotFound) => {
            return Ok(json!({
                "task_id": task_id, "latest_execution": null,
                "latest_verification": null, "acceptance": null,
            })
            .as_object()
            .cloned()
            .unwrap_or_default());
        }
        Err(_) => {
            return Err(TaskError::Runner(
                "task metadata must be a private regular file",
            ))
        }
    };
    let val: Value = serde_json::from_slice(&raw)
        .map_err(|_| TaskError::Runner("task metadata is invalid JSON"))?;
    let obj = val
        .as_object()
        .ok_or(TaskError::Runner("task metadata must be an object"))?;
    if obj.get("task_id").and_then(Value::as_str) != Some(task_id) {
        return Err(TaskError::Runner("task metadata identity mismatch"));
    }
    Ok(obj.clone())
}

fn write_json(path: &Path, value: &Value) -> Result<(), TaskError> {
    write_atomic(path, &py_json_bytes(value, false)?).map_err(TaskError::from)
}

fn non_strict_abs(path: &Path) -> String {
    let exp = expand_path(path);
    if let Ok(canon) = std::fs::canonicalize(&exp) {
        return canon.to_string_lossy().into_owned();
    }
    let abs = if exp.is_absolute() {
        exp
    } else {
        env::current_dir().map(|d| d.join(&exp)).unwrap_or(exp)
    };
    abs.to_string_lossy().into_owned()
}

pub fn hash_artifact(path: &Path) -> Result<(String, String), TaskError> {
    let target = expand_path(path);
    if fs::symlink_metadata(&target)
        .map_err(|_| TaskError::Runner("artifact is unavailable"))?
        .file_type()
        .is_symlink()
    {
        return Err(TaskError::Runner("artifact is unavailable"));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&target)
        .map_err(|_| TaskError::Runner("artifact is unavailable"))?;
    if !file
        .metadata()
        .map_err(|_| TaskError::Runner("artifact is unavailable"))?
        .is_file()
    {
        return Err(TaskError::Runner("artifact is unavailable"));
    }
    let canon =
        fs::canonicalize(&target).map_err(|_| TaskError::Runner("artifact is unavailable"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| TaskError::Runner("artifact is unavailable"))?;
        if n == 0 {
            break;
        }
        hasher.update(
            buf.get(..n)
                .ok_or(TaskError::Runner("artifact is unavailable"))?,
        );
    }
    Ok((
        canon.to_string_lossy().into_owned(),
        format!("{:x}", hasher.finalize()),
    ))
}

fn execute_argv(argv: &[String]) -> (Option<i32>, String, String, Option<String>) {
    let started = format_utc_z(now_utc_micros());
    let Some((prog, args)) = argv.split_first() else {
        return (
            None,
            started,
            format_utc_z(now_utc_micros()),
            Some("ValueError".into()),
        );
    };
    match Command::new(prog).args(args).status() {
        Ok(st) => (
            st.code().or_else(|| st.signal().map(|s| -s)),
            started,
            format_utc_z(now_utc_micros()),
            None,
        ),
        Err(err) => {
            // Never retain the command or OS error text; both can carry secrets.
            let name = match err.kind() {
                ErrorKind::NotFound => "FileNotFoundError",
                ErrorKind::PermissionDenied => "PermissionError",
                _ => "OSError",
            };
            (
                None,
                started,
                format_utc_z(now_utc_micros()),
                Some(name.into()),
            )
        }
    }
}

/// Shared integrity verification for latest run receipt, verification receipt, and bound artifact.
pub(crate) fn verify_receipts(
    runner_dir: &Path,
    meta: &Map<String, Value>,
) -> Result<VerifiedReceipts, &'static str> {
    let run_val = meta.get("latest_execution").unwrap_or(&Value::Null);
    let run = run_val
        .as_object()
        .ok_or("Complete a captured task run first.")?;
    if run.get("status").and_then(Value::as_str) != Some("complete")
        || run.get("launch_error").is_some_and(|v| !v.is_null())
    {
        return Err("Complete a captured task run first.");
    }
    let exec_id = run
        .get("execution_id")
        .and_then(Value::as_str)
        .filter(|s| is_execution_id(s))
        .ok_or("Run receipt is invalid.")?;
    if run.get("artifact_error").is_some_and(|v| !v.is_null()) {
        return Err("The run artifact is unavailable.");
    }
    let check_val = meta.get("latest_verification").unwrap_or(&Value::Null);
    let check = check_val
        .as_object()
        .filter(|c| c.get("execution_id").and_then(Value::as_str) == Some(exec_id))
        .ok_or("Run verification checks for the latest execution.")?;
    let exit_ok = check
        .get("exit_code")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        == Some(0);
    if !exit_ok || check.get("launch_error").is_some_and(|v| !v.is_null()) {
        return Err("The latest verification checks did not pass.");
    }
    let digest = check
        .get("verification_sha256")
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
        .ok_or("Verification receipt is invalid.")?;

    let stored_run = read_private_json(
        &runner_dir.join(format!("run-{exec_id}.json")),
        MAX_META_BYTES,
    )
    .map_err(|_| "Required private evidence is unavailable.")?;
    if stored_run != *run_val {
        return Err("Run receipt changed.");
    }
    let retained = read_private_json(
        &runner_dir.join(format!("verification-{digest}.json")),
        MAX_META_BYTES,
    )
    .map_err(|_| "Required private evidence is unavailable.")?;
    let mut unsigned = retained
        .as_object()
        .ok_or("Verification receipt changed.")?
        .clone();
    unsigned.remove("verification_sha256");
    let unsigned_json = py_json_dumps(&Value::Object(unsigned))
        .map_err(|_| "Required private evidence is unavailable.")?;
    if retained != *check_val || sha256_hex(unsigned_json.as_bytes()) != digest {
        return Err("Verification receipt changed.");
    }

    let artifact_bound = run
        .get("artifact_bound")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let artifact_sha256 = run
        .get("artifact_sha256")
        .and_then(Value::as_str)
        .map(str::to_string);
    if artifact_bound {
        let art_path = meta
            .get("latest_execution_artifact_path")
            .and_then(Value::as_str)
            .ok_or("Required private evidence is unavailable.")?;
        let (_, actual) = hash_artifact(Path::new(art_path))
            .map_err(|_| "Required private evidence is unavailable.")?;
        if artifact_sha256.as_deref() != Some(actual.as_str())
            || check.get("artifact_unchanged").and_then(Value::as_bool) != Some(true)
        {
            return Err("Artifact changed; rerun and verify before accepting.");
        }
    }

    Ok(VerifiedReceipts {
        execution_id: exec_id.to_string(),
        verification_sha256: digest.to_string(),
        artifact_bound,
        artifact_sha256,
    })
}

pub fn run_task(
    state_dir: &Path,
    provider: &str,
    cohort: &str,
    task_id: &str,
    argv: &[String],
    artifact: Option<&Path>,
    label: Option<&str>,
) -> Result<Value, TaskError> {
    let clean_label = label.map(validate_label).transpose()?;
    let artifact = artifact.filter(|p| !p.as_os_str().is_empty());
    if argv.is_empty() {
        return Err(TaskError::Runner("run requires a command after --"));
    }
    let (ledger_path, runner_dir, key) = runner_paths(state_dir, task_id)?;
    let _lock = lock_task(&runner_dir, &key, true)?;

    let mut now = now_utc_micros();
    let mut events = Vec::new();
    match ledger::read_task(&ledger_path, task_id)? {
        None => events.push(json!({
            "event_id": new_uuid_v4()?, "task_id": task_id, "type": "task_registered",
            "provider": provider, "cohort": cohort, "started_at": format_utc_z(now),
        })),
        Some(t) if t.provider != provider || t.cohort != cohort => {
            return Err(TaskError::Runner(
                "provider and cohort must match the registered task",
            ));
        }
        Some(t) if t.status != TaskStatus::Pending => {
            now = now.max(parse_utc(&t.last_event_at)?);
            events.push(json!({
                "event_id": new_uuid_v4()?, "task_id": task_id, "type": "task_reopened",
                "occurred_at": format_utc_z(now),
            }));
        }
        Some(t) => {
            now = now.max(parse_utc(&t.last_event_at)?);
        }
    }
    events.push(json!({
        "event_id": new_uuid_v4()?, "task_id": task_id, "type": "turns_recorded",
        "turns": 1, "errors": 0, "occurred_at": format_utc_z(now),
    }));
    ledger::ingest(&ledger_path, &events)?;

    let execution_id = new_uuid_v4()?;
    let mpath = meta_path(&runner_dir, &key);
    let mut meta = read_meta(&mpath, task_id)?;
    if let Some(lbl) = clean_label {
        meta.insert("label".into(), json!(lbl));
    }

    let argv_sha = sha256_hex(py_json_dumps(&json!(argv))?.as_bytes());
    let started = format_utc_z(now_utc_micros());
    let mut receipt = json!({
        "kind": "run", "task_id": task_id, "execution_id": execution_id,
        "argv_sha256": argv_sha, "started_at": started, "ended_at": null,
        "exit_code": null, "launch_error": null, "artifact_sha256": null,
        "artifact_bound": artifact.is_some(), "status": "running",
    });
    let run_path = runner_dir.join(format!("run-{execution_id}.json"));
    meta.insert("latest_execution".into(), receipt.clone());
    meta.insert(
        "latest_execution_artifact_path".into(),
        json!(artifact.map(non_strict_abs)),
    );
    meta.insert("latest_verification".into(), Value::Null);
    meta.insert("acceptance".into(), Value::Null);
    write_json(&run_path, &receipt)?;
    write_json(&mpath, &Value::Object(meta.clone()))?;

    let (exit_code, _, ended, launch_error) = execute_argv(argv);
    let (art_path, art_hash, art_err) = match artifact {
        Some(p) => match hash_artifact(p) {
            Ok((resolved, h)) => (Some(resolved), Some(h), None),
            Err(_) => (Some(non_strict_abs(p)), None, Some("ArtifactUnavailable")),
        },
        None => (None, None, None),
    };
    if let Some(obj) = receipt.as_object_mut() {
        obj.insert("ended_at".into(), json!(ended));
        obj.insert("exit_code".into(), json!(exit_code));
        obj.insert("launch_error".into(), json!(launch_error));
        obj.insert("artifact_sha256".into(), json!(art_hash));
        obj.insert("artifact_error".into(), json!(art_err));
        obj.insert("status".into(), json!("complete"));
    }
    write_json(&run_path, &receipt)?;
    meta.insert("latest_execution".into(), receipt.clone());
    meta.insert("latest_execution_artifact_path".into(), json!(art_path));
    meta.insert("latest_verification".into(), Value::Null);
    meta.insert("acceptance".into(), Value::Null);
    write_json(&mpath, &Value::Object(meta))?;
    Ok(receipt)
}

pub fn verify_task(
    state_dir: &Path,
    task_id: &str,
    reviewer: &str,
    argv: &[String],
    check_label: Option<&str>,
) -> Result<Value, TaskError> {
    let clean_label = check_label.map(validate_label).transpose()?;
    let reviewer = reviewer.trim();
    if reviewer.is_empty() {
        return Err(TaskError::Runner("verify requires a reviewer identity"));
    }
    if argv.is_empty() {
        return Err(TaskError::Runner(
            "verify requires a nonempty check command after --",
        ));
    }
    let (ledger_path, runner_dir, key) = runner_paths(state_dir, task_id)?;
    let _lock = lock_task(&runner_dir, &key, true)?;

    if ledger::read_task(&ledger_path, task_id)?.map(|t| t.status) != Some(TaskStatus::Pending) {
        return Err(TaskError::Runner(
            "verification requires a registered pending task",
        ));
    }
    let mpath = meta_path(&runner_dir, &key);
    let mut meta = read_meta(&mpath, task_id)?;
    let exec = meta
        .get("latest_execution")
        .and_then(Value::as_object)
        .cloned()
        .ok_or(TaskError::Runner("run the task before verifying it"))?;
    let exec_id = exec
        .get("execution_id")
        .and_then(Value::as_str)
        .filter(|s| is_execution_id(s))
        .filter(|_| {
            exec.get("status").and_then(Value::as_str) == Some("complete")
                && exec.get("launch_error").is_none_or(Value::is_null)
        })
        .ok_or(TaskError::Runner("run the task before verifying it"))?;

    meta.insert("latest_verification".into(), Value::Null);
    meta.insert("acceptance".into(), Value::Null);
    write_json(&mpath, &Value::Object(meta.clone()))?;

    let bound = exec
        .get("artifact_bound")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let art_path = meta
        .get("latest_execution_artifact_path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let before = if bound {
        let hash = art_path
            .as_deref()
            .and_then(|p| hash_artifact(Path::new(p)).ok())
            .map(|(_, h)| h)
            .filter(|h| exec.get("artifact_sha256").and_then(Value::as_str) == Some(h.as_str()))
            .ok_or(TaskError::Runner(
                "run artifact is missing or changed; rerun before verification",
            ))?;
        Some(hash)
    } else {
        None
    };

    let (exit_code, started, ended, launch_error) = execute_argv(argv);
    let after = if bound {
        art_path
            .as_deref()
            .and_then(|p| hash_artifact(Path::new(p)).ok())
            .map(|(_, h)| h)
    } else {
        None
    };
    let unchanged = bound.then(|| before.is_some() && before == after);
    let argv_sha = sha256_hex(py_json_dumps(&json!(argv))?.as_bytes());
    let mut rec = json!({
        "kind": "verification", "task_id": task_id, "execution_id": exec_id,
        "reviewer": reviewer, "argv_sha256": argv_sha, "started_at": started,
        "ended_at": ended, "exit_code": exit_code, "launch_error": launch_error,
        "artifact_sha256": before, "artifact_bound": bound, "artifact_unchanged": unchanged,
    });
    if let (Some(lbl), Some(obj)) = (clean_label, rec.as_object_mut()) {
        obj.insert("check_label".into(), json!(lbl));
    }
    let ver_sha = sha256_hex(py_json_dumps(&rec)?.as_bytes());
    if let Some(obj) = rec.as_object_mut() {
        obj.insert("verification_sha256".into(), json!(ver_sha));
    }
    write_json(
        &runner_dir.join(format!("verification-{ver_sha}.json")),
        &rec,
    )?;
    meta.insert("latest_verification".into(), rec.clone());
    meta.insert("acceptance".into(), Value::Null);
    write_json(&mpath, &Value::Object(meta))?;
    Ok(rec)
}

pub fn accept_task(
    state_dir: &Path,
    task_id: &str,
    reviewer: &str,
    expected_run: Option<&str>,
    expected_verification: Option<&str>,
) -> Result<Value, TaskError> {
    let reviewer = reviewer.trim();
    if reviewer.is_empty() {
        return Err(TaskError::Runner("accept requires a reviewer identity"));
    }
    let (ledger_path, runner_dir, key) = runner_paths(state_dir, task_id)?;
    let _lock = lock_task(&runner_dir, &key, expected_run.is_none())?;

    let mpath = meta_path(&runner_dir, &key);
    let mut meta = read_meta(&mpath, task_id)?;
    let task = ledger::read_task(&ledger_path, task_id)?
        .filter(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::Validated))
        .ok_or(TaskError::Runner(
            "acceptance requires a registered pending task",
        ))?;
    let was_validated = task.status == TaskStatus::Validated;
    let had_prior = meta.get("acceptance").is_some_and(|v| !v.is_null());

    if let Some(exp) = expected_run {
        let actual = meta
            .get("latest_execution")
            .and_then(|v| v.get("execution_id"))
            .and_then(Value::as_str);
        if actual != Some(exp) {
            return Err(TaskError::Runner(
                "task changed since review; reload the review queue",
            ));
        }
    }
    if let Some(exp) = expected_verification {
        let actual = meta
            .get("latest_verification")
            .and_then(|v| v.get("verification_sha256"))
            .and_then(Value::as_str);
        if actual != Some(exp) {
            return Err(TaskError::Runner(
                "verification changed since review; reload the review queue",
            ));
        }
    }
    let verified = verify_receipts(&runner_dir, &meta).map_err(TaskError::Runner)?;

    if was_validated {
        if let Some(digest) = task.validation_evidence.last() {
            let proof = read_private_json(
                &ledger::evidence_dir(&ledger_path).join(format!("{digest}.bin")),
                MAX_EVIDENCE_BYTES,
            )?;
            if let Some(pobj) = proof.as_object() {
                let mut unsigned = pobj.clone();
                unsigned.remove("schema_version");
                unsigned.remove("attestation_sha256");
                let att_sha = sha256_hex(py_json_dumps(&Value::Object(unsigned))?.as_bytes());
                let matches = pobj.get("task_id").and_then(Value::as_str) == Some(task_id)
                    && pobj.get("reviewer").and_then(Value::as_str) == Some(reviewer)
                    && pobj.get("model_run_id").and_then(Value::as_str)
                        == Some(&verified.execution_id)
                    && pobj.get("verification_sha256").and_then(Value::as_str)
                        == Some(&verified.verification_sha256)
                    && pobj.get("attestation_sha256").and_then(Value::as_str) == Some(&att_sha);
                if matches {
                    meta.insert("acceptance".into(), json!({
                        "reviewer": reviewer, "evidence_sha256": digest, "execution_id": verified.execution_id,
                    }));
                    write_json(&mpath, &Value::Object(meta))?;
                    return Ok(
                        json!({ "status": "validated", "duplicate": true, "recovered": !had_prior }),
                    );
                }
            }
        }
        return Err(TaskError::Runner("task is already finalized"));
    }
    if had_prior {
        return Err(TaskError::Runner(
            "pending task already has acceptance metadata; reconcile state before retrying",
        ));
    }

    let event_time = format_utc_z(now_utc_micros().max(parse_utc(&task.last_event_at)?));
    let mut att = json!({
        "task_id": task_id, "model_run_id": verified.execution_id,
        "verification_sha256": verified.verification_sha256, "reviewer": reviewer,
        "accepted_at": event_time, "blocking_checks_passed": true,
        "semantic_acceptance": true, "artifact_bound": verified.artifact_bound,
        "artifact_sha256": verified.artifact_sha256,
    });
    let att_sha = sha256_hex(py_json_dumps(&att)?.as_bytes());
    if let Some(obj) = att.as_object_mut() {
        obj.insert("attestation_sha256".into(), json!(att_sha));
        obj.insert("schema_version".into(), json!(1));
    }
    let raw = py_json_bytes(&att, false)?;
    let digest = sha256_hex(&raw);
    let ev_dir = runner_dir.join("evidence");
    ensure_private_dir(&ev_dir)?;
    let ev_path = ev_dir.join(format!("{digest}.json"));
    write_atomic(&ev_path, &raw)?;

    ledger::ingest(
        &ledger_path,
        &[json!({
            "event_id": new_uuid_v4()?, "task_id": task_id, "type": "task_finalized",
            "status": "validated", "occurred_at": event_time,
            "evidence_path": ev_path.to_string_lossy(), "evidence_sha256": digest,
        })],
    )?;
    meta.insert(
        "acceptance".into(),
        json!({
            "reviewer": reviewer, "evidence_sha256": digest, "execution_id": verified.execution_id,
        }),
    );
    write_json(&mpath, &Value::Object(meta))?;
    Ok(json!({ "status": "validated", "duplicate": false, "evidence_sha256": digest }))
}

pub fn finalize_task(
    state_dir: &Path,
    task_id: &str,
    status: TaskStatus,
    expected_run: Option<&str>,
    reviewer: Option<&str>,
) -> Result<Value, TaskError> {
    if !matches!(status, TaskStatus::Failed | TaskStatus::Abandoned) {
        return Err(TaskError::Runner(
            "explicit final status must be failed or abandoned",
        ));
    }
    let (ledger_path, runner_dir, key) = runner_paths(state_dir, task_id)?;
    let _lock = lock_task(&runner_dir, &key, expected_run.is_none())?;
    if let Some(exp) = expected_run {
        let meta = read_meta(&meta_path(&runner_dir, &key), task_id)?;
        let actual = meta
            .get("latest_execution")
            .and_then(|v| v.get("execution_id"))
            .and_then(Value::as_str);
        if actual != Some(exp) {
            return Err(TaskError::Runner(
                "task changed since review; reload the review queue",
            ));
        }
    }
    let task = ledger::read_task(&ledger_path, task_id)?
        .filter(|t| t.status == TaskStatus::Pending)
        .ok_or(TaskError::Runner(
            "explicit finalization requires a registered pending task",
        ))?;
    let at = format_utc_z(now_utc_micros().max(parse_utc(&task.last_event_at)?));
    let event_id = new_uuid_v4()?;
    if let Some(rev) = reviewer {
        let clean = validate_label(rev)?;
        write_json(
            &runner_dir.join(format!("decision-{event_id}.json")),
            &json!({
                "task_id": task_id, "event_id": event_id, "reviewer": clean,
                "status": status.as_str(), "execution_id": expected_run, "decided_at": at,
            }),
        )?;
    }
    ledger::ingest(
        &ledger_path,
        &[json!({
            "event_id": event_id, "task_id": task_id, "type": "task_finalized",
            "status": status.as_str(), "occurred_at": at,
        })],
    )?;
    Ok(json!({ "status": status.as_str() }))
}
