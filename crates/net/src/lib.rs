//! OS-native HTTP/WebSocket client.
//!
//! - Concrete cfg backends (Apple `NSURLSession`, WinHTTP, libcurl via
//!   `dlopen`, Android HttpEngine via JNI) — no `dyn` transport, no bundled TLS.
//! - Runtime-agnostic: `Future` / [`futures_core::Stream`] + wakers only.
//!   Optional feature `rt` adds [`Client::send_blocking`].
//! - Portable options on [`ClientOptions`] / [`RequestOptions`]; OS knobs via
//!   [`ClientBuilder::platform`] / [`RequestOptions::platform`] ([`os`]).
//! - Codecs via [`Format`] (serde traits only — no bundled JSON).
//! - SSE via [`Response::events`] (WHATWG parsing rules).
//!
//! [`Client`] is `Clone + Send + Sync`; `send` / `connect_ws` futures are
//! `Send`. Dropping a `send` future, a [`Response`] or its [`BodyStream`]
//! before the end cancels the OS transfer.

#![forbid(unsafe_op_in_unsafe_fn)]

/// `User-Agent` fallback used by backends that need a session agent string.
pub const DEFAULT_USER_AGENT: &str = "net/0.1";

#[cfg(windows)]
mod buffer;
mod codec;
mod error;
mod options;
pub mod os;
mod platform;
mod reactor;
mod request;
mod response;
mod sse;
mod util;
mod ws;

pub use codec::{Encoded, Format, FrameDecoder, FromBody, IntoBody, Raw, Text, ws_codec};
pub use error::{IoError, NetError};
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
pub use options::{CachingBehavior, ClientOptions, HttpVersionPref, ProxyOptions};
pub use reactor::BodyStream;
pub use request::{Request, RequestOptions};
pub use response::{HttpVersion, Response};
pub use sse::{
    DEFAULT_MAX_EVENT_BYTES, SseDecoder, SseEvent, SseStream, parse_bytes as parse_sse_bytes,
};
pub use ws::{WsConnection, WsMessage};

#[cfg(target_os = "android")]
pub use platform::android::{
    clear_runtime as android_clear_runtime, register_runtime as android_register,
};

use std::sync::Arc;
use std::time::Duration;

/// Cross-platform HTTP / WebSocket client.
///
/// Cheap to [`Clone`] (`Arc` session). Concurrent `send` calls share one OS
/// session (NSURLSession / WinHTTP / curl multi / HttpEngine) — connection
/// reuse and HTTP/2–3 multiplexing are handled by the stack.
#[derive(Clone)]
pub struct Client {
    inner: Arc<platform::PlatformClient>,
    options: Arc<ClientOptions>,
    /// Validated `User-Agent` + default headers.
    defaults: Arc<HeaderMap>,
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
    /// Resolves once status + headers arrive. Dropping the future (or the
    /// returned [`Response`] / [`BodyStream`]) cancels the transfer.
    pub async fn send(&self, mut req: Request) -> Result<Response, NetError> {
        self.prepare(&mut req)?;
        self.inner.send(req).await
    }

    /// Blocking helper — requires feature `rt`. Does not change the async API.
    #[cfg(feature = "rt")]
    pub fn send_blocking(&self, req: Request) -> Result<Response, NetError> {
        rt::block_on(self.send(req))
    }

    /// Open a WebSocket connection (`ws://` / `wss://`).
    pub async fn connect_ws(&self, mut req: Request) -> Result<WsConnection, NetError> {
        self.prepare(&mut req)?;
        self.inner.connect_ws(req).await
    }

    fn prepare(&self, req: &mut Request) -> Result<(), NetError> {
        req.validate()?;
        let opts = &*self.options;
        if let Some(base) = &opts.base_url
            && !has_scheme(&req.url)
        {
            let mut url = String::with_capacity(base.len() + req.url.len() + 1);
            url.push_str(base.trim_end_matches('/'));
            if !req.url.starts_with('/') {
                url.push('/');
            }
            url.push_str(&req.url);
            req.url = url;
        }
        for name in self.defaults.keys() {
            if !req.headers.contains_key(name) {
                for v in self.defaults.get_all(name) {
                    req.headers.append(name.clone(), v.clone());
                }
            }
        }
        if req.options.timeout.is_none() {
            req.options.timeout = opts.request_timeout;
        }
        // Session wins: client-off forces the request flag off.
        req.options.use_cookies &= opts.use_cookies;
        req.options.follow_redirects &= opts.follow_redirects;
        Ok(())
    }
}

