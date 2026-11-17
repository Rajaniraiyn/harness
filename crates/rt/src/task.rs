//! Task handles and waker plumbing for [`crate::block_on`] / spawn.
//!
//! Poll ownership is an explicit phase machine (`Idle` / `Polling` / `Notified`)
//! so `Future::poll` never runs under the future mutex — wake during poll is
//! coalesced and re-driven without holding locks across user code.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use crate::park::Park;
use crate::util::lock;

/// Output of a spawned task.
pub struct JoinHandle<T> {
    inner: Arc<JoinInner<T>>,
}

struct JoinInner<T> {
    state: Mutex<JoinState<T>>,
}

struct JoinState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

impl<T> JoinHandle<T> {
    pub(crate) fn pending() -> (Self, JoinSender<T>) {
        let inner = Arc::new(JoinInner {
            state: Mutex::new(JoinState {
                result: None,
                waker: None,
            }),
        });
        (
            Self {
                inner: Arc::clone(&inner),
            },
            JoinSender { inner },
        )
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut g = lock(&self.inner.state);
        if let Some(v) = g.result.take() {
            return Poll::Ready(v);
        }
        g.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

pub(crate) struct JoinSender<T> {
    inner: Arc<JoinInner<T>>,
}

impl<T> JoinSender<T> {
    pub(crate) fn complete(self, value: T) {
        let mut g = lock(&self.inner.state);
        g.result = Some(value);
        if let Some(w) = g.waker.take() {
            drop(g);
            w.wake();
        }
    }
}

/// Shared spawn helper: poll a future with cooperative budget, schedule via `schedule`.
pub(crate) fn spawn_with<F, S>(future: F, budget: u32, schedule: S) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Fn(Box<dyn FnOnce() + Send>) + Send + Sync + 'static,
{
    let (handle, sender) = JoinHandle::pending();
    let state = Arc::new(TaskCell {
        future: Mutex::new(Some(Box::pin(future))),
        sender: Mutex::new(Some(sender)),
        schedule: Arc::new(schedule),
        budget: budget.max(1),
        phase: AtomicU8::new(Phase::Idle as u8),
    });
    let task = Arc::clone(&state);
    (state.schedule)(Box::new(move || run_task(task)));
    handle
}

#[repr(u8)]
enum Phase {
    Idle = 0,
    Polling = 1,
    /// Woken while [`Phase::Polling`]; poller must re-enter after releasing the future.
    Notified = 2,
}

type ScheduleFn = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

struct TaskCell<F: Future> {
    future: Mutex<Option<Pin<Box<F>>>>,
    sender: Mutex<Option<JoinSender<F::Output>>>,
    schedule: ScheduleFn,
    budget: u32,
    phase: AtomicU8,
}

#[allow(clippy::needless_pass_by_value)] // task owns its Arc clone for the poll loop
fn run_task<F>(state: Arc<TaskCell<F>>)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let waker = Waker::from(Arc::clone(&state));
    let mut cx = Context::from_waker(&waker);
    let mut budget = state.budget;

    loop {
        // Exclusive poller: Idle → Polling. Duplicate schedules are no-ops.
        if state
            .phase
            .compare_exchange(
                Phase::Idle as u8,
                Phase::Polling as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }

        let mut fut = {
            let mut slot = lock(&state.future);
            match slot.take() {
                Some(f) => f,
                None => {
                    state.phase.store(Phase::Idle as u8, Ordering::Release);
                    return;
                }
            }
        };

        let poll = fut.as_mut().poll(&mut cx);

        match poll {
            Poll::Ready(out) => {
                *lock(&state.future) = None;
                state.phase.store(Phase::Idle as u8, Ordering::Release);
                if let Some(sender) = lock(&state.sender).take() {
                    sender.complete(out);
                }
                return;
            }
            Poll::Pending => {
                *lock(&state.future) = Some(fut);
                // Publish Idle; if a wake raced to Notified, loop again.
                match state.phase.swap(Phase::Idle as u8, Ordering::AcqRel) {
                    n if n == Phase::Notified as u8 => {
                        budget = budget.saturating_sub(1);
                        if budget == 0 {
                            let next = Arc::clone(&state);
                            (state.schedule)(Box::new(move || run_task(next)));
                            return;
                        }
                        continue;
                    }
                    _ => {
                        budget = budget.saturating_sub(1);
                        if budget == 0 {
                            let next = Arc::clone(&state);
                            (state.schedule)(Box::new(move || run_task(next)));
                        }
                        return;
                    }
                }
            }
        }
    }
}

/// Whether a wake on `phase` should schedule a new poller (`true`) or only mark.
#[inline]
fn wake_should_schedule(phase: &AtomicU8) -> bool {
    match phase.compare_exchange(
        Phase::Polling as u8,
        Phase::Notified as u8,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => false,
        Err(prev) if prev == Phase::Notified as u8 => false,
        Err(_) => true,
    }
}

impl<F> Wake for TaskCell<F>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn wake(self: Arc<Self>) {
        if wake_should_schedule(&self.phase) {
            let task = Arc::clone(&self);
            (self.schedule)(Box::new(move || run_task(task)));
        }
    }
}

/// Waker that unparks an OS [`Park`].
pub(crate) struct ParkWaker<P: Park + ?Sized> {
    park: Arc<P>,
}

