//! One HTTP request as a libcurl easy handle: the handle and its option calls, the
//! callbacks curl runs inside `curl_multi_socket_action`, and the exchange they feed.
//!
//! A [`Transfer`] is built on the caller's thread (curl easy handles are independent until
//! they join a multi), then runs only under the engine's dispatch (`multi.rs`). Its curl
//! callbacks borrow it through the raw pointer curl holds: nothing else touches it while
//! a curl call runs.
//!
//! A body that is in memory is handed to curl as `POSTFIELDS`, so curl can rewind it for its
//! own retry of a request lost on a reused connection (`transport::resend` has the rule).
//! Backend limit: a reused connection that closes inside the first status line is retried
//! too (measured on the Linux VM: the origin read the POST twice); libcurl reports no partial
//! status line to tell it from a connection closed before any byte.

use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_long, c_void},
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    ptr::NonNull,
    sync::{Arc, Weak},
    task::{Context, Poll, Wake, Waker},
};

use bytes::Bytes;
use futures_core::Stream;

use super::{
    Reached, Route, Settings,
    gate::{self, since},
    multi::{Cmd, Engine, Hub},
    sym::{Api, DataCb, RawEasy, RawShare, RawSlist, Socket},
};
use crate::{
    Body, Error, Headers, Kind, Method, Request, Status, Url, Version,
    exchange::{BodySender, Event, Head, Pushed, Sender},
};

pub(super) const CURLOPT_WRITEDATA: c_int = 10001;
pub(super) const CURLOPT_URL: c_int = 10002;
const CURLOPT_PROXY: c_int = 10004;
const CURLOPT_READDATA: c_int = 10009;
const CURLOPT_POSTFIELDS: c_int = 10015;
const CURLOPT_USERAGENT: c_int = 10018;
pub(super) const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_CUSTOMREQUEST: c_int = 10036;
const CURLOPT_SHARE: c_int = 10100;
const CURLOPT_ACCEPT_ENCODING: c_int = 10102;
pub(super) const CURLOPT_PRIVATE: c_int = 10103;
const CURLOPT_NOPROXY: c_int = 10177;
pub(super) const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_READFUNCTION: c_int = 20012;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_POSTFIELDSIZE_LARGE: c_int = 30120;
const CURLOPT_NOBODY: c_int = 44;
const CURLOPT_POST: c_int = 47;
#[cfg(any(test, net_test_tls))]
const CURLOPT_SSL_VERIFYPEER: c_int = 64;
#[cfg(any(test, net_test_tls))]
const CURLOPT_SSL_VERIFYHOST: c_int = 81;
const CURLOPT_HTTP_VERSION: c_int = 84;
const CURLOPT_BUFFERSIZE: c_int = 98;
const CURLOPT_NOSIGNAL: c_int = 99;
pub(super) const CURLOPT_CONNECT_ONLY: c_int = 141;
const CURLOPT_SSL_OPTIONS: c_int = 216;
const CURLOPT_TCP_KEEPALIVE: c_int = 213;
const CURLOPT_TCP_KEEPIDLE: c_int = 214;
const CURLOPT_TCP_KEEPINTVL: c_int = 215;
const CURLOPT_PIPEWAIT: c_int = 237;
const CURLOPT_SUPPRESS_CONNECT_HEADERS: c_int = 265;

pub(super) const CURLINFO_PRIVATE: c_int = 0x10_0000 + 21;
pub(super) const CURLINFO_RESPONSE_CODE: c_int = 0x20_0000 + 2;
const CURLINFO_HTTP_VERSION: c_int = 0x20_0000 + 46;
const CURLINFO_ACTIVESOCKET: c_int = 0x50_0000 + 44;

const CURLSSLOPT_EARLYDATA: c_long = 1 << 6;
const CURL_WRITEFUNC_PAUSE: usize = 0x1000_0001;
const CURL_READFUNC_ABORT: usize = 0x1000_0000;
const CURL_READFUNC_PAUSE: usize = 0x1000_0001;
const CURLPAUSE_RECV: c_int = 1;
const CURLPAUSE_SEND: c_int = 1 << 2;

/// `CURLOPT_BUFFERSIZE` (curl's default is 16 KiB): fewer `recv` and write callback rounds on
/// large bodies. Only from curl 8.7, where transfers borrow the multi's single receive
/// buffer instead of each allocating their own.
const READ_SIZE: c_long = 64 * 1024;
/// Seconds of silence before TCP keepalive probes start, and between probes: dead peers are
/// found on every OS without waking the radio each minute (curl's default is 60).
const KEEPALIVE_SECS: c_long = 120;
/// Most bytes one response head may take (all its blocks): Chromium's bound. curl before 8.3
/// has none of its own (CVE-2023-38039); 8.3 allows 300 KB.
const MAX_HEAD_BYTES: usize = 256 * 1024;
/// Request body bytes held for curl: the body is polled while fewer are queued, so a slow
/// server stalls the producer instead of growing the queue.
const UPLOAD_CREDIT: usize = 64 * 1024;
/// Below this many queued bytes curl's reads ask for a refill.
const UPLOAD_REFILL: usize = UPLOAD_CREDIT / 4;

/// An owned easy handle. One thread uses it at a time: its creator, then the dispatcher.
#[derive(Debug)]
pub(super) struct Easy {
    api: &'static Api,
    raw: NonNull<c_void>,
}

