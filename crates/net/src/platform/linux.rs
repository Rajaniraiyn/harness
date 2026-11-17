//! libcurl backend (`dlopen`, no link-time dependency).
//!
//! One curl multi handle per [`PlatformClient`], driven by a single reactor
//! thread started on first use. HTTP transfers and WebSockets
//! (`CONNECT_ONLY=2` + `curl_ws_*`, socket readiness via `curl_multi_poll`
//! extra fds) share it. Other threads never touch easy / multi handles; they
//! post a [`Cmd`] and call `curl_multi_wakeup` (documented thread-safe).
//! The reactor sleeps in `curl_multi_poll` until curl's own timer, socket
//! activity or a wakeup — no periodic tick.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_short, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use bytes::{Bytes, BytesMut};
use http::HeaderMap;
use libloading::Library;
use qos::BuilderExt;

use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, ProxyOptions};
use crate::reactor::{BodyControl, BodyStream, ChunkSender, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, append_header_line, lock, parse_status_line,
    request_body, status_or_500,
};
use crate::ws::{WsConnection, WsMessage};

// —— FFI surface ———————————————————————————————————————————————————————

type CurlCode = c_int;
type RawEasy = *mut c_void;
type RawMulti = *mut c_void;
type RawShare = *mut c_void;
type RawSlist = *mut c_void;
type Socket = c_int;

// `curl_easy_setopt` & co. are C variadics — declared as such (calling a
// variadic through a non-variadic pointer is UB on some ABIs).
type EasySetopt = unsafe extern "C" fn(RawEasy, c_int, ...) -> CurlCode;
type EasyGetinfo = unsafe extern "C" fn(RawEasy, c_int, ...) -> CurlCode;
type MultiSetopt = unsafe extern "C" fn(RawMulti, c_int, ...) -> c_int;
type ShareSetopt = unsafe extern "C" fn(RawShare, c_int, ...) -> c_int;
type WsSend =
    unsafe extern "C" fn(RawEasy, *const c_void, usize, *mut usize, i64, c_uint) -> CurlCode;
type WsRecv =
    unsafe extern "C" fn(RawEasy, *mut c_void, usize, *mut usize, *mut *const WsFrame) -> CurlCode;
type DataCb = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;

const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_URL: c_int = 10002;
const CURLOPT_PROXY: c_int = 10004;
const CURLOPT_ERRORBUFFER: c_int = 10010;
const CURLOPT_POSTFIELDS: c_int = 10015;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_COOKIEFILE: c_int = 10031;
const CURLOPT_CUSTOMREQUEST: c_int = 10036;
const CURLOPT_SHARE: c_int = 10100;
const CURLOPT_ACCEPT_ENCODING: c_int = 10102;
const CURLOPT_PRIVATE: c_int = 10103;
const CURLOPT_NOPROXY: c_int = 10177;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_POSTFIELDSIZE_LARGE: c_int = 30120;
const CURLOPT_NOBODY: c_int = 44;
const CURLOPT_POST: c_int = 47;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_SSL_VERIFYPEER: c_int = 64;
const CURLOPT_MAXREDIRS: c_int = 68;
const CURLOPT_FORBID_REUSE: c_int = 75;
const CURLOPT_HTTPGET: c_int = 80;
const CURLOPT_SSL_VERIFYHOST: c_int = 81;
const CURLOPT_HTTP_VERSION: c_int = 84;
const CURLOPT_NOSIGNAL: c_int = 99;
const CURLOPT_CONNECT_ONLY: c_int = 141;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_TCP_KEEPALIVE: c_int = 213;
const CURLOPT_PIPEWAIT: c_int = 237;
const CURLOPT_SUPPRESS_CONNECT_HEADERS: c_int = 265;

const CURLINFO_PRIVATE: c_int = 0x10_0000 + 21;
const CURLINFO_RESPONSE_CODE: c_int = 0x20_0000 + 2;
const CURLINFO_OS_ERRNO: c_int = 0x20_0000 + 25;
const CURLINFO_HTTP_VERSION: c_int = 0x20_0000 + 46;
const CURLINFO_ACTIVESOCKET: c_int = 0x50_0000 + 44;

const CURL_GLOBAL_DEFAULT: c_long = 3;
const CURL_VERSION_HTTP2: c_int = 1 << 16;
const CURL_VERSION_HTTP3: c_int = 1 << 25;
const CURL_HTTP_VERSION_NONE: c_long = 0;
const CURL_HTTP_VERSION_1_1: c_long = 2;
const CURL_HTTP_VERSION_2TLS: c_long = 4;
const CURL_HTTP_VERSION_3: c_long = 30;
/// `FOLLOWLOCATION = CURLFOLLOW_OBEYCODE` (curl ≥ 8.13): custom methods switch per RFC on 301–303.
const CURLFOLLOW_OBEYCODE: c_long = 2;
const CURL_ERROR_SIZE: usize = 256;

const CURL_WRITEFUNC_PAUSE: usize = 0x1000_0001;
const CURLPAUSE_CONT: c_int = 0;
const CURLMOPT_MAXCONNECTS: c_int = 6;
const CURLMSG_DONE: c_int = 1;
const CURLSHOPT_SHARE: c_int = 1;
const CURL_LOCK_DATA_COOKIE: c_long = 2;
const CURL_LOCK_DATA_SSL_SESSION: c_long = 4;
const CURL_WAIT_POLLIN: c_short = 1;
const CURL_WAIT_POLLOUT: c_short = 4;

const CURLE_OK: CurlCode = 0;
const CURLE_UNSUPPORTED_PROTOCOL: CurlCode = 1;
const CURLE_URL_MALFORMAT: CurlCode = 3;
const CURLE_COULDNT_RESOLVE_PROXY: CurlCode = 5;
const CURLE_COULDNT_RESOLVE_HOST: CurlCode = 6;
const CURLE_WRITE_ERROR: CurlCode = 23;
const CURLE_OPERATION_TIMEDOUT: CurlCode = 28;
const CURLE_SSL_CONNECT_ERROR: CurlCode = 35;
const CURLE_ABORTED_BY_CALLBACK: CurlCode = 42;
const CURLE_TOO_MANY_REDIRECTS: CurlCode = 47;
const CURLE_GOT_NOTHING: CurlCode = 52;
const CURLE_PEER_FAILED_VERIFICATION: CurlCode = 60;
const CURLE_AGAIN: CurlCode = 81;

const CURLWS_TEXT: c_uint = 1 << 0;
const CURLWS_BINARY: c_uint = 1 << 1;
const CURLWS_CONT: c_uint = 1 << 2;
const CURLWS_CLOSE: c_uint = 1 << 3;
const CURLWS_PING: c_uint = 1 << 4;
const CURLWS_PONG: c_uint = 1 << 6;

#[repr(C)]
struct WsFrame {
    age: c_int,
    flags: c_int,
    offset: i64,
    bytesleft: i64,
    len: usize,
}

#[repr(C)]
union CurlMsgData {
    whatever: *mut c_void,
    result: CurlCode,
}

