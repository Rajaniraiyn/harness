//! The CLI's executor: one root future, parked on the OS. Not used by any library.

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
};

/// Runs `future` to completion on the calling thread and returns its output.
///
/// This is task scheduling of exactly one root future; concurrency inside it is
/// `join` / `select`. Between polls the thread parks on the OS:
///
/// - Windows and Apple: [`thread::park`], so the woken thread gets the OS's
///   wait-satisfaction boost. Every rt primitive wakes it straight from its OS callback.
/// - Linux and Android: in `epoll_wait` on rt's epoll set, which `block_on` claims on
///   first use and drives itself (callbacks run on this thread, inside
///   [`Driver::dispatch`](crate::epoll::Driver::dispatch)). Create rt objects inside the
///   future (or after the set is claimed): before that their creation fails fast with
///   `Unsupported`. Concurrent calls share the driving: one thread leads (waits on the
///   set and dispatches every callback), the others park until a wake or until the leader
///   steps down and one of them takes over.
///
/// # Panics
///
/// Resumes a panic of `future`. On Linux and Android, panics when an embedder claimed the
/// epoll set with [`epoll::claim`](crate::epoll::claim): drive the future on the
/// embedder's loop instead.
pub fn block_on<F: Future>(future: F) -> F::Output {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        crate::sys::block_on(future)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        park_on(future)
    }
}

/// The `thread::park` executor (Windows, Apple).
#[cfg_attr(
    any(target_os = "linux", target_os = "android"),
    expect(dead_code, reason = "Linux and Android park in epoll_wait")
)]
fn park_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let signal = Arc::new(Signal {
        thread: thread::current(),
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        while !signal.notified.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

/// Wakes a parked [`block_on`] thread; a wake during a poll is kept, not lost.
pub(crate) struct Signal {
    pub(crate) thread: Thread,
    pub(crate) notified: AtomicBool,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.notified.store(true, Ordering::Release);
        self.thread.unpark();
    }
}
