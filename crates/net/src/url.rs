//! The [`Url`] type and URL rules: base-URL join, RFC 3986 reference
//! resolution for redirect targets. Pure.

use std::fmt;

use crate::error::NetError;
use crate::http::Malformed;
use crate::util::RedactedUrl;

/// What a request is prepared for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `http(s)` exchange.
    Http,
    /// `ws(s)` upgrade (`http(s)` mapped).
    WebSocket,
}

/// `scheme://…` per RFC 3986 (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`,
/// then `//`): `localhost:8080/x` and `a/b?u=http://x` have none.
pub(crate) fn has_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let mut bytes = scheme.bytes();
    rest.starts_with("//")
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Longest URL accepted.
const MAX_LEN: usize = 64 * 1024 - 2;

/// An absolute URL (`scheme://authority/path?query`, no fragment), checked
/// once and kept as the text that goes on the wire. The scheme is lowercase
/// and the path never empty.
///
/// `Debug` hides the userinfo; `Display` and [`Self::as_str`] do not.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Url {
    text: Box<str>,
    /// Ends of the parts, as offsets into `text`.
    scheme: usize,
    host: (usize, usize),
    port: Option<u16>,
    path: usize,
    query: Option<usize>,
}

/// Host range and port of `authority` (`[userinfo@]host[:port]`): one `@` at
/// most, a host that is an IP literal in brackets or a non-empty ASCII name,
/// a port that fits (none if empty).
pub(crate) fn authority(authority: &[u8]) -> Result<((usize, usize), Option<u16>), Malformed> {
    /// RFC 3986 unreserved and sub-delims.
    const fn plain(b: u8) -> bool {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
            )
    }
    let start = match authority.iter().position(|&b| b == b'@') {
        Some(at) => {
            if !authority[..at]
                .iter()
                .all(|&b| plain(b) || matches!(b, b':' | b'%'))
            {
                return Err(Malformed("invalid userinfo"));
            }
            at + 1
        }
        None => 0,
    };
    let rest = &authority[start..];
    let len = if rest.first() == Some(&b'[') {
        let Some(close) = rest.iter().position(|&b| b == b']') else {
            return Err(Malformed("unclosed '[' in the host"));
        };
        if close == 1
            || !rest[1..close]
                .iter()
                .all(|&b| plain(b) || matches!(b, b':' | b'%'))
        {
            return Err(Malformed("invalid IP literal"));
        }
        close + 1
    } else {
        let len = rest.iter().position(|&b| b == b':').unwrap_or(rest.len());
        if len == 0 {
            return Err(Malformed("no host"));
        }
        if !rest[..len].iter().all(|&b| plain(b)) {
            return Err(Malformed("invalid host"));
        }
        len
    };
    let port = match &rest[len..] {
        [] | [b':'] => None,
        [b':', digits @ ..] => Some(
            crate::util::parse_u64(digits)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or(Malformed("invalid port"))?,
        ),
        _ => return Err(Malformed("invalid host")),
    };
    Ok(((start, start + len), port))
}

