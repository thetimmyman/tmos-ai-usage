#![cfg(unix)]

mod common;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use tmos_ai_usage::outcomes;
use tmos_ai_usage::private_file::{ensure_private_dir, write_atomic};
use tmos_ai_usage::ranking::rank_providers;
use tmos_ai_usage::tasks::economics::{economics_projection, verify_leaf, EconomicsContext};
use tmos_ai_usage::tasks::ingest;
use tmos_ai_usage::tasks::ledger;
use tmos_ai_usage::tasks::publish::{publish_at, PublishRequest};
use tmos_ai_usage::tasks::review;
use tmos_ai_usage::tasks::runner;
use tmos_ai_usage::tasks::{attach_economics, attach_import, attach_value};

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn write_attestation(path: &Path, task_id: &str, accepted_at: &str) -> String {
    let body = json!({
        "schema_version": 1,
        "task_id": task_id,
        "model_run_id": "run-synth-1",
        "verification_sha256": "1".repeat(64),
        "reviewer": "auditor-one",
        "attestation_sha256": "2".repeat(64),
        "accepted_at": accepted_at,
        "blocking_checks_passed": true,
        "semantic_acceptance": true
    });
    let raw = format!("{}\n", serde_json::to_string(&body).unwrap());
    fs::write(path, raw.as_bytes()).unwrap();
    sha256(raw.as_bytes())
}

struct InvoiceFixture<'a> {
    provider: &'a str,
    id: &'a str,
    paid_usd: &'a str,
    base_usd: &'a str,
    discount_usd: &'a str,
    tax_usd: &'a str,
    service_start: Option<&'a str>,
    service_end: Option<&'a str>,
    precision: Option<&'a str>,
    evidence_bytes: &'a [u8],
}

fn write_billing_invoice(state: &Path, inv: InvoiceFixture<'_>) -> String {
    let ev_dir = state.join("billing-evidence");
    ensure_private_dir(&ev_dir).unwrap();
    let digest = sha256(inv.evidence_bytes);
    write_atomic(&ev_dir.join(&digest), inv.evidence_bytes).unwrap();

    let ledger_path = state.join("billing-ledger.json");
    let mut invoices: Vec<Value> = if ledger_path.exists() {
        let existing: Value = serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
        existing["invoices"].as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut row = json!({
        "id": inv.id,
        "provider": inv.provider,
        "currency": "USD",
        "paid_at": "2027-01-02T00:00:00Z",
        "base_usd": inv.base_usd,
        "discount_usd": inv.discount_usd,
        "tax_usd": inv.tax_usd,
        "fees_usd": 0,
        "paid_usd": inv.paid_usd,
        "service_start": inv.service_start,
        "service_end": inv.service_end,
        "source_ref": "private-invoice-fixture",
        "source_sha256": digest,
    });
    if let Some(prec) = inv.precision {
        row["service_precision"] = json!(prec);
    }
    invoices.push(row);
    let doc = json!({ "version": 1, "invoices": invoices });
    write_atomic(&ledger_path, serde_json::to_vec(&doc).unwrap().as_slice()).unwrap();
    digest
}

fn write_simple_invoice(
    state: &Path,
    provider: &str,
    id: &str,
    paid_usd: &str,
    service_start: Option<&str>,
    service_end: Option<&str>,
    evidence_bytes: &[u8],
) -> String {
    write_billing_invoice(
        state,
        InvoiceFixture {
            provider,
            id,
            paid_usd,
            base_usd: paid_usd,
            discount_usd: "0",
            tax_usd: "0",
            service_start,
            service_end,
            precision: None,
            evidence_bytes,
        },
    )
}

fn seed_terminal_task(state: &Path, provider: &str, cohort: &str, status: &str, pending: bool) {
    let task_id = format!("job-{provider}");
    let mut events = vec![
        json!({
            "type": "task_registered",
            "event_id": format!("reg-{provider}"),
            "task_id": task_id,
            "provider": provider,
            "cohort": cohort,
            "started_at": "2027-02-05T12:00:00Z",
        }),
        json!({
            "type": "turns_recorded",
            "event_id": format!("turns-{provider}"),
            "task_id": task_id,
            "turns": 3,
            "errors": 1,
            "occurred_at": "2027-02-05T12:05:00Z",
        }),
    ];
    if !pending {
        let mut fin = json!({
            "type": "task_finalized",
            "event_id": format!("fin-{provider}"),
            "task_id": task_id,
            "status": status,
            "occurred_at": "2027-02-05T12:15:00Z",
        });
        if status == "validated" {
            let proof_path = state.join(format!("proof-{provider}.json"));
            let digest = write_attestation(&proof_path, &task_id, "2027-02-05T12:10:00Z");
            fin["evidence_path"] = json!(proof_path.to_string_lossy());
            fin["evidence_sha256"] = json!(digest);
        }
        events.push(fin);
    }
    ledger::ingest(&state.join("outcome-ledger.json"), &events).unwrap();
}

// ------------------------------------------------------------------ Outcome Ledger

#[test]
fn ledger_idempotent_flow_rework_half_open_summary_and_evidence_retention() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let lp = root.join("private").join("outcomes.json");
    let proof = root.join("attest.json");
    let proof_sha = write_attestation(&proof, "ticket-1", "2027-03-14T11:59:00Z");

    let events = vec![
        json!({"type":"task_registered","event_id":"ev-reg-1","task_id":"ticket-1","provider":"codex","cohort":"patch-set","started_at":"2027-03-01T00:00:00-04:00"}),
        json!({"type":"task_registered","event_id":"ev-reg-2","task_id":"ticket-2","provider":"codex","cohort":"patch-set","started_at":"2027-04-01T00:00:00Z"}),
        json!({"type":"turns_recorded","event_id":"ev-turn-1","task_id":"ticket-1","turns":2,"errors":1,"occurred_at":"2027-03-14T11:00:00-04:00"}),
        json!({"type":"task_finalized","event_id":"ev-fin-1","task_id":"ticket-1","status":"validated","occurred_at":"2027-03-14T16:00:00Z","evidence_path":proof.to_string_lossy(),"evidence_sha256":proof_sha}),
        json!({"type":"task_reopened","event_id":"ev-reopen-1","task_id":"ticket-1","occurred_at":"2027-03-15T00:00:00Z"}),
        json!({"type":"turns_recorded","event_id":"ev-turn-2","task_id":"ticket-1","turns":1,"errors":2,"occurred_at":"2027-03-15T01:00:00Z"}),
        json!({"type":"task_finalized","event_id":"ev-fin-2","task_id":"ticket-1","status":"failed","occurred_at":"2027-03-15T02:00:00Z"}),
    ];

    let first = ledger::ingest(&lp, &events).unwrap();
    assert_eq!((first.applied, first.duplicates), (7, 0));
    let second = ledger::ingest(&lp, &events).unwrap();
    assert_eq!((second.applied, second.duplicates), (0, 7));

    // Verify exact Python canonical event digest is stored in the ledger event map.
    let stored_json: Value = serde_json::from_slice(&fs::read(&lp).unwrap()).unwrap();
    let expected_reg_bytes = br#"{"cohort":"patch-set","event_id":"ev-reg-1","provider":"codex","started_at":"2027-03-01T04:00:00Z","task_id":"ticket-1","type":"task_registered"}"#;
    assert_eq!(
        stored_json["events"][sha256(b"ev-reg-1")].as_str().unwrap(),
        sha256(expected_reg_bytes)
    );

    let summary = ledger::summarize(
        &lp,
        "codex",
        "patch-set",
        "2027-03-01T04:00:00Z",
        "2027-04-01T00:00:00Z",
    )
    .unwrap();
    assert_eq!(
        summary["counts"],
        json!({"tasks":1,"pending":0,"validated":0,"failed":1,"abandoned":0,"reworked":1,"turns":3,"errors":3})
    );
    assert_eq!(
        summary["coverage"],
        json!({"kind":"observed ledger events","complete":false})
    );
    assert!(!summary.to_string().contains("ticket-1"));

    let raw_text = fs::read_to_string(&lp).unwrap();
    assert!(!raw_text.contains("ticket-1"));
    assert!(!raw_text.contains(&proof.to_string_lossy().to_string()));
    assert!(!raw_text.contains("semantic_acceptance"));

    let retained = ledger::evidence_dir(&lp).join(format!("{proof_sha}.bin"));
    assert_eq!(fs::read(&retained).unwrap(), fs::read(&proof).unwrap());
    assert_eq!(
        fs::metadata(&retained).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&lp).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(ledger::lock_path(&lp))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Retry after producer removes original evidence still succeeds using retained copy.
    fs::remove_file(&proof).unwrap();
    let retry = ledger::ingest(&lp, &[events[3].clone()]).unwrap();
    assert_eq!((retry.applied, retry.duplicates), (0, 1));
}

