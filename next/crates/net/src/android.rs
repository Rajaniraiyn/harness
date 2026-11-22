//! Android: the app-provided JNI context that lets `Client::new` use HttpEngine.

use std::{ffi::c_void, fmt, ptr::NonNull};

use crate::Error;

/// App-provided JNI context: the VM, an `android.content.Context` and a
/// `java.util.concurrent.Executor`.
///
/// Holds process-lifetime global references; build it once and [`register`] it.
pub struct Host {
    vm: NonNull<jni::sys::JavaVM>,
    context: NonNull<c_void>,
    executor: NonNull<c_void>,
}

// SAFETY: `vm` is the process-wide JavaVM, usable from any thread; `context` and `executor`
// are JNI global references, which any attached thread may use. Nothing is mutated.
unsafe impl Send for Host {}
// SAFETY: as for `Send`; every access goes through the thread-safe JNI function table.
unsafe impl Sync for Host {}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("vm", &self.vm)
            .field("context", &self.context)
            .field("executor", &self.executor)
            .finish()
    }
}

impl Host {
    /// Captures the VM and promotes `context` and `executor` to global references.
    ///
    /// # Safety
    ///
    /// `vm` is the process's `JavaVM`; `context` and `executor` are valid JNI references on
    /// the calling thread.
    ///
    /// # Errors
    ///
    /// [`Kind::Invalid`](crate::Kind::Invalid) for a null argument,
    /// [`Kind::Unsupported`](crate::Kind::Unsupported) when HttpEngine is unavailable.
    pub unsafe fn from_raw(
        vm: *mut jni::sys::JavaVM,
        context: jni::sys::jobject,
        executor: jni::sys::jobject,
    ) -> Result<Self, Error> {
        todo!("U7: HttpEngine host")
    }
}

/// Installs the host once per process; `Client::new` then uses HttpEngine.
///
/// # Errors
///
/// [`Kind::Invalid`](crate::Kind::Invalid) on a second call.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Phase 0 stub; its unit consumes the arguments"
)]
pub fn register(host: Host) -> Result<(), Error> {
    todo!("U7: HttpEngine host")
}
