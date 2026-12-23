//! The real binary on a real terminal under a real shell's job control:
//! Ctrl+Z and `fg`, `bg` and `kill`, every fatal signal, a stalled
//! terminal. Each way out must leave the shell a usable terminal.
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "real processes in real time are what is tested"
)]

mod common;
#[path = "common/pty.rs"]
mod pty;

use std::process::Command;
use std::time::{Duration, Instant};

use rustix::fs::OFlags;
use rustix::process::{Pid, Signal};

use pty::{LIMIT, Terminal};

/// Bracketed paste on: raw mode is set by then.
const RAW: &str = "\x1b[?2004h";
/// The last of the restore bytes.
const RESTORED: &str = "\x1b[?2004l";
/// Run the binary, telling us its pid first.
const RUN: &str = r#"sh -c 'echo "PID=$$;"; exec "$HARNESS"'"#;
/// Report the terminal's modes and the status in `$s`.
const REPORT: &str = r#"stty -a; echo "EXIT=$s;""#;

/// `sh -c script` under job control, `$HARNESS` being the binary.
fn run(script: &str) -> Terminal {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("set -m; {script}"))
        .env("HARNESS", common::binary())
        .env("LC_ALL", "C")
        // Nobody answers there, and nobody is asked. No history file.
        .env("ANTHROPIC_API_KEY", "none")
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
        .env("XDG_STATE_HOME", "/dev/null")
        // Nor does it share the user's hub.
        .env("XDG_RUNTIME_DIR", "/dev/null")
        .env("TMPDIR", "/dev/null");
    Terminal::start(&mut cmd)
}

impl Terminal {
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
    let mut sh = run(&format!("{RUN}; stty -a; echo STOPPED; fg; s=$?; {REPORT}"));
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
    let mut sh = run(&format!(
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
        let mut sh = run(&format!("trap 's=$?; {REPORT}' EXIT; {RUN}"));
        let pid = sh.started();
        rustix::process::kill_process(pid, sig).expect("kill");
        eprintln!("{sig:?}"); // named if the wait below fails
        sh.ends(128 + sig.as_raw());
    }
}

/// Release builds panic by an illegal instruction: the terminal is given back
/// all the same, and a line says what happened.
#[test]
fn a_panic_restores_and_says_so() {
    for sig in [Signal::ILL, Signal::TRAP] {
        let mut sh = run(&format!("{RUN}; s=$?; {REPORT}"));
        let pid = sh.started();
        rustix::process::kill_process(pid, sig).expect("kill");
        sh.wait(RESTORED);
        sh.wait("harness stopped: it ran into a bug of its own.");
        let modes = sh.wait("EXIT=");
        assert_cooked(&modes);
        assert_eq!(sh.wait(";"), format!("{};", 128 + sig.as_raw()));
    }
}

/// In the background the terminal is the shell's: a kill must neither stop
/// on it (SIGTTOU, status 150, which `wait` may also report from before) nor touch its modes.
#[test]
fn a_background_job_can_be_killed() {
    let mut sh = run(&format!(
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
    let mut sh = run(&format!("{RUN}; s=$?; {REPORT}"));
    let pid = sh.started();
    rustix::fs::fcntl_setfl(&sh.master, OFlags::NONBLOCK).expect("nonblock");
    // Each line prints a page; once the app blocks writing, its input fills.
    let line = b"/help\r".repeat(20);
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
