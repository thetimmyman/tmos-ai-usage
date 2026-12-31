//! Private, local-only onboarding for TMOS AI Usage.

use crate::pi_activity;
use crate::private_file::{
    check_existing_components, current_euid, ensure_owned_dir, ensure_private_dir, is_executable,
    lock_file, read_bounded, read_prefix, read_private_bounded, resolve_path, resolve_state_dir,
    write_atomic, LockMode, PrivateFileError, ReadMode,
};
use crate::schema::{expand_tilde, home_dir, iso, now_utc};
use clap::ValueEnum;
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_SETUP_BYTES: usize = 64 * 1024;
pub const MAX_PI_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const REQUIRED_PI_FILES: [&str; 4] =
    ["index.js", "observer.js", "pi-turn-writer", "package.json"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SetupAction {
    Status,
    Initialize,
    InstallTaskCommand,
    InstallPiObserver,
    RemoveTaskCommand,
    RemovePiObserver,
    Finish,
}

/// Sanitized setup errors; never includes paths, tokens, file contents, or raw OS text.
#[derive(Debug, Error)]
pub enum SetupError {
    #[error("state directory is required")]
    StateDirRequired,
    #[error("path contains a symlink component")]
    SymlinkComponent,
    #[error("target directory is not owned by the current user")]
    NotOwnedDir,
    #[error("path ancestor is not a directory")]
    NotDirectory,
    #[error("path ancestor has unsafe ownership or permissions")]
    UnsafeAncestor,
    #[error("state directory must be private and owned")]
    UnsafeStateDir,
    #[error("setup state must be a private owned regular file")]
    UnsafeSetupFile,
    #[error("setup state is invalid")]
    InvalidSetupState,
    #[error("Setup data is invalid; inspect the private setup state and retry.")]
    CorruptSetupData,
    #[error("existing Pi extension directory is not owned by the current user")]
    UnownedPiDir,
    #[error("bundled task command is unavailable")]
    TaskUnavailable,
    #[error("bundled Pi observer is unavailable")]
    PiUnavailable,
    #[error("initialize the private state directory before finishing setup")]
    NotInitialized,
    #[error("A local setup file or directory could not be accessed safely.")]
    AccessFailed,
}

impl From<PrivateFileError> for SetupError {
    fn from(err: PrivateFileError) -> Self {
        match err {
            PrivateFileError::Symlink => Self::SymlinkComponent,
            PrivateFileError::NotOwned => Self::NotOwnedDir,
            PrivateFileError::NotDirectory => Self::NotDirectory,
            PrivateFileError::UnsafeAncestor => Self::UnsafeAncestor,
            _ => Self::AccessFailed,
        }
    }
}

fn lexists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn which(command: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(command))
        .find(|cand| is_executable(cand))
}

/// Resolve the plugin root from `--plugin-dir`, `$TMOS_USAGE_PLUGIN_DIR`, or the running binary.
pub fn plugin_root(override_dir: Option<&Path>) -> Result<PathBuf, SetupError> {
    if let Some(dir) = override_dir {
        let text = dir.to_string_lossy();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(SetupError::AccessFailed);
        }
        return resolve_path(&expand_tilde(trimmed)).map_err(SetupError::from);
    }
    let dir = crate::schema::plugin_dir().ok_or(SetupError::AccessFailed)?;
    resolve_path(&dir).map_err(SetupError::from)
}

fn state_path(raw: &str) -> Result<PathBuf, SetupError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SetupError::StateDirRequired);
    }
    resolve_state_dir(&expand_tilde(trimmed)).map_err(SetupError::from)
}

fn task_destination() -> PathBuf {
    home_dir().join(".local").join("bin").join("tmos-ai-task")
}

pub fn pi_destination() -> (PathBuf, &'static str) {
    let (agent, reason) = pi_activity::agent_dir();
    (agent.join("extensions").join("tmos-ai-usage"), reason)
}

fn symlink_matches(path: &Path, expected: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return false;
    }
    let Ok(link) = fs::read_link(path) else {
        return false;
    };
    let target = if link.is_absolute() {
        link
    } else {
        path.parent().unwrap_or_else(|| Path::new("/")).join(link)
    };
    matches!((resolve_path(&target), resolve_path(expected)), (Ok(a), Ok(b)) if a == b)
}