#[test]
fn a_ledger_far_above_the_events_file_limit_stays_usable() {
    let tmp = common::target_tempdir();
    let state = tmp.path();
    let lp = state.join("outcome-ledger.json");
    seed_terminal_task(state, "codex", "fixes", "validated", false);

    // Event ids are kept forever; invent enough of them to pass 40 MB.
    let mut doc: Value = serde_json::from_slice(&fs::read(&lp).unwrap()).unwrap();
    let old_events = doc["events"].as_object_mut().unwrap();
    for i in 0..300_000 {
        let id = sha256(format!("old-event-{i}").as_bytes());
        old_events.insert(id.clone(), json!(id));
    }
    write_atomic(&lp, &serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(fs::metadata(&lp).unwrap().len() > 40_000_000);

    let next = json!({"type": "task_registered", "event_id": "ev-late", "task_id": "late",
        "provider": "codex", "cohort": "fixes", "started_at": "2027-02-06T00:00:00Z"});
    assert_eq!(ledger::ingest(&lp, &[next]).unwrap().applied, 1);
    let seen = outcomes::summarize(state, utc("2027-02-07T00:00:00Z")).unwrap();
    assert_eq!(seen["codex"]["counts"]["tasks"], 2, "{seen}");

    // Beyond the limit the message names the size, not the file rights.
    fs::File::options()
        .write(true)
        .open(&lp)
        .unwrap()
        .set_len(u64::try_from(ledger::MAX_LEDGER_BYTES).unwrap() + 1)
        .unwrap();
    let refused = ledger::ingest(&lp, &[]).unwrap_err().to_string();
    assert!(refused.contains("larger than 256 MiB"), "{refused}");
}

#[test]
fn ledger_refuses_completion_event_and_unverified_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let lp = tmp.path().join("outcomes.json");
    let proof = tmp.path().join("proof.json");
    let proof_sha = write_attestation(&proof, "ticket-a", "2027-03-14T15:00:00Z");

    ledger::ingest(
        &lp,
        &[json!({"type":"task_registered","event_id":"e0","task_id":"ticket-a","provider":"codex","cohort":"fixes","started_at":"2027-03-01T00:00:00Z"})],
    )
    .unwrap();

    assert!(ledger::ingest(
        &lp,
        &[json!({"type":"assistant_completed","event_id":"e1","task_id":"ticket-a"})]
    )
    .is_err());
    assert!(ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e2","task_id":"ticket-a","status":"validated","occurred_at":"2027-03-14T12:00:00Z"})]).is_err());
    assert!(ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e3","task_id":"ticket-a","status":"validated","occurred_at":"2027-03-14T12:00:00Z","evidence_path":proof.to_string_lossy(),"evidence_sha256":"0".repeat(64)})]).is_err());
    // Attestation postdating occurred_at must fail.
    assert!(ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e4","task_id":"ticket-a","status":"validated","occurred_at":"2027-03-14T14:00:00Z","evidence_path":proof.to_string_lossy(),"evidence_sha256":proof_sha})]).is_err());

    let s = ledger::summarize(
        &lp,
        "codex",
        "fixes",
        "2027-03-01T00:00:00Z",
        "2027-04-01T00:00:00Z",
    )
    .unwrap();
    assert_eq!(s["counts"]["pending"], 1);
    assert_eq!(s["counts"]["validated"], 0);
}

#[test]
fn ledger_conflicting_event_id_rolls_back_entire_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let lp = tmp.path().join("outcomes.json");
    let reg = json!({"type":"task_registered","event_id":"ev-1","task_id":"t-1","provider":"codex","cohort":"alpha","started_at":"2027-03-01T00:00:00Z"});
    ledger::ingest(&lp, &[reg]).unwrap();
    let before = fs::read(&lp).unwrap();

    let batch = vec![
        json!({"type":"turns_recorded","event_id":"ev-2","task_id":"t-1","turns":4,"errors":0,"occurred_at":"2027-03-02T00:00:00Z"}),
        json!({"type":"task_registered","event_id":"ev-1","task_id":"t-1","provider":"codex","cohort":"beta","started_at":"2027-03-01T00:00:00Z"}),
    ];
    assert!(ledger::ingest(&lp, &batch).is_err());
    assert_eq!(fs::read(&lp).unwrap(), before);
}

#[test]
fn ledger_transitions_monotonic_times_fractional_intervals_and_uniqueness() {
    let tmp = tempfile::tempdir().unwrap();
    let lp = tmp.path().join("outcomes.json");
    // Naive timestamp rejected.
    assert!(ledger::ingest(&lp, &[json!({"type":"task_registered","event_id":"e0","task_id":"t-1","provider":"codex","cohort":"alpha","started_at":"2027-03-01T00:00:00"})]).is_err());

    ledger::ingest(
        &lp,
        &[
            json!({"type":"task_registered","event_id":"e1","task_id":"t-1","provider":"codex","cohort":"alpha","started_at":"2027-03-24T12:00:00.100Z"}),
            json!({"type":"task_registered","event_id":"e2","task_id":"t-2","provider":"codex","cohort":"beta","started_at":"2027-03-24T12:00:00.110Z"}),
        ],
    )
    .unwrap();

    // Cannot reopen a pending task or record non-monotonic timestamp.
    assert!(ledger::ingest(&lp, &[json!({"type":"task_reopened","event_id":"e3","task_id":"t-1","occurred_at":"2027-03-24T13:00:00Z"})]).is_err());
    assert!(ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e4","task_id":"t-1","status":"failed","occurred_at":"2027-03-24T12:00:00.099Z"})]).is_err());

    let proof = tmp.path().join("proof.json");
    let proof_sha = write_attestation(&proof, "t-1", "2027-03-24T12:05:00Z");
    ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e5","task_id":"t-1","status":"validated","occurred_at":"2027-03-24T12:10:00Z","evidence_path":proof.to_string_lossy(),"evidence_sha256":proof_sha})]).unwrap();

    // Reusing the same evidence for t-2 fails.
    assert!(ledger::ingest(&lp, &[json!({"type":"task_finalized","event_id":"e6","task_id":"t-2","status":"validated","occurred_at":"2027-03-24T12:10:00Z","evidence_path":proof.to_string_lossy(),"evidence_sha256":proof_sha})]).is_err());

    // Historical snapshot guard refuses end predating last_event_at.
    assert!(ledger::summarize(
        &lp,
        "codex",
        "alpha",
        "2027-03-24T12:00:00.090Z",
        "2027-03-24T12:00:00.105Z"
    )
    .is_err());

    // Fractional interval summary-all covers both cohorts cleanly.
    let all = ledger::summarize_all(
        &lp,
        "codex",
        "2027-03-24T12:00:00.090Z",
        "2027-03-24T12:15:00Z",
    )
    .unwrap();
    assert_eq!(all["counts"]["tasks"], 2);
    assert_eq!(all["by_cohort"]["alpha"]["validated"], 1);
    assert_eq!(all["by_cohort"]["beta"]["pending"], 1);

    // Tampered or missing retained proof or world-readable ledger fails closed.
    let retained = ledger::evidence_dir(&lp).join(format!("{proof_sha}.bin"));
    let orig = fs::read(&retained).unwrap();
    fs::write(&retained, b"tampered").unwrap();
    assert!(
        ledger::summarize_all(&lp, "codex", "2027-03-24T00:00:00Z", "2027-03-25T00:00:00Z")
            .is_err()
    );
    fs::write(&retained, &orig).unwrap();
    fs::remove_file(&retained).unwrap();
    assert!(
        ledger::summarize_all(&lp, "codex", "2027-03-24T00:00:00Z", "2027-03-25T00:00:00Z")
            .is_err()
    );
    write_atomic(&retained, &orig).unwrap();
    fs::set_permissions(&lp, Permissions::from_mode(0o644)).unwrap();
    assert!(
        ledger::summarize_all(&lp, "codex", "2027-03-24T00:00:00Z", "2027-03-25T00:00:00Z")
            .is_err()
    );
}

#[test]
fn ledger_events_file_rejects_bad_utf8() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = tmp.path().join("bad.jsonl");
    fs::write(&bad, [0xff, 0xfe, b'\n']).unwrap();
    assert!(ledger::read_events_file(&bad).is_err());
}

// ------------------------------------------------------------------ Outcome Ingest

#[test]
fn ingest_handles_partial_line_replay_rejection_recovery_and_attach_import_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();
    let now = utc("2027-03-24T18:00:00Z");

    let mut doc = json!({ "providers": [{ "provider": "codex" }] });
    ingest::attach(&mut doc, state, now);
    assert_eq!(doc["providers"][0]["outcomes"]["available"], false);

    let ev = json!({"type":"task_registered","event_id":"reg-1","task_id":"secret-work","provider":"codex","cohort":"fixes","started_at":"2027-03-24T12:00:00Z"});
    fs::write(inbox.join("events.jsonl"), format!("{ev}\n{{\"type\":")).unwrap();
    assert_eq!(ingest::ingest(state).unwrap().applied, 1);
    assert_eq!(ingest::ingest(state).unwrap().duplicates, 1);

    attach_import(&mut doc, state, now);
    assert_eq!(doc["providers"][0]["outcomes"]["counts"]["pending"], 1);
    assert!(!doc.to_string().contains("secret-work"));

    // Invalid file is rejected until repaired under the same filename.
    fs::write(inbox.join("bad.jsonl"), "not JSON\n").unwrap();
    assert_eq!(ingest::ingest(state).unwrap().rejected_files, 1);
    let repaired = json!({"type":"task_registered","event_id":"reg-2","task_id":"recovered-work","provider":"codex","cohort":"fixes","started_at":"2027-03-24T12:05:00Z"});
    fs::write(
        inbox.join("bad.jsonl"),
        serde_json::to_string(&repaired).unwrap(),
    )
    .unwrap();
    assert_eq!(ingest::ingest(state).unwrap().rejected_files, 0);
    assert_eq!(ingest::status(state).unwrap().rejected_files, 0);

    // Fallback {"rejected_files": 1} when ingest fails (e.g., symlink inbox).
    let broken_state = tempfile::tempdir().unwrap();
    let real_dir = broken_state.path().join("other");
    fs::create_dir(&real_dir).unwrap();
    symlink(&real_dir, broken_state.path().join("outcome-events")).unwrap();
    let mut broken_doc = json!({ "providers": [{ "provider": "codex" }] });
    attach_import(&mut broken_doc, broken_state.path(), now);
    assert_eq!(broken_doc["outcome_import"], json!({ "rejected_files": 1 }));
}

#[test]
fn ingest_fair_rotation_processes_limit_and_limit_plus_one_without_trailing_newline() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();

    for i in 0..(ingest::MAX_FILES + 2) {
        let ev = json!({"type":"task_registered","event_id":format!("r-{i}"),"task_id":format!("t-{i}"),"provider":"codex","cohort":"fixes","started_at":"2027-03-24T12:00:00Z"});
        fs::write(
            inbox.join(format!("{i:02}.jsonl")),
            serde_json::to_string(&ev).unwrap(),
        )
        .unwrap();
    }
    let first = ingest::ingest(state).unwrap();
    assert_eq!(first.pending_files, 2);
    assert_eq!(ingest::status(state).unwrap().unresolved_files, 2);
    let second = ingest::ingest(state).unwrap();
    assert_eq!(second.pending_files, 0);
    assert_eq!(ingest::status(state).unwrap().unresolved_files, 0);

    let sum = ledger::summarize_all(
        &state.join("outcome-ledger.json"),
        "codex",
        "2027-03-24T00:00:00Z",
        "2027-03-25T00:00:00Z",
    )
    .unwrap();
    assert_eq!(sum["counts"]["tasks"], (ingest::MAX_FILES + 2) as u64);
}

