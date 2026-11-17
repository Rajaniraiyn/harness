//! Async `UrlRequest` via embedded DEX callbacks + DirectByteBuffer zero-copy reads.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use jni::objects::{GlobalRef, JByteBuffer, JClass, JObject, JValue};
use jni::sys::jlong;
use jni::{JNIEnv, NativeMethod};

use crate::buffer::{BufferPool, PooledBuf, CHUNK_SIZE};
use crate::error::NetError;
use crate::options::ClientOptions;
use crate::util::lock;

use super::dex::{bridge_class, bridge_loader};
use super::engine::{shared_engine, EngineKind};
use super::jni_util::{for_each_string_list_map, jstring_to_string};
use super::runtime::{app_context, clear_exception};
use super::{NativeRequest, TransferHooks};

static NATIVES_HE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
static NATIVES_CR: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Run one UrlRequest exchange on the current (JNI-attached) thread.
///
/// Returns `Err(Unsupported/…)` **before** any hooks fire when the stack cannot
/// be used (caller may fall back to `openConnection`). After `start()`, terminal
/// hooks are invoked from callbacks; this returns `Ok(())` when the wait ends.
pub(crate) fn try_exchange(
    env: &mut JNIEnv<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
    options: &ClientOptions,
) -> Result<(), NetError> {
    let engine = shared_engine(env, options)?;
    let ctx = app_context(env)?;
    let parent = class_loader(env, ctx.as_obj())?;
    let loader = bridge_loader(env, &parent)?;
    let bridge_global = bridge_class(env, loader.as_obj(), engine.kind)?;
    let bridge_cls = JClass::from(
        env.new_local_ref(bridge_global.as_obj())
            .map_err(|e| NetError::Io(format!("bridge local: {e}")))?,
    );
    ensure_natives(env, &bridge_cls, engine.kind)?;

    let session = Arc::new(UrlSession {
        hooks: Arc::clone(hooks),
        kind: engine.kind,
        follow_redirects: request.follow_redirects,
        pool: hooks.pool().clone(),
        request: Mutex::new(None),
        read_slab: Mutex::new(None),
        read_jbuf: Mutex::new(None),
        finished: AtomicBool::new(false),
        wait: Condvar::new(),
        wait_mu: Mutex::new(()),
    });

    let ptr = Arc::as_ptr(&session) as jlong;
    let callback = env
        .new_object(&bridge_cls, "(J)V", &[JValue::Long(ptr)])
        .map_err(|e| {
            clear_exception(env);
            let _ = e;
            NetError::Unsupported("android/urlrequest-bridge")
        })?;

    let executor = new_single_executor(env)?;
    let url_j = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(format!("url: {e}")))?;

    let builder = new_url_request_builder(
        env,
        engine.engine.as_obj(),
        engine.kind,
        &url_j,
        &callback,
        &executor,
    )?;

    configure_builder(env, &builder, request, engine.kind, &executor)?;

    let req_obj = build_url_request(env, &builder, engine.kind)?;
    let req_global = env
        .new_global_ref(&req_obj)
        .map_err(|e| NetError::Io(format!("UrlRequest global: {e}")))?;
    *lock(&session.request) = Some(req_global);

    env.call_method(&req_obj, "start", "()V", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("UrlRequest.start: {e}"))
        })?;

    {
        let mut guard = lock(&session.wait_mu);
        while !session.finished.load(Ordering::Acquire) {
            guard = session
                .wait
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    drop(session);
    let _ = env.call_method(&executor, "shutdown", "()V", &[]);
    clear_exception(env);
    Ok(())
}

struct UrlSession {
    hooks: Arc<TransferHooks>,
    kind: EngineKind,
    follow_redirects: bool,
    pool: BufferPool,
    request: Mutex<Option<GlobalRef>>,
    read_slab: Mutex<Option<PooledBuf>>,
    read_jbuf: Mutex<Option<GlobalRef>>,
    finished: AtomicBool,
    wait: Condvar,
    wait_mu: Mutex<()>,
}

impl UrlSession {
    fn finish_ok(&self) {
        if self
            .finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.hooks.on_success();
            let _g = lock(&self.wait_mu);
            self.wait.notify_all();
        }
    }

    fn finish_err(&self, err: NetError) {
        if self
            .finished
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.hooks.on_failure(err);
            let _g = lock(&self.wait_mu);
            self.wait.notify_all();
        }
    }
}

fn class_loader<'a>(
    env: &mut JNIEnv<'a>,
    context: &JObject<'_>,
) -> Result<JObject<'a>, NetError> {
    env.call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("getClassLoader: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("ClassLoader: {e}")))
}

