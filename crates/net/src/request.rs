use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde::Serialize;

use crate::codec::{Format, Text};
use crate::error::NetError;
use crate::options::RequestOptions;

/// Outgoing HTTP or WebSocket request.
///
/// Builder methods never fail: the first invalid header or body encoding
/// is recorded and returned by [`crate::Client::send`] /
/// [`crate::Client::connect_ws`] (or eagerly by [`Request::validate`]).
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
    /// [`NetError::Invalid`] naming the first bad header, or the encoding
    /// error of [`Self::encoded`].
    pub fn validate(&self) -> Result<(), NetError> {
        self.error.clone().map_or(Ok(()), Err)
    }

    /// Body bytes, sent as they are (no `Content-Type` is added).
    #[must_use]
    pub fn body(mut self, body: impl Into<bytes::Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// UTF-8 body from [`Text`] / `&str` / `String`, as
    /// `text/plain; charset=utf-8`.
    #[must_use]
    pub fn text(mut self, value: impl Into<Text>) -> Self {
        self.headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(Text::CONTENT_TYPE),
        );
        self.body(value.into().into_bytes())
    }

    /// `value` encoded with `format`, sent with the format's `Content-Type`.
    /// An encoding error (or a content type no header can hold) is deferred
    /// like a bad header.
    #[must_use]
    pub fn encoded<T: Serialize + ?Sized, F: Format>(mut self, value: &T, format: F) -> Self {
        let content_type = format.content_type().map(|ct| {
            HeaderValue::from_str(ct).map_err(|_| NetError::Invalid(format!("content type {ct:?}")))
        });
        match (format.encode(value), content_type.transpose()) {
            (Ok(bytes), Ok(ct)) => {
                if let Some(ct) = ct {
                    self.headers.insert(http::header::CONTENT_TYPE, ct);
                }
                self.body = Some(bytes);
            }
            (Err(e), _) | (_, Err(e)) => {
                self.error.get_or_insert(e);
            }
        }
        self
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
    fn encoding_errors_are_deferred() {
        struct Bad(&'static str, bool);
        impl Format for Bad {
            fn content_type(&self) -> Option<&'static str> {
                Some(self.0)
            }
            fn encode<T: Serialize + ?Sized>(&self, _: &T) -> Result<bytes::Bytes, NetError> {
                if self.1 {
                    Ok(bytes::Bytes::from_static(b"{}"))
                } else {
                    Err(NetError::Protocol("unencodable".into()))
                }
            }
            fn decode_slice<'de, T: serde::Deserialize<'de>>(
                &self,
                _: &'de [u8],
            ) -> Result<T, NetError> {
                Err(NetError::Protocol("unused".into()))
            }
        }
        let req = Request::post("https://x").encoded(&(), Bad("text/plain\nx: y", true));
        assert!(matches!(req.validate(), Err(NetError::Invalid(_))));
        assert!(req.body.is_none());
        let req = Request::post("https://x").encoded(&(), Bad("a/b", false));
        assert!(matches!(req.validate(), Err(NetError::Protocol(_))));
        let req = Request::post("https://x").encoded(&(), Bad("a/b", true));
        assert!(req.validate().is_ok());
        assert_eq!(req.headers.get(http::header::CONTENT_TYPE).unwrap(), "a/b");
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