#[test]
fn ingest_rejects_fifo_symlink_oversized_empty_and_bad_utf8_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();

    let fifo_status = Command::new("mkfifo")
        .arg(inbox.join("fifo.jsonl"))
        .status()
        .unwrap();
    assert!(fifo_status.success());

    let target = state.join("outside");
    fs::write(&target, "not an event").unwrap();
    symlink(&target, inbox.join("link.jsonl")).unwrap();
    fs::write(inbox.join("large.jsonl"), vec![b' '; ingest::MAX_BYTES + 1]).unwrap();
    fs::write(inbox.join("empty.jsonl"), b"").unwrap();
    fs::write(inbox.join("badutf8.jsonl"), [0xff, 0xfe, b'\n']).unwrap();

    let report = ingest::ingest(state).unwrap();
    assert_eq!(report.rejected_files, 5);
    assert_eq!(ingest::status(state).unwrap().unresolved_files, 5);
}

#[test]
fn ingest_missing_ledger_and_deleted_pending_or_rejected_files_block_until_resolved() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();

    let ev = json!({"type":"task_registered","event_id":"r-1","task_id":"t-1","provider":"codex","cohort":"fixes","started_at":"2027-03-24T12:00:00Z"});
    fs::write(inbox.join("a.jsonl"), serde_json::to_string(&ev).unwrap()).unwrap();
    assert_eq!(ingest::ingest(state).unwrap().applied, 1);

    // Deleting the ledger leaves inbox unresolved and triggers replay on next ingest.
    fs::remove_file(state.join("outcome-ledger.json")).unwrap();
    assert!(ingest::status(state).unwrap().unresolved_files > 0);
    assert_eq!(ingest::ingest(state).unwrap().applied, 1);
    assert_eq!(ingest::status(state).unwrap().unresolved_files, 0);

    // Deleting an unresolved pending file keeps rejected_files > 0 until restored.
    fs::write(inbox.join("b.jsonl"), "{\"type\":").unwrap();
    assert_eq!(ingest::ingest(state).unwrap().pending_files, 1);
    fs::remove_file(inbox.join("b.jsonl")).unwrap();
    assert_eq!(ingest::status(state).unwrap().rejected_files, 1);
    let ev2 = json!({"type":"task_registered","event_id":"r-2","task_id":"t-2","provider":"codex","cohort":"fixes","started_at":"2027-03-24T12:05:00Z"});
    fs::write(inbox.join("b.jsonl"), serde_json::to_string(&ev2).unwrap()).unwrap();
    assert_eq!(ingest::ingest(state).unwrap().rejected_files, 0);
    assert_eq!(ingest::status(state).unwrap().unresolved_files, 0);
}

#[test]
fn ingest_growing_large_file_over_1000_events_incremental_and_stable_inbox_compatible() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();
    let growing = inbox.join("stream.jsonl");

    let make_line = |i: usize| -> String {
        format!(
            "{}\n",
            json!({
                "type": "task_registered",
                "event_id": format!("ev-bulk-{i}"),
                "task_id": format!("task-bulk-{i}"),
                "provider": "codex",
                "cohort": "bulk-stream",
                "started_at": "2027-03-10T10:00:00Z"
            })
        )
    };

    let mut content = String::new();
    for i in 0..1_050 {
        content.push_str(&make_line(i));
    }
    fs::write(&growing, &content).unwrap();

    let r1 = ingest::ingest(state).unwrap();
    assert_eq!(
        (
            r1.applied,
            r1.duplicates,
            r1.pending_files,
            r1.rejected_files
        ),
        (1_050, 0, 0, 0)
    );

    // Unchanged round hits zero-parse fast path and keeps outcomes::stable_inbox green.
    let r2 = ingest::ingest(state).unwrap();
    assert_eq!(
        (
            r2.applied,
            r2.duplicates,
            r2.pending_files,
            r2.rejected_files
        ),
        (0, 1, 0, 0)
    );
    assert!(outcomes::stable_inbox(state, utc("2027-03-20T00:00:00Z")).is_some());

    // Grow file repeatedly (rewritten with same prefix + 50 new lines each round).
    for batch in 0..3 {
        let base = 1_050 + batch * 50;
        for i in base..(base + 50) {
            content.push_str(&make_line(i));
        }
        fs::write(&growing, &content).unwrap();
        let r = ingest::ingest(state).unwrap();
        assert_eq!(r.applied, 50);
        assert_eq!(r.duplicates, base);
        assert_eq!((r.pending_files, r.rejected_files), (0, 0));
    }

    let sum = ledger::summarize_all(
        &state.join("outcome-ledger.json"),
        "codex",
        "2027-03-01T00:00:00Z",
        "2027-04-01T00:00:00Z",
    )
    .unwrap();
    assert_eq!(sum["counts"]["tasks"], 1_200);
    assert!(outcomes::stable_inbox(state, utc("2027-03-20T00:00:00Z")).is_some());

    // Mutating an event in the prefix invalidates checkpoint and gets caught as a conflict.
    let tampered = content.replacen("bulk-stream", "mutated-cohort", 1);
    fs::write(&growing, &tampered).unwrap();
    let r_bad = ingest::ingest(state).unwrap();
    assert_eq!(r_bad.rejected_files, 1);
    assert!(outcomes::stable_inbox(state, utc("2027-03-20T00:00:00Z")).is_none());

    // Restoring file and deleting ledger replays all 1,200 events cleanly.
    fs::write(&growing, &content).unwrap();
    fs::remove_file(state.join("outcome-ledger.json")).unwrap();
    let rebuilt = ingest::ingest(state).unwrap();
    assert_eq!(
        (
            rebuilt.applied,
            rebuilt.rejected_files,
            rebuilt.pending_files
        ),
        (1_200, 0, 0)
    );
}

