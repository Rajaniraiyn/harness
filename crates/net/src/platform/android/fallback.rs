//! Blocking `openConnection` fallback when UrlRequest engines are unavailable.

use std::sync::{Mutex, OnceLock};

use jni::objects::{Global, JObject};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint};
use jni::{bind_java_type, jni_sig, jni_str, Env};

use crate::error::NetError;
use crate::options::{ClientOptions, ProxyOptions};
use crate::util::lock;

use super::runtime::{app_context, clear_exception};
use super::{NativeRequest, TransferHooks};

bind_java_type! {
    pub JavaUrl => "java.net.URL",
    constructors {
        fn new(spec: JString),
    },
    methods {
        fn open_connection() -> JObject,
        fn open_connection_via_proxy {
            name = "openConnection",
            sig = (proxy: JObject) -> JObject,
        },
    },
}

bind_java_type! {
    pub HttpURLConnection => "java.net.HttpURLConnection",
    methods {
        fn set_request_method(method: JString),
        fn set_do_output(value: jboolean),
        fn set_do_input(value: jboolean),
        fn set_instance_follow_redirects(follow: jboolean),
        fn set_connect_timeout(timeout_ms: jint),
        fn set_read_timeout(timeout_ms: jint),
        fn set_request_property(key: JString, value: JString),
        fn connect(),
        fn get_response_code() -> jint,
        fn get_header_field_key(index: jint) -> JString,
        fn get_header_field(index: jint) -> JString,
        fn get_input_stream() -> JObject,
        fn get_error_stream() -> JObject,
        fn get_output_stream() -> JObject,
        fn disconnect(),
    },
}

bind_java_type! {
    pub JInputStream => "java.io.InputStream",
    methods {
        fn read(buf: jbyte[]) -> jint,
        fn close(),
    },
}

bind_java_type! {
    pub JOutputStream => "java.io.OutputStream",
    methods {
        fn write(buf: jbyte[]),
        fn flush(),
        fn close(),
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
    pub HttpEngine => "android.net.http.HttpEngine",
    type_map = { JavaUrl => java.net.URL },
    methods {
        fn open_connection(url: JavaUrl) -> JObject,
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

bind_java_type! {
    pub CronetEngine => "org.chromium.net.CronetEngine",
    type_map = { JavaUrl => java.net.URL },
    methods {
        fn open_connection(url: JavaUrl) -> JObject,
    },
}

static HTTP_ENGINE: OnceLock<Mutex<Option<Global<JObject<'static>>>>> = OnceLock::new();
static CRONET_ENGINE: OnceLock<Mutex<Option<Global<JObject<'static>>>>> = OnceLock::new();

pub(crate) fn try_open_connection(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &TransferHooks,
    _options: &ClientOptions,
) -> Result<(), NetError> {
    let _ = JavaUrlAPI::get(env, &LoaderContext::None);
    let _ = HttpURLConnectionAPI::get(env, &LoaderContext::None);
    let _ = JInputStreamAPI::get(env, &LoaderContext::None);
    let _ = JOutputStreamAPI::get(env, &LoaderContext::None);

    let url_str = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(format!("url string: {e}")))?;
    let java_url = JavaUrl::new(env, &url_str).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("java.net.URL: {e}"))
    })?;

    let conn_obj = open_connection(env, &java_url, &request.proxy)?;
    let conn = env.cast_local::<HttpURLConnection>(conn_obj).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("HttpURLConnection cast: {e}"))
    })?;

    let result = run_connection(env, &conn, request, hooks);
    let _ = conn.disconnect(env);
    result
}

fn open_connection<'a>(
    env: &mut Env<'a>,
    url: &JavaUrl<'a>,
    proxy: &ProxyOptions,
) -> Result<JObject<'a>, NetError> {
    if let Ok(conn) = try_http_engine(env, url) {
        return Ok(conn);
    }
    if let Ok(conn) = try_cronet(env, url) {
        return Ok(conn);
    }
    match proxy {
        ProxyOptions::None => {
            let no_proxy = env
                .get_static_field(
                    jni_str!("java/net/Proxy"),
                    jni_str!("NO_PROXY"),
                    jni_sig!(java.net.Proxy),
                )
                .map_err(|e| {
                    clear_exception(env);
                    NetError::Io(format!("Proxy.NO_PROXY: {e}"))
                })?
                .l()
                .map_err(|e| NetError::Io(format!("NO_PROXY: {e}")))?;
            url.open_connection_via_proxy(env, &no_proxy).map_err(|e| {
                clear_exception(env);
                NetError::Io(format!("URL.openConnection(NO_PROXY): {e}"))
            })
        }
        _ => url.open_connection(env).map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("URL.openConnection: {e}"))
        }),
    }
}

