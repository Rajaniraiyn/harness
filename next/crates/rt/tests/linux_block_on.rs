//! Linux / Android: the leader / follower `block_on` (SPEC §A3, §D.1). Every test runs
//! several roots at once, so they exercise the hand-over between leaders as well.
//! Waits are bounded: a lost wake or a stuck follower fails the test instead of hanging.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    future::poll_fn,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;

const TICK: Duration = Duration::from_millis(20);
const LIMIT: Duration = Duration::from_secs(30);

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

/// A wake from a thread rt knows nothing about reaches a follower and a leader, in both
/// orders (so each is the one that finishes first, and the other takes over).
#[test]
fn foreign_wake_reaches_leader_and_follower() {
    for (first, second) in [(0, 1), (1, 0)] {
        let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
        let finished = Arc::new(AtomicUsize::new(0));
        // Roots start one after the other: the first leads, the second parks behind it.
        let mut roots = Vec::new();
        for gate in &gates {
            let gate = Arc::clone(gate);
            roots.push(spawn_root(async move { gate.opened().await }, &finished));
            thread::sleep(TICK * 2);
        }
        assert_eq!(finished.load(Ordering::SeqCst), 0, "nothing woke them yet");
        gates[first].open();
        await_finished(&finished, 1, "the first wake");
        thread::sleep(TICK);
        assert_eq!(
            finished.load(Ordering::SeqCst),
            1,
            "only the woken root finished"
        );
        gates[second].open();
        await_finished(&finished, 2, "the second wake");
        for root in roots {
            root.join().expect("root");
        }
    }
}

/// The leader's future completing hands the set to a parked follower, which then sees the
/// pipe event only the set's driver can deliver.
#[test]
fn follower_takes_over_when_the_leader_returns() {
    let finished = Arc::new(AtomicUsize::new(0));
    let (reader, mut writer) = std::io::pipe().expect("pipe");
    let leader = spawn_root(rt::sleep(TICK), &finished);
    thread::sleep(TICK / 2);
    let follower = spawn_root(
        async move {
            let mut ready =
                rt::Ready::new(reader, rt::Interest::Read, rt::Qos::Default).expect("ready");
            let start = Instant::now();
            // Pending through the leader's exit, then readable by a std thread's write.
            let writing = thread::spawn(move || {
                thread::sleep(TICK * 4);
                std::io::Write::write_all(&mut writer, b"x").expect("write");
                writer
            });
            poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
            assert!(start.elapsed() >= TICK * 4, "readiness came from the write");
            drop(writing.join().expect("writer"));
        },
        &finished,
    );
    await_finished(&finished, 2, "the follower after the leader left");
    leader.join().expect("leader");
    follower.join().expect("follower");
}

/// Sixteen roots, each with timers and wakes from fresh std threads, all finish.
#[test]
fn many_roots_with_timers_and_foreign_wakes() {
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
    let finished = Arc::new(AtomicUsize::new(0));
    let leader = thread::spawn(|| {
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            rt::block_on(async {
                rt::sleep(TICK * 4).await;
                panic!("root panics while it leads");
            });
        }));
        assert!(panicked.is_err(), "the panic propagates out of block_on");
    });
    thread::sleep(TICK);
    let follower = spawn_root(rt::sleep(TICK * 8), &finished);
    leader.join().expect("leader thread");
    await_finished(&finished, 1, "the follower after a panic");
    follower.join().expect("follower");
}

/// A timer never completes early, whatever its class and coalescing window.
#[test]
fn timers_are_never_early() {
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
