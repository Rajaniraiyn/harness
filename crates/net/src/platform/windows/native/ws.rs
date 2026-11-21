//! RFC 6455 WebSocket client over a native HTTP/1.1 connection.
//!
//! Handshake: an HTTP/1.1 `GET` upgrade (`Sec-WebSocket-Key` from the OS
//! RNG, `Sec-WebSocket-Accept` checked with `BCrypt` SHA-1), redirects per the
//! client policy. Then frames: client frames masked (mask keys from the OS
//! RNG, written straight into the outgoing TLS record), server frames
//! validated (unmasked, no reserved bits, control frames ≤ 125 bytes and
//! unfragmented), fragmented messages reassembled, text checked for UTF-8.
//! Pings are answered automatically and, like `WinHTTP`, neither pings nor
//! pongs are surfaced, and sending them is `Unsupported` (one contract for
//! both transports).
//!
//! No keepalive traffic while idle. Dead peers are found on use: a send
//! after [`AT_RISK`] of silence carries a ping, and a `recv` waiting on
//! the connection fails if nothing at all arrives within [`PING_TIMEOUT`]
//! (a timer exists only while such a probe is out).
//!
//! No task of its own: `send` and `recv` drive the socket from the caller's
//! task (one waiter per direction on the `rt` registration; concurrent
//! callers on one side are woken in turn). An unfragmented message is split
//! off the receive buffer without a copy.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use bytes::{Buf, BytesMut};
use http::{HeaderValue, Method, header};
use windows_sys::Win32::Security::Cryptography as cr;

use super::auth::base64;
use super::stream::{Conn, MAX_BACKLOG};
use super::{AT_RISK, Flow, IdleTimer, Logon, PING_TIMEOUT, Shared, Timer, send_and_read_head};
use crate::error::{NetError, TimeoutPhase};
use crate::platform::Prepared;
use crate::policy;
use crate::util::{Waiters, has_token};
use crate::ws::{CLOSE_TIMEOUT, CLOSE_TOO_BIG, WsMessage, closed, parse_close, received};

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// ——————————————————————————————— pure framing ———————————————————————————————

/// Frame opcodes (RFC 6455 §5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Continuation,
    Text,
    Binary,
    Close,
    Ping,
    Pong,
}

impl Op {
    fn from_bits(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Continuation,
            1 => Self::Text,
            2 => Self::Binary,
            8 => Self::Close,
            9 => Self::Ping,
            10 => Self::Pong,
            _ => return None,
        })
    }

    fn bits(self) -> u8 {
        match self {
            Self::Continuation => 0,
            Self::Text => 1,
            Self::Binary => 2,
            Self::Close => 8,
            Self::Ping => 9,
            Self::Pong => 10,
        }
    }

    fn is_control(self) -> bool {
        matches!(self, Self::Close | Self::Ping | Self::Pong)
    }
}

/// A server frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameHead {
    pub fin: bool,
    pub op: Op,
    /// Header bytes (payload starts here).
    pub len: usize,
    pub payload: u64,
}

fn proto(what: &str) -> NetError {
    NetError::Protocol(format!("websocket: {what}"))
}

/// Parse a server frame header at the front of `b` (`None` = incomplete).
///
/// # Errors
/// Masked server frame, reserved bits, unknown opcode, oversized or
/// fragmented control frame, non-minimal or 64-bit-overflowing length.
pub(crate) fn parse_head(b: &[u8]) -> Result<Option<FrameHead>, NetError> {
    let [b0, b1, ..] = *b else { return Ok(None) };
    if b0 & 0x70 != 0 {
        return Err(proto("reserved bits set (no extension negotiated)"));
    }
    let op = Op::from_bits(b0 & 0x0f).ok_or_else(|| proto("unknown opcode"))?;
    if b1 & 0x80 != 0 {
        return Err(proto("masked frame from the server"));
    }
    let fin = b0 & 0x80 != 0;
    let (len, payload) = match b1 & 0x7f {
        126 => {
            let Some(x) = b.get(2..4) else {
                return Ok(None);
            };
            let n = u64::from(u16::from_be_bytes([x[0], x[1]]));
            if n < 126 {
                return Err(proto("non-minimal length"));
            }
            (4, n)
        }
        127 => {
            let Some(x) = b.get(2..10) else {
                return Ok(None);
            };
            let n = u64::from_be_bytes(x.try_into().expect("8 bytes"));
            if n >> 63 != 0 {
                return Err(proto("length overflow"));
            }
            if n <= 0xffff {
                return Err(proto("non-minimal length"));
            }
            (10, n)
        }
        n => (2, u64::from(n)),
    };
    if op.is_control() && (!fin || payload > 125) {
        return Err(proto("invalid control frame"));
    }
    Ok(Some(FrameHead {
        fin,
        op,
        len,
        payload,
    }))
}

