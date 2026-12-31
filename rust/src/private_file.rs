//! Shared private-file helpers: symlink-free path checks, bounded reads,
//! mode-0600 atomic writes with file and directory fsync, mode-0700 private
//! directories, and shared/exclusive/non-blocking `flock` locks.

use serde_json::Value;
use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use thiserror::Error;

/// Sanitized filesystem errors; never carries paths, tokens, or file contents.
#[derive(Debug, Error)]
pub enum PrivateFileError {
    #[error("file or directory not found")]
    NotFound,
    #[error("path contains a symlink component")]
    Symlink,
    #[error("file is not a regular file")]
    NotRegular,
    #[error("path is not a directory")]
    NotDirectory,
    #[error("file or directory is not owned by the current user")]
    NotOwned,
    #[error("file or directory permissions are not private")]
    UnsafePermissions,
    #[error("path ancestor has unsafe ownership or permissions")]
    UnsafeAncestor,
    #[error("file exceeds size limit")]
    TooLarge,
    #[error("resource is currently locked")]
    WouldBlock,
    #[error("path is invalid")]
    InvalidPath,
    #[error("JSON serialization failed")]
    Json,
    #[error("local filesystem operation failed")]
    Io(io::ErrorKind),
}

impl PrivateFileError {
    fn from_io(err: io::Error) -> Self {
        match err.raw_os_error() {
            Some(libc::ELOOP) => Self::Symlink,
            Some(libc::ENOTDIR) => Self::NotDirectory,
            Some(libc::EWOULDBLOCK) => Self::WouldBlock,
            _ => match err.kind() {
                io::ErrorKind::NotFound => Self::NotFound,
                io::ErrorKind::WouldBlock => Self::WouldBlock,
                kind => Self::Io(kind),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
    TryExclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Regular,
    Owned,
    Private,
    OwnerSnapshot,
}

#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl Drop for FileLock {
    /// Unlocks explicitly. A program that another thread is starting right now holds a copy of
    /// this file until its exec, and closing alone would keep the lock taken for that long.
    fn drop(&mut self) {
        // Closing the file right afterwards releases the lock too, so an error changes nothing.
        let _ = self.file.unlock();
    }
}

struct ProcessIds {
    euid: u32,
    egid: u32,
    groups: Vec<u32>,
}

fn process_ids() -> Result<ProcessIds, PrivateFileError> {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        let (mut euid, mut egid, mut groups) = (None, None, Vec::new());
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                euid = rest.split_whitespace().nth(1).and_then(|s| s.parse().ok());
            } else if let Some(rest) = line.strip_prefix("Gid:") {
                egid = rest.split_whitespace().nth(1).and_then(|s| s.parse().ok());
            } else if let Some(rest) = line.strip_prefix("Groups:") {
                groups.extend(
                    rest.split_whitespace()
                        .filter_map(|s| s.parse::<u32>().ok()),
                );
            }
        }
        if let (Some(euid), Some(egid)) = (euid, egid) {
            return Ok(ProcessIds { euid, egid, groups });
        }
    }
    let meta = tempfile::tempfile()
        .map_err(PrivateFileError::from_io)?
        .metadata()
        .map_err(PrivateFileError::from_io)?;
    Ok(ProcessIds {
        euid: meta.uid(),
        egid: meta.gid(),
        groups: Vec::new(),
    })
}

pub fn current_euid() -> Result<u32, PrivateFileError> {
    Ok(process_ids()?.euid)
}

pub fn is_executable(path: &Path) -> bool {
    let (Ok(meta), Ok(ids)) = (fs::metadata(path), process_ids()) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mode = meta.mode();
    if ids.euid == 0 {
        (mode & 0o111) != 0
    } else if meta.uid() == ids.euid {
        (mode & 0o100) != 0
    } else if meta.gid() == ids.egid || ids.groups.contains(&meta.gid()) {
        (mode & 0o010) != 0
    } else {
        (mode & 0o001) != 0
    }
}

/// Absolute lexical path collapsing `.` and `..` without following symlinks.
pub fn normalize_lexical(path: &Path) -> Result<PathBuf, PrivateFileError> {
    if path.as_os_str().is_empty() {
        return Err(PrivateFileError::InvalidPath);
    }
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(PrivateFileError::from_io)?
            .join(path)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(PrivateFileError::InvalidPath);
    }
    Ok(out)
}

