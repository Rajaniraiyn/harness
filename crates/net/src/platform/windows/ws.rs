//! Async WinHTTP WebSocket on the client's shared session — zero threads.
//!
//! Upgrade request (async send / receive / 101) → `WinHttpWebSocketCompleteUpgrade`
//! → the upgrade request handle is closed. The socket then runs one
//! outstanding send (or close / shutdown) and one outstanding receive at a
//! time, completed through `WRITE_COMPLETE` / `READ_COMPLETE` callbacks.
//!
//! Ownership: one [`WsShared`] with an [`ArcCtx`] lease per WinHTTP handle
//! (upgrade request, socket); each lease is reclaimed by that handle's
//! `HANDLE_CLOSING`. Buffers WinHTTP may still be using live in `WsShared`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::future::poll_fn;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use bytes::{Bytes, BytesMut};
use lease::ArcCtx;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, FALSE, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;

use super::Session;
use super::ffi::{self, Gate, Handle, Hinternet};
use super::transfer::INSECURE_FLAGS;
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::request::Request;
use crate::util::{Oneshot, OneshotSender, lock};
use crate::ws::WsMessage;

const FLAGS: u32 = WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
    | WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE
    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Receive buffer; larger messages arrive as `*_FRAGMENT` pieces.
const RECV_BUF: usize = 16 * 1024;
/// RFC 6455 §5.5: control frame payload ≤ 125 bytes (2 for the code).
const MAX_CLOSE_REASON: usize = 123;

/// What occupies the single send slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendOp {
    Idle,
    Data,
    Close,
    Shutdown,
}

struct WsState {
    send: SendOp,
    /// Payload WinHTTP reads until WRITE/CLOSE/SHUTDOWN completes.
    send_buf: Bytes,
    send_done: Option<OneshotSender<()>>,
    send_waiters: Vec<Waker>,

    recv_busy: bool,
    recv_pumping: bool,
    recv_repump: bool,
    /// Allocated on first receive; never replaced while a receive is in flight.
    recv_buf: Option<Box<[u8]>>,
    /// In-progress fragmented message: (is_text, bytes so far).
    partial: Option<(bool, BytesMut)>,
    ready: VecDeque<Result<WsMessage, NetError>>,
    recv_waiters: Vec<Waker>,

    /// Connection-level failure; every later op reports it.
    error: Option<NetError>,
    /// Peer's close frame seen (delivered as `WsMessage::Close`).
    peer_closed: bool,
    /// Our close handshake completed (or was started — no more sends).
    local_closed: bool,
    /// `PlatformWebSocket` dropped: tear down once the send slot is free.
    dropped: bool,
}

pub(super) struct WsShared {
    upgrade: Gate,
    socket: OnceLock<Gate>,
    _connect: Handle,
    _session: Arc<Session>,
    connect_tx: Mutex<Option<OneshotSender<()>>>,
    /// The `connect_ws` future went away before completion.
    aborted: AtomicBool,
    state: Mutex<WsState>,
}

/// Async WinHTTP WebSocket (no worker thread).
pub struct PlatformWebSocket {
    shared: Arc<WsShared>,
}

fn closed_error() -> NetError {
    NetError::Protocol("websocket is closed".into())
}

fn register(waiters: &mut Vec<Waker>, cx: &Context<'_>) {
    if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
        waiters.push(cx.waker().clone());
    }
}

fn wake_all(waiters: Vec<Waker>) {
    for w in waiters {
        w.wake();
    }
}

/// `ws://` / `wss://` → the `http(s)://` form WinHttpCrackUrl understands.
fn http_url(url: &str) -> String {
    let lower = |n: usize| url.get(..n).map(str::to_ascii_lowercase);
    if lower(6).as_deref() == Some("wss://") {
        format!("https://{}", &url[6..])
    } else if lower(5).as_deref() == Some("ws://") {
        format!("http://{}", &url[5..])
    } else {
        url.to_owned()
    }
}

