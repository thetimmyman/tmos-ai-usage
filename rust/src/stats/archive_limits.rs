//! Cache only a deterministic decode refusal. A hit still flows through the
//! incomplete-history path, never through the shared successful-token cache.
use super::{CodexReadError, FileContribution, MAX_ROLLOUT_BYTES, MAX_ROLLOUT_LINE_BYTES};
use crate::schema::{read_json, write_private_json_atomic};
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

type Stamp = (u64, u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    if path.extension()? != "zst" {
        return None;
    }
    let m = path.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    Some((
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}
#[cfg(not(unix))]
fn stamp(_: &Path) -> Option<Stamp> {
    None
}

pub(super) struct ArchiveLimits {
    path: PathBuf,
    day: i64,
    previous: BTreeSet<Stamp>,
    current: BTreeSet<Stamp>,
}

impl ArchiveLimits {
    pub(super) fn load(state: &Path, day: i64) -> Self {
        let path = state.join("codex-archive-limits-v1.json");
        let previous = read_json(&path)
            .filter(|v| {
                v["day"] == day
                    && v["bytes"] == MAX_ROLLOUT_BYTES
                    && v["line"] == MAX_ROLLOUT_LINE_BYTES
            })
            .and_then(|mut v| v.get_mut("files").map(serde_json::Value::take))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Self {
            path,
            day,
            previous,
            current: BTreeSet::new(),
        }
    }

    pub(super) fn read(
        &mut self,
        path: &Path,
        decode: impl FnOnce() -> Result<FileContribution, CodexReadError>,
    ) -> Result<FileContribution, CodexReadError> {
        let Some(before) = stamp(path) else {
            return decode();
        };
        if self.previous.contains(&before) {
            self.current.insert(before);
            return Err(CodexReadError::DecodeLimit);
        }
        let result = decode();
        if matches!(result, Err(CodexReadError::DecodeLimit)) && stamp(path) == Some(before) {
            self.current.insert(before);
        }
        result
    }

    pub(super) fn save(self) {
        if self.current != self.previous {
            let doc = json!({"day":self.day,"bytes":MAX_ROLLOUT_BYTES,"line":MAX_ROLLOUT_LINE_BYTES,"files":self.current});
            let _ = write_private_json_atomic(&doc, &self.path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use CodexReadError::{DecodeLimit, Io, ZstdNotFound};

    #[test]
    fn stable_limits_repeat_the_error_without_a_second_decode() {
        let state = tempdir().unwrap();
        let path = state.path().join("sample.jsonl.zst");
        fs::write(&path, "sample").unwrap();
        let mut limits = ArchiveLimits::load(state.path(), 1);
        assert!(matches!(
            limits.read(&path, || Err(DecodeLimit)),
            Err(DecodeLimit)
        ));
        limits.save();
        let mut limits = ArchiveLimits::load(state.path(), 1);
        assert!(matches!(
            limits.read(&path, || panic!("decoded again")),
            Err(DecodeLimit)
        ));
        limits.save();

        // Replace with a different file of the same size.
        let mut limits = ArchiveLimits::load(state.path(), 1);
        let next = state.path().join("next");
        fs::write(&next, "edited").unwrap();
        fs::rename(next, &path).unwrap();
        assert!(limits
            .read(&path, || Ok(FileContribution::default()))
            .is_ok());
        limits.save();
        assert!(ArchiveLimits::load(state.path(), 1).previous.is_empty());
    }

    #[test]
    fn transient_failures_and_inflight_changes_are_retried() {
        let state = tempdir().unwrap();
        let path = state.path().join("sample.jsonl.zst");
        fs::write(&path, "sample").unwrap();
        let mut limits = ArchiveLimits::load(state.path(), 1);
        for error in [Io, ZstdNotFound] {
            assert!(limits.read(&path, || Err(error)).is_err());
        }
        assert!(matches!(
            limits.read(&path, || {
                fs::write(&path, "changed").unwrap();
                Err(DecodeLimit)
            }),
            Err(DecodeLimit)
        ));
        assert!(limits.current.is_empty());
        assert!(limits
            .read(&path, || Ok(FileContribution::default()))
            .is_ok());
    }

    #[test]
    fn a_new_day_or_invalid_state_retries_the_archive() {
        let state = tempdir().unwrap();
        let path = state.path().join("sample.jsonl.zst");
        fs::write(&path, "sample").unwrap();
        let mut limits = ArchiveLimits::load(state.path(), 1);
        assert!(matches!(
            limits.read(&path, || Err(DecodeLimit)),
            Err(DecodeLimit)
        ));
        let cache = limits.path.clone();
        limits.save();
        let mut tomorrow = ArchiveLimits::load(state.path(), 2);
        assert!(tomorrow
            .read(&path, || Ok(FileContribution::default()))
            .is_ok());
        fs::write(cache, "invalid").unwrap();
        assert!(ArchiveLimits::load(state.path(), 1).previous.is_empty());
    }
}
