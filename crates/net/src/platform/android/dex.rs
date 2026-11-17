//! `$OUT_DIR/shim.dex` → InMemoryDexClassLoader (one Global, locals per use).

use std::sync::OnceLock;

use jni::objects::{Global, JObject, JValue};
use jni::{Env, jni_sig, jni_str};

use crate::error::NetError;

use super::runtime::clear_exception;

const SHIM_DEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shim.dex"));

static LOADER: OnceLock<Result<Global<JObject<'static>>, String>> = OnceLock::new();

pub(crate) fn shim_loader<'a>(
    env: &mut Env<'a>,
    parent: &JObject<'_>,
) -> Result<JObject<'a>, NetError> {
    let cached = LOADER.get_or_init(|| create(env, parent).map_err(|e| e.to_string()));
    match cached {
        Ok(g) => env
            .new_local_ref(g)
            .map_err(|e| NetError::io(format!("dex loader: {e}"))),
        Err(msg) => Err(NetError::io(msg.clone())),
    }
}

fn create(env: &mut Env<'_>, parent: &JObject<'_>) -> Result<Global<JObject<'static>>, NetError> {
    if SHIM_DEX.is_empty() {
        // build.rs had no Android SDK / NET_ANDROID_DEX: HttpURLConnection only.
        return Err(NetError::Unsupported(
            "HttpEngine shim (net built without shim.dex)",
        ));
    }
    let arr = env
        .byte_array_from_slice(SHIM_DEX)
        .map_err(|e| NetError::io(e.to_string()))?;
    let buf = env
        .call_static_method(
            jni_str!("java/nio/ByteBuffer"),
            jni_str!("wrap"),
            jni_sig!(([byte]) -> java.nio.ByteBuffer),
            &[JValue::from(&arr)],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::io(e.to_string())
        })?
        .l()
        .map_err(|e| NetError::io(e.to_string()))?;
    let loader = env
        .new_object(
            jni_str!("dalvik/system/InMemoryDexClassLoader"),
            jni_sig!((java.nio.ByteBuffer, java.lang.ClassLoader) -> void),
            &[JValue::from(&buf), JValue::from(parent)],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::io(e.to_string())
        })?;
    env.new_global_ref(&loader)
        .map_err(|e| NetError::io(e.to_string()))
}
