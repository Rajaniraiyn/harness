use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::codec::{self, Format, Text};
use crate::error::NetError;
use crate::platform::PlatformWebSocket;

/// WebSocket message.
///
/// Text frames store UTF-8 [`Bytes`] (zero-copy with [`Text`]) rather than `String`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(Bytes),
    Binary(Bytes),
    Ping(Bytes),
    Pong(Bytes),
    Close(Option<(u16, String)>),
}

impl WsMessage {
    /// `true` for text/binary data frames.
    #[inline]
    pub const fn is_data(&self) -> bool {
        matches!(self, Self::Text(_) | Self::Binary(_))
    }

    /// Borrow payload bytes when this is a data / control frame with a body.
    #[inline]
    pub fn payload(&self) -> Option<&Bytes> {
        match self {
            Self::Text(b) | Self::Binary(b) | Self::Ping(b) | Self::Pong(b) => Some(b),
            Self::Close(_) => None,
        }
    }

    #[inline]
    pub fn text(value: impl Into<Text>) -> Self {
        codec::ws_codec::text(value)
    }

    #[inline]
    pub fn binary(bytes: Bytes) -> Self {
        codec::ws_codec::binary(bytes)
    }

    /// Serialize with a pluggable [`Format`].
    pub fn encode<T: Serialize + ?Sized, F: Format>(
        value: &T,
        format: &F,
        as_binary: bool,
    ) -> Result<Self, NetError> {
        codec::ws_codec::encode(value, format, as_binary)
    }

    /// Deserialize a data frame with a pluggable [`Format`].
    pub fn decode<T: DeserializeOwned, F: Format>(self, format: &F) -> Result<T, NetError> {
        codec::ws_codec::decode(self, format)
    }

    pub fn as_text(&self) -> Result<Text, NetError> {
        codec::ws_codec::as_text(self)
    }
}

/// Owned WebSocket returned by [`crate::Client::connect_ws`].
pub struct WsConnection {
    inner: PlatformWebSocket,
}

impl WsConnection {
    #[cfg_attr(target_os = "android", allow(dead_code))] // no OS WebSocket on Android
    pub(crate) fn new(inner: PlatformWebSocket) -> Self {
        Self { inner }
    }

    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        self.inner.send(message).await
    }

    /// Encode + send in one step.
    pub async fn send_encoded<T: Serialize + ?Sized, F: Format>(
        &self,
        value: &T,
        format: &F,
        as_binary: bool,
    ) -> Result<(), NetError> {
        self.send(WsMessage::encode(value, format, as_binary)?)
            .await
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        self.inner.recv().await
    }

    /// Recv + decode in one step.
    pub async fn recv_decoded<T: DeserializeOwned, F: Format>(
        &self,
        format: &F,
    ) -> Result<T, NetError> {
        self.recv().await?.decode(format)
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        self.inner.close(code, reason).await
    }
}
