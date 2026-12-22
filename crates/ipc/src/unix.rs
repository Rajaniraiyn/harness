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
use rustix::io::FdFlags;

/// Room made for each read.
const PIECE: usize = 8 << 10;

/// The files of a hub.
struct Place {
    socket: PathBuf,
    lock: PathBuf,
}

impl Place {
    fn of(socket: PathBuf) -> Self {
        let lock = socket.with_extension("lock");
        Self { socket, lock }
    }

    /// Hold the lock, until the file is dropped.
    fn lock(&self, how: FlockOperation) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true).mode(0o600);
        let file = options.open(&self.lock)?;
        while let Err(e) = flock(&file, how) {
            if e != rustix::io::Errno::INTR {
                return Err(e.into());
            }
        }
        Ok(file)
    }

    fn connect(&self) -> io::Result<Option<UnixStream>> {
        match UnixStream::connect(&self.socket) {
            Ok(stream) => Ok(Some(stream)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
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
    let place = Place::of(dir.join(format!("hub-{version}.sock")));
    {
        let _lock = place.lock(FlockOperation::LockShared)?;
        if let Some(stream) = place.connect()? {
            return Ok(Box::new(Stream::new(stream)?));
        }
    }
    let _lock = place.lock(FlockOperation::LockExclusive)?;
    // Somebody may have been faster.
    let stream = if let Some(stream) = place.connect()? {
        stream
    } else {
        // What a hub that crashed left behind.
        match std::fs::remove_file(&place.socket) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        start(UnixListener::bind(&place.socket)?)?;
        UnixStream::connect(&place.socket)?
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
        .arg0("harness")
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
    let place = Place::of(path.to_path_buf());
    // Its copy; the tools' input is not to be a socket either.
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    // (It fails for one who leads a session already.)
    let _ = rustix::process::setsid();
    std::env::set_current_dir("/")?;
    // Lists of processes would call it `exe`, after the link it came from.
    #[cfg(target_os = "linux")]
    let _ = rustix::thread::set_name(c"harness");
    Ok(Box::new(Socket::new(listener, place)?))
}

/// A connection.
struct Stream(Registration);

impl Stream {
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Registration::new(OwnedFd::from(stream), Interest::READ_WRITE).map(Self)
    }
}

fn again<T>(mut call: impl FnMut() -> rustix::io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(rustix::io::Errno::INTR) => {}
            r => return r.map_err(Into::into),
        }
    }
}

impl Conn for Stream {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::READABLE, || {
            buf.reserve(PIECE);
            again(|| rustix::io::read(self.0.as_fd(), rustix::buffer::spare_capacity(buf)))
        })
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::WRITABLE, || {
            again(|| rustix::io::write(self.0.as_fd(), bytes))
        })
    }
}

/// Where the hub listens.
struct Socket {
    listener: Option<Registration>,
    place: Place,
}

impl Socket {
    fn new(listener: UnixListener, place: Place) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let listener = Registration::new(OwnedFd::from(listener), Interest::READABLE)?;
        Ok(Self {
            listener: Some(listener),
            place,
        })
    }
}

fn accept(listener: &Registration) -> io::Result<UnixStream> {
    loop {
        match rustix::net::accept(listener) {
            // It gave up while it waited.
            Err(rustix::io::Errno::INTR | rustix::io::Errno::CONNABORTED) => {}
            r => return Ok(UnixStream::from(r?)),
        }
    }
}

impl Listener for Socket {
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn Conn>>> {
        let Some(listener) = &self.listener else {
            return Poll::Pending;
        };
        listener
            .poll_io(cx, Interest::READABLE, || accept(listener))
            .map(|stream| Ok(Box::new(Stream::new(stream?)?) as Box<dyn Conn>))
    }

    fn close(&mut self) -> Option<Box<dyn Conn>> {
        // Without the lock, the socket goes all the same.
        let _lock = self.place.lock(FlockOperation::LockExclusive);
        let listener = self.listener.as_ref()?;
        if let Ok(stream) = accept(listener).and_then(Stream::new) {
            return Some(Box::new(stream));
        }
        let _ = std::fs::remove_file(&self.place.socket);
        self.listener = None;
        None
    }
}

#[cfg(test)]
mod tests;
