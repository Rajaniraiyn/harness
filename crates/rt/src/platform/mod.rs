//! OS backends. Each exports the same internal contract:
//! `PlatformBuilder`, `PlatformRuntime` (`build` / `spawn` / `spawn_blocking` /
//! `shutdown`), `OsPark`, `IoRegistration` + `RawIo`, and `Timer`
//! (`new(Duration)` arms, `register(&Waker)`, `reset(Duration)`, drop cancels).

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub use apple::*;

#[cfg(all(target_os = "linux", not(target_os = "android")))]
mod linux;
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub use linux::*;

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
compile_error!("rt: unsupported target — need Apple, Windows, Linux, or Android");
