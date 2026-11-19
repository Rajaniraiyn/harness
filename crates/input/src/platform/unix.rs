//! POSIX tty: termios raw mode, `poll()` input with a self-pipe for SIGWINCH /
//! SIGCONT, async-signal-safe restore on fatal signals, Ctrl+Z job control.
//!
//! Syscalls go through `rustix` (raw syscalls on Linux, libc elsewhere);
//! only signal dispositions use `libc`, which rustix has no stable API for.
//! Everything a signal handler touches is a plain syscall: `write`,
//! `tcsetattr`, atomics.

use std::cell::UnsafeCell;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::stdio::{stdin, stdout};
use rustix::termios::{
    InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcgetwinsize,
    tcsetattr,
};

use super::Event;
use crate::vt::{self, ByteSource};

/// Bracketed paste on.
const ENTER_SEQ: &[u8] = b"\x1b[?2004h";
/// Paste off, close any synchronized update, cursor visible.
const EXIT_SEQ: &[u8] = b"\x1b[?2004l\x1b[?2026l\x1b[?25h";

const WAKE_SIGNALS: [libc::c_int; 2] = [libc::SIGWINCH, libc::SIGCONT];
const FATAL_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

/// Cooked termios, readable from signal handlers.
struct Saved(UnsafeCell<MaybeUninit<Termios>>);
// SAFETY: written only by the lease holder in `CLAIMED` (restores read it only
// after moving `RAW` → `RESTORING`), and the lease cannot go back to `FREE`
// (letting another editor rewrite it) while a restore is `RESTORING`.
unsafe impl Sync for Saved {}

static SAVED: Saved = Saved(UnsafeCell::new(MaybeUninit::uninit()));

/// Terminal lease, one editor per process, plus the emergency-restore handoff:
/// `FREE` → `CLAIMED` → `RAW` → `RESTORING` → `CLAIMED` → `FREE`.
static STATE: AtomicU8 = AtomicU8::new(FREE);
/// No editor holds the terminal.
const FREE: u8 = 0;
/// Held by an editor; `SAVED` is not being read (being written, or restored).
const CLAIMED: u8 = 1;
/// Tty may be raw and `SAVED` holds the modes to restore.
const RAW: u8 = 2;
/// A restore is reading `SAVED`.
const RESTORING: u8 = 3;

/// Self-pipe `(read, write)`, created once per process and never closed.
static WAKE: OnceLock<(OwnedFd, OwnedFd)> = OnceLock::new();
/// Its write end for signal handlers (which cannot touch the `OnceLock`);
/// `-1` until the pipe exists.
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);

/// Restore the cooked tty. Async-signal-safe (atomics, `write`, `tcsetattr`),
/// idempotent.
fn restore_tty() {
    if STATE
        .compare_exchange(RAW, RESTORING, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        // Modes first: the escape write can block on a stalled pty, and a
        // fatal signal arriving meanwhile must not leave the tty raw.
        set_saved_modes();
        // Best effort: nothing useful to do on failure while restoring.
        let _ = rustix::io::write(stdout(), EXIT_SEQ);
        STATE.store(CLAIMED, Ordering::Release);
    }
}

/// Put back the modes in `SAVED`. Only while `RESTORING` (or `RAW`), when
/// they are the cooked modes and nothing rewrites them.
fn set_saved_modes() {
    // SAFETY: callers hold `RESTORING`, which keeps the lease, so nothing
    // writes `SAVED` while this reference lives.
    let saved: &MaybeUninit<Termios> = unsafe { &*SAVED.0.get() };
    // SAFETY: `RAW`/`RESTORING` mean `SAVED` holds the termios from `enter_raw`.
    let saved = unsafe { saved.assume_init_ref() };
    let _ = tcsetattr(stdin(), OptionalActions::Now, saved);
}

extern "C" fn on_wake(sig: libc::c_int) {
    // A failed write (full pipe) sets errno on libc backends: the interrupted
    // code must still see its own.
    let saved_errno = errno::errno();
    let flag = if sig == libc::SIGWINCH { &WINCH } else { &CONT };
    flag.store(true, Ordering::Relaxed);
    let fd = WAKE_WRITE.load(Ordering::Acquire);
    if fd >= 0 {
        // SAFETY: the published write end lives in `WAKE` for the whole process.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        // A full pipe (EAGAIN) is fine: a wake is already pending.
        let _ = rustix::io::write(fd, &[0]);
    }
    errno::set_errno(saved_errno);
}

