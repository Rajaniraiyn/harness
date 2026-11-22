//! Framing: turning a body stream into a stream of frames (SSE events,
//! lines), one frame at a time, across chunk boundaries.
//!
//! A [`FrameDecoder`] is pull-based: [`feed`](FrameDecoder::feed) hands it
//! a chunk and [`next_frame`](FrameDecoder::next_frame) scans it lazily, so
//! nothing is queued per frame. [`Frames`] drives one over a
//! [`BodyStream`]. Framing is separate from decoding a frame's payload: a
//! JSON-lines body is `body.frames(LineDecoder::default())`, each line then
//! decoded with a [`crate::Decode`] codec.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use futures_core::Stream;

use crate::error::NetError;
use crate::reactor::{BodyStream, HIGH_WATER};

/// Body bytes one [`Frames::poll_next`] feeds its decoder without finding a
/// frame before it yields (waking itself): a stream of SSE comments or of
/// one huge line cannot hold its executor thread for longer than scanning
/// one flow-control window takes. A frame ends the poll anyway.
const POLL_BUDGET: usize = HIGH_WATER;

/// An incremental, pull-based frame decoder.
pub trait FrameDecoder {
    /// One decoded frame.
    type Frame;

    /// Hand over the next chunk. An unscanned remainder of the previous
    /// chunk is kept in front of it.
    fn feed(&mut self, chunk: Bytes);

    /// The next complete frame in the fed input; `None` = feed more.
    ///
    /// # Errors
    /// Malformed or oversized input; the stream ends with it.
    fn next_frame(&mut self) -> Result<Option<Self::Frame>, NetError>;

    /// End of input: the final frame, if the format allows one to end
    /// unterminated (lines do; an unterminated SSE event is discarded).
    /// [`Frames`] calls it at most once, after a clean end of the body,
    /// and never touches the decoder after it or after an error.
    ///
    /// # Errors
    /// The decoder rejects the trailing input.
    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError>;
}

/// The frames of a [`BodyStream`] (from [`BodyStream::frames`]).
///
/// Frames are decoded straight out of each body chunk: once a chunk is in
/// hand, `poll_next` takes no lock and touches no waker until it is
/// drained. The first error ends the stream and releases the transfer.
#[derive(Debug)]
pub struct Frames<D> {
    body: BodyStream,
    decoder: D,
    done: bool,
}

impl<D: FrameDecoder> Frames<D> {
    pub(crate) fn new(body: BodyStream, decoder: D) -> Self {
        Self {
            body,
            decoder,
            done: false,
        }
    }

    /// The decoder, for state it keeps across frames (e.g. the SSE last
    /// event id and retry for a reconnect).
    #[inline]
    pub fn decoder(&self) -> &D {
        &self.decoder
    }

    /// Terminal error: nothing follows it, so the transfer is released now
    /// (not when the caller drops an exhausted stream).
    #[cold]
    fn end(&mut self, err: NetError) -> NetError {
        self.done = true;
        self.body.cancel();
        err
    }
}

// No structural pinning: the decoder is only ever used through `&mut`.
impl<D> Unpin for Frames<D> {}

impl BodyStream {
    /// Decode this body as a stream of frames.
    #[inline]
    pub fn frames<D: FrameDecoder>(self, decoder: D) -> Frames<D> {
        Frames::new(self, decoder)
    }
}

impl<D: FrameDecoder> Stream for Frames<D> {
    type Item = Result<D::Frame, NetError>;

