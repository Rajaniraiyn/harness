//! Server-Sent Events, parsed per the WHATWG HTML "event stream" rules:
//!
//! - lines end in CRLF, LF or CR (mixed allowed; a CR split from its LF
//!   across chunks is one ending); one leading UTF-8 BOM is stripped;
//! - `:` lines are comments; `field: value` strips one leading space; a
//!   line without `:` is a field with an empty value; unknown fields are
//!   ignored;
//! - `data` lines join with `\n`; a blank line dispatches, but only when
//!   the data buffer is non-empty; `event` resets at every blank line;
//! - `id` (ignored if it contains NUL) persists as the last event id, and
//!   becomes the reconnect cursor at the next blank line;
//! - `retry` is honoured only when all ASCII digits;
//! - an unterminated event at the end of the stream is discarded.
//!
//! Sans-IO and pull-based: [`SseDecoder::feed`] hands over a chunk,
//! [`SseDecoder::next_event`] scans it lazily, one event per call. A
//! one-line `data` value is a zero-copy slice of the chunk it arrived in.
//! Memory is bounded: a line or event over the limit fails with
//! [`NetError::Protocol`] before it is buffered.

use std::fmt;

use bytes::{Buf, Bytes, BytesMut};

use crate::codec::Text;
use crate::error::NetError;
use crate::frames::{FrameDecoder, Frames};

/// Default cap on a single line / event payload.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 1024 * 1024;

/// Largest accepted limit (`u32::MAX / 8`, about 512 MiB).
const MAX_LIMIT: usize = (u32::MAX / 8) as usize;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// A parsed Server-Sent Event.
#[derive(Clone)]
pub struct SseEvent {
    data: Bytes,
    /// Length of the chunk `data` is a slice of (0 = it owns its buffer).
    shared_with: usize,
    id: Option<Text>,
    event: Option<Text>,
    retry: Option<u64>,
}

impl SseEvent {
    /// `data` lines joined with `\n` (bytes kept verbatim, UTF-8 or not).
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// `data` as owned bytes: zero-copy when it is most of the chunk it
    /// shares, else copied, so a kept payload never pins a large chunk.
    pub fn into_data(self) -> Bytes {
        if self.shared_with > 0 && self.data.len() * 2 < self.shared_with {
            Bytes::copy_from_slice(&self.data)
        } else {
            self.data
        }
    }

    /// `data` as UTF-8.
    ///
    /// # Errors
    /// [`NetError::Protocol`] for invalid UTF-8.
    pub fn data_str(&self) -> Result<&str, NetError> {
        std::str::from_utf8(&self.data).map_err(|e| NetError::Protocol(e.to_string()))
    }

    /// The last event id in effect for this event (`None` when empty).
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The `event` field; `None` means the default type `"message"`.
    pub fn event(&self) -> Option<&str> {
        self.event.as_deref()
    }

    /// The event type with the default applied.
    pub fn event_type(&self) -> &str {
        self.event().unwrap_or("message")
    }

    /// The `retry` value (ms) seen since the previous dispatch, if any.
    pub fn retry(&self) -> Option<u64> {
        self.retry
    }
}

impl PartialEq for SseEvent {
    fn eq(&self, other: &Self) -> bool {
        self.data == other.data
            && self.id == other.id
            && self.event == other.event
            && self.retry == other.retry
    }
}

impl Eq for SseEvent {}

