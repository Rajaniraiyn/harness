//! `HttpEngine` `UrlRequest` (DEX shim) → `URL.openConnection` fallback.
//!
//! Every `HttpEngine` call is in `Shim.java` (checked by `javac`); Rust
//! calls its two static entry points and implements the callback natives.
//! JNI work for flow control / cancellation runs on one dedicated control
//! thread ([`signal`]), never on the consumer's executor thread.
//!
//! Shared policies are applied at each hop on both paths: redirects go
//! through [`policy::redirect`] (hop limit, method rewrite, credential
//! stripping), and cookies through a URI-aware `CookieHandler.get` / `put`
//! with the hop's own URL. The process-wide `CookieHandler` is never
//! replaced.

#![expect(non_snake_case, reason = "JNI native method names")]

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;

use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri, Version, header};
use jni::objects::{
    Global, JByteBuffer, JClass, JClassLoader, JObject, JObjectArray, JString, JValue,
};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::{Env, jni_sig, jni_str};

use super::runtime::{clear_exception, is_missing_class, java_vm, jerr, pending_exception_class};
use super::{JavaRefs, NativeRequest, TransferHooks};
use crate::error::NetError;
use crate::options::{ClientOptions, HttpVersionPref, NetworkAccess};
use crate::platform::{Prepared, millis};
use crate::policy::{self, CustomProxy, ProxyOptions, ProxyUrl};
use crate::reactor::{HeadInfo, expected_len};
use crate::util::{lock, try_append_header_bytes};

use super::dex::shim_loader;

/// Read buffer for the `HttpURLConnection` fallback.
const READ_BUF: usize = 32 * 1024;

/// Null `jobject` argument.
static NULL: JObject<'static> = JObject::null();

#[expect(
    deprecated,
    elided_lifetimes_in_paths,
    clippy::too_many_arguments,
    reason = "jni macro expansion (deprecated std call, elided lifetimes, one arg per Java parameter)"
)]
mod bindings {
    use jni::bind_java_type;

    bind_java_type! {
        pub JInputStream => "java.io.InputStream",
        methods {
            fn read(buffer: jbyte[]) -> jint,
        },
    }

    bind_java_type! {
        pub ShimCallback => "org.rustnet.Shim$Callback",
        native_methods_export = false,
        constructors {
            fn new(ptr: jlong, bodyless: jboolean),
        },
        native_methods {
            static fn nOnRedirect(
                ptr: jlong,
                url: JString,
                status: jint,
                headers: JString[],
                protocol: JString,
                new_url: JString,
            ) -> jboolean,
            static fn nOnResponse(
                ptr: jlong,
                url: JString,
                status: jint,
                headers: JString[],
                protocol: JString,
            ),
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
            static fn engine(
                context: android.content.Context,
                brotli: jboolean,
                http2: jboolean,
                quic: jboolean,
                storage_path: JString,
            ) -> android.net.http.HttpEngine,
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
                network: android.net.Network,
            ) -> android.net.http.UrlRequest,
        },
    }
}
use bindings::{
    JInputStream, Shim, ShimAPI, ShimCallback, ShimCallbackAPI, ShimCallbackNativeInterface,
};

// ---------------------------------------------------------------------------
// Capability discovery and engines
// ---------------------------------------------------------------------------

/// Shim classes not loaded yet.
const UNKNOWN: u8 = 0;
/// Shim loaded and natives registered: `android.net.http` exists.
const AVAILABLE: u8 = 1;
/// No `android.net.http` on this device, or no shim in this build.
const MISSING: u8 = 2;
/// Set only by [`load_shim`] / [`engine_for`] from linkage errors, never by
/// an ordinary request failure.
static CAPABILITY: AtomicU8 = AtomicU8::new(UNKNOWN);

/// Why a request does not run on `HttpEngine`.
enum Unavailable {
    /// No `android.net.http` / no shim: `HttpURLConnection`, recorded in
    /// [`CAPABILITY`] for the process.
    Missing,
    /// Anything else (e.g. a shim / engine that fails to load or build) is a
    /// request error, never a silent change of backend.
    Error(NetError),
}

impl Unavailable {
    /// From the pending Java exception (cleared) of a failed JNI step.
    fn from_pending(env: &mut Env<'_>, e: &jni::errors::Error) -> Self {
        let class = pending_exception_class(env);
        clear_exception(env);
        if is_missing_class(class.as_deref()) {
            CAPABILITY.store(MISSING, Ordering::Release);
            Self::Missing
        } else {
            Self::Error(NetError::backend(
                "HttpEngine",
                0,
                format!("{}: {e}", class.as_deref().unwrap_or("setup")),
            ))
        }
    }
}

/// Load `Shim` / `Shim$Callback` from the DEX once and register the natives.
fn load_shim(env: &mut Env<'_>, ctx: &JObject<'_>) -> Result<(), Unavailable> {
    match CAPABILITY.load(Ordering::Acquire) {
        AVAILABLE => return Ok(()),
        MISSING => return Err(Unavailable::Missing),
        _ => {}
    }
    let parent = env
        .call_method(
            ctx,
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )
        .and_then(jni::JValueOwned::l)
        .map_err(|e| Unavailable::from_pending(env, &e))?;
    let loader = match shim_loader(env, &parent) {
        Ok(loader) => loader,
        Err(e) => {
            clear_exception(env);
            return Err(Unavailable::Error(e));
        }
    };
    let loader = env
        .cast_local::<JClassLoader<'_>>(loader)
        .map_err(|e| Unavailable::from_pending(env, &e))?;
    let lc = LoaderContext::Loader(&loader);
    // Class load + method IDs + RegisterNatives: a descriptor that does not
    // match Shim.java fails here, loudly (NoSuchMethodError is not "missing").
    ShimCallbackAPI::get(env, &lc).map_err(|e| Unavailable::from_pending(env, &e))?;
    ShimAPI::get(env, &lc).map_err(|e| Unavailable::from_pending(env, &e))?;
    CAPABILITY.store(AVAILABLE, Ordering::Release);
    Ok(())
}

/// Engine-level settings: clients share an engine only when all of these match.
#[derive(PartialEq, Eq)]
struct EngineKey {
    brotli: bool,
    http2: bool,
    quic: bool,
    store: Option<PathBuf>,
}

impl EngineKey {
    fn of(o: &ClientOptions) -> Self {
        let (http2, quic) = match o.http_version {
            HttpVersionPref::Http1 => (false, false),
            HttpVersionPref::Http2 => (true, false),
            _ => (true, true),
        };
        Self {
            brotli: o.decompress,
            http2,
            quic,
            store: o.alt_svc_dir.clone(),
        }
    }
}

struct EngineEntry {
    key: EngineKey,
    /// Storage directory this engine owns (Cronet allows one engine per
    /// directory), until its shutdown has finished.
    store: Option<String>,
    /// Dead once the last client and request let go; the entry goes when
    /// the engine's shutdown returns.
    engine: Weak<Engine>,
}

/// Live and retiring engines. Lookups hold no engine alive.
static ENGINES: Mutex<Vec<EngineEntry>> = Mutex::new(Vec::new());

/// One `HttpEngine`, held by the clients whose engine-level settings match
/// (from their first request) and by each request in flight on it. When the
/// last of them lets go it is shut down (`HttpEngine.shutdown`: no active
/// request, never on the engine's network thread, may block until its
/// resources are released) on a short-lived thread of its own: never under
/// the map lock, nor on whatever thread dropped it (an app or UI thread, or
/// an executor thread running a terminal callback).
pub(crate) struct Engine {
    /// `Some` until dropped.
    obj: Option<Global<JObject<'static>>>,
}

