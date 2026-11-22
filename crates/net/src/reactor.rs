//! Response bridge: the OS backend delivers the head and pushes body chunks
//! through a [`ChunkSender`]; the application awaits the head and pulls the
//! body through [`BodyStream`] on any executor. One allocation per exchange
//! carries head, body queue, flow control and the total deadline.
//!
//! # Backend contract (head)
//!
//! Call [`ChunkSender::respond_with`] with the final response head and any
//! extra metadata before pushing body bytes.
//! [`ChunkSender::fail`] before that fails the head too; dropping the last
//! sender without either fails both, so the consumer never hangs.
//!
//! The core normalizes the head once, here: `Content-Encoding` /
//! `Content-Length` are dropped only when the stack decoded the body, and a
//! clean [`ChunkSender::close`] that delivered fewer (or more) bytes than a
//! remaining `Content-Length` promised fails the body instead (RFC 9112
//! §6.3), so a truncated response is never a success on any backend.
//!
//! # Total deadline
//!
//! [`BodyStream::set_deadline`] registers the exchange itself with an `rt`
//! timer (no task, no consumer polling needed): expiry fails the head / body
//! with [`TimeoutPhase::Total`] and cancels the backend at once. Bytes that
//! were already queued are still delivered, followed by the timeout; a body
//! the backend completed before the deadline is delivered in full. The timer
//! belongs to the exchange state: every terminal transition unregisters it,
//! so a finished response kept unread costs no timer entry and no late wake.
//!
//! # Backend contract ([`BodyControl`])
//!
//! Each transfer installs one [`BodyControl`] via [`ChunkSender::set_control`]:
//!
//! - [`BodyControl::set_paused`] is *level-triggered* flow control. `true`:
//!   buffered bytes reached the high-water mark, stop reading from the
//!   network; `false`: the consumer drained to the low-water mark, resume.
//!   The core re-checks the level after each call and calls again if it
//!   changed meanwhile, so the last call always carries the current level.
//! - [`BodyControl::cancel`] runs at most once when the consumer goes away
//!   before end-of-stream (`BodyStream` / `Response` / the `send` future
//!   dropped) or the total deadline passes. The backend must abort the
//!   transfer and release OS resources.
//!
//! Backpressure limits further reads once [`HIGH_WATER`] is reached; how
//! far past it a body can get is the backend's. `WinHTTP` sizes each read
//! to the room left, so one read at most is in flight; curl's callback that
//! fills the window is accepted and the next one paused (one callback's
//! data over); Android's `HttpEngine` and Apple's delegate hear the level
//! asynchronously (control thread, `suspend`), so data already requested
//! still arrives; the Winsock stack's inflate queue is the known unbounded
//! case (`docs/DECISIONS.md` §6).
//!
//! Both may run on **any** thread — the backend's own callback thread (pause
//! from `push`) or the consumer's executor thread (resume from `poll_next`,
//! cancel from `Drop`). Implementations must only *signal* (atomics, a
//! command to the backend's own thread / queue, or an OS call documented as
//! thread-safe) and must not block. No core lock is held while they run, so
//! re-entering the `ChunkSender` is allowed.
//!
//! The core drops the control once the stream reaches a terminal state
//! (close / fail / cancel), which breaks `ctx → sender → control → ctx`
//! reference cycles. Backends can poll [`ChunkSender::is_closed`] in their
//! data callbacks to stop early.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use atomic_waker::AtomicWaker;
use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use http::{HeaderMap, StatusCode, Uri};

use crate::error::{NetError, TimeoutPhase};
use crate::response::Head;

/// Max size of a coalesced tip (bytes). Larger pushes stay separate (zero-copy).
pub(crate) const COALESCE_MAX: usize = 16 * 1024;

/// Backpressure window: the backend is paused once this many body bytes
/// are buffered unread, and resumed once the consumer drained them to a
/// quarter of it.
pub(crate) const HIGH_WATER: usize = 256 * 1024;

/// Per-transfer hooks the core calls into the OS backend. See module docs.
pub(crate) trait BodyControl: Send + Sync + 'static {
    /// Level-triggered flow control (`true` = stop reading).
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "level-triggered on/off flag"
    )]
    fn set_paused(&self, paused: bool);
    /// Consumer gone before end-of-stream: abort and free OS resources.
    fn cancel(&self);
}

