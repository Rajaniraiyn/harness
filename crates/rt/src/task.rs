//! Tasks, join handles, and the `!Send` [`LocalSet`].
//!
//! A task is one allocation (`Arc<Cell>`): header (state word, join waker,
//! vtable) + scheduler + future / output. The `Arc` is the waker, the queue
//! entry ([`Runnable`], a thin header pointer) and the [`JoinHandle`] target,
//! so neither waking nor joining allocates. Poll ownership is a phase machine:
//!
//! `IDLE → SCHEDULED → RUNNING ⇄ NOTIFIED → … → COMPLETE`
//!
//! Only the thread that moves `SCHEDULED → RUNNING` touches the future. Wakes
//! while `SCHEDULED`/`NOTIFIED`/`COMPLETE` are no-ops, so N wakes queue at most
//! one job. The `JOIN` bit says a `JoinHandle` is alive: whichever of
//! completion / handle drop happens second owns (drops) the output.
//!
//! Worker turns: a backend runs each async-lane job with [`run_turn`]. While a
//! turn is active, a task woken or spawned onto the same runtime goes into the
//! thread's LIFO slot ([`offer`]) and runs right after the current poll — no
//! OS queue round trip for spawn→join or ping-pong handoffs. The slot holds one
//! task (a newer offer pushes the older one to the OS queue, so fan-out still
//! scales across the pool), a turn runs at most [`TURN_BUDGET`] slot tasks
//! before handing the rest back, and a worker that parks hands its slot back
//! first ([`ThreadWaker::wait`]) and tells its pool ([`WorkerPool`]), which
//! may start a stand-in so a task blocking on its own child cannot deadlock.
//!
//! Cancellation: [`JoinHandle::abort`] sets the `ABORT` bit and wakes the
//! task through its own scheduler, so the future always drops where it is
//! polled (a `LocalSet` task on its thread); the next claim or re-poll sees
//! the bit and completes the task as cancelled. Free unless used.

