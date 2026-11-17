//! Android: ALooper park + the Linux pool, epoll reactor and timerfd driver.
//!
//! I/O and timers live on one process epoll thread rather than per-thread
//! ALoopers: pool workers never poll a looper, so fds added there would never fire.

mod looper;
mod park;
#[path = "../linux/reactor.rs"]
mod reactor;
#[path = "../work_steal.rs"]
mod steal;
#[path = "../timerfd.rs"]
mod timer;

pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use steal::{PlatformBuilder, PlatformRuntime};
pub use timer::Timer;
