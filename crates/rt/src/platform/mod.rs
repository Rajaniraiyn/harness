//! OS backends behind one small, type-checked contract.
//!
//! Core (`runtime`, `task`, `time`, `io`) owns everything portable: spawn /
//! `spawn_blocking` / `JoinHandle`, the task state machine and poll budget,
//! deadline checks, early-wake re-arm, timer leeway, readiness bits and the
//! `armed` bit. Each backend provides exactly:
//!
//! - [`Scheduler`] (`OsScheduler`): two lanes that run [`Runnable`]s — async
//!   (`schedule` for woken tasks, `spawn` for new ones, `schedule_batch` for
//!   a burst of wakes under one lock; run each job with
//!   [`run_turn`](crate::task::run_turn)) and blocking (`Runnable::run`) —
//!   plus `shutdown`. A `Runnable` is one thin pointer
//!   ([`Runnable::into_raw`] / [`Runnable::from_raw`] for OS context words);
//!   core guarantees a task is queued at most once at a time. Dropping a
//!   `Runnable` instead of running it cancels the task.
//! - [`Timer`] (`OsTimer`): one OS alarm per timer [`Driver`] (process-wide,
//!   one per [`Qos`], never dropped). `arm` replaces any pending expiry with
//!   one at `now + Arm::delay`, at most [`Arm::leeway`] late; `disarm` cancels
//!   it (core calls it once no sleep is left, so an idle process gets no
//!   callback); the backend calls [`Driver::fire`] when it expires. Core keeps every sleep in the driver and
//!   re-arms on early fires, so backends need no per-sleep objects or re-check
//!   loops.
//! - [`IoSource`] (`OsIo`, `OwnedIo`, `RawIo`): take ownership of an fd /
//!   socket and register it, report events with [`RegReady::mark`] (passing
//!   the directions the OS disarmed), re-arm on [`IoSource::arm`], deregister
//!   on drop and close the object once the OS is done with it (drop never
//!   blocks). Core calls `arm` only when a
//!   poll found no readiness for a direction that is not already armed.
//!
//! Every backend applies the runtime [`Qos`] to its workers, timers and I/O
//! sources where the OS supports it. Parking is portable (`std::thread`
//! park / unpark), so there is no park seam.

use std::io;
use std::sync::Arc;

use qos::Qos;

pub(crate) use crate::io::{Interest, RegReady};
pub(crate) use crate::runtime::Builder;
pub(crate) use crate::task::Runnable;
pub(crate) use crate::time::{Arm, Driver};

/// Async + blocking lanes. Built once per runtime.
pub(crate) trait Scheduler: Send + Sync + Sized + 'static {
    /// Whether wakes from one OS callback are queued together
    /// ([`schedule_batch`](Self::schedule_batch)); `false` where every task
    /// is its own OS submission anyway, so batching would only delay wakes.
    const BATCHES: bool = true;
    /// Build from the portable [`Builder`] (plus its cfg-gated OS fields).
    fn new(builder: &Builder) -> Self;
    /// Queue a woken task on the async lane.
    fn schedule(&self, task: Runnable);
    /// Queue a new task on the async lane (behind woken ones where the backend can).
    fn spawn(&self, task: Runnable) {
        self.schedule(task);
    }
    /// Queue woken tasks on the async lane, under one lock where the backend has one.
    fn schedule_batch(&self, tasks: impl Iterator<Item = Runnable>) {
        tasks.for_each(|t| self.schedule(t));
    }
    /// Queue a task on the blocking lane (runs once, may block for long).
    fn schedule_blocking(&self, task: Runnable);
    /// Stop accepting work: drop (cancel) queued and future `Runnable`s. Never blocks.
    fn shutdown(&self);
}

/// The OS alarm of one timer [`Driver`].
pub(crate) trait Timer: Send + Sync + Sized + 'static {
    /// Disarmed; expiries call `driver.fire()` (at `qos` where the OS supports it).
    fn new(driver: &'static Driver, qos: Qos) -> Self;
    /// Replace any pending expiry. Calls are serialized by the driver.
    fn arm(&self, arm: Arm);
    /// Cancel any pending expiry (a callback already queued may still run).
    /// Serialized with `arm`.
    fn disarm(&self);
}

/// Readiness source for one fd / socket.
pub(crate) trait IoSource: Send + Sync + Sized {
    /// Own and register `io` armed for `interest`; events go to `ready`.
    fn new(io: OwnedIo, interest: Interest, ready: &Arc<RegReady>, qos: Qos) -> io::Result<Self>;
    /// The owned object's raw handle (open while `self` lives).
    fn raw(&self) -> RawIo;
    /// Re-arm for `interest` (every direction core considers armed).
    fn arm(&self, interest: Interest) -> io::Result<()>;
}

#[cfg(target_vendor = "apple")]
pub(crate) mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::*;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
compile_error!("rt: unsupported target — need Apple, Windows, Linux, or Android");
