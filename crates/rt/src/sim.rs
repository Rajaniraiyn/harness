//! Deterministic simulation backend (cargo feature `sim`).
//!
//! [`Sim::block_on`] runs a future and every task it spawns on **one
//! thread**, on a virtual clock that starts at zero:
//!
//! - Among runnable tasks the next one is picked by the seeded RNG
//!   ([`Policy::Random`], the default) or in wake order ([`Policy::Fifo`]).
//!   Every pending poll goes back through this choice (no poll budget), so
//!   seeds explore interleavings at every await point.
//! - When nothing is runnable the clock jumps to the earliest timer; timers
//!   due at the same instant fire in the order they were armed.
//! - When nothing is runnable and no timer is armed the run is deadlocked:
//!   `block_on` panics listing the live tasks (a DST failure, not a hang).
//! - Livelocks (tasks waking each other while virtual time stands still)
//!   panic too, once [`Sim::step_limit`] polls pass at one instant, naming
//!   the most-polled tasks; [`Sim::poll_limit`] caps a whole run and
//!   [`Sim::queue_limit`] the run queue length.
//! - Same seed ⇒ same poll order, byte for byte; [`Sim::trace`] records
//!   `(time, task, event)` and a running hash for determinism checks.
//!
//! Inside `block_on`, [`crate::now`], [`crate::sleep`], [`crate::timeout`],
//! [`crate::spawn`], [`crate::spawn_blocking`] (the closure runs as a task)
//! and [`crate::random_u64`] go to the simulation; [`crate::Registration`]
//! and `HandleWait` fail with `Unsupported` (simulated worlds use channels);
//! [`crate::os_callback`] just calls its closure; [`crate::run`] panics.
//! Waking a simulated task from another thread is a bug and panics.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Write as _};
use std::future::Future;
use std::panic::{self, AssertUnwindSafe, Location};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, ThreadId};
use std::time::Duration;

use crate::clock::Instant;
use crate::task::{self, JoinHandle, Runnable, Schedule};

/// How the next task is picked among the runnable ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Policy {
    /// Seeded uniform choice: different seeds explore different orders.
    #[default]
    Random,
    /// Wake order (first woken, first polled): one canonical schedule.
    Fifo,
}

/// What happened, in a [`TraceEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Event {
    /// The task spawned the task with this id.
    Spawn(u64),
    /// The task was polled.
    Poll,
    /// The task's future finished (ready, panicked or cancelled).
    Done,
    /// The task's poll panicked.
    Panic,
    /// The clock jumped here and this many timers fired.
    Timers(u64),
    /// A note from [`trace`].
    Note(String),
}

/// One recorded step: when, by which task (0 = the `block_on` future), what.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TraceEvent {
    /// Virtual time of the step.
    pub time: Instant,
    /// The task it concerns (0 = the `block_on` future).
    pub task: u64,
    /// What happened.
    pub event: Event,
}

/// A run's trace: a hash of every step, plus the steps themselves when
/// recording ([`Sim::record`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Trace {
    hash: u64,
    steps: u64,
    events: Vec<TraceEvent>,
}

impl Trace {
    /// FNV-1a over every step so far: equal for equal runs.
    pub fn hash(&self) -> u64 {
        self.hash
    }

    /// How many steps were traced.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// The recorded steps (empty unless [`Sim::record`] was set).
    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    fn push(&mut self, record: bool, time: Instant, task: u64, event: Event) {
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut h = if self.steps == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.hash
        };
        let mut eat = |bytes: &[u8]| {
            for &b in bytes {
                h = (h ^ u64::from(b)).wrapping_mul(PRIME);
            }
        };
        eat(&time.nanos().to_le_bytes());
        eat(&task.to_le_bytes());
        match &event {
            Event::Spawn(c) => {
                eat(&[1]);
                eat(&c.to_le_bytes());
            }
            Event::Poll => eat(&[2]),
            Event::Done => eat(&[3]),
            Event::Panic => eat(&[4]),
            Event::Timers(n) => {
                eat(&[5]);
                eat(&n.to_le_bytes());
            }
            Event::Note(s) => {
                eat(&[6]);
                eat(s.as_bytes());
                eat(&[0]);
            }
        }
        self.hash = h;
        self.steps += 1;
        if record {
            self.events.push(TraceEvent { time, task, event });
        }
    }
}

