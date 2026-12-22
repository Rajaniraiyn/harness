//! The exchange bridge: one `Arc<Shared>` per request carries the head
//! slot, the body queue, flow control, cancellation and the total deadline
//! between a backend (producer, any thread) and the consumer (any
//! executor). See [`crate::transport`] for the contract a backend follows.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use crate::http::{HeaderMap, Method, StatusCode, Version};
use crate::url::Url;
use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use rt::sync::AtomicWaker;

use crate::error::{NetError, TimeoutPhase};
use crate::rtx;

// What the loom models at the end swap out.
#[cfg(loom)]
use loom::sync::{Mutex, MutexGuard, atomic::AtomicUsize};
#[cfg(not(loom))]
use std::sync::{Mutex, MutexGuard, atomic::AtomicUsize};

/// Small pushes are coalesced into one buffer up to this size; larger ones
/// are queued as they are (zero-copy when owned).
pub const COALESCE_MAX: usize = 16 * 1024;

/// Backpressure window: the backend is paused once this many body bytes
/// are buffered unread, and resumed once the consumer drained them to a
/// quarter of it ([`LOW_WATER`]).
pub const HIGH_WATER: usize = 256 * 1024;

/// The resume level: a quarter of [`HIGH_WATER`].
pub const LOW_WATER: usize = HIGH_WATER / 4;

/// A final response head as a backend delivers it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Head {
    /// Status (100..=999).
    pub status: StatusCode,
    /// Header fields as received (at most [`crate::transport::MAX_HEAD_FIELDS`]).
    pub headers: HeaderMap,
    /// Negotiated protocol, when the stack reports it with the head.
    pub version: Option<Version>,
}

impl Head {
    /// A head with a raw status code.
    ///
    /// # Errors
    /// [`NetError::Protocol`] (`invalid status N`) outside `100..=999`.
    pub fn new(
        status: u16,
        headers: HeaderMap,
        version: Option<Version>,
    ) -> Result<Self, NetError> {
        Ok(Self::with_status(
            crate::policy::status(status)?,
            headers,
            version,
        ))
    }

    /// A head with a typed status.
    pub fn with_status(status: StatusCode, headers: HeaderMap, version: Option<Version>) -> Self {
        Self {
            status,
            headers,
            version,
        }
    }
}

/// Where a response's connection came from (curl distinguishes; other
/// stacks dial per request as far as HTTP/3 evidence goes).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Connection {
    /// Opened for this transfer: the protocol it ended with is how an
    /// HTTP/3 attempt went.
    #[default]
    Dialed,
    /// Open before this transfer: no evidence about HTTP/3.
    Pooled,
}

/// What a backend knows about a head beyond status, headers and version.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct HeadInfo {
    /// The effective URL after redirects the stack followed natively
    /// (`None` = the request URL).
    pub url: Option<Url>,
    /// `true`: the stack decoded the body and left the wire's
    /// `Content-Encoding` / `Content-Length` in the head (the core strips
    /// them); `false`: the headers already describe the delivered bytes.
    pub decoded: bool,
    /// Whether the connection was dialed for this transfer.
    pub connection: Connection,
}

/// Body bytes a backend hands over: owned (a large chunk is queued as is)
/// or borrowed from an OS buffer (copied once, into the queue).
#[derive(Debug)]
#[non_exhaustive]
pub enum Chunk<'a> {
    /// Owned bytes.
    Owned(Bytes),
    /// Bytes valid for the duration of the call.
    Borrowed(&'a [u8]),
}

impl Chunk<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(b) => b,
            Self::Borrowed(b) => b,
        }
    }
}

impl From<Bytes> for Chunk<'_> {
    fn from(b: Bytes) -> Self {
        Self::Owned(b)
    }
}

impl<'a> From<&'a [u8]> for Chunk<'a> {
    fn from(b: &'a [u8]) -> Self {
        Self::Borrowed(b)
    }
}

/// Result of [`ChunkSender::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pushed {
    /// Queued.
    Queued,
    /// Queued, and the window is full: a pull-style backend takes no more
    /// until the level drops (also signalled through
    /// [`BodyControl::set_paused`]).
    Paused,
    /// Not queued: the exchange is over (consumer gone, deadline, or a
    /// terminal call already made). Abort the transfer.
    Closed,
}

