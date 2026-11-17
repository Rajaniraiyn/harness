//! Resolve an HTTP engine jobject: `HttpEngine` (API 34+) then Play Cronet.

use std::sync::Mutex;

use jni::objects::{GlobalRef, JObject, JValue};
use jni::JNIEnv;

use crate::error::NetError;
use crate::options::{CachingBehavior, ClientOptions, HttpVersionPref};
use crate::util::lock;

use super::runtime::{app_context, clear_exception};

static ENGINE: Mutex<Option<CachedEngine>> = Mutex::new(None);

struct CachedEngine {
    engine: GlobalRef,
    kind: EngineKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EngineKind {
    HttpEngine,
    Cronet,
}

pub(crate) struct EngineHandle {
    pub engine: GlobalRef,
    pub kind: EngineKind,
}

/// Return a process-wide engine, creating one on first use.
pub(crate) fn shared_engine(
    env: &mut JNIEnv<'_>,
    options: &ClientOptions,
) -> Result<EngineHandle, NetError> {
    if let Some(cached) = lock(&ENGINE).as_ref() {
        let engine = env
            .new_global_ref(cached.engine.as_obj())
            .map_err(|e| NetError::Io(format!("clone engine: {e}")))?;
        return Ok(EngineHandle {
            engine,
            kind: cached.kind,
        });
    }

    let ctx = app_context(env)?;
    let (engine, kind) = match try_http_engine(env, ctx.as_obj(), options) {
        Ok(e) => (e, EngineKind::HttpEngine),
        Err(_) => {
            clear_exception(env);
            (
                try_cronet_engine(env, ctx.as_obj(), options)?,
                EngineKind::Cronet,
            )
        }
    };

    let handle = EngineHandle {
        engine: env
            .new_global_ref(engine.as_obj())
            .map_err(|e| NetError::Io(format!("engine global: {e}")))?,
        kind,
    };

    *lock(&ENGINE) = Some(CachedEngine { engine, kind });
    Ok(handle)
}

pub(crate) fn clear_engine_cache() {
    *lock(&ENGINE) = None;
}

fn try_http_engine(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    options: &ClientOptions,
) -> Result<GlobalRef, NetError> {
    // Class presence = API 34+ / extension.
    if env.find_class("android/net/http/HttpEngine$Builder").is_err() {
        clear_exception(env);
        return Err(NetError::Unsupported("android/HttpEngine unavailable"));
    }

    let builder = env
        .new_object(
            "android/net/http/HttpEngine$Builder",
            "(Landroid/content/Context;)V",
            &[JValue::from(context)],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("HttpEngine.Builder: {e}"))
        })?;

    apply_http_engine_options(env, &builder, options)?;

    let engine = env
        .call_method(&builder, "build", "()Landroid/net/http/HttpEngine;", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("HttpEngine.build: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("HttpEngine obj: {e}")))?;

    env.new_global_ref(&engine)
        .map_err(|e| NetError::Io(format!("HttpEngine global: {e}")))
}

fn apply_http_engine_options(
    env: &mut JNIEnv<'_>,
    builder: &JObject<'_>,
    options: &ClientOptions,
) -> Result<(), NetError> {
    // enableHttp2 / enableQuic — best-effort; missing methods are ignored.
    let _ = env.call_method(builder, "setEnableHttp2", "(Z)Landroid/net/http/HttpEngine$Builder;", &[
        JValue::Bool(matches!(options.http_version, HttpVersionPref::Auto | HttpVersionPref::Http2 | HttpVersionPref::Http3) as u8),
    ]);
    clear_exception(env);

    let enable_quic = matches!(
        options.http_version,
        HttpVersionPref::Auto | HttpVersionPref::Http3
    );
    let _ = env.call_method(
        builder,
        "setEnableQuic",
        "(Z)Landroid/net/http/HttpEngine$Builder;",
        &[JValue::Bool(enable_quic as u8)],
    );
    clear_exception(env);

    if matches!(options.caching, CachingBehavior::Off) {
        let _ = env.call_method(
            builder,
            "setStoragePath",
            "(Ljava/lang/String;)Landroid/net/http/HttpEngine$Builder;",
            &[JValue::from(&JObject::null())],
        );
        clear_exception(env);
    }

    Ok(())
}

fn try_cronet_engine(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    options: &ClientOptions,
) -> Result<GlobalRef, NetError> {
    // Best-effort Play Services provider install (no-op if already present).
    if env
        .find_class("com/google/android/gms/net/CronetProviderInstaller")
        .is_ok()
    {
        let _ = env.call_static_method(
            "com/google/android/gms/net/CronetProviderInstaller",
            "installProvider",
            "(Landroid/content/Context;)Lcom/google/android/gms/tasks/Task;",
            &[JValue::from(context)],
        );
        clear_exception(env);
    } else {
        clear_exception(env);
    }

    let builder = env
        .new_object(
            "org/chromium/net/CronetEngine$Builder",
            "(Landroid/content/Context;)V",
            &[JValue::from(context)],
        )
        .map_err(|_e| {
            clear_exception(env);
            NetError::Unsupported(
                "android (neither HttpEngine nor org.chromium.net.CronetEngine)",
            )
        })?;

    let enable_quic = matches!(
        options.http_version,
        HttpVersionPref::Auto | HttpVersionPref::Http3
    );
    let _ = env.call_method(
        &builder,
        "enableQuic",
        "(Z)Lorg/chromium/net/CronetEngine$Builder;",
        &[JValue::Bool(enable_quic as u8)],
    );
    clear_exception(env);

    let _ = env.call_method(
        &builder,
        "enableHttp2",
        "(Z)Lorg/chromium/net/CronetEngine$Builder;",
        &[JValue::Bool(
            matches!(
                options.http_version,
                HttpVersionPref::Auto | HttpVersionPref::Http2 | HttpVersionPref::Http3
            ) as u8,
        )],
    );
    clear_exception(env);

    if matches!(options.caching, CachingBehavior::Off) {
        let _ = env.call_method(
            &builder,
            "enableHttpCache",
            "(IJ)Lorg/chromium/net/CronetEngine$Builder;",
            &[JValue::Int(0), JValue::Long(0)],
        );
        clear_exception(env);
    }

    let engine = env
        .call_method(&builder, "build", "()Lorg/chromium/net/CronetEngine;", &[])
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("CronetEngine.build: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("CronetEngine obj: {e}")))?;

    env.new_global_ref(&engine)
        .map_err(|e| NetError::Io(format!("CronetEngine global: {e}")))
}
