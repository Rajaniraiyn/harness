//! The deterministic simulator: virtual time, seeded scheduling, deadlock
//! detection, and same seed ⇒ same trace.
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rt::sim::{Event, Policy, Sim};
use rt::sync::oneshot;

/// A small world: tasks that sleep random amounts, hand values over
/// oneshots and record the order they finish in.
fn world(seed: u64, policy: Policy) -> (Vec<u32>, u64, Duration) {
    let sim = Sim::new(seed).policy(policy);
    let order = Arc::new(Mutex::new(Vec::new()));
    let o = Arc::clone(&order);
    sim.block_on(async move {
        let mut hs = Vec::new();
        for i in 0..8u32 {
            let o = Arc::clone(&o);
            hs.push(rt::spawn(async move {
                let (tx, rx) = oneshot::channel();
                let child = rt::spawn(async move {
                    rt::sleep(Duration::from_millis(rt::random_u64() % 5)).await;
                    tx.complete(i).unwrap();
                });
                let v = rx.await.unwrap();
                child.await;
                o.lock().unwrap().push(v);
            }));
        }
        for h in hs {
            h.await;
        }
    });
    let order = order.lock().unwrap().clone();
    (order, sim.trace().hash(), sim.now().since_origin())
}

#[test]
fn same_seed_same_trace() {
    for seed in 0..if cfg!(miri) { 3 } else { 20 } {
        let a = world(seed, Policy::Random);
        let b = world(seed, Policy::Random);
        assert_eq!(a, b, "seed {seed} replays exactly");
    }
}

#[test]
fn different_seeds_explore_different_orders() {
    let seeds = if cfg!(miri) { 8 } else { 50 };
    let (orders, hashes): (HashSet<_>, HashSet<_>) = (0..seeds)
        .map(|s| {
            let (order, hash, _) = world(s, Policy::Random);
            (order, hash)
        })
        .unzip();
    assert!(
        orders.len() > seeds as usize / 10,
        "only {} distinct orders over {seeds} seeds",
        orders.len()
    );
    assert!(
        hashes.len() > seeds as usize * 4 / 5,
        "traces differ across seeds"
    );
}

#[test]
fn virtual_time_jumps_and_never_waits() {
    let sim = Sim::new(1);
    let start = std::time::Instant::now();
    let t = sim.block_on(async {
        rt::sleep(Duration::from_secs(3600)).await;
        rt::now()
    });
    assert_eq!(
        t.since_origin(),
        Duration::from_secs(3600),
        "clock jumped to the timer"
    );
    assert!(start.elapsed() < Duration::from_secs(5), "no real waiting");
    assert_eq!(sim.now(), t, "sim clock");
}

#[test]
fn timers_at_the_same_instant_fire_in_arm_order() {
    for seed in 0..10 {
        let sim = Sim::new(seed).policy(Policy::Fifo);
        let order = Arc::new(Mutex::new(Vec::new()));
        let o = Arc::clone(&order);
        sim.block_on(async move {
            let at = rt::now() + Duration::from_millis(10);
            let hs: Vec<_> = (0..6)
                .map(|i| {
                    let o = Arc::clone(&o);
                    rt::spawn(async move {
                        // Arm in spawn order (FIFO policy polls them in order).
                        rt::sleep_until(at).await;
                        o.lock().unwrap().push(i);
                    })
                })
                .collect();
            for h in hs {
                h.await;
            }
        });
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4, 5], "arm order");
    }
}

#[test]
fn timeout_on_virtual_time() {
    let sim = Sim::new(3);
    let r = sim.block_on(async {
        rt::timeout(Duration::from_millis(5), rt::sleep(Duration::from_secs(1))).await
    });
    assert!(r.is_err(), "elapsed");
    assert_eq!(
        sim.now().since_origin(),
        Duration::from_millis(5),
        "at the deadline"
    );
    let ok = sim.block_on(async { rt::timeout(Duration::from_secs(1), async { 4 }).await });
    assert_eq!(ok, Ok(4), "ready first");
}

#[test]
fn sleep_reset_later_fires_at_the_new_deadline() {
    let sim = Sim::new(0);
    sim.block_on(async {
        let start = rt::now();
        let mut s = std::pin::pin!(rt::sleep(Duration::from_millis(5)));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(s.as_mut().poll(cx)))
                .await
                .is_pending(),
            "armed"
        );
        s.as_mut()
            .get_mut()
            .reset(start + Duration::from_millis(40));
        s.await;
        assert_eq!(
            rt::now().saturating_duration_since(start),
            Duration::from_millis(40),
            "new deadline, exactly"
        );
    });
}

