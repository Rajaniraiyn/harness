//! Apple (macOS / iOS / …): GCD queues, timer sources and fd sources via `dispatch2`.
//!
//! Every Apple OS shares libdispatch, so one backend serves them all. The
//! runtime never touches the main queue: UI work hops there with
//! `dispatch2::DispatchQueue::main()`, and a thread parked in [`crate::run`]
//! on the main thread does not drain it.
//!
//! Ownership: GCD callbacks take an `Arc` via [`arc_into_ctx`]; the `extern "C"`
//! trampoline rebuilds it with [`arc_from_ctx`] and drops it when the block
//! returns — the same retain/release story as Foundation's `Retained`, without
//! an Objective-C++ shim.

mod gcd;
mod reactor;
mod timer;

use std::ffi::c_void;
use std::sync::Arc;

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

/// Pack an `Arc<T>` for a GCD context pointer.
#[inline]
pub(super) fn arc_into_ctx<T>(arc: Arc<T>) -> *mut c_void {
    Arc::into_raw(arc).cast_mut().cast()
}

/// # Safety
/// `ctx` came from [`arc_into_ctx`] and is reclaimed exactly once.
#[inline]
pub(super) unsafe fn arc_from_ctx<T>(ctx: *mut c_void) -> Arc<T> {
    // SAFETY: caller contract — matching `arc_into_ctx`, once.
    unsafe { Arc::from_raw(ctx.cast_const().cast::<T>()) }
}

/// # Safety
/// `ctx` holds a live `Arc<T>` strong count for `'a` (not yet reclaimed).
#[inline]
pub(super) unsafe fn ctx_ref<'a, T>(ctx: *mut c_void) -> &'a T {
    // SAFETY: caller contract — Arc strong count still live.
    unsafe { &*ctx.cast_const().cast::<T>() }
}
