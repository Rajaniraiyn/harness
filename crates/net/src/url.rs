//! The [`Url`] type and RFC 3986 reference resolution for redirect targets.
//! Pure.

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
/// The scheme, and what follows its `://`.
fn split_absolute(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = split_scheme(url)?;
    Some((scheme, rest.strip_prefix("//")?))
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
        let Some((scheme, rest)) = split_absolute(url) else {
            return Err(Malformed("not absolute (scheme://host)"));
        };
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

/// A request's `url` for `kind`, its fragment cut off.
///
/// # Errors
/// [`NetError::Invalid`].
pub(crate) fn checked(url: &str, kind: Kind) -> Result<Url, NetError> {
    let shown = RedactedUrl(url);
    let parsed = Url::parse(url).map_err(|e| NetError::Invalid(format!("url {shown:?}: {e}")))?;
    parsed.fit(kind).ok_or_else(|| {
        let want = match kind {
            Kind::Http => "http(s)://",
            Kind::WebSocket => "ws(s):// or http(s)://",
        };
        NetError::Invalid(format!("url {shown:?} must be {want}"))
    })
}

/// `scheme` and the rest of `reference` when it starts with one.
pub(crate) fn split_scheme(reference: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = reference.split_once(':')?;
    let mut bytes = scheme.bytes();
    (bytes.next()?.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some((scheme, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn scheme_detection() {
        let has = |u| split_absolute(u).is_some();
        assert!(has("https://a/b"));
        assert!(has("svn+ssh://a"));
        assert!(!has("/path"));
        assert!(!has("localhost:8080/x"));
        assert!(!has("a/b?u=http://x"));
        assert!(!has("://x"));
    }

    #[test]
    fn schemes_fit_the_kind() {
        let n = |u: &str, kind| checked(u, kind).map(|u| u.to_string());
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
}