pub(super) async fn connect(
    session: &Arc<Session>,
    req: &Request,
    options: &ClientOptions,
) -> Result<PlatformWebSocket, NetError> {
    let target = ffi::crack_url(&http_url(&req.url))?;
    // SAFETY: valid session handle; NUL-terminated host.
    let connect = Handle::new(
        unsafe { WinHttpConnect(session.raw(), target.host.as_ptr(), target.port, 0) },
        "WinHttpConnect",
    )?;
    let get = ffi::wide("GET");
    // SAFETY: valid connect handle; NUL-terminated strings.
    let request = Handle::new(
        unsafe {
            WinHttpOpenRequest(
                connect.raw(),
                get.as_ptr(),
                target.path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                if target.secure { WINHTTP_FLAG_SECURE } else { 0 },
            )
        },
        "WinHttpOpenRequest",
    )?;
    let h = request.raw();
    // SAFETY: valid request handle; this option takes no buffer.
    if unsafe { WinHttpSetOption(h, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, ptr::null(), 0) } == FALSE {
        return Err(ffi::last_error("WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET"));
    }
    // The upgrade is HTTP/1.1-only; keep this request off H2/H3 (best effort).
    ffi::tune(h, WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 0u32);
    if !req.options.use_cookies {
        ffi::tune(h, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_DISABLE_COOKIES);
    }
    if options.insecure_skip_verify {
        ffi::set_option(h, WINHTTP_OPTION_SECURITY_FLAGS, &INSECURE_FLAGS)
            .map_err(|c| ffi::map_error("WINHTTP_OPTION_SECURITY_FLAGS", c))?;
    }
    if let Some(timeout) = req.options.timeout {
        ffi::set_timeouts(h, timeout);
    }
    let headers: Vec<(&[u8], &[u8])> = req
        .headers
        .iter()
        .map(|(n, v)| (n.as_str().as_bytes(), v.as_bytes()))
        .collect();
    ffi::add_request_headers(h, &headers)?;
    ffi::set_callback(h, callback, FLAGS)?;

    let (connect_tx, connect_rx) = Oneshot::channel();
    let shared = Arc::new(WsShared {
        upgrade: Gate::new(request.into_raw()),
        socket: OnceLock::new(),
        _connect: connect,
        _session: Arc::clone(session),
        connect_tx: Mutex::new(Some(connect_tx)),
        aborted: AtomicBool::new(false),
        state: Mutex::new(WsState {
            send: SendOp::Idle,
            send_buf: Bytes::new(),
            send_done: None,
            send_waiters: Vec::new(),
            recv_busy: false,
            recv_pumping: false,
            recv_repump: false,
            recv_buf: None,
            partial: None,
            ready: VecDeque::new(),
            recv_waiters: Vec::new(),
            error: None,
            peer_closed: false,
            local_closed: false,
            dropped: false,
        }),
    });
    #[cfg(test)]
    super::LIVE_WS.fetch_add(1, Ordering::SeqCst);

    let lease = ArcCtx::leak(Arc::clone(&shared)) as usize;
    if let Err(code) = ffi::set_option(shared.upgrade.raw(), WINHTTP_OPTION_CONTEXT_VALUE, &lease) {
        // SAFETY: the OS never saw the pointer.
        drop(unsafe { ArcCtx::from_raw(lease as *mut WsShared) }.reclaim());
        shared.upgrade.close();
        return Err(ffi::map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }

    // Abort the handshake if this future is dropped before it resolves.
    let guard = AbortOnDrop(Some(Arc::clone(&shared)));
    let sent = shared.upgrade.call(|h| {
        // SAFETY: valid request handle; no body.
        let ok = unsafe { WinHttpSendRequest(h, ptr::null(), 0, ptr::null(), 0, 0, lease) };
        // SAFETY: thread-local read right after the call.
        if ok == FALSE { Err(unsafe { GetLastError() }) } else { Ok(()) }
    });
    if let Some(Err(code)) = sent
        && code != ERROR_IO_PENDING
    {
        shared.fail_upgrade(ffi::map_error("WinHttpSendRequest", code));
    }
    connect_rx.await?;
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
            shared.aborted.store(true, Ordering::Release);
            shared.upgrade.close();
            if let Some(socket) = shared.socket.get() {
                socket.close();
            }
        }
    }
}

