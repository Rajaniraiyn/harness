//! One async `WinHTTP` request: send → headers → body reads, with pause/resume
//! and cancellation wired to [`BodyControl`].
//!
//! Ownership: the request handle's context value is one lent `Arc<Transfer>`,
//! reclaimed only in `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`. Everything the
//! OS may still touch (request body, read buffer) lives in the context, so it
//! outlives every in-flight operation. The body control holds only a `Weak`.
//!
//! Hot path per body chunk: one uncontended lock on the read buffer when the
//! read is issued and one when it completes; flow and phase are atomics.
//!
//! Reads: bulk bodies use direct `WinHttpReadData` calls, which `WinHTTP`
//! completes only once the buffer is full (or the body ends). An event
//! stream (`text/event-stream`) asks `WinHttpQueryDataAvailable` first and
//! reads only what arrived, so an event the server flushed is delivered at
//! once instead of when enough later bytes fill the buffer.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Uri};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Origin, RedirectMode, Route, Session, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::options::ClientOptions;
use crate::platform::Prepared;
use crate::policy::{self, CREDENTIAL_HEADERS, Redirect};
use crate::reactor::{BodyControl, ChunkSender, HeadInfo};
use crate::response::Head;

const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_DATA_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Read sizing (see [`ReadBuf::next_len`]). Reads start at `MIN_READ` so
/// small bodies allocate little, and double while they come back full and
/// `WinHTTP` (not the consumer) is the bottleneck, up to a cap that depends
/// on where `WinHTTP` puts the bytes:
/// - plaintext is received straight into our buffer, so the cost is per
///   read and large reads amortise it (`MAX_READ`);
/// - TLS is decrypted in `WinHTTP`'s own buffer and copied into ours; a copy
///   target beyond `MAX_TLS_READ` no longer stays cache-resident and the
///   copy, not the decrypt, sets the pace (measured on bulk downloads:
///   64 KiB reads beat 512 KiB by 1.1–1.3× over TLS and lose 0.7× on
///   plaintext; 32 and 128 KiB sit in between).
///
/// Re-checked at one revision against fixed 16 / 32 / 64 KiB reads and a
/// variant driven by real pauses (grow on full reads, halve on `PAUSED`),
/// paired with `winhttp-raw` over 10 interleaved rounds: on TLS bulk all
/// matched (adaptive settles at the 64 KiB cap); on plaintext bulk only
/// adaptive reached the large reads (×1.35 raw vs ≤ ×1.17), so it stays.
const MIN_READ: usize = 16 * 1024;
const MAX_READ: usize = 512 * 1024;
const MAX_TLS_READ: usize = 64 * 1024;

/// [`Transfer::flags`]: headers delivered, body reads may be issued.
const READING: u8 = 1;
/// Terminal: finished, failed or cancelled.
const DONE: u8 = 1 << 1;
/// Consumer asked us to stop reading (level from the core).
const PAUSED: u8 = 1 << 2;
/// A read owns the buffer (in flight, or its completion is being handled).
const BUSY: u8 = 1 << 3;
/// Event stream: query what arrived, then read just that.
const STREAM: u8 = 1 << 4;

pub(super) struct Transfer {
    /// Request handle (closed once, via the gate).
    gate: Gate,
    /// Connect + session handles, dropped after the request handle is gone.
    session: (ffi::Handle, Arc<Session>),
    /// Request body — referenced by `WinHTTP` until the send completes.
    body: Option<Bytes>,
    /// `https` request (decides the read cap, and the TLS part of
    /// [`ffi::connected`]).
    secure: bool,
    /// Strip credentials on redirects that leave this origin.
    strip_origin: Option<Origin>,
    /// The last URL `WinHTTP` redirected to (it follows natively).
    redirected: Option<Mutex<Option<Uri>>>,
    body_tx: ChunkSender,
    /// Exclusively owned by whoever set [`BUSY`]; the mutex only makes that
    /// hand-off safe Rust (it is never contended).
    buf: Mutex<ReadBuf>,
    flags: AtomicU8,
    /// Pending [`Transfer::pump`] requests (trampoline: one pumper at a time).
    pumps: AtomicUsize,
    /// Proxy-cache route + the request: replayed on the next hop while it
    /// provably never reached a server, re-routed on redirects; taken (and
    /// with it every replay) once a response head arrives.
    via: Option<(Via, Mutex<Option<Prepared>>)>,
}

