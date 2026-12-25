//! One async `WinHTTP` request: send → headers → body reads, with pause /
//! resume and cancellation wired to [`BodyControl`].
//!
//! Ownership: the request handle's context value is one lent
//! `Arc<Transfer>`, reclaimed only in `HANDLE_CLOSING`. The read buffer lives
//! in the context, so it outlives every read; so does the request's body,
//! until the response head has arrived: from then on `WinHTTP` does not read
//! it (`WinHttpSendRequest`: "until the request handle is closed or the call
//! to `WinHttpReceiveResponse` has completed"). The body control holds only a
//! `Weak`.
//!
//! Reads: `WinHttpQueryDataAvailable` completes once bytes have arrived,
//! then `WinHttpReadData` takes exactly those, bounded by the consumer's
//! room ([`crate::util::read_len`]), so a flushed event / line / chunk is
//! delivered at once and a quiet stream holds no read buffer. Bytes a
//! declared `Content-Length` still owes are read directly
//! ([`logic::direct_read`]), one call per chunk instead of two.
//!
//! Deadlines: the transfer owns both phases with one `rt` timer
//! ([`Deadline`]), because `WinHTTP`'s own timers do not hold:
//! - Connect, until the request head is written (`REQUEST_SENT`). `WinHTTP`
//!   can accept a request onto a kept-alive connection the server is closing
//!   and never report on it; expiry fails with `Timeout { Connect }` and is
//!   not resent (the silence does not prove the request never left).
//! - Idle: `WinHTTP` checks its receive timeouts on a coarse ~4 s tick.
//!   Armed at `REQUEST_SENT`, pushed back by each issued read, dropped while
//!   the consumer holds the body paused and at the end.
//!
//! Reads are owned by a [`Claim`]: proof of holding [`BUSY`], minted when
//! the pump wins it, lent to `WinHTTP` with the query / read, minted again by
//! that operation's completion, and ended by releasing `BUSY` or by the
//! transfer's end. Issuing a read or touching the read buffer without one
//! does not compile, so the buffer needs no lock.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use crate::url::Url;
use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Pump};
use super::logic::{self, Admit, Ended, UNKNOWN};
use super::{Session, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::exchange::{BodyControl, COALESCE_MAX, ChunkSender, Head, HeadInfo};
use crate::http::{Method, StatusCode};
use crate::policy;
use crate::transport::Prepared;
use rt::Sleep;

/// Notifications a transfer handles.
const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_REDIRECT
    | wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    // Half of WINHTTP_CALLBACK_FLAG_SEND_REQUEST (not in windows-sys):
    // notification flags equal their status values.
    | wh::WINHTTP_CALLBACK_STATUS_REQUEST_SENT
    // Half of WINHTTP_CALLBACK_FLAG_CONNECT_TO_SERVER: a new connection.
    | wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_DATA_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_SECURE_FAILURE;

/// [`Transfer::flags`]: headers delivered, body reads may be issued.
const READING: u8 = 1;
/// Terminal: finished, failed or cancelled.
const DONE: u8 = 1 << 1;
/// The consumer asked us to stop reading (level from the core).
const PAUSED: u8 = 1 << 2;
/// A query / read owns the buffer: held by exactly one [`Claim`].
const BUSY: u8 = 1 << 3;
/// The request opened a connection (`CONNECTED_TO_SERVER`); without it,
/// `WinHTTP` reused a kept-alive one.
const FRESH: u8 = 1 << 4;
/// The request head is written (`REQUEST_SENT`): the connect phase is over.
const SENT: u8 = 1 << 5;
/// The first HTTP/3 request to a cold origin ([`logic::Dials`]): its
/// connection releases the requests held for it.
const PILOT: u8 = 1 << 6;
/// Sent to a warm origin: a fresh connection cools it.
const WARM: u8 = 1 << 7;

/// One request's context (see the module docs).
pub(super) struct Transfer {
    /// Request handle (closed once, via the gate).
    gate: Gate,
    /// Connect + session handles, dropped after the request handle is gone.
    session: (ffi::Handle, Arc<Session>),
    /// The request, until its response head arrives: `WinHTTP` reads its body
    /// till then.
    sent: Mutex<Option<Sent>>,
    /// An `https` request.
    secure: bool,
    /// The last URL `WinHTTP` redirected to (it follows natively).
    redirected: Mutex<Option<Url>>,
    body_tx: ChunkSender,
    /// The read buffer, reachable only through a [`Claim`].
    buf: ReadBuf,
    flags: AtomicU8,
    /// Declared body bytes still to read, or [`UNKNOWN`].
    left: AtomicU64,
    /// A `HEAD` request: a `Content-Length` describes a body that never comes.
    head: bool,
    /// The head of a small declared body, held until its bytes are read so
    /// the consumer wakes once for the whole response.
    held: Mutex<Option<(Head, HeadInfo)>>,
    pumps: Pump,
    /// The effective idle timeout.
    idle: Option<Duration>,
    deadline: Deadline,
    /// Its origin's dial key, when it tries HTTP/3.
    dial: Option<u64>,
}

/// A request, and which time it is sent; past [`policy::MAX_RESENDS`]: the
/// last, or it was answered (by a redirect).
struct Sent {
    req: Prepared,
    attempt: u8,
}

/// The current phase's deadline (connect until [`SENT`], then idle), with
/// the phase it was armed for: an expiry is reported against that phase.
/// The timer holds only a `Weak` to the transfer.
struct Deadline {
    sleep: Mutex<Option<(Sleep, u8)>>,
    waker: Waker,
}

impl Deadline {
    /// A timer for `at`, registered to wake [`Transfer::on_deadline`];
    /// `None` when `at` has passed already (nothing would wake then).
    fn register(&self, at: rt::Instant) -> Option<Sleep> {
        let mut sleep = rt::sleep_until(at);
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

/// The deadline's waker: a `Weak`, so the timer never keeps a transfer alive.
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

/// [`Transfer::buf`]: no lock, because only the holder of the transfer's
/// one [`Claim`] reaches it.
struct ReadBuf(UnsafeCell<BytesMut>);

// SAFETY: the buffer is touched only through `Claim::prepare` / `Claim::take`,
// and at most one claim per transfer exists at a time. Its hand-offs are
// ordered: lend → completion by WinHTTP's own hand-off of the operation,
// free → next claim by `BUSY` (Release / Acquire).
unsafe impl Sync for ReadBuf {}

/// Proof of holding [`BUSY`] for one transfer: the only way to issue a query
/// or read, or to touch its buffer. Every exit consumes it.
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
        // SAFETY: as in `prepare`; WinHTTP is done with the buffer.
        let buf = unsafe { &mut *self.0.buf.0.get() };
        let n = n.min(buf.capacity());
        // SAFETY: WinHTTP initialised `n` bytes of the spare capacity lent
        // by `read` (the buffer was empty then).
        unsafe { buf.set_len(n) };
        let full = std::mem::take(buf);
        // A bulk read cut short keeps no idle capacity; chunks under the
        // coalescing size are copied by the core anyway.
        if n >= COALESCE_MAX && n * 2 < full.capacity() {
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
            // claim) or HANDLE_CLOSING.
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
    req: Prepared,
    body_tx: ChunkSender,
) -> Result<(), NetError> {
    open(session, req, body_tx, 1, 0).map(drop)
}

/// [`start`] as send number `attempt` ([`policy::resend`]); `role` = the
/// [`PILOT`] / [`WARM`] flag a resend keeps (the first send asks the gate).
pub(super) fn open(
    session: &Arc<Session>,
    req: Prepared,
    body_tx: ChunkSender,
    attempt: u8,
    role: u8,
) -> Result<Arc<Transfer>, NetError> {
    let dial = (req.h3 && session.h3)
        .then(|| logic::origin_key(&req.url))
        .flatten();
    let body = req.body.as_ref();
    if body.is_some_and(|b| u32::try_from(b.len()).is_err()) {
        return Err(NetError::Invalid(
            "request body of 4 GiB or more is not supported by WinHTTP".into(),
        ));
    }
    // A request body delays `REQUEST_SENT` until the response: such a pilot
    // opens its dial when the connection is ready to send instead.
    let mut flags = FLAGS;
    if dial.is_some() && body.is_some() {
        flags |= wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST;
    }
    let (connect, request) = open_request(session, &req)?;
    let ctx = Arc::new_cyclic(|weak| Transfer {
        gate: Gate::new(request),
        session: (connect, Arc::clone(session)),
        secure: req.url.is_secure(),
        redirected: Mutex::default(),
        body_tx,
        buf: ReadBuf(UnsafeCell::new(BytesMut::new())),
        flags: AtomicU8::new(role),
        left: AtomicU64::new(UNKNOWN),
        head: req.method == Method::HEAD,
        held: Mutex::new(None),
        pumps: Pump::default(),
        idle: req.idle,
        sent: Mutex::new(Some(Sent { req, attempt })),
        deadline: Deadline {
            sleep: Mutex::new(None),
            waker: Waker::from(Arc::new(DeadlineWake(Weak::clone(weak)))),
        },
        dial,
    });
    ffi::attach(&ctx.gate, &ctx, flags)?;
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
                return Ok(ctx);
            }
            Admit::Pilot => PILOT,
            Admit::Warm => WARM,
            Admit::Free => 0,
        };
        // Cancelled already: a pilot ends the dial it just opened.
        if ctx.flags.fetch_or(role, Ordering::AcqRel) & DONE != 0 {
            ctx.end_dial(None);
        }
    }
    ctx.send();
    Ok(ctx)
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
    /// now (`None`: no timer); a stale phase is ignored. Pushing it back is
    /// a store; the timer re-checks when its old deadline passes.
    fn arm(&self, phase: u8, after: Option<Duration>) {
        let passed = {
            let mut slot = crate::util::lock(&self.deadline.sleep);
            let f = self.flags.load(Ordering::Acquire);
            if f & DONE != 0 || f & SENT != phase {
                return;
            }
            // No limit, or one past what `Instant` can hold (the same).
            let Some(at) = after.and_then(|after| rt::now().checked_add(after)) else {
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

    /// `WinHttpSendRequest` (held requests: when their dial releases them);
    /// the connect phase runs until the head is written.
    fn send(self: &Arc<Self>) {
        if self.flags.load(Ordering::Acquire) & DONE != 0 {
            return;
        }
        // (Not under the lock while `WinHTTP` calls back.)
        let (body, len) = {
            let sent = crate::util::lock(&self.sent);
            let body = sent.as_ref().and_then(|s| s.req.body.as_ref());
            // `open` refused bodies of 4 GiB or more.
            body.map_or((ptr::null(), 0), |b| (b.as_ptr().cast(), b.len() as u32))
        };
        let lent = Arc::as_ptr(self) as usize;
        let sent = self.gate.call(|h| {
            // SAFETY: valid request; `body` lives in the lent context until
            // the response head arrived or HANDLE_CLOSING (see the module
            // docs); `lent` is the context value already set.
            ffi::pending(unsafe { wh::WinHttpSendRequest(h, ptr::null(), 0, body, len, len, lent) })
        });
        match sent {
            Some(Err(code)) => self.fail(ffi::map_error("WinHttpSendRequest", code)),
            _ => self.arm(0, Some(policy::CONNECT_TIMEOUT)),
        }
    }

    /// (Re)start the idle deadline: a network wait begins now.
    fn arm_idle(&self) {
        self.arm(SENT, self.idle);
    }

    /// The request head is written: idle replaces connect, and the origin's
    /// dial (if this request reports to one) has a connection.
    fn on_sent(&self) {
        if self.flags.fetch_or(SENT, Ordering::AcqRel) & SENT == 0 {
            self.arm_idle();
            self.open_dial();
        }
    }

    /// The connection is chosen: a pilot sends the requests held for it.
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
        // Claim the pilot's part: a racing end must not touch this dial again.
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
                if let Some(again) = crate::util::lock(&t.sent).as_mut() {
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

    /// The transfer is over: a pilot whose head never went out ends its dial
    /// (`failed` = its error); a request still held leaves the queue.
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
        // Hand the origin on, iteratively: a next pilot that ended (since it
        // was queued) passes it to the one after.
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

    /// The timer fired: fail if the deadline really passed (it may have been
    /// pushed back since; then the poll re-registers it).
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
        let lost = logic::lost_before_response(code);
        // Cloned in its own statement: the lock is not held through the close
        // and reopen below, and this attempt keeps its body until its handle
        // is closed.
        let again = policy::resend(reused, lost)
            .then(|| {
                let sent = crate::util::lock(&self.sent);
                let sent = sent.as_ref()?;
                (sent.attempt <= policy::MAX_RESENDS).then(|| (sent.req.clone(), sent.attempt))
            })
            .flatten();
        if let Some((req, attempt)) = again
            && self.mark_done()
        {
            // This attempt ends quietly; the consumer's sender moves on.
            self.gate.close();
            let tx = self.body_tx.clone();
            let role = self.flags.load(Ordering::Acquire) & (PILOT | WARM);
            if let Err(err) = open(&self.session.1, req, tx.clone(), attempt + 1, role) {
                self.end_dial(Some(&err));
                tx.fail(err);
            }
            return;
        }
        let mut err = ffi::map_error(logic::api_name(api), code);
        // A send timeout on an established connection is a stalled upload.
        if err == NetError::timeout(TimeoutPhase::Connect)
            && self
                .gate
                .call(|h| ffi::connected(h, self.secure))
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
        drop(crate::util::lock(&self.sent).take());
        let head = match self.gate.call(ffi::query_head) {
            Some(Ok(head)) => head,
            Some(Err(err)) => return self.fail(err),
            None => return,
        };
        // An upgrade ([`Self::upgrade`]) has no body to read.
        let upgraded = head.status == StatusCode::SWITCHING_PROTOCOLS;
        let info = HeadInfo {
            url: crate::util::lock(&self.redirected).take(),
            ..HeadInfo::default()
        };
        // WinHTTP removes `Content-Encoding` / `Content-Length` itself when it
        // decodes: the headers always describe the delivered bytes
        // (`decoded` stays false).
        let declared = self.declared(&head);
        self.left.store(declared, Ordering::Relaxed);
        // A small declared body arrives with its head: deliver both at once.
        if logic::holds_head(declared) {
            *crate::util::lock(&self.held) = Some((head, info));
        } else {
            self.body_tx.respond_with(head, info);
        }
        if !upgraded {
            self.flags.fetch_or(READING, Ordering::AcqRel);
            self.pump();
        }
    }

    /// The socket of a WebSocket upgrade that was answered with 101. (No
    /// context is set yet: nothing it reports is heard before
    /// [`ffi::attach`].)
    pub(super) fn upgrade(&self) -> Result<ffi::Handle, NetError> {
        let socket = self.gate.call(|h| {
            // SAFETY: a request whose response arrived.
            let socket = unsafe { wh::WinHttpWebSocketCompleteUpgrade(h, 0) };
            ffi::Handle::new(socket, "WinHttpWebSocketCompleteUpgrade")
        });
        socket.unwrap_or(Err(NetError::Cancelled))
    }

    /// Bytes the response still owes, when known up front (the rule the
    /// body is checked against, [`policy::expected_len`]).
    fn declared(&self, head: &Head) -> u64 {
        if self.head {
            return UNKNOWN;
        }
        policy::expected_len(head.status, &head.headers).unwrap_or(UNKNOWN)
    }

    /// Keep one read in flight unless paused / busy / done.
    fn pump(&self) {
        self.pumps.run(|| self.issue_read());
    }

    fn issue_read(&self) {
        let Some(claim) = self.claim() else { return };
        let owed = self.left.load(Ordering::Relaxed);
        match logic::direct_read(owed, self.secure, self.body_tx.room(), ffi::reads_partial()) {
            Some(len) => claim.read(len),
            None => claim.query(),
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

    /// `REDIRECT`: remember where; strip the credentials (which `WinHTTP`
    /// would carry along) when leaving the origin. An unparsable target is
    /// another one. Once stripped they stay so, as in fetch.
    fn on_redirect(&self, next: Option<Url>) {
        let strip = {
            let mut sent = crate::util::lock(&self.sent);
            let Some(sent) = sent.as_mut() else { return };
            // A response arrived: no resending from here.
            sent.attempt = u8::MAX;
            let home = policy::Origin::of(&sent.req.url);
            let stays = next.as_ref().is_some_and(|n| policy::Origin::of(n) == home);
            if stays {
                Vec::new()
            } else {
                policy::credentials(&sent.req.headers)
            }
        };
        *crate::util::lock(&self.redirected) = next;
        // A closed request sends nothing more. One that cannot be made to
        // forget them must not go on.
        if let Some(Err(err)) = self.gate.call(|h| ffi::remove_headers(h, &strip)) {
            self.fail(err);
        }
    }
}

impl ffi::Notified for Transfer {
    fn notify(self: &Arc<Self>, status: u32, info: *const c_void, len: u32) {
        match status {
            // The head is written: from here we wait to receive.
            wh::WINHTTP_CALLBACK_STATUS_REQUEST_SENT => self.on_sent(),
            wh::WINHTTP_CALLBACK_STATUS_SENDING_REQUEST => self.open_dial(),
            wh::WINHTTP_CALLBACK_STATUS_CONNECTED_TO_SERVER => self.on_connected(),
            wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => self.on_send_complete(),
            wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => self.on_headers(),
            wh::WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE => {
                // SAFETY: DATA_AVAILABLE completes the query its claim was lent with.
                let claim = unsafe { Claim::resume(self) };
                // SAFETY: DATA_AVAILABLE passes a DWORD byte count.
                match unsafe { ffi::payload::<u32>(info) } {
                    Some(arrived) => claim.on_available(arrived as usize),
                    None => claim.fail(NetError::backend("WinHTTP", 0, "no byte count")),
                }
            }
            wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
                // SAFETY: READ_COMPLETE completes the read its claim was lent with.
                unsafe { Claim::resume(self) }.on_read(len as usize);
            }
            wh::WINHTTP_CALLBACK_STATUS_REDIRECT => {
                // SAFETY: REDIRECT passes the new URL (`len` UTF-16 units).
                self.on_redirect(unsafe { ffi::redirect_target(info.cast(), len) });
            }
            wh::WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
                // SAFETY: SECURE_FAILURE passes a DWORD of flags.
                let flags = unsafe { ffi::payload(info) };
                self.fail(logic::secure_failure_flags(flags.unwrap_or(0)));
            }
            wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
                // SAFETY: REQUEST_ERROR passes a WINHTTP_ASYNC_RESULT.
                match unsafe { ffi::payload::<wh::WINHTTP_ASYNC_RESULT>(info) } {
                    Some(r) => self.on_error(r.dwResult as u32, r.dwError),
                    None => self.fail(NetError::backend("WinHTTP", 0, "request error")),
                }
            }
            _ => {}
        }
    }

    fn fail(&self, err: NetError) {
        Self::fail(self, err);
    }
}
