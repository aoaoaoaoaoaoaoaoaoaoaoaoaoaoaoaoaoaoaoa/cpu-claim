mod claim;
mod server;

use std::{ffi::OsString, process::ExitCode, time::Duration};

use clap::{Parser, Subcommand};

use crate::claim::{ClaimStatus, ClaimSystem, DEFAULT_WAIT_SECONDS, MAX_WAIT_SECONDS, RunOutcome};

#[derive(Parser)]
#[command(
    author,
    version,
    about = "Priority CPU work bound to one systemd scope"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the MCP transport.
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Print the current claim.
    Status,
    /// Exit successfully when the priority lanes are claimed.
    Probe,
    /// Wait for the lanes, then run a command as the complete claim lifetime.
    #[command(trailing_var_arg = true)]
    Run {
        #[arg(long)]
        purpose: String,
        #[arg(long, default_value_t = DEFAULT_WAIT_SECONDS)]
        timeout_seconds: u64,
        #[arg(required = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum McpCommand {
    /// Run the stdio MCP server.
    Serve,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("cpu-claim: {error}");
            ExitCode::from(70)
        }
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let command = Cli::parse().command;
    let system = ClaimSystem::connect().await?;
    match command {
        Command::Mcp {
            command: McpCommand::Serve,
        } => server::serve(system).await?,
        Command::Status => println!("{}", server::render_status(system.status().await?)),
        Command::Probe => {
            return Ok(match system.status().await? {
                ClaimStatus::Claimed(_) => ExitCode::SUCCESS,
                ClaimStatus::Free => ExitCode::from(1),
            });
        }
        Command::Run {
            purpose,
            timeout_seconds,
            command,
        } => {
            if !(1..=MAX_WAIT_SECONDS).contains(&timeout_seconds) {
                return Err(
                    format!("timeout_seconds must be between 1 and {MAX_WAIT_SECONDS}").into(),
                );
            }
            return match system
                .run(&purpose, &command, Duration::from_secs(timeout_seconds))
                .await?
            {
                RunOutcome::Executed(status) => Ok(exit_code(status)),
                RunOutcome::TimedOut(Some(owner)) => {
                    let pid = owner
                        .representative_pid
                        .map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
                    eprintln!(
                        "cpu-claim: timed out after {timeout_seconds}s waiting for pid {pid} running `{}`",
                        owner.purpose
                    );
                    Ok(ExitCode::from(75))
                }
                RunOutcome::TimedOut(None) => {
                    eprintln!(
                        "cpu-claim: timed out after {timeout_seconds}s waiting for scope creation"
                    );
                    Ok(ExitCode::from(75))
                }
            };
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    if let Some(code) = status.code().and_then(|code| u8::try_from(code).ok()) {
        return ExitCode::from(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(signal) = status.signal() {
            return ExitCode::from(u8::try_from(128 + signal).unwrap_or(u8::MAX));
        }
    }
    ExitCode::FAILURE
}