impl Url {
    /// Parse an absolute URL; a fragment is cut off.
    ///
    /// # Errors
    /// What is wrong with it.
    pub fn parse(url: &str) -> Result<Self, Malformed> {
        let url = url.split('#').next().unwrap_or_default();
        if url.len() > MAX_LEN {
            return Err(Malformed("too long"));
        }
        if !has_scheme(url) {
            return Err(Malformed("not absolute (scheme://host)"));
        }
        let (scheme, rest) = url.split_once("://").unwrap_or_default();
        let (auth, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let ((from, to), port) = authority(auth.as_bytes())?;
        if tail
            .bytes()
            .any(|b| b <= b' ' || matches!(b, 0x7f | b'<' | b'>'))
        {
            return Err(Malformed("invalid character in the path or query"));
        }
        let mut text = String::with_capacity(url.len() + 1);
        text.push_str(scheme);
        text.make_ascii_lowercase();
        text.push_str("://");
        let at = text.len();
        text.push_str(auth);
        let path = text.len();
        if !tail.starts_with('/') {
            text.push('/');
        }
        text.push_str(tail);
        Ok(Self {
            scheme: scheme.len(),
            host: (at + from, at + to),
            port,
            path,
            query: text[path..].find('?').map(|i| path + i),
            text: text.into(),
        })
    }

    /// The whole URL.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The scheme, in lowercase.
    pub fn scheme(&self) -> &str {
        &self.text[..self.scheme]
    }

    /// `https` or `wss`.
    pub fn is_secure(&self) -> bool {
        matches!(self.scheme(), "https" | "wss")
    }

    /// `[userinfo@]host[:port]`.
    pub fn authority(&self) -> &str {
        &self.text[self.scheme + 3..self.path]
    }

    /// The host as written (an IPv6 literal keeps its brackets).
    pub fn host(&self) -> &str {
        &self.text[self.host.0..self.host.1]
    }

    /// The port, when one is written.
    pub const fn port(&self) -> Option<u16> {
        self.port
    }

    /// The path (at least `/`).
    pub fn path(&self) -> &str {
        &self.text[self.path..self.query.unwrap_or(self.text.len())]
    }

    /// What follows `?`.
    pub fn query(&self) -> Option<&str> {
        self.query.map(|q| &self.text[q + 1..])
    }

    /// Path and query: an HTTP/1 request target.
    pub fn path_and_query(&self) -> &str {
        &self.text[self.path..]
    }

    /// The same resource for `kind`, which wants `http(s)` or `ws(s)`: a
    /// WebSocket also takes `http(s)`, mapped. `None`: no fit.
    pub(crate) fn fit(self, kind: Kind) -> Option<Self> {
        let scheme = match (self.scheme(), kind) {
            ("http" | "https", Kind::Http) | ("ws" | "wss", Kind::WebSocket) => return Some(self),
            ("http", Kind::WebSocket) => "ws",
            ("https", Kind::WebSocket) => "wss",
            _ => return None,
        };
        Self::parse(&format!("{scheme}{}", &self.text[self.scheme..])).ok()
    }
}

impl std::str::FromStr for Url {
    type Err = Malformed;

    fn from_str(s: &str) -> Result<Self, Malformed> {
        Self::parse(s)
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&crate::util::RedactedUrl(&self.text), f)
    }
}

impl PartialEq<&str> for Url {
    fn eq(&self, s: &&str) -> bool {
        *self.text == **s
    }
}

/// `base` + exactly one `/` + `path` (with or without its own leading
/// `/`), unless `path` already has a scheme; then the fragment cut off.
pub(crate) fn join(base: Option<&str>, url: String) -> String {
    let mut url = match base {
        Some(base) if !has_scheme(&url) => {
            let mut joined = String::with_capacity(base.len() + url.len() + 1);
            joined.push_str(base.trim_end_matches('/'));
            if !url.starts_with('/') {
                joined.push('/');
            }
            joined.push_str(&url);
            joined
        }
        _ => url,
    };
    if let Some(i) = url.find('#') {
        url.truncate(i); // fragments never go on the wire
    }
    url
}

/// Resolve a request's `url` against `base` for `kind`.
///
/// # Errors
/// [`NetError::Invalid`].
pub(crate) fn resolve(base: Option<&str>, url: String, kind: Kind) -> Result<Url, NetError> {
    let url = join(base, url);
    let parsed = Url::parse(&url)
        .map_err(|e| NetError::Invalid(format!("url {:?}: {e}", RedactedUrl(&url))))?;
    parsed.fit(kind).ok_or_else(|| {
        let want = match kind {
            Kind::Http => "http(s)://",
            Kind::WebSocket => "ws(s):// or http(s)://",
        };
        NetError::Invalid(format!("url {:?} must be {want}", RedactedUrl(&url)))
    })
}

/// A base URL: absolute `http(s)` / `ws(s)`, and no query or fragment for
/// an appended path to land in.
///
/// # Errors
/// [`NetError::Invalid`].
pub(crate) fn check_base(base: &str) -> Result<(), NetError> {
    if !base.contains(['?', '#'])
        && Url::parse(base).is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "ws" | "wss"))
    {
        return Ok(());
    }
    Err(NetError::Invalid(format!(
        "base_url {:?} must be an absolute http(s) / ws(s) URL with no query or fragment",
        RedactedUrl(base)
    )))
}

/// The absolute URL a `Location` value points to from `base` (RFC 3986
/// §5.2, fragment dropped), when its scheme fits `base`'s.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn target(base: &Url, location: &str) -> Option<Url> {
    let next = resolve_reference(base, location.trim())?;
    if matches!(base.scheme(), "ws" | "wss") {
        next.fit(Kind::WebSocket)
    } else {
        next.fit(Kind::Http)
    }
}

