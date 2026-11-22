//! Tasks and join handles.
//!
//! A task is one allocation (`Arc<Cell>`): header (state word, join waker,
//! vtable) + scheduler + future / output. The `Arc` is the waker, the queue
//! entry ([`Runnable`], a thin header pointer) and the [`JoinHandle`] target,
//! so neither waking nor joining allocates. Poll ownership is a phase machine:
//!
//! `IDLE → SCHEDULED → RUNNING ⇄ NOTIFIED → … → COMPLETE`
//!
//! Only the thread that moves `SCHEDULED → RUNNING` touches the future. A
//! wake while `SCHEDULED`/`NOTIFIED` queues nothing (it only publishes its
//! writes to the coming poll), and one after `COMPLETE` does nothing, so N
//! wakes queue at most one job. The `JOIN` bit says a `JoinHandle` is alive: whichever of
//! completion / handle drop happens second owns (drops) the output.
//!
//! Worker turns: a backend runs each async-lane job with [`run_turn`]. While a
//! turn is active, a task woken or spawned onto the same runtime goes into the
//! thread's LIFO slot ([`offer`]) and runs right after the current poll — no
//! OS queue round trip for spawn→join or ping-pong handoffs. The slot holds one
//! task (a newer offer pushes the older one to the OS queue, so fan-out still
//! scales across the pool), a turn runs at most [`TURN_BUDGET`] slot tasks
//! before handing the rest back, and a worker that blocks in [`crate::run`]
//! gives its slot up ([`off_turn`]) and, when it parks, tells its pool
//! ([`WorkerPool`]), which may start a stand-in so a task blocking on its own
//! child cannot deadlock.
//!
//! Cancellation: [`JoinHandle::abort`] sets the `ABORT` bit and wakes the
//! task through its own scheduler, so the future always drops where it is
//! polled; the next claim or re-poll sees
//! the bit and completes the task as cancelled. Free unless used.

use std::any::Any;
use std::cell::{self, UnsafeCell};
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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use atomic_waker::AtomicWaker;

use crate::runtime::Handle;

type Panic = Box<dyn Any + Send + 'static>;
/// `Err(None)` = cancelled, `Err(Some(p))` = panicked.
type Outcome<T> = Result<T, Option<Panic>>;

/// Pure state-word transitions (shared by the runtime and the Kani proofs).
mod state {
    pub(super) const PHASE: u32 = 0b111;
    pub(super) const IDLE: u32 = 0;
    pub(super) const SCHEDULED: u32 = 1;
    pub(super) const RUNNING: u32 = 2;
    pub(super) const NOTIFIED: u32 = 3;
    pub(super) const COMPLETE: u32 = 4;
    /// A `JoinHandle` is alive.
    pub(super) const JOIN: u32 = 0b1000;
    /// [`JoinHandle::abort`](super::JoinHandle::abort) asked to cancel (sticky).
    pub(super) const ABORT: u32 = 0b1_0000;
    /// The `JoinHandle` registered a waker (set once, by the handle only):
    /// a handle dropped early must take it back.
    pub(super) const WAITER: u32 = 0b10_0000;

    #[inline]
    pub(super) const fn phase(s: u32) -> u32 {
        s & PHASE
    }

    #[inline]
    const fn with(s: u32, phase: u32) -> u32 {
        (s & !PHASE) | phase
    }

    /// Wake: `IDLE → SCHEDULED` (caller must queue) or `RUNNING → NOTIFIED`.
    /// `SCHEDULED` and `NOTIFIED` stay as they are but are written back all
    /// the same: the `Waker` contract makes every wake happen before the poll
    /// it shares, and only a write (a release RMW) gives the next claim
    /// something to acquire from this waker. `None` (no write) once `COMPLETE`.
    pub(super) const fn wake(s: u32) -> Option<u32> {
        match phase(s) {
            IDLE => Some(with(s, SCHEDULED)),
            RUNNING => Some(with(s, NOTIFIED)),
            SCHEDULED | NOTIFIED => Some(s),
            _ => None,
        }
    }

