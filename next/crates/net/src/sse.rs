//! Server-Sent Events: the WHATWG event-stream decoder over any byte stream.
//!
//! - Lines end in CRLF, LF or CR, in any mix, split across chunks anywhere.
//! - A blank line dispatches. `data` lines join with `\n`. An event with no `data` line is
//!   not dispatched (and its `event` name is dropped); `data` with an empty value is.
//! - `:` lines are comments. `field: value` drops one leading space; a line without a colon
//!   is a field with an empty value; unknown fields are ignored.
//! - `id` sets the last event id (ignored if it contains NUL); every event carries it.
//!   `retry` counts only when all ASCII digits and rides on the next dispatched event.
//! - One leading UTF-8 BOM is stripped, wherever the chunks are cut. Invalid UTF-8 is a [`Kind::Protocol`] error.
//! - An event (its raw bytes, terminator included) larger than the limit is
//!   [`Kind::BodyLimit`]. A partial event at the end of the stream is discarded.
//!
//! An event that lies within one chunk is parsed in place, one pass over its lines, and its
//! long [`Text`] fields are zero-copy slices of the chunk (short ones are copied inline).
//! One that spans chunks is assembled in a bounded residue buffer first. Memory is bounded
//! by the limit plus one chunk.

use std::{
    fmt,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Bytes, BytesMut};

use crate::{Body, Error, Kind, Response, Text};

/// Default cap on one event, in raw bytes.
const DEFAULT_LIMIT: usize = 1 << 20;
/// Input decoded in one `poll_next` before yielding to the executor.
const POLL_BUDGET: usize = 256 << 10;
/// What one poll of the inner stream costs against [`POLL_BUDGET`] at least, so a source that
/// is always ready with empty chunks still yields (after `POLL_BUDGET / MIN_COST` polls).
const MIN_COST: usize = 4 << 10;
const BOM: &[u8] = "\u{feff}".as_bytes();

/// One dispatched server-sent event.
#[expect(
    clippy::struct_field_names,
    reason = "the WHATWG field names: event, data, id, retry"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// The `event` field; `None` means the default type `"message"`.
    pub event: Option<Text>,
    /// The `data` lines joined with `\n`; may be empty.
    pub data: Text,
    /// The last event id in effect when the event was dispatched.
    pub id: Option<Text>,
    /// The `retry` reconnection delay announced since the previous event, if any.
    pub retry: Option<Duration>,
}

/// A stream of [`Event`]s decoded from a byte stream (by default a response [`Body`]).
///
/// Fused: after the first `Err` or the end of the input it yields `None` forever.
pub struct Events<S = Body> {
    /// Pinned on the heap once per stream: `S` need not be `Unpin`, and the pin is safe
    /// code (a field projection would need `unsafe`). One allocation per connection.
    inner: Pin<Box<S>>,
    limit: usize,
    /// Input decoded in one `poll_next` before yielding to the executor.
    budget: usize,
    /// Input received, of which `chunk[pos..]` is not yet scanned.
    chunk: Bytes,
    pos: usize,
    /// The longest prefix of `chunk` that is valid UTF-8.
    text: Text,
    /// The head of an event whose end is still to come (never above `limit`).
    residue: BytesMut,
    scan: Scan,
    /// What the stream remembers between events.
    state: State,
    bom: Bom,
    done: bool,
}

/// The leading byte order mark: the stream's first bytes are matched against it before any
/// line is scanned, so a chunk edge inside it changes nothing.
#[derive(Clone, Copy)]
enum Bom {
    /// This many leading bytes of the mark have arrived and are held back.
    Held(u8),
    /// Decided: the mark was stripped, or the stream began with something else.
    Done,
}

/// What the stream remembers between events.
struct State {
    /// Owned (never a slice of a chunk), so it pins no more than its own bytes.
    id: Option<Text>,
    retry: Option<Duration>,
}

impl<S> Events<S> {
    /// Decodes `body` with the default 1 MiB event cap.
    pub fn new(body: S) -> Self {
        const LIMIT: NonZeroUsize =
            NonZeroUsize::new(DEFAULT_LIMIT).expect("the default cap is not zero");
        Self::with_limit(body, LIMIT)
    }

    /// Decodes `body`; an event larger than `max_event` raw bytes fails the stream with
    /// [`Kind::BodyLimit`].
    pub fn with_limit(body: S, max_event: NonZeroUsize) -> Self {
        Self {
            inner: Box::pin(body),
            limit: max_event.get(),
            budget: POLL_BUDGET,
            chunk: Bytes::new(),
            pos: 0,
            text: Text::default(),
            residue: BytesMut::new(),
            scan: Scan::new(),
            bom: Bom::Held(0),
            state: State {
                id: None,
                retry: None,
            },
            done: false,
        }
    }

    /// The last event id seen, as sent on reconnection in `Last-Event-ID`.
    pub fn last_event_id(&self) -> Option<&str> {
        self.state.id.as_ref().map(Text::as_str)
    }

    /// Takes a received chunk as the pending input.
    fn feed(&mut self, chunk: Bytes) {
        self.text = Text::valid_prefix(&chunk);
        self.chunk = chunk;
        self.pos = 0;
    }

