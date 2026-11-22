//! HTTP/3 (RFC 9114) client connection over [`Conn`]: one driver task per
//! connection owns the socket's receive side and the connection's one
//! timer; request tasks open streams under the shared lock and transmit
//! inline (no hop to the driver to send). Responses are pushed into each
//! request's `ChunkSender` by whichever side processes the packet.
//!
//! Control: our control stream carries SETTINGS (QPACK table capacity 0,
//! so no QPACK streams are opened); the server's control stream is read
//! for SETTINGS and GOAWAY; the QPACK streams are checked to carry nothing
//! a zero-capacity table allows; unknown peer streams are refused
//! (`H3_STREAM_CREATION_ERROR`). Server push is never enabled (no
//! `MAX_PUSH_ID`), so a push stream is a connection error (`H3_ID_ERROR`).
//!
//! Field sections: a QPACK representation error fails the connection
//! (`QPACK_DECOMPRESSION_FAILED`), a malformed message or trailers only
//! the stream. Between the head and the body's attach, the response waits
//! in QUIC's stream window (nothing is buffered or re-credited for a
//! consumer not there yet); a body's idle clock stops while its consumer
//! is paused.

use std::collections::VecDeque;

use crate::platform::windows::vecmap::VecMap;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use bytes::Bytes;
use windows_sys::Win32::Networking::WinSock::{WSAECONNRESET, WSAEMSGSIZE, WSAENETRESET};

use super::conn::{Closed, Conn, Event};
use super::packet::{Reader, put_varint};
use super::params::Local;
use super::qpack;
use super::tls::Credential;
use super::udp::Udp;
use super::super::hpack::Block;
use super::super::inflate::{ACCEPT_ENCODING, Decoder as Inflate, deliver, finish, held_back, resume};
use super::super::{Failed, Flow};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::reactor::ChunkSender;
use crate::util::Waiters;

const H3_NO_ERROR: u64 = 0x100;
const H3_FRAME_UNEXPECTED: u64 = 0x105;
const H3_REQUEST_CANCELLED: u64 = 0x10c;
const H3_REQUEST_REJECTED: u64 = 0x10b;
const FRAME_DATA: u64 = 0x00;
const FRAME_HEADERS: u64 = 0x01;
const FRAME_SETTINGS: u64 = 0x04;
const FRAME_GOAWAY: u64 = 0x07;
const H3_FRAME_ERROR: u64 = 0x106;
const H3_MESSAGE_ERROR: u64 = 0x10e;
const H3_EXCESSIVE_LOAD: u64 = 0x107;
const H3_ID_ERROR: u64 = 0x108;
const H3_SETTINGS_ERROR: u64 = 0x109;
const H3_STREAM_CREATION_ERROR: u64 = 0x103;
const H3_CLOSED_CRITICAL_STREAM: u64 = 0x104;
const QPACK_DECOMPRESSION_FAILED: u64 = 0x200;
const STREAM_CONTROL: u64 = 0x00;
const STREAM_PUSH: u64 = 0x01;
const STREAM_QPACK_ENCODER: u64 = 0x02;
const STREAM_QPACK_DECODER: u64 = 0x03;
/// Largest response field section we buffer (our SETTINGS says so).
const MAX_FIELD_SECTION: u64 = 64 << 10;
/// Idle connections close after this (the pool's TCP idle limit).
const IDLE: Duration = Duration::from_secs(30);

/// Flow-control windows we grant.
const LOCAL: Local = Local {
    idle_ms: 30_000,
    max_data: 16 << 20,
    stream_window: 1 << 20,
    max_streams_uni: 16,
};

/// Incremental HTTP/3 frame reader for one stream. DATA payloads are
/// sliced out of the bytes fed (never copied); only a frame header split
/// across reads, and the payload of a HEADERS / control frame, buffer.
#[derive(Debug, Default)]
struct Frames {
    /// A partial frame header, or the payload of the frame `keep` names.
    buf: Vec<u8>,
    /// Bytes left in the current DATA frame (streamed, not buffered).
    data_left: u64,
    /// Bytes left in a skipped frame.
    skip_left: u64,
    /// A HEADERS / SETTINGS / GOAWAY frame being collected in `buf`: its
    /// type and the payload bytes still due.
    keep: Option<(u64, u64)>,
}

enum Item {
    Headers(Vec<u8>),
    Data(Bytes),
    Other(u64, Vec<u8>),
}

/// The longest frame header: two 8-byte varints.
const MAX_FRAME_HEAD: usize = 16;

impl Frames {
    /// Feed stream bytes; emit complete HEADERS / other frames and DATA
    /// payload pieces.
    fn feed(&mut self, data: &Bytes, out: &mut Vec<Item>) -> Result<(), u64> {
        let mut at = 0;
        while at < data.len() {
            let rest = data.len() - at;
            if self.data_left > 0 {
                let n = (self.data_left as usize).min(rest);
                out.push(Item::Data(data.slice(at..at + n)));
                self.data_left -= n as u64;
                at += n;
                continue;
            }
            if self.skip_left > 0 {
                let n = (self.skip_left as usize).min(rest);
                self.skip_left -= n as u64;
                at += n;
                continue;
            }
            if let Some((ty, left)) = &mut self.keep {
                let n = (*left as usize).min(rest);
                self.buf.extend_from_slice(&data[at..at + n]);
                *left -= n as u64;
                at += n;
                if *left == 0 {
                    let ty = *ty;
                    self.keep = None;
                    out.push(Self::kept(ty, std::mem::take(&mut self.buf)));
                }
                continue;
            }
            // A frame header: what an earlier read left in `buf`, then at
            // most enough of `data` to complete it.
            let had = self.buf.len();
            let n = rest.min(MAX_FRAME_HEAD - had);
            self.buf.extend_from_slice(&data[at..at + n]);
            let mut r = Reader::new(&self.buf);
            let (Some(ty), Some(len)) = (r.varint(), r.varint()) else {
                at += n; // incomplete: the rest of `data` was all header
                continue;
            };
            at += r.at - had;
            self.buf.clear();
            match ty {
                // HTTP/2 frame types with no HTTP/3 meaning (§7.2.8),
                // and MAX_PUSH_ID, which only clients send.
                0x02 | 0x06 | 0x08 | 0x09 | 0x0d => return Err(H3_FRAME_UNEXPECTED),
                // Push is never enabled (no MAX_PUSH_ID sent).
                0x03 | 0x05 => return Err(H3_ID_ERROR),
                FRAME_DATA => self.data_left = len,
                FRAME_HEADERS | FRAME_SETTINGS | FRAME_GOAWAY => {
                    if len > MAX_FIELD_SECTION {
                        return Err(H3_EXCESSIVE_LOAD);
                    }
                    if len == 0 {
                        out.push(Self::kept(ty, Vec::new()));
                    } else {
                        self.keep = Some((ty, len));
                    }
                }
                // Unknown / reserved frame types are skipped (RFC 9114 §9).
                _ => self.skip_left = len,
            }
        }
        Ok(())
    }

    /// Between frames: a stream may end only here (RFC 9114 §7.1).
    fn at_boundary(&self) -> bool {
        self.buf.is_empty() && self.data_left == 0 && self.skip_left == 0 && self.keep.is_none()
    }

    fn kept(ty: u64, payload: Vec<u8>) -> Item {
        if ty == FRAME_HEADERS {
            Item::Headers(payload)
        } else {
            Item::Other(ty, payload)
        }
    }
}

enum HeadSlot {
    Pending(Option<Waker>),
    Ready(Result<Block, Failed>),
    Taken,
}