fn task_source_ready(source: &Path) -> bool {
    fs::symlink_metadata(source)
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink() && (m.mode() & 0o111) != 0)
}

fn pi_bundle_ready(source: &Path) -> bool {
    REQUIRED_PI_FILES.iter().all(|name| {
        fs::symlink_metadata(source.join(name))
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
    }) && is_executable(&source.join("pi-turn-writer"))
}

fn pi_tree_identical(destination: &Path, source: &Path) -> Result<bool, SetupError> {
    let meta = match fs::symlink_metadata(destination) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(SetupError::AccessFailed),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Ok(false);
    }
    if meta.uid() != current_euid()? {
        return Err(SetupError::UnownedPiDir);
    }
    for name in REQUIRED_PI_FILES {
        let Ok(expected) = read_bounded(&source.join(name), MAX_PI_FILE_BYTES, ReadMode::Regular)
        else {
            return Err(SetupError::AccessFailed);
        };
        match read_bounded(&destination.join(name), MAX_PI_FILE_BYTES, ReadMode::Owned) {
            Ok(actual) if actual == expected => {}
            _ => return Ok(false),
        }
    }
    Ok(is_executable(&destination.join("pi-turn-writer")))
}

fn read_setup(state_dir: &Path) -> Result<Option<Map<String, Value>>, SetupError> {
    let raw = match read_private_bounded(&state_dir.join("setup.json"), MAX_SETUP_BYTES) {
        Ok(bytes) => bytes,
        Err(PrivateFileError::NotFound) => return Ok(None),
        Err(
            PrivateFileError::NotRegular
            | PrivateFileError::NotOwned
            | PrivateFileError::UnsafePermissions
            | PrivateFileError::TooLarge
            | PrivateFileError::Symlink,
        ) => return Err(SetupError::UnsafeSetupFile),
        Err(_) => return Err(SetupError::AccessFailed),
    };
    let parsed: Value = serde_json::from_slice(&raw).map_err(|_| SetupError::CorruptSetupData)?;
    let Some(map) = parsed.as_object() else {
        return Err(SetupError::InvalidSetupState);
    };
    let valid = map.get("schema_version").and_then(Value::as_u64)
        == Some(u64::from(SCHEMA_VERSION))
        && map.get("initialized").and_then(Value::as_bool).is_some()
        && map.get("completed").and_then(Value::as_bool).is_some();
    if !valid {
        return Err(SetupError::InvalidSetupState);
    }
    Ok(Some(map.clone()))
}

fn write_setup(state_dir: &Path, map: &Map<String, Value>) -> Result<(), SetupError> {
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(map.clone()))
        .map_err(|_| SetupError::CorruptSetupData)?;
    bytes.push(b'\n');
    write_atomic(&state_dir.join("setup.json"), &bytes)?;
    Ok(())
}

fn check_private_state_dir(state_dir: &Path) -> Result<(), SetupError> {
    check_existing_components(state_dir, true)?;
    let meta = fs::symlink_metadata(state_dir).map_err(|_| SetupError::AccessFailed)?;
    if !meta.is_dir() || (meta.mode() & 0o077) != 0 {
        return Err(SetupError::UnsafeStateDir);
    }
    Ok(())
}