    /// Takes the next raw event off the pending input, counting its bytes into `spent`.
    fn take(&mut self, spent: &mut usize) -> Result<Taken, Error> {
        if matches!(self.bom, Bom::Held(_)) && self.skip_bom() {
            return Ok(Taken::More);
        }
        // The LF of a CRLF whose CR ended the last event is no part of the next one.
        if self.residue.is_empty()
            && self.pos < self.chunk.len()
            && self.scan.take_pending_lf()
            && self.chunk[self.pos] == b'\n'
        {
            self.pos += 1;
        }
        // An event that begins and ends in the valid text of the pending chunk is parsed where
        // it lies, in one pass. Anything else (a cut anywhere, invalid text) takes the general
        // path below.
        if self.residue.is_empty()
            && let Some(parsed) = parse(&self.text, self.pos, self.limit, &self.state)?
        {
            let used = parsed.used;
            // A blank line ended by a CR at the end of the chunk owns the LF that may follow:
            // it is charged here, as when both arrive together.
            self.pos += used;
            let owes_lf = self.pos == self.chunk.len() && self.chunk[self.pos - 1] == b'\r';
            if used + usize::from(owes_lf) > self.limit {
                return Err(over_limit());
            }
            if owes_lf {
                self.scan.owe_lf();
            }
            *spent += used;
            return Ok(self.commit(parsed));
        }
        let Some(block) = self.take_block()? else {
            return Ok(Taken::More);
        };
        let text = Text::try_from(block)
            .map_err(|_| Error::new(Kind::Protocol, "invalid UTF-8 in event stream"))?;
        let parsed = parse(&text, 0, self.limit, &self.state)?
            .ok_or_else(|| Error::new(Kind::Protocol, "truncated event"))?;
        *spent += parsed.used;
        Ok(self.commit(parsed))
    }

    /// Takes in what an accepted event changed in the stream's memory.
    fn commit(&mut self, parsed: Parsed) -> Taken {
        if let IdChange::Set(id) = parsed.id {
            self.state.id = id;
        }
        self.state.retry = parsed.retry;
        parsed.event.map_or(Taken::Skipped, Taken::Event)
    }

    /// Matches the pending input against the byte order mark at the start of the stream.
    /// `true`: it ended inside the mark (more input decides).
    fn skip_bom(&mut self) -> bool {
        let Bom::Held(held) = self.bom else {
            return false;
        };
        let want = &BOM[usize::from(held)..];
        let rest = &self.chunk[self.pos..];
        let n = rest.iter().zip(want).take_while(|(a, b)| a == b).count();
        if n == want.len() {
            self.pos += n;
            self.bom = Bom::Done;
        } else if n == rest.len() {
            self.pos += n;
            self.bom = Bom::Held(held + u8::try_from(n).unwrap_or_default());
            return true;
        } else {
            // Not the mark after all: what was held is the start of the first line.
            self.residue.extend_from_slice(&BOM[..usize::from(held)]);
            self.scan.line_empty &= held == 0;
            self.bom = Bom::Done;
        }
        false
    }

    /// Scans the pending chunk for the end of the current event (a blank line) and returns the
    /// event's raw bytes (a slice of the chunk, or the assembled residue when the event began
    /// in an earlier chunk). `None` buffers the chunk into the residue.
    fn take_block(&mut self) -> Result<Option<Bytes>, Error> {
        let data = &self.chunk[self.pos..];
        let end = self.scan.block_end(data);
        let taken = end.unwrap_or(data.len());
        // See `take`: the LF a CR at the end of the chunk may still be followed by.
        let owed = usize::from(end.is_some() && self.scan.pending_lf());
        if self.residue.len() + taken + owed > self.limit {
            return Err(over_limit());
        }
        Ok(if end.is_none() {
            self.residue.extend_from_slice(data);
            self.pos = self.chunk.len();
            None
        } else if self.residue.is_empty() {
            let block = self.chunk.slice(self.pos..self.pos + taken);
            self.pos += taken;
            Some(block)
        } else {
            self.residue.extend_from_slice(&data[..taken]);
            self.pos += taken;
            Some(self.residue.split().freeze())
        })
    }
}

fn over_limit() -> Error {
    Error::new(Kind::BodyLimit, "event over the size limit")
}

/// What taking one raw event off the pending input came to.
enum Taken {
    /// It dispatched this event.
    Event(Event),
    /// It dispatched nothing (comments, an event without `data`).
    Skipped,
    /// The input holds no complete event.
    More,
}

/// One parsed event: the raw bytes it spans and what it dispatched.
struct Parsed {
    /// The raw bytes it spans, terminator included.
    used: usize,
    event: Option<Event>,
    /// What the event did to the last event id.
    id: IdChange,
    /// The `retry` still to ride on a later event.
    retry: Option<Duration>,
}

/// What an event does to the last event id.
enum IdChange {
    Keep,
    /// Sets it (`None` clears it).
    Set(Option<Text>),
}

/// The fields a line can set.
#[derive(Clone, Copy)]
enum Field {
    Data,
    Event,
    Id,
    Retry,
}

