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
//! Zero-copy where the wire allows: an event whose fields all sit in the
//! chunk it completes in shares that chunk — one refcount per event, none
//! per field. Otherwise (multi-line `data`, a frame split across chunks, an
//! `id` inherited from an earlier chunk) its fields are copied into one
//! buffer of its own. `event` / `id` are UTF-8-checked once per line and
//! decoded lossily when invalid. Memory is bounded: a single line or event
//! larger than the configured limit fails with [`NetError::Protocol`].

use std::fmt;
use std::ops::Range;

use bytes::{Bytes, BytesMut};

use crate::codec::Text;
use crate::error::NetError;
use crate::frames::{FrameDecoder, Frames};

/// Default cap on a single line / event payload.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 1024 * 1024;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Byte range of a value inside a buffer; [`Span::NONE`] for an absent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

impl Span {
    const NONE: Self = Self { start: 1, end: 0 };

    #[inline]
    const fn new(start: usize, len: usize) -> Self {
        Self {
            start,
            end: start + len,
        }
    }

    #[inline]
    const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

/// A value inside the chunk being scanned (`At`), or owned once that chunk
/// is gone.
#[derive(Debug, Clone)]
enum Held<T> {
    At(Span),
    Own(T),
}

impl<T> Held<T> {
    /// Own the value before its chunk goes away.
    #[inline]
    fn detach(&mut self, own: impl FnOnce(Span) -> T) {
        if let Self::At(span) = *self {
            *self = Self::Own(own(span));
        }
    }
}

impl Held<Bytes> {
    #[inline]
    fn get<'a>(&'a self, chunk: &'a [u8]) -> &'a [u8] {
        match self {
            Self::At(span) => &chunk[span.range()],
            Self::Own(b) => b,
        }
    }
}

impl Held<Text> {
    #[inline]
    fn get<'a>(&'a self, chunk: &'a [u8]) -> &'a str {
        match self {
            // SAFETY: text spans are built only from values of this chunk
            // that passed a UTF-8 check (`Src::text`, `id`'s ASCII check).
            Self::At(span) => unsafe { std::str::from_utf8_unchecked(&chunk[span.range()]) },
            Self::Own(t) => t,
        }
    }
}

/// Parsed Server-Sent Event.
///
/// Small events carry their fields inline; larger ones share one buffer
/// (usually the chunk they arrived in). Either way, building, moving or
/// dropping an event costs at most one refcount, never one per field.
#[derive(Clone)]
pub struct SseEvent {
    repr: Repr,
    retry: Option<u64>,
}

/// Bytes an event can carry inline.
const INLINE: usize = 48;
/// Inline start of an absent field.
const ABSENT: u8 = u8::MAX;

/// Largest line / event limit: keeps every event buffer offset in a `u32`.
/// The largest buffer is an owned event: `data` (at most the limit) plus
/// `id` and `event` lines (each at most the limit as received, up to three
/// times that once invalid UTF-8 became U+FFFD), so seven limits must fit.
const MAX_LIMIT: usize = (u32::MAX / 8) as usize;
const _: () = assert!(
    7 * MAX_LIMIT <= u32::MAX as usize,
    "an owned event outgrows its u32 offsets"
);

/// A [`Span`] stored in an event. Offsets fit: lines and events are capped
/// at [`MAX_LIMIT`], an owned event at seven of them, and chunks above the
/// cap are never shared.
#[derive(Debug, Clone, Copy)]
struct Slot {
    start: u32,
    end: u32,
}

impl Slot {
    #[inline]
    fn new(span: Span) -> Self {
        Self {
            start: span.start as u32,
            end: span.end as u32,
        }
    }

    #[inline]
    fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    #[inline]
    fn get(self, buf: &[u8]) -> Option<&[u8]> {
        (self.start <= self.end).then(|| &buf[self.range()])
    }
}

/// Field storage, indexed `[data, id, event]`; `id` / `event` are UTF-8.
#[derive(Clone)]
enum Repr {
    /// Small events: the fields gathered into one fixed array, with
    /// `(start, len)` per field.
    Inline {
        bytes: [u8; INLINE],
        pos: [[u8; 2]; 3],
    },
    /// Spans of a shared buffer (usually the chunk).
    Shared { buf: Bytes, slots: [Slot; 3] },
}

impl Repr {
    /// Gather `parts` inline, if they fit.
    fn gather(parts: [Option<&[u8]>; 3]) -> Option<Self> {
        if parts.iter().flatten().map(|p| p.len()).sum::<usize>() > INLINE {
            return None;
        }
        let (mut pos, mut bytes, mut at) = ([[ABSENT, 0]; 3], [0; INLINE], 0);
        for (p, part) in pos.iter_mut().zip(parts) {
            if let Some(part) = part {
                bytes[at..at + part.len()].copy_from_slice(part);
                // The combined length fits inline, including both offsets.
                *p = [at as u8, part.len() as u8];
                at += part.len();
            }
        }
        Some(Self::Inline { bytes, pos })
    }