impl WsShared {
    fn fail_upgrade(&self, err: NetError) {
        if let Some(tx) = lock(&self.connect_tx).take() {
            tx.complete(Err(err));
        }
        self.upgrade.close();
    }

    fn on_upgrade_sent(&self) {
        let rc = self.upgrade.call(|h| {
            // SAFETY: valid request handle.
            let ok = unsafe { WinHttpReceiveResponse(h, ptr::null_mut()) };
            // SAFETY: thread-local read right after the call.
            if ok == FALSE { Err(unsafe { GetLastError() }) } else { Ok(()) }
        });
        if let Some(Err(code)) = rc
            && code != ERROR_IO_PENDING
        {
            self.fail_upgrade(ffi::map_error("WinHttpReceiveResponse", code));
        }
    }

    fn on_upgrade_headers(self: &Arc<Self>) {
        let socket = self.upgrade.call(|h| -> Result<Hinternet, NetError> {
            let status = ffi::query_status(h)?;
            if status.as_u16() != 101 {
                return Err(NetError::Protocol(format!(
                    "websocket upgrade expected 101, got {status}"
                )));
            }
            let lease = ArcCtx::leak(Arc::clone(self)) as usize;
            // SAFETY: valid upgraded request; the socket handle's context is a
            // second lease, reclaimed by the socket's HANDLE_CLOSING.
            let socket = unsafe { WinHttpWebSocketCompleteUpgrade(h, lease) };
            if socket.is_null() {
                let err = ffi::last_error("WinHttpWebSocketCompleteUpgrade");
                // SAFETY: no handle took the lease.
                drop(unsafe { ArcCtx::from_raw(lease as *mut WsShared) }.reclaim());
                return Err(err);
            }
            Ok(socket)
        });
        let socket = match socket {
            Some(Ok(s)) => s,
            Some(Err(err)) => return self.fail_upgrade(err),
            None => return,
        };
        // Close the socket only through its gate from here on.
        let gate = self.socket.get_or_init(|| Gate::new(socket));
        // Inherited from the request on current builds; set explicitly anyway.
        if let Err(err) = ffi::set_callback(gate.raw(), callback, FLAGS) {
            gate.close();
            return self.fail_upgrade(err);
        }
        // MS sample: the request handle is no longer needed after the upgrade.
        self.upgrade.close();
        if self.aborted.load(Ordering::Acquire) {
            gate.close();
            return;
        }
        if let Some(tx) = lock(&self.connect_tx).take() {
            tx.complete(Ok(()));
        }
    }

    fn socket(&self) -> Option<&Gate> {
        self.socket.get()
    }

    // —— send slot (data / close / shutdown) ——

    /// Acquire the send slot and start `op`. Returns the completion receiver.
    fn poll_start_send(
        &self,
        cx: &Context<'_>,
        op: SendOp,
        ty: WINHTTP_WEB_SOCKET_BUFFER_TYPE,
        code: u16,
        payload: &Bytes,
    ) -> Poll<Result<Oneshot<()>, NetError>> {
        let rx = {
            let mut s = lock(&self.state);
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            if s.local_closed {
                return Poll::Ready(Err(closed_error()));
            }
            if s.send != SendOp::Idle {
                register(&mut s.send_waiters, cx);
                return Poll::Pending;
            }
            let (tx, rx) = Oneshot::channel();
            s.send = op;
            s.send_buf = payload.clone();
            s.send_done = Some(tx);
            if op == SendOp::Close {
                s.local_closed = true;
            }
            rx
        };
        self.issue_send(op, ty, code, payload);
        Poll::Ready(Ok(rx))
    }

