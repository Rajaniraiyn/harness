//! WinHTTP async + [`lease::ArcCtx`] (`HANDLE_CLOSING` reclaim).
#![allow(clippy::undocumented_unsafe_blocks)]
#![allow(clippy::multiple_unsafe_ops_per_block)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use bytes::Bytes;
use http::HeaderMap;
use lease::ArcCtx;
use qos::BuilderExt;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FALSE, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;

use crate::buffer::{BufferPool, CHUNK_SIZE, PooledBuf};
use crate::error::NetError;
use crate::options::{CachingBehavior, ClientOptions, ProxyOptions, WinAutologon};
use crate::reactor::{BodyStream, ChunkSender, Pressure, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, append_header_line, complete_meta, fail_meta_and_body,
    lock, request_body, status_or_500,
};
use crate::ws::{WsConnection, WsMessage};

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn win_err(ctx: &str) -> NetError {
    win_err_code(ctx, unsafe { GetLastError() })
}

fn win_err_code(ctx: &str, code: u32) -> NetError {
    NetError::Io(format!("{ctx} (Win32 {code})"))
}

/// ERROR_IO_PENDING — expected from async WinHTTP entry points.
const ERROR_IO_PENDING: u32 = 997;

const CALLBACK_FLAGS: u32 = WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | WINHTTP_CALLBACK_FLAG_DATA_AVAILABLE
    | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Shared session: connection cache + HTTP/2 / decompress policy live here.
/// `WinHttpOpen` is deferred until first `send` / `connect_ws`.
pub struct PlatformClient {
    session: Mutex<*mut core::ffi::c_void>,
    /// Host:port → live `WinHttpConnect` handle (returned after each transfer).
    connects: Arc<Mutex<HashMap<(String, u16), *mut core::ffi::c_void>>>,
    limits: StreamLimits,
    options: ClientOptions,
    pool: BufferPool,
}

// SAFETY: WinHTTP session handles are thread-safe for open/connect/request.
unsafe impl Send for PlatformClient {}
unsafe impl Sync for PlatformClient {}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        Ok(Self {
            session: Mutex::new(ptr::null_mut()),
            connects: Arc::new(Mutex::new(HashMap::new())),
            limits: StreamLimits::from(options),
            options: options.clone(),
            pool: BufferPool::with_capacity(4),
        })
    }

    fn ensure_session(&self) -> Result<*mut core::ffi::c_void, NetError> {
        let mut slot = lock(&self.session);
        if !slot.is_null() {
            return Ok(*slot);
        }
        let session = open_session(&self.options)?;
        *slot = session;
        Ok(session)
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let session = self.ensure_session()?;
        let (body_tx, body_rx) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();

        start_async_transfer(
            session,
            &self.connects,
            req,
            body_tx,
            meta_tx,
            self.options.insecure_skip_verify,
            self.pool.clone(),
            self.options.caching,
        )?;

        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body: body_rx,
        })
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let insecure = self.options.insecure_skip_verify;
        let (tx, rx) = Oneshot::channel();
        let qos = self.options.network_qos;
        thread::Builder::new()
            .name("net-winhttp-ws".into())
            .qos(qos)
            .spawn(move || tx.complete(ws_connect_blocking(req, insecure, qos)))
            .map_err(|e| NetError::Io(format!("spawn ws: {e}")))?;
        rx.await
    }
}

impl Drop for PlatformClient {
    fn drop(&mut self) {
        for (_, h) in lock(&self.connects).drain() {
            if !h.is_null() {
                unsafe {
                    WinHttpCloseHandle(h);
                }
            }
        }
        let session = *lock(&self.session);
        if !session.is_null() {
            unsafe {
                WinHttpCloseHandle(session);
            }
            *lock(&self.session) = ptr::null_mut();
        }
    }
}

