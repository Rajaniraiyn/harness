use std::{
    io,
    os::{fd::OwnedFd, unix::process::CommandExt},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll, ready},
};

#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
#[cfg(target_os = "android")]
use std::os::fd::FromRawFd;
#[cfg(not(target_vendor = "apple"))]
use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

use bytes::Bytes;
use rt::{Interest, Qos, Ready, Wait};
#[cfg(target_os = "linux")]
use rustix::process::{PidfdFlags, pidfd_open};
#[cfg(not(target_vendor = "apple"))]
use rustix::process::{WaitId, WaitIdOptions, waitid};
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{Errno, ioctl_fionread, read, write},
    process::{Pid, Signal, WaitOptions, kill_process_group, waitpid},
};

use super::{CHUNK, Command, Exit, Stdin, lock};

#[derive(Debug)]
pub(super) struct Process {
    group: Arc<Group>,
    _stdin: Option<Input>,
}

/// The group leader's PID and whether its status has been collected.
#[derive(Debug)]
struct Group(Pid, AtomicBool);

impl Group {
    fn new(pid: Pid) -> Self {
        Self(pid, AtomicBool::new(false))
    }

    /// Collects the leader's status if it has exited (`NOHANG`) or once it does (`empty`).
    /// After that the PID, which the OS may reuse, is never waited on again.
    fn reap(&self, options: WaitOptions) {
        while !self.1.load(Relaxed) {
            match waitpid(Some(self.0), options) {
                Err(Errno::INTR) => {}
                Ok(None) => return,
                Ok(Some(_)) | Err(_) => self.1.store(true, Relaxed),
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // The last owner is the process after signalling, or an exit callback after
        // signalling and observing exit. Keeping the leader waitable reserves its PID.
        self.reap(WaitOptions::NOHANG);
    }
}

impl Process {
    pub(super) fn id(&self) -> u32 {
        self.group.0.as_raw_pid() as u32
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        self.signal(Signal::KILL)
    }

    pub(super) fn terminate(&self) -> io::Result<()> {
        self.signal(Signal::TERM)
    }

    fn signal(&self, signal: Signal) -> io::Result<()> {
        match kill_process_group(self.group.0, signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(not(target_vendor = "apple"))]
    fn watch_exit(&self, exit: &Arc<Exit>) -> io::Result<()> {
        let pid = self.group.0;
        let fd = match open_pidfd(pid) {
            Ok(fd) => fd,
            Err(error)
                if [Errno::NOSYS, Errno::PERM, Errno::ACCESS]
                    .iter()
                    .any(|errno| error.raw_os_error() == Some(errno.raw_os_error())) =>
            {
                let group = Arc::clone(&self.group);
                let exit = Arc::clone(exit);
                drop(rt::work(Qos::Default, move || {
                    exit.finish(status(&WaitId::Pid(group.0), WaitIdOptions::empty()));
                })?);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let group = Arc::clone(&self.group);
        let exit = Arc::clone(exit);
        super::watch_exit(fd, move |fd| {
            let options = WaitIdOptions::NOHANG;
            #[cfg(target_os = "linux")]
            let outcome = status(&WaitId::PidFd(fd.as_fd()), options).or_else(|err| {
                // Linux 5.3 introduced pidfd_open; P_PIDFD arrived in 5.4.
                if err.raw_os_error() == Some(Errno::INVAL.raw_os_error()) {
                    status(&WaitId::Pid(group.0), options)
                } else {
                    Err(err)
                }
            });
            #[cfg(target_os = "android")]
            let outcome = {
                let _ = fd;
                // rustix exposes P_PIDFD on Linux only. The pidfd has signalled
                // and the unreaped leader still reserves this PID.
                status(&WaitId::Pid(group.0), options)
            };
            exit.finish(outcome);
        })
    }

    #[cfg(target_vendor = "apple")]
    #[expect(clippy::todo, reason = "U3 runs on the Mac machine")]
    fn watch_exit(_: &Self, _: &Arc<Exit>) -> io::Result<()> {
        todo!("U3: DISPATCH_SOURCE_TYPE_PROC")
    }
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: Pid) -> io::Result<OwnedFd> {
    Ok(pidfd_open(pid, PidfdFlags::empty())?)
}

#[cfg(target_os = "android")]
fn open_pidfd(pid: Pid) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes a PID and zero flags, with no pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw_pid(), 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful pidfd_open returns an owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

impl Drop for Process {
    fn drop(&mut self) {
        let killed = self.kill().is_ok();
        // The exit registration still owns the group: no exit was observed yet, and it may
        // never be dispatched if the rt driver is gone by the time the leader dies. The
        // killed leader exits at once, so a job thread reaps it whether or not a driver
        // is left, and that reaper's lifetime is its own.
        if killed && Arc::strong_count(&self.group) > 1 {
            let group = Arc::clone(&self.group);
            drop(rt::work(Qos::Default, move || {
                group.reap(WaitOptions::empty());
            }));
        }
    }
}

#[cfg(not(target_vendor = "apple"))]
fn status(id: &WaitId<'_>, options: WaitIdOptions) -> io::Result<ExitStatus> {
    let info = loop {
        match waitid(
            id.clone(),
            options | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Err(Errno::INTR) => {}
            result => break result?,
        }
    }
    .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
    let raw = if let Some(code) = info.exit_status() {
        code << 8
    } else {
        info.terminating_signal().unwrap_or_default() | (i32::from(info.dumped()) << 7)
    };
    Ok(ExitStatus::from_raw(raw))
}

pub(super) fn spawn(command: &Command, exit: &Arc<Exit>) -> io::Result<(Process, Reader, Reader)> {
    if cfg!(target_vendor = "apple") {
        // Exit registration is pending U3: refuse before a child exists to be left behind.
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut cmd = std::process::Command::new(&command.program);
    cmd.args(&command.args).process_group(0);
    if let Some(dir) = &command.cwd {
        cmd.current_dir(dir);
    }
    if command.env_clear {
        cmd.env_clear();
    }
    for (key, value) in &command.env {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }

    let (stdout, child_stdout) = pipe()?;
    let (stderr, child_stderr) = pipe()?;
    let stdout = Reader::new(stdout)?;
    let stderr = Reader::new(stderr)?;
    cmd.stdout(Stdio::from(child_stdout))
        .stderr(Stdio::from(child_stderr));
    let stdin = match &command.stdin {
        Stdin::Bytes(bytes) if !bytes.is_empty() => {
            let (child_stdin, writer) = pipe()?;
            cmd.stdin(Stdio::from(child_stdin));
            Some(Input::new(writer, bytes.clone())?)
        }
        _ => {
            cmd.stdin(Stdio::null());
            None
        }
    };

    let pid = Pid::from_raw(cmd.spawn()?.id() as i32)
        .ok_or_else(|| io::Error::other("child has no process ID"))?;
    let process = Process {
        group: Arc::new(Group::new(pid)),
        _stdin: stdin,
    };
    if let Err(error) = Process::watch_exit(&process, exit) {
        // A registration failure is still a spawn failure. Signal and observe exit
        // before the last Group reference reaps the leader.
        let _ = process.kill();
        #[cfg(not(target_vendor = "apple"))]
        let _ = status(&WaitId::Pid(pid), WaitIdOptions::empty());
        return Err(error);
    }
    Ok((process, stdout, stderr))
}

#[cfg(not(target_vendor = "apple"))]
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?)
}

#[cfg(target_vendor = "apple")]
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = std::io::pipe()?;
    Ok((read.into(), write.into()))
}

fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
    Ok(fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)?)
}

#[derive(Debug)]
pub(super) struct Reader(Ready<OwnedFd>);

impl Reader {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        nonblocking(&fd)?;
        Ok(Self(Ready::new(fd, Interest::Read, Qos::Default)?))
    }

