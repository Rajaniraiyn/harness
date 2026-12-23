//! Unix sockets.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::task::{Context, Poll};

use os::{Conn, Listener};
use rt::{Interest, Registration};
use rustix::fs::{FlockOperation, flock};
use rustix::io::{FdFlags, retry_on_intr};

/// What the hub is called in lists of processes. Not `harness`: whoever ends
/// the programs of that name (an agent that works on this one, say) does not
/// mean the hub, and every session in it.
const NAME: &str = "agent-hub";

/// Room made for each read.
const PIECE: usize = 8 << 10;

/// Hold the lock of the hub at `socket`, until the file is dropped.
fn lock(socket: &Path, how: FlockOperation) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true).mode(0o600);
    let file = options.open(socket.with_extension("lock"))?;
    retry_on_intr(|| flock(&file, how))?;
    Ok(file)
}

/// Connect, if somebody listens.
fn find(socket: &Path) -> io::Result<Option<UnixStream>> {
    match UnixStream::connect(socket) {
        Ok(stream) => Ok(Some(stream)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Make `dir`, or make sure that it is ours alone: keys go through here.
fn private(dir: &Path) -> io::Result<()> {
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

/// Connect to the hub in `dir` that speaks `version`; start this program
/// with `argument` to be one if there is none.
///
/// # Errors
/// `dir` cannot be used or is not private, or the program does not start.
pub fn connect(dir: &Path, version: u64, argument: &str) -> io::Result<Box<dyn Conn>> {
    connect_or(dir, version, |listener| start(listener, argument))
}

fn connect_or(
    dir: &Path,
    version: u64,
    start: impl FnOnce(UnixListener) -> io::Result<()>,
) -> io::Result<Box<dyn Conn>> {
    private(dir)?;
    let socket = dir.join(format!("hub-{version}.sock"));
    {
        let _lock = lock(&socket, FlockOperation::LockShared)?;
        if let Some(stream) = find(&socket)? {
            return Ok(Box::new(Stream::new(stream)?));
        }
    }
    let _lock = lock(&socket, FlockOperation::LockExclusive)?;
    // Somebody may have been faster.
    let stream = if let Some(stream) = find(&socket)? {
        stream
    } else {
        // What a hub that crashed left behind.
        match std::fs::remove_file(&socket) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        start(UnixListener::bind(&socket)?)?;
        UnixStream::connect(&socket)?
    };
    Ok(Box::new(Stream::new(stream)?))
}

/// Start this program once more, on its own, with `listener` as its input.
fn start(listener: UnixListener, argument: &str) -> io::Result<()> {
    // It is there even when an update has replaced the file.
    #[cfg(target_os = "linux")]
    let program = "/proc/self/exe";
    #[cfg(not(target_os = "linux"))]
    let program = std::env::current_exe()?;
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
fn keep_files() -> io::Result<()> {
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

/// Become the hub: leave the terminal and the directory this was started
/// from, and take the socket it was given.
///
/// # Errors
/// There is no such socket.
pub fn inherit() -> io::Result<Box<dyn Listener>> {
    let listener = UnixListener::from(rustix::stdio::stdin().try_clone_to_owned()?);
    let address = listener.local_addr()?;
    let Some(path) = address.as_pathname() else {
        return Err(ErrorKind::InvalidInput.into());
    };
    let path = path.to_path_buf();
    // Its copy; the tools' input is not to be a socket either.
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    // (It fails for one who leads a session already.)
    let _ = rustix::process::setsid();
    std::env::set_current_dir("/")?;
    // It would be `exe`, after the link it came from. (macOS has the file's
    // name for it, whatever we say.)
    #[cfg(target_os = "linux")]
    let _ = rustix::thread::set_name(&std::ffi::CString::new(NAME)?);
    Ok(Box::new(Socket::new(listener, path)?))
}

/// A connection.
struct Stream(Registration);

impl Stream {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Registration::new(OwnedFd::from(stream), Interest::READ_WRITE).map(Self)
    }
}

impl Conn for Stream {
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

/// Where the hub listens.
struct Socket {
    listener: UnixListener,
    /// Says when somebody is there.
    ready: Registration,
    path: PathBuf,
}

impl Socket {
    fn new(listener: UnixListener, path: PathBuf) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let twin = OwnedFd::from(listener.try_clone()?);
        let ready = Registration::new(twin, Interest::READABLE)?;
        Ok(Self {
            listener,
            ready,
            path,
        })
    }

    /// The next connection. (std's, which no tool the hub starts inherits.)
    fn accept(&self) -> io::Result<UnixStream> {
        loop {
            match self.listener.accept() {
                // It gave up while it waited.
                Err(e) if e.kind() == ErrorKind::ConnectionAborted => {}
                r => return r.map(|(stream, _)| stream),
            }
        }
    }
}

impl Listener for Socket {
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn Conn>>> {
        self.ready
            .poll_io(cx, Interest::READABLE, || self.accept())
            .map(|stream| Ok(Box::new(Stream::new(stream?)?) as Box<dyn Conn>))
    }

    fn close(&mut self) -> Option<Box<dyn Conn>> {
        // Without the lock, the socket goes all the same.
        let _lock = lock(&self.path, FlockOperation::LockExclusive);
        if let Ok(stream) = self.accept().and_then(Stream::new) {
            return Some(Box::new(stream));
        }
        let _ = std::fs::remove_file(&self.path);
        None
    }
}

#[cfg(test)]
mod tests;