/// RFC 3986 §5.2.2 (strict) resolution of `reference` against `base`,
/// fragment dropped; `None` when the result is no URL with an authority.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn resolve_reference(base: &Url, reference: &str) -> Option<Url> {
    let reference = reference.split('#').next().unwrap_or("");
    let (scheme, rest, absolute) = match split_scheme(reference) {
        Some((scheme, rest)) => (scheme, rest, true),
        None => (base.scheme(), reference, false),
    };
    let (authority, rest, relative) = match rest.strip_prefix("//") {
        Some(r) => {
            let (authority, rest) = r.split_at(r.find(['/', '?']).unwrap_or(r.len()));
            (authority, rest, false)
        }
        // `g:h`: a scheme without an authority names no HTTP resource.
        None if absolute => return None,
        None => (base.authority(), rest, true),
    };
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let (path, query) = if !relative || path.starts_with('/') {
        (remove_dot_segments(path), query)
    } else if path.is_empty() {
        // The base path as written; the base query unless one is given.
        (base.path().to_owned(), query.or_else(|| base.query()))
    } else {
        let base_path = base.path();
        let dir = base_path.rfind('/').map_or("/", |i| &base_path[..=i]);
        (remove_dot_segments(&format!("{dir}{path}")), query)
    };
    let mut out = format!("{scheme}://{authority}{path}");
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    out.parse().ok()
}