fn status(plugin_dir: &Path, state_dir: &Path, message: &str) -> Result<Value, SetupError> {
    let setup = if lexists(state_dir) {
        check_private_state_dir(state_dir)?;
        read_setup(state_dir)?
    } else {
        check_existing_components(state_dir, false)?;
        None
    };
    let initialized = setup
        .as_ref()
        .and_then(|m| m.get("initialized"))
        .and_then(Value::as_bool)
        == Some(true);
    let completed = setup
        .as_ref()
        .and_then(|m| m.get("completed"))
        .and_then(Value::as_bool)
        == Some(true);

    let task_source = plugin_dir.join("bin").join("tmos-ai-task");
    let is_script = read_prefix(&task_source, 2).is_ok_and(|bytes| bytes == b"#!");
    let task_available = task_source_ready(&task_source)
        && (!is_script || (which("bash").is_some() && which("readlink").is_some()));
    let task_dest = task_destination();
    if let Some(parent) = task_dest.parent() {
        check_existing_components(parent, true)?;
    }
    let task_installed = symlink_matches(&task_dest, &task_source);
    let task_reason = if task_installed {
        "installed"
    } else if lexists(&task_dest) {
        "conflict: destination exists and was left unchanged"
    } else if !task_available {
        "bundled task command or a required shell utility is unavailable"
    } else {
        "not installed"
    };

    let pi_source = plugin_dir.join("integration").join("pi");
    let pi_files_ok = pi_bundle_ready(&pi_source);
    let pi_executable = which("pi").is_some();
    let (pi_dest, pi_location_reason) = pi_destination();
    if let Some(parent) = pi_dest.parent() {
        check_existing_components(parent, true)?;
    }
    let mut pi_installed = pi_files_ok && symlink_matches(&pi_dest, &pi_source);
    if pi_files_ok
        && fs::symlink_metadata(&pi_dest).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
    {
        pi_installed = pi_tree_identical(&pi_dest, &pi_source)?;
    }
    let pi_reason = if pi_installed {
        "installed; start a new Pi session or /reload to load the extension".to_string()
    } else if !pi_files_ok {
        "bundled Pi observer files are unavailable".to_string()
    } else if lexists(&pi_dest) {
        "conflict: destination exists and was left unchanged".to_string()
    } else if !pi_executable {
        "Pi CLI is not on PATH; install the observer later or install Pi first".to_string()
    } else {
        format!("not installed; {pi_location_reason}")
    };

    Ok(json!({
        "schema_version": SCHEMA_VERSION,
        "initialized": initialized,
        "completed": completed,
        "task_command": {"installed": task_installed, "available": task_available, "reason": task_reason},
        "pi_observer": {"installed": pi_installed, "available": pi_files_ok && pi_executable, "reason": pi_reason},
        "state_dir": state_dir.to_string_lossy(),
        "reports_dir": state_dir.join("imports").to_string_lossy(),
        "outcome_dir": state_dir.join("outcome-events").to_string_lossy(),
        "message": message,
    }))
}

fn initialize(state_dir: &Path) -> Result<String, SetupError> {
    check_existing_components(state_dir, false)?;
    let state_dir = ensure_private_dir(state_dir)?;
    let reports_dir = ensure_private_dir(&state_dir.join("imports"))?;
    let outcome_dir = ensure_private_dir(&state_dir.join("outcome-events"))?;
    let _lock = lock_file(&state_dir.join("setup.json.lock"), LockMode::Exclusive)?;
    let mut doc = read_setup(&state_dir)?.unwrap_or_else(|| {
        let mut fresh = Map::new();
        fresh.insert("schema_version".into(), Value::from(SCHEMA_VERSION));
        fresh.insert("completed".into(), Value::Bool(false));
        fresh
    });
    doc.insert("initialized".into(), Value::Bool(true));
    doc.entry("initialized_at".to_string())
        .or_insert_with(|| Value::String(iso(now_utc())));
    write_setup(&state_dir, &doc)?;
    Ok(format!(
        "Private state and incoming directories are ready: {} and {}.",
        reports_dir.display(),
        outcome_dir.display()
    ))
}

fn install_task_command(plugin_dir: &Path) -> Result<String, SetupError> {
    let source = plugin_dir.join("bin").join("tmos-ai-task");
    if !task_source_ready(&source) {
        return Err(SetupError::TaskUnavailable);
    }
    let dest = task_destination();
    let parent = ensure_owned_dir(dest.parent().ok_or(SetupError::AccessFailed)?)?;
    let destination = parent.join(dest.file_name().ok_or(SetupError::AccessFailed)?);
    if symlink_matches(&destination, &source) {
        return Ok("Task command symlink is already installed.".into());
    }
    if lexists(&destination) {
        return Ok("Conflict: task command destination exists; it was left unchanged.".into());
    }
    symlink(resolve_path(&source)?, &destination).map_err(|_| SetupError::AccessFailed)?;
    Ok("Task command installed.".into())
}

