//! Android HTTP through `HttpEngine` and a DEX shim. The backend falls
//! back to `HttpURLConnection` when the API is missing or the client disables
//! the proxy or supplies a custom proxy. The app `Context` is required at client
//! creation and can be supplied via [`register_runtime`]. `WebSockets`
//! return `Unsupported`.

mod dex;
mod runtime;
mod xfer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

use http::{HeaderMap, Version};
use jni::objects::{Global, JObject};

use super::Prepared;
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::reactor::{BodyControl, ChunkSender, HeadInfo, Pushed};
use crate::response::Head;
use crate::util::lock;
use crate::ws::WsMessage;

pub use runtime::{clear_runtime, register_runtime};

/// Request + client options, moved to the worker / JNI callbacks.
pub(crate) struct NativeRequest {
    pub req: Prepared,
    pub options: Arc<ClientOptions>,
    /// The client's app `Context`.
    pub context: Arc<Global<JObject<'static>>>,
    /// The client's `HttpEngine` (held by the request until it starts).
    pub engine: Arc<xfer::ClientEngine>,
}

/// Live Java objects of a transfer, for cancel / flow control.
pub(crate) enum JavaRefs {
    /// `HttpEngine` request and its callback (flow control).
    Engine {
        request: Global<JObject<'static>>,
        callback: Global<JObject<'static>>,
    },
    /// `HttpURLConnection` of the current hop: `disconnect()` aborts a
    /// blocked connect / read from another thread.
    Connection(Global<JObject<'static>>),
}

pub(crate) struct TransferHooks {
    tx: ChunkSender,
    finished: AtomicBool,
    /// A [`xfer::Signal::Flow`] is queued for the control thread.
    pub(crate) flow_queued: AtomicBool,
    /// Wakes the blocking `HttpURLConnection` reader on resume / cancel.
    gate: (Mutex<()>, Condvar),
    pub(crate) java: Mutex<Option<JavaRefs>>,
}

impl TransferHooks {
    fn new(tx: ChunkSender) -> Arc<Self> {
        let hooks = Arc::new(Self {
            tx,
            finished: AtomicBool::new(false),
            flow_queued: AtomicBool::new(false),
            gate: (Mutex::new(()), Condvar::new()),
            java: Mutex::new(None),
        });
        hooks
            .tx
            .set_control(Arc::new(Control(Arc::downgrade(&hooks))));
        hooks
    }

    /// Consumer gone — stop transferring.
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
            g = self.gate.1.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wake_reader(&self) {
        let _g = lock(&self.gate.0);
        self.gate.1.notify_all();
    }

    /// Deliver the final response head (once; later calls are ignored).
    pub(crate) fn respond(
        &self,
        status: u16,
        headers: HeaderMap,
        version: Option<Version>,
        info: HeadInfo,
    ) {
        if !self.tx.head_pending() {
            return;
        }
        match Head::new(status, headers, version) {
            Ok(head) => self.tx.respond_with(head, info),
            Err(e) => self.on_failure(e),
        }
    }

    /// Returns `false` when the consumer no longer wants data.
    pub(crate) fn on_body(&self, bytes: &[u8]) -> bool {
        if self.finished.load(Ordering::Acquire) {
            return false;
        }
        self.tx.push(bytes) != Pushed::Closed
    }

    pub(crate) fn on_success(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.tx.close();
            *lock(&self.java) = None;
        }
    }

    /// A delivered head whose body `HttpEngine` never reads (a redirect the
    /// policy does not follow): the body ends empty and clean, whatever
    /// its `Content-Length` says.
    pub(crate) fn on_withheld(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.tx.close_withheld();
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

pub(crate) struct PlatformClient {
    options: Arc<ClientOptions>,
    context: Arc<Global<JObject<'static>>>,
    engine: Arc<xfer::ClientEngine>,
}

impl std::fmt::Debug for PlatformClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformClient").finish_non_exhaustive()
    }
}

impl PlatformClient {
    pub(crate) fn new(options: Arc<ClientOptions>) -> Result<Self, NetError> {
        // `java.net.Proxy` speaks plaintext HTTP to the proxy.
        super::require_plaintext_proxy(&options.proxy, "https:// proxies on Android")?;
        let context = runtime::java_vm()?
            .attach_current_thread(|env| {
                let ctx = runtime::app_context(env)?;
                env.new_global_ref(&ctx).map_err(NetError::from)
            })
            .map_err(|_| {
                NetError::Unsupported(
                    "android: no app Context (call net::android::register_runtime, or create the client \
                     in a process with a running Application)",
                )
            })?;
        Ok(Self {
            options,
            context: Arc::new(context),
            engine: Arc::default(),
        })
    }

    pub(crate) fn start(&self, req: Prepared, tx: ChunkSender) -> Result<(), NetError> {
        // Both stacks take Java `String` header values: reject what they
        // cannot carry now, before anything starts.
        xfer::validate_headers(&req.headers)?;
        let native = NativeRequest {
            req,
            options: Arc::clone(&self.options),
            context: Arc::clone(&self.context),
            engine: Arc::clone(&self.engine),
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
