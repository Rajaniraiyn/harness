//! HTTP/3 (RFC 9114) client connection over [`Conn`]: one driver task per
//! connection owns the socket's receive side and the connection's one
//! timer; request tasks open streams under the shared lock and transmit
//! inline (no hop to the driver to send). Responses are pushed into each
//! request's `ChunkSender` by whichever side processes the packet.
//!
//! Control: our control stream carries SETTINGS (QPACK table capacity 0,
//! so no QPACK streams are opened); the server's control stream is read
//! for SETTINGS and GOAWAY; QPACK and unknown peer streams are drained and
//! ignored. Server push is never enabled (no `MAX_PUSH_ID`).

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use atomic_waker::AtomicWaker;
use bytes::Bytes;

use super::conn::{Closed, Conn, Event};
use super::packet::{Reader, put_varint};
use super::params::Local;
use super::qpack;
use super::tls::Credential;
use super::udp::Udp;
use super::super::hpack::Block;
use super::super::inflate::{ACCEPT_ENCODING, Decoder as Inflate};
use super::super::{Failed, Flow};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::reactor::ChunkSender;

const H3_NO_ERROR: u64 = 0x100;
const H3_FRAME_UNEXPECTED: u64 = 0x105;
const H3_REQUEST_CANCELLED: u64 = 0x10c;
const FRAME_DATA: u64 = 0x00;
const FRAME_HEADERS: u64 = 0x01;
const FRAME_SETTINGS: u64 = 0x04;
const FRAME_GOAWAY: u64 = 0x07;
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

/// Incremental HTTP/3 frame reader for one stream.
#[derive(Debug, Default)]
struct Frames {
    /// Partial frame header / HEADERS payload.
    buf: Vec<u8>,
    /// Bytes left in the current DATA frame (streamed, not buffered).
    data_left: u64,
    /// Bytes left in a skipped frame.
    skip_left: u64,
}

enum Item {
    Headers(Vec<u8>),
    Data(Bytes),
    Other(u64, Vec<u8>),
}

