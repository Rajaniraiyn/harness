//! The OS stack [`Client::new`](crate::Client::new) builds.

use std::sync::Arc;

use crate::{Config, Error, Transport};

#[cfg(target_os = "linux")]
use crate::curl as stack;
#[cfg(all(windows, not(feature = "winsock")))]
use crate::winhttp as stack;
#[cfg(all(windows, feature = "winsock"))]
use crate::winsock as stack;

/// WinHTTP (Winsock with the `winsock` feature) on Windows, libcurl on Linux, URLSession on
/// Apple (U8), HttpEngine or libcurl on Android (U7).
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    Ok(Arc::new(stack::transport(config)?))
}

/// URLSession (U8) on Apple, HttpEngine or libcurl (U7) on Android.
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    let _ = config;
    todo!("U7/U8: the OS transport")
}
