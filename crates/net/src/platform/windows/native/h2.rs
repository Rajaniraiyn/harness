//! HTTP/2 client connection (RFC 9113): one driver task per connection owns
//! the socket; request tasks open streams through shared state and await
//! their head, then hand the body sink to the driver, which pushes DATA
//! payloads into each stream's `ChunkSender` (zero-copy splits of the
//! receive buffer).
//!
//! Flow control: we advertise a 1 MiB stream window and a 16 MiB connection
//! window; a stream's window is replenished only while its consumer is
//! below the high-water mark, so backpressure reaches the server. Send
//! windows honour the peer's `SETTINGS_INITIAL_WINDOW_SIZE` and
//! `WINDOW_UPDATE`s. HPACK: full decoder, stateless encoder. `GOAWAY` /
//! `REFUSED_STREAM` before a response make the request retryable on a new
//! connection. Server push is disabled.
//!
//! A network generation change retires the connection from reuse. If an
//! active stream gets no bytes for [`STALL`], the driver sends a PING and
//! waits for the ACK before sending new HEADERS. If the ACK misses
//! [`probe_wait`], unsent requests retry on a new connection. One timer
//! tracks the next probe, stream idle deadline or [`IDLE_TIMEOUT`].

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use bytes::{Buf, Bytes};

use super::hpack::{self, Block};
use super::inflate::{ACCEPT_ENCODING, Decoder as Inflate, deliver, finish, held_back, resume};
use super::pool::IDLE_TIMEOUT;
use super::stream::{Conn, MAX_BACKLOG, WRITE_WINDOW};
use super::{Failed, Flow, PING_TIMEOUT, Timer};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::reactor::ChunkSender;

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
/// Silence on an active stream after which the connection is probed.
const STALL: Duration = Duration::from_secs(30);
/// Probe budget before any round trip was measured.
const PROBE_UNKNOWN: Duration = Duration::from_secs(1);
/// Least probe budget: scheduling jitter on either end, not the path.
const PROBE_FLOOR: Duration = Duration::from_millis(250);

/// How long a liveness `PING` may go unanswered: four round trips of this
/// connection (`rtt`, its last measurement), within [`PROBE_FLOOR`] and
/// [`PING_TIMEOUT`]; [`PROBE_UNKNOWN`] before any.
fn probe_wait(rtt: Option<Duration>) -> Duration {
    rtt.map_or(PROBE_UNKNOWN, |r| {
        r.saturating_mul(4).clamp(PROBE_FLOOR, PING_TIMEOUT)
    })
}

// ——————————————————————————————— frames ———————————————————————————————

pub(crate) const DATA: u8 = 0x0;
pub(crate) const HEADERS: u8 = 0x1;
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
pub(crate) struct FrameHead {
    pub len: usize,
    pub kind: u8,
    pub flags: u8,
    pub stream: u32,
}

