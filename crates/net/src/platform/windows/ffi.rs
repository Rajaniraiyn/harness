//! Thin `WinHTTP` helpers: owned handles, the close gate, callback contexts,
//! option setters, URL cracking, header marshalling and error mapping.
//! The Winsock build uses `WinHTTP` only to resolve proxies, so most of
//! these serve the default build alone.

#![cfg_attr(
    feature = "winsock-transport",
    expect(
        dead_code,
        reason = "transfer helpers of the WinHTTP build; the Winsock build resolves proxies only"
    )
)]

use std::borrow::Cow;
use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use http::{HeaderMap, StatusCode, Version};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, FALSE, FARPROC, GetLastError, HANDLE,
};
use windows_sys::Win32::Networking::WinHttp as wh;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::w;

use crate::error::{NetError, TimeoutPhase};
use crate::util::{append_header_line, try_append_header_bytes};

/// Raw `HINTERNET`.
pub(super) type Hinternet = *mut c_void;

/// `WINHTTP_STATUS_CALLBACK` body type.
pub(super) type StatusCallback = unsafe extern "system" fn(Hinternet, usize, u32, *mut c_void, u32);

/// `CP_UTF8` (winnls.h) — avoids pulling the Globalization feature for one constant.
const CP_UTF8: u32 = 65001;

/// NUL-terminated UTF-16.
pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// NUL-terminated UTF-16 of an ASCII literal, at compile time.
const fn ascii_wide<const N: usize>(s: &[u8; N]) -> [u16; N] {
    let mut out = [0u16; N];
    let mut i = 0;
    while i < N {
        out[i] = s[i] as u16;
        i += 1;
    }
    out
}

/// Request verb as NUL-terminated UTF-16 (common verbs need no allocation).
pub(super) fn method_wide(method: &http::Method) -> Cow<'static, [u16]> {
    const GET: [u16; 4] = ascii_wide(b"GET\0");
    const POST: [u16; 5] = ascii_wide(b"POST\0");
    const PUT: [u16; 4] = ascii_wide(b"PUT\0");
    const DELETE: [u16; 7] = ascii_wide(b"DELETE\0");
    const HEAD: [u16; 5] = ascii_wide(b"HEAD\0");
    const PATCH: [u16; 6] = ascii_wide(b"PATCH\0");
    const OPTIONS: [u16; 8] = ascii_wide(b"OPTIONS\0");
    Cow::Borrowed(match method.as_str() {
        "GET" => &GET,
        "POST" => &POST,
        "PUT" => &PUT,
        "DELETE" => &DELETE,
        "HEAD" => &HEAD,
        "PATCH" => &PATCH,
        "OPTIONS" => &OPTIONS,
        other => return Cow::Owned(wide(other)),
    })
}

/// `WinHTTP`'s own error range (`winhttp.h`: `WINHTTP_ERROR_BASE` … `WINHTTP_ERROR_LAST`).
const WINHTTP_ERRORS: std::ops::RangeInclusive<u32> = 12_000..=12_200;

/// Win32 / `WinHTTP` error code → [`NetError`]. `api` names the failing call;
/// `phase` is the timeout phase that call belongs to.
pub(super) fn map_error(api: &'static str, code: u32) -> NetError {
    use wh::{
        ERROR_WINHTTP_CANNOT_CONNECT, ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW,
        ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED, ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY,
        ERROR_WINHTTP_CONNECTION_ERROR, ERROR_WINHTTP_HEADER_COUNT_EXCEEDED,
        ERROR_WINHTTP_HEADER_SIZE_OVERFLOW, ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
        ERROR_WINHTTP_INVALID_URL, ERROR_WINHTTP_NAME_NOT_RESOLVED,
        ERROR_WINHTTP_OPERATION_CANCELLED, ERROR_WINHTTP_REDIRECT_FAILED,
        ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW, ERROR_WINHTTP_SECURE_CERT_CN_INVALID,
        ERROR_WINHTTP_SECURE_CERT_DATE_INVALID, ERROR_WINHTTP_SECURE_CERT_REV_FAILED,
        ERROR_WINHTTP_SECURE_CERT_REVOKED, ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE,
        ERROR_WINHTTP_SECURE_CHANNEL_ERROR, ERROR_WINHTTP_SECURE_FAILURE,
        ERROR_WINHTTP_SECURE_FAILURE_PROXY, ERROR_WINHTTP_SECURE_INVALID_CA,
        ERROR_WINHTTP_SECURE_INVALID_CERT, ERROR_WINHTTP_TIMEOUT,
        ERROR_WINHTTP_UNRECOGNIZED_SCHEME,
    };
    match code {
        ERROR_WINHTTP_TIMEOUT => NetError::timeout(timeout_phase(api)),
        ERROR_WINHTTP_OPERATION_CANCELLED => NetError::Cancelled,
        ERROR_WINHTTP_NAME_NOT_RESOLVED => NetError::Dns(format!("{api}: host name not resolved")),
        ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_CONNECTION_ERROR => {
            NetError::Connect(format!("{api}: connection failed (WinHTTP {code})"))
        }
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
        // Raised when the automatic redirect limit is exhausted (or a redirect
        // would change scheme against the policy).
        ERROR_WINHTTP_REDIRECT_FAILED => NetError::TooManyRedirects,
        ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        | ERROR_WINHTTP_HEADER_SIZE_OVERFLOW
        | ERROR_WINHTTP_HEADER_COUNT_EXCEEDED
        | ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW
        | ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW => {
            NetError::Protocol(format!("{api}: bad server response (WinHTTP {code})"))
        }
        c if WINHTTP_ERRORS.contains(&c) => NetError::backend("WinHTTP", i64::from(c), api),
        _ => NetError::os(code as i32, api),
    }
}

