//! Async `WinHTTP` WebSocket on the client's shared session: zero threads.
//!
//! Upgrade request (async send / receive / 101) →
//! `WinHttpWebSocketCompleteUpgrade` → the upgrade request handle is closed.
//! The socket then runs one outstanding send (or shutdown) and one
//! outstanding receive at a time, completed through `WRITE_COMPLETE` /
//! `READ_COMPLETE`. `WinHTTP` answers pings and sends keepalive pings itself
//! (every 30 s). Messages are capped at `ClientOptions::max_ws_message`
//! before the buffer grows.
//!
//! Dropping the socket sends a close frame, waits for nothing, and closes
//! the handle.
//!
//! Ownership: one [`WsShared`] lent once per `WinHTTP` handle (upgrade
//! request, socket); each lend is reclaimed by that handle's
//! `HANDLE_CLOSING`. Buffers `WinHTTP` may still be using live in `WsShared`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};

use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::ffi::{self, Gate, Hinternet};
use super::{Opened, Session, Strip, open_request};
use crate::error::NetError;
use crate::transport::{Prepared, WsTransport};
use crate::util::oneshot;
use crate::ws::{Inbox, MAX_CLOSE_REASON, WsMessage, closed};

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

/// Completion of the handshake.
type Done = oneshot::Sender<()>;

#[derive(Default)]
struct WsState {
    /// The payload `WinHTTP` reads until WRITE / SHUTDOWN completes (that of
    /// our close frame is empty).
    sending: Option<Bytes>,
    /// What goes after it.
    queue: VecDeque<Bytes>,
    /// Our close frame went out, or could not.
    shut: bool,

    recv_busy: bool,
    /// The message being received (fragments so far); the in-flight receive
    /// writes into its spare capacity, never reallocated meanwhile.
    rx: BytesMut,
    /// Spare bytes lent to the in-flight receive.
    rx_lent: usize,
    inbox: Inbox,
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

/// Upgrade `req` (a `ws(s)` URL; the method is always `GET`).
pub(super) async fn connect(
    session: &Arc<Session>,
    mut req: Prepared,
) -> Result<WinHttpWebSocket, NetError> {
    req.method = crate::http::Method::GET;
    // The upgrade is a plain HTTP/1.1 exchange: no QUIC, no body decoding.
    (req.h3, req.decompress) = (false, false);
    let opened = open_request(session, &req)?;
    let h = opened.request.raw();
    ffi::set_flag_option(h, wh::WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET)?;
    // Keep the upgrade off HTTP/2 (best effort; WinHTTP has no RFC 8441).
    ffi::tune(h, wh::WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, 0u32);
    ffi::set_callback(h, callback, FLAGS | wh::WINHTTP_CALLBACK_FLAG_REDIRECT)?;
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
        state: Mutex::default(),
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
    connect_rx.await?;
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

    // —— send ——

    /// Send the message in `state.sending`; without one, our close frame.
    fn issue_send(&self, text: Option<&Bytes>) {
        let rc = self.socket.get().and_then(|g| {
            g.call(|h| match text {
                // SAFETY: the payload is kept alive in `state.sending` until
                // the matching completion (or HANDLE_CLOSING); its length was
                // checked.
                Some(text) => unsafe {
                    wh::WinHttpWebSocketSend(
                        h,
                        wh::WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
                        text.as_ptr().cast(),
                        text.len() as u32,
                    )
                },
                // SAFETY: no payload. Shutdown (unlike Close) may overlap the
                // receive lane.
                None => unsafe { wh::WinHttpWebSocketShutdown(h, GOING_AWAY, ptr::null(), 0) },
            })
        });
        match rc {
            Some(0 | ERROR_IO_PENDING) => {}
            Some(code) => self.failed(ffi::map_error("WinHttpWebSocketSend", code), false),
            None => self.failed(closed(), false),
        }
    }

    /// `WinHTTP` is done with `state.sending`: the next one.
    fn sent(&self) {
        let next = {
            let mut s = self.state();
            s.sending = s.queue.pop_front();
            s.sending.clone()
        };
        match next {
            Some(text) => self.issue_send(Some(&text)),
            None => self.teardown_if_dropped(),
        }
    }

    // —— receive ——

    /// Keep one receive in flight while someone waits. Trampolined like the
    /// HTTP body pump.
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
            if s.recv_busy || !s.inbox.wants() || self.dropped.load(Ordering::Acquire) {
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
            Some(code) => self.failed(ffi::map_error("WinHttpWebSocketReceive", code), true),
            None => self.failed(closed(), true),
        }
    }

    /// Nothing goes in or out any more. `recv`: it was a receive that
    /// failed, else a send.
    fn failed(&self, err: NetError, recv: bool) {
        let waker = {
            let mut s = self.state();
            if recv {
                s.recv_busy = false;
            } else {
                s.sending = None;
                s.queue.clear();
            }
            s.inbox.end(err)
        };
        waker.into_iter().for_each(Waker::wake);
        self.teardown_if_dropped();
    }

