mod lease;
mod server;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[cfg(test)]
use libmcp_testkit as _;

use crate::lease::{ClaimError, ClaimStatus, ClaimStore};

#[derive(Parser)]
#[command(author, version, about = "Advisory priority CPU lane claims")]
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
    /// Hold a claim until interrupted.
    Hold {
        #[arg(long)]
        purpose: String,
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
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let command = Cli::parse().command;
    let store = ClaimStore::discover()?;
    match command {
        Command::Mcp {
            command: McpCommand::Serve,
        } => server::serve(store).await?,
        Command::Status => println!("{}", server::render_status(store.status()?)),
        Command::Probe => {
            return Ok(match store.status()? {
                ClaimStatus::Claimed(_) => ExitCode::SUCCESS,
                ClaimStatus::Free => ExitCode::from(1),
            });
        }
        Command::Hold { purpose } => {
            let guard = match store.acquire(&purpose) {
                Ok(guard) => guard,
                Err(ClaimError::Occupied(record)) => {
                    let owner = record.map_or_else(
                        || "unknown owner".to_owned(),
                        |record| format!("pid {} for `{}`", record.pid, record.purpose),
                    );
                    return Err(format!("priority lanes are already claimed by {owner}").into());
                }
                Err(error) => return Err(error.into()),
            };
            println!("priority lanes claimed | pid={}", guard.record().pid);
            tokio::signal::ctrl_c().await?;
            drop(guard);
        }
    }
    Ok(ExitCode::SUCCESS)
}