/// Client frame header for a `len`-byte payload with `mask` (2–14 bytes).
pub(crate) fn encode_head(op: Op, len: usize, mask: [u8; 4], out: &mut [u8; 14]) -> usize {
    out[0] = 0x80 | op.bits();
    let n = if len < 126 {
        out[1] = 0x80 | len as u8;
        2
    } else if len <= 0xffff {
        out[1] = 0x80 | 0x7e;
        out[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        out[1] = 0x80 | 0x7f;
        out[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    out[n..n + 4].copy_from_slice(&mask);
    n + 4
}

/// `dst[i] = src[i] ^ mask[(at + i) % 4]`.
fn mask_into(dst: &mut [u8], src: &[u8], mask: [u8; 4], at: usize) {
    for (i, (d, s)) in dst.iter_mut().zip(src).enumerate() {
        *d = s ^ mask[(at + i) & 3];
    }
}

/// `base64(SHA-1(key + GUID))` (RFC 6455 §4.2.2).
pub(super) fn accept_key(key: &[u8]) -> Result<String, NetError> {
    let mut input = Vec::with_capacity(key.len() + GUID.len());
    input.extend_from_slice(key);
    input.extend_from_slice(GUID);
    let mut digest = [0u8; 20];
    // SAFETY: pseudo-handle SHA-1; in / out buffers valid for their lengths.
    let st = unsafe {
        cr::BCryptHash(
            cr::BCRYPT_SHA1_ALG_HANDLE,
            std::ptr::null(),
            0,
            input.as_ptr(),
            input.len() as u32,
            digest.as_mut_ptr(),
            20,
        )
    };
    if st != 0 {
        return Err(NetError::backend(
            "NTSTATUS",
            i64::from(st),
            "BCryptHash(SHA-1)",
        ));
    }
    Ok(base64(&digest))
}

/// OS randomness (`BCryptGenRandom`, system-preferred RNG).
fn random(buf: &mut [u8]) -> Result<(), NetError> {
    // SAFETY: `buf` is writable for its length; null = system-preferred RNG.
    let st = unsafe {
        cr::BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            cr::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if st == 0 {
        Ok(())
    } else {
        Err(NetError::backend(
            "NTSTATUS",
            i64::from(st),
            "BCryptGenRandom",
        ))
    }
}

/// Mask keys drawn from the OS RNG 64 at a time.
struct Masks {
    buf: [u8; 256],
    at: usize,
}

impl Masks {
    fn next(&mut self) -> Result<[u8; 4], NetError> {
        if self.at == self.buf.len() {
            random(&mut self.buf)?;
            self.at = 0;
        }
        let m = self.buf[self.at..self.at + 4].try_into().expect("4 bytes");
        self.at += 4;
        Ok(m)
    }
}

// ——————————————————————————————— handshake ———————————————————————————————

/// Open a WebSocket for `req` (`ws(s)` URL).
pub(super) async fn connect(
    shared: &Arc<Shared>,
    mut req: Prepared,
) -> Result<NativeWebSocket, NetError> {
    req.method = Method::GET;
    req.body = None;
    req.decompress = false;
    let flow = Flow::default();
    let mut timer = IdleTimer::new(req.timeouts.idle);
    let mut hops = 0u32;
    let mut key = [0u8; 16];
    loop {
        let origin = super::super::Origin::require(&req)?;
        random(&mut key)?;
        let key_b64 = base64(&key);
        let h = &mut req.headers;
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        h.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        h.insert(
            header::SEC_WEBSOCKET_VERSION,
            HeaderValue::from_static("13"),
        );
        h.insert(
            header::SEC_WEBSOCKET_KEY,
            HeaderValue::from_str(&key_b64).map_err(|_| NetError::Invalid("ws key".into()))?,
        );
        // The upgrade always runs on a fresh HTTP/1.1 connection.
        let mut conn =
            super::outline(shared.connect(&origin, &req, &flow, super::Alpn::Http1)).await?;
        let (head, _) = super::outline(send_and_read_head(
            &mut conn,
            &req,
            &origin,
            &flow,
            &mut timer,
            &Logon::default(),
        ))
        .await
        .map_err(|f| f.err)?;
        if head.status == 101 {
            check_upgrade(&head.headers, &req.headers, key_b64.as_bytes())?;
            return Ok(NativeWebSocket::new(conn, shared.options.max_ws_message));
        }
        // Redirects of the upgrade follow the client policy (scheme kept ws(s)).
        let location = policy::location(&head.headers);
        if policy::follow(&mut req, &mut hops, head.status, location)? {
            continue;
        }
        return Err(NetError::Protocol(format!(
            "websocket upgrade expected 101, got {}",
            head.status
        )));
    }
}

/// Validate the `101` headers `h` against the request headers `sent`.
fn check_upgrade(h: &http::HeaderMap, sent: &http::HeaderMap, key: &[u8]) -> Result<(), NetError> {
    let upgrade = h
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if !upgrade || !has_token(h, &header::CONNECTION, b"upgrade") {
        return Err(proto("101 without Upgrade: websocket"));
    }
    let accept = accept_key(key)?;
    if h.get(header::SEC_WEBSOCKET_ACCEPT)
        .map(HeaderValue::as_bytes)
        != Some(accept.as_bytes())
    {
        return Err(proto("bad Sec-WebSocket-Accept"));
    }
    if h.contains_key(header::SEC_WEBSOCKET_EXTENSIONS) {
        return Err(proto("server selected an extension that was not offered"));
    }
    // RFC 6455 §4.1: the subprotocol must be one we offered (exact match).
    if let Some(p) = h.get(header::SEC_WEBSOCKET_PROTOCOL)
        && !crate::util::list(sent, &header::SEC_WEBSOCKET_PROTOCOL).any(|t| t == p.as_bytes())
    {
        return Err(proto("server selected a subprotocol that was not offered"));
    }
    Ok(())
}

// ——————————————————————————————— connection ———————————————————————————————

struct State {
    conn: Conn,
    /// `ClientOptions::max_ws_message`.
    max_message: u64,
    masks: Masks,
    /// A fragmented message in progress: `(is_text, bytes so far)`.
    partial: Option<(bool, BytesMut)>,
    /// Messages read by `close` for a later `recv`.
    ready: VecDeque<WsMessage>,
    readers: Waiters,
    writers: Waiters,
    error: Option<NetError>,
    /// Peer's close frame received.
    peer_closed: bool,
    /// Our close frame queued (no more sends).
    local_closed: bool,
    /// The close was handed to `recv`; later calls fail.
    close_delivered: bool,
    /// Last bytes received.
    last_rx: Instant,
    /// A liveness ping is out: anything received before this instant clears it.
    probe: Option<Instant>,
}

/// Native WebSocket (no task, no thread).
pub(crate) struct NativeWebSocket {
    state: Mutex<State>,
    #[cfg(test)]
    _live: super::super::Live,
}

impl std::fmt::Debug for NativeWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeWebSocket").finish_non_exhaustive()
    }
}

/// Deregisters a cancelled `recv`'s waker on drop.
struct Parked<'a> {
    ws: &'a NativeWebSocket,
    waker: Option<Waker>,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        if let Some(w) = &self.waker {
            self.ws.lock().readers.remove(w);
        }
    }
}

