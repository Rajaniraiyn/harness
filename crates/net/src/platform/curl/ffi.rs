//! The libcurl FFI surface: option numbers, `dlopen` of the library and
//! the owned easy / slist handles.
//!
//! Every number below is the value in `curl/curl.h` (stable ABI since
//! 7.x); `curl_easy_setopt` & co. are C variadics and are declared as such
//! (calling a variadic through a non-variadic pointer is UB on some ABIs).

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_short, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

use crate::http::{HeaderMap, Version};

use super::gate::{self, CurlVersion, since};
use crate::error::{NetError, TimeoutPhase};
use crate::exchange::Connection;
use crate::policy::{EffectiveTimeouts, ProxyOptions, ProxyScheme, ProxyUrl, millis};

pub(super) type CurlCode = c_int;
pub(super) type RawEasy = *mut c_void;
pub(super) type RawMulti = *mut c_void;
pub(super) type RawShare = *mut c_void;
pub(super) type RawSlist = *mut c_void;
pub(super) type Socket = c_int;

/// `curl_write_callback` (WRITE / HEADERFUNCTION).
pub(super) type DataCb = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
/// `curl_prereq_callback` (curl ≥ 7.80).
pub(super) type PrereqCb =
    unsafe extern "C" fn(*mut c_void, *mut c_char, *mut c_char, c_int, c_int) -> c_int;

/// `CURLOPTTYPE_LONG` option: the variadic argument is a `long`.
#[derive(Clone, Copy)]
pub(super) struct LongOpt(c_int);
/// `CURLOPTTYPE_OFF_T` option: the argument is a `curl_off_t` (`i64`).
#[derive(Clone, Copy)]
pub(super) struct OffOpt(c_int);
/// `CURLOPTTYPE_STRINGPOINT` option: a C string curl copies.
#[derive(Clone, Copy)]
pub(super) struct StrOpt(c_int);
/// `CURLOPTTYPE_OBJECTPOINT` / `CBPOINT` option: a pointer curl keeps.
#[derive(Clone, Copy)]
pub(super) struct PtrOpt(c_int);

pub(super) const CURLOPT_WRITEDATA: PtrOpt = PtrOpt(10001);
pub(super) const CURLOPT_URL: StrOpt = StrOpt(10002);
pub(super) const CURLOPT_PROXY: StrOpt = StrOpt(10004);
pub(super) const CURLOPT_ERRORBUFFER: PtrOpt = PtrOpt(10010);
/// Not copied by curl (unlike the `StrOpt`s).
pub(super) const CURLOPT_POSTFIELDS: PtrOpt = PtrOpt(10015);
pub(super) const CURLOPT_HTTPHEADER: PtrOpt = PtrOpt(10023);
pub(super) const CURLOPT_HEADERDATA: PtrOpt = PtrOpt(10029);
pub(super) const CURLOPT_COOKIEFILE: StrOpt = StrOpt(10031);
pub(super) const CURLOPT_CUSTOMREQUEST: StrOpt = StrOpt(10036);
pub(super) const CURLOPT_SHARE: PtrOpt = PtrOpt(10100);
pub(super) const CURLOPT_ACCEPT_ENCODING: StrOpt = StrOpt(10102);
pub(super) const CURLOPT_PRIVATE: PtrOpt = PtrOpt(10103);
pub(super) const CURLOPT_NOPROXY: StrOpt = StrOpt(10177);
pub(super) const CURLOPT_PREREQDATA: PtrOpt = PtrOpt(10313);
pub(super) const CURLOPT_LOW_SPEED_LIMIT: LongOpt = LongOpt(19);
pub(super) const CURLOPT_LOW_SPEED_TIME: LongOpt = LongOpt(20);
pub(super) const CURLOPT_NOBODY: LongOpt = LongOpt(44);
pub(super) const CURLOPT_POST: LongOpt = LongOpt(47);
pub(super) const CURLOPT_SSL_VERIFYPEER: LongOpt = LongOpt(64);
pub(super) const CURLOPT_FORBID_REUSE: LongOpt = LongOpt(75);
pub(super) const CURLOPT_SSL_VERIFYHOST: LongOpt = LongOpt(81);
pub(super) const CURLOPT_HTTP_VERSION: LongOpt = LongOpt(84);
pub(super) const CURLOPT_BUFFERSIZE: LongOpt = LongOpt(98);
pub(super) const CURLOPT_NOSIGNAL: LongOpt = LongOpt(99);
pub(super) const CURLOPT_CONNECTTIMEOUT_MS: LongOpt = LongOpt(156);
pub(super) const CURLOPT_TCP_KEEPALIVE: LongOpt = LongOpt(213);
pub(super) const CURLOPT_TCP_KEEPIDLE: LongOpt = LongOpt(214);
pub(super) const CURLOPT_TCP_KEEPINTVL: LongOpt = LongOpt(215);
pub(super) const CURLOPT_SSL_OPTIONS: LongOpt = LongOpt(216);
pub(super) const CURLOPT_PIPEWAIT: LongOpt = LongOpt(237);
pub(super) const CURLOPT_SUPPRESS_CONNECT_HEADERS: LongOpt = LongOpt(265);
pub(super) const CURLOPT_WRITEFUNCTION: c_int = 20011;
pub(super) const CURLOPT_HEADERFUNCTION: c_int = 20079;
pub(super) const CURLOPT_PREREQFUNCTION: c_int = 20312;
pub(super) const CURLOPT_POSTFIELDSIZE_LARGE: OffOpt = OffOpt(30120);

