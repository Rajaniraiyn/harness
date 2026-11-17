//! libcurl (`dlopen`) multi reactor + [`lease::BoxCtx`] (PRIVATE reclaim).
#![allow(clippy::undocumented_unsafe_blocks)]
#![allow(clippy::multiple_unsafe_ops_per_block)]

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use lease::BoxCtx;
use libloading::Library;
use qos::BuilderExt;

use crate::buffer::BufferPool;
use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, ProxyOptions};
use crate::reactor::{BodyStream, ChunkSender, Pressure, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, append_header_line, complete_meta, fail_meta_and_body,
    lock, request_body, status_or_500,
};
use crate::ws::{WsConnection, WsMessage};

type CurlCode = c_int;
type CurlEasy = *mut c_void;
type CurlMulti = *mut c_void;
type CurlShare = *mut c_void;
type SetOptLong = unsafe extern "C" fn(CurlEasy, c_int, c_long) -> CurlCode;
type SetOptPtr = unsafe extern "C" fn(CurlEasy, c_int, *const c_void) -> CurlCode;
type GetInfoLong = unsafe extern "C" fn(CurlEasy, c_int, *mut c_long) -> CurlCode;
type MultiSetOptLong = unsafe extern "C" fn(CurlMulti, c_int, c_long) -> CurlCode;
type ShareSetOptLong = unsafe extern "C" fn(CurlShare, c_int, c_long) -> CurlCode;

const CURLOPT_URL: c_int = 10002;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_CUSTOMREQUEST: c_int = 10036;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_POSTFIELDS: c_int = 10015;
const CURLOPT_POSTFIELDSIZE_LARGE: c_int = 30020;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_ACCEPT_ENCODING: c_int = 10102;
const CURLOPT_SHARE: c_int = 10100;
const CURLOPT_PRIVATE: c_int = 10103;
const CURLOPT_HTTP_VERSION: c_int = 84;
const CURLOPT_TCP_KEEPALIVE: c_int = 213;
const CURLOPT_FORBID_REUSE: c_int = 75;
const CURLOPT_SSL_VERIFYPEER: c_int = 64;
const CURLOPT_SSL_VERIFYHOST: c_int = 81;
const CURLOPT_PROXY: c_int = 10004;
const CURLOPT_NOPROXY: c_int = 10177;
const CURLOPT_PROXYTYPE: c_int = 101;
const CURLOPT_CONNECT_ONLY: c_int = 141;
/// Empty string enables the in-memory cookie engine (native jar for this easy).
const CURLOPT_COOKIEFILE: c_int = 10031;
const CURLPROXY_HTTP: c_long = 0;

const CURLWS_TEXT: u32 = 1;
const CURLWS_BINARY: u32 = 2;
const CURLWS_CLOSE: u32 = 8;

#[repr(C)]
struct CurlWsFrame {
    age: c_int,
    flags: c_int,
    offset: i64,
    bytesleft: i64,
    len: usize,
}

type WsSendFn =
    unsafe extern "C" fn(CurlEasy, *const c_void, usize, *mut usize, i64, u32) -> CurlCode;
type WsRecvFn = unsafe extern "C" fn(
    CurlEasy,
    *mut c_void,
    usize,
    *mut usize,
    *mut *const CurlWsFrame,
) -> CurlCode;
type EasyPerformFn = unsafe extern "C" fn(CurlEasy) -> CurlCode;

const CURLINFO_RESPONSE_CODE: c_int = 0x200002;
const CURLINFO_HTTP_VERSION: c_int = 0x200000 + 46;
const CURLINFO_PRIVATE: c_int = 0x100000 + 21;

const CURL_HTTP_VERSION_NONE: c_long = 0;
const CURL_HTTP_VERSION_1_1: c_long = 2;
const CURL_HTTP_VERSION_2TLS: c_long = 4;
const CURL_HTTP_VERSION_3: c_long = 30;

const CURL_WRITEFUNC_PAUSE: usize = 0x1000_0001;
const CURLPAUSE_RECV_CONT: c_int = 0;

const CURLSHOPT_SHARE: c_int = 1;
const CURL_LOCK_DATA_COOKIE: c_long = 2;
const CURL_LOCK_DATA_DNS: c_long = 3;
const CURL_LOCK_DATA_SSL_SESSION: c_long = 4;
const CURL_LOCK_DATA_CONNECT: c_long = 5;

const CURLMOPT_MAXCONNECTS: c_int = 6;
const CURLMSG_DONE: c_int = 1;

#[repr(C)]
struct CurlMsg {
    msg: c_int,
    easy_handle: CurlEasy,
    data: *mut c_void,
}

