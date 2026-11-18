//! Windows Thread Pool as the scheduler (kernel worker factory: thread
//! creation, balancing and blocking detection are the OS's).
//!
//! Each runtime has two [`Lane`]s (async, blocking). A lane is one `PTP_WORK`
//! plus a FIFO of thin [`Runnable`] pointers. A callback drains the FIFO until
//! it is empty, so a push submits a callback only while the queue holds more
//! tasks than callbacks about to start (`starting`) and fewer than the lane's
//! `parallel` cap are live: a spawn storm costs a handful of submits, not one
//! per task, and a burst still fans out to `min(backlog, cap)` threads. The
//! async cap is the worker ceiling (default: available parallelism), not
//! counting callbacks blocked inside a task (`rt::run` in a task), so a
//! stand-in can run what they wait for. The blocking cap is
//! `blocking_concurrency` (default: none; the pool's thread maximum bounds
//! it), and its callbacks are marked `CallbackMayRunLong`. Caps live in the
//! lanes, so they hold on the default pool too (a private pool that failed
//! to build). Async callbacks run each task as a worker turn (LIFO handoff,
//! see `task`).
//!
//! Lifetime: every submit owns one strong count of the `Arc<Lane>` (the work
//! context), released when its callback returns, so a callback may touch the
//! lane after running a task that dropped the runtime. Shutdown cancels the
//! queued tasks; later pushes cancel immediately.
//!
//! Pool choice: plain settings use the process default pool (no extra
//! threads; `UserInitiated`+ only raises the callback priority). Sizing knobs,
//! `Utility`/`Background`, or `Builder::private_pool` get private pools whose
//! threads carry the runtime's [`Qos`] — shared threads are never mutated
//! (`Background` mode is entered per callback: the pool fails fast on a
//! callback that returns in it).
//! Blocking work then also gets its own pool so it cannot starve the async
//! ceiling; `blocking_concurrency` caps it.

use std::ffi::c_void;
use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use qos::Qos;
use windows_sys::Win32::System::Threading::{
    CallbackMayRunLong, CloseThreadpool, CloseThreadpoolWork, CreateThreadpool,
    CreateThreadpoolWork, PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_WORK, SetThreadpoolThreadMaximum,
    SetThreadpoolThreadMinimum, SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3,
    TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
};

use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::{Origin, Pace, Ramp, RunQueue};
use crate::task::WorkerPool;

/// How long a callback keeps draining before handing its thread back to the pool.
const SLICE: Duration = Duration::from_millis(1);

/// Callback environment on `pool` (0 = process default) at `qos`'s priority.
///
/// `InitializeThreadpoolEnvironment` / `SetThreadpoolCallbackPool` /
/// `SetThreadpoolCallbackPriority` are header inlines, so V3 is filled by hand.
pub(super) fn callback_env(pool: PTP_POOL, qos: Qos) -> TP_CALLBACK_ENVIRON_V3 {
    TP_CALLBACK_ENVIRON_V3 {
        Version: 3,
        Pool: pool,
        CallbackPriority: match qos {
            Qos::Background | Qos::Utility => TP_CALLBACK_PRIORITY_LOW,
            Qos::Default => TP_CALLBACK_PRIORITY_NORMAL,
            Qos::UserInitiated | Qos::UserInteractive => TP_CALLBACK_PRIORITY_HIGH,
        },
        Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
        ..Default::default()
    }
}

