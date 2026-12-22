//! Pure `NSURLSession` mappings: `NSError` codes → [`NetError`], request
//! headers → `setValue:forHTTPHeaderField:` fields, [`qos::Qos`] → network
//! service type. Nothing here touches Objective-C, so the tests run on every
//! host.

#![cfg(any(target_vendor = "apple", test))]

use crate::http::HeaderMap;

use crate::error::{NetError, TimeoutPhase};

/// The `NSError` domain an error code belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Domain {
    /// `NSURLErrorDomain`.
    Url,
    /// `NSPOSIXErrorDomain`: the code is an `errno`.
    Posix,
    /// Any other domain (`kCFErrorDomainCFNetwork`, `NSOSStatusErrorDomain`…).
    Other,
}

/// Map an `NSError` onto the taxonomy. `desc` (the localized description)
/// is only built when the variant carries text.
pub(crate) fn ns_error(domain: Domain, code: isize, desc: impl FnOnce() -> String) -> NetError {
    match domain {
        Domain::Url => ns_url_error(code, desc),
        Domain::Posix => match i32::try_from(code) {
            Ok(errno) => NetError::os(errno, desc()),
            Err(_) => NetError::backend("NSPOSIXErrorDomain", code as i64, desc()),
        },
        Domain::Other => NetError::backend("NSError", code as i64, desc()),
    }
}

/// `NSURLErrorDomain` codes (`NSURLError.h`) → taxonomy.
pub(crate) fn ns_url_error(code: isize, desc: impl FnOnce() -> String) -> NetError {
    match code {
        // `NSURLErrorTimedOut`: `timeoutInterval` is an idle timeout.
        -1001 => NetError::timeout(TimeoutPhase::Idle),
        // `NSURLErrorCancelled`.
        -999 => NetError::Cancelled,
        // `NSURLErrorHTTPTooManyRedirects`.
        -1007 => NetError::TooManyRedirects,
        // `CannotFindHost`, `DNSLookupFailed`.
        -1003 | -1006 => NetError::Dns(desc()),
        // `SecureConnectionFailed` … `ClientCertificateRequired`.
        -1206..=-1200 => NetError::Tls(desc()),
        // `NotConnectedToInternet`, `CannotConnectToHost`,
        // `NetworkConnectionLost`, `DataNotAllowed`.
        -1009 | -1004 | -1005 | -1020 => NetError::Connect(desc()),
        _ => NetError::backend("NSURLErrorDomain", code as i64, desc()),
    }
}

/// `NSURLRequestNetworkServiceType` for a client's [`qos::Qos`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceType {
    /// `NSURLNetworkServiceTypeDefault` (left unset on the request).
    Default,
    /// `NSURLNetworkServiceTypeBackground`: LEDBAT-style yielding.
    Background,
    /// `NSURLNetworkServiceTypeResponsiveData`: the user is waiting.
    ResponsiveData,
}

/// The service type that expresses `qos`.
pub(crate) const fn service_type(qos: qos::Qos) -> ServiceType {
    match qos {
        qos::Qos::Background => ServiceType::Background,
        qos::Qos::UserInitiated | qos::Qos::UserInteractive => ServiceType::ResponsiveData,
        qos::Qos::Utility | qos::Qos::Default => ServiceType::Default,
    }
}

/// Call `set(name, value)` once per header name, repeated values joined:
/// `setValue:forHTTPHeaderField:` replaces, so repeats are folded with
/// `", "` (RFC 9110 §5.3), `Cookie` with `"; "` (RFC 6265 §5.4).
///
/// # Errors
/// [`NetError::Invalid`] for a value that is not UTF-8 (an `NSString`
/// cannot carry it; it is rejected, never dropped). Fields before it were
/// already passed to `set`.
pub(crate) fn for_each_field(
    headers: &HeaderMap,
    mut set: impl FnMut(&str, &str),
) -> Result<(), NetError> {
    let mut joined = String::new();
    for name in headers.keys() {
        let mut values = headers.get_all(name);
        let Some(first) = values.next() else {
            continue;
        };
        let first = utf8(name, first)?;
        let Some(second) = values.next() else {
            set(name.as_str(), first);
            continue;
        };
        let sep = if *name == crate::http::header::COOKIE {
            "; "
        } else {
            ", "
        };
        joined.clear();
        joined.push_str(first);
        for value in std::iter::once(second).chain(values) {
            joined.push_str(sep);
            joined.push_str(utf8(name, value)?);
        }
        set(name.as_str(), &joined);
    }
    Ok(())
}

/// The peer's close as `recv` reports it, from the task's `closeCode` /
/// `closeReason`: `None` when no close frame arrived (`0` = none yet,
/// 1006 = the connection dropped), so the receive error stands.
#[cfg(feature = "ws")]
pub(crate) fn peer_close(
    code: isize,
    reason: &[u8],
) -> Option<Result<Option<(u16, String)>, NetError>> {
    match code {
        0 | 1006 => None,
        // `NSURLSessionWebSocketCloseCodeNoStatusReceived`.
        1005 => Some(Ok(None)),
        _ => Some(match u16::try_from(code) {
            Ok(code) => crate::ws::close_status(code, reason).map(Some),
            Err(_) => Err(NetError::Protocol(format!(
                "invalid websocket close code {code}"
            ))),
        }),
    }
}

