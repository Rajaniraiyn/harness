//! The Thread Pool primitives on Windows: timers (both kinds), waits, work and the thread's
//! QoS knobs, ported from the old runtime's tests (never-early timers, drop versus dispatch,
//! a drop inside the object's own callback).
#![cfg(windows)]

use std::{
    future::{Future, poll_fn},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    pin::pin,
    process::Command,
    ptr,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    task::Poll,
    time::{Duration, Instant},
};

use rt::{Interest, Qos, Ready, Timer, Wait};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetThreadPriority, SetEvent, THREAD_PRIORITY_ABOVE_NORMAL,
    THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
};

const WAIT: Duration = Duration::from_secs(10);
const ALL: [Qos; 5] = [
    Qos::Background,
    Qos::Utility,
    Qos::Default,
    Qos::UserInitiated,
    Qos::Interactive,
];

/// A manual-reset event and a function that signals it.
fn event() -> (OwnedHandle, impl Fn() + Send + Sync + 'static) {
    // SAFETY: a manual-reset event, no name, no security attributes.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    assert!(!raw.is_null(), "CreateEventW");
    // SAFETY: `raw` is a fresh handle we own.
    let event = unsafe { OwnedHandle::from_raw_handle(raw) };
    let setter = event.try_clone().expect("duplicate the handle");
    (event, move || {
        // SAFETY: a live event handle.
        unsafe { SetEvent(setter.as_raw_handle()) };
    })
}

/// A timer at `qos` that counts its fires.
fn counting_timer(qos: Qos) -> (Timer, mpsc::Receiver<Instant>) {
    let (notify, fires) = mpsc::channel();
    let timer = Timer::new(qos, move || {
        let _ = notify.send(Instant::now());
    })
    .expect("timer");
    (timer, fires)
}

/// Every class and delay completes no earlier than asked, on the coarse and the
/// high-resolution path alike (the old runtime's `sleep_never_early_on_runtime`).
#[test]
fn sleep_never_early_in_every_class() {
    rt::block_on(async {
        for qos in ALL {
            for ms in [0, 1, 2, 5, 16, 20] {
                let delay = Duration::from_millis(ms);
                let start = Instant::now();
                rt::sleep(delay).with_qos(qos).await;
                assert!(
                    start.elapsed() >= delay,
                    "{qos:?}: {ms} ms sleep woke early"
                );
            }
        }
    });
}

/// A timer fires no earlier than its deadline (a raw `Timer`, not a `Sleep`).
#[test]
fn timer_never_fires_early() {
    for qos in ALL {
        let (timer, fires) = counting_timer(qos);
        for ms in [1, 3, 18] {
            let at = Instant::now() + Duration::from_millis(ms);
            timer.set(at);
            let at_fire = fires.recv_timeout(WAIT).expect("the timer fired");
            assert!(
                at_fire >= at,
                "{qos:?}, {ms} ms: fired {:?} early",
                at - at_fire
            );
        }
    }
}

/// The class picks the path: a short `Default` delay and every `Interactive` delay use the
/// high-resolution timer, so they beat the ~15.6 ms system tick; the median shows it
/// (a coarse timer lands anywhere in a tick, 9 ms on average, unless something else on the
/// machine raised the global resolution, which also passes).
#[test]
fn high_resolution_timers_beat_the_tick() {
    for qos in [Qos::Default, Qos::Interactive] {
        let (timer, fires) = counting_timer(qos);
        let mut elapsed: Vec<Duration> = (0..21)
            .map(|_| {
                let start = Instant::now();
                timer.set(start + Duration::from_millis(2));
                fires
                    .recv_timeout(WAIT)
                    .expect("fired")
                    .duration_since(start)
            })
            .collect();
        elapsed.sort_unstable();
        assert!(
            elapsed[10] < Duration::from_millis(6),
            "{qos:?}: median of a 2 ms timer was {:?}",
            elapsed[10]
        );
    }
}

/// `Interactive` is exact even for a long delay (a tick-rounded timer cannot be).
#[test]
fn interactive_long_delay_is_exact() {
    let (timer, fires) = counting_timer(Qos::Interactive);
    let at = Instant::now() + Duration::from_millis(100);
    timer.set(at);
    let late = fires.recv_timeout(WAIT).expect("fired") - at;
    assert!(
        late < Duration::from_millis(14),
        "fired {late:?} after its deadline"
    );
}

