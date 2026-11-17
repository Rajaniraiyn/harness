//! Darwin park via [`dispatch2::DispatchSemaphore`].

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

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            let _ = self.sem.wait(DispatchTime::FOREVER);
        }
    }

    fn unpark(&self) {
        if self.notify.notify() {
            self.sem.signal();
        }
    }
}
