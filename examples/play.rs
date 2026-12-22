//! `mise run play [binary]`: a build of harness on this terminal, against
//! scripted replies (tests/play.yaml) for both APIs. Ask it to "summarize
//! this repo", or "what is the meaning of life"; `/model gpt-5` switches to
//! the other API.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::print_stdout,
    reason = "a development tool"
)]

#[path = "../tests/common/emulate.rs"]
mod emulate;

use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let binary = std::env::args_os().nth(1).expect("a binary to run");
    let server = emulate::Server::seeded(
        std::env::temp_dir().join("harness-play"),
        include_str!("../tests/play.yaml"),
    );
    println!(
        "server: http://127.0.0.1:{} (what was asked: open it in a browser)",
        server.port
    );
    let mut cmd = Command::new(&binary);
    cmd.env_remove("HARNESS_MODEL")
        .env("XDG_STATE_HOME", &server.dir)
        // A hub of this binary, not the user's.
        .env("XDG_RUNTIME_DIR", server.dir.join("run"));
    server.serve(&mut cmd);
    let status = cmd.status();
    let status = status.unwrap_or_else(|e| panic!("{}: {e}", binary.display()));
    if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
