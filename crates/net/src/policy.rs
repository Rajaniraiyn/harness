//! Consumer-visible policies, defined once and mapped by each backend onto
//! its native mechanism (see `platform/mod.rs` for the mapping table).

use std::time::Duration;

use http::{HeaderMap, Uri};

use crate::error::NetError;

/// Per-phase timeouts. `None` = no limit, except `connect` (60 s).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Timeouts {
    /// Whole exchange (headers + body). Enforced by the core with an `rt`
    /// timer on every OS, so it fires identically everywhere: expiry
    /// cancels the transfer even while nobody polls; bytes already queued
    /// are still delivered, then [`crate::TimeoutPhase::Total`].
    pub total: Option<Duration>,
    /// Name resolution + transport + TLS handshake (native; per-OS
    /// approximations in `platform/mod.rs`). `None` = 60 s (Apple has no
    /// connect-phase timeout and only the OS's own applies).
    pub connect: Option<Duration>,
    /// No progress for this long (native: the gap between received bytes,
    /// a stalled upload; per-OS approximations in `platform/mod.rs`).
    pub idle: Option<Duration>,
}

impl Timeouts {
    /// Per-field override: `self` wins where set.
    #[inline]
    #[must_use]
    pub fn or(self, fallback: Self) -> Self {
        Self {
            total: self.total.or(fallback.total),
            connect: self.connect.or(fallback.connect),
            idle: self.idle.or(fallback.idle),
        }
    }
}

/// Redirect policy. Method rewriting follows RFC 9110 §15.4 as browsers do
/// (301/302 `POST` → `GET`, 303 non-`HEAD` → `GET`, 307/308 keep), and
/// `Authorization` / `Cookie` / `Proxy-Authorization` are dropped when the
/// target origin changes. A redirect that is not followed is returned as
/// the 3xx response.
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
    #[inline]
    pub const fn follows(self) -> bool {
        self.max > 0
    }
}

impl Default for Redirects {
    #[inline]
    fn default() -> Self {
        Self { max: 10 }
    }
}

/// Outcome of [`redirect`] for one hop.
#[cfg(any(
    target_vendor = "apple",
    feature = "winsock-transport",
    target_os = "android",
    test,
    kani
))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Redirect {
    /// Deliver the 3xx response to the caller.
    Stop,
    /// Follow; `method` is the method of the next request.
    Follow {
        method: http::Method,
        /// Drop the request body (method rewritten to `GET`).
        drop_body: bool,
        /// Origin changed: strip credentials.
        strip_credentials: bool,
    },
    /// Hop limit exceeded.
    TooMany,
}

/// Decide one redirect hop (`hops` = redirects already followed). Backends
/// whose stack asks per hop (Apple, Android) or that follow redirects
/// themselves (the Winsock transport, through `follow`) call this; curl
/// and WinHTTP get the same policy through native options.
#[cfg(any(
    target_vendor = "apple",
    feature = "winsock-transport",
    target_os = "android",
    test,
    kani
))]
pub(crate) fn redirect(
    policy: Redirects,
    hops: u32,
    status: u16,
    method: &http::Method,
    from: &Uri,
    to: &Uri,
) -> Redirect {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) || !policy.follows() {
        return Redirect::Stop;
    }
    if hops >= u32::from(policy.max) {
        return Redirect::TooMany;
    }
    let to_get = match status {
        301 | 302 => *method == http::Method::POST,
        303 => *method != http::Method::HEAD && *method != http::Method::GET,
        _ => false,
    };
    Redirect::Follow {
        method: if to_get {
            http::Method::GET
        } else {
            method.clone()
        },
        drop_body: to_get,
        strip_credentials: Origin::of(from) != Origin::of(to),
    }
}

/// Headers removed on a cross-origin redirect.
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) const CREDENTIAL_HEADERS: [http::HeaderName; 3] = [
    http::header::AUTHORIZATION,
    http::header::COOKIE,
    http::header::PROXY_AUTHORIZATION,
];

