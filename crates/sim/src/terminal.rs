//! `SimTerminal`: an [`os::Terminal`] whose display is a [`screen::Screen`]
//! and whose keyboard is a queue the typist ([`crate::typist`]) fills.
//!
//! * Reads are short or coalesced at seeded points; resizes, resume events
//!   and the end of input sit in the same queue, so they land between any
//!   two bytes.
//! * Writes are fed to the screen; the screen's replies (CPR, DA, DECRPM,
//!   kitty flags) come back as input, after the key the typist is in the
//!   middle of sending (a terminal never splits its own sequences).
//! * A resize can also land inside an output write, at a seeded byte.
//! * `enter_raw` / `leave_raw` / `suspend` write the modes' bytes to the
//!   screen like the real backend; dropping the terminal in raw mode writes
//!   the restore bytes (as `term` does) and is recorded.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use os::{Modes, Size, TermEvent};
use screen::Screen;

use crate::notify::Notify;
use crate::rng::Rng;

/// One entry of the input queue.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Feed {
    Bytes(Vec<u8>),
    Resize(Size),
    Resumed,
    Closed,
}

/// How the terminal misbehaves (all seeded).
#[derive(Clone, Copy, Debug)]
#[expect(clippy::struct_excessive_bools, reason = "independent knobs")]
pub struct TermConfig {
    /// Initial size.
    pub size: Size,
    /// stdin and stdout are a terminal.
    pub interactive: bool,
    /// The terminal implements the kitty keyboard protocol (else pushes are
    /// tracked by the screen but keys stay legacy).
    pub kitty: bool,
    /// The terminal implements bracketed paste.
    pub bracketed_paste: bool,
    /// The screen rewraps on resize (most terminals; xterm does not).
    pub reflow: bool,
    /// Chance (per 1000) that a read returns fewer bytes than are queued.
    pub short_reads: u64,
    /// Largest read (bytes).
    pub read_max: usize,
}

impl TermConfig {
    /// An 80x24 interactive kitty-capable terminal, no faults.
    pub fn new(size: Size) -> Self {
        Self {
            size,
            interactive: true,
            kitty: true,
            bracketed_paste: true,
            reflow: true,
            short_reads: 0,
            read_max: 4096,
        }
    }
}

/// Counters an oracle looks at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermStats {
    /// `write` calls.
    pub writes: u64,
    /// Bytes written.
    pub bytes_out: u64,
    /// Bytes delivered to the app.
    pub bytes_in: u64,
    /// `enter_raw` calls that changed the mode.
    pub raw_enters: u64,
    /// `leave_raw` calls that changed the mode.
    pub raw_leaves: u64,
    /// `suspend` calls.
    pub suspends: u64,
    /// Resize events delivered.
    pub resizes: u64,
    /// The app saw `Closed`.
    pub closed_seen: bool,
    /// The terminal was dropped while still raw (restored by "drop").
    pub dropped_raw: bool,
    /// The terminal was dropped.
    pub dropped: bool,
    /// Output the app computed for a size the screen no longer had: a
    /// write while a resize was not yet read, or one a resize landed in.
    /// (Real terminals have the same race; the damage it does to the
    /// transcript is not the app's fault.)
    pub stale_writes: u64,
}

#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent pieces of terminal state"
)]
pub(crate) struct State {
    pub(crate) screen: Screen,
    pub(crate) size: Size,
    cfg: TermConfig,
    queue: VecDeque<Feed>,
    /// Screen replies held while the typist is inside a key's bytes.
    held: Vec<u8>,
    pub(crate) in_unit: bool,
    pub(crate) raw: bool,
    modes: Modes,
    pub(crate) suspended: bool,
    /// Written while suspended. The real process is stopped then; here the
    /// app runs on, and what it draws appears once it is continued.
    parked: Vec<u8>,
    reader: Option<Waker>,
    rng: Rng,
    pub(crate) stats: TermStats,
    /// A resize that lands after this many more output bytes.
    pending_resize: Option<(Size, usize)>,
    /// Every frame of output, for replay dumps (only when recording).
    pub(crate) log: Option<Vec<String>>,
    closed: bool,
    snapshot: Option<Screen>,
    /// Resize events queued and not yet read by the app.
    unseen_resizes: u32,
    /// The app read events since its last write.
    read_since_write: bool,
    /// The app read a resize after other unwritten events: its next write
    /// may carry frames computed for the old size.
    stale_next: bool,
    /// The size the app last read with `size()`: a write after it is laid
    /// out for the current geometry when this is still the screen's size
    /// (an app that re-reads the size per frame is not racing the resize
    /// notification, only a resize landing inside the write).
    size_asked: Option<Size>,
}

