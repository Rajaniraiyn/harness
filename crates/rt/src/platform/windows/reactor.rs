//! Socket readiness via `ProcessSocketNotifications` (Windows 11 / Server 2022+).
//!
//! Each [`OsIo`] is a level-triggered, one-shot registration on one process
//! IOCP: every notification disables it, so the drain thread reports both
//! directions disarmed and core re-enables only what a poll still waits for
//! (enabling an already-ready socket queues a completion at once, so nothing
//! is missed). Completions are drained in batches by one lazily started
//! `rt-iocp` thread (64 KiB stack). The OS offers no way to bind the Thread
//! Pool to this port, so the thread stays. The completion key is a leased
//! `Arc<Key>`, reclaimed on the final `SOCK_NOTIFY_EVENT_REMOVE`, so keys
//! are never stale.
//!
//! Ownership: the registration owns its socket ([`OwnedSocket`]), so a socket
//! has exactly one registration by construction. `SOCK_NOTIFY_REGISTRATION`
//! requires the handle to stay open until the final `REMOVE` is dequeued, so
//! the socket lives in the completion key: dropping the registration only
//! requests the removal (it never blocks, so it is safe on the drain thread
//! itself, e.g. a closed runtime cancelling a woken task inline), and the
//! socket closes with the key's last count, never before the drain thread
//! has dequeued that `REMOVE` and released the port's lease.
//!
//! Limits: sockets only. `ProcessSocketNotifications` needs
//! Windows 11 / Windows Server 2022 (build 20348) or later; on older builds
//! registration returns `ErrorKind::Unsupported` (the API is resolved at
//! runtime, so the binary still loads on Windows 10).

use std::io;
use std::os::windows::io::{
    AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle, OwnedSocket, RawSocket,
};
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Networking::WinSock::{
    SOCK_NOTIFY_EVENT_ERR, SOCK_NOTIFY_EVENT_HANGUP, SOCK_NOTIFY_EVENT_IN, SOCK_NOTIFY_EVENT_OUT,
    SOCK_NOTIFY_EVENT_REMOVE, SOCK_NOTIFY_OP_ENABLE, SOCK_NOTIFY_OP_REMOVE,
    SOCK_NOTIFY_REGISTER_EVENT_HANGUP, SOCK_NOTIFY_REGISTER_EVENT_IN,
    SOCK_NOTIFY_REGISTER_EVENT_OUT, SOCK_NOTIFY_REGISTRATION, SOCK_NOTIFY_TRIGGER_LEVEL,
    SOCK_NOTIFY_TRIGGER_ONESHOT, SOCKET,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::core::{s, w};

use qos::Qos;

use crate::io::Ready;
use crate::platform::{Interest, IoSource, RegReady};

/// Windows socket (`AsRawSocket`).
pub(crate) type RawIo = RawSocket;
/// The socket a registration owns.
pub(crate) type OwnedIo = OwnedSocket;

type ProcessSocketNotificationsFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *mut SOCK_NOTIFY_REGISTRATION,
    u32,
    u32,
    *mut OVERLAPPED_ENTRY,
    *mut u32,
) -> u32;

#[derive(Debug)]
struct Port {
    iocp: OwnedHandle,
    psn: ProcessSocketNotificationsFn,
}

fn port() -> io::Result<&'static Port> {
    static PORT: OnceLock<Result<Port, io::ErrorKind>> = OnceLock::new();
    PORT.get_or_init(|| init().map_err(|e| e.kind()))
        .as_ref()
        .map_err(|&k| io::Error::from(k))
}

fn init() -> io::Result<Port> {
    // SAFETY: system DLL by name from System32; never unloaded.
    let ws2 = unsafe {
        LoadLibraryExW(
            w!("ws2_32.dll"),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if ws2.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: valid module handle and NUL-terminated name.
    let sym = unsafe { GetProcAddress(ws2, s!("ProcessSocketNotifications")) }
        .ok_or(io::ErrorKind::Unsupported)?;
    // SAFETY: the export has exactly this signature (winsock2.h).
    let psn = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ProcessSocketNotificationsFn>(
            sym,
        )
    };
    // SAFETY: create a fresh port; at most one thread runs completions concurrently.
    let iocp = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
    if iocp.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: freshly created handle, owned from here on.
    let iocp = unsafe { OwnedHandle::from_raw_handle(iocp) };
    // The port is never closed (process-lifetime static), so the raw value stays valid.
    let raw = iocp.as_raw_handle() as usize;
    std::thread::Builder::new()
        .name("rt-iocp".into())
        // Only a 64-entry batch buffer and a wake batch live on this stack.
        .stack_size(64 * 1024)
        .spawn(move || drain(raw as HANDLE))?;
    Ok(Port { iocp, psn })
}

/// Dequeue notifications in batches forever.
fn drain(iocp: HANDLE) {
    let mut entries = [OVERLAPPED_ENTRY::default(); 64];
    loop {
        let mut n = 0u32;
        // SAFETY: `entries` holds `len` writable entries; port lives for the process.
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                iocp,
                entries.as_mut_ptr(),
                entries.len() as u32,
                &raw mut n,
                INFINITE,
                0,
            )
        };
        if ok == 0 {
            continue;
        }
        // One lane lock per batch of woken tasks, not per completion.
        crate::runtime::batch_wakes(|| mark_all(&entries[..n as usize]));
    }
}

/// Completion key: the readiness cell and the socket, closed with the last
/// count (the port's lease, released on the final `REMOVE`, or the
/// [`OsIo`]'s, whichever goes last).
#[derive(Debug)]
struct Key {
    ready: Arc<RegReady>,
    socket: OwnedSocket,
}

