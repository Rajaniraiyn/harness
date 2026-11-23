//! Native websocket send and receive lanes.

use std::{
    collections::VecDeque,
    ffi::c_void,
    num::NonZeroU16,
    pin::Pin,
    ptr,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use atomic_waker::AtomicWaker;
use futures_core::Stream;
use windows_sys::Win32::Networking::WinHttp as wh;

use super::{
    Session,
    ffi::{self, Gate, Handle, lock},
    transfer::Reply,
};
use crate::{
    BoxFuture, Bytes, Error, Kind, Text,
    ws::{self, Close, Message},
};

const BLOCK: usize = 16 * 1024;
const MAX_MESSAGE: usize = 16 << 20;
const PROTOCOL: Error = Error::new(Kind::Protocol, "WinHTTP websocket frame");
const FLAGS: u32 = wh::WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
    | wh::WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE;

pub(super) fn open(
    handle: Handle,
    connect: Arc<Handle>,
    session: Arc<Session>,
) -> Result<ws::WebSocket, Error> {
    let socket = Arc::new(Socket {
        gate: Gate::new(handle),
        _connect: connect,
        _session: session,
        state: Mutex::default(),
        wake: AtomicWaker::new(),
    });
    socket
        .gate
        .call(|h| ffi::attach(h, &socket, Some(callback), FLAGS))?;
    let owner = Arc::new(Owner(socket));
    let sender = Arc::clone(&owner);
    Ok(ws::WebSocket::new(Incoming(owner), move |message| {
        sender.0.send(message)
    }))
}

/// Distinguishes application owners from the context loan to WinHTTP.
struct Owner(Arc<Socket>);

impl Drop for Owner {
    fn drop(&mut self) {
        // Dropping never un-sends: what is in flight or queued (a message, the drop-time close
        // behind it) goes out first, and the last completion closes the handle.
        let idle = {
            let mut state = lock(&self.0.state);
            state.dropped = true;
            state.sending.is_none() && state.queue.is_empty()
        };
        if idle {
            self.0.gate.close();
        }
    }
}

struct Incoming(Arc<Owner>);

impl Stream for Incoming {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let socket = &self.0.0;
        socket.wake.register(cx.waker());
        loop {
            let mut state = lock(&socket.state);
            match std::mem::replace(&mut state.receive, Receive::Idle) {
                Receive::Ready(item) => {
                    if !matches!(item, Ok(Message::Binary(_) | Message::Text(_))) {
                        state.receive = Receive::Done;
                    }
                    return Poll::Ready(Some(item));
                }
                Receive::Done => {
                    state.receive = Receive::Done;
                    return Poll::Ready(None);
                }
                Receive::Busy(block) => {
                    state.receive = Receive::Busy(block);
                    return Poll::Pending;
                }
                Receive::Idle => {
                    let mut block = std::mem::take(&mut state.spare);
                    if block.is_empty() {
                        block = vec![0u8; BLOCK];
                    }
                    let buffer = block.as_mut_ptr();
                    state.receive = Receive::Busy(block);
                    drop(state);
                    socket.receive(buffer);
                }
            }
        }
    }
}

struct Socket {
    gate: Gate,
    _connect: Arc<Handle>,
    _session: Arc<Session>,
    state: Mutex<State>,
    wake: AtomicWaker,
}

#[derive(Default)]
struct State {
    receive: Receive,
    /// The receive block between messages: small messages are copied out of it.
    spare: Vec<u8>,
    partial: Vec<u8>,
    sending: Option<Send>,
    queue: VecDeque<Send>,
    failure: Option<Error>,
    closing: bool,
    dropped: bool,
}

#[derive(Default)]
enum Receive {
    #[default]
    Idle,
    Busy(Vec<u8>),
    Ready(Result<Message, Error>),
    Done,
}

#[derive(Clone, Copy)]
enum SendKind {
    Data(wh::WINHTTP_WEB_SOCKET_BUFFER_TYPE),
    Close(u16),
}

struct Send {
    kind: SendKind,
    bytes: Bytes,
    reply: Arc<Reply<Result<(), Error>>>,
}

