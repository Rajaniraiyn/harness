//! Tasks and join handles.
//!
//! A task is one allocation (`Arc<Cell>`): header (state word, join waker,
//! vtable) + scheduler + future / output. The `Arc` is the waker, the queue
//! entry ([`Runnable`], one thin header pointer) and the [`JoinHandle`]
//! target, so neither waking nor joining allocates. Poll ownership is a
//! phase machine:
//!
//! `IDLE → SCHEDULED → RUNNING ⇄ NOTIFIED → … → COMPLETE`
//!
//! Only the thread that moves `SCHEDULED → RUNNING` touches the future. A
//! wake while `SCHEDULED` / `NOTIFIED` queues nothing (it only publishes its
//! writes to the coming poll) and one after `COMPLETE` does nothing, so N
//! wakes queue at most one job. The `JOIN` bit says a `JoinHandle` is alive:
//! whichever of completion / handle drop happens second drops the output.
//!
//! Worker turns: a backend runs each async-lane job with [`run_turn`]. While
//! a turn is active, a task woken or spawned onto the same runtime goes into
//! the thread's LIFO slot ([`offer`]) and runs right after the current poll,
//! with no OS queue round trip for spawn→join or ping-pong handoffs. The
//! slot holds one task (a newer offer pushes the older one to the OS queue,
//! so fan-out still spreads), a turn runs at most [`TURN_BUDGET`] slot tasks,
//! and a worker that blocks in [`crate::run`] gives its slot up
//! ([`off_turn`]) and tells its pool ([`WorkerPool`]), which may start a
//! stand-in so a task blocking on its own child cannot deadlock.
//!
//! Cancellation: [`JoinHandle::abort`] sets the sticky `ABORT` bit and wakes
//! the task through its own scheduler, so the future always drops where it
//! is polled; the next claim or re-poll completes it as cancelled.

use std::any::Any;
use std::cell;
#[cfg(target_vendor = "apple")]
use std::ffi::c_void;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::mem::{self, ManuallyDrop};
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use crate::loom::{AtomicU32, UnsafeCell, update_u32};
use crate::runtime::Handle;
use crate::waker::AtomicWaker;

pub(crate) type Panic = Box<dyn Any + Send + 'static>;
/// `Err(None)` = cancelled, `Err(Some(p))` = panicked.
type Outcome<T> = Result<T, Option<Panic>>;

/// Pure state-word transitions (shared by the runtime, the exhaustive test
/// and the loom models).
pub(crate) mod state {
    pub(crate) const PHASE: u32 = 0b111;
    pub(crate) const IDLE: u32 = 0;
    pub(crate) const SCHEDULED: u32 = 1;
    pub(crate) const RUNNING: u32 = 2;
    pub(crate) const NOTIFIED: u32 = 3;
    pub(crate) const COMPLETE: u32 = 4;
    /// A `JoinHandle` is alive.
    pub(crate) const JOIN: u32 = 0b1000;
    /// `JoinHandle::abort` asked to cancel (sticky).
    pub(crate) const ABORT: u32 = 0b1_0000;
    /// The `JoinHandle` registered a waker (set once, by the handle only):
    /// a handle dropped early must take it back.
    pub(crate) const WAITER: u32 = 0b10_0000;

    #[inline]
    pub(crate) const fn phase(s: u32) -> u32 {
        s & PHASE
    }

    #[inline]
    const fn with(s: u32, phase: u32) -> u32 {
        (s & !PHASE) | phase
    }

    /// Wake: `IDLE → SCHEDULED` (caller must queue) or `RUNNING → NOTIFIED`.
    /// `SCHEDULED` / `NOTIFIED` are written back unchanged: only a release
    /// RMW gives the coming claim something to acquire from this waker's
    /// writes. `None` (no write) once `COMPLETE`.
    pub(crate) const fn wake(s: u32) -> Option<u32> {
        match phase(s) {
            IDLE => Some(with(s, SCHEDULED)),
            RUNNING => Some(with(s, NOTIFIED)),
            SCHEDULED | NOTIFIED => Some(s),
            _ => None,
        }
    }

