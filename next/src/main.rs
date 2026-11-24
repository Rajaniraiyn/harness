//! harness: the reference CLI, built from the library's public items plus its own modules
//! ([`cli`]).
//!
//! Six paths (SPEC §4.8): startup, keystroke to repaint (with `@` mentions), prompt to
//! streamed tokens, a tool call, idle, and cancel / shutdown. `harness ping` probes a URL.

use std::{
    fmt::Display,
    io::{self, Write},
    process::ExitCode,
};

use harness::rt;

use crate::cli::{
    app,
    args::{self, Cli},
};

mod cli;

fn main() -> ExitCode {
    match args::parse() {
        Ok(Cli::Chat(chat)) => finish("harness", app::run(&chat)),
        Ok(Cli::Ping(ping)) => finish(
            "harness ping",
            rt::block_on(ping.run()).map(|()| ExitCode::SUCCESS),
        ),
        Err(code) => code,
    }
}

/// The exit status of a run, reporting its error as `who: error`.
fn finish(who: &str, result: Result<ExitCode, impl Display>) -> ExitCode {
    result.unwrap_or_else(|error| {
        // Nothing more useful to do when stderr is gone.
        let _ = writeln!(io::stderr(), "{who}: {error}");
        ExitCode::FAILURE
    })
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    /// Enforce lazy `Foundation.framework` loading: `-Wl,-dead_strip_dylibs` drops it only
    /// while no `net` symbol links directly to Foundation.
    #[test]
    fn foundation_is_not_eagerly_linked() {
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new("otool")
            .arg("-L")
            .arg(&exe)
            .output()
            .expect("otool -L");
        assert!(out.status.success(), "otool -L failed");
        let libs = String::from_utf8_lossy(&out.stdout);
        assert!(
            !libs.contains("Foundation.framework"),
            "Foundation.framework became eagerly linked:\n{libs}"
        );
    }
}