/// The cached route a transfer follows and the hop it uses.
pub(super) struct Via {
    options: Arc<ClientOptions>,
    route: Arc<Route>,
    hop: usize,
    /// Redirects already followed to get here.
    redirects: u32,
}

/// Start `req` on the first usable hop of `route` at or after `from`;
/// failures arrive through `body_tx`.
pub(super) fn start_via(
    session: &Arc<Session>,
    options: &Arc<ClientOptions>,
    req: Prepared,
    body_tx: &ChunkSender,
    route: Arc<Route>,
    from: usize,
) {
    start_route(session, options, req, body_tx, route, from, 0);
}

fn start_route(
    session: &Arc<Session>,
    options: &Arc<ClientOptions>,
    req: Prepared,
    body_tx: &ChunkSender,
    route: Arc<Route>,
    from: usize,
    redirects: u32,
) {
    let hop = session.proxies.as_ref().and_then(|p| p.pick(&route, from));
    let Some(hop) = hop else {
        return body_tx.fail(NetError::Connect("no usable proxy route".into()));
    };
    let via = Via {
        options: Arc::clone(options),
        route,
        hop,
        redirects,
    };
    if let Err(err) = start(session, options, req, body_tx.clone(), Some(via)) {
        body_tx.fail(err);
    }
}

/// Start a request. Errors before the OS owns the context are returned
/// directly; later ones arrive through `body_tx`.
pub(super) fn start(
    session: &Arc<Session>,
    options: &ClientOptions,
    req: Prepared,
    body_tx: ChunkSender,
    via: Option<Via>,
) -> Result<(), NetError> {
    let body_len = req.body.as_ref().map_or(Ok(0), |b| {
        u32::try_from(b.len()).map_err(|_| {
            NetError::Invalid("request body of 4 GiB or more is not supported by WinHTTP".into())
        })
    })?;
    let hop = via.as_ref().map(|v| v.route.hop(v.hop));
    // A cached route is per origin: its transfers follow redirects here,
    // resolving the next origin's route first.
    let redirects = if via.is_some() {
        RedirectMode::Manual
    } else {
        RedirectMode::Native
    };
    let opened = open_request(session, &req, options, hop, redirects)?;
    let redirect_flag = if opened.native_follow {
        wh::WINHTTP_CALLBACK_FLAG_REDIRECT
    } else {
        0
    };
    // Callback first: a close before the context is set reports context 0 (ignored).
    ffi::set_callback(
        opened.request.raw(),
        callback,
        opened.callback_flags(FLAGS) | redirect_flag,
    )?;
    let Opened {
        connect,
        request,
        strip_origin,
        native_follow,
    } = opened;

    let ctx = Arc::new(Transfer {
        gate: Gate::new(request),
        session: (connect, Arc::clone(session)),
        body: req.body.clone(),
        secure: req.uri.scheme() == Some(&http::uri::Scheme::HTTPS),
        strip_origin,
        redirected: native_follow.then(Mutex::default),
        body_tx,
        buf: Mutex::new(ReadBuf {
            buf: BytesMut::new(),
            spare: BytesMut::new(),
            len: MIN_READ,
            asked: 0,
            cap: MAX_READ,
            issued: Instant::now(),
            done: None,
        }),
        flags: AtomicU8::new(0),
        pumps: AtomicUsize::new(0),
        via: via.map(|v| (v, Mutex::new(Some(req)))),
    });
    #[cfg(test)]
    super::LIVE_TRANSFERS.fetch_add(1, Ordering::SeqCst);

    let lent = ffi::lend(&ctx);
    if let Err(code) = ffi::set_option(ctx.gate.raw(), wh::WINHTTP_OPTION_CONTEXT_VALUE, &lent) {
        // SAFETY: the OS never saw the pointer; take our own count back.
        drop(unsafe { ffi::reclaim::<Transfer>(lent) });
        ctx.gate.close();
        return Err(ffi::map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }
    // From here on every exit path goes through `gate.close()` → HANDLE_CLOSING.
    ctx.body_tx
        .set_control(Arc::new(Control(Arc::downgrade(&ctx))));

    let body_ptr = ctx
        .body
        .as_ref()
        .map_or(ptr::null(), |b| b.as_ptr().cast::<c_void>());
    let sent = ctx.gate.call(|h| {
        // SAFETY: valid request; `body` lives in the lent context until
        // HANDLE_CLOSING; headers were added up front.
        ffi::pending(unsafe {
            wh::WinHttpSendRequest(h, ptr::null(), 0, body_ptr, body_len, body_len, lent)
        })
    });
    if let Some(Err(code)) = sent {
        ctx.fail(ffi::map_error("WinHttpSendRequest", code));
    }
    Ok(())
}

/// Read buffers. Zero-copy chunks keep their allocation shared with the
/// consumer; two buffers alternate so the one the consumer released by the
/// time of the next-but-one read is reused warm instead of reallocated.
struct ReadBuf {
    buf: BytesMut,
    spare: BytesMut,
    /// Next read size.
    len: usize,
    /// Size of the read in flight (`len`, or less in stream mode).
    asked: usize,
    /// Growth cap for this connection ([`MAX_READ`] / [`MAX_TLS_READ`]).
    cap: usize,
    /// When the read in flight was issued.
    issued: Instant,
    /// When the previous read completed.
    done: Option<Instant>,
}

impl ReadBuf {
    /// Size the read after one that returned `n` of `len` bytes. Only a full
    /// read says anything (a short one means the network is the limit).
    /// If more time passed between the previous completion and this issue
    /// (the consumer draining a paused stream) than `WinHTTP` took to fill
    /// the buffer, the consumer is the bottleneck: bigger reads cannot help
    /// it, smaller ones reach it cache-hot, so halve. Otherwise double.
    fn next_len(&mut self, n: usize, now: Instant) {
        let idle = self.done.map(|d| self.issued.saturating_duration_since(d));
        self.done = Some(now);
        if n != self.len {
            return;
        }
        self.len = if idle.is_some_and(|idle| idle > now - self.issued) {
            (n / 2).max(MIN_READ)
        } else {
            (n * 2).min(self.cap)
        };
    }

    /// An empty buffer with `len` spare bytes.
    fn prepare(&mut self, len: usize) -> *mut u8 {
        self.asked = len;
        self.buf.clear();
        if !self.buf.try_reclaim(len) {
            std::mem::swap(&mut self.buf, &mut self.spare);
            self.buf.clear();
        }
        self.buf.reserve(len);
        self.buf.spare_capacity_mut().as_mut_ptr().cast()
    }
}

/// Flow control / cancellation entry points for the core.
struct Control(Weak<Transfer>);

impl BodyControl for Control {
    fn set_paused(&self, paused: bool) {
        let Some(ctx) = self.0.upgrade() else { return };
        if paused {
            ctx.flags.fetch_or(PAUSED, Ordering::AcqRel);
        } else {
            ctx.flags.fetch_and(!PAUSED, Ordering::AcqRel);
            ctx.pump();
        }
    }

    fn cancel(&self) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.fail(NetError::Cancelled);
        }
    }
}

