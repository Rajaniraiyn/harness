//! One blocking job on the OS pool.

use std::{
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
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
/// Polling resumes the job's panic, and panics when the OS could not run the job at all
/// (a pool that refused the submission, a thread that could not start), or when polled
/// again after it completed.
pub struct Work<R> {
    slot: Arc<Slot<R>>,
}

struct Slot<R> {
    result: Mutex<Option<thread::Result<R>>>,
    waker: AtomicWaker,
}

/// Runs `job` once on the OS's pool at `qos`: Windows Thread Pool work, the GCD global
/// queue of that class, or (Linux / Android, where regular files have no async API
/// without `io_uring`) one short-lived thread per job.
pub fn work<R: Send + 'static>(qos: Qos, job: impl FnOnce() -> R + Send + 'static) -> Work<R> {
    let slot = Arc::new(Slot {
        result: Mutex::new(None),
        waker: AtomicWaker::new(),
    });
    let done = Arc::clone(&slot);
    let submitted = sys::submit(
        qos,
        Box::new(move || {
            let result = catch_unwind(AssertUnwindSafe(job));
            done.put(result);
        }),
    );
    if let Err(error) = submitted {
        slot.put(Err(Box::new(format!(
            "rt::work: the OS could not run the job: {error}"
        ))));
    }
    Work { slot }
}

impl<R> Slot<R> {
    fn put(&self, result: thread::Result<R>) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.waker.wake();
    }

    fn take(&self) -> Option<thread::Result<R>> {
        self.result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl<R> Future for Work<R> {
    type Output = R;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<R> {
        let ready = self.slot.take().or_else(|| {
            self.slot.waker.register(cx.waker());
            self.slot.take()
        });
        match ready {
            Some(Ok(value)) => Poll::Ready(value),
            Some(Err(panic)) => resume_unwind(panic),
            None if Arc::strong_count(&self.slot) == 1 => {
                panic!("rt::Work polled after completion")
            }
            None => Poll::Pending,
        }
    }
}

impl<R> std::fmt::Debug for Work<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Work").finish_non_exhaustive()
    }
}
