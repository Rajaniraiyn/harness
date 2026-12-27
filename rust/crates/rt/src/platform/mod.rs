//! The core owns task state, timer deadlines and sticky readiness; backends
//! implement [`Scheduler`], [`Timer`] and [`IoSource`].
//!
//! Contract:
//! - The scheduler queues a task at most once; dropping a [`Runnable`]
//!   cancels it. Async jobs run with [`run_turn`](crate::task::run_turn),
//!   blocking jobs with [`Runnable::run`].
//! - One alarm serves the process-wide timer [`Driver`]; on expiry the
//!   backend calls [`Driver::fire`] (inside [`crate::os_callback`]-like
//!   containment), which re-arms early fires.
//! - I/O backends own the descriptor, report readiness and disarmed
//!   directions through [`RegReady::mark`], and close the descriptor only
//!   once the OS has stopped using it. Drop must never wait.

use std::io;
use std::sync::Arc;

pub(crate) use crate::io::{Interest, RegReady};
use crate::queue::Origin;
use crate::queue::lane::{LaneState, Submit};
pub(crate) use crate::task::Runnable;
pub(crate) use crate::time::{Arm, Driver};

/// Async + blocking lanes, built once and kept for the process's life. The
/// async lane is a [`LaneState`] lane on every backend; the blocking lane is
/// the backend's.
pub(crate) trait Scheduler: Send + Sync + Sized + 'static {
    /// The async lane's type.
    type Work: Submit;
    /// With at most `workers` async workers (none started yet).
    fn new(workers: usize) -> Self;
    /// The async lane.
    fn work(&'static self) -> &'static Self::Work;
    /// Queue a woken task on the async lane.
    fn schedule(&'static self, task: Runnable) {
        self.schedule_batch(Some(task), Vec::new());
    }
    /// Queue a new task on the async lane (behind woken ones).
    fn spawn(&'static self, task: Runnable) {
        LaneState::push(self.work(), Origin::Spawned, Some(task), Vec::new());
    }
    /// Queue woken tasks on the async lane under one lock.
    fn schedule_batch(&'static self, first: Option<Runnable>, rest: Vec<Runnable>) {
        LaneState::push(self.work(), Origin::Woken, first, rest);
    }
    /// Queue a task on the blocking lane (runs once, may block for long).
    fn schedule_blocking(&'static self, task: Runnable);
}

/// The OS alarm of the timer [`Driver`].
pub(crate) trait Timer: Send + Sync + Sized + 'static {
    /// Disarmed; expiries call `driver.fire()`.
    fn new(driver: &'static Driver<Self>) -> Self;
    /// Replace any pending expiry. Calls are serialized by the driver.
    fn arm(&self, arm: Arm);
}

/// Readiness source for one fd / socket.
pub(crate) trait IoSource: Send + Sync + Sized {
    /// Own and register `io` armed for `interest`; events go to `ready`.
    fn new(io: OwnedIo, interest: Interest, ready: &Arc<RegReady>) -> io::Result<Self>;
    /// The owned object's raw handle (open while `self` lives).
    fn raw(&self) -> RawIo;
    /// Re-arm for `interest` (every direction the core considers armed).
    fn arm(&self, interest: Interest) -> io::Result<()>;
}

#[cfg(target_vendor = "apple")]
pub(crate) mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{OsIo, OsScheduler, OsTimer, OwnedIo, RawIo};

#[cfg(not(any(target_vendor = "apple", windows, target_os = "linux")))]
compile_error!("rt: unsupported target (need Apple, Windows or Linux)");
