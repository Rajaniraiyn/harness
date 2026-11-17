//! Thin WinHTTP helpers: owned handles, the close gate, option setters, URL
//! cracking, header marshalling and error mapping.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use http::{HeaderMap, StatusCode};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FALSE, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::error::NetError;
use crate::response::HttpVersion;
use crate::util::{append_header_line, lock, try_append_header_bytes};

pub(super) type Hinternet = *mut c_void;

/// `WINHTTP_STATUS_CALLBACK` body type.
pub(super) type StatusCallback = unsafe extern "system" fn(Hinternet, usize, u32, *mut c_void, u32);

/// `CP_UTF8` (winnls.h) — avoids pulling the Globalization feature for one constant.
const CP_UTF8: u32 = 65001;

/// NUL-terminated UTF-16.
pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Win32 / WinHTTP error code → [`NetError`] (specific variants where they exist).
pub(super) fn map_error(api: &'static str, code: u32) -> NetError {
    match code {
        ERROR_WINHTTP_TIMEOUT => NetError::Timeout,
        ERROR_WINHTTP_OPERATION_CANCELLED => NetError::Cancelled,
        ERROR_WINHTTP_NAME_NOT_RESOLVED => NetError::Dns(format!("{api}: host name not resolved")),
        ERROR_WINHTTP_CANNOT_CONNECT => NetError::Offline(format!("{api}: cannot connect to host")),
        ERROR_WINHTTP_SECURE_FAILURE
        | ERROR_WINHTTP_SECURE_FAILURE_PROXY
        | ERROR_WINHTTP_SECURE_CHANNEL_ERROR
        | ERROR_WINHTTP_SECURE_INVALID_CA
        | ERROR_WINHTTP_SECURE_INVALID_CERT
        | ERROR_WINHTTP_SECURE_CERT_CN_INVALID
        | ERROR_WINHTTP_SECURE_CERT_DATE_INVALID
        | ERROR_WINHTTP_SECURE_CERT_REVOKED
        | ERROR_WINHTTP_SECURE_CERT_REV_FAILED
        | ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE => {
            NetError::Tls(format!("{api}: TLS failure (WinHTTP {code})"))
        }
        ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED | ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY => {
            NetError::Tls(format!("{api}: server requires a client certificate"))
        }
        ERROR_WINHTTP_INVALID_URL | ERROR_WINHTTP_UNRECOGNIZED_SCHEME => {
            NetError::Invalid(format!("{api}: invalid URL (WinHTTP {code})"))
        }
        ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        | ERROR_WINHTTP_HEADER_SIZE_OVERFLOW
        | ERROR_WINHTTP_HEADER_COUNT_EXCEEDED
        | ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW
        | ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW
        | ERROR_WINHTTP_REDIRECT_FAILED => {
            NetError::Protocol(format!("{api}: bad server response (WinHTTP {code})"))
        }
        _ => NetError::os(code as i32, api),
    }
}

/// `GetLastError()` of the call that just failed — only valid on the calling
/// thread right after a synchronous WinHTTP API failure (never in callbacks).
pub(super) fn last_error(api: &'static str) -> NetError {
    // SAFETY: plain thread-local read.
    map_error(api, unsafe { GetLastError() })
}

/// Async API that failed, from `WINHTTP_ASYNC_RESULT::dwResult`.
pub(super) fn api_name(id: usize) -> &'static str {
    match id as u32 {
        API_RECEIVE_RESPONSE => "WinHttpReceiveResponse",
        API_QUERY_DATA_AVAILABLE => "WinHttpQueryDataAvailable",
        API_READ_DATA => "WinHttpReadData",
        API_WRITE_DATA => "WinHttpWriteData",
        API_SEND_REQUEST => "WinHttpSendRequest",
        _ => "WinHTTP request",
    }
}

/// `WINHTTP_CALLBACK_STATUS_SECURE_FAILURE` flags → TLS error.
pub(super) fn secure_failure(flags: u32) -> NetError {
    const REASONS: [(u32, &str); 8] = [
        (WINHTTP_CALLBACK_STATUS_FLAG_CERT_REV_FAILED, "revocation check failed"),
        (WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CERT, "invalid certificate"),
        (WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED, "certificate revoked"),
        (WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA, "untrusted certificate authority"),
        (WINHTTP_CALLBACK_STATUS_FLAG_CERT_CN_INVALID, "certificate name mismatch"),
        (WINHTTP_CALLBACK_STATUS_FLAG_CERT_DATE_INVALID, "certificate expired or not yet valid"),
        (WINHTTP_CALLBACK_STATUS_FLAG_CERT_WRONG_USAGE, "certificate not valid for server auth"),
        (WINHTTP_CALLBACK_STATUS_FLAG_SECURITY_CHANNEL_ERROR, "secure channel error"),
    ];
    let reasons: Vec<&str> = REASONS
        .iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|&(_, why)| why)
        .collect();
    if reasons.is_empty() {
        NetError::Tls(format!("secure failure (flags {flags:#x})"))
    } else {
        NetError::Tls(reasons.join(", "))
    }
}

