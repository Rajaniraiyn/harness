//! The channel every built-in transport feeds a response through (crate-private).
//!
//! A transport makes one [`channel`] per request, keeps the producer half and returns the
//! consumer half, a [`Pending`] future, from `Transport::send`. The producer is a
//! typestate: [`Sender::head`] delivers the response head and yields the [`BodySender`]
//! that streams the body. The consumer side, [`Receiver`], is the `Exchange` representation
//! of [`Body`].
//!
//! # The sender contract (what transports code against)
//!
//! - **Order.** Exactly one of `Sender::head` (then the body) or `Sender::fail`. The body
//!   ends with exactly one of `BodySender::end` or `BodySender::fail`. Both consume the
//!   sender, so a second call does not compile.
//! - **A vanished producer cannot hang a consumer.** Dropping a `Sender` or a `BodySender`
//!   that is not finished fails the consumer with [`Kind::Protocol`] (`"truncated"`): the
//!   head future resolves with it, or the body yields it after the queued bytes.
//! - **Headers describe the bytes delivered.** A stack that decoded the body removes
//!   `Content-Encoding` and `Content-Length` first ([`Head::decoded`]); the declared length
//!   the core checks is derived from `Content-Length` (and cleared for `HEAD`, 1xx, 204,
//!   304 and any `Transfer-Encoding`), so a transport only reports headers and bytes. A
//!   `Content-Length` that is not a number, or repeated with differing values (identical
//!   repeats and lists collapse, RFC 9110 §8.6), makes `Sender::head` fail the consumer with
//!   [`Kind::Protocol`] (`"content-length"`) and run [`Event::Cancel`]: every transport gets
//!   the check, and the returned `BodySender` only ever reports [`Pushed::Cancelled`].
//! - **Backpressure.** `push` reports [`Pushed::Full`] once 256 KiB are queued unread. The
//!   transport stops reading, then calls `BodySender::stopped` once: `true` means stay
//!   stopped, [`Event::Resume`] follows when the consumer drains the queue to a quarter of
//!   that; `false` means the consumer already drained it, so keep reading (no `Resume`
//!   comes). That handshake is checked under the lock, so no interleaving loses the
//!   restart. `Resume` runs on the consumer's thread with no lock held, so it may call
//!   `push`; it can arrive after the producer finished, which a transport ignores. A read
//!   already in flight may still `push` while stopped; it is queued and reported `Full`. `room` is the bytes left before `Full`
//!   (pull-style transports size reads with it).
//! - **Cancellation.** Dropping the consumer (the `Pending` future or the `Body`) before
//!   the producer finished runs the control callback once with [`Event::Cancel`], on the
//!   dropping thread, without a lock held; it must only signal (abort the OS transfer) and
//!   not wait. After it, `push` returns [`Pushed::Cancelled`] and the finishing calls are
//!   no-ops. A producer that finished first is never cancelled.
//! - **The control closure is dropped when the producer finishes** (or on cancel), which
//!   breaks the `transfer -> sender -> control -> transfer` cycle a callback transport
//!   makes. The closure is the only back-reference the exchange keeps to the transfer.
//! - **Wakes are coalesced.** `push` wakes the consumer only on the empty to non-empty
//!   edge; a transport that hands over a batch (every frame of one receive) uses
//!   `push_quiet` per frame and `wake` once. Wakes happen outside the lock.
//! - **Small pushes coalesce** into a tip of at most 16 KiB; larger chunks are queued as
//!   they are (owned `Bytes` zero-copy). Empty pushes are ignored.

use std::{
    collections::VecDeque,
    future::Future,
    mem,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use atomic_waker::AtomicWaker;
use bytes::{Bytes, BytesMut};

use crate::{Body, Error, Headers, Kind, Method, Response, Status, Url, Version};

/// Largest coalesced tip; bigger pushes stay separate (and zero-copy when owned).
const TIP: usize = 16 * 1024;
/// Queued unread bytes at which the producer is told to stop.
const HIGH_WATER: usize = 256 * 1024;
/// What a producer that vanished unfinished leaves its consumer.
const TRUNCATED: Error = Error::new(Kind::Protocol, "truncated");

/// What the exchange tells the transport through its control closure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// The consumer drained a full queue to its low-water mark: read again.
    Resume,
    /// The consumer is gone before the producer finished: abort the transfer.
    Cancel,
}

type Control = Arc<dyn Fn(Event) + Send + Sync>;

