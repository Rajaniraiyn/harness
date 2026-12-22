//! Async `WinHTTP` WebSocket on the client's shared session: zero threads.
//!
//! Upgrade request (async send / receive / 101) →
//! `WinHttpWebSocketCompleteUpgrade` → the upgrade request handle is closed.
//! The socket then runs one outstanding send (or shutdown) and one
//! outstanding receive at a time, completed through `WRITE_COMPLETE` /
//! `READ_COMPLETE`. `WinHTTP` answers pings and sends keepalive pings itself.
//!
//! `close()` never calls `WinHttpWebSocketClose`, which must not overlap a
//! send or receive: it sends the close frame with `WinHttpWebSocketShutdown`
//! on the send lane and awaits the peer's close frame on the receive lane
//! (bounded by [`CLOSE_TIMEOUT`]). Messages are capped at
//! `ClientOptions::max_ws_message` before the buffer grows.
//!
//! A data send resolves as soon as `WinHttpWebSocketSend` accepts the frame
//! (the payload stays owned here until `WRITE_COMPLETE`; the next send waits
//! for that slot). A later write failure fails the connection and surfaces
//! on the next send / recv.
//!
//! Ownership: one [`WsShared`] lent once per `WinHTTP` handle (upgrade
//! request, socket); each lend is reclaimed by that handle's
//! `HANDLE_CLOSING`. Buffers `WinHTTP` may still be using live in `WsShared`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::future::poll_fn;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Session, Strip, open_request};
use crate::error::{NetError, TimeoutPhase};
use crate::options::ClientOptions;
use crate::rtx;
use crate::transport::{BoxFuture, Prepared, WsTransport};
use crate::util::oneshot;
use crate::waiters::{Slot, Waiters};
use crate::ws::{CLOSE_TIMEOUT, CLOSE_TOO_BIG, MAX_CLOSE_REASON, WsMessage, closed};

/// Notifications the upgrade request and the socket handle.
const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Receive block: one TLS record's worth. Every receive takes what has
/// arrived into the block's free space ([`crate::util::read_len`], bounded
/// by the message cap); fragments land behind each other.
const RECV_BLOCK: usize = 16 * 1024;
/// A complete message smaller than this (or than 1/8 of the block) is
/// copied out and the block reused; a larger one takes the block, zero-copy.
const COPY_MAX: usize = 4 * 1024;
/// `WINHTTP_WEB_SOCKET_EMPTY_CLOSE_STATUS`: the close frame had no status.
const EMPTY_CLOSE_STATUS: u16 = 1005;
/// 1001 "going away": the socket was dropped.
const GOING_AWAY: u16 = 1001;

/// What occupies the single send slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOp {
    Idle,
    Data,
    /// `close()`: our close frame (`WinHttpWebSocketShutdown`); the peer's
    /// arrives on the receive lane.
    Close,
    /// Teardown after drop (or an oversized message): close frame, nobody
    /// waits for the reply.
    Shutdown,
}

impl SendOp {
    fn api(self) -> &'static str {
        match self {
            Self::Close | Self::Shutdown => "WinHttpWebSocketShutdown",
            Self::Data | Self::Idle => "WinHttpWebSocketSend",
        }
    }
}

/// Completion of the handshake or of a close / shutdown.
type Done = oneshot::Sender<()>;

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-lane states under one lock"
)]
struct WsState {
    send: SendOp,
    /// Payload `WinHTTP` reads until WRITE / SHUTDOWN completes.
    send_buf: Bytes,
    /// Close / shutdown completion (data sends resolve on issue).
    send_done: Option<Done>,
    send_waiters: Waiters,

    recv_busy: bool,
    /// The message being received (fragments so far); the in-flight receive
    /// writes into its spare capacity, never reallocated meanwhile.
    rx: BytesMut,
    /// Spare bytes lent to the in-flight receive.
    rx_lent: usize,
    /// `Some(is_text)` while a fragmented message is incomplete.
    partial: Option<bool>,
    ready: VecDeque<Result<WsMessage, NetError>>,
    recv_waiters: Waiters,
    /// `close()` sent our close frame and awaits the peer's: keep a receive
    /// in flight (later data messages are discarded).
    closing: bool,
    close_waiters: Waiters,

