//! Consumer-visible policies, defined once and mapped by each backend onto
//! its native mechanism: timeouts, redirects (decision, credentials,
//! method rewrite), the delivered-length rule. Pure: no OS calls.

use std::time::Duration;

use crate::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use crate::url::Url;

use crate::error::NetError;
use crate::transport::Prepared;

/// The longest name resolution, transport and TLS handshake may take
/// together (`WinHTTP`'s own default), so that a dead route fails alike on
/// every backend. Apple has no such setting.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// Whole milliseconds clamped to `1..=max` (curl takes ms).
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(dead_code, reason = "curl takes milliseconds")
)]
pub(crate) fn millis(d: Duration, max: u64) -> u64 {
    u64::try_from(d.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, max)
}

/// The most redirects followed; one more fails with
/// [`NetError::TooManyRedirects`].
pub const MAX_REDIRECTS: u32 = 10;

/// Outcome of [`redirect`] for one hop.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) enum Redirect {
    /// Deliver the 3xx response to the caller.
    Stop,
    /// Follow with `method`.
    Follow {
        method: Method,
        /// Drop the request body (method rewritten to `GET`).
        drop_body: bool,
        /// The origin changed: strip credentials.
        strip_credentials: bool,
    },
    /// Hop limit exceeded.
    TooMany,
}

/// Decide one redirect hop (`hops` = redirects already followed). Method
/// rewriting follows RFC 9110 §15.4 as browsers do (301/302 `POST` → `GET`,
/// 303 non-`HEAD` → `GET`, 307/308 keep), and credentials are dropped when
/// the target origin changes.
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) fn redirect(hops: u32, status: u16, method: &Method, from: &Url, to: &Url) -> Redirect {
    decide(hops, status, method, Origin::of(from) == Origin::of(to))
}

/// [`redirect`] once the origin comparison is made (`same_origin`).
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) fn decide(hops: u32, status: u16, method: &Method, same_origin: bool) -> Redirect {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Redirect::Stop;
    }
    if hops >= MAX_REDIRECTS {
        return Redirect::TooMany;
    }
    let to_get = match status {
        301 | 302 => *method == Method::POST,
        303 => *method != Method::HEAD && *method != Method::GET,
        _ => false,
    };
    Redirect::Follow {
        method: if to_get { Method::GET } else { method.clone() },
        drop_body: to_get,
        strip_credentials: !same_origin,
    }
}

/// Credential headers by name: hidden from `Debug`, never sent to another
/// origin on a redirect. The API-key names are the model providers'
/// (`x-api-key`: Anthropic, `api-key`: Azure, `x-goog-api-key`: Google).
/// Any other header joins them once its value is marked sensitive.
pub(crate) static CREDENTIAL_HEADERS: [HeaderName; 6] = [
    crate::http::header::AUTHORIZATION,
    crate::http::header::COOKIE,
    crate::http::header::PROXY_AUTHORIZATION,
    HeaderName::from_static("x-api-key"),
    HeaderName::from_static("api-key"),
    HeaderName::from_static("x-goog-api-key"),
];

/// A credential: a [`CREDENTIAL_HEADERS`] name, or a value marked
/// sensitive ([`HeaderValue::set_sensitive`]).
pub(crate) fn is_credential(name: &HeaderName, value: &HeaderValue) -> bool {
    value.is_sensitive() || CREDENTIAL_HEADERS.contains(name)
}

/// Remove every credential header (all values of a name one of whose
/// values is sensitive).
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn strip_credentials(headers: &mut HeaderMap) {
    while let Some((name, _)) = headers.iter().find(|(n, v)| is_credential(n, v)) {
        let name = name.clone();
        headers.remove(name);
    }
}

/// Headers describing a request body, dropped with it when a redirect
/// rewrites the method to `GET`.
#[cfg_attr(
    windows,
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) const BODY_HEADERS: [HeaderName; 5] = [
    crate::http::header::CONTENT_TYPE,
    crate::http::header::CONTENT_LENGTH,
    crate::http::header::CONTENT_ENCODING,
    crate::http::header::CONTENT_LANGUAGE,
    crate::http::header::CONTENT_LOCATION,
];

/// A URL's origin as every backend compares it (RFC 6454): `ws(s)` folded
/// onto `http(s)`, the default port explicit, the host without IPv6
/// brackets and compared case-insensitively.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Origin<'a> {
    /// `https` / `wss`.
    pub secure: bool,
    /// As written in the URL, minus IPv6 brackets.
    pub host: &'a str,
    pub port: u16,
}

