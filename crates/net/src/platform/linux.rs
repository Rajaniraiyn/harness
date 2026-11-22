//! libcurl backend (`dlopen`, no link-time dependency).
//!
//! One reactor thread starts on first use and owns the curl multi and
//! easy handles. HTTP and `WebSockets` share it. Other threads post a
//! [`Cmd`] and call the thread-safe `curl_multi_wakeup`. The reactor
//! sleeps in `curl_multi_poll` until curl's timer, a socket event or a
//! wakeup. It polls upgraded `WebSockets` as extra file descriptors.
//!
//! Redirects are followed here, not by curl: each hop is a new easy built
//! from the policy's next request, so credentials stay on their origin on
//! every curl version (curl strips only `Authorization` / `Cookie`, and
//! below 7.83 not on a port or scheme change: CVE-2022-27776), and the
//! proxy route is decided per hop.
//!
//! Floor: libcurl 7.68 (`curl_multi_poll` 7.66, `curl_multi_wakeup` 7.68)
//! built with asynchronous DNS (a synchronous lookup would block the
//! reactor); a library that is not is skipped for the next candidate name,
//! and [`NetError::Unsupported`] only when none qualifies. Newer features
//! are gated by version in [`since`]; `WebSockets` also need a build with
//! `ws`.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_short, c_uint, c_void};
use std::future::poll_fn;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};

use bytes::{Bytes, BytesMut};
use dlopen2::wrapper::{Container, WrapperApi};
use http::{HeaderMap, Version};

use super::curl_gate::{
    CURL_HTTP_VERSION_2TLS, CURL_HTTP_VERSION_3, CurlVersion, lists_protocol, not_in_build,
    sends_empty_body, since,
};
use super::{Prepared, millis};
use crate::error::{NetError, TimeoutPhase};
use crate::options::{ClientOptions, HttpVersionPref};
use crate::policy::{self, ProxyOptions, ProxyScheme, ProxyUrl};
use crate::reactor::{BodyControl, ChunkSender, Connection, HeadInfo, Pushed};
use crate::response::Head;
use crate::util::{append_header_line, has_token, list, oneshot, parse_status_line};
use crate::ws::WsMessage;

/// First TCP keepalive probe / probe interval (seconds).
const KEEPALIVE_IDLE_SECS: c_long = 120;

/// Reactor thread stack: curl + TLS callbacks are shallow.
const REACTOR_STACK: usize = 512 * 1024;
/// `CURLOPT_BUFFERSIZE` (curl default 16 KiB): 4× fewer `recv` + `write_cb`
/// rounds on large bodies. Only from curl 8.7, where transfers borrow the
/// multi's single receive buffer instead of each allocating their own.
const READ_SIZE: c_long = 64 * 1024;
/// Bodies above this make curl send `Expect: 100-continue` and wait for the
/// interim response (≤ 1 s): 1 MiB in current curl, 1 KiB in older releases.
const EXPECT_THRESHOLD: usize = 1024;

// —— FFI surface ———————————————————————————————————————————————————————

type CurlCode = c_int;
type RawEasy = *mut c_void;
type RawMulti = *mut c_void;
type RawShare = *mut c_void;
type RawSlist = *mut c_void;
type Socket = c_int;

type WsSend =
    unsafe extern "C" fn(RawEasy, *const c_void, usize, *mut usize, i64, c_uint) -> CurlCode;
type WsRecv =
    unsafe extern "C" fn(RawEasy, *mut c_void, usize, *mut usize, *mut *const WsFrame) -> CurlCode;
/// `curl_write_callback` (WRITE / HEADERFUNCTION).
type DataCb = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
/// `curl_prereq_callback` (curl ≥ 7.80).
type PrereqCb = unsafe extern "C" fn(*mut c_void, *mut c_char, *mut c_char, c_int, c_int) -> c_int;

/// `CURLOPTTYPE_LONG` option: the variadic argument is a `long`.
#[derive(Clone, Copy)]
struct LongOpt(c_int);
/// `CURLOPTTYPE_OFF_T` option: the argument is a `curl_off_t` (`i64`).
#[derive(Clone, Copy)]
struct OffOpt(c_int);
/// `CURLOPTTYPE_STRINGPOINT` option: a C string curl copies.
#[derive(Clone, Copy)]
struct StrOpt(c_int);
/// `CURLOPTTYPE_OBJECTPOINT` / `CBPOINT` option: a pointer curl keeps.
#[derive(Clone, Copy)]
struct PtrOpt(c_int);

const CURLOPT_WRITEDATA: PtrOpt = PtrOpt(10001);
const CURLOPT_URL: StrOpt = StrOpt(10002);
const CURLOPT_PROXY: StrOpt = StrOpt(10004);
const CURLOPT_ERRORBUFFER: PtrOpt = PtrOpt(10010);
/// Not copied by curl (unlike the `StrOpt`s).
const CURLOPT_POSTFIELDS: PtrOpt = PtrOpt(10015);
const CURLOPT_HTTPHEADER: PtrOpt = PtrOpt(10023);
const CURLOPT_HEADERDATA: PtrOpt = PtrOpt(10029);
const CURLOPT_COOKIEFILE: StrOpt = StrOpt(10031);
const CURLOPT_CUSTOMREQUEST: StrOpt = StrOpt(10036);
const CURLOPT_SHARE: PtrOpt = PtrOpt(10100);
const CURLOPT_ACCEPT_ENCODING: StrOpt = StrOpt(10102);
const CURLOPT_PRIVATE: PtrOpt = PtrOpt(10103);
const CURLOPT_NOPROXY: StrOpt = StrOpt(10177);
const CURLOPT_PREREQDATA: PtrOpt = PtrOpt(10313);
const CURLOPT_LOW_SPEED_LIMIT: LongOpt = LongOpt(19);
const CURLOPT_LOW_SPEED_TIME: LongOpt = LongOpt(20);
const CURLOPT_CONNECTTIMEOUT_MS: LongOpt = LongOpt(156);
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_PREREQFUNCTION: c_int = 20312;
const CURLOPT_POSTFIELDSIZE_LARGE: OffOpt = OffOpt(30120);
const CURLOPT_NOBODY: LongOpt = LongOpt(44);
const CURLOPT_BUFFERSIZE: LongOpt = LongOpt(98);
const CURLOPT_POST: LongOpt = LongOpt(47);
const CURLOPT_SSL_VERIFYPEER: LongOpt = LongOpt(64);
const CURLOPT_FORBID_REUSE: LongOpt = LongOpt(75);
const CURLOPT_SSL_VERIFYHOST: LongOpt = LongOpt(81);
const CURLOPT_HTTP_VERSION: LongOpt = LongOpt(84);
const CURLOPT_NOSIGNAL: LongOpt = LongOpt(99);
const CURLOPT_CONNECT_ONLY: LongOpt = LongOpt(141);
/// Deprecated by `REDIR_PROTOCOLS_STR` (7.85); only used below that.
const CURLOPT_TCP_KEEPALIVE: LongOpt = LongOpt(213);
const CURLOPT_TCP_KEEPIDLE: LongOpt = LongOpt(214);
const CURLOPT_TCP_KEEPINTVL: LongOpt = LongOpt(215);
const CURLOPT_PIPEWAIT: LongOpt = LongOpt(237);
const CURLOPT_SUPPRESS_CONNECT_HEADERS: LongOpt = LongOpt(265);
const CURLOPT_SSL_OPTIONS: LongOpt = LongOpt(216);

const CURLINFO_PRIVATE: c_int = 0x10_0000 + 21;
const CURLINFO_RESPONSE_CODE: c_int = 0x20_0000 + 2;
/// Connections opened for the transfer (0 = it reused a pooled one).
const CURLINFO_NUM_CONNECTS: c_int = 0x20_0000 + 26;
/// Local address of the transfer's connection, as text.
const CURLINFO_LOCAL_IP: c_int = 0x10_0000 + 41;
const CURLINFO_OS_ERRNO: c_int = 0x20_0000 + 25;
const CURLINFO_HTTP_VERSION: c_int = 0x20_0000 + 46;
const CURLINFO_ACTIVESOCKET: c_int = 0x50_0000 + 44;
/// Start → just before the request is sent (connect + TLS + proxy done;
/// summed over redirect hops). `+51` is `NAMELOOKUP_TIME_T` and `+52`
/// `CONNECT_TIME_T` (TCP only: a stalled TLS handshake would read as idle).
const CURLINFO_PRETRANSFER_TIME_T: c_int = 0x60_0000 + 53;

const CURL_GLOBAL_DEFAULT: c_long = 3;
const CURL_VERSION_LIBZ: c_int = 1 << 3;
const CURL_VERSION_ASYNCHDNS: c_int = 1 << 7;
/// TLS to the proxy (`CURLPROXY_HTTPS`): curl ≥ 7.52 with a TLS backend that has it.
const CURL_VERSION_HTTPS_PROXY: c_int = 1 << 21;
const CURL_VERSION_BROTLI: c_int = 1 << 23;
const CURL_VERSION_ZSTD: c_int = 1 << 26;
const CURLSSLOPT_EARLYDATA: c_long = 1 << 6;
const CURL_ERROR_SIZE: usize = 256;
const CURL_PREREQFUNC_OK: c_int = 0;
const CURL_WRITEFUNC_PAUSE: usize = 0x1000_0001;
const CURLPAUSE_CONT: c_int = 0;
const CURLMOPT_MAX_HOST_CONNECTIONS: c_int = 7;
const CURLMSG_DONE: c_int = 1;
const CURLSHOPT_SHARE: c_int = 1;
// `curl_lock_data` values: `curl_share_setopt` reads them as `int`.
const CURL_LOCK_DATA_COOKIE: c_int = 2;
const CURL_LOCK_DATA_SSL_SESSION: c_int = 4;
const CURL_WAIT_POLLIN: c_short = 1;
const CURL_WAIT_POLLOUT: c_short = 4;

const CURLE_OK: CurlCode = 0;
const CURLE_UNSUPPORTED_PROTOCOL: CurlCode = 1;
const CURLE_URL_MALFORMAT: CurlCode = 3;
const CURLE_COULDNT_RESOLVE_PROXY: CurlCode = 5;
const CURLE_COULDNT_RESOLVE_HOST: CurlCode = 6;
const CURLE_COULDNT_CONNECT: CurlCode = 7;
const CURLE_WRITE_ERROR: CurlCode = 23;
const CURLE_OPERATION_TIMEDOUT: CurlCode = 28;
const CURLE_SSL_CONNECT_ERROR: CurlCode = 35;
const CURLE_ABORTED_BY_CALLBACK: CurlCode = 42;
const CURLE_TOO_MANY_REDIRECTS: CurlCode = 47;
const CURLE_GOT_NOTHING: CurlCode = 52;
const CURLE_SEND_ERROR: CurlCode = 55;
const CURLE_RECV_ERROR: CurlCode = 56;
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

/// `curl_version_info_data` through its last age-0 field (`protocols`);
/// later fields depend on `age` and are not read.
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

type MultiPoll = unsafe extern "C" fn(
    multi: RawMulti,
    extra: *mut WaitFd,
    n: c_uint,
    timeout_ms: c_int,
    numfds: *mut c_int,
) -> c_int;
type MultiWakeup = unsafe extern "C" fn(multi: RawMulti) -> c_int;

