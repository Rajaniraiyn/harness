//! HttpEngine UrlRequest (DEX shim) → `URL.openConnection` fallback.

#![allow(non_snake_case)]

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use jni::objects::{Global, JByteBuffer, JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::{Env, bind_java_type, jni_sig, jni_str};

use bytes::Bytes;
use lease::ArcCtx;
use qos::BuilderExt;

use crate::buffer::CHUNK_SIZE;
use crate::error::NetError;
use crate::options::ProxyOptions;
use crate::request::Request;
use crate::util::{Oneshot, lock};
use crate::ws::{WsConnection, WsMessage};

use super::dex::shim_loader;
use super::runtime::{app_context, clear_exception, java_vm, jerr};
use super::{NativeRequest, TransferHooks};

bind_java_type! {
    pub ShimCallback => "org.rustnet.Shim$Callback",
    constructors {
        fn new(ptr: jlong, follow_redirects: jboolean),
    },
    native_methods {
        static extern fn nOnStatus(ptr: jlong, code: jint),
        static extern fn nOnHeader(ptr: jlong, name: JString, value: JString),
        static extern fn nOnHeadersDone(ptr: jlong),
        static extern fn nOnBody(ptr: jlong, buf: JObject, len: jint),
        static extern fn nOnSuccess(ptr: jlong),
        static extern fn nOnFailure(ptr: jlong, message: JString),
    },
}

static ENGINE: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);
static EXECUTOR: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);
static UPLOAD_CLASS: Mutex<Option<Global<JClass<'static>>>> = Mutex::new(None);
/// 0 = unknown, 1 = HttpEngine ok, 2 = use openConnection only.
static ENGINE_STATE: AtomicU8 = AtomicU8::new(0);

struct Session {
    hooks: Arc<TransferHooks>,
    url: String,
    use_cookies: bool,
}

fn session_ref(ptr: jlong) -> Option<&'static Session> {
    // SAFETY: `ptr` is ArcCtx::leak until a terminal nOnSuccess/nOnFailure reclaim.
    // HttpEngine serializes callbacks per UrlRequest, so this borrow is exclusive vs reclaim.
    (ptr != 0).then(|| unsafe { ArcCtx::as_ref(ptr as *const Session) })
}

fn reclaim(ptr: jlong) -> Option<Arc<Session>> {
    // SAFETY: exactly one terminal callback reclaims; redirect-deny only cancels → onCanceled.
    (ptr != 0).then(|| unsafe { ArcCtx::from_raw(ptr as *mut Session).reclaim() })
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

    fn nOnHeadersDone<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        if let Some(s) = session_ref(ptr) {
            s.hooks.on_headers_done();
        }
        Ok(())
    }

    fn nOnBody<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        buf: JObject<'l>,
        len: jint,
    ) -> Result<(), Self::Error> {
        let Some(s) = session_ref(ptr) else {
            return Ok(());
        };
        if len <= 0 {
            return Ok(());
        }
        let Ok(jbuf) = env.cast_local::<JByteBuffer>(buf) else {
            s.hooks
                .on_failure(NetError::Io("body: bad ByteBuffer".into()));
            return Ok(());
        };
        let (Ok(addr), Ok(cap)) = (
            env.get_direct_buffer_address(&jbuf),
            env.get_direct_buffer_capacity(&jbuf),
        ) else {
            s.hooks
                .on_failure(NetError::Io("body: direct buffer".into()));
            return Ok(());
        };
        let n = (len as usize).min(cap);
        // SAFETY: addr is a live direct buffer for `n` bytes; Java keeps it until nOnBody returns.
        let slice = unsafe { std::slice::from_raw_parts(addr, n) };
        s.hooks.on_body_bytes(slice);
        Ok(())
    }

    fn nOnSuccess<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        if let Some(s) = reclaim(ptr) {
            *lock(&s.hooks.url_request) = None;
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
            *lock(&s.hooks.url_request) = None;
            let msg = message
                .try_to_string(env)
                .unwrap_or_else(|_| "request failed".into());
            s.hooks.on_failure(NetError::Io(msg));
        }
        Ok(())
    }
}

type HttpJob = Box<dyn FnOnce() + Send + 'static>;