impl<'a> Origin<'a> {
    pub(crate) fn of(url: &'a Url) -> Self {
        let secure = url.is_secure();
        Self {
            secure,
            host: crate::util::unbracket(url.host()),
            port: url.port().unwrap_or(if secure { 443 } else { 80 }),
        }
    }
}

impl PartialEq for Origin<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.secure == other.secure
            && self.port == other.port
            && self.host.eq_ignore_ascii_case(other.host)
    }
}

impl Eq for Origin<'_> {}

/// A decided redirect ([`next_hop`]), applied once the current hop's
/// request is done with.
#[derive(Debug)]
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) struct Hop {
    url: Url,
    method: Method,
    drop_body: bool,
    strip_credentials: bool,
}

#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
impl Hop {
    /// Rewrite `req` into the next hop's request (method, URL, body and
    /// body headers, credentials) and count the hop.
    pub(crate) fn apply(self, req: &mut Prepared, hops: &mut u32) {
        if self.drop_body {
            req.body = None;
            for h in &BODY_HEADERS {
                req.headers.remove(h);
            }
        }
        if self.strip_credentials {
            strip_credentials(&mut req.headers);
        }
        req.method = self.method;
        req.url = self.url;
        *hops += 1;
    }
}

/// The next request after a `status` response to `req`: `None` = deliver
/// the response (not a followable redirect, or no usable `Location`).
///
/// # Errors
/// [`NetError::TooManyRedirects`].
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn next_hop(
    req: &Prepared,
    hops: u32,
    status: u16,
    location: Option<&str>,
) -> Result<Option<Hop>, NetError> {
    let Some(url) = location.and_then(|l| crate::url::target(&req.url, l)) else {
        return Ok(None);
    };
    match redirect(hops, status, &req.method, &req.url, &url) {
        Redirect::Stop => Ok(None),
        Redirect::TooMany => Err(NetError::TooManyRedirects),
        Redirect::Follow {
            method,
            drop_body,
            strip_credentials,
        } => Ok(Some(Hop {
            url,
            method,
            drop_body,
            strip_credentials,
        })),
    }
}

/// A response's `Location` value, when it is text.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn location(headers: &HeaderMap) -> Option<&str> {
    headers.get(crate::http::header::LOCATION)?.to_str()
}

/// Remove `Content-Encoding` and (only if that was present)
/// `Content-Length` after the stack decoded the body, so the headers
/// describe the bytes the caller reads.
pub(crate) fn strip_decoded(headers: &mut HeaderMap) {
    if headers.remove(crate::http::header::CONTENT_ENCODING) {
        headers.remove(crate::http::header::CONTENT_LENGTH);
    }
}

/// The `Content-Length` a delivered body must match (RFC 9110 §8.6):
/// `None` for a bodyless status (1xx, 204, 304) or with `Transfer-Encoding`;
/// otherwise every value on every line, split on `,`, must parse
/// (`parse_u64`) and agree numerically.
pub fn expected_len(status: StatusCode, headers: &HeaderMap) -> Option<u64> {
    if crate::util::bodyless(status.as_u16())
        || headers.contains_key(crate::http::header::TRANSFER_ENCODING)
    {
        return None;
    }
    let mut len = None;
    for v in headers.get_all(crate::http::header::CONTENT_LENGTH) {
        for part in v.as_bytes().split(|&b| b == b',') {
            let n = crate::util::parse_u64(part.trim_ascii())?;
            if len.is_some_and(|l| l != n) {
                return None;
            }
            len = Some(n);
        }
    }
    len
}

/// Validate a status code from a backend (`100..=999`).
///
/// # Errors
/// [`NetError::Protocol`] (`invalid status N`).
pub(crate) fn status(code: u16) -> Result<StatusCode, NetError> {
    StatusCode::from_u16(code).map_err(|_| NetError::Protocol(format!("invalid status {code}")))
}

/// Whether a failed request goes out again (Chromium's
/// `ShouldResendRequest`): only when it went out on a reused connection
/// that closed or reset before any response byte. Never after a timeout,
/// response bytes, or on a fresh connection.
#[cfg_attr(
    not(any(windows, test)),
    expect(dead_code, reason = "the WinHTTP backend resends")
)]
pub(crate) const fn resend(reused: bool, lost_before_response: bool) -> bool {
    reused && lost_before_response
}

