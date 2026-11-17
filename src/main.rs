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

impl RunAsync for Cli {
    type Output = ExitCode;

    async fn run_async(self) -> Self::Output {
        match self.command {
            Some(cmd) => cmd.run_async().await,
            // Agent is sync stdin/stdout — `Run`, not `RunAsync`.
            None => self.agent.run(),
        }
    }
}

#[rt::main]
async fn main() -> ExitCode {
    Cli::parse().run_async().await
}
