//! Park via [`ALooper`] — integrates with Android's native event loop (not raw futex-only).

use std::time::Duration;

use crate::park::{NotifyState, Park};

use super::looper::{ALOOPER_POLL_ERROR, ALooper_pollOnce, ALooper_wake, ALooperPtr, prepare};

pub struct OsPark {
    notify: NotifyState,
    looper: ALooperPtr,
}

// SAFETY: ALooper_wake is documented as safe from any thread; we only poll on the owner.
unsafe impl Send for OsPark {}
unsafe impl Sync for OsPark {}

impl OsPark {
    pub fn new() -> Self {
        let looper = prepare().expect("ALooper_prepare failed");
        Self {
            notify: NotifyState::default(),
            looper,
        }
    }
}

impl Default for OsPark {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for OsPark {
    fn drop(&mut self) {
        // SAFETY: paired with ALooper_acquire in prepare.
        unsafe {
            super::looper::ALooper_release(self.looper.as_ptr());
        }
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            // SAFETY: looper owned by this OsPark; block until wake or callback.
            let rc = unsafe {
                ALooper_pollOnce(
                    -1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc == ALOOPER_POLL_ERROR {
                break;
            }
        }
    }

    fn park_timeout(&self, duration: Duration) {
        if self.notify.take_notification() {
            return;
        }
        let ms = duration.as_millis().min(i32::MAX as u128) as i32;
        let _ = unsafe {
            ALooper_pollOnce(
                ms,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        let _ = self.notify.take_notification();
    }

    fn unpark(&self) {
        if self.notify.notify() {
            // SAFETY: wake is cross-thread safe for an acquired looper.
            unsafe {
                ALooper_wake(self.looper.as_ptr());
            }
        }
    }
}
