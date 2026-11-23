//! `rt::iocp::Io` on overlapped named pipes: completions, the drop fence, and a drop inside
//! the Io's own completion callback.
#![cfg(windows)]

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
    },
    time::{Duration, Instant},
};

use rt::{
    Qos,
    iocp::{Completion, Io},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
        INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile},
    System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT},
};

const WAIT: Duration = Duration::from_secs(10);

static NEXT: AtomicU32 = AtomicU32::new(0);

/// One operation's state: a buffer, and a token whose strong count shows the state is gone.
#[derive(Debug)]
struct Buf {
    bytes: [u8; 64],
    _token: Arc<()>,
}

impl Buf {
    fn new(token: &Arc<()>) -> Self {
        Buf {
            bytes: [0; 64],
            _token: Arc::clone(token),
        }
    }
}

type Pipe = Io<File, Buf>;

/// A connected pipe: `(client, server)`. The client is overlapped (what `Io` binds); the
/// server is an ordinary synchronous file the test reads and writes directly.
fn pipe() -> (File, File) {
    let name = format!(
        "\\\\.\\pipe\\rt-io-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name; default security; no overlapped flag on the server.
    let server = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_WAIT,
            1,
            4096,
            4096,
            0,
            ptr::null(),
        )
    };
    assert_ne!(server, INVALID_HANDLE_VALUE, "CreateNamedPipeW");
    // SAFETY: a fresh handle we own.
    let server = File::from(unsafe { OwnedHandle::from_raw_handle(server) });
    let client = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .open(&name)
        .expect("open the client end");
    // SAFETY: a blocking connect on a synchronous handle; the client is already there, so
    // it returns FALSE with ERROR_PIPE_CONNECTED, which is a connected pipe.
    unsafe { ConnectNamedPipe(server.as_raw_handle(), ptr::null_mut()) };
    (client, server)
}

/// `Ok` when an overlapped call is pending or done, the OS error otherwise.
fn started(result: i32) -> io::Result<()> {
    let error = io::Error::last_os_error();
    if result != 0 || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
        Ok(())
    } else {
        Err(error)
    }
}

fn read(io: &Pipe, state: Buf) -> io::Result<()> {
    let handle = io.get().as_raw_handle();
    let start = |overlapped, state: &mut Buf| {
        let len = state.bytes.len() as u32;
        // SAFETY: one `ReadFile` on the Io's handle with its OVERLAPPED, into `state`.
        started(unsafe {
            ReadFile(
                handle,
                state.bytes.as_mut_ptr().cast(),
                len,
                ptr::null_mut(),
                overlapped,
            )
        })
    };
    // SAFETY: `start` issues exactly one overlapped call, into `state` only.
    unsafe { io.submit(state, start) }
}

fn write(io: &Pipe, state: Buf, len: u32) -> io::Result<()> {
    let handle = io.get().as_raw_handle();
    let start = |overlapped, state: &mut Buf| {
        // SAFETY: one `WriteFile` on the Io's handle with its OVERLAPPED, from `state`.
        started(unsafe {
            WriteFile(
                handle,
                state.bytes.as_ptr().cast(),
                len,
                ptr::null_mut(),
                overlapped,
            )
        })
    };
    // SAFETY: `start` issues exactly one overlapped call, from `state` only.
    unsafe { io.submit(state, start) }
}

fn pipe_io(client: File, done: mpsc::Sender<Completion<Buf>>) -> Pipe {
    Io::new(client, Qos::Default, move |completion| {
        let _ = done.send(completion);
    })
    .expect("bind the client to the pool")
}

fn code(result: &io::Result<usize>) -> Option<i32> {
    result.as_ref().err().and_then(io::Error::raw_os_error)
}

#[test]
fn a_read_and_a_write_complete_once_each() {
    let token = Arc::new(());
    let (client, mut server) = pipe();
    let (done, completions) = mpsc::channel();
    let io = pipe_io(client, done);

    read(&io, Buf::new(&token)).expect("start the read");
    server.write_all(b"hello").expect("server write");
    let read_done = completions.recv_timeout(WAIT).expect("read completion");
    assert_eq!(read_done.result.expect("bytes"), 5, "bytes read");
    assert_eq!(
        &read_done.state.bytes[..5],
        b"hello",
        "the state comes back filled"
    );

    let mut sent = Buf::new(&token);
    sent.bytes[..3].copy_from_slice(b"abc");
    write(&io, sent, 3).expect("start the write");
    let write_done = completions.recv_timeout(WAIT).expect("write completion");
    assert_eq!(write_done.result.expect("bytes"), 3, "bytes written");
    let mut got = [0; 3];
    server.read_exact(&mut got).expect("server read");
    assert_eq!(&got, b"abc", "the server sees the write");

    assert_eq!(
        completions.try_recv().err(),
        Some(TryRecvError::Empty),
        "exactly one completion per operation"
    );
}