/// Native timeouts are only armed for connect (resolve / connect / TLS, all
/// inside `WinHttpSendRequest`) and idle (every later wait). A send timeout
/// on an established connection (stalled upload) is re-mapped to
/// [`TimeoutPhase::Idle`] by the caller, which can ask [`connected`].
fn timeout_phase(api: &str) -> TimeoutPhase {
    if api == "WinHttpSendRequest" {
        TimeoutPhase::Connect
    } else {
        TimeoutPhase::Idle
    }
}

/// `GetLastError()` of the call that just failed — only valid on the calling
/// thread right after a synchronous `WinHTTP` API failure.
pub(super) fn last_error(api: &'static str) -> NetError {
    map_error(api, last_code())
}

#[inline]
fn last_code() -> u32 {
    // SAFETY: plain thread-local read.
    unsafe { GetLastError() }
}

/// `Ok` for a successful (or pending) async call, else the Win32 code.
#[inline]
pub(super) fn pending(ok: i32) -> Result<(), u32> {
    use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
    match ok {
        FALSE => match last_code() {
            ERROR_IO_PENDING => Ok(()),
            code => Err(code),
        },
        _ => Ok(()),
    }
}

/// Async API that failed, from `WINHTTP_ASYNC_RESULT::dwResult`.
pub(super) fn api_name(id: usize) -> &'static str {
    match id as u32 {
        wh::API_RECEIVE_RESPONSE => "WinHttpReceiveResponse",
        wh::API_QUERY_DATA_AVAILABLE => "WinHttpQueryDataAvailable",
        wh::API_READ_DATA => "WinHttpReadData",
        wh::API_WRITE_DATA => "WinHttpWriteData",
        wh::API_SEND_REQUEST => "WinHttpSendRequest",
        _ => "WinHTTP request",
    }
}

/// `REQUEST_ERROR` payload (`WINHTTP_ASYNC_RESULT`) → [`NetError`].
///
/// # Safety
/// `info` is null or the `WINHTTP_ASYNC_RESULT` `WinHTTP` passed with the status.
#[cfg(not(feature = "winsock-transport"))]
pub(super) unsafe fn async_error(info: *const c_void) -> NetError {
    // SAFETY: caller contract.
    match unsafe { async_result(info) } {
        Some((api, code)) => map_error(api_name(api as usize), code),
        None => NetError::backend("WinHTTP", 0, "request error"),
    }
}

/// `REQUEST_ERROR` payload as `(API_* id, Win32 code)`.
///
/// # Safety
/// `info` is null or the `WINHTTP_ASYNC_RESULT` `WinHTTP` passed with the status.
pub(super) unsafe fn async_result(info: *const c_void) -> Option<(u32, u32)> {
    if info.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let r = unsafe { info.cast::<wh::WINHTTP_ASYNC_RESULT>().read_unaligned() };
    Some((r.dwResult as u32, r.dwError))
}

/// `REDIRECT` payload (the next URL, `len` UTF-16 units) as an [`http::Uri`].
///
/// # Safety
/// `info` is null or points at `len` UTF-16 units.
pub(super) unsafe fn redirect_target(info: *const u16, len: u32) -> Option<http::Uri> {
    if info.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let url = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(info, len as usize) });
    url.trim_end_matches('\0').parse().ok()
}

/// A request's connection is up: with its TLS session (see
/// [`security_flags`]), a send timeout now is a stalled upload, not a
/// connect timeout. Queried only on that error path.
pub(super) fn connected(request: Hinternet) -> bool {
    let mut info = wh::WINHTTP_CONNECTION_INFO {
        cbSize: size_of::<wh::WINHTTP_CONNECTION_INFO>() as u32,
        ..Default::default()
    };
    let mut len = info.cbSize;
    // SAFETY: out-pointers valid for the call.
    let ok = unsafe {
        wh::WinHttpQueryOption(
            request,
            wh::WINHTTP_OPTION_CONNECTION_INFO,
            (&raw mut info).cast(),
            &raw mut len,
        )
    };
    ok != FALSE
}

/// `WINHTTP_OPTION_SECURITY_FLAGS` (0 when unavailable).
pub(super) fn security_flags(request: Hinternet) -> u32 {
    let mut flags = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: valid request handle; out-pointers valid for the call.
    let ok = unsafe {
        wh::WinHttpQueryOption(
            request,
            wh::WINHTTP_OPTION_SECURITY_FLAGS,
            (&raw mut flags).cast(),
            &raw mut len,
        )
    };
    if ok == FALSE { 0 } else { flags }
}

/// `SECURE_FAILURE` payload (a DWORD of flags) → TLS error.
///
/// # Safety
/// `info` is null or points at the flags `WinHTTP` passed with the status.
pub(super) unsafe fn secure_failure(info: *const c_void) -> NetError {
    let flags = if info.is_null() {
        0
    } else {
        // SAFETY: caller contract.
        unsafe { info.cast::<u32>().read_unaligned() }
    };
    secure_failure_flags(flags)
}