fn open_session(options: &ClientOptions) -> Result<*mut core::ffi::c_void, NetError> {
    let agent = wide(
        options
            .user_agent
            .as_deref()
            .unwrap_or(crate::DEFAULT_USER_AGENT),
    );
    let (access, proxy_w, bypass_w) = match &options.proxy {
        ProxyOptions::System => (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, None, None),
        ProxyOptions::None => (WINHTTP_ACCESS_TYPE_NO_PROXY, None, None),
        ProxyOptions::Custom {
            http,
            https,
            bypass,
        } => {
            let proxy = https
                .as_deref()
                .or(http.as_deref())
                .ok_or_else(|| NetError::Invalid("custom proxy requires http or https".into()))?;
            (
                WINHTTP_ACCESS_TYPE_NAMED_PROXY,
                Some(wide(proxy)),
                bypass.as_deref().map(wide),
            )
        }
    };
    let session = unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            access,
            proxy_w.as_ref().map(|p| p.as_ptr()).unwrap_or(ptr::null()),
            bypass_w.as_ref().map(|p| p.as_ptr()).unwrap_or(ptr::null()),
            WINHTTP_FLAG_ASYNC,
        )
    };
    if session.is_null() {
        return Err(win_err("WinHttpOpen"));
    }

    let want_h2 = options.enable_http2
        && !matches!(options.http_version, crate::options::HttpVersionPref::Http1);
    if want_h2 {
        let mut protocols = WINHTTP_PROTOCOL_FLAG_HTTP2;
        if matches!(
            options.http_version,
            crate::options::HttpVersionPref::Http3 | crate::options::HttpVersionPref::Auto
        ) {
            protocols |= WINHTTP_PROTOCOL_FLAG_HTTP3;
        }
        unsafe {
            WinHttpSetOption(
                session,
                WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
                (&raw const protocols).cast(),
                std::mem::size_of_val(&protocols) as u32,
            );
        }
    }

    if options.automatic_decompression {
        let flags = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        unsafe {
            WinHttpSetOption(
                session,
                WINHTTP_OPTION_DECOMPRESSION,
                (&raw const flags).cast(),
                std::mem::size_of_val(&flags) as u32,
            );
        }
    }

    let autologon = match options.autologon_policy {
        WinAutologon::SecurityLevelMedium => WINHTTP_AUTOLOGON_SECURITY_LEVEL_MEDIUM,
        WinAutologon::Never => WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        WinAutologon::Always => WINHTTP_AUTOLOGON_SECURITY_LEVEL_LOW,
    };
    unsafe {
        WinHttpSetOption(
            session,
            WINHTTP_OPTION_AUTOLOGON_POLICY,
            (&raw const autologon).cast(),
            std::mem::size_of_val(&autologon) as u32,
        );
    }

    Ok(session)
}

struct TransferCtx {
    connect: *mut core::ffi::c_void,
    /// When set, successful finish returns the connect handle to this cache.
    connect_key: Option<(String, u16)>,
    connect_cache: Option<Arc<Mutex<HashMap<(String, u16), *mut core::ffi::c_void>>>>,
    request: *mut core::ffi::c_void,
    /// Owned request body; pointer passed to `WinHttpSendRequest` until send completes.
    body: Vec<u8>,
    /// Wide headers must outlive the async send.
    headers_w: Option<Vec<u16>>,
    body_tx: ChunkSender,
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    pool: BufferPool,
    /// Slab currently owned by an in-flight `WinHttpReadData`.
    active_read: Mutex<Option<PooledBuf>>,
    paused: AtomicBool,
    pending_read: Mutex<Option<u32>>,
    finished: AtomicBool,
}

// SAFETY: handles owned exclusively; WinHTTP serializes callbacks per request.
unsafe impl Send for TransferCtx {}
unsafe impl Sync for TransferCtx {}

