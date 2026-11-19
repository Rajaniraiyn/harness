//! One async `WinHTTP` request: send → headers → body reads, with pause/resume
//! and cancellation wired to [`BodyControl`].
//!
//! Ownership: the request handle's context value is one lent `Arc<Transfer>`,
//! reclaimed only in `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`. Everything the
//! OS may still touch (request body, read buffer) lives in the context, so it
//! outlives every in-flight operation. The body control holds only a `Weak`.
//!
//! Reads, one rule for every body ([`crate::util::read_len`]):
//! `WinHttpQueryDataAvailable` completes once bytes have arrived, then
//! `WinHttpReadData` takes exactly those, bounded by the consumer's
//! backpressure room. A flushed event / line / chunk is delivered at once,
//! whatever the content type, and a quiet stream holds no read buffer (the
//! buffer is allocated to the arrived size and handed over whole).
//!
//! Plaintext bulk is bounded by `WinHTTP` itself: it releases ~8 KiB per
//! query (its own receive buffer), and a read asking for more than arrived
//! waits to fill (measured: NDJSON lines then lag 250-440 ms), so faster
//! reads would cost streaming latency. In a bulk burst both calls complete
//! inline; appending those reads to one buffer handed over per burst was
//! measured too (13x fewer chunks, plaintext +4%, TLS -7%, SSE -10%) and is
//! not done.
//!
//! Idle timeout: `WinHTTP` checks its receive timeouts on a coarse internal
//! tick (measured on loopback: any timeout up to 4 s fires after 4 s, 5 s
//! after 8 s), so the transfer owns every receive wait with one `rt` timer
//! ([`Idle`]): armed when the request head is written (`REQUEST_SENT`),
//! pushed back by each issued read, dropped while the consumer holds the
//! body paused (no network wait is outstanding) and at the end. No idle
//! timeout, no timer. The request body counts as one write, as with
//! `WinHTTP`'s own timeouts (measured: a steady upload longer than the idle
//! timeout fails either way): `WinHTTP` reports no upload progress (the
//! body's `REQUEST_SENT` and `SENDREQUEST_COMPLETE` both wait for the
//! response).
//!
//! Hot path per body chunk: one uncontended lock on the read buffer when the
//! read is issued and one when it completes; flow and phase are atomics.

use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Origin, Session, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::options::ClientOptions;
use crate::platform::Prepared;
use crate::policy;
use crate::reactor::{BodyControl, ChunkSender, HeadInfo};
use crate::response::Head;

const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    // Half of WINHTTP_CALLBACK_FLAG_SEND_REQUEST (not in windows-sys):
    // notification flags equal their status values.
    | wh::WINHTTP_CALLBACK_STATUS_REQUEST_SENT
    // Half of WINHTTP_CALLBACK_FLAG_CONNECT_TO_SERVER: a new connection.
    | wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_DATA_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// [`Transfer::flags`]: headers delivered, body reads may be issued.
const READING: u8 = 1;
/// Terminal: finished, failed or cancelled.
const DONE: u8 = 1 << 1;
/// Consumer asked us to stop reading (level from the core).
const PAUSED: u8 = 1 << 2;
/// A query / read owns the buffer (in flight, or its completion is being handled).
const BUSY: u8 = 1 << 3;
/// The request opened a connection (`CONNECTED_TO_SERVER`); without it,
/// `WinHTTP` reused a kept-alive one.
const FRESH: u8 = 1 << 4;

pub(super) struct Transfer {
    /// Request handle (closed once, via the gate).
    gate: Gate,
    /// Connect + session handles, dropped after the request handle is gone.
    session: (ffi::Handle, Arc<Session>),
    /// Request body — referenced by `WinHTTP` until the send completes.
    body: Option<Bytes>,
    /// `https` request (the TLS part of [`ffi::connected`]).
    secure: bool,
    /// Strip credentials on redirects that leave this origin.
    strip_origin: Option<Origin>,
    /// The last URL `WinHTTP` redirected to (it follows natively).
    redirected: Option<Mutex<Option<Uri>>>,
    body_tx: ChunkSender,
    /// Exclusively owned by whoever set [`BUSY`]; the mutex only makes that
    /// hand-off safe Rust (it is never contended).
    buf: Mutex<BytesMut>,
    flags: AtomicU8,
    /// Pending [`Transfer::pump`] requests (trampoline: one pumper at a time).
    pumps: AtomicUsize,
    /// The request again, until a response byte arrives ([`policy::resend`]).
    resend: Mutex<Option<Resend>>,
    idle: Option<Idle>,
}