/// First client’s `network_qos` wins for the process-wide pool (shared across clients).
static POOL_QOS: OnceLock<qos::Qos> = OnceLock::new();

pub(crate) fn note_pool_qos(qos: qos::Qos) {
    let _ = POOL_QOS.set(qos);
}

fn http_pool() -> Sender<HttpJob> {
    static POOL: OnceLock<Sender<HttpJob>> = OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<HttpJob>();
        let rx = Arc::new(Mutex::new(rx));
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        let qos = *POOL_QOS.get().unwrap_or(&qos::Qos::Utility);
        for i in 0..workers {
            let rx = Arc::clone(&rx);
            let _ = thread::Builder::new()
                .name(format!("net-android-http-{i}"))
                .qos(qos)
                .spawn(move || {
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
    })
    .clone()
}

pub(crate) fn start(request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError> {
    let _ = java_vm()?;
    http_pool()
        .send(Box::new(move || {
            let vm = match java_vm() {
                Ok(v) => v,
                Err(e) => {
                    hooks.on_failure(e);
                    return;
                }
            };
            let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                apply_traffic_tag(env, request.traffic_stats_tag);
                if request.use_cookies {
                    ensure_cookie_manager(env);
                }
                if let Err(e) = exchange(env, &request, &hooks) {
                    hooks.on_failure(e);
                }
                Ok(())
            });
            if let Err(e) = r {
                hooks.on_failure(NetError::Io(format!("attach: {e}")));
            }
        }))
        .map_err(|_| NetError::Io("android http pool stopped".into()))?;
    Ok(())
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
    if matches!(request.proxy, ProxyOptions::Custom { .. }) {
        return open_connection(env, request, hooks);
    }
    if ENGINE_STATE.load(Ordering::Acquire) == 2 {
        return open_connection(env, request, hooks);
    }
    match try_url_request(env, request, hooks) {
        Ok(()) => {
            ENGINE_STATE.store(1, Ordering::Release);
            Ok(())
        }
        Err(_) => {
            clear_exception(env);
            // Sticky fallback until HttpEngine has proven itself at least once.
            if ENGINE_STATE.load(Ordering::Acquire) != 1 {
                ENGINE_STATE.store(2, Ordering::Release);
            }
            open_connection(env, request, hooks)
        }
    }
}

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
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;

    let loader = shim_loader(env, &parent)?;
    let class_loader = env
        .cast_local::<JClassLoader>(loader)
        .map_err(|e| jerr(env, e))?;
    let lc = LoaderContext::Loader(&class_loader);
    if ShimCallbackAPI::get(env, &lc).is_err() {
        clear_exception(env);
        ENGINE_STATE.store(2, Ordering::Release);
        return Err(NetError::Unsupported("HttpEngine shim"));
    }
    // Need loader again for Upload class (cast consumed the local).
    let loader = shim_loader(env, &parent)?;

    let engine = match http_engine(env, &ctx) {
        Ok(e) => e,
        Err(e) => {
            ENGINE_STATE.store(2, Ordering::Release);
            return Err(e);
        }
    };
    let exec = shared_executor(env)?;

    let session = Arc::new(Session {
        hooks: Arc::clone(hooks),
        url: request.url.clone(),
        use_cookies: request.use_cookies,
    });
    let ptr = ArcCtx::leak(session) as jlong;
    let follow = if request.follow_redirects {
        jni::sys::JNI_TRUE
    } else {
        jni::sys::JNI_FALSE
    } as jboolean;

    let cb = match ShimCallback::new(env, ptr, follow) {
        Ok(c) => c,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };
    let url = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(e.to_string()))?;

    let builder = match env.call_method(
        &engine,
        jni_str!("newUrlRequestBuilder"),
        jni_sig!(
            (java.lang.String, android.net.http.UrlRequest::Callback, java.util.concurrent.Executor)
                -> android.net.http.UrlRequest::Builder
        ),
        &[
            JValue::from(&url),
            JValue::from(AsRef::<JObject>::as_ref(&cb)),
            JValue::from(&exec),
        ],
    ) {
        Ok(v) => v.l().map_err(|e| NetError::Io(e.to_string()))?,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };

    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(e.to_string()))?;
    if let Err(e) = env.call_method(
        &builder,
        jni_str!("setHttpMethod"),
        jni_sig!((java.lang.String) -> android.net.http.UrlRequest::Builder),
        &[JValue::from(&method)],
    ) {
        let _ = reclaim(ptr);
        return Err(jerr(env, e));
    }

    for (k, v) in &request.headers {
        let jk = env.new_string(k).map_err(|e| NetError::Io(e.to_string()))?;
        let jv = env.new_string(v).map_err(|e| NetError::Io(e.to_string()))?;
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
    if request.use_cookies {
        if let Some(cookie) = cookie_header_for(env, &request.url) {
            let jk = env
                .new_string("Cookie")
                .map_err(|e| NetError::Io(e.to_string()))?;
            let jv = env
                .new_string(&cookie)
                .map_err(|e| NetError::Io(e.to_string()))?;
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
    }

    if let Some(body) = request.body.as_deref().filter(|b| !b.is_empty()) {
        let arr = env
            .byte_array_from_slice(body)
            .map_err(|e| NetError::Io(e.to_string()))?;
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
        Ok(v) => v.l().map_err(|e| NetError::Io(e.to_string()))?,
        Err(e) => {
            let _ = reclaim(ptr);
            return Err(jerr(env, e));
        }
    };

    let req_g = env
        .new_global_ref(&req)
        .map_err(|e| NetError::Io(e.to_string()))?;
    *lock(&hooks.url_request) = Some(req_g);

    if let Err(e) = env.call_method(&req, jni_str!("start"), jni_sig!(() -> void), &[]) {
        *lock(&hooks.url_request) = None;
        let _ = reclaim(ptr);
        return Err(jerr(env, e));
    }
    // Session lifetime: JNI callbacks via `ptr` until nOnSuccess / nOnFailure.
    Ok(())
}

fn upload_class<'a>(env: &mut Env<'a>, loader: &JObject<'_>) -> Result<JClass<'a>, NetError> {
    {
        let slot = lock(&UPLOAD_CLASS);
        if let Some(ref g) = *slot {
            return env
                .new_local_ref(g)
                .map_err(|e| NetError::Io(e.to_string()));
        }
    }
    let name = env
        .new_string("org.rustnet.Shim$Upload")
        .map_err(|e| NetError::Io(e.to_string()))?;
    let cls = env
        .call_method(
            loader,
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&name)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    let cls = env.cast_local::<JClass>(cls).map_err(|e| jerr(env, e))?;
    let global = env
        .new_global_ref(&cls)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let local = env
        .new_local_ref(&global)
        .map_err(|e| NetError::Io(e.to_string()))?;
    *lock(&UPLOAD_CLASS) = Some(global);
    Ok(local)
}

fn http_engine<'a>(env: &mut Env<'a>, ctx: &JObject<'_>) -> Result<JObject<'a>, NetError> {
    let mut g = lock(&ENGINE);
    if let Some(ref global) = *g {
        return env
            .new_local_ref(global)
            .map_err(|e| NetError::Io(e.to_string()));
    }
    let builder = env
        .new_object(
            jni_str!("android/net/http/HttpEngine$Builder"),
            jni_sig!((android.content.Context) -> void),
            &[JValue::from(ctx)],
        )
        .map_err(|e| jerr(env, e))?;
    let engine = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!(() -> android.net.http.HttpEngine),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    let global = env
        .new_global_ref(&engine)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let local = env
        .new_local_ref(&global)
        .map_err(|e| NetError::Io(e.to_string()))?;
    *g = Some(global);
    Ok(local)
}

fn shared_executor<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    let mut g = lock(&EXECUTOR);
    if let Some(ref global) = *g {
        return env
            .new_local_ref(global)
            .map_err(|e| NetError::Io(e.to_string()));
    }
    let n = std::thread::available_parallelism()
        .map(|n| n.get().clamp(4, 16) as i32)
        .unwrap_or(4);
    let exec = env
        .call_static_method(
            jni_str!("java/util/concurrent/Executors"),
            jni_str!("newFixedThreadPool"),
            jni_sig!((jint) -> java.util.concurrent.ExecutorService),
            &[JValue::from(n)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    let global = env
        .new_global_ref(&exec)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let local = env
        .new_local_ref(&global)
        .map_err(|e| NetError::Io(e.to_string()))?;
    *g = Some(global);
    Ok(local)
}

pub(crate) fn pause_url_request(hooks: &TransferHooks) {
    call_on_request(hooks, true);
}

pub(crate) fn resume_url_request(hooks: &TransferHooks) {
    call_on_request(hooks, false);
}

fn call_on_request(hooks: &TransferHooks, pause: bool) {
    let Ok(vm) = java_vm() else {
        return;
    };
    let _: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
        let slot = lock(&hooks.url_request);
        let Some(ref g) = *slot else {
            return Ok(());
        };
        let local = match env.new_local_ref(g) {
            Ok(l) => l,
            Err(_) => return Ok(()),
        };
        let name = if pause {
            jni_str!("pause")
        } else {
            jni_str!("resume")
        };
        let _ = env.call_method(&local, name, jni_sig!(() -> void), &[]);
        clear_exception(env);
        Ok(())
    });
}

