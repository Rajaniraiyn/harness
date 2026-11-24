//! The OS stack [`Client::new`](crate::Client::new) builds.

use std::sync::Arc;

use crate::{Config, Error, Transport};

#[cfg(target_os = "linux")]
use crate::curl as stack;
#[cfg(all(windows, not(feature = "winsock")))]
use crate::winhttp as stack;
#[cfg(all(windows, feature = "winsock"))]
use crate::winsock as stack;

/// WinHTTP (Winsock with the `winsock` feature) on Windows, libcurl on Linux.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    Ok(Arc::new(stack::transport(config)?))
}

/// HttpEngine when the app registered a host, else libcurl (Termux).
#[cfg(target_os = "android")]
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    crate::android::transport(config)
}

/// URLSession on Apple (U8).
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
#[expect(clippy::todo, reason = "U8 runs on the Mac machine")]
pub(crate) fn transport(config: &Config) -> Result<Arc<dyn Transport>, Error> {
    let _ = config;
    todo!("U8: the OS transport")
}