fn secure_failure_flags(flags: u32) -> NetError {
    use wh::{
        WINHTTP_CALLBACK_STATUS_FLAG_CERT_CN_INVALID,
        WINHTTP_CALLBACK_STATUS_FLAG_CERT_DATE_INVALID,
        WINHTTP_CALLBACK_STATUS_FLAG_CERT_REV_FAILED, WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED,
        WINHTTP_CALLBACK_STATUS_FLAG_CERT_WRONG_USAGE, WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA,
        WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CERT,
        WINHTTP_CALLBACK_STATUS_FLAG_SECURITY_CHANNEL_ERROR,
    };
    const REASONS: [(u32, &str); 8] = [
        (
            WINHTTP_CALLBACK_STATUS_FLAG_CERT_REV_FAILED,
            "revocation check failed",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CERT,
            "invalid certificate",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED,
            "certificate revoked",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA,
            "untrusted certificate authority",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_CERT_CN_INVALID,
            "certificate name mismatch",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_CERT_DATE_INVALID,
            "certificate expired or not yet valid",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_CERT_WRONG_USAGE,
            "certificate not valid for server auth",
        ),
        (
            WINHTTP_CALLBACK_STATUS_FLAG_SECURITY_CHANNEL_ERROR,
            "secure channel error",
        ),
    ];
    let mut msg = String::new();
    for (_, why) in REASONS.iter().filter(|(bit, _)| flags & bit != 0) {
        if !msg.is_empty() {
            msg.push_str(", ");
        }
        msg.push_str(why);
    }
    if msg.is_empty() {
        msg = format!("secure failure (flags {flags:#x})");
    }
    NetError::Tls(msg)
}

/// Owned `HINTERNET`, closed on drop.
#[derive(Debug)]
pub(super) struct Handle(Hinternet);

// SAFETY: WinHTTP handles may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: see above — all WinHTTP entry points are thread-safe.
unsafe impl Sync for Handle {}

impl Handle {
    /// Wrap the result of a `WinHTTP` open call (`NULL` → last error).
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

    /// Give up ownership (the caller closes it, e.g. through a [`Gate`]).
    #[inline]
    pub(super) fn into_raw(self) -> Hinternet {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: exclusive owner of a live handle.
        unsafe { wh::WinHttpCloseHandle(self.0) };
    }
}

/// [`Gate`] state bit: close requested; the low bits count calls in flight.
const CLOSING: u32 = 1 << 31;

/// A handle that is closed exactly once and never while one of our own API
/// calls on it is still executing — so a call from a non-callback thread can
/// never hit a freed (or recycled) handle value. Lock-free: one atomic word.
///
/// Callers of [`Gate::call`] / [`Gate::close`] must keep the owning context
/// alive (hold an `Arc`): closing may deliver `HANDLE_CLOSING` — and reclaim
/// the context — synchronously or on another thread.
#[derive(Debug)]
pub(super) struct Gate {
    handle: Hinternet,
    state: AtomicU32,
}

// SAFETY: the raw handle is only used through WinHTTP's thread-safe API.
unsafe impl Send for Gate {}
// SAFETY: see above.
unsafe impl Sync for Gate {}

impl Gate {
    /// Take ownership of an open handle (closed only via [`Gate::close`]).
    pub(super) fn new(handle: Handle) -> Self {
        Self {
            handle: handle.into_raw(),
            state: AtomicU32::new(0),
        }
    }

    #[inline]
    pub(super) fn raw(&self) -> Hinternet {
        self.handle
    }

    /// Run `f(handle)` unless closing has started. `f` must capture
    /// `GetLastError` itself.
    pub(super) fn call<R>(&self, f: impl FnOnce(Hinternet) -> R) -> Option<R> {
        let mut s = self.state.load(Ordering::Relaxed);
        loop {
            if s & CLOSING != 0 {
                return None;
            }
            match self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(now) => s = now,
            }
        }
        let out = f(self.handle);
        // Last caller out after a close request performs the close.
        if self.state.fetch_sub(1, Ordering::AcqRel) == CLOSING | 1 {
            self.close_now();
        }
        Some(out)
    }

    /// Start receiving the response unless the request is closing.
    pub(super) fn receive_response(&self) -> Result<(), NetError> {
        self.call(|h| {
            // SAFETY: the gate keeps the request open for the call.
            pending(unsafe { wh::WinHttpReceiveResponse(h, ptr::null_mut()) })
        })
        .unwrap_or(Ok(()))
        .map_err(|code| map_error("WinHttpReceiveResponse", code))
    }

    /// Close the handle once (deferred while a [`call`](Self::call) runs).
    pub(super) fn close(&self) {
        // `0` = open with no call in flight: nobody else can close it now.
        if self.state.fetch_or(CLOSING, Ordering::AcqRel) == 0 {
            self.close_now();
        }
    }

    fn close_now(&self) {
        // SAFETY: the state word admits exactly one closer.
        unsafe { wh::WinHttpCloseHandle(self.handle) };
    }
}

/// Lend one strong count of `ctx` to `WinHTTP` as a handle context value.
pub(super) fn lend<T>(ctx: &Arc<T>) -> usize {
    Arc::into_raw(Arc::clone(ctx)) as usize
}