#[test]
#[should_panic(expected = "deadlock")]
fn deadlock_is_detected() {
    let sim = Sim::new(0);
    sim.block_on(async {
        let (_tx, rx) = oneshot::channel::<()>();
        let _keep = rt::spawn(async { std::future::pending::<()>().await });
        let _ = rx.await; // never completed, never dropped
    });
}

#[test]
fn deadlock_report_lists_live_tasks() {
    let r = std::panic::catch_unwind(|| {
        let sim = Sim::new(0);
        sim.block_on(async {
            let _a = rt::spawn(std::future::pending::<()>());
            std::future::pending::<()>().await;
        });
    });
    let msg = r.unwrap_err().downcast::<String>().unwrap();
    assert!(
        msg.contains("#1 (spawned at") && msg.contains("tests/sim.rs"),
        "{msg}"
    );
}

#[test]
fn spawn_blocking_runs_on_the_sim_thread() {
    let sim = Sim::new(0);
    let here = std::thread::current().id();
    let there = sim.block_on(async { rt::spawn_blocking(|| std::thread::current().id()).await });
    assert_eq!(here, there, "one thread");
}

#[test]
fn rng_and_random_share_the_seeded_stream() {
    let draw = |seed| {
        Sim::new(seed).block_on(async {
            (
                rt::random_u64(),
                rt::sim::rng().below(100),
                rt::sim::rng().chance(1, 2),
            )
        })
    };
    assert_eq!(draw(9), draw(9), "seeded");
    assert_ne!(draw(9).0, draw(10).0, "seed matters");
}

#[cfg(windows)]
#[test]
fn registration_is_unsupported() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let e = Sim::new(0).block_on(async {
        rt::Registration::new(
            std::os::windows::io::OwnedSocket::from(l),
            rt::Interest::READABLE,
        )
    });
    assert_eq!(
        e.unwrap_err().kind(),
        std::io::ErrorKind::Unsupported,
        "sim worlds use channels"
    );
    let stdin: &'static std::io::Stdin = Box::leak(Box::new(std::io::stdin()));
    let stdin = std::os::windows::io::AsHandle::as_handle(stdin);
    let w = Sim::new(0).block_on(async { rt::windows::HandleWait::new(stdin) });
    assert_eq!(
        w.unwrap_err().kind(),
        std::io::ErrorKind::Unsupported,
        "no OS waits in sim"
    );
}

#[cfg(unix)]
#[test]
fn registration_is_unsupported() {
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
    let e = Sim::new(0).block_on(async {
        rt::Registration::new(std::os::fd::OwnedFd::from(a), rt::Interest::READABLE)
    });
    assert_eq!(
        e.unwrap_err().kind(),
        std::io::ErrorKind::Unsupported,
        "sim worlds use channels"
    );
}

#[test]
#[should_panic(expected = "would block the simulated world")]
fn run_inside_sim_panics() {
    Sim::new(0).block_on(async { rt::run(async {}) });
}

#[test]
fn waking_from_another_thread_panics() {
    let sim = Sim::new(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sim.block_on(std::future::poll_fn(|cx| {
            let w = cx.waker().clone();
            let res = std::thread::spawn(move || w.wake()).join();
            assert!(res.is_err(), "the foreign wake panicked");
            std::task::Poll::Ready(())
        }));
    }));
    assert!(r.is_ok(), "the run itself completes");
}

#[test]
fn abort_and_trace_events() {
    let sim = Sim::new(5).record(true);
    let dropped = Arc::new(AtomicUsize::new(0));
    let d = Arc::clone(&dropped);
    sim.block_on(async move {
        struct OnDrop(Arc<AtomicUsize>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let h = rt::spawn(async move {
            let _g = OnDrop(d);
            rt::sleep(Duration::from_secs(10)).await;
        });
        rt::sleep(Duration::from_millis(1)).await;
        h.abort();
        rt::sim::trace("aborted");
        rt::sleep(Duration::from_millis(1)).await;
        assert!(h.is_finished(), "abort resolved the handle");
    });
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "future dropped by the simulation"
    );
    let t = sim.trace();
    assert!(
        t.events()
            .iter()
            .any(|e| e.event == Event::Note("aborted".into())),
        "note recorded"
    );
    assert!(
        t.events().iter().any(|e| e.event == Event::Spawn(1)),
        "spawn recorded"
    );
    assert_eq!(sim.live_tasks(), 0, "nothing left");
}

#[test]
#[should_panic(expected = "time limit")]
fn time_limit_catches_livelock() {
    Sim::new(0)
        .time_limit(Duration::from_secs(1))
        .block_on(async {
            loop {
                rt::sleep(Duration::from_millis(100)).await;
            }
        });
}

