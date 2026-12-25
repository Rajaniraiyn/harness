//! Lane accounting: real threads and callbacks, plus an exhaustive model.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar};
use std::thread;

use super::{Claim, Duration, Kind, LaneState, Mutex, Origin, Queue, Runnable, Submit};
use crate::queue::Crew;
use crate::task::{self, JoinHandle, Schedule};
use std::future::Future;

/// Callback consumers: each submit is a fresh thread running one callback.
#[derive(Debug)]
struct Callbacks(LaneState);

impl Submit for Callbacks {
    const YIELD_AFTER: Option<Duration> = Some(Duration::from_micros(50));

    fn state(&self) -> &LaneState {
        &self.0
    }

    fn submit(&'static self) {
        thread::spawn(|| LaneState::drain(self));
    }
}

/// Thread consumers that park, for at most their idle timeout.
#[derive(Debug)]
struct Threads(LaneState, Condvar, Duration);

impl Submit for Threads {
    const YIELD_AFTER: Option<Duration> = None;

    fn state(&self) -> &LaneState {
        &self.0
    }

    fn submit(&'static self) {
        thread::spawn(|| {
            LaneState::run_thread(self, |q| {
                let (q, t) = self.1.wait_timeout(q, self.2).expect("wait");
                (q, t.timed_out())
            });
        });
    }

    fn unpark(&self) {
        self.1.notify_one();
    }
}

const fn callbacks(parallel: usize) -> Callbacks {
    Callbacks(LaneState::new(Kind::Async, parallel))
}

const fn threads(parallel: usize) -> Threads {
    Threads(
        LaneState::new(Kind::Async, parallel),
        Condvar::new(),
        Duration::from_millis(1),
    )
}

struct Sched<S: 'static>(&'static S);

impl<S: Submit> Schedule for Sched<S> {
    fn schedule(&self, task: Runnable) {
        LaneState::push(self.0, Origin::Woken, Some(task), Vec::new());
    }
}

fn spawn<S: Submit, F>(lane: &'static S, f: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (r, h) = task::new(f, Sched(lane));
    LaneState::push(lane, Origin::Spawned, Some(r), Vec::new());
    h
}

