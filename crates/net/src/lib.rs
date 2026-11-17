//! OS-native HTTP/WebSocket client.
//!
//! - Concrete cfg backends (Apple `NSURLSession`, WinHTTP, curl, Android JNI) —
//!   no `dyn` Transport on the hot path. Default features pull **no** rustls.
//! - Runtime-agnostic: `Future` / `Stream` + wakers only. Optional feature `rt`
//!   adds `Client::send_blocking`; the async API never requires `rt`.
//! - Portable options on [`ClientOptions`] / [`RequestOptions`]; platform fields
//!   behind `cfg`. Codecs via [`Format`] (serde traits only — no bundled JSON).
//! - [`ClientOptions::use_cookies`] maps to each OS jar (Apple HTTPCookieStorage,
//!   WinHTTP session cookies, curl cookie engine, Android `CookieManager`).
//! - SSE via [`Response::events`]; H2/H3 prefs via [`ClientBuilder::http_version`];
//!   transfer scheduling via [`ClientBuilder::network_qos`] (default Utility).
//! - Optional `android-dataplane` (rustls) falls back to HttpEngine for H3/WS.
//!
//! [`Client`] is `Clone + Send + Sync`: one client fans out many concurrent
//! `send` / `connect_ws` calls (OS H2/H3 multiplexing where available). Drive
//! with `rt::spawn` / `join!` or any executor. [`BodyStream`] is executor-agnostic.

#![forbid(unsafe_op_in_unsafe_fn)]

/// Fallback `User-Agent` when a configured value is not a valid header.
pub const DEFAULT_USER_AGENT: &str = "net/0.1";

mod buffer;
mod byte_search;
mod codec;
mod error;
mod options;
mod platform;
mod reactor;
mod request;
mod response;
mod sse;
mod util;
mod ws;

// Keep android-dataplane deps linked when the feature is on (non-Android hosts).
#[cfg(all(feature = "android-dataplane", not(target_os = "android")))]
mod _android_dataplane_feature {
    use rustls as _;
    use rustls_platform_verifier as _;
}

pub use codec::{Encoded, Format, FrameDecoder, FromBody, IntoBody, Raw, Text, ws_codec};
pub use error::NetError;
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
pub use options::{CachingBehavior, ClientOptions, HttpVersionPref, ProxyOptions};
pub use reactor::{
    BodyStream, COALESCE_MAX, DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER, Pressure, StreamLimits,
};
pub use request::{Request, RequestOptions};
pub use response::{HttpVersion, Response};
pub use sse::{SseDecoder, SseEvent, SseStream, parse_bytes as parse_sse_bytes};
pub use ws::{WsConnection, WsMessage};

#[cfg(target_os = "android")]
pub use platform::android::{
    clear_runtime as android_clear_runtime, register_runtime as android_register,
};

#[cfg(windows)]
pub use options::WinAutologon;

use std::sync::Arc;
use std::time::Duration;

/// Cross-platform HTTP / WebSocket client.
///
/// Cheap to [`Clone`] (`Arc` session). Concurrent `send` calls share one OS
/// session (NSURLSession / WinHTTP / curl multi / HttpEngine) — connection
/// reuse and HTTP/2–3 multiplexing are handled by the stack, not by app-level
/// HTTP/1.1 pipelining.
#[derive(Clone)]
pub struct Client {
    inner: Arc<platform::PlatformClient>,
    options: Arc<ClientOptions>,
}

impl Client {
    /// Create a client with platform defaults (URL cache disabled where supported).
    pub fn new() -> Result<Self, NetError> {
        Self::builder().build()
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Session options used to construct this client.
    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    /// Perform an HTTP request; body bytes stream via [`Response::body`].
    ///
    /// Safe to call concurrently on the same or cloned [`Client`].
    pub async fn send(&self, mut req: Request) -> Result<Response, NetError> {
        apply_client_defaults(&self.options, &mut req);
        self.inner.send(req).await
    }

    /// Blocking helper — requires feature `rt`. Does not change the async API.
    #[cfg(feature = "rt")]
    pub fn send_blocking(&self, req: Request) -> Result<Response, NetError> {
        rt::block_on(self.send(req))
    }

    /// Open a WebSocket connection.
    ///
    /// Each call yields an independent connection; many may be open at once.
    pub async fn connect_ws(&self, mut req: Request) -> Result<WsConnection, NetError> {
        apply_client_defaults(&self.options, &mut req);
        self.inner.connect_ws(req).await
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    const _: () = assert_send_sync::<Client>();
};

fn apply_client_defaults(opts: &ClientOptions, req: &mut Request) {
    if let Some(base) = &opts.base_url {
        if !req.url.starts_with("http://") && !req.url.starts_with("https://") {
            let mut url = base.clone();
            if !url.ends_with('/') && !req.url.starts_with('/') {
                url.push('/');
            }
            url.push_str(&req.url);
            req.url = url;
        }
    }
    if let Some(ua) = &opts.user_agent {
        req.headers
            .entry(http::header::USER_AGENT)
            .or_insert_with(|| {
                http::HeaderValue::from_str(ua)
                    .unwrap_or_else(|_| http::HeaderValue::from_static(crate::DEFAULT_USER_AGENT))
            });
    }
    for (name, value) in &opts.default_headers {
        if let (Ok(n), Ok(v)) = (
            http::header::HeaderName::try_from(name.as_str()),
            http::header::HeaderValue::try_from(value.as_str()),
        ) {
            req.headers.entry(n).or_insert(v);
        }
    }
    if req.options.timeout.is_none() {
        req.options.timeout = opts.request_timeout;
    }
    // Session wins: client-off forces the request flag off once here.
    if !opts.use_cookies {
        req.options.use_cookies = false;
    }
    if !opts.follow_redirects {
        req.options.follow_redirects = false;
    }
}

/// Builder for [`Client`]. Platform-specific setters are `cfg`-gated on the same type.
#[derive(Debug, Clone)]
pub struct ClientBuilder {
    options: ClientOptions,
}

impl ClientBuilder {
    #[inline]
    pub fn new() -> Self {
        Self {
            options: ClientOptions::default(),
        }
    }

    #[inline]
    pub fn options(mut self, options: ClientOptions) -> Self {
        self.options = options;
        self
    }

    #[inline]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.options.base_url = Some(url.into());
        self
    }

    #[inline]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.options.user_agent = Some(ua.into());
        self
    }

