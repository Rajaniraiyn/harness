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
    io::{self, IsTerminal, Write},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll},
};

use futures_core::Stream;

use crate::cli::term::edit::{Event, Frame, Style};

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
    screen: Screen,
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
        Ok(Self {
            screen: Screen::default(),
            events: VecDeque::new(),
            sys: sys::Sys::open()?,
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
        self.screen.print(text);
    }

    /// Stages the live frame at the bottom of the output.
    ///
    /// The previously painted frame is replaced; the cursor ends at [`Frame::cursor`].
    pub(crate) fn draw(&mut self, frame: &Frame) {
        self.screen.draw(frame);
    }

    /// Writes the staged output.
    ///
    /// Ready with `Ok` once everything staged has reached the terminal. On Windows the
    /// write is one inline console call and does not wait.
    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let out = &mut self.screen.out;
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
        self.screen.finish();
        // Restore is best effort: the OS state is restored by `sys` regardless.
        let _ = self.sys.write(&self.screen.out);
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

const RESET: &str = "\x1b[0m";

/// The staged output and what is painted. Phase 0 repaints the whole frame every draw;
/// U11 replaces `draw` with the diff against the painted rows.
#[derive(Debug, Default)]
struct Screen {
    /// VT bytes not yet written.
    out: Vec<u8>,
    /// Rows of the live frame on screen.
    painted: u16,
    /// The terminal cursor's row within the painted frame.
    cursor_row: u16,
}

impl Screen {
    fn move_up(&mut self, rows: u16) {
        if rows > 0 {
            let _ = write!(self.out, "\x1b[{rows}A");
        }
    }

    /// Erases the live frame and leaves the cursor at column 0 of its first row.
    fn erase(&mut self) {
        if self.painted > 0 {
            self.move_up(self.cursor_row);
            self.out.extend_from_slice(b"\r\x1b[J");
            self.painted = 0;
            self.cursor_row = 0;
        }
    }

    fn print(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.erase();
        escape_into(&mut self.out, text);
        if !text.ends_with('\n') {
            self.out.extend_from_slice(b"\r\n");
        }
    }

    fn draw(&mut self, frame: &Frame) {
        self.out.extend_from_slice(b"\x1b[?2026h\x1b[?25l");
        self.erase();
        let rows = frame.rows();
        let count = u16::try_from(rows.len()).unwrap_or(u16::MAX);
        let mut current = RESET;
        for (index, row) in rows.enumerate() {
            if index > 0 {
                self.out.extend_from_slice(b"\r\n");
            }
            for (text, style) in row.runs() {
                let sgr = sgr(style);
                if sgr != current {
                    self.out.extend_from_slice(sgr.as_bytes());
                    current = sgr;
                }
                self.out.extend_from_slice(text.as_bytes());
            }
        }
        if current != RESET {
            self.out.extend_from_slice(RESET.as_bytes());
        }
        if let Some(last) = count.checked_sub(1) {
            let (row, col) = frame.cursor();
            let row = row.min(last);
            self.move_up(last - row);
            self.out.push(b'\r');
            if col > 0 {
                let _ = write!(self.out, "\x1b[{col}C");
            }
            self.cursor_row = row;
        }
        self.painted = count;
        self.out.extend_from_slice(b"\x1b[?25h\x1b[?2026l");
    }

    /// Leaves the frame in place, the cursor on a fresh line below it, attributes reset.
    fn finish(&mut self) {
        if let Some(last) = self.painted.checked_sub(1) {
            let below = last - self.cursor_row;
            if below > 0 {
                let _ = write!(self.out, "\x1b[{below}B");
            }
            self.out.extend_from_slice(b"\r\n");
        }
        self.painted = 0;
        self.cursor_row = 0;
        self.out.extend_from_slice(b"\x1b[0m\x1b[?25h");
    }
}

/// The SGR that sets exactly `style`'s attributes.
fn sgr(style: Style) -> &'static str {
    match style {
        Style::PROMPT | Style::MATCH => "\x1b[0;1m",
        Style::DIM | Style::PLACEHOLDER => "\x1b[0;2m",
        Style::ATOM => "\x1b[0;4m",
        Style::MENU_SEL => "\x1b[0;7m",
        _ => RESET,
    }
}

/// Appends `text` as terminal bytes: newlines become CR LF, tabs stay, other control
/// characters are shown as `^X` and C1 controls as U+FFFD.
fn escape_into(out: &mut Vec<u8>, text: &str) {
    for c in text.chars() {
        match c {
            '\n' => out.extend_from_slice(b"\r\n"),
            '\t' => out.push(b'\t'),
            '\x7f' => out.extend_from_slice(b"^?"),
            '\0'..='\x1f' => {
                out.push(b'^');
                out.push(b'@' + u8::try_from(c).unwrap_or(0));
            }
            '\u{80}'..='\u{9f}' => out.extend_from_slice("\u{fffd}".as_bytes()),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;
    use crate::cli::term::edit::Editor;

    fn text(screen: &Screen) -> String {
        String::from_utf8(screen.out.clone()).expect("staged output is UTF-8")
    }

    #[test]
    fn escapes_controls_but_not_newline_or_tab() {
        let mut out = Vec::new();
        escape_into(&mut out, "a\tb\nc\x1b[31m\r\x7f\u{85}\u{e9}");
        assert_eq!(
            String::from_utf8(out).expect("UTF-8"),
            "a\tb\r\nc^[[31m^M^?\u{fffd}\u{e9}"
        );
    }

    #[test]
    fn print_terminates_the_line_and_skips_empty() {
        let mut screen = Screen::default();
        screen.print("");
        assert_eq!(screen.out, [] as [u8; 0]);
        screen.print("hi");
        assert_eq!(text(&screen), "hi\r\n");
    }

    #[test]
    fn draw_is_one_synchronized_paint_and_print_erases_it() {
        let mut editor = Editor::new();
        editor.set_prompt("> ");
        let mut frame = Frame::default();
        editor.render(NonZeroU16::new(40).expect("nonzero"), &mut frame);
        let rows = u16::try_from(frame.rows().len()).expect("small");
        assert!(rows > 0);

        let mut screen = Screen::default();
        screen.draw(&frame);
        let painted = text(&screen);
        assert!(painted.starts_with("\x1b[?2026h"));
        assert!(painted.ends_with("\x1b[?2026l"));
        assert_eq!(screen.painted, rows);

        screen.out.clear();
        screen.print("done");
        assert!(text(&screen).contains("\r\x1b[J"));
        assert!(text(&screen).ends_with("done\r\n"));
        assert_eq!(screen.painted, 0);
    }

    #[test]
    fn finish_moves_below_the_frame_and_resets() {
        let mut screen = Screen {
            painted: 3,
            cursor_row: 0,
            ..Screen::default()
        };
        screen.finish();
        assert_eq!(text(&screen), "\x1b[2B\r\n\x1b[0m\x1b[?25h");
        assert_eq!(screen.painted, 0);
    }
}
