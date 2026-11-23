//! Conversions to and from the [`http`] crate's types (`http` feature, SPEC §A28).
//!
//! Our types are the small subset a client needs, so each direction that can fail is a
//! [`TryFrom`] with a [`net::Error`](crate::Error): [`Kind::Invalid`] for a value ours
//! rejects (an unsupported method, a non-http(s) or relative URI, a non-UTF-8 header value).
//!
//! - [`Method`] converts to [`http::Method`]; `TRACE`, `CONNECT` and extension methods are
//!   not [`Method`]s.
//! - [`Status`] and [`http::StatusCode`] share the range `100..=999`.
//! - [`Version`] maps to `HTTP/1.1`, `HTTP/2` and `HTTP/3`; `HTTP/1.0` reads as
//!   [`Version::Http1`], `HTTP/0.9` is refused.
//! - [`Headers`] and [`http::HeaderMap`] keep every field in order and the sensitive mark
//!   of every value (`HeaderValue::set_sensitive`).
//! - [`Url`] is an absolute http(s) [`http::Uri`].

use std::str::{self, FromStr};

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};

use crate::{Error, Headers, Kind, Method, Status, Url, Version};

const fn invalid(ctx: &'static str) -> Error {
    Error::new(Kind::Invalid, ctx)
}

impl From<Method> for http::Method {
    fn from(m: Method) -> Self {
        match m {
            Method::Get => Self::GET,
            Method::Head => Self::HEAD,
            Method::Post => Self::POST,
            Method::Put => Self::PUT,
            Method::Patch => Self::PATCH,
            Method::Delete => Self::DELETE,
            Method::Options => Self::OPTIONS,
        }
    }
}

impl TryFrom<&http::Method> for Method {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] for `TRACE`, `CONNECT` and extension methods.
    fn try_from(m: &http::Method) -> Result<Self, Error> {
        Self::try_from(m.as_str())
    }
}

impl TryFrom<http::Method> for Method {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] for `TRACE`, `CONNECT` and extension methods.
    fn try_from(m: http::Method) -> Result<Self, Error> {
        Self::try_from(&m)
    }
}

impl TryFrom<Status> for StatusCode {
    type Error = Error;

    /// # Errors
    ///
    /// Never in practice: both types cover `100..=999`.
    fn try_from(s: Status) -> Result<Self, Error> {
        Self::from_u16(s.get()).map_err(|_| invalid("status"))
    }
}

impl TryFrom<StatusCode> for Status {
    type Error = Error;

    /// # Errors
    ///
    /// Never in practice: both types cover `100..=999`.
    fn try_from(s: StatusCode) -> Result<Self, Error> {
        Self::try_from(s.as_u16())
    }
}

impl From<Version> for http::Version {
    fn from(v: Version) -> Self {
        match v {
            Version::Http1 => Self::HTTP_11,
            Version::Http2 => Self::HTTP_2,
            Version::Http3 => Self::HTTP_3,
        }
    }
}

impl TryFrom<http::Version> for Version {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] for `HTTP/0.9`.
    fn try_from(v: http::Version) -> Result<Self, Error> {
        match v {
            http::Version::HTTP_10 | http::Version::HTTP_11 => Ok(Self::Http1),
            http::Version::HTTP_2 => Ok(Self::Http2),
            http::Version::HTTP_3 => Ok(Self::Http3),
            _ => Err(invalid("version")),
        }
    }
}

impl TryFrom<&Headers> for HeaderMap {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] if `http` rejects a name or value.
    fn try_from(h: &Headers) -> Result<Self, Error> {
        let mut map = Self::with_capacity(h.iter().len());
        for (name, value, sensitive) in h.fields() {
            let mut value =
                HeaderValue::from_bytes(value.as_bytes()).map_err(|_| invalid("header value"))?;
            value.set_sensitive(sensitive);
            map.append(
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("header name"))?,
                value,
            );
        }
        Ok(map)
    }
}

impl TryFrom<&HeaderMap> for Headers {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] for a value that is not UTF-8.
    fn try_from(map: &HeaderMap) -> Result<Self, Error> {
        let mut headers = Self::new();
        for (name, value) in map {
            let text = str::from_utf8(value.as_bytes()).map_err(|_| invalid("header value"))?;
            let value_sensitive = value.is_sensitive();
            if value_sensitive {
                headers.append_sensitive(name.as_str(), text)?;
            } else {
                headers.append(name.as_str(), text)?;
            }
        }
        Ok(headers)
    }
}

impl TryFrom<&Url> for Uri {
    type Error = Error;

    /// # Errors
    ///
    /// Never in practice: a [`Url`] is a valid absolute URI.
    fn try_from(u: &Url) -> Result<Self, Error> {
        Self::from_str(u.as_ref()).map_err(|_| invalid("url"))
    }
}

impl TryFrom<&Uri> for Url {
    type Error = Error;