/// Canonicalize the deepest existing prefix and re-append any missing tail (like `Path.resolve`).
pub fn resolve_path(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = normalize_lexical(path)?;
    if let Ok(canon) = fs::canonicalize(&abs) {
        return Ok(canon);
    }
    let mut tail = Vec::new();
    let mut cursor = abs.as_path();
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else { break };
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return Ok(canon);
        }
        cursor = parent;
    }
    Ok(abs)
}

pub fn same_resolved_path(a: &Path, b: &Path) -> bool {
    matches!((resolve_path(a), resolve_path(b)), (Ok(ra), Ok(rb)) if ra == rb)
}

/// Resolve a state directory once at program startup (allowing symlinked ancestors such
/// as `~/.local/state`), verify that no unresolved symlinks remain, and check that an
/// existing target is a real directory owned by the current user.
pub fn resolve_state_dir(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let resolved = resolve_path(path)?;
    check_no_symlinks(&resolved)?;
    match fs::symlink_metadata(&resolved) {
        Ok(_) => {
            let meta = open_dir_nofollow(&resolved)?
                .metadata()
                .map_err(PrivateFileError::from_io)?;
            if !meta.is_dir() {
                return Err(PrivateFileError::NotDirectory);
            }
            if meta.uid() != current_euid()? {
                return Err(PrivateFileError::NotOwned);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(PrivateFileError::from_io(e)),
    }
    Ok(resolved)
}

/// Resolve the parent state directory of a state file (such as a ledger or summary) while
/// keeping the final filename unresolved so leaf symlinks remain refused.
pub fn resolve_state_file(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = normalize_lexical(path)?;
    let name = abs.file_name().ok_or(PrivateFileError::InvalidPath)?;
    let parent = abs.parent().ok_or(PrivateFileError::InvalidPath)?;
    let resolved_parent = resolve_state_dir(parent)?;
    Ok(resolved_parent.join(name))
}

/// Resolve existing symlinked ancestors of an input file while preserving the leaf filename
/// unresolved so leaf symlinks remain refused by `O_NOFOLLOW` reads.
pub fn resolve_existing_parent(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = normalize_lexical(path)?;
    let name = abs.file_name().ok_or(PrivateFileError::InvalidPath)?;
    let parent = abs.parent().ok_or(PrivateFileError::InvalidPath)?;
    let resolved_parent = resolve_path(parent)?;
    check_no_symlinks(&resolved_parent)?;
    Ok(resolved_parent.join(name))
}

fn ancestor_prefixes(abs: &Path) -> Vec<PathBuf> {
    let mut parts = Vec::new();
    let mut cursor = PathBuf::new();
    for part in abs.components() {
        match part {
            Component::RootDir => cursor.push(part.as_os_str()),
            Component::Normal(s) => {
                cursor.push(s);
                parts.push(cursor.clone());
            }
            _ => {}
        }
    }
    parts
}

/// Normalize `path` and reject any symlink component or non-directory ancestor.
fn check_no_symlinks(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = normalize_lexical(path)?;
    let parts = ancestor_prefixes(&abs);
    let last = parts.len().saturating_sub(1);
    for (idx, component) in parts.iter().enumerate() {
        let meta = match fs::symlink_metadata(component) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(PrivateFileError::from_io(e)),
        };
        if meta.file_type().is_symlink() {
            return Err(PrivateFileError::Symlink);
        }
        if idx < last && !meta.is_dir() {
            return Err(PrivateFileError::NotDirectory);
        }
    }
    Ok(abs)
}

/// Check every existing ancestor component without following symlinks and reject
/// group- or world-writable non-sticky directories.
pub fn check_existing_components(
    path: &Path,
    target_must_be_owned: bool,
) -> Result<(), PrivateFileError> {
    let abs = normalize_lexical(path)?;
    let euid = current_euid()?;
    let parts = ancestor_prefixes(&abs);
    let last = parts.len().saturating_sub(1);
    for (idx, component) in parts.iter().enumerate() {
        let meta = match fs::symlink_metadata(component) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(PrivateFileError::from_io(e)),
        };
        if meta.file_type().is_symlink() {
            return Err(PrivateFileError::Symlink);
        }
        if idx == last && target_must_be_owned {
            if !meta.is_dir() || meta.uid() != euid {
                return Err(PrivateFileError::NotOwned);
            }
        } else if !meta.is_dir() {
            return Err(PrivateFileError::NotDirectory);
        }
        let mode = meta.mode();
        if meta.is_dir() && (mode & 0o022) != 0 && (mode & libc::S_ISVTX) == 0 {
            return Err(PrivateFileError::UnsafeAncestor);
        }
    }
    Ok(())
}

