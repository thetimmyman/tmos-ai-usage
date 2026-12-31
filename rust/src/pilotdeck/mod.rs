//! Import PilotDeck gateway and egress logs into a private, deduplicated JSON ledger
//! and dashboard summary.

pub mod digest;
pub mod model;
pub mod parse;

pub use digest::{compute_record_hash, log_key};
pub use model::{
    CallType, Ledger, LedgerRecord, ModelSource, Outcome, ParserCounts, PilotDeckError, Rejection,
    RejectionCode, Role, SourceEntry, Tokens, APP, COVERAGE_SCOPE, HIDDEN_WINDOW_MS,
    MATCH_WINDOW_MS, MAX_LEDGER_BYTES, MAX_LINE_BYTES, MAX_REPORTED_REJECTIONS, RECEIPT_NOTE,
    SCHEMA_VERSION, SUMMARY_NOTE,
};
pub use parse::{with_offsets, ParseOptions, ParseOutput, PilotDeckParser};

use crate::private_file::{
    lock_file, read_private_bounded, resolve_path, write_atomic, LockMode, PrivateFileError,
};
use crate::schema::is_hex64;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn lock_path_for(ledger_path: &Path) -> PathBuf {
    let mut name = OsString::from(ledger_path.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

/// Merge one import's sources and rows into `ledger`, dropping superseded source rows and
/// replacing provisional rows (`final_event_missing = true`) with their terminal event.
pub fn merge(
    ledger: Ledger,
    sources: Vec<SourceEntry>,
    records: Vec<LedgerRecord>,
) -> Result<Ledger, PilotDeckError> {
    if ledger.schema_version != SCHEMA_VERSION || ledger.app != APP {
        return Err(PilotDeckError::UnsupportedLedger);
    }
    if sources.is_empty() {
        return Err(PilotDeckError::MissingSources);
    }
    let superseded: HashSet<&str> = sources
        .iter()
        .flat_map(|s| s.supersedes.iter().map(String::as_str))
        .collect();
    let mut by_key: HashMap<(String, String), LedgerRecord> = HashMap::new();
    let existing = ledger
        .records
        .into_iter()
        .filter(|r| !superseded.contains(r.source_sha256.as_str()));

    for record in existing.chain(records) {
        if record.app != APP {
            return Err(PilotDeckError::InvalidLedgerRecord(
                "ledger record is not a pilotdeck call",
            ));
        }
        if record.session_id.is_empty() || !is_hex64(&record.call_hash) {
            return Err(PilotDeckError::InvalidLedgerRecord(
                "ledger record has invalid key",
            ));
        }
        if !is_hex64(&record.source_sha256) {
            return Err(PilotDeckError::InvalidLedgerRecord(
                "ledger record has invalid source digest",
            ));
        }
        if record.record_hash != compute_record_hash(&record) {
            return Err(PilotDeckError::InvalidLedgerRecord(
                "ledger record hash mismatch",
            ));
        }
        let key = (record.session_id.clone(), record.call_hash.clone());
        match by_key.get(&key) {
            None => {
                by_key.insert(key, record);
            }
            Some(prev) if prev.record_hash == record.record_hash => {}
            Some(prev) if prev.final_event_missing && !record.final_event_missing => {
                by_key.insert(key, record);
            }
            Some(_) => return Err(PilotDeckError::ConflictingObservation),
        }
    }

    let mut source_map: BTreeMap<String, SourceEntry> = ledger
        .sources
        .into_iter()
        .map(|s| (s.source_key.clone(), s))
        .collect();
    for source in sources {
        source_map.insert(source.source_key.clone(), source);
    }
    Ok(Ledger {
        schema_version: SCHEMA_VERSION,
        app: APP.to_string(),
        sources: source_map.into_values().collect(),
        records: with_offsets(by_key.into_values().collect()),
    })
}

fn nonzero_sum(values: impl Iterator<Item = u64>) -> Option<u64> {
    let total = values.fold(0u64, u64::saturating_add);
    (total > 0).then_some(total)
}

/// Produce the dashboard-shaped summary of the whole ledger.
pub fn summarize(records: &[LedgerRecord], sources: &[SourceEntry]) -> Value {
    let sessions: BTreeSet<&str> = records.iter().map(|r| r.session_id.as_str()).collect();
    let observed: Vec<&LedgerRecord> = records.iter().filter(|r| r.tokens_observed).collect();
    let calls_by_type: BTreeMap<&str, usize> = CallType::ALL
        .into_iter()
        .map(|ct| {
            (
                ct.as_str(),
                records.iter().filter(|r| r.call_type == ct).count(),
            )
        })
        .collect();
    json!({
        "schema_version": SCHEMA_VERSION,
        "app": APP,
        "coverage": {
            "complete": false,
            "sessions": sessions.len(),
            "sources": sources.len(),
            "contains_truncated_source": sources.iter().any(|s| s.truncated),
            "first_started_at_ms": records.iter().map(|r| r.started_at_ms).min(),
            "last_started_at_ms": records.iter().map(|r| r.started_at_ms).max(),
        },
        "totals": {
            "records": records.len(),
            "calls_by_type": calls_by_type,
            "hidden_calls": records.iter().filter(|r| r.call_type.is_hidden()).count(),
            "input_tokens": {
                "sum": nonzero_sum(observed.iter().filter_map(|r| r.input_tokens)),
                "known_rows": observed.iter().filter(|r| r.input_tokens.is_some()).count(),
            },
            "output_tokens": {
                "sum": nonzero_sum(observed.iter().filter_map(|r| r.output_tokens)),
                "known_rows": observed.iter().filter(|r| r.output_tokens.is_some()).count(),
            },
            "rows_without_tokens": records.len().saturating_sub(observed.len()),
        },
        "note": SUMMARY_NOTE,
    })
}

#[derive(Default)]
struct ImportDelta {
    added: usize,
    known: usize,
    replaced: usize,
    unchanged_sources: usize,
    retracted: usize,
}

fn tally(
    records: &[LedgerRecord],
    sources: &[SourceEntry],
    rejections: &[Rejection],
    unattributed: &[Rejection],
    counts: &ParserCounts,
    delta: ImportDelta,
) -> Value {
    let mut hidden_calls = BTreeMap::new();
    let mut tokens_by_call_type = BTreeMap::new();
    let mut by_type_count: HashMap<CallType, usize> = HashMap::new();
    for ct in CallType::ALL {
        let group: Vec<&LedgerRecord> = records.iter().filter(|r| r.call_type == ct).collect();
        by_type_count.insert(ct, group.len());
        tokens_by_call_type.insert(
            ct.as_str(),
            json!({
                "input_tokens": nonzero_sum(group.iter().filter_map(|r| r.input_tokens)),
                "output_tokens": nonzero_sum(group.iter().filter_map(|r| r.output_tokens)),
                "tokens_observed_rows": group.iter().filter(|r| r.tokens_observed).count(),
            }),
        );
        if ct.is_hidden() {
            hidden_calls.insert(ct.as_str(), group.len());
        }
    }
    let mut rejections_by_code = BTreeMap::new();
    for rej in rejections {
        *rejections_by_code
            .entry(rej.code.as_str())
            .or_insert(0usize) += 1;
    }
    let observed: Vec<&LedgerRecord> = records.iter().filter(|r| r.tokens_observed).collect();
    json!({
        "schema_version": SCHEMA_VERSION,
        "app": APP,
        "receipt": {
            "lines_processed": counts.lines,
            "lines_blank": counts.blank,
            "lines_control": counts.control,
            "lines_rejected": rejections.len(),
            "rejections_by_code": rejections_by_code,
            "sources_read": counts.sources_read,
            "sources_unchanged": delta.unchanged_sources,
            "sources_truncated": counts.sources_truncated,
            "records_in_ledger": records.len(),
            "records_new": delta.added,
            "records_known": delta.known,
            "records_replaced": delta.replaced,
            "records_retracted": delta.retracted,
            "user_turns": by_type_count.get(&CallType::UserDirect).copied().unwrap_or(0),
            "hidden_calls_detected": records.iter().filter(|r| r.call_type.is_hidden()).count(),
            "hidden_calls": hidden_calls,
            "subagent_calls": by_type_count.get(&CallType::SubagentCall).copied().unwrap_or(0),
            "egress_requests": counts.egress_requests,
            "egress_matched_to_gateway": counts.egress_matched,
            "egress_unattributed": unattributed.len(),
            "labelled_user_direct": counts.labelled_user_direct,
            "turns_without_usage": counts.turns_without_usage,
            "input_tokens": nonzero_sum(observed.iter().filter_map(|r| r.input_tokens)),
            "output_tokens": nonzero_sum(observed.iter().filter_map(|r| r.output_tokens)),
            "tokens_by_call_type": tokens_by_call_type,
            "rows_without_tokens": records.len().saturating_sub(observed.len()),
            "rows_without_model": records.iter().filter(|r| r.model.is_none()).count(),
            "hidden_calls_unlabelled": counts.unlabelled_calls,
        },
        "rejections": rejections.get(..rejections.len().min(MAX_REPORTED_REJECTIONS)).unwrap_or(&[]),
        "unattributed": unattributed.get(..unattributed.len().min(MAX_REPORTED_REJECTIONS)).unwrap_or(&[]),
        "coverage": {
            "complete": false,
            "scope": COVERAGE_SCOPE,
            "hidden_call_tokens_observable": false,
            "contains_truncated_source": counts.sources_truncated > 0,
        },
        "note": RECEIPT_NOTE,
        "ledger": summarize(records, sources),
    })
}

pub fn write_private_document<T: serde::Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), PilotDeckError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|_| PilotDeckError::Serialize)?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)?;
    Ok(())
}