/// Every task runs, across consumers retiring and parking while tasks
/// arrive, and all consumers retire once idle with balanced counts.
fn churn<S: Submit>(lane: &'static S) {
    let done = Arc::new(AtomicUsize::new(0));
    // Miri runs it under many schedules instead (`mise run miri`).
    let rounds = if cfg!(miri) { 20 } else { 200 };
    for round in 0..rounds {
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let d = Arc::clone(&done);
                spawn(lane, async move {
                    d.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in hs {
            crate::run(h);
        }
        if round % (rounds / 4) == 0 {
            thread::sleep(Duration::from_millis(3)); // let consumers retire
        }
    }
    assert_eq!(done.load(Ordering::SeqCst), 8 * rounds, "every task ran");
    let start = std::time::Instant::now();
    while lane.state().lock().crew.live() > 0 {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "consumers never retired"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let q = lane.state().lock();
    assert_eq!(q.crew, Crew::new(), "balanced");
}

#[test]
fn callbacks_never_lose_a_task() {
    static LANE: Callbacks = callbacks(4);
    churn(&LANE);
}

#[test]
fn threads_never_lose_a_wakeup() {
    static LANE: Threads = threads(4);
    churn(&LANE);
}

/// Long tasks hand the thread back with a backlog left, and the
/// successor drains the rest.
#[test]
fn callbacks_yield_with_a_backlog() {
    static LANE: Callbacks = callbacks(1);
    let hs: Vec<_> = (0..20)
        .map(|_| spawn(&LANE, async { thread::sleep(Duration::from_micros(100)) }))
        .collect();
    hs.into_iter().for_each(crate::run);
    assert!(LANE.state().lock().tasks.is_empty(), "drained");
}

/// A lane whose consumer the test runs itself.
#[derive(Debug)]
struct Manual(LaneState);

impl Submit for Manual {
    const YIELD_AFTER: Option<Duration> = None;

    fn state(&self) -> &LaneState {
        &self.0
    }

    fn submit(&'static self) {}
}

/// A thread consumer that parked takes its next batch as of its wake:
/// the park is neither task cost nor a sign of a stalled drainer (a
/// batch marked as taken before the park would make producers start
/// consumers they do not need).
#[test]
#[cfg_attr(miri, ignore = "timing")]
fn a_park_is_not_counted_as_task_cost() {
    const IDLE: Duration = Duration::from_millis(30);
    static LANE: Manual = Manual(LaneState::new(Kind::Async, 1));
    let seen = Arc::new(Mutex::new(None::<Duration>));
    let task = |record: bool| {
        let seen = Arc::clone(&seen);
        let job = async move {
            if record {
                let took = LANE.0.lock().tasks.took.expect("a batch was taken");
                *seen.lock().expect("seen") = Some(took.elapsed());
            }
        };
        task::new(job, Sched(&LANE)).0
    };
    LaneState::push(&LANE, Origin::Spawned, Some(task(false)), Vec::new());
    let mut waits = 0;
    LaneState::run_thread(&LANE, |q| {
        waits += 1;
        drop(q);
        if waits == 1 {
            // Idle for a while; then a task arrives and unparks us.
            thread::sleep(IDLE);
            LaneState::push(&LANE, Origin::Spawned, Some(task(true)), Vec::new());
        }
        (LANE.0.lock(), waits > 1)
    });
    let since = seen.lock().expect("seen").expect("the task ran");
    assert!(
        since < IDLE,
        "the batch was dated before the park: {since:?}"
    );
}

/// A consumer blocked inside a task gets a stand-in past the cap.
#[test]
fn blocked_consumer_gets_a_stand_in() {
    static PARKS: Threads = threads(1);
    static RETURNS: Callbacks = callbacks(1);
    fn nested<S: Submit>(lane: &'static S) -> u8 {
        crate::run(spawn(
            lane,
            async move { crate::run(spawn(lane, async { 7 })) },
        ))
    }
    assert_eq!(nested(&PARKS), 7, "ran while its parent blocked");
    assert_eq!(nested(&RETURNS), 7, "ran while its parent blocked");
}

/// No more consumers run tasks at once than the lane allows.
#[test]
fn the_cap_holds() {
    static LANE: Callbacks = callbacks(2);
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);
    let hs: Vec<_> = (0..16)
        .map(|_| {
            spawn(&LANE, async {
                PEAK.fetch_max(RUNNING.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(2));
                RUNNING.fetch_sub(1, Ordering::SeqCst);
            })
        })
        .collect();
    hs.into_iter().for_each(crate::run);
    assert!(PEAK.load(Ordering::SeqCst) <= 2, "two at once");
}

/// Where one modelled thread consumer is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum At {
    Gone,
    /// Submitted, not yet at the queue.
    Starting,
    /// About to lock the queue for its next task.
    Draining,
    /// Popped `task`; starts or unparks what the pop claimed, then runs it.
    Popped(Claim, u8),
    Running(u8),
    /// Its task blocked (counted): starts what that claimed, then waits.
    Blocking(Claim),
    Blocked,
    /// Waiting on the condition variable; `notified` by an unpark.
    Parked {
        notified: bool,
    },
}

/// One modelled lane: the real [`Queue`] transitions, its consumers, and
/// a producer pushing tasks `0..TASKS` (task 0 blocks its consumer until
/// the others ran: a parent waiting on its children).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct World {
    q: Queue<u8>,
    at: [At; 4],
    pushed: u8,
    /// The producer's claim, acted on after its push.
    pending: Option<Claim>,
    ran: u8,
}

const TASKS: u8 = 4;
const PARALLEL: usize = 2;

impl World {
    fn count(&self, f: impl Fn(At) -> bool) -> usize {
        self.at.iter().filter(|&&a| f(a)).count()
    }

    /// Start or unpark what `claim` asked for (an unpark wakes any one
    /// waiting consumer, or none).
    fn act(mut self, claim: Claim) -> Vec<Self> {
        match claim {
            Claim::None => vec![self],
            Claim::Submit => {
                let free = self.at.iter().position(|&a| a == At::Gone);
                self.at[free.expect("model: more consumers than slots")] = At::Starting;
                vec![self]
            }
            Claim::Unpark => {
                let waiting = (0..4).filter(|&i| self.at[i] == At::Parked { notified: false });
                let woken: Vec<_> = waiting
                    .map(|i| {
                        let mut w = self.clone();
                        w.at[i] = At::Parked { notified: true };
                        w
                    })
                    .collect();
                if woken.is_empty() { vec![self] } else { woken }
            }
        }
    }

    /// Consumer `i` holds the lock at the top of its drain loop: pop a
    /// task (and claim the next consumer, as `consume` asks), or park.
    fn drain(mut self, i: usize) -> Self {
        let popped = self.q.tasks.pop();
        // The pop count only orders woken vs new tasks (every task here
        // is new): left out of the state, or every spurious wake is new.
        self.q.tasks.pops = 0;
        self.at[i] = if let Some(t) = popped {
            At::Popped(self.q.claim(Kind::Async, PARALLEL, true), t)
        } else {
            self.q.crew.park();
            At::Parked { notified: false }
        };
        self
    }

    fn moves(&self) -> Vec<Self> {
        let mut next = Vec::new();
        if let Some(claim) = self.pending {
            let mut w = self.clone();
            w.pending = None;
            next.extend(w.act(claim));
        } else if self.pushed < TASKS {
            let mut w = self.clone();
            w.q.tasks.push_all([w.pushed], Origin::Spawned);
            w.pending = Some(w.q.claim(Kind::Async, PARALLEL, true));
            w.pushed += 1;
            next.push(w);
        }
        for i in 0..4 {
            let mut w = self.clone();
            match self.at[i] {
                At::Starting => {
                    w.q.crew.arrive();
                    next.push(w.drain(i));
                }
                At::Draining => next.push(w.drain(i)),
                At::Popped(claim, t) => {
                    w.at[i] = At::Running(t);
                    next.extend(w.act(claim));
                }
                At::Running(0) if self.ran < TASKS - 1 => {
                    w.q.crew.block();
                    w.at[i] = At::Blocking(w.q.claim(Kind::Async, PARALLEL, true));
                    next.push(w);
                }
                At::Running(_) => {
                    w.ran += 1;
                    w.at[i] = At::Draining;
                    next.push(w);
                }
                At::Blocking(claim) => {
                    w.at[i] = At::Blocked;
                    next.extend(w.act(claim));
                }
                At::Blocked if self.ran == TASKS - 1 => {
                    w.q.crew.unblock();
                    w.at[i] = At::Running(0);
                    next.push(w);
                }
                At::Gone | At::Blocked => {}
                At::Parked { notified } => {
                    // Woken by the unpark, a timeout, or spuriously.
                    let wakes = [(notified, false), (true, true), (true, false)];
                    for (_, timed_out) in wakes.into_iter().filter(|w| w.0) {
                        let mut w = self.clone();
                        w.q.crew.unpark();
                        if timed_out && w.q.tasks.is_empty() {
                            w.q.crew.retire();
                            w.at[i] = At::Gone;
                            next.push(w);
                        } else {
                            next.push(w.drain(i));
                        }
                    }
                }
            }
        }
        next
    }

    fn check(&self) {
        let q = &self.q;
        // Claimed starts not yet acted on are already counted.
        let submits = usize::from(self.pending == Some(Claim::Submit))
            + self.count(|a| {
                matches!(
                    a,
                    At::Popped(Claim::Submit, _) | At::Blocking(Claim::Submit)
                )
            });
        assert!(q.crew.valid(), "{self:?}");
        assert_eq!(
            q.crew.places(),
            (
                self.count(|a| a == At::Starting) + submits,
                self.count(|a| matches!(a, At::Parked { .. })),
                self.count(|a| matches!(a, At::Blocking(_) | At::Blocked)),
                self.count(|a| a != At::Gone) + submits,
            ),
            "submitted, parked, blocked, live: {self:?}"
        );
        // Nothing left that moves without a timeout: then nothing may be
        // queued (a task waiting for an idle timeout is a lost wakeup).
        let busy = self.pending.is_some()
            || self.pushed < TASKS
            || self
                .at
                .iter()
                .any(|&a| !matches!(a, At::Gone | At::Blocked | At::Parked { notified: false }));
        if !busy {
            assert!(q.tasks.is_empty(), "a task waits for a timeout: {self:?}");
        }
    }
}

/// Every interleaving of a thread lane capped at two consumers: a
/// producer, consumers that park, time out, wake spuriously and block
/// inside a task (whose stand-in must run its children). The counts
/// match the consumers at every step, no task ever waits for an idle
/// timeout, and every run ends with every task run and every count back
/// at zero.
#[test]
#[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
fn thread_lane_accounting_model() {
    use std::collections::{HashSet, VecDeque};
    let start = World {
        q: Queue::new(),
        at: [At::Gone; 4],
        pushed: 0,
        pending: None,
        ran: 0,
    };
    let mut seen = HashSet::from([start.clone()]);
    let mut todo = VecDeque::from([start]);
    let mut ends = 0;
    while let Some(w) = todo.pop_front() {
        w.check();
        let next = w.moves();
        if next.is_empty() {
            ends += 1;
            assert_eq!(w.ran, TASKS, "every task ran: {w:?}");
            assert_eq!(w.q.crew, Crew::new(), "balanced: {w:?}");
        }
        for n in next {
            if seen.insert(n.clone()) {
                todo.push_back(n);
            }
        }
    }
    assert!(ends > 0 && seen.len() > 1_000, "explored: {}", seen.len());
}

/// A lane whose consumers fail to start while `refuse` is set.
#[derive(Debug)]
struct Flaky(LaneState, std::sync::atomic::AtomicBool);

impl Submit for Flaky {
    fn state(&self) -> &LaneState {
        &self.0
    }

    fn submit(&'static self) {
        if self.1.load(Ordering::SeqCst) {
            self.0.unstart();
        } else {
            thread::spawn(|| LaneState::drain(self));
        }
    }
}

/// A consumer that cannot start, with none left to drain, cancels the
/// backlog instead of stranding it; the next push starts one again.
#[test]
fn a_failed_start_with_no_consumer_cancels_the_backlog() {
    static LANE: Flaky = Flaky(
        LaneState::new(Kind::Async, 1),
        std::sync::atomic::AtomicBool::new(true),
    );
    let h = spawn(&LANE, async { 1 });
    assert!(h.is_finished(), "cancelled, not stranded");
    {
        let q = LANE.0.lock();
        assert_eq!((q.crew, q.tasks.len()), (Crew::new(), 0), "balanced");
    }
    LANE.1.store(false, Ordering::SeqCst);
    assert_eq!(crate::run(spawn(&LANE, async { 2 })), 2, "started again");
}
