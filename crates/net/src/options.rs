//! Client / request options — portable fields always; platform fields layered via `cfg`.

use std::borrow::Cow;
use std::time::Duration;

use crate::reactor::{DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER};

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
///
/// Common knobs are portable. Platform-specific fields are layered on this
/// same struct behind `cfg` so they compile out on other targets.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub base_url: Option<String>,
    pub user_agent: Option<String>,
    pub default_headers: Vec<(String, String)>,
    pub caching: CachingBehavior,
    pub proxy: ProxyOptions,
    /// OS-native cookie jar when true: Apple `NSHTTPCookieStorage`, WinHTTP
    /// session cookies, libcurl cookie engine, Android `java.net.CookieManager`.
    pub use_cookies: bool,
    pub follow_redirects: bool,
    pub request_timeout: Option<Duration>,
    pub max_response_buffer: Option<u64>,
    /// Skip TLS verification — explicit escape hatch only.
    pub insecure_skip_verify: bool,
    /// BodyStream high-water mark in bytes (backpressure). `0` = unbounded.
    pub body_high_water: usize,
    /// Resume / unpause when buffered bytes fall to this level.
    pub body_low_water: usize,
    /// Shared HTTP version preference (mapped per OS).
    pub http_version: HttpVersionPref,
    /// Scheduling class for network-transfer workers / Apple session queue.
    /// Default [`qos::Qos::Utility`] — see crate README “network transfer” QoS.
    pub network_qos: qos::Qos,

    // —— Apple ——
    #[cfg(target_vendor = "apple")]
    pub http_maximum_connections_per_host: usize,
    #[cfg(target_vendor = "apple")]
    pub waits_for_connectivity: bool,
    #[cfg(target_vendor = "apple")]
    pub allows_expensive_network_access: bool,

    // —— Windows ——
    #[cfg(windows)]
    pub enable_http2: bool,
    #[cfg(windows)]
    pub automatic_decompression: bool,
    #[cfg(windows)]
    pub autologon_policy: WinAutologon,

    // —— Linux (libcurl) ——
    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    pub tcp_keepalive: bool,
    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    pub max_connects: Option<u32>,

    // —— Android ——
    #[cfg(target_os = "android")]
    pub traffic_stats_tag: Option<i32>,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WinAutologon {
    #[default]
    SecurityLevelMedium = 0,
    Never = 1,
    Always = 2,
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

            #[cfg(target_vendor = "apple")]
            http_maximum_connections_per_host: 6,
            #[cfg(target_vendor = "apple")]
            waits_for_connectivity: false,
            #[cfg(target_vendor = "apple")]
            allows_expensive_network_access: true,

            #[cfg(windows)]
            enable_http2: true,
            #[cfg(windows)]
            automatic_decompression: true,
            #[cfg(windows)]
            autologon_policy: WinAutologon::default(),

            #[cfg(all(target_os = "linux", not(target_os = "android")))]
            tcp_keepalive: true,
            #[cfg(all(target_os = "linux", not(target_os = "android")))]
            max_connects: None,

            #[cfg(target_os = "android")]
            traffic_stats_tag: None,
        }
    }
}

impl ClientOptions {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
}
