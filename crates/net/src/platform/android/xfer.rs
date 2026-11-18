//! `HttpEngine` `UrlRequest` (DEX shim) → `URL.openConnection` fallback.
//!
//! JNI work for flow control / cancellation runs on one dedicated control
//! thread ([`signal`]), never on the consumer's executor thread.

#![expect(non_snake_case, reason = "JNI native method names")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use jni::objects::{Global, JByteBuffer, JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::{Env, jni_sig, jni_str};

use http::Version;

use super::runtime::lock;
use crate::altsvc;
use crate::error::NetError;
use crate::options::{ClientOptions, NetworkAccess};
use crate::platform::millis;
use crate::policy::{self, ProxyOptions, ProxyUrl};

use super::dex::shim_loader;
use super::runtime::{app_context, clear_exception, java_vm, jerr};
use super::{JavaRefs, NativeRequest, TransferHooks};

/// Read buffer for the `HttpURLConnection` fallback.
const READ_BUF: usize = 32 * 1024;

/// Null `jobject` argument.
static NULL: JObject<'static> = JObject::null();

#[expect(
    deprecated,
    elided_lifetimes_in_paths,
    reason = "jni macro expansion (deprecated std call, elided lifetimes)"
)]
mod bindings {
    use jni::bind_java_type;

    bind_java_type! {
        pub ShimCallback => "org.rustnet.Shim$Callback",
        constructors {
            fn new(ptr: jlong, follow_redirects: jboolean, bodyless: jboolean),
        },
        native_methods {
            static extern fn nOnStatus(ptr: jlong, code: jint),
            static extern fn nOnHeader(ptr: jlong, name: JString, value: JString),
            static extern fn nOnHeadersDone(ptr: jlong, protocol: JString),
            static extern fn nOnBody(ptr: jlong, buf: JObject, len: jint) -> jboolean,
            static extern fn nOnSuccess(ptr: jlong),
            static extern fn nOnFailure(ptr: jlong, message: JString),
        },
    }
}
use bindings::{ShimCallback, ShimCallbackAPI, ShimCallbackNativeInterface};

fn protocol_version(proto: &str) -> Option<Version> {
    match proto {
        "http/1.0" => Some(Version::HTTP_10),
        "http/1.1" => Some(Version::HTTP_11),
        "h2" => Some(Version::HTTP_2),
        p if p.starts_with("h3") || p.starts_with("quic") => Some(Version::HTTP_3),
        _ => None,
    }
}

static ENGINE: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);
static EXECUTOR: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);
static UPLOAD_CLASS: Mutex<Option<Global<JClass<'static>>>> = Mutex::new(None);
/// 0 = unknown, 1 = `HttpEngine` ok, 2 = use `openConnection` only.
static ENGINE_STATE: AtomicU8 = AtomicU8::new(0);

struct Session {
    hooks: Arc<TransferHooks>,
    url: String,
    use_cookies: bool,
}

fn session_ref(ptr: jlong) -> Option<&'static Session> {
    // SAFETY: `ptr` came from `Arc::into_raw` and keeps one strong count until
    // the single terminal nOnSuccess / nOnFailure `reclaim`. HttpEngine
    // serializes callbacks per UrlRequest, so no borrow outlives the reclaim.
    (ptr != 0).then(|| unsafe { &*(ptr as *const Session) })
}

fn reclaim(ptr: jlong) -> Option<Arc<Session>> {
    // SAFETY: exactly one terminal callback (or a failed setup) reclaims the
    // strong count leaked by `Arc::into_raw`.
    (ptr != 0).then(|| unsafe { Arc::from_raw(ptr as *const Session) })
}

impl ShimCallbackNativeInterface for ShimCallbackAPI {
    type Error = jni::errors::Error;

    fn nOnStatus<'l>(
        _: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        code: jint,
    ) -> Result<(), Self::Error> {
        if let Some(s) = session_ref(ptr) {
            s.hooks.on_status(code as u16);
        }
        Ok(())
    }

    fn nOnHeader<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        name: JString<'l>,
        value: JString<'l>,
    ) -> Result<(), Self::Error> {
        if let Some(s) = session_ref(ptr) {
            let n = name.try_to_string(env)?;
            let v = value.try_to_string(env)?;
            if s.use_cookies && n.eq_ignore_ascii_case("set-cookie") {
                store_set_cookie(env, &s.url, &v);
            }
            s.hooks.on_header(&n, &v);
        }
        Ok(())
    }

    fn nOnHeadersDone<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        protocol: JString<'l>,
    ) -> Result<(), Self::Error> {
        if let Some(s) = session_ref(ptr) {
            let version = if protocol.is_null() {
                None
            } else {
                protocol_version(&protocol.try_to_string(env)?)
            };
            s.hooks.on_headers_done(version);
        }
        Ok(())
    }

    fn nOnBody<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        buf: JObject<'l>,
        len: jint,
    ) -> Result<jboolean, Self::Error> {
        let Some(s) = session_ref(ptr) else {
            return Ok(false);
        };
        if len <= 0 {
            return Ok(!s.hooks.is_closed());
        }
        let jbuf = env.cast_local::<JByteBuffer<'_>>(buf)?;
        let addr = env.get_direct_buffer_address(&jbuf)?;
        let cap = env.get_direct_buffer_capacity(&jbuf)?;
        let n = (len as usize).min(cap);
        // SAFETY: `addr` is a live direct buffer with ≥ `n` readable bytes;
        // Java keeps it alive and unmodified until this call returns.
        let slice = unsafe { std::slice::from_raw_parts(addr, n) };
        Ok(s.hooks.on_body(slice))
    }

    fn nOnSuccess<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        if let Some(s) = reclaim(ptr) {
            s.hooks.on_success();
        }
        Ok(())
    }

    fn nOnFailure<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        message: JString<'l>,
    ) -> Result<(), Self::Error> {
        if let Some(s) = reclaim(ptr) {
            let err = if message.is_null() {
                NetError::Cancelled
            } else {
                let msg = message
                    .try_to_string(env)
                    .unwrap_or_else(|_| "request failed".into());
                map_network_message(msg)
            };
            s.hooks.on_failure(err);
        }
        Ok(())
    }
}

