//! POSIX tty: termios raw mode, `poll()` input with a self-pipe for SIGWINCH /
//! SIGCONT, async-signal-safe restore on fatal signals, Ctrl+Z job control.

use std::cell::UnsafeCell;
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::Event;
use crate::vt::{self, ByteSource};

const IN: libc::c_int = libc::STDIN_FILENO;
const OUT: libc::c_int = libc::STDOUT_FILENO;

/// Bracketed paste on.
const ENTER_SEQ: &[u8] = b"\x1b[?2004h";
/// Paste off, close any synchronized update, cursor visible.
const EXIT_SEQ: &[u8] = b"\x1b[?2004l\x1b[?2026l\x1b[?25h";

const WAKE_SIGNALS: [libc::c_int; 2] = [libc::SIGWINCH, libc::SIGCONT];
const FATAL_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

/// Cooked termios, readable from signal handlers.
struct Saved(UnsafeCell<MaybeUninit<libc::termios>>);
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

/// Self-pipe as one value, `read << 32 | write`, so both ends publish
/// together; `u64::MAX` = not created yet.
static WAKE: AtomicU64 = AtomicU64::new(u64::MAX);
static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);

/// Restore the cooked tty. Async-signal-safe (atomics, `write`, `tcsetattr`),
/// idempotent.
fn restore_tty() {
    if STATE
        .compare_exchange(RAW, RESTORING, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        // SAFETY: stdout fd and a static byte slice; result ignored (best effort).
        let _ = unsafe { libc::write(OUT, EXIT_SEQ.as_ptr().cast(), EXIT_SEQ.len()) };
        // SAFETY: `RAW` means `SAVED` holds the termios written by `enter_raw`;
        // `RESTORING` keeps the lease (and `SAVED`) until this read is done.
        let _ = unsafe { libc::tcsetattr(IN, libc::TCSANOW, SAVED.0.get().cast()) };
        STATE.store(CLAIMED, Ordering::Release);
    }
}

/// `(read, write)` ends of the self-pipe.
fn wake_fds() -> (libc::c_int, libc::c_int) {
    let v = WAKE.load(Ordering::Acquire);
    ((v >> 32) as u32 as libc::c_int, v as u32 as libc::c_int)
}

extern "C" fn on_wake(sig: libc::c_int) {
    let flag = if sig == libc::SIGWINCH { &WINCH } else { &CONT };
    flag.store(true, Ordering::Relaxed);
    let (_, fd) = wake_fds();
    let byte = 0u8;
    // SAFETY: `write` is async-signal-safe; `fd` is our non-blocking pipe. A full
    // pipe (EAGAIN) is fine — a wake is already pending. A successful call leaves
    // `errno` untouched.
    let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
}

extern "C" fn on_fatal(sig: libc::c_int) {
    restore_tty();
    // SAFETY: async-signal-safe; with the default disposition back in place the
    // re-raised signal (blocked until this handler returns) terminates as usual.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: as above.
    unsafe { libc::raise(sig) };
}

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

/// Create the self-pipe once per process.
fn wake_pipe() -> io::Result<()> {
    if WAKE.load(Ordering::Acquire) != u64::MAX {
        return Ok(());
    }
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(last_err());
    }
    for fd in fds {
        // SAFETY: fresh descriptors owned by us; plain flag updates.
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) };
        // SAFETY: as above.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let pair = (u64::from(fds[0] as u32) << 32) | u64::from(fds[1] as u32);
    if WAKE
        .compare_exchange(u64::MAX, pair, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Another editor published its pipe first; ours was never shared.
        for fd in fds {
            // SAFETY: closing descriptors only this call has seen.
            unsafe { libc::close(fd) };
        }
    }
    Ok(())
}

