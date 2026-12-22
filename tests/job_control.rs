//! The real binary on a real terminal under a real shell's job control:
//! Ctrl+Z and `fg`, `bg` and `kill`, every fatal signal, a stalled
//! terminal. Each way out must leave the shell a usable terminal.
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "real processes in real time are what is tested"
)]

use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::process::{Pid, Resource, Rlimit, Signal};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

/// Generous: starting `stty` can take seconds on a machine that swaps.
const LIMIT: Duration = Duration::from_secs(30);
/// Bracketed paste on: raw mode is set by then.
const RAW: &str = "\x1b[?2004h";
/// The last of the restore bytes.
const RESTORED: &str = "\x1b[?2004l";
/// Run the binary, telling us its pid first.
const RUN: &str = r#"sh -c 'echo "PID=$$;"; exec "$HARNESS"'"#;
/// Report the terminal's modes and the status in `$s`.
const REPORT: &str = r#"stty -a; echo "EXIT=$s;""#;

/// The binary under test; `HARNESS_BIN` names another build of it.
fn binary() -> std::ffi::OsString {
    std::env::var_os("HARNESS_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_harness").into())
}

/// In the new process: lead a session on the pty at stdin.
fn prepare() -> std::io::Result<()> {
    // A caller's `&` leaves these ignored, and the binary would respect it.
    for sig in [libc::SIGINT, libc::SIGQUIT] {
        // SAFETY: a valid signal and disposition.
        unsafe { libc::signal(sig, libc::SIG_DFL) };
    }
    rustix::process::setsid()?;
    rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
    // One byte: the kernel then writes no core and starts no crash reporter
    // for the signals sent on purpose.
    let none = Rlimit {
        current: Some(1),
        maximum: Some(1),
    };
    rustix::process::setrlimit(Resource::Core, none)?;
    Ok(())
}

/// `sh -c script` leading a session on its own pty.
struct Shell {
    master: OwnedFd,
    child: Child,
    seen: String,
}

