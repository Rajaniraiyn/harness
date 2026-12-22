//! A program on a pseudo-terminal, and what it wrote there.

use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::process::{Resource, Rlimit};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

/// Generous: starting `stty` can take seconds on a machine that swaps.
pub(crate) const LIMIT: Duration = Duration::from_secs(30);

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

/// A command leading a session on its own pty.
pub(crate) struct Terminal {
    pub(crate) master: OwnedFd,
    pub(crate) child: Child,
    seen: String,
}

impl Terminal {
    pub(crate) fn start(cmd: &mut Command) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pty");
        // Else the program holds its own terminal open, and never hears that
        // it is gone.
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).expect("cloexec");
        grantpt(&master).expect("grantpt");
        unlockpt(&master).expect("unlockpt");
        let name = ptsname(&master, Vec::new()).expect("ptsname");
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("the pty's other end");
        let stdio = || Stdio::from(slave.try_clone().expect("dup"));
        cmd.env("TERM", "xterm-256color")
            .stdin(stdio())
            .stdout(stdio())
            .stderr(stdio());
        // SAFETY: `prepare` makes only async-signal-safe syscalls.
        unsafe { cmd.pre_exec(prepare) };
        set_size(&master, 80, 24);
        Self {
            master,
            child: cmd.spawn().expect("the program"),
            seen: String::new(),
        }
    }

    /// Read until `what` arrives; returns everything since the last wait,
    /// up to and including it.
    pub(crate) fn wait(&mut self, what: &str) -> String {
        let end = Instant::now() + LIMIT;
        loop {
            if let Some(at) = self.seen.find(what) {
                let rest = self.seen.split_off(at + what.len());
                return std::mem::replace(&mut self.seen, rest);
            }
            assert!(Instant::now() < end, "no {what:?} in {:?}", self.last());
            self.read(Duration::from_millis(50))
                .unwrap_or_else(|e| panic!("{e} before {what:?} in {:?}", self.last()));
        }
    }

    /// The end of what it wrote, for a message.
    fn last(&self) -> &str {
        let at = self.seen.len().saturating_sub(2000);
        &self.seen[self.seen.ceil_char_boundary(at)..]
    }

    /// What arrives within `limit`; whether something did.
    pub(crate) fn read(&mut self, limit: Duration) -> rustix::io::Result<bool> {
        let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
        let limit = Timespec::try_from(limit).expect("a short time");
        if poll(&mut fds, Some(&limit))? == 0 {
            return Ok(false);
        }
        let mut buf = [0u8; 4096];
        let n = rustix::io::read(&self.master, &mut buf)?;
        self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        Ok(true)
    }

    pub(crate) fn type_in(&self, bytes: &[u8]) {
        assert_eq!(rustix::io::write(&self.master, bytes), Ok(bytes.len()));
    }
}

pub(crate) fn set_size(master: &OwnedFd, cols: u16, rows: u16) {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(master, size).expect("a window size");
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // Closing the pty hangs up whatever still runs on it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
