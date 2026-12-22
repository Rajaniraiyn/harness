//! Rust ownership ↔ Foundation retain / release, spelled out once.
//!
//! The unsafe pointer and lifetime contracts live here; the request,
//! delegate and WebSocket code moves values through these helpers in safe
//! Rust: `Bytes` → `NoCopy` `NSData` / `NSString` (the deallocator block owns
//! the buffer), `NSData` → `Bytes` (the owner holds a retained immutable
//! copy), and pool-scoped UTF-8 views of `NSString`s.

use std::ffi::c_void;
use std::ptr::NonNull;

use block2::RcBlock;
use bytes::Bytes;
use objc2::AnyThread;
use objc2::rc::{AutoreleasePool, Retained};
#[cfg(feature = "ws")]
use objc2_foundation::NSUTF8StringEncoding;
use objc2_foundation::{NSCopying, NSData, NSString, NSURL};

/// Owned bytes → a `NoCopy` `NSData` whose deallocator releases them.
pub(super) fn nsdata_from_bytes(bytes: Bytes) -> Retained<NSData> {
    let Some((ptr, len, dealloc)) = nocopy(bytes) else {
        return NSData::new();
    };
    // SAFETY: `ptr` / `len` describe the immutable buffer `dealloc` owns;
    // Foundation keeps the block (and so the buffer) alive for the
    // `NSData`'s lifetime and never writes through `ptr`.
    unsafe {
        NSData::initWithBytesNoCopy_length_deallocator(NSData::alloc(), ptr, len, Some(&dealloc))
    }
}

/// UTF-8 text → a `NoCopy` `NSString` (a copying one if Foundation refuses
/// the buffer); `None` when `text` is not UTF-8.
#[cfg(feature = "ws")]
pub(super) fn nsstring_from_utf8(text: Bytes) -> Option<Retained<NSString>> {
    let keep = text.clone();
    let s = std::str::from_utf8(&keep).ok()?;
    let Some((ptr, len, dealloc)) = nocopy(text) else {
        return Some(NSString::new());
    };
    // SAFETY: the buffer is valid UTF-8 (checked above) and immutable; the
    // deallocator block owns it for the string's lifetime.
    let made = unsafe {
        NSString::initWithBytesNoCopy_length_encoding_deallocator(
            NSString::alloc(),
            ptr,
            len,
            NSUTF8StringEncoding,
            Some(&dealloc),
        )
    };
    Some(made.unwrap_or_else(|| NSString::from_str(s)))
}

/// A `NoCopy` deallocator block (it owns the buffer).
type Dealloc = RcBlock<dyn Fn(NonNull<c_void>, usize)>;

/// The pieces of a `NoCopy` init: `None` for an empty buffer.
fn nocopy(bytes: Bytes) -> Option<(NonNull<c_void>, usize, Dealloc)> {
    if bytes.is_empty() {
        return None;
    }
    let ptr = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>())?;
    let len = bytes.len();
    // The block owns `bytes`; Foundation releases the block (and with it
    // the buffer) when the object dies.
    let dealloc = RcBlock::new(move |_: NonNull<c_void>, _: usize| {
        let _owner = &bytes;
    });
    Some((ptr, len, dealloc))
}

/// `&str` → `NSString` (a copy; headers, methods, proxy fields).
pub(super) fn nsstring(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// `&str` → `NSURL` (`None`: Foundation rejects the string).
pub(super) fn nsurl(s: &str) -> Option<Retained<NSURL>> {
    NSURL::URLWithString(&nsstring(s))
}

/// An owned copy of an `NSString`.
pub(super) fn owned_string(s: &NSString, pool: AutoreleasePool<'_>) -> String {
    // SAFETY: the view is copied before this pool (the innermost one the
    // caller holds) drains.
    unsafe { s.to_str(pool) }.to_owned()
}

/// A pool-scoped UTF-8 view of an `NSString`.
///
/// # Safety
/// `pool` must be the innermost autorelease pool and `s` must stay alive
/// and unmutated while the view is used (the `NSString::to_str` contract).
pub(super) unsafe fn utf8<'r, 's: 'r, 'p: 'r>(
    s: &'s NSString,
    pool: AutoreleasePool<'p>,
) -> &'r str {
    // SAFETY: the caller upholds the contract above.
    unsafe { s.to_str(pool) }
}