enum Sink {
    Buffer(Vec<Bytes>),
    Attached { tx: ChunkSender, inflate: Option<Inflate> },
    Discard,
}

struct Req {
    /// QUIC stream, once opened.
    stream: Option<u64>,
    /// The HEADERS frame (+ the DATA frame's header) and the body, not
    /// yet written: the body is the caller's buffer, queued without a copy.
    request: Option<(Bytes, Option<Bytes>)>,
    head: HeadSlot,
    sink: Sink,
    frames: Frames,
    /// DATA still due by `content-length`, from the final head (`Some(0)`:
    /// no body; from the start for `HEAD`).
    remaining: Option<u64>,
    remote_done: bool,
    /// A second HEADERS (trailers) arrived: nothing may follow.
    trailers: bool,
    failed: Option<NetError>,
    flow: Arc<Flow>,
    /// [`crate::Timeouts::idle`] for the body (the head's is the exchange's).
    idle: Option<Duration>,
    /// Last body bytes (or the attach, or the end of a pause): the idle
    /// clock.
    seen: Instant,
    /// The consumer's resumes counted when the driver last looked: a pause
    /// stops the idle clock, and any resume since restarts it.
    resumes: u32,
}

/// A peer-initiated unidirectional stream.
#[derive(Debug, Default)]
struct Uni {
    ty: Option<u64>,
    buf: Vec<u8>,
    frames: Frames,
    /// Control stream: SETTINGS arrived.
    settings: bool,
}

struct State {
    conn: Conn,
    reqs: VecMap<u64, Req>,
    by_stream: VecMap<u64, u64>,
    /// Requests waiting for the handshake or a stream credit, in order.
    queued: VecDeque<u64>,
    next_req: u64,
    /// Peer uni streams (at most `LOCAL.max_streams_uni`): a Vec.
    uni: Vec<(u64, Uni)>,
    control_open: bool,
    /// Peer control / QPACK streams seen (bit = stream type).
    critical: u8,
    goaway: Option<u64>,
    error: Option<NetError>,
    /// Requesters waiting for the connection to be usable (one entry per
    /// task, however often it polls).
    ready_wakers: Waiters,
    /// Handshake outcome for [`H3Conn::poll_ready`].
    ready: Option<Result<(), NetError>>,
    /// The handshake fails at this instant if not done by then (the
    /// connection's, not any one requester's).
    handshake_by: Instant,
    out: Vec<u8>,
    /// Datagrams of one flush pass, back to back, and where each ends.
    batch: Vec<u8>,
    ends: Vec<usize>,
    /// A flush is sending (outside the lock); `flush_again`: someone
    /// queued more meanwhile.
    flushing: bool,
    flush_again: bool,
    idle_since: Instant,
    /// The certificate check, while it runs.
    verify: Option<rt::JoinHandle<Result<(), NetError>>>,
    /// Scratch kept across driver passes (no allocation per pass): the
    /// connection's events, and the attached requests to resume or reset.
    events: Vec<Event>,
    flows: Vec<(u64, Option<u64>, bool)>,
    /// The driver's one timer. Here, not in the driver, so a requester
    /// whose inline send moved the connection's deadline earlier (a PTO
    /// for the packet it just sent) re-arms it without waking the driver.
    timer: Option<Box<rt::Sleep>>,
}

/// One HTTP/3 connection shared by every request to its origin.
pub(crate) struct H3Conn {
    state: Mutex<State>,
    sock: Udp,
    driver: AtomicWaker,
    open: AtomicBool,
    network: u64,
}

