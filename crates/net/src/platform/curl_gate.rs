//! libcurl version and build gating for the Linux backend: pure decisions,
//! kept apart from the FFI so they are tested on every host.

use std::ffi::{CStr, c_char, c_int, c_long};
use std::fmt;

use http::uri::Scheme;
use http::{Method, Uri};

use crate::options::HttpVersionPref;

/// `version_num` (`0xXXYYZZ`) at which each libcurl capability we use appeared.
pub(crate) mod since {
    /// Floor: `curl_multi_poll` (7.66) and `curl_multi_wakeup` (7.68).
    pub(crate) const FLOOR: u32 = 0x07_44_00;
    /// `CURLOPT_PREREQFUNCTION` (7.80).
    pub(crate) const PREREQ: u32 = 0x07_50_00;
    /// `CURLOPT_REDIR_PROTOCOLS_STR` (7.85).
    pub(crate) const REDIR_PROTOCOLS_STR: u32 = 0x07_55_00;
    /// `curl_ws_*` (7.86, experimental until 8.11).
    pub(crate) const WEBSOCKET: u32 = 0x07_56_00;
    /// `CURL_HTTP_VERSION_3` falls back to TCP (7.88; h3-only before).
    pub(crate) const H3_FALLBACK: u32 = 0x07_58_00;
    /// Transfers share the multi's receive buffer (8.7): a large
    /// `CURLOPT_BUFFERSIZE` no longer costs each transfer its own.
    pub(crate) const SHARED_RECV_BUFFER: u32 = 0x08_07_00;
    /// `CURLSSLOPT_EARLYDATA` (8.11).
    pub(crate) const EARLY_DATA: u32 = 0x08_0b_00;
    /// `CURLFOLLOW_OBEYCODE` (8.13).
    pub(crate) const FOLLOW_OBEYCODE: u32 = 0x08_0d_00;
}

/// A `version_num`, displayed as `major.minor.patch`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CurlVersion(u32);

impl CurlVersion {
    #[inline]
    pub(crate) const fn new(n: u32) -> Self {
        Self(n)
    }

    #[inline]
    pub(crate) const fn bits(self) -> u32 {
        self.0
    }
}


impl From<CurlVersion> for u32 {
    #[inline]
    fn from(v: CurlVersion) -> Self {
        v.bits()
    }
}

impl fmt::Display for CurlVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [_, major, minor, patch] = self.bits().to_be_bytes();
        write!(f, "{major}.{minor}.{patch}")
    }
}

pub(crate) const CURL_VERSION_HTTP2: c_int = 1 << 16;
pub(crate) const CURL_VERSION_HTTP3: c_int = 1 << 25;
pub(crate) const CURL_HTTP_VERSION_NONE: c_long = 0;
pub(crate) const CURL_HTTP_VERSION_1_1: c_long = 2;
pub(crate) const CURL_HTTP_VERSION_2TLS: c_long = 4;
pub(crate) const CURL_HTTP_VERSION_3: c_long = 30;

