//! Windows overlapped I/O on the Thread Pool's own completion port (`CreateThreadpoolIo`).
//!
//! Each operation's state `T` (its buffers, a `WSAMSG`, a sockaddr, a control buffer, an
//! id: whatever the call needs alive) is owned by the OS from [`Io::submit`] until the
//! completion callback hands it back in a [`Completion`]. One allocation per operation,
//! no drainer threads, no slab: the pool dispatches completions.
//!
//! The OS owns the state until the issuing call has *returned* as well: a call that
//! completes at once queues its completion before it returns, and user-mode Winsock still
//! writes its out-parameters (`lpFlags`, a `WSAMSG`'s fields) on the way out, possibly after
//! a pool thread dequeued the packet. So the pool callback and the end of the starting call
//! rendezvous on the operation, and whichever comes second hands the state back: the pool
//! callback in the usual case, the starting thread itself (before [`Io::submit`] returns)
//! when the completion beat it.
//!
//! Every `start` that returns `Ok` (`ERROR_IO_PENDING` or immediate success: rt never sets
//! `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`) produces exactly one completion. Sockets work
//! through a newtype whose `AsRawHandle` returns the `SOCKET` (a kernel handle for IOCP).

use std::{
    ffi::c_void,
    io,
    mem::ManuallyDrop,
    os::windows::io::AsRawHandle,
    ptr,
    sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering},
};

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
    /// How many of the two parties have arrived: the end of the issuing call and the pool's
    /// completion. The second one hands the state back and frees the allocation.
    arrivals: AtomicU8,
    /// What the pool saw, stored before its arrival so the issuing call can deliver it.
    io_result: AtomicU32,
    transferred: AtomicUsize,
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
    let op = overlapped.cast::<Op<T>>();
    // SAFETY: `submit` leaked this allocation; it stays live until the second arrival.
    let shared = unsafe { &*op };
    shared.io_result.store(io_result, Ordering::Relaxed);
    shared.transferred.store(transferred, Ordering::Relaxed);
    // The issuing call has not returned: it delivers this completion when it does.
    if shared.arrivals.fetch_add(1, Ordering::AcqRel) == 0 {
        return;
    }
    // SAFETY: both parties arrived, so this is the last owner; the callback box is freed
    // only after the pool object's callbacks are fenced.
    unsafe { deliver::<T>(op, context) };
}

