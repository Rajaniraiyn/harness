//! `harness`: a small coding agent for the terminal, on each OS's own
//! machinery.
//!
//! The only place that touches the real OS: arguments and environment, the
//! terminal, files, the network stack and the shell are built here and
//! handed to [`app::run`] as capabilities.

mod config;
mod shell;

use std::process::ExitCode;
use std::sync::Arc;

use config::Args;

const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));

#[expect(clippy::print_stdout, reason = "help and version are the CLI's output")]
#[expect(clippy::print_stderr, reason = "the CLI reports its own errors")]
#[expect(
    clippy::disallowed_methods,
    reason = "main is where arguments are read"
)]
fn main() -> ExitCode {
    let status = match config::args(std::env::args_os().skip(1)) {
        Ok(Args::Print(page)) => {
            print!("{page}");
            Ok(0)
        }
        Ok(Args::Run(prompt)) => run(prompt),
        Err(e) => {
            eprintln!("harness: {e}");
            return ExitCode::from(2);
        }
    };
    ExitCode::from(status.unwrap_or_else(|e| {
        eprintln!("harness: {e}");
        1
    }))
}

#[expect(
    clippy::disallowed_methods,
    reason = "main is where the environment is read"
)]
fn run(prompt: Option<String>) -> Result<u8, String> {
    let env = term::env();
    let shell = shell::Shell::new();
    let var = |name: &str| std::env::var(name).ok();
    let config = config::config(var, system(&shell, &env.cwd), prompt)?;
    let term = term::Tty::open().map_err(|e| format!("terminal: {e}"))?;
    let mut options = net::Client::builder().user_agent(USER_AGENT);
    if let Some(dir) = &env.state_dir {
        options = options.alt_svc_dir(dir);
    }
    let net = options.build().map_err(|e| format!("network: {e}"))?;
    net.warm_up();
    let caps = app::Caps {
        term: Box::new(term),
        fs: Arc::new(term::RealFs),
        env,
        net,
        tools: vec![Box::new(shell)],
    };
    let status = rt::run(app::run(caps, config)).map_err(|e| e.to_string())?;
    Ok(u8::try_from(status).unwrap_or(1))
}

/// What the model is told ahead of every conversation.
fn system(shell: &shell::Shell, cwd: &std::path::Path) -> String {
    format!(
        "You are a coding agent in the user's terminal, on {} ({}). The working directory is \
         {}.\n\nYou act through the {} tool: read, search, edit, build and test with it. \
         `@path` in a message names a file there; look at it when it matters. Check your work \
         before you call it done, and say plainly what you did and what did not work.\n\n\
         Replies are shown as plain text: keep them short and do without Markdown tables and \
         headings.",
        std::env::consts::OS,
        std::env::consts::ARCH,
        cwd.display(),
        shell.name(),
    )
}
