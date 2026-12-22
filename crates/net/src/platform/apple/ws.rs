//! `NSURLSessionWebSocketTask` as a [`WsTransport`].

use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained, autoreleasepool};
use objc2_foundation::{
    NSError, NSURLSessionWebSocketCloseCode, NSURLSessionWebSocketMessage,
    NSURLSessionWebSocketMessageType, NSURLSessionWebSocketTask,
};

use super::bridge::{
    bytes_from_nsdata, nsdata_from_bytes, nsstring_from_utf8, opt_ref, string_bytes,
};
use super::delegate::ns_error;
use super::map;
use crate::error::NetError;
use crate::transport::{BoxFuture, WsTransport};
use crate::util::oneshot;
use crate::ws::{self, WsMessage};

/// An open WebSocket. Dropping it cancels the task.
pub(super) struct WebSocket {
    /// The task.
    task: Retained<NSURLSessionWebSocketTask>,
    /// A close was delivered by `recv` or sent by `close`: later calls fail
    /// with [`ws::closed`].
    closed: AtomicBool,
}

// SAFETY: `NSURLSessionTask` methods are thread-safe and the completion
// blocks run on the session's delegate queue.
unsafe impl Send for WebSocket {}
// SAFETY: as above: `&self` only calls thread-safe task methods.
unsafe impl Sync for WebSocket {}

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
            closed: AtomicBool::new(false),
        }
    }

    /// Hand `message` to the task (sync: no Objective-C value lives across
    /// an `.await`).
    fn start_send(&self, message: WsMessage) -> Result<oneshot::Receiver<()>, NetError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ws::closed());
        }
        autoreleasepool(|_| {
            let ns_msg = match message {
                WsMessage::Text(text) => {
                    let s = nsstring_from_utf8(text).ok_or_else(|| {
                        NetError::Invalid("websocket text frame is not UTF-8".into())
                    })?;
                    NSURLSessionWebSocketMessage::initWithString(
                        NSURLSessionWebSocketMessage::alloc(),
                        &s,
                    )
                }
                WsMessage::Binary(bytes) => NSURLSessionWebSocketMessage::initWithData(
                    NSURLSessionWebSocketMessage::alloc(),
                    &nsdata_from_bytes(bytes),
                ),
                WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Close(_) => {
                    return Err(NetError::Unsupported(
                        "NSURLSessionWebSocketTask: control frames are handled by the OS",
                    ));
                }
            };
            let (tx, rx) = oneshot::channel();
            let block = RcBlock::new(move |err: *mut NSError| {
                autoreleasepool(|pool| {
                    // SAFETY: Foundation passes null or a valid `NSError`
                    // for the duration of the call.
                    let err = unsafe { opt_ref(err) };
                    crate::rtx::os_callback(|| {
                        tx.complete(err.map_or(Ok(()), |e| Err(ns_error(e, pool))));
                    });
                });
            });
            // SAFETY: `ns_msg` is a valid message; Foundation copies the
            // block and calls it once.
            unsafe { self.task.sendMessage_completionHandler(&ns_msg, &block) };
            Ok(rx)
        })
    }

    /// Ask the task for the next message (sync half of `recv`).
    fn start_recv(&self) -> oneshot::Receiver<WsMessage> {
        let (tx, rx) = oneshot::channel();
        let block = RcBlock::new(
            move |msg: *mut NSURLSessionWebSocketMessage, err: *mut NSError| {
                autoreleasepool(|pool| {
                    // SAFETY: Foundation passes null or a valid message for the
                    // duration of the call.
                    let msg = unsafe { opt_ref(msg) };
                    // SAFETY: as above, the error.
                    let err = unsafe { opt_ref(err) };
                    crate::rtx::os_callback(|| {
                        tx.complete(match (msg, err) {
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
    fn close_after(&self, err: NetError) -> Result<WsMessage, NetError> {
        let code = self.task.closeCode().0;
        let reason = autoreleasepool(|_| self.task.closeReason().map(|d| bytes_from_nsdata(&d)));
        let Some(close) = map::peer_close(code, reason.as_deref().unwrap_or_default()) else {
            return Err(err);
        };
        if self.closed.swap(true, Ordering::AcqRel) {
            return Err(ws::closed());
        }
        close.map(WsMessage::Close)
    }
}

impl WsTransport for WebSocket {
    fn send(&self, m: WsMessage) -> BoxFuture<'_, Result<(), NetError>> {
        let started = self.start_send(m);
        Box::pin(async move { started?.await })
    }

    fn recv(&self) -> BoxFuture<'_, Result<WsMessage, NetError>> {
        if self.closed.load(Ordering::Acquire) {
            return Box::pin(std::future::ready(Err(ws::closed())));
        }
        let rx = self.start_recv();
        Box::pin(async move {
            match rx.await {
                Ok(m) => Ok(m),
                Err(e) => self.close_after(e),
            }
        })
    }

    /// `cancelWithCloseCode:reason:`; Foundation runs the close handshake
    /// itself, so this resolves at once.
    fn close(&self, code: u16, reason: &str) -> BoxFuture<'_, Result<(), NetError>> {
        self.closed.store(true, Ordering::Release);
        autoreleasepool(|_| {
            let data = nsdata_from_bytes(Bytes::copy_from_slice(reason.as_bytes()));
            self.task.cancelWithCloseCode_reason(
                NSURLSessionWebSocketCloseCode(isize::try_from(code).unwrap_or(isize::MAX)),
                Some(&data),
            );
        });
        Box::pin(std::future::ready(Ok(())))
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
