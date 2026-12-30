//! A single local history projection. The caller owns the collection lock,
//! provider requests, billing, outcomes and final document publication.
use chrono::{DateTime, Utc};
use clap::Parser;
use std::{io, path::PathBuf};
use tmos_ai_usage::stats::stats_for;

#[derive(Parser)]
struct Args {
    #[arg(value_parser = ["codex", "claude-code", "clinepass", "command-code"])]
    provider: String,
    at: DateTime<Utc>,
    state: PathBuf,
}

fn main() -> Result<(), serde_json::Error> {
    let args = Args::parse();
    let history = stats_for(&args.provider, args.at, &args.state, None);
    serde_json::to_writer(io::stdout().lock(), &history)
}