pub(super) const CURLINFO_PRIVATE: c_int = 0x10_0000 + 21;
const CURLINFO_LOCAL_IP: c_int = 0x10_0000 + 41;
pub(super) const CURLINFO_RESPONSE_CODE: c_int = 0x20_0000 + 2;
pub(super) const CURLINFO_OS_ERRNO: c_int = 0x20_0000 + 25;
/// Connections opened for the transfer (0 = it reused a pooled one).
const CURLINFO_NUM_CONNECTS: c_int = 0x20_0000 + 26;
const CURLINFO_HTTP_VERSION: c_int = 0x20_0000 + 46;
#[cfg(feature = "ws")]
const CURLINFO_ACTIVESOCKET: c_int = 0x50_0000 + 44;
/// Start → just before the request is sent (connect + TLS + proxy done).
const CURLINFO_PRETRANSFER_TIME_T: c_int = 0x60_0000 + 53;

const CURL_GLOBAL_DEFAULT: c_long = 3;
pub(super) const CURLSSLOPT_EARLYDATA: c_long = 1 << 6;
pub(super) const CURL_ERROR_SIZE: usize = 256;
pub(super) const CURL_PREREQFUNC_OK: c_int = 0;
pub(super) const CURL_WRITEFUNC_PAUSE: usize = 0x1000_0001;
pub(super) const CURLPAUSE_CONT: c_int = 0;
pub(super) const CURLMOPT_MAX_HOST_CONNECTIONS: c_int = 7;
pub(super) const CURLMSG_DONE: c_int = 1;
pub(super) const CURLSHOPT_SHARE: c_int = 1;
pub(super) const CURL_LOCK_DATA_COOKIE: c_int = 2;
pub(super) const CURL_LOCK_DATA_SSL_SESSION: c_int = 4;

pub(super) const CURLE_OK: CurlCode = 0;
const CURLE_UNSUPPORTED_PROTOCOL: CurlCode = 1;
const CURLE_URL_MALFORMAT: CurlCode = 3;
const CURLE_COULDNT_RESOLVE_PROXY: CurlCode = 5;
const CURLE_COULDNT_RESOLVE_HOST: CurlCode = 6;
const CURLE_COULDNT_CONNECT: CurlCode = 7;
const CURLE_WRITE_ERROR: CurlCode = 23;
const CURLE_OPERATION_TIMEDOUT: CurlCode = 28;
const CURLE_SSL_CONNECT_ERROR: CurlCode = 35;
pub(super) const CURLE_ABORTED_BY_CALLBACK: CurlCode = 42;
const CURLE_TOO_MANY_REDIRECTS: CurlCode = 47;
const CURLE_SEND_ERROR: CurlCode = 55;
const CURLE_RECV_ERROR: CurlCode = 56;
const CURLE_PEER_FAILED_VERIFICATION: CurlCode = 60;

#[repr(C)]
pub(super) union CurlMsgData {
    pub(super) whatever: *mut c_void,
    pub(super) result: CurlCode,
}

/// `struct CURLMsg`.
#[repr(C)]
pub(super) struct CurlMsg {
    pub(super) msg: c_int,
    pub(super) easy_handle: RawEasy,
    pub(super) data: CurlMsgData,
}

/// `struct curl_waitfd`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct WaitFd {
    pub(super) fd: Socket,
    pub(super) events: c_short,
    pub(super) revents: c_short,
}

/// The declarations only `WebSockets` use.
#[cfg(feature = "ws")]
pub(super) mod ws {
    use std::ffi::{c_int, c_short, c_uint, c_void};

    use super::{CurlCode, LongOpt, RawEasy};