#[repr(C)]
struct CurlMsg {
    msg: c_int,
    easy_handle: RawEasy,
    data: CurlMsgData,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaitFd {
    fd: Socket,
    events: c_short,
    revents: c_short,
}

#[repr(C)]
struct VersionInfo {
    age: c_int,
    version: *const c_char,
    version_num: c_uint,
    host: *const c_char,
    features: c_int,
}

struct Api {
    version_num: u32,
    features: c_int,
    easy_init: unsafe extern "C" fn() -> RawEasy,
    easy_cleanup: unsafe extern "C" fn(RawEasy),
    easy_pause: unsafe extern "C" fn(RawEasy, c_int) -> CurlCode,
    easy_setopt: EasySetopt,
    easy_getinfo: EasyGetinfo,
    easy_strerror: unsafe extern "C" fn(CurlCode) -> *const c_char,
    slist_append: unsafe extern "C" fn(RawSlist, *const c_char) -> RawSlist,
    slist_free_all: unsafe extern "C" fn(RawSlist),
    multi_init: unsafe extern "C" fn() -> RawMulti,
    multi_cleanup: unsafe extern "C" fn(RawMulti) -> c_int,
    multi_add: unsafe extern "C" fn(RawMulti, RawEasy) -> c_int,
    multi_remove: unsafe extern "C" fn(RawMulti, RawEasy) -> c_int,
    multi_perform: unsafe extern "C" fn(RawMulti, *mut c_int) -> c_int,
    multi_info_read: unsafe extern "C" fn(RawMulti, *mut c_int) -> *mut CurlMsg,
    multi_poll: unsafe extern "C" fn(RawMulti, *mut WaitFd, c_uint, c_int, *mut c_int) -> c_int,
    multi_wakeup: unsafe extern "C" fn(RawMulti) -> c_int,
    multi_setopt: MultiSetopt,
    share_init: unsafe extern "C" fn() -> RawShare,
    share_cleanup: unsafe extern "C" fn(RawShare) -> c_int,
    share_setopt: ShareSetopt,
    /// `None` when this libcurl predates WebSocket support (< 7.86).
    ws_send: Option<WsSend>,
    ws_recv: Option<WsRecv>,
    /// Keeps the symbols above valid; never unloaded.
    _lib: Library,
}

fn curl() -> Result<&'static Api, NetError> {
    static API: OnceLock<Result<Api, NetError>> = OnceLock::new();
    API.get_or_init(load_curl).as_ref().map_err(Clone::clone)
}

fn sym<T: Copy>(lib: &Library, name: &str) -> Result<T, NetError> {
    // SAFETY: `T` is the documented C signature of `name` (see `Api` fields).
    let s = unsafe { lib.get::<T>(name) };
    s.map(|s| *s)
        .map_err(|e| NetError::io(format!("libcurl {name}: {e}")))
}