/// A failed request may be replayed on the next proxy hop only when it
/// provably reached no server (name or connection refused at
/// `WinHttpSendRequest`), or, for idempotent methods (RFC 9110 §9.2.2),
/// when the connection broke before any response.
fn replayable(api: u32, code: u32, method: &http::Method) -> bool {
    use wh::{
        API_RECEIVE_RESPONSE, API_SEND_REQUEST, ERROR_WINHTTP_CANNOT_CONNECT,
        ERROR_WINHTTP_CONNECTION_ERROR, ERROR_WINHTTP_NAME_NOT_RESOLVED, ERROR_WINHTTP_TIMEOUT,
    };
    let unsent = api == API_SEND_REQUEST
        && matches!(
            code,
            ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_NAME_NOT_RESOLVED
        );
    let broke = matches!(api, API_SEND_REQUEST | API_RECEIVE_RESPONSE)
        && matches!(code, ERROR_WINHTTP_CONNECTION_ERROR | ERROR_WINHTTP_TIMEOUT);
    unsent || (broke && method.is_idempotent())
}

/// `Content-Type: text/event-stream` (parameters ignored).
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.as_bytes().split(|&b| b == b';').next())
        .is_some_and(|t| t.trim_ascii().eq_ignore_ascii_case(b"text/event-stream"))
}

impl Transfer {
    /// Mark terminal once; `true` for the caller that won.
    fn mark_done(&self) -> bool {
        self.flags.fetch_or(DONE, Ordering::AcqRel) & DONE == 0
    }

    /// Terminal failure. Closing the request handle cancels any in-flight
    /// `WinHTTP` operation; `HANDLE_CLOSING` frees the context.
    fn fail(&self, err: NetError) {
        if self.mark_done() {
            self.body_tx.fail(err);
            self.gate.close();
        }
    }