impl Engine {
    fn obj(&self) -> &Global<JObject<'static>> {
        self.obj.as_ref().expect("engine used after drop")
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let Some(obj) = self.obj.take() else {
            return;
        };
        // The map entry's identity: its `Weak` still points here.
        let me = std::ptr::from_ref(self).addr();
        let _ = thread::Builder::new()
            .name("net-android-retire".into())
            .spawn(move || {
                if let Ok(vm) = java_vm() {
                    let _: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
                        if env
                            .call_method(&obj, jni_str!("shutdown"), jni_sig!(() -> void), &[])
                            .is_err()
                        {
                            clear_exception(env);
                        }
                        Ok(())
                    });
                }
                drop(obj);
                lock(&ENGINES).retain(|e| e.engine.as_ptr().addr() != me);
            });
    }
}

/// A client's engine, resolved by its first `HttpEngine` request.
#[derive(Default)]
pub(crate) struct ClientEngine(OnceLock<Arc<Engine>>);

impl ClientEngine {
    fn get(
        &self,
        env: &mut Env<'_>,
        ctx: &JObject<'_>,
        options: &ClientOptions,
    ) -> Result<Arc<Engine>, Unavailable> {
        if let Some(e) = self.0.get() {
            return Ok(Arc::clone(e));
        }
        let engine = engine_for(env, ctx, options)?;
        Ok(Arc::clone(self.0.get_or_init(|| engine)))
    }
}

/// The live engine for `options`' engine-level settings, or a new one
/// (`HttpEngine` has no per-request version, Brotli or storage knobs). A
/// storage directory still owned by another engine (also one shutting
/// down) is not shared: this engine is then memory-only.
fn engine_for(
    env: &mut Env<'_>,
    ctx: &JObject<'_>,
    options: &ClientOptions,
) -> Result<Arc<Engine>, Unavailable> {
    load_shim(env, ctx)?;
    let key = EngineKey::of(options);
    let mut engines = lock(&ENGINES);
    if let Some(e) = engines
        .iter()
        .filter(|e| e.key == key)
        .find_map(|e| e.engine.upgrade())
    {
        return Ok(e);
    }
    let built = (|| -> Result<(Global<JObject<'static>>, Option<String>), jni::errors::Error> {
        let store = key
            .store
            .as_deref()
            .and_then(|d| storage_dir(env, ctx, d))
            .filter(|dir| !engines.iter().any(|e| e.store.as_deref() == Some(dir)));
        clear_exception(env);
        let store_j = match &store {
            Some(dir) => env.new_string(dir)?,
            None => JString::null(),
        };
        let engine = Shim::engine(env, ctx, key.brotli, key.http2, key.quic, &store_j)?;
        Ok((env.new_global_ref(&engine)?, store))
    })();
    let (engine, store) = built.map_err(|e| Unavailable::from_pending(env, &e))?;
    let engine = Arc::new(Engine { obj: Some(engine) });
    engines.push(EngineEntry {
        key,
        store,
        engine: Arc::downgrade(&engine),
    });
    Ok(engine)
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

static EXECUTOR: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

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

// ---------------------------------------------------------------------------
// HttpEngine transfer
// ---------------------------------------------------------------------------

/// Where an `HttpEngine` request goes when Java reports `onCanceled`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// Consumer / control-thread cancel (or a failure already reported).
    Cancel,
    /// A redirect the policy does not follow: the 3xx head was delivered.
    Stopped,
    /// Follow by issuing a new request for `Hop::req` (headers changed).
    Reissue,
}

/// Mutable per-hop state of one exchange.
struct Hop {
    req: Prepared,
    /// Redirects followed so far.
    hops: u32,
    /// The current request carries a `Cookie` header from the jar.
    sent_cookie: bool,
    end: End,
}

impl Hop {
    /// `HttpEngine` decodes every coding it knows whatever `Accept-Encoding`
    /// said, and leaves the wire's `Content-Encoding` / `Content-Length`.
    fn head_info(&self) -> HeadInfo {
        HeadInfo {
            url: (self.hops > 0).then(|| self.req.uri.clone()),
            decoded: true,
        }
    }
}

/// State lent to Java for one `UrlRequest` (see [`Lease`]).
struct Session {
    hooks: Arc<TransferHooks>,
    engine: Arc<Engine>,
    options: Arc<ClientOptions>,
    network: Option<Arc<Global<JObject<'static>>>>,
    jar: Option<Arc<Jar>>,
    hop: Mutex<Hop>,
}

/// One strong count of a [`Session`] handed to Java as a `jlong`. Dropping
/// the lease reclaims it; [`Self::hand_over`] leaves it to the single
/// terminal native callback (`nOnSuccess` / `nOnFailure` / `nOnCanceled`).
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
        // SAFETY: not handed over (that forgets the lease): nothing else
        // will reclaim this count.
        drop(unsafe { reclaim(self.0) });
    }
}

/// The session behind a callback's `ptr`, for that callback's duration.
///
/// # Safety
/// `ptr` is 0 or a [`Lease`] handed over to the `UrlRequest` whose
/// non-terminal callback this is: the lease's strong count lives until that
/// request's single terminal callback ([`reclaim`]), and `HttpEngine`
/// serializes one request's callbacks, so the borrow (which must not leave
/// the callback) ends before the reclaim.
unsafe fn session_ref<'a>(ptr: jlong) -> Option<&'a Session> {
    // SAFETY: per the contract, a live strong count backs `ptr`.
    (ptr != 0).then(|| unsafe { &*(ptr as *const Session) })
}

/// Take back the strong count a [`Lease`] leaked.
///
/// # Safety
/// `ptr` is 0 or a lease's count not reclaimed yet; each count is reclaimed
/// exactly once: by the request's terminal callback (`nOnSuccess` /
/// `nOnFailure` / `nOnCanceled`) after [`Lease::hand_over`], else by the
/// lease's own drop.
unsafe fn reclaim(ptr: jlong) -> Option<Arc<Session>> {
    // SAFETY: per the contract, this is the count's one reclaim.
    (ptr != 0).then(|| unsafe { Arc::from_raw(ptr as *const Session) })
}

/// Flat `[name, value, …]` Java array → `HeaderMap` (local refs freed as
/// read); the inner error is a head over [`crate::util::MAX_HEAD_FIELDS`].
fn read_headers(
    env: &mut Env<'_>,
    flat: &JObjectArray<'_, JString<'_>>,
) -> Result<Result<HeaderMap, NetError>, jni::errors::Error> {
    let mut map = HeaderMap::new();
    if flat.is_null() {
        return Ok(Ok(map));
    }
    let n = flat.len(env)?;
    for i in (0..n.saturating_sub(1)).step_by(2) {
        let name = flat.get_element(env, i)?;
        let value = flat.get_element(env, i + 1)?;
        let (k, v) = (name.try_to_string(env)?, value.try_to_string(env)?);
        env.delete_local_ref(name);
        env.delete_local_ref(value);
        if let Err(e) = try_append_header_bytes(&mut map, k.as_bytes(), v.as_bytes()) {
            return Ok(Err(e));
        }
    }
    Ok(Ok(map))
}

fn opt_string(env: &mut Env<'_>, s: &JString<'_>) -> Result<Option<String>, jni::errors::Error> {
    if s.is_null() {
        Ok(None)
    } else {
        s.try_to_string(env).map(Some)
    }
}

