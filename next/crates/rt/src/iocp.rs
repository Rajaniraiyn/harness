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

use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::Qos;

/// Owns `handle` bound to the Thread Pool's completion port; `T` is one operation's state.
///
/// `Drop` runs `CancelIoEx`, then `WaitForThreadpoolIoCallbacks(FALSE)`, so every started
/// operation completes (`ERROR_OPERATION_ABORTED` after the cancel) and returns its state
/// before `CloseThreadpoolIo` and the handle close: no kernel write into freed memory.
/// Inside an rt callback the fence is deferred to a Thread Pool work item.
pub struct Io<H, T> {
    handle: H,
    _state: std::marker::PhantomData<fn(T)>,
}

/// A finished operation: its state and the byte count or the OS error.
#[derive(Debug)]
#[non_exhaustive]
pub struct Completion<T> {
    /// The state passed to [`Io::submit`], returned unchanged (the kernel filled what the
    /// call wrote; the owner sets lengths from `result`).
    pub state: T,
    /// Bytes transferred, or the OS error (`ERROR_OPERATION_ABORTED` after a cancel).
    pub result: std::io::Result<usize>,
}

impl<H: AsRawHandle + Send + Sync + 'static, T: Send + 'static> Io<H, T> {
    /// Binds `handle` (opened with `FILE_FLAG_OVERLAPPED`) to the pool; `on_complete` runs
    /// on a pool thread at the priority of `qos` for every completion.
    ///
    /// # Errors
    ///
    /// The OS error from `CreateThreadpoolIo`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Phase 0 stub; its unit consumes the arguments"
    )]
    pub fn new(
        handle: H,
        qos: Qos,
        on_complete: impl Fn(Completion<T>) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        todo!("U1: CreateThreadpoolIo")
    }

    /// The owned handle.
    pub fn get(&self) -> &H {
        &self.handle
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
    /// completion); neither is touched again until `on_complete` returns them.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Phase 0 stub; its unit consumes the arguments"
    )]
    pub unsafe fn submit(
        &self,
        state: T,
        start: impl FnOnce(*mut OVERLAPPED, &mut T) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        todo!("U1: StartThreadpoolIo + start")
    }
}

impl<H: std::fmt::Debug, T> std::fmt::Debug for Io<H, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Io")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}
