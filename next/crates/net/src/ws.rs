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
    num::NonZeroU16,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{Bytes, Error, Text};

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
/// Cannot be constructed outside this crate. See the [module docs](self) for Drop semantics.
#[derive(Debug)]
pub struct WebSocket {
    _lane: (),
}

impl WebSocket {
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

impl futures_core::Stream for WebSocket {
    type Item = Result<Message, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        todo!("U4: ws lanes")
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