/// A URL's origin as every backend compares it (RFC 6454): `ws(s)` folded
/// onto `http(s)`, the default port explicit, the host without IPv6
/// brackets and compared case-insensitively.
#[cfg(any(not(target_os = "linux"), test, kani))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Origin<'a> {
    /// `https` / `wss`.
    pub secure: bool,
    /// As written in the URL, minus IPv6 brackets.
    pub host: &'a str,
    pub port: u16,
}

#[cfg(any(not(target_os = "linux"), test, kani))]
impl<'a> Origin<'a> {
    /// `None` without a scheme or a host.
    pub(crate) fn of(uri: &'a Uri) -> Option<Self> {
        let scheme = uri.scheme_str()?;
        let secure = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss");
        let host = crate::util::unbracket(uri.host().filter(|h| !h.is_empty())?);
        Some(Self {
            secure,
            host,
            port: uri.port_u16().unwrap_or(if secure { 443 } else { 80 }),
        })
    }
}

#[cfg(any(not(target_os = "linux"), test, kani))]
impl PartialEq for Origin<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.secure == other.secure
            && self.port == other.port
            && self.host.eq_ignore_ascii_case(other.host)
    }
}

#[cfg(any(not(target_os = "linux"), test, kani))]
impl Eq for Origin<'_> {}

/// Headers describing a request body, dropped with it when a redirect
/// rewrites the method to `GET`.
#[cfg(any(
    target_vendor = "apple",
    feature = "winsock-transport",
    target_os = "android"
))]
pub(crate) const BODY_HEADERS: [http::HeaderName; 5] = [
    http::header::CONTENT_TYPE,
    http::header::CONTENT_LENGTH,
    http::header::CONTENT_ENCODING,
    http::header::CONTENT_LANGUAGE,
    http::header::CONTENT_LOCATION,
];

/// Follow one redirect of `req` (`hops` = redirects already followed) per
/// [`redirect`]: `Ok(true)` = `req` now targets `location` resolved against
/// it ([`target`]), with method / body / body headers / credentials
/// rewritten and `hops` incremented; `Ok(false)` = deliver the response
/// (not a followable redirect, or no usable `Location`).
///
/// # Errors
/// [`NetError::TooManyRedirects`].
#[cfg(any(feature = "winsock-transport", target_os = "android"))]
pub(crate) fn follow(
    req: &mut crate::platform::Prepared,
    hops: &mut u32,
    status: u16,
    location: Option<&str>,
) -> Result<bool, NetError> {
    let Some(next) = location.and_then(|l| target(&req.uri, l)) else {
        return Ok(false);
    };
    let (method, drop_body, strip_credentials) =
        match redirect(req.redirects, *hops, status, &req.method, &req.uri, &next) {
            Redirect::Stop => return Ok(false),
            Redirect::TooMany => return Err(NetError::TooManyRedirects),
            Redirect::Follow {
                method,
                drop_body,
                strip_credentials,
            } => (method, drop_body, strip_credentials),
        };
    if drop_body {
        req.body = None;
        for h in &BODY_HEADERS {
            req.headers.remove(h);
        }
    }
    if strip_credentials {
        for h in &CREDENTIAL_HEADERS {
            req.headers.remove(h);
        }
    }
    req.method = method;
    req.url = next.to_string();
    req.uri = next;
    *hops += 1;
    Ok(true)
}

/// A response's `Location` value, when it is text.
#[cfg(any(feature = "winsock-transport", target_os = "android"))]
pub(crate) fn location(headers: &HeaderMap) -> Option<&str> {
    headers.get(http::header::LOCATION)?.to_str().ok()
}