    /// Take poll ownership to run: `SCHEDULED → RUNNING`.
    pub(crate) const fn claim(s: u32) -> Option<u32> {
        match phase(s) {
            SCHEDULED => Some(with(s, RUNNING)),
            _ => None,
        }
    }

    /// Take poll ownership to cancel: `SCHEDULED | IDLE → RUNNING`.
    pub(crate) const fn claim_cancel(s: u32) -> Option<u32> {
        match phase(s) {
            SCHEDULED | IDLE => Some(with(s, RUNNING)),
            _ => None,
        }
    }

    /// After a `Pending` poll: `RUNNING → IDLE`, `NOTIFIED → notified`
    /// (`RUNNING` to re-poll with budget left, `SCHEDULED` to requeue).
    pub(crate) const fn pending(s: u32, notified: u32) -> u32 {
        match phase(s) {
            NOTIFIED => with(s, notified),
            _ => with(s, IDLE),
        }
    }

    pub(crate) const fn complete(s: u32) -> u32 {
        with(s, COMPLETE)
    }
}

use state::{ABORT, COMPLETE, JOIN, RUNNING, SCHEDULED, WAITER, phase};

/// Run `f`, an OS callback body or a waker call inside one: a panic stops
/// here instead of unwinding into the OS (a non-unwinding ABI) or killing
/// the shared thread that delivers every other notification. The panic hook
/// already reported it. Costs nothing unless something panics (release
/// builds abort on panic anyway). `None` if `f` panicked.
#[inline]
pub(crate) fn contain<R>(f: impl FnOnce() -> R) -> Option<R> {
    panic::catch_unwind(AssertUnwindSafe(f))
        .map_err(discard)
        .ok()
}

/// Drop a caught panic's payload inside a boundary of its own: a payload
/// whose destructor panics again must not unwind out of [`contain`]. That
/// second payload is leaked, so no user code runs a third time.
#[cold]
pub(crate) fn discard(payload: Panic) {
    if let Err(again) = panic::catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        mem::forget(again);
    }
}

/// The outcome of a task whose future's destructor panicked with `p`: the
/// task fails with that panic (a ready output is dropped), unless its poll
/// already panicked, whose panic stays the one the joiner sees.
#[cold]
fn failed_drop<T>(out: Outcome<T>, p: Panic) -> Outcome<T> {
    match out {
        Err(Some(first)) => {
            discard(p);
            Err(Some(first))
        }
        Ok(v) => {
            contain(move || drop(v));
            Err(Some(p))
        }
        Err(None) => Err(Some(p)),
    }
}

/// Where a task goes when it becomes runnable.
pub(crate) trait Schedule: Send + Sync + 'static {
    /// Queue a woken task.
    fn schedule(&self, task: Runnable);

    /// Re-queue a task that spent its budget (or a turn's leftover): never
    /// the LIFO slot.
    fn requeue(&self, task: Runnable) {
        self.schedule(task);
    }

    /// Polls in a row a self-waking task gets before re-queueing.
    fn budget(&self) -> u32 {
        1
    }

    /// Runtime entered while polling: the target of nested spawns.
    fn handle(&self) -> Option<&Handle> {
        None
    }

    /// Shut down: queued tasks are cancelled instead of polled (covers OS
    /// queues that cannot withdraw work, e.g. GCD).
    fn is_closed(&self) -> bool {
        false
    }
}

/// Type-erased operations on a task allocation.
struct VTable {
    /// Consume one reference: poll the task.
    run: unsafe fn(NonNull<Header>),
    /// Complete as cancelled if not running / complete (borrows a reference).
    cancel: unsafe fn(NonNull<Header>),
    /// Move the output into `*mut Option<Outcome<T>>` (task is `COMPLETE`).
    take: unsafe fn(NonNull<Header>, *mut ()),
    /// Consume one reference: [`Schedule::requeue`] the task.
    requeue: unsafe fn(NonNull<Header>),
    /// Borrow one reference: wake the task.
    wake: unsafe fn(NonNull<Header>),
    /// Release one reference.
    drop_ref: unsafe fn(NonNull<Header>),
}