/// Hands a finished operation's state to the callback and frees the allocation.
///
/// # Safety
///
/// `op` is a leaked `Op<T>` both of whose parties arrived; `context` is the live callback
/// box of the `Io` that submitted it.
unsafe fn deliver<T>(op: *mut Op<T>, context: *mut c_void) {
    // SAFETY: the caller is the allocation's last owner.
    let op = unsafe { Box::from_raw(op) };
    // SAFETY: the callback box outlives every started operation of its `Io`.
    let callback = unsafe { &*context.cast::<Callback<T>>() };
    let result = match op.io_result.load(Ordering::Relaxed) {
        0 => Ok(op.transferred.load(Ordering::Relaxed)),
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
    /// `on_complete` never runs before `start` has returned. It runs on a pool thread, except
    /// when the completion arrived while `start` was still running: then it runs on the
    /// calling thread, inside this call, after `start` returned.
    ///
    /// # Errors
    ///
    /// The error `start` returned.
    ///
    /// # Safety
    ///
    /// `start` issues exactly one overlapped call on `self.get()` with the given
    /// `OVERLAPPED`, pointing the kernel only into `state` (or memory that outlives the
    /// completion); neither is touched again until `on_complete` returns them (the call
    /// itself may still write them until `start` returns). `start` returns `Ok` exactly when
    /// the call is pending or succeeded, and never panics.
    pub unsafe fn submit(
        &self,
        state: T,
        start: impl FnOnce(*mut OVERLAPPED, &mut T) -> io::Result<()>,
    ) -> io::Result<()> {
        let op = Box::into_raw(Box::new(Op {
            overlapped: OVERLAPPED::default(),
            arrivals: AtomicU8::new(0),
            io_result: AtomicU32::new(0),
            transferred: AtomicUsize::new(0),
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
            return started;
        }
        // SAFETY: the allocation is live: the pool frees it only after this arrival.
        let completed = unsafe { (*op).arrivals.fetch_add(1, Ordering::AcqRel) } == 1;
        if completed {
            let context = ptr::from_ref::<Callback<T>>(&self.inner.callback).cast_mut();
            // SAFETY: the pool arrived first and left the completion to us, the last owner;
            // this `Io` (borrowed) owns the callback box.
            unsafe { deliver::<T>(op, context.cast()) };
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
        retire(move || drop(inner));
    }
}

impl<H: std::fmt::Debug + AsRawHandle + Send + 'static, T: 'static> std::fmt::Debug for Io<H, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Io")
            .field("handle", &self.inner.handle)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::OpenOptions,
        os::windows::fs::OpenOptionsExt,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use windows_sys::Win32::{
        Foundation::ERROR_IO_PENDING, Storage::FileSystem::FILE_FLAG_OVERLAPPED,
        Storage::FileSystem::ReadFile,
    };

    use super::*;

    /// A completion the pool dequeued while the issuing call is still running is held back
    /// until that call returned, then delivered by the calling thread: the OS may write the
    /// operation's memory until the call returns, so the state must not be handed back (and
    /// freed) before.
    #[test]
    fn a_completion_that_beats_the_issuing_call_is_delivered_after_it() {
        let path = std::env::temp_dir().join(format!("rt-iocp-race-{}", std::process::id()));
        std::fs::write(&path, b"hello").expect("write the file");
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(&path)
            .expect("open overlapped");
        std::fs::remove_file(&path).expect("unlink");

        let returned = Arc::new(AtomicBool::new(false));
        let (done, delivered) = mpsc::channel();
        let after = Arc::clone(&returned);
        let io = Io::new(file, Qos::Default, move |c: Completion<[u8; 8]>| {
            let ran_after_start = after.load(Ordering::Acquire);
            let _ = done.send((ran_after_start, thread::current().id(), c.result, c.state));
        })
        .expect("bind");

        let handle = io.get().as_raw_handle();
        let waited = returned;
        let start = move |overlapped: *mut OVERLAPPED, buf: &mut [u8; 8]| {
            // SAFETY: one `ReadFile` on the Io's handle with its OVERLAPPED, into `buf`.
            let ok = unsafe {
                ReadFile(
                    handle,
                    buf.as_mut_ptr().cast(),
                    8,
                    ptr::null_mut(),
                    overlapped,
                )
            };
            let error = io::Error::last_os_error();
            assert!(ok != 0 || error.raw_os_error() == Some(ERROR_IO_PENDING.cast_signed()));
            // Stay inside the call until the pool has dequeued the completion.
            let deadline = Instant::now() + Duration::from_secs(10);
            // SAFETY: `overlapped` is the head of the live `Op`; only the pool and `submit`
            // touch its arrival count.
            while unsafe {
                (*overlapped.cast::<Op<[u8; 8]>>())
                    .arrivals
                    .load(Ordering::Acquire)
            } == 0
            {
                assert!(Instant::now() < deadline, "the pool never saw a completion");
                thread::yield_now();
            }
            waited.store(true, Ordering::Release);
            Ok(())
        };
        // SAFETY: `start` issues exactly one overlapped call, into `buf` only.
        unsafe { io.submit([0; 8], start) }.expect("start the read");

        let (after_start, on, result, state) = delivered
            .try_recv()
            .expect("delivered before submit returned");
        assert!(after_start, "the callback ran only after start returned");
        assert_eq!(
            on,
            thread::current().id(),
            "delivered on the calling thread"
        );
        assert_eq!(result.expect("five bytes"), 5);
        assert_eq!(&state[..5], b"hello", "the state comes back filled");
        assert!(delivered.try_recv().is_err(), "exactly one completion");
    }
}
