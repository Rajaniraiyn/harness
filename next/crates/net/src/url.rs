//! Validated absolute http(s) URLs.

use std::{fmt, net::Ipv6Addr, str::FromStr};

use crate::error::{Error, Kind};

const BAD: Error = Error::new(Kind::Invalid, "url");

/// Validated absolute http(s) URL with an authority. Display = normalized form.
///
/// Scheme and host are lower-cased, the default port is elided, fragments are dropped, an
/// empty path becomes `/`. Userinfo, non-http(s) schemes, non-ASCII (no IDNA) and
/// whitespace or control characters are rejected. [`host`](Self::host) returns an IPv6
/// literal without its brackets; the normalized string keeps them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Url {
    s: Box<str>,
    https: bool,
    port: u16,
    host: (usize, usize),
    path: usize,
}

impl Url {
    /// Whether the scheme is `https`.
    pub fn scheme_is_https(&self) -> bool {
        self.https
    }

    /// The lower-cased host; IPv6 literals come without brackets.
    pub fn host(&self) -> &str {
        &self.s[self.host.0..self.host.1]
    }

    /// The explicit port, or 80 / 443 by scheme.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The path plus `?query`; `/` when the URL has neither.
    pub fn path_and_query(&self) -> &str {
        &self.s[self.path..]
    }

    /// Whether scheme, host and port all match.
    pub fn origin_eq(&self, other: &Url) -> bool {
        self.https == other.https && self.port == other.port && self.host() == other.host()
    }

    /// Resolves `location` against this URL (RFC 3986 §5.2): absolute, scheme-relative,
    /// absolute-path, query-only and relative-path references.
    ///
    /// # Errors
    /// [`Kind::Invalid`] when `location` or the result is not a valid http(s) URL.
    pub fn join(&self, location: &str) -> Result<Url, Error> {
        if !location.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(BAD);
        }
        let location = location.split_once('#').map_or(location, |(l, _)| l);
        let head = &location[..location.find(['/', '?']).unwrap_or(location.len())];
        if head.contains(':') {
            return location.parse();
        }
        if location.starts_with("//") {
            let scheme = if self.https { "https" } else { "http" };
            return format!("{scheme}:{location}").parse();
        }
        let (path, query) = location.split_at(location.find('?').unwrap_or(location.len()));
        let (base_path, base_query) = {
            let pq = self.path_and_query();
            pq.split_at(pq.find('?').unwrap_or(pq.len()))
        };
        let (path, query) = if path.is_empty() {
            (
                base_path.to_owned(),
                if query.is_empty() { base_query } else { query },
            )
        } else if path.starts_with('/') {
            (remove_dot_segments(path), query)
        } else {
            let dir = &base_path[..=base_path.rfind('/').unwrap_or(0)];
            (remove_dot_segments(&format!("{dir}{path}")), query)
        };
        format!("{}{path}{query}", &self.s[..self.path]).parse()
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.s
    }
}

/// RFC 3986 §5.2.4 for an absolute path.
fn remove_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut trailing = false;
    let mut segs = path.split('/').skip(1).peekable();
    while let Some(seg) = segs.next() {
        let last = segs.peek().is_none();
        match seg {
            "." => trailing = last,
            ".." => {
                out.pop();
                trailing = last;
            }
            s => {
                out.push(s);
                trailing = false;
            }
        }
    }
    let mut r = format!("/{}", out.join("/"));
    if trailing && !out.is_empty() {
        r.push('/');
    }
    r
}

impl FromStr for Url {
    type Err = Error;