pub fn import_file(
    log_path: &Path,
    ledger_path: &Path,
    options: ParseOptions,
    strict: bool,
) -> Result<Value, PilotDeckError> {
    import_paths(&[log_path.to_path_buf()], ledger_path, options, strict)
}

pub fn import_paths(
    log_paths: &[PathBuf],
    ledger_path: &Path,
    options: ParseOptions,
    strict: bool,
) -> Result<Value, PilotDeckError> {
    let resolved_ledger = resolve_path(ledger_path)?;
    for path in log_paths {
        if resolve_path(path)? == resolved_ledger {
            return Err(PilotDeckError::OverwriteSourceLog);
        }
    }
    let _lock = lock_file(&lock_path_for(ledger_path), LockMode::Exclusive)?;

    let mut ledger = match read_private_bounded(ledger_path, MAX_LEDGER_BYTES) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| PilotDeckError::InvalidLedgerJson)?
        }
        Err(PrivateFileError::NotFound) => Ledger::empty(),
        Err(err) => return Err(PilotDeckError::PrivateFile(err)),
    };
    if ledger.schema_version != SCHEMA_VERSION || ledger.app != APP {
        return Err(PilotDeckError::UnsupportedLedger);
    }

    let mut parser = PilotDeckParser::new(options);
    for path in log_paths {
        parser.read_file(path)?;
    }
    let mut output = parser.finish();
    if strict {
        if let Some(first) = output.rejections.first() {
            let codes: BTreeSet<&str> = output.rejections.iter().map(|r| r.code.as_str()).collect();
            return Err(PilotDeckError::StrictRejected {
                code: first.code,
                codes: codes.into_iter().collect::<Vec<_>>().join(", "),
            });
        }
    }

    let current: HashMap<String, SourceEntry> = ledger
        .sources
        .iter()
        .map(|s| (s.source_key.clone(), s.clone()))
        .collect();
    let stale_count = output
        .sources
        .iter()
        .filter(|s| {
            current.get(&s.source_key).map(|p| p.sha256.as_str()) != Some(s.sha256.as_str())
        })
        .count();
    let mut delta = ImportDelta {
        unchanged_sources: output.sources.len().saturating_sub(stale_count),
        ..ImportDelta::default()
    };

    if stale_count > 0 {
        let before: HashMap<(String, String), String> = ledger
            .records
            .iter()
            .map(|r| {
                (
                    (r.session_id.clone(), r.call_hash.clone()),
                    r.record_hash.clone(),
                )
            })
            .collect();
        let mut superseded_hashes = HashSet::new();
        for entry in &mut output.sources {
            if let Some(prev) = current.get(&entry.source_key) {
                entry.supersedes = prev.supersedes.clone();
                entry.supersedes.push(prev.sha256.clone());
                superseded_hashes.insert(prev.sha256.clone());
            }
        }
        let superseded_keys: HashSet<(String, String)> = ledger
            .records
            .iter()
            .filter(|r| superseded_hashes.contains(&r.source_sha256))
            .map(|r| (r.session_id.clone(), r.call_hash.clone()))
            .collect();

        ledger = merge(ledger, output.sources, output.records)?;

        let after: HashMap<(String, String), String> = ledger
            .records
            .iter()
            .map(|r| {
                (
                    (r.session_id.clone(), r.call_hash.clone()),
                    r.record_hash.clone(),
                )
            })
            .collect();
        delta.added = after.keys().filter(|k| !before.contains_key(*k)).count();
        delta.replaced = after
            .iter()
            .filter(|(k, h)| before.get(*k).is_some_and(|p| p != *h))
            .count();
        delta.known = after
            .iter()
            .filter(|(k, h)| before.get(*k).is_some_and(|p| p == *h))
            .count();
        delta.retracted = superseded_keys
            .iter()
            .filter(|k| !after.contains_key(*k))
            .count();
        write_private_document(ledger_path, &ledger)?;
    }

    Ok(tally(
        &ledger.records,
        &ledger.sources,
        &output.rejections,
        &output.unattributed,
        &output.counts,
        delta,
    ))
}