    /// Connection-level failure; every later op reports it.
    error: Option<NetError>,
    /// The peer's close frame was seen (delivered as `WsMessage::Close`).
    peer_closed: bool,
    /// Our close handshake started: no more sends.
    local_closed: bool,
}

/// State shared by the socket object and the `WinHTTP` callbacks.
pub(super) struct WsShared {
    upgrade: Gate,
    socket: OnceLock<Gate>,
    /// `ClientOptions::max_ws_message`.
    max_message: usize,
    /// Connect + session handles, dropped after both `WinHTTP` handles are gone.
    _session: (ffi::Handle, Arc<Session>),
    /// Strip credentials on upgrade redirects that leave this origin.
    strip: Option<Strip>,
    connect_tx: Done,
    /// The `connect_ws` future went away before completion.
    aborted: AtomicBool,
    /// [`WinHttpWebSocket`] dropped: tear down once the send slot is free.
    dropped: AtomicBool,
    /// Pending receive-pump requests (trampoline: one pumper at a time).
    recv_pumps: AtomicUsize,
    state: Mutex<WsState>,
}

/// Async `WinHTTP` WebSocket (no worker thread).
pub(super) struct WinHttpWebSocket {
    shared: Arc<WsShared>,
}

impl std::fmt::Debug for WinHttpWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinHttpWebSocket").finish_non_exhaustive()
    }
}

/// `(ptr, len)` of a payload for the `WinHttpWebSocket*` calls (null if empty).
fn raw(payload: &Bytes) -> (*const c_void, u32) {
    if payload.is_empty() {
        (ptr::null(), 0)
    } else {
        // Lengths are checked against u32 before a payload gets here.
        (payload.as_ptr().cast(), payload.len() as u32)
    }
}

/// Upgrade `req` (a `ws(s)` URL; the method is always `GET`).
pub(super) async fn connect(
    session: &Arc<Session>,
    options: &ClientOptions,
    mut req: Prepared,
) -> Result<WinHttpWebSocket, NetError> {
    req.method = crate::http::Method::GET;
    // The upgrade is a plain HTTP/1.1 exchange: no QUIC, no body decoding.
    (req.h3, req.decompress) = (false, false);
    let opened = open_request(session, &req, options)?;
    let h = opened.request.raw();
    ffi::set_flag_option(h, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET)?;
    // Keep the upgrade off HTTP/2 (best effort; WinHTTP has no RFC 8441).
    ffi::tune(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 0u32);
    ffi::set_callback(h, callback, opened.callback_flags(FLAGS))?;
    let Opened {
        request,
        connect,
        strip,
    } = opened;

    let (connect_tx, connect_rx) = oneshot::channel();
    let max_message = usize::try_from(req.max_ws_message).unwrap_or(usize::MAX);
    let shared = Arc::new(WsShared {
        upgrade: Gate::new(request),
        socket: OnceLock::new(),
        max_message,
        _session: (connect, Arc::clone(session)),
        strip,
        connect_tx,
        aborted: AtomicBool::new(false),
        dropped: AtomicBool::new(false),
        recv_pumps: AtomicUsize::new(0),
        state: Mutex::new(WsState {
            send: SendOp::Idle,
            send_buf: Bytes::new(),
            send_done: None,
            send_waiters: Waiters::default(),
            recv_busy: false,
            rx: BytesMut::new(),
            rx_lent: 0,
            partial: None,
            ready: VecDeque::new(),
            recv_waiters: Waiters::default(),
            closing: false,
            close_waiters: Waiters::default(),
            error: None,
            peer_closed: false,
            local_closed: false,
        }),
    });

    let lent = match ffi::set_context(shared.upgrade.raw(), &shared) {
        Ok(lent) => lent,
        Err(err) => {
            shared.upgrade.close();
            return Err(err);
        }
    };

    // Abort the handshake if this future is dropped before it resolves.
    let guard = AbortOnDrop(Some(&shared));
    let sent = shared.upgrade.call(|h| {
        // SAFETY: valid request handle; no body; `lent` is its context value.
        ffi::pending(unsafe { wh::WinHttpSendRequest(h, ptr::null(), 0, ptr::null(), 0, 0, lent) })
    });
    if let Some(Err(code)) = sent {
        shared.fail_upgrade(ffi::map_error("WinHttpSendRequest", code));
    }
    // The connect deadline covers the whole handshake, the `101` too: an
    // upgrade that is never answered would otherwise wait on WinHTTP's
    // receive timeout, which `idle: None` turns off.
    rtx::timeout(req.timeouts.connect, connect_rx)
        .await
        .map_err(|_| NetError::timeout(TimeoutPhase::Connect))??;
    guard.disarm();
    Ok(WinHttpWebSocket { shared })
}

