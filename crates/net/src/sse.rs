//! Server-Sent Events — cursor scan (no full-buffer UTF-8 reparse each poll).

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;

use crate::byte_search::{find_byte, is_ascii_whitespace_bytes};
use crate::codec::FrameDecoder;
use crate::error::NetError;
use crate::reactor::BodyStream;

/// Compact when consumed prefix is at least this many bytes.
const COMPACT_MIN: usize = 4 * 1024;

/// Parsed Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: Bytes,
    pub retry: Option<u64>,
}

impl SseEvent {
    #[inline]
    pub fn data_str(&self) -> Result<&str, NetError> {
        std::str::from_utf8(&self.data).map_err(|e| NetError::Protocol(e.to_string()))
    }
}

impl AsRef<[u8]> for SseEvent {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Byte buffer with a scan cursor — only new bytes are searched for frame ends.
#[derive(Debug, Default)]
struct SseBuf {
    bytes: BytesMut,
    /// Start of the incomplete frame (after previously consumed events).
    start: usize,
    /// First unsearched offset for the delimiter (relative to `bytes`).
    scan: usize,
}

impl SseBuf {
    #[inline]
    fn extend(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.start >= self.bytes.len()
    }

    #[inline]
    fn clear(&mut self) {
        self.bytes.clear();
        self.start = 0;
        self.scan = 0;
    }

    fn compact_if_needed(&mut self) {
        if self.start >= COMPACT_MIN && self.start * 2 >= self.bytes.len() {
            let _ = self.bytes.split_to(self.start);
            self.scan = self.scan.saturating_sub(self.start);
            self.start = 0;
        }
    }

    fn take_event(&mut self) -> Result<Option<SseEvent>, NetError> {
        loop {
            let Some((rel, delim)) = find_frame_end(&self.bytes[self.scan..]) else {
                // Overlap so a split `\n` | `\n` or `\r\n` | `\r\n` still matches.
                if self.bytes.len() > self.scan {
                    self.scan = self.bytes.len().saturating_sub(3).max(self.start);
                }
                return Ok(None);
            };
            let end = self.scan + rel;
            let frame = &self.bytes[self.start..end];
            let event = parse_frame_bytes(frame)?;
            self.start = end + delim;
            self.scan = self.start;
            self.compact_if_needed();
            if let Some(event) = event {
                return Ok(Some(event));
            }
        }
    }

    fn finish_flush(&mut self) -> Result<Option<SseEvent>, NetError> {
        if self.is_empty() {
            return Ok(None);
        }
        if !self.bytes[self.start..].ends_with(b"\n\n")
            && !self.bytes[self.start..].ends_with(b"\r\n\r\n")
        {
            self.bytes.extend_from_slice(b"\n\n");
        }
        self.scan = self.start;
        self.take_event()
    }
}

/// Returns `(index_of_delimiter_start, delimiter_len)`.
///
/// Uses [`find_byte`] (arch SIMD / SWAR) to hop between `\n` candidates.
#[inline]
fn find_frame_end(hay: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < hay.len() {
        let rel = find_byte(&hay[i..], b'\n')?;
        let idx = i + rel;
        // `\r\n\r\n` — check when we landed on the first `\n` of a CRLF pair.
        if idx >= 1
            && hay[idx] == b'\n'
            && hay[idx - 1] == b'\r'
            && idx + 2 < hay.len()
            && hay[idx + 1] == b'\r'
            && hay[idx + 2] == b'\n'
        {
            return Some((idx - 1, 4));
        }
        // `\n\n`
        if idx + 1 < hay.len() && hay[idx + 1] == b'\n' {
            return Some((idx, 2));
        }
        i = idx + 1;
    }
    None
}

fn parse_frame_bytes(frame: &[u8]) -> Result<Option<SseEvent>, NetError> {
    if is_ascii_whitespace_bytes(frame) {
        return Ok(None);
    }
    let text = std::str::from_utf8(frame)
        .map_err(|_| NetError::Protocol("sse frame is not utf-8".into()))?;
    Ok(parse_frame(text))
}

fn parse_frame(frame: &str) -> Option<SseEvent> {
    if frame.trim().is_empty() {
        return None;
    }

    let mut id = None;
    let mut event = None;
    let mut data = BytesMut::new();
    let mut data_lines = 0usize;
    let mut retry = None;

    for line in frame.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "id" => id = Some(value.to_string()),
            "event" => event = Some(value.to_string()),
            "data" => {
                if data_lines > 0 {
                    data.extend_from_slice(b"\n");
                }
                data.extend_from_slice(value.as_bytes());
                data_lines += 1;
            }
            "retry" => {
                if let Ok(ms) = value.parse() {
                    retry = Some(ms);
                }
            }
            _ => {}
        }
    }

    if id.is_none() && event.is_none() && data_lines == 0 && retry.is_none() {
        return None;
    }

    Some(SseEvent {
        id,
        event,
        data: data.freeze(),
        retry,
    })
}

/// Incremental SSE decoder over a [`BodyStream`].
#[derive(Debug)]
pub struct SseStream {
    body: BodyStream,
    buf: SseBuf,
}

