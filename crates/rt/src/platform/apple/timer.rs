//! Timers via [`DispatchQueue::after`] (dispatch2).

use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use atomic_waker::AtomicWaker;
use dispatch2::{DispatchQueue, DispatchTime, GlobalQueueIdentifier};

pub struct Timer {
    waker: Arc<AtomicWaker>,
}

impl Timer {
    pub fn new(duration: Duration) -> Self {
        let waker = Arc::new(AtomicWaker::new());
        let wait = Arc::clone(&waker);
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            dispatch2::DispatchQoS::Default,
        ));
        let when = DispatchTime::try_from(duration).unwrap_or(DispatchTime::NOW);
        let _ = queue.after(when, move || {
            wait.wake();
        });
        Self { waker }
    }

    pub fn register(&self, waker: &Waker) {
        self.waker.register(waker);
    }
}