fn open_dir_nofollow(abs: &Path) -> Result<File, PrivateFileError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(abs)
        .map_err(PrivateFileError::from_io)
}

/// Verify an existing directory without following any symlink component.
pub fn check_dir(
    path: &Path,
    require_private: bool,
    require_owner_nonwritable: bool,
) -> Result<(), PrivateFileError> {
    let abs = check_no_symlinks(path)?;
    let meta = open_dir_nofollow(&abs)?
        .metadata()
        .map_err(PrivateFileError::from_io)?;
    if !meta.is_dir() {
        return Err(PrivateFileError::NotDirectory);
    }
    let mode = meta.permissions().mode();
    if require_private && (mode & 0o077) != 0 {
        return Err(PrivateFileError::UnsafePermissions);
    }
    if require_owner_nonwritable {
        if meta.uid() != current_euid()? {
            return Err(PrivateFileError::NotOwned);
        }
        if (mode & 0o022) != 0 {
            return Err(PrivateFileError::UnsafePermissions);
        }
    }
    Ok(())
}

/// Ensure `path` exists as a non-symlink directory (creating missing segments with mode 0700).
pub fn ensure_dir(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let target = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let abs = check_no_symlinks(target)?;
    match fs::symlink_metadata(&abs) {
        Ok(m) if m.file_type().is_symlink() => return Err(PrivateFileError::Symlink),
        Ok(m) if !m.is_dir() => return Err(PrivateFileError::NotDirectory),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&abs)
                .map_err(PrivateFileError::from_io)?;
        }
        Err(e) => return Err(PrivateFileError::from_io(e)),
    }
    let meta = open_dir_nofollow(&abs)?
        .metadata()
        .map_err(PrivateFileError::from_io)?;
    if !meta.is_dir() {
        return Err(PrivateFileError::NotDirectory);
    }
    Ok(abs)
}

/// Create `path` (and missing parents) with mode 0700; reject symlinks, non-directories,
/// and directories owned by another user, then enforce mode 0700 on the open fd.
pub fn ensure_private_dir(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = ensure_dir(path)?;
    let dir = open_dir_nofollow(&abs)?;
    let meta = dir.metadata().map_err(PrivateFileError::from_io)?;
    if !meta.is_dir() {
        return Err(PrivateFileError::NotDirectory);
    }
    if meta.uid() != current_euid()? {
        return Err(PrivateFileError::NotOwned);
    }
    dir.set_permissions(Permissions::from_mode(0o700))
        .map_err(PrivateFileError::from_io)?;
    Ok(abs)
}

/// Create `path` if absent after strict ancestor checks and verify ownership.
pub fn ensure_owned_dir(path: &Path) -> Result<PathBuf, PrivateFileError> {
    let abs = normalize_lexical(path)?;
    check_existing_components(&abs, false)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&abs)
        .map_err(PrivateFileError::from_io)?;
    check_existing_components(&abs, true)?;
    Ok(abs)
}

