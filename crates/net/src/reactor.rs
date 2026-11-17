//! OS callback pushes chunks; the app executor pulls via [`BodyStream`].
//!
//! Adjacent small OK chunks coalesce into a mutable tip (one grow, freeze on
//! pop / flush). Pressure hooks run outside the queue lock.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use bytes::{Bytes, BytesMut};
use futures_core::Stream;

use crate::error::NetError;
use crate::util::lock;

/// Max size of a coalesced tip (bytes). Larger pushes stay separate.
pub const COALESCE_MAX: usize = 16 * 1024;

/// Default high-water mark (pause OS read when buffered ≥ this).
pub const DEFAULT_HIGH_WATER: usize = 256 * 1024;
/// Default low-water mark (resume when buffered ≤ this).
pub const DEFAULT_LOW_WATER: usize = 64 * 1024;

/// Flow-control signal from the bridge into the OS backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Pressure {
    High = 0,
    Low = 1,
}

type PressureFn = Arc<dyn Fn(Pressure) + Send + Sync>;

struct Queue {
    /// Finished chunks ready for the consumer.
    ready: VecDeque<Result<Bytes, NetError>>,
    /// Open OK tip — extended in place until full, then frozen into `ready`.
    tip: Option<BytesMut>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            ready: VecDeque::new(),
            tip: None,
        }
    }

    fn flush_tip(&mut self) {
        if let Some(tip) = self.tip.take()
            && !tip.is_empty()
        {
            self.ready.push_back(Ok(tip.freeze()));
        }
    }

    fn push_ok(&mut self, chunk: Bytes) {
        let len = chunk.len();
        if len >= COALESCE_MAX {
            self.flush_tip();
            self.ready.push_back(Ok(chunk));
            return;
        }
        match self.tip.as_mut() {
            Some(tip) if tip.len() + len <= COALESCE_MAX => {
                tip.extend_from_slice(&chunk);
            }
            Some(_) => {
                self.flush_tip();
                // Reclaim uniquely-owned slabs when possible (avoids a second copy).
                self.tip = Some(BytesMut::from(chunk));
            }
            None => {
                self.tip = Some(BytesMut::from(chunk));
            }
        }
    }

    fn push_err(&mut self, err: NetError) {
        self.flush_tip();
        self.ready.push_back(Err(err));
    }

    fn pop(&mut self) -> Option<Result<Bytes, NetError>> {
        if let Some(item) = self.ready.pop_front() {
            return Some(item);
        }
        self.tip
            .take()
            .filter(|t| !t.is_empty())
            .map(|t| Ok(t.freeze()))
    }
}

struct Shared {
    queue: Mutex<Queue>,
    waker: AtomicWaker,
    closed: AtomicBool,
    buffered: AtomicUsize,
    high_water: AtomicUsize,
    low_water: AtomicUsize,
    /// Hard cap on total buffered body bytes (`0` = unlimited).
    max_buffer: AtomicUsize,
    paused: AtomicBool,
    pressure: Mutex<Option<PressureFn>>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("buffered", &self.buffered.load(Ordering::Relaxed))
            .field("high_water", &self.high_water.load(Ordering::Relaxed))
            .field("low_water", &self.low_water.load(Ordering::Relaxed))
            .field("max_buffer", &self.max_buffer.load(Ordering::Relaxed))
            .field("paused", &self.paused.load(Ordering::Relaxed))
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            queue: Mutex::new(Queue::new()),
            waker: AtomicWaker::new(),
            closed: AtomicBool::new(false),
            buffered: AtomicUsize::new(0),
            high_water: AtomicUsize::new(0),
            low_water: AtomicUsize::new(0),
            max_buffer: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            pressure: Mutex::new(None),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkSender {
    shared: Arc<Shared>,
}

impl ChunkSender {
    pub(crate) fn push(&self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        let len = chunk.len();
        let max = self.shared.max_buffer.load(Ordering::Acquire);
        if max > 0 {
            let next = self
                .shared
                .buffered
                .load(Ordering::Acquire)
                .saturating_add(len);
            if next > max {
                self.fail(NetError::Protocol(format!(
                    "response body exceeded limit of {max} bytes"
                )));
                return;
            }
        }

        lock(&self.shared.queue).push_ok(chunk);

        let buffered = self.shared.buffered.fetch_add(len, Ordering::AcqRel) + len;
        self.maybe_high(buffered);
        self.shared.waker.wake();
    }