    pub(in crate::platform::curl) const CURLOPT_CONNECT_ONLY: LongOpt = LongOpt(141);
    pub(in crate::platform::curl) const CURL_WAIT_POLLIN: c_short = 1;
    pub(in crate::platform::curl) const CURL_WAIT_POLLOUT: c_short = 4;
    pub(in crate::platform::curl) const CURLE_GOT_NOTHING: CurlCode = 52;
    pub(in crate::platform::curl) const CURLE_AGAIN: CurlCode = 81;

    pub(in crate::platform::curl) type WsSend =
        unsafe extern "C" fn(RawEasy, *const c_void, usize, *mut usize, i64, c_uint) -> CurlCode;
    pub(in crate::platform::curl) type WsRecv = unsafe extern "C" fn(
        RawEasy,
        *mut c_void,
        usize,
        *mut usize,
        *mut *const WsFrame,
    ) -> CurlCode;

    pub(in crate::platform::curl) const CURLWS_TEXT: c_uint = 1 << 0;
    pub(in crate::platform::curl) const CURLWS_BINARY: c_uint = 1 << 1;
    pub(in crate::platform::curl) const CURLWS_CONT: c_uint = 1 << 2;
    pub(in crate::platform::curl) const CURLWS_CLOSE: c_uint = 1 << 3;
    pub(in crate::platform::curl) const CURLWS_PING: c_uint = 1 << 4;
    pub(in crate::platform::curl) const CURLWS_PONG: c_uint = 1 << 6;

    /// `struct curl_ws_frame`.
    #[repr(C)]
    pub(in crate::platform::curl) struct WsFrame {
        pub(in crate::platform::curl) age: c_int,
        pub(in crate::platform::curl) flags: c_int,
        pub(in crate::platform::curl) offset: i64,
        pub(in crate::platform::curl) bytesleft: i64,
        pub(in crate::platform::curl) len: usize,
    }
}

/// `curl_version_info_data` through its last age-0 field (`protocols`).
#[repr(C)]
struct VersionInfo {
    age: c_int,
    version: *const c_char,
    version_num: c_uint,
    host: *const c_char,
    features: c_int,
    ssl_version: *const c_char,
    ssl_version_num: c_long,
    libz_version: *const c_char,
    /// Null-terminated list of the schemes this build speaks.
    protocols: *const *const c_char,
}

/// libcurl's exports used here, resolved together at load. The library
/// stays mapped for the life of the process.
pub(super) struct Api {
    pub(super) version_num: u32,
    pub(super) features: c_int,
    pub(super) easy_init: unsafe extern "C" fn() -> RawEasy,
    pub(super) easy_cleanup: unsafe extern "C" fn(RawEasy),
    pub(super) easy_pause: unsafe extern "C" fn(RawEasy, c_int) -> CurlCode,
    pub(super) easy_setopt: unsafe extern "C" fn(RawEasy, c_int, ...) -> CurlCode,
    pub(super) easy_getinfo: unsafe extern "C" fn(RawEasy, c_int, ...) -> CurlCode,
    easy_strerror: unsafe extern "C" fn(CurlCode) -> *const c_char,
    slist_append: unsafe extern "C" fn(RawSlist, *const c_char) -> RawSlist,
    slist_free_all: unsafe extern "C" fn(RawSlist),
    pub(super) multi_init: unsafe extern "C" fn() -> RawMulti,
    pub(super) multi_cleanup: unsafe extern "C" fn(RawMulti) -> c_int,
    pub(super) multi_add: unsafe extern "C" fn(RawMulti, RawEasy) -> c_int,
    pub(super) multi_remove: unsafe extern "C" fn(RawMulti, RawEasy) -> c_int,
    pub(super) multi_perform: unsafe extern "C" fn(RawMulti, *mut c_int) -> c_int,
    pub(super) multi_info_read: unsafe extern "C" fn(RawMulti, *mut c_int) -> *mut CurlMsg,
    pub(super) multi_poll:
        unsafe extern "C" fn(RawMulti, *mut WaitFd, c_uint, c_int, *mut c_int) -> c_int,
    pub(super) multi_wakeup: unsafe extern "C" fn(RawMulti) -> c_int,
    pub(super) multi_setopt: unsafe extern "C" fn(RawMulti, c_int, ...) -> c_int,
    pub(super) share_init: unsafe extern "C" fn() -> RawShare,
    pub(super) share_cleanup: unsafe extern "C" fn(RawShare) -> c_int,
    pub(super) share_setopt: unsafe extern "C" fn(RawShare, c_int, ...) -> c_int,
    /// `None` without WebSocket support (< 7.86, or `ws` not built in).
    #[cfg(feature = "ws")]
    pub(super) ws_send: Option<ws::WsSend>,
    #[cfg(feature = "ws")]
    pub(super) ws_recv: Option<ws::WsRecv>,
    lib: libloading::Library,
}