/// The response head the transport delivers.
#[derive(Debug)]
pub(crate) struct Head {
    pub(crate) status: Status,
    pub(crate) version: Version,
    /// The URL of the request that produced the response.
    pub(crate) url: Url,
    pub(crate) headers: Headers,
}

impl Head {
    /// For a stack that decoded the body: drops the wire's `Content-Encoding` and
    /// `Content-Length`, which no longer describe the bytes the consumer reads.
    pub(crate) fn decoded(mut self) -> Self {
        if self.headers.get("content-encoding").is_some() {
            self.headers.remove("content-encoding");
            self.headers.remove("content-length");
        }
        self
    }
}

/// Body bytes a transport hands over: owned (a large chunk is queued as is) or borrowed
/// from an OS buffer (copied once, into the queue).
#[derive(Debug)]
pub(crate) enum Chunk<'a> {
    Owned(Bytes),
    Borrowed(&'a [u8]),
}

impl Chunk<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.len(),
            Self::Borrowed(bytes) => bytes.len(),
        }
    }
}

impl From<Bytes> for Chunk<'_> {
    fn from(bytes: Bytes) -> Self {
        Self::Owned(bytes)
    }
}

impl<'a> From<&'a [u8]> for Chunk<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::Borrowed(bytes)
    }
}

/// What a push did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pushed {
    /// Queued; keep reading.
    Queued,
    /// Queued, and the consumer is behind: stop reading until [`Event::Resume`].
    Full,
    /// Not queued: the consumer is gone; the transfer is being aborted.
    Cancelled,
}

/// Makes the two halves of one exchange for a response to a `method` request. `control`
/// receives [`Event::Resume`] and [`Event::Cancel`]; see the module docs.
pub(crate) fn channel(
    method: Method,
    control: impl Fn(Event) + Send + Sync + 'static,
) -> (Sender, Pending) {
    with_window(method, HIGH_WATER, control)
}

fn with_window(
    method: Method,
    window: usize,
    control: impl Fn(Event) + Send + Sync + 'static,
) -> (Sender, Pending) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            stage: Stage::Head,
            head: None,
            queue: Queue::default(),
            flow: Flow::new(window),
            len: None,
            failure: None,
            waiting: false,
            control: Some(Arc::new(control)),
        }),
        waker: AtomicWaker::new(),
        method,
    });
    let pending = Pending {
        rx: Some(Receiver {
            shared: Arc::clone(&shared),
        }),
    };
    (Sender { shared }, pending)
}

/// Where the producer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The head is owed.
    Head,
    /// The head is delivered; the body is streaming.
    Body,
    /// The producer finished (cleanly, failed, or vanished).
    Over,
    /// The consumer dropped first.
    Cancelled,
}

/// The queue's byte accounting and its hysteresis: stop at the window, restart at a quarter.
#[derive(Clone, Copy, Debug)]
struct Flow {
    window: usize,
    buffered: usize,
    paused: bool,
}

impl Flow {
    const fn new(window: usize) -> Self {
        Self {
            window,
            buffered: 0,
            paused: false,
        }
    }

    /// `n` bytes queued; whether the producer must stop.
    fn add(&mut self, n: usize) -> bool {
        self.buffered += n;
        self.paused |= self.buffered >= self.window;
        self.paused
    }

    /// `n` bytes taken; whether the producer may restart.
    fn sub(&mut self, n: usize) -> bool {
        self.buffered -= n;
        let resume = self.paused && self.buffered <= self.window / 4;
        self.paused &= !resume;
        resume
    }
}

/// Finished chunks plus the open tip small pushes append to.
#[derive(Default)]
struct Queue {
    ready: VecDeque<Bytes>,
    tip: BytesMut,
}

impl Queue {
    fn flush(&mut self) {
        if !self.tip.is_empty() {
            self.ready.push_back(self.tip.split().freeze());
        }
    }

    fn push(&mut self, chunk: Chunk<'_>) {
        let len = chunk.len();
        if len >= TIP {
            self.flush();
            self.ready.push_back(match chunk {
                Chunk::Owned(bytes) => bytes,
                Chunk::Borrowed(bytes) => Bytes::copy_from_slice(bytes),
            });
            return;
        }
        if self.tip.len() + len > TIP {
            self.flush();
        }
        match chunk {
            Chunk::Owned(bytes) => self.tip.extend_from_slice(&bytes),
            Chunk::Borrowed(bytes) => self.tip.extend_from_slice(bytes),
        }
    }

    fn pop(&mut self) -> Option<Bytes> {
        self.ready
            .pop_front()
            .or_else(|| (!self.tip.is_empty()).then(|| self.tip.split().freeze()))
    }
}