    fn issue_send(&self, op: SendOp, ty: WINHTTP_WEB_SOCKET_BUFFER_TYPE, code: u16, payload: &Bytes) {
        let (p, n) = if payload.is_empty() {
            (ptr::null(), 0)
        } else {
            (payload.as_ptr().cast::<c_void>(), payload.len() as u32)
        };
        let rc = self.socket().and_then(|g| {
            g.call(|h| {
                // SAFETY: the payload is kept alive in `state.send_buf` until
                // the matching completion (or HANDLE_CLOSING).
                unsafe {
                    match op {
                        SendOp::Data => WinHttpWebSocketSend(h, ty, p, n),
                        SendOp::Close => WinHttpWebSocketClose(h, code, p, n),
                        SendOp::Shutdown => WinHttpWebSocketShutdown(h, code, p, n),
                        SendOp::Idle => 0,
                    }
                }
            })
        });
        let api = match op {
            SendOp::Close => "WinHttpWebSocketClose",
            SendOp::Shutdown => "WinHttpWebSocketShutdown",
            SendOp::Data | SendOp::Idle => "WinHttpWebSocketSend",
        };
        match rc {
            Some(0 | ERROR_IO_PENDING) => {}
            Some(code) => self.send_finished(Err(ffi::map_error(api, code))),
            None => self.send_finished(Err(closed_error())),
        }
    }

    /// Completion of whatever held the send slot.
    fn send_finished(&self, result: Result<(), NetError>) {
        let ok = result.is_ok();
        let (done, waiters, op, dropped) = {
            let mut s = lock(&self.state);
            let op = std::mem::replace(&mut s.send, SendOp::Idle);
            s.send_buf = Bytes::new();
            if op == SendOp::Close {
                s.local_closed = true;
            }
            if let Err(err) = &result
                && op != SendOp::Data
            {
                s.error.get_or_insert_with(|| err.clone());
            }
            (s.send_done.take(), std::mem::take(&mut s.send_waiters), op, s.dropped)
        };
        if let Some(tx) = done {
            tx.complete(result);
        }
        wake_all(waiters);
        if op == SendOp::Close && ok {
            // Close handshake done: surface the peer's close frame to receivers
            // (deduplicated if a receive already delivered it).
            self.on_peer_close();
        }
        if dropped {
            self.teardown();
        }
    }

    // —— receive ——

    fn poll_recv(&self, cx: &Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        {
            let mut s = lock(&self.state);
            if let Some(msg) = s.ready.pop_front() {
                return Poll::Ready(msg);
            }
            if let Some(err) = &s.error {
                return Poll::Ready(Err(err.clone()));
            }
            if s.peer_closed || (s.local_closed && s.send == SendOp::Idle && !s.recv_busy) {
                return Poll::Ready(Err(closed_error()));
            }
            register(&mut s.recv_waiters, cx);
        }
        self.pump_recv();
        Poll::Pending
    }

    /// Keep one receive in flight while someone waits or a message is partial.
    fn pump_recv(&self) {
        loop {
            let (p, n) = {
                let mut s = lock(&self.state);
                if s.recv_pumping {
                    s.recv_repump = true;
                    return;
                }
                let wanted = s.ready.is_empty() && (!s.recv_waiters.is_empty() || s.partial.is_some());
                if s.recv_busy || !wanted || s.error.is_some() || s.peer_closed || s.local_closed || s.dropped {
                    return;
                }
                let buf = s.recv_buf.get_or_insert_with(|| vec![0u8; RECV_BUF].into_boxed_slice());
                let p = buf.as_mut_ptr();
                s.recv_busy = true;
                s.recv_pumping = true;
                (p, RECV_BUF as u32)
            };
            let rc = self.socket().and_then(|g| {
                g.call(|h| {
                    // SAFETY: `recv_buf` lives in the shared state (never
                    // replaced while `recv_busy`) until HANDLE_CLOSING.
                    unsafe { WinHttpWebSocketReceive(h, p.cast(), n, ptr::null_mut(), ptr::null_mut()) }
                })
            });
            let again = {
                let mut s = lock(&self.state);
                s.recv_pumping = false;
                std::mem::take(&mut s.recv_repump)
            };
            match rc {
                Some(0 | ERROR_IO_PENDING) => {}
                Some(code) => return self.recv_failed(ffi::map_error("WinHttpWebSocketReceive", code)),
                None => return self.recv_failed(closed_error()),
            }
            if !again {
                return;
            }
        }
    }

