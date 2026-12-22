//! The core owns task state, timer deadlines and sticky readiness; backends
//! implement [`Scheduler`], [`Timer`] and [`IoSource`].
//!
//! Contract:
//! - The scheduler queues a task at most once; dropping a [`Runnable`]
//!   cancels it. Async jobs run with [`run_turn`](crate::task::run_turn),
//!   blocking jobs with [`Runnable::run`]. `shutdown` never blocks and drops
//!   (cancels) queued and later `Runnable`s.
//! - One alarm serves each process-wide timer [`Driver`]; on expiry the
//!   backend calls [`Driver::fire`] (inside [`crate::os_callback`]-like
//!   containment), which re-arms early fires.
//! - I/O backends own the descriptor, report readiness and disarmed
//!   directions through [`RegReady::mark`], and close the descriptor only
//!   once the OS has stopped using it. Drop must never wait.
//! - Backends apply the runtime's [`Qos`] to workers, timers and I/O where
//!   the OS supports it.

use std::io;
use std::sync::Arc;

use qos::Qos;

pub(crate) use crate::io::{Interest, RegReady};
use crate::queue::Origin;
use crate::queue::lane::{LaneState, Submit};
pub(crate) use crate::runtime::Builder;
pub(crate) use crate::task::Runnable;
pub(crate) use crate::time::{Arm, Driver};

/// Async + blocking lanes, built once per runtime. The async lane is a
/// [`LaneState`] lane on every backend; the blocking lane is the backend's.
pub(crate) trait Scheduler: Send + Sync + Sized + 'static {
    /// The async lane's type.
    type Work: Submit;
    /// Build from the portable [`Builder`].
    fn new(builder: &Builder) -> Self;
    /// The async lane.
    fn work(&self) -> &Arc<Self::Work>;
    /// Queue a woken task on the async lane.
    fn schedule(&self, task: Runnable) {
        LaneState::push(self.work(), Origin::Woken, [task]);
    }
    /// Queue a new task on the async lane (behind woken ones).
    fn spawn(&self, task: Runnable) {
        LaneState::push(self.work(), Origin::Spawned, [task]);
    }
    /// Queue woken tasks on the async lane under one lock.
    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        LaneState::push(self.work(), Origin::Woken, tasks);
    }
    /// Queue a task on the blocking lane (runs once, may block for long).
    fn schedule_blocking(&self, task: Runnable);
    /// Stop accepting work: drop (cancel) queued and future `Runnable`s. Never blocks.
    fn shutdown(&self);
}

/// The OS alarm of one timer [`Driver`].
pub(crate) trait Timer: Send + Sync + Sized + 'static {
    /// Disarmed; expiries call `driver.fire()` (at `qos` where supported).
    fn new(driver: &'static Driver<Self>, qos: Qos) -> Self;
    /// Replace any pending expiry. Calls are serialized by the driver.
    fn arm(&self, arm: Arm);
    /// Cancel any pending expiry (a callback already queued may still run).
    fn disarm(&self);
}

/// Readiness source for one fd / socket.
pub(crate) trait IoSource: Send + Sync + Sized {
    /// Own and register `io` armed for `interest`; events go to `ready`.
    fn new(io: OwnedIo, interest: Interest, ready: &Arc<RegReady>, qos: Qos) -> io::Result<Self>;
    /// The owned object's raw handle (open while `self` lives).
    fn raw(&self) -> RawIo;
    /// Re-arm for `interest` (every direction the core considers armed).
    fn arm(&self, interest: Interest) -> io::Result<()>;
}

#[cfg(target_vendor = "apple")]
pub(crate) mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
compile_error!("rt: unsupported target (need Apple, Windows, Linux or Android)");