/// Report one dequeued batch of notifications.
fn mark_all(entries: &[OVERLAPPED_ENTRY]) {
    for e in entries {
        let key = e.lpCompletionKey as *const Key;
        if key.is_null() {
            continue;
        }
        let events = e.dwNumberOfBytesTransferred;
        // SAFETY: the key's lease is released only below, on its final REMOVE.
        let k = unsafe { &*key };
        // One-shot: the registration is now disabled in both directions.
        // Waking runs arbitrary wakers: a panic must not end the shared
        // drain thread (nor unwind into the OS).
        crate::task::contain(|| {
            k.ready
                .mark(Ready::from(NotifyEvents(events)), Interest::READ_WRITE.bits());
        });
        if events & SOCK_NOTIFY_EVENT_REMOVE != 0 {
            // SAFETY: REMOVE is the last notification for this key: reclaim
            // the strong count leased in `OsIo::new` (may close the socket).
            drop(unsafe { Arc::from_raw(key) });
        }
    }
}


/// Windows socket notify event mask (completion port).
struct NotifyEvents(u32);

impl From<NotifyEvents> for Ready {
    #[inline]
    fn from(NotifyEvents(events): NotifyEvents) -> Self {
        let mut bits = 0;
        if events & SOCK_NOTIFY_EVENT_IN != 0 {
            bits |= Self::READABLE.bits();
        }
        if events & SOCK_NOTIFY_EVENT_OUT != 0 {
            bits |= Self::WRITABLE.bits();
        }
        // Errors / hangup / removal: wake both sides so the next I/O call reports it.
        if events & (SOCK_NOTIFY_EVENT_ERR | SOCK_NOTIFY_EVENT_HANGUP | SOCK_NOTIFY_EVENT_REMOVE)
            != 0
        {
            bits |= Self::READABLE.bits() | Self::WRITABLE.bits();
        }
        Self::from(bits)
    }
}

fn filter(interest: Interest) -> u16 {
    let mut f = SOCK_NOTIFY_REGISTER_EVENT_HANGUP;
    if interest.contains(Interest::READABLE) {
        f |= SOCK_NOTIFY_REGISTER_EVENT_IN;
    }
    if interest.contains(Interest::WRITABLE) {
        f |= SOCK_NOTIFY_REGISTER_EVENT_OUT;
    }
    f as u16
}

/// One socket's `ProcessSocketNotifications` registration.
#[derive(Debug)]
pub(crate) struct OsIo {
    /// Completion key: one strong count leased to the port in [`OsIo::new`].
    key: Arc<Key>,
    port: &'static Port,
}

impl IoSource for OsIo {
    /// `_qos` is not needed: the drain thread only marks readiness; the woken
    /// task runs on its runtime's lane at that lane's priority.
    fn new(
        socket: OwnedIo,
        interest: Interest,
        ready: &Arc<RegReady>,
        _qos: Qos,
    ) -> io::Result<Self> {
        let port = port()?;
        let key = Arc::new(Key {
            ready: Arc::clone(ready),
            socket,
        });
        let lease = Arc::into_raw(Arc::clone(&key));
        if let Err(e) = ctl(port, &key, SOCK_NOTIFY_OP_ENABLE, filter(interest)) {
            // SAFETY: registration failed, so no notification will carry `lease`.
            drop(unsafe { Arc::from_raw(lease) });
            return Err(e);
        }
        Ok(Self { key, port })
    }

    fn raw(&self) -> RawIo {
        self.key.socket.as_raw_socket()
    }

    /// One-shot registrations disable themselves on every notification; if the
    /// socket is already ready, enabling queues a completion right away.
    fn arm(&self, interest: Interest) -> io::Result<()> {
        ctl(
            self.port,
            &self.key,
            SOCK_NOTIFY_OP_ENABLE,
            filter(interest),
        )
    }
}

/// Apply `operation` to `key`'s socket, with `key` as the completion key.
fn ctl(port: &Port, key: &Arc<Key>, operation: u32, events: u16) -> io::Result<()> {
    let mut reg = SOCK_NOTIFY_REGISTRATION {
        socket: key.socket.as_raw_socket() as SOCKET,
        completionKey: Arc::as_ptr(key).cast_mut().cast(),
        eventFilter: events,
        operation: operation as u8,
        triggerFlags: (SOCK_NOTIFY_TRIGGER_LEVEL | SOCK_NOTIFY_TRIGGER_ONESHOT) as u8,
        registrationResult: 0,
    };
    // SAFETY: one valid registration; no completions requested, so no wait.
    let rc = unsafe {
        (port.psn)(
            port.iocp.as_raw_handle(),
            1,
            &raw mut reg,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    match (rc, reg.registrationResult) {
        (0 | WAIT_TIMEOUT, 0) => Ok(()),
        (_, 0) => Err(io::Error::from_raw_os_error(rc as i32)),
        (_, r) => Err(io::Error::from_raw_os_error(r as i32)),
    }
}

impl Drop for OsIo {
    /// Request removal and return: the drain thread closes the socket once
    /// it dequeues the final `REMOVE` and releases the lease.
    fn drop(&mut self) {
        if let Err(e) = ctl(self.port, &self.key, SOCK_NOTIFY_OP_REMOVE, 0) {
            // The socket is ours and open, so the registration exists; were it
            // somehow gone, a notification could still be queued for the key,
            // so its lease (and the socket) must stay: leak them.
            debug_assert!(false, "rt: SOCK_NOTIFY_OP_REMOVE failed: {e}");
            std::mem::forget(Arc::clone(&self.key));
        }
    }
}
