//! Futex park on a private 32-bit word.

use std::sync::atomic::AtomicU32;

use crate::park::{NotifyState, Park};

#[derive(Default)]
pub struct OsPark {
    notify: NotifyState,
}

impl OsPark {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            futex(&self.notify.state, libc::FUTEX_WAIT, NotifyState::IDLE);
        }
    }

    fn unpark(&self) {
        if self.notify.notify() {
            futex(&self.notify.state, libc::FUTEX_WAKE, 1);
        }
    }
}

/// `FUTEX_WAIT` (val = expected) / `FUTEX_WAKE` (val = count); EINTR/EAGAIN are re-checked by callers.
fn futex(word: &AtomicU32, op: i32, val: u32) {
    // SAFETY: `word` is a live, aligned 32-bit atomic; no timeout pointer.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            op | libc::FUTEX_PRIVATE_FLAG,
            val,
            std::ptr::null::<libc::timespec>(),
        );
    }
}
