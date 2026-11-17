//! Windows Thread Pool as scheduler (OS work stealing / autoscaling).
//!
//! Each runtime has two [`Lane`]s (async, blocking). A lane is one `PTP_WORK`
//! plus a FIFO of [`Runnable`]s: scheduling pushes the task and calls
//! `SubmitThreadpoolWork`, and each callback pops one task. Submissions run in
//! parallel, never fail and never allocate (the queue reuses its buffer), so a
//! wake costs one uncontended lock + one submit. Each submit leases a strong
//! count of the lane to the callback, so a lane outlives its pending callbacks.
//!
//! Pool choice: plain settings use the process default pool (no extra
//! threads; `UserInitiated`+ only raises the callback priority). Sizing knobs,
//! `Utility`/`Background`, or [`PlatformBuilder::private_pool`] get private
//! pools whose threads carry the runtime's [`Qos`] — shared threads are never
//! mutated. Blocking work then also gets its own pool so it cannot starve the
//! async ceiling; `blocking_concurrency` caps it.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use qos::Qos;
use windows_sys::Win32::System::Threading::{
    CallbackMayRunLong, CloseThreadpool, CloseThreadpoolWork, CreateThreadpool,
    CreateThreadpoolWork, GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_WORK, ProcessPowerThrottling, SetProcessInformation,
    SetThreadpoolThreadMaximum, SetThreadpoolThreadMinimum, SubmitThreadpoolWork,
    TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_PRIORITY, TP_CALLBACK_PRIORITY_HIGH,
    TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
};

use crate::runtime::Builder;
use crate::task::{self, JoinHandle, Runnable};
use crate::util::lock;

/// Windows-only runtime knobs ([`crate::os::OsBuilder`]).
#[derive(Clone, Debug, Default)]
pub struct PlatformBuilder {
    private_pool: bool,
    eco_qos: Option<bool>,
}

impl PlatformBuilder {
    /// Use private pools even with default settings (isolation from other
    /// default-pool users such as WinHTTP / COM callbacks).
    pub fn private_pool(mut self, yes: bool) -> Self {
        self.private_pool = yes;
        self
    }

    /// Process-wide power throttling, applied when the runtime is built:
    /// `true` = EcoQoS (efficiency cores / low clocks), `false` = never
    /// throttle. Unset = let the OS decide (default).
    pub fn process_eco_qos(mut self, eco: bool) -> Self {
        self.eco_qos = Some(eco);
        self
    }
}

pub struct PlatformRuntime {
    work: Arc<Lane>,
    blocking: Arc<Lane>,
    budget: u32,
}

impl PlatformRuntime {
    pub fn build(b: &Builder) -> Self {
        if let Some(eco) = b.platform.eco_qos {
            // A hint: unsupported (pre-1709) or denied just leaves the OS default.
            let _ = set_process_eco_qos(eco);
        }
        let qos = b.qos;
        let to_u32 = |n: NonZeroUsize| u32::try_from(n.get()).unwrap_or(u32::MAX);
        let min = b.worker_floor.map_or(0, to_u32);
        let max = b.worker_ceiling.or(b.concurrency_hint).map(to_u32);
        let private = b.platform.private_pool
            || min > 0
            || max.is_some()
            || matches!(qos, Qos::Utility | Qos::Background);
        // Pool creation fails only on resource exhaustion: degrade to the default pool.
        let pool = |on: bool, min, max| on.then(|| Pool::new(min, max).ok()).flatten();
        let priority = match qos {
            Qos::Background | Qos::Utility => TP_CALLBACK_PRIORITY_LOW,
            Qos::Default => TP_CALLBACK_PRIORITY_NORMAL,
            Qos::UserInitiated | Qos::UserInteractive => TP_CALLBACK_PRIORITY_HIGH,
        };
        Self {
            work: Lane::new(pool(private, min, max), priority, qos, false),
            blocking: Lane::new(
                pool(
                    private || b.blocking_concurrency.is_some(),
                    0,
                    b.blocking_concurrency.map(to_u32),
                ),
                priority,
                qos,
                true,
            ),
            budget: b.poll_budget.max(1),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let lane = Arc::clone(&self.work);
        task::spawn_with(future, self.budget, move |r| lane.push(r))
    }

    pub fn spawn_blocking<F, R>(&self, f: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let lane = Arc::clone(&self.blocking);
        task::spawn_blocking_with(f, move |r| lane.push(r))
    }

    /// Cancel queued tasks; later schedules cancel immediately. Running
    /// callbacks finish their current poll. Never blocks.
    pub fn shutdown(&self) {
        self.work.close();
        self.blocking.close();
    }

    #[cfg(test)]
    pub(super) fn is_private(&self) -> bool {
        self.work._pool.is_some()
    }
}

/// Owned `PTP_POOL`; the OS releases it once its last work object is closed.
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
        unsafe { CloseThreadpool(self.0) };
    }
}