/// libcurl's exports (`dlopen2_name` = C symbol), resolved together at load.
/// Required ones exist in every curl at the [`since::FLOOR`] (the
/// `Option`al floor symbols are checked against the version instead).
/// `curl_easy_setopt` & co. are C variadics, declared as such (calling a
/// variadic through a non-variadic pointer is UB on some ABIs).
#[derive(WrapperApi)]
struct Syms {
    #[dlopen2_name = "curl_global_init"]
    global_init: unsafe extern "C" fn(flags: c_long) -> CurlCode,
    #[dlopen2_name = "curl_version_info"]
    version_info: unsafe extern "C" fn(age: c_int) -> *const VersionInfo,
    #[dlopen2_name = "curl_easy_init"]
    easy_init: unsafe extern "C" fn() -> RawEasy,
    #[dlopen2_name = "curl_easy_cleanup"]
    easy_cleanup: unsafe extern "C" fn(easy: RawEasy),
    #[dlopen2_name = "curl_easy_pause"]
    easy_pause: unsafe extern "C" fn(easy: RawEasy, bitmask: c_int) -> CurlCode,
    #[dlopen2_name = "curl_easy_setopt"]
    easy_setopt: unsafe extern "C" fn(easy: RawEasy, opt: c_int, ...) -> CurlCode,
    #[dlopen2_name = "curl_easy_getinfo"]
    easy_getinfo: unsafe extern "C" fn(easy: RawEasy, info: c_int, ...) -> CurlCode,
    #[dlopen2_name = "curl_easy_strerror"]
    easy_strerror: unsafe extern "C" fn(code: CurlCode) -> *const c_char,
    #[dlopen2_name = "curl_slist_append"]
    slist_append: unsafe extern "C" fn(list: RawSlist, s: *const c_char) -> RawSlist,
    #[dlopen2_name = "curl_slist_free_all"]
    slist_free_all: unsafe extern "C" fn(list: RawSlist),
    #[dlopen2_name = "curl_multi_init"]
    multi_init: unsafe extern "C" fn() -> RawMulti,
    #[dlopen2_name = "curl_multi_cleanup"]
    multi_cleanup: unsafe extern "C" fn(multi: RawMulti) -> c_int,
    #[dlopen2_name = "curl_multi_add_handle"]
    multi_add: unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    #[dlopen2_name = "curl_multi_remove_handle"]
    multi_remove: unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    #[dlopen2_name = "curl_multi_perform"]
    multi_perform: unsafe extern "C" fn(multi: RawMulti, running: *mut c_int) -> c_int,
    #[dlopen2_name = "curl_multi_info_read"]
    multi_info_read: unsafe extern "C" fn(multi: RawMulti, left: *mut c_int) -> *mut CurlMsg,
    /// `None` below 7.66: refused at load (see [`Api::poll`]).
    #[dlopen2_name = "curl_multi_poll"]
    multi_poll: Option<
        unsafe extern "C" fn(
            multi: RawMulti,
            extra: *mut WaitFd,
            n: c_uint,
            timeout_ms: c_int,
            numfds: *mut c_int,
        ) -> c_int,
    >,
    /// `None` below 7.68: refused at load (see [`Api::wakeup`]).
    #[dlopen2_name = "curl_multi_wakeup"]
    multi_wakeup: Option<unsafe extern "C" fn(multi: RawMulti) -> c_int>,
    #[dlopen2_name = "curl_multi_setopt"]
    multi_setopt: unsafe extern "C" fn(multi: RawMulti, opt: c_int, ...) -> c_int,
    #[dlopen2_name = "curl_share_init"]
    share_init: unsafe extern "C" fn() -> RawShare,
    #[dlopen2_name = "curl_share_cleanup"]
    share_cleanup: unsafe extern "C" fn(share: RawShare) -> c_int,
    #[dlopen2_name = "curl_share_setopt"]
    share_setopt: unsafe extern "C" fn(share: RawShare, opt: c_int, ...) -> c_int,
    /// `None` (with `ws_recv`) when this libcurl predates WebSocket support
    /// (< 7.86) or was built without it (`ws` not in its protocols).
    #[dlopen2_name = "curl_ws_send"]
    ws_send: Option<
        unsafe extern "C" fn(
            easy: RawEasy,
            buf: *const c_void,
            len: usize,
            sent: *mut usize,
            fragsize: i64,
            flags: c_uint,
        ) -> CurlCode,
    >,
    #[dlopen2_name = "curl_ws_recv"]
    ws_recv: Option<
        unsafe extern "C" fn(
            easy: RawEasy,
            buf: *mut c_void,
            len: usize,
            recv: *mut usize,
            meta: *mut *const WsFrame,
        ) -> CurlCode,
    >,
}

struct Api {
    version_num: u32,
    features: c_int,
    /// `curl_multi_poll` / `curl_multi_wakeup`, present at the floor.
    poll: MultiPoll,
    wakeup: MultiWakeup,
    /// The symbols with the library that keeps them valid; never unloaded.
    syms: Container<Syms>,
}

impl std::ops::Deref for Api {
    type Target = Syms;
    fn deref(&self) -> &Syms {
        &self.syms
    }
}

fn curl() -> Result<&'static Api, NetError> {
    static API: OnceLock<Result<Api, NetError>> = OnceLock::new();
    API.get_or_init(load_curl).as_ref().map_err(Clone::clone)
}

/// The first installed libcurl this backend can use: one that is missing
/// is skipped, and so is one that opened but does not qualify
/// ([`refusal`]), so a capable library behind an unusable first name still
/// serves. `Unsupported` (naming each refusal) only when every library
/// that opened was refused; an I/O error when none opened.
fn load_curl() -> Result<Api, NetError> {
    let mut missing = None;
    let mut refused = Vec::new();
    for name in ["libcurl.so.4", "libcurl-gnutls.so.4", "libcurl.so"] {
        // SAFETY: libcurl's initialisers are safe to run; the `Syms` fields
        // are the documented C signatures (curl.h, multi.h, websockets.h).
        match unsafe { Container::<Syms>::load(name) } {
            Ok(syms) => match qualify(syms) {
                Ok(api) => return init(api),
                Err(why) => refused.push(format!("{name}: {why}")),
            },
            Err(e @ dlopen2::Error::OpeningLibraryError(_)) => missing = Some(e),
            // Opened, but a required symbol is missing: older than the floor.
            Err(e) => refused.push(format!("{name}: {e}")),
        }
    }
    if refused.is_empty() {
        return Err(NetError::io(format!(
            "dlopen libcurl: {}",
            missing.map_or_else(String::new, |e| e.to_string())
        )));
    }
    Err(unsupported(format!(
        "no usable libcurl (need ≥ {} with asynchronous DNS): {}",
        CurlVersion(since::FLOOR),
        refused.join("; ")
    )))
}

/// Why a libcurl of `version_num` with `features` cannot serve, if it
/// cannot: below the floor, or a synchronous resolver. With `NOSIGNAL`
/// (required in a threaded process) a synchronous lookup cannot time out
/// and blocks the client's one reactor thread: every transfer, every
/// cancellation and the connect deadline wait on it.
fn refusal(version_num: u32, features: c_int) -> Option<String> {
    if version_num < since::FLOOR {
        return Some(format!(
            "{} is below the floor (curl_multi_poll, curl_multi_wakeup)",
            CurlVersion(version_num)
        ));
    }
    (features & CURL_VERSION_ASYNCHDNS == 0)
        .then(|| format!("{} resolves synchronously", CurlVersion(version_num)))
}

/// The [`Api`] of an opened library that passes [`refusal`] (not
/// initialised yet).
fn qualify(mut syms: Container<Syms>) -> Result<Api, String> {
    // SAFETY: returns a pointer to static data or null. Not thread-safe
    // before 7.84 against a concurrent `curl_global_init` elsewhere in the
    // process, the same caveat as `init`'s.
    let info = unsafe { syms.version_info(0) };
    // SAFETY: non-null result points to libcurl's static version struct,
    // which has every age-0 field `VersionInfo` declares.
    let info = unsafe { info.as_ref() }.ok_or("no version")?;
    let version_num = info.version_num;
    if let Some(why) = refusal(version_num, info.features) {
        return Err(why);
    }
    let (Some(poll), Some(wakeup)) = (syms.multi_poll, syms.multi_wakeup) else {
        return Err("no curl_multi_poll / curl_multi_wakeup".into());
    };
    // 7.86 – 8.10 builds without the experimental WebSocket option still
    // export `curl_ws_*` (stubs returning CURLE_NOT_BUILT_IN).
    // SAFETY: `protocols` is a null-terminated list of static strings (age 0).
    let ws = version_num >= since::WEBSOCKET && unsafe { lists_protocol(info.protocols, b"ws") };
    if !ws {
        syms.ws_send = None;
        syms.ws_recv = None;
    }
    Ok(Api {
        version_num,
        features: info.features,
        poll,
        wakeup,
        syms,
    })
}

/// `curl_global_init` for the chosen library.
fn init(api: Api) -> Result<Api, NetError> {
    // SAFETY: called once per process (inside `curl`'s `OnceLock`), before
    // any other curl call that needs it. The `OnceLock` serializes this
    // crate's callers only: before 7.84 (no `CURL_VERSION_THREADSAFE`) the
    // call is not thread-safe against another library in the process
    // initialising libcurl at the same moment, libcurl's own contract for
    // its embedder. Requiring 7.84 would drop Ubuntu 20.04, Debian 11 and
    // RHEL 9 for a race this crate cannot cause.
    let rc = unsafe { api.global_init(CURL_GLOBAL_DEFAULT) };
    if rc != CURLE_OK {
        return Err(NetError::io(format!("curl_global_init failed ({rc})")));
    }
    Ok(api)
}

/// [`NetError::Unsupported`] with a message built at load: `load_curl`
/// runs once per process, so this leaks at most one string.
fn unsupported(msg: String) -> NetError {
    NetError::Unsupported(msg.leak())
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

    /// See [`super::curl_gate::http_version`].
    fn http_version(&self, pref: HttpVersionPref, req: &Prepared) -> c_long {
        let h3_for = req.h3.then_some(&req.uri);
        super::curl_gate::http_version(pref, h3_for, self.version_num, self.features)
    }
}

/// TLS 1.3 early data (curl ≥ 8.11, ignored by TLS backends without it):
/// a resumed connection carries the request in its first flight, saving a
/// round trip. Safe, body-less requests only (RFC 8470 §2: early data can
/// be replayed).
fn early_data(api: &Api, req: &Prepared) -> bool {
    api.version_num >= since::EARLY_DATA
        && matches!(req.method, http::Method::GET | http::Method::HEAD)
        && req.uri.scheme() == Some(&http::uri::Scheme::HTTPS)
}

fn check(api: &Api, code: CurlCode) -> Result<(), NetError> {
    if code == CURLE_OK {
        Ok(())
    } else {
        Err(map_code(code, api.strerror(code), 0, TimeoutPhase::Connect))
    }
}