use std::any::Any;
use std::cell::{self, RefCell, UnsafeCell};
use std::collections::VecDeque;
#[cfg(target_vendor = "apple")]
use std::ffi::c_void;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::mem::{self, ManuallyDrop};
use std::panic::{self, AssertUnwindSafe};
use std::pin::{Pin, pin};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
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

    #[inline]
    pub(super) const fn phase(s: u32) -> u32 {
        s & PHASE
    }

    #[inline]
    const fn with(s: u32, phase: u32) -> u32 {
        (s & !PHASE) | phase
    }

    /// Wake: `IDLE → SCHEDULED` (caller must queue) or `RUNNING → NOTIFIED`.
    pub(super) const fn wake(s: u32) -> Option<u32> {
        match phase(s) {
            IDLE => Some(with(s, SCHEDULED)),
            RUNNING => Some(with(s, NOTIFIED)),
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

    /// After a `Pending` poll with budget left: `RUNNING → IDLE`, `NOTIFIED → RUNNING` (re-poll).
    pub(super) const fn pending(s: u32) -> u32 {
        match phase(s) {
            NOTIFIED => with(s, RUNNING),
            _ => with(s, IDLE),
        }
    }

    /// After a `Pending` poll with the budget spent: `RUNNING → IDLE`, `NOTIFIED → SCHEDULED` (re-queue).
    pub(super) const fn pending_spent(s: u32) -> u32 {
        match phase(s) {
            NOTIFIED => with(s, SCHEDULED),
            _ => with(s, IDLE),
        }
    }

    pub(super) const fn complete(s: u32) -> u32 {
        with(s, COMPLETE)
    }
}

use state::{ABORT, COMPLETE, JOIN, RUNNING, SCHEDULED, phase};

/// Run `f`, an OS callback body or a waker call inside one: a panic stops
/// here instead of unwinding into the OS (a non-unwinding ABI) or killing the
/// shared thread that delivers every other notification. The panic hook has
/// already reported it, and there is no caller to hand it to. Costs nothing
/// unless something panics (release builds abort on panic anyway).
#[inline]
pub(crate) fn contain(f: impl FnOnce()) {
    let _ = panic::catch_unwind(AssertUnwindSafe(f));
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

    /// Runtime exposed as [`Handle::try_current`] while polling.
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
// concurrently. Cells are only built by `spawn` (future and output `Send`) or
// by `LocalSet` (future polled, cancelled and dropped only on its owner
// thread; the output is only read by the JoinHandle, which is `Send` iff the
// output is).
unsafe impl<F: Future, S: Send> Send for Cell<F, S> {}
// SAFETY: as above.
unsafe impl<F: Future, S: Sync> Sync for Cell<F, S> {}

impl<F: Future + 'static, S: Schedule> Cell<F, S> {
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
        contain(|| {
            // SAFETY: the stage stays at this address. `set` drops its pinned
            // future in place before replacing the variant.
            unsafe { Pin::new_unchecked(&mut *stage) }.set(Stage::Taken);
        });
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
                            Some(if budget > 0 {
                                state::pending(s)
                            } else {
                                state::pending_spent(s)
                            })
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

impl<F: Future + 'static, S: Schedule> Wake for Cell<F, S> {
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
/// `.await` yields the task's output. If the task panicked, the panic is
/// resumed in the awaiting task; if it was cancelled (its runtime shut down),
/// awaiting panics. Polling again after `Ready` panics.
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
    /// scheduler, so by a worker or the owning `LocalSet` thread, after any
    /// poll in progress returns. Cancelling a task of a dropped runtime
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
        if !self.is_finished() {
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
        let out = if phase(prev) == COMPLETE {
            self.take()
        } else {
            None
        };
        // SAFETY: releases our reference. First, so a panicking output
        // destructor cannot skip it (the output is ours now).
        unsafe { (self.header().vtable.drop_ref)(self.raw) };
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

fn join_handle<F: Future + 'static, S: Schedule>(cell: &Arc<Cell<F, S>>) -> JoinHandle<F::Output> {
    JoinHandle {
        raw: Cell::raw(Arc::clone(cell)),
        _out: PhantomData,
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
    let join = join_handle(&cell);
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
    /// The pool running this thread's turn, if it lends stand-ins.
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
pub(crate) fn run_turn(task: Runnable, pool: Option<&dyn WorkerPool>) {
    crate::time::defer_disarm(|| turn(task, pool));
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

fn turn(task: Runnable, pool: Option<&dyn WorkerPool>) {
    // Erased to 'static for the TLS slot; cleared (by `EndTurn`, even on
    // unwind) before `pool`'s borrow ends.
    let pool = pool.map(|p| {
        // SAFETY: only the lifetime changes; read only during this turn.
        NonNull::from(unsafe { mem::transmute::<&dyn WorkerPool, &'static dyn WorkerPool>(p) })
    });
    SLOT.with(|slot| {
        slot.set(Slot::Empty);
        POOL.set(pool);
        let end = EndTurn(slot);
        let mut task = task;
        let mut left = TURN_BUDGET;
        let rest = loop {
            task.run();
            let Some(next) = take_slot(slot) else {
                break None;
            };
            task = next;
            left -= 1;
            if left == 0 {
                break Some(task);
            }
        };
        drop(end);
        if let Some(t) = rest {
            t.requeue();
        }
    });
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

/// This worker is about to block: hand the slot's task back to its scheduler
/// and, inside a turn, tell the pool until the guard drops.
fn block_turn() -> Unblock {
    if let Some(t) = SLOT.with(take_slot) {
        t.requeue();
    }
    let pool = POOL.get();
    if let Some(p) = pool {
        // SAFETY: as in `Unblock::drop`.
        unsafe { p.as_ref() }.block();
    }
    Unblock(pool)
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
// Thread parking waker (`rt::run`, `LocalSet`)
// ---------------------------------------------------------------------------

/// Unparks one thread; `woken` filters spurious unparks and coalesces wakes.
pub(crate) struct ThreadWaker {
    thread: Thread,
    woken: AtomicBool,
}

impl ThreadWaker {
    /// For the calling thread, initially woken.
    pub(crate) fn current() -> Arc<Self> {
        Arc::new(Self {
            thread: thread::current(),
            woken: AtomicBool::new(true),
        })
    }

    /// Consume a pending wake.
    pub(crate) fn take(&self) -> bool {
        self.woken.swap(false, Ordering::Acquire)
    }

    /// Park until woken (owner thread only). Inside a worker turn, first hands
    /// the LIFO slot back and lets the pool start a stand-in, so a task
    /// blocking on its own child cannot deadlock, even at a ceiling of one.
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

// ---------------------------------------------------------------------------
// LocalSet
// ---------------------------------------------------------------------------

/// Queues of one [`LocalSet`]; shared with wakers on any thread.
struct LocalShared {
    /// Owner-thread wakes: no lock.
    local: RefCell<VecDeque<Runnable>>,
    /// Cross-thread wakes; `true` once the set is gone.
    remote: Mutex<(Vec<Runnable>, bool)>,
    main: Arc<ThreadWaker>,
}

// SAFETY: `local` is only touched on the owner thread (`main.thread`), checked
// in `schedule`, and by `LocalSet` (which is `!Send`).
unsafe impl Sync for LocalShared {}

impl LocalShared {
    fn push(&self, task: Runnable) {
        if thread::current().id() == self.main.thread.id() {
            self.local.borrow_mut().push_back(task);
            return;
        }
        let mut remote = self.remote.lock().expect("rt: local queue lock poisoned");
        if remote.1 {
            // A remote wake that raced the set's drop: the set completed the
            // task before closing (its future is gone), so dropping this
            // reference touches no `!Send` state. Outside the lock.
            drop(remote);
            debug_assert_eq!(
                // SAFETY: we own a reference.
                phase(unsafe { task.0.as_ref() }.state.load(Ordering::Acquire)),
                COMPLETE,
                "rt: task queued on a closed LocalSet"
            );
            drop(task);
            return;
        }
        remote.0.push(task);
        drop(remote);
        self.main.thread.unpark();
    }
}

struct LocalSched(Arc<LocalShared>);

impl Schedule for LocalSched {
    fn schedule(&self, task: Runnable) {
        self.0.push(task);
    }
}

/// Owned reference to a local task (the set's registry).
struct TaskRef(NonNull<Header>);

impl TaskRef {
    fn header(&self) -> &Header {
        // SAFETY: we hold a reference.
        unsafe { self.0.as_ref() }
    }

    fn is_complete(&self) -> bool {
        phase(self.header().state.load(Ordering::Acquire)) == COMPLETE
    }

    fn cancel(&self) {
        // SAFETY: we hold a reference; called on the owner thread outside any poll.
        unsafe { (self.header().vtable.cancel)(self.0) };
    }
}

impl Drop for TaskRef {
    fn drop(&mut self) {
        // SAFETY: releases our reference.
        unsafe { (self.header().vtable.drop_ref)(self.0) };
    }
}

struct LocalInner {
    shared: Arc<LocalShared>,
    /// Every local task, so the set can drop unfinished futures on its own thread.
    tasks: RefCell<Vec<TaskRef>>,
}

impl LocalInner {
    fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let cell = Cell::alloc(future, LocalSched(Arc::clone(&self.shared)));
        let join = join_handle(&cell);
        let mut tasks = self.tasks.borrow_mut();
        if tasks.len() == tasks.capacity() {
            tasks.retain(|t| !t.is_complete());
        }
        tasks.push(TaskRef(Cell::raw(Arc::clone(&cell))));
        drop(tasks);
        self.shared.push(Runnable(Cell::raw(cell)));
        join
    }

    fn pop(&self) -> Option<Runnable> {
        let next = self.shared.local.borrow_mut().pop_front();
        next.or_else(|| {
            let mut remote = self
                .shared
                .remote
                .lock()
                .expect("rt: local queue lock poisoned");
            let mut local = self.shared.local.borrow_mut();
            local.extend(remote.0.drain(..));
            local.pop_front()
        })
    }
}

impl Drop for LocalInner {
    fn drop(&mut self) {
        // Complete every task here first, so no wake can queue it afterwards.
        for t in self.tasks.get_mut().iter() {
            t.cancel();
        }
        let remote = {
            let mut g = self
                .shared
                .remote
                .lock()
                .expect("rt: local queue lock poisoned");
            g.1 = true;
            mem::take(&mut g.0)
        };
        drop(remote);
        let local = mem::take(&mut *self.shared.local.borrow_mut());
        drop(local);
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Rc<LocalInner>>> = const { RefCell::new(None) };
}

/// Runs `!Send` tasks on the current thread.
///
/// Dropping the set cancels its unfinished tasks (their futures drop here).
pub struct LocalSet {
    inner: Rc<LocalInner>,
}

struct LocalEnter(Option<Rc<LocalInner>>);

impl Drop for LocalEnter {
    fn drop(&mut self) {
        let prev = self.0.take();
        LOCAL.with(|slot| *slot.borrow_mut() = prev);
    }
}

impl LocalSet {
    /// Empty set owned by the calling thread.
    pub fn new() -> Self {
        Self {
            inner: Rc::new(LocalInner {
                shared: Arc::new(LocalShared {
                    local: RefCell::new(VecDeque::new()),
                    remote: Mutex::new((Vec::new(), false)),
                    main: ThreadWaker::current(),
                }),
                tasks: RefCell::new(Vec::new()),
            }),
        }
    }

    /// Spawn a `!Send` future onto this set; it runs inside [`block_on`](Self::block_on).
    pub fn spawn_local<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.inner.spawn(future)
    }

    fn enter_guard(&self) -> LocalEnter {
        LocalEnter(LOCAL.with(|slot| slot.replace(Some(Rc::clone(&self.inner)))))
    }

    /// Make this set the target of [`crate::spawn_local`] for the duration of `f`.
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.enter_guard();
        f()
    }

    /// Drive `future` to completion on this thread, interleaving local tasks.
    ///
    /// Local tasks still pending when `future` completes stay in the set.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _guard = self.enter_guard();
        let mut future = pin!(future);
        let main = &self.inner.shared.main;
        let waker = Waker::from(Arc::clone(main));
        let mut cx = Context::from_waker(&waker);
        main.woken.store(true, Ordering::Relaxed);
        loop {
            if main.take()
                && let Poll::Ready(out) = future.as_mut().poll(&mut cx)
            {
                return out;
            }
            let mut ran = false;
            while let Some(task) = self.inner.pop() {
                task.run();
                ran = true;
                if main.woken.load(Ordering::Relaxed) {
                    break;
                }
            }
            if !ran && !main.woken.load(Ordering::Acquire) {
                let _unblock = block_turn();
                thread::park();
            }
        }
    }
}

impl Default for LocalSet {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LocalSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalSet")
            .field("tasks", &self.inner.tasks.borrow().len())
            .finish()
    }
}

/// [`LocalSet::spawn_local`] on the set entered on this thread.
pub(crate) fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    LOCAL.with(|slot| {
        let inner = slot.borrow().clone();
        inner
            .expect("rt::spawn_local called outside LocalSet::block_on / enter")
            .spawn(future)
    })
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
                if let Some(n) = n {
                    // Only IDLE needs a queue push, and it yields SCHEDULED.
                    assert!(
                        (phase(s) == IDLE) == (phase(n) == SCHEDULED),
                        "wake schedules iff idle"
                    );
                } else {
                    assert!(
                        matches!(phase(s), SCHEDULED | NOTIFIED | COMPLETE),
                        "wake no-op"
                    );
                }
                n.unwrap_or(s)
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
                let n = if op == 3 {
                    pending(s)
                } else {
                    pending_spent(s)
                };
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
    use std::sync::atomic::AtomicUsize;

    #[test]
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
            polled_at: cell::Cell<*const Self>,
            dropped_in_place: Rc<cell::Cell<bool>>,
            panic_in_drop: bool,
            _pinned: std::marker::PhantomPinned,
        }

        impl Future for Address {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                self.polled_at.set(std::ptr::from_ref(&*self));
                Poll::Ready(())
            }
        }

        impl Drop for Address {
            fn drop(&mut self) {
                self.dropped_in_place
                    .set(std::ptr::eq(self.polled_at.get(), std::ptr::from_ref(self)));
                assert!(!self.panic_in_drop, "future destructor panicked");
            }
        }

        let local = LocalSet::new();
        for panic_in_drop in [false, true] {
            let dropped_in_place = Rc::new(cell::Cell::new(false));
            let join = local.spawn_local(Address {
                polled_at: cell::Cell::new(std::ptr::null()),
                dropped_in_place: Rc::clone(&dropped_in_place),
                panic_in_drop,
                _pinned: std::marker::PhantomPinned,
            });
            local.block_on(join);
            assert!(dropped_in_place.get());
        }
    }

    #[test]
    fn join_wakes_on_complete() {
        let q = Queue::with_budget(1);
        let g = gate();
        let mut h = q.spawn(Gate(Arc::clone(&g)));
        q.run_all();
        let me = ThreadWaker::current();
        me.take();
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
        run_turn(r, None);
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
        struct Pool;
        impl WorkerPool for Pool {
            fn block(&self) {}
            fn unblock(&self) {}
        }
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
        let pool = Pool;
        let res = panic::catch_unwind(AssertUnwindSafe(|| run_turn(r, Some(&pool))));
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

    /// A remote wake that loses the race with the set's drop finds the queue
    /// closed: its (completed) task is freed, not leaked.
    #[test]
    fn late_remote_wake_after_set_drop_frees_task() {
        let set = LocalSet::new();
        let g = gate();
        let h = set.spawn_local(Gate(Arc::clone(&g)));
        set.block_on(yield_now());
        let shared = Arc::clone(&set.inner.shared);
        let alive = Arc::downgrade(&shared);
        let ptr = set.inner.tasks.borrow()[0].0;
        // The remote waker's half of the race: IDLE → SCHEDULED, then (after
        // the drop below) the push.
        let header = || {
            // SAFETY: `h` holds a reference.
            unsafe { ptr.as_ref() }
        };
        let s = header().state.load(Ordering::Acquire);
        let woke = state::wake(s).expect("idle");
        header()
            .state
            .compare_exchange(s, woke, Ordering::AcqRel, Ordering::Acquire)
            .expect("no concurrent change");
        // SAFETY: the queued reference the wake would have created.
        unsafe { Arc::increment_strong_count(ptr.as_ptr().cast::<Cell<Gate, LocalSched>>()) };
        let task = Runnable(ptr);
        drop(set);
        assert!(h.is_finished(), "completed by the drop");
        thread::spawn(move || shared.push(task))
            .join()
            .expect("remote push");
        drop((h, g));
        // The task's scheduler holds the set's queues: freed with the task.
        assert!(alive.upgrade().is_none(), "task leaked");
    }

    /// `abort` from another thread cancels a `!Send` local task on the set's
    /// own thread (its future never drops elsewhere).
    #[test]
    fn local_abort_drops_on_owner_thread() {
        struct OnOwner(thread::ThreadId, PhantomData<Rc<()>>);
        impl Drop for OnOwner {
            fn drop(&mut self) {
                assert_eq!(thread::current().id(), self.0, "dropped off its thread");
            }
        }
        let set = LocalSet::new();
        let guard = OnOwner(thread::current().id(), PhantomData);
        let h = set.spawn_local(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        set.block_on(yield_now());
        let h = thread::spawn(move || {
            h.abort();
            h
        })
        .join()
        .expect("aborter");
        set.block_on(async {
            while !h.is_finished() {
                yield_now().await;
            }
        });
        let joined = panic::catch_unwind(AssertUnwindSafe(|| set.block_on(h)));
        assert!(joined.is_err(), "cancelled");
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

    /// ≥3 pending local tasks woken in any order (from another thread) all make progress.
    #[test]
    fn local_set_many_pending_tasks() {
        let set = LocalSet::new();
        let gates: Vec<_> = (0..4).map(|_| gate()).collect();
        let handles: Vec<_> = gates
            .iter()
            .map(|g| set.spawn_local(Gate(Arc::clone(g))))
            .collect();
        let out = set.block_on(async move {
            yield_now().await;
            let t = thread::spawn(move || gates.iter().rev().for_each(open));
            let mut sum = 0;
            for h in handles {
                h.await;
                sum += 1;
            }
            t.join().expect("opener");
            sum
        });
        assert_eq!(out, 4);
    }

    #[test]
    fn local_spawn_nested_and_not_send() {
        let set = LocalSet::new();
        let v = set.block_on(async {
            let rc = Rc::new(5);
            let rc2 = Rc::clone(&rc);
            crate::spawn_local(async move { *rc2 + 1 }).await + *rc
        });
        assert_eq!(v, 11);
    }

    #[test]
    fn local_set_drop_cancels_pending() {
        let set = LocalSet::new();
        let g = gate();
        let h = set.spawn_local(Gate(Arc::clone(&g)));
        set.block_on(yield_now());
        drop(set);
        assert!(h.is_finished());
        // A late wake from the parked future's waker is a no-op.
        open(&g);
    }

    #[test]
    fn local_enter_restores_on_panic() {
        let set = LocalSet::new();
        let r = panic::catch_unwind(AssertUnwindSafe(|| set.enter(|| panic!("x"))));
        assert!(r.is_err());
        assert!(LOCAL.with(|l| l.borrow().is_none()));
    }

    pub(super) async fn yield_now() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }
}