struct Queue {
    tasks: VecDeque<Runnable>,
    closed: bool,
}

/// One work object + its run queue. Callbacks = submits = pushes.
struct Lane {
    work: PTP_WORK,
    queue: Mutex<Queue>,
    /// Applied on the callback thread; only for private-pool lanes.
    qos: Option<Qos>,
    blocking: bool,
    /// Declared after `work`: closed only after the work object.
    _pool: Option<Pool>,
}

// SAFETY: `work`/`pool` are thread-safe TP handles; the queue is locked.
unsafe impl Send for Lane {}
// SAFETY: as above.
unsafe impl Sync for Lane {}

impl Lane {
    fn new(
        pool: Option<Pool>,
        priority: TP_CALLBACK_PRIORITY,
        qos: Qos,
        blocking: bool,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            // InitializeThreadpoolEnvironment / SetThreadpoolCallbackPool /
            // SetThreadpoolCallbackPriority are header inlines: fill V3 by hand.
            let env = TP_CALLBACK_ENVIRON_V3 {
                Version: 3,
                Pool: pool.as_ref().map_or(0, |p| p.0),
                CallbackPriority: priority,
                Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
                ..Default::default()
            };
            let ctx = weak.as_ptr().cast_mut().cast::<c_void>();
            // SAFETY: `ctx` is the lane's final address; callbacks only run after
            // a submit, which requires the constructed `Arc`. `env` is copied.
            let work = unsafe { CreateThreadpoolWork(Some(run_lane), ctx, &env) };
            if work == 0 {
                // Resource exhaustion at build time; no runtime can exist.
                panic!(
                    "rt: CreateThreadpoolWork failed: {}",
                    io::Error::last_os_error()
                );
            }
            Self {
                work,
                queue: Mutex::new(Queue {
                    tasks: VecDeque::new(),
                    closed: false,
                }),
                qos: pool.as_ref().and((qos != Qos::Default).then_some(qos)),
                blocking,
                _pool: pool,
            }
        })
    }

    fn push(self: &Arc<Self>, r: Runnable) {
        let mut q = lock(&self.queue);
        if q.closed {
            drop(q);
            drop(r); // cancels the task
            return;
        }
        q.tasks.push_back(r);
        drop(q);
        // Lease one strong count to the callback this submit produces.
        let _ = Arc::into_raw(Arc::clone(self));
        // SAFETY: live work object; `run_lane` reclaims the lease.
        unsafe { SubmitThreadpoolWork(self.work) };
    }

    fn close(&self) {
        let tasks = {
            let mut q = lock(&self.queue);
            q.closed = true;
            std::mem::take(&mut q.tasks)
        };
        drop(tasks); // cancel outside the lock: drops run user code
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        // SAFETY: no submit can follow (we hold the last reference). Allowed
        // from inside this work's own callback: the OS frees it after return.
        unsafe { CloseThreadpoolWork(self.work) };
    }
}

/// # Safety
/// `ctx` is the `Lane` address; each invocation owns one strong count leased by [`Lane::push`].
unsafe extern "system" fn run_lane(instance: PTP_CALLBACK_INSTANCE, ctx: *mut c_void, _: PTP_WORK) {
    // SAFETY: per the contract above.
    let lane = unsafe { Arc::from_raw(ctx.cast::<Lane>()) };
    if lane.blocking {
        // SAFETY: `instance` is this callback's live instance.
        unsafe { CallbackMayRunLong(instance) };
    }
    if let Some(q) = lane.qos {
        // Private-pool thread: sticky, so a TLS compare after the first job.
        let _ = qos::set_current(q);
    }
    let task = lock(&lane.queue).tasks.pop_front();
    // `Runnable::run` contains panics (they resolve the JoinHandle).
    if let Some(task) = task {
        task.run();
    }
}

/// Process-wide power throttling: `true` = EcoQoS, `false` = never throttle.
fn set_process_eco_qos(eco: bool) -> io::Result<()> {
    const SPEED: u32 = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    let info = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: SPEED,
        StateMask: if eco { SPEED } else { 0 },
    };
    // SAFETY: no preconditions; returns a pseudo-handle.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `info` matches ProcessPowerThrottling's layout and size.
    let ok = unsafe {
        SetProcessInformation(
            process,
            ProcessPowerThrottling,
            (&raw const info).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
