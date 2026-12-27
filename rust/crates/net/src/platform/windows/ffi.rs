//! Thin `WinHTTP` helpers: owned handles, the close gate, callback contexts,
//! option setters, header marshalling, runtime-resolved exports and the
//! network / power notifications. Decisions live in [`super::logic`].

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::http::{HeaderMap, HeaderName, Version};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_SUCCESS, FALSE, FARPROC, GetLastError,
    HANDLE,
};
use windows_sys::Win32::Networking::WinHttp as wh;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::core::w;

use super::logic::{self, GateState};
use crate::error::NetError;
use crate::exchange::Head;
use crate::util::append_header_line;

pub(super) use super::logic::map_error;

/// Raw `HINTERNET`.
pub(super) type Hinternet = *mut c_void;

/// NUL-terminated UTF-16.
pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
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

/// What a status passed at `info` (nothing: null).
///
/// # Safety
/// `info` is null or points at the `T` `WinHTTP` passes with that status.
pub(super) unsafe fn payload<T>(info: *const c_void) -> Option<T> {
    // SAFETY: caller contract; an OS payload may lie unaligned.
    (!info.is_null()).then(|| unsafe { info.cast::<T>().read_unaligned() })
}

/// `REDIRECT` payload (the next URL, `len` UTF-16 units) as an [`crate::url::Url`].
///
/// # Safety
/// `info` is null or points at `len` UTF-16 units.
pub(super) unsafe fn redirect_target(info: *const u16, len: u32) -> Option<crate::url::Url> {
    if info.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let units = unsafe { std::slice::from_raw_parts(info, len as usize) };
    let url = String::from_utf16_lossy(units);
    url.trim_end_matches('\0').parse().ok()
}

/// `WinHttpQueryOption` into `value`; `None` when unavailable.
fn option<T>(h: Hinternet, option: u32, mut value: T) -> Option<T> {
    let mut len = size_of::<T>() as u32;
    // SAFETY: a valid handle, and `value` is `len` writable bytes; every
    // option asked for here is plain data.
    let ok = unsafe { wh::WinHttpQueryOption(h, option, (&raw mut value).cast(), &raw mut len) };
    (ok != FALSE).then_some(value)
}

/// A request's connection is up, and secure if it is to be: a send timeout
/// now is a stalled upload, not a connect timeout. Queried only on that
/// error path.
pub(super) fn connected(request: Hinternet, secure: bool) -> bool {
    let info = wh::WINHTTP_CONNECTION_INFO {
        cbSize: size_of::<wh::WINHTTP_CONNECTION_INFO>() as u32,
        ..Default::default()
    };
    option(request, wh::WINHTTP_OPTION_CONNECTION_INFO, info).is_some()
        && (!secure
            || option(request, wh::WINHTTP_OPTION_SECURITY_FLAGS, 0)
                .is_some_and(|flags: u32| flags & wh::SECURITY_FLAG_SECURE != 0))
}

/// `WINHTTP_OPTION_HTTP_PROTOCOL_USED` (`WINHTTP_PROTOCOL_FLAG_*`, 0 =
/// HTTP/1.x): known once the request has a connection, before the response.
pub(super) fn protocol_used(request: Hinternet) -> Option<u32> {
    option(request, wh::WINHTTP_OPTION_HTTP_PROTOCOL_USED, 0)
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

/// What one handle's notifications go to.
pub(super) trait Notified: Send + Sync + 'static {
    /// One notification: `info` and `len` are what `status` passes.
    fn notify(self: &Arc<Self>, status: u32, info: *const c_void, len: u32);

    /// Fail and close what is left: a waker panicked in [`Self::notify`].
    fn fail(&self, err: NetError);
}

/// Send `gate`'s notifications in `flags` to `ctx`: one strong count of it
/// is lent to `WinHTTP`, which [`callback`] takes back at `HANDLE_CLOSING`.
///
/// # Errors
/// The handle is closed, and nothing was lent.
pub(super) fn attach<C: Notified>(gate: &Gate, ctx: &Arc<C>, flags: u32) -> Result<(), NetError> {
    let flags = flags
        | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
        | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;
    // Callback first: a close before the context is set reports context 0.
    // SAFETY: valid handle; `callback` is a 'static extern fn.
    let before =
        unsafe { wh::WinHttpSetStatusCallback(gate.handle, Some(callback::<C>), flags, 0) };
    // WINHTTP_INVALID_STATUS_CALLBACK is ((WINHTTP_STATUS_CALLBACK)(-1L)).
    let set = if before.map_or(0, |f| f as usize) == usize::MAX {
        Err(last_error("WinHttpSetStatusCallback"))
    } else {
        let lent = Arc::into_raw(Arc::clone(ctx));
        set_option(gate.handle, wh::WINHTTP_OPTION_CONTEXT_VALUE, &lent).map_err(|code| {
            // SAFETY: the option failed, so WinHTTP never took the count.
            drop(unsafe { Arc::from_raw(lent) });
            map_error("WINHTTP_OPTION_CONTEXT_VALUE", code)
        })
    };
    if set.is_err() {
        gate.close();
    }
    set
}

/// The status callback of every handle [`attach`]ed to a `C`.
unsafe extern "system" fn callback<C: Notified>(
    _: Hinternet,
    context: usize,
    status: u32,
    info: *mut c_void,
    len: u32,
) {
    let ctx = context as *const C;
    if ctx.is_null() {
        return;
    }
    if status != wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // A count of our own (the lend stays in place): a close issued while
        // handling this cannot free the context under us.
        // SAFETY: the lend holds one until HANDLE_CLOSING, so it is live.
        unsafe { Arc::increment_strong_count(ctx) };
    }
    // SAFETY: the count taken just above, or the lent one: HANDLE_CLOSING is
    // a handle's last notification.
    let ctx = unsafe { Arc::from_raw(ctx) };
    if status == wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // Dropping the last sender may wake the consumer.
        rt::os_callback(|| drop(ctx));
    } else if rt::os_callback(|| ctx.notify(status, info, len)).is_none() {
        // A waker panicked: end it, contained again.
        rt::os_callback(|| ctx.fail(NetError::io("WinHTTP callback panicked")));
    }
}