/// `SplitMix64`: tiny, full-period, and every seed (0 included) is good.
#[derive(Debug, Clone)]
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`), without modulo bias.
    fn below(&mut self, n: u64) -> u64 {
        let zone = u64::MAX - (u64::MAX % n + 1) % n;
        loop {
            let x = self.next();
            if x <= zone {
                return x % n;
            }
        }
    }
}

/// A runnable entry: a task, or the `block_on` future.
enum Ready {
    Task(Runnable),
    Main,
}

struct State {
    now: Instant,
    rng: SplitMix,
    ready: VecDeque<Ready>,
    /// `(deadline, arm order)` → waker.
    timers: BTreeMap<(Instant, u64), Waker>,
    armed: u64,
    next_task: u64,
    /// Tasks whose future is alive, with where they were spawned.
    live: BTreeMap<u64, &'static Location<'static>>,
    /// The task being polled (0 = the `block_on` future).
    current: u64,
    trace: Trace,
    panicked: Vec<u64>,
    limits: Limits,
    /// Polls since the clock last advanced, and in total.
    still: u64,
    total: u64,
    /// Per task polls since the clock last advanced, with the spawn site
    /// (`None` for the `block_on` future).
    stalled: BTreeMap<u64, (u64, Option<&'static Location<'static>>)>,
    /// Longest run queue seen.
    peak_ready: usize,
}

/// Livelock and growth budgets of a run.
#[derive(Clone, Copy)]
struct Limits {
    step: u64,
    polls: Option<u64>,
    queue: usize,
}

/// Default [`Sim::step_limit`]: polls at one virtual instant.
pub const DEFAULT_STEP_LIMIT: u64 = 1_000_000;
/// Default [`Sim::queue_limit`]: runnable entries queued at once.
pub const DEFAULT_QUEUE_LIMIT: usize = 1_000_000;

impl State {
    /// Count one poll of task `id` (spawned at `at`).
    fn count_poll(&mut self, id: u64, at: Option<&'static Location<'static>>) {
        self.stalled.entry(id).or_insert((0, at)).0 += 1;
    }
}

/// The simulation shared by its tasks, timers and wakers.
pub(crate) struct Shared {
    owner: ThreadId,
    policy: Policy,
    record: AtomicBool,
    closed: AtomicBool,
    running: AtomicBool,
    time_limit: Mutex<Option<Instant>>,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// # Panics
    /// Off the simulation's thread: simulated tasks never cross threads.
    fn check_thread(&self, what: &str) {
        assert!(
            thread::current().id() == self.owner,
            "rt::sim: {what} from another thread (simulated tasks live on the simulation thread)"
        );
    }

    pub(crate) fn now(&self) -> Instant {
        self.lock().now
    }

    fn trace(&self, task: Option<u64>, event: Event) {
        let record = self.record.load(Ordering::Relaxed);
        let mut s = self.lock();
        let (now, task) = (s.now, task.unwrap_or(s.current));
        s.trace.push(record, now, task, event);
    }
}

thread_local! {
    /// The simulation whose `block_on` runs on this thread.
    static CURRENT: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

/// The simulation running on this thread, if any.
pub(crate) fn current() -> Option<Arc<Shared>> {
    CURRENT.with_borrow(Clone::clone)
}

/// The simulated clock, inside a simulation.
pub(crate) fn now() -> Option<Instant> {
    CURRENT.with_borrow(|s| s.as_ref().map(|s| s.now()))
}

/// The simulation's random stream, inside a simulation.
pub(crate) fn random() -> Option<u64> {
    CURRENT.with_borrow(|s| s.as_ref().map(|s| s.lock().rng.next()))
}

/// Panic if a blocking entry point (`what`) is called inside a simulation.
pub(crate) fn forbid_blocking(what: &str) {
    assert!(
        CURRENT.with_borrow(Option::is_none),
        "rt::sim: {what} inside Sim::block_on would block the simulated world; `.await` instead"
    );
}

/// The scheduler of one simulated task.
struct SimSched {
    sim: Arc<Shared>,
}

impl Schedule for SimSched {
    fn schedule(&self, task: Runnable) {
        self.sim.check_thread("a simulated task was woken");
        if self.sim.closed.load(Ordering::Acquire) {
            drop(task); // cancels: outside the lock
            return;
        }
        self.sim.lock().ready.push_back(Ready::Task(task));
    }

    fn is_closed(&self) -> bool {
        self.sim.closed.load(Ordering::Acquire)
    }
}

/// A simulated task's future: traces its polls and leaves the live set when
/// it is dropped (finished or cancelled).
struct Tracked<F> {
    future: Pin<Box<F>>,
    id: u64,
    at: &'static Location<'static>,
    sim: Arc<Shared>,
}

impl<F: Future> Future for Tracked<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let id = self.id;
        let prev = {
            let record = self.sim.record.load(Ordering::Relaxed);
            let mut s = self.sim.lock();
            let now = s.now;
            s.trace.push(record, now, id, Event::Poll);
            s.count_poll(id, Some(self.at));
            std::mem::replace(&mut s.current, id)
        };
        let polled = panic::catch_unwind(AssertUnwindSafe(|| self.future.as_mut().poll(cx)));
        self.sim.lock().current = prev;
        match polled {
            Ok(p) => p,
            Err(payload) => {
                self.sim.trace(Some(id), Event::Panic);
                self.sim.lock().panicked.push(id);
                panic::resume_unwind(payload)
            }
        }
    }
}

impl<F> Drop for Tracked<F> {
    fn drop(&mut self) {
        self.sim.trace(Some(self.id), Event::Done);
        self.sim.lock().live.remove(&self.id);
    }
}

/// Spawn `future` as a task of `sim`.
pub(crate) fn spawn<F>(
    sim: &Arc<Shared>,
    future: F,
    at: &'static Location<'static>,
) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let id = {
        let mut s = sim.lock();
        s.next_task += 1;
        let id = s.next_task;
        s.live.insert(id, at);
        id
    };
    sim.trace(None, Event::Spawn(id));
    let tracked = Tracked {
        future: Box::pin(future),
        id,
        at,
        sim: Arc::clone(sim),
    };
    let sched = SimSched {
        sim: Arc::clone(sim),
    };
    let (runnable, join) = task::new(tracked, sched);
    if sim.closed.load(Ordering::Acquire) {
        drop(runnable);
    } else {
        sim.lock().ready.push_back(Ready::Task(runnable));
    }
    join
}

/// A simulated sleep's timer entry (removed on drop).
pub(crate) struct Timer {
    sim: Arc<Shared>,
    key: (Instant, u64),
}

impl Timer {
    /// Arm a timer for `deadline` waking `waker`.
    pub(crate) fn insert(sim: Arc<Shared>, deadline: Instant, waker: &Waker) -> Self {
        let key = {
            let mut s = sim.lock();
            s.armed += 1;
            let key = (deadline, s.armed);
            s.timers.insert(key, waker.clone());
            key
        };
        Self { sim, key }
    }

    /// The simulation this timer belongs to.
    pub(crate) fn sim(&self) -> Arc<Shared> {
        Arc::clone(&self.sim)
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.key.0
    }

    /// Store `waker` in the pending entry; `false` if it already fired.
    pub(crate) fn set_waker(&mut self, waker: &Waker) -> bool {
        let old = {
            let mut s = self.sim.lock();
            match s.timers.get_mut(&self.key) {
                Some(w) if w.will_wake(waker) => None,
                Some(w) => Some(std::mem::replace(w, waker.clone())),
                None => return false,
            }
        };
        drop(old); // outside the lock
        true
    }

    /// Move the entry to `deadline` (a new arm: it fires after the timers
    /// already armed for that instant).
    pub(crate) fn rekey(&mut self, deadline: Instant) {
        let mut s = self.sim.lock();
        if let Some(w) = s.timers.remove(&self.key) {
            s.armed += 1;
            self.key = (deadline, s.armed);
            s.timers.insert(self.key, w);
        } else {
            // Already fired: the next poll re-inserts it.
            self.key.0 = deadline;
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let removed = self.sim.lock().timers.remove(&self.key);
        drop(removed); // outside the lock
    }
}

impl fmt::Debug for Timer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Timer")
            .field("deadline", &self.key.0)
            .finish_non_exhaustive()
    }
}

/// Wakes the `block_on` future.
struct MainWaker {
    sim: Arc<Shared>,
    woken: AtomicBool,
}

impl Wake for MainWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.sim.check_thread("the block_on future was woken");
        if !self.woken.swap(true, Ordering::AcqRel) && !self.sim.closed.load(Ordering::Acquire) {
            self.sim.lock().ready.push_back(Ready::Main);
        }
    }
}

/// A deterministic simulated world: one thread, a seeded scheduler and a
/// virtual clock. See the [module docs](self).
pub struct Sim {
    shared: Arc<Shared>,
    seed: u64,
}

impl Sim {
    /// A simulation seeded with `seed`, [`Policy::Random`], clock at zero.
    /// It belongs to the calling thread.
    pub fn new(seed: u64) -> Self {
        Self {
            shared: Arc::new(Shared {
                owner: thread::current().id(),
                policy: Policy::Random,
                record: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                running: AtomicBool::new(false),
                time_limit: Mutex::new(None),
                state: Mutex::new(State {
                    now: Instant::ORIGIN,
                    rng: SplitMix(seed),
                    ready: VecDeque::new(),
                    timers: BTreeMap::new(),
                    armed: 0,
                    next_task: 0,
                    live: BTreeMap::new(),
                    current: 0,
                    trace: Trace::default(),
                    panicked: Vec::new(),
                    limits: Limits {
                        step: DEFAULT_STEP_LIMIT,
                        polls: None,
                        queue: DEFAULT_QUEUE_LIMIT,
                    },
                    still: 0,
                    total: 0,
                    stalled: BTreeMap::new(),
                    peak_ready: 0,
                }),
            }),
            seed,
        }
    }

    /// Use `policy` to pick the next runnable task.
    ///
    /// # Panics
    /// Once the simulation has been shared (a task or timer holds it).
    #[must_use]
    pub fn policy(mut self, policy: Policy) -> Self {
        Arc::get_mut(&mut self.shared)
            .expect("rt::sim: set the policy before running")
            .policy = policy;
        self
    }

    /// Keep every [`TraceEvent`], not only the hash (for replaying a seed).
    #[must_use]
    pub fn record(self, record: bool) -> Self {
        self.shared.record.store(record, Ordering::Relaxed);
        self
    }

    /// Panic (a DST failure) once virtual time would pass `limit`: catches
    /// livelocks of timers re-arming forever.
    #[must_use]
    pub fn time_limit(self, limit: Duration) -> Self {
        *self
            .shared
            .time_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::from_origin(limit));
        self
    }

    /// Panic (a DST failure: livelock) once `n` polls run without the
    /// virtual clock advancing. Default [`DEFAULT_STEP_LIMIT`].
    #[must_use]
    pub fn step_limit(self, n: u64) -> Self {
        self.shared.lock().limits.step = n;
        self
    }

    /// Panic once the run has polled `n` times in total. Default: no limit.
    #[must_use]
    pub fn poll_limit(self, n: u64) -> Self {
        self.shared.lock().limits.polls = Some(n);
        self
    }

    /// Panic once more than `n` entries are runnable at once (a spawn or
    /// wake explosion growing memory). Default [`DEFAULT_QUEUE_LIMIT`].
    #[must_use]
    pub fn queue_limit(self, n: usize) -> Self {
        self.shared.lock().limits.queue = n;
        self
    }

    /// Polls so far in all runs of this simulation.
    pub fn polls(&self) -> u64 {
        self.shared.lock().total
    }

    /// The seed this simulation was built with.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The virtual clock.
    pub fn now(&self) -> Instant {
        self.shared.now()
    }

    /// The trace so far.
    pub fn trace(&self) -> Trace {
        self.shared.lock().trace.clone()
    }

    /// Ids of the tasks whose poll panicked so far (a detached task's panic
    /// reaches no joiner, so a DST runner checks this).
    pub fn panicked(&self) -> Vec<u64> {
        self.shared.lock().panicked.clone()
    }

    /// Tasks whose future is still alive.
    pub fn live_tasks(&self) -> usize {
        self.shared.lock().live.len()
    }

    /// Run `future` (and everything it spawns) to completion on this thread.
    ///
    /// Only work started inside counts as simulated: build sleeps, timeouts
    /// and spawns inside an `async` block, since `rt::sleep(..)` or
    /// `rt::spawn(..)` evaluated before the call bind to the real clock and
    /// runtime.
    ///
    /// # Panics
    /// On deadlock (nothing runnable, no timer armed, `future` pending),
    /// on livelock ([step](Self::step_limit), [poll](Self::poll_limit) or
    /// [queue](Self::queue_limit) limit passed),
    /// past the [time limit](Self::time_limit), off the thread that created
    /// the simulation, or nested in another `block_on`. A panic of `future`
    /// itself propagates.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        /// Leaves the simulation (also on unwind).
        struct Leave<'a>(&'a Shared);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                CURRENT.set(None);
                self.0.running.store(false, Ordering::Release);
            }
        }
        let sim = &self.shared;
        sim.check_thread("Sim::block_on");
        assert!(
            CURRENT.with_borrow(Option::is_none) && !sim.running.swap(true, Ordering::AcqRel),
            "rt::sim: Sim::block_on does not nest"
        );
        CURRENT.set(Some(Arc::clone(sim)));
        let _leave = Leave(sim);
        {
            let mut s = sim.lock();
            s.still = 0;
            s.stalled.clear();
        }

        let mut future = pin!(future);
        let main = Arc::new(MainWaker {
            sim: Arc::clone(sim),
            woken: AtomicBool::new(true),
        });
        sim.lock().ready.push_back(Ready::Main);
        let waker = Waker::from(Arc::clone(&main));
        let mut cx = Context::from_waker(&waker);
        loop {
            match self.next() {
                Ready::Main => {
                    main.woken.store(false, Ordering::Release);
                    let prev = {
                        let record = sim.record.load(Ordering::Relaxed);
                        let mut s = sim.lock();
                        let now = s.now;
                        s.trace.push(record, now, 0, Event::Poll);
                        s.count_poll(0, None);
                        std::mem::replace(&mut s.current, 0)
                    };
                    let polled = future.as_mut().poll(&mut cx);
                    sim.lock().current = prev;
                    if let Poll::Ready(out) = polled {
                        // A stale wake of this future must not outlive the run.
                        sim.lock().ready.retain(|r| !matches!(r, Ready::Main));
                        return out;
                    }
                }
                Ready::Task(runnable) => runnable.run(),
            }
        }
    }

    /// The next entry to run: picked among the runnable ones by the policy,
    /// else after advancing the clock to the earliest timers.
    fn next(&self) -> Ready {
        let sim = &self.shared;
        loop {
            let fired = {
                let mut s = sim.lock();
                if !s.ready.is_empty() {
                    s.peak_ready = s.peak_ready.max(s.ready.len());
                    s.still += 1;
                    s.total += 1;
                    if let Some(why) = over_limit(&s) {
                        let report = livelock_report(&s, &why);
                        drop(s);
                        panic!("{report}");
                    }
                    let i = match sim.policy {
                        Policy::Fifo => 0,
                        Policy::Random => {
                            let n = s.ready.len() as u64;
                            s.rng.below(n) as usize
                        }
                    };
                    return s
                        .ready
                        .swap_remove_back(i)
                        .expect("rt::sim: index in range");
                }
                let Some((&(at, _), _)) = s.timers.first_key_value() else {
                    let report = deadlock_report(&s);
                    drop(s);
                    panic!("{report}");
                };
                let limit = *sim
                    .time_limit
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(limit) = limit
                    && at > limit
                {
                    let report = format!(
                        "rt::sim: time limit {:?} passed (next timer at {:?})",
                        limit.since_origin(),
                        at.since_origin()
                    );
                    drop(s);
                    panic!("{report}");
                }
                if at > s.now {
                    s.still = 0;
                    s.stalled.clear();
                }
                s.now = at;
                let mut fired = Vec::new();
                while let Some(e) = s.timers.first_entry().filter(|e| e.key().0 <= at) {
                    fired.push(e.remove());
                }
                let record = sim.record.load(Ordering::Relaxed);
                let n = fired.len() as u64;
                s.trace.push(record, at, 0, Event::Timers(n));
                fired
            };
            // Outside the lock, in arm order: each wake queues its task.
            fired.into_iter().for_each(Waker::wake);
        }
    }
}

/// Which budget the run just passed, if any.
fn over_limit(s: &State) -> Option<String> {
    let l = s.limits;
    if s.still > l.step {
        return Some(format!(
            "{} polls at t={:?} without time advancing (step limit {})",
            s.still,
            s.now.since_origin(),
            l.step
        ));
    }
    if let Some(max) = l.polls
        && s.total > max
    {
        return Some(format!(
            "{} polls in total at t={:?} (poll limit {max})",
            s.total,
            s.now.since_origin()
        ));
    }
    (s.ready.len() > l.queue).then(|| {
        format!(
            "run queue holds {} entries at t={:?} (queue limit {})",
            s.ready.len(),
            s.now.since_origin(),
            l.queue
        )
    })
}

/// The panic message of a livelocked (or exploding) run.
fn livelock_report(s: &State, why: &str) -> String {
    let mut msg = format!(
        "rt::sim: livelock: {why}; run queue {} (peak {}), {} live tasks, {} polls total; most polled since time last advanced: ",
        s.ready.len(),
        s.peak_ready,
        s.live.len(),
        s.total
    );
    let mut top: Vec<_> = s.stalled.iter().collect();
    top.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
    for (i, (id, (n, at))) in top.iter().take(8).enumerate() {
        let sep = if i == 0 { "" } else { ", " };
        match at {
            Some(at) => {
                let _ = write!(msg, "{sep}#{id} (spawned at {at}) x{n}");
            }
            None => {
                let _ = write!(msg, "{sep}the block_on future x{n}");
            }
        }
    }
    msg.push_str("; live tasks: ");
    if s.live.is_empty() {
        msg.push_str("none");
    }
    for (i, (id, at)) in s.live.iter().take(32).enumerate() {
        let sep = if i == 0 { "" } else { ", " };
        let _ = write!(msg, "{sep}#{id} (spawned at {at})");
    }
    if s.live.len() > 32 {
        let _ = write!(msg, ", ... {} more", s.live.len() - 32);
    }
    msg
}

/// The panic message of a deadlocked run.
fn deadlock_report(s: &State) -> String {
    let mut msg = format!(
        "rt::sim: deadlock at {:?}: no task is runnable and no timer is armed, but the block_on future is pending; live tasks: ",
        s.now.since_origin()
    );
    if s.live.is_empty() {
        msg.push_str("none");
    }
    for (i, (id, at)) in s.live.iter().enumerate() {
        let sep = if i == 0 { "" } else { ", " };
        let _ = write!(msg, "{sep}#{id} (spawned at {at})");
    }
    msg
}

impl Drop for Sim {
    /// Cancels what is left: queued tasks are dropped (their futures with
    /// them), later wakes cancel, armed timers are released.
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let (ready, timers) = {
            let mut s = self.shared.lock();
            (std::mem::take(&mut s.ready), std::mem::take(&mut s.timers))
        };
        // Outside the lock: task and waker drops re-enter it.
        drop(ready);
        drop(timers);
    }
}

impl fmt::Debug for Sim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sim")
            .field("seed", &self.seed)
            .field("policy", &self.shared.policy)
            .field("now", &self.now())
            .finish_non_exhaustive()
    }
}

/// Access to the running simulation's seeded random stream (the same one
/// [`crate::random_u64`] draws from inside it).
#[derive(Clone)]
pub struct Rng(Arc<Shared>);

impl Rng {
    /// 64 random bits.
    pub fn next_u64(&self) -> u64 {
        self.0.lock().rng.next()
    }

    /// Uniform in `0..n`.
    ///
    /// # Panics
    /// If `n` is zero.
    pub fn below(&self, n: u64) -> u64 {
        assert!(n > 0, "rt::sim: below(0)");
        self.0.lock().rng.below(n)
    }

    /// `true` with probability `num / den`.
    ///
    /// # Panics
    /// If `den` is zero.
    pub fn chance(&self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }

    /// A uniformly random duration in `0..=max` (nanosecond grain).
    pub fn duration(&self, max: Duration) -> Duration {
        let n = u64::try_from(max.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(if n == u64::MAX {
            self.next_u64()
        } else {
            self.below(n + 1)
        })
    }
}

impl fmt::Debug for Rng {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Rng")
    }
}

/// The running simulation's random stream.
///
/// # Panics
/// Outside [`Sim::block_on`].
pub fn rng() -> Rng {
    Rng(current().expect("rt::sim::rng() outside Sim::block_on"))
}

/// Record `note` in the running simulation's trace (time, current task);
/// nothing outside a simulation.
pub fn trace(note: impl Into<String>) {
    if let Some(s) = current() {
        s.trace(None, Event::Note(note.into()));
    }
}

/// `true` inside [`Sim::block_on`] on this thread.
pub fn is_active() -> bool {
    CURRENT.with_borrow(Option::is_some)
}

/// The id of the simulated task being polled (0 = the `block_on` future),
/// or `None` outside a simulation.
pub fn task_id() -> Option<u64> {
    current().map(|s| s.lock().current)
}

#[cfg(all(test, not(loom)))]
mod tests;