    fn on_read(&self, status: wh::WINHTTP_WEB_SOCKET_STATUS) {
        use wh::{
            WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE as BINARY,
            WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE as CLOSE,
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE as TEXT,
        };
        let ty = status.eBufferType;
        if ty == CLOSE {
            return self.on_peer_close();
        }
        let waker = {
            let mut guard = self.state();
            let s = &mut *guard;
            s.recv_busy = false;
            let n = (status.dwBytesTransferred as usize).min(s.rx_lent);
            let len = s.rx.len();
            // SAFETY: WinHTTP initialised `n` bytes of the spare capacity
            // lent by `issue_recv` (`n` ≤ the lent length).
            unsafe { s.rx.set_len(len + n) };
            if s.rx.len() > self.max_message {
                s.rx = BytesMut::new();
                s.inbox.end(NetError::BodyLimit(self.max_message as u64))
            } else if ty == TEXT || ty == BINARY {
                let payload = if s.rx.len() < COPY_MAX.max(s.rx.capacity() / 8) {
                    let small = Bytes::copy_from_slice(&s.rx);
                    s.rx.clear();
                    small
                } else {
                    std::mem::take(&mut s.rx).freeze()
                };
                // (Only the last fragment says so.)
                s.inbox.push(if ty == TEXT {
                    WsMessage::Text(payload)
                } else {
                    WsMessage::Binary(payload)
                })
            } else {
                None
            }
        };
        waker.into_iter().for_each(Waker::wake);
        self.pump_recv();
    }

    /// The peer's close frame arrived: query its status and deliver it as
    /// the last message.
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
        let close = match rc {
            Some(0) if code == EMPTY_CLOSE_STATUS => Ok(None),
            Some(0) => {
                crate::ws::close_status(code, &reason[..(len as usize).min(reason.len())]).map(Some)
            }
            Some(code) => Err(ffi::map_error("WinHttpWebSocketQueryCloseStatus", code)),
            None => Err(closed()),
        };
        let waker = {
            let mut s = self.state();
            s.recv_busy = false;
            match close {
                Ok(close) => s.inbox.push(WsMessage::Close(close)),
                Err(e) => s.inbox.end(e),
            }
        };
        waker.into_iter().for_each(Waker::wake);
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
        self.failed(err, op == wh::WINHTTP_WEB_SOCKET_RECEIVE_OPERATION);
    }

    // —— teardown ——

    fn teardown_if_dropped(&self) {
        if self.dropped.load(Ordering::Acquire) {
            self.teardown();
        }
    }

    /// After drop: send a close frame if the connection is still healthy
    /// (never waiting for the peer), then close the handle.
    fn teardown(&self) {
        let polite = {
            let mut s = self.state();
            if s.sending.is_some() {
                return; // its completion calls back here
            }
            let polite = s.inbox.check().is_ok() && !s.shut;
            if polite {
                s.shut = true;
                s.sending = Some(Bytes::new());
            }
            polite
        };
        if polite {
            // A rejection closes the handle via `failed`.
            self.issue_send(None);
        } else if let Some(socket) = self.socket.get() {
            socket.close();
        }
    }
}

impl WsTransport for WinHttpWebSocket {
    fn send(&mut self, text: Bytes) -> Result<(), NetError> {
        if u32::try_from(text.len()).is_err() {
            return Err(NetError::Invalid(
                "websocket message of 4 GiB or more".into(),
            ));
        }
        {
            let mut s = self.shared.state();
            s.inbox.check()?;
            if s.sending.is_some() {
                s.queue.push_back(text);
                return Ok(());
            }
            s.sending = Some(text.clone());
        }
        self.shared.issue_send(Some(&text));
        Ok(())
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        let polled = self.shared.state().inbox.poll(cx);
        if polled.is_pending() {
            self.shared.pump_recv();
        }
        polled
    }
}

impl Drop for WinHttpWebSocket {
    fn drop(&mut self) {
        self.shared.dropped.store(true, Ordering::Release);
        self.shared.state().queue.clear();
        self.shared.teardown();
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
        rt::os_callback(|| drop(shared));
        return;
    }
    // SAFETY: the lend is live until this handle's HANDLE_CLOSING.
    let shared = unsafe { ffi::borrow::<WsShared>(context) };
    let handled = rt::os_callback(|| dispatch(&shared, h, status, info, len));
    if handled.is_none() {
        // A waker panicked: fail everything, contained again.
        rt::os_callback(|| {
            shared.fail_upgrade(NetError::io("WinHTTP callback panicked"));
            shared.failed(NetError::io("WinHTTP callback panicked"), true);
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
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => shared.failed(
            NetError::backend("WinHTTP", 0, "websocket read completed without a status"),
            true,
        ),
        wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => shared.sent(),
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