    /// # Errors
    /// [`Kind::Invalid`] when `input` is not a valid absolute http(s) URL.
    fn from_str(input: &str) -> Result<Self, Error> {
        if !input.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(BAD);
        }
        let input = input.split_once('#').map_or(input, |(i, _)| i);
        let (scheme, rest) = input.split_once("://").ok_or(BAD)?;
        let https = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return Err(BAD);
        };
        let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        if authority.contains('@') {
            return Err(BAD);
        }
        let v6 = authority.starts_with('[');
        let (host, port) = if v6 {
            let (addr, after) = authority[1..].split_once(']').ok_or(BAD)?;
            addr.parse::<Ipv6Addr>().map_err(|_| BAD)?;
            (
                addr,
                if after.is_empty() {
                    None
                } else {
                    Some(after.strip_prefix(':').ok_or(BAD)?)
                },
            )
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            }
        };
        if !v6
            && (host.is_empty()
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')))
        {
            return Err(BAD);
        }
        let default = if https { 443 } else { 80 };
        let port = match port {
            None | Some("") => default,
            Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse().ok().filter(|&n| n != 0).ok_or(BAD)?
            }
            Some(_) => return Err(BAD),
        };

        let mut s = String::with_capacity(input.len() + 8);
        s.push_str(if https { "https://" } else { "http://" });
        if v6 {
            s.push('[');
        }
        let host_start = s.len();
        s.push_str(&host.to_ascii_lowercase());
        let host_end = s.len();
        if v6 {
            s.push(']');
        }
        if port != default {
            s.push(':');
            s.push_str(&port.to_string());
        }
        let path = s.len();
        if !tail.starts_with('/') {
            s.push('/');
        }
        s.push_str(tail);
        Ok(Self {
            s: s.into(),
            https,
            port,
            host: (host_start, host_end),
            path,
        })
    }
}

impl TryFrom<&str> for Url {
    type Error = Error;

    /// # Errors
    /// [`Kind::Invalid`] when `s` is not a valid absolute http(s) URL.
    fn try_from(s: &str) -> Result<Self, Error> {
        s.parse()
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.s)
    }
}

impl AsRef<str> for Url {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn normalizes() {
        let url = u("HTTPS://Example.COM:443?q=1#frag");
        assert_eq!(url.to_string(), "https://example.com/?q=1");
        assert_eq!(
            (url.host(), url.port(), url.path_and_query()),
            ("example.com", 443, "/?q=1")
        );
        assert!(url.scheme_is_https());
        assert_eq!(u("http://a:8080/x").to_string(), "http://a:8080/x");
        assert_eq!(u("http://a:80").port(), 80);
        assert_eq!(u("http://a:/p").to_string(), "http://a/p");
        assert_eq!(u("http://a").path_and_query(), "/");
    }

    #[test]
    fn ipv6_literals() {
        let url = u("http://[::1]:3000/p");
        assert_eq!((url.host(), url.port()), ("::1", 3000));
        assert_eq!(url.to_string(), "http://[::1]:3000/p");
        assert_eq!(
            u("https://[2001:DB8::1]/").to_string(),
            "https://[2001:db8::1]/"
        );
        assert!(Url::try_from("http://[::1").is_err() && Url::try_from("http://[zz]/").is_err());
    }

    #[test]
    fn rejects() {
        for bad in [
            "",
            "example.com",
            "ftp://a/",
            "file:///x",
            "http://",
            "http:///x",
            "http://u:p@a/",
            "http://a b/",
            "http://a/\n",
            "http://a:99999/",
            "http://a:0/",
            "http://a:x/",
            "http://é/",
            "http://a\0/",
        ] {
            assert_eq!(
                Url::try_from(bad).unwrap_err().kind,
                Kind::Invalid,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn origin() {
        assert!(u("http://A/x").origin_eq(&u("http://a:80/y?z")));
        assert!(!u("http://a/").origin_eq(&u("https://a/")));
        assert!(!u("http://a/").origin_eq(&u("http://a:81/")));
        assert!(!u("http://a/").origin_eq(&u("http://b/")));
    }

    #[test]
    fn joins() {
        let base = u("https://h.example/a/b/c?q=1");
        let cases = [
            ("https://o.example:8443/z", "https://o.example:8443/z"),
            ("//n.example/x#f", "https://n.example/x"),
            ("/x/./y/../z", "https://h.example/x/z"),
            ("d", "https://h.example/a/b/d"),
            ("../d", "https://h.example/a/d"),
            ("../../../../d", "https://h.example/d"),
            ("./", "https://h.example/a/b/"),
            ("..", "https://h.example/a/"),
            ("?r=2", "https://h.example/a/b/c?r=2"),
            ("", "https://h.example/a/b/c?q=1"),
            ("#only", "https://h.example/a/b/c?q=1"),
            ("d?x=1", "https://h.example/a/b/d?x=1"),
        ];
        for (loc, want) in cases {
            assert_eq!(base.join(loc).unwrap().to_string(), want, "{loc:?}");
        }
        assert!(base.join("ftp://x/").is_err() && base.join("a b").is_err());
        assert_eq!(u("http://h").join("x").unwrap().to_string(), "http://h/x");
    }
}
