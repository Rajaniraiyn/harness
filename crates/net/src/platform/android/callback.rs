//! Tiny Java subclasses (`HeCallback` / `CrCallback`) + Rust natives.
//! Engines / builders / UrlRequest are driven from Rust via `bind_java_type!`.

#![allow(non_snake_case)] // JNI native names match Java `nOn*`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use jni::objects::{JByteBuffer, JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::{bind_java_type, jni_sig, jni_str, Env};

use crate::error::NetError;
use crate::util::lock;

use super::dex::callback_loader;
use super::runtime::{app_context, clear_exception};
use super::{NativeRequest, TransferHooks};

bind_java_type! {
    pub HeCallback => "org.rustnet.Shim$HeCallback",
    constructors {
        fn new(ptr: jlong, follow_redirects: jboolean),
    },
    native_methods {
        static extern fn nOnStatus(ptr: jlong, code: jint),
        static extern fn nOnHeader(ptr: jlong, name: JString, value: JString),
        static extern fn nOnHeadersDone(ptr: jlong),
        static extern fn nOnBody(ptr: jlong, buf: JObject),
        static extern fn nOnSuccess(ptr: jlong),
        static extern fn nOnFailure(ptr: jlong, message: JString),
    },
}

bind_java_type! {
    pub CrCallback => "org.rustnet.Shim$CrCallback",
    constructors {
        fn new(ptr: jlong, follow_redirects: jboolean),
    },
    native_methods {
        static extern fn nOnStatus(ptr: jlong, code: jint),
        static extern fn nOnHeader(ptr: jlong, name: JString, value: JString),
        static extern fn nOnHeadersDone(ptr: jlong),
        static extern fn nOnBody(ptr: jlong, buf: JObject),
        static extern fn nOnSuccess(ptr: jlong),
        static extern fn nOnFailure(ptr: jlong, message: JString),
    },
}

bind_java_type! {
    pub HttpEngineBuilder => "android.net.http.HttpEngine$Builder",
    constructors {
        fn new(context: JObject),
    },
    methods {
        fn build() -> JObject,
    },
}

bind_java_type! {
    pub CronetEngineBuilder => "org.chromium.net.CronetEngine$Builder",
    constructors {
        fn new(context: JObject),
    },
    methods {
        fn build() -> JObject,
    },
}

struct Session {
    hooks: Arc<TransferHooks>,
    finished: AtomicBool,
    wait: Condvar,
    wait_mu: Mutex<()>,
}

impl Session {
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

fn session_from(ptr: jlong) -> Option<&'static Session> {
    if ptr == 0 {
        return None;
    }
    // SAFETY: worker holds Arc until Condvar wait completes.
    Some(unsafe { &*(ptr as *const Session) })
}

macro_rules! impl_natives {
    ($trait:ident for $api:ty) => {
        impl $trait for $api {
            type Error = jni::errors::Error;

            fn nOnStatus<'local>(
                _env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
                code: jint,
            ) -> Result<(), Self::Error> {
                if let Some(s) = session_from(ptr) {
                    s.hooks.on_status(code as u16);
                }
                Ok(())
            }

            fn nOnHeader<'local>(
                env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
                name: JString<'local>,
                value: JString<'local>,
            ) -> Result<(), Self::Error> {
                if let Some(s) = session_from(ptr) {
                    let n = name.try_to_string(env)?;
                    let v = value.try_to_string(env)?;
                    s.hooks.on_header(&n, &v);
                }
                Ok(())
            }

            fn nOnHeadersDone<'local>(
                _env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
            ) -> Result<(), Self::Error> {
                if let Some(s) = session_from(ptr) {
                    s.hooks.on_headers_done();
                }
                Ok(())
            }

            fn nOnBody<'local>(
                env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
                buf: JObject<'local>,
            ) -> Result<(), Self::Error> {
                let Some(s) = session_from(ptr) else {
                    return Ok(());
                };
                let jbuf = match env.cast_local::<JByteBuffer>(buf) {
                    Ok(b) => b,
                    Err(_) => return Ok(()),
                };
                let Ok(addr) = env.get_direct_buffer_address(&jbuf) else {
                    return Ok(());
                };
                let Ok(cap) = env.get_direct_buffer_capacity(&jbuf) else {
                    return Ok(());
                };
                let pos = env
                    .call_method(&jbuf, jni_str!("position"), jni_sig!(() -> jint), &[])
                    .ok()
                    .and_then(|v| v.i().ok())
                    .unwrap_or(0);
                let lim = env
                    .call_method(&jbuf, jni_str!("limit"), jni_sig!(() -> jint), &[])
                    .ok()
                    .and_then(|v| v.i().ok())
                    .unwrap_or(cap as i32);
                let start = pos.max(0) as usize;
                let end = (lim as usize).min(cap);
                if end > start {
                    // SAFETY: DirectByteBuffer valid for this native call.
                    let slice = unsafe { std::slice::from_raw_parts(addr.add(start), end - start) };
                    s.hooks.on_body_bytes(slice);
                }
                Ok(())
            }

            fn nOnSuccess<'local>(
                _env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
            ) -> Result<(), Self::Error> {
                if let Some(s) = session_from(ptr) {
                    s.finish_ok();
                }
                Ok(())
            }

            fn nOnFailure<'local>(
                env: &mut Env<'local>,
                _class: JClass<'local>,
                ptr: jlong,
                message: JString<'local>,
            ) -> Result<(), Self::Error> {
                if let Some(s) = session_from(ptr) {
                    let msg = message
                        .try_to_string(env)
                        .unwrap_or_else(|_| "UrlRequest failure".into());
                    s.finish_err(NetError::Io(msg));
                }
                Ok(())
            }
        }
    };
}