fn new_single_executor<'a>(env: &mut JNIEnv<'a>) -> Result<JObject<'a>, NetError> {
    env.call_static_method(
        "java/util/concurrent/Executors",
        "newSingleThreadExecutor",
        "()Ljava/util/concurrent/ExecutorService;",
        &[],
    )
    .map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("newSingleThreadExecutor: {e}"))
    })?
    .l()
    .map_err(|e| NetError::Io(format!("Executor: {e}")))
}

fn new_url_request_builder<'a>(
    env: &mut JNIEnv<'a>,
    engine: &JObject<'_>,
    kind: EngineKind,
    url: &JObject<'_>,
    callback: &JObject<'_>,
    executor: &JObject<'_>,
) -> Result<JObject<'a>, NetError> {
    let sig = match kind {
        EngineKind::HttpEngine => {
            "(Ljava/lang/String;Landroid/net/http/UrlRequest$Callback;Ljava/util/concurrent/Executor;)Landroid/net/http/UrlRequest$Builder;"
        }
        EngineKind::Cronet => {
            "(Ljava/lang/String;Lorg/chromium/net/UrlRequest$Callback;Ljava/util/concurrent/Executor;)Lorg/chromium/net/UrlRequest$Builder;"
        }
    };
    env.call_method(
        engine,
        "newUrlRequestBuilder",
        sig,
        &[
            JValue::from(url),
            JValue::from(callback),
            JValue::from(executor),
        ],
    )
    .map_err(|e| {
        clear_exception(env);
        let _ = e;
        NetError::Unsupported("android/urlrequest-builder")
    })?
    .l()
    .map_err(|e| NetError::Io(format!("UrlRequest.Builder: {e}")))
}

fn build_url_request<'a>(
    env: &mut JNIEnv<'a>,
    builder: &JObject<'_>,
    kind: EngineKind,
) -> Result<JObject<'a>, NetError> {
    let sig = match kind {
        EngineKind::HttpEngine => "()Landroid/net/http/UrlRequest;",
        EngineKind::Cronet => "()Lorg/chromium/net/UrlRequest;",
    };
    env.call_method(builder, "build", sig, &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("UrlRequest.build: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("UrlRequest: {e}")))
}

fn configure_builder(
    env: &mut JNIEnv<'_>,
    builder: &JObject<'_>,
    request: &NativeRequest,
    kind: EngineKind,
    executor: &JObject<'_>,
) -> Result<(), NetError> {
    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(format!("method: {e}")))?;
    let method_sig = match kind {
        EngineKind::HttpEngine => "(Ljava/lang/String;)Landroid/net/http/UrlRequest$Builder;",
        EngineKind::Cronet => "(Ljava/lang/String;)Lorg/chromium/net/UrlRequest$Builder;",
    };
    env.call_method(
        builder,
        "setHttpMethod",
        method_sig,
        &[JValue::from(&method)],
    )
    .map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("setHttpMethod: {e}"))
    })?;

    let hdr_sig = match kind {
        EngineKind::HttpEngine => {
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/net/http/UrlRequest$Builder;"
        }
        EngineKind::Cronet => {
            "(Ljava/lang/String;Ljava/lang/String;)Lorg/chromium/net/UrlRequest$Builder;"
        }
    };
    for (name, value) in &request.headers {
        let n = env
            .new_string(name)
            .map_err(|e| NetError::Io(format!("hdr name: {e}")))?;
        let v = env
            .new_string(value)
            .map_err(|e| NetError::Io(format!("hdr value: {e}")))?;
        env.call_method(
            builder,
            "addHeader",
            hdr_sig,
            &[JValue::from(&n), JValue::from(&v)],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("addHeader: {e}"))
        })?;
    }

    if let Some(body) = &request.body {
        attach_upload(env, builder, body, kind, executor)?;
    }
    Ok(())
}

fn attach_upload(
    env: &mut JNIEnv<'_>,
    builder: &JObject<'_>,
    body: &[u8],
    kind: EngineKind,
    executor: &JObject<'_>,
) -> Result<(), NetError> {
    let arr = env
        .byte_array_from_slice(body)
        .map_err(|e| NetError::Io(format!("upload byte[]: {e}")))?;

    let classes: &[&str] = match kind {
        EngineKind::Cronet => &[
            "org/chromium/net/UploadDataProviders",
            "org/chromium/net/apihelpers/UploadDataProviders",
        ],
        EngineKind::HttpEngine => &["android/net/http/UploadDataProviders"],
    };
    let provider = try_upload_create(env, classes, &arr, kind)?;
    let sig = match kind {
        EngineKind::HttpEngine => {
            "(Landroid/net/http/UploadDataProvider;Ljava/util/concurrent/Executor;)Landroid/net/http/UrlRequest$Builder;"
        }
        EngineKind::Cronet => {
            "(Lorg/chromium/net/UploadDataProvider;Ljava/util/concurrent/Executor;)Lorg/chromium/net/UrlRequest$Builder;"
        }
    };
    env.call_method(
        builder,
        "setUploadDataProvider",
        sig,
        &[JValue::from(&provider), JValue::from(executor)],
    )
    .map_err(|e| {
        clear_exception(env);
        let _ = e;
        NetError::Unsupported("android/urlrequest-upload")
    })?;
    Ok(())
}

