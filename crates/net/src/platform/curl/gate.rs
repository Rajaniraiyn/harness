//! libcurl version and build gating: pure decisions, apart from the FFI so
//! they are tested without a libcurl.

use std::ffi::{c_int, c_long};
use std::fmt;

use crate::http::{HeaderMap, Method};
use crate::url::Url;

use crate::options::HttpVersionPref;

/// `version_num` (`0xXXYYZZ`) at which each libcurl capability used appeared.
pub(crate) mod since {
    /// Floor: `curl_multi_poll` (7.66) and `curl_multi_wakeup` (7.68).
    pub(crate) const FLOOR: u32 = 0x07_44_00;
    /// `CURLOPT_PREREQFUNCTION` (7.80).
    pub(crate) const PREREQ: u32 = 0x07_50_00;
    /// `curl_ws_*` (7.86, experimental until 8.11).
    #[cfg(feature = "ws")]
    pub(crate) const WEBSOCKET: u32 = 0x07_56_00;
    /// `CURL_HTTP_VERSION_3` falls back to TCP (7.88; h3-only before).
    pub(crate) const H3_FALLBACK: u32 = 0x07_58_00;
    /// Transfers share the multi's receive buffer (8.7): a large
    /// `CURLOPT_BUFFERSIZE` no longer costs each transfer its own.
    pub(crate) const SHARED_RECV_BUFFER: u32 = 0x08_07_00;
    /// `CURLSSLOPT_EARLYDATA` (8.11).
    pub(crate) const EARLY_DATA: u32 = 0x08_0b_00;
}

/// A `version_num`, displayed as `major.minor.patch`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CurlVersion(pub(crate) u32);

impl fmt::Display for CurlVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [_, major, minor, patch] = self.0.to_be_bytes();
        write!(f, "{major}.{minor}.{patch}")
    }
}

pub(crate) const CURL_VERSION_LIBZ: c_int = 1 << 3;
pub(crate) const CURL_VERSION_ASYNCHDNS: c_int = 1 << 7;
pub(crate) const CURL_VERSION_HTTP2: c_int = 1 << 16;
/// TLS to the proxy (`CURLPROXY_HTTPS`).
pub(crate) const CURL_VERSION_HTTPS_PROXY: c_int = 1 << 21;
pub(crate) const CURL_VERSION_BROTLI: c_int = 1 << 23;
pub(crate) const CURL_VERSION_HTTP3: c_int = 1 << 25;
pub(crate) const CURL_VERSION_ZSTD: c_int = 1 << 26;
pub(crate) const CURL_HTTP_VERSION_NONE: c_long = 0;
pub(crate) const CURL_HTTP_VERSION_1_1: c_long = 2;
pub(crate) const CURL_HTTP_VERSION_2TLS: c_long = 4;
pub(crate) const CURL_HTTP_VERSION_3: c_long = 30;
pub(crate) const CURLE_NOT_BUILT_IN: c_int = 4;
pub(crate) const CURLE_UNKNOWN_OPTION: c_int = 48;

/// Why a libcurl of `version` with `features` cannot serve, if it cannot:
/// below the floor, or a synchronous resolver (with `NOSIGNAL`, required in
/// a threaded process, a synchronous lookup cannot time out and blocks the
/// client's one reactor thread).
pub(crate) fn refusal(version: u32, features: c_int) -> Option<String> {
    if version < since::FLOOR {
        return Some(format!(
            "{} is below the floor (curl_multi_poll, curl_multi_wakeup)",
            CurlVersion(version)
        ));
    }
    (features & CURL_VERSION_ASYNCHDNS == 0)
        .then(|| format!("{} resolves synchronously", CurlVersion(version)))
}

/// `CURLOPT_HTTP_VERSION` for a request. `CURL_HTTP_VERSION_3` = h3 raced
/// against TCP with fallback (curl ≥ 7.88; https only), on a new
/// connection only. `h3_for`: the request's URL when the core asks for h3.
pub(crate) fn http_version(
    pref: HttpVersionPref,
    h3_for: Option<&Url>,
    version: u32,
    features: c_int,
) -> c_long {
    let h3 = h3_for.is_some_and(|uri| uri.scheme() == "https")
        && version >= since::H3_FALLBACK
        && features & CURL_VERSION_HTTP3 != 0;
    if pref == HttpVersionPref::Http1 {
        CURL_HTTP_VERSION_1_1
    } else if h3 {
        CURL_HTTP_VERSION_3
    } else if features & CURL_VERSION_HTTP2 != 0 {
        CURL_HTTP_VERSION_2TLS
    } else {
        CURL_HTTP_VERSION_NONE
    }
}

/// Does a body-less request still send `Content-Length: 0` (empty
/// `POSTFIELDS`)? Every method but GET and HEAD, as other stacks do.
pub(crate) fn sends_empty_body(method: &Method) -> bool {
    *method != Method::GET && *method != Method::HEAD
}

/// A `curl_easy_setopt` result meaning this build lacks the feature.
pub(crate) fn not_in_build(code: c_int) -> bool {
    matches!(code, CURLE_NOT_BUILT_IN | CURLE_UNKNOWN_OPTION)
}

