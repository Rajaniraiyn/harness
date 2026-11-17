//! Park via [`ALooper`](super::looper) — integrates with Android's native event loop.

use crate::park::{NotifyState, Park};

use super::looper::{
    ALOOPER_POLL_ERROR, ALooper_pollOnce, ALooper_release, ALooper_wake, ALooperPtr, prepare,
};

pub struct OsPark {
    notify: NotifyState,
    looper: ALooperPtr,
}

// SAFETY: the looper is acquired (refcounted); ALooper_wake is thread-safe and
// pollOnce only runs on the creating thread (parks happen where `OsPark` was made).
unsafe impl Send for OsPark {}
// SAFETY: as above; shared access only calls ALooper_wake.
unsafe impl Sync for OsPark {}

impl OsPark {
    pub fn new() -> Self {
        Self {
            notify: NotifyState::default(),
            looper: prepare().expect("rt: ALooper_prepare failed"),
        }
    }
}

impl Drop for OsPark {
    fn drop(&mut self) {
        // SAFETY: paired with ALooper_acquire in `prepare`.
        unsafe { ALooper_release(self.looper.as_ptr()) };
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            // SAFETY: polls this thread's looper; blocks until wake or callback.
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

    fn unpark(&self) {
        if self.notify.notify() {
            // SAFETY: wake is cross-thread safe for an acquired looper.
            unsafe { ALooper_wake(self.looper.as_ptr()) };
        }
    }
}