    /// Take poll ownership to run: `SCHEDULED → RUNNING`.
    pub(super) const fn claim(s: u32) -> Option<u32> {
        match phase(s) {
            SCHEDULED => Some(with(s, RUNNING)),
            _ => None,
        }
    }

    /// Take poll ownership to cancel: `SCHEDULED | IDLE → RUNNING`.
    pub(super) const fn claim_cancel(s: u32) -> Option<u32> {
        match phase(s) {
            SCHEDULED | IDLE => Some(with(s, RUNNING)),
            _ => None,
        }
    }

    /// After a `Pending` poll: `RUNNING → IDLE`, `NOTIFIED → notified`
    /// (`RUNNING`: re-poll with budget left; `SCHEDULED`: re-queue).
    pub(super) const fn pending(s: u32, notified: u32) -> u32 {
        match phase(s) {
            NOTIFIED => with(s, notified),
            _ => with(s, IDLE),
        }
    }

    pub(super) const fn complete(s: u32) -> u32 {
        with(s, COMPLETE)
    }
}

use state::{ABORT, COMPLETE, JOIN, RUNNING, SCHEDULED, WAITER, phase};

/// Run `f`, an OS callback body or a waker call inside one: a panic stops
/// here instead of unwinding into the OS (a non-unwinding ABI) or killing the
/// shared thread that delivers every other notification. The panic hook has
/// already reported it, and there is no caller to hand it to. Costs nothing
/// unless something panics (release builds abort on panic anyway). `None`
/// if `f` panicked.
#[inline]
pub(crate) fn contain<R>(f: impl FnOnce() -> R) -> Option<R> {
    panic::catch_unwind(AssertUnwindSafe(f))
        .map_err(discard)
        .ok()
}

/// Drop a caught panic's payload inside a boundary of its own: a payload
/// whose destructor panics again (`panic_any` of such a type) must not
/// unwind out of [`contain`]. That second payload is leaked, not dropped,
/// so no user code runs a third time.
#[cold]
fn discard(payload: Panic) {
    if let Err(again) = panic::catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        mem::forget(again);
    }
}

/// The outcome of a task whose future's destructor panicked with `p`: like a
/// function whose local panics on scope exit, the task fails with that panic
/// (a ready output is dropped), unless its poll already panicked, whose panic
/// stays the one the joiner sees.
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
    fn schedule(&self, task: Runnable);

    /// Re-queue a task that spent its budget (or a turn's leftover): never the LIFO slot.
    fn requeue(&self, task: Runnable) {
        self.schedule(task);
    }

    /// Polls in a row a self-waking task gets before re-queueing.
    fn budget(&self) -> u32 {
        1
    }

    /// Runtime entered while polling, the target of nested spawns.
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
    /// Drop the future as cancelled if not running / complete (keeps the reference).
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