    #[inline]
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.options
            .default_headers
            .push((name.into(), value.into()));
        self
    }

    #[inline]
    pub fn caching(mut self, caching: CachingBehavior) -> Self {
        self.options.caching = caching;
        self
    }

    #[inline]
    pub fn proxy(mut self, proxy: ProxyOptions) -> Self {
        self.options.proxy = proxy;
        self
    }

    #[inline]
    pub fn follow_redirects(mut self, v: bool) -> Self {
        self.options.follow_redirects = v;
        self
    }

    #[inline]
    pub fn use_cookies(mut self, v: bool) -> Self {
        self.options.use_cookies = v;
        self
    }

    #[inline]
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.options.request_timeout = Some(timeout);
        self
    }

    #[inline]
    pub fn max_response_buffer(mut self, max: u64) -> Self {
        self.options.max_response_buffer = Some(max);
        self
    }

    #[inline]
    pub fn insecure_skip_verify(mut self, v: bool) -> Self {
        self.options.insecure_skip_verify = v;
        self
    }

    #[inline]
    pub fn body_high_water(mut self, bytes: usize) -> Self {
        self.options.body_high_water = bytes;
        self
    }

    #[inline]
    pub fn body_low_water(mut self, bytes: usize) -> Self {
        self.options.body_low_water = bytes;
        self
    }

    /// Shared HTTP version preference (mapped by each OS backend).
    #[inline]
    pub fn http_version(mut self, pref: HttpVersionPref) -> Self {
        self.options.http_version = pref;
        self
    }

    /// QoS for network-transfer workers / Apple session queue (default: Utility).
    #[inline]
    pub fn network_qos(mut self, qos: qos::Qos) -> Self {
        self.options.network_qos = qos;
        self
    }

    // —— Apple ——
    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn http_maximum_connections_per_host(mut self, n: usize) -> Self {
        self.options.http_maximum_connections_per_host = n;
        self
    }

    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn waits_for_connectivity(mut self, v: bool) -> Self {
        self.options.waits_for_connectivity = v;
        self
    }

    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn allows_expensive_network_access(mut self, v: bool) -> Self {
        self.options.allows_expensive_network_access = v;
        self
    }

    // —— Windows ——
    #[cfg(windows)]
    #[inline]
    pub fn enable_http2(mut self, v: bool) -> Self {
        self.options.enable_http2 = v;
        self
    }

    #[cfg(windows)]
    #[inline]
    pub fn automatic_decompression(mut self, v: bool) -> Self {
        self.options.automatic_decompression = v;
        self
    }

    #[cfg(windows)]
    #[inline]
    pub fn autologon_policy(mut self, policy: WinAutologon) -> Self {
        self.options.autologon_policy = policy;
        self
    }

    // —— Linux ——
    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    #[inline]
    pub fn tcp_keepalive(mut self, v: bool) -> Self {
        self.options.tcp_keepalive = v;
        self
    }

    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    #[inline]
    pub fn max_connects(mut self, n: u32) -> Self {
        self.options.max_connects = Some(n);
        self
    }

    // —— Android ——
    #[cfg(target_os = "android")]
    #[inline]
    pub fn traffic_stats_tag(mut self, tag: i32) -> Self {
        self.options.traffic_stats_tag = Some(tag);
        self
    }

    pub fn build(self) -> Result<Client, NetError> {
        let options = Arc::new(self.options);
        Ok(Client {
            inner: Arc::new(platform::PlatformClient::new(options.as_ref())?),
            options,
        })
    }
}

impl Default for ClientBuilder {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Expand `items` only when compiling for Apple platforms.
#[macro_export]
macro_rules! cfg_apple {
    ($($item:item)*) => {
        $(
            #[cfg(target_vendor = "apple")]
            $item
        )*
    };
}

/// Expand `items` only when compiling for Windows.
#[macro_export]
macro_rules! cfg_windows {
    ($($item:item)*) => {
        $(
            #[cfg(windows)]
            $item
        )*
    };
}

/// Expand `items` only when compiling for Linux (non-Android).
#[macro_export]
macro_rules! cfg_linux {
    ($($item:item)*) => {
        $(
            #[cfg(all(target_os = "linux", not(target_os = "android")))]
            $item
        )*
    };
}

/// Expand `items` only when compiling for Android.
#[macro_export]
macro_rules! cfg_android {
    ($($item:item)*) => {
        $(
            #[cfg(target_os = "android")]
            $item
        )*
    };
}
