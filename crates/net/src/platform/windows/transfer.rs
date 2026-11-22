//! One async `WinHTTP` request: send → headers → body reads, with pause/resume
//! and cancellation wired to [`BodyControl`].
//!
//! Ownership: the request handle's context value is one lent `Arc<Transfer>`,
//! reclaimed only in `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`. Everything the
//! OS may still touch (request body, read buffer) lives in the context, so it
//! outlives every in-flight operation. The body control holds only a `Weak`.
//!
//! Reads ([`crate::util::read_len`]): `WinHttpQueryDataAvailable` completes
//! once bytes have arrived, then `WinHttpReadData` takes exactly those,
//! bounded by the consumer's backpressure room. A flushed event / line /
//! chunk is delivered at once, whatever the content type, and a quiet stream
//! holds no read buffer (the buffer is allocated to the arrived size and
//! handed over whole). One exception: bytes a declared `Content-Length` still
//! owes are read directly, up to [`BULK_READ`] ([`BULK_READ_TLS`]) at a time,
//! with no query, so a body costs one call per chunk instead of two (4 MB
//! bodies used ~2.7x the CPU of a synchronous client before). Being owed
//! does not make a read return promptly: a read that waits to fill its
//! buffer still waits on a server that pauses mid-body. Where `WinHttpReadDataEx`
//! exists ([`ffi::reads_partial`]) a read completes with what has arrived, so
//! every owed byte goes direct: a small response costs one call less
//! (measured: sequential requests -8% cycles, +9% req/s; TLS 4 MB +64%
//! throughput), and a body that trickles or stalls still delivers each piece
//! (and keeps pushing the idle deadline back). `WinHttpReadData` waits to
//! fill its buffer instead, so before Server 2022 only reads of more than
//! [`QUERY_RELEASE`] owed bytes go direct.
//!
//! Plaintext bulk is bounded by `WinHTTP` itself: it releases ~8 KiB per
//! query (its own receive buffer), and a filling read asking for more than
//! arrived waits (measured: NDJSON lines then lag 250-440 ms), so undeclared
//! bodies keep the query. In a bulk burst both calls complete
//! inline; appending those reads to one buffer handed over per burst was
//! measured too (13x fewer chunks, plaintext +4%, TLS -7%, SSE -10%) and is
//! not done.
//!
//! Deadlines: the transfer owns both phases with one `rt` timer
//! ([`Deadline`]), because `WinHTTP`'s own timers do not hold:
//! - Connect (resolve, proxy, TCP, TLS, a free connection: everything before
//!   the request head is written). `WinHTTP` can accept a request that met a
//!   kept-alive connection the server was closing and then never report on
//!   it (measured: about 1 in 4,000 sends landing on the server's close, no
//!   notification of any kind for 90 s, whatever `WinHTTP`'s own timeouts;
//!   reproduced without this crate). Armed when `WinHttpSendRequest` returns
//!   unless the head is already written (a reused connection writes inline,
//!   so no timer). Expiry fails with `Timeout { Connect }`: `WinHTTP`'s
//!   silence does not prove the request never reached the server, so it is
//!   not resent ([`policy::resend`] is about observed closes).
//! - Idle. `WinHTTP` checks its receive timeouts on a coarse internal tick
//!   (measured on loopback: any timeout up to 4 s fires after 4 s, 5 s after
//!   8 s). Armed when the request head is written (`REQUEST_SENT`), pushed
//!   back by each issued read, dropped while the consumer holds the body
//!   paused (no network wait is outstanding) and at the end. No idle
//!   timeout, no timer from there. The request body counts as one write,
//!   as with `WinHTTP`'s own timeouts (measured: a steady upload longer than
//!   the idle timeout fails either way): `WinHTTP` reports no upload
//!   progress (the body's `REQUEST_SENT` and `SENDREQUEST_COMPLETE` both
//!   wait for the response).
//!
//! Reads are owned by a [`Claim`]: proof of holding [`BUSY`], minted when
//! the pump wins it, lent to `WinHTTP` with the query / read, minted again by
//! that operation's completion, and ended by releasing `BUSY` or by the
//! transfer's end. Issuing a read or touching the read buffer without one
//! does not compile, so the buffer needs no lock: the hot path per body
//! chunk is atomics only (flow, phase, `BUSY`).

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use http::Uri;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::dial::{self, Admit, Ended};
use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Session, Strip, open_request};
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
/// A query / read owns the buffer (in flight, or its completion is being
/// handled): held by exactly one [`Claim`].
const BUSY: u8 = 1 << 3;
/// The request opened a connection (`CONNECTED_TO_SERVER`); without it,
/// `WinHTTP` reused a kept-alive one.
const FRESH: u8 = 1 << 4;
/// The request head is written (`REQUEST_SENT`): the connect phase is over.
const SENT: u8 = 1 << 5;
/// The first HTTP/3 request to a cold origin ([`super::dial`]): its connection
/// releases the requests held for it.
const PILOT: u8 = 1 << 6;
/// Sent to a warm origin: a fresh connection cools it.
const WARM: u8 = 1 << 7;

