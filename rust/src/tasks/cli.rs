//! Clap subcommands and runner entrypoint for all task record tools:
//! `run`, `verify`, `accept`, `fail`, `abandon`, `ledger ingest|summary|summary-all`,
//! `publish`, and `review [list|decide]`.
use crate::private_file::{resolve_existing_parent, resolve_state_dir, resolve_state_file};
use crate::schema::{default_state_dir, expand_tilde};
use crate::tasks::format::PROVIDERS;
use crate::tasks::ledger::{self, TaskStatus};
use crate::tasks::publish::{self, PublishRequest};
use crate::tasks::review::{self, DEFAULT_LIMIT};
use crate::tasks::{runner, TaskError};
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    /// Record a pending CLI task and run argv without a shell
    Run {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        task_id: String,
        #[arg(long, value_parser = PROVIDERS)]
        provider: String,
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        artifact: Option<PathBuf>,
        #[arg(long)]
        label: Option<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Run one explicit check for the latest task execution
    Verify {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        reviewer: String,
        #[arg(long)]
        check_label: Option<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Attest semantic acceptance after successful checks
    Accept {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        reviewer: String,
    },
    /// Explicitly finalize a pending task as failed
    Fail {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        task_id: String,
    },
    /// Explicitly finalize a pending task as abandoned
    Abandon {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        task_id: String,
    },
    /// Manage the private outcome ledger directly
    Ledger {
        #[command(subcommand)]
        command: LedgerCommand,
    },
    /// Publish strict comparison receipts from verified local ledgers
    Publish {
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: String,
        #[arg(long)]
        period: String,
        #[arg(long)]
        cohort: String,
        #[arg(long = "provider", required = true, value_parser = PROVIDERS)]
        providers: Vec<String>,
        #[arg(long)]
        attest_complete: bool,
        #[arg(long)]
        attestor: Option<String>,
    },
    /// List or decide captured task evidence for the review queue
    Review {
        #[arg(long, global = true)]
        state_dir: Option<PathBuf>,
        #[command(subcommand)]
        command: Option<ReviewCommand>,
    },
}

#[derive(Debug, Subcommand)]
pub enum LedgerCommand {
    /// Atomically apply an events JSONL file
    Ingest {
        #[arg(long)]
        ledger: PathBuf,
        #[arg(long)]
        events: PathBuf,
    },
    /// Print aggregate observed coverage for an interval
    Summary {
        #[arg(long)]
        ledger: PathBuf,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        cohort: String,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: String,
    },
    /// Print provider totals grouped by cohort
    #[command(name = "summary-all")]
    SummaryAll {
        #[arg(long)]
        ledger: PathBuf,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReviewCommand {
    /// List sanitized captured task records for review
    List,
    /// Record an explicit review decision
    Decide {
        #[arg(long)]
        task_ref: String,
        #[arg(long)]
        reviewer: String,
        #[arg(long)]
        decision: String,
        #[arg(long)]
        expected_run: String,
        #[arg(long)]
        expected_verification: Option<String>,
        #[arg(long)]
        semantic_accepted: bool,
    },
}

fn expand_path_buf(path: PathBuf) -> PathBuf {
    path.to_str().map(expand_tilde).unwrap_or(path)
}

fn state_dir_or_default(opt: Option<PathBuf>) -> Result<PathBuf, TaskError> {
    let raw = match opt {
        Some(p) => expand_path_buf(p),
        None => default_state_dir(),
    };
    resolve_state_dir(&raw).map_err(TaskError::from)
}

fn print_json(value: &Value) {
    if let Ok(text) = serde_json::to_string(value) {
        println!("{text}");
    }
}

fn receipt_exit(receipt: &Value) -> ExitCode {
    match receipt.get("exit_code").and_then(Value::as_i64) {
        Some(code) if (0..=255).contains(&code) => ExitCode::from(code as u8),
        Some(sig) if sig < 0 => ExitCode::from(128i64.saturating_add(-sig).clamp(1, 255) as u8),
        Some(_) => ExitCode::from(1),
        None => ExitCode::from(127),
    }
}

fn emit_result(res: Result<Value, TaskError>, prefix: &str, use_receipt_exit: bool) -> ExitCode {
    match res {
        Ok(val) => {
            print_json(&val);
            if use_receipt_exit {
                receipt_exit(&val)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            eprintln!("{prefix}: {err}");
            ExitCode::from(2)
        }
    }
}

pub fn run(command: TaskCommand) -> ExitCode {
    match command {
        TaskCommand::Run {
            state_dir,
            task_id,
            provider,
            cohort,
            artifact,
            label,
            command,
        } => emit_result(
            state_dir_or_default(state_dir).and_then(|dir| {
                runner::run_task(
                    &dir,
                    &provider,
                    &cohort,
                    &task_id,
                    &command,
                    artifact.as_deref(),
                    label.as_deref(),
                )
            }),
            "tmos-ai-task",
            true,
        ),
        TaskCommand::Verify {
            state_dir,
            task_id,
            reviewer,
            check_label,
            command,
        } => emit_result(
            state_dir_or_default(state_dir).and_then(|dir| {
                runner::verify_task(&dir, &task_id, &reviewer, &command, check_label.as_deref())
            }),
            "tmos-ai-task",
            true,
        ),
        TaskCommand::Accept {
            state_dir,
            task_id,
            reviewer,
        } => emit_result(
            state_dir_or_default(state_dir)
                .and_then(|dir| runner::accept_task(&dir, &task_id, &reviewer, None, None)),
            "tmos-ai-task",
            false,
        ),
        TaskCommand::Fail { state_dir, task_id } => emit_result(
            state_dir_or_default(state_dir).and_then(|dir| {
                runner::finalize_task(&dir, &task_id, TaskStatus::Failed, None, None)
            }),
            "tmos-ai-task",
            false,
        ),
        TaskCommand::Abandon { state_dir, task_id } => emit_result(
            state_dir_or_default(state_dir).and_then(|dir| {
                runner::finalize_task(&dir, &task_id, TaskStatus::Abandoned, None, None)
            }),
            "tmos-ai-task",
            false,
        ),
        TaskCommand::Ledger { command } => {
            let res = match command {
                LedgerCommand::Ingest { ledger: lp, events } => {
                    resolve_state_file(&expand_path_buf(lp))
                        .map_err(TaskError::from)
                        .and_then(|resolved_lp| {
                            let resolved_events = resolve_existing_parent(&expand_path_buf(events))
                                .map_err(TaskError::from)?;
                            ledger::read_events_file(&resolved_events)
                                .and_then(|ev| ledger::ingest(&resolved_lp, &ev))
                                .map(|c| json!(c))
                        })
                }
                LedgerCommand::Summary {
                    ledger: lp,
                    provider,
                    cohort,
                    start,
                    end,
                } => resolve_state_file(&expand_path_buf(lp))
                    .map_err(TaskError::from)
                    .and_then(|resolved_lp| {
                        ledger::summarize(&resolved_lp, &provider, &cohort, &start, &end)
                    }),
                LedgerCommand::SummaryAll {
                    ledger: lp,
                    provider,
                    start,
                    end,
                } => resolve_state_file(&expand_path_buf(lp))
                    .map_err(TaskError::from)
                    .and_then(|resolved_lp| {
                        ledger::summarize_all(&resolved_lp, &provider, &start, &end)
                    }),
            };
            emit_result(res, "outcome_ledger", false)
        }
        TaskCommand::Publish {
            state_dir,
            start,
            end,
            period,
            cohort,
            providers,
            attest_complete,
            attestor,
        } => emit_result(
            state_dir_or_default(state_dir).and_then(|dir| {
                publish::publish(&PublishRequest {
                    state_dir: dir,
                    start,
                    end,
                    period,
                    cohort,
                    providers,
                    attest_complete,
                    attested_by: attestor,
                })
            }),
            "Comparison publish refused; existing document unchanged",
            false,
        ),
        TaskCommand::Review { state_dir, command } => {
            let res = state_dir_or_default(state_dir).and_then(|dir| {
                match command.unwrap_or(ReviewCommand::List) {
                    ReviewCommand::List => review::review_list(&dir, DEFAULT_LIMIT),
                    ReviewCommand::Decide {
                        task_ref,
                        reviewer,
                        decision,
                        expected_run,
                        expected_verification,
                        semantic_accepted,
                    } => review::decide(
                        &dir,
                        &task_ref,
                        &reviewer,
                        &decision,
                        &expected_run,
                        expected_verification.as_deref(),
                        semantic_accepted,
                    ),
                }
            });
            match res {
                Ok(val) => {
                    print_json(&val);
                    ExitCode::SUCCESS
                }
                Err(_) => {
                    print_json(&json!({
                        "ok": false,
                        "error": "Review could not be completed. Reload the queue and check the task evidence.",
                    }));
                    ExitCode::from(2)
                }
            }
        }
    }
}
