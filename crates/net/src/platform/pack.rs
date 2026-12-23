//! Request bodies, compressed by the libraries the OS has: zlib and zstd,
//! which libcurl brings into the process anyway (Linux), or zlib alone
//! (macOS). Nothing is linked; without them bodies go out as they are.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;

use libloading::Library;

#[cfg(target_vendor = "apple")]
const ZLIB: &str = "/usr/lib/libz.1.dylib";
#[cfg(not(target_vendor = "apple"))]
const ZLIB: &str = "libz.so.1";
const ZSTD: &str = "libzstd.so.1";

/// `z_stream` of zlib 1.x (its size is checked by `deflateInit2_`).
#[repr(C)]
struct Stream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *mut c_void,
    zfree: *mut c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

type Init = unsafe extern "C" fn(
    *mut Stream,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
    *const c_char,
    c_int,
) -> c_int;
type Bound = unsafe extern "C" fn(*mut Stream, c_ulong) -> c_ulong;
type Deflate = unsafe extern "C" fn(*mut Stream, c_int) -> c_int;
type End = unsafe extern "C" fn(*mut Stream) -> c_int;

struct Zlib {
    init: Init,
    bound: Bound,
    deflate: Deflate,
    end: End,
}

struct Zstd {
    bound: unsafe extern "C" fn(usize) -> usize,
    compress: unsafe extern "C" fn(*mut u8, usize, *const u8, usize, c_int) -> usize,
    is_error: unsafe extern "C" fn(usize) -> c_uint,
}

/// The library `name`, for good.
fn load(name: &str) -> Option<&'static Library> {
    // SAFETY: a compression library; its initializers do nothing of note.
    let lib = unsafe { Library::new(name) }.ok()?;
    Some(Box::leak(Box::new(lib)))
}

#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "one lookup after the other"
)]
fn zlib() -> Option<&'static Zlib> {
    static API: OnceLock<Option<Zlib>> = OnceLock::new();
    let api = || {
        let lib = load(ZLIB)?;
        // SAFETY: the types are those of `zlib.h`, the same in all of 1.x.
        unsafe {
            Some(Zlib {
                init: *lib.get(b"deflateInit2_\0").ok()?,
                bound: *lib.get(b"deflateBound\0").ok()?,
                deflate: *lib.get(b"deflate\0").ok()?,
                end: *lib.get(b"deflateEnd\0").ok()?,
            })
        }
    };
    API.get_or_init(api).as_ref()
}

#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "one lookup after the other"
)]
fn zstd() -> Option<&'static Zstd> {
    static API: OnceLock<Option<Zstd>> = OnceLock::new();
    let api = || {
        let lib = load(ZSTD)?;
        // SAFETY: the types are those of `zstd.h`, stable since 1.0.
        unsafe {
            Some(Zstd {
                bound: *lib.get(b"ZSTD_compressBound\0").ok()?,
                compress: *lib.get(b"ZSTD_compress\0").ok()?,
                is_error: *lib.get(b"ZSTD_isError\0").ok()?,
            })
        }
    };
    API.get_or_init(api).as_ref()
}

/// `body` as one gzip member.
pub(crate) fn gzip(body: &[u8]) -> Option<Vec<u8>> {
    /// The fastest: more of it takes three times as long to save a sixth.
    const LEVEL: c_int = 1;
    const DEFLATED: c_int = 8;
    /// The largest window, and gzip's header and checksum.
    const GZIP: c_int = 15 + 16;
    const MEMORY: c_int = 8;
    const FINISH: c_int = 4;
    const STREAM_END: c_int = 1;
    let api = zlib()?;
    let len = c_uint::try_from(body.len()).ok()?;
    let mut stream = Stream {
        next_in: body.as_ptr(),
        avail_in: len,
        total_in: 0,
        next_out: ptr::null_mut(),
        avail_out: 0,
        total_out: 0,
        msg: ptr::null(),
        state: ptr::null_mut(),
        zalloc: ptr::null_mut(),
        zfree: ptr::null_mut(),
        opaque: ptr::null_mut(),
        data_type: 0,
        adler: 0,
        reserved: 0,
    };
    // SAFETY: `stream` is as `zlib.h` wants it (null allocators are its own)
    // and stays where it is until `deflateEnd`; its input is all of `body`.
    let init = unsafe {
        (api.init)(
            &raw mut stream,
            LEVEL,
            DEFLATED,
            GZIP,
            MEMORY,
            0,
            c"1".as_ptr(),
            size_of::<Stream>() as c_int,
        )
    };
    if init != 0 {
        return None;
    }
    // SAFETY: the stream is initialized.
    let bound = unsafe { (api.bound)(&raw mut stream, c_ulong::from(len)) };
    let mut packed = Vec::with_capacity(usize::try_from(bound).ok()?);
    stream.next_out = packed.as_mut_ptr();
    stream.avail_out = c_uint::try_from(packed.capacity()).unwrap_or(c_uint::MAX);
    let room = stream.avail_out;
    // SAFETY: `next_out` has room for `avail_out` bytes.
    let done = unsafe { (api.deflate)(&raw mut stream, FINISH) };
    let written = (room - stream.avail_out) as usize;
    // SAFETY: the stream is initialized, and not used any more.
    unsafe { (api.end)(&raw mut stream) };
    if done != STREAM_END {
        return None;
    }
    // SAFETY: `deflate` wrote that many bytes from the start.
    unsafe { packed.set_len(written) };
    Some(packed)
}

