//! Linux / Android: the leader / follower `block_on` (SPEC §A3, §D.1). Every test runs
//! several roots at once, so they exercise the hand-over between leaders as well.
//! Waits are bounded: a lost wake or a stuck follower fails the test instead of hanging.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;

const LIMIT: Duration = Duration::from_secs(30);

/// Every test here shares the process's one epoll set, and whichever `block_on` thread leads
/// runs every callback: tests that assert who leads run one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A one-shot flag a future waits on and any thread (rt's or not) can set.
#[derive(Default)]
struct Gate {
    open: AtomicBool,
    waker: AtomicWaker,
}

impl Gate {
    fn open(&self) {
        self.open.store(true, Ordering::Release);
        self.waker.wake();
    }

    async fn opened(&self) {
        poll_fn(|cx| {
            self.waker.register(cx.waker());
            if self.open.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

/// Runs `root` on its own thread and counts it in `finished` when it completes.
fn spawn_root(
    root: impl std::future::Future<Output = ()> + Send + 'static,
    finished: &Arc<AtomicUsize>,
) -> JoinHandle<()> {
    let finished = Arc::clone(finished);
    thread::spawn(move || {
        rt::block_on(root);
        finished.fetch_add(1, Ordering::SeqCst);
    })
}

/// Waits until `count` reaches `n`, failing after [`LIMIT`] (a lost wake).
fn await_finished(count: &AtomicUsize, n: usize, what: &str) {
    let deadline = Instant::now() + LIMIT;
    while count.load(Ordering::SeqCst) < n {
        assert!(
            Instant::now() < deadline,
            "{what}: stuck at {}/{n}",
            count.load(Ordering::SeqCst)
        );
        thread::sleep(Duration::from_millis(2));
    }
}

/// Which thread ran each root's probe callback: `(the root's own thread, the callback's)`.
type Reports = Arc<Mutex<Vec<(ThreadId, ThreadId)>>>;

/// Fires a timer at once and returns the thread whose `dispatch` ran its callback: the
/// leader's. Roots use it to learn, from state and not from timing, who leads.
async fn callback_thread() -> ThreadId {
    let seen = Arc::new(Mutex::new(None));
    let gate = Arc::new(Gate::default());
    let (record, opener) = (Arc::clone(&seen), Arc::clone(&gate));
    let timer = rt::Timer::new(rt::Qos::Interactive, move || {
        *record.lock().expect("slot") = Some(thread::current().id());
        opener.open();
    })
    .expect("timer");
    timer.set(Instant::now());
    gate.opened().await;
    drop(timer);
    let ran_on = *seen.lock().expect("slot");
    ran_on.expect("the callback ran")
}

/// A root that probes, reports, then waits for `gate`.
async fn probe_then_wait(reports: Reports, gate: Arc<Gate>) {
    let ran_on = callback_thread().await;
    reports
        .lock()
        .expect("reports")
        .push((thread::current().id(), ran_on));
    gate.opened().await;
}

/// Waits until `reports` holds `n` entries and returns the last.
fn await_report(reports: &Reports, n: usize) -> (ThreadId, ThreadId) {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(report) = reports.lock().expect("reports").get(n - 1) {
            return *report;
        }
        assert!(Instant::now() < deadline, "report {n} never came");
        thread::sleep(Duration::from_millis(1));
    }
}

/// A wake from a thread rt knows nothing about reaches a follower and a leader, in both
/// orders (so each is the one that finishes first, and the other takes over).
#[test]
fn foreign_wake_reaches_leader_and_follower() {
    let _serial = serial();
    for (first, second) in [(0, 1), (1, 0)] {
        let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
        let (finished, reports) = (Arc::new(AtomicUsize::new(0)), Reports::default());
        let leader = spawn_root(
            probe_then_wait(Arc::clone(&reports), Arc::clone(&gates[0])),
            &finished,
        );
        let (led_by, ran_on) = await_report(&reports, 1);
        assert_eq!(led_by, ran_on, "alone, a root runs its own callbacks");
        // The leader keeps leading (its gate is shut), so the second root parks behind it
        // and its callbacks run on the leader's thread.
        let follower = spawn_root(
            probe_then_wait(Arc::clone(&reports), Arc::clone(&gates[1])),
            &finished,
        );
        let (follower_thread, ran_on) = await_report(&reports, 2);
        assert_ne!(follower_thread, led_by, "two threads");
        assert_eq!(ran_on, led_by, "a follower's callback runs on the leader");
        assert_eq!(finished.load(Ordering::SeqCst), 0, "nothing woke them yet");
        gates[first].open();
        await_finished(&finished, 1, "the first wake");
        assert_eq!(
            finished.load(Ordering::SeqCst),
            1,
            "only the woken root finished"
        );
        gates[second].open();
        await_finished(&finished, 2, "the second wake");
        leader.join().expect("leader");
        follower.join().expect("follower");
    }
}

/// The leader's future completing hands the set to a parked follower, which then sees the
/// pipe event only the set's driver can deliver.
#[test]
fn follower_takes_over_when_the_leader_returns() {
    let _serial = serial();
    let (finished, reports) = (Arc::new(AtomicUsize::new(0)), Reports::default());
    let leader_gate = Arc::new(Gate::default());
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let leader = spawn_root(
        probe_then_wait(Arc::clone(&reports), Arc::clone(&leader_gate)),
        &finished,
    );
    let (led_by, _) = await_report(&reports, 1);
    let follower_reports = Arc::clone(&reports);
    let follower = spawn_root(
        async move {
            let ran_on = callback_thread().await;
            follower_reports
                .lock()
                .expect("reports")
                .push((thread::current().id(), ran_on));
            let mut ready =
                rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default).expect("ready");
            poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        },
        &finished,
    );
    let (_, ran_on) = await_report(&reports, 2);
    assert_eq!(ran_on, led_by, "the follower parks behind the leader");
    leader_gate.open();
    await_finished(&finished, 1, "the leader returning");
    leader.join().expect("leader");
    // Only now can the readiness exist: nobody leads, so the follower must take over.
    std::io::Write::write_all(&mut writer, b"x").expect("write");
    await_finished(&finished, 2, "the follower after the leader left");
    follower.join().expect("follower");
}

/// Sixteen roots, each with timers and wakes from fresh std threads, all finish.
#[test]
fn many_roots_with_timers_and_foreign_wakes() {
    let _serial = serial();
    const ROOTS: usize = 16;
    const ROUNDS: usize = 25;
    let finished = Arc::new(AtomicUsize::new(0));
    let roots: Vec<_> = (0..ROOTS)
        .map(|i| {
            spawn_root(
                async move {
                    for round in 0..ROUNDS {
                        let micros = 200 + (i * 37 + round * 11) as u64 % 900;
                        rt::sleep(Duration::from_micros(micros)).await;
                        let gate = Arc::new(Gate::default());
                        let opener = Arc::clone(&gate);
                        let waker = thread::spawn(move || opener.open());
                        gate.opened().await;
                        waker.join().expect("waker thread");
                    }
                },
                &finished,
            )
        })
        .collect();
    await_finished(&finished, ROOTS, "sixteen roots");
    for root in roots {
        root.join().expect("root");
    }
}

/// A wake delivered during the poll itself is kept (the future wakes, then yields once).
#[test]
fn wake_in_poll_is_kept() {
    let _serial = serial();
    let mut yielded = false;
    rt::block_on(poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }));
}

