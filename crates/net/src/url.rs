//! URL rules: base-URL join, scheme normalization, RFC 3986 reference
//! resolution for redirect targets. Pure.

use http::Uri;

use crate::error::NetError;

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

/// HTTP needs `http(s)`; WebSocket gets `ws(s)` (`http(s)` mapped).
/// Case-insensitive.
///
/// # Errors
/// [`NetError::Invalid`] for any other scheme.
pub(crate) fn normalize_scheme(url: String, kind: Kind) -> Result<String, NetError> {
    let (scheme, rest) = url.split_once("://").unwrap_or_default();
    let is = |s: &str| scheme.eq_ignore_ascii_case(s);
    let want = match kind {
        Kind::Http if is("http") || is("https") => return Ok(url),
        Kind::WebSocket if is("http") => return Ok(format!("ws://{rest}")),
        Kind::WebSocket if is("https") => return Ok(format!("wss://{rest}")),
        Kind::WebSocket if is("ws") || is("wss") => return Ok(url),
        Kind::Http => "http(s)://",
        Kind::WebSocket => "ws(s):// or http(s)://",
    };
    Err(NetError::Invalid(format!("url {url:?} must be {want}")))
}

/// A base URL: absolute `http(s)` / `ws(s)` with a host, and no query or
/// fragment for an appended path to land in.
///
/// # Errors
/// [`NetError::Invalid`].
pub(crate) fn check_base(base: &str) -> Result<(), NetError> {
    let uri = base
        .parse::<Uri>()
        .ok()
        .filter(|_| !base.contains(['?', '#']));
    let scheme = uri.as_ref().and_then(Uri::scheme_str).unwrap_or_default();
    let host = uri.as_ref().and_then(Uri::host).unwrap_or_default();
    if !host.is_empty()
        && ["http", "https", "ws", "wss"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return Ok(());
    }
    Err(NetError::Invalid(format!(
        "base_url {base:?} must be an absolute http(s) / ws(s) URL with no query or fragment"
    )))
}

/// The absolute URL a `Location` value points to from `base` (RFC 3986
/// §5.2, fragment dropped), when its scheme fits `base`'s: `http(s)` for
/// HTTP, `ws(s)` for a WebSocket (an `http(s)` target maps onto it).
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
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

/// RFC 3986 §5.2.2 (strict) resolution of `reference` against `base`,
/// fragment dropped; `None` when the result is no URL with an authority.
#[cfg_attr(
    all(any(windows, target_vendor = "apple"), not(test)),
    expect(dead_code, reason = "the OS stack follows redirects and parses heads")
)]
pub(crate) fn resolve_reference(base: &Uri, reference: &str) -> Option<Uri> {
    let reference = reference.split('#').next().unwrap_or("");
    let (scheme, rest, absolute) = match split_scheme(reference) {
        Some((scheme, rest)) => (scheme, rest, true),
        None => (base.scheme_str()?, reference, false),
    };
    let (authority, rest, relative) = match rest.strip_prefix("//") {
        Some(r) => {
            let (authority, rest) = r.split_at(r.find(['/', '?']).unwrap_or(r.len()));
            (authority, rest, false)
        }
        // `g:h`: a scheme without an authority names no HTTP resource.
        None if absolute => return None,
        None => (base.authority()?.as_str(), rest, true),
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

    fn uri(s: &str) -> Uri {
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
    fn scheme_normalization() {
        let n =
            |u: &str, ws| normalize_scheme(u.into(), if ws { Kind::WebSocket } else { Kind::Http });
        assert_eq!(n("https://a/b", true).unwrap(), "wss://a/b");
        assert_eq!(n("HTTP://a", true).unwrap(), "ws://a");
        assert_eq!(n("ws://a", true).unwrap(), "ws://a");
        assert!(n("ftp://a", true).is_err());
        assert!(n("ws://a", false).is_err());
        assert_eq!(n("https://a", false).unwrap(), "https://a");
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
