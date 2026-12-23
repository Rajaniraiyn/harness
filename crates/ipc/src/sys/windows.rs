//! Unix sockets, which Windows has too: files in the user's own folder, and
//! so for this user alone by the access list they inherit.

use std::io::{self, ErrorKind};
use std::os::windows::io::{
    AsRawSocket as _, FromRawHandle as _, FromRawSocket as _, IntoRawSocket as _, OwnedHandle,
    OwnedSocket, RawSocket,
};
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Once;
use std::task::{Context, Poll};

use rt::{Interest, Registration};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_UNIX, FIONBIO, INVALID_SOCKET, SOCK_STREAM, SOCKADDR_UN, SOCKET, WSA_FLAG_NO_HANDLE_INHERIT,
    WSA_FLAG_OVERLAPPED, WSADATA, WSASocketW, WSAStartup, accept, bind as bind_to,
    connect as connect_to, ioctlsocket, listen, recv, send,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
};

use super::PIECE;

/// Somebody listens here.
pub(crate) type Bound = OwnedSocket;

/// The result of a call that says 0 when it worked.
fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        // (`WSAGetLastError` is the same.)
        Err(io::Error::last_os_error())
    }
}

/// A new socket, which no process inherits, and `path` as its address.
fn socket(path: &Path) -> io::Result<(OwnedSocket, SOCKADDR_UN)> {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let mut data = WSADATA::default();
        // SAFETY: `data` is written to. (Should it fail, so does the next call.)
        let _ = unsafe { WSAStartup(0x0202, &raw mut data) };
    });
    let mut address = SOCKADDR_UN {
        sun_family: AF_UNIX,
        ..SOCKADDR_UN::default()
    };
    let name = path.to_str().ok_or(ErrorKind::InvalidInput)?.as_bytes();
    // (One zero has to remain.)
    if name.len() >= address.sun_path.len() || name.contains(&0) {
        return Err(ErrorKind::InvalidFilename.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(name) {
        *to = from.cast_signed();
    }
    let flags = WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT;
    // SAFETY: no protocol is asked for.
    let socket = unsafe {
        WSASocketW(
            i32::from(AF_UNIX),
            SOCK_STREAM,
            0,
            std::ptr::null(),
            0,
            flags,
        )
    };
    Ok((own(socket)?, address))
}

/// What a call returned that makes sockets.
fn own(socket: SOCKET) -> io::Result<OwnedSocket> {
    if socket == INVALID_SOCKET {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just made, and nobody else's.
    Ok(unsafe { OwnedSocket::from_raw_socket(socket as RawSocket) })
}

fn raw(socket: &OwnedSocket) -> SOCKET {
    socket.as_raw_socket() as SOCKET
}

fn never_wait(socket: &OwnedSocket) -> io::Result<()> {
    let mut yes = 1;
    // SAFETY: the socket is open; `yes` is read.
    check(unsafe { ioctlsocket(raw(socket), FIONBIO, &raw mut yes) })
}

/// Whether new processes get `handle`.
fn inherit_handle(handle: HANDLE, yes: bool) {
    let flag = if yes { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: fails for what is not an open handle, and changes nothing then.
    let _ = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flag) };
}

const ADDRESS: i32 = size_of::<SOCKADDR_UN>() as i32;

pub(crate) fn bind(path: &Path) -> io::Result<Bound> {
    const WAITING: i32 = 128;
    let (socket, address) = socket(path)?;
    // SAFETY: the socket is open, the address of that size.
    check(unsafe { bind_to(raw(&socket), (&raw const address).cast(), ADDRESS) })?;
    // SAFETY: the socket is open.
    check(unsafe { listen(raw(&socket), WAITING) })?;
    Ok(socket)
}

/// Make `dir`. (It is in the user's folder, whose access list has nobody
/// else but the system on it, and all in it inherits that.)
pub(crate) fn private(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Start `program` on its own, with `listener` as its input.
pub(crate) fn start(program: &Path, listener: Bound, argument: &str) -> io::Result<()> {
    // std gives a new process all that may be inherited, also what whoever
    // started us had us inherit (`2> file`): the hub would hold it.
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only asks.
        inherit_handle(unsafe { GetStdHandle(id) }, false);
    }
    // SAFETY: a socket is a handle, and this one nobody else's from here on.
    let listener = unsafe { OwnedHandle::from_raw_handle(listener.into_raw_socket() as HANDLE) };
    let mut command = Command::new(program);
    command
        .arg(argument)
        .stdin(listener)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Without a console it outlives the window. Whoever ends all that the
    // terminal started (a job) does not mean it either, if they let it go.
    let alone = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    let started = command
        .creation_flags(alone | CREATE_BREAKAWAY_FROM_JOB)
        .spawn();
    match started {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED.cast_signed()) => {
            command.creation_flags(alone).spawn().map(drop)
        }
        r => r.map(drop),
    }
}