struct State {
    stage: Stage,
    /// The head (or the failure that replaces it) until the consumer takes it.
    head: Option<Result<Head, Error>>,
    queue: Queue,
    flow: Flow,
    /// The length the head declared (see [`declared_len`]).
    len: Option<u64>,
    /// Delivered once, after the queued bytes.
    failure: Option<Error>,
    /// The producer saw `Full`, stopped, and asked to be resumed ([`BodySender::stopped`]).
    waiting: bool,
    /// Dropped when the producer finishes or the consumer cancels.
    control: Option<Control>,
}

struct Shared {
    state: Mutex<State>,
    waker: AtomicWaker,
    /// The request's method: a `HEAD` response has no body whatever `Content-Length` says.
    method: Method,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the producer's `from` stage with `error` (or cleanly, `None`); a no-op in any
    /// other stage, so a finished or cancelled exchange ignores a late call. Returns the control closure for
    /// a caller that cancels with it; the others drop it.
    fn finish(&self, from: Stage, error: Option<Error>) -> Option<Control> {
        let control = {
            let mut state = self.lock();
            if state.stage != from {
                return None;
            }
            if from == Stage::Head {
                state.head = Some(Err(error.unwrap_or(TRUNCATED)));
            } else {
                state.failure = error;
            }
            state.stage = Stage::Over;
            state.control.take()
        };
        self.waker.wake();
        control
    }

    /// Queues `chunk`; whether it was the first bytes after an empty queue (a wake is due).
    fn queue(&self, chunk: Chunk<'_>) -> (Pushed, bool) {
        let len = chunk.len();
        let mut state = self.lock();
        if state.stage != Stage::Body {
            return (Pushed::Cancelled, false);
        }
        let edge = len > 0 && state.flow.buffered == 0;
        if len > 0 {
            state.queue.push(chunk);
            state.flow.add(len);
        }
        let pushed = if state.flow.paused {
            Pushed::Full
        } else {
            Pushed::Queued
        };
        (pushed, edge)
    }
}

/// The producer before the head. Dropping it unfinished fails the consumer.
pub(crate) struct Sender {
    shared: Arc<Shared>,
}

impl Sender {
    /// Delivers the response head and starts the body.
    ///
    /// A head whose `Content-Length` is invalid, or repeated with differing values, fails the
    /// consumer with [`Kind::Protocol`] (`"content-length"`) and cancels the transfer: the
    /// returned sender then only ever reports [`Pushed::Cancelled`].
    pub(crate) fn head(self, head: Head) -> BodySender {
        match declared_len(self.shared.method, head.status, &head.headers) {
            Ok(len) => {
                {
                    let mut state = self.shared.lock();
                    if state.stage == Stage::Head {
                        state.head = Some(Ok(head));
                        state.len = len;
                        state.stage = Stage::Body;
                    }
                }
                self.shared.waker.wake();
            }
            Err(error) => {
                if let Some(control) = self.shared.finish(Stage::Head, Some(error)) {
                    control(Event::Cancel);
                }
            }
        }
        BodySender {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Fails the request before any head: the consumer's future resolves with `error`.
    pub(crate) fn fail(self, error: Error) {
        self.shared.finish(Stage::Head, Some(error));
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shared.finish(Stage::Head, Some(TRUNCATED));
    }
}

/// The producer after the head. Dropping it unfinished fails the consumer.
pub(crate) struct BodySender {
    shared: Arc<Shared>,
}

impl BodySender {
    /// Queues body bytes and wakes the consumer if it may be waiting.
    pub(crate) fn push<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        let (pushed, edge) = self.shared.queue(chunk.into());
        if edge {
            self.shared.waker.wake();
        }
        pushed
    }

    /// [`push`](Self::push) without the wake: call [`wake`](Self::wake) once after a batch.
    pub(crate) fn push_quiet<'a>(&self, chunk: impl Into<Chunk<'a>>) -> Pushed {
        self.shared.queue(chunk.into()).0
    }

    /// Wakes the consumer (after [`push_quiet`](Self::push_quiet)).
    pub(crate) fn wake(&self) {
        self.shared.waker.wake();
    }

    /// Call once after acting on [`Pushed::Full`] (the transport has stopped reading).
    /// `true`: stay stopped, [`Event::Resume`] will follow. `false`: the consumer drained
    /// the queue meanwhile and no `Resume` will come, so keep reading. Exactly one of the two
    /// happens however the threads interleave: the flag is checked under the lock.
    pub(crate) fn stopped(&self) -> bool {
        let mut state = self.shared.lock();
        state.waiting = state.flow.paused && state.stage == Stage::Body;
        state.waiting
    }