impl Socket {
    fn send(&self, message: Message) -> BoxFuture<'static, Result<(), Error>> {
        let (kind, bytes) = match message {
            Message::Text(text) => (
                SendKind::Data(wh::WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE),
                text.into_bytes(),
            ),
            Message::Binary(bytes) => (
                SendKind::Data(wh::WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE),
                bytes,
            ),
            Message::Close(Some(close)) => {
                (SendKind::Close(close.code.get()), close.reason.into_bytes())
            }
            Message::Close(None) => (SendKind::Close(1005), Bytes::new()),
        };
        let reply = Arc::new(Reply::default());
        let result = Arc::clone(&reply);
        if let Err(error) = self.queue(Send { kind, bytes, reply }) {
            result.finish(Err(error));
        }
        Box::pin(async move { result.wait().await })
    }

    fn queue(&self, send: Send) -> Result<(), Error> {
        if u32::try_from(send.bytes.len()).is_err()
            || matches!(send.kind, SendKind::Close(_)) && send.bytes.len() > 123
        {
            return Err(Error::new(Kind::Invalid, "WinHTTP websocket send size"));
        }
        {
            let mut state = lock(&self.state);
            if let Some(error) = state.failure {
                return Err(error);
            }
            if state.closing || state.dropped {
                return Err(ffi::CLOSED);
            }
            state.closing = matches!(send.kind, SendKind::Close(_));
            state.queue.push_back(send);
        }
        self.pump();
        Ok(())
    }

    fn pump(&self) {
        let (kind, payload) = {
            let mut state = lock(&self.state);
            if state.sending.is_some() || state.failure.is_some() {
                return;
            }
            let Some(send) = state.queue.pop_front() else {
                return;
            };
            let fields = (send.kind, send.bytes.clone());
            state.sending = Some(send);
            fields
        };
        let n = u32::try_from(payload.len()).unwrap_or_default();
        let data = if n == 0 {
            ptr::null()
        } else {
            payload.as_ptr().cast()
        };
        if let Err(error) = self.gate.call(|h| {
            let code = match kind {
                SendKind::Data(kind) => {
                    // SAFETY: the sending slot keeps the buffer alive until completion.
                    unsafe { wh::WinHttpWebSocketSend(h, kind, data, n) }
                }
                SendKind::Close(code) => {
                    // SAFETY: the sending slot keeps the reason alive until shutdown completion.
                    unsafe { wh::WinHttpWebSocketShutdown(h, code, data, n) }
                }
            };
            pending(code, "WinHTTP websocket send")
        }) {
            self.sent(Err(error));
        }
    }

    fn sent(&self, result: Result<(), Error>) {
        let (sent, drained, queued) = {
            let mut state = lock(&self.state);
            let sent = state.sending.take();
            let mut queued = VecDeque::new();
            if let Err(error) = result {
                state.failure = Some(error);
                queued = std::mem::take(&mut state.queue);
            }
            (sent, state.dropped && state.queue.is_empty(), queued)
        };
        // After the owner dropped, the last send closes the handle.
        if drained {
            self.gate.close();
        }
        if let Some(sent) = sent {
            sent.reply.finish(result);
        }
        for send in queued {
            send.reply.finish(result);
        }
        if result.is_err() {
            self.wake.wake();
        } else if !drained {
            self.pump();
        }
    }

    fn receive_error(&self, error: Error) {
        let mut state = lock(&self.state);
        if matches!(state.receive, Receive::Busy(_) | Receive::Idle) {
            state.receive = Receive::Ready(Err(error));
        }
        drop(state);
        self.wake.wake();
    }

    /// Starts one receive into `buffer`, the busy block in the state.
    fn receive(&self, buffer: *mut u8) {
        if let Err(error) = self.gate.call(|h| {
            // SAFETY: the busy receive buffer remains allocated through completion or close.
            let code = unsafe {
                wh::WinHttpWebSocketReceive(
                    h,
                    buffer.cast(),
                    BLOCK as u32,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            pending(code, "WinHttpWebSocketReceive")
        }) {
            self.receive_error(error);
        }
    }

    fn received(&self, status: wh::WINHTTP_WEB_SOCKET_STATUS) {
        let peer_close = status.eBufferType == wh::WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE;
        let close = peer_close.then(|| self.close_status());
        let mut state = lock(&self.state);
        let Receive::Busy(mut block) = std::mem::take(&mut state.receive) else {
            return;
        };
        let item = if let Some(close) = close {
            Some(close.map(Message::Close))
        } else {
            let size = status.dwBytesTransferred as usize;
            match block.get(..size) {
                Some(bytes) => Self::assemble(&mut state, bytes, status.eBufferType),
                None => Some(Err(PROTOCOL)),
            }
        };
        let Some(item) = item else {
            // A fragment: the next one lands in the same block, and the consumer, who has
            // nothing to read yet, is not woken for it.
            let buffer = block.as_mut_ptr();
            state.receive = Receive::Busy(block);
            drop(state);
            self.receive(buffer);
            return;
        };
        let overflow = matches!(
            item,
            Err(Error {
                kind: Kind::BodyLimit,
                ..
            })
        );
        state.receive = Receive::Ready(item);
        state.spare = block;
        drop(state);
        if overflow || peer_close {
            let code = if overflow { 1009 } else { 1000 };
            let _ = self.queue(Send {
                kind: SendKind::Close(code),
                bytes: Bytes::new(),
                reply: Arc::new(Reply::default()),
            });
        }
        self.wake.wake();
    }

    /// Adds one received frame to the message in progress: the whole message when `kind` ends
    /// it, `None` while fragments are still to come.
    fn assemble(
        state: &mut State,
        bytes: &[u8],
        kind: wh::WINHTTP_WEB_SOCKET_BUFFER_TYPE,
    ) -> Option<Result<Message, Error>> {
        use wh::{
            WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE as BINARY_FRAGMENT,
            WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE as BINARY,
            WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE as TEXT_FRAGMENT,
            WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE as TEXT,
        };
        if !matches!(kind, BINARY_FRAGMENT | TEXT_FRAGMENT | BINARY | TEXT) {
            return Some(Err(PROTOCOL));
        }
        if state.partial.len() + bytes.len() > MAX_MESSAGE {
            state.partial = Vec::new();
            return Some(Err(Error::new(
                Kind::BodyLimit,
                "WinHTTP websocket message over 16 MiB",
            )));
        }
        state.partial.extend_from_slice(bytes);
        if matches!(kind, BINARY_FRAGMENT | TEXT_FRAGMENT) {
            return None;
        }
        // A message owns exactly its bytes, not the block it was read into.
        let bytes = Bytes::from(std::mem::take(&mut state.partial));
        Some(if kind == TEXT {
            Text::try_from(bytes)
                .map(Message::Text)
                .map_err(|_| PROTOCOL)
        } else {
            Ok(Message::Binary(bytes))
        })
    }

    fn close_status(&self) -> Result<Option<Close>, Error> {
        self.gate.call(|h| {
            let mut reason = [0u8; 123];
            let mut size = 0;
            let mut code = 0;
            // SAFETY: all output buffers remain writable through this synchronous call.
            let result = unsafe {
                wh::WinHttpWebSocketQueryCloseStatus(
                    h,
                    &raw mut code,
                    reason.as_mut_ptr().cast(),
                    123,
                    &raw mut size,
                )
            };
            pending(result, "WinHttpWebSocketQueryCloseStatus")?;
            if code == 1005 {
                return Ok(None);
            }
            let code = NonZeroU16::new(code).ok_or(PROTOCOL)?;
            let reason = reason.get(..size as usize).ok_or(PROTOCOL)?;
            let reason = Text::try_from(Bytes::copy_from_slice(reason)).map_err(|_| PROTOCOL)?;
            Ok(Some(Close { code, reason }))
        })
    }
}

fn pending(code: u32, api: &'static str) -> Result<(), Error> {
    if matches!(code, 0 | 997) {
        Ok(())
    } else {
        Err(ffi::error(code, api))
    }
}

unsafe extern "system" fn callback(
    _: ffi::Raw,
    context: usize,
    status: u32,
    info: *mut c_void,
    size: u32,
) {
    if context == 0 {
        return;
    }
    if status == wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: the final notification reclaims this handle's count.
        drop(unsafe { ffi::reclaim::<Socket>(context) });
        return;
    }
    // SAFETY: the context remains live until HANDLE_CLOSING.
    let socket = unsafe { ffi::borrow::<Socket>(context) };
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match status {
        wh::WINHTTP_CALLBACK_STATUS_READ_COMPLETE => {
            if info.is_null() || (size as usize) < size_of::<wh::WINHTTP_WEB_SOCKET_STATUS>() {
                socket.receive_error(PROTOCOL);
            } else {
                // SAFETY: READ_COMPLETE supplies a websocket status.
                socket.received(unsafe {
                    info.cast::<wh::WINHTTP_WEB_SOCKET_STATUS>()
                        .read_unaligned()
                });
            }
        }
        wh::WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
        | wh::WINHTTP_CALLBACK_STATUS_SHUTDOWN_COMPLETE => socket.sent(Ok(())),
        wh::WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
            if !info.is_null()
                && size as usize >= size_of::<wh::WINHTTP_WEB_SOCKET_ASYNC_RESULT>() =>
        {
            // SAFETY: REQUEST_ERROR supplies a websocket async result.
            let data = unsafe {
                info.cast::<wh::WINHTTP_WEB_SOCKET_ASYNC_RESULT>()
                    .read_unaligned()
            };
            let error = ffi::error(data.AsyncResult.dwError, "WinHTTP websocket");
            if data.Operation == wh::WINHTTP_WEB_SOCKET_RECEIVE_OPERATION {
                socket.receive_error(error);
            } else {
                socket.sent(Err(error));
            }
        }
        _ => {}
    }))
    .is_err()
    {
        socket.gate.close();
    }
}
