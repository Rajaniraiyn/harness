//! GCD scheduler: batched async [`Lane`] + direct blocking submission on the
//! global queue.
//!
//! Why a batched lane over GCD:
//! - One `dispatch_async_f` drains a [`Pace`]d batch of tasks (up to `SLICE`)
//!   instead of paying a libdispatch continuation + root-queue push per wake.
//! - Woken tasks run before newly spawned ones (`RunQueue`), and a wake burst
//!   is queued under one lock.
//! - Concurrency is bounded to the CPUs there are (not counting
//!   callbacks blocked inside `rt::run`, which hand off to a stand-in),
//!   preventing GCD's 64-thread fan-out spikes on bursty spawns.

use std::ffi::c_void;
use std::ptr;

use dispatch2::{DispatchQueue, DispatchRetained};

use super::global_queue;
use crate::platform::{Runnable, Scheduler};
use crate::queue::Kind;
use crate::queue::lane::{LaneState, Submit};

/// The global queue, and the async lane batched over it. GCD grows its pool
/// when workers block, so blocking work goes there directly.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    queue: DispatchRetained<DispatchQueue>,
    state: LaneState,
}

impl Scheduler for OsScheduler {
    type Work = Self;

    fn new(workers: usize) -> Self {
        Self {
            queue: global_queue(),
            state: LaneState::new(Kind::Async, workers),
        }
    }

    fn work(&'static self) -> &'static Self {
        self
    }

    fn schedule_blocking(&'static self, task: Runnable) {
        // SAFETY: `run_blocking` reclaims the pointer exactly once; GCD retains
        // the queue until the function returns.
        unsafe { self.queue.exec_async_f(task.into_raw(), run_blocking) };
    }
}

impl Submit for OsScheduler {
    fn state(&self) -> &LaneState {
        &self.state
    }

    fn submit(&'static self) {
        // SAFETY: `run_lane` takes no context.
        unsafe { self.queue.exec_async_f(ptr::null_mut(), run_lane) };
    }
}

extern "C" fn run_lane(_: *mut c_void) {
    crate::task::contain(|| LaneState::drain(crate::runtime::sched()));
}

extern "C" fn run_blocking(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Runnable::into_raw` in `schedule_blocking`; GCD calls this once.
    let task = unsafe { Runnable::from_raw(ctx) };
    crate::task::contain(|| task.run());
}