impl Shell {
    fn run(script: &str) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pty");
        grantpt(&master).expect("grantpt");
        unlockpt(&master).expect("unlockpt");
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&master, size).expect("a window size");
        let name = ptsname(&master, Vec::new()).expect("ptsname");
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("the pty's other end");
        let stdio = || Stdio::from(slave.try_clone().expect("dup"));
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("set -m; {script}"))
            .env("HARNESS", binary())
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C")
            // Nobody answers there, and nobody is asked. No history file.
            .env("ANTHROPIC_API_KEY", "none")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env("XDG_STATE_HOME", "/dev/null")
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio());
        // SAFETY: `prepare` makes only async-signal-safe syscalls.
        unsafe { cmd.pre_exec(prepare) };
        Self {
            master,
            child: cmd.spawn().expect("sh"),
            seen: String::new(),
        }
    }

    /// Read until `what` arrives; returns everything since the last wait,
    /// up to and including it.
    fn wait(&mut self, what: &str) -> String {
        let end = Instant::now() + LIMIT;
        loop {
            if let Some(at) = self.seen.find(what) {
                let rest = self.seen.split_off(at + what.len());
                return std::mem::replace(&mut self.seen, rest);
            }
            assert!(Instant::now() < end, "no {what:?} in {:?}", self.seen);
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let tick = Timespec {
                tv_sec: 0,
                tv_nsec: 50_000_000,
            };
            if poll(&mut fds, Some(&tick)).expect("poll") == 0 {
                continue;
            }
            let mut buf = [0u8; 4096];
            let n = rustix::io::read(&self.master, &mut buf)
                .unwrap_or_else(|e| panic!("{e} before {what:?} in {:?}", self.seen));
            self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }

    fn type_in(&self, bytes: &[u8]) {
        assert_eq!(rustix::io::write(&self.master, bytes), Ok(bytes.len()));
    }

    /// The binary's pid, once it is in raw mode.
    fn started(&mut self) -> Pid {
        self.wait("PID=");
        let pid = self.wait(";");
        self.wait(RAW);
        pid.trim_end_matches(';')
            .parse()
            .ok()
            .and_then(Pid::from_raw)
            .expect("a pid")
    }

    /// The restore bytes, cooked modes and `EXIT=status` arrive, in order.
    fn ends(&mut self, status: i32) {
        self.wait(RESTORED);
        let modes = self.wait("EXIT=");
        assert_cooked(&modes);
        assert_eq!(self.wait(";"), format!("{status};"));
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Closing the pty hangs up whatever still runs on it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_cooked(stty: &str) {
    for mode in ["icanon", "echo", "isig", "icrnl"] {
        assert!(
            stty.split_whitespace()
                .any(|w| w.trim_end_matches(';') == mode),
            "{mode} is off: {stty}"
        );
    }
}

#[test]
fn ctrl_z_gives_the_terminal_back_and_fg_takes_it_again() {
    let mut sh = Shell::run(&format!("{RUN}; stty -a; echo STOPPED; fg; s=$?; {REPORT}"));
    sh.started();
    sh.type_in(b"\x1a");
    sh.wait(RESTORED);
    let stopped = sh.wait("STOPPED");
    assert_cooked(&stopped);
    sh.wait(RAW);
    sh.type_in(b"\x04");
    sh.ends(0);
}

/// SIGTSTP from outside, twice: the handler is still there the second time.
#[test]
fn a_stop_from_outside_is_repeatable() {
    let mut sh = Shell::run(&format!(
        "{RUN}; echo STOP1; fg; stty -a; echo STOP2; fg; s=$?; {REPORT}"
    ));
    let pid = sh.started();
    for stop in ["STOP1", "STOP2"] {
        rustix::process::kill_process(pid, Signal::TSTP).expect("kill");
        sh.wait(RESTORED);
        sh.wait(stop);
        sh.wait(RAW);
    }
    sh.type_in(b"\x04");
    sh.ends(0);
}

#[test]
fn every_fatal_signal_restores() {
    for sig in [
        Signal::TERM,
        Signal::HUP,
        Signal::INT,
        Signal::QUIT,
        Signal::ABORT,
        Signal::SEGV,
        Signal::BUS,
    ] {
        // On exit: bash quits too when its child died of SIGINT.
        let mut sh = Shell::run(&format!("trap 's=$?; {REPORT}' EXIT; {RUN}"));
        let pid = sh.started();
        rustix::process::kill_process(pid, sig).expect("kill");
        eprintln!("{sig:?}"); // named if the wait below fails
        sh.ends(128 + sig.as_raw());
    }
}

/// In the background the terminal is the shell's: a kill must neither stop
/// on it (SIGTTOU, status 150, which `wait` may also report from before) nor touch its modes.
#[test]
fn a_background_job_can_be_killed() {
    let mut sh = Shell::run(&format!(
        "{RUN}; bg; sleep 0.3; stty -echoe; echo BG; kill %1; kill -CONT %1; \
         while wait %1; s=$?; [ $s = 150 ]; do sleep 0.05; done; {REPORT}"
    ));
    sh.started();
    sh.type_in(b"\x1a");
    sh.wait(RESTORED);
    sh.wait("[1]"); // `bg` names the job, then continues it
    let shown = sh.wait("BG");
    assert!(!shown.contains('\x1b'), "drew over the shell: {shown:?}");
    let modes = sh.wait("EXIT=");
    assert_cooked(&modes);
    assert!(modes.contains("-echoe"), "the shell's modes kept: {modes}");
    assert_eq!(sh.wait(";"), "143;");
}

/// Nobody reads the terminal and its buffer is full: the restore bytes
/// cannot be written, and the process still ends.
#[test]
fn a_stalled_terminal_does_not_block_exit() {
    let mut sh = Shell::run(&format!("{RUN}; s=$?; {REPORT}"));
    let pid = sh.started();
    rustix::fs::fcntl_setfl(&sh.master, OFlags::NONBLOCK).expect("nonblock");
    // Each line is echoed back; once the app blocks writing, its input fills.
    let line = [[b'x'; 500].as_slice(), b"\r"].concat();
    let (end, mut idle) = (Instant::now() + LIMIT, 0);
    while idle < 10 {
        assert!(Instant::now() < end, "the terminal never filled");
        if rustix::io::write(&sh.master, &line).is_ok() {
            idle = 0;
        } else {
            idle += 1;
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    rustix::process::kill_process(pid, Signal::TERM).expect("kill");
    let end = Instant::now() + Duration::from_secs(3);
    while rustix::process::test_kill_process(pid).is_ok() {
        assert!(Instant::now() < end, "still running after SIGTERM");
        std::thread::sleep(Duration::from_millis(10));
    }
}