    fn finish(&self) {
        if self.mark_done() {
            self.body_tx.close();
            self.gate.close();
        }
    }

    /// `REQUEST_ERROR` for `(api, code)`.
    fn on_error(&self, api: u32, code: u32) {
        if self.fail_over(api, code) {
            return;
        }
        let mut err = ffi::map_error(ffi::api_name(api as usize), code);
        // A send timeout on an established connection is a stalled upload.
        if err == NetError::timeout(TimeoutPhase::Connect)
            && self
                .gate
                .call(|h| {
                    ffi::connected(h)
                        && (!self.secure || ffi::security_flags(h) & wh::SECURITY_FLAG_SECURE != 0)
                })
                .unwrap_or(false)
        {
            err = NetError::timeout(TimeoutPhase::Idle);
        }
        self.fail(err);
    }

    /// A failure on a cached route that left no trace at any server:
    /// penalise the hop and replay on the next one. `false` = no replay
    /// (also once the head is out: the consumer may hold its bytes).
    fn fail_over(&self, api: u32, code: u32) -> bool {
        let Some((via, retry)) = &self.via else {
            return false;
        };
        let session = &self.session.1;
        let Some(proxies) = &session.proxies else {
            return false;
        };
        let req = {
            let mut retry = retry.lock().expect("retry lock poisoned");
            if !retry
                .as_ref()
                .is_some_and(|r| replayable(api, code, &r.method))
            {
                return false;
            }
            retry.take()
        };
        let Some(req) = req else { return false };
        if let Some(origin) = Origin::of(&req.uri) {
            proxies.failed(&origin, &via.route, via.hop);
        }
        if proxies.pick(&via.route, via.hop + 1).is_none() || !self.mark_done() {
            return false;
        }
        self.gate.close();
        let route = Arc::clone(&via.route);
        start_route(
            session,
            &via.options,
            req,
            &self.body_tx,
            route,
            via.hop + 1,
            via.redirects,
        );
        true
    }