fn try_http_engine<'a>(env: &mut Env<'a>, url: &JavaUrl<'a>) -> Result<JObject<'a>, NetError> {
    let slot = HTTP_ENGINE.get_or_init(|| Mutex::new(None));
    if lock(slot).is_none() {
        let _ = HttpEngineBuilderAPI::get(env, &LoaderContext::None).map_err(|_| {
            clear_exception(env);
            NetError::Unsupported("android.net.http.HttpEngine")
        })?;
        let _ = HttpEngineAPI::get(env, &LoaderContext::None).map_err(|_| {
            clear_exception(env);
            NetError::Unsupported("android.net.http.HttpEngine")
        })?;
        let ctx = app_context(env)?;
        let builder = HttpEngineBuilder::new(env, ctx.as_ref()).map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("HttpEngine.Builder: {e}"))
        })?;
        let engine_obj = builder.build(env).map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("HttpEngine.build: {e}"))
        })?;
        let global = env
            .new_global_ref(&engine_obj)
            .map_err(|e| NetError::Io(format!("HttpEngine global: {e}")))?;
        *lock(slot) = Some(global);
    }

    let local = {
        let guard = lock(slot);
        let engine = guard
            .as_ref()
            .ok_or(NetError::Unsupported("android.net.http.HttpEngine"))?;
        env.new_local_ref(engine)
            .map_err(|e| NetError::Io(format!("HttpEngine local: {e}")))?
    };
    let eng = env.cast_local::<HttpEngine>(local).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("HttpEngine: {e}"))
    })?;
    eng.open_connection(env, url).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("HttpEngine.openConnection: {e}"))
    })
}

fn try_cronet<'a>(env: &mut Env<'a>, url: &JavaUrl<'a>) -> Result<JObject<'a>, NetError> {
    let slot = CRONET_ENGINE.get_or_init(|| Mutex::new(None));
    if lock(slot).is_none() {
        let _ = CronetEngineBuilderAPI::get(env, &LoaderContext::None).map_err(|_| {
            clear_exception(env);
            NetError::Unsupported("org.chromium.net.CronetEngine")
        })?;
        let _ = CronetEngineAPI::get(env, &LoaderContext::None).map_err(|_| {
            clear_exception(env);
            NetError::Unsupported("org.chromium.net.CronetEngine")
        })?;
        let ctx = app_context(env)?;
        let builder = CronetEngineBuilder::new(env, ctx.as_ref()).map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("CronetEngine.Builder: {e}"))
        })?;
        let engine_obj = builder.build(env).map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("CronetEngine.build: {e}"))
        })?;
        let global = env
            .new_global_ref(&engine_obj)
            .map_err(|e| NetError::Io(format!("CronetEngine global: {e}")))?;
        *lock(slot) = Some(global);
    }

    let local = {
        let guard = lock(slot);
        let engine = guard
            .as_ref()
            .ok_or(NetError::Unsupported("org.chromium.net.CronetEngine"))?;
        env.new_local_ref(engine)
            .map_err(|e| NetError::Io(format!("CronetEngine local: {e}")))?
    };
    let eng = env.cast_local::<CronetEngine>(local).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("CronetEngine: {e}"))
    })?;
    eng.open_connection(env, url).map_err(|e| {
        clear_exception(env);
        NetError::Io(format!("CronetEngine.openConnection: {e}"))
    })
}

