//! Park via `WaitOnAddress` / `WakeByAddressSingle`.

use std::time::Duration;

use windows_sys::Win32::System::Threading::{WaitOnAddress, WakeByAddressSingle};
use windows_sys::Win32::System::WindowsProgramming::INFINITE;

use crate::park::{NotifyState, Park};

pub struct OsPark {
    notify: NotifyState,
}

impl OsPark {
    pub fn new() -> Self {
        Self {
            notify: NotifyState::default(),
        }
    }
}

impl Default for OsPark {
    fn default() -> Self {
        Self::new()
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            let compare = NotifyState::IDLE;
            // SAFETY: WaitOnAddress on AtomicUsize storage sized as usize.
            unsafe {
                let _ = WaitOnAddress(
                    self.notify.state.as_ptr().cast(),
                    (&compare as *const usize).cast(),
                    size_of::<usize>(),
                    INFINITE,
                );
            }
        }
    }

    fn park_timeout(&self, duration: Duration) {
        if self.notify.take_notification() {
            return;
        }
        let ms = duration.as_millis().min(u32::MAX as u128) as u32;
        let compare = NotifyState::IDLE;
        // SAFETY: timed WaitOnAddress.
        unsafe {
            let _ = WaitOnAddress(
                self.notify.state.as_ptr().cast(),
                (&compare as *const usize).cast(),
                size_of::<usize>(),
                ms,
            );
        }
        let _ = self.notify.take_notification();
    }

    fn unpark(&self) {
        if self.notify.notify() {
            // SAFETY: wake one waiter on the same address.
            unsafe {
                WakeByAddressSingle(self.notify.state.as_ptr().cast());
            }
        }
    }
}
