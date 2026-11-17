use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde::Serialize;

use crate::codec::{Encoded, Format, IntoBody, Text};
use crate::error::NetError;

/// Outgoing HTTP or WebSocket request.
///
/// Builder methods never panic; an invalid header is recorded and returned
/// by [`crate::Client::send`] / [`crate::Client::connect_ws`] (or eagerly via
/// [`Request::validate`]).
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<bytes::Bytes>,
    pub options: RequestOptions,
    error: Option<NetError>,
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
            error: None,
        }
    }

    /// Set (replace) a header. Invalid names / values make `send` fail with
    /// [`NetError::Invalid`].
    pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        let (name, value) = (name.as_ref(), value.as_ref());
        match (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            (Ok(n), Ok(v)) => {
                self.headers.insert(n, v);
            }
            _ if self.error.is_some() => {}
            (Err(_), _) => self.error = Some(NetError::Invalid(format!("header name {name:?}"))),
            (_, Err(_)) => {
                self.error = Some(NetError::Invalid(format!("header value for {name:?}")));
            }
        }
        self
    }

    /// First error recorded by a builder method, if any.
    pub fn validate(&self) -> Result<(), NetError> {
        self.error.clone().map_or(Ok(()), Err)
    }

    pub fn body(mut self, body: impl Into<bytes::Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Attach any [`IntoBody`] (raw bytes, [`Text`], [`Encoded`] + consumer [`Format`], …).
    pub fn body_with(mut self, body: impl IntoBody) -> Result<Self, NetError> {
        let (bytes, ct) = body.into_body()?;
        if let Some(ct) = ct {
            self.headers
                .insert(http::header::CONTENT_TYPE, HeaderValue::from_static(ct));
        }
        self.body = Some(bytes);
        Ok(self)
    }

    /// UTF-8 body from [`Text`] / `&str` / `String`.
    pub fn text(self, value: impl Into<Text>) -> Self {
        let text: Text = value.into();
        let mut req = self;
        req.headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        req.body = Some(text.into_bytes());
        req
    }

    /// Serialize `value` with a consumer [`Format`] (serde types → [`bytes::Bytes`]).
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

/// Per-request knobs: portable fields plus the current target's [`crate::os`] struct.
#[derive(Debug, Clone)]
pub struct RequestOptions {
    pub follow_redirects: bool,
    pub use_cookies: bool,
    pub timeout: Option<Duration>,
    /// Current target's OS knobs (see [`crate::os`]).
    pub platform: crate::os::PlatformRequestOptions,
}

impl Default for RequestOptions {
    #[inline]
    fn default() -> Self {
        Self {
            follow_redirects: true,
            use_cookies: true,
            timeout: None,
            platform: Default::default(),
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

    /// Edit the current target's OS knobs (see [`crate::os`]).
    #[inline]
    pub fn platform(
        mut self,
        f: impl FnOnce(crate::os::PlatformRequestOptions) -> crate::os::PlatformRequestOptions,
    ) -> Self {
        self.platform = f(self.platform);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_header_is_deferred_error() {
        let req = Request::get("https://x").header("ok", "1");
        assert!(req.validate().is_ok());
        let req = req.header("bad name", "v").header("x", "bad\nvalue");
        assert!(matches!(req.validate(), Err(NetError::Invalid(m)) if m.contains("bad name")));
        assert_eq!(req.headers.len(), 1);
    }
}
