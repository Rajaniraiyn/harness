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
use crate::reactor::BodyStream;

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
        let _ = self.decoder.finish();
        self.done = true;
        self.body.cancel();
        err
    }
}

impl BodyStream {
    /// Decode this body as a stream of frames.
    #[inline]
    pub fn frames<D: FrameDecoder>(self, decoder: D) -> Frames<D> {
        Frames::new(self, decoder)
    }
}

impl<D: FrameDecoder + Unpin> Stream for Frames<D> {
    type Item = Result<D::Frame, NetError>;

    /// Drain the decoder, pulling a chunk whenever it runs dry, until a
    /// frame, the end or `Pending`.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match this.decoder.next_frame() {
                Ok(Some(frame)) => return Poll::Ready(Some(Ok(frame))),
                Err(e) => return Poll::Ready(Some(Err(this.end(e)))),
                Ok(None) if this.done => return Poll::Ready(None),
                Ok(None) => {}
            }
            match Pin::new(&mut this.body).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => this.decoder.feed(chunk),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(this.end(e)))),
                Poll::Ready(None) => {
                    this.done = true;
                    match this.decoder.finish() {
                        Ok(None) => return Poll::Ready(None),
                        Ok(Some(last)) => return Poll::Ready(Some(Ok(last))),
                        Err(e) => return Poll::Ready(Some(Err(e))),
                    }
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

    fn line(&self, mut line: Bytes) -> Result<Bytes, NetError> {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        if line.len() > self.max {
            return Err(self.too_long());
        }
        Ok(line)
    }

    #[cold]
    fn too_long(&self) -> NetError {
        NetError::Protocol(format!("line over {} bytes", self.max))
    }
}

impl FrameDecoder for LineDecoder {
    type Frame = Bytes;

    fn feed(&mut self, chunk: Bytes) {
        if !self.chunk.is_empty() {
            self.carry.extend_from_slice(&self.chunk);
        }
        self.chunk = chunk;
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
        let line = if self.carry.is_empty() {
            self.chunk.slice(..end)
        } else {
            self.carry.extend_from_slice(&self.chunk[..end]);
            self.carry.split().freeze()
        };
        self.chunk.advance(end + 1);
        self.line(line).map(Some)
    }

    fn finish(&mut self) -> Result<Option<Bytes>, NetError> {
        self.carry.extend_from_slice(&self.chunk);
        self.chunk.clear();
        if self.carry.is_empty() {
            return Ok(None);
        }
        let last = self.carry.split().freeze();
        self.line(last).map(Some)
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