/// What a resend needs; `attempt` counts the sends so far.
struct Resend {
    req: Prepared,
    options: Arc<ClientOptions>,
    attempt: u8,
}

/// The idle deadline ([`crate::Timeouts::idle`]). The timer holds only a
/// `Weak` to the transfer, so it never keeps one alive.
struct Idle {
    after: Duration,
    sleep: Mutex<Option<rt::Sleep>>,
    waker: Waker,
}

impl Idle {
    /// A timer for `at`, registered to wake [`Transfer::on_idle_timer`].
    fn register(&self, at: Instant) -> rt::Sleep {
        let mut sleep = rt::sleep_until(at);
        // Pending (the deadline is ahead): the poll registers it.
        let _ = Pin::new(&mut sleep).poll(&mut Context::from_waker(&self.waker));
        sleep
    }
}

struct IdleWake(Weak<Transfer>);

impl Wake for IdleWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.on_idle_timer();
        }
    }
}

/// Start a request. Errors before the OS owns the context are returned
/// directly; later ones arrive through `body_tx`.
pub(super) fn start(
    session: &Arc<Session>,
    options: &Arc<ClientOptions>,
    req: Prepared,
    body_tx: ChunkSender,
) -> Result<(), NetError> {
    open(session, options, req, body_tx, 1)
}

