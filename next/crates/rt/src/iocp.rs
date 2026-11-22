//! Windows overlapped I/O on the Thread Pool's own completion port (`CreateThreadpoolIo`).
//!
//! The OS owns each [`Op`] (its `OVERLAPPED` and buffer) from [`Io::submit`] until the
//! completion callback hands it back in a [`Completion`]. No drainer threads, no slab:
//! the pool dispatches completions, and `Drop` fences callbacks.

use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::Qos;

/// Owns `handle` registered with the Thread Pool's completion port.
///
/// `Drop` runs `CancelIoEx`, then `WaitForThreadpoolIoCallbacks(cancel)` (off-callback),
/// then closes the handle: no completion can run after `Drop` returns.
pub struct Io<H> {
    handle: H,
}

/// One overlapped operation: an id for the caller and the buffer the OS reads or writes.
#[derive(Debug)]
#[non_exhaustive]
pub struct Op {
    /// The caller's tag, returned unchanged in the [`Completion`].
    pub id: u64,
    /// The buffer the OS owns until the completion.
    pub buf: bytes::BytesMut,
}

impl Op {
    /// An operation tagged `id` over `buf`.
    pub fn new(id: u64, buf: bytes::BytesMut) -> Self {
        Op { id, buf }
    }
}

/// A finished [`Op`], handed back to the owner with the byte count or the OS error.
#[derive(Debug)]
#[non_exhaustive]
pub struct Completion {
    /// The operation, buffer included.
    pub op: Op,
    /// Bytes transferred, or the OS error (`ERROR_OPERATION_ABORTED` after a cancel).
    pub result: std::io::Result<usize>,
}

impl<H: AsRawHandle + Send + Sync + 'static> Io<H> {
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
        on_complete: impl Fn(Completion) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        todo!("U1: CreateThreadpoolIo")
    }

    /// The owned handle.
    pub fn get(&self) -> &H {
        &self.handle
    }

    /// Starts one overlapped operation: `StartThreadpoolIo`, then `start`, then (when
    /// `start` fails synchronously) `CancelThreadpoolIo` and the error.
    ///
    /// # Errors
    ///
    /// The error `start` returned; `op` is dropped.
    ///
    /// # Safety
    ///
    /// `start` issues exactly one overlapped call on `self.get()` with the given
    /// `OVERLAPPED` and `op.buf`; neither is touched again until `on_complete` returns
    /// them.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "Phase 0 stub; its unit consumes the arguments"
    )]
    pub unsafe fn submit(
        &self,
        op: Op,
        start: impl FnOnce(*mut OVERLAPPED, &mut bytes::BytesMut) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        todo!("U1: StartThreadpoolIo + start")
    }
}

impl<H: std::fmt::Debug> std::fmt::Debug for Io<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Io")
            .field("handle", &self.handle)
            .finish_non_exhaustive()
    }
}
