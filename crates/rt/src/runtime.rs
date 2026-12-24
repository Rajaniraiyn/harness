//! The process's runtime: one [`OsScheduler`], what a task of it carries
//! ([`Global`]), and the wake batches of OS callbacks.

use std::cell::Cell;
use std::future::Future;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use crate::platform::{OsScheduler, Scheduler};
#[cfg(windows)]
use crate::task::WorkerPool;
use crate::task::{self, Blocking, JoinHandle, Runnable, Schedule};

/// Polls in a row a self-waking task gets before yielding its worker.
const POLL_BUDGET: u32 = 64;

/// The process's scheduler: built on first use, its workers start with work,
/// and it is never closed (the process ends instead).
pub(crate) fn sched() -> &'static OsScheduler {
    static SCHED: OnceLock<OsScheduler> = OnceLock::new();
    SCHED.get_or_init(|| OsScheduler::new(cpus().unwrap_or(4)))
}

/// The CPUs this process may run on: the most async workers there are, not
/// counting those blocked inside a task ([`crate::run`]), so that a stand-in
/// can run what they wait for. On Linux one syscall (a cgroup quota does not
/// count): std's `available_parallelism` also reads and parses the cgroup
/// files, which is work (and code) before the first frame.
fn cpus() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let set = rustix::thread::sched_getaffinity(None).ok()?;
        usize::try_from(set.count()).ok().filter(|&n| n > 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::thread::available_parallelism()
            .ok()
            .map(std::num::NonZeroUsize::get)
    }
}

/// The scheduler of every task outside a simulation.
struct Global;

impl Schedule for Global {
    fn schedule(&self, task: Runnable) {
        if let Some(task) = task::offer(task).and_then(defer) {
            sched().schedule(task);
        }
    }

    fn requeue(&self, task: Runnable) {
        sched().schedule(task);
    }

    fn budget(&self) -> u32 {
        POLL_BUDGET
    }
}

/// Spawn `future` onto the async lane.
pub(crate) fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (task, join) = task::new(future, Global);
    if let Some(task) = task::offer(task) {
        sched().spawn(task);
    }
    join
}

/// Run blocking `f` on the blocking lane.
pub(crate) fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (task, join) = task::new(Blocking::new(f), Global);
    sched().schedule_blocking(task);
    join
}

// ---------------------------------------------------------------------------
// Wake batches
// ---------------------------------------------------------------------------

/// The tasks one OS callback woke. (Most wake one: that costs no allocation.)
#[derive(Default)]
struct Batch {
    first: Option<Runnable>,
    rest: Vec<Runnable>,
}

thread_local! {
    /// The open batch of this thread's [`batch_wakes`] call, if any. It never
    /// outlives that call, so a thread's end has nothing to drop.
    static BATCH: Cell<Option<ManuallyDrop<Batch>>> = const { Cell::new(None) };
}

/// Take this thread's open batch, closing it.
fn close() -> Option<Batch> {
    BATCH.take().map(ManuallyDrop::into_inner)
}

/// Queues the open batch when dropped (also on unwind). Wakes the scheduler
/// triggers meanwhile (a cancelled task's drop waking another) bypass it.
struct Flush;

impl Drop for Flush {
    fn drop(&mut self) {
        if let Some(Batch { first, rest }) = close()
            && first.is_some()
        {
            sched().schedule_batch(first, rest);
        }
    }
}

/// Open a batch until the guard drops; `None` if one is open already.
fn open() -> Option<Flush> {
    let open = BATCH.take();
    let nested = open.is_some();
    BATCH.set(open.or_else(|| Some(ManuallyDrop::default())));
    // (Not `then_some`: a `Flush` made for nothing would flush.)
    if nested { None } else { Some(Flush) }
}

/// Run `f`, an OS callback that may wake many tasks at once (a timer expiry,
/// an I/O event batch), queueing what it woke under one lane lock when it
/// returns instead of one lock per wake. Wakes from inside a worker turn keep
/// using the LIFO slot. A nested call joins the open batch.
pub(crate) fn batch_wakes<R>(f: impl FnOnce() -> R) -> R {
    let _flush = open();
    f()
}

/// Put `task` in this thread's open wake batch; returns it if there is none.
fn defer(task: Runnable) -> Option<Runnable> {
    let Some(mut batch) = BATCH.take() else {
        return Some(task);
    };
    if batch.first.is_none() {
        batch.first = Some(task);
    } else {
        batch.rest.push(task);
    }
    BATCH.set(Some(batch));
    None
}

/// The threads waiting on an OS queue (an I/O completion port) that may run
/// a task they woke themselves, as long as one of them stays waiting.
#[cfg(windows)]
pub(crate) trait Waiters: WorkerPool + Sync {
    /// Whether this thread may run a task now: it leaves the waiters, and
    /// another one is (or starts) waiting in its place. `false`: queue it.
    fn admit(&self) -> bool;
    /// The task [`admit`](Self::admit) let this thread run returned.
    fn release(&self);
}

/// [`batch_wakes`] for a thread of `waiters` (an I/O completion port's): the
/// first task of the batch still open when `f` returns is not queued but,
/// once the rest are, run here as one worker turn if [`Waiters::admit`]
/// lets it. A lone readiness wake then costs no thread hand-off; a burst
/// still fans out to the async lane. If `f` unwinds, every task is queued
/// and none runs here.
#[cfg(windows)]
pub(crate) fn run_first(waiters: &'static dyn Waiters, f: impl FnOnce()) {
    /// Releases the admission, also on unwind.
    struct Release(&'static dyn Waiters);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let flush = open();
    f();
    let batch = flush.as_ref().and_then(|_| close());
    drop(flush);
    let Some(Batch { first, rest }) = batch else {
        return;
    };
    if !rest.is_empty() {
        sched().schedule_batch(None, rest);
    }
    let Some(task) = first else { return };
    if !waiters.admit() {
        return sched().schedule(task);
    }
    let _release = Release(waiters);
    task::run_turn(task, waiters);
}

#[cfg(all(test, not(loom)))]
mod tests;
