//! Real pseudo-terminals, in-process (no external programs): raw mode,
//! reads, resize and resume events, restore on every exit path.

use std::future::poll_fn;
use std::os::fd::OwnedFd;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use os::{Modes, Size, TermEvent, Terminal};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{InputModes, LocalModes, OutputModes, Winsize, tcgetattr, tcsetwinsize};

use super::{Shared, fatal_restore, raw_mode, restore};
use crate::Tty;
use crate::lease::{FATAL, Op};

/// The lease and the signal flags are process-wide: one pty test at a time.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
}

fn pty() -> Pty {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap();
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    Pty { master, slave }
}

impl Pty {
    fn tty(&self) -> Tty {
        let a = self.slave.try_clone().unwrap();
        let b = self.slave.try_clone().unwrap();
        Tty::from_fds(a, b).unwrap()
    }

    /// Everything the slave side wrote within `ms`.
    fn output(&self, ms: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let t = Timespec {
                tv_sec: 0,
                tv_nsec: ms * 1_000_000,
            };
            if poll(&mut fds, Some(&t)).unwrap() == 0 {
                return out;
            }
            match rustix::io::read(&self.master, &mut buf) {
                Ok(0) | Err(_) => return out,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn type_in(&self, bytes: &[u8]) {
        assert_eq!(rustix::io::write(&self.master, bytes).unwrap(), bytes.len());
    }
}

fn modes() -> Modes {
    Modes {
        enable: b"\x1b[?2004h",
        restore: b"\x1b[?2004l\x1b[?25h",
    }
}

fn next(tty: &mut Tty) -> TermEvent {
    rt::run(async {
        rt::timeout(Duration::from_secs(5), poll_fn(|cx| tty.poll_event(cx)))
            .await
            .expect("an event within 5 s")
            .unwrap()
    })
}

fn is_raw(fd: &OwnedFd) -> bool {
    let t = tcgetattr(fd).unwrap();
    !t.local_modes
        .intersects(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG)
        && !t.input_modes.contains(InputModes::ICRNL)
}

#[test]
fn raw_mode_flags() {
    let p = pty();
    let cooked = tcgetattr(&p.slave).unwrap();
    let raw = raw_mode(&cooked);
    assert!(
        !raw.local_modes.intersects(
            LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG
        )
    );
    assert!(
        !raw.input_modes
            .intersects(InputModes::IXON | InputModes::ICRNL | InputModes::ISTRIP)
    );
    assert_eq!(
        raw.output_modes.contains(OutputModes::OPOST),
        cooked.output_modes.contains(OutputModes::OPOST),
        "OPOST kept"
    );
}

#[test]
fn session_reads_resizes_and_restores() {
    let _g = serial();
    let p = pty();
    let cooked = tcgetattr(&p.slave).unwrap();
    tcsetwinsize(
        &p.master,
        Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let mut tty = p.tty();
    assert!(tty.is_interactive());
    assert_eq!(tty.size(), Size::new(100, 30));

    tty.enter_raw(modes()).unwrap();
    tty.enter_raw(modes()).unwrap(); // idempotent
    assert!(is_raw(&p.slave));
    assert_eq!(p.output(50), b"\x1b[?2004h");

    // A second editor is refused while the first holds the terminal.
    let mut other = p.tty();
    assert_eq!(
        other.enter_raw(Modes::default()).unwrap_err().kind(),
        std::io::ErrorKind::ResourceBusy
    );

    // Raw bytes: no echo, CR not translated.
    p.type_in(b"ab\r\x03");
    let mut got = Vec::new();
    while got.len() < 4 {
        match next(&mut tty) {
            TermEvent::Bytes(b) => got.extend(b),
            ev => panic!("unexpected {ev:?}"),
        }
    }
    assert_eq!(got, b"ab\r\x03");
    assert_eq!(p.output(20), b"", "no echo");

    // Resize: the signal wakes the poll through the self-pipe.
    tcsetwinsize(
        &p.master,
        Winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    // SAFETY: our SIGWINCH handler is installed (raw session).
    unsafe { libc::raise(libc::SIGWINCH) };
    assert_eq!(next(&mut tty), TermEvent::Resize(Size::new(120, 40)));

    // Continued without a restore: raw mode, and the modes undone and set.
    let _ = rustix::termios::tcsetattr(&p.slave, rustix::termios::OptionalActions::Now, &cooked);
    // SAFETY: our SIGCONT handler is installed.
    unsafe { libc::raise(libc::SIGCONT) };
    assert_eq!(next(&mut tty), TermEvent::Resumed);
    assert!(is_raw(&p.slave), "re-applied on resume");
    assert_eq!(p.output(50), b"\x1b[?2004l\x1b[?25h\x1b[?2004h");

    // Frames are written whole.
    let frame = vec![b'x'; 20_000];
    let reader = std::thread::scope(|s| {
        let h = s.spawn(|| p.output(200));
        tty.write(&frame).unwrap();
        h.join().unwrap()
    });
    assert_eq!(reader.len(), frame.len());

    tty.leave_raw().unwrap();
    tty.leave_raw().unwrap(); // idempotent
    assert_eq!(tcgetattr(&p.slave).unwrap().local_modes, cooked.local_modes);
    assert_eq!(p.output(50), b"\x1b[?2004l\x1b[?25h");

    // Released: another session may start now; drop restores it.
    other.enter_raw(modes()).unwrap();
    assert!(is_raw(&p.slave));
    drop(other);
    assert!(!is_raw(&p.slave), "drop restores");
    assert!(p.output(50).ends_with(b"\x1b[?2004l\x1b[?25h"));
}

#[test]
fn panic_hook_restores() {
    let _g = serial();
    let p = pty();
    let mut tty = p.tty();
    tty.enter_raw(modes()).unwrap();
    let _ = p.output(30);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        panic!("boom (expected by the test)")
    }));
    assert!(r.is_err());
    assert!(!is_raw(&p.slave), "the hook restored the modes");
    assert_eq!(p.output(50), b"\x1b[?2004l\x1b[?25h");
    // The session's own leave finds nothing more to do.
    tty.leave_raw().unwrap();
    assert_eq!(p.output(30), b"");
}

/// The fatal-signal path (minus the re-raise) on a private lease: modes and
/// bytes restored, and the lease never leaves `FATAL`.
#[test]
fn fatal_restore_is_final() {
    let p = pty();
    let sh: &'static Shared = Box::leak(Box::new(Shared::new()));
    let cooked = tcgetattr(&p.slave).unwrap();
    assert!(sh.lease.apply(Op::Claim).is_some());
    // SAFETY: we hold `CLAIMED` on this private lease.
    unsafe { sh.saved.set(Some(cooked.clone())) };
    // SAFETY: as above.
    unsafe { sh.restore.set(b"BYE") };
    let fd = std::os::fd::AsRawFd::as_raw_fd(&p.slave);
    sh.input.store(fd, std::sync::atomic::Ordering::Release);
    sh.output.store(fd, std::sync::atomic::Ordering::Release);
    assert!(sh.lease.apply(Op::Publish).is_some());
    rustix::termios::tcsetattr(
        &p.slave,
        rustix::termios::OptionalActions::Now,
        &raw_mode(&cooked),
    )
    .unwrap();

    fatal_restore(sh);
    assert_eq!(sh.lease.get(), FATAL);
    assert!(!is_raw(&p.slave));
    assert_eq!(p.output(50), b"BYE");
    // Nothing restores or claims again; a second fatal signal is a no-op.
    restore(sh).unwrap();
    fatal_restore(sh);
    assert_eq!(p.output(30), b"");
    assert_eq!(sh.lease.apply(Op::Release), None);
    assert_eq!(sh.lease.get(), FATAL);
}

#[test]
fn hangup_is_closed() {
    let _g = serial();
    let p = pty();
    let mut tty = p.tty();
    tty.enter_raw(Modes::default()).unwrap();
    drop(p.master);
    assert_eq!(next(&mut tty), TermEvent::Closed);
    assert_eq!(next(&mut tty), TermEvent::Closed, "stays closed");
    tty.leave_raw().unwrap();
}

#[test]
fn piped_fallback() {
    let (r, w) = rustix::pipe::pipe().unwrap();
    let (_out_r, out_w) = rustix::pipe::pipe().unwrap();
    let mut tty = Tty::from_fds(r, out_w).unwrap();
    assert!(!tty.is_interactive());
    assert_eq!(tty.size(), Size::FALLBACK);
    tty.enter_raw(modes()).unwrap(); // no-op
    tty.leave_raw().unwrap();
    rustix::io::write(&w, b"line\n").unwrap();
    assert_eq!(next(&mut tty), TermEvent::Bytes(b"line\n".to_vec()));
    drop(w);
    assert_eq!(next(&mut tty), TermEvent::Closed);
    assert_eq!(next(&mut tty), TermEvent::Closed);
}

/// A pending poll that is dropped loses nothing (cancel safety).
#[test]
fn cancelled_poll_loses_nothing() {
    let _g = serial();
    let p = pty();
    let mut tty = p.tty();
    tty.enter_raw(Modes::default()).unwrap();
    let r = rt::run(async {
        rt::timeout(Duration::from_millis(30), poll_fn(|cx| tty.poll_event(cx))).await
    });
    assert!(r.is_err(), "nothing typed yet");
    p.type_in(b"z");
    assert_eq!(next(&mut tty), TermEvent::Bytes(b"z".to_vec()));
    tty.leave_raw().unwrap();
}

/// Not a test by itself: [`a_crash_restores`] runs it in a child process on
/// a pty, and it crashes the way `TERM_CRASH` says.
#[test]
fn crash_child() {
    let Some(how) = std::env::var_os("TERM_CRASH") else {
        return;
    };
    let core = rustix::process::Rlimit {
        current: Some(1), // one byte: no core file, no crash reporter
        maximum: Some(1),
    };
    rustix::process::setrlimit(rustix::process::Resource::Core, core).unwrap();
    let mut tty = Tty::open().unwrap();
    tty.enter_raw(modes()).unwrap();
    match how.to_str().unwrap() {
        "abort" => std::process::abort(),
        // On a worker, with its signals blocked, while this thread draws.
        #[cfg(target_os = "linux")]
        "worker" => {
            let _ = qos::spawn("w", 64 << 10, qos::Qos::Default, || {
                std::thread::sleep(Duration::from_millis(5));
                std::process::abort()
            });
            loop {
                tty.write(b"frame").unwrap();
                // The parent reads only at the end: don't fill the pty.
                std::thread::sleep(Duration::from_micros(20));
            }
        }
        "overflow" => {
            overflow(&[0; 1024]);
        }
        "trap" => trap(),
        #[cfg(target_os = "linux")]
        "worker trap" => {
            let _ = qos::spawn("w", 64 << 10, qos::Qos::Default, || trap());
            std::thread::sleep(Duration::from_secs(10));
        }
        _ => {
            // SAFETY: not sound on purpose: the fault is what is tested.
            unsafe { std::ptr::without_provenance_mut::<u8>(8).write_volatile(1) };
        }
    }
}

/// A panic of a release build (`panic=immediate-abort`).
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

/// The signal [`trap`] raises.
const TRAP: i32 = if cfg!(target_arch = "x86_64") {
    libc::SIGILL
} else {
    libc::SIGTRAP
};

#[expect(unconditional_recursion, reason = "overflows the stack on purpose")]
fn overflow(from: &[u8; 1024]) -> u8 {
    let here = std::hint::black_box(*from);
    overflow(&here).wrapping_add(here[7])
}

/// A real fault, a stack overflow (std's handler still reports it) and an
/// abort, as native libraries raise them, end by that signal with the
/// terminal given back.
#[test]
fn a_crash_restores() {
    use std::os::unix::process::ExitStatusExt;
    for (how, sig) in [
        ("abort", libc::SIGABRT),
        #[cfg(target_os = "linux")]
        ("worker", libc::SIGABRT),
        ("overflow", libc::SIGABRT),
        ("fault", libc::SIGSEGV),
        ("trap", TRAP),
        #[cfg(target_os = "linux")]
        ("worker trap", TRAP),
    ] {
        let p = pty();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "unix::tests::crash_child", "--nocapture"])
            .env("TERM_CRASH", how)
            .stdin(p.slave.try_clone().unwrap())
            .stdout(p.slave.try_clone().unwrap())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.signal(), Some(sig), "{how}: {err}");
        assert!(!is_raw(&p.slave), "{how}: still raw");
        let wrote = p.output(50);
        assert!(wrote.ends_with(modes().restore), "{how}: {wrote:?}");
        assert_eq!(
            err.contains("overflowed its stack"),
            how == "overflow",
            "{err}"
        );
        assert_eq!(
            err.matches("a bug of its own").count(),
            usize::from(how.ends_with("trap")),
            "{how}: {err}"
        );
    }
}