// ------------------------------------------------------------------ Outcome Value

fn value_event(n: u64, provider: &str, model: &str) -> Value {
    json!({
        "task_id": format!("{n:064x}"),
        "provider": provider,
        "model": model,
        "started_at": "2027-04-02T05:00:00Z",
        "finished_at": "2027-04-02T06:00:00Z",
        "outcome": "validated",
        "validation_kind": "merged-and-reviewed"
    })
}

fn write_value_snapshot(state: &Path, data: &Value) -> PathBuf {
    let inbox = state.join("outcome-events");
    ensure_private_dir(&inbox).unwrap();
    let path = inbox.join("model-outcomes.json");
    write_atomic(&path, serde_json::to_vec(data).unwrap().as_slice()).unwrap();
    path
}

#[test]
fn value_splits_provider_fee_by_all_observed_turns_and_provisional_threshold() {
    let tmp = tempfile::tempdir().unwrap();
    let now = utc("2027-04-03T00:00:00Z");
    let mut doc = json!({
        "providers": [{ "provider": "codex", "activity": { "price": { "source_kind": "user", "monthly_usd": 60 } } }]
    });
    let mut data = json!({
        "version": 1,
        "start": "2027-04-02T00:00:00Z",
        "end": "2027-04-03T00:00:00Z",
        "activity": [
            { "model": "Model Alpha", "provider": "codex", "turns": 3 },
            { "model": "Model Beta", "provider": "codex", "turns": 1 }
        ],
        "events": [
            value_event(1, "codex", "Model Alpha"),
            value_event(2, "codex", "Model Beta"),
            {
                "task_id": format!("{:064x}", 3u64),
                "provider": "codex",
                "model": "Model Alpha",
                "started_at": "2027-04-02T05:00:00Z",
                "finished_at": "2027-04-02T06:00:00Z",
                "outcome": "rejected",
                "validation_kind": "review-blocked"
            }
        ]
    });
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);

    let ov = &doc["providers"][0]["outcome_value"];
    assert_eq!(ov["total"]["usd_per_validated"], 1.0);
    assert_eq!(ov["models"][0]["sample"], 2);
    assert_eq!(ov["models"][0]["validated"], 1);
    assert_eq!(ov["models"][0]["usd_per_validated"], 1.5);
    assert_eq!(ov["models"][0]["provisional"], true);
    assert_eq!(ov["models"][1]["turns_per_validated"], 1.0);
    assert_eq!(ov["models"][1]["usd_per_validated"], 0.5);

    // 4 validations is still provisional; 5 validations clears provisional flag.
    for n in 4..=6 {
        data["events"]
            .as_array_mut()
            .unwrap()
            .push(value_event(n, "codex", "Model Alpha"));
    }
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(
        doc["providers"][0]["outcome_value"]["models"][0]["provisional"],
        true
    );
    data["events"]
        .as_array_mut()
        .unwrap()
        .push(value_event(7, "codex", "Model Alpha"));
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(
        doc["providers"][0]["outcome_value"]["models"][0]["provisional"],
        false
    );
}

#[test]
fn value_ignores_estimated_prices_unknown_turns_and_invalid_snapshots() {
    let tmp = tempfile::tempdir().unwrap();
    let now = utc("2027-04-03T00:00:00Z");
    let mut doc = json!({
        "providers": [{ "provider": "codex", "activity": { "price": { "estimated": true, "monthly_usd": 42 } } }]
    });

    // Missing snapshot reports "missing".
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["outcome_models"]["status"], "missing");
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "missing");

    let mut data = json!({
        "version": 1,
        "start": "2027-04-02T00:00:00Z",
        "end": "2027-04-03T00:00:00Z",
        "activity": [
            { "model": "Model Alpha", "provider": "codex", "turns": 3 },
            { "model": "Model Beta", "provider": "codex", "turns": 1 }
        ],
        "events": [
            {
                "task_id": format!("{:064x}", 1u64),
                "provider": "codex",
                "model": "Model Alpha",
                "started_at": "2027-04-02T05:00:00Z",
                "finished_at": "2027-04-02T06:00:00Z",
                "outcome": "rejected",
                "validation_kind": "audit-reopened"
            },
            value_event(2, "codex", "Model Beta")
        ]
    });
    let path = write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert!(doc["providers"][0]["outcome_value"]["models"][0]["turns_per_validated"].is_null());
    assert!(doc["providers"][0]["outcome_value"]["models"][1]["usd_per_validated"].is_null());
    assert_eq!(
        doc["providers"][0]["outcome_value"]["total"]["turns_per_validated"],
        4.0
    );

    // Unknown turns on one model suppresses model USD allocations and total turns_per_validated.
    doc["providers"][0]["activity"]["price"] = json!({"source_kind": "receipt", "monthly_usd": 60});
    data["activity"][0]["turns"] = Value::Null;
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert!(doc["providers"][0]["outcome_value"]["models"][1]["usd_per_validated"].is_null());
    assert!(doc["providers"][0]["outcome_value"]["total"]["turns_per_validated"].is_null());

    // Duplicate task_id, bad validation_kind, >31 day window, bad permissions, bad UTF-8 all fail closed.
    data["activity"][0]["turns"] = json!(0);
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(
        doc["providers"][0]["outcome_value"]["models"][0]["allocated_usd"],
        0.0
    );

    let dup_ev = data["events"][1].clone();
    data["events"].as_array_mut().unwrap().push(dup_ev);
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "invalid");

    data["events"].as_array_mut().unwrap().pop();
    data["events"][1]["validation_kind"] = json!("review-blocked");
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "invalid");

    data["events"][1]["validation_kind"] = json!("merged-and-reviewed");
    data["start"] = json!("2027-03-02T23:59:59Z"); // 31 days + 1 second
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "invalid");

    data["start"] = json!("2027-03-03T00:00:00Z"); // exact 31 days is valid
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "observed");

    fs::set_permissions(&path, Permissions::from_mode(0o664)).unwrap();
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "invalid");

    write_atomic(&path, &[0xff, 0xfe]).unwrap();
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["providers"][0]["outcome_value"]["status"], "invalid");
}

#[test]
fn value_pools_models_across_providers_including_zero_validation_and_free_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let now = utc("2027-04-03T00:00:00Z");
    let mut doc = json!({
        "providers": [
            { "provider": "codex", "activity": { "price": { "source_kind": "user", "monthly_usd": 60 } } },
            { "provider": "clinepass", "activity": { "price": { "source_kind": "user", "monthly_usd": 90 } } }
        ]
    });
    let mut data = json!({
        "version": 1,
        "start": "2027-04-02T00:00:00Z",
        "end": "2027-04-03T00:00:00Z",
        "activity": [
            { "model": "Model Alpha", "provider": "codex", "turns": 3 },
            { "model": "Model Beta", "provider": "codex", "turns": 1 },
            { "model": "Model Alpha", "provider": "clinepass", "turns": 6 }
        ],
        "events": [
            value_event(1, "codex", "Model Alpha"),
            value_event(2, "codex", "Model Beta"),
            {
                "task_id": format!("{:064x}", 3u64),
                "provider": "clinepass",
                "model": "Model Alpha",
                "started_at": "2027-04-02T05:00:00Z",
                "finished_at": null,
                "outcome": "pending",
                "validation_kind": null
            }
        ]
    });
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    let pooled = &doc["outcome_models"]["models"];
    assert_eq!(pooled[0]["providers"], 2);
    assert_eq!(pooled[0]["sample"], 2);
    assert_eq!(pooled[0]["validated"], 1);
    assert_eq!(pooled[0]["usd_per_validated"], 4.5);
    assert_eq!(pooled[0]["turns_per_validated"], 9.0);
    assert_eq!(pooled[1]["usd_per_validated"], 0.5);

    // Known free plan with zero observed turns pools as $0; paid plan with zero turns suppresses pooled cost.
    doc["providers"][1]["activity"]["price"] = json!({"source_kind": "user", "monthly_usd": 0});
    data["activity"][2]["turns"] = json!(0);
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert_eq!(doc["outcome_models"]["models"][0]["usd_per_validated"], 1.5);

    doc["providers"][1]["activity"]["price"] = json!({"source_kind": "user", "monthly_usd": 90});
    write_value_snapshot(tmp.path(), &data);
    attach_value(&mut doc, tmp.path(), now);
    assert!(doc["outcome_models"]["models"][0]["usd_per_validated"].is_null());
}

