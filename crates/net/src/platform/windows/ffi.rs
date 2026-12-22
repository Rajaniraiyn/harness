//! Thin `WinHTTP` helpers: owned handles, the close gate, callback contexts,
//! option setters, header marshalling, runtime-resolved exports and the
//! network / power notifications. Decisions live in [`super::logic`].

use std::borrow::Cow;
use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use http::{HeaderMap, HeaderName, StatusCode, Version};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_SUCCESS, FALSE, FARPROC, GetLastError,
    HANDLE,
};
use windows_sys::Win32::Networking::WinHttp as wh;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::w;

use super::logic::{self, ConnectivityHint, GateState};
use crate::error::NetError;
use crate::util::{append_header_line, try_append_header_bytes};

pub(super) use super::logic::map_error;

/// Raw `HINTERNET`.
pub(super) type Hinternet = *mut c_void;

/// `WINHTTP_STATUS_CALLBACK` body type.
pub(super) type StatusCallback = unsafe extern "system" fn(Hinternet, usize, u32, *mut c_void, u32);

/// `CP_UTF8` (winnls.h): avoids the Globalization feature for one constant.
const CP_UTF8: u32 = 65_001;

// The numbers `logic` hard-codes (so it compiles everywhere) are winhttp.h's.
const _: () = {
    assert!(logic::E_TIMEOUT == wh::ERROR_WINHTTP_TIMEOUT);
    assert!(logic::E_INVALID_URL == wh::ERROR_WINHTTP_INVALID_URL);
    assert!(logic::E_UNRECOGNIZED_SCHEME == wh::ERROR_WINHTTP_UNRECOGNIZED_SCHEME);
    assert!(logic::E_NAME_NOT_RESOLVED == wh::ERROR_WINHTTP_NAME_NOT_RESOLVED);
    assert!(logic::E_OPERATION_CANCELLED == wh::ERROR_WINHTTP_OPERATION_CANCELLED);
    assert!(logic::E_CANNOT_CONNECT == wh::ERROR_WINHTTP_CANNOT_CONNECT);
    assert!(logic::E_CONNECTION_ERROR == wh::ERROR_WINHTTP_CONNECTION_ERROR);
    assert!(logic::E_SECURE_CERT_DATE_INVALID == wh::ERROR_WINHTTP_SECURE_CERT_DATE_INVALID);
    assert!(logic::E_SECURE_CERT_CN_INVALID == wh::ERROR_WINHTTP_SECURE_CERT_CN_INVALID);
    assert!(logic::E_CLIENT_AUTH_CERT_NEEDED == wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED);
    assert!(logic::E_SECURE_INVALID_CA == wh::ERROR_WINHTTP_SECURE_INVALID_CA);
    assert!(logic::E_SECURE_CERT_REV_FAILED == wh::ERROR_WINHTTP_SECURE_CERT_REV_FAILED);
    assert!(logic::E_INVALID_SERVER_RESPONSE == wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE);
    assert!(logic::E_REDIRECT_FAILED == wh::ERROR_WINHTTP_REDIRECT_FAILED);
    assert!(logic::E_SECURE_CHANNEL_ERROR == wh::ERROR_WINHTTP_SECURE_CHANNEL_ERROR);
    assert!(logic::E_SECURE_INVALID_CERT == wh::ERROR_WINHTTP_SECURE_INVALID_CERT);
    assert!(logic::E_SECURE_CERT_REVOKED == wh::ERROR_WINHTTP_SECURE_CERT_REVOKED);
    assert!(logic::E_SECURE_FAILURE == wh::ERROR_WINHTTP_SECURE_FAILURE);
    assert!(logic::E_SECURE_CERT_WRONG_USAGE == wh::ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE);
    assert!(logic::E_HEADER_COUNT_EXCEEDED == wh::ERROR_WINHTTP_HEADER_COUNT_EXCEEDED);
    assert!(logic::E_HEADER_SIZE_OVERFLOW == wh::ERROR_WINHTTP_HEADER_SIZE_OVERFLOW);
    assert!(
        logic::E_CHUNKED_HEADER_SIZE_OVERFLOW
            == wh::ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW
    );
    assert!(logic::E_RESPONSE_DRAIN_OVERFLOW == wh::ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW);
    assert!(
        logic::E_CLIENT_AUTH_CERT_NEEDED_PROXY == wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY
    );
    assert!(logic::E_SECURE_FAILURE_PROXY == wh::ERROR_WINHTTP_SECURE_FAILURE_PROXY);
    assert!(logic::API_RECEIVE_RESPONSE == wh::API_RECEIVE_RESPONSE);
    assert!(logic::API_QUERY_DATA_AVAILABLE == wh::API_QUERY_DATA_AVAILABLE);
    assert!(logic::API_READ_DATA == wh::API_READ_DATA);
    assert!(logic::API_WRITE_DATA == wh::API_WRITE_DATA);
    assert!(logic::API_SEND_REQUEST == wh::API_SEND_REQUEST);
    assert!(logic::PROTOCOL_HTTP2 == wh::WINHTTP_PROTOCOL_FLAG_HTTP2);
    assert!(logic::PROTOCOL_HTTP3 == wh::WINHTTP_PROTOCOL_FLAG_HTTP3);
    let r = &logic::SECURE_FAILURE_REASONS;
    assert!(r[0].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_REV_FAILED);
    assert!(r[1].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CERT);
    assert!(r[2].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_REVOKED);
    assert!(r[3].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_INVALID_CA);
    assert!(r[4].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_CN_INVALID);
    assert!(r[5].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_DATE_INVALID);
    assert!(r[6].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_CERT_WRONG_USAGE);
    assert!(r[7].0 == wh::WINHTTP_CALLBACK_STATUS_FLAG_SECURITY_CHANNEL_ERROR);
};

