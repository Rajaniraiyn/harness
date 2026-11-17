//! Linux: thin steal pool + epoll (io_uring-ready seam). Not used on Android.

mod park;
mod reactor;
mod timer;

#[path = "../work_steal.rs"]
mod steal;

pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use steal::{PlatformBuilder, PlatformRuntime, spawn_blocking_os, spawn_os};
pub use timer::Timer;

pub mod raw {
    pub use super::steal::{StealPool, pool_stats};
}
