//! OS-native scheduling intent (`QoS`) for the calling thread.
//!
//! ```
//! qos::set_current(qos::Qos::Utility).ok();
//! let _guard = qos::scoped(qos::Qos::Background); // restored on drop
//! ```
//!
//! Threads opt in by calling [`set_current`] first thing in their body.
//!
//! Backends: Apple (`pthread_set_qos_class_self_np`), Windows (priority +
//! EcoQoS/HighQoS + background mode), Linux (`sched_setattr` policy + nice,
//! timer slack), Android (`setpriority` bands, timer slack).

mod class;
mod platform;
mod thread;

pub use class::Qos;
#[cfg(windows)]
pub use platform::set_process;
pub use thread::{QosGuard, current, scoped, set_current};
