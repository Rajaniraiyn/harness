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
    fmt,
    num::NonZeroU16,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{BoxFuture, BoxStream, Bytes, Error, Text};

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

/// A close status and its reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Close {
    /// The RFC 6455 status code, such as 1000 (normal closure).
    pub code: NonZeroU16,
    /// A short human-readable reason; at most 123 bytes on the wire.
    pub reason: Text,
}

/// A connected WebSocket: a [`Stream`](futures_core::Stream) of messages plus a send lane.
///
/// Native sockets come from [`Transport::websocket`](crate::Transport::websocket); any
/// other [`Transport`](crate::Transport) (doubles, recorders, tunnels) builds one with
/// [`WebSocket::new`]. See the [module docs](self) for Drop semantics, which describe the
/// native lanes.
pub struct WebSocket {
    incoming: BoxStream<'static, Result<Message, Error>>,
    send: Box<SendFn>,
}

type SendFn = dyn FnMut(Message) -> BoxFuture<'static, Result<(), Error>> + Send;

impl fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocket").finish_non_exhaustive()
    }
}

impl WebSocket {
    /// Builds a WebSocket from a stream of incoming messages and a function that sends one.
    ///
    /// For [`Transport`](crate::Transport) implementations that are not a native socket:
    /// test doubles, recorders, tunnels. `send` starts one send and returns its future;
    /// [`WebSocket::send`] awaits it. The 1001-on-drop and 16 MiB rules in the [module
    /// docs](self) belong to the native lanes; here dropping just drops `incoming` and `send`.
    pub fn new(
        incoming: impl futures_core::Stream<Item = Result<Message, Error>> + Send + 'static,
        send: impl FnMut(Message) -> BoxFuture<'static, Result<(), Error>> + Send + 'static,
    ) -> Self {
        Self {
            incoming: Box::pin(incoming),
            send: Box::new(send),
        }
    }

    /// Splits the connection into independent send and receive halves.
    pub fn split(self) -> (Sender, Receiver) {
        todo!("U4: ws lanes")
    }

    /// Sends one message; completes when the OS has accepted it.
    ///
    /// The returned future is `Send`. Dropping it before completion may leave the message
    /// unsent, never partially framed.
    ///
    /// # Errors
    ///
    /// [`Kind::Io`](crate::Kind::Io) or [`Kind::Cancelled`](crate::Kind::Cancelled) when the
    /// connection is closed or lost.
    pub fn send(&mut self, m: Message) -> impl Future<Output = Result<(), Error>> + Send + '_ {
        (self.send)(m)
    }
}

impl futures_core::Stream for WebSocket {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().incoming.as_mut().poll_next(cx)
    }
}

/// The send half of a split [`WebSocket`].
#[derive(Debug)]
pub struct Sender {
    _lane: (),
}

impl Sender {
    /// Sends one message; completes when the OS has accepted it.
    ///
    /// The returned future is `Send`.
    ///
    /// # Errors
    ///
    /// As [`WebSocket::send`].
    #[expect(
        clippy::manual_async_fn,
        clippy::unused_self,
        clippy::needless_pass_by_value,
        reason = "the signature promises Send; Phase 0 stub body (U4)"
    )]
    pub fn send(&mut self, m: Message) -> impl Future<Output = Result<(), Error>> + Send + '_ {
        async move { todo!("U4: ws lanes") }
    }
}

/// The receive half of a split [`WebSocket`].
#[derive(Debug)]
pub struct Receiver {
    _lane: (),
}

impl futures_core::Stream for Receiver {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        todo!("U4: ws lanes")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::poll_fn,
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use futures_core::Stream;

    use super::{Message, WebSocket};
    use crate::{Error, Text};

    /// A stream over a `Vec`: ready until it is empty.
    struct Items(VecDeque<Result<Message, Error>>);

    impl Stream for Items {
        type Item = Result<Message, Error>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    #[test]
    fn a_vec_backed_socket_echoes() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let incoming = Items(VecDeque::from([
            Ok(Message::Text(Text::from_static("a"))),
            Ok(Message::Close(None)),
        ]));
        let mut socket = WebSocket::new(incoming, move |m| {
            log.lock().expect("lock").push(m);
            Box::pin(std::future::ready(Ok(())))
        });
        testkit::block_on(async {
            while let Some(item) = poll_fn(|cx| Pin::new(&mut socket).poll_next(cx)).await {
                let message = item.expect("ok");
                socket.send(message).await.expect("sent");
            }
        });
        assert_eq!(
            *sent.lock().expect("lock"),
            [Message::Text(Text::from_static("a")), Message::Close(None)]
        );
    }
}
