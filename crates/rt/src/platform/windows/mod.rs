//! Windows: Thread Pool scheduler and timers, `ProcessSocketNotifications`
//! socket readiness, parking that a kernel object can end too.

mod reactor;
mod slab;
pub(crate) mod thread;
mod timer;
mod tpool;

pub(crate) use reactor::{OsIo, OwnedIo, RawIo};
pub use thread::poll_signaled;
pub(crate) use timer::OsTimer;
pub(crate) use tpool::OsScheduler;

#[cfg(all(test, not(loom)))]
mod tests;