/// The absolute URL a `Location` value points to from `base` (RFC 3986
/// §5.2, fragment dropped), when its scheme fits `base`'s: `http(s)` for
/// HTTP, `ws(s)` for a WebSocket upgrade (an `http(s)` target maps onto it).
#[cfg(any(feature = "winsock-transport", target_os = "android", test))]
pub(crate) fn target(base: &Uri, location: &str) -> Option<Uri> {
    let next = resolve_reference(base, location.trim())?;
    let ws = matches!(base.scheme_str(), Some("ws" | "wss"));
    let scheme = match (next.scheme_str()?, ws) {
        ("http" | "https", false) | ("ws" | "wss", true) => return Some(next),
        ("http", true) => "ws",
        ("https", true) => "wss",
        _ => return None,
    };
    let mut parts = next.into_parts();
    parts.scheme = Some(scheme.parse().ok()?);
    Uri::from_parts(parts).ok()
}

/// RFC 3986 §5.2 resolution of `reference` against `base` (fragment dropped).
#[cfg(any(feature = "winsock-transport", target_os = "android", test))]
fn resolve_reference(base: &Uri, reference: &str) -> Option<Uri> {
    let reference = reference.split('#').next().unwrap_or("");
    if crate::has_scheme(reference) {
        return reference.parse().ok();
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?.as_str();
    let out = if let Some(rest) = reference.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else {
        let base_path = base.path();
        let (path, query) = match reference.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (reference, None),
        };
        let merged = if path.is_empty() {
            base_path.to_owned()
        } else if path.starts_with('/') {
            path.to_owned()
        } else {
            let dir = base_path.rfind('/').map_or("/", |i| &base_path[..=i]);
            format!("{dir}{path}")
        };
        let mut s = format!("{scheme}://{authority}{}", remove_dot_segments(&merged));
        // An empty reference keeps the base query.
        if let Some(q) = query.or_else(|| if path.is_empty() { base.query() } else { None }) {
            s.push('?');
            s.push_str(q);
        }
        s
    };
    out.parse().ok()
}

/// RFC 3986 §5.2.4.
#[cfg(any(feature = "winsock-transport", target_os = "android", test))]
fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut segments = path.split('/').peekable();
    while let Some(seg) = segments.next() {
        if seg == ".." && out.len() > 1 {
            out.pop();
        }
        match seg {
            // A trailing dot segment leaves the path ending in `/`.
            "." | ".." if segments.peek().is_none() => out.push(""),
            "." | ".." => {}
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    if joined.starts_with('/') {
        joined
    } else {
        format!("/{joined}")
    }
}

/// Remove `Content-Encoding` / `Content-Length` after the stack decoded the
/// body, so headers describe the bytes the caller actually reads.
pub(crate) fn strip_decoded(headers: &mut HeaderMap) {
    if headers.remove(http::header::CONTENT_ENCODING).is_some() {
        headers.remove(http::header::CONTENT_LENGTH);
    }
}

/// Whether a failed request goes out again: one rule for both Windows
/// stacks, Chromium's `HttpNetworkTransaction::ShouldResendRequest`. Only
/// when it was sent on a reused (kept-alive) connection and that connection
/// closed or reset before any response byte arrived, whatever the method:
/// the race of a server closing an idle connection as the request reached
/// it, which it never processed. Never after a timeout, after response
/// bytes, or on a fresh connection. Each resend may meet another stale
/// pooled connection (a server closing all its idle ones at once), so the
/// rule applies again, up to [`MAX_RESENDS`] times (Chromium's
/// `kMaxRetryAttemptsOnConnectionErrors`); a fresh connection ends it. The
/// trade-off Chromium accepts too: a server that read the whole request,
/// then dropped the connection without a byte of answer, gets it again.
#[cfg(windows)]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the rule is two facts about the failure"
)]
pub(crate) const fn resend(reused: bool, lost_before_response: bool) -> bool {
    reused && lost_before_response
}

/// Most resends of one request under [`resend`].
#[cfg(windows)]
pub(crate) const MAX_RESENDS: u8 = 50;

/// Validate a status code from a backend.
#[cfg(any(not(windows), feature = "winsock-transport", test))]
pub(crate) fn status(code: u16) -> Result<http::StatusCode, NetError> {
    http::StatusCode::from_u16(code)
        .map_err(|_| NetError::Protocol(format!("invalid status {code}")))
}