/// Per-transfer hooks the core calls into a backend.
///
/// Both may run on **any** thread (the backend's own callback thread for a
/// pause from `push`, the consumer's executor for a resume from
/// `poll_next` and a cancel from `Drop`, the timer for a total-deadline
/// cancel). They must only signal (an atomic, a command to the backend's
/// thread, a thread-safe OS call) and never block. No core lock is held
/// while they run, so re-entering the [`ChunkSender`] is allowed.
pub trait BodyControl: Send + Sync + 'static {
    /// Level-triggered flow control: `true` = stop reading from the
    /// network, `false` = resume. The core re-checks the level after each
    /// call and calls again if it changed meanwhile, so the last call
    /// always carries the current level.
    fn set_paused(&self, paused: bool);

    /// Abort the transfer and release its OS resources. Called at most
    /// once: the consumer went away before the end, or the total deadline
    /// passed. Never after a clean [`ChunkSender::close`] or a
    /// [`ChunkSender::fail`].
    fn cancel(&self);
}

type Control = Arc<dyn BodyControl>;

#[derive(Default)]
enum HeadSlot {
    #[default]
    Pending,
    Ready(Result<Head, NetError>),
    Taken,
}

#[derive(Default)]
struct State {
    head: HeadSlot,
    /// Finished chunks (and at most one terminal error, last).
    ready: VecDeque<Result<Bytes, NetError>>,
    /// The open coalescing buffer, frozen on pop / flush.
    tip: BytesMut,
    /// Bytes in `ready` (Ok items) + `tip`.
    buffered: usize,
    paused: bool,
    /// Terminal: close / fail / cancel / expiry happened.
    closed: bool,
    /// The consumer cancelled (drop, frame error) or the deadline expired.
    cancelled: bool,
    control: Option<Control>,
    url: Option<Url>,
    timer: Option<rtx::Sleep>,
    connection: Connection,
    /// `Content-Length` a clean close must have delivered.
    expected: Option<u64>,
    /// Body bytes accepted.
    received: u64,
    version: Option<Version>,
}

/// What a terminal transition releases, outside the state lock.
#[derive(Default)]
#[must_use]
struct Ended {
    control: Option<Control>,
    _timer: Option<rtx::Sleep>,
}

impl State {
    fn flush_tip(&mut self) {
        if !self.tip.is_empty() {
            let tip = self.tip.split().freeze();
            self.ready.push_back(Ok(tip));
        }
    }

    fn append(&mut self, chunk: Chunk<'_>) {
        let len = chunk.as_slice().len();
        if len >= COALESCE_MAX {
            self.flush_tip();
            self.ready.push_back(Ok(match chunk {
                Chunk::Owned(b) => b,
                Chunk::Borrowed(b) => Bytes::copy_from_slice(b),
            }));
            return;
        }
        if self.tip.len() + len > COALESCE_MAX {
            self.flush_tip();
        }
        self.tip.extend_from_slice(chunk.as_slice());
    }

    fn pop(&mut self) -> Option<Result<Bytes, NetError>> {
        if let Some(item) = self.ready.pop_front() {
            return Some(item);
        }
        (!self.tip.is_empty()).then(|| Ok(self.tip.split().freeze()))
    }

    /// Enter the terminal state (idempotent).
    fn terminate(&mut self, err: Option<NetError>) -> Ended {
        if self.closed {
            return Ended::default();
        }
        self.closed = true;
        self.flush_tip();
        if matches!(self.head, HeadSlot::Pending) {
            let head_err = err.clone().unwrap_or_else(|| {
                NetError::Protocol("transfer ended before the response head".into())
            });
            self.head = HeadSlot::Ready(Err(head_err));
        }
        if let Some(err) = err {
            self.ready.push_back(Err(err));
        }
        Ended {
            control: self.control.take(),
            _timer: self.timer.take(),
        }
    }
}

struct Shared {
    state: Mutex<State>,
    waker: AtomicWaker,
    high_water: usize,
    /// `HEAD`: no body follows whatever `Content-Length` says.
    head_request: bool,
    /// Live [`ChunkSender`] clones.
    senders: AtomicUsize,
}