/// Parse the 9-byte frame header (`None` = incomplete).
pub(crate) fn parse_frame_head(b: &[u8]) -> Option<FrameHead> {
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

/// Strip padding (`PADDED` frames) and the priority block (`HEADERS`).
///
/// # Errors
/// Padding longer than the payload.
pub(crate) fn unpad(kind: u8, flags: u8, p: &[u8]) -> Result<std::ops::Range<usize>, u32> {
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
pub(crate) struct Peer {
    pub initial_window: i64,
    pub max_frame: usize,
    pub max_concurrent: u32,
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

/// Apply a SETTINGS payload; returns the initial-window delta.
///
/// # Errors
/// Connection error code for invalid values or a ragged payload.
pub(crate) fn apply_settings(peer: &mut Peer, p: &[u8]) -> Result<i64, u32> {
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
            0x3 => peer.max_concurrent = v,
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

// ——————————————————————————————— shared state ———————————————————————————————

fn h2_error(code: u32, what: &str) -> NetError {
    NetError::Protocol(format!("HTTP/2 {what} (error {code:#x})"))
}

enum HeadSlot {
    Pending(Option<Waker>),
    Ready(Result<Block, Failed>),
    Taken,
}

/// Where response DATA goes.
enum Sink {
    /// Head not handed over yet: buffer (bounded by our stream window).
    Buffer(Vec<Bytes>),
    Attached {
        tx: ChunkSender,
        inflate: Option<Inflate>,
    },
    /// The requester went away: drop data.
    Discard,
}

struct Stream {
    /// Encoded header block not yet written.
    request: Option<Bytes>,
    /// Request body not yet written.
    body: Option<Bytes>,
    send_window: i64,
    head: HeadSlot,
    sink: Sink,
    /// Received but not yet re-granted to the peer.
    unacked: u32,
    /// DATA still due by `content-length`, from the final head (`Some(0)`:
    /// no body; from the start for `HEAD`).
    remaining: Option<u64>,
    /// The peer ended its side (`END_STREAM` or reset).
    remote_done: bool,
    /// The requester dropped its handle before attaching: reset the stream.
    discarded: bool,
    /// The stream failed after its head (delivered after buffered DATA).
    failed: Option<NetError>,
    /// Counted in [`State::active`] (HEADERS written, not yet finished).
    counted: bool,
    flow: Arc<Flow>,
    /// The request's idle timeout (applies once the body is attached).
    idle: Option<Duration>,
    /// Last body progress while attached and unpaused (`None`: no clock).
    seen: Option<Instant>,
}

/// Open streams by id. Ids only grow, so appending keeps the `Vec` sorted
/// and lookups are a binary search (at most `max_concurrent` entries;
/// no hashing, little code). Iteration goes through the slice.
#[derive(Default)]
struct Streams(Vec<(u32, Stream)>);

impl Streams {
    fn get(&self, id: u32) -> Option<&Stream> {
        let i = self.0.binary_search_by_key(&id, |e| e.0).ok()?;
        Some(&self.0[i].1)
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Stream> {
        let i = self.0.binary_search_by_key(&id, |e| e.0).ok()?;
        Some(&mut self.0[i].1)
    }

    /// A new stream: its id is above every open one.
    fn push(&mut self, id: u32, st: Stream) {
        debug_assert!(self.0.last().is_none_or(|e| e.0 < id), "ids only grow");
        self.0.push((id, st));
    }

    fn remove(&mut self, id: u32) -> Option<Stream> {
        let i = self.0.binary_search_by_key(&id, |e| e.0).ok()?;
        Some(self.0.remove(i).1)
    }

    /// Ids matching `keep` (a snapshot, for loops that remove streams).
    fn ids(&self, keep: impl Fn(u32, &Stream) -> bool) -> Vec<u32> {
        self.0
            .iter()
            .filter(|(id, st)| keep(*id, st))
            .map(|e| e.0)
            .collect()
    }
}

impl std::ops::Deref for Streams {
    type Target = [(u32, Stream)];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Streams {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// One gathered write: frame heads and control frames are copied into
/// `small`; header blocks and request DATA stay `Bytes` and are copied
/// once, straight into the outgoing records (so TLS also packs the whole
/// write into as few records as it can).
#[derive(Default)]
struct Frames {
    small: Vec<u8>,
    /// `(offset in small, payload)`: the payload follows `small[..offset]`.
    parts: Vec<(usize, Bytes)>,
}

impl Frames {
    fn frame(&mut self, kind: u8, flags: u8, stream: u32, payload: Bytes) {
        frame_head(&mut self.small, payload.len(), kind, flags, stream);
        if !payload.is_empty() {
            self.parts.push((self.small.len(), payload));
        }
    }

    /// Queue everything on `io`, in order.
    fn queue(&self, io: &mut Conn) -> Result<(), NetError> {
        if self.parts.is_empty() {
            return if self.small.is_empty() {
                Ok(())
            } else {
                io.queue(&self.small)
            };
        }
        let total = self.small.len() + self.parts.iter().map(|p| p.1.len()).sum::<usize>();
        // Consecutive ranges: each call continues where the previous stopped.
        let mut cursor = (0, 0);
        io.queue_with(total, |_, dst| self.fill(&mut cursor, dst))
    }

    /// Copy the next `dst.len()` bytes from `cursor` (segment, offset):
    /// even segments are runs of `small`, odd ones `parts[k / 2]`.
    fn fill(&self, (k, at): &mut (usize, usize), mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let j = *k / 2;
            let s: &[u8] = if *k % 2 == 1 {
                &self.parts[j].1
            } else {
                let start = if j == 0 { 0 } else { self.parts[j - 1].0 };
                let end = self.parts.get(j).map_or(self.small.len(), |p| p.0);
                &self.small[start..end]
            };
            let n = (s.len() - *at).min(dst.len());
            dst[..n].copy_from_slice(&s[*at..*at + n]);
            dst = &mut dst[n..];
            *at += n;
            if *at == s.len() {
                (*k, *at) = (*k + 1, 0);
            }
        }
    }
}

struct State {
    streams: Streams,
    /// Streams whose HEADERS are not written yet, in id order.
    opening: VecDeque<u32>,
    next_id: u32,
    /// Streams with HEADERS written and not finished.
    active: u32,
    peer: Peer,
    send_window: i64,
    conn_unacked: u32,
    /// Control frames waiting for the socket.
    ctrl: Vec<u8>,
    goaway: bool,
    error: Option<NetError>,
    closing: bool,
    idle_since: Instant,
    /// Last frame received.
    last_rx: Instant,
    /// Our `PING` awaiting its ACK, sent at; new streams wait for the ACK.
    ping: Option<Instant>,
    /// Probes sent: the current one's payload, so only its own ACK
    /// clears it (not a late ACK of an earlier probe).
    pings: u64,
    /// The highest stream id whose HEADERS were written: the peer may
    /// send nothing on a stream above it (RFC 9113 §5.1, idle streams).
    written: u32,
    /// Our first SETTINGS (queued with the preface), until its ACK.
    settings_sent: Option<Instant>,
    /// Last measured round trip (SETTINGS or `PING` ACK).
    rtt: Option<Duration>,
    /// The server reset a stream with `HTTP_1_1_REQUIRED`.
    h1_required: bool,
    /// The driver's waker, lent to attached streams' flow control.
    driver_waker: Option<Waker>,
}

/// One HTTP/2 connection shared by every request to its origin.
pub(crate) struct H2Conn {
    state: Mutex<State>,
    driver: AtomicWaker,
    open: AtomicBool,
    /// The [`crate::network`] generation the connection was opened on: on
    /// a later one it takes no new streams and closes once idle.
    network: u64,
}

impl std::fmt::Debug for H2Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H2Conn")
            .field("open", &self.open.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl H2Conn {
    /// Take over `conn` (ALPN `h2`) and start its driver task.
    pub(crate) fn start(conn: Conn) -> Arc<Self> {
        let network = conn
            .lease
            .as_ref()
            .map_or_else(crate::network::current, super::pool::Lease::network);
        let h2 = Self::new(network);
        drop(rt::spawn(drive(Arc::clone(&h2), conn)));
        h2
    }

    /// The connection state with the preface queued (no driver yet).
    fn new(network: u64) -> Arc<Self> {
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
        frame_head(&mut ctrl, 4, WINDOW_UPDATE, 0, 0);
        ctrl.extend_from_slice(&(CONN_WINDOW - 65_535).to_be_bytes());
        let now = Instant::now();
        Arc::new(Self {
            state: Mutex::new(State {
                streams: Streams::default(),
                opening: VecDeque::new(),
                next_id: 1,
                active: 0,
                peer: Peer::default(),
                send_window: 65_535,
                conn_unacked: 0,
                ctrl,
                goaway: false,
                error: None,
                closing: false,
                idle_since: now,
                last_rx: now,
                ping: None,
                pings: 0,
                written: 0,
                settings_sent: Some(now),
                rtt: None,
                h1_required: false,
                driver_waker: None,
            }),
            driver: AtomicWaker::new(),
            open: AtomicBool::new(true),
            network,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crate::util::lock(&self.state)
    }

    /// Accepting new streams (on the network it was opened on).
    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire) && self.network == crate::network::current()
    }

    /// The server asked for HTTP/1.1 (Windows authentication, RFC 9113 §8.2.2).
    pub(crate) fn requires_h1(&self) -> bool {
        self.lock().h1_required
    }

    /// Graceful close: `GOAWAY` once the streams in flight finish.
    pub(crate) fn close(&self) {
        self.open.store(false, Ordering::Release);
        self.lock().closing = true;
        self.driver.wake();
    }

    /// Open a stream for `req` (the driver writes it).
    pub(crate) fn open(
        self: &Arc<Self>,
        req: &Prepared,
        authority: &str,
        flow: &Arc<Flow>,
    ) -> Result<StreamRef, Failed> {
        let scheme = if req.uri.scheme_str() == Some("https") {
            "https"
        } else {
            "http"
        };
        let path = req
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        let mut block = Vec::with_capacity(128);
        hpack::encode_request(
            &mut block,
            &req.method,
            [scheme, authority, path],
            &req.headers,
            req.body.as_ref().map(Bytes::len),
            req.decompress.then_some(ACCEPT_ENCODING),
        );
        let id = {
            let mut s = self.lock();
            if let Some(e) = &s.error {
                return Err(Failed {
                    err: e.clone(),
                    retry: true,
                });
            }
            if s.next_id > MAX_STREAM_ID {
                // Ids exhausted: no new streams here; it goes once drained.
                self.open.store(false, Ordering::Release);
                s.closing = true;
            }
            if s.goaway || s.closing || !self.is_open() {
                return Err(Failed {
                    err: NetError::Protocol("HTTP/2 connection is closing".into()),
                    retry: true,
                });
            }
            let id = s.next_id;
            s.next_id += 2;
            let initial = s.peer.initial_window;
            s.streams.push(
                id,
                Stream {
                    request: Some(block.into()),
                    body: req.body.clone(),
                    send_window: initial,
                    head: HeadSlot::Pending(None),
                    sink: Sink::Buffer(Vec::new()),
                    unacked: 0,
                    remaining: (req.method == http::Method::HEAD).then_some(0),
                    remote_done: false,
                    discarded: false,
                    failed: None,
                    counted: false,
                    flow: Arc::clone(flow),
                    idle: req.timeouts.idle,
                    seen: None,
                },
            );
            s.opening.push_back(id);
            id
        };
        self.driver.wake();
        Ok(StreamRef {
            conn: Arc::clone(self),
            id,
            attached: false,
        })
    }
}

/// A request's handle on its stream; dropped before [`Self::attach`] it
/// resets the stream.
pub(crate) struct StreamRef {
    conn: Arc<H2Conn>,
    id: u32,
    attached: bool,
}

impl StreamRef {
    /// The response head.
    pub(crate) fn poll_head(&self, cx: &Context<'_>) -> Poll<Result<Block, Failed>> {
        let mut s = self.conn.lock();
        let error = s.error.clone();
        let Some(st) = s.streams.get_mut(self.id) else {
            return Poll::Ready(Err(Failed {
                err: error.unwrap_or_else(|| NetError::Protocol("HTTP/2 stream closed".into())),
                retry: false,
            }));
        };
        match std::mem::replace(&mut st.head, HeadSlot::Taken) {
            HeadSlot::Ready(r) => Poll::Ready(r),
            HeadSlot::Pending(_) => {
                st.head = HeadSlot::Pending(Some(cx.waker().clone()));
                Poll::Pending
            }
            HeadSlot::Taken => Poll::Ready(Err(Failed {
                err: NetError::Protocol("HTTP/2 head taken twice".into()),
                retry: false,
            })),
        }
    }

    /// Hand the body to the driver (buffered DATA first).
    pub(crate) fn attach(mut self, tx: &ChunkSender, mut inflate: Option<Inflate>) {
        self.attached = true;
        let done = {
            let mut s = self.conn.lock();
            let Some(st) = s.streams.get_mut(self.id) else {
                tx.close();
                return;
            };
            let mut corrupt = false;
            if let Sink::Buffer(chunks) = std::mem::replace(&mut st.sink, Sink::Discard) {
                for c in chunks {
                    if let Err(e) = deliver(tx, inflate.as_mut(), c) {
                        tx.fail(e);
                        corrupt = true;
                        break;
                    }
                }
                tx.wake();
            }
            // Done, unless a pause holds decoded input back: the driver
            // ends it once that is through.
            let done = st.remote_done && !held_back(inflate.as_ref());
            if corrupt {
                // The rest would only be decoded to be dropped: the driver
                // resets the stream (or it is already over).
                if done {
                    retire(&mut s, self.id);
                } else {
                    st.discarded = true;
                }
            } else if done {
                match st.failed.take() {
                    Some(e) => tx.fail(e),
                    None => finish(tx, inflate.as_ref()),
                }
                retire(&mut s, self.id);
            } else {
                let driver = s.driver_waker.clone();
                let st = s.streams.get_mut(self.id).expect("stream");
                // Pause / resume / cancel from the consumer now wake the driver.
                if let Some(w) = &driver {
                    st.flow.attach_driver(w);
                }
                st.sink = Sink::Attached {
                    tx: tx.clone(),
                    inflate,
                };
                st.seen = Some(Instant::now());
            }
            done
        };
        if !done {
            // The driver now watches this stream's flow (pause / cancel).
            self.conn.driver.wake();
        }
    }
}

impl Drop for StreamRef {
    fn drop(&mut self) {
        if self.attached {
            return;
        }
        let mut s = self.conn.lock();
        if let Some(st) = s.streams.get_mut(self.id) {
            st.sink = Sink::Discard;
            if st.remote_done {
                retire(&mut s, self.id);
            } else {
                st.discarded = true;
            }
        }
        drop(s);
        self.conn.driver.wake();
    }
}

/// Forget a finished stream. A response may complete before the request
/// body went out (RFC 9113 §8.1): what is left of it is cancelled, so the
/// server does not wait for it.
fn retire(s: &mut State, id: u32) {
    if let Some(st) = s.streams.remove(id) {
        if st.counted {
            s.active = s.active.saturating_sub(1);
        }
        if st.request.is_none() && st.body.is_some() {
            s.reset(id, CANCEL);
        }
    }
    if s.streams.is_empty() {
        s.idle_since = Instant::now();
    }
}

impl State {
    /// Fail every stream (connection error / EOF). Requesters still
    /// awaiting a head read the error there (retryable when their request
    /// was never written).
    fn fail_all(&mut self, err: &NetError) {
        self.error.get_or_insert_with(|| err.clone());
        for id in self.streams.ids(|_, _| true) {
            let retry = self.streams.get(id).is_some_and(|st| st.request.is_some());
            abort(
                self,
                id,
                Failed {
                    err: err.clone(),
                    retry,
                },
            );
        }
        self.opening.clear();
        self.active = 0;
    }

    fn reset(&mut self, id: u32, code: u32) {
        frame_head(&mut self.ctrl, 4, RST_STREAM, 0, id);
        self.ctrl.extend_from_slice(&code.to_be_bytes());
    }

    /// Queue our `GOAWAY`: last stream id 0, as a client accepts no
    /// server-initiated streams.
    fn goaway(&mut self, code: u32) {
        frame_head(&mut self.ctrl, 8, GOAWAY, 0, 0);
        self.ctrl.extend_from_slice(&[0; 4]);
        self.ctrl.extend_from_slice(&code.to_be_bytes());
    }

    fn send_ping(&mut self, now: Instant) {
        self.pings += 1;
        frame_head(&mut self.ctrl, 8, PING, 0, 0);
        self.ctrl.extend_from_slice(&self.pings.to_be_bytes());
        self.ping = Some(now);
    }

    /// The nearest instant the driver must act without I/O: the `PING`
    /// timeout, a stall probe, a stream's idle timeout, the idle expiry.
    fn deadline(&self) -> Option<Instant> {
        let mut at = match self.ping {
            Some(t) => Some(t + probe_wait(self.rtt)),
            None if self.active > 0 => Some(self.last_rx + STALL),
            None => None,
        };
        let mut min = |t: Instant| at = Some(at.map_or(t, |a| a.min(t)));
        if self.streams.is_empty() && !self.closing {
            min(self.idle_since + IDLE_TIMEOUT);
        }
        for (_, st) in self.streams.iter() {
            if let (Some(d), Some(t)) = (st.idle, st.seen) {
                min(t + d);
            }
        }
        at
    }

    /// Act on the deadlines passed at `now`; `Err` = the connection is dead.
    fn expire(&mut self, h2: &H2Conn, now: Instant) -> Result<(), NetError> {
        match self.ping {
            Some(t) if now >= t + probe_wait(self.rtt) => {
                return Err(NetError::timeout(TimeoutPhase::Idle));
            }
            None if self.active > 0 && now >= self.last_rx + STALL => self.send_ping(now),
            _ => {}
        }
        if self.streams.is_empty() && !self.closing && now >= self.idle_since + IDLE_TIMEOUT {
            self.closing = true;
            h2.open.store(false, Ordering::Release);
        }
        let stalled = self
            .streams
            .ids(|_, st| matches!((st.idle, st.seen), (Some(d), Some(t)) if now >= t + d));
        for id in stalled {
            self.reset(id, CANCEL);
            if let Some(st) = self.streams.get(id)
                && let Sink::Attached { tx, .. } = &st.sink
            {
                tx.fail(NetError::timeout(TimeoutPhase::Idle));
            }
            retire(self, id);
        }
        Ok(())
    }

    /// Queue everything writable: control frames, new streams' HEADERS,
    /// request DATA within the send windows, window updates, resets.
    /// `Ok(true)`: more DATA waits for the socket to drain.
    fn write(&mut self, io: &mut Conn) -> Result<bool, NetError> {
        self.resume_held();
        self.reap_cancelled();
        self.write_streams(io)
    }

    /// Bodies whose decode waits for a consumer that resumed: decode on,
    /// and end the ones whose stream already ended.
    fn resume_held(&mut self) {
        let waiting = self.streams.ids(|_, st| {
            matches!(&st.sink, Sink::Attached { inflate, .. } if held_back(inflate.as_ref()))
                && !st.flow.paused.load(Ordering::Acquire)
        });
        for id in waiting {
            let Some(st) = self.streams.get_mut(id) else {
                continue;
            };
            let Sink::Attached { tx, inflate } = &mut st.sink else {
                continue;
            };
            match resume(tx, inflate.as_mut()) {
                Ok(true) if st.remote_done => {
                    finish(tx, inflate.as_ref());
                    retire(self, id);
                }
                Ok(_) => {}
                Err(e) => {
                    tx.fail(e);
                    st.discarded = true;
                }
            }
        }
    }

    /// Streams the requester or consumer gave up on: `RST_STREAM(CANCEL)`.
    fn reap_cancelled(&mut self) {
        let cancelled = self.streams.ids(|_, st| {
            st.discarded
                || (matches!(st.sink, Sink::Attached { .. })
                    && st.flow.cancelled.load(Ordering::Acquire))
        });
        for id in cancelled {
            let Some(st) = self.streams.get_mut(id) else {
                continue;
            };
            if st.request.is_none() && !st.remote_done {
                st.body = None; // the reset ends the upload too
                self.reset(id, CANCEL);
            }
            if let Some(st) = self.streams.get(id)
                && let Sink::Attached { tx, .. } = &st.sink
            {
                tx.fail(NetError::Cancelled);
            }
            self.opening.retain(|&o| o != id);
            retire(self, id);
        }
    }

    /// HEADERS of new streams, request DATA, window updates, control frames,
    /// gathered into one write. DATA goes at most a write window ahead of
    /// the socket (however large the peer's windows), so a body is copied
    /// into records as the socket drains, never whole; `Ok(true)` when
    /// that held DATA back.
    fn write_streams(&mut self, io: &mut Conn) -> Result<bool, NetError> {
        // Control frames (the preface + SETTINGS first of all) lead.
        let mut out = Frames {
            small: std::mem::take(&mut self.ctrl),
            parts: Vec::new(),
        };
        let max = self.peer.max_frame;
        // New streams, up to the peer's concurrency limit (none while a
        // liveness PING is outstanding).
        while self.ping.is_none() && self.active < self.peer.max_concurrent {
            let Some(id) = self.opening.pop_front() else {
                break;
            };
            let Some(st) = self.streams.get_mut(id) else {
                continue;
            };
            let mut block = st.request.take().expect("unsent request");
            let mut flags = if st.body.as_ref().is_none_or(Bytes::is_empty) {
                END_STREAM
            } else {
                0
            };
            let mut kind = HEADERS;
            loop {
                let piece = block.split_to(block.len().min(max));
                if block.is_empty() {
                    flags |= END_HEADERS;
                }
                out.frame(kind, flags, id, piece);
                if block.is_empty() {
                    break;
                }
                (kind, flags) = (CONTINUATION, 0);
            }
            st.counted = true;
            self.active += 1;
            self.written = id;
        }
        let mut now = None;
        let mut budget = WRITE_WINDOW.saturating_sub(io.pending_write());
        let mut held = false;
        // Request bodies within the windows.
        for (id, st) in self.streams.iter_mut() {
            if st.request.is_some() {
                continue;
            }
            while let Some(body) = st.body.as_mut().filter(|b| !b.is_empty()) {
                if budget == 0 {
                    held = true;
                    break;
                }
                let room = st.send_window.min(self.send_window).min(max as i64);
                if room <= 0 {
                    break;
                }
                let n = (room as usize).min(body.len()).min(budget);
                budget -= n;
                let chunk = body.split_to(n);
                st.send_window -= n as i64;
                self.send_window -= n as i64;
                let end = if body.is_empty() { END_STREAM } else { 0 };
                out.frame(DATA, end, *id, chunk);
            }
            if st.body.as_ref().is_some_and(Bytes::is_empty) {
                st.body = None;
            }
            // Re-grant receive window while the consumer keeps up (not
            // while DATA is only buffered: that is bounded by the window).
            let paused = st.flow.paused.load(Ordering::Acquire);
            // A paused body is not idle: its clock restarts on resume.
            if paused {
                st.seen = None;
            } else if st.seen.is_none() && matches!(st.sink, Sink::Attached { .. }) {
                st.seen = Some(*now.get_or_insert_with(Instant::now));
            }
            // Nor while decoded input waits for the consumer: the window
            // bounds the compressed bytes held.
            if !paused
                && st.unacked >= STREAM_WINDOW / 4
                && !st.remote_done
                && match &st.sink {
                    Sink::Buffer(_) => false,
                    Sink::Attached { inflate, .. } => !held_back(inflate.as_ref()),
                    Sink::Discard => true,
                }
            {
                frame_head(&mut out.small, 4, WINDOW_UPDATE, 0, *id);
                out.small.extend_from_slice(&st.unacked.to_be_bytes());
                st.unacked = 0;
            }
        }
        if self.conn_unacked >= CONN_WINDOW / 4 {
            frame_head(&mut out.small, 4, WINDOW_UPDATE, 0, 0);
            out.small
                .extend_from_slice(&self.conn_unacked.to_be_bytes());
            self.conn_unacked = 0;
        }
        let r = out.queue(io);
        // Keep the control buffer's capacity for the next round.
        out.small.clear();
        self.ctrl = out.small;
        r.map(|()| held)
    }
}

/// Header block being assembled across CONTINUATION frames.
struct Partial {
    stream: u32,
    end_stream: bool,
    block: Vec<u8>,
}

/// The connection's reader-side state (driver only).
struct Reader {
    hpack: hpack::Decoder,
    /// The server's connection preface (a SETTINGS frame) arrived.
    preface: bool,
    partial: Option<Partial>,
    /// Streams given DATA by this batch of frames: their consumers are
    /// woken once, after it (one wake per receive, not per frame).
    fed: Vec<u32>,
}

/// Process every complete frame in `io.rx`, then wake the consumers that
/// got DATA.
fn read_frames(h2: &H2Conn, io: &mut Conn, r: &mut Reader) -> Result<(), (u32, NetError)> {
    let res = parse_frames(h2, io, r);
    if !r.fed.is_empty() {
        let s = h2.lock();
        for id in r.fed.drain(..) {
            if let Some(Sink::Attached { tx, .. }) = s.streams.get(id).map(|st| &st.sink) {
                tx.wake();
            }
        }
    }
    res
}

fn parse_frames(h2: &H2Conn, io: &mut Conn, r: &mut Reader) -> Result<(), (u32, NetError)> {
    let now = Instant::now();
    loop {
        let Some(fh) = parse_frame_head(&io.rx) else {
            return Ok(());
        };
        if fh.len > MAX_FRAME {
            return Err((
                FRAME_SIZE_ERROR,
                h2_error(FRAME_SIZE_ERROR, "frame too large"),
            ));
        }
        if io.rx.len() < 9 + fh.len {
            io.rx.reserve(9 + fh.len - io.rx.len());
            return Ok(());
        }
        io.rx.advance(9);
        let payload = io.rx.split_to(fh.len).freeze();
        let mut s = h2.lock();
        s.last_rx = now;
        frame(h2, &mut s, r, fh, &payload, now)?;
    }
}

fn conn_err(code: u32, what: &str) -> (u32, NetError) {
    (code, h2_error(code, what))
}

#[expect(clippy::too_many_lines, reason = "one match over the frame types")]
fn frame(
    h2: &H2Conn,
    s: &mut State,
    r: &mut Reader,
    fh: FrameHead,
    p: &Bytes,
    now: Instant,
) -> Result<(), (u32, NetError)> {
    if let Some(part) = &mut r.partial {
        if fh.kind != CONTINUATION || fh.stream != part.stream {
            return Err(conn_err(PROTOCOL_ERROR, "expected CONTINUATION"));
        }
        part.block.extend_from_slice(p);
        if part.block.len() > MAX_HEADER_LIST * 2 {
            return Err(conn_err(PROTOCOL_ERROR, "header block too large"));
        }
        if fh.flags & END_HEADERS != 0 {
            let part = r.partial.take().expect("partial");
            let flags = if part.end_stream { END_STREAM } else { 0 };
            return headers(s, r, part.stream, flags, &part.block);
        }
        return Ok(());
    }
    // RFC 9113 §3.4: the server's preface is a SETTINGS frame.
    if !std::mem::replace(&mut r.preface, true) && (fh.kind != SETTINGS || fh.flags & ACK != 0) {
        return Err(conn_err(PROTOCOL_ERROR, "server preface is not SETTINGS"));
    }
    // A stream we never opened (above the last HEADERS written, or
    // server-initiated with push off) is idle: nothing but PRIORITY may
    // arrive on it (RFC 9113 §5.1).
    if fh.stream != 0
        && matches!(fh.kind, DATA | HEADERS | RST_STREAM | WINDOW_UPDATE)
        && (fh.stream.is_multiple_of(2) || fh.stream > s.written)
    {
        return Err(conn_err(PROTOCOL_ERROR, "frame on a stream that was never opened"));
    }
    match fh.kind {
        DATA => {
            if fh.stream == 0 {
                return Err(conn_err(PROTOCOL_ERROR, "DATA on stream 0"));
            }
            s.conn_unacked += fh.len as u32;
            if s.conn_unacked > CONN_WINDOW {
                return Err(conn_err(FLOW_CONTROL_ERROR, "connection window exceeded"));
            }
            let range = unpad(DATA, fh.flags, p).map_err(|c| conn_err(c, "bad padding"))?;
            let id = fh.stream;
            let Some(st) = s.streams.get_mut(id).filter(|st| !st.remote_done) else {
                return Ok(()); // closed / reset: window accounted above
            };
            st.unacked += fh.len as u32;
            if i64::from(st.unacked) > i64::from(STREAM_WINDOW) {
                s.reset(id, FLOW_CONTROL_ERROR);
                let err = h2_error(FLOW_CONTROL_ERROR, "stream window exceeded");
                abort(s, id, Failed { err, retry: false });
                return Ok(());
            }
            let data = p.slice(range);
            // DATA must follow the final head and match its content-length.
            let left = st.remaining.map(|n| n.checked_sub(data.len() as u64));
            if matches!(st.head, HeadSlot::Pending(_)) || left == Some(None) {
                let what = "response DATA before its head or beyond its content-length";
                malformed(s, id, h2_error(PROTOCOL_ERROR, what));
                return Ok(());
            }
            st.remaining = left.flatten();
            if let Some(t) = &mut st.seen {
                *t = now;
            }
            if !data.is_empty() {
                match &mut st.sink {
                    Sink::Buffer(v) => v.push(data),
                    Sink::Attached { tx, inflate } => {
                        if let Err(e) = deliver(tx, inflate.as_mut(), data) {
                            tx.fail(e);
                            st.discarded = true;
                        } else if r.fed.last() != Some(&id) {
                            r.fed.push(id);
                        }
                    }
                    Sink::Discard => {}
                }
            }
            if fh.flags & END_STREAM != 0 {
                end_of_stream(s, fh.stream);
            }
        }
        HEADERS => {
            if fh.stream == 0 {
                return Err(conn_err(PROTOCOL_ERROR, "HEADERS on stream 0"));
            }
            let range = unpad(HEADERS, fh.flags, p).map_err(|c| conn_err(c, "bad padding"))?;
            let end_stream = fh.flags & END_STREAM != 0;
            if fh.flags & END_HEADERS == 0 {
                r.partial = Some(Partial {
                    stream: fh.stream,
                    end_stream,
                    block: p[range].to_vec(),
                });
                return Ok(());
            }
            return headers(s, r, fh.stream, fh.flags, &p[range]);
        }
        RST_STREAM => {
            if fh.stream == 0 {
                return Err(conn_err(PROTOCOL_ERROR, "RST_STREAM on stream 0"));
            }
            if p.len() != 4 {
                return Err(conn_err(FRAME_SIZE_ERROR, "RST_STREAM size"));
            }
            let code = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
            // NO_ERROR after a complete response is just the server's cleanup.
            let complete = s.streams.get(fh.stream).is_some_and(|st| st.remote_done);
            if !(complete && code == NO_ERROR) {
                s.h1_required |= code == HTTP_1_1_REQUIRED;
                let err = h2_error(code, "stream reset by the server");
                abort(
                    s,
                    fh.stream,
                    Failed {
                        err,
                        retry: matches!(code, REFUSED_STREAM | HTTP_1_1_REQUIRED),
                    },
                );
            }
        }
        SETTINGS => {
            if fh.stream != 0 {
                return Err(conn_err(PROTOCOL_ERROR, "SETTINGS on a stream"));
            }
            if fh.flags & ACK != 0 {
                if !p.is_empty() {
                    return Err(conn_err(FRAME_SIZE_ERROR, "SETTINGS ACK with a payload"));
                }
                if let Some(t) = s.settings_sent.take() {
                    s.rtt = Some(now.saturating_duration_since(t));
                }
            } else {
                let delta =
                    apply_settings(&mut s.peer, p).map_err(|c| conn_err(c, "bad SETTINGS"))?;
                for (_, st) in s.streams.iter_mut() {
                    st.send_window += delta;
                    if st.send_window > MAX_WINDOW {
                        return Err(conn_err(FLOW_CONTROL_ERROR, "window overflow"));
                    }
                }
                frame_head(&mut s.ctrl, 0, SETTINGS, ACK, 0);
            }
        }
        PUSH_PROMISE => return Err(conn_err(PROTOCOL_ERROR, "PUSH_PROMISE with push disabled")),
        PING => {
            if p.len() != 8 {
                return Err(conn_err(FRAME_SIZE_ERROR, "PING size"));
            }
            if fh.stream != 0 {
                return Err(conn_err(PROTOCOL_ERROR, "PING on a stream"));
            }
            if fh.flags & ACK == 0 {
                frame_head(&mut s.ctrl, 8, PING, ACK, 0);
                s.ctrl.extend_from_slice(p);
            } else if p[..] == s.pings.to_be_bytes()
                && let Some(t) = s.ping.take()
            {
                // Alive: release the streams held for it.
                s.rtt = Some(now.saturating_duration_since(t));
            }
        }
        GOAWAY => {
            if p.len() < 8 {
                return Err(conn_err(FRAME_SIZE_ERROR, "GOAWAY size"));
            }
            let last = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff;
            s.goaway = true;
            // The socket goes once the streams it may still answer finish.
            s.closing = true;
            h2.open.store(false, Ordering::Release);
            // Above `last`: not processed. Not yet written: never will be
            // here (whatever id it was given).
            for id in s.streams.ids(|id, st| id > last || st.request.is_some()) {
                refuse(s, id);
            }
        }
        WINDOW_UPDATE => {
            if p.len() != 4 {
                return Err(conn_err(FRAME_SIZE_ERROR, "WINDOW_UPDATE size"));
            }
            let inc = i64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x7fff_ffff);
            if fh.stream == 0 {
                if inc == 0 {
                    return Err(conn_err(PROTOCOL_ERROR, "zero WINDOW_UPDATE"));
                }
                s.send_window += inc;
                if s.send_window > MAX_WINDOW {
                    return Err(conn_err(FLOW_CONTROL_ERROR, "window overflow"));
                }
            } else if let Some(st) = s.streams.get_mut(fh.stream) {
                st.send_window += inc;
                if inc == 0 || st.send_window > MAX_WINDOW {
                    let id = fh.stream;
                    s.reset(
                        id,
                        if inc == 0 {
                            PROTOCOL_ERROR
                        } else {
                            FLOW_CONTROL_ERROR
                        },
                    );
                    let err = h2_error(FLOW_CONTROL_ERROR, "bad WINDOW_UPDATE");
                    abort(s, id, Failed { err, retry: false });
                }
            }
        }
        CONTINUATION => return Err(conn_err(PROTOCOL_ERROR, "CONTINUATION without HEADERS")),
        _ => {} // unknown frame types are ignored (RFC 9113 §4.1)
    }
    Ok(())
}

/// A refused / unprocessed stream: its request may be retried elsewhere.
fn refuse(s: &mut State, id: u32) {
    let err = NetError::Protocol("HTTP/2 GOAWAY before the request was processed".into());
    abort(s, id, Failed { err, retry: true });
}

/// End stream `id` with `err`, keeping what the requester has not seen:
/// an unread head becomes the error (`retry` = safe to replay); a head
/// read but not yet attached keeps its buffered DATA and fails after it;
/// an attached body fails now. A complete response is left intact.
fn abort(s: &mut State, id: u32, e: Failed) {
    let Failed { err, retry } = e;
    let Some(st) = s.streams.get_mut(id) else {
        return;
    };
    if std::mem::take(&mut st.counted) {
        s.active = s.active.saturating_sub(1);
    }
    s.opening.retain(|&o| o != id);
    let st = s.streams.get_mut(id).expect("stream");
    st.request = None;
    st.body = None;
    match &mut st.head {
        HeadSlot::Pending(w) => {
            let w = w.take();
            st.head = HeadSlot::Ready(Err(Failed { err, retry }));
            st.remote_done = true;
            st.sink = Sink::Discard;
            if let Some(w) = w {
                w.wake();
            }
            return;
        }
        HeadSlot::Ready(_) | HeadSlot::Taken => {}
    }
    if st.remote_done {
        return;
    }
    st.remote_done = true;
    match &st.sink {
        Sink::Buffer(_) => st.failed = Some(err),
        Sink::Attached { tx, .. } => {
            tx.fail(err);
            retire(s, id);
        }
        Sink::Discard => retire(s, id),
    }
}

fn headers(
    s: &mut State,
    r: &mut Reader,
    id: u32,
    flags: u8,
    block: &[u8],
) -> Result<(), (u32, NetError)> {
    let end_stream = flags & END_STREAM != 0;
    // Decoded even for unknown streams: the table must stay in sync.
    let decoded = r
        .hpack
        .decode(block, MAX_HEADER_LIST)
        .map_err(|e| (COMPRESSION_ERROR, e))?;
    let Some(st) = s.streams.get_mut(id) else {
        return Ok(());
    };
    let decoded = match decoded {
        Ok(b) => b,
        Err(e) => {
            malformed(s, id, e);
            return Ok(());
        }
    };
    if let HeadSlot::Pending(w) = &mut st.head {
        match decoded.status {
            // Interim (100 / 103): wait for the final head. HTTP/2 has no 101.
            Some(100 | 102..=199) if !end_stream => return Ok(()),
            Some(status @ 200..) => {
                let Ok(remaining) =
                    super::h1::announced_len(st.remaining, status, &decoded.headers)
                else {
                    malformed(s, id, h2_error(PROTOCOL_ERROR, "bad content-length"));
                    return Ok(());
                };
                let w = w.take();
                st.remaining = remaining;
                st.head = HeadSlot::Ready(Ok(decoded));
                if let Some(w) = w {
                    w.wake();
                }
            }
            _ => {
                let what = "response without a final :status";
                malformed(s, id, h2_error(PROTOCOL_ERROR, what));
                return Ok(());
            }
        }
    } else if !end_stream {
        return Err(conn_err(PROTOCOL_ERROR, "trailers without END_STREAM"));
    } else if decoded.status.is_some() {
        // RFC 9113 §8.1: trailers carry no pseudo-header fields.
        malformed(s, id, h2_error(PROTOCOL_ERROR, "pseudo-header in trailers"));
        return Ok(());
    }
    if end_stream {
        end_of_stream(s, id);
    }
    Ok(())
}

/// A malformed response (RFC 9113 §8.1.1): reset the stream and fail it.
fn malformed(s: &mut State, id: u32, err: NetError) {
    s.reset(id, PROTOCOL_ERROR);
    abort(s, id, Failed { err, retry: false });
}

fn end_of_stream(s: &mut State, id: u32) {
    let Some(st) = s.streams.get_mut(id) else {
        return;
    };
    if st.remaining.is_some_and(|n| n > 0) {
        let what = "response body shorter than its content-length";
        malformed(s, id, h2_error(PROTOCOL_ERROR, what));
        return;
    }
    st.remote_done = true;
    match &st.sink {
        // Decoded input waits for the consumer: ended by `resume_held`.
        Sink::Attached { inflate, .. } if held_back(inflate.as_ref()) => {}
        Sink::Attached { tx, inflate } => {
            finish(tx, inflate.as_ref());
            retire(s, id);
        }
        Sink::Discard if !matches!(st.head, HeadSlot::Pending(_)) => retire(s, id),
        _ => {} // buffered or head unread: `attach` / drop retires it
    }
}

/// The connection's driver: writes, reads, dispatches; ends on error, EOF
/// or a finished graceful close.
async fn drive(h2: Arc<H2Conn>, mut io: Conn) {
    let mut reader = Reader {
        hpack: hpack::Decoder::new(HEADER_TABLE),
        preface: false,
        partial: None,
        fed: Vec::new(),
    };
    // Armed only while a deadline exists (see `State::deadline`).
    let mut timer = Timer::default();
    let mut change = crate::network::OnChange::default();
    let end = poll_fn(|cx| {
        h2.driver.register(cx.waker());
        change.register(cx);
        loop {
            let next;
            let held;
            {
                let mut s = h2.lock();
                if !s.closing && h2.network != crate::network::current() {
                    // Another network: streams in flight finish, then GOAWAY.
                    s.closing = true;
                    h2.open.store(false, Ordering::Release);
                }
                if !s
                    .driver_waker
                    .as_ref()
                    .is_some_and(|w| w.will_wake(cx.waker()))
                {
                    s.driver_waker = Some(cx.waker().clone());
                }
                if s.closing && s.streams.is_empty() {
                    s.goaway(NO_ERROR);
                    let _ = s.write(&mut io);
                    return Poll::Ready(None);
                }
                held = match s.write(&mut io) {
                    Ok(held) => held,
                    Err(e) => return Poll::Ready(Some(e)),
                };
                next = s.deadline();
            }
            if io.pending_write() > 0 {
                match io.poll_flush(cx) {
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(e.into())),
                    // Drained at once: the next window of DATA.
                    Poll::Ready(Ok(())) if held => continue,
                    _ => {}
                }
            }
            // Replies (PING / SETTINGS ACKs) backed up behind a peer that
            // does not read them: stop reading, so TCP pushes back on it.
            // DATA alone never gets here (a write window ahead at most);
            // the flush wakes us.
            let fill = if io.pending_write() > MAX_BACKLOG {
                Poll::Pending
            } else {
                io.poll_fill(cx)
            };
            match fill {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Some(NetError::Protocol(
                        "HTTP/2 connection closed by the server".into(),
                    )));
                }
                Poll::Ready(Ok(_)) => {
                    if let Err((code, e)) = read_frames(&h2, &mut io, &mut reader) {
                        let mut s = h2.lock();
                        s.goaway(code);
                        let _ = s.write(&mut io);
                        return Poll::Ready(Some(e));
                    }
                    continue;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Some(e.into())),
                Poll::Pending => {}
            }
            let Some(at) = next else {
                timer = Timer::default();
                return Poll::Pending;
            };
            timer.reset(at);
            if !timer.poll_expired(cx) {
                return Poll::Pending;
            }
            if let Err(e) = h2.lock().expire(&h2, Instant::now()) {
                return Poll::Ready(Some(e));
            }
        }
    })
    .await;
    h2.open.store(false, Ordering::Release);
    let err = end.unwrap_or_else(|| NetError::Protocol("HTTP/2 connection closed".into()));
    h2.lock().fail_all(&err);
    io.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn gathered_frames_in_order() {
        let mut f = Frames::default();
        f.small.extend_from_slice(b"ctrl");
        f.frame(HEADERS, END_HEADERS, 1, Bytes::from_static(b"block"));
        f.frame(DATA, 0, 1, Bytes::new());
        f.frame(DATA, END_STREAM, 1, Bytes::from_static(b"body"));
        f.small.extend_from_slice(b"tail");
        let mut want = b"ctrl".to_vec();
        frame_head(&mut want, 5, HEADERS, END_HEADERS, 1);
        want.extend_from_slice(b"block");
        frame_head(&mut want, 0, DATA, 0, 1);
        frame_head(&mut want, 4, DATA, END_STREAM, 1);
        want.extend_from_slice(b"body");
        want.extend_from_slice(b"tail");
        for step in [1, 3, 7, want.len()] {
            let mut got = vec![0; want.len()];
            let mut cursor = (0, 0);
            for dst in got.chunks_mut(step) {
                f.fill(&mut cursor, dst);
            }
            assert_eq!(got, want, "step {step}");
        }
    }

    fn get(url: &str) -> Prepared {
        let uri: http::Uri = url.parse().expect("uri");
        Prepared {
            method: http::Method::GET,
            url: url.into(),
            uri,
            headers: http::HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts::default().into(),
            use_cookies: false,
            decompress: false,
            h3: false,
        }
    }

    fn reader() -> Reader {
        Reader {
            hpack: hpack::Decoder::new(HEADER_TABLE),
            preface: true,
            partial: None,
            fed: Vec::new(),
        }
    }

    /// Feed the driver one frame.
    fn feed(
        h2: &H2Conn,
        r: &mut Reader,
        (kind, flags, stream): (u8, u8, u32),
        payload: &[u8],
    ) -> Result<(), u32> {
        let head = FrameHead {
            len: payload.len(),
            kind,
            flags,
            stream,
        };
        let p = Bytes::copy_from_slice(payload);
        let mut s = h2.lock();
        frame(h2, &mut s, r, head, &p, Instant::now()).map_err(|e| e.0)
    }

    fn poll_head(stream: &StreamRef) -> Poll<Result<Block, Failed>> {
        stream.poll_head(&Context::from_waker(Waker::noop()))
    }

    /// The last control frame queued is `RST_STREAM(code)` on `id`.
    fn was_reset(h2: &H2Conn, id: u32, code: u32) -> bool {
        let mut rst = Vec::new();
        frame_head(&mut rst, 4, RST_STREAM, 0, id);
        rst.extend_from_slice(&code.to_be_bytes());
        h2.lock().ctrl.ends_with(&rst)
    }

    /// `:status 200` (static index 8) with `content-length: len`.
    fn ok_with_length(len: &str) -> Vec<u8> {
        let mut b = vec![0x88, 0x0f, 0x0d, len.len() as u8];
        b.extend_from_slice(len.as_bytes());
        b
    }

    /// DATA is counted against `content-length` (RFC 9113 §8.1.1): a body
    /// that ends short or runs long resets the stream with
    /// `PROTOCOL_ERROR` and fails it; HEAD responses carry no DATA.
    #[test]
    fn data_must_match_content_length() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let headers = (HEADERS, END_HEADERS, 1);
        // Ends short: the body fails after the DATA that came.
        let short = opened(&h2, &get("https://a/"), &flow);
        feed(&h2, &mut r, headers, &ok_with_length("5")).expect("head");
        assert!(matches!(poll_head(&short), Poll::Ready(Ok(_))));
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        short.attach(&tx, None);
        feed(&h2, &mut r, (DATA, END_STREAM, 1), b"abc").expect("no connection error");
        assert!(was_reset(&h2, 1, PROTOCOL_ERROR));
        assert_eq!(
            rt::run(body.next_chunk()),
            Some(Ok(Bytes::from_static(b"abc")))
        );
        assert!(matches!(rt::run(body.next_chunk()), Some(Err(_))));
        // Runs long, before the body is attached: nothing of it is kept.
        let long = opened(&h2, &get("https://a/"), &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 3), &ok_with_length("2")).expect("head");
        assert!(matches!(poll_head(&long), Poll::Ready(Ok(_))));
        feed(&h2, &mut r, (DATA, 0, 3), b"abc").expect("no connection error");
        assert!(was_reset(&h2, 3, PROTOCOL_ERROR));
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        long.attach(&tx, None);
        assert!(matches!(rt::run(body.next_chunk()), Some(Err(_))));
        // HEADERS ending the stream despite content-length 5.
        let empty = opened(&h2, &get("https://a/"), &flow);
        let flags = END_HEADERS | END_STREAM;
        feed(&h2, &mut r, (HEADERS, flags, 5), &ok_with_length("5")).expect("head");
        assert!(was_reset(&h2, 5, PROTOCOL_ERROR));
        drop(empty);
        // HEAD: content-length describes the resource, DATA is an error.
        let mut head_req = get("https://a/");
        head_req.method = http::Method::HEAD;
        let head = opened(&h2, &head_req, &flow);
        let before = h2.lock().ctrl.len();
        feed(&h2, &mut r, (HEADERS, flags, 7), &ok_with_length("5")).expect("head");
        assert_eq!(h2.lock().ctrl.len(), before, "a complete HEAD response");
        assert!(matches!(poll_head(&head), Poll::Ready(Ok(_))));
        let head = opened(&h2, &head_req, &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 9), &ok_with_length("5")).expect("head");
        feed(&h2, &mut r, (DATA, END_STREAM, 9), b"x").expect("no connection error");
        assert!(was_reset(&h2, 9, PROTOCOL_ERROR));
        drop(head);
        assert!(
            h2.is_open() && h2.lock().error.is_none(),
            "the connection lives on"
        );
    }

    /// Open `req` and record its HEADERS as written (what the driver
    /// does): the peer may answer on it.
    fn opened(h2: &Arc<H2Conn>, req: &Prepared, flow: &Arc<Flow>) -> StreamRef {
        let stream = h2.open(req, "a", flow).expect("open");
        let id = h2.lock().next_id - 2;
        written(h2, id);
        stream
    }

    /// The driver wrote `id`'s HEADERS (what `write_streams` records).
    fn written(h2: &H2Conn, id: u32) {
        let mut s = h2.lock();
        s.opening.retain(|&o| o != id);
        s.active += 1;
        s.written = s.written.max(id);
        let st = s.streams.get_mut(id).expect("stream");
        st.request = None;
        st.counted = true;
    }

    /// A stream ended by the peer's protocol violation frees its
    /// concurrency slot like any other (one path removes streams); GOAWAY
    /// hands back every request not yet written, whatever its id, and the
    /// connection goes once the rest finish; the connection window is
    /// enforced across streams.
    #[test]
    fn violations_and_goaway_retire_streams() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let flood = h2.open(&get("https://a/"), "a", &flow).expect("open");
        written(&h2, 1);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        let chunk = vec![0; MAX_FRAME];
        for _ in 0..=STREAM_WINDOW as usize / MAX_FRAME {
            feed(&h2, &mut r, (DATA, 0, 1), &chunk).expect("a stream error");
        }
        assert!(was_reset(&h2, 1, FLOW_CONTROL_ERROR));
        assert_eq!(h2.lock().active, 0, "slot freed");
        assert!(
            matches!(poll_head(&flood), Poll::Ready(Ok(_))),
            "the head stays readable"
        );
        drop(flood);
        let bad = h2.open(&get("https://a/"), "a", &flow).expect("open");
        written(&h2, 3);
        feed(&h2, &mut r, (WINDOW_UPDATE, 0, 3), &[0; 4]).expect("a stream error");
        assert_eq!(h2.lock().active, 0, "slot freed");
        assert!(matches!(
            poll_head(&bad),
            Poll::Ready(Err(Failed { retry: false, .. }))
        ));
        drop(bad);

        let sent = h2.open(&get("https://a/"), "a", &flow).expect("open");
        let unsent = h2.open(&get("https://a/"), "a", &flow).expect("open");
        written(&h2, 5);
        let mut goaway = 7u32.to_be_bytes().to_vec(); // above both
        goaway.extend_from_slice(&NO_ERROR.to_be_bytes());
        feed(&h2, &mut r, (GOAWAY, 0, 0), &goaway).expect("goaway");
        assert!(
            matches!(
                poll_head(&unsent),
                Poll::Ready(Err(Failed { retry: true, .. }))
            ),
            "never written"
        );
        assert!(poll_head(&sent).is_pending(), "may still be answered");
        assert!(h2.lock().closing && !h2.is_open(), "goes once drained");
        assert!(
            h2.open(&get("https://a/"), "a", &flow).is_err(),
            "no new streams"
        );

        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        // Streams long closed: every id was written once.
        h2.lock().written = MAX_STREAM_ID;
        let mut overflow = Ok(());
        for i in 0..=CONN_WINDOW as usize / MAX_FRAME {
            // Streams long closed: no stream window, the connection's counts.
            overflow = feed(&h2, &mut r, (DATA, 0, 2 * i as u32 + 1), &chunk);
            if overflow.is_err() {
                break;
            }
        }
        assert_eq!(overflow, Err(FLOW_CONTROL_ERROR));
    }

    /// A response complete while the request body is still held back by
    /// the send window: the stream retires and the rest of the upload is
    /// cancelled rather than left open on the server.
    #[test]
    fn early_response_cancels_the_rest_of_the_upload() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let mut req = get("https://a/");
        req.method = http::Method::POST;
        req.body = Some(Bytes::from(vec![0; 100_000]));
        let stream = opened(&h2, &req, &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS | END_STREAM, 1), &[0x88]).expect("head");
        assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
        let (tx, _body) = crate::reactor::BodyStream::pair();
        stream.attach(&tx, None);
        assert!(was_reset(&h2, 1, CANCEL), "upload cancelled");
        assert!(h2.lock().streams.is_empty() && h2.lock().active == 0);
    }

    /// A corrupt compressed body fails at once and its stream is given up
    /// (the driver resets it), so the rest is not downloaded to be dropped.
    #[test]
    fn corrupt_compressed_body_stops_the_stream() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let stream = opened(&h2, &get("https://a/"), &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
        feed(&h2, &mut r, (DATA, 0, 1), b"not gzip at all").expect("buffered");
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        stream.attach(&tx, Some(Inflate::new(super::super::inflate::Coding::Gzip)));
        assert!(matches!(rt::run(body.next_chunk()), Some(Err(_))));
        assert!(
            h2.lock().streams.get(1).is_some_and(|st| st.discarded),
            "given up"
        );
        h2.lock().reap_cancelled();
        assert!(was_reset(&h2, 1, CANCEL));
        assert!(h2.lock().streams.is_empty());
    }

    /// A compressed response that ends while its decode is held for a
    /// paused consumer is not finished early: the stream stays until the
    /// driver's resume has delivered everything, then ends cleanly.
    #[test]
    fn a_held_decode_ends_the_body_once_through() {
        use super::super::inflate::{Coding, tests::drain, tests::zeros};
        const OUT: usize = 4 << 20;
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let stream = opened(&h2, &get("https://a/"), &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        stream.attach(&tx, Some(Inflate::new(Coding::Deflate)));
        feed(&h2, &mut r, (DATA, END_STREAM, 1), &zeros(OUT)).expect("data");
        assert!(h2.lock().streams.get(1).is_some(), "held: not ended yet");
        let mut total = drain(&mut body);
        while h2.lock().streams.get(1).is_some() {
            h2.lock().resume_held();
            total += drain(&mut body);
        }
        assert_eq!(total, OUT);
        assert!(rt::run(body.next_chunk()).is_none(), "ended cleanly");
    }

    /// A malformed response head (here a duplicate `:status`, a 101, an
    /// uppercase name) resets only its stream; the whole block is decoded,
    /// so entries it added to the HPACK table serve the next stream.
    #[test]
    fn malformed_head_resets_only_its_stream() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        for (id, block) in [
            // :status 200 twice, then `x: y` with incremental indexing.
            (1, &[0x88, 0x88, 0x40, 0x01, b'x', 0x01, b'y'][..]),
            // :status 101 (literal, name index 8).
            (3, &[0x08, 0x03, b'1', b'0', b'1']),
            // :status 200, `X: y`.
            (5, &[0x88, 0x00, 0x01, b'X', 0x01, b'y']),
        ] {
            let bad = opened(&h2, &get("https://a/"), &flow);
            feed(&h2, &mut r, (HEADERS, END_HEADERS, id), block).expect("a stream error");
            assert!(was_reset(&h2, id, PROTOCOL_ERROR), "stream {id}");
            assert!(matches!(poll_head(&bad), Poll::Ready(Err(_))));
        }
        let good = opened(&h2, &get("https://a/"), &flow);
        // :status 200, dynamic entry 62 (`x: y`).
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 7), &[0x88, 0xbe]).expect("head");
        let Poll::Ready(Ok(b)) = poll_head(&good) else {
            panic!("head");
        };
        assert_eq!(b.headers["x"], "y");
        assert!(
            h2.is_open() && h2.lock().error.is_none(),
            "the connection lives on"
        );
        // A real HPACK error is still a connection error.
        let _next = opened(&h2, &get("https://a/"), &flow);
        let e = feed(&h2, &mut r, (HEADERS, END_HEADERS, 9), &[0x80]);
        assert_eq!(e, Err(COMPRESSION_ERROR));
    }

    /// The server's first frame must be a SETTINGS that is not an ACK
    /// (RFC 9113 §3.4).
    #[test]
    fn server_preface_must_be_settings() {
        let h2 = H2Conn::new(crate::network::current());
        let fresh = || Reader {
            preface: false,
            ..reader()
        };
        assert_eq!(feed(&h2, &mut fresh(), (PING, 0, 0), &[0; 8]), Err(PROTOCOL_ERROR));
        assert_eq!(feed(&h2, &mut fresh(), (SETTINGS, ACK, 0), &[]), Err(PROTOCOL_ERROR));
        let mut r = fresh();
        assert_eq!(feed(&h2, &mut r, (SETTINGS, 0, 0), &[]), Ok(()));
        assert_eq!(feed(&h2, &mut r, (PING, 0, 0), &[0; 8]), Ok(()));
    }

    /// Frames on a stream whose HEADERS were never written, or on a
    /// server-initiated one (push is off), are connection errors; PRIORITY
    /// may name any stream (RFC 9113 §5.1).
    #[test]
    fn frames_on_unopened_streams_are_connection_errors() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let _queued = h2.open(&get("https://a/"), "a", &flow).expect("open");
        for (kind, payload) in [
            (HEADERS, &[0x88][..]),
            (DATA, b"x"),
            (RST_STREAM, &[0, 0, 0, 8]),
            (WINDOW_UPDATE, &[0, 0, 0, 1]),
        ] {
            let e = feed(&h2, &mut r, (kind, END_HEADERS, 1), payload);
            assert_eq!(e, Err(PROTOCOL_ERROR), "frame type {kind}");
        }
        written(&h2, 1);
        assert_eq!(feed(&h2, &mut r, (WINDOW_UPDATE, 0, 1), &[0, 0, 0, 1]), Ok(()));
        let e = feed(&h2, &mut r, (WINDOW_UPDATE, 0, 2), &[0, 0, 0, 1]);
        assert_eq!(e, Err(PROTOCOL_ERROR), "server-initiated");
        assert_eq!(feed(&h2, &mut r, (0x2, 0, 9), &[0, 0, 0, 1, 16]), Ok(()), "PRIORITY");
    }

    /// Each probe carries its own payload: a late ACK of an earlier one
    /// does not clear the current probe.
    #[test]
    fn a_probe_is_cleared_only_by_its_own_ack() {
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let t0 = Instant::now();
        {
            let mut s = h2.lock();
            s.send_ping(t0);
            s.ping = None;
            s.send_ping(t0);
        }
        feed(&h2, &mut r, (PING, ACK, 0), &1u64.to_be_bytes()).expect("stale ACK");
        assert_eq!(h2.lock().ping, Some(t0), "still waiting for its own");
        feed(&h2, &mut r, (PING, ACK, 0), &2u64.to_be_bytes()).expect("ACK");
        assert_eq!(h2.lock().ping, None);
    }

    /// Trailers carry no pseudo-header fields: one that does is a
    /// malformed response, reset like a malformed head.
    #[test]
    fn trailers_with_a_pseudo_header_reset_the_stream() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let _stream = opened(&h2, &get("https://a/"), &flow);
        feed(&h2, &mut r, (HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
        let trailers = (HEADERS, END_HEADERS | END_STREAM, 1);
        feed(&h2, &mut r, trailers, &[0x88]).expect("a stream error");
        assert!(was_reset(&h2, 1, PROTOCOL_ERROR));
    }

    /// SETTINGS that push a stream window past 2^31-1, `RST_STREAM` on
    /// stream 0 and a SETTINGS ACK with a payload are connection errors.
    #[test]
    fn control_frame_rules() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let mut r = reader();
        let _stream = h2.open(&get("https://a/"), "a", &flow).expect("open");
        h2.lock().streams.get_mut(1).expect("stream").send_window = MAX_WINDOW;
        let mut window = 4u16.to_be_bytes().to_vec();
        window.extend_from_slice(&65_536u32.to_be_bytes());
        assert_eq!(
            feed(&h2, &mut r, (SETTINGS, 0, 0), &window),
            Err(FLOW_CONTROL_ERROR)
        );
        assert_eq!(
            feed(&h2, &mut r, (RST_STREAM, 0, 0), &[0; 4]),
            Err(PROTOCOL_ERROR)
        );
        assert_eq!(
            feed(&h2, &mut r, (SETTINGS, ACK, 0), &[0; 6]),
            Err(FRAME_SIZE_ERROR)
        );
        let mut s = h2.lock();
        s.goaway(NO_ERROR);
        assert!(
            s.ctrl
                .ends_with(&[0, 0, 8, GOAWAY, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        );
    }

    /// Response DATA buffered before the body is attached is not
    /// re-granted (the stream window bounds the buffer); once attached it is.
    #[test]
    fn buffered_data_is_regranted_only_once_attached() {
        let (port, peer) = peer(|conn| {
            std::thread::sleep(Duration::from_millis(500));
            drop(conn);
        });
        rt::run(async move {
            let sock = super::super::tcp::connect("127.0.0.1", port)
                .await
                .expect("connect");
            let mut io = Conn::plain(sock);
            let flow = Arc::new(Flow::default());
            let h2 = H2Conn::new(crate::network::current());
            let mut r = reader();
            let stream = opened(&h2, &get("https://a/"), &flow);
            feed(&h2, &mut r, (HEADERS, END_HEADERS, 1), &[0x88]).expect("head");
            assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
            let chunk = vec![0; MAX_FRAME];
            for _ in 0..STREAM_WINDOW as usize / 2 / MAX_FRAME {
                feed(&h2, &mut r, (DATA, 0, 1), &chunk).expect("data");
            }
            let unacked = |h2: &H2Conn| h2.lock().streams.get(1).expect("stream").unacked;
            h2.lock().write(&mut io).expect("write");
            assert_eq!(unacked(&h2), STREAM_WINDOW / 2, "buffered: not re-granted");
            let (tx, _body) = crate::reactor::BodyStream::pair();
            stream.attach(&tx, None);
            h2.lock().write(&mut io).expect("write");
            assert_eq!(unacked(&h2), 0, "attached: re-granted");
        });
        peer.join().expect("peer");
    }

    /// Every resume and the cancel reach the driver, not only the first
    /// (an `AtomicWaker` registration is consumed by its wake).
    #[test]
    fn every_resume_wakes_the_driver() {
        use crate::reactor::BodyControl as _;
        use std::sync::atomic::AtomicUsize;
        struct Count(AtomicUsize);
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let flow = Flow::default();
        flow.attach_driver(&Waker::from(Arc::clone(&count)));
        for _ in 0..3 {
            flow.set_paused(true);
            flow.set_paused(false);
        }
        flow.cancel();
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            4,
            "three resumes and a cancel"
        );
    }

    /// Feed the driver one control frame with an ACK flag.
    fn ack(h2: &H2Conn, kind: u8, now: Instant) {
        let mut r = reader();
        let len = if kind == PING { 8 } else { 0 };
        let head = FrameHead {
            len,
            kind,
            flags: ACK,
            stream: 0,
        };
        let mut s = h2.lock();
        let payload = Bytes::copy_from_slice(&s.pings.to_be_bytes()[..len]);
        frame(h2, &mut s, &mut r, head, &payload, now).expect("ack");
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
        assert_eq!(probe_wait(Some(Duration::from_secs(5))), PING_TIMEOUT);
    }

    /// Reuse after any quiet spell sends at once: no probe, nothing held.
    #[test]
    fn quiet_connection_is_reused_without_a_probe() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current());
        let long_ago = Instant::now().checked_sub(IDLE_TIMEOUT).expect("uptime");
        h2.lock().last_rx = long_ago;
        let stream = h2.open(&get("https://example.com/"), "example.com", &flow);
        let s = h2.lock();
        assert!(stream.is_ok() && s.ping.is_none(), "no probe on reuse");
        assert_eq!(s.opening.len(), 1, "HEADERS queued, not held");
    }

    /// The SETTINGS exchange measures the round trip before any PING.
    #[test]
    fn settings_ack_measures_the_round_trip() {
        let h2 = H2Conn::new(crate::network::current());
        let sent = h2.lock().settings_sent.expect("queued with the preface");
        ack(&h2, SETTINGS, sent + Duration::from_millis(40));
        let s = h2.lock();
        assert_eq!(s.rtt, Some(Duration::from_millis(40)));
        assert!(s.settings_sent.is_none(), "measured once");
    }

    /// Doubt (an active stream silent for STALL) probes; new streams wait for
    /// the ACK, which releases them and refreshes the round trip; a probe
    /// unanswered for `probe_wait` fails the connection.
    #[test]
    fn stalled_connection_is_probed_within_its_round_trip() {
        let h2 = H2Conn::new(crate::network::current());
        let t0 = Instant::now();
        {
            let mut s = h2.lock();
            s.active = 1;
            s.last_rx = t0;
            assert_eq!(s.deadline(), Some(t0 + STALL));
            s.expire(&h2, t0 + STALL).expect("probe");
            assert!(
                s.ctrl
                    .ends_with(&[0, 0, 8, PING, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
            );
            assert_eq!(s.ping, Some(t0 + STALL), "new streams held");
            assert_eq!(s.deadline(), Some(t0 + STALL + PROBE_UNKNOWN));
        }
        ack(&h2, PING, t0 + STALL + Duration::from_millis(100));
        {
            let mut s = h2.lock();
            assert!(s.ping.is_none(), "released");
            assert_eq!(s.rtt, Some(Duration::from_millis(100)));
            // The next probe is bounded by the measured round trip.
            let t1 = t0 + 2 * STALL;
            s.ping = Some(t1);
            let wait = probe_wait(s.rtt);
            assert_eq!(wait, Duration::from_millis(400));
            assert!(s.expire(&h2, t1 + wait / 2).is_ok());
            assert!(
                matches!(
                    s.expire(&h2, t1 + wait),
                    Err(NetError::Timeout {
                        phase: TimeoutPhase::Idle
                    })
                ),
                "dead"
            );
        }
    }

    /// A connection from an earlier network generation takes no new stream
    /// (the request retries on a fresh connection).
    #[test]
    fn connection_from_another_network_is_retired() {
        let flow = Arc::new(Flow::default());
        let h2 = H2Conn::new(crate::network::current().wrapping_sub(1));
        assert!(!h2.is_open());
        let r = h2.open(&get("https://example.com/"), "example.com", &flow);
        assert!(matches!(r, Err(Failed { retry: true, .. })));
    }

    /// While a response streams: an attached stream without body progress
    /// for its idle timeout is reset (`CANCEL`) and its body fails with
    /// `Idle`; the connection lives on (the stall probe is
    /// `stalled_connection_is_probed_within_its_round_trip`).
    #[test]
    fn stalled_stream_is_reset() {
        let flow = Arc::new(Flow::default());
        let mut req = get("https://example.com/");
        let idle = Duration::from_millis(500);
        req.timeouts.idle = Some(idle);
        let h2 = H2Conn::new(crate::network::current());
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        h2.open(&req, "example.com", &flow)
            .expect("open")
            .attach(&tx, None);
        {
            let mut s = h2.lock();
            let seen = s.streams.get(1).and_then(|st| st.seen).expect("clock");
            s.active = 1; // its HEADERS went out
            s.last_rx = seen;
            assert_eq!(
                s.deadline(),
                Some(seen + idle),
                "the stream's idle comes first"
            );
            s.expire(&h2, seen + Duration::from_millis(499))
                .expect("alive");
            assert!(s.streams.get(1).is_some(), "not yet");
            s.expire(&h2, seen + idle).expect("the connection lives on");
            assert!(s.streams.get(1).is_none(), "retired");
            assert!(
                s.ctrl
                    .ends_with(&[0, 0, 4, RST_STREAM, 0, 0, 0, 0, 1, 0, 0, 0, CANCEL as u8]),
                "reset"
            );
        }
        assert_eq!(
            rt::run(body.next_chunk()),
            Some(Err(NetError::timeout(TimeoutPhase::Idle)))
        );
        assert!(h2.is_open(), "the connection lives on");
    }

    /// A loopback peer that accepts and never reads; `serve` runs on its
    /// side of the connection.
    fn peer<T: Send + 'static>(
        serve: impl FnOnce(std::net::TcpStream) -> T + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<T>) {
        let (listener, port) = crate::platform::windows::tests::listen();
        let t = std::thread::spawn(move || serve(listener.accept().expect("accept").0));
        (port, t)
    }

    /// Windows as large as the protocol allows do not copy a request
    /// body into the write buffer whole: DATA is queued a write window at
    /// a time, as fast as the socket takes it.
    #[test]
    fn request_body_is_queued_a_write_window_at_a_time() {
        let (port, peer) = peer(|conn| {
            std::thread::sleep(Duration::from_millis(500));
            drop(conn);
        });
        rt::run(async move {
            let sock = super::super::tcp::connect("127.0.0.1", port)
                .await
                .expect("connect");
            let mut io = Conn::plain(sock);
            let h2 = H2Conn::new(crate::network::current());
            {
                let mut s = h2.lock();
                s.peer.initial_window = MAX_WINDOW;
                s.send_window = MAX_WINDOW;
            }
            let mut req = get("https://example.com/");
            req.method = http::Method::POST;
            req.body = Some(Bytes::from(vec![7u8; 8 << 20]));
            let flow = Arc::new(Flow::default());
            let _stream = h2.open(&req, "example.com", &flow).expect("open");
            h2.lock().write(&mut io).expect("write");
            let queued = io.pending_write();
            assert!(
                queued <= 2 * WRITE_WINDOW,
                "{queued} bytes queued for an 8 MiB body"
            );
        });
        peer.join().expect("peer");
    }

    /// A peer that floods frames needing replies (PING) and never reads
    /// them back is not buffered for without bound: the driver stops
    /// reading once its replies back up, so the flood blocks on the peer.
    #[test]
    fn reply_flood_is_bounded_by_the_peer() {
        const FLOOD: usize = 48 << 20;
        let (port, peer) = peer(|mut conn| {
            use std::io::Write;
            conn.set_write_timeout(Some(Duration::from_secs(1)))
                .expect("timeout");
            let mut ping = Vec::new();
            frame_head(&mut ping, 8, PING, 0, 0);
            ping.extend_from_slice(&[0; 8]);
            let batch = ping.repeat(4096);
            let mut sent = 0;
            while sent < FLOOD && conn.write_all(&batch).is_ok() {
                sent += batch.len();
            }
            sent
        });
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let waiter = std::thread::spawn(move || {
            let sent = peer.join().expect("peer");
            flag.store(true, Ordering::Release);
            sent
        });
        rt::run(async move {
            let sock = super::super::tcp::connect("127.0.0.1", port)
                .await
                .expect("connect");
            let _h2 = H2Conn::start(Conn::plain(sock));
            while !done.load(Ordering::Acquire) {
                rt::sleep(Duration::from_millis(20)).await;
            }
        });
        let sent = waiter.join().expect("waiter");
        assert!(
            sent < FLOOD / 3,
            "the peer wrote {sent} bytes of PING without reading a reply"
        );
    }

    /// No streams: the only deadline is the idle expiry, which closes it.
    #[test]
    fn idle_connection_expires_once() {
        let h2 = H2Conn::new(crate::network::current());
        let mut s = h2.lock();
        let at = s.idle_since + IDLE_TIMEOUT;
        assert_eq!(s.deadline(), Some(at));
        s.expire(&h2, at).expect("expire");
        assert!(s.closing && !h2.is_open());
        assert_eq!(s.deadline(), None, "nothing left to time");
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
