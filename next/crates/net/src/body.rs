//! The one body type, for requests and responses.

use std::{
    fmt,
    future::poll_fn,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;

use crate::{BoxStream, Error, Kind, exchange::Receiver};

/// A request or response body: a [`Stream`](futures_core::Stream) of non-empty [`Bytes`] chunks.
///
/// Invariants of the stream: chunks are never empty; `None` is a clean end and the stream is
/// fused (it stays `None` after the end or after an error); a short or long body against a
/// declared length, or a lost connection, is one `Some(Err(Protocol))` before `None`.
/// Dropping a `Body` cancels the transfer behind it.
pub struct Body {
    repr: Repr,
}

enum Repr {
    /// No bytes. Also the state of every body that has finished.
    Empty,
    /// All bytes in memory, yielded once.
    Full(Bytes),
    /// Bytes produced over time, with the declared total length when known.
    Stream {
        stream: BoxStream<'static, Result<Bytes, Error>>,
        len: Option<u64>,
    },
    /// A response body fed by a transport's exchange sender, with the declared length.
    #[cfg_attr(
        not(any(test, windows, target_os = "linux", target_os = "android")),
        expect(
            dead_code,
            reason = "the Apple (U8) and Android (U7) transports make none yet"
        )
    )]
    Exchange { rx: Receiver, len: Option<u64> },
}

impl Body {
    /// A body with no bytes.
    #[must_use]
    pub const fn empty() -> Self {
        Self { repr: Repr::Empty }
    }

    /// A body held in memory; it can be replayed across redirects.
    pub fn full(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        if bytes.is_empty() {
            Self::empty()
        } else {
            Self {
                repr: Repr::Full(bytes),
            }
        }
    }

    /// A body produced by `stream`, with the exact total length `len` when it is known.
    ///
    /// Empty chunks the stream yields are skipped. A declared `len` is checked by the
    /// [`Client`](crate::Client) against the bytes that actually flow.
    pub fn from_stream(
        stream: impl futures_core::Stream<Item = Result<Bytes, Error>> + Send + 'static,
        len: Option<u64>,
    ) -> Self {
        Self {
            repr: Repr::Stream {
                stream: Box::pin(stream),
                len,
            },
        }
    }

    /// The body of a transport's exchange.
    #[cfg_attr(
        not(any(test, windows, target_os = "linux", target_os = "android")),
        expect(
            dead_code,
            reason = "the Apple (U8) and Android (U7) transports make none yet"
        )
    )]
    pub(crate) fn from_exchange(rx: Receiver, len: Option<u64>) -> Self {
        Self {
            repr: Repr::Exchange { rx, len },
        }
    }

    /// The receiver of an exchange body.
    #[cfg(test)]
    pub(crate) fn into_receiver(self) -> Option<Receiver> {
        match self.repr {
            Repr::Exchange { rx, .. } => Some(rx),
            _ => None,
        }
    }

    /// A second copy of a replayable body (empty or in memory); `None` for a streaming one.
    pub(crate) fn replica(&self) -> Option<Self> {
        match &self.repr {
            Repr::Empty => Some(Self::empty()),
            Repr::Full(bytes) => Some(Self::full(bytes.clone())),
            Repr::Stream { .. } | Repr::Exchange { .. } => None,
        }
    }

    /// The bytes of an in-memory body; `None` for an empty or streaming one.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn in_memory(&self) -> Option<&Bytes> {
        match &self.repr {
            Repr::Full(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// The exact length in bytes when known; the length still to be yielded for in-memory bodies.
    #[must_use]
    #[expect(
        clippy::len_without_is_empty,
        reason = "the declared length: unknown is not empty"
    )]
    pub fn len(&self) -> Option<u64> {
        match &self.repr {
            Repr::Empty => Some(0),
            Repr::Full(bytes) => Some(bytes.len() as u64),
            Repr::Stream { len, .. } | Repr::Exchange { len, .. } => *len,
        }
    }

    /// Whether the body can be sent again unchanged: it is empty or held in memory.
    #[must_use]
    pub fn is_replayable(&self) -> bool {
        matches!(self.repr, Repr::Empty | Repr::Full(_))
    }

    /// Reads the whole body into one buffer of at most `limit` bytes.
    ///
    /// A body that is a single chunk is returned without copying.
    ///
    /// # Errors
    ///
    /// [`Kind::BodyLimit`] when the body is (or declares itself) longer than `limit`, or the
    /// error the body's stream yields.
    pub async fn collect(mut self, limit: NonZeroUsize) -> Result<Bytes, Error> {
        let limit = limit.get();
        if self.len().is_some_and(|len| len > limit as u64) {
            return Err(over_limit());
        }
        let Some(first) = self.next_chunk().await else {
            return Ok(Bytes::new());
        };
        let first = first?;
        if first.len() > limit {
            return Err(over_limit());
        }
        let Some(second) = self.next_chunk().await else {
            return Ok(first);
        };
        let second = second?;
        let declared = self.len().map(|len| usize::try_from(len).unwrap_or(limit));
        let reserve = declared.map_or(first.len() + second.len(), |len| len.min(limit));
        let mut buf = Vec::with_capacity(reserve);
        buf.extend_from_slice(&first);
        let mut next = Some(second);
        while let Some(chunk) = next {
            if chunk.len() > limit - buf.len() {
                return Err(over_limit());
            }
            buf.extend_from_slice(&chunk);
            next = self.next_chunk().await.transpose()?;
        }
        Ok(Bytes::from(buf))
    }

    async fn next_chunk(&mut self) -> Option<Result<Bytes, Error>> {
        poll_fn(|cx| futures_core::Stream::poll_next(Pin::new(&mut *self), cx)).await
    }
}