impl std::fmt::Debug for H3Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H3Conn")
            .field("open", &self.open.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl H3Conn {
    /// Start the handshake to `addr` (SNI `host`), due by `deadline`, and
    /// the connection's driver task; [`Self::poll_ready`] tells when it is
    /// usable.
    pub(crate) fn connect(
        cred: Arc<Credential>,
        host: &str,
        addr: SocketAddr,
        deadline: Instant,
    ) -> Result<Arc<Self>, NetError> {
        let sock = Udp::connect(&addr).map_err(|e| NetError::Connect(format!("QUIC socket: {e}")))?;
        let now = Instant::now();
        let h3 = Self::over(Conn::new(cred, host, LOCAL, now)?, sock, deadline, now);
        drop(h3.flush(h3.lock()));
        drop(rt::spawn(drive(Arc::clone(&h3))));
        Ok(h3)
    }

    /// The HTTP/3 connection over `conn` on `sock` (no driver yet).
    fn over(conn: Conn, sock: Udp, deadline: Instant, now: Instant) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                conn,
                reqs: VecMap::new(),
                by_stream: VecMap::new(),
                queued: VecDeque::new(),
                next_req: 0,
                uni: Vec::new(),
                control_open: false,
                critical: 0,
                goaway: None,
                error: None,
                ready_wakers: Waiters::default(),
                ready: None,
                handshake_by: deadline,
                out: Vec::with_capacity(super::conn::MAX_DATAGRAM),
                batch: Vec::new(),
                ends: Vec::new(),
                flushing: false,
                flush_again: false,
                idle_since: now,
                verify: None,
                events: Vec::new(),
                flows: Vec::new(),
                timer: None,
            }),
            sock,
            driver: AtomicWaker::new(),
            open: AtomicBool::new(true),
            network: crate::network::current(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crate::util::lock(&self.state)
    }

    /// Accepting new requests (on the network it was opened on).
    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire) && self.network == crate::network::current()
    }

    /// Ready once the handshake completed and the certificate checked out.
    pub(crate) fn poll_ready(&self, cx: &Context<'_>) -> Poll<Result<(), NetError>> {
        let mut s = self.lock();
        if let Some(r) = &s.ready {
            Poll::Ready(r.clone())
        } else {
            s.ready_wakers.register(cx);
            Poll::Pending
        }
    }

    /// Queue `req` on this connection; it is written as soon as a stream is
    /// available (at once on an established connection).
    pub(crate) fn open(
        self: &Arc<Self>,
        req: &Prepared,
        authority: &str,
        flow: &Arc<Flow>,
    ) -> Result<StreamRef, Failed> {
        let path = req
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        let mut block = Vec::with_capacity(128);
        qpack::encode_request(
            &mut block,
            &req.method,
            [authority, path],
            &req.headers,
            req.body.as_ref().map(Bytes::len),
            req.decompress.then_some(ACCEPT_ENCODING),
        );
        let mut head = Vec::with_capacity(block.len() + 24);
        put_varint(&mut head, FRAME_HEADERS);
        put_varint(&mut head, block.len() as u64);
        head.extend_from_slice(&block);
        if let Some(b) = &req.body {
            put_varint(&mut head, FRAME_DATA);
            put_varint(&mut head, b.len() as u64);
        }
        let mut s = self.lock();
        if let Some(e) = &s.error {
            return Err(Failed {
                err: e.clone(),
                retry: true,
            });
        }
        if s.goaway.is_some() || s.conn.is_closing() || !self.is_open() {
            return Err(Failed {
                err: NetError::Protocol("HTTP/3 connection is closing".into()),
                retry: true,
            });
        }
        let rid = s.next_req;
        s.next_req += 1;
        s.reqs.insert_new(
            rid,
            Req {
                stream: None,
                request: Some((head.into(), req.body.clone())),
                head: HeadSlot::Pending(None),
                sink: Sink::Buffer(Vec::new()),
                frames: Frames::default(),
                remaining: (req.method == http::Method::HEAD).then_some(0),
                remote_done: false,
                trailers: false,
                failed: None,
                flow: Arc::clone(flow),
                idle: req.timeouts.idle,
                seen: Instant::now(),
                resumes: 0,
            },
        );
        s.queued.push_back(rid);
        Self::start_queued(&mut s);
        drop(self.flush(s));
        Ok(StreamRef {
            conn: Arc::clone(self),
            rid,
            attached: false,
        })
    }

    /// Write queued requests onto new streams while the peer allows.
    fn start_queued(s: &mut State) {
        if !s.conn.is_established() {
            return;
        }
        if !s.control_open
            && let Some(id) = s.conn.open_uni()
        {
            {
                // Control stream type 0, SETTINGS: max field section size.
                let mut b = vec![0x00, FRAME_SETTINGS as u8];
                let mut settings = Vec::new();
                put_varint(&mut settings, 0x06);
                put_varint(&mut settings, MAX_FIELD_SECTION);
                put_varint(&mut b, settings.len() as u64);
                b.extend_from_slice(&settings);
                s.conn.write(id, b.into(), false);
                s.control_open = true;
            }
        }
        while let Some(&rid) = s.queued.front() {
            // Only a request still waiting to go: one failed meanwhile (its
            // requester may already be sending it elsewhere) never does.
            if !s.reqs.get(&rid).is_some_and(|r| r.request.is_some() && matches!(r.head, HeadSlot::Pending(_))) {
                s.queued.pop_front();
                continue;
            }
            let Some(id) = s.conn.open_bidi() else {
                break; // wait for MAX_STREAMS
            };
            s.queued.pop_front();
            let req = s.reqs.get_mut(&rid).expect("queued request");
            let (head, body) = req.request.take().unwrap_or_default();
            req.stream = Some(id);
            s.by_stream.insert_new(id, rid);
            s.conn.write(id, head, body.is_none());
            if let Some(body) = body {
                s.conn.write(id, body, true);
            }
        }
    }

    /// Send everything the connection has ready, the syscalls outside the
    /// lock. One flusher at a time: a caller that finds one sending leaves
    /// its frames to it, and they share its next pass's packets (64
    /// requests issued together coalesce instead of taking a datagram
    /// each). Returns the guard, taken again.
    fn flush<'a>(&'a self, mut s: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if s.flushing {
            s.flush_again = true;
            return s;
        }
        s.flushing = true;
        let mut batch = std::mem::take(&mut s.batch);
        loop {
            s.flush_again = false;
            let now = Instant::now();
            batch.clear();
            let mut ends = std::mem::take(&mut s.ends);
            ends.clear();
            let mut out = std::mem::take(&mut s.out);
            while s.conn.poll_transmit(&mut out, now) {
                batch.extend_from_slice(&out);
                ends.push(batch.len());
            }
            s.out = out;
            // Pull the timer in if what was sent needs an earlier deadline;
            // the timer then wakes the driver itself.
            let st = &mut *s;
            if let (Some(t), Some(at)) = (st.timer.as_deref_mut(), st.conn.timeout())
                && at < t.deadline()
            {
                t.reset(at);
            }
            if ends.is_empty() {
                s.ends = ends;
                break;
            }
            drop(s);
            let failed = self.send_all(&batch, &ends);
            s = self.lock();
            s.ends = ends;
            if let Some(e) = failed {
                self.socket_failed(&mut s, &NetError::Connect(format!("QUIC send: {e}")));
                break;
            }
            if !s.flush_again {
                break;
            }
        }
        s.batch = batch;
        s.flushing = false;
        s
    }

    /// Send the datagrams `batch[..ends[0]]`, `batch[ends[0]..ends[1]]`, ...:
    /// each run of equal-size ones (and one shorter after them) in one
    /// send, which the stack segments ([`Udp::send`]).
    fn send_all(&self, batch: &[u8], ends: &[usize]) -> Option<std::io::Error> {
        let (mut from, mut i) = (0, 0);
        while i < ends.len() {
            let seg = ends[i] - from;
            let mut end = ends[i];
            i += 1;
            while let Some(&next) = ends.get(i) {
                if next - end > seg || next - from > super::udp::MAX_COALESCED {
                    break;
                }
                let short = next - end < seg;
                end = next;
                i += 1;
                if short {
                    break;
                }
            }
            if let Err(e) = self.sock.send(&batch[from..end], seg) {
                return Some(e);
            }
            from = end;
        }
        None
    }

    /// The socket failed (not a datagram dropped: those are loss): the
    /// connection ends for every request at once, with the OS error, rather
    /// than at a PTO or the idle timeout, and the pool stops handing it out.
    fn socket_failed(&self, s: &mut State, err: &NetError) {
        s.conn.abandon();
        self.fail_all(s, err);
        self.driver.wake();
    }

    /// Act on the connection's events: streams' data, handshake, closure.
    fn process(&self, s: &mut State) {
        // The pass's events, in a buffer kept across passes.
        let mut events = std::mem::take(&mut s.events);
        events.extend(s.conn.events());
        for ev in events.drain(..) {
            match ev {
                Event::HandshakeComplete => match s.conn.tls().verify_job() {
                    Ok(None) => Self::verified(s, Ok(())),
                    Ok(Some(job)) => s.verify = Some(rt::spawn_blocking(job)),
                    Err(e) => Self::verified(s, Err(e)),
                },
                Event::Readable(id) => self.readable(s, id),
                Event::NewUni(id) => {
                    s.uni.push((id, Uni::default()));
                }
                Event::StreamsAvailable => Self::start_queued(s),
                Event::Writable(_) => {}
            }
        }
        s.events = events;
        if let Some(c) = s.conn.closed().cloned() {
            let err = match c {
                Closed::Idle => NetError::timeout(TimeoutPhase::Idle),
                Closed::Peer { code, app, reason } => NetError::Protocol(format!(
                    "HTTP/3 connection closed by the server ({}{code:#x}{})",
                    if app { "application " } else { "" },
                    if reason.is_empty() { String::new() } else { format!(": {reason}") }
                )),
                Closed::Local { code, .. } => {
                    NetError::Protocol(format!("HTTP/3 connection error {code:#x}"))
                }
                Closed::Tls(t) => NetError::Tls(t),
                Closed::Version => NetError::Connect("QUIC version not supported".into()),
                Closed::Reset => NetError::Protocol("HTTP/3 connection reset by the server (stateless reset)".into()),
                Closed::Abandoned => NetError::Connect("QUIC socket failed".into()),
            };
            self.fail_all(s, &err);
        }
    }

    fn verified(s: &mut State, r: Result<(), NetError>) {
        let ok = r.is_ok();
        s.conn.verified(r.clone());
        s.ready = Some(r);
        s.ready_wakers.take().wake();
        if ok {
            Self::start_queued(s);
        }
    }

    fn fail_all(&self, s: &mut State, err: &NetError) {
        self.open.store(false, Ordering::Release);
        s.error.get_or_insert_with(|| err.clone());
        if s.ready.is_none() {
            s.ready = Some(Err(err.clone()));
            s.ready_wakers.take().wake();
        }
        let rids: Vec<u64> = s.reqs.keys().copied().collect();
        let goaway = s.goaway;
        for rid in rids {
            let retry = s.reqs.get(&rid).is_some_and(|r| unprocessed(r, goaway, None));
            abort_req(
                s,
                rid,
                Failed {
                    err: err.clone(),
                    retry,
                },
            );
        }
        s.queued.clear();
    }

    fn readable(&self, s: &mut State, id: u64) {
        if let Some(&rid) = s.by_stream.get(&id) {
            Self::request_data(s, rid, id);
        } else if s.uni.iter().any(|u| u.0 == id) {
            self.uni_data(s, id);
        } else {
            // Unknown (e.g. a reset of a forgotten stream): drain.
            let _ = s.conn.read(id);
        }
    }

    fn request_data(s: &mut State, rid: u64, id: u64) {
        let Some(req) = s.reqs.get(&rid) else {
            let _ = s.conn.read(id);
            return;
        };
        if req.flow.paused.load(Ordering::Acquire) && matches!(req.sink, Sink::Attached { .. }) {
            return; // backpressure: leave it in QUIC's window
        }
        if matches!(req.sink, Sink::Buffer(_)) && !matches!(req.head, HeadSlot::Pending(_)) {
            // Head in, body not attached yet: the rest waits in QUIC's
            // stream window (not re-credited) rather than in a buffer
            // here; the attach reads it.
            return;
        }
        let Some(req) = s.reqs.get_mut(&rid) else {
            return;
        };
        if let Sink::Attached { tx, inflate } = &mut req.sink
            && held_back(inflate.as_ref())
        {
            // A decode the consumer's pause held goes on first; until it
            // is through, nothing more is read.
            match resume(tx, inflate.as_mut()) {
                Ok(false) => return,
                Ok(true) if req.remote_done => {
                    finish(tx, inflate.as_ref());
                    retire(s, rid);
                    return;
                }
                Ok(true) => {}
                Err(e) => {
                    tx.fail(e);
                    retire(s, rid);
                    return;
                }
            }
        }
        let (data, fin, reset) = s.conn.read(id);
        let Some(req) = s.reqs.get_mut(&rid) else {
            return;
        };
        let mut items = Vec::new();
        if let Err(code) = req.frames.feed(&Bytes::from(data), &mut items) {
            Self::frame_error(s, rid, id, code);
            return;
        }
        // Every DATA piece of this read is queued, then the consumer is
        // woken once.
        let fed = items.iter().any(|i| matches!(i, Item::Data(_)));
        let more = Self::request_items(s, rid, id, items);
        if fed && let Some(Req { sink: Sink::Attached { tx, .. }, .. }) = s.reqs.get(&rid) {
            tx.wake();
        }
        if !more {
            return;
        }
        let Some(req) = s.reqs.get_mut(&rid) else {
            return;
        };
        if let Some(code) = reset {
            let err = NetError::Protocol(format!("HTTP/3 stream reset by the server ({code:#x})"));
            let retry = unprocessed(req, s.goaway, Some(code));
            abort_req(s, rid, Failed { err, retry });
            return;
        }
        if fin {
            if !req.frames.at_boundary() {
                Self::frame_error(s, rid, id, H3_FRAME_ERROR);
                return;
            }
            if req.remaining.is_some_and(|n| n > 0) {
                Self::malformed(s, rid, id, "body shorter than its content-length");
                return;
            }
            let retry = unprocessed(req, s.goaway, None);
            req.remote_done = true;
            if matches!(req.head, HeadSlot::Pending(_)) {
                set_head(
                    req,
                    Err(Failed {
                        err: NetError::Protocol("HTTP/3 stream ended before the response head".into()),
                        retry,
                    }),
                );
            }
            match std::mem::replace(&mut req.sink, Sink::Discard) {
                // Unless decoded input waits for the consumer: the resume
                // ends it.
                Sink::Attached { tx, inflate } if !held_back(inflate.as_ref()) => {
                    finish(&tx, inflate.as_ref());
                    retire(s, rid);
                }
                other => req.sink = other,
            }
        }
    }

    /// Act on one read's frames; `false`: the request ended on an error.
    fn request_items(s: &mut State, rid: u64, id: u64, items: Vec<Item>) -> bool {
        for item in items {
            let Some(req) = s.reqs.get_mut(&rid) else {
                return false;
            };
            match item {
                Item::Headers(b) => {
                    let head = matches!(req.head, HeadSlot::Pending(_));
                    if !head && std::mem::replace(&mut req.trailers, true) {
                        Self::frame_error(s, rid, id, H3_FRAME_UNEXPECTED);
                        return false;
                    }
                    // Decoded either way: a QPACK error is the connection's.
                    let block = match qpack::decode(&b, MAX_FIELD_SECTION as usize) {
                        Ok(block) => block,
                        Err(r) => {
                            Self::refused(s, rid, id, r);
                            return false;
                        }
                    };
                    let Some(req) = s.reqs.get_mut(&rid) else {
                        return false;
                    };
                    match block.status {
                        // Trailers carry no pseudo-header (RFC 9114 §4.1.2);
                        // valid ones are not surfaced.
                        Some(_) if !head => {
                            Self::malformed(s, rid, id, "pseudo-header in trailers");
                            return false;
                        }
                        None if head => {
                            Self::malformed(s, rid, id, "no :status");
                            return false;
                        }
                        Some(..200) | None => {} // 1xx, or trailers
                        Some(status) => {
                            let Ok(remaining) = super::super::h1::announced_len(req.remaining, status, &block.headers)
                            else {
                                Self::malformed(s, rid, id, "bad content-length");
                                return false;
                            };
                            req.remaining = remaining;
                            set_head(req, Ok(block));
                        }
                    }
                }
                Item::Data(d) => {
                    req.seen = Instant::now();
                    if matches!(req.head, HeadSlot::Pending(_)) || req.trailers {
                        Self::frame_error(s, rid, id, H3_FRAME_UNEXPECTED);
                        return false;
                    }
                    let left = req.remaining.map(|n| n.checked_sub(d.len() as u64));
                    if left == Some(None) {
                        Self::malformed(s, rid, id, "body beyond its content-length");
                        return false;
                    }
                    req.remaining = left.flatten();
                    match &mut req.sink {
                        Sink::Buffer(v) => v.push(d),
                        Sink::Attached { tx, inflate } => {
                            if let Err(e) = deliver(tx, inflate.as_mut(), d) {
                                // The rest would only be decoded to be
                                // dropped: reset the stream.
                                tx.fail(e);
                                retire(s, rid);
                                return false;
                            }
                        }
                        Sink::Discard => {}
                    }
                }
                // SETTINGS / GOAWAY belong on the control stream.
                Item::Other(..) => {
                    Self::frame_error(s, rid, id, H3_FRAME_UNEXPECTED);
                    return false;
                }
            }
        }
        true
    }

    /// A malformed request stream: an oversized field section resets the
    /// stream; anything else is a connection error (RFC 9114 §8).
    fn frame_error(s: &mut State, rid: u64, id: u64, code: u64) {
        if code == H3_EXCESSIVE_LOAD {
            s.conn.reset(id, code);
        } else {
            s.conn.close(code);
        }
        abort_req(s, rid, NetError::Protocol(format!("HTTP/3 frame error {code:#x}")).into());
    }

    /// A field section QPACK refused, at the scope its reason has.
    fn refused(s: &mut State, rid: u64, id: u64, r: qpack::Refused) {
        match &r {
            qpack::Refused::Compression(_) => s.conn.close(QPACK_DECOMPRESSION_FAILED),
            qpack::Refused::Malformed(_) => s.conn.reset(id, H3_MESSAGE_ERROR),
            qpack::Refused::TooLarge(_) => s.conn.reset(id, H3_EXCESSIVE_LOAD),
        }
        abort_req(s, rid, NetError::from(r).into());
    }

    /// A malformed response (RFC 9114 §4.1.2): reset its stream, fail it.
    fn malformed(s: &mut State, rid: u64, id: u64, what: &str) {
        s.conn.reset(id, H3_MESSAGE_ERROR);
        abort_req(s, rid, NetError::Protocol(format!("HTTP/3 malformed response: {what}")).into());
    }

    fn uni_data(&self, s: &mut State, id: u64) {
        let (data, fin, reset) = s.conn.read(id);
        let Some((_, u)) = s.uni.iter_mut().find(|u| u.0 == id) else {
            return;
        };
        let mut data = data;
        if u.ty.is_none() {
            u.buf.extend_from_slice(&data);
            let mut r = Reader::new(&u.buf);
            let Some(ty) = r.varint() else {
                return;
            };
            u.ty = Some(ty);
            data = u.buf.split_off(r.at);
            u.buf = Vec::new();
            if matches!(ty, STREAM_CONTROL | STREAM_QPACK_ENCODER | STREAM_QPACK_DECODER) {
                // One of each (RFC 9114 §6.2.1, RFC 9204 §4.2).
                if s.critical & (1 << ty) != 0 {
                    s.conn.close(H3_STREAM_CREATION_ERROR);
                    return;
                }
                s.critical |= 1 << ty;
            }
        }
        let ty = u.ty.unwrap_or(u64::MAX);
        let result = match ty {
            STREAM_CONTROL => {
                let mut items = Vec::new();
                match u.frames.feed(&Bytes::from(data), &mut items) {
                    Ok(()) => self.control_items(s, id, items),
                    Err(code) => Err(code),
                }
            }
            // With table capacity 0 the encoder may only set capacity 0
            // (RFC 9204 §4.3.1); the decoder stream needs nothing from us.
            STREAM_QPACK_ENCODER if data.iter().any(|&b| b != 0x20) => Err(0x201),
            STREAM_QPACK_ENCODER | STREAM_QPACK_DECODER => Ok(()),
            // RFC 9114 §4.6: push without a MAX_PUSH_ID (we never send one).
            STREAM_PUSH => Err(H3_ID_ERROR),
            _ => {
                // Push or unknown stream type: not ours to read.
                s.conn.reset(id, H3_STREAM_CREATION_ERROR);
                s.uni.retain(|u| u.0 != id);
                return;
            }
        };
        let code = match result {
            Err(code) => code,
            Ok(()) if fin || reset.is_some() => H3_CLOSED_CRITICAL_STREAM,
            Ok(()) => return,
        };
        s.conn.close(code);
    }

    /// Frames on the server's control stream: SETTINGS first and once,
    /// then GOAWAY (or unknown frames, already skipped).
    fn control_items(&self, s: &mut State, id: u64, items: Vec<Item>) -> Result<(), u64> {
        for item in items {
            let settings = s.uni.iter().any(|u| u.0 == id && u.1.settings);
            match item {
                Item::Other(FRAME_SETTINGS, p) if !settings => {
                    check_settings(&p)?;
                    if let Some((_, u)) = s.uni.iter_mut().find(|u| u.0 == id) {
                        u.settings = true;
                    }
                }
                _ if !settings => return Err(0x10a), // H3_MISSING_SETTINGS
                Item::Other(FRAME_GOAWAY, p) => {
                    let mut r = Reader::new(&p);
                    let last = r.varint().filter(|_| r.left() == 0).ok_or(H3_FRAME_ERROR)?;
                    // A client-initiated bidirectional ID, never increasing.
                    if last % 4 != 0 || s.goaway.is_some_and(|g| last > g) {
                        return Err(H3_ID_ERROR);
                    }
                    self.on_goaway(s, last);
                }
                _ => return Err(H3_FRAME_UNEXPECTED),
            }
        }
        Ok(())
    }

    fn on_goaway(&self, s: &mut State, last: u64) {
        s.goaway = Some(last);
        self.open.store(false, Ordering::Release);
        // Queued requests go to a new connection, and never out here. Ones
        // already sent wait for their answer or reset ([`unprocessed`]).
        let rids: Vec<u64> = s
            .reqs
            .iter()
            .filter(|(_, r)| r.stream.is_none())
            .map(|(&k, _)| k)
            .collect();
        for rid in rids {
            abort_req(
                s,
                rid,
                Failed {
                    err: NetError::Protocol("HTTP/3 GOAWAY".into()),
                    retry: true,
                },
            );
        }
        s.queued.clear();
    }

    /// Fail attached bodies silent for their idle timeout; the earliest
    /// next such deadline.
    fn check_idle(s: &mut State, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut expired = Vec::new();
        for (&rid, r) in s.reqs.iter_mut() {
            if !matches!(r.sink, Sink::Attached { .. }) {
                continue;
            }
            if r.flow.paused.load(Ordering::Acquire) {
                continue;
            }
            let resumes = r.flow.resumes.load(Ordering::Acquire);
            if std::mem::replace(&mut r.resumes, resumes) != resumes {
                // Resumed since: the clock restarts (what was ready is read).
                r.seen = now;
            }
            let Some(d) = r.idle else { continue };
            let at = r.seen + d;
            if at <= now {
                expired.push(rid);
            } else {
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        }
        for rid in expired {
            abort_req(s, rid, NetError::timeout(TimeoutPhase::Idle).into());
        }
        next
    }

    /// Consumer flow: resume reading unpaused streams; reset cancelled
    /// ones. The work list is a buffer kept across passes.
    fn check_flows(s: &mut State) {
        let mut work = std::mem::take(&mut s.flows);
        work.extend(
            s.reqs
                .iter()
                .filter(|(_, r)| matches!(r.sink, Sink::Attached { .. }))
                .filter_map(|(&rid, r)| {
                    let id = r.stream;
                    if r.flow.cancelled.load(Ordering::Acquire) {
                        Some((rid, id, true))
                    } else {
                        (!r.flow.paused.load(Ordering::Acquire)).then_some((rid, id, false))
                    }
                }),
        );
        for (rid, stream, cancelled) in work.drain(..) {
            if cancelled {
                if let Some(id) = stream {
                    s.conn.reset(id, H3_REQUEST_CANCELLED);
                }
                retire(s, rid);
            } else if let Some(id) = stream {
                Self::request_data(s, rid, id);
            }
        }
        s.flows = work;
    }
}