    #[inline]
    fn part(&self, i: usize) -> Option<&[u8]> {
        match self {
            Self::Shared { buf, slots } => slots[i].get(buf),
            Self::Inline { bytes, pos } => {
                let [start, len] = pos[i].map(usize::from);
                (pos[i][0] != ABSENT).then(|| &bytes[start..start + len])
            }
        }
    }
}

impl SseEvent {
    /// `data` lines joined with `\n`.
    #[inline]
    pub fn data(&self) -> &[u8] {
        self.repr.part(0).unwrap_or_default()
    }

    /// `data` as owned bytes: zero-copy when it is most of a shared
    /// buffer, else copied, so a kept payload never pins a much larger
    /// chunk.
    #[inline]
    pub fn into_data(self) -> Bytes {
        match self.repr {
            Repr::Shared { buf, slots } if slots[0].range().len() * 2 >= buf.len() => {
                buf.slice(slots[0].range())
            }
            repr => Bytes::copy_from_slice(repr.part(0).unwrap_or_default()),
        }
    }

    /// `data` as UTF-8.
    ///
    /// # Errors
    /// [`NetError::Protocol`] for invalid UTF-8.
    #[inline]
    pub fn data_str(&self) -> Result<&str, NetError> {
        std::str::from_utf8(self.data()).map_err(|e| NetError::Protocol(e.to_string()))
    }

    /// Last event id in effect for this event (`None` when empty).
    #[inline]
    pub fn id(&self) -> Option<&str> {
        self.text(1)
    }

    /// `event` field; `None` means the default type `"message"`.
    #[inline]
    pub fn event(&self) -> Option<&str> {
        self.text(2)
    }

    /// Event type with the spec default applied.
    #[inline]
    pub fn event_type(&self) -> &str {
        self.event().unwrap_or("message")
    }

    /// `retry` value (ms) seen since the previous dispatch, if any.
    #[inline]
    pub fn retry(&self) -> Option<u64> {
        self.retry
    }

    #[inline]
    fn text(&self, i: usize) -> Option<&str> {
        // SAFETY: `id` / `event` hold validated UTF-8: copies or spans of
        // checked chunk values (see `Held<Text>::get`), or `&str` bytes.
        self.repr
            .part(i)
            .map(|b| unsafe { std::str::from_utf8_unchecked(b) })
    }
}

impl PartialEq for SseEvent {
    fn eq(&self, other: &Self) -> bool {
        self.data() == other.data()
            && self.id() == other.id()
            && self.event() == other.event()
            && self.retry == other.retry
    }
}

impl Eq for SseEvent {}

impl fmt::Debug for SseEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SseEvent")
            .field("id", &self.id())
            .field("event", &self.event())
            .field("data", &format_args!("b\"{}\"", self.data().escape_ascii()))
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

impl AsRef<[u8]> for SseEvent {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.data()
    }
}

/// Line splitting across chunks: LF, CRLF or CR, with a CR that ends one
/// chunk and an LF that starts the next counted as one line ending. Pure
/// state, proven split-invariant (see `proofs`).
#[derive(Debug, Default, Clone, Copy)]
struct Lines {
    /// The previous chunk ended in CR: a leading LF belongs to that ending.
    skip_lf: bool,
}

impl Lines {
    /// Bytes to skip at the start of a new chunk.
    #[inline]
    fn start(&mut self, chunk: &[u8]) -> usize {
        if chunk.is_empty() {
            return 0;
        }
        let skip = usize::from(self.skip_lf && chunk[0] == b'\n');
        self.skip_lf = false;
        skip
    }

    /// The next line ending in `rest`: `(content length, bytes consumed)`.
    #[inline]
    fn next(&mut self, rest: &[u8]) -> Option<(usize, usize)> {
        let i = find_eol(rest)?;
        let mut used = i + 1;
        if rest[i] == b'\r' {
            match rest.get(used) {
                Some(b'\n') => used += 1,
                Some(_) => {}
                None => self.skip_lf = true,
            }
        }
        Some((i, used))
    }
}