/// The world's side of the terminal: the screen, the queue, counters.
#[derive(Clone, Debug)]
pub struct TermHandle {
    state: Arc<Mutex<State>>,
    notify: Arc<Notify>,
}

/// The app's side: an [`os::Terminal`].
#[derive(Debug)]
pub struct SimTerminal {
    h: TermHandle,
}

impl SimTerminal {
    /// A terminal with `cfg`, its seeded faults from `rng`; the handle is
    /// for the typist and the oracles.
    pub fn new(cfg: TermConfig, rng: Rng, notify: Arc<Notify>) -> (Self, TermHandle) {
        let mut screen = Screen::new(usize::from(cfg.size.cols), usize::from(cfg.size.rows));
        screen.set_reflow(cfg.reflow);
        let h = TermHandle {
            state: Arc::new(Mutex::new(State {
                screen,
                size: cfg.size,
                cfg,
                queue: VecDeque::new(),
                held: Vec::new(),
                in_unit: false,
                raw: false,
                modes: Modes::default(),
                suspended: false,
                parked: Vec::new(),
                reader: None,
                rng,
                stats: TermStats::default(),
                pending_resize: None,
                log: None,
                closed: false,
                snapshot: None,
                unseen_resizes: 0,
                read_since_write: false,
                stale_next: false,
                size_asked: None,
            })),
            notify,
        };
        (Self { h: h.clone() }, h)
    }
}

impl TermHandle {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `f` on the screen.
    pub fn with_screen<R>(&self, f: impl FnOnce(&Screen) -> R) -> R {
        f(&self.lock().screen)
    }

    /// A copy of the screen.
    pub fn screen(&self) -> Screen {
        self.lock().screen.clone()
    }

    /// Counters so far.
    pub fn stats(&self) -> TermStats {
        self.lock().stats.clone()
    }

    /// The current size.
    pub fn size(&self) -> Size {
        self.lock().size
    }

    /// The configuration.
    pub fn config(&self) -> TermConfig {
        self.lock().cfg
    }

    /// Keys are encoded the kitty way (the terminal supports it and the
    /// program pushed "disambiguate").
    pub fn kitty_keys(&self) -> bool {
        let s = self.lock();
        s.cfg.kitty && s.screen.modes().kitty_flags() & 1 != 0
    }

    /// Pastes are bracketed.
    pub fn bracketed(&self) -> bool {
        let s = self.lock();
        s.cfg.bracketed_paste && s.screen.modes().bracketed_paste
    }

    /// Raw mode is on.
    pub fn is_raw(&self) -> bool {
        self.lock().raw
    }

    /// The app called `suspend` and was not resumed yet.
    pub fn is_suspended(&self) -> bool {
        self.lock().suspended
    }

    /// Keep a log of output writes (escaped) for replay dumps.
    pub fn record_output(&self) {
        let mut s = self.lock();
        let size = format!("<resize {}x{}>", s.size.cols, s.size.rows);
        s.log.get_or_insert_with(|| vec![size]);
    }

    /// The output log (empty unless [`Self::record_output`]).
    pub fn output_log(&self) -> Vec<String> {
        self.lock().log.clone().unwrap_or_default()
    }

    /// Keep a copy of the screen as it is now (for end-of-run oracles).
    pub fn take_snapshot(&self) {
        let mut s = self.lock();
        s.snapshot = Some(s.screen.clone());
    }

    /// The copy [`Self::take_snapshot`] kept.
    pub fn snapshot(&self) -> Option<Screen> {
        self.lock().snapshot.clone()
    }

    /// The change signal.
    pub fn notify(&self) -> &Arc<Notify> {
        &self.notify
    }

    /// Queue typed bytes (one piece of a key: `last` ends the key).
    pub fn send_piece(&self, bytes: &[u8], last: bool) {
        let mut s = self.lock();
        if s.closed {
            return;
        }
        if !bytes.is_empty() {
            push_bytes(&mut s.queue, bytes);
        }
        s.in_unit = !last;
        if last && !s.held.is_empty() {
            let held = std::mem::take(&mut s.held);
            push_bytes(&mut s.queue, &held);
        }
        wake_reader(s);
    }

    /// The window changes size now (the screen follows at once) or, with
    /// `after_output`, once that many more bytes were written (a resize in
    /// the middle of a frame). The app hears of it through the queue.
    pub fn resize(&self, size: Size, after_output: Option<usize>) {
        let mut s = self.lock();
        if s.closed || !s.cfg.interactive {
            return;
        }
        match after_output {
            Some(n) => s.pending_resize = Some((size, n)),
            None => apply_resize(&mut s, size),
        }
        wake_reader(s);
        self.notify.bump();
    }