    /// Cached-route mode: follow a redirect by hand, on the next origin's
    /// own route. Hands `req` back when the response is final.
    fn follow(&self, mut req: Prepared, head: &Head) -> Option<Prepared> {
        let Some((via, _)) = &self.via else {
            return Some(req);
        };
        let next = head
            .headers
            .get(http::header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .and_then(|l| policy::resolve_location(&req.uri, l))
            .filter(|u| matches!(u.scheme_str(), Some("http" | "https")));
        let Some(next) = next else { return Some(req) };
        let hop = policy::redirect(
            req.redirects,
            via.redirects,
            head.status.as_u16(),
            &req.method,
            &req.uri,
            &next,
        );
        let (method, drop_body, strip) = match hop {
            Redirect::Stop => return Some(req),
            Redirect::TooMany => {
                self.fail(NetError::TooManyRedirects);
                return None;
            }
            Redirect::Follow {
                method,
                drop_body,
                strip_credentials,
            } => (method, drop_body, strip_credentials),
        };
        let (Some(origin), Some(proxies)) = (Origin::of(&next), &self.session.1.proxies) else {
            return Some(req);
        };
        if !self.mark_done() {
            return None;
        }
        self.gate.close();
        if strip {
            for name in &CREDENTIAL_HEADERS {
                req.headers.remove(name);
            }
        }
        if drop_body {
            req.body = None;
            req.headers.remove(http::header::CONTENT_TYPE);
            req.headers.remove(http::header::CONTENT_LENGTH);
        }
        req.method = method;
        req.url = next.to_string();
        req.uri = next;
        let (session, options) = (Arc::clone(&self.session.1), Arc::clone(&via.options));
        let (body_tx, redirects) = (self.body_tx.clone(), via.redirects + 1);
        proxies.route(&self.session.1, &origin, move |route| {
            start_route(&session, &options, req, &body_tx, route, 0, redirects);
        });
        None
    }

    fn on_send_complete(&self) {
        // SAFETY: valid request handle.
        let rc = self
            .gate
            .call(|h| ffi::pending(unsafe { wh::WinHttpReceiveResponse(h, ptr::null_mut()) }));
        if let Some(Err(code)) = rc {
            self.fail(ffi::map_error("WinHttpReceiveResponse", code));
        }
    }

    fn on_headers(&self) {
        let head = self.gate.call(|h| -> Result<Head, NetError> {
            Ok(Head {
                status: ffi::query_status(h)?,
                headers: ffi::query_headers(h)?,
                version: ffi::query_version(h),
            })
        });
        let head = match head {
            Some(Ok(head)) => head,
            Some(Err(err)) => return self.fail(err),
            None => return,
        };
        // A response exists: from here on nothing is replayed.
        let retry = self
            .via
            .as_ref()
            .and_then(|(_, r)| r.lock().expect("retry lock poisoned").take());
        let mut url = None;
        if let Some(req) = retry {
            let Some(req) = self.follow(req, &head) else {
                return;
            };
            // Reached through hand-followed redirects: report where.
            url = self
                .via
                .as_ref()
                .is_some_and(|(v, _)| v.redirects > 0)
                .then_some(req.uri);
        }
        if let Some(r) = &self.redirected {
            url = r.lock().expect("redirect lock poisoned").take();
        }
        let stream = is_event_stream(&head.headers);
        if self.secure {
            self.buf.lock().expect("read buffer lock poisoned").cap = MAX_TLS_READ;
        }
        // WinHTTP removes `Content-Encoding` / `Content-Length` itself when
        // it decodes: the headers always describe the delivered bytes.
        self.body_tx.respond_with(
            head,
            HeadInfo {
                url,
                decoded: Some(false),
            },
        );
        let mode = if stream { READING | STREAM } else { READING };
        self.flags.fetch_or(mode, Ordering::AcqRel);
        self.pump();
    }

    /// Keep one read in flight unless paused / busy / done. Trampolined: a
    /// request that arrives while another thread (or a completion delivered
    /// inline from `WinHttpReadData`) is pumping is run by that pumper.
    fn pump(&self) {
        if self.pumps.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let mut handled = 1;
        loop {
            self.issue_read();
            let requested = self.pumps.fetch_sub(handled, Ordering::AcqRel);
            if requested == handled {
                return;
            }
            handled = requested - handled;
        }
    }

    fn issue_read(&self) {
        // Claim the buffer only when reading is allowed.
        let claimed = self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                (f & (READING | DONE | PAUSED | BUSY) == READING).then_some(f | BUSY)
            });
        let Ok(flags) = claimed else { return };
        if flags & STREAM == 0 {
            return self.read(usize::MAX);
        }
        let rc = self.gate.call(|h| {
            // SAFETY: valid request handle; the count arrives with DATA_AVAILABLE.
            ffi::pending(unsafe { wh::WinHttpQueryDataAvailable(h, ptr::null_mut()) })
        });
        if let Some(Err(code)) = rc {
            self.fail(ffi::map_error("WinHttpQueryDataAvailable", code));
        }
    }

    /// `DATA_AVAILABLE` (stream mode, [`BUSY`] held): read what arrived.
    fn on_available(&self, n: usize) {
        if n == 0 {
            return self.finish();
        }
        self.read(n);
    }

    /// Read up to `max` bytes ([`BUSY`] held).
    fn read(&self, max: usize) {
        let (dst, len) = {
            let mut rb = self.buf.lock().expect("read buffer lock poisoned");
            rb.issued = Instant::now();
            let len = rb.len.min(max);
            (rb.prepare(len), len)
        };
        let rc = self.gate.call(|h| {
            // SAFETY: `dst` has `len` spare bytes owned by this read (BUSY)
            // and lives in the lent context until READ_COMPLETE or
            // HANDLE_CLOSING.
            ffi::pending(unsafe { wh::WinHttpReadData(h, dst.cast(), len as u32, ptr::null_mut()) })
        });
        if let Some(Err(code)) = rc {
            self.fail(ffi::map_error("WinHttpReadData", code));
        }
    }

    fn on_read(&self, n: usize) {
        if n == 0 {
            return self.finish();
        }
        let now = Instant::now();
        let mut guard = self.buf.lock().expect("read buffer lock poisoned");
        let asked = guard.asked;
        let n = n.min(asked);
        guard.next_len(n, now);
        let ReadBuf { buf, spare, .. } = &mut *guard;
        // SAFETY: WinHTTP initialised `n` bytes of the spare capacity lent by
        // `read` (the buffer was empty then).
        unsafe { buf.set_len(n) };
        // A mostly full buffer is handed over zero-copy; a short one is
        // copied out and its buffer reused, so a trickle of small TLS
        // records never pins a large buffer per record.
        if n >= asked / 2 {
            let chunk = buf.split().freeze();
            // The emptied handle still references the allocation: keep it
            // as the spare for reclaiming.
            std::mem::swap(buf, spare);
            drop(guard);
            self.body_tx.push(chunk);
        } else {
            // Copy out after unlocking (the core may call back into
            // `set_paused`); BUSY keeps the buffer ours meanwhile.
            let data = buf.as_ptr();
            drop(guard);
            // SAFETY: the buffer is untouched while BUSY is held by us.
            self.body_tx
                .push_slice(unsafe { std::slice::from_raw_parts(data, n) });
        }
        self.flags.fetch_and(!BUSY, Ordering::AcqRel);
        self.pump();
    }

    /// `REDIRECT` (native following): remember where, strip credentials
    /// when leaving the origin.
    fn on_redirect(&self, next: Option<Uri>) {
        if let Some(origin) = &self.strip_origin {
            origin.on_redirect(&self.gate, next.as_ref());
        }
        if let Some(r) = &self.redirected {
            *r.lock().expect("redirect lock poisoned") = next;
        }
    }
}

