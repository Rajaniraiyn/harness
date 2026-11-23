//! A WebSocket over `curl_ws_send` / `curl_ws_recv`.
//!
//! The upgrade is a connect-only transfer on the multi (`CURLOPT_CONNECT_ONLY` 2). When it
//! is done, curl hands us the connection: from then on its socket is waited on here, and
//! only the dispatcher calls `curl_ws_*` (the easy handle stays on the multi, which they
//! need). Other threads talk to it through a [`Link`]: sends queue a frame, the receive
//! side pops messages, and each tells the dispatcher with [`Cmd::Poke`].
//!
//! Receiving stops while [`HIGH_WATER`] bytes of messages are unread, so a slow consumer
//! stalls the peer through TCP instead of growing a queue.

use std::{
    collections::VecDeque,
    ffi::{c_int, c_uint, c_void},
    mem,
    num::NonZeroU16,
    os::fd::BorrowedFd,
    pin::Pin,
    ptr,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use atomic_waker::AtomicWaker;
use bytes::Bytes;
use futures_core::Stream;
use rt::{Interest, Wait};

use super::{
    Settings,
    multi::{Cmd, Engine, Event, lock},
    sym::{Socket, WsFrame, WsRecv, WsSend},
    transfer::{
        CURLINFO_RESPONSE_CODE, CURLOPT_CONNECT_ONLY, CURLOPT_HTTPHEADER, CURLOPT_PRIVATE,
        CURLOPT_URL, CURLOPT_WRITEFUNCTION, Easy, SList, sink_cb,
    },
};
use crate::{
    BoxFuture, Error, Kind, Request, Text,
    ws::{Close, Message, WebSocket},
};

const CURLWS_TEXT: c_uint = 1;
const CURLWS_BINARY: c_uint = 1 << 1;
const CURLWS_CONT: c_uint = 1 << 2;
const CURLWS_CLOSE: c_uint = 1 << 3;
const CURLWS_PING: c_uint = 1 << 4;
const CURLWS_PONG: c_uint = 1 << 6;
const CURLE_AGAIN: c_int = 81;
const CURLE_GOT_NOTHING: c_int = 52;

/// The largest message reassembled (the `ws` module's own cap): a larger one closes the
/// connection with 1009 instead of growing without bound.
const MAX_MESSAGE: usize = 16 << 20;
/// Unread message bytes at which receiving stops.
const HIGH_WATER: usize = 256 << 10;
/// Bytes one `curl_ws_recv` may return.
const RECV_BUF: usize = 16 * 1024;
const CLOSE_TOO_BIG: u16 = 1009;
const CLOSE_BAD_PAYLOAD: u16 = 1007;

/// The answer to an upgrade, from the dispatcher to the future that asked.
#[derive(Default)]
struct Reply {
    slot: Mutex<Option<Result<WebSocket, Error>>>,
    waker: AtomicWaker,
}

impl Reply {
    fn complete(&self, result: Result<WebSocket, Error>) {
        *lock(&self.slot) = Some(result);
        self.waker.wake();
    }
}

/// An upgrade in flight; resolves with the socket. Dropping it abandons the upgrade.
pub(super) struct Connect {
    engine: Arc<Engine>,
    id: usize,
    reply: Arc<Reply>,
    done: bool,
}

impl std::future::Future for Connect {
    type Output = Result<WebSocket, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Registered before the check: a reply after it wakes us.
        self.reply.waker.register(cx.waker());
        let taken = lock(&self.reply.slot).take();
        match taken {
            Some(result) => {
                self.done = true;
                Poll::Ready(result)
            }
            None => Poll::Pending,
        }
    }
}

impl Drop for Connect {
    fn drop(&mut self) {
        if !self.done {
            self.engine.submit(Cmd::Cancel(self.id));
        }
    }
}