/// `scheme://…` per RFC 3986 (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`).
fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    rest.starts_with("//")
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

#[allow(dead_code)]
fn _assert_auto_traits(client: &Client, req: Request) {
    fn send_sync<T: Send + Sync>(_: &T) {}
    fn send<T: Send>(_: &T) {}
    send_sync(client);
    send(&client.send(req.clone()));
    send(&client.connect_ws(req));
    fn types<T: Send + Sync>() {}
    types::<Response>();
    types::<BodyStream>();
    types::<WsConnection>();
    types::<NetError>();
}

/// Builder for [`Client`].
#[derive(Debug, Clone, Default)]
pub struct ClientBuilder {
    options: ClientOptions,
}

impl ClientBuilder {
    #[inline]
    pub fn new() -> Self {
        Self::default()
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

    /// Edit the current target's OS knobs (see [`os`]).
    #[inline]
    pub fn platform(
        mut self,
        f: impl FnOnce(os::PlatformClientOptions) -> os::PlatformClientOptions,
    ) -> Self {
        self.options.platform = f(self.options.platform);
        self
    }

    /// Validate options (headers, base URL) and create the client.
    pub fn build(self) -> Result<Client, NetError> {
        let options = self.options;
        let defaults = default_headers(&options)?;
        if let Some(base) = &options.base_url
            && !has_scheme(base)
        {
            return Err(NetError::Invalid(format!(
                "base_url {base:?} must be absolute"
            )));
        }
        Ok(Client {
            inner: Arc::new(platform::PlatformClient::new(&options)?),
            options: Arc::new(options),
            defaults: Arc::new(defaults),
        })
    }
}

fn default_headers(options: &ClientOptions) -> Result<HeaderMap, NetError> {
    let mut map = HeaderMap::new();
    if let Some(ua) = &options.user_agent {
        let v = HeaderValue::try_from(ua.as_str())
            .map_err(|_| NetError::Invalid(format!("user agent {ua:?}")))?;
        map.insert(http::header::USER_AGENT, v);
    }
    for (name, value) in &options.default_headers {
        let n = HeaderName::try_from(name.as_str())
            .map_err(|_| NetError::Invalid(format!("default header name {name:?}")))?;
        let v = HeaderValue::try_from(value.as_str())
            .map_err(|_| NetError::Invalid(format!("default header value for {name:?}")))?;
        map.append(n, v);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_detection() {
        assert!(has_scheme("https://a/b"));
        assert!(has_scheme("wss://a"));
        assert!(has_scheme("svn+ssh://a"));
        assert!(!has_scheme("/path"));
        assert!(!has_scheme("localhost:8080/x"));
        assert!(!has_scheme("a/b?u=http://x"));
        assert!(!has_scheme("://x"));
    }

    #[test]
    fn default_headers_validated() {
        let ok = ClientOptions {
            user_agent: Some("ua/1".into()),
            default_headers: vec![("x-a".into(), "1".into()), ("x-a".into(), "2".into())],
            ..ClientOptions::default()
        };
        let map = default_headers(&ok).unwrap();
        assert_eq!(map.get_all("x-a").iter().count(), 2);
        assert_eq!(map.get(http::header::USER_AGENT).unwrap(), "ua/1");

        let bad = ClientOptions {
            default_headers: vec![("bad name".into(), "1".into())],
            ..ClientOptions::default()
        };
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
        let bad = ClientOptions {
            user_agent: Some("a\nb".into()),
            ..ClientOptions::default()
        };
        assert!(matches!(default_headers(&bad), Err(NetError::Invalid(_))));
    }
}