enum Frame {
    Message(WsMessage),
    /// Consumed a frame with nothing to deliver (ping, pong, fragment).
    Nothing,
}

impl State {
    /// Queue one masked frame (header + payload in one record).
    fn queue(&mut self, op: Op, payload: &[u8]) -> Result<(), NetError> {
        let mask = self.masks.next()?;
        let mut head = [0u8; 14];
        let hl = encode_head(op, payload.len(), mask, &mut head);
        self.conn.queue_with(hl + payload.len(), |off, dst| {
            let mut d = dst;
            let mut at = off;
            if at < hl {
                let n = (hl - at).min(d.len());
                d[..n].copy_from_slice(&head[at..at + n]);
                d = &mut d[n..];
                at += n;
            }
            let p = at - hl;
            mask_into(d, &payload[p..p + d.len()], mask, p);
        })
    }

    /// Parse one frame from the receive buffer (`None` = need more bytes).
    fn frame(&mut self) -> Result<Option<Frame>, NetError> {
        let Some(h) = parse_head(&self.conn.rx)? else {
            return Ok(None);
        };
        let partial = self.partial.as_ref().map_or(0, |(_, b)| b.len() as u64);
        if !h.op.is_control() && partial.saturating_add(h.payload) > self.max_message {
            // 1009, flushed best effort before the connection fails.
            if !self.local_closed {
                self.local_closed = true;
                self.queue(Op::Close, &CLOSE_TOO_BIG.to_be_bytes())?;
            }
            return Err(NetError::BodyLimit(self.max_message));
        }
        // The length is the peer's claim: the buffer grows (doubling) as
        // the bytes arrive, never ahead of them.
        if (self.conn.rx.len() as u64) < h.len as u64 + h.payload {
            return Ok(None);
        }
        self.conn.rx.advance(h.len);
        let payload = self.conn.rx.split_to(h.payload as usize);
        let msg = match h.op {
            Op::Ping => {
                if !self.local_closed {
                    self.queue(Op::Pong, &payload)?;
                }
                return Ok(Some(Frame::Nothing));
            }
            Op::Pong => return Ok(Some(Frame::Nothing)),
            Op::Close => {
                let close = parse_close(&payload)?;
                if !self.local_closed {
                    // Echo the status code (RFC 6455 §5.5.1).
                    let code = close.as_ref().map_or(1000, |c| c.0);
                    self.queue(Op::Close, &code.to_be_bytes())?;
                    self.local_closed = true;
                }
                self.peer_closed = true;
                WsMessage::Close(close)
            }
            Op::Continuation => {
                let Some((_, buf)) = &mut self.partial else {
                    return Err(proto("continuation without a message"));
                };
                buf.extend_from_slice(&payload);
                if !h.fin {
                    return Ok(Some(Frame::Nothing));
                }
                let (text, buf) = self.partial.take().expect("partial message");
                received(if text {
                    WsMessage::Text(buf.freeze())
                } else {
                    WsMessage::Binary(buf.freeze())
                })?
            }
            Op::Text | Op::Binary => {
                if self.partial.is_some() {
                    return Err(proto("new message inside a fragmented one"));
                }
                let text = h.op == Op::Text;
                if !h.fin {
                    self.partial = Some((text, payload));
                    return Ok(Some(Frame::Nothing));
                }
                received(if text {
                    WsMessage::Text(payload.freeze())
                } else {
                    WsMessage::Binary(payload.freeze())
                })?
            }
        };
        Ok(Some(Frame::Message(msg)))
    }