impl_natives!(HeCallbackNativeInterface for HeCallbackAPI);
impl_natives!(CrCallbackNativeInterface for CrCallbackAPI);

pub(crate) fn try_url_request(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
) -> Result<(), NetError> {
    let ctx = app_context(env)?;
    let parent = env
        .call_method(
            ctx.as_ref(),
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )
        .map_err(|e| jni_err(env, "getClassLoader", e))?
        .l()
        .map_err(|e| NetError::Io(format!("ClassLoader: {e}")))?;

    let loader_g = callback_loader(env, &parent)?;
    warm_dex_classes(env, loader_g.as_ref())?;

    let loader_local = env
        .new_local_ref(loader_g.as_ref())
        .map_err(|e| NetError::Io(format!("loader local: {e}")))?;
    let class_loader = env
        .cast_local::<JClassLoader>(loader_local)
        .map_err(|e| jni_err(env, "JClassLoader", e))?;
    let lc = LoaderContext::Loader(&class_loader);

    let session = Arc::new(Session {
        hooks: Arc::clone(hooks),
        finished: AtomicBool::new(false),
        wait: Condvar::new(),
        wait_mu: Mutex::new(()),
    });
    let ptr = Arc::as_ptr(&session) as jlong;
    let follow = if request.follow_redirects {
        jni::sys::JNI_TRUE
    } else {
        jni::sys::JNI_FALSE
    } as jboolean;

    let exec = new_executor(env)?;
    let dex = loader_g.as_ref();
    let started = try_http_engine(env, &lc, dex, ctx.as_ref(), &exec, request, ptr, follow)
        .or_else(|_| try_cronet(env, &lc, dex, ctx.as_ref(), &exec, request, ptr, follow))?;

    if !started {
        return Err(NetError::Unsupported("android UrlRequest engines"));
    }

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
    let _ = env.call_method(&exec, jni_str!("shutdown"), jni_sig!(() -> void), &[]);
    Ok(())
}

fn warm_dex_classes(env: &mut Env<'_>, loader: &JObject<'_>) -> Result<(), NetError> {
    for name in [
        "org.rustnet.Shim$HeCallback",
        "org.rustnet.Shim$CrCallback",
        "org.rustnet.Shim$HeUpload",
        "org.rustnet.Shim$CrUpload",
    ] {
        let jname = env
            .new_string(name)
            .map_err(|e| NetError::Io(format!("class name: {e}")))?;
        let _ = env
            .call_method(
                loader,
                jni_str!("loadClass"),
                jni_sig!((java.lang.String) -> java.lang.Class),
                &[JValue::from(&jname)],
            )
            .map_err(|e| {
                clear_exception(env);
                NetError::Io(format!("loadClass({name}): {e}"))
            })?;
    }
    Ok(())
}

fn new_executor<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    env.call_static_method(
        jni_str!("java/util/concurrent/Executors"),
        jni_str!("newSingleThreadExecutor"),
        jni_sig!(() -> java.util.concurrent.ExecutorService),
        &[],
    )
    .map_err(|e| jni_err(env, "newSingleThreadExecutor", e))?
    .l()
    .map_err(|e| NetError::Io(format!("Executor: {e}")))
}

