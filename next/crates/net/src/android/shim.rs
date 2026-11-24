//! The Java side: the DEX shim's class loader, the typed bindings to `Shim.java`, and the
//! upcalls of its `Callback`.
//!
//! Every `HttpEngine` call is in `Shim.java` (checked by `javac`); Rust calls its static entry
//! points and implements the callback natives. An upcall runs on the app's `Executor`: it
//! reads its arguments, stores into the exchange through the request's `Session`, and returns.

#![expect(non_snake_case, reason = "JNI native method names")]

use std::sync::{Arc, OnceLock};

use jni::{
    Env, jni_sig, jni_str,
    objects::{
        Global, JByteArray, JByteBuffer, JClass, JClassLoader, JObject, JObjectArray, JString,
        JValue,
    },
    refs::LoaderContext,
    sys::{jboolean, jint, jlong},
};

use super::Host;
use crate::{Error, Headers, exchange::Event, httpengine::Session};

/// The shim, compiled from `Shim.java` (`tests/android_shim.rs` checks they match).
const SHIM_DEX: &[u8] = include_bytes!("shim.dex");

#[expect(
    deprecated,
    elided_lifetimes_in_paths,
    clippy::too_many_arguments,
    reason = "jni macro expansion (deprecated std call, elided lifetimes, one arg per Java parameter)"
)]
mod bindings {
    use jni::bind_java_type;

    bind_java_type! {
        pub ShimCallback => "org.rustnet.Shim$Callback",
        native_methods_export = false,
        constructors {
            fn new(ptr: jlong, bodyless: jboolean),
        },
        native_methods {
            static fn nOnResponse(
                ptr: jlong,
                status: jint,
                headers: JString[],
                protocol: JString,
                redirect: jboolean,
            ) -> jboolean,
            static fn nOnBody(ptr: jlong, buf: JByteBuffer, len: jint) -> jboolean,
            static fn nOnSuccess(ptr: jlong),
            static fn nOnFailure(ptr: jlong, code: jint, message: JString),
            static fn nOnCanceled(ptr: jlong),
        },
    }

    bind_java_type! {
        pub Shim => "org.rustnet.Shim",
        type_map = {
            ShimCallback => "org.rustnet.Shim$Callback",
        },
        methods {
            static fn engine(context: android.content.Context) -> android.net.http.HttpEngine,
            static fn shutdown(
                engine: android.net.http.HttpEngine,
                executor: java.util.concurrent.Executor,
            ),
            static fn request(
                engine: android.net.http.HttpEngine,
                executor: java.util.concurrent.Executor,
                callback: ShimCallback,
                url: JString,
                method: JString,
                headers: JString[],
                body: jbyte[],
                priority: jint,
                tagged: jboolean,
                tag: jint,
            ) -> android.net.http.UrlRequest,
        },
    }
}
use bindings::{Shim, ShimAPI, ShimCallback, ShimCallbackAPI, ShimCallbackNativeInterface};

/// Loads `Shim` and `Shim$Callback` from the DEX and registers the natives. A descriptor that
/// does not match `Shim.java` fails here; so does a device without `android.net.http`.
pub(super) fn load(env: &mut Env<'_>, context: &JObject<'_>) -> Result<(), jni::errors::Error> {
    let parent = env
        .call_method(
            context,
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )?
        .l()?;
    let dex = env.byte_array_from_slice(SHIM_DEX)?;
    let buffer = env
        .call_static_method(
            jni_str!("java/nio/ByteBuffer"),
            jni_str!("wrap"),
            jni_sig!(([byte]) -> java.nio.ByteBuffer),
            &[JValue::from(&dex)],
        )?
        .l()?;
    let loader = env.new_object(
        jni_str!("dalvik/system/InMemoryDexClassLoader"),
        jni_sig!((java.nio.ByteBuffer, java.lang.ClassLoader) -> void),
        &[JValue::from(&buffer), JValue::from(&parent)],
    )?;
    let loader = env.cast_local::<JClassLoader<'_>>(loader)?;
    let loader = LoaderContext::Loader(&loader);
    ShimCallbackAPI::get(env, &loader)?;
    ShimAPI::get(env, &loader)?;
    Ok(())
}

/// The process's `HttpEngine`.
pub(super) fn engine(
    env: &mut Env<'_>,
    context: &JObject<'_>,
) -> Result<Global<JObject<'static>>, jni::errors::Error> {
    let engine = Shim::engine(env, context)?;
    env.new_global_ref(&engine)
}

