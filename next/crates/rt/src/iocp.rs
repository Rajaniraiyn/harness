//! Windows overlapped I/O on the Thread Pool's own completion port (`CreateThreadpoolIo`).
//!
//! Each operation's state `T` (its buffers, a `WSAMSG`, a sockaddr, a control buffer, an
//! id: whatever the call needs alive) is owned by the OS from [`Io::submit`] until the
//! completion callback hands it back in a [`Completion`]. One allocation per operation,
//! no drainer threads, no slab: the pool dispatches completions.
//!
//! Every `start` that returns `Ok` (`ERROR_IO_PENDING` or immediate success: rt never sets
//! `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`) produces exactly one completion. Sockets work
//! through a newtype whose `AsRawHandle` returns the `SOCKET` (a kernel handle for IOCP).

use std::{ffi::c_void, io, mem::ManuallyDrop, os::windows::io::AsRawHandle, ptr};

use windows_sys::Win32::System::{
    IO::{CancelIoEx, OVERLAPPED},
    Threading::{
        CancelThreadpoolIo, CloseThreadpoolIo, CreateThreadpoolIo, PTP_CALLBACK_INSTANCE, PTP_IO,
        StartThreadpoolIo, WaitForThreadpoolIoCallbacks,
    },
};

use crate::{
    Qos,
    sys::windows::{enter, environment, retire},
};

/// What the pool runs for every completion.
type Callback<T> = Box<dyn Fn(Completion<T>) + Send + Sync>;

/// One operation as the kernel sees it: the `OVERLAPPED` is first, so a pointer to it is
/// a pointer to the whole allocation.
#[repr(C)]
struct Op<T> {
    overlapped: OVERLAPPED,
    state: T,
}

/// Owns `handle` bound to the Thread Pool's completion port; `T` is one operation's state.
///
/// `Drop` runs `CancelIoEx`, then `WaitForThreadpoolIoCallbacks(FALSE)`, so every started
/// operation completes (`ERROR_OPERATION_ABORTED` after the cancel) and returns its state
/// before `CloseThreadpoolIo` and the handle close: no kernel write into freed memory.
/// Inside an rt callback the fence is deferred to a Thread Pool work item.
pub struct Io<H: AsRawHandle + Send + 'static, T: 'static> {
    inner: ManuallyDrop<Inner<H, T>>,
}

/// The Thread Pool object, its callback and the handle; dropping it is the fence and the
/// close, in field order: the object, then the callback, then the handle.
struct Inner<H: AsRawHandle, T: 'static> {
    io: PTP_IO,
    callback: Box<Callback<T>>,
    handle: H,
}

impl<H: AsRawHandle, T: 'static> Drop for Inner<H, T> {
    fn drop(&mut self) {
        // SAFETY: `io` is open; off its callbacks, waiting for every started operation is
        // legal, and `Io::drop` cancelled them.
        unsafe { WaitForThreadpoolIoCallbacks(self.io, 0) };
        // SAFETY: no operation is outstanding and no callback can run; closed once.
        unsafe { CloseThreadpoolIo(self.io) };
    }
}

/// A finished operation: its state and the byte count or the OS error.
#[derive(Debug)]
#[non_exhaustive]
pub struct Completion<T> {
    /// The state passed to [`Io::submit`], returned unchanged (the kernel filled what the
    /// call wrote; the owner sets lengths from `result`).
    pub state: T,
    /// Bytes transferred, or the OS error (`ERROR_OPERATION_ABORTED` after a cancel).
    pub result: io::Result<usize>,
}

unsafe extern "system" fn on_io<T>(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    overlapped: *mut c_void,
    io_result: u32,
    transferred: usize,
    _io: PTP_IO,
) {
    // SAFETY: `submit` leaked exactly this box for exactly this one completion.
    let op = unsafe { Box::from_raw(overlapped.cast::<Op<T>>()) };
    // SAFETY: the callback box is freed only after the pool object's callbacks are fenced.
    let callback = unsafe { &*context.cast::<Callback<T>>() };
    let result = match io_result {
        0 => Ok(transferred),
        error => Err(io::Error::from_raw_os_error(error.cast_signed())),
    };
    let Op { state, .. } = *op;
    enter(context, || callback(Completion { state, result }));
}

