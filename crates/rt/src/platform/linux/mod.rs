//! Linux: lazy thread pool + epoll reactor + timerfd alarms.

mod epoll;
mod pool;
mod timerfd;

pub(crate) use epoll::{OsIo, OwnedIo, RawIo};
pub(crate) use pool::OsScheduler;
pub(crate) use timerfd::OsTimer;
