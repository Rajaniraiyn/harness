//! The libcurl symbol table: resolved once with `dlopen2`, never unloaded, so every pointer
//! into it is valid for the life of the process (`&'static Api`).

use std::{
    ffi::{c_char, c_int, c_long, c_uint, c_void},
    ops::Deref,
    sync::OnceLock,
};

#[cfg(target_os = "android")]
use super::dl::{Error as DlError, Library};
#[cfg(not(target_os = "android"))]
use dlopen2::{Error as DlError, raw::Library};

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
pub(super) struct VersionInfo {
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

/// Declares [`Syms`]: one function pointer per libcurl export, resolved together at load.
macro_rules! symbols {
    ($($field:ident = $name:literal: $ty:ty,)*) => {
        /// libcurl's exports. The variadics (`curl_*_setopt`, `curl_easy_getinfo`) are
        /// wrapped by the typed calls on [`Api`]: a C variadic must be called as one.
        pub(super) struct Syms {
            $(pub(super) $field: $ty,)*
            /// `None` (with `ws_recv`) below 7.86, which has no WebSocket.
            ws_send: Option<WsSend>,
            ws_recv: Option<WsRecv>,
        }

        impl Syms {
            /// # Safety
            ///
            /// The declared types are the documented C signatures (curl.h, multi.h,
            /// websockets.h).
            unsafe fn load(lib: &Library) -> Result<Self, DlError> {
                Ok(Self {
                    // SAFETY: the caller's contract.
                    $($field: unsafe { lib.symbol($name) }?,)*
                    // SAFETY: as above.
                    ws_send: unsafe { lib.symbol("curl_ws_send") }.ok(),
                    // SAFETY: as above.
                    ws_recv: unsafe { lib.symbol("curl_ws_recv") }.ok(),
                })
            }
        }
    };
}

symbols! {
    global_init = "curl_global_init": unsafe extern "C" fn(flags: c_long) -> CurlCode,
    version_info = "curl_version_info": unsafe extern "C" fn(age: c_int) -> *const VersionInfo,
    easy_init = "curl_easy_init": unsafe extern "C" fn() -> RawEasy,
    easy_cleanup = "curl_easy_cleanup": unsafe extern "C" fn(easy: RawEasy),
    easy_pause = "curl_easy_pause": unsafe extern "C" fn(easy: RawEasy, bitmask: c_int) -> CurlCode,
    easy_setopt = "curl_easy_setopt": unsafe extern "C" fn(easy: RawEasy, opt: c_int, ...) -> CurlCode,
    easy_getinfo = "curl_easy_getinfo": unsafe extern "C" fn(easy: RawEasy, info: c_int, ...) -> CurlCode,
    slist_append = "curl_slist_append": unsafe extern "C" fn(list: RawSlist, s: *const c_char) -> RawSlist,
    slist_free_all = "curl_slist_free_all": unsafe extern "C" fn(list: RawSlist),
    multi_init = "curl_multi_init": unsafe extern "C" fn() -> RawMulti,
    multi_cleanup = "curl_multi_cleanup": unsafe extern "C" fn(multi: RawMulti) -> c_int,
    multi_add_handle = "curl_multi_add_handle": unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    multi_remove_handle = "curl_multi_remove_handle": unsafe extern "C" fn(multi: RawMulti, easy: RawEasy) -> c_int,
    multi_socket_action = "curl_multi_socket_action": unsafe extern "C" fn(multi: RawMulti, socket: Socket, events: c_int, running: *mut c_int) -> c_int,
    multi_info_read = "curl_multi_info_read": unsafe extern "C" fn(multi: RawMulti, left: *mut c_int) -> *mut CurlMsg,
    multi_setopt = "curl_multi_setopt": unsafe extern "C" fn(multi: RawMulti, opt: c_int, ...) -> c_int,
    share_init = "curl_share_init": unsafe extern "C" fn() -> RawShare,
    share_cleanup = "curl_share_cleanup": unsafe extern "C" fn(share: RawShare) -> c_int,
    share_setopt = "curl_share_setopt": unsafe extern "C" fn(share: RawShare, opt: c_int, ...) -> c_int,
}

/// A loaded libcurl that qualifies: its symbols, version and feature bits.
pub(super) struct Api {
    pub(super) version_num: u32,
    pub(super) features: c_int,
    /// Whether `curl_ws_*` work: 7.86 or newer, built with the `ws` protocol (7.86 to 8.10
    /// builds without the experimental option still export stubs that fail).
    ws: bool,
    syms: Syms,
    /// Keeps the library mapped: the symbols in `syms` point into it.
    _lib: Library,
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
        let Ok(lib) = Library::open(name) else {
            continue; // not installed under this name
        };
        // SAFETY: the `Syms` fields are the documented C signatures.
        match unsafe { Syms::load(&lib) } {
            Ok(syms) => match qualify((syms, lib)) {
                Ok(api) => return init(api),
                Err(why) => refused = Some(why),
            },
            // Opened, but a required symbol is missing: older than any floor.
            Err(_) => refused = Some(Error::new(Kind::Unsupported, "libcurl is too old")),
        }
    }
    Err(refused.unwrap_or(Error::new(Kind::Unsupported, "libcurl is not installed")))
}

/// The [`Api`] of an opened library that passes [`gate::refusal`] (not initialised yet).
fn qualify((syms, lib): (Syms, Library)) -> Result<Api, Error> {
    // SAFETY: returns a pointer to static data or null.
    let info = unsafe { (syms.version_info)(0) };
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
        _lib: lib,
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
    let rc = unsafe { (api.global_init)(CURL_GLOBAL_DEFAULT) };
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
