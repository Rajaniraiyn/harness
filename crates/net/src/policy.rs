//! Consumer-visible policies, defined once and mapped by each backend onto
//! its native mechanism: timeouts, redirects (decision, credentials,
//! method rewrite), the delivered-length rule, proxies. Pure: no OS calls.

use std::time::Duration;

use crate::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use crate::url::Url;

use crate::error::NetError;
use crate::transport::Prepared;

/// Per-phase timeouts. `None` = no limit, except `connect` (60 s).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Timeouts {
    /// Whole exchange (head and body). Enforced by the core with an `rt`
    /// timer on every backend (virtual time under `rt::sim`): expiry
    /// cancels the transfer even while nobody polls; bytes already queued
    /// are still delivered, then [`crate::TimeoutPhase::Total`].
    pub total: Option<Duration>,
    /// Name resolution + transport + TLS handshake (native approximation).
    /// `None` = [`DEFAULT_CONNECT`]. Apple has no connect-phase knob.
    pub connect: Option<Duration>,
    /// No progress for this long (native approximation).
    pub idle: Option<Duration>,
}

impl Timeouts {
    /// Per-field override: `self` wins where set.
    #[must_use]
    pub fn or(self, fallback: Self) -> Self {
        Self {
            total: self.total.or(fallback.total),
            connect: self.connect.or(fallback.connect),
            idle: self.idle.or(fallback.idle),
        }
    }
}

/// Connect budget when none is given (`WinHTTP`'s own default), applied once
/// by the core so a dead route fails alike on every backend.
pub const DEFAULT_CONNECT: Duration = Duration::from_secs(60);

/// [`Timeouts`] with [`DEFAULT_CONNECT`] applied: what a backend sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EffectiveTimeouts {
    /// Enforced by the core (backends ignore it); `None` = no limit.
    pub total: Option<Duration>,
    /// Native connect deadline.
    pub connect: Duration,
    /// Native no-progress deadline; `None` = no limit.
    pub idle: Option<Duration>,
}

impl From<Timeouts> for EffectiveTimeouts {
    fn from(t: Timeouts) -> Self {
        Self {
            total: t.total,
            connect: t.connect.unwrap_or(DEFAULT_CONNECT),
            idle: t.idle,
        }
    }
}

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

/// Redirect policy. Method rewriting follows RFC 9110 §15.4 as browsers do
/// (301/302 `POST` → `GET`, 303 non-`HEAD` → `GET`, 307/308 keep), and
/// credentials are dropped when the target origin changes. A redirect that
/// is not followed is returned as the 3xx response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Redirects {
    /// Maximum hops; `0` = never follow. Exceeding it fails with
    /// [`NetError::TooManyRedirects`].
    pub max: u8,
}

impl Redirects {
    /// Never follow.
    pub const NONE: Self = Self { max: 0 };

    /// `true` when any redirect may be followed.
    pub const fn follows(self) -> bool {
        self.max > 0
    }
}

impl Default for Redirects {
    fn default() -> Self {
        Self { max: 10 }
    }
}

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

/// Decide one redirect hop (`hops` = redirects already followed).
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) fn redirect(
    policy: Redirects,
    hops: u32,
    status: u16,
    method: &Method,
    from: &Url,
    to: &Url,
) -> Redirect {
    decide(
        policy,
        hops,
        status,
        method,
        Origin::of(from) == Origin::of(to),
    )
}

/// [`redirect`] once the origin comparison is made (`same_origin`).
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP follows redirects itself")
)]
pub(crate) fn decide(
    policy: Redirects,
    hops: u32,
    status: u16,
    method: &Method,
    same_origin: bool,
) -> Redirect {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) || !policy.follows() {
        return Redirect::Stop;
    }
    if hops >= u32::from(policy.max) {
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
    for name in &CREDENTIAL_HEADERS {
        headers.remove(name);
    }
    let marked: Vec<HeaderName> = headers
        .iter()
        .filter(|(_, v)| v.is_sensitive())
        .map(|(n, _)| n.clone())
        .collect();
    for name in marked {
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
    match redirect(req.redirects, hops, status, &req.method, &req.url, &url) {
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

/// HTTP version of a negotiated ALPN protocol id (`h3-29` drafts and
/// `quic/…` names count as HTTP/3).
#[cfg_attr(
    not(any(target_vendor = "apple", test)),
    expect(dead_code, reason = "Apple reports ALPN ids")
)]
pub(crate) fn alpn_version(id: &str) -> Option<crate::http::Version> {
    match id {
        "http/1.0" => Some(crate::http::Version::Http10),
        "http/1.1" => Some(crate::http::Version::Http11),
        "h2" => Some(crate::http::Version::Http2),
        p if p.starts_with("h3") || p.starts_with("quic") => Some(crate::http::Version::Http3),
        _ => None,
    }
}

/// Proxy selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProxyOptions {
    /// The system proxy (WPAD / PAC / settings / `*_proxy` env, as the OS
    /// defines it).
    #[default]
    System,
    /// Connect directly.
    None,
    /// Explicit proxies, parsed once by [`ProxyOptions::custom`].
    Custom(CustomProxy),
}