/// NUL-terminated UTF-16.
pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// UTF-16 of an ASCII literal, at compile time.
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

/// `GetLastError()` of the call that just failed, mapped: only valid on
/// the calling thread right after a synchronous `WinHTTP` failure.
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
    if ok != FALSE {
        return Ok(());
    }
    match last_code() {
        ERROR_IO_PENDING => Ok(()),
        code => Err(code),
    }
}

/// `REQUEST_ERROR` payload (`WINHTTP_ASYNC_RESULT`) → [`NetError`].
///
/// # Safety
/// `info` is null or the `WINHTTP_ASYNC_RESULT` `WinHTTP` passed with the status.
pub(super) unsafe fn async_error(info: *const c_void) -> NetError {
    // SAFETY: caller contract.
    match unsafe { async_result(info) } {
        Some((api, code)) => map_error(logic::api_name(api), code),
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
    // SAFETY: caller contract (read unaligned, like every OS payload).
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
    let units = unsafe { std::slice::from_raw_parts(info, len as usize) };
    let url = String::from_utf16_lossy(units);
    url.trim_end_matches('\0').parse().ok()
}

/// A request's connection is up: a send timeout now is a stalled upload,
/// not a connect timeout. Queried only on that error path.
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
    logic::secure_failure_flags(flags)
}

/// Owned `HINTERNET`, closed on drop.
#[derive(Debug)]
pub(super) struct Handle(Hinternet);

// SAFETY: WinHTTP handles may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: see above: all WinHTTP entry points are thread-safe.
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

    /// The raw handle (still owned).
    #[inline]
    pub(super) fn raw(&self) -> Hinternet {
        self.0
    }

    /// Give up ownership (the caller closes it, e.g. through a [`Gate`]).
    #[inline]
    fn into_raw(self) -> Hinternet {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: exclusive owner of a live handle.
        unsafe { wh::WinHttpCloseHandle(self.0) };
    }
}

