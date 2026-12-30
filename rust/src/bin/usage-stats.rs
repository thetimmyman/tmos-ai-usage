//! Local history or one complete outcome projection. The caller owns the collection lock,
//! provider requests, billing, outcomes and final document publication.
use chrono::{DateTime, Utc};
use clap::Parser;
use std::{io, path::PathBuf};
use tmos_ai_usage::stats::stats_for;

#[derive(Parser)]
struct Args {
    #[arg(value_parser = ["codex", "claude-code", "clinepass", "command-code", "opencode-go", "antigravity", "outcomes"])]
    provider: String,
    at: DateTime<Utc>,
    state: PathBuf,
}

fn main() -> Result<(), serde_json::Error> {
    let args = Args::parse();
    if args.provider == "outcomes" {
        #[cfg(unix)]
        if let Some(rows) = tmos_ai_usage::outcomes::summarize(&args.state, args.at) {
            return serde_json::to_writer(io::stdout().lock(), &rows);
        }
        // No untrusted input, file path or evidence escapes on failure.
        std::process::exit(1);
    }
    let history = stats_for(&args.provider, args.at, &args.state, None);
    serde_json::to_writer(io::stdout().lock(), &history)
}