/// Async + blocking lanes over the Windows Thread Pool.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    work: Arc<Lane>,
    blocking: Arc<Lane>,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let qos = b.qos;
        let to_u32 = |n: NonZeroUsize| u32::try_from(n.get()).unwrap_or(u32::MAX);
        let min = b.worker_floor.map_or(0, to_u32);
        let private = b.private_pool
            || min > 0
            || b.worker_ceiling.is_some()
            || matches!(qos, Qos::Utility | Qos::Background);
        // Pool creation fails only on resource exhaustion: degrade to the default pool.
        let pool = |on: bool, min, max| on.then(|| Pool::new(min, max).ok()).flatten();
        let blocking_max = b.blocking_concurrency.map(to_u32);
        let parallel = b.worker_ceiling.map_or_else(
            || thread::available_parallelism().map_or(4, NonZeroUsize::get),
            NonZeroUsize::get,
        );
        // The async lane enforces the ceiling itself; an OS thread maximum
        // would starve the stand-in for a blocked worker.
        Self {
            work: Lane::new(
                pool(
                    private,
                    min.min(u32::try_from(parallel).unwrap_or(u32::MAX)),
                    None,
                ),
                qos,
                LaneKind::Async,
                parallel,
            ),
            blocking: Lane::new(
                pool(private || blocking_max.is_some(), 0, blocking_max),
                qos,
                LaneKind::Blocking,
                b.blocking_concurrency.map_or(usize::MAX, NonZeroUsize::get),
            ),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.work.push(task, Origin::Woken);
    }

    fn spawn(&self, task: Runnable) {
        self.work.push(task, Origin::Spawned);
    }

    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        self.work.push_batch(tasks);
    }

    fn schedule_blocking(&self, task: Runnable) {
        self.blocking.push(task, Origin::Spawned);
    }

    fn shutdown(&self) {
        self.work.close();
        self.blocking.close();
    }
}

#[cfg(test)]
impl OsScheduler {
    pub(super) fn is_private(&self) -> bool {
        self.work.pool.is_some()
    }

    pub(super) fn blocking_cap(&self) -> usize {
        self.blocking.parallel
    }
}

/// Owned `PTP_POOL`; the OS releases it once its last work object is closed.
#[derive(Debug)]
struct Pool(PTP_POOL);