/// Flow-control / cancel request for a transfer's JVM objects.
#[derive(Clone, Copy)]
pub(crate) enum Signal {
    Flow,
    Cancel,
}

/// Post `signal` to the single JNI control thread. Reads the *current*
/// pause level when it runs, so serial execution keeps Java in sync.
pub(crate) fn signal(hooks: &Arc<TransferHooks>, signal: Signal) {
    type ControlTx = Sender<(Arc<TransferHooks>, Signal)>;
    static CONTROL: OnceLock<Option<ControlTx>> = OnceLock::new();

    let tx = CONTROL.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(Arc<TransferHooks>, Signal)>();
        thread::Builder::new()
            .name("net-android-ctl".into())
            .spawn(move || {
                let Ok(vm) = java_vm() else {
                    return;
                };
                let _: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                    while let Ok((hooks, signal)) = rx.recv() {
                        apply_signal(env, &hooks, signal);
                    }
                    Ok(())
                });
            })
            .ok()
            .map(|_| tx)
    });
    if let Some(tx) = tx {
        let _ = tx.send((Arc::clone(hooks), signal));
    }
}

fn apply_signal(env: &mut Env<'_>, hooks: &TransferHooks, signal: Signal) {
    let java = lock(&hooks.java);
    let Some(refs) = java.as_ref() else {
        return; // not started yet (start() re-checks) or already finished
    };
    let _ = match signal {
        Signal::Cancel => {
            env.call_method(&refs.request, jni_str!("cancel"), jni_sig!(() -> void), &[])
        }
        Signal::Flow => env.call_method(
            &refs.callback,
            jni_str!("setPaused"),
            jni_sig!((bool) -> void),
            &[JValue::from(hooks.is_paused())],
        ),
    };
    clear_exception(env);
}

type HttpJob = Box<dyn FnOnce() + Send + 'static>;

/// One lazily started worker pool per QoS class, so a Background client's
/// transfers run on low-priority threads and never on a UI-class pool.
/// Workers block in `recv` (no polling, no wakelocks).
fn http_pool(qos: qos::Qos) -> Sender<HttpJob> {
    static POOLS: Mutex<Vec<(qos::Qos, Sender<HttpJob>)>> = Mutex::new(Vec::new());
    let mut pools = lock(&POOLS);
    if let Some((_, tx)) = pools.iter().find(|(q, _)| *q == qos) {
        return tx.clone();
    }
    let tx = {
        let (tx, rx) = mpsc::channel::<HttpJob>();
        let rx = Arc::new(Mutex::new(rx));
        let workers = if qos <= qos::Qos::Utility {
            2
        } else {
            std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 8))
        };
        for i in 0..workers {
            let rx = Arc::clone(&rx);
            let _ = thread::Builder::new()
                .name(format!("net-android-http-{i}"))
                .spawn(move || {
                    // Background → low thread priority (deferrable under Doze).
                    let _ = qos::set_current(qos);
                    loop {
                        let job = lock(&rx).recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                });
        }
        tx
    };
    pools.push((qos, tx.clone()));
    tx
}

/// `HttpEngine` `onFailed` messages → taxonomy (the shim forwards the text).
fn map_network_message(msg: String) -> NetError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("name_not_resolved") || lower.contains("unknownhost") {
        NetError::Dns(msg)
    } else if lower.contains("timed_out") || lower.contains("timeout") {
        NetError::timeout(crate::TimeoutPhase::Idle)
    } else if lower.contains("cert") || lower.contains("ssl") {
        NetError::Tls(msg)
    } else if lower.contains("connection_refused")
        || lower.contains("internet_disconnected")
        || lower.contains("address_unreachable")
    {
        NetError::Connect(msg)
    } else if lower.contains("redirect") {
        NetError::TooManyRedirects
    } else {
        NetError::backend("HttpEngine", 0, msg)
    }
}

pub(crate) fn start(request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError> {
    let _ = java_vm()?;
    http_pool(request.options.network_qos)
        .send(Box::new(move || {
            if hooks.is_closed() {
                return; // cancelled while queued
            }
            let vm = match java_vm() {
                Ok(v) => v,
                Err(e) => {
                    hooks.on_failure(e);
                    return;
                }
            };
            let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                if let Some(e) = network_denied(env, request.options.network_access()) {
                    hooks.on_failure(e);
                    return Ok(());
                }
                apply_traffic_tag(env, request.options.traffic_stats_tag);
                if request.req.use_cookies {
                    ensure_cookie_manager(env);
                }
                if let Err(e) = exchange(env, &request, &hooks) {
                    hooks.on_failure(e);
                }
                Ok(())
            });
            if let Err(e) = r {
                hooks.on_failure(NetError::io(format!("attach: {e}")));
            }
        }))
        .map_err(|_| NetError::io("android http pool stopped"))?;
    Ok(())
}

