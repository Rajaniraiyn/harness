//! Response bridge: the OS backend delivers the head and pushes body chunks
//! through a [`ChunkSender`]; the application awaits the head and pulls the
//! body through [`BodyStream`] on any executor. One allocation per exchange
//! carries head, body queue, flow control and the total deadline.
//!
//! # Backend contract (head)
//!
//! Call [`ChunkSender::respond`] once with the final response head, before
//! pushing body bytes. [`ChunkSender::fail`] before that fails the head too;
//! dropping the last sender without either fails both, so the consumer
//! never hangs.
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
//!   dropped) or when the body exceeds `max_response_buffer`. The backend
//!   must abort the transfer and release OS resources.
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
use std::task::{Context, Poll};
use std::time::Instant;

use atomic_waker::AtomicWaker;
use bytes::{Bytes, BytesMut};
use futures_core::Stream;

use crate::error::{NetError, TimeoutPhase};
use crate::response::Head;

/// Max size of a coalesced tip (bytes). Larger pushes stay separate (zero-copy).
pub(crate) const COALESCE_MAX: usize = 16 * 1024;

/// Default high-water mark (pause OS read when buffered ≥ this).
pub(crate) const DEFAULT_HIGH_WATER: usize = 256 * 1024;
/// Default low-water mark (resume when buffered ≤ this).
pub(crate) const DEFAULT_LOW_WATER: usize = 64 * 1024;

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

/// Water marks for [`BodyStream`] backpressure. `0` = disabled / unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamLimits {
    pub high_water: usize,
    pub low_water: usize,
    pub max_buffer: usize,
}

impl StreamLimits {
    #[inline]
    pub(crate) const fn new(high_water: usize, low_water: usize, max_buffer: usize) -> Self {
        Self {
            high_water,
            low_water,
            max_buffer,
        }
    }
}

impl Default for StreamLimits {
    #[inline]
    fn default() -> Self {
        Self::new(DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER, 0)
    }
}

impl From<&crate::options::ClientOptions> for StreamLimits {
    #[inline]
    fn from(opts: &crate::options::ClientOptions) -> Self {
        Self {
            high_water: opts.body_high_water,
            low_water: opts.body_low_water,
            max_buffer: opts
                .max_response_buffer
                .map_or(0, |m| usize::try_from(m).unwrap_or(usize::MAX)),
        }
    }
}

/// Response head delivery.
#[derive(Default)]
enum HeadSlot {
    #[default]
    Pending,
    Ready(Result<Head, NetError>),
    Taken,
}

/// Result of [`ChunkSender::try_push_slice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pushed {
    /// Queued.
    Queued,
    /// Not queued: the consumer wants the backend paused; offer it again on resume.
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
    /// Consumer dropped the [`BodyStream`].
    cancelled: bool,
    control: Option<Control>,
}

impl State {
    fn flush_tip(&mut self) {
        if !self.tip.is_empty() {
            let tip = self.tip.split().freeze();
            self.ready.push_back(Ok(tip));
        }
    }

    #[cfg_attr(
        not(any(target_vendor = "apple", windows, test)),
        expect(dead_code, reason = "curl and JNI hand over borrowed buffers")
    )]
    fn push_bytes(&mut self, chunk: Bytes) {
        if chunk.len() >= COALESCE_MAX {
            self.flush_tip();
            self.ready.push_back(Ok(chunk));
        } else {
            self.push_slice(&chunk);
        }
    }

    fn push_slice(&mut self, chunk: &[u8]) {
        if chunk.len() >= COALESCE_MAX {
            self.flush_tip();
            self.ready.push_back(Ok(Bytes::copy_from_slice(chunk)));
            return;
        }
        if self.tip.len() + chunk.len() > COALESCE_MAX {
            self.flush_tip();
        }
        self.tip.extend_from_slice(chunk);
    }

    fn pop(&mut self) -> Option<Result<Bytes, NetError>> {
        if let Some(item) = self.ready.pop_front() {
            return Some(item);
        }
        (!self.tip.is_empty()).then(|| Ok(self.tip.split().freeze()))
    }

    /// Enter the terminal state; returns the control so it is dropped / called
    /// outside the lock.
    fn terminate(&mut self, err: Option<NetError>) -> Option<Control> {
        if self.closed {
            return None;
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
        self.control.take()
    }
}