/// The process's libcurl, loaded and initialised on first use.
pub(super) fn api() -> Result<&'static Api, NetError> {
    static API: OnceLock<Result<Api, NetError>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// The library names tried, in order.
const CANDIDATES: [&str; 3] = ["libcurl.so.4", "libcurl-gnutls.so.4", "libcurl.so"];

/// The first installed libcurl that qualifies; one that is missing or
/// refused is skipped. `Unsupported` (naming each refusal) only when every
/// library that opened was refused; an I/O error when none opened.
fn load() -> Result<Api, NetError> {
    let mut missing = String::new();
    let mut refused = Vec::new();
    for name in CANDIDATES {
        // SAFETY: libcurl's ELF initialisers are safe to run.
        let lib = match unsafe { libloading::Library::new(name) } {
            Ok(lib) => lib,
            Err(e) => {
                missing = e.to_string();
                continue;
            }
        };
        match qualify(lib) {
            Ok(api) => return init(api),
            Err(why) => refused.push(format!("{name}: {why}")),
        }
    }
    if refused.is_empty() {
        return Err(NetError::io(format!("dlopen libcurl: {missing}")));
    }
    let msg = format!(
        "no usable libcurl (need ≥ {} with asynchronous DNS): {}",
        CurlVersion(since::FLOOR),
        refused.join("; ")
    );
    // Built once per process (inside `api`'s `OnceLock`).
    Err(NetError::Unsupported(msg.leak()))
}

/// One symbol of `lib` with the type of the field it initialises.
macro_rules! sym {
    ($lib:expr, $name:literal) => {{
        // SAFETY: the field's type is the documented C prototype of the
        // symbol (curl.h, multi.h, websockets.h); the library stays loaded.
        let s = unsafe { $lib.get($name) };
        match s {
            Ok(s) => *s,
            Err(e) => return Err(e.to_string()),
        }
    }};
    (? $lib:expr, $name:literal) => {{
        // SAFETY: as above.
        let s = unsafe { $lib.get($name) };
        s.ok().map(|s| *s)
    }};
}

/// The [`Api`] of an opened library that passes [`gate::refusal`].
fn qualify(lib: libloading::Library) -> Result<Api, String> {
    let version_info: unsafe extern "C" fn(c_int) -> *const VersionInfo =
        sym!(lib, c"curl_version_info");
    // SAFETY: returns a pointer to static data (or null).
    let info = unsafe { version_info(0) };
    // SAFETY: a non-null result points at libcurl's static version struct,
    // which has every age-0 field `VersionInfo` declares.
    let info = unsafe { info.as_ref() }.ok_or("no version")?;
    if let Some(why) = gate::refusal(info.version_num, info.features) {
        return Err(why);
    }
    let multi_poll = sym!(?lib, c"curl_multi_poll").ok_or("no curl_multi_poll")?;
    let multi_wakeup = sym!(?lib, c"curl_multi_wakeup").ok_or("no curl_multi_wakeup")?;
    #[cfg(feature = "ws")]
    let (ws_send, ws_recv) = {
        // 7.86 – 8.10 builds without WebSockets still export stubs.
        // SAFETY: `protocols` is a null-terminated list of static strings.
        let ws = info.version_num >= since::WEBSOCKET
            && unsafe { lists_protocol(info.protocols, b"ws") };
        if ws {
            (sym!(?lib, c"curl_ws_send"), sym!(?lib, c"curl_ws_recv"))
        } else {
            (None, None)
        }
    };
    Ok(Api {
        version_num: info.version_num,
        features: info.features,
        easy_init: sym!(lib, c"curl_easy_init"),
        easy_cleanup: sym!(lib, c"curl_easy_cleanup"),
        easy_pause: sym!(lib, c"curl_easy_pause"),
        easy_setopt: sym!(lib, c"curl_easy_setopt"),
        easy_getinfo: sym!(lib, c"curl_easy_getinfo"),
        easy_strerror: sym!(lib, c"curl_easy_strerror"),
        slist_append: sym!(lib, c"curl_slist_append"),
        slist_free_all: sym!(lib, c"curl_slist_free_all"),
        multi_init: sym!(lib, c"curl_multi_init"),
        multi_cleanup: sym!(lib, c"curl_multi_cleanup"),
        multi_add: sym!(lib, c"curl_multi_add_handle"),
        multi_remove: sym!(lib, c"curl_multi_remove_handle"),
        multi_perform: sym!(lib, c"curl_multi_perform"),
        multi_info_read: sym!(lib, c"curl_multi_info_read"),
        multi_poll,
        multi_wakeup,
        multi_setopt: sym!(lib, c"curl_multi_setopt"),
        share_init: sym!(lib, c"curl_share_init"),
        share_cleanup: sym!(lib, c"curl_share_cleanup"),
        share_setopt: sym!(lib, c"curl_share_setopt"),
        #[cfg(feature = "ws")]
        ws_send,
        #[cfg(feature = "ws")]
        ws_recv,
        lib,
    })
}