/// What `WinHTTP` releases per `WinHttpQueryDataAvailable` (its receive buffer).
const QUERY_RELEASE: usize = 8 * 1024;
/// Largest direct read of a declared body, plaintext / TLS. Measured on 4 MB
/// bodies (vs the query-only rule): plaintext 64 KiB 1.6x the throughput at
/// half the CPU; TLS keeps its throughput up to 32 KiB (-14% CPU) and loses
/// a quarter at 64 KiB, where `WinHTTP` stops decrypting ahead of our reads.
const BULK_READ: usize = 64 * 1024;
const BULK_READ_TLS: usize = 32 * 1024;
/// [`Transfer::left`] for a body without a declared length.
const UNKNOWN: u64 = u64::MAX;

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
    strip: Option<Strip>,
    /// The last URL `WinHTTP` redirected to (it follows natively).
    redirected: Option<Mutex<Option<Uri>>>,
    body_tx: ChunkSender,
    /// The read buffer, reachable only through a [`Claim`].
    buf: ReadBuf,
    flags: AtomicU8,
    /// Declared body bytes still to read, or [`UNKNOWN`].
    left: AtomicU64,
    /// A `HEAD` request: a `Content-Length` describes a body that never comes.
    head: bool,
    /// The response head of a small declared body, held until its bytes are
    /// read so the consumer wakes once for the whole response.
    held: Mutex<Option<(Head, HeadInfo)>>,
    /// Pending [`Transfer::pump`] requests (trampoline: one pumper at a time).
    pumps: AtomicUsize,
    /// The request again, until a response byte arrives ([`policy::resend`]).
    resend: Mutex<Option<Resend>>,
    /// [`crate::Timeouts::connect`], resolved.
    connect: Duration,
    /// [`crate::Timeouts::idle`].
    idle: Option<Duration>,
    deadline: Deadline,
    /// Its origin's dial key ([`super::dial`]), when it tries HTTP/3.
    dial: Option<u64>,
}

/// What a resend needs; `attempt` counts the sends so far.
struct Resend {
    req: Prepared,
    options: Arc<ClientOptions>,
    attempt: u8,
}

/// The current phase's deadline (connect until [`SENT`], then idle), with
/// the phase it was armed for: an expiry is reported against that phase,
/// whatever moved on since. The timer holds only a `Weak` to the transfer,
/// so it never keeps one alive.
struct Deadline {
    sleep: Mutex<Option<(rt::Sleep, u8)>>,
    waker: Waker,
}

impl Deadline {
    /// A timer for `at`, registered to wake [`Transfer::on_deadline`];
    /// `None` when `at` has passed already (nothing would wake then).
    fn register(&self, at: Instant) -> Option<rt::Sleep> {
        let mut sleep = rt::sleep_until(at);
        // Pending (the deadline is ahead): the poll registers it.
        let pending = Pin::new(&mut sleep)
            .poll(&mut Context::from_waker(&self.waker))
            .is_pending();
        pending.then_some(sleep)
    }
}

/// The timeout a deadline armed for `phase` (`0` / [`SENT`]) reports.
fn expired(phase: u8) -> NetError {
    NetError::timeout(if phase & SENT == 0 {
        TimeoutPhase::Connect
    } else {
        TimeoutPhase::Idle
    })
}

struct DeadlineWake(Weak<Transfer>);

impl Wake for DeadlineWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.on_deadline();
        }
    }
}

