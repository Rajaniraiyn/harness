//! HTTP upgrade and the duplex WebSocket lanes.

use std::{
    collections::VecDeque,
    pin::Pin,
    str,
    sync::{
        Arc, Mutex, TryLockError, Weak,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll, Wake, Waker, ready},
};

use atomic_waker::AtomicWaker;
use futures_core::Stream;

use super::{Signal, State, conn::Wire, h1, lock, route, ws as codec};
use crate::{
    BoxFuture, Bytes, Error, Headers, Kind, Method, Request,
    ws::{Message, WebSocket},
};

pub(super) async fn upgrade(state: &State, mut req: Request) -> Result<WebSocket, Error> {
    let key = codec::request_key();
    let text = str::from_utf8(&key).map_err(|_| Error::new(Kind::Protocol, "WebSocket key"))?;
    let proxy_header = super::proxy_header(state, &req.headers).map(str::to_owned);
    req.headers.remove("proxy-authorization");
    req.headers.remove("sec-websocket-extensions");
    req.headers.insert("Connection", "Upgrade")?;
    req.headers.insert("Upgrade", "websocket")?;
    req.headers.insert("Sec-WebSocket-Version", "13")?;
    req.headers.insert("Sec-WebSocket-Key", text)?;
    if req.headers.get("user-agent").is_none() {
        req.headers.insert("user-agent", &state.config.user_agent)?;
    }
    let hops = route::select(state, &req.url).await?;
    let mut wire = route::open(
        state,
        &req.url,
        &hops,
        route::Mode::WebSocket,
        proxy_header.as_deref(),
    )
    .await?
    .wire;
    let mut output = Vec::new();
    h1::encode_head(
        Method::Get,
        &req.url,
        false,
        &req.headers,
        Some(0),
        &mut output,
    );
    wire.queue(output.into())?;
    wire.flush().await?;
    let head = wire.head().await?;
    let accept = codec::accept_key(&key);
    let selected = head.headers.get("sec-websocket-protocol");
    if head.status.get() != 101
        || !token(&head.headers, "Connection", "upgrade")
        || !token(&head.headers, "Upgrade", "websocket")
        || head
            .headers
            .get("sec-websocket-accept")
            .is_none_or(|value| value.as_bytes() != accept)
        || head.headers.get_all("sec-websocket-accept").count() != 1
        || head.headers.get("sec-websocket-extensions").is_some()
        || head.headers.get_all("sec-websocket-protocol").count() > 1
        || selected.is_some_and(|protocol| {
            !req.headers
                .get_all("sec-websocket-protocol")
                .flat_map(|s| s.split(','))
                .any(|offered| offered.trim() == protocol)
        })
    {
        return Err(Error::new(Kind::Protocol, "WebSocket upgrade"));
    }
    let lane = Arc::new_cyclic(|lane| Lane {
        readable: Ready::waker(lane, READ),
        writable: Ready::waker(lane, WRITE),
        read_waker: AtomicWaker::new(),
        events: AtomicU8::new(0),
        state: Mutex::new(Outbox {
            wire,
            queue: VecDeque::new(),
            writing: WriteState::Idle,
            closed: false,
            error: None,
        }),
    });
    let incoming = Incoming {
        lane: Arc::clone(&lane),
        reader: codec::Reader::new(),
        close: None,
    };
    Ok(WebSocket::new(incoming, move |msg| lane.send(msg)))
}

fn token(headers: &Headers, name: &str, value: &str) -> bool {
    headers
        .get_all(name)
        .flat_map(|header| header.split(','))
        .any(|part| part.trim().eq_ignore_ascii_case(value))
}

type Ack = Arc<Signal<Result<(), Error>>>;

struct Outbox {
    wire: Wire,
    queue: VecDeque<Outgoing>,
    writing: WriteState,
    closed: bool,
    error: Option<Error>,
}

struct Outgoing {
    data: Bytes,
    ack: Ack,
    action: Action,
}

#[derive(Copy, Clone)]
enum Action {
    Data,
    Close,
    CloseAndAlert,
}

#[derive(Copy, Clone)]
enum WriteState {
    Idle,
    Frame,
    Alert,
}

const READ: u8 = 1;
const WRITE: u8 = 2;

struct Lane {
    state: Mutex<Outbox>,
    read_waker: AtomicWaker,
    events: AtomicU8,
    readable: Waker,
    writable: Waker,
}

struct Ready {
    lane: Weak<Lane>,
    event: u8,
}

impl Ready {
    fn waker(lane: &Weak<Lane>, event: u8) -> Waker {
        Waker::from(Arc::new(Self {
            lane: Weak::clone(lane),
            event,
        }))
    }
}

impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(lane) = self.lane.upgrade() {
            lane.notify(self.event);
        }
    }
}