fn open_connection(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
    // HttpURLConnection reads CookieHandler.getDefault(); park it when cookies are off.
    let _cookie_gate = if request.use_cookies {
        ensure_cookie_manager(env);
        None
    } else {
        Some(CookieHandlerGuard::disable(env))
    };

    let url_s = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let url = env
        .new_object(
            jni_str!("java/net/URL"),
            jni_sig!((java.lang.String) -> void),
            &[JValue::from(&url_s)],
        )
        .map_err(|e| jerr(env, e))?;

    let conn = match &request.proxy {
        ProxyOptions::None => {
            let no = env
                .get_static_field(
                    jni_str!("java/net/Proxy"),
                    jni_str!("NO_PROXY"),
                    jni_sig!(java.net.Proxy),
                )
                .map_err(|e| jerr(env, e))?
                .l()
                .map_err(|e| NetError::Io(e.to_string()))?;
            env.call_method(
                &url,
                jni_str!("openConnection"),
                jni_sig!((java.net.Proxy) -> java.net.URLConnection),
                &[JValue::from(&no)],
            )
        }
        ProxyOptions::System => env.call_method(
            &url,
            jni_str!("openConnection"),
            jni_sig!(() -> java.net.URLConnection),
            &[],
        ),
        ProxyOptions::Custom { http, https, .. } => {
            let proxy_url = https
                .as_deref()
                .or(http.as_deref())
                .ok_or_else(|| NetError::Invalid("custom proxy requires http or https".into()))?;
            let proxy = java_http_proxy(env, proxy_url)?;
            env.call_method(
                &url,
                jni_str!("openConnection"),
                jni_sig!((java.net.Proxy) -> java.net.URLConnection),
                &[JValue::from(&proxy)],
            )
        }
    }
    .map_err(|e| jerr(env, e))?
    .l()
    .map_err(|e| NetError::Io(e.to_string()))?;

    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(e.to_string()))?;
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
        &[JValue::from(request.follow_redirects)],
    )
    .map_err(|e| jerr(env, e))?;

    if let Some(ms) = request.timeout_ms {
        let t = ms.min(i32::MAX as u64) as jint;
        let _ = env.call_method(
            &conn,
            jni_str!("setConnectTimeout"),
            jni_sig!((jint) -> void),
            &[JValue::from(t)],
        );
        let _ = env.call_method(
            &conn,
            jni_str!("setReadTimeout"),
            jni_sig!((jint) -> void),
            &[JValue::from(t)],
        );
        clear_exception(env);
    }

    for (k, v) in &request.headers {
        let jk = env.new_string(k).map_err(|e| NetError::Io(e.to_string()))?;
        let jv = env.new_string(v).map_err(|e| NetError::Io(e.to_string()))?;
        env.call_method(
            &conn,
            jni_str!("setRequestProperty"),
            jni_sig!((java.lang.String, java.lang.String) -> void),
            &[JValue::from(&jk), JValue::from(&jv)],
        )
        .map_err(|e| jerr(env, e))?;
    }

    if let Some(body) = request.body.as_deref().filter(|b| !b.is_empty()) {
        env.call_method(
            &conn,
            jni_str!("setDoOutput"),
            jni_sig!((bool) -> void),
            &[JValue::from(true)],
        )
        .map_err(|e| jerr(env, e))?;
        let arr = env
            .byte_array_from_slice(body)
            .map_err(|e| NetError::Io(e.to_string()))?;
        let out = env
            .call_method(
                &conn,
                jni_str!("getOutputStream"),
                jni_sig!(() -> java.io.OutputStream),
                &[],
            )
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| NetError::Io(e.to_string()))?;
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
        .i()
        .map_err(|e| NetError::Io(e.to_string()))?;
    hooks.on_status(code as u16);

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
            .l()
            .map_err(|e| NetError::Io(e.to_string()))?;
        let val = env
            .call_method(
                &conn,
                jni_str!("getHeaderField"),
                jni_sig!((jint) -> java.lang.String),
                &[JValue::from(i)],
            )
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| NetError::Io(e.to_string()))?;
        if key.is_null() && val.is_null() {
            break;
        }
        if !key.is_null() && !val.is_null() {
            let ks = env.cast_local::<JString>(key).map_err(|e| jerr(env, e))?;
            let vs = env.cast_local::<JString>(val).map_err(|e| jerr(env, e))?;
            hooks.on_header(
                &ks.try_to_string(env)
                    .map_err(|e| NetError::Io(e.to_string()))?,
                &vs.try_to_string(env)
                    .map_err(|e| NetError::Io(e.to_string()))?,
            );
        }
        i += 1;
        if i > 512 {
            break;
        }
    }
    hooks.on_headers_done();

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
            .map_err(|e| NetError::Io(e.to_string()))
        })?
    } else {
        env.call_method(
            &conn,
            jni_str!("getInputStream"),
            jni_sig!(() -> java.io.InputStream),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?
    };

    if !stream.is_null() {
        let jbuf = env
            .new_byte_array(CHUNK_SIZE)
            .map_err(|e| NetError::Io(e.to_string()))?;
        loop {
            hooks.wait_if_paused();
            let n = env
                .call_method(
                    &stream,
                    jni_str!("read"),
                    jni_sig!(([byte]) -> jint),
                    &[JValue::from(&jbuf)],
                )
                .map_err(|e| jerr(env, e))?
                .i()
                .map_err(|e| NetError::Io(e.to_string()))?;
            if n <= 0 {
                break;
            }
            let n = n as usize;
            if let Some(mut pooled) = hooks.pool.checkout() {
                let dst = &mut pooled.as_mut_slice()[..n];
                // jni get_region wants i8; transmute view is fine for raw bytes.
                let dst_i8 =
                    unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut i8, n) };
                jbuf.get_region(env, 0, dst_i8)
                    .map_err(|e| NetError::Io(e.to_string()))?;
                hooks.on_body_buf(pooled, n);
            } else {
                let mut chunk = vec![0i8; n];
                jbuf.get_region(env, 0, &mut chunk)
                    .map_err(|e| NetError::Io(e.to_string()))?;
                let bytes = unsafe { &*(&chunk[..] as *const [i8] as *const [u8]) };
                hooks.on_body_bytes(bytes);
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

/// Install `java.net.CookieManager` as the process CookieHandler once.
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
    if let Ok(v) = existing {
        if let Ok(obj) = v.l() {
            if !obj.is_null() {
                return;
            }
        }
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
        &[JValue::null(), JValue::from(&accept)],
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

/// Nested cookie-off: only the outermost disable clears/restores CookieHandler.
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
                &[JValue::null()],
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
        let _ = vm.attach_current_thread(|env| {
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
                            &[JValue::null()],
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
    let uri = env
        .call_static_method(
            jni_str!("java/net/URI"),
            jni_str!("create"),
            jni_sig!((java.lang.String) -> java.net.URI),
            &[JValue::from(&env.new_string(url).ok()?)],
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
        .ok()? as i32;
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
        let ns = env.cast_local::<JString>(name).ok()?;
        let vs = env.cast_local::<JString>(value).ok()?;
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
        .and_then(|v| v.l())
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
        .and_then(|v| v.i())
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
            .and_then(|v| v.l())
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

fn java_http_proxy<'a>(env: &mut Env<'a>, proxy_url: &str) -> Result<JObject<'a>, NetError> {
    let (host, port) = parse_proxy_host_port(proxy_url)?;
    let host_j = env
        .new_string(host)
        .map_err(|e| NetError::Io(e.to_string()))?;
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
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    env.new_object(
        jni_str!("java/net/Proxy"),
        jni_sig!((java.net.Proxy::Type, java.net.SocketAddress) -> void),
        &[JValue::from(&ty), JValue::from(&addr)],
    )
    .map_err(|e| jerr(env, e))
}

fn parse_proxy_host_port(url: &str) -> Result<(&str, i32), NetError> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let rest = rest.split('/').next().unwrap_or(rest);
    if let Some((h, p)) = rest.rsplit_once(':') {
        let port: i32 = p
            .parse()
            .map_err(|_| NetError::Invalid(format!("bad proxy port: {p}")))?;
        Ok((h, port))
    } else {
        Ok((rest, 80))
    }
}

/// Blocking `Shim$Ws` driven on worker threads.
pub struct PlatformWebSocket {
    ws: Arc<Global<JObject<'static>>>,
}

// SAFETY: JNI global shared via Arc; each op attaches and uses a local ref.
unsafe impl Send for PlatformWebSocket {}
unsafe impl Sync for PlatformWebSocket {}

impl PlatformWebSocket {
    pub async fn send(&self, message: WsMessage) -> Result<(), NetError> {
        let (opcode, payload) = match message {
            WsMessage::Text(b) => (1i32, b),
            WsMessage::Binary(b) => (2i32, b),
            WsMessage::Close(close) => {
                let (code, reason) = close.unwrap_or((1000, String::new()));
                return self.close(code, &reason).await;
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                return Err(NetError::Protocol(
                    "android ws: send text/binary/close".into(),
                ));
            }
        };
        let ws = Arc::clone(&self.ws);
        android_blocking(move |env| {
            let local = env
                .new_local_ref(ws.as_ref())
                .map_err(|e| NetError::Io(e.to_string()))?;
            let arr = env
                .byte_array_from_slice(&payload)
                .map_err(|e| NetError::Io(e.to_string()))?;
            env.call_method(
                &local,
                jni_str!("send"),
                jni_sig!((jint, [byte]) -> void),
                &[JValue::from(opcode), JValue::from(&arr)],
            )
            .map_err(|e| jerr(env, e))?;
            Ok(())
        })
        .await
    }

    pub async fn recv(&self) -> Result<WsMessage, NetError> {
        let ws = Arc::clone(&self.ws);
        android_blocking(move |env| {
            let local = env
                .new_local_ref(ws.as_ref())
                .map_err(|e| NetError::Io(e.to_string()))?;
            let opcode_arr = env
                .new_int_array(1)
                .map_err(|e| NetError::Io(e.to_string()))?;
            let payload = env
                .call_method(
                    &local,
                    jni_str!("recv"),
                    jni_sig!(([int]) -> [byte]),
                    &[JValue::from(&opcode_arr)],
                )
                .map_err(|e| jerr(env, e))?
                .l()
                .map_err(|e| NetError::Io(e.to_string()))?;
            if payload.is_null() {
                return Err(NetError::Protocol("websocket closed".into()));
            }
            let mut opcodes = [0i32; 1];
            opcode_arr
                .get_region(env, 0, &mut opcodes)
                .map_err(|e| NetError::Io(e.to_string()))?;
            let arr = env
                .cast_local::<jni::objects::JByteArray>(payload)
                .map_err(|e| jerr(env, e))?;
            let bytes = env
                .convert_byte_array(&arr)
                .map_err(|e| NetError::Io(e.to_string()))?;
            match opcodes[0] {
                1 => Ok(WsMessage::Text(Bytes::from(bytes))),
                2 => Ok(WsMessage::Binary(Bytes::from(bytes))),
                8 => {
                    let code = if bytes.len() >= 2 {
                        u16::from_be_bytes([bytes[0], bytes[1]])
                    } else {
                        1000
                    };
                    let reason = if bytes.len() > 2 {
                        String::from_utf8_lossy(&bytes[2..]).into_owned()
                    } else {
                        String::new()
                    };
                    Ok(WsMessage::Close(Some((code, reason))))
                }
                other => Err(NetError::Protocol(format!("ws opcode {other}"))),
            }
        })
        .await
    }

    pub async fn close(&self, code: u16, reason: &str) -> Result<(), NetError> {
        let ws = Arc::clone(&self.ws);
        let reason = reason.to_string();
        android_blocking(move |env| {
            let local = env
                .new_local_ref(ws.as_ref())
                .map_err(|e| NetError::Io(e.to_string()))?;
            let r = env
                .new_string(&reason)
                .map_err(|e| NetError::Io(e.to_string()))?;
            env.call_method(
                &local,
                jni_str!("close"),
                jni_sig!((jint, java.lang.String) -> void),
                &[JValue::from(code as i32), JValue::from(&r)],
            )
            .map_err(|e| jerr(env, e))?;
            Ok(())
        })
        .await
    }
}

fn android_blocking<T, F>(f: F) -> Oneshot<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Env<'_>) -> Result<T, NetError> + Send + 'static,
{
    let (tx, rx) = Oneshot::channel();
    let _ = thread::Builder::new()
        .name("net-android-ws-op".into())
        .spawn(move || tx.complete(ws_attach(f)));
    rx
}

fn ws_attach<T, F>(f: F) -> Result<T, NetError>
where
    F: FnOnce(&mut Env<'_>) -> Result<T, NetError>,
{
    let vm = java_vm()?;
    let mut out = None;
    let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
        out = Some(f(env));
        Ok(())
    });
    r.map_err(|e| NetError::Io(format!("attach: {e}")))?;
    out.unwrap_or_else(|| Err(NetError::Io("ws attach produced no result".into())))
}

pub(crate) fn connect_ws(req: Request, traffic_stats_tag: Option<i32>) -> Oneshot<WsConnection> {
    let (tx, rx) = Oneshot::channel();
    let _ = thread::Builder::new()
        .name("net-android-ws".into())
        .spawn(move || {
            tx.complete(ws_attach(|env| {
                apply_traffic_tag(env, traffic_stats_tag);
                ws_connect(env, &req)
            }));
        });
    rx
}

fn ws_connect(env: &mut Env<'_>, req: &Request) -> Result<WsConnection, NetError> {
    let ctx = app_context(env)?;
    let parent = env
        .call_method(
            &ctx,
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    let loader = shim_loader(env, &parent)?;
    let name = env
        .new_string("org.rustnet.Shim$Ws")
        .map_err(|e| NetError::Io(e.to_string()))?;
    let cls = env
        .call_method(
            &loader,
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&name)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    let cls = env.cast_local::<JClass>(cls).map_err(|e| jerr(env, e))?;

    let url = env
        .new_string(&req.url)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let pairs: Vec<String> = req
        .headers
        .iter()
        .filter_map(|(n, v)| {
            v.to_str()
                .ok()
                .map(|v| (n.as_str().to_string(), v.to_string()))
        })
        .flat_map(|(n, v)| [n, v])
        .collect();
    let arr = env
        .new_object_array(
            pairs.len() as i32,
            jni_str!("java/lang/String"),
            jni::objects::JObject::null(),
        )
        .map_err(|e| NetError::Io(e.to_string()))?;
    for (i, s) in pairs.iter().enumerate() {
        let js = env.new_string(s).map_err(|e| NetError::Io(e.to_string()))?;
        env.set_object_array_element(&arr, i, &js)
            .map_err(|e| NetError::Io(e.to_string()))?;
    }

    let ws = env
        .new_object(
            &cls,
            jni_sig!((java.lang.String, [java.lang.String]) -> void),
            &[JValue::from(&url), JValue::from(&arr)],
        )
        .map_err(|e| jerr(env, e))?;
    let global = env
        .new_global_ref(&ws)
        .map_err(|e| NetError::Io(e.to_string()))?;
    Ok(WsConnection::new(PlatformWebSocket {
        ws: Arc::new(global),
    }))
}