/// Nesting panics instead of deadlocking, and leaves `block_on` usable.
#[test]
fn nested_block_on_panics_and_recovers() {
    let _serial = serial();
    let nested = catch_unwind(AssertUnwindSafe(|| {
        rt::block_on(async { rt::block_on(async {}) });
    }));
    assert!(nested.is_err(), "nested block_on must panic");
    assert_eq!(
        rt::block_on(async { 7 }),
        7,
        "the thread can block_on again"
    );
}

/// A root that panics while it leads leaves the set to the next root.
#[test]
fn a_panicking_leader_hands_over() {
    let _serial = serial();
    let (finished, reports) = (Arc::new(AtomicUsize::new(0)), Reports::default());
    let leader_gate = Arc::new(Gate::default());
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let (leading, gate) = (Arc::clone(&reports), Arc::clone(&leader_gate));
    let leader = thread::spawn(move || {
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            rt::block_on(async move {
                probe_then_wait(leading, gate).await;
                panic!("root panics while it leads");
            });
        }));
        assert!(panicked.is_err(), "the panic propagates out of block_on");
    });
    let (led_by, _) = await_report(&reports, 1);
    let follower_reports = Arc::clone(&reports);
    let follower = spawn_root(
        async move {
            let ran_on = callback_thread().await;
            follower_reports
                .lock()
                .expect("reports")
                .push((thread::current().id(), ran_on));
            let mut ready =
                rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default).expect("ready");
            poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        },
        &finished,
    );
    let (_, ran_on) = await_report(&reports, 2);
    assert_eq!(ran_on, led_by, "the follower parks behind the leader");
    leader_gate.open();
    leader.join().expect("leader thread");
    std::io::Write::write_all(&mut writer, b"x").expect("write");
    await_finished(&finished, 1, "the follower after a panic");
    follower.join().expect("follower");
}