fn start_async_transfer(
    session: *mut core::ffi::c_void,
    connects: &Arc<Mutex<HashMap<(String, u16), *mut core::ffi::c_void>>>,
    req: Request,
    body_tx: ChunkSender,
    meta_tx: OneshotSender<ResponseMeta>,
    insecure_skip_verify: bool,
    pool: BufferPool,
    caching: CachingBehavior,
) -> Result<(), NetError> {
    let url = wide(&req.url);
    let mut parts = unsafe { std::mem::zeroed::<URL_COMPONENTS>() };
    parts.dwStructSize = std::mem::size_of::<URL_COMPONENTS>() as u32;
    parts.dwSchemeLength = u32::MAX;
    parts.dwHostNameLength = u32::MAX;
    parts.dwUrlPathLength = u32::MAX;
    parts.dwExtraInfoLength = u32::MAX;

    if unsafe { WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut parts) } == FALSE {
        return Err(win_err("WinHttpCrackUrl"));
    }

    let mut host =
        unsafe { std::slice::from_raw_parts(parts.lpszHostName, parts.dwHostNameLength as usize) }
            .to_vec();
    host.push(0);

    let mut path =
        unsafe { std::slice::from_raw_parts(parts.lpszUrlPath, parts.dwUrlPathLength as usize) }
            .to_vec();
    if parts.dwExtraInfoLength > 0 && !parts.lpszExtraInfo.is_null() {
        let extra = unsafe {
            std::slice::from_raw_parts(parts.lpszExtraInfo, parts.dwExtraInfoLength as usize)
        };
        path.extend_from_slice(extra);
    }
    if path.is_empty() {
        path.push(b'/' as u16);
    }
    path.push(0);

    let host_key = String::from_utf16_lossy(&host[..host.len().saturating_sub(1)]);
    let port = parts.nPort;
    let connect_key = (host_key, port);
    let connect = {
        let mut cache = lock(connects);
        if let Some(h) = cache.remove(&connect_key) {
            h
        } else {
            let h = unsafe { WinHttpConnect(session, host.as_ptr(), port, 0) };
            if h.is_null() {
                return Err(win_err("WinHttpConnect"));
            }
            h
        }
    };

    let method = wide(req.method.as_str());
    let flags = if parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
    let request = unsafe {
        WinHttpOpenRequest(
            connect,
            method.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    };
    if request.is_null() {
        unsafe {
            WinHttpCloseHandle(connect);
        }
        return Err(win_err("WinHttpOpenRequest"));
    }

    let mut disable_features = 0u32;
    if !req.options.follow_redirects {
        disable_features |= WINHTTP_DISABLE_REDIRECTS;
    }
    if !req.options.use_cookies {
        // WinHTTP auto-handles cookies for the session unless disabled.
        disable_features |= WINHTTP_DISABLE_COOKIES;
    }
    if disable_features != 0 {
        unsafe {
            WinHttpSetOption(
                request,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disable_features).cast(),
                std::mem::size_of_val(&disable_features) as u32,
            );
        }
    }

    if insecure_skip_verify {
        let flags = SECURITY_FLAG_IGNORE_UNKNOWN_CA
            | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
            | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
            | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
        unsafe {
            WinHttpSetOption(
                request,
                WINHTTP_OPTION_SECURITY_FLAGS,
                (&raw const flags).cast(),
                std::mem::size_of_val(&flags) as u32,
            );
        }
    }

    let mut header_block = String::new();
    for (name, value) in req.headers.iter() {
        if let Ok(v) = value.to_str() {
            header_block.push_str(name.as_str());
            header_block.push_str(": ");
            header_block.push_str(v);
            header_block.push_str("\r\n");
        }
    }
    // WinHTTP has no URL cache API; Off sends revalidation headers. BestEffort = omit.
    if matches!(caching, CachingBehavior::Off) {
        header_block.push_str("Cache-Control: no-cache\r\nPragma: no-cache\r\n");
    }
    let headers_w = (!header_block.is_empty()).then(|| wide(&header_block));

    let body = request_body(&req).map(|b| b.to_vec()).unwrap_or_default();

    let ctx = Arc::new(TransferCtx {
        connect,
        connect_key: Some(connect_key),
        connect_cache: Some(Arc::clone(connects)),
        request,
        body,
        headers_w,
        body_tx: body_tx.clone(),
        meta_tx: Mutex::new(Some(meta_tx)),
        pool,
        active_read: Mutex::new(None),
        paused: AtomicBool::new(false),
        pending_read: Mutex::new(None),
        finished: AtomicBool::new(false),
    });

    BodyStream::set_pressure_hook_on_sender(&body_tx, {
        let ctx = Arc::clone(&ctx);
        move |p| match p {
            Pressure::High => ctx.paused.store(true, Ordering::Release),
            Pressure::Low => {
                ctx.paused.store(false, Ordering::Release);
                maybe_resume_read(&ctx);
            }
        }
    });

    let prev = unsafe {
        WinHttpSetStatusCallback(request, Some(winhttp_status_callback), CALLBACK_FLAGS, 0)
    };
    if unsafe { std::mem::transmute::<WINHTTP_STATUS_CALLBACK, usize>(prev) } == usize::MAX {
        let err = win_err("WinHttpSetStatusCallback");
        fail_transfer(&ctx, err.clone());
        return Err(err);
    }

    let body_ptr = if ctx.body.is_empty() {
        ptr::null()
    } else {
        ctx.body.as_ptr().cast()
    };
    let body_len = ctx.body.len() as u32;
    let header_ptr = ctx
        .headers_w
        .as_ref()
        .map(|h| h.as_ptr())
        .unwrap_or(ptr::null());
    let header_len = ctx
        .headers_w
        .as_ref()
        .map(|h| (h.len() as u32).saturating_sub(1))
        .unwrap_or(0);

    // One ArcCtx lease: released only in HANDLE_CLOSING (after WinHttpCloseHandle).
    // Pressure hook holds another strong ref for pause/resume.
    let ctx_ptr = ArcCtx::leak(ctx) as usize;

    let send_ok = unsafe {
        WinHttpSendRequest(
            request, header_ptr, header_len, body_ptr, body_len, body_len, ctx_ptr,
        )
    };

    if send_ok == FALSE {
        let code = unsafe { GetLastError() };
        if code != ERROR_IO_PENDING {
            // Do NOT reclaim here — fail_transfer closes handles → HANDLE_CLOSING does.
            // SAFETY: lease still live; HANDLE_CLOSING owns terminal reclaim.
            let ctx = unsafe { ArcCtx::as_ref(ctx_ptr as *const TransferCtx) };
            let err = win_err_code("WinHttpSendRequest", code);
            fail_transfer(ctx, err.clone());
            return Err(err);
        }
    }

    Ok(())
}

