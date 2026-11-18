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
use super::{Opened, Origin, Session, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::options::ClientOptions;
use crate::platform::Prepared;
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
///   target beyond `MAX_TLS_READ` no longer stays cache-resident, and the
///   copy, not the decrypt, sets the pace.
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
    _session: (ffi::Handle, Arc<Session>),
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
}

/// Start a request. Errors before the OS owns the context are returned
/// directly; later ones arrive through `body_tx`.
pub(super) fn start(
    session: &Arc<Session>,
    options: &ClientOptions,
    req: Prepared,
    body_tx: ChunkSender,
) -> Result<(), NetError> {
    let body_len = req.body.as_ref().map_or(Ok(0), |b| {
        u32::try_from(b.len()).map_err(|_| {
            NetError::Invalid("request body of 4 GiB or more is not supported by WinHTTP".into())
        })
    })?;
    let opened = open_request(session, &req, options)?;
    // `REDIRECT` reports the effective URL (and strips credentials).
    let follows = req.redirects.follows();
    let flags = if follows {
        FLAGS | wh::WINHTTP_CALLBACK_FLAG_REDIRECT
    } else {
        FLAGS
    };
    // Callback first: a close before the context is set reports context 0 (ignored).
    ffi::set_callback(opened.request.raw(), callback, flags)?;
    let Opened {
        connect,
        request,
        strip_origin,
    } = opened;

    let ctx = Arc::new(Transfer {
        gate: Gate::new(request),
        _session: (connect, Arc::clone(session)),
        secure: req.uri.scheme() == Some(&http::uri::Scheme::HTTPS),
        body: req.body,
        strip_origin,
        redirected: follows.then(Mutex::default),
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
        let url = self
            .redirected
            .as_ref()
            .and_then(|r| crate::util::lock(r).take());
        let stream = is_event_stream(&head.headers);
        if self.secure {
            crate::util::lock(&self.buf).cap = MAX_TLS_READ;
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
            let mut rb = crate::util::lock(&self.buf);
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
        let mut guard = crate::util::lock(&self.buf);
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
                .push(unsafe { std::slice::from_raw_parts(data, n) });
        }
        self.flags.fetch_and(!BUSY, Ordering::AcqRel);
        self.pump();
    }

    /// `REDIRECT`: remember where, strip credentials
    /// when leaving the origin.
    fn on_redirect(&self, next: Option<Uri>) {
        if let Some(origin) = &self.strip_origin {
            origin.on_redirect(&self.gate, next.as_ref());
        }
        if let Some(r) = &self.redirected {
            *crate::util::lock(r) = next;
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
        rt::os_callback(|| drop(ctx));
        return;
    }
    // SAFETY: the lend is live until HANDLE_CLOSING.
    let ctx = unsafe { ffi::borrow::<Transfer>(context) };
    let handled = rt::os_callback(|| match status {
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
        rt::os_callback(|| ctx.fail(NetError::io("WinHTTP callback panicked")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
