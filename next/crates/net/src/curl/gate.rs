//! Which libcurl can serve, and which of its features a request may use: pure decisions on
//! the version number and the feature bits, apart from the FFI so every host tests them.

use std::ffi::{CStr, c_char, c_int, c_long};

use crate::Method;

/// `version_num` (`0xXXYYZZ`) at which each libcurl capability we rely on appeared.
pub(super) mod since {
    /// Floor: the newest option every transfer sets (`CURLOPT_SUPPRESS_CONNECT_HEADERS`,
    /// 7.54), after `CURLINFO_ACTIVESOCKET` (7.45) and `CURLOPT_PIPEWAIT` (7.43).
    pub(in crate::curl) const FLOOR: u32 = 0x07_36_00;
    /// `curl_ws_*` (7.86, experimental until 8.11).
    pub(in crate::curl) const WEBSOCKET: u32 = 0x07_56_00;
    /// `CURL_HTTP_VERSION_3` races h3 against h2 / h1 and falls back (7.88).
    pub(in crate::curl) const HTTP3_RACE: u32 = 0x07_58_00;
    /// Transfers share the multi's receive buffer (8.7): a large `CURLOPT_BUFFERSIZE` no
    /// longer costs each transfer its own.
    pub(in crate::curl) const SHARED_RECV_BUFFER: u32 = 0x08_07_00;
    /// `CURLSSLOPT_EARLYDATA` (8.11).
    pub(in crate::curl) const EARLY_DATA: u32 = 0x08_0b_00;
}

pub(super) const CURL_VERSION_LIBZ: c_int = 1 << 3;
pub(super) const CURL_VERSION_ASYNCHDNS: c_int = 1 << 7;
pub(super) const CURL_VERSION_HTTP2: c_int = 1 << 16;
/// TLS to the proxy (`CURLPROXY_HTTPS`): curl 7.52 with a TLS backend that has it.
pub(super) const CURL_VERSION_HTTPS_PROXY: c_int = 1 << 21;
pub(super) const CURL_VERSION_BROTLI: c_int = 1 << 23;
pub(super) const CURL_VERSION_ZSTD: c_int = 1 << 26;
/// The build speaks HTTP/3 (`CURL_VERSION_HTTP3`).
pub(super) const CURL_VERSION_HTTP3: c_int = 1 << 25;

pub(super) const CURL_HTTP_VERSION_NONE: c_long = 0;
pub(super) const CURL_HTTP_VERSION_2TLS: c_long = 4;
pub(super) const CURL_HTTP_VERSION_3: c_long = 30;

pub(super) const CURLE_NOT_BUILT_IN: c_int = 4;
pub(super) const CURLE_UNKNOWN_OPTION: c_int = 48;

/// Why a libcurl of `version_num` with `features` cannot serve, if it cannot: below the
/// floor, or a synchronous resolver. Lookups would run on the thread that dispatches the
/// epoll set (`NOSIGNAL`, required in a threaded process, also removes their timeout), and
/// every transfer in the process would wait on a slow DNS server.
pub(super) fn refusal(version_num: u32, features: c_int) -> Option<&'static str> {
    if version_num < since::FLOOR {
        Some("libcurl is older than 7.54")
    } else if features & CURL_VERSION_ASYNCHDNS == 0 {
        Some("libcurl resolves names synchronously")
    } else {
        None
    }
}

/// `CURLOPT_HTTP_VERSION`: HTTP/3 raced against HTTP/2 and 1.1 where the build speaks it and
/// curl does the race (R9), else HTTP/2 over TLS (h1 on plain TCP, and the fallback) where
/// the build has it, else curl's own choice.
pub(super) fn http_version(version_num: u32, features: c_int) -> c_long {
    if features & CURL_VERSION_HTTP3 != 0 && version_num >= since::HTTP3_RACE {
        CURL_HTTP_VERSION_3
    } else if features & CURL_VERSION_HTTP2 != 0 {
        CURL_HTTP_VERSION_2TLS
    } else {
        CURL_HTTP_VERSION_NONE
    }
}

/// Does `CURLOPT_HTTP_VERSION` value `version` multiplex (so `PIPEWAIT` pays)?
pub(super) fn multiplexes(version: c_long) -> bool {
    matches!(version, CURL_HTTP_VERSION_2TLS | CURL_HTTP_VERSION_3)
}