// SAFETY: a curl easy handle may move between threads as long as it is not used
// concurrently, which ownership guarantees.
unsafe impl Send for Easy {}

impl Easy {
    pub(super) fn new(api: &'static Api) -> Result<Self, Error> {
        // SAFETY: a plain constructor; null means out of memory.
        let raw = unsafe { (api.easy_init)() };
        let raw = NonNull::new(raw).ok_or(Error::new(Kind::Io, "curl_easy_init"))?;
        let easy = Self { api, raw };
        // Without it, a name lookup timeout would signal the process.
        easy.long(CURLOPT_NOSIGNAL, 1)?;
        Ok(easy)
    }

    pub(super) fn raw(&self) -> RawEasy {
        self.raw.as_ptr()
    }

    pub(super) fn long(&self, opt: c_int, v: c_long) -> Result<(), Error> {
        // SAFETY: a live handle; `opt` is a `CURLOPTTYPE_LONG` option.
        check(unsafe { self.api.easy_long(self.raw(), opt, v) })
    }

    fn off(&self, opt: c_int, v: i64) -> Result<(), Error> {
        // SAFETY: a live handle; `opt` is a `CURLOPTTYPE_OFF_T` option.
        check(unsafe { self.api.easy_off(self.raw(), opt, v) })
    }

    /// A string option; curl copies the string.
    pub(super) fn text(&self, opt: c_int, v: &CStr) -> Result<(), Error> {
        // SAFETY: a live handle; `opt` is a `CURLOPTTYPE_STRINGPOINT` option.
        check(unsafe { self.api.easy_ptr(self.raw(), opt, v.as_ptr().cast()) })
    }

    /// A string option a build may lack (`CURLE_NOT_BUILT_IN`, `CURLE_UNKNOWN_OPTION`): then
    /// it stays unset, which is right where the option only switches off a missing feature.
    fn text_if_built(&self, opt: c_int, v: &CStr) -> Result<(), Error> {
        // SAFETY: as for `text`.
        match unsafe { self.api.easy_ptr(self.raw(), opt, v.as_ptr().cast()) } {
            code if gate::not_in_build(code) => Ok(()),
            code => check(code),
        }
    }

    /// An object pointer option; curl keeps the pointer.
    ///
    /// # Safety
    ///
    /// `v` stays valid for as long as curl may use it (until the handle is cleaned up).
    pub(super) unsafe fn ptr(&self, opt: c_int, v: *const c_void) -> Result<(), Error> {
        // SAFETY: the caller's contract; a live handle.
        check(unsafe { self.api.easy_ptr(self.raw(), opt, v) })
    }

    pub(super) fn callback(&self, opt: c_int, cb: DataCb) -> Result<(), Error> {
        // SAFETY: a live handle; `opt` takes a `curl_write_callback`-shaped function.
        check(unsafe { self.api.easy_cb(self.raw(), opt, cb) })
    }

    /// Joins the engine's share (TLS sessions). Dispatcher only: the share has no lock
    /// callbacks, so it must never be touched by two threads at once.
    pub(super) fn attach(&self, share: RawShare) {
        if !share.is_null() {
            // SAFETY: the share outlives every easy (cleaned up after them). A failure only
            // means no sharing.
            let _ = unsafe { self.ptr(CURLOPT_SHARE, share) };
        }
    }

    pub(super) fn info_long(&self, info: c_int) -> Option<c_long> {
        // SAFETY: a live handle; `info` yields a `long`.
        unsafe { self.api.info_long(self.raw(), info) }
    }

    /// The socket of the transfer's connection.
    pub(super) fn socket(&self) -> Option<Socket> {
        // SAFETY: a live handle.
        unsafe { self.api.info_socket(self.raw(), CURLINFO_ACTIVESOCKET) }
    }

    fn version(&self) -> Version {
        match self.info_long(CURLINFO_HTTP_VERSION) {
            Some(3) => Version::Http2,
            Some(30) => Version::Http3,
            _ => Version::Http1,
        }
    }

    /// The options every transfer and WebSocket upgrade shares: the user agent, the proxy
    /// route and the test-only TLS bypass.
    pub(super) fn common(&self, settings: &Settings) -> Result<(), Error> {
        self.text(CURLOPT_USERAGENT, &settings.user_agent)?;
        match &settings.proxy {
            Route::Environment => {}
            // An empty proxy is direct (a build without proxy support reads no environment).
            Route::Direct => self.text_if_built(CURLOPT_PROXY, c"")?,
            Route::Via(url) => {
                self.text(CURLOPT_PROXY, url)?;
                // Empty: no `no_proxy` environment either.
                self.text(CURLOPT_NOPROXY, c"")?;
            }
        }
        #[cfg(any(test, net_test_tls))]
        if settings.insecure_tls {
            self.long(CURLOPT_SSL_VERIFYPEER, 0)?;
            self.long(CURLOPT_SSL_VERIFYHOST, 0)?;
        }
        Ok(())
    }
}

impl Drop for Easy {
    fn drop(&mut self) {
        // SAFETY: we own the handle; it left any multi first.
        unsafe { (self.api.easy_cleanup)(self.raw()) };
    }
}

/// A `curl_easy_setopt` result as a result.
fn check(code: c_int) -> Result<(), Error> {
    if code == 0 {
        Ok(())
    } else {
        Err(super::error(code, Reached::Nothing))
    }
}