/// The UTF-8 bytes of an `NSString` as owned [`Bytes`] (shares the
/// `NSData` Foundation produces, else one copy).
#[cfg(feature = "ws")]
pub(super) fn string_bytes(s: &NSString, pool: AutoreleasePool<'_>) -> Bytes {
    if let Some(data) = s.dataUsingEncoding(NSUTF8StringEncoding) {
        return bytes_from_nsdata(&data);
    }
    Bytes::copy_from_slice(owned_string(s, pool).as_bytes())
}

/// A null-or-valid object pointer from a block argument.
///
/// # Safety
/// `ptr` is null or points to a valid `T` for `'a`.
#[cfg(feature = "ws")]
pub(super) unsafe fn opt_ref<'a, T>(ptr: *mut T) -> Option<&'a T> {
    // SAFETY: the caller's contract.
    unsafe { ptr.as_ref() }
}

/// A non-null object pointer from a block argument.
///
/// # Safety
/// `ptr` points to a valid `T` for `'a`.
pub(super) unsafe fn nn_ref<'a, T>(ptr: NonNull<T>) -> &'a T {
    // SAFETY: the caller's contract.
    unsafe { ptr.as_ref() }
}

/// The byte range an `enumerateByteRangesUsingBlock:` callback received.
///
/// # Safety
/// `ptr` points to at least `len` readable bytes for `'a`.
pub(super) unsafe fn byte_range<'a>(ptr: NonNull<c_void>, len: usize) -> &'a [u8] {
    // SAFETY: the caller's contract.
    unsafe { std::slice::from_raw_parts(ptr.as_ptr().cast::<u8>(), len) }
}

/// An immutable `NSData` as a [`Bytes`] owner: dropping it releases the
/// object.
struct ImmutableData(Retained<NSData>);

// SAFETY: the `NSData` is an immutable copy (never mutated by anyone) and
// retain / release are thread-safe.
unsafe impl Send for ImmutableData {}
// SAFETY: as above: shared access only reads.
unsafe impl Sync for ImmutableData {}

impl AsRef<[u8]> for ImmutableData {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the object is immutable, so its bytes stay put for as long
        // as `self` holds the retain.
        unsafe { self.0.as_bytes_unchecked() }
    }
}

/// An `NSData` as [`Bytes`] without copying the payload (`copy` of an
/// immutable `NSData` is a retain; a mutable one is snapshotted).
pub(super) fn bytes_from_nsdata(data: &NSData) -> Bytes {
    Bytes::from_owner(ImmutableData(data.copy()))
}

#[cfg(test)]
mod tests {
    use objc2::rc::autoreleasepool;

    use super::*;

    #[test]
    fn strings_and_urls() {
        let s = nsstring("https://example.com/");
        autoreleasepool(|pool| assert_eq!(owned_string(&s, pool), "https://example.com/"));
        assert!(nsurl("https://example.com/").is_some());
    }

    #[test]
    fn nocopy_round_trips() {
        let text = Bytes::from_static(b"hi");
        let s = nsstring_from_utf8(text.clone()).unwrap();
        assert!(nsstring_from_utf8(Bytes::from_static(b"\xff")).is_none());
        autoreleasepool(|pool| assert_eq!(string_bytes(&s, pool), text));
        let data = nsdata_from_bytes(Bytes::from_static(b"\x00\x01"));
        assert_eq!(bytes_from_nsdata(&data).as_ref(), b"\x00\x01");
        assert!(nsdata_from_bytes(Bytes::new()).is_empty());
    }
}