fn load_curl() -> Result<Api, NetError> {
    let mut last = None;
    let mut lib = None;
    for name in ["libcurl.so.4", "libcurl-gnutls.so.4", "libcurl.so"] {
        // SAFETY: libcurl's initialisers are safe to run; we only bind C symbols.
        match unsafe { Library::new(name) } {
            Ok(l) => {
                lib = Some(l);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let lib = lib.ok_or_else(|| {
        NetError::io(format!(
            "dlopen libcurl: {}",
            last.map_or_else(String::new, |e| e.to_string())
        ))
    })?;

    let global_init: unsafe extern "C" fn(c_long) -> CurlCode = sym(&lib, "curl_global_init")?;
    // SAFETY: called exactly once (inside `OnceLock` init) before any other curl call.
    let rc = unsafe { global_init(CURL_GLOBAL_DEFAULT) };
    if rc != CURLE_OK {
        return Err(NetError::io(format!("curl_global_init failed ({rc})")));
    }
    let version_info: unsafe extern "C" fn(c_int) -> *const VersionInfo =
        sym(&lib, "curl_version_info")?;
    // SAFETY: returns a pointer to static data (age ≥ 0 has these fields) or null.
    let info = unsafe { version_info(0) };
    // SAFETY: non-null result points to libcurl's static version struct.
    let (version_num, features) = match unsafe { info.as_ref() } {
        Some(v) => (v.version_num, v.features),
        None => (0, 0),
    };
    let ws = version_num >= 0x07_56_00;

    Ok(Api {
        version_num,
        features,
        easy_init: sym(&lib, "curl_easy_init")?,
        easy_cleanup: sym(&lib, "curl_easy_cleanup")?,
        easy_pause: sym(&lib, "curl_easy_pause")?,
        easy_setopt: sym(&lib, "curl_easy_setopt")?,
        easy_getinfo: sym(&lib, "curl_easy_getinfo")?,
        easy_strerror: sym(&lib, "curl_easy_strerror")?,
        slist_append: sym(&lib, "curl_slist_append")?,
        slist_free_all: sym(&lib, "curl_slist_free_all")?,
        multi_init: sym(&lib, "curl_multi_init")?,
        multi_cleanup: sym(&lib, "curl_multi_cleanup")?,
        multi_add: sym(&lib, "curl_multi_add_handle")?,
        multi_remove: sym(&lib, "curl_multi_remove_handle")?,
        multi_perform: sym(&lib, "curl_multi_perform")?,
        multi_info_read: sym(&lib, "curl_multi_info_read")?,
        multi_poll: sym(&lib, "curl_multi_poll")?,
        multi_wakeup: sym(&lib, "curl_multi_wakeup")?,
        multi_setopt: sym(&lib, "curl_multi_setopt")?,
        share_init: sym(&lib, "curl_share_init")?,
        share_cleanup: sym(&lib, "curl_share_cleanup")?,
        share_setopt: sym(&lib, "curl_share_setopt")?,
        ws_send: if ws {
            sym(&lib, "curl_ws_send").ok()
        } else {
            None
        },
        ws_recv: if ws {
            sym(&lib, "curl_ws_recv").ok()
        } else {
            None
        },
        _lib: lib,
    })
}

impl Api {
    fn strerror(&self, code: CurlCode) -> String {
        // SAFETY: returns a static NUL-terminated string for any code.
        let p = unsafe { (self.easy_strerror)(code) };
        if p.is_null() {
            return format!("curl error {code}");
        }
        // SAFETY: non-null, static, NUL-terminated.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    fn http_version(&self, pref: HttpVersionPref) -> c_long {
        match pref {
            HttpVersionPref::Auto => CURL_HTTP_VERSION_NONE,
            HttpVersionPref::Http1 => CURL_HTTP_VERSION_1_1,
            HttpVersionPref::Http2 if self.features & CURL_VERSION_HTTP2 != 0 => {
                CURL_HTTP_VERSION_2TLS
            }
            HttpVersionPref::Http3 if self.features & CURL_VERSION_HTTP3 != 0 => {
                CURL_HTTP_VERSION_3
            }
            HttpVersionPref::Http3 if self.features & CURL_VERSION_HTTP2 != 0 => {
                CURL_HTTP_VERSION_2TLS
            }
            _ => CURL_HTTP_VERSION_NONE,
        }
    }
}

fn check(api: &Api, code: CurlCode) -> Result<(), NetError> {
    if code == CURLE_OK {
        Ok(())
    } else {
        Err(map_code(code, api.strerror(code), 0))
    }
}

fn map_code(code: CurlCode, msg: String, os_errno: c_long) -> NetError {
    match code {
        CURLE_OPERATION_TIMEDOUT => NetError::Timeout,
        CURLE_COULDNT_RESOLVE_HOST | CURLE_COULDNT_RESOLVE_PROXY => NetError::Dns(msg),
        CURLE_SSL_CONNECT_ERROR
        | CURLE_PEER_FAILED_VERIFICATION
        | 58
        | 59
        | 77
        | 80
        | 82
        | 83
        | 90
        | 91
        | 98 => NetError::Tls(msg),
        CURLE_ABORTED_BY_CALLBACK | CURLE_WRITE_ERROR => NetError::Cancelled,
        CURLE_UNSUPPORTED_PROTOCOL | CURLE_URL_MALFORMAT => NetError::Invalid(msg),
        CURLE_TOO_MANY_REDIRECTS => NetError::Protocol(msg),
        _ if os_errno != 0 => NetError::os(os_errno as i32, msg),
        _ => NetError::io(msg),
    }
}

/// Owned easy handle. All calls happen on one thread at a time (creator,
/// then the reactor after hand-off).
struct Easy {
    api: &'static Api,
    raw: NonNull<c_void>,
}

// SAFETY: a curl easy handle may move between threads as long as it is not
// used concurrently; ownership guarantees that.
unsafe impl Send for Easy {}

impl Easy {
    fn new(api: &'static Api) -> Result<Self, NetError> {
        // SAFETY: plain constructor; null means OOM.
        let raw = unsafe { (api.easy_init)() };
        let raw = NonNull::new(raw).ok_or_else(|| NetError::io("curl_easy_init failed"))?;
        let easy = Self { api, raw };
        easy.long(CURLOPT_NOSIGNAL, 1)?;
        Ok(easy)
    }

    #[inline]
    fn raw(&self) -> RawEasy {
        self.raw.as_ptr()
    }

    fn long(&self, opt: c_int, v: c_long) -> Result<(), NetError> {
        // SAFETY: `opt` is a CURLOPTTYPE_LONG option; variadic arg is a `long`.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, v)
        })
    }

    fn off(&self, opt: c_int, v: i64) -> Result<(), NetError> {
        // SAFETY: `opt` is a CURLOPTTYPE_OFF_T option; arg is `curl_off_t` (i64).
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, v)
        })
    }

    /// String option — libcurl copies it (all string options except POSTFIELDS).
    fn str(&self, opt: c_int, v: &CStr) -> Result<(), NetError> {
        // SAFETY: CURLOPTTYPE_STRINGPOINT option; curl copies the string.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, v.as_ptr())
        })
    }

    /// # Safety
    /// `v` must stay valid (and, for callbacks, have the right signature)
    /// for as long as curl may use it.
    unsafe fn ptr(&self, opt: c_int, v: *const c_void) -> Result<(), NetError> {
        // SAFETY: caller guarantees lifetime; option takes a pointer.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, v)
        })
    }

    fn callback(&self, opt: c_int, cb: DataCb) -> Result<(), NetError> {
        // SAFETY: WRITE/HEADERFUNCTION take this exact signature; fn items are 'static.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, cb as *const c_void)
        })
    }

    fn timeout(&self, timeout: std::time::Duration) -> Result<(), NetError> {
        let ms = timeout.as_millis().clamp(1, c_long::MAX as u128) as c_long;
        self.long(CURLOPT_TIMEOUT_MS, ms)
    }

    /// Attach the client's share handle. Reactor thread only: without lock
    /// callbacks the share must never be touched concurrently.
    fn attach_share(&self, share: RawShare) {
        if !share.is_null() {
            // SAFETY: the share outlives every easy (cleaned up after them).
            let _ = unsafe { self.ptr(CURLOPT_SHARE, share) };
        }
    }

    fn info_long(&self, info: c_int) -> c_long {
        let mut v: c_long = 0;
        // SAFETY: CURLINFO_LONG query writes one `long`.
        let _ = unsafe { (self.api.easy_getinfo)(self.raw(), info, &mut v as *mut c_long) };
        v
    }

    fn active_socket(&self) -> Option<Socket> {
        let mut s: Socket = -1;
        // SAFETY: CURLINFO_ACTIVESOCKET writes one `curl_socket_t` (int on Linux).
        let rc = unsafe {
            (self.api.easy_getinfo)(self.raw(), CURLINFO_ACTIVESOCKET, &mut s as *mut Socket)
        };
        (rc == CURLE_OK && s >= 0).then_some(s)
    }

    fn http_version(&self) -> HttpVersion {
        match self.info_long(CURLINFO_HTTP_VERSION) {
            1 => HttpVersion::Http10,
            2 => HttpVersion::Http11,
            3 => HttpVersion::Http2,
            30 => HttpVersion::Http3,
            _ => HttpVersion::Unknown,
        }
    }

    fn set_proxy(&self, proxy: &ProxyOptions, url: &str) -> Result<(), NetError> {
        match proxy {
            ProxyOptions::System => Ok(()), // curl honours *_proxy env vars
            ProxyOptions::None => self.str(CURLOPT_PROXY, c""),
            ProxyOptions::Custom {
                http,
                https,
                bypass,
            } => {
                let secure = url.starts_with("https:") || url.starts_with("wss:");
                let chosen = if secure {
                    https.as_ref().or(http.as_ref())
                } else {
                    http.as_ref()
                };
                if let Some(p) = chosen {
                    self.str(CURLOPT_PROXY, &cstring(p, "proxy")?)?;
                }
                if let Some(b) = bypass {
                    self.str(CURLOPT_NOPROXY, &cstring(b, "proxy bypass")?)?;
                }
                Ok(())
            }
        }
    }
}

impl Drop for Easy {
    fn drop(&mut self) {
        // SAFETY: we own the handle; it was removed from any multi first.
        unsafe { (self.api.easy_cleanup)(self.raw()) };
    }
}

fn cstring(s: &str, what: &str) -> Result<CString, NetError> {
    CString::new(s).map_err(|_| NetError::Invalid(format!("{what} contains NUL")))
}

/// Owned `curl_slist`.
struct SList {
    api: &'static Api,
    raw: RawSlist,
}

// SAFETY: plain heap list, used by one thread at a time.
unsafe impl Send for SList {}

impl SList {
    fn new(api: &'static Api) -> Self {
        Self {
            api,
            raw: ptr::null_mut(),
        }
    }

    fn append(&mut self, line: &[u8]) -> Result<(), NetError> {
        let line =
            CString::new(line).map_err(|_| NetError::Invalid("header contains NUL".into()))?;
        // SAFETY: curl copies `line`; returns the new head or null on OOM.
        let head = unsafe { (self.api.slist_append)(self.raw, line.as_ptr()) };
        if head.is_null() {
            return Err(NetError::io("curl_slist_append failed"));
        }
        self.raw = head;
        Ok(())
    }

    /// `name: value` lines; empty values use curl's `name;` syntax.
    fn from_headers(api: &'static Api, headers: &HeaderMap) -> Result<Self, NetError> {
        let mut list = Self::new(api);
        let mut line = Vec::with_capacity(64);
        for (name, value) in headers {
            line.clear();
            line.extend_from_slice(name.as_str().as_bytes());
            if value.is_empty() {
                line.push(b';');
            } else {
                line.extend_from_slice(b": ");
                line.extend_from_slice(value.as_bytes());
            }
            list.append(&line)?;
        }
        Ok(list)
    }
}

impl Drop for SList {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: list head we own; no easy handle references it anymore
            // (owners drop the easy first).
            unsafe { (self.api.slist_free_all)(self.raw) };
        }
    }
}

