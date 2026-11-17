//! Socket readiness via `ProcessSocketNotifications` (Windows 11 / Server 2022+).
//!
//! Each [`IoRegistration`] is a level-triggered, one-shot registration on one
//! process IOCP. Readiness is sticky until `clear_ready` (core contract); a
//! poll that finds nothing re-arms for the polled interest, and the kernel
//! posts a completion immediately if the socket is already ready, so no
//! readiness can be missed. Completions are
//! drained in batches by one lazily-started `rt-iocp` thread (none until the
//! first registration). The completion key is a leased `Arc<RegReady>`,
//! reclaimed on the final `SOCK_NOTIFY_EVENT_REMOVE` — keys are never stale.
//!
//! Limits: sockets only (`RawIo` = [`RawSocket`]); one waiter per registration;
//! drop the registration before closing the socket (as with epoll). On older
//! Windows, [`IoRegistration::new`] returns `ErrorKind::Unsupported` (the API is
//! resolved at runtime, so the binary still loads on Windows 10).

use std::io;
use std::os::windows::io::RawSocket;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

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

use crate::io::{Interest, Ready, ReadyEvent, RegReady};

/// Windows socket (`AsRawSocket`).
pub type RawIo = RawSocket;

type ProcessSocketNotificationsFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *mut SOCK_NOTIFY_REGISTRATION,
    u32,
    u32,
    *mut OVERLAPPED_ENTRY,
    *mut u32,
) -> u32;

struct Port {
    iocp: HANDLE,
    psn: ProcessSocketNotificationsFn,
}

// SAFETY: an IOCP handle is a process-wide kernel object usable from any thread.
unsafe impl Send for Port {}
// SAFETY: as above; all operations on it are thread-safe kernel calls.
unsafe impl Sync for Port {}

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
    let port = Port { iocp, psn };
    let raw = iocp as usize;
    std::thread::Builder::new()
        .name("rt-iocp".into())
        .spawn(move || drain(raw as HANDLE))?;
    Ok(port)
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
                &mut n,
                INFINITE,
                0,
            )
        };
        if ok == 0 {
            continue;
        }
        for e in &entries[..n as usize] {
            let key = e.lpCompletionKey as *const RegReady;
            if key.is_null() {
                continue;
            }
            let events = e.dwNumberOfBytesTransferred;
            // SAFETY: the key's lease is released only below, on its final REMOVE.
            let state = unsafe { &*key };
            let bits = ready_bits(events);
            if bits != 0 {
                state.mark(bits);
            }
            if events & SOCK_NOTIFY_EVENT_REMOVE != 0 {
                // SAFETY: REMOVE is the last notification for this key: reclaim
                // the strong count leased in `IoRegistration::new`.
                drop(unsafe { Arc::from_raw(key) });
            }
        }
    }
}

fn ready_bits(events: u32) -> u8 {
    let mut bits = 0;
    if events & SOCK_NOTIFY_EVENT_IN != 0 {
        bits |= Ready::READABLE.bits();
    }
    if events & SOCK_NOTIFY_EVENT_OUT != 0 {
        bits |= Ready::WRITABLE.bits();
    }
    // Errors / hangup / removal: wake both sides so the next I/O call reports it.
    if events & (SOCK_NOTIFY_EVENT_ERR | SOCK_NOTIFY_EVENT_HANGUP | SOCK_NOTIFY_EVENT_REMOVE) != 0 {
        bits |= Ready::READABLE.bits() | Ready::WRITABLE.bits();
    }
    bits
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

pub struct IoRegistration {
    socket: SOCKET,
    state: Arc<RegReady>,
    port: &'static Port,
}

impl IoRegistration {
    pub fn new(socket: RawIo, interest: Interest) -> io::Result<Self> {
        let port = port()?;
        let socket = socket as SOCKET;
        let state = Arc::new(RegReady::new());
        // Lease one strong count to the port as the completion key.
        let key = Arc::into_raw(Arc::clone(&state));
        if let Err(e) = ctl(port, socket, key, SOCK_NOTIFY_OP_ENABLE, filter(interest)) {
            // SAFETY: registration failed, so no notification will carry `key`.
            drop(unsafe { Arc::from_raw(key) });
            return Err(e);
        }
        Ok(Self {
            socket,
            state,
            port,
        })
    }

    pub fn poll_ready(
        &self,
        cx: &mut Context<'_>,
        interest: Interest,
    ) -> Poll<io::Result<ReadyEvent>> {
        match self.state.poll(cx, interest) {
            // Nothing sticky for `interest` (fresh, or cleared after WouldBlock):
            // re-arm; if the socket is already ready a completion is queued now.
            Poll::Pending => match self.ctl(SOCK_NOTIFY_OP_ENABLE, filter(interest)) {
                Ok(()) => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            },
            ready => ready,
        }
    }

    pub fn clear_ready(&self, ev: ReadyEvent) {
        self.state.clear(ev);
    }

    fn ctl(&self, operation: u32, events: u16) -> io::Result<()> {
        ctl(
            self.port,
            self.socket,
            Arc::as_ptr(&self.state),
            operation,
            events,
        )
    }
}

fn ctl(
    port: &Port,
    socket: SOCKET,
    key: *const RegReady,
    operation: u32,
    events: u16,
) -> io::Result<()> {
    let mut reg = SOCK_NOTIFY_REGISTRATION {
        socket,
        completionKey: key.cast_mut().cast(),
        eventFilter: events,
        operation: operation as u8,
        triggerFlags: (SOCK_NOTIFY_TRIGGER_LEVEL | SOCK_NOTIFY_TRIGGER_ONESHOT) as u8,
        registrationResult: 0,
    };
    // SAFETY: one valid registration; no completions requested, so no wait.
    let rc = unsafe {
        (port.psn)(
            port.iocp,
            1,
            &mut reg,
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

impl Drop for IoRegistration {
    fn drop(&mut self) {
        // The final REMOVE notification reclaims the key's lease. If the socket
        // was already closed, the OS removed the registration and posted it.
        let _ = self.ctl(SOCK_NOTIFY_OP_REMOVE, 0);
    }
}
