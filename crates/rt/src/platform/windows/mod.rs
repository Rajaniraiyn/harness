//! Windows: Thread Pool scheduler and timers, `ProcessSocketNotifications`
//! socket readiness.

mod reactor;
mod timer;
mod tpool;

pub(crate) use reactor::{OsIo, OwnedIo, RawIo};
pub(crate) use timer::OsTimer;
pub(crate) use tpool::OsScheduler;

#[cfg(test)]
mod tests;
