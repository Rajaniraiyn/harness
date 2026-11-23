//! The libcurl symbol table: resolved once with `dlopen2`, never unloaded, so every pointer
//! into it is valid for the life of the process (`&'static Api`).

use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_void},
    ops::Deref,
    sync::OnceLock,
};

use dlopen2::wrapper::{Container, WrapperApi};

use super::gate::{self, since};
use crate::{Error, Kind};

pub(super) type CurlCode = c_int;
pub(super) type RawEasy = *mut c_void;
pub(super) type RawMulti = *mut c_void;
pub(super) type RawShare = *mut c_void;
pub(super) type RawSlist = *mut c_void;
/// `curl_socket_t` on Linux.
pub(super) type Socket = c_int;

/// `curl_write_callback` and `curl_read_callback` (one prototype).
pub(super) type DataCb = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
/// `curl_socket_callback`.
pub(super) type SocketCb =
    unsafe extern "C" fn(RawEasy, Socket, c_int, *mut c_void, *mut c_void) -> c_int;
/// `curl_multi_timer_callback`.
pub(super) type TimerCb = unsafe extern "C" fn(RawMulti, c_long, *mut c_void) -> c_int;
pub(super) type WsSend =
    unsafe extern "C" fn(RawEasy, *const c_void, usize, *mut usize, i64, c_uint) -> CurlCode;
pub(super) type WsRecv =
    unsafe extern "C" fn(RawEasy, *mut c_void, usize, *mut usize, *mut *const WsFrame) -> CurlCode;

/// `struct curl_ws_frame`.
#[repr(C)]
#[derive(Debug)]
pub(super) struct WsFrame {
    pub(super) age: c_int,
    pub(super) flags: c_int,
    pub(super) offset: i64,
    pub(super) bytesleft: i64,
    pub(super) len: usize,
}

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

/// `curl_version_info_data` through its last age-0 field (`protocols`); later fields depend
/// on `age` and are not read.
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

/// libcurl's exports (`dlopen2_name` = C symbol), resolved together at load. The
/// variadics (`curl_*_setopt`, `curl_easy_getinfo`) have no generated method: the typed
/// calls on [`Api`] wrap them, since a C variadic must be called as one.
#[derive(WrapperApi)]
pub(super) struct Syms {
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
    #[dlopen2_name = "curl_slist_append"]
    slist_append: unsafe extern "C" fn(list: RawSlist, s: *const c_char) -> RawSlist,
    #[dlopen2_name = "curl_slist_free_all"]
    slist_free_all: unsafe extern "C" fn(list: RawSlist),
    #[dlopen2_name = "curl_multi_init"]
    multi_init: unsafe extern "C" fn() -> RawMulti,
    #[dlopen2_name = "curl_multi_cleanup"]
    multi_cleanup: unsafe extern "C" fn(multi: RawMulti) -> c_int,
    #[dlopen2_name = "curl_multi_add_handle"]
    multi_add_handle: unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    #[dlopen2_name = "curl_multi_remove_handle"]
    multi_remove_handle: unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    #[dlopen2_name = "curl_multi_socket_action"]
    multi_socket_action: unsafe extern "C" fn(
        multi: RawMulti,
        socket: Socket,
        events: c_int,
        running: *mut c_int,
    ) -> c_int,
    #[dlopen2_name = "curl_multi_info_read"]
    multi_info_read: unsafe extern "C" fn(multi: RawMulti, left: *mut c_int) -> *mut CurlMsg,
    #[dlopen2_name = "curl_multi_setopt"]
    multi_setopt: unsafe extern "C" fn(multi: RawMulti, opt: c_int, ...) -> c_int,
    #[dlopen2_name = "curl_share_init"]
    share_init: unsafe extern "C" fn() -> RawShare,
    #[dlopen2_name = "curl_share_cleanup"]
    share_cleanup: unsafe extern "C" fn(share: RawShare) -> c_int,
    #[dlopen2_name = "curl_share_setopt"]
    share_setopt: unsafe extern "C" fn(share: RawShare, opt: c_int, ...) -> c_int,
    /// `None` (with `ws_recv`) below 7.86, which has no WebSocket.
    #[dlopen2_name = "curl_ws_send"]
    ws_send: Option<WsSend>,
    #[dlopen2_name = "curl_ws_recv"]
    ws_recv: Option<WsRecv>,
}

/// A loaded libcurl that qualifies: its symbols, version and feature bits.
pub(super) struct Api {
    pub(super) version_num: u32,
    pub(super) features: c_int,
    /// Whether `curl_ws_*` work: 7.86 or newer, built with the `ws` protocol (7.86 to 8.10
    /// builds without the experimental option still export stubs that fail).
    ws: bool,
    syms: Container<Syms>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("version_num", &format_args!("{:#08x}", self.version_num))
            .field("features", &self.features)
            .finish_non_exhaustive()
    }
}