struct CurlApi {
    _lib: Library,
    easy_init: unsafe extern "C" fn() -> CurlEasy,
    easy_cleanup: unsafe extern "C" fn(CurlEasy),
    easy_reset: unsafe extern "C" fn(CurlEasy),
    easy_pause: unsafe extern "C" fn(CurlEasy, c_int) -> CurlCode,
    setopt_long: SetOptLong,
    setopt_ptr: SetOptPtr,
    getinfo_long: GetInfoLong,
    getinfo_ptr: unsafe extern "C" fn(CurlEasy, c_int, *mut *mut c_void) -> CurlCode,
    easy_strerror: unsafe extern "C" fn(CurlCode) -> *const c_char,
    slist_append: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    slist_free_all: unsafe extern "C" fn(*mut c_void),
    multi_init: unsafe extern "C" fn() -> CurlMulti,
    multi_cleanup: unsafe extern "C" fn(CurlMulti) -> CurlCode,
    multi_add: unsafe extern "C" fn(CurlMulti, CurlEasy) -> CurlCode,
    multi_remove: unsafe extern "C" fn(CurlMulti, CurlEasy) -> CurlCode,
    multi_perform: unsafe extern "C" fn(CurlMulti, *mut c_int) -> CurlCode,
    multi_info_read: unsafe extern "C" fn(CurlMulti, *mut c_int) -> *mut CurlMsg,
    multi_poll: unsafe extern "C" fn(CurlMulti, *mut c_void, u32, c_int, *mut c_int) -> CurlCode,
    multi_wakeup: unsafe extern "C" fn(CurlMulti) -> CurlCode,
    multi_setopt_long: MultiSetOptLong,
    share_init: unsafe extern "C" fn() -> CurlShare,
    share_cleanup: unsafe extern "C" fn(CurlShare) -> CurlCode,
    share_setopt_long: ShareSetOptLong,
    /// libcurl ≥ 7.86 — `None` if the distro curl lacks WebSocket.
    easy_perform: Option<EasyPerformFn>,
    ws_send: Option<WsSendFn>,
    ws_recv: Option<WsRecvFn>,
}

fn curl() -> Result<&'static CurlApi, NetError> {
    static API: OnceLock<Result<CurlApi, NetError>> = OnceLock::new();
    match API.get_or_init(load_curl) {
        Ok(api) => Ok(api),
        Err(err) => Err(err.clone()),
    }
}

