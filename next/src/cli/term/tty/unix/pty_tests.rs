//! Tests on real descriptors. The terminal is process-global (raw mode, signal dispositions,
//! stdin and stdout), so each test runs this test binary again as a child on one of the
//! `#[ignore]`d `child_*` tests below, with the slave of a fresh pty (or a pipe, or a file)
//! as its stdin, and drives or inspects it from outside. The parent waits on what the child
//! prints or does, never on time; the long watchdog only turns a hang into a failure.

use std::{
    env, fs,
    future::poll_fn,
    io::Write,
    os::{fd::OwnedFd, unix::process::ExitStatusExt},
    pin::Pin,
    process::{Child, Command, Stdio},
};

use futures_core::Stream;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags, fcntl_getfl, open},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    stdio::stdin,
    termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize},
};

use crate::cli::term::{
    edit::{Event, KeyCode},
    tty::{Term, lines},
};

/// A hung child fails the test after this long.
const WATCHDOG: Timespec = Timespec {
    tv_sec: 60,
    tv_nsec: 0,
};

/// This test binary, set to run the one `#[ignore]`d test `name` of this module.
fn child(name: &str) -> Command {
    let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    let mut command = Command::new(env::current_exe().expect("the test binary"));
    command.args(["--ignored", "--exact", &format!("{module}::{name}")]);
    command
}

fn signal(child: &Child, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(child.id()).expect("a pid");
    // SAFETY: sending a signal to our own child.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "kill");
}

/// A pty pair, and what the child printed that the test has not looked at yet.
struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
    seen: Vec<u8>,
}

impl Pty {
    fn new() -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
        grantpt(&master).expect("grantpt");
        unlockpt(&master).expect("unlockpt");
        let path = ptsname(&master, Vec::new()).expect("ptsname");
        let slave = open(path, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).expect("slave");
        Self {
            master,
            slave,
            seen: Vec::new(),
        }
    }

    fn spawn(&self, name: &str) -> Child {
        let slave = || Stdio::from(self.slave.try_clone().expect("dup"));
        child(name)
            .stdin(slave())
            .stdout(slave())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn")
    }

    fn send(&self, bytes: &[u8]) {
        assert_eq!(
            rustix::io::write(&self.master, bytes),
            Ok(bytes.len()),
            "write"
        );
    }

    /// Waits until the child has printed `marker`, and forgets everything up to it.
    fn expect(&mut self, marker: &str) {
        loop {
            let found = self
                .seen
                .windows(marker.len())
                .position(|window| window == marker.as_bytes());
            if let Some(at) = found {
                self.seen.drain(..at + marker.len());
                return;
            }
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let ready = poll(&mut fds, Some(&WATCHDOG)).expect("poll");
            let seen = String::from_utf8_lossy(&self.seen);
            assert!(ready > 0, "timed out waiting for {marker:?}; saw {seen:?}");
            let mut bytes = [0u8; 1024];
            let n = rustix::io::read(&self.master, &mut bytes).expect("read");
            self.seen.extend_from_slice(&bytes[..n]);
        }
    }

    fn cooked(&self) -> bool {
        let modes = tcgetattr(&self.slave).expect("tcgetattr").local_modes;
        modes.contains(LocalModes::ICANON | LocalModes::ECHO)
    }

    fn nonblocking(&self) -> bool {
        fcntl_getfl(&self.slave)
            .expect("fcntl")
            .contains(OFlags::NONBLOCK)
    }
}

async fn next(term: &mut Term) -> Event {
    poll_fn(|cx| Pin::new(&mut *term).poll_next(cx))
        .await
        .expect("the terminal ended")
        .expect("a read error")
}

async fn say(term: &mut Term, text: &str) {
    term.print(text);
    poll_fn(|cx| term.poll_flush(cx)).await.expect("flush");
}

fn key(c: char) -> Event {
    Event::Key(KeyCode::Char(c).into())
}