/// Install a context after setting its callback. The callback reclaims the
/// strong count on `HANDLE_CLOSING`.
pub(super) fn set_context<T>(h: Hinternet, ctx: &Arc<T>) -> Result<usize, NetError> {
    let lent = lend(ctx);
    if let Err(code) = set_option(h, wh::WINHTTP_OPTION_CONTEXT_VALUE, &lent) {
        // SAFETY: the option failed, so WinHTTP never took the count.
        drop(unsafe { reclaim::<T>(lent) });
        return Err(map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }
    Ok(lent)
}

/// Take back a count lent by [`lend`].
///
/// # Safety
/// `ctx` came from [`lend`] for `T` and is reclaimed exactly once (the
/// handle's `HANDLE_CLOSING`, or before `WinHTTP` ever saw it).
pub(super) unsafe fn reclaim<T>(ctx: usize) -> Arc<T> {
    // SAFETY: caller contract — one strong count is owned by `ctx`.
    unsafe { Arc::from_raw(ctx as *const T) }
}

/// A new strong reference to a lent context (the lend stays in place), so a
/// close issued while handling a callback cannot free the context under us.
///
/// # Safety
/// `ctx` is a live [`lend`] for `T` (before its `HANDLE_CLOSING`).
pub(super) unsafe fn borrow<T>(ctx: usize) -> Arc<T> {
    let ptr = ctx as *const T;
    // SAFETY: the lend holds a strong count, so the allocation is live.
    unsafe { Arc::increment_strong_count(ptr) };
    // SAFETY: the count taken just above is now owned by this `Arc`.
    unsafe { Arc::from_raw(ptr) }
}

/// `WinHttpSetOption` with a plain value. `Err` carries the Win32 code.
pub(super) fn set_option<T: Copy>(h: Hinternet, option: u32, value: &T) -> Result<(), u32> {
    // SAFETY: `value` is valid for `size_of::<T>()` bytes for the call.
    let ok = unsafe {
        wh::WinHttpSetOption(
            h,
            option,
            ptr::from_ref(value).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == FALSE {
        Err(last_code())
    } else {
        Ok(())
    }
}

/// [`set_option`] that must succeed.
pub(super) fn require(h: Hinternet, option: u32, value: u32) -> Result<(), NetError> {
    set_option(h, option, &value).map_err(|c| map_error("WinHttpSetOption", c))
}

/// Best-effort tuning knob: unsupported on older builds
/// (`ERROR_WINHTTP_INVALID_OPTION`) or wrong handle type is fine.
#[inline]
pub(super) fn tune(h: Hinternet, option: u32, value: u32) {
    let _ = set_option(h, option, &value);
}

/// Install `cb` on `h` (before any context value is set).
pub(super) fn set_callback(h: Hinternet, cb: StatusCallback, flags: u32) -> Result<(), NetError> {
    // SAFETY: valid handle; `cb` is a 'static extern fn.
    let prev = unsafe { wh::WinHttpSetStatusCallback(h, Some(cb), flags, 0) };
    // WINHTTP_INVALID_STATUS_CALLBACK is ((WINHTTP_STATUS_CALLBACK)(-1L)).
    if prev.map_or(0, |f| f as usize) == usize::MAX {
        Err(last_error("WinHttpSetStatusCallback"))
    } else {
        Ok(())
    }
}

/// Millisecond timeout; `None` → `0`, `WinHTTP`'s "infinite".
fn timeout_ms(t: Option<Duration>) -> i32 {
    // A zero duration would read as infinite: clamp it to 1 ms.
    t.map_or(0, |t| t.as_millis().clamp(1, i32::MAX as u128) as i32)
}

/// Native per-phase timeouts. `connect` bounds resolve and connect; TLS rides on the send / receive timeouts, so
/// `idle` also bounds the handshake, every send (a stalled upload) and the
/// whole response head (`RECEIVE_RESPONSE_TIMEOUT`), then each body read.
/// `idle: None` disables `WinHTTP`'s default 30 s receive timeout, so quiet
/// streams (SSE) live on.
pub(super) fn set_timeouts(
    h: Hinternet,
    connect: Duration,
    idle: Option<Duration>,
) -> Result<(), NetError> {
    let connect = timeout_ms(Some(connect));
    let idle = timeout_ms(idle);
    // SAFETY: valid request handle.
    if unsafe { wh::WinHttpSetTimeouts(h, connect, connect, idle, idle) } == FALSE {
        return Err(last_error("WinHttpSetTimeouts"));
    }
    // Absent before Windows 10 1903: the receive timeout covers it there.
    tune(h, wh::WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, idle as u32);
    Ok(())
}

/// Remove the headers `names` from a request (`REPLACE` with no value
/// deletes one; an absent one is fine).
///
/// # Errors
/// Any other failure: the header may still be sent.
#[cfg(not(feature = "winsock-transport"))]
pub(super) fn remove_headers<'a>(
    request: Hinternet,
    names: impl Iterator<Item = &'a http::HeaderName>,
) -> Result<(), NetError> {
    let mut wide = Vec::new();
    for name in names {
        wide.clear();
        wide.extend(name.as_str().bytes().map(u16::from));
        wide.extend([u16::from(b':'), 0]);
        // SAFETY: NUL-terminated name.
        let ok = unsafe {
            wh::WinHttpAddRequestHeaders(
                request,
                wide.as_ptr(),
                u32::MAX,
                wh::WINHTTP_ADDREQ_FLAG_REPLACE,
            )
        };
        if ok == FALSE && last_code() != wh::ERROR_WINHTTP_HEADER_NOT_FOUND {
            return Err(last_error("WinHttpAddRequestHeaders"));
        }
    }
    Ok(())
}

// —— Newer-build entry points, resolved at runtime ——
//
// `WinHttpQueryHeadersEx` / `WinHttpAddRequestHeadersEx` / `WinHttpReadDataEx`
// only exist on newer winhttp.dll builds (Server 2022 / Windows 11 era). Importing them statically
// would stop the binary from loading on Windows 10, so resolve them once and
// fall back to the classic wide-string APIs.

type QueryHeadersExFn = unsafe extern "system" fn(
    *const c_void,
    u32,
    u64,
    u32,
    *mut u32,
    *const wh::WINHTTP_HEADER_NAME,
    *mut c_void,
    *mut u32,
    *mut *mut wh::WINHTTP_EXTENDED_HEADER,
    *mut u32,
) -> u32;

type AddRequestHeadersExFn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u64,
    u64,
    u32,
    *const wh::WINHTTP_EXTENDED_HEADER,
) -> u32;

type ReadDataExFn = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *mut u32,
    u64,
    u32,
    *const c_void,
) -> u32;

