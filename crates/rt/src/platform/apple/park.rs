//! Darwin park via [`dispatch2::DispatchSemaphore`].

use std::time::Duration;

use dispatch2::{DispatchRetained, DispatchSemaphore, DispatchTime};

use crate::park::{NotifyState, Park};

pub struct OsPark {
    notify: NotifyState,
    sem: DispatchRetained<DispatchSemaphore>,
}

impl OsPark {
    pub fn new() -> Self {
        Self {
            notify: NotifyState::default(),
            sem: DispatchSemaphore::new(0),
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
            let _ = self.sem.wait(DispatchTime::FOREVER);
        }
    }

    fn park_timeout(&self, duration: Duration) {
        if self.notify.take_notification() {
            return;
        }
        let when = DispatchTime::try_from(duration).unwrap_or(DispatchTime::FOREVER);
        let _ = self.sem.wait(when);
        let _ = self.notify.take_notification();
    }

    fn unpark(&self) {
        if self.notify.notify() {
            self.sem.signal();
        }
    }
}
