//! Thin FFI to Android `ALooper` — the OS event loop for native threads.

use std::ffi::c_void;
use std::ptr::NonNull;

#[repr(C)]
pub struct ALooper {
    _private: [u8; 0],
}

pub type ALooperPtr = NonNull<ALooper>;

pub const ALOOPER_PREPARE_ALLOW_NON_CALLBACKS: i32 = 1 << 0;
pub const ALOOPER_POLL_ERROR: i32 = -4;

#[link(name = "android")]
unsafe extern "C" {
    pub fn ALooper_prepare(opts: i32) -> *mut ALooper;
    pub fn ALooper_acquire(looper: *mut ALooper);
    pub fn ALooper_release(looper: *mut ALooper);
    pub fn ALooper_pollOnce(
        timeout_millis: i32,
        out_fd: *mut i32,
        out_events: *mut i32,
        out_data: *mut *mut c_void,
    ) -> i32;
    pub fn ALooper_wake(looper: *mut ALooper);
}

/// Acquired looper for the current thread (creates one if needed).
pub fn prepare() -> Option<ALooperPtr> {
    // SAFETY: NDK ALooper_prepare; returns null only on failure.
    let p = unsafe { ALooper_prepare(ALOOPER_PREPARE_ALLOW_NON_CALLBACKS) };
    let nn = NonNull::new(p)?;
    // SAFETY: valid looper; balanced by ALooper_release in OsPark::drop.
    unsafe { ALooper_acquire(nn.as_ptr()) };
    Some(nn)
}