/// Runs a function once per request for it, one at a time: a request that
/// arrives while another thread (or a completion delivered inline) is at it
/// is served by that one.
#[derive(Default)]
pub(super) struct Pump(AtomicUsize);

impl Pump {
    pub(super) fn run(&self, f: impl Fn()) {
        if self.0.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let mut handled = 1;
        loop {
            f();
            let requested = self.0.fetch_sub(handled, Ordering::AcqRel);
            if requested == handled {
                return;
            }
            handled = requested - handled;
        }
    }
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
pub(super) fn remove_headers(request: Hinternet, names: &[HeaderName]) -> Result<(), NetError> {
    for name in names {
        let wide = wide(&format!("{name}:"));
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
// `WinHttpAddRequestHeadersEx` / `WinHttpReadDataEx` exist only on newer
// winhttp.dll builds (Server 2022 / Windows 11 era): a static import would
// stop the binary loading on Windows 10.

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
        let (a, r) = (
            resolve(c"WinHttpAddRequestHeadersEx"),
            resolve(c"WinHttpReadDataEx"),
        );
        ExApi {
            // SAFETY: the export has exactly this documented signature (winhttp.h).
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
    // One arena of NUL-terminated names / values, then a table of pointers
    // into it (built after the arena is final, so that they stay valid).
    let mut arena = Vec::new();
    for (name, value) in headers {
        for part in [name.as_str().as_bytes(), b"\0", value.as_bytes(), b"\0"] {
            arena.extend_from_slice(part);
        }
    }
    // (Neither can have a NUL in it.)
    let parts: Vec<*const u8> = arena.split(|&b| b == 0).map(<[u8]>::as_ptr).collect();
    let table: Vec<wh::WINHTTP_EXTENDED_HEADER> = parts
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| wh::WINHTTP_EXTENDED_HEADER {
            Anonymous1: wh::WINHTTP_EXTENDED_HEADER_0 { pszName: pair[0] },
            Anonymous2: wh::WINHTTP_EXTENDED_HEADER_1 { pszValue: pair[1] },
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
        let value = value.to_str().ok_or(NetError::Unsupported(
            "non-ASCII request header values need WinHttpAddRequestHeadersEx",
        ))?;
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

/// `WinHttpQueryHeaders` into `buf`: the bytes written, or `Err(needed)`
/// when they are more, `Err(0)` for any other failure.
fn query<T: From<u8>>(request: Hinternet, what: u32, buf: &mut [T]) -> Result<usize, usize> {
    let mut len = size_of_val(buf) as u32;
    // SAFETY: `buf` is `len` writable bytes, of integers.
    let ok = unsafe {
        wh::WinHttpQueryHeaders(
            request,
            what,
            ptr::null(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
        )
    };
    match ok {
        FALSE if last_code() == ERROR_INSUFFICIENT_BUFFER => Err(len as usize),
        FALSE => Err(0),
        _ => Ok(len as usize),
    }
}

/// The response head.
pub(super) fn query_head(request: Hinternet) -> Result<Head, NetError> {
    let mut code = 0u32;
    query(
        request,
        wh::WINHTTP_QUERY_STATUS_CODE | wh::WINHTTP_QUERY_FLAG_NUMBER,
        std::slice::from_mut(&mut code),
    )
    .map_err(|_| last_error("WinHttpQueryHeaders"))?;
    let raw = query_raw(request)?;
    let mut headers = HeaderMap::new();
    // The first line is the status line.
    for line in raw.split(|&b| b == b'\n').skip(1) {
        append_header_line(&mut headers, line)?;
    }
    let version = protocol_used(request).map(|used| {
        if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
            Version::Http3
        } else if used & wh::WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 {
            Version::Http2
        } else if raw.starts_with(b"HTTP/1.0") {
            Version::Http10
        } else {
            Version::Http11
        }
    });
    let code = u16::try_from(code).unwrap_or(0);
    Head::new(code, headers, version)
}

/// The status line and every header as received, a line each: narrow, or
/// UTF-16 (guessed from the system's code page) from builds that do not know
/// how to leave them alone.
fn query_raw(request: Hinternet) -> Result<Vec<u8>, NetError> {
    let all = wh::WINHTTP_QUERY_RAW_HEADERS_CRLF;
    let mut raw = Vec::new();
    for what in [all | wh::WINHTTP_QUERY_FLAG_WIRE_ENCODING, all] {
        // Enough for most in one call.
        raw.resize(4096, 0);
        loop {
            match query(request, what, &mut raw) {
                Ok(len) => {
                    raw.truncate(len);
                    if raw.get(1) != Some(&0) {
                        return Ok(raw);
                    }
                    let units = raw.as_chunks().0.iter().map(|&u| u16::from_le_bytes(u));
                    let units: Vec<u16> = units.collect();
                    return Ok(String::from_utf16_lossy(&units).into());
                }
                Err(needed) if needed > raw.len() => raw.resize(needed, 0),
                Err(_) => break,
            }
        }
    }
    Err(last_error("WinHttpQueryHeaders"))
}

#[cfg(test)]
mod tests {
    use super::{Gate, Handle, ptr, set_option, wh};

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