fn load_curl() -> Result<CurlApi, NetError> {
    let lib = unsafe {
        Library::new("libcurl.so.4")
            .or_else(|_| Library::new("libcurl.so"))
            .map_err(|e| NetError::Io(format!("dlopen libcurl: {e}")))?
    };

    unsafe {
        let setopt = lib
            .get::<SetOptPtr>(b"curl_easy_setopt\0")
            .map_err(|e| NetError::Io(e.to_string()))?;
        let setopt_long: SetOptLong = std::mem::transmute(*setopt);
        let getinfo = lib
            .get::<GetInfoLong>(b"curl_easy_getinfo\0")
            .map_err(|e| NetError::Io(e.to_string()))?;
        let multi_setopt = lib
            .get::<unsafe extern "C" fn(CurlMulti, c_int, *const c_void) -> CurlCode>(
                b"curl_multi_setopt\0",
            )
            .map_err(|e| NetError::Io(e.to_string()))?;
        let multi_setopt_long: MultiSetOptLong = std::mem::transmute(*multi_setopt);
        let share_setopt = lib
            .get::<unsafe extern "C" fn(CurlShare, c_int, *const c_void) -> CurlCode>(
                b"curl_share_setopt\0",
            )
            .map_err(|e| NetError::Io(e.to_string()))?;
        let share_setopt_long: ShareSetOptLong = std::mem::transmute(*share_setopt);

        Ok(CurlApi {
            easy_init: *lib
                .get(b"curl_easy_init\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            easy_cleanup: *lib
                .get(b"curl_easy_cleanup\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            easy_reset: *lib
                .get(b"curl_easy_reset\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            easy_pause: *lib
                .get(b"curl_easy_pause\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            setopt_long,
            setopt_ptr: *setopt,
            getinfo_long: *getinfo,
            getinfo_ptr: std::mem::transmute(*getinfo),
            easy_strerror: *lib
                .get(b"curl_easy_strerror\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            slist_append: *lib
                .get(b"curl_slist_append\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            slist_free_all: *lib
                .get(b"curl_slist_free_all\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_init: *lib
                .get(b"curl_multi_init\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_cleanup: *lib
                .get(b"curl_multi_cleanup\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_add: *lib
                .get(b"curl_multi_add_handle\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_remove: *lib
                .get(b"curl_multi_remove_handle\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_perform: *lib
                .get(b"curl_multi_perform\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_info_read: *lib
                .get(b"curl_multi_info_read\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_poll: *lib
                .get(b"curl_multi_poll\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_wakeup: *lib
                .get(b"curl_multi_wakeup\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            multi_setopt_long,
            share_init: *lib
                .get(b"curl_share_init\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            share_cleanup: *lib
                .get(b"curl_share_cleanup\0")
                .map_err(|e| NetError::Io(e.to_string()))?,
            share_setopt_long,
            easy_perform: lib.get(b"curl_easy_perform\0").ok().map(|s| *s),
            ws_send: lib.get(b"curl_ws_send\0").ok().map(|s| *s),
            ws_recv: lib.get(b"curl_ws_recv\0").ok().map(|s| *s),
            _lib: lib,
        })
    }
}

enum Cmd {
    Start(Box<Transfer>),
    Shutdown,
}

/// Shared with the BodyStream pressure hook; invalidated when the transfer finishes.
struct PauseCtrl {
    easy: AtomicPtr<c_void>,
    paused: AtomicBool,
    alive: AtomicBool,
}

struct Transfer {
    /// Null once handed to recycle / cleanup (so [`Drop`] is a no-op).
    easy: CurlEasy,
    _url: CString,
    _method: CString,
    _header_bufs: Vec<CString>,
    /// Kept alive for CURLOPT_PROXY / CURLOPT_NOPROXY pointers.
    _proxy: Option<CString>,
    _noproxy: Option<CString>,
    /// Null once freed (so [`Drop`] is a no-op).
    slist: *mut c_void,
    body: Option<Bytes>,
    body_tx: ChunkSender,
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    headers: Mutex<HeaderMap>,
    status: Mutex<Option<StatusCode>>,
    headers_done: AtomicBool,
    pause: Arc<PauseCtrl>,
    pool: BufferPool,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        // Error / send-queue paths: free OS resources the reactor never took.
        let Ok(api) = curl() else {
            return;
        };
        if !self.slist.is_null() {
            unsafe {
                (api.slist_free_all)(self.slist);
            }
            self.slist = ptr::null_mut();
        }
        if !self.easy.is_null() {
            unsafe {
                (api.easy_cleanup)(self.easy);
            }
            self.easy = ptr::null_mut();
        }
    }
}

struct ReactorState {
    api: &'static CurlApi,
    multi: CurlMulti,
    share: CurlShare,
    freelist: Arc<Mutex<Vec<CurlEasy>>>,
    /// Easies currently on `multi` (PRIVATE → [`BoxCtx`] lease).
    active: Vec<CurlEasy>,
}

// SAFETY: multi/share are used only on the reactor thread after move.
unsafe impl Send for ReactorState {}

// SAFETY: Transfer is handed to the reactor thread; curl callbacks run there.
unsafe impl Send for Transfer {}

struct CurlRuntime {
    cmd_tx: Sender<Cmd>,
    multi: CurlMulti,
    freelist: Arc<Mutex<Vec<CurlEasy>>>,
    share: CurlShare,
    thread: Option<JoinHandle<()>>,
}

/// Lazy curl multi + reactor — cold `Client::new` does not start a thread.
pub struct PlatformClient {
    limits: StreamLimits,
    http_version: HttpVersionPref,
    tcp_keepalive: bool,
    insecure_skip_verify: bool,
    use_cookies: bool,
    max_connects: Option<u32>,
    proxy: ProxyOptions,
    pool: BufferPool,
    caching: crate::options::CachingBehavior,
    network_qos: qos::Qos,
    runtime: Mutex<Option<CurlRuntime>>,
}

// SAFETY: handles are only driven via the reactor channel / documented curl thread rules.
unsafe impl Send for PlatformClient {}
unsafe impl Sync for PlatformClient {}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        // Probe dlopen only — defer multi/share/reactor until first I/O.
        let _ = curl()?;
        Ok(Self {
            limits: StreamLimits::from(options),
            http_version: options.http_version,
            tcp_keepalive: options.tcp_keepalive,
            insecure_skip_verify: options.insecure_skip_verify,
            use_cookies: options.use_cookies,
            max_connects: options.max_connects,
            proxy: options.proxy.clone(),
            pool: BufferPool::with_capacity(4),
            caching: options.caching,
            network_qos: options.network_qos,
            runtime: Mutex::new(None),
        })
    }

    fn ensure_runtime(&self) -> Result<(), NetError> {
        let mut slot = lock(&self.runtime);
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(self.start_runtime()?);
        Ok(())
    }

    fn start_runtime(&self) -> Result<CurlRuntime, NetError> {
        let api = curl()?;
        let multi = unsafe { (api.multi_init)() };
        if multi.is_null() {
            return Err(NetError::Io("curl_multi_init failed".into()));
        }
        let share = unsafe { (api.share_init)() };
        if share.is_null() {
            unsafe {
                (api.multi_cleanup)(multi);
            }
            return Err(NetError::Io("curl_share_init failed".into()));
        }

        unsafe {
            let _ = (api.share_setopt_long)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_DNS);
            let _ = (api.share_setopt_long)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_SSL_SESSION);
            let _ = (api.share_setopt_long)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_CONNECT);
            if self.use_cookies {
                let _ = (api.share_setopt_long)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_COOKIE);
            }
            if let Some(n) = self.max_connects {
                let _ = (api.multi_setopt_long)(multi, CURLMOPT_MAXCONNECTS, n as c_long);
            }
        }

        let freelist = Arc::new(Mutex::new(Vec::with_capacity(8)));
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let state = ReactorState {
            api,
            multi,
            share,
            freelist: Arc::clone(&freelist),
            active: Vec::new(),
        };

        let thread = thread::Builder::new()
            .name("net-curl-multi".into())
            .qos(self.network_qos)
            .spawn(move || reactor_loop(state, cmd_rx))
            .map_err(|e| NetError::Io(e.to_string()))?;

        Ok(CurlRuntime {
            cmd_tx,
            multi,
            freelist,
            share,
            thread: Some(thread),
        })
    }

    fn checkout_easy(freelist: &Mutex<Vec<CurlEasy>>, api: &CurlApi) -> Result<CurlEasy, NetError> {
        if let Some(easy) = lock(freelist).pop() {
            unsafe {
                (api.easy_reset)(easy);
            }
            return Ok(easy);
        }
        let easy = unsafe { (api.easy_init)() };
        if easy.is_null() {
            return Err(NetError::Io("curl_easy_init failed".into()));
        }
        Ok(easy)
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        self.ensure_runtime()?;
        let api = curl()?;
        let (body_tx, body_rx) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();

        let (cmd_tx, multi, share, freelist) = {
            let g = lock(&self.runtime);
            let rt = g.as_ref().expect("runtime after ensure");
            (
                rt.cmd_tx.clone(),
                rt.multi,
                rt.share,
                Arc::clone(&rt.freelist),
            )
        };

        let easy = Self::checkout_easy(&freelist, api)?;
        let transfer = prepare_transfer(
            api,
            easy,
            req,
            body_tx,
            meta_tx,
            share,
            self.http_version,
            self.tcp_keepalive,
            self.insecure_skip_verify,
            &self.proxy,
            self.pool.clone(),
            self.caching,
        )?;

        cmd_tx
            .send(Cmd::Start(transfer))
            .map_err(|_| NetError::Io("curl reactor stopped".into()))?;
        unsafe {
            let _ = (api.multi_wakeup)(multi);
        }

        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body: body_rx,
        })
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        // WS uses its own easy handle; still probe curl, no multi reactor required.
        let _ = curl()?;
        let insecure = self.insecure_skip_verify;
        let proxy = self.proxy.clone();
        let (tx, rx) = Oneshot::channel();
        let qos = self.network_qos;
        thread::Builder::new()
            .name("net-curl-ws".into())
            .qos(qos)
            .spawn(move || tx.complete(ws_connect_blocking(req, insecure, &proxy, qos)))
            .map_err(|e| NetError::Io(format!("spawn ws: {e}")))?;
        rx.await
    }
}

impl Drop for PlatformClient {
    fn drop(&mut self) {
        let Some(mut rt) = self.runtime.get_mut().ok().and_then(|s| s.take()) else {
            return;
        };
        let _ = rt.cmd_tx.send(Cmd::Shutdown);
        if let Ok(api) = curl() {
            unsafe {
                let _ = (api.multi_wakeup)(rt.multi);
            }
        }
        if let Some(t) = rt.thread.take() {
            let _ = t.join();
        }
    }
}

fn prepare_transfer(
    api: &CurlApi,
    easy: CurlEasy,
    req: Request,
    body_tx: ChunkSender,
    meta_tx: OneshotSender<ResponseMeta>,
    share: CurlShare,
    http_version: HttpVersionPref,
    tcp_keepalive: bool,
    insecure_skip_verify: bool,
    proxy: &ProxyOptions,
    pool: BufferPool,
    caching: crate::options::CachingBehavior,
) -> Result<Box<Transfer>, NetError> {
    let url =
        CString::new(req.url.as_str()).map_err(|_| NetError::Invalid("url contains NUL".into()))?;
    let method = CString::new(req.method.as_str())
        .map_err(|_| NetError::Invalid("method contains NUL".into()))?;

    let mut slist = ptr::null_mut();
    let mut header_bufs = Vec::new();
    for (name, value) in req.headers.iter() {
        let Ok(v) = value.to_str() else { continue };
        let line = CString::new(format!("{name}: {v}"))
            .map_err(|_| NetError::Invalid("header contains NUL".into()))?;
        unsafe {
            slist = (api.slist_append)(slist, line.as_ptr());
        }
        header_bufs.push(line);
    }
    // libcurl has no URL cache; Off forces revalidation headers. BestEffort = omit (server/CDN).
    if matches!(caching, crate::options::CachingBehavior::Off) {
        for h in ["Cache-Control: no-cache", "Pragma: no-cache"] {
            let line = CString::new(h).expect("static");
            unsafe {
                slist = (api.slist_append)(slist, line.as_ptr());
            }
            header_bufs.push(line);
        }
    }

    let (proxy_c, noproxy_c) = match proxy {
        ProxyOptions::Custom {
            http,
            https,
            bypass,
        } => {
            let p = https
                .as_deref()
                .or(http.as_deref())
                .map(|s| {
                    CString::new(s).map_err(|_| NetError::Invalid("proxy contains NUL".into()))
                })
                .transpose()?;
            let b = bypass
                .as_deref()
                .map(|s| {
                    CString::new(s).map_err(|_| NetError::Invalid("bypass contains NUL".into()))
                })
                .transpose()?;
            (p, b)
        }
        _ => (None, None),
    };

    let body = request_body(&req).cloned();
    let pause = Arc::new(PauseCtrl {
        easy: AtomicPtr::new(easy),
        paused: AtomicBool::new(false),
        alive: AtomicBool::new(true),
    });

    let mut transfer = Box::new(Transfer {
        easy,
        _url: url,
        _method: method,
        _header_bufs: header_bufs,
        _proxy: proxy_c,
        _noproxy: noproxy_c,
        slist,
        body,
        body_tx: body_tx.clone(),
        meta_tx: Mutex::new(Some(meta_tx)),
        headers: Mutex::new(HeaderMap::new()),
        status: Mutex::new(None),
        headers_done: AtomicBool::new(false),
        pause: Arc::clone(&pause),
        pool,
    });

    BodyStream::set_pressure_hook_on_sender(&body_tx, {
        let pause = Arc::clone(&pause);
        move |p| match p {
            Pressure::High => pause.paused.store(true, Ordering::Release),
            Pressure::Low => {
                pause.paused.store(false, Ordering::Release);
                if !pause.alive.load(Ordering::Acquire) {
                    return;
                }
                let easy = pause.easy.load(Ordering::Acquire);
                if easy.is_null() {
                    return;
                }
                if let Ok(api) = curl() {
                    unsafe {
                        let _ = (api.easy_pause)(easy, CURLPAUSE_RECV_CONT);
                    }
                }
            }
        }
    });

    let raw = transfer.as_mut() as *mut Transfer;
    let ver = match http_version {
        HttpVersionPref::Auto => CURL_HTTP_VERSION_NONE,
        HttpVersionPref::Http1 => CURL_HTTP_VERSION_1_1,
        HttpVersionPref::Http2 => CURL_HTTP_VERSION_2TLS,
        HttpVersionPref::Http3 => CURL_HTTP_VERSION_3,
    };

    unsafe {
        check(
            api,
            (api.setopt_ptr)(easy, CURLOPT_URL, transfer._url.as_ptr().cast()),
        )?;
        check(
            api,
            (api.setopt_ptr)(
                easy,
                CURLOPT_CUSTOMREQUEST,
                transfer._method.as_ptr().cast(),
            ),
        )?;
        check(
            api,
            (api.setopt_long)(
                easy,
                CURLOPT_FOLLOWLOCATION,
                if req.options.follow_redirects { 1 } else { 0 },
            ),
        )?;
        if req.options.forbid_reuse {
            check(api, (api.setopt_long)(easy, CURLOPT_FORBID_REUSE, 1))?;
        }
        check(
            api,
            (api.setopt_long)(
                easy,
                CURLOPT_TCP_KEEPALIVE,
                if tcp_keepalive { 1 } else { 0 },
            ),
        )?;
        check(api, (api.setopt_long)(easy, CURLOPT_HTTP_VERSION, ver))?;
        check(
            api,
            (api.setopt_ptr)(easy, CURLOPT_WRITEFUNCTION, write_cb as *const c_void),
        )?;
        check(api, (api.setopt_ptr)(easy, CURLOPT_WRITEDATA, raw.cast()))?;
        check(
            api,
            (api.setopt_ptr)(easy, CURLOPT_HEADERFUNCTION, header_cb as *const c_void),
        )?;
        check(api, (api.setopt_ptr)(easy, CURLOPT_HEADERDATA, raw.cast()))?;
        check(
            api,
            (api.setopt_ptr)(easy, CURLOPT_HTTPHEADER, transfer.slist),
        )?;
        check(
            api,
            (api.setopt_ptr)(easy, CURLOPT_ACCEPT_ENCODING, c"".as_ptr().cast()),
        )?;
        check(api, (api.setopt_ptr)(easy, CURLOPT_PRIVATE, raw.cast()))?;
        check(api, (api.setopt_ptr)(easy, CURLOPT_SHARE, share))?;
        // Empty COOKIEFILE enables curl's in-memory cookie engine (no disk jar).
        if req.options.use_cookies {
            check(
                api,
                (api.setopt_ptr)(easy, CURLOPT_COOKIEFILE, c"".as_ptr().cast()),
            )?;
        }

        if insecure_skip_verify {
            check(api, (api.setopt_long)(easy, CURLOPT_SSL_VERIFYPEER, 0))?;
            check(api, (api.setopt_long)(easy, CURLOPT_SSL_VERIFYHOST, 0))?;
        }

        match proxy {
            ProxyOptions::None => {
                // Empty proxy disables env inheritance for this easy handle.
                check(
                    api,
                    (api.setopt_ptr)(easy, CURLOPT_PROXY, c"".as_ptr().cast()),
                )?;
            }
            ProxyOptions::System => {}
            ProxyOptions::Custom { .. } => {
                if let Some(proxy_c) = &transfer._proxy {
                    check(
                        api,
                        (api.setopt_long)(easy, CURLOPT_PROXYTYPE, CURLPROXY_HTTP),
                    )?;
                    check(
                        api,
                        (api.setopt_ptr)(easy, CURLOPT_PROXY, proxy_c.as_ptr().cast()),
                    )?;
                }
                if let Some(noproxy) = &transfer._noproxy {
                    check(
                        api,
                        (api.setopt_ptr)(easy, CURLOPT_NOPROXY, noproxy.as_ptr().cast()),
                    )?;
                }
            }
        }

        if let Some(body) = &transfer.body {
            check(
                api,
                (api.setopt_ptr)(easy, CURLOPT_POSTFIELDS, body.as_ptr().cast()),
            )?;
            check(
                api,
                (api.setopt_long)(easy, CURLOPT_POSTFIELDSIZE_LARGE, body.len() as c_long),
            )?;
        }

        if let Some(timeout) = req.options.timeout {
            check(
                api,
                (api.setopt_long)(easy, CURLOPT_TIMEOUT_MS, timeout.as_millis() as c_long),
            )?;
        }
    }

    Ok(transfer)
}

/// curl `CURLE_ABORTED_BY_CALLBACK` — used when shutting down in-flight transfers.
const CURLE_ABORTED_BY_CALLBACK: CurlCode = 42;

fn reactor_loop(mut state: ReactorState, cmd_rx: Receiver<Cmd>) {
    let api = state.api;
    let mut running = 0i32;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Cmd::Shutdown => {
                    shutdown_reactor(&mut state);
                    return;
                }
                Cmd::Start(transfer) => {
                    let easy = transfer.easy;
                    // BoxCtx lease until CURLMSG_DONE recovers via PRIVATE.
                    let raw = BoxCtx::leak(transfer);
                    let add = unsafe { (api.multi_add)(state.multi, easy) };
                    if add != 0 {
                        // SAFETY: matching BoxCtx::leak; multi_add failed so we reclaim.
                        let mut transfer = unsafe { BoxCtx::from_raw(raw) }.reclaim();
                        fail_meta_and_body(
                            &transfer.meta_tx,
                            &transfer.body_tx,
                            curl_err(api, add),
                        );
                        if !transfer.slist.is_null() {
                            unsafe {
                                (api.slist_free_all)(transfer.slist);
                            }
                            transfer.slist = ptr::null_mut();
                        }
                        let easy = transfer.easy;
                        transfer.easy = ptr::null_mut();
                        drop(transfer);
                        recycle_easy(&state, easy);
                    } else {
                        state.active.push(easy);
                    }
                }
            }
        }

        unsafe {
            let _ = (api.multi_perform)(state.multi, &mut running);
        }

        loop {
            let mut queue = 0;
            let msg = unsafe { (api.multi_info_read)(state.multi, &mut queue) };
            if msg.is_null() {
                break;
            }
            let msg = unsafe { &*msg };
            if msg.msg != CURLMSG_DONE {
                continue;
            }
            finish_easy(&mut state, msg.easy_handle, msg.data as usize as CurlCode);
        }

        let mut _numfds = 0;
        unsafe {
            let _ = (api.multi_poll)(state.multi, ptr::null_mut(), 0, 1000, &mut _numfds);
        }
    }
}

fn finish_easy(state: &mut ReactorState, easy: CurlEasy, result: CurlCode) {
    let api = state.api;
    let mut priv_ptr: *mut c_void = ptr::null_mut();
    unsafe {
        let _ = (api.getinfo_ptr)(easy, CURLINFO_PRIVATE, &mut priv_ptr);
        let _ = (api.multi_remove)(state.multi, easy);
    }

    if priv_ptr.is_null() {
        recycle_easy(state, easy);
        return;
    }

    state.active.retain(|&e| e != easy);

    // SAFETY: PRIVATE was set to BoxCtx::leak (same address as Transfer).
    let mut transfer = unsafe { BoxCtx::from_raw(priv_ptr as *mut Transfer) }.reclaim();
    transfer.pause.alive.store(false, Ordering::Release);
    transfer
        .pause
        .easy
        .store(ptr::null_mut(), Ordering::Release);

    if result != 0 {
        fail_meta_and_body(&transfer.meta_tx, &transfer.body_tx, curl_err(api, result));
    } else {
        ensure_meta(&transfer, api, easy);
        transfer.body_tx.close();
    }

    if !transfer.slist.is_null() {
        unsafe {
            (api.slist_free_all)(transfer.slist);
        }
        transfer.slist = ptr::null_mut();
    }

    let easy = transfer.easy;
    transfer.easy = ptr::null_mut();
    drop(transfer);
    unsafe {
        (api.easy_reset)(easy);
    }
    recycle_easy(state, easy);
}

fn recycle_easy(state: &ReactorState, easy: CurlEasy) {
    let mut list = lock(&state.freelist);
    if list.len() < 32 {
        list.push(easy);
    } else {
        unsafe {
            (state.api.easy_cleanup)(easy);
        }
    }
}

fn curl_http_version(api: &CurlApi, easy: CurlEasy) -> HttpVersion {
    let mut v: c_long = 0;
    unsafe {
        let _ = (api.getinfo_long)(easy, CURLINFO_HTTP_VERSION, &mut v);
    }
    match v {
        1 => HttpVersion::Http10,
        2 => HttpVersion::Http11,
        3 => HttpVersion::Http2,
        30 => HttpVersion::Http3,
        _ => HttpVersion::Unknown,
    }
}

fn ensure_meta(transfer: &Transfer, api: &CurlApi, easy: CurlEasy) {
    if lock(&transfer.meta_tx).is_none() {
        return;
    }
    let mut code: c_long = 0;
    unsafe {
        let _ = (api.getinfo_long)(easy, CURLINFO_RESPONSE_CODE, &mut code);
    }
    let status = lock(&transfer.status).unwrap_or_else(|| status_or_500(code as u16));
    let headers = lock(&transfer.headers).clone();
    let version = curl_http_version(api, easy);
    complete_meta(&transfer.meta_tx, Ok((status, headers, version)));
}

fn shutdown_reactor(state: &mut ReactorState) {
    let api = state.api;
    // Reclaim every in-flight BoxCtx lease before tearing down multi/share.
    let inflight: Vec<_> = state.active.drain(..).collect();
    for easy in inflight {
        finish_easy(state, easy, CURLE_ABORTED_BY_CALLBACK);
    }
    for easy in lock(&state.freelist).drain(..) {
        unsafe {
            (api.easy_cleanup)(easy);
        }
    }
    unsafe {
        let _ = (api.share_cleanup)(state.share);
        let _ = (api.multi_cleanup)(state.multi);
    }
}

unsafe extern "C" fn write_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    if userdata.is_null() {
        return 0;
    }
    let transfer = unsafe { &*(userdata as *const Transfer) };
    if transfer.pause.paused.load(Ordering::Acquire) {
        return CURL_WRITEFUNC_PAUSE;
    }
    if total == 0 || ptr.is_null() {
        return total;
    }
    maybe_complete_meta(transfer);
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, total) };
    transfer.body_tx.push(transfer.pool.copy_from(slice));
    total
}

fn maybe_complete_meta(transfer: &Transfer) {
    if transfer
        .headers_done
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let status = lock(&transfer.status).unwrap_or(StatusCode::OK);
    let headers = lock(&transfer.headers).clone();
    let version = curl()
        .map(|api| curl_http_version(api, transfer.easy))
        .unwrap_or(HttpVersion::Unknown);
    complete_meta(&transfer.meta_tx, Ok((status, headers, version)));
}

unsafe extern "C" fn header_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    if userdata.is_null() || ptr.is_null() {
        return total;
    }
    let transfer = unsafe { &*(userdata as *const Transfer) };
    let line = std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr as *const u8, total) })
        .unwrap_or("")
        .trim_end_matches(['\r', '\n']);

    if line.is_empty() {
        maybe_complete_meta(transfer);
        return total;
    }

    if line.starts_with("HTTP/") {
        if let Some(code) = line.split_whitespace().nth(1) {
            if let Ok(n) = code.parse::<u16>() {
                *lock(&transfer.status) = Some(status_or_500(n as u16));
            }
        }
        lock(&transfer.headers).clear();
        return total;
    }

    append_header_line(&mut lock(&transfer.headers), line);
    total
}

