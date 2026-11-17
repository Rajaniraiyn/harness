//! Android HTTP: HttpEngine UrlRequest via tiny Shim DEX; `openConnection` fallback.

mod dex;
mod runtime;
mod xfer;

#[cfg(feature = "android-dataplane")]
mod dataplane;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use jni::objects::{Global, JObject};

use crate::buffer::BufferPool;
use crate::error::NetError;
use crate::options::{ClientOptions, ProxyOptions};
use crate::reactor::{BodyStream, ChunkSender, Pressure, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, complete_meta, fail_meta_and_body, lock, request_body,
    status_or_500, try_append_header,
};
use crate::ws::WsConnection;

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
    fn from_parts(req: &Request, options: &ClientOptions) -> Self {
        let headers = req
            .headers
            .iter()
            .filter_map(|(n, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (n.as_str().to_string(), v.to_string()))
            })
            .collect();
        Self {
            method: req.method.as_str().to_string(),
            url: req.url.clone(),
            headers,
            body: request_body(req).cloned(),
            follow_redirects: req.options.follow_redirects,
            use_cookies: req.options.use_cookies,
            timeout_ms: req
                .options
                .timeout
                .or(options.request_timeout)
                .map(|d| d.as_millis() as u64),
            proxy: options.proxy.clone(),
            traffic_stats_tag: options.traffic_stats_tag,
        }
    }
}

pub(crate) struct TransferHooks {
    body_tx: ChunkSender,
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    headers: Mutex<HeaderMap>,
    status: Mutex<Option<StatusCode>>,
    meta_sent: AtomicBool,
    finished: AtomicBool,
    paused: AtomicBool,
    pause_mu: Mutex<()>,
    pause_cv: Condvar,
    /// Live UrlRequest for pause/resume (HttpEngine path).
    pub(crate) url_request: Mutex<Option<Global<JObject<'static>>>>,
    pub(crate) pool: BufferPool,
}

impl TransferHooks {
    fn new(
        body_tx: ChunkSender,
        meta_tx: OneshotSender<ResponseMeta>,
        pool: BufferPool,
    ) -> Arc<Self> {
        Arc::new(Self {
            body_tx,
            meta_tx: Mutex::new(Some(meta_tx)),
            headers: Mutex::new(HeaderMap::new()),
            status: Mutex::new(None),
            meta_sent: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pause_mu: Mutex::new(()),
            pause_cv: Condvar::new(),
            url_request: Mutex::new(None),
            pool,
        })
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if paused {
            xfer::pause_url_request(self);
        } else {
            xfer::resume_url_request(self);
            let _g = lock(&self.pause_mu);
            self.pause_cv.notify_all();
        }
    }

    pub(crate) fn wait_if_paused(&self) {
        let mut g = lock(&self.pause_mu);
        while self.paused.load(Ordering::Acquire) {
            g = self.pause_cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(crate) fn on_status(&self, code: u16) {
        *lock(&self.status) = Some(status_or_500(code));
    }

    pub(crate) fn on_header(&self, name: &str, value: &str) {
        try_append_header(&mut lock(&self.headers), name, value);
    }

    pub(crate) fn on_headers_done(&self) {
        self.emit_meta();
    }

    pub(crate) fn on_body_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() || self.finished.load(Ordering::Acquire) {
            return;
        }
        self.emit_meta();
        self.body_tx.push(self.pool.copy_from(bytes));
    }

    /// Prefer in-place pooled freeze when the caller already filled a slab.
    pub(crate) fn on_body_buf(&self, buf: crate::buffer::PooledBuf, len: usize) {
        if len == 0 || self.finished.load(Ordering::Acquire) {
            return;
        }
        self.emit_meta();
        self.body_tx.push(buf.freeze(len));
    }

    pub(crate) fn on_success(&self) {
        if self
            .finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.emit_meta();
        self.body_tx.close();
    }

    pub(crate) fn on_failure(&self, err: NetError) {
        if self
            .finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        fail_meta_and_body(&self.meta_tx, &self.body_tx, err);
    }

    fn emit_meta(&self) {
        if self
            .meta_sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let status = lock(&self.status).unwrap_or(StatusCode::OK);
        let headers = lock(&self.headers).clone();
        complete_meta(&self.meta_tx, Ok((status, headers, HttpVersion::Unknown)));
    }
}

pub struct PlatformClient {
    limits: StreamLimits,
    options: ClientOptions,
    pool: BufferPool,
}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        xfer::note_pool_qos(options.network_qos);
        Ok(Self {
            limits: StreamLimits::from(options),
            options: options.clone(),
            pool: BufferPool::with_capacity(4),
        })
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        #[cfg(feature = "android-dataplane")]
        {
            match dataplane::try_send(req.clone(), &self.options, self.limits, self.pool.clone())
                .await
            {
                Ok(Some(resp)) => return Ok(resp),
                Ok(None) => {}
                // Dataplane soft-fail → HttpEngine keeps H3/WS/SSE available.
                Err(_) => {}
            }
        }

        let (body_tx, body_rx) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();
        let hooks = TransferHooks::new(body_tx.clone(), meta_tx, self.pool.clone());
        let native = NativeRequest::from_parts(&req, &self.options);

        BodyStream::set_pressure_hook_on_sender(&body_tx, {
            let hooks = Arc::clone(&hooks);
            move |p| match p {
                Pressure::High => hooks.set_paused(true),
                Pressure::Low => hooks.set_paused(false),
            }
        });

        xfer::start(native, hooks)?;
        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body: body_rx,
        })
    }

    pub async fn connect_ws(&self, req: Request) -> Result<WsConnection, NetError> {
        xfer::connect_ws(req, self.options.traffic_stats_tag).await
    }
}

pub(crate) use xfer::PlatformWebSocket;

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use http::Method;

    #[test]
    fn hooks_deliver_meta_and_body() {
        let (body_tx, mut body_rx) = BodyStream::pair_with(StreamLimits::default());
        let (meta_tx, meta_rx) = Oneshot::channel();
        let hooks = TransferHooks::new(body_tx, meta_tx, BufferPool::default());
        hooks.on_status(200);
        hooks.on_header("content-type", "text/plain");
        hooks.on_headers_done();
        hooks.on_body_bytes(b"hi");
        hooks.on_success();
        let (status, headers, _) = rt::run(meta_rx).expect("meta");
        assert_eq!(status, StatusCode::OK);
        assert!(headers.contains_key("content-type"));
        let chunk = rt::run(body_rx.next()).expect("chunk").expect("ok");
        assert_eq!(&chunk[..], b"hi");
        assert!(rt::run(body_rx.next()).is_none());
    }

    #[test]
    fn native_request_snapshot() {
        let opts = ClientOptions::default();
        let mut headers = HeaderMap::new();
        headers.insert("x-a", "1".parse().unwrap());
        let req = Request {
            method: Method::POST,
            url: "https://example.com/x".into(),
            headers,
            body: Some(Bytes::from_static(b"{}")),
            options: crate::request::RequestOptions::default(),
        };
        let native = NativeRequest::from_parts(&req, &opts);
        assert_eq!(native.method, "POST");
        assert_eq!(native.body.as_deref(), Some(&b"{}"[..]));
    }
}