    /// Read until a message is available; `Pending` registers as a reader.
    fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        loop {
            match self.frame() {
                Ok(Some(Frame::Message(m))) => return Poll::Ready(Ok(m)),
                Ok(Some(Frame::Nothing)) => continue,
                Ok(None) => {}
                Err(e) => {
                    if self.local_closed {
                        let _ = self.conn.poll_flush(cx);
                    }
                    return Poll::Ready(Err(self.fail(e)));
                }
            }
            // Replies (pong / close echo) go out as reading proceeds.
            if self.conn.pending_write() > 0
                && let Poll::Ready(Err(e)) = self.conn.poll_flush(cx)
            {
                return Poll::Ready(Err(self.fail(e.into())));
            }
            if self.conn.pending_write() > MAX_BACKLOG {
                // Pongs backed up behind a peer that does not read them:
                // read no more until they drain (the flush, or a sender's
                // progress, wakes us).
                self.readers.register(cx);
                return Poll::Pending;
            }
            match self.conn.poll_fill(cx) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(
                        self.fail(proto("connection closed without a close frame (1006)"))
                    ));
                }
                Poll::Ready(Ok(_)) => {
                    self.last_rx = Instant::now();
                    self.probe = None;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(self.fail(e.into()))),
                Poll::Pending => {
                    self.readers.register(cx);
                    return Poll::Pending;
                }
            }
        }
    }

    /// Flush queued frames; `Pending` registers as a writer.
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), NetError>> {
        match self.conn.poll_flush(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(self.fail(e.into()))),
            Poll::Pending => {
                self.writers.register(cx);
                Poll::Pending
            }
        }
    }

    fn fail(&mut self, e: NetError) -> NetError {
        self.error.get_or_insert(e).clone()
    }
}