type Control = Arc<dyn BodyControl>;

/// What a backend knows about a head beyond status / headers / version.
#[derive(Debug, Default)]
pub(crate) struct HeadInfo {
    /// Effective URL after followed redirects; `None` = the request URL
    /// (a backend that follows redirects natively must report it).
    pub url: Option<Uri>,
    /// `true`: the stack decoded the body and left the wire's
    /// `Content-Encoding` / `Content-Length`; `false`: the headers
    /// already describe the delivered bytes.
    pub decoded: bool,
    /// Where the response's connection came from (curl only: `WinHTTP`
    /// dials QUIC for every request that allows HTTP/3).
    #[cfg(target_os = "linux")]
    pub connection: Connection,
}

/// The connection a response came over.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Connection {
    /// Opened for this transfer: the protocol it ended up with is how an
    /// HTTP/3 attempt went.
    #[default]
    Dialed,
    /// Open before this transfer: nothing was dialed, so no evidence
    /// about HTTP/3.
    Pooled,
}

/// `Content-Length` the delivered body must match: one valid length, no
/// `Transfer-Encoding`, a status that carries a body.
pub(crate) fn expected_len(status: StatusCode, headers: &HeaderMap) -> Option<u64> {
    if crate::util::bodyless(status.as_u16())
        || headers.contains_key(http::header::TRANSFER_ENCODING)
    {
        return None;
    }
    // Repeated values, on several lines or as one list, are one length when
    // they agree numerically (RFC 9110 §8.6). Invalid or conflicting ones
    // never get here as a length: every backend refuses that framing.
    let mut len = None;
    for v in headers.get_all(http::header::CONTENT_LENGTH) {
        for part in v.as_bytes().split(|&b| b == b',') {
            let n = crate::util::parse_u64(part.trim_ascii())?;
            if len.is_some_and(|l| l != n) {
                return None;
            }
            len = Some(n);
        }
    }
    len
}

/// Response head delivery.
#[derive(Default)]
enum HeadSlot {
    #[default]
    Pending,
    Ready(Result<Head, NetError>),
    Taken,
}

/// Body bytes a backend hands over: owned (a large chunk is queued as is,
/// zero-copy) or borrowed from an OS buffer (copied once, into the queue).
#[derive(Debug)]
pub(crate) enum Chunk<'a> {
    Owned(Bytes),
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
    #[inline]
    fn from(b: Bytes) -> Self {
        Self::Owned(b)
    }
}

impl<'a> From<&'a [u8]> for Chunk<'a> {
    #[inline]
    fn from(b: &'a [u8]) -> Self {
        Self::Borrowed(b)
    }
}

/// Result of [`ChunkSender::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pushed {
    /// Queued.
    Queued,
    /// Queued, and the window is full: the consumer wants the backend
    /// paused (also signalled through [`BodyControl::set_paused`]). A
    /// pull-style backend takes no more until it sees the level drop.
    Paused,
    /// Not queued: the stream is closed / cancelled; abort the transfer.
    Closed,
}

#[derive(Default)]
struct State {
    head: HeadSlot,
    /// Finished chunks ready for the consumer.
    ready: VecDeque<Result<Bytes, NetError>>,
    /// Open OK tip — small pushes are appended here, frozen on pop / flush.
    tip: BytesMut,
    /// Bytes in `ready` (Ok items) + `tip`.
    buffered: usize,
    paused: bool,
    /// Terminal: close / fail / cancel happened; further pushes are dropped.
    closed: bool,
    /// The consumer dropped the body or the total deadline expired.
    cancelled: bool,
    control: Option<Control>,
    /// [`HeadInfo::url`], until the core takes it.
    url: Option<Uri>,
    /// The total deadline ([`BodyStream::set_deadline`]), registered with
    /// the exchange as its waker until a terminal transition takes it.
    timer: Option<rt::Sleep>,
    /// [`HeadInfo::connection`].
    #[cfg(target_os = "linux")]
    connection: Connection,
    /// `Content-Length` a clean close must have delivered.
    expected: Option<u64>,
    /// Body bytes accepted so far.
    received: u64,
    /// Negotiated protocol: the head's report, or what the backend learned
    /// after it ([`ChunkSender::set_version`]).
    version: Option<http::Version>,
}