/// Proxy selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProxyOptions {
    /// System proxy (WPAD / PAC / settings / `*_proxy` env, as the OS defines).
    #[default]
    System,
    /// Connect directly.
    None,
    /// Explicit proxies, parsed once by [`ProxyOptions::custom`].
    Custom(CustomProxy),
}

/// Parsed explicit proxy configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProxy {
    /// Proxy for `http://` / `ws://` targets.
    pub http: Option<ProxyUrl>,
    /// Proxy for `https://` / `wss://` targets.
    pub https: Option<ProxyUrl>,
    /// Bypass patterns: `host`, `*.domain` (any subdomain), `<local>`;
    /// lowercase, trimmed.
    pub bypass: Vec<Box<str>>,
}

impl CustomProxy {
    /// `host` (lowercase, no IPv6 brackets) matches a [`Self::bypass`]
    /// entry: `host`, `*.domain` (any subdomain), `<local>` (single-label
    /// names), `*`.
    #[cfg(any(feature = "winsock-transport", target_os = "android", test))]
    pub(crate) fn bypasses(&self, host: &str) -> bool {
        self.bypass.iter().any(|p| match &**p {
            "*" => true,
            "<local>" => !host.contains(['.', ':']),
            p => p.strip_prefix("*.").map_or(host == p, |d| {
                host.strip_suffix(d)
                    .is_some_and(|sub| sub.ends_with('.') && sub.len() > 1)
            }),
        })
    }

