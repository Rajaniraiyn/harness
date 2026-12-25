//! `WebSockets` on curl's `curl_ws_*` (a `CONNECT_ONLY = 2` easy handle that
//! stays on the multi): the [`Sockets`] the reactor serves and the
//! [`WsTransport`] the core drives.

use std::collections::VecDeque;
use std::ffi::{c_short, c_uint, c_void};
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use bytes::{Bytes, BytesMut};

use super::Curl;
use super::ffi::ws::{
    CURL_WAIT_POLLIN, CURL_WAIT_POLLOUT, CURLE_AGAIN, CURLE_GOT_NOTHING, CURLOPT_CONNECT_ONLY,
    CURLWS_CLOSE, CURLWS_CONT, CURLWS_PING, CURLWS_PONG, CURLWS_TEXT, WsFrame, WsRecv, WsSend,
};
use super::ffi::{
    self, Api, CURLE_OK, CURLINFO_OS_ERRNO, CURLINFO_RESPONSE_CODE, CURLOPT_HTTPHEADER,
    CURLOPT_PRIVATE, CurlCode, Easy, SList, Socket, WaitFd, map_code,
};
use super::reactor::{Cmd, Handle, Multi};
use crate::error::{NetError, TimeoutPhase};
use crate::transport::{BoxFuture, CONNECT_TIMEOUT, Prepared, WsTransport};
use crate::util::Table;
use crate::ws::{Inbox, WsMessage};
use rt::sync::oneshot;

/// Receive buffer per socket, allocated on the first read.
const WS_BUF: usize = 16 * 1024;

/// RFC 6455 §7.4.1: message too big.
const TOO_BIG: u16 = 1009;

/// A command for [`Sockets`].
pub(super) enum WsCmd {
    Connect(Box<Ws>),
    Op(usize, WsOp),
    /// Socket or pending handshake dropped: close / abort and detach it.
    Drop(usize),
}

pub(super) struct Ws {
    /// First field: dropped before the buffers below.
    easy: Easy,
    id: usize,
    state: WsState,
}

enum WsState {
    Connecting {
        headers: SList,
        reply: oneshot::Sender<Result<CurlWs, NetError>>,
        handle: Arc<Handle>,
        max_message: usize,
    },
    Open(Box<WsOpen>),
}

pub(super) enum WsOp {
    Send(Bytes),
    /// Somebody waits on the [`Inbox`]: read on.
    Want,
}

/// The reactor's `WebSockets`.
#[derive(Default)]
pub(super) struct Sockets {
    table: Table<Ws>,
    fds: Vec<WaitFd>,
}

impl Sockets {
    pub(super) fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    pub(super) fn command(&mut self, multi: &Multi, cmd: WsCmd) {
        match cmd {
            WsCmd::Connect(mut ws) => match multi.add(&ws.easy) {
                Ok(()) => self.table.insert(ws.id, *ws),
                Err(e) => ws.state.fail(e),
            },
            WsCmd::Op(id, op) => match self.table.get_mut(id).map(|ws| &mut ws.state) {
                Some(WsState::Open(o)) if o.dead.is_none() => {
                    if let WsOp::Send(text) = op {
                        o.sendq.push_back((text, CURLWS_TEXT, 0));
                    }
                }
                _ => {}
            },
            WsCmd::Drop(id) => {
                let Some(mut ws) = self.table.remove(id) else {
                    return;
                };
                if let WsState::Open(o) = &mut ws.state {
                    // Best-effort close (1000): one flush without blocking.
                    if o.dead.is_none() {
                        o.queue_close(Bytes::copy_from_slice(&1000u16.to_be_bytes()));
                    }
                    if let Some(send) = multi.api.ws_send {
                        o.flush(&ws.easy, send);
                    }
                    o.kill(NetError::Cancelled);
                }
                multi.remove(ws.easy.raw());
            }
        }
    }

    /// What `curl_multi_poll` should also wait for.
    pub(super) fn fds(&mut self) -> &mut [WaitFd] {
        self.fds.clear();
        for ws in self.table.values_mut() {
            if let WsState::Open(o) = &ws.state
                && o.want != 0
            {
                self.fds.push(WaitFd {
                    fd: o.sock,
                    events: o.want,
                    revents: 0,
                });
            }
        }
        &mut self.fds
    }

    /// Move what every socket can send and receive now.
    pub(super) fn service(&mut self, api: &Api) {
        let (Some(send), Some(recv)) = (api.ws_send, api.ws_recv) else {
            return;
        };
        for ws in self.table.values_mut() {
            // A failed socket still flushes its queued close.
            if let WsState::Open(o) = &mut ws.state
                && (o.dead.is_none() || o.has_queued())
            {
                o.service(&ws.easy, send, recv);
            }
        }
    }