impl Pool {
    fn new(min: u32, max: Option<u32>) -> io::Result<Self> {
        // SAFETY: reserved parameter must be null.
        let raw = unsafe { CreateThreadpool(std::ptr::null()) };
        if raw == 0 {
            return Err(io::Error::last_os_error());
        }
        let pool = Self(raw);
        let max = max.map(|m| m.max(1));
        if let Some(max) = max {
            // SAFETY: live pool owned by `pool`.
            unsafe { SetThreadpoolThreadMaximum(raw, max) };
        }
        let min = max.map_or(min, |m| min.min(m));
        // SAFETY: live pool owned by `pool`.
        if min > 0 && unsafe { SetThreadpoolThreadMinimum(raw, min) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pool)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: exclusive owner; the lane's work object was closed first.
        // Allowed from a callback of this pool (the OS frees it asynchronously).
        unsafe { CloseThreadpool(self.0) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneKind {
    Async,
    /// Callbacks may block: the pool is told so it can grow past the CPU count.
    Blocking,
}

#[derive(Debug, Default)]
struct Queue {
    tasks: RunQueue<Runnable>,
    /// Submitted callbacks that have not popped yet.
    starting: usize,
    /// Submitted callbacks that have not returned.
    live: usize,
    /// Of `live`, callbacks blocked inside a task (not counted against the cap).
    blocked: usize,
    closed: bool,
}

/// One work object + its run queue.
#[derive(Debug)]
struct Lane {
    work: PTP_WORK,
    queue: Mutex<Queue>,
    /// Max live callbacks.
    parallel: usize,
    /// Applied on the callback thread; only for private-pool lanes.
    qos: Option<Qos>,
    kind: LaneKind,
    /// Closed after the work object (see `Drop`).
    pool: Option<Pool>,
}

impl Lane {
    fn new(pool: Option<Pool>, qos: Qos, kind: LaneKind, parallel: usize) -> Arc<Self> {
        let env = callback_env(pool.as_ref().map_or(0, |p| p.0), qos);
        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            // SAFETY: the context is the lane's `Arc` address; each callback
            // borrows it under the strong count its submit took. `env` is copied.
            let work = unsafe {
                CreateThreadpoolWork(
                    Some(run_lane),
                    weak.as_ptr().cast_mut().cast(),
                    &raw const env,
                )
            };
            assert!(
                work != 0,
                "rt: CreateThreadpoolWork failed: {}",
                io::Error::last_os_error()
            );
            Self {
                work,
                queue: Mutex::default(),
                parallel: parallel.max(1),
                qos: pool.as_ref().and((qos != Qos::Default).then_some(qos)),
                kind,
                pool,
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().expect("rt: lane lock poisoned")
    }

    fn push(self: &Arc<Self>, task: Runnable, origin: Origin) {
        let mut q = self.lock();
        if q.closed {
            drop(q);
            drop(task); // cancels the task
            return;
        }
        q.tasks.push(task, origin);
        let submit = self.claim_submit(&mut q);
        drop(q);
        if submit {
            self.submit();
        }
    }

    /// [`push`](Self::push) woken tasks under one lock.
    fn push_batch(self: &Arc<Self>, tasks: impl Iterator<Item = Runnable>) {
        let mut q = self.lock();
        if q.closed {
            drop(q);
            tasks.for_each(drop); // cancels the tasks, outside the lock
            return;
        }
        tasks.for_each(|t| q.tasks.push(t, Origin::Woken));
        let submit = self.claim_submit(&mut q);
        drop(q);
        if submit {
            self.submit();
        }
    }

    /// Whether queued work needs one more callback ([`Ramp`]); if so, counts it.
    fn claim_submit(&self, q: &mut Queue) -> bool {
        let ramp = match self.kind {
            LaneKind::Async => Ramp::Chain,
            LaneKind::Blocking => Ramp::PerJob,
        };
        let want = q.tasks.wants_consumer(q.starting, ramp) && q.live - q.blocked < self.parallel;
        if want {
            q.starting += 1;
            q.live += 1;
        }
        want
    }

    /// Submit a callback claimed by [`claim_submit`](Self::claim_submit).
    fn submit(self: &Arc<Self>) {
        // The callback releases this count.
        let _ = Arc::into_raw(Arc::clone(self));
        // SAFETY: live work object.
        unsafe { SubmitThreadpoolWork(self.work) };
    }

    fn close(&self) {
        let queued = {
            let mut q = self.lock();
            q.closed = true;
            std::mem::take(&mut q.tasks)
        };
        drop(queued); // cancel outside the lock: task drops may re-enter `push`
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

impl Drop for Lane {
    fn drop(&mut self) {
        // SAFETY: no callback holds the lane any more. Allowed from inside this
        // work's own callback: the OS frees it after return.
        unsafe { CloseThreadpoolWork(self.work) };
        drop(self.pool.take());
    }
}

/// # Safety
/// `ctx` is an `Arc<Lane>` address with one strong count owned by this callback.
unsafe extern "system" fn run_lane(instance: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WORK) {
    // SAFETY: per the contract above.
    let lane = unsafe { Arc::from_raw(ctx.cast_const().cast::<Lane>()) };
    let work = lane.work;
    if lane.kind == LaneKind::Blocking {
        // SAFETY: `instance` is this callback's live instance.
        unsafe { CallbackMayRunLong(instance) };
    }
    // Background mode must not outlive the callback: the pool fails the
    // process fast (0xC0000720) when a callback returns with its thread still
    // in it. So it is entered per callback (a callback drains many tasks).
    let _background = (lane.qos == Some(Qos::Background)).then(|| qos::scoped(Qos::Background));
    if let Some(q) = lane.qos.filter(|&q| q != Qos::Background) {
        // Private-pool thread: sticky, so a TLS compare after the first job.
        // Best-effort: failure leaves the OS default class.
        let _ = qos::set_current(q);
    }
    let mut pace = Pace::new();
    let mut q = lane.lock();
    q.starting -= 1;
    loop {
        // A fair share among the callbacks live now (not the cap: a backlog
        // that only two threads drain is split two ways); blocking lanes take
        // one job at a time.
        let consumers = match lane.kind {
            LaneKind::Async => q.live - q.blocked,
            LaneKind::Blocking => usize::MAX,
        };
        let batch = pace.take(&mut q.tasks, consumers);
        if batch[0].is_none() {
            break;
        }
        let more = lane.claim_submit(&mut q);
        drop(q);
        if more {
            lane.submit();
        }
        let mut n = 0;
        for task in batch.into_iter().flatten() {
            n += 1;
            match lane.kind {
                LaneKind::Async => crate::task::run_turn(task, Some(&lane)),
                LaneKind::Blocking => task.run(),
            }
        }
        let elapsed = pace.ran(n);
        q = lane.lock();
        if !q.tasks.is_empty() && elapsed >= SLICE {
            // Hand the thread back so the pool interleaves its other callbacks
            // (timers, I/O); our submit count moves to the resubmit.
            q.starting += 1;
            drop(q);
            let _ = Arc::into_raw(lane);
            // SAFETY: live work object (kept alive by the count just moved).
            return unsafe { SubmitThreadpoolWork(work) };
        }
    }
    q.live -= 1;
}