#[test]
#[ignore = "run by `a_session_on_a_pty`, with a pty as stdin and stdout"]
fn child_session() {
    rt::block_on(async {
        let cooked = tcgetattr(stdin()).expect("tcgetattr");
        let mut term = Term::open().expect("open");
        let raw = tcgetattr(stdin()).expect("tcgetattr");
        let keys = LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
        assert!(!raw.local_modes.intersects(keys), "raw mode is on");
        assert!(
            fcntl_getfl(stdin())
                .expect("fcntl")
                .contains(OFlags::NONBLOCK)
        );
        say(&mut term, "<<up>>").await;

        assert_eq!(next(&mut term).await, key('a'));
        assert_eq!(next(&mut term).await, key('b'));
        assert_eq!(next(&mut term).await, Event::Key(KeyCode::Up.into()));
        say(&mut term, "<<keys>>").await;

        // Nothing follows the Esc: only the 50 ms timer can resolve it.
        assert_eq!(next(&mut term).await, Event::Key(KeyCode::Esc.into()));
        say(&mut term, "<<esc>>").await;

        assert_eq!(next(&mut term).await, Event::Resize { cols: 50, rows: 20 });
        assert_eq!(term.size(), (50, 20));
        say(&mut term, "<<resize>>").await;

        drop(term);
        let after = tcgetattr(stdin()).expect("tcgetattr");
        assert_eq!(after.local_modes, cooked.local_modes, "restored on drop");
        assert_eq!(after.input_modes, cooked.input_modes, "restored on drop");
        assert!(
            !fcntl_getfl(stdin())
                .expect("fcntl")
                .contains(OFlags::NONBLOCK)
        );
    });
}

#[test]
fn a_session_on_a_pty() {
    let mut pty = Pty::new();
    let mut child = pty.spawn("child_session");
    pty.expect("<<up>>");
    pty.send(b"ab\x1b[A");
    pty.expect("<<keys>>");
    pty.send(b"\x1b");
    pty.expect("<<esc>>");
    let size = Winsize {
        ws_row: 20,
        ws_col: 50,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&pty.master, size).expect("tcsetwinsize");
    // The pty's foreground group is not the child's: deliver the signal the kernel would.
    signal(&child, libc::SIGWINCH);
    pty.expect("<<resize>>");
    let status = child.wait().expect("wait");
    assert!(status.success(), "the child's assertions held: {status}");
    pty.expect("\x1b[?2004l");
    assert!(pty.cooked() && !pty.nonblocking());
}

#[test]
#[ignore = "run by `stop_continue_and_kill_on_a_pty`, with a pty as stdin and stdout"]
fn child_stopped() {
    rt::block_on(async {
        let mut term = Term::open().expect("open");
        say(&mut term, "<<up>>").await;
        // The continue re-enters raw mode and repaints.
        assert!(matches!(next(&mut term).await, Event::Resize { .. }));
        say(&mut term, "<<back>>").await;
        // Parks until the parent kills it.
        next(&mut term).await;
    });
}

#[test]
fn stop_continue_and_kill_on_a_pty() {
    let mut pty = Pty::new();
    let mut child = pty.spawn("child_stopped");
    pty.expect("<<up>>");
    assert!(!pty.cooked() && pty.nonblocking());

    signal(&child, libc::SIGTSTP);
    // The handler puts the flags back after the escapes (the escape write must not block),
    // so only the stop itself shows the whole restore is done.
    wait_stopped(&child);
    pty.expect("\x1b[?2004l");
    assert!(pty.cooked() && !pty.nonblocking(), "restored for the shell");

    signal(&child, libc::SIGCONT);
    pty.expect("<<back>>");
    assert!(!pty.cooked() && pty.nonblocking(), "raw again");

    signal(&child, libc::SIGTERM);
    let status = child.wait().expect("wait");
    assert_eq!(status.signal(), Some(libc::SIGTERM), "died of the signal");
    assert!(
        pty.cooked() && !pty.nonblocking(),
        "restored by the handler"
    );
}

/// Waits until `child` is stopped (not merely signaled): what the stop handler leaves behind.
fn wait_stopped(child: &Child) {
    let pid = libc::pid_t::try_from(child.id()).expect("a pid");
    let mut status = 0;
    // SAFETY: waits for our own child; `status` is a valid out-parameter.
    let waited = unsafe { libc::waitpid(pid, &raw mut status, libc::WUNTRACED) };
    assert_eq!(waited, pid, "waitpid");
    assert!(libc::WIFSTOPPED(status), "the child stopped");
}

#[test]
#[ignore = "run by `a_second_stop_before_the_reader_ran_is_caught`, with a pty as stdin and stdout"]
fn child_stopped_twice() {
    rt::block_on(async {
        let mut term = Term::open().expect("open");
        say(&mut term, "<<up>>").await;
        // Two stops with nobody polling the terminal in between: the handler of the first
        // continue is not back until the reader runs, unless the stop itself puts it back.
        // SAFETY: stops this process, as the shell's Ctrl+Z does.
        unsafe { libc::raise(libc::SIGTSTP) };
        // SAFETY: as above.
        unsafe { libc::raise(libc::SIGTSTP) };
        say(&mut term, "<<done>>").await;
    });
}

