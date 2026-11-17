//! Windows Thread Pool as the scheduler (kernel worker factory: balancing,
//! autoscaling and blocking detection are the OS's).
//!
//! Each runtime has two [`Lane`]s (async, blocking). A lane is one `PTP_WORK`
//! plus a FIFO of thin [`Runnable`] pointers: scheduling pushes the task and
//! calls `SubmitThreadpoolWork` (one callback per submit), and each callback
//! pops one task. Measured against one `PTP_WORK` per task and
//! `TrySubmitThreadpoolCallback`, this shape is fastest for spawn and fan-out
//! wakes (no per-task TP object, no per-submit allocation) and FIFO-fair,
//! unlike an `SLIST` stack.
//!
//! Lifetime: every queued `Runnable` holds its runtime (and so this lane)
//! alive, and every pending callback has a queued `Runnable` it will pop. So a
//! callback may touch the lane until its pop; after that only the task runs.
//! Shutdown therefore never drains the queue itself — callbacks drop
//! (cancel) the tasks they pop once the lane is closed.
//!
//! Pool choice: plain settings use the process default pool (no extra
//! threads; `UserInitiated`+ only raises the callback priority). Sizing knobs,
//! `Utility`/`Background`, or `Builder::private_pool` get private pools whose
//! threads carry the runtime's [`Qos`] — shared threads are never mutated.
//! Blocking work then also gets its own pool so it cannot starve the async
//! ceiling; `blocking_concurrency` caps it.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use qos::Qos;
use windows_sys::Win32::System::Threading::{
    CallbackMayRunLong, CloseThreadpool, CloseThreadpoolWork, CreateThreadpool,
    CreateThreadpoolWork, PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_WORK, SetThreadpoolThreadMaximum,
    SetThreadpoolThreadMinimum, SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3,
    TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
};

use crate::platform::{Builder, Runnable, Scheduler};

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
    work: Box<Lane>,
    blocking: Box<Lane>,
}

impl Scheduler for OsScheduler {
    fn new(b: &Builder) -> Self {
        let qos = b.qos;
        let to_u32 = |n: NonZeroUsize| u32::try_from(n.get()).unwrap_or(u32::MAX);
        let min = b.worker_floor.map_or(0, to_u32);
        let max = b.worker_ceiling.map(to_u32);
        let private = b.private_pool
            || min > 0
            || max.is_some()
            || matches!(qos, Qos::Utility | Qos::Background);
        // Pool creation fails only on resource exhaustion: degrade to the default pool.
        let pool = |on: bool, min, max| on.then(|| Pool::new(min, max).ok()).flatten();
        let blocking_max = b.blocking_concurrency.map(to_u32);
        Self {
            work: Lane::new(pool(private, min, max), qos, LaneKind::Async),
            blocking: Lane::new(
                pool(private || blocking_max.is_some(), 0, blocking_max),
                qos,
                LaneKind::Blocking,
            ),
        }
    }

    fn schedule(&self, task: Runnable) {
        self.work.push(task);
    }

    fn schedule_blocking(&self, task: Runnable) {
        self.blocking.push(task);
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
    tasks: VecDeque<Runnable>,
    closed: bool,
}

/// One work object + its run queue. Submits = pushes = callbacks.
#[derive(Debug)]
struct Lane {
    work: PTP_WORK,
    queue: Mutex<Queue>,
    /// Applied on the callback thread; only for private-pool lanes.
    qos: Option<Qos>,
    kind: LaneKind,
    /// Declared after `work`: closed only after the work object.
    pool: Option<Pool>,
}

impl Lane {
    /// Boxed: its address is the work object's callback context.
    #[expect(
        clippy::unnecessary_box_returns,
        reason = "the heap address is the callback context and must not move"
    )]
    fn new(pool: Option<Pool>, qos: Qos, kind: LaneKind) -> Box<Self> {
        let mut lane = Box::new(Self {
            work: 0,
            queue: Mutex::default(),
            qos: pool.as_ref().and((qos != Qos::Default).then_some(qos)),
            kind,
            pool,
        });
        let env = callback_env(lane.pool.as_ref().map_or(0, |p| p.0), qos);
        let ctx = (&raw const *lane).cast_mut().cast::<c_void>();
        // SAFETY: `ctx` is the boxed lane's stable address; callbacks only run
        // after a submit (see the module's lifetime rule). `env` is copied.
        let work = unsafe { CreateThreadpoolWork(Some(run_lane), ctx, &raw const env) };
        assert!(
            work != 0,
            "rt: CreateThreadpoolWork failed: {}",
            io::Error::last_os_error()
        );
        lane.work = work;
        lane
    }

    fn push(&self, task: Runnable) {
        let mut q = self.queue.lock().expect("rt: lane lock poisoned");
        if q.closed {
            drop(q);
            drop(task); // cancels the task
            return;
        }
        q.tasks.push_back(task);
        drop(q);
        // SAFETY: live work object; `run_lane` pops the task just pushed (or an older one).
        unsafe { SubmitThreadpoolWork(self.work) };
    }

    /// Queued tasks are cancelled by their (already submitted) callbacks.
    fn close(&self) {
        self.queue.lock().expect("rt: lane lock poisoned").closed = true;
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        // SAFETY: no submit can follow (no queued task holds the runtime). Allowed
        // from inside this work's own callback: the OS frees it after return.
        unsafe { CloseThreadpoolWork(self.work) };
    }
}

/// # Safety
/// `ctx` is a live `Lane`, kept alive by the queued task this callback pops.
unsafe extern "system" fn run_lane(instance: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WORK) {
    // SAFETY: per the contract above; not used after the pop.
    let lane = unsafe { &*ctx.cast::<Lane>() };
    if lane.kind == LaneKind::Blocking {
        // SAFETY: `instance` is this callback's live instance.
        unsafe { CallbackMayRunLong(instance) };
    }
    if let Some(q) = lane.qos {
        // Private-pool thread: sticky, so a TLS compare after the first job.
        // Best-effort: failure leaves the OS default class.
        let _ = qos::set_current(q);
    }
    let (task, closed) = {
        let mut q = lane.queue.lock().expect("rt: lane lock poisoned");
        (q.tasks.pop_front(), q.closed)
    };
    // The lane may be freed from here on (by the task dropping the last runtime handle).
    match task {
        Some(task) if !closed => task.run(),
        cancelled => drop(cancelled),
    }
}