/// `phase`: which deadline a curl timeout means here (curl reports one code).
fn map_code(code: CurlCode, msg: String, os_errno: c_long, phase: TimeoutPhase) -> NetError {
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
        // `CURLINFO_OS_ERRNO` is set by socket failures (connect ones map to
        // `Connect` above); for any other code it is stale (e.g. from a
        // happy-eyeballs attempt that lost).
        CURLE_SEND_ERROR | CURLE_RECV_ERROR if os_errno != 0 => NetError::os(os_errno as i32, msg),
        _ => NetError::backend("curl", i64::from(code), msg),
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

    fn long(&self, opt: LongOpt, v: c_long) -> Result<(), NetError> {
        // SAFETY: `opt` is a CURLOPTTYPE_LONG option; variadic arg is a `long`.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt.0, v)
        })
    }

    fn off(&self, opt: OffOpt, v: i64) -> Result<(), NetError> {
        // SAFETY: `opt` is a CURLOPTTYPE_OFF_T option; arg is `curl_off_t` (i64).
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt.0, v)
        })
    }

    fn set_str(&self, opt: StrOpt, v: &CStr) -> CurlCode {
        // SAFETY: CURLOPTTYPE_STRINGPOINT option; curl copies the string.
        unsafe { (self.api.easy_setopt)(self.raw(), opt.0, v.as_ptr()) }
    }

    fn str(&self, opt: StrOpt, v: &CStr) -> Result<(), NetError> {
        check(self.api, self.set_str(opt, v))
    }

    /// A string option this build may lack (`CURLE_NOT_BUILT_IN` /
    /// `CURLE_UNKNOWN_OPTION`): then it stays unset, which is fine where
    /// the option only enables or disables a feature the build lacks.
    fn str_if_built(&self, opt: StrOpt, v: &CStr) -> Result<(), NetError> {
        match self.set_str(opt, v) {
            code if not_in_build(code) => Ok(()),
            code => check(self.api, code),
        }
    }

    fn set_url(&self, url: &str) -> Result<(), NetError> {
        self.str(CURLOPT_URL, &cstring(url, "url")?)
    }

    /// # Safety
    /// `v` must stay valid (and, for callbacks, have the right signature)
    /// for as long as curl may use it.
    unsafe fn ptr(&self, opt: PtrOpt, v: *const c_void) -> Result<(), NetError> {
        // SAFETY: caller guarantees lifetime; option takes a pointer.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt.0, v)
        })
    }

    /// WRITE / HEADERFUNCTION: curl reads the variadic argument as a
    /// `curl_write_callback`, so it is passed as that function pointer type.
    fn data_callback(&self, opt: c_int, cb: DataCb) -> Result<(), NetError> {
        // SAFETY: `opt` is a write-callback option; fn items are 'static.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), opt, cb)
        })
    }

    /// `CURLOPT_PREREQFUNCTION`, read as a `curl_prereq_callback`.
    fn prereq_callback(&self, cb: PrereqCb) -> Result<(), NetError> {
        // SAFETY: exact prototype of the option; fn items are 'static.
        check(self.api, unsafe {
            (self.api.easy_setopt)(self.raw(), CURLOPT_PREREQFUNCTION, cb)
        })
    }

    /// Native connect + idle deadlines (the total deadline is core-enforced).
    fn timeouts(&self, t: super::EffectiveTimeouts) -> Result<(), NetError> {
        let connect = millis(t.connect, i32::MAX as u64) as c_long;
        self.long(CURLOPT_CONNECTTIMEOUT_MS, connect)?;
        if let Some(d) = t.idle {
            // Abort when < 1 byte/s arrives for `idle` (whole seconds).
            self.long(CURLOPT_LOW_SPEED_LIMIT, 1)?;
            self.long(
                CURLOPT_LOW_SPEED_TIME,
                millis(d, i32::MAX as u64).div_ceil(1000) as c_long,
            )?;
        }
        Ok(())
    }

    /// Idle once the request was about to be sent (connect + TLS done), else
    /// connect. Summed over redirect hops, so HTTP transfers prefer their
    /// per-hop `Transfer::connected` flag where curl has PREREQ.
    fn timeout_phase(&self) -> TimeoutPhase {
        let mut us: i64 = 0;
        // SAFETY: CURLINFO_OFF_T query writes one `curl_off_t`.
        let rc = unsafe {
            (self.api.easy_getinfo)(self.raw(), CURLINFO_PRETRANSFER_TIME_T, &raw mut us)
        };
        if rc == CURLE_OK && us > 0 {
            TimeoutPhase::Idle
        } else {
            TimeoutPhase::Connect
        }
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
        let _ = unsafe { (self.api.easy_getinfo)(self.raw(), info, &raw mut v) };
        v
    }

    fn active_socket(&self) -> Option<Socket> {
        let mut s: Socket = -1;
        // SAFETY: CURLINFO_ACTIVESOCKET writes one `curl_socket_t` (int on Linux).
        let rc = unsafe { (self.api.easy_getinfo)(self.raw(), CURLINFO_ACTIVESOCKET, &raw mut s) };
        (rc == CURLE_OK && s >= 0).then_some(s)
    }

    /// Whether the transfer opened its connection or reused a pooled one. A
    /// new one tells [`local_address`] where it was bound.
    fn connection(&self) -> Connection {
        if self.info_long(CURLINFO_NUM_CONNECTS) == 0 {
            return Connection::Pooled;
        }
        let mut p: *const c_char = ptr::null();
        // SAFETY: CURLINFO_STRING query writes one `char *` owned by the easy.
        let rc = unsafe { (self.api.easy_getinfo)(self.raw(), CURLINFO_LOCAL_IP, &raw mut p) };
        if rc == CURLE_OK && !p.is_null() {
            // SAFETY: non-null, NUL-terminated, valid until the next call on this easy.
            local_address(unsafe { CStr::from_ptr(p) }.to_bytes());
        }
        Connection::Dialed
    }

    fn http_version(&self) -> Option<Version> {
        match self.info_long(CURLINFO_HTTP_VERSION) {
            1 => Some(Version::HTTP_10),
            2 => Some(Version::HTTP_11),
            3 => Some(Version::HTTP_2),
            30 => Some(Version::HTTP_3),
            _ => None,
        }
    }

    fn set_proxy(&self, proxy: &ProxyOptions, target: &http::Uri) -> Result<(), NetError> {
        match proxy {
            // Explicit configuration: `*_proxy` / `no_proxy` env never apply
            // (curl reads them only while PROXY / NOPROXY are unset).
            // The route is decided here, per hop (redirects are followed by
            // the core), with the one bypass matcher every backend uses:
            // curl's NOPROXY has no `<local>` and matches a bare host's
            // subdomains too.
            ProxyOptions::Custom(c) => {
                let host = target.host().map_or_else(String::new, |h| {
                    crate::util::unbracket(h).to_ascii_lowercase()
                });
                let Some(p) = c.for_target(target).filter(|_| !c.bypasses(&host)) else {
                    // Direct (a build without proxy support reads no proxy
                    // environment either).
                    return self.str_if_built(CURLOPT_PROXY, c"");
                };
                let url = format!("{}://{p}", proxy_scheme(self.api, p)?);
                self.str(CURLOPT_PROXY, &cstring(&url, "proxy")?)?;
                // Empty: no `no_proxy` environment either.
                self.str(CURLOPT_NOPROXY, c"")
            }
            ProxyOptions::None => self.str_if_built(CURLOPT_PROXY, c""),
            _ => Ok(()), // System: curl honours *_proxy env vars
        }
    }
}

/// Scheme curl uses to reach an explicit proxy: `https` = TLS to the proxy
/// (`CURLPROXY_HTTPS`), only where curl reports `CURL_VERSION_HTTPS_PROXY`
/// (≥ 7.52 with a TLS backend that has it), never silently plaintext.
fn proxy_scheme(api: &Api, proxy: &ProxyUrl) -> Result<&'static str, NetError> {
    if proxy.scheme() == ProxyScheme::Http {
        Ok("http")
    } else if api.features & CURL_VERSION_HTTPS_PROXY != 0 {
        Ok("https")
    } else {
        Err(NetError::Unsupported(
            "https:// proxy (libcurl without HTTPS-proxy support)",
        ))
    }
}

/// Would curl decode a body with these headers once `ACCEPT_ENCODING` is
/// set? Only codings this build handles (others pass through on old curl;
/// newer curl fails the transfer).
fn curl_decodes(api: &Api, headers: &HeaderMap) -> bool {
    let handles = |coding: &[u8]| {
        let is = |name: &[u8]| coding.eq_ignore_ascii_case(name);
        let feature = if is(b"gzip") || is(b"x-gzip") || is(b"deflate") {
            CURL_VERSION_LIBZ
        } else if is(b"br") {
            CURL_VERSION_BROTLI
        } else if is(b"zstd") {
            CURL_VERSION_ZSTD
        } else {
            return false;
        };
        api.features & feature != 0
    };
    let mut codings = list(headers, &http::header::CONTENT_ENCODING)
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case(b"identity"))
        .peekable();
    codings.peek().is_some() && codings.all(handles)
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

    fn append(&mut self, line: &CStr) -> Result<(), NetError> {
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
        let mut line = Vec::with_capacity(128);
        for (name, value) in headers {
            line.clear();
            line.extend_from_slice(name.as_str().as_bytes());
            if value.is_empty() {
                line.push(b';');
            } else {
                line.extend_from_slice(b": ");
                line.extend_from_slice(value.as_bytes());
            }
            line.push(0);
            let line = CStr::from_bytes_with_nul(&line)
                .map_err(|_| NetError::Invalid("header contains NUL".into()))?;
            list.append(line)?;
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

/// A `CURLMcode` that is a failure (`CURLM_CALL_MULTI_PERFORM`, -1, is not:
/// curl ≥ 7.20 never returns it, and it only asked for another call).
fn multi_failed(rc: c_int) -> bool {
    rc > 0
}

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
    fn wake(&self) -> MutexGuard<'_, Option<MultiPtr>> {
        crate::util::lock(&self.wake)
    }

    fn post(&self, cmd: Cmd) -> Result<(), NetError> {
        self.cmd
            .send(cmd)
            .map_err(|_| NetError::io("curl reactor stopped"))?;
        if let Some(m) = *self.wake() {
            // SAFETY: multi is alive while `wake` is Some (checked under the lock).
            let _ = unsafe { (self.api.wakeup)(m.0.as_ptr()) };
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
    /// Socket or pending handshake dropped: close / abort and detach it.
    WsDrop(usize),
    /// Last client handle dropped.
    Shutdown,
}

enum WsOp {
    Send(Bytes, c_uint, oneshot::Sender<()>),
    /// A receive or close waits on the [`Inbox`]: read on.
    Want,
}

/// A socket's received messages, shared by the reactor (which reads only
/// while someone waits and nothing is ready) and the `recv` / `close`
/// futures. A message read for a future that is then dropped stays here
/// for the next one: cancelling a receive never loses a message.
#[derive(Default)]
struct Inbox(Mutex<InboxState>);

#[derive(Default)]
struct InboxState {
    ready: VecDeque<WsMessage>,
    /// No message follows the ready ones (after the peer's close: closed).
    end: Option<NetError>,
    /// The peer's close arrived.
    peer_closed: bool,
    /// `close()` waits for the peer's close: read on, dropping data.
    closing: bool,
    /// A [`WsOp::Want`] is posted and the reactor has not looked since.
    asked: bool,
    waiters: crate::util::Waiters,
}

impl Inbox {
    fn state(&self) -> MutexGuard<'_, InboxState> {
        crate::util::lock(&self.0)
    }

    /// Reactor: should it read on?
    fn wants(&self) -> bool {
        let mut s = self.state();
        s.asked = false;
        s.end.is_none() && (s.closing || (s.ready.is_empty() && !s.waiters.is_empty()))
    }

    /// Reactor: a message for the waiters (data after our close is dropped).
    fn push(&self, msg: WsMessage) {
        let waiters = {
            let mut s = self.state();
            let close = matches!(msg, WsMessage::Close(_));
            if s.closing && !close {
                return;
            }
            if close {
                s.peer_closed = true;
                s.end.get_or_insert_with(crate::ws::closed);
            }
            s.ready.push_back(msg);
            s.waiters.take()
        };
        waiters.wake();
    }

    /// Reactor: the socket failed; nothing more arrives.
    fn end(&self, err: NetError) {
        let waiters = {
            let mut s = self.state();
            s.end.get_or_insert(err);
            s.waiters.take()
        };
        waiters.wake();
    }
}

impl InboxState {
    /// Park `slot`'s future; `true` = ask the reactor to read (once per
    /// wait, not per poll).
    fn park(&mut self, cx: &Context<'_>, slot: &mut crate::util::Slot) -> bool {
        self.waiters.join(cx, slot);
        !std::mem::replace(&mut self.asked, true)
    }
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

/// Flow control as seen by `write_cb` (reactor thread only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intake {
    /// Push what curl delivers.
    Open,
    /// The last push filled the window: refuse the next delivery, until a
    /// `Cmd::Flow` sees the consumer resumed.
    Full,
    /// `write_cb` returned `CURL_WRITEFUNC_PAUSE`: `Cmd::Flow` unpauses.
    Paused,
}

struct Transfer {
    /// First field: dropped (`curl_easy_cleanup`) before the buffers it points at.
    easy: Easy,
    id: usize,
    req_headers: SList,
    /// This hop's request; `CURLOPT_POSTFIELDS` points into its body (not
    /// copied by curl). Kept for the next hop of a redirect.
    req: Prepared,
    /// Redirects followed before this hop.
    hops: u32,
    /// The redirect this hop's response decided ([`policy::next_hop`]): its
    /// body is read off, and the next hop starts once curl is done.
    next: Option<policy::Hop>,
    tx: ChunkSender,
    /// Final head not delivered yet.
    head_pending: bool,
    /// Head bytes seen so far (all blocks, 1xx included): [`MAX_HEAD_BYTES`];
    /// then the bytes read off a redirect's body.
    head_bytes: usize,
    resp_headers: HeaderMap,
    status: Option<u16>,
    /// `CURLOPT_ACCEPT_ENCODING` set: curl decodes the codings it knows.
    decompress: bool,
    /// Whether `write_cb` takes body bytes.
    intake: Intake,
    /// The current hop's connection is up (`prereq_cb`); `None` without
    /// PREREQ support (curl < 7.80).
    connected: Option<bool>,
    /// Joins the cookie jar or not ([`Shares::get`]).
    jar: Jar,
    errbuf: ErrBuf,
}

/// `CURLOPT_ERRORBUFFER` target: its own heap block, which curl writes
/// through a raw pointer outside every Rust borrow of the [`Transfer`].
struct ErrBuf(NonNull<[c_char; CURL_ERROR_SIZE]>);

impl ErrBuf {
    fn new() -> Self {
        Self(NonNull::from(Box::leak(Box::new([0; CURL_ERROR_SIZE]))))
    }

    fn as_mut_ptr(&self) -> *mut c_char {
        self.0.as_ptr().cast()
    }

    /// # Safety
    /// curl is not running on the owning easy handle (no concurrent write).
    unsafe fn message(&self) -> Option<String> {
        // SAFETY: live, initialised allocation; the caller excludes writers.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.0.as_ptr().cast::<u8>(), CURL_ERROR_SIZE) };
        CStr::from_bytes_until_nul(bytes)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string_lossy().into_owned())
    }
}