struct Header {
    state: AtomicU32,
    join: AtomicWaker,
    vtable: &'static VTable,
}

enum Stage<F: Future> {
    Running(F),
    Done(Outcome<F::Output>),
    Taken,
}

#[repr(C)]
struct Cell<F: Future, S> {
    /// First field: a `*const Cell` is a `*const Header`.
    header: Header,
    sched: S,
    /// Owned by the `RUNNING` holder; after `COMPLETE`, by the `JoinHandle`.
    stage: UnsafeCell<Stage<F>>,
}

// SAFETY: `stage` is only accessed by the owner of the RUNNING phase (or,
// after COMPLETE, by the single JoinHandle), so shared references never touch
// it concurrently; the future and its output only move between threads
// (hence `Send` bounds, and no `Sync` bound on them).
unsafe impl<F: Future + Send, S: Send> Send for Cell<F, S> where F::Output: Send {}
// SAFETY: as above.
unsafe impl<F: Future + Send, S: Sync> Sync for Cell<F, S> where F::Output: Send {}

impl<F: Future + Send + 'static, S: Schedule> Cell<F, S>
where
    F::Output: Send,
{
    const VTABLE: VTable = VTable {
        run: Self::run,
        cancel: Self::cancel,
        take: Self::take,
        requeue: Self::requeue,
        wake: Self::wake_raw,
        drop_ref: Self::drop_ref,
    };

    fn alloc(future: F, sched: S) -> Arc<Self> {
        Arc::new(Self {
            header: Header {
                state: AtomicU32::new(SCHEDULED | JOIN),
                join: AtomicWaker::new(),
                vtable: &Self::VTABLE,
            },
            sched,
            stage: UnsafeCell::new(Stage::Running(future)),
        })
    }

    fn raw(this: Arc<Self>) -> NonNull<Header> {
        let ptr = Arc::into_raw(this).cast_mut().cast::<Header>();
        // SAFETY: `Arc::into_raw` is never null; `header` is the first field of a `repr(C)` struct.
        unsafe { NonNull::new_unchecked(ptr) }
    }

    /// # Safety
    /// `ptr` came from [`raw`](Self::raw) for this `Cell<F, S>` and still holds a reference.
    unsafe fn from_raw(ptr: NonNull<Header>) -> Arc<Self> {
        // SAFETY: per the contract.
        unsafe { Arc::from_raw(ptr.as_ptr().cast::<Self>()) }
    }

    fn update(&self, f: impl FnMut(u32) -> Option<u32>) -> Result<u32, u32> {
        update_u32(&self.header.state, f)
    }

    /// Drop the future, publish `out`, and hand the output to whoever is last.
    ///
    /// # Safety
    /// Caller owns the RUNNING phase.
    unsafe fn complete(&self, out: Outcome<F::Output>) {
        let orphan = self.stage.with_mut(|p| {
            // SAFETY: we own RUNNING (the caller's contract): exclusive access.
            let stage = unsafe { &mut *p };
            let dropped = panic::catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: the stage stays at this address. `set` drops its
                // pinned future in place before replacing the variant (also
                // when that drop unwinds).
                unsafe { Pin::new_unchecked(&mut *stage) }.set(Stage::Taken);
            }));
            let out = match dropped {
                Ok(()) => out,
                Err(p) => failed_drop(out, p),
            };
            *stage = Stage::Done(out);
            let prev = self
                .update(|s| Some(state::complete(s)))
                .unwrap_or_else(|s| s);
            // No JoinHandle: we still own the stage.
            (prev & JOIN == 0).then(|| mem::replace(stage, Stage::Taken))
        });
        if let Some(out) = orphan {
            contain(move || drop(out));
        } else {
            // The joiner's waker is arbitrary code, often on an OS callback.
            contain(|| self.header.join.wake());
        }
    }

    unsafe fn run(ptr: NonNull<Header>) {
        // SAFETY: the Runnable's reference moves into `this`.
        let this = unsafe { Self::from_raw(ptr) };
        if this.sched.is_closed() {
            // SAFETY: we hold a reference (`this`).
            return unsafe { Self::cancel(ptr) };
        }
        match this.update(state::claim) {
            Err(_) => return,
            // SAFETY: we own RUNNING.
            Ok(prev) if prev & ABORT != 0 => return unsafe { this.complete(Err(None)) },
            Ok(_) => {}
        }
        let _enter = this.sched.handle().map(Handle::enter_guard);
        // Borrow our reference as the waker; never dropped.
        // SAFETY: `this` keeps the allocation alive for the waker's whole use.
        let waker = ManuallyDrop::new(Waker::from(unsafe { Self::from_raw(ptr) }));
        let mut cx = Context::from_waker(&waker);
        let mut budget = this.sched.budget().max(1);
        loop {
            let polled = this.stage.with_mut(|p| {
                // SAFETY: we own RUNNING: exclusive access to the stage.
                let Stage::Running(future) = (unsafe { &mut *p }) else {
                    unreachable!("rt: running task without a future");
                };
                // SAFETY: the future lives inside the `Arc` and is only dropped in place.
                let future = unsafe { Pin::new_unchecked(future) };
                panic::catch_unwind(AssertUnwindSafe(|| future.poll(&mut cx)))
            });
            let out = match polled {
                Ok(Poll::Pending) => {
                    budget -= 1;
                    let again = if budget > 0 { RUNNING } else { SCHEDULED };
                    let prev = this
                        .update(|s| Some(state::pending(s, again)))
                        .unwrap_or_else(|s| s);
                    match phase(prev) {
                        RUNNING => return,
                        // Still ours (`NOTIFIED → RUNNING`): aborted meanwhile?
                        _ if budget > 0 && prev & ABORT != 0 => Err(None),
                        _ if budget > 0 => continue,
                        // Spent: re-queue. `this` outlives the call, keeping `sched` alive.
                        _ => return this.sched.requeue(Runnable(Self::raw(Arc::clone(&this)))),
                    }
                }
                Ok(Poll::Ready(v)) => Ok(v),
                Err(p) => Err(Some(p)),
            };
            // SAFETY: we own RUNNING.
            return unsafe { this.complete(out) };
        }
    }

    unsafe fn cancel(ptr: NonNull<Header>) {
        // SAFETY: caller holds a reference; we only borrow it.
        let this = unsafe { &*ptr.as_ptr().cast::<Self>() };
        if this.update(state::claim_cancel).is_ok() {
            // SAFETY: we now own RUNNING.
            unsafe { this.complete(Err(None)) };
        }
    }

    unsafe fn take(ptr: NonNull<Header>, out: *mut ()) {
        // SAFETY: caller holds a reference and observed COMPLETE with JOIN,
        // so the single JoinHandle owns the stage.
        let this = unsafe { &*ptr.as_ptr().cast::<Self>() };
        // SAFETY: as above: exclusive access to the stage.
        let stage = this
            .stage
            .with_mut(|p| unsafe { mem::replace(&mut *p, Stage::Taken) });
        if let Stage::Done(o) = stage {
            // SAFETY: `out` is the `Option<Outcome<F::Output>>` of the caller's `JoinHandle`.
            unsafe { *out.cast::<Option<Outcome<F::Output>>>() = Some(o) };
        }
    }

    unsafe fn requeue(ptr: NonNull<Header>) {
        // SAFETY: the Runnable's reference moves into `this`, which keeps
        // `sched` alive while the queued copy may already run elsewhere.
        let this = unsafe { Self::from_raw(ptr) };
        this.sched.requeue(Runnable(Self::raw(Arc::clone(&this))));
    }

    unsafe fn wake_raw(ptr: NonNull<Header>) {
        // SAFETY: borrows the caller's reference (never dropped here).
        let this = ManuallyDrop::new(unsafe { Self::from_raw(ptr) });
        Wake::wake_by_ref(&*this);
    }

    unsafe fn drop_ref(ptr: NonNull<Header>) {
        // SAFETY: releases the caller's reference.
        drop(unsafe { Self::from_raw(ptr) });
    }
}