impl State {
    fn flush_tip(&mut self) {
        if !self.tip.is_empty() {
            let tip = self.tip.split().freeze();
            self.ready.push_back(Ok(tip));
        }
    }

    /// Queue `chunk`: a large one as its own item (owned: zero-copy), a
    /// small one appended to the tip.
    fn append(&mut self, chunk: Chunk<'_>) {
        let bytes = chunk.as_slice();
        if bytes.len() >= COALESCE_MAX {
            self.flush_tip();
            self.ready.push_back(Ok(match chunk {
                Chunk::Owned(b) => b,
                Chunk::Borrowed(b) => Bytes::copy_from_slice(b),
            }));
            return;
        }
        if self.tip.len() + bytes.len() > COALESCE_MAX {
            self.flush_tip();
        }
        self.tip.extend_from_slice(bytes);
    }

    fn pop(&mut self) -> Option<Result<Bytes, NetError>> {
        if let Some(item) = self.ready.pop_front() {
            return Some(item);
        }
        (!self.tip.is_empty()).then(|| Ok(self.tip.split().freeze()))
    }

    /// Enter the terminal state; returns the control and the timer so they
    /// are dropped / called outside the lock.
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

/// What a terminal transition releases, outside the state lock.
#[derive(Default)]
struct Ended {
    control: Option<Control>,
    /// Dropping it unregisters the deadline.
    _timer: Option<rt::Sleep>,
}

struct Shared {
    state: Mutex<State>,
    waker: AtomicWaker,
    /// Pause at this many buffered bytes ([`HIGH_WATER`]; tests use less).
    high_water: usize,
    /// `HEAD`: no body follows whatever `Content-Length` says.
    head_request: bool,
    /// Live [`ChunkSender`] clones; the last drop without close fails the stream.
    senders: AtomicUsize,
}

/// The total-deadline timer wakes the exchange itself: expiry terminates it
/// on the timer thread, whoever (if anyone) is polling.
impl Wake for Shared {
    fn wake(self: Arc<Self>) {
        self.expire();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.expire();
    }
}

impl Shared {
    #[inline]
    fn lock(&self) -> MutexGuard<'_, State> {
        crate::util::lock(&self.state)
    }

    /// Deliver a level to the backend; re-check so the final call is current.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "level-triggered on/off flag"
    )]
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

    /// Total deadline passed: fail what is still open and cancel the backend.
    /// Checked against the timer itself, so a wake before the deadline (`rt`
    /// sends none today) re-registers it instead of failing early.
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
            // The backend may install its control after the timer fires.
            s.cancelled = true;
            s.terminate(Some(NetError::timeout(TimeoutPhase::Total)))
        };
        self.waker.wake();
        if let Some(control) = &ended.control {
            control.cancel();
        }
    }
}

/// Producer half held by the OS backend. Cloning is cheap.
pub(crate) struct ChunkSender {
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
            // Backend vanished without a terminal call: never leave the consumer hanging.
            self.fail(NetError::io(
                "transfer ended without completing the response",
            ));
        }
    }
}

impl std::fmt::Debug for ChunkSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkSender").finish_non_exhaustive()
    }
}

impl ChunkSender {
    /// Install the backend's [`BodyControl`] (once, before data flows).
    pub(crate) fn set_control(&self, control: Arc<dyn BodyControl>) {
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

    /// Test shorthand: deliver the head as the delivered bytes' own.
    #[cfg(test)]
    pub(crate) fn respond(&self, head: Head) {
        self.respond_with(head, HeadInfo::default());
    }

    /// Deliver the final response head (once; later calls are ignored) with
    /// what the stack knows beyond it.
    pub(crate) fn respond_with(&self, mut head: Head, info: HeadInfo) {
        if info.decoded {
            crate::policy::strip_decoded(&mut head.headers);
        }
        // The length checked is the delivered bytes': a decoded body's head
        // no longer carries its wire length (`strip_decoded`).
        let expected = (!self.shared.head_request)
            .then(|| expected_len(head.status, &head.headers))
            .flatten();
        let mut s = self.shared.lock();
        if matches!(s.head, HeadSlot::Pending) {
            s.version = head.version.or(s.version);
            s.head = HeadSlot::Ready(Ok(head));
            s.url = info.url;
            #[cfg(target_os = "linux")]
            {
                s.connection = info.connection;
            }
            s.expected = expected;
            drop(s);
            self.shared.waker.wake();
        }
    }

    /// `true` until [`Self::respond_with`] / a terminal call delivered the head.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn head_pending(&self) -> bool {
        matches!(self.shared.lock().head, HeadSlot::Pending)
    }

