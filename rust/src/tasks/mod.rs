//! Private task outcome ledger, inbox ingestion, observed model value,
//! strict comparison publishing, explicit task wrapper, and review queue.
pub mod cli;
pub mod economics;
pub(crate) mod format;
pub mod ingest;
pub mod ledger;
pub mod publish;
pub mod review;
pub mod runner;
pub mod value;

use crate::private_file::PrivateFileError;
use thiserror::Error;

pub use economics::attach_economics;
pub use ingest::attach_import;
pub use value::attach_value;

#[derive(Debug, Error)]
pub enum TaskError {
    #[error("{0}")]
    PrivateFile(#[from] PrivateFileError),
    #[error("invalid JSON data")]
    InvalidJson,
    #[error("timestamp must be a valid timezone-aware ISO-8601 instant")]
    InvalidTimestamp,
    #[error("{0} must be a valid ISO-8601 time with a timezone")]
    NamedTimestamp(&'static str),
    #[error("invalid JSON on event line {0}")]
    InvalidEventLine(usize),
    #[error("no observed tasks for {0} in requested cohort and interval")]
    NoObservedTasks(String),
    #[error("invalid USD amount")]
    InvalidMoney,
    #[error("label must contain 1-120 printable characters")]
    InvalidLabel,
    #[error("random byte source unavailable")]
    RandomUnavailable,
    #[error("{0}")]
    Ledger(&'static str),
    #[error("{0}")]
    Ingest(&'static str),
    #[error("{0}")]
    Economics(&'static str),
    #[error("{0}")]
    Value(&'static str),
    #[error("{0}")]
    Publish(&'static str),
    #[error("{0}")]
    Runner(&'static str),
    #[error("{0}")]
    Review(&'static str),
}