/// A handle that is closed exactly once and never while one of our own API
/// calls on it is still executing, so a call from a non-callback thread can
/// never hit a freed (or recycled) handle value ([`GateState`]).
///
/// Callers of [`Gate::call`] / [`Gate::close`] keep the owning context alive
/// (hold an `Arc`): closing may deliver `HANDLE_CLOSING`, and reclaim the
/// context, synchronously or on another thread.
#[derive(Debug)]
pub(super) struct Gate {
    handle: Hinternet,
    state: GateState,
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
            state: GateState::default(),
        }
    }

    /// The raw handle (for identity checks and context setup).
    #[inline]
    pub(super) fn raw(&self) -> Hinternet {
        self.handle
    }

    /// Run `f(handle)` unless closing has started. `f` captures
    /// `GetLastError` itself.
    pub(super) fn call<R>(&self, f: impl FnOnce(Hinternet) -> R) -> Option<R> {
        if !self.state.enter() {
            return None;
        }
        let out = f(self.handle);
        if self.state.leave() {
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
        if self.state.request_close() {
            self.close_now();
        }
    }

    fn close_now(&self) {
        // SAFETY: the state word admits exactly one closer.
        unsafe { wh::WinHttpCloseHandle(self.handle) };
    }
}

/// Install a context after setting its callback: one strong count of `ctx`
/// is lent to `WinHTTP`, reclaimed by the callback on `HANDLE_CLOSING`.
pub(super) fn set_context<T>(h: Hinternet, ctx: &Arc<T>) -> Result<usize, NetError> {
    let lent = Arc::into_raw(Arc::clone(ctx)) as usize;
    if let Err(code) = set_option(h, wh::WINHTTP_OPTION_CONTEXT_VALUE, &lent) {
        // SAFETY: the option failed, so WinHTTP never took the count.
        drop(unsafe { reclaim::<T>(lent) });
        return Err(map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }
    Ok(lent)
}

/// Take back a count lent by [`set_context`].
///
/// # Safety
/// `ctx` came from [`set_context`] for `T` and is reclaimed exactly once
/// (the handle's `HANDLE_CLOSING`, or before `WinHTTP` ever saw it).
pub(super) unsafe fn reclaim<T>(ctx: usize) -> Arc<T> {
    // SAFETY: caller contract: one strong count is owned by `ctx`.
    unsafe { Arc::from_raw(ctx as *const T) }
}

/// A new strong reference to a lent context (the lend stays in place), so
/// a close issued while handling a callback cannot free the context under us.
///
/// # Safety
/// `ctx` is a live [`set_context`] lend for `T` (before its `HANDLE_CLOSING`).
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

/// `WinHttpSetOption` with no buffer (flag-like options).
pub(super) fn set_flag_option(h: Hinternet, option: u32) -> Result<(), NetError> {
    // SAFETY: valid handle; this option takes no buffer.
    if unsafe { wh::WinHttpSetOption(h, option, ptr::null(), 0) } == FALSE {
        return Err(last_error("WinHttpSetOption"));
    }
    Ok(())
}

/// [`set_option`] that must succeed.
pub(super) fn require(h: Hinternet, option: u32, value: u32) -> Result<(), NetError> {
    set_option(h, option, &value).map_err(|c| map_error("WinHttpSetOption", c))
}

/// Best-effort tuning knob: unsupported on older builds
/// (`ERROR_WINHTTP_INVALID_OPTION`) or a wrong handle type is fine.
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

/// Native per-phase timeouts. `connect` bounds resolve and connect; TLS
/// rides on the send / receive timeouts, so `idle` also bounds the
/// handshake, every send and the response head (`RECEIVE_RESPONSE_TIMEOUT`),
/// then each body read. `idle: None` disables `WinHTTP`'s default 30 s
/// receive timeout, so quiet streams (SSE) live on.
pub(super) fn set_timeouts(
    h: Hinternet,
    connect: Duration,
    idle: Option<Duration>,
) -> Result<(), NetError> {
    let connect = logic::timeout_ms(Some(connect));
    let idle = logic::timeout_ms(idle);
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
pub(super) fn remove_headers<'a>(
    request: Hinternet,
    names: impl Iterator<Item = &'a HeaderName>,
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
// exist only on newer winhttp.dll builds (Server 2022 / Windows 11 era): a
// static import would stop the binary loading on Windows 10.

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

/// The optional winhttp.dll exports of this build.
struct ExApi {
    query_headers: Option<QueryHeadersExFn>,
    add_request_headers: Option<AddRequestHeadersExFn>,
    read_data: Option<ReadDataExFn>,
}

fn ex_api() -> &'static ExApi {
    static API: OnceLock<ExApi> = OnceLock::new();
    API.get_or_init(|| {
        // By name from System32, not `GetModuleHandle`: winhttp.dll may be
        // delay-loaded, so a lookup before any WinHTTP call would cache
        // "absent". The module reference is never released.
        let resolve = |name: &CStr| system_export(w!("winhttp.dll"), name);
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

/// Whether [`read_data`] completes with the bytes that have arrived
/// (`WinHttpReadDataEx`) rather than waiting to fill its buffer
/// (`WinHttpReadData`, before Server 2022).
pub(super) fn reads_partial() -> bool {
    ex_api().read_data.is_some()
}

/// Start an async read of up to `len` body bytes into `dst`; completes with
/// `READ_COMPLETE`. `Err` carries the Win32 code.
///
/// # Safety
/// `h` is a live request handle with headers received, and `dst` has `len`
/// writable bytes that stay valid until `READ_COMPLETE` or `HANDLE_CLOSING`.
pub(super) unsafe fn read_data(h: Hinternet, dst: *mut u8, len: u32) -> Result<(), u32> {
    match ex_api().read_data {
        Some(read) => {
            // SAFETY: the caller's contract; no flags, no properties.
            let rc = unsafe { read(h, dst.cast(), len, ptr::null_mut(), 0, 0, ptr::null()) };
            match rc {
                ERROR_SUCCESS | ERROR_IO_PENDING => Ok(()),
                code => Err(code),
            }
        }
        // SAFETY: the caller's contract; the count arrives with READ_COMPLETE.
        None => pending(unsafe { wh::WinHttpReadData(h, dst.cast(), len, ptr::null_mut()) }),
    }
}

type ConnectivityHintFn = unsafe extern "system" fn(*mut ConnectivityHint) -> u32;

/// `GetNetworkConnectivityHint` (Windows 10 2004+): the OS's cached view of
/// the preferred interface, ~1 µs and no I/O. `None` when unavailable.
pub(super) fn connectivity_hint() -> Option<ConnectivityHint> {
    static API: OnceLock<Option<ConnectivityHintFn>> = OnceLock::new();
    let f = (*API.get_or_init(|| {
        let p = system_export(w!("iphlpapi.dll"), c"GetNetworkConnectivityHint");
        // SAFETY: the export has exactly this documented signature (netioapi.h).
        unsafe { std::mem::transmute::<FARPROC, Option<ConnectivityHintFn>>(p) }
    }))?;
    let mut hint = ConnectivityHint::default();
    // SAFETY: valid out-pointer to the documented struct layout.
    (unsafe { f(&raw mut hint) } == 0).then_some(hint)
}

/// `MIB_NOTIFICATION_TYPE` (netioapi.h): an address appeared.
pub(super) const MIB_ADD_INSTANCE: i32 = 1;
/// `MIB_NOTIFICATION_TYPE`: an address went away.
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
/// the process. It runs on an OS thread and only on a change.
pub(super) fn notify_address_change(callback: AddressChangeFn) {
    let p = system_export(w!("iphlpapi.dll"), c"NotifyUnicastIpAddressChange");
    // SAFETY: the export has exactly this documented signature (netioapi.h).
    let notify = unsafe { std::mem::transmute::<FARPROC, Option<NotifyAddressChangeFn>>(p) };
    let Some(notify) = notify else {
        return;
    };
    let mut handle: HANDLE = ptr::null_mut();
    // SAFETY: `AF_UNSPEC`, a callback of the documented type that needs no
    // context, no initial call, and a valid out-pointer for the handle (the
    // registration is meant to outlive every client).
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
/// (`PowerRegisterSuspendResumeNotification`, Windows 8+; `powrprof.dll` is
/// loaded only here), for the rest of the process. No window and no thread
/// of ours.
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
            ptr::from_ref(sub).cast(),
            &raw mut handle,
        )
    };
}

/// Add request headers as raw bytes (`WinHttpAddRequestHeadersEx`), or as
/// UTF-16 on older builds (ASCII values only: anything else is rejected
/// rather than silently mangled).
pub(super) fn add_request_headers(request: Hinternet, headers: &HeaderMap) -> Result<(), NetError> {
    if headers.is_empty() {
        return Ok(());
    }
    let Some(add_ex) = ex_api().add_request_headers else {
        return add_request_headers_wide(request, headers);
    };
    // One arena of NUL-terminated names / values, then a pointer table into
    // it (built after the arena is final, so its pointers stay valid).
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
    let mut at = 0usize;
    let base = arena.as_ptr();
    let table: Vec<wh::WINHTTP_EXTENDED_HEADER> = headers
        .iter()
        .map(|(name, value)| {
            let n = base.wrapping_add(at);
            at += name.as_str().len() + 1;
            let v = base.wrapping_add(at);
            at += value.len() + 1;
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

/// Numeric status code (an error instead of a fabricated 500).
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
                // Wire encoding: narrow strings with the exact bytes received.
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
            0 => return Some(collect_ex(headers, count)),
            ERROR_INSUFFICIENT_BUFFER if heap.len() * size_of::<usize>() < len as usize => {
                heap = vec![MaybeUninit::uninit(); (len as usize).div_ceil(size_of::<usize>())];
            }
            // E.g. builds that export the function but lack EX_ALL_HEADERS;
            // a real failure of the request surfaces from the classic query.
            _ => return None,
        }
    }
}

/// The `count` headers `WinHttpQueryHeadersEx` parsed at `headers`.
fn collect_ex(
    headers: *const wh::WINHTTP_EXTENDED_HEADER,
    count: u32,
) -> Result<HeaderMap, NetError> {
    // Capacity from the native count, within the field cap (`with_capacity`
    // panics past `http`'s own limit).
    let cap = (count as usize).min(crate::util::MAX_HEAD_FIELDS);
    let Ok(mut map) = HeaderMap::try_with_capacity(cap) else {
        return Err(crate::util::head_too_large());
    };
    if count == 0 || headers.is_null() {
        return Ok(map);
    }
    // SAFETY: WinHTTP wrote `count` entries into the caller's live buffer.
    let entries = unsafe { std::slice::from_raw_parts(headers, count as usize) };
    for h in entries {
        // SAFETY: narrow strings were requested, so the union holds `PCSTR`s.
        let name = unsafe { h.Anonymous1.pszName };
        // SAFETY: as above.
        let value = unsafe { h.Anonymous2.pszValue };
        // SAFETY: NUL-terminated strings inside the caller's buffer.
        let name = unsafe { CStr::from_ptr(name.cast()) };
        // SAFETY: as above.
        let value = unsafe { CStr::from_ptr(value.cast()) };
        try_append_header_bytes(&mut map, name.to_bytes(), value.to_bytes())?;
    }
    Ok(map)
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
    // The first line is the status line.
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
        http1_version(request)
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
    use super::{Cow, Gate, Handle, method_wide, ptr, set_option, wh};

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
        let probe = |h| set_option(h, wh::WINHTTP_OPTION_CONNECT_RETRIES, &3u32);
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
        gate.close(); // idempotent
        assert_eq!(gate.call(probe), None);
    }
}