fn try_upload_create<'a>(
    env: &mut JNIEnv<'a>,
    classes: &[&str],
    arr: &jni::objects::JByteArray<'_>,
    kind: EngineKind,
) -> Result<JObject<'a>, NetError> {
    let ret = match kind {
        EngineKind::Cronet => "([B)Lorg/chromium/net/UploadDataProvider;",
        EngineKind::HttpEngine => "([B)Landroid/net/http/UploadDataProvider;",
    };
    for cls in classes {
        if env.find_class(cls).is_err() {
            clear_exception(env);
            continue;
        }
        match env.call_static_method(*cls, "create", ret, &[JValue::from(arr)]) {
            Ok(v) => {
                if let Ok(obj) = v.l() {
                    if !obj.is_null() {
                        return Ok(obj);
                    }
                }
            }
            Err(_) => clear_exception(env),
        }
    }
    Err(NetError::Unsupported(
        "UploadDataProviders.create unavailable".into(),
    ))
}

fn issue_read(env: &mut JNIEnv<'_>, session: &UrlSession) -> Result<(), NetError> {
    while session.hooks.is_paused() {
        thread::sleep(Duration::from_millis(2));
        if session.finished.load(Ordering::Acquire) {
            return Ok(());
        }
    }

    let mut pooled = session
        .pool
        .checkout()
        .ok_or_else(|| NetError::Io("buffer pool alloc failed".into()))?;
    let ptr = pooled.as_mut_slice().as_mut_ptr();
    // SAFETY: slab stays in `read_slab` until onReadCompleted / finish.
    let bb = unsafe { env.new_direct_byte_buffer(ptr, CHUNK_SIZE) }.map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("NewDirectByteBuffer: {e}"))
    })?;
    let _ = env.call_method(&bb, "clear", "()Ljava/nio/Buffer;", &[]);
    clear_exception(env);

    let g = env
        .new_global_ref(&bb)
        .map_err(|e| NetError::Io(format!("ByteBuffer global: {e}")))?;

    let req = lock(&session.request);
    let Some(req) = req.as_ref() else {
        return Err(NetError::Io("UrlRequest gone".into()));
    };
    env.call_method(
        req.as_obj(),
        "read",
        "(Ljava/nio/ByteBuffer;)V",
        &[JValue::from(g.as_obj())],
    )
    .map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("UrlRequest.read: {e}"))
    })?;

    *lock(&session.read_slab) = Some(pooled);
    *lock(&session.read_jbuf) = Some(g);
    Ok(())
}

fn session_from(ptr: jlong) -> Option<&'static UrlSession> {
    if ptr == 0 {
        return None;
    }
    // SAFETY: worker holds Arc<UrlSession> until Condvar wait completes.
    Some(unsafe { &*(ptr as *const UrlSession) })
}

fn ensure_natives(
    env: &mut JNIEnv<'_>,
    class: &JClass<'_>,
    kind: EngineKind,
) -> Result<(), NetError> {
    let cell = match kind {
        EngineKind::HttpEngine => &NATIVES_HE,
        EngineKind::Cronet => &NATIVES_CR,
    };
    if cell.get().is_some() {
        return Ok(());
    }
    let methods = [
        NativeMethod {
            name: "nRedirect".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_redirect as *mut c_void,
        },
        NativeMethod {
            name: "nResponseStarted".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_response_started as *mut c_void,
        },
        NativeMethod {
            name: "nRead".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_read as *mut c_void,
        },
        NativeMethod {
            name: "nSucceeded".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_succeeded as *mut c_void,
        },
        NativeMethod {
            name: "nFailed".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_failed as *mut c_void,
        },
        NativeMethod {
            name: "nCanceled".into(),
            sig: "(JLjava/lang/Object;Ljava/lang/Object;)V".into(),
            fn_ptr: n_canceled as *mut c_void,
        },
    ];
    env.register_native_methods(class, &methods)
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("RegisterNatives: {e}"))
        })?;
    let _ = cell.set(());
    Ok(())
}

extern "system" fn n_redirect(
    mut env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    request: JObject,
    _info: JObject,
    _url: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    if session.follow_redirects {
        let _ = env.call_method(&request, "followRedirect", "()V", &[]);
        clear_exception(&mut env);
    } else {
        let _ = env.call_method(&request, "cancel", "()V", &[]);
        clear_exception(&mut env);
        session.finish_err(NetError::Io("redirect not followed".into()));
    }
}

