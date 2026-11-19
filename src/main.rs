//! `harness` — echo chat REPL by default; subcommands for tools.

mod agent;
mod cmd;

use std::process::ExitCode;

use usage_rs::{Run, RunAsync, Subcommands};

use agent::Agent;
use cmd::ping::Ping;

/// A small Rust harness — echo chat by default; use a command for tools.
#[derive(usage_rs::Cli)]
#[usage(
    bin = "harness",
    version,
    unknown_flags = "error",
    subcommand_precedence_over_arg
)]
struct Cli {
    #[usage(flatten)]
    agent: Agent,

    #[usage(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommands)]
#[usage(run_async)]
enum Command {
    /// HTTP latency check via the OS-native net client
    Ping(Ping),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(cmd) => rt::run(cmd.run_async()),
        // The REPL uses blocking stdin and stdout.
        None => cli.agent.run(),
    }
}