impl<F: Future + Send + 'static, S: Schedule> Wake for Cell<F, S>
where
    F::Output: Send,
{
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    /// The caller's reference keeps `sched` alive while the queued copy may
    /// already be running (and finishing) elsewhere.
    fn wake_by_ref(self: &Arc<Self>) {
        if self
            .update(state::wake)
            .is_ok_and(|s| phase(s) == state::IDLE)
        {
            self.sched.schedule(Runnable(Self::raw(Arc::clone(self))));
        }
    }
}

/// A task ready to poll: one thin pointer. Dropping it without
/// [`run`](Self::run) cancels the task.
pub(crate) struct Runnable(NonNull<Header>);

// SAFETY: a Runnable is an owned task reference; see `Cell`'s Send/Sync.
unsafe impl Send for Runnable {}

impl Runnable {
    /// Poll the task (panics are caught and resolve its `JoinHandle`).
    #[inline]
    pub(crate) fn run(self) {
        let ptr = ManuallyDrop::new(self).0;
        // SAFETY: we hold a reference.
        let run = unsafe { ptr.as_ref() }.vtable.run;
        // SAFETY: the reference moves into `run`.
        unsafe { run(ptr) }
    }

    /// Hand the task back to its own scheduler (bypassing any LIFO slot).
    fn requeue(self) {
        let ptr = ManuallyDrop::new(self).0;
        // SAFETY: we hold a reference.
        let requeue = unsafe { ptr.as_ref() }.vtable.requeue;
        // SAFETY: the reference moves into `requeue`.
        unsafe { requeue(ptr) }
    }