    fn recv_failed(&self, err: NetError) {
        {
            let mut s = lock(&self.state);
            s.recv_busy = false;
            s.error.get_or_insert(err);
        }
        self.wake_receivers();
        self.teardown_if_dropped();
    }

    fn on_read(&self, status: WINHTTP_WEB_SOCKET_STATUS) {
        let n = status.dwBytesTransferred as usize;
        let is_close = status.eBufferType == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE;
        let waiters = {
            let mut guard = lock(&self.state);
            let s = &mut *guard;
            s.recv_busy = false;
            let data = s.recv_buf.as_deref().map_or(&[][..], |b| &b[..n.min(b.len())]);
            let text = matches!(
                status.eBufferType,
                WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE | WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE
            );
            match status.eBufferType {
                WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE | WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE => {
                    s.partial
                        .get_or_insert_with(|| (text, BytesMut::new()))
                        .1
                        .extend_from_slice(data);
                    Vec::new()
                }
                WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE | WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE => {
                    let (text, payload) = match s.partial.take() {
                        Some((t, mut acc)) => {
                            acc.extend_from_slice(data);
                            (t, acc.freeze())
                        }
                        None => (text, Bytes::copy_from_slice(data)),
                    };
                    s.ready.push_back(Ok(if text {
                        WsMessage::Text(payload)
                    } else {
                        WsMessage::Binary(payload)
                    }));
                    std::mem::take(&mut s.recv_waiters)
                }
                _ if is_close => Vec::new(),
                other => {
                    s.error
                        .get_or_insert_with(|| NetError::Protocol(format!("unknown websocket buffer type {other}")));
                    std::mem::take(&mut s.recv_waiters)
                }
            }
        };
        if is_close {
            self.on_peer_close();
            return;
        }
        wake_all(waiters);
        self.pump_recv();
    }

    fn on_peer_close(&self) {
        let mut code = 0u16;
        let mut reason = [0u8; MAX_CLOSE_REASON];
        let mut len = 0u32;
        let rc = self.socket().and_then(|g| {
            g.call(|h| {
                // SAFETY: out-buffers valid for the call.
                unsafe {
                    WinHttpWebSocketQueryCloseStatus(
                        h,
                        &mut code,
                        reason.as_mut_ptr().cast(),
                        reason.len() as u32,
                        &mut len,
                    )
                }
            })
        });
        let close = (rc == Some(0)).then(|| {
            let why = String::from_utf8_lossy(&reason[..(len as usize).min(reason.len())]).into_owned();
            (code, why)
        });
        let waiters = {
            let mut s = lock(&self.state);
            if !s.peer_closed {
                s.peer_closed = true;
                s.partial = None;
                s.ready.push_back(Ok(WsMessage::Close(close)));
            }
            std::mem::take(&mut s.recv_waiters)
        };
        wake_all(waiters);
        self.teardown_if_dropped();
    }

    fn wake_receivers(&self) {
        let waiters = std::mem::take(&mut lock(&self.state).recv_waiters);
        wake_all(waiters);
    }

    fn on_error(&self, h: Hinternet, info: *const c_void) {
        let is_socket = self.socket().is_some_and(|g| g.raw() == h);
        if !is_socket {
            let err = if info.is_null() {
                NetError::io("WinHTTP websocket upgrade failed")
            } else {
                // SAFETY: request handles pass a WINHTTP_ASYNC_RESULT.
                let r = unsafe { &*info.cast::<WINHTTP_ASYNC_RESULT>() };
                ffi::map_error(ffi::api_name(r.dwResult), r.dwError)
            };
            return self.fail_upgrade(err);
        }
        let (op, err) = if info.is_null() {
            (-1, NetError::io("WinHTTP websocket error"))
        } else {
            // SAFETY: websocket handles pass a WINHTTP_WEB_SOCKET_ASYNC_RESULT.
            let r = unsafe { &*info.cast::<WINHTTP_WEB_SOCKET_ASYNC_RESULT>() };
            let api = match r.Operation {
                WINHTTP_WEB_SOCKET_SEND_OPERATION => "WinHttpWebSocketSend",
                WINHTTP_WEB_SOCKET_RECEIVE_OPERATION => "WinHttpWebSocketReceive",
                WINHTTP_WEB_SOCKET_CLOSE_OPERATION => "WinHttpWebSocketClose",
                _ => "WinHttpWebSocketShutdown",
            };
            (r.Operation, ffi::map_error(api, r.AsyncResult.dwError))
        };
        lock(&self.state).error.get_or_insert_with(|| err.clone());
        if op == WINHTTP_WEB_SOCKET_RECEIVE_OPERATION {
            self.recv_failed(err);
        } else {
            // Receivers observe `error`; an in-flight receive completes on its own.
            self.wake_receivers();
            self.send_finished(Err(err));
        }
    }