/// `CURLOPT_HTTP_VERSION` for a request. `CURL_HTTP_VERSION_3` = h3 raced
/// against TCP with fallback (curl ≥ 7.88; https only), on a new connection
/// only: a pooled HTTP/2 connection is reused as is. TCP starts once QUIC
/// stayed silent for curl's happy-eyeballs delay and then needs two more
/// round trips to win, so a new connection that ends up on TCP is a QUIC
/// failure, not a lost photo finish. `h3_for`: the request's URL when the
/// core asks for h3 there.
pub(crate) fn http_version(
    pref: HttpVersionPref,
    h3_for: Option<&Uri>,
    version: u32,
    features: c_int,
) -> c_long {
    let h3 = h3_for.is_some_and(|uri| uri.scheme() == Some(&Scheme::HTTPS))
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

/// Does a `curl_version_info_data::protocols` list name `protocol`?
///
/// # Safety
/// `list` is null or a null-terminated array of NUL-terminated strings.
pub(crate) unsafe fn lists_protocol(mut list: *const *const c_char, protocol: &[u8]) -> bool {
    if list.is_null() {
        return false;
    }
    loop {
        // SAFETY: within the array, up to and including its terminator.
        let entry = unsafe { *list };
        if entry.is_null() {
            return false;
        }
        // SAFETY: a non-null entry is a NUL-terminated string.
        if unsafe { CStr::from_ptr(entry) }
            .to_bytes()
            .eq_ignore_ascii_case(protocol)
        {
            return true;
        }
        // SAFETY: `entry` was not the terminator, so a next slot exists.
        list = unsafe { list.add(1) };
    }
}

/// Does a body-less request still send `Content-Length: 0` (empty
/// `POSTFIELDS`)? Every method but GET and HEAD, as other stacks do.
pub(crate) fn sends_empty_body(method: &Method) -> bool {
    *method != Method::GET && *method != Method::HEAD
}

pub(crate) const CURLE_NOT_BUILT_IN: c_int = 4;
pub(crate) const CURLE_UNKNOWN_OPTION: c_int = 48;

/// A `curl_easy_setopt` result meaning this build lacks the feature.
pub(crate) fn not_in_build(code: c_int) -> bool {
    matches!(code, CURLE_NOT_BUILT_IN | CURLE_UNKNOWN_OPTION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_table_matches_release_numbers() {
        let table = [
            (since::FLOOR, "7.68.0"),
            (since::PREREQ, "7.80.0"),
            (since::REDIR_PROTOCOLS_STR, "7.85.0"),
            (since::WEBSOCKET, "7.86.0"),
            (since::H3_FALLBACK, "7.88.0"),
            (since::SHARED_RECV_BUFFER, "8.7.0"),
            (since::EARLY_DATA, "8.11.0"),
            (since::FOLLOW_OBEYCODE, "8.13.0"),
        ];
        for (num, text) in table {
            assert_eq!(CurlVersion::new(num).to_string(), text, "{num:#08x}");
        }
        assert!(
            table.windows(2).all(|w| w[0].0 < w[1].0),
            "table ascends from the floor"
        );
    }

    #[test]
    fn http3_needs_fallback_capable_curl_and_https() {
        const ALL: c_int = CURL_VERSION_HTTP2 | CURL_VERSION_HTTP3;
        const NEW: u32 = since::H3_FALLBACK;
        let https: Uri = "https://example.com/".parse().expect("valid url");
        let http: Uri = "http://example.com/".parse().expect("valid url");
        let auto = HttpVersionPref::Auto;
        let v = |h3_for, version, features| http_version(auto, h3_for, version, features);
        assert_eq!(v(Some(&https), NEW, ALL), CURL_HTTP_VERSION_3, "h3");
        assert_eq!(
            v(Some(&https), NEW - 1, ALL),
            CURL_HTTP_VERSION_2TLS,
            "7.87 treats VERSION_3 as h3-only"
        );
        assert_eq!(v(Some(&http), NEW, ALL), CURL_HTTP_VERSION_2TLS, "http://");
        assert_eq!(
            v(Some(&https), NEW, CURL_VERSION_HTTP2),
            CURL_HTTP_VERSION_2TLS,
            "no h3 in this build"
        );
        assert_eq!(v(None, NEW, ALL), CURL_HTTP_VERSION_2TLS, "h3 not asked");
        assert_eq!(v(Some(&https), NEW, 0), CURL_HTTP_VERSION_NONE, "h1 build");
        assert_eq!(
            http_version(HttpVersionPref::Http1, Some(&https), NEW, ALL),
            CURL_HTTP_VERSION_1_1,
            "Http1 wins"
        );
    }

    #[test]
    fn protocol_list_lookup() {
        let names = [c"http", c"https", c"WS", c"wss"];
        let mut list: Vec<*const c_char> = names.iter().map(|s| s.as_ptr()).collect();
        list.push(std::ptr::null());
        // SAFETY: null-terminated array of static C strings.
        assert!(unsafe { lists_protocol(list.as_ptr(), b"ws") });
        // SAFETY: as above.
        assert!(!unsafe { lists_protocol(list.as_ptr(), b"ftp") });
        let none = [std::ptr::null::<c_char>()];
        // SAFETY: empty list.
        assert!(!unsafe { lists_protocol(none.as_ptr(), b"ws") });
        // SAFETY: null list.
        assert!(!unsafe { lists_protocol(std::ptr::null(), b"ws") });
    }

    #[test]
    fn empty_body_for_every_method_but_get_and_head() {
        let custom = Method::from_bytes(b"PURGE").expect("valid token");
        for m in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            custom,
        ] {
            assert!(sends_empty_body(&m), "{m}");
        }
        assert!(!sends_empty_body(&Method::GET), "GET");
        assert!(!sends_empty_body(&Method::HEAD), "HEAD");
    }

    #[test]
    fn missing_features_are_recognised() {
        assert!(not_in_build(CURLE_NOT_BUILT_IN), "NOT_BUILT_IN");
        assert!(not_in_build(CURLE_UNKNOWN_OPTION), "UNKNOWN_OPTION");
        assert!(!not_in_build(0), "OK is a success, not a gap");
        assert!(!not_in_build(43), "BAD_FUNCTION_ARGUMENT stays fatal");
    }
}