impl Session {
    /// One redirect hop (`onRedirectReceived`): `true` = follow natively.
    fn redirect(
        &self,
        env: &mut Env<'_>,
        status: u16,
        headers: HeaderMap,
        version: Option<Version>,
        to: &str,
    ) -> bool {
        let mut hop = lock(&self.hop);
        let credentials =
            |h: &HeaderMap| policy::CREDENTIAL_HEADERS.iter().any(|n| h.contains_key(n));
        let had = credentials(&hop.req.headers);
        let Hop { req, hops, .. } = &mut *hop;
        match policy::follow(req, hops, status, Some(to)) {
            Ok(false) => {
                self.hooks
                    .respond(status, headers, version, hop.head_info());
                hop.end = End::Stopped;
                false
            }
            Err(e) => {
                self.hooks.on_failure(e);
                false
            }
            Ok(true) => {
                // HttpEngine's own follow rewrites the method exactly as the
                // policy does, but keeps every request header: re-issue when
                // the next hop needs different credentials or cookies.
                let stripped = had && !credentials(&hop.req.headers);
                let cookie = self
                    .jar
                    .as_ref()
                    .is_some_and(|j| j.header(env, to).is_some());
                let native = !stripped && !cookie && !hop.sent_cookie;
                if !native {
                    hop.end = End::Reissue;
                }
                native
            }
        }
    }

    /// `onCanceled`: settle per [`End`].
    fn canceled(self: Arc<Self>, env: &mut Env<'_>) {
        let (end, next) = {
            let hop = lock(&self.hop);
            let next = (hop.end == End::Reissue).then(|| Hop {
                req: hop.req.clone(),
                hops: hop.hops,
                sent_cookie: false,
                end: End::Cancel,
            });
            (hop.end, next)
        };
        match (end, next) {
            (End::Stopped, _) => self.hooks.on_withheld(),
            (End::Reissue, Some(next)) if !self.hooks.is_closed() => {
                let session = Arc::new(Self {
                    hooks: Arc::clone(&self.hooks),
                    engine: Arc::clone(&self.engine),
                    options: Arc::clone(&self.options),
                    network: self.network.clone(),
                    jar: self.jar.clone(),
                    hop: Mutex::new(next),
                });
                if let Err(e) = url_request(env, &session) {
                    self.hooks.on_failure(e);
                }
            }
            _ => self.hooks.on_failure(NetError::Cancelled),
        }
    }
}

impl ShimCallbackNativeInterface for ShimCallbackAPI {
    type Error = jni::errors::Error;

    fn nOnRedirect<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        url: JString<'l>,
        status: jint,
        headers: JObjectArray<'l, JString<'l>>,
        protocol: JString<'l>,
        new_url: JString<'l>,
    ) -> Result<jboolean, Self::Error> {
        // SAFETY: a non-terminal callback of the request `ptr` was lent to.
        let Some(s) = (unsafe { session_ref(ptr) }) else {
            return Ok(false);
        };
        let headers = match read_headers(env, &headers)? {
            Ok(headers) => headers,
            Err(e) => {
                s.hooks.on_failure(e);
                return Ok(false);
            }
        };
        let url = url.try_to_string(env)?;
        if let Some(jar) = &s.jar {
            jar.store(env, &url, &headers);
        }
        let version = opt_string(env, &protocol)?
            .as_deref()
            .and_then(crate::platform::alpn_version);
        let to = new_url.try_to_string(env)?;
        Ok(s.redirect(env, status.clamp(0, 999) as u16, headers, version, &to))
    }

    fn nOnResponse<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        url: JString<'l>,
        status: jint,
        headers: JObjectArray<'l, JString<'l>>,
        protocol: JString<'l>,
    ) -> Result<(), Self::Error> {
        // SAFETY: a non-terminal callback of the request `ptr` was lent to.
        if let Some(s) = unsafe { session_ref(ptr) } {
            let headers = match read_headers(env, &headers)? {
                Ok(headers) => headers,
                Err(e) => {
                    s.hooks.on_failure(e);
                    return Ok(());
                }
            };
            if let Some(jar) = &s.jar {
                let url = url.try_to_string(env)?;
                jar.store(env, &url, &headers);
            }
            let version = opt_string(env, &protocol)?
                .as_deref()
                .and_then(crate::platform::alpn_version);
            let info = lock(&s.hop).head_info();
            s.hooks
                .respond(status.clamp(0, 999) as u16, headers, version, info);
        }
        Ok(())
    }

    fn nOnBody<'l>(
        env: &mut Env<'l>,
        _: JClass<'l>,
        ptr: jlong,
        buf: JByteBuffer<'l>,
        len: jint,
    ) -> Result<jboolean, Self::Error> {
        // SAFETY: a non-terminal callback of the request `ptr` was lent to.
        let Some(s) = (unsafe { session_ref(ptr) }) else {
            return Ok(false);
        };
        if len <= 0 {
            return Ok(!s.hooks.is_closed());
        }
        let addr = env.get_direct_buffer_address(&buf)?;
        let cap = env.get_direct_buffer_capacity(&buf)?;
        let n = (len as usize).min(cap);
        // SAFETY: `addr` is a live direct buffer with ≥ `n` readable bytes;
        // Java keeps it alive and unmodified until this call returns.
        let slice = unsafe { std::slice::from_raw_parts(addr, n) };
        Ok(s.hooks.on_body(slice))
    }

    fn nOnSuccess<'l>(_: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        // SAFETY: the request's terminal callback: the lease's one reclaim.
        if let Some(s) = unsafe { reclaim(ptr) } {
            s.hooks.on_success();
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
        if let Some(s) = unsafe { reclaim(ptr) } {
            let msg = opt_string(env, &message)
                .ok()
                .flatten()
                .unwrap_or_else(|| "request failed".into());
            s.hooks.on_failure(engine_error(code, msg));
        }
        Ok(())
    }

    fn nOnCanceled<'l>(env: &mut Env<'l>, _: JClass<'l>, ptr: jlong) -> Result<(), Self::Error> {
        // SAFETY: the request's terminal callback: the lease's one reclaim.
        if let Some(s) = unsafe { reclaim(ptr) } {
            s.canceled(env);
        }
        Ok(())
    }
}

/// `HttpEngine` failure → taxonomy: `NetworkException.getErrorCode()` when
/// the stack gave one, else the message (TLS errors are `ERROR_OTHER`).
fn engine_error(code: jint, msg: String) -> NetError {
    use crate::TimeoutPhase;
    match code {
        1 => NetError::Dns(msg),                       // HOSTNAME_NOT_RESOLVED
        2 | 3 | 7 | 8 | 9 => NetError::Connect(msg), // DISCONNECTED / CHANGED / REFUSED / RESET / UNREACHABLE
        4 => NetError::timeout(TimeoutPhase::Idle),  // TIMED_OUT
        5 => NetError::io(msg),                      // CONNECTION_CLOSED
        6 => NetError::timeout(TimeoutPhase::Connect), // CONNECTION_TIMED_OUT
        10 => NetError::Protocol(msg),               // QUIC_PROTOCOL_FAILED
        _ => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("cert") || lower.contains("ssl") {
                NetError::Tls(msg)
            } else {
                NetError::backend("HttpEngine", i64::from(code), msg)
            }
        }
    }
}