fn maybe_resume_read(ctx: &TransferCtx) {
    let avail = lock(&ctx.pending_read).take();
    if let Some(n) = avail {
        if n == 0 {
            finish_ok(ctx);
        } else {
            issue_read(ctx, n);
        }
    }
}

fn issue_query_data(ctx: &TransferCtx) {
    if ctx.finished.load(Ordering::Acquire) {
        return;
    }
    let ok = unsafe { WinHttpQueryDataAvailable(ctx.request, ptr::null_mut()) };
    if ok == FALSE {
        let code = unsafe { GetLastError() };
        if code != ERROR_IO_PENDING {
            fail_transfer(ctx, win_err_code("WinHttpQueryDataAvailable", code));
        }
    }
}

fn issue_read(ctx: &TransferCtx, avail: u32) {
    if ctx.paused.load(Ordering::Acquire) {
        *lock(&ctx.pending_read) = Some(avail);
        return;
    }
    let to_read = (avail as usize).min(CHUNK_SIZE) as u32;
    let mut buf = match ctx.pool.checkout() {
        Some(b) => b,
        None => {
            fail_transfer(ctx, NetError::Io("buffer pool exhausted".into()));
            return;
        }
    };
    let ptr = buf.as_mut_slice().as_mut_ptr();
    *lock(&ctx.active_read) = Some(buf);
    let ok = unsafe { WinHttpReadData(ctx.request, ptr.cast(), to_read, ptr::null_mut()) };
    if ok == FALSE {
        let code = unsafe { GetLastError() };
        if code != ERROR_IO_PENDING {
            let _ = lock(&ctx.active_read).take();
            fail_transfer(ctx, win_err_code("WinHttpReadData", code));
        }
    }
}

fn fail_transfer(ctx: &TransferCtx, err: NetError) {
    if ctx
        .finished
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    fail_meta_and_body(&ctx.meta_tx, &ctx.body_tx, err);
    close_handles(ctx, false);
}

fn finish_ok(ctx: &TransferCtx) {
    if ctx
        .finished
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    ctx.body_tx.close();
    close_handles(ctx, true);
}