/// Consecutive empty chunks one poll skips before it yields.
const EMPTY_BUDGET: u32 = 64;

fn over_limit() -> Error {
    Error::new(Kind::BodyLimit, "body exceeds the limit")
}

impl futures_core::Stream for Body {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        // A stream of nothing but empty chunks must not hold the executor: after a budget of
        // them the poll yields with a self-wake.
        let mut empty = 0;
        match &mut this.repr {
            Repr::Empty => Poll::Ready(None),
            Repr::Full(bytes) => {
                let bytes = std::mem::take(bytes);
                this.repr = Repr::Empty;
                Poll::Ready((!bytes.is_empty()).then_some(Ok(bytes)))
            }
            Repr::Exchange { rx, .. } => {
                let polled = rx.poll_next(cx);
                if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
                    this.repr = Repr::Empty;
                }
                polled
            }
            Repr::Stream { stream, .. } => loop {
                match stream.as_mut().poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => {
                        empty += 1;
                        if empty == EMPTY_BUDGET {
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                    }
                    Poll::Ready(Some(Ok(chunk))) => return Poll::Ready(Some(Ok(chunk))),
                    Poll::Ready(Some(Err(error))) => {
                        this.repr = Repr::Empty;
                        return Poll::Ready(Some(Err(error)));
                    }
                    Poll::Ready(None) => {
                        this.repr = Repr::Empty;
                        return Poll::Ready(None);
                    }
                }
            },
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.repr {
            Repr::Empty => (0, Some(0)),
            Repr::Full(_) => (1, Some(1)),
            Repr::Stream { .. } | Repr::Exchange { .. } => (0, None),
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.repr {
            Repr::Empty => "empty",
            Repr::Full(_) => "full",
            Repr::Stream { .. } => "stream",
            Repr::Exchange { .. } => "exchange",
        };
        f.debug_struct("Body")
            .field("kind", &kind)
            .field("len", &self.len())
            .finish()
    }
}

impl Default for Body {
    fn default() -> Self {
        Self::empty()
    }
}

impl From<Bytes> for Body {
    fn from(bytes: Bytes) -> Self {
        Self::full(bytes)
    }
}

impl From<Vec<u8>> for Body {
    fn from(bytes: Vec<u8>) -> Self {
        Self::full(bytes)
    }
}

impl From<String> for Body {
    fn from(text: String) -> Self {
        Self::full(text)
    }
}

impl From<&'static str> for Body {
    fn from(text: &'static str) -> Self {
        Self::full(Bytes::from_static(text.as_bytes()))
    }
}