/// Default-network change detection without a netlink socket: a new
/// connection bound to another local address than the previous one of its
/// family means the route out changed (interface, Wi-Fi network, VPN), and
/// [`crate::network::changed`] voids the HTTP/3 penalties measured
/// before. Seen exactly when it matters (the next connection), for the
/// price of one swap per new connection and no wakeup ever. Loopback says
/// nothing about the default network. A host that alternates between two
/// routes (a split-tunnel VPN, a container bridge) reads as changing each
/// time: its penalties then end early, which costs curl's head start for
/// QUIC over TCP on a new connection, never a failure.
fn local_address(ip: &[u8]) {
    /// FNV-1a of the last address per family (v4, v6); 0 = none yet.
    static LAST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    if ip.is_empty() || ip.starts_with(b"127.") || ip == b"::1" {
        return;
    }
    let hash = ip.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    }) | 1;
    let last = LAST[usize::from(ip.contains(&b':'))].swap(hash, Ordering::Relaxed);
    if last != 0 && last != hash {
        crate::network::changed();
    }
}

impl Drop for ErrBuf {
    fn drop(&mut self) {
        // SAFETY: from `Box::leak` in `new`; the easy (cleaned up first) no longer writes it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl Transfer {
    fn finalize_head(&mut self) {
        if !std::mem::take(&mut self.head_pending) {
            return;
        }
        // A `long`: past `u16` is no status (`Head::new` rejects 0).
        let code = self.status.unwrap_or_else(|| {
            u16::try_from(self.easy.info_long(CURLINFO_RESPONSE_CODE)).unwrap_or(0)
        });
        let headers = std::mem::take(&mut self.resp_headers);
        let info = HeadInfo {
            url: (self.hops > 0).then(|| self.req.uri.clone()),
            decoded: self.decompress && curl_decodes(self.easy.api, &headers),
            connection: self.easy.connection(),
        };
        match Head::new(code, headers, self.easy.http_version()) {
            Ok(head) => self.tx.respond_with(head, info),
            Err(e) => self.tx.fail(e),
        }
    }

    fn error(&self, code: CurlCode) -> NetError {
        // SAFETY: called between curl calls on the reactor thread.
        let msg = unsafe { self.errbuf.message() }.unwrap_or_else(|| self.easy.api.strerror(code));
        let errno = self.easy.info_long(CURLINFO_OS_ERRNO);
        let phase = match self.connected {
            Some(true) => TimeoutPhase::Idle,
            Some(false) => TimeoutPhase::Connect,
            None => self.easy.timeout_phase(),
        };
        map_code(code, msg, errno, phase)
    }

    /// The easy is off the multi: deliver the outcome, or hand back the
    /// next hop of a redirect (whatever ended its read-off body).
    fn finish(mut self, result: CurlCode) -> Option<NextHop> {
        if let Some(next) = self.next.take()
            && !self.tx.is_closed()
        {
            let Self {
                easy,
                mut req,
                mut hops,
                tx,
                ..
            } = self;
            drop(easy); // before the buffers it points at
            next.apply(&mut req, &mut hops);
            return Some(NextHop { req, hops, tx });
        }
        if result == CURLE_OK {
            self.finalize_head();
            self.tx.close();
        } else if !self.tx.is_closed() {
            self.tx.fail(self.error(result));
        }
        None
    }
}

/// A redirect's next request, for the same consumer ([`Transfer::finish`]).
struct NextHop {
    req: Prepared,
    hops: u32,
    tx: ChunkSender,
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

    /// The transfer itself, once its easy is off the multi (no callback
    /// can reach it any more).
    fn into_inner(self) -> Transfer {
        let raw = self.0;
        std::mem::forget(self);
        // SAFETY: allocated by `Box::leak` in `new`; ownership moves out once.
        *unsafe { Box::from_raw(raw.as_ptr()) }
    }
}

impl Drop for TransferBox {
    fn drop(&mut self) {
        // SAFETY: allocated by `Box::leak` in `new`; curl no longer references it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

/// Most bytes one hop's head may take (all its blocks): Chromium's bound.
/// curl < 8.3 has none of its own (CVE-2023-38039); 8.3+ allows 300 KB.
const MAX_HEAD_BYTES: usize = 256 * 1024;

/// Most body bytes read off a redirect to keep its connection; past them
/// the connection is dropped instead (the next hop starts either way).
const MAX_REDIRECT_BODY: usize = 64 * 1024;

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
    let data = if total == 0 {
        &[][..]
    } else {
        // SAFETY: curl passes `total` readable bytes.
        unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) }
    };
    // A panic must not unwind into curl: 0 aborts the transfer instead.
    rt::os_callback(|| write(t, data, total)).unwrap_or(0)
}

fn write(t: &mut Transfer, data: &[u8], total: usize) -> usize {
    if t.next.is_some() {
        // A redirect's body: read off, never delivered.
        t.head_bytes = t.head_bytes.saturating_add(total);
        return if t.head_bytes > MAX_HEAD_BYTES + MAX_REDIRECT_BODY {
            0
        } else {
            total
        };
    }
    t.finalize_head();
    if t.intake != Intake::Open {
        // curl delivers these bytes again once unpaused.
        t.intake = Intake::Paused;
        return CURL_WRITEFUNC_PAUSE;
    }
    match t.tx.push(data) {
        Pushed::Queued => total,
        Pushed::Paused => {
            t.intake = Intake::Full;
            total
        }
        Pushed::Closed => 0, // consumer gone → CURLE_WRITE_ERROR aborts
    }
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
    if !t.head_pending || total == 0 {
        return total; // trailers after the body, or nothing
    }
    // SAFETY: curl passes `total` readable bytes.
    let line = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) };
    // The final head wakes the consumer; a failed head or a panic aborts
    // the transfer (0).
    let ok = rt::os_callback(|| header(t, line).map_err(|e| t.tx.fail(e)).is_ok());
    if ok == Some(true) { total } else { 0 }
}

/// One head line: a status line, a field, or the blank line ending a
/// block, where a final block is delivered or decides a redirect (followed
/// here, never by curl: one policy, and credentials stay on their origin).
fn header(t: &mut Transfer, line: &[u8]) -> Result<(), NetError> {
    t.head_bytes = t.head_bytes.saturating_add(line.len());
    if t.head_bytes > MAX_HEAD_BYTES {
        return Err(NetError::Protocol(format!(
            "response head over {MAX_HEAD_BYTES} bytes"
        )));
    }
    if line == b"\r\n" || line == b"\n" {
        // 1xx blocks are interim: another follows.
        if let Some(code @ 200..) = t.status {
            let location = policy::location(&t.resp_headers);
            match policy::next_hop(&t.req, t.hops, code, location)? {
                Some(next) => t.next = Some(next),
                None => t.finalize_head(),
            }
        }
    } else if let Some(code) = parse_status_line(line) {
        // A new block (after a 1xx): start over.
        t.status = Some(code);
        t.resp_headers.clear();
    } else {
        append_header_line(&mut t.resp_headers, line)?;
    }
    Ok(())
}

/// # Safety
/// curl callback: `clientp` is the `Transfer` registered as PREREQDATA.
unsafe extern "C" fn prereq_cb(
    clientp: *mut c_void,
    _primary_ip: *mut c_char,
    _local_ip: *mut c_char,
    _primary_port: c_int,
    _local_port: c_int,
) -> c_int {
    // SAFETY: reactor thread inside curl_multi_*; no other reference is live.
    let t = unsafe { &mut *clientp.cast::<Transfer>() };
    t.connected = Some(true);
    CURL_PREREQFUNC_OK
}

// —— WebSocket ————————————————————————————————————————————————————————

struct Ws {
    /// First field: dropped before the buffers below.
    easy: Easy,
    id: usize,
    /// Joins the cookie jar or not ([`Shares::get`]).
    jar: Jar,
    state: WsState,
}

enum WsState {
    Connecting {
        _headers: SList,
        reply: oneshot::Sender<PlatformWebSocket>,
        handle: Arc<Handle>,
        max_message: usize,
    },
    Open(Box<WsOpen>),
}