fn run_connection(
    env: &mut Env<'_>,
    conn: &HttpURLConnection<'_>,
    request: &NativeRequest,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(format!("method: {e}")))?;
    conn.set_request_method(env, &method)
        .map_err(|e| jni_err(env, "setRequestMethod", e))?;
    conn.set_do_input(env, jni::sys::JNI_TRUE as jboolean)
        .map_err(|e| jni_err(env, "setDoInput", e))?;
    conn.set_instance_follow_redirects(env, request.follow_redirects as jboolean)
        .map_err(|e| jni_err(env, "setInstanceFollowRedirects", e))?;

    if let Some(ms) = request.timeout_ms {
        let t = ms.min(i32::MAX as u64) as jint;
        let _ = conn.set_connect_timeout(env, t);
        let _ = conn.set_read_timeout(env, t);
    }

    for (k, v) in &request.headers {
        let jk = env
            .new_string(k)
            .map_err(|e| NetError::Io(format!("hdr name: {e}")))?;
        let jv = env
            .new_string(v)
            .map_err(|e| NetError::Io(format!("hdr value: {e}")))?;
        conn.set_request_property(env, &jk, &jv)
            .map_err(|e| jni_err(env, "setRequestProperty", e))?;
    }

    if let Some(body) = &request.body {
        if !body.is_empty() {
            conn.set_do_output(env, jni::sys::JNI_TRUE as jboolean)
                .map_err(|e| jni_err(env, "setDoOutput", e))?;
            let arr = env
                .byte_array_from_slice(body)
                .map_err(|e| NetError::Io(format!("body bytes: {e}")))?;
            let out_obj = conn
                .get_output_stream(env)
                .map_err(|e| jni_err(env, "getOutputStream", e))?;
            let out = env
                .cast_local::<JOutputStream>(out_obj)
                .map_err(|e| jni_err(env, "OutputStream", e))?;
            out.write(env, &arr)
                .map_err(|e| jni_err(env, "OutputStream.write", e))?;
            out.flush(env)
                .map_err(|e| jni_err(env, "OutputStream.flush", e))?;
            let _ = out.close(env);
        }
    }

    conn.connect(env)
        .map_err(|e| jni_err(env, "connect", e))?;

    let code = conn
        .get_response_code(env)
        .map_err(|e| jni_err(env, "getResponseCode", e))?;
    hooks.on_status(code as u16);

    let mut i: jint = 0;
    loop {
        let key = conn
            .get_header_field_key(env, i)
            .map_err(|e| jni_err(env, "getHeaderFieldKey", e))?;
        let val = conn
            .get_header_field(env, i)
            .map_err(|e| jni_err(env, "getHeaderField", e))?;
        if key.is_null() && val.is_null() {
            break;
        }
        if !key.is_null() && !val.is_null() {
            let name = key
                .try_to_string(env)
                .map_err(|e| NetError::Io(format!("hdr key: {e}")))?;
            let value = val
                .try_to_string(env)
                .map_err(|e| NetError::Io(format!("hdr val: {e}")))?;
            hooks.on_header(&name, &value);
        }
        i = i.saturating_add(1);
        if i > 512 {
            break;
        }
    }
    hooks.on_headers_done();

    let stream_obj = if code >= 400 {
        let err = conn.get_error_stream(env).ok().filter(|o| !o.is_null());
        match err {
            Some(o) => o,
            None => conn
                .get_input_stream(env)
                .map_err(|e| jni_err(env, "getInputStream", e))?,
        }
    } else {
        conn.get_input_stream(env)
            .map_err(|e| jni_err(env, "getInputStream", e))?
    };

    if !stream_obj.is_null() {
        let stream = env
            .cast_local::<JInputStream>(stream_obj)
            .map_err(|e| jni_err(env, "InputStream", e))?;
        read_body(env, &stream, hooks)?;
        let _ = stream.close(env);
    }

    hooks.on_success();
    Ok(())
}

fn read_body(
    env: &mut Env<'_>,
    stream: &JInputStream<'_>,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
    let buf = env
        .new_byte_array(16 * 1024)
        .map_err(|e| NetError::Io(format!("read buf: {e}")))?;
    loop {
        if hooks.is_paused() {
            std::thread::sleep(std::time::Duration::from_millis(2));
            continue;
        }
        let n = stream
            .read(env, &buf)
            .map_err(|e| jni_err(env, "InputStream.read", e))?;
        if n <= 0 {
            break;
        }
        let mut chunk = vec![0i8; n as usize];
        buf.get_region(env, 0, &mut chunk)
            .map_err(|e| NetError::Io(format!("byte[] region: {e}")))?;
        // SAFETY: HTTP body bytes; jbyte is i8, same bit pattern as u8.
        let bytes = unsafe { &*(&chunk[..] as *const [i8] as *const [u8]) };
        hooks.on_body_bytes(bytes);
    }
    Ok(())
}

fn jni_err(env: &mut Env<'_>, what: &str, e: jni::errors::Error) -> NetError {
    clear_exception(env);
    NetError::Io(format!("{what}: {e}"))
}