struct Shared {
    state: Mutex<State>,
    waker: AtomicWaker,
    limits: StreamLimits,
    /// Live [`ChunkSender`] clones; the last drop without close fails the stream.
    senders: AtomicUsize,
}

impl Shared {
    #[inline]
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("body state lock poisoned")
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

    #[inline]
    fn low_water(&self) -> usize {
        // Resume strictly below high-water (a misconfigured low ≥ high would stall).
        self.limits
            .low_water
            .min(self.limits.high_water.saturating_sub(1))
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
        s.control = Some(control);
        let pause = s.paused.then(|| s.control.clone()).flatten();
        drop(s);
        if let Some(control) = pause {
            self.shared.apply_flow(&control, true);
        }
    }

    /// Deliver the final response head (once; later calls are ignored).
    pub(crate) fn respond(&self, head: Head) {
        let mut s = self.shared.lock();
        if matches!(s.head, HeadSlot::Pending) {
            s.head = HeadSlot::Ready(Ok(head));
            drop(s);
            self.shared.waker.wake();
        }
    }

    /// `true` until [`Self::respond`] / a terminal call delivered the head.
    #[cfg_attr(
        not(any(target_os = "android", test)),
        expect(dead_code, reason = "Android's callbacks may deliver the head twice")
    )]
    pub(crate) fn head_pending(&self) -> bool {
        matches!(self.shared.lock().head, HeadSlot::Pending)
    }

    /// Queue an owned chunk (large chunks pass through zero-copy).
    #[cfg_attr(
        not(any(target_vendor = "apple", windows, test)),
        expect(dead_code, reason = "curl and JNI hand over borrowed buffers")
    )]
    pub(crate) fn push(&self, chunk: Bytes) {
        if !chunk.is_empty() {
            self.push_with(chunk.len(), false, |s| s.push_bytes(chunk));
        }
    }

    /// Copy a borrowed OS buffer straight into the queue (one copy total).
    #[cfg_attr(
        all(all(target_os = "linux", not(target_os = "android")), not(test)),
        expect(dead_code, reason = "curl uses try_push_slice")
    )]
    pub(crate) fn push_slice(&self, chunk: &[u8]) {
        if !chunk.is_empty() {
            self.push_with(chunk.len(), false, |s| s.push_slice(chunk));
        }
    }

    /// One-lock push for pull-style backends (curl write callback): refuses
    /// the chunk while paused instead of queueing it.
    #[cfg_attr(
        not(any(all(target_os = "linux", not(target_os = "android")), test)),
        expect(dead_code, reason = "only curl's write callback can refuse a chunk")
    )]
    pub(crate) fn try_push_slice(&self, chunk: &[u8]) -> Pushed {
        self.push_with(chunk.len(), true, |s| s.push_slice(chunk))
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "one internal switch")]
    fn push_with(
        &self,
        len: usize,
        refuse_paused: bool,
        append: impl FnOnce(&mut State),
    ) -> Pushed {
        let shared = &*self.shared;
        let max = shared.limits.max_buffer;
        let high = shared.limits.high_water;
        let (pause, cancel) = {
            let mut s = shared.lock();
            if s.closed {
                return Pushed::Closed;
            }
            if refuse_paused && s.paused {
                return Pushed::Paused;
            }
            if len == 0 {
                return Pushed::Queued;
            }
            if max > 0 && s.buffered.saturating_add(len) > max {
                (None, s.terminate(Some(NetError::BodyLimit(max as u64))))
            } else {
                append(&mut s);
                s.buffered += len;
                let pause = (high > 0 && !s.paused && s.buffered >= high)
                    .then(|| {
                        s.paused = true;
                        s.control.clone()
                    })
                    .flatten();
                (pause, None)
            }
        };
        shared.waker.wake();
        let pushed = if cancel.is_some() {
            Pushed::Closed
        } else {
            Pushed::Queued
        };
        if let Some(control) = cancel {
            control.cancel();
        }
        if let Some(control) = pause {
            shared.apply_flow(&control, true);
        }
        pushed
    }

    /// Terminal error (delivered after already-queued chunks).
    pub(crate) fn fail(&self, err: NetError) {
        let control = self.shared.lock().terminate(Some(err));
        self.shared.waker.wake();
        drop(control);
    }

    /// Clean end-of-stream.
    pub(crate) fn close(&self) {
        let control = self.shared.lock().terminate(None);
        self.shared.waker.wake();
        drop(control);
    }

    /// `true` once closed, failed, over the buffer limit, or cancelled by the
    /// consumer — the backend should stop delivering data.
    #[cfg_attr(
        all(any(windows, target_vendor = "apple"), not(test)),
        expect(dead_code, reason = "WinHTTP / NSURLSession react to BodyControl only")
    )]
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.lock().closed
    }

    /// Current flow-control level (`true` = consumer wants the backend paused).
    #[cfg_attr(
        all(any(windows, target_vendor = "apple"), not(test)),
        expect(dead_code, reason = "WinHTTP / NSURLSession react to BodyControl only")
    )]
    pub(crate) fn is_paused(&self) -> bool {
        self.shared.lock().paused
    }
}