    /// Report the negotiated protocol after the head (Apple task metrics,
    /// which arrive with the end of the body); read through
    /// [`crate::Response::version`].
    #[cfg(any(target_vendor = "apple", test))]
    pub(crate) fn set_version(&self, version: http::Version) {
        self.shared.lock().version = Some(version);
    }

    /// Bytes the consumer takes before the backend is paused: the most a
    /// read should ask for ([`crate::util::read_len`]).
    #[cfg(all(windows, not(feature = "winsock-transport")))]
    pub(crate) fn room(&self) -> usize {
        self.shared
            .high_water
            .saturating_sub(self.shared.lock().buffered)
    }
    /// Queue body bytes while the stream is open (one lock) and wake the
    /// consumer; see [`Pushed`].
    pub(crate) fn push<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        let chunk = chunk.into();
        let wake = !chunk.as_slice().is_empty();
        let pushed = self.queue(chunk);
        if wake && pushed != Pushed::Closed {
            self.wake();
        }
        pushed
    }

    /// [`Self::push`] without the wake: a backend that hands over a batch
    /// (every frame of one receive) calls [`Self::wake`] once after it, so
    /// a consumer that keeps up is woken once per batch, not per frame.
    #[cfg(all(windows, feature = "winsock-transport"))]
    pub(crate) fn push_quiet<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        self.queue(chunk.into())
    }

    /// Wake the consumer (after [`Self::push_quiet`]).
    pub(crate) fn wake(&self) {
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

    /// Terminal error (delivered after already-queued chunks).
    pub(crate) fn fail(&self, err: NetError) {
        let ended = self.shared.lock().terminate(Some(err));
        self.shared.waker.wake();
        drop(ended);
    }

    /// Clean end-of-stream; a body shorter or longer than its
    /// `Content-Length` fails instead.
    pub(crate) fn close(&self) {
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

    /// Clean end of a response whose body the backend cannot expose
    /// (Android's `HttpEngine` stops at a redirect it does not follow before
    /// reading its body): empty, not truncated, whatever its head declared.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn close_withheld(&self) {
        let ended = self.shared.lock().terminate(None);
        self.shared.waker.wake();
        drop(ended);
    }

    /// `true` once closed, failed or cancelled by the consumer — the backend
    /// should stop delivering data. (WinHTTP / `NSURLSession` react to
    /// [`BodyControl`] only.)
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    /// Current flow-control level (`true` = consumer wants the backend paused).
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    pub(crate) fn is_paused(&self) -> bool {
        self.shared.lock().paused
    }
}

/// Streaming response body (`futures_core::Stream<Item = Result<Bytes, NetError>>`).
///
/// Dropping it before the end cancels the underlying transfer.
pub struct BodyStream {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for BodyStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.shared.lock();
        f.debug_struct("BodyStream")
            .field("buffered", &s.buffered)
            .field("paused", &s.paused)
            .field("closed", &s.closed)
            .finish_non_exhaustive()
    }
}

impl BodyStream {
    #[cfg(test)]
    pub(crate) fn pair() -> (ChunkSender, Self) {
        Self::pair_for(&http::Method::GET)
    }

    /// The body of a response to a `method` request.
    pub(crate) fn pair_for(method: &http::Method) -> (ChunkSender, Self) {
        Self::with_window(HIGH_WATER, method)
    }