/// [`start`] as send number `attempt` ([`policy::resend`]).
fn open(
    session: &Arc<Session>,
    options: &Arc<ClientOptions>,
    req: Prepared,
    body_tx: ChunkSender,
    attempt: u8,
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

    let idle = req.timeouts.idle;
    let ctx = Arc::new_cyclic(|weak| Transfer {
        gate: Gate::new(request),
        session: (connect, Arc::clone(session)),
        secure: req.uri.scheme() == Some(&http::uri::Scheme::HTTPS),
        body: req.body.clone(),
        strip_origin,
        redirected: follows.then(Mutex::default),
        body_tx,
        buf: Mutex::new(BytesMut::new()),
        flags: AtomicU8::new(0),
        pumps: AtomicUsize::new(0),
        resend: Mutex::new((attempt <= policy::MAX_RESENDS).then(|| Resend {
            req,
            options: Arc::clone(options),
            attempt,
        })),
        idle: idle.map(|after| Idle {
            after,
            sleep: Mutex::new(None),
            waker: Waker::from(Arc::new(IdleWake(Weak::clone(weak)))),
        }),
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
        let won = self.flags.fetch_or(DONE, Ordering::AcqRel) & DONE == 0;
        if won {
            self.disarm_idle();
        }
        won
    }

    /// (Re)start the idle deadline: a network wait begins now. Pushing it
    /// back is a store; the timer re-checks when its old deadline passes.
    fn arm_idle(&self) {
        let Some(idle) = &self.idle else { return };
        if self.flags.load(Ordering::Acquire) & DONE != 0 {
            return;
        }
        let at = Instant::now() + idle.after;
        let mut slot = crate::util::lock(&idle.sleep);
        match &mut *slot {
            Some(sleep) if !sleep.is_elapsed() => sleep.reset(at),
            // None, or fired (no longer registered).
            _ => *slot = Some(idle.register(at)),
        }
    }

    /// No network wait outstanding (paused, or done): no timer.
    fn disarm_idle(&self) {
        if let Some(idle) = &self.idle {
            drop(crate::util::lock(&idle.sleep).take());
        }
    }

    /// The idle timer fired: fail if the deadline really passed (it may
    /// have been pushed back since; then the poll re-registers it).
    fn on_idle_timer(&self) {
        let Some(idle) = &self.idle else { return };
        let expired = crate::util::lock(&idle.sleep)
            .as_mut()
            .is_some_and(|sleep| {
                Pin::new(sleep)
                    .poll(&mut Context::from_waker(&idle.waker))
                    .is_ready()
            });
        if expired {
            self.fail(NetError::timeout(TimeoutPhase::Idle));
        }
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
        let reused = self.flags.load(Ordering::Acquire) & FRESH == 0;
        // How a connection closed / reset before the response head shows
        // (measured on loopback and in the soak; OPERATION_CANCELLED is
        // WinHTTP aborting requests queued on the dying connection: our own
        // cancel marks the transfer done first, so it never resends).
        let lost = matches!(
            code,
            wh::ERROR_WINHTTP_CONNECTION_ERROR
                | wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
                | wh::ERROR_WINHTTP_OPERATION_CANCELLED
        );
        if policy::resend(reused, lost)
            && let Some(again) = crate::util::lock(&self.resend).take()
            && self.mark_done()
        {
            // This attempt ends quietly; the consumer's sender moves on.
            self.gate.close();
            let tx = self.body_tx.clone();
            let Resend {
                req,
                options,
                attempt,
            } = again;
            if let Err(err) = open(&self.session.1, &options, req, tx.clone(), attempt + 1) {
                tx.fail(err);
            }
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
        drop(crate::util::lock(&self.resend).take());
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

        // WinHTTP removes `Content-Encoding` / `Content-Length` itself when
        // it decodes: the headers always describe the delivered bytes.
        self.body_tx.respond_with(
            head,
            HeadInfo {
                url,
                decoded: Some(false),
            },
        );
        self.flags.fetch_or(READING, Ordering::AcqRel);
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
        match claimed {
            Ok(_) => self.arm_idle(),
            // Paused or done with nothing in flight: no network wait. Only
            // the pumper sets BUSY, so this cannot race a new read.
            Err(f) if f & (READING | BUSY) == READING => return self.disarm_idle(),
            Err(_) => return,
        }
        let rc = self.gate.call(|h| {
            // SAFETY: valid request handle; the count arrives with DATA_AVAILABLE.
            ffi::pending(unsafe { wh::WinHttpQueryDataAvailable(h, ptr::null_mut()) })
        });
        if let Some(Err(code)) = rc {
            self.fail(ffi::map_error("WinHttpQueryDataAvailable", code));
        }
    }

    /// `DATA_AVAILABLE` ([`BUSY`] held): read what arrived, within the room.
    fn on_available(&self, arrived: usize) {
        if arrived == 0 {
            return self.finish();
        }
        let len = crate::util::read_len(arrived, self.body_tx.room());
        let dst = {
            let mut buf = crate::util::lock(&self.buf);
            *buf = BytesMut::with_capacity(len);
            buf.spare_capacity_mut().as_mut_ptr()
        };
        let rc = self.gate.call(|h| {
            // SAFETY: `dst` has `len` spare bytes owned by this read (BUSY)
            // and lives in the lent context until READ_COMPLETE or
            // HANDLE_CLOSING. `len` ≤ the DWORD `arrived`: those bytes are
            // there, so the read completes without waiting for more.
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
        let chunk = {
            let mut buf = crate::util::lock(&self.buf);
            let n = n.min(buf.capacity());
            // SAFETY: WinHTTP initialised `n` bytes of the spare capacity
            // lent by `on_available` (the buffer was empty then).
            unsafe { buf.set_len(n) };
            std::mem::take(&mut *buf).freeze()
        };
        // Sized to what arrived, so handed over whole: the core copies a
        // small chunk into its coalescing tip, a large one passes zero-copy.
        self.body_tx.push(chunk);
        self.flags.fetch_and(!BUSY, Ordering::AcqRel);
        self.pump();
    }
    /// `REDIRECT`: remember where, strip credentials
    /// when leaving the origin.
    fn on_redirect(&self, next: Option<Uri>) {
        // A response arrived: no resending from here.
        drop(crate::util::lock(&self.resend).take());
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
        // The head is written: from here we wait to receive.
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_SENT => ctx.arm_idle(),
        wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER => {
            ctx.flags.fetch_or(FRESH, Ordering::AcqRel);
        }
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