// —— Reactor plumbing ————————————————————————————————————————————————

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Clone, Copy)]
struct MultiPtr(NonNull<c_void>);

// SAFETY: only `curl_multi_wakeup` is called through this from other threads,
// which libcurl documents as thread-safe; `Handle::wake` guards against use
// after `curl_multi_cleanup`.
unsafe impl Send for MultiPtr {}

/// Cross-thread handle to a running reactor.
struct Handle {
    api: &'static Api,
    cmd: Sender<Cmd>,
    /// `None` once the reactor is shutting down.
    wake: Mutex<Option<MultiPtr>>,
}

impl Handle {
    fn post(&self, cmd: Cmd) -> Result<(), NetError> {
        self.cmd
            .send(cmd)
            .map_err(|_| NetError::io("curl reactor stopped"))?;
        if let Some(m) = *lock(&self.wake) {
            // SAFETY: multi is alive while `wake` is Some (checked under the lock).
            let _ = unsafe { (self.api.multi_wakeup)(m.0.as_ptr()) };
        }
        Ok(())
    }
}

enum Cmd {
    Start(TransferBox),
    /// Consumer drained below low water — maybe unpause.
    Flow(usize),
    Cancel(usize),
    WsConnect(Box<Ws>),
    Ws(usize, WsOp),
    WsDrop(usize),
    Shutdown,
}

enum WsOp {
    Send(Bytes, c_uint, OneshotSender<()>),
    Recv(OneshotSender<WsMessage>),
}

/// [`BodyControl`] for curl transfers: only posts commands to the reactor.
struct Control {
    id: usize,
    handle: Arc<Handle>,
}

impl BodyControl for Control {
    fn set_paused(&self, paused: bool) {
        // Pausing is applied lazily by `write_cb` on the reactor thread.
        if !paused {
            let _ = self.handle.post(Cmd::Flow(self.id));
        }
    }

    fn cancel(&self) {
        let _ = self.handle.post(Cmd::Cancel(self.id));
    }
}

// —— HTTP transfer ————————————————————————————————————————————————————

struct Transfer {
    /// First field: dropped (curl_easy_cleanup) before the buffers it points at.
    easy: Easy,
    id: usize,
    _headers: SList,
    /// CURLOPT_POSTFIELDS points into this (not copied by curl).
    _body: Option<Bytes>,
    tx: ChunkSender,
    meta: Option<OneshotSender<ResponseMeta>>,
    resp_headers: HeaderMap,
    status: Option<u16>,
    follow: bool,
    /// write_cb returned CURL_WRITEFUNC_PAUSE.
    curl_paused: bool,
    errbuf: [c_char; CURL_ERROR_SIZE],
}

impl Transfer {
    fn finalize_meta(&mut self) {
        let Some(meta) = self.meta.take() else {
            return;
        };
        let code = self
            .status
            .unwrap_or_else(|| self.easy.info_long(CURLINFO_RESPONSE_CODE) as u16);
        let headers = std::mem::take(&mut self.resp_headers);
        meta.complete(Ok((status_or_500(code), headers, self.easy.http_version())));
    }

    fn error(&self, code: CurlCode) -> NetError {
        // SAFETY: curl NUL-terminates ERRORBUFFER (zeroed initially).
        let detail = unsafe { CStr::from_ptr(self.errbuf.as_ptr()) };
        let msg = if detail.is_empty() {
            self.easy.api.strerror(code)
        } else {
            detail.to_string_lossy().into_owned()
        };
        map_code(code, msg, self.easy.info_long(CURLINFO_OS_ERRNO))
    }

    fn finish(&mut self, result: CurlCode) {
        if result == CURLE_OK {
            self.finalize_meta();
            self.tx.close();
        } else if self.tx.is_closed() {
            self.abort(NetError::Cancelled);
        } else {
            self.abort(self.error(result));
        }
    }

    fn abort(&mut self, err: NetError) {
        if let Some(meta) = self.meta.take() {
            meta.complete(Err(err.clone()));
        }
        self.tx.fail(err);
    }
}

/// Heap transfer whose address curl holds (WRITEDATA / HEADERDATA); freed on drop.
struct TransferBox(NonNull<Transfer>);

// SAFETY: `Transfer` is only touched by one thread at a time (creator, then reactor).
unsafe impl Send for TransferBox {}

impl TransferBox {
    fn new(t: Transfer) -> Self {
        Self(NonNull::from(Box::leak(Box::new(t))))
    }

    /// # Safety
    /// No other reference to the transfer may be live — i.e. not inside a curl
    /// callback for this easy handle.
    unsafe fn get(&mut self) -> &mut Transfer {
        // SAFETY: unique owner; caller excludes callback aliasing.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for TransferBox {
    fn drop(&mut self) {
        // SAFETY: allocated by `Box::leak` in `new`; curl no longer references it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

/// Is this header block the final response (not 1xx / a redirect curl follows)?
fn is_final_block(code: u16, headers: &HeaderMap, follow: bool) -> bool {
    if code < 200 {
        return false;
    }
    !(follow
        && (300..400).contains(&code)
        && code != 304
        && headers.contains_key(http::header::LOCATION))
}

/// # Safety
/// curl callback: `userdata` is the `Transfer` registered as WRITEDATA.
unsafe extern "C" fn write_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    // SAFETY: reactor thread inside curl_multi_*; no other reference is live.
    let t = unsafe { &mut *userdata.cast::<Transfer>() };
    if t.tx.is_closed() {
        return 0; // consumer gone / over limit → CURLE_WRITE_ERROR aborts
    }
    if t.tx.is_paused() {
        t.curl_paused = true;
        return CURL_WRITEFUNC_PAUSE;
    }
    t.finalize_meta();
    if total > 0 {
        // SAFETY: curl passes `total` readable bytes.
        let data = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) };
        t.tx.push_slice(data);
    }
    total
}

/// # Safety
/// curl callback: `userdata` is the `Transfer` registered as HEADERDATA.
unsafe extern "C" fn header_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    // SAFETY: reactor thread inside curl_multi_*; no other reference is live.
    let t = unsafe { &mut *userdata.cast::<Transfer>() };
    if t.meta.is_none() || total == 0 {
        return total; // trailers after the body, or nothing
    }
    // SAFETY: curl passes `total` readable bytes.
    let line = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) };
    if line == b"\r\n" || line == b"\n" {
        if t.status
            .is_some_and(|c| is_final_block(c, &t.resp_headers, t.follow))
        {
            t.finalize_meta();
        }
    } else if let Some(code) = parse_status_line(line) {
        // New response (1xx, redirect hop, final) — start over.
        t.status = Some(code);
        t.resp_headers.clear();
    } else {
        append_header_line(&mut t.resp_headers, line);
    }
    total
}

// —— WebSocket ————————————————————————————————————————————————————————

struct Ws {
    /// First field: dropped before the buffers below.
    easy: Easy,
    id: usize,
    state: WsState,
}

enum WsState {
    Connecting {
        _headers: SList,
        reply: OneshotSender<WsConnection>,
        handle: Arc<Handle>,
    },
    Open(Box<WsOpen>),
}