/// Data-cost policy (`ClientOptions::allows_*`; `HttpEngine` has no knob):
/// `ConnectivityManager`'s Data Saver status (per app, so an exempt app is
/// never constrained) and metered flag, read only for what is denied. Any
/// JNI failure (e.g. no `ACCESS_NETWORK_STATE` for the metered query) = allowed.
fn network_denied(env: &mut Env<'_>, access: NetworkAccess) -> Option<NetError> {
    /// `ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED`.
    const DATA_SAVER_ON: jint = 3;
    if access.all() {
        return None;
    }
    let cm = connectivity_manager(env);
    clear_exception(env);
    let cm = cm.ok().filter(|cm| !cm.is_null())?;
    let denied = if !access.constrained
        && env
            .call_method(
                &cm,
                jni_str!("getRestrictBackgroundStatus"),
                jni_sig!(() -> jint),
                &[],
            )
            .and_then(jni::JValueOwned::i)
            .is_ok_and(|v| v == DATA_SAVER_ON)
    {
        Some("Data Saver is on (allows_constrained = false)")
    } else if !access.expensive
        && env
            .call_method(
                &cm,
                jni_str!("isActiveNetworkMetered"),
                jni_sig!(() -> jboolean),
                &[],
            )
            .and_then(jni::JValueOwned::z)
            .unwrap_or(false)
    {
        Some("network is metered (allows_expensive = false)")
    } else {
        None
    };
    clear_exception(env);
    denied.map(|m| NetError::Connect(m.into()))
}

fn connectivity_manager<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    let ctx = app_context(env)?;
    let name = env.new_string("connectivity")?;
    Ok(env
        .call_method(
            &ctx,
            jni_str!("getSystemService"),
            jni_sig!((java.lang.String) -> java.lang.Object),
            &[JValue::from(&name)],
        )?
        .l()?)
}

fn apply_traffic_tag(env: &mut Env<'_>, tag: Option<i32>) {
    let Some(tag) = tag else {
        return;
    };
    let _ = env.call_static_method(
        jni_str!("android/net/TrafficStats"),
        jni_str!("setThreadStatsTag"),
        jni_sig!((jint) -> void),
        &[JValue::from(tag)],
    );
    clear_exception(env);
}

fn exchange(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
) -> Result<(), NetError> {
    // Per-client custom proxy isn't on the process-wide HttpEngine — use openConnection.
    if matches!(request.options.proxy, ProxyOptions::Custom(_)) {
        return open_connection(env, request, hooks);
    }
    if ENGINE_STATE.load(Ordering::Acquire) == 2 {
        return open_connection(env, request, hooks);
    }
    if try_url_request(env, request, hooks).is_ok() {
        ENGINE_STATE.store(1, Ordering::Release);
        return Ok(());
    }
    clear_exception(env);
    // Sticky fallback until HttpEngine has proven itself at least once.
    if ENGINE_STATE.load(Ordering::Acquire) != 1 {
        ENGINE_STATE.store(2, Ordering::Release);
    }
    open_connection(env, request, hooks)
}

