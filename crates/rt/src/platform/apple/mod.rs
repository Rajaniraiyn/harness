//! Apple (macOS/iOS/…): GCD via `dispatch2`. See [`ios`] for main-queue helpers.

mod gcd;
mod ios;
mod park;
mod reactor;
mod timer;

pub use gcd::{
    ConcurrentQueue, PlatformBuilder, PlatformRuntime, apply_affinity_cpu, global_queue,
    spawn_blocking_os, spawn_os,
};
pub use ios::{main_queue, run_on_main};
pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use timer::Timer;

/// Escape hatch: underlying GCD types from `dispatch2`.
pub mod raw {
    pub use super::gcd::{ConcurrentQueue, apply_affinity_cpu, global_queue};
    pub use super::ios::{main_queue, run_on_main};
    pub use dispatch2::{DispatchQueue, DispatchSemaphore, DispatchSource};
}