/// Starts the upgrade of `request` on the engine.
///
/// # Errors
///
/// `Unsupported` when this libcurl has no WebSocket support (before 7.86, or built without
/// `ws`); otherwise what building the easy handle can fail with.
pub(super) fn open(
    engine: &Arc<Engine>,
    settings: &Settings,
    request: Request,
) -> Result<Connect, Error> {
    let api = engine.api;
    if api.ws().is_none() {
        return Err(Error::new(Kind::Unsupported, "websocket"));
    }
    let Request { url, headers, .. } = request;
    let easy = Easy::new(api)?;
    let headers = SList::new(api, &headers, &[])?;
    let id = engine.next_id();
    // The core's URLs are `http(s)://`; curl upgrades `ws://` and `wss://`.
    let url = format!("ws{}", &url.as_str()["http".len()..]);
    let url = std::ffi::CString::new(url).map_err(|_| Error::new(Kind::Invalid, "url"))?;
    easy.text(CURLOPT_URL, &url)?;
    easy.long(CURLOPT_CONNECT_ONLY, 2)?;
    // SAFETY: the id travels as an opaque pointer value that is never dereferenced.
    unsafe { easy.ptr(CURLOPT_PRIVATE, id as *const c_void) }?;
    // SAFETY: the list is owned by the connection and freed after the easy handle.
    unsafe { easy.ptr(CURLOPT_HTTPHEADER, headers.raw()) }?;
    // The body of a refused upgrade has nowhere to go.
    easy.callback(CURLOPT_WRITEFUNCTION, sink_cb)?;
    easy.common(settings)?;
    let reply = Arc::new(Reply::default());
    engine.submit(Cmd::Open(Box::new(Conn {
        stage: Stage::Connecting(Arc::clone(&reply)),
        easy,
        _headers: headers,
        id,
    })));
    Ok(Connect {
        engine: Arc::clone(engine),
        id,
        reply,
        done: false,
    })
}

/// A WebSocket's connection, on the multi (the dispatcher's).
pub(super) struct Conn {
    /// First field: the wait leaves the socket before the easy handle closes it.
    stage: Stage,
    easy: Easy,
    _headers: SList,
    id: usize,
}

enum Stage {
    /// The upgrade runs; the reply goes to the future that asked.
    Connecting(Arc<Reply>),
    Open(Open),
}

impl Conn {
    pub(super) fn easy(&self) -> &Easy {
        &self.easy
    }

    pub(super) fn id(&self) -> usize {
        self.id
    }

    /// The upgrade or the connection failed: the future that asked, or the receiver, learns.
    pub(super) fn fail(mut self, error: Error) {
        match &mut self.stage {
            Stage::Connecting(reply) => reply.complete(Err(error)),
            Stage::Open(open) => open.kill(error),
        }
    }

    /// The upgrade transfer is done with `result`: the socket opens, or the future fails.
    ///
    /// # Errors
    ///
    /// Why the upgrade failed (the caller then ends the connection with it).
    pub(super) fn opened(&mut self, engine: &Engine, result: c_int) -> Result<(), Error> {
        let Stage::Connecting(reply) = &self.stage else {
            return Ok(());
        };
        let reply = Arc::clone(reply);
        if result != 0 {
            return Err(super::error(result, false));
        }
        if self.easy.info_long(CURLINFO_RESPONSE_CODE) != Some(101) {
            return Err(Error::new(Kind::Protocol, "websocket upgrade"));
        }
        let fd = self
            .easy
            .socket()
            .ok_or(Error::new(Kind::Io, "websocket socket"))?;
        // The socket was curl's to wait on; it is this connection's now.
        engine.release(fd);
        let link = Arc::new(Link::default());
        let wire = Arc::new(Wire {
            engine: engine.strong()?,
            id: self.id,
            link: Arc::clone(&link),
        });
        let sender = Arc::clone(&wire);
        reply.complete(Ok(WebSocket::new(Incoming(wire), move |m| sender.send(m))));
        self.stage = Stage::Open(Open::new(fd, link));
        // Frames curl read along with the upgrade are waiting for us.
        self.service(engine);
        Ok(())
    }

    /// Sends what is queued and receives what there is room for, then waits for what is
    /// next (the socket's readiness, in the interest the state needs).
    pub(super) fn service(&mut self, engine: &Engine) {
        let (Stage::Open(open), Some((send, recv))) = (&mut self.stage, engine.api.ws()) else {
            return;
        };
        open.receive(&self.easy, recv);
        open.flush(&self.easy, send);
        open.wait(engine, self.id);
    }

    /// The consumer is gone: one last flush (the going-away close is queued), then the
    /// connection ends with the easy handle.
    pub(super) fn close(&mut self, engine: &Engine) {
        if let (Stage::Open(open), Some((send, _))) = (&mut self.stage, engine.api.ws()) {
            open.flush(&self.easy, send);
        }
    }
}

