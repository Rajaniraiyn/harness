use std::future::poll_fn;
use std::pin::Pin;

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;

use crate::codec::{Format, FromBody, Text};
use crate::error::NetError;
use crate::reactor::BodyStream;
use crate::sse::SseStream;

/// Negotiated (or observed) HTTP version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum HttpVersion {
    Http09 = 0,
    Http10 = 1,
    Http11 = 2,
    Http2 = 3,
    Http3 = 4,
    #[default]
    Unknown = 255,
}

/// Successful request metadata plus a streaming body.
#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub version: HttpVersion,
    pub body: BodyStream,
}

impl Response {
    #[inline]
    pub fn into_body(self) -> BodyStream {
        self.body
    }

    #[inline]
    pub async fn bytes(self) -> Result<Bytes, NetError> {
        self.bytes_limited(None).await
    }

    pub async fn bytes_limited(self, max: Option<u64>) -> Result<Bytes, NetError> {
        let mut body = self.body;
        let mut out = BytesMut::new();
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            let chunk = chunk?;
            if let Some(limit) = max {
                if (out.len() as u64).saturating_add(chunk.len() as u64) > limit {
                    return Err(NetError::Protocol(format!(
                        "response body exceeded limit of {limit} bytes"
                    )));
                }
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    }

    #[inline]
    pub async fn text(self) -> Result<Text, NetError> {
        Text::decode(self.bytes().await?)
    }

    #[inline]
    pub async fn body_as<T: FromBody>(self) -> Result<T, NetError> {
        T::from_body(self.bytes().await?)
    }

    #[inline]
    pub async fn deserialize<T: DeserializeOwned, F: Format>(
        self,
        format: F,
    ) -> Result<T, NetError> {
        format.from_bytes(self.bytes().await?)
    }

    /// Decode the body as a Server-Sent Events stream (portable over every OS backend).
    #[inline]
    pub fn events(self) -> SseStream {
        SseStream::new(self.body)
    }
}
