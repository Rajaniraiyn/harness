//! `JavaVM` + Application Context (`JNI_OnLoad` / [`register_runtime`] /
//! `JNI_GetCreatedJavaVMs`).

use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

use jni::objects::{Global, JObject};
use jni::sys::{JNI_OK, JNI_VERSION_1_6, jint, jsize};
use jni::{Env, JavaVM, jni_sig, jni_str};

use crate::error::NetError;

/// Lock a backend mutex (poisoning only happens after a panic, which aborts in release).
#[inline]
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().expect("android lock poisoned")
}

impl From<jni::errors::Error> for NetError {
    fn from(e: jni::errors::Error) -> Self {
        Self::backend("jni", 0, e.to_string())
    }
}

static CONTEXT: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

#[unsafe(no_mangle)]
#[expect(unreachable_pub, reason = "exported C symbol for System.loadLibrary")]
pub extern "system" fn JNI_OnLoad(vm: *mut jni::sys::JavaVM, _reserved: *mut c_void) -> jint {
    if !vm.is_null() {
        // SAFETY: the runtime passes its live, never-destroyed JavaVM.
        let _ = unsafe { JavaVM::from_raw(vm) };
    }
    JNI_VERSION_1_6
}

/// Register the `JavaVM` and an Android `Context`, for hosts that load this
/// library without `System.loadLibrary` (whose `JNI_OnLoad` already provides
/// the VM; the Application context is then found on its own).
///
/// # Safety
/// - `vm` is the process's `JavaVM*` (Android never destroys it).
/// - `context` is a JNI reference to an `android.content.Context` that is
///   valid on the calling thread for the duration of the call: a global
///   reference, or a local reference of the calling thread's current JNI
///   frame (the thread is then attached to `vm`). Only a new global
///   reference is retained.
///
/// # Errors
/// Null pointers or a JNI failure.
pub unsafe fn register_runtime(vm: *mut c_void, context: *mut c_void) -> Result<(), NetError> {
    if vm.is_null() || context.is_null() {
        return Err(NetError::Invalid(
            "android runtime requires non-null JavaVM and Context".into(),
        ));
    }
    // SAFETY: non-null and, per the contract, the live process JavaVM.
    let jvm = unsafe { JavaVM::from_raw(vm.cast()) };
    jvm.attach_current_thread(|env| -> Result<(), jni::errors::Error> {
        // SAFETY: per the contract, a valid Context reference on this thread;
        // `obj` is only used to create a global reference.
        let obj = unsafe { JObject::from_raw(env, context.cast()) };
        *lock(&CONTEXT) = Some(env.new_global_ref(&obj)?);
        Ok(())
    })
    .map_err(|e| NetError::io(format!("attach/register Context: {e}")))
}

/// Forget the registered `Context`.
pub fn clear_runtime() {
    *lock(&CONTEXT) = None;
}

pub(crate) fn java_vm() -> Result<JavaVM, NetError> {
    if let Ok(vm) = JavaVM::singleton() {
        return Ok(vm);
    }
    match created_vm() {
        // SAFETY: the runtime's own, live JavaVM.
        Some(vm) => Ok(unsafe { JavaVM::from_raw(vm) }),
        None => Err(NetError::Unsupported(
            "android (no JavaVM: System.loadLibrary, register_runtime, or API 31+)",
        )),
    }
}

/// The process VM via `JNI_GetCreatedJavaVMs` (public in `libnativehelper`
/// since API 31), for hosts that never ran our `JNI_OnLoad` (e.g.
/// `NativeActivity`). Looked up with `dlsym` so older releases load fine.
fn created_vm() -> Option<*mut jni::sys::JavaVM> {
    type GetCreated =
        unsafe extern "system" fn(*mut *mut jni::sys::JavaVM, jsize, *mut jsize) -> jint;
    // SAFETY: plain dlopen of a public NDK library by a NUL-terminated
    // name; the handle is intentionally never closed (the VM outlives us).
    let lib = unsafe { libc::dlopen(c"libnativehelper.so".as_ptr(), libc::RTLD_NOW) };
    if lib.is_null() {
        return None;
    }
    // SAFETY: `lib` is a live handle; the name is NUL-terminated.
    let sym = unsafe { libc::dlsym(lib, c"JNI_GetCreatedJavaVMs".as_ptr()) };
    if sym.is_null() {
        return None;
    }
    // SAFETY: `JNI_GetCreatedJavaVMs` has exactly this C signature (jni.h).
    let get: GetCreated = unsafe { std::mem::transmute::<*mut c_void, GetCreated>(sym) };
    let mut vm = std::ptr::null_mut();
    let mut n: jsize = 0;
    // SAFETY: room for one VM, as `bufLen` says.
    let rc = unsafe { get(&raw mut vm, 1, &raw mut n) };
    (rc == JNI_OK && n > 0 && !vm.is_null()).then_some(vm)
}