fn close_handles(ctx: &TransferCtx, recycle_connect: bool) {
    unsafe {
        if !ctx.request.is_null() {
            WinHttpCloseHandle(ctx.request);
        }
    }
    let connect = ctx.connect;
    if connect.is_null() {
        return;
    }
    if recycle_connect {
        if let (Some(key), Some(cache)) = (ctx.connect_key.clone(), ctx.connect_cache.as_ref()) {
            let mut g = lock(cache);
            if let Some(old) = g.insert(key, connect) {
                if !old.is_null() {
                    unsafe {
                        WinHttpCloseHandle(old);
                    }
                }
            }
            return;
        }
    }
    unsafe {
        WinHttpCloseHandle(connect);
    }
}

unsafe extern "system" fn winhttp_status_callback(
    _h_internet: *mut core::ffi::c_void,
    dw_context: usize,
    dw_internet_status: u32,
    lpv_status_information: *mut core::ffi::c_void,
    dw_status_information_length: u32,
) {
    if dw_context == 0 {
        return;
    }

    if dw_internet_status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: matching ArcCtx::leak from send path; terminal reclaim.
        drop(unsafe { ArcCtx::from_raw(dw_context as *mut TransferCtx) }.reclaim());
        return;
    }

    // SAFETY: lease live until HANDLE_CLOSING; WinHTTP serializes per-request callbacks.
    let ctx = unsafe { ArcCtx::as_ref(dw_context as *const TransferCtx) };

    match dw_internet_status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => {
            let ok = unsafe { WinHttpReceiveResponse(ctx.request, ptr::null_mut()) };
            if ok == FALSE {
                let code = unsafe { GetLastError() };
                if code != ERROR_IO_PENDING {
                    fail_transfer(ctx, win_err_code("WinHttpReceiveResponse", code));
                }
            }
        }
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => match read_headers(ctx.request) {
            Ok(meta) => {
                complete_meta(&ctx.meta_tx, Ok(meta));
                issue_query_data(ctx);
            }
            Err(err) => fail_transfer(ctx, err),
        },
        WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE => {
            let avail = if lpv_status_information.is_null() {
                0u32
            } else {
                unsafe { *(lpv_status_information as *const u32) }
            };
            if avail == 0 {
                finish_ok(ctx);
            } else if ctx.paused.load(Ordering::Acquire) {
                *lock(&ctx.pending_read) = Some(avail);
            } else {
                issue_read(ctx, avail);
            }
        }
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
            let n = dw_status_information_length as usize;
            if n > 0 {
                let chunk = match lock(&ctx.active_read).take() {
                    Some(buf) => buf.freeze(n),
                    None => Bytes::new(),
                };
                ctx.body_tx.push(chunk);
            } else {
                let _ = lock(&ctx.active_read).take();
            }
            issue_query_data(ctx);
        }
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR | WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            fail_transfer(ctx, win_err("WinHTTP request error"));
        }
        _ => {}
    }
}

fn read_headers(request: *mut core::ffi::c_void) -> Result<ResponseMeta, NetError> {
    let mut status_code: u32 = 0;
    let mut status_size = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&raw mut status_code).cast(),
            &mut status_size,
            ptr::null_mut(),
        );
    }
    let headers = query_all_headers(request)?;
    let version = query_http_version(request);
    Ok((status_or_500(status_code as u16), headers, version))
}

fn query_http_version(request: *mut core::ffi::c_void) -> HttpVersion {
    let mut used: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        WinHttpQueryOption(
            request,
            WINHTTP_OPTION_HTTP_PROTOCOL_USED,
            (&raw mut used).cast(),
            &mut size,
        )
    };
    if ok == FALSE {
        return HttpVersion::Unknown;
    }
    if used & WINHTTP_PROTOCOL_FLAG_HTTP3 != 0 {
        HttpVersion::Http3
    } else if used & WINHTTP_PROTOCOL_FLAG_HTTP2 != 0 {
        HttpVersion::Http2
    } else {
        HttpVersion::Http11
    }
}

fn query_all_headers(request: *mut core::ffi::c_void) -> Result<HeaderMap, NetError> {
    let mut size = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
        );
    }
    if size == 0 {
        return Ok(HeaderMap::new());
    }
    let mut buf = vec![0u16; size as usize / 2];
    let mut buf_size = size;
    if unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            ptr::null(),
            buf.as_mut_ptr().cast(),
            &mut buf_size,
            ptr::null_mut(),
        )
    } == FALSE
    {
        return Err(win_err("WinHttpQueryHeaders"));
    }

    let mut headers = HeaderMap::new();
    for line in String::from_utf16_lossy(&buf).lines().skip(1) {
        append_header_line(&mut headers, line);
    }
    Ok(headers)
}

