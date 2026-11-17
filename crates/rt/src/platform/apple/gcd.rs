//! GCD scheduler via [`dispatch2`] — the OS already steals and autoscales.

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained, GlobalQueueIdentifier};
use qos::Qos;
use std::future::Future;

use crate::runtime::Builder;
use crate::task::{self, JoinHandle};

/// Process-global concurrent queue for the given QoS.
#[inline]
fn global_queue(qos: Qos) -> DispatchRetained<DispatchQueue> {
    DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(qos.to_dispatch()))
}

/// Darwin builder knobs.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PlatformBuilder {
    pub private_queue: bool,
}

impl PlatformBuilder {
    /// Run tasks on a private concurrent queue targeting the QoS global queue.
    pub fn private_queue(mut self, yes: bool) -> Self {
        self.private_queue = yes;
        self
    }
}

pub struct PlatformRuntime {
    queue: DispatchRetained<DispatchQueue>,
    blocking_queue: DispatchRetained<DispatchQueue>,
    poll_budget: u32,
}

impl PlatformRuntime {
    pub fn build(builder: &Builder) -> Self {
        let global = global_queue(builder.qos);
        let queue = if builder.platform.private_queue {
            DispatchQueue::new_with_target(
                "rt.private",
                DispatchQueueAttr::concurrent(),
                Some(&global),
            )
        } else {
            global.clone()
        };
        Self {
            queue,
            blocking_queue: global,
            poll_budget: builder.poll_budget.max(1),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let queue = self.queue.clone();
        task::spawn_with(future, self.poll_budget, move |r| {
            queue.exec_async(move || r.run())
        })
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let queue = self.blocking_queue.clone();
        task::spawn_blocking_with(f, move |r| queue.exec_async(move || r.run()))
    }

    /// GCD queues are process-owned; nothing to stop.
    pub fn shutdown(&self) {}
}