    pub(super) fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        loop {
            let fd = self.0.get();
            let available = (ioctl_fionread(fd)? as usize).clamp(1, CHUNK);
            let mut bytes = Vec::with_capacity(available);
            match read(fd, &mut bytes.spare_capacity_mut()[..available]) {
                Ok(([], _)) => return Poll::Ready(Ok(None)),
                Ok((read, _)) => {
                    let len = read.len();
                    // SAFETY: rustix initialized exactly this prefix.
                    unsafe { bytes.set_len(len) };
                    return Poll::Ready(Ok(Some(bytes.into())));
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => ready!(self.0.poll_ready(cx))?,
                Err(error) => return Poll::Ready(Err(error.into())),
            }
        }
    }
}

#[derive(Debug)]
struct Input {
    writer: Arc<Mutex<Option<Writer>>>,
}

#[derive(Debug)]
struct Writer {
    wait: Wait<OwnedFd>,
    bytes: Bytes,
}

impl Input {
    fn new(fd: OwnedFd, bytes: Bytes) -> io::Result<Self> {
        nonblocking(&fd)?;
        let writer = Arc::new(Mutex::new(None::<Writer>));
        let on_write = Arc::downgrade(&writer);
        let wait = Wait::new(fd, Interest::Write, Qos::Default, move || {
            if let Some(writer) = on_write.upgrade() {
                let mut slot = lock(&writer);
                if slot.as_mut().is_some_and(Writer::advance) {
                    let closed = slot.take();
                    drop(slot);
                    drop(closed);
                }
            }
        })?;
        {
            let mut slot = lock(&writer);
            wait.arm()?;
            *slot = Some(Writer { wait, bytes });
        }
        Ok(Self { writer })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let closed = lock(&self.writer).take();
        drop(closed);
    }
}

impl Writer {
    // Stop after one successful write to give output and exit readiness a turn.
    fn advance(&mut self) -> bool {
        loop {
            match write(self.wait.get(), &self.bytes[..self.bytes.len().min(CHUNK)]) {
                Ok(0) => return true,
                Ok(written) => {
                    use bytes::Buf as _;
                    self.bytes.advance(written);
                    break;
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Err(_) => return true,
            }
        }
        self.bytes.is_empty() || self.wait.arm().is_err()
    }
}