#[test]
fn dropping_aborts_a_pending_read_and_returns_its_state() {
    let token = Arc::new(());
    let (client, _server) = pipe();
    let (done, completions) = mpsc::channel();
    let io = pipe_io(client, done);
    read(&io, Buf::new(&token)).expect("start the read");
    assert_eq!(Arc::strong_count(&token), 2, "the OS owns the state");

    drop(io);

    // The fence returned only after the callback ran: the completion is already queued.
    let aborted = completions
        .try_recv()
        .expect("the aborted completion arrived before drop returned");
    assert_eq!(
        code(&aborted.result),
        Some(ERROR_OPERATION_ABORTED as i32),
        "aborted"
    );
    drop(aborted);
    assert_eq!(Arc::strong_count(&token), 1, "nothing leaked");
    // The callback (and its sender) is freed: nothing can run after the drop.
    assert_eq!(
        completions.recv_timeout(Duration::from_millis(50)).err(),
        Some(RecvTimeoutError::Disconnected),
        "no callback outlives the drop"
    );
}

#[test]
fn a_synchronous_failure_returns_the_error_and_drops_the_state() {
    let token = Arc::new(());
    let (client, _server) = pipe();
    let (done, completions) = mpsc::channel();
    let io = pipe_io(client, done);

    let refused = |_, _: &mut Buf| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    // SAFETY: `start` issues no call at all, so nothing points into `state`.
    let failed = unsafe { io.submit(Buf::new(&token), refused) };
    assert_eq!(
        failed.expect_err("start failed").kind(),
        io::ErrorKind::PermissionDenied,
        "the start error comes back"
    );
    assert_eq!(Arc::strong_count(&token), 1, "the state was dropped");

    // `CancelThreadpoolIo` balanced the count: this drop must not wait for a completion.
    drop(io);
    assert_eq!(
        completions.try_recv().err(),
        Some(TryRecvError::Disconnected),
        "no completion for an operation that never started"
    );
}

#[test]
fn a_write_to_a_closed_peer_reports_the_os_error() {
    let token = Arc::new(());
    let (client, server) = pipe();
    let (done, completions) = mpsc::channel();
    let io = pipe_io(client, done);
    drop(server);

    let broken = [ERROR_NO_DATA as i32, ERROR_BROKEN_PIPE as i32];
    // The call may fail at once or complete with the error: both are the same error.
    match write(&io, Buf::new(&token), 1) {
        Ok(()) => {
            let finished = completions.recv_timeout(WAIT).expect("completion");
            let code = code(&finished.result).expect("an error");
            assert!(broken.contains(&code), "{finished:?}");
        }
        Err(error) => {
            let code = error.raw_os_error().expect("an OS error");
            assert!(broken.contains(&code), "{error:?}");
        }
    }
}

/// An Io dropped inside its own completion callback (a waker dropping the last reference to
/// its task does this) neither deadlocks nor frees under the running callback: the fence
/// and the close run on a pool work item, and the handle closes.
#[test]
fn drop_inside_own_callback() {
    let token = Arc::new(());
    let (client, mut server) = pipe();
    let slot: Arc<Mutex<Option<Pipe>>> = Arc::new(Mutex::new(None));
    let (done, finished) = mpsc::channel();
    let inner = Arc::clone(&slot);
    let io = Io::new(client, Qos::Default, move |completion: Completion<Buf>| {
        let own = inner.lock().expect("slot").take();
        drop(own);
        let _ = done.send(completion.result.map_err(|e| e.kind()));
    })
    .expect("bind");
    read(&io, Buf::new(&token)).expect("start the read");
    *slot.lock().expect("slot") = Some(io);

    server.write_all(b"x").expect("server write");
    let result = finished.recv_timeout(WAIT).expect("the callback finished");
    assert_eq!(result.expect("one byte"), 1, "the read completed normally");
    assert!(
        slot.lock().expect("slot").is_none(),
        "dropped inside its callback"
    );

    // The deferred teardown closes the handle: the server's writes start to fail.
    let deadline = Instant::now() + WAIT;
    while server.write_all(b"x").is_ok() {
        assert!(Instant::now() < deadline, "the Io's handle never closed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(Arc::strong_count(&token), 1, "nothing leaked");
}

/// Many started operations at once all come back, aborted, before the drop returns.
#[test]
fn a_drop_collects_every_pending_operation() {
    let token = Arc::new(());
    let (client, _server) = pipe();
    let (done, completions) = mpsc::channel();
    let io = pipe_io(client, done);
    for _ in 0..16 {
        read(&io, Buf::new(&token)).expect("start a read");
    }
    drop(io);
    let aborted = completions
        .try_iter()
        .filter(|c| code(&c.result) == Some(ERROR_OPERATION_ABORTED as i32))
        .count();
    assert_eq!(aborted, 16, "every read came back aborted");
    assert_eq!(Arc::strong_count(&token), 1, "nothing leaked");
}