fn check(api: &CurlApi, code: CurlCode) -> Result<(), NetError> {
    if code == 0 {
        Ok(())
    } else {
        Err(curl_err(api, code))
    }
}

fn curl_err(api: &CurlApi, code: CurlCode) -> NetError {
    let msg = unsafe {
        let p = (api.easy_strerror)(code);
        if p.is_null() {
            format!("curl error {code}")
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };
    NetError::Io(msg)
}

struct WsEasy {
    easy: CurlEasy,
    gate: Mutex<()>,
}

// SAFETY: easy handle used only under `gate` on worker threads.
unsafe impl Send for WsEasy {}
unsafe impl Sync for WsEasy {}

impl Drop for WsEasy {
    fn drop(&mut self) {
        if let Ok(api) = curl() {
            if !self.easy.is_null() {
                unsafe {
                    (api.easy_cleanup)(self.easy);
                }
                self.easy = ptr::null_mut();
            }
        }
    }
}

enum WsCmd {
    Send {
        buf: Bytes,
        flags: u32,
        reply: OneshotSender<()>,
    },
    Recv {
        reply: OneshotSender<WsMessage>,
    },
    Close {
        payload: Vec<u8>,
        reply: OneshotSender<()>,
    },
    Shutdown,
}

pub struct PlatformWebSocket {
    cmd_tx: Sender<WsCmd>,
}

impl PlatformWebSocket {
    fn spawn_worker(inner: WsEasy, network_qos: qos::Qos, pool: BufferPool) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WsCmd>();
        let _ = thread::Builder::new()
            .name("net-curl-ws".into())
            .qos(network_qos)
            .spawn(move || {
                let inner = inner;
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WsCmd::Shutdown => break,
                        WsCmd::Send { buf, flags, reply } => {
                            reply.complete(ws_send_easy(&inner, &buf, flags));
                        }
                        WsCmd::Recv { reply } => {
                            reply.complete(ws_recv_easy(&inner, &pool));
                        }
                        WsCmd::Close { payload, reply } => {
                            reply.complete(ws_send_easy(&inner, &payload, CURLWS_CLOSE));
                        }
                    }
                }
            });
        Self { cmd_tx }
    }

    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (buf, flags) = match &message {
            WsMessage::Text(b) => (b.clone(), CURLWS_TEXT),
            WsMessage::Binary(b) => (b.clone(), CURLWS_BINARY),
            WsMessage::Close(close) => {
                let (code, reason) = close.clone().unwrap_or((1000, String::new()));
                return self.close(code, &reason).await;
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Protocol(
                    "curl: send text/binary/close (ping via CURLOPT)".into(),
                ));
            }
        };
        let (tx, rx) = Oneshot::channel();
        self.cmd_tx
            .send(WsCmd::Send {
                buf,
                flags,
                reply: tx,
            })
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
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason.as_bytes());
        let (tx, rx) = Oneshot::channel();
        self.cmd_tx
            .send(WsCmd::Close { payload, reply: tx })
            .map_err(|_| NetError::Io("ws worker stopped".into()))?;
        rx.await
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WsCmd::Shutdown);
    }
}

