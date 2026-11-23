//! rt: the OS's own async machinery as std-shaped primitives. No scheduler, no tasks, no
//! threads of its own.
//!
//! | Primitive | Windows | Apple | Linux / Android |
//! |---|---|---|---|
//! | [`Wait`] / [`Ready`] | Thread Pool wait | GCD source | `EPOLLONESHOT` in the [`epoll`] set |
//! | [`Timer`] / [`Sleep`] | Thread Pool timer | GCD timer source | timerfd in the [`epoll`] set |
//! | [`work`] | `TrySubmitThreadpoolCallback` | `dispatch_async_f` | one thread per job |
//! | `iocp::Io` | Thread Pool I/O | — | — |
//! | [`block_on`] | `thread::park` | `thread::park` | `epoll_wait` on the set |
//!
//! Every primitive wakes a std [`Waker`](std::task::Waker) straight from the OS callback:
//! one hop, no reactor. Libraries use these for their OS glue and run on any executor;
//! [`block_on`] is the CLI's (and tests') executor and is never called by a library.
//!
//! On Linux and Android the OS has no callback API, so one party drives the process's
//! epoll set: [`block_on`] does, or an embedder that [`epoll::claim`]s it. Without a driver,
//! creating a [`Wait`], [`Ready`] or [`Timer`] fails with
//! [`ErrorKind::Unsupported`](std::io::ErrorKind::Unsupported) instead of hanging.
#![cfg_attr(
    target_vendor = "apple",
    expect(
        unused_variables,
        reason = "Phase 0: the Apple §C stubs (U3) fill their bodies"
    )
)]

mod block_on;
mod sys;
mod time;
mod wait;
mod work;

pub mod qos;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod epoll;
#[cfg(windows)]
pub mod iocp;

pub use {
    block_on::block_on,
    qos::Qos,
    time::{Sleep, Timer, sleep, sleep_until},
    wait::{Interest, Ready, Wait, WaitObject},
    work::{Work, work},
};
