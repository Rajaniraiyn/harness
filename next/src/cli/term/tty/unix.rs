//! The Unix tty host (Linux, macOS, iOS, Android): compiling stubs, filled by U11.
//!
//! Same private interface as the Windows console: `open`, `poll_input`, `write`, `size`,
//! and Drop restores the saved termios.

use std::{
    collections::VecDeque,
    io,
    task::{Context, Poll},
};

use crate::cli::term::edit::Event;

/// The tty host `Term` drives.
pub(super) struct Sys;

impl Sys {
    /// Enters raw mode and registers the stdin wait.
    pub(super) fn open() -> io::Result<Self> {
        let sys = Self;
        todo!("U11: termios raw mode, rt::Ready<Stdin>, signal self-pipe, restore hooks")
    }

    /// Queues the events of every pending byte (at most 256). `Ready(Ok)` means at least
    /// one event was queued; `Pending` means the wait is armed.
    pub(super) fn poll_input(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut VecDeque<Event>,
    ) -> Poll<io::Result<()>> {
        todo!("U11: nonblocking read, VT decoder, lone-Esc rt::Sleep")
    }

    /// Writes VT `bytes` to the terminal.
    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        todo!("U11: O_NONBLOCK write with Ready(Write)")
    }

    /// `(columns, rows)`.
    pub(super) fn size(&self) -> (u16, u16) {
        todo!("U11: TIOCGWINSZ")
    }
}

impl Drop for Sys {
    fn drop(&mut self) {
        // U11: restore the saved termios.
    }
}