impl<H: AsRawHandle + Send + Sync + 'static, T: Send + 'static> Io<H, T> {
    /// Binds `handle` (opened with `FILE_FLAG_OVERLAPPED`) to the pool; `on_complete` runs
    /// on a pool thread at the priority of `qos` for every completion.
    ///
    /// # Errors
    ///
    /// The OS error from `CreateThreadpoolIo`.
    pub fn new(
        handle: H,
        qos: Qos,
        on_complete: impl Fn(Completion<T>) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let callback: Box<Callback<T>> = Box::new(Box::new(on_complete));
        let context = ptr::from_ref::<Callback<T>>(&callback).cast_mut().cast();
        let env = environment(qos);
        // SAFETY: the callback has the documented signature, `context` stays valid until
        // the object is closed, and `env` is a valid environment read during the call only.
        let io = unsafe {
            CreateThreadpoolIo(
                handle.as_raw_handle(),
                Some(on_io::<T>),
                context,
                &raw const env,
            )
        };
        if io == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Io {
            inner: ManuallyDrop::new(Inner {
                io,
                callback,
                handle,
            }),
        })
    }

    /// The owned handle.
    pub fn get(&self) -> &H {
        &self.inner.handle
    }

    /// Starts one overlapped operation: boxes `state` with its `OVERLAPPED`, calls
    /// `StartThreadpoolIo`, then `start`; when `start` fails synchronously,
    /// `CancelThreadpoolIo` and the error (the state is dropped).
    ///
    /// # Errors
    ///
    /// The error `start` returned.
    ///
    /// # Safety
    ///
    /// `start` issues exactly one overlapped call on `self.get()` with the given
    /// `OVERLAPPED`, pointing the kernel only into `state` (or memory that outlives the
    /// completion); neither is touched again until `on_complete` returns them. `start`
    /// returns `Ok` exactly when the call is pending or succeeded, and never panics.
    pub unsafe fn submit(
        &self,
        state: T,
        start: impl FnOnce(*mut OVERLAPPED, &mut T) -> io::Result<()>,
    ) -> io::Result<()> {
        let op = Box::into_raw(Box::new(Op {
            overlapped: OVERLAPPED::default(),
            state,
        }));
        // SAFETY: `io` is open; the completion this counts is the one `start` produces.
        unsafe { StartThreadpoolIo(self.inner.io) };
        // SAFETY: `op` is live and ours until the kernel completes the call and the pool
        // callback frees it; `state` is a distinct field from the `OVERLAPPED`.
        let state = unsafe { &mut (*op).state };
        let started = start(op.cast(), state);
        if started.is_err() {
            // SAFETY: the call failed synchronously: no completion will come for it.
            unsafe { CancelThreadpoolIo(self.inner.io) };
            // SAFETY: nothing else owns the box any more.
            drop(unsafe { Box::from_raw(op) });
        }
        started
    }
}

impl<H: AsRawHandle + Send + 'static, T: 'static> Drop for Io<H, T> {
    fn drop(&mut self) {
        // SAFETY: `inner` is taken exactly once, here, and never used again.
        let inner = unsafe { ManuallyDrop::take(&mut self.inner) };
        // Cancel now, even when the fence is deferred, so started operations begin to
        // abort. Nothing pending is not an error.
        // SAFETY: `handle` is open; a null `OVERLAPPED` cancels every operation on it.
        unsafe { CancelIoEx(inner.handle.as_raw_handle(), ptr::null()) };
        let context = ptr::from_ref::<Callback<T>>(&inner.callback).cast::<c_void>();
        retire(context, move || drop(inner));
    }
}

impl<H: std::fmt::Debug + AsRawHandle + Send + 'static, T: 'static> std::fmt::Debug for Io<H, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Io")
            .field("handle", &self.inner.handle)
            .finish_non_exhaustive()
    }
}
