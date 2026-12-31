//! CLI for private, local-only TMOS AI Usage setup actions.

use clap::Parser;
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(unix)]
use tmos_ai_usage::setup::{run_action, SetupAction};

#[cfg(unix)]
#[derive(Parser, Debug)]
#[command(
    name = "tmos-ai-usage-setup",
    about = "Private, local-only onboarding for TMOS AI Usage."
)]
struct Cli {
    #[arg(value_enum)]
    action: SetupAction,
    #[arg(long)]
    state_dir: String,
    #[arg(long)]
    plugin_dir: Option<PathBuf>,
}

#[cfg(unix)]
fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_action(cli.action, &cli.state_dir, cli.plugin_dir.as_deref()) {
        Ok(doc) => match serde_json::to_string(&doc) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(_) => {
                println!(
                    "{}",
                    json!({"error": "Setup data is invalid; inspect the private setup state and retry."})
                );
                ExitCode::from(2)
            }
        },
        Err(err) => {
            println!("{}", json!({"error": err.to_string()}));
            ExitCode::from(2)
        }
    }
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    println!(
        "{}",
        json!({"error": "A local setup file or directory could not be accessed safely."})
    );
    ExitCode::from(2)
}
