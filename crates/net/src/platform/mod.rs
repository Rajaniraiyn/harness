//! The platform backends, each a [`Transport`]: libcurl (Linux), `WinHTTP`
//! (Windows), `NSURLSession` (Apple). Other targets get a transport that
//! answers [`NetError::Unsupported`] (a custom transport still works).

use std::sync::Arc;

use crate::NetError;
use crate::options::ClientOptions;
use crate::transport::Transport;

#[cfg(all(target_os = "linux", not(kani)))]
mod curl;

#[cfg(all(windows, not(kani)))]
mod windows;
#[cfg(all(windows, not(kani)))]
pub(crate) use windows::watch_network;
#[cfg(all(windows, kani))]
pub(crate) fn watch_network() {}

#[cfg(all(target_vendor = "apple", not(kani)))]
mod apple;

mod unsupported;

/// The Apple backend's pure mapping, tested on every host.
#[cfg(all(test, not(target_vendor = "apple")))]
#[path = "apple/map.rs"]
mod apple_map;

/// The WinHTTP backend's pure logic, tested on every host.
#[cfg(all(test, not(windows)))]
#[path = "windows/logic.rs"]
mod winlogic;

/// The platform transport for `options` (lazy: no thread, session or
/// handle until the first request).
///
/// # Errors
/// An option the stack cannot honour. A missing stack (no libcurl) fails
/// the first request instead.
#[cfg_attr(
    target_os = "linux",
    expect(
        clippy::unnecessary_wraps,
        reason = "the other stacks can refuse an option"
    )
)]
pub(crate) fn open(options: &Arc<ClientOptions>) -> Result<Arc<dyn Transport>, NetError> {
    #[cfg(all(target_os = "linux", not(kani)))]
    return Ok(Arc::new(curl::Curl::open(options)));
    #[cfg(all(windows, not(kani)))]
    return windows::WinHttp::open(options).map(|t| Arc::new(t) as Arc<dyn Transport>);
    #[cfg(all(target_vendor = "apple", not(kani)))]
    return apple::Session::open(options).map(|t| Arc::new(t) as Arc<dyn Transport>);
    #[cfg(not(all(any(target_os = "linux", windows, target_vendor = "apple"), not(kani))))]
    {
        let _ = options;
        Ok(Arc::new(unsupported::Unsupported))
    }
}