/// A header value as `&str`.
fn utf8<'v>(
    name: &crate::http::HeaderName,
    value: &'v crate::http::HeaderValue,
) -> Result<&'v str, NetError> {
    std::str::from_utf8(value.as_bytes())
        .map_err(|_| NetError::Invalid(format!("header {name}: NSURLRequest needs UTF-8")))
}

#[cfg(test)]
mod tests {
    use crate::http::HeaderValue;

    use super::*;

    fn desc() -> String {
        "d".to_owned()
    }

    #[test]
    fn url_error_codes() {
        assert_eq!(
            ns_url_error(-1001, desc),
            NetError::timeout(TimeoutPhase::Idle)
        );
        assert_eq!(ns_url_error(-999, desc), NetError::Cancelled);
        assert_eq!(ns_url_error(-1007, desc), NetError::TooManyRedirects);
        for code in [-1003, -1006] {
            assert_eq!(ns_url_error(code, desc), NetError::Dns("d".into()));
        }
        for code in -1206..=-1200 {
            assert_eq!(ns_url_error(code, desc), NetError::Tls("d".into()));
        }
        for code in [-1009, -1004, -1005, -1020] {
            assert_eq!(ns_url_error(code, desc), NetError::Connect("d".into()));
        }
        assert_eq!(
            ns_url_error(-1011, desc),
            NetError::backend("NSURLErrorDomain", -1011, "d")
        );
        assert_eq!(
            ns_url_error(-1199, desc),
            NetError::backend("NSURLErrorDomain", -1199, "d")
        );
    }

    #[test]
    fn description_only_built_when_carried() {
        let never = || -> String { panic!("description not needed") };
        assert_eq!(ns_url_error(-999, never), NetError::Cancelled);
    }

    #[test]
    fn other_domains() {
        assert_eq!(ns_error(Domain::Posix, 54, desc), NetError::os(54, "d"));
        assert_eq!(
            ns_error(Domain::Other, -9806, desc),
            NetError::backend("NSError", -9806, "d")
        );
        assert_eq!(ns_error(Domain::Url, -999, desc), NetError::Cancelled);
    }

    #[test]
    fn service_types() {
        assert_eq!(service_type(qos::Qos::Background), ServiceType::Background);
        assert_eq!(service_type(qos::Qos::Utility), ServiceType::Default);
        assert_eq!(service_type(qos::Qos::Default), ServiceType::Default);
        assert_eq!(
            service_type(qos::Qos::UserInitiated),
            ServiceType::ResponsiveData
        );
        assert_eq!(
            service_type(qos::Qos::UserInteractive),
            ServiceType::ResponsiveData
        );
    }

    fn fields(headers: &HeaderMap) -> Result<Vec<(String, String)>, NetError> {
        let mut out = Vec::new();
        for_each_field(headers, |n, v| out.push((n.to_owned(), v.to_owned())))?;
        Ok(out)
    }

    #[test]
    fn repeated_fields_are_joined() {
        let mut h = HeaderMap::new();
        h.append(
            crate::http::HeaderName::from_static("accept"),
            HeaderValue::from_static("a"),
        );
        h.append(
            crate::http::HeaderName::from_static("accept"),
            HeaderValue::from_static("b"),
        );
        h.append(
            crate::http::HeaderName::from_static("cookie"),
            HeaderValue::from_static("x=1"),
        );
        h.append(
            crate::http::HeaderName::from_static("cookie"),
            HeaderValue::from_static("y=2"),
        );
        h.append(
            crate::http::HeaderName::from_static("x-one"),
            HeaderValue::from_static("solo"),
        );
        let got = fields(&h).unwrap();
        assert_eq!(
            got,
            [
                ("accept".to_owned(), "a, b".to_owned()),
                ("cookie".to_owned(), "x=1; y=2".to_owned()),
                ("x-one".to_owned(), "solo".to_owned()),
            ]
        );
    }

    #[test]
    fn non_utf8_is_rejected() {
        let mut h = HeaderMap::new();
        h.append(
            crate::http::HeaderName::from_static("x-bin"),
            HeaderValue::from_bytes(b"\xff").unwrap(),
        );
        assert!(matches!(fields(&h), Err(NetError::Invalid(_))));
        let mut h = HeaderMap::new();
        h.append(
            crate::http::HeaderName::from_static("x-bin"),
            HeaderValue::from_static("ok"),
        );
        h.append(
            crate::http::HeaderName::from_static("x-bin"),
            HeaderValue::from_bytes(b"\xfe").unwrap(),
        );
        assert!(matches!(fields(&h), Err(NetError::Invalid(_))));
    }

    #[test]
    fn peer_closes() {
        assert_eq!(peer_close(0, b""), None);
        assert_eq!(peer_close(1006, b""), None);
        assert_eq!(peer_close(1005, b""), Some(Ok(None)));
        assert_eq!(
            peer_close(1000, b"bye"),
            Some(Ok(Some((1000, "bye".into()))))
        );
        assert!(matches!(
            peer_close(1004, b""),
            Some(Err(NetError::Protocol(_)))
        ));
        assert!(matches!(
            peer_close(70_000, b""),
            Some(Err(NetError::Protocol(_)))
        ));
    }

    #[test]
    fn empty_map_sets_nothing() {
        assert_eq!(fields(&HeaderMap::new()).unwrap(), Vec::new());
    }
}
