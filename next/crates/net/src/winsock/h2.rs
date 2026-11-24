//! HTTP/2 over Winsock and SChannel (RFC 9113): one multiplexed connection per origin, driven
//! by its socket's completions.
//!
//! There is no driver task. [`Shared::drive`] runs the connection's [`Core`] on whichever
//! thread has something to say (a socket completion, a request adding a stream, a consumer
//! resuming or cancelling); calls that arrive meanwhile only ask for another pass. The core
//! is a state machine over frames ([`Machine`]) plus the socket's [`Wire`]; it owns every
//! stream's response side, so response bytes reach their [`BodySender`] with no lock held.
//! Request futures reach it through two small mailboxes: new streams and the liveness probe
//! ([`Mail`]), and each stream's upload queue ([`Feed`]).
//!
//! Flow control: a 1 MiB stream window and a 16 MiB connection window are advertised; a
//! stream's window is replenished only while its consumer keeps up, so backpressure reaches the
//! server. Send windows follow the peer's `SETTINGS_INITIAL_WINDOW_SIZE` and `WINDOW_UPDATE`s.
//! Server push is off. A `GOAWAY` or `REFUSED_STREAM` before a response makes the request
//! retryable on a fresh connection ([`Failed::retry`]).
//!
//! The connection is never probed while it is in use or fresh. A connection that has heard
//! nothing for [`DOUBT`] is probed with one `PING` before a request is trusted to it, and the
//! probe waits a few round trips ([`probe_wait`]). No timer runs otherwise.

use std::{
    collections::VecDeque,
    future::poll_fn,
    mem,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker, ready},
    time::{Duration, Instant},
};

use bytes::{Buf, Bytes, BytesMut};
use futures_core::Stream as _;

use super::{
    Signal,
    conn::Wire,
    hpack::{self, Block},
    inflate::{self, Inflater},
    lock, os_error,
    socket::Abort,
};
use rt::Qos;

use crate::{
    Body, Error, Kind, Method, Request, Response, Status, Url, Version,
    exchange::{self, BodySender, Event, Head, Pushed, Sender},
};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// Our per-stream receive window.
const STREAM_WINDOW: u32 = 1 << 20;
/// Our connection receive window.
const CONN_WINDOW: u32 = 16 << 20;
/// Our `SETTINGS_MAX_FRAME_SIZE` (the protocol default).
const MAX_FRAME: usize = 16_384;
const HEADER_TABLE: usize = 4096;
const MAX_HEADER_LIST: usize = 64 * 1024;
const MAX_WINDOW: i64 = (1 << 31) - 1;
/// The last client stream id (RFC 9113 §5.1.1: ids are 31 bits, odd).
const MAX_STREAM_ID: u32 = (1 << 31) - 1;
/// Request DATA is copied into the socket's buffer this far ahead of what it has sent.
const WRITE_WINDOW: usize = 64 * 1024;
/// Replies backed up beyond this stop the reading: a peer that floods PINGs and never reads
/// the answers is pushed back on, not buffered for.
const BACKLOG: usize = 256 * 1024;
/// A request body is queued for the writer this far ahead of the peer's windows.
const UPLOAD: usize = 64 * 1024;
/// Silence after which a request is not trusted to the connection before a `PING` answers.
const DOUBT: Duration = Duration::from_secs(30);
/// Probe budget before any round trip was measured.
const PROBE_UNKNOWN: Duration = Duration::from_secs(1);
/// Least probe budget: scheduling jitter on either end, not the path.
const PROBE_FLOOR: Duration = Duration::from_millis(250);
/// Most a probe waits.
const PROBE_CAP: Duration = Duration::from_secs(10);

/// How long a liveness `PING` may go unanswered: four round trips (`rtt`, the last
/// measurement), within [`PROBE_FLOOR`] and [`PROBE_CAP`]; [`PROBE_UNKNOWN`] before any.
fn probe_wait(rtt: Option<Duration>) -> Duration {
    rtt.map_or(PROBE_UNKNOWN, |r| {
        r.saturating_mul(4).clamp(PROBE_FLOOR, PROBE_CAP)
    })
}

// ------------------------------------------------------------------ frames

const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const RST_STREAM: u8 = 0x3;
const SETTINGS: u8 = 0x4;
const PUSH_PROMISE: u8 = 0x5;
const PING: u8 = 0x6;
const GOAWAY: u8 = 0x7;
const WINDOW_UPDATE: u8 = 0x8;
const CONTINUATION: u8 = 0x9;

const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY_FLAG: u8 = 0x20;

/// Error codes (RFC 9113 §7).
const NO_ERROR: u32 = 0x0;
const PROTOCOL_ERROR: u32 = 0x1;
const FLOW_CONTROL_ERROR: u32 = 0x3;
const FRAME_SIZE_ERROR: u32 = 0x6;
const REFUSED_STREAM: u32 = 0x7;
const CANCEL: u32 = 0x8;
const COMPRESSION_ERROR: u32 = 0x9;
const HTTP_1_1_REQUIRED: u32 = 0xd;

/// A frame header (RFC 9113 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameHead {
    len: usize,
    kind: u8,
    flags: u8,
    stream: u32,
}

/// Parses the 9-byte frame header (`None`: incomplete).
fn parse_frame_head(b: &[u8]) -> Option<FrameHead> {
    let h: &[u8; 9] = b.get(..9)?.try_into().ok()?;
    Some(FrameHead {
        len: (usize::from(h[0]) << 16) | (usize::from(h[1]) << 8) | usize::from(h[2]),
        kind: h[3],
        flags: h[4],
        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff,
    })
}

fn frame_head(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, stream: u32) {
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&stream.to_be_bytes());
}

fn frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    frame_head(out, payload.len(), kind, flags, stream);
    out.extend_from_slice(payload);
}

/// Strips padding (`PADDED` frames) and the priority block (`HEADERS`).
fn unpad(kind: u8, flags: u8, p: &[u8]) -> Result<std::ops::Range<usize>, u32> {
    let mut start = 0;
    let mut end = p.len();
    if flags & PADDED != 0 {
        let &pad = p.first().ok_or(PROTOCOL_ERROR)?;
        start = 1;
        end = end.checked_sub(usize::from(pad)).ok_or(PROTOCOL_ERROR)?;
    }
    if kind == HEADERS && flags & PRIORITY_FLAG != 0 {
        start += 5;
    }
    if start > end {
        return Err(PROTOCOL_ERROR);
    }
    Ok(start..end)
}

/// Peer settings we act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Peer {
    initial_window: i64,
    max_frame: usize,
    max_concurrent: usize,
}

impl Default for Peer {
    fn default() -> Self {
        Self {
            initial_window: 65_535,
            max_frame: MAX_FRAME,
            max_concurrent: 100,
        }
    }
}

/// Applies a SETTINGS payload; returns the initial-window delta, or the connection error code
/// for an invalid value or a ragged payload.
fn apply_settings(peer: &mut Peer, p: &[u8]) -> Result<i64, u32> {
    let (entries, rest) = p.as_chunks::<6>();
    if !rest.is_empty() {
        return Err(FRAME_SIZE_ERROR);
    }
    let mut delta = 0;
    for e in entries {
        let id = u16::from_be_bytes([e[0], e[1]]);
        let v = u32::from_be_bytes([e[2], e[3], e[4], e[5]]);
        match id {
            0x2 if v > 1 => return Err(PROTOCOL_ERROR), // ENABLE_PUSH
            0x3 => peer.max_concurrent = v as usize,
            0x4 => {
                if i64::from(v) > MAX_WINDOW {
                    return Err(FLOW_CONTROL_ERROR);
                }
                delta += i64::from(v) - peer.initial_window;
                peer.initial_window = i64::from(v);
            }
            0x5 => {
                if !(16_384..=16_777_215).contains(&v) {
                    return Err(PROTOCOL_ERROR);
                }
                peer.max_frame = v as usize;
            }
            _ => {}
        }
    }
    Ok(delta)
}

const fn h2_error(what: &'static str) -> Error {
    Error::new(Kind::Protocol, what)
}

fn conn_err(code: u32, what: &'static str) -> (u32, Error) {
    (code, h2_error(what))
}

// ------------------------------------------------------------ the shared half

/// What a request that could not complete says about trying again.
#[derive(Clone, Copy, Debug)]
pub(super) struct Failed {
    pub(super) error: Error,
    /// The request never reached the server's processing (never written, refused, above a
    /// `GOAWAY`'s last stream, or the server wants HTTP/1.1): it may go to a fresh connection.
    pub(super) retry: bool,
}

impl Failed {
    /// `error`, with a fresh connection allowed to take the request.
    const fn retry(error: Error) -> Self {
        Self { error, retry: true }
    }
}

impl From<Error> for Failed {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry: false,
        }
    }
}

/// Whether a request has a body to send after its HEADERS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sends {
    Headers,
    Body,
}

/// Whether the response can carry content: not to a `HEAD`, not with a 204 or 304 (RFC 9110
/// §6.4.1), whatever its headers say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Payload {
    Open,
    Never,
}

/// What the consumer and the request future tell the core about one stream.
#[derive(Default)]
struct Flags {
    cancel: AtomicBool,
    resume: AtomicBool,
    retry: AtomicBool,
}

/// The request body queued for the writer: the request future fills it, the core drains it.
#[derive(Default)]
struct Feed(Mutex<Queue>);

#[derive(Default)]
struct Queue {
    chunks: VecDeque<Bytes>,
    queued: usize,
    ended: bool,
    /// The stream is over (answered, reset): nothing more is wanted.
    closed: bool,
    /// The request future, blocked on a full queue.
    waker: Option<Waker>,
    /// The request future, waiting on its body source: told when the stream is over.
    watcher: Option<Waker>,
}

impl Feed {
    /// Queues `chunk`; `Pending` while a full window's worth waits for the writer.
    fn poll_push(&self, chunk: &mut Bytes, cx: &Context<'_>) -> Poll<()> {
        let mut q = lock(&self.0);
        if q.closed {
            chunk.clear();
        } else if q.queued >= UPLOAD {
            q.waker = Some(cx.waker().clone());
            return Poll::Pending;
        } else {
            q.queued += chunk.len();
            q.chunks.push_back(mem::take(chunk));
        }
        Poll::Ready(())
    }

    fn end(&self) {
        lock(&self.0).ended = true;
    }

    /// Whether the stream is over; if not, `cx` is woken when it is (also while the request
    /// future is parked only on its body source).
    fn poll_closed(&self, cx: &Context<'_>) -> bool {
        let mut q = lock(&self.0);
        if !q.closed {
            q.watcher = Some(cx.waker().clone());
        }
        q.closed
    }