struct ExApi {
    query_headers: Option<QueryHeadersExFn>,
    add_request_headers: Option<AddRequestHeadersExFn>,
    read_data: Option<ReadDataExFn>,
}

fn ex_api() -> &'static ExApi {
    static API: OnceLock<ExApi> = OnceLock::new();
    API.get_or_init(|| {
        // By name from System32, not `GetModuleHandle`: winhttp.dll is
        // delay-loaded (`/DELAYLOAD`), so it is mapped only once some WinHTTP
        // call has run, and a lookup before that would cache "absent" for
        // the process. The reference taken is never released (the module
        // stays loaded anyway).
        // SAFETY: System32 DLL by name.
        let module = unsafe {
            LoadLibraryExW(
                w!("winhttp.dll"),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        let resolve = |name: &CStr| -> FARPROC {
            if module.is_null() {
                None
            } else {
                // SAFETY: valid module + NUL-terminated ASCII name.
                unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            }
        };
        let (q, a, r) = (
            resolve(c"WinHttpQueryHeadersEx"),
            resolve(c"WinHttpAddRequestHeadersEx"),
            resolve(c"WinHttpReadDataEx"),
        );
        ExApi {
            // SAFETY: the export has exactly this documented signature (winhttp.h).
            query_headers: unsafe { std::mem::transmute::<FARPROC, Option<QueryHeadersExFn>>(q) },
            // SAFETY: as above.
            add_request_headers: unsafe {
                std::mem::transmute::<FARPROC, Option<AddRequestHeadersExFn>>(a)
            },
            // SAFETY: as above.
            read_data: unsafe { std::mem::transmute::<FARPROC, Option<ReadDataExFn>>(r) },
        }
    })
}

/// Whether [`read_data`] completes with the bytes that have arrived
/// (`WinHttpReadDataEx` without `WINHTTP_READ_DATA_EX_FLAG_FILL_BUFFER`) rather
/// than waiting to fill its buffer (`WinHttpReadData`, before Server 2022).
pub(super) fn reads_partial() -> bool {
    ex_api().read_data.is_some()
}

/// Start an async read of up to `len` body bytes into `dst`; completes with
/// `READ_COMPLETE` (see [`reads_partial`] for when). `Err` carries the Win32 code.
///
/// # Safety
/// `h` is a live request handle with headers received, and `dst` has `len`
/// writable bytes that stay valid until `READ_COMPLETE` or `HANDLE_CLOSING`.
pub(super) unsafe fn read_data(h: Hinternet, dst: *mut u8, len: u32) -> Result<(), u32> {
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_SUCCESS};
    match ex_api().read_data {
        // SAFETY: the caller's contract; no flags, no properties.
        Some(read) => match unsafe { read(h, dst.cast(), len, ptr::null_mut(), 0, 0, ptr::null()) }
        {
            ERROR_SUCCESS | ERROR_IO_PENDING => Ok(()),
            code => Err(code),
        },
        // SAFETY: the caller's contract; the count arrives with READ_COMPLETE.
        None => pending(unsafe { wh::WinHttpReadData(h, dst.cast(), len, ptr::null_mut()) }),
    }
}

/// `NL_NETWORK_CONNECTIVITY_HINT` (netioapi.h).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ConnectivityHint {
    /// `NL_NETWORK_CONNECTIVITY_LEVEL_HINT` (unused).
    pub level: i32,
    /// `NL_NETWORK_CONNECTIVITY_COST_HINT`: 0 unknown, 1 unrestricted, 2 fixed, 3 variable.
    pub cost: i32,
    pub approaching_data_limit: u8,
    pub over_data_limit: u8,
    pub roaming: u8,
}

type ConnectivityHintFn = unsafe extern "system" fn(*mut ConnectivityHint) -> u32;

/// An `iphlpapi.dll` export, loaded on first use: the DLL is no load-time
/// import, and builds without the export still load.
fn iphlpapi(name: &CStr) -> FARPROC {
    system_export(w!("iphlpapi.dll"), name)
}

