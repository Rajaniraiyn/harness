//! WebSocket messages and connection. Close / ping / pong semantics live
//! here once; backends only move frames.

use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::codec::{Format, Text};
use crate::error::NetError;
use crate::platform::PlatformWebSocket;

/// WebSocket message. Text frames keep validated UTF-8 as [`Bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WsMessage {
    /// UTF-8 data frame.
    Text(Bytes),
    /// Binary data frame.
    Binary(Bytes),
    /// Ping control frame (the OS answers pings itself where it can).
    Ping(Bytes),
    /// Pong control frame.
    Pong(Bytes),
    /// Close frame: `(code, reason)`, `None` = no status.
    Close(Option<(u16, String)>),
}

impl WsMessage {
    /// `true` for text / binary data frames.
    #[inline]
    pub const fn is_data(&self) -> bool {
        matches!(self, Self::Text(_) | Self::Binary(_))
    }

    /// Payload of data / ping / pong frames.
    #[inline]
    pub fn payload(&self) -> Option<&Bytes> {
        match self {
            Self::Text(b) | Self::Binary(b) | Self::Ping(b) | Self::Pong(b) => Some(b),
            Self::Close(_) => None,
        }
    }

    /// Text frame.
    #[inline]
    pub fn text(value: impl Into<Text>) -> Self {
        Self::Text(value.into().into_bytes())
    }

    /// Binary frame.
    #[inline]
    pub fn binary(bytes: impl Into<Bytes>) -> Self {
        Self::Binary(bytes.into())
    }

    /// Serialize into a text frame with a pluggable (UTF-8 producing) [`Format`].
    ///
    /// # Errors
    /// The format's serialization error.
    pub fn encode_text<T: Serialize + ?Sized, F: Format>(
        value: &T,
        format: &F,
    ) -> Result<Self, NetError> {
        format.to_bytes(value).map(Self::Text)
    }

    /// Serialize into a binary frame with a pluggable [`Format`].
    ///
    /// # Errors
    /// The format's serialization error.
    pub fn encode_binary<T: Serialize + ?Sized, F: Format>(
        value: &T,
        format: &F,
    ) -> Result<Self, NetError> {
        format.to_bytes(value).map(Self::Binary)
    }

    /// Deserialize a data frame with a pluggable [`Format`].
    ///
    /// # Errors
    /// Not a data frame, or the format's decode error.
    pub fn decode<T: DeserializeOwned, F: Format>(self, format: &F) -> Result<T, NetError> {
        match self {
            Self::Text(b) | Self::Binary(b) => format.from_bytes(b),
            other => Err(not_data(&other)),
        }
    }

    /// Data frame as UTF-8.
    ///
    /// # Errors
    /// Not a data frame, or invalid UTF-8.
    pub fn as_text(&self) -> Result<Text, NetError> {
        match self {
            Self::Text(b) | Self::Binary(b) => Text::decode(b.clone()),
            other => Err(not_data(other)),
        }
    }
}

fn not_data(msg: &WsMessage) -> NetError {
    NetError::Protocol(format!("expected a websocket data frame, got {msg:?}"))
}

/// RFC 6455 §7.4 / §5.5: codes a client may send; reason ≤ 123 bytes.
fn check_close(code: u16, reason: &str) -> Result<(), NetError> {
    let valid = matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999);
    if !valid {
        return Err(NetError::Invalid(format!("websocket close code {code}")));
    }
    if reason.len() > 123 {
        return Err(NetError::Invalid(
            "websocket close reason over 123 bytes".into(),
        ));
    }
    Ok(())
}

/// WebSocket returned by [`crate::Client::connect_ws`]. Dropping it closes
/// the socket.
#[derive(Debug)]
pub struct WsConnection {
    pub(crate) inner: PlatformWebSocket,
}

impl WsConnection {
    pub(crate) fn new(inner: PlatformWebSocket) -> Self {
        Self { inner }
    }

    /// Send a frame; [`WsMessage::Close`] performs [`Self::close`].
    ///
    /// Resolves once the OS stack has taken the frame (`WinHTTP`: accepted
    /// for writing; one write in flight, the next send waits for it). A
    /// transport failure after that fails the connection and is reported by
    /// a later `send` / `recv`.
    ///
    /// # Errors
    /// Socket closed / failed, or a text frame that is not UTF-8.
    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        match message {
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                self.close(code, &reason).await
            }
            WsMessage::Text(ref b) if std::str::from_utf8(b).is_err() => Err(NetError::Invalid(
                "websocket text frame is not UTF-8".into(),
            )),
            message => self.inner.send(message).await,
        }
    }

    /// Next frame. After a [`WsMessage::Close`] further calls fail.
    ///
    /// # Errors
    /// Socket closed or failed.
    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        self.inner.recv().await
    }

    /// Recv + decode in one step.
    ///
    /// # Errors
    /// Socket error or the format's decode error.
    pub async fn recv_decoded<T: DeserializeOwned, F: Format>(
        &self,
        format: &F,
    ) -> Result<T, NetError> {
        self.recv().await?.decode(format)
    }

    /// Send a close frame (`code` must be sendable per RFC 6455).
    ///
    /// # Errors
    /// [`NetError::Invalid`] for an unsendable code / long reason; socket failure.
    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        check_close(code, reason)?;
        self.inner.close(code, reason).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_codes() {
        assert!(check_close(1000, "bye").is_ok());
        assert!(check_close(4000, "").is_ok());
        for bad in [0, 999, 1004, 1005, 1006, 1015, 2999, 5000] {
            assert!(check_close(bad, "").is_err(), "{bad}");
        }
        assert!(check_close(1000, &"x".repeat(124)).is_err());
    }
}
