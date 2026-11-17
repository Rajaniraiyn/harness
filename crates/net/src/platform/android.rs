//! Android networking.
//!
//! - **Default (JNI):** framework APIs after [`register_runtime`]. Host code
//!   registers a [`RequestDriver`] (or uses the built-in JNI hook table) that
//!   drives [`TransferHooks`] from the JVM side.
//! - **Feature `android-cronet`:** native Cronet after [`register_cronet_engine`].
//!   The Cronet driver builds a UrlRequest-shaped start call; byte/header
//!   callbacks land on the same [`TransferHooks`].
//!
//! Until a driver + runtime (or Cronet engine) is registered, [`PlatformClient::send`]
//! returns [`NetError::Unsupported`].

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};

use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, ProxyOptions};
use crate::reactor::{BodyStream, ChunkSender, Pressure, StreamLimits};
use crate::request::Request;
use crate::response::{HttpVersion, Response};
use crate::util::{
    append_header_line, complete_meta, fail_meta_and_body, lock, request_body, status_or_500,
    Oneshot, OneshotSender, ResponseMeta,
};
use crate::ws::WsConnection;

pub type JavaVmPtr = *mut core::ffi::c_void;
pub type ContextObj = *mut core::ffi::c_void;
pub type CronetEnginePtr = *mut core::ffi::c_void;

static JAVA_VM: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(core::ptr::null_mut());
static CONTEXT: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(core::ptr::null_mut());
static CRONET: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(core::ptr::null_mut());
static INIT: Mutex<()> = Mutex::new(());
static DRIVER: OnceLock<Mutex<Option<Arc<dyn RequestDriver>>>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn next_transfer_id() -> NonZeroU64 {
    loop {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        if let Some(nz) = NonZeroU64::new(id) {
            return nz;
        }
    }
}

fn driver_slot() -> &'static Mutex<Option<Arc<dyn RequestDriver>>> {
    DRIVER.get_or_init(|| Mutex::new(None))
}

/// Register process `JavaVM` + application `Context` (global ref). Call once before `Client`.
pub fn register_runtime(vm: JavaVmPtr, context: ContextObj) -> Result<(), NetError> {
    if vm.is_null() || context.is_null() {
        return Err(NetError::Invalid(
            "android runtime requires non-null JavaVM and Context".into(),
        ));
    }
    let _g = lock(&INIT);
    JAVA_VM.store(vm, Ordering::Release);
    CONTEXT.store(context, Ordering::Release);
    Ok(())
}

pub fn register_cronet_engine(engine: CronetEnginePtr) -> Result<(), NetError> {
    if engine.is_null() {
        return Err(NetError::Invalid("cronet engine is null".into()));
    }
    let _g = lock(&INIT);
    CRONET.store(engine, Ordering::Release);
    Ok(())
}

/// Install the host-side request starter (JNI HttpURLConnection or Cronet glue).
pub fn register_request_driver(driver: Arc<dyn RequestDriver>) {
    *lock(driver_slot()) = Some(driver);
}

pub fn clear_runtime() {
    let _g = lock(&INIT);
    JAVA_VM.store(core::ptr::null_mut(), Ordering::Release);
    CONTEXT.store(core::ptr::null_mut(), Ordering::Release);
    CRONET.store(core::ptr::null_mut(), Ordering::Release);
    *lock(driver_slot()) = None;
}

#[inline]
pub fn java_vm() -> Option<JavaVmPtr> {
    let p = JAVA_VM.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}

#[inline]
pub fn context() -> Option<ContextObj> {
    let p = CONTEXT.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}

#[inline]
pub fn cronet_engine() -> Option<CronetEnginePtr> {
    let p = CRONET.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}

/// Portable request snapshot handed to JNI / Cronet glue (no live Rust borrows).
#[derive(Debug, Clone)]
pub struct NativeRequest {
    pub id: NonZeroU64,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Bytes>,
    pub follow_redirects: bool,
    pub timeout_ms: Option<u64>,
    pub insecure_skip_verify: bool,
    pub traffic_stats_tag: Option<i32>,
    pub http_version: HttpVersionPref,
    pub proxy: ProxyOptions,
}

