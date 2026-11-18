//! Linux and Android: lazy thread pool + epoll reactor + timerfd driver.
//!
//! Android shares the Linux kernel interfaces; I/O and timers live on one
//! process epoll thread rather than per-thread `ALooper`s (pool workers never
//! poll a looper, so fds added there would never fire).

mod epoll;
mod pool;
mod timerfd;

pub(crate) use epoll::{OsIo, OwnedIo, RawIo};
pub(crate) use pool::OsScheduler;
pub(crate) use timerfd::OsTimer;
