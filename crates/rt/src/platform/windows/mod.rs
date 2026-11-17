//! Windows: Thread Pool scheduler + timers, `WaitOnAddress` park,
//! `ProcessSocketNotifications` socket readiness.

mod park;
mod reactor;
mod timer;
mod tpool;

pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use timer::Timer;
pub use tpool::{PlatformBuilder, PlatformRuntime};

#[cfg(test)]
mod tests;