/// `scheme` and the rest of `reference` when it starts with one.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
fn split_scheme(reference: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = reference.split_once(':')?;
    let mut bytes = scheme.bytes();
    (bytes.next()?.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some((scheme, rest))
}

/// RFC 3986 §5.2.4; the result always starts with `/`.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn scheme_detection() {
        assert!(has_scheme("https://a/b"));
        assert!(has_scheme("wss://a"));
        assert!(has_scheme("svn+ssh://a"));
        assert!(!has_scheme("/path"));
        assert!(!has_scheme("localhost:8080/x"));
        assert!(!has_scheme("a/b?u=http://x"));
        assert!(!has_scheme("://x"));
    }

    #[test]
    fn schemes_fit_the_kind() {
        let n = |u: &str, kind| resolve(None, u.into(), kind).map(|u| u.to_string());
        assert_eq!(n("https://a/b", Kind::WebSocket).unwrap(), "wss://a/b");
        assert_eq!(n("HTTP://a", Kind::WebSocket).unwrap(), "ws://a/");
        assert_eq!(n("ws://a", Kind::WebSocket).unwrap(), "ws://a/");
        assert!(n("ftp://a", Kind::WebSocket).is_err());
        assert!(n("ws://a", Kind::Http).is_err());
        assert_eq!(n("https://a", Kind::Http).unwrap(), "https://a/");
        let e = n("ftp://me:pw@a/", Kind::Http).unwrap_err().to_string();
        assert!(!e.contains("pw"), "{e}");
    }

    #[test]
    fn url_parts() {
        let u = uri("HTTPS://me:p%40@[::1]:8443/a/b?q=1#frag");
        assert_eq!(u, "https://me:p%40@[::1]:8443/a/b?q=1");
        assert_eq!(
            (u.scheme(), u.host(), u.port()),
            ("https", "[::1]", Some(8443))
        );
        assert_eq!(u.authority(), "me:p%40@[::1]:8443");
        assert_eq!((u.path(), u.query()), ("/a/b", Some("q=1")));
        assert_eq!(u.path_and_query(), "/a/b?q=1");
        assert!(!format!("{u:?}").contains("p%40"), "{u:?}");
        let bare = uri("http://h?x");
        assert_eq!(
            (bare.path(), bare.query(), bare.port()),
            ("/", Some("x"), None)
        );
        assert_eq!(uri("http://h:/").port(), None);
        for bad in [
            "",
            "/x",
            "http://",
            "http://:80/",
            "http://h:99999/",
            "http://h:8x/",
            "http://a@b@c/",
            "http://[::1/",
            "http://[]/",
            "http://[::1]x/",
            "http://h%41/",
            "http://h\\@evil/",
            "http://h/a b",
            "http://h/\u{7f}",
            "http://\u{e9}/",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn base_join() {
        let j = |b: Option<&str>, u: &str| join(b, u.into());
        assert_eq!(j(Some("https://h/v1"), "/items"), "https://h/v1/items");
        assert_eq!(j(Some("https://h/v1/"), "items#f"), "https://h/v1/items");
        assert_eq!(j(Some("https://h/v1/"), "http://o/x"), "http://o/x");
        assert_eq!(j(None, "rel"), "rel");
        for bad in [
            "relative/path",
            "ftp://h/",
            "https:///no-host",
            "https://h/?q",
            "https://h/#f",
        ] {
            assert!(check_base(bad).is_err(), "{bad}");
        }
        for good in [
            "https://api.example",
            "HTTP://api.example:8080/v1/",
            "wss://h/ws",
        ] {
            assert!(check_base(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn location_resolution() {
        let base = uri("https://a.example:8443/dir/page?q=1");
        let r = |l: &str| target(&base, l).map(|u| u.to_string());
        assert_eq!(r("/z#frag").as_deref(), Some("https://a.example:8443/z"));
        assert_eq!(
            r("next").as_deref(),
            Some("https://a.example:8443/dir/next")
        );
        assert_eq!(r("ws://a.example/"), None, "ws target for an http request");
        assert_eq!(r("ftp://a.example/"), None);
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

    /// RFC 3986 §5.4.1 and §5.4.2, base `http://a/b/c/d;p?q` (fragments
    /// dropped: a redirect target never carries one on the wire).
    pub(crate) const RFC3986: &[(&str, Option<&str>)] = &[
        ("g:h", None),
        ("g", Some("http://a/b/c/g")),
        ("./g", Some("http://a/b/c/g")),
        ("g/", Some("http://a/b/c/g/")),
        ("/g", Some("http://a/g")),
        ("//g", Some("http://g/")),
        ("?y", Some("http://a/b/c/d;p?y")),
        ("g?y", Some("http://a/b/c/g?y")),
        ("#s", Some("http://a/b/c/d;p?q")),
        ("g#s", Some("http://a/b/c/g")),
        ("g?y#s", Some("http://a/b/c/g?y")),
        (";x", Some("http://a/b/c/;x")),
        ("g;x", Some("http://a/b/c/g;x")),
        ("g;x?y#s", Some("http://a/b/c/g;x?y")),
        ("", Some("http://a/b/c/d;p?q")),
        (".", Some("http://a/b/c/")),
        ("./", Some("http://a/b/c/")),
        ("..", Some("http://a/b/")),
        ("../", Some("http://a/b/")),
        ("../g", Some("http://a/b/g")),
        ("../..", Some("http://a/")),
        ("../../", Some("http://a/")),
        ("../../g", Some("http://a/g")),
        ("../../../g", Some("http://a/g")),
        ("../../../../g", Some("http://a/g")),
        ("/./g", Some("http://a/g")),
        ("/../g", Some("http://a/g")),
        ("g.", Some("http://a/b/c/g.")),
        (".g", Some("http://a/b/c/.g")),
        ("g..", Some("http://a/b/c/g..")),
        ("..g", Some("http://a/b/c/..g")),
        ("./../g", Some("http://a/b/g")),
        ("./g/.", Some("http://a/b/c/g/")),
        ("g/./h", Some("http://a/b/c/g/h")),
        ("g/../h", Some("http://a/b/c/h")),
        ("g;x=1/./y", Some("http://a/b/c/g;x=1/y")),
        ("g;x=1/../y", Some("http://a/b/c/y")),
        ("g?y/./x", Some("http://a/b/c/g?y/./x")),
        ("g?y/../x", Some("http://a/b/c/g?y/../x")),
        ("g#s/./x", Some("http://a/b/c/g")),
        ("g#s/../x", Some("http://a/b/c/g")),
        ("http:g", None),
        ("http://x/a/../b", Some("http://x/b")),
        ("//x/./c", Some("http://x/c")),
        ("https:/x", None),
    ];

    #[test]
    fn rfc3986_reference_examples() {
        let base = uri("http://a/b/c/d;p?q");
        for &(reference, want) in RFC3986 {
            let got = resolve_reference(&base, reference).map(|u| u.to_string());
            assert_eq!(got.as_deref(), want, "{reference:?}");
        }
        let dotted = uri("http://a/b/./c");
        let r = |s: &str| resolve_reference(&dotted, s).map(|u| u.to_string());
        assert_eq!(
            r("?y").as_deref(),
            Some("http://a/b/./c?y"),
            "base path as written"
        );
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
        assert_eq!(r("?y").as_deref(), Some("https://a.example/b/c/d?y"));
        assert_eq!(r("").as_deref(), Some("https://a.example/b/c/d?q"));
        assert_eq!(r("http://x.example/").as_deref(), Some("http://x.example/"));
    }
}