/// Owned `HINTERNET`, closed on drop.
pub(super) struct Handle(Hinternet);

// SAFETY: WinHTTP handles may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: see above — all WinHTTP entry points are thread-safe.
unsafe impl Sync for Handle {}

impl Handle {
    /// Wrap the result of a WinHTTP open call (`NULL` → last error).
    pub(super) fn new(raw: Hinternet, api: &'static str) -> Result<Self, NetError> {
        if raw.is_null() {
            Err(last_error(api))
        } else {
            Ok(Self(raw))
        }
    }

    #[inline]
    pub(super) fn raw(&self) -> Hinternet {
        self.0
    }

    #[inline]
    pub(super) fn into_raw(self) -> Hinternet {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: exclusive owner of a live handle.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Closing {
    Open,
    /// Close requested while a call was in progress; the last caller closes.
    Deferred,
    Closed,
}

struct GateState {
    busy: u32,
    closing: Closing,
}

/// A handle that is closed exactly once and never while one of our own API
/// calls on it is still executing — so a call from a non-callback thread can
/// never hit a freed (or recycled) handle value.
///
/// Callers of [`Gate::call`] / [`Gate::close`] must keep the owning context
/// alive (hold an `Arc`): closing may deliver `HANDLE_CLOSING` — and reclaim
/// the FFI lease — synchronously or on another thread.
pub(super) struct Gate {
    handle: Hinternet,
    state: Mutex<GateState>,
}

// SAFETY: the raw handle is only used through WinHTTP's thread-safe API.
unsafe impl Send for Gate {}
// SAFETY: see above.
unsafe impl Sync for Gate {}

impl Gate {
    /// Take ownership of an open handle (closed only via [`Gate::close`]).
    pub(super) fn new(handle: Hinternet) -> Self {
        Self {
            handle,
            state: Mutex::new(GateState {
                busy: 0,
                closing: Closing::Open,
            }),
        }
    }

    #[inline]
    pub(super) fn raw(&self) -> Hinternet {
        self.handle
    }

    /// Run `f(handle)` unless closing has started. `f` must capture
    /// `GetLastError` itself.
    pub(super) fn call<R>(&self, f: impl FnOnce(Hinternet) -> R) -> Option<R> {
        {
            let mut s = lock(&self.state);
            if s.closing != Closing::Open {
                return None;
            }
            s.busy += 1;
        }
        let out = f(self.handle);
        let close = {
            let mut s = lock(&self.state);
            s.busy -= 1;
            let close = s.busy == 0 && s.closing == Closing::Deferred;
            if close {
                s.closing = Closing::Closed;
            }
            close
        };
        if close {
            // SAFETY: last in-flight caller performs the deferred close, once.
            unsafe { WinHttpCloseHandle(self.handle) };
        }
        Some(out)
    }

    /// Close the handle once (deferred while a [`call`](Self::call) runs).
    pub(super) fn close(&self) {
        let now = {
            let mut s = lock(&self.state);
            match s.closing {
                Closing::Open if s.busy > 0 => {
                    s.closing = Closing::Deferred;
                    false
                }
                Closing::Open => {
                    s.closing = Closing::Closed;
                    true
                }
                Closing::Deferred | Closing::Closed => false,
            }
        };
        if now {
            // SAFETY: the state machine guarantees a single close.
            unsafe { WinHttpCloseHandle(self.handle) };
        }
    }
}

/// `WinHttpSetOption` with a plain value. `Err` carries the Win32 code.
pub(super) fn set_option<T: Copy>(h: Hinternet, option: u32, value: &T) -> Result<(), u32> {
    // SAFETY: `value` is valid for `size_of::<T>()` bytes for the call.
    let ok = unsafe {
        WinHttpSetOption(
            h,
            option,
            ptr::from_ref(value).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == FALSE {
        // SAFETY: thread-local read right after the failed call.
        Err(unsafe { GetLastError() })
    } else {
        Ok(())
    }
}

/// Best-effort tuning knob: unsupported on older builds
/// (`ERROR_WINHTTP_INVALID_OPTION`) or wrong handle type is fine.
#[inline]
pub(super) fn tune<T: Copy>(h: Hinternet, option: u32, value: T) {
    let _ = set_option(h, option, &value);
}

/// Install `cb` on `h` (before any context value is set).
pub(super) fn set_callback(h: Hinternet, cb: StatusCallback, flags: u32) -> Result<(), NetError> {
    // SAFETY: valid handle; `cb` is a 'static extern fn.
    let prev = unsafe { WinHttpSetStatusCallback(h, Some(cb), flags, 0) };
    // WINHTTP_INVALID_STATUS_CALLBACK is ((WINHTTP_STATUS_CALLBACK)(-1L)).
    if prev.map_or(0, |f| f as usize) == usize::MAX {
        Err(last_error("WinHttpSetStatusCallback"))
    } else {
        Ok(())
    }
}

/// Timeouts in ms for resolve / connect / send / receive + response headers.
pub(super) fn set_timeouts(h: Hinternet, timeout: std::time::Duration) {
    // 0 means "infinite" to WinHTTP — clamp a zero duration to 1 ms.
    let ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: valid request handle.
    unsafe { WinHttpSetTimeouts(h, ms, ms, ms, ms) };
    tune(h, WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, ms as u32);
}

/// Cracked request target (NUL-terminated wide host / path).
pub(super) struct Target {
    pub host: Vec<u16>,
    pub path: Vec<u16>,
    pub port: u16,
    pub secure: bool,
}

pub(super) fn crack_url(url: &str) -> Result<Target, NetError> {
    let url_w = wide(url);
    // SAFETY: plain C struct; all-zero is a valid initial state.
    let mut parts: URL_COMPONENTS = unsafe { std::mem::zeroed() };
    parts.dwStructSize = size_of::<URL_COMPONENTS>() as u32;
    parts.dwHostNameLength = u32::MAX;
    parts.dwUrlPathLength = u32::MAX;
    parts.dwExtraInfoLength = u32::MAX;
    // SAFETY: `url_w` is NUL-terminated and outlives the borrowed component pointers.
    if unsafe { WinHttpCrackUrl(url_w.as_ptr(), 0, 0, &mut parts) } == FALSE {
        return Err(NetError::Invalid(format!("unparseable URL: {url}")));
    }
    let secure = match parts.nScheme {
        WINHTTP_INTERNET_SCHEME_HTTPS => true,
        WINHTTP_INTERNET_SCHEME_HTTP => false,
        _ => return Err(NetError::Invalid(format!("unsupported URL scheme: {url}"))),
    };
    let slice = |p: *mut u16, n: u32| -> &[u16] {
        if p.is_null() || n == 0 {
            &[]
        } else {
            // SAFETY: WinHttpCrackUrl points into `url_w` with length `n`.
            unsafe { std::slice::from_raw_parts(p, n as usize) }
        }
    };
    let host_part = slice(parts.lpszHostName, parts.dwHostNameLength);
    if host_part.is_empty() {
        return Err(NetError::Invalid(format!("URL has no host: {url}")));
    }
    let mut host = host_part.to_vec();
    host.push(0);
    let mut path = slice(parts.lpszUrlPath, parts.dwUrlPathLength).to_vec();
    path.extend_from_slice(slice(parts.lpszExtraInfo, parts.dwExtraInfoLength));
    if path.is_empty() {
        path.push(u16::from(b'/'));
    }
    path.push(0);
    Ok(Target {
        host,
        path,
        port: parts.nPort,
        secure,
    })
}

// —— Newer-build entry points, resolved at runtime ——
//
// `WinHttpQueryHeadersEx` / `WinHttpAddRequestHeadersEx` only exist on newer
// winhttp.dll builds (Server 2022 / Windows 11 era). Importing them statically
// would stop the binary from loading on Windows 10, so resolve them once and
// fall back to the classic wide-string APIs.

type QueryHeadersExFn = unsafe extern "system" fn(
    *const c_void,
    u32,
    u64,
    u32,
    *mut u32,
    *const WINHTTP_HEADER_NAME,
    *mut c_void,
    *mut u32,
    *mut *mut WINHTTP_EXTENDED_HEADER,
    *mut u32,
) -> u32;

type AddRequestHeadersExFn =
    unsafe extern "system" fn(*mut c_void, u32, u64, u64, u32, *const WINHTTP_EXTENDED_HEADER) -> u32;

struct ExApi {
    query_headers_ex: Option<QueryHeadersExFn>,
    add_request_headers_ex: Option<AddRequestHeadersExFn>,
}

fn ex_api() -> &'static ExApi {
    static API: OnceLock<ExApi> = OnceLock::new();
    API.get_or_init(|| {
        let name = wide("winhttp.dll");
        // SAFETY: winhttp.dll is already loaded (static imports); no refcount taken.
        let module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if module.is_null() {
            return ExApi {
                query_headers_ex: None,
                add_request_headers_ex: None,
            };
        }
        // SAFETY: valid module + NUL-terminated ASCII names.
        let (q, a) = unsafe {
            (
                GetProcAddress(module, c"WinHttpQueryHeadersEx".as_ptr().cast()),
                GetProcAddress(module, c"WinHttpAddRequestHeadersEx".as_ptr().cast()),
            )
        };
        // SAFETY: the exports have exactly these documented signatures (winhttp.h).
        unsafe {
            ExApi {
                query_headers_ex: std::mem::transmute::<
                    windows_sys::Win32::Foundation::FARPROC,
                    Option<QueryHeadersExFn>,
                >(q),
                add_request_headers_ex: std::mem::transmute::<
                    windows_sys::Win32::Foundation::FARPROC,
                    Option<AddRequestHeadersExFn>,
                >(a),
            }
        }
    })
}

/// Add request headers as raw bytes (`WinHttpAddRequestHeadersEx`), or as
/// UTF-16 on older builds (ASCII values only — anything else is rejected
/// rather than silently dropped).
pub(super) fn add_request_headers(
    request: Hinternet,
    headers: &[(&[u8], &[u8])],
) -> Result<(), NetError> {
    if headers.is_empty() {
        return Ok(());
    }
    if let Some(add_ex) = ex_api().add_request_headers_ex {
        // One arena of NUL-terminated names / values, then a pointer table into it.
        let mut arena = Vec::with_capacity(headers.iter().map(|(n, v)| n.len() + v.len() + 2).sum());
        let mut offsets = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            let n = arena.len();
            arena.extend_from_slice(name);
            arena.push(0);
            let v = arena.len();
            arena.extend_from_slice(value);
            arena.push(0);
            offsets.push((n, v));
        }
        let base = arena.as_ptr();
        let table: Vec<WINHTTP_EXTENDED_HEADER> = offsets
            .iter()
            .map(|&(n, v)| WINHTTP_EXTENDED_HEADER {
                Anonymous1: WINHTTP_EXTENDED_HEADER_0 {
                    // SAFETY: offsets are within `arena`.
                    pszName: unsafe { base.add(n) },
                },
                Anonymous2: WINHTTP_EXTENDED_HEADER_1 {
                    // SAFETY: offsets are within `arena`.
                    pszValue: unsafe { base.add(v) },
                },
            })
            .collect();
        // SAFETY: table + arena outlive the call; WinHTTP copies the headers.
        let rc = unsafe {
            add_ex(
                request,
                WINHTTP_ADDREQ_FLAG_ADD,
                0,
                0,
                table.len() as u32,
                table.as_ptr(),
            )
        };
        return if rc == 0 {
            Ok(())
        } else {
            Err(map_error("WinHttpAddRequestHeadersEx", rc))
        };
    }

    let mut block = String::new();
    for (name, value) in headers {
        let (Ok(name), Ok(value)) = (std::str::from_utf8(name), std::str::from_utf8(value)) else {
            return Err(non_ascii_header());
        };
        if !value.is_ascii() {
            return Err(non_ascii_header());
        }
        block.push_str(name);
        block.push_str(": ");
        block.push_str(value);
        block.push_str("\r\n");
    }
    let block = wide(&block);
    // SAFETY: valid NUL-terminated buffer; explicit length excludes the NUL.
    let ok = unsafe {
        WinHttpAddRequestHeaders(
            request,
            block.as_ptr(),
            (block.len() - 1) as u32,
            WINHTTP_ADDREQ_FLAG_ADD,
        )
    };
    if ok == FALSE {
        Err(last_error("WinHttpAddRequestHeaders"))
    } else {
        Ok(())
    }
}

fn non_ascii_header() -> NetError {
    NetError::Unsupported("non-ASCII request header values need WinHttpAddRequestHeadersEx")
}

/// Numeric status code (error instead of a fabricated 500).
pub(super) fn query_status(request: Hinternet) -> Result<StatusCode, NetError> {
    let mut code = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: out-pointers valid for the call.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            ptr::from_mut(&mut code).cast(),
            &mut len,
            ptr::null_mut(),
        )
    };
    if ok == FALSE {
        return Err(last_error("WinHttpQueryHeaders(status)"));
    }
    u16::try_from(code)
        .ok()
        .and_then(|c| StatusCode::from_u16(c).ok())
        .ok_or_else(|| NetError::Protocol(format!("invalid HTTP status {code}")))
}