    /// A resize scheduled with `after_output` that no write reached yet
    /// lands now.
    pub fn flush_resize(&self) {
        let mut s = self.lock();
        if let Some((size, _)) = s.pending_resize.take() {
            apply_resize(&mut s, size);
            wake_reader(s);
            self.notify.bump();
        }
    }

    /// Job control from outside (SIGTSTP + SIGCONT): the terminal is given
    /// back, then taken again, and the app hears `Resumed`.
    pub fn stop_and_continue(&self, restore_first: bool) {
        let mut s = self.lock();
        if s.closed || !s.cfg.interactive {
            return;
        }
        if restore_first && s.raw {
            // SIGTSTP: the handler gave the terminal back; SIGCONT takes it again.
            let restore = s.modes.restore.clone();
            feed(&mut s, &restore);
            Self::resume_locked(&mut s);
        } else {
            // SIGSTOP: nothing ran while stopped; only the app hears of it.
            s.queue.push_back(Feed::Resumed);
        }
        wake_reader(s);
        self.notify.bump();
    }

    /// After an app `suspend`: `fg` — raw mode and its modes return and the
    /// app hears `Resumed`.
    pub fn resume(&self) {
        let mut s = self.lock();
        if !s.suspended || s.closed {
            return;
        }
        Self::resume_locked(&mut s);
        wake_reader(s);
        self.notify.bump();
    }

    fn resume_locked(s: &mut State) {
        s.suspended = false;
        if s.raw {
            let enable = s.modes.enable.clone();
            feed(s, &enable);
        }
        let parked = std::mem::take(&mut s.parked);
        feed(s, &parked);
        s.queue.push_back(Feed::Resumed);
    }

    /// End of input (the terminal closed).
    pub fn close(&self) {
        let mut s = self.lock();
        if s.closed {
            return;
        }
        s.in_unit = false;
        let held = std::mem::take(&mut s.held);
        if !held.is_empty() {
            push_bytes(&mut s.queue, &held);
        }
        s.queue.push_back(Feed::Closed);
        s.closed = true;
        wake_reader(s);
        self.notify.bump();
    }

    /// End of input was queued.
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Input bytes not yet read by the app.
    pub fn unread(&self) -> usize {
        self.lock()
            .queue
            .iter()
            .map(|f| match f {
                Feed::Bytes(b) => b.len(),
                _ => 0,
            })
            .sum()
    }
}

fn push_bytes(q: &mut VecDeque<Feed>, bytes: &[u8]) {
    if let Some(Feed::Bytes(last)) = q.back_mut() {
        last.extend_from_slice(bytes);
    } else {
        q.push_back(Feed::Bytes(bytes.to_vec()));
    }
}

fn wake_reader(mut s: MutexGuard<'_, State>) {
    let w = s.reader.take();
    drop(s);
    if let Some(w) = w {
        w.wake();
    }
}

fn apply_resize(s: &mut State, size: Size) {
    let size = Size {
        cols: size.cols.max(1),
        rows: size.rows.max(1),
    };
    s.size = size;
    s.screen
        .resize(usize::from(size.cols), usize::from(size.rows));
    if let Some(log) = &mut s.log {
        log.push(format!("<resize {}x{}>", size.cols, size.rows));
    }
    s.screen.check();
    s.queue.push_back(Feed::Resize(size));
    s.unseen_resizes += 1;
}

/// Feed output to the screen, landing a pending resize at its byte.
fn feed(s: &mut State, mut bytes: &[u8]) {
    while let Some((size, n)) = s.pending_resize {
        if n > bytes.len() {
            s.pending_resize = Some((size, n - bytes.len()));
            break;
        }
        let (now, rest) = bytes.split_at(n);
        s.screen.feed(now);
        if !rest.is_empty() {
            s.stats.stale_writes += 1;
        }
        s.pending_resize = None;
        apply_resize(s, size);
        bytes = rest;
    }
    s.screen.feed(bytes);
    s.screen.check();
    let replies = s.screen.take_replies();
    if !replies.is_empty() {
        if s.in_unit {
            s.held.extend_from_slice(&replies);
        } else {
            push_bytes(&mut s.queue, &replies);
        }
    }
}

