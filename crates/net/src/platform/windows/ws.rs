//! Async `WinHTTP` WebSocket on the client's shared session — zero threads.
//!
//! Upgrade request (async send / receive / 101) → `WinHttpWebSocketCompleteUpgrade`
//! → the upgrade request handle is closed. The socket then runs one
//! outstanding send (or shutdown) and one outstanding receive at a time,
//! completed through `WRITE_COMPLETE` / `READ_COMPLETE` callbacks. `WinHTTP`
//! answers pings and sends keepalive pings itself.
//!
//! `close()` never calls `WinHttpWebSocketClose`, which must not overlap a
//! send or receive: it sends the close frame with `WinHttpWebSocketShutdown`
//! on the send lane and awaits the peer's close frame on the receive lane
//! (bounded by [`CLOSE_TIMEOUT`]). Messages are capped at
//! `ClientOptions::max_ws_message` before the buffer grows.
//!
//! A data send resolves as soon as `WinHttpWebSocketSend` accepts the frame
//! (the payload stays owned here until `WRITE_COMPLETE`; the next send waits
//! for that slot): no completion channel per send, and a write that pends
//! costs no extra wake. A later write failure fails the connection and
//! surfaces on the next send / recv. A round trip allocates nothing here.
//!
//! Ownership: one [`WsShared`] lent once per `WinHTTP` handle (upgrade request,
//! socket); each lend is reclaimed by that handle's `HANDLE_CLOSING`.
//! Buffers `WinHTTP` may still be using live in `WsShared`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::future::poll_fn;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Hop, Opened, Origin, RedirectMode, Session, open_request};
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::platform::Prepared;
use crate::ws::WsMessage;
use rt::sync::oneshot;

const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Receives go into the spare capacity of one buffer and every message is
/// split off it zero-copy, so small messages pack into one allocation that
/// is reclaimed in place once the caller has dropped them (no allocation or
/// copy per message). Fragments land directly behind each other, so a
/// message is never copied to be reassembled (only when it outgrows the
/// buffer). A fragment that fills the receive doubles the next one up to
/// [`MAX_RECV`]; after a message the size follows that message's size.
const MIN_RECV: usize = 16 * 1024;
const MAX_RECV: usize = 1024 * 1024;
/// Spare capacity kept after a message; more (left over from bulk traffic)
/// is let go, so the block is freed with the messages that pin it.
const MAX_KEEP: usize = 64 * 1024;
/// RFC 6455 §5.5: control frame payload ≤ 125 bytes (2 for the code).
const MAX_CLOSE_REASON: usize = 123;
/// How long `close()` waits for the peer's close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// RFC 6455 §7.4.1: message too big to process.
const CLOSE_TOO_BIG: u16 = 1009;

/// What occupies the single send slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOp {
    Idle,
    Data,
    /// `close()`: our close frame (`WinHttpWebSocketShutdown`); the peer's
    /// arrives on the receive lane.
    Close,
    /// Teardown after drop: close frame, nobody waits for the reply.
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

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-lane states under one lock"
)]
struct WsState {
    send: SendOp,
    /// Payload `WinHTTP` reads until WRITE/CLOSE/SHUTDOWN completes.
    send_buf: Bytes,
    /// Close / shutdown completion (data sends resolve on issue).
    send_done: Option<Done>,
    send_waiters: Waiters,

    recv_busy: bool,
    /// The message being received (fragments so far); the in-flight receive
    /// writes into its spare capacity, which is never reallocated meanwhile.
    rx: BytesMut,
    /// Spare bytes lent to the in-flight receive.
    rx_lent: usize,
    /// Next receive size.
    rx_len: usize,
    /// `Some(is_text)` while a fragmented message is incomplete.
    partial: Option<bool>,
    ready: VecDeque<Result<WsMessage, NetError>>,
    recv_waiters: Waiters,
    /// `close()` sent our close frame and awaits the peer's: keep a
    /// receive in flight (later data messages are discarded).
    closing: bool,
    close_waiters: Waiters,

    /// Connection-level failure; every later op reports it.
    error: Option<NetError>,
    /// Peer's close frame seen (delivered as `WsMessage::Close`).
    peer_closed: bool,
    /// Our close handshake completed (or was started — no more sends).
    local_closed: bool,
}