/// All response headers as raw bytes.
pub(super) fn query_headers(request: Hinternet) -> Result<HeaderMap, NetError> {
    if let Some(map) = query_headers_ex(request) {
        return Ok(map);
    }
    query_headers_raw(request)
}

fn query_headers_ex(request: Hinternet) -> Option<HeaderMap> {
    let query = ex_api().query_headers_ex?;
    let mut buf: Vec<usize> = Vec::new();
    let mut len = 0u32;
    loop {
        let mut headers: *mut WINHTTP_EXTENDED_HEADER = ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `buf` is valid (and pointer-aligned) for `len` bytes; the
        // parsed header array is placed inside it.
        let rc = unsafe {
            query(
                request,
                // Wire encoding → narrow strings with the exact bytes received.
                WINHTTP_QUERY_EX_ALL_HEADERS | WINHTTP_QUERY_FLAG_WIRE_ENCODING,
                0,
                CP_UTF8,
                ptr::null_mut(),
                ptr::null(),
                if buf.is_empty() { ptr::null_mut() } else { buf.as_mut_ptr().cast() },
                &mut len,
                &mut headers,
                &mut count,
            )
        };
        match rc {
            0 => {
                let mut map = HeaderMap::with_capacity(count as usize);
                for i in 0..count as usize {
                    // SAFETY: WinHTTP wrote `count` entries of NUL-terminated
                    // narrow strings into `buf`, which is still alive.
                    let (name, value) = unsafe {
                        let h = &*headers.add(i);
                        (
                            CStr::from_ptr(h.Anonymous1.pszName.cast()),
                            CStr::from_ptr(h.Anonymous2.pszValue.cast()),
                        )
                    };
                    try_append_header_bytes(&mut map, name.to_bytes(), value.to_bytes());
                }
                return Some(map);
            }
            ERROR_INSUFFICIENT_BUFFER if buf.len() * size_of::<usize>() < len as usize => {
                buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
            }
            // E.g. builds that export the function but lack EX_ALL_HEADERS.
            _ => return None,
        }
    }
}

