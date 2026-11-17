//! Android HTTP: `HttpEngine` `UrlRequest` via a tiny DEX shim, falling back to
//! `HttpURLConnection` when `HttpEngine` is unavailable (pre-API 34 / custom proxy).
//!
//! WebSocket is not available: the platform ships no WebSocket client.

mod dex;
mod runtime;
mod xfer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use http::{HeaderMap, Version};
use jni::objects::{Global, JObject};

use super::Prepared;
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::reactor::{BodyControl, ChunkSender};
use crate::response::Head;
use crate::util::try_append_header_bytes;
use crate::ws::WsMessage;

use runtime::lock;
pub use runtime::{clear_runtime, register_runtime};

/// `HttpEngine` and `HttpURLConnection` decode only what they asked for.
pub(crate) const ALWAYS_DECODES: bool = false;

/// Request + client options, moved to the worker / JNI callbacks.
pub(crate) struct NativeRequest {
    pub req: Prepared,
    pub options: Arc<ClientOptions>,
}

/// Live `HttpEngine` objects of a transfer (for cancel / flow control).
pub(crate) struct JavaRefs {
    pub request: Global<JObject<'static>>,
    pub callback: Global<JObject<'static>>,
}

pub(crate) struct TransferHooks {
    tx: ChunkSender,
    head: Mutex<(Option<u16>, HeaderMap)>,
    finished: AtomicBool,
    /// Wakes the blocking `HttpURLConnection` reader on resume / cancel.
    gate: (Mutex<()>, Condvar),
    pub(crate) java: Mutex<Option<JavaRefs>>,
}

impl TransferHooks {
    fn new(tx: ChunkSender) -> Arc<Self> {
        let hooks = Arc::new(Self {
            tx,
            head: Mutex::new((None, HeaderMap::new())),
            finished: AtomicBool::new(false),
            gate: (Mutex::new(()), Condvar::new()),
            java: Mutex::new(None),
        });
        hooks
            .tx
            .set_control(Arc::new(Control(Arc::downgrade(&hooks))));
        hooks
    }

    /// Consumer gone / over limit — stop transferring.
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.tx.is_paused()
    }

    /// Blocking reader: wait while paused; `false` once the body is closed.
    pub(crate) fn wait_writable(&self) -> bool {
        let mut g = lock(&self.gate.0);
        loop {
            if self.tx.is_closed() {
                return false;
            }
            if !self.tx.is_paused() {
                return true;
            }
            g = self.gate.1.wait(g).expect("android gate lock poisoned");
        }
    }

    fn wake_reader(&self) {
        let _g = lock(&self.gate.0);
        self.gate.1.notify_all();
    }

    pub(crate) fn on_status(&self, code: u16) {
        let mut head = lock(&self.head);
        head.0 = Some(code);
        head.1.clear(); // a new response (redirect hop) replaces the old headers
    }

    pub(crate) fn on_header(&self, name: &str, value: &str) {
        try_append_header_bytes(&mut lock(&self.head).1, name.as_bytes(), value.as_bytes());
    }

    pub(crate) fn on_headers_done(&self, version: Option<Version>) {
        if !self.tx.head_pending() {
            return;
        }
        let (status, headers) = {
            let mut head = lock(&self.head);
            (head.0.take(), std::mem::take(&mut head.1))
        };
        match Head::new(status.unwrap_or(0), headers, version) {
            Ok(head) => self.tx.respond(head),
            Err(e) => self.on_failure(e),
        }
    }

    /// Returns `false` when the consumer no longer wants data.
    pub(crate) fn on_body(&self, bytes: &[u8]) -> bool {
        if self.finished.load(Ordering::Acquire) {
            return false;
        }
        self.on_headers_done(None);
        self.tx.push_slice(bytes);
        !self.tx.is_closed()
    }

    pub(crate) fn on_success(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.on_headers_done(None);
            self.tx.close();
            *lock(&self.java) = None;
        }
    }

    pub(crate) fn on_failure(&self, err: NetError) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.tx.fail(err);
            *lock(&self.java) = None;
        }
    }
}

/// [`BodyControl`]: wakes the blocking reader and posts JNI work to the
/// dedicated control thread (never calls into the JVM on the caller's thread).
struct Control(Weak<TransferHooks>);

impl BodyControl for Control {
    fn set_paused(&self, _paused: bool) {
        if let Some(h) = self.0.upgrade() {
            h.wake_reader();
            xfer::signal(&h, xfer::Signal::Flow);
        }
    }

    fn cancel(&self) {
        if let Some(h) = self.0.upgrade() {
            h.wake_reader();
            xfer::signal(&h, xfer::Signal::Cancel);
        }
    }
}

#[derive(Debug)]
pub(crate) struct PlatformClient {
    options: Arc<ClientOptions>,
}

impl PlatformClient {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "backend contract (fallible elsewhere)"
    )]
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        Ok(Self { options })
    }

    pub(crate) fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        let native = NativeRequest {
            req,
            options: Arc::clone(&self.options),
        };
        xfer::start(native, TransferHooks::new(tx))
    }

    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "backend contract (awaits elsewhere)"
    )]
    pub(crate) async fn connect_ws(&self, _req: Prepared) -> Result<PlatformWebSocket, NetError> {
        Err(NetError::Unsupported(
            "websocket on Android (the platform has no WebSocket client)",
        ))
    }
}

/// Uninhabited: Android has no OS WebSocket client.
#[derive(Debug)]
pub(crate) enum PlatformWebSocket {}

impl PlatformWebSocket {
    #[expect(clippy::unused_async, reason = "backend contract (awaits elsewhere)")]
    pub(crate) async fn send(&self, _message: WsMessage) -> Result<(), NetError> {
        match *self {}
    }

    #[expect(clippy::unused_async, reason = "backend contract (awaits elsewhere)")]
    pub(crate) async fn recv(&self) -> Result<WsMessage, NetError> {
        match *self {}
    }

    #[expect(clippy::unused_async, reason = "backend contract (awaits elsewhere)")]
    pub(crate) async fn close(&self, _code: u16, _reason: &str) -> Result<(), NetError> {
        match *self {}
    }
}
