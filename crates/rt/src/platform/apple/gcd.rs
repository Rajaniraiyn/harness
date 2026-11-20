//! GCD scheduler: batched async [`Lane`] + direct blocking submission on the
//! runtime's `QoS` global queue.
//!
//! Why a batched lane over GCD:
//! - One `dispatch_async_f` drains a [`Pace`]d batch of tasks (up to `SLICE`)
//!   instead of paying a libdispatch continuation + root-queue push per wake.
//! - Woken tasks run before newly spawned ones (`RunQueue`), and `BATCHES = true`
//!   queues a wake burst under one lock.
//! - Concurrency is bounded to `worker_ceiling` (default `available_parallelism`,
//!   excluding callbacks blocked inside `rt::run`, which hand off to a stand-in),
//!   preventing GCD's 64-thread fan-out spikes on bursty spawns.

use std::ffi::c_void;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use dispatch2::{DispatchQueue, DispatchRetained};
use qos::Qos;

use super::global_queue;
use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::lane::{LaneState, Submit};
use crate::queue::{Kind, Origin};
use crate::task::WorkerPool;

/// Async batched lane + direct blocking lane on the runtime's `QoS` class.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    work: Arc<Lane>,
    blocking: DispatchRetained<DispatchQueue>,
    closed: AtomicBool,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let parallel = b.worker_ceiling.map_or_else(
            || thread::available_parallelism().map_or(4, NonZeroUsize::get),
            NonZeroUsize::get,
        );
        Self {
            work: Lane::new(b.qos, parallel),
            blocking: global_queue(b.qos),
            closed: AtomicBool::new(false),
        }
    }

    fn schedule(&self, task: Runnable) {
        LaneState::push(&self.work, Origin::Woken, [task]);
    }

    fn spawn(&self, task: Runnable) {
        LaneState::push(&self.work, Origin::Spawned, [task]);
    }

    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        LaneState::push(&self.work, Origin::Woken, tasks);
    }

    /// GCD grows its global pool when workers block, so blocking work shares it.
    fn schedule_blocking(&self, task: Runnable) {
        if self.closed.load(Ordering::Acquire) {
            drop(task);
            return;
        }
        // SAFETY: `run_blocking` reclaims the pointer exactly once; GCD retains
        // the queue until the function returns.
        unsafe { self.blocking.exec_async_f(task.into_raw(), run_blocking) };
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        self.work.state.close();
    }
}

/// Private concurrent GCD queue + shared lane state for the async lane.
#[derive(Debug)]
struct Lane {
    queue_obj: DispatchRetained<DispatchQueue>,
    state: LaneState,
}

impl Lane {
    fn new(qos: Qos, parallel: usize) -> Arc<Self> {
        Arc::new(Self {
            queue_obj: global_queue(qos),
            state: LaneState::new(Kind::Async, parallel),
        })
    }
}

impl Submit for Lane {
    fn state(&self) -> &LaneState {
        &self.state
    }

    fn submit(self: &Arc<Self>) {
        // SAFETY: `run_lane` reclaims the `Arc<Lane>` strong count exactly once.
        unsafe { exec_arc(&self.queue_obj, Arc::clone(self), run_lane) };
    }

    fn resubmit(self: Arc<Self>) {
        let queue_obj = self.queue_obj.clone();
        // SAFETY: moves our `Arc<Lane>` strong count to the resubmitted callback.
        unsafe { exec_arc(&queue_obj, self, run_lane) };
    }
}

impl WorkerPool for Arc<Lane> {
    fn block(&self) {
        LaneState::block(self);
    }

    fn unblock(&self) {
        self.state.unblock();
    }
}

extern "C" fn run_lane(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Arc::into_raw` in `Lane::submit`; GCD calls this once.
    let lane = unsafe { Arc::from_raw(ctx.cast_const().cast::<Lane>()) };
    crate::task::contain(|| LaneState::drain(lane));
}

extern "C" fn run_blocking(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Runnable::into_raw` in `schedule_blocking`; GCD calls this once.
    let task = unsafe { Runnable::from_raw(ctx) };
    crate::task::contain(|| task.run());
}

/// Hand an `Arc<T>` to GCD; the trampoline rebuilds it and `Drop`s when done
/// (retain/release without Objective-C).
///
/// # Safety
/// `f` must call [`Arc::from_raw`] on `ctx` exactly once.
unsafe fn exec_arc<T>(queue: &DispatchQueue, arc: Arc<T>, f: extern "C" fn(*mut c_void)) {
    let ctx = Arc::into_raw(arc).cast_mut().cast::<c_void>();
    // SAFETY: caller guarantees `f` reclaims `ctx` once; queue retains until then.
    unsafe { queue.exec_async_f(ctx, f) };
}
