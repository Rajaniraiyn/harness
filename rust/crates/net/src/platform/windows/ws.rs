//! Async `WinHTTP` WebSocket on the client's shared session: zero threads.
//!
//! The upgrade is a [`Transfer`] like any other request (its deadlines,
//! redirects and errors are too); once it is answered with 101,
//! `WinHttpWebSocketCompleteUpgrade` makes the socket of it, and the request
//! is closed. The socket then runs one outstanding send (or shutdown) and one
//! outstanding receive at a time, completed through `WRITE_COMPLETE` /
//! `READ_COMPLETE`. `WinHTTP` answers pings and sends keepalive pings itself
//! (every 30 s). Messages are capped at `ClientOptions::max_ws_message`
//! before the buffer grows.
//!
//! Dropping the socket sends a close frame, waits for nothing, and closes
//! the handle.
//!
//! Ownership: one [`WsShared`], lent to `WinHTTP` until the socket's
//! `HANDLE_CLOSING`. Buffers it may still be using live in there.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use bytes::{Bytes, BytesMut};
use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::Session;
use super::ffi::{self, Gate, Pump};
use super::transfer::{self, Transfer};
use crate::error::NetError;
use crate::exchange::BodyStream;
use crate::http::{Method, StatusCode};
use crate::transport::{Prepared, WsTransport};
use crate::ws::{Inbox, MAX_CLOSE_REASON, WsMessage, closed};

/// Notifications of a socket.
const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
    | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE;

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

#[derive(Default)]
struct WsState {
    /// The payload `WinHTTP` reads until WRITE / SHUTDOWN completes (that of
    /// our close frame is empty).
    sending: Option<Bytes>,
    /// What goes after it.
    queue: VecDeque<Bytes>,
    /// [`WinHttpWebSocket`] dropped: closed once the send slot is free,
    dropped: bool,
    /// after our close frame went out, or could not.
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
    socket: Gate,
    /// `ClientOptions::max_ws_message`.
    max_message: usize,
    /// What the socket came from: its session and connect handle go last.
    _upgrade: Arc<Transfer>,
    pumps: Pump,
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
    req.method = Method::GET;
    // The upgrade is a plain HTTP/1.1 exchange: no QUIC, no body decoding.
    (req.h3, req.decompress) = (false, false);
    let max_message = usize::try_from(req.max_ws_message).unwrap_or(usize::MAX);
    // Dropping `answer`, here or with this future, closes the request.
    let (tx, mut answer) = BodyStream::channel(&Method::GET);
    let upgrade = transfer::open(session, req, tx, 1, 0)?;
    let status = answer.head().await?.status;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return Err(NetError::Protocol(format!(
            "websocket upgrade expected 101, got {status}"
        )));
    }
    let shared = Arc::new(WsShared {
        socket: Gate::new(upgrade.upgrade()?),
        max_message,
        _upgrade: upgrade,
        pumps: Pump::default(),
        state: Mutex::default(),
    });
    ffi::attach(&shared.socket, &shared, FLAGS)?;
    Ok(WinHttpWebSocket { shared })
}

impl WsShared {
    fn state(&self) -> MutexGuard<'_, WsState> {
        crate::util::lock(&self.state)
    }

    // —— send ——

    /// Send the message in `state.sending`; without one, our close frame.
    fn issue_send(&self, text: Option<&Bytes>) {
        let rc = self.socket.call(|h| match text {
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
            None => self.teardown(),
        }
    }

    // —— receive ——

    /// Keep one receive in flight while someone waits.
    fn pump_recv(&self) {
        self.pumps.run(|| self.issue_recv());
    }

    fn issue_recv(&self) {
        let dst = {
            let mut s = self.state();
            if s.recv_busy || !s.inbox.wants() || s.dropped {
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
        let rc = self.socket.call(|h| {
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
        self.teardown();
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
        let rc = self.socket.call(|h| {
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
        self.teardown();
    }

    fn on_error(&self, result: Option<wh::WINHTTP_WEB_SOCKET_ASYNC_RESULT>) {
        use wh::WINHTTP_WEB_SOCKET_RECEIVE_OPERATION as RECEIVE;
        // (Unnamed, it frees no buffer: a send may still be reading its own.)
        let (op, err) = result.map_or_else(
            || {
                let err = NetError::backend("WinHTTP", 0, "websocket error");
                (RECEIVE, err)
            },
            |r| {
                let api = match r.Operation {
                    wh::WINHTTP_WEB_SOCKET_SEND_OPERATION => "WinHttpWebSocketSend",
                    RECEIVE => "WinHttpWebSocketReceive",
                    wh::WINHTTP_WEB_SOCKET_CLOSE_OPERATION => "WinHttpWebSocketClose",
                    _ => "WinHttpWebSocketShutdown",
                };
                (r.Operation, ffi::map_error(api, r.AsyncResult.dwError))
            },
        );
        self.failed(err, op == RECEIVE);
    }

    /// After drop: once nothing is being sent, send a close frame if the
    /// connection is still healthy (never waiting for the peer), then close
    /// the handle.
    fn teardown(&self) {
        let polite = {
            let mut s = self.state();
            if !s.dropped || s.sending.is_some() {
                return; // the drop, or its completion, calls back here
            }
            let polite = !s.shut && s.inbox.check().is_ok();
            if polite {
                s.shut = true;
                s.sending = Some(Bytes::new());
            }
            polite
        };
        if polite {
            // A rejection closes the handle via `failed`.
            self.issue_send(None);
        } else {
            self.socket.close();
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
        {
            let mut s = self.shared.state();
            s.dropped = true;
            s.queue.clear();
        }
        self.shared.teardown();
    }
}

impl ffi::Notified for WsShared {
    fn notify(self: &Arc<Self>, status: u32, info: *const c_void, _: u32) {
        match status {
            wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
                // SAFETY: websocket READ_COMPLETE passes a WINHTTP_WEB_SOCKET_STATUS.
                if let Some(status) = unsafe { ffi::payload(info) } {
                    self.on_read(status);
                } else {
                    // Without its status the receive lane would stay busy for good.
                    let why = "websocket read completed without a status";
                    self.failed(NetError::backend("WinHTTP", 0, why), true);
                }
            }
            wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
            | wh::WINHTTP_CALLBACK_STATUS_CLOSE_COMPLETE
            | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => self.sent(),
            wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
                // SAFETY: websocket handles pass a WINHTTP_WEB_SOCKET_ASYNC_RESULT.
                self.on_error(unsafe { ffi::payload(info) });
            }
            _ => {}
        }
    }

    fn fail(&self, err: NetError) {
        self.failed(err, true);
        self.socket.close();
    }
}