impl Deref for Api {
    type Target = Syms;

    fn deref(&self) -> &Syms {
        &self.syms
    }
}

/// The first installed libcurl this backend can serve, loaded once per process.
///
/// # Errors
///
/// `Unsupported` when none is installed or every installed one is refused ([`gate::refusal`]).
pub(super) fn api() -> Result<&'static Api, Error> {
    static API: OnceLock<Result<Api, Error>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(|&e| e)
}

/// A missing library is skipped for the next candidate name, and so is one that opened but
/// does not qualify, so a capable library behind an unusable first name still serves.
fn load() -> Result<Api, Error> {
    let mut refused = None;
    for name in ["libcurl.so.4", "libcurl-gnutls.so.4", "libcurl.so"] {
        // SAFETY: loading runs libcurl's initialisers, which are safe to run; the `Syms`
        // fields are the documented C signatures (curl.h, multi.h, websockets.h).
        match unsafe { Container::<Syms>::load(name) } {
            Ok(syms) => match qualify(syms) {
                Ok(api) => return init(api),
                Err(why) => refused = Some(why),
            },
            Err(dlopen2::Error::OpeningLibraryError(_)) => {}
            // Opened, but a required symbol is missing: older than any floor.
            Err(_) => refused = Some(Error::new(Kind::Unsupported, "libcurl is too old")),
        }
    }
    Err(refused.unwrap_or(Error::new(Kind::Unsupported, "libcurl is not installed")))
}

/// The [`Api`] of an opened library that passes [`gate::refusal`] (not initialised yet).
fn qualify(syms: Container<Syms>) -> Result<Api, Error> {
    // SAFETY: returns a pointer to static data or null.
    let info = unsafe { syms.version_info(0) };
    // SAFETY: a non-null result points at libcurl's static version struct, which has every
    // age-0 field `VersionInfo` declares.
    let info = unsafe { info.as_ref() }
        .ok_or(Error::new(Kind::Unsupported, "libcurl reports no version"))?;
    if let Some(why) = gate::refusal(info.version_num, info.features) {
        return Err(Error::new(Kind::Unsupported, why));
    }
    // SAFETY: `protocols` is a null-terminated list of static strings (age 0).
    let ws = info.version_num >= since::WEBSOCKET
        && unsafe { gate::lists_protocol(info.protocols, b"ws") }
        && syms.ws_send.is_some()
        && syms.ws_recv.is_some();
    Ok(Api {
        version_num: info.version_num,
        features: info.features,
        ws,
        syms,
    })
}

/// `curl_global_init` for the chosen library.
fn init(api: Api) -> Result<Api, Error> {
    /// `CURL_GLOBAL_DEFAULT`: SSL and Win32 (a no-op on Linux).
    const CURL_GLOBAL_DEFAULT: c_long = 3;
    // SAFETY: called once per process (inside `api`'s `OnceLock`), before any other curl
    // call that needs it. Before 7.84 it is not thread-safe against another library in the
    // process initialising libcurl at the same moment: libcurl's own contract for its
    // embedder, and a race this crate cannot cause. Requiring 7.84 would drop Ubuntu 20.04,
    // Debian 11 and RHEL 9 for it.
    let rc = unsafe { api.global_init(CURL_GLOBAL_DEFAULT) };
    if rc == 0 {
        Ok(api)
    } else {
        Err(Error::new(Kind::Io, "curl_global_init").with_code(crate::Code::Curl(rc)))
    }
}

impl Api {
    /// The WebSocket calls, when this libcurl has them.
    pub(super) fn ws(&self) -> Option<(WsSend, WsRecv)> {
        self.ws.then_some((self.syms.ws_send?, self.syms.ws_recv?))
    }

    /// `curl_easy_setopt` with a `CURLOPTTYPE_LONG` option.
    ///
    /// # Safety
    ///
    /// `easy` is a live handle and `opt` takes a `long`.
    pub(super) unsafe fn easy_long(&self, easy: RawEasy, opt: c_int, v: c_long) -> CurlCode {
        // SAFETY: the caller's contract; the variadic argument is a `long`.
        unsafe { (self.syms.easy_setopt)(easy, opt, v) }
    }

    /// `curl_easy_setopt` with a `CURLOPTTYPE_OFF_T` option.
    ///
    /// # Safety
    ///
    /// `easy` is a live handle and `opt` takes a `curl_off_t`.
    pub(super) unsafe fn easy_off(&self, easy: RawEasy, opt: c_int, v: i64) -> CurlCode {
        // SAFETY: the caller's contract; the variadic argument is a `curl_off_t`.
        unsafe { (self.syms.easy_setopt)(easy, opt, v) }
    }