struct WsOpen {
    sock: Socket,
    sendq: VecDeque<(Bytes, c_uint, usize, OneshotSender<()>)>,
    recvq: VecDeque<OneshotSender<WsMessage>>,
    /// Reassembly of a fragmented data message and of a split control frame.
    data: BytesMut,
    data_flags: c_uint,
    ctrl: BytesMut,
    /// Receive buffer, allocated on the first `recv` (send-only sockets never pay).
    buf: Vec<u8>,
    want: c_short,
    close_sent: bool,
    /// Peer sent a close frame — no further messages will arrive.
    peer_closed: bool,
    /// Connection failed — later ops get this error.
    dead: Option<NetError>,
}

const WS_BUF: usize = 16 * 1024;

impl WsOpen {
    fn new(sock: Socket) -> Self {
        Self {
            sock,
            sendq: VecDeque::new(),
            recvq: VecDeque::new(),
            data: BytesMut::new(),
            data_flags: 0,
            ctrl: BytesMut::new(),
            buf: Vec::new(),
            want: 0,
            close_sent: false,
            peer_closed: false,
            dead: None,
        }
    }

    fn kill(&mut self, err: NetError) {
        self.want = 0; // never poll a dead socket (readiness would spin the reactor)
        for (.., reply) in self.sendq.drain(..) {
            reply.complete(Err(err.clone()));
        }
        for reply in self.recvq.drain(..) {
            reply.complete(Err(err.clone()));
        }
        self.dead.get_or_insert(err);
    }

    fn service(&mut self, easy: &Easy, send: WsSend, recv: WsRecv) {
        self.want = 0;
        while let Some((buf, flags, off, _)) = self.sendq.front_mut() {
            let rest = &buf[*off..];
            let mut sent = 0usize;
            // SAFETY: open connect-only easy on the reactor thread; `rest` is valid.
            let rc = unsafe {
                send(
                    easy.raw(),
                    rest.as_ptr().cast(),
                    rest.len(),
                    &mut sent,
                    0,
                    *flags,
                )
            };
            match rc {
                CURLE_OK | CURLE_AGAIN => {
                    *off += sent.min(rest.len());
                    if rc == CURLE_OK && *off >= buf.len() {
                        if let Some((.., reply)) = self.sendq.pop_front() {
                            reply.complete(Ok(()));
                        }
                    } else if rc == CURLE_AGAIN {
                        self.want |= CURL_WAIT_POLLOUT;
                        break;
                    }
                }
                code => {
                    self.kill(map_code(code, easy.api.strerror(code), 0));
                    return;
                }
            }
        }
        if !self.recvq.is_empty() && self.buf.is_empty() {
            self.buf = vec![0; WS_BUF];
        }
        while !self.recvq.is_empty() && !self.peer_closed {
            let mut n = 0usize;
            let mut meta: *const WsFrame = ptr::null();
            // SAFETY: `buf` is writable for its length; curl fills `n` / `meta`.
            let rc = unsafe {
                recv(
                    easy.raw(),
                    self.buf.as_mut_ptr().cast(),
                    self.buf.len(),
                    &mut n,
                    &mut meta,
                )
            };
            match rc {
                CURLE_OK => {}
                CURLE_AGAIN => {
                    self.want |= CURL_WAIT_POLLIN;
                    return;
                }
                CURLE_GOT_NOTHING => {
                    self.kill(NetError::Protocol("websocket connection closed".into()));
                    return;
                }
                code => {
                    self.kill(map_code(code, easy.api.strerror(code), 0));
                    return;
                }
            }
            // SAFETY: on CURLE_OK curl sets `meta` to frame info valid until the next call.
            let Some(frame) = (unsafe { meta.as_ref() }) else {
                self.kill(NetError::Protocol("curl_ws_recv: missing frame".into()));
                return;
            };
            let (flags, bytesleft) = (frame.flags as c_uint, frame.bytesleft);
            let chunk = &self.buf[..n.min(self.buf.len())];
            let control = flags & (CURLWS_CLOSE | CURLWS_PING | CURLWS_PONG) != 0;
            if control {
                self.ctrl.extend_from_slice(chunk);
                if bytesleft > 0 {
                    continue;
                }
                let payload = self.ctrl.split().freeze();
                let msg = if flags & CURLWS_CLOSE != 0 {
                    let (code, reason) = parse_close(&payload);
                    self.peer_closed = true;
                    if !self.close_sent {
                        // Echo the close (RFC 6455 §5.5.1); flushed on the next service pass.
                        self.close_sent = true;
                        let (tx, _rx) = Oneshot::channel();
                        // 1005 means "no code" and must not appear on the wire.
                        let echo = if code == 1005 {
                            Bytes::new()
                        } else {
                            Bytes::copy_from_slice(&code.to_be_bytes())
                        };
                        self.sendq.push_back((echo, CURLWS_CLOSE, 0, tx));
                        self.want |= CURL_WAIT_POLLOUT;
                    }
                    WsMessage::Close(Some((code, reason)))
                } else if flags & CURLWS_PING != 0 {
                    WsMessage::Ping(payload)
                } else {
                    WsMessage::Pong(payload)
                };
                self.deliver(msg);
                if self.peer_closed {
                    for reply in self.recvq.drain(..) {
                        reply.complete(Err(NetError::Protocol("websocket closed".into())));
                    }
                }
                continue;
            }
            if self.data.is_empty() {
                self.data_flags = flags;
            }
            self.data.extend_from_slice(chunk);
            if bytesleft > 0 || flags & CURLWS_CONT != 0 {
                continue; // more of this frame / message
            }
            let payload = self.data.split().freeze();
            self.deliver(if self.data_flags & CURLWS_TEXT != 0 {
                WsMessage::Text(payload)
            } else {
                WsMessage::Binary(payload)
            });
        }
    }

    fn deliver(&mut self, msg: WsMessage) {
        if let Some(reply) = self.recvq.pop_front() {
            reply.complete(Ok(msg));
        }
    }
}

fn parse_close(payload: &[u8]) -> (u16, String) {
    match payload {
        [a, b, reason @ ..] => (
            u16::from_be_bytes([*a, *b]),
            String::from_utf8_lossy(reason).into_owned(),
        ),
        _ => (1005, String::new()), // "no status received"
    }
}

// —— Reactor ————————————————————————————————————————————————————————

struct Reactor {
    api: &'static Api,
    multi: RawMulti,
    share: RawShare,
    handle: Arc<Handle>,
    http: HashMap<usize, TransferBox>,
    ws: HashMap<usize, Ws>,
    fds: Vec<WaitFd>,
}

impl Reactor {
    fn run(mut self, rx: &Receiver<Cmd>) {
        loop {
            while let Ok(cmd) = rx.try_recv() {
                if !self.command(cmd) {
                    self.shutdown();
                    return;
                }
            }
            let mut running = 0;
            // SAFETY: multi owned by this thread.
            let _ = unsafe { (self.api.multi_perform)(self.multi, &mut running) };
            self.drain_done();
            self.service_ws();
            self.fds.clear();
            for ws in self.ws.values() {
                if let WsState::Open(o) = &ws.state
                    && o.want != 0
                    && o.dead.is_none()
                {
                    self.fds.push(WaitFd {
                        fd: o.sock,
                        events: o.want,
                        revents: 0,
                    });
                }
            }
            let mut n = 0;
            // SAFETY: `fds` valid for its length. curl shortens the wait to its
            // own next timeout; senders interrupt it with curl_multi_wakeup.
            let _ = unsafe {
                (self.api.multi_poll)(
                    self.multi,
                    self.fds.as_mut_ptr(),
                    self.fds.len() as c_uint,
                    c_int::MAX,
                    &mut n,
                )
            };
        }
    }