/// An export of the System32 DLL `dll` (loaded on first use, kept loaded).
fn system_export(dll: windows_sys::core::PCWSTR, name: &CStr) -> FARPROC {
    // SAFETY: System32 DLL by name; the module stays loaded for the process.
    let module = unsafe { LoadLibraryExW(dll, ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return None;
    }
    // SAFETY: valid module + NUL-terminated ASCII name.
    unsafe { GetProcAddress(module, name.as_ptr().cast()) }
}

/// `GetNetworkConnectivityHint` (Windows 10 2004+): the OS's cached view of
/// the preferred interface, ~1 µs and no I/O. `None` when unavailable.
pub(super) fn connectivity_hint() -> Option<ConnectivityHint> {
    static API: OnceLock<Option<ConnectivityHintFn>> = OnceLock::new();
    let f = (*API.get_or_init(|| {
        let p = iphlpapi(c"GetNetworkConnectivityHint");
        // SAFETY: the export has exactly this documented signature (netioapi.h).
        unsafe { std::mem::transmute::<FARPROC, Option<ConnectivityHintFn>>(p) }
    }))?;
    let mut hint = ConnectivityHint::default();
    // SAFETY: valid out-pointer to the documented struct layout.
    (unsafe { f(&raw mut hint) } == 0).then_some(hint)
}

/// `MIB_NOTIFICATION_TYPE` (netioapi.h): an address appeared / went away
/// (the others: a parameter of an existing one changed, the initial call).
pub(super) const MIB_ADD_INSTANCE: i32 = 1;
pub(super) const MIB_DELETE_INSTANCE: i32 = 2;

/// `PUNICAST_IPADDRESS_CHANGE_CALLBACK`: context, row (not read here),
/// `MIB_NOTIFICATION_TYPE`.
pub(super) type AddressChangeFn = unsafe extern "system" fn(*const c_void, *const c_void, i32);
type NotifyAddressChangeFn = unsafe extern "system" fn(
    family: u16,
    callback: AddressChangeFn,
    context: *const c_void,
    initial: u8,
    handle: *mut HANDLE,
) -> u32;

/// Have the OS call `callback` whenever this machine's unicast IP addresses
/// change (`NotifyUnicastIpAddressChange`, both families), for the rest of
/// the process: the registration is never cancelled. It runs on an OS
/// thread and only on a change, so a stable network costs no wakeup.
pub(super) fn notify_address_change(callback: AddressChangeFn) {
    let p = iphlpapi(c"NotifyUnicastIpAddressChange");
    // SAFETY: the export has exactly this documented signature (netioapi.h).
    let notify = unsafe { std::mem::transmute::<FARPROC, Option<NotifyAddressChangeFn>>(p) };
    let Some(notify) = notify else {
        return;
    };
    let mut handle: HANDLE = ptr::null_mut();
    // SAFETY: `AF_UNSPEC`, a callback of the documented type that needs no
    // context, no initial call, and a valid out-pointer for the handle
    // (the OS keeps the registration; it is meant to outlive every client).
    let _ = unsafe { notify(0, callback, ptr::null(), 0, &raw mut handle) };
}

/// `PBT_APMRESUMEAUTOMATIC` (winuser.h): the system resumed from sleep or
/// hibernation (sent on every resume, user present or not).
pub(super) const PBT_APMRESUMEAUTOMATIC: u32 = 0x12;

/// `PDEVICE_NOTIFY_CALLBACK_ROUTINE`: context, `PBT_*` event, setting.
pub(super) type PowerEventFn = unsafe extern "system" fn(*const c_void, u32, *const c_void) -> u32;

/// `DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS` (powrprof.h).
#[repr(C)]
struct PowerSubscription {
    callback: PowerEventFn,
    /// `PVOID Context`; unused (0).
    context: usize,
}

type RegisterPowerFn =
    unsafe extern "system" fn(flags: u32, recipient: *const c_void, handle: *mut HANDLE) -> u32;

/// Have the OS call `callback` on every suspend / resume event
/// (`PowerRegisterSuspendResumeNotification`, Windows 8+; `powrprof.dll`
/// is loaded only here), for the rest of the process. No window and no
/// thread of ours: the callback runs on an OS thread, only on power events.
pub(super) fn notify_power_event(callback: PowerEventFn) {
    /// `DEVICE_NOTIFY_CALLBACK`: `recipient` is a subscription, not a window.
    const DEVICE_NOTIFY_CALLBACK: u32 = 2;
    static SUBSCRIPTION: OnceLock<PowerSubscription> = OnceLock::new();
    let p = system_export(
        w!("powrprof.dll"),
        c"PowerRegisterSuspendResumeNotification",
    );
    // SAFETY: the export has exactly this documented signature (powerbase.h).
    let register = unsafe { std::mem::transmute::<FARPROC, Option<RegisterPowerFn>>(p) };
    let Some(register) = register else {
        return;
    };
    let sub = SUBSCRIPTION.get_or_init(|| PowerSubscription {
        callback,
        context: 0,
    });
    let mut handle: HANDLE = ptr::null_mut();
    // SAFETY: a 'static subscription of the documented layout and a valid
    // out-pointer; the registration is meant to outlive every client.
    let _ = unsafe {
        register(
            DEVICE_NOTIFY_CALLBACK,
            (&raw const *sub).cast(),
            &raw mut handle,
        )
    };
}

/// Add request headers as raw bytes (`WinHttpAddRequestHeadersEx`), or as
/// UTF-16 on older builds (ASCII values only — anything else is rejected
/// rather than silently dropped).
pub(super) fn add_request_headers(request: Hinternet, headers: &HeaderMap) -> Result<(), NetError> {
    if headers.is_empty() {
        return Ok(());
    }
    let Some(add_ex) = ex_api().add_request_headers else {
        return add_request_headers_wide(request, headers);
    };
    // One arena of NUL-terminated names / values, then a pointer table into it
    // (built after the arena is final, so its pointers stay valid).
    let mut arena = Vec::with_capacity(
        headers
            .iter()
            .map(|(n, v)| n.as_str().len() + v.len() + 2)
            .sum(),
    );
    for (name, value) in headers {
        arena.extend_from_slice(name.as_str().as_bytes());
        arena.push(0);
        arena.extend_from_slice(value.as_bytes());
        arena.push(0);
    }
    let mut at = arena.as_ptr();
    let table: Vec<wh::WINHTTP_EXTENDED_HEADER> = headers
        .iter()
        .map(|(name, value)| {
            let n = at;
            // SAFETY: walks the arena in the order it was written; stays in bounds.
            let v = unsafe { n.add(name.as_str().len() + 1) };
            // SAFETY: as above (one past the value's NUL at most = arena end).
            at = unsafe { v.add(value.len() + 1) };
            wh::WINHTTP_EXTENDED_HEADER {
                Anonymous1: wh::WINHTTP_EXTENDED_HEADER_0 { pszName: n },
                Anonymous2: wh::WINHTTP_EXTENDED_HEADER_1 { pszValue: v },
            }
        })
        .collect();
    // SAFETY: table + arena outlive the call; WinHTTP copies the headers.
    let rc = unsafe {
        add_ex(
            request,
            wh::WINHTTP_ADDREQ_FLAG_ADD,
            0,
            0,
            table.len() as u32,
            table.as_ptr(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(map_error("WinHttpAddRequestHeadersEx", rc))
    }
}

fn add_request_headers_wide(request: Hinternet, headers: &HeaderMap) -> Result<(), NetError> {
    let mut block: Vec<u16> = Vec::new();
    for (name, value) in headers {
        let value = value.to_str().map_err(|_| {
            NetError::Unsupported("non-ASCII request header values need WinHttpAddRequestHeadersEx")
        })?;
        for part in [name.as_str(), ": ", value, "\r\n"] {
            block.extend(part.encode_utf16());
        }
    }
    // SAFETY: valid buffer with an explicit length.
    let ok = unsafe {
        wh::WinHttpAddRequestHeaders(
            request,
            block.as_ptr(),
            block.len() as u32,
            wh::WINHTTP_ADDREQ_FLAG_ADD,
        )
    };
    if ok == FALSE {
        Err(last_error("WinHttpAddRequestHeaders"))
    } else {
        Ok(())
    }
}

/// Numeric status code (error instead of a fabricated 500).
pub(super) fn query_status(request: Hinternet) -> Result<StatusCode, NetError> {
    let mut code = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: out-pointers valid for the call.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            request,
            wh::WINHTTP_QUERY_STATUS_CODE | wh::WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&raw mut code).cast(),
            &raw mut len,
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
    match query_headers_ex(request) {
        Some(map) => map,
        None => query_headers_raw(request),
    }
}

/// Scratch for `WinHttpQueryHeadersEx`: covers typical responses in one call.
const HEADER_SCRATCH_WORDS: usize = 4096 / size_of::<usize>();

/// `None` = the extended query is unavailable: use the classic one.
fn query_headers_ex(request: Hinternet) -> Option<Result<HeaderMap, NetError>> {
    let query = ex_api().query_headers?;
    let mut stack = [MaybeUninit::<usize>::uninit(); HEADER_SCRATCH_WORDS];
    let mut heap: Vec<MaybeUninit<usize>> = Vec::new();
    let mut len = size_of_val(&stack) as u32;
    loop {
        let buf = if heap.is_empty() {
            &mut stack[..]
        } else {
            &mut heap[..]
        };
        let mut headers: *mut wh::WINHTTP_EXTENDED_HEADER = ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: `buf` is valid (and pointer-aligned) for `len` bytes; the
        // parsed header array and its strings are placed inside it.
        let rc = unsafe {
            query(
                request,
                // Wire encoding → narrow strings with the exact bytes received.
                wh::WINHTTP_QUERY_EX_ALL_HEADERS | wh::WINHTTP_QUERY_FLAG_WIRE_ENCODING,
                0,
                CP_UTF8,
                ptr::null_mut(),
                ptr::null(),
                buf.as_mut_ptr().cast(),
                &raw mut len,
                &raw mut headers,
                &raw mut count,
            )
        };
        match rc {
            0 => {
                // Capacity from the native count, within the field cap
                // (`with_capacity` panics past `http`'s own limit).
                let cap = (count as usize).min(crate::util::MAX_HEAD_FIELDS);
                let Ok(mut map) = HeaderMap::try_with_capacity(cap) else {
                    return Some(Err(crate::util::head_too_large()));
                };
                if count == 0 {
                    return Some(Ok(map));
                }
                // SAFETY: WinHTTP wrote `count` entries into `buf` (alive here).
                let entries = unsafe { std::slice::from_raw_parts(headers, count as usize) };
                for h in entries {
                    // SAFETY: narrow strings were requested, so the union holds `PCSTR`s.
                    let name = unsafe { h.Anonymous1.pszName };
                    // SAFETY: as above.
                    let value = unsafe { h.Anonymous2.pszValue };
                    // SAFETY: NUL-terminated strings inside `buf`.
                    let name = unsafe { CStr::from_ptr(name.cast()) };
                    // SAFETY: as above.
                    let value = unsafe { CStr::from_ptr(value.cast()) };
                    if let Err(e) =
                        try_append_header_bytes(&mut map, name.to_bytes(), value.to_bytes())
                    {
                        return Some(Err(e));
                    }
                }
                return Some(Ok(map));
            }
            ERROR_INSUFFICIENT_BUFFER if heap.len() * size_of::<usize>() < len as usize => {
                heap = vec![MaybeUninit::uninit(); (len as usize).div_ceil(size_of::<usize>())];
            }
            // E.g. builds that export the function but lack EX_ALL_HEADERS;
            // a real failure of the request surfaces from the classic query.
            _ => return None,
        }
    }
}

fn query_headers_raw(request: Hinternet) -> Result<HeaderMap, NetError> {
    let mut len = 0u32;
    // SAFETY: size probe with a NULL buffer.
    let probe = unsafe {
        wh::WinHttpQueryHeaders(
            request,
            wh::WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            ptr::null_mut(),
            &raw mut len,
            ptr::null_mut(),
        )
    };
    // The probe fails with the size it needs; any other failure is the
    // request's error, never an empty head.
    if probe == FALSE {
        let code = last_code();
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(map_error("WinHttpQueryHeaders", code));
        }
    }
    if len == 0 {
        return Ok(HeaderMap::new());
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    // SAFETY: `buf` is valid for `len` bytes.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            request,
            wh::WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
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
        append_header_line(&mut map, line.as_bytes())?;
    }
    Ok(map)
}

/// Protocol `WinHTTP` actually used for this request (HTTP/1.x from the
/// status line).
pub(super) fn query_version(request: Hinternet) -> Option<Version> {
    let used = protocol_used(request)?;
    Some(if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
        Version::HTTP_3
    } else if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 {
        Version::HTTP_2
    } else {
        return Some(http1_version(request));
    })
}