/// Parses the event that starts at `text[from..]`, one pass over its lines. `Ok(None)` when
/// no blank line ends it in `text` yet; [`Kind::BodyLimit`] as soon as it outgrows `limit`,
/// before any field is built. Its long fields share `text`; `state` is only read: what the
/// event changes in it is in [`Parsed`], for the caller to commit once it accepts the event.
fn parse(text: &Text, from: usize, limit: usize, state: &State) -> Result<Option<Parsed>, Error> {
    let input = text.as_str().as_bytes();
    let mut at = from;
    let (mut name, mut data, mut id, mut retry) = (None, None::<Text>, IdChange::Keep, None);
    let mut joined = String::new();
    loop {
        let Some(rest) = input.get(at..) else {
            return Ok(None);
        };
        let Some(end) = line_end(rest) else {
            return Ok(None);
        };
        let line = &rest[..end];
        let start = at;
        at += end + 1;
        if rest[end] == b'\r' && input.get(at) == Some(&b'\n') {
            at += 1;
        }
        if at - from > limit {
            return Err(over_limit());
        }
        let Some(&first) = line.first() else {
            break;
        };
        let (field, skip) = match first {
            b'd' => (Field::Data, value_at(line, b"data")),
            b'e' => (Field::Event, value_at(line, b"event")),
            b'i' => (Field::Id, value_at(line, b"id")),
            b'r' => (Field::Retry, value_at(line, b"retry")),
            _ => continue,
        };
        let Some(skip) = skip else {
            continue;
        };
        let value = start + skip..start + end;
        match field {
            Field::Data => match &data {
                None => data = Some(text.substr(value)),
                Some(first) => {
                    if joined.is_empty() {
                        joined.push_str(first);
                    }
                    joined.push('\n');
                    joined.push_str(&text.as_str()[value]);
                }
            },
            Field::Event => {
                name = (!value.is_empty()).then(|| text.substr(value));
            }
            Field::Id if input[value.clone()].iter().all(|&byte| byte != 0) => {
                id = IdChange::Set((!value.is_empty()).then(|| text.substr(value).detached()));
            }
            Field::Retry
                if !value.is_empty() && input[value.clone()].iter().all(u8::is_ascii_digit) =>
            {
                let ms = input[value].iter().fold(0_u64, |ms, digit| {
                    ms.saturating_mul(10)
                        .saturating_add(u64::from(digit - b'0'))
                });
                retry = Some(Duration::from_millis(ms));
            }
            _ => {}
        }
    }
    if !joined.is_empty() {
        data = Some(Text::from(joined));
    }
    let retry = retry.or(state.retry);
    let event = data.map(|data| Event {
        event: name,
        data,
        id: match &id {
            IdChange::Keep => state.id.clone(),
            IdChange::Set(id) => id.clone(),
        },
        retry,
    });
    Ok(Some(Parsed {
        used: at - from,
        // A dispatched event takes the announced delay with it.
        retry: if event.is_some() { None } else { retry },
        id,
        event,
    }))
}

/// Where the value of field `name` starts in `line` (`name`, `name:` or `name: value`), or
/// `None` when the line is another field.
fn value_at<const N: usize>(line: &[u8], name: &[u8; N]) -> Option<usize> {
    match line.strip_prefix(name)? {
        [] => Some(line.len()),
        [b':', rest @ ..] => Some(N + 1 + usize::from(rest.first() == Some(&b' '))),
        _ => None,
    }
}

/// The line scanner: where an event ends in input that arrives in chunks cut anywhere.
///
/// An event ends at a blank line. The scanner holds only what a cut can split: whether the
/// line it is in has content, and whether a CR just ended a line (an LF next belongs to it).
#[derive(Clone, Copy, Debug)]
struct Scan {
    /// The current line has no content yet.
    line_empty: bool,
    /// The last byte was a CR, so an LF next is part of the same line end.
    skip_lf: bool,
}

impl Scan {
    const fn new() -> Self {
        Self {
            line_empty: true,
            skip_lf: false,
        }
    }

    /// Whether the line end just scanned was a CR at the end of the chunk, so that an LF may
    /// still follow as part of it.
    const fn pending_lf(self) -> bool {
        self.skip_lf
    }

    /// Takes the pending LF off the books: the caller disposes of it.
    const fn take_pending_lf(&mut self) -> bool {
        std::mem::replace(&mut self.skip_lf, false)
    }

    /// An event ended in a CR at the end of the chunk: an LF that follows is part of its end.
    const fn owe_lf(&mut self) {
        self.skip_lf = true;
    }

    /// Scans the next chunk: the offset just past the blank line that ends the event (and
    /// past the LF of a CRLF that ends it), or `None` when the chunk holds no event end.
    /// The state carries across: a chunk's scan continues the line the last one left.
    fn block_end(&mut self, data: &[u8]) -> Option<usize> {
        let mut i = 0;
        while i < data.len() {
            if std::mem::take(&mut self.skip_lf) && data[i] == b'\n' {
                i += 1;
                continue;
            }
            let Some(p) = line_end(&data[i..]) else {
                self.line_empty = false;
                break;
            };
            let blank = self.line_empty && p == 0;
            let at = i + p;
            i = at + 1;
            if data[at] == b'\r' {
                match data.get(i) {
                    Some(b'\n') => i += 1,
                    None => self.skip_lf = true,
                    Some(_) => {}
                }
            }
            self.line_empty = true;
            if blank {
                return Some(i);
            }
        }
        None
    }
}