struct WsOpen {
    sock: Socket,
    sendq: VecDeque<(Bytes, c_uint, usize, oneshot::Sender<()>)>,
    inbox: Arc<Inbox>,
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
    /// `ClientOptions::max_ws_message`: a larger data message closes with 1009.
    max_message: usize,
}

const WS_BUF: usize = 16 * 1024;

impl WsOpen {
    fn new(sock: Socket, max_message: usize, inbox: Arc<Inbox>) -> Self {
        Self {
            sock,
            max_message,
            sendq: VecDeque::new(),
            inbox,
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

    /// Operations fail with `err` from now on; frames already queued (a
    /// close among them) still flush.
    fn fail(&mut self, err: NetError) {
        self.inbox.end(err.clone());
        self.dead.get_or_insert(err);
    }

    /// The transport is gone: nothing can be sent either.
    fn kill(&mut self, err: NetError) {
        self.want = 0; // never poll a dead socket (readiness would spin the reactor)
        for (.., reply) in self.sendq.drain(..) {
            reply.complete(Err(err.clone()));
        }
        self.fail(err);
    }

    /// Queue our close frame (once), behind any frame already in flight so
    /// frames never interleave.
    fn queue_close(&mut self, payload: Bytes) {
        if !std::mem::replace(&mut self.close_sent, true) {
            let (tx, _rx) = oneshot::channel();
            self.sendq.push_back((payload, CURLWS_CLOSE, 0, tx));
            self.want |= CURL_WAIT_POLLOUT; // flushed on the next service pass
        }
    }

    fn service(&mut self, easy: &Easy, send: WsSend, recv: WsRecv) {
        self.want = 0;
        self.flush(easy, send);
        self.receive(easy, recv);
    }

    /// Send queued frames in order, without blocking.
    fn flush(&mut self, easy: &Easy, send: WsSend) {
        while let Some((buf, flags, off, _)) = self.sendq.front_mut() {
            let rest = &buf[*off..];
            let mut written = 0usize;
            // SAFETY: open connect-only easy on the reactor thread; `rest` is valid.
            let rc = unsafe {
                send(
                    easy.raw(),
                    rest.as_ptr().cast(),
                    rest.len(),
                    &raw mut written,
                    0,
                    *flags,
                )
            };
            match rc {
                CURLE_OK | CURLE_AGAIN => {
                    *off += written.min(rest.len());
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
                    self.kill(map_code(
                        code,
                        easy.api.strerror(code),
                        0,
                        TimeoutPhase::Idle,
                    ));
                    return;
                }
            }
        }
    }

    /// Read while the inbox wants a message (none once failed).
    fn receive(&mut self, easy: &Easy, recv: WsRecv) {
        while !self.peer_closed && self.inbox.wants() {
            if self.buf.is_empty() {
                self.buf = vec![0; WS_BUF];
            }
            let mut n = 0usize;
            let mut meta: *const WsFrame = ptr::null();
            // SAFETY: `buf` is writable for its length; curl fills `n` / `meta`.
            let rc = unsafe {
                recv(
                    easy.raw(),
                    self.buf.as_mut_ptr().cast(),
                    self.buf.len(),
                    &raw mut n,
                    &raw mut meta,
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
                    self.kill(map_code(
                        code,
                        easy.api.strerror(code),
                        0,
                        TimeoutPhase::Idle,
                    ));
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
                // curl answers pings itself, as every other OS stack does:
                // only the close is a message.
                if flags & CURLWS_CLOSE != 0 {
                    let close = match crate::ws::parse_close(&payload) {
                        Ok(close) => close,
                        Err(e) => return self.kill(e),
                    };
                    self.peer_closed = true;
                    // Echo the close (RFC 6455 §5.5.1).
                    self.queue_close(close.as_ref().map_or_else(Bytes::new, |(code, _)| {
                        Bytes::copy_from_slice(&code.to_be_bytes())
                    }));
                    self.inbox.push(WsMessage::Close(close));
                }
                continue;
            }
            if self.data.is_empty() {
                self.data_flags = flags;
            }
            if self.data.len() + chunk.len() > self.max_message {
                // Close with 1009; the socket only flushes from now on.
                self.queue_close(Bytes::copy_from_slice(
                    &crate::ws::CLOSE_TOO_BIG.to_be_bytes(),
                ));
                return self.fail(NetError::BodyLimit(self.max_message as u64));
            }
            self.data.extend_from_slice(chunk);
            if bytesleft > 0 || flags & CURLWS_CONT != 0 {
                continue; // more of this frame / message
            }
            let payload = self.data.split().freeze();
            let msg = if self.data_flags & CURLWS_TEXT != 0 {
                WsMessage::Text(payload)
            } else {
                WsMessage::Binary(payload)
            };
            match crate::ws::received(msg) {
                Ok(msg) => self.inbox.push(msg),
                Err(e) => return self.kill(e),
            }
        }
    }
}

// —— Reactor ————————————————————————————————————————————————————————

/// Share handles, used on the reactor thread only (no lock callbacks).
/// One multi already shares connections + DNS; these carry TLS sessions
/// across easy handles, and `jar` also the cookie jar: `CURLOPT_SHARE` of a
/// cookie-sharing handle turns the jar on for that easy, so requests
/// without cookies take `plain`. Either may be null (OOM: no sharing).
struct Shares {
    plain: RawShare,
    /// Null unless the client uses cookies.
    jar: RawShare,
}

/// Whether an easy handle joins the client's cookie jar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Jar {
    Join,
    Skip,
}

impl Jar {
    fn of(req: &Prepared) -> Self {
        if req.use_cookies {
            Self::Join
        } else {
            Self::Skip
        }
    }
}

impl Shares {
    fn new(api: &Api, options: &ClientOptions) -> Self {
        let share = |data: &[c_int]| {
            // SAFETY: plain constructor (null on OOM).
            let share = unsafe { (api.share_init)() };
            if !share.is_null() {
                for &d in data {
                    // SAFETY: CURLSHOPT_SHARE reads one `int` (`curl_lock_data`).
                    let _ = unsafe { (api.share_setopt)(share, CURLSHOPT_SHARE, d) };
                }
            }
            share
        };
        Self {
            plain: share(&[CURL_LOCK_DATA_SSL_SESSION]),
            jar: if options.use_cookies {
                share(&[CURL_LOCK_DATA_SSL_SESSION, CURL_LOCK_DATA_COOKIE])
            } else {
                ptr::null_mut()
            },
        }
    }

    fn get(&self, jar: Jar) -> RawShare {
        if jar == Jar::Join && !self.jar.is_null() {
            self.jar
        } else {
            self.plain
        }
    }

    fn cleanup(&self, api: &Api) {
        for share in [self.plain, self.jar] {
            if !share.is_null() {
                // SAFETY: no easy references the share anymore.
                let _ = unsafe { (api.share_cleanup)(share) };
            }
        }
    }
}

struct Reactor {
    api: &'static Api,
    /// For the next hop of a redirect ([`transfer`]).
    options: Arc<ClientOptions>,
    multi: RawMulti,
    shares: Shares,
    handle: Arc<Handle>,
    http: HashMap<usize, TransferBox>,
    ws: HashMap<usize, Ws>,
    fds: Vec<WaitFd>,
    /// The client is gone ([`Cmd::Shutdown`]): exit once no transfer or
    /// socket is left (live bodies and sockets keep the reactor running).
    closing: bool,
}

/// Commands one turn applies before it serves I/O: a burst of starts or
/// sends cannot hold back ready transfers (the rest go next turn, which
/// then does not wait in `curl_multi_poll`).
const COMMANDS_PER_TURN: usize = 64;

impl Reactor {
    fn run(mut self, rx: &Receiver<Cmd>) {
        // One turn is one OS callback: the wakes of every transfer it serves
        // are queued in batches, and a panic in it ends the reactor (live
        // transfers then fail through their dropped senders).
        loop {
            let backlog = match rt::os_callback(|| self.turn(rx)) {
                None => return,
                Some(Err(rc)) => return self.fail_all("curl_multi_perform", rc),
                Some(Ok(backlog)) => backlog,
            };
            if self.finished() {
                return;
            }
            self.fds.clear();
            for ws in self.ws.values() {
                // A failed socket may still flush its close (`want` is
                // cleared once the transport is gone).
                if let WsState::Open(o) = &ws.state
                    && o.want != 0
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
            let rc = unsafe {
                (self.api.poll)(
                    self.multi,
                    self.fds.as_mut_ptr(),
                    self.fds.len() as c_uint,
                    if backlog { 0 } else { c_int::MAX },
                    &raw mut n,
                )
            };
            if multi_failed(rc) {
                return self.fail_all("curl_multi_poll", rc);
            }
        }
    }

    /// Commands (at most [`COMMANDS_PER_TURN`]: `true` = more are waiting),
    /// then everything curl has ready; `Err` = the multi failed.
    fn turn(&mut self, rx: &Receiver<Cmd>) -> Result<bool, c_int> {
        let mut backlog = true;
        for _ in 0..COMMANDS_PER_TURN {
            let Ok(cmd) = rx.try_recv() else {
                backlog = false;
                break;
            };
            self.command(cmd);
        }
        if self.finished() {
            return Ok(false);
        }
        let mut running = 0;
        // SAFETY: multi owned by this thread.
        let rc = unsafe { (self.api.multi_perform)(self.multi, &raw mut running) };
        if multi_failed(rc) {
            return Err(rc);
        }
        self.drain_done();
        self.service_ws();
        Ok(backlog)
    }

    /// The multi itself failed (`api` returned `rc`): its state is no longer
    /// to be trusted, so every transfer and socket fails with that error,
    /// once, and the reactor ends (dropping it frees the handles); the
    /// client's next request starts a fresh one. Retrying would spin on a
    /// persistent failure and strand what is in flight.
    #[cold]
    fn fail_all(&mut self, api: &'static str, rc: c_int) {
        // First: a consumer that retries at once already gets a new reactor.
        *self.handle.wake() = None;
        let err = NetError::backend("libcurl", rc.into(), format!("{api} failed"));
        for tb in self.http.values_mut() {
            // SAFETY: reactor thread, outside curl callbacks.
            unsafe { tb.get() }.tx.fail(err.clone());
        }
        for ws in self.ws.values_mut() {
            match &mut ws.state {
                WsState::Open(o) => o.kill(err.clone()),
                WsState::Connecting { reply, .. } => reply.complete(Err(err.clone())),
            }
        }
    }

    #[inline]
    fn finished(&self) -> bool {
        self.closing && self.http.is_empty() && self.ws.is_empty()
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Shutdown => self.closing = true,
            Cmd::Start(tb) => self.add(tb),
            Cmd::Flow(id) => {
                let Some(tb) = self.http.get_mut(&id) else {
                    return;
                };
                // SAFETY: outside curl callbacks; reference dropped before easy_pause.
                let t = unsafe { tb.get() };
                if t.intake == Intake::Open
                    || t.tx.is_paused()
                    || std::mem::replace(&mut t.intake, Intake::Open) != Intake::Paused
                {
                    return;
                }
                let easy = t.easy.raw();
                // SAFETY: may re-enter write_cb, which takes its own reference.
                let rc = unsafe { (self.api.easy_pause)(easy, CURLPAUSE_CONT) };
                // A transfer that cannot resume would stall for good: it ends.
                if rc != CURLE_OK
                    && let Some(tb) = self.http.remove(&id)
                {
                    self.remove(easy);
                    let _ = tb.into_inner().finish(rc);
                }
            }
            Cmd::Cancel(id) => {
                if let Some(mut tb) = self.http.remove(&id) {
                    // SAFETY: outside curl callbacks.
                    self.remove(unsafe { tb.get() }.easy.raw());
                    // A cancelled consumer is closed: no next hop.
                    let _ = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK);
                }
            }
            Cmd::WsConnect(ws) => {
                ws.easy.attach_share(self.shares.get(ws.jar));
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
                    // Connecting: dropping `reply` is all (the future is gone).
                    if let WsState::Open(o) = &mut ws.state {
                        // Best-effort close (1000): one flush without
                        // blocking, in order behind any frame in flight.
                        if o.dead.is_none() {
                            o.queue_close(Bytes::copy_from_slice(&1000u16.to_be_bytes()));
                        }
                        if let Some(send) = self.api.ws_send {
                            o.flush(&ws.easy, send);
                        }
                        o.kill(NetError::Cancelled);
                    }
                    self.remove(ws.easy.raw());
                }
            }
        }
    }

