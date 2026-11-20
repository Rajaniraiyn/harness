//! The committed `shim.dex` (built from `Shim.java`; `tests/android_shim.rs`
//! checks they match)
//! → `InMemoryDexClassLoader` (one Global, locals per use).

use std::sync::Mutex;

use jni::objects::{Global, JObject, JValue};
use jni::{Env, jni_sig, jni_str};

use crate::error::NetError;
use crate::util::lock;

use super::runtime::clear_exception;

const SHIM_DEX: &[u8] = include_bytes!("shim.dex");

/// Only a successfully created loader is kept; the caller records a missing
/// shim itself (see `xfer::load_shim`).
static LOADER: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

pub(crate) fn shim_loader<'a>(
    env: &mut Env<'a>,
    parent: &JObject<'_>,
) -> Result<JObject<'a>, NetError> {
    let mut slot = lock(&LOADER);
    let local = if let Some(global) = slot.as_ref() {
        env.new_local_ref(global)
    } else {
        let global = create(env, parent)?;
        let local = env.new_local_ref(&global);
        *slot = Some(global);
        local
    };
    local.map_err(|e| NetError::io(format!("dex loader: {e}")))
}

fn create(env: &mut Env<'_>, parent: &JObject<'_>) -> Result<Global<JObject<'static>>, NetError> {
    let arr = env.byte_array_from_slice(SHIM_DEX)?;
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
        .l()?;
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
    Ok(env.new_global_ref(&loader)?)
}