/// Read up to `limit` bytes from a non-symlink regular file, returning bytes and mtime seconds.
pub fn read_bounded_with_mtime(
    path: &Path,
    limit: usize,
    mode: ReadMode,
) -> Result<(Vec<u8>, f64), PrivateFileError> {
    let abs = check_no_symlinks(path)?;
    if mode == ReadMode::OwnerSnapshot {
        let parent = abs.parent().ok_or(PrivateFileError::InvalidPath)?;
        check_dir(parent, false, true)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&abs)
        .map_err(PrivateFileError::from_io)?;
    let meta = file.metadata().map_err(PrivateFileError::from_io)?;
    if !meta.is_file() {
        return Err(PrivateFileError::NotRegular);
    }
    if matches!(
        mode,
        ReadMode::Owned | ReadMode::Private | ReadMode::OwnerSnapshot
    ) && meta.uid() != current_euid()?
    {
        return Err(PrivateFileError::NotOwned);
    }
    if matches!(mode, ReadMode::Private | ReadMode::OwnerSnapshot)
        && (meta.permissions().mode() & 0o077) != 0
    {
        return Err(PrivateFileError::UnsafePermissions);
    }
    if meta.len() > limit as u64 {
        return Err(PrivateFileError::TooLarge);
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(PrivateFileError::from_io)?;
    if buf.len() > limit {
        return Err(PrivateFileError::TooLarge);
    }
    Ok((buf, mtime))
}

pub fn read_bounded(
    path: &Path,
    limit: usize,
    mode: ReadMode,
) -> Result<Vec<u8>, PrivateFileError> {
    read_bounded_with_mtime(path, limit, mode).map(|(b, _)| b)
}

pub fn read_private_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, PrivateFileError> {
    read_bounded(path, limit, ReadMode::Private)
}

/// Read up to `len` leading bytes from a non-symlink regular file without rejecting larger files.
pub fn read_prefix(path: &Path, len: usize) -> Result<Vec<u8>, PrivateFileError> {
    let abs = check_no_symlinks(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&abs)
        .map_err(PrivateFileError::from_io)?;
    if !file
        .metadata()
        .map_err(PrivateFileError::from_io)?
        .is_file()
    {
        return Err(PrivateFileError::NotRegular);
    }
    let mut buf = Vec::with_capacity(len);
    file.take(len as u64)
        .read_to_end(&mut buf)
        .map_err(PrivateFileError::from_io)?;
    Ok(buf)
}

fn prepare_temp(
    path: &Path,
    bytes: &[u8],
) -> Result<(PathBuf, File, tempfile::NamedTempFile), PrivateFileError> {
    let abs = check_no_symlinks(path)?;
    match fs::symlink_metadata(&abs) {
        Ok(m) if m.file_type().is_symlink() => return Err(PrivateFileError::Symlink),
        Ok(m) if !m.is_file() => return Err(PrivateFileError::NotRegular),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(PrivateFileError::from_io(e)),
    }
    let parent = abs.parent().ok_or(PrivateFileError::InvalidPath)?;
    ensure_dir(parent)?;
    let parent_dir = open_dir_nofollow(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".tmos-")
        .suffix(".tmp")
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .map_err(PrivateFileError::from_io)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))
        .map_err(PrivateFileError::from_io)?;
    tmp.write_all(bytes).map_err(PrivateFileError::from_io)?;
    tmp.flush().map_err(PrivateFileError::from_io)?;
    tmp.as_file()
        .sync_all()
        .map_err(PrivateFileError::from_io)?;
    Ok((abs, parent_dir, tmp))
}

/// Atomically replace `path` with mode-0600 `bytes` (temp in same dir, fsync file, rename, fsync dir).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PrivateFileError> {
    let (abs, parent_dir, tmp) = prepare_temp(path, bytes)?;
    tmp.persist(&abs)
        .map_err(|e| PrivateFileError::from_io(e.error))?;
    parent_dir.sync_all().map_err(PrivateFileError::from_io)
}