    /// Leak into an OS context word; reclaim exactly once with [`from_raw`](Self::from_raw).
    #[cfg(target_vendor = "apple")]
    #[inline]
    pub(crate) fn into_raw(self) -> *mut c_void {
        ManuallyDrop::new(self).0.as_ptr().cast()
    }

    /// # Safety
    /// `ptr` came from [`into_raw`](Self::into_raw) and is reclaimed only once.
    #[cfg(target_vendor = "apple")]
    #[inline]
    pub(crate) unsafe fn from_raw(ptr: *mut c_void) -> Self {
        // SAFETY: per the contract (non-null by construction).
        Self(unsafe { NonNull::new_unchecked(ptr.cast()) })
    }
}

impl Drop for Runnable {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        let vt = unsafe { self.0.as_ref() }.vtable;
        // SAFETY: as above; `cancel` borrows it.
        unsafe { (vt.cancel)(self.0) };
        // SAFETY: as above; `drop_ref` releases it.
        unsafe { (vt.drop_ref)(self.0) };
    }
}

impl fmt::Debug for Runnable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Runnable").field(&self.0).finish()
    }
}

/// Awaitable output of a spawned task. Dropping it detaches the task.
///
/// `.await` yields the task's output. If the task panicked (in a poll, or
/// else in its future's destructor), the panic is resumed in the awaiting
/// task; if it was cancelled (aborted, or its runtime shut down), awaiting
/// panics. Polling again after `Ready` panics.
///
/// Panics only reach the handle in unwinding builds; with `panic = "abort"`
/// (the release profile) a panicking task aborts the process.
#[must_use = "dropping a JoinHandle detaches the task; `.await` it for the output"]
pub struct JoinHandle<T> {
    raw: NonNull<Header>,
    _out: PhantomData<T>,
}

// SAFETY: the handle only moves `T` out of the task; the task itself is Send by construction.
unsafe impl<T: Send> Send for JoinHandle<T> {}
// SAFETY: `&JoinHandle` only reads the state word (and `abort` wakes through the scheduler).
unsafe impl<T: Send> Sync for JoinHandle<T> {}