/// Closes the upgrade (and a socket published meanwhile) if `connect` is
/// dropped before it resolves.
struct AbortOnDrop<'a>(Option<&'a WsShared>);

impl AbortOnDrop<'_> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.0.take() {
            // Pairs with the publish in `on_upgrade_headers`: one side sees
            // the other, so a published socket is always closed.
            shared.aborted.store(true, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            shared.upgrade.close();
            if let Some(socket) = shared.socket.get() {
                socket.close();
            }
        }
    }
}

impl WsShared {
    fn state(&self) -> MutexGuard<'_, WsState> {
        crate::util::lock(&self.state)
    }

    fn fail_upgrade(&self, err: NetError) {
        self.connect_tx.complete(Err(err));
        self.upgrade.close();
    }

    fn on_upgrade_sent(&self) {
        if let Err(err) = self.upgrade.receive_response() {
            self.fail_upgrade(err);
        }
    }

    fn on_upgrade_headers(self: &Arc<Self>) {
        let socket = self.upgrade.call(|h| -> Result<ffi::Handle, NetError> {
            let status = ffi::query_status(h)?;
            if status != crate::http::StatusCode::SWITCHING_PROTOCOLS {
                return Err(NetError::Protocol(format!(
                    "websocket upgrade expected 101, got {status}"
                )));
            }
            // SAFETY: valid upgraded request. Context 0: the callback ignores
            // the socket until its context is set below.
            let socket = unsafe { wh::WinHttpWebSocketCompleteUpgrade(h, 0) };
            ffi::Handle::new(socket, "WinHttpWebSocketCompleteUpgrade")
        });
        let socket = match socket {
            Some(Ok(s)) => s,
            Some(Err(err)) => return self.fail_upgrade(err),
            None => return,
        };
        // Still private (an abort cannot close it under us): install the
        // callback, then the context (a second lend, reclaimed by the
        // socket's HANDLE_CLOSING). A failure drops (closes) the handle
        // while its context is still 0.
        if let Err(err) = ffi::set_callback(socket.raw(), callback, FLAGS) {
            return self.fail_upgrade(err);
        }
        if let Err(err) = ffi::set_context(socket.raw(), self) {
            return self.fail_upgrade(err);
        }
        // Publish: from here on the socket is closed only through its gate.
        let gate = self.socket.get_or_init(|| Gate::new(socket));
        fence(Ordering::SeqCst);
        // The request handle is no longer needed after the upgrade.
        self.upgrade.close();
        if self.aborted.load(Ordering::SeqCst) {
            gate.close();
            return;
        }
        self.connect_tx.complete(Ok(()));
    }

    // —— send slot (data / close / shutdown) ——

    /// Acquire the send slot and start `op` with `payload` (moved in once
    /// the slot is free). Returns the completion receiver for close /
    /// shutdown; a data send is done once `WinHTTP` accepted it.
    fn poll_start_send(
        &self,
        cx: &Context<'_>,
        reg: &mut Registration<'_>,
        op: SendOp,
        ty: wh::WINHTTP_WEB_SOCKET_BUFFER_TYPE,
        code: u16,
        payload: &mut Bytes,
    ) -> Poll<Result<Option<oneshot::Receiver<()>>, NetError>> {
        let (rx, buf) = {
            let mut s = self.state();
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            // After the peer's close only our close (or shutdown) may go.
            if s.local_closed || (s.peer_closed && op == SendOp::Data) {
                return Poll::Ready(Err(closed()));
            }
            if s.send != SendOp::Idle {
                s.send_waiters.join(cx, &mut reg.slot);
                return Poll::Pending;
            }
            let rx = (op != SendOp::Data).then(|| {
                let (tx, rx) = oneshot::channel();
                s.send_done = Some(tx);
                rx
            });
            s.send = op;
            // Moved, not cloned.
            s.send_buf = std::mem::take(payload);
            s.local_closed |= op == SendOp::Close;
            s.closing |= op == SendOp::Close;
            (rx, raw(&s.send_buf))
        };
        Poll::Ready(self.issue_send(op, ty, code, buf).map(|()| rx))
    }

    /// Start `op` on the socket; `(p, n)` is `state.send_buf`. A synchronous
    /// rejection frees the slot and is returned.
    fn issue_send(
        &self,
        op: SendOp,
        ty: wh::WINHTTP_WEB_SOCKET_BUFFER_TYPE,
        code: u16,
        (p, n): (*const c_void, u32),
    ) -> Result<(), NetError> {
        let rc = self.socket.get().and_then(|g| {
            g.call(|h| match op {
                // SAFETY: the payload is kept alive in `state.send_buf` until
                // the matching completion (or HANDLE_CLOSING).
                SendOp::Data => unsafe { wh::WinHttpWebSocketSend(h, ty, p, n) },
                // SAFETY: as above. Shutdown (unlike Close) may overlap the
                // receive lane.
                SendOp::Close | SendOp::Shutdown => unsafe {
                    wh::WinHttpWebSocketShutdown(h, code, p, n)
                },
                SendOp::Idle => 0,
            })
        });
        let err = match rc {
            Some(0 | ERROR_IO_PENDING) => return Ok(()),
            Some(code) => ffi::map_error(op.api(), code),
            None => closed(),
        };
        self.send_finished(Err(err.clone()));
        Err(err)
    }

    /// Completion of whatever held the send slot.
    fn send_finished(&self, result: Result<(), NetError>) {
        let (done, waiters, close_waiters) = {
            let mut s = self.state();
            let op = std::mem::replace(&mut s.send, SendOp::Idle);
            s.send_buf = Bytes::new();
            s.local_closed |= op == SendOp::Close;
            let mut close_waiters = Waiters::default().take();
            if let Err(err) = &result
                && op != SendOp::Data
            {
                s.error.get_or_insert_with(|| err.clone());
                close_waiters = s.close_waiters.take();
            }
            (s.send_done.take(), s.send_waiters.take(), close_waiters)
        };
        if let Some(tx) = done {
            tx.complete(result);
        }
        waiters.wake();
        close_waiters.wake();
        self.teardown_if_dropped();
    }

    /// `close()` after its close frame went out: the peer's close frame (or
    /// a failure) ends it.
    fn poll_peer_close(
        &self,
        cx: &Context<'_>,
        reg: &mut Registration<'_>,
    ) -> Poll<Result<(), NetError>> {
        {
            let mut s = self.state();
            // First: a malformed peer close sets both.
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            if s.peer_closed {
                return Poll::Ready(Ok(()));
            }
            s.close_waiters.join(cx, &mut reg.slot);
        }
        self.pump_recv();
        Poll::Pending
    }

    // —— receive ——

    fn poll_recv(
        &self,
        cx: &Context<'_>,
        reg: &mut Registration<'_>,
    ) -> Poll<Result<WsMessage, NetError>> {
        {
            let mut s = self.state();
            if let Some(msg) = s.ready.pop_front() {
                return Poll::Ready(msg);
            }
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            if s.peer_closed
                || (s.local_closed && !s.closing && s.send == SendOp::Idle && !s.recv_busy)
            {
                return Poll::Ready(Err(closed()));
            }
            s.recv_waiters.join(cx, &mut reg.slot);
        }
        self.pump_recv();
        Poll::Pending
    }

    /// Keep one receive in flight while someone waits or a message is
    /// partial. Trampolined like the HTTP body pump.
    fn pump_recv(&self) {
        if self.recv_pumps.fetch_add(1, Ordering::AcqRel) != 0 {
            return;
        }
        let mut handled = 1;
        loop {
            self.issue_recv();
            let requested = self.recv_pumps.fetch_sub(handled, Ordering::AcqRel);
            if requested == handled {
                return;
            }
            handled = requested - handled;
        }
    }

    fn issue_recv(&self) {
        let dst = {
            let mut s = self.state();
            let wanted = s.closing
                || (s.ready.is_empty() && (!s.recv_waiters.is_empty() || s.partial.is_some()));
            if s.recv_busy
                || !wanted
                || s.error.is_some()
                || s.peer_closed
                || (s.local_closed && !s.closing)
                || self.dropped.load(Ordering::Acquire)
            {
                return;
            }
            s.recv_busy = true;
            // At most one byte past the message cap, so an oversized message
            // is detected before the buffer grows any further.
            let room = (self.max_message - s.rx.len().min(self.max_message)).saturating_add(1);
            s.rx.reserve(RECV_BLOCK.min(room));
            let spare = s.rx.spare_capacity_mut();
            let want = crate::util::read_len(spare.len(), room).min(u32::MAX as usize);
            let dst = (spare.as_mut_ptr(), want);
            s.rx_lent = want;
            dst
        };
        let rc = self.socket.get().and_then(|g| {
            g.call(|h| {
                // SAFETY: `rx`'s spare capacity lives in the shared state (not
                // touched while `recv_busy`) until HANDLE_CLOSING.
                unsafe {
                    wh::WinHttpWebSocketReceive(
                        h,
                        dst.0.cast(),
                        dst.1 as u32,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                }
            })
        });
        match rc {
            Some(0 | ERROR_IO_PENDING) => {}
            Some(code) => self.recv_failed(ffi::map_error("WinHttpWebSocketReceive", code)),
            None => self.recv_failed(closed()),
        }
    }

    fn recv_failed(&self, err: NetError) {
        let (waiters, close_waiters) = {
            let mut s = self.state();
            s.recv_busy = false;
            s.error.get_or_insert(err);
            (s.recv_waiters.take(), s.close_waiters.take())
        };
        waiters.wake();
        close_waiters.wake();
        self.teardown_if_dropped();
    }

    fn on_read(&self, status: wh::WINHTTP_WEB_SOCKET_STATUS) {
        use wh::{
            WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE as BIN_FRAG,
            WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE as BIN,
            WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE as CLOSE,
            WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE as TEXT_FRAG,
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE as TEXT,
        };
        let ty = status.eBufferType;
        if ty == CLOSE {
            return self.on_peer_close();
        }
        let mut too_big = false;
        let (waiters, close_waiters) = {
            let mut guard = self.state();
            let s = &mut *guard;
            s.recv_busy = false;
            let n = (status.dwBytesTransferred as usize).min(s.rx_lent);
            let len = s.rx.len();
            // SAFETY: WinHTTP initialised `n` bytes of the spare capacity
            // lent by `issue_recv` (`n` ≤ the lent length).
            unsafe { s.rx.set_len(len + n) };
            let text = matches!(ty, TEXT | TEXT_FRAG);
            let mut close_waiters = Waiters::default().take();
            let waiters = if s.rx.len() > self.max_message {
                too_big = true;
                s.rx = BytesMut::new();
                s.partial = None;
                s.error
                    .get_or_insert(NetError::BodyLimit(self.max_message as u64));
                close_waiters = s.close_waiters.take();
                s.recv_waiters.take()
            } else if s.closing && matches!(ty, TEXT | BIN | TEXT_FRAG | BIN_FRAG) {
                // After our close frame only the peer's close matters.
                s.rx.clear();
                s.partial = None;
                Waiters::default().take()
            } else {
                match ty {
                    TEXT_FRAG | BIN_FRAG => {
                        s.partial.get_or_insert(text);
                        Waiters::default().take()
                    }
                    TEXT | BIN => {
                        let text = s.partial.take().unwrap_or(text);
                        let payload = if s.rx.len() < COPY_MAX.max(s.rx.capacity() / 8) {
                            let small = Bytes::copy_from_slice(&s.rx);
                            s.rx.clear();
                            small
                        } else {
                            std::mem::take(&mut s.rx).freeze()
                        };
                        let msg = crate::ws::validate_received(if text {
                            WsMessage::Text(payload)
                        } else {
                            WsMessage::Binary(payload)
                        });
                        if let Err(e) = &msg {
                            s.error.get_or_insert_with(|| e.clone());
                        }
                        s.ready.push_back(msg);
                        s.recv_waiters.take()
                    }
                    other => {
                        s.error.get_or_insert_with(|| {
                            NetError::Protocol(format!("unknown websocket buffer type {other}"))
                        });
                        s.recv_waiters.take()
                    }
                }
            };
            (waiters, close_waiters)
        };
        waiters.wake();
        close_waiters.wake();
        if too_big {
            self.too_big();
        }
        self.pump_recv();
    }

    /// A message exceeded the cap: close with 1009 when the send lane is
    /// free, else just drop the connection.
    fn too_big(&self) {
        let polite = {
            let mut s = self.state();
            let polite = s.send == SendOp::Idle && !s.local_closed;
            if polite {
                s.send = SendOp::Shutdown;
                s.local_closed = true;
            }
            polite
        };
        if polite {
            let _ = self.issue_send(SendOp::Shutdown, 0, CLOSE_TOO_BIG, (ptr::null(), 0));
        } else if let Some(socket) = self.socket.get() {
            socket.close();
        }
    }

    /// The peer's close frame arrived: query its status and deliver it as
    /// the last message.
    fn on_peer_close(&self) {
        // One transition: no receive or data send is admitted between the
        // read lane freeing up and the close being known.
        let first = {
            let mut s = self.state();
            s.recv_busy = false;
            !std::mem::replace(&mut s.peer_closed, true)
        };
        let mut code = 0u16;
        let mut reason = [0u8; MAX_CLOSE_REASON];
        let mut len = 0u32;
        let rc = self.socket.get().and_then(|g| {
            g.call(|h| {
                // SAFETY: out-buffers valid for the call.
                unsafe {
                    wh::WinHttpWebSocketQueryCloseStatus(
                        h,
                        &raw mut code,
                        reason.as_mut_ptr().cast(),
                        reason.len() as u32,
                        &raw mut len,
                    )
                }
            })
        });
        let close = match rc {
            Some(0) if code == EMPTY_CLOSE_STATUS => Ok(None),
            Some(0) => {
                crate::ws::close_status(code, &reason[..(len as usize).min(reason.len())]).map(Some)
            }
            Some(code) => Err(ffi::map_error("WinHttpWebSocketQueryCloseStatus", code)),
            None => Err(closed()),
        };
        let (waiters, close_waiters) = {
            let mut s = self.state();
            if first {
                s.partial = None;
                if !s.recv_busy {
                    s.rx.clear();
                }
                if let Err(e) = &close {
                    s.error.get_or_insert_with(|| e.clone());
                }
                s.ready.push_back(close.map(WsMessage::Close));
            }
            (s.recv_waiters.take(), s.close_waiters.take())
        };
        waiters.wake();
        close_waiters.wake();
        self.teardown_if_dropped();
    }

    fn on_error(&self, h: Hinternet, info: *const c_void) {
        let is_socket = self.socket.get().is_some_and(|g| g.raw() == h);
        if !is_socket {
            // SAFETY: request handles pass a WINHTTP_ASYNC_RESULT.
            return self.fail_upgrade(unsafe { ffi::async_error(info) });
        }
        let (op, err) = if info.is_null() {
            (-1, NetError::backend("WinHTTP", 0, "websocket error"))
        } else {
            // SAFETY: websocket handles pass a WINHTTP_WEB_SOCKET_ASYNC_RESULT
            // (read unaligned, like every other OS payload).
            let r = unsafe {
                info.cast::<wh::WINHTTP_WEB_SOCKET_ASYNC_RESULT>()
                    .read_unaligned()
            };
            let api = match r.Operation {
                wh::WINHTTP_WEB_SOCKET_SEND_OPERATION => "WinHttpWebSocketSend",
                wh::WINHTTP_WEB_SOCKET_RECEIVE_OPERATION => "WinHttpWebSocketReceive",
                wh::WINHTTP_WEB_SOCKET_CLOSE_OPERATION => "WinHttpWebSocketClose",
                _ => "WinHttpWebSocketShutdown",
            };
            (r.Operation, ffi::map_error(api, r.AsyncResult.dwError))
        };
        if op == wh::WINHTTP_WEB_SOCKET_RECEIVE_OPERATION {
            self.recv_failed(err);
        } else {
            // Receivers observe `error`; an in-flight receive completes on its own.
            let waiters = {
                let mut s = self.state();
                s.error.get_or_insert_with(|| err.clone());
                s.recv_waiters.take()
            };
            waiters.wake();
            self.send_finished(Err(err));
        }
    }

    // —— teardown ——

    fn on_drop(&self) {
        self.dropped.store(true, Ordering::Release);
        let waiters = self.state().recv_waiters.take();
        waiters.wake();
        self.teardown();
    }

    fn teardown_if_dropped(&self) {
        if self.dropped.load(Ordering::Acquire) {
            self.teardown();
        }
    }

    /// After drop: send a close frame if the connection is still healthy
    /// (never waiting for the peer), then close the handle.
    fn teardown(&self) {
        let Some(socket) = self.socket.get() else {
            return;
        };
        let shutdown = {
            let mut s = self.state();
            if s.send != SendOp::Idle {
                return; // the in-flight op's completion calls back here
            }
            let polite = s.error.is_none() && !s.local_closed;
            if polite {
                s.send = SendOp::Shutdown;
                s.local_closed = true;
            }
            polite
        };
        if shutdown {
            // A rejection closes the handle via `send_finished`.
            let _ = self.issue_send(SendOp::Shutdown, 0, GOING_AWAY, (ptr::null(), 0));
        } else {
            socket.close();
        }
    }
}

