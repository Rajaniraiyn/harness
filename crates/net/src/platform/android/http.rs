//! HttpEngine UrlRequest (DEX shim) → Cronet/URL `openConnection` fallback.

#![allow(non_snake_case)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use jni::objects::{Global, JByteBuffer, JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::{bind_java_type, jni_sig, jni_str, Env};

use crate::error::NetError;
use crate::options::{ClientOptions, ProxyOptions};
use crate::util::lock;

use super::dex::shim_loader;
use super::runtime::{app_context, clear_exception, java_vm};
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
        static extern fn nOnBody(ptr: jlong, buf: JObject),
        static extern fn nOnSuccess(ptr: jlong),
        static extern fn nOnFailure(ptr: jlong, message: JString),
    },
}

static ENGINE: OnceLock<Mutex<Option<Global<JObject<'static>>>>> = OnceLock::new();

struct Session {
    hooks: Arc<TransferHooks>,
    done: AtomicBool,
    wait: Condvar,
    mu: Mutex<()>,
}

impl Session {
    fn finish_ok(&self) {
        if self
            .done
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.hooks.on_success();
            let _g = lock(&self.mu);
            self.wait.notify_all();
        }
    }

    fn finish_err(&self, err: NetError) {
        if self
            .done
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.hooks.on_failure(err);
            let _g = lock(&self.mu);
            self.wait.notify_all();
        }
    }
}

fn session(ptr: jlong) -> Option<&'static Session> {
    (ptr != 0).then(|| unsafe { &*(ptr as *const Session) })
}

impl ShimCallbackNativeInterface for ShimCallbackAPI {
    type Error = jni::errors::Error;

    fn nOnStatus<'l>(
        _: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        code: jint,
    ) -> Result<(), Self::Error> {
        if let Some(s) = session(ptr) {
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
        if let Some(s) = session(ptr) {
            s.hooks
                .on_header(&name.try_to_string(env)?, &value.try_to_string(env)?);
        }
        Ok(())
    }

    fn nOnHeadersDone<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        if let Some(s) = session(ptr) {
            s.hooks.on_headers_done();
        }
        Ok(())
    }

    fn nOnBody<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        buf: JObject<'l>,
    ) -> Result<(), Self::Error> {
        let Some(s) = session(ptr) else {
            return Ok(());
        };
        let Ok(jbuf) = env.cast_local::<JByteBuffer>(buf) else {
            return Ok(());
        };
        let (Ok(addr), Ok(cap)) = (
            env.get_direct_buffer_address(&jbuf),
            env.get_direct_buffer_capacity(&jbuf),
        ) else {
            return Ok(());
        };
        let pos = env
            .call_method(&jbuf, jni_str!("position"), jni_sig!(() -> jint), &[])
            .ok()
            .and_then(|v| v.i().ok())
            .unwrap_or(0)
            .max(0) as usize;
        let lim = env
            .call_method(&jbuf, jni_str!("limit"), jni_sig!(() -> jint), &[])
            .ok()
            .and_then(|v| v.i().ok())
            .unwrap_or(cap as i32) as usize;
        let end = lim.min(cap);
        if end > pos {
            let slice = unsafe { std::slice::from_raw_parts(addr.add(pos), end - pos) };
            s.hooks.on_body_bytes(slice);
        }
        Ok(())
    }

    fn nOnSuccess<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        if let Some(s) = session(ptr) {
            s.finish_ok();
        }
        Ok(())
    }

    fn nOnFailure<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        message: JString<'l>,
    ) -> Result<(), Self::Error> {
        if let Some(s) = session(ptr) {
            let msg = message
                .try_to_string(env)
                .unwrap_or_else(|_| "request failed".into());
            s.finish_err(NetError::Io(msg));
        }
        Ok(())
    }
}

pub(crate) fn start(
    request: NativeRequest,
    hooks: Arc<TransferHooks>,
    _options: ClientOptions,
) -> Result<(), NetError> {
    let _ = java_vm()?;
    thread::Builder::new()
        .name("net-android-http".into())
        .spawn(move || {
            let vm = match java_vm() {
                Ok(v) => v,
                Err(e) => {
                    hooks.on_failure(e);
                    return;
                }
            };
            let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                if let Err(e) = exchange(env, &request, &hooks) {
                    hooks.on_failure(e);
                }
                Ok(())
            });
            if let Err(e) = r {
                hooks.on_failure(NetError::Io(format!("attach: {e}")));
            }
        })
        .map_err(|e| NetError::Io(format!("spawn: {e}")))?;
    Ok(())
}

fn exchange(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
) -> Result<(), NetError> {
    if try_url_request(env, request, hooks).is_ok() {
        return Ok(());
    }
    clear_exception(env);
    open_connection(env, request, hooks)
}