fn ws_send_easy(inner: &WsEasy, buf: &[u8], flags: u32) -> Result<(), NetError> {
    let api = curl()?;
    let send = api
        .ws_send
        .ok_or(NetError::Unsupported("libcurl websocket"))?;
    let _g = lock(&inner.gate);
    let mut sent = 0usize;
    check(api, unsafe {
        send(
            inner.easy,
            buf.as_ptr().cast(),
            buf.len(),
            &mut sent,
            0,
            flags,
        )
    })
}

fn ws_recv_easy(inner: &WsEasy, pool: &BufferPool) -> Result<WsMessage, NetError> {
    let api = curl()?;
    let recv = api
        .ws_recv
        .ok_or(NetError::Unsupported("libcurl websocket"))?;
    let _g = lock(&inner.gate);
    let mut buf = vec![0u8; 64 * 1024];
    let mut n = 0usize;
    let mut meta: *const CurlWsFrame = ptr::null();
    check(api, unsafe {
        recv(
            inner.easy,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut n,
            &mut meta,
        )
    })?;
    if meta.is_null() {
        return Err(NetError::Protocol("curl_ws_recv: null frame".into()));
    }
    let frame = unsafe { &*meta };
    let bytes = pool.copy_from(&buf[..n.min(frame.len)]);
    let flags = frame.flags as u32;
    if flags & CURLWS_CLOSE != 0 {
        let code = if bytes.len() >= 2 {
            u16::from_be_bytes([bytes[0], bytes[1]])
        } else {
            1000
        };
        let reason = if bytes.len() > 2 {
            String::from_utf8_lossy(&bytes[2..]).into_owned()
        } else {
            String::new()
        };
        Ok(WsMessage::Close(Some((code, reason))))
    } else if flags & CURLWS_TEXT != 0 {
        Ok(WsMessage::Text(bytes))
    } else {
        Ok(WsMessage::Binary(bytes))
    }
}

