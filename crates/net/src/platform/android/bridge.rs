//! `org.rustnet.NetBridge` via jni 0.22 `bind_java_type!` + embedded DEX.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use jni::objects::{JByteBuffer, JClass, JClassLoader, JObject, JString, JValue};
use jni::refs::LoaderContext;
use jni::sys::{jint, jlong};
use jni::{bind_java_type, jni_sig, jni_str, Env, JavaVM};

use crate::error::NetError;
use crate::options::ClientOptions;
use crate::util::lock;

use super::dex::bridge_loader;
use super::runtime::{app_context, clear_exception};
use super::{NativeRequest, TransferHooks};

bind_java_type! {
    pub NetBridge => "org.rustnet.NetBridge",

    methods {
        static fn start(
            context: JObject,
            hooks_ptr: jlong,
            url: JString,
            method: JString,
            header_names: JObject,
            header_values: JObject,
            body: JObject,
            follow_redirects: bool,
        ),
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

struct BridgeSession {
    hooks: Arc<TransferHooks>,
    finished: AtomicBool,
    wait: Condvar,
    wait_mu: Mutex<()>,
}

impl BridgeSession {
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

fn session_from(ptr: jlong) -> Option<&'static BridgeSession> {
    if ptr == 0 {
        return None;
    }
    // SAFETY: worker holds Arc until Condvar wait completes.
    Some(unsafe { &*(ptr as *const BridgeSession) })
}

impl NetBridgeNativeInterface for NetBridgeAPI {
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
            let n: String = env.get_string(&name)?.into();
            let v: String = env.get_string(&value)?.into();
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
        let jbuf = JByteBuffer::from(buf);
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
            // SAFETY: Java DirectByteBuffer valid for this native call.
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
            let msg: String = env
                .get_string(&message)
                .map(|s| s.into())
                .unwrap_or_else(|_| "NetBridge failure".into());
            s.finish_err(NetError::Io(msg));
        }
        Ok(())
    }
}

pub(crate) fn try_exchange(
    env: &mut Env<'_>,
    request: &NativeRequest,
    hooks: &Arc<TransferHooks>,
    _options: &ClientOptions,
) -> Result<(), NetError> {
    let ctx = app_context(env)?;
    let parent = env
        .call_method(
            ctx.as_ref(),
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("getClassLoader: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("ClassLoader: {e}")))?;

    let loader = bridge_loader(env, &parent)?;
    let name = env
        .new_string("org.rustnet.NetBridge")
        .map_err(|e| NetError::Io(format!("class name: {e}")))?;
    let _cls = env
        .call_method(
            loader.as_ref(),
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::from(&name)],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("loadClass(NetBridge): {e}"))
        })?;

    let class_loader = JClassLoader::from(loader.as_ref());
    let api = NetBridgeAPI::get(env, &LoaderContext::Loader(&class_loader))
        .map_err(|e| NetError::Io(format!("NetBridgeAPI: {e}")))?;

    let session = Arc::new(BridgeSession {
        hooks: Arc::clone(hooks),
        finished: AtomicBool::new(false),
        wait: Condvar::new(),
        wait_mu: Mutex::new(()),
    });
    let ptr = Arc::as_ptr(&session) as jlong;

    let url = env
        .new_string(&request.url)
        .map_err(|e| NetError::Io(format!("url: {e}")))?;
    let method = env
        .new_string(&request.method)
        .map_err(|e| NetError::Io(format!("method: {e}")))?;

    let (names, values) = header_arrays(env, &request.headers)?;
    let body = match &request.body {
        Some(b) if !b.is_empty() => env
            .byte_array_from_slice(b)
            .map_err(|e| NetError::Io(format!("body: {e}")))?,
        _ => env
            .new_byte_array(0)
            .map_err(|e| NetError::Io(format!("empty body: {e}")))?,
    };

    NetBridge::start(
        env,
        ctx.as_ref(),
        ptr,
        &url,
        &method,
        &names,
        &values,
        &body,
        request.follow_redirects,
    )
    .map_err(|e| {
        clear_exception(env);
        let _ = api;
        NetError::Io(format!("NetBridge.start: {e}"))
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
    Ok(())
}

fn header_arrays<'a>(
    env: &mut Env<'a>,
    headers: &[(String, String)],
) -> Result<(JObject<'a>, JObject<'a>), NetError> {
    let n = headers.len() as i32;
    let string_class = env
        .find_class(jni_str!("java/lang/String"))
        .map_err(|e| NetError::Io(format!("String class: {e}")))?;
    let names = env
        .new_object_array(n, &string_class, JObject::null())
        .map_err(|e| NetError::Io(format!("names[]: {e}")))?;
    let values = env
        .new_object_array(n, &string_class, JObject::null())
        .map_err(|e| NetError::Io(format!("values[]: {e}")))?;
    for (i, (k, v)) in headers.iter().enumerate() {
        let jk = env
            .new_string(k)
            .map_err(|e| NetError::Io(format!("hdr name: {e}")))?;
        let jv = env
            .new_string(v)
            .map_err(|e| NetError::Io(format!("hdr value: {e}")))?;
        env.set_object_array_element(&names, i as i32, &jk)
            .map_err(|e| NetError::Io(format!("set name: {e}")))?;
        env.set_object_array_element(&values, i as i32, &jv)
            .map_err(|e| NetError::Io(format!("set value: {e}")))?;
    }
    Ok((names.into(), values.into()))
}

#[allow(dead_code)]
fn _jvm() -> Result<JavaVM, NetError> {
    JavaVM::singleton().map_err(|e| NetError::Io(format!("singleton: {e}")))
}