fn query_headers_raw(request: Hinternet) -> Result<HeaderMap, NetError> {
    let mut len = 0u32;
    // SAFETY: size probe with a NULL buffer.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            ptr::null_mut(),
            &mut len,
            ptr::null_mut(),
        )
    };
    if len == 0 {
        return Ok(HeaderMap::new());
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    // SAFETY: `buf` is valid for `len` bytes.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            buf.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
        )
    };
    if ok == FALSE {
        return Err(last_error("WinHttpQueryHeaders"));
    }
    buf.truncate(len as usize / 2);
    let text = String::from_utf16_lossy(&buf);
    let mut map = HeaderMap::new();
    // First line is the status line.
    for line in text.split("\r\n").skip(1) {
        append_header_line(&mut map, line);
    }
    Ok(map)
}

pub(super) fn query_version(request: Hinternet) -> HttpVersion {
    let mut used = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: out-pointers valid for the call.
    let ok = unsafe {
        WinHttpQueryOption(
            request,
            WINHTTP_OPTION_HTTP_PROTOCOL_USED,
            ptr::from_mut(&mut used).cast(),
            &mut len,
        )
    };
    if ok == FALSE {
        HttpVersion::Unknown
    } else if used & WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
        HttpVersion::Http3
    } else if used & WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 {
        HttpVersion::Http2
    } else {
        HttpVersion::Http11
    }
}

/// Clone the leased `Arc` behind a callback context (strong +1).
///
/// # Safety
/// `ctx` must be a live [`lease::ArcCtx`] pointer (before `HANDLE_CLOSING`).
pub(super) unsafe fn clone_lease<T>(ctx: usize) -> std::sync::Arc<T> {
    let ptr = ctx as *const T;
    // SAFETY: caller guarantees the lease still holds one strong count.
    unsafe {
        std::sync::Arc::increment_strong_count(ptr);
        std::sync::Arc::from_raw(ptr)
    }
}
