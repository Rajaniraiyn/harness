//! Handle ownership and asynchronous WinHTTP calls.

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

use windows_sys::Win32::{
    Foundation::GetLastError,
    Networking::WinHttp as wh,
    System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
};

use crate::{Code, Error, Kind};

pub(super) type Raw = *mut c_void;
pub(super) const CLOSED: Error = Error::new(Kind::Cancelled, "WinHTTP handle closed");

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
pub(super) struct Handle(Raw);

// SAFETY: an HINTERNET has no thread affinity: WinHTTP accepts it, and closes it, on any
// thread, and its status callbacks already run on WinHTTP's own threads.
unsafe impl Send for Handle {}
// SAFETY: `&Handle` only hands out the raw value; every use of it is an `unsafe` WinHTTP call
// justified where it is made. WinHTTP synchronizes its own handle state (concurrent calls on
// one request are refused with ERROR_WINHTTP_INCORRECT_HANDLE_STATE, never undefined), and the
// one call that ends the handle's life, `WinHttpCloseHandle`, needs `&mut` (Drop) or goes
// through `Gate`, which waits for every entered call first.
unsafe impl Sync for Handle {}

impl Handle {
    pub(super) fn new(raw: Raw, api: &'static str) -> Result<Self, Error> {
        if raw.is_null() {
            Err(last(api))
        } else {
            Ok(Self(raw))
        }
    }

    pub(super) fn raw(&self) -> Raw {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this owner has the sole right to close the handle.
        unsafe { wh::WinHttpCloseHandle(self.0) };
    }
}

const CLOSING: u32 = 1 << 31;

/// Closes once, after the last synchronous entry into WinHTTP returns.
#[derive(Debug)]
pub(super) struct Gate {
    handle: std::mem::ManuallyDrop<Handle>,
    calls: AtomicU32,
}

impl Gate {
    pub(super) fn new(handle: Handle) -> Self {
        Self {
            handle: std::mem::ManuallyDrop::new(handle),
            calls: AtomicU32::new(0),
        }
    }

    pub(super) fn call<T>(&self, f: impl FnOnce(Raw) -> Result<T, Error>) -> Result<T, Error> {
        self.calls
            .try_update(Ordering::AcqRel, Ordering::Acquire, |calls| {
                (calls & CLOSING == 0).then_some(calls + 1)
            })
            .map_err(|_| CLOSED)?;
        let _call = Call(self);
        f(self.handle.raw())
    }

    pub(super) fn close(&self) {
        if self.calls.fetch_or(CLOSING, Ordering::AcqRel) == 0 {
            self.close_now();
        }
    }

    fn close_now(&self) {
        // SAFETY: the counter grants one closer after all active calls have returned.
        unsafe { wh::WinHttpCloseHandle(self.handle.raw()) };
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.close();
    }
}

struct Call<'a>(&'a Gate);

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if self.0.calls.fetch_sub(1, Ordering::AcqRel) == CLOSING | 1 {
            self.0.close_now();
        }
    }
}

/// Installs the callback, then lends a strong count until `HANDLE_CLOSING`.
pub(super) fn attach<T>(
    h: Raw,
    owner: &Arc<T>,
    callback: wh::WINHTTP_STATUS_CALLBACK,
    flags: u32,
) -> Result<usize, Error> {
    // SAFETY: the handle is live and the callback has static lifetime.
    let prior = unsafe {
        wh::WinHttpSetStatusCallback(
            h,
            callback,
            flags | wh::WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
            0,
        )
    };
    if prior.is_some_and(|cb| cb as usize == usize::MAX) {
        return Err(last("WinHttpSetStatusCallback"));
    }
    let context = Arc::into_raw(Arc::clone(owner)) as usize;
    // SAFETY: the context value is a pointer-sized integer.
    if let Err(error) = unsafe { option(h, wh::WINHTTP_OPTION_CONTEXT_VALUE, context) } {
        // SAFETY: the failed option leaves the count with us.
        drop(unsafe { reclaim::<T>(context) });
        return Err(error);
    }
    Ok(context)
}

/// Takes back the strong count from the final callback or a failed context install.
///
/// # Safety
/// The context was lent by `attach` for T and has not been reclaimed.
pub(super) unsafe fn reclaim<T>(context: usize) -> Arc<T> {
    // SAFETY: the caller owns the lent strong count.
    unsafe { Arc::from_raw(context as *const T) }
}

/// Takes a temporary reference from the context of an active callback.
///
/// # Safety
/// The context was lent by `attach` for T and remains live.
pub(super) unsafe fn borrow<T>(context: usize) -> Arc<T> {
    // SAFETY: the context still owns a strong count.
    unsafe { Arc::increment_strong_count(context as *const T) };
    // SAFETY: this Arc owns the additional strong count.
    unsafe { Arc::from_raw(context as *const T) }
}