impl Frames {
    /// Feed stream bytes; emit complete HEADERS / other frames and DATA
    /// payload pieces.
    fn feed(&mut self, data: &Bytes, out: &mut Vec<Item>) -> Result<(), u64> {
        let mut at = 0;
        while at < data.len() {
            if self.data_left > 0 {
                let n = (self.data_left as usize).min(data.len() - at);
                out.push(Item::Data(data.slice(at..at + n)));
                self.data_left -= n as u64;
                at += n;
                continue;
            }
            if self.skip_left > 0 {
                let n = (self.skip_left as usize).min(data.len() - at);
                self.skip_left -= n as u64;
                at += n;
                continue;
            }
            self.buf.extend_from_slice(&data[at..]);
            at = data.len();
            loop {
                let mut r = Reader::new(&self.buf);
                let (Some(ty), Some(len)) = (r.varint(), r.varint()) else {
                    break;
                };
                let head = r.at;
                if ty == FRAME_DATA {
                    // Stream the payload: what is buffered now, then direct.
                    let have = (self.buf.len() - head) as u64;
                    let n = have.min(len) as usize;
                    if n > 0 {
                        out.push(Item::Data(Bytes::copy_from_slice(&self.buf[head..head + n])));
                    }
                    self.data_left = len - n as u64;
                    self.buf.drain(..head + n);
                    if self.data_left > 0 {
                        break;
                    }
                    continue;
                }
                let keep = ty == FRAME_HEADERS || ty == FRAME_SETTINGS || ty == FRAME_GOAWAY;
                if keep && len > MAX_FIELD_SECTION {
                    return Err(0x101); // H3_GENERAL_PROTOCOL_ERROR (excessive)
                }
                if !keep {
                    // Unknown / reserved frame types are skipped (RFC 9114 §9).
                    let have = (self.buf.len() - head) as u64;
                    let n = have.min(len) as usize;
                    self.skip_left = len - n as u64;
                    self.buf.drain(..head + n);
                    if self.skip_left > 0 {
                        break;
                    }
                    continue;
                }
                let end = head + len as usize;
                if self.buf.len() < end {
                    break;
                }
                let payload = self.buf[head..end].to_vec();
                self.buf.drain(..end);
                out.push(if ty == FRAME_HEADERS {
                    Item::Headers(payload)
                } else {
                    Item::Other(ty, payload)
                });
            }
        }
        Ok(())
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
    /// Encoded HEADERS (+ DATA) frames not yet written.
    request: Option<Vec<u8>>,
    head: HeadSlot,
    sink: Sink,
    frames: Frames,
    remote_done: bool,
    failed: Option<NetError>,
    flow: Arc<Flow>,
    /// The requester went away before attaching.
    discarded: bool,
    /// [`crate::Timeouts::idle`] for the body (the head's is the exchange's).
    idle: Option<Duration>,
    /// Last body bytes (or the attach): the idle clock.
    seen: Instant,
}

/// A peer-initiated unidirectional stream.
#[derive(Debug, Default)]
struct Uni {
    ty: Option<u64>,
    buf: Vec<u8>,
    frames: Frames,
}

struct State {
    conn: Conn,
    reqs: HashMap<u64, Req>,
    by_stream: HashMap<u64, u64>,
    /// Requests waiting for the handshake or a stream credit, in order.
    queued: VecDeque<u64>,
    next_req: u64,
    uni: HashMap<u64, Uni>,
    control_open: bool,
    goaway: Option<u64>,
    error: Option<NetError>,
    /// Requesters waiting for the connection to be usable.
    ready_wakers: Vec<Waker>,
    /// Handshake budget for [`H3Conn::poll_ready`].
    ready: Option<Result<(), NetError>>,
    out: Vec<u8>,
    idle_since: Instant,
    /// The certificate check, while it runs.
    verify: Option<rt::JoinHandle<Result<(), NetError>>>,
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
    /// Start the handshake to `addr` (SNI `host`) and the connection's
    /// driver task; [`Self::poll_ready`] tells when it is usable.
    pub(crate) fn connect(
        cred: Arc<Credential>,
        host: &str,
        addr: SocketAddr,
    ) -> Result<Arc<Self>, NetError> {
        let sock = Udp::connect(&addr).map_err(|e| NetError::Connect(format!("QUIC socket: {e}")))?;
        let now = Instant::now();
        let conn = Conn::new(cred, host, LOCAL, now)?;
        let h3 = Arc::new(Self {
            state: Mutex::new(State {
                conn,
                reqs: HashMap::new(),
                by_stream: HashMap::new(),
                queued: VecDeque::new(),
                next_req: 0,
                uni: HashMap::new(),
                control_open: false,
                goaway: None,
                error: None,
                ready_wakers: Vec::new(),
                ready: None,
                out: Vec::with_capacity(super::conn::MAX_DATAGRAM),
                idle_since: now,
                verify: None,
                timer: None,
            }),
            sock,
            driver: AtomicWaker::new(),
            open: AtomicBool::new(true),
            network: crate::network::current(),
        });
        {
            let mut s = h3.lock();
            h3.flush(&mut s);
        }
        drop(rt::spawn(drive(Arc::clone(&h3))));
        Ok(h3)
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
            s.ready_wakers.push(cx.waker().clone());
            Poll::Pending
        }
    }

