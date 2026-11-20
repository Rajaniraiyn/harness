//! Echo REPL and CLI subcommands.

mod agent;
mod cli;
mod cmd;

use std::process::ExitCode;

use cli::Cli;

fn main() -> ExitCode {
    match cli::parse() {
        Ok(Cli::Ping(ping)) => rt::run(ping.run()),
        // The REPL drives its own async editor loop (`rt::run`).
        Ok(Cli::Agent(agent)) => agent.run(),
        Err(code) => code,
    }
}
