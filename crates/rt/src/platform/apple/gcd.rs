//! GCD scheduler: batched async [`Lane`] over a private concurrent queue with
//! `DISPATCH_AUTORELEASE_FREQUENCY_NEVER`, plus direct blocking submission on
//! the runtime's `QoS` global queue.
//!
//! Why a batched lane over GCD:
//! - One `dispatch_async_f` drains a [`Pace`]d batch of tasks (up to [`SLICE`])
//!   instead of paying a libdispatch continuation + root-queue push per wake.
//! - Woken tasks run before newly spawned ones (`RunQueue`), and `BATCHES = true`
//!   queues a wake burst under one lock.
//! - Concurrency is bounded to `available_parallelism` (excluding callbacks
//!   blocked inside `rt::run`, which hand off to a stand-in), preventing GCD's
//!   64-thread fan-out spikes on bursty spawns.
//! - `DISPATCH_AUTORELEASE_FREQUENCY_NEVER` skips per-block `ObjC` autorelease
//!   pool setup/drain for pure-Rust async tasks.

use std::ffi::c_void;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use dispatch2::{
    DispatchAutoReleaseFrequency, DispatchQueue, DispatchQueueAttr, DispatchRetained,
};
use qos::Qos;

use super::global_queue;
use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::{Kind, Origin, Pace, RunQueue};
use crate::task::WorkerPool;

/// How long a draining callback runs before yielding its worker back to GCD.
const SLICE: Duration = Duration::from_millis(1);

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    static _dispatch_queue_attr_concurrent: DispatchQueueAttr;
}

/// Async batched lane + direct blocking lane on the runtime's `QoS` class.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    work: Arc<Lane>,
    blocking: DispatchRetained<DispatchQueue>,
    closed: AtomicBool,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let parallel = thread::available_parallelism().map_or(4, NonZeroUsize::get);
        Self {
            work: Lane::new(b.qos, parallel),
            blocking: global_queue(b.qos),
            closed: AtomicBool::new(false),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.work.push(Origin::Woken, [task]);
    }

    fn spawn(&self, task: Runnable) {
        self.work.push(Origin::Spawned, [task]);
    }

    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        self.work.push(Origin::Woken, tasks);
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
        self.work.close();
    }
}

#[derive(Debug, Default)]
struct Queue {
    tasks: RunQueue<Runnable>,
    /// Submitted callbacks that have not popped yet.
    starting: usize,
    /// Submitted callbacks that have not returned.
    live: usize,
    /// Of `live`, callbacks blocked inside a task (not counted against `parallel`).
    blocked: usize,
    closed: bool,
}

/// Private concurrent GCD queue + run queue for the async lane.
#[derive(Debug)]
struct Lane {
    queue_obj: DispatchRetained<DispatchQueue>,
    queue: Mutex<Queue>,
    parallel: usize,
}

impl Lane {
    fn new(qos: Qos, parallel: usize) -> Arc<Self> {
        // SAFETY: `_dispatch_queue_attr_concurrent` is an immutable sentinel
        // exported by libSystem.
        let concurrent = unsafe { &_dispatch_queue_attr_concurrent };
        let attr = DispatchQueueAttr::with_autorelease_frequency(
            Some(concurrent),
            DispatchAutoReleaseFrequency::NEVER,
        );
        let attr = DispatchQueueAttr::with_qos_class(Some(&attr), qos.to_dispatch(), 0);
        let queue_obj = DispatchQueue::new("rt.async", Some(&attr));
        Arc::new(Self {
            queue_obj,
            queue: Mutex::default(),
            parallel: parallel.max(1),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().expect("rt: gcd lane lock poisoned")
    }

    fn push(self: &Arc<Self>, origin: Origin, tasks: impl IntoIterator<Item = Runnable>) {
        let mut q = self.lock();
        if q.closed {
            drop(q);
            tasks.into_iter().for_each(drop);
            return;
        }
        q.tasks.push_all(tasks, origin);
        let submit = self.claim_submit(&mut q);
        drop(q);
        if submit {
            self.submit();
        }
    }

    fn claim_submit(&self, q: &mut Queue) -> bool {
        let want =
            q.tasks.wants_consumer(q.starting, Kind::Async) && q.live - q.blocked < self.parallel;
        if want {
            q.starting += 1;
            q.live += 1;
        }
        want
    }

    fn submit(self: &Arc<Self>) {
        let ctx = Arc::into_raw(Arc::clone(self)).cast_mut().cast::<c_void>();
        // SAFETY: `run_lane` reclaims the `Arc<Lane>` strong count exactly once.
        unsafe { self.queue_obj.exec_async_f(ctx, run_lane) };
    }

    fn close(&self) {
        let queued = {
            let mut q = self.lock();
            q.closed = true;
            std::mem::take(&mut q.tasks)
        };
        drop(queued);
    }
}

impl WorkerPool for Arc<Lane> {
    fn block(&self) {
        let mut q = self.lock();
        q.blocked += 1;
        let submit = self.claim_submit(&mut q);
        drop(q);
        if submit {
            self.submit();
        }
    }

    fn unblock(&self) {
        self.lock().blocked -= 1;
    }
}

extern "C" fn run_lane(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Arc::into_raw` in `Lane::submit`; GCD calls this once.
    let lane = unsafe { Arc::from_raw(ctx.cast_const().cast::<Lane>()) };
    crate::task::contain(|| {
        let mut pace = Pace::new();
        let mut q = lane.lock();
        q.starting -= 1;
        loop {
            let consumers = Kind::Async.consumers(q.live - q.blocked);
            let batch = pace.take(&mut q.tasks, consumers);
            if batch[0].is_none() {
                break;
            }
            let more = lane.claim_submit(&mut q);
            drop(q);
            if more {
                lane.submit();
            }
            let elapsed = pace.run(batch, |task| {
                crate::task::run_turn(task, Some(&lane));
            });
            q = lane.lock();
            if !q.tasks.is_empty() && elapsed >= SLICE {
                q.starting += 1;
                drop(q);
                let queue_obj = lane.queue_obj.clone();
                let raw = Arc::into_raw(lane).cast_mut().cast::<c_void>();
                // SAFETY: moves our `Arc<Lane>` strong count to the resubmitted callback.
                unsafe { queue_obj.exec_async_f(raw, run_lane) };
                return;
            }
        }
        q.live -= 1;
    });
}

extern "C" fn run_blocking(ctx: *mut c_void) {
    // SAFETY: `ctx` came from `Runnable::into_raw` in `schedule_blocking`; GCD calls this once.
    let task = unsafe { Runnable::from_raw(ctx) };
    crate::task::contain(|| task.run());
}
