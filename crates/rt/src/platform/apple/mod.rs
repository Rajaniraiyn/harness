//! Apple (macOS / iOS / …): GCD queues, timer sources and fd sources via `dispatch2`.
//!
//! Every Apple OS shares libdispatch, so one backend serves them all. The
//! runtime never touches the main queue: UI work hops there with
//! `dispatch2::DispatchQueue::main()`, and a thread parked in [`crate::run`]
//! on the main thread does not drain it.
//!
//! Ownership: GCD callbacks take an `Arc` via `Arc::into_raw`; the `extern "C"`
//! trampoline rebuilds it with `Arc::from_raw` and drops it when the block
//! returns — the same retain/release story as Foundation's `Retained`, without
//! an Objective-C++ shim.

mod gcd;
mod reactor;
mod timer;

use dispatch2::{DispatchQueue, DispatchRetained, GlobalQueueIdentifier};
use qos::Qos;

pub(crate) use gcd::OsScheduler;
pub(crate) use reactor::{OsIo, OwnedIo, RawIo};
pub(crate) use timer::OsTimer;

/// Process-global concurrent queue for `qos` (shared by tasks, timers and I/O sources).
#[inline]
fn global_queue(qos: Qos) -> DispatchRetained<DispatchQueue> {
    DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(qos.to_dispatch()))
}
