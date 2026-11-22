//! Waiting for one OS object: [`Wait`] (callback) and [`Ready`] (future-shaped).

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use atomic_waker::AtomicWaker;

use crate::{Qos, sys};

/// What a [`Wait`] waits for on a Unix fd. Windows objects have one signaled state, so
/// Windows ignores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "readiness has exactly these directions"
)]
pub enum Interest {
    /// The object is readable (or, on Windows, signaled).
    Read,
    /// The object is writable.
    Write,
    /// Either (one registration per fd: epoll cannot hold an fd twice).
    ReadWrite,
}

/// An OS object a [`Wait`] can own: a waitable `HANDLE` on Windows, a pollable fd on Unix.
///
/// Sealed, so the object's identity is stable for the registration's life (an arbitrary
/// `AsFd` could return a different fd on each call). rt implements it for
/// - Windows: [`OwnedHandle`](std::os::windows::io::OwnedHandle),
///   [`BorrowedHandle<'static>`](std::os::windows::io::BorrowedHandle),
///   [`Stdin`](std::io::Stdin) (the console input handle) and
///   [`Child`](std::process::Child) (signaled on exit);
/// - Unix: [`OwnedFd`](std::os::fd::OwnedFd), [`BorrowedFd<'static>`](std::os::fd::BorrowedFd),
///   [`Stdin`](std::io::Stdin), [`PipeReader`](std::io::PipeReader),
///   [`PipeWriter`](std::io::PipeWriter), the child pipes, TCP / UDP / Unix sockets.
pub trait WaitObject: sealed::Sealed + Send + Sync + 'static {}

pub(crate) mod sealed {
    /// The raw OS identity of a [`WaitObject`](super::WaitObject).
    pub trait Sealed {
        /// The raw handle or fd, valid while `self` lives.
        fn raw(&self) -> crate::sys::Raw;
    }
}

macro_rules! wait_objects {
    ($trait_:ident :: $method:ident; $($ty:ty),* $(,)?) => {$(
        impl sealed::Sealed for $ty {
            fn raw(&self) -> sys::Raw {
                $trait_::$method(self)
            }
        }
        impl WaitObject for $ty {}
    )*};
}

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
wait_objects!(AsRawHandle::as_raw_handle;
    std::os::windows::io::OwnedHandle,
    std::os::windows::io::BorrowedHandle<'static>,
    std::io::Stdin,
    std::process::Child,
);

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
wait_objects!(AsRawFd::as_raw_fd;
    std::os::fd::OwnedFd,
    std::os::fd::BorrowedFd<'static>,
    std::io::Stdin,
    std::io::PipeReader,
    std::io::PipeWriter,
    std::process::ChildStdin,
    std::process::ChildStdout,
    std::process::ChildStderr,
    std::net::TcpStream,
    std::net::UdpSocket,
    std::os::unix::net::UnixStream,
);

/// Owns `obj` and calls `on_signal` (at most once per [`arm`](Wait::arm)) when the OS
/// reports it signaled or ready.
///
/// `Drop` unregisters before dropping `obj` and fences in-flight callbacks, so no callback
/// sees a closed object or freed state. Dropping is legal anywhere, inside an rt callback
/// too (its own or another's): there the fence is deferred until the callback returns
/// (the end of the epoll batch, or a Thread Pool work item).
///
/// There is no `get_mut`: replacing the object would close what the OS still waits on.
/// Read and write through `&O` (std implements `Read` / `Write` for `&File`, `&TcpStream`,
/// `&PipeReader`, ...), or take it back with [`into_inner`](Wait::into_inner).
pub struct Wait<O> {
    // Field order is drop order: the registration goes first.
    reg: sys::WaitReg,
    obj: O,
}