fn try_url_request(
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
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;

    let loader_g = shim_loader(env, &parent)?;
    let loader_local = env
        .new_local_ref(loader_g.as_ref())
        .map_err(|e| NetError::Io(e.to_string()))?;
    let class_loader = env
        .cast_local::<JClassLoader>(loader_local)
        .map_err(|e| jerr(env, e))?;
    let lc = LoaderContext::Loader(&class_loader);
    let _ = ShimCallbackAPI::get(env, &lc).map_err(|e| jerr(env, e))?;

    // Ensure nested classes are loadable.
    for name in ["org.rustnet.Shim$Callback", "org.rustnet.Shim$Upload"] {
        let jn = env.new_string(name).map_err(|e| NetError::Io(e.to_string()))?;
        env.call_method(
            loader_g.as_ref(),
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&jn)],
        )
        .map_err(|e| jerr(env, e))?;
    }

    let engine = http_engine(env, ctx.as_ref())?;
    let session = Arc::new(Session {
        hooks: Arc::clone(hooks),
        done: AtomicBool::new(false),
        wait: Condvar::new(),
        mu: Mutex::new(()),
    });
    let ptr = Arc::as_ptr(&session) as jlong;
    let follow = u8::from(request.follow_redirects) as jboolean;

    let cb = ShimCallback::new(env, ptr, follow).map_err(|e| jerr(env, e))?;
    let url = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(e.to_string()))?;
    let exec = env
        .call_static_method(
            jni_str!("java/util/concurrent/Executors"),
            jni_str!("newSingleThreadExecutor"),
            jni_sig!(() -> java.util.concurrent.ExecutorService),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;

    let builder = env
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
                JValue::from(&exec),
            ],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;

    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(e.to_string()))?;
    env.call_method(
        &builder,
        jni_str!("setHttpMethod"),
        jni_sig!((java.lang.String) -> android.net.http.UrlRequest::Builder),
        &[JValue::from(&method)],
    )
    .map_err(|e| jerr(env, e))?;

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

    if let Some(body) = request.body.as_deref().filter(|b| !b.is_empty()) {
        let arr = env
            .byte_array_from_slice(body)
            .map_err(|e| NetError::Io(e.to_string()))?;
        let name = env
            .new_string("org.rustnet.Shim$Upload")
            .map_err(|e| NetError::Io(e.to_string()))?;
        let cls = env
            .call_method(
                loader_g.as_ref(),
                jni_str!("loadClass"),
                jni_sig!((java.lang.String) -> java.lang.Class),
                &[JValue::from(&name)],
            )
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| NetError::Io(e.to_string()))?;
        let cls = env.cast_local::<JClass>(cls).map_err(|e| jerr(env, e))?;
        let upload = env
            .new_object(&cls, jni_sig!(([byte]) -> void), &[JValue::from(&arr)])
            .map_err(|e| jerr(env, e))?;
        env.call_method(
            &builder,
            jni_str!("setUploadDataProvider"),
            jni_sig!(
                (android.net.http.UploadDataProvider, java.util.concurrent.Executor)
                    -> android.net.http.UrlRequest::Builder
            ),
            &[JValue::from(&upload), JValue::from(&exec)],
        )
        .map_err(|e| jerr(env, e))?;
    }

    let req = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!(() -> android.net.http.UrlRequest),
            &[],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| NetError::Io(e.to_string()))?;
    env.call_method(&req, jni_str!("start"), jni_sig!(() -> void), &[])
        .map_err(|e| jerr(env, e))?;

    {
        let mut g = lock(&session.mu);
        while !session.done.load(Ordering::Acquire) {
            g = session.wait.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
    drop(session);
    let _ = env.call_method(&exec, jni_str!("shutdown"), jni_sig!(() -> void), &[]);
    Ok(())
}

fn http_engine<'a>(env: &mut Env<'a>, ctx: &JObject<'_>) -> Result<JObject<'a>, NetError> {
    let slot = ENGINE.get_or_init(|| Mutex::new(None));
    if lock(slot).is_none() {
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
        *lock(slot) = Some(
            env.new_global_ref(&engine)
                .map_err(|e| NetError::Io(e.to_string()))?,
        );
    }
    let guard = lock(slot);
    let g = guard
        .as_ref()
        .ok_or(NetError::Unsupported("HttpEngine"))?;
    env.new_local_ref(g)
        .map_err(|e| NetError::Io(e.to_string()))
}

fn open_connection(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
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
        _ => env.call_method(
            &url,
            jni_str!("openConnection"),
            jni_sig!(() -> java.net.URLConnection),
            &[],
        ),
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
        .call_method(&conn, jni_str!("getResponseCode"), jni_sig!(() -> jint), &[])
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
                &ks.try_to_string(env).map_err(|e| NetError::Io(e.to_string()))?,
                &vs.try_to_string(env).map_err(|e| NetError::Io(e.to_string()))?,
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
        let buf = env
            .new_byte_array(16 * 1024)
            .map_err(|e| NetError::Io(e.to_string()))?;
        loop {
            if hooks.is_paused() {
                thread::sleep(std::time::Duration::from_millis(2));
                continue;
            }
            let n = env
                .call_method(
                    &stream,
                    jni_str!("read"),
                    jni_sig!(([byte]) -> jint),
                    &[JValue::from(&buf)],
                )
                .map_err(|e| jerr(env, e))?
                .i()
                .map_err(|e| NetError::Io(e.to_string()))?;
            if n <= 0 {
                break;
            }
            let mut chunk = vec![0i8; n as usize];
            buf.get_region(env, 0, &mut chunk)
                .map_err(|e| NetError::Io(e.to_string()))?;
            let bytes = unsafe { &*(&chunk[..] as *const [i8] as *const [u8]) };
            hooks.on_body_bytes(bytes);
        }
        let _ = env.call_method(&stream, jni_str!("close"), jni_sig!(() -> void), &[]);
    }

    let _ = env.call_method(&conn, jni_str!("disconnect"), jni_sig!(() -> void), &[]);
    hooks.on_success();
    Ok(())
}

fn jerr(env: &mut Env<'_>, e: jni::errors::Error) -> NetError {
    clear_exception(env);
    NetError::Io(e.to_string())
}
