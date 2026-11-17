//! Windows: Thread Pool scheduler + IOCP reactor.

mod park;
mod reactor;
mod timer;
mod tpool;

pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use timer::Timer;
pub use tpool::{PlatformBuilder, PlatformRuntime, spawn_blocking_os, spawn_os};

pub mod raw {
    pub use super::tpool::{ThreadPool, submit_work};
}
