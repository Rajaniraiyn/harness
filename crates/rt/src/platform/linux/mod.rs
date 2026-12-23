//! Linux: lazy thread pool + epoll reactor + timerfd alarms.

mod epoll;
mod pool;
mod thread;
mod timerfd;

pub(crate) use epoll::{OsIo, OwnedIo, RawIo};
pub(crate) use pool::OsScheduler;
pub use thread::spawn_thread;
pub(crate) use timerfd::OsTimer;