#[expect(clippy::too_many_lines, reason = "one linear JNI builder sequence")]
fn try_url_request(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
) -> Result<(), NetError> {
    let ctx = app_context(env)?;
    let parent = env
        .call_method(
            &ctx,
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()?;

    let loader = shim_loader(env, &parent)?;
    let class_loader = env
        .cast_local::<JClassLoader<'_>>(loader)
        .map_err(|e| jerr(env, e))?;
    let lc = LoaderContext::Loader(&class_loader);
    if ShimCallbackAPI::get(env, &lc).is_err() {
        clear_exception(env);
        ENGINE_STATE.store(2, Ordering::Release);
        return Err(NetError::Unsupported("HttpEngine shim"));
    }
    // Need loader again for Upload class (cast consumed the local).
    let loader = shim_loader(env, &parent)?;

    let engine = match http_engine(env, &ctx, &request.options) {
        Ok(e) => e,
        Err(e) => {
            ENGINE_STATE.store(2, Ordering::Release);
            return Err(e);
        }
    };
    let exec = shared_executor(env)?;

    let session = Arc::new(Session {
        hooks: Arc::clone(hooks),
        url: request.req.url.clone(),
        use_cookies: request.req.use_cookies,
    });
    let ptr = Arc::into_raw(session) as jlong;
    let follow = if request.req.redirects.follows() {
        jni::sys::JNI_TRUE
    } else {
        jni::sys::JNI_FALSE
    } as jboolean;

    let bodyless = jboolean::from(request.req.method == http::Method::HEAD);
    let cb = match ShimCallback::new(env, ptr, follow, bodyless) {
        Ok(c) => c,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };
    let url = env.new_string(&request.req.url)?;

    let builder = match env.call_method(
        &engine,
        jni_str!("newUrlRequestBuilder"),
        jni_sig!(
            (java.lang.String, android.net.http.UrlRequest::Callback, java.util.concurrent.Executor)
                -> android.net.http.UrlRequest::Builder
        ),
        &[
            JValue::from(&url),
            JValue::from(AsRef::<JObject<'_>>::as_ref(&cb)),
            JValue::from(&exec),
        ],
    ) {
        Ok(v) => v.l()?,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };

    let method = env.new_string(request.req.method.as_str())?;
    if let Err(e) = env.call_method(
        &builder,
        jni_str!("setHttpMethod"),
        jni_sig!((java.lang.String) -> android.net.http.UrlRequest::Builder),
        &[JValue::from(&method)],
    ) {
        let _ = reclaim(ptr);
        return Err(jerr(env, e));
    }

    // Like Apple's `networkServiceType`: the engine schedules sockets and
    // HTTP/2 streams by priority (default MEDIUM, left unset).
    if let Some(priority) = request_priority(request.options.network_qos) {
        let _ = env.call_method(
            &builder,
            jni_str!("setPriority"),
            jni_sig!((jint) -> android.net.http.UrlRequest::Builder),
            &[JValue::from(priority)],
        );
        clear_exception(env);
    }

    for (k, v) in &request.req.headers {
        let Ok(v) = v.to_str() else { continue };
        let jk = env.new_string(k.as_str())?;
        let jv = env.new_string(v)?;
        let _ = env.call_method(
            &builder,
            jni_str!("addHeader"),
            jni_sig!(
                (java.lang.String, java.lang.String) -> android.net.http.UrlRequest::Builder
            ),
            &[JValue::from(&jk), JValue::from(&jv)],
        );
        clear_exception(env);
    }
    // HttpEngine does not talk to CookieHandler — bridge the process jar.
    if request.req.use_cookies
        && let Some(cookie) = cookie_header_for(env, &request.req.url)
    {
        let jk = env.new_string("Cookie")?;
        let jv = env.new_string(&cookie)?;
        let _ = env.call_method(
            &builder,
            jni_str!("addHeader"),
            jni_sig!(
                (java.lang.String, java.lang.String) -> android.net.http.UrlRequest::Builder
            ),
            &[JValue::from(&jk), JValue::from(&jv)],
        );
        clear_exception(env);
    }

    if let Some(body) = request.req.body.as_deref() {
        let arr = env.byte_array_from_slice(body)?;
        let cls = upload_class(env, &loader)?;
        let upload = match env.new_object(&cls, jni_sig!(([byte]) -> void), &[JValue::from(&arr)]) {
            Ok(u) => u,
            Err(e) => {
                let _ = reclaim(ptr);
                return Err(jerr(env, e));
            }
        };
        if let Err(e) = env.call_method(
            &builder,
            jni_str!("setUploadDataProvider"),
            jni_sig!(
                (android.net.http.UploadDataProvider, java.util.concurrent.Executor)
                    -> android.net.http.UrlRequest::Builder
            ),
            &[JValue::from(&upload), JValue::from(&exec)],
        ) {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    }

    let req = match env.call_method(
        &builder,
        jni_str!("build"),
        jni_sig!(() -> android.net.http.UrlRequest),
        &[],
    ) {
        Ok(v) => v.l()?,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };

    let refs = env.new_global_ref(&req).and_then(|request| {
        let callback = env.new_global_ref(AsRef::<JObject<'_>>::as_ref(&cb))?;
        Ok(JavaRefs { request, callback })
    });
    match refs {
        Ok(refs) => *lock(&hooks.java) = Some(refs),
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    }
    if hooks.is_paused() {
        let _ = env.call_method(
            AsRef::<JObject<'_>>::as_ref(&cb),
            jni_str!("setPaused"),
            jni_sig!((bool) -> void),
            &[JValue::from(true)],
        );
        clear_exception(env);
    }

    if let Err(e) = env.call_method(&req, jni_str!("start"), jni_sig!(() -> void), &[]) {
        *lock(&hooks.java) = None;
        let _ = reclaim(ptr);
        return Err(jerr(env, e));
    }
    // A cancel that raced with setup found no JavaRefs; honour it now.
    if hooks.is_closed() {
        let _ = env.call_method(&req, jni_str!("cancel"), jni_sig!(() -> void), &[]);
        clear_exception(env);
    }
    // Session lifetime: JNI callbacks via `ptr` until nOnSuccess / nOnFailure.
    Ok(())
}

fn upload_class<'a>(env: &mut Env<'a>, loader: &JObject<'_>) -> Result<JClass<'a>, NetError> {
    {
        let slot = lock(&UPLOAD_CLASS);
        if let Some(ref g) = *slot {
            return Ok(env.new_local_ref(g)?);
        }
    }
    let name = env.new_string("org.rustnet.Shim$Upload")?;
    let cls = env
        .call_method(
            loader,
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&name)],
        )
        .map_err(|e| jerr(env, e))?
        .l()?;
    let cls = env
        .cast_local::<JClass<'_>>(cls)
        .map_err(|e| jerr(env, e))?;
    let global = env.new_global_ref(&cls)?;
    let local = env.new_local_ref(&global)?;
    *lock(&UPLOAD_CLASS) = Some(global);
    Ok(local)
}

/// `UrlRequest.REQUEST_PRIORITY_*` for a client QoS, mirroring Apple's
/// `networkServiceType` (`None` = MEDIUM, the engine default).
fn request_priority(qos: qos::Qos) -> Option<jint> {
    match qos {
        qos::Qos::Background => Some(0), // IDLE
        qos::Qos::UserInitiated | qos::Qos::UserInteractive => Some(4), // HIGHEST
        _ => None,
    }
}

/// The process-wide engine, built from the first sending client's options.
fn http_engine<'a>(
    env: &mut Env<'a>,
    ctx: &JObject<'_>,
    options: &ClientOptions,
) -> Result<JObject<'a>, NetError> {
    let mut g = lock(&ENGINE);
    if let Some(ref global) = *g {
        return Ok(env.new_local_ref(global)?);
    }
    let builder = env
        .new_object(
            jni_str!("android/net/http/HttpEngine$Builder"),
            jni_sig!((android.content.Context) -> void),
            &[JValue::from(ctx)],
        )
        .map_err(|e| jerr(env, e))?;
    enable_quic_migration(env, &builder);
    if options.decompress {
        // Off by default in `HttpEngine`; advertised next to gzip and decoded
        // natively (smaller than gzip on text, as browsers negotiate).
        let _ = env.call_method(
            &builder,
            jni_str!("setEnableBrotli"),
            jni_sig!((bool) -> android.net.http.HttpEngine::Builder),
            &[JValue::from(true)],
        );
        clear_exception(env);
    }
    quic_store(env, &builder, ctx, options);
    let engine = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!(() -> android.net.http.HttpEngine),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()?;
    let global = env.new_global_ref(&engine)?;
    let local = env.new_local_ref(&global)?;
    *g = Some(global);
    Ok(local)
}