impl<O: WaitObject> Wait<O> {
    /// Registers `obj` with the OS (a Thread Pool wait, a GCD source, the epoll set) at the
    /// priority of `qos`. Nothing fires until [`arm`](Wait::arm).
    ///
    /// # Errors
    ///
    /// The OS error from registration. On Linux and Android,
    /// [`Unsupported`](io::ErrorKind::Unsupported) when nobody drives the epoll set
    /// ([`epoll`](crate::epoll)), or for an fd epoll cannot poll (a regular file: use
    /// [`work`](crate::work)).
    pub fn new(
        obj: O,
        interest: Interest,
        qos: Qos,
        on_signal: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let raw = sealed::Sealed::raw(&obj);
        let reg = sys::WaitReg::new(raw, interest, qos, Box::new(on_signal))?;
        Ok(Wait { reg, obj })
    }

    /// Arms the one-shot wait: `on_signal` runs once, on an OS thread, when the object is
    /// (or already was) signaled. Arming an armed wait is a no-op. Never calls back inline.
    ///
    /// # Errors
    ///
    /// The OS error from re-arming (Linux / Android `EPOLL_CTL_MOD`); Windows cannot fail.
    pub fn arm(&self) -> io::Result<()> {
        self.reg.arm()
    }

    /// The owned object.
    pub fn get(&self) -> &O {
        &self.obj
    }

    /// Unregisters (fencing callbacks) and returns the object.
    pub fn into_inner(self) -> O {
        // The registration drops here (unregistering, fencing callbacks); `obj` moves out.
        let Wait { reg: _, obj } = self;
        obj
    }
}

impl<O: std::fmt::Debug> std::fmt::Debug for Wait<O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wait")
            .field("obj", &self.obj)
            .finish_non_exhaustive()
    }
}

/// The future-shaped form most callers want: a [`Wait`] whose signal wakes a [`Waker`].
///
/// One consumer: [`poll_ready`](Ready::poll_ready) takes `&mut self`, so two tasks cannot
/// overwrite each other's waker.
///
/// [`Waker`]: std::task::Waker
pub struct Ready<O> {
    wait: Wait<O>,
    shared: Arc<Shared>,
    armed: bool,
}

#[derive(Default)]
struct Shared {
    waker: AtomicWaker,
    fired: AtomicBool,
}

impl<O: WaitObject> Ready<O> {
    /// Registers `obj` (see [`Wait::new`]).
    ///
    /// # Errors
    ///
    /// As [`Wait::new`].
    pub fn new(obj: O, interest: Interest, qos: Qos) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let signal = Arc::clone(&shared);
        let wait = Wait::new(obj, interest, qos, move || {
            signal.fired.store(true, Ordering::Release);
            signal.waker.wake();
        })?;
        Ok(Ready {
            wait,
            shared,
            armed: false,
        })
    }

    /// `Ready(Ok)` once per arm; a `Pending` poll arms the wait. The waker is registered
    /// *before* arming and the signal rechecked after, so no wake is lost.
    ///
    /// After `Ready`, drain the object until it would block, then poll again.
    ///
    /// # Errors
    ///
    /// `Ready(Err)` when arming fails ([`Wait::arm`]).
    pub fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.take_signal() {
            return Poll::Ready(Ok(()));
        }
        self.shared.waker.register(cx.waker());
        if !self.armed {
            if let Err(error) = self.wait.arm() {
                return Poll::Ready(Err(error));
            }
            self.armed = true;
        }
        if self.take_signal() {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }

    fn take_signal(&mut self) -> bool {
        let fired = self.shared.fired.swap(false, Ordering::AcqRel);
        if fired {
            self.armed = false;
        }
        fired
    }

    /// The owned object.
    pub fn get(&self) -> &O {
        self.wait.get()
    }

    /// Unregisters (fencing callbacks) and returns the object.
    pub fn into_inner(self) -> O {
        self.wait.into_inner()
    }
}

impl<O: std::fmt::Debug> std::fmt::Debug for Ready<O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ready")
            .field("obj", &self.wait.obj)
            .finish_non_exhaustive()
    }
}