    fn ws_op(&mut self, id: usize, op: WsOp) {
        let open = self.ws.get_mut(&id).and_then(|ws| match &mut ws.state {
            WsState::Open(o) => Some(o),
            WsState::Connecting { .. } => None,
        });
        let Some(o) = open else {
            let err = NetError::Protocol("websocket not open".into());
            if let WsOp::Send(.., reply) = op {
                reply.complete(Err(err));
            }
            return;
        };
        if let Some(err) = o.dead.clone() {
            if let WsOp::Send(.., reply) = op {
                reply.complete(Err(err));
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
            // The turn's `service_ws` reads for it.
            WsOp::Want => {}
        }
    }

    /// Put a transfer on the multi.
    fn add(&mut self, mut tb: TransferBox) {
        // SAFETY: not yet on the multi → no callbacks can alias.
        let t = unsafe { tb.get() };
        // A cancellation posted before Start may already have been consumed.
        if t.tx.is_closed() {
            return;
        }
        t.easy.attach_share(self.shares.get(t.jar));
        let (id, easy) = (t.id, t.easy.raw());
        // SAFETY: valid easy + multi, reactor thread.
        let rc = unsafe { (self.api.multi_add)(self.multi, easy) };
        if rc == 0 {
            self.http.insert(id, tb);
        } else {
            t.tx.fail(NetError::io(format!("curl_multi_add_handle failed ({rc})")));
        }
    }

    /// Start a redirect's next hop under the same id (cancellation and
    /// flow control keep addressing it).
    fn follow(&mut self, id: usize, next: NextHop) {
        let NextHop { req, hops, tx } = next;
        let fail = tx.clone();
        match transfer(self.api, &self.options, id, req, hops, tx) {
            Ok(tb) => self.add(tb),
            Err(e) => fail.fail(e),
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
            let msg = unsafe { (self.api.multi_info_read)(self.multi, &raw mut left) };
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
            let _ = unsafe { (self.api.easy_getinfo)(easy, CURLINFO_PRIVATE, &raw mut id) };
            let id = id as usize;
            if let Some(tb) = self.http.remove(&id) {
                self.remove(easy);
                // Removed from the multi → no callbacks.
                if let Some(next) = tb.into_inner().finish(result) {
                    self.follow(id, next);
                }
            } else if self
                .ws
                .get(&id)
                .is_some_and(|ws| matches!(ws.state, WsState::Connecting { .. }))
                && let Some(ws) = self.ws.remove(&id)
            {
                // A connect-only easy stays on the multi while its socket is
                // used (`curl_ws_*` stop working once it is removed).
                self.ws_connected(ws, result);
            }
        }
    }

    fn ws_connected(&mut self, ws: Ws, result: CurlCode) {
        let WsState::Connecting {
            _headers: headers,
            reply,
            handle,
            max_message,
        } = ws.state
        else {
            unreachable!("drain_done passes connecting sockets only");
        };
        if !headers.raw.is_null() {
            // SAFETY: null clears the option, so curl keeps no pointer into
            // the list freed next.
            let _ = unsafe { ws.easy.ptr(CURLOPT_HTTPHEADER, ptr::null()) };
        }
        drop(headers);
        let code = ws.easy.info_long(CURLINFO_RESPONSE_CODE);
        let outcome = if result != CURLE_OK {
            Err(map_code(
                result,
                self.api.strerror(result),
                ws.easy.info_long(CURLINFO_OS_ERRNO),
                ws.easy.timeout_phase(),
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
                let id = ws.id;
                let inbox = Arc::new(Inbox::default());
                let open = WsOpen::new(sock, max_message, Arc::clone(&inbox));
                self.ws.insert(
                    id,
                    Ws {
                        state: WsState::Open(Box::new(open)),
                        ..ws
                    },
                );
                reply.complete(Ok(PlatformWebSocket { id, handle, inbox }));
            }
            Err(e) => {
                self.remove(ws.easy.raw());
                reply.complete(Err(e));
            }
        }
    }

    fn service_ws(&mut self) {
        let (Some(send), Some(recv)) = (self.api.ws_send, self.api.ws_recv) else {
            return;
        };
        for ws in self.ws.values_mut() {
            // A failed socket still flushes its queued close.
            if let WsState::Open(o) = &mut ws.state
                && (o.dead.is_none() || !o.sendq.is_empty())
            {
                o.service(&ws.easy, send, recv);
            }
        }
    }
}

/// The reactor owns the multi and the shares: they are freed when it
/// ends, and also when its thread never started (a failed spawn drops the
/// reactor unrun).
impl Drop for Reactor {
    fn drop(&mut self) {
        // Stop cross-thread wakeups before the multi is freed.
        *self.handle.wake() = None;
        for (_, mut tb) in self.http.drain() {
            // SAFETY: the sole owner (its thread, or unrun), outside callbacks.
            let easy = unsafe { tb.get() }.easy.raw();
            // SAFETY: valid easy + multi.
            let _ = unsafe { (self.api.multi_remove)(self.multi, easy) };
            // The client is gone: a pending redirect ends here too.
            if let Some(next) = tb.into_inner().finish(CURLE_ABORTED_BY_CALLBACK) {
                next.tx.fail(NetError::Cancelled);
            }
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
        self.shares.cleanup(self.api);
    }
}

// —— Client ——————————————————————————————————————————————————————————

struct Runtime {
    handle: Arc<Handle>,
    thread: Option<JoinHandle<()>>,
}

/// Lazy curl multi + reactor — `Client::new` does not start a thread.
pub(crate) struct PlatformClient {
    options: Arc<ClientOptions>,
    runtime: Mutex<Option<Runtime>>,
}

impl std::fmt::Debug for PlatformClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformClient").finish_non_exhaustive()
    }
}

impl PlatformClient {
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        let _ = curl()?;
        Ok(Self {
            options,
            runtime: Mutex::new(None),
        })
    }

    fn handle(&self) -> Result<Arc<Handle>, NetError> {
        let mut slot = crate::util::lock(&self.runtime);
        // A reactor ends early only when its multi failed (it stopped its
        // wakeups first): start another.
        if let Some(rt) = slot.as_ref()
            && rt.handle.wake().is_some()
        {
            return Ok(Arc::clone(&rt.handle));
        }
        if let Some(t) = slot.take().and_then(|mut rt| rt.thread.take()) {
            let _ = t.join();
        }
        let rt = self.spawn_reactor(curl()?)?;
        let handle = Arc::clone(&rt.handle);
        *slot = Some(rt);
        Ok(handle)
    }

    fn spawn_reactor(&self, api: &'static Api) -> Result<Runtime, NetError> {
        // SAFETY: plain constructor.
        let multi = NonNull::new(unsafe { (api.multi_init)() })
            .ok_or_else(|| NetError::io("curl_multi_init failed"))?;
        if let Some(n) = self.options.max_connections_per_host {
            let n = c_long::try_from(n.get()).unwrap_or(c_long::MAX);
            // SAFETY: CURLMOPT_MAX_HOST_CONNECTIONS takes a `long`.
            let _ = unsafe { (api.multi_setopt)(multi.as_ptr(), CURLMOPT_MAX_HOST_CONNECTIONS, n) };
        }
        let shares = Shares::new(api, &self.options);
        let (tx, rx) = mpsc::channel();
        let handle = Arc::new(Handle {
            api,
            cmd: tx,
            wake: Mutex::new(Some(MultiPtr(multi))),
        });
        let reactor = SendReactor(Reactor {
            api,
            options: Arc::clone(&self.options),
            multi: multi.as_ptr(),
            shares,
            handle: Arc::clone(&handle),
            http: HashMap::new(),
            ws: HashMap::new(),
            fds: Vec::new(),
            closing: false,
        });
        let qos = self.options.network_qos;
        let thread = thread::Builder::new()
            .name("net-curl".into())
            .stack_size(REACTOR_STACK)
            .spawn(move || {
                let _ = qos::set_current(qos);
                reactor.run(&rx);
            })
            .map_err(NetError::from)?;
        Ok(Runtime {
            handle,
            thread: Some(thread),
        })
    }

    pub(crate) fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let handle = self.handle()?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        tx.set_control(Arc::new(Control {
            id,
            handle: Arc::clone(&handle),
        }));
        handle.post(Cmd::Start(transfer(
            curl()?,
            &self.options,
            id,
            req,
            0,
            tx,
        )?))
    }

    pub(crate) async fn connect_ws(&self, req: Prepared) -> Result<PlatformWebSocket, NetError> {
        let api = curl()?;
        if api.ws_send.is_none() || api.ws_recv.is_none() {
            return Err(NetError::Unsupported(
                "libcurl WebSockets (need curl ≥ 7.86 built with ws)",
            ));
        }
        let handle = self.handle()?;
        let easy = Easy::new(api)?;
        let headers = SList::from_headers(api, &req.headers)?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        easy.set_url(&req.url)?;
        easy.long(CURLOPT_CONNECT_ONLY, 2)?;
        // SAFETY: opaque id value, never dereferenced.
        unsafe { easy.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
        if !headers.raw.is_null() {
            // SAFETY: slist owned by the `Ws` entry, freed after the easy.
            unsafe { easy.ptr(CURLOPT_HTTPHEADER, headers.raw) }?;
        }
        easy.timeouts(super::EffectiveTimeouts {
            idle: None, // a connect-only handle would trip LOW_SPEED once idle
            ..req.timeouts
        })?;
        common(&self.options, &easy, &req)?;
        let jar = Jar::of(&req);
        let connect = req.timeouts.connect;
        drop(req);
        let (reply, rx) = oneshot::channel();
        handle.post(Cmd::WsConnect(Box::new(Ws {
            easy,
            id,
            jar,
            state: WsState::Connecting {
                _headers: headers,
                reply,
                handle: Arc::clone(&handle),
                max_message: usize::try_from(self.options.max_ws_message).unwrap_or(usize::MAX),
            },
        })))?;
        // Dropped before the handshake resolved (e.g. the core's total
        // timeout): detach the easy now instead of letting it connect on.
        let pending = PendingWs {
            id,
            handle: &handle,
        };
        // curl's connect timeout ends with the TCP / TLS connect, and a
        // connect-only handle has no idle bound: a server that takes the
        // upgrade request and never answers would hold it for good. The
        // whole handshake runs under the connect budget (on expiry
        // `pending` detaches the easy).
        let Ok(socket) = rt::timeout(connect, rx).await else {
            return Err(NetError::timeout(TimeoutPhase::Connect));
        };
        std::mem::forget(pending);
        socket
    }
}

