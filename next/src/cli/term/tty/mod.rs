//! The process's one terminal: raw for its life, a `Stream` of [`Event`]s, output staged and
//! written by one flush.
//!
//! [`Term`] is a portable façade. It owns the output buffer and the painted-frame
//! bookkeeping; the OS part (`sys`: console records or a tty fd, the raw-mode restore) is
//! reached through a few calls: `open`, `caps`, `poll_input`, `poll_write`,
//! `write_all_blocking`, `size`, and `emergency_restore` for the panic hook.

use std::{
    collections::VecDeque,
    fmt,
    io::{self, IsTerminal},
    panic,
    pin::Pin,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
};

use futures_core::Stream;

use crate::cli::term::edit::{Event, Frame};

use paint::Painter;

mod paint;
mod split;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

/// Set while a [`Term`] exists: one per process.
static OPEN: AtomicBool = AtomicBool::new(false);

/// Holds [`OPEN`]; declared after the OS state in [`Term`] so the terminal is restored
/// before another `open` can succeed.
#[derive(Debug)]
struct Claim;

impl Claim {
    fn acquire() -> io::Result<Self> {
        if OPEN.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the process's terminal is already open",
            ));
        }
        Ok(Self)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Release);
    }
}

/// The process's one terminal. Raw for its life; Drop, a panic, a fatal signal or a console
/// close restores it, exactly once whichever comes first.
///
/// As a [`Stream`] it yields input [`Event`]s: every pending record is drained per poll
/// (at most 256 events) and the poll never blocks. Output is staged by [`print`](Term::print)
/// and [`draw`](Term::draw) and reaches the terminal on [`flush`](Term::flush).
pub(crate) struct Term {
    painter: Painter,
    events: VecDeque<Event>,
    sys: sys::Sys,
    _claim: Claim,
}

impl Term {
    /// Opens the terminal and enters raw mode. On Linux and Android the epoll set needs a
    /// driver ([`rt::block_on`]).
    ///
    /// # Errors
    ///
    /// `AlreadyExists` if one is open; `Unsupported` if stdin or stdout is not a terminal;
    /// otherwise the OS error that stopped the mode change.
    pub(crate) fn open() -> io::Result<Self> {
        let claim = Claim::acquire()?;
        if !Self::is_terminal() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        install_panic_hook();
        let sys = sys::Sys::open()?;
        let (cols, rows) = sys.size();
        let mut painter = Painter::new(cols, sys.caps());
        painter.set_rows(rows);
        Ok(Self {
            painter,
            events: VecDeque::new(),
            sys,
            _claim: claim,
        })
    }

    /// Whether stdin and stdout are both terminals.
    #[must_use]
    pub(crate) fn is_terminal() -> bool {
        io::stdin().is_terminal() && io::stdout().is_terminal()
    }

    /// The visible size as `(columns, rows)`, as of the last [`Event::Resize`] this stream
    /// yielded: a query to the console per paint is a round trip to its host.
    #[must_use]
    pub(crate) fn size(&self) -> (u16, u16) {
        self.painter.size()
    }

    /// Stages `text` above the live frame, as committed output the frame never repaints.
    ///
    /// The text is streamed as given: no line end is added, because a model's tokens arrive
    /// mid-line, and the next `print` continues the open line. Control characters other than
    /// `\n` and `\t` are escaped (`^X`; C1 controls become U+FFFD). The live frame is erased;
    /// call [`draw`](Term::draw) to show it again.
    pub(crate) fn print(&mut self, text: &str) {
        self.painter.print(text);
    }

    /// [`print`](Term::print) dimmed: a tool's output and the model's reasoning.
    pub(crate) fn print_dim(&mut self, text: &str) {
        self.painter.print_dim(text);
    }

    /// The next frames drawn are prompts (OSC 133 `A`/`B`), until [`mark_command`](Term::mark_command).
    pub(crate) fn mark_prompt(&mut self) {
        self.painter.mark_prompt();
    }

    /// OSC 133 `C`: the draft was submitted and the output of its command starts here.
    pub(crate) fn mark_command(&mut self) {
        self.painter.mark_command();
    }

    /// OSC 133 `D`: the command ended with `status`.
    pub(crate) fn mark_end(&mut self, status: i32) {
        self.painter.mark_end(Some(status));
    }

    /// Stages the live frame at the bottom of the output.
    ///
    /// The previously painted frame is replaced; the cursor ends at [`Frame::cursor`].
    pub(crate) fn draw(&mut self, frame: &Frame) {
        self.painter.draw(frame);
    }

    /// Writes the staged output.
    ///
    /// Ready with `Ok` once everything staged has reached the terminal. On Unix a full tty
    /// parks the task until it drains; on Windows the write is one inline console call and
    /// does not wait.
    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = ready!(self.sys.poll_write(cx, self.painter.staged()));
        self.painter.staged().shrink_to(1 << 14);
        Poll::Ready(result)
    }
}

impl Stream for Term {
    type Item = io::Result<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.events.pop_front() {
                if let Event::Resize { cols, rows } = event {
                    this.painter.resize(cols);
                    this.painter.set_rows(rows);
                }
                return Poll::Ready(Some(Ok(event)));
            }
            // `Ready(Ok)` means at least one event was queued, so this loop ends.
            match this.sys.poll_input(cx, &mut this.events) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(Ok(())) => {}
            }
        }
    }
}

impl Unpin for Term {}

impl Drop for Term {
    fn drop(&mut self) {
        self.painter.finish();
        // Best effort: `sys` puts the OS state back when it drops, whatever this write does.
        self.sys.write_all_blocking(self.painter.staged());
    }
}

/// Makes a panic put the terminal back before its message prints, once for the process: the
/// previous hook runs after, so the message lands on a cooked screen.
fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            sys::emergency_restore();
            previous(info);
        }));
    });
}

impl fmt::Debug for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Term").finish_non_exhaustive()
    }
}

/// Piped or non-terminal input: lines as a [`Stream`], no raw mode.
///
/// Each item is a line without its line end (`\n` or `\r\n`); a final unterminated line is
/// yielded too. A line that is not UTF-8, or is longer than 1 MiB, is an `InvalidData` error
/// for that line only: the stream goes on with the next one. A read error ends the stream
/// after it is yielded. The same on every OS: the splitting is [`split::Splitter`].
#[derive(Debug)]
pub(crate) struct Lines(sys::Lines);

/// Reads stdin as lines.
///
/// # Errors
///
/// The OS error that stopped the reader from starting.
pub(crate) fn lines() -> io::Result<Lines> {
    sys::Lines::new().map(Lines)
}

impl Stream for Lines {
    type Item = io::Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().0.poll_line(cx)
    }
}