/// [`Transfer::buf`]: no lock, because only the holder of the transfer's one
/// [`Claim`] reaches it.
struct ReadBuf(UnsafeCell<BytesMut>);

// SAFETY: the buffer is touched only through `Claim::prepare` / `Claim::take`,
// and at most one claim per transfer exists at a time (see `Claim`). Its
// hand-offs are ordered: lend → completion by `WinHTTP`'s own hand-off of the
// operation (the edge it relies on to fill the buffer), free → next claim by
// `BUSY` (Release / Acquire).
unsafe impl Sync for ReadBuf {}

/// Proof of holding [`BUSY`] for one transfer: the only way to issue a query
/// or read, or to touch its buffer. Minted by [`Transfer::claim`], lent to
/// `WinHTTP` with the operation ([`Claim::lend`]) and minted again by that
/// operation's completion ([`Claim::resume`]); it ends by [`Claim::free`] or
/// with the transfer ([`Claim::finish`], [`Claim::fail`]: `BUSY` then stays
/// set for good). Every exit consumes it.
#[must_use]
struct Claim<'t>(&'t Transfer);

impl<'t> Claim<'t> {
    /// The claim lent with the operation this notification completes.
    ///
    /// # Safety
    /// Only for `DATA_AVAILABLE` / `READ_COMPLETE` of `ctx`'s request handle
    /// (before its `HANDLE_CLOSING`): each completes exactly one query /
    /// read, and those are issued only through [`Claim::lend`].
    unsafe fn resume(ctx: &'t Transfer) -> Self {
        Self(ctx)
    }

    /// Hand the claim to `WinHTTP` with the operation about to be issued:
    /// its completion owns it from here, possibly inline on this thread.
    fn lend(self) -> &'t Transfer {
        self.0
    }

    /// Clear [`BUSY`]: the next read may be claimed.
    fn free(self) -> &'t Transfer {
        self.0.flags.fetch_and(!BUSY, Ordering::Release);
        self.0
    }

    fn finish(self) {
        self.0.finish();
    }

    fn fail(self, err: NetError) {
        self.0.fail(err);
    }

    /// A fresh buffer of `len` bytes for the next read: its spare capacity.
    fn prepare(&mut self, len: usize) -> *mut u8 {
        // SAFETY: this claim is the buffer's only accessor (see `ReadBuf`);
        // the `&mut` ends with this call.
        let buf = unsafe { &mut *self.0.buf.0.get() };
        *buf = BytesMut::with_capacity(len);
        buf.spare_capacity_mut().as_mut_ptr().cast()
    }

    /// The `n` bytes the completed read wrote.
    fn take(&mut self, n: usize) -> Bytes {
        // SAFETY: as in `prepare`; `WinHTTP` is done with the buffer.
        let buf = unsafe { &mut *self.0.buf.0.get() };
        let n = n.min(buf.capacity());
        // SAFETY: WinHTTP initialised `n` bytes of the spare capacity lent
        // by `read` (the buffer was empty then).
        unsafe { buf.set_len(n) };
        let full = std::mem::take(buf);
        // A bulk read cut short (the body's end) keeps no idle capacity;
        // chunks under the coalescing size are copied by the core anyway.
        if n >= crate::reactor::COALESCE_MAX && n * 2 < full.capacity() {
            Bytes::copy_from_slice(&full)
        } else {
            full.freeze()
        }
    }

    /// `WinHttpQueryDataAvailable`: `DATA_AVAILABLE` once bytes have arrived.
    fn query(self) {
        let t = self.lend();
        let rc = t.gate.call(|h| {
            // SAFETY: valid request handle; the count arrives with DATA_AVAILABLE.
            ffi::pending(unsafe { wh::WinHttpQueryDataAvailable(h, ptr::null_mut()) })
        });
        if let Some(Err(code)) = rc {
            t.fail(ffi::map_error("WinHttpQueryDataAvailable", code));
        }
    }

    /// `DATA_AVAILABLE`: read what arrived, within the room.
    fn on_available(self, arrived: usize) {
        if arrived == 0 {
            return self.finish();
        }
        let len = crate::util::read_len(arrived, self.0.body_tx.room());
        self.read(len);
    }

    /// `WinHttpReadData` of `len` bytes: bytes that arrived or are owed by
    /// the declared length, so it never waits on a quiet stream.
    fn read(mut self, len: usize) {
        let dst = self.prepare(len);
        let t = self.lend();
        let rc = t.gate.call(|h| {
            // SAFETY: `dst` has `len` spare bytes in the lent context's
            // buffer, untouched until this read's completion (which owns the
            // claim) or HANDLE_CLOSING. `len` ≤ the DWORD `arrived`, or ≤
            // the bytes the declared length still owes: the read never waits
            // on bytes that may not come.
            unsafe { ffi::read_data(h, dst, len as u32) }
        });
        if let Some(Err(code)) = rc {
            t.fail(ffi::map_error("WinHttpReadData", code));
        }
    }

    /// `READ_COMPLETE` of `n` bytes.
    fn on_read(mut self, n: usize) {
        if n == 0 {
            return self.finish();
        }
        let chunk = self.take(n);
        let t = self.0;
        let owed = t
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |l| {
                (l != UNKNOWN).then(|| l.saturating_sub(n as u64))
            })
            .map(|l| l.saturating_sub(n as u64));
        // Sized to what arrived, so handed over whole: the core copies a
        // small chunk into its coalescing tip, a large one passes zero-copy.
        t.release();
        t.body_tx.push(chunk);
        if owed == Ok(0) {
            // The declared body is complete: no query round trip to learn so.
            return self.finish();
        }
        self.free().pump();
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
    open(session, options, req, body_tx, 1, 0)
}