/// One hop of an HTTP exchange (`hops` = redirects followed before it),
/// ready for the multi.
fn transfer(
    api: &'static Api,
    options: &ClientOptions,
    id: usize,
    req: Prepared,
    hops: u32,
    tx: ChunkSender,
) -> Result<TransferBox, NetError> {
    let mut req_headers = SList::from_headers(api, &req.headers)?;
    let body_len = req.body.as_ref().map_or(0, Bytes::len);
    if body_len > EXPECT_THRESHOLD && !req.headers.contains_key(http::header::EXPECT) {
        // The body is already in memory and no other OS stack sends
        // `Expect`: skip the 100-continue round trip (or 1 s stall).
        req_headers.append(c"Expect:")?;
    }
    let mut tb = TransferBox::new(Transfer {
        easy: Easy::new(api)?,
        id,
        req_headers,
        jar: Jar::of(&req),
        decompress: req.decompress,
        req,
        hops,
        next: None,
        tx,
        head_pending: true,
        head_bytes: 0,
        resp_headers: HeaderMap::new(),
        status: None,
        intake: Intake::Open,
        connected: (api.version_num >= since::PREREQ).then_some(false),
        errbuf: ErrBuf::new(),
    });
    let raw = tb.0.as_ptr();
    // SAFETY: freshly created, not on any multi → no callback aliasing.
    let t = unsafe { tb.get() };
    let e = &t.easy;
    let req = &t.req;
    e.set_url(&req.url)?;
    // SAFETY: id smuggled as an opaque pointer value; never dereferenced.
    unsafe { e.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
    // SAFETY: writable `CURL_ERROR_SIZE` block owned by the transfer, freed after the easy.
    unsafe { e.ptr(CURLOPT_ERRORBUFFER, t.errbuf.as_mut_ptr().cast()) }?;
    e.data_callback(CURLOPT_WRITEFUNCTION, write_cb)?;
    e.data_callback(CURLOPT_HEADERFUNCTION, header_cb)?;
    // SAFETY: the transfer box outlives the easy (easy is its first field).
    unsafe { e.ptr(CURLOPT_WRITEDATA, raw.cast()) }?;
    // SAFETY: as above.
    unsafe { e.ptr(CURLOPT_HEADERDATA, raw.cast()) }?;
    if t.connected.is_some() {
        e.prereq_callback(prereq_cb)?;
        // SAFETY: as above.
        unsafe { e.ptr(CURLOPT_PREREQDATA, raw.cast()) }?;
    }
    if !t.req_headers.raw.is_null() {
        // SAFETY: slist owned by the transfer, freed after the easy.
        unsafe { e.ptr(CURLOPT_HTTPHEADER, t.req_headers.raw) }?;
    }

    match req.method.as_str() {
        "GET" => {} // default on a fresh easy handle
        "HEAD" => e.long(CURLOPT_NOBODY, 1)?,
        "POST" => e.long(CURLOPT_POST, 1)?,
        m => e.str(CURLOPT_CUSTOMREQUEST, &cstring(m, "method")?)?,
    }
    if let Some(body) = &req.body {
        // SAFETY: body bytes owned by the transfer (not copied by curl).
        unsafe { e.ptr(CURLOPT_POSTFIELDS, body.as_ptr().cast()) }?;
        e.off(CURLOPT_POSTFIELDSIZE_LARGE, body.len() as i64)?;
    } else if sends_empty_body(&req.method) {
        // `Content-Length: 0` (a POST without POSTFIELDS would read
        // stdin; other methods would send no length).
        // SAFETY: static empty string.
        unsafe { e.ptr(CURLOPT_POSTFIELDS, c"".as_ptr().cast()) }?;
        e.off(CURLOPT_POSTFIELDSIZE_LARGE, 0)?;
    }

    if t.decompress {
        e.str(CURLOPT_ACCEPT_ENCODING, c"")?; // every encoding curl supports
    }
    let version = api.http_version(options.http_version, req);
    e.long(CURLOPT_HTTP_VERSION, version)?;
    if matches!(version, CURL_HTTP_VERSION_2TLS | CURL_HTTP_VERSION_3) {
        e.long(CURLOPT_PIPEWAIT, 1)?; // prefer multiplexing over new connections
    }
    if api.version_num >= since::SHARED_RECV_BUFFER {
        e.long(CURLOPT_BUFFERSIZE, READ_SIZE)?;
    }
    if early_data(api, req) {
        e.long(CURLOPT_SSL_OPTIONS, CURLSSLOPT_EARLYDATA)?;
    }
    e.long(CURLOPT_SUPPRESS_CONNECT_HEADERS, 1)?;
    // Dead peers are found on every OS. curl's 60 s default would wake
    // the radio on every pooled socket; connections idle past curl's
    // 118 s MAXAGE are never reused anyway.
    e.long(CURLOPT_TCP_KEEPALIVE, 1)?;
    e.long(CURLOPT_TCP_KEEPIDLE, KEEPALIVE_IDLE_SECS)?;
    e.long(CURLOPT_TCP_KEEPINTVL, KEEPALIVE_IDLE_SECS)?;
    if has_token(&req.headers, &http::header::CONNECTION, b"close") {
        // The portable "do not reuse": curl would otherwise pool it.
        e.long(CURLOPT_FORBID_REUSE, 1)?;
    }
    e.timeouts(req.timeouts)?;
    common(options, e, req)?;
    Ok(tb)
}

/// Options shared by HTTP transfers and WebSocket upgrades.
fn common(options: &ClientOptions, e: &Easy, req: &Prepared) -> Result<(), NetError> {
    if options.accepts_invalid_certs() {
        e.long(CURLOPT_SSL_VERIFYPEER, 0)?;
        e.long(CURLOPT_SSL_VERIFYHOST, 0)?;
    }
    e.set_proxy(&options.proxy, &req.uri)?;
    if req.use_cookies {
        // Empty COOKIEFILE enables the in-memory cookie engine (no disk
        // jar). Cookies are on by default: a build without them still
        // serves requests, cookie-less.
        e.str_if_built(CURLOPT_COOKIEFILE, c"")?;
    }
    Ok(())
}

/// Aborts a WebSocket handshake whose `connect_ws` future was dropped.
struct PendingWs<'a> {
    id: usize,
    handle: &'a Handle,
}

impl Drop for PendingWs<'_> {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::WsDrop(self.id));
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
        let rt = self
            .runtime
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(mut rt) = rt else {
            return;
        };
        let _ = rt.handle.post(Cmd::Shutdown);
        // Only this client and the reactor hold the handle: nothing is in
        // flight, so the reactor exits now. Otherwise live bodies / sockets
        // (each holds the handle) keep it running and it exits after the
        // last one; don't block on that.
        if Arc::strong_count(&rt.handle) <= 2
            && let Some(t) = rt.thread.take()
        {
            let _ = t.join();
        }
    }
}

/// WebSocket served by the client's reactor.
pub(crate) struct PlatformWebSocket {
    id: usize,
    handle: Arc<Handle>,
    inbox: Arc<Inbox>,
}

impl std::fmt::Debug for PlatformWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformWebSocket")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PlatformWebSocket {
    async fn op_send(&self, buf: Bytes, flags: c_uint) -> Result<(), NetError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .post(Cmd::Ws(self.id, WsOp::Send(buf, flags, tx)))?;
        rx.await
    }

    pub(crate) async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (buf, flags) = match message {
            WsMessage::Text(b) => (b, CURLWS_TEXT),
            WsMessage::Binary(b) => (b, CURLWS_BINARY),
            WsMessage::Ping(b) => (b, CURLWS_PING),
            WsMessage::Pong(b) => (b, CURLWS_PONG),
            WsMessage::Close(_) => {
                return Err(NetError::Invalid("close via WsConnection::close".into()));
            }
        };
        self.op_send(buf, flags).await
    }

    /// Next data or close message. Cancel-safe: a message read for this
    /// future stays in the inbox if it is dropped.
    pub(crate) async fn recv(&self) -> Result<WsMessage, NetError> {
        let mut reg = Parked::new(&self.inbox);
        poll_fn(|cx| {
            let ask = {
                let mut s = self.inbox.state();
                if let Some(msg) = s.ready.pop_front() {
                    return Poll::Ready(Ok(msg));
                }
                if let Some(err) = &s.end {
                    return Poll::Ready(Err(err.clone()));
                }
                s.park(cx, &mut reg.slot)
            };
            if ask {
                self.want()?;
            }
            Poll::Pending
        })
        .await
    }

    /// Close handshake: our close frame, then the peer's, within
    /// [`crate::ws::CLOSE_TIMEOUT`] for all of it (then the connection is
    /// dropped with the socket). Messages that arrive meanwhile are
    /// dropped; ones received before stay for `recv`.
    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason.as_bytes());
        let handshake = async {
            self.op_send(Bytes::from(payload), CURLWS_CLOSE).await?;
            let mut reg = Parked::new(&self.inbox);
            poll_fn(|cx| {
                let ask = {
                    let mut s = self.inbox.state();
                    if s.peer_closed {
                        return Poll::Ready(Ok(()));
                    }
                    if let Some(err) = &s.end {
                        return Poll::Ready(Err(err.clone()));
                    }
                    s.closing = true;
                    s.park(cx, &mut reg.slot)
                };
                if ask {
                    self.want()?;
                }
                Poll::Pending
            })
            .await
        };
        rt::timeout(crate::ws::CLOSE_TIMEOUT, handshake)
            .await
            .unwrap_or_else(|_| Err(NetError::timeout(TimeoutPhase::Total)))
    }

    /// Parked on the inbox: wake the reactor to read.
    fn want(&self) -> Result<(), NetError> {
        self.handle.post(Cmd::Ws(self.id, WsOp::Want))
    }
}

/// A `recv` / `close` future's waiter entry; it leaves when the future is
/// dropped, so a stale waiter keeps no read going and a sibling future of
/// the same task keeps its own.
struct Parked<'a> {
    inbox: &'a Inbox,
    slot: crate::util::Slot,
}