/// First CR or LF in `b`. SSE lines are mostly short, where calling into
/// the SIMD search costs more than the search itself: the first 64 bytes
/// are tested a word at a time (SWAR), longer lines go to `memchr2`.
#[cfg(not(kani))]
#[inline]
fn find_eol(b: &[u8]) -> Option<usize> {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const LOW7: u64 = ONES * 0x7f;
    /// 0x80 in exactly the zero bytes of `x` (no cross-byte carries).
    const fn zeros(x: u64) -> u64 {
        !(((x & LOW7) + LOW7) | x | LOW7)
    }
    let mut i = 0;
    while i < 64
        && let Some(word) = b[i..].first_chunk::<8>()
    {
        let w = u64::from_le_bytes(*word);
        let hits = zeros(w ^ (ONES * 0x0a)) | zeros(w ^ (ONES * 0x0d));
        if hits != 0 {
            return Some(i + (hits.trailing_zeros() / 8) as usize);
        }
        i += 8;
    }
    memchr::memchr2(b'\n', b'\r', &b[i..]).map(|j| i + j)
}

/// Same contract as [`find_eol`], in a form the model checker can unwind.
#[cfg(kani)]
fn find_eol(b: &[u8]) -> Option<usize> {
    b.iter().position(|&c| c == b'\n' || c == b'\r')
}

/// Where the line being handled lives.
#[derive(Clone, Copy)]
enum Src<'a> {
    /// Inside the chunk, starting at this offset: values become spans.
    Chunk(usize),
    /// A line carried across chunks: values are slices of it.
    Line(&'a Bytes),
}

impl Src<'_> {
    /// `value` (at offset `at` of the line) as bytes.
    #[inline]
    fn bytes(self, value: &[u8], at: usize) -> Held<Bytes> {
        match self {
            Self::Chunk(base) => Held::At(Span::new(base + at, value.len())),
            Self::Line(line) => Held::Own(line.slice_ref(value)),
        }
    }

    /// `value` (at offset `at` of the line) as text, decoded lossily.
    #[inline]
    fn text(self, value: &[u8], at: usize) -> Held<Text> {
        match self {
            // Short ASCII values (the norm) skip the general UTF-8 check.
            Self::Chunk(base) if value.is_ascii() || std::str::from_utf8(value).is_ok() => {
                Held::At(Span::new(base + at, value.len()))
            }
            Self::Chunk(_) => Held::Own(String::from_utf8_lossy(value).into()),
            Self::Line(line) => Held::Own(Text::lossy(line, value)),
        }
    }
}

/// The span of a field that is absent or inside the chunk.
#[inline]
fn at(h: Option<&Held<Text>>) -> Option<Span> {
    match h {
        None => Some(Span::NONE),
        Some(Held::At(s)) => Some(*s),
        Some(Held::Own(_)) => None,
    }
}

/// Pending `data` buffer: one zero-copy value until a second line arrives.
#[derive(Debug, Default)]
enum Data {
    #[default]
    Empty,
    One(Held<Bytes>),
    /// Joined lines, each followed by `\n`.
    Many(BytesMut),
}

/// Incremental SSE decoder over raw chunks (no async).
///
/// Pull-based: [`SseDecoder::feed`] hands over a chunk and
/// [`SseDecoder::next_event`] scans it lazily, one event per call — no
/// per-event queue, and no allocation per event in the common case (an
/// event shares the chunk it arrived in).
#[derive(Debug)]
pub struct SseDecoder {
    /// Chunk being scanned and the scan position in it. `Held::At` values
    /// in `st` point into it and are detached before it is replaced.
    chunk: Bytes,
    pos: usize,
    st: State,
}

/// Everything but the chunk, so the scan can borrow both at once.
#[derive(Debug)]
struct State {
    max: usize,
    /// Partial line carried across chunks.
    line: BytesMut,
    lines: Lines,
    /// Still at stream start (BOM may follow).
    at_start: bool,
    data: Data,
    data_len: usize,
    event: Option<Held<Text>>,
    /// The last event ID buffer (WHATWG): set by `id` fields.
    last_id: Option<Held<Text>>,
    /// `last_id` changed since the last dispatch.
    id_changed: bool,
    /// The last event ID string: the buffer as of the last blank line, so
    /// an id whose block never ended is no reconnect cursor.
    committed_id: Option<Held<Text>>,
    retry: Option<u64>,
    pending_retry: Option<u64>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_max_event_bytes(DEFAULT_MAX_EVENT_BYTES)
    }
}

impl SseDecoder {
    /// Decoder that rejects lines / events above `max` bytes (at most 512 MiB).
    pub fn with_max_event_bytes(max: usize) -> Self {
        Self {
            chunk: Bytes::new(),
            pos: 0,
            st: State {
                max: max.clamp(1, MAX_LIMIT),
                line: BytesMut::new(),
                lines: Lines::default(),
                at_start: true,
                data: Data::Empty,
                data_len: 0,
                event: None,
                last_id: None,
                id_changed: false,
                committed_id: None,
                retry: None,
                pending_retry: None,
            },
        }
    }

