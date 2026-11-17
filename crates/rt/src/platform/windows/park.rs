//! Park via `WaitOnAddress` / `WakeByAddressSingle` on [`NotifyState`].
//!
//! `WaitOnAddress` sleeps only while the word still equals `IDLE` (checked
//! atomically by the kernel), so a `notify` that lands before the wait is
//! never lost; spurious returns are absorbed by re-checking the token.

use windows_sys::Win32::System::Threading::{INFINITE, WaitOnAddress, WakeByAddressSingle};

use crate::park::{NotifyState, Park};

#[derive(Default)]
pub struct OsPark {
    notify: NotifyState,
}

impl OsPark {
    pub fn new() -> Self {
        Self::default()
    }

    fn wait(&self) {
        let idle = NotifyState::IDLE;
        // SAFETY: both pointers are valid for `size_of_val(&idle)` bytes, which
        // equals the atomic word's size (1, 2, 4 or 8 — all accepted).
        unsafe {
            WaitOnAddress(
                self.notify.state.as_ptr().cast(),
                (&raw const idle).cast(),
                size_of_val(&idle),
                INFINITE,
            );
        }
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            self.wait();
        }
    }

    fn unpark(&self) {
        if self.notify.notify() {
            // SAFETY: address of our own live atomic word.
            unsafe { WakeByAddressSingle(self.notify.state.as_ptr().cast()) };
        }
    }
}