impl WinHttpWebSocket {
    /// Send one message (one send in flight at a time; later sends queue).
    async fn send_message(&self, message: WsMessage) -> Result<(), NetError> {
        let (ty, payload) = match message {
            WsMessage::Text(b) => (wh::WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE, b),
            WsMessage::Binary(b) => (wh::WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE, b),
            // WinHTTP has no control-frame send: it answers pings and keeps
            // the connection alive itself.
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Unsupported(
                    "WinHTTP sends ping / pong frames itself",
                ));
            }
            // The core routes Close to `close`.
            _ => {
                return Err(NetError::Invalid(
                    "websocket close goes through close()".into(),
                ));
            }
        };
        if u32::try_from(payload.len()).is_err() {
            return Err(NetError::Invalid(
                "websocket message of 4 GiB or more".into(),
            ));
        }
        let mut payload = payload;
        let mut reg = Registration::new(&self.shared, Lane::Send);
        poll_fn(|cx| {
            self.shared
                .poll_start_send(cx, &mut reg, SendOp::Data, ty, 0, &mut payload)
        })
        .await
        .map(drop)
    }

    /// Next data or close message.
    async fn recv_message(&self) -> Result<WsMessage, NetError> {
        let mut reg = Registration::new(&self.shared, Lane::Recv);
        poll_fn(|cx| self.shared.poll_recv(cx, &mut reg)).await
    }

    /// Close handshake: our close frame (once the send lane is free), then
    /// the peer's, within [`CLOSE_TIMEOUT`] for all of it; then the
    /// connection is dropped. `code` / `reason` are validated by the core.
    async fn close_handshake(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let handshake = async {
            let mut reason = Bytes::copy_from_slice(reason.as_bytes());
            let mut send = Registration::new(&self.shared, Lane::Send);
            let rx = poll_fn(|cx| {
                self.shared
                    .poll_start_send(cx, &mut send, SendOp::Close, 0, code, &mut reason)
            })
            .await?;
            drop(send);
            if let Some(rx) = rx {
                rx.await?;
            }
            let mut reg = Registration::new(&self.shared, Lane::Close);
            poll_fn(|cx| self.shared.poll_peer_close(cx, &mut reg)).await
        };
        if let Ok(done) = rtx::timeout(CLOSE_TIMEOUT, handshake).await {
            return done;
        }
        if let Some(socket) = self.shared.socket.get() {
            socket.close();
        }
        Err(NetError::timeout(TimeoutPhase::Total))
    }
}