    #[cfg(test)]
    fn is_closed(&self) -> bool {
        lock(&self.0).closed
    }
}

/// New streams and the liveness probe: the request side's mailbox to the core.
struct Mail {
    new: VecDeque<Stream>,
    ping: Ping,
    /// The connection takes no more streams.
    closed: bool,
    /// The last time a frame arrived.
    last_rx: Instant,
    /// The last measured round trip (SETTINGS or `PING` ACK).
    rtt: Option<Duration>,
    /// Requests waiting for the probe's answer.
    waiters: Vec<Waker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ping {
    Idle,
    Wanted,
    Sent(Instant),
}

enum PumpState {
    Idle(Box<(Core, Waker)>),
    Running { again: bool },
    Done,
}

struct Shared {
    pump: Mutex<PumpState>,
    mail: Mutex<Mail>,
    /// Accepting new streams.
    open: AtomicBool,
    /// A stream was reset with `HTTP_1_1_REQUIRED`.
    h1_required: AtomicBool,
    /// A consumer cancelled or resumed a stream since the last sweep.
    dirty: AtomicBool,
    /// Streams the core has in flight or waiting (published for the liveness probe).
    busy: AtomicUsize,
    abort: Abort,
    qos: Qos,
}

struct Poke(Weak<Shared>);

impl Wake for Poke {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(shared) = self.0.upgrade() {
            shared.drive();
        }
    }
}

impl Shared {
    fn new(core: Option<Core>, abort: Abort, qos: Qos) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            pump: Mutex::new(match core {
                Some(core) => PumpState::Idle(Box::new((
                    core,
                    Waker::from(Arc::new(Poke(Weak::clone(weak)))),
                ))),
                None => PumpState::Done,
            }),
            mail: Mutex::new(Mail {
                new: VecDeque::new(),
                ping: Ping::Idle,
                closed: false,
                last_rx: Instant::now(),
                rtt: None,
                waiters: Vec::new(),
            }),
            open: AtomicBool::new(true),
            h1_required: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            busy: AtomicUsize::new(0),
            abort,
            qos,
        })
    }

    /// Runs the core until it has nothing more to do; a call that finds it running leaves a
    /// request for one more pass, so no wake is lost.
    fn drive(&self) {
        let mut owned = {
            let mut state = lock(&self.pump);
            match &mut *state {
                PumpState::Running { again } => {
                    *again = true;
                    return;
                }
                PumpState::Done => return,
                PumpState::Idle(_) => {}
            }
            let PumpState::Idle(owned) =
                mem::replace(&mut *state, PumpState::Running { again: false })
            else {
                return;
            };
            owned
        };
        loop {
            let (core, waker) = &mut *owned;
            let step = core.poll(self, &mut Context::from_waker(waker));
            let mut state = lock(&self.pump);
            match step {
                Poll::Ready(()) => {
                    *state = PumpState::Done;
                    return;
                }
                Poll::Pending if matches!(*state, PumpState::Running { again: true }) => {
                    *state = PumpState::Running { again: false };
                }
                Poll::Pending => {
                    *state = PumpState::Idle(owned);
                    return;
                }
            }
        }
    }

    /// No more streams: the connection is closing or gone. Whatever was posted and not yet
    /// taken is handed back.
    fn retire(&self) -> Vec<Stream> {
        self.open.store(false, Ordering::Release);
        let mut mail = lock(&self.mail);
        mail.closed = true;
        mail.new.drain(..).collect()
    }
}

// ----------------------------------------------------------------- the core

/// The socket and the frame state machine: everything [`Shared::drive`] runs.
struct Core {
    wire: Wire,
    machine: Machine,
    /// The wire holds bytes (the server's first frames, behind the handshake) no read has
    /// reported: they are parsed before the socket is asked for more.
    buffered: bool,
}

impl Core {
    fn poll(&mut self, shared: &Shared, cx: &mut Context<'_>) -> Poll<()> {
        let end = self.run(shared, cx);
        for waker in self.machine.wakes.drain(..) {
            waker.wake();
        }
        let Poll::Ready(error) = end else {
            return Poll::Pending;
        };
        self.machine.fail_all(shared, error);
        for waker in self.machine.wakes.drain(..) {
            waker.wake();
        }
        Poll::Ready(())
    }

