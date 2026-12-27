//! The OS's own way to a hub in another process: a socket in a file only this
//! user can reach, and starting the hub, which is this very program again.
//!
//! Whoever needs a hub and finds none makes the socket, listens on it and
//! hands it to a new process: its own connection waits there from the
//! start, so nothing is polled or tried again. A lock file settles who does
//! that, and lets a hub that leaves be sure that nobody is on their way:
//! connecting holds the lock shared, starting and closing hold it alone.
//!
//! All of that is the same everywhere; `sys` has the calls. (Windows has had
//! such sockets since 2018, but `rt` waits for them only from Windows 11 on:
//! before that [`connect`] fails, and a front end runs a hub of its own.)

#[cfg(windows)]
pub mod process;
#[cfg_attr(unix, path = "sys/unix.rs")]
#[cfg_attr(windows, path = "sys/windows.rs")]
mod sys;

#[cfg(unix)]
pub use sys::keep_files;

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::task::{Context, Poll};

use os::{Conn, Listener};

/// What the hub is called in lists of processes. Not `harness`: whoever ends
/// the programs of that name (an agent that works on this one, say) does not
/// mean the hub, and every session in it.
const NAME: &str = "agent-hub";

/// Room made for each read.
const PIECE: usize = 8 << 10;

/// Where the socket is, private to the user.
///
/// | OS | directory |
/// |----|-----------|
/// | macOS, Windows | `run` in the state directory: the system tidies temporary ones up, and shells replace them |
/// | other Unix | `$XDG_RUNTIME_DIR/harness`, else as above |
pub fn directory(state: Option<&Path>) -> Option<PathBuf> {
    #[cfg(all(unix, not(target_vendor = "apple")))]
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && dir.is_absolute()
    {
        return Some(dir.join("harness"));
    }
    state.map(|dir| dir.join("run"))
}

fn socket(dir: &Path, version: u64) -> PathBuf {
    dir.join(format!("hub-{version}.sock"))
}

/// Open the lock of the hub at `socket`: it is held until the file is dropped.
fn lock(socket: &Path, how: impl Fn(&File) -> io::Result<()>) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(socket.with_extension("lock"))?;
    loop {
        match how(&file) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            r => return r.map(|()| file),
        }
    }
}

/// Connect, if somebody listens.
fn find(socket: &Path) -> io::Result<Option<sys::Stream>> {
    match sys::Stream::connect(socket) {
        Ok(stream) => Ok(Some(stream)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Connect to the hub in `dir` that speaks `version`; start this program
/// with `argument` to be one if there is none.
///
/// # Errors
/// `dir` cannot be used or is not private, or the program does not start.
pub fn connect(dir: &Path, version: u64, argument: &str) -> io::Result<Box<dyn Conn>> {
    connect_or(dir, version, |listener| {
        sys::start(&program(dir)?, listener, argument)
    })
}

fn connect_or(
    dir: &Path,
    version: u64,
    start: impl FnOnce(sys::Bound) -> io::Result<()>,
) -> io::Result<Box<dyn Conn>> {
    sys::private(dir)?;
    let socket = socket(dir, version);
    {
        let _lock = lock(&socket, File::lock_shared)?;
        if let Some(stream) = find(&socket)? {
            return Ok(Box::new(stream));
        }
    }
    let _lock = lock(&socket, File::lock)?;
    // Somebody may have been faster.
    let stream = if let Some(stream) = find(&socket)? {
        stream
    } else {
        // What a hub that crashed left behind.
        match std::fs::remove_file(&socket) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        start(sys::bind(&socket)?)?;
        sys::Stream::connect(&socket)?
    };
    Ok(Box::new(stream))
}

/// This program, to be started as the hub.
#[cfg(target_os = "linux")]
#[expect(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
fn program(_: &Path) -> io::Result<PathBuf> {
    // It is there even when an update has replaced the file, and the hub
    // names itself.
    Ok("/proc/self/exe".into())
}

/// This program, to be started as the hub: under a second name in `dir`,
/// as a process is called what its file is. Where that cannot be (another
/// disk, or a hub that is still leaving) it goes by its own.
#[cfg(not(target_os = "linux"))]
fn program(dir: &Path) -> io::Result<PathBuf> {
    second_name(&std::env::current_exe()?.canonicalize()?, dir)
}

#[cfg(any(test, not(target_os = "linux")))]
#[expect(clippy::unnecessary_wraps, reason = "as its caller")]
fn second_name(program: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = dir
        .join(NAME)
        .with_extension(std::env::consts::EXE_EXTENSION);
    // (There may be one, of the program before an update.)
    let _ = std::fs::remove_file(&name);
    let linked = std::fs::hard_link(program, &name);
    Ok(linked.map_or_else(|_| program.to_path_buf(), |()| name))
}

/// Become the hub in `dir` that speaks `version`: leave the terminal and the
/// directory this was started from, and take the socket it was given.
///
/// # Errors
/// There is no such socket.
pub fn inherit(dir: &Path, version: u64) -> io::Result<Box<dyn Listener>> {
    let hub = Hub::new(sys::inherit()?, socket(dir, version))?;
    // The top of the disk: no directory is kept from being removed.
    std::env::set_current_dir(dir.ancestors().last().unwrap_or(dir))?;
    Ok(Box::new(hub))
}

/// Where the hub listens.
struct Hub {
    door: sys::Door,
    path: PathBuf,
}

impl Hub {
    fn new(listener: sys::Bound, path: PathBuf) -> io::Result<Self> {
        let door = sys::Door::new(listener)?;
        Ok(Self { door, path })
    }
}

impl Listener for Hub {
    fn poll_accept(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn Conn>>> {
        self.door
            .poll_accept(cx)
            .map(|stream| Ok(Box::new(stream?) as Box<dyn Conn>))
    }

    fn close(&mut self) -> Option<Box<dyn Conn>> {
        // Without the lock, the socket goes all the same.
        let _lock = lock(&self.path, File::lock);
        if let Ok(stream) = self.door.accept() {
            return Some(Box::new(stream));
        }
        let _ = std::fs::remove_file(&self.path);
        None
    }
}

#[cfg(test)]
mod tests;