impl<P: Park + ?Sized + 'static> ParkWaker<P> {
    pub fn waker(park: Arc<P>) -> Waker {
        Waker::from(Arc::new(Self { park }))
    }
}

impl<P: Park + ?Sized + 'static> Wake for ParkWaker<P> {
    fn wake(self: Arc<Self>) {
        self.park.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.park.unpark();
    }
}

type LocalFuture = Pin<Box<dyn Future<Output = ()> + 'static>>;

struct LocalState {
    queue: RefCell<VecDeque<LocalFuture>>,
}

thread_local! {
    static LOCAL: RefCell<Option<Rc<LocalState>>> = const { RefCell::new(None) };
}

/// Runs `!Send` tasks on the current thread.
pub struct LocalSet {
    state: Rc<LocalState>,
    _not_send: PhantomData<*const ()>,
}

impl LocalSet {
    pub fn new() -> Self {
        Self {
            state: Rc::new(LocalState {
                queue: RefCell::new(VecDeque::new()),
            }),
            _not_send: PhantomData,
        }
    }

    /// Spawn a `!Send` future onto this set (or the active enter guard).
    pub fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (handle, sender) = JoinHandle::pending();
        let task: LocalFuture = Box::pin(async move {
            sender.complete(future.await);
        });
        LOCAL.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                state.queue.borrow_mut().push_back(task);
            } else {
                panic!("rt::spawn_local called outside LocalSet::block_on / enter");
            }
        });
        handle
    }

    /// Enter this set for the duration of `f` (enables [`spawn_local`]).
    pub fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        LOCAL.with(|slot| {
            let prev = slot.replace(Some(Rc::clone(&self.state)));
            let out = f();
            *slot.borrow_mut() = prev;
            out
        })
    }

    /// Drive `future` to completion, interleaving local tasks.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.enter(|| {
            let mut future = std::pin::pin!(future);
            let park = Arc::new(crate::platform::OsPark::new());
            let waker = ParkWaker::waker(Arc::clone(&park));
            let mut cx = Context::from_waker(&waker);
            loop {
                self.drain(&mut cx);
                match future.as_mut().poll(&mut cx) {
                    Poll::Ready(out) => {
                        self.drain(&mut cx);
                        return out;
                    }
                    Poll::Pending => {
                        if self.drain(&mut cx) {
                            continue;
                        }
                        park.park();
                    }
                }
            }
        })
    }

    /// Poll queued local tasks once; returns true if any task completed.
    fn drain(&self, cx: &mut Context<'_>) -> bool {
        let mut progress = false;
        loop {
            let task = self.state.queue.borrow_mut().pop_front();
            let Some(mut task) = task else {
                break;
            };
            match task.as_mut().poll(cx) {
                Poll::Ready(()) => progress = true,
                Poll::Pending => {
                    self.state.queue.borrow_mut().push_back(task);
                    break;
                }
            }
        }
        progress
    }
}

impl Default for LocalSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::*;

    #[cfg(test)]
    pub fn join_complete_wakes() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomOrd};

        struct FlagWake(Arc<AtomicBool>);
        impl Wake for FlagWake {
            fn wake(self: Arc<Self>) {
                self.0.store(true, AtomOrd::SeqCst);
            }
        }

        let (mut handle, sender) = JoinHandle::<u32>::pending();
        let woke = Arc::new(AtomicBool::new(false));
        let waker = Waker::from(Arc::new(FlagWake(Arc::clone(&woke))));
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut handle).poll(&mut cx).is_pending());
        sender.complete(42);
        assert!(woke.load(AtomOrd::SeqCst));
        assert!(Pin::new(&mut handle).poll(&mut cx) == Poll::Ready(42));
    }

    #[cfg(test)]
    pub fn spawn_with_phase_machine() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomOrd};

        let runs = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&runs);
        let schedule = move |job: Box<dyn FnOnce() + Send>| {
            r.fetch_add(1, AtomOrd::SeqCst);
            job();
        };
        let mut handle = spawn_with(async { 3 + 4 }, 8, schedule);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut handle).poll(&mut cx) == Poll::Ready(7));
        assert!(runs.load(AtomOrd::SeqCst) >= 1);
    }

    pub fn wake_schedule_matrix() {
        // Idle → schedule; Polling → mark only; Notified → no-op.
        let idle = AtomicU8::new(Phase::Idle as u8);
        assert!(wake_should_schedule(&idle));
        assert!(idle.load(Ordering::Acquire) == Phase::Idle as u8);

        let polling = AtomicU8::new(Phase::Polling as u8);
        assert!(!wake_should_schedule(&polling));
        assert!(polling.load(Ordering::Acquire) == Phase::Notified as u8);

        let notified = AtomicU8::new(Phase::Notified as u8);
        assert!(!wake_should_schedule(&notified));
        assert!(notified.load(Ordering::Acquire) == Phase::Notified as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::checks;

    #[test]
    fn join_complete_wakes() {
        checks::join_complete_wakes();
    }

    #[test]
    fn spawn_with_phase_machine() {
        checks::spawn_with_phase_machine();
    }

    #[test]
    fn wake_schedule_matrix() {
        checks::wake_schedule_matrix();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn wake_schedule_matrix() {
        super::checks::wake_schedule_matrix();
    }
}