    /// `curl_easy_setopt` with a string or object-pointer option.
    ///
    /// # Safety
    ///
    /// `easy` is a live handle, `opt` takes a pointer, and what `v` points at lives as long
    /// as curl may use it (strings are copied; objects are not).
    pub(super) unsafe fn easy_ptr(&self, easy: RawEasy, opt: c_int, v: *const c_void) -> CurlCode {
        // SAFETY: the caller's contract.
        unsafe { (self.syms.easy_setopt)(easy, opt, v) }
    }

    /// `curl_easy_setopt` with a data callback option (`WRITEFUNCTION`, `READFUNCTION`).
    ///
    /// # Safety
    ///
    /// `easy` is a live handle and `opt` takes a `curl_write_callback`-shaped function.
    pub(super) unsafe fn easy_cb(&self, easy: RawEasy, opt: c_int, cb: DataCb) -> CurlCode {
        // SAFETY: the caller's contract; the variadic argument is passed as that function
        // pointer type.
        unsafe { (self.syms.easy_setopt)(easy, opt, cb) }
    }

    /// `curl_easy_getinfo` of a `long`.
    ///
    /// # Safety
    ///
    /// `easy` is a live handle and `info` yields a `long`.
    pub(super) unsafe fn info_long(&self, easy: RawEasy, info: c_int) -> Option<c_long> {
        let mut v: c_long = 0;
        // SAFETY: the caller's contract; one `long` is written.
        let rc = unsafe { (self.syms.easy_getinfo)(easy, info, &raw mut v) };
        (rc == 0).then_some(v)
    }

    /// `curl_easy_getinfo` of a `curl_socket_t`.
    ///
    /// # Safety
    ///
    /// `easy` is a live handle.
    pub(super) unsafe fn info_socket(&self, easy: RawEasy, info: c_int) -> Option<Socket> {
        let mut v: Socket = -1;
        // SAFETY: the caller's contract; one `curl_socket_t` is written.
        let rc = unsafe { (self.syms.easy_getinfo)(easy, info, &raw mut v) };
        (rc == 0 && v >= 0).then_some(v)
    }

    /// `curl_easy_getinfo` of a pointer (`CURLINFO_PRIVATE`).
    ///
    /// # Safety
    ///
    /// `easy` is a live handle and `info` yields a `void *`.
    pub(super) unsafe fn info_ptr(&self, easy: RawEasy, info: c_int) -> *mut c_void {
        let mut v: *mut c_void = std::ptr::null_mut();
        // SAFETY: the caller's contract; one pointer is written.
        let _ = unsafe { (self.syms.easy_getinfo)(easy, info, &raw mut v) };
        v
    }

    /// `curl_multi_setopt` with a pointer or callback option.
    ///
    /// # Safety
    ///
    /// `multi` is a live handle, `opt` takes a `void *`, and `v` lives as long as the multi.
    pub(super) unsafe fn multi_ptr(&self, multi: RawMulti, opt: c_int, v: *const c_void) -> c_int {
        // SAFETY: the caller's contract.
        unsafe { (self.syms.multi_setopt)(multi, opt, v) }
    }

    /// `CURLMOPT_SOCKETFUNCTION`.
    ///
    /// # Safety
    ///
    /// `multi` is a live handle.
    pub(super) unsafe fn multi_socket_cb(&self, multi: RawMulti, cb: SocketCb) -> c_int {
        /// `CURLMOPT_SOCKETFUNCTION`.
        const SOCKETFUNCTION: c_int = 20001;
        // SAFETY: the caller's contract; the option reads a `curl_socket_callback`.
        unsafe { (self.syms.multi_setopt)(multi, SOCKETFUNCTION, cb) }
    }

    /// `CURLMOPT_TIMERFUNCTION`.
    ///
    /// # Safety
    ///
    /// `multi` is a live handle.
    pub(super) unsafe fn multi_timer_cb(&self, multi: RawMulti, cb: TimerCb) -> c_int {
        /// `CURLMOPT_TIMERFUNCTION`.
        const TIMERFUNCTION: c_int = 20004;
        // SAFETY: the caller's contract; the option reads a `curl_multi_timer_callback`.
        unsafe { (self.syms.multi_setopt)(multi, TIMERFUNCTION, cb) }
    }

    /// `curl_share_setopt(CURLSHOPT_SHARE, data)`.
    ///
    /// # Safety
    ///
    /// `share` is a live handle.
    pub(super) unsafe fn share_data(&self, share: RawShare, data: c_int) -> c_int {
        /// `CURLSHOPT_SHARE`.
        const SHARE: c_int = 1;
        // SAFETY: the caller's contract; the option reads one `int` (`curl_lock_data`).
        unsafe { (self.syms.share_setopt)(share, SHARE, data) }
    }
}
