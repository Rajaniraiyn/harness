//! Server-Sent Events, parsed per the WHATWG HTML "event stream" rules:
//!
//! - lines end in CRLF, LF or CR (mixed allowed; a CR split from its LF
//!   across chunks is handled); one leading UTF-8 BOM is stripped;
//! - `:` lines are comments; `field: value` strips one leading space; a line
//!   without `:` is a field with an empty value; unknown fields are ignored;
//! - `data` lines join with `\n`; a blank line dispatches, but only when the
//!   data buffer is non-empty; `event` resets after each dispatch;
//! - `id` (ignored if it contains NUL) persists as the last event id;
//! - `retry` is honoured only when all ASCII digits;
//! - an unterminated event at end of stream is discarded.
//!
//! Zero-copy where the wire allows: single-line `data`, `event` and `id`
//! values inside one chunk are slices of it (`event` / `id` copied only
//! when not valid UTF-8, which is decoded lossily), and the last event id
//! is shared between events. Memory is bounded: a single line or event
//! larger than the configured limit fails with [`NetError::Protocol`].

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;

use crate::codec::{FrameDecoder, Text};
use crate::error::NetError;
use crate::reactor::BodyStream;

/// Default cap on a single line / event payload.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 1024 * 1024;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Parsed Server-Sent Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Last event id in effect for this event (`None` when empty).
    pub id: Option<Text>,
    /// `event` field; `None` means the default type `"message"`.
    pub event: Option<Text>,
    /// `data` lines joined with `\n`.
    pub data: Bytes,
    /// `retry` value (ms) seen since the previous dispatch, if any.
    pub retry: Option<u64>,
}

impl SseEvent {
    /// `data` as UTF-8.
    ///
    /// # Errors
    /// [`NetError::Protocol`] for invalid UTF-8.
    #[inline]
    pub fn data_str(&self) -> Result<&str, NetError> {
        std::str::from_utf8(&self.data).map_err(|e| NetError::Protocol(e.to_string()))
    }

    /// Event type with the spec default applied.
    #[inline]
    pub fn event_type(&self) -> &str {
        self.event.as_deref().unwrap_or("message")
    }
}

impl AsRef<[u8]> for SseEvent {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Pending `data` buffer: one zero-copy slice until a second line arrives.
#[derive(Debug, Default)]
enum Data {
    #[default]
    Empty,
    One(Bytes),
    /// Joined lines, each followed by `\n`.
    Many(BytesMut),
}

/// Incremental SSE [`FrameDecoder`] over raw chunks (no async).
///
/// Pull-based: [`SseDecoder::feed`] hands over a chunk and
/// [`SseDecoder::next_event`] scans it lazily, one event per call — no
/// per-event queue, and no allocation per event in the common case (values
/// are slices of the chunk).
#[derive(Debug)]
pub struct SseDecoder {
    max: usize,
    /// Chunk being scanned and the scan position in it.
    chunk: Bytes,
    pos: usize,
    /// Partial line carried across chunks.
    line: BytesMut,
    /// Previous chunk ended in CR: a leading LF belongs to that line ending.
    skip_lf: bool,
    /// Still at stream start (BOM may follow).
    at_start: bool,
    data: Data,
    data_len: usize,
    event: Option<Text>,
    last_id: Option<Text>,
    retry: Option<u64>,
    pending_retry: Option<u64>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_max_event_bytes(DEFAULT_MAX_EVENT_BYTES)
    }
}

impl SseDecoder {
    /// Decoder that rejects lines / events above `max` bytes.
    pub fn with_max_event_bytes(max: usize) -> Self {
        Self {
            max: max.max(1),
            chunk: Bytes::new(),
            pos: 0,
            line: BytesMut::new(),
            skip_lf: false,
            at_start: true,
            data: Data::Empty,
            data_len: 0,
            event: None,
            last_id: None,
            retry: None,
            pending_retry: None,
        }
    }