    /// Bytes that can still be pushed before the consumer is told to wait.
    pub(crate) fn room(&self) -> usize {
        let state = self.shared.lock();
        state.flow.window.saturating_sub(state.flow.buffered)
    }

    /// Ends the body cleanly; the consumer reads the queued bytes, then `None`.
    pub(crate) fn end(self) {
        self.shared.finish(Stage::Body, None);
    }

    /// Ends the body with `error`, delivered after the queued bytes.
    pub(crate) fn fail(self, error: Error) {
        self.shared.finish(Stage::Body, Some(error));
    }
}

impl Drop for BodySender {
    fn drop(&mut self) {
        self.shared.finish(Stage::Body, Some(TRUNCATED));
    }
}

/// The consumer: the future of the response head.
pub(crate) struct Pending {
    rx: Option<Receiver>,
}

impl Future for Pending {
    type Output = Result<Response, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(rx) = self.rx.take() else {
            return Poll::Pending;
        };
        let taken = {
            let mut state = rx.shared.lock();
            let taken = state
                .head
                .take()
                .map(|head| head.map(|head| (head, state.len)));
            if taken.is_none() {
                // Registered under the lock: a head delivered after this wakes us.
                rx.shared.waker.register(cx.waker());
            }
            taken
        };
        match taken {
            None => {
                self.rx = Some(rx);
                Poll::Pending
            }
            Some(Err(error)) => Poll::Ready(Err(error)),
            Some(Ok((head, len))) => Poll::Ready(Ok(Response {
                status: head.status,
                version: head.version,
                url: head.url,
                headers: head.headers,
                body: Body::from_exchange(rx, len),
            })),
        }
    }
}

/// The `Content-Length` a delivered body must match: one valid length (repeats agree), no
/// `Transfer-Encoding`, a status that carries a body, and not a `HEAD` response. Where a
/// length would count, an invalid or disagreeing value is an error (RFC 9110 §8.6).
fn declared_len(method: Method, status: Status, headers: &Headers) -> Result<Option<u64>, Error> {
    const INVALID: Error = Error::new(Kind::Protocol, "content-length");
    let code = status.get();
    if method == Method::Head
        || code / 100 == 1
        || matches!(code, 204 | 304)
        || headers.get("transfer-encoding").is_some()
    {
        return Ok(None);
    }
    let mut len = None;
    for value in headers.get_all("content-length") {
        for part in value.split(',') {
            let part = part.trim_matches([' ', '\t']);
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(INVALID);
            }
            let n: u64 = part.parse().map_err(|_| INVALID)?;
            if len.is_some_and(|known| known != n) {
                return Err(INVALID);
            }
            len = Some(n);
        }
    }
    Ok(len)
}

/// The consumer of the body. Dropping it before the producer finished cancels the transfer.
pub(crate) struct Receiver {
    shared: Arc<Shared>,
}