/// `body` as one zstd frame.
pub(crate) fn zstandard(body: &[u8]) -> Option<Vec<u8>> {
    /// Its default.
    const LEVEL: c_int = 3;
    let api = zstd()?;
    // SAFETY: plain arithmetic.
    let bound = unsafe { (api.bound)(body.len()) };
    let mut packed = Vec::with_capacity(bound);
    // SAFETY: both ranges are as long as is said.
    let written = unsafe {
        (api.compress)(
            packed.as_mut_ptr(),
            packed.capacity(),
            body.as_ptr(),
            body.len(),
            LEVEL,
        )
    };
    // SAFETY: plain arithmetic.
    if unsafe { (api.is_error)(written) } != 0 {
        return None;
    }
    // SAFETY: that many bytes were written from the start.
    unsafe { packed.set_len(written) };
    Some(packed)
}

#[cfg(all(test, not(any(loom, miri))))]
mod tests {
    use super::*;

    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "one call after the other"
    )]
    /// What was compressed, by the same library.
    fn unzlib(packed: &[u8], size: usize) -> Vec<u8> {
        type Init = unsafe extern "C" fn(*mut Stream, c_int, *const c_char, c_int) -> c_int;
        let lib = load(ZLIB).expect("it is there");
        // SAFETY: the types are those of `zlib.h`, and so is the use.
        unsafe {
            let init = *lib.get::<Init>(b"inflateInit2_\0").expect("it is there");
            let inflate = *lib.get::<Deflate>(b"inflate\0").expect("it is there");
            let end = *lib.get::<End>(b"inflateEnd\0").expect("it is there");
            let mut out = Vec::with_capacity(size + 1);
            let mut stream: Stream = std::mem::zeroed();
            stream.next_in = packed.as_ptr();
            stream.avail_in = packed.len() as c_uint;
            stream.next_out = out.as_mut_ptr();
            stream.avail_out = out.capacity() as c_uint;
            let stream = &raw mut stream;
            assert_eq!(
                init(stream, 31, c"1".as_ptr(), size_of::<Stream>() as c_int),
                0
            );
            assert_eq!(inflate(stream, 4), 1, "all of it, and the checksum");
            out.set_len((*stream).total_out as usize);
            end(stream);
            out
        }
    }

    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "one call after the other"
    )]
    fn unzstd(packed: &[u8], size: usize) -> Vec<u8> {
        type Decompress = unsafe extern "C" fn(*mut u8, usize, *const u8, usize) -> usize;
        let lib = load(ZSTD).expect("it is there");
        let mut out = Vec::with_capacity(size + 1);
        // SAFETY: the type is that of `zstd.h`; both ranges are as long.
        unsafe {
            let decompress = *lib
                .get::<Decompress>(b"ZSTD_decompress\0")
                .expect("it is there");
            let n = decompress(out.as_mut_ptr(), size + 1, packed.as_ptr(), packed.len());
            out.set_len(n);
        }
        out
    }

    #[test]
    fn bodies_come_out_as_they_went_in() {
        let text = include_bytes!("pack.rs");
        // (Noise grows.)
        let mut x = 1_u32;
        let mut noise = || {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        };
        let noise: Vec<u8> = (0..100_000).map(|_| noise()).collect();
        for body in [&b""[..], b"{}", text, &text.repeat(40), &noise] {
            if zlib().is_some() {
                assert_eq!(unzlib(&gzip(body).expect("it is there"), body.len()), body);
                // What goes out where there is no such library.
                assert_eq!(unzlib(&super::super::gzip::gzip(body), body.len()), body);
            }
            if zstd().is_some() {
                assert_eq!(
                    unzstd(&zstandard(body).expect("it is there"), body.len()),
                    body
                );
            }
        }
        assert!(zlib().is_none() || gzip(text).expect("it is there").len() < text.len() / 2);
    }
}
