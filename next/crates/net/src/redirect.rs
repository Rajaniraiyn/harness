//! The redirect decision: the one place a 3xx is interpreted (RFC 9110 §15.4).

use crate::{Method, Response, Url};

/// What follows a response.
#[derive(Debug)]
pub(crate) enum Next {
    /// Deliver this response (not a redirect, not followable, or `Config::redirects` is 0).
    Return,
    /// The hop limit is exceeded.
    TooMany,
    /// Send the next hop to `to`; `get` rewrites the method to `GET` and drops the body.
    Follow { to: Url, get: bool },
}

/// Decides what follows `response` to a `method` request for `from`, after `hops` redirects,
/// of at most `max`.
///
/// - 301, 302 and 303 rewrite to `GET` as browsers do (301 / 302 only from `POST`, 303 from
///   anything but `GET` and `HEAD`); 307 and 308 keep the method. A hop that keeps the method
///   sends the body again: the caller returns the 3xx instead when it cannot.
/// - A missing, unparsable or non-http(s) `Location` returns the 3xx.
pub(crate) fn next(max: u8, hops: u8, method: Method, from: &Url, response: &Response) -> Next {
    let status = response.status.get();
    if max == 0 || !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Next::Return;
    }
    let Some(to) = (response.headers.get("location")).and_then(|l| from.join(l.trim()).ok()) else {
        return Next::Return;
    };
    let get = rewrites_to_get(status, method);
    if hops >= max {
        Next::TooMany
    } else {
        Next::Follow { to, get }
    }
}

/// Whether a redirect with `status` turns a `method` request into a body-less `GET`.
const fn rewrites_to_get(status: u16, method: Method) -> bool {
    match status {
        301 | 302 => matches!(method, Method::Post),
        303 => !matches!(method, Method::Get | Method::Head),
        _ => false,
    }
}

/// The headers that describe a request body, dropped with it when a redirect rewrites the
/// method to `GET`.
pub(crate) const BODY_HEADERS: [&str; 4] = [
    "content-type",
    "content-encoding",
    "content-language",
    "content-location",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Body, Headers, Status, Version};

    fn response(status: u16, location: Option<&str>) -> Response {
        let mut headers = Headers::new();
        if let Some(location) = location {
            headers.append("location", location).unwrap();
        }
        Response {
            status: Status::try_from(status).unwrap(),
            version: Version::Http1,
            url: "https://a.com/x".parse().unwrap(),
            headers,
            body: Body::empty(),
        }
    }

    fn step(status: u16, method: Method, hops: u8, max: u8) -> Next {
        let from: Url = "https://a.com/x".parse().unwrap();
        next(max, hops, method, &from, &response(status, Some("/y")))
    }

    fn follows(next: &Next) -> Option<bool> {
        match next {
            Next::Follow { get, .. } => Some(*get),
            _ => None,
        }
    }

    #[test]
    fn method_rewrite() {
        assert_eq!(follows(&step(302, Method::Post, 0, 10)), Some(true));
        assert_eq!(follows(&step(301, Method::Post, 0, 10)), Some(true));
        assert_eq!(follows(&step(301, Method::Put, 0, 10)), Some(false));
        assert_eq!(follows(&step(307, Method::Post, 0, 10)), Some(false));
        assert_eq!(follows(&step(308, Method::Post, 0, 10)), Some(false));
        assert_eq!(follows(&step(303, Method::Put, 0, 10)), Some(true));
        assert_eq!(follows(&step(303, Method::Head, 0, 10)), Some(false));
        assert_eq!(follows(&step(303, Method::Get, 0, 10)), Some(false));
    }

    #[test]
    fn limits_and_non_redirects() {
        assert!(matches!(step(301, Method::Get, 10, 10), Next::TooMany));
        assert!(matches!(step(301, Method::Get, 9, 10), Next::Follow { .. }));
        assert!(matches!(step(301, Method::Get, 0, 0), Next::Return));
        for status in [200, 300, 304, 305, 404] {
            assert!(matches!(step(status, Method::Get, 0, 10), Next::Return));
        }
    }

    #[test]
    fn location_is_resolved_or_the_3xx_returns() {
        let from: Url = "https://a.com/dir/page".parse().unwrap();
        let go = |location: Option<&str>| next(10, 0, Method::Get, &from, &response(302, location));
        let Next::Follow { to, .. } = go(Some(" other?q=1 ")) else {
            panic!("follows");
        };
        assert_eq!(to.to_string(), "https://a.com/dir/other?q=1");
        assert!(matches!(go(None), Next::Return));
        assert!(matches!(go(Some("ftp://a.com/")), Next::Return));
        assert!(matches!(go(Some("")), Next::Follow { .. }));
        assert!(matches!(go(Some("http://[bad")), Next::Return));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use crate::Headers;

    fn any_method() -> Method {
        match kani::any::<u8>() % 6 {
            0 => Method::Get,
            1 => Method::Head,
            2 => Method::Post,
            3 => Method::Put,
            4 => Method::Patch,
            _ => Method::Delete,
        }
    }

    /// Any status and method: 301 and 302 rewrite only `POST`, 303 everything but `GET` and
    /// `HEAD`, and 307, 308 and every other status keep the method.
    #[kani::proof]
    fn method_rewrite_follows_rfc_9110() {
        let status: u16 = kani::any();
        let method = any_method();
        let get = rewrites_to_get(status, method);
        match status {
            301 | 302 => assert_eq!(get, method == Method::Post),
            303 => assert_eq!(get, !matches!(method, Method::Get | Method::Head)),
            _ => assert!(!get),
        }
    }

    /// Two fields, each named from a credential, a plain name and a name the other may
    /// share, each value sensitive or not: a hop to another origin keeps exactly the
    /// fields that are neither a credential nor share a name with a sensitive value.
    #[kani::proof]
    #[kani::unwind(8)]
    #[kani::solver(cadical)]
    fn cross_origin_strips_credentials() {
        let name = || match kani::any::<u8>() % 3 {
            0 => "cookie",
            1 => "x-c",
            _ => "accept",
        };
        let fields: [(&str, bool); 2] = [(name(), kani::any()), (name(), kani::any())];
        let mut headers = Headers::new();
        for (name, sensitive) in fields {
            if sensitive {
                headers.insert_sensitive(name, "v").unwrap();
            } else {
                headers.append(name, "v").unwrap();
            }
        }
        headers.strip_credentials();
        let kept = |n: &str| n != "cookie" && !fields.iter().any(|&(f, s)| s && f == n);
        let expected = fields.iter().filter(|&&(n, _)| kept(n)).count();
        assert_eq!(headers.iter().len(), expected);
        for (name, _) in headers.iter() {
            assert!(kept(name));
        }
    }
}