pub(super) struct WsShared {
    upgrade: Gate,
    socket: OnceLock<Gate>,
    /// `ClientOptions::max_ws_message`.
    max_message: usize,
    /// Connect + session handles, dropped after both `WinHTTP` handles are gone.
    _session: (ffi::Handle, Arc<Session>),
    /// Strip credentials on upgrade redirects that leave this origin.
    strip_origin: Option<Origin>,
    connect_tx: Done,
    /// The `connect_ws` future went away before completion.
    aborted: AtomicBool,
    /// [`PlatformWebSocket`] dropped: tear down once the send slot is free.
    dropped: AtomicBool,
    /// Pending receive-pump requests (trampoline: one pumper at a time).
    recv_pumps: AtomicUsize,
    state: Mutex<WsState>,
}

/// Async `WinHTTP` WebSocket (no worker thread).
pub(crate) struct PlatformWebSocket {
    shared: Arc<WsShared>,
}

impl std::fmt::Debug for PlatformWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformWebSocket").finish_non_exhaustive()
    }
}

/// Completion of the handshake or of a close / shutdown.
type Done = oneshot::Sender<Result<(), NetError>>;
type DoneRx = oneshot::Receiver<Result<(), NetError>>;

/// Await a [`Done`]; a dropped sender (context torn down) is a cancellation.
async fn finished(rx: DoneRx) -> Result<(), NetError> {
    rx.await.unwrap_or(Err(NetError::Cancelled))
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

fn closed_error() -> NetError {
    NetError::Protocol("websocket is closed".into())
}

/// Tasks parked on one side of the socket. The usual single waiter lives
/// inline, so register → take → wake never allocates.
#[derive(Default)]
struct Waiters {
    first: Option<Waker>,
    rest: Vec<Waker>,
}

impl Waiters {
    fn register(&mut self, cx: &Context<'_>) {
        let w = cx.waker();
        match &self.first {
            None => self.first = Some(w.clone()),
            Some(f) if f.will_wake(w) => {}
            Some(_) if self.rest.iter().any(|r| r.will_wake(w)) => {}
            Some(_) => self.rest.push(w.clone()),
        }
    }

    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// Move the waiters out (woken after the state lock is released).
    fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Forget `w` (its future was dropped).
    fn remove(&mut self, w: &Waker) {
        if self.first.as_ref().is_some_and(|f| f.will_wake(w)) {
            self.first = self.rest.pop();
        } else {
            self.rest.retain(|r| !r.will_wake(w));
        }
    }

    fn wake(self) {
        self.first
            .into_iter()
            .chain(self.rest)
            .for_each(Waker::wake);
    }
}

/// Upgrade `req` (a `ws(s)` URL; the method is always `GET`).
pub(super) async fn connect(
    session: &Arc<Session>,
    options: &ClientOptions,
    mut req: Prepared,
    hop: Option<&Hop>,
) -> Result<PlatformWebSocket, NetError> {
    req.method = http::Method::GET;
    // The upgrade is a plain HTTP/1.1 exchange: no QUIC, no body decoding.
    (req.h3, req.decompress) = (false, false);
    let opened = open_request(session, &req, options, hop, RedirectMode::Native)?;
    let h = opened.request.raw();
    // SAFETY: valid request handle; this option takes no buffer.
    if unsafe { wh::WinHttpSetOption(h, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, ptr::null(), 0) }
        == 0
    {
        return Err(ffi::last_error("WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET"));
    }
    // Keep the upgrade off HTTP/2 (best effort; WinHTTP has no RFC 8441).
    ffi::tune(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 0u32);
    ffi::set_callback(h, callback, opened.callback_flags(FLAGS))?;
    let Opened {
        connect,
        request,
        strip_origin,
        ..
    } = opened;

    let (connect_tx, connect_rx) = oneshot::channel();
    let shared = Arc::new(WsShared {
        upgrade: Gate::new(request),
        socket: OnceLock::new(),
        max_message: usize::try_from(options.max_ws_message).unwrap_or(usize::MAX),
        _session: (connect, Arc::clone(session)),
        strip_origin,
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
            rx_len: MIN_RECV,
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
    #[cfg(test)]
    super::LIVE_WS.fetch_add(1, Ordering::SeqCst);

    let lent = ffi::lend(&shared);
    if let Err(code) = ffi::set_option(
        shared.upgrade.raw(),
        wh::WINHTTP_OPTION_CONTEXT_VALUE,
        &lent,
    ) {
        // SAFETY: the OS never saw the pointer.
        drop(unsafe { ffi::reclaim::<WsShared>(lent) });
        shared.upgrade.close();
        return Err(ffi::map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }

    // Abort the handshake if this future is dropped before it resolves.
    let guard = AbortOnDrop(Some(Arc::clone(&shared)));
    let sent = shared.upgrade.call(|h| {
        // SAFETY: valid request handle; no body.
        ffi::pending(unsafe { wh::WinHttpSendRequest(h, ptr::null(), 0, ptr::null(), 0, 0, lent) })
    });
    if let Some(Err(code)) = sent {
        shared.fail_upgrade(ffi::map_error("WinHttpSendRequest", code));
    }
    finished(connect_rx).await?;
    guard.disarm();
    Ok(PlatformWebSocket { shared })
}

struct AbortOnDrop(Option<Arc<WsShared>>);

impl AbortOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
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
        self.state.lock().expect("websocket state lock poisoned")
    }

    fn fail_upgrade(&self, err: NetError) {
        let _ = self.connect_tx.complete(Err(err));
        self.upgrade.close();
    }

    fn on_upgrade_sent(&self) {
        // SAFETY: valid request handle.
        let rc = self
            .upgrade
            .call(|h| ffi::pending(unsafe { wh::WinHttpReceiveResponse(h, ptr::null_mut()) }));
        if let Some(Err(code)) = rc {
            self.fail_upgrade(ffi::map_error("WinHttpReceiveResponse", code));
        }
    }

    fn on_upgrade_headers(self: &Arc<Self>) {
        let socket = self.upgrade.call(|h| -> Result<ffi::Handle, NetError> {
            let status = ffi::query_status(h)?;
            if status != http::StatusCode::SWITCHING_PROTOCOLS {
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
        // socket's HANDLE_CLOSING). A failure drops — closes — the handle
        // while its context is still 0.
        if let Err(err) = ffi::set_callback(socket.raw(), callback, FLAGS) {
            return self.fail_upgrade(err);
        }
        let lent = ffi::lend(self);
        if let Err(code) = ffi::set_option(socket.raw(), wh::WINHTTP_OPTION_CONTEXT_VALUE, &lent) {
            // SAFETY: the OS never saw the pointer.
            drop(unsafe { ffi::reclaim::<Self>(lent) });
            return self.fail_upgrade(ffi::map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
        }
        // Publish: from here on the socket is closed only through its gate.
        let gate = self.socket.get_or_init(|| Gate::new(socket));
        fence(Ordering::SeqCst);
        // MS sample: the request handle is no longer needed after the upgrade.
        self.upgrade.close();
        if self.aborted.load(Ordering::SeqCst) {
            gate.close();
            return;
        }
        let _ = self.connect_tx.complete(Ok(()));
    }

    // —— send slot (data / close / shutdown) ——

    /// Acquire the send slot and start `op` with `payload` (moved in once
    /// the slot is free). Returns the completion receiver for close /
    /// shutdown; a data send is done once `WinHTTP` accepted it.
    fn poll_start_send(
        &self,
        cx: &Context<'_>,
        op: SendOp,
        ty: wh::WINHTTP_WEB_SOCKET_BUFFER_TYPE,
        code: u16,
        payload: &mut Bytes,
    ) -> Poll<Result<Option<DoneRx>, NetError>> {
        let (rx, buf) = {
            let mut s = self.state();
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            if s.local_closed {
                return Poll::Ready(Err(closed_error()));
            }
            if s.send != SendOp::Idle {
                s.send_waiters.register(cx);
                return Poll::Pending;
            }
            let rx = (op != SendOp::Data).then(|| {
                let (tx, rx) = oneshot::channel();
                s.send_done = Some(tx);
                rx
            });
            s.send = op;
            // Moved, not cloned: cloning a `Vec`-backed `Bytes` allocates.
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
                // the matching completion (or `HANDLE_CLOSING`).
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
            Some(0 | windows_sys::Win32::Foundation::ERROR_IO_PENDING) => return Ok(()),
            Some(code) => ffi::map_error(op.api(), code),
            None => closed_error(),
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
            let mut close_waiters = Waiters::default();
            if let Err(err) = &result
                && op != SendOp::Data
            {
                s.error.get_or_insert_with(|| err.clone());
                close_waiters = s.close_waiters.take();
            }
            (s.send_done.take(), s.send_waiters.take(), close_waiters)
        };
        if let Some(tx) = done {
            let _ = tx.complete(result);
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
            if s.peer_closed {
                return Poll::Ready(Ok(()));
            }
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            s.close_waiters.register(cx);
            reg.track(cx);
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
                return Poll::Ready(Err(closed_error()));
            }
            s.recv_waiters.register(cx);
            reg.track(cx);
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
            let want = s.rx_len.min(room);
            // Reclaims in place when every message split off is dropped.
            s.rx.reserve(want);
            let spare = s.rx.spare_capacity_mut();
            let dst = (
                spare.as_mut_ptr(),
                spare.len().min(want).min(u32::MAX as usize),
            );
            s.rx_lent = dst.1;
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
            Some(0 | windows_sys::Win32::Foundation::ERROR_IO_PENDING) => {}
            Some(code) => self.recv_failed(ffi::map_error("WinHttpWebSocketReceive", code)),
            None => self.recv_failed(closed_error()),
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
            self.state().recv_busy = false;
            return self.on_peer_close();
        }
        let mut too_big = false;
        let mut close_waiters = Waiters::default();
        let waiters = {
            let mut guard = self.state();
            let s = &mut *guard;
            s.recv_busy = false;
            let n = (status.dwBytesTransferred as usize).min(s.rx_lent);
            let len = s.rx.len();
            // SAFETY: WinHTTP initialised `n` bytes of the spare capacity
            // lent by `issue_recv`.
            unsafe { s.rx.set_len(len + n) };
            let text = matches!(ty, TEXT | TEXT_FRAG);
            if s.rx.len() > self.max_message {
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
                Waiters::default()
            } else {
                match ty {
                    TEXT_FRAG | BIN_FRAG => {
                        s.partial.get_or_insert(text);
                        if n == s.rx_lent {
                            s.rx_len = (s.rx_len * 2).min(MAX_RECV);
                        }
                        Waiters::default()
                    }
                    TEXT | BIN => {
                        let text = s.partial.take().unwrap_or(text);
                        let payload = s.rx.split().freeze();
                        s.rx_len = payload
                            .len()
                            .checked_next_power_of_two()
                            .map_or(MAX_RECV, |n| n.clamp(MIN_RECV, MAX_RECV));
                        if s.rx.capacity() > MAX_KEEP {
                            s.rx = BytesMut::new();
                        }
                        s.ready.push_back(Ok(if text {
                            WsMessage::Text(payload)
                        } else {
                            WsMessage::Binary(payload)
                        }));
                        s.recv_waiters.take()
                    }
                    other => {
                        s.error.get_or_insert_with(|| {
                            NetError::Protocol(format!("unknown websocket buffer type {other}"))
                        });
                        s.recv_waiters.take()
                    }
                }
            }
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

    fn on_peer_close(&self) {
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
        let close = (rc == Some(0)).then(|| {
            (
                code,
                String::from_utf8_lossy(&reason[..(len as usize).min(reason.len())]).into_owned(),
            )
        });
        let (waiters, close_waiters) = {
            let mut s = self.state();
            if !s.peer_closed {
                s.peer_closed = true;
                s.partial = None;
                if !s.recv_busy {
                    s.rx.clear();
                }
                s.ready.push_back(Ok(WsMessage::Close(close)));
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
            // SAFETY: websocket handles pass a WINHTTP_WEB_SOCKET_ASYNC_RESULT.
            let r = unsafe { &*info.cast::<wh::WINHTTP_WEB_SOCKET_ASYNC_RESULT>() };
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
            // 1001 "going away"; a rejection closes the handle via `send_finished`.
            let _ = self.issue_send(SendOp::Shutdown, 0, 1001, (ptr::null(), 0));
        } else {
            socket.close();
        }
    }
}

impl PlatformWebSocket {
    /// Send one message (one send in flight at a time; later sends queue).
    pub(crate) async fn send(&self, message: WsMessage) -> Result<(), NetError> {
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
        poll_fn(|cx| {
            self.shared
                .poll_start_send(cx, SendOp::Data, ty, 0, &mut payload)
        })
        .await
        .map(drop)
    }

    /// Next data or close message.
    pub(crate) async fn recv(&self) -> Result<WsMessage, NetError> {
        let mut reg = Registration::new(&self.shared, Lane::Recv);
        poll_fn(|cx| self.shared.poll_recv(cx, &mut reg)).await
    }

    /// Close handshake: our close frame, then the peer's (at most
    /// [`CLOSE_TIMEOUT`]; then the connection is dropped). `code` / `reason`
    /// are validated by the core.
    pub(crate) async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let mut reason = Bytes::copy_from_slice(reason.as_bytes());
        let rx = poll_fn(|cx| {
            self.shared
                .poll_start_send(cx, SendOp::Close, 0, code, &mut reason)
        })
        .await?;
        if let Some(rx) = rx {
            finished(rx).await?;
        }
        let mut reg = Registration::new(&self.shared, Lane::Close);
        let peer = poll_fn(|cx| self.shared.poll_peer_close(cx, &mut reg));
        if let Ok(done) = rt::timeout(CLOSE_TIMEOUT, peer).await {
            return done;
        }
        if let Some(socket) = self.shared.socket.get() {
            socket.close();
        }
        Err(NetError::timeout(crate::TimeoutPhase::Idle))
    }
}

/// Which waiter list a [`Registration`] is in.
#[derive(Clone, Copy)]
enum Lane {
    Recv,
    Close,
}

/// The waker a pending poll left in a waiter list; removed when its future
/// is dropped (cancelled), so a stale waiter neither keeps a receive
/// wanted nor gets woken.
struct Registration<'a> {
    shared: &'a WsShared,
    lane: Lane,
    waker: Option<Waker>,
}

impl<'a> Registration<'a> {
    fn new(shared: &'a WsShared, lane: Lane) -> Self {
        Self {
            shared,
            lane,
            waker: None,
        }
    }

    /// Remember `cx`'s waker (called under the state lock, after `register`).
    fn track(&mut self, cx: &Context<'_>) {
        if !self.waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            self.waker = Some(cx.waker().clone());
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.waker.take() {
            let mut s = self.shared.state();
            match self.lane {
                Lane::Recv => s.recv_waiters.remove(&w),
                Lane::Close => s.close_waiters.remove(&w),
            }
        }
    }
}

#[cfg(test)]
impl PlatformWebSocket {
    /// Receive waiters registered right now.
    pub(crate) fn waiting(&self) -> usize {
        let s = self.shared.state();
        usize::from(s.recv_waiters.first.is_some()) + s.recv_waiters.rest.len()
    }
}

#[cfg(test)]
impl Drop for WsShared {
    fn drop(&mut self) {
        super::LIVE_WS.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for PlatformWebSocket {
    fn drop(&mut self) {
        self.shared.on_drop();
    }
}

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
        ffi::contained(|| drop(shared));
        return;
    }
    // SAFETY: the lend is live until this handle's HANDLE_CLOSING.
    let shared = unsafe { ffi::borrow::<WsShared>(context) };
    let handled = ffi::contained(|| dispatch(&shared, h, status, info, len));
    if !handled {
        // A waker panicked: fail everything, contained again.
        ffi::contained(|| {
            shared.fail_upgrade(NetError::io("WinHTTP callback panicked"));
            shared.recv_failed(NetError::io("WinHTTP callback panicked"));
            if let Some(socket) = shared.socket.get() {
                socket.close();
            }
        });
    }
}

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
        wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => shared.send_finished(Ok(())),
        wh::WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            // SAFETY: SECURE_FAILURE passes a DWORD of flags.
            shared.fail_upgrade(unsafe { ffi::secure_failure(info) });
        }
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => shared.on_error(h, info),
        wh::WINHTTP_CALLBACK_STATUS_REDIRECT => {
            if let Some(origin) = &shared.strip_origin {
                // SAFETY: REDIRECT passes the new URL (`len` UTF-16 units).
                let next = unsafe { ffi::redirect_target(info.cast(), len) };
                origin.on_redirect(&shared.upgrade, next.as_ref());
            }
        }
        _ => {}
    }
}