impl NativeRequest {
    fn from_parts(
        id: NonZeroU64,
        req: &Request,
        options: &ClientOptions,
        traffic_tag: Option<i32>,
    ) -> Self {
        let headers = req
            .headers
            .iter()
            .filter_map(|(n, v)| v.to_str().ok().map(|v| (n.as_str().to_string(), v.to_string())))
            .collect();
        Self {
            id,
            method: req.method.as_str().to_string(),
            url: req.url.clone(),
            headers,
            body: request_body(req).cloned(),
            follow_redirects: req.options.follow_redirects && options.follow_redirects,
            timeout_ms: req
                .options
                .timeout
                .or(options.request_timeout)
                .map(|d| d.as_millis() as u64),
            insecure_skip_verify: options.insecure_skip_verify,
            traffic_stats_tag: traffic_tag,
            http_version: options.http_version,
            proxy: options.proxy.clone(),
        }
    }
}

/// Callbacks the host driver invokes as the OS stack progresses.
pub struct TransferHooks {
    id: NonZeroU64,
    body_tx: ChunkSender,
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    headers: Mutex<HeaderMap>,
    status: Mutex<Option<StatusCode>>,
    meta_sent: AtomicBool,
    finished: AtomicBool,
    paused: AtomicBool,
}

impl TransferHooks {
    fn new(
        id: NonZeroU64,
        body_tx: ChunkSender,
        meta_tx: OneshotSender<ResponseMeta>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            body_tx,
            meta_tx: Mutex::new(Some(meta_tx)),
            headers: Mutex::new(HeaderMap::new()),
            status: Mutex::new(None),
            meta_sent: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        })
    }

    #[inline]
    pub fn id(&self) -> NonZeroU64 {
        self.id
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Status line / code from the host stack.
    pub fn on_status(&self, code: u16) {
        *lock(&self.status) = Some(status_or_500(code));
    }

    /// One `Name: value` header line (or raw name/value).
    pub fn on_header_line(&self, line: &str) {
        append_header_line(&mut lock(&self.headers), line);
    }

    pub fn on_header(&self, name: &str, value: &str) {
        append_header_line(&mut lock(&self.headers), &format!("{name}: {value}"));
    }

    /// Headers finished — completes the response future if not already done.
    pub fn on_headers_done(&self) {
        self.emit_meta();
    }

    pub fn on_body_chunk(&self, chunk: Bytes) {
        if self.finished.load(Ordering::Acquire) {
            return;
        }
        self.emit_meta();
        self.body_tx.push(chunk);
    }

    pub fn on_body_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.on_body_chunk(Bytes::copy_from_slice(bytes));
    }

    pub fn on_success(&self) {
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

    pub fn on_failure(&self, err: NetError) {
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
        complete_meta(
            &self.meta_tx,
            Ok((status, headers, HttpVersion::Unknown)),
        );
    }
}

/// Host-provided starter — JNI or Cronet glue implements this.
pub trait RequestDriver: Send + Sync {
    /// Begin the OS request. Return `Ok(())` once callbacks will follow on `hooks`.
    fn start(&self, request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError>;

    /// Optional: cancel an in-flight transfer by id.
    fn cancel(&self, _id: NonZeroU64) {}
}

/// Default Cronet-shaped driver: validates engine registration, then reports
/// that UrlRequest callbacks still need host wiring (hooks are ready).
pub struct CronetDriver;

impl RequestDriver for CronetDriver {
    fn start(&self, request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError> {
        let Some(engine) = cronet_engine() else {
            return Err(NetError::Unsupported(
                "android/cronet (call register_cronet_engine)",
            ));
        };
        // Engine pointer is available for the host JNI/C++ bridge to build
        // `UrlRequest.Builder` — we do not call into Cronet from pure Rust here.
        let _ = (engine, &request.method, request.http_version);
        let _ = Method::from_bytes(request.method.as_bytes());
        hooks.on_failure(NetError::Unsupported(
            "android/cronet (UrlRequest.Callback host bridge not linked)",
        ));
        Ok(())
    }
}

/// Default JNI-shaped driver: requires `register_runtime`, then expects the
/// host to have replaced this via [`register_request_driver`].
pub struct JniDriver;

impl RequestDriver for JniDriver {
    fn start(&self, request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError> {
        if java_vm().is_none() || context().is_none() {
            return Err(NetError::Unsupported(
                "android/jni (call register_runtime with JavaVM + Context)",
            ));
        }
        let _ = (
            request.id,
            request.insecure_skip_verify,
            request.traffic_stats_tag,
            &request.proxy,
        );
        hooks.on_failure(NetError::Unsupported(
            "android/jni (HttpURLConnection host bridge not linked — register_request_driver)",
        ));
        Ok(())
    }
}

pub struct PlatformClient {
    limits: StreamLimits,
    options: ClientOptions,
    traffic_tag: Option<i32>,
}

impl PlatformClient {
    pub fn new(options: &ClientOptions) -> Result<Self, NetError> {
        Ok(Self {
            limits: StreamLimits::from(options),
            options: options.clone(),
            traffic_tag: options.traffic_stats_tag,
        })
    }

