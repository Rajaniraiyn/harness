//! `WebSockets` on curl's `curl_ws_*` (a `CONNECT_ONLY = 2` easy handle that
//! stays on the multi): the reactor's per-socket state and the
//! [`WsTransport`] the core drives.

use std::collections::VecDeque;
use std::ffi::{c_short, c_uint};
use std::future::poll_fn;
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};

use super::ffi::{
    CURL_WAIT_POLLIN, CURL_WAIT_POLLOUT, CURLE_AGAIN, CURLE_GOT_NOTHING, CURLE_OK, CURLWS_BINARY,
    CURLWS_CLOSE, CURLWS_CONT, CURLWS_PING, CURLWS_PONG, CURLWS_TEXT, Easy, SList, Socket, WsFrame,
    WsRecv, WsSend, map_code,
};
use super::reactor::{Cmd, Handle};
use super::transfer::Jar;
use crate::error::{NetError, TimeoutPhase};
use crate::transport::{BoxFuture, WsTransport};
use crate::util::{Slot, Waiters, oneshot};
use crate::ws::WsMessage;

/// Receive buffer per socket, allocated on the first read.
const WS_BUF: usize = 16 * 1024;

pub(super) struct Ws {
    /// First field: dropped before the buffers below.
    pub(super) easy: Easy,
    pub(super) id: usize,
    pub(super) jar: Jar,
    pub(super) state: WsState,
}

pub(super) enum WsState {
    Connecting {
        headers: SList,
        reply: oneshot::Sender<CurlWs>,
        handle: Arc<Handle>,
        max_message: usize,
    },
    Open(Box<WsOpen>),
}

pub(super) enum WsOp {
    Send(Bytes, c_uint, oneshot::Sender<()>),
    /// A receive or close waits on the [`Inbox`]: read on.
    Want,
}

/// A socket's received messages, shared by the reactor (which reads only
/// while someone waits and nothing is ready) and the `recv` / `close`
/// futures. A message read for a future that is then dropped stays here:
/// cancelling a receive never loses a message.
#[derive(Default)]
pub(super) struct Inbox(Mutex<InboxState>);

#[derive(Default)]
pub(super) struct InboxState {
    ready: VecDeque<WsMessage>,
    /// No message follows the ready ones.
    end: Option<NetError>,
    peer_closed: bool,
    /// `close()` waits for the peer's close: read on, dropping data.
    closing: bool,
    /// A [`WsOp::Want`] is posted and the reactor has not looked since.
    asked: bool,
    waiters: Waiters,
}

impl Inbox {
    fn state(&self) -> MutexGuard<'_, InboxState> {
        crate::util::lock(&self.0)
    }

    /// Reactor: should it read on?
    fn wants(&self) -> bool {
        let mut s = self.state();
        s.asked = false;
        s.end.is_none() && (s.closing || (s.ready.is_empty() && !s.waiters.is_empty()))
    }

    /// Reactor: a message for the waiters (data after our close is dropped).
    fn push(&self, msg: WsMessage) {
        let woken = {
            let mut s = self.state();
            let close = matches!(msg, WsMessage::Close(_));
            if s.closing && !close {
                return;
            }
            if close {
                s.peer_closed = true;
                s.end.get_or_insert_with(crate::ws::closed);
            }
            s.ready.push_back(msg);
            s.waiters.take()
        };
        woken.wake();
    }

    /// Reactor: the socket failed; nothing more arrives.
    fn end(&self, err: NetError) {
        let woken = {
            let mut s = self.state();
            s.end.get_or_insert(err);
            s.waiters.take()
        };
        woken.wake();
    }
}

impl InboxState {
    /// Park `slot`'s future; `true` = ask the reactor to read (once per wait).
    fn park(&mut self, cx: &Context<'_>, slot: &mut Slot) -> bool {
        self.waiters.join(cx, slot);
        !std::mem::replace(&mut self.asked, true)
    }
}

/// An upgraded socket, on the reactor thread.
pub(super) struct WsOpen {
    pub(super) sock: Socket,
    sendq: VecDeque<(Bytes, c_uint, usize, oneshot::Sender<()>)>,
    inbox: Arc<Inbox>,
    /// Reassembly of a fragmented data message and of a split control frame.
    data: BytesMut,
    data_flags: c_uint,
    ctrl: BytesMut,
    buf: Vec<u8>,
    pub(super) want: c_short,
    close_sent: bool,
    peer_closed: bool,
    pub(super) dead: Option<NetError>,
    max_message: usize,
}

impl WsOpen {
    pub(super) fn new(sock: Socket, max_message: usize, inbox: Arc<Inbox>) -> Self {
        Self {
            sock,
            sendq: VecDeque::new(),
            inbox,
            data: BytesMut::new(),
            data_flags: 0,
            ctrl: BytesMut::new(),
            buf: Vec::new(),
            want: 0,
            close_sent: false,
            peer_closed: false,
            dead: None,
            max_message,
        }
    }