/// The offset of the first CR or LF in `data`. Lines are mostly short, where calling into the
/// SIMD search costs more than the search: the first 64 bytes are tested a word at a time,
/// longer lines go to `memchr2`.
fn line_end(data: &[u8]) -> Option<usize> {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    let mut i = 0;
    while i < 64
        && let Some(word) = data[i..].first_chunk::<8>()
    {
        // Flags the bytes below 0x0e, CR and LF among them. Only the lowest flag is exact (a
        // borrow can raise the ones above it), so each flagged byte is checked itself.
        let w = u64::from_le_bytes(*word);
        let mut flags = w.wrapping_sub(ONES * 0x0e) & !w & (ONES << 7);
        while flags != 0 {
            let at = i + (flags.trailing_zeros() / 8) as usize;
            if matches!(data[at], b'\r' | b'\n') {
                return Some(at);
            }
            flags &= flags - 1;
        }
        i += 8;
    }
    memchr::memchr2(b'\r', b'\n', &data[i..]).map(|j| i + j)
}

impl<S> fmt::Debug for Events<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Events")
            .field("limit", &self.limit)
            .field("last_event_id", &self.last_event_id())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<S> futures_core::Stream for Events<S>
where
    S: futures_core::Stream<Item = Result<Bytes, Error>>,
{
    type Item = Result<Event, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = Pin::into_inner(self);
        if this.done {
            return Poll::Ready(None);
        }
        let mut spent = 0;
        loop {
            if spent >= this.budget {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            match this.take(&mut spent) {
                Err(e) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(e)));
                }
                Ok(Taken::Event(event)) => return Poll::Ready(Some(Ok(event))),
                Ok(Taken::Skipped) => {}
                Ok(Taken::More) => match this.inner.as_mut().poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) => {
                        spent += chunk.len().max(MIN_COST);
                        this.feed(chunk);
                    }
                    Poll::Ready(Some(Err(e))) => {
                        this.done = true;
                        return Poll::Ready(Some(Err(e)));
                    }
                    Poll::Ready(None) => {
                        this.done = true;
                        this.residue.clear();
                        return Poll::Ready(None);
                    }
                },
            }
        }
    }
}

