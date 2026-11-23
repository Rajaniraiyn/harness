//! The process's one terminal: raw for its life, a `Stream` of [`Event`]s, output staged and
//! written by one flush.
//!
//! [`Term`] is a portable façade. It owns the output buffer and the painted-frame
//! bookkeeping; the OS part (`sys`: console records or a tty fd, the raw-mode restore) is
//! reached through four calls: `open`, `poll_input`, `write` and `size`.

use std::{
    collections::VecDeque,
    fmt,
    future::{Future, poll_fn},
    io::{self, IsTerminal},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::cli::term::edit::{Event, Frame};

use paint::{Caps, Painter};

mod paint;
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

/// The process's one terminal. Raw for its life; Drop (and, with U11, a panic, a fatal
/// signal or a console close) restores it.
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
    /// Opens the terminal and enters raw mode.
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
        let sys = sys::Sys::open()?;
        Ok(Self {
            painter: Painter::new(sys.size().0, Caps::ALL),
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

    /// The visible size as `(columns, rows)`.
    #[must_use]
    pub(crate) fn size(&self) -> (u16, u16) {
        self.sys.size()
    }

    /// Stages `text` above the live frame, as committed lines the frame never repaints.
    ///
    /// Control characters other than `\n` and `\t` are escaped (`^X`; C1 controls become
    /// U+FFFD), and a final newline is added when missing. The live frame is erased; call
    /// [`draw`](Term::draw) to show it again.
    pub(crate) fn print(&mut self, text: &str) {
        self.painter.print(text);
    }

    /// Stages the live frame at the bottom of the output.
    ///
    /// The previously painted frame is replaced; the cursor ends at [`Frame::cursor`].
    pub(crate) fn draw(&mut self, frame: &Frame) {
        self.painter.draw(frame);
    }

    /// Writes the staged output.
    ///
    /// Ready with `Ok` once everything staged has reached the terminal. On Windows the
    /// write is one inline console call and does not wait.
    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let out = self.painter.staged();
        if out.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let result = self.sys.write(out);
        out.clear();
        out.shrink_to(1 << 14);
        Poll::Ready(result)
    }

    /// A future that completes when [`poll_flush`](Term::poll_flush) does.
    ///
    /// # Errors
    ///
    /// The future resolves to the OS error of the write.
    pub(crate) fn flush(&mut self) -> impl Future<Output = io::Result<()>> + '_ {
        poll_fn(|cx| self.poll_flush(cx))
    }
}

impl Stream for Term {
    type Item = io::Result<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.events.pop_front() {
                if let Event::Resize { cols, .. } = event {
                    this.painter.resize(cols);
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
        // Restore is best effort: the OS state is restored by `sys` regardless.
        let _ = self.sys.write(self.painter.staged());
    }
}

impl fmt::Debug for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Term").finish_non_exhaustive()
    }
}

/// Piped or non-terminal input: lines as a [`Stream`], no raw mode.
#[derive(Debug)]
pub(crate) struct Lines {
    _private: (),
}

/// Reads stdin as lines.
///
/// # Errors
///
/// The OS error that stopped the reader from starting.
pub(crate) fn lines() -> io::Result<Lines> {
    todo!("U11: piped input")
}

impl Stream for Lines {
    type Item = io::Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        todo!("U11: piped input")
    }
}