    /// Drain the decoder, pulling a chunk whenever it runs dry, until a
    /// frame, the end, `Pending` or [`POLL_BUDGET`]. Fused: after the end
    /// or an error it returns `None` without touching the decoder.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        let mut fed = 0;
        loop {
            match this.decoder.next_frame() {
                Ok(Some(frame)) => return Poll::Ready(Some(Ok(frame))),
                Err(e) => return Poll::Ready(Some(Err(this.end(e)))),
                Ok(None) => {}
            }
            if fed >= POLL_BUDGET {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            match Pin::new(&mut this.body).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    fed += chunk.len();
                    this.decoder.feed(chunk);
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(this.end(e)))),
                Poll::Ready(None) => {
                    this.done = true;
                    return Poll::Ready(this.decoder.finish().transpose());
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Default cap on one line of a [`LineDecoder`].
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Lines (JSON Lines / NDJSON, line protocols): frames end at LF, a CR
/// before it is dropped, and an unterminated last line is still a frame.
/// Empty lines are frames too. A line inside one chunk is a zero-copy
/// slice of it; one split across chunks is copied once.
#[derive(Debug)]
pub struct LineDecoder {
    /// Unscanned rest of the current chunk.
    chunk: Bytes,
    /// The start of a line whose end has not arrived.
    carry: BytesMut,
    max: usize,
}

impl Default for LineDecoder {
    fn default() -> Self {
        Self::with_max_line_bytes(DEFAULT_MAX_LINE_BYTES)
    }
}

impl LineDecoder {
    /// A decoder that fails on a line longer than `max` bytes.
    pub fn with_max_line_bytes(max: usize) -> Self {
        Self {
            chunk: Bytes::new(),
            carry: BytesMut::new(),
            max,
        }
    }

    /// `line` without its trailing CR.
    fn line(mut line: Bytes) -> Bytes {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        line
    }

    /// Fail a line of `len` bytes (its CR not counted) over the cap,
    /// before anything is copied for it.
    fn check(&self, len: usize) -> Result<(), NetError> {
        if len > self.max {
            return Err(self.too_long());
        }
        Ok(())
    }

    #[cold]
    fn too_long(&self) -> NetError {
        NetError::Protocol(format!("line over {} bytes", self.max))
    }
}

impl FrameDecoder for LineDecoder {
    type Frame = Bytes;

    fn feed(&mut self, chunk: Bytes) {
        if self.chunk.is_empty() {
            self.chunk = chunk;
            return;
        }
        // Fed before the last chunk was drained: its rest may hold whole
        // lines, so it stays unscanned input, in front (`carry` is only
        // ever the start of the line `chunk` continues).
        let mut joined = BytesMut::with_capacity(self.chunk.len() + chunk.len());
        joined.extend_from_slice(&self.chunk);
        joined.extend_from_slice(&chunk);
        self.chunk = joined.freeze();
    }

    fn next_frame(&mut self) -> Result<Option<Bytes>, NetError> {
        let Some(end) = memchr::memchr(b'\n', &self.chunk) else {
            // `max` + 1: a CR that a later LF strips may still follow.
            if self.carry.len() + self.chunk.len() > self.max.saturating_add(1) {
                return Err(self.too_long());
            }
            self.carry.extend_from_slice(&self.chunk);
            self.chunk.clear();
            return Ok(None);
        };
        let cr = match end {
            0 => self.carry.last() == Some(&b'\r'),
            _ => self.chunk[end - 1] == b'\r',
        };
        self.check(self.carry.len() + end - usize::from(cr))?;
        let line = if self.carry.is_empty() {
            self.chunk.slice(..end)
        } else {
            self.carry.extend_from_slice(&self.chunk[..end]);
            self.carry.split().freeze()
        };
        self.chunk.advance(end + 1);
        Ok(Some(Self::line(line)))
    }

    fn finish(&mut self) -> Result<Option<Bytes>, NetError> {
        let len = self.carry.len() + self.chunk.len();
        if len == 0 {
            return Ok(None);
        }
        let cr = self.chunk.last().or(self.carry.last()) == Some(&b'\r');
        self.check(len - usize::from(cr))?;
        let last = if self.carry.is_empty() {
            std::mem::take(&mut self.chunk)
        } else {
            self.carry.extend_from_slice(&self.chunk);
            self.chunk.clear();
            self.carry.split().freeze()
        };
        Ok(Some(Self::line(last)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(chunks: &[&[u8]], max: usize) -> Result<Vec<Vec<u8>>, NetError> {
        let mut d = LineDecoder::with_max_line_bytes(max);
        let mut out = Vec::new();
        for c in chunks {
            d.feed(Bytes::copy_from_slice(c));
            while let Some(l) = d.next_frame()? {
                out.push(l.to_vec());
            }
        }
        if let Some(l) = d.finish()? {
            out.push(l.to_vec());
        }
        Ok(out)
    }

    #[test]
    fn lines_split_anywhere_decode_the_same() {
        let raw: &[u8] = b"{\"a\":1}\r\n\n{\"b\":2}\nlast";
        let want = lines(&[raw], 64).unwrap();
        assert_eq!(
            want,
            [&b"{\"a\":1}"[..], b"", b"{\"b\":2}", b"last"].map(<[u8]>::to_vec)
        );
        for cut in 0..=raw.len() {
            assert_eq!(
                lines(&[&raw[..cut], &raw[cut..]], 64).unwrap(),
                want,
                "{cut}"
            );
        }
        let bytes: Vec<&[u8]> = raw.chunks(1).collect();
        assert_eq!(lines(&bytes, 64).unwrap(), want, "byte at a time");
    }

    /// `feed` may come before the last chunk is drained (the trait allows
    /// it): whole lines in its rest stay lines.
    #[test]
    fn feeding_early_keeps_line_boundaries() {
        let mut d = LineDecoder::default();
        d.feed(Bytes::from_static(b"a\nb\n"));
        assert_eq!(d.next_frame().unwrap().as_deref(), Some(&b"a"[..]));
        d.feed(Bytes::from_static(b"c\n"));
        assert_eq!(d.next_frame().unwrap().as_deref(), Some(&b"b"[..]));
        assert_eq!(d.next_frame().unwrap().as_deref(), Some(&b"c"[..]));
        assert_eq!(d.next_frame().unwrap(), None);
        // A partial line fed over stays one line.
        d.feed(Bytes::from_static(b"x\ny"));
        assert_eq!(d.next_frame().unwrap().as_deref(), Some(&b"x"[..]));
        assert_eq!(d.next_frame().unwrap(), None);
        d.feed(Bytes::from_static(b"z"));
        d.feed(Bytes::from_static(b"w\n"));
        assert_eq!(d.next_frame().unwrap().as_deref(), Some(&b"yzw"[..]));
    }

    /// The cap rejects a line before copying it: a tiny carried start then
    /// a huge terminated chunk is never joined.
    #[test]
    fn line_cap_checked_before_copying() {
        let mut d = LineDecoder::with_max_line_bytes(4);
        d.feed(Bytes::from_static(b"ab"));
        assert_eq!(d.next_frame().unwrap(), None);
        let mut big = vec![b'x'; 1 << 20];
        big.push(b'\n');
        d.feed(Bytes::from(big));
        assert!(d.next_frame().is_err());
        assert!(d.carry.len() <= 4, "copied {} bytes", d.carry.len());
        let mut d = LineDecoder::with_max_line_bytes(4);
        d.feed(Bytes::from_static(b"abcd\r"));
        assert_eq!(d.finish().unwrap().as_deref(), Some(&b"abcd"[..]));
    }

    /// After an error the stream is fused: a decoder that keeps failing is
    /// not called again, and `finish` is not called on the error path.
    #[test]
    fn frames_fuse_after_an_error() {
        struct Failing(usize, usize);
        impl FrameDecoder for Failing {
            type Frame = ();
            fn feed(&mut self, _: Bytes) {}
            fn next_frame(&mut self) -> Result<Option<()>, NetError> {
                self.0 += 1;
                Err(NetError::Protocol("bad".into()))
            }
            fn finish(&mut self) -> Result<Option<()>, NetError> {
                self.1 += 1;
                Ok(Some(()))
            }
        }
        let (tx, body) = BodyStream::pair();
        tx.close();
        let mut frames = body.frames(Failing(0, 0));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut poll = || Pin::new(&mut frames).poll_next(&mut cx);
        assert!(matches!(poll(), Poll::Ready(Some(Err(_)))));
        assert!(matches!(poll(), Poll::Ready(None)));
        assert_eq!((frames.decoder().0, frames.decoder().1), (1, 0));
    }

    /// Input that yields no frame (comments, one huge line) ends a poll
    /// after [`POLL_BUDGET`] bytes with a self-wake, not when the body
    /// runs dry: a producer that keeps up cannot pin the consumer's thread.
    #[test]
    fn a_frameless_poll_yields_after_its_budget() {
        struct Silent(usize);
        impl FrameDecoder for Silent {
            type Frame = ();
            fn feed(&mut self, _: Bytes) {
                self.0 += 1;
            }
            fn next_frame(&mut self) -> Result<Option<()>, NetError> {
                Ok(None)
            }
            fn finish(&mut self) -> Result<Option<()>, NetError> {
                Ok(None)
            }
        }
        struct Count(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let (tx, body) = BodyStream::pair();
        let chunk = crate::reactor::COALESCE_MAX;
        for _ in 0..2 * POLL_BUDGET / chunk {
            tx.push(Bytes::from(vec![b':'; chunk]));
        }
        let mut frames = body.frames(Silent(0));
        let count = std::sync::Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
        let waker = std::task::Waker::from(std::sync::Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut frames).poll_next(&mut cx).is_pending());
        assert_eq!(frames.decoder().0, POLL_BUDGET / chunk, "fed one budget");
        assert_eq!(
            count.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "woke itself"
        );
        assert!(Pin::new(&mut frames).poll_next(&mut cx).is_pending());
        assert_eq!(
            frames.decoder().0,
            2 * POLL_BUDGET / chunk,
            "the next poll goes on"
        );
    }

    #[test]
    fn line_cap_holds_across_chunks() {
        assert!(lines(&[b"abcd\n"], 4).is_ok());
        assert!(lines(&[b"abcd\r\n"], 4).is_ok(), "the CR is not counted");
        assert!(lines(&[b"abcde\n"], 4).is_err());
        assert!(lines(&[b"ab", b"cd", b"ef"], 4).is_err(), "unterminated");
        assert!(lines(&[b"abcde"], 4).is_err(), "at the end");
    }

    #[test]
    fn frames_end_with_the_unterminated_line() {
        let (tx, body) = BodyStream::pair();
        tx.push(Bytes::from_static(b"one\ntw"));
        tx.push(Bytes::from_static(b"o"));
        tx.close();
        let mut frames = body.frames(LineDecoder::default());
        let got = rt::run(async {
            let mut got = Vec::new();
            while let Some(l) = std::future::poll_fn(|cx| Pin::new(&mut frames).poll_next(cx)).await
            {
                got.push(l.unwrap());
            }
            got
        });
        assert_eq!(got, ["one", "two"]);
    }
}