#[cfg(test)]
impl Drop for Transfer {
    fn drop(&mut self) {
        super::LIVE_TRANSFERS.fetch_sub(1, Ordering::SeqCst);
    }
}

unsafe extern "system" fn callback(
    _h: Hinternet,
    context: usize,
    status: u32,
    info: *mut c_void,
    info_len: u32,
) {
    if context == 0 {
        return;
    }
    if status == wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: the context lent in `start`; HANDLE_CLOSING is the last
        // notification for the handle — terminal reclaim.
        let ctx = unsafe { ffi::reclaim::<Transfer>(context) };
        // Dropping the last sender may wake the consumer.
        ffi::contained(|| drop(ctx));
        return;
    }
    // SAFETY: the lend is live until HANDLE_CLOSING.
    let ctx = unsafe { ffi::borrow::<Transfer>(context) };
    let handled = ffi::contained(|| match status {
        wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => ctx.on_send_complete(),
        wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => ctx.on_headers(),
        wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE if !info.is_null() => {
            // SAFETY: DATA_AVAILABLE passes a DWORD byte count.
            ctx.on_available(unsafe { info.cast::<u32>().read_unaligned() } as usize);
        }
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => ctx.on_read(info_len as usize),
        wh::WINHTTP_CALLBACK_STATUS_REDIRECT => {
            // SAFETY: REDIRECT passes the new URL (`info_len` UTF-16 units).
            ctx.on_redirect(unsafe { ffi::redirect_target(info.cast(), info_len) });
        }
        wh::WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            // SAFETY: SECURE_FAILURE passes a DWORD of flags.
            ctx.fail(unsafe { ffi::secure_failure(info) });
        }
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            // SAFETY: REQUEST_ERROR passes a WINHTTP_ASYNC_RESULT.
            match unsafe { ffi::async_result(info) } {
                Some((api, code)) => ctx.on_error(api, code),
                None => ctx.fail(NetError::backend("WinHTTP", 0, "request error")),
            }
        }
        _ => {}
    });
    if !handled {
        // A waker (or waiter) panicked: end the transfer, contained again.
        ffi::contained(|| ctx.fail(NetError::io("WinHTTP callback panicked")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_only_when_unsent_or_idempotent() {
        use http::Method;
        use wh::{
            API_READ_DATA, API_RECEIVE_RESPONSE, API_SEND_REQUEST, ERROR_WINHTTP_CANNOT_CONNECT,
            ERROR_WINHTTP_CONNECTION_ERROR,
        };
        let refused = (API_SEND_REQUEST, ERROR_WINHTTP_CANNOT_CONNECT);
        let reset = (API_RECEIVE_RESPONSE, ERROR_WINHTTP_CONNECTION_ERROR);
        assert!(replayable(refused.0, refused.1, &Method::POST));
        assert!(replayable(reset.0, reset.1, &Method::GET));
        assert!(!replayable(reset.0, reset.1, &Method::POST), "may have run");
        assert!(!replayable(
            API_READ_DATA,
            ERROR_WINHTTP_CONNECTION_ERROR,
            &Method::GET
        ));
    }

    #[test]
    fn event_stream_detection() {
        let mut h = HeaderMap::new();
        assert!(!is_event_stream(&h));
        h.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("Text/Event-Stream; charset=utf-8"),
        );
        assert!(is_event_stream(&h));
    }
}