    /// Writes, reads and dispatches until the socket has nothing for us; `Ready` ends the
    /// connection (with the error every open stream gets).
    fn run(&mut self, shared: &Shared, cx: &mut Context<'_>) -> Poll<Error> {
        loop {
            let mut out = Vec::new();
            let budget = WRITE_WINDOW.saturating_sub(self.wire.backlog());
            let step = self.machine.write(shared, &mut out, budget);
            if !out.is_empty()
                && let Err(error) = self.wire.queue(out.into())
            {
                return Poll::Ready(error);
            }
            match self.wire.poll_flush(cx) {
                Poll::Ready(Err(error)) => return Poll::Ready(error),
                Poll::Ready(Ok(())) if step == Step::More => continue,
                _ if step == Step::Closed => {
                    return Poll::Ready(h2_error("http/2 connection closed"));
                }
                _ => {}
            }
            // Replies backed up behind a peer that does not read them: stop reading, so TCP
            // pushes back on it. The flush's completion wakes us.
            if self.wire.backlog() > BACKLOG {
                return Poll::Pending;
            }
            let read = if mem::take(&mut self.buffered) {
                Poll::Ready(Ok(true))
            } else {
                self.wire.poll_read(cx)
            };
            match read {
                Poll::Ready(Ok(true)) => {
                    if let Err((code, error)) = self.machine.read(shared, &mut self.wire.input) {
                        let mut out = Vec::new();
                        self.machine.goaway(&mut out, code);
                        let _ = self.wire.queue(out.into());
                        let _ = self.wire.poll_flush(cx);
                        return Poll::Ready(error);
                    }
                }
                Poll::Ready(Ok(false)) => {
                    return Poll::Ready(h2_error("http/2 connection closed by the server"));
                }
                Poll::Ready(Err(error)) => return Poll::Ready(error),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Everything writable was written.
    Idle,
    /// Request DATA is held back by the write budget: write again once the socket drained.
    More,
    /// Our `GOAWAY` is queued and no stream is left: the connection is over.
    Closed,
}

/// Where a stream's response goes.
enum Tx {
    /// The head is owed.
    Head(Sender),
    Body(BodySender),
    /// Over: finished, failed or handed back.
    Gone,
}

struct Stream {
    /// The request's header block, until its HEADERS are written.
    block: Option<Bytes>,
    /// Whether its HEADERS end the stream.
    sends: Sends,
    feed: Arc<Feed>,
    flags: Arc<Flags>,
    tx: Tx,
    url: Url,
    /// What we may still send on it (set when its HEADERS are written).
    window: i64,
    /// Our side is complete (`END_STREAM` written).
    sent: bool,
    /// Received but not yet re-granted to the peer.
    unacked: u32,
    /// The peer ended its side.
    remote_done: bool,
    /// The consumer is behind: no window is granted, and decoding waits.
    paused: bool,
    inflate: Option<Inflater>,
    compressed: BytesMut,
    method: Method,
    payload: Payload,
}

impl Stream {
    /// A stream for `method` request to `url` with header `block`. The consumer's half is the
    /// returned [`exchange::Pending`].
    fn new(
        shared: &Arc<Shared>,
        method: Method,
        url: &Url,
        block: Vec<u8>,
        sends: Sends,
    ) -> (Self, exchange::Pending) {
        let flags = Arc::new(Flags::default());
        let control = {
            let (shared, flags) = (Arc::clone(shared), Arc::clone(&flags));
            move |event| {
                flags.flag(event).store(true, Ordering::Release);
                shared.dirty.store(true, Ordering::Release);
                shared.drive();
            }
        };
        let (sender, pending) = exchange::channel(method, control);
        let stream = Self {
            block: Some(block.into()),
            sends,
            feed: Arc::default(),
            flags,
            tx: Tx::Head(sender),
            url: url.clone(),
            window: 0,
            sent: false,
            unacked: 0,
            remote_done: false,
            paused: false,
            inflate: None,
            compressed: BytesMut::new(),
            method,
            payload: Payload::Open,
        };
        (stream, pending)
    }

    /// The response ends here: `failed` to whoever waits.
    fn fail(self, failed: Failed) {
        match self.tx {
            Tx::Head(sender) => {
                self.flags.retry.store(failed.retry, Ordering::Release);
                sender.fail(failed.error);
            }
            Tx::Body(body) => body.fail(failed.error),
            Tx::Gone => {}
        }
    }

    /// Decoded input waits for the consumer, so the end of the stream does too.
    fn held(&self) -> bool {
        self.inflate.is_some() && self.paused
    }

    fn feed(&mut self, data: Bytes) -> Result<(), Error> {
        if self.inflate.is_none() {
            if let Tx::Body(tx) = &self.tx
                && tx.push_quiet(data) == Pushed::Full
                && tx.stopped()
            {
                self.paused = true;
            }
            return Ok(());
        }
        self.compressed.extend_from_slice(&data);
        self.decode()
    }

    /// Decodes what the consumer has room for; a full consumer pauses the stream.
    fn decode(&mut self) -> Result<(), Error> {
        let (Some(inflate), Tx::Body(tx)) = (&mut self.inflate, &self.tx) else {
            return Ok(());
        };
        loop {
            let room = tx.room();
            if room == 0 {
                if tx.stopped() {
                    self.paused = true;
                    return Ok(());
                }
                continue;
            }
            let mut out = BytesMut::new();
            let (used, _) = inflate.step(&self.compressed, room, &mut out)?;
            self.compressed.advance(used);
            let produced = !out.is_empty();
            if produced && tx.push_quiet(out.freeze()) == Pushed::Cancelled {
                self.compressed.clear();
                return Ok(());
            }
            if used == 0 && !produced {
                return Ok(());
            }
        }
    }
}

/// A header block being assembled across CONTINUATION frames.
struct Partial {
    stream: u32,
    end_stream: bool,
    block: Vec<u8>,
}

/// The frame state machine of one connection.
struct Machine {
    hpack: hpack::Decoder,
    /// The server's connection preface (a SETTINGS frame) arrived.
    preface: bool,
    partial: Option<Partial>,
    /// Streams whose HEADERS are written, by id (ids only grow, so this stays sorted).
    streams: Vec<(u32, Stream)>,
    /// Streams waiting for their HEADERS (a free concurrency slot), in order.
    queued: VecDeque<Stream>,
    next_id: u32,
    /// The highest stream id whose HEADERS were written: the peer may send nothing on a
    /// stream above it (RFC 9113 §5.1, idle streams).
    written: u32,
    peer: Peer,
    send_window: i64,
    conn_unacked: u32,
    /// Control frames waiting to be written.
    ctrl: Vec<u8>,
    /// The payload of our last `PING`, so only its own ACK clears the probe.
    pings: u64,
    /// Our first SETTINGS (queued with the preface), until its ACK.
    settings_sent: Option<Instant>,
    /// Streams given DATA by this batch of frames: their consumers are woken once, after it.
    fed: Vec<u32>,
    /// Wakers to run after the machine's work, outside every lock.
    wakes: Vec<Waker>,
    /// No more streams are opened; the connection ends when the open ones do.
    closing: bool,
}

impl Machine {
    fn new() -> Self {
        let mut ctrl = Vec::with_capacity(64);
        ctrl.extend_from_slice(PREFACE);
        let settings: [(u16, u32); 4] = [
            (0x1, HEADER_TABLE as u32),
            (0x2, 0),
            (0x4, STREAM_WINDOW),
            (0x6, MAX_HEADER_LIST as u32),
        ];
        frame_head(&mut ctrl, settings.len() * 6, SETTINGS, 0, 0);
        for (id, v) in settings {
            ctrl.extend_from_slice(&id.to_be_bytes());
            ctrl.extend_from_slice(&v.to_be_bytes());
        }
        frame(
            &mut ctrl,
            WINDOW_UPDATE,
            0,
            0,
            &(CONN_WINDOW - 65_535).to_be_bytes(),
        );
        Self {
            hpack: hpack::Decoder::new(HEADER_TABLE),
            preface: false,
            partial: None,
            streams: Vec::new(),
            queued: VecDeque::new(),
            next_id: 1,
            written: 0,
            peer: Peer::default(),
            send_window: 65_535,
            conn_unacked: 0,
            ctrl,
            pings: 0,
            settings_sent: Some(Instant::now()),
            fed: Vec::new(),
            wakes: Vec::new(),
            closing: false,
        }
    }

    fn stream(&mut self, id: u32) -> Option<&mut Stream> {
        let i = self.streams.binary_search_by_key(&id, |e| e.0).ok()?;
        Some(&mut self.streams[i].1)
    }

    fn reset(&mut self, id: u32, code: u32) {
        frame(&mut self.ctrl, RST_STREAM, 0, id, &code.to_be_bytes());
    }

    fn goaway(&mut self, out: &mut Vec<u8>, code: u32) {
        // Last stream id 0: a client accepts no server-initiated streams.
        let mut payload = [0; 8];
        payload[4..].copy_from_slice(&code.to_be_bytes());
        out.append(&mut self.ctrl);
        frame(out, GOAWAY, 0, 0, &payload);
    }

    /// Removes stream `id` (`rst`: the code to tell the peer, when it is not already over for
    /// it) and tells its request future nothing more is wanted.
    fn remove(&mut self, id: u32, rst: Option<u32>) -> Option<Stream> {
        let i = self.streams.binary_search_by_key(&id, |e| e.0).ok()?;
        let (_, st) = self.streams.remove(i);
        if let Some(code) = rst {
            self.reset(id, code);
        }
        self.close_feed(&st);
        Some(st)
    }

    fn close_feed(&mut self, st: &Stream) {
        let mut q = lock(&st.feed.0);
        q.closed = true;
        q.chunks.clear();
        q.queued = 0;
        self.wakes.extend(q.waker.take());
        self.wakes.extend(q.watcher.take());
    }

    /// Ends stream `id` with `failed`; `rst` resets it for the peer.
    fn fail(&mut self, id: u32, failed: Failed, rst: Option<u32>) {
        if let Some(st) = self.remove(id, rst) {
            st.fail(failed);
        }
    }

    /// A malformed response (RFC 9113 §8.1.1): reset the stream and fail it.
    fn malformed(&mut self, id: u32, what: &'static str) {
        self.fail(id, h2_error(what).into(), Some(PROTOCOL_ERROR));
    }

    /// The peer's side of `id` ended cleanly: finish the body (unless decoded input still
    /// waits for the consumer: `resume` ends it) and retire the stream.
    fn end_of_stream(&mut self, id: u32) {
        let Some(st) = self.stream(id) else { return };
        st.remote_done = true;
        if !st.held() {
            self.complete(id);
        }
    }

    fn complete(&mut self, id: u32) {
        // A response that completes before the request body went out cancels the rest of it.
        let rst = self.stream(id).and_then(|st| (!st.sent).then_some(CANCEL));
        let Some(st) = self.remove(id, rst) else {
            return;
        };
        match st.tx {
            Tx::Body(body) => match st.inflate.as_ref().map(|i| i.finish(st.compressed.len())) {
                Some(Err(error)) => body.fail(error),
                _ => body.end(),
            },
            Tx::Head(_) | Tx::Gone => {}
        }
    }

    /// Everything the connection ends with: every stream gets `error`, only the ones whose
    /// request was never written retryable.
    fn fail_all(&mut self, shared: &Shared, error: Error) {
        let handed_back = shared.retire();
        self.queued.extend(handed_back);
        let mut mail = lock(&shared.mail);
        self.wakes.append(&mut mail.waiters);
        drop(mail);
        for st in mem::take(&mut self.queued) {
            st.fail(Failed::retry(error));
        }
        for (_, st) in mem::take(&mut self.streams) {
            self.close_feed(&st);
            st.fail(error.into());
        }
    }

    /// What the consumers and request futures asked for since the last pass: cancels and
    /// resumes.
    fn sweep(&mut self) {
        self.queued
            .retain(|st| !st.flags.cancel.load(Ordering::Acquire));
        let ids: Vec<u32> = (self.streams.iter())
            .filter(|(_, st)| st.flags.cancel.load(Ordering::Acquire))
            .map(|e| e.0)
            .collect();
        for id in ids {
            // The consumer is gone: nothing is owed to it, the peer is told to stop.
            self.remove(id, Some(CANCEL));
        }
        let ids: Vec<u32> = (self.streams.iter())
            .filter(|(_, st)| st.flags.resume.swap(false, Ordering::AcqRel))
            .map(|e| e.0)
            .collect();
        for id in ids {
            let Some(st) = self.stream(id) else { continue };
            st.paused = false;
            let decoded = st.decode();
            // What the resumed decode queued is announced: the consumer may already have
            // drained its queue and parked.
            if let Tx::Body(body) = &st.tx {
                body.wake();
            }
            match decoded {
                Ok(()) if st.remote_done && !st.held() => self.complete(id),
                Ok(()) => {}
                Err(error) => self.fail(id, error.into(), Some(CANCEL)),
            }
        }
    }

    /// Writes the HEADERS of the queued streams the peer's concurrency limit has room for.
    fn open_streams(&mut self, out: &mut Vec<u8>) {
        let max = self.peer.max_frame;
        while !self.closing && self.streams.len() < self.peer.max_concurrent {
            let Some(mut st) = self.queued.pop_front() else {
                break;
            };
            let id = self.next_id;
            if id > MAX_STREAM_ID {
                // Ids exhausted: no new streams here; the rest go to a fresh connection.
                self.queued.push_front(st);
                self.closing = true;
                break;
            }
            self.next_id += 2;
            self.written = id;
            let mut block = st.block.take().unwrap_or_default();
            let mut flags = if st.sends == Sends::Headers {
                END_STREAM
            } else {
                0
            };
            st.sent = st.sends == Sends::Headers;
            st.window = self.peer.initial_window;
            let mut kind = HEADERS;
            loop {
                let piece = block.split_to(block.len().min(max));
                if block.is_empty() {
                    flags |= END_HEADERS;
                }
                frame(out, kind, flags, id, &piece);
                if block.is_empty() {
                    break;
                }
                (kind, flags) = (CONTINUATION, 0);
            }
            self.streams.push((id, st));
        }
    }

    /// Queues everything writable into `out`: control frames, new streams' HEADERS, request
    /// DATA within the send windows and `budget`, window updates.
    fn write(&mut self, shared: &Shared, out: &mut Vec<u8>, mut budget: usize) -> Step {
        {
            let mut mail = lock(&shared.mail);
            self.queued.extend(mail.new.drain(..));
            // Retired from outside (a failed probe): the open streams finish, no new ones.
            self.closing |= mail.closed;
            if mail.ping == Ping::Wanted {
                self.pings += 1;
                frame(&mut self.ctrl, PING, 0, 0, &self.pings.to_be_bytes());
                mail.ping = Ping::Sent(Instant::now());
            }
        }
        // After the adoption: a stream posted and cancelled meanwhile is dropped before its
        // HEADERS are written.
        if shared.dirty.swap(false, Ordering::AcqRel) {
            self.sweep();
        }
        out.append(&mut self.ctrl);
        let max = self.peer.max_frame;
        self.open_streams(out);
        if self.closing {
            for st in mem::take(&mut self.queued) {
                st.fail(Failed::retry(h2_error("http/2 connection is closing")));
            }
        }
        let mut held = false;
        for (id, st) in &mut self.streams {
            if !st.sent {
                let mut q = lock(&st.feed.0);
                while let Some(front) = q.chunks.front_mut() {
                    let room = st.window.min(self.send_window).min(max as i64);
                    if budget == 0 || room <= 0 {
                        held |= budget == 0;
                        break;
                    }
                    let n = (room as usize).min(front.len()).min(budget);
                    let chunk = front.split_to(n);
                    if front.is_empty() {
                        q.chunks.pop_front();
                    }
                    (budget, q.queued) = (budget - n, q.queued - n);
                    st.window -= n as i64;
                    self.send_window -= n as i64;
                    st.sent = q.ended && q.chunks.is_empty();
                    frame(out, DATA, if st.sent { END_STREAM } else { 0 }, *id, &chunk);
                }
                if q.ended && q.chunks.is_empty() && !st.sent {
                    st.sent = true;
                    frame(out, DATA, END_STREAM, *id, &[]);
                }
                if q.queued < UPLOAD {
                    self.wakes.extend(q.waker.take());
                }
            }
            // Re-grant receive window while the consumer keeps up (not while input is only
            // buffered for a paused one: the window bounds what is held).
            if !st.paused && !st.remote_done && st.unacked >= STREAM_WINDOW / 4 {
                frame(out, WINDOW_UPDATE, 0, *id, &st.unacked.to_be_bytes());
                st.unacked = 0;
            }
        }
        if self.conn_unacked >= CONN_WINDOW / 4 {
            frame(out, WINDOW_UPDATE, 0, 0, &self.conn_unacked.to_be_bytes());
            self.conn_unacked = 0;
        }
        shared
            .busy
            .store(self.streams.len() + self.queued.len(), Ordering::Release);
        if held {
            Step::More
        } else if self.closing && self.streams.is_empty() && self.queued.is_empty() {
            self.goaway(out, NO_ERROR);
            Step::Closed
        } else {
            Step::Idle
        }
    }

    /// Processes every complete frame in `input`, then wakes the consumers that got DATA.
    fn read(&mut self, shared: &Shared, input: &mut BytesMut) -> Result<(), (u32, Error)> {
        let now = Instant::now();
        let end = loop {
            let Some(fh) = parse_frame_head(input) else {
                break Ok(());
            };
            if fh.len > MAX_FRAME {
                break Err(conn_err(FRAME_SIZE_ERROR, "http/2 frame too large"));
            }
            if input.len() < 9 + fh.len {
                input.reserve(9 + fh.len - input.len());
                break Ok(());
            }
            input.advance(9);
            let payload = input.split_to(fh.len).freeze();
            if let Err(error) = self.frame(shared, fh, &payload, now) {
                break Err(error);
            }
        };
        for id in mem::take(&mut self.fed) {
            if let Some(Stream {
                tx: Tx::Body(body), ..
            }) = self.stream(id)
            {
                body.wake();
            }
        }
        lock(&shared.mail).last_rx = now;
        end
    }
}

impl Machine {
    #[expect(clippy::too_many_lines, reason = "one match over the frame types")]
    fn frame(
        &mut self,
        shared: &Shared,
        fh: FrameHead,
        p: &Bytes,
        now: Instant,
    ) -> Result<(), (u32, Error)> {
        if let Some(part) = &mut self.partial {
            if fh.kind != CONTINUATION || fh.stream != part.stream {
                return Err(conn_err(PROTOCOL_ERROR, "http/2 expected CONTINUATION"));
            }
            part.block.extend_from_slice(p);
            if part.block.len() > MAX_HEADER_LIST * 2 {
                return Err(conn_err(PROTOCOL_ERROR, "http/2 header block too large"));
            }
            if fh.flags & END_HEADERS != 0
                && let Some(part) = self.partial.take()
            {
                let flags = if part.end_stream { END_STREAM } else { 0 };
                return self.headers(part.stream, flags, &part.block);
            }
            return Ok(());
        }
        // RFC 9113 §3.4: the server's preface is a SETTINGS frame.
        if !mem::replace(&mut self.preface, true) && (fh.kind != SETTINGS || fh.flags & ACK != 0) {
            return Err(conn_err(
                PROTOCOL_ERROR,
                "http/2 server preface is not SETTINGS",
            ));
        }
        // A stream we never opened (above the last HEADERS written, or server-initiated with
        // push off) is idle: nothing but PRIORITY may arrive on it (RFC 9113 §5.1).
        if fh.stream != 0
            && matches!(fh.kind, DATA | HEADERS | RST_STREAM | WINDOW_UPDATE)
            && (fh.stream.is_multiple_of(2) || fh.stream > self.written)
        {
            return Err(conn_err(
                PROTOCOL_ERROR,
                "http/2 frame on a stream that was never opened",
            ));
        }
        match fh.kind {
            DATA => self.data(fh, p)?,
            HEADERS => {
                if fh.stream == 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "http/2 HEADERS on stream 0"));
                }
                let range =
                    unpad(HEADERS, fh.flags, p).map_err(|c| conn_err(c, "http/2 bad padding"))?;
                if fh.flags & END_HEADERS == 0 {
                    self.partial = Some(Partial {
                        stream: fh.stream,
                        end_stream: fh.flags & END_STREAM != 0,
                        block: p[range].to_vec(),
                    });
                    return Ok(());
                }
                return self.headers(fh.stream, fh.flags, &p[range]);
            }
            RST_STREAM => {
                if fh.stream == 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "http/2 RST_STREAM on stream 0"));
                }
                let &[b0, b1, b2, b3] = &p[..] else {
                    return Err(conn_err(FRAME_SIZE_ERROR, "http/2 RST_STREAM size"));
                };
                let code = u32::from_be_bytes([b0, b1, b2, b3]);
                // NO_ERROR after a complete response is just the server's cleanup.
                let complete = self.stream(fh.stream).is_none_or(|st| st.remote_done);
                if !(complete && code == NO_ERROR) {
                    let retry = matches!(code, REFUSED_STREAM | HTTP_1_1_REQUIRED);
                    if code == HTTP_1_1_REQUIRED {
                        shared.h1_required.store(true, Ordering::Release);
                    }
                    let error = h2_error("http/2 stream reset by the server");
                    self.fail(fh.stream, Failed { error, retry }, None);
                }
            }
            SETTINGS => {
                if fh.stream != 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "http/2 SETTINGS on a stream"));
                }
                if fh.flags & ACK != 0 {
                    if !p.is_empty() {
                        return Err(conn_err(
                            FRAME_SIZE_ERROR,
                            "http/2 SETTINGS ACK with a payload",
                        ));
                    }
                    if let Some(sent) = self.settings_sent.take() {
                        lock(&shared.mail).rtt = Some(now.saturating_duration_since(sent));
                    }
                } else {
                    let delta = apply_settings(&mut self.peer, p)
                        .map_err(|c| conn_err(c, "http/2 bad SETTINGS"))?;
                    for (_, st) in &mut self.streams {
                        st.window += delta;
                        if st.window > MAX_WINDOW {
                            return Err(conn_err(FLOW_CONTROL_ERROR, "http/2 window overflow"));
                        }
                    }
                    frame_head(&mut self.ctrl, 0, SETTINGS, ACK, 0);
                }
            }
            PUSH_PROMISE => {
                return Err(conn_err(
                    PROTOCOL_ERROR,
                    "http/2 PUSH_PROMISE with push disabled",
                ));
            }
            PING => {
                let Ok(payload) = <[u8; 8]>::try_from(&p[..]) else {
                    return Err(conn_err(FRAME_SIZE_ERROR, "http/2 PING size"));
                };
                if fh.stream != 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "http/2 PING on a stream"));
                }
                if fh.flags & ACK == 0 {
                    frame(&mut self.ctrl, PING, ACK, 0, &payload);
                } else if payload == self.pings.to_be_bytes() {
                    let mut mail = lock(&shared.mail);
                    if let Ping::Sent(at) = mail.ping {
                        // Alive: release the requests held for it.
                        mail.rtt = Some(now.saturating_duration_since(at));
                        mail.ping = Ping::Idle;
                        self.wakes.append(&mut mail.waiters);
                    }
                }
            }
            GOAWAY => {
                if p.len() < 8 {
                    return Err(conn_err(FRAME_SIZE_ERROR, "http/2 GOAWAY size"));
                }
                if fh.stream != 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "http/2 GOAWAY on a stream"));
                }
                let last = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff;
                self.closing = true;
                let error = h2_error("http/2 GOAWAY before the request was processed");
                // The socket goes once the streams the peer may still answer finish. Above
                // `last`, and never written: not processed, so a fresh connection may take them.
                let handed_back = shared.retire();
                for st in handed_back.into_iter().chain(mem::take(&mut self.queued)) {
                    st.fail(Failed::retry(error));
                }
                let above: Vec<u32> = (self.streams.iter())
                    .filter(|e| e.0 > last)
                    .map(|e| e.0)
                    .collect();
                for id in above {
                    self.fail(id, Failed::retry(error), None);
                }
            }
            WINDOW_UPDATE => {
                let &[b0, b1, b2, b3] = &p[..] else {
                    return Err(conn_err(FRAME_SIZE_ERROR, "http/2 WINDOW_UPDATE size"));
                };
                let inc = i64::from(u32::from_be_bytes([b0, b1, b2, b3]) & 0x7fff_ffff);
                if fh.stream == 0 {
                    if inc == 0 {
                        return Err(conn_err(PROTOCOL_ERROR, "http/2 zero WINDOW_UPDATE"));
                    }
                    self.send_window += inc;
                    if self.send_window > MAX_WINDOW {
                        return Err(conn_err(FLOW_CONTROL_ERROR, "http/2 window overflow"));
                    }
                } else if let Some(st) = self.stream(fh.stream) {
                    st.window += inc;
                    if inc == 0 || st.window > MAX_WINDOW {
                        let code = if inc == 0 {
                            PROTOCOL_ERROR
                        } else {
                            FLOW_CONTROL_ERROR
                        };
                        let error = h2_error("http/2 bad WINDOW_UPDATE");
                        self.fail(fh.stream, error.into(), Some(code));
                    }
                }
            }
            CONTINUATION => {
                return Err(conn_err(
                    PROTOCOL_ERROR,
                    "http/2 CONTINUATION without HEADERS",
                ));
            }
            _ => {} // unknown frame types are ignored (RFC 9113 §4.1)
        }
        Ok(())
    }

    fn data(&mut self, fh: FrameHead, p: &Bytes) -> Result<(), (u32, Error)> {
        if fh.stream == 0 {
            return Err(conn_err(PROTOCOL_ERROR, "http/2 DATA on stream 0"));
        }
        self.conn_unacked += fh.len as u32;
        if self.conn_unacked > CONN_WINDOW {
            return Err(conn_err(
                FLOW_CONTROL_ERROR,
                "http/2 connection window exceeded",
            ));
        }
        let range = unpad(DATA, fh.flags, p).map_err(|c| conn_err(c, "http/2 bad padding"))?;
        let id = fh.stream;
        let Some(st) = self.stream(id).filter(|st| !st.remote_done) else {
            return Ok(()); // closed or reset: the window was accounted above
        };
        st.unacked += fh.len as u32;
        if st.unacked > STREAM_WINDOW {
            let error = h2_error("http/2 stream window exceeded");
            self.fail(id, error.into(), Some(FLOW_CONTROL_ERROR));
            return Ok(());
        }
        if !matches!(st.tx, Tx::Body(_)) {
            self.malformed(id, "http/2 response DATA before its head");
            return Ok(());
        }
        let data = p.slice(range);
        if !data.is_empty() && st.payload == Payload::Never {
            self.malformed(id, "http/2 DATA on a response that has no content");
            return Ok(());
        }
        if !data.is_empty() {
            match st.feed(data) {
                // A corrupt compressed body: the rest would only be decoded to be dropped.
                Err(error) => {
                    self.fail(id, error.into(), Some(CANCEL));
                    return Ok(());
                }
                Ok(()) if self.fed.last() != Some(&id) => self.fed.push(id),
                Ok(()) => {}
            }
        }
        if fh.flags & END_STREAM != 0 {
            self.end_of_stream(id);
        }
        Ok(())
    }

    fn headers(&mut self, id: u32, flags: u8, block: &[u8]) -> Result<(), (u32, Error)> {
        let end_stream = flags & END_STREAM != 0;
        // Decoded even for unknown streams: the table must stay in sync.
        let decoded =
            (self.hpack.decode(block, MAX_HEADER_LIST)).map_err(|e| (COMPRESSION_ERROR, e))?;
        let Some(st) = self.stream(id) else {
            return Ok(());
        };
        let Ok(Block { status, headers }) = decoded else {
            self.malformed(id, "http/2 malformed response head");
            return Ok(());
        };
        if let Tx::Head(_) = st.tx {
            match status {
                // Interim (100 / 103): wait for the final head. HTTP/2 has no 101.
                Some(100 | 102..=199) if !end_stream => return Ok(()),
                Some(code @ 200..) => {
                    let Ok(status) = Status::try_from(code) else {
                        self.malformed(id, "http/2 bad :status");
                        return Ok(());
                    };
                    let Tx::Head(sender) = mem::replace(&mut st.tx, Tx::Gone) else {
                        return Ok(());
                    };
                    st.payload = if st.method == Method::Head || matches!(code, 204 | 304) {
                        Payload::Never
                    } else {
                        Payload::Open
                    };
                    let coding = (!end_stream && st.payload == Payload::Open)
                        .then(|| inflate::coding(&headers))
                        .flatten();
                    let mut head = Head {
                        status,
                        version: Version::Http2,
                        url: st.url.clone(),
                        headers,
                    };
                    st.inflate = coding.map(Inflater::new);
                    if coding.is_some() {
                        head = head.decoded();
                    }
                    st.tx = Tx::Body(sender.head(head));
                }
                _ => {
                    self.malformed(id, "http/2 response without a final :status");
                    return Ok(());
                }
            }
        } else if !end_stream {
            return Err(conn_err(
                PROTOCOL_ERROR,
                "http/2 trailers without END_STREAM",
            ));
        } else if status.is_some() {
            // RFC 9113 §8.1: trailers carry no pseudo-header fields.
            self.malformed(id, "http/2 pseudo-header in trailers");
            return Ok(());
        }
        if end_stream {
            self.end_of_stream(id);
        }
        Ok(())
    }
}