    /// Returns `false` on shutdown.
    fn command(&mut self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Shutdown => return false,
            Cmd::Start(mut tb) => {
                // SAFETY: not yet on the multi → no callbacks can alias.
                let t = unsafe { tb.get() };
                t.easy.attach_share(self.share);
                let (id, easy) = (t.id, t.easy.raw());
                // SAFETY: valid easy + multi, reactor thread.
                let rc = unsafe { (self.api.multi_add)(self.multi, easy) };
                if rc == 0 {
                    self.http.insert(id, tb);
                } else {
                    t.abort(NetError::io(format!("curl_multi_add_handle failed ({rc})")));
                }
            }
            Cmd::Flow(id) => {
                if let Some(tb) = self.http.get_mut(&id) {
                    // SAFETY: outside curl callbacks; reference dropped before easy_pause.
                    let t = unsafe { tb.get() };
                    if t.curl_paused && !t.tx.is_paused() {
                        t.curl_paused = false;
                        let easy = t.easy.raw();
                        // SAFETY: may re-enter write_cb, which takes its own reference.
                        let _ = unsafe { (self.api.easy_pause)(easy, CURLPAUSE_CONT) };
                    }
                }
            }
            Cmd::Cancel(id) => {
                if let Some(mut tb) = self.http.remove(&id) {
                    // SAFETY: outside curl callbacks.
                    let t = unsafe { tb.get() };
                    self.remove(t.easy.raw());
                    t.finish(CURLE_ABORTED_BY_CALLBACK);
                }
            }
            Cmd::WsConnect(ws) => {
                ws.easy.attach_share(self.share);
                // SAFETY: valid easy + multi.
                let rc = unsafe { (self.api.multi_add)(self.multi, ws.easy.raw()) };
                if rc == 0 {
                    self.ws.insert(ws.id, *ws);
                } else if let WsState::Connecting { reply, .. } = ws.state {
                    reply.complete(Err(NetError::io("curl_multi_add_handle failed")));
                }
            }
            Cmd::Ws(id, op) => self.ws_op(id, op),
            Cmd::WsDrop(id) => {
                if let Some(mut ws) = self.ws.remove(&id) {
                    match &mut ws.state {
                        WsState::Open(o) => {
                            if !o.close_sent && o.dead.is_none() {
                                // Best-effort close frame (1000) without blocking.
                                if let Some(send) = self.api.ws_send {
                                    let code = 1000u16.to_be_bytes();
                                    let mut sent = 0;
                                    // SAFETY: open connect-only easy, reactor thread.
                                    let _ = unsafe {
                                        send(
                                            ws.easy.raw(),
                                            code.as_ptr().cast(),
                                            2,
                                            &mut sent,
                                            0,
                                            CURLWS_CLOSE,
                                        )
                                    };
                                }
                            }
                            o.kill(NetError::Cancelled);
                        }
                        WsState::Connecting { .. } => self.remove(ws.easy.raw()),
                    }
                }
            }
        }
        true
    }

    fn ws_op(&mut self, id: usize, op: WsOp) {
        let open = self.ws.get_mut(&id).and_then(|ws| match &mut ws.state {
            WsState::Open(o) => Some(o),
            WsState::Connecting { .. } => None,
        });
        let Some(o) = open else {
            let err = NetError::Protocol("websocket not open".into());
            match op {
                WsOp::Send(.., reply) => reply.complete(Err(err)),
                WsOp::Recv(reply) => reply.complete(Err(err)),
            }
            return;
        };
        if let Some(err) = o.dead.clone() {
            match op {
                WsOp::Send(.., reply) => reply.complete(Err(err)),
                WsOp::Recv(reply) => reply.complete(Err(err)),
            }
            return;
        }
        match op {
            WsOp::Send(buf, flags, reply) => {
                if flags & CURLWS_CLOSE != 0 {
                    if o.close_sent {
                        reply.complete(Ok(()));
                        return;
                    }
                    o.close_sent = true;
                }
                o.sendq.push_back((buf, flags, 0, reply));
            }
            WsOp::Recv(reply) if o.peer_closed => {
                reply.complete(Err(NetError::Protocol("websocket closed".into())));
            }
            WsOp::Recv(reply) => o.recvq.push_back(reply),
        }
    }

    fn remove(&self, easy: RawEasy) {
        // SAFETY: easy was added to this multi; removing twice is harmless.
        let _ = unsafe { (self.api.multi_remove)(self.multi, easy) };
    }

    fn drain_done(&mut self) {
        loop {
            let mut left = 0;
            // SAFETY: reactor thread; message valid until the next multi call.
            let msg = unsafe { (self.api.multi_info_read)(self.multi, &mut left) };
            // SAFETY: non-null message from curl_multi_info_read.
            let Some(msg) = (unsafe { msg.as_ref() }) else {
                break;
            };
            if msg.msg != CURLMSG_DONE {
                continue;
            }
            // SAFETY: for CURLMSG_DONE the `result` member is the active one.
            let result = unsafe { msg.data.result };
            let easy = msg.easy_handle;
            let mut id: *mut c_void = ptr::null_mut();
            // SAFETY: CURLINFO_PRIVATE writes one pointer (we stored the id).
            let _ = unsafe {
                (self.api.easy_getinfo)(easy, CURLINFO_PRIVATE, &mut id as *mut *mut c_void)
            };
            self.remove(easy);
            let id = id as usize;
            if let Some(mut tb) = self.http.remove(&id) {
                // SAFETY: removed from multi → no callbacks.
                unsafe { tb.get() }.finish(result);
            } else if let Some(ws) = self.ws.remove(&id) {
                self.ws_connected(ws, result);
            }
        }
    }

    fn ws_connected(&mut self, mut ws: Ws, result: CurlCode) {
        let WsState::Connecting { reply, handle, .. } =
            std::mem::replace(&mut ws.state, WsState::Open(Box::new(WsOpen::new(-1))))
        else {
            return;
        };
        let code = ws.easy.info_long(CURLINFO_RESPONSE_CODE);
        let outcome = if result != CURLE_OK {
            Err(map_code(
                result,
                self.api.strerror(result),
                ws.easy.info_long(CURLINFO_OS_ERRNO),
            ))
        } else if code != 101 {
            Err(NetError::Protocol(format!(
                "websocket upgrade failed: HTTP {code}"
            )))
        } else {
            ws.easy
                .active_socket()
                .ok_or_else(|| NetError::io("websocket: no active socket"))
        };
        match outcome {
            Ok(sock) => {
                ws.state = WsState::Open(Box::new(WsOpen::new(sock)));
                let id = ws.id;
                self.ws.insert(id, ws);
                reply.complete(Ok(WsConnection::new(PlatformWebSocket { id, handle })));
            }
            Err(e) => reply.complete(Err(e)),
        }
    }

    fn service_ws(&mut self) {
        let (Some(send), Some(recv)) = (self.api.ws_send, self.api.ws_recv) else {
            return;
        };
        for ws in self.ws.values_mut() {
            if let WsState::Open(o) = &mut ws.state
                && o.dead.is_none()
            {
                o.service(&ws.easy, send, recv);
            }
        }
    }

    fn shutdown(&mut self) {
        // Stop cross-thread wakeups before the multi is freed.
        *lock(&self.handle.wake) = None;
        for (_, mut tb) in self.http.drain() {
            // SAFETY: reactor thread, outside callbacks.
            let t = unsafe { tb.get() };
            // SAFETY: valid easy + multi.
            let _ = unsafe { (self.api.multi_remove)(self.multi, t.easy.raw()) };
            t.finish(CURLE_ABORTED_BY_CALLBACK);
        }
        for (_, mut ws) in self.ws.drain() {
            // SAFETY: valid easy + multi (no-op if already removed).
            let _ = unsafe { (self.api.multi_remove)(self.multi, ws.easy.raw()) };
            if let WsState::Open(o) = &mut ws.state {
                o.kill(NetError::Cancelled);
            }
        }
        // SAFETY: all easies removed; multi owned by this thread.
        let _ = unsafe { (self.api.multi_cleanup)(self.multi) };
        if !self.share.is_null() {
            // SAFETY: no easy references the share anymore.
            let _ = unsafe { (self.api.share_cleanup)(self.share) };
        }
    }
}