/// Owned WinHTTP `HINTERNET` — closes on drop unless [`WinHttpHandle::into_raw`].
#[repr(transparent)]
struct WinHttpHandle(*mut core::ffi::c_void);

impl WinHttpHandle {
    #[inline]
    fn from_raw(h: *mut core::ffi::c_void) -> Self {
        Self(h)
    }

    #[inline]
    fn as_raw(&self) -> *mut core::ffi::c_void {
        self.0
    }

    #[inline]
    fn is_null(&self) -> bool {
        self.0.is_null()
    }

    #[inline]
    fn into_raw(self) -> *mut core::ffi::c_void {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: exclusive owner of a live HINTERNET.
            unsafe {
                WinHttpCloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct WsHandles {
    session: *mut core::ffi::c_void,
    connect: *mut core::ffi::c_void,
    socket: *mut core::ffi::c_void,
    gate: Mutex<()>,
}

// SAFETY: raw handles only touched while `gate` is held.
unsafe impl Send for WsHandles {}
unsafe impl Sync for WsHandles {}

impl Drop for WsHandles {
    fn drop(&mut self) {
        unsafe {
            if !self.socket.is_null() {
                let _ = WinHttpWebSocketClose(self.socket, 1000, ptr::null(), 0);
                WinHttpCloseHandle(self.socket);
                self.socket = ptr::null_mut();
            }
            if !self.connect.is_null() {
                WinHttpCloseHandle(self.connect);
                self.connect = ptr::null_mut();
            }
            if !self.session.is_null() {
                WinHttpCloseHandle(self.session);
                self.session = ptr::null_mut();
            }
        }
    }
}

/// Sync WinHTTP WebSocket — one dedicated worker per connection (not per frame).
enum WsCmd {
    Send {
        buf: Bytes,
        ty: i32,
        reply: OneshotSender<()>,
    },
    Recv {
        reply: OneshotSender<WsMessage>,
    },
    Close {
        code: u16,
        reason: Vec<u8>,
        reply: OneshotSender<()>,
    },
    Shutdown,
}

pub struct PlatformWebSocket {
    cmd_tx: std::sync::mpsc::Sender<WsCmd>,
}

impl PlatformWebSocket {
    fn spawn_worker(inner: WsHandles, network_qos: qos::Qos, pool: BufferPool) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<WsCmd>();
        let _ = thread::Builder::new()
            .name("net-winhttp-ws".into())
            .qos(network_qos)
            .spawn(move || {
                let inner = inner;
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WsCmd::Shutdown => break,
                        WsCmd::Send { buf, ty, reply } => {
                            reply.complete(ws_send_handles(&inner, &buf, ty));
                        }
                        WsCmd::Recv { reply } => {
                            reply.complete(ws_recv_handles(&inner, &pool));
                        }
                        WsCmd::Close {
                            code,
                            reason,
                            reply,
                        } => {
                            reply.complete(ws_close_handles(&inner, code, &reason));
                        }
                    }
                }
            });
        Self { cmd_tx }
    }

    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (buf, ty) = match message {
            WsMessage::Text(b) => (b, WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE),
            WsMessage::Binary(b) => (b, WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE),
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                return self.close(code, &reason).await;
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Protocol(
                    "winhttp: use close/text/binary (ping via OS keepalive)".into(),
                ));
            }
        };
        let (tx, rx) = Oneshot::channel();
        self.cmd_tx
            .send(WsCmd::Send { buf, ty, reply: tx })
            .map_err(|_| NetError::Io("ws worker stopped".into()))?;
        rx.await
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        let (tx, rx) = Oneshot::channel();
        self.cmd_tx
            .send(WsCmd::Recv { reply: tx })
            .map_err(|_| NetError::Io("ws worker stopped".into()))?;
        rx.await
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let (tx, rx) = Oneshot::channel();
        self.cmd_tx
            .send(WsCmd::Close {
                code,
                reason: reason.as_bytes().to_vec(),
                reply: tx,
            })
            .map_err(|_| NetError::Io("ws worker stopped".into()))?;
        rx.await
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WsCmd::Shutdown);
    }
}