/// QUIC + connection migration (Wi-Fi ↔ cellular without a new handshake),
/// best effort: older engines keep their defaults.
fn enable_quic_migration(env: &mut Env<'_>, builder: &JObject<'_>) {
    fn migration<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, jni::errors::Error> {
        let enabled = env
            .get_static_field(
                jni_str!("android/net/http/ConnectionMigrationOptions"),
                jni_str!("MIGRATION_OPTION_ENABLED"),
                jni_sig!(jint),
            )?
            .i()?;
        let b = env.new_object(
            jni_str!("android/net/http/ConnectionMigrationOptions$Builder"),
            jni_sig!(() -> void),
            &[],
        )?;
        for setter in [
            jni_str!("setDefaultNetworkMigration"),
            jni_str!("setPathDegradationMigration"),
        ] {
            env.call_method(
                &b,
                setter,
                jni_sig!((jint) -> android.net.http.ConnectionMigrationOptions::Builder),
                &[JValue::from(enabled)],
            )?;
        }
        env.call_method(
            &b,
            jni_str!("build"),
            jni_sig!(() -> android.net.http.ConnectionMigrationOptions),
            &[],
        )?
        .l()
    }
    let _ = env.call_method(
        builder,
        jni_str!("setEnableQuic"),
        jni_sig!((bool) -> android.net.http.HttpEngine::Builder),
        &[JValue::from(true)],
    );
    clear_exception(env);
    if let Ok(options) = migration(env) {
        let _ = env.call_method(
            builder,
            jni_str!("setConnectionMigrationOptions"),
            jni_sig!(
                (android.net.http.ConnectionMigrationOptions) -> android.net.http.HttpEngine::Builder
            ),
            &[JValue::from(&options)],
        );
    }
    clear_exception(env);
}

/// HTTP/3 knowledge, best effort: `addQuicHint` per `h3_hints` origin, and
/// with `alt_svc_dir` a storage path + `HTTP_CACHE_DISK_NO_HTTP` so Cronet
/// persists QUIC server info / Alt-Svc (no HTTP bodies) across runs.
fn quic_store(
    env: &mut Env<'_>,
    builder: &JObject<'_>,
    ctx: &JObject<'_>,
    options: &ClientOptions,
) {
    /// Advisory `setEnableHttpCache` size; only QUIC / server properties are stored.
    const STORE_BYTES: i64 = 256 * 1024;
    /// `HttpEngine.Builder.HTTP_CACHE_DISK_NO_HTTP`.
    const HTTP_CACHE_DISK_NO_HTTP: jint = 2;
    for uri in altsvc::hint_uris(&options.h3_hints) {
        let (_, Some(host), port) = policy::origin(&uri) else {
            continue;
        };
        let Ok(host) = env.new_string(host) else {
            continue;
        };
        let port = jint::from(port);
        let _ = env.call_method(
            builder,
            jni_str!("addQuicHint"),
            jni_sig!((java.lang.String, jint, jint) -> android.net.http.HttpEngine::Builder),
            &[JValue::from(&host), JValue::from(port), JValue::from(port)],
        );
        clear_exception(env);
    }
    let dir = options
        .alt_svc_dir
        .as_deref()
        .and_then(|d| storage_dir(env, ctx, d));
    clear_exception(env);
    let Some(dir) = dir else { return };
    let Ok(path) = env.new_string(&dir) else {
        return;
    };
    let set = env.call_method(
        builder,
        jni_str!("setStoragePath"),
        jni_sig!((java.lang.String) -> android.net.http.HttpEngine::Builder),
        &[JValue::from(&path)],
    );
    if set.is_ok() {
        let _ = env.call_method(
            builder,
            jni_str!("setEnableHttpCache"),
            jni_sig!((jint, jlong) -> android.net.http.HttpEngine::Builder),
            &[
                JValue::from(HTTP_CACHE_DISK_NO_HTTP),
                JValue::from(STORE_BYTES),
            ],
        );
    }
    clear_exception(env);
}