#[test]
fn a_task_panic_is_recorded() {
    let sim = Sim::new(0);
    sim.block_on(async {
        drop(rt::spawn(async {
            panic!("detached (expected by this test)")
        }));
        rt::sleep(Duration::from_millis(1)).await;
    });
    assert_eq!(
        sim.panicked(),
        vec![1],
        "the detached task's panic is visible"
    );
}

#[test]
#[cfg_attr(miri, ignore = "the default runtime outlives the test")]
fn outside_sim_dispatch_goes_real() {
    let _sim = Sim::new(0);
    assert!(!rt::sim::is_active(), "not inside block_on");
    let real = rt::run(async { rt::spawn(async { rt::sim::is_active() }).await });
    assert!(!real, "real runtime task");
}

type Wakers = Mutex<[Option<std::task::Waker>; 2]>;

/// Wakes its partner, then waits to be woken: a pair of these never lets
/// virtual time pass.
struct Bounce {
    mine: Arc<AtomicUsize>,
    other: Arc<AtomicUsize>,
    wakers: Weak<Wakers>,
    side: usize,
}

impl std::future::Future for Bounce {
    type Output = ();
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.mine.fetch_add(1, Ordering::Relaxed);
        self.other.fetch_add(1, Ordering::Relaxed);
        let wakers = self.wakers.upgrade().unwrap();
        let mut w = wakers.lock().unwrap();
        w[self.side] = Some(cx.waker().clone());
        if let Some(o) = w[1 - self.side].take() {
            o.wake();
        }
        std::task::Poll::Pending
    }
}

/// They run for as long as the result is kept: tasks that owned their own
/// wakers would never be freed.
fn bouncing_pair() -> Arc<Wakers> {
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let wakers = Arc::new(Mutex::new([None, None]));
    let one = rt::spawn(Bounce {
        mine: Arc::clone(&a),
        other: Arc::clone(&b),
        wakers: Arc::downgrade(&wakers),
        side: 0,
    });
    let two = rt::spawn(Bounce {
        mine: b,
        other: a,
        wakers: Arc::downgrade(&wakers),
        side: 1,
    });
    drop((one, two));
    wakers
}

const LIVELOCK: u64 = if cfg!(miri) { 300 } else { 10_000 };

#[test]
fn livelock_of_a_waking_pair_is_detected() {
    let sim = Sim::new(5).step_limit(LIVELOCK);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sim.block_on(async {
            let _pair = bouncing_pair();
            std::future::pending::<()>().await;
        });
    }))
    .unwrap_err();
    let msg = err.downcast_ref::<String>().unwrap();
    assert!(
        msg.contains(&format!(
            "livelock: {} polls at t=0ns without time advancing",
            LIVELOCK + 1
        )),
        "{msg}"
    );
    assert!(msg.contains("tests/sim.rs"), "names the spawn site: {msg}");
    assert!(
        msg.contains("#1 (spawned at") && msg.contains("#2 (spawned at"),
        "{msg}"
    );
}

#[test]
fn livelock_detection_is_deterministic() {
    let run = |seed| {
        let sim = Sim::new(seed).step_limit(LIVELOCK);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sim.block_on(async {
                let _pair = bouncing_pair();
                std::future::pending::<()>().await;
            });
        }))
        .unwrap_err()
        .downcast_ref::<String>()
        .unwrap()
        .clone()
    };
    assert_eq!(run(8), run(8), "same seed, same report");
}

#[test]
fn time_advancing_resets_the_step_budget() {
    const POLLS: u64 = if cfg!(miri) { 200 } else { 1_000 };
    let sim = Sim::new(1).step_limit(100);
    sim.block_on(async {
        for _ in 0..POLLS {
            rt::sleep(Duration::from_millis(1)).await;
        }
    });
    assert!(
        sim.polls() > POLLS,
        "many polls, none stalled: {}",
        sim.polls()
    );
}

#[test]
fn poll_and_queue_limits() {
    let sim = Sim::new(1).poll_limit(50);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sim.block_on(async {
            for _ in 0..100 {
                rt::sleep(Duration::from_millis(1)).await;
            }
        });
    }))
    .unwrap_err();
    assert!(
        err.downcast_ref::<String>()
            .unwrap()
            .contains("poll limit 50"),
        "total budget"
    );

    let sim = Sim::new(1).queue_limit(100);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        sim.block_on(async {
            let hs: Vec<_> = (0..200).map(|_| rt::spawn(async {})).collect();
            for h in hs {
                h.await;
            }
        });
    }))
    .unwrap_err();
    assert!(
        err.downcast_ref::<String>()
            .unwrap()
            .contains("queue limit 100"),
        "spawn explosion"
    );
}