impl Receiver {
    /// The next chunk, a failure after the queued bytes (once), or `None` at the end.
    pub(crate) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, Error>>> {
        let mut state = self.shared.lock();
        if let Some(chunk) = state.queue.pop() {
            let drained = state.flow.sub(chunk.len());
            // Only a producer that stopped and said so waits for this (`stopped`).
            let resume = drained && state.waiting && state.stage == Stage::Body;
            let control = if resume {
                state.waiting = false;
                state.control.clone()
            } else {
                None
            };
            drop(state);
            if let Some(control) = control {
                control(Event::Resume);
            }
            return Poll::Ready(Some(Ok(chunk)));
        }
        if let Some(error) = state.failure.take() {
            return Poll::Ready(Some(Err(error)));
        }
        if state.stage != Stage::Body {
            return Poll::Ready(None);
        }
        // Registered under the lock: a push after this wakes us.
        self.shared.waker.register(cx.waker());
        Poll::Pending
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let (control, queue) = {
            let mut state = self.shared.lock();
            if !matches!(state.stage, Stage::Head | Stage::Body) {
                return;
            }
            state.stage = Stage::Cancelled;
            state.flow = Flow::new(state.flow.window);
            state.waiting = false;
            (state.control.take(), mem::take(&mut state.queue))
        };
        // Dropping queued `Bytes` may run arbitrary code (`Bytes::from_owner`): not under the lock.
        drop(queue);
        if let Some(control) = control {
            control(Event::Cancel);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
        thread,
    };

    use super::*;

    /// Counts the control events.
    #[derive(Default)]
    struct Probe {
        resumes: AtomicUsize,
        cancels: AtomicUsize,
    }

    fn probe() -> (Arc<Probe>, impl Fn(Event) + Send + Sync + 'static) {
        let probe = Arc::new(Probe::default());
        let seen = Arc::clone(&probe);
        (probe, move |event| {
            match event {
                Event::Resume => &seen.resumes,
                Event::Cancel => &seen.cancels,
            }
            .fetch_add(1, Ordering::SeqCst);
        })
    }

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn head(headers: &[(&str, &str)]) -> Head {
        Head {
            status: Status::try_from(200).unwrap(),
            version: Version::Http1,
            url: "http://a.test/".parse().unwrap(),
            headers: headers.try_into().unwrap(),
        }
    }

    fn noop() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    /// A ready exchange: the head delivered, the body receiver and its sender.
    fn open(window: usize) -> (BodySender, Receiver, Arc<Probe>) {
        let (probe, control) = probe();
        let (tx, mut pending) = with_window(Method::Get, window, control);
        let tx = tx.head(head(&[]));
        let Poll::Ready(Ok(response)) = Pin::new(&mut pending).poll(&mut noop()) else {
            panic!("the head is ready");
        };
        let Some(rx) = response.body.into_receiver() else {
            panic!("an exchange body");
        };
        (tx, rx, probe)
    }

    fn next(rx: &mut Receiver) -> Poll<Option<Result<Bytes, Error>>> {
        rx.poll_next(&mut noop())
    }

    fn bytes(poll: Poll<Option<Result<Bytes, Error>>>) -> Bytes {
        match poll {
            Poll::Ready(Some(Ok(bytes))) => bytes,
            other => panic!("expected a chunk, got {other:?}"),
        }
    }

    #[test]
    fn head_then_body_then_end() {
        let (probe, control) = probe();
        let (tx, mut pending) = channel(Method::Get, control);
        assert!(Pin::new(&mut pending).poll(&mut noop()).is_pending());
        let body = tx.head(head(&[("content-length", "5")]));
        let Poll::Ready(Ok(response)) = Pin::new(&mut pending).poll(&mut noop()) else {
            panic!("head");
        };
        assert_eq!(response.status.get(), 200);
        assert_eq!(response.body.len(), Some(5));
        assert!(!response.body.is_replayable());
        assert_eq!(body.push(&b"ab"[..]), Pushed::Queued);
        assert_eq!(body.push(Bytes::from_static(b"cde")), Pushed::Queued);
        body.end();
        let mut rx = response.body.into_receiver().unwrap();
        assert_eq!(bytes(next(&mut rx)), "abcde");
        assert!(matches!(next(&mut rx), Poll::Ready(None)));
        assert!(matches!(next(&mut rx), Poll::Ready(None)));
        drop(rx);
        assert_eq!(probe.cancels.load(Ordering::SeqCst), 0, "finished first");
    }

    #[test]
    fn pre_head_failure_resolves_the_future() {
        let (tx, mut pending) = channel(Method::Get, |_| {});
        let error = Error::new(Kind::Dns, "host");
        tx.fail(error);
        let Poll::Ready(Err(got)) = Pin::new(&mut pending).poll(&mut noop()) else {
            panic!("failed");
        };
        assert_eq!(got, error);
    }

    #[test]
    fn dropped_sender_fails_the_consumer() {
        let (tx, mut pending) = channel(Method::Get, |_| {});
        drop(tx);
        let Poll::Ready(Err(got)) = Pin::new(&mut pending).poll(&mut noop()) else {
            panic!("failed");
        };
        assert_eq!(got, TRUNCATED);

        let (body, mut rx, _) = open(1024);
        body.push(&b"x"[..]);
        drop(body);
        assert_eq!(bytes(next(&mut rx)), "x");
        assert!(matches!(next(&mut rx), Poll::Ready(Some(Err(e))) if e == TRUNCATED));
        assert!(matches!(next(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn failure_follows_the_queued_bytes_once() {
        let (body, mut rx, _) = open(1024);
        let error = Error::new(Kind::Io, "reset");
        body.push(&b"ab"[..]);
        body.fail(error);
        assert_eq!(bytes(next(&mut rx)), "ab");
        assert!(matches!(next(&mut rx), Poll::Ready(Some(Err(e))) if e == error));
        assert!(matches!(next(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn pressure_high_then_low() {
        let (body, mut rx, probe) = open(8);
        assert_eq!(body.room(), 8);
        assert_eq!(body.push(&b"1234"[..]), Pushed::Queued);
        assert_eq!(body.room(), 4);
        assert_eq!(body.push(&b"5678"[..]), Pushed::Full);
        assert_eq!(
            body.push(&b"9"[..]),
            Pushed::Full,
            "in-flight reads still land"
        );
        assert_eq!(body.room(), 0);
        assert!(body.stopped());
        // Coalesced into one 9-byte chunk: drained to 0, at or under the quarter: one resume.
        assert_eq!(bytes(next(&mut rx)).len(), 9);
        assert_eq!(probe.resumes.load(Ordering::SeqCst), 1);
        assert_eq!(body.push(&b"a"[..]), Pushed::Queued);
        assert_eq!(bytes(next(&mut rx)), "a");
        assert_eq!(
            probe.resumes.load(Ordering::SeqCst),
            1,
            "only on the low edge"
        );
    }

    /// The consumer drains while the producer is still between `push` and `stopped`: no
    /// `Resume` is sent, and `stopped` says to keep reading. The other order resumes once.
    #[test]
    fn no_interleaving_loses_the_restart() {
        let (body, mut rx, probe) = open(8);
        assert_eq!(body.push(&b"12345678"[..]), Pushed::Full);
        bytes(next(&mut rx));
        assert_eq!(
            probe.resumes.load(Ordering::SeqCst),
            0,
            "the producer had not stopped"
        );
        assert!(!body.stopped(), "drained already: keep reading");
        assert_eq!(body.push(&b"12345678"[..]), Pushed::Full);
        assert!(body.stopped());
        bytes(next(&mut rx));
        assert_eq!(probe.resumes.load(Ordering::SeqCst), 1);
        assert!(!body.stopped(), "nothing is paused");
    }

    /// A control closure that drains the consumer from inside `push`'s caller path, as an
    /// executor that polls on wake would: the handshake still holds.
    #[test]
    fn a_synchronously_draining_waker_cannot_strand_the_producer() {
        for _ in 0..200 {
            let (body, mut rx, probe) = open(8);
            let drain = thread::spawn(move || {
                while !matches!(next(&mut rx), Poll::Ready(Some(Ok(_)))) {
                    thread::yield_now();
                }
                rx
            });
            let pushed = body.push(&b"12345678"[..]);
            let stays = pushed == Pushed::Full && body.stopped();
            let rx = drain.join().unwrap();
            // Either the producer kept reading (drained first) or the one owed Resume was sent.
            assert_eq!(probe.resumes.load(Ordering::SeqCst), usize::from(stays));
            drop(rx);
        }
    }

    #[test]
    fn resume_waits_for_the_low_water_mark() {
        let (body, mut rx, probe) = open(64);
        for _ in 0..4 {
            body.push(Bytes::from(vec![1; TIP]));
        }
        assert_eq!(body.push(&b"x"[..]), Pushed::Full);
        assert!(body.stopped());
        // Four 16 KiB chunks and a byte against a 64-byte window: the quarter is 16 bytes.
        for _ in 0..3 {
            bytes(next(&mut rx));
            assert_eq!(probe.resumes.load(Ordering::SeqCst), 0);
        }
        bytes(next(&mut rx));
        assert_eq!(probe.resumes.load(Ordering::SeqCst), 1, "one byte left");
        assert_eq!(bytes(next(&mut rx)), "x");
        assert_eq!(probe.resumes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn coalesces_small_pushes_and_passes_large_ones() {
        let (body, mut rx, _) = open(HIGH_WATER);
        body.push(Bytes::from_static(b"ab"));
        body.push(&b"cd"[..]);
        let big = Bytes::from(vec![7; TIP]);
        let ptr = big.as_ptr();
        body.push(big);
        body.push(&[1; TIP][..]);
        body.push(&b""[..]);
        body.end();
        assert_eq!(bytes(next(&mut rx)), "abcd");
        assert_eq!(
            bytes(next(&mut rx)).as_ptr(),
            ptr,
            "an owned large chunk is not copied"
        );
        assert_eq!(bytes(next(&mut rx)).len(), TIP);
        assert!(matches!(next(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn the_tip_never_exceeds_its_cap() {
        let (body, mut rx, _) = open(HIGH_WATER);
        for _ in 0..5 {
            body.push(&[0; 5000][..]);
        }
        let first = bytes(next(&mut rx));
        assert!(
            first.len() <= TIP && first.len() == 15_000,
            "{}",
            first.len()
        );
        assert_eq!(bytes(next(&mut rx)).len(), 10_000);
    }

    #[test]
    fn wakes_on_the_empty_edge_and_once_per_batch() {
        let (body, mut rx, _) = open(HIGH_WATER);
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);
        assert!(rx.poll_next(&mut cx).is_pending());
        body.push(&b"a"[..]);
        body.push(&b"b"[..]);
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            1,
            "the second push is no edge"
        );
        assert_eq!(bytes(next(&mut rx)), "ab");

        assert!(rx.poll_next(&mut cx).is_pending());
        for _ in 0..8 {
            body.push_quiet(Bytes::from(vec![1; TIP]));
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 1, "no wake per chunk");
        body.wake();
        assert_eq!(count.0.load(Ordering::SeqCst), 2, "one wake per batch");
        body.push(&b""[..]);
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            2,
            "an empty push wakes nobody"
        );
    }

    #[test]
    fn dropping_the_receiver_cancels_once() {
        let (body, rx, probe) = open(8);
        body.push(&b"12345678"[..]);
        drop(rx);
        assert_eq!(probe.cancels.load(Ordering::SeqCst), 1);
        assert_eq!(body.push(&b"x"[..]), Pushed::Cancelled);
        assert_eq!(body.room(), 8, "the queue was freed");
        body.end();
        assert_eq!(probe.cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_the_pending_head_cancels() {
        let (probe, control) = probe();
        let (tx, pending) = channel(Method::Get, control);
        drop(pending);
        assert_eq!(probe.cancels.load(Ordering::SeqCst), 1);
        let body = tx.head(head(&[]));
        assert_eq!(body.push(&b"x"[..]), Pushed::Cancelled);
    }

    #[test]
    fn a_failed_head_is_not_a_cancel() {
        let (probe, control) = probe();
        let (tx, pending) = channel(Method::Get, control);
        tx.fail(Error::new(Kind::Tls, "x"));
        drop(pending);
        assert_eq!(probe.cancels.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_bad_content_length_fails_the_head_and_cancels() {
        for pairs in [
            &[("content-length", "12"), ("content-length", "13")][..],
            &[("content-length", "x")],
            &[("content-length", "")],
        ] {
            let (probe, control) = probe();
            let (tx, mut pending) = channel(Method::Get, control);
            let body = tx.head(head(pairs));
            let Poll::Ready(Err(error)) = Pin::new(&mut pending).poll(&mut noop()) else {
                panic!("the head fails: {pairs:?}");
            };
            assert_eq!((error.kind, error.ctx), (Kind::Protocol, "content-length"));
            assert_eq!(probe.cancels.load(Ordering::SeqCst), 1);
            assert_eq!(body.push(&b"x"[..]), Pushed::Cancelled);
            body.end();
            drop(pending);
            assert_eq!(probe.cancels.load(Ordering::SeqCst), 1, "once");
        }
    }

    #[test]
    fn declared_length_rules() {
        let status = |code| Status::try_from(code).unwrap();
        let headers = |pairs: &[(&str, &str)]| Headers::try_from(pairs).unwrap();
        let get = |pairs: &[(&str, &str)]| {
            declared_len(Method::Get, status(200), &headers(pairs)).map_err(|e| e.kind)
        };
        assert_eq!(get(&[("content-length", "12")]), Ok(Some(12)));
        assert_eq!(get(&[("content-length", "12, 12")]), Ok(Some(12)));
        assert_eq!(
            get(&[("content-length", "12"), ("content-length", "12")]),
            Ok(Some(12))
        );
        let bad = Err(Kind::Protocol);
        assert_eq!(
            get(&[("content-length", "12"), ("content-length", "13")]),
            bad
        );
        assert_eq!(get(&[("content-length", "+5")]), bad);
        assert_eq!(get(&[("content-length", "")]), bad);
        assert_eq!(get(&[("content-length", " \t12\t ")]), Ok(Some(12)));
        assert_eq!(
            get(&[("content-length", "\u{a0}12")]),
            bad,
            "not HTTP whitespace"
        );
        assert_eq!(get(&[("content-length", "99999999999999999999999")]), bad);
        assert_eq!(
            get(&[("content-length", "5"), ("transfer-encoding", "chunked")]),
            Ok(None)
        );
        assert_eq!(get(&[]), Ok(None));
        let one = headers(&[("content-length", "5")]);
        assert_eq!(
            declared_len(Method::Head, status(200), &one).unwrap(),
            None,
            "HEAD"
        );
        assert_eq!(declared_len(Method::Get, status(204), &one).unwrap(), None);
        assert_eq!(declared_len(Method::Get, status(304), &one).unwrap(), None);
        assert_eq!(declared_len(Method::Get, status(101), &one).unwrap(), None);
    }

    #[test]
    fn decoded_heads_lose_their_wire_length() {
        let decoded = head(&[("content-encoding", "gzip"), ("content-length", "9")]).decoded();
        assert!(decoded.headers.get("content-length").is_none());
        assert!(decoded.headers.get("content-encoding").is_none());
        let identity = head(&[("content-length", "9")]).decoded();
        assert_eq!(identity.headers.get("content-length"), Some("9"));
    }

    #[test]
    fn flow_hysteresis() {
        let mut flow = Flow::new(8);
        assert!(!flow.add(7));
        assert!(flow.add(1));
        assert!(!flow.sub(5), "3 left is over the quarter");
        assert!(flow.paused);
        assert!(flow.sub(1), "2 left is at the quarter");
        assert!(!flow.paused && flow.buffered == 2);
        assert!(!flow.sub(2), "not paused: no resume");
    }

    /// A producer thread pushing while the consumer polls: every byte arrives in order, and
    /// a `Full` producer parks until the resume callback unparks it.
    #[test]
    fn cross_thread_producer_and_consumer() {
        const CHUNKS: u32 = if cfg!(miri) { 60 } else { 4000 };
        let producer = Arc::new(OnceLock::<thread::Thread>::new());
        let signal = Arc::clone(&producer);
        let (tx, mut pending) = with_window(Method::Get, 1024, move |event| {
            if let (Event::Resume, Some(thread)) = (event, signal.get()) {
                thread.unpark();
            }
        });
        let body = tx.head(head(&[]));
        let Poll::Ready(Ok(response)) = Pin::new(&mut pending).poll(&mut noop()) else {
            panic!("the head is ready");
        };
        let mut rx = response.body.into_receiver().unwrap();
        let handle = thread::spawn(move || {
            producer.set(thread::current()).unwrap();
            for i in 0..CHUNKS {
                if body.push(Bytes::from(i.to_le_bytes().to_vec())) == Pushed::Full
                    && body.stopped()
                {
                    thread::park();
                }
            }
            body.end();
        });
        let mut got = Vec::new();
        let waker = Waker::from(Arc::new(Park(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match rx.poll_next(&mut cx) {
                Poll::Ready(Some(Ok(chunk))) => got.extend_from_slice(&chunk),
                Poll::Ready(Some(Err(error))) => panic!("{error}"),
                Poll::Ready(None) => break,
                Poll::Pending => thread::park(),
            }
        }
        handle.join().unwrap();
        let want: Vec<u8> = (0..CHUNKS).flat_map(u32::to_le_bytes).collect();
        assert_eq!(got, want);
    }

    struct Park(thread::Thread);

    impl Wake for Park {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// A consumer dropping while the producer pushes from another thread: no push is lost
    /// to a hang, and the cancel runs exactly once.
    #[test]
    fn cross_thread_cancel() {
        for _ in 0..if cfg!(miri) { 3 } else { 50 } {
            let (body, rx, probe) = open(HIGH_WATER);
            let producer = thread::spawn(move || {
                let mut pushes = 0;
                while body.push(&b"x"[..]) != Pushed::Cancelled {
                    pushes += 1;
                    thread::yield_now();
                }
                pushes
            });
            drop(rx);
            producer.join().unwrap();
            assert_eq!(probe.cancels.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn halves_are_send() {
        fn check<T: Send + 'static>() {}
        check::<Sender>();
        check::<BodySender>();
        check::<Pending>();
        check::<Receiver>();
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Any window and any interleaving of adds and subs: the queue never underflows, a
    /// paused flow holds more than the quarter, an unpaused one is under the window, and a
    /// resume is reported exactly when the pause is lifted.
    #[kani::proof]
    #[kani::unwind(5)]
    fn flow_control_is_consistent() {
        let window: usize = kani::any();
        kani::assume((1..=1 << 20).contains(&window));
        let mut flow = Flow::new(window);
        for _ in 0..4 {
            let n: usize = kani::any();
            kani::assume(n <= 1 << 20);
            if kani::any() {
                flow.add(n);
            } else {
                kani::assume(n <= flow.buffered);
                let was = flow.paused;
                let resume = flow.sub(n);
                assert_eq!(resume, was && !flow.paused);
            }
            assert!(!flow.paused || flow.buffered > window / 4);
            assert!(flow.paused || flow.buffered < window);
        }
    }
}