/// Absolute `dir`, or `dir` under `Context.getCacheDir()`; created (the
/// engine requires an existing directory).
fn storage_dir(env: &mut Env<'_>, ctx: &JObject<'_>, dir: &Path) -> Option<String> {
    let dir = if dir.is_absolute() {
        dir.to_owned()
    } else {
        let cache = env
            .call_method(
                ctx,
                jni_str!("getCacheDir"),
                jni_sig!(() -> java.io.File),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let base = env
            .call_method(
                &cache,
                jni_str!("getAbsolutePath"),
                jni_sig!(() -> java.lang.String),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let base = env.cast_local::<JString<'_>>(base).ok()?;
        PathBuf::from(base.try_to_string(env).ok()?).join(dir)
    };
    std::fs::create_dir_all(&dir).ok()?;
    dir.into_os_string().into_string().ok()
}

fn shared_executor<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    let mut g = lock(&EXECUTOR);
    if let Some(ref global) = *g {
        return Ok(env.new_local_ref(global)?);
    }
    let n = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 16) as i32);
    let exec = env
        .call_static_method(
            jni_str!("java/util/concurrent/Executors"),
            jni_str!("newFixedThreadPool"),
            jni_sig!((jint) -> java.util.concurrent.ExecutorService),
            &[JValue::from(n)],
        )
        .map_err(|e| jerr(env, e))?
        .l()?;
    let global = env.new_global_ref(&exec)?;
    let local = env.new_local_ref(&global)?;
    *g = Some(global);
    Ok(local)
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear JNI request / read sequence"
)]
fn open_connection(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
    // HttpURLConnection reads CookieHandler.getDefault(); park it when cookies are off.
    let _cookie_gate = if request.req.use_cookies {
        ensure_cookie_manager(env);
        None
    } else {
        Some(CookieHandlerGuard::disable(env))
    };

    let url_s = env.new_string(&request.req.url)?;
    let url = env
        .new_object(
            jni_str!("java/net/URL"),
            jni_sig!((java.lang.String) -> void),
            &[JValue::from(&url_s)],
        )
        .map_err(|e| jerr(env, e))?;

    let explicit = match &request.options.proxy {
        ProxyOptions::Custom(c) => c.for_target(&request.req.uri),
        _ => None,
    };
    let conn = match (&request.options.proxy, explicit) {
        (_, Some(proxy_url)) => {
            let proxy = java_http_proxy(env, proxy_url)?;
            env.call_method(
                &url,
                jni_str!("openConnection"),
                jni_sig!((java.net.Proxy) -> java.net.URLConnection),
                &[JValue::from(&proxy)],
            )
        }
        (ProxyOptions::None, _) => {
            let no = env
                .get_static_field(
                    jni_str!("java/net/Proxy"),
                    jni_str!("NO_PROXY"),
                    jni_sig!(java.net.Proxy),
                )
                .map_err(|e| jerr(env, e))?
                .l()?;
            env.call_method(
                &url,
                jni_str!("openConnection"),
                jni_sig!((java.net.Proxy) -> java.net.URLConnection),
                &[JValue::from(&no)],
            )
        }
        _ => env.call_method(
            &url,
            jni_str!("openConnection"),
            jni_sig!(() -> java.net.URLConnection),
            &[],
        ),
    }
    .map_err(|e| jerr(env, e))?
    .l()?;

    let method = env.new_string(request.req.method.as_str())?;
    env.call_method(
        &conn,
        jni_str!("setRequestMethod"),
        jni_sig!((java.lang.String) -> void),
        &[JValue::from(&method)],
    )
    .map_err(|e| jerr(env, e))?;
    env.call_method(
        &conn,
        jni_str!("setDoInput"),
        jni_sig!((bool) -> void),
        &[JValue::from(true)],
    )
    .map_err(|e| jerr(env, e))?;
    env.call_method(
        &conn,
        jni_str!("setInstanceFollowRedirects"),
        jni_sig!((bool) -> void),
        &[JValue::from(request.req.redirects.follows())],
    )
    .map_err(|e| jerr(env, e))?;

    let t = request.req.timeouts;
    for (setter, d) in [
        (jni_str!("setConnectTimeout"), t.connect),
        (jni_str!("setReadTimeout"), t.idle),
    ] {
        if let Some(d) = d {
            let ms = millis(d, i32::MAX as u64) as jint;
            let _ = env.call_method(&conn, setter, jni_sig!((jint) -> void), &[JValue::from(ms)]);
            clear_exception(env);
        }
    }

    for (k, v) in &request.req.headers {
        let Ok(v) = v.to_str() else { continue };
        let jk = env.new_string(k.as_str())?;
        let jv = env.new_string(v)?;
        env.call_method(
            &conn,
            jni_str!("setRequestProperty"),
            jni_sig!((java.lang.String, java.lang.String) -> void),
            &[JValue::from(&jk), JValue::from(&jv)],
        )
        .map_err(|e| jerr(env, e))?;
    }

    if let Some(body) = request.req.body.as_deref() {
        env.call_method(
            &conn,
            jni_str!("setDoOutput"),
            jni_sig!((bool) -> void),
            &[JValue::from(true)],
        )
        .map_err(|e| jerr(env, e))?;
        let arr = env.byte_array_from_slice(body)?;
        let out = env
            .call_method(
                &conn,
                jni_str!("getOutputStream"),
                jni_sig!(() -> java.io.OutputStream),
                &[],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        env.call_method(
            &out,
            jni_str!("write"),
            jni_sig!(([byte]) -> void),
            &[JValue::from(&arr)],
        )
        .map_err(|e| jerr(env, e))?;
        let _ = env.call_method(&out, jni_str!("close"), jni_sig!(() -> void), &[]);
    }

    env.call_method(&conn, jni_str!("connect"), jni_sig!(() -> void), &[])
        .map_err(|e| jerr(env, e))?;

    let code = env
        .call_method(
            &conn,
            jni_str!("getResponseCode"),
            jni_sig!(() -> jint),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .i()?;
    hooks.on_status(code.clamp(0, 999) as u16);

    let mut i = 0i32;
    loop {
        let key = env
            .call_method(
                &conn,
                jni_str!("getHeaderFieldKey"),
                jni_sig!((jint) -> java.lang.String),
                &[JValue::from(i)],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        let val = env
            .call_method(
                &conn,
                jni_str!("getHeaderField"),
                jni_sig!((jint) -> java.lang.String),
                &[JValue::from(i)],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        if key.is_null() && val.is_null() {
            break;
        }
        if !key.is_null() && !val.is_null() {
            let ks = env
                .cast_local::<JString<'_>>(key)
                .map_err(|e| jerr(env, e))?;
            let vs = env
                .cast_local::<JString<'_>>(val)
                .map_err(|e| jerr(env, e))?;
            hooks.on_header(&ks.try_to_string(env)?, &vs.try_to_string(env)?);
        }
        i += 1;
        if i > 512 {
            break;
        }
    }
    hooks.on_headers_done(None);

    let stream = if code >= 400 {
        env.call_method(
            &conn,
            jni_str!("getErrorStream"),
            jni_sig!(() -> java.io.InputStream),
            &[],
        )
        .ok()
        .and_then(|v| v.l().ok())
        .filter(|o| !o.is_null())
        .map(Ok)
        .unwrap_or_else(|| {
            clear_exception(env);
            env.call_method(
                &conn,
                jni_str!("getInputStream"),
                jni_sig!(() -> java.io.InputStream),
                &[],
            )
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(NetError::from)
        })?
    } else {
        env.call_method(
            &conn,
            jni_str!("getInputStream"),
            jni_sig!(() -> java.io.InputStream),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()?
    };

    if !stream.is_null() {
        let jbuf = env.new_byte_array(READ_BUF)?;
        let mut chunk = vec![0i8; READ_BUF];
        // Stops early when the consumer drops the body (checked between reads).
        while hooks.wait_writable() {
            let n = env
                .call_method(
                    &stream,
                    jni_str!("read"),
                    jni_sig!(([byte]) -> jint),
                    &[JValue::from(&jbuf)],
                )
                .map_err(|e| jerr(env, e))?
                .i()?;
            if n <= 0 {
                break;
            }
            let n = (n as usize).min(READ_BUF);
            jbuf.get_region(env, 0, &mut chunk[..n])?;
            // SAFETY: i8 and u8 have identical size / alignment; any bit pattern is valid.
            let bytes = unsafe { std::slice::from_raw_parts(chunk.as_ptr().cast::<u8>(), n) };
            if !hooks.on_body(bytes) {
                break;
            }
        }

        let _ = env.call_method(&stream, jni_str!("close"), jni_sig!(() -> void), &[]);
    }

    let _ = env.call_method(&conn, jni_str!("disconnect"), jni_sig!(() -> void), &[]);
    hooks.on_success();
    Ok(())
}

/// Serializes CookieHandler.setDefault mutations (process-wide).
static COOKIE_HANDLER_LOCK: Mutex<()> = Mutex::new(());
static COOKIE_DISABLE_DEPTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static COOKIE_SAVED: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

/// Install `java.net.CookieManager` as the process `CookieHandler` once.
fn ensure_cookie_manager(env: &mut Env<'_>) {
    let _gate = lock(&COOKIE_HANDLER_LOCK);
    if COOKIE_DISABLE_DEPTH.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        return;
    }
    let existing = env.call_static_method(
        jni_str!("java/net/CookieHandler"),
        jni_str!("getDefault"),
        jni_sig!(() -> java.net.CookieHandler),
        &[],
    );
    if let Ok(v) = existing
        && let Ok(obj) = v.l()
        && !obj.is_null()
    {
        return;
    }
    clear_exception(env);
    let accept = env
        .get_static_field(
            jni_str!("java/net/CookiePolicy"),
            jni_str!("ACCEPT_ORIGINAL_SERVER"),
            jni_sig!(java.net.CookiePolicy),
        )
        .ok()
        .and_then(|v| v.l().ok());
    let Some(accept) = accept else {
        clear_exception(env);
        return;
    };
    let manager = env.new_object(
        jni_str!("java/net/CookieManager"),
        jni_sig!((java.net.CookieStore, java.net.CookiePolicy) -> void),
        &[JValue::Object(&NULL), JValue::from(&accept)],
    );
    let Ok(manager) = manager else {
        clear_exception(env);
        return;
    };
    let _ = env.call_static_method(
        jni_str!("java/net/CookieHandler"),
        jni_str!("setDefault"),
        jni_sig!((java.net.CookieHandler) -> void),
        &[JValue::from(&manager)],
    );
    clear_exception(env);
}

/// Nested cookie-off: only the outermost disable clears/restores `CookieHandler`.
struct CookieHandlerGuard;

impl CookieHandlerGuard {
    fn disable(env: &mut Env<'_>) -> Self {
        let _gate = lock(&COOKIE_HANDLER_LOCK);
        let depth = COOKIE_DISABLE_DEPTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if depth == 0 {
            let previous = env
                .call_static_method(
                    jni_str!("java/net/CookieHandler"),
                    jni_str!("getDefault"),
                    jni_sig!(() -> java.net.CookieHandler),
                    &[],
                )
                .ok()
                .and_then(|v| v.l().ok())
                .filter(|o| !o.is_null())
                .and_then(|o| env.new_global_ref(&o).ok());
            clear_exception(env);
            *lock(&COOKIE_SAVED) = previous;
            let _ = env.call_static_method(
                jni_str!("java/net/CookieHandler"),
                jni_str!("setDefault"),
                jni_sig!((java.net.CookieHandler) -> void),
                &[JValue::Object(&NULL)],
            );
            clear_exception(env);
        }
        Self
    }
}

impl Drop for CookieHandlerGuard {
    fn drop(&mut self) {
        let Ok(vm) = java_vm() else {
            return;
        };
        let _: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
            let _gate = lock(&COOKIE_HANDLER_LOCK);
            let depth = COOKIE_DISABLE_DEPTH.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if depth == 1 {
                let prev = lock(&COOKIE_SAVED).take();
                match prev {
                    Some(g) => {
                        let _ = env.call_static_method(
                            jni_str!("java/net/CookieHandler"),
                            jni_str!("setDefault"),
                            jni_sig!((java.net.CookieHandler) -> void),
                            &[JValue::from(g.as_ref())],
                        );
                    }
                    None => {
                        let _ = env.call_static_method(
                            jni_str!("java/net/CookieHandler"),
                            jni_str!("setDefault"),
                            jni_sig!((java.net.CookieHandler) -> void),
                            &[JValue::Object(&NULL)],
                        );
                    }
                }
                clear_exception(env);
            }
            Ok(())
        });
    }
}

fn cookie_store<'a>(env: &mut Env<'a>) -> Option<JObject<'a>> {
    let handler = env
        .call_static_method(
            jni_str!("java/net/CookieHandler"),
            jni_str!("getDefault"),
            jni_sig!(() -> java.net.CookieHandler),
            &[],
        )
        .ok()?
        .l()
        .ok()?;
    if handler.is_null() {
        return None;
    }
    // CookieManager.getCookieStore()
    let store = env
        .call_method(
            &handler,
            jni_str!("getCookieStore"),
            jni_sig!(() -> java.net.CookieStore),
            &[],
        )
        .ok()?
        .l()
        .ok()?;
    clear_exception(env);
    if store.is_null() { None } else { Some(store) }
}