/// A SETTINGS payload: identifier / value pairs, none of HTTP/2's, no
/// defined identifier twice (RFC 9114 §7.2.4; reserved / unknown ones,
/// which we ignore, are not tracked). We act on none of them.
fn check_settings(p: &[u8]) -> Result<(), u64> {
    let mut r = Reader::new(p);
    let mut seen = 0u64;
    while r.left() > 0 {
        let (Some(id), Some(_)) = (r.varint(), r.varint()) else {
            return Err(H3_FRAME_ERROR);
        };
        if (0x02..=0x05).contains(&id) || (id < 64 && seen & (1 << id) != 0) {
            return Err(H3_SETTINGS_ERROR);
        }
        if id < 64 {
            seen |= 1 << id;
        }
    }
    Ok(())
}

/// `req` was never processed, so sending it again is safe: never sent; or
/// unanswered and either rejected (`H3_REQUEST_REJECTED`, `code`) or above
/// the server's GOAWAY ID. At the ID itself is not proof: some servers
/// (the bench's h3 crate) send the last stream they *accepted*, not the
/// first they did not, and a conforming one rejects that stream anyway.
fn unprocessed(req: &Req, goaway: Option<u64>, code: Option<u64>) -> bool {
    let Some(id) = req.stream else {
        return true;
    };
    matches!(req.head, HeadSlot::Pending(_)) && (code == Some(H3_REQUEST_REJECTED) || goaway.is_some_and(|g| id > g))
}