impl<T> Unpin for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    fn header(&self) -> &Header {
        // SAFETY: we hold a reference until drop.
        unsafe { self.raw.as_ref() }
    }

    /// Cancel the task: it completes as cancelled (awaiting this handle then
    /// panics) unless it already finished. Its future is dropped by its own
    /// scheduler, after any poll in progress returns; for a task of a
    /// dropped runtime, right here.
    pub fn abort(&self) {
        let prev = self.header().state.fetch_or(ABORT, Ordering::AcqRel);
        if phase(prev) != COMPLETE {
            // SAFETY: we hold a reference; `wake` only borrows it.
            unsafe { (self.header().vtable.wake)(self.raw) };
        }
    }

    /// `true` once the task finished (completed, panicked, or was cancelled).
    pub fn is_finished(&self) -> bool {
        phase(self.header().state.load(Ordering::Acquire)) == COMPLETE
    }

    fn take(&self) -> Option<Outcome<T>> {
        let mut out = None::<Outcome<T>>;
        // SAFETY: COMPLETE observed by the caller; `out` matches the task's output type.
        unsafe { (self.header().vtable.take)(self.raw, (&raw mut out).cast()) };
        out
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let s = self.header().state.load(Ordering::Acquire);
        if phase(s) != COMPLETE {
            if s & WAITER == 0 {
                // Only this handle sets it; the transitions keep it.
                self.header().state.fetch_or(WAITER, Ordering::Relaxed);
            }
            self.header().join.register(cx.waker());
            if !self.is_finished() {
                return Poll::Pending;
            }
        }
        match self.take() {
            Some(Ok(v)) => Poll::Ready(v),
            Some(Err(Some(p))) => panic::resume_unwind(p),
            Some(Err(None)) => panic!("rt: task was cancelled before completion"),
            None => panic!("rt: JoinHandle polled after completion"),
        }
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        let prev = self.header().state.fetch_and(!JOIN, Ordering::AcqRel);
        let (out, waker) = if phase(prev) == COMPLETE {
            (self.take(), None)
        } else if prev & WAITER != 0 {
            // Detached while pending: the task no longer wakes the joiner
            // (`complete` sees no JOIN), so its waker (often a whole other
            // task) goes now instead of living as long as this task.
            (None, self.header().join.take())
        } else {
            (None, None)
        };
        // SAFETY: releases our reference. First, so a panicking output or
        // waker destructor cannot skip it (both are ours now).
        unsafe { (self.header().vtable.drop_ref)(self.raw) };
        drop(waker);
        drop(out);
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle")
            .field("finished", &self.is_finished())
            .finish()
    }
}

/// New task in the `SCHEDULED` phase: queue the `Runnable` exactly once.
pub(crate) fn new<F, S>(future: F, sched: S) -> (Runnable, JoinHandle<F::Output>)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Schedule,
{
    let cell = Cell::alloc(future, sched);
    let join = JoinHandle {
        raw: Cell::raw(Arc::clone(&cell)),
        _out: PhantomData,
    };
    (Runnable(Cell::raw(cell)), join)
}

// ---------------------------------------------------------------------------
// Worker turns (LIFO slot)
// ---------------------------------------------------------------------------

/// The pool whose worker runs a turn. Told when that worker blocks inside it
/// (a task calling [`crate::run`] or `block_on`) and when it resumes, so the
/// pool can let a stand-in consumer past its ceiling meanwhile.
pub(crate) trait WorkerPool {
    /// The worker running this turn is about to block.
    fn block(&self);
    /// It runs again.
    fn unblock(&self);
}

/// Slot tasks one turn runs before handing the rest back to the OS queue.
pub(crate) const TURN_BUDGET: u32 = 256;

#[derive(Clone, Copy)]
enum Slot {
    /// Not inside a worker turn.
    Off,
    Empty,
    /// Owns one task reference, offered by `owner`'s scheduler.
    Full(NonNull<Header>, *const ()),
}

thread_local! {
    static SLOT: cell::Cell<Slot> = const { cell::Cell::new(Slot::Off) };
    /// The pool running this thread's turn.
    static POOL: cell::Cell<Option<NonNull<dyn WorkerPool>>> = const { cell::Cell::new(None) };
}