fn cookie_header_for(env: &mut Env<'_>, url: &str) -> Option<String> {
    let store = cookie_store(env)?;
    let url = env.new_string(url).ok()?;
    let uri = env
        .call_static_method(
            jni_str!("java/net/URI"),
            jni_str!("create"),
            jni_sig!((java.lang.String) -> java.net.URI),
            &[JValue::from(&url)],
        )
        .ok()?
        .l()
        .ok()?;
    clear_exception(env);
    let list = env
        .call_method(
            &store,
            jni_str!("get"),
            jni_sig!((java.net.URI) -> java.util.List),
            &[JValue::from(&uri)],
        )
        .ok()?
        .l()
        .ok()?;
    clear_exception(env);
    if list.is_null() {
        return None;
    }
    let size = env
        .call_method(&list, jni_str!("size"), jni_sig!(() -> jint), &[])
        .ok()?
        .i()
        .ok()?;
    if size <= 0 {
        return None;
    }
    let mut parts = Vec::new();
    for i in 0..size {
        let cookie = env
            .call_method(
                &list,
                jni_str!("get"),
                jni_sig!((jint) -> java.lang.Object),
                &[JValue::from(i)],
            )
            .ok()?
            .l()
            .ok()?;
        if cookie.is_null() {
            continue;
        }
        let name = env
            .call_method(
                &cookie,
                jni_str!("getName"),
                jni_sig!(() -> java.lang.String),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        let value = env
            .call_method(
                &cookie,
                jni_str!("getValue"),
                jni_sig!(() -> java.lang.String),
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        if name.is_null() || value.is_null() {
            continue;
        }
        let ns = env.cast_local::<JString<'_>>(name).ok()?;
        let vs = env.cast_local::<JString<'_>>(value).ok()?;
        let n = ns.try_to_string(env).ok()?;
        let v = vs.try_to_string(env).ok()?;
        parts.push(format!("{n}={v}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn store_set_cookie(env: &mut Env<'_>, url: &str, set_cookie: &str) {
    let Some(store) = cookie_store(env) else {
        return;
    };
    let Ok(url_j) = env.new_string(url) else {
        return;
    };
    let Ok(uri) = env
        .call_static_method(
            jni_str!("java/net/URI"),
            jni_str!("create"),
            jni_sig!((java.lang.String) -> java.net.URI),
            &[JValue::from(&url_j)],
        )
        .and_then(jni::JValueOwned::l)
    else {
        clear_exception(env);
        return;
    };
    let Ok(header) = env.new_string(set_cookie) else {
        return;
    };
    let Ok(list) = env.call_static_method(
        jni_str!("java/net/HttpCookie"),
        jni_str!("parse"),
        jni_sig!((java.lang.String) -> java.util.List),
        &[JValue::from(&header)],
    ) else {
        clear_exception(env);
        return;
    };
    let Ok(list) = list.l() else {
        return;
    };
    let Ok(size) = env
        .call_method(&list, jni_str!("size"), jni_sig!(() -> jint), &[])
        .and_then(jni::JValueOwned::i)
    else {
        clear_exception(env);
        return;
    };
    for i in 0..size {
        let Ok(cookie) = env
            .call_method(
                &list,
                jni_str!("get"),
                jni_sig!((jint) -> java.lang.Object),
                &[JValue::from(i)],
            )
            .and_then(jni::JValueOwned::l)
        else {
            clear_exception(env);
            continue;
        };
        if cookie.is_null() {
            continue;
        }
        let _ = env.call_method(
            &store,
            jni_str!("add"),
            jni_sig!((java.net.URI, java.net.HttpCookie) -> void),
            &[JValue::from(&uri), JValue::from(&cookie)],
        );
        clear_exception(env);
    }
}

fn java_http_proxy<'a>(env: &mut Env<'a>, proxy: &ProxyUrl) -> Result<JObject<'a>, NetError> {
    let host_j = env.new_string(&*proxy.host)?;
    let port = jint::from(proxy.port);
    let addr = env
        .new_object(
            jni_str!("java/net/InetSocketAddress"),
            jni_sig!((java.lang.String, jint) -> void),
            &[JValue::from(&host_j), JValue::from(port)],
        )
        .map_err(|e| jerr(env, e))?;
    let ty = env
        .get_static_field(
            jni_str!("java/net/Proxy$Type"),
            jni_str!("HTTP"),
            jni_sig!(java.net.Proxy::Type),
        )
        .map_err(|e| jerr(env, e))?
        .l()?;
    env.new_object(
        jni_str!("java/net/Proxy"),
        jni_sig!((java.net.Proxy::Type, java.net.SocketAddress) -> void),
        &[JValue::from(&ty), JValue::from(&addr)],
    )
    .map_err(|e| jerr(env, e))
}