/// `curl_global_init` for the chosen library.
fn init(api: Api) -> Result<Api, NetError> {
    let global_init: unsafe extern "C" fn(c_long) -> CurlCode = {
        // SAFETY: documented prototype; the library is loaded (in `api`).
        let s = unsafe { api.lib.get(c"curl_global_init") };
        *s.map_err(|e| NetError::io(e.to_string()))?
    };
    // SAFETY: called once per process (inside `api`'s `OnceLock`) before
    // any other curl call that needs it. Before 7.84 it is not thread-safe
    // against another library initialising libcurl at the same moment,
    // libcurl's own contract for its embedder.
    let rc = unsafe { global_init(CURL_GLOBAL_DEFAULT) };
    if rc != CURLE_OK {
        return Err(NetError::io(format!("curl_global_init failed ({rc})")));
    }
    Ok(api)
}

/// Does a `curl_version_info_data::protocols` list name `protocol`?
///
/// # Safety
/// `list` is null or a null-terminated array of NUL-terminated strings.
#[cfg(feature = "ws")]
unsafe fn lists_protocol(mut list: *const *const c_char, protocol: &[u8]) -> bool {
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
        let name = unsafe { CStr::from_ptr(entry) };
        if name.to_bytes().eq_ignore_ascii_case(protocol) {
            return true;
        }
        // SAFETY: `entry` was not the terminator, so a next slot exists.
        list = unsafe { list.add(1) };
    }
}

impl Api {
    pub(super) fn strerror(&self, code: CurlCode) -> String {
        // SAFETY: returns a static NUL-terminated string for any code.
        let p = unsafe { (self.easy_strerror)(code) };
        if p.is_null() {
            return format!("curl error {code}");
        }
        // SAFETY: non-null, static, NUL-terminated.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    pub(super) fn check(&self, code: CurlCode) -> Result<(), NetError> {
        if code == CURLE_OK {
            Ok(())
        } else {
            Err(map_code(
                code,
                self.strerror(code),
                0,
                TimeoutPhase::Connect,
            ))
        }
    }
}

/// A curl result as a [`NetError`]. `phase`: which deadline a curl timeout
/// means here (curl reports one code); `os_errno`: `CURLINFO_OS_ERRNO`.
pub(super) fn map_code(
    code: CurlCode,
    msg: String,
    os_errno: c_long,
    phase: TimeoutPhase,
) -> NetError {
    match code {
        CURLE_OPERATION_TIMEDOUT => NetError::timeout(phase),
        CURLE_COULDNT_RESOLVE_HOST | CURLE_COULDNT_RESOLVE_PROXY => NetError::Dns(msg),
        CURLE_COULDNT_CONNECT => NetError::Connect(msg),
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
        CURLE_TOO_MANY_REDIRECTS => NetError::TooManyRedirects,
        // The errno is stale for any code but a socket failure.
        CURLE_SEND_ERROR | CURLE_RECV_ERROR if os_errno != 0 => NetError::os(os_errno as i32, msg),
        _ => NetError::backend("curl", i64::from(code), msg),
    }
}

pub(super) fn cstring(s: &str, what: &str) -> Result<CString, NetError> {
    CString::new(s).map_err(|_| NetError::Invalid(format!("{what} contains NUL")))
}

/// Owned easy handle. Used by one thread at a time (creator, then the
/// reactor after hand-off).
pub(super) struct Easy {
    pub(super) api: &'static Api,
    raw: NonNull<c_void>,
}

// SAFETY: a curl easy handle may move between threads as long as it is not
// used concurrently; ownership guarantees that.
unsafe impl Send for Easy {}

impl Easy {
    pub(super) fn new(api: &'static Api) -> Result<Self, NetError> {
        // SAFETY: plain constructor; null means OOM.
        let raw = unsafe { (api.easy_init)() };
        let raw = NonNull::new(raw).ok_or_else(|| NetError::io("curl_easy_init failed"))?;
        let easy = Self { api, raw };
        easy.long(CURLOPT_NOSIGNAL, 1)?;
        Ok(easy)
    }

