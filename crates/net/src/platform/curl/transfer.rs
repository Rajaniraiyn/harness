//! One HTTP hop on a curl easy handle: its setup, the write / header /
//! prereq callbacks, and the outcome once curl is done with it.

use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;

use crate::http::HeaderMap;
use bytes::Bytes;

use super::ffi::{
    self, Api, CURL_PREREQFUNC_OK, CURL_WRITEFUNC_PAUSE, CURLE_OK, CURLINFO_OS_ERRNO,
    CURLINFO_RESPONSE_CODE, CURLOPT_ACCEPT_ENCODING, CURLOPT_BUFFERSIZE, CURLOPT_CUSTOMREQUEST,
    CURLOPT_ERRORBUFFER, CURLOPT_FORBID_REUSE, CURLOPT_HEADERDATA, CURLOPT_HEADERFUNCTION,
    CURLOPT_HTTP_VERSION, CURLOPT_HTTPHEADER, CURLOPT_NOBODY, CURLOPT_PIPEWAIT, CURLOPT_POST,
    CURLOPT_POSTFIELDS, CURLOPT_POSTFIELDSIZE_LARGE, CURLOPT_PREREQDATA, CURLOPT_PRIVATE,
    CURLOPT_SSL_OPTIONS, CURLOPT_SUPPRESS_CONNECT_HEADERS, CURLOPT_TCP_KEEPALIVE,
    CURLOPT_TCP_KEEPIDLE, CURLOPT_TCP_KEEPINTVL, CURLOPT_WRITEDATA, CURLOPT_WRITEFUNCTION,
    CURLSSLOPT_EARLYDATA, CurlCode, Easy, ErrBuf, SList, cstring, map_code,
};
use super::gate::{self, CURL_HTTP_VERSION_2TLS, CURL_HTTP_VERSION_3, since};
use crate::error::{NetError, TimeoutPhase};
use crate::exchange::{ChunkSender, Head, HeadInfo, Pushed};
use crate::options::ClientOptions;
use crate::policy;
use crate::transport::Prepared;
use crate::util::{append_header_line, has_token, parse_status_line};

/// First TCP keepalive probe / probe interval (seconds).
const KEEPALIVE_IDLE_SECS: std::ffi::c_long = 120;
/// `CURLOPT_BUFFERSIZE` from curl 8.7 (shared receive buffer): 4× fewer
/// `recv` + `write_cb` rounds on large bodies.
const READ_SIZE: std::ffi::c_long = 64 * 1024;
/// Bodies above this make old curl send `Expect: 100-continue` and wait.
const EXPECT_THRESHOLD: usize = 1024;
/// Most bytes one hop's head may take (all its blocks). curl < 8.3 has no
/// bound of its own (CVE-2023-38039).
pub(super) const MAX_HEAD_BYTES: usize = 256 * 1024;
/// Most body bytes read off a redirect to keep its connection.
const MAX_REDIRECT_BODY: usize = 64 * 1024;

/// Flow control as seen by `write_cb` (reactor thread only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Intake {
    /// Push what curl delivers.
    Open,
    /// The last push filled the window: refuse the next delivery until a
    /// `Cmd::Flow` sees the consumer resumed.
    Full,
    /// `write_cb` returned `CURL_WRITEFUNC_PAUSE`: `Cmd::Flow` unpauses.
    Paused,
}

/// Whether an easy handle joins the client's cookie jar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Jar {
    Join,
    Skip,
}

impl Jar {
    pub(super) fn of(req: &Prepared) -> Self {
        if req.use_cookies {
            Self::Join
        } else {
            Self::Skip
        }
    }
}

pub(super) struct Transfer {
    /// First field: dropped (`curl_easy_cleanup`) before the buffers it points at.
    pub(super) easy: Easy,
    pub(super) id: usize,
    req_headers: SList,
    /// This hop's request; `CURLOPT_POSTFIELDS` points into its body.
    req: Prepared,
    /// Redirects followed before this hop.
    hops: u32,
    /// The redirect this hop's response decided: its body is read off and
    /// the next hop starts once curl is done.
    next: Option<policy::Hop>,
    pub(super) tx: ChunkSender,
    head_pending: bool,
    /// Head bytes so far (all blocks), then a redirect's read-off body.
    head_bytes: usize,
    resp_headers: HeaderMap,
    status: Option<u16>,
    decompress: bool,
    pub(super) intake: Intake,
    /// The hop's connection is up (`prereq_cb`); `None` without PREREQ.
    connected: Option<bool>,
    pub(super) jar: Jar,
    errbuf: ErrBuf,
}

