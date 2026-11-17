//! OS backends — `apply(prev, next)` sets [`crate::Qos`] on the calling thread
//! through native APIs. `prev` is the last successfully applied class (`None` =
//! unknown/inherited) so backends can undo modal state such as Windows
//! background mode.

#[cfg(target_vendor = "apple")]
pub(crate) mod apple;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_vendor = "apple")]
pub use apple::apply;

#[cfg(windows)]
pub use windows::apply;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::apply;

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
pub fn apply(_prev: Option<crate::Qos>, _qos: crate::Qos) -> std::io::Result<()> {
    Ok(())
}
