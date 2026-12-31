//! Core PilotDeck types, constants, and errors.

use crate::pilotdeck::digest::compute_record_hash;
use crate::private_file::PrivateFileError;
use serde::{Deserialize, Serialize};
use std::io;
use thiserror::Error;

pub const APP: &str = "pilotdeck";
pub const SCHEMA_VERSION: u32 = 1;
pub const HIDDEN_WINDOW_MS: u64 = 300_000;
pub const MATCH_WINDOW_MS: u64 = 1_000;
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_LEDGER_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_REPORTED_REJECTIONS: usize = 100;

pub const RECEIPT_NOTE: &str = "A hidden call is counted but not priced: the egress log carries no tokens, so token totals are a lower bound unless the driver labelled the call with usage. A model is never inferred for a call the log does not name.";
pub const SUMMARY_NOTE: &str = "Hidden-call tokens are not observable from this source; the calls are complete, their price is not. Coverage is never complete for a period.";
pub const COVERAGE_SCOPE: &str = "driver event stream and egress request log only";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallType {
    UserDirect,
    MemoryFetch,
    TitleGeneration,
    JudgeEvaluation,
    SubagentCall,
    HiddenCall,
}

impl CallType {
    pub const ALL: [Self; 6] = [
        Self::UserDirect,
        Self::MemoryFetch,
        Self::TitleGeneration,
        Self::JudgeEvaluation,
        Self::SubagentCall,
        Self::HiddenCall,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserDirect => "user_direct",
            Self::MemoryFetch => "memory_fetch",
            Self::TitleGeneration => "title_generation",
            Self::JudgeEvaluation => "judge_evaluation",
            Self::SubagentCall => "subagent_call",
            Self::HiddenCall => "hidden_call",
        }
    }

    pub fn is_hidden(self) -> bool {
        matches!(
            self,
            Self::MemoryFetch | Self::TitleGeneration | Self::JudgeEvaluation | Self::HiddenCall
        )
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "user" | "user_direct" | "turn" | "turn_completed" => Some(Self::UserDirect),
            "memory" | "memory_fetch" | "memory_retrieval" | "memory_gate"
            | "memory_extraction" | "memory_index" => Some(Self::MemoryFetch),
            "title" | "title_generation" | "auto_title" | "session_title" => {
                Some(Self::TitleGeneration)
            }
            "judge" | "judge_evaluation" | "council" | "judge_pass" | "token_saver_judge" => {
                Some(Self::JudgeEvaluation)
            }
            "subagent" | "subagent_call" | "subagent_run" => Some(Self::SubagentCall),
            _ => None,
        }
    }

    pub fn from_event_kind(kind: &str) -> Option<Self> {
        match kind {
            "memory_fetch_completed" | "memory_retrieval_completed" => Some(Self::MemoryFetch),
            "title_generation_completed" | "title_completed" => Some(Self::TitleGeneration),
            "judge_completed" | "judge_evaluation_completed" => Some(Self::JudgeEvaluation),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Main,
    Subagent,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    Gateway,
    Driver,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Error,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RejectionCode {
    TruncatedJsonAtEof,
    InvalidJson,
    NotAnObject,
    LineTooLong,
    UnsupportedRecord,
    MissingSessionId,
    SessionIdConflict,
    MissingTimestamp,
    InvalidUsage,
    UnattributedEgress,
}

impl RejectionCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TruncatedJsonAtEof => "TRUNCATED_JSON_AT_EOF",
            Self::InvalidJson => "INVALID_JSON",
            Self::NotAnObject => "NOT_AN_OBJECT",
            Self::LineTooLong => "LINE_TOO_LONG",
            Self::UnsupportedRecord => "UNSUPPORTED_RECORD",
            Self::MissingSessionId => "MISSING_SESSION_ID",
            Self::SessionIdConflict => "SESSION_ID_CONFLICT",
            Self::MissingTimestamp => "MISSING_TIMESTAMP",
            Self::InvalidUsage => "INVALID_USAGE",
            Self::UnattributedEgress => "UNATTRIBUTED_EGRESS",
        }
    }
}

impl std::fmt::Display for RejectionCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

impl Tokens {
    pub fn any_some(self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_tokens.is_some()
            || self.reasoning_tokens.is_some()
    }

