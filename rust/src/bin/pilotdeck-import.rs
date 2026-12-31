//! CLI for importing PilotDeck gateway and egress logs into a private JSON ledger.

use clap::Parser;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(unix)]
use tmos_ai_usage::pilotdeck::{
    import_paths, validate_summary_target, write_private_document, ParseOptions, PilotDeckError,
    MATCH_WINDOW_MS,
};
#[cfg(unix)]
use tmos_ai_usage::private_file::resolve_state_file;
#[cfg(unix)]
use tmos_ai_usage::schema::expand_tilde;

#[derive(Parser, Debug)]
#[command(
    name = "pilotdeck-import",
    about = "Import a PilotDeck driver log as a private, deduplicated usage ledger."
)]
struct Cli {
    #[arg(long = "log", required = true)]
    logs: Vec<PathBuf>,
    #[arg(long)]
    ledger: PathBuf,
    #[arg(long)]
    summary: Option<PathBuf>,
    #[arg(long)]
    session_per_log: bool,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long, default_value_t = 300.0)]
    hidden_window_seconds: f64,
    #[arg(long, default_value_t = MATCH_WINDOW_MS)]
    match_window_ms: u64,
    #[arg(long)]
    strict: bool,
}

#[cfg(unix)]
fn run(cli: Cli) -> Result<String, PilotDeckError> {
    if cli
        .session_id
        .as_deref()
        .is_some_and(|s| s.trim().is_empty())
    {
        return Err(PilotDeckError::InvalidOption("session-id must be nonempty"));
    }
    if !cli.hidden_window_seconds.is_finite() || cli.hidden_window_seconds < 0.0 {
        return Err(PilotDeckError::InvalidOption(
            "hidden-window-seconds must be a finite non-negative number",
        ));
    }
    let hidden_ms = (cli.hidden_window_seconds * 1000.0).trunc();
    if hidden_ms >= u64::MAX as f64 {
        return Err(PilotDeckError::InvalidOption(
            "hidden-window-seconds is out of range",
        ));
    }
    let expand = |p: &PathBuf| p.to_str().map(expand_tilde).unwrap_or_else(|| p.clone());
    let ledger = resolve_state_file(&expand(&cli.ledger))?;
    let summary = cli
        .summary
        .as_ref()
        .map(|s| resolve_state_file(&expand(s)))
        .transpose()?;
    if let Some(ref summary) = summary {
        validate_summary_target(summary, &ledger, &cli.logs)?;
    }
    let options = ParseOptions {
        session_id: cli.session_id,
        session_per_log: cli.session_per_log,
        hidden_window_ms: hidden_ms as u64,
        match_window_ms: cli.match_window_ms,
        ..ParseOptions::default()
    };
    let report = import_paths(&cli.logs, &ledger, options, cli.strict)?;
    if let Some(ref summary) = summary {
        let summary_doc = report.get("ledger").ok_or(PilotDeckError::Serialize)?;
        write_private_document(summary, summary_doc)?;
    }
    serde_json::to_string_pretty(&report).map_err(|_| PilotDeckError::Serialize)
}

#[cfg(unix)]
fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Import failed: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("Import failed: unix platform required");
    ExitCode::from(2)
}
