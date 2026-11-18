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

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Origin, Route, Session, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::options::ClientOptions;
use crate::platform::Prepared;
use crate::reactor::{BodyControl, ChunkSender};
use crate::response::Head;

const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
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

pub(super) struct Transfer {
    /// Request handle (closed once, via the gate).
    gate: Gate,
    /// Connect + session handles, dropped after the request handle is gone.
    session: (ffi::Handle, Arc<Session>),
    /// Request body — referenced by `WinHTTP` until the send completes.
    body: Option<Bytes>,
    /// Strip credentials on redirects that leave this origin.
    strip_origin: Option<Origin>,
    body_tx: ChunkSender,
    /// Exclusively owned by whoever set [`BUSY`]; the mutex only makes that
    /// hand-off safe Rust (it is never contended).
    buf: Mutex<ReadBuf>,
    flags: AtomicU8,
    /// Pending [`Transfer::pump`] requests (trampoline: one pumper at a time).
    pumps: AtomicUsize,
    /// Proxy-cache route + the request, to retry on the next hop.
    via: Option<(Via, Mutex<Option<Prepared>>)>,
}

/// The cached route a transfer follows and the hop it uses.
pub(super) struct Via {
    options: Arc<ClientOptions>,
    route: Arc<Route>,
    hop: usize,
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
    let hop = session.proxies.as_ref().and_then(|p| p.pick(&route, from));
    let Some(hop) = hop else {
        return body_tx.fail(NetError::Connect("no usable proxy route".into()));
    };
    let via = Via {
        options: Arc::clone(options),
        route,
        hop,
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
    let opened = open_request(session, &req, options, hop)?;
    // Callback first: a close before the context is set reports context 0 (ignored).
    ffi::set_callback(opened.request.raw(), callback, opened.callback_flags(FLAGS))?;
    let Opened {
        connect,
        request,
        strip_origin,
    } = opened;

    let ctx = Arc::new(Transfer {
        gate: Gate::new(request),
        session: (connect, Arc::clone(session)),
        body: req.body.clone(),
        strip_origin,
        body_tx,
        buf: Mutex::new(ReadBuf {
            buf: BytesMut::new(),
            spare: BytesMut::new(),
            len: MIN_READ,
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
    fn prepare(&mut self) -> *mut u8 {
        self.buf.clear();
        if !self.buf.try_reclaim(self.len) {
            std::mem::swap(&mut self.buf, &mut self.spare);
            self.buf.clear();
        }
        self.buf.reserve(self.len);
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

    /// A connect failure on a cached route: penalise the hop and retry on
    /// the next one (the consumer has seen nothing yet). `false` = no retry.
    fn fail_over(&self, err: &NetError) -> bool {
        let Some((via, req)) = &self.via else {
            return false;
        };
        let connect_failed = matches!(
            err,
            NetError::Connect(_)
                | NetError::Dns(_)
                | NetError::Timeout {
                    phase: TimeoutPhase::Connect
                }
        );
        let session = &self.session.1;
        let (Some(proxies), true) = (&session.proxies, connect_failed) else {
            return false;
        };
        let Some(req) = req.lock().expect("retry lock poisoned").take() else {
            return false;
        };
        if let Some(origin) = Origin::of(&req.uri) {
            proxies.failed(&origin, &via.route, via.hop);
        }
        if proxies.pick(&via.route, via.hop + 1).is_none() || !self.mark_done() {
            return false;
        }
        self.gate.close();
        let route = Arc::clone(&via.route);
        start_via(
            session,
            &via.options,
            req,
            &self.body_tx,
            route,
            via.hop + 1,
        );
        true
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
        let head = self.gate.call(|h| -> Result<(Head, bool), NetError> {
            let head = Head {
                status: ffi::query_status(h)?,
                headers: ffi::query_headers(h)?,
                version: ffi::query_version(h),
            };
            Ok((head, secure(h)))
        });
        match head {
            Some(Ok((head, secure))) => {
                if secure {
                    self.buf.lock().expect("read buffer lock poisoned").cap = MAX_TLS_READ;
                }
                self.body_tx.respond(head);
                self.flags.fetch_or(READING, Ordering::AcqRel);
                self.pump();
            }
            Some(Err(err)) => self.fail(err),
            None => {}
        }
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
        if claimed.is_err() {
            return;
        }
        let (dst, len) = {
            let mut rb = self.buf.lock().expect("read buffer lock poisoned");
            rb.issued = Instant::now();
            (rb.prepare(), rb.len)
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
        let asked = guard.len;
        let n = n.min(asked);
        guard.next_len(n, now);
        let ReadBuf { buf, spare, .. } = &mut *guard;
        // SAFETY: WinHTTP initialised `n` bytes of the spare capacity lent by
        // `issue_read` (the buffer was empty then).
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
}

/// Whether the request's connection is TLS (decides the read cap).
fn secure(request: Hinternet) -> bool {
    let mut flags = 0u32;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: valid request handle; out-pointers valid for the call.
    let ok = unsafe {
        wh::WinHttpQueryOption(
            request,
            wh::WINHTTP_OPTION_SECURITY_FLAGS,
            (&raw mut flags).cast(),
            &raw mut len,
        )
    };
    ok != 0 && flags & wh::SECURITY_FLAG_SECURE != 0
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
        drop(unsafe { ffi::reclaim::<Transfer>(context) });
        return;
    }
    // SAFETY: the lend is live until HANDLE_CLOSING.
    let ctx = unsafe { ffi::borrow::<Transfer>(context) };
    match status {
        wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => ctx.on_send_complete(),
        wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => ctx.on_headers(),
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => ctx.on_read(info_len as usize),
        wh::WINHTTP_CALLBACK_STATUS_REDIRECT => {
            if let Some(origin) = &ctx.strip_origin {
                // SAFETY: REDIRECT passes the new URL (`info_len` UTF-16 units).
                unsafe { origin.on_redirect(&ctx.gate, info.cast(), info_len) };
            }
        }
        wh::WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            // SAFETY: SECURE_FAILURE passes a DWORD of flags.
            ctx.fail(unsafe { ffi::secure_failure(info) });
        }
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            // SAFETY: REQUEST_ERROR passes a WINHTTP_ASYNC_RESULT.
            let err = unsafe { ffi::async_error(info) };
            if !ctx.fail_over(&err) {
                ctx.fail(err);
            }
        }
        _ => {}
    }
}