#[test]
fn a_second_stop_before_the_reader_ran_is_caught() {
    let mut pty = Pty::new();
    let mut child = pty.spawn("child_stopped_twice");
    pty.expect("<<up>>");
    for _ in 0..2 {
        wait_stopped(&child);
        // The handler wrote the escapes after the modes, before it stopped the process.
        pty.expect("\x1b[?2004l");
        assert!(pty.cooked() && !pty.nonblocking(), "restored for the shell");
        signal(&child, libc::SIGCONT);
    }
    pty.expect("<<done>>");
    assert!(child.wait().expect("wait").success());
}

#[test]
#[ignore = "run by `a_restore_that_won_the_race_is_not_undone_by_a_continue`, with a pty"]
fn child_restored_then_continued() {
    rt::block_on(async {
        let mut term = Term::open().expect("open");
        // A fatal signal on another thread took the restore while this one was still
        // entering: the continue must not enter again.
        super::emergency_restore();
        say(&mut term, "<<restored>>").await;
        let next = poll_fn(|cx| Pin::new(&mut term).poll_next(cx)).await;
        let refused = next.is_some_and(|event| event.is_err());
        assert!(refused, "the entry fails once the restore is gone");
        say(&mut term, "<<refused>>").await;
    });
}

#[test]
fn a_restore_that_won_the_race_is_not_undone_by_a_continue() {
    let mut pty = Pty::new();
    let mut child = pty.spawn("child_restored_then_continued");
    pty.expect("<<restored>>");
    signal(&child, libc::SIGCONT);
    pty.expect("<<refused>>");
    assert!(pty.cooked() && !pty.nonblocking(), "still cooked");
    assert!(child.wait().expect("wait").success());
}

/// Reads all of stdin as lines and checks them against what the parent feeds.
async fn read_lines() -> Vec<Result<String, std::io::ErrorKind>> {
    let mut lines = lines().expect("lines");
    let mut got = Vec::new();
    while let Some(line) = poll_fn(|cx| Pin::new(&mut lines).poll_next(cx)).await {
        got.push(line.map_err(|error| error.kind()));
    }
    got
}

#[test]
#[ignore = "run by the `lines_*` tests, with their own stdin"]
fn child_lines() {
    let expected = ["one", "two", "three"].map(|line| Ok(line.to_owned()));
    assert_eq!(rt::block_on(read_lines()), expected);
}

#[test]
#[ignore = "run by `lines_skip_a_bad_line`, with a pipe as stdin"]
fn child_lines_bad() {
    let got = rt::block_on(read_lines());
    let expected = [
        Ok("ok".to_owned()),
        Err(std::io::ErrorKind::InvalidData),
        Ok("after".to_owned()),
    ];
    assert_eq!(got, expected);
}

#[test]
#[ignore = "run by `lines_over_dev_null`, with /dev/null as stdin"]
fn child_lines_empty() {
    assert_eq!(rt::block_on(read_lines()), []);
}

/// Runs `name` with `stdin`, and asserts it passed.
fn passes(name: &str, stdin: Stdio, feed: &[&[u8]]) {
    let mut child = child(name)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn");
    if let Some(mut pipe) = child.stdin.take() {
        for chunk in feed {
            pipe.write_all(chunk).expect("feed");
            pipe.flush().expect("flush");
        }
    }
    let output = child.wait_with_output().expect("wait");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{name} failed: {stdout}");
}

#[test]
fn lines_over_a_pipe() {
    // Split mid-line and mid-`\r\n`, so the second chunk completes what the first began.
    passes(
        "child_lines",
        Stdio::piped(),
        &[b"one\r", b"\ntw", b"o\nthree"],
    );
}

#[test]
fn lines_over_a_regular_file() {
    let path = env::temp_dir().join(format!("harness-lines-{}", std::process::id()));
    fs::write(&path, b"one\r\ntwo\nthree").expect("write");
    let file = fs::File::open(&path).expect("open");
    passes("child_lines", Stdio::from(file), &[]);
    fs::remove_file(&path).expect("remove");
}

#[test]
fn lines_over_dev_null() {
    passes("child_lines_empty", Stdio::null(), &[]);
}

#[test]
fn lines_skip_a_bad_line() {
    passes(
        "child_lines_bad",
        Stdio::piped(),
        &[b"ok\n\xff\xfe\nafter\n"],
    );
}
