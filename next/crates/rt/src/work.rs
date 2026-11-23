//! One blocking job on the OS pool.

use std::{
    future::Future,
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    thread,
};

use atomic_waker::AtomicWaker;

use crate::{Qos, sys};

/// The result of a [`work`] job, as a future.
///
/// Dropping it before completion does not cancel the job: the job runs to completion
/// and its result is dropped on the pool.
///
/// # Panics
///
/// Polling resumes the job's panic (also the pool dropping the job unrun, which surfaces
/// as a panic instead of a hang), and panics when polled again after it completed.
pub struct Work<R> {
    slot: Arc<Slot<R>>,
}

struct Slot<R> {
    state: Mutex<State<R>>,
    waker: AtomicWaker,
}

enum State<R> {
    Running,
    Done(thread::Result<R>),
    Taken,
}

/// Owned by the job: completes the slot, also when the pool drops the job unrun.
struct Completer<R>(Arc<Slot<R>>);

impl<R> Completer<R> {
    fn finish(self, result: thread::Result<R>) {
        self.0.finish(result);
    }
}

impl<R> Drop for Completer<R> {
    fn drop(&mut self) {
        // A no-op after `finish`: only a job dropped unrun is still `Running` here.
        self.0
            .finish(Err(Box::new("rt::work: the OS dropped the job unrun")));
    }
}

/// Runs `job` once on the OS's pool at `qos`: Windows Thread Pool work, the GCD global
/// queue of that class, or (Linux / Android, where regular files have no async API
/// without `io_uring`) one short-lived thread per job.
///
/// # Errors
///
/// The OS error when the pool refuses the job (Windows `TrySubmitThreadpoolCallback`,
/// Linux thread creation).
pub fn work<R: Send + 'static>(
    qos: Qos,
    job: impl FnOnce() -> R + Send + 'static,
) -> io::Result<Work<R>> {
    let slot = Arc::new(Slot {
        state: Mutex::new(State::Running),
        waker: AtomicWaker::new(),
    });
    let completer = Completer(Arc::clone(&slot));
    sys::submit(
        qos,
        Box::new(move || {
            let result = catch_unwind(AssertUnwindSafe(job));
            completer.finish(result);
        }),
    )?;
    Ok(Work { slot })
}

impl<R> Slot<R> {
    fn lock(&self) -> MutexGuard<'_, State<R>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, result: thread::Result<R>) {
        let mut state = self.lock();
        if matches!(*state, State::Running) {
            *state = State::Done(result);
            drop(state);
            self.waker.wake();
        }
    }

    fn take(&self) -> Option<thread::Result<R>> {
        let mut state = self.lock();
        match std::mem::replace(&mut *state, State::Taken) {
            State::Done(result) => Some(result),
            State::Running => {
                *state = State::Running;
                None
            }
            State::Taken => panic!("rt::Work polled after completion"),
        }
    }
}

impl<R> Future for Work<R> {
    type Output = R;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<R> {
        let done = self.slot.take().or_else(|| {
            self.slot.waker.register(cx.waker());
            self.slot.take()
        });
        match done {
            Some(Ok(value)) => Poll::Ready(value),
            Some(Err(panic)) => resume_unwind(panic),
            None => Poll::Pending,
        }
    }
}

impl<R> std::fmt::Debug for Work<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Work").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use super::*;

    /// A `Work` and the `Completer` its job would own.
    fn pair() -> (Work<i32>, Completer<i32>) {
        let slot = Arc::new(Slot {
            state: Mutex::new(State::Running),
            waker: AtomicWaker::new(),
        });
        (
            Work {
                slot: Arc::clone(&slot),
            },
            Completer(slot),
        )
    }

    fn poll(work: &mut Work<i32>) -> Poll<i32> {
        Pin::new(work).poll(&mut Context::from_waker(Waker::noop()))
    }

    /// A job the pool dropped unrun completes the slot with a panic, so the poll resumes it
    /// instead of waiting forever.
    #[test]
    fn a_job_dropped_unrun_resumes_as_a_panic_on_poll() {
        let (mut work, completer) = pair();
        assert!(
            poll(&mut work).is_pending(),
            "running until the job finishes"
        );
        drop(completer);
        let polled = catch_unwind(AssertUnwindSafe(|| poll(&mut work)));
        assert!(polled.is_err(), "the dropped job panics on poll");
    }

    /// Dropping the `Completer` after `finish` keeps the job's own result.
    #[test]
    fn a_finished_job_keeps_its_result() {
        let (mut work, completer) = pair();
        completer.finish(Ok(7));
        assert_eq!(poll(&mut work), Poll::Ready(7), "the job's value");
    }

    /// A finished job's panic resumes on poll.
    #[test]
    fn a_panicked_job_resumes_on_poll() {
        let (mut work, completer) = pair();
        completer.finish(Err(Box::new("boom")));
        let polled = catch_unwind(AssertUnwindSafe(|| poll(&mut work)));
        assert!(polled.is_err(), "the job's panic resumes");
    }
}
