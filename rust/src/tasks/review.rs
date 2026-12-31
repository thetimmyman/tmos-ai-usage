//! Sanitized, receipt-bound task review queue and decisions for the panel
//! Never executes commands.
use crate::private_file::{check_dir, PrivateFileError};
use crate::tasks::format::{is_atom, is_execution_id, is_hex64, sha256_hex, validate_label};
use crate::tasks::ledger::{self, TaskStatus};
use crate::tasks::runner::{self, MAX_META_BYTES};
use crate::tasks::TaskError;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

const MAX_SCAN_ENTRIES: usize = 10_000;
pub const DEFAULT_LIMIT: usize = 100;

fn resolve(state_dir: &Path, task_ref: &str) -> Result<(String, Map<String, Value>), TaskError> {
    if !is_hex64(task_ref) {
        return Err(TaskError::Review("invalid task reference"));
    }
    let val = runner::read_private_json(
        &state_dir
            .join("task-runner")
            .join(format!("task-{task_ref}.json")),
        MAX_META_BYTES,
    )?;
    let meta = val
        .as_object()
        .cloned()
        .ok_or(TaskError::Review("invalid review metadata"))?;
    let id = meta
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| is_atom(s))
        .ok_or(TaskError::Review("invalid task_id"))?;
    if sha256_hex(id.as_bytes()) != task_ref {
        return Err(TaskError::Review("task reference mismatch"));
    }
    Ok((id.to_string(), meta))
}

fn task_ref_name(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("task-")?.strip_suffix(".json")?;
    is_hex64(rest).then_some(rest)
}

pub fn review_list(state_dir: &Path, limit: usize) -> Result<Value, TaskError> {
    let root = state_dir.join("task-runner");
    match check_dir(&root, false, false) {
        Ok(()) => {}
        Err(PrivateFileError::NotFound) => {
            return Ok(
                json!({ "schema_version": 1, "tasks": [], "truncated": false, "unavailable": 0 }),
            );
        }
        Err(_) => return Err(TaskError::Review("invalid review directory")),
    }
    let (mut truncated, mut unavailable, mut candidates) = (false, 0usize, Vec::new());
    for (idx, entry) in fs::read_dir(&root)
        .map_err(|_| TaskError::Review("invalid review directory"))?
        .enumerate()
    {
        if idx >= MAX_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else {
            unavailable += 1;
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if task_ref_name(name_str).is_none() {
            continue;
        }
        match fs::symlink_metadata(entry.path()).and_then(|m| m.modified()) {
            Ok(mtime) => candidates.push((mtime, name_str.to_string())),
            Err(_) => unavailable += 1,
        }
    }
    truncated |= candidates.len() > limit;
    candidates.sort_by(|a, b| b.cmp(a));

    let loaded = ledger::load_shared(&state_dir.join("outcome-ledger.json")).ok();
    let mut tasks = Vec::new();
    for (_, name) in candidates.into_iter().take(limit) {
        let Some(task_ref) = task_ref_name(&name) else {
            unavailable += 1;
            continue;
        };
        match project_one(state_dir, &root, task_ref, loaded.as_ref()) {
            Ok(row) => tasks.push(row),
            Err(_) => unavailable += 1,
        }
    }
    Ok(json!({
        "schema_version": 1, "tasks": tasks,
        "truncated": truncated, "unavailable": unavailable,
    }))
}

fn project_one(
    state_dir: &Path,
    runner_dir: &Path,
    task_ref: &str,
    loaded: Option<&ledger::Ledger>,
) -> Result<Value, TaskError> {
    let (_, meta) = resolve(state_dir, task_ref)?;
    let task = loaded
        .and_then(|l| l.tasks.get(task_ref))
        .ok_or(TaskError::Review("missing ledger task"))?;
    let (can_accept, reason) = if task.status != TaskStatus::Pending {
        (false, "Task is already finalized.")
    } else {
        match runner::verify_receipts(runner_dir, &meta) {
            Ok(_) => (
                true,
                "Checks passed. Review the result before accepting this task.",
            ),
            Err(msg) => (false, msg),
        }
    };
    let run = meta.get("latest_execution").and_then(Value::as_object);
    let check = meta.get("latest_verification").and_then(Value::as_object);
    let label = match meta.get("label") {
        Some(Value::String(s)) if !s.is_empty() => validate_label(s)?,
        None | Some(Value::Null) | Some(Value::String(_)) => {
            format!("Task {}", task_ref.get(..10).unwrap_or(task_ref))
        }
        Some(_) => return Err(TaskError::InvalidLabel),
    };
    let check_label = match check.and_then(|c| c.get("check_label")) {
        Some(Value::String(s)) if !s.is_empty() => validate_label(s)?,
        None | Some(Value::Null) | Some(Value::String(_)) => "Check command (unlabelled)".into(),
        Some(_) => return Err(TaskError::InvalidLabel),
    };
    let pick = |m: Option<&Map<String, Value>>, k: &str| {
        m.and_then(|o| o.get(k)).cloned().unwrap_or(Value::Null)
    };
    Ok(json!({
        "task_ref": task_ref, "label": label, "provider": task.provider, "cohort": task.cohort,
        "status": task.status.as_str(), "turns": task.turns, "errors": task.errors,
        "registered_at": task.started_at, "can_accept": can_accept, "reason": reason,
        "run": {
            "execution_id": pick(run, "execution_id"), "started_at": pick(run, "started_at"),
            "ended_at": pick(run, "ended_at"), "exit_code": pick(run, "exit_code"),
            "artifact_bound": pick(run, "artifact_bound"), "artifact_sha256": pick(run, "artifact_sha256"),
        },
        "verification": {
            "reviewer": pick(check, "reviewer"), "started_at": pick(check, "started_at"),
            "ended_at": pick(check, "ended_at"), "exit_code": pick(check, "exit_code"),
            "verification_sha256": pick(check, "verification_sha256"),
            "artifact_unchanged": pick(check, "artifact_unchanged"), "check_label": check_label,
        },
    }))
}

pub fn decide(
    state_dir: &Path,
    task_ref: &str,
    reviewer: &str,
    decision: &str,
    expected_run: &str,
    expected_verification: Option<&str>,
    semantic_accepted: bool,
) -> Result<Value, TaskError> {
    if !is_execution_id(expected_run) {
        return Err(TaskError::Review(
            "Select a captured run and reload the review queue.",
        ));
    }
    if decision == "accept" && (!semantic_accepted || !expected_verification.is_some_and(is_hex64))
    {
        return Err(TaskError::Review(
            "Acceptance requires reviewed checks and explicit semantic confirmation.",
        ));
    }
    let clean_reviewer = validate_label(reviewer)?;
    let (identity, _) = resolve(state_dir, task_ref)?;
    let mut res = match decision {
        "accept" => runner::accept_task(
            state_dir,
            &identity,
            &clean_reviewer,
            Some(expected_run),
            expected_verification,
        )?,
        "fail" => runner::finalize_task(
            state_dir,
            &identity,
            TaskStatus::Failed,
            Some(expected_run),
            Some(&clean_reviewer),
        )?,
        "abandon" => runner::finalize_task(
            state_dir,
            &identity,
            TaskStatus::Abandoned,
            Some(expected_run),
            Some(&clean_reviewer),
        )?,
        _ => return Err(TaskError::Review("Unknown review decision.")),
    };
    if let Some(obj) = res.as_object_mut() {
        obj.insert("ok".into(), json!(true));
    }
    Ok(res)
}
