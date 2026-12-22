//! Per-thread scheduling intent mapped to each OS.
//!
//! ```
//! qos::set_current(qos::Qos::Utility).ok();
//! let _guard = qos::scoped(qos::Qos::Background); // restored on drop
//! ```
//!
//! Backends: Apple (`pthread_set_qos_class_self_np`), Windows (thread
//! priority + EcoQoS/HighQoS power throttling + background mode), Linux
//! (`sched_setattr` policy, nice and uclamp + timer slack), Android
//! (`setpriority` bands + timer slack). Other targets: a no-op.
//!
//! On Linux and Android `spawn` is how every worker thread starts: signals
//! sent to the process then reach only the main thread, which owns the
//! terminal.

mod class;
mod platform;
mod thread;

pub use class::Qos;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use platform::spawn;
pub use thread::{QosGuard, current, scoped, set_current};
