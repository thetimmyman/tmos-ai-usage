//! One part of a collector pass on its own (local history, outcomes, reports), for the integration
//! tests. scripts/build.sh does not install it.
use chrono::{DateTime, Utc};
use clap::Parser;
use std::{io, path::PathBuf};
use tmos_ai_usage::stats::{secondary_history, stats_for};

#[derive(Parser)]
struct Args {
    #[arg(value_parser = ["codex", "claude-code", "clinepass", "command-code", "opencode-go", "antigravity", "outcomes", "inbox", "reports", "cline-history"])]
    provider: String,
    at: DateTime<Utc>,
    state: PathBuf,
    #[arg(long, requires = "root")]
    account: Option<String>,
    #[arg(long, requires = "account")]
    root: Option<PathBuf>,
}

fn main() -> Result<(), serde_json::Error> {
    let args = Args::parse();
    #[cfg(unix)]
    let state = match tmos_ai_usage::private_file::resolve_state_dir(&args.state) {
        Ok(dir) => dir,
        Err(_) => std::process::exit(1),
    };
    #[cfg(not(unix))]
    let state = args.state;
    if let (Some(id), Some(root)) = (&args.account, &args.root) {
        let Some(history) = secondary_history(&args.provider, id, root, args.at, &state) else {
            std::process::exit(2);
        };
        return serde_json::to_writer(io::stdout().lock(), &history);
    }
    if args.provider == "cline-history" {
        #[cfg(unix)]
        match tmos_ai_usage::cline::capture(&state, args.at) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => std::process::exit(2),
            Err(_) => std::process::exit(1),
        }
        #[cfg(not(unix))]
        std::process::exit(1);
    }
    if args.provider == "reports" {
        #[cfg(unix)]
        if let Some(result) = tmos_ai_usage::reports::reconcile(&state) {
            return match result {
                tmos_ai_usage::reports::Publication::Current => Ok(()),
                tmos_ai_usage::reports::Publication::Replace(rows) => {
                    serde_json::to_writer(io::stdout().lock(), &rows)
                }
            };
        }
        std::process::exit(1);
    }
    if args.provider == "inbox" {
        #[cfg(unix)]
        if tmos_ai_usage::outcomes::stable_inbox(&state, args.at).is_some() {
            return Ok(());
        }
        std::process::exit(1);
    }
    if args.provider == "outcomes" {
        #[cfg(unix)]
        if let Some(rows) = tmos_ai_usage::outcomes::summarize(&state, args.at) {
            return serde_json::to_writer(io::stdout().lock(), &rows);
        }
        // No untrusted input, file path or evidence escapes on failure.
        std::process::exit(1);
    }
    let history = stats_for(&args.provider, args.at, &state, None);
    serde_json::to_writer(io::stdout().lock(), &history)
}