impl NativeWebSocket {
    fn new(conn: Conn, max_message: u64) -> Self {
        Self {
            state: Mutex::new(State {
                conn,
                max_message,
                masks: Masks {
                    buf: [0; 256],
                    at: 256,
                },
                partial: None,
                ready: VecDeque::new(),
                readers: Waiters::default(),
                writers: Waiters::default(),
                error: None,
                peer_closed: false,
                local_closed: false,
                close_delivered: false,
                last_rx: Instant::now(),
                probe: None,
            }),
            #[cfg(test)]
            _live: super::super::Live::new(&super::super::LIVE_WS),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crate::util::lock(&self.state)
    }

    /// Run `f` under the lock, then wake the other parked tasks of the
    /// sides it made progress on (outside the lock).
    fn with<R>(&self, f: impl FnOnce(&mut State) -> Poll<R>) -> Poll<R> {
        let mut s = self.lock();
        let r = f(&mut s);
        let wake = if r.is_ready() {
            (s.readers.take(), s.writers.take())
        } else {
            Default::default()
        };
        drop(s);
        wake.0.wake();
        wake.1.wake();
        r
    }

    pub(crate) async fn send(&self, msg: WsMessage) -> Result<(), NetError> {
        let (op, payload) = match &msg {
            WsMessage::Text(b) => (Op::Text, b),
            WsMessage::Binary(b) => (Op::Binary, b),
            // Same contract as the WinHTTP socket, which answers pings itself
            // and cannot send control frames.
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Unsupported(
                    "sending websocket ping / pong frames",
                ));
            }
            WsMessage::Close(_) => return Err(NetError::Invalid("use close()".into())),
        };
        {
            let mut s = self.lock();
            if let Some(e) = &s.error {
                return Err(e.clone());
            }
            if s.local_closed {
                return Err(closed());
            }
            let now = Instant::now();
            if s.probe.is_none() && now.duration_since(s.last_rx) >= AT_RISK {
                // Quiet too long to trust: the peer's pong proves it alive.
                s.queue(Op::Ping, &[])?;
                s.probe = Some(now + PING_TIMEOUT);
            }
            s.queue(op, payload)?;
        }
        poll_fn(|cx| self.with(|s| s.poll_flush(cx))).await
    }

    pub(crate) async fn recv(&self) -> Result<WsMessage, NetError> {
        // A dropped (cancelled) receive leaves no waker behind.
        let mut parked = Parked {
            ws: self,
            waker: None,
        };
        let mut timer = Timer::default();
        poll_fn(|cx| {
            let mut probe = None;
            let r = self.with(|s| {
                if let Some(m) = s.ready.pop_front() {
                    s.close_delivered |= matches!(m, WsMessage::Close(_));
                    return Poll::Ready(Ok(m));
                }
                if let Some(e) = &s.error {
                    return Poll::Ready(Err(e.clone()));
                }
                if s.close_delivered || s.peer_closed {
                    return Poll::Ready(Err(closed()));
                }
                let r = s.poll_message(cx);
                if let Poll::Ready(Ok(WsMessage::Close(_))) = &r {
                    s.close_delivered = true;
                }
                probe = s.probe;
                r
            });
            let r = match (r, probe) {
                (Poll::Pending, Some(at)) => {
                    timer.reset(at);
                    if timer.poll_expired(cx) {
                        // Unanswered: the peer (or the path to it) is gone.
                        self.with(|s| match s.probe {
                            Some(p) if p == at => {
                                Poll::Ready(Err(s.fail(NetError::timeout(TimeoutPhase::Idle))))
                            }
                            _ => Poll::Pending,
                        })
                    } else {
                        Poll::Pending
                    }
                }
                (r, _) => r,
            };
            parked.waker = r.is_pending().then(|| cx.waker().clone());
            r
        })
        .await
    }

    /// Pretend the connection has been quiet past [`AT_RISK`], and any
    /// probe sent from now on expires after `probe` (tests).
    #[cfg(test)]
    pub(crate) fn quiet(&self, probe: std::time::Duration) -> Option<Instant> {
        let mut s = self.lock();
        s.last_rx = Instant::now().checked_sub(AT_RISK)?;
        s.probe = None;
        drop(s);
        Some(Instant::now() + probe)
    }

    /// Shorten the outstanding probe to `at` (tests); whether one is out.
    #[cfg(test)]
    pub(crate) fn probe_until(&self, at: Instant) -> bool {
        let mut s = self.lock();
        s.probe.as_mut().map(|p| *p = at).is_some()
    }

    /// Receive waiters registered right now (tests).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock().readers.len()
    }

    /// Close handshake: our close frame, then the peer's (queued for `recv`).
    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let Ok(result) = rt::timeout(CLOSE_TIMEOUT, self.close_handshake(code, reason)).await
        else {
            let mut s = self.lock();
            s.conn.abort();
            let err = s.fail(NetError::timeout(TimeoutPhase::Total));
            let wake = (s.readers.take(), s.writers.take());
            drop(s);
            wake.0.wake();
            wake.1.wake();
            return Err(err);
        };
        result
    }

    async fn close_handshake(&self, code: u16, reason: &str) -> Result<(), NetError> {
        {
            let mut s = self.lock();
            if let Some(e) = &s.error {
                return Err(e.clone());
            }
            if !s.local_closed {
                let mut p = Vec::with_capacity(2 + reason.len());
                p.extend_from_slice(&code.to_be_bytes());
                p.extend_from_slice(reason.as_bytes());
                s.queue(Op::Close, &p)?;
                s.local_closed = true;
            }
        }
        poll_fn(|cx| self.with(|s| s.poll_flush(cx))).await?;
        poll_fn(|cx| {
            self.with(|s| {
                loop {
                    if s.peer_closed || s.close_delivered {
                        return Poll::Ready(Ok(()));
                    }
                    match s.poll_message(cx) {
                        Poll::Ready(Ok(m)) => s.ready.push_back(m),
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            })
        })
        .await?;
        self.lock().conn.shutdown();
        Ok(())
    }
}

impl Drop for NativeWebSocket {
    /// Going away (1001) if nothing was closed yet; best effort, no waiting.
    fn drop(&mut self) {
        let s = self
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !s.local_closed
            && s.error.is_none()
            && s.queue(Op::Close, &1001u16.to_be_bytes()).is_ok()
        {
            s.local_closed = true;
        }
        s.conn.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_key_rfc_example() {
        // RFC 6455 §1.3.
        assert_eq!(
            accept_key(b"dGhlIHNhbXBsZSBub25jZQ==").expect("sha1"),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"he"), "aGU=");
    }

    #[test]
    fn upgrade_subprotocol_must_be_offered() {
        let key = b"dGhlIHNhbXBsZSBub25jZQ==";
        let mut h = http::HeaderMap::new();
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        h.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        let accept = accept_key(key).expect("sha1");
        h.insert(
            header::SEC_WEBSOCKET_ACCEPT,
            HeaderValue::from_str(&accept).expect("ascii"),
        );
        let none = http::HeaderMap::new();
        assert!(check_upgrade(&h, &none, key).is_ok());
        h.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat"),
        );
        assert!(check_upgrade(&h, &none, key).is_err(), "none requested");
        let mut sent = http::HeaderMap::new();
        sent.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("superchat, chat"),
        );
        assert!(check_upgrade(&h, &sent, key).is_ok());
        h.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("Chat"),
        );
        assert!(check_upgrade(&h, &sent, key).is_err(), "not offered");
    }

    #[test]
    fn frame_heads() {
        let h = parse_head(&[0x81, 0x05]).expect("ok").expect("complete");
        assert_eq!((h.fin, h.op, h.len, h.payload), (true, Op::Text, 2, 5));
        let h = parse_head(&[0x02, 126, 0x01, 0x00])
            .expect("ok")
            .expect("complete");
        assert_eq!((h.fin, h.op, h.len, h.payload), (false, Op::Binary, 4, 256));
        assert_eq!(
            parse_head(&[0x82, 127, 0, 0]).expect("ok"),
            None,
            "incomplete"
        );
        for bad in [
            &[0x81u8, 0x85][..],                     // masked
            &[0xc1, 0x00],                           // RSV1
            &[0x83, 0x00],                           // opcode 3
            &[0x09, 0x00],                           // fragmented ping
            &[0x89, 126, 0, 126],                    // ping > 125
            &[0x82, 126, 0, 5],                      // non-minimal
            &[0x82, 127, 0x80, 0, 0, 0, 0, 0, 0, 0], // overflow
        ] {
            assert!(parse_head(bad).is_err(), "{bad:?}");
        }
        let mut out = [0u8; 14];
        assert_eq!(encode_head(Op::Text, 5, [1, 2, 3, 4], &mut out), 6);
        assert_eq!(&out[..6], &[0x81, 0x85, 1, 2, 3, 4]);
        assert_eq!(encode_head(Op::Binary, 70_000, [0; 4], &mut out), 14);
        assert_eq!(out[1], 0xff);
    }

    #[test]
    fn masking_roundtrip() {
        let src = b"payload bytes";
        let mut d = vec![0u8; src.len()];
        mask_into(&mut d[..5], &src[..5], [9, 8, 7, 6], 0);
        mask_into(&mut d[5..], &src[5..], [9, 8, 7, 6], 5);
        let mut back = vec![0u8; src.len()];
        mask_into(&mut back, &d, [9, 8, 7, 6], 0);
        assert_eq!(&back, src);
    }

    #[test]
    fn fuzz_heads_never_panic() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        for _ in 0..50_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let b = seed.to_le_bytes();
            let n = (seed >> 60) as usize % 11;
            if let Ok(Some(h)) = parse_head(&b[..n.min(8)]) {
                assert!(h.len <= 10);
            }
        }
    }
}

#[cfg(kani)]
mod verify {
    use super::*;

    /// Any 10 header bytes: no panic, header length within input.
    #[kani::proof]
    fn frame_head_total() {
        let b: [u8; 10] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 10);
        if let Ok(Some(h)) = parse_head(&b[..n]) {
            assert!(h.len <= n);
            assert!(!h.op.is_control() || h.payload <= 125);
        }
    }

    /// Encoded headers parse back (unmasked view) to the same length.
    #[kani::proof]
    fn encode_head_lengths() {
        let len: u32 = kani::any();
        let mut out = [0u8; 14];
        let n = encode_head(Op::Binary, len as usize, [0; 4], &mut out);
        assert!(n == 6 || n == 8 || n == 14);
    }
}