    pub async fn send(&self, req: Request) -> Result<Response, NetError> {
        let (body_tx, body_rx) = BodyStream::pair_with(self.limits);
        let (meta_tx, meta_rx) = Oneshot::channel();

        let id = next_transfer_id();
        let hooks = TransferHooks::new(id, body_tx.clone(), meta_tx);
        let native = NativeRequest::from_parts(id, &req, &self.options, self.traffic_tag);

        BodyStream::set_pressure_hook_on_sender(&body_tx, {
            let hooks = Arc::clone(&hooks);
            move |p| match p {
                Pressure::High => hooks.paused.store(true, Ordering::Release),
                Pressure::Low => hooks.paused.store(false, Ordering::Release),
            }
        });

        let driver = lock(driver_slot()).clone().unwrap_or_else(|| {
            if cfg!(feature = "android-cronet") {
                Arc::new(CronetDriver) as Arc<dyn RequestDriver>
            } else {
                Arc::new(JniDriver) as Arc<dyn RequestDriver>
            }
        });

        driver.start(native, Arc::clone(&hooks))?;

        let (status, headers, version) = meta_rx.await?;
        Ok(Response {
            status,
            headers,
            version,
            body: body_rx,
        })
    }

    pub async fn connect_ws(&self, _req: Request) -> Result<WsConnection, NetError> {
        if java_vm().is_none() {
            return Err(NetError::Unsupported(
                "android/ws (call register_runtime first)",
            ));
        }
        Err(NetError::Unsupported("android/ws (not yet wired)"))
    }
}

pub(crate) type PlatformWebSocket = super::UnsupportedWebSocket;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reactor::StreamLimits;
    use futures_util::StreamExt;
    use http::HeaderMap;

    #[test]
    fn hooks_deliver_meta_and_body() {
        let (body_tx, mut body_rx) = BodyStream::pair_with(StreamLimits::default());
        let (meta_tx, meta_rx) = Oneshot::channel();
        let hooks = TransferHooks::new(NonZeroU64::new(1).unwrap(), body_tx, meta_tx);

        hooks.on_status(200);
        hooks.on_header("content-type", "text/plain");
        hooks.on_headers_done();
        hooks.on_body_bytes(b"hi");
        hooks.on_success();

        let (status, headers, _) = pollster::block_on(meta_rx).expect("meta");
        assert_eq!(status, StatusCode::OK);
        assert!(headers.contains_key("content-type"));

        let chunk = pollster::block_on(body_rx.next()).expect("chunk").expect("ok");
        assert_eq!(&chunk[..], b"hi");
        assert!(pollster::block_on(body_rx.next()).is_none());
    }

    #[test]
    fn native_request_snapshot() {
        let opts = ClientOptions {
            insecure_skip_verify: true,
            traffic_stats_tag: Some(7),
            ..ClientOptions::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-a", "1".parse().unwrap());
        let req = Request {
            method: Method::POST,
            url: "https://example.com/x".into(),
            headers,
            body: Some(Bytes::from_static(b"{}")),
            options: crate::request::RequestOptions::default(),
        };
        let native =
            NativeRequest::from_parts(NonZeroU64::new(42).unwrap(), &req, &opts, opts.traffic_stats_tag);
        assert_eq!(native.id.get(), 42);
        assert_eq!(native.method, "POST");
        assert!(native.insecure_skip_verify);
        assert_eq!(native.traffic_stats_tag, Some(7));
        assert_eq!(native.body.as_deref(), Some(&b"{}"[..]));
    }
}