/// Does a `curl_version_info_data::protocols` list name `protocol`?
///
/// # Safety
///
/// `list` is null or a null-terminated array of NUL-terminated strings.
pub(super) unsafe fn lists_protocol(mut list: *const *const c_char, protocol: &[u8]) -> bool {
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

/// Does a body-less request still send `Content-Length: 0` (an empty body)? Every method
/// but `GET` and `HEAD`, as the other stacks do.
pub(super) fn sends_empty_body(method: Method) -> bool {
    !matches!(method, Method::Get | Method::Head)
}

/// A `curl_easy_setopt` result meaning this build lacks the feature.
pub(super) fn not_in_build(code: c_int) -> bool {
    matches!(code, CURLE_NOT_BUILT_IN | CURLE_UNKNOWN_OPTION)
}

/// TLS 1.3 early data (curl 8.11, ignored by TLS backends without it): a resumed connection
/// carries the request in its first flight. Safe, body-less requests only (RFC 8470 §2:
/// early data can be replayed).
pub(super) fn early_data(version_num: u32, method: Method) -> bool {
    version_num >= since::EARLY_DATA && matches!(method, Method::Get | Method::Head)
}

/// Would curl decode a body with this `Content-Encoding` once `ACCEPT_ENCODING` is set?
/// Only codings this build handles (others pass through; newer curl fails the transfer).
pub(super) fn decodes(features: c_int, content_encoding: Option<&str>) -> bool {
    let mut codings = content_encoding
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("identity"))
        .peekable();
    let known = |coding: &str| {
        let is = |name: &str| coding.eq_ignore_ascii_case(name);
        let feature = if is("gzip") || is("x-gzip") || is("deflate") {
            CURL_VERSION_LIBZ
        } else if is("br") {
            CURL_VERSION_BROTLI
        } else if is("zstd") {
            CURL_VERSION_ZSTD
        } else {
            return false;
        };
        features & feature != 0
    };
    codings.peek().is_some() && codings.all(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_numbers_match_release_numbers() {
        assert_eq!(since::FLOOR, 7 << 16 | 54 << 8);
        assert_eq!(since::WEBSOCKET, 7 << 16 | 86 << 8);
        assert_eq!(since::HTTP3_RACE, 7 << 16 | 88 << 8);
        assert_eq!(since::SHARED_RECV_BUFFER, 8 << 16 | 7 << 8);
        assert_eq!(since::EARLY_DATA, 8 << 16 | 11 << 8);
        let table = [
            since::FLOOR,
            since::WEBSOCKET,
            since::HTTP3_RACE,
            since::SHARED_RECV_BUFFER,
            since::EARLY_DATA,
        ];
        assert!(table.is_sorted(), "the table ascends from the floor");
    }

    #[test]
    fn only_a_modern_asynchronous_build_serves() {
        let async_dns = CURL_VERSION_ASYNCHDNS;
        assert_eq!(refusal(since::FLOOR, async_dns), None);
        assert!(
            refusal(since::FLOOR - 0x100, async_dns).is_some(),
            "too old"
        );
        assert!(refusal(since::EARLY_DATA, 0).is_some(), "synchronous DNS");
    }

    #[test]
    fn the_newest_multiplexed_version_the_build_serves() {
        let h2 = CURL_VERSION_HTTP2;
        let (h3, race) = (CURL_VERSION_HTTP3 | h2, since::HTTP3_RACE);
        assert_eq!(http_version(race, h3), CURL_HTTP_VERSION_3);
        assert_eq!(http_version(race, h2), CURL_HTTP_VERSION_2TLS);
        assert_eq!(http_version(race, 0), CURL_HTTP_VERSION_NONE);
        // An h3 build older than the race would not fall back from h3: it asks for h2.
        assert_eq!(http_version(race - 0x100, h3), CURL_HTTP_VERSION_2TLS);
        assert!(multiplexes(CURL_HTTP_VERSION_3) && multiplexes(CURL_HTTP_VERSION_2TLS));
        assert!(!multiplexes(CURL_HTTP_VERSION_NONE));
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
        for method in [Method::Post, Method::Put, Method::Patch, Method::Delete] {
            assert!(sends_empty_body(method), "{method}");
        }
        assert!(!sends_empty_body(Method::Get) && !sends_empty_body(Method::Head));
    }

    #[test]
    fn missing_features_are_recognised() {
        assert!(not_in_build(CURLE_NOT_BUILT_IN) && not_in_build(CURLE_UNKNOWN_OPTION));
        assert!(!not_in_build(0), "OK is a success, not a gap");
        assert!(!not_in_build(43), "BAD_FUNCTION_ARGUMENT stays fatal");
    }

    #[test]
    fn early_data_is_for_safe_requests_on_new_curl() {
        assert!(early_data(since::EARLY_DATA, Method::Get));
        assert!(
            !early_data(since::EARLY_DATA - 0x100, Method::Get),
            "old curl"
        );
        assert!(!early_data(since::EARLY_DATA, Method::Post), "replayable");
    }

    #[test]
    fn decoding_needs_every_coding_in_the_build() {
        let (libz, br) = (CURL_VERSION_LIBZ, CURL_VERSION_BROTLI);
        assert!(decodes(libz, Some("gzip")) && decodes(libz, Some("GZip, identity")));
        assert!(decodes(libz | br, Some("gzip, br")));
        assert!(
            !decodes(libz, Some("gzip, br")),
            "one coding is not built in"
        );
        assert!(!decodes(libz, Some("identity")) && !decodes(libz, None));
        assert!(!decodes(libz, Some("compress")), "unknown coding");
    }
}
