//! Libraries the OS has, opened when they are first needed (`dlopen`).

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;

/// An open library. It stays open: what came from it may be used for good.
#[derive(Clone, Copy)]
pub(super) struct Library(NonNull<c_void>);

// SAFETY: a handle is only a name for the library, on every thread.
unsafe impl Send for Library {}
// SAFETY: as above; `dlsym` may be called by several threads at once.
unsafe impl Sync for Library {}

impl Library {
    /// # Safety
    /// The library's initializers run, and must be fit to run here.
    pub(super) unsafe fn open(name: &CStr) -> Result<Self, String> {
        // SAFETY: `name` ends with a NUL; the rest is up to the caller.
        let lib = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        NonNull::new(lib).map(Self).ok_or_else(why)
    }

    /// The function `name`.
    ///
    /// # Safety
    /// `F` must be the type it has: a function pointer.
    pub(super) unsafe fn get<F: Copy>(self, name: &CStr) -> Result<F, String> {
        const { assert!(size_of::<F>() == size_of::<NonNull<c_void>>()) };
        let symbol = self.symbol(name)?;
        // SAFETY: as large, and not null; the type is up to the caller.
        Ok(unsafe { std::mem::transmute_copy(&symbol) })
    }

    fn symbol(self, name: &CStr) -> Result<NonNull<c_void>, String> {
        // SAFETY: the library is open, and `name` ends with a NUL.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) }).ok_or_else(why)
    }
}

/// Why the last call failed, on this thread.
fn why() -> String {
    // SAFETY: no conditions.
    let text = unsafe { libc::dlerror() };
    if text.is_null() {
        return "not found".to_owned();
    }
    // SAFETY: it ends with a NUL, and stays until the next call on this thread.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(all(test, not(any(loom, miri))))]
mod tests {
    use super::*;

    #[test]
    fn what_is_missing_is_named() {
        // SAFETY: there is none.
        let none = unsafe { Library::open(c"libharness-none.so") };
        assert!(none.is_err_and(|e| e.contains("libharness-none")));
        #[cfg(target_os = "linux")]
        {
            // SAFETY: it is open already.
            let lib = unsafe { Library::open(c"libc.so.6") }.expect("it is there");
            // SAFETY: there is none.
            let none = unsafe { lib.get::<extern "C" fn()>(c"harness_none") };
            assert!(none.is_err_and(|e| e.contains("harness_none")));
        }
    }
}