/// Take the socket this was started with.
pub(crate) fn inherit() -> io::Result<Bound> {
    // SAFETY: only asks.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(ErrorKind::InvalidInput.into());
    }
    // The tools do not get it.
    inherit_handle(handle, false);
    // SAFETY: no input at all is what a process without one has.
    let _ = unsafe { SetStdHandle(STD_INPUT_HANDLE, std::ptr::null_mut()) };
    // SAFETY: it was made for this process, and nothing else knows of it now.
    Ok(unsafe { OwnedSocket::from_raw_socket(handle as RawSocket) })
}

/// A connection.
#[derive(Debug)]
pub(crate) struct Stream(Registration);

impl Stream {
    pub(crate) fn connect(path: &Path) -> io::Result<Self> {
        // (Without the file, what the call says varies.)
        std::fs::symlink_metadata(path)?;
        let (socket, address) = socket(path)?;
        // SAFETY: the socket is open, the address of that size.
        check(unsafe { connect_to(raw(&socket), (&raw const address).cast(), ADDRESS) })?;
        Self::new(socket)
    }

    fn new(socket: OwnedSocket) -> io::Result<Self> {
        never_wait(&socket)?;
        Registration::new(socket, Interest::READ_WRITE).map(Self)
    }

    fn raw(&self) -> SOCKET {
        self.0.as_raw_socket() as SOCKET
    }

    #[cfg(test)]
    pub(crate) fn is_inherited(&self) -> bool {
        let mut flags = 0;
        // SAFETY: the socket is open, `flags` written to.
        let known = unsafe {
            windows_sys::Win32::Foundation::GetHandleInformation(
                self.raw() as HANDLE,
                &raw mut flags,
            )
        };
        assert!(known != 0);
        flags & HANDLE_FLAG_INHERIT != 0
    }
}

/// How many bytes `recv` or `send` moved.
fn moved(n: i32) -> io::Result<usize> {
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

fn length(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

impl os::Conn for Stream {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut Vec<u8>) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::READABLE, || {
            buf.reserve(PIECE);
            let room = buf.spare_capacity_mut();
            let (to, len) = (room.as_mut_ptr().cast(), length(room.len()));
            // SAFETY: the socket is open, and `len` bytes may be written.
            let n = moved(unsafe { recv(self.raw(), to, len, 0) })?;
            // SAFETY: so many were.
            unsafe { buf.set_len(buf.len() + n) };
            Ok(n)
        })
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        self.0.poll_io(cx, Interest::WRITABLE, || {
            // SAFETY: the socket is open, and the bytes are there.
            moved(unsafe { send(self.raw(), bytes.as_ptr().cast(), length(bytes.len()), 0) })
        })
    }
}

/// Where connections come in.
#[derive(Debug)]
pub(crate) struct Door(Registration);

impl Door {
    pub(crate) fn new(listener: Bound) -> io::Result<Self> {
        never_wait(&listener)?;
        Registration::new(listener, Interest::READABLE).map(Self)
    }

    fn next(&self) -> io::Result<OwnedSocket> {
        loop {
            let (nobody, nothing) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: the socket is open; who it is is not asked.
            match own(unsafe { accept(self.0.as_raw_socket() as SOCKET, nobody, nothing) }) {
                // It gave up while it waited.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                    ) => {}
                Ok(socket) => {
                    inherit_handle(raw(&socket) as HANDLE, false);
                    return Ok(socket);
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) fn accept(&self) -> io::Result<Stream> {
        self.next().and_then(Stream::new)
    }

    pub(crate) fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<Stream>> {
        self.0
            .poll_io(cx, Interest::READABLE, || self.next())
            .map(|socket| Stream::new(socket?))
    }
}
