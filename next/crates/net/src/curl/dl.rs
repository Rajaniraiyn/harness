//! The two calls of `dlopen2::raw::Library` that `sym` uses, over libc, for Android: dlopen2
//! 0.9 does not build there (its unix module uses `once_cell` without declaring it).

use std::{
    ffi::{CString, c_void},
    mem,
    ptr::NonNull,
};

/// A library that did not open, or a symbol it lacks.
#[derive(Debug)]
pub(super) struct Error;

/// An opened shared library. One `sym` rejects is closed on drop; the accepted one is kept
/// for the process.
#[derive(Debug)]
pub(super) struct Library(NonNull<c_void>);

// SAFETY: a `dlopen` handle names a process-wide object; `dlsym` on it is thread-safe.
unsafe impl Send for Library {}
// SAFETY: as for `Send`.
unsafe impl Sync for Library {}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: the handle is open and closed only here; no symbol of a dropped library is
        // used (a library that qualifies is kept for the process).
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

impl Library {
    pub(super) fn open(name: &str) -> Result<Self, Error> {
        let name = CString::new(name).map_err(|_| Error)?;
        // SAFETY: `name` is a valid C string.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        NonNull::new(handle).map(Self).ok_or(Error)
    }

    /// The symbol `name` as `T`.
    ///
    /// # Safety
    ///
    /// `T` is a function pointer type that matches the symbol's C signature.
    pub(super) unsafe fn symbol<T: Copy>(&self, name: &str) -> Result<T, Error> {
        const {
            assert!(
                size_of::<T>() == size_of::<*mut c_void>(),
                "a function pointer"
            );
        };
        let name = CString::new(name).map_err(|_| Error)?;
        // SAFETY: the handle is open and `name` is a valid C string.
        let address = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        if address.is_null() {
            return Err(Error);
        }
        // SAFETY: a pointer-sized `T` that is a function pointer, per the contract.
        Ok(unsafe { mem::transmute_copy(&address) })
    }
}