/// The total-deadline timer wakes the exchange itself: expiry terminates
/// it on the timer's thread, whoever (if anyone) is polling.
impl Wake for Shared {
    fn wake(self: Arc<Self>) {
        self.expire();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.expire();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Deliver a level; re-check so the final call is current.
    fn apply_flow(&self, control: &Control, mut paused: bool) {
        loop {
            control.set_paused(paused);
            let s = self.lock();
            if s.closed || s.paused == paused {
                return;
            }
            paused = s.paused;
        }
    }

    /// The total deadline passed: fail what is open, cancel the backend.
    /// Checked against the timer itself, so an early wake re-registers.
    fn expire(self: &Arc<Self>) {
        let ended = {
            let mut s = self.lock();
            if s.closed {
                return;
            }
            if let Some(timer) = &mut s.timer {
                let waker = Waker::from(Arc::clone(self));
                if Pin::new(timer)
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
                {
                    return;
                }
            }
            // The backend may install its control after this: it is
            // cancelled then (`set_control`).
            s.cancelled = true;
            s.terminate(Some(NetError::timeout(TimeoutPhase::Total)))
        };
        self.waker.wake();
        if let Some(control) = &ended.control {
            control.cancel();
        }
    }
}

/// The producer half of an exchange, held by the backend. Cheap to clone
/// (counted): dropping the last clone without [`Self::close`] or
/// [`Self::fail`] fails the exchange, so the consumer never hangs.
///
/// Every method takes `&self`, never blocks, and may be called from any
/// thread. The calls a backend makes, in order:
///
/// 1. [`Self::set_control`] once, before data flows (optional for a
///    backend that only polls [`Self::is_closed`]).
/// 2. [`Self::respond_with`] once with the final head (later calls are
///    ignored). 1xx heads and followed redirects are the backend's own.
/// 3. [`Self::push`] body bytes, any number of times.
/// 4. Exactly one terminal call: [`Self::close`] (clean end) or
///    [`Self::fail`]. `fail` before the head fails the head too.
///
/// After the consumer cancels or the deadline expires every call is
/// ignored and `push` returns [`Pushed::Closed`].
pub struct ChunkSender {
    shared: Arc<Shared>,
}

impl Clone for ChunkSender {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for ChunkSender {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.fail(NetError::io(
                "transfer ended without completing the response",
            ));
        }
    }
}

impl fmt::Debug for ChunkSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkSender").finish_non_exhaustive()
    }
}

impl ChunkSender {
    /// Install the backend's [`BodyControl`] (once, before data flows). If
    /// the consumer already cancelled, `control.cancel()` runs now; if the
    /// exchange already ended otherwise, it is dropped; if the window is
    /// already full, `set_paused(true)` is delivered now.
    pub fn set_control(&self, control: Arc<dyn BodyControl>) {
        let mut s = self.shared.lock();
        if s.cancelled {
            drop(s);
            control.cancel();
            return;
        }
        if s.closed {
            return;
        }
        let pause = s.paused.then(|| Arc::clone(&control));
        s.control = Some(control);
        drop(s);
        if let Some(control) = pause {
            self.shared.apply_flow(&control, true);
        }
    }

    /// Deliver the final head (once; later calls are ignored) with what
    /// the stack knows beyond it. A decoded body loses `Content-Encoding`
    /// (and then `Content-Length`); the remaining `Content-Length` is what
    /// a clean [`Self::close`] must have delivered (none for `HEAD`).
    pub fn respond_with(&self, mut head: Head, info: HeadInfo) {
        if info.decoded {
            crate::policy::strip_decoded(&mut head.headers);
        }
        let expected = if self.shared.head_request {
            None
        } else {
            crate::policy::expected_len(head.status, &head.headers)
        };
        let mut s = self.shared.lock();
        if !matches!(s.head, HeadSlot::Pending) {
            return;
        }
        s.version = head.version.or(s.version);
        s.head = HeadSlot::Ready(Ok(head));
        s.url = info.url;
        s.connection = info.connection;
        s.expected = expected;
        drop(s);
        self.shared.waker.wake();
    }

    /// [`Self::respond_with`] with default [`HeadInfo`].
    pub fn respond(&self, head: Head) {
        self.respond_with(head, HeadInfo::default());
    }

    /// `true` until the head was delivered (or the exchange ended).
    pub fn head_pending(&self) -> bool {
        matches!(self.shared.lock().head, HeadSlot::Pending)
    }

    /// The negotiated protocol learned after the head (Apple's task
    /// metrics arrive with the end of the body).
    pub fn set_version(&self, version: Version) {
        self.shared.lock().version = Some(version);
    }

    /// Bytes the consumer takes before the backend is paused: the most a
    /// pull-style read should ask for.
    pub fn room(&self) -> usize {
        self.shared
            .high_water
            .saturating_sub(self.shared.lock().buffered)
    }