impl WsTransport for WinHttpWebSocket {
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

/// Which waiter list a [`Registration`] is in.
#[derive(Clone, Copy)]
enum Lane {
    Send,
    Recv,
    Close,
}

/// A pending future's entry in a waiter list; it leaves when the future is
/// dropped (cancelled), so a stale waiter neither keeps a receive wanted nor
/// gets woken, and a sibling future of the same task keeps its own.
struct Registration<'a> {
    shared: &'a WsShared,
    lane: Lane,
    slot: Slot,
}

impl<'a> Registration<'a> {
    fn new(shared: &'a WsShared, lane: Lane) -> Self {
        Self {
            shared,
            lane,
            slot: Slot::default(),
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if !self.slot.joined() {
            return; // never parked (the usual ready case): no lock
        }
        let mut s = self.shared.state();
        match self.lane {
            Lane::Send => s.send_waiters.leave(&mut self.slot),
            Lane::Recv => s.recv_waiters.leave(&mut self.slot),
            Lane::Close => s.close_waiters.leave(&mut self.slot),
        }
    }
}

impl Drop for WinHttpWebSocket {
    fn drop(&mut self) {
        self.shared.on_drop();
    }
}

/// The status callback of the upgrade request and of the socket.
unsafe extern "system" fn callback(
    h: Hinternet,
    context: usize,
    status: u32,
    info: *mut c_void,
    len: u32,
) {
    if context == 0 {
        return;
    }
    if status == wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: each handle (upgrade request, socket) holds one lend set as
        // its context; HANDLE_CLOSING is its last notification.
        let shared = unsafe { ffi::reclaim::<WsShared>(context) };
        // Dropping the context may complete (wake) a pending connect.
        rtx::os_callback(|| drop(shared));
        return;
    }
    // SAFETY: the lend is live until this handle's HANDLE_CLOSING.
    let shared = unsafe { ffi::borrow::<WsShared>(context) };
    let handled = rtx::os_callback(|| dispatch(&shared, h, status, info, len));
    if handled.is_none() {
        // A waker panicked: fail everything, contained again.
        rtx::os_callback(|| {
            shared.fail_upgrade(NetError::io("WinHTTP callback panicked"));
            shared.recv_failed(NetError::io("WinHTTP callback panicked"));
            if let Some(socket) = shared.socket.get() {
                socket.close();
            }
        });
    }
}