impl fmt::Debug for SseEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseEvent")
            .field("id", &self.id())
            .field("event", &self.event())
            .field("data", &format_args!("b\"{}\"", self.data.escape_ascii()))
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl AsRef<[u8]> for SseEvent {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// First CR or LF in `b`.
#[cfg(not(kani))]
#[inline]
pub(crate) fn find_eol(b: &[u8]) -> Option<usize> {
    memchr::memchr2(b'\n', b'\r', b)
}

/// Same contract as the SIMD search, in a form the model checker unwinds.
#[cfg(kani)]
pub(crate) fn find_eol(b: &[u8]) -> Option<usize> {
    b.iter().position(|&c| c == b'\n' || c == b'\r')
}

/// The next line ending in `rest`, after a chunk boundary state
/// `skip_lf`-free scan: `(content length, bytes consumed, ends in a lone
/// CR at the end of rest)`.
#[inline]
pub(crate) fn next_line(rest: &[u8]) -> Option<(usize, usize, bool)> {
    let i = find_eol(rest)?;
    let mut used = i + 1;
    let mut open_cr = false;
    if rest[i] == b'\r' {
        match rest.get(used) {
            Some(b'\n') => used += 1,
            Some(_) => {}
            None => open_cr = true,
        }
    }
    Some((i, used, open_cr))
}

/// Pending `data` buffer: one zero-copy value until a second line arrives.
#[derive(Debug, Default)]
enum Data {
    #[default]
    Empty,
    One(Bytes, usize),
    /// Joined lines, each followed by `\n`.
    Many(BytesMut),
}

/// Incremental SSE decoder over raw chunks (no async, no I/O).
#[derive(Debug)]
pub struct SseDecoder {
    /// Chunk being scanned; `pos` is the scan position in it.
    chunk: Bytes,
    pos: usize,
    max: usize,
    /// A partial line carried across chunks.
    line: BytesMut,
    /// The previous chunk ended in CR: a leading LF belongs to that ending.
    skip_lf: bool,
    /// Bytes buffered at stream start until the BOM question is decided.
    start: Option<BytesMut>,
    data: Data,
    data_len: usize,
    event: Option<Text>,
    /// The WHATWG "last event ID buffer".
    last_id: Option<Text>,
    id_changed: bool,
    /// The "last event ID string": the buffer as of the last blank line.
    committed_id: Option<Text>,
    retry: Option<u64>,
    pending_retry: Option<u64>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_max_event_bytes(DEFAULT_MAX_EVENT_BYTES)
    }
}

impl SseDecoder {
    /// A decoder that rejects lines and events over `max` bytes (clamped
    /// to `1..=u32::MAX / 8`).
    pub fn with_max_event_bytes(max: usize) -> Self {
        Self {
            chunk: Bytes::new(),
            pos: 0,
            max: max.clamp(1, MAX_LIMIT),
            line: BytesMut::new(),
            skip_lf: false,
            start: Some(BytesMut::new()),
            data: Data::Empty,
            data_len: 0,
            event: None,
            last_id: None,
            id_changed: false,
            committed_id: None,
            retry: None,
            pending_retry: None,
        }
    }

    /// The reconnect cursor (send as `Last-Event-ID`): the id in effect at
    /// the last blank line, so an event cut off mid-block is fetched again.
    /// `""` when none.
    pub fn last_event_id(&self) -> &str {
        self.committed_id.as_deref().unwrap_or("")
    }

    /// The latest valid `retry` (reconnection time, ms).
    pub fn retry(&self) -> Option<u64> {
        self.retry
    }

    /// Queue the next chunk, to be drained with [`Self::next_event`] (an
    /// unscanned remainder of the previous chunk stays in front of it).
    pub fn feed(&mut self, chunk: Bytes) {
        let mut chunk = if self.pos < self.chunk.len() {
            let mut joined = BytesMut::with_capacity(self.chunk.len() - self.pos + chunk.len());
            joined.extend_from_slice(&self.chunk[self.pos..]);
            joined.extend_from_slice(&chunk);
            joined.freeze()
        } else {
            chunk
        };
        (self.chunk, self.pos) = (Bytes::new(), 0);
        if let Some(start) = &mut self.start {
            if start.is_empty() && !BOM.starts_with(&chunk[..chunk.len().min(BOM.len())]) {
                // The common case: the first chunk settles it, no copy.
                self.start = None;
            } else {
                start.extend_from_slice(&chunk);
                if start.len() < BOM.len() && BOM.starts_with(start) {
                    return; // still undecided
                }
                chunk = start.split().freeze();
                self.start = None;
            }
            if chunk.starts_with(BOM) {
                chunk.advance(BOM.len());
            }
        }
        if self.skip_lf && !chunk.is_empty() {
            self.skip_lf = false;
            if chunk[0] == b'\n' {
                chunk.advance(1);
            }
        }
        self.chunk = chunk;
    }

    /// The next complete event in the fed input; `None` = feed more.
    ///
    /// # Errors
    /// A line or event over the limit.
    pub fn next_event(&mut self) -> Result<Option<SseEvent>, NetError> {
        loop {
            let rest = &self.chunk[self.pos..];
            let Some((len, used, open_cr)) = next_line(rest) else {
                let tail = rest.len();
                if tail > 0 {
                    self.check_line(self.line.len() + tail)?;
                    self.line.extend_from_slice(rest);
                }
                self.pos = self.chunk.len();
                return Ok(None);
            };
            self.skip_lf = open_cr;
            let start = self.pos;
            self.pos += used;
            if !self.line.is_empty() {
                self.check_line(self.line.len() + len)?;
                self.line.extend_from_slice(&self.chunk[start..start + len]);
                let line = self.line.split().freeze();
                let whole = line.len();
                self.field(&line, whole)?;
            } else if len > 0 {
                self.check_line(len)?;
                let line = self.chunk.slice(start..start + len);
                let whole = self.chunk.len();
                self.field(&line, whole)?;
            } else if let Some(ev) = self.dispatch() {
                return Ok(Some(ev));
            }
        }
    }

