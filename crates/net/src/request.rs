//! The request value: plain data, cheap to clone.

use crate::http::{HeaderMap, HeaderName, HeaderValue, Method};
use bytes::Bytes;

use crate::codec::{Encode, Text};
use crate::error::NetError;
use crate::options::RequestOptions;

/// An HTTP request (also the WebSocket upgrade request).
///
/// `Debug` hides URL userinfo, credential header values and the body.
#[derive(Clone)]
#[non_exhaustive]
pub struct Request {
    /// Method.
    pub method: Method,
    /// Absolute URL, or a path joined to [`crate::ClientOptions::base_url`].
    pub url: String,
    /// Headers (client defaults fill in names not set here).
    pub headers: HeaderMap,
    /// Body; dropped for `GET` / `HEAD` and when empty.
    pub body: Option<Bytes>,
    /// Per-request overrides.
    pub options: RequestOptions,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &crate::util::RedactedUrl(&self.url))
            .field("headers", &self.headers)
            .field("body", &self.body.as_ref().map(Bytes::len))
            .field("options", &self.options)
            .finish()
    }
}

impl Request {
    /// A `GET`.
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    /// A `POST`.
    pub fn post(url: impl Into<String>) -> Self {
        Self::new(Method::POST, url)
    }

    /// Any method, no headers, no body.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: HeaderMap::new(),
            body: None,
            options: RequestOptions::default(),
        }
    }

    /// Set (replace) a header. Credential names are marked sensitive.
    ///
    /// # Errors
    /// [`NetError::Invalid`] for an invalid name or value.
    pub fn header<K, V>(mut self, name: K, value: V) -> Result<Self, NetError>
    where
        HeaderName: TryFrom<K>,
        HeaderValue: TryFrom<V>,
    {
        let name =
            HeaderName::try_from(name).map_err(|_| NetError::Invalid("header name".into()))?;
        let mut value = HeaderValue::try_from(value)
            .map_err(|_| NetError::Invalid(format!("header value for {name:?}")))?;
        if crate::policy::CREDENTIAL_HEADERS.contains(&name) {
            value.set_sensitive(true);
        }
        self.headers.insert(name, value);
        Ok(self)
    }

    /// A raw body (no `Content-Type`).
    #[must_use]
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// A UTF-8 text body with `Content-Type: text/plain; charset=utf-8`.
    #[must_use]
    pub fn text(mut self, value: impl Into<Text>) -> Self {
        self.headers.insert(
            crate::http::header::CONTENT_TYPE,
            HeaderValue::from_static(Text::CONTENT_TYPE),
        );
        self.body(Bytes::from(value.into()))
    }

    /// A body encoded by `codec`, with its content type.
    ///
    /// # Errors
    /// An invalid content type ([`NetError::Invalid`]) or the codec's error.
    pub fn encoded<T: ?Sized, C: Encode<T>>(
        mut self,
        value: &T,
        codec: C,
    ) -> Result<Self, NetError> {
        let content_type = codec
            .content_type()
            .map(|ct| {
                HeaderValue::try_from(ct)
                    .map_err(|_| NetError::Invalid(format!("content type {ct:?}")))
            })
            .transpose()?;
        self.body = Some(codec.encode(value)?);
        if let Some(ct) = content_type {
            self.headers.insert(crate::http::header::CONTENT_TYPE, ct);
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
            fn encode(&self, (): &()) -> Result<Bytes, NetError> {
                if self.1 {
                    Ok(Bytes::from_static(b"{}"))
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
        assert_eq!(
            req.headers.get(crate::http::header::CONTENT_TYPE).unwrap(),
            "a/b"
        );
        assert_eq!(req.body.as_deref(), Some(&b"{}"[..]));
        let req = Request::post("https://x").text("hi");
        assert_eq!(
            req.headers.get(crate::http::header::CONTENT_TYPE).unwrap(),
            Text::CONTENT_TYPE
        );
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
            .header(crate::http::header::ACCEPT, HeaderValue::from_static("a/b"))
            .unwrap();
        assert_eq!(typed.headers.len(), 2);
    }

    #[test]
    fn debug_redacts_every_path_in() {
        let mut req = Request::post("https://user:pa55@x.example/p?q").body("b0dy");
        req.headers.insert(
            crate::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer s3cret"),
        );
        let mut custom = HeaderValue::from_static("t0ken");
        custom.set_sensitive(true);
        req.headers.insert(
            crate::http::HeaderName::from_static("x-custom-auth"),
            custom,
        );
        req.headers.insert(
            crate::http::HeaderName::from_static("api-key"),
            HeaderValue::from_static("azur3"),
        );
        let req = req
            .header("x-api-key", "k3y")
            .unwrap()
            .header("x-keep", "visible")
            .unwrap();
        let shown = format!("{req:?}");
        for secret in ["s3cret", "t0ken", "azur3", "k3y", "pa55", "user", "b0dy"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        assert!(
            shown.contains("x.example/p?q")
                && shown.contains("x-custom-auth")
                && shown.contains("visible"),
            "{shown}"
        );
    }
}
