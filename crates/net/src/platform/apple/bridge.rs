//! Rust ownership ↔ Foundation retain/release.
//!
//! Two models, one boundary:
//!
//! | Rust | Foundation | Glue |
//! |---|---|---|
//! | `Drop` / move | `retain` / `release` | [`Retained`] — release on Drop |
//! | owned [`Bytes`] | `NoCopy` `NSData` / UTF-8 `NSString` | deallocator block owns the `Bytes` |
//! | `&str` (pool) | `NSString` UTF-8 storage | [`NsUtf8::utf8`] inside `autoreleasepool` |
//! | [`Bytes`] as owner | immutable `NSData` | [`bytes_from_nsdata`] retains into `ImmNsData` |
//!
//! Call sites should move values through these helpers instead of hand-rolling
//! `RcBlock` deallocators or `to_string()` on `NSString`. Keep `NoCopy` string
//! conversion off hot header/URL paths — its block glue is large in `__TEXT`.

use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained};
use objc2_foundation::{NSData, NSString, NSUTF8StringEncoding};

/// Owned Rust bytes → Foundation `NoCopy` buffer.
///
/// When the Foundation object is released, the deallocator block drops the
/// [`Bytes`] — no manual lifetime tracking at the call site.
pub(super) trait IntoNsData: Sized {
    fn into_nsdata(self) -> Retained<NSData>;
}

impl IntoNsData for Bytes {
    #[inline(never)]
    fn into_nsdata(self) -> Retained<NSData> {
        let Some(ptr) = NonNull::new(self.as_ptr().cast_mut().cast::<c_void>()) else {
            return NSData::new();
        };
        let len = self.len();
        let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
            let _owner = &self;
        });
        // SAFETY: `ptr..ptr+len` stays valid and unmutated while the block
        // (which owns `self`) lives; NSData never writes through a NoCopy buffer.
        unsafe {
            NSData::initWithBytesNoCopy_length_deallocator(NSData::alloc(), ptr, len, Some(&dealloc))
        }
    }
}

/// Owned UTF-8 [`Bytes`] → `NoCopy` `NSString` (WS text and similar).
///
/// Prefer [`IntoNsData`] whenever the API accepts `NSData`. This path exists
/// because `NSURLSessionWebSocketMessage` text frames require `NSString`.
pub(super) trait IntoNsString: Sized {
    fn into_nsstring(self) -> Retained<NSString>;
}

impl IntoNsString for Bytes {
    #[inline(never)]
    fn into_nsstring(self) -> Retained<NSString> {
        let Some(ptr) = NonNull::new(self.as_ptr().cast_mut().cast::<c_void>()) else {
            return NSString::new();
        };
        let len = self.len();
        let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
            let _owner = &self;
        });
        // SAFETY: UTF-8 for the `NSString` lifetime (held by `dealloc`);
        // `NoCopy` does not mutate the buffer.
        unsafe {
            NSString::initWithBytesNoCopy_length_encoding_deallocator(
                NSString::alloc(),
                ptr,
                len,
                NSUTF8StringEncoding,
                Some(&dealloc),
            )
        }
        .expect("net: NSString UTF-8 NoCopy init")
    }
}

/// Pool-scoped UTF-8 view of an `NSString` (objc2 fast path / alloc into pool).
pub(super) trait NsUtf8 {
    /// # Safety
    /// `pool` must be the innermost autorelease pool; the `&str` must not
    /// escape it (same contract as [`NSString::to_str`]).
    unsafe fn utf8<'r, 's: 'r, 'p: 'r>(&'s self, pool: AutoreleasePool<'p>) -> &'r str;

    /// One owned UTF-8 buffer: shared `NSData` when possible, else pool copy.
    fn to_bytes(&self, pool: AutoreleasePool<'_>) -> Bytes;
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
        // SAFETY: `self` is immutable and held for this pool.
        Bytes::copy_from_slice(unsafe { self.utf8(pool) }.as_bytes())
    }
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
pub(super) fn bytes_from_nsdata(data: &NSData) -> Bytes {
    use objc2_foundation::NSCopying;
    Bytes::from_owner(ImmNsData(data.copy()))
}