    /// Current last-event-id (send as `Last-Event-ID` when reconnecting).
    pub fn last_event_id(&self) -> &str {
        self.last_id.as_deref().unwrap_or("")
    }

    /// Latest valid `retry` (reconnection time, ms).
    pub fn retry(&self) -> Option<u64> {
        self.retry
    }

    /// Queue the next chunk, to be drained with [`Self::next_event`] (an
    /// unscanned remainder of the previous chunk is kept in front of it).
    pub fn feed(&mut self, mut chunk: Bytes) {
        if self.pos < self.chunk.len() {
            let mut joined = BytesMut::from(&self.chunk[self.pos..]);
            joined.extend_from_slice(&chunk);
            chunk = joined.freeze();
        }
        let mut start = 0;
        if self.skip_lf && !chunk.is_empty() {
            self.skip_lf = false;
            start = usize::from(chunk[0] == b'\n');
        }
        if self.at_start && self.line.is_empty() && !BOM.starts_with(&chunk) {
            // Common case: the first chunk settles the BOM question by itself.
            self.at_start = false;
            if chunk.starts_with(BOM) {
                start = BOM.len();
            }
        }
        if self.at_start {
            // Buffer until we can tell whether the stream starts with a BOM.
            self.line.extend_from_slice(&chunk);
            if self.line.len() < BOM.len() && BOM.starts_with(&self.line) {
                (self.chunk, self.pos) = (Bytes::new(), 0);
                return;
            }
            self.at_start = false;
            chunk = self.line.split().freeze();
            start = if chunk.starts_with(BOM) { BOM.len() } else { 0 };
        }
        (self.chunk, self.pos) = (chunk, start);
    }

    /// The next complete event in the fed input; `None` = feed more.
    ///
    /// # Errors
    /// A line or event above the configured limit.
    pub fn next_event(&mut self) -> Result<Option<SseEvent>, NetError> {
        let chunk = std::mem::take(&mut self.chunk);
        let mut pos = self.pos;
        let out = loop {
            let rest = &chunk[pos..];
            let Some(i) = memchr::memchr2(b'\n', b'\r', rest) else {
                pos = chunk.len();
                if rest.is_empty() {
                    break Ok(None);
                }
                break self
                    .check_len(self.line.len() + rest.len())
                    .map(|()| self.line.extend_from_slice(rest))
                    .map(|()| None);
            };
            let ev = if self.line.is_empty() {
                // Whole line inside `chunk`: values are zero-copy slices.
                self.line_done(&rest[..i], &chunk)
            } else {
                self.check_len(self.line.len() + i).and_then(|()| {
                    self.line.extend_from_slice(&rest[..i]);
                    let line = self.line.split().freeze();
                    self.line_done(&line, &line)
                })
            };
            let end = pos + i;
            pos = end + 1;
            if chunk[end] == b'\r' {
                match chunk.get(pos) {
                    Some(b'\n') => pos += 1,
                    Some(_) => {}
                    None => self.skip_lf = true,
                }
            }
            match ev {
                Ok(None) => {}
                done => break done,
            }
        };
        (self.chunk, self.pos) = (chunk, pos);
        out
    }

    fn check_len(&self, len: usize) -> Result<(), NetError> {
        if len > self.max {
            return Err(NetError::Protocol(format!(
                "sse line exceeds {} bytes",
                self.max
            )));
        }
        Ok(())
    }