/// Offer `task` from scheduler `owner` to this thread's worker turn. Returns
/// what the caller must queue on `owner` instead: `task` itself outside a
/// turn (or while the slot holds another scheduler's task), else the older
/// task it displaced (also `owner`'s).
pub(crate) fn offer(task: Runnable, owner: *const ()) -> Option<Runnable> {
    SLOT.with(|slot| match slot.get() {
        Slot::Off => Some(task),
        Slot::Full(_, o) if o != owner => Some(task),
        prev => {
            slot.set(Slot::Full(ManuallyDrop::new(task).0, owner));
            match prev {
                Slot::Full(p, _) => Some(Runnable(p)),
                _ => None,
            }
        }
    })
}

/// Take the slot's task, keeping the turn open.
fn take_slot(slot: &cell::Cell<Slot>) -> Option<Runnable> {
    match slot.get() {
        Slot::Full(p, _) => {
            slot.set(Slot::Empty);
            Some(Runnable(p))
        }
        _ => None,
    }
}

/// Run `task` as one worker turn of an async lane of `pool`, then the tasks
/// it hands over through the LIFO slot (at most [`TURN_BUDGET`]); a leftover
/// is re-queued on its own scheduler. Never nests (OS callbacks don't).
/// Alarms left without sleeps are disarmed once, at the end of the turn.
pub(crate) fn run_turn(task: Runnable, pool: &dyn WorkerPool) {
    // SAFETY: only the lifetime changes; the TLS copy is cleared (by
    // `EndTurn`, even on unwind) before `pool`'s borrow ends.
    let pool = unsafe { mem::transmute::<&dyn WorkerPool, &'static dyn WorkerPool>(pool) };
    crate::time::defer_disarm(|| {
        SLOT.with(|slot| {
            slot.set(Slot::Empty);
            POOL.set(Some(NonNull::from(pool)));
            let end = EndTurn(slot);
            // Each run hands over the slot's task, if any; one still there
            // after the budget is the rest.
            let rest = (0..TURN_BUDGET).try_fold(task, |task, _| {
                task.run();
                take_slot(slot)
            });
            drop(end);
            if let Some(t) = rest {
                t.requeue();
            }
        });
    });
}

/// Closes a worker turn, also on unwind: clears [`POOL`] (whose `'static`
/// pointer must not outlive the turn's borrow) and turns the slot off,
/// returning a task still in it (only after a panic) to its scheduler.
struct EndTurn<'a>(&'a cell::Cell<Slot>);

impl Drop for EndTurn<'_> {
    fn drop(&mut self) {
        POOL.set(None);
        if let Slot::Full(p, _) = self.0.replace(Slot::Off) {
            Runnable(p).requeue();
        }
    }
}

/// Reports the end of a [`block_turn`] to the turn's pool.
struct Unblock(Option<NonNull<dyn WorkerPool>>);

impl Drop for Unblock {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            // SAFETY: the turn that set `POOL` is still running (we are inside it).
            unsafe { p.as_ref() }.unblock();
        }
    }
}

/// This worker is about to park (its slot is already off: [`off_turn`]):
/// inside a turn, tell the pool until the guard drops.
fn block_turn() -> Unblock {
    let pool = POOL.get();
    if let Some(p) = pool {
        // SAFETY: as in `Unblock::drop`.
        unsafe { p.as_ref() }.block();
    }
    Unblock(pool)
}

/// Run `f`, a blocking [`crate::run`] loop, outside this thread's worker
/// turn: the slot is off meanwhile (a task in it goes back to its scheduler
/// first), so what `f`'s future spawns or wakes goes to its own runtime's
/// queue, never into the interrupted turn. [`POOL`] stays, so parking still
/// lends a stand-in.
pub(crate) fn off_turn<R>(f: impl FnOnce() -> R) -> R {
    /// Reopens the turn's slot, empty, also on unwind.
    struct Back(bool);
    impl Drop for Back {
        fn drop(&mut self) {
            if self.0 {
                SLOT.set(Slot::Empty);
            }
        }
    }
    let on = SLOT.with(|slot| {
        if let Some(t) = take_slot(slot) {
            t.requeue();
        }
        !matches!(slot.replace(Slot::Off), Slot::Off)
    });
    let _back = Back(on);
    f()
}