// ------------------------------------------------------------- the request side

/// A handle on one multiplexed HTTP/2 connection, shared by every request to its origin.
#[derive(Clone)]
pub(super) struct Conn(Arc<Shared>);

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn")
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

impl Conn {
    /// A connection with no socket, for pool tests.
    #[cfg(test)]
    pub(super) fn detached() -> Self {
        Self(Shared::new(None, Abort::default(), Qos::default()))
    }

    /// Takes over `wire` (ALPN `h2`) and starts talking.
    pub(super) fn start(wire: Wire, qos: Qos) -> Self {
        let abort = wire.abort_handle();
        let core = Core {
            buffered: !wire.input.is_empty(),
            wire,
            machine: Machine::new(),
        };
        let shared = Shared::new(Some(core), abort, qos);
        shared.drive();
        Self(shared)
    }

    /// The same connection (a handle clones the connection, not a copy of it).
    pub(super) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Takes new streams (the connection is alive and not going away).
    pub(super) fn is_open(&self) -> bool {
        self.0.open.load(Ordering::Acquire)
    }

    /// The server reset a stream with `HTTP_1_1_REQUIRED` (RFC 9113 §8.1.1): this origin wants
    /// HTTP/1.1.
    pub(super) fn requires_h1(&self) -> bool {
        self.0.h1_required.load(Ordering::Acquire)
    }