    #[inline]
    pub(super) fn raw(&self) -> RawEasy {
        self.raw.as_ptr()
    }

    pub(super) fn long(&self, opt: LongOpt, v: c_long) -> Result<(), NetError> {
        // SAFETY: `opt` is a CURLOPTTYPE_LONG option; the argument is a `long`.
        let rc = unsafe { (self.api.easy_setopt)(self.raw(), opt.0, v) };
        self.api.check(rc)
    }

    pub(super) fn off(&self, opt: OffOpt, v: i64) -> Result<(), NetError> {
        // SAFETY: CURLOPTTYPE_OFF_T option; the argument is a `curl_off_t`.
        let rc = unsafe { (self.api.easy_setopt)(self.raw(), opt.0, v) };
        self.api.check(rc)
    }

    fn set_str(&self, opt: StrOpt, v: &CStr) -> CurlCode {
        // SAFETY: CURLOPTTYPE_STRINGPOINT option; curl copies the string.
        unsafe { (self.api.easy_setopt)(self.raw(), opt.0, v.as_ptr()) }
    }

    pub(super) fn str(&self, opt: StrOpt, v: &CStr) -> Result<(), NetError> {
        self.api.check(self.set_str(opt, v))
    }

    /// A string option this build may lack: then it stays unset, which is
    /// fine where it only toggles a feature the build lacks.
    pub(super) fn str_if_built(&self, opt: StrOpt, v: &CStr) -> Result<(), NetError> {
        match self.set_str(opt, v) {
            code if gate::not_in_build(code) => Ok(()),
            code => self.api.check(code),
        }
    }

    pub(super) fn set_url(&self, url: &str) -> Result<(), NetError> {
        self.str(CURLOPT_URL, &cstring(url, "url")?)
    }

    /// # Safety
    /// `v` stays valid for as long as curl may use it.
    pub(super) unsafe fn ptr(&self, opt: PtrOpt, v: *const c_void) -> Result<(), NetError> {
        // SAFETY: the caller guarantees the lifetime; the option takes a pointer.
        let rc = unsafe { (self.api.easy_setopt)(self.raw(), opt.0, v) };
        self.api.check(rc)
    }

    /// WRITE / HEADERFUNCTION, passed as a `curl_write_callback`.
    pub(super) fn data_callback(&self, opt: c_int, cb: DataCb) -> Result<(), NetError> {
        // SAFETY: `opt` is a write-callback option; fn items are 'static.
        let rc = unsafe { (self.api.easy_setopt)(self.raw(), opt, cb) };
        self.api.check(rc)
    }

    /// `CURLOPT_PREREQFUNCTION`, passed as a `curl_prereq_callback`.
    pub(super) fn prereq_callback(&self, cb: PrereqCb) -> Result<(), NetError> {
        // SAFETY: exact prototype of the option; fn items are 'static.
        let rc = unsafe { (self.api.easy_setopt)(self.raw(), CURLOPT_PREREQFUNCTION, cb) };
        self.api.check(rc)
    }

    /// Native connect + idle deadlines (the total deadline is the core's).
    pub(super) fn timeouts(
        &self,
        connect: std::time::Duration,
        idle: Option<std::time::Duration>,
    ) -> Result<(), NetError> {
        let max = i32::MAX as u64;
        self.long(CURLOPT_CONNECTTIMEOUT_MS, millis(connect, max) as c_long)?;
        if let Some(d) = idle {
            // Abort when < 1 byte/s arrives for `idle` (whole seconds).
            self.long(CURLOPT_LOW_SPEED_LIMIT, 1)?;
            self.long(
                CURLOPT_LOW_SPEED_TIME,
                millis(d, max).div_ceil(1000) as c_long,
            )?;
        }
        Ok(())
    }

    /// Idle once the request was about to be sent (connect + TLS done),
    /// else connect.
    pub(super) fn timeout_phase(&self) -> TimeoutPhase {
        let mut us: i64 = 0;
        // SAFETY: a CURLINFO_OFF_T query writes one `curl_off_t`.
        let rc = unsafe {
            (self.api.easy_getinfo)(self.raw(), CURLINFO_PRETRANSFER_TIME_T, &raw mut us)
        };
        if rc == CURLE_OK && us > 0 {
            TimeoutPhase::Idle
        } else {
            TimeoutPhase::Connect
        }
    }

