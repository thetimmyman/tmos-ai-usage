//! Shared test helper for staging executable files without holding write FDs
//! open in the test process, preventing ETXTBSY races when sibling test threads fork.

#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

/// Create a mode-0700 temporary directory below `CARGO_TARGET_TMPDIR` so hard links
/// to compiled workspace binaries and repository launchers stay on the same filesystem.
pub fn target_tempdir() -> TempDir {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/tmp"));
    fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&base)
        .unwrap()
}

/// Stage an existing executable or launcher at `dst` via a hard link so the test
/// process never opens the target file for writing.
pub fn link_executable(src: &Path, dst: &Path) {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::hard_link(src, dst).unwrap_or_else(|e| {
        panic!(
            "hard_link {} -> {} failed: {e}",
            src.display(),
            dst.display()
        )
    });
}

/// Write a stand-in script to `dst` in a child process and wait for it to exit
/// before setting `mode`, so the test process never holds a write FD to `dst`.
pub fn write_script(dst: &Path, body: &str, mode: u32) {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"umask 077 && cat > "$1""#, "sh"])
        .arg(dst)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn script writer for {} failed: {e}", dst.display()));
    let mut stdin = child.stdin.take().unwrap();
    let write_res = stdin.write_all(body.as_bytes());
    drop(stdin);
    let out = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait script writer for {} failed: {e}", dst.display()));
    assert!(
        out.status.success(),
        "script writer failed for {}: {}",
        dst.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    write_res.unwrap_or_else(|e| panic!("write script body for {} failed: {e}", dst.display()));
    fs::set_permissions(dst, fs::Permissions::from_mode(mode)).unwrap();
}
