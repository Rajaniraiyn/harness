use std::time::Duration;

use http::{HeaderMap, Method};
use serde::Serialize;

use crate::codec::{Encoded, Format, IntoBody, Text};
use crate::error::NetError;

/// Outgoing HTTP or WebSocket request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<bytes::Bytes>,
    pub options: RequestOptions,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self::new(Method::POST, url)
    }

    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: HeaderMap::new(),
            body: None,
            options: RequestOptions::default(),
        }
    }

    pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        if let (Ok(n), Ok(v)) = (
            http::header::HeaderName::try_from(name.as_ref()),
            http::header::HeaderValue::try_from(value.as_ref()),
        ) {
            self.headers.insert(n, v);
        }
        self
    }

    pub fn body(mut self, body: impl Into<bytes::Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Attach any [`IntoBody`] (raw bytes, [`Text`], [`Encoded`] + consumer [`Format`], …).
    pub fn body_with(mut self, body: impl IntoBody) -> Result<Self, NetError> {
        let (bytes, ct) = body.into_body()?;
        if let Some(ct) = ct {
            self = self.header(http::header::CONTENT_TYPE.as_str(), ct);
        }
        self.body = Some(bytes);
        Ok(self)
    }

    /// UTF-8 body from [`Text`] / `&str` / `String`.
    pub fn text(self, value: impl Into<Text>) -> Self {
        self.body_with(value.into()).expect("Text encoding is infallible")
    }

    /// Serialize `value` with a consumer [`Format`] (serde types → [`Bytes`]).
    pub fn serialized<T: Serialize + ?Sized, F: Format>(
        self,
        value: &T,
        format: F,
    ) -> Result<Self, NetError> {
        self.body_with(Encoded::new(value, format))
    }

    pub fn options(mut self, options: RequestOptions) -> Self {
        self.options = options;
        self
    }
}

/// Per-request knobs. Portable fields always; platform fields layered via `cfg`.
#[derive(Debug, Clone)]
pub struct RequestOptions {
    pub follow_redirects: bool,
    pub use_cookies: bool,
    pub timeout: Option<Duration>,

    #[cfg(target_vendor = "apple")]
    pub allows_cellular: bool,
    #[cfg(target_vendor = "apple")]
    pub allows_constrained_network: bool,
    #[cfg(target_vendor = "apple")]
    pub allows_expensive_network: bool,

    #[cfg(windows)]
    pub disable_status_callback: bool,

    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    pub forbid_reuse: bool,

    #[cfg(target_os = "android")]
    pub metered: Option<bool>,
}

impl Default for RequestOptions {
    #[inline]
    fn default() -> Self {
        Self {
            follow_redirects: true,
            use_cookies: true,
            timeout: None,

            #[cfg(target_vendor = "apple")]
            allows_cellular: true,
            #[cfg(target_vendor = "apple")]
            allows_constrained_network: true,
            #[cfg(target_vendor = "apple")]
            allows_expensive_network: true,

            #[cfg(windows)]
            disable_status_callback: false,

            #[cfg(all(target_os = "linux", not(target_os = "android")))]
            forbid_reuse: false,

            #[cfg(target_os = "android")]
            metered: None,
        }
    }
}

impl RequestOptions {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn follow_redirects(mut self, v: bool) -> Self {
        self.follow_redirects = v;
        self
    }

    #[inline]
    pub fn use_cookies(mut self, v: bool) -> Self {
        self.use_cookies = v;
        self
    }

    #[inline]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn allows_cellular(mut self, v: bool) -> Self {
        self.allows_cellular = v;
        self
    }

    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn allows_constrained_network(mut self, v: bool) -> Self {
        self.allows_constrained_network = v;
        self
    }

    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn allows_expensive_network(mut self, v: bool) -> Self {
        self.allows_expensive_network = v;
        self
    }

    #[cfg(windows)]
    #[inline]
    pub fn disable_status_callback(mut self, v: bool) -> Self {
        self.disable_status_callback = v;
        self
    }

    #[cfg(all(target_os = "linux", not(target_os = "android")))]
    #[inline]
    pub fn forbid_reuse(mut self, v: bool) -> Self {
        self.forbid_reuse = v;
        self
    }

    #[cfg(target_os = "android")]
    #[inline]
    pub fn metered(mut self, v: bool) -> Self {
        self.metered = Some(v);
        self
    }
}
