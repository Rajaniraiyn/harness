//! Rust ownership ↔ Foundation retain/release.
//!
//! ## Layering
//!
//! - **Unsafe primitives** (this module): pointer/lifetime contracts spelled out
//!   once, validated at the boundary.
//! - **Safe wrappers / traits**: algorithms and request logic stay in safe Rust
//!   and only move values through these APIs.
//!
//! ## Two models, one boundary
//!
//! | Rust | Foundation | Glue |
//! |---|---|---|
//! | `Drop` / move | `retain` / `release` | [`Retained`] — release on Drop |
//! | owned [`Bytes`] | `NoCopy` `NSData` | [`IntoNsData`] — deallocator owns `Bytes` |
//! | [`Utf8Bytes`] | `NoCopy` UTF-8 `NSString` | [`IntoNsString`] — UTF-8 proven at construction |
//! | `&str` (pool) | `NSString` UTF-8 storage | [`NsUtf8::utf8`] inside `autoreleasepool` |
//! | [`Bytes`] as owner | immutable `NSData` | [`bytes_from_nsdata`] → Drop releases |
//! | `*mut T` from blocks | `&T` | [`opt_ref`] |
//! | enumerate ranges | `&[u8]` | [`bytes_from_ptr`] |
//!
//! Prefer [`IntoNsData`] over [`IntoNsString`] whenever the API accepts
//! `NSData`. Keep `NoCopy` `NSString` off hot header/URL paths (`__TEXT` cost).

use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained, autoreleasepool};
use objc2_foundation::{NSData, NSString, NSUTF8StringEncoding, NSURL};

/// [`Bytes`] that are known UTF-8 — the only input to `NoCopy` [`NSString`].
///
/// Construct via [`Self::new`] (validates) or [`Self::from_utf8_unchecked`]
/// when a higher layer already proved UTF-8 (e.g. `WsMessage::Text`).
#[derive(Debug, Clone)]
pub(super) struct Utf8Bytes(Bytes);

impl Utf8Bytes {
    /// Validate UTF-8; on failure return the buffer unchanged.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "safe construction API; WS text uses from_utf8_unchecked")
    )]
    pub(super) fn new(bytes: Bytes) -> Result<Self, Bytes> {
        match std::str::from_utf8(&bytes) {
            Ok(_) => Ok(Self(bytes)),
            Err(_) => Err(bytes),
        }
    }

    /// # Safety
    /// `bytes` must be valid UTF-8 for its whole lifetime.
    #[inline]
    pub(super) unsafe fn from_utf8_unchecked(bytes: Bytes) -> Self {
        Self(bytes)
    }

    #[inline]
    #[cfg_attr(not(test), expect(dead_code, reason = "safe view API paired with new()"))]
    pub(super) fn as_str(&self) -> &str {
        // SAFETY: maintained by constructors.
        unsafe { std::str::from_utf8_unchecked(&self.0) }
    }

    #[inline]
    #[cfg_attr(not(test), expect(dead_code, reason = "safe unwrap API paired with new()"))]
    pub(super) fn into_bytes(self) -> Bytes {
        self.0
    }
}

impl AsRef<[u8]> for Utf8Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Owned Rust bytes → Foundation `NoCopy` `NSData`.
///
/// When the Foundation object is released, the deallocator block drops the
/// buffer — no manual lifetime tracking at the call site.
pub(super) trait IntoNsData: Sized {
    fn into_nsdata(self) -> Retained<NSData>;
}

impl IntoNsData for Bytes {
    #[inline(never)]
    fn into_nsdata(self) -> Retained<NSData> {
        nocopy_nsdata(self)
    }
}

impl IntoNsData for Utf8Bytes {
    #[inline]
    fn into_nsdata(self) -> Retained<NSData> {
        self.0.into_nsdata()
    }
}

/// Proven UTF-8 bytes → `NoCopy` `NSString` (WS text and similar).
pub(super) trait IntoNsString: Sized {
    fn into_nsstring(self) -> Retained<NSString>;
}

impl IntoNsString for Utf8Bytes {
    #[inline(never)]
    fn into_nsstring(self) -> Retained<NSString> {
        nocopy_nsstring(self.0)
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

    /// Owned `String` via an innermost pool (safe at the call site).
    fn to_owned_string(&self) -> String {
        autoreleasepool(|pool| {
            // SAFETY: pool is innermost for this closure.
            unsafe { self.utf8(pool) }.to_owned()
        })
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
        // SAFETY: `self` is immutable and held for this pool.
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

/// Optional Objective-C object pointer from a Foundation block argument.
///
/// # Safety
/// `ptr` is null or a valid `T` for `'a` (Foundation callback contract).
#[inline]
pub(super) unsafe fn opt_ref<'a, T>(ptr: *mut T) -> Option<&'a T> {
    // SAFETY: caller contract.
    unsafe { ptr.as_ref() }
}

/// Contiguous byte view from an `enumerateByteRanges` / similar callback.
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

#[inline(never)]
fn nocopy_nsdata(bytes: Bytes) -> Retained<NSData> {
    let Some(ptr) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) else {
        return NSData::new();
    };
    let len = bytes.len();
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes;
    });
    // SAFETY: `ptr..ptr+len` stays valid and unmutated while the block (which
    // owns `bytes`) lives; NSData never writes through a NoCopy buffer.
    unsafe {
        NSData::initWithBytesNoCopy_length_deallocator(NSData::alloc(), ptr, len, Some(&dealloc))
    }
}

#[inline(never)]
fn nocopy_nsstring(bytes: Bytes) -> Retained<NSString> {
    let Some(ptr) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) else {
        return NSString::new();
    };
    let len = bytes.len();
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes;
    });
    // SAFETY: `bytes` is UTF-8 ([`Utf8Bytes`] constructors); NoCopy does not mutate.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_bytes_validates_and_round_trips() {
        let ok = Utf8Bytes::new(Bytes::from_static(b"hello")).expect("utf8");
        assert_eq!(ok.as_str(), "hello");
        assert_eq!(ok.into_bytes().as_ref(), b"hello");
        assert!(Utf8Bytes::new(Bytes::from_static(b"\xff")).is_err());
    }

    #[test]
    fn nsstring_from_str_and_url() {
        let s = nsstring_from_str("https://example.com/");
        assert_eq!(s.to_owned_string(), "https://example.com/");
        assert!(nsurl_from_str("https://example.com/").is_some());
        assert!(nsurl_from_str("not a url \0").is_none() || nsurl_from_str("").is_some());
    }
}
