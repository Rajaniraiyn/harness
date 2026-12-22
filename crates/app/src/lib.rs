//! The REPL and agent session, written against capabilities (pure async).
//!
//! [`run`] is the whole program behind the CLI: on a terminal, an inline
//! line editor (`edit` + `paint`) with `@path` mentions (`find`), `/`
//! commands and agent replies streaming above the prompt; otherwise plain
//! lines in, plain replies out. Every effect goes through [`Caps`] and every
//! clock read, sleep and task through `rt`, so the same session runs on the
//! real OS or deterministically under `rt::sim`.
//!
//! | Key | During a reply | Otherwise |
//! |---|---|---|
//! | Enter | queue the message | submit (a trailing `\` continues the line) |
//! | Esc / Ctrl+C | cancel the reply | hide the menu / abandon the line |
//! | Ctrl+D | — | exit on an empty line |
//! | Ctrl+Z | — | suspend (Unix job control) |
//! | Tab / Enter in the menu | descend into a folder / attach | |
#![forbid(unsafe_code)]

mod chat;
mod command;
mod host;
mod mention;
mod models;
mod piped;
mod save;
mod session;
mod transcript;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;
#[cfg(any(test, kani))]
mod verify;

use std::fmt;
use std::io;
use std::sync::Arc;

pub use chat::Config;
pub use session::{HISTORY_FILE, PLACEHOLDER, PROMPT};

/// The capabilities the session runs on.
pub struct Caps {
    /// The terminal (or the non-interactive stdin / stdout).
    pub term: Box<dyn os::Terminal>,
    /// The filesystem (git index, history file).
    pub fs: Arc<dyn os::Fs>,
    /// Working directory, `TERM`, state directory.
    pub env: os::Env,
    /// HTTP client (the simulator passes one built on its own transport).
    pub net: net::Client,
    /// What the model may do.
    pub tools: Vec<Box<dyn agent::Tool>>,
}

impl fmt::Debug for Caps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caps")
            .field("interactive", &self.term.is_interactive())
            .field("env", &self.env)
            .field("net", &self.net)
            .finish_non_exhaustive()
    }
}

/// Run the session to its end; returns the exit status.
///
/// Interactive when the terminal says so and `TERM` is not `dumb` (a dumb
/// terminal gets the plain line mode). Non-interactive: exit status 1 when
/// any reply failed.
///
/// # Errors
/// The terminal failed (raw mode refused, another session holds it, a
/// write to a closed terminal).
pub async fn run(caps: Caps, mut config: Config) -> io::Result<i32> {
    let first = config.first_message.take();
    let first = first.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let interactive = caps.term.is_interactive() && caps.env.term.as_deref() != Some("dumb");
    if interactive {
        session::run(caps, config, first).await
    } else {
        piped::run(caps, config, first).await
    }
}
