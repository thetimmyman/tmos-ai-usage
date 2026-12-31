//! Python-compatible canonical JSON serialization and SHA-256 digests.
//!
//! Matches `json.dumps(v, sort_keys=True, separators=(",", ":"), allow_nan=False)` byte-for-byte,
//! including Python's default `ensure_ascii=True` escaping (`\uXXXX` and UTF-16 surrogate pairs).

use crate::pilotdeck::model::LedgerRecord;
use crate::schema::{py_json_compact, sha256_hex as schema_sha256_hex};
use serde_json::{json, Value};

const HASH_EXCLUDED: [&str; 3] = ["record_hash", "session_offset_ms", "source_sha256"];

pub(crate) fn python_json_compact(value: &Value) -> String {
    py_json_compact(value).unwrap_or_default()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    schema_sha256_hex(bytes)
}

pub(crate) fn digest_json(value: &Value) -> String {
    sha256_hex(python_json_compact(value).as_bytes())
}

pub fn log_key(name: &str) -> String {
    digest_json(&json!(["pilotdeck-source-v1", name]))
}

pub fn compute_record_hash(record: &LedgerRecord) -> String {
    let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        for key in HASH_EXCLUDED {
            obj.remove(key);
        }
    }
    digest_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pilotdeck::model::{CallType, ModelSource, Outcome, Role};

    #[test]
    fn python_json_escapes_control_chars_bmp_and_surrogate_pairs_identically() {
        let s = python_json_compact(&json!("a\"\\\x08\x0c\n\r\t\x01\x7f\u{00e9}\u{1d11e}"));
        assert_eq!(
            s,
            "\"a\\\"\\\\\\b\\f\\n\\r\\t\\u0001\\u007f\\u00e9\\ud834\\udd1e\""
        );
    }

    #[test]
    fn sha256_matches_fips_vector_and_fixed_python_json_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Exact Python output:
        // json.dumps(["pilotdeck-turn-v1", "session-alpha", "run-alpha-1"], sort_keys=True, separators=(",", ":"))
        let expected_text = "[\"pilotdeck-turn-v1\",\"session-alpha\",\"run-alpha-1\"]";
        let actual_text = python_json_compact(&json!([
            "pilotdeck-turn-v1",
            "session-alpha",
            "run-alpha-1"
        ]));
        assert_eq!(actual_text, expected_text);
        // Fixed SHA-256 of `expected_text` (matches Python's `pilotdeck.digest`).
        assert_eq!(
            digest_json(&json!([
                "pilotdeck-turn-v1",
                "session-alpha",
                "run-alpha-1"
            ])),
            "3d43fd2c87c68d29178a3505d9653de055d6dd1b7172e946bfa1659b19847763"
        );
    }

    #[test]
    fn record_hash_sorts_keys_excludes_derived_fields_and_escapes_unicode() {
        let mut rec = LedgerRecord::new(
            "sess-\u{00e9}".into(),
            CallType::UserDirect,
            digest_json(&json!(["pilotdeck-turn-v1", "sess-\u{00e9}", "run-1"])),
            Role::Main,
            1_768_471_200_100,
        );
        rec.model = Some("m".into());
        rec.model_source = Some(ModelSource::Gateway);
        rec.provider = Some("p".into());
        rec.input_tokens = Some(10);
        rec.output_tokens = Some(2);
        rec.tokens_observed = true;
        rec.finished_at_ms = Some(1_768_471_200_500);
        rec.duration_ms = Some(400);
        rec.outcome = Outcome::Success;
        rec.source_sha256 = "a".repeat(64);
        rec.session_offset_ms = 55;
        let h1 = compute_record_hash(&rec);
        rec.source_sha256 = "b".repeat(64);
        rec.session_offset_ms = 999;
        assert_eq!(h1, compute_record_hash(&rec));
        let json_text = python_json_compact(&serde_json::to_value(&rec).unwrap());
        assert!(json_text.contains("\"session_id\":\"sess-\\u00e9\""));
    }
}