    fn with_window(high_water: usize, method: &http::Method) -> (ChunkSender, Self) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            waker: AtomicWaker::new(),
            high_water,
            head_request: method == http::Method::HEAD,
            senders: AtomicUsize::new(1),
        });
        (
            ChunkSender {
                shared: Arc::clone(&shared),
            },
            Self { shared },
        )
    }

    /// Fail with [`TimeoutPhase::Total`] (and cancel the transfer) at `at`,
    /// whether or not anyone polls: the timer wakes the exchange itself.
    pub(crate) fn set_deadline(&mut self, at: Instant) {
        let mut timer = rt::sleep_until(at);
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

    /// Await the response head.
    pub(crate) fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<Result<Head, NetError>> {
        let mut s = self.shared.lock();
        match std::mem::take(&mut s.head) {
            HeadSlot::Ready(head) => {
                s.head = HeadSlot::Taken;
                Poll::Ready(head)
            }
            HeadSlot::Taken => {
                s.head = HeadSlot::Taken;
                Poll::Ready(Err(NetError::Cancelled))
            }
            HeadSlot::Pending => {
                // Registered under the lock: `respond` after this point wakes us.
                self.shared.waker.register(cx.waker());
                Poll::Pending
            }
        }
    }

    /// The effective response URL the backend reported ([`HeadInfo::url`]).
    pub(crate) fn take_url(&mut self) -> Option<Uri> {
        self.shared.lock().url.take()
    }

    /// [`HeadInfo::connection`] of the delivered head.
    #[cfg(target_os = "linux")]
    pub(crate) fn connection(&self) -> Connection {
        self.shared.lock().connection
    }

    /// Stop the exchange now, as dropping the stream does: free buffered
    /// bytes and cancel the backend unless it already finished.
    pub(crate) fn cancel(&mut self) {
        let ended = {
            let mut s = self.shared.lock();
            s.cancelled = true;
            // Free buffered memory now, not when the backend lets go.
            s.ready = VecDeque::new();
            s.tip = BytesMut::new();
            s.buffered = 0;
            s.terminate(None)
        };
        if let Some(control) = &ended.control {
            control.cancel();
        }
    }

    /// Negotiated protocol (see [`crate::Response::version`]).
    pub(crate) fn version(&self) -> Option<http::Version> {
        self.shared.lock().version
    }

    /// Next chunk (`None` at the end), without a `Stream` combinator crate.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, NetError>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

    /// An already-finished empty body.
    pub fn empty() -> Self {
        let (tx, rx) = Self::pair_for(&http::Method::GET);
        tx.close();
        rx
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let shared = &*this.shared;
        let low = shared.high_water / 4;
        let mut s = shared.lock();
        let Some(item) = s.pop() else {
            if s.closed {
                return Poll::Ready(None);
            }
            // Registered under the lock: a push after this point wakes us.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::task::Waker;

    #[derive(Default)]
    struct Probe {
        pauses: AtomicUsize,
        resumes: AtomicUsize,
        cancels: AtomicUsize,
        paused: AtomicBool,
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

    fn poll(rx: &mut BodyStream) -> Poll<Option<Result<Bytes, NetError>>> {
        Pin::new(rx).poll_next(&mut Context::from_waker(Waker::noop()))
    }

    fn probe(tx: &ChunkSender) -> Arc<Probe> {
        let p = Arc::new(Probe::default());
        tx.set_control(Arc::clone(&p) as Arc<dyn BodyControl>);
        p
    }

    /// A batch pushed quietly wakes the consumer once, on [`ChunkSender::wake`].
    #[cfg(all(windows, feature = "winsock-transport"))]
    #[test]
    fn quiet_batch_wakes_once() {
        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let (tx, mut rx) = BodyStream::pair();
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut rx).poll_next(&mut cx).is_pending(), "empty");
        for _ in 0..8 {
            tx.push_quiet(Bytes::from(vec![1; COALESCE_MAX]));
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 0, "no wake per chunk");
        tx.wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 1, "one wake per batch");
        for _ in 0..8 {
            assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))), "queued");
        }
    }

    #[test]
    fn pressure_high_then_low() {
        let (tx, mut rx) = BodyStream::with_window(8, &http::Method::GET);
        let p = probe(&tx);
        assert_eq!(tx.push(Bytes::from_static(b"1234")), Pushed::Queued);
        assert_eq!(p.pauses.load(Ordering::SeqCst), 0);
        assert_eq!(tx.push(Bytes::from_static(b"5678")), Pushed::Paused);
        assert_eq!(p.pauses.load(Ordering::SeqCst), 1);
        assert!(tx.is_paused());
        // Still queued while paused (in-flight reads land), still reported.
        assert_eq!(tx.push(&b"9"[..]), Pushed::Paused);
        assert_eq!(p.pauses.load(Ordering::SeqCst), 1, "level, not edge");
        // Coalesced into one 9-byte chunk → drains to 0 ≤ high / 4 → resume.
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.len() == 9));
        assert_eq!(p.resumes.load(Ordering::SeqCst), 1);
        assert!(!p.paused.load(Ordering::SeqCst));
    }

    #[test]
    fn tiny_window_still_resumes() {
        let (tx, mut rx) = BodyStream::with_window(3, &http::Method::GET);
        let p = probe(&tx);
        tx.push(Bytes::from(vec![0u8; COALESCE_MAX]));
        assert!(tx.is_paused());
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert_eq!(p.resumes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn coalesces_small_chunks_and_passes_large() {
        let (tx, mut rx) = BodyStream::pair();
        tx.push(Bytes::from_static(b"ab"));
        tx.push(&b"cd"[..]);
        let big = Bytes::from(vec![7u8; COALESCE_MAX]);
        let ptr = big.as_ptr();
        tx.push(big);
        tx.push(&[1u8; COALESCE_MAX][..]);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"abcd"));
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ptr() == ptr));
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.len() == COALESCE_MAX));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn no_ok_after_err_or_close() {
        let (tx, mut rx) = BodyStream::pair();
        tx.push(&b"a"[..]);
        tx.fail(NetError::Cancelled);
        tx.push(&b"late"[..]);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"a"));
        assert!(matches!(
            poll(&mut rx),
            Poll::Ready(Some(Err(NetError::Cancelled)))
        ));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn drop_before_end_cancels_once() {
        let (tx, rx) = BodyStream::pair();
        let p = probe(&tx);
        tx.push(&b"x"[..]);
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert!(tx.is_closed());
        tx.push(&b"ignored"[..]);
        tx.close();
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn drop_after_close_does_not_cancel() {
        let (tx, rx) = BodyStream::pair();
        let p = probe(&tx);
        tx.close();
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn control_installed_after_consumer_drop_cancels() {
        let (tx, rx) = BodyStream::pair();
        drop(rx);
        let p = probe(&tx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn terminal_state_releases_control() {
        let (tx, _rx) = BodyStream::pair();
        let p = probe(&tx);
        assert_eq!(Arc::strong_count(&p), 2);
        tx.close();
        assert_eq!(Arc::strong_count(&p), 1);
    }

    #[test]
    fn last_sender_drop_fails_stream() {
        let (tx, mut rx) = BodyStream::pair();
        let tx2 = tx.clone();
        drop(tx);
        assert!(poll(&mut rx).is_pending());
        drop(tx2);
        assert!(matches!(
            poll(&mut rx),
            Poll::Ready(Some(Err(NetError::Io(_))))
        ));
    }

    #[test]
    fn concurrent_push_pop_accounting() {
        let (tx, mut rx) = BodyStream::with_window(64, &http::Method::GET);
        let p = probe(&tx);
        let producer = std::thread::spawn(move || {
            for _ in 0..20_000 {
                tx.push(&b"0123456789"[..]);
            }
            tx.close();
        });
        let mut total = 0usize;
        loop {
            match poll(&mut rx) {
                Poll::Ready(Some(Ok(b))) => total += b.len(),
                Poll::Ready(Some(Err(e))) => panic!("{e}"),
                Poll::Ready(None) => break,
                Poll::Pending => std::thread::yield_now(),
            }
        }
        producer.join().unwrap();
        assert_eq!(total, 200_000);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn head_then_body_and_push_levels() {
        let (tx, mut rx) = BodyStream::with_window(4, &http::Method::GET);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(rx.poll_head(&mut cx).is_pending());
        assert!(tx.head_pending());
        tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
        assert!(!tx.head_pending());
        assert!(matches!(rx.poll_head(&mut cx), Poll::Ready(Ok(h)) if h.status == 200));
        assert_eq!(tx.push(&b"123"[..]), Pushed::Queued);
        assert_eq!(tx.push(&b"4"[..]), Pushed::Paused, "at high water");
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.len() == 4));
        assert_eq!(tx.push(&b"5"[..]), Pushed::Queued);
        drop(rx);
        assert_eq!(tx.push(&b"6"[..]), Pushed::Closed);
    }

    #[test]
    fn fail_before_head_fails_head() {
        let (tx, mut rx) = BodyStream::pair();
        tx.fail(NetError::Cancelled);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            rx.poll_head(&mut cx),
            Poll::Ready(Err(NetError::Cancelled))
        ));
    }

    #[test]
    fn deadline_fails_head_with_total_timeout() {
        let (tx, mut rx) = BodyStream::pair();
        let p = probe(&tx);
        rx.set_deadline(Instant::now());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            rx.poll_head(&mut cx),
            Poll::Ready(Err(NetError::Timeout {
                phase: TimeoutPhase::Total
            }))
        ));
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deadline_cancels_control_installed_after_expiry() {
        let (tx, mut rx) = BodyStream::pair();
        rx.set_deadline(Instant::now());
        let p = probe(&tx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn deadline_fires_without_polling() {
        let (tx, mut rx) = BodyStream::pair();
        let p = probe(&tx);
        tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
        tx.push(&b"queued"[..]);
        rx.set_deadline(Instant::now() + std::time::Duration::from_millis(20));
        let t0 = Instant::now();
        while p.cancels.load(Ordering::SeqCst) == 0 {
            assert!(t0.elapsed().as_secs() < 5, "deadline never fired");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(tx.is_closed());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(rx.poll_head(&mut cx), Poll::Ready(Ok(_))));
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"queued"));
        assert!(matches!(
            poll(&mut rx),
            Poll::Ready(Some(Err(NetError::Timeout {
                phase: TimeoutPhase::Total
            })))
        ));
    }

    #[test]
    fn completed_body_outlives_deadline() {
        let (tx, mut rx) = BodyStream::pair();
        let p = probe(&tx);
        tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
        tx.push(&b"all"[..]);
        tx.close();
        rx.set_deadline(Instant::now());
        assert_eq!(p.cancels.load(Ordering::SeqCst), 0);
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"all"));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    /// A length repeated in any spelling is still checked; the largest
    /// `u64` is a length too.
    #[test]
    fn repeated_lengths_are_one_length() {
        let len = |vals: &[&'static str]| {
            let pairs: Vec<_> = vals.iter().map(|v| ("content-length", *v)).collect();
            expected_len(StatusCode::OK, &head_with(200, &pairs).headers)
        };
        assert_eq!(len(&["5", "05"]), Some(5));
        assert_eq!(len(&["5, 5"]), Some(5));
        assert_eq!(len(&["18446744073709551615"]), Some(u64::MAX));
        assert_eq!(len(&["18446744073709551616"]), None);
        assert_eq!(len(&["5", "6"]), None);
        assert_eq!(len(&[]), None);
    }

    /// A redirect head whose body the backend never reads (Android) ends
    /// clean: its `Content-Length` describes a body nobody can deliver.
    #[test]
    fn withheld_body_ends_clean() {
        let (tx, mut rx) = BodyStream::pair();
        tx.respond(head_with(
            302,
            &[("content-length", "5"), ("location", "/x")],
        ));
        tx.close_withheld();
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    /// A body the backend finished leaves no timer behind while the response
    /// is kept unread: the timer's wakers (each a reference to the exchange)
    /// go when the backend closes or fails, not at EOF or drop.
    #[test]
    fn finished_body_unregisters_its_deadline() {
        let ends: [fn(&ChunkSender); 2] = [ChunkSender::close, |tx| tx.fail(NetError::Cancelled)];
        for end in ends {
            let (tx, mut rx) = BodyStream::pair();
            tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
            rx.set_deadline(Instant::now() + std::time::Duration::from_secs(60));
            assert!(
                Arc::strong_count(&rx.shared) > 2,
                "the timer holds the exchange"
            );
            end(&tx);
            drop(tx);
            assert_eq!(Arc::strong_count(&rx.shared), 1, "timer still registered");
        }
    }

    fn head_with(status: u16, headers: &[(&'static str, &'static str)]) -> Head {
        let mut map = http::HeaderMap::new();
        for (n, v) in headers {
            map.append(*n, http::HeaderValue::from_static(v));
        }
        Head::new(status, map, None).unwrap()
    }

    #[test]
    fn content_length_mismatch_fails_close() {
        let cl = [("content-length", "4")];
        let (tx, mut rx) = BodyStream::pair();
        tx.respond(head_with(200, &cl));
        tx.push(&b"ab"[..]);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert!(matches!(
            poll(&mut rx),
            Poll::Ready(Some(Err(NetError::Protocol(_))))
        ));

        let (tx, mut rx) = BodyStream::pair();
        tx.respond(head_with(200, &cl));
        tx.push(&b"abcd"[..]);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));

        // No body expected: HEAD, 204 / 304, chunked framing.
        for (method, status, headers) in [
            (http::Method::HEAD, 200, &cl[..]),
            (http::Method::GET, 304, &cl[..]),
            (
                http::Method::GET,
                200,
                &[("content-length", "4"), ("transfer-encoding", "chunked")][..],
            ),
        ] {
            let (tx, mut rx) = BodyStream::pair_for(&method);
            tx.respond(head_with(status, headers));
            tx.close();
            assert!(matches!(poll(&mut rx), Poll::Ready(None)), "{status}");
        }
    }

    #[test]
    fn decoded_headers_follow_head_info() {
        let enc = [("content-encoding", "gzip"), ("content-length", "9")];
        let mut cx = Context::from_waker(Waker::noop());
        // Decoded by the stack: stripped, no length check.
        let (tx, mut rx) = BodyStream::pair();
        tx.respond_with(
            head_with(200, &enc),
            HeadInfo {
                decoded: true,
                ..HeadInfo::default()
            },
        );
        tx.push(&b"decoded body"[..]);
        tx.close();
        let Poll::Ready(Ok(h)) = rx.poll_head(&mut cx) else {
            panic!("head")
        };
        assert!(h.headers.is_empty(), "{:?}", h.headers);
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
        // The stack says it did not decode: headers stand and are checked.
        let (tx, mut rx) = BodyStream::pair();
        let url: Uri = "https://b.example/next".parse().unwrap();
        tx.respond_with(
            head_with(200, &enc),
            HeadInfo {
                url: Some(url.clone()),
                decoded: false,
                #[cfg(target_os = "linux")]
                connection: Connection::Dialed,
            },
        );
        let Poll::Ready(Ok(h)) = rx.poll_head(&mut cx) else {
            panic!("head")
        };
        assert_eq!(h.headers.len(), 2);
        assert_eq!(rx.take_url(), Some(url));
        // Not decoded: the length describes the delivered bytes and is checked.
        let (tx, mut rx) = BodyStream::pair();
        tx.respond(head_with(200, &enc));
        tx.push(&b"x"[..]);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(_)))));
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Err(_)))));
    }

    #[test]
    fn cancel_releases_backend_now() {
        let (tx, mut rx) = BodyStream::pair();
        let p = probe(&tx);
        tx.push(&b"x"[..]);
        rx.cancel();
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn version_from_head_or_late_report() {
        let (tx, rx) = BodyStream::pair();
        tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
        assert_eq!(rx.version(), None);
        tx.set_version(http::Version::HTTP_3);
        assert_eq!(rx.version(), Some(http::Version::HTTP_3));
        let (tx, rx) = BodyStream::pair();
        let head = Head::new(200, http::HeaderMap::new(), Some(http::Version::HTTP_2));
        tx.respond(head.unwrap());
        assert_eq!(rx.version(), Some(http::Version::HTTP_2));
    }

    #[test]
    fn body_is_send_sync() {
        fn check<T: Send + Sync + Unpin>() {}
        check::<BodyStream>();
        check::<ChunkSender>();
    }
}