/// An owned `curl_slist`: the request's header lines.
#[derive(Debug)]
pub(super) struct SList {
    api: &'static Api,
    raw: RawSlist,
}

// SAFETY: a plain heap list, used by one thread at a time.
unsafe impl Send for SList {}

impl SList {
    /// The list of `name: value` lines (`name;` for an empty value, curl's syntax) of
    /// `headers`, then `extra` lines.
    pub(super) fn new(
        api: &'static Api,
        headers: &Headers,
        extra: &[&CStr],
    ) -> Result<Self, Error> {
        let mut list = Self {
            api,
            raw: std::ptr::null_mut(),
        };
        for (name, value) in headers {
            let line = if value.is_empty() {
                format!("{name};")
            } else {
                format!("{name}: {value}")
            };
            let line = CString::new(line).map_err(|_| Error::new(Kind::Invalid, "header"))?;
            list.append(&line)?;
        }
        for line in extra {
            list.append(line)?;
        }
        Ok(list)
    }

    fn append(&mut self, line: &CStr) -> Result<(), Error> {
        // SAFETY: curl copies `line` and returns the new head, or null when out of memory.
        let head = unsafe { (self.api.slist_append)(self.raw, line.as_ptr()) };
        if head.is_null() {
            return Err(Error::new(Kind::Io, "curl_slist_append"));
        }
        self.raw = head;
        Ok(())
    }

    pub(super) fn raw(&self) -> RawSlist {
        self.raw
    }
}

impl Drop for SList {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: the list head we own; its easy handle was cleaned up first.
            unsafe { (self.api.slist_free_all)(self.raw) };
        }
    }
}

/// A heap [`Transfer`] whose address curl holds (`WRITEDATA`, `HEADERDATA`, `READDATA`),
/// freed on drop. A plain `Box` would assert uniqueness that curl's raw pointers break.
pub(super) struct TransferBox(NonNull<Transfer>);

// SAFETY: a `Transfer` is touched by one thread at a time: its creator, then the dispatcher.
unsafe impl Send for TransferBox {}

impl TransferBox {
    fn new(transfer: Transfer) -> Self {
        Self(NonNull::from(Box::leak(Box::new(transfer))))
    }

    /// # Safety
    ///
    /// No curl call that can run this transfer's callbacks is in progress, and no other
    /// reference to it is live.
    pub(super) unsafe fn get(&mut self) -> &mut Transfer {
        // SAFETY: the unique owner; the caller excludes callback aliasing.
        unsafe { self.0.as_mut() }
    }

    /// The transfer itself, once its easy is off the multi (no callback can reach it).
    pub(super) fn into_inner(self) -> Transfer {
        let raw = self.0;
        mem::forget(self);
        // SAFETY: allocated by `Box::leak` in `new`; ownership moves out exactly once.
        *unsafe { Box::from_raw(raw.as_ptr()) }
    }
}

impl Drop for TransferBox {
    fn drop(&mut self) {
        // SAFETY: allocated by `Box::leak` in `new`; curl no longer references it.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

/// Where the response is.
enum Stage {
    /// The head is owed: the exchange's sender and the head parsed so far.
    Head(Sender, Parse),
    /// The head is delivered; the body streams.
    Body(BodySender),
    /// Delivered to its end, failed, or cancelled.
    Over,
}

/// The head as it arrives, one line at a time: blocks of a status line and fields, each
/// ended by an empty line; a `1xx` block is interim and the next one replaces it.
#[derive(Debug, Default)]
struct Parse {
    status: u16,
    headers: Headers,
    /// Bytes of every block so far, the bound of [`MAX_HEAD_BYTES`].
    bytes: usize,
}

/// What one line of the head means.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// Taken.
    More,
    /// The empty line ended a final block: the head is complete.
    End,
}

impl Parse {
    fn line(&mut self, line: &[u8]) -> Result<Line, Error> {
        self.bytes = self.bytes.saturating_add(line.len());
        if self.bytes > MAX_HEAD_BYTES {
            return Err(Error::new(Kind::Protocol, "response head too large"));
        }
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return Ok(if self.status >= 200 {
                Line::End
            } else {
                Line::More
            });
        }
        if let Some(status) = status_line(line) {
            // A new block (after a 1xx): start over.
            self.status = status;
            self.headers = Headers::new();
        } else if let Some(colon) = line.iter().position(|&b| b == b':') {
            let (name, value) = (&line[..colon], &line[colon + 1..]);
            let name = std::str::from_utf8(name.trim_ascii())
                .map_err(|_| Error::new(Kind::Protocol, "response header name"))?;
            let value = String::from_utf8_lossy(value.trim_ascii());
            self.headers
                .append(name, &value)
                .map_err(|_| Error::new(Kind::Protocol, "response header"))?;
        }
        // Anything else (an obsolete folded line) carries nothing to keep.
        Ok(Line::More)
    }
}

/// The code of a status line (`HTTP/1.1 200 OK`, `HTTP/2 200`).
fn status_line(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let code = rest.split(|&b| b == b' ').nth(1)?;
    std::str::from_utf8(code).ok()?.parse().ok()
}

