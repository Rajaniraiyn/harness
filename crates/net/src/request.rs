use http::{HeaderMap, HeaderName, HeaderValue, Method};

use crate::codec::{Encode, Text};
use crate::error::NetError;
use crate::options::RequestOptions;

/// Outgoing HTTP or WebSocket request: plain data. What a caller inspects,
/// logs, clones and retries is exactly what is sent; the builder methods
/// that convert (`header`, `encoded`) fail where they are called. Only the
/// URL is checked at [`crate::Client::send`] / [`crate::Client::connect_ws`],
/// since its meaning depends on the client's `base_url`.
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
}

/// Headers whose values never show in `Debug` output (logs of a request).
const SENSITIVE: [HeaderName; 4] = [
    http::header::AUTHORIZATION,
    http::header::PROXY_AUTHORIZATION,
    http::header::COOKIE,
    HeaderName::from_static("x-api-key"),
];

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
        }
    }

    /// Set (replace) a header from strings or typed values; `headers.append`
    /// adds a repeated one. Credential values (`authorization`, `cookie`,
    /// `x-api-key`, …) are marked sensitive, so `Debug` hides them.
    ///
    /// # Errors
    /// [`NetError::Invalid`] for a name or value no header can hold.
    pub fn header<K, V>(mut self, name: K, value: V) -> Result<Self, NetError>
    where
        HeaderName: TryFrom<K>,
        HeaderValue: TryFrom<V>,
    {
        let name =
            HeaderName::try_from(name).map_err(|_| NetError::Invalid("header name".into()))?;
        let mut value = HeaderValue::try_from(value)
            .map_err(|_| NetError::Invalid(format!("header value for {name:?}")))?;
        if SENSITIVE.contains(&name) {
            value.set_sensitive(true);
        }
        self.headers.insert(name, value);
        Ok(self)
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
        self.body(bytes::Bytes::from(value.into()))
    }

    /// `value` encoded with `codec` as the body, with the codec's
    /// `Content-Type`.
    ///
    /// # Errors
    /// The codec's encoding error, or [`NetError::Invalid`] for a content
    /// type no header can hold.
    pub fn encoded<T: ?Sized, C: Encode<T>>(
        mut self,
        value: &T,
        codec: C,
    ) -> Result<Self, NetError> {
        let content_type = codec
            .content_type()
            .map(|ct| {
                HeaderValue::from_str(ct)
                    .map_err(|_| NetError::Invalid(format!("content type {ct:?}")))
            })
            .transpose()?;
        self.body = Some(codec.encode(value)?);
        if let Some(ct) = content_type {
            self.headers.insert(http::header::CONTENT_TYPE, ct);
        }
        Ok(self)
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
    fn encoding_errors_fail_the_call() {
        struct Bad(&'static str, bool);
        impl Encode<()> for Bad {
            fn content_type(&self) -> Option<&'static str> {
                Some(self.0)
            }
            fn encode(&self, (): &()) -> Result<bytes::Bytes, NetError> {
                if self.1 {
                    Ok(bytes::Bytes::from_static(b"{}"))
                } else {
                    Err(NetError::Protocol("unencodable".into()))
                }
            }
        }
        let req = Request::post("https://x").encoded(&(), Bad("text/plain\nx: y", true));
        assert!(matches!(req, Err(NetError::Invalid(_))));
        let req = Request::post("https://x").encoded(&(), Bad("a/b", false));
        assert!(matches!(req, Err(NetError::Protocol(_))));
        let req = Request::post("https://x")
            .encoded(&(), Bad("a/b", true))
            .unwrap();
        assert_eq!(req.headers.get(http::header::CONTENT_TYPE).unwrap(), "a/b");
        assert_eq!(req.body.as_deref(), Some(&b"{}"[..]));
    }

    #[test]
    fn invalid_header_fails_the_call() {
        let req = Request::get("https://x").header("ok", "1").unwrap();
        assert!(matches!(
            req.clone().header("bad name", "v"),
            Err(NetError::Invalid(_))
        ));
        assert!(matches!(
            req.clone().header("x", "bad\nvalue"),
            Err(NetError::Invalid(m)) if m.contains("\"x\"")
        ));
        let typed = req
            .header(http::header::ACCEPT, HeaderValue::from_static("a/b"))
            .unwrap();
        assert_eq!(typed.headers.len(), 2);
    }

    #[test]
    fn credentials_are_hidden_from_debug() {
        let req = Request::get("https://x")
            .header("authorization", "Bearer s3cret")
            .and_then(|r| r.header("x-api-key", "k3y"))
            .and_then(|r| r.header("x-keep", "visible"))
            .unwrap();
        let shown = format!("{req:?}");
        assert!(
            !shown.contains("s3cret") && !shown.contains("k3y"),
            "{shown}"
        );
        assert!(shown.contains("visible"), "{shown}");
    }
}
