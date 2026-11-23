//! WebSocket: one message model over each OS's native lanes.
//!
//! A [`WebSocket`] is made by [`Transport::websocket`](crate::Transport::websocket) (or
//! [`Client::websocket`](crate::Client::websocket)); it is a [`Stream`](futures_core::Stream) of [`Message`]s and
//! sends with [`WebSocket::send`], or [`split`](WebSocket::split) into a [`Sender`] and a
//! [`Receiver`] that move to different tasks.
//!
//! Every future and stream here is `Send`. Pings and pongs are the OS's business and never
//! surface as messages.
//!
//! # Drop
//!
//! Dropping a [`WebSocket`] or a [`Sender`] sends a 1001 (going away) close if the send lane
//! is free, then closes the OS socket; dropping a [`Receiver`] alone cancels only receiving.
//! A received message larger than 16 MiB closes the connection with 1009 and ends the stream
//! with [`Kind::BodyLimit`](crate::Kind::BodyLimit).

use std::{
    fmt, future,
    num::NonZeroU16,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, ready},
};

use crate::{BoxFuture, BoxStream, Bytes, Error, Kind, Text};

/// The largest message a [`Receiver`] accepts, in payload bytes.
const MAX_MESSAGE: usize = 16 << 20;
/// RFC 6455 1001: going away. Sent when a socket is dropped.
const GOING_AWAY: NonZeroU16 = NonZeroU16::new(1001).expect("1001 is not zero");
/// RFC 6455 1009: message too big.
const TOO_BIG: NonZeroU16 = NonZeroU16::new(1009).expect("1009 is not zero");

/// One WebSocket message.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// A text message; the payload is validated UTF-8.
    Text(Text),
    /// A binary message.
    Binary(Bytes),
    /// A close: received as the peer sent it (`None` = no status), or sent by the caller.
    /// After a received close the stream ends.
    Close(Option<Close>),
}

impl Message {
    /// A close with `code` and no reason.
    fn close(code: NonZeroU16) -> Self {
        Self::Close(Some(Close {
            code,
            reason: Text::from_static(""),
        }))
    }

    /// The payload length of a data message.
    fn payload_len(&self) -> usize {
        match self {
            Self::Text(t) => t.len(),
            Self::Binary(b) => b.len(),
            Self::Close(_) => 0,
        }
    }
}

/// A close status and its reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Close {
    /// The RFC 6455 status code, such as 1000 (normal closure).
    pub code: NonZeroU16,
    /// A short human-readable reason; at most 123 bytes on the wire.
    pub reason: Text,
}

type SendFn = dyn FnMut(Message) -> BoxFuture<'static, Result<(), Error>> + Send;

/// The send function both halves share: the receiver needs it to answer an oversized
/// message with 1009, the sender for everything else. The OS socket closes with its last owner.
struct Lane(Mutex<Wire>);

struct Wire {
    send: Box<SendFn>,
    /// A close frame has been started: it is the last frame, only one is ever started.
    sent_close: bool,
    /// The peer's close, an error or the end of the stream arrived: nothing is owed on drop.
    received_close: bool,
}

impl Lane {
    fn wire(&self) -> MutexGuard<'_, Wire> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts one send; the transmission begins here, the future only reports completion.
    /// After a close has started every send fails, so a second close is never framed.
    fn start(&self, m: Message) -> BoxFuture<'static, Result<(), Error>> {
        let mut wire = self.wire();
        let closing = wire.sent_close;
        wire.sent_close |= matches!(m, Message::Close(_));
        if closing {
            return Box::pin(future::ready(Err(Error::new(
                Kind::Cancelled,
                "websocket is closing",
            ))));
        }
        (wire.send)(m)
    }

    /// Starts our own close (1001 on drop, 1009 on an oversized message) unless one was
    /// already started or the peer's close came in.
    fn goodbye(&self, code: NonZeroU16) {
        let mut wire = self.wire();
        if !wire.sent_close && !wire.received_close {
            wire.sent_close = true;
            drop((wire.send)(Message::close(code)));
        }
    }

    fn received_close(&self) {
        self.wire().received_close = true;
    }
}

