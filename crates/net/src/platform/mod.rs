//! OS backends — cfg-selected concrete types (no dyn Transport).
//!
//! | Target | Primitive | Avoid |
//! |--------|-----------|--------|
//! | Apple | `NSURLSession` + GCD serial queue | `NSURLConnection`, rustls |
//! | Windows | WinHTTP (async-capable API) | WinInet |
//! | Linux | `libcurl.so` via `dlopen` | static curl / rustls |
//! | Android | JNI → HttpEngine / Play Cronet | dlopen private APEX libs |
//!
//! `unsafe` stays inside FFI. Public crate API is safe.

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{PlatformClient, PlatformWebSocket};

#[cfg(all(windows, not(target_vendor = "apple")))]
mod windows;
#[cfg(all(windows, not(target_vendor = "apple")))]
pub(crate) use windows::{PlatformClient, PlatformWebSocket};

#[cfg(all(target_os = "linux", not(target_os = "android")))]
mod linux;
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub(crate) use linux::{PlatformClient, PlatformWebSocket};

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{PlatformClient, PlatformWebSocket};

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android",
)))]
compile_error!("net: unsupported target");
