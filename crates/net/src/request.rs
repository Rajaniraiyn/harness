//! The request value: plain data, cheap to clone.

use crate::http::{HeaderMap, HeaderName, HeaderValue, Method};
use bytes::Bytes;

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
        K: AsRef<str>,
        HeaderValue: TryFrom<V>,
    {
        let name = name.as_ref();
        let name = HeaderName::try_from(name)
            .map_err(|_| NetError::Invalid(format!("header name {}", name.escape_default())))?;
        let mut value = HeaderValue::try_from(value)
            .map_err(|_| NetError::Invalid(format!("header value for {name}")))?;
        if crate::policy::CREDENTIAL_HEADERS.contains(&name) {
            value.set_sensitive(true);
        }
        self.headers.insert(name, value);
        Ok(self)
    }

    /// Set (replace) a header that may hold a credential under any name: it
    /// stays out of `Debug` and is never sent to another origin.
    ///
    /// # Errors
    /// [`NetError::Invalid`] for an invalid name or value.
    pub fn secret_header(self, name: &'static str, value: &str) -> Result<Self, NetError> {
        let mut value = HeaderValue::try_from(value)
            .map_err(|_| NetError::Invalid(format!("header value for {name}")))?;
        value.set_sensitive(true);
        self.header(name, value)
    }

    /// A raw body (no `Content-Type`).
    #[must_use]
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = Some(body.into());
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
    fn invalid_header_fails_the_call() {
        let req = Request::get("https://x").header("ok", "1").unwrap();
        assert!(matches!(
            req.clone().header("bad name", "v"),
            Err(NetError::Invalid(m)) if m.contains("bad name")
        ));
        assert!(matches!(
            req.clone().header("x", "bad\nvalue"),
            Err(NetError::Invalid(m)) if m.ends_with(" x")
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