extern "C" fn on_fatal(sig: libc::c_int) {
    restore_tty();
    // Another thread (panic hook) or the interrupted code (`leave_raw`) is
    // mid-restore: the process ends now, so put the modes back ourselves.
    if STATE.load(Ordering::Acquire) == RESTORING {
        set_saved_modes();
    }
    // SAFETY: async-signal-safe; with the default disposition back in place the
    // re-raised signal (blocked until this handler returns) terminates as usual.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: as above.
    unsafe { libc::raise(sig) };
}

/// A non-blocking, close-on-exec pipe.
fn new_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(not(target_vendor = "apple"))]
    {
        use rustix::pipe::{PipeFlags, pipe_with};
        Ok(pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)?)
    }
    #[cfg(target_vendor = "apple")]
    {
        use rustix::fs::{OFlags, fcntl_setfl};
        use rustix::io::{FdFlags, fcntl_setfd};
        let (r, w) = rustix::pipe::pipe()?;
        for fd in [&r, &w] {
            fcntl_setfl(fd, OFlags::NONBLOCK)?;
            fcntl_setfd(fd, FdFlags::CLOEXEC)?;
        }
        Ok((r, w))
    }
}

/// The self-pipe's read end, creating the pipe on first use. A pipe made by a
/// losing racer is simply dropped (closed).
fn wake_pipe() -> io::Result<BorrowedFd<'static>> {
    if WAKE.get().is_none() {
        let _ = WAKE.set(new_pipe()?);
    }
    let pair = WAKE
        .get()
        .ok_or_else(|| io::Error::other("self-pipe unavailable"))?;
    WAKE_WRITE.store(pair.1.as_raw_fd(), Ordering::Release);
    Ok(pair.0.as_fd())
}

fn drain(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 64];
    while rustix::io::read(fd, &mut buf).is_ok_and(|n| n > 0) {}
}