/// `bytes` with escapes made visible, for logs.
pub fn escape(bytes: &[u8]) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(bytes).chars() {
        match c {
            '\x1b' => out.push_str("\\e"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

impl os::Terminal for SimTerminal {
    fn is_interactive(&self) -> bool {
        self.h.lock().cfg.interactive
    }

    fn size(&self) -> Size {
        let mut s = self.h.lock();
        if s.cfg.interactive {
            s.size_asked = Some(s.size);
            s.size
        } else {
            Size { cols: 0, rows: 0 }
        }
    }

    fn enter_raw(&mut self, modes: Modes) -> io::Result<()> {
        let mut s = self.h.lock();
        if s.raw {
            return Ok(());
        }
        if !s.cfg.interactive {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "sim: not a terminal",
            ));
        }
        s.raw = true;
        s.stats.raw_enters += 1;
        s.modes = modes;
        let enable = s.modes.enable.clone();
        feed(&mut s, &enable);
        wake_reader(s);
        self.h.notify.bump();
        Ok(())
    }

    fn leave_raw(&mut self) -> io::Result<()> {
        let mut s = self.h.lock();
        if !s.raw {
            return Ok(());
        }
        if s.suspended {
            TermHandle::resume_locked(&mut s);
        }
        let restore = s.modes.restore.clone();
        feed(&mut s, &restore);
        s.raw = false;
        s.stats.raw_leaves += 1;
        drop(s);
        self.h.notify.bump();
        Ok(())
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        let mut s = self.h.lock();
        // Stopped, it reads nothing (but a closed terminal continues it).
        let stopped = s.suspended && !s.closed;
        let Some(front) = s.queue.pop_front_if(|_| !stopped) else {
            s.reader = Some(cx.waker().clone());
            return Poll::Pending;
        };
        let ev = match front {
            Feed::Bytes(mut b) => {
                let max = s.cfg.read_max.max(1);
                let short = s.cfg.short_reads;
                let mut n = b.len().min(max);
                if n > 1 && s.rng.chance(short, 1000) {
                    n = s.rng.urange(1, n - 1);
                }
                if n < b.len() {
                    let rest = b.split_off(n);
                    s.queue.push_front(Feed::Bytes(rest));
                }
                s.stats.bytes_in += b.len() as u64;
                TermEvent::Bytes(b)
            }
            Feed::Resize(size) => {
                s.stats.resizes += 1;
                s.unseen_resizes = s.unseen_resizes.saturating_sub(1);
                s.stale_next |= s.read_since_write;
                TermEvent::Resize(size)
            }
            Feed::Resumed => TermEvent::Resumed,
            Feed::Closed => {
                s.stats.closed_seen = true;
                // Sticky: every later read is the end of input too.
                s.queue.push_front(Feed::Closed);
                TermEvent::Closed
            }
        };
        s.read_since_write = true;
        drop(s);
        self.h.notify.bump();
        Poll::Ready(Ok(ev))
    }

    fn suspend(&mut self) -> io::Result<()> {
        let mut s = self.h.lock();
        s.stats.suspends += 1;
        if s.raw {
            let restore = s.modes.restore.clone();
            feed(&mut s, &restore);
        }
        s.suspended = true;
        drop(s);
        self.h.notify.bump();
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut s = self.h.lock();
        s.stats.writes += 1;
        s.stats.bytes_out += bytes.len() as u64;
        if (s.unseen_resizes > 0 || s.stale_next) && s.size_asked != Some(s.size) {
            s.stats.stale_writes += 1;
        }
        s.stale_next = false;
        s.read_since_write = false;
        if let Some(log) = &mut s.log {
            log.push(escape(bytes));
        }
        if s.suspended {
            s.parked.extend_from_slice(bytes);
        } else if s.raw {
            feed(&mut s, bytes);
        } else {
            // Cooked mode: the tty's output processing (OPOST|ONLCR) turns
            // each `\n` into `\r\n`.
            let mut cooked = Vec::with_capacity(bytes.len() + 8);
            for &b in bytes {
                if b == b'\n' {
                    cooked.push(b'\r');
                }
                cooked.push(b);
            }
            feed(&mut s, &cooked);
        }
        wake_reader(s);
        self.h.notify.bump();
        Ok(())
    }
}

impl Drop for SimTerminal {
    fn drop(&mut self) {
        let mut s = self.h.lock();
        s.stats.dropped = true;
        if s.raw {
            if s.suspended {
                TermHandle::resume_locked(&mut s);
            }
            s.stats.dropped_raw = true;
            let restore = s.modes.restore.clone();
            feed(&mut s, &restore);
            s.raw = false;
        }
        drop(s);
        self.h.notify.bump();
    }
}