    /// curl is done with the handshake of socket `id`. A connect-only easy
    /// stays on the multi while its socket is used.
    pub(super) fn connected(&mut self, multi: &Multi, id: usize, result: CurlCode) {
        let Some(ws) = self.table.get_mut(id) else {
            return;
        };
        let easy = &ws.easy;
        let WsState::Connecting {
            headers,
            reply,
            handle,
            max_message,
        } = &mut ws.state
        else {
            return;
        };
        if !headers.raw.is_null() {
            // SAFETY: null clears the option, so curl keeps no pointer into
            // the list, which the state change below frees.
            let _ = unsafe { easy.ptr(CURLOPT_HTTPHEADER, ptr::null()) };
        }
        match upgraded(easy, result) {
            Ok(sock) => {
                let inbox = Arc::new(Shared::default());
                let open = WsOpen::new(sock, *max_message, Arc::clone(&inbox));
                let handle = Arc::clone(handle);
                let _ = reply.complete(Ok(CurlWs { id, handle, inbox }));
                ws.state = WsState::Open(Box::new(open));
            }
            Err(e) => {
                let _ = reply.complete(Err(e));
                multi.remove(easy.raw());
                self.table.remove(id);
            }
        }
    }

    pub(super) fn fail_all(&mut self, err: &NetError) {
        for ws in self.table.values_mut() {
            ws.state.fail(err.clone());
        }
    }

    /// The reactor ends: every socket fails and leaves the multi.
    pub(super) fn close_all(&mut self, multi: &Multi) {
        self.fail_all(&NetError::Cancelled);
        for ws in std::mem::take(&mut self.table) {
            multi.remove(ws.easy.raw());
        }
    }
}

impl WsState {
    fn fail(&mut self, err: NetError) {
        match self {
            Self::Open(o) => o.kill(err),
            Self::Connecting { reply, .. } => {
                let _ = reply.complete(Err(err));
            }
        }
    }
}

/// The socket of a handshake that ended with `result`.
fn upgraded(easy: &Easy, result: CurlCode) -> Result<Socket, NetError> {
    if result != CURLE_OK {
        return Err(map_code(
            result,
            easy.api.strerror(result),
            easy.info_long(CURLINFO_OS_ERRNO),
            easy.timeout_phase(),
        ));
    }
    match easy.info_long(CURLINFO_RESPONSE_CODE) {
        101 => easy
            .active_socket()
            .ok_or_else(|| NetError::io("websocket: no active socket")),
        code => Err(NetError::Protocol(format!(
            "websocket upgrade failed: HTTP {code}"
        ))),
    }
}

/// [`crate::transport::Transport::connect_ws`] on `curl`'s reactor.
pub(super) fn connect(
    curl: &Curl,
    req: &Prepared,
) -> BoxFuture<'static, Result<Box<dyn WsTransport>, NetError>> {
    match prepare(curl, req) {
        Ok((handle, ws, reply)) => Box::pin(handshake(handle, ws, reply)),
        Err(e) => Box::pin(std::future::ready(Err(e))),
    }
}

type Pending = (
    Arc<Handle>,
    Box<Ws>,
    oneshot::Receiver<Result<CurlWs, NetError>>,
);

fn prepare(curl: &Curl, req: &Prepared) -> Result<Pending, NetError> {
    let api = ffi::api()?;
    if api.ws_send.is_none() || api.ws_recv.is_none() {
        return Err(NetError::Unsupported(
            "libcurl WebSockets (need curl ≥ 7.86 built with ws)",
        ));
    }
    let handle = curl.handle()?;
    let easy = Easy::new(api)?;
    let headers = SList::from_headers(api, &req.headers)?;
    let id = super::next_id();
    easy.set_url(req.url.as_str())?;
    easy.long(CURLOPT_CONNECT_ONLY, 2)?;
    // SAFETY: an opaque id value, never dereferenced.
    unsafe { easy.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
    if !headers.raw.is_null() {
        // SAFETY: the slist is owned by the `Ws` entry, freed after the
        // option is cleared (`Sockets::connected`) or the easy is dropped.
        unsafe { easy.ptr(CURLOPT_HTTPHEADER, headers.raw) }?;
    }
    // A connect-only handle would trip LOW_SPEED once idle: no idle bound.
    easy.timeouts(CONNECT_TIMEOUT, None)?;
    easy.str_if_built(ffi::CURLOPT_COOKIEFILE, c"")?;
    let (reply, rx) = oneshot::channel();
    let ws = Box::new(Ws {
        easy,
        id,
        state: WsState::Connecting {
            headers,
            reply,
            handle: Arc::clone(&handle),
            max_message: usize::try_from(req.max_ws_message).unwrap_or(usize::MAX),
        },
    });
    Ok((handle, ws, rx))
}

async fn handshake(
    handle: Arc<Handle>,
    ws: Box<Ws>,
    reply: oneshot::Receiver<Result<CurlWs, NetError>>,
) -> Result<Box<dyn WsTransport>, NetError> {
    let id = ws.id;
    handle.post(Cmd::Ws(WsCmd::Connect(ws)))?;
    // Dropped before the handshake resolved (the core's timeout):
    // detach the easy instead of letting it connect on.
    let pending = Connecting {
        id,
        handle: &handle,
    };
    let socket = reply.await??;
    std::mem::forget(pending);
    Ok(Box::new(socket))
}

/// Aborts a handshake whose future was dropped.
struct Connecting<'a> {
    id: usize,
    handle: &'a Handle,
}

impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::Ws(WsCmd::Drop(self.id)));
    }
}

/// A socket's received messages, shared by the reactor (which reads only
/// while someone waits and nothing is ready) and the socket's owner.
#[derive(Default)]
struct Shared(Mutex<Mail>);

#[derive(Default)]
struct Mail {
    inbox: Inbox,
    /// A [`WsOp::Want`] is posted and the reactor has not looked since.
    asked: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, Mail> {
        crate::util::lock(&self.0)
    }

    /// Reactor: should it read on?
    fn wants(&self) -> bool {
        let mut s = self.state();
        s.asked = false;
        s.inbox.wants()
    }

    /// Reactor: a message for the owner.
    fn push(&self, msg: WsMessage) {
        let waker = self.state().inbox.push(msg);
        waker.into_iter().for_each(Waker::wake);
    }

    /// Reactor: the socket failed; nothing more arrives.
    fn end(&self, err: NetError) {
        let waker = self.state().inbox.end(err);
        waker.into_iter().for_each(Waker::wake);
    }
}

/// An upgraded socket, on the reactor thread.
struct WsOpen {
    sock: Socket,
    /// Frames, their flags, and how much of each is sent.
    sendq: VecDeque<(Bytes, c_uint, usize)>,
    inbox: Arc<Shared>,
    /// Reassembly of a fragmented data message and of a split control frame.
    data: BytesMut,
    data_flags: c_uint,
    ctrl: BytesMut,
    buf: Vec<u8>,
    want: c_short,
    close_sent: bool,
    peer_closed: bool,
    dead: Option<NetError>,
    max_message: usize,
}

impl WsOpen {
    fn new(sock: Socket, max_message: usize, inbox: Arc<Shared>) -> Self {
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
    fn kill(&mut self, err: NetError) {
        self.want = 0; // a dead socket's readiness would spin the reactor
        self.sendq.clear();
        self.fail(err);
    }

    fn has_queued(&self) -> bool {
        !self.sendq.is_empty()
    }

    /// Queue our close frame (once), behind any frame in flight.
    fn queue_close(&mut self, payload: Bytes) {
        if !std::mem::replace(&mut self.close_sent, true) {
            self.sendq.push_back((payload, CURLWS_CLOSE, 0));
            self.want |= CURL_WAIT_POLLOUT;
        }
    }

    fn service(&mut self, easy: &Easy, send: WsSend, recv: WsRecv) {
        self.want = 0;
        self.flush(easy, send);
        self.receive(easy, recv);
    }

    /// Send queued frames in order, without blocking.
    fn flush(&mut self, easy: &Easy, send: WsSend) {
        while let Some((buf, flags, off)) = self.sendq.front_mut() {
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
                        self.sendq.pop_front();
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
                self.queue_close(Bytes::copy_from_slice(&TOO_BIG.to_be_bytes()));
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
            self.inbox.push(msg);
        }
    }
}

/// A `WebSocket` served by the client's reactor.
pub(super) struct CurlWs {
    id: usize,
    handle: Arc<Handle>,
    inbox: Arc<Shared>,
}

impl std::fmt::Debug for CurlWs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CurlWs")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl CurlWs {
    fn post(&self, op: WsOp) -> Result<(), NetError> {
        self.handle.post(Cmd::Ws(WsCmd::Op(self.id, op)))
    }
}

impl WsTransport for CurlWs {
    fn send(&mut self, text: Bytes) -> Result<(), NetError> {
        self.inbox.state().inbox.check()?;
        self.post(WsOp::Send(text))
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        let ask = {
            let mut s = self.inbox.state();
            let polled = s.inbox.poll(cx);
            if polled.is_ready() {
                return polled;
            }
            // (Once per wait.)
            !std::mem::replace(&mut s.asked, true)
        };
        if ask {
            self.post(WsOp::Want)?;
        }
        Poll::Pending
    }
}

impl Drop for CurlWs {
    fn drop(&mut self) {
        let _ = self.handle.post(Cmd::Ws(WsCmd::Drop(self.id)));
    }
}