/// An open connection's dispatcher-side state.
struct Open {
    fd: Socket,
    link: Arc<Link>,
    /// The registration on the socket, in the interest it was made for.
    wait: Option<(Interest, Wait<BorrowedFd<'static>>)>,
    /// The last `curl_ws_recv` found nothing: wait for the socket to be readable.
    read_blocked: bool,
    /// The last `curl_ws_send` could not take everything: wait for it to be writable.
    write_blocked: bool,
    /// A close frame is on its way out (ours, or the echo of the peer's): only one goes.
    close_queued: bool,
    buf: Vec<u8>,
    /// The data message being reassembled, and the flags of its first frame.
    message: Vec<u8>,
    kind: c_uint,
    /// A control frame split over several reads.
    control: Vec<u8>,
}

impl Open {
    fn new(fd: Socket, link: Arc<Link>) -> Self {
        Self {
            fd,
            link,
            wait: None,
            read_blocked: true,
            write_blocked: false,
            close_queued: false,
            buf: Vec::new(),
            message: Vec::new(),
            kind: 0,
            control: Vec::new(),
        }
    }

    /// Hands curl the queued frames in order, until it cannot take more.
    fn flush(&mut self, easy: &Easy, send: WsSend) {
        self.write_blocked = false;
        loop {
            let Some(mut frame) = self.link.state().outbox.pop_front() else {
                return;
            };
            let rest = &frame.bytes[frame.sent..];
            let mut written = 0usize;
            // SAFETY: an open connect-only easy handle, used by the dispatcher alone; `rest`
            // is readable for its length.
            let rc = unsafe {
                send(
                    easy.raw(),
                    rest.as_ptr().cast(),
                    rest.len(),
                    &raw mut written,
                    0,
                    frame.flags,
                )
            };
            match rc {
                0 | CURLE_AGAIN => {
                    frame.sent += written.min(rest.len());
                    if frame.sent >= frame.bytes.len() && rc == 0 {
                        frame.complete(Ok(()));
                    } else {
                        // A partial send, or a full socket: the rest goes when it drains.
                        self.write_blocked = rc == CURLE_AGAIN || written == 0;
                        self.link.state().outbox.push_front(frame);
                        if self.write_blocked {
                            return;
                        }
                    }
                }
                code => {
                    let error = super::error(code, true);
                    frame.complete(Err(error));
                    return self.kill(error);
                }
            }
        }
    }

    /// Receives while the consumer has room: assembles frames into messages.
    fn receive(&mut self, easy: &Easy, recv: WsRecv) {
        self.read_blocked = false;
        while self.link.state().wants_more() {
            if self.buf.is_empty() {
                self.buf = vec![0; RECV_BUF];
            }
            let mut n = 0usize;
            let mut meta: *const WsFrame = ptr::null();
            // SAFETY: an open connect-only easy handle, used by the dispatcher alone; `buf`
            // is writable for its length, and curl sets `n` and `meta`.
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
                0 => {}
                CURLE_AGAIN => {
                    self.read_blocked = true;
                    return;
                }
                CURLE_GOT_NOTHING => {
                    return self.kill(Error::new(Kind::Protocol, "websocket connection closed"));
                }
                code => return self.kill(super::error(code, true)),
            }
            // SAFETY: on success curl sets `meta` to frame data valid until the next call.
            let Some(frame) = (unsafe { meta.as_ref() }) else {
                return self.kill(Error::new(Kind::Protocol, "websocket frame"));
            };
            let (flags, left) = (frame.flags as c_uint, frame.bytesleft);
            let chunk = &self.buf[..n.min(self.buf.len())];
            if flags & (CURLWS_CLOSE | CURLWS_PING | CURLWS_PONG) != 0 {
                self.control.extend_from_slice(chunk);
                if left == 0 {
                    // curl answers pings itself, as every other OS stack does: only the
                    // close is a message.
                    let payload = Bytes::from(mem::take(&mut self.control));
                    if flags & CURLWS_CLOSE != 0 {
                        self.peer_closed(&payload);
                    }
                }
                continue;
            }
            if self.message.is_empty() {
                self.kind = flags;
            }
            if self.message.len() + chunk.len() > MAX_MESSAGE {
                self.queue_close(CLOSE_TOO_BIG);
                return self.end(Err(Error::new(Kind::BodyLimit, "websocket message")));
            }
            self.message.extend_from_slice(chunk);
            if left > 0 || flags & CURLWS_CONT != 0 {
                continue; // more of this frame, or more fragments
            }
            let payload = Bytes::from(mem::take(&mut self.message));
            if self.kind & CURLWS_TEXT != 0 {
                match Text::try_from(payload) {
                    Ok(text) => self.link.push(Ok(Message::Text(text))),
                    Err(_) => {
                        self.queue_close(CLOSE_BAD_PAYLOAD);
                        return self.end(Err(Error::new(Kind::Protocol, "websocket text")));
                    }
                }
            } else {
                self.link.push(Ok(Message::Binary(payload)));
            }
        }
    }