fn drain_wake_pipe() {
    let (fd, _) = wake_fds();
    let mut buf = [0u8; 64];
    // SAFETY: non-blocking read into a local buffer until empty.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

/// Poll one or two fds for input; `None` timeout waits forever. `Ok(false)` = timed out.
fn poll_in(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> io::Result<bool> {
    loop {
        let ms = match deadline {
            None => -1,
            Some(d) => d
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32,
        };
        // SAFETY: `fds` is a valid, exclusively borrowed pollfd slice.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if r > 0 {
            return Ok(true);
        }
        if r == 0 {
            return Ok(false);
        }
        let e = last_err();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn pollfd(fd: libc::c_int) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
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
        // SAFETY: reading into our own buffer, bounded by its length.
        let n = unsafe { libc::read(IN, self.buf.as_mut_ptr().cast(), self.buf.len()) };
        if n > 0 {
            self.pos = 0;
            self.len = n as usize;
            return Ok(true);
        }
        if n == 0 {
            return Ok(false);
        }
        let e = last_err();
        match e.raw_os_error() {
            Some(libc::EINTR | libc::EAGAIN) => Ok(true),
            Some(libc::EIO) => Ok(false), // controlling terminal gone
            _ => Err(e),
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
            if !poll_in(&mut [pollfd(IN)], deadline)? || !self.fill()? {
                return Ok(None);
            }
        }
    }
}

/// How long `next_event` may wait for input.
#[derive(Clone, Copy)]
enum Wait {
    Block,
    Poll,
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
    cooked: libc::termios,
    raw: libc::termios,
    input: Input,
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
        let mut cooked = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `tcgetattr` fills the out-param on success.
        if unsafe { libc::tcgetattr(IN, cooked.as_mut_ptr()) } != 0 {
            return Ok(None);
        }
        // SAFETY: initialized by the successful `tcgetattr`. Only a tty probe:
        // another editor may hold the terminal raw right now, so `enter_raw`
        // reads the modes again once it owns the lease.
        let cooked = unsafe { cooked.assume_init() };
        wake_pipe()?;
        super::install_panic_hook(restore_tty);
        Ok(Some(Self {
            cooked,
            raw: cooked,
            input: Input {
                buf: [0; 1024],
                pos: 0,
                len: 0,
            },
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
        let mut cooked = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `tcgetattr` fills the out-param on success.
        if unsafe { libc::tcgetattr(IN, cooked.as_mut_ptr()) } != 0 {
            let e = last_err();
            STATE.store(FREE, Ordering::Release);
            return Err(e);
        }
        // SAFETY: initialized by the successful `tcgetattr`.
        self.cooked = unsafe { cooked.assume_init() };
        self.raw = raw_mode(self.cooked);
        // SAFETY: we hold `CLAIMED`: no restore reads `SAVED` until we publish `RAW`.
        unsafe { (*SAVED.0.get()).write(self.cooked) };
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
                return Err(last_err());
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
                return Err(last_err());
            }
            self.replaced.push((sig, old));
        }
        Ok(())
    }

    /// (Re-)enter raw mode and host features (after start or resume).
    fn apply(&mut self) -> io::Result<()> {
        // SAFETY: stdin fd; `raw` is a valid termios.
        if unsafe { libc::tcsetattr(IN, libc::TCSANOW, &raw const self.raw) } != 0 {
            return Err(last_err());
        }
        write_all(ENTER_SEQ)
    }

    /// Next event, waiting for one.
    pub(crate) fn read(&mut self) -> io::Result<Event> {
        loop {
            if let Some(ev) = self.next_event(Wait::Block)? {
                return Ok(ev);
            }
        }
    }

    /// Next event if input is already available. A lone `Esc` still waits out
    /// its short disambiguation gap.
    pub(crate) fn try_read(&mut self) -> io::Result<Option<Event>> {
        self.next_event(Wait::Poll)
    }

    fn next_event(&mut self, wait: Wait) -> io::Result<Option<Event>> {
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
            let deadline = match wait {
                Wait::Block => None,
                Wait::Poll => Some(Instant::now()),
            };
            let mut fds = [pollfd(IN), pollfd(wake_fds().0)];
            if !poll_in(&mut fds, deadline)? {
                return Ok(None);
            }
            if fds[1].revents != 0 {
                drain_wake_pipe();
            }
            if fds[0].revents != 0 && !self.input.fill()? {
                return Ok(Some(Event::Eof));
            }
        }
    }

    /// (columns, rows); 80×24 when unknown.
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn size(&self) -> (usize, usize) {
        for fd in [OUT, IN] {
            // SAFETY: all-zero winsize is valid; TIOCGWINSZ fills it on success.
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            // SAFETY: TIOCGWINSZ takes a `*mut winsize`.
            if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut ws) } == 0 && ws.ws_col > 0 {
                return (ws.ws_col.into(), usize::from(ws.ws_row).max(1));
            }
        }
        (80, 24)
    }

    /// One frame, one `write(2)` (more only on a short write).
    #[expect(clippy::unused_self, reason = "same contract as the Windows backend")]
    pub(crate) fn write(&mut self, s: &str) -> io::Result<()> {
        write_all(s.as_bytes())
    }

    /// Ctrl+Z: cooked mode, stop the process group's job, raw again on `fg`.
    pub(crate) fn suspend(&mut self) -> io::Result<()> {
        write_all(EXIT_SEQ)?;
        // SAFETY: stdin fd; `cooked` is the termios captured by `enter_raw`.
        unsafe { libc::tcsetattr(IN, libc::TCSANOW, &raw const self.cooked) };
        // SAFETY: raising a signal at ourselves. Default SIGTSTP stops us here; the
        // SIGCONT handler has run by the time `raise` returns.
        unsafe { libc::raise(libc::SIGTSTP) };
        CONT.store(false, Ordering::Relaxed);
        self.apply()
    }
}

/// Raw mode derived from the original modes.
fn raw_mode(cooked: libc::termios) -> libc::termios {
    let mut raw = cooked;
    // ISIG off: Ctrl+C / Ctrl+Z / Ctrl+\ are keys; the bindings implement them.
    raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::INLCR | libc::IGNCR);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    raw
}

fn write_all(mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: writing from a live slice to stdout.
        let n = unsafe { libc::write(OUT, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = &bytes[n as usize..];
            continue;
        }
        let e = last_err();
        match e.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => {
                let mut fd = [libc::pollfd {
                    fd: OUT,
                    events: libc::POLLOUT,
                    revents: 0,
                }];
                poll_in(&mut fd, None)?;
            }
            _ => return Err(e),
        }
    }
    Ok(())
}