    pub(crate) fn fail(&self, err: NetError) {
        {
            let mut q = lock(&self.shared.queue);
            q.push_err(err);
            self.shared.closed.store(true, Ordering::Release);
        }
        self.shared.waker.wake();
    }

    pub(crate) fn close(&self) {
        lock(&self.shared.queue).flush_tip();
        self.shared.closed.store(true, Ordering::Release);
        self.shared.waker.wake();
    }

    #[inline]
    fn pressure_hook(&self) -> Option<PressureFn> {
        lock(&self.shared.pressure).clone()
    }

    fn maybe_high(&self, buffered: usize) {
        let high = self.shared.high_water.load(Ordering::Acquire);
        if high == 0 || buffered < high {
            return;
        }
        if self
            .shared
            .paused
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && let Some(hook) = self.pressure_hook()
        {
            hook(Pressure::High);
        }
    }
}

#[derive(Debug)]
pub struct BodyStream {
    shared: Arc<Shared>,
}

/// Water marks for [`BodyStream`] backpressure. `0` = disabled / unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamLimits {
    pub high_water: usize,
    pub low_water: usize,
    pub max_buffer: usize,
}

impl StreamLimits {
    #[inline]
    pub const fn new(high_water: usize, low_water: usize, max_buffer: usize) -> Self {
        Self {
            high_water,
            low_water,
            max_buffer,
        }
    }

    #[inline]
    pub const fn unbounded() -> Self {
        Self::new(0, 0, 0)
    }

    #[inline]
    pub const fn defaults() -> Self {
        Self::new(DEFAULT_HIGH_WATER, DEFAULT_LOW_WATER, 0)
    }

    /// High-water as [`NonZeroUsize`] when enabled.
    #[inline]
    pub const fn high_water_nz(self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(self.high_water)
    }

    /// Low-water as [`NonZeroUsize`] when enabled.
    #[inline]
    pub const fn low_water_nz(self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(self.low_water)
    }

    /// Max buffer as [`NonZeroUsize`] when capped.
    #[inline]
    pub const fn max_buffer_nz(self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(self.max_buffer)
    }
}

impl Default for StreamLimits {
    #[inline]
    fn default() -> Self {
        Self::defaults()
    }
}

impl From<&crate::options::ClientOptions> for StreamLimits {
    #[inline]
    fn from(opts: &crate::options::ClientOptions) -> Self {
        Self {
            high_water: opts.body_high_water,
            low_water: opts.body_low_water,
            max_buffer: opts.max_response_buffer.unwrap_or(0) as usize,
        }
    }
}

impl BodyStream {
    pub(crate) fn pair() -> (ChunkSender, Self) {
        Self::pair_with(StreamLimits::default())
    }

    pub(crate) fn pair_with(limits: StreamLimits) -> (ChunkSender, Self) {
        let shared = Arc::new(Shared {
            high_water: AtomicUsize::new(limits.high_water),
            low_water: AtomicUsize::new(limits.low_water),
            max_buffer: AtomicUsize::new(limits.max_buffer),
            ..Shared::default()
        });
        (
            ChunkSender {
                shared: Arc::clone(&shared),
            },
            Self { shared },
        )
    }

    pub(crate) fn set_pressure_hook_on_sender<F>(tx: &ChunkSender, hook: F)
    where
        F: Fn(Pressure) + Send + Sync + 'static,
    {
        *lock(&tx.shared.pressure) = Some(Arc::new(hook));
    }