    /// Abandon the connection (handshake budget spent, or the client went away).
    pub(crate) fn abort(&self) {
        self.open.store(false, Ordering::Release);
        let mut s = self.lock();
        s.conn.close(H3_NO_ERROR);
        drop(s);
        self.driver.wake();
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
            ["https", authority, path],
            &req.headers,
            req.body.as_ref().map(Bytes::len),
            req.decompress.then_some(ACCEPT_ENCODING),
        );
        let body_len = req.body.as_ref().map_or(0, Bytes::len);
        let mut frames = Vec::with_capacity(block.len() + body_len + 16);
        put_varint(&mut frames, FRAME_HEADERS);
        put_varint(&mut frames, block.len() as u64);
        frames.extend_from_slice(&block);
        if let Some(b) = &req.body {
            put_varint(&mut frames, FRAME_DATA);
            put_varint(&mut frames, b.len() as u64);
            frames.extend_from_slice(b);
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
        s.reqs.insert(
            rid,
            Req {
                stream: None,
                request: Some(frames),
                head: HeadSlot::Pending(None),
                sink: Sink::Buffer(Vec::new()),
                frames: Frames::default(),
                remote_done: false,
                failed: None,
                flow: Arc::clone(flow),
                discarded: false,
                idle: req.timeouts.idle,
                seen: Instant::now(),
            },
        );
        s.queued.push_back(rid);
        Self::start_queued(&mut s);
        self.flush(&mut s);
        drop(s);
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
                s.conn.write(id, &b, false);
                s.control_open = true;
            }
        }
        while let Some(&rid) = s.queued.front() {
            let Some(req) = s.reqs.get(&rid) else {
                s.queued.pop_front();
                continue;
            };
            if req.discarded {
                s.queued.pop_front();
                s.reqs.remove(&rid);
                continue;
            }
            let Some(id) = s.conn.open_bidi() else {
                break; // wait for MAX_STREAMS
            };
            s.queued.pop_front();
            let req = s.reqs.get_mut(&rid).expect("queued request");
            let frames = req.request.take().unwrap_or_default();
            req.stream = Some(id);
            s.by_stream.insert(id, rid);
            s.conn.write(id, &frames, true);
        }
    }

    /// Send everything the connection has ready.
    fn flush(&self, s: &mut State) {
        let now = Instant::now();
        let mut out = std::mem::take(&mut s.out);
        while s.conn.poll_transmit(&mut out, now) {
            if let Err(e) = self.sock.send(&out) {
                s.error.get_or_insert(NetError::Connect(format!("QUIC send: {e}")));
                break;
            }
        }
        s.out = out;
        // Pull the timer in if what was sent needs an earlier deadline;
        // the timer then wakes the driver itself.
        if let (Some(t), Some(at)) = (s.timer.as_deref_mut(), s.conn.timeout())
            && at < t.deadline()
        {
            t.reset(at);
        }
    }

    /// Act on the connection's events: streams' data, handshake, closure.
    fn process(&self, s: &mut State) {
        let events: Vec<Event> = s.conn.events().collect();
        for ev in events {
            match ev {
                Event::HandshakeComplete => match s.conn.tls().verify_job() {
                    Ok(None) => Self::verified(s, Ok(())),
                    Ok(Some(job)) => s.verify = Some(rt::spawn_blocking(job)),
                    Err(e) => Self::verified(s, Err(e)),
                },
                Event::Readable(id) => self.readable(s, id),
                Event::NewUni(id) => {
                    s.uni.insert(id, Uni::default());
                }
                Event::StreamsAvailable => Self::start_queued(s),
                Event::Writable(_) => {}
            }
        }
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
            };
            self.fail_all(s, &err);
        }
    }

    fn verified(s: &mut State, r: Result<(), NetError>) {
        let ok = r.is_ok();
        s.conn.verified(r.clone());
        s.ready = Some(r);
        for w in s.ready_wakers.drain(..) {
            w.wake();
        }
        if ok {
            Self::start_queued(s);
        }
    }

    fn fail_all(&self, s: &mut State, err: &NetError) {
        self.open.store(false, Ordering::Release);
        s.error.get_or_insert_with(|| err.clone());
        if s.ready.is_none() {
            s.ready = Some(Err(err.clone()));
            for w in s.ready_wakers.drain(..) {
                w.wake();
            }
        }
        let rids: Vec<u64> = s.reqs.keys().copied().collect();
        let goaway = s.goaway;
        for rid in rids {
            // Never sent, or at / above the server's GOAWAY ID without an
            // answer: not processed, safe to send again.
            let retry = s.reqs.get(&rid).is_some_and(|r| {
                r.stream.is_none()
                    || (matches!(r.head, HeadSlot::Pending(_))
                        && goaway.is_some_and(|g| r.stream.is_some_and(|st| st >= g)))
            });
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
        } else if s.uni.contains_key(&id) {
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
        let (data, fin, reset) = s.conn.read(id);
        let Some(req) = s.reqs.get_mut(&rid) else {
            return;
        };
        let mut items = Vec::new();
        if let Err(code) = req.frames.feed(&Bytes::from(data), &mut items) {
            s.conn.reset(id, code);
            abort_req(s, rid, NetError::Protocol(format!("HTTP/3 frame error {code:#x}")).into());
            return;
        }
        for item in items {
            let Some(req) = s.reqs.get_mut(&rid) else {
                return;
            };
            match item {
                Item::Headers(b) => {
                    if matches!(req.head, HeadSlot::Pending(_)) {
                        match qpack::decode(&b) {
                            Ok(block) if block.status.is_some_and(|c| c < 200) => {} // 1xx
                            Ok(block) => set_head(req, Ok(block)),
                            Err(e) => {
                                s.conn.reset(id, 0x200); // QPACK_DECOMPRESSION_FAILED
                                abort_req(s, rid, e.into());
                                return;
                            }
                        }
                    }
                    // Trailers: ignored.
                }
                Item::Data(d) => {
                    req.seen = Instant::now();
                    if matches!(req.head, HeadSlot::Pending(_)) {
                        s.conn.reset(id, H3_FRAME_UNEXPECTED);
                        abort_req(s, rid, NetError::Protocol("HTTP/3 DATA before HEADERS".into()).into());
                        return;
                    }
                    match &mut req.sink {
                        Sink::Buffer(v) => v.push(d),
                        Sink::Attached { tx, inflate } => {
                            if let Err(e) = deliver(tx, inflate.as_mut(), d) {
                                tx.fail(e);
                            }
                        }
                        Sink::Discard => {}
                    }
                }
                Item::Other(..) => {}
            }
        }
        let Some(req) = s.reqs.get_mut(&rid) else {
            return;
        };
        // Unanswered and not processed: rejected (H3_REQUEST_REJECTED), or
        // at / above the server's GOAWAY ID. Safe to send again.
        let unprocessed = |code: Option<u64>| {
            matches!(req.head, HeadSlot::Pending(_))
                && (code == Some(0x10b) || s.goaway.is_some_and(|g| id >= g))
        };
        if let Some(code) = reset {
            let err = NetError::Protocol(format!("HTTP/3 stream reset by the server ({code:#x})"));
            let retry = unprocessed(Some(code));
            abort_req(s, rid, Failed { err, retry });
            return;
        }
        if fin {
            let retry = unprocessed(None);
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
                Sink::Attached { tx, inflate } => {
                    finish(&tx, inflate.as_ref());
                    retire(s, rid);
                }
                other => {
                    req.sink = other;
                    if req.discarded {
                        retire(s, rid);
                    }
                }
            }
        }
    }

    fn uni_data(&self, s: &mut State, id: u64) {
        let (data, fin, _) = s.conn.read(id);
        let Some(u) = s.uni.get_mut(&id) else {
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
            u.buf.clear();
        }
        let ty = u.ty.unwrap_or(u64::MAX);
        if ty == 0x00 {
            let mut items = Vec::new();
            if u.frames.feed(&Bytes::from(data), &mut items).is_err() {
                s.conn.close(0x101);
                return;
            }
            for item in items {
                if let Item::Other(FRAME_GOAWAY, p) = item {
                    let last = Reader::new(&p).varint().unwrap_or(0);
                    s.goaway = Some(last);
                    self.open.store(false, Ordering::Release);
                    // Queued requests go to a new connection. Ones already
                    // sent wait for their answer or reset: some servers
                    // send the last accepted stream's ID rather than the
                    // next one, so the ID alone is not proof. If the
                    // connection closes first, those at or above the ID
                    // were not processed and retry (`fail_all`).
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
                }
            }
            if fin {
                s.conn.close(0x104); // H3_CLOSED_CRITICAL_STREAM
            }
        } else if ty != 0x02 && ty != 0x03 {
            // Push or unknown stream type: not ours to read.
            s.conn.reset(id, 0x103); // H3_STREAM_CREATION_ERROR
            s.uni.remove(&id);
        }
    }

    /// Fail attached bodies silent for their idle timeout; the earliest
    /// next such deadline.
    fn check_idle(s: &mut State, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut expired = Vec::new();
        for (&rid, r) in &s.reqs {
            if !matches!(r.sink, Sink::Attached { .. }) || r.flow.paused.load(Ordering::Acquire) {
                continue;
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

    /// Consumer flow: resume reading unpaused streams; reset cancelled ones.
    fn check_flows(s: &mut State) {
        let rids: Vec<(u64, Option<u64>, bool, bool)> = s
            .reqs
            .iter()
            .filter(|(_, r)| matches!(r.sink, Sink::Attached { .. }))
            .map(|(&k, r)| {
                (
                    k,
                    r.stream,
                    r.flow.cancelled.load(Ordering::Acquire),
                    r.flow.paused.load(Ordering::Acquire),
                )
            })
            .collect();
        for (rid, stream, cancelled, paused) in rids {
            if cancelled {
                if let Some(id) = stream {
                    s.conn.reset(id, H3_REQUEST_CANCELLED);
                }
                retire(s, rid);
            } else if !paused && let Some(id) = stream {
                Self::request_data(s, rid, id);
            }
        }
    }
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
        if req.discarded {
            retire(s, rid);
        }
        return;
    }
    if let Sink::Attached { tx, .. } = std::mem::replace(&mut req.sink, Sink::Discard) {
        tx.fail(f.err);
        retire(s, rid);
    } else {
        req.failed = Some(f.err);
        req.remote_done = true;
        if req.discarded {
            retire(s, rid);
        }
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

fn deliver(tx: &ChunkSender, inflate: Option<&mut Inflate>, chunk: Bytes) -> Result<(), NetError> {
    if let Some(z) = inflate {
        z.feed(&chunk, |b| {
            tx.push(b);
        })
    } else {
        tx.push(chunk);
        Ok(())
    }
}

fn finish(tx: &ChunkSender, inflate: Option<&Inflate>) {
    match inflate.map_or(Ok(()), Inflate::finish) {
        Ok(()) => tx.close(),
        Err(e) => tx.fail(e),
    }
}

/// The connection's driver: receive, timers, certificate check, idle close.
async fn drive(h3: Arc<H3Conn>) {
    let mut buf = vec![0u8; 65_536];
    poll_fn(|cx| {
        h3.driver.register(cx.waker());
        let mut s = h3.lock();
        // Receive everything queued.
        while let Poll::Ready(Ok(n)) = h3.sock.poll_recv(cx, &mut buf) {
            s.conn.recv(&mut buf[..n], Instant::now());
        }
        let now = Instant::now();
        if s.conn.timeout().is_some_and(|t| t <= now) {
            s.conn.on_timeout(now);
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
        h3.flush(&mut s);
        // An unused connection closes after IDLE (or when abandoned).
        if s.reqs.is_empty()
            && s.queued.is_empty()
            && s.conn.is_established()
            && (s.idle_since.elapsed() >= IDLE || !h3.open.load(Ordering::Acquire))
        {
            h3.open.store(false, Ordering::Release);
            s.conn.close(H3_NO_ERROR);
            h3.flush(&mut s);
        }
        if s.conn.closed().is_some() || (s.conn.is_closing() && s.reqs.is_empty()) {
            let err = s.error.clone().unwrap_or(NetError::Protocol("HTTP/3 connection closed".into()));
            h3.fail_all(&mut s, &err);
            return Poll::Ready(());
        }
        let mut deadline = match (s.conn.timeout(), idle_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if s.reqs.is_empty() && s.conn.is_established() {
            let idle = s.idle_since + IDLE;
            deadline = Some(deadline.map_or(idle, |d| d.min(idle)));
        }
        if let Some(at) = deadline {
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
            for c in chunks {
                if let Err(e) = deliver(tx, inflate.as_mut(), c) {
                    tx.fail(e);
                }
            }
        }
        if req.remote_done {
            match req.failed.take() {
                Some(e) => tx.fail(e),
                None => finish(tx, inflate.as_ref()),
            }
            retire(&mut s, self.rid);
            self.conn.flush(&mut s);
            return;
        }
        req.sink = Sink::Attached {
            tx: tx.clone(),
            inflate,
        };
        req.seen = Instant::now();
        req.flow.waker.register(&dummy_waker(&self.conn));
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
        if let Some(req) = s.reqs.get_mut(&self.rid) {
            req.sink = Sink::Discard;
            if req.remote_done || req.stream.is_none() {
                retire(&mut s, self.rid);
            } else {
                req.discarded = true;
                retire(&mut s, self.rid);
            }
        }
        self.conn.flush(&mut s);
        drop(s);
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

    #[test]
    fn oversized_field_sections_are_refused() {
        let mut b = Vec::new();
        put_varint(&mut b, FRAME_HEADERS);
        put_varint(&mut b, MAX_FIELD_SECTION + 1);
        let mut items = Vec::new();
        assert!(Frames::default().feed(&Bytes::from(b), &mut items).is_err(), "too large");
    }
}