/// `UrlRequest.REQUEST_PRIORITY_*` for a client QoS, mirroring Apple's
/// `networkServiceType` (`-1` = MEDIUM, the engine default).
fn request_priority(qos: qos::Qos) -> jint {
    match qos {
        qos::Qos::Background => 0,                                // IDLE
        qos::Qos::UserInitiated | qos::Qos::UserInteractive => 4, // HIGHEST
        _ => -1,
    }
}

/// Build and start one `UrlRequest` for `session`'s current hop. Errors are
/// request errors (reported, never a reason to change backend).
fn url_request(env: &mut Env<'_>, session: &Arc<Session>) -> Result<(), NetError> {
    let s = &**session;
    let lease = Lease::new(session);
    let request = {
        let mut hop = lock(&s.hop);
        let cookie = s.jar.as_ref().and_then(|j| j.header(env, &hop.req.url));
        hop.sent_cookie = cookie.is_some();
        let req = &hop.req;
        let headers = wire_headers(&req.headers, cookie)?;
        let flat = JObjectArray::<JString<'_>>::new(env, headers.len() * 2, JString::null())?;
        for (i, (name, value)) in headers.iter().enumerate() {
            let (n, v) = (env.new_string(name)?, env.new_string(value)?);
            flat.set_element(env, 2 * i, &n)?;
            flat.set_element(env, 2 * i + 1, &v)?;
            env.delete_local_ref(n);
            env.delete_local_ref(v);
        }
        let body = match req.body.as_deref() {
            Some(b) => env.byte_array_from_slice(b)?,
            None => jni::objects::JByteArray::null(),
        };
        let callback = ShimCallback::new(env, lease.0, req.method == Method::HEAD)
            .map_err(|e| jerr(env, e))?;
        let url = env.new_string(&req.url)?;
        let method = env.new_string(req.method.as_str())?;
        let executor = shared_executor(env)?;
        let engine = env.new_local_ref(s.engine.obj())?;
        let network = match &s.network {
            Some(n) => env.new_local_ref(&**n)?,
            None => JObject::null(),
        };
        let tag = s.options.traffic_stats_tag;
        let request = Shim::request(
            env,
            &engine,
            &executor,
            &callback,
            &url,
            &method,
            &flat,
            &body,
            request_priority(s.options.network_qos),
            tag.is_some(),
            tag.unwrap_or(0),
            &network,
        )
        .map_err(|e| jerr(env, e))?;
        let refs = JavaRefs::Engine {
            request: env.new_global_ref(&request)?,
            callback: env.new_global_ref(AsRef::<JObject<'_>>::as_ref(&callback))?,
        };
        *lock(&s.hooks.java) = Some(refs);
        if s.hooks.is_paused() {
            let _ = env.call_method(
                &callback,
                jni_str!("setPaused"),
                jni_sig!((bool) -> void),
                &[JValue::from(true)],
            );
            clear_exception(env);
        }
        request
    };
    if let Err(e) = env.call_method(&request, jni_str!("start"), jni_sig!(() -> void), &[]) {
        *lock(&s.hooks.java) = None;
        return Err(jerr(env, e)); // `lease` drops: nothing will call back
    }
    lease.hand_over(); // the terminal callback owns it now
    // A cancel that raced with setup found no JavaRefs; honour it now.
    if s.hooks.is_closed() {
        let _ = env.call_method(&request, jni_str!("cancel"), jni_sig!(() -> void), &[]);
        clear_exception(env);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Control thread, worker pools
// ---------------------------------------------------------------------------

/// Flow-control / cancel request for a transfer's JVM objects.
#[derive(Clone, Copy)]
pub(crate) enum Signal {
    Flow,
    Cancel,
}

/// Post `signal` to the single JNI control thread. Reads the *current*
/// pause level when it runs, so serial execution keeps Java in sync; for
/// the same reason a transfer has at most one `Flow` queued (more would
/// only repeat the level), which bounds the queue to two entries per
/// transfer and keeps a cancel from waiting behind redundant flow work.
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
                        if matches!(signal, Signal::Flow) {
                            // Before reading the level: a change after this
                            // queues a new one.
                            hooks.flow_queued.store(false, Ordering::Release);
                        }
                        apply_signal(env, &hooks, signal);
                    }
                    Ok(())
                });
            })
            .ok()
            .map(|_| tx)
    });
    if matches!(signal, Signal::Flow) && hooks.flow_queued.swap(true, Ordering::AcqRel) {
        return; // the queued one reads the level when it runs
    }
    if let Some(tx) = tx {
        let _ = tx.send((Arc::clone(hooks), signal));
    }
}

fn apply_signal(env: &mut Env<'_>, hooks: &TransferHooks, signal: Signal) {
    // What to call, on a reference of our own: Java runs without the lock,
    // so a slow `disconnect` never holds up the transfer's own threads.
    let (target, method) = {
        let java = lock(&hooks.java);
        let (target, method) = match (java.as_ref(), signal) {
            // Not started yet (start re-checks), between hops, or finished.
            (None, _) | (Some(JavaRefs::Connection(_)), Signal::Flow) => return,
            (Some(JavaRefs::Engine { request, .. }), Signal::Cancel) => {
                (request, jni_str!("cancel"))
            }
            (Some(JavaRefs::Engine { callback, .. }), Signal::Flow) => {
                (callback, jni_str!("setPaused"))
            }
            // Closes the socket: a blocked connect / read throws on the worker.
            (Some(JavaRefs::Connection(conn)), Signal::Cancel) => (conn, jni_str!("disconnect")),
        };
        (env.new_local_ref(target), method)
    };
    let Ok(target) = target else {
        return clear_exception(env);
    };
    let _ = match signal {
        Signal::Flow => env.call_method(
            &target,
            method,
            jni_sig!((bool) -> void),
            &[JValue::from(hooks.is_paused())],
        ),
        Signal::Cancel => env.call_method(&target, method, jni_sig!(() -> void), &[]),
    };
    env.delete_local_ref(target);
    clear_exception(env);
}

type HttpJob = Box<dyn FnOnce() + Send + 'static>;

/// Idle workers a pool keeps; one finishing while this many wait exits.
const KEEP_IDLE: usize = 2;

/// The transfer workers of one QoS class, so a Background client's
/// transfers run on low-priority threads and never on a UI-class pool.
///
/// A job holds its worker through the end of its exchange, and an
/// `HttpURLConnection` body holds it while its reader is paused, so a fixed
/// pool let a few slow consumers delay every later start (engine ones too)
/// and keep their requests, uploads included, queued meanwhile. Here a job
/// never queues: it goes to an idle worker, else to a new thread. Threads
/// stay at most the exchanges in flight; idle ones block in `recv` (no
/// polling, no wakelocks) and only [`KEEP_IDLE`] of them are kept.
struct Pool {
    qos: qos::Qos,
    /// Workers committed to take the next job from `rx`.
    idle: Mutex<usize>,
    tx: Sender<HttpJob>,
    rx: Mutex<mpsc::Receiver<HttpJob>>,
}

impl Pool {
    fn of(qos: qos::Qos) -> Arc<Self> {
        static POOLS: Mutex<Vec<Arc<Pool>>> = Mutex::new(Vec::new());
        let mut pools = lock(&POOLS);
        if let Some(pool) = pools.iter().find(|p| p.qos == qos) {
            return Arc::clone(pool);
        }
        let (tx, rx) = mpsc::channel();
        let pool = Arc::new(Self {
            qos,
            idle: Mutex::new(0),
            tx,
            rx: Mutex::new(rx),
        });
        pools.push(Arc::clone(&pool));
        pool
    }