    /// Sends `req` and awaits its response head. The body is read and sent as the peer's
    /// windows allow; the response head is held back until it is all sent (or the server ended
    /// the stream), as on HTTP/1.1.
    ///
    /// # Errors
    /// [`Failed`], with whether a fresh connection may take the request.
    pub(super) async fn request(&self, req: &mut Request) -> Result<Response, Failed> {
        self.alive().await?;
        let len = req.body.len();
        let mut upload = if len == Some(0) && req.body.is_replayable() {
            Upload::Done
        } else {
            Upload::Body(&mut req.body)
        };
        let mut block = Vec::with_capacity(128);
        let authority = req
            .headers
            .get("host")
            .map_or_else(|| authority(&req.url), str::to_owned);
        hpack::encode_request(
            &mut block,
            req.method,
            ["https", &authority, req.url.path_and_query()],
            &req.headers,
            len,
        );
        let (stream, mut pending) = Stream::new(
            &self.0,
            req.method,
            &req.url,
            block,
            if matches!(upload, Upload::Done) {
                Sends::Headers
            } else {
                Sends::Body
            },
        );
        let (flags, feed) = (Arc::clone(&stream.flags), Arc::clone(&stream.feed));
        {
            let mut mail = lock(&self.0.mail);
            if mail.closed {
                return Err(closing());
            }
            mail.new.push_back(stream);
        }
        self.0.drive();
        let (mut head, mut waiting) = (None, true);
        let (mut chunk, mut left) = (Bytes::new(), len);
        poll_fn(|cx| {
            loop {
                if waiting && let Poll::Ready(result) = Pin::new(&mut pending).poll(cx) {
                    waiting = false;
                    match result {
                        Ok(response) => head = Some(response),
                        Err(error) => {
                            let retry = flags.retry.load(Ordering::Acquire);
                            return Poll::Ready(Err(Failed { error, retry }));
                        }
                    }
                }
                if matches!(upload, Upload::Body(_)) && feed.poll_closed(cx) {
                    upload = Upload::Done;
                }
                if !chunk.is_empty() {
                    ready!(feed.poll_push(&mut chunk, cx));
                    self.0.drive();
                    continue;
                }
                match &mut upload {
                    Upload::Body(body) => match ready!(Pin::new(&mut **body).poll_next(cx)) {
                        Some(data) => {
                            chunk = data?;
                            if let Some(left) = &mut left {
                                *left = left
                                    .checked_sub(chunk.len() as u64)
                                    .ok_or(Error::new(Kind::Protocol, "long request body"))?;
                            }
                        }
                        None if left.is_some_and(|left| left != 0) => {
                            return Poll::Ready(Err(Error::new(
                                Kind::Protocol,
                                "short request body",
                            )
                            .into()));
                        }
                        None => {
                            feed.end();
                            upload = Upload::Done;
                            self.0.drive();
                        }
                    },
                    Upload::Done => {
                        return head.take().map_or(Poll::Pending, |r| Poll::Ready(Ok(r)));
                    }
                }
            }
        })
        .await
    }

    /// Waits until the connection is trusted with a request: at once while it has been heard
    /// from lately, after one `PING` answered within a few round trips otherwise.
    async fn alive(&self) -> Result<(), Failed> {
        let wait = {
            let mut mail = lock(&self.0.mail);
            if mail.closed {
                return Err(closing());
            }
            if mail.ping == Ping::Idle && mail.last_rx.elapsed() > DOUBT {
                mail.ping = Ping::Wanted;
            }
            (mail.ping != Ping::Idle).then(|| probe_wait(mail.rtt))
        };
        let Some(wait) = wait else { return Ok(()) };
        self.0.drive();
        let gate = Arc::new(Signal::<()>::default());
        let timer = rt::Timer::new(self.0.qos, {
            let gate = Arc::clone(&gate);
            move || gate.finish(())
        })
        .map_err(|e| os_error(Kind::Io, "http/2 probe timer", &e))?;
        timer.set(Instant::now() + wait);
        poll_fn(|cx| {
            let mut mail = lock(&self.0.mail);
            if mail.closed {
                return Poll::Ready(Err(closing()));
            }
            if mail.ping == Ping::Idle {
                return Poll::Ready(Ok(()));
            }
            if !mail.waiters.iter().any(|w| w.will_wake(cx.waker())) {
                mail.waiters.push(cx.waker().clone());
            }
            drop(mail);
            gate.watch(cx.waker());
            if !gate.ready() {
                return Poll::Pending;
            }
            self.probe_failed();
            Poll::Ready(Err(closing()))
        })
        .await
    }

    /// The probe went unanswered: this connection takes no new request. With nothing else on
    /// it the socket is aborted (the core hands everything back); with streams in flight they
    /// are left to TCP and the connection ends once they do, so one slow answer does not fail
    /// them too.
    fn probe_failed(&self) {
        let waiters = {
            let mut mail = lock(&self.0.mail);
            self.0.open.store(false, Ordering::Release);
            mail.closed = true;
            mem::take(&mut mail.waiters)
        };
        if self.0.busy.load(Ordering::Acquire) == 0 {
            self.0.abort.cancel();
        } else {
            self.0.drive();
        }
        waiters.into_iter().for_each(Waker::wake);
    }
}

fn closing() -> Failed {
    Failed {
        error: h2_error("http/2 connection is closing"),
        retry: true,
    }
}

impl Flags {
    fn flag(&self, event: Event) -> &AtomicBool {
        match event {
            Event::Resume => &self.resume,
            Event::Cancel => &self.cancel,
        }
    }
}

enum Upload<'a> {
    Body(&'a mut Body),
    Done,
}