    /// Proxy for `target` (`https` / `wss` use the `https` proxy, else `http`).
    #[inline]
    pub fn for_target(&self, target: &Uri) -> Option<&ProxyUrl> {
        if matches!(target.scheme_str(), Some("https" | "wss")) {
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
    /// `http://`: plaintext to the proxy (HTTPS targets tunnel through
    /// `CONNECT`).
    #[default]
    Http,
    /// `https://`: TLS to the proxy itself. Backends that cannot do that
    /// fail with [`NetError::Unsupported`] instead of going plaintext.
    Https,
}

/// An HTTP proxy: `[http://|https://]host[:port][/]` (scheme default
/// `http`, port default 8080). Credentials, a path or a query in the URL
/// are rejected, never silently dropped (proxy authentication goes through
/// the OS: Negotiate / NTLM, or a proxy-authorization header). `Display` is
/// `host:port`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyUrl {
    /// Host name or IP literal (IPv6 without brackets).
    pub host: Box<str>,
    /// TCP port.
    pub port: u16,
    /// Plaintext or TLS to the proxy.
    pub scheme: ProxyScheme,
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

    fn from_str(raw: &str) -> Result<Self, NetError> {
        let raw = raw.trim();
        let bad = || NetError::Invalid(format!("proxy url {raw:?}"));
        let (scheme, rest) = match raw.split_once("://") {
            None => (ProxyScheme::Http, raw),
            Some((s, rest)) if s.eq_ignore_ascii_case("http") => (ProxyScheme::Http, rest),
            Some((s, rest)) if s.eq_ignore_ascii_case("https") => (ProxyScheme::Https, rest),
            Some(_) => return Err(bad()),
        };
        // Nothing but an optional `/` after the authority.
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        // `host[:port]` / `[v6][:port]`; userinfo, a path or a query fails
        // the host or port check.
        let (host, port, chars): (_, _, fn(u8) -> bool) = if let Some(v6) =
            authority.strip_prefix('[')
        {
            let (ip, port) = v6.split_once(']').ok_or_else(bad)?;
            (ip, port, |b| {
                b.is_ascii_hexdigit() || b == b':' || b == b'.'
            })
        } else {
            let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            (host, port, |b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')
            })
        };
        if host.is_empty() || !host.bytes().all(chars) {
            return Err(bad());
        }
        let port = match port.strip_prefix(':') {
            None if port.is_empty() => 8080,
            Some(digits) => crate::util::parse_u64(digits.as_bytes())
                .and_then(|p| u16::try_from(p).ok())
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
    /// Explicit proxies; `bypass` is a `,` / `;` / whitespace separated list.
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
                // `.domain` (curl / env style) == `*.domain`.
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
}

#[cfg(test)]
mod tests {
    use super::{ProxyScheme, ProxyUrl};

    /// Arbitrary input never panics; what parses is a usable proxy whose
    /// `Display` parses back to itself.
    #[test]
    fn proxy_url_parse_is_total() {
        const TOKENS: &[&str] = &[
            "http://",
            "https://",
            "HTTP://",
            "socks5://",
            "[",
            "]",
            "::1",
            ":",
            "@",
            "/",
            "?",
            "#",
            "%",
            "proxy",
            "a.b",
            "8080",
            "0",
            "65535",
            "99999",
            " ",
            "\t",
            "\u{e9}",
            "-",
            "*",
        ];
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..20_000 {
            let raw: String = (0..rnd() % 8)
                .map(|_| TOKENS[(rnd() % TOKENS.len() as u64) as usize])
                .collect();
            if let Ok(p) = raw.parse::<ProxyUrl>() {
                assert!(!p.host.is_empty(), "{raw:?}");
                let scheme = if p.scheme == ProxyScheme::Https {
                    "https"
                } else {
                    "http"
                };
                let back: ProxyUrl = format!("{scheme}://{p}").parse().expect("display reparses");
                assert_eq!(back, p, "{raw:?}");
            }
        }
    }

    #[test]
    fn bypass_patterns() {
        let proxy = |bypass: &[&str]| super::CustomProxy {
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

    use super::*;
    use http::Method;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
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
            Redirect::Follow {
                method: Method::GET,
                ..
            }
        ));
        assert!(matches!(
            redirect(p, 0, 303, &Method::HEAD, &a, &a),
            Redirect::Follow {
                method: Method::HEAD,
                ..
            }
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
        // Same host, other port / scheme = other origin.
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
        let ProxyOptions::Custom(c) = p else { panic!() };
        assert_eq!(c.http.as_ref().unwrap().to_string(), "proxy:3128");
        assert_eq!(c.for_target(&uri("https://x/")), c.http.as_ref());
        assert_eq!(CREDENTIAL_HEADERS.len(), 3);
        assert_eq!(
            &*c.bypass,
            ["*.corp".into(), "localhost".into(), "<local>".into()]
        );
        let u: ProxyUrl = "http://[::1]".parse().unwrap();
        assert_eq!((&*u.host, u.port), ("::1", 8080));
        assert_eq!(u.to_string(), "[::1]:8080");
        assert!("socks5://h:1".parse::<ProxyUrl>().is_err());
        assert!(ProxyOptions::custom(None, None, None).is_err());
        let u: ProxyUrl = "HTTPS://Proxy.example:443/".parse().unwrap();
        assert_eq!((u.scheme, u.port), (ProxyScheme::Https, 443));
        for bad in [
            "http://user:pass@proxy:3128",
            "http://proxy:3128/path",
            "http://proxy:3128/?q",
            "http://:3128",
            "http://proxy:99999",
            "",
        ] {
            assert!(bad.parse::<ProxyUrl>().is_err(), "{bad}");
        }
    }

    #[test]
    fn decoded_headers_stripped() {
        let mut h = HeaderMap::new();
        h.insert(http::header::CONTENT_ENCODING, "gzip".parse().unwrap());
        h.insert(http::header::CONTENT_LENGTH, "10".parse().unwrap());
        strip_decoded(&mut h);
        assert!(h.is_empty());
        let mut h = HeaderMap::new();
        h.insert(http::header::CONTENT_LENGTH, "10".parse().unwrap());
        strip_decoded(&mut h);
        assert_eq!(h.len(), 1, "identity bodies keep their length");
    }

    #[test]
    fn location_resolution() {
        let base = uri("https://a.example:8443/dir/page?q=1");
        let r = |l: &str| target(&base, l).map(|u| u.to_string());
        assert_eq!(r("http://b/x").as_deref(), Some("http://b/x"));
        assert_eq!(r("//c/y").as_deref(), Some("https://c/y"));
        assert_eq!(r("/z#frag").as_deref(), Some("https://a.example:8443/z"));
        assert_eq!(
            r("next").as_deref(),
            Some("https://a.example:8443/dir/next")
        );
        assert_eq!(
            r("?p=2").as_deref(),
            Some("https://a.example:8443/dir/page?p=2")
        );
        assert_eq!(r("ws://a.example/"), None, "ws target for an http request");
        assert_eq!(r("ftp://a.example/"), None);
    }

    #[test]
    fn resolves_references() {
        let base = uri("https://a.example/b/c/d?q");
        let r = |s: &str| resolve_reference(&base, s).map(|u| u.to_string());
        assert_eq!(r("g").as_deref(), Some("https://a.example/b/c/g"));
        assert_eq!(r("/g?x=1").as_deref(), Some("https://a.example/g?x=1"));
        assert_eq!(
            r("//other.example/p").as_deref(),
            Some("https://other.example/p")
        );
        assert_eq!(r("../g").as_deref(), Some("https://a.example/b/g"));
        assert_eq!(r("./").as_deref(), Some("https://a.example/b/c/"));
        assert_eq!(r(".").as_deref(), Some("https://a.example/b/c/"));
        assert_eq!(r("..").as_deref(), Some("https://a.example/b/"));
        assert_eq!(
            r("g/./h/../i").as_deref(),
            Some("https://a.example/b/c/g/i")
        );
        assert_eq!(r("?y").as_deref(), Some("https://a.example/b/c/d?y"));
        assert_eq!(r("").as_deref(), Some("https://a.example/b/c/d?q"));
        assert_eq!(r("http://x.example/").as_deref(), Some("http://x.example/"));
        assert_eq!(r("../../../g").as_deref(), Some("https://a.example/g"));
    }

    #[test]
    fn websocket_targets() {
        let f = |s: &str| target(&uri("wss://b.example/"), s).map(|u| u.to_string());
        assert_eq!(
            f("https://a.example/p?q").as_deref(),
            Some("wss://a.example/p?q")
        );
        assert_eq!(
            f("http://a.example:8080/").as_deref(),
            Some("ws://a.example:8080/")
        );
        assert_eq!(f("ws://a.example/").as_deref(), Some("ws://a.example/"));
        assert_eq!(f("ftp://a.example/"), None);
    }

    #[test]
    fn origins_normalize() {
        let o = |s: &str| Origin::of(&uri(s)).map(|o| (o.secure, o.host.to_owned(), o.port));
        let same = |a: &str, b: &str| Origin::of(&uri(a)) == Origin::of(&uri(b));
        assert!(same("https://A.com/x", "https://a.com:443/y"));
        assert!(same("wss://a.com", "https://a.com"));
        assert!(same("ws://a.com", "http://a.com:80"));
        assert!(same("http://[::1]:8080/", "http://[::1]:8080/x"));
        assert!(!same("https://a.com", "http://a.com"));
        assert!(!same("https://a.com", "https://b.com"));
        assert_eq!(o("http://[::1]:8080/"), Some((false, "::1".into(), 8080)));
        assert_eq!(o("/relative"), None);
    }
}

#[cfg(kani)]
mod verify {
    use super::*;
    use http::Method;

    /// Any status / hop count: never panics, follows only 30[12378] within the limit.
    #[kani::proof]
    fn redirect_decision_total() {
        let status: u16 = kani::any();
        let hops: u32 = kani::any();
        let max: u8 = kani::any();
        let post: bool = kani::any();
        let method = if post { Method::POST } else { Method::GET };
        let u = Uri::from_static("https://a/");
        match redirect(Redirects { max }, hops, status, &method, &u, &u) {
            Redirect::Follow { .. } => {
                assert!(hops < u32::from(max));
                assert!(matches!(status, 301 | 302 | 303 | 307 | 308));
            }
            Redirect::TooMany => assert!(hops >= u32::from(max) && max > 0),
            Redirect::Stop => {}
        }
    }
}