    fn check_line(&self, len: usize) -> Result<(), NetError> {
        if len > self.max {
            return Err(NetError::Protocol(format!(
                "sse line exceeds {} bytes",
                self.max
            )));
        }
        Ok(())
    }

    /// One non-blank `line` (a slice of a buffer `whole` bytes long).
    fn field(&mut self, line: &Bytes, whole: usize) -> Result<(), NetError> {
        let (name, at) = match line.iter().position(|&b| b == b':') {
            Some(0) => return Ok(()), // comment
            Some(c) => (
                &line[..c],
                c + 1 + usize::from(line.get(c + 1) == Some(&b' ')),
            ),
            None => (&line[..], line.len()),
        };
        let value = &line[at..];
        match name {
            b"data" => {
                self.data_len += value.len() + 1;
                if self.data_len > self.max {
                    return Err(NetError::Protocol(format!(
                        "sse event exceeds {} bytes",
                        self.max
                    )));
                }
                match &mut self.data {
                    Data::Empty => self.data = Data::One(line.slice(at..), whole),
                    Data::One(first, _) => {
                        let mut joined = BytesMut::with_capacity(self.data_len);
                        joined.extend_from_slice(first);
                        joined.extend_from_slice(b"\n");
                        joined.extend_from_slice(value);
                        joined.extend_from_slice(b"\n");
                        self.data = Data::Many(joined);
                    }
                    Data::Many(joined) => {
                        joined.extend_from_slice(value);
                        joined.extend_from_slice(b"\n");
                    }
                }
            }
            // An empty type is the default, as an absent one.
            b"event" => self.event = (!value.is_empty()).then(|| Text::lossy(line, value)),
            b"id" if !value.contains(&0) => {
                self.last_id = (!value.is_empty()).then(|| Text::lossy_copy(value));
                self.id_changed = true;
            }
            b"retry" if !value.is_empty() && value.iter().all(u8::is_ascii_digit) => {
                let ms = crate::util::parse_u64(value).unwrap_or(u64::MAX);
                self.retry = Some(ms);
                self.pending_retry = Some(ms);
            }
            _ => {}
        }
        Ok(())
    }

    /// A blank line: commit the id, reset the type, emit pending data.
    fn dispatch(&mut self) -> Option<SseEvent> {
        if std::mem::take(&mut self.id_changed) {
            self.committed_id.clone_from(&self.last_id);
        }
        let event = self.event.take();
        self.data_len = 0;
        let (data, shared_with) = match std::mem::take(&mut self.data) {
            Data::Empty => return None,
            Data::One(b, whole) => (b, whole),
            Data::Many(mut joined) => {
                joined.truncate(joined.len() - 1); // the trailing LF
                (joined.freeze(), 0)
            }
        };
        Some(SseEvent {
            data,
            shared_with,
            id: self.last_id.clone(),
            event,
            retry: self.pending_retry.take(),
        })
    }

    /// End of stream: discard the unterminated event and line, and revert
    /// an id whose block never ended.
    fn reset_pending(&mut self) {
        (self.chunk, self.pos) = (Bytes::new(), 0);
        self.line.clear();
        self.skip_lf = false;
        self.data = Data::Empty;
        self.data_len = 0;
        self.event = None;
        if std::mem::take(&mut self.id_changed) {
            self.last_id.clone_from(&self.committed_id);
        }
    }
}

impl FrameDecoder for SseDecoder {
    type Frame = SseEvent;

    fn feed(&mut self, chunk: Bytes) {
        Self::feed(self, chunk);
    }

    fn next_frame(&mut self) -> Result<Option<SseEvent>, NetError> {
        self.next_event()
    }

    /// An unterminated event is discarded (per spec).
    fn finish(&mut self) -> Result<Option<SseEvent>, NetError> {
        self.reset_pending();
        Ok(None)
    }
}