/// The `:authority` of a request to `url`: the default port is left out.
fn authority(url: &Url) -> String {
    let host = url.host();
    let (open, close) = if host.contains(':') {
        ("[", "]")
    } else {
        ("", "")
    };
    match url.port() {
        443 => format!("{open}{host}{close}"),
        port => format!("{open}{host}{close}:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, num::NonZeroUsize, pin::pin};

    use super::*;
    use crate::exchange::Pending;

    const LIMIT: NonZeroUsize = NonZeroUsize::new(4 << 20).expect("nonzero limit");

    fn url() -> Url {
        "https://a.test/".parse().expect("url")
    }

    fn cx() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    fn head(pending: &mut Pending) -> Poll<Result<Response, Error>> {
        Pin::new(pending).poll(&mut cx())
    }

    /// The machine with no socket: frames go in, frames and responses come out.
    struct Rig {
        shared: Arc<Shared>,
        m: Machine,
    }

    /// A stream written on the rig: its response future, upload queue and flags.
    struct Open {
        pending: Pending,
        feed: Arc<Feed>,
        flags: Arc<Flags>,
        id: u32,
    }

    impl Rig {
        fn new() -> Self {
            let mut m = Machine::new();
            m.preface = true;
            m.ctrl.clear();
            Self {
                shared: Shared::new(None, Abort::default(), Qos::default()),
                m,
            }
        }

        fn feed(
            &mut self,
            (kind, flags, stream): (u8, u8, u32),
            payload: &[u8],
        ) -> Result<(), u32> {
            let head = FrameHead {
                len: payload.len(),
                kind,
                flags,
                stream,
            };
            let payload = Bytes::copy_from_slice(payload);
            (self.m.frame(&self.shared, head, &payload, Instant::now())).map_err(|e| e.0)
        }

        /// Posts a stream for `method`; it is written when the machine next does.
        fn post(&mut self, method: Method) -> Open {
            let sends = if matches!(method, Method::Post | Method::Put) {
                Sends::Body
            } else {
                Sends::Headers
            };
            let (stream, pending) = Stream::new(&self.shared, method, &url(), vec![0x82], sends);
            let open = Open {
                pending,
                feed: Arc::clone(&stream.feed),
                flags: Arc::clone(&stream.flags),
                id: 0,
            };
            lock(&self.shared.mail).new.push_back(stream);
            open
        }

        /// A stream whose HEADERS are written.
        fn open(&mut self, method: Method) -> Open {
            let mut open = self.post(method);
            self.write();
            open.id = self.m.written;
            open
        }

        fn write(&mut self) -> (Vec<u8>, Step) {
            let mut out = Vec::new();
            let step = self.m.write(&self.shared, &mut out, WRITE_WINDOW);
            (out, step)
        }

        /// The last control frame queued is `RST_STREAM(code)` on `id`.
        fn was_reset(&self, id: u32, code: u32) -> bool {
            let mut rst = Vec::new();
            frame(&mut rst, RST_STREAM, 0, id, &code.to_be_bytes());
            self.m.ctrl.ends_with(&rst)
        }
    }

    fn frames(mut out: &[u8]) -> Vec<(FrameHead, Vec<u8>)> {
        let mut all = Vec::new();
        while let Some(h) = parse_frame_head(out) {
            all.push((h, out[9..9 + h.len].to_vec()));
            out = &out[9 + h.len..];
        }
        all
    }

    fn collect(response: Response) -> Result<Bytes, Error> {
        testkit::block_on(response.body.collect(LIMIT))
    }

    /// `:status 200` (static index 8) with `content-length: len` (name index 28).
    fn ok_with_length(len: &str) -> Vec<u8> {
        let mut b = vec![0x88, 0x0f, 0x0d, len.len() as u8];
        b.extend_from_slice(len.as_bytes());
        b
    }

    /// `:status 200` with `content-encoding: coding` (name index 26).
    fn ok_encoded(coding: &str) -> Vec<u8> {
        let mut b = vec![0x88, 0x0f, 0x0b, coding.len() as u8];
        b.extend_from_slice(coding.as_bytes());
        b
    }

    #[test]
    fn frame_heads_and_padding() {
        let h = parse_frame_head(&[0, 0, 5, DATA, END_STREAM, 0x80, 0, 0, 3]).expect("head");
        assert_eq!(
            h,
            FrameHead {
                len: 5,
                kind: DATA,
                flags: END_STREAM,
                stream: 3
            },
            "reserved bit masked"
        );
        assert_eq!(parse_frame_head(&[0; 8]), None);
        assert_eq!(unpad(DATA, PADDED, &[2, b'a', b'b', 0, 0]), Ok(1..3));
        assert_eq!(unpad(DATA, PADDED, &[9, b'a']), Err(PROTOCOL_ERROR));
        assert_eq!(unpad(DATA, PADDED, &[]), Err(PROTOCOL_ERROR));
        assert_eq!(unpad(HEADERS, PRIORITY_FLAG, &[0; 7]), Ok(5..7));
        assert_eq!(unpad(HEADERS, PRIORITY_FLAG, &[0; 3]), Err(PROTOCOL_ERROR));
        let mut out = Vec::new();
        frame_head(&mut out, 0x01_0203, HEADERS, END_HEADERS, 5);
        assert_eq!(parse_frame_head(&out).expect("roundtrip").len, 0x01_0203);
    }

    #[test]
    fn settings_rules() {
        let mut p = Peer::default();
        let entry = |id: u16, v: u32| {
            let mut e = id.to_be_bytes().to_vec();
            e.extend_from_slice(&v.to_be_bytes());
            e
        };
        assert_eq!(
            apply_settings(&mut p, &entry(4, 100_000)),
            Ok(100_000 - 65_535)
        );
        assert_eq!(p.initial_window, 100_000);
        assert_eq!(apply_settings(&mut p, &entry(5, 1 << 20)), Ok(0));
        assert_eq!(p.max_frame, 1 << 20);
        assert_eq!(apply_settings(&mut p, &entry(5, 100)), Err(PROTOCOL_ERROR));
        assert_eq!(
            apply_settings(&mut p, &entry(4, 1 << 31)),
            Err(FLOW_CONTROL_ERROR)
        );
        assert_eq!(apply_settings(&mut p, &entry(2, 2)), Err(PROTOCOL_ERROR));
        assert_eq!(apply_settings(&mut p, &[0; 5]), Err(FRAME_SIZE_ERROR));
        assert_eq!(
            apply_settings(&mut p, &entry(0x99, 7)),
            Ok(0),
            "unknown ignored"
        );
    }

    #[test]
    fn probe_wait_follows_the_round_trip() {
        assert_eq!(probe_wait(None), PROBE_UNKNOWN, "nothing measured yet");
        let ms = Duration::from_millis;
        assert_eq!(
            probe_wait(Some(ms(1))),
            PROBE_FLOOR,
            "loopback: jitter floor"
        );
        assert_eq!(probe_wait(Some(ms(200))), ms(800));
        assert_eq!(probe_wait(Some(Duration::from_secs(5))), PROBE_CAP);
    }

    #[test]
    fn a_response_flows_to_its_body() {
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        assert_eq!(stream.id, 1);
        rig.feed((HEADERS, END_HEADERS, 1), &ok_with_length("5"))
            .expect("head");
        rig.feed((DATA, END_STREAM, 1), b"hello").expect("data");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("the head is ready");
        };
        assert_eq!(
            (response.status.get(), response.version),
            (200, Version::Http2)
        );
        assert_eq!(collect(response).expect("body"), "hello");
        assert!(rig.m.streams.is_empty(), "retired");
    }

    /// DATA before the head, a malformed head (a duplicate `:status`, a 101, an uppercase
    /// name) resets only its stream; the whole block is decoded, so entries it added to the
    /// HPACK table serve the next stream.
    #[test]
    fn malformed_responses_reset_only_their_streams() {
        let mut rig = Rig::new();
        let mut early = rig.open(Method::Get);
        rig.feed((DATA, 0, 1), b"x").expect("a stream error");
        assert!(rig.was_reset(1, PROTOCOL_ERROR));
        assert!(matches!(head(&mut early.pending), Poll::Ready(Err(_))));
        for (id, block) in [
            // :status 200 twice, then `x: y` with incremental indexing.
            (3, &[0x88, 0x88, 0x40, 0x01, b'x', 0x01, b'y'][..]),
            // :status 101 (literal, name index 8).
            (5, &[0x08, 0x03, b'1', b'0', b'1']),
            // :status 200, `X: y`.
            (7, &[0x88, 0x00, 0x01, b'X', 0x01, b'y']),
        ] {
            let mut bad = rig.open(Method::Get);
            rig.feed((HEADERS, END_HEADERS, id), block)
                .expect("a stream error");
            assert!(rig.was_reset(id, PROTOCOL_ERROR), "stream {id}");
            assert!(matches!(head(&mut bad.pending), Poll::Ready(Err(_))));
        }
        let mut good = rig.open(Method::Get);
        // :status 200, dynamic entry 62 (`x: y`).
        rig.feed((HEADERS, END_HEADERS, 9), &[0x88, 0xbe])
            .expect("head");
        let Poll::Ready(Ok(response)) = head(&mut good.pending) else {
            panic!("head");
        };
        assert_eq!(response.headers.get("x"), Some("y"));
        // A real HPACK error is still a connection error.
        let _next = rig.open(Method::Get);
        assert_eq!(
            rig.feed((HEADERS, END_HEADERS, 11), &[0x80]),
            Err(COMPRESSION_ERROR)
        );
    }

    /// Trailers carry no pseudo-header fields: one that does is a malformed response.
    #[test]
    fn trailers_with_a_pseudo_header_reset_the_stream() {
        let mut rig = Rig::new();
        let _stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("a stream error");
        assert!(rig.was_reset(1, PROTOCOL_ERROR));
    }

    /// GOAWAY hands back every request that was not processed (above the last stream, or never
    /// written), keeps the ones the peer may still answer, and closes the connection to new
    /// streams.
    #[test]
    fn goaway_hands_back_what_was_not_processed() {
        let mut rig = Rig::new();
        let mut kept = rig.open(Method::Get);
        let mut above = rig.open(Method::Get);
        let mut unwritten = rig.post(Method::Get);
        let mut goaway = 1u32.to_be_bytes().to_vec();
        goaway.extend_from_slice(&NO_ERROR.to_be_bytes());
        rig.feed((GOAWAY, 0, 0), &goaway).expect("goaway");
        assert!(
            head(&mut kept.pending).is_pending(),
            "may still be answered"
        );
        for lost in [&mut above, &mut unwritten] {
            assert!(matches!(head(&mut lost.pending), Poll::Ready(Err(_))));
            assert!(
                lost.flags.retry.load(Ordering::Acquire),
                "a fresh connection may take it"
            );
        }
        assert!(!rig.shared.open.load(Ordering::Acquire));
        assert!(lock(&rig.shared.mail).closed, "no new streams");
        assert_eq!(
            rig.write().1,
            Step::Idle,
            "goes once the kept stream finishes"
        );
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        assert_eq!(rig.write().1, Step::Closed);
    }

    #[test]
    fn a_refused_stream_or_http_1_1_required_is_retryable() {
        let mut rig = Rig::new();
        let refused = rig.open(Method::Get);
        let wants_h1 = rig.open(Method::Get);
        let broken = rig.open(Method::Get);
        rig.feed((RST_STREAM, 0, 1), &REFUSED_STREAM.to_be_bytes())
            .expect("reset");
        rig.feed((RST_STREAM, 0, 3), &HTTP_1_1_REQUIRED.to_be_bytes())
            .expect("reset");
        rig.feed((RST_STREAM, 0, 5), &PROTOCOL_ERROR.to_be_bytes())
            .expect("reset");
        assert!(refused.flags.retry.load(Ordering::Acquire));
        assert!(wants_h1.flags.retry.load(Ordering::Acquire));
        assert!(!broken.flags.retry.load(Ordering::Acquire));
        assert!(rig.shared.h1_required.load(Ordering::Acquire));
        assert!(rig.m.streams.is_empty());
    }

    /// A stream over its window is reset, a connection over its window is a connection error.
    #[test]
    fn flow_control_violations() {
        let mut rig = Rig::new();
        let mut flood = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        let chunk = vec![0; MAX_FRAME];
        for _ in 0..=STREAM_WINDOW as usize / MAX_FRAME {
            rig.feed((DATA, 0, 1), &chunk).expect("a stream error");
        }
        assert!(rig.was_reset(1, FLOW_CONTROL_ERROR));
        assert!(rig.m.streams.is_empty(), "slot freed");
        let Poll::Ready(Ok(response)) = head(&mut flood.pending) else {
            panic!("the head stays readable");
        };
        assert!(collect(response).is_err());

        let mut rig = Rig::new();
        // Streams long closed: every id was written once; no stream window, the connection's.
        rig.m.written = MAX_STREAM_ID;
        let mut overflow = Ok(());
        for i in 0..=CONN_WINDOW as usize / MAX_FRAME {
            overflow = rig.feed((DATA, 0, 2 * i as u32 + 1), &chunk);
            if overflow.is_err() {
                break;
            }
        }
        assert_eq!(overflow, Err(FLOW_CONTROL_ERROR));
    }

    /// A response complete while the request body is still held back by the send window: the
    /// stream retires and the rest of the upload is cancelled, not left open on the server.
    #[test]
    fn an_early_response_cancels_the_rest_of_the_upload() {
        let mut rig = Rig::new();
        let mut upload = rig.post(Method::Post);
        {
            let mut q = lock(&upload.feed.0);
            q.chunks.push_back(Bytes::from(vec![0; 100_000]));
            q.queued = 100_000;
        }
        let (out, _) = rig.write();
        let sent: usize = (frames(&out).iter())
            .filter(|(h, _)| h.kind == DATA)
            .map(|(h, _)| h.len)
            .sum();
        assert_eq!(sent, 65_535, "one window of it");
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        assert!(rig.was_reset(1, CANCEL), "upload cancelled");
        assert!(upload.feed.is_closed() && rig.m.streams.is_empty());
        assert!(matches!(head(&mut upload.pending), Poll::Ready(Ok(_))));
    }

    /// The body of a request goes out a write budget at a time, however large the windows.
    #[test]
    fn request_data_is_queued_a_budget_at_a_time() {
        let mut rig = Rig::new();
        rig.m.peer.initial_window = MAX_WINDOW;
        rig.m.send_window = MAX_WINDOW;
        let upload = rig.post(Method::Post);
        {
            let mut q = lock(&upload.feed.0);
            q.chunks.push_back(Bytes::from(vec![7; 8 << 20]));
            q.queued = 8 << 20;
            q.ended = true;
        }
        let (out, step) = rig.write();
        assert_eq!(step, Step::More, "held back for the socket");
        assert!(
            out.len() <= WRITE_WINDOW + 64,
            "{} bytes for an 8 MiB body",
            out.len()
        );
    }

    /// DATA ends with `END_STREAM` on the last chunk, or on an empty frame when the body
    /// ended after its last chunk went out.
    #[test]
    fn the_upload_ends_its_stream_once() {
        let mut rig = Rig::new();
        let upload = rig.post(Method::Post);
        lock(&upload.feed.0)
            .chunks
            .push_back(Bytes::from_static(b"abc"));
        lock(&upload.feed.0).queued = 3;
        let (out, _) = rig.write();
        assert!(frames(&out).iter().all(|(h, _)| h.flags & END_STREAM == 0));
        lock(&upload.feed.0).ended = true;
        let (out, _) = rig.write();
        let ends: Vec<_> = frames(&out)
            .into_iter()
            .filter(|(h, _)| h.flags & END_STREAM != 0)
            .collect();
        assert_eq!(ends.len(), 1);
        assert_eq!((ends[0].0.kind, ends[0].0.len), (DATA, 0));
        assert!(rig.write().0.is_empty(), "nothing more");
    }

    /// A corrupt compressed body fails at once and its stream is given up (reset), so the rest
    /// is not downloaded to be dropped.
    #[test]
    fn a_corrupt_compressed_body_stops_the_stream() {
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &ok_encoded("gzip"))
            .expect("head");
        rig.feed((DATA, 0, 1), b"not gzip at all")
            .expect("a stream error");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        assert!(collect(response).is_err());
        assert!(rig.was_reset(1, CANCEL));
        assert!(rig.m.streams.is_empty());
    }

    /// A raw DEFLATE body of `n` stored blocks of zeros.
    fn stored(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..n {
            v.push(u8::from(i + 1 == n));
            v.extend_from_slice(&u16::MAX.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend(std::iter::repeat_n(0, usize::from(u16::MAX)));
        }
        v
    }

    struct Count(std::sync::atomic::AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
        (Arc::clone(&count), Waker::from(count))
    }

    /// A request future parked only on its body source hears that the stream is over.
    #[test]
    fn a_request_parked_on_its_body_source_hears_the_stream_end() {
        let mut rig = Rig::new();
        let upload = rig.open(Method::Post);
        let (count, waker) = counting();
        assert!(!upload.feed.poll_closed(&Context::from_waker(&waker)));
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        for waker in rig.m.wakes.drain(..) {
            waker.wake();
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        assert!(upload.feed.poll_closed(&cx()));
    }

    /// What a resumed decode queues is announced to the consumer that already parked.
    #[test]
    fn resuming_a_held_decode_wakes_the_consumer() {
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &ok_encoded("deflate"))
            .expect("head");
        for chunk in stored(9).chunks(MAX_FRAME) {
            rig.feed((DATA, 0, 1), chunk).expect("data");
        }
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        let mut rx = response.body.into_receiver().expect("exchange body");
        let (count, waker) = counting();
        let cx = &mut Context::from_waker(&waker);
        while matches!(rx.poll_next(cx), Poll::Ready(Some(Ok(_)))) {}
        assert!(stream.flags.resume.load(Ordering::Acquire));
        let before = count.0.load(Ordering::SeqCst);
        rig.write();
        assert!(
            count.0.load(Ordering::SeqCst) > before,
            "woken by the resume"
        );
    }

    /// A stream cancelled before its HEADERS were written never gets them written.
    #[test]
    fn a_stream_cancelled_before_it_is_written_is_dropped() {
        let mut rig = Rig::new();
        let open = rig.post(Method::Get);
        drop(open.pending);
        let (out, _) = rig.write();
        assert!(frames(&out).iter().all(|(h, _)| h.kind != HEADERS));
        assert!(rig.m.streams.is_empty() && rig.m.queued.is_empty());
    }

    /// GOAWAY belongs to stream 0 (RFC 9113 §6.8).
    #[test]
    fn goaway_on_a_stream_is_a_connection_error() {
        let mut rig = Rig::new();
        assert_eq!(rig.feed((GOAWAY, 0, 1), &[0; 8]), Err(PROTOCOL_ERROR));
    }

    /// A HEAD response, a 204 or a 304 has no content: DATA on it is an error, and its
    /// `Content-Encoding` is left alone (nothing is decoded).
    #[test]
    fn responses_without_content_carry_no_data() {
        let mut rig = Rig::new();
        let mut head_stream = rig.open(Method::Head);
        rig.feed((HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        rig.feed((DATA, 0, 1), b"x").expect("a stream error");
        assert!(rig.was_reset(1, PROTOCOL_ERROR));
        let Poll::Ready(Ok(response)) = head(&mut head_stream.pending) else {
            panic!("head");
        };
        assert!(collect(response).is_err());

        let mut stream = rig.open(Method::Get);
        // :status 304 (static index 11), `content-encoding: gzip`.
        let mut block = vec![0x8b, 0x0f, 0x0b, 4];
        block.extend_from_slice(b"gzip");
        rig.feed((HEADERS, END_HEADERS, 3), &block).expect("head");
        rig.feed((DATA, END_STREAM, 3), &[]).expect("end");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        assert_eq!(response.headers.get("content-encoding"), Some("gzip"));
        assert!(collect(response).expect("an empty body").is_empty());
    }

    /// A paused consumer holds the decode: the end of the stream waits for it, and the body
    /// ends cleanly, whole, once the consumer has taken everything.
    #[test]
    fn a_held_decode_ends_the_body_once_through() {
        const BLOCKS: usize = 9;
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &ok_encoded("deflate"))
            .expect("head");
        let body = stored(BLOCKS);
        let mut chunks = body.chunks(MAX_FRAME).peekable();
        while let Some(chunk) = chunks.next() {
            let flags = if chunks.peek().is_none() {
                END_STREAM
            } else {
                0
            };
            rig.feed((DATA, flags, 1), chunk).expect("data");
        }
        assert_eq!(rig.m.streams.len(), 1, "held: not ended yet");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        let mut rx = response.body.into_receiver().expect("exchange body");
        let mut total = 0;
        for _ in 0..10_000 {
            match rx.poll_next(&mut cx()) {
                Poll::Ready(Some(Ok(chunk))) => total += chunk.len(),
                Poll::Ready(Some(Err(error))) => panic!("{error}"),
                Poll::Ready(None) => break,
                Poll::Pending => {
                    rig.write();
                }
            }
        }
        assert_eq!(total, BLOCKS * usize::from(u16::MAX));
        assert!(rig.m.streams.is_empty());
    }

    /// Window is re-granted only while the consumer keeps up: a paused stream holds it, and
    /// the consumer's resume gives it back.
    #[test]
    fn the_window_is_regranted_when_the_consumer_resumes() {
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        let chunk = vec![1; MAX_FRAME];
        for _ in 0..20 {
            rig.feed((DATA, 0, 1), &chunk).expect("data");
        }
        let updates = |out: &[u8]| {
            frames(out)
                .into_iter()
                .filter(|(h, _)| h.kind == WINDOW_UPDATE && h.stream == 1)
                .count()
        };
        assert_eq!(updates(&rig.write().0), 0, "the consumer is behind");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        let mut rx = response.body.into_receiver().expect("exchange body");
        while matches!(rx.poll_next(&mut cx()), Poll::Ready(Some(Ok(_)))) {}
        assert!(
            stream.flags.resume.load(Ordering::Acquire),
            "told to resume"
        );
        assert_eq!(updates(&rig.write().0), 1, "re-granted");
    }

    /// The consumer going away resets the stream.
    #[test]
    fn a_dropped_response_resets_its_stream() {
        let mut rig = Rig::new();
        let mut stream = rig.open(Method::Get);
        rig.feed((HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        let Poll::Ready(Ok(response)) = head(&mut stream.pending) else {
            panic!("head");
        };
        drop(response);
        let (out, _) = rig.write();
        let reset = frames(&out).into_iter().find(|(h, _)| h.kind == RST_STREAM);
        assert_eq!(
            reset.map(|(h, p)| (h.stream, p)),
            Some((1, CANCEL.to_be_bytes().to_vec()))
        );
        assert!(rig.m.streams.is_empty());
    }

    /// New streams wait for a free slot under the peer's concurrency limit.
    #[test]
    fn streams_wait_for_the_peers_concurrency_limit() {
        let mut rig = Rig::new();
        rig.m.peer.max_concurrent = 1;
        let _first = rig.open(Method::Get);
        let _second = rig.post(Method::Get);
        rig.write();
        assert_eq!((rig.m.streams.len(), rig.m.queued.len()), (1, 1));
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        rig.write();
        assert_eq!((rig.m.streams.len(), rig.m.queued.len()), (1, 0));
        assert_eq!(rig.m.written, 3);
    }

    /// The server's first frame must be a SETTINGS that is not an ACK (RFC 9113 §3.4).
    #[test]
    fn the_server_preface_must_be_settings() {
        let fresh = || {
            let mut rig = Rig::new();
            rig.m.preface = false;
            rig
        };
        assert_eq!(fresh().feed((PING, 0, 0), &[0; 8]), Err(PROTOCOL_ERROR));
        assert_eq!(fresh().feed((SETTINGS, ACK, 0), &[]), Err(PROTOCOL_ERROR));
        let mut rig = fresh();
        assert_eq!(rig.feed((SETTINGS, 0, 0), &[]), Ok(()));
        assert_eq!(rig.feed((PING, 0, 0), &[0; 8]), Ok(()));
    }

    /// Frames on a stream whose HEADERS were never written, or on a server-initiated one (push
    /// is off), are connection errors; PRIORITY may name any stream (RFC 9113 §5.1).
    #[test]
    fn frames_on_unopened_streams_are_connection_errors() {
        let mut rig = Rig::new();
        let _queued = rig.post(Method::Get);
        for (kind, payload) in [
            (HEADERS, &[0x88][..]),
            (DATA, b"x"),
            (RST_STREAM, &[0, 0, 0, 8]),
            (WINDOW_UPDATE, &[0, 0, 0, 1]),
        ] {
            let e = rig.feed((kind, END_HEADERS, 1), payload);
            assert_eq!(e, Err(PROTOCOL_ERROR), "frame type {kind}");
        }
        rig.write();
        assert_eq!(rig.feed((WINDOW_UPDATE, 0, 1), &[0, 0, 0, 1]), Ok(()));
        let e = rig.feed((WINDOW_UPDATE, 0, 2), &[0, 0, 0, 1]);
        assert_eq!(e, Err(PROTOCOL_ERROR), "server-initiated");
        assert_eq!(rig.feed((0x2, 0, 9), &[0, 0, 0, 1, 16]), Ok(()), "PRIORITY");
    }

    /// SETTINGS that push a stream window past 2^31-1, `RST_STREAM` on stream 0 and a
    /// SETTINGS ACK with a payload are connection errors.
    #[test]
    fn control_frame_rules() {
        let mut rig = Rig::new();
        let _stream = rig.open(Method::Get);
        rig.m.streams[0].1.window = MAX_WINDOW;
        let mut window = 4u16.to_be_bytes().to_vec();
        window.extend_from_slice(&65_536u32.to_be_bytes());
        assert_eq!(rig.feed((SETTINGS, 0, 0), &window), Err(FLOW_CONTROL_ERROR));
        assert_eq!(rig.feed((RST_STREAM, 0, 0), &[0; 4]), Err(PROTOCOL_ERROR));
        assert_eq!(rig.feed((SETTINGS, ACK, 0), &[0; 6]), Err(FRAME_SIZE_ERROR));
        let mut out = Vec::new();
        rig.m.goaway(&mut out, NO_ERROR);
        assert!(out.ends_with(&[0, 0, 8, GOAWAY, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    }

    /// Each probe carries its own payload: a late ACK of an earlier one does not clear the
    /// current probe; the answer measures the round trip and wakes the waiting requests.
    #[test]
    fn a_probe_is_cleared_only_by_its_own_ack() {
        let mut rig = Rig::new();
        lock(&rig.shared.mail).ping = Ping::Wanted;
        let (out, _) = rig.write();
        let ping = frames(&out)
            .into_iter()
            .find(|(h, _)| h.kind == PING)
            .expect("PING sent");
        assert_eq!(ping.1, 1u64.to_be_bytes());
        assert!(matches!(lock(&rig.shared.mail).ping, Ping::Sent(_)));
        rig.feed((PING, ACK, 0), &9u64.to_be_bytes())
            .expect("stale ACK");
        assert!(
            matches!(lock(&rig.shared.mail).ping, Ping::Sent(_)),
            "still waiting for its own"
        );
        rig.feed((PING, ACK, 0), &1u64.to_be_bytes()).expect("ACK");
        let mail = lock(&rig.shared.mail);
        assert_eq!(mail.ping, Ping::Idle);
        assert!(mail.rtt.is_some());
    }

    /// The SETTINGS exchange measures the round trip before any PING.
    #[test]
    fn settings_ack_measures_the_round_trip() {
        let mut rig = Rig::new();
        rig.feed((SETTINGS, ACK, 0), &[]).expect("ack");
        assert!(lock(&rig.shared.mail).rtt.is_some());
        assert!(rig.m.settings_sent.is_none(), "measured once");
    }

    /// A probe that goes unanswered with streams in flight refuses only the new request and
    /// leaves the socket to TCP; with nothing on the connection the socket is aborted.
    #[test]
    fn a_failed_probe_spares_the_streams_in_flight() {
        let mut busy = Rig::new();
        let _stream = busy.open(Method::Get);
        busy.write();
        let conn = Conn(Arc::clone(&busy.shared));
        conn.probe_failed();
        assert!(
            !busy.shared.abort.is_cancelled(),
            "the socket is left alone"
        );
        assert!(lock(&busy.shared.mail).closed && !conn.is_open());
        // The core winds the connection down once the stream is answered.
        assert_eq!(busy.write().1, Step::Idle);
        busy.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        assert_eq!(busy.write().1, Step::Closed);

        let mut idle = Rig::new();
        idle.write();
        let conn = Conn(Arc::clone(&idle.shared));
        conn.probe_failed();
        assert!(idle.shared.abort.is_cancelled(), "nothing rides on it");
    }

    /// A connection heard from lately is used at once; one that has been silent past the doubt
    /// threshold is probed first, and the request goes ahead once the PING is answered.
    #[test]
    fn a_silent_connection_is_probed_before_use() {
        let mut rig = Rig::new();
        let conn = Conn(Arc::clone(&rig.shared));
        let mut fresh = pin!(conn.alive());
        assert!(
            fresh.as_mut().poll(&mut cx()).is_ready(),
            "no probe on a live connection"
        );
        assert_eq!(lock(&rig.shared.mail).ping, Ping::Idle);

        lock(&rig.shared.mail).last_rx = Instant::now().checked_sub(2 * DOUBT).expect("uptime");
        let mut silent = pin!(conn.alive());
        assert!(silent.as_mut().poll(&mut cx()).is_pending());
        assert_eq!(lock(&rig.shared.mail).ping, Ping::Wanted);
        let (out, _) = rig.write();
        assert!(frames(&out).iter().any(|(h, _)| h.kind == PING));
        rig.feed((PING, ACK, 0), &1u64.to_be_bytes()).expect("ACK");
        assert!(matches!(
            silent.as_mut().poll(&mut cx()),
            Poll::Ready(Ok(()))
        ));
    }

    /// A request through the connection: its HEADERS go out, the answer resolves it.
    #[test]
    fn a_request_gets_its_response() {
        let mut rig = Rig::new();
        let conn = Conn(Arc::clone(&rig.shared));
        let mut req = Request::get("https://a.test/p?q=1").expect("request");
        req.headers
            .insert("accept-encoding", "gzip, deflate")
            .expect("header");
        let mut response = pin!(conn.request(&mut req));
        assert!(response.as_mut().poll(&mut cx()).is_pending());
        let (out, _) = rig.write();
        let sent = frames(&out);
        assert_eq!(sent[0].0.kind, HEADERS);
        assert_eq!(sent[0].0.flags, END_HEADERS | END_STREAM, "no body");
        rig.feed((HEADERS, END_HEADERS | END_STREAM, 1), &[0x88])
            .expect("answer");
        let Poll::Ready(Ok(response)) = response.as_mut().poll(&mut cx()) else {
            panic!("the response");
        };
        assert_eq!(response.status.get(), 200);
    }

    /// A refusal before processing reaches the request as a retryable failure.
    #[test]
    fn a_refused_request_is_retryable() {
        let mut rig = Rig::new();
        let conn = Conn(Arc::clone(&rig.shared));
        let mut req = Request::get("https://a.test/").expect("request");
        let mut response = pin!(conn.request(&mut req));
        assert!(response.as_mut().poll(&mut cx()).is_pending());
        rig.write();
        rig.feed((RST_STREAM, 0, 1), &REFUSED_STREAM.to_be_bytes())
            .expect("reset");
        let Poll::Ready(Err(failed)) = response.as_mut().poll(&mut cx()) else {
            panic!("failed");
        };
        assert!(failed.retry);
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Padding removal never yields an out-of-bounds range.
    #[kani::proof]
    fn unpad_in_bounds() {
        let p: [u8; 8] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 8);
        let flags: u8 = kani::any();
        let kind = if kani::any() { DATA } else { HEADERS };
        if let Ok(r) = unpad(kind, flags, &p[..n]) {
            assert!(r.start <= r.end && r.end <= n);
        }
    }

    /// SETTINGS never leave an invalid frame size or window.
    #[kani::proof]
    #[kani::unwind(3)]
    fn settings_keep_invariants() {
        let e: [u8; 12] = kani::any();
        let mut p = Peer::default();
        if apply_settings(&mut p, &e).is_ok() {
            assert!((16_384..=16_777_215).contains(&p.max_frame));
            assert!(p.initial_window <= MAX_WINDOW);
        }
    }
}