    /// `src` contains `line`, so values are sliced from it.
    fn line_done(&mut self, line: &[u8], src: &Bytes) -> Result<Option<SseEvent>, NetError> {
        if line.is_empty() {
            return Ok(self.dispatch());
        }
        if line[0] == b':' {
            return Ok(None);
        }
        let (field, value) = match memchr::memchr(b':', line) {
            Some(c) => {
                let v = &line[c + 1..];
                (&line[..c], v.strip_prefix(b" ").unwrap_or(v))
            }
            None => (line, &[][..]),
        };
        match field {
            b"event" => self.event = Some(Text::lossy(src, value)),
            b"data" => {
                self.data_len += value.len() + 1;
                if self.data_len > self.max {
                    return Err(NetError::Protocol(format!(
                        "sse event exceeds {} bytes",
                        self.max
                    )));
                }
                self.data = match std::mem::take(&mut self.data) {
                    Data::Empty if value.is_empty() => Data::One(Bytes::new()),
                    Data::Empty => Data::One(src.slice_ref(value)),
                    Data::One(first) => {
                        let mut joined = BytesMut::with_capacity(self.data_len);
                        joined.extend_from_slice(&first);
                        joined.extend_from_slice(b"\n");
                        joined.extend_from_slice(value);
                        joined.extend_from_slice(b"\n");
                        Data::Many(joined)
                    }
                    Data::Many(mut joined) => {
                        joined.extend_from_slice(value);
                        joined.extend_from_slice(b"\n");
                        Data::Many(joined)
                    }
                };
            }
            b"id" if memchr::memchr(0, value).is_none() => {
                self.last_id = (!value.is_empty()).then(|| Text::lossy(src, value));
            }
            b"retry" if !value.is_empty() && value.iter().all(u8::is_ascii_digit) => {
                // Saturate absurd values instead of rejecting them.
                let ms = std::str::from_utf8(value)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(u64::MAX);
                self.retry = Some(ms);
                self.pending_retry = Some(ms);
            }
            _ => {}
        }
        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        self.data_len = 0;
        let data = match std::mem::take(&mut self.data) {
            Data::Empty => return None,
            Data::One(b) => b,
            Data::Many(mut joined) => {
                joined.truncate(joined.len() - 1); // trailing LF
                joined.freeze()
            }
        };
        Some(SseEvent {
            id: self.last_id.clone(),
            event,
            data,
            retry: self.pending_retry.take(),
        })
    }

    /// End of stream: an unterminated event is discarded (per spec).
    fn reset_pending(&mut self) {
        (self.chunk, self.pos) = (Bytes::new(), 0);
        self.line.clear();
        self.data = Data::Empty;
        self.data_len = 0;
        self.event = None;
        self.skip_lf = false;
    }
}

impl FrameDecoder for SseDecoder {
    type Frame = SseEvent;

    fn push_into(&mut self, chunk: Bytes, out: &mut Vec<Self::Frame>) -> Result<(), NetError> {
        self.feed(chunk);
        while let Some(ev) = self.next_event()? {
            out.push(ev);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<Self::Frame>, NetError> {
        self.reset_pending();
        Ok(None)
    }
}

/// Incremental SSE decoder over a [`BodyStream`].
#[derive(Debug)]
pub struct SseStream {
    body: BodyStream,
    decoder: SseDecoder,
    done: bool,
}

impl SseStream {
    /// Decode `body` with default limits.
    #[inline]
    pub fn new(body: BodyStream) -> Self {
        Self::with_decoder(body, SseDecoder::default())
    }

    /// Decode `body` with a configured decoder.
    #[inline]
    pub fn with_decoder(body: BodyStream, decoder: SseDecoder) -> Self {
        Self {
            body,
            decoder,
            done: false,
        }
    }

    /// Decoder state (last event id / retry) for reconnect logic.
    #[inline]
    pub fn decoder(&self) -> &SseDecoder {
        &self.decoder
    }
}

impl Stream for SseStream {
    type Item = Result<SseEvent, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        while !this.done {
            let item = match this.decoder.next_event() {
                Ok(Some(ev)) => Ok(ev),
                Ok(None) => match Pin::new(&mut this.body).poll_next(cx) {
                    Poll::Ready(Some(Ok(chunk))) => {
                        this.decoder.feed(chunk);
                        continue;
                    }
                    Poll::Ready(Some(Err(e))) => Err(e),
                    Poll::Ready(None) => {
                        this.decoder.reset_pending();
                        this.done = true;
                        continue;
                    }
                    Poll::Pending => return Poll::Pending,
                },
                Err(e) => Err(e),
            };
            this.done = item.is_err();
            return Poll::Ready(Some(item));
        }
        Poll::Ready(None)
    }
}

/// Decode a complete buffered SSE payload.
///
/// # Errors
/// A line or event above [`DEFAULT_MAX_EVENT_BYTES`].
pub fn parse_bytes(bytes: &Bytes) -> Result<Vec<SseEvent>, NetError> {
    let mut dec = SseDecoder::default();
    let out = dec.push(bytes.clone())?;
    dec.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &[u8]) -> Vec<SseEvent> {
        parse_bytes(&Bytes::copy_from_slice(raw)).unwrap()
    }