    /// Queue body bytes and wake the consumer (see [`Pushed`]). Empty
    /// chunks are accepted and wake nobody.
    pub fn push<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        let chunk = chunk.into();
        let wake = !chunk.as_slice().is_empty();
        let pushed = self.queue(chunk);
        if wake && pushed != Pushed::Closed {
            self.shared.waker.wake();
        }
        pushed
    }

    /// [`Self::push`] without the wake: a backend handing over a batch calls
    /// [`Self::wake`] once after it.
    pub fn push_quiet<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        self.queue(chunk.into())
    }

    /// Wake the consumer (after [`Self::push_quiet`]).
    pub fn wake(&self) {
        self.shared.waker.wake();
    }

    fn queue(&self, chunk: Chunk<'_>) -> Pushed {
        let len = chunk.as_slice().len();
        let shared = &*self.shared;
        let (full, pause) = {
            let mut s = shared.lock();
            if s.closed {
                return Pushed::Closed;
            }
            if len > 0 {
                s.append(chunk);
                s.buffered += len;
                s.received += len as u64;
            }
            let full = s.buffered >= shared.high_water;
            let pause = if full && !s.paused {
                s.paused = true;
                s.control.clone()
            } else {
                None
            };
            (full, pause)
        };
        if let Some(control) = pause {
            shared.apply_flow(&control, true);
        }
        if full { Pushed::Paused } else { Pushed::Queued }
    }

    /// Terminal error, delivered after the chunks already queued.
    pub fn fail(&self, err: NetError) {
        let ended = self.shared.lock().terminate(Some(err));
        self.shared.waker.wake();
        drop(ended);
    }

    /// Clean end; a body shorter or longer than its remaining
    /// `Content-Length` fails with [`NetError::Protocol`] instead.
    pub fn close(&self) {
        let ended = {
            let mut s = self.shared.lock();
            let err = s.expected.filter(|&want| s.received != want).map(|want| {
                NetError::Protocol(format!(
                    "response body ended after {} of {want} bytes (Content-Length)",
                    s.received
                ))
            });
            s.terminate(err)
        };
        self.shared.waker.wake();
        drop(ended);
    }

    /// Clean, empty end ignoring `Content-Length` (a 3xx whose body the
    /// stack cannot expose).
    pub fn close_withheld(&self) {
        let ended = self.shared.lock().terminate(None);
        self.shared.waker.wake();
        drop(ended);
    }

    /// `true` once the exchange ended (closed, failed, cancelled, expired):
    /// stop delivering data.
    pub fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    /// The current flow-control level (`true` = paused).
    pub fn is_paused(&self) -> bool {
        self.shared.lock().paused
    }
}

/// A streaming response body (`Stream<Item = Result<Bytes, NetError>>`).
///
/// After its terminal item it yields `None` forever; an `Err` is always
/// the last item. Dropping it before the end cancels the transfer.
pub struct BodyStream {
    shared: Arc<Shared>,
}

impl fmt::Debug for BodyStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.shared.lock();
        f.debug_struct("BodyStream")
            .field("buffered", &s.buffered)
            .field("paused", &s.paused)
            .field("closed", &s.closed)
            .finish_non_exhaustive()
    }
}

impl BodyStream {
    /// A new exchange for a `method` request: the backend's sender and the
    /// consumer's body. (Simulators and tests drive both halves.)
    pub fn channel(method: &Method) -> (ChunkSender, Self) {
        Self::with_window(HIGH_WATER, method)
    }