fn install_pi_observer(plugin_dir: &Path) -> Result<String, SetupError> {
    let source = plugin_dir.join("integration").join("pi");
    if !pi_bundle_ready(&source) {
        return Err(SetupError::PiUnavailable);
    }
    let (dest, location_reason) = pi_destination();
    let parent = ensure_owned_dir(dest.parent().ok_or(SetupError::AccessFailed)?)?;
    let destination = parent.join(dest.file_name().ok_or(SetupError::AccessFailed)?);
    if symlink_matches(&destination, &source) {
        return Ok(
            "Pi observer symlink is already installed; start a new session or /reload.".into(),
        );
    }
    if lexists(&destination) {
        if fs::symlink_metadata(&destination)
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            && pi_tree_identical(&destination, &source)?
        {
            return Ok("Identical Pi observer files are already installed; start a new session or /reload.".into());
        }
        return Ok(
            "Conflict: Pi extension destination exists and differs; it was left unchanged.".into(),
        );
    }
    symlink(resolve_path(&source)?, &destination).map_err(|_| SetupError::AccessFailed)?;
    Ok(format!(
        "Pi observer installed ({location_reason}); start a new session or /reload."
    ))
}

fn remove_managed_symlink(
    destination: &Path,
    source: &Path,
    label: &str,
) -> Result<String, SetupError> {
    if let Some(parent) = destination.parent() {
        check_existing_components(parent, true)?;
    }
    let meta = match fs::symlink_metadata(destination) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(format!("{label} is not installed."))
        }
        Err(_) => return Err(SetupError::AccessFailed),
    };
    if !meta.file_type().is_symlink() || meta.uid() != current_euid()? {
        return Ok(format!(
            "Conflict: {label} is not an owned managed symlink; it was left unchanged."
        ));
    }
    if !symlink_matches(destination, source) {
        return Ok(format!(
            "Conflict: {label} points elsewhere; it was left unchanged."
        ));
    }
    fs::remove_file(destination).map_err(|_| SetupError::AccessFailed)?;
    Ok(format!("Removed the managed {label} symlink."))
}

fn finish(state_dir: &Path) -> Result<String, SetupError> {
    if !lexists(state_dir) {
        check_existing_components(state_dir, false)?;
        return Err(SetupError::NotInitialized);
    }
    check_private_state_dir(state_dir)?;
    let _lock = lock_file(&state_dir.join("setup.json.lock"), LockMode::Exclusive)?;
    let mut setup = read_setup(state_dir)?.ok_or(SetupError::NotInitialized)?;
    if setup.get("initialized").and_then(Value::as_bool) != Some(true) {
        return Err(SetupError::NotInitialized);
    }
    if setup.get("completed").and_then(Value::as_bool) != Some(true) {
        setup.insert("completed".into(), Value::Bool(true));
        setup.insert("completed_at".into(), Value::String(iso(now_utc())));
        write_setup(state_dir, &setup)?;
    }
    Ok("Setup is marked complete; this does not mark any usage or task evidence complete.".into())
}

pub fn run_action(
    action: SetupAction,
    raw_state_dir: &str,
    plugin_override: Option<&Path>,
) -> Result<Value, SetupError> {
    let state_dir = state_path(raw_state_dir)?;
    let plugin_dir = plugin_root(plugin_override)?;
    let message = match action {
        SetupAction::Status => "Setup status loaded.".to_string(),
        SetupAction::Initialize => initialize(&state_dir)?,
        SetupAction::InstallTaskCommand => install_task_command(&plugin_dir)?,
        SetupAction::InstallPiObserver => install_pi_observer(&plugin_dir)?,
        SetupAction::RemoveTaskCommand => remove_managed_symlink(
            &task_destination(),
            &plugin_dir.join("bin").join("tmos-ai-task"),
            "task command",
        )?,
        SetupAction::RemovePiObserver => {
            let (dest, _) = pi_destination();
            remove_managed_symlink(
                &dest,
                &plugin_dir.join("integration").join("pi"),
                "Pi observer",
            )?
        }
        SetupAction::Finish => finish(&state_dir)?,
    };
    status(&plugin_dir, &state_dir, &message)
}