/// A connected WebSocket: a [`Stream`](futures_core::Stream) of messages plus a send lane.
///
/// Native sockets come from [`Transport::websocket`](crate::Transport::websocket); any
/// other [`Transport`](crate::Transport) (doubles, recorders, tunnels) builds one with
/// [`WebSocket::new`]. Drop semantics are in the [module docs](self).
#[derive(Debug)]
pub struct WebSocket {
    tx: Sender,
    rx: Receiver,
}

impl WebSocket {
    /// Builds a WebSocket from a stream of incoming messages and a function that sends one.
    ///
    /// For [`Transport`](crate::Transport) implementations that are not a native socket:
    /// test doubles, recorders, tunnels. **Calling `send` starts the transmission** (the OS
    /// lanes call `WinHttpWebSocketSend`, `curl_ws_send` or the URLSession task's send at
    /// call time); the future it returns only reports completion, and dropping it never
    /// un-sends. [`WebSocket::send`] awaits it, and the drop-time close is a call whose future
    /// is dropped. The socket applies the 16 MiB receive cap and sends the
    /// 1009 and 1001 closes itself, through `send`. The OS socket is whatever `incoming` and
    /// `send` own: closed when the socket (or both halves) are dropped.
    pub fn new(
        incoming: impl futures_core::Stream<Item = Result<Message, Error>> + Send + 'static,
        send: impl FnMut(Message) -> BoxFuture<'static, Result<(), Error>> + Send + 'static,
    ) -> Self {
        let lane = Arc::new(Lane(Mutex::new(Wire {
            send: Box::new(send),
            sent_close: false,
            received_close: false,
        })));
        Self {
            tx: Sender {
                lane: Arc::clone(&lane),
            },
            rx: Receiver {
                lane,
                incoming: Some(Box::pin(incoming)),
            },
        }
    }

    /// Splits the connection into independent send and receive halves.
    pub fn split(self) -> (Sender, Receiver) {
        (self.tx, self.rx)
    }

    /// Sends one message; completes when the OS has accepted it.
    ///
    /// The returned future is `Send`. The send starts when this is called; the future only
    /// reports completion, and dropping it never un-sends (never partially framed either).
    ///
    /// # Errors
    ///
    /// [`Kind::Io`](crate::Kind::Io) or [`Kind::Cancelled`](crate::Kind::Cancelled) when the
    /// connection is closed or lost.
    pub fn send(&mut self, m: Message) -> impl Future<Output = Result<(), Error>> + Send + '_ {
        self.tx.send(m)
    }
}

impl futures_core::Stream for WebSocket {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().rx).poll_next(cx)
    }
}

/// The send half of a split [`WebSocket`].
pub struct Sender {
    lane: Arc<Lane>,
}

impl fmt::Debug for Sender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").finish_non_exhaustive()
    }
}

impl Sender {
    /// Sends one message; completes when the OS has accepted it.
    ///
    /// The returned future is `Send`. The send starts when this is called; the future only
    /// reports completion.
    ///
    /// # Errors
    ///
    /// As [`WebSocket::send`].
    pub fn send(&mut self, m: Message) -> impl Future<Output = Result<(), Error>> + Send + '_ {
        self.lane.start(m)
    }
}

impl Drop for Sender {
    /// Sends a 1001 close unless a close already started or came in. Starting a send is
    /// what transmits (see [`WebSocket::new`]), so the future is dropped unawaited.
    fn drop(&mut self) {
        self.lane.goodbye(GOING_AWAY);
    }
}

/// The receive half of a split [`WebSocket`].
///
/// Fused: after a close, an error or the end of the connection it yields `None` forever.
pub struct Receiver {
    lane: Arc<Lane>,
    /// `None` once the stream has ended.
    incoming: Option<BoxStream<'static, Result<Message, Error>>>,
}

impl fmt::Debug for Receiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").finish_non_exhaustive()
    }
}

impl futures_core::Stream for Receiver {
    type Item = Result<Message, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let Some(incoming) = &mut this.incoming else {
            return Poll::Ready(None);
        };
        let item = ready!(incoming.as_mut().poll_next(cx));
        match item {
            Some(Ok(m)) if m.payload_len() > MAX_MESSAGE => {
                // The close starts now and is not waited for: a stalled peer cannot hang us.
                this.lane.goodbye(TOO_BIG);
                this.incoming = None;
                let cap = Error::new(Kind::BodyLimit, "websocket message over 16 MiB");
                Poll::Ready(Some(Err(cap)))
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => {
                this.lane.received_close();
                this.incoming = None;
                Poll::Ready(item)
            }
            item => Poll::Ready(item),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::poll_fn,
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll, Waker},
        thread,
    };