    /// Operations fail with `err` from now on; queued frames still flush.
    fn fail(&mut self, err: NetError) {
        self.inbox.end(err.clone());
        self.dead.get_or_insert(err);
    }

    /// The transport is gone: nothing can be sent either.
    pub(super) fn kill(&mut self, err: NetError) {
        self.want = 0; // a dead socket's readiness would spin the reactor
        for (.., reply) in self.sendq.drain(..) {
            reply.complete(Err(err.clone()));
        }
        self.fail(err);
    }

    pub(super) fn has_queued(&self) -> bool {
        !self.sendq.is_empty()
    }

    /// Queue our close frame (once), behind any frame in flight.
    pub(super) fn queue_close(&mut self, payload: Bytes) {
        if !std::mem::replace(&mut self.close_sent, true) {
            let (tx, _rx) = oneshot::channel();
            self.sendq.push_back((payload, CURLWS_CLOSE, 0, tx));
            self.want |= CURL_WAIT_POLLOUT;
        }
    }

    /// A send from the core.
    pub(super) fn op(&mut self, op: WsOp) {
        if let Some(err) = self.dead.clone() {
            if let WsOp::Send(.., reply) = op {
                reply.complete(Err(err));
            }
            return;
        }
        if let WsOp::Send(buf, flags, reply) = op {
            if flags & CURLWS_CLOSE != 0 {
                if self.close_sent {
                    reply.complete(Ok(()));
                    return;
                }
                self.close_sent = true;
            }
            self.sendq.push_back((buf, flags, 0, reply));
        }
    }

    pub(super) fn service(&mut self, easy: &Easy, send: WsSend, recv: WsRecv) {
        self.want = 0;
        self.flush(easy, send);
        self.receive(easy, recv);
    }

    /// Send queued frames in order, without blocking.
    pub(super) fn flush(&mut self, easy: &Easy, send: WsSend) {
        while let Some((buf, flags, off, _)) = self.sendq.front_mut() {
            let rest = &buf[*off..];
            let mut written = 0usize;
            // SAFETY: open connect-only easy on the reactor thread; `rest` is valid.
            let rc = unsafe {
                send(
                    easy.raw(),
                    rest.as_ptr().cast(),
                    rest.len(),
                    &raw mut written,
                    0,
                    *flags,
                )
            };
            match rc {
                CURLE_OK | CURLE_AGAIN => {
                    *off += written.min(rest.len());
                    if rc == CURLE_OK && *off >= buf.len() {
                        if let Some((.., reply)) = self.sendq.pop_front() {
                            reply.complete(Ok(()));
                        }
                    } else if rc == CURLE_AGAIN {
                        self.want |= CURL_WAIT_POLLOUT;
                        break;
                    }
                }
                code => {
                    self.kill(map_code(
                        code,
                        easy.api.strerror(code),
                        0,
                        TimeoutPhase::Idle,
                    ));
                    return;
                }
            }
        }
    }

    /// Read while the inbox wants a message.
    fn receive(&mut self, easy: &Easy, recv: WsRecv) {
        while !self.peer_closed && self.inbox.wants() {
            if self.buf.is_empty() {
                self.buf = vec![0; WS_BUF];
            }
            let mut n = 0usize;
            let mut meta: *const WsFrame = ptr::null();
            // SAFETY: `buf` is writable for its length; curl fills `n` / `meta`.
            let rc = unsafe {
                recv(
                    easy.raw(),
                    self.buf.as_mut_ptr().cast(),
                    self.buf.len(),
                    &raw mut n,
                    &raw mut meta,
                )
            };
            match rc {
                CURLE_OK => {}
                CURLE_AGAIN => {
                    self.want |= CURL_WAIT_POLLIN;
                    return;
                }
                CURLE_GOT_NOTHING => {
                    return self.kill(NetError::Protocol("websocket connection closed".into()));
                }
                code => {
                    return self.kill(map_code(
                        code,
                        easy.api.strerror(code),
                        0,
                        TimeoutPhase::Idle,
                    ));
                }
            }
            // SAFETY: on CURLE_OK curl points `meta` at frame info valid
            // until the next call.
            let Some(frame) = (unsafe { meta.as_ref() }) else {
                return self.kill(NetError::Protocol("curl_ws_recv: missing frame".into()));
            };
            let (flags, bytesleft) = (frame.flags as c_uint, frame.bytesleft);
            let chunk = &self.buf[..n.min(self.buf.len())];
            if flags & (CURLWS_CLOSE | CURLWS_PING | CURLWS_PONG) != 0 {
                self.ctrl.extend_from_slice(chunk);
                if bytesleft > 0 {
                    continue;
                }
                let payload = self.ctrl.split().freeze();
                // curl answers pings itself: only the close is a message.
                if flags & CURLWS_CLOSE != 0 {
                    let close = match crate::ws::parse_close(&payload) {
                        Ok(close) => close,
                        Err(e) => return self.kill(e),
                    };
                    self.peer_closed = true;
                    // Echo the close (RFC 6455 §5.5.1).
                    self.queue_close(close.as_ref().map_or_else(Bytes::new, |(code, _)| {
                        Bytes::copy_from_slice(&code.to_be_bytes())
                    }));
                    self.inbox.push(WsMessage::Close(close));
                }
                continue;
            }
            if self.data.is_empty() {
                self.data_flags = flags;
            }
            if self.data.len() + chunk.len() > self.max_message {
                self.queue_close(Bytes::copy_from_slice(
                    &crate::ws::CLOSE_TOO_BIG.to_be_bytes(),
                ));
                return self.fail(NetError::BodyLimit(self.max_message as u64));
            }
            self.data.extend_from_slice(chunk);
            if bytesleft > 0 || flags & CURLWS_CONT != 0 {
                continue;
            }
            let payload = self.data.split().freeze();
            let msg = if self.data_flags & CURLWS_TEXT != 0 {
                WsMessage::Text(payload)
            } else {
                WsMessage::Binary(payload)
            };
            match crate::ws::validate_received(msg) {
                Ok(msg) => self.inbox.push(msg),
                Err(e) => return self.kill(e),
            }
        }
    }
}

