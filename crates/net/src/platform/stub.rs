//! Placeholder backends for non-Apple targets.

use crate::error::NetError;
use crate::request::Request;
use crate::response::Response;
use crate::ws::{WsConnection, WsMessage};

const BACKEND: &str = if cfg!(target_os = "windows") {
    "windows/winhttp"
} else if cfg!(target_os = "android") {
    "android/jni"
} else if cfg!(target_os = "linux") {
    "linux/libcurl"
} else {
    "unsupported"
};

#[derive(Debug, Default)]
pub struct PlatformClient;

impl PlatformClient {
    pub fn new() -> Result<Self, NetError> {
        Ok(Self)
    }

    pub async fn send(&self, _req: Request) -> Result<Response, NetError> {
        Err(NetError::Unsupported(BACKEND))
    }

    pub async fn connect_ws(&self, _req: Request) -> Result<WsConnection, NetError> {
        Err(NetError::Unsupported(BACKEND))
    }
}

pub struct PlatformWebSocket;

impl PlatformWebSocket {
    pub async fn send(&self, _message: WsMessage) -> Result<(), NetError> {
        Err(NetError::Unsupported(BACKEND))
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        Err(NetError::Unsupported(BACKEND))
    }

    pub async fn close(&self, _code: u16, _reason: &str) -> Result<(), NetError> {
        Err(NetError::Unsupported(BACKEND))
    }
}