fn try_http_engine(
    env: &mut Env<'_>,
    lc: &LoaderContext<'_, '_>,
    dex_loader: &JObject<'_>,
    ctx: &JObject<'_>,
    exec: &JObject<'_>,
    request: &NativeRequest,
    ptr: jlong,
    follow: jboolean,
) -> Result<bool, NetError> {
    let _ = HttpEngineBuilderAPI::get(env, &LoaderContext::None).map_err(|_| {
        clear_exception(env);
        NetError::Unsupported("HttpEngine")
    })?;
    let _ = HeCallbackAPI::get(env, lc).map_err(|e| jni_err(env, "HeCallbackAPI", e))?;

    let builder = HttpEngineBuilder::new(env, ctx).map_err(|e| jni_err(env, "HttpEngine.Builder", e))?;
    let engine = builder
        .build(env)
        .map_err(|e| jni_err(env, "HttpEngine.build", e))?;

    let cb = HeCallback::new(env, ptr, follow).map_err(|e| jni_err(env, "HeCallback", e))?;
    let url = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(format!("url: {e}")))?;

    let req_builder = env
        .call_method(
            &engine,
            jni_str!("newUrlRequestBuilder"),
            jni_sig!(
                (java.lang.String, android.net.http.UrlRequest::Callback, java.util.concurrent.Executor)
                    -> android.net.http.UrlRequest::Builder
            ),
            &[
                JValue::from(&url),
                JValue::from(AsRef::<JObject>::as_ref(&cb)),
                JValue::from(exec),
            ],
        )
        .map_err(|e| jni_err(env, "newUrlRequestBuilder", e))?
        .l()
        .map_err(|e| NetError::Io(format!("UrlRequest.Builder: {e}")))?;

    configure_and_start(env, &req_builder, request, exec, dex_loader, true)?;
    Ok(true)
}

fn try_cronet(
    env: &mut Env<'_>,
    lc: &LoaderContext<'_, '_>,
    dex_loader: &JObject<'_>,
    ctx: &JObject<'_>,
    exec: &JObject<'_>,
    request: &NativeRequest,
    ptr: jlong,
    follow: jboolean,
) -> Result<bool, NetError> {
    let _ = CronetEngineBuilderAPI::get(env, &LoaderContext::None).map_err(|_| {
        clear_exception(env);
        NetError::Unsupported("CronetEngine")
    })?;
    let _ = CrCallbackAPI::get(env, lc).map_err(|e| jni_err(env, "CrCallbackAPI", e))?;

    let builder =
        CronetEngineBuilder::new(env, ctx).map_err(|e| jni_err(env, "CronetEngine.Builder", e))?;
    let engine = builder
        .build(env)
        .map_err(|e| jni_err(env, "CronetEngine.build", e))?;

    let cb = CrCallback::new(env, ptr, follow).map_err(|e| jni_err(env, "CrCallback", e))?;
    let url = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(format!("url: {e}")))?;

    let req_builder = env
        .call_method(
            &engine,
            jni_str!("newUrlRequestBuilder"),
            jni_sig!(
                (java.lang.String, org.chromium.net.UrlRequest::Callback, java.util.concurrent.Executor)
                    -> org.chromium.net.UrlRequest::Builder
            ),
            &[
                JValue::from(&url),
                JValue::from(AsRef::<JObject>::as_ref(&cb)),
                JValue::from(exec),
            ],
        )
        .map_err(|e| jni_err(env, "Cronet newUrlRequestBuilder", e))?
        .l()
        .map_err(|e| NetError::Io(format!("Cronet UrlRequest.Builder: {e}")))?;

    configure_and_start(env, &req_builder, request, exec, dex_loader, false)?;
    Ok(true)
}