/// A timer never completes early, whatever its class and coalescing window.
#[test]
fn timers_are_never_early() {
    let _serial = serial();
    let classes = [
        rt::Qos::Background,
        rt::Qos::Utility,
        rt::Qos::Default,
        rt::Qos::UserInitiated,
        rt::Qos::Interactive,
    ];
    rt::block_on(async {
        for qos in classes {
            for delay in [Duration::from_micros(300), Duration::from_millis(40)] {
                let start = Instant::now();
                rt::sleep(delay).with_qos(qos).await;
                let elapsed = start.elapsed();
                assert!(
                    elapsed >= delay,
                    "{qos:?} {delay:?}: woke after {elapsed:?}"
                );
                assert!(
                    elapsed < delay + Duration::from_secs(1),
                    "{qos:?}: far too late"
                );
            }
        }
    });
}

/// Dropping a registration on another thread fences the dispatch: once `drop` returns, its
/// callback never runs again, whatever the leader is doing meanwhile.
#[test]
fn drop_on_another_thread_fences_callbacks() {
    let _serial = serial();
    rt::block_on(async {
        for _ in 0..200 {
            let runs = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&runs);
            let timer = rt::Timer::new(rt::Qos::Interactive, move || {
                counted.fetch_add(1, Ordering::SeqCst);
            })
            .expect("timer");
            timer.set(Instant::now());
            let dropped = thread::spawn(move || drop(timer));
            // Yield to the leader so a dispatch can race the drop.
            rt::sleep(Duration::from_micros(50)).await;
            dropped.join().expect("drop thread");
            let after_drop = runs.load(Ordering::SeqCst);
            rt::sleep(Duration::from_micros(300)).await;
            assert_eq!(
                runs.load(Ordering::SeqCst),
                after_drop,
                "callback after drop"
            );
        }
    });
}

/// A registration dropped inside its own callback, and one dropped inside a sibling's
/// callback, are freed when the batch ends: no deadlock, no use after free.
#[test]
fn drop_inside_callbacks() {
    let _serial = serial();
    let own = Arc::new(Mutex::new(None::<rt::Timer>));
    let victim = Arc::new(Mutex::new(None::<rt::Timer>));
    rt::block_on(async {
        let slot = Arc::clone(&own);
        let first = rt::Timer::new(rt::Qos::Interactive, move || {
            drop(slot.lock().expect("slot").take());
        })
        .expect("timer");
        let slot = Arc::clone(&victim);
        let second = rt::Timer::new(rt::Qos::Interactive, move || {
            drop(slot.lock().expect("slot").take());
        })
        .expect("timer");
        let bystander = rt::Timer::new(rt::Qos::Interactive, || {}).expect("timer");
        *victim.lock().expect("slot") = Some(bystander);
        // Stored before they can fire, so a callback always finds its target.
        own.lock().expect("slot").insert(first).set(Instant::now());
        second.set(Instant::now());
        let deadline = Instant::now() + LIMIT;
        while own.lock().expect("slot").is_some() || victim.lock().expect("slot").is_some() {
            assert!(Instant::now() < deadline, "a callback never ran");
            rt::sleep(Duration::from_millis(1)).await;
        }
        drop(second);
    });
}

/// A second registration of an fd the set already holds fails (`EEXIST`) and must leave
/// the first one alone: dropping the failed attempt unregisters nothing.
#[test]
fn a_failed_wait_new_keeps_the_first_registration() {
    let _serial = serial();
    use std::os::fd::{AsRawFd, BorrowedFd};

    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let fired = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&fired);
    rt::block_on(async move {
        let first = rt::Wait::new(reader, rt::Interest::Read, rt::Qos::Default, move || {
            signal.store(true, Ordering::Release);
        })
        .expect("first wait");
        // SAFETY: `first` owns the pipe and outlives this borrow.
        let again = unsafe { BorrowedFd::borrow_raw(first.get().as_raw_fd()) };
        let error = rt::Wait::new(again, rt::Interest::Read, rt::Qos::Default, || {})
            .expect_err("the fd is registered already");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        first.arm().expect("the first registration is still there");
        std::io::Write::write_all(&mut writer, b"x").expect("write");
        let deadline = Instant::now() + LIMIT;
        while !fired.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the first wait never fired");
            rt::sleep(Duration::from_millis(1)).await;
        }
    });
}
