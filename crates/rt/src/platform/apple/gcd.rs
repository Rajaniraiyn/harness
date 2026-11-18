//! GCD scheduler: tasks go straight onto the runtime's `QoS` queue with
//! `dispatch_async_f`, the `Runnable` pointer as context — no block or box per
//! wake. libdispatch balances workers across cores and `QoS` classes itself.
//! Async jobs run as worker turns (LIFO handoff, see `task`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatch2::{DispatchQueue, DispatchRetained};

use super::global_queue;
use crate::platform::{Builder, Runnable, Scheduler};

/// Both lanes on the runtime class's global concurrent queue.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    queue: DispatchRetained<DispatchQueue>,
    closed: AtomicBool,
}

impl OsScheduler {
    fn submit(&self, task: Runnable, run: extern "C" fn(*mut c_void)) {
        if self.closed.load(Ordering::Acquire) {
            drop(task); // cancels the task
            return;
        }
        // SAFETY: `run` reclaims the pointer exactly once; GCD retains the
        // queue until the function returns.
        unsafe { self.queue.exec_async_f(task.into_raw(), run) };
    }
}

impl Scheduler for OsScheduler {
    /// GCD takes one function per task: no wake batches.
    const BATCHES: bool = false;

    fn new(b: &Builder) -> Self {
        Self {
            queue: global_queue(b.qos),
            closed: AtomicBool::new(false),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.submit(task, run_turn);
    }

    /// GCD grows its pool when workers block, so blocking work shares the class's queue.
    fn schedule_blocking(&self, task: Runnable) {
        self.submit(task, run);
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
