//! OS backends: `apply(prev, next)` sets [`crate::Qos`] on the calling
//! thread. `prev` is the class the last change applied (`None`: inherited,
//! or a change failed partway) so a backend can undo modal state such as
//! Windows background mode.

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_vendor = "apple")]
pub(crate) use apple::apply;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::apply;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::spawn;
#[cfg(windows)]
pub(crate) use windows::apply;

/// Unsupported target: scheduling intent is a no-op.
#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
pub(crate) fn apply(_prev: Option<crate::Qos>, _qos: crate::Qos) -> std::io::Result<()> {
    Ok(())
}
