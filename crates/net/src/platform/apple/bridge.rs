//! Rust ownership ↔ Foundation retain/release.
//!
//! ## Layering
//!
//! - **Unsafe primitives** (this module): pointer/lifetime contracts spelled out
//!   once, validated at the boundary.
//! - **Safe wrappers**: request/WS/error logic stays in safe Rust and only moves
//!   values through these APIs.
//!
//! Prefer [`IntoNsData`] over [`IntoNsString`] whenever the API accepts
//! `NSData`. Keep `NoCopy` `NSString` off hot header/URL paths (`__TEXT` cost).

use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained};
use objc2_foundation::{NSData, NSString, NSUTF8StringEncoding, NSURL};

/// [`Bytes`] known to be UTF-8 — the only input to `NoCopy` [`NSString`].
#[derive(Debug)]
pub(super) struct Utf8Bytes(Bytes);

impl Utf8Bytes {
    /// # Safety
    /// `bytes` must be valid UTF-8 for its whole lifetime.
    #[inline]
    pub(super) unsafe fn from_utf8_unchecked(bytes: Bytes) -> Self {
        Self(bytes)
    }

}

impl AsRef<[u8]> for Utf8Bytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Utf8Bytes> for Bytes {
    #[inline]
    fn from(b: Utf8Bytes) -> Self {
        b.0
    }
}

/// Owned Rust bytes → Foundation `NoCopy` `NSData`.
pub(super) trait IntoNsData: Sized {
    fn into_nsdata(self) -> Retained<NSData>;
}

impl IntoNsData for Bytes {
    #[inline]
    fn into_nsdata(self) -> Retained<NSData> {
        nocopy_bytes(self, |ptr, len, dealloc| {
            // SAFETY: buffer owned by `dealloc` for the `NSData` lifetime.
            unsafe {
                NSData::initWithBytesNoCopy_length_deallocator(
                    NSData::alloc(),
                    ptr,
                    len,
                    Some(dealloc),
                )
            }
        })
        .unwrap_or_else(NSData::new)
    }
}

/// Proven UTF-8 bytes → `NoCopy` `NSString` (WS text only).
pub(super) trait IntoNsString: Sized {
    fn into_nsstring(self) -> Retained<NSString>;
}

impl IntoNsString for Utf8Bytes {
    #[inline]
    fn into_nsstring(self) -> Retained<NSString> {
        nocopy_bytes(Bytes::from(self), |ptr, len, dealloc| {
            // SAFETY: UTF-8 via [`Utf8Bytes`]; buffer owned by `dealloc`.
            unsafe {
                NSString::initWithBytesNoCopy_length_encoding_deallocator(
                    NSString::alloc(),
                    ptr,
                    len,
                    NSUTF8StringEncoding,
                    Some(dealloc),
                )
            }
            .expect("net: NSString UTF-8 NoCopy init")
        })
        .unwrap_or_else(NSString::new)
    }
}

/// Pool-scoped UTF-8 view of an `NSString`.
pub(super) trait NsUtf8 {
    /// # Safety
    /// `pool` must be the innermost autorelease pool; the `&str` must not
    /// escape it (same contract as [`NSString::to_str`]).
    unsafe fn utf8<'r, 's: 'r, 'p: 'r>(&'s self, pool: AutoreleasePool<'p>) -> &'r str;

    /// One owned UTF-8 buffer: shared `NSData` when possible, else pool copy.
    fn to_bytes(&self, pool: AutoreleasePool<'_>) -> Bytes;

    /// Owned `String` using an ambient pool (avoids a nested pool).
    fn to_owned_string_in(&self, pool: AutoreleasePool<'_>) -> String {
        // SAFETY: caller supplies the innermost pool.
        unsafe { self.utf8(pool) }.to_owned()
    }
}

impl NsUtf8 for NSString {
    #[inline]
    unsafe fn utf8<'r, 's: 'r, 'p: 'r>(&'s self, pool: AutoreleasePool<'p>) -> &'r str {
        // SAFETY: caller upholds the pool contract.
        unsafe { self.to_str(pool) }
    }

