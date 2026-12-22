//! Windows Thread Pool as the scheduler (kernel worker factory: thread
//! creation, balancing and blocking detection are the OS's).
//!
//! Each runtime has two [`Lane`]s (async, blocking). A lane is one `PTP_WORK`
//! plus a [`LaneState`] (its run queue). A callback drains the queue until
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
//! Pool choice: the async lane always has a private pool. The process
//! default pool also runs the OS's own work items (`WinHTTP`'s proxy
//! resolution, RPC, Winsock completions); a task blocked inside an OS call
//! that waits on one of those (`WinHttpSendRequest` holds a lock across its
//! auto-proxy work item) would otherwise sit on the very threads that item
//! needs, and the default pool adds threads slowly: 64 concurrent first
//! requests stalled 1-2 s. Private threads carry the runtime's [`Qos`].
//! Shared threads are never mutated: on them `UserInitiated`+ only raises
//! the callback priority. `Background` mode is entered per callback (the
//! pool fails fast on a callback that returns in it). The blocking lane stays on the
//! default pool (its callbacks are `CallbackMayRunLong`, so the pool adds a
//! thread for them) unless `Utility`/`Background` threads must carry the
//! class or `blocking_concurrency` caps it.
//!
//! Known cost: a pool worker is released without the priority boost a thread
//! woken from its own wait gets, so while other processes keep every core busy
//! at normal priority a submit waits for a quantum (`examples/wake_latency.rs`
//! with `load` beside it: submit to callback p50 3 ms, 38% of socket wakes
//! over 5 ms; a thread parked on a condition variable p50 7 µs, worst 38 µs).
//! On an idle machine the two are within each other's spread. So a task
//! woken by socket readiness runs on the port waiter that dequeued the
//! notification when it can (`reactor.rs`), and only the rest of a readiness
//! burst comes here. Our own parked threads as the whole async lane (the
//! Linux lane, `LaneState::run_thread`) were measured and rejected: `fanout`
//! ×2.9 cycles/op and ×3.3 peak RSS, `timers` ×1.9, Winsock sequential
//! requests ×1.2 and 64-way ×1.45 cycles/op; as a separate readiness lane,
//! Winsock requests +8–15% cycles (one more hop per wake).

use std::ffi::c_void;
use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;

use qos::Qos;
use windows_sys::Win32::System::Threading::{
    CallbackMayRunLong, CloseThreadpool, CloseThreadpoolWork, CreateThreadpool,
    CreateThreadpoolWork, PTP_CALLBACK_INSTANCE, PTP_POOL, PTP_WORK, SetThreadpoolThreadMaximum,
    SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_PRIORITY_HIGH,
    TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
};

use crate::platform::{Builder, Runnable, Scheduler};
use crate::queue::lane::{LaneState, Submit};
use crate::queue::{Kind, Origin};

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
    type Work = Lane;

    fn new(b: &Builder) -> Self {
        let qos = b.qos;
        let to_u32 = |n: NonZeroUsize| u32::try_from(n.get()).unwrap_or(u32::MAX);
        let low = matches!(qos, Qos::Utility | Qos::Background);
        // Pool creation fails only on resource exhaustion: degrade to the default pool.
        let pool = |on: bool, max| on.then(|| Pool::new(max).ok()).flatten();
        let blocking_max = b.blocking_concurrency.map(to_u32);
        // The async lane enforces the ceiling itself; an OS thread maximum
        // would starve the stand-in for a blocked worker.
        Self {
            work: Lane::new(pool(true, None), qos, Kind::Async, b.workers()),
            blocking: Lane::new(
                pool(low || blocking_max.is_some(), blocking_max),
                qos,
                Kind::Blocking,
                b.blocking_concurrency.map_or(usize::MAX, NonZeroUsize::get),
            ),
        }
    }

    fn work(&self) -> &Arc<Lane> {
        &self.work
    }

    fn schedule_blocking(&self, task: Runnable) {
        LaneState::push(&self.blocking, Origin::Spawned, [task]);
    }

    fn shutdown(&self) {
        self.work.state.close();
        self.blocking.state.close();
    }
}

#[cfg(test)]
impl OsScheduler {
    pub(super) fn is_private(&self) -> bool {
        self.work.pool.is_some()
    }

    pub(super) fn blocking_cap(&self) -> usize {
        self.blocking.state.parallel()
    }
}

/// Owned `PTP_POOL`; the OS releases it once its last work object is closed.
#[derive(Debug)]
struct Pool(PTP_POOL);

impl Pool {
    fn new(max: Option<u32>) -> io::Result<Self> {
        // SAFETY: reserved parameter must be null.
        let raw = unsafe { CreateThreadpool(std::ptr::null()) };
        if raw == 0 {
            return Err(io::Error::last_os_error());
        }
        if let Some(max) = max {
            // SAFETY: live pool, owned from here on.
            unsafe { SetThreadpoolThreadMaximum(raw, max.max(1)) };
        }
        Ok(Self(raw))
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: exclusive owner; the lane's work object was closed first.
        // Allowed from a callback of this pool (the OS frees it asynchronously).
        unsafe { CloseThreadpool(self.0) };
    }
}

/// One work object + shared lane state.
#[derive(Debug)]
pub(crate) struct Lane {
    work: PTP_WORK,
    state: LaneState,
    /// Applied on the callback thread; only for private-pool lanes.
    qos: Option<Qos>,
    /// Closed after the work object (see `Drop`).
    pool: Option<Pool>,
}

impl Lane {
    fn new(pool: Option<Pool>, qos: Qos, kind: Kind, parallel: usize) -> Arc<Self> {
        Arc::new_cyclic(|lane: &std::sync::Weak<Self>| {
            let env = callback_env(pool.as_ref().map_or(0, |p| p.0), qos);
            // The work context is the address `submit`'s `Arc::into_raw`
            // hands each callback.
            let ctx = lane.as_ptr().cast_mut().cast();
            // SAFETY: callbacks run only after a submit, which leaks a strong
            // count of this address for them. `env` is copied.
            let work = unsafe { CreateThreadpoolWork(Some(run_lane), ctx, &raw const env) };
            assert!(
                work != 0,
                "rt: CreateThreadpoolWork failed: {}",
                io::Error::last_os_error()
            );
            Self {
                work,
                state: LaneState::new(kind, parallel),
                qos: pool.as_ref().and((qos != Qos::Default).then_some(qos)),
                pool,
            }
        })
    }
}

impl Submit for Lane {
    fn state(&self) -> &LaneState {
        &self.state
    }

    fn submit(self: &Arc<Self>) {
        // The callback releases this count.
        let _ = Arc::into_raw(Arc::clone(self));
        // SAFETY: live work object.
        unsafe { SubmitThreadpoolWork(self.work) };
    }

    fn resubmit(self: Arc<Self>) {
        let work = self.work;
        let _ = Arc::into_raw(self);
        // SAFETY: live work object (kept alive by the count just moved).
        unsafe { SubmitThreadpoolWork(work) };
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
    // Blocking callbacks are marked so the pool can grow past the CPU count.
    if lane.state.kind() == Kind::Blocking {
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
    // No unwind may cross this non-unwinding ABI; a panic in the lane
    // machinery itself (task panics are caught per poll) ends this consumer
    // (its `Live` retires) but not the process.
    crate::task::contain(|| LaneState::drain(lane));
}
