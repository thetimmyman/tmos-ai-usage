//! Project private normalized request records without retaining unrelated fields.
//! The caller holds the ingestion lock and owns atomic replacement of stale summaries.
use crate::private_file::read_private_bounded;
use crate::report::request_log::{summarize, MAX_IMPORT_BYTES};
use serde_json::Value;
use std::path::Path;

pub enum Publication {
    Current,
    Replace(Value),
}

pub fn reconcile(directory: &Path) -> Option<Publication> {
    let raw =
        read_private_bounded(&directory.join("request-ledger.json"), MAX_IMPORT_BYTES).ok()?;
    let ledger: Value = serde_json::from_slice(&raw).ok()?;
    let report = summarize(&ledger).ok()?;
    let existing = read_private_bounded(&directory.join("request-summary.json"), MAX_IMPORT_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    Some(if existing.as_ref() == Some(&report) {
        Publication::Current
    } else {
        Publication::Replace(report)
    })
}
