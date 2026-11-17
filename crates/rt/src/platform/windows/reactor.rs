//! I/O interest via IOCP (`CreateIoCompletionPort`).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::thread;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
};

use crate::io::{Interest, Ready, RegReady};
use crate::util::lock;

/// Windows socket / file `HANDLE`.
pub type RawIo = HANDLE;

struct RegState {
    ready: RegReady,
    handle: HANDLE,
}

pub struct IoRegistration {
    state: Arc<RegState>,
    iocp: Arc<Iocp>,
}

impl IoRegistration {
    pub fn new(handle: RawIo, interest: Interest) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::from_raw_os_error(6)); // ERROR_INVALID_HANDLE
        }
        let _ = interest; // IOCP completions are not interest-filtered at associate time
        let iocp = global_iocp();
        let state = Arc::new(RegState {
            ready: RegReady::new(),
            handle,
        });
        iocp.associate(handle, Arc::clone(&state))?;
        Ok(Self { state, iocp })
    }

    pub fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        self.state.ready.poll(cx, interest)
    }

    /// Mark readiness from an overlapped completion (escape hatch).
    pub fn post_ready(&self, ready: Ready) {
        self.state.ready.mark(ready.bits());
    }
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        lock(&self.iocp.regs).remove(&(self.state.handle as usize));
    }
}

struct Iocp {
    port: HANDLE,
    regs: Mutex<HashMap<usize, Arc<RegState>>>,
}

fn global_iocp() -> Arc<Iocp> {
    static I: OnceLock<Arc<Iocp>> = OnceLock::new();
    I.get_or_init(|| {
        // SAFETY: create IOCP with no existing handle.
        let port =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 0) };
        assert!(!port.is_null() && port != INVALID_HANDLE_VALUE);
        let i = Arc::new(Iocp {
            port,
            regs: Mutex::new(HashMap::new()),
        });
        let run = Arc::clone(&i);
        thread::Builder::new()
            .name("rt-iocp".into())
            .spawn(move || run.iocp_loop())
            .expect("rt-iocp");
        i
    })
    .clone()
}

impl Iocp {
    fn associate(&self, handle: HANDLE, state: Arc<RegState>) -> io::Result<()> {
        // SAFETY: bind handle to completion port; key = handle bits.
        let port = unsafe { CreateIoCompletionPort(handle, self.port, handle as usize, 0) };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        lock(&self.regs).insert(handle as usize, state);
        Ok(())
    }

    fn iocp_loop(self: &Arc<Self>) {
        loop {
            let mut bytes = 0u32;
            let mut key = 0usize;
            let mut overlapped: *mut OVERLAPPED = std::ptr::null_mut();
            // SAFETY: blocking GQCS.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    self.port,
                    &mut bytes,
                    &mut key,
                    &mut overlapped,
                    0xFFFFFFFF,
                )
            };
            if ok == 0 && overlapped.is_null() {
                continue;
            }
            let bits = Ready::READABLE.bits() | Ready::WRITABLE.bits();
            let state = lock(&self.regs).get(&key).cloned();
            if let Some(state) = state {
                state.ready.mark(bits);
            }
        }
    }
}