    /// The peer's close: echoed (RFC 6455 §5.5.1) unless ours is already on its way, and
    /// the last thing the receiver sees.
    fn peer_closed(&mut self, payload: &[u8]) {
        match parse_close(payload) {
            Ok(close) => {
                self.queue_close(close.as_ref().map_or(1000, |c| c.code.get()));
                self.end(Ok(Message::Close(close)));
            }
            Err(error) => self.end(Err(error)),
        }
    }

    /// Queues a close frame with `code` behind the frames already queued, once.
    fn queue_close(&mut self, code: u16) {
        if !mem::replace(&mut self.close_queued, true) {
            self.link.state().outbox.push_back(Frame {
                bytes: Bytes::copy_from_slice(&code.to_be_bytes()),
                sent: 0,
                flags: CURLWS_CLOSE,
                done: None,
            });
        }
    }

    /// Nothing more arrives after `last` (which is delivered).
    fn end(&mut self, last: Result<Message, Error>) {
        self.link.push(last);
        self.link.state().over = true;
    }

    /// The connection failed: frames and the receiver learn `error`.
    fn kill(&mut self, error: Error) {
        let (frames, waker) = {
            let mut state = self.link.state();
            state.dead.get_or_insert(error);
            if !mem::replace(&mut state.over, true) {
                state.inbox.push_back(Err(error));
            }
            (mem::take(&mut state.outbox), state.waker.take())
        };
        for frame in frames {
            frame.complete(Err(error));
        }
        if let Some(waker) = waker {
            waker.wake();
        }
        self.read_blocked = false;
        self.write_blocked = false;
    }

    /// Waits for the socket as the state needs: readable when curl had nothing to read and
    /// the consumer has room, writable when a send was blocked.
    fn wait(&mut self, engine: &Engine, id: usize) {
        let want = {
            let mut state = self.link.state();
            state.stalled = !state.over && !state.rx_gone && state.unread >= HIGH_WATER;
            let read = self.read_blocked && state.wants_more();
            match (read, self.write_blocked && !state.outbox.is_empty()) {
                (true, true) => Some(Interest::ReadWrite),
                (true, false) => Some(Interest::Read),
                (false, true) => Some(Interest::Write),
                (false, false) => None,
            }
        };
        let Some(interest) = want else {
            self.wait = None;
            return;
        };
        let armed = match &self.wait {
            Some((have, wait)) if *have == interest => wait.arm(),
            _ => {
                self.wait = None; // epoll holds an fd once: the old registration goes first
                engine
                    .wait_on(self.fd, interest, Event::Ws(id))
                    .and_then(|wait| {
                        wait.arm()?;
                        self.wait = Some((interest, wait));
                        Ok(())
                    })
            }
        };
        if let Err(error) = armed {
            self.wait = None;
            let code = error
                .raw_os_error()
                .map_or(crate::Code::None, crate::Code::Os);
            self.kill(Error::new(Kind::Io, "websocket wait").with_code(code));
        }
    }
}

/// The payload of a close frame: nothing, or a status and a UTF-8 reason.
fn parse_close(payload: &[u8]) -> Result<Option<Close>, Error> {
    let bad = Error::new(Kind::Protocol, "websocket close");
    match payload {
        [] => Ok(None),
        [_] => Err(bad),
        [hi, lo, reason @ ..] => {
            let code = NonZeroU16::new(u16::from_be_bytes([*hi, *lo])).ok_or(bad)?;
            let reason = Text::try_from(Bytes::copy_from_slice(reason)).map_err(|_| bad)?;
            Ok(Some(Close { code, reason }))
        }
    }
}

/// What the dispatcher and the socket's users share.
#[derive(Default)]
struct Link {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Frames to send, in order; the front may be partly sent.
    outbox: VecDeque<Frame>,
    /// Received messages not yet taken. Ends with the close or the error.
    inbox: VecDeque<Result<Message, Error>>,
    /// Payload bytes in `inbox`.
    unread: usize,
    /// Nothing more arrives (a close or an error was queued).
    over: bool,
    /// Receiving paused for a full inbox: the next pop pokes the dispatcher.
    stalled: bool,
    /// The receiver is waiting for a message.
    waker: Option<Waker>,
    /// The receiving half is gone.
    rx_gone: bool,
    /// The connection failed: sends fail with this.
    dead: Option<Error>,
}

