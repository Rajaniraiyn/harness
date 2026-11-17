//! Android HTTP: HttpEngine `UrlRequest` via a tiny DEX shim, falling back to
//! `HttpURLConnection` when HttpEngine is unavailable (pre-API 34 / custom proxy).
//!
//! WebSocket is not available: the platform ships no WebSocket client.

mod dex;
mod runtime;
mod xfer;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use bytes::Bytes;
use http::HeaderMap;
use jni::objects::{Global, JObject};

use crate::error::NetError;
use crate::options::{ClientOptions, ProxyOptions};
use crate::reactor::{BodyControl, BodyStream, ChunkSender, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, lock, request_body, status_or_500, try_append_header,
};
use crate::ws::{WsConnection, WsMessage};

pub use runtime::{clear_runtime, register_runtime};

/// Owned request snapshot for the worker / JNI callbacks.
pub(crate) struct NativeRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Bytes>,
    pub follow_redirects: bool,
    pub use_cookies: bool,
    pub timeout_ms: Option<u64>,
    pub proxy: ProxyOptions,
    pub traffic_stats_tag: Option<i32>,
}

impl NativeRequest {
    fn from_parts(req: &Request, options: &ClientOptions) -> Result<Self, NetError> {
        let headers = req
            .headers
            .iter()
            .map(|(n, v)| {
                v.to_str()
                    .map(|v| (n.as_str().to_owned(), v.to_owned()))
                    .map_err(|_| NetError::Invalid(format!("non-ASCII value for header {n}")))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            method: req.method.as_str().to_owned(),
            url: req.url.clone(),
            headers,
            body: request_body(req).cloned(),
            follow_redirects: req.options.follow_redirects,
            use_cookies: req.options.use_cookies,
            timeout_ms: req.options.timeout.map(|d| d.as_millis() as u64),
            proxy: options.proxy.clone(),
            traffic_stats_tag: options.platform.traffic_stats_tag,
        })
    }
}

/// Live HttpEngine objects of a transfer (for cancel / flow control).
pub(crate) struct JavaRefs {
    pub request: Global<JObject<'static>>,
    pub callback: Global<JObject<'static>>,
}

pub(crate) struct TransferHooks {
    tx: ChunkSender,
    meta: Mutex<Option<OneshotSender<ResponseMeta>>>,
    head: Mutex<(Option<u16>, HeaderMap)>,
    finished: AtomicBool,
    /// Wakes the blocking `HttpURLConnection` reader on resume / cancel.
    gate: (Mutex<()>, Condvar),
    pub(crate) java: Mutex<Option<JavaRefs>>,
}

impl TransferHooks {
    fn new(tx: ChunkSender, meta: OneshotSender<ResponseMeta>) -> Arc<Self> {
        let hooks = Arc::new(Self {
            tx,
            meta: Mutex::new(Some(meta)),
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
            g = self.gate.1.wait(g).unwrap_or_else(|e| e.into_inner());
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
        try_append_header(&mut lock(&self.head).1, name, value);
    }

    pub(crate) fn on_headers_done(&self, version: HttpVersion) {
        let Some(meta) = lock(&self.meta).take() else {
            return;
        };
        let (status, headers) = {
            let mut head = lock(&self.head);
            (head.0.take(), std::mem::take(&mut head.1))
        };
        let status = status_or_500(status.unwrap_or(500));
        meta.complete(Ok((status, headers, version)));
    }

    /// Returns `false` when the consumer no longer wants data.
    pub(crate) fn on_body(&self, bytes: &[u8]) -> bool {
        if self.finished.load(Ordering::Acquire) {
            return false;
        }
        self.on_headers_done(HttpVersion::Unknown);
        self.tx.push_slice(bytes);
        !self.tx.is_closed()
    }

    pub(crate) fn on_success(&self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.on_headers_done(HttpVersion::Unknown);
            self.tx.close();
            *lock(&self.java) = None;
        }
    }

    pub(crate) fn on_failure(&self, err: NetError) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            if let Some(meta) = lock(&self.meta).take() {
                meta.complete(Err(err.clone()));
            }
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

pub struct PlatformClient {
    limits: StreamLimits,
    options: ClientOptions,
}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        xfer::note_pool_qos(options.network_qos);
        Ok(Self {
            limits: StreamLimits::from(options),
            options: options.clone(),
        })
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let native = NativeRequest::from_parts(&req, &self.options)?;
        let (tx, body) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();
        let hooks = TransferHooks::new(tx, meta_tx);
        xfer::start(native, hooks)?;
        // `body` lives in this future: dropping it cancels the transfer.
        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body,
        })
    }

    pub async fn connect_ws(&self, _req: Request) -> Result<WsConnection, NetError> {
        Err(NetError::Unsupported(
            "websocket on Android (the platform has no WebSocket client)",
        ))
    }
}

/// Uninhabited: Android has no OS WebSocket client.
pub enum PlatformWebSocket {}

impl PlatformWebSocket {
    pub async fn send(&self, _message: WsMessage) -> Result<(), NetError> {
        match *self {}
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        match *self {}
    }

    pub async fn close(&self, _code: u16, _reason: &str) -> Result<(), NetError> {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::Method;

    #[test]
    fn native_request_snapshot() {
        let opts = ClientOptions::default();
        let req = Request::new(Method::POST, "https://example.com/x")
            .header("x-a", "1")
            .body(Bytes::from_static(b"{}"));
        let native = NativeRequest::from_parts(&req, &opts).unwrap();
        assert_eq!(native.method, "POST");
        assert_eq!(native.body.as_deref(), Some(&b"{}"[..]));
    }
}