impl SseStream {
    #[inline]
    pub fn new(body: BodyStream) -> Self {
        Self {
            body,
            buf: SseBuf::default(),
        }
    }
}

impl Stream for SseStream {
    type Item = Result<SseEvent, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            match this.buf.take_event() {
                Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
                Ok(None) => {}
                Err(err) => return Poll::Ready(Some(Err(err))),
            }

            match Pin::new(&mut this.body).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => this.buf.extend(&chunk),
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
                Poll::Ready(None) => {
                    return match this.buf.finish_flush() {
                        Ok(Some(event)) => Poll::Ready(Some(Ok(event))),
                        Ok(None) => {
                            this.buf.clear();
                            Poll::Ready(None)
                        }
                        Err(err) => Poll::Ready(Some(Err(err))),
                    };
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Incremental SSE [`FrameDecoder`] over raw chunks (no async).
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: SseBuf,
}

impl FrameDecoder for SseDecoder {
    type Frame = SseEvent;

    fn push_into(&mut self, chunk: Bytes, out: &mut Vec<Self::Frame>) -> Result<(), NetError> {
        self.buf.extend(&chunk);
        while let Some(event) = self.buf.take_event()? {
            out.push(event);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError> {
        self.buf.finish_flush()
    }
}

/// Decode a complete buffered SSE payload (tests / helpers).
pub fn parse_bytes(bytes: &Bytes) -> Result<Vec<SseEvent>, NetError> {
    let mut dec = SseDecoder::default();
    let mut out = dec.push(bytes.clone())?;
    if let Some(last) = dec.finish()? {
        out.push(last);
    }
    Ok(out)
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    pub fn find_frame_end_lf() {
        assert!(find_frame_end(b"data: x\n\n") == Some((7, 2)));
        assert!(find_frame_end(b"a\r\n\r\n") == Some((1, 4)));
        assert!(find_frame_end(b"no delim").is_none());
    }

    #[cfg(test)]
    pub fn find_frame_end_sound(hay: &[u8]) {
        if let Some((i, d)) = find_frame_end(hay) {
            assert!(i + d <= hay.len());
            match d {
                2 => {
                    assert!(hay[i] == b'\n' && hay[i + 1] == b'\n');
                }
                4 => {
                    assert!(hay[i] == b'\r');
                    assert!(hay[i + 1] == b'\n');
                    assert!(hay[i + 2] == b'\r');
                    assert!(hay[i + 3] == b'\n');
                }
                _ => panic!("unexpected delim len"),
            }
        }
    }

    #[cfg(test)]
    pub fn parses_basic_event() {
        let raw = Bytes::from_static(b"event: message\ndata: hello\ndata: world\n\n");
        let events = parse_bytes(&raw).unwrap();
        assert!(events.len() == 1);
        assert!(events[0].event.as_deref() == Some("message"));
        assert!(events[0].data.as_ref() == b"hello\nworld");
    }

    #[cfg(test)]
    pub fn split_across_chunks() {
        let mut dec = SseDecoder::default();
        assert!(
            dec.push(Bytes::from_static(b"data: he"))
                .unwrap()
                .is_empty()
        );
        assert!(dec.push(Bytes::from_static(b"llo\n")).unwrap().is_empty());
        let frames = dec.push(Bytes::from_static(b"\n")).unwrap();
        assert!(frames.len() == 1);
        assert!(frames[0].data.as_ref() == b"hello");
    }

    #[cfg(test)]
    pub fn crlf_frames() {
        let events = parse_bytes(&Bytes::from_static(b"data: x\r\n\r\n")).unwrap();
        assert!(events.len() == 1);
        assert!(events[0].data.as_ref() == b"x");
    }

    #[cfg(test)]
    pub fn ignores_comments_then_data() {
        let events = parse_bytes(&Bytes::from_static(b": keep-alive\n\ndata: ok\n\n")).unwrap();
        assert!(events.len() == 1);
        assert!(events[0].data.as_ref() == b"ok");
    }

    #[cfg(test)]
    pub fn frame_decoder_push() {
        let mut dec = SseDecoder::default();
        let frames = dec
            .push(Bytes::from_static(b"data: a\n\ndata: b\n\n"))
            .unwrap();
        assert!(frames.len() == 2);
        assert!(frames[0].data.as_ref() == b"a");
        assert!(frames[1].data.as_ref() == b"b");
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn parses_basic_event() {
        checks::parses_basic_event();
    }

    #[test]
    fn find_frame_end_lf() {
        checks::find_frame_end_lf();
        checks::find_frame_end_sound(b"data: x\n\n");
        checks::find_frame_end_sound(b"a\r\n\r\n");
        checks::find_frame_end_sound(b"no delim");
    }

    #[test]
    fn ignores_comments() {
        checks::ignores_comments_then_data();
    }

    #[test]
    fn frame_decoder_push() {
        checks::frame_decoder_push();
    }

    #[test]
    fn split_across_chunks() {
        checks::split_across_chunks();
    }

    #[test]
    fn crlf_frames() {
        checks::crlf_frames();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn find_frame_end_lf() {
        super::checks::find_frame_end_lf();
    }
}