/// `f` as a single-poll future (blocking lane).
pub(crate) struct Blocking<F>(Option<F>);

impl<F> Blocking<F> {
    pub(crate) fn new(f: F) -> Self {
        Self(Some(f))
    }
}

impl<F> Unpin for Blocking<F> {}

impl<F: FnOnce() -> R, R> Future for Blocking<F> {
    type Output = R;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<R> {
        let f = self
            .0
            .take()
            .expect("rt: blocking task polled after completion");
        Poll::Ready(f())
    }
}

// ---------------------------------------------------------------------------
// Thread parking waker (`rt::run`)
// ---------------------------------------------------------------------------

/// Unparks one thread; `woken` filters spurious unparks and coalesces wakes.
pub(crate) struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    /// For the calling thread, not yet woken: the caller polls once before
    /// its first [`wait`](Self::wait).
    pub(crate) fn current() -> Arc<Self> {
        Arc::new(Self {
            thread: thread::current(),
            woken: AtomicBool::new(false),
        })
    }

    /// Consume a pending wake.
    pub(crate) fn take(&self) -> bool {
        self.woken.swap(false, Ordering::Acquire)
    }

    /// Park until woken (owner thread only, inside [`off_turn`]). Inside a
    /// worker turn, first lets the pool start a stand-in, so a task blocking
    /// on its own child cannot deadlock, even at a ceiling of one.
    pub(crate) fn wait(&self) {
        if self.take() {
            return;
        }
        let _unblock = block_turn();
        while !self.take() {
            thread::park();
        }
    }
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.woken.swap(true, Ordering::Release) {
            self.thread.unpark();
        }
    }
}

#[cfg(test)]
pub(crate) mod checks {
    use super::state::{
        ABORT, COMPLETE, IDLE, JOIN, NOTIFIED, RUNNING, SCHEDULED, claim, claim_cancel, complete,
        pending, phase, wake,
    };

    /// Number of distinct ops for [`step`].
    pub(crate) const OPS: u8 = 7;

    /// Apply `op` (0 wake, 1 claim, 2 claim-cancel, 3 pending, 4
    /// pending/spent, 5 complete, 6 abort) and check the phase invariants.
    /// Returns the next state (`s` if the op is not allowed in this phase).
    pub(crate) fn step(s: u32, op: u8) -> u32 {
        let owned = matches!(phase(s), RUNNING | NOTIFIED);
        let next = match op {
            0 => {
                let n = wake(s);
                assert_eq!(n.is_none(), phase(s) == COMPLETE, "wake writes iff live");
                let n = n.unwrap_or(s);
                let want = match phase(s) {
                    IDLE => SCHEDULED,
                    RUNNING => NOTIFIED,
                    p => p,
                };
                assert_eq!(phase(n), want, "wake transition");
                n
            }
            1 | 2 => {
                let n = if op == 1 { claim(s) } else { claim_cancel(s) };
                if let Some(n) = n {
                    assert_eq!(phase(n), RUNNING, "claim yields RUNNING");
                    assert!(!owned, "never claim an owned task");
                }
                n.unwrap_or(s)
            }
            3 | 4 if owned => {
                let n = pending(s, if op == 3 { RUNNING } else { SCHEDULED });
                let want = match (phase(s), op) {
                    (RUNNING, _) => IDLE,
                    (_, 3) => RUNNING,
                    _ => SCHEDULED,
                };
                assert_eq!(phase(n), want, "pending transition");
                n
            }
            5 if owned => complete(s),
            6 => s | ABORT,
            _ => s,
        };
        assert_eq!(next & JOIN, s & JOIN, "transitions keep JOIN");
        assert_eq!(next & s & ABORT, s & ABORT, "ABORT is sticky");
        assert!(phase(next) <= COMPLETE, "valid phase");
        if phase(s) == COMPLETE {
            assert_eq!(next & !ABORT, s & !ABORT, "COMPLETE is terminal");
        }
        next
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;