pub fn validate_summary_target(
    summary_path: &Path,
    ledger_path: &Path,
    log_paths: &[PathBuf],
) -> Result<(), PilotDeckError> {
    let resolved_summary = resolve_path(summary_path)?;
    if resolved_summary == resolve_path(ledger_path)? {
        return Err(PilotDeckError::OverwriteSummary);
    }
    for log in log_paths {
        if resolved_summary == resolve_path(log)? {
            return Err(PilotDeckError::OverwriteSummary);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::fs::MetadataExt;

    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("collector")
            .join("fixtures")
            .join("pilotdeck")
    }

    fn jsonl(records: &[Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for rec in records {
            out.extend_from_slice(rec.to_string().as_bytes());
            out.push(b'\n');
        }
        out
    }

    fn parse_bytes(bytes: &[u8], options: ParseOptions) -> ParseOutput {
        let mut parser = PilotDeckParser::new(options);
        parser
            .read_stream(Cursor::new(bytes), "inline", None)
            .unwrap();
        parser.finish()
    }

    fn parse_fixture(name: &str, options: ParseOptions) -> ParseOutput {
        let bytes = fs::read(fixtures_dir().join(name)).unwrap();
        parse_bytes(&bytes, options)
    }

    fn turn_event(
        run: &str,
        session: Option<&str>,
        at: &str,
        input: u64,
        output: u64,
        is_final: bool,
        finish: &str,
    ) -> Value {
        let mut rec = json!({
            "at": at, "kind": "event", "seq": 0, "final": is_final,
            "event": {"type": "turn_completed", "runId": run, "finishReason": finish,
                      "usage": {"inputTokens": input, "outputTokens": output}},
        });
        if let Some(s) = session {
            rec["sessionKey"] = json!(s);
        }
        rec
    }

    fn egress_event(at: &str, label: Option<&str>, port: i64) -> Value {
        let mut rec =
            json!({"at": at, "port": port, "method": "POST", "path": "/v1/chat/completions"});
        if let Some(l) = label {
            rec["call_type"] = json!(l);
        }
        rec
    }

    fn by_type(rows: &[LedgerRecord], ct: CallType) -> Vec<&LedgerRecord> {
        rows.iter().filter(|r| r.call_type == ct).collect()
    }

    #[test]
    fn user_turns_and_hidden_calls_in_fixture_are_all_captured() {
        let out = parse_fixture("session-alpha.jsonl", ParseOptions::default());
        assert!(out.rejections.is_empty());
        assert_eq!(out.records.len(), 9);
        let turns = by_type(&out.records, CallType::UserDirect);
        let pairs: Vec<_> = turns
            .iter()
            .map(|r| (r.input_tokens, r.output_tokens))
            .collect();
        assert_eq!(pairs, vec![(Some(1280), Some(340)), (Some(640), Some(12))]);
        assert!(turns
            .iter()
            .all(|r| r.model.as_deref() == Some("synthetic-model")));
        assert_eq!(by_type(&out.records, CallType::MemoryFetch).len(), 3);
        assert_eq!(by_type(&out.records, CallType::TitleGeneration).len(), 1);
        assert_eq!(by_type(&out.records, CallType::JudgeEvaluation).len(), 1);
        assert_eq!(by_type(&out.records, CallType::HiddenCall).len(), 1);
        assert_eq!(out.counts.egress_requests - out.counts.egress_matched, 6);
        assert_eq!(turns[0].duration_ms, Some(19_906));
        assert_eq!(turns[0].model_source, Some(ModelSource::Gateway));

        let judge = by_type(&out.records, CallType::JudgeEvaluation)[0];
        assert!(!judge.tokens_observed);
        assert_eq!(judge.model.as_deref(), Some("synthetic-judge-model"));
        assert_eq!(judge.model_source, Some(ModelSource::Driver));

        let sub = by_type(&out.records, CallType::SubagentCall)[0];
        assert_eq!(sub.subagent_type.as_deref(), Some("explore"));
        assert_eq!(sub.duration_ms, Some(9_000));
        assert!(!sub.tokens_observed);

        assert!(!serde_json::to_string(&out.records)
            .unwrap()
            .contains("SYNTHETIC-SECRET-NEVER-PROJECTED"));
        let offsets: Vec<u64> = out.records.iter().map(|r| r.session_offset_ms).collect();
        assert!(offsets.windows(2).all(|w| w[0] <= w[1]) && offsets[0] == 0);
        for row in &out.records {
            assert_eq!(row.record_hash, compute_record_hash(row));
            assert_eq!(row.source_sha256.len(), 64);
        }
    }

    #[test]
    fn reimporting_same_log_or_copy_is_idempotent_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("pilotdeck-ledger.json");
        let alpha = fixtures_dir().join("session-alpha.jsonl");

        let first = import_file(&alpha, &ledger, ParseOptions::default(), false).unwrap();
        let saved = fs::read(&ledger).unwrap();
        assert_eq!(fs::symlink_metadata(&ledger).unwrap().mode() & 0o777, 0o600);
        assert_eq!(first["receipt"]["records_new"], 9);
        assert_eq!(first["receipt"]["input_tokens"], 2010);
        assert_eq!(first["receipt"]["output_tokens"], 360);
        assert_eq!(first["receipt"]["lines_processed"], 30);

        let second = import_file(&alpha, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(second["receipt"]["records_new"], 0);
        assert_eq!(second["receipt"]["records_known"], 0);
        assert_eq!(second["receipt"]["sources_unchanged"], 1);
        assert_eq!(fs::read(&ledger).unwrap(), saved);

        let copy = dir.path().join("renamed-copy.jsonl");
        fs::copy(&alpha, &copy).unwrap();
        let copied = import_file(&copy, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(copied["receipt"]["records_new"], 0);
        assert_eq!(copied["receipt"]["records_known"], 9);
        assert_eq!(copied["ledger"]["coverage"]["sources"], 2);
    }

    #[test]
    fn appended_log_replaces_provisional_and_retracts_overturned_judgements() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.json");
        let log = dir.path().join("growing.jsonl");

        let mut head = vec![
            json!({"at":"2026-04-12T10:00:00.000Z","kind":"event","sessionKey":"sess-grow","seq":0,"final":false,"event":{"type":"turn_started","runId":"run-g"}}),
            turn_event(
                "run-g",
                Some("sess-grow"),
                "2026-04-12T10:00:02.000Z",
                50,
                5,
                false,
                "completed",
            ),
            egress_event("2026-04-12T10:00:01.020Z", None, 9940),
        ];
        fs::write(&log, jsonl(&head)).unwrap();
        let first = import_file(&log, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(first["receipt"]["records_new"], 2);
        assert_eq!(first["receipt"]["hidden_calls_detected"], 1);

        head.insert(
            1,
            json!({"at":"2026-04-12T10:00:01.000Z","kind":"event","sessionKey":"sess-grow","seq":1,"final":false,"event":{"type":"model_request_started","model":"m-1","provider":"p-1","runId":"run-g"}}),
        );
        head.push(turn_event(
            "run-g",
            Some("sess-grow"),
            "2026-04-12T10:00:02.100Z",
            50,
            5,
            true,
            "completed",
        ));
        fs::write(&log, jsonl(&head)).unwrap();
        let second = import_file(&log, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(second["receipt"]["records_retracted"], 1);
        assert_eq!(second["receipt"]["records_replaced"], 1);
        assert_eq!(second["receipt"]["egress_matched_to_gateway"], 1);
        let stored: Ledger = serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
        assert_eq!(stored.records.len(), 1);
        assert!(!stored.records[0].final_event_missing);
    }

    #[test]
    fn conflicting_content_on_one_key_and_ledger_overwrite_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.json");
        let alpha = fixtures_dir().join("session-alpha.jsonl");
        import_file(&alpha, &ledger, ParseOptions::default(), false).unwrap();

        let conflict = dir.path().join("conflict.jsonl");
        fs::write(
            &conflict,
            jsonl(&[
                json!({"at":"2026-01-15T10:00:00.000Z","kind":"event","sessionKey":"session-alpha","seq":0,"final":false,"event":{"type":"turn_started","runId":"run-alpha-1"}}),
                turn_event("run-alpha-1", Some("session-alpha"), "2026-01-15T10:00:05.000Z", 99_999, 99_999, true, "completed"),
            ]),
        )
        .unwrap();
        assert!(matches!(
            import_file(&conflict, &ledger, ParseOptions::default(), false),
            Err(PilotDeckError::ConflictingObservation)
        ));
        assert!(matches!(
            import_file(&alpha, &alpha, ParseOptions::default(), false),
            Err(PilotDeckError::OverwriteSourceLog)
        ));
    }

    #[test]
    fn truncated_and_corrupt_lines_are_classified_and_strict_refuses_import() {
        let out = parse_fixture("session-truncated.jsonl", ParseOptions::default());
        let by_line: HashMap<usize, RejectionCode> =
            out.rejections.iter().map(|r| (r.line, r.code)).collect();
        assert_eq!(by_line.get(&5), Some(&RejectionCode::InvalidJson));
        assert_eq!(by_line.get(&6), Some(&RejectionCode::NotAnObject));
        assert_eq!(by_line.get(&7), Some(&RejectionCode::MissingTimestamp));
        assert_eq!(by_line.get(&8), Some(&RejectionCode::InvalidUsage));
        assert_eq!(by_line.get(&9), Some(&RejectionCode::UnsupportedRecord));
        assert_eq!(by_line.get(&11), Some(&RejectionCode::TruncatedJsonAtEof));
        assert_eq!(out.rejections.len(), 6);
        assert_eq!(out.records.len(), 1);

        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.json");
        let truncated = fixtures_dir().join("session-truncated.jsonl");
        let err = import_file(&truncated, &ledger, ParseOptions::default(), true).unwrap_err();
        assert!(err.to_string().contains("TRUNCATED_JSON_AT_EOF"));
        assert!(!ledger.exists());

        let report = import_file(&truncated, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(report["receipt"]["sources_truncated"], 1);
        assert_eq!(report["coverage"]["contains_truncated_source"], true);
        assert_eq!(
            report["ledger"]["coverage"]["contains_truncated_source"],
            true
        );
    }

    #[test]
    fn edges_empty_bad_utf8_over_limit_naive_timestamp_and_session_conflicts() {
        for payload in [b"".as_slice(), b"\n\n \n", b"\xff\xfe\n", b"not json\n"] {
            assert!(parse_bytes(payload, ParseOptions::default())
                .records
                .is_empty());
        }
        assert_eq!(
            parse_bytes(b"\xff\xfe\n", ParseOptions::default()).rejections[0].code,
            RejectionCode::InvalidJson
        );
        let line = format!(
            "{}\n",
            turn_event(
                "r1",
                Some("s1"),
                "2026-05-01T00:00:00Z",
                10,
                2,
                true,
                "completed"
            )
        );
        assert!(parse_bytes(
            line.as_bytes(),
            ParseOptions {
                max_line_bytes: line.len(),
                ..Default::default()
            }
        )
        .rejections
        .is_empty());
        assert_eq!(
            parse_bytes(
                line.as_bytes(),
                ParseOptions {
                    max_line_bytes: line.len() - 1,
                    ..Default::default()
                }
            )
            .rejections[0]
                .code,
            RejectionCode::LineTooLong
        );
        let naive = jsonl(&[
            json!({"at":"2026-05-01T10:00:00","kind":"call","call_type":"memory_fetch","sessionKey":"s1","usage":{"inputTokens":1}}),
        ]);
        assert_eq!(
            parse_bytes(&naive, ParseOptions::default()).rejections[0].code,
            RejectionCode::MissingTimestamp
        );
        let conflict = jsonl(&[turn_event(
            "r1",
            Some("sess-b"),
            "2026-05-01T10:00:00Z",
            10,
            2,
            true,
            "completed",
        )]);
        assert_eq!(
            parse_bytes(
                &conflict,
                ParseOptions {
                    session_id: Some("sess-a".into()),
                    ..Default::default()
                }
            )
            .rejections[0]
                .code,
            RejectionCode::SessionIdConflict
        );
    }

    #[test]
    fn unsessioned_and_shared_egress_attribution_and_matching_rules() {
        let unsess = parse_fixture("session-unsessioned.jsonl", ParseOptions::default());
        assert_eq!(
            unsess
                .rejections
                .iter()
                .filter(|r| r.code == RejectionCode::MissingSessionId)
                .count(),
            3
        );
        assert_eq!(unsess.unattributed.len(), 1);
        let placed = parse_fixture(
            "session-unsessioned.jsonl",
            ParseOptions {
                session_id: Some("session-unsessioned".into()),
                ..Default::default()
            },
        );
        assert!(placed.rejections.is_empty());
        assert_eq!(placed.counts.egress_matched, 1);

        let log = jsonl(&[
            json!({"at":"2026-06-01T10:00:00.000Z","kind":"event","sessionKey":"s1","seq":0,"final":false,"event":{"type":"turn_started","runId":"r1"}}),
            json!({"at":"2026-06-01T10:00:01.000Z","kind":"event","sessionKey":"s1","seq":1,"final":false,"event":{"type":"model_request_started","model":"m","provider":"p","runId":"r1"}}),
            egress_event("2026-06-01T10:00:01.020Z", None, 9931),
            egress_event("2026-06-01T10:00:00.600Z", None, 9931),
            json!({"at":"2026-06-01T09:59:59.000Z","port":9931,"method":"GET","path":"/v1/models"}),
            egress_event("2026-06-01T10:00:00.500Z", Some("user"), 9931),
            egress_event("2026-06-01T10:00:02.000Z", Some("brand_new_sub_call"), 9931),
            egress_event("2026-06-01T11:00:00.000Z", Some("title_generation"), 9931),
            turn_event(
                "r1",
                Some("s1"),
                "2026-06-01T10:00:05.000Z",
                100,
                10,
                true,
                "completed",
            ),
        ]);
        let out = parse_bytes(
            &log,
            ParseOptions {
                hidden_window_ms: 60_000,
                ..Default::default()
            },
        );
        assert_eq!(out.counts.egress_matched, 1);
        assert_eq!(out.counts.control, 1);
        assert_eq!(out.counts.labelled_user_direct, 1);
        assert_eq!(out.unattributed.len(), 1);
        assert_eq!(by_type(&out.records, CallType::HiddenCall).len(), 2);
    }

    #[test]
    fn shared_egress_across_two_sessions_and_session_per_log_rules() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, eg, ledger) = (
            dir.path().join("a.jsonl"),
            dir.path().join("b.jsonl"),
            dir.path().join("egress.jsonl"),
            dir.path().join("ledger.json"),
        );
        fs::write(&a, jsonl(&[
            json!({"at":"2026-07-01T10:00:00.000Z","kind":"event","sessionKey":"sa","seq":0,"final":false,"event":{"type":"turn_started","runId":"ra"}}),
            json!({"at":"2026-07-01T10:00:01.000Z","kind":"event","sessionKey":"sa","seq":1,"final":false,"event":{"type":"model_request_started","model":"m","provider":"p","runId":"ra"}}),
            turn_event("ra", Some("sa"), "2026-07-01T10:00:10.000Z", 100, 10, true, "completed"),
        ])).unwrap();
        fs::write(&b, jsonl(&[
            json!({"at":"2026-07-01T10:05:00.000Z","kind":"event","sessionKey":"sb","seq":0,"final":false,"event":{"type":"turn_started","runId":"rb"}}),
            json!({"at":"2026-07-01T10:05:01.000Z","kind":"event","sessionKey":"sb","seq":1,"final":false,"event":{"type":"model_request_started","model":"m","provider":"p","runId":"rb"}}),
            turn_event("rb", Some("sb"), "2026-07-01T10:05:10.000Z", 100, 10, true, "completed"),
        ])).unwrap();
        fs::write(
            &eg,
            jsonl(&[
                egress_event("2026-07-01T10:00:01.020Z", None, 9931),
                egress_event("2026-07-01T10:00:20.000Z", None, 9931),
                egress_event("2026-07-01T10:05:01.020Z", None, 9931),
            ]),
        )
        .unwrap();
        let report = import_paths(&[a, b, eg], &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(report["receipt"]["egress_requests"], 3);
        assert_eq!(report["receipt"]["egress_matched_to_gateway"], 2);
        assert_eq!(report["receipt"]["hidden_calls_detected"], 1);
        assert_eq!(report["ledger"]["coverage"]["sessions"], 2);

        let mut parser = PilotDeckParser::new(ParseOptions {
            session_per_log: true,
            ..Default::default()
        });
        parser.read_stream(
            Cursor::new(jsonl(&[
                json!({"at":"2026-07-01T10:00:00.000Z","kind":"event","seq":0,"final":false,"event":{"type":"turn_started","runId":"r1"}}),
                turn_event("r1", None, "2026-07-01T10:00:10.000Z", 20, 5, true, "completed"),
            ])),
            "attempt-7.jsonl",
            None,
        ).unwrap();
        assert_eq!(parser.finish().records[0].session_id, "attempt-7");

        let mut eg_only = PilotDeckParser::new(ParseOptions {
            session_per_log: true,
            ..Default::default()
        });
        eg_only
            .read_stream(
                Cursor::new(jsonl(&[egress_event(
                    "2026-07-01T10:00:00.000Z",
                    None,
                    9931,
                )])),
                "egress.jsonl",
                None,
            )
            .unwrap();
        let eg_out = eg_only.finish();
        assert!(eg_out.records.is_empty() && eg_out.unattributed.len() == 1);
    }

    #[test]
    fn ledger_record_fields_match_expected_schema_columns() {
        let expected: BTreeSet<&str> = [
            "app",
            "session_id",
            "call_type",
            "call_hash",
            "source_sha256",
            "role",
            "model",
            "model_source",
            "label_source",
            "provider",
            "subagent_type",
            "label",
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
            "reasoning_tokens",
            "tokens_observed",
            "started_at_ms",
            "finished_at_ms",
            "duration_ms",
            "session_offset_ms",
            "outcome",
            "final_event_missing",
            "record_hash",
        ]
        .into_iter()
        .collect();
        let sample = LedgerRecord::new(
            "s".into(),
            CallType::UserDirect,
            "a".repeat(64),
            Role::Main,
            1,
        )
        .finalize();
        let val = serde_json::to_value(&sample).unwrap();
        let fields: BTreeSet<&str> = val
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(fields, expected);
    }

    #[test]
    fn turn_outcomes_unknown_usage_event_timestamps_and_rejection_cap() {
        let log = jsonl(&[
            json!({"at": 1_768_471_200_000_u64, "kind": "event", "sessionKey": "s-edge", "final": false, "event": {"type": "turn_started", "runId": "r-err"}}),
            json!({"at": "2026-01-15T12:00:01+02:00", "kind": "event", "sessionKey": "s-edge", "final": false, "event": {"type": "error"}}),
            json!({"at": 1_768_471_202_000.5, "kind": "event", "sessionKey": "s-edge", "final": true, "event": {"type": "turn_completed", "runId": "r-err", "finishReason": "completed", "usage": {"inputTokens": 5, "outputTokens": 1}}}),
            // Out-of-order finish before start yields None duration without underflow.
            json!({"at": "2026-01-15T10:01:00Z", "kind": "event", "sessionKey": "s-edge", "final": false, "event": {"type": "turn_started", "runId": "r-back"}}),
            json!({"at": "2026-01-15T10:00:50Z", "kind": "event", "sessionKey": "s-edge", "final": true, "event": {"type": "turn_completed", "runId": "r-back", "finishReason": "cancelled", "usage": {"inputTokens": 3}}}),
            // Unknown gateway event with usage kept as hidden_call with raw label.
            json!({"at": "2026-01-15T10:02:00Z", "kind": "event", "sessionKey": "s-edge", "event": {"type": "custom_synth", "model": "m-c", "usage": {"input_tokens": 12, "output_tokens": 4}}}),
        ]);
        let out = parse_bytes(&log, ParseOptions::default());
        assert!(out.rejections.is_empty());
        let turns = by_type(&out.records, CallType::UserDirect);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].outcome, Outcome::Error);
        assert_eq!(turns[1].outcome, Outcome::Error);
        assert_eq!(turns[1].duration_ms, None);
        let custom = by_type(&out.records, CallType::HiddenCall);
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].label.as_deref(), Some("custom_synth"));
        assert_eq!(custom[0].input_tokens, Some(12));
        assert!(custom[0].tokens_observed);

        // 101 corrupt lines: all counted in lines_rejected, first 100 returned in rejections list.
        let mut many = Vec::new();
        for _ in 0..101 {
            many.extend_from_slice(b"not-json\n");
        }
        let dir = tempfile::tempdir().unwrap();
        let bad_log = dir.path().join("many.jsonl");
        let ledger = dir.path().join("ledger.json");
        fs::write(&bad_log, &many).unwrap();
        let report = import_file(&bad_log, &ledger, ParseOptions::default(), false).unwrap();
        assert_eq!(report["receipt"]["lines_rejected"], 101);
        assert_eq!(report["rejections"].as_array().unwrap().len(), 100);
    }
}