    /// Run `job` on an idle worker or a new one.
    fn run(self: &Arc<Self>, job: HttpJob) -> Result<(), NetError> {
        {
            let mut idle = lock(&self.idle);
            if *idle > 0 {
                // That worker is in (or entering) `recv`: it takes this job.
                *idle -= 1;
                drop(idle);
                return self
                    .tx
                    .send(job)
                    .map_err(|_| NetError::io("android http pool stopped"));
            }
        }
        let pool = Arc::clone(self);
        thread::Builder::new()
            .name("net-android-http".into())
            .spawn(move || pool.work(job))
            .map(drop)
            .map_err(|e| NetError::io(format!("android http worker: {e}")))
    }

    fn work(&self, first: HttpJob) {
        // Background → low thread priority (deferrable under Doze).
        let _ = qos::set_current(self.qos);
        first();
        loop {
            {
                let mut idle = lock(&self.idle);
                if *idle >= KEEP_IDLE {
                    return;
                }
                *idle += 1;
            }
            let job = lock(&self.rx).recv();
            match job {
                Ok(job) => job(),
                Err(_) => return,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Request start
// ---------------------------------------------------------------------------

pub(crate) fn start(request: NativeRequest, hooks: Arc<TransferHooks>) -> Result<(), NetError> {
    let _ = java_vm()?;
    Pool::of(request.options.network_qos).run(Box::new(move || {
        if hooks.is_closed() {
            return; // cancelled before it started
        }
        let vm = match java_vm() {
            Ok(v) => v,
            Err(e) => {
                hooks.on_failure(e);
                return;
            }
        };
        let r: Result<(), jni::errors::Error> = vm.attach_current_thread(|env| {
            if let Err(e) = exchange(env, request, &hooks) {
                hooks.on_failure(e);
            }
            Ok(())
        });
        if let Err(e) = r {
            hooks.on_failure(NetError::io(format!("attach: {e}")));
        }
    }))
}

fn exchange(
    env: &mut Env<'_>,
    request: NativeRequest,
    hooks: &Arc<TransferHooks>,
) -> Result<(), NetError> {
    let NativeRequest {
        req,
        options,
        context,
        engine,
    } = request;
    let ctx = env.new_local_ref(&*context)?;
    let network = network_check(env, &ctx, options.network_access())?;
    let jar = if req.use_cookies {
        Some(Arc::new(Jar::get(env)?))
    } else {
        None
    };
    // HttpEngine has no proxy API (it follows the system proxy): explicit
    // and disabled proxies take `HttpURLConnection`.
    if matches!(options.proxy, ProxyOptions::System) {
        match engine.get(env, &ctx, &options) {
            Ok(engine) => {
                let network = match &network {
                    Some(n) => Some(Arc::new(env.new_global_ref(n)?)),
                    None => None,
                };
                let session = Arc::new(Session {
                    hooks: Arc::clone(hooks),
                    engine,
                    options,
                    network,
                    jar,
                    hop: Mutex::new(Hop {
                        req,
                        hops: 0,
                        sent_cookie: false,
                        end: End::Cancel,
                    }),
                });
                return url_request(env, &session);
            }
            Err(Unavailable::Missing) => {}
            Err(Unavailable::Error(e)) => return Err(e),
        }
    }
    // `HttpURLConnection` applies an app-installed default handler by
    // itself, at every hop: a cookie-off request would still send and store
    // the app's cookies. Refused before anything is sent. (An app that
    // installs one between this check and the connection is not caught:
    // closing that window would mean swapping the process handler.)
    if !req.use_cookies && !default_cookie_handler(env)?.is_null() {
        return Err(NetError::Unsupported(
            "android: cookies off on the HttpURLConnection fallback (HttpEngine missing, or a \
             custom / disabled proxy) while the app installed a default CookieHandler, which \
             that stack always applies",
        ));
    }
    open_connection(env, req, &options, network.as_ref(), jar.as_deref(), hooks)?;
    hooks.on_success();
    Ok(())
}

/// Data-cost policy ([`NetworkAccess::deny`]; `HttpEngine` has no knob),
/// queried only when something is denied. Data Saver
/// (`getRestrictBackgroundStatus`, per app: an exempt app is never
/// constrained) restricts *metered* networks only, so constrained =
/// metered ∧ Data Saver on. A cost that cannot be read (e.g. no
/// `ACCESS_NETWORK_STATE`) is allowed, as on every backend. An allowed
/// request is bound to the network that was checked, so connection
/// migration cannot move it onto a denied one. The `ConnectivityManager`
/// is looked up once per process.
fn network_check<'a>(
    env: &mut Env<'a>,
    ctx: &JObject<'_>,
    access: NetworkAccess,
) -> Result<Option<JObject<'a>>, NetError> {
    /// `ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED`.
    const DATA_SAVER_ON: jint = 3;
    /// `NetworkCapabilities.NET_CAPABILITY_NOT_METERED`.
    const NET_CAPABILITY_NOT_METERED: jint = 11;
    static MANAGER: OnceLock<Global<JObject<'static>>> = OnceLock::new();
    if access.all() {
        return Ok(None);
    }
    let checked = (|| -> Result<Result<JObject<'a>, &'static str>, jni::errors::Error> {
        let cm = if let Some(cm) = MANAGER.get() {
            cm
        } else {
            let name = env.new_string("connectivity")?;
            let cm = env
                .call_method(
                    ctx,
                    jni_str!("getSystemService"),
                    jni_sig!((java.lang.String) -> java.lang.Object),
                    &[JValue::from(&name)],
                )?
                .l()?;
            if cm.is_null() {
                return Err(jni::errors::Error::NullPtr("ConnectivityManager"));
            }
            let global = env.new_global_ref(&cm)?;
            MANAGER.get_or_init(|| global)
        };
        let network = env
            .call_method(
                cm,
                jni_str!("getActiveNetwork"),
                jni_sig!(() -> android.net.Network),
                &[],
            )?
            .l()?;
        // The cost of the network the request is bound to, not a second
        // sample of whichever is active (a handover between the two calls
        // would approve one network and bind another).
        let caps = if network.is_null() {
            JObject::null()
        } else {
            env.call_method(
                cm,
                jni_str!("getNetworkCapabilities"),
                jni_sig!((android.net.Network) -> android.net.NetworkCapabilities),
                &[JValue::from(&network)],
            )?
            .l()?
        };
        // Gone already, or no network: the cost is unknown, so allowed.
        let metered = !caps.is_null()
            && !env
                .call_method(
                    &caps,
                    jni_str!("hasCapability"),
                    jni_sig!((jint) -> jboolean),
                    &[JValue::from(NET_CAPABILITY_NOT_METERED)],
                )?
                .z()?;
        let constrained = metered
            && env
                .call_method(
                    cm,
                    jni_str!("getRestrictBackgroundStatus"),
                    jni_sig!(() -> jint),
                    &[],
                )?
                .i()?
                == DATA_SAVER_ON;
        let cost = NetworkAccess {
            expensive: metered,
            constrained,
        };
        Ok(access.deny(cost).map_or(Ok(network), Err))
    })();
    match checked {
        Ok(Ok(network)) => Ok((!network.is_null()).then_some(network)),
        Ok(Err(denied)) => Err(NetError::Connect(denied.into())),
        Err(_) => {
            clear_exception(env);
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Shared request helpers
// ---------------------------------------------------------------------------

fn header_value<'a>(name: &HeaderName, value: &'a HeaderValue) -> Result<&'a str, NetError> {
    value.to_str().map_err(|_| {
        NetError::Invalid(format!(
            "header {name}: value is not visible ASCII (not representable on Android)"
        ))
    })
}

pub(crate) fn validate_headers(headers: &HeaderMap) -> Result<(), NetError> {
    for (name, value) in headers {
        header_value(name, value)?;
    }
    Ok(())
}

/// Request headers as wire pairs. Values must be visible ASCII: both stacks
/// take Java `String`s (`HttpEngine` re-encodes as UTF-8, `HttpURLConnection`
/// rejects non-ASCII), so raw obs-text bytes cannot be sent as given. `jar`
/// cookies join the caller's `Cookie` values in one line (RFC 6265 §5.4).
fn wire_headers(
    headers: &HeaderMap,
    jar: Option<String>,
) -> Result<Vec<(&str, Cow<'_, str>)>, NetError> {
    let mut out = Vec::with_capacity(headers.len() + 1);
    let mut cookie = String::new();
    for (name, value) in headers {
        let v = header_value(name, value)?;
        if jar.is_some() && name == header::COOKIE {
            if !cookie.is_empty() {
                cookie.push_str("; ");
            }
            cookie.push_str(v);
        } else {
            out.push((name.as_str(), Cow::Borrowed(v)));
        }
    }
    if let Some(jar) = jar {
        if !cookie.is_empty() {
            cookie.push_str("; ");
        }
        cookie.push_str(&jar);
        out.push((header::COOKIE.as_str(), Cow::Owned(cookie)));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Cookies
// ---------------------------------------------------------------------------

/// The cookie store: the app's `CookieHandler.getDefault()` when it installed
/// one (shared with its other HTTP code), else a private `CookieManager`
/// (`ACCEPT_ORIGINAL_SERVER`) that is never installed process-wide.
pub(crate) struct Jar {
    handler: Global<JObject<'static>>,
    /// `HttpURLConnection` applies the process default itself, at every
    /// hop; cookie-off requests cannot opt out of it there.
    process_default: bool,
}

/// `CookieHandler.getDefault()`: the app's process-wide handler, or null.
fn default_cookie_handler<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    env.call_static_method(
        jni_str!("java/net/CookieHandler"),
        jni_str!("getDefault"),
        jni_sig!(() -> java.net.CookieHandler),
        &[],
    )
    .and_then(jni::JValueOwned::l)
    .map_err(|e| jerr(env, e))
}

impl Jar {
    fn get(env: &mut Env<'_>) -> Result<Self, NetError> {
        static PRIVATE: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);
        let default = default_cookie_handler(env)?;
        if !default.is_null() {
            return Ok(Self {
                handler: env.new_global_ref(&default)?,
                process_default: true,
            });
        }
        let mut private = lock(&PRIVATE);
        if let Some(g) = private.as_ref() {
            let local = env.new_local_ref(g)?;
            return Ok(Self {
                handler: env.new_global_ref(&local)?,
                process_default: false,
            });
        }
        let accept = env
            .get_static_field(
                jni_str!("java/net/CookiePolicy"),
                jni_str!("ACCEPT_ORIGINAL_SERVER"),
                jni_sig!(java.net.CookiePolicy),
            )
            .and_then(jni::JValueOwned::l)
            .map_err(|e| jerr(env, e))?;
        let manager = env
            .new_object(
                jni_str!("java/net/CookieManager"),
                jni_sig!((java.net.CookieStore, java.net.CookiePolicy) -> void),
                &[JValue::Object(&NULL), JValue::from(&accept)],
            )
            .map_err(|e| jerr(env, e))?;
        *private = Some(env.new_global_ref(&manager)?);
        Ok(Self {
            handler: env.new_global_ref(&manager)?,
            process_default: false,
        })
    }

    fn uri<'a>(env: &mut Env<'a>, url: &str) -> Result<JObject<'a>, jni::errors::Error> {
        let s = env.new_string(url)?;
        env.call_static_method(
            jni_str!("java/net/URI"),
            jni_str!("create"),
            jni_sig!((java.lang.String) -> java.net.URI),
            &[JValue::from(&s)],
        )?
        .l()
    }

    /// `Cookie` value for a request to `url` (`CookieHandler.get`: domain,
    /// path, secure and expiry matching), `None` when there is none.
    fn header(&self, env: &mut Env<'_>, url: &str) -> Option<String> {
        let found = (|| -> Result<Option<String>, jni::errors::Error> {
            let uri = Self::uri(env, url)?;
            let empty = env
                .call_static_method(
                    jni_str!("java/util/Collections"),
                    jni_str!("emptyMap"),
                    jni_sig!(() -> java.util.Map),
                    &[],
                )?
                .l()?;
            let map = env
                .call_method(
                    &self.handler,
                    jni_str!("get"),
                    jni_sig!((java.net.URI, java.util.Map) -> java.util.Map),
                    &[JValue::from(&uri), JValue::from(&empty)],
                )?
                .l()?;
            if map.is_null() {
                return Ok(None);
            }
            let key = env.new_string("Cookie")?;
            let list = env
                .call_method(
                    &map,
                    jni_str!("get"),
                    jni_sig!((java.lang.Object) -> java.lang.Object),
                    &[JValue::from(&key)],
                )?
                .l()?;
            if list.is_null() {
                return Ok(None);
            }
            let n = env
                .call_method(&list, jni_str!("size"), jni_sig!(() -> jint), &[])?
                .i()?;
            let mut out = String::new();
            for i in 0..n {
                let item = env
                    .call_method(
                        &list,
                        jni_str!("get"),
                        jni_sig!((jint) -> java.lang.Object),
                        &[JValue::from(i)],
                    )?
                    .l()?;
                if item.is_null() {
                    continue;
                }
                let item = env.cast_local::<JString<'_>>(item)?;
                let v = item.try_to_string(env)?;
                env.delete_local_ref(item);
                if v.is_empty() {
                    continue;
                }
                if !out.is_empty() {
                    out.push_str("; ");
                }
                out.push_str(&v);
            }
            Ok((!out.is_empty()).then_some(out))
        })();
        clear_exception(env);
        found.ok().flatten()
    }

    /// Store a hop's `Set-Cookie` headers against that hop's `url`
    /// (`CookieHandler.put`, which applies the acceptance policy).
    fn store(&self, env: &mut Env<'_>, url: &str, headers: &HeaderMap) {
        let mut values = headers.get_all(header::SET_COOKIE).iter().peekable();
        if values.peek().is_none() {
            return;
        }
        let _ = (|| -> Result<(), jni::errors::Error> {
            let list =
                env.new_object(jni_str!("java/util/ArrayList"), jni_sig!(() -> void), &[])?;
            for v in values {
                let Ok(v) = std::str::from_utf8(v.as_bytes()) else {
                    continue;
                };
                let v = env.new_string(v)?;
                env.call_method(
                    &list,
                    jni_str!("add"),
                    jni_sig!((java.lang.Object) -> bool),
                    &[JValue::from(&v)],
                )?;
                env.delete_local_ref(v);
            }
            let map = env.new_object(jni_str!("java/util/HashMap"), jni_sig!(() -> void), &[])?;
            let key = env.new_string("Set-Cookie")?;
            env.call_method(
                &map,
                jni_str!("put"),
                jni_sig!((java.lang.Object, java.lang.Object) -> java.lang.Object),
                &[JValue::from(&key), JValue::from(&list)],
            )?;
            let uri = Self::uri(env, url)?;
            env.call_method(
                &self.handler,
                jni_str!("put"),
                jni_sig!((java.net.URI, java.util.Map) -> void),
                &[JValue::from(&uri), JValue::from(&map)],
            )?;
            Ok(())
        })();
        clear_exception(env);
    }
}

// ---------------------------------------------------------------------------
// HttpURLConnection fallback
// ---------------------------------------------------------------------------

/// `HttpURLConnection` exchange, one connection per hop with redirects
/// followed here (shared policy and hop limit). Each hop's connection is
/// registered for cancellation (`disconnect()` from the control thread
/// unblocks a stalled connect / read) and always released: its stream is
/// closed (connection back to the pool) and, unless the hop completed,
/// the connection is disconnected.
fn open_connection(
    env: &mut Env<'_>,
    mut req: Prepared,
    options: &ClientOptions,
    network: Option<&JObject<'_>>,
    jar: Option<&Jar>,
    hooks: &TransferHooks,
) -> Result<(), NetError> {
    // The process-default handler is applied by HttpURLConnection itself.
    let jar = jar.filter(|j| !j.process_default);
    // Sockets take the thread's tag when they are created; restore it after.
    let previous_tag = options.traffic_stats_tag.and_then(|tag| {
        let prev = env
            .call_static_method(
                jni_str!("android/net/TrafficStats"),
                jni_str!("getThreadStatsTag"),
                jni_sig!(() -> jint),
                &[],
            )
            .and_then(jni::JValueOwned::i)
            .and_then(|prev| {
                env.call_static_method(
                    jni_str!("android/net/TrafficStats"),
                    jni_str!("setThreadStatsTag"),
                    jni_sig!((jint) -> void),
                    &[JValue::from(tag)],
                )?;
                Ok(prev)
            })
            .ok();
        clear_exception(env);
        prev
    });
    let mut hops = 0u32;
    let result = loop {
        if hooks.is_closed() {
            break Err(NetError::Cancelled);
        }
        match connection_hop(env, &mut req, &mut hops, options, network, jar, hooks) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if let Some(prev) = previous_tag {
        let _ = env.call_static_method(
            jni_str!("android/net/TrafficStats"),
            jni_str!("setThreadStatsTag"),
            jni_sig!((jint) -> void),
            &[JValue::from(prev)],
        );
        clear_exception(env);
    }
    // A cancel surfaces as an IOException from the disconnected socket.
    result.map_err(|e| {
        if hooks.is_closed() {
            NetError::Cancelled
        } else {
            e
        }
    })
}

/// One hop; `Ok(true)` = a redirect was followed (`req` now targets it).
fn connection_hop(
    env: &mut Env<'_>,
    req: &mut Prepared,
    hops: &mut u32,
    options: &ClientOptions,
    network: Option<&JObject<'_>>,
    jar: Option<&Jar>,
    hooks: &TransferHooks,
) -> Result<bool, NetError> {
    let conn = open_url(env, req, options, network)?;
    *lock(&hooks.java) = Some(JavaRefs::Connection(env.new_global_ref(&conn)?));
    let mut stream: JObject<'_> = JObject::null();
    // A cancel between the caller's check and the line above found nothing
    // to disconnect: checked again now that the control thread can reach
    // this connection, before any blocking I/O.
    let result = if hooks.is_closed() {
        Err(NetError::Cancelled)
    } else {
        run_hop(env, &conn, req, hops, jar, hooks, &mut stream)
    };
    *lock(&hooks.java) = None;
    clear_exception(env);
    if !stream.is_null() {
        let _ = env.call_method(&stream, jni_str!("close"), jni_sig!(() -> void), &[]);
        clear_exception(env);
    }
    if result.is_err() {
        let _ = env.call_method(&conn, jni_str!("disconnect"), jni_sig!(() -> void), &[]);
        clear_exception(env);
    }
    result
}

/// `URL.openConnection` with the client's proxy policy, on `network` when
/// the data-cost check bound one.
fn open_url<'a>(
    env: &mut Env<'a>,
    req: &Prepared,
    options: &ClientOptions,
    network: Option<&JObject<'_>>,
) -> Result<JObject<'a>, NetError> {
    let url_s = env.new_string(&req.url)?;
    let url = env
        .new_object(
            jni_str!("java/net/URL"),
            jni_sig!((java.lang.String) -> void),
            &[JValue::from(&url_s)],
        )
        .map_err(|e| jerr(env, e))?;
    let proxy = match &options.proxy {
        ProxyOptions::System => None,
        ProxyOptions::None => Some(no_proxy(env)?),
        ProxyOptions::Custom(c) => Some(match custom_proxy(c, &req.uri) {
            Some(p) => java_http_proxy(env, p)?,
            None => no_proxy(env)?,
        }),
    };
    let conn = match (network, &proxy) {
        (Some(net), Some(proxy)) => env.call_method(
            net,
            jni_str!("openConnection"),
            jni_sig!((java.net.URL, java.net.Proxy) -> java.net.URLConnection),
            &[JValue::from(&url), JValue::from(proxy)],
        ),
        (Some(net), None) => env.call_method(
            net,
            jni_str!("openConnection"),
            jni_sig!((java.net.URL) -> java.net.URLConnection),
            &[JValue::from(&url)],
        ),
        (None, Some(proxy)) => env.call_method(
            &url,
            jni_str!("openConnection"),
            jni_sig!((java.net.Proxy) -> java.net.URLConnection),
            &[JValue::from(proxy)],
        ),
        (None, None) => env.call_method(
            &url,
            jni_str!("openConnection"),
            jni_sig!(() -> java.net.URLConnection),
            &[],
        ),
    };
    Ok(conn.map_err(|e| jerr(env, e))?.l()?)
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear JNI request / read sequence"
)]
fn run_hop<'a>(
    env: &mut Env<'a>,
    conn: &JObject<'_>,
    req: &mut Prepared,
    hops: &mut u32,
    jar: Option<&Jar>,
    hooks: &TransferHooks,
    stream: &mut JObject<'a>,
) -> Result<bool, NetError> {
    let method = env.new_string(req.method.as_str())?;
    env.call_method(
        conn,
        jni_str!("setRequestMethod"),
        jni_sig!((java.lang.String) -> void),
        &[JValue::from(&method)],
    )
    .map_err(|e| jerr(env, e))?;
    // Redirects are followed here, per the shared policy.
    env.call_method(
        conn,
        jni_str!("setInstanceFollowRedirects"),
        jni_sig!((bool) -> void),
        &[JValue::from(false)],
    )
    .map_err(|e| jerr(env, e))?;
    let t = req.timeouts;
    for (setter, d) in [
        (jni_str!("setConnectTimeout"), Some(t.connect)),
        (jni_str!("setReadTimeout"), t.idle),
    ] {
        if let Some(d) = d {
            let ms = millis(d, i32::MAX as u64) as jint;
            env.call_method(conn, setter, jni_sig!((jint) -> void), &[JValue::from(ms)])
                .map_err(|e| jerr(env, e))?;
        }
    }
    let cookie = jar.and_then(|j| j.header(env, &req.url));
    for (name, value) in wire_headers(&req.headers, cookie)? {
        let (k, v) = (env.new_string(name)?, env.new_string(&value)?);
        // `add`, not `set`: repeated fields stay separate lines.
        env.call_method(
            conn,
            jni_str!("addRequestProperty"),
            jni_sig!((java.lang.String, java.lang.String) -> void),
            &[JValue::from(&k), JValue::from(&v)],
        )
        .map_err(|e| jerr(env, e))?;
        env.delete_local_ref(k);
        env.delete_local_ref(v);
    }

    if let Some(body) = req.body.as_deref() {
        env.call_method(
            conn,
            jni_str!("setDoOutput"),
            jni_sig!((bool) -> void),
            &[JValue::from(true)],
        )
        .map_err(|e| jerr(env, e))?;
        let arr = env.byte_array_from_slice(body)?;
        let out = env
            .call_method(
                conn,
                jni_str!("getOutputStream"),
                jni_sig!(() -> java.io.OutputStream),
                &[],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        let wrote = env
            .call_method(
                &out,
                jni_str!("write"),
                jni_sig!(([byte]) -> void),
                &[JValue::from(&arr)],
            )
            .map_err(|e| jerr(env, e));
        let _ = env.call_method(&out, jni_str!("close"), jni_sig!(() -> void), &[]);
        clear_exception(env);
        wrote?;
    }

    let code = env
        .call_method(conn, jni_str!("getResponseCode"), jni_sig!(() -> jint), &[])
        .map_err(|e| jerr(env, e))?
        .i()?;
    let status = code.clamp(0, 999) as u16;

    // Field 0 is the status line (null key); the rest are headers in order.
    let mut headers = HeaderMap::new();
    let mut version = None;
    for i in 0..=512 {
        let key = env
            .call_method(
                conn,
                jni_str!("getHeaderFieldKey"),
                jni_sig!((jint) -> java.lang.String),
                &[JValue::from(i)],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        let val = env
            .call_method(
                conn,
                jni_str!("getHeaderField"),
                jni_sig!((jint) -> java.lang.String),
                &[JValue::from(i)],
            )
            .map_err(|e| jerr(env, e))?
            .l()?;
        if key.is_null() && val.is_null() {
            break;
        }
        let key = env
            .cast_local::<JString<'_>>(key)
            .map_err(|e| jerr(env, e))?;
        let val = env
            .cast_local::<JString<'_>>(val)
            .map_err(|e| jerr(env, e))?;
        match (opt_string(env, &key)?, opt_string(env, &val)?) {
            (Some(k), Some(v)) => {
                try_append_header_bytes(&mut headers, k.as_bytes(), v.as_bytes())?;
            }
            (None, Some(line)) if i == 0 => {
                version = if line.starts_with("HTTP/1.0") {
                    Some(Version::HTTP_10)
                } else if line.starts_with("HTTP/1.1") {
                    Some(Version::HTTP_11)
                } else {
                    None
                };
            }
            _ => {}
        }
        env.delete_local_ref(key);
        env.delete_local_ref(val);
    }
    if let Some(jar) = jar {
        jar.store(env, &req.url, &headers);
    }

    if policy::follow(req, hops, status, policy::location(&headers))? {
        // Opened only to be closed: returns the connection to the pool.
        if let Ok(s) = env
            .call_method(
                conn,
                jni_str!("getInputStream"),
                jni_sig!(() -> java.io.InputStream),
                &[],
            )
            .and_then(jni::JValueOwned::l)
        {
            *stream = s;
        }
        clear_exception(env);
        return Ok(true);
    }

    // `HttpURLConnection` decodes only the gzip it asked for itself, and
    // then drops `Content-Encoding` / `Content-Length`: the headers always
    // describe the delivered bytes.
    let read_size = http::StatusCode::from_u16(status)
        .ok()
        .and_then(|status| expected_len(status, &headers))
        .and_then(|n| usize::try_from(n).ok())
        .map_or(READ_BUF, |n| n.clamp(1, READ_BUF));
    let info = HeadInfo {
        url: (*hops > 0).then(|| req.uri.clone()),
        decoded: false,
    };
    hooks.respond(status, headers, version, info);
    // An error status's body comes from `getErrorStream`; null there is
    // an empty body (`getInputStream` would throw for the status itself,
    // turning a valid HTTP error into a body failure).
    let name = if code >= 400 {
        jni_str!("getErrorStream")
    } else {
        jni_str!("getInputStream")
    };
    *stream = env
        .call_method(conn, name, jni_sig!(() -> java.io.InputStream), &[])
        .map_err(|e| jerr(env, e))?
        .l()?;
    if stream.is_null() {
        return Ok(false);
    }
    let input = env.as_cast::<JInputStream<'_>>(stream)?;
    let jbuf = env.new_byte_array(read_size)?;
    let mut chunk = vec![0i8; read_size];
    // Paused: blocks on the gate (no read); cancel: the control thread's
    // `disconnect()` makes a blocked read throw.
    while hooks.wait_writable() {
        let n = input.read(env, &jbuf).map_err(|e| jerr(env, e))?;
        if n <= 0 {
            break;
        }
        let n = (n as usize).min(read_size);
        jbuf.get_region(env, 0, &mut chunk[..n])?;
        // SAFETY: i8 and u8 have identical size / alignment; any bit pattern is valid.
        let bytes = unsafe { std::slice::from_raw_parts(chunk.as_ptr().cast::<u8>(), n) };
        if !hooks.on_body(bytes) {
            break;
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Proxies
// ---------------------------------------------------------------------------

/// The explicit proxy for `target`, or `None` = direct (no proxy configured
/// for its scheme, or bypassed). `https://` proxies never get here
/// (`PlatformClient::new` rejects them).
fn custom_proxy<'p>(c: &'p CustomProxy, target: &Uri) -> Option<&'p ProxyUrl> {
    let host = crate::util::unbracket(target.host()?).to_ascii_lowercase();
    if c.bypasses(&host) {
        None
    } else {
        c.for_target(target)
    }
}

fn no_proxy<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    env.get_static_field(
        jni_str!("java/net/Proxy"),
        jni_str!("NO_PROXY"),
        jni_sig!(java.net.Proxy),
    )
    .and_then(jni::JValueOwned::l)
    .map_err(|e| jerr(env, e))
}

fn java_http_proxy<'a>(env: &mut Env<'a>, proxy: &ProxyUrl) -> Result<JObject<'a>, NetError> {
    let host_j = env.new_string(proxy.host())?;
    let port = jint::from(proxy.port());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_patterns() {
        let p = ProxyOptions::custom(Some("p:1"), None, Some(".corp, exact.host <local>")).unwrap();
        let ProxyOptions::Custom(c) = p else { panic!() };
        let via = |u: &str| custom_proxy(&c, &u.parse().unwrap()).is_some();
        assert!(!via("http://a.corp/"));
        assert!(!via("http://exact.host/"));
        assert!(!via("http://intranet/"));
        assert!(via("http://example.com/"));
        assert!(via("http://notcorp.com/"));
    }

    #[test]
    fn wire_headers_merge_cookies_and_reject_obs_text() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, "a=1".parse().unwrap());
        h.append(header::ACCEPT, "x".parse().unwrap());
        h.append(header::ACCEPT, "y".parse().unwrap());
        let w = wire_headers(&h, Some("b=2".into())).unwrap();
        assert_eq!(w.iter().filter(|(n, _)| *n == "accept").count(), 2);
        assert_eq!(
            w.iter().find(|(n, _)| *n == "cookie").map(|(_, v)| &**v),
            Some("a=1; b=2")
        );
        h.insert("x-bin", http::HeaderValue::from_bytes(b"caf\xe9").unwrap());
        assert!(matches!(wire_headers(&h, None), Err(NetError::Invalid(_))));
    }
}