/// `cancel` disarms; `set` re-arms and moves between the two timer kinds without a stale
/// fire from the one it left.
#[test]
fn timer_cancel_and_rearm() {
    let (timer, fires) = counting_timer(Qos::Default);
    timer.set(Instant::now() + Duration::from_millis(40));
    timer.cancel();
    assert_eq!(
        fires.recv_timeout(Duration::from_millis(120)),
        Err(RecvTimeoutError::Timeout),
        "a cancelled timer stays quiet"
    );
    // Long delay first (coarse), then short (high-resolution): the coarse one is disarmed.
    timer.set(Instant::now() + Duration::from_millis(60));
    timer.set(Instant::now() + Duration::from_millis(2));
    fires.recv_timeout(WAIT).expect("the short deadline fired");
    assert_eq!(
        fires.recv_timeout(Duration::from_millis(150)),
        Err(RecvTimeoutError::Timeout),
        "the long deadline it replaced never fires"
    );
    // And back: short (high-resolution) then long (coarse).
    timer.set(Instant::now() + Duration::from_millis(2));
    timer.set(Instant::now() + Duration::from_millis(40));
    let start = Instant::now();
    let at_fire = fires.recv_timeout(WAIT).expect("the long deadline fired");
    assert!(
        at_fire.duration_since(start) >= Duration::from_millis(30),
        "the short one was replaced"
    );
}

/// A `Timer` dropped inside its own callback, on either timer kind, neither deadlocks nor
/// frees under the running callback.
#[test]
fn timer_drop_inside_own_callback() {
    for qos in [Qos::Background, Qos::Interactive] {
        let slot: Arc<Mutex<Option<Timer>>> = Arc::new(Mutex::new(None));
        let (done, finished) = mpsc::channel();
        let inner = Arc::clone(&slot);
        let timer = Timer::new(qos, move || {
            let own = inner.lock().expect("slot").take();
            drop(own);
            let _ = done.send(());
        })
        .expect("timer");
        timer.set(Instant::now() + Duration::from_millis(2));
        *slot.lock().expect("slot") = Some(timer);
        finished.recv_timeout(WAIT).expect("the callback finished");
        assert!(
            slot.lock().expect("slot").is_none(),
            "{qos:?}: dropped inside its callback"
        );
        // The deferred fence runs on the pool: the pool still works afterwards.
        rt::block_on(rt::sleep(Duration::from_millis(5)));
    }
}

/// Dropping a `Timer` right as it fires: no callback runs after the drop returns.
#[test]
fn timer_drop_versus_dispatch() {
    for qos in [Qos::Default, Qos::Interactive] {
        for _ in 0..100 {
            let count = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&count);
            let timer = Timer::new(qos, move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .expect("timer");
            timer.set(Instant::now());
            drop(timer);
            let seen = count.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1));
            assert_eq!(
                count.load(Ordering::SeqCst),
                seen,
                "{qos:?}: a callback ran after the drop"
            );
        }
    }
}

/// Dropping a `Wait` while its object signals: the callback is fenced, never runs after
/// the drop returns, and the handle closes (the old `registration_dropped_*` tests).
#[test]
fn wait_drop_versus_dispatch() {
    for _ in 0..200 {
        let (event, signal) = event();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let wait = Wait::new(event, Interest::Read, Qos::Default, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("wait");
        wait.arm().expect("arm");
        let signaler = std::thread::spawn(signal);
        drop(wait);
        let seen = count.load(Ordering::SeqCst);
        signaler.join().expect("signaler");
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(
            count.load(Ordering::SeqCst),
            seen,
            "a callback ran after the drop"
        );
    }
}

/// `into_inner` unregisters, then hands the object back usable.
#[test]
fn wait_into_inner_returns_the_object() {
    let (event, signal) = event();
    let fired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&fired);
    let wait = Wait::new(event, Interest::Read, Qos::Default, move || {
        flag.store(true, Ordering::SeqCst);
    })
    .expect("wait");
    let event = wait.into_inner();
    signal();
    std::thread::sleep(Duration::from_millis(20));
    assert!(
        !fired.load(Ordering::SeqCst),
        "unregistered: never armed, never fires"
    );
    assert!(!event.as_raw_handle().is_null(), "the object is still open");
}

/// A manual-reset event stays signaled: every arm fires again.
#[test]
fn ready_fires_on_every_arm() {
    let (event, signal) = event();
    signal();
    let mut ready = Ready::new(event, Interest::Read, Qos::Default).expect("ready");
    rt::block_on(async {
        for _ in 0..5 {
            poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed");
        }
    });
}