fn set_head(req: &mut Req, r: Result<Block, Failed>) {
    if let HeadSlot::Pending(w) = std::mem::replace(&mut req.head, HeadSlot::Ready(r))
        && let Some(w) = w
    {
        w.wake();
    }
}

fn abort_req(s: &mut State, rid: u64, f: Failed) {
    let Some(req) = s.reqs.get_mut(&rid) else {
        return;
    };
    if matches!(req.head, HeadSlot::Pending(_)) {
        set_head(req, Err(f));
        return;
    }
    if let Sink::Attached { tx, .. } = std::mem::replace(&mut req.sink, Sink::Discard) {
        tx.fail(f.err);
        retire(s, rid);
    } else {
        req.failed = Some(f.err);
        req.remote_done = true;
    }
}

fn retire(s: &mut State, rid: u64) {
    if let Some(r) = s.reqs.remove(&rid)
        && let Some(id) = r.stream
    {
        s.by_stream.remove(&id);
        if !r.remote_done {
            s.conn.reset(id, H3_REQUEST_CANCELLED);
        }
    }
    if s.reqs.is_empty() {
        s.idle_since = Instant::now();
    }
}

/// The connection's driver: receive, timers, certificate check, idle close.
async fn drive(h3: Arc<H3Conn>) {
    // The peer sends at most the max_udp_payload we announce: a longer
    // datagram is cut and dropped.
    let max = super::params::MAX_UDP_PAYLOAD as usize;
    let mut buf = vec![0u8; if h3.sock.coalesces() { super::udp::MAX_COALESCED } else { max }];
    poll_fn(|cx| {
        h3.driver.register(cx.waker());
        let mut s = h3.lock();
        // Receive everything queued.
        loop {
            match h3.sock.poll_recv(cx, &mut buf) {
                Poll::Ready(Ok((n, seg))) => {
                    // A coalesced receive: datagrams of `seg` bytes. Ones
                    // over our announced size are dropped whole (cutting
                    // them at `max` would make datagrams of their pieces).
                    let now = Instant::now();
                    if (1..=max).contains(&seg) {
                        for d in buf[..n].chunks_mut(seg) {
                            s.conn.recv(d, now);
                        }
                    }
                }
                // A datagram longer than the receive slot (cut, dropped), or
                // an ICMP error about an earlier one: loss, not a failure.
                Poll::Ready(Err(e))
                    if matches!(e.raw_os_error(), Some(WSAEMSGSIZE | WSAECONNRESET | WSAENETRESET)) => {}
                Poll::Ready(Err(e)) => {
                    // Nothing armed the readiness: stop here, for everyone.
                    h3.socket_failed(&mut s, &NetError::Connect(format!("QUIC receive: {e}")));
                    break;
                }
                Poll::Pending => break,
            }
        }
        let now = Instant::now();
        if s.conn.timeout().is_some_and(|t| t <= now) {
            s.conn.on_timeout(now);
        }
        if s.ready.is_none() && s.handshake_by <= now {
            h3.open.store(false, Ordering::Release);
            s.conn.close(H3_NO_ERROR);
            h3.fail_all(&mut s, &NetError::timeout(TimeoutPhase::Connect));
        }
        if let Some(j) = s.verify.as_mut()
            && let Poll::Ready(r) = Pin::new(j).poll(cx)
        {
            s.verify = None;
            H3Conn::verified(&mut s, r);
        }
        h3.process(&mut s);
        H3Conn::check_flows(&mut s);
        let idle_at = H3Conn::check_idle(&mut s, now);
        H3Conn::start_queued(&mut s);
        s = h3.flush(s);
        // An unused connection closes after IDLE (or when abandoned).
        if s.reqs.is_empty()
            && s.queued.is_empty()
            && s.conn.is_established()
            && (s.idle_since.elapsed() >= IDLE || !h3.open.load(Ordering::Acquire))
        {
            h3.open.store(false, Ordering::Release);
            s.conn.close(H3_NO_ERROR);
            s = h3.flush(s);
        }
        if s.conn.closed().is_some() || (s.conn.is_closing() && s.reqs.is_empty()) {
            let err = s.error.clone().unwrap_or(NetError::Protocol("HTTP/3 connection closed".into()));
            h3.fail_all(&mut s, &err);
            return Poll::Ready(());
        }
        let unused = (s.reqs.is_empty() && s.conn.is_established()).then(|| s.idle_since + IDLE);
        let handshake = s.ready.is_none().then_some(s.handshake_by);
        if let Some(at) = [s.conn.timeout(), idle_at, unused, handshake].into_iter().flatten().min() {
            let t = s.timer.get_or_insert_with(|| Box::new(rt::sleep_until(at)));
            t.reset(at);
            if Pin::new(&mut **t).poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    })
    .await;
}

use std::future::Future as _;

/// A request's handle on its stream; dropped before [`Self::attach`] it
/// cancels the request.
pub(crate) struct StreamRef {
    conn: Arc<H3Conn>,
    rid: u64,
    attached: bool,
}

impl StreamRef {
    /// The response head.
    pub(crate) fn poll_head(&self, cx: &Context<'_>) -> Poll<Result<Block, Failed>> {
        let mut s = self.conn.lock();
        let error = s.error.clone();
        let Some(req) = s.reqs.get_mut(&self.rid) else {
            return Poll::Ready(Err(Failed {
                err: error.unwrap_or_else(|| NetError::Protocol("HTTP/3 stream closed".into())),
                retry: false,
            }));
        };
        match std::mem::replace(&mut req.head, HeadSlot::Taken) {
            HeadSlot::Ready(r) => Poll::Ready(r),
            HeadSlot::Pending(_) => {
                req.head = HeadSlot::Pending(Some(cx.waker().clone()));
                Poll::Pending
            }
            HeadSlot::Taken => Poll::Ready(Err(Failed {
                err: NetError::Protocol("HTTP/3 head taken twice".into()),
                retry: false,
            })),
        }
    }

    /// Hand the body to the connection (buffered DATA first).
    pub(crate) fn attach(mut self, tx: &ChunkSender, mut inflate: Option<Inflate>) {
        self.attached = true;
        let mut s = self.conn.lock();
        let Some(req) = s.reqs.get_mut(&self.rid) else {
            tx.close();
            return;
        };
        if let Sink::Buffer(chunks) = std::mem::replace(&mut req.sink, Sink::Discard) {
            let corrupt = chunks.into_iter().try_for_each(|c| deliver(tx, inflate.as_mut(), c));
            tx.wake();
            if let Err(e) = corrupt {
                // The rest would only be decoded to be dropped: reset the
                // stream (if it is still open).
                tx.fail(e);
                retire(&mut s, self.rid);
                drop(self.conn.flush(s));
                return;
            }
        }
        // Ended, unless a pause holds decoded input back (the driver's
        // resume ends it).
        if req.remote_done && !held_back(inflate.as_ref()) {
            match req.failed.take() {
                Some(e) => tx.fail(e),
                None => finish(tx, inflate.as_ref()),
            }
            retire(&mut s, self.rid);
            drop(self.conn.flush(s));
            return;
        }
        req.sink = Sink::Attached {
            tx: tx.clone(),
            inflate,
        };
        req.seen = Instant::now();
        req.flow.attach_driver(&dummy_waker(&self.conn));
        drop(s);
        self.conn.driver.wake();
    }
}

/// A waker that wakes the connection's driver (consumer pause / resume /
/// cancel reach it through the request's `Flow`).
fn dummy_waker(conn: &Arc<H3Conn>) -> Waker {
    struct Driver(Arc<H3Conn>);
    impl std::task::Wake for Driver {
        fn wake(self: Arc<Self>) {
            self.0.driver.wake();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.driver.wake();
        }
    }
    Waker::from(Arc::new(Driver(Arc::clone(conn))))
}

impl Drop for StreamRef {
    fn drop(&mut self) {
        if self.attached {
            return;
        }
        let mut s = self.conn.lock();
        retire(&mut s, self.rid);
        drop(self.conn.flush(s));
        self.conn.driver.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ty: u64, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        put_varint(&mut b, ty);
        put_varint(&mut b, payload.len() as u64);
        b.extend_from_slice(payload);
        b
    }

    /// Frames split at every byte boundary still come out whole (HEADERS)
    /// or as the same bytes (DATA); unknown frames are skipped.
    #[test]
    fn frames_reassemble_across_splits() {
        let mut wire = frame(FRAME_HEADERS, b"hdrs");
        wire.extend(frame(0x21, b"grease"));
        wire.extend(frame(FRAME_DATA, b"hello world"));
        wire.extend(frame(FRAME_HEADERS, b"trailer"));
        for cut in 1..wire.len() {
            let mut f = Frames::default();
            let mut items = Vec::new();
            f.feed(&Bytes::copy_from_slice(&wire[..cut]), &mut items).expect("feed");
            f.feed(&Bytes::copy_from_slice(&wire[cut..]), &mut items).expect("feed");
            let mut headers = Vec::new();
            let mut data = Vec::new();
            for i in items {
                match i {
                    Item::Headers(h) => headers.push(h),
                    Item::Data(d) => data.extend_from_slice(&d),
                    Item::Other(..) => panic!("unknown frames are skipped"),
                }
            }
            assert_eq!(headers, vec![b"hdrs".to_vec(), b"trailer".to_vec()], "cut {cut}");
            assert_eq!(data, b"hello world", "cut {cut}");
        }
    }

    /// Random frame streams in random splits: no panic, partial frames
    /// buffer at most one field section, DATA passes through unbuffered.
    #[test]
    fn hostile_frame_streams_are_bounded() {
        let mut rng = super::super::fuzz::Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3_000 {
            let mut wire = Vec::new();
            for _ in 0..rng.below(8) {
                let ty = [0x00, 0x01, 0x04, 0x07, 0x21, 0x02, 0x05, 0x3f][rng.below(8) as usize];
                let len = rng.below(3000) as usize;
                put_varint(&mut wire, ty);
                if rng.below(20) == 0 {
                    put_varint(&mut wire, rng.next() >> 2); // absurd length
                } else {
                    put_varint(&mut wire, len as u64);
                    wire.extend(rng.bytes(len));
                }
            }
            let mut f = Frames::default();
            let mut at = 0;
            while at < wire.len() {
                let n = (1 + rng.below(1500) as usize).min(wire.len() - at);
                let mut items = Vec::new();
                if f.feed(&Bytes::copy_from_slice(&wire[at..at + n]), &mut items).is_err() {
                    break;
                }
                assert!(f.buf.len() <= MAX_FIELD_SECTION as usize + 1500 + 16, "buffered {}", f.buf.len());
                at += n;
            }
        }
        let mut rng = super::super::fuzz::Rng(7);
        for _ in 0..20_000 {
            let _ = check_settings(&rng.some(24));
        }
        assert_eq!(check_settings(&[0x06, 0x01, 0x06, 0x02]), Err(H3_SETTINGS_ERROR), "duplicate");
        assert_eq!(check_settings(&[0x02, 0x00]), Err(H3_SETTINGS_ERROR), "HTTP/2 setting");
        assert_eq!(check_settings(&[0x21, 0x00, 0x06, 0x40, 0x00]), Ok(()), "grease + size");
    }

    /// An HTTP/3 connection over an established QUIC one (handshake done,
    /// no driver: the test drives it), and the server's packet keys.
    fn established() -> (Arc<H3Conn>, super::super::crypto::DirKeys) {
        let (conn, keys) = super::super::conn::tests::established();
        let sock = Udp::connect(&"127.0.0.1:9".parse().expect("addr")).expect("socket");
        let now = Instant::now();
        let h3 = H3Conn::over(conn, sock, now, now);
        h3.lock().ready = Some(Ok(()));
        (h3, keys)
    }

    /// A STREAM frame (offset 0, explicit length, no FIN).
    fn stream_frame(id: u64, data: &[u8]) -> Vec<u8> {
        let mut f = vec![0x0a];
        put_varint(&mut f, id);
        put_varint(&mut f, data.len() as u64);
        f.extend_from_slice(data);
        f
    }

    fn local_close(s: &State) -> Option<u64> {
        s.conn.closing_code()
    }

    fn get() -> Prepared {
        Prepared {
            method: http::Method::GET,
            url: "https://a/".into(),
            uri: "https://a/".parse().expect("uri"),
            headers: http::HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts::default().into(),
            use_cookies: false,
            decompress: false,
            h3: true,
        }
    }

    /// A STREAM frame at `off` (explicit offset and length).
    fn stream_at(id: u64, off: u64, data: &[u8]) -> Vec<u8> {
        let mut f = vec![0x0e];
        put_varint(&mut f, id);
        put_varint(&mut f, off);
        put_varint(&mut f, data.len() as u64);
        f.extend_from_slice(data);
        f
    }

    /// A QPACK representation error fails the connection
    /// (`QPACK_DECOMPRESSION_FAILED`); a decoded but malformed head only
    /// its stream.
    #[test]
    fn qpack_errors_are_scoped() {
        let deliver = super::super::conn::tests::deliver;
        let (h3, keys) = established();
        let mut pn = 0;
        let flow = Arc::new(Flow::default());
        let malformed = h3.open(&get(), "a", &flow).expect("open");
        let mut s = h3.lock();
        // `:status 200` twice.
        deliver(&mut s.conn, &keys, &mut pn, &stream_frame(0, &frame(FRAME_HEADERS, &[0, 0, 0xd9, 0xd9])));
        h3.process(&mut s);
        assert_eq!(local_close(&s), None, "a stream error");
        drop(s);
        assert!(matches!(poll_head(&malformed), Poll::Ready(Err(_))));
        let undecodable = h3.open(&get(), "a", &flow).expect("open");
        let mut s = h3.lock();
        // A dynamic table reference, with capacity 0.
        deliver(&mut s.conn, &keys, &mut pn, &stream_frame(4, &frame(FRAME_HEADERS, &[0, 0, 0x80])));
        h3.process(&mut s);
        assert_eq!(local_close(&s), Some(QPACK_DECOMPRESSION_FAILED));
        drop(s);
        assert!(matches!(poll_head(&undecodable), Poll::Ready(Err(_))));
    }

    fn poll_head(stream: &StreamRef) -> Poll<Result<Block, Failed>> {
        stream.poll_head(&Context::from_waker(Waker::noop()))
    }

    /// Once the head is in and until the body is attached, the rest of
    /// the response stays in QUIC's stream window, not in a buffer here.
    #[test]
    fn a_body_waits_in_the_stream_window_until_attached() {
        let deliver = super::super::conn::tests::deliver;
        let (h3, keys) = established();
        let mut pn = 0;
        let flow = Arc::new(Flow::default());
        let stream = h3.open(&get(), "a", &flow).expect("open");
        let mut first = frame(FRAME_HEADERS, &[0, 0, 0xd9]);
        first.extend(frame(FRAME_DATA, b"abc"));
        let rest = frame(FRAME_DATA, &[7; 4000]);
        let mut s = h3.lock();
        deliver(&mut s.conn, &keys, &mut pn, &stream_at(0, 0, &first));
        h3.process(&mut s);
        deliver(&mut s.conn, &keys, &mut pn, &stream_at(0, first.len() as u64, &rest));
        h3.process(&mut s);
        H3Conn::check_flows(&mut s);
        let buffered: usize = s
            .reqs
            .values()
            .map(|r| match &r.sink {
                Sink::Buffer(v) => v.iter().map(Bytes::len).sum(),
                _ => 0,
            })
            .sum();
        assert_eq!(buffered, 3, "only what came with the head");
        drop(s);
        assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        stream.attach(&tx, None);
        let mut s = h3.lock();
        H3Conn::check_flows(&mut s);
        drop(s);
        let mut got = 0;
        while let Some(Ok(c)) = rt::run(rt::timeout(Duration::from_millis(50), body.next_chunk())).ok().flatten() {
            got += c.len();
        }
        assert_eq!(got, 3 + 4000, "read once attached");
    }

    /// A compressed response whose stream ends while its decode is held
    /// for a paused consumer ends only once the resumes delivered it all.
    #[test]
    fn a_held_decode_ends_the_body_once_through() {
        use super::super::super::inflate::{Coding, tests::drain, tests::zeros};
        const OUT: usize = 1 << 20;
        let deliver = super::super::conn::tests::deliver;
        let (h3, keys) = established();
        let mut pn = 0;
        let flow = Arc::new(Flow::default());
        let stream = h3.open(&get(), "a", &flow).expect("open");
        let mut s = h3.lock();
        let head = frame(FRAME_HEADERS, &[0, 0, 0xd9]);
        deliver(&mut s.conn, &keys, &mut pn, &stream_at(0, 0, &head));
        h3.process(&mut s);
        drop(s);
        assert!(matches!(poll_head(&stream), Poll::Ready(Ok(_))));
        let (tx, mut body) = crate::reactor::BodyStream::pair();
        stream.attach(&tx, Some(Inflate::new(Coding::Deflate)));
        let data = frame(FRAME_DATA, &zeros(OUT));
        let mut fin = vec![0x0f]; // STREAM with offset, length and FIN
        put_varint(&mut fin, 0);
        put_varint(&mut fin, head.len() as u64);
        put_varint(&mut fin, data.len() as u64);
        fin.extend_from_slice(&data);
        let mut s = h3.lock();
        deliver(&mut s.conn, &keys, &mut pn, &fin);
        h3.process(&mut s);
        assert_eq!(s.reqs.len(), 1, "held: not ended yet");
        drop(s);
        let mut total = drain(&mut body);
        while !h3.lock().reqs.is_empty() {
            H3Conn::check_flows(&mut h3.lock());
            total += drain(&mut body);
        }
        assert_eq!(total, OUT);
        assert!(rt::run(body.next_chunk()).is_none(), "ended cleanly");
    }

    /// A push stream is a connection error (`H3_ID_ERROR`): we never send
    /// `MAX_PUSH_ID` (RFC 9114 §4.6); an unknown stream type is not.
    #[test]
    fn push_streams_are_connection_errors() {
        let (h3, keys) = established();
        let mut pn = 0;
        {
            let mut s = h3.lock();
            super::super::conn::tests::deliver(&mut s.conn, &keys, &mut pn, &stream_frame(3, &[0x21, 0]));
            h3.process(&mut s);
            assert_eq!(local_close(&s), None, "an unknown type is only refused");
            super::super::conn::tests::deliver(&mut s.conn, &keys, &mut pn, &stream_frame(7, &[STREAM_PUSH as u8, 0]));
            h3.process(&mut s);
            assert_eq!(local_close(&s), Some(H3_ID_ERROR));
        }
    }

    /// A consumer paused past its idle timeout is not failed on resume:
    /// the clock stood still while it was paused.
    #[test]
    fn idle_clock_restarts_after_a_pause() {
        use crate::reactor::BodyControl as _;
        let (h3, _) = established();
        let flow = Arc::new(Flow::default());
        let mut req = Prepared {
            method: http::Method::GET,
            url: "https://a/".into(),
            uri: "https://a/".parse().expect("uri"),
            headers: http::HeaderMap::new(),
            body: None,
            redirects: crate::Redirects::default(),
            timeouts: crate::Timeouts::default().into(),
            use_cookies: false,
            decompress: false,
            h3: true,
        };
        req.timeouts.idle = Some(Duration::from_secs(1));
        let stream = h3.open(&req, "a", &flow).expect("open");
        let (tx, _body) = crate::reactor::BodyStream::pair();
        {
            let mut s = h3.lock();
            let r = s.reqs.values_mut().next().expect("request");
            set_head(r, Ok(Block::default()));
        }
        stream.attach(&tx, None);
        let t0 = Instant::now();
        let mut s = h3.lock();
        flow.set_paused(true);
        assert_eq!(H3Conn::check_idle(&mut s, t0), None, "paused: no clock");
        flow.set_paused(false);
        let later = t0 + Duration::from_secs(5);
        assert_eq!(H3Conn::check_idle(&mut s, later), Some(later + Duration::from_secs(1)));
        // A pause the driver never saw (no poll while it lasted) counts too.
        flow.set_paused(true);
        flow.set_paused(false);
        let much_later = later + Duration::from_secs(5);
        assert_eq!(
            H3Conn::check_idle(&mut s, much_later),
            Some(much_later + Duration::from_secs(1))
        );
        assert_eq!(s.reqs.len(), 1, "not failed on resume");
    }

    /// Which requests may go again after a GOAWAY or a reset: never sent;
    /// unanswered and rejected or above the ID. Not the one at it (the
    /// ID may be the last accepted), nor an answered one.
    #[test]
    fn replay_needs_proof_it_was_not_processed() {
        let req = |stream: Option<u64>, answered: bool| Req {
            stream,
            request: None,
            head: if answered { HeadSlot::Taken } else { HeadSlot::Pending(None) },
            sink: Sink::Discard,
            frames: Frames::default(),
            remaining: None,
            remote_done: false,
            trailers: false,
            failed: None,
            flow: Arc::default(),
            idle: None,
            seen: Instant::now(),
            resumes: 0,
        };
        assert!(unprocessed(&req(None, false), None, None), "never sent");
        assert!(unprocessed(&req(Some(8), false), Some(4), None), "above the ID");
        assert!(!unprocessed(&req(Some(4), false), Some(4), None), "at the ID");
        assert!(!unprocessed(&req(Some(0), false), Some(4), None), "below it");
        assert!(unprocessed(&req(Some(4), false), Some(4), Some(H3_REQUEST_REJECTED)), "rejected");
        assert!(!unprocessed(&req(Some(4), false), None, Some(H3_REQUEST_CANCELLED)), "reset otherwise");
        assert!(!unprocessed(&req(Some(8), true), Some(4), None), "answered");
    }

    /// A stream may end only between frames: never inside a frame header,
    /// a HEADERS payload, a DATA payload or a skipped frame's.
    #[test]
    fn frames_end_only_on_a_boundary() {
        let parts = [
            frame(FRAME_HEADERS, b"hdrs"),
            frame(0x21, b"grease"),
            frame(FRAME_DATA, b"hello"),
            frame(FRAME_DATA, b""),
        ];
        let wire = parts.concat();
        let mut ends = vec![0];
        for p in &parts {
            ends.push(ends.last().expect("end") + p.len());
        }
        for cut in 0..=wire.len() {
            let mut f = Frames::default();
            f.feed(&Bytes::copy_from_slice(&wire[..cut]), &mut Vec::new()).expect("feed");
            assert_eq!(f.at_boundary(), ends.contains(&cut), "cut {cut}");
        }
    }

    #[test]
    fn oversized_field_sections_are_refused() {
        let mut b = Vec::new();
        put_varint(&mut b, FRAME_HEADERS);
        put_varint(&mut b, MAX_FIELD_SECTION + 1);
        let mut items = Vec::new();
        assert!(Frames::default().feed(&Bytes::from(b), &mut items).is_err(), "too large");
    }
}
