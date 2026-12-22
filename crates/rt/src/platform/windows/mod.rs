//! Windows: Thread Pool scheduler and timers, `ProcessSocketNotifications`
//! socket readiness, Thread Pool waits for other kernel objects.

mod reactor;
mod slab;
mod timer;
mod tpool;
mod wait;

pub(crate) use reactor::{OsIo, OwnedIo, RawIo};
pub(crate) use timer::OsTimer;
pub(crate) use tpool::OsScheduler;
pub use wait::HandleWait;

#[cfg(all(test, not(loom)))]
mod tests;