/// A wake that lands while the future is being polled is kept (the park executor's
/// `notified` flag), so a signal between `poll` and `park` never loses the task.
#[test]
fn a_wake_during_poll_is_not_lost() {
    for _ in 0..50 {
        let (event, signal) = event();
        let mut ready = Ready::new(event, Interest::Read, Qos::Interactive).expect("ready");
        let signaler = std::thread::spawn(signal);
        rt::block_on(async { poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed") });
        signaler.join().expect("signaler");
    }
}

/// A child process handle is signaled when the process exits.
#[test]
fn wait_on_a_child_exit() {
    let child = Command::new("cmd")
        .args(["/c", "exit", "3"])
        .spawn()
        .expect("spawn cmd");
    let mut ready = Ready::new(child, Interest::Read, Qos::Default).expect("ready");
    rt::block_on(async { poll_fn(|cx| ready.poll_ready(cx)).await.expect("armed") });
    let mut child = ready.into_inner();
    assert_eq!(
        child.wait().expect("wait").code(),
        Some(3),
        "the child exited"
    );
}

#[test]
fn work_runs_on_the_pool_and_returns_its_value() {
    let caller = std::thread::current().id();
    rt::block_on(async {
        for qos in ALL {
            let on = rt::work(qos, || std::thread::current().id())
                .expect("submit")
                .await;
            assert_ne!(on, caller, "{qos:?}: ran on a pool thread");
        }
    });
}

#[test]
fn many_jobs_all_complete() {
    rt::block_on(async {
        let jobs: Vec<_> = (0..200)
            .map(|n| rt::work(Qos::Default, move || n * 2).expect("submit"))
            .collect();
        let mut sum = 0;
        for job in jobs {
            sum += job.await;
        }
        assert_eq!(
            sum,
            (0..200).map(|n| n * 2).sum::<i32>(),
            "every job returned"
        );
    });
}

/// Dropping a `Work` before it completes does not cancel the job.
#[test]
fn a_dropped_work_still_runs_its_job() {
    let (done, finished) = mpsc::channel();
    drop(
        rt::work(Qos::Default, move || {
            let _ = done.send(());
        })
        .expect("submit"),
    );
    finished.recv_timeout(WAIT).expect("the job ran");
}

/// A job's panic resumes on poll, and the pool keeps serving jobs afterwards.
#[test]
fn a_panicking_job_resumes_on_poll_and_the_pool_survives() {
    let panicked = std::panic::catch_unwind(|| {
        rt::block_on(rt::work(Qos::Default, || panic!("job panic")).expect("submit"));
    });
    assert!(panicked.is_err(), "the panic resumes");
    assert_eq!(
        rt::block_on(rt::work(Qos::Default, || 1).expect("submit")),
        1,
        "the pool still works"
    );
}

/// A `Sleep` polled once and dropped leaves no timer behind and no stale wake.
#[test]
fn a_dropped_sleep_is_harmless() {
    rt::block_on(async {
        let mut sleep = pin!(rt::sleep(Duration::from_millis(5)));
        assert!(
            poll_fn(|cx| Poll::Ready(sleep.as_mut().poll(cx).is_pending())).await,
            "armed"
        );
    });
    // The `Sleep` dropped with its timer armed; the pool shrugs.
    rt::block_on(rt::sleep(Duration::from_millis(20)));
}

/// The thread priorities of the `Qos` table, applied to and restored on a thread of our own.
#[test]
fn set_current_applies_the_priority_table() {
    fn priority() -> i32 {
        // SAFETY: the calling thread's pseudo-handle, no close needed.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: a valid pseudo-handle.
        unsafe { GetThreadPriority(thread) }
    }
    std::thread::spawn(|| {
        for (qos, expected) in [
            (Qos::Background, THREAD_PRIORITY_BELOW_NORMAL),
            (Qos::Utility, THREAD_PRIORITY_BELOW_NORMAL),
            (Qos::UserInitiated, THREAD_PRIORITY_ABOVE_NORMAL),
            (Qos::Interactive, THREAD_PRIORITY_HIGHEST),
            (Qos::Default, THREAD_PRIORITY_NORMAL),
        ] {
            rt::qos::set_current(qos).expect("apply the class");
            assert_eq!(rt::qos::current(), qos, "the class is remembered");
            assert_eq!(priority(), expected, "{qos:?}: thread priority");
        }
        rt::qos::scoped(Qos::Interactive, || {
            assert_eq!(priority(), THREAD_PRIORITY_HIGHEST, "inside the scope");
        });
        assert_eq!(
            priority(),
            THREAD_PRIORITY_NORMAL,
            "restored after the scope"
        );
    })
    .join()
    .expect("the knob thread");
}

/// A pool job may scope a class and return: it leaves the pool thread as it found it.
#[test]
fn scoped_qos_inside_a_pool_job() {
    rt::block_on(async {
        let class = rt::work(Qos::Default, || {
            rt::qos::scoped(Qos::Background, || {});
            rt::qos::current()
        })
        .expect("submit")
        .await;
        assert_eq!(class, Qos::Default, "restored on the pool thread");
    });
}

/// Many timers at once on a busy pool (the shape that fired a timer early once): none
/// fires before its deadline, whichever class, kind or earlier `set` it follows.
#[test]
fn timers_never_fire_early_under_load() {
    let threads: Vec<_> = (0..16)
        .map(|n| {
            std::thread::spawn(move || {
                let qos = ALL[n % ALL.len()];
                let (timer, fires) = counting_timer(qos);
                for round in 0..30_u64 {
                    // Re-set before the previous deadline: a stale fire must not count.
                    let ms = 1 + (round * 7 + n as u64) % 20;
                    timer.set(Instant::now() + Duration::from_millis(40));
                    let at = Instant::now() + Duration::from_millis(ms);
                    timer.set(at);
                    let at_fire = fires.recv_timeout(WAIT).expect("the timer fired");
                    assert!(
                        at_fire >= at,
                        "{qos:?}, {ms} ms: fired {:?} early",
                        at - at_fire
                    );
                }
                assert_eq!(
                    fires.recv_timeout(Duration::from_millis(80)),
                    Err(RecvTimeoutError::Timeout),
                    "{qos:?}: one fire per set, none left over"
                );
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("a timer fired early or twice");
    }
}

/// Two timers whose callbacks drop each other at the same moment: each fence would wait for
/// the other callback, so neither may run inline inside a callback.
#[test]
fn timers_dropping_each_other_do_not_deadlock() {
    type Slot = Arc<Mutex<Option<Timer>>>;

    fn timer_dropping(
        other: &Slot,
        barrier: &Arc<Barrier>,
        done: &mpsc::Sender<()>,
        qos: Qos,
    ) -> Timer {
        let (other, barrier, done) = (Arc::clone(other), Arc::clone(barrier), done.clone());
        Timer::new(qos, move || {
            // Both callbacks are running before either drops the other's timer.
            barrier.wait();
            let victim = other.lock().expect("slot").take();
            drop(victim);
            let _ = done.send(());
        })
        .expect("timer")
    }

    for qos in [Qos::Default, Qos::Interactive, Qos::Background] {
        for _ in 0..20 {
            let (a, b): (Slot, Slot) = (Arc::default(), Arc::default());
            let barrier = Arc::new(Barrier::new(2));
            let (done, finished) = mpsc::channel();
            *a.lock().expect("slot") = Some(timer_dropping(&b, &barrier, &done, qos));
            *b.lock().expect("slot") = Some(timer_dropping(&a, &barrier, &done, qos));
            for slot in [&a, &b] {
                let guard = slot.lock().expect("slot");
                guard.as_ref().expect("timer").set(Instant::now());
            }
            for _ in 0..2 {
                finished
                    .recv_timeout(WAIT)
                    .expect("a callback finished: no deadlock");
            }
        }
    }
}

/// `set` racing `cancel` on many threads leaves the timer consistent: the next `set`
/// fires exactly once, and a `cancel` after the race leaves it quiet.
#[test]
fn set_and_cancel_race_without_losing_the_next_set() {
    for qos in [Qos::Default, Qos::Interactive, Qos::Utility] {
        let (timer, fires) = counting_timer(qos);
        let timer = Arc::new(timer);
        let racers: Vec<_> = (0..8)
            .map(|n| {
                let timer = Arc::clone(&timer);
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        if n % 2 == 0 {
                            timer.set(Instant::now() + Duration::from_millis(1));
                        } else {
                            timer.cancel();
                        }
                    }
                })
            })
            .collect();
        for racer in racers {
            racer.join().expect("racer");
        }
        // Whatever the race left, drain it, then the next set must fire once.
        timer.cancel();
        std::thread::sleep(Duration::from_millis(40));
        while fires.try_recv().is_ok() {}
        let at = Instant::now() + Duration::from_millis(2);
        timer.set(at);
        let at_fire = fires.recv_timeout(WAIT).expect("the final set fired");
        assert!(at_fire >= at, "{qos:?}: fired early");
        assert_eq!(
            fires.recv_timeout(Duration::from_millis(60)),
            Err(RecvTimeoutError::Timeout),
            "{qos:?}: one fire for the final set"
        );
        timer.set(Instant::now() + Duration::from_millis(30));
        timer.cancel();
        assert_eq!(
            fires.recv_timeout(Duration::from_millis(80)),
            Err(RecvTimeoutError::Timeout),
            "{qos:?}: cancel after the race disarms"
        );
    }
}