/// Asks the app's executor to shut `engine` down.
pub(super) fn shutdown(
    env: &mut Env<'_>,
    engine: &Global<JObject<'static>>,
    executor: &Global<JObject<'static>>,
) -> Result<(), jni::errors::Error> {
    let engine = env.new_local_ref(engine)?;
    let executor = env.new_local_ref(executor)?;
    Shim::shutdown(env, &engine, &executor)
}

/// A request to start.
pub(super) struct Call<'a> {
    pub(super) method: &'static str,
    pub(super) url: &'a str,
    pub(super) headers: Vec<(&'a str, &'a str)>,
    pub(super) body: Option<&'a [u8]>,
    pub(super) priority: jint,
    pub(super) tag: Option<jint>,
}

/// Builds and starts one `UrlRequest` whose callbacks feed `session`. The Java `Callback`,
/// which resumes and cancels the request, is in `handle` before the request starts.
pub(super) fn start(
    env: &mut Env<'_>,
    host: &Host,
    session: &Arc<Session>,
    call: &Call<'_>,
    handle_cell: &OnceLock<Global<JObject<'static>>>,
) -> Result<(), jni::errors::Error> {
    env.with_local_frame(16 + call.headers.len() * 2, |env| {
        let lease = Lease::new(session);
        let flat = JObjectArray::<JString<'_>>::new(env, call.headers.len() * 2, JString::null())?;
        for (i, (name, value)) in call.headers.iter().enumerate() {
            let (name, value) = (env.new_string(name)?, env.new_string(value)?);
            flat.set_element(env, 2 * i, &name)?;
            flat.set_element(env, 2 * i + 1, &value)?;
        }
        let body = match call.body {
            Some(body) => env.byte_array_from_slice(body)?,
            None => JByteArray::null(),
        };
        let callback = ShimCallback::new(env, lease.0, call.method == "HEAD")?;
        let url = env.new_string(call.url)?;
        let method = env.new_string(call.method)?;
        let engine = env.new_local_ref(&host.engine)?;
        let executor = env.new_local_ref(&host.executor)?;
        let request = Shim::request(
            env,
            &engine,
            &executor,
            &callback,
            &url,
            &method,
            &flat,
            &body,
            call.priority,
            call.tag.is_some(),
            call.tag.unwrap_or(0),
        )?;
        let handle = env.new_global_ref(AsRef::<JObject<'_>>::as_ref(&callback))?;
        // Before `start`: the first callback may cancel the exchange at once, on another thread.
        let _ = handle_cell.set(handle);
        // On failure the lease drops: nothing will call back.
        env.call_method(&request, jni_str!("start"), jni_sig!(() -> void), &[])?;
        lease.hand_over(); // the terminal callback owns it now
        Ok(())
    })
}

/// Runs the exchange's `event` on the request's `Callback`: `resume()` reads on, `cancel()`
/// aborts the transfer. Neither waits for the engine. An error means the request had already
/// ended (a `Resume` that lost the race with the end of the transfer): nothing to do.
pub(super) fn control(host: &Host, callback: &Global<JObject<'static>>, event: Event) {
    let _ = host.vm.attach_current_thread(|env| {
        let method = match event {
            Event::Resume => jni_str!("resume"),
            Event::Cancel => jni_str!("cancel"),
        };
        env.call_method(callback, method, jni_sig!(() -> void), &[])
            .map(drop)
    });
}

/// One strong count of a [`Session`] handed to Java as a `jlong`. Dropping the lease
/// reclaims it; [`Self::hand_over`] leaves it to the single terminal native callback
/// (`nOnSuccess` / `nOnFailure` / `nOnCanceled`).
struct Lease(jlong);

impl Lease {
    fn new(session: &Arc<Session>) -> Self {
        Self(Arc::into_raw(Arc::clone(session)) as jlong)
    }

    fn hand_over(self) {
        std::mem::forget(self);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // SAFETY: not handed over (that forgets the lease): nothing else will reclaim this
        // count.
        drop(unsafe { reclaim(self.0) });
    }
}

/// The session behind a callback's `ptr`, for that callback's duration.
///
/// # Safety
///
/// `ptr` is 0 or a [`Lease`] handed over to the `UrlRequest` whose non-terminal callback this
/// is: the lease's strong count lives until that request's single terminal callback
/// ([`reclaim`]), and `HttpEngine` serializes one request's callbacks, so the borrow (which
/// must not leave the callback) ends before the reclaim.
unsafe fn session_ref<'a>(ptr: jlong) -> Option<&'a Session> {
    // SAFETY: per the contract, a live strong count backs `ptr`.
    (ptr != 0).then(|| unsafe { &*(ptr as *const Session) })
}

/// Takes back the strong count a [`Lease`] leaked.
///
/// # Safety
///
/// `ptr` is 0 or a lease's count not reclaimed yet; each count is reclaimed exactly once: by
/// the request's terminal callback after [`Lease::hand_over`], else by the lease's own drop.
unsafe fn reclaim(ptr: jlong) -> Option<Arc<Session>> {
    // SAFETY: per the contract, this is the count's one reclaim.
    (ptr != 0).then(|| unsafe { Arc::from_raw(ptr as *const Session) })
}

/// The flat `[name, value, ...]` Java array as headers; the inner error is a field the
/// stack's `Headers` refuse.
fn read_headers(
    env: &mut Env<'_>,
    flat: &JObjectArray<'_, JString<'_>>,
) -> Result<Result<Headers, Error>, jni::errors::Error> {
    let mut headers = Headers::new();
    if flat.is_null() {
        return Ok(Ok(headers));
    }
    for i in (0..flat.len(env)?.saturating_sub(1)).step_by(2) {
        let name = flat.get_element(env, i)?.try_to_string(env)?;
        let value = flat.get_element(env, i + 1)?.try_to_string(env)?;
        if let Err(error) = headers.append(&name, &value) {
            return Ok(Err(error));
        }
    }
    Ok(Ok(headers))
}

fn read_string(env: &mut Env<'_>, s: &JString<'_>) -> Result<String, jni::errors::Error> {
    if s.is_null() {
        Ok(String::new())
    } else {
        s.try_to_string(env)
    }
}

impl ShimCallbackNativeInterface for ShimCallbackAPI {
    type Error = jni::errors::Error;

    fn nOnResponse<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        status: jint,
        headers: JObjectArray<'l, JString<'l>>,
        protocol: JString<'l>,
        redirect: jboolean,
    ) -> Result<jboolean, Self::Error> {
        // SAFETY: a non-terminal callback of the request `ptr` was lent to.
        let Some(session) = (unsafe { session_ref(ptr) }) else {
            return Ok(false);
        };
        let headers = read_headers(env, &headers)?;
        let protocol = read_string(env, &protocol)?;
        // Last: a head the exchange rejects cancels the transfer, which attaches this thread
        // again, so `env` is not used after it.
        Ok(if redirect {
            session.redirect(status, &protocol, headers)
        } else {
            session.respond(status, &protocol, headers)
        })
    }

    fn nOnBody<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        buf: JByteBuffer<'l>,
        len: jint,
    ) -> Result<jboolean, Self::Error> {
        // SAFETY: a non-terminal callback of the request `ptr` was lent to.
        let Some(session) = (unsafe { session_ref(ptr) }) else {
            return Ok(false);
        };
        let addr = env.get_direct_buffer_address(&buf)?;
        let len = (len.max(0) as usize).min(env.get_direct_buffer_capacity(&buf)?);
        // SAFETY: `addr` is a live direct buffer with at least `len` readable bytes; Java
        // neither reads into it nor frees it until this call has returned (a resume reads
        // only after the exchange has taken these bytes).
        let bytes = unsafe { std::slice::from_raw_parts(addr, len) };
        Ok(session.body(bytes))
    }

    fn nOnSuccess<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        // SAFETY: the request's terminal callback: the lease's one reclaim.
        if let Some(session) = unsafe { reclaim(ptr) } {
            session.success();
        }
        Ok(())
    }

    fn nOnFailure<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        code: jint,
        message: JString<'l>,
    ) -> Result<(), Self::Error> {
        // SAFETY: the request's terminal callback: the lease's one reclaim.
        if let Some(session) = unsafe { reclaim(ptr) } {
            let message = read_string(env, &message).unwrap_or_default();
            session.failure(code, &message);
        }
        Ok(())
    }

    fn nOnCanceled<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        // SAFETY: the request's terminal callback: the lease's one reclaim.
        if let Some(session) = unsafe { reclaim(ptr) } {
            session.canceled();
        }
        Ok(())
    }
}