// SAFETY: `stage` is only accessed by the owner of the RUNNING phase (or, after
// COMPLETE, by the single JoinHandle), so shared references never touch it
// concurrently; the future and its output only ever move between threads
// (hence `Send`, and no `Sync` for `Sync`).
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
        // SAFETY: `Arc::into_raw` is never null; `header` is the first field of a `repr(C)` struct.
        unsafe { NonNull::new_unchecked(Arc::into_raw(this).cast_mut().cast::<Header>()) }
    }

    /// # Safety
    /// `ptr` came from [`raw`](Self::raw) for this `Cell<F, S>` and still holds a reference.
    unsafe fn from_raw(ptr: NonNull<Header>) -> Arc<Self> {
        // SAFETY: per the contract.
        unsafe { Arc::from_raw(ptr.as_ptr().cast::<Self>()) }
    }

    fn update(&self, f: impl FnMut(u32) -> Option<u32>) -> Result<u32, u32> {
        self.header
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, f)
    }

    /// # Safety
    /// Caller owns the RUNNING phase.
    #[expect(
        clippy::mut_from_ref,
        reason = "the phase protocol grants exclusive access"
    )]
    unsafe fn stage(&self) -> &mut Stage<F> {
        // SAFETY: exclusive by the phase protocol.
        unsafe { &mut *self.stage.get() }
    }

    /// Drop the future, publish `out`, and hand the output to whoever is last.
    ///
    /// # Safety
    /// Caller owns the RUNNING phase.
    unsafe fn complete(&self, out: Outcome<F::Output>) {
        // SAFETY: per the contract.
        let stage = unsafe { self.stage() };
        let dropped = panic::catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: the stage stays at this address. `set` drops its pinned
            // future in place before replacing the variant (also when that
            // drop unwinds).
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
        if prev & JOIN == 0 {
            // No JoinHandle: we still own the stage.
            let out = mem::replace(stage, Stage::Taken);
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
            // SAFETY: we own RUNNING.
            let Stage::Running(future) = (unsafe { this.stage() }) else {
                unreachable!("rt: running task without a future");
            };
            // SAFETY: the future lives inside the `Arc` and is only dropped in place.
            let future = unsafe { Pin::new_unchecked(future) };
            let out = match panic::catch_unwind(AssertUnwindSafe(|| future.poll(&mut cx))) {
                Ok(Poll::Pending) => {
                    budget -= 1;
                    let prev = this
                        .update(|s| {
                            Some(state::pending(
                                s,
                                if budget > 0 { RUNNING } else { SCHEDULED },
                            ))
                        })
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
        // SAFETY: caller holds a reference and observed COMPLETE with JOIN, so
        // the single JoinHandle owns the stage.
        let this = unsafe { &*ptr.as_ptr().cast::<Self>() };
        // SAFETY: as above.
        let stage = unsafe { this.stage() };
        if let Stage::Done(o) = mem::replace(stage, Stage::Taken) {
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
        // SAFETY: as above; `cancel` borrows, `drop_ref` releases.
        unsafe { (vt.cancel)(self.0) };
        // SAFETY: as above.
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
/// task; if it was cancelled (its runtime shut down), awaiting panics.
/// Polling again after `Ready` panics.
///
/// Panics only reach the handle in unwinding builds. With `panic = "abort"`
/// (this workspace's release profile) a panicking task aborts the process.
#[must_use = "dropping a JoinHandle detaches the task; `.await` it for the output"]
pub struct JoinHandle<T> {
    raw: NonNull<Header>,
    _out: PhantomData<T>,
}

// SAFETY: the handle only moves `T` out of the task; the task itself is Send by construction.
unsafe impl<T: Send> Send for JoinHandle<T> {}
// SAFETY: `&JoinHandle` only reads the state word.
unsafe impl<T: Send> Sync for JoinHandle<T> {}

impl<T> Unpin for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    fn header(&self) -> &Header {
        // SAFETY: we hold a reference until drop.
        unsafe { self.raw.as_ref() }
    }

    /// Cancel the task: it completes as cancelled (awaiting this handle then
    /// panics) unless it already finished. Its future is dropped by its own
    /// scheduler, so by a worker, after any poll in progress returns.
    /// Cancelling a task of a dropped runtime
    /// drops its future right here (closed runtimes queue nothing).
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
/// what the caller must queue on `owner` instead: `task` itself outside a turn
/// (or while the slot holds another scheduler's task), else the older task it
/// displaced (also `owner`'s).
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
    // Erased to 'static for the TLS slot; cleared (by `EndTurn`, even on
    // unwind) before `pool`'s borrow ends.
    // SAFETY: only the lifetime changes; read only during this turn.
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
/// queue, never into the interrupted turn (another runtime's, maybe of
/// another class). [`POOL`] stays, so parking still lends a stand-in.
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
    /// its first [`wait`](Self::wait), so only a wake from that poll on may
    /// skip the park.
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

#[cfg(any(test, kani))]
mod checks {
    use super::state::*;

    /// Number of distinct ops for [`step`].
    pub(super) const OPS: u8 = 7;

    /// Apply `op` (0 wake, 1 claim, 2 claim-cancel, 3 pending, 4 pending/spent,
    /// 5 complete, 6 abort) and check the phase invariants. Returns
    /// the next state (or `s` if the op is not allowed in this phase).
    pub(super) fn step(s: u32, op: u8) -> u32 {
        let owned = matches!(phase(s), RUNNING | NOTIFIED);
        let next = match op {
            0 => {
                let n = wake(s);
                // A wake of a live task always writes (it must publish the
                // waker's writes to the poll it shares); only IDLE needs a
                // queue push, and it yields SCHEDULED.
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
            // Only a late `abort` may still set its (then ignored) bit.
            assert_eq!(next & !ABORT, s & !ABORT, "COMPLETE is terminal");
        }
        next
    }
}

#[cfg(kani)]
mod verify {
    use super::state::{JOIN, SCHEDULED};

    #[kani::proof]
    #[kani::unwind(9)]
    fn task_state_machine_any_sequence() {
        let mut s = SCHEDULED | if kani::any() { JOIN } else { 0 };
        for _ in 0..8 {
            s = super::checks::step(s, kani::any::<u8>() % super::checks::OPS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    #[test]
    #[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
    fn state_machine_sequences() {
        use state::{JOIN, SCHEDULED};
        // Exhaustive over all length-6 op sequences, with and without a JoinHandle.
        let n = u32::from(checks::OPS);
        for join in [0, JOIN] {
            for seq in 0..n.pow(6) {
                let mut s = SCHEDULED | join;
                let mut x = seq;
                for _ in 0..6 {
                    s = checks::step(s, (x % n) as u8);
                    x /= n;
                }
            }
        }
    }

    /// Inline scheduler for deterministic tests: queue, run on demand.
    #[derive(Clone, Default)]
    struct Queue(Arc<(Mutex<Vec<Runnable>>, AtomicUsize)>, u32);

    impl Schedule for Queue {
        fn schedule(&self, task: Runnable) {
            self.0.1.fetch_add(1, Ordering::SeqCst);
            self.0.0.lock().expect("test lock poisoned").push(task);
        }
        fn budget(&self) -> u32 {
            self.1
        }
    }

    impl Queue {
        fn with_budget(budget: u32) -> Self {
            Self(Arc::default(), budget)
        }
        fn spawn<F>(&self, f: F) -> JoinHandle<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            let (r, h) = new(f, self.clone());
            self.schedule(r);
            h
        }
        fn run_all(&self) -> usize {
            let mut n = 0;
            loop {
                let batch = mem::take(&mut *self.0.0.lock().expect("test lock poisoned"));
                if batch.is_empty() {
                    return n;
                }
                for r in batch {
                    n += 1;
                    r.run();
                }
            }
        }
        fn scheduled(&self) -> usize {
            self.0.1.load(Ordering::SeqCst)
        }
    }

    fn poll_now<T>(h: &mut JoinHandle<T>) -> Poll<T> {
        Pin::new(h).poll(&mut Context::from_waker(Waker::noop()))
    }

    type GateState = Arc<(AtomicBool, Mutex<Option<Waker>>)>;

    /// Future that stores its waker and returns Pending until `go` is set.
    struct Gate(GateState);
    impl Future for Gate {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            *self.0.1.lock().expect("test lock poisoned") = Some(cx.waker().clone());
            if self.0.0.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    fn gate() -> GateState {
        Arc::new((AtomicBool::new(false), Mutex::new(None)))
    }

    fn open(g: &GateState) {
        g.0.store(true, Ordering::SeqCst);
        if let Some(w) = g.1.lock().expect("test lock poisoned").take() {
            w.wake();
        }
    }

    #[test]
    fn spawn_runs_to_completion() {
        let q = Queue::with_budget(8);
        let mut h = q.spawn(async { 3 + 4 });
        assert_eq!(q.run_all(), 1);
        assert_eq!(poll_now(&mut h), Poll::Ready(7));
    }

    #[test]
    fn completed_future_is_dropped_in_place() {
        struct Address {
            polled_at: AtomicUsize,
            dropped_in_place: Arc<AtomicBool>,
            panic_in_drop: bool,
            _pinned: std::marker::PhantomPinned,
        }

        impl Future for Address {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                let at = std::ptr::from_ref(&*self).addr();
                self.polled_at.store(at, Ordering::Relaxed);
                Poll::Ready(())
            }
        }

        impl Drop for Address {
            fn drop(&mut self) {
                let here = std::ptr::from_ref(self).addr();
                let in_place = self.polled_at.load(Ordering::Relaxed) == here;
                self.dropped_in_place.store(in_place, Ordering::Relaxed);
                assert!(!self.panic_in_drop, "future destructor panicked");
            }
        }

        let q = Queue::with_budget(1);
        for panic_in_drop in [false, true] {
            let dropped_in_place = Arc::new(AtomicBool::new(false));
            let mut join = q.spawn(Address {
                polled_at: AtomicUsize::new(0),
                dropped_in_place: Arc::clone(&dropped_in_place),
                panic_in_drop,
                _pinned: std::marker::PhantomPinned,
            });
            q.run_all();
            assert!(dropped_in_place.load(Ordering::Relaxed));
            let joined = panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut join)));
            if panic_in_drop {
                let p = joined.expect_err("the destructor's panic reaches the joiner");
                assert_eq!(
                    p.downcast_ref::<&str>(),
                    Some(&"future destructor panicked")
                );
            } else {
                assert_eq!(joined.ok(), Some(Poll::Ready(())));
            }
        }
    }

    /// A future destructor's panic fails a cancelled task too, but a poll's
    /// own panic stays the one the joiner sees.
    #[test]
    fn a_poll_panic_outranks_its_destructor_panic() {
        struct Bomb(&'static str);
        impl Drop for Bomb {
            fn drop(&mut self) {
                panic!("{}", self.0);
            }
        }
        /// Panics when polled, and again when dropped.
        struct Twice {
            _bomb: Bomb,
        }
        impl Future for Twice {
            type Output = ();
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                panic!("poll");
            }
        }
        let q = Queue::with_budget(1);
        let mut polled = q.spawn(Twice {
            _bomb: Bomb("destructor"),
        });
        let (r, mut cancelled) = new(
            Twice {
                _bomb: Bomb("cancelled destructor"),
            },
            q.clone(),
        );
        drop(r);
        q.run_all();
        let joined = |h: &mut JoinHandle<()>| {
            let p = panic::catch_unwind(AssertUnwindSafe(|| poll_now(h))).expect_err("panics");
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        };
        assert_eq!(joined(&mut polled).as_deref(), Some("poll"), "poll first");
        assert_eq!(
            joined(&mut cancelled).as_deref(),
            Some("cancelled destructor"),
            "not a bare cancellation"
        );
    }

    #[test]
    fn join_wakes_on_complete() {
        let q = Queue::with_budget(1);
        let g = gate();
        let mut h = q.spawn(Gate(Arc::clone(&g)));
        q.run_all();
        let me = ThreadWaker::current();
        let w = Waker::from(Arc::clone(&me));
        assert!(
            Pin::new(&mut h)
                .poll(&mut Context::from_waker(&w))
                .is_pending()
        );
        open(&g);
        q.run_all();
        assert!(me.take(), "join waker fired");
        assert_eq!(poll_now(&mut h), Poll::Ready(()));
    }

    /// Pending without a self-wake must not reschedule, even with budget 1.
    #[test]
    fn budget_one_pending_does_not_spin() {
        let q = Queue::with_budget(1);
        let g = gate();
        let mut h = q.spawn(Gate(Arc::clone(&g)));
        assert_eq!(q.run_all(), 1);
        assert_eq!(q.run_all(), 0, "idle task must not be rescheduled");
        open(&g);
        assert_eq!(q.run_all(), 1);
        assert_eq!(poll_now(&mut h), Poll::Ready(()));
    }

    /// Waking an idle task N times queues one job; wakes after completion are no-ops.
    #[test]
    fn wakes_coalesce_and_complete_is_terminal() {
        let q = Queue::with_budget(4);
        let g = gate();
        let _h = q.spawn(Gate(Arc::clone(&g)));
        q.run_all();
        let w =
            g.1.lock()
                .expect("test lock poisoned")
                .clone()
                .expect("waker");
        let before = q.scheduled();
        for _ in 0..10 {
            w.wake_by_ref();
        }
        assert_eq!(q.scheduled(), before + 1);
        g.0.store(true, Ordering::SeqCst);
        q.run_all();
        w.wake_by_ref();
        assert_eq!(
            q.scheduled(),
            before + 1,
            "wake after completion is a no-op"
        );
    }

    /// Self-waking task yields to the queue once the budget is spent.
    #[test]
    fn budget_yields_self_waking_task() {
        let q = Queue::with_budget(3);
        let polls = Arc::new(AtomicUsize::new(0));
        let p = Arc::clone(&polls);
        let mut h = q.spawn(std::future::poll_fn(move |cx| {
            if p.fetch_add(1, Ordering::SeqCst) == 9 {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        }));
        // 10 polls at 3 per run → 4 runs.
        assert_eq!(q.run_all(), 4);
        assert_eq!(poll_now(&mut h), Poll::Ready(()));
    }

    /// Scheduler that hands off through the LIFO slot like a runtime `Handle`.
    #[derive(Clone)]
    struct Lifo(Queue);

    impl Schedule for Lifo {
        fn schedule(&self, task: Runnable) {
            if let Some(t) = offer(task, Arc::as_ptr(&self.0.0).cast()) {
                self.0.schedule(t);
            }
        }
        fn requeue(&self, task: Runnable) {
            self.0.schedule(task);
        }
    }

    /// A pool that lends no stand-ins.
    struct Pool;
    impl WorkerPool for Pool {
        fn block(&self) {}
        fn unblock(&self) {}
    }

    type Link = Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Each link spawns the next onto `q`, `left` more times.
    fn link(q: Lifo, left: u32, ran: Arc<AtomicUsize>) -> Link {
        Box::pin(async move {
            ran.fetch_add(1, Ordering::SeqCst);
            if left > 0 {
                let (r, _detached) = new(link(q.clone(), left - 1, ran), q.clone());
                q.schedule(r);
            }
        })
    }

    /// A turn runs slot handoffs inline, up to its budget, then requeues the rest.
    #[test]
    fn turn_runs_handoffs_then_requeues() {
        let q = Lifo(Queue::with_budget(1));
        let ran = Arc::new(AtomicUsize::new(0));
        let total = TURN_BUDGET + 10;
        let (r, _h) = new(link(q.clone(), total - 1, Arc::clone(&ran)), q.clone());
        assert_eq!(q.0.scheduled(), 0);
        run_turn(r, &Pool);
        assert_eq!(
            ran.load(Ordering::SeqCst),
            TURN_BUDGET as usize,
            "inline handoffs"
        );
        assert_eq!(q.0.scheduled(), 1, "leftover requeued");
        q.0.run_all();
        assert_eq!(
            ran.load(Ordering::SeqCst),
            total as usize,
            "rest ran from the queue"
        );
    }

    /// A scheduler panic inside a turn (here: re-queueing a task that spent
    /// its budget) still closes the turn: no dangling pool pointer in `POOL`,
    /// slot off, a slotted task handed back.
    #[test]
    fn turn_cleans_up_on_unwind() {
        #[derive(Clone)]
        struct Boom(Lifo);
        impl Schedule for Boom {
            fn schedule(&self, task: Runnable) {
                self.0.schedule(task);
            }
            fn requeue(&self, _task: Runnable) {
                panic!("requeue failed (expected by this test)");
            }
        }
        let q = Lifo(Queue::with_budget(1));
        let boom = Boom(q.clone());
        let ran = Arc::new(AtomicUsize::new(0));
        // Fills the slot, then self-wakes and spends its budget: `requeue` panics.
        let fut = {
            let (q, ran) = (q.clone(), Arc::clone(&ran));
            let mut child = Some(link(q.clone(), 0, ran));
            std::future::poll_fn(move |cx| {
                if let Some(c) = child.take() {
                    let (r, _detached) = new(c, q.clone());
                    q.schedule(r);
                }
                cx.waker().wake_by_ref();
                Poll::<()>::Pending
            })
        };
        let (r, _h) = new(fut, boom);
        let res = panic::catch_unwind(AssertUnwindSafe(|| run_turn(r, &Pool)));
        assert!(res.is_err(), "scheduler panic propagates");
        assert!(POOL.get().is_none(), "pool pointer cleared");
        assert!(matches!(SLOT.get(), Slot::Off), "slot off");
        assert_eq!(q.0.scheduled(), 1, "slotted task handed back");
        q.0.run_all();
        assert_eq!(ran.load(Ordering::SeqCst), 1, "and it still runs");
    }

    /// A panicking output destructor in `JoinHandle::drop` still releases the
    /// handle's task reference.
    #[test]
    fn join_drop_releases_on_output_panic() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("output destructor panicked (expected by this test)");
            }
        }
        let q = Queue::with_budget(1);
        let h = q.spawn(async { PanicOnDrop });
        q.run_all();
        assert!(h.is_finished());
        assert!(panic::catch_unwind(AssertUnwindSafe(|| drop(h))).is_err());
        assert_eq!(
            Arc::strong_count(&q.0),
            1,
            "task freed (its scheduler dropped)"
        );
    }

    /// Dropping a handle that registered a waker, while its task is still
    /// pending, releases that waker at once (not when the task ends).
    #[test]
    fn detached_join_releases_its_waker() {
        struct Count;
        #[expect(clippy::manual_noop_waker, reason = "its strong count is the point")]
        impl Wake for Count {
            fn wake(self: Arc<Self>) {}
        }
        let q = Queue::with_budget(1);
        let g = gate();
        let mut h = q.spawn(Gate(Arc::clone(&g)));
        q.run_all();
        let joiner = Arc::new(Count);
        let w = Waker::from(Arc::clone(&joiner));
        assert!(
            Pin::new(&mut h)
                .poll(&mut Context::from_waker(&w))
                .is_pending()
        );
        drop(w);
        assert_eq!(Arc::strong_count(&joiner), 2, "the task holds the waker");
        drop(h);
        assert_eq!(Arc::strong_count(&joiner), 1, "released with the handle");
        open(&g);
        q.run_all();
    }

    /// A panic whose payload panics again when dropped stays contained.
    #[test]
    #[cfg_attr(miri, ignore = "leaks the second payload, by design")]
    fn contain_survives_a_panicking_payload() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                panic!("payload destructor panicked (expected by this test)");
            }
        }
        assert!(contain(|| panic::panic_any(Bomb)).is_none(), "contained");
    }

    /// A panicking task resolves its `JoinHandle` by resuming the panic.
    #[test]
    fn panic_propagates_to_join() {
        let q = Queue::with_budget(4);
        let mut h = q.spawn(async { panic!("boom") });
        q.run_all();
        assert!(h.is_finished());
        let err = panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).unwrap_err();
        assert_eq!(err.downcast_ref::<&str>(), Some(&"boom"));
    }

    /// A dropped (never run) task resolves as cancelled, not hang.
    #[test]
    fn dropped_runnable_cancels() {
        let (r, mut h) = new(async { 1 }, Queue::with_budget(1));
        drop(r);
        assert!(h.is_finished());
        assert!(panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err());
    }

    #[test]
    fn poll_after_ready_panics() {
        let q = Queue::with_budget(4);
        let mut h = q.spawn(async { 1 });
        q.run_all();
        assert_eq!(poll_now(&mut h), Poll::Ready(1));
        assert!(panic::catch_unwind(AssertUnwindSafe(|| poll_now(&mut h))).is_err());
    }

    /// Detached output is dropped by whoever finishes last; nothing leaks.
    #[test]
    fn detached_output_dropped() {
        let q = Queue::with_budget(1);
        let out = Arc::new(());
        let o = Arc::clone(&out);
        drop(q.spawn(async move { o }));
        q.run_all();
        assert_eq!(Arc::strong_count(&out), 1, "output dropped on completion");
        let o = Arc::clone(&out);
        let h = q.spawn(async move { o });
        q.run_all();
        drop(h);
        assert_eq!(Arc::strong_count(&out), 1, "output dropped with the handle");
    }
}