    /// Current last-event-id (send as `Last-Event-ID` when reconnecting):
    /// the `id` in effect at the last dispatched block (blank line), so an
    /// event cut off mid-block is fetched again.
    pub fn last_event_id(&self) -> &str {
        self.st
            .committed_id
            .as_ref()
            .map_or("", |h| h.get(&self.chunk))
    }

    /// Latest valid `retry` (reconnection time, ms).
    pub fn retry(&self) -> Option<u64> {
        self.st.retry
    }

    /// Queue the next chunk, to be drained with [`Self::next_event`] (an
    /// unscanned remainder of the previous chunk is kept in front of it).
    pub fn feed(&mut self, mut chunk: Bytes) {
        let st = &mut self.st;
        st.detach(&self.chunk);
        if self.pos < self.chunk.len() {
            let mut joined = BytesMut::from(&self.chunk[self.pos..]);
            joined.extend_from_slice(&chunk);
            chunk = joined.freeze();
        }
        let mut start = st.lines.start(&chunk);
        if st.at_start && st.line.is_empty() && !BOM.starts_with(&chunk) {
            // Common case: the first chunk settles the BOM question by itself.
            st.at_start = false;
            if chunk.starts_with(BOM) {
                start = BOM.len();
            }
        }
        if st.at_start {
            // Buffer until we can tell whether the stream starts with a BOM.
            st.line.extend_from_slice(&chunk);
            if st.line.len() < BOM.len() && BOM.starts_with(&st.line) {
                (self.chunk, self.pos) = (Bytes::new(), 0);
                return;
            }
            st.at_start = false;
            chunk = st.line.split().freeze();
            start = if chunk.starts_with(BOM) { BOM.len() } else { 0 };
        }
        (self.chunk, self.pos) = (chunk, start);
    }

    /// The next complete event in the fed input; `None` = feed more.
    ///
    /// # Errors
    /// A line or event above the configured limit.
    #[inline]
    pub fn next_event(&mut self) -> Result<Option<SseEvent>, NetError> {
        let (chunk, st) = (&self.chunk, &mut self.st);
        let mut pos = self.pos;
        let out = loop {
            let rest = &chunk[pos..];
            let Some((len, used)) = st.lines.next(rest) else {
                pos = chunk.len();
                break st.carry(rest).map(|()| None);
            };
            let (at, line) = (pos, &rest[..len]);
            pos += used;
            let done = if !st.line.is_empty() {
                st.carried(chunk, line)
            } else if len > 0 {
                // Whole line inside `chunk`: values are spans of it.
                st.check_len(len)
                    .and_then(|()| st.field(chunk, line, Src::Chunk(at)))
            } else if let Some(ev) = st.dispatch(chunk) {
                break Ok(Some(ev));
            } else {
                continue;
            };
            if let Err(e) = done {
                break Err(e);
            }
        };
        self.pos = pos;
        out
    }

    /// End of stream: an unterminated event is discarded (per spec).
    fn reset_pending(&mut self) {
        let st = &mut self.st;
        st.detach(&self.chunk);
        (self.chunk, self.pos) = (Bytes::new(), 0);
        st.line.clear();
        st.lines = Lines::default();
        st.data = Data::Empty;
        st.data_len = 0;
        st.event = None;
        if std::mem::take(&mut st.id_changed) {
            st.last_id.clone_from(&st.committed_id);
        }
    }
}

impl State {
    /// Own every pending value that points into `chunk`.
    fn detach(&mut self, chunk: &Bytes) {
        if let Data::One(value) = &mut self.data {
            value.detach(|s| chunk.slice(s.range()));
        }
        let texts = [&mut self.event, &mut self.last_id, &mut self.committed_id];
        for text in texts.into_iter().flatten() {
            text.detach(|s| Text::lossy(chunk, &chunk[s.range()]));
        }
    }

    /// Keep an unterminated tail for the next chunk.
    fn carry(&mut self, tail: &[u8]) -> Result<(), NetError> {
        if !tail.is_empty() {
            self.check_len(self.line.len() + tail.len())?;
            self.line.extend_from_slice(tail);
        }
        Ok(())
    }