impl<'a> Parked<'a> {
    fn new(inbox: &'a Inbox) -> Self {
        Self {
            inbox,
            slot: crate::util::Slot::default(),
        }
    }
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        if self.slot.joined() {
            self.inbox.state().waiters.leave(&mut self.slot);
        }
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::WsDrop(self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hand-copied `CURL*` numbers (here and in `curl_gate.rs`) are
    /// what the installed `curl/curl.h` says: each constant's expression
    /// is compiled next to the header's name for it. Needs a C compiler
    /// and the libcurl headers (run on the Linux CI image:
    /// `cargo test -p net -- --ignored constants_match_curl_h`).
    #[test]
    #[ignore = "needs cc and the libcurl headers"]
    fn constants_match_curl_h() {
        use std::fmt::Write as _;
        let src = [include_str!("linux.rs"), include_str!("curl_gate.rs")].concat();
        let mut c = String::from("#include <stdio.h>\n#include <curl/curl.h>\nint main(void) {\n");
        let mut n = 0;
        for line in src.lines().map(str::trim) {
            let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
            let Some(rest) = line.strip_prefix("const CURL") else {
                continue;
            };
            let Some((name, value)) = rest.split_once(':').zip(rest.split_once(" = ")) else {
                continue;
            };
            let name = format!("CURL{}", name.0);
            // `LongOpt(84)` → `84`; `0x10_0000 + 21` → `0x100000 + 21`.
            let expr = value.1.trim_end_matches(';').replace('_', "");
            let expr = expr
                .split_once('(')
                .map_or(expr.as_str(), |(_, e)| e.trim_end_matches(')'));
            let _ = writeln!(
                c,
                "  if ((long long)({name}) != (long long)({expr})) {{ printf(\"{name}: curl.h %lld, ours %lld\\n\", (long long)({name}), (long long)({expr})); return 1; }}"
            );
            n += 1;
        }
        c.push_str("  return 0;\n}\n");
        assert!(n > 60, "constants found: {n}");
        let dir = std::env::temp_dir().join(format!("net-curl-consts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("c.c"), c).unwrap();
        let built = std::process::Command::new("cc")
            .args(["c.c", "-o", "c"])
            .current_dir(&dir)
            .output()
            .expect("cc");
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let ran = std::process::Command::new(dir.join("c"))
            .output()
            .expect("run");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stdout)
        );
    }

    fn get(url: &str) -> Prepared {
        Prepared {
            method: http::Method::GET,
            url: url.into(),
            uri: url.parse().unwrap(),
            headers: HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts::default().into(),
            use_cookies: false,
            decompress: false,
            h3: false,
        }
    }

    /// A fresh transfer for `req` (`hops` followed) and its consumer side.
    fn fresh(req: Prepared, hops: u32) -> (Transfer, crate::reactor::BodyStream) {
        let (tx, body) = crate::reactor::BodyStream::pair();
        let tb = transfer(curl().unwrap(), &ClientOptions::default(), 1, req, hops, tx).unwrap();
        (tb.into_inner(), body)
    }

    /// Feed head `lines` (each gets its CRLF) to a fresh transfer for `req`.
    fn feed(
        req: Prepared,
        lines: &[&str],
    ) -> (Transfer, crate::reactor::BodyStream, Result<(), NetError>) {
        let (mut t, body) = fresh(req, 0);
        let r = lines
            .iter()
            .try_for_each(|l| header(&mut t, format!("{l}\r\n").as_bytes()));
        (t, body, r)
    }

    fn head(
        body: &mut crate::reactor::BodyStream,
    ) -> Option<Result<crate::response::Head, NetError>> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match body.poll_head(&mut cx) {
            std::task::Poll::Ready(h) => Some(h),
            std::task::Poll::Pending => None,
        }
    }

    /// A failing multi fails what is in flight with its error, once, instead
    /// of spinning on it or stranding the transfer; the client's next
    /// request runs on a fresh reactor.
    #[test]
    fn a_failed_multi_ends_the_reactor_not_the_client() {
        unsafe extern "C" fn broken(
            _: RawMulti,
            _: *mut WaitFd,
            _: c_uint,
            _: c_int,
            _: *mut c_int,
        ) -> c_int {
            4 // CURLM_INTERNAL_ERROR
        }
        let Ok(real) = curl() else {
            return; // no libcurl here
        };
        // The loaded library again (a second reference, no second global
        // init: below 7.84 that is not thread-safe beside running tests).
        // SAFETY: as in `load_curl`.
        let syms = unsafe { Container::<Syms>::load("libcurl.so.4") }
            .or_else(|_| unsafe { Container::<Syms>::load("libcurl-gnutls.so.4") })
            .expect("libcurl loaded once already");
        let api: &'static Api = Box::leak(Box::new(Api {
            version_num: real.version_num,
            features: real.features,
            poll: broken,
            wakeup: real.wakeup,
            syms,
        }));
        let client = PlatformClient::new(Arc::new(ClientOptions::default())).unwrap();
        // Accepts and never answers: only the failure can end the request.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        *crate::util::lock(&client.runtime) = Some(client.spawn_reactor(api).unwrap());
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        client.start(get(&url), tx).unwrap();
        let head = rt::run(std::future::poll_fn(|cx| body.poll_head(cx)));
        assert!(
            matches!(
                head,
                Err(NetError::Backend {
                    domain: "libcurl",
                    code: 4,
                    ..
                })
            ),
            "{head:?}"
        );
        drop(body);
        let fresh = client.handle().unwrap();
        assert!(fresh.wake().is_some(), "a live reactor again");
        drop(listener);
    }

    /// A library below the floor or with a synchronous resolver is refused
    /// (and the next candidate tried); one at the floor with asynchronous
    /// DNS serves.
    #[test]
    fn candidate_refusals() {
        let floor = since::FLOOR;
        assert!(refusal(floor, CURL_VERSION_ASYNCHDNS).is_none());
        assert!(refusal(floor - 1, CURL_VERSION_ASYNCHDNS).is_some());
        let sync = refusal(0x08_0e_01, CURL_VERSION_LIBZ).expect("refused");
        assert!(sync.contains("synchronously"), "{sync}");
    }

    #[test]
    fn head_blocks() {
        // 1xx is interim; the final block is delivered.
        let lines = ["HTTP/1.1 100 Continue", "", "HTTP/1.1 200 OK", "x: 1", ""];
        let (_t, mut body, r) = feed(get("http://a.example/"), &lines);
        r.unwrap();
        let h = head(&mut body).unwrap().unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.headers.get("x").unwrap(), "1");
        assert_eq!(h.headers.len(), 1, "the 1xx block's fields are gone");
        // A 3xx without Location, or with redirects off, is final.
        let (_t, mut body, r) = feed(get("http://a.example/"), &["HTTP/1.1 302 Found", ""]);
        r.unwrap();
        assert_eq!(head(&mut body).unwrap().unwrap().status, 302);
        let mut req = get("http://a.example/");
        req.redirects = crate::Redirects::NONE;
        let (t, mut body, r) = feed(req, &["HTTP/1.1 302 Found", "Location: /x", ""]);
        r.unwrap();
        assert!(t.next.is_none());
        assert_eq!(head(&mut body).unwrap().unwrap().status, 302);
    }

    /// Redirects are followed by the core, never by curl: credentials stay
    /// on their origin on every curl (CVE-2022-27776 below 7.83; API-key
    /// headers on every version).
    #[test]
    fn redirect_hops_strip_credentials_off_origin() {
        let mut req = get("https://api.example/v1");
        req.headers.insert("x-api-key", "k".parse().unwrap());
        req.headers
            .insert(http::header::AUTHORIZATION, "Bearer t".parse().unwrap());
        req.headers.insert("x-keep", "v".parse().unwrap());
        // Same host, another port: another origin.
        let lines = [
            "HTTP/1.1 307 Temporary Redirect",
            "Location: https://api.example:8443/v2",
            "",
        ];
        let (t, mut body, r) = feed(req, &lines);
        r.unwrap();
        assert!(
            head(&mut body).is_none(),
            "a followed redirect is not delivered"
        );
        let next = t.finish(CURLE_OK).expect("next hop");
        assert_eq!(next.hops, 1);
        assert_eq!(next.req.uri, "https://api.example:8443/v2");
        assert!(!next.req.headers.contains_key("x-api-key"));
        assert!(!next.req.headers.contains_key(http::header::AUTHORIZATION));
        assert_eq!(next.req.headers.get("x-keep").unwrap(), "v");
        // Same origin: kept.
        let mut req = get("https://api.example/v1");
        req.headers.insert("x-api-key", "k".parse().unwrap());
        let (t, _body, r) = feed(req, &["HTTP/1.1 301 Moved", "Location: /v2", ""]);
        r.unwrap();
        let next = t.finish(CURLE_OK).unwrap();
        assert!(next.req.headers.contains_key("x-api-key"));
    }

    #[test]
    fn redirect_limit_fails_the_head() {
        let mut req = get("http://a.example/");
        req.redirects = crate::Redirects { max: 1 };
        let (mut t, _body) = fresh(req, 1);
        let r = ["HTTP/1.1 302 Found", "Location: /x", ""]
            .iter()
            .try_for_each(|l| header(&mut t, format!("{l}\r\n").as_bytes()));
        assert!(matches!(r, Err(NetError::TooManyRedirects)), "{r:?}");
    }

    /// A server choosing the head's size gets an error, not unbounded
    /// memory (curl < 8.3 sets no bound) or an abort (`HeaderMap` panics
    /// past 32,768 names).
    #[test]
    fn head_is_bounded() {
        let (mut t, _body) = fresh(get("http://a/"), 0);
        header(&mut t, b"HTTP/1.1 200 OK\r\n").unwrap();
        let fields = (0..40_000)
            .map(|i| header(&mut t, format!("h{i}:\r\n").as_bytes()))
            .position(|r| r.is_err());
        assert_eq!(fields, Some(crate::util::MAX_HEAD_FIELDS));
        let (mut t, _body) = fresh(get("http://a/"), 0);
        let long = format!("x: {}\r\n", "v".repeat(8 * 1024));
        let lines = (0..64).position(|_| header(&mut t, long.as_bytes()).is_err());
        assert_eq!(lines, Some(MAX_HEAD_BYTES / long.len()));
    }

    /// A message read for a receive that was then cancelled waits for the
    /// next one; the reactor reads only while someone waits and nothing is
    /// ready, or a close waits for the peer's frame.
    #[test]
    fn inbox_keeps_messages_across_cancelled_receives() {
        let inbox = Inbox::default();
        let cx = Context::from_waker(std::task::Waker::noop());
        assert!(!inbox.wants(), "nobody waits");
        let mut slot = crate::util::Slot::default();
        assert!(inbox.state().park(&cx, &mut slot), "the first park asks");
        let mut again = crate::util::Slot::default();
        assert!(!inbox.state().park(&cx, &mut again), "one ask per wait");
        assert!(inbox.wants());
        inbox.push(WsMessage::Binary(Bytes::from_static(b"m")));
        assert!(!inbox.wants(), "ready: no more reads");
        // Both receives are cancelled before polling again.
        inbox.state().waiters.leave(&mut slot);
        inbox.state().waiters.leave(&mut again);
        let msg = inbox.state().ready.pop_front();
        assert_eq!(msg, Some(WsMessage::Binary(Bytes::from_static(b"m"))));
        // Closing reads on and drops data; the peer's close ends it.
        inbox.state().closing = true;
        assert!(inbox.wants());
        inbox.push(WsMessage::Text(Bytes::from_static(b"late")));
        inbox.push(WsMessage::Close(None));
        let s = inbox.state();
        assert!(s.peer_closed && s.end.is_some());
        assert_eq!(s.ready.len(), 1, "only the close");
    }

    #[test]
    fn error_taxonomy() {
        assert_eq!(
            map_code(
                CURLE_OPERATION_TIMEDOUT,
                String::new(),
                0,
                TimeoutPhase::Connect
            ),
            NetError::timeout(TimeoutPhase::Connect)
        );
        assert_eq!(
            map_code(
                CURLE_TOO_MANY_REDIRECTS,
                String::new(),
                0,
                TimeoutPhase::Idle
            ),
            NetError::TooManyRedirects
        );
        assert!(matches!(
            map_code(
                CURLE_COULDNT_CONNECT,
                String::new(),
                0,
                TimeoutPhase::Connect
            ),
            NetError::Connect(_)
        ));
        assert!(matches!(
            map_code(56, String::new(), 0, TimeoutPhase::Idle),
            NetError::Backend {
                domain: "curl",
                code: 56,
                ..
            }
        ));
        assert!(matches!(
            map_code(56, String::new(), 104, TimeoutPhase::Idle),
            NetError::Io(_)
        ));
        assert!(
            matches!(
                map_code(92, String::new(), 111, TimeoutPhase::Idle),
                NetError::Backend { code: 92, .. }
            ),
            "a stale errno does not override an HTTP/2 stream error"
        );
    }
}
