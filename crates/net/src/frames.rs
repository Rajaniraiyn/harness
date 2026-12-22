//! Framing: a body stream as a stream of frames (SSE events, lines), one
//! frame at a time across chunk boundaries.
//!
//! A [`FrameDecoder`] is a sans-IO, pull-based state machine:
//! [`feed`](FrameDecoder::feed) hands it a chunk and
//! [`next_frame`](FrameDecoder::next_frame) scans it lazily, so nothing is
//! queued per frame. [`Frames`] drives one over a [`BodyStream`].

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use futures_core::Stream;

use crate::error::NetError;
use crate::exchange::{BodyStream, HIGH_WATER};

/// Body bytes one [`Frames::poll_next`] feeds its decoder without finding
/// a frame before it yields (waking itself): a frameless stream cannot hold
/// its executor thread for longer than scanning one flow-control window.
pub(crate) const POLL_BUDGET: usize = HIGH_WATER;

/// An incremental, pull-based frame decoder.
pub trait FrameDecoder {
    /// One decoded frame.
    type Frame;

    /// Hand over the next chunk; an unscanned remainder of the previous
    /// chunk stays in front of it.
    fn feed(&mut self, chunk: Bytes);

    /// The next complete frame in the fed input; `None` = feed more.
    ///
    /// # Errors
    /// Malformed or oversized input; the stream ends with it.
    fn next_frame(&mut self) -> Result<Option<Self::Frame>, NetError>;

    /// End of input: the final frame, if the format allows one to end
    /// unterminated (lines do; an unterminated SSE event is discarded).
    /// [`Frames`] calls it at most once, after a clean end of the body, and
    /// never after an error.
    ///
    /// # Errors
    /// The decoder rejects the trailing input.
    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError>;
}

/// The frames of a [`BodyStream`] (from [`BodyStream::frames`]).
///
/// Fused: after the end or an error it yields `None` without touching the
/// decoder. The first error ends the stream and releases the transfer at
/// once (not when the caller drops the exhausted stream).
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

    /// The decoder, for state it keeps across frames (the SSE last event
    /// id and retry for a reconnect).
    pub fn decoder(&self) -> &D {
        &self.decoder
    }

    /// The next frame (`None` at the end), without a combinator crate.
    pub async fn next_frame(&mut self) -> Option<Result<D::Frame, NetError>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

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
    pub fn frames<D: FrameDecoder>(self, decoder: D) -> Frames<D> {
        Frames::new(self, decoder)
    }
}

impl<D: FrameDecoder> Stream for Frames<D> {
    type Item = Result<D::Frame, NetError>;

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
                    return Poll::Ready(match this.decoder.finish() {
                        Ok(frame) => frame.map(Ok),
                        Err(e) => Some(Err(e)),
                    });
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Default cap on one line of a [`LineDecoder`].
pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Lines (JSON Lines / NDJSON): a frame ends at LF, one CR right before it
/// is dropped (also across a chunk boundary), empty lines are frames, and
/// an unterminated last line is a frame at the end. A line inside one chunk
/// is a zero-copy slice of it; a split line is copied once. The cap (CR not
/// counted) is checked before anything is copied.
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

    fn strip_cr(mut line: Bytes) -> Bytes {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        line
    }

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
        let mut joined = BytesMut::with_capacity(self.chunk.len() + chunk.len());
        joined.extend_from_slice(&self.chunk);
        joined.extend_from_slice(&chunk);
        self.chunk = joined.freeze();
    }

    fn next_frame(&mut self) -> Result<Option<Bytes>, NetError> {
        let Some(end) = memchr::memchr(b'\n', &self.chunk) else {
            // `max + 1`: a CR that a later LF strips may still follow.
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
        Ok(Some(Self::strip_cr(line)))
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
        Ok(Some(Self::strip_cr(last)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn lines(chunks: &[&[u8]], max: usize) -> Result<Vec<Vec<u8>>, NetError> {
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
    fn crlf_and_unterminated_last_line() {
        let got = lines(&[b"a\r\n\nb\r", b"\nc\r"], 10).unwrap();
        assert_eq!(got, [&b"a"[..], b"", b"b", b"c"]);
    }

    #[test]
    fn feeding_early_keeps_line_boundaries() {
        let mut d = LineDecoder::default();
        d.feed(Bytes::from_static(b"a\nb"));
        d.feed(Bytes::from_static(b"\nc\n"));
        let mut out = Vec::new();
        while let Some(l) = d.next_frame().unwrap() {
            out.push(l);
        }
        assert_eq!(out, [&b"a"[..], b"b", b"c"]);
    }

    #[test]
    fn line_cap_checked_before_copying() {
        assert!(lines(&[b"12345\r\n"], 5).is_ok(), "the CR is not counted");
        assert!(lines(&[b"123456\n"], 5).is_err());
        let mut d = LineDecoder::with_max_line_bytes(4);
        d.feed(Bytes::from_static(b"12345"));
        assert!(
            d.next_frame().unwrap().is_none(),
            "max + 1 may still end in CR"
        );
        d.feed(Bytes::from_static(b"6"));
        assert!(d.next_frame().is_err());
        assert!(d.carry.len() <= 5, "carry bounded by max + 1");
        assert!(lines(&[b"1234", b"5\r", b"\n"], 4).is_err());
        assert!(lines(&[b"1234", b"\r", b"\n"], 4).is_ok());
    }
}