/// The request body, read by curl through `READFUNCTION`. The caller's stream is never polled
/// there: the dispatcher polls it between curl calls ([`pump`](Self::pump)), up to
/// [`UPLOAD_CREDIT`] queued bytes, and the callback only takes what is queued, so a panic in
/// the stream fails the request instead of unwinding through C, and a slow stream cannot
/// hold a curl call.
#[derive(Debug)]
struct Upload {
    body: Body,
    /// Chunks the body yielded and curl has not taken yet.
    queue: VecDeque<Bytes>,
    queued: usize,
    /// Bytes curl has taken so far, and the length the request declared.
    taken: u64,
    declared: Option<u64>,
    /// The body ended: nothing more will be queued.
    done: bool,
    /// A refill was asked for and the pump has not run since.
    refill: bool,
    /// Wakes the transfer when the body has bytes after a pending poll.
    waker: Waker,
}

/// What a read of the request body gives curl.
#[derive(Debug, PartialEq, Eq)]
enum Taken {
    /// This many bytes.
    Bytes(usize),
    /// The body is over.
    End,
    /// Nothing queued yet: curl pauses until the dispatcher has polled the body.
    Wait,
}

impl Upload {
    fn new(body: Body, waker: Waker) -> Self {
        Self {
            declared: body.len(),
            body,
            queue: VecDeque::new(),
            queued: 0,
            taken: 0,
            done: false,
            refill: false,
            waker,
        }
    }

    /// Polls the body while there is credit. The error ends the request: the body's own, or
    /// a panic in it (the body is not polled again).
    fn pump(&mut self) -> Result<(), Error> {
        self.refill = false;
        let mut cx = Context::from_waker(&self.waker);
        while !self.done && self.queued < UPLOAD_CREDIT {
            let polled = catch_unwind(AssertUnwindSafe(|| {
                Pin::new(&mut self.body).poll_next(&mut cx)
            }))
            .map_err(|_| Error::new(Kind::Io, "request body panicked"))?;
            match polled {
                Poll::Ready(Some(Ok(chunk))) => {
                    self.queued += chunk.len();
                    self.queue.push_back(chunk);
                }
                Poll::Ready(Some(Err(error))) => return Err(error),
                Poll::Ready(None) => self.done = true,
                Poll::Pending => break,
            }
        }
        Ok(())
    }

    /// Moves queued bytes into `out`. Below the refill mark it wakes the dispatcher to poll
    /// the body again.
    fn take(&mut self, out: &mut [u8]) -> Taken {
        let mut n = 0;
        while n < out.len()
            && let Some(front) = self.queue.front_mut()
        {
            let k = front.len().min(out.len() - n);
            out[n..n + k].copy_from_slice(&front.split_to(k));
            n += k;
            if front.is_empty() {
                self.queue.pop_front();
            }
        }
        self.queued -= n;
        self.taken += n as u64;
        if n > 0 && !self.done && self.queued < UPLOAD_REFILL && !self.refill {
            self.refill = true;
            self.waker.wake_by_ref();
        }
        match n {
            0 if self.done => Taken::End,
            0 => Taken::Wait,
            n => Taken::Bytes(n),
        }
    }

    /// curl succeeded: a stream whose declared length curl sent in full must also have
    /// ended, which curl never checks (it stops reading at the length). A request curl
    /// ended early (the server answered first) owes nothing.
    fn complete(&mut self) -> Result<(), Error> {
        if self.declared != Some(self.taken) {
            return Ok(());
        }
        self.pump()?;
        if self.done && self.queued == 0 {
            Ok(())
        } else {
            Err(Error::new(
                Kind::Protocol,
                "request body did not end at its declared length",
            ))
        }
    }
}

/// The waker of a pending request body: asks the dispatcher to poll it again.
struct Unpause {
    hub: Weak<Hub>,
    id: usize,
}

impl Wake for Unpause {
    fn wake(self: Arc<Self>) {
        if let Some(hub) = self.hub.upgrade() {
            hub.submit(Cmd::Unpause(self.id));
        }
    }
}

/// A direction of a transfer.
#[derive(Clone, Copy, Debug)]
pub(super) enum Direction {
    /// The response body.
    Receive,
    /// The request body.
    Send,
}

/// Which directions curl has paused (from our callbacks' `PAUSE` returns). `curl_easy_pause`
/// sets both at once, so resuming one must name the other's state again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Paused {
    receive: bool,
    send: bool,
}

impl Paused {
    /// Resumes `direction`; the `curl_easy_pause` bitmask for what stays paused, if anything
    /// changed.
    fn release(&mut self, direction: Direction) -> Option<c_int> {
        let was = *self;
        match direction {
            Direction::Receive => self.receive = false,
            Direction::Send => self.send = false,
        }
        (*self != was).then(|| {
            (c_int::from(self.receive) * CURLPAUSE_RECV) | (c_int::from(self.send) * CURLPAUSE_SEND)
        })
    }
}

/// One HTTP request in flight.
pub(super) struct Transfer {
    /// First field: cleaned up before the buffers it points at.
    easy: Easy,
    id: usize,
    list: SList,
    /// A streamed (or empty) request body, read through `READFUNCTION`.
    upload: Option<Upload>,
    /// An in-memory request body, handed to curl whole: curl sends it again, byte for byte,
    /// when it retries on a fresh connection a request that a reused one lost before any
    /// response byte (a streamed body cannot be rewound: curl fails that request).
    full: Option<Bytes>,
    stage: Stage,
    url: Url,
    /// `ACCEPT_ENCODING` is set: curl decodes the codings it knows.
    decode: bool,
    /// The consumer is behind: the next delivery is refused until it drains the queue.
    stopped: bool,
    /// What curl has paused.
    paused: Paused,
    /// Why a callback aborted the transfer, in place of curl's own code.
    failure: Option<Error>,
}