// ------------------------------------------------------------------ Comparison Publish & Economics

#[test]
fn publish_verifies_receipts_private_leaves_attach_economics_and_preserves_other_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let now = utc("2027-03-10T00:00:00Z");

    seed_terminal_task(state, "codex", "fixes", "validated", false);
    let src_bytes = b"private invoice bytes for codex";
    write_billing_invoice(
        state,
        InvoiceFixture {
            provider: "codex",
            id: "inv-1",
            paid_usd: "20",
            base_usd: "24",
            discount_usd: "5",
            tax_usd: "1",
            service_start: Some("2027-01-01"),
            service_end: Some("2027-03-01"),
            precision: Some("calendar_date_utc"),
            evidence_bytes: src_bytes,
        },
    );

    let req = PublishRequest {
        state_dir: state.to_path_buf(),
        start: "2027-02-01T00:00:00Z".into(),
        end: "2027-03-01T00:00:00Z".into(),
        period: "2027-02".into(),
        cohort: "fixes".into(),
        providers: vec!["codex".into()],
        attest_complete: true,
        attested_by: Some("operator-alpha".into()),
    };
    let result = publish_at(&req, now).unwrap();
    assert_eq!(result["coverage_complete"], true);
    assert_eq!(
        fs::metadata(state.join("economics.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(state.join("evidence"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let econ_doc: Value =
        serde_json::from_slice(&fs::read(state.join("economics.json")).unwrap()).unwrap();
    let ctx = EconomicsContext {
        period: "2027-02".into(),
        cohort: "fixes".into(),
    };
    let proj = economics_projection(state, &econ_doc["providers"]["codex"], &ctx, "codex").unwrap();
    assert_eq!(proj["validated_tasks"], 1);
    assert_eq!(proj["turns"], 3);
    // 2027 is non-leap: Jan=31, Feb=28 -> 28/59 * $20 = 9.4915254237... -> rounded half up to 9.491525
    assert_eq!(proj["spend_usd"], 9.491525);

    // Source evidence bytes were copied into private evidence leaves and verified.
    let src_leaf = state
        .join("evidence")
        .join(format!("{}.json", sha256(src_bytes)));
    assert_eq!(fs::read(&src_leaf).unwrap(), src_bytes);

    // Publishing a second provider in the same context preserves codex!
    seed_terminal_task(state, "command-code", "fixes", "validated", false);
    write_simple_invoice(
        state,
        "command-code",
        "inv-2",
        "10",
        Some("2027-02-01T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        b"private invoice bytes for command-code",
    );
    let mut req2 = req.clone();
    req2.providers = vec!["command-code".into()];
    let res2 = publish_at(&req2, now).unwrap();
    assert_eq!(res2["preserved"], json!(["codex"]));

    // attach_economics populates document and feeds directly into rank_providers.
    let mut usage_doc = json!({
        "providers": [
            { "provider": "codex" },
            { "provider": "command-code" },
            { "provider": "clinepass" }
        ]
    });
    attach_economics(&mut usage_doc, state);
    assert_eq!(
        usage_doc["economics_context"],
        json!({"period": "2027-02", "cohort": "fixes"})
    );
    assert!(usage_doc["providers"][0]["economics"].is_object());
    assert!(usage_doc["providers"][1]["economics"].is_object());
    assert!(usage_doc["providers"][2]["economics"].is_null());

    // A comparison that somebody copied in with ordinary file rights counts just the same.
    let private_doc = usage_doc.clone();
    for entry in fs::read_dir(state.join("evidence")).unwrap() {
        fs::set_permissions(entry.unwrap().path(), Permissions::from_mode(0o644)).unwrap();
    }
    fs::set_permissions(state.join("economics.json"), Permissions::from_mode(0o644)).unwrap();
    for row in usage_doc["providers"].as_array_mut().unwrap() {
        row["economics"] = Value::Null;
    }
    attach_economics(&mut usage_doc, state);
    assert_eq!(usage_doc, private_doc);

    let ranked = rank_providers(
        usage_doc["providers"].as_array().unwrap(),
        Some(&usage_doc["economics_context"]),
    );
    assert_eq!(ranked[0].id, "codex");
    assert_eq!(ranked[0].value_rank, Some(1));
    assert_eq!(ranked[1].id, "command-code");
    assert_eq!(ranked[1].value_rank, Some(2));
    assert_eq!(ranked[2].value_status, "unranked");

    // Tampering with an embedded source leaf breaks verify_leaf (on allocation leaf) and attach_economics fails closed.
    let spend_sha = econ_doc["providers"]["codex"]["spend_sha256"]
        .as_str()
        .unwrap();
    let spend_doc: Value = serde_json::from_slice(
        &fs::read(state.join("evidence").join(format!("{spend_sha}.json"))).unwrap(),
    )
    .unwrap();
    let alloc_leaf_sha = spend_doc["charges"][0]["evidence_sha256"].as_str().unwrap();
    assert!(verify_leaf(state, alloc_leaf_sha).is_ok());
    fs::write(&src_leaf, b"tampered").unwrap();
    assert!(verify_leaf(state, alloc_leaf_sha).is_err());
    attach_economics(&mut usage_doc, state);
    assert!(usage_doc["providers"][0]["economics"].is_null());

    // Bad UTF-8 in economics.json is ignored cleanly by attach_economics.
    let mut bad_doc = json!({ "providers": [{ "provider": "codex" }] });
    write_atomic(&state.join("economics.json"), &[0xff, 0xfe]).unwrap();
    attach_economics(&mut bad_doc, state);
    assert!(bad_doc.get("economics_context").is_none());
}

#[test]
fn publish_refuses_missing_attestation_pending_gaps_tampered_proof_shared_invoice_and_unresolved_inbox(
) {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let now = utc("2027-03-10T00:00:00Z");

    let base_req = |providers: Vec<&str>, attest: bool| PublishRequest {
        state_dir: state.to_path_buf(),
        start: "2027-02-01T00:00:00Z".into(),
        end: "2027-03-01T00:00:00Z".into(),
        period: "2027-02".into(),
        cohort: "fixes".into(),
        providers: providers.into_iter().map(str::to_string).collect(),
        attest_complete: attest,
        attested_by: Some("operator".into()),
    };

    // Pending task refuses publication.
    seed_terminal_task(state, "codex", "fixes", "validated", true);
    write_simple_invoice(
        state,
        "codex",
        "i1",
        "10",
        Some("2027-02-01T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        b"inv-a",
    );
    assert!(publish_at(&base_req(vec!["codex"], true), now).is_err());
    assert!(!state.join("economics.json").exists());

    // Valid task, missing --attest-complete refused.
    fs::remove_file(state.join("outcome-ledger.json")).unwrap();
    seed_terminal_task(state, "codex", "fixes", "validated", false);
    assert!(publish_at(&base_req(vec!["codex"], false), now).is_err());

    // Unresolved inbox blocks publication.
    let inbox = state.join("outcome-events");
    fs::create_dir(&inbox).unwrap();
    fs::write(inbox.join("partial.jsonl"), "{\"type\":").unwrap();
    assert!(publish_at(&base_req(vec!["codex"], true), now).is_err());
    fs::remove_dir_all(&inbox).unwrap();

    // Non-covering billing interval refused.
    fs::remove_file(state.join("billing-ledger.json")).unwrap();
    write_simple_invoice(
        state,
        "codex",
        "i1",
        "10",
        Some("2027-02-15T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        b"inv-b",
    );
    assert!(publish_at(&base_req(vec!["codex"], true), now).is_err());

    // Unknown service dates refused.
    fs::remove_file(state.join("billing-ledger.json")).unwrap();
    write_simple_invoice(state, "codex", "i1", "10", None, None, b"inv-c");
    assert!(publish_at(&base_req(vec!["codex"], true), now).is_err());

    // Shared invoice evidence across two providers refused.
    fs::remove_file(state.join("billing-ledger.json")).unwrap();
    seed_terminal_task(state, "command-code", "fixes", "validated", false);
    let shared_bytes = b"shared-invoice-leaf";
    write_simple_invoice(
        state,
        "codex",
        "i1",
        "10",
        Some("2027-02-01T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        shared_bytes,
    );
    write_simple_invoice(
        state,
        "command-code",
        "i2",
        "10",
        Some("2027-02-01T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        shared_bytes,
    );
    assert!(publish_at(&base_req(vec!["codex", "command-code"], true), now).is_err());
    assert!(!state.join("economics.json").exists());

    // Successful publish followed by failed publish preserves existing economics.json byte-for-byte.
    fs::remove_file(state.join("billing-ledger.json")).unwrap();
    write_simple_invoice(
        state,
        "codex",
        "i1",
        "10",
        Some("2027-02-01T00:00:00Z"),
        Some("2027-03-01T00:00:00Z"),
        b"inv-codex-ok",
    );
    publish_at(&base_req(vec!["codex"], true), now).unwrap();
    let before = fs::read(state.join("economics.json")).unwrap();
    assert!(publish_at(&base_req(vec!["codex", "command-code"], true), now).is_err());
    assert_eq!(fs::read(state.join("economics.json")).unwrap(), before);

    // Tampered retained outcome proof refuses publication.
    let loaded = ledger::load_shared(&state.join("outcome-ledger.json")).unwrap();
    let proof_sha = &loaded.tasks[&sha256(b"job-codex")].validation_evidence[0];
    fs::write(
        state
            .join("outcome-ledger.json.evidence")
            .join(format!("{proof_sha}.bin")),
        b"changed",
    )
    .unwrap();
    assert!(publish_at(&base_req(vec!["codex"], true), now).is_err());
}

// ------------------------------------------------------------------ Task Runner & Review

fn counts_for(state: &Path, provider: &str) -> Value {
    ledger::summarize_all(
        &state.join("outcome-ledger.json"),
        provider,
        "2000-01-01T00:00:00Z",
        "2100-01-01T00:00:00Z",
    )
    .unwrap()["counts"]
        .clone()
}

#[test]
fn runner_never_validates_on_zero_exit_hides_argv_and_runs_without_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let secret = "private-prompt-token-999";

    let receipt = runner::run_task(
        state,
        "codex",
        "tests",
        "run-1",
        &["true".into(), secret.into()],
        None,
        Some("Echo run"),
    )
    .unwrap();
    assert_eq!(receipt["exit_code"], 0);
    assert_eq!(
        receipt["argv_sha256"],
        sha256(format!(r#"["true","{secret}"]"#).as_bytes())
    );
    assert_eq!(
        counts_for(state, "codex"),
        json!({"tasks":1,"pending":1,"validated":0,"failed":0,"abandoned":0,"reworked":0,"turns":1,"errors":0})
    );
    let run_file = state.join("task-runner").join(format!(
        "run-{}.json",
        receipt["execution_id"].as_str().unwrap()
    ));
    let text = fs::read_to_string(run_file).unwrap();
    assert!(!text.contains(secret));
    assert!(!text.contains("stdout"));

    // Nonzero exit stays pending, not failed or error.
    let fail_rc = runner::run_task(
        state,
        "codex",
        "tests",
        "run-2",
        &["false".into()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(fail_rc["exit_code"], 1);
    assert_eq!(counts_for(state, "codex")["pending"], 2);
    assert_eq!(counts_for(state, "codex")["failed"], 0);
    assert_eq!(counts_for(state, "codex")["errors"], 0);

    // No shell interpretation: semicolon filename created literally.
    let literal = state.join("literal;touch-owned");
    runner::run_task(
        state,
        "codex",
        "tests",
        "run-3",
        &["touch".into(), literal.to_string_lossy().into_owned()],
        None,
        None,
    )
    .unwrap();
    assert!(literal.exists());
    assert!(!state.join("touch-owned").exists());
}

#[test]
fn runner_verify_accept_rework_artifact_binding_and_crash_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let src_patch = state.join("source.patch");
    fs::write(&src_patch, b"diff --git a/x b/x\n").unwrap();
    let artifact = state.join("output.patch");

    let run = runner::run_task(
        state,
        "codex",
        "fixes",
        "task-art",
        &[
            "cp".into(),
            src_patch.to_string_lossy().into_owned(),
            artifact.to_string_lossy().into_owned(),
        ],
        Some(&artifact),
        Some("Patch output"),
    )
    .unwrap();
    assert_eq!(run["artifact_bound"], true);
    assert_eq!(run["artifact_sha256"], sha256(b"diff --git a/x b/x\n"));

    // Empty check command refused; failing check refuses acceptance; passing check still stays pending.
    assert!(runner::verify_task(state, "task-art", "rev", &[], None).is_err());
    let bad_chk = runner::verify_task(state, "task-art", "rev", &["false".into()], None).unwrap();
    assert_eq!(bad_chk["exit_code"], 1);
    assert!(runner::accept_task(state, "task-art", "rev", None, None).is_err());

    let ok_chk = runner::verify_task(
        state,
        "task-art",
        "rev",
        &["true".into()],
        Some("Smoke check"),
    )
    .unwrap();
    assert_eq!(ok_chk["exit_code"], 0);
    assert_eq!(ok_chk["artifact_unchanged"], true);
    assert_eq!(counts_for(state, "codex")["pending"], 1);
    assert_eq!(counts_for(state, "codex")["validated"], 0);

    // Changing artifact after checks refuses acceptance; symlink artifact is refused on run.
    let sym_art = state.join("sym.patch");
    symlink(&src_patch, &sym_art).unwrap();
    let sym_run = runner::run_task(
        state,
        "command-code",
        "fixes",
        "task-sym-art",
        &["true".into()],
        Some(&sym_art),
        None,
    )
    .unwrap();
    assert_eq!(sym_run["artifact_error"], "ArtifactUnavailable");
    assert!(runner::accept_task(state, "task-sym-art", "rev", None, None).is_err());

    fs::write(&artifact, b"tampered patch").unwrap();
    assert!(runner::accept_task(state, "task-art", "rev", None, None).is_err());
    fs::write(&artifact, b"diff --git a/x b/x\n").unwrap();

    // Explicit acceptance validates and is idempotent; crash recovery works if acceptance meta was lost.
    let acc = runner::accept_task(state, "task-art", "independent rev", None, None).unwrap();
    assert_eq!(acc["status"], "validated");
    assert_eq!(acc["duplicate"], false);
    assert_eq!(counts_for(state, "codex")["validated"], 1);

    let dup = runner::accept_task(state, "task-art", "independent rev", None, None).unwrap();
    assert_eq!(dup["duplicate"], true);
    assert_eq!(dup["recovered"], false);

    let meta_path = state
        .join("task-runner")
        .join(format!("task-{}.json", sha256(b"task-art")));
    let mut meta: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    meta["acceptance"] = Value::Null;
    write_atomic(&meta_path, serde_json::to_vec(&meta).unwrap().as_slice()).unwrap();
    let rec = runner::accept_task(state, "task-art", "independent rev", None, None).unwrap();
    assert_eq!(rec["duplicate"], true);
    assert_eq!(rec["recovered"], true);

    // Rerunning a terminal task reopens it, increments rework, and invalidates prior verification.
    runner::run_task(
        state,
        "codex",
        "fixes",
        "task-art",
        &["true".into()],
        None,
        None,
    )
    .unwrap();
    let counts = counts_for(state, "codex");
    assert_eq!(
        (
            &counts["tasks"],
            &counts["pending"],
            &counts["turns"],
            &counts["reworked"]
        ),
        (&json!(1), &json!(1), &json!(2), &json!(1))
    );
    assert!(runner::accept_task(state, "task-art", "independent rev", None, None).is_err());

    // Changing provider or cohort on existing task is refused.
    assert!(runner::run_task(
        state,
        "claude-code",
        "fixes",
        "task-art",
        &["true".into()],
        None,
        None
    )
    .is_err());
    assert!(runner::run_task(
        state,
        "codex",
        "other",
        "task-art",
        &["true".into()],
        None,
        None
    )
    .is_err());

    // Command that fails to launch records launch_error and blocks verify & accept.
    let missing = runner::run_task(
        state,
        "codex",
        "fixes",
        "task-missing",
        &[state.join("no-such-bin").to_string_lossy().into_owned()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(missing["launch_error"], "FileNotFoundError");
    assert!(runner::verify_task(state, "task-missing", "rev", &["true".into()], None).is_err());
    assert!(runner::accept_task(state, "task-missing", "rev", None, None).is_err());

    // Interrupted (status="running") run receipt, mid-execution state clearing, and tampered receipt.
    let _ = runner::run_task(
        state,
        "codex",
        "fixes",
        "task-int",
        &["true".into()],
        None,
        None,
    )
    .unwrap();
    runner::verify_task(state, "task-int", "rev", &["true".into()], None).unwrap();
    let int_meta_path = state
        .join("task-runner")
        .join(format!("task-{}.json", sha256(b"task-int")));
    // Verify `run_task` clears prior verification and persists status="running" BEFORE child exec.
    let mid_run_snap = state.join("mid-run-meta.json");
    let run_int = runner::run_task(
        state,
        "codex",
        "fixes",
        "task-int",
        &[
            "cp".into(),
            int_meta_path.to_string_lossy().into_owned(),
            mid_run_snap.to_string_lossy().into_owned(),
        ],
        None,
        None,
    )
    .unwrap();
    let mid_run: Value = serde_json::from_slice(&fs::read(&mid_run_snap).unwrap()).unwrap();
    assert_eq!(mid_run["latest_execution"]["status"], "running");
    assert_eq!(mid_run["latest_verification"], Value::Null);
    assert_eq!(mid_run["acceptance"], Value::Null);
    // Verify `verify_task` clears prior verification BEFORE child exec.
    runner::verify_task(state, "task-int", "rev", &["true".into()], None).unwrap();
    let mid_ver_snap = state.join("mid-ver-meta.json");
    runner::verify_task(
        state,
        "task-int",
        "rev",
        &[
            "cp".into(),
            int_meta_path.to_string_lossy().into_owned(),
            mid_ver_snap.to_string_lossy().into_owned(),
        ],
        None,
    )
    .unwrap();
    let mid_ver: Value = serde_json::from_slice(&fs::read(&mid_ver_snap).unwrap()).unwrap();
    assert_eq!(mid_ver["latest_verification"], Value::Null);
    assert_eq!(mid_ver["acceptance"], Value::Null);
    let run_file = state.join("task-runner").join(format!(
        "run-{}.json",
        run_int["execution_id"].as_str().unwrap()
    ));
    write_atomic(&run_file, b"{}").unwrap();
    assert!(runner::accept_task(state, "task-int", "rev", None, None).is_err());
    let mut int_meta: Value = serde_json::from_slice(&fs::read(&int_meta_path).unwrap()).unwrap();
    int_meta["latest_execution"]["status"] = json!("running");
    write_atomic(
        &int_meta_path,
        serde_json::to_vec(&int_meta).unwrap().as_slice(),
    )
    .unwrap();
    assert!(runner::verify_task(state, "task-int", "rev", &["true".into()], None).is_err());
    assert!(runner::accept_task(state, "task-int", "rev", None, None).is_err());
}

#[test]
fn review_sanitizes_enforces_semantic_confirmation_locks_and_isolates_corrupt_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let task_id = "private-review-item";
    let task_ref = sha256(task_id.as_bytes());
    let artifact = state.join("private-out.txt");
    fs::write(&artifact, b"artifact-body").unwrap();

    assert_eq!(review::review_list(state, 100).unwrap()["tasks"], json!([]));

    let run = runner::run_task(
        state,
        "codex",
        "review-cohort",
        task_id,
        &["true".into()],
        Some(&artifact),
        Some("Review label"),
    )
    .unwrap();
    let chk = runner::verify_task(
        state,
        task_id,
        "auditor",
        &["true".into()],
        Some("Unit checks"),
    )
    .unwrap();
    let list = review::review_list(state, 100).unwrap();
    let row = &list["tasks"][0];
    assert_eq!(row["can_accept"], true);
    assert_eq!(row["label"], "Review label");
    assert_eq!(row["verification"]["check_label"], "Unit checks");
    let serialized = list.to_string();
    for secret in [
        task_id,
        &artifact.to_string_lossy(),
        "argv_sha256",
        "latest_execution_artifact_path",
    ] {
        assert!(!serialized.contains(secret));
    }

    // Without semantic_accepted, decide refuses.
    let exec_id = run["execution_id"].as_str().unwrap();
    let ver_sha = chk["verification_sha256"].as_str().unwrap();
    assert!(review::decide(
        state,
        &task_ref,
        "auditor",
        "accept",
        exec_id,
        Some(ver_sha),
        false
    )
    .is_err());

    // Busy lock: review_list succeeds without waiting, decide fails immediately.
    {
        let _busy = runner::lock_task(&state.join("task-runner"), &task_ref, true).unwrap();
        assert_eq!(
            review::review_list(state, 100).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(review::decide(
            state,
            &task_ref,
            "auditor",
            "accept",
            exec_id,
            Some(ver_sha),
            true
        )
        .is_err());
    }

    // Stale verification refused after re-verify.
    let chk2 = runner::verify_task(state, task_id, "auditor", &["true".into()], None).unwrap();
    let ver_sha2 = chk2["verification_sha256"].as_str().unwrap();
    assert!(review::decide(
        state,
        &task_ref,
        "auditor",
        "accept",
        exec_id,
        Some(ver_sha),
        true
    )
    .is_err());

    // Tampered verification receipt sets can_accept = false and refuses decide.
    let ver_file = state
        .join("task-runner")
        .join(format!("verification-{ver_sha2}.json"));
    let orig_ver = fs::read(&ver_file).unwrap();
    write_atomic(&ver_file, b"{}").unwrap();
    assert_eq!(
        review::review_list(state, 100).unwrap()["tasks"][0]["can_accept"],
        false
    );
    assert!(review::decide(
        state,
        &task_ref,
        "auditor",
        "accept",
        exec_id,
        Some(ver_sha2),
        true
    )
    .is_err());
    write_atomic(&ver_file, &orig_ver).unwrap();

    // Valid semantic decision succeeds and is idempotent.
    let ok = review::decide(
        state,
        &task_ref,
        "auditor",
        "accept",
        exec_id,
        Some(ver_sha2),
        true,
    )
    .unwrap();
    assert_eq!(
        (&ok["ok"], &ok["status"]),
        (&json!(true), &json!("validated"))
    );
    let dup = review::decide(
        state,
        &task_ref,
        "auditor",
        "accept",
        exec_id,
        Some(ver_sha2),
        true,
    )
    .unwrap();
    assert_eq!(dup["duplicate"], true);
    assert_eq!(
        review::review_list(state, 100).unwrap()["tasks"][0]["can_accept"],
        false
    );

    // Fail decision records private decision attestation; corrupt metadata is isolated; path traversal refused.
    let run2 = runner::run_task(
        state,
        "codex",
        "review-cohort",
        "task-fail-ui",
        &["true".into()],
        None,
        None,
    )
    .unwrap();
    let ref2 = sha256(b"task-fail-ui");
    let fail_res = review::decide(
        state,
        &ref2,
        "auditor-two",
        "fail",
        run2["execution_id"].as_str().unwrap(),
        None,
        false,
    )
    .unwrap();
    assert_eq!(fail_res["status"], "failed");
    assert!(fs::read_dir(state.join("task-runner"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("decision-")));

    // Corrupt and bad-UTF-8 metadata files are counted as unavailable without breaking other tasks.
    let corrupt_path = state
        .join("task-runner")
        .join(format!("task-{}.json", "a".repeat(64)));
    write_atomic(&corrupt_path, b"{bad").unwrap();
    let bad_utf8_path = state
        .join("task-runner")
        .join(format!("task-{}.json", "b".repeat(64)));
    write_atomic(&bad_utf8_path, &[0xff, 0xfe]).unwrap();
    assert_eq!(review::review_list(state, 100).unwrap()["unavailable"], 2);
    assert!(review::decide(state, "../escape", "auditor", "fail", exec_id, None, false).is_err());

    // Limit truncation check (limit = 1 with 2 valid tasks).
    let limited = review::review_list(state, 1).unwrap();
    assert_eq!(limited["truncated"], true);
}

// ------------------------------------------------------------------ CLI binary tmos-ai-task

#[test]
fn cli_tmos_ai_task_end_to_end_all_subcommands_and_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_tmos-ai-task");
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path();
    let state_str = state.to_string_lossy().into_owned();

    // 1. run returns exact child exit code (0, 1, 127) and exit 2 on empty command.
    let r0 = Command::new(bin)
        .args([
            "run",
            "--state-dir",
            &state_str,
            "--provider",
            "codex",
            "--cohort",
            "cli-test",
            "--task-id",
            "cli-1",
            "--label",
            "CLI task",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(r0.status.code(), Some(0));
    let r0_json: Value = serde_json::from_slice(&r0.stdout).unwrap();
    assert_eq!(r0_json["exit_code"], 0);

    let r1 = Command::new(bin)
        .args([
            "run",
            "--state-dir",
            &state_str,
            "--provider",
            "codex",
            "--cohort",
            "cli-test",
            "--task-id",
            "cli-2",
            "--",
            "false",
        ])
        .output()
        .unwrap();
    assert_eq!(r1.status.code(), Some(1));

    let r127 = Command::new(bin)
        .args([
            "run",
            "--state-dir",
            &state_str,
            "--provider",
            "codex",
            "--cohort",
            "cli-test",
            "--task-id",
            "cli-3",
            "--",
            "/nonexistent-binary-xyz",
        ])
        .output()
        .unwrap();
    assert_eq!(r127.status.code(), Some(127));

    let r_empty = Command::new(bin)
        .args([
            "run",
            "--state-dir",
            &state_str,
            "--provider",
            "codex",
            "--cohort",
            "cli-test",
            "--task-id",
            "cli-4",
            "--",
        ])
        .output()
        .unwrap();
    assert_eq!(r_empty.status.code(), Some(2));

    // 2. verify + accept on cli-1; fail on cli-2; abandon on cli-3.
    let v_fail = Command::new(bin)
        .args([
            "verify",
            "--state-dir",
            &state_str,
            "--task-id",
            "cli-1",
            "--reviewer",
            "cli-rev",
            "--",
            "false",
        ])
        .output()
        .unwrap();
    assert_eq!(v_fail.status.code(), Some(1));

    let v_ok = Command::new(bin)
        .args([
            "verify",
            "--state-dir",
            &state_str,
            "--task-id",
            "cli-1",
            "--reviewer",
            "cli-rev",
            "--check-label",
            "True check",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(v_ok.status.code(), Some(0));

    let acc = Command::new(bin)
        .args([
            "accept",
            "--state-dir",
            &state_str,
            "--task-id",
            "cli-1",
            "--reviewer",
            "cli-rev",
        ])
        .output()
        .unwrap();
    assert_eq!(acc.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&acc.stdout).unwrap()["status"],
        "validated"
    );

    let fail = Command::new(bin)
        .args(["fail", "--state-dir", &state_str, "--task-id", "cli-2"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&fail.stdout).unwrap()["status"],
        "failed"
    );

    let ab = Command::new(bin)
        .args(["abandon", "--state-dir", &state_str, "--task-id", "cli-3"])
        .output()
        .unwrap();
    assert_eq!(ab.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&ab.stdout).unwrap()["status"],
        "abandoned"
    );

    // 3. review (bare default list, explicit list, and decide error JSON on stdout with exit 2).
    let rev_bare = Command::new(bin)
        .args(["review", "--state-dir", &state_str])
        .output()
        .unwrap();
    assert_eq!(rev_bare.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&rev_bare.stdout).unwrap()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let rev_err = Command::new(bin)
        .args([
            "review",
            "decide",
            "--state-dir",
            &state_str,
            "--task-ref",
            "bad",
            "--reviewer",
            "r",
            "--decision",
            "fail",
            "--expected-run",
            "bad",
        ])
        .output()
        .unwrap();
    assert_eq!(rev_err.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&rev_err.stdout).unwrap()["ok"],
        false
    );

    // 4. ledger ingest, summary, summary-all.
    let lp = state.join("cli-ledger.json");
    let ev_file = state.join("cli-events.jsonl");
    fs::write(
        &ev_file,
        format!(
            "{}\n",
            json!({"type":"task_registered","event_id":"le-1","task_id":"lt-1","provider":"codex","cohort":"c1","started_at":"2026-06-05T00:00:00Z"})
        ),
    )
    .unwrap();
    let l_ing = Command::new(bin)
        .args([
            "ledger",
            "ingest",
            "--ledger",
            &lp.to_string_lossy(),
            "--events",
            &ev_file.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert_eq!(l_ing.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&l_ing.stdout).unwrap()["applied"],
        1
    );

    let l_sum = Command::new(bin)
        .args([
            "ledger",
            "summary",
            "--ledger",
            &lp.to_string_lossy(),
            "--provider",
            "codex",
            "--cohort",
            "c1",
            "--start",
            "2026-06-01T00:00:00Z",
            "--end",
            "2026-07-01T00:00:00Z",
        ])
        .output()
        .unwrap();
    assert_eq!(l_sum.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&l_sum.stdout).unwrap()["counts"]["tasks"],
        1
    );

    let l_all = Command::new(bin)
        .args([
            "ledger",
            "summary-all",
            "--ledger",
            &lp.to_string_lossy(),
            "--provider",
            "codex",
            "--start",
            "2026-06-01T00:00:00Z",
            "--end",
            "2026-07-01T00:00:00Z",
        ])
        .output()
        .unwrap();
    assert_eq!(l_all.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&l_all.stdout).unwrap()["by_cohort"]["c1"]["tasks"],
        1
    );

    // 5. publish CLI (refused without --attest-complete, succeeds with --attest-complete).
    let pub_dir = tempfile::tempdir().unwrap();
    let pub_str = pub_dir.path().to_string_lossy().into_owned();
    let pub_ev = pub_dir.path().join("seed.jsonl");
    let proof_path = pub_dir.path().join("p.json");
    let proof_sha = write_attestation(&proof_path, "pub-1", "2026-05-05T12:00:00Z");
    fs::write(
        &pub_ev,
        format!(
            "{}\n{}\n",
            json!({"type":"task_registered","event_id":"pr-1","task_id":"pub-1","provider":"codex","cohort":"fixes","started_at":"2026-05-05T10:00:00Z"}),
            json!({"type":"task_finalized","event_id":"pf-1","task_id":"pub-1","status":"validated","occurred_at":"2026-05-05T12:10:00Z","evidence_path":proof_path.to_string_lossy(),"evidence_sha256":proof_sha})
        ),
    )
    .unwrap();
    let ing_pub = Command::new(bin)
        .args([
            "ledger",
            "ingest",
            "--ledger",
            &pub_dir.path().join("outcome-ledger.json").to_string_lossy(),
            "--events",
            &pub_ev.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert_eq!(ing_pub.status.code(), Some(0));
    write_simple_invoice(
        pub_dir.path(),
        "codex",
        "b-1",
        "20",
        Some("2026-05-01T00:00:00Z"),
        Some("2026-06-01T00:00:00Z"),
        b"cli-bill",
    );

    let p_no = Command::new(bin)
        .args([
            "publish",
            "--state-dir",
            &pub_str,
            "--start",
            "2026-05-01T00:00:00Z",
            "--end",
            "2026-06-01T00:00:00Z",
            "--period",
            "2026-05",
            "--cohort",
            "fixes",
            "--provider",
            "codex",
        ])
        .output()
        .unwrap();
    assert_eq!(p_no.status.code(), Some(2));

    let p_ok = Command::new(bin)
        .args([
            "publish",
            "--state-dir",
            &pub_str,
            "--start",
            "2026-05-01T00:00:00Z",
            "--end",
            "2026-06-01T00:00:00Z",
            "--period",
            "2026-05",
            "--cohort",
            "fixes",
            "--provider",
            "codex",
            "--attest-complete",
            "--attestor",
            "cli-op",
        ])
        .output()
        .unwrap();
    assert_eq!(p_ok.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&p_ok.stdout).unwrap()["coverage_complete"],
        true
    );
}