/// Parsed explicit proxy configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CustomProxy {
    /// Proxy for `http://` / `ws://` targets.
    pub http: Option<ProxyUrl>,
    /// Proxy for `https://` / `wss://` targets.
    pub https: Option<ProxyUrl>,
    /// Bypass patterns: `host`, `*.domain` (proper subdomains), `<local>`
    /// (single-label names), `*`; lowercase, trimmed.
    pub bypass: Vec<Box<str>>,
}

impl CustomProxy {
    /// `host` (lowercase, no IPv6 brackets) matches a bypass entry.
    pub fn bypasses(&self, host: &str) -> bool {
        self.bypass.iter().any(|p| match &**p {
            "*" => true,
            "<local>" => !host.contains(['.', ':']),
            p => p.strip_prefix("*.").map_or(host == p, |d| {
                host.strip_suffix(d)
                    .is_some_and(|sub| sub.ends_with('.') && sub.len() > 1)
            }),
        })
    }

    /// The proxy for `target`: `https` / `wss` use the `https` proxy (else
    /// the `http` one), everything else the `http` one.
    pub fn for_target(&self, target: &Url) -> Option<&ProxyUrl> {
        if target.is_secure() {
            self.https.as_ref().or(self.http.as_ref())
        } else {
            self.http.as_ref()
        }
    }
}

/// How a client talks to its proxy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProxyScheme {
    /// Plaintext to the proxy (HTTPS targets tunnel through `CONNECT`).
    #[default]
    Http,
    /// TLS to the proxy itself. Backends that cannot do that fail with
    /// [`NetError::Unsupported`] instead of going plaintext.
    Https,
}

/// An HTTP proxy: `[http://|https://]host[:port][/]` (scheme default
/// `http`, port default 8080). Credentials, a path or a query are
/// rejected, never silently dropped. `Display` is `host:port`. Parsing is
/// the only way to build one, so every `ProxyUrl` is a valid proxy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyUrl {
    host: Box<str>,
    port: u16,
    scheme: ProxyScheme,
}

impl ProxyUrl {
    /// Host name or IP literal (IPv6 without brackets).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// TCP port (never 0).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Plaintext or TLS to the proxy.
    pub fn scheme(&self) -> ProxyScheme {
        self.scheme
    }
}

impl std::fmt::Display for ProxyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

impl std::str::FromStr for ProxyUrl {
    type Err = NetError;

    /// # Errors
    /// [`NetError::Invalid`]; the input is never echoed (it may carry
    /// credentials put there by mistake).
    fn from_str(raw: &str) -> Result<Self, NetError> {
        let raw = raw.trim();
        let bad = || NetError::Invalid("proxy url: want [http(s)://]host[:port][/]".into());
        let (scheme, rest) = match raw.split_once("://") {
            None => (ProxyScheme::Http, raw),
            Some((s, rest)) if s.eq_ignore_ascii_case("http") => (ProxyScheme::Http, rest),
            Some((s, rest)) if s.eq_ignore_ascii_case("https") => (ProxyScheme::Https, rest),
            Some(_) => return Err(bad()),
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port, valid) = if let Some(v6) = authority.strip_prefix('[') {
            let (ip, port) = v6.split_once(']').ok_or_else(bad)?;
            (ip, port, ip.parse::<std::net::Ipv6Addr>().is_ok())
        } else {
            let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            let name = host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
            (host, port, !host.is_empty() && name)
        };
        if !valid {
            return Err(bad());
        }
        let port = match port.strip_prefix(':') {
            None if port.is_empty() => 8080,
            Some(digits) => crate::util::parse_u64(digits.as_bytes())
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p != 0)
                .ok_or_else(bad)?,
            None => return Err(bad()),
        };
        Ok(Self {
            host: host.into(),
            port,
            scheme,
        })
    }
}

impl ProxyOptions {
    /// Explicit proxies; `bypass` is a `,` / `;` / whitespace separated
    /// list (`.domain` means `*.domain`).
    ///
    /// # Errors
    /// [`NetError::Invalid`] for an unparsable URL or when neither proxy is given.
    pub fn custom(
        http: Option<&str>,
        https: Option<&str>,
        bypass: Option<&str>,
    ) -> Result<Self, NetError> {
        let http = http.map(str::parse).transpose()?;
        let https = https.map(str::parse).transpose()?;
        if http.is_none() && https.is_none() {
            return Err(NetError::Invalid("custom proxy needs http or https".into()));
        }
        let bypass = bypass
            .unwrap_or("")
            .split([',', ';', ' ', '\t', '\n'])
            .filter(|s| !s.is_empty())
            .map(|s| {
                let s = s.to_ascii_lowercase();
                match s.strip_prefix('.') {
                    Some(rest) => format!("*.{rest}").into_boxed_str(),
                    None => s.into_boxed_str(),
                }
            })
            .collect();
        Ok(Self::Custom(CustomProxy {
            http,
            https,
            bypass,
        }))
    }