    /// Finish the line carried from the previous chunk with `end`.
    #[cold]
    fn carried(&mut self, chunk: &Bytes, end: &[u8]) -> Result<(), NetError> {
        self.check_len(self.line.len() + end.len())?;
        self.line.extend_from_slice(end);
        let line = self.line.split().freeze();
        self.field(chunk, &line, Src::Line(&line))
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

    /// Handle one non-blank `line` of `src` (`chunk` = the chunk being scanned).
    #[inline]
    fn field(&mut self, chunk: &Bytes, line: &[u8], src: Src<'_>) -> Result<(), NetError> {
        // Field names are short: a plain scan beats a SIMD search here.
        let (field, at) = match line.iter().position(|&b| b == b':') {
            Some(0) => return Ok(()), // comment
            Some(c) => (
                &line[..c],
                c + 1 + usize::from(line.get(c + 1) == Some(&b' ')),
            ),
            None => (line, line.len()),
        };
        let value = &line[at..];
        match field {
            b"data" => {
                self.data_len += value.len() + 1;
                if self.data_len > self.max {
                    return Err(NetError::Protocol(format!(
                        "sse event exceeds {} bytes",
                        self.max
                    )));
                }
                match &mut self.data {
                    Data::Empty => self.data = Data::One(src.bytes(value, at)),
                    Data::One(first) => {
                        let mut joined = BytesMut::with_capacity(self.data_len);
                        joined.extend_from_slice(first.get(chunk));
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
            // Empty is the default type, as absent (WHATWG).
            b"event" => self.event = (!value.is_empty()).then(|| src.text(value, at)),
            b"id" => {
                // One pass over the (short) value: ASCII without NUL is the
                // norm and needs no further checks.
                let plain = value.iter().all(|&b| b.wrapping_sub(1) < 0x7f);
                if plain && let Src::Chunk(base) = src {
                    self.last_id =
                        (!value.is_empty()).then(|| Held::At(Span::new(base + at, value.len())));
                    self.id_changed = true;
                } else if !value.contains(&0) {
                    self.last_id = (!value.is_empty()).then(|| src.text(value, at));
                    self.id_changed = true;
                }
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
        Ok(())
    }

    /// Blank line: commit the id, and build the pending event if it has
    /// data.
    #[inline]
    fn dispatch(&mut self, chunk: &Bytes) -> Option<SseEvent> {
        if std::mem::take(&mut self.id_changed) {
            self.committed_id.clone_from(&self.last_id);
        }
        let event = self.event.take();
        self.data_len = 0;
        let data = std::mem::take(&mut self.data);
        if matches!(data, Data::Empty) {
            return None;
        }
        let retry = self.pending_retry.take();
        let (id, event) = (self.last_id.as_ref(), event.as_ref());
        // Cheapest first: an inline copy, a shared chunk (one refcount), an
        // owned buffer.
        let data_bytes = match &data {
            Data::One(value) => value.get(chunk),
            Data::Many(joined) => &joined[..joined.len() - 1], // trailing LF
            Data::Empty => &[],
        };
        let repr = Repr::gather([
            Some(data_bytes),
            id.map(|h| h.get(chunk).as_bytes()),
            event.map(|h| h.get(chunk).as_bytes()),
        ])
        .unwrap_or_else(|| match (&data, at(id), at(event)) {
            (Data::One(Held::At(data)), Some(id), Some(event)) if chunk.len() <= MAX_LIMIT => {
                Repr::Shared {
                    buf: chunk.clone(),
                    slots: [*data, id, event].map(Slot::new),
                }
            }
            _ => Self::owned(chunk, data, id, event),
        });
        Some(SseEvent { repr, retry })
    }

    /// A large event whose fields do not all sit in `chunk`: copy them into
    /// one buffer of its own (`data`, then `id`, then `event`).
    #[cold]
    fn owned(
        chunk: &[u8],
        data: Data,
        id: Option<&Held<Text>>,
        event: Option<&Held<Text>>,
    ) -> Repr {
        let mut buf = match data {
            Data::Many(mut joined) => {
                joined.truncate(joined.len() - 1); // trailing LF
                joined
            }
            Data::One(value) => BytesMut::from(value.get(chunk)),
            Data::Empty => BytesMut::new(),
        };
        let mut spans = [Span::new(0, buf.len()), Span::NONE, Span::NONE];
        for (span, text) in spans[1..].iter_mut().zip([id, event]) {
            if let Some(text) = text.map(|h| h.get(chunk)) {
                *span = Span::new(buf.len(), text.len());
                buf.extend_from_slice(text.as_bytes());
            }
        }
        Repr::Shared {
            buf: buf.freeze(),
            slots: spans.map(Slot::new),
        }
    }
}

impl FrameDecoder for SseDecoder {
    type Frame = SseEvent;

    #[inline]
    fn feed(&mut self, chunk: Bytes) {
        Self::feed(self, chunk);
    }

    #[inline]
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
/// A line or event above [`DEFAULT_MAX_EVENT_BYTES`].
pub fn parse_sse_bytes(bytes: Bytes) -> Result<Vec<SseEvent>, NetError> {
    let mut dec = SseDecoder::default();
    dec.feed(bytes);
    let mut out = Vec::new();
    while let Some(ev) = dec.next_event()? {
        out.push(ev);
    }
    Ok(out)
}

/// Line-splitter model shared by the Kani proof and the exhaustive test.
#[cfg(any(test, kani))]
mod model {
    use super::Lines;

    /// Most lines a model input can hold.
    pub(super) const MAX_LINES: usize = 8;

    /// Content range `(start, end)` of every line in `input` fed as the
    /// chunks `input[..cut]` and `input[cut..]`, in stream offsets (a line
    /// left open by the first chunk continues in the second).
    pub(super) fn lines(input: &[u8], cut: usize) -> ([(usize, usize); MAX_LINES], usize) {
        let mut out = [(0, 0); MAX_LINES];
        let mut n = 0;
        let mut lines = Lines::default();
        let mut start = 0;
        for (base, chunk) in [(0, &input[..cut]), (cut, &input[cut..])] {
            let mut pos = lines.start(chunk);
            start += pos;
            while let Some((len, used)) = lines.next(&chunk[pos..]) {
                out[n] = (start, base + pos + len);
                n += 1;
                pos += used;
                start = base + pos;
            }
        }
        (out, n)
    }
}

#[cfg(kani)]
mod proofs {
    use super::model;

    /// Every split of every 4-byte CR / LF / text input yields the same lines.
    #[kani::proof]
    #[kani::unwind(6)]
    fn lines_split_invariant() {
        let input: [u8; 4] = kani::any();
        for b in input {
            kani::assume(b == b'\r' || b == b'\n' || b == b'a');
        }
        let cut: usize = kani::any();
        kani::assume(cut <= input.len());
        assert!(model::lines(&input, cut) == model::lines(&input, input.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed-and-drain in one call, for tests that push chunk by chunk.
    trait Push {
        fn push_into(&mut self, chunk: Bytes, out: &mut Vec<SseEvent>) -> Result<(), NetError>;

        fn push(&mut self, chunk: Bytes) -> Result<Vec<SseEvent>, NetError> {
            let mut out = Vec::new();
            self.push_into(chunk, &mut out)?;
            Ok(out)
        }
    }

    impl Push for SseDecoder {
        fn push_into(&mut self, chunk: Bytes, out: &mut Vec<SseEvent>) -> Result<(), NetError> {
            self.feed(chunk);
            while let Some(ev) = self.next_event()? {
                out.push(ev);
            }
            Ok(())
        }
    }

    fn parse(raw: &[u8]) -> Vec<SseEvent> {
        parse_sse_bytes(Bytes::copy_from_slice(raw)).unwrap()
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
    fn lines_split_invariant_exhaustive() {
        // Every CR / LF / text input up to 6 bytes, split everywhere.
        for len in 0..=6u32 {
            for code in 0..3usize.pow(len) {
                let input: Vec<u8> = (0..len)
                    .map(|i| b"\r\na"[code / 3usize.pow(i) % 3])
                    .collect();
                let whole = model::lines(&input, input.len());
                for cut in 0..=input.len() {
                    assert_eq!(model::lines(&input, cut), whole, "{input:?} cut {cut}");
                }
            }
        }
        let (ends, n) = model::lines(b"a\r\nb\rc\n\r", 8);
        assert_eq!(&ends[..n], [(0, 1), (3, 4), (5, 6), (7, 7)]);
    }

    /// Seeded random streams built from SSE tokens (fields, line endings,
    /// a BOM, multi-byte and invalid UTF-8, NUL), each cut into random
    /// chunks and also fed byte at a time: the events (and the last id /
    /// retry) never depend on the split, and a small limit errs the same.
    #[test]
    fn random_streams_split_invariant() {
        type Outcome = (Result<Vec<SseEvent>, String>, String, Option<u64>);
        const TOKENS: [&[u8]; 18] = [
            b"data:",
            b"data: ",
            b"id:",
            b"id: ",
            b"event:",
            b"retry:",
            b":",
            b"x",
            b"12",
            b"\n",
            b"\r",
            b"\r\n",
            b"\xef\xbb\xbf",
            "é".as_bytes(),
            b"\xff",
            b"\0",
            b" ",
            b"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy",
        ];
        let mut seed = 0x51_5e_5e_ed_u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let run = |max: usize, chunks: &mut dyn Iterator<Item = Bytes>| -> Outcome {
            let mut dec = SseDecoder::with_max_event_bytes(max);
            let mut out = Vec::new();
            for c in chunks {
                if let Err(e) = dec.push_into(c, &mut out) {
                    return (Err(e.to_string()), String::new(), None);
                }
            }
            (Ok(out), dec.last_event_id().to_owned(), dec.retry())
        };
        for _ in 0..4000 {
            let raw: Vec<u8> = (0..rnd() % 40)
                .flat_map(|_| {
                    TOKENS[(rnd() % TOKENS.len() as u64) as usize]
                        .iter()
                        .copied()
                })
                .collect();
            let max = if rnd() % 4 == 0 { 24 } else { 1 << 20 };
            let whole = run(max, &mut std::iter::once(Bytes::copy_from_slice(&raw)));
            let mut at = 0;
            let mut cuts = Vec::new();
            while at < raw.len() {
                let n = (1 + rnd() % 9) as usize;
                cuts.push(Bytes::copy_from_slice(&raw[at..(at + n).min(raw.len())]));
                at += n;
            }
            assert_eq!(run(max, &mut cuts.into_iter()), whole, "{raw:?}");
            let bytes = raw.iter().map(|b| Bytes::copy_from_slice(&[*b]));
            assert_eq!(
                run(max, &mut bytes.into_iter()),
                whole,
                "byte at a time {raw:?}"
            );
        }
    }

    #[test]
    fn basic_event_multi_data() {
        let ev = parse_split_everywhere(b"event: message\ndata: hello\ndata: world\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event(), Some("message"));
        assert_eq!(ev[0].data(), b"hello\nworld");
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
            assert_eq!(ev[0].data(), b"x");
        }
        let ev = parse_split_everywhere(b"data: a\rdata: b\r\ndata: c\n\r\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data(), b"a\nb\nc");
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
        assert_eq!(ev[0].data(), b"a");
    }

    #[test]
    fn fields_without_colon_space_and_comments() {
        let ev = parse_split_everywhere(b": comment\ndata\ndata:x\ndata:  y\nfoo: bar\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data(), b"\nx\n y");
    }

    #[test]
    fn no_dispatch_without_data_and_event_resets() {
        let ev = parse_split_everywhere(b"event: a\n\ndata: 1\n\nevent: b\nid: 7\n\ndata: 2\n\n");
        assert_eq!(ev.len(), 2);
        assert_eq!(
            ev[0].event(),
            None,
            "event from a data-less block must not leak"
        );
        assert_eq!(ev[0].id(), None);
        assert_eq!(ev[1].event(), None);
        assert_eq!(ev[1].id(), Some("7"), "id persists");
    }

    #[test]
    fn id_rules() {
        let ev = parse(b"id: 1\ndata: a\n\ndata: b\n\nid\ndata: c\n\nid: x\0y\ndata: d\n\n");
        let ids: Vec<_> = ev.iter().map(SseEvent::id).collect();
        assert_eq!(ids, [Some("1"), Some("1"), None, None]);
    }

    #[test]
    fn fields_survive_chunk_boundaries() {
        let ev = parse_split_everywhere(b"id: 1\nevent: e\ndata: a\ndata: b\n\ndata: c\n\n");
        assert_eq!(ev.len(), 2);
        assert_eq!((ev[0].id(), ev[0].event()), (Some("1"), Some("e")));
        assert_eq!(ev[0].data(), b"a\nb");
        assert_eq!(
            (ev[1].id(), ev[1].event(), ev[1].data()),
            (Some("1"), None, &b"c"[..])
        );
        let mut dec = SseDecoder::default();
        dec.push(Bytes::from_static(b"id: 42\n\n")).unwrap();
        assert_eq!(dec.last_event_id(), "42", "an id-only block commits");
        dec.reset_pending();
        assert_eq!(dec.last_event_id(), "42", "last id outlives the stream");
    }

    /// The reconnect cursor moves at a blank line only: an event cut off
    /// mid-block is not skipped on reconnect (WHATWG "dispatch the event").
    #[test]
    fn last_event_id_commits_at_dispatch() {
        let mut dec = SseDecoder::default();
        let out = dec
            .push(Bytes::from_static(b"id: 1\ndata: a\n\nid: 2\ndata: b\n"))
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(dec.last_event_id(), "1", "block 2 has not ended");
        dec.reset_pending(); // the stream ends mid-block
        assert_eq!(dec.last_event_id(), "1");
        let out = dec.push(Bytes::from_static(b"data: c\n\n")).unwrap();
        assert_eq!(out[0].id(), Some("1"), "the cut-off id is gone");
        // An empty id resets the cursor, at its blank line.
        dec.push(Bytes::from_static(b"id\n")).unwrap();
        assert_eq!(dec.last_event_id(), "1");
        dec.push(Bytes::from_static(b"\n")).unwrap();
        assert_eq!(dec.last_event_id(), "");
    }

    /// `event:` with an empty value is the default type, as absent.
    #[test]
    fn empty_event_type_is_the_default() {
        let ev = parse_split_everywhere(b"event:\ndata: x\n\nevent: a\nevent\ndata: y\n\n");
        assert_eq!((ev[0].event(), ev[0].event_type()), (None, "message"));
        assert_eq!(ev[1].event_type(), "message");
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
            out[0].retry(),
            Some(1500),
            "pending retry attaches to next event"
        );
        assert_eq!(out[1].retry(), Some(3000));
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
        assert_eq!(ev[0].data(), b"\xff\xfe");
        assert_eq!(ev[0].event(), Some("caf\u{FFFD}"));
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
    fn large_events_share_the_chunk_small_ones_are_inline() {
        let big = "x".repeat(INLINE);
        let raw =
            format!("id: 9\ndata: {big}\n\ndata: {big}\n\ndata: a\ndata: {big}\n\ndata: s\n\n");
        let chunk = Bytes::from(raw);
        let mut dec = SseDecoder::default();
        let out = dec.push(chunk.clone()).unwrap();
        let range = chunk.as_ptr_range();
        assert!(range.contains(&out[0].data().as_ptr()), "zero-copy data");
        assert_eq!(out[0].clone().into_data(), big.as_bytes());
        let id = out[0].id().unwrap();
        assert!(range.contains(&id.as_ptr()), "zero-copy id");
        assert_eq!(id.as_ptr(), out[1].id().unwrap().as_ptr(), "inherited id");
        // Multi-line data gets a buffer of its own, fields included.
        assert_eq!(out[2].data(), format!("a\n{big}").as_bytes());
        assert_eq!(out[2].id(), Some("9"));
        assert!(!range.contains(&out[2].id().unwrap().as_ptr()));
        // Small: copied inline, nothing borrowed from the chunk.
        assert_eq!((out[3].data(), out[3].id()), (&b"s"[..], Some("9")));
        assert!(!range.contains(&out[3].data().as_ptr()));
        // Owned data shares the chunk only when it is most of it.
        let small = out[0].clone().into_data();
        assert!(
            !range.contains(&small.as_ptr()),
            "copied out of a big chunk"
        );
        let alone = Bytes::from(format!(
            "data: {}

",
            "y".repeat(INLINE * 4)
        ));
        let ev = SseDecoder::default().push(alone.clone()).unwrap().remove(0);
        assert!(alone.as_ptr_range().contains(&ev.into_data().as_ptr()));
    }

    #[test]
    fn pull_one_event_at_a_time_and_feed_before_drain() {
        let mut dec = SseDecoder::default();
        dec.feed(Bytes::from_static(b"data: a\n\ndata: b\n\nda"));
        assert_eq!(dec.next_event().unwrap().unwrap().data(), b"a");
        // Fed before `b` was pulled: the unscanned tail is kept in front.
        dec.feed(Bytes::from_static(b"ta: c\n\n"));
        let rest: Vec<_> = std::iter::from_fn(|| dec.next_event().unwrap())
            .map(SseEvent::into_data)
            .collect();
        assert_eq!(rest, [&b"b"[..], b"c"]);
    }

    #[test]
    fn stream_over_body() {
        use futures_core::Stream;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        use crate::reactor::BodyStream;
        let (tx, rx) = BodyStream::pair();
        let mut s = rx.frames(SseDecoder::default());
        let mut cx = Context::from_waker(Waker::noop());
        tx.push(&b"data: a\n\ndata: b\r\n\r\nda"[..]);
        tx.push(&b"ta: c\n\n"[..]);
        tx.close();
        let mut got = Vec::new();
        while let Poll::Ready(Some(ev)) = Pin::new(&mut s).poll_next(&mut cx) {
            got.push(ev.unwrap().into_data());
        }
        assert_eq!(got, [&b"a"[..], b"b", b"c"]);
    }

    #[test]
    fn terminal_error_releases_the_transfer() {
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};

        use futures_core::Stream;

        use crate::reactor::{BodyControl, BodyStream};

        #[derive(Default)]
        struct Cancels(AtomicUsize);
        impl BodyControl for Cancels {
            fn set_paused(&self, _: bool) {}
            fn cancel(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let (tx, rx) = BodyStream::pair();
        let probe = Arc::new(Cancels::default());
        tx.set_control(Arc::clone(&probe) as Arc<dyn BodyControl>);
        let mut s = rx.frames(SseDecoder::with_max_event_bytes(8));
        tx.push(&b"data: far too long for the cap\n\n"[..]);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut s).poll_next(&mut cx),
            Poll::Ready(Some(Err(_)))
        ));
        // The caller still holds the exhausted stream: the backend is
        // cancelled anyway and nothing more is buffered.
        assert_eq!(probe.0.load(Ordering::SeqCst), 1);
        assert!(tx.is_closed());
        assert!(matches!(
            Pin::new(&mut s).poll_next(&mut cx),
            Poll::Ready(None)
        ));
    }
}