pub fn write_json_atomic(path: &Path, value: &Value, pretty: bool) -> Result<(), PrivateFileError> {
    let mut bytes = if pretty {
        serde_json::to_vec_pretty(value).map_err(|_| PrivateFileError::Json)?
    } else {
        serde_json::to_vec(value).map_err(|_| PrivateFileError::Json)?
    };
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

/// Atomically create a new mode-0600 file without clobbering an existing one.
pub fn write_immutable_atomic(path: &Path, bytes: &[u8]) -> Result<bool, PrivateFileError> {
    let (abs, parent_dir, tmp) = prepare_temp(path, bytes)?;
    match tmp.persist_noclobber(&abs) {
        Ok(_) => {
            parent_dir.sync_all().map_err(PrivateFileError::from_io)?;
            Ok(true)
        }
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(PrivateFileError::from_io(e.error)),
    }
}

/// Open/create a mode-0600 non-symlink lock file owned by the current user and lock it via `flock`.
pub fn lock_file(path: &Path, mode: LockMode) -> Result<FileLock, PrivateFileError> {
    let abs = check_no_symlinks(path)?;
    let parent = abs.parent().ok_or(PrivateFileError::InvalidPath)?;
    ensure_dir(parent)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&abs)
        .map_err(PrivateFileError::from_io)?;
    let meta = file.metadata().map_err(PrivateFileError::from_io)?;
    if !meta.is_file() {
        return Err(PrivateFileError::NotRegular);
    }
    if meta.uid() != current_euid()? {
        return Err(PrivateFileError::NotOwned);
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        return Err(PrivateFileError::UnsafePermissions);
    }
    match mode {
        LockMode::Shared => file.lock_shared().map_err(PrivateFileError::from_io)?,
        LockMode::Exclusive => file.lock().map_err(PrivateFileError::from_io)?,
        LockMode::TryExclusive => file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => PrivateFileError::WouldBlock,
            TryLockError::Error(e) => PrivateFileError::from_io(e),
        })?,
    }
    Ok(FileLock { file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn bounded_read_accepts_empty_and_limit_and_rejects_limit_plus_one() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.dat");
        fs::write(&empty, b"").unwrap();
        assert_eq!(read_bounded(&empty, 0, ReadMode::Regular).unwrap(), b"");

        let path = dir.path().join("sample.dat");
        fs::write(&path, b"1234").unwrap();
        assert_eq!(read_bounded(&path, 4, ReadMode::Regular).unwrap(), b"1234");
        assert!(matches!(
            read_bounded(&path, 3, ReadMode::Regular),
            Err(PrivateFileError::TooLarge)
        ));
    }

    #[test]
    fn read_write_and_lock_refuse_symlink_in_leaf_or_intermediate_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real_sub = dir.path().join("real-sub");
        ensure_private_dir(&real_sub).unwrap();
        let real_file = real_sub.join("data.json");
        write_atomic(&real_file, b"{}").unwrap();

        // Intermediate symlink directory below state dir is refused on read, write, lock, mkdir.
        let link_sub = dir.path().join("link-sub");
        symlink(&real_sub, &link_sub).unwrap();
        assert!(matches!(
            read_private_bounded(&link_sub.join("data.json"), 64),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            write_atomic(&link_sub.join("other.json"), b"{}"),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            lock_file(&link_sub.join("test.lock"), LockMode::Exclusive),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            ensure_private_dir(&link_sub.join("nested")),
            Err(PrivateFileError::Symlink)
        ));

        // Leaf symlink is also refused.
        let link_file = dir.path().join("link.json");
        symlink(&real_file, &link_file).unwrap();
        assert!(matches!(
            read_private_bounded(&link_file, 64),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            write_atomic(&link_file, b"{}"),
            Err(PrivateFileError::Symlink)
        ));
        assert!(matches!(
            lock_file(&link_file, LockMode::Exclusive),
            Err(PrivateFileError::Symlink)
        ));
    }

    #[test]
    fn private_reads_and_locks_enforce_0600_and_directories_enforce_0700() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("private");
        ensure_private_dir(&sub).unwrap();
        assert_eq!(
            fs::symlink_metadata(&sub).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(matches!(
            read_bounded(&sub, 64, ReadMode::Regular),
            Err(PrivateFileError::NotRegular)
        ));

        let target = sub.join("state.json");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        write_atomic(&target, b"second").unwrap();
        assert_eq!(read_private_bounded(&target, 64).unwrap(), b"second");

        fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_private_bounded(&target, 64),
            Err(PrivateFileError::UnsafePermissions)
        ));
        assert!(matches!(
            lock_file(&target, LockMode::Exclusive),
            Err(PrivateFileError::UnsafePermissions)
        ));

        let imm = sub.join("evidence");
        assert!(write_immutable_atomic(&imm, b"orig").unwrap());
        assert!(!write_immutable_atomic(&imm, b"other").unwrap());
        assert_eq!(read_private_bounded(&imm, 64).unwrap(), b"orig");
    }

    #[test]
    fn shared_exclusive_and_try_exclusive_locks_coordinate() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("coord.lock");
        let s1 = lock_file(&lock_path, LockMode::Shared).unwrap();
        let s2 = lock_file(&lock_path, LockMode::Shared).unwrap();
        assert!(matches!(
            lock_file(&lock_path, LockMode::TryExclusive),
            Err(PrivateFileError::WouldBlock)
        ));
        drop((s1, s2));
        let ex = lock_file(&lock_path, LockMode::TryExclusive).unwrap();
        assert!(matches!(
            lock_file(&lock_path, LockMode::TryExclusive),
            Err(PrivateFileError::WouldBlock)
        ));
        drop(ex);
        let _ex2 = lock_file(&lock_path, LockMode::Exclusive).unwrap();
    }

    #[test]
    fn check_existing_components_rejects_symlink_and_group_writable_ancestors() {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let shared = dir.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            check_existing_components(&shared.join("child"), false),
            Err(PrivateFileError::UnsafeAncestor)
        ));
    }
}