/// # Safety
/// `value` has the layout and size required by the option.
pub(super) unsafe fn option<T: Copy>(h: Raw, name: u32, value: T) -> Result<(), Error> {
    let size =
        u32::try_from(size_of::<T>()).map_err(|_| Error::new(Kind::Invalid, "option size"))?;
    // SAFETY: the caller supplies the option's type and value lives through the call.
    let ok = unsafe { wh::WinHttpSetOption(h, name, ptr::from_ref(&value).cast(), size) };
    check(ok, "WinHttpSetOption")
}

pub(super) fn set(h: Raw, name: u32, value: u32) -> Result<(), Error> {
    // SAFETY: all callers use DWORD options.
    unsafe { option(h, name, value) }
}

pub(super) fn query(h: Raw, name: u32) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4;
    // SAFETY: callers use DWORD options and both out pointers live through the call.
    let ok = unsafe { wh::WinHttpQueryOption(h, name, (&raw mut value).cast(), &raw mut size) };
    (ok != 0).then_some(value)
}

pub(super) fn check(ok: i32, api: &'static str) -> Result<(), Error> {
    if ok == 0 { Err(last(api)) } else { Ok(()) }
}

pub(super) fn pending(ok: i32, api: &'static str) -> Result<(), Error> {
    match check(ok, api) {
        Err(Error {
            code: Code::Os(997),
            ..
        }) => Ok(()),
        result => result,
    }
}

type ReadEx = unsafe extern "system" fn(Raw, Raw, u32, *mut u32, u64, u32, *const c_void) -> u32;
type QueryHeadersEx = unsafe extern "system" fn(
    Raw,
    u32,
    u64,
    u32,
    *mut u32,
    *const wh::WINHTTP_HEADER_NAME,
    *mut c_void,
    *mut u32,
    *mut *mut wh::WINHTTP_EXTENDED_HEADER,
    *mut u32,
) -> u32;

/// The entry points only newer winhttp.dll builds export, resolved once: importing them
/// would stop the binary from loading on older Windows.
struct Newer {
    read: Option<ReadEx>,
    headers: Option<QueryHeadersEx>,
}

fn newer() -> &'static Newer {
    static NEWER: OnceLock<Newer> = OnceLock::new();
    NEWER.get_or_init(|| {
        // SAFETY: the name is NUL-terminated. Our WinHTTP imports keep the module loaded.
        let module = unsafe { GetModuleHandleW(windows_sys::w!("winhttp.dll")) };
        let resolve = |name: &std::ffi::CStr| {
            if module.is_null() {
                return None;
            }
            // SAFETY: module is loaded and the name is NUL-terminated.
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        };
        Newer {
            // SAFETY: this WinHTTP export has the ReadEx signature.
            read: resolve(c"WinHttpReadDataEx").map(|address| unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, ReadEx>(address)
            }),
            // SAFETY: this WinHTTP export has the QueryHeadersEx signature.
            headers: resolve(c"WinHttpQueryHeadersEx").map(|address| unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryHeadersEx>(address)
            }),
        }
    })
}

/// The bytes of a NUL-terminated string.
///
/// # Safety
/// `string` points at a NUL-terminated string that lives as long as `'a`.
unsafe fn text<'a>(string: *const u8) -> &'a [u8] {
    // SAFETY: the caller vouches for the string.
    unsafe { std::ffi::CStr::from_ptr(string.cast()) }.to_bytes()
}