impl Transfer {
    /// The easy handle of `request`, ready for a multi. `sender` receives its response;
    /// `hub` is where a pending request body asks to be polled again.
    pub(super) fn build(
        api: &'static Api,
        settings: &Settings,
        hub: Weak<Hub>,
        id: usize,
        request: Request,
        sender: Sender,
    ) -> Result<TransferBox, Error> {
        let Request {
            method,
            url,
            headers,
            body,
            ..
        } = request;
        let len = body.len();
        let sends_body =
            method != Method::Head && (len != Some(0) || gate::sends_empty_body(method));
        let mut extra = Vec::new();
        // curl's own defaults are not ours: no `Accept`, and a body is no form unless the
        // request says so (an empty value removes curl's header).
        if headers.get("accept").is_none() {
            extra.push(c"Accept:");
        }
        if sends_body && headers.get("content-type").is_none() {
            extra.push(c"Content-Type:");
        }
        if sends_body && len != Some(0) {
            // The body is in memory or streamed: skip the 100-continue round trip (curl
            // would otherwise stall a second for it, and no other OS stack sends it).
            extra.push(c"Expect:");
            if len.is_none() {
                extra.push(c"Transfer-Encoding: chunked");
            }
        }
        let decode = headers.get("accept-encoding").is_none();
        let full = body.in_memory().filter(|_| sends_body).cloned();
        let waker = Waker::from(Arc::new(Unpause { hub, id }));
        let mut tb = TransferBox::new(Transfer {
            easy: Easy::new(api)?,
            id,
            list: SList::new(api, &headers, &extra)?,
            upload: (sends_body && full.is_none()).then(|| Upload::new(body, waker)),
            full,
            stage: Stage::Head(sender, Parse::default()),
            url,
            decode,
            stopped: false,
            paused: Paused::default(),
            failure: None,
        });
        let raw: *const c_void = tb.0.as_ptr().cast();
        // SAFETY: just created, on no multi: no callback can run.
        let t = unsafe { tb.get() };
        let e = &t.easy;
        let url = CString::new(t.url.as_str()).map_err(|_| Error::new(Kind::Invalid, "url"))?;
        e.text(CURLOPT_URL, &url)?;
        // SAFETY: the id travels as an opaque pointer value that is never dereferenced.
        unsafe { e.ptr(CURLOPT_PRIVATE, t.id as *const c_void) }?;
        e.callback(CURLOPT_WRITEFUNCTION, write_cb)?;
        e.callback(CURLOPT_HEADERFUNCTION, header_cb)?;
        // SAFETY: the transfer's heap block outlives the easy handle, which is its first
        // field.
        unsafe { e.ptr(CURLOPT_WRITEDATA, raw) }?;
        // SAFETY: as above.
        unsafe { e.ptr(CURLOPT_HEADERDATA, raw) }?;
        // SAFETY: the list is owned by the transfer and freed after the easy handle.
        unsafe { e.ptr(CURLOPT_HTTPHEADER, t.list.raw()) }?;
        match method {
            Method::Head => e.long(CURLOPT_NOBODY, 1)?,
            m if sends_body => {
                // A body goes through curl's `POST` under any method, the method named (a
                // `POST` with no body source would read stdin).
                e.long(CURLOPT_POST, 1)?;
                if m != Method::Post {
                    let name = CString::new(m.as_str())
                        .map_err(|_| Error::new(Kind::Invalid, "method"))?;
                    e.text(CURLOPT_CUSTOMREQUEST, &name)?;
                }
                e.off(CURLOPT_POSTFIELDSIZE_LARGE, len.map_or(-1, |n| n as i64))?;
                if let Some(full) = &t.full {
                    // SAFETY: the bytes live in the transfer, which outlives the easy handle,
                    // and their heap block does not move with it.
                    unsafe { e.ptr(CURLOPT_POSTFIELDS, full.as_ptr().cast()) }?;
                } else {
                    e.callback(CURLOPT_READFUNCTION, read_cb)?;
                    // SAFETY: as above.
                    unsafe { e.ptr(CURLOPT_READDATA, raw) }?;
                }
            }
            _ => {}
        }
        if t.decode {
            e.text(CURLOPT_ACCEPT_ENCODING, c"")?; // every encoding this curl supports
        }
        let version = gate::http_version(api.version_num, api.features);
        e.long(CURLOPT_HTTP_VERSION, version)?;
        if gate::multiplexes(version) {
            e.long(CURLOPT_PIPEWAIT, 1)?; // prefer multiplexing over a new connection
        }
        if api.version_num >= since::SHARED_RECV_BUFFER {
            e.long(CURLOPT_BUFFERSIZE, READ_SIZE)?;
        }
        if t.url.scheme_is_https() && gate::early_data(api.version_num, method) {
            e.long(CURLOPT_SSL_OPTIONS, CURLSSLOPT_EARLYDATA)?;
        }
        e.long(CURLOPT_SUPPRESS_CONNECT_HEADERS, 1)?;
        e.long(CURLOPT_TCP_KEEPALIVE, 1)?;
        e.long(CURLOPT_TCP_KEEPIDLE, KEEPALIVE_SECS)?;
        e.long(CURLOPT_TCP_KEEPINTVL, KEEPALIVE_SECS)?;
        e.common(settings)?;
        Ok(tb)
    }