    /// Attach a share handle. Reactor thread only: without lock callbacks
    /// the share is never touched concurrently.
    pub(super) fn attach_share(&self, share: RawShare) {
        if !share.is_null() {
            // SAFETY: the share outlives every easy (cleaned up after them).
            let _ = unsafe { self.ptr(CURLOPT_SHARE, share) };
        }
    }

    pub(super) fn info_long(&self, info: c_int) -> c_long {
        let mut v: c_long = 0;
        // SAFETY: a CURLINFO_LONG query writes one `long`.
        let _ = unsafe { (self.api.easy_getinfo)(self.raw(), info, &raw mut v) };
        v
    }

    #[cfg(feature = "ws")]
    pub(super) fn active_socket(&self) -> Option<Socket> {
        let mut s: Socket = -1;
        // SAFETY: CURLINFO_ACTIVESOCKET writes one `curl_socket_t` (int on Linux).
        let rc = unsafe { (self.api.easy_getinfo)(self.raw(), CURLINFO_ACTIVESOCKET, &raw mut s) };
        (rc == CURLE_OK && s >= 0).then_some(s)
    }

    /// Whether the transfer opened its connection or reused a pooled one;
    /// a new one feeds its local address to [`crate::network::local_address`].
    pub(super) fn connection(&self) -> Connection {
        if self.info_long(CURLINFO_NUM_CONNECTS) == 0 {
            return Connection::Pooled;
        }
        let mut p: *const c_char = ptr::null();
        // SAFETY: a CURLINFO_STRING query writes one `char *` owned by the easy.
        let rc = unsafe { (self.api.easy_getinfo)(self.raw(), CURLINFO_LOCAL_IP, &raw mut p) };
        if rc == CURLE_OK && !p.is_null() {
            // SAFETY: non-null, NUL-terminated, valid until the next call on this easy.
            let ip = unsafe { CStr::from_ptr(p) };
            crate::network::local_address(&ip.to_string_lossy());
        }
        Connection::Dialed
    }

    pub(super) fn http_version(&self) -> Option<Version> {
        match self.info_long(CURLINFO_HTTP_VERSION) {
            1 => Some(Version::Http10),
            2 => Some(Version::Http11),
            3 => Some(Version::Http2),
            30 => Some(Version::Http3),
            _ => None,
        }
    }

    /// The proxy route for `target`, decided per hop with the bypass
    /// matcher every backend shares (curl's NOPROXY has no `<local>`).
    pub(super) fn set_proxy(
        &self,
        proxy: &ProxyOptions,
        target: &crate::url::Url,
    ) -> Result<(), NetError> {
        match proxy {
            ProxyOptions::Custom(c) => {
                let host = crate::util::unbracket(target.host()).to_ascii_lowercase();
                let Some(p) = c.for_target(target).filter(|_| !c.bypasses(&host)) else {
                    return self.str_if_built(CURLOPT_PROXY, c"");
                };
                let url = format!("{}://{p}", proxy_scheme(self.api, p)?);
                self.str(CURLOPT_PROXY, &cstring(&url, "proxy")?)?;
                // Empty: no `no_proxy` environment either.
                self.str(CURLOPT_NOPROXY, c"")
            }
            ProxyOptions::None => self.str_if_built(CURLOPT_PROXY, c""),
            // System: curl honours the `*_proxy` environment.
            _ => Ok(()),
        }
    }
}

/// Scheme curl uses to reach an explicit proxy: `https` (TLS to the proxy)
/// only where the build has it, never silently plaintext.
fn proxy_scheme(api: &Api, proxy: &ProxyUrl) -> Result<&'static str, NetError> {
    if proxy.scheme() == ProxyScheme::Http {
        Ok("http")
    } else if api.features & gate::CURL_VERSION_HTTPS_PROXY != 0 {
        Ok("https")
    } else {
        Err(NetError::Unsupported(
            "https:// proxy (libcurl without HTTPS-proxy support)",
        ))
    }
}

impl Drop for Easy {
    fn drop(&mut self) {
        // SAFETY: owned handle, removed from any multi first.
        unsafe { (self.api.easy_cleanup)(self.raw()) };
    }
}

/// Native deadlines of `t` for an HTTP transfer.
pub(super) fn http_timeouts(e: &Easy, t: EffectiveTimeouts) -> Result<(), NetError> {
    e.timeouts(t.connect, t.idle)
}

/// Owned `curl_slist`.
pub(super) struct SList {
    api: &'static Api,
    pub(super) raw: RawSlist,
}

// SAFETY: a plain heap list, used by one thread at a time.
unsafe impl Send for SList {}

impl SList {
    pub(super) fn new(api: &'static Api) -> Self {
        Self {
            api,
            raw: ptr::null_mut(),
        }
    }