// —— Client ——————————————————————————————————————————————————————————

struct Runtime {
    handle: Arc<Handle>,
    thread: Option<JoinHandle<()>>,
}

/// Lazy curl multi + reactor — `Client::new` does not start a thread.
pub struct PlatformClient {
    limits: StreamLimits,
    http_version: HttpVersionPref,
    tcp_keepalive: bool,
    max_connects: Option<u32>,
    insecure_skip_verify: bool,
    use_cookies: bool,
    proxy: ProxyOptions,
    network_qos: qos::Qos,
    runtime: Mutex<Option<Runtime>>,
}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        let _ = curl()?;
        Ok(Self {
            limits: StreamLimits::from(options),
            http_version: options.http_version,
            tcp_keepalive: options.platform.tcp_keepalive,
            max_connects: options.platform.max_connects,
            insecure_skip_verify: options.insecure_skip_verify,
            use_cookies: options.use_cookies,
            proxy: options.proxy.clone(),
            network_qos: options.network_qos,
            runtime: Mutex::new(None),
        })
    }

    fn handle(&self) -> Result<Arc<Handle>, NetError> {
        let mut slot = lock(&self.runtime);
        if let Some(rt) = slot.as_ref() {
            return Ok(Arc::clone(&rt.handle));
        }
        let rt = self.start()?;
        let handle = Arc::clone(&rt.handle);
        *slot = Some(rt);
        Ok(handle)
    }

    fn start(&self) -> Result<Runtime, NetError> {
        let api = curl()?;
        // SAFETY: plain constructor.
        let multi = NonNull::new(unsafe { (api.multi_init)() })
            .ok_or_else(|| NetError::io("curl_multi_init failed"))?;
        if let Some(n) = self.max_connects {
            // SAFETY: CURLMOPT_MAXCONNECTS takes a `long`.
            let _ =
                unsafe { (api.multi_setopt)(multi.as_ptr(), CURLMOPT_MAXCONNECTS, n as c_long) };
        }
        // One multi already shares connections + DNS; the share handle only
        // carries the cookie jar and TLS sessions across easy handles. All
        // users run on the reactor thread, so no lock callbacks are needed.
        // SAFETY: plain constructor (null on OOM → run without sharing).
        let share = unsafe { (api.share_init)() };
        if !share.is_null() {
            // SAFETY: CURLSHOPT_SHARE takes a `long` lock-data id.
            let _ =
                unsafe { (api.share_setopt)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_SSL_SESSION) };
            if self.use_cookies {
                // SAFETY: as above.
                let _ =
                    unsafe { (api.share_setopt)(share, CURLSHOPT_SHARE, CURL_LOCK_DATA_COOKIE) };
            }
        }
        let (tx, rx) = mpsc::channel();
        let handle = Arc::new(Handle {
            api,
            cmd: tx,
            wake: Mutex::new(Some(MultiPtr(multi))),
        });
        let reactor = Reactor {
            api,
            multi: multi.as_ptr(),
            share,
            handle: Arc::clone(&handle),
            http: HashMap::new(),
            ws: HashMap::new(),
            fds: Vec::new(),
        };
        let reactor = SendReactor(reactor);
        let thread = thread::Builder::new()
            .name("net-curl".into())
            .qos(self.network_qos)
            .spawn(move || reactor.run(&rx))
            .map_err(NetError::from)?;
        Ok(Runtime {
            handle,
            thread: Some(thread),
        })
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let handle = self.handle()?;
        let api = curl()?;
        let (tx, body) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let tb = self.prepare(api, id, &req, tx.clone(), meta_tx)?;
        tx.set_control(Arc::new(Control {
            id,
            handle: Arc::clone(&handle),
        }));
        drop(tx);
        handle.post(Cmd::Start(tb))?;
        // `body` lives in this future: dropping the future cancels the transfer.
        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body,
        })
    }

    fn prepare(
        &self,
        api: &'static Api,
        id: usize,
        req: &Request,
        tx: ChunkSender,
        meta: OneshotSender<ResponseMeta>,
    ) -> Result<TransferBox, NetError> {
        let easy = Easy::new(api)?;
        let headers = SList::from_headers(api, &req.headers)?;
        let body = request_body(req).cloned();
        let mut tb = TransferBox::new(Transfer {
            easy,
            id,
            _headers: headers,
            _body: body,
            tx,
            meta: Some(meta),
            resp_headers: HeaderMap::new(),
            status: None,
            follow: req.options.follow_redirects,
            curl_paused: false,
            errbuf: [0; CURL_ERROR_SIZE],
        });
        let raw = tb.0.as_ptr();
        // SAFETY: freshly created, not on any multi → no callback aliasing.
        let t = unsafe { tb.get() };
        let e = &t.easy;
        e.str(CURLOPT_URL, &cstring(&req.url, "url")?)?;
        // SAFETY: id smuggled as an opaque pointer value; never dereferenced.
        unsafe { e.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
        // SAFETY: errbuf lives inside the boxed transfer, which outlives the easy.
        unsafe { e.ptr(CURLOPT_ERRORBUFFER, t.errbuf.as_ptr().cast()) }?;
        e.callback(CURLOPT_WRITEFUNCTION, write_cb)?;
        e.callback(CURLOPT_HEADERFUNCTION, header_cb)?;
        // SAFETY: the transfer box outlives the easy (easy is its first field).
        unsafe { e.ptr(CURLOPT_WRITEDATA, raw.cast()) }?;
        // SAFETY: as above.
        unsafe { e.ptr(CURLOPT_HEADERDATA, raw.cast()) }?;
        if !t._headers.raw.is_null() {
            // SAFETY: slist owned by the transfer, freed after the easy.
            unsafe { e.ptr(CURLOPT_HTTPHEADER, t._headers.raw) }?;
        }

        let custom = match req.method.as_str() {
            "GET" => {
                e.long(CURLOPT_HTTPGET, 1)?;
                false
            }
            "HEAD" => {
                e.long(CURLOPT_NOBODY, 1)?;
                false
            }
            "POST" => {
                e.long(CURLOPT_POST, 1)?;
                false
            }
            m => {
                e.str(CURLOPT_CUSTOMREQUEST, &cstring(m, "method")?)?;
                true
            }
        };
        if let Some(body) = &t._body {
            // SAFETY: body bytes owned by the transfer (not copied by curl).
            unsafe { e.ptr(CURLOPT_POSTFIELDS, body.as_ptr().cast()) }?;
            e.off(CURLOPT_POSTFIELDSIZE_LARGE, body.len() as i64)?;
        } else if req.method == http::Method::POST {
            // Without POSTFIELDS curl would read the body from stdin.
            // SAFETY: static empty string.
            unsafe { e.ptr(CURLOPT_POSTFIELDS, c"".as_ptr().cast()) }?;
            e.off(CURLOPT_POSTFIELDSIZE_LARGE, 0)?;
        }

        if req.options.follow_redirects {
            let obey = custom && api.version_num >= 0x08_0d_00;
            e.long(
                CURLOPT_FOLLOWLOCATION,
                if obey { CURLFOLLOW_OBEYCODE } else { 1 },
            )?;
            e.long(CURLOPT_MAXREDIRS, 20)?;
        }
        if !req.headers.contains_key(http::header::ACCEPT_ENCODING) {
            e.str(CURLOPT_ACCEPT_ENCODING, c"")?; // every encoding curl supports
        }
        e.long(CURLOPT_HTTP_VERSION, api.http_version(self.http_version))?;
        e.long(CURLOPT_PIPEWAIT, 1)?; // prefer multiplexing over new connections
        e.long(CURLOPT_SUPPRESS_CONNECT_HEADERS, 1)?;
        e.long(CURLOPT_TCP_KEEPALIVE, c_long::from(self.tcp_keepalive))?;
        if req.options.platform.forbid_reuse {
            e.long(CURLOPT_FORBID_REUSE, 1)?;
        }
        if let Some(timeout) = req.options.timeout {
            e.timeout(timeout)?;
        }
        self.common(e, &req.url, req.options.use_cookies)?;
        Ok(tb)
    }

    /// Options shared by HTTP transfers and WebSocket upgrades.
    fn common(&self, e: &Easy, url: &str, cookies: bool) -> Result<(), NetError> {
        if self.insecure_skip_verify {
            e.long(CURLOPT_SSL_VERIFYPEER, 0)?;
            e.long(CURLOPT_SSL_VERIFYHOST, 0)?;
        }
        e.set_proxy(&self.proxy, url)?;
        if cookies {
            // Empty COOKIEFILE enables the in-memory cookie engine (no disk jar).
            e.str(CURLOPT_COOKIEFILE, c"")?;
        }
        Ok(())
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        let api = curl()?;
        if api.ws_send.is_none() || api.ws_recv.is_none() {
            return Err(NetError::Unsupported(
                "libcurl websocket (need curl ≥ 7.86)",
            ));
        }
        let handle = self.handle()?;
        let url = ws_url(&req.url)?;
        let easy = Easy::new(api)?;
        let headers = SList::from_headers(api, &req.headers)?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        easy.str(CURLOPT_URL, &cstring(&url, "url")?)?;
        easy.long(CURLOPT_CONNECT_ONLY, 2)?;
        // SAFETY: opaque id value, never dereferenced.
        unsafe { easy.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
        if !headers.raw.is_null() {
            // SAFETY: slist owned by the `Ws` entry, freed after the easy.
            unsafe { easy.ptr(CURLOPT_HTTPHEADER, headers.raw) }?;
        }
        if let Some(timeout) = req.options.timeout {
            // Applies to the handshake only (connect-only transfer ends at 101).
            easy.timeout(timeout)?;
        }
        self.common(&easy, &url, req.options.use_cookies)?;
        let (reply, rx) = Oneshot::channel();
        handle.post(Cmd::WsConnect(Box::new(Ws {
            easy,
            id,
            state: WsState::Connecting {
                _headers: headers,
                reply,
                handle: Arc::clone(&handle),
            },
        })))?;
        rx.await
    }
}

/// Moves the reactor (raw multi / share pointers) onto its thread.
struct SendReactor(Reactor);

// SAFETY: the multi / share handles are used exclusively by the reactor
// thread after this move (other threads only call curl_multi_wakeup).
unsafe impl Send for SendReactor {}

impl SendReactor {
    fn run(self, rx: &Receiver<Cmd>) {
        self.0.run(rx);
    }
}

impl Drop for PlatformClient {
    fn drop(&mut self) {
        let Some(mut rt) = lock(&self.runtime).take() else {
            return;
        };
        let _ = rt.handle.post(Cmd::Shutdown);
        if let Some(t) = rt.thread.take() {
            let _ = t.join();
        }
    }
}

/// Owned WebSocket handled by the client's reactor.
pub struct PlatformWebSocket {
    id: usize,
    handle: Arc<Handle>,
}

impl PlatformWebSocket {
    async fn op_send(&self, buf: Bytes, flags: c_uint) -> Result<(), NetError> {
        let (tx, rx) = Oneshot::channel();
        self.handle
            .post(Cmd::Ws(self.id, WsOp::Send(buf, flags, tx)))?;
        rx.await
    }

    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (buf, flags) = match message {
            WsMessage::Text(b) => (b, CURLWS_TEXT),
            WsMessage::Binary(b) => (b, CURLWS_BINARY),
            WsMessage::Ping(b) => (b, CURLWS_PING),
            WsMessage::Pong(b) => (b, CURLWS_PONG),
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                return self.close(code, &reason).await;
            }
        };
        self.op_send(buf, flags).await
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        let (tx, rx) = Oneshot::channel();
        self.handle.post(Cmd::Ws(self.id, WsOp::Recv(tx)))?;
        rx.await
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason.as_bytes());
        self.op_send(Bytes::from(payload), CURLWS_CLOSE).await
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::WsDrop(self.id));
    }
}

