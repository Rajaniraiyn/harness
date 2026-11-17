//! OS-native scheduling intent (QoS).
//!
//! Portable [`Qos`] + [`ThreadExt`] / [`BuilderExt`]. Backends:
//! Apple (`pthread` + `dispatch2::DispatchQoS`), Windows (priority + throttling),
//! Linux (nice / `SCHED_BATCH`), Android (`setpriority` bands).
//!
//! Consumed by `rt` for pool/queue selection. `net` stays executor-agnostic.

#![forbid(unsafe_op_in_unsafe_fn)]

mod class;
mod platform;
mod thread;

pub use class::Qos;
pub use thread::{BuilderExt, QosBuilder, QosGuard, ScopeExt, ThreadExt};

/// Apply [`Qos`] on the current thread.
#[inline]
pub fn apply(qos: Qos) -> std::io::Result<()> {
    ThreadExt::try_set_qos(&std::thread::current(), qos)
}

/// Last **requested** QoS on this thread (library view).
#[inline]
pub fn current() -> Qos {
    ThreadExt::qos(&std::thread::current())
}