fn ws_send_handles(inner: &WsHandles, buf: &[u8], ty: i32) -> Result<(), NetError> {
    let _g = lock(&inner.gate);
    let code = unsafe {
        WinHttpWebSocketSend(
            inner.socket,
            ty,
            if buf.is_empty() {
                ptr::null()
            } else {
                buf.as_ptr().cast()
            },
            buf.len() as u32,
        )
    };
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win_err_code("WinHttpWebSocketSend", code))
    }
}

fn ws_recv_handles(inner: &WsHandles, pool: &BufferPool) -> Result<WsMessage, NetError> {
    let _g = lock(&inner.gate);
    let mut buf = vec![0u8; 64 * 1024];
    let mut assembled = Vec::new();
    let mut msg_ty = WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE;
    loop {
        let mut read = 0u32;
        let mut ty = 0i32;
        let code = unsafe {
            WinHttpWebSocketReceive(
                inner.socket,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
                &mut ty,
            )
        };
        if code != ERROR_SUCCESS {
            return Err(win_err_code("WinHttpWebSocketReceive", code));
        }
        match ty {
            WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE => {
                let mut status = 0u16;
                let mut reason = [0u8; 123];
                let mut reason_len = 0u32;
                let _ = unsafe {
                    WinHttpWebSocketQueryCloseStatus(
                        inner.socket,
                        &mut status,
                        reason.as_mut_ptr().cast(),
                        reason.len() as u32,
                        &mut reason_len,
                    )
                };
                let why = String::from_utf8_lossy(&reason[..reason_len as usize]).into_owned();
                return Ok(WsMessage::Close(Some((status, why))));
            }
            WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE
            | WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE => {
                if assembled.is_empty() {
                    msg_ty = if ty == WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE {
                        WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE
                    } else {
                        WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE
                    };
                }
                assembled.extend_from_slice(&buf[..read as usize]);
            }
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE
            | WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE => {
                if assembled.is_empty() {
                    let bytes = pool.copy_from(&buf[..read as usize]);
                    return Ok(if ty == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE {
                        WsMessage::Text(bytes)
                    } else {
                        WsMessage::Binary(bytes)
                    });
                }
                assembled.extend_from_slice(&buf[..read as usize]);
                let bytes = pool.copy_from(&assembled);
                return Ok(if msg_ty == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE {
                    WsMessage::Text(bytes)
                } else {
                    WsMessage::Binary(bytes)
                });
            }
            _ => {
                if read == 0 {
                    continue;
                }
                assembled.extend_from_slice(&buf[..read as usize]);
            }
        }
    }
}

fn ws_close_handles(inner: &WsHandles, code: u16, reason: &[u8]) -> Result<(), NetError> {
    let _g = lock(&inner.gate);
    let rc = unsafe {
        WinHttpWebSocketClose(
            inner.socket,
            code,
            if reason.is_empty() {
                ptr::null()
            } else {
                reason.as_ptr().cast()
            },
            reason.len() as u32,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win_err_code("WinHttpWebSocketClose", rc))
    }
}