impl State {
    /// Should the dispatcher receive more now?
    fn wants_more(&self) -> bool {
        !self.over && !self.rx_gone && self.unread < HIGH_WATER
    }
}

impl Link {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Queues a received message (or the error ending the stream) and wakes the receiver.
    fn push(&self, item: Result<Message, Error>) {
        let waker = {
            let mut state = self.state();
            if let Ok(message) = &item {
                state.unread += payload_len(message);
            }
            state.inbox.push_back(item);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

fn payload_len(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) => bytes.len(),
        Message::Close(_) => 0,
    }
}

/// One frame to send; `done` learns when curl has taken all of it.
struct Frame {
    bytes: Bytes,
    sent: usize,
    flags: c_uint,
    done: Option<Arc<Done>>,
}

impl Frame {
    fn complete(self, result: Result<(), Error>) {
        if let Some(done) = self.done {
            *lock(&done.result) = Some(result);
            done.waker.wake();
        }
    }
}

/// The completion of one send.
#[derive(Default)]
struct Done {
    result: Mutex<Option<Result<(), Error>>>,
    waker: AtomicWaker,
}

struct Completion(Arc<Done>);

impl std::future::Future for Completion {
    type Output = Result<(), Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.waker.register(cx.waker());
        match lock(&self.0.result).take() {
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

/// The users' side of an open connection. When the last owner (the incoming stream and
/// the send function) drops it, the dispatcher closes the socket.
struct Wire {
    engine: Arc<Engine>,
    id: usize,
    link: Arc<Link>,
}

impl Wire {
    /// Starts sending `message`: it is queued now and goes out in order; the future reports
    /// when curl has taken it all.
    fn send(&self, message: Message) -> BoxFuture<'static, Result<(), Error>> {
        let (flags, bytes) = match message {
            Message::Text(text) => (CURLWS_TEXT, text.into_bytes()),
            Message::Binary(bytes) => (CURLWS_BINARY, bytes),
            Message::Close(close) => (CURLWS_CLOSE, close_payload(close)),
        };
        let done = Arc::new(Done::default());
        {
            let mut state = self.link.state();
            if let Some(error) = state.dead {
                return Box::pin(std::future::ready(Err(error)));
            }
            state.outbox.push_back(Frame {
                bytes,
                sent: 0,
                flags,
                done: Some(Arc::clone(&done)),
            });
        }
        self.engine.submit(Cmd::Poke(self.id));
        Box::pin(Completion(done))
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.engine.submit(Cmd::Cancel(self.id));
    }
}

fn close_payload(close: Option<Close>) -> Bytes {
    let Some(Close { code, reason }) = close else {
        return Bytes::new();
    };
    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.get().to_be_bytes());
    payload.extend_from_slice(reason.as_str().as_bytes());
    Bytes::from(payload)
}

/// The receiving half: the connection's messages.
struct Incoming(Arc<Wire>);

impl Stream for Incoming {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let wire = &self.0;
        let mut state = wire.link.state();
        if let Some(item) = state.inbox.pop_front() {
            if let Ok(message) = &item {
                state.unread -= payload_len(message);
            }
            let poke = state.stalled && state.unread < HIGH_WATER;
            drop(state);
            if poke {
                wire.engine.submit(Cmd::Poke(wire.id));
            }
            return Poll::Ready(Some(item));
        }
        if state.over {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.0.link.state().rx_gone = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_payloads_round_trip() {
        let close = Close {
            code: NonZeroU16::new(1000).expect("nonzero"),
            reason: Text::from_static("bye"),
        };
        let payload = close_payload(Some(close.clone()));
        assert_eq!(&payload[..], b"\x03\xe8bye");
        assert_eq!(parse_close(&payload), Ok(Some(close)));
        assert_eq!(parse_close(b""), Ok(None));
        assert!(close_payload(None).is_empty());
    }

    #[test]
    fn a_malformed_close_is_a_protocol_error() {
        for payload in [&b"\x03"[..], b"\x00\x00", b"\x03\xe8\xff"] {
            let error = parse_close(payload).expect_err("malformed");
            assert_eq!(error.kind, Kind::Protocol);
        }
    }

    #[test]
    fn the_inbox_stalls_the_dispatcher_when_full() {
        let link = Link::default();
        assert!(link.state().wants_more());
        link.push(Ok(Message::Binary(Bytes::from(vec![0; HIGH_WATER]))));
        assert!(!link.state().wants_more(), "a full inbox stops receiving");
        link.state().over = true;
        link.state().unread = 0;
        assert!(!link.state().wants_more(), "so does the end");
    }
}
