use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde::Serialize;

use crate::codec::{Encoded, Format, IntoBody, Text};
use crate::error::NetError;
use crate::options::RequestOptions;

/// Outgoing HTTP or WebSocket request.
///
/// Builder methods never panic; an invalid header is recorded and returned
/// by [`crate::Client::send`] / [`crate::Client::connect_ws`] (or eagerly via
/// [`Request::validate`]).
#[derive(Debug, Clone)]
pub struct Request {
    /// HTTP method (ignored for WebSocket upgrades).
    pub method: Method,
    /// Absolute URL, or a path joined onto the client's `base_url`.
    pub url: String,
    /// Request headers (client defaults are added for names not set here).
    pub headers: HeaderMap,
    /// Request body (dropped for `GET` / `HEAD`).
    pub body: Option<bytes::Bytes>,
    /// Per-request overrides.
    pub options: RequestOptions,
    error: Option<NetError>,
}

impl Request {
    /// `GET url`.
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    /// `POST url`.
    pub fn post(url: impl Into<String>) -> Self {
        Self::new(Method::POST, url)
    }

    /// `method url` with no headers or body.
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
    #[must_use]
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
    ///
    /// # Errors
    /// [`NetError::Invalid`] naming the first bad header.
    pub fn validate(&self) -> Result<(), NetError> {
        self.error.clone().map_or(Ok(()), Err)
    }

    /// Raw body bytes.
    #[must_use]
    pub fn body(mut self, body: impl Into<bytes::Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Attach any [`IntoBody`] (raw bytes, [`Text`], [`Encoded`] + consumer [`Format`], …).
    ///
    /// # Errors
    /// The body encoding failed.
    pub fn body_with(mut self, body: impl IntoBody) -> Result<Self, NetError> {
        let (bytes, ct) = body.into_body()?;
        if let Some(ct) = ct {
            // `from_static` panics on bytes a header value cannot hold.
            if !ct.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b)) {
                return Err(NetError::Invalid(format!("content type {ct:?}")));
            }
            self.headers
                .insert(http::header::CONTENT_TYPE, HeaderValue::from_static(ct));
        }
        self.body = Some(bytes);
        Ok(self)
    }

    /// UTF-8 body from [`Text`] / `&str` / `String`.
    #[must_use]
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
    ///
    /// # Errors
    /// The format's serialization error.
    pub fn serialized<T: Serialize + ?Sized, F: Format>(
        self,
        value: &T,
        format: F,
    ) -> Result<Self, NetError> {
        self.body_with(Encoded::new(value, format))
    }

    /// Replace the per-request overrides.
    #[must_use]
    pub fn options(mut self, options: RequestOptions) -> Self {
        self.options = options;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_codec_content_type_is_an_error() {
        struct Bad;
        impl IntoBody for Bad {
            fn into_body(self) -> Result<(bytes::Bytes, Option<&'static str>), NetError> {
                Ok((bytes::Bytes::new(), Some("text/plain\nx: y")))
            }
        }
        assert!(matches!(
            Request::post("https://x").body_with(Bad),
            Err(NetError::Invalid(_))
        ));
    }

    #[test]
    fn invalid_header_is_deferred_error() {
        let req = Request::get("https://x").header("ok", "1");
        assert!(req.validate().is_ok());
        let req = req.header("bad name", "v").header("x", "bad\nvalue");
        assert!(matches!(req.validate(), Err(NetError::Invalid(m)) if m.contains("bad name")));
        assert_eq!(req.headers.len(), 1);
    }
}