/// TLS 1.3 early data (curl ≥ 8.11): safe, body-less https requests only
/// (RFC 8470 §2: early data can be replayed).
pub(crate) fn early_data(version: u32, method: &Method, uri: &Url) -> bool {
    version >= since::EARLY_DATA && !sends_empty_body(method) && uri.scheme() == "https"
}

/// Would curl decode a body with these headers once `ACCEPT_ENCODING` is
/// set? Only when every listed coding is one this build handles (others
/// pass through on old curl).
pub(crate) fn curl_decodes(features: c_int, headers: &HeaderMap) -> bool {
    let handles = |coding: &[u8]| {
        let is = |name: &[u8]| coding.eq_ignore_ascii_case(name);
        let feature = if is(b"gzip") || is(b"x-gzip") || is(b"deflate") {
            CURL_VERSION_LIBZ
        } else if is(b"br") {
            CURL_VERSION_BROTLI
        } else if is(b"zstd") {
            CURL_VERSION_ZSTD
        } else {
            return false;
        };
        features & feature != 0
    };
    let mut codings = headers
        .get_all(crate::http::header::CONTENT_ENCODING)
        .flat_map(|v| v.as_bytes().split(|&b| b == b','))
        .map(<[u8]>::trim_ascii)
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case(b"identity"))
        .peekable();
    codings.peek().is_some() && codings.all(handles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_table_matches_release_numbers() {
        let table = [
            (since::FLOOR, "7.68.0"),
            (since::PREREQ, "7.80.0"),
            (since::WEBSOCKET, "7.86.0"),
            (since::H3_FALLBACK, "7.88.0"),
            (since::SHARED_RECV_BUFFER, "8.7.0"),
            (since::EARLY_DATA, "8.11.0"),
        ];
        for (num, text) in table {
            assert_eq!(CurlVersion(num).to_string(), text, "{num:#08x}");
        }
        assert!(table.windows(2).all(|w| w[0].0 < w[1].0), "ascending");
    }

    #[test]
    fn refuses_old_and_synchronous() {
        assert!(refusal(since::FLOOR - 1, CURL_VERSION_ASYNCHDNS).is_some());
        assert!(refusal(since::FLOOR, 0).is_some());
        assert!(refusal(since::FLOOR, CURL_VERSION_ASYNCHDNS).is_none());
    }

    #[test]
    fn http3_needs_fallback_capable_curl_and_https() {
        const ALL: c_int = CURL_VERSION_HTTP2 | CURL_VERSION_HTTP3;
        const NEW: u32 = since::H3_FALLBACK;
        let https: Url = "https://example.com/".parse().expect("url");
        let http: Url = "http://example.com/".parse().expect("url");
        let v = |h3_for, version, features| {
            http_version(HttpVersionPref::Auto, h3_for, version, features)
        };
        assert_eq!(v(Some(&https), NEW, ALL), CURL_HTTP_VERSION_3);
        assert_eq!(v(Some(&https), NEW - 1, ALL), CURL_HTTP_VERSION_2TLS);
        assert_eq!(v(Some(&http), NEW, ALL), CURL_HTTP_VERSION_2TLS);
        assert_eq!(v(None, NEW, ALL), CURL_HTTP_VERSION_2TLS);
        assert_eq!(
            v(Some(&https), NEW, CURL_VERSION_HTTP2),
            CURL_HTTP_VERSION_2TLS
        );
        assert_eq!(v(None, NEW, 0), CURL_HTTP_VERSION_NONE);
        assert_eq!(
            http_version(HttpVersionPref::Http1, Some(&https), NEW, ALL),
            CURL_HTTP_VERSION_1_1
        );
    }

    #[test]
    fn empty_body_and_early_data() {
        assert!(!sends_empty_body(&Method::GET));
        assert!(!sends_empty_body(&Method::HEAD));
        assert!(sends_empty_body(&Method::POST));
        assert!(sends_empty_body(&Method::DELETE));
        let https: Url = "https://a/".parse().expect("url");
        let http: Url = "http://a/".parse().expect("url");
        assert!(early_data(since::EARLY_DATA, &Method::GET, &https));
        assert!(!early_data(since::EARLY_DATA, &Method::POST, &https));
        assert!(!early_data(since::EARLY_DATA, &Method::GET, &http));
        assert!(!early_data(since::EARLY_DATA - 1, &Method::GET, &https));
        assert!(not_in_build(CURLE_NOT_BUILT_IN) && not_in_build(CURLE_UNKNOWN_OPTION));
        assert!(!not_in_build(0));
    }

    #[test]
    fn decodes_only_known_codings() {
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(
                crate::http::header::CONTENT_ENCODING,
                crate::http::HeaderValue::try_from(v).expect("value"),
            );
            m
        };
        let all = CURL_VERSION_LIBZ | CURL_VERSION_BROTLI | CURL_VERSION_ZSTD;
        assert!(curl_decodes(all, &h("gzip")));
        assert!(curl_decodes(all, &h("gzip, br")));
        assert!(!curl_decodes(CURL_VERSION_LIBZ, &h("gzip, br")));
        assert!(!curl_decodes(all, &h("identity")));
        assert!(!curl_decodes(all, &h("compress")));
        assert!(!curl_decodes(all, &HeaderMap::new()));
    }
}
