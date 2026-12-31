#[cfg(unix)]
use clap::Parser;
use std::process::ExitCode;

#[cfg(unix)]
#[derive(Parser)]
#[command(
    name = "tmos-ai-task",
    about = "Capture native agent tasks, verify checks, review evidence, and manage outcome ledgers."
)]
struct Cli {
    #[command(subcommand)]
    command: tmos_ai_usage::tasks::cli::TaskCommand,
}

#[cfg(unix)]
fn main() -> ExitCode {
    let cli = Cli::parse();
    tmos_ai_usage::tasks::cli::run(cli.command)
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    ExitCode::from(2)
}