/// A redirect's next request, for the same consumer.
pub(super) struct NextHop {
    pub(super) req: Prepared,
    pub(super) hops: u32,
    pub(super) tx: ChunkSender,
}

impl Transfer {
    fn finalize_head(&mut self) {
        if !std::mem::take(&mut self.head_pending) {
            return;
        }
        let code = self.status.unwrap_or_else(|| {
            u16::try_from(self.easy.info_long(CURLINFO_RESPONSE_CODE)).unwrap_or(0)
        });
        let headers = std::mem::take(&mut self.resp_headers);
        let info = HeadInfo {
            url: (self.hops > 0).then(|| self.req.url.clone()),
            decoded: self.decompress && gate::curl_decodes(self.easy.api.features, &headers),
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
    /// next hop of a redirect.
    pub(super) fn finish(mut self, result: CurlCode) -> Option<NextHop> {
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
            drop(easy);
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

/// Heap transfer whose address curl holds (WRITEDATA / HEADERDATA).
pub(super) struct TransferBox(NonNull<Transfer>);

// SAFETY: the transfer is touched by one thread at a time (creator, then
// the reactor).
unsafe impl Send for TransferBox {}

impl TransferBox {
    fn new(t: Transfer) -> Self {
        Self(NonNull::from(Box::leak(Box::new(t))))
    }

    /// # Safety
    /// No other reference to the transfer is live (not inside a curl
    /// callback for its easy handle).
    pub(super) unsafe fn get(&mut self) -> &mut Transfer {
        // SAFETY: unique owner; the caller excludes callback aliasing.
        unsafe { self.0.as_mut() }
    }

    /// The transfer, once its easy is off the multi.
    pub(super) fn into_inner(self) -> Transfer {
        let raw = self.0;
        std::mem::forget(self);
        // SAFETY: from `Box::leak` in `new`; ownership moves out once.
        *unsafe { Box::from_raw(raw.as_ptr()) }
    }
}

impl Drop for TransferBox {
    fn drop(&mut self) {
        // SAFETY: from `Box::leak` in `new`; curl no longer references it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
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
    let data = if total == 0 {
        &[][..]
    } else {
        // SAFETY: curl passes `total` readable bytes.
        unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) }
    };
    // A panic must not unwind into curl: 0 aborts the transfer instead.
    crate::rtx::os_callback(|| write(t, data, total)).unwrap_or(0)
}

fn write(t: &mut Transfer, data: &[u8], total: usize) -> usize {
    if t.next.is_some() {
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
        Pushed::Paused => {
            t.intake = Intake::Full;
            total
        }
        Pushed::Closed => 0,
        _ => total,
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
    if !t.head_pending || t.next.is_some() || total == 0 {
        return total; // trailers, a redirect decided, or nothing
    }
    // SAFETY: curl passes `total` readable bytes.
    let line = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) };
    let ok = crate::rtx::os_callback(|| header(t, line).map_err(|e| t.tx.fail(e)).is_ok());
    if ok == Some(true) { total } else { 0 }
}

/// One head line: a status line, a field, or the blank line ending a
/// block, where a final block is delivered or decides a redirect.
fn header(t: &mut Transfer, line: &[u8]) -> Result<(), NetError> {
    t.head_bytes = t.head_bytes.saturating_add(line.len());
    if t.head_bytes > MAX_HEAD_BYTES {
        return Err(NetError::Protocol(format!(
            "response head over {MAX_HEAD_BYTES} bytes"
        )));
    }
    if line == b"\r\n" || line == b"\n" {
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

/// One hop of an HTTP exchange (`hops` = redirects followed before it),
/// ready for the multi.
pub(super) fn transfer(
    api: &'static Api,
    options: &ClientOptions,
    id: usize,
    req: Prepared,
    hops: u32,
    tx: ChunkSender,
) -> Result<TransferBox, NetError> {
    let mut req_headers = SList::from_headers(api, &req.headers)?;
    let body_len = req.body.as_ref().map_or(0, Bytes::len);
    if body_len > EXPECT_THRESHOLD && !req.headers.contains_key(crate::http::header::EXPECT) {
        // The body is in memory and no other OS stack sends `Expect`.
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
    // SAFETY: fresh, on no multi: no callback can alias.
    let t = unsafe { tb.get() };
    let e = &t.easy;
    let req = &t.req;
    e.set_url(req.url.as_str())?;
    // SAFETY: the id travels as an opaque pointer value, never dereferenced.
    unsafe { e.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
    // SAFETY: a writable `CURL_ERROR_SIZE` block owned by the transfer,
    // freed after the easy.
    unsafe { e.ptr(CURLOPT_ERRORBUFFER, t.errbuf.as_mut_ptr().cast()) }?;
    e.data_callback(CURLOPT_WRITEFUNCTION, write_cb)?;
    e.data_callback(CURLOPT_HEADERFUNCTION, header_cb)?;
    // SAFETY: the box outlives the easy (the easy is its first field).
    unsafe { e.ptr(CURLOPT_WRITEDATA, raw.cast()) }?;
    // SAFETY: as above.
    unsafe { e.ptr(CURLOPT_HEADERDATA, raw.cast()) }?;
    if t.connected.is_some() {
        e.prereq_callback(prereq_cb)?;
        // SAFETY: as above.
        unsafe { e.ptr(CURLOPT_PREREQDATA, raw.cast()) }?;
    }
    if !t.req_headers.raw.is_null() {
        // SAFETY: the slist is owned by the transfer, freed after the easy.
        unsafe { e.ptr(CURLOPT_HTTPHEADER, t.req_headers.raw) }?;
    }
    match req.method.as_str() {
        "GET" => {}
        "HEAD" => e.long(CURLOPT_NOBODY, 1)?,
        "POST" => e.long(CURLOPT_POST, 1)?,
        m => e.str(CURLOPT_CUSTOMREQUEST, &cstring(m, "method")?)?,
    }
    if let Some(body) = &req.body {
        // SAFETY: the body bytes are owned by the transfer (curl does not copy).
        unsafe { e.ptr(CURLOPT_POSTFIELDS, body.as_ptr().cast()) }?;
        e.off(CURLOPT_POSTFIELDSIZE_LARGE, body.len() as i64)?;
    } else if gate::sends_empty_body(&req.method) {
        // `Content-Length: 0` (a POST without POSTFIELDS would read stdin).
        // SAFETY: a static empty string.
        unsafe { e.ptr(CURLOPT_POSTFIELDS, c"".as_ptr().cast()) }?;
        e.off(CURLOPT_POSTFIELDSIZE_LARGE, 0)?;
    }
    if t.decompress {
        e.str(CURLOPT_ACCEPT_ENCODING, c"")?; // every coding curl supports
    }
    let h3_for = req.h3.then_some(&req.url);
    let version = gate::http_version(options.http_version, h3_for, api.version_num, api.features);
    e.long(CURLOPT_HTTP_VERSION, version)?;
    if matches!(version, CURL_HTTP_VERSION_2TLS | CURL_HTTP_VERSION_3) {
        e.long(CURLOPT_PIPEWAIT, 1)?; // prefer multiplexing over new connections
    }
    if api.version_num >= since::SHARED_RECV_BUFFER {
        e.long(CURLOPT_BUFFERSIZE, READ_SIZE)?;
    }
    if gate::early_data(api.version_num, &req.method, &req.url) {
        e.long(CURLOPT_SSL_OPTIONS, CURLSSLOPT_EARLYDATA)?;
    }
    e.long(CURLOPT_SUPPRESS_CONNECT_HEADERS, 1)?;
    e.long(CURLOPT_TCP_KEEPALIVE, 1)?;
    e.long(CURLOPT_TCP_KEEPIDLE, KEEPALIVE_IDLE_SECS)?;
    e.long(CURLOPT_TCP_KEEPINTVL, KEEPALIVE_IDLE_SECS)?;
    if has_token(&req.headers, &crate::http::header::CONNECTION, b"close") {
        e.long(CURLOPT_FORBID_REUSE, 1)?;
    }
    ffi::http_timeouts(e, req.timeouts)?;
    common(options, e, req)?;
    Ok(tb)
}

/// Options shared by HTTP transfers and WebSocket upgrades.
pub(super) fn common(options: &ClientOptions, e: &Easy, req: &Prepared) -> Result<(), NetError> {
    if options.accept_invalid_certs {
        e.long(ffi::CURLOPT_SSL_VERIFYPEER, 0)?;
        e.long(ffi::CURLOPT_SSL_VERIFYHOST, 0)?;
    }
    e.set_proxy(&options.proxy, &req.url)?;
    if req.use_cookies {
        // Empty COOKIEFILE enables the in-memory cookie engine.
        e.str_if_built(ffi::CURLOPT_COOKIEFILE, c"")?;
    }
    Ok(())
}
