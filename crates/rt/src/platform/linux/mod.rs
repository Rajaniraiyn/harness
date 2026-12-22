//! Linux and Android: lazy thread pool + epoll reactor + timerfd alarms.
//!
//! Android shares the kernel interfaces; I/O and timers live on one process
//! epoll thread rather than per-thread `ALooper`s.

mod epoll;
mod pool;
mod timerfd;

pub(crate) use epoll::{OsIo, OwnedIo, RawIo};
pub(crate) use pool::OsScheduler;
pub(crate) use timerfd::OsTimer;