    pub(super) fn id(&self) -> usize {
        self.id
    }

    pub(super) fn easy(&self) -> &Easy {
        &self.easy
    }

    /// The consumer drained its queue: read on.
    pub(super) fn resume(&mut self) {
        self.stopped = false;
    }

    /// Resumes one direction: the `curl_easy_pause` bitmask that keeps the other as it is,
    /// or `None` when curl had not paused this one.
    pub(super) fn release(&mut self, direction: Direction) -> Option<c_int> {
        self.paused.release(direction)
    }

    /// Polls the request body for what curl will read next (the dispatcher, outside every
    /// curl call). Its failure ends the transfer at curl's next read.
    pub(super) fn pump(&mut self) {
        if self.failure.is_none()
            && let Some(up) = &mut self.upload
            && let Err(error) = up.pump()
        {
            self.failure = Some(error);
        }
    }

    /// The transfer ends here with `error` (before or without curl's own result).
    pub(super) fn fail(self, error: Error) {
        match self.stage {
            Stage::Head(sender, _) => sender.fail(error),
            Stage::Body(body) => body.fail(error),
            Stage::Over => {}
        }
    }

    /// curl is done with the easy handle (already off the multi): deliver the outcome.
    pub(super) fn finish(mut self, result: c_int) {
        if result == 0
            && self.failure.is_none()
            && let Some(up) = &mut self.upload
            && let Err(error) = up.complete()
        {
            self.failure = Some(error);
        }
        if let Some(error) = self.failure.take() {
            return self.fail(error);
        }
        match mem::replace(&mut self.stage, Stage::Over) {
            Stage::Body(body) if result == 0 => body.end(),
            Stage::Body(body) => body.fail(super::error(result, Reached::Head)),
            // A head that never completed: a lost connection, or no response at all.
            Stage::Head(sender, _) if result == 0 => drop(sender),
            Stage::Head(sender, _) => sender.fail(super::error(result, Reached::Nothing)),
            Stage::Over => {}
        }
    }

    /// One line of the head. `false` aborts the transfer.
    fn header(&mut self, line: &[u8]) -> bool {
        let Stage::Head(_, parse) = &mut self.stage else {
            return true; // trailers after the body
        };
        match parse.line(line) {
            Ok(Line::More) => true,
            Ok(Line::End) => self.deliver(),
            Err(error) => {
                self.failure = Some(error);
                false
            }
        }
    }

    /// The final head is complete: hand it to the consumer and start the body.
    fn deliver(&mut self) -> bool {
        let Stage::Head(sender, parse) = mem::replace(&mut self.stage, Stage::Over) else {
            return true;
        };
        let Ok(status) = Status::try_from(parse.status) else {
            sender.fail(Error::new(Kind::Protocol, "status"));
            return false;
        };
        let head = Head {
            status,
            version: self.easy.version(),
            url: self.url.clone(),
            headers: parse.headers,
        };
        let decoded = self.decode
            && gate::decodes(self.easy.api.features, head.headers.get("content-encoding"));
        let head = if decoded { head.decoded() } else { head };
        self.stage = Stage::Body(sender.head(head));
        true
    }

    /// Body bytes from curl: what it takes, or `CURL_WRITEFUNC_PAUSE`, or 0 to abort.
    fn write(&mut self, data: &[u8]) -> usize {
        let Stage::Body(body) = &self.stage else {
            return 0;
        };
        if self.stopped {
            // curl delivers these bytes again once unpaused.
            self.paused.receive = true;
            return CURL_WRITEFUNC_PAUSE;
        }
        match body.push(data) {
            Pushed::Queued => data.len(),
            Pushed::Full => {
                // Stop reading (the next delivery pauses); a drained queue means no pause.
                self.stopped = body.stopped();
                data.len()
            }
            Pushed::Cancelled => 0,
        }
    }

    /// Request body bytes for curl: what is queued and fits, 0 at the end, a pause while
    /// nothing is queued, or an abort when the body failed. Never polls the body.
    fn read(&mut self, out: &mut [u8]) -> usize {
        if self.failure.is_some() {
            return CURL_READFUNC_ABORT;
        }
        let Some(up) = &mut self.upload else {
            return 0;
        };
        match up.take(out) {
            Taken::Bytes(n) => n,
            Taken::End => 0,
            Taken::Wait => {
                self.paused.send = true;
                CURL_READFUNC_PAUSE
            }
        }
    }
}

/// What the exchange tells the engine to do with a transfer: the control closure.
pub(super) fn control(engine: Arc<Engine>, id: usize) -> impl Fn(Event) + Send + Sync + 'static {
    move |event| {
        engine.submit(match event {
            Event::Resume => Cmd::Resume(id),
            Event::Cancel => Cmd::Cancel(id),
        });
    }
}

