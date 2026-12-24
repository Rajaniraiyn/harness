//! Terminal and console OS layer: raw mode, signals, size, reads and writes.
//!
//! * [`Tty`]: [`os::Terminal`] on a Unix tty (termios) or a Windows console,
//!   with a non-interactive fallback when stdin/stdout are not terminals.
//! * [`RealFs`]: [`os::Fs`] on the real filesystem via `rt::spawn_blocking`.
//! * [`env()`]: the [`os::Env`] the app starts with.
//!
//! One raw session per process (a lease; a second gets
//! [`io::ErrorKind::ResourceBusy`]). Whatever way the process ends while raw —
//! [`Terminal::leave_raw`], drop, panic (also under `panic = "abort"`), a
//! fatal signal, a console close — the cooked modes come back and
//! [`Modes::restore`](os::Modes) is written.

use std::io;
use std::task::{Context, Poll};

use os::{Modes, Size, TermEvent, Terminal};

mod env;
mod fs;
mod lease;
mod piped;
#[cfg_attr(
    all(not(windows), not(test)),
    expect(
        dead_code,
        reason = "the Windows probe is pure and tested on every host"
    )
)]
mod probe;
#[cfg(unix)]
mod unix;
#[cfg(any(test, kani))]
mod verify;
#[cfg(windows)]
mod windows;

pub use env::env;
pub use fs::RealFs;

#[cfg(unix)]
use unix::Console;
#[cfg(windows)]
use windows::Console;

/// Said when a release build panics.
#[cfg(any(unix, windows))]
const PANICKED: &[u8] = b"harness stopped: it ran into a bug of its own. \
Please report it, with what you were doing.\n";

/// What a [`Tty`] is backed by.
#[derive(Debug)]
pub(crate) enum Inner {
    /// A terminal or console.
    Console(Console),
    /// Not interactive: plain bytes in and out.
    Piped(piped::Piped),
}

/// The process terminal (or the non-interactive stdin/stdout).
#[derive(Debug)]
pub struct Tty {
    inner: Inner,
}

impl Tty {
    /// stdin/stdout: a terminal if both are one, else the non-interactive
    /// fallback.
    ///
    /// # Errors
    /// Setting up the terminal's wake-up machinery failed.
    pub fn open() -> io::Result<Self> {
        #[cfg(unix)]
        let inner = unix::open_std()?;
        #[cfg(windows)]
        let inner = windows::open_std()?;
        Ok(Self { inner })
    }

    /// A terminal on caller-owned fds (`/dev/tty`, a pty), or the
    /// non-interactive fallback over them.
    ///
    /// # Errors
    /// As [`open`](Self::open).
    #[cfg(unix)]
    pub fn from_fds(input: std::os::fd::OwnedFd, output: std::os::fd::OwnedFd) -> io::Result<Self> {
        Ok(Self {
            inner: unix::open_fds(input, output)?,
        })
    }
}

impl Terminal for Tty {
    fn is_interactive(&self) -> bool {
        matches!(self.inner, Inner::Console(_))
    }

    fn size(&self) -> Size {
        match &self.inner {
            Inner::Console(c) => c.size(),
            Inner::Piped(_) => Size::FALLBACK,
        }
    }

    fn enter_raw(&mut self, modes: Modes) -> io::Result<()> {
        match &mut self.inner {
            Inner::Console(c) => c.enter_raw(modes),
            Inner::Piped(_) => Ok(()),
        }
    }

    fn leave_raw(&mut self) -> io::Result<()> {
        match &mut self.inner {
            Inner::Console(c) => c.leave_raw(),
            Inner::Piped(_) => Ok(()),
        }
    }

    fn has_job_control(&self) -> bool {
        cfg!(unix) && self.is_interactive()
    }

    /// Cooked modes, stop with `SIGTSTP`; after `fg` raw mode and the enable
    /// bytes are back before this returns.
    fn suspend(&mut self) -> io::Result<()> {
        match &mut self.inner {
            #[cfg(unix)]
            Inner::Console(c) => c.suspend(),
            _ => Ok(()),
        }
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        match &mut self.inner {
            Inner::Console(c) => c.poll_event(cx),
            Inner::Piped(p) => p.poll_event(cx),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.inner {
            Inner::Console(c) => c.write(bytes),
            Inner::Piped(p) => p.write(bytes),
        }
    }
}

/// A panic of a release build (`panic=immediate-abort`).
#[cfg(test)]
fn trap() -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: ends the process.
    unsafe {
        std::arch::asm!("ud2", options(noreturn))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: ends the process.
    unsafe {
        std::arch::asm!("brk #1", options(noreturn))
    }
}
