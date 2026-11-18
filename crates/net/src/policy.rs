//! Consumer-visible policies, defined once and mapped by each backend onto
//! its native mechanism (see `platform/mod.rs` for the mapping table).

use std::time::Duration;

use http::{HeaderMap, Method, StatusCode, Uri};

use crate::error::NetError;

/// Deadlines. `None` = no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Timeouts {
    /// Whole exchange (headers + body). Enforced by the core with an `rt`
    /// timer on every OS, so it fires identically everywhere: expiry
    /// cancels the transfer even while nobody polls; bytes already queued
    /// are still delivered, then [`crate::TimeoutPhase::Total`].
    pub total: Option<Duration>,
    /// Name resolution + transport + TLS handshake (native; per-OS
    /// approximations in `platform/mod.rs`). `None` = the platform default:
    /// 60 s on WinHTTP and curl, the OS's own on Apple / Android.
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
#[cfg_attr(
    not(any(target_vendor = "apple", windows, target_os = "android", test, kani)),
    expect(dead_code, reason = "curl follows redirects natively")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Redirect {
    /// Deliver the 3xx response to the caller.
    Stop,
    /// Follow; `method` is the method of the next request.
    Follow {
        method: Method,
        /// Drop the request body (method rewritten to `GET`).
        drop_body: bool,
        /// Origin changed: strip credentials.
        strip_credentials: bool,
    },
    /// Hop limit exceeded.
    TooMany,
}

/// Decide one redirect hop (`hops` = redirects already followed). Backends
/// whose stack asks per hop (Apple, Android) call this; curl and WinHTTP
/// get the same policy through native options.
#[cfg_attr(
    not(any(target_vendor = "apple", windows, target_os = "android", test, kani)),
    expect(dead_code, reason = "curl follows redirects natively")
)]
pub(crate) fn redirect(
    policy: Redirects,
    hops: u32,
    status: u16,
    method: &Method,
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
        301 | 302 => *method == Method::POST,
        303 => *method != Method::HEAD && *method != Method::GET,
        _ => false,
    };
    Redirect::Follow {
        method: if to_get { Method::GET } else { method.clone() },
        drop_body: to_get,
        strip_credentials: origin(from) != origin(to),
    }
}

/// Headers removed on a cross-origin redirect.
#[cfg_attr(
    all(target_os = "linux", not(target_os = "android"), not(test)),
    expect(dead_code, reason = "curl strips credentials itself")
)]
pub(crate) const CREDENTIAL_HEADERS: [http::HeaderName; 3] = [
    http::header::AUTHORIZATION,
    http::header::COOKIE,
    http::header::PROXY_AUTHORIZATION,
];

/// `scheme://host:port` key (lowercase host, explicit default port).
pub(crate) fn origin(uri: &Uri) -> (Option<&str>, Option<&str>, u16) {
    let scheme = uri.scheme_str();
    let port = uri.port_u16().unwrap_or(match scheme {
        Some("https" | "wss") => 443,
        _ => 80,
    });
    (scheme, uri.host(), port)
}

/// Origin as an owned cache key (`https://example.com:443`).
pub(crate) fn origin_key(uri: &Uri) -> Option<Box<str>> {
    let (scheme, host, port) = origin(uri);
    let mut key = format!("{}://{}:{port}", scheme?, host?);
    key.make_ascii_lowercase();
    Some(key.into_boxed_str())
}

/// Absolute target of a `Location` value relative to `base` (RFC 3986
/// §5.2 without dot-segment removal; the fragment is dropped).
#[cfg_attr(
    not(any(windows, test)),
    expect(
        dead_code,
        reason = "only WinHTTP's per-origin proxy mode follows by hand"
    )
)]
pub(crate) fn resolve_location(base: &Uri, location: &str) -> Option<Uri> {
    let loc = location.trim();
    let loc = loc.split_once('#').map_or(loc, |(l, _)| l);
    if crate::has_scheme(loc) {
        return loc.parse().ok();
    }
    let scheme = base.scheme_str()?;
    let authority = base.authority()?.as_str();
    let url = if let Some(rest) = loc.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else if loc.starts_with('/') {
        format!("{scheme}://{authority}{loc}")
    } else if loc.is_empty() || loc.starts_with('?') {
        format!("{scheme}://{authority}{}{loc}", base.path())
    } else {
        let path = base.path();
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        format!("{scheme}://{authority}{dir}{loc}")
    };
    url.parse().ok()
}

/// Remove `Content-Encoding` / `Content-Length` after the stack decoded the
/// body, so headers describe the bytes the caller actually reads.
pub(crate) fn strip_decoded(headers: &mut HeaderMap) {
    if headers.remove(http::header::CONTENT_ENCODING).is_some() {
        headers.remove(http::header::CONTENT_LENGTH);
    }
}

/// Validate a status code from a backend.
#[cfg_attr(
    all(windows, not(test)),
    expect(dead_code, reason = "WinHTTP builds its head from typed queries")
)]
pub(crate) fn status(code: u16) -> Result<StatusCode, NetError> {
    StatusCode::from_u16(code).map_err(|_| NetError::Protocol(format!("invalid status {code}")))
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

/// An HTTP proxy: `[http://|https://]host[:port]` (scheme default `http`,
/// port default 8080). `Display` is `host:port`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyUrl {
    /// Host name or IP literal (IPv6 without brackets).
    pub host: Box<str>,
    /// TCP port.
    pub port: u16,
    /// `https://`: TLS to the proxy itself. Backends that cannot do that
    /// fail with [`NetError::Unsupported`] instead of going plaintext.
    pub tls: bool,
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
        let with_scheme;
        let full = if raw.contains("://") {
            raw
        } else {
            with_scheme = format!("http://{raw}");
            &with_scheme
        };
        let bad = || NetError::Invalid(format!("proxy url {raw:?}"));
        let uri: Uri = full.parse().map_err(|_| bad())?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) {
            return Err(bad());
        }
        let host = uri.host().filter(|h| !h.is_empty()).ok_or_else(bad)?;
        Ok(Self {
            host: host.trim_start_matches('[').trim_end_matches(']').into(),
            port: uri.port_u16().unwrap_or(8080),
            tls: uri.scheme_str() == Some("https"),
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
    use super::*;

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
        let r = |l: &str| resolve_location(&base, l).map(|u| u.to_string());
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
    }

    #[test]
    fn origin_keys() {
        assert_eq!(
            origin_key(&uri("https://A.com/x")).as_deref(),
            Some("https://a.com:443")
        );
        assert_eq!(
            origin_key(&uri("http://a.com:8080")).as_deref(),
            Some("http://a.com:8080")
        );
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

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