    /// True when any token count is not zero; used to filter rows that are not turns.
    pub fn any_nonzero(self) -> bool {
        self.input_tokens.is_some_and(|v| v > 0)
            || self.output_tokens.is_some_and(|v| v > 0)
            || self.cache_read_tokens.is_some_and(|v| v > 0)
            || self.cache_write_tokens.is_some_and(|v| v > 0)
            || self.reasoning_tokens.is_some_and(|v| v > 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerRecord {
    pub app: String,
    pub session_id: String,
    pub call_type: CallType,
    pub call_hash: String,
    pub source_sha256: String,
    pub role: Role,
    pub model: Option<String>,
    pub model_source: Option<ModelSource>,
    pub label_source: Option<String>,
    pub provider: Option<String>,
    pub subagent_type: Option<String>,
    pub label: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub tokens_observed: bool,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub session_offset_ms: u64,
    pub outcome: Outcome,
    pub final_event_missing: bool,
    pub record_hash: String,
}

impl LedgerRecord {
    pub(crate) fn new(
        session_id: String,
        call_type: CallType,
        call_hash: String,
        role: Role,
        started_at_ms: u64,
    ) -> Self {
        Self {
            app: APP.to_string(),
            session_id,
            call_type,
            call_hash,
            source_sha256: String::new(),
            role,
            model: None,
            model_source: None,
            label_source: None,
            provider: None,
            subagent_type: None,
            label: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            tokens_observed: false,
            started_at_ms,
            finished_at_ms: None,
            duration_ms: None,
            session_offset_ms: 0,
            outcome: Outcome::Unknown,
            final_event_missing: false,
            record_hash: String::new(),
        }
    }

    pub(crate) fn apply_tokens(&mut self, tokens: Option<Tokens>) {
        let t = tokens.unwrap_or_default();
        self.input_tokens = t.input_tokens;
        self.output_tokens = t.output_tokens;
        self.cache_read_tokens = t.cache_read_tokens;
        self.cache_write_tokens = t.cache_write_tokens;
        self.reasoning_tokens = t.reasoning_tokens;
        self.tokens_observed = tokens.is_some_and(Tokens::any_some);
    }

    pub(crate) fn finalize(mut self) -> Self {
        self.record_hash = compute_record_hash(&self);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEntry {
    pub source_key: String,
    pub sha256: String,
    pub label: String,
    pub lines: usize,
    pub rejected: usize,
    pub truncated: bool,
    pub supersedes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub schema_version: u32,
    pub app: String,
    pub sources: Vec<SourceEntry>,
    pub records: Vec<LedgerRecord>,
}

impl Ledger {
    pub fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            app: APP.to_string(),
            sources: Vec::new(),
            records: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub source: String,
    pub line: usize,
    pub code: RejectionCode,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParserCounts {
    pub lines: usize,
    pub blank: usize,
    pub control: usize,
    pub egress_requests: usize,
    pub egress_matched: usize,
    pub unlabelled_calls: usize,
    pub labelled_user_direct: usize,
    pub turns_without_usage: usize,
    pub sources_read: usize,
    pub sources_truncated: usize,
}

#[derive(Debug, Error)]
pub enum PilotDeckError {
    #[error("cannot read {name}: {}", if *kind == io::ErrorKind::NotFound { "file not found".to_string() } else { kind.to_string() })]
    CannotReadLog { name: String, kind: io::ErrorKind },
    #[error("the ledger must not overwrite a source log")]
    OverwriteSourceLog,
    #[error("summary must not overwrite a source log or the ledger")]
    OverwriteSummary,
    #[error("the pilotdeck ledger is not valid JSON")]
    InvalidLedgerJson,
    #[error("unsupported pilotdeck ledger")]
    UnsupportedLedger,
    #[error("an import must name its sources")]
    MissingSources,
    #[error("{0}")]
    InvalidLedgerRecord(&'static str),
    #[error("conflicting observations for an existing call; reconciliation required")]
    ConflictingObservation,
    #[error("{code}: refused to import a damaged log: {codes}")]
    StrictRejected { code: RejectionCode, codes: String },
    #[error("{0}")]
    InvalidOption(&'static str),
    #[error("{0}")]
    PrivateFile(#[from] PrivateFileError),
    #[error("failed to serialize ledger document")]
    Serialize,
}