impl From<&'static [u8]> for Body {
    fn from(bytes: &'static [u8]) -> Self {
        Self::full(Bytes::from_static(bytes))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::Future,
        sync::Arc,
        task::{Wake, Waker},
        thread::{self, Thread},
    };

    use super::*;

    struct Unparker(Thread);

    impl Wake for Unparker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(Unparker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
            thread::park();
        }
    }

    /// Yields its items in order, then `None` (and keeps going if polled again).
    struct Items(VecDeque<Result<Bytes, Error>>);

    impl futures_core::Stream for Items {
        type Item = Result<Bytes, Error>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn items(items: Vec<Result<Bytes, Error>>) -> Items {
        Items(items.into())
    }

    #[expect(clippy::unnecessary_wraps, reason = "builds stream items")]
    fn ok(s: &'static str) -> Result<Bytes, Error> {
        Ok(Bytes::from_static(s.as_bytes()))
    }

    fn next(body: &mut Body) -> Option<Result<Bytes, Error>> {
        block_on(body.next_chunk())
    }

    fn limit(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).expect("non-zero")
    }

    #[test]
    fn empty_and_full() {
        let mut empty = Body::empty();
        assert_eq!(empty.len(), Some(0));
        assert!(empty.is_replayable());
        assert!(next(&mut empty).is_none());

        let mut full = Body::from("abc");
        assert_eq!(full.len(), Some(3));
        assert!(full.is_replayable());
        assert_eq!(next(&mut full).unwrap().unwrap(), "abc");
        assert!(next(&mut full).is_none());

        let mut blank = Body::full(Vec::new());
        assert!(next(&mut blank).is_none());
    }

    #[test]
    fn stream_skips_empty_chunks() {
        let mut body = Body::from_stream(items(vec![ok(""), ok("a"), ok(""), ok("b")]), Some(2));
        assert_eq!(body.len(), Some(2));
        assert!(!body.is_replayable());
        assert_eq!(next(&mut body).unwrap().unwrap(), "a");
        assert_eq!(next(&mut body).unwrap().unwrap(), "b");
        assert!(next(&mut body).is_none());
    }

    #[test]
    fn stream_is_fused_after_end_and_error() {
        let mut ended = Body::from_stream(items(vec![ok("a")]), None);
        assert!(next(&mut ended).is_some());
        assert!(next(&mut ended).is_none());
        assert!(next(&mut ended).is_none());

        let failure = Error::new(Kind::Protocol, "truncated");
        let mut failed = Body::from_stream(items(vec![Err(failure), ok("late")]), None);
        assert_eq!(next(&mut failed).unwrap().unwrap_err(), failure);
        assert!(next(&mut failed).is_none());
        assert!(next(&mut failed).is_none());
    }

    #[test]
    fn collect_respects_the_limit() {
        let one = Body::from_stream(items(vec![ok("abcd")]), None);
        assert_eq!(block_on(one.collect(limit(4))).unwrap(), "abcd");

        let many = Body::from_stream(items(vec![ok("ab"), ok("cd"), ok("e")]), None);
        assert_eq!(block_on(many.collect(limit(5))).unwrap(), "abcde");

        let over = Body::from_stream(items(vec![ok("ab"), ok("cd"), ok("e")]), None);
        assert_eq!(
            block_on(over.collect(limit(4))).unwrap_err().kind,
            Kind::BodyLimit
        );

        let declared = Body::from_stream(items(vec![ok("ab")]), Some(99));
        assert_eq!(
            block_on(declared.collect(limit(4))).unwrap_err().kind,
            Kind::BodyLimit
        );

        assert_eq!(block_on(Body::empty().collect(limit(1))).unwrap(), "");
    }

    #[test]
    fn endless_empty_chunks_yield_to_the_executor() {
        struct Empties;

        impl futures_core::Stream for Empties {
            type Item = Result<Bytes, Error>;

            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Ready(Some(Ok(Bytes::new())))
            }
        }

        let mut body = Body::from_stream(Empties, None);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(futures_core::Stream::poll_next(Pin::new(&mut body), &mut cx).is_pending());
    }

    #[test]
    fn collect_returns_a_single_chunk_without_copying() {
        let bytes = Bytes::from(vec![7_u8; 16]);
        let ptr = bytes.as_ptr();
        let got = block_on(Body::from(bytes).collect(limit(16))).unwrap();
        assert_eq!(got.as_ptr(), ptr);
    }

    #[test]
    fn debug_never_shows_contents() {
        let shown = format!("{:?}", Body::from("secret"));
        assert!(shown.contains("full") && shown.contains('6') && !shown.contains("secret"));
    }

    #[test]
    fn body_is_send_and_unpin() {
        fn check<T: Send + Unpin>() {}
        check::<Body>();
    }
}