/// Streaming response body (`futures_core::Stream<Item = Result<Bytes, NetError>>`).
///
/// Dropping it before the end cancels the underlying transfer.
pub struct BodyStream {
    shared: Arc<Shared>,
    /// Total deadline ([`crate::Timeouts::total`]); expiry fails the stream
    /// and cancels the transfer.
    deadline: Option<rt::Sleep>,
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
        Self::pair_with(StreamLimits::default())
    }

    pub(crate) fn pair_with(limits: StreamLimits) -> (ChunkSender, Self) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            waker: AtomicWaker::new(),
            limits,
            senders: AtomicUsize::new(1),
        });
        (
            ChunkSender {
                shared: Arc::clone(&shared),
            },
            Self {
                shared,
                deadline: None,
            },
        )
    }

    /// Fail with [`TimeoutPhase::Total`] (and cancel the transfer) at `at`.
    pub(crate) fn set_deadline(&mut self, at: Instant) {
        self.deadline = Some(rt::sleep_until(at));
    }

    /// Await the response head.
    pub(crate) fn poll_head(&mut self, cx: &mut Context<'_>) -> Poll<Result<Head, NetError>> {
        loop {
            let mut s = self.shared.lock();
            match std::mem::take(&mut s.head) {
                HeadSlot::Ready(head) => {
                    s.head = HeadSlot::Taken;
                    return Poll::Ready(head);
                }
                HeadSlot::Taken => {
                    s.head = HeadSlot::Taken;
                    return Poll::Ready(Err(NetError::Cancelled));
                }
                HeadSlot::Pending => {}
            }
            // Registered under the lock: `respond` after this point wakes us.
            self.shared.waker.register(cx.waker());
            drop(s);
            if !self.poll_deadline(cx) {
                return Poll::Pending;
            }
        }
    }

    /// `true` when the deadline fired (the stream is now terminated).
    fn poll_deadline(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(sleep) = &mut self.deadline else {
            return false;
        };
        if Pin::new(sleep).poll(cx).is_pending() {
            return false;
        }
        self.deadline = None;
        let control = self
            .shared
            .lock()
            .terminate(Some(NetError::timeout(TimeoutPhase::Total)));
        if let Some(control) = control {
            control.cancel();
        }
        true
    }

    /// An already-finished empty body.
    pub fn empty() -> Self {
        let (tx, rx) = Self::pair_with(StreamLimits::new(0, 0, 0));
        tx.close();
        rx
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let shared = Arc::clone(&this.shared);
        let low = shared.low_water();
        let mut s = shared.lock();
        let item = loop {
            if let Some(item) = s.pop() {
                break item;
            }
            if s.closed {
                drop(s);
                this.deadline = None;
                return Poll::Ready(None);
            }
            // Registered under the lock: a push after this point wakes us.
            shared.waker.register(cx.waker());
            drop(s);
            if !this.poll_deadline(cx) {
                return Poll::Pending;
            }
            s = shared.lock();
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

    fn size_hint(&self) -> (usize, Option<usize>) {
        let s = self.shared.lock();
        let n = s.ready.len() + usize::from(!s.tip.is_empty());
        (n, if s.closed { Some(n) } else { None })
    }
}

impl Drop for BodyStream {
    fn drop(&mut self) {
        let control = {
            let mut s = self.shared.lock();
            s.cancelled = true;
            // Free buffered memory now, not when the backend lets go.
            s.ready = VecDeque::new();
            s.tip = BytesMut::new();
            s.buffered = 0;
            let was_open = !s.closed;
            s.terminate(None).filter(|_| was_open)
        };
        if let Some(control) = control {
            control.cancel();
        }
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

    #[test]
    fn pressure_high_then_low() {
        let (tx, mut rx) = BodyStream::pair_with(StreamLimits::new(8, 2, 0));
        let p = probe(&tx);
        tx.push(Bytes::from_static(b"1234"));
        assert_eq!(p.pauses.load(Ordering::SeqCst), 0);
        tx.push(Bytes::from_static(b"5678"));
        assert_eq!(p.pauses.load(Ordering::SeqCst), 1);
        assert!(tx.is_paused());
        // Coalesced into one 8-byte chunk → drains to 0 ≤ low → resume.
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.len() == 8));
        assert_eq!(p.resumes.load(Ordering::SeqCst), 1);
        assert!(!p.paused.load(Ordering::SeqCst));
    }

    #[test]
    fn zero_low_water_still_resumes() {
        let (tx, mut rx) = BodyStream::pair_with(StreamLimits::new(4, 0, 0));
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
        tx.push_slice(b"cd");
        let big = Bytes::from(vec![7u8; COALESCE_MAX]);
        let ptr = big.as_ptr();
        tx.push(big);
        tx.close();
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"abcd"));
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ptr() == ptr));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn max_buffer_fails_and_cancels_backend() {
        let (tx, mut rx) = BodyStream::pair_with(StreamLimits::new(0, 0, 4));
        let p = probe(&tx);
        tx.push(Bytes::from_static(b"12"));
        tx.push(Bytes::from_static(b"345"));
        assert!(tx.is_closed());
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.as_ref() == b"12"));
        assert!(matches!(
            poll(&mut rx),
            Poll::Ready(Some(Err(NetError::BodyLimit(4))))
        ));
        assert!(matches!(poll(&mut rx), Poll::Ready(None)));
    }

    #[test]
    fn no_ok_after_err_or_close() {
        let (tx, mut rx) = BodyStream::pair();
        tx.push_slice(b"a");
        tx.fail(NetError::Cancelled);
        tx.push_slice(b"late");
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
        tx.push_slice(b"x");
        drop(rx);
        assert_eq!(p.cancels.load(Ordering::SeqCst), 1);
        assert!(tx.is_closed());
        tx.push_slice(b"ignored");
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
        let (tx, mut rx) = BodyStream::pair_with(StreamLimits::new(64, 16, 1 << 20));
        let p = probe(&tx);
        let producer = std::thread::spawn(move || {
            for _ in 0..20_000 {
                tx.push_slice(b"0123456789");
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
    fn head_then_body_and_refused_push() {
        let (tx, mut rx) = BodyStream::pair_with(StreamLimits::new(4, 1, 0));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(rx.poll_head(&mut cx).is_pending());
        assert!(tx.head_pending());
        tx.respond(Head::new(200, http::HeaderMap::new(), None).unwrap());
        assert!(!tx.head_pending());
        assert!(matches!(rx.poll_head(&mut cx), Poll::Ready(Ok(h)) if h.status == 200));
        assert_eq!(tx.try_push_slice(b"1234"), Pushed::Queued);
        assert_eq!(tx.try_push_slice(b"5"), Pushed::Paused, "over high water");
        assert!(matches!(poll(&mut rx), Poll::Ready(Some(Ok(b))) if b.len() == 4));
        assert_eq!(tx.try_push_slice(b"5"), Pushed::Queued);
        drop(rx);
        assert_eq!(tx.try_push_slice(b"6"), Pushed::Closed);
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
    fn body_is_send_sync() {
        fn check<T: Send + Sync + Unpin>() {}
        check::<BodyStream>();
        check::<ChunkSender>();
    }
}
