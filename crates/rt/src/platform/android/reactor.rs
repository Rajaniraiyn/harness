//! I/O interest via [`ALooper_addFd`] — OS-native, coexists with app/Java loopers.

use std::ffi::c_void;
use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::io::{Interest, Ready, RegReady};
use lease::ArcCtx;

use super::looper::{
    ALOOPER_EVENT_INPUT, ALOOPER_EVENT_OUTPUT, ALooper_addFd, ALooper_removeFd, ALooperPtr, prepare,
};

pub type RawIo = RawFd;

struct RegState {
    ready: RegReady,
    fd: RawFd,
    looper: ALooperPtr,
}

pub struct IoRegistration {
    state: Arc<RegState>,
    /// `ArcCtx` lease passed to ALooper; reclaimed once in [`Drop`].
    lease: *mut RegState,
}

impl IoRegistration {
    pub fn new(fd: RawIo, interest: Interest) -> io::Result<Self> {
        if fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        let looper = prepare().ok_or_else(|| io::Error::other("ALooper_prepare failed"))?;
        let mut events = 0i32;
        if interest.contains(Interest::READABLE) {
            events |= ALOOPER_EVENT_INPUT;
        }
        if interest.contains(Interest::WRITABLE) {
            events |= ALOOPER_EVENT_OUTPUT;
        }
        let state = Arc::new(RegState {
            ready: RegReady::new(),
            fd,
            looper,
        });
        let lease = ArcCtx::leak(Arc::clone(&state));
        // SAFETY: addFd with callback; ident unused (-1 = callback mode).
        let rc = unsafe {
            ALooper_addFd(
                looper.as_ptr(),
                fd,
                -1,
                events,
                Some(fd_callback),
                lease.cast(),
            )
        };
        if rc < 0 {
            // SAFETY: reclaim lease — callback never installed.
            drop(unsafe { ArcCtx::from_raw(lease) }.reclaim());
            return Err(io::Error::other("ALooper_addFd failed"));
        }
        Ok(Self { state, lease })
    }

    pub fn poll_ready(&self, cx: &mut Context<'_>, interest: Interest) -> Poll<io::Result<Ready>> {
        self.state.ready.poll(cx, interest)
    }
}

impl Drop for IoRegistration {
    fn drop(&mut self) {
        // SAFETY: removeFd; then reclaim the callback lease (event cb only borrows).
        unsafe {
            ALooper_removeFd(self.state.looper.as_ptr(), self.state.fd);
            drop(ArcCtx::from_raw(self.lease).reclaim());
        }
    }
}

/// # Safety
/// `data` is the `ArcCtx::leak` pointer from [`IoRegistration::new`]; return 1 keeps it.
unsafe extern "C" fn fd_callback(fd: i32, events: i32, data: *mut c_void) -> i32 {
    let _ = fd;
    let mut bits = 0u8;
    if events & ALOOPER_EVENT_INPUT != 0 {
        bits |= Ready::READABLE.bits();
    }
    if events & ALOOPER_EVENT_OUTPUT != 0 {
        bits |= Ready::WRITABLE.bits();
    }
    // SAFETY: lease live until IoRegistration::Drop; as_ref does not consume it.
    let state = unsafe { ArcCtx::as_ref(data as *const RegState) };
    state.ready.mark(bits);
    1
}
