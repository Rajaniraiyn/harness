//! OS backends — cfg-selected concrete types (no dyn Transport).
//!
//! | Target | Primitive |
//! |--------|-----------|
//! | Apple | `NSURLSession` + delegate `NSOperationQueue` |
//! | Windows | WinHTTP (async) |
//! | Linux | `libcurl.so` via `dlopen` (one multi handle + reactor thread) |
//! | Android | JNI → HttpEngine `UrlRequest` (DEX shim) / `HttpURLConnection` |
//!
//! Every backend exposes `PlatformClient { new, send, connect_ws }` and
//! `PlatformWebSocket { send, recv, close }`, and installs a
//! [`crate::reactor::BodyControl`] per transfer for pause/resume/cancel.
//! `unsafe` stays inside FFI. Public crate API is safe.

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{PlatformClient, PlatformWebSocket};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{PlatformClient, PlatformWebSocket};

#[cfg(all(target_os = "linux", not(target_os = "android")))]
mod linux;
#[cfg(all(target_os = "linux", not(target_os = "android")))]
pub(crate) use linux::{PlatformClient, PlatformWebSocket};

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{PlatformClient, PlatformWebSocket};

#[cfg(not(any(
    target_vendor = "apple",
    windows,
    target_os = "linux",
    target_os = "android",
)))]
compile_error!("net: unsupported target");
