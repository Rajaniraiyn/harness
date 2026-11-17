//! Apple (macOS/iOS/…): GCD via `dispatch2`. See [`ios`] for main-queue helpers.

mod gcd;
mod ios;
mod park;
mod reactor;
mod timer;

pub use gcd::{PlatformBuilder, PlatformRuntime};
pub use ios::{main_queue, run_on_main};
pub use park::OsPark;
pub use reactor::{IoRegistration, RawIo};
pub use timer::Timer;