    pub(crate) fn with_window(high_water: usize, method: &Method) -> (ChunkSender, Self) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            waker: AtomicWaker::new(),
            high_water: high_water.max(1),
            head_request: *method == Method::HEAD,
            senders: AtomicUsize::new(1),
        });
        (
            ChunkSender {
                shared: Arc::clone(&shared),
            },
            Self { shared },
        )
    }

    /// An already finished, empty body.
    pub fn empty() -> Self {
        let (tx, rx) = Self::channel(&Method::GET);
        tx.close();
        rx
    }

    /// Fail with [`TimeoutPhase::Total`] and cancel the transfer at `at`,
    /// whether or not anyone polls: the timer wakes the exchange itself.
    pub(crate) fn set_deadline(&mut self, at: rtx::Instant) {
        let mut timer = rtx::sleep_until(at);
        let waker = Waker::from(Arc::clone(&self.shared));
        {
            let mut s = self.shared.lock();
            if s.closed {
                return;
            }
            // Registered under the lock: an expiry waits until it is stored.
            if Pin::new(&mut timer)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
            {
                s.timer = Some(timer);
                return;
            }
        }
        self.shared.expire();
    }

    /// Await the head. After it was taken: [`NetError::Cancelled`].
    pub(crate) fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<Result<Head, NetError>> {
        let mut s = self.shared.lock();
        match std::mem::replace(&mut s.head, HeadSlot::Taken) {
            HeadSlot::Ready(head) => Poll::Ready(head),
            HeadSlot::Taken => Poll::Ready(Err(NetError::Cancelled)),
            HeadSlot::Pending => {
                s.head = HeadSlot::Pending;
                // Registered under the lock: a `respond` after this wakes us.
                self.shared.waker.register(cx.waker());
                Poll::Pending
            }
        }
    }

    /// The head, awaited.
    pub(crate) async fn head(&mut self) -> Result<Head, NetError> {
        std::future::poll_fn(|cx| self.poll_head(cx)).await
    }

    pub(crate) fn take_url(&mut self) -> Option<Url> {
        self.shared.lock().url.take()
    }

    pub(crate) fn connection(&self) -> Connection {
        self.shared.lock().connection
    }

    /// Stop the exchange now, as dropping does: free buffered bytes and
    /// cancel the backend unless it already finished.
    pub(crate) fn cancel(&mut self) {
        let ended = {
            let mut s = self.shared.lock();
            s.cancelled = true;
            s.ready = VecDeque::new();
            s.tip = BytesMut::new();
            s.buffered = 0;
            s.terminate(None)
        };
        if let Some(control) = &ended.control {
            control.cancel();
        }
    }

    /// The negotiated protocol, if known yet.
    pub(crate) fn version(&self) -> Option<Version> {
        self.shared.lock().version
    }

    /// The next chunk (`None` at the end), without a combinator crate.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, NetError>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

    /// Structural invariants (tests and simulation call it after a step).
    ///
    /// # Panics
    /// When an invariant does not hold.
    pub fn check(&self) {
        let s = self.shared.lock();
        let ok_bytes: usize = s
            .ready
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .map(Bytes::len)
            .sum();
        assert_eq!(
            s.buffered,
            ok_bytes + s.tip.len(),
            "buffered counts queued bytes"
        );
        let errs = s.ready.iter().filter(|r| r.is_err()).count();
        assert!(errs <= 1, "at most one terminal error");
        if errs == 1 {
            assert!(
                s.ready.back().is_some_and(Result::is_err),
                "the error is last"
            );
            assert!(s.tip.is_empty(), "nothing after the error");
        }
        if s.closed {
            assert!(
                s.control.is_none() && s.timer.is_none(),
                "terminal releases control and timer"
            );
            assert!(s.tip.is_empty(), "terminal flushes the tip");
        }
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let shared = &*self.shared;
        let low = shared.high_water / 4;
        let mut s = shared.lock();
        let Some(item) = s.pop() else {
            if s.closed {
                return Poll::Ready(None);
            }
            // Registered under the lock: a push after this wakes us.
            shared.waker.register(cx.waker());
            return Poll::Pending;
        };
        let mut resume = None;
        if let Ok(b) = &item {
            s.buffered -= b.len();
            if s.paused && s.buffered <= low {
                s.paused = false;
                resume.clone_from(&s.control);
            }
        }
        drop(s);
        if let Some(control) = resume {
            shared.apply_flow(&control, false);
        }
        Poll::Ready(Some(item))
    }
}