/// Most resends of one request under [`resend`].
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "the WinHTTP backend resends")
)]
pub(crate) const MAX_RESENDS: u8 = 50;

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn redirect_method_rewrite_and_strip() {
        let (a, b) = (uri("https://a.com/x"), uri("https://b.com/y"));
        assert_eq!(
            redirect(0, 302, &Method::POST, &a, &a),
            Redirect::Follow {
                method: Method::GET,
                drop_body: true,
                strip_credentials: false
            }
        );
        assert_eq!(
            redirect(0, 307, &Method::POST, &a, &b),
            Redirect::Follow {
                method: Method::POST,
                drop_body: false,
                strip_credentials: true
            }
        );
        assert!(matches!(
            redirect(0, 303, &Method::PUT, &a, &a),
            Redirect::Follow { method, .. } if method == Method::GET
        ));
        assert!(matches!(
            redirect(0, 303, &Method::HEAD, &a, &a),
            Redirect::Follow { method, .. } if method == Method::HEAD
        ));
        assert_eq!(redirect(10, 301, &Method::GET, &a, &a), Redirect::TooMany);
        assert_eq!(redirect(0, 304, &Method::GET, &a, &a), Redirect::Stop);
        assert!(matches!(
            redirect(0, 301, &Method::GET, &a, &uri("http://a.com/")),
            Redirect::Follow {
                strip_credentials: true,
                ..
            }
        ));
        assert!(matches!(
            redirect(0, 301, &Method::GET, &a, &uri("https://a.com:443/z")),
            Redirect::Follow {
                strip_credentials: false,
                ..
            }
        ));
    }

    #[test]
    fn decoded_headers_stripped() {
        let mut h = HeaderMap::new();
        h.insert(
            crate::http::header::CONTENT_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        h.insert(
            crate::http::header::CONTENT_LENGTH,
            HeaderValue::from_static("10"),
        );
        strip_decoded(&mut h);
        assert!(h.is_empty());
        let mut h = HeaderMap::new();
        h.insert(
            crate::http::header::CONTENT_LENGTH,
            HeaderValue::from_static("10"),
        );
        strip_decoded(&mut h);
        assert_eq!(h.len(), 1, "identity bodies keep their length");
    }

    #[test]
    fn repeated_lengths_are_one_length() {
        let len = |vals: &[&'static str]| {
            let mut h = HeaderMap::new();
            for v in vals {
                h.append(
                    crate::http::header::CONTENT_LENGTH,
                    HeaderValue::from_static(v),
                );
            }
            expected_len(StatusCode::OK, &h)
        };
        assert_eq!(len(&["5"]), Some(5));
        assert_eq!(len(&["5", "05"]), Some(5));
        assert_eq!(len(&["5, 5"]), Some(5));
        assert_eq!(len(&["5", "6"]), None);
        assert_eq!(len(&["x"]), None);
        assert_eq!(len(&["18446744073709551615"]), Some(u64::MAX));
        assert_eq!(len(&["18446744073709551616"]), None);
        assert_eq!(len(&[]), None);
        let mut h = HeaderMap::new();
        h.insert(
            crate::http::header::CONTENT_LENGTH,
            HeaderValue::from_static("5"),
        );
        assert_eq!(expected_len(StatusCode::NO_CONTENT, &h), None);
        assert_eq!(expected_len(StatusCode::NOT_MODIFIED, &h), None);
        h.insert(
            crate::http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        assert_eq!(expected_len(StatusCode::OK, &h), None);
    }

    #[test]
    fn origins_normalize() {
        let o = |s: &str| {
            let u = uri(s);
            let o = Origin::of(&u);
            (o.secure, o.host.to_owned(), o.port)
        };
        let same = |a: &str, b: &str| Origin::of(&uri(a)) == Origin::of(&uri(b));
        assert!(same("https://A.com/x", "https://a.com:443/y"));
        assert!(same("wss://a.com", "https://a.com"));
        assert!(same("ws://a.com", "http://a.com:80"));
        assert!(same("http://[::1]:8080/", "http://[::1]:8080/x"));
        assert!(!same("https://a.com", "http://a.com"));
        assert!(!same("https://a.com", "https://b.com"));
        assert_eq!(o("http://[::1]:8080/"), (false, "::1".into(), 8080));
    }

    #[test]
    fn small_rules() {
        assert!(resend(true, true) && !resend(false, true) && !resend(true, false));
        assert_eq!(millis(Duration::ZERO, 10), 1);
        assert_eq!(millis(Duration::from_secs(1), 10), 10);
        assert!(status(0).is_err() && status(1000).is_err() && status(999).is_ok());
    }
}
