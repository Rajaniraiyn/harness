//! OS backends — apply [`crate::Qos`] through native APIs.

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_vendor = "apple")]
pub(crate) mod apple;
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub(crate) mod linux;
#[cfg(windows)]
pub(crate) mod windows;

#[cfg(target_vendor = "apple")]
pub use apple::apply;

#[cfg(windows)]
pub use windows::apply;

#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub use linux::apply;

#[cfg(target_os = "android")]
pub use android::apply;

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android"
)))]
pub fn apply(_qos: crate::Qos) -> std::io::Result<()> {
    Ok(())
}