    /// # Errors
    ///
    /// [`Kind::Invalid`] unless the URI is an absolute http(s) URL with a host and no userinfo.
    fn try_from(u: &Uri) -> Result<Self, Error> {
        u.to_string().parse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn methods_convert_both_ways() {
        for m in [
            Method::Get,
            Method::Head,
            Method::Post,
            Method::Put,
            Method::Patch,
            Method::Delete,
            Method::Options,
        ] {
            let theirs = http::Method::from(m);
            assert_eq!(theirs.as_str(), m.as_str());
            assert_eq!(Method::try_from(&theirs), Ok(m));
            assert_eq!(Method::try_from(theirs), Ok(m));
        }
        assert_eq!(
            Method::try_from(http::Method::TRACE)
                .expect_err("trace")
                .kind,
            Kind::Invalid
        );
        assert!(Method::try_from(http::Method::CONNECT).is_err());
    }

    #[test]
    fn statuses_convert_both_ways() {
        for code in [100, 200, 301, 404, 503, 999] {
            let ours = Status::try_from(code).expect("status");
            let theirs = StatusCode::try_from(ours).expect("status code");
            assert_eq!(theirs.as_u16(), code);
            assert_eq!(Status::try_from(theirs), Ok(ours));
        }
    }

    #[test]
    fn versions_convert() {
        for v in [Version::Http1, Version::Http2, Version::Http3] {
            assert_eq!(Version::try_from(http::Version::from(v)), Ok(v));
        }
        assert_eq!(
            Version::try_from(http::Version::HTTP_10),
            Ok(Version::Http1)
        );
        assert!(Version::try_from(http::Version::HTTP_09).is_err());
    }

    #[test]
    fn headers_convert_both_ways_in_order_with_duplicates() {
        let mut ours = Headers::new();
        ours.append("Set-Cookie", "a=1").expect("header");
        ours.append("Content-Type", "text/plain").expect("header");
        ours.append("set-cookie", "b=2").expect("header");
        let theirs = HeaderMap::try_from(&ours).expect("map");
        assert_eq!(theirs.len(), 3);
        assert_eq!(theirs["content-type"], "text/plain");
        let cookies: Vec<_> = theirs.get_all("set-cookie").iter().collect();
        assert_eq!(cookies, ["a=1", "b=2"]);
        let back = Headers::try_from(&theirs).expect("headers");
        assert_eq!(back.get("content-type"), Some("text/plain"));
        assert_eq!(
            back.get_all("set-cookie").collect::<Vec<_>>(),
            ["a=1", "b=2"]
        );
    }

    #[test]
    fn a_non_utf8_header_value_is_refused() {
        let mut map = HeaderMap::new();
        map.insert("x", HeaderValue::from_bytes(&[0xff, 0xfe]).expect("value"));
        assert_eq!(
            Headers::try_from(&map).expect_err("utf-8").kind,
            Kind::Invalid
        );
    }

    #[test]
    fn obs_text_survives() {
        let mut ours = Headers::new();
        ours.insert("x", "café").expect("header");
        let theirs = HeaderMap::try_from(&ours).expect("map");
        assert_eq!(
            Headers::try_from(&theirs).expect("back").get("x"),
            Some("café")
        );
    }

    #[test]
    fn urls_convert_both_ways() {
        let url: Url = "https://example.com:8443/a/b?q=1".parse().expect("url");
        let uri = Uri::try_from(&url).expect("uri");
        assert_eq!(uri.host(), Some("example.com"));
        assert_eq!(uri.port_u16(), Some(8443));
        assert_eq!(
            uri.path_and_query().map(http::uri::PathAndQuery::as_str),
            Some("/a/b?q=1")
        );
        assert_eq!(Url::try_from(&uri), Ok(url));
    }

    #[test]
    fn uris_ours_rejects_are_refused() {
        for s in [
            "/relative",
            "ftp://example.com/",
            "http://user@example.com/",
        ] {
            let uri = Uri::from_str(s).expect("uri");
            assert_eq!(Url::try_from(&uri).expect_err(s).kind, Kind::Invalid, "{s}");
        }
    }

    #[test]
    fn the_sensitive_mark_survives_both_ways() {
        let mut ours = Headers::new();
        ours.insert_sensitive("authorization", "secret")
            .expect("header");
        ours.append("accept", "*/*").expect("header");
        let theirs = HeaderMap::try_from(&ours).expect("map");
        assert!(theirs["authorization"].is_sensitive());
        assert!(!theirs["accept"].is_sensitive());
        let back = Headers::try_from(&theirs).expect("headers");
        let marks: Vec<_> = back.fields().map(|(n, _, s)| (n, s)).collect();
        assert_eq!(marks, [("authorization", true), ("accept", false)]);
        assert!(!format!("{back:?}").contains("secret"));
    }
}
