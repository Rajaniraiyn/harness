//! JavaVM + Application Context (`JNI_OnLoad` / `ndk-context` / [`register_runtime`]).

use std::ffi::c_void;
use std::sync::Mutex;

use jni::objects::{Global, JObject};
use jni::sys::{jint, JNI_VERSION_1_6};
use jni::{jni_sig, jni_str, Env, JavaVM};

use crate::error::NetError;
use crate::util::lock;

static CONTEXT: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: *mut jni::sys::JavaVM, _reserved: *mut c_void) -> jint {
    // SAFETY: installs the process JavaVM singleton used by later attach calls.
    let _ = unsafe { JavaVM::from_raw(vm) };
    JNI_VERSION_1_6
}

pub fn register_runtime(vm: *mut c_void, context: *mut c_void) -> Result<(), NetError> {
    if vm.is_null() || context.is_null() {
        return Err(NetError::Invalid(
            "android runtime requires non-null JavaVM and Context".into(),
        ));
    }
    // SAFETY: caller-owned live JavaVM; from_raw installs the singleton.
    let _ = unsafe { JavaVM::from_raw(vm.cast()) };
    let jvm = JavaVM::singleton().map_err(|e| NetError::Io(format!("JavaVM singleton: {e}")))?;
    jvm.attach_current_thread(|env| -> Result<(), jni::errors::Error> {
        // SAFETY: caller promised a live jobject Context.
        let obj = unsafe { JObject::from_raw(env, context.cast()) };
        *lock(&CONTEXT) = Some(env.new_global_ref(&obj)?);
        Ok(())
    })
    .map_err(|e| NetError::Io(format!("attach/register Context: {e}")))
}

pub fn clear_runtime() {
    *lock(&CONTEXT) = None;
}

pub(crate) fn java_vm() -> Result<JavaVM, NetError> {
    if let Ok(vm) = JavaVM::singleton() {
        return Ok(vm);
    }
    let ctx = ndk_context::android_context();
    if !ctx.vm().is_null() {
        let _ = unsafe { JavaVM::from_raw(ctx.vm().cast()) };
        return JavaVM::singleton().map_err(|e| NetError::Io(format!("singleton: {e}")));
    }
    Err(NetError::Unsupported(
        "android (no JavaVM — System.loadLibrary / register_runtime / ndk-context)",
    ))
}

/// Local Context ref; caches a single Global on first success.
pub(crate) fn app_context<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    if let Some(g) = lock(&CONTEXT).as_ref() {
        return env
            .new_local_ref(g)
            .map_err(|e| NetError::Io(format!("Context local: {e}")));
    }

    let ndk = ndk_context::android_context();
    if !ndk.context().is_null() {
        let obj = unsafe { JObject::from_raw(env, ndk.context().cast()) };
        return cache_context(env, &obj);
    }

    let app = env
        .call_static_method(
            jni_str!("android/app/ActivityThread"),
            jni_str!("currentApplication"),
            jni_sig!(() -> android.app.Application),
            &[],
        )
        .map_err(|e| {
            clear_exception(env);
            NetError::Io(format!("ActivityThread.currentApplication: {e}"))
        })?
        .l()
        .map_err(|e| NetError::Io(format!("Application: {e}")))?;

    if app.is_null() {
        return Err(NetError::Io(
            "ActivityThread.currentApplication() returned null".into(),
        ));
    }
    cache_context(env, &app)
}

fn cache_context<'a>(env: &mut Env<'a>, obj: &JObject<'_>) -> Result<JObject<'a>, NetError> {
    let global = env
        .new_global_ref(obj)
        .map_err(|e| NetError::Io(format!("global Context: {e}")))?;
    let local = env
        .new_local_ref(&global)
        .map_err(|e| NetError::Io(format!("Context local: {e}")))?;
    *lock(&CONTEXT) = Some(global);
    Ok(local)
}

#[inline]
pub(crate) fn clear_exception(env: &mut Env<'_>) {
    if env.exception_check() {
        let _ = env.exception_clear();
    }
}

#[inline]
pub(crate) fn jerr(env: &mut Env<'_>, e: jni::errors::Error) -> NetError {
    clear_exception(env);
    NetError::Io(e.to_string())
}
