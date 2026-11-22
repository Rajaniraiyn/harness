//! Requests, responses and timeouts.

use std::time::Duration;

use crate::{Body, Error, Headers, Method, Status, Url, Version};

/// The two time limits of one request; the [`Client`](crate::Client) applies both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    /// Longest wait from sending a hop to its response head, per redirect hop.
    pub head: Duration,
    /// Longest time the body may make no progress while the consumer is waiting; `None` for no limit.
    pub idle: Option<Duration>,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            head: Duration::from_secs(60),
            idle: Some(Duration::from_secs(120)),
        }
    }
}

/// An HTTP request. Its `Debug` prints sensitive header values as `<redacted>` and the body
/// only by kind and length.
#[derive(Debug)]
pub struct Request {
    /// The request method.
    pub method: Method,
    /// The absolute http(s) target.
    pub url: Url,
    /// The request header fields (never the engine-owned ones).
    pub headers: Headers,
    /// The request body.
    pub body: Body,
    /// The head and idle limits.
    pub timeouts: Timeouts,
}

impl Request {
    /// A request with no headers, an empty body and the default [`Timeouts`].
    #[must_use]
    pub fn new(method: Method, url: Url) -> Self {
        Self {
            method,
            url,
            headers: Headers::new(),
            body: Body::empty(),
            timeouts: Timeouts::default(),
        }
    }

    /// A `GET` request for `url`.
    ///
    /// # Errors
    ///
    /// `url` is not a valid absolute http(s) URL.
    pub fn get(url: impl TryInto<Url, Error = Error>) -> Result<Self, Error> {
        Ok(Self::new(Method::Get, url.try_into()?))
    }

    /// A `POST` request for `url` carrying `body`.
    ///
    /// # Errors
    ///
    /// `url` is not a valid absolute http(s) URL.
    pub fn post(
        url: impl TryInto<Url, Error = Error>,
        body: impl Into<Body>,
    ) -> Result<Self, Error> {
        let mut request = Self::new(Method::Post, url.try_into()?);
        request.body = body.into();
        Ok(request)
    }

    /// Appends one header field.
    ///
    /// # Errors
    ///
    /// `name` or `value` is not a valid header token or value.
    pub fn header(mut self, name: &str, value: &str) -> Result<Self, Error> {
        self.headers.append(name, value)?;
        Ok(self)
    }

    /// Replaces the timeouts.
    #[must_use]
    pub fn timeouts(mut self, t: Timeouts) -> Self {
        self.timeouts = t;
        self
    }
}

/// An HTTP response: the final head and its streaming body.
#[derive(Debug)]
pub struct Response {
    /// The response status.
    pub status: Status,
    /// The protocol version the response arrived over.
    pub version: Version,
    /// The URL that produced this response, after any redirects.
    pub url: Url,
    /// The response header fields.
    pub headers: Headers,
    /// The response body; dropping it cancels the transfer.
    pub body: Body,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders() {
        let request = Request::post("https://example.com/x?y=1", "hi")
            .unwrap()
            .header("accept", "text/plain")
            .unwrap()
            .timeouts(Timeouts {
                head: Duration::from_secs(1),
                idle: None,
            });
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.headers.get("accept"), Some("text/plain"));
        assert_eq!(request.body.len(), Some(2));
        assert_eq!(request.timeouts.idle, None);
        assert!(Request::get("not a url").is_err());
        assert_eq!(Timeouts::default().head, Duration::from_secs(60));
    }

    #[test]
    fn debug_hides_credentials_and_body() {
        let mut request = Request::post("https://example.com/", "payload").unwrap();
        request
            .headers
            .insert_sensitive("authorization", "Bearer hunter2")
            .unwrap();
        let shown = format!("{request:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("payload"));
    }
}
