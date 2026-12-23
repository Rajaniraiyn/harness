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

#[cfg(all(target_vendor = "apple", not(kani)))]
mod apple;

mod unsupported;

#[cfg(all(any(target_os = "linux", target_os = "macos"), not(kani)))]
mod dl;
#[cfg(all(any(target_os = "linux", target_os = "macos"), not(kani)))]
mod pack;

#[cfg(any(windows, test))]
mod gzip;

/// `body` in this `Content-Encoding`, where there is a library for it.
pub(crate) fn pack(body: &[u8], encoding: &str) -> Option<Vec<u8>> {
    #[cfg(all(any(target_os = "linux", target_os = "macos"), not(kani)))]
    return match encoding {
        "gzip" => pack::gzip(body),
        "zstd" => pack::zstandard(body),
        _ => None,
    };
    #[cfg(windows)]
    return (encoding == "gzip").then(|| gzip::gzip(body));
    #[cfg(not(any(windows, all(any(target_os = "linux", target_os = "macos"), not(kani)))))]
    {
        let _ = (body, encoding);
        None
    }
}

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