    // —— teardown ——

    fn on_drop(&self) {
        lock(&self.state).dropped = true;
        self.wake_receivers();
        self.teardown();
    }

    fn teardown_if_dropped(&self) {
        if lock(&self.state).dropped {
            self.teardown();
        }
    }

    /// After drop: send a close frame if the connection is still healthy
    /// (never waiting for the peer), then close the handle.
    fn teardown(&self) {
        let Some(socket) = self.socket() else { return };
        let shutdown = {
            let mut s = lock(&self.state);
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
            // 1001 "going away".
            self.issue_send(SendOp::Shutdown, 0, 1001, &Bytes::new());
        } else {
            socket.close();
        }
    }
}

impl PlatformWebSocket {
    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (ty, payload) = match message {
            WsMessage::Text(b) => (WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE, b),
            WsMessage::Binary(b) => (WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE, b),
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                return self.close(code, &reason).await;
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Unsupported(
                    "winhttp websocket: ping/pong are handled by the OS keepalive",
                ));
            }
        };
        if u32::try_from(payload.len()).is_err() {
            return Err(NetError::Invalid("websocket message of 4 GiB or more".into()));
        }
        let rx = poll_fn(|cx| self.shared.poll_start_send(cx, SendOp::Data, ty, 0, &payload)).await?;
        rx.await
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        poll_fn(|cx| self.shared.poll_recv(cx)).await
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        if reason.len() > MAX_CLOSE_REASON {
            return Err(NetError::Invalid(format!(
                "websocket close reason longer than {MAX_CLOSE_REASON} bytes"
            )));
        }
        let reason = Bytes::copy_from_slice(reason.as_bytes());
        let rx = poll_fn(|cx| self.shared.poll_start_send(cx, SendOp::Close, 0, code, &reason)).await?;
        rx.await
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

unsafe extern "system" fn callback(h: Hinternet, context: usize, status: u32, info: *mut c_void, _len: u32) {
    if context == 0 {
        return;
    }
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: each handle (upgrade request, socket) holds one lease set as
        // its context; HANDLE_CLOSING is its last notification.
        drop(unsafe { ArcCtx::from_raw(context as *mut WsShared) }.reclaim());
        return;
    }
    // SAFETY: lease live until this handle's HANDLE_CLOSING.
    let shared: Arc<WsShared> = unsafe { ffi::clone_lease(context) };
    match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => shared.on_upgrade_sent(),
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => shared.on_upgrade_headers(),
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if !info.is_null() => {
            // SAFETY: websocket READ_COMPLETE passes a WINHTTP_WEB_SOCKET_STATUS.
            let st = unsafe { info.cast::<WINHTTP_WEB_SOCKET_STATUS>().read_unaligned() };
            shared.on_read(st);
        }
        WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
        | WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => shared.send_finished(Ok(())),
        WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            let flags = if info.is_null() {
                0
            } else {
                // SAFETY: SECURE_FAILURE passes a DWORD of flags.
                unsafe { info.cast::<u32>().read_unaligned() }
            };
            shared.fail_upgrade(ffi::secure_failure(flags));
        }
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => shared.on_error(h, info),
        _ => {}
    }
}
