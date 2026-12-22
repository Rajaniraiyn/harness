//! `harness`: a small agent harness on each OS's own machinery.
//!
//! The only place that touches the real OS: argv and the environment, the
//! terminal, the filesystem and the network stack are built here and handed
//! to [`app::run`] as capabilities.

mod cli;
mod ping;

use std::process::ExitCode;
use std::sync::Arc;

use cli::{Chat, Cli};

/// `User-Agent` of chat requests.
const USER_AGENT: &str = concat!("harness/", env!("CARGO_PKG_VERSION"));

fn main() -> ExitCode {
    #[expect(
        clippy::disallowed_methods,
        reason = "main reads argv once and hands it to the parser"
    )]
    let args = std::env::args_os().skip(1);
    let status = match cli::parse(args) {
        Ok(Cli::Ping(ping)) => rt::run(ping.run()),
        Ok(Cli::Chat(chat)) => run_chat(chat),
        Err(stop) => stop.exit(),
    };
    ExitCode::from(status)
}

/// A variable from the process environment, if set and valid UTF-8.
#[expect(
    clippy::disallowed_methods,
    reason = "main is where the environment is read"
)]
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[expect(clippy::print_stderr, reason = "the CLI reports its own errors")]
fn run_chat(chat: Chat) -> u8 {
    let model = chat
        .model
        .or_else(|| var("HARNESS_MODEL"))
        .unwrap_or_default();
    let endpoint = chat.endpoint.is_some();
    let agent = match chat.endpoint {
        Some(url) => app::AgentConfig::Endpoint {
            url,
            model: model.trim().to_owned(),
            api_key: var("HARNESS_API_KEY"),
        },
        None => app::AgentConfig::Echo,
    };
    let config = app::Config {
        agent,
        first_message: chat.prompt,
        history_file: !chat.no_history,
    };
    let term = match term::Tty::open() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("harness: terminal: {e}");
            return 1;
        }
    };
    let env = term::env();
    let mut options = net::Client::builder().user_agent(USER_AGENT);
    if endpoint && let Some(dir) = &env.state_dir {
        options = options.alt_svc_dir(dir);
    }
    // Loads no HTTP stack yet: the echo agent needs none, and an endpoint
    // turn reports a missing one.
    let net = match options.build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("harness: net: {e}");
            return 1;
        }
    };
    if matches!(config.agent, app::AgentConfig::Endpoint { .. }) {
        net.warm_up();
    }
    let caps = app::Caps {
        term: Box::new(term),
        fs: Arc::new(term::RealFs),
        env,
        net,
    };
    match rt::run(app::run(caps, config)) {
        Ok(status) => u8::try_from(status).unwrap_or(1),
        Err(e) => {
            eprintln!("harness: {e}");
            1
        }
    }
}