fn ws_url(url: &str) -> Result<String, NetError> {
    if url.starts_with("ws://") || url.starts_with("wss://") {
        Ok(url.to_owned())
    } else if let Some(rest) = url.strip_prefix("http://") {
        Ok(format!("ws://{rest}"))
    } else if let Some(rest) = url.strip_prefix("https://") {
        Ok(format!("wss://{rest}"))
    } else {
        Err(NetError::Invalid(
            "websocket url must be ws://, wss://, or http(s)://".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_block_rules() {
        let mut h = HeaderMap::new();
        assert!(!is_final_block(100, &h, true));
        assert!(is_final_block(200, &h, true));
        assert!(
            is_final_block(302, &h, true),
            "no Location → curl won't follow"
        );
        h.insert(http::header::LOCATION, "/x".parse().unwrap());
        assert!(!is_final_block(302, &h, true));
        assert!(is_final_block(302, &h, false));
        assert!(is_final_block(304, &h, true));
    }

    #[test]
    fn close_payload() {
        assert_eq!(parse_close(&[0x03, 0xe8, b'o', b'k']), (1000, "ok".into()));
        assert_eq!(parse_close(&[]), (1005, String::new()));
    }

    #[test]
    fn ws_urls() {
        assert_eq!(ws_url("https://a/b").unwrap(), "wss://a/b");
        assert_eq!(ws_url("ws://a").unwrap(), "ws://a");
        assert!(ws_url("ftp://a").is_err());
    }
}