    use futures_core::Stream;

    use super::{GOING_AWAY, MAX_MESSAGE, Message, Receiver, Sender, TOO_BIG, WebSocket};
    use crate::{Bytes, Error, Kind, Text};

    /// The incoming side of an in-memory transport: a queue the test pushes into.
    #[derive(Default)]
    struct Mailbox {
        queue: VecDeque<Result<Message, Error>>,
        waker: Option<Waker>,
        ended: bool,
    }

    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Mailbox>>);

    impl Wire {
        fn push(&self, item: Result<Message, Error>) {
            let mut mailbox = self.0.lock().expect("lock");
            mailbox.queue.push_back(item);
            if let Some(waker) = mailbox.waker.take() {
                waker.wake();
            }
        }
    }

    impl Stream for Wire {
        type Item = Result<Message, Error>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let mut mailbox = self.0.lock().expect("lock");
            match mailbox.queue.pop_front() {
                Some(item) => Poll::Ready(Some(item)),
                None if mailbox.ended => Poll::Ready(None),
                None => {
                    mailbox.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }

    type Log = Arc<Mutex<Vec<Message>>>;

    /// A socket over a [`Wire`], recording what it sends.
    fn open() -> (WebSocket, Wire, Log) {
        let wire = Wire::default();
        let log = Log::default();
        let sent = Arc::clone(&log);
        let socket = WebSocket::new(wire.clone(), move |m| {
            sent.lock().expect("lock").push(m);
            Box::pin(std::future::ready(Ok(())))
        });
        (socket, wire, log)
    }

    fn text(s: &'static str) -> Message {
        Message::Text(Text::from_static(s))
    }

    async fn next<S: Stream + Unpin>(s: &mut S) -> Option<S::Item> {
        poll_fn(|cx| Pin::new(&mut *s).poll_next(cx)).await
    }

    fn sent(log: &Log) -> Vec<Message> {
        log.lock().expect("lock").clone()
    }

    #[test]
    fn a_socket_echoes() {
        let (mut socket, wire, log) = open();
        wire.push(Ok(text("a")));
        wire.push(Ok(Message::Close(None)));
        testkit::block_on(async {
            while let Some(item) = next(&mut socket).await {
                socket.send(item.expect("ok")).await.expect("sent");
            }
        });
        assert_eq!(sent(&log), [text("a"), Message::Close(None)]);
    }

    #[test]
    fn split_halves_work_on_different_threads() {
        let (socket, wire, log) = open();
        let (mut tx, mut rx) = socket.split();
        let receiving = thread::spawn(move || {
            testkit::block_on(async {
                let mut got = Vec::new();
                while let Some(item) = next(&mut rx).await {
                    got.push(item.expect("ok"));
                }
                got
            })
        });
        let sending = thread::spawn(move || {
            testkit::block_on(async {
                for m in ["x", "y", "z"] {
                    tx.send(text(m)).await.expect("sent");
                }
                tx
            })
        });
        let tx = sending.join().expect("sender thread");
        wire.push(Ok(text("1")));
        wire.push(Ok(text("2")));
        wire.push(Ok(Message::Close(None)));
        assert_eq!(
            receiving.join().expect("receiver thread"),
            [text("1"), text("2"), Message::Close(None)]
        );
        // A received close means the peer is gone: dropping the sender adds no 1001.
        drop(tx);
        assert_eq!(sent(&log), [text("x"), text("y"), text("z")]);
    }

    #[test]
    fn a_received_close_ends_the_stream() {
        let (mut socket, wire, _) = open();
        wire.push(Ok(Message::Close(None)));
        wire.push(Ok(text("late")));
        testkit::block_on(async {
            assert_eq!(next(&mut socket).await, Some(Ok(Message::Close(None))));
            assert_eq!(next(&mut socket).await, None);
            assert_eq!(next(&mut socket).await, None);
        });
    }

    #[test]
    fn an_error_ends_the_stream() {
        let (mut socket, wire, log) = open();
        let err = Error::new(Kind::Io, "boom");
        wire.push(Err(err));
        wire.push(Ok(text("late")));
        testkit::block_on(async {
            assert_eq!(next(&mut socket).await, Some(Err(err)));
            assert_eq!(next(&mut socket).await, None);
        });
        drop(socket);
        assert_eq!(sent(&log), Vec::<Message>::new());
    }

    #[test]
    fn the_end_of_the_incoming_stream_ends_the_socket() {
        let (mut socket, wire, _) = open();
        wire.0.lock().expect("lock").ended = true;
        testkit::block_on(async { assert_eq!(next(&mut socket).await, None) });
    }

    #[test]
    fn a_message_at_the_cap_passes_and_over_it_closes_1009() {
        let (mut socket, wire, log) = open();
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE]))));
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE + 1]))));
        wire.push(Ok(text("never")));
        testkit::block_on(async {
            assert!(
                matches!(next(&mut socket).await, Some(Ok(Message::Binary(b))) if b.len() == MAX_MESSAGE)
            );
            let cap = next(&mut socket).await.expect("item").expect_err("cap");
            assert_eq!(cap.kind, Kind::BodyLimit);
            assert_eq!(next(&mut socket).await, None);
        });
        assert_eq!(sent(&log), [Message::close(TOO_BIG)]);
        drop(socket);
        // The 1009 close was the close: no 1001 after it.
        assert_eq!(sent(&log).len(), 1);
    }

    #[test]
    fn dropping_the_socket_or_the_sender_sends_1001() {
        let (socket, _, log) = open();
        drop(socket);
        assert_eq!(sent(&log), [Message::close(GOING_AWAY)]);

        let (socket, _, log) = open();
        let (tx, _rx) = socket.split();
        drop(tx);
        assert_eq!(sent(&log), [Message::close(GOING_AWAY)]);
    }

    #[test]
    fn dropping_the_receiver_alone_sends_nothing() {
        let (socket, _, log) = open();
        let (tx, rx): (Sender, Receiver) = socket.split();
        drop(rx);
        assert_eq!(sent(&log), Vec::<Message>::new());
        drop(tx);
        assert_eq!(sent(&log).len(), 1);
    }

    #[test]
    fn an_explicit_close_is_not_followed_by_1001() {
        let (mut socket, _, log) = open();
        testkit::block_on(async {
            socket.send(Message::Close(None)).await.expect("sent");
        });
        drop(socket);
        assert_eq!(sent(&log), [Message::Close(None)]);
    }

    #[test]
    fn only_one_close_is_ever_framed() {
        let (mut socket, wire, log) = open();
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE + 1]))));
        testkit::block_on(async {
            socket.send(Message::Close(None)).await.expect("sent");
            // A second close, and data after the first, are refused.
            let again = socket
                .send(Message::Close(None))
                .await
                .expect_err("closing");
            assert_eq!(again.kind, Kind::Cancelled);
            let data = socket.send(text("late")).await.expect_err("closing");
            assert_eq!(data.kind, Kind::Cancelled);
            // The oversized message still errors, but starts no second close.
            let cap = next(&mut socket).await.expect("item").expect_err("cap");
            assert_eq!(cap.kind, Kind::BodyLimit);
        });
        drop(socket);
        assert_eq!(sent(&log), [Message::Close(None)]);
    }

    #[test]
    fn the_receivers_1009_and_the_senders_1001_never_both_go_out() {
        let (socket, wire, log) = open();
        let (tx, mut rx) = socket.split();
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE + 1]))));
        testkit::block_on(async { assert!(next(&mut rx).await.expect("item").is_err()) });
        drop(tx);
        assert_eq!(sent(&log), [Message::close(TOO_BIG)]);

        let (socket, wire, log) = open();
        let (tx, mut rx) = socket.split();
        drop(tx);
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE + 1]))));
        testkit::block_on(async { assert!(next(&mut rx).await.expect("item").is_err()) });
        assert_eq!(sent(&log), [Message::close(GOING_AWAY)]);
    }

    #[test]
    fn an_oversized_message_does_not_wait_for_the_close_to_complete() {
        let wire = Wire::default();
        let mut socket = WebSocket::new(wire.clone(), |_| Box::pin(std::future::pending()));
        wire.push(Ok(Message::Binary(Bytes::from(vec![0; MAX_MESSAGE + 1]))));
        testkit::block_on(async {
            let cap = next(&mut socket).await.expect("item").expect_err("cap");
            assert_eq!(cap.kind, Kind::BodyLimit);
            assert_eq!(next(&mut socket).await, None);
        });
    }
}