extern "system" fn n_response_started(
    mut env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    _request: JObject,
    info: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    if let Err(e) = on_response_started(&mut env, session, &info) {
        if let Some(req) = lock(&session.request).as_ref() {
            let _ = env.call_method(req.as_obj(), "cancel", "()V", &[]);
            clear_exception(&mut env);
        }
        session.finish_err(e);
    }
}

extern "system" fn n_read(
    mut env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    _request: JObject,
    _info: JObject,
    buffer: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    if let Err(e) = on_read_completed(&mut env, session, &buffer) {
        session.finish_err(e);
    }
}

extern "system" fn n_succeeded(
    mut _env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    _r: JObject,
    _i: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    let _ = lock(&session.read_slab).take();
    let _ = lock(&session.read_jbuf).take();
    session.finish_ok();
}

extern "system" fn n_failed(
    mut env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    _r: JObject,
    _i: JObject,
    err: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    let _ = lock(&session.read_slab).take();
    let _ = lock(&session.read_jbuf).take();
    let msg = exception_message(&mut env, &err).unwrap_or_else(|| "UrlRequest failed".into());
    session.finish_err(NetError::Io(msg));
}

extern "system" fn n_canceled(
    mut _env: JNIEnv,
    _cls: JClass,
    ptr: jlong,
    _r: JObject,
    _i: JObject,
) {
    let Some(session) = session_from(ptr) else {
        return;
    };
    let _ = lock(&session.read_slab).take();
    let _ = lock(&session.read_jbuf).take();
    session.finish_err(NetError::Io("UrlRequest canceled".into()));
}

fn on_response_started(
    env: &mut JNIEnv<'_>,
    session: &UrlSession,
    info: &JObject<'_>,
) -> Result<(), NetError> {
    let code = env
        .call_method(info, "getHttpStatusCode", "()I", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("getHttpStatusCode: {e}"))
        })?
        .i()
        .unwrap_or(0) as u16;
    session.hooks.on_status(code);
    read_info_headers(env, info, session)?;
    session.hooks.on_headers_done();
    issue_read(env, session)
}

fn read_info_headers(
    env: &mut JNIEnv<'_>,
    info: &JObject<'_>,
    session: &UrlSession,
) -> Result<(), NetError> {
    let hdr_sig = match session.kind {
        EngineKind::HttpEngine => "()Landroid/net/http/HeaderBlock;",
        EngineKind::Cronet => "()Lorg/chromium/net/UrlResponseInfo$HeaderBlock;",
    };
    let headers = env
        .call_method(info, "getHeaders", hdr_sig, &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("getHeaders: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("HeaderBlock: {e}")))?;

    let map = env
        .call_method(&headers, "getAsMap", "()Ljava/util/Map;", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("getAsMap: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("header map: {e}")))?;
    for_each_string_list_map(env, &map, |k, v| session.hooks.on_header(k, v))
}

fn on_read_completed(
    env: &mut JNIEnv<'_>,
    session: &UrlSession,
    buffer: &JObject<'_>,
) -> Result<(), NetError> {
    let pos = env
        .call_method(buffer, "position", "()I", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("ByteBuffer.position: {e}"))
        })?
        .i()
        .unwrap_or(0);

    let _ = lock(&session.read_jbuf).take();
    if pos > 0 {
        if let Some(pooled) = lock(&session.read_slab).take() {
            session.hooks.on_body_chunk(pooled.freeze(pos as usize));
        } else {
            let local = env
                .new_local_ref(buffer)
                .map_err(|e| NetError::Io(format!("local buf: {e}")))?;
            let jbuf = JByteBuffer::from(local);
            if let (Ok(addr), Ok(cap)) = (
                env.get_direct_buffer_address(&jbuf),
                env.get_direct_buffer_capacity(&jbuf),
            ) {
                let n = (pos as usize).min(cap);
                // SAFETY: Cronet/HttpEngine wrote `n` bytes into this direct buffer.
                let slice = unsafe { std::slice::from_raw_parts(addr, n) };
                session.hooks.on_body_bytes(slice);
            }
        }
    } else {
        let _ = lock(&session.read_slab).take();
    }

    issue_read(env, session)
}

fn exception_message(env: &mut JNIEnv<'_>, err: &JObject<'_>) -> Option<String> {
    if err.is_null() {
        return None;
    }
    let msg = env
        .call_method(err, "getMessage", "()Ljava/lang/String;", &[])
        .ok()?
        .l()
        .ok()?;
    if msg.is_null() {
        return Some("UrlRequest failed".into());
    }
    jstring_to_string(env, msg).ok()
}