fn ws_connect_blocking(
    req: Request,
    insecure_skip_verify: bool,
    proxy: &ProxyOptions,
    network_qos: qos::Qos,
) -> Result<WsConnection, NetError> {
    let api = curl()?;
    let perform = api.easy_perform.ok_or(NetError::Unsupported(
        "libcurl websocket (curl_easy_perform)",
    ))?;
    if api.ws_send.is_none() || api.ws_recv.is_none() {
        return Err(NetError::Unsupported(
            "libcurl websocket (need curl ≥ 7.86 with curl_ws_*)",
        ));
    }

    let url = ws_http_url(&req.url)?;
    let url_c = CString::new(url).map_err(|_| NetError::Invalid("url contains NUL".into()))?;

    let easy = unsafe { (api.easy_init)() };
    if easy.is_null() {
        return Err(NetError::Io("curl_easy_init failed".into()));
    }

    let mut slist = ptr::null_mut();
    let mut header_bufs = Vec::new();
    for (name, value) in req.headers.iter() {
        let Ok(v) = value.to_str() else { continue };
        let line = match CString::new(format!("{name}: {v}")) {
            Ok(l) => l,
            Err(_) => {
                cleanup_ws_partial(api, easy, slist);
                return Err(NetError::Invalid("header contains NUL".into()));
            }
        };
        unsafe {
            slist = (api.slist_append)(slist, line.as_ptr());
        }
        header_bufs.push(line);
    }

    let result = (|| -> Result<(), NetError> {
        unsafe {
            check(
                api,
                (api.setopt_ptr)(easy, CURLOPT_URL, url_c.as_ptr().cast()),
            )?;
            check(api, (api.setopt_long)(easy, CURLOPT_CONNECT_ONLY, 2))?;
            check(api, (api.setopt_ptr)(easy, CURLOPT_HTTPHEADER, slist))?;
            if insecure_skip_verify {
                check(api, (api.setopt_long)(easy, CURLOPT_SSL_VERIFYPEER, 0))?;
                check(api, (api.setopt_long)(easy, CURLOPT_SSL_VERIFYHOST, 0))?;
            }
            match proxy {
                ProxyOptions::None => {
                    check(
                        api,
                        (api.setopt_ptr)(easy, CURLOPT_PROXY, c"".as_ptr().cast()),
                    )?;
                }
                ProxyOptions::System => {}
                ProxyOptions::Custom {
                    http,
                    https,
                    bypass,
                } => {
                    if let Some(p) = https.as_deref().or(http.as_deref()) {
                        let pc = CString::new(p)
                            .map_err(|_| NetError::Invalid("proxy contains NUL".into()))?;
                        check(
                            api,
                            (api.setopt_long)(easy, CURLOPT_PROXYTYPE, CURLPROXY_HTTP),
                        )?;
                        check(
                            api,
                            (api.setopt_ptr)(easy, CURLOPT_PROXY, pc.as_ptr().cast()),
                        )?;
                        // Keep CString alive across perform via header_bufs trick:
                        header_bufs.push(pc);
                    }
                    if let Some(b) = bypass.as_deref() {
                        let bc = CString::new(b)
                            .map_err(|_| NetError::Invalid("bypass contains NUL".into()))?;
                        check(
                            api,
                            (api.setopt_ptr)(easy, CURLOPT_NOPROXY, bc.as_ptr().cast()),
                        )?;
                        header_bufs.push(bc);
                    }
                }
            }
            check(api, perform(easy))?;
        }
        Ok(())
    })();

    if let Err(e) = result {
        cleanup_ws_partial(api, easy, slist);
        return Err(e);
    }
    if !slist.is_null() {
        unsafe {
            (api.slist_free_all)(slist);
        }
    }
    drop(header_bufs);

    Ok(WsConnection::new(PlatformWebSocket::spawn_worker(
        WsEasy {
            easy,
            gate: Mutex::new(()),
        },
        network_qos,
        BufferPool::with_capacity(2),
    )))
}

fn cleanup_ws_partial(api: &CurlApi, easy: CurlEasy, slist: *mut c_void) {
    if !slist.is_null() {
        unsafe {
            (api.slist_free_all)(slist);
        }
    }
    unsafe {
        (api.easy_cleanup)(easy);
    }
}

fn ws_http_url(url: &str) -> Result<String, NetError> {
    if let Some(rest) = url.strip_prefix("ws://") {
        Ok(format!("http://{rest}"))
    } else if let Some(rest) = url.strip_prefix("wss://") {
        Ok(format!("https://{rest}"))
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Ok(url.to_string())
    } else {
        Err(NetError::Invalid(
            "websocket url must be ws://, wss://, or http(s)://".into(),
        ))
    }
}