/// Local Context ref; caches a single Global on first success.
pub(crate) fn app_context<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, NetError> {
    if let Some(g) = lock(&CONTEXT).as_ref() {
        return env
            .new_local_ref(g)
            .map_err(|e| NetError::io(format!("Context local: {e}")));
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
            NetError::io(format!("ActivityThread.currentApplication: {e}"))
        })?
        .l()
        .map_err(|e| NetError::io(format!("Application: {e}")))?;

    if app.is_null() {
        return Err(NetError::io(
            "ActivityThread.currentApplication() returned null",
        ));
    }
    cache_context(env, &app)
}

fn cache_context<'a>(env: &mut Env<'a>, obj: &JObject<'_>) -> Result<JObject<'a>, NetError> {
    let global = env
        .new_global_ref(obj)
        .map_err(|e| NetError::io(format!("global Context: {e}")))?;
    let local = env
        .new_local_ref(&global)
        .map_err(|e| NetError::io(format!("Context local: {e}")))?;
    *lock(&CONTEXT) = Some(global);
    Ok(local)
}

#[inline]
pub(crate) fn clear_exception(env: &mut Env<'_>) {
    if env.exception_check() {
        env.exception_clear();
    }
}

/// JNI failure with the pending Java exception cleared; the exception
/// class picks the taxonomy variant.
#[inline]
pub(crate) fn jerr(env: &mut Env<'_>, e: jni::errors::Error) -> NetError {
    let class = pending_exception_class(env);
    clear_exception(env);
    classify(class.as_deref(), e)
}

/// Taxonomy variant for a Java exception class.
pub(crate) fn classify(class: Option<&str>, e: jni::errors::Error) -> NetError {
    let msg = e.to_string();
    match class {
        Some("java.net.UnknownHostException") => NetError::Dns(msg),
        Some("java.net.SocketTimeoutException") => NetError::timeout(crate::TimeoutPhase::Idle),
        Some(
            "java.net.ConnectException"
            | "java.net.NoRouteToHostException"
            | "java.net.PortUnreachableException",
        ) => NetError::Connect(msg),
        Some(c) if c.starts_with("javax.net.ssl.") => NetError::Tls(msg),
        Some(
            "java.net.MalformedURLException"
            | "java.net.ProtocolException"
            | "java.lang.IllegalArgumentException",
        ) => NetError::Invalid(msg),
        _ => NetError::from(e),
    }
}

/// `true` for the linkage errors that mean "this API is not on the device".
pub(crate) fn is_missing_class(class: Option<&str>) -> bool {
    matches!(
        class,
        Some("java.lang.NoClassDefFoundError" | "java.lang.ClassNotFoundException")
    )
}

/// Class name of the pending exception, if any (the exception is cleared).
pub(crate) fn pending_exception_class(env: &mut Env<'_>) -> Option<String> {
    if !env.exception_check() {
        return None;
    }
    let ex = env.exception_occurred()?;
    env.exception_clear();
    let cls = env
        .call_method(
            &ex,
            jni_str!("getClass"),
            jni_sig!(() -> java.lang.Class),
            &[],
        )
        .ok()?
        .l()
        .ok()?;
    let name = env
        .call_method(
            &cls,
            jni_str!("getName"),
            jni_sig!(() -> java.lang.String),
            &[],
        )
        .ok()?
        .l()
        .ok()?;
    let name = env.cast_local::<jni::objects::JString<'_>>(name).ok()?;
    name.try_to_string(env).ok()
}