    pub fn empty() -> Self {
        let (tx, rx) = Self::pair();
        tx.close();
        rx
    }

    #[inline]
    fn pressure_hook(&self) -> Option<PressureFn> {
        lock(&self.shared.pressure).clone()
    }

    fn after_pop(&self, len: usize) {
        let prev = self.shared.buffered.fetch_sub(len, Ordering::AcqRel);
        let now = prev.saturating_sub(len);
        let low = self.shared.low_water.load(Ordering::Acquire);
        if low == 0 || now > low {
            return;
        }
        if self
            .shared
            .paused
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && let Some(hook) = self.pressure_hook()
        {
            hook(Pressure::Low);
        }
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(item) = lock(&self.shared.queue).pop() {
            if let Ok(ref b) = item {
                self.after_pop(b.len());
            }
            return Poll::Ready(Some(item));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }

        self.shared.waker.register(cx.waker());

        if let Some(item) = lock(&self.shared.queue).pop() {
            if let Ok(ref b) = item {
                self.after_pop(b.len());
            }
            return Poll::Ready(Some(item));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    #[cfg(test)]
    pub fn pressure_high_then_low() {
        use futures_core::Stream;
        use std::sync::atomic::AtomicUsize;
        use std::task::{Context, Waker};

        let limits = StreamLimits::new(8, 2, 0);
        let (tx, mut rx) = BodyStream::pair_with(limits);
        let highs = Arc::new(AtomicUsize::new(0));
        let lows = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&highs);
        let l = Arc::clone(&lows);
        BodyStream::set_pressure_hook_on_sender(&tx, move |p| match p {
            Pressure::High => {
                h.fetch_add(1, Ordering::SeqCst);
            }
            Pressure::Low => {
                l.fetch_add(1, Ordering::SeqCst);
            }
        });
        tx.push(Bytes::from_static(b"12345678"));
        assert!(highs.load(Ordering::SeqCst) == 1);
        let mut cx = Context::from_waker(Waker::noop());
        let _ = Pin::new(&mut rx).poll_next(&mut cx);
        assert!(lows.load(Ordering::SeqCst) == 1);
    }

    #[cfg(test)]
    pub fn coalesces_small_chunks() {
        use futures_core::Stream;
        use std::task::{Context, Waker};

        let (tx, mut rx) = BodyStream::pair();
        tx.push(Bytes::from_static(b"ab"));
        tx.push(Bytes::from_static(b"cd"));
        tx.close();
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(&mut rx).poll_next(&mut cx) {
            Poll::Ready(Some(Ok(b))) => {
                assert!(b.as_ref() == b"abcd");
            }
            _ => panic!("expected coalesced chunk"),
        }
    }

    #[cfg(test)]
    pub fn max_buffer_fails() {
        use futures_core::Stream;
        use std::task::{Context, Waker};

        let limits = StreamLimits::new(0, 0, 4);
        let (tx, mut rx) = BodyStream::pair_with(limits);
        tx.push(Bytes::from_static(b"12345"));
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(&mut rx).poll_next(&mut cx) {
            Poll::Ready(Some(Err(NetError::Protocol(_)))) => {}
            _ => panic!("expected protocol error"),
        }
    }

    pub fn const_limits() {
        const L: StreamLimits = StreamLimits::defaults();
        const {
            assert!(L.high_water == DEFAULT_HIGH_WATER);
        }
        assert!(L.high_water_nz().is_some());
        assert!(StreamLimits::unbounded().max_buffer_nz().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn pressure_high_then_low() {
        checks::pressure_high_then_low();
    }

    #[test]
    fn coalesces_small_chunks() {
        checks::coalesces_small_chunks();
    }

    #[test]
    fn max_buffer_fails() {
        checks::max_buffer_fails();
    }

    #[test]
    fn const_limits() {
        checks::const_limits();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn const_limits() {
        super::checks::const_limits();
    }
}