/// [`start`] as send number `attempt` ([`policy::resend`]); `role` = the
/// [`PILOT`] / [`WARM`] flag a resend keeps (the first send asks the gate).
fn open(
    session: &Arc<Session>,
    options: &Arc<ClientOptions>,
    req: Prepared,
    body_tx: ChunkSender,
    attempt: u8,
    role: u8,
) -> Result<(), NetError> {
    let dial = (req.h3 && session.h3)
        .then(|| dial::origin_key(&req.uri))
        .flatten();
    if req
        .body
        .as_ref()
        .is_some_and(|b| u32::try_from(b.len()).is_err())
    {
        return Err(NetError::Invalid(
            "request body of 4 GiB or more is not supported by WinHTTP".into(),
        ));
    }
    let opened = open_request(session, &req, options)?;
    // `REDIRECT` reports the effective URL (and strips credentials).
    let follows = req.redirects.follows();
    let mut flags = if follows {
        FLAGS | wh::WINHTTP_CALLBACK_FLAG_REDIRECT
    } else {
        FLAGS
    };
    // A request body delays `REQUEST_SENT` until the response: such a pilot
    // opens its dial when the connection is ready to send instead.
    if dial.is_some() && req.body.is_some() {
        flags |= wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST;
    }
    // Callback first: a close before the context is set reports context 0 (ignored).
    ffi::set_callback(opened.request.raw(), callback, flags)?;
    let Opened {
        connect,
        request,
        strip,
    } = opened;

    let timeouts = req.timeouts;
    let ctx = Arc::new_cyclic(|weak| Transfer {
        gate: Gate::new(request),
        session: (connect, Arc::clone(session)),
        secure: req.uri.scheme() == Some(&http::uri::Scheme::HTTPS),
        body: req.body.clone(),
        strip,
        redirected: follows.then(Mutex::default),
        body_tx,
        buf: ReadBuf(UnsafeCell::new(BytesMut::new())),
        flags: AtomicU8::new(role),
        left: AtomicU64::new(UNKNOWN),
        head: req.method == http::Method::HEAD,
        held: Mutex::new(None),
        pumps: AtomicUsize::new(0),
        resend: Mutex::new((attempt <= policy::MAX_RESENDS).then(|| Resend {
            req,
            options: Arc::clone(options),
            attempt,
        })),
        connect: timeouts.connect,
        idle: timeouts.idle,
        deadline: Deadline {
            sleep: Mutex::new(None),
            waker: Waker::from(Arc::new(DeadlineWake(Weak::clone(weak)))),
        },
        dial,
    });
    #[cfg(test)]
    super::LIVE_TRANSFERS.fetch_add(1, Ordering::SeqCst);

    if let Err(err) = ffi::set_context(ctx.gate.raw(), &ctx) {
        ctx.gate.close();
        return Err(err);
    }
    // From here on every exit path goes through `gate.close()` → HANDLE_CLOSING.
    ctx.body_tx
        .set_control(Arc::new(Control(Arc::downgrade(&ctx))));

    if let Some(origin) = dial.filter(|_| attempt == 1) {
        let role = match session.dials.enter(origin, &ctx) {
            Admit::Held => {
                // Cancelled before it queued: its `fail` found nothing to
                // withdraw, so it leaves the queue here.
                if ctx.flags.load(Ordering::Acquire) & DONE != 0 {
                    session.dials.withdraw(origin, &ctx);
                }
                return Ok(());
            }
            Admit::Pilot => PILOT,
            Admit::Warm => WARM,
            Admit::Free => 0,
        };
        // Cancelled already (inside `set_control`, or since): a pilot ends
        // the dial it just opened.
        if ctx.flags.fetch_or(role, Ordering::AcqRel) & DONE != 0 {
            ctx.end_dial(None);
        }
    }
    ctx.send();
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
            self.disarm();
        }
        won
    }

    /// Set the deadline of `phase` (`0` connect, [`SENT`] idle) `after` from
    /// now (`None`: no timer); a stale phase is ignored. Pushing it back
    /// is a store; the timer re-checks when its old deadline passes. Under
    /// the slot lock, so a phase change ([`SENT`]) seen by one caller is
    /// seen by the next.
    fn arm(&self, phase: u8, after: Option<Duration>) {
        let passed = {
            let mut slot = crate::util::lock(&self.deadline.sleep);
            let f = self.flags.load(Ordering::Acquire);
            if f & DONE != 0 || f & SENT != phase {
                return;
            }
            // No limit, or one past what `Instant` can hold (the same).
            let Some(at) = after.and_then(|after| Instant::now().checked_add(after)) else {
                *slot = None;
                return;
            };
            match &mut *slot {
                Some((sleep, armed)) if !sleep.is_elapsed() => {
                    sleep.reset(at);
                    *armed = phase;
                    false
                }
                // None, or fired (no longer registered).
                _ => {
                    *slot = self.deadline.register(at).map(|s| (s, phase));
                    slot.is_none()
                }
            }
        };
        // A zero budget: no timer would ever fire for it.
        if passed {
            self.fail(expired(phase));
        }
    }

    /// `WinHttpSendRequest` returned: the connect phase runs until the
    /// head is written (already, for a reused connection: no timer).
    /// `WinHttpSendRequest` (held requests: when their dial releases them).
    fn send(self: &Arc<Self>) {
        if self.flags.load(Ordering::Acquire) & DONE != 0 {
            return;
        }
        let (body_ptr, body_len) = self.body.as_ref().map_or((ptr::null(), 0), |b| {
            // `open` refused bodies of 4 GiB or more.
            (b.as_ptr().cast::<c_void>(), b.len() as u32)
        });
        let lent = Arc::as_ptr(self) as usize;
        let sent = self.gate.call(|h| {
            // SAFETY: valid request; `body` lives in the lent context until
            // HANDLE_CLOSING; headers were added up front.
            ffi::pending(unsafe {
                wh::WinHttpSendRequest(h, ptr::null(), 0, body_ptr, body_len, body_len, lent)
            })
        });
        match sent {
            Some(Err(code)) => self.fail(ffi::map_error("WinHttpSendRequest", code)),
            _ => self.arm_connect(),
        }
    }

    fn arm_connect(&self) {
        self.arm(0, Some(self.connect));
    }

    /// (Re)start the idle deadline: a network wait begins now.
    fn arm_idle(&self) {
        self.arm(SENT, self.idle);
    }

    /// The request head is written: idle replaces connect, and the
    /// origin's dial (if this request reports to one) has a connection.
    fn on_sent(&self) {
        if self.flags.fetch_or(SENT, Ordering::AcqRel) & SENT == 0 {
            self.arm_idle();
            self.open_dial();
        }
    }

    /// The connection is chosen: a pilot sends the requests held for it.
    /// A transfer already over (cancelled, its dial handed on) says nothing.
    fn open_dial(&self) {
        let (Some(origin), PILOT) = (
            self.dial,
            self.flags.load(Ordering::Acquire) & (PILOT | DONE),
        ) else {
            return;
        };
        let Some(Some(protocol)) = self.gate.call(ffi::protocol_used) else {
            return;
        };
        // Claim the pilot's part: a racing end, or a later one, must not
        // touch this dial again (or a newer one).
        if !self.claim_pilot() {
            return;
        }
        let quic = protocol & wh::WINHTTP_PROTOCOL_FLAG_HTTP3 != 0;
        for t in self.session.1.dials.opened(origin, protocol) {
            if quic {
                t.flags.fetch_or(WARM, Ordering::AcqRel);
            } else {
                // TCP answered: the waiters follow it there, without HTTP/3
                // (a resend too).
                t.gate.call(|h| {
                    ffi::set_option(
                        h,
                        wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL,
                        &wh::WINHTTP_PROTOCOL_FLAG_HTTP2,
                    )
                });
                if let Some(again) = crate::util::lock(&t.resend).as_mut() {
                    again.req.h3 = false;
                }
            }
            t.send();
        }
    }

    /// Take the [`PILOT`] role: `true` once, for whoever acts on the dial.
    fn claim_pilot(&self) -> bool {
        self.flags.fetch_and(!PILOT, Ordering::AcqRel) & PILOT != 0
    }

    /// `CONNECTED_TO_SERVER`: a request to a warm origin found no pooled
    /// connection, so the origin is cold again.
    fn on_connected(&self) {
        if self.flags.fetch_or(FRESH, Ordering::AcqRel) & WARM != 0
            && let Some(origin) = self.dial
        {
            self.session.1.dials.cooled(origin);
        }
    }

    /// The transfer is over: a pilot whose head never went out ends its
    /// dial (`failed` = its error); a request still held leaves the queue.
    fn end_dial(&self, failed: Option<&NetError>) {
        let Some(origin) = self.dial else { return };
        let dials = &self.session.1.dials;
        if !self.claim_pilot() {
            if self.flags.load(Ordering::Acquire) & SENT == 0 {
                dials.withdraw(origin, self);
            }
            return;
        }
        let mut failed = failed.filter(|_| self.flags.load(Ordering::Acquire) & SENT == 0);
        // Hand the origin on, iteratively: a next pilot that ended (since
        // it was queued) passes it to the one after.
        loop {
            match dials.ended(origin, failed) {
                Ended::None => return,
                Ended::Fail(waiting) => {
                    if let Some(err) = failed {
                        for t in waiting {
                            t.fail(err.clone());
                        }
                    }
                    return;
                }
                Ended::Pilot(t) => {
                    if t.flags.fetch_or(PILOT, Ordering::AcqRel) & DONE == 0 {
                        return t.send();
                    }
                    // Ended meanwhile; whoever takes its role hands it on.
                    if !t.claim_pilot() {
                        return;
                    }
                    failed = None;
                }
            }
        }
    }

    /// No network wait outstanding (paused, or done): no timer.
    fn disarm(&self) {
        drop(crate::util::lock(&self.deadline.sleep).take());
    }

    /// The timer fired: fail if the deadline really passed (it may have
    /// been pushed back since; then the poll re-registers it).
    fn on_deadline(&self) {
        let phase = crate::util::lock(&self.deadline.sleep)
            .as_mut()
            .and_then(|(sleep, phase)| {
                let mut cx = Context::from_waker(&self.deadline.waker);
                Pin::new(sleep).poll(&mut cx).is_ready().then_some(*phase)
            });
        if let Some(phase) = phase {
            self.fail(expired(phase));
        }
    }

    /// Terminal failure. Closing the request handle cancels any in-flight
    /// `WinHTTP` operation; `HANDLE_CLOSING` frees the context.
    fn fail(&self, err: NetError) {
        if self.mark_done() {
            // A held head was a real response: the error belongs to its body.
            self.release();
            self.end_dial(Some(&err));
            self.body_tx.fail(err);
            self.gate.close();
        }
    }

    /// Deliver a [`Transfer::held`] head (before any body byte or end).
    fn release(&self) {
        // Taken in its own statement: the lock is not held through the wake.
        let held = crate::util::lock(&self.held).take();
        if let Some((head, info)) = held {
            self.body_tx.respond_with(head, info);
        }
    }

    fn finish(&self) {
        if self.mark_done() {
            self.release();
            self.body_tx.close();
            self.gate.close();
            self.end_dial(None);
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
        // Taken in its own statement: the lock is not held through the
        // close and reopen below.
        let again = policy::resend(reused, lost)
            .then(|| crate::util::lock(&self.resend).take())
            .flatten();
        if let Some(again) = again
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
            let role = self.flags.load(Ordering::Acquire) & (PILOT | WARM);
            if let Err(err) = open(
                &self.session.1,
                &options,
                req,
                tx.clone(),
                attempt + 1,
                role,
            ) {
                self.end_dial(Some(&err));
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
        // Implies the head went out, should REQUEST_SENT not be reported.
        self.on_sent();
        if let Err(err) = self.gate.receive_response() {
            self.fail(err);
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
        let declared = self.declared(&head);
        self.left.store(declared, Ordering::Relaxed);
        let info = HeadInfo {
            url,
            decoded: false,
        };
        // A small declared body arrives with its head: deliver both at once.
        if (1..=QUERY_RELEASE as u64).contains(&declared) {
            *crate::util::lock(&self.held) = Some((head, info));
        } else {
            self.body_tx.respond_with(head, info);
        }
        self.flags.fetch_or(READING, Ordering::AcqRel);
        self.pump();
    }

    /// Bytes the response still owes us, when that is known up front (the
    /// same rule the body is checked against, [`crate::reactor::expected_len`]).
    fn declared(&self, head: &Head) -> u64 {
        if self.head {
            return UNKNOWN;
        }
        crate::reactor::expected_len(head.status, &head.headers).unwrap_or(UNKNOWN)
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
        let Some(claim) = self.claim() else { return };
        // Bytes owed by a declared length: ask for them directly.
        let owed = usize::try_from(self.left.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
        let bulk = if self.secure {
            BULK_READ_TLS
        } else {
            BULK_READ
        };
        let direct = owed.min(bulk).min(self.body_tx.room());
        // A filling read only for more than a query would release.
        let least = if ffi::reads_partial() {
            0
        } else {
            QUERY_RELEASE
        };
        if owed != usize::MAX && direct > least {
            claim.read(direct);
        } else {
            claim.query();
        }
    }

    /// Win [`BUSY`] when reading is allowed; the network wait starts now.
    fn claim(&self) -> Option<Claim<'_>> {
        let won = self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                (f & (READING | DONE | PAUSED | BUSY) == READING).then_some(f | BUSY)
            });
        match won {
            Ok(_) => {
                self.arm_idle();
                Some(Claim(self))
            }
            // Paused or done with nothing in flight: no network wait. Only
            // the pumper sets BUSY, so this cannot race a new read.
            Err(f) if f & (READING | BUSY) == READING => {
                self.disarm();
                None
            }
            Err(_) => None,
        }
    }

    /// `REDIRECT`: remember where, strip credentials
    /// when leaving the origin.
    fn on_redirect(&self, next: Option<Uri>) {
        // A response arrived: no resending from here.
        drop(crate::util::lock(&self.resend).take());
        if let Some(strip) = &self.strip
            && let Err(err) = strip.on_redirect(&self.gate, next.as_ref())
        {
            return self.fail(err);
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
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_SENT => ctx.on_sent(),
        wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST => ctx.open_dial(),
        wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER => ctx.on_connected(),
        wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => ctx.on_send_complete(),
        wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => ctx.on_headers(),
        wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE => {
            // SAFETY: DATA_AVAILABLE completes the query its claim was lent with.
            let claim = unsafe { Claim::resume(&ctx) };
            if info.is_null() {
                claim.fail(NetError::backend("WinHTTP", 0, "no byte count"));
            } else {
                // SAFETY: DATA_AVAILABLE passes a DWORD byte count.
                claim.on_available(unsafe { info.cast::<u32>().read_unaligned() } as usize);
            }
        }
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
            // SAFETY: READ_COMPLETE completes the read its claim was lent with.
            unsafe { Claim::resume(&ctx) }.on_read(info_len as usize);
        }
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
    if handled.is_none() {
        // A waker (or waiter) panicked: end the transfer, contained again.
        rt::os_callback(|| ctx.fail(NetError::io("WinHTTP callback panicked")));
    }
}
