//! The terminal front end, written against capabilities (pure async).
//!
//! The agent is elsewhere: a session runs in a `hub`, maybe in another
//! process, and this shows it and speaks [`proto`] with it.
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
//! | Ctrl+D on an empty line | ask: go on in the background, or stop | exit |
//! | Ctrl+Z | — | suspend (Unix job control) |
//! | Tab / Enter in the menu | descend into a folder / attach | |
#![forbid(unsafe_code)]

mod command;
mod core;
mod discover;
mod mention;
mod picker;
mod piped;
mod save;
mod session;
mod transcript;

#[cfg(test)]
mod testing;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify;

use std::fmt;
use std::io;
use std::sync::Arc;

pub use discover::{Repo, discover};
pub use session::{HISTORY_FILE, PLACEHOLDER, PROMPT};

/// The capabilities the session runs on.
pub struct Caps {
    /// The terminal (or the non-interactive stdin / stdout).
    pub term: Box<dyn os::Terminal>,
    /// The filesystem (git index, history file).
    pub fs: Arc<dyn os::Fs>,
    /// Working directory, `TERM`, state directory.
    pub env: os::Env,
    /// The way to the hub.
    pub hub: Box<dyn os::Conn>,
    /// What to tell it about this place.
    pub open: proto::Open,
}

impl fmt::Debug for Caps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caps")
            .field("interactive", &self.term.is_interactive())
            .field("env", &self.env)
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

/// Run the session to its end; returns the exit status. It starts with the
/// message `first`, if there is one; not on a terminal, that is all of it.
///
/// Interactive when the terminal says so and `TERM` is not `dumb` (a dumb
/// terminal gets the plain line mode). Non-interactive: exit status 1 when
/// any reply failed.
///
/// # Errors
/// The terminal failed (raw mode refused, another session holds it, a
/// write to a closed terminal); or the hub refused, or is gone.
pub async fn run(caps: Caps, first: Option<String>) -> io::Result<u8> {
    let first = first.as_deref().map(str::trim).filter(|m| !m.is_empty());
    let interactive = caps.term.is_interactive() && caps.env.term.as_deref() != Some("dumb");
    if interactive {
        session::run(caps, first).await.map(|()| 0)
    } else {
        piped::run(caps, first).await
    }
}