    fn to_bytes(&self, pool: AutoreleasePool<'_>) -> Bytes {
        if let Some(data) = self.dataUsingEncoding(NSUTF8StringEncoding) {
            return bytes_from_nsdata(&data);
        }
        // SAFETY: `self` held for this pool; innermost pool.
        Bytes::copy_from_slice(unsafe { self.utf8(pool) }.as_bytes())
    }
}

/// Copying `&str` → `NSString` (cold paths: headers, methods, proxy).
#[inline]
pub(super) fn nsstring_from_str(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// `&str` → `NSURL` (returns `None` if Foundation rejects the string).
#[inline]
pub(super) fn nsurl_from_str(s: &str) -> Option<Retained<NSURL>> {
    NSURL::URLWithString(&nsstring_from_str(s))
}

/// Optional object pointer from a Foundation block argument.
///
/// # Safety
/// `ptr` is null or a valid `T` for `'a`.
#[inline]
pub(super) unsafe fn opt_ref<'a, T>(ptr: *mut T) -> Option<&'a T> {
    // SAFETY: caller contract.
    unsafe { ptr.as_ref() }
}

/// Non-null object pointer from a Foundation block argument.
///
/// # Safety
/// `ptr` points to a valid `T` for `'a`.
#[inline]
pub(super) unsafe fn nn_ref<'a, T>(ptr: NonNull<T>) -> &'a T {
    // SAFETY: caller contract.
    unsafe { ptr.as_ref() }
}

/// Contiguous byte view from an `enumerateByteRanges` callback.
///
/// # Safety
/// `ptr` points to at least `len` readable bytes for `'a`.
#[inline]
pub(super) unsafe fn bytes_from_ptr<'a>(ptr: NonNull<c_void>, len: usize) -> &'a [u8] {
    // SAFETY: caller contract.
    unsafe { std::slice::from_raw_parts(ptr.as_ptr().cast::<u8>(), len) }
}

/// Immutable `NSData` as a [`Bytes`] owner — `Drop` releases the Objective-C object.
struct ImmNsData(Retained<NSData>);

// SAFETY: built from an immutable `NSData` retain/copy; bytes are never mutated.
unsafe impl Send for ImmNsData {}
// SAFETY: as above (read-only).
unsafe impl Sync for ImmNsData {}

impl AsRef<[u8]> for ImmNsData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: immutable snapshot; pointer valid for owner lifetime.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

/// Retain/copy immutable `NSData` into a Send [`Bytes`] (release on Drop).
#[inline]
pub(super) fn bytes_from_nsdata(data: &NSData) -> Bytes {
    use objc2_foundation::NSCopying;
    Bytes::from_owner(ImmNsData(data.copy()))
}

/// Shared `NoCopy` ownership: deallocator block owns `bytes`.
///
/// Returns `None` for an empty buffer (callers construct an empty Foundation object).
#[inline(never)]
fn nocopy_bytes<R>(
    bytes: Bytes,
    init: impl FnOnce(
        NonNull<c_void>,
        usize,
        &block2::DynBlock<dyn Fn(NonNull<c_void>, usize)>,
    ) -> R,
) -> Option<R> {
    let ptr = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>())?;
    let len = bytes.len();
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes;
    });
    Some(init(ptr, len, &dealloc))
}

#[cfg(test)]
mod tests {
    use objc2::rc::autoreleasepool;

    use super::*;

    #[test]
    fn nsstring_from_str_and_url() {
        let s = nsstring_from_str("https://example.com/");
        autoreleasepool(|pool| {
            assert_eq!(s.to_owned_string_in(pool), "https://example.com/");
        });
        assert!(nsurl_from_str("https://example.com/").is_some());
    }

    #[test]
    fn utf8_bytes_to_nsstring_round_trip() {
        // SAFETY: static ASCII is UTF-8.
        let s = unsafe { Utf8Bytes::from_utf8_unchecked(Bytes::from_static(b"hi")) }.into_nsstring();
        autoreleasepool(|pool| {
            assert_eq!(s.to_owned_string_in(pool), "hi");
        });
    }
}