    /// `true` when a custom proxy needs TLS to the proxy itself.
    #[cfg_attr(
        all(target_os = "linux", not(test)),
        expect(dead_code, reason = "curl speaks TLS to proxies")
    )]
    pub(crate) fn wants_tls_proxy(&self) -> bool {
        matches!(self, Self::Custom(c) if c.http.iter().chain(&c.https).any(|p| p.scheme == ProxyScheme::Https))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn bypass_patterns() {
        let proxy = |bypass: &[&str]| CustomProxy {
            http: None,
            https: None,
            bypass: bypass.iter().map(|&b| b.into()).collect(),
        };
        let b = proxy(&["corp.example", "*.internal", "<local>"]);
        assert!(b.bypasses("corp.example"));
        assert!(!b.bypasses("www.corp.example"));
        assert!(b.bypasses("a.b.internal"));
        assert!(!b.bypasses("internal.example"));
        assert!(!b.bypasses("xinternal.example"));
        assert!(b.bypasses("intranet"));
        assert!(!b.bypasses("example.com"));
        assert!(proxy(&["*"]).bypasses("anything.com"));
    }

    #[test]
    fn redirect_method_rewrite_and_strip() {
        let (a, b) = (uri("https://a.com/x"), uri("https://b.com/y"));
        let p = Redirects::default();
        assert_eq!(
            redirect(p, 0, 302, &Method::POST, &a, &a),
            Redirect::Follow {
                method: Method::GET,
                drop_body: true,
                strip_credentials: false
            }
        );
        assert_eq!(
            redirect(p, 0, 307, &Method::POST, &a, &b),
            Redirect::Follow {
                method: Method::POST,
                drop_body: false,
                strip_credentials: true
            }
        );
        assert!(matches!(
            redirect(p, 0, 303, &Method::PUT, &a, &a),
            Redirect::Follow { method, .. } if method == Method::GET
        ));
        assert!(matches!(
            redirect(p, 0, 303, &Method::HEAD, &a, &a),
            Redirect::Follow { method, .. } if method == Method::HEAD
        ));
        assert_eq!(
            redirect(p, 10, 301, &Method::GET, &a, &a),
            Redirect::TooMany
        );
        assert_eq!(
            redirect(Redirects::NONE, 0, 301, &Method::GET, &a, &a),
            Redirect::Stop
        );
        assert_eq!(redirect(p, 0, 304, &Method::GET, &a, &a), Redirect::Stop);
        assert!(matches!(
            redirect(p, 0, 301, &Method::GET, &a, &uri("http://a.com/")),
            Redirect::Follow {
                strip_credentials: true,
                ..
            }
        ));
        assert!(matches!(
            redirect(p, 0, 301, &Method::GET, &a, &uri("https://a.com:443/z")),
            Redirect::Follow {
                strip_credentials: false,
                ..
            }
        ));
    }

    #[test]
    fn proxy_parsing() {
        let p = ProxyOptions::custom(Some("proxy:3128"), None, Some(".corp, localhost;<local>"))
            .unwrap();
        let ProxyOptions::Custom(c) = p else {
            panic!("custom")
        };
        assert_eq!(c.http.as_ref().unwrap().to_string(), "proxy:3128");
        assert_eq!(c.for_target(&uri("https://x/")), c.http.as_ref());
        assert_eq!(
            &*c.bypass,
            ["*.corp".into(), "localhost".into(), "<local>".into()]
        );
        let u: ProxyUrl = "http://[::1]".parse().unwrap();
        assert_eq!((u.host(), u.port()), ("::1", 8080));
        assert_eq!(u.to_string(), "[::1]:8080");
        assert!("socks5://h:1".parse::<ProxyUrl>().is_err());
        assert!(ProxyOptions::custom(None, None, None).is_err());
        let u: ProxyUrl = "HTTPS://Proxy.example:443/".parse().unwrap();
        assert_eq!((u.scheme(), u.port()), (ProxyScheme::Https, 443));
        for bad in [
            "http://user:pass@proxy:3128",
            "http://proxy:3128/path",
            "http://proxy:3128/?q",
            "http://:3128",
            "http://proxy:99999",
            "http://proxy:0",
            "http://[fffff]:3128",
            "http://[1.2.3.4]:3128",
            "",
        ] {
            assert!(bad.parse::<ProxyUrl>().is_err(), "{bad}");
        }
        let err = "http://user:s3cret@proxy:3128"
            .parse::<ProxyUrl>()
            .unwrap_err();
        assert!(!err.to_string().contains("s3cret"), "{err}");
        assert!(
            ProxyOptions::custom(None, Some("https://p:1"), None)
                .unwrap()
                .wants_tls_proxy()
        );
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
        assert_eq!(alpn_version("h3-29"), Some(crate::http::Version::Http3));
        assert_eq!(alpn_version("h2"), Some(crate::http::Version::Http2));
        assert_eq!(alpn_version("spdy"), None);
        assert!(status(0).is_err() && status(1000).is_err() && status(999).is_ok());
        let t = EffectiveTimeouts::from(Timeouts::default());
        assert_eq!(t.connect, DEFAULT_CONNECT);
    }
}