/// # Safety
///
/// curl callback: `user` is the `Transfer` registered as `WRITEDATA`, and `ptr` holds
/// `size * nmemb` readable bytes.
unsafe extern "C" fn write_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    user: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    // SAFETY: curl runs the callbacks of an easy handle one at a time, inside a call the
    // engine makes while holding no reference to the transfer.
    let transfer = unsafe { &mut *user.cast::<Transfer>() };
    let data = if total == 0 {
        &[]
    } else {
        // SAFETY: curl passes `total` readable bytes.
        unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) }
    };
    transfer.write(data)
}

/// # Safety
///
/// curl callback: `user` is the `Transfer` registered as `HEADERDATA`, and `ptr` holds
/// `size * nmemb` readable bytes.
unsafe extern "C" fn header_cb(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    user: *mut c_void,
) -> usize {
    let total = size.saturating_mul(nmemb);
    // SAFETY: as in `write_cb`.
    let transfer = unsafe { &mut *user.cast::<Transfer>() };
    let line = if total == 0 {
        &[]
    } else {
        // SAFETY: curl passes `total` readable bytes.
        unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) }
    };
    if transfer.header(line) { total } else { 0 }
}

/// # Safety
///
/// curl callback: `user` is the `Transfer` registered as `READDATA`, and `ptr` holds
/// `size * nitems` writable bytes.
unsafe extern "C" fn read_cb(
    ptr: *mut c_char,
    size: usize,
    nitems: usize,
    user: *mut c_void,
) -> usize {
    let cap = size.saturating_mul(nitems);
    // SAFETY: as in `write_cb`.
    let transfer = unsafe { &mut *user.cast::<Transfer>() };
    let out = if cap == 0 {
        &mut []
    } else {
        // SAFETY: curl passes `cap` writable bytes.
        unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), cap) }
    };
    transfer.read(out)
}

