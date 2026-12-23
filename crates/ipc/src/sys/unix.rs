//! Unix sockets.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::task::{Context, Poll};

use rt::{Interest, Registration};
use rustix::io::{FdFlags, retry_on_intr};

use super::{NAME, PIECE};

/// Somebody listens here, once told to.
pub(crate) type Bound = UnixListener;

pub(crate) fn bind(path: &Path) -> io::Result<Bound> {
    UnixListener::bind(path)
}

/// Make `dir`, or make sure that it is ours alone: keys go through here.
pub(crate) fn private(dir: &Path) -> io::Result<()> {
    let mut maker = std::fs::DirBuilder::new();
    maker.recursive(true).mode(0o700).create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    let ours = meta.uid() == rustix::process::geteuid().as_raw();
    let open = meta.mode() & 0o077;
    if meta.is_dir() && ours && open == 0 {
        Ok(())
    } else {
        let why = format!("{} is open to others", dir.display());
        Err(io::Error::new(ErrorKind::PermissionDenied, why))
    }
}

/// Start `program` on its own, with `listener` as its input.
pub(crate) fn start(program: &Path, listener: Bound, argument: &str) -> io::Result<()> {
    keep_files()?;
    Command::new(program)
        .arg0(NAME)
        .arg(argument)
        .stdin(OwnedFd::from(listener))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

/// Have no new process inherit what whoever started us left open (`3>&1` in
/// a pipeline): the hub would hold it long after we are gone. Input, output
/// and errors are given to each process anyway.
pub(crate) fn keep_files() -> io::Result<()> {
    for entry in std::fs::read_dir("/dev/fd")? {
        let name = entry?.file_name();
        let Some(fd) = name.to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if fd > 2 {
            // SAFETY: only this one call uses it. It was open just now, and
            // if it no longer is, the call fails and nothing is changed.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let _ = rustix::io::fcntl_setfd(fd, FdFlags::CLOEXEC);
        }
    }
    Ok(())
}

/// Take the socket this was started with, and leave the terminal.
pub(crate) fn inherit() -> io::Result<Bound> {
    let listener = UnixListener::from(rustix::stdio::stdin().try_clone_to_owned()?);
    // (Fails for anything else.)
    listener.local_addr()?;
    // Its copy; the tools' input is not to be a socket either.
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    // (It fails for one who leads a session already.)
    let _ = rustix::process::setsid();
    // It would be `exe`, after the link it came from.
    #[cfg(target_os = "linux")]
    let _ = rustix::thread::set_name(&std::ffi::CString::new(NAME)?);
    Ok(listener)
}

/// A connection.
#[derive(Debug)]
pub(crate) struct Stream(Registration);

impl Stream {
    pub(crate) fn connect(path: &Path) -> io::Result<Self> {
        Self::new(UnixStream::connect(path)?)
    }

    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Registration::new(OwnedFd::from(stream), Interest::READ_WRITE).map(Self)
    }

    #[cfg(test)]
    pub(crate) fn is_inherited(&self) -> bool {
        let flags = rustix::io::fcntl_getfd(self.0.as_fd()).unwrap();
        !flags.contains(FdFlags::CLOEXEC)
    }
}

impl os::Conn for Stream {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::READABLE, || {
            buf.reserve(PIECE);
            let read = || rustix::io::read(self.0.as_fd(), rustix::buffer::spare_capacity(buf));
            retry_on_intr(read).map_err(Into::into)
        })
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::WRITABLE, || {
            retry_on_intr(|| rustix::io::write(self.0.as_fd(), bytes)).map_err(Into::into)
        })
    }
}

/// Where connections come in.
#[derive(Debug)]
pub(crate) struct Door {
    listener: UnixListener,
    /// Says when somebody is there.
    ready: Registration,
}

impl Door {
    pub(crate) fn new(listener: Bound) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let twin = OwnedFd::from(listener.try_clone()?);
        let ready = Registration::new(twin, Interest::READABLE)?;
        Ok(Self { listener, ready })
    }

    /// The next connection. (std's, which no tool the hub starts inherits.)
    fn next(&self) -> io::Result<UnixStream> {
        loop {
            match self.listener.accept() {
                // It gave up while it waited.
                Err(e) if e.kind() == ErrorKind::ConnectionAborted => {}
                r => return r.map(|(stream, _)| stream),
            }
        }
    }

    pub(crate) fn accept(&self) -> io::Result<Stream> {
        self.next().and_then(Stream::new)
    }

    pub(crate) fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<Stream>> {
        self.ready
            .poll_io(cx, Interest::READABLE, || self.next())
            .map(|stream| Stream::new(stream?))
    }
}