/// The events of a response body ([`crate::Response::events`]); its
/// [`decoder`](Frames::decoder) has the last event id and retry for a
/// reconnect.
pub type SseStream = Frames<SseDecoder>;

/// Decode a complete buffered SSE payload (an unterminated last event is
/// discarded, as at the end of a stream).
///
/// # Errors
/// A line or event over [`DEFAULT_MAX_EVENT_BYTES`].
pub fn parse_sse_bytes(bytes: Bytes) -> Result<Vec<SseEvent>, NetError> {
    let mut dec = SseDecoder::default();
    dec.feed(bytes);
    let mut out = Vec::new();
    while let Some(ev) = dec.next_event()? {
        out.push(ev);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn feed_all(
        dec: &mut SseDecoder,
        chunks: &[&[u8]],
    ) -> Result<Vec<SseEvent>, NetError> {
        let mut out = Vec::new();
        for c in chunks {
            dec.feed(Bytes::copy_from_slice(c));
            while let Some(ev) = dec.next_event()? {
                out.push(ev);
            }
        }
        Ok(out)
    }

    fn parse(raw: &[u8]) -> Vec<SseEvent> {
        feed_all(&mut SseDecoder::default(), &[raw]).unwrap()
    }

    fn datas(evs: &[SseEvent]) -> Vec<&[u8]> {
        evs.iter().map(SseEvent::data).collect()
    }

    #[test]
    fn basic_event_multi_data() {
        let evs = parse(b"event: x\ndata: one\ndata: two\n\n:comment\n\ndata: z\n\n");
        assert_eq!(datas(&evs), [&b"one\ntwo"[..], b"z"]);
        assert_eq!(evs[0].event_type(), "x");
        assert_eq!(evs[1].event_type(), "message");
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
            assert_eq!(datas(&parse(raw)), [&b"x"[..]], "{raw:?}");
        }
        assert_eq!(
            datas(&parse(b"data: a\rdata: b\r\ndata: c\n\r\n")),
            [&b"a\nb\nc"[..]]
        );
    }

    #[test]
    fn cr_then_lf_across_chunks_is_one_line_end() {
        let evs = feed_all(
            &mut SseDecoder::default(),
            &[b"data: a\r", b"\ndata: b\r", b"", b"\n\n"],
        )
        .unwrap();
        assert_eq!(datas(&evs), [&b"a\nb"[..]]);
    }

    #[test]
    fn bom_stripped_once() {
        assert_eq!(datas(&parse(b"\xEF\xBB\xBFdata: a\n\n")), [&b"a"[..]]);
        let split = feed_all(
            &mut SseDecoder::default(),
            &[b"\xEF", b"\xBB", b"\xBFdata: a\n\n"],
        )
        .unwrap();
        assert_eq!(datas(&split), [&b"a"[..]]);
        assert!(
            parse(b"\xEF\xBB\xBF\xEF\xBB\xBFdata: b\n\n").is_empty(),
            "second BOM is a field name"
        );
        assert_eq!(datas(&parse(b"\xEFdata: a\n\n")), Vec::<&[u8]>::new());
    }

    #[test]
    fn fields_without_colon_space_and_comments() {
        let evs = parse(b": comment\ndata\ndata:x\ndata:  y\nfoo: bar\n\n");
        assert_eq!(datas(&evs), [&b"\nx\n y"[..]]);
    }

    #[test]
    fn no_dispatch_without_data_and_event_resets() {
        let evs = parse(b"event: lost\n\ndata: a\n\nretry: 5\nevent: x\n\ndata: b\n\n");
        assert_eq!(datas(&evs), [&b"a"[..], b"b"]);
        assert_eq!(
            evs[0].event(),
            None,
            "an event: from a data-less block never leaks"
        );
        assert_eq!(evs[1].event(), None);
        assert_eq!(
            evs[1].retry(),
            Some(5),
            "pending retry survives to the next event"
        );
    }

    #[test]
    fn id_rules() {
        let evs = parse(b"id: 1\ndata: a\n\ndata: b\n\nid\ndata: c\n\nid: x\0y\ndata: d\n\n");
        let ids: Vec<_> = evs.iter().map(SseEvent::id).collect();
        assert_eq!(ids, [Some("1"), Some("1"), None, None]);
    }

    #[test]
    fn last_event_id_commits_at_dispatch() {
        let mut d = SseDecoder::default();
        feed_all(&mut d, &[b"id: 1\ndata: a\n\nid: 2\ndata: b\n"]).unwrap();
        assert_eq!(
            d.last_event_id(),
            "1",
            "the open block's id is not the cursor yet"
        );
        assert_eq!(d.finish().unwrap(), None);
        assert_eq!(d.last_event_id(), "1");
        let mut d = SseDecoder::default();
        feed_all(&mut d, &[b"id: 7\n\n"]).unwrap();
        assert_eq!(d.last_event_id(), "7", "a data-less block still commits");
    }

    #[test]
    fn empty_event_type_is_the_default() {
        let evs = parse(b"event:\ndata: a\n\n");
        assert_eq!(evs[0].event(), None);
        assert_eq!(evs[0].event_type(), "message");
        let evs = parse(b"event: caf\xe9\ndata: \xff\n\n");
        assert_eq!(evs[0].event(), Some("caf\u{FFFD}"));
        assert_eq!(evs[0].data(), b"\xff", "data kept verbatim");
        assert!(evs[0].data_str().is_err());
    }

    #[test]
    fn retry_rules() {
        let evs = parse(b"retry: 1500\n\nretry: 12a\ndata: a\n\nretry: 3000\ndata: b\n\nretry: 99999999999999999999\ndata: c\n\n");
        let retries: Vec<_> = evs.iter().map(SseEvent::retry).collect();
        assert_eq!(retries, [Some(1500), Some(3000), Some(u64::MAX)]);
    }

    #[test]
    fn unterminated_event_discarded_at_eof() {
        assert_eq!(
            parse_sse_bytes(Bytes::from_static(b"data: a\n"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            parse_sse_bytes(Bytes::from_static(b"data: a\n\ndata: b"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn line_without_terminator_is_capped() {
        let mut d = SseDecoder::with_max_event_bytes(8);
        d.feed(Bytes::from_static(b"data: 12"));
        assert!(d.next_event().unwrap().is_none());
        d.feed(Bytes::from_static(b"3"));
        assert!(
            matches!(d.next_event(), Err(NetError::Protocol(_))),
            "rejected before buffering"
        );
        let mut d = SseDecoder::with_max_event_bytes(4);
        d.feed(Bytes::from_static(b"data\ndata\ndata\ndata\ndata\n\n"));
        assert!(matches!(d.next_event(), Err(NetError::Protocol(m)) if m.contains("event")));
    }

    #[test]
    fn large_one_line_events_share_the_chunk() {
        let mut raw = b"data: ".to_vec();
        raw.extend(std::iter::repeat_n(b'x', 1000));
        raw.extend(b"\n\n");
        let chunk = Bytes::from(raw);
        let mut d = SseDecoder::default();
        d.feed(chunk.clone());
        let ev = d.next_event().unwrap().unwrap();
        assert_eq!(ev.data().as_ptr(), chunk[6..].as_ptr(), "zero-copy");
        assert_eq!(
            ev.into_data().as_ptr(),
            chunk[6..].as_ptr(),
            "most of the chunk: kept"
        );
        let mut d = SseDecoder::default();
        let big = Bytes::from([&b"data: x\n\n"[..], &[b':'; 100]].concat());
        d.feed(big.clone());
        let ev = d.next_event().unwrap().unwrap();
        assert_ne!(
            ev.into_data().as_ptr(),
            big[6..].as_ptr(),
            "a small part of a big chunk is copied"
        );
    }

    #[test]
    fn pull_one_event_at_a_time_and_feed_before_drain() {
        let mut d = SseDecoder::default();
        d.feed(Bytes::from_static(b"data: a\n\ndata: b\n\ndata: c"));
        assert_eq!(d.next_event().unwrap().unwrap().data(), b"a");
        d.feed(Bytes::from_static(b"\n\n"));
        assert_eq!(d.next_event().unwrap().unwrap().data(), b"b");
        assert_eq!(d.next_event().unwrap().unwrap().data(), b"c");
        assert!(d.next_event().unwrap().is_none());
    }

    #[test]
    fn whatwg_fixture() {
        let evs = parse(b"\xEF\xBB\xBFid: 1\rdata: a\r\ndata: b\n\nretry: 10\ndata: c\r\r");
        assert_eq!(datas(&evs), [&b"a\nb"[..], b"c"]);
        assert_eq!(evs[0].id(), Some("1"));
        assert_eq!(evs[1].retry(), Some(10));
        assert_eq!(evs[1].event_type(), "message");
    }
}
