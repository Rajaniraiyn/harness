//! Capability traits between the pure core and the OS shell.
//!
//! The app is written against these; `term` (and `rt`'s blocking pool)
//! implement them on the real OS, `sim` implements them deterministically.
//! Time and task spawning are not here: they come from `rt`, whose simulation
//! backend makes them deterministic.
#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

/// A boxed, sendable future (the capability boundary is dyn: one indirect
/// call per request is noise next to a syscall, and it keeps compile times
/// and code size down).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Terminal size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Size {
    /// Columns (≥ 1 once reported; 0 means unknown).
    pub cols: u16,
    /// Rows (≥ 1 once reported; 0 means unknown).
    pub rows: u16,
}

impl Size {
    /// What a terminal is taken to be when it does not say (a serial line, a
    /// pty nobody sized): the classic 80×24.
    pub const FALLBACK: Self = Self { cols: 80, rows: 24 };

    /// `self`, with an unknown (0) dimension taken from [`Self::FALLBACK`].
    #[must_use]
    pub const fn or_fallback(self) -> Self {
        Self {
            cols: if self.cols == 0 {
                Self::FALLBACK.cols
            } else {
                self.cols
            },
            rows: if self.rows == 0 {
                Self::FALLBACK.rows
            } else {
                self.rows
            },
        }
    }
}

/// Something the terminal produced.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TermEvent {
    /// Raw input bytes (Unix ttys, Windows VT input): decode with `vt::Decoder`.
    Bytes(Vec<u8>),
    /// Already-decoded input (Windows console records).
    Inputs(Vec<vt::Input>),
    /// The window changed size.
    Resize(Size),
    /// The process was resumed after a job-control stop (repaint from scratch).
    Resumed,
    /// End of input (the terminal closed, or stdin hit EOF).
    Closed,
}

/// Bytes the OS layer writes when it gives the terminal back — on normal
/// exit and also from a signal handler or the panic hook — so a crash never
/// leaves the terminal in raw mode with paste/keyboard protocols enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// Written after entering raw mode (e.g. bracketed paste, kitty keyboard).
    pub enable: &'static [u8],
    /// Written before leaving raw mode, and on every abnormal exit.
    pub restore: &'static [u8],
}

/// The interactive terminal (or console).
///
/// Poll-style so it is object-safe without boxing per event.
pub trait Terminal: Send {
    /// stdin and stdout are both a terminal.
    fn is_interactive(&self) -> bool;
    /// The current window size (0×0 if unknown, e.g. piped).
    fn size(&self) -> Size;
    /// Enter raw mode and write `modes.enable`. Idempotent.
    ///
    /// # Errors
    /// The OS refused the mode change, or another editor holds the terminal.
    fn enter_raw(&mut self, modes: Modes) -> io::Result<()>;
    /// Write `restore` and return to cooked mode. Idempotent.
    ///
    /// # Errors
    /// The OS refused the mode change.
    fn leave_raw(&mut self) -> io::Result<()>;
    /// Wait for the next event. Cancel-safe: no bytes are lost if the caller
    /// stops polling.
    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>>;
    /// [`suspend`](Self::suspend) does something here.
    fn has_job_control(&self) -> bool {
        false
    }
    /// Job control (Ctrl+Z with ISIG off in raw mode): give the terminal back
    /// and stop the process; it returns once continued, with raw mode back
    /// on, and the next `poll_event` reports [`TermEvent::Resumed`].
    ///
    /// # Errors
    /// Restoring the modes failed (the stop happens anyway).
    fn suspend(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Write all of `bytes` (a whole frame, one syscall where possible).
    ///
    /// # Errors
    /// The terminal went away.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// File metadata the core needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    /// Size in bytes.
    pub len: u64,
    /// Modification time in nanoseconds since the Unix epoch, if known.
    pub modified_ns: Option<u128>,
    /// A directory.
    pub is_dir: bool,
    /// A regular file.
    pub is_file: bool,
}

/// The filesystem, as far as the core touches it.
pub trait Fs: Send + Sync {
    /// Read a whole file.
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Vec<u8>>>;
    /// Stat a path (following symlinks).
    fn metadata<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Meta>>;
    /// Replace a file atomically (temporary file in the same directory, then
    /// rename). On Unix the new file is readable by its owner only.
    fn write_atomic<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>>;
}

/// One end of a byte stream to another part of the program, maybe in another
/// process. Dropping it closes the stream.
pub trait Conn: Send {
    /// Append what arrived to `buf`; how much (0: the other end closed).
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>>;
    /// Write a start of `bytes` (not empty); how much of it.
    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>>;
}

/// Where other processes connect.
pub trait Listener: Send {
    /// The next connection.
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn Conn>>>;
    /// Stop listening, unless somebody just connected (`Some`). Whoever
    /// connects from here on finds nobody, never a stream that breaks.
    fn close(&mut self) -> Option<Box<dyn Conn>>;
}

/// The process environment the app is started with (passed in, never read
/// from globals inside the core).
#[derive(Clone, Debug, Default)]
pub struct Env {
    /// Current working directory.
    pub cwd: PathBuf,
    /// `TERM`, if set.
    pub term: Option<String>,
    /// Per-user state directory (history, Alt-Svc cache), if one exists.
    pub state_dir: Option<PathBuf>,
    /// `NO_COLOR`, if set (a non-empty value turns SGR styling off).
    pub no_color: Option<String>,
}
