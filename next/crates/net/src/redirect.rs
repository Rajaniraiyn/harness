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
    let get = match status {
        301 | 302 => method == Method::Post,
        303 => !matches!(method, Method::Get | Method::Head),
        _ => false,
    };
    if hops >= max {
        Next::TooMany
    } else {
        Next::Follow { to, get }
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
    use crate::{Body, Headers, Status, Version};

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

    /// Any status, method, hop count and limit: a redirect status follows with exactly the
    /// RFC 9110 method rewrite, the hop bound is never exceeded, and everything else (or a
    /// zero limit) returns the response.
    #[kani::proof]
    #[kani::unwind(16)]
    fn decision_follows_the_policy() {
        let code: u16 = kani::any();
        kani::assume((100..600).contains(&code));
        let (max, hops): (u8, u8) = (kani::any(), kani::any());
        let method = any_method();
        let from: Url = "http://a/".parse().unwrap();
        let mut headers = Headers::new();
        headers.append("location", "/b").unwrap();
        let response = Response {
            status: Status::try_from(code).unwrap(),
            version: Version::Http1,
            url: from.clone(),
            headers,
            body: Body::empty(),
        };
        match next(max, hops, method, &from, &response) {
            Next::Return => assert!(max == 0 || !matches!(code, 301 | 302 | 303 | 307 | 308)),
            Next::TooMany => assert!(max != 0 && hops >= max),
            Next::Follow { get, .. } => {
                assert!(hops < max, "followed past the hop bound");
                let rewritten = match code {
                    301 | 302 => method == Method::Post,
                    303 => !matches!(method, Method::Get | Method::Head),
                    307 | 308 => false,
                    _ => unreachable!("not a redirect status"),
                };
                assert_eq!(get, rewritten);
            }
        }
    }

    /// A hop to another origin keeps no credential: the header the client strips is gone,
    /// whatever else was sent.
    #[kani::proof]
    #[kani::unwind(16)]
    fn cross_origin_strips_credentials() {
        let mut headers = Headers::new();
        headers.append("authorization", "x").unwrap();
        headers.append("cookie", "x").unwrap();
        headers.append("x-api-key", "x").unwrap();
        headers.insert_sensitive("x-custom", "x").unwrap();
        headers.append("accept", "*/*").unwrap();
        headers.strip_credentials();
        for (name, _) in headers.iter() {
            assert!(!matches!(
                name,
                "authorization" | "cookie" | "x-api-key" | "x-custom"
            ));
        }
    }
}