/// `WINHTTP_OPTION_HTTP_PROTOCOL_USED` (`WINHTTP_PROTOCOL_FLAG_*`, 0 =
/// HTTP/1.x): known once the request has a connection, before the response.
pub(super) fn protocol_used(request: Hinternet) -> Option<u32> {
    let mut used = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: out-pointers valid for the call.
    let ok = unsafe {
        wh::WinHttpQueryOption(
            request,
            wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED,
            (&raw mut used).cast(),
            &raw mut len,
        )
    };
    (ok != FALSE).then_some(used)
}

/// `HTTP/1.0` or `HTTP/1.1` from `WINHTTP_QUERY_VERSION` (stack buffer).
fn http1_version(request: Hinternet) -> Version {
    let mut buf = [0u16; 16];
    let mut len = size_of_val(&buf) as u32;
    // SAFETY: `buf` is valid for `len` bytes.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            request,
            wh::WINHTTP_QUERY_VERSION,
            ptr::null(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
        )
    };
    let v = &buf[..(len as usize / 2).min(buf.len())];
    if ok != FALSE && v == ascii_wide(b"HTTP/1.0") {
        Version::HTTP_10
    } else {
        Version::HTTP_11
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_wide_static_and_owned() {
        let s = |m: &http::Method| String::from_utf16_lossy(&method_wide(m)).into_bytes();
        assert_eq!(s(&http::Method::GET), b"GET\0");
        assert!(matches!(method_wide(&http::Method::POST), Cow::Borrowed(_)));
        let custom = http::Method::from_bytes(b"PROPFIND").expect("valid");
        assert!(matches!(method_wide(&custom), Cow::Owned(_)));
        assert_eq!(s(&custom), b"PROPFIND\0");
    }

    #[test]
    fn error_mapping() {
        use wh::*;
        assert_eq!(
            map_error("WinHttpSendRequest", ERROR_WINHTTP_TIMEOUT),
            NetError::timeout(TimeoutPhase::Connect)
        );
        assert_eq!(
            map_error("WinHttpReadData", ERROR_WINHTTP_TIMEOUT),
            NetError::timeout(TimeoutPhase::Idle)
        );
        assert_eq!(
            map_error("x", ERROR_WINHTTP_OPERATION_CANCELLED),
            NetError::Cancelled
        );
        assert_eq!(
            map_error("x", ERROR_WINHTTP_REDIRECT_FAILED),
            NetError::TooManyRedirects
        );
        assert!(matches!(
            map_error("x", ERROR_WINHTTP_NAME_NOT_RESOLVED),
            NetError::Dns(_)
        ));
        assert!(matches!(
            map_error("x", ERROR_WINHTTP_SECURE_FAILURE),
            NetError::Tls(_)
        ));
        assert!(matches!(
            map_error("x", ERROR_WINHTTP_CONNECTION_ERROR),
            NetError::Connect(_)
        ));
        assert!(matches!(
            map_error("x", ERROR_WINHTTP_INCORRECT_HANDLE_STATE),
            NetError::Backend {
                domain: "WinHTTP",
                code: 12019,
                ..
            }
        ));
        match map_error("x", 8) {
            NetError::Io(e) => assert_eq!(e.raw_os_error(), Some(8), "Win32 code kept"),
            other => panic!("{other:?}"),
        }
        match secure_failure_flags(
            WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA | WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED,
        ) {
            NetError::Tls(m) => {
                assert_eq!(m, "certificate revoked, untrusted certificate authority");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gate_defers_close_until_last_call() {
        // SAFETY: synchronous session open with no proxy strings.
        let raw = unsafe {
            wh::WinHttpOpen(
                ptr::null(),
                wh::WINHTTP_ACCESS_TYPE_NO_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        let gate = Gate::new(Handle::new(raw, "WinHttpOpen").expect("session"));
        let probe = |h: Hinternet| set_option(h, wh::WINHTTP_OPTION_CONNECT_RETRIES, &3u32);
        assert_eq!(gate.call(probe), Some(Ok(())));
        let inner = gate.call(|h| {
            gate.close(); // deferred: this call is still using the handle
            assert_eq!(gate.call(probe), None, "no new calls once closing");
            probe(h)
        });
        assert_eq!(
            inner,
            Some(Ok(())),
            "handle stayed valid until the call returned"
        );
        assert_eq!(gate.state.load(Ordering::Relaxed), CLOSING);
        gate.close(); // idempotent
        assert_eq!(gate.call(probe), None);
    }
}
