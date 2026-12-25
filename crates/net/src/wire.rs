//! What a stack that hands over raw response heads (curl) leaves to us: the
//! status line, and where a redirect leads (RFC 3986). Pure.

use crate::error::NetError;
use crate::http::{HeaderMap, HeaderName};
use crate::policy;
use crate::transport::Prepared;
use crate::url::{Kind, Url, split_scheme};
use crate::util::parse_u64;

/// Status code of an `HTTP/x[.y] NNN[ reason]` line: exactly three digits
/// followed by the end, a space, CR or LF.
pub(crate) fn parse_status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let sp = rest.iter().position(|&b| b == b' ')?;
    let code = parse_u64(rest.get(sp + 1..sp + 4)?)?;
    let ends = matches!(rest.get(sp + 4), None | Some(b' ' | b'\r' | b'\n'));
    ends.then(|| u16::try_from(code).ok()).flatten()
}

/// `true` when the list field `name` names `token` (case-insensitive),
/// e.g. `Connection: close`.
pub(crate) fn has_token(headers: &HeaderMap, name: &HeaderName, token: &[u8]) -> bool {
    headers.get_all(name).any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token))
    })
}

/// The next hop's request after a `status` response to `req`: its URL,
/// method, headers and body as they go on. `None` = deliver the response (not
/// a followable redirect, or no usable `Location`).
///
/// # Errors
/// [`NetError::TooManyRedirects`].
pub(crate) fn next_hop(
    req: &Prepared,
    hops: u32,
    status: u16,
    headers: &HeaderMap,
) -> Result<Option<Prepared>, NetError> {
    let location = headers.get(crate::http::header::LOCATION);
    let Some(url) = location.and_then(|l| target(&req.url, l.to_str()?)) else {
        return Ok(None);
    };
    let same = policy::Origin::of(&req.url) == policy::Origin::of(&url);
    let Some(follow) = policy::redirect(hops, status, &req.method, same)? else {
        return Ok(None);
    };
    let mut next = Prepared {
        url,
        method: follow.method,
        ..req.clone()
    };
    if follow.drop_body {
        next.body = None;
        for name in &policy::BODY_HEADERS {
            next.headers.remove(name);
        }
    }
    if follow.strip_credentials {
        for name in policy::credentials(&next.headers) {
            next.headers.remove(name);
        }
    }
    Ok(Some(next))
}

/// The absolute URL a `Location` value points to from `base` (RFC 3986
/// §5.2, fragment dropped), when its scheme fits `base`'s.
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

/// RFC 3986 §5.2.4; the result always starts with `/`.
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
    use crate::http::{HeaderValue, Method, header};

    fn uri(s: &str) -> Url {
        s.parse().unwrap()
    }

    #[test]
    fn a_redirect_is_the_next_request() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (header::AUTHORIZATION, "secret"),
            (header::CONTENT_TYPE, "text/plain"),
            (header::USER_AGENT, "me"),
        ] {
            headers.append(name, HeaderValue::from_static(value));
        }
        let req = Prepared {
            method: Method::POST,
            url: uri("https://a.example/x"),
            headers,
            body: Some("body".into()),
            idle: None,
            decompress: true,
            h3: false,
            max_ws_message: 0,
        };
        let to = |url: &'static str| {
            let mut headers = HeaderMap::new();
            headers.append(header::LOCATION, HeaderValue::from_static(url));
            headers
        };
        let next = |status, url| next_hop(&req, 0, status, &to(url)).unwrap();
        let has = |r: &Prepared, name| r.headers.contains_key(name);
        let away = next(307, "https://b.example/y").expect("followed");
        assert_eq!(
            (away.url.as_str(), &away.method),
            ("https://b.example/y", &Method::POST)
        );
        assert!(away.body.is_some() && has(&away, header::CONTENT_TYPE));
        assert!(!has(&away, header::AUTHORIZATION) && has(&away, header::USER_AGENT));
        let home = next(302, "/z").expect("followed");
        assert_eq!(
            (home.url.as_str(), &home.method),
            ("https://a.example/z", &Method::GET)
        );
        assert!(home.body.is_none() && !has(&home, header::CONTENT_TYPE));
        assert!(has(&home, header::AUTHORIZATION));
        assert!(next(200, "/z").is_none() && next(302, "ftp://a.example/").is_none());
        assert!(next_hop(&req, policy::MAX_REDIRECTS, 302, &to("/z")).is_err());
    }

    #[test]
    fn tokens() {
        let mut h = HeaderMap::new();
        h.append(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Close"),
        );
        assert!(has_token(&h, &header::CONNECTION, b"close"));
        assert!(!has_token(&h, &header::CONNECTION, b"upgrade"));
    }

    #[test]
    fn status_line_parsing() {
        assert_eq!(parse_status_line(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_status_line(b"HTTP/2 204\r\n"), Some(204));
        assert_eq!(parse_status_line(b"HTTP/1.1 100 Continue\r\n"), Some(100));
        assert_eq!(parse_status_line(b"HTTP/3 404 \r\n"), Some(404));
        assert_eq!(parse_status_line(b"HTTP/1.1 20 OK"), None);
        assert_eq!(parse_status_line(b"HTTP/1.1 2000 OK"), None);
        assert_eq!(parse_status_line(b"Content-Type: x"), None);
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
