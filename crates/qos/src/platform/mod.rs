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
pub(crate) use apple::apply;

#[cfg(windows)]
pub(crate) use windows::apply;
#[cfg(windows)]
pub use windows::set_process;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::apply;

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
pub(crate) fn apply(_prev: Option<crate::Qos>, _qos: crate::Qos) -> std::io::Result<()> {
    Ok(())
}