/// A `WebSocket` served by the client's reactor.
pub(super) struct CurlWs {
    pub(super) id: usize,
    pub(super) handle: Arc<Handle>,
    pub(super) inbox: Arc<Inbox>,
}

impl std::fmt::Debug for CurlWs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CurlWs")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl CurlWs {
    async fn op_send(&self, buf: Bytes, flags: c_uint) -> Result<(), NetError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .post(Cmd::Ws(self.id, WsOp::Send(buf, flags, tx)))?;
        rx.await
    }

    async fn send_message(&self, message: WsMessage) -> Result<(), NetError> {
        let (buf, flags) = match message {
            WsMessage::Text(b) => (b, CURLWS_TEXT),
            WsMessage::Binary(b) => (b, CURLWS_BINARY),
            WsMessage::Ping(b) => (b, CURLWS_PING),
            WsMessage::Pong(b) => (b, CURLWS_PONG),
            _ => return Err(NetError::Invalid("close via WsConnection::close".into())),
        };
        self.op_send(buf, flags).await
    }

    /// Wait on the inbox until `ready` answers.
    async fn wait<T>(
        &self,
        mut ready: impl FnMut(&mut InboxState) -> Option<Result<T, NetError>>,
    ) -> Result<T, NetError> {
        let mut parked = Parked {
            inbox: &self.inbox,
            slot: Slot::default(),
        };
        poll_fn(|cx| {
            let ask = {
                let mut s = self.inbox.state();
                if let Some(out) = ready(&mut s) {
                    return Poll::Ready(out);
                }
                s.park(cx, &mut parked.slot)
            };
            if ask && let Err(e) = self.handle.post(Cmd::Ws(self.id, WsOp::Want)) {
                return Poll::Ready(Err(e));
            }
            Poll::Pending
        })
        .await
    }

    async fn recv_message(&self) -> Result<WsMessage, NetError> {
        self.wait(|s| {
            if let Some(msg) = s.ready.pop_front() {
                return Some(Ok(msg));
            }
            s.end.clone().map(Err)
        })
        .await
    }

    /// Our close frame, then the peer's, within [`crate::ws::CLOSE_TIMEOUT`].
    async fn close_handshake(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason.as_bytes());
        let handshake = async {
            self.op_send(Bytes::from(payload), CURLWS_CLOSE).await?;
            self.wait(|s| {
                if s.peer_closed {
                    return Some(Ok(()));
                }
                if let Some(e) = &s.end {
                    return Some(Err(e.clone()));
                }
                s.closing = true;
                None
            })
            .await
        };
        crate::rtx::timeout(crate::ws::CLOSE_TIMEOUT, handshake)
            .await
            .unwrap_or_else(|_| Err(NetError::timeout(TimeoutPhase::Total)))
    }
}

impl WsTransport for CurlWs {
    fn send(&self, m: WsMessage) -> BoxFuture<'_, Result<(), NetError>> {
        Box::pin(self.send_message(m))
    }

    fn recv(&self) -> BoxFuture<'_, Result<WsMessage, NetError>> {
        Box::pin(self.recv_message())
    }

    fn close(&self, code: u16, reason: &str) -> BoxFuture<'_, Result<(), NetError>> {
        let reason = reason.to_owned();
        Box::pin(async move { self.close_handshake(code, &reason).await })
    }
}

impl Drop for CurlWs {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::WsDrop(self.id));
    }
}

/// A `recv` / `close` future's waiter entry; it leaves when the future is
/// dropped.
struct Parked<'a> {
    inbox: &'a Inbox,
    slot: Slot,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        if self.slot.joined() {
            self.inbox.state().waiters.leave(&mut self.slot);
        }
    }
}