/// Validates that `response` is `text/event-stream` and decodes its body.
///
/// The media type is compared case-insensitively and its parameters are ignored.
///
/// # Errors
///
/// [`Kind::Protocol`] when `content-type` is missing or another media type.
pub fn events(response: Response) -> Result<Events, Error> {
    let is_stream = response.headers.get("content-type").is_some_and(|value| {
        let media = value.split_once(';').map_or(value, |(media, _)| media);
        media.trim().eq_ignore_ascii_case("text/event-stream")
    });
    if is_stream {
        Ok(Events::new(response.body))
    } else {
        Err(Error::new(Kind::Protocol, "not an event stream"))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::poll_fn,
        pin::pin,
        sync::Arc,
        task::{Wake, Waker},
        thread::{self, Thread},
    };

    use futures_core::Stream;

    use super::*;
    use crate::{Headers, Status, Url, Version};

    struct Park(Thread);

    impl Wake for Park {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::from(Arc::new(Park(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
            thread::park();
        }
    }

    struct Chunks(VecDeque<Result<Bytes, Error>>);

    impl Stream for Chunks {
        type Item = Result<Bytes, Error>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn chunks(parts: &[&[u8]]) -> Chunks {
        Chunks(
            parts
                .iter()
                .map(|p| Ok(Bytes::copy_from_slice(p)))
                .collect(),
        )
    }

    /// Everything the stream yields (up to the first error), then asserts it is fused.
    fn drain<S: Stream<Item = Result<Bytes, Error>> + Unpin>(
        events: &mut Events<S>,
    ) -> Vec<Result<Event, Error>> {
        block_on(async {
            let mut out = Vec::new();
            while let Some(item) = poll_fn(|cx| Pin::new(&mut *events).poll_next(cx)).await {
                let failed = item.is_err();
                out.push(item);
                if failed {
                    break;
                }
            }
            assert!(
                poll_fn(|cx| Pin::new(&mut *events).poll_next(cx))
                    .await
                    .is_none()
            );
            out
        })
    }

    fn decode(parts: &[&[u8]]) -> Vec<Result<Event, Error>> {
        drain(&mut Events::new(chunks(parts)))
    }

    fn ok(parts: &[&[u8]]) -> Vec<Event> {
        decode(parts)
            .into_iter()
            .map(|e| e.expect("event"))
            .collect()
    }

    fn ev(event: Option<&str>, data: &str, id: Option<&str>, retry_ms: Option<u64>) -> Event {
        Event {
            event: event.map(|s| Text::from(s.to_owned())),
            data: Text::from(data.to_owned()),
            id: id.map(|s| Text::from(s.to_owned())),
            retry: retry_ms.map(Duration::from_millis),
        }
    }

    const FIXTURE: &[u8] = b"retry: 1500\r\nevent: tick\r\nid: 7\r\ndata: a\r\ndata: b\r\n\r\n\
        data:solo\n\n: keepalive\n\ndata: cr\r\rdata\n\n";

    fn expected() -> Vec<Event> {
        vec![
            ev(Some("tick"), "a\nb", Some("7"), Some(1500)),
            ev(None, "solo", Some("7"), None),
            ev(None, "cr", Some("7"), None),
            ev(None, "", Some("7"), None),
        ]
    }

    #[test]
    fn fixture_in_one_chunk() {
        assert_eq!(ok(&[FIXTURE]), expected());
    }

    /// A blank line ending in CRLF is charged the same whatever the cut: over the cap at
    /// eight bytes, within it at nine.
    #[test]
    fn the_cap_charges_a_crlf_end_alike_under_every_split() {
        const INPUT: &[u8] = b"data:x\n\r\n";
        for (cap, fits) in [(8, false), (9, true)] {
            let cap = NonZeroUsize::new(cap).expect("cap");
            let run = |parts: &[&[u8]]| drain(&mut Events::with_limit(chunks(parts), cap));
            let mut cases = vec![vec![INPUT]];
            cases.extend((1..INPUT.len()).map(|k| vec![&INPUT[..k], &INPUT[k..]]));
            for parts in cases {
                let got = run(&parts);
                assert_eq!(
                    got.first().is_some_and(Result::is_ok),
                    fits,
                    "cap {cap} split {:?}: {got:?}",
                    parts.iter().map(|p| p.len()).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn fixture_split_at_every_byte() {
        for k in 1..FIXTURE.len() {
            let (a, b) = FIXTURE.split_at(k);
            assert_eq!(ok(&[a, b]), expected(), "split at {k}");
        }
        let singles: Vec<&[u8]> = FIXTURE.chunks(1).collect();
        assert_eq!(ok(&singles), expected());
    }

    #[test]
    fn fixture_split_in_three_everywhere() {
        // Miri interprets ~4,000 decodes for half an hour; a stride keeps every code path
        // (cuts inside CRLF, fields and values) at a fraction of the cases.
        let step = if cfg!(miri) { 5 } else { 1 };
        for j in (1..FIXTURE.len()).step_by(step) {
            for k in (j + 1..FIXTURE.len()).step_by(step) {
                let got = ok(&[&FIXTURE[..j], &FIXTURE[j..k], &FIXTURE[k..]]);
                assert_eq!(got, expected(), "splits at {j}, {k}");
            }
        }
    }

    #[test]
    fn line_ends() {
        for sep in ["\n", "\r", "\r\n"] {
            let input = format!("data: x{sep}data: y{sep}{sep}data: z{sep}{sep}");
            assert_eq!(
                ok(&[input.as_bytes()]),
                vec![ev(None, "x\ny", None, None), ev(None, "z", None, None)],
                "{sep:?}"
            );
        }
    }

    #[test]
    fn line_end_finds_the_first_cr_or_lf() {
        let plain = |data: &[u8]| data.iter().position(|b| matches!(b, b'\r' | b'\n'));
        // Every short input over bytes the word test must tell apart: the line ends, bytes
        // just below and above them, a control byte, and text.
        let alphabet = [b'\n', b'\r', 0x09, 0x0b, 0x0e, 0x80, b'a'];
        let len = if cfg!(miri) { 4 } else { 8 };
        for n in 0..=len {
            for mut k in 0..alphabet.len().pow(u32::try_from(n).expect("small")) {
                let data: Vec<u8> = (0..n)
                    .map(|_| {
                        let byte = alphabet[k % alphabet.len()];
                        k /= alphabet.len();
                        byte
                    })
                    .collect();
                assert_eq!(line_end(&data), plain(&data), "{data:?}");
            }
        }
        // Past the word loop, and at each offset around its end.
        for at in 60..80 {
            let mut data = vec![b'x'; 100];
            data[at] = b'\r';
            assert_eq!(line_end(&data), Some(at));
            data[at] = b'\t';
            assert_eq!(line_end(&data), None);
        }
    }

    #[test]
    fn bom_is_stripped_once() {
        let want = vec![ev(None, "x", None, None)];
        assert_eq!(ok(&[b"\xEF\xBB\xBFdata: x\n\n"]), want);
        assert_eq!(ok(&[b"\xEF", b"\xBB", b"\xBFdata: x\n\n"]), want);
        // Only at the stream start: later, it is part of the field name.
        assert_eq!(ok(&[b"data: x\n\n\xEF\xBB\xBFdata: y\n\n"]), want);
    }

    /// The mark and the line end after it, cut at every point (and in three): the same as in
    /// one chunk.
    #[test]
    fn a_bom_cut_by_chunks_decodes_like_one_chunk() {
        const INPUT: &[u8] = b"\xef\xbb\xbf\ndata: x\n\n";
        let want = vec![ev(None, "x", None, None)];
        assert_eq!(ok(&[INPUT]), want);
        for k in 1..INPUT.len() {
            assert_eq!(ok(&[&INPUT[..k], &INPUT[k..]]), want, "split at {k}");
            for j in k + 1..INPUT.len() {
                let parts = [&INPUT[..k], &INPUT[k..j], &INPUT[j..]];
                assert_eq!(ok(&parts), want, "splits at {k}, {j}");
            }
        }
    }

    /// Bytes that began like the mark but are another character stay in the first line.
    #[test]
    fn a_held_back_mark_prefix_that_is_not_the_mark_is_content() {
        let want = vec![ev(None, "y", None, None)];
        // U+FEFE: a first line of that one character names no field.
        assert_eq!(ok(&[b"\xef\xbb", b"\xbe\n\ndata: y\n\n"]), want);
        assert_eq!(ok(&[b"\xef", b"\xbb\xbe\n\ndata: y\n\n"]), want);
        assert_eq!(ok(&[b"\xef\xbb\xbe\n\ndata: y\n\n"]), want);
    }

    /// An event over the cap in one chunk fails before it changes what the stream remembers.
    #[test]
    fn an_oversize_event_in_one_chunk_leaves_the_stream_state_alone() {
        let limit = NonZeroUsize::new(64).expect("nonzero");
        let mut input = b"data: ok\n\nid: gone\nretry: 9\n".to_vec();
        input.extend(b"data: 0123456789\n".repeat(1000));
        input.push(b'\n');
        let mut events = Events::with_limit(chunks(&[&input]), limit);
        let got = drain(&mut events);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].as_ref().expect("first"), &ev(None, "ok", None, None));
        assert_eq!(got[1].as_ref().expect_err("cap").kind, Kind::BodyLimit);
        assert_eq!(events.last_event_id(), None);
    }

    /// A long id kept across events does not keep the chunk it arrived in alive.
    #[test]
    fn a_long_id_is_copied_out_of_its_chunk() {
        let id = "i".repeat(40);
        let mut input = format!("id: {id}\ndata: a\n\n").into_bytes();
        input.extend(b"data: b\n\n".repeat(100));
        let chunk = Bytes::from(input);
        let (start, end) = (
            chunk.as_ptr() as usize,
            chunk.as_ptr() as usize + chunk.len(),
        );
        let mut events = Events::new(Chunks(VecDeque::from([Ok(chunk)])));
        let got = drain(&mut events);
        assert_eq!(got.len(), 101);
        for event in got {
            let kept = event.expect("event").id.expect("id").into_bytes();
            let at = kept.as_ptr() as usize;
            assert_eq!(kept, id.as_bytes());
            assert!(at < start || at >= end, "the id is a slice of the chunk");
        }
        assert_eq!(events.last_event_id(), Some(id.as_str()));
    }

    #[test]
    fn comments_and_unknown_fields_are_ignored() {
        let got = ok(&[b": hi\nfoo: bar\ndata: x\n:data: no\n\n"]);
        assert_eq!(got, vec![ev(None, "x", None, None)]);
    }

    #[test]
    fn empty_data_and_name_only_events() {
        // `data` with no value dispatches; an event with no data line does not.
        assert_eq!(ok(&[b"data\n\n"]), vec![ev(None, "", None, None)]);
        assert_eq!(ok(&[b"data:\ndata:\n\n"]), vec![ev(None, "\n", None, None)]);
        assert_eq!(ok(&[b"event: x\n\n\n\n:c\n\n"]), []);
        // The dropped name does not leak into the next event.
        assert_eq!(
            ok(&[b"event: x\n\ndata: a\n\n"]),
            vec![ev(None, "a", None, None)]
        );
    }

    #[test]
    fn only_one_leading_space_is_stripped() {
        assert_eq!(ok(&[b"data:  two\n\n"]), vec![ev(None, " two", None, None)]);
        assert_eq!(ok(&[b"data:x:y\n\n"]), vec![ev(None, "x:y", None, None)]);
    }

    #[test]
    fn multi_line_data() {
        let got = ok(&[b"data: a\ndata\ndata: \ndata: d\n\n"]);
        assert_eq!(got, vec![ev(None, "a\n\n\nd", None, None)]);
    }

    #[test]
    fn id_persists_resets_and_rejects_nul() {
        let mut events = Events::new(chunks(&[
            b"id: 1\ndata: a\n\n",
            b"data: b\n\nid: x\0y\ndata: c\n\n",
            b"id\ndata: d\n\n",
        ]));
        let ids: Vec<_> = drain(&mut events)
            .into_iter()
            .map(|e| e.expect("event").id.map(|t| t.as_str().to_owned()))
            .collect();
        assert_eq!(
            ids,
            [Some("1".into()), Some("1".into()), Some("1".into()), None]
        );
        assert_eq!(events.last_event_id(), None);

        let mut events = Events::new(chunks(&[b"id: 9\n\n"]));
        drain(&mut events);
        assert_eq!(events.last_event_id(), Some("9"));
    }

    #[test]
    fn retry_digits_only_and_rides_on_the_next_event() {
        let got = ok(&[b"retry: 12a\ndata: a\n\nretry: 250\n\ndata: b\n\ndata: c\n\n"]);
        assert_eq!(
            got,
            vec![
                ev(None, "a", None, None),
                ev(None, "b", None, Some(250)),
                ev(None, "c", None, None),
            ]
        );
        let got = ok(&[b"retry: 99999999999999999999999\ndata: a\n\n"]);
        assert_eq!(got[0].retry, Some(Duration::from_millis(u64::MAX)));
        assert_eq!(ok(&[b"retry:\ndata: a\n\n"])[0].retry, None);
    }

    #[test]
    fn long_fields_in_one_chunk_are_zero_copy() {
        let chunk = Bytes::from_static(
            b"event: a-rather-long-event-name\ndata: a payload past the inline size\n\n",
        );
        let range = chunk.as_ptr_range();
        let mut events = Events::new(Chunks(VecDeque::from([Ok(chunk)])));
        let got = drain(&mut events).remove(0).expect("event");
        let inside = |t: &Text| range.contains(&t.as_str().as_ptr());
        assert!(inside(&got.data));
        assert!(inside(got.event.as_ref().expect("event name")));
    }

    #[test]
    fn short_fields_are_copied_inline() {
        let chunk = Bytes::from_static(b"id: 7\nevent: tick\ndata: hello\n\n");
        let range = chunk.as_ptr_range();
        let mut events = Events::new(Chunks(VecDeque::from([Ok(chunk)])));
        let got = drain(&mut events).remove(0).expect("event");
        let inside = |t: &Text| range.contains(&t.as_str().as_ptr());
        assert_eq!(got, ev(Some("tick"), "hello", Some("7"), None));
        assert!(!inside(&got.data) && !inside(got.id.as_ref().expect("id")));
    }

    #[test]
    fn event_over_the_cap() {
        let limit = NonZeroUsize::new(16).expect("nonzero");
        // Exactly at the cap passes, one byte more fails.
        let mut at_cap = Events::with_limit(chunks(&[b"data: 1234567\n\n"]), limit);
        assert_eq!(drain(&mut at_cap).len(), 1);
        let mut over = Events::with_limit(chunks(&[b"data: 123456789\n\n"]), limit);
        assert_eq!(
            drain(&mut over).remove(0).expect_err("over the cap").kind,
            Kind::BodyLimit
        );
        // Spread over chunks, and never finding a line end at all.
        let mut spread = Events::with_limit(chunks(&[b"data: 123", b"45678", b"90\n\n"]), limit);
        assert_eq!(
            drain(&mut spread).remove(0).expect_err("cap").kind,
            Kind::BodyLimit
        );
        let mut endless = Events::with_limit(chunks(&[&[b'a'; 40]]), limit);
        assert_eq!(
            drain(&mut endless).remove(0).expect_err("cap").kind,
            Kind::BodyLimit
        );
        // The cap is per event, not per stream.
        let many = b"data: 1234567\n\n".repeat(50);
        assert_eq!(
            drain(&mut Events::with_limit(chunks(&[&many]), limit)).len(),
            50
        );
    }

    #[test]
    fn invalid_utf8_is_a_protocol_error() {
        let got = decode(&[b"data: a\n\ndata: \xFF\n\ndata: b\n\n"]);
        assert_eq!(got.len(), 2);
        assert!(got[0].is_ok());
        assert_eq!(got[1].as_ref().expect_err("utf-8").kind, Kind::Protocol);
        // Anywhere in the event: a comment or an ignored field is no exception.
        for input in [&b": \xFF\ndata: a\n\n"[..], b"x-\xFF: y\ndata: a\n\n"] {
            let got = decode(&[input]);
            assert_eq!(got.len(), 1, "{input:?}");
            assert_eq!(got[0].as_ref().expect_err("utf-8").kind, Kind::Protocol);
        }
    }

    #[test]
    fn a_character_cut_by_a_chunk_edge_decodes_whole() {
        let input = "data: h\u{e9}llo \u{4e16}\u{754c}\n\ndata: \u{1f600}\n\n".as_bytes();
        let want = vec![
            ev(None, "h\u{e9}llo \u{4e16}\u{754c}", None, None),
            ev(None, "\u{1f600}", None, None),
        ];
        for k in 1..input.len() {
            assert_eq!(ok(&[&input[..k], &input[k..]]), want, "split at {k}");
        }
    }

    #[test]
    fn trailing_partial_event_is_discarded() {
        assert_eq!(
            ok(&[b"data: a\n\ndata: b\n"]),
            vec![ev(None, "a", None, None)]
        );
        assert_eq!(
            ok(&[b"data: a\n\ndata: b"]),
            vec![ev(None, "a", None, None)]
        );
        assert_eq!(ok(&[b"data: a\n"]), []);
    }

    #[test]
    fn stream_errors_pass_through_then_fuse() {
        let err = Error::new(Kind::Io, "boom");
        let mut events = Events::new(Chunks(VecDeque::from([
            Ok(Bytes::from_static(b"data: a\n\ndata: ")),
            Err(err),
            Ok(Bytes::from_static(b"never\n\n")),
        ])));
        let got = drain(&mut events);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], Err(err));
    }

    #[test]
    fn poll_budget_yields_without_losing_input() {
        // Miri interprets the scan, so it gets a sixteenth of the budget.
        let budget = if cfg!(miri) {
            POLL_BUDGET / 16
        } else {
            POLL_BUDGET
        };
        // Far more than the budget of event-less input, then one event.
        let mut input = b":x\n\n".repeat(budget / 2);
        input.extend_from_slice(b"data: late\n\n");
        let mut events = Events::new(chunks(&[&input]));
        events.budget = budget;
        let polls = std::cell::Cell::new(0);
        let got = block_on(poll_fn(|cx| {
            polls.set(polls.get() + 1);
            Pin::new(&mut events).poll_next(cx)
        }));
        assert_eq!(
            got.expect("event").expect("ok"),
            ev(None, "late", None, None)
        );
        assert!(
            polls.get() >= 2,
            "expected a cooperative yield, got {} polls",
            polls.get()
        );
    }

    /// An endless source of empty chunks; `PhantomPinned` makes it `!Unpin`.
    struct Empty(std::marker::PhantomPinned);

    impl Stream for Empty {
        type Item = Result<Bytes, Error>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(Some(Ok(Bytes::new())))
        }
    }

    #[test]
    fn an_always_ready_empty_source_cannot_monopolize_the_executor() {
        let mut events = pin!(Events::new(Empty(std::marker::PhantomPinned)));
        let mut cx = Context::from_waker(Waker::noop());
        // Pending after the budget (and a self-wake), never a spin.
        assert!(events.as_mut().poll_next(&mut cx).is_pending());
    }

    fn response(content_type: Option<&str>) -> Response {
        let mut headers = Headers::new();
        if let Some(value) = content_type {
            headers.insert("content-type", value).expect("header");
        }
        Response {
            status: Status::try_from(200).expect("status"),
            version: Version::Http1,
            url: Url::try_from("http://example.test/").expect("url"),
            headers,
            body: Body::from("data: hi\n\n"),
        }
    }

    #[test]
    fn events_checks_the_media_type() {
        for good in [
            "text/event-stream",
            "Text/Event-Stream; charset=utf-8",
            " text/event-stream ;x=y",
        ] {
            let mut decoder = events(response(Some(good))).expect(good);
            let got = block_on(poll_fn(|cx| Pin::new(&mut decoder).poll_next(cx)));
            assert_eq!(got.expect("event").expect("ok"), ev(None, "hi", None, None));
        }
        for bad in [
            Some("application/json"),
            Some("text/event-streams"),
            Some(""),
            None,
        ] {
            let err = events(response(bad)).expect_err("not an event stream");
            assert_eq!(err.kind, Kind::Protocol);
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// `line_end` without memchr's runtime CPU detection, which Kani cannot model (indexed,
    /// not an iterator: Kani carries pointer walks through slices at great cost).
    fn line_end_model(data: &[u8]) -> Option<usize> {
        let mut i = 0;
        while i < data.len() {
            if matches!(data[i], b'\r' | b'\n') {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Where each event of `parts` ends, as an offset into all of `bytes`, scanning chunk by
    /// chunk the way `take_block` does. An end that cuts a CRLF after its CR is moved past
    /// the LF (the scanner skips it in the next chunk), so it compares with the whole scan.
    fn ends(parts: &[&[u8]], bytes: &[u8]) -> ([usize; 3], usize) {
        let mut scan = Scan::new();
        let (mut found, mut n, mut base) = ([0; 3], 0, 0);
        let mut p = 0;
        while p < parts.len() {
            let mut rest = parts[p];
            while let Some(end) = scan.block_end(rest) {
                base += end;
                rest = &rest[end..];
                let split_crlf =
                    bytes[base - 1] == b'\r' && base < bytes.len() && bytes[base] == b'\n';
                found[n] = base + usize::from(split_crlf);
                n += 1;
            }
            base += rest.len();
            p += 1;
        }
        (found, n)
    }

    /// Three bytes, each a CR, an LF or any other (the scanner tells only those apart),
    /// cut at `at`: the events end at the same places as in one chunk.
    fn split_alike(at: usize) {
        let bytes: [u8; 3] = std::array::from_fn(|_| b"\r\n."[kani::any::<usize>() % 3]);
        let whole = ends(&[&bytes], &bytes);
        let split = ends(&[&bytes[..at], &bytes[at..]], &bytes);
        assert_eq!(whole.1, split.1);
        // Element by element: comparing the arrays is a memcmp loop over their bytes.
        for i in 0..whole.1 {
            assert_eq!(whole.0[i], split.0[i]);
        }
    }

    /// Cut after the first byte.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    #[kani::stub(crate::sse::line_end, line_end_model)]
    fn split_input_decodes_alike() {
        split_alike(1);
    }

    /// Cut after the second byte.
    #[kani::proof]
    #[kani::unwind(5)]
    #[kani::solver(cadical)]
    #[kani::stub(crate::sse::line_end, line_end_model)]
    fn split_input_decodes_alike_late() {
        split_alike(2);
    }
}