    pub(super) fn append(&mut self, line: &CStr) -> Result<(), NetError> {
        // SAFETY: curl copies `line`; returns the new head or null on OOM.
        let head = unsafe { (self.api.slist_append)(self.raw, line.as_ptr()) };
        if head.is_null() {
            return Err(NetError::io("curl_slist_append failed"));
        }
        self.raw = head;
        Ok(())
    }

    /// `name: value` lines; empty values use curl's `name;` syntax.
    pub(super) fn from_headers(api: &'static Api, headers: &HeaderMap) -> Result<Self, NetError> {
        let mut list = Self::new(api);
        let mut line = Vec::with_capacity(128);
        for (name, value) in headers {
            line.clear();
            header_line(&mut line, name.as_str().as_bytes(), value.as_bytes());
            let line = CStr::from_bytes_with_nul(&line)
                .map_err(|_| NetError::Invalid("header contains NUL".into()))?;
            list.append(line)?;
        }
        Ok(list)
    }
}

/// One `CURLOPT_HTTPHEADER` entry, NUL-terminated.
pub(super) fn header_line(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.extend_from_slice(name);
    if value.is_empty() {
        out.push(b';');
    } else {
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
    }
    out.push(0);
}

impl Drop for SList {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: owned list; no easy references it any more (owners
            // drop the easy first).
            unsafe { (self.api.slist_free_all)(self.raw) };
        }
    }
}

/// `CURLOPT_ERRORBUFFER` target: its own heap block, which curl writes
/// through a raw pointer outside every Rust borrow of the transfer.
pub(super) struct ErrBuf(NonNull<[c_char; CURL_ERROR_SIZE]>);

// SAFETY: a plain heap block, used by one thread at a time.
unsafe impl Send for ErrBuf {}

impl ErrBuf {
    pub(super) fn new() -> Self {
        Self(NonNull::from(Box::leak(Box::new([0; CURL_ERROR_SIZE]))))
    }

    pub(super) fn as_mut_ptr(&self) -> *mut c_char {
        self.0.as_ptr().cast()
    }

    /// # Safety
    /// curl is not running on the owning easy handle (no concurrent write).
    pub(super) unsafe fn message(&self) -> Option<String> {
        // SAFETY: live, initialised allocation; the caller excludes writers.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), CURL_ERROR_SIZE) };
        CStr::from_bytes_until_nul(bytes)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string_lossy().into_owned())
    }
}

impl Drop for ErrBuf {
    fn drop(&mut self) {
        // SAFETY: from `Box::leak` in `new`; the easy (cleaned up first) no
        // longer writes it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping() {
        let m = |code, errno, phase| map_code(code, "m".into(), errno, phase);
        assert!(matches!(
            m(28, 0, TimeoutPhase::Idle),
            NetError::Timeout {
                phase: TimeoutPhase::Idle
            }
        ));
        assert!(matches!(m(6, 0, TimeoutPhase::Idle), NetError::Dns(_)));
        assert!(matches!(m(7, 0, TimeoutPhase::Idle), NetError::Connect(_)));
        assert!(matches!(m(60, 0, TimeoutPhase::Idle), NetError::Tls(_)));
        assert!(matches!(m(42, 0, TimeoutPhase::Idle), NetError::Cancelled));
        assert!(matches!(m(3, 0, TimeoutPhase::Idle), NetError::Invalid(_)));
        assert!(matches!(
            m(47, 0, TimeoutPhase::Idle),
            NetError::TooManyRedirects
        ));
        assert!(matches!(m(56, 104, TimeoutPhase::Idle), NetError::Io(_)));
        assert!(matches!(
            m(56, 0, TimeoutPhase::Idle),
            NetError::Backend { .. }
        ));
    }

    #[test]
    fn header_lines() {
        let mut v = Vec::new();
        header_line(&mut v, b"a", b"b");
        assert_eq!(v, b"a: b\0");
        v.clear();
        header_line(&mut v, b"x-empty", b"");
        assert_eq!(v, b"x-empty;\0");
    }

    #[test]
    fn protocol_list() {
        let ws = c"WS".as_ptr();
        let http = c"http".as_ptr();
        let list = [http, ws, ptr::null()];
        // SAFETY: null-terminated array of C strings.
        assert!(unsafe { lists_protocol(list.as_ptr(), b"ws") });
        // SAFETY: as above.
        assert!(!unsafe { lists_protocol(list.as_ptr(), b"wss") });
        // SAFETY: null is allowed.
        assert!(!unsafe { lists_protocol(ptr::null(), b"ws") });
    }
}
