//! Windows Thread Pool as the scheduler (kernel worker factory: thread
//! creation, balancing and blocking detection are the OS's).
//!
//! There are two [`Lane`]s (async, blocking). A lane is one `PTP_WORK`
//! plus a [`LaneState`] (its run queue). A callback drains the queue until
//! it is empty, so a push submits a callback only while the queue holds more
//! tasks than callbacks about to start (`starting`) and fewer than the lane's
//! `parallel` cap are live: a spawn storm costs a handful of submits, not one
//! per task, and a burst still fans out to `min(backlog, cap)` threads. The
//! async cap is the CPUs there are, not counting callbacks blocked inside a task (`rt::run` in a task), so a
//! stand-in can run what they wait for. The blocking lane has
//! none (the pool's thread maximum bounds it), and its callbacks are marked
//! `CallbackMayRunLong`. The cap lives in the lane, so it holds on the
//! default pool too (a pool of our own that failed to build). Async callbacks run each task as a worker turn (LIFO handoff,
//! see `task`).
//!
//! Lifetime: lanes, work objects and pool are the process's, so a callback
//! needs no count of anything.
//!
//! Pool choice: the async lane has a pool of its own. The process
//! default pool also runs the OS's own work items (`WinHTTP`'s proxy
//! resolution, RPC, Winsock completions); a task blocked inside an OS call
//! that waits on one of those (`WinHttpSendRequest` holds a lock across its
//! auto-proxy work item) would otherwise sit on the very threads that item
//! needs, and the default pool adds threads slowly: 64 concurrent first
//! requests stalled 1-2 s. The blocking lane stays on the
//! default pool (its callbacks are `CallbackMayRunLong`, so the pool adds a
//! thread for them).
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

use windows_sys::Win32::System::Threading::{
    CallbackMayRunLong, CreateThreadpool, CreateThreadpoolWork, PTP_CALLBACK_INSTANCE, PTP_POOL,
    PTP_WORK, PTP_WORK_CALLBACK, SubmitThreadpoolWork, TP_CALLBACK_ENVIRON_V3,
    TP_CALLBACK_PRIORITY, TP_CALLBACK_PRIORITY_NORMAL,
};

use crate::platform::{Runnable, Scheduler};
use crate::queue::lane::{LaneState, Submit};
use crate::queue::{Kind, Origin};

/// Callback environment on `pool` (0 = process default) at `priority`.
///
/// `InitializeThreadpoolEnvironment` / `SetThreadpoolCallbackPool` /
/// `SetThreadpoolCallbackPriority` are header inlines, so V3 is filled by hand.
pub(super) fn callback_env(
    pool: PTP_POOL,
    priority: TP_CALLBACK_PRIORITY,
) -> TP_CALLBACK_ENVIRON_V3 {
    TP_CALLBACK_ENVIRON_V3 {
        Version: 3,
        Pool: pool,
        CallbackPriority: priority,
        Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
        ..Default::default()
    }
}

/// Async + blocking lanes over the Windows Thread Pool.
#[derive(Debug)]
pub(crate) struct OsScheduler {
    work: Lane,
    blocking: Lane,
}

impl Scheduler for OsScheduler {
    type Work = Lane;

    fn new(workers: usize) -> Self {
        // SAFETY: reserved parameter must be null. Fails (0) only on resource
        // exhaustion: that is the default pool. The lane enforces the cap; an
        // OS thread maximum would starve the stand-in for a blocked worker.
        let pool = unsafe { CreateThreadpool(std::ptr::null()) };
        Self {
            work: Lane::new(pool, Kind::Async, workers),
            blocking: Lane::new(0, Kind::Blocking, usize::MAX),
        }
    }

    fn work(&'static self) -> &'static Lane {
        &self.work
    }

    fn schedule_blocking(&'static self, task: Runnable) {
        LaneState::push(&self.blocking, Origin::Spawned, Some(task), Vec::new());
    }
}

/// One work object + shared lane state.
#[derive(Debug)]
pub(crate) struct Lane {
    work: PTP_WORK,
    state: LaneState,
}

impl Lane {
    fn new(pool: PTP_POOL, kind: Kind, parallel: usize) -> Self {
        let env = callback_env(pool, TP_CALLBACK_PRIORITY_NORMAL);
        let run: PTP_WORK_CALLBACK = match kind {
            Kind::Async => Some(run_async),
            Kind::Blocking => Some(run_blocking),
        };
        // SAFETY: the callbacks take no context; `env` is copied.
        let work = unsafe { CreateThreadpoolWork(run, std::ptr::null_mut(), &raw const env) };
        assert!(
            work != 0,
            "rt: CreateThreadpoolWork failed: {}",
            io::Error::last_os_error()
        );
        Self {
            work,
            state: LaneState::new(kind, parallel),
        }
    }
}

impl Submit for Lane {
    fn state(&self) -> &LaneState {
        &self.state
    }

    fn submit(&'static self) {
        // SAFETY: a work object that is never closed.
        unsafe { SubmitThreadpoolWork(self.work) };
    }
}

// No unwind may cross this non-unwinding ABI; a panic in the lane machinery
// itself (task panics are caught per poll) ends this consumer (its `Live`
// retires) but not the process.
unsafe extern "system" fn run_async(_: PTP_CALLBACK_INSTANCE, _: *mut c_void, _: PTP_WORK) {
    crate::task::contain(|| LaneState::drain(&crate::runtime::sched().work));
}

unsafe extern "system" fn run_blocking(
    instance: PTP_CALLBACK_INSTANCE,
    _: *mut c_void,
    _: PTP_WORK,
) {
    // So that the pool can grow past the CPU count.
    // SAFETY: `instance` is this callback's live instance.
    unsafe { CallbackMayRunLong(instance) };
    crate::task::contain(|| LaneState::drain(&crate::runtime::sched().blocking));
}