/// Hands every response header, as the bytes on the wire, to `field`, in one call that
/// fills a stack buffer for a typical head. `None`: this winhttp.dll cannot do that.
pub(super) fn headers_ex(
    h: Raw,
    mut field: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Option<Result<(), Error>> {
    const WORDS: usize = 4096 / size_of::<usize>();
    const INSUFFICIENT: u32 = 122;
    let query = newer().headers?;
    let mut stack = [std::mem::MaybeUninit::<usize>::uninit(); WORDS];
    let mut heap = Vec::new();
    let mut size = size_of_val(&stack) as u32;
    loop {
        let buffer = if heap.is_empty() {
            &mut stack[..]
        } else {
            &mut heap[..]
        };
        let mut fields = ptr::null_mut();
        let mut count = 0;
        // SAFETY: the buffer is pointer-aligned and holds `size` bytes, which WinHTTP fills
        // with the field array and its strings; the out pointers live through the call.
        let code = unsafe {
            query(
                h,
                wh::WINHTTP_QUERY_EX_ALL_HEADERS | wh::WINHTTP_QUERY_FLAG_WIRE_ENCODING,
                0,
                0, // the code page is unused with the wire-encoding flag
                ptr::null_mut(),
                ptr::null(),
                buffer.as_mut_ptr().cast(),
                &raw mut size,
                &raw mut fields,
                &raw mut count,
            )
        };
        match code {
            0 => {
                let fields = if count == 0 {
                    &[]
                } else {
                    // SAFETY: WinHTTP wrote `count` fields into the buffer, alive here.
                    unsafe { std::slice::from_raw_parts(fields, count as usize) }
                };
                return Some(fields.iter().try_for_each(|f| {
                    // SAFETY: narrow strings were requested, so the unions hold `PCSTR`s.
                    let name = unsafe { f.Anonymous1.pszName };
                    // SAFETY: as above.
                    let value = unsafe { f.Anonymous2.pszValue };
                    // SAFETY: both are NUL-terminated strings inside the buffer, alive here.
                    let name = unsafe { text(name) };
                    // SAFETY: as above.
                    let value = unsafe { text(value) };
                    field(name, value)
                }));
            }
            INSUFFICIENT if heap.len() * size_of::<usize>() < size as usize => {
                heap = vec![
                    std::mem::MaybeUninit::uninit();
                    (size as usize).div_ceil(size_of::<usize>())
                ];
            }
            // A build that exports the function but lacks the all-headers level; a failed
            // request surfaces from the classic query.
            _ => return None,
        }
    }
}

/// Whether a read completes with the bytes that have arrived ([`read`] through
/// `WinHttpReadDataEx`) rather than waiting to fill its buffer.
pub(super) fn reads_partial() -> bool {
    newer().read.is_some()
}

/// Starts a read. The newer entry point can complete with a partial buffer.
///
/// # Safety
/// The buffer must hold `size` writable bytes until completion or `HANDLE_CLOSING`.
pub(super) unsafe fn read(h: Raw, buffer: Raw, size: u32) -> Result<(), Error> {
    if let Some(read) = newer().read {
        // SAFETY: the caller holds the buffer through completion.
        let code = unsafe { read(h, buffer, size, ptr::null_mut(), 0, 0, ptr::null()) };
        return if matches!(code, 0 | 997) {
            Ok(())
        } else {
            Err(error(code, "WinHttpReadDataEx"))
        };
    }
    // SAFETY: the caller holds the buffer through completion.
    let ok = unsafe { wh::WinHttpReadData(h, buffer, size, ptr::null_mut()) };
    pending(ok, "WinHttpReadData")
}

pub(super) fn last(api: &'static str) -> Error {
    // SAFETY: reads the error of the immediately preceding call on this thread.
    error(unsafe { GetLastError() }, api)
}

pub(super) fn error(code: u32, api: &'static str) -> Error {
    let kind = match code {
        wh::ERROR_WINHTTP_NAME_NOT_RESOLVED => Kind::Dns,
        wh::ERROR_WINHTTP_CANNOT_CONNECT | wh::ERROR_WINHTTP_CONNECTION_ERROR => Kind::Connect,
        wh::ERROR_WINHTTP_SECURE_FAILURE
        | wh::ERROR_WINHTTP_SECURE_FAILURE_PROXY
        | wh::ERROR_WINHTTP_SECURE_CHANNEL_ERROR
        | wh::ERROR_WINHTTP_SECURE_INVALID_CA
        | wh::ERROR_WINHTTP_SECURE_INVALID_CERT
        | wh::ERROR_WINHTTP_SECURE_CERT_CN_INVALID
        | wh::ERROR_WINHTTP_SECURE_CERT_DATE_INVALID
        | wh::ERROR_WINHTTP_SECURE_CERT_REVOKED
        | wh::ERROR_WINHTTP_SECURE_CERT_REV_FAILED
        | wh::ERROR_WINHTTP_SECURE_CERT_WRONG_USAGE
        | wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED
        | wh::ERROR_WINHTTP_CLIENT_AUTH_CERT_NEEDED_PROXY => Kind::Tls,
        wh::ERROR_WINHTTP_INVALID_URL | wh::ERROR_WINHTTP_UNRECOGNIZED_SCHEME => Kind::Invalid,
        wh::ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        | wh::ERROR_WINHTTP_CHUNKED_ENCODING_HEADER_SIZE_OVERFLOW
        | wh::ERROR_WINHTTP_HEADER_COUNT_EXCEEDED
        | wh::ERROR_WINHTTP_RESPONSE_DRAIN_OVERFLOW
        | wh::ERROR_WINHTTP_HEADER_SIZE_OVERFLOW => Kind::Protocol,
        wh::ERROR_WINHTTP_OPERATION_CANCELLED => Kind::Cancelled,
        _ => Kind::Io,
    };
    let code = if code >= 12000 {
        Code::WinHttp(code)
    } else {
        Code::Os(i32::from_ne_bytes(code.to_ne_bytes()))
    };
    Error::new(kind, api).with_code(code)
}