/// One notification for a live upgrade / socket.
fn dispatch(shared: &Arc<WsShared>, h: Hinternet, status: u32, info: *mut c_void, len: u32) {
    match status {
        wh::WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => shared.on_upgrade_sent(),
        wh::WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => shared.on_upgrade_headers(),
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE if !info.is_null() => {
            // SAFETY: websocket READ_COMPLETE passes a WINHTTP_WEB_SOCKET_STATUS.
            let st = unsafe {
                info.cast::<wh::WINHTTP_WEB_SOCKET_STATUS>()
                    .read_unaligned()
            };
            shared.on_read(st);
        }
        // Without its status the receive lane would stay busy for good.
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => shared.recv_failed(NetError::backend(
            "WinHTTP",
            0,
            "websocket read completed without a status",
        )),
        wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => shared.send_finished(Ok(())),
        wh::WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            // SAFETY: SECURE_FAILURE passes a DWORD of flags.
            shared.fail_upgrade(unsafe { ffi::secure_failure(info) });
        }
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => shared.on_error(h, info),
        wh::WINHTTP_CALLBACK_STATUS_REDIRECT => {
            if let Some(strip) = &shared.strip {
                // SAFETY: REDIRECT passes the new URL (`len` UTF-16 units).
                let next = unsafe { ffi::redirect_target(info.cast(), len) };
                if let Err(err) = strip.on_redirect(&shared.upgrade, next.as_ref()) {
                    shared.fail_upgrade(err);
                }
            }
        }
        _ => {}
    }
}