fn ws_connect_blocking(
    req: Request,
    insecure_skip_verify: bool,
    network_qos: qos::Qos,
) -> Result<WsConnection, NetError> {
    let agent = wide(crate::DEFAULT_USER_AGENT);
    let session = WinHttpHandle::from_raw(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0, // sync — simpler for WebSocket send/recv
        )
    });
    if session.is_null() {
        return Err(win_err("WinHttpOpen(ws)"));
    }

    let url = wide(&req.url);
    let mut parts = unsafe { std::mem::zeroed::<URL_COMPONENTS>() };
    parts.dwStructSize = std::mem::size_of::<URL_COMPONENTS>() as u32;
    parts.dwSchemeLength = u32::MAX;
    parts.dwHostNameLength = u32::MAX;
    parts.dwUrlPathLength = u32::MAX;
    parts.dwExtraInfoLength = u32::MAX;
    if unsafe { WinHttpCrackUrl(url.as_ptr(), 0, 0, &mut parts) } == FALSE {
        return Err(win_err("WinHttpCrackUrl(ws)"));
    }

    let mut host =
        unsafe { std::slice::from_raw_parts(parts.lpszHostName, parts.dwHostNameLength as usize) }
            .to_vec();
    host.push(0);
    let mut path =
        unsafe { std::slice::from_raw_parts(parts.lpszUrlPath, parts.dwUrlPathLength as usize) }
            .to_vec();
    if parts.dwExtraInfoLength > 0 && !parts.lpszExtraInfo.is_null() {
        let extra = unsafe {
            std::slice::from_raw_parts(parts.lpszExtraInfo, parts.dwExtraInfoLength as usize)
        };
        path.extend_from_slice(extra);
    }
    if path.is_empty() {
        path.push(b'/' as u16);
    }
    path.push(0);

    let connect = WinHttpHandle::from_raw(unsafe {
        WinHttpConnect(session.as_raw(), host.as_ptr(), parts.nPort, 0)
    });
    if connect.is_null() {
        return Err(win_err("WinHttpConnect(ws)"));
    }

    let flags = if parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS {
        WINHTTP_FLAG_SECURE
    } else {
        0
    };
    let method = wide("GET");
    let request = WinHttpHandle::from_raw(unsafe {
        WinHttpOpenRequest(
            connect.as_raw(),
            method.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    });
    if request.is_null() {
        return Err(win_err("WinHttpOpenRequest(ws)"));
    }

    if insecure_skip_verify {
        let sec = SECURITY_FLAG_IGNORE_UNKNOWN_CA
            | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
            | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
            | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
        unsafe {
            WinHttpSetOption(
                request.as_raw(),
                WINHTTP_OPTION_SECURITY_FLAGS,
                (&raw const sec).cast(),
                std::mem::size_of_val(&sec) as u32,
            );
        }
    }

    if unsafe {
        WinHttpSetOption(
            request.as_raw(),
            WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET,
            ptr::null(),
            0,
        )
    } == FALSE
    {
        return Err(win_err("WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET"));
    }

    let mut header_block = String::new();
    for (name, value) in req.headers.iter() {
        if let Ok(v) = value.to_str() {
            header_block.push_str(name.as_str());
            header_block.push_str(": ");
            header_block.push_str(v);
            header_block.push_str("\r\n");
        }
    }
    let headers_w = (!header_block.is_empty()).then(|| wide(&header_block));
    let header_ptr = headers_w
        .as_ref()
        .map(|h| h.as_ptr())
        .unwrap_or(ptr::null());
    let header_len = headers_w
        .as_ref()
        .map(|h| (h.len() as u32).saturating_sub(1))
        .unwrap_or(0);

    if unsafe {
        WinHttpSendRequest(
            request.as_raw(),
            header_ptr,
            header_len,
            ptr::null(),
            0,
            0,
            0,
        )
    } == FALSE
    {
        return Err(win_err("WinHttpSendRequest(ws)"));
    }
    if unsafe { WinHttpReceiveResponse(request.as_raw(), ptr::null_mut()) } == FALSE {
        return Err(win_err("WinHttpReceiveResponse(ws)"));
    }

    let mut status = 0u32;
    let mut status_size = std::mem::size_of_val(&status) as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.as_raw(),
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&raw mut status).cast(),
            &mut status_size,
            ptr::null_mut(),
        );
    }
    if status != 101 {
        return Err(NetError::Protocol(format!(
            "websocket upgrade expected 101, got {status}"
        )));
    }

    let socket = unsafe { WinHttpWebSocketCompleteUpgrade(request.as_raw(), 0) };
    if socket.is_null() {
        // Failure: request still owned — WinHttpHandle::Drop closes it.
        return Err(win_err("WinHttpWebSocketCompleteUpgrade"));
    }
    // Success: CompleteUpgrade closes the HTTP request handle — detach without CloseHandle.
    let _ = request.into_raw();

    Ok(WsConnection::new(PlatformWebSocket::spawn_worker(
        WsHandles {
            session: session.into_raw(),
            connect: connect.into_raw(),
            socket,
            gate: Mutex::new(()),
        },
        network_qos,
        BufferPool::with_capacity(2),
    )))
}
