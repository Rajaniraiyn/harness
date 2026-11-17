//! Client options — portable fields plus one [`crate::os`] struct per target.

use std::borrow::Cow;
use std::time::Duration;

use crate::reactor::{DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER};

/// Compat path for the Windows backend.
#[cfg(windows)]
pub(crate) use crate::os::windows::WinAutologon;

/// How the client should treat HTTP caches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CachingBehavior {
    /// No disk/memory URL cache (default — keeps RSS low).
    #[default]
    Off = 0,
    /// Best-effort OS cache when the backend supports it.
    BestEffort = 1,
}

/// Proxy selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProxyOptions {
    /// Use the system proxy (WPAD / PAC / env as the OS defines).
    #[default]
    System,
    /// Bypass all proxies.
    None,
    /// Explicit proxy URLs.
    Custom {
        http: Option<Cow<'static, str>>,
        https: Option<Cow<'static, str>>,
        /// Host patterns that bypass the proxy (backend-defined syntax).
        bypass: Option<Cow<'static, str>>,
    },
}

/// Preferred HTTP version hint (honored when the OS stack supports it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HttpVersionPref {
    #[default]
    Auto = 0,
    Http1 = 1,
    Http2 = 2,
    Http3 = 3,
}

/// Session-level options shared by every request on a [`crate::Client`].
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Prefix for request URLs that have no scheme.
    pub base_url: Option<String>,
    /// Validated in [`crate::ClientBuilder::build`].
    pub user_agent: Option<String>,
    /// Validated in [`crate::ClientBuilder::build`]; applied unless the request sets the header.
    pub default_headers: Vec<(String, String)>,
    pub caching: CachingBehavior,
    pub proxy: ProxyOptions,
    /// OS-native cookie jar when true: Apple `NSHTTPCookieStorage`, WinHTTP
    /// session cookies, libcurl cookie engine, Android `java.net.CookieManager`.
    pub use_cookies: bool,
    pub follow_redirects: bool,
    pub request_timeout: Option<Duration>,
    /// Hard cap on *buffered, unread* body bytes; exceeding it fails the body
    /// and cancels the transfer.
    pub max_response_buffer: Option<u64>,
    /// Skip TLS verification — explicit escape hatch only.
    pub insecure_skip_verify: bool,
    /// BodyStream high-water mark in bytes (backpressure). `0` = unbounded.
    pub body_high_water: usize,
    /// Resume when buffered bytes fall to this level (clamped below high-water).
    pub body_low_water: usize,
    /// Shared HTTP version preference (mapped per OS).
    pub http_version: HttpVersionPref,
    /// Scheduling class for network-transfer workers / Apple session queue.
    pub network_qos: qos::Qos,
    /// Current target's OS knobs (see [`crate::os`]).
    pub platform: crate::os::PlatformClientOptions,
}

impl Default for ClientOptions {
    #[inline]
    fn default() -> Self {
        Self {
            base_url: None,
            user_agent: None,
            default_headers: Vec::new(),
            caching: CachingBehavior::Off,
            proxy: ProxyOptions::System,
            use_cookies: true,
            follow_redirects: true,
            request_timeout: None,
            max_response_buffer: None,
            insecure_skip_verify: false,
            body_high_water: DEFAULT_HIGH_WATER,
            body_low_water: DEFAULT_LOW_WATER,
            http_version: HttpVersionPref::Auto,
            network_qos: qos::Qos::Utility,
            platform: Default::default(),
        }
    }
}

impl ClientOptions {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
}