impl Lane {
    fn send(self: &Arc<Self>, msg: Message) -> BoxFuture<'static, Result<(), Error>> {
        let action = if matches!(msg, Message::Close(_)) {
            Action::Close
        } else {
            Action::Data
        };
        self.send_frame(codec::encode_message(msg), action)
    }

    fn send_frame(
        self: &Arc<Self>,
        data: Result<Bytes, Error>,
        action: Action,
    ) -> BoxFuture<'static, Result<(), Error>> {
        let data = match data {
            Ok(data) => data,
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let ack = Arc::new(Signal::default());
        let queued = {
            let mut state = lock(&self.state);
            if let Some(error) = state.error {
                Err(error)
            } else if state.closed {
                Err(Error::new(Kind::Cancelled, "WebSocket is closing"))
            } else {
                state.closed = !matches!(action, Action::Data);
                state.queue.push_back(Outgoing {
                    data,
                    ack: Arc::clone(&ack),
                    action,
                });
                Ok(())
            }
        };
        self.notify(WRITE);
        match queued {
            Ok(()) => Box::pin(async move { ack.wait().await }),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }

    fn notify(self: &Arc<Self>, event: u8) {
        self.events.fetch_or(event, Ordering::Release);
        self.drive();
    }

    fn drive(self: &Arc<Self>) {
        while self.events.load(Ordering::Acquire) != 0 {
            // Registration can race a completion and invoke this waker inline.
            // The holder releases the wire and checks the events again.
            let mut state = match self.state.try_lock() {
                Ok(state) => state,
                Err(TryLockError::WouldBlock) => return,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
            };
            let events = self.events.swap(0, Ordering::AcqRel);
            let mut notifications = Vec::new();
            if events & WRITE != 0 {
                state.flush(&mut Context::from_waker(&self.writable), &mut notifications);
            }
            let read = events & READ != 0 || state.error.is_some();
            drop(state);
            for (ack, result) in notifications {
                ack.finish(result);
            }
            if read {
                self.read_waker.wake();
            }
        }
    }

    fn poll_frame(
        self: &Arc<Self>,
        reader: &mut codec::Reader,
    ) -> Poll<Result<codec::Frame, Error>> {
        let cx = &mut Context::from_waker(&self.readable);
        let polled = lock(&self.state).poll_frame(reader, cx);
        self.drive();
        polled
    }
}

impl Outbox {
    fn flush(&mut self, cx: &mut Context<'_>, notifications: &mut Vec<(Ack, Result<(), Error>)>) {
        while let Some(next) = self.queue.front() {
            let action = next.action;
            if matches!(self.writing, WriteState::Idle) {
                if let Err(error) = self.wire.queue(next.data.clone()) {
                    self.error = Some(error);
                    break;
                }
                self.writing = WriteState::Frame;
            }
            match self.wire.poll_flush(cx) {
                Poll::Ready(Ok(())) => {
                    if matches!(action, Action::CloseAndAlert)
                        && matches!(self.writing, WriteState::Frame)
                    {
                        self.wire.close_notify();
                        self.writing = WriteState::Alert;
                        continue;
                    }
                    self.writing = WriteState::Idle;
                    if let Some(next) = self.queue.pop_front() {
                        notifications.push((next.ack, Ok(())));
                    }
                }
                Poll::Ready(Err(error)) => {
                    self.error = Some(error);
                    break;
                }
                Poll::Pending => break,
            }
        }
        if let Some(error) = self.error {
            notifications.extend(self.queue.drain(..).map(|next| (next.ack, Err(error))));
        }
    }

    fn poll_frame(
        &mut self,
        reader: &mut codec::Reader,
        cx: &mut Context<'_>,
    ) -> Poll<Result<codec::Frame, Error>> {
        if let Some(error) = self.error {
            return Poll::Ready(Err(error));
        }
        loop {
            if let Some(frame) = reader.read(&mut self.wire.input)? {
                return Poll::Ready(Ok(frame));
            }
            if !ready!(self.wire.poll_read(cx))? {
                return Poll::Ready(Err(Error::new(Kind::Protocol, "EOF in WebSocket")));
            }
        }
    }
}

struct Incoming {
    lane: Arc<Lane>,
    reader: codec::Reader,
    close: Option<CloseReply>,
}

struct CloseReply {
    message: Option<crate::ws::Close>,
    sent: BoxFuture<'static, Result<(), Error>>,
}

impl Stream for Incoming {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.lane.read_waker.register(cx.waker());
        loop {
            if let Some(close) = &mut this.close {
                let _ = ready!(close.sent.as_mut().poll(cx));
                return Poll::Ready(
                    this.close
                        .take()
                        .map(|close| Ok(Message::Close(close.message))),
                );
            }
            match ready!(this.lane.poll_frame(&mut this.reader)) {
                Ok(codec::Frame::Message(Message::Close(close))) => {
                    let sent = this.lane.send_frame(
                        codec::encode_message(Message::Close(close.clone())),
                        Action::CloseAndAlert,
                    );
                    this.close = Some(CloseReply {
                        message: close,
                        sent,
                    });
                }
                Ok(codec::Frame::Message(message)) => return Poll::Ready(Some(Ok(message))),
                Ok(codec::Frame::Ping(payload)) => {
                    drop(
                        this.lane
                            .send_frame(codec::encode_pong(payload), Action::Data),
                    );
                }
                Ok(codec::Frame::Pong) => {}
                Err(error) => {
                    if error.kind == Kind::BodyLimit {
                        let code = std::num::NonZeroU16::new(1009).expect("nonzero close code");
                        let close = crate::ws::Close {
                            code,
                            reason: crate::Text::default(),
                        };
                        drop(this.lane.send(Message::Close(Some(close))));
                    }
                    return Poll::Ready(Some(Err(error)));
                }
            }
        }
    }
}