/// Poll `fds`; `None` waits forever. `Ok(false)` = timed out.
fn poll_in(fds: &mut [PollFd<'_>], deadline: Option<Instant>) -> io::Result<bool> {
    loop {
        let timeout = deadline.map(|d| {
            let left = d.saturating_duration_since(Instant::now());
            Timespec::try_from(left).unwrap_or(Timespec {
                tv_sec: i32::MAX.into(),
                tv_nsec: 0,
            })
        });
        match poll(fds, timeout.as_ref()) {
            Ok(n) => return Ok(n > 0),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Buffered raw stdin. Lives as long as the editor, so type-ahead read past the
/// end of one line starts the next.
struct Input {
    buf: [u8; 1024],
    pos: usize,
    len: usize,
}

impl Input {
    /// Next buffered byte.
    fn take(&mut self) -> Option<u8> {
        let b = *self.buf[..self.len].get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    /// One `read(2)`. `Ok(false)` = end of input (EOF / hangup). Only called once
    /// the buffer is consumed.
    fn fill(&mut self) -> io::Result<bool> {
        match rustix::io::read(stdin(), &mut self.buf) {
            // End of input, or the controlling terminal is gone (EIO).
            Ok(0) | Err(Errno::IO) => Ok(false),
            Ok(n) => {
                self.pos = 0;
                self.len = n;
                Ok(true)
            }
            Err(Errno::INTR | Errno::AGAIN) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }
}

impl ByteSource for Input {
    fn next_byte(&mut self, timeout: Option<Duration>) -> io::Result<Option<u8>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(b) = self.take() {
                return Ok(Some(b));
            }
            let mut fds = [PollFd::from_borrowed_fd(stdin(), PollFlags::IN)];
            if !poll_in(&mut fds, deadline)? || !self.fill()? {
                return Ok(None);
            }
        }
    }
}

/// When a signal handler is installed.
#[derive(Clone, Copy)]
enum Replace {
    Always,
    /// Only over the default disposition.
    IfDefault,
}

/// The tty, opened once per editor; buffered input survives between lines.
pub(crate) struct Term {
    /// Modes found when the current raw session started (read under the lease).
    cooked: Termios,
    raw: Termios,
    input: Input,
    /// The self-pipe's read end.
    wake: BorrowedFd<'static>,
    /// Readiness of stdin and the self-pipe from the async runtime's reactor
    /// (duplicates of both, registered on the first wait).
    ready: Option<[rt::Registration; 2]>,
    /// Dispositions replaced for the current raw session.
    replaced: Vec<(libc::c_int, libc::sigaction)>,
}

impl std::fmt::Debug for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Term")
            .field("buffered", &(self.input.len - self.input.pos))
            .finish_non_exhaustive()
    }
}

impl Term {
    /// `None` when stdin is not a tty.
    pub(crate) fn open() -> io::Result<Option<Self>> {
        // Only a tty probe: another editor may hold the terminal raw right
        // now, so `enter_raw` reads the modes again once it owns the lease.
        let Ok(cooked) = tcgetattr(stdin()) else {
            return Ok(None);
        };
        // macOS `poll` does not support device fds such as `/dev/tty`
        // (POLLNVAL at once): read such input cooked instead of hanging.
        let mut probe = [PollFd::from_borrowed_fd(stdin(), PollFlags::IN)];
        if poll(&mut probe, Some(&Timespec::default())).is_err()
            || probe[0].revents().contains(PollFlags::NVAL)
        {
            return Ok(None);
        }
        let wake = wake_pipe()?;
        super::install_panic_hook(restore_tty);
        Ok(Some(Self {
            raw: cooked.clone(),
            cooked,
            input: Input {
                buf: [0; 1024],
                pos: 0,
                len: 0,
            },
            wake,
            ready: None,
            replaced: Vec::new(),
        }))
    }

    pub(super) fn enter_raw(&mut self) -> io::Result<()> {
        if STATE
            .compare_exchange(FREE, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "terminal is already in use by another editor",
            ));
        }
        // Original modes, read while we own the terminal (never another
        // editor's raw mode).
        self.cooked = match tcgetattr(stdin()) {
            Ok(t) => t,
            Err(e) => {
                STATE.store(FREE, Ordering::Release);
                return Err(e.into());
            }
        };
        self.raw = raw_mode(&self.cooked);
        // SAFETY: we hold `CLAIMED`: no restore reads `SAVED` until we publish `RAW`.
        unsafe { (*SAVED.0.get()).write(self.cooked.clone()) };
        WINCH.store(false, Ordering::Relaxed);
        CONT.store(false, Ordering::Relaxed);
        STATE.store(RAW, Ordering::Release);
        let r = self.install_handlers().and_then(|()| self.apply());
        if r.is_err() {
            self.leave_raw();
        }
        r
    }

    pub(super) fn leave_raw(&mut self) {
        restore_tty();
        for (sig, old) in self.replaced.drain(..) {
            // SAFETY: putting back the disposition we replaced.
            unsafe { libc::sigaction(sig, &raw const old, std::ptr::null_mut()) };
        }
        // Release only once no restore (panic hook or fatal signal on another
        // thread, a few syscalls long) still reads `SAVED`. A handler on this
        // thread has already run to completion.
        while STATE
            .compare_exchange_weak(CLAIMED, FREE, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
    }

    fn install_handlers(&mut self) -> io::Result<()> {
        let wake: extern "C" fn(libc::c_int) = on_wake;
        let fatal: extern "C" fn(libc::c_int) = on_fatal;
        let wakes = WAKE_SIGNALS.map(|s| (s, wake as libc::sighandler_t, Replace::Always));
        let fatals = FATAL_SIGNALS.map(|s| (s, fatal as libc::sighandler_t, Replace::IfDefault));
        for (sig, handler, replace) in wakes.into_iter().chain(fatals) {
            // SAFETY: an all-zero `sigaction` is a valid value (no flags, empty mask).
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: query only (null new action).
            if unsafe { libc::sigaction(sig, std::ptr::null(), &raw mut old) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // Respect an application's own handler or SIG_IGN for fatal signals.
            if matches!(replace, Replace::IfDefault) && old.sa_sigaction != libc::SIG_DFL {
                continue;
            }
            // SAFETY: as above.
            let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
            sa.sa_sigaction = handler;
            // Don't break blocking syscalls on other threads that get the signal.
            sa.sa_flags = libc::SA_RESTART;
            // SAFETY: valid out-pointer to our local mask.
            unsafe { libc::sigemptyset(&raw mut sa.sa_mask) };
            // SAFETY: installing a handler that only touches atomics and
            // async-signal-safe calls.
            if unsafe { libc::sigaction(sig, &raw const sa, std::ptr::null_mut()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.replaced.push((sig, old));
        }
        Ok(())
    }

    /// (Re-)enter raw mode and host features (after start or resume).
    fn apply(&mut self) -> io::Result<()> {
        tcsetattr(stdin(), OptionalActions::Now, &self.raw)?;
        write_all(ENTER_SEQ)
    }

    /// Input (or a signal wake) is there to read without blocking.
    fn input_ready(&self) -> io::Result<bool> {
        if self.input.pos < self.input.len
            || WINCH.load(Ordering::Relaxed)
            || CONT.load(Ordering::Relaxed)
        {
            return Ok(true);
        }
        let mut fds = [
            PollFd::from_borrowed_fd(stdin(), PollFlags::IN),
            PollFd::from_borrowed_fd(self.wake, PollFlags::IN),
        ];
        poll_in(&mut fds, Some(Instant::now()))
    }

    /// `Ready` once [`try_read`](Self::try_read) has something; otherwise the
    /// runtime's reactor (epoll / kqueue / GCD) wakes `cx` when stdin or the
    /// signal pipe becomes readable. No thread of ours blocks.
    pub(crate) fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.ready.is_none() {
            let watch = |fd: BorrowedFd<'_>| -> io::Result<rt::Registration> {
                let fd = rustix::io::fcntl_dupfd_cloexec(fd, 0)?;
                rt::Registration::new(fd, rt::Interest::READABLE)
            };
            self.ready = Some([watch(stdin())?, watch(self.wake)?]);
        }
        let Some(ready) = &self.ready else {
            return Poll::Ready(Ok(()));
        };
        loop {
            let mut woke = false;
            for reg in ready {
                match reg.poll_ready(cx, rt::Interest::READABLE) {
                    Poll::Ready(Ok(ev)) => {
                        // Readiness is sticky: clear it unless there is
                        // input now (the reactor reports the next edge).
                        if !self.input_ready()? {
                            reg.clear_ready(ev);
                        }
                        woke = true;
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => {}
                }
            }
            if self.input_ready()? {
                return Poll::Ready(Ok(()));
            }
            if !woke {
                return Poll::Pending;
            }
        }
    }

    /// Next event if input is already available. A lone `Esc` still waits out
    /// its short disambiguation gap.
    pub(crate) fn try_read(&mut self) -> io::Result<Option<Event>> {
        self.next_event()
    }

    /// The next event if one is available now (waiting only out a lone `Esc`
    /// or a split sequence); waiting for input is [`poll_input`](Self::poll_input).
    fn next_event(&mut self) -> io::Result<Option<Event>> {
        loop {
            if WINCH.swap(false, Ordering::Relaxed) {
                return Ok(Some(Event::Resize));
            }
            if CONT.swap(false, Ordering::Relaxed) {
                // Resumed after an external stop: the shell may have reset the tty.
                self.apply()?;
                return Ok(Some(Event::Redraw));
            }
            if let Some(b) = self.input.take() {
                if let Some(key) = vt::decode(b, &mut self.input)? {
                    return Ok(Some(Event::Key(key)));
                }
                continue;
            }
            let deadline = Some(Instant::now());
            let mut fds = [
                PollFd::from_borrowed_fd(stdin(), PollFlags::IN),
                PollFd::from_borrowed_fd(self.wake, PollFlags::IN),
            ];
            if !poll_in(&mut fds, deadline)? {
                return Ok(None);
            }
            let (input, woke) = (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
            if woke {
                drain(self.wake);
            }
            if input && !self.input.fill()? {
                return Ok(Some(Event::Eof));
            }
        }
    }

    /// (columns, rows); 80×24 when unknown.
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn size(&self) -> (usize, usize) {
        [stdout(), stdin()]
            .into_iter()
            .find_map(|fd| tcgetwinsize(fd).ok().filter(|ws| ws.ws_col > 0))
            .map_or((80, 24), |ws| {
                (ws.ws_col.into(), usize::from(ws.ws_row).max(1))
            })
    }

    /// One frame, one `write(2)` (more only on a short write).
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn write(&mut self, s: &str) -> io::Result<()> {
        write_all(s.as_bytes())
    }

    /// Ctrl+Z: cooked mode, stop the process group's job, raw again on `fg`.
    pub(crate) fn suspend(&mut self) -> io::Result<()> {
        write_all(EXIT_SEQ)?;
        // Best effort: stopping matters more than the modes.
        let _ = tcsetattr(stdin(), OptionalActions::Now, &self.cooked);
        // SAFETY: raising a signal at ourselves. Default SIGTSTP stops us here; the
        // SIGCONT handler has run by the time `raise` returns.
        unsafe { libc::raise(libc::SIGTSTP) };
        CONT.store(false, Ordering::Relaxed);
        self.apply()
    }
}

/// Raw mode derived from the original modes.
fn raw_mode(cooked: &Termios) -> Termios {
    let mut raw = cooked.clone();
    // ISIG off: Ctrl+C / Ctrl+Z / Ctrl+\ are keys; the bindings implement them.
    raw.local_modes -=
        LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
    // As cfmakeraw, minus OPOST: no flow control, CR/NL translation, 8th-bit
    // stripping (corrupts UTF-8), parity marks, or SIGINT on a break.
    raw.input_modes -= InputModes::IXON
        | InputModes::ICRNL
        | InputModes::INLCR
        | InputModes::IGNCR
        | InputModes::ISTRIP
        | InputModes::INPCK
        | InputModes::PARMRK
        | InputModes::BRKINT;
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    raw
}

fn write_all(mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(stdout(), bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                poll_in(
                    &mut [PollFd::from_borrowed_fd(stdout(), PollFlags::OUT)],
                    None,
                )?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