    /// Feed `raw` split at every possible position; result must not change.
    fn parse_split_everywhere(raw: &[u8]) -> Vec<SseEvent> {
        let whole = parse(raw);
        for cut in 0..=raw.len() {
            let mut dec = SseDecoder::default();
            let mut out = dec.push(Bytes::copy_from_slice(&raw[..cut])).unwrap();
            out.extend(dec.push(Bytes::copy_from_slice(&raw[cut..])).unwrap());
            assert_eq!(out, whole, "split at {cut}");
        }
        // Byte-at-a-time.
        let mut dec = SseDecoder::default();
        let mut out = Vec::new();
        for b in raw {
            dec.push_into(Bytes::copy_from_slice(&[*b]), &mut out)
                .unwrap();
        }
        assert_eq!(out, whole, "byte-at-a-time");
        whole
    }

    #[test]
    fn basic_event_multi_data() {
        let ev = parse_split_everywhere(b"event: message\ndata: hello\ndata: world\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event.as_deref(), Some("message"));
        assert_eq!(ev[0].data.as_ref(), b"hello\nworld");
    }

    #[test]
    fn all_line_endings_and_mixed() {
        for raw in [
            &b"data: x\n\n"[..],
            b"data: x\r\n\r\n",
            b"data: x\r\r",
            b"data: x\r\n\n",
            b"data: x\n\r",
            b"data: x\r\n\r",
        ] {
            let ev = parse_split_everywhere(raw);
            assert_eq!(ev.len(), 1, "{raw:?}");
            assert_eq!(ev[0].data.as_ref(), b"x");
        }
        let ev = parse_split_everywhere(b"data: a\rdata: b\r\ndata: c\n\r\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data.as_ref(), b"a\nb\nc");
    }

    #[test]
    fn cr_then_lf_across_chunks_is_one_line_end() {
        let mut dec = SseDecoder::default();
        assert_eq!(dec.push(Bytes::from_static(b"data: a\r")).unwrap(), []);
        // LF completes the CRLF, not a blank line.
        assert_eq!(dec.push(Bytes::from_static(b"\n")).unwrap(), []);
        let out = dec.push(Bytes::from_static(b"\n")).unwrap();
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn bom_stripped_once() {
        let ev = parse_split_everywhere(b"\xEF\xBB\xBFdata: a\n\n\xEF\xBB\xBFdata: b\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data.as_ref(), b"a");
    }

    #[test]
    fn fields_without_colon_space_and_comments() {
        let ev = parse_split_everywhere(b": comment\ndata\ndata:x\ndata:  y\nfoo: bar\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data.as_ref(), b"\nx\n y");
    }

    #[test]
    fn no_dispatch_without_data_and_event_resets() {
        let ev = parse_split_everywhere(b"event: a\n\ndata: 1\n\nevent: b\nid: 7\n\ndata: 2\n\n");
        assert_eq!(ev.len(), 2);
        assert_eq!(
            ev[0].event, None,
            "event from a data-less block must not leak"
        );
        assert_eq!(ev[0].id, None);
        assert_eq!(ev[1].event, None);
        assert_eq!(ev[1].id.as_deref(), Some("7"), "id persists");
    }

    #[test]
    fn id_rules() {
        let ev = parse(b"id: 1\ndata: a\n\ndata: b\n\nid\ndata: c\n\nid: x\0y\ndata: d\n\n");
        let ids: Vec<_> = ev.iter().map(|e| e.id.clone()).collect();
        assert_eq!(ids, [Some("1".into()), Some("1".into()), None, None]);
    }

    #[test]
    fn retry_rules() {
        let mut dec = SseDecoder::default();
        let out = dec
            .push(Bytes::from_static(
                b"retry: 1500\n\nretry: 12a\ndata: a\n\nretry: 3000\ndata: b\n\n",
            ))
            .unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].retry,
            Some(1500),
            "pending retry attaches to next event"
        );
        assert_eq!(out[1].retry, Some(3000));
        assert_eq!(dec.retry(), Some(3000));
    }

    #[test]
    fn unterminated_event_discarded_at_eof() {
        assert_eq!(parse(b"data: partial"), []);
        assert_eq!(parse(b"data: a\n\ndata: partial\n").len(), 1);
    }

    #[test]
    fn non_utf8_data_kept_verbatim() {
        let ev = parse(b"event: caf\xe9\ndata: \xff\xfe\n\n");
        assert_eq!(ev[0].data.as_ref(), b"\xff\xfe");
        assert_eq!(ev[0].event.as_deref(), Some("caf\u{FFFD}"));
    }

    #[test]
    fn line_without_terminator_is_capped() {
        let mut dec = SseDecoder::with_max_event_bytes(16);
        assert!(dec.push(Bytes::from_static(b"data: 0123456")).is_ok());
        assert!(matches!(
            dec.push(Bytes::from_static(b"789abcdef")),
            Err(NetError::Protocol(_))
        ));
        let mut dec = SseDecoder::with_max_event_bytes(16);
        assert!(matches!(
            dec.push(Bytes::from_static(b"data: 0123456789\ndata: 0123456789\n")),
            Err(NetError::Protocol(_))
        ));
    }

    #[test]
    fn single_line_data_is_a_slice_of_the_chunk() {
        let chunk = Bytes::from_static(
            b"id: 9
data: payload

data: a
data: b

",
        );
        let mut dec = SseDecoder::default();
        let out = dec.push(chunk.clone()).unwrap();
        let range = chunk.as_ptr_range();
        assert!(
            range.contains(&out[0].data.as_ptr()),
            "zero-copy single line"
        );
        assert_eq!(
            out[1].data.as_ref(),
            b"a
b"
        );
        let id = out[0].id.as_ref().unwrap();
        assert!(range.contains(&id.as_ptr()), "zero-copy id");
        assert_eq!(id.as_ptr(), out[1].id.as_ref().unwrap().as_ptr());
    }

    #[test]
    fn pull_one_event_at_a_time_and_feed_before_drain() {
        let mut dec = SseDecoder::default();
        dec.feed(Bytes::from_static(b"data: a\n\ndata: b\n\nda"));
        assert_eq!(dec.next_event().unwrap().unwrap().data.as_ref(), b"a");
        // Fed before `b` was pulled: the unscanned tail is kept in front.
        dec.feed(Bytes::from_static(b"ta: c\n\n"));
        let rest: Vec<_> = std::iter::from_fn(|| dec.next_event().unwrap())
            .map(|e| e.data)
            .collect();
        assert_eq!(rest, [&b"b"[..], b"c"]);
    }

    #[test]
    fn stream_over_body() {
        use std::task::Waker;
        let (tx, rx) = BodyStream::pair();
        let mut s = SseStream::new(rx);
        let mut cx = Context::from_waker(Waker::noop());
        tx.push_slice(b"data: a\n\ndata: b\r\n\r\nda");
        tx.push_slice(b"ta: c\n\n");
        tx.close();
        let mut got = Vec::new();
        while let Poll::Ready(Some(ev)) = Pin::new(&mut s).poll_next(&mut cx) {
            got.push(ev.unwrap().data);
        }
        assert_eq!(got, [&b"a"[..], b"b", b"c"]);
    }
}