impl Drop for BodyStream {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(all(test, not(loom)))]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[derive(Default)]
    pub(crate) struct Probe {
        pub(crate) pauses: AtomicUsize,
        pub(crate) resumes: AtomicUsize,
        pub(crate) cancels: AtomicUsize,
        pub(crate) paused: AtomicBool,
    }

    impl BodyControl for Probe {
        fn set_paused(&self, paused: bool) {
            self.paused.store(paused, Ordering::SeqCst);
            if paused { &self.pauses } else { &self.resumes }.fetch_add(1, Ordering::SeqCst);
        }

        fn cancel(&self) {
            self.cancels.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn poll(rx: &mut BodyStream) -> Poll<Option<Result<Bytes, NetError>>> {
        Pin::new(rx).poll_next(&mut Context::from_waker(Waker::noop()))
    }

    pub(crate) fn probe(tx: &ChunkSender) -> Arc<Probe> {
        let p = Arc::new(Probe::default());
        tx.set_control(Arc::clone(&p) as Arc<dyn BodyControl>);
        p
    }

    fn ok_head() -> Head {
        Head::with_status(StatusCode::OK, HeaderMap::new(), None)
    }

    fn head_with_len(n: &'static str) -> Head {
        let mut h = HeaderMap::new();
        h.insert(
            crate::http::header::CONTENT_LENGTH,
            crate::http::HeaderValue::from_static(n),
        );
        Head::with_status(StatusCode::OK, h, None)
    }

    fn drain(rx: &mut BodyStream) -> (usize, Option<NetError>, bool) {
        let (mut n, mut err) = (0, None);
        loop {
            match poll(rx) {
                Poll::Ready(Some(Ok(b))) => n += b.len(),
                Poll::Ready(Some(Err(e))) => err = Some(e),
                Poll::Ready(None) => return (n, err, true),
                Poll::Pending => return (n, err, false),
            }
        }
    }

    #[test]
    fn pressure_high_then_low() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        let p = probe(&tx);
        let block = Bytes::from(vec![0u8; COALESCE_MAX]);
        let mut pushed = 0;
        while tx.push(block.clone()) == Pushed::Queued {
            pushed += block.len();
        }
        pushed += block.len();
        assert_eq!(pushed, HIGH_WATER);
        assert_eq!(p.pauses.load(Ordering::SeqCst), 1);
        assert_eq!(tx.push(block.clone()), Pushed::Paused, "level, not edge");
        assert_eq!(p.pauses.load(Ordering::SeqCst), 1, "paused once");
        let mut taken = 0;
        while p.resumes.load(Ordering::SeqCst) == 0 {
            let Poll::Ready(Some(Ok(b))) = poll(&mut rx) else {
                panic!("data")
            };
            taken += b.len();
            rx.check();
        }
        assert!(
            HIGH_WATER + block.len() - taken <= LOW_WATER,
            "resumed at low water"
        );
        assert!(!p.paused.load(Ordering::SeqCst));
    }

    #[test]
    fn tiny_window_still_resumes() {
        let (tx, mut rx) = BodyStream::with_window(3, &Method::GET);
        let p = probe(&tx);
        assert_eq!(
            tx.push(Bytes::from(vec![1u8; COALESCE_MAX])),
            Pushed::Paused
        );
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert_eq!(p.resumes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn coalesces_small_chunks_and_passes_large() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        for _ in 0..4 {
            tx.push(&b"abc"[..]);
        }
        let big = Bytes::from(vec![9u8; COALESCE_MAX]);
        tx.push(big.clone());
        tx.push(&b"z"[..]);
        tx.close();
        let Poll::Ready(Some(Ok(first))) = poll(&mut rx) else {
            panic!()
        };
        assert_eq!(&first[..], b"abcabcabcabc");
        let Poll::Ready(Some(Ok(second))) = poll(&mut rx) else {
            panic!()
        };
        assert_eq!(
            second.as_ptr(),
            big.as_ptr(),
            "large owned chunk is zero-copy"
        );
        let Poll::Ready(Some(Ok(third))) = poll(&mut rx) else {
            panic!()
        };
        assert_eq!(&third[..], b"z");
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn no_ok_after_err_or_close() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        tx.push(&b"a"[..]);
        tx.fail(NetError::Cancelled);
        assert_eq!(tx.push(&b"b"[..]), Pushed::Closed);
        tx.close();
        let (n, err, done) = drain(&mut rx);
        assert_eq!((n, err, done), (1, Some(NetError::Cancelled), true));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)), "fused");
    }

    #[test]
    fn drop_before_end_cancels_once() {
        let (tx, rx) = BodyStream::channel(&Method::GET);
        let p = probe(&tx);
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(tx.push(&b"a"[..]), Pushed::Closed);
        assert!(tx.is_closed());
    }

    #[test]
    fn drop_after_close_does_not_cancel() {
        let (tx, rx) = BodyStream::channel(&Method::GET);
        let p = probe(&tx);
        tx.close();
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn control_installed_after_consumer_drop_cancels() {
        let (tx, rx) = BodyStream::channel(&Method::GET);
        drop(rx);
        let p = probe(&tx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn terminal_state_releases_control() {
        let (tx, rx) = BodyStream::channel(&Method::GET);
        let p = probe(&tx);
        tx.close();
        assert_eq!(Arc::strong_count(&p), 1, "the core dropped it");
        rx.check();
    }

    #[test]
    fn last_sender_drop_fails_stream() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        let tx2 = tx.clone();
        drop(tx);
        assert!(matches!(
            rx.poll_head(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        drop(tx2);
        let Poll::Ready(Err(NetError::Io(_))) =
            rx.poll_head(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("head fails")
        };
    }

    #[test]
    fn fail_before_head_fails_head() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        tx.fail(NetError::Dns("x".into()));
        let r = rx.poll_head(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(r, Poll::Ready(Err(NetError::Dns(_)))));
        assert!(matches!(
            rx.poll_head(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(NetError::Cancelled))
        ));
    }

    #[test]
    fn content_length_mismatch_fails_close() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        tx.respond(head_with_len("5"));
        tx.push(&b"abc"[..]);
        tx.close();
        let (n, err, _) = drain(&mut rx);
        assert_eq!(n, 3);
        assert!(matches!(err, Some(NetError::Protocol(m)) if m.contains("3 of 5")));
        // HEAD, withheld and decoded bodies are exempt.
        let (tx, mut rx) = BodyStream::channel(&Method::HEAD);
        tx.respond(head_with_len("5"));
        tx.close();
        assert_eq!(drain(&mut rx).1, None);
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        tx.respond(head_with_len("5"));
        tx.close_withheld();
        assert_eq!(drain(&mut rx).1, None);
    }

    #[test]
    fn decoded_headers_follow_head_info() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        let mut h = HeaderMap::new();
        h.insert(
            crate::http::header::CONTENT_ENCODING,
            crate::http::HeaderValue::from_static("gzip"),
        );
        h.insert(
            crate::http::header::CONTENT_LENGTH,
            crate::http::HeaderValue::from_static("5"),
        );
        let info = HeadInfo {
            decoded: true,
            ..HeadInfo::default()
        };
        tx.respond_with(Head::with_status(StatusCode::OK, h, None), info);
        tx.push(&b"0123456789"[..]);
        tx.close();
        let Poll::Ready(Ok(head)) = rx.poll_head(&mut Context::from_waker(Waker::noop())) else {
            panic!()
        };
        assert!(head.headers.is_empty());
        assert_eq!(drain(&mut rx), (10, None, true));
    }

    #[test]
    fn cancel_releases_backend_now() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        let p = probe(&tx);
        tx.respond(ok_head());
        tx.push(Bytes::from(vec![0u8; 100_000]));
        rx.cancel();
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert!(matches!(poll(&mut rx), Poll::Ready(None)), "buffers freed");
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1, "once");
    }

    #[test]
    fn version_from_head_or_late_report() {
        let (tx, rx) = BodyStream::channel(&Method::GET);
        tx.respond(Head::with_status(
            StatusCode::OK,
            HeaderMap::new(),
            Some(Version::Http2),
        ));
        assert_eq!(rx.version(), Some(Version::Http2));
        tx.set_version(Version::Http3);
        assert_eq!(rx.version(), Some(Version::Http3));
    }

    #[test]
    fn deadline_fails_head_with_total_timeout() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        rx.set_deadline(rtx::now());
        let p = probe(&tx);
        assert_eq!(
            p.cancels.load(Ordering::SeqCst),
            1,
            "control after expiry is cancelled"
        );
        let r = rx.poll_head(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(
            r,
            Poll::Ready(Err(NetError::Timeout {
                phase: TimeoutPhase::Total
            }))
        ));
    }

    #[test]
    fn deadline_fires_without_polling() {
        let (tx, rx) = {
            let (tx, mut rx) = BodyStream::channel(&Method::GET);
            rx.set_deadline(rtx::now() + std::time::Duration::from_millis(20));
            (tx, rx)
        };
        let p = probe(&tx);
        let t0 = rtx::now();
        while p.cancels.load(Ordering::SeqCst) == 0 {
            assert!(rtx::now().saturating_duration_since(t0) < std::time::Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert!(tx.is_closed());
        rx.check();
    }

    #[test]
    fn completed_body_outlives_deadline() {
        let (tx, mut rx) = BodyStream::channel(&Method::GET);
        rx.set_deadline(rtx::now() + std::time::Duration::from_millis(5));
        tx.respond(ok_head());
        tx.push(&b"done"[..]);
        tx.close();
        rx.check();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(drain(&mut rx), (4, None, true));
    }

    #[test]
    fn concurrent_push_pop_accounting() {
        struct Gate(Mutex<bool>, std::sync::Condvar);
        impl BodyControl for Gate {
            fn set_paused(&self, paused: bool) {
                *crate::util::lock(&self.0) = paused;
                self.1.notify_all();
            }
            fn cancel(&self) {}
        }
        let (tx, mut rx) = BodyStream::with_window(64, &Method::GET);
        let gate = Arc::new(Gate(Mutex::new(false), std::sync::Condvar::new()));
        tx.set_control(Arc::clone(&gate) as Arc<dyn BodyControl>);
        let producer = std::thread::spawn({
            let gate = Arc::clone(&gate);
            move || {
                let mut sent = 0usize;
                let mut n = 0u8;
                while sent < 200_000 {
                    {
                        let mut g = crate::util::lock(&gate.0);
                        while *g {
                            g = gate.1.wait(g).unwrap();
                        }
                    }
                    let len = 1 + usize::from(n % 37);
                    n = n.wrapping_add(1);
                    tx.push(&vec![n; len][..]);
                    sent += len;
                }
                tx.close();
                sent
            }
        });
        let got = rtx::run(async {
            let mut got = 0;
            while let Some(c) = rx.next_chunk().await {
                got += c.unwrap().len();
            }
            got
        });
        assert_eq!(got, producer.join().unwrap(), "bytes conserved");
    }

    #[test]
    fn body_is_send_sync() {
        fn ss<T: Send + Sync + Unpin>() {}
        ss::<BodyStream>();
        ss::<ChunkSender>();
    }
}

/// Every interleaving of a backend thread and the consumer
/// (`mise run loom`).
#[cfg(all(test, loom))]
mod loom_tests {
    use loom::future::block_on;
    use loom::sync::atomic::{AtomicBool, AtomicUsize};
    use loom::thread;

    use super::*;

    /// Records the level last delivered and how often it was cancelled.
    #[derive(Default)]
    struct Backend {
        paused: AtomicBool,
        cancels: AtomicUsize,
    }

    impl BodyControl for Backend {
        fn set_paused(&self, paused: bool) {
            self.paused.store(paused, Ordering::Release);
        }

        fn cancel(&self) {
            self.cancels.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn head() -> Head {
        Head::with_status(StatusCode::OK, HeaderMap::new(), None)
    }

    /// The consumer gets every byte, in order, then the end: no wake is lost.
    #[test]
    fn loom_every_byte_arrives() {
        // All interleavings pass too, in 50 s.
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(3);
        model.check(|| {
            let (tx, mut rx) = BodyStream::channel(&Method::GET);
            let backend = thread::spawn(move || {
                tx.push(&b"ab"[..]);
                tx.push(&b"c"[..]);
                tx.close();
            });
            let mut got = Vec::new();
            while let Some(chunk) = block_on(rx.next_chunk()) {
                got.extend_from_slice(&chunk.expect("no error"));
            }
            assert_eq!(got, b"abc");
            backend.join().unwrap();
        });
    }

    #[test]
    fn loom_head_wakes_its_waiter() {
        loom::model(|| {
            let (tx, mut rx) = BodyStream::channel(&Method::GET);
            let backend = thread::spawn(move || {
                tx.respond(head());
                tx.close();
            });
            assert!(block_on(rx.head()).is_ok());
            assert!(block_on(rx.next_chunk()).is_none());
            backend.join().unwrap();
        });
    }

    /// Pauses and resumes are delivered outside the lock, from two threads;
    /// the last one delivered is still the current level.
    #[test]
    fn loom_last_level_is_current() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(3);
        model.check(|| {
            let (tx, mut rx) = BodyStream::with_window(2, &Method::GET);
            let control = Arc::new(Backend::default());
            tx.set_control(Arc::clone(&control) as Arc<dyn BodyControl>);
            let backend = thread::spawn(move || {
                tx.push(&b"ab"[..]);
                tx.push(&b"cd"[..]);
                tx
            });
            let first = block_on(rx.next_chunk());
            assert!(matches!(first, Some(Ok(_))));
            let tx = backend.join().unwrap();
            assert_eq!(control.paused.load(Ordering::Acquire), tx.is_paused());
            rx.check();
        });
    }

    /// The consumer leaves while the backend installs its control and ends:
    /// cancelled once, or not at all if the end came first.
    #[test]
    fn loom_cancelled_at_most_once() {
        loom::model(|| {
            let (tx, rx) = BodyStream::channel(&Method::GET);
            let control = Arc::new(Backend::default());
            let backend = thread::spawn({
                let control = Arc::clone(&control);
                move || {
                    tx.set_control(control);
                    let ended = tx.push(&b"a"[..]) != Pushed::Closed;
                    if ended {
                        tx.close();
                    }
                    ended
                }
            });
            drop(rx);
            let ended = backend.join().unwrap();
            let cancels = control.cancels.load(Ordering::Acquire);
            assert!(cancels <= 1);
            assert!(ended || cancels == 1, "a refused push means cancelled");
        });
    }
}