/// A write callback that takes and drops everything: the body of a failed upgrade.
pub(super) unsafe extern "C" fn sink_cb(
    _ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    _user: *mut c_void,
) -> usize {
    size.saturating_mul(nmemb)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A request body that plays a script of poll results, then ends.
    struct Script(VecDeque<Poll<Option<Result<Bytes, Error>>>>);

    impl Stream for Script {
        type Item = Result<Bytes, Error>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.pop_front().unwrap_or(Poll::Ready(None))
        }
    }

    struct Panics;

    impl Stream for Panics {
        type Item = Result<Bytes, Error>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            panic!("a producer bug");
        }
    }

    fn chunk(len: usize) -> Poll<Option<Result<Bytes, Error>>> {
        Poll::Ready(Some(Ok(Bytes::from(vec![7; len]))))
    }

    fn upload(script: Vec<Poll<Option<Result<Bytes, Error>>>>, len: Option<u64>) -> Upload {
        let body = Body::from_stream(Script(script.into()), len);
        Upload::new(body, Waker::noop().clone())
    }

    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn the_body_is_polled_only_while_there_is_credit() {
        let half = UPLOAD_CREDIT / 2 + 1;
        let mut up = upload(vec![chunk(half), chunk(half), chunk(half)], None);
        up.pump().expect("polled");
        assert_eq!(up.queue.len(), 2, "the third chunk waits for credit");
        assert_eq!(up.queued, 2 * half);
        let mut out = vec![0; UPLOAD_CREDIT];
        assert_eq!(up.take(&mut out), Taken::Bytes(UPLOAD_CREDIT));
        up.pump().expect("polled");
        assert_eq!(up.queue.len(), 2, "refilled to the credit");
    }

    #[test]
    fn reads_take_what_is_queued_and_never_poll() {
        let mut up = upload(vec![chunk(3), Poll::Pending, chunk(5)], None);
        let mut out = [0; 8];
        assert_eq!(
            up.take(&mut out),
            Taken::Wait,
            "nothing queued before a pump"
        );
        up.pump().expect("polled");
        assert_eq!(
            up.take(&mut out[..2]),
            Taken::Bytes(2),
            "a read takes what fits"
        );
        assert_eq!(up.take(&mut out), Taken::Bytes(1));
        assert_eq!(
            up.take(&mut out),
            Taken::Wait,
            "the pending body is not polled here"
        );
        up.pump().expect("polled");
        assert_eq!(up.take(&mut out), Taken::Bytes(5));
        up.pump().expect("polled");
        assert_eq!(up.take(&mut out), Taken::End);
    }

    #[test]
    fn a_drained_queue_asks_for_one_refill() {
        let count = Arc::new(Count::default());
        let mut up = upload(vec![chunk(UPLOAD_CREDIT), chunk(1), Poll::Pending], None);
        up.waker = Waker::from(Arc::clone(&count));
        up.pump().expect("polled");
        let mut out = vec![0; UPLOAD_CREDIT];
        assert_eq!(
            up.take(&mut out[..UPLOAD_CREDIT - 10]),
            Taken::Bytes(UPLOAD_CREDIT - 10)
        );
        assert_eq!(count.0.load(Ordering::Relaxed), 1, "below the mark: refill");
        assert_eq!(up.take(&mut out[..4]), Taken::Bytes(4));
        assert_eq!(
            count.0.load(Ordering::Relaxed),
            1,
            "asked once until the pump runs"
        );
        up.pump().expect("polled");
        assert_eq!(up.take(&mut out[..1]), Taken::Bytes(1));
        assert_eq!(count.0.load(Ordering::Relaxed), 2, "and again after it");
    }

    #[test]
    fn a_failing_or_panicking_body_fails_the_pump() {
        let error = Error::new(Kind::Io, "body");
        let mut up = upload(vec![chunk(2), Poll::Ready(Some(Err(error)))], None);
        assert_eq!(up.pump(), Err(error));

        let mut up = Upload::new(Body::from_stream(Panics, None), Waker::noop().clone());
        let failed = up.pump().expect_err("a panic is a failure");
        assert_eq!(failed.kind, Kind::Io);
    }

    #[test]
    fn a_known_length_stream_must_end_where_it_says() {
        let mut out = [0; 8];
        let mut finish = |script: Vec<_>| {
            let mut up = upload(script, Some(3));
            up.pump().expect("polled");
            assert_eq!(
                up.take(&mut out[..3]),
                Taken::Bytes(3),
                "curl sends 3 bytes"
            );
            up.complete()
        };
        assert_eq!(finish(vec![chunk(3)]), Ok(()));
        let failure = Error::new(Kind::Io, "late");
        assert_eq!(
            finish(vec![
                chunk(3),
                Poll::Pending,
                Poll::Ready(Some(Err(failure)))
            ]),
            Err(failure),
            "an error after the declared bytes is the request's"
        );
        for script in [
            vec![chunk(3), chunk(1)],
            vec![chunk(3), Poll::Pending, Poll::Pending],
        ] {
            let long = finish(script).expect_err("more than declared, or not over");
            assert_eq!(long.kind, Kind::Protocol);
        }
        // curl stopped short (the server answered first): nothing is owed.
        let mut up = upload(vec![chunk(10)], Some(10));
        up.pump().expect("polled");
        assert_eq!(up.complete(), Ok(()));
        // A zero length is checked as well: the body must be over.
        let mut up = upload(vec![chunk(1)], Some(0));
        assert!(up.complete().is_err());
        let mut up = upload(vec![], Some(0));
        assert_eq!(up.complete(), Ok(()));
    }

    #[test]
    fn resuming_one_direction_keeps_the_other_paused() {
        let mut paused = Paused {
            receive: true,
            send: true,
        };
        assert_eq!(paused.release(Direction::Send), Some(CURLPAUSE_RECV));
        assert_eq!(paused.release(Direction::Send), None, "already running");
        paused.send = true;
        assert_eq!(paused.release(Direction::Receive), Some(CURLPAUSE_SEND));
        assert_eq!(paused.release(Direction::Send), Some(0), "all running");
    }

    fn parse(lines: &[&str]) -> (Parse, Result<Line, Error>) {
        let mut parse = Parse::default();
        let mut last = Ok(Line::More);
        for line in lines {
            last = parse.line(line.as_bytes());
        }
        (parse, last)
    }

    #[test]
    fn status_lines_name_the_code() {
        assert_eq!(status_line(b"HTTP/1.1 200 OK"), Some(200));
        assert_eq!(status_line(b"HTTP/2 404 "), Some(404));
        assert_eq!(status_line(b"HTTP/2 204"), Some(204));
        assert_eq!(status_line(b"content-type: text/plain"), None);
        assert_eq!(status_line(b"HTTP/1.1 abc"), None);
    }

    #[test]
    fn a_head_ends_at_the_empty_line_of_a_final_block() {
        let (parse, last) = parse(&[
            "HTTP/1.1 200 OK\r\n",
            "Content-Type:  text/plain \r\n",
            "X-A: 1\r\n",
            "x-a: 2\r\n",
            "\r\n",
        ]);
        assert_eq!(last, Ok(Line::End));
        assert_eq!(parse.status, 200);
        assert_eq!(parse.headers.get("content-type"), Some("text/plain"));
        assert_eq!(parse.headers.get_all("x-a").collect::<Vec<_>>(), ["1", "2"]);
    }

    #[test]
    fn an_interim_block_is_replaced_by_the_final_one() {
        let (parse, last) = parse(&[
            "HTTP/1.1 100 Continue\r\n",
            "X-Interim: yes\r\n",
            "\r\n",
            "HTTP/1.1 201 Created\r\n",
            "Location: /x\r\n",
        ]);
        assert_eq!(
            last,
            Ok(Line::More),
            "the interim block's empty line ended nothing"
        );
        assert_eq!(parse.status, 201);
        assert!(parse.headers.get("x-interim").is_none());
        assert_eq!(parse.headers.get("location"), Some("/x"));
    }

    #[test]
    fn a_head_is_bounded() {
        let mut parse = Parse::default();
        let filler = format!("x-fill: {}\r\n", "a".repeat(4000));
        let error = (0..100)
            .find_map(|_| parse.line(filler.as_bytes()).err())
            .expect("the bound is hit");
        assert_eq!(error.kind, Kind::Protocol);
        assert!(parse.bytes > MAX_HEAD_BYTES);
    }

    #[test]
    fn a_bad_field_name_is_a_protocol_error() {
        let (_, last) = parse(&["HTTP/1.1 200 OK\r\n", "bad name: x\r\n"]);
        assert_eq!(last.expect_err("not a token").kind, Kind::Protocol);
    }

    #[test]
    fn obsolete_folding_is_skipped() {
        let (parse, last) = parse(&["HTTP/1.1 200 OK\r\n", "  folded\r\n", "\r\n"]);
        assert_eq!(last, Ok(Line::End));
        assert_eq!(parse.headers.iter().count(), 0);
    }
}
