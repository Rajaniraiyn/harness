//! GCD scheduler: tasks go straight onto the runtime's `QoS` queue with
//! `dispatch_async_f`, the `Runnable` pointer as context — no block or box per
//! wake. libdispatch balances workers across cores and `QoS` classes itself.
//! Async jobs run as worker turns (LIFO handoff, see `task`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};

use super::global_queue;
use crate::platform::{Builder, Runnable, Scheduler};

/// Async lane (global or private concurrent queue) + blocking lane (global queue).
#[derive(Debug)]
pub(crate) struct OsScheduler {
    queue: DispatchRetained<DispatchQueue>,
    blocking: DispatchRetained<DispatchQueue>,
    closed: AtomicBool,
}

impl OsScheduler {
    fn submit(&self, queue: &DispatchQueue, task: Runnable, run: extern "C" fn(*mut c_void)) {
        if self.closed.load(Ordering::Acquire) {
            drop(task); // cancels the task
            return;
        }
        // SAFETY: `run` reclaims the pointer exactly once; GCD retains the
        // queue until the function returns.
        unsafe { queue.exec_async_f(task.into_raw(), run) };
    }
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let global = global_queue(b.qos);
        let queue = if b.private_queue {
            DispatchQueue::new_with_target("rt", DispatchQueueAttr::concurrent(), Some(&global))
        } else {
            global.clone()
        };
        Self {
            queue,
            blocking: global,
            closed: AtomicBool::new(false),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.submit(&self.queue, task, run_turn);
    }

    /// GCD grows its pool when workers block, so blocking work shares the class's queue.
    fn schedule_blocking(&self, task: Runnable) {
        self.submit(&self.blocking, task, run);
    }

    /// Later schedules cancel. GCD cannot withdraw already-submitted functions,
    /// so those still run (or cancel, if core sees the runtime closed).
    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

extern "C" fn run_turn(ctx: *mut c_void) {
    // GCD grows its pool when a worker blocks: no stand-in needed.
    // SAFETY: `ctx` came from `Runnable::into_raw` in `submit`; GCD calls this once.
    crate::task::run_turn(unsafe { Runnable::from_raw(ctx) }, None);
}

extern "C" fn run(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Runnable::into_raw` in `submit`; GCD calls this once.
    unsafe { Runnable::from_raw(ctx) }.run();
}
