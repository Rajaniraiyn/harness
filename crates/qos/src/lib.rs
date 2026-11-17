//! OS-native scheduling intent (QoS) for the calling thread.
//!
//! ```
//! qos::set_current(qos::Qos::Utility).ok();
//! let _guard = qos::scoped(qos::Qos::Background); // restored on drop
//! ```
//!
//! Backends: Apple (`pthread_set_qos_class_self_np`), Windows (priority +
//! EcoQoS/HighQoS + background mode), Linux (`sched_setattr` policy + nice,
//! timer slack), Android (`setpriority` bands, timer slack).
//!
//! Consumed by `rt` for pool/queue selection. `net` stays executor-agnostic.

#![forbid(unsafe_op_in_unsafe_fn)]

mod class;
mod platform;
mod thread;

pub use class::Qos;
pub use thread::{BuilderExt, QosBuilder, QosGuard, current, scoped, set_current};