fn configure_and_start(
    env: &mut Env<'_>,
    req_builder: &JObject<'_>,
    request: &NativeRequest,
    exec: &JObject<'_>,
    dex_loader: &JObject<'_>,
    http_engine: bool,
) -> Result<(), NetError> {
    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(format!("method: {e}")))?;
    env.call_method(
        req_builder,
        jni_str!("setHttpMethod"),
        jni_sig!((java.lang.String) -> android.net.http.UrlRequest::Builder),
        &[JValue::from(&method)],
    )
    .or_else(|_| {
        clear_exception(env);
        env.call_method(
            req_builder,
            jni_str!("setHttpMethod"),
            jni_sig!((java.lang.String) -> org.chromium.net.UrlRequest::Builder),
            &[JValue::from(&method)],
        )
    })
    .map_err(|e| jni_err(env, "setHttpMethod", e))?;

    for (k, v) in &request.headers {
        let jk = env
            .new_string(k)
            .map_err(|e| NetError::Io(format!("hdr: {e}")))?;
        let jv = env
            .new_string(v)
            .map_err(|e| NetError::Io(format!("hdr: {e}")))?;
        if http_engine {
            let _ = env.call_method(
                req_builder,
                jni_str!("addHeader"),
                jni_sig!(
                    (java.lang.String, java.lang.String) -> android.net.http.UrlRequest::Builder
                ),
                &[JValue::from(&jk), JValue::from(&jv)],
            );
        } else {
            let _ = env.call_method(
                req_builder,
                jni_str!("addHeader"),
                jni_sig!(
                    (java.lang.String, java.lang.String) -> org.chromium.net.UrlRequest::Builder
                ),
                &[JValue::from(&jk), JValue::from(&jv)],
            );
        }
        clear_exception(env);
    }

    if let Some(body) = &request.body {
        if !body.is_empty() {
            set_upload(env, req_builder, body, exec, dex_loader, http_engine)?;
        }
    }

    let req = if http_engine {
        env.call_method(
            req_builder,
            jni_str!("build"),
            jni_sig!(() -> android.net.http.UrlRequest),
            &[],
        )
    } else {
        env.call_method(
            req_builder,
            jni_str!("build"),
            jni_sig!(() -> org.chromium.net.UrlRequest),
            &[],
        )
    }
    .map_err(|e| jni_err(env, "UrlRequest.build", e))?
    .l()
    .map_err(|e| NetError::Io(format!("UrlRequest: {e}")))?;

    env.call_method(&req, jni_str!("start"), jni_sig!(() -> void), &[])
        .map_err(|e| jni_err(env, "UrlRequest.start", e))?;
    Ok(())
}

fn set_upload(
    env: &mut Env<'_>,
    req_builder: &JObject<'_>,
    body: &[u8],
    exec: &JObject<'_>,
    dex_loader: &JObject<'_>,
    http_engine: bool,
) -> Result<(), NetError> {
    let arr = env
        .byte_array_from_slice(body)
        .map_err(|e| NetError::Io(format!("upload bytes: {e}")))?;
    let class_name = if http_engine {
        "org.rustnet.Shim$HeUpload"
    } else {
        "org.rustnet.Shim$CrUpload"
    };
    let name = env
        .new_string(class_name)
        .map_err(|e| NetError::Io(format!("upload class: {e}")))?;
    let cls_obj = env
        .call_method(
            dex_loader,
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&name)],
        )
        .map_err(|e| jni_err(env, "loadClass upload", e))?
        .l()
        .map_err(|e| NetError::Io(format!("upload Class: {e}")))?;
    let cls = env
        .cast_local::<JClass>(cls_obj)
        .map_err(|e| jni_err(env, "upload JClass", e))?;
    let upload = env
        .new_object(&cls, jni_sig!(([byte]) -> void), &[JValue::from(&arr)])
        .map_err(|e| jni_err(env, "Upload.new", e))?;

    if http_engine {
        env.call_method(
            req_builder,
            jni_str!("setUploadDataProvider"),
            jni_sig!(
                (android.net.http.UploadDataProvider, java.util.concurrent.Executor)
                    -> android.net.http.UrlRequest::Builder
            ),
            &[JValue::from(&upload), JValue::from(exec)],
        )
    } else {
        env.call_method(
            req_builder,
            jni_str!("setUploadDataProvider"),
            jni_sig!(
                (org.chromium.net.UploadDataProvider, java.util.concurrent.Executor)
                    -> org.chromium.net.UrlRequest::Builder
            ),
            &[JValue::from(&upload), JValue::from(exec)],
        )
    }
    .map_err(|e| jni_err(env, "setUploadDataProvider", e))?;
    Ok(())
}

fn jni_err(env: &mut Env<'_>, what: &str, e: jni::errors::Error) -> NetError {
    clear_exception(env);
    NetError::Io(format!("{what}: {e}"))
}
