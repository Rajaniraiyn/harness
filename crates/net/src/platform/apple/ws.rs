//! `NSURLSessionWebSocketTask` as a [`WsTransport`].

use std::future::Future as _;
use std::pin::Pin;
use std::task::{Context, Poll};

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained, autoreleasepool};
use objc2_foundation::{
    NSError, NSURLSessionWebSocketMessage, NSURLSessionWebSocketMessageType,
    NSURLSessionWebSocketTask,
};

use super::bridge::{bytes_from_nsdata, nsstring_from_utf8, opt_ref, string_bytes};
use super::delegate::ns_error;
use super::map;
use crate::error::NetError;
use crate::transport::WsTransport;
use crate::ws::{self, WsMessage};
use rt::sync::oneshot;

/// An open WebSocket. Dropping it cancels the task.
pub(super) struct WebSocket {
    /// The task.
    task: Retained<NSURLSessionWebSocketTask>,
    /// The peer's close was delivered: later calls fail with [`ws::closed`].
    closed: bool,
    /// The task was asked for the next message.
    receiving: Option<oneshot::Receiver<Result<WsMessage, NetError>>>,
}

// SAFETY: `NSURLSessionTask` methods are thread-safe and the completion
// blocks run on the session's delegate queue.
unsafe impl Send for WebSocket {}

impl std::fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocket").finish_non_exhaustive()
    }
}

impl Drop for WebSocket {
    fn drop(&mut self) {
        // Otherwise the socket stays open inside the session (and a
        // pending handshake keeps going).
        self.task.cancel();
    }
}

impl WebSocket {
    /// Wrap a resumed task.
    pub(super) fn new(task: Retained<NSURLSessionWebSocketTask>) -> Self {
        Self {
            task,
            closed: false,
            receiving: None,
        }
    }

    /// Ask the task for the next message.
    fn start_recv(&self) -> oneshot::Receiver<Result<WsMessage, NetError>> {
        let (tx, rx) = oneshot::channel();
        let block = RcBlock::new(
            move |msg: *mut NSURLSessionWebSocketMessage, err: *mut NSError| {
                autoreleasepool(|pool| {
                    // SAFETY: Foundation passes null or a valid message for the
                    // duration of the call.
                    let msg = unsafe { opt_ref(msg) };
                    // SAFETY: as above, the error.
                    let err = unsafe { opt_ref(err) };
                    rt::os_callback(|| {
                        let _ = tx.complete(match (msg, err) {
                            (_, Some(e)) => Err(ns_error(e, pool)),
                            (Some(m), None) => message_from_ns(m, pool),
                            (None, None) => {
                                Err(NetError::Protocol("empty websocket message".into()))
                            }
                        });
                    });
                });
            },
        );
        autoreleasepool(|_| {
            // SAFETY: Foundation copies the block and calls it at most once.
            unsafe { self.task.receiveMessageWithCompletionHandler(&block) };
        });
        rx
    }

    /// After a failed receive: the peer's close, once, if the task saw one.
    fn close_after(&mut self, err: NetError) -> Result<WsMessage, NetError> {
        let code = self.task.closeCode().0;
        let reason = autoreleasepool(|_| self.task.closeReason().map(|d| bytes_from_nsdata(&d)));
        let Some(close) = map::peer_close(code, reason.as_deref().unwrap_or_default()) else {
            return Err(err);
        };
        self.closed = true;
        close.map(WsMessage::Close)
    }
}

impl WsTransport for WebSocket {
    fn send(&mut self, text: Bytes) -> Result<(), NetError> {
        if self.closed {
            return Err(ws::closed());
        }
        autoreleasepool(|_| {
            let text = nsstring_from_utf8(text)
                .ok_or_else(|| NetError::Invalid("websocket text frame is not UTF-8".into()))?;
            let message = NSURLSessionWebSocketMessage::initWithString(
                NSURLSessionWebSocketMessage::alloc(),
                &text,
            );
            // (A failure fails the task, and so what is received.)
            let block = RcBlock::new(|_: *mut NSError| {});
            // SAFETY: a valid message; Foundation copies the block and calls
            // it once.
            unsafe { self.task.sendMessage_completionHandler(&message, &block) };
            Ok(())
        })
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Result<WsMessage, NetError>> {
        if self.closed {
            return Poll::Ready(Err(ws::closed()));
        }
        let mut receiving = self.receiving.take().unwrap_or_else(|| self.start_recv());
        let Poll::Ready(received) = Pin::new(&mut receiving).poll(cx) else {
            self.receiving = Some(receiving);
            return Poll::Pending;
        };
        let received = received.unwrap_or(Err(NetError::Cancelled));
        Poll::Ready(received.or_else(|e| self.close_after(e)))
    }
}

/// A received `NSURLSessionWebSocketMessage` → [`WsMessage`].
fn message_from_ns(
    msg: &NSURLSessionWebSocketMessage,
    pool: AutoreleasePool<'_>,
) -> Result<WsMessage, NetError> {
    match msg.r#type() {
        NSURLSessionWebSocketMessageType::String => {
            let s = msg
                .string()
                .ok_or_else(|| NetError::Protocol("websocket text missing".into()))?;
            Ok(WsMessage::Text(string_bytes(&s, pool)))
        }
        NSURLSessionWebSocketMessageType::Data => {
            let data = msg
                .data()
                .ok_or_else(|| NetError::Protocol("websocket binary missing".into()))?;
            Ok(WsMessage::Binary(bytes_from_nsdata(&data)))
        }
        other => Err(NetError::Protocol(format!(
            "unknown websocket message type {}",
            other.0
        ))),
    }
}
