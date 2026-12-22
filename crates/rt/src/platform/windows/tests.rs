//! Windows-only backend tests (private pools, precise timers).
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] fns panic on failure"
)]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qos::Qos;

use crate::{Builder, sleep, spawn};

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

/// Short sleeps on interactive classes take the high-resolution path (so they
/// beat the ~15.6 ms tick) and never wake early. Latency itself depends on
/// host load, so it is the benchmark's to measure, not this test's.
#[test]
fn short_sleep_is_precise() {
    let rt = Builder::new().build();
    rt.block_on(rt.spawn(async {
        for _ in 0..10 {
            let start = Instant::now();
            sleep(Duration::from_millis(1)).await;
            let elapsed = start.elapsed();
            assert!(elapsed >= Duration::from_millis(1), "early: {elapsed:?}");
        }
    }));
    let precise =
        crate::time::DRIVERS[Qos::Default.index()].with_alarm(super::timer::OsTimer::has_precise);
    assert_eq!(
        precise,
        Some(true),
        "high-resolution timer (Windows 10 1803+)"
    );
}

/// The class picks the path: `UserInteractive` is always precise (its ≤ 1 ms
/// leeway is below a tick), others only below a tick.
#[test]
fn timer_path_by_class() {
    use super::timer::wants_precise;
    let (short, long) = (Duration::from_millis(5), Duration::from_millis(40));
    assert!(wants_precise(Qos::Default, short), "short: precise");
    assert!(!wants_precise(Qos::Default, long), "long: coarse");
    assert!(
        wants_precise(Qos::UserInteractive, long),
        "interactive: precise"
    );
}

/// Background private-pool callbacks enter background mode per callback: a
/// callback returning in it fails the process fast (0xC0000720).
#[test]
fn background_runtime_runs() {
    let rt = Builder::new().qos(Qos::Background).build();
    let classes = rt.block_on(rt.spawn(async {
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(qos::current());
            sleep(Duration::from_millis(1)).await;
            seen.push(spawn(async { qos::current() }).await);
        }
        seen
    }));
    assert!(
        classes.iter().all(|&c| c == Some(Qos::Background)),
        "tasks run in background mode: {classes:?}"
    );
}

#[test]
fn builder_ceiling_applies() {
    let rt = Builder::new().worker_ceiling(nz(1)).build();
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    rt.block_on(async {
        let hs: Vec<_> = (0..16)
            .map(|_| {
                let (live, peak) = (Arc::clone(&live), Arc::clone(&peak));
                spawn(async move {
                    let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(2));
                    live.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in hs {
            h.await;
        }
    });
    assert_eq!(peak.load(Ordering::SeqCst), 1, "ceiling of one worker");
    assert!(
        Builder::new().build().handle().inner.sched.is_private(),
        "the async lane never shares the default pool with OS work items"
    );
}

/// The blocking cap holds in the lane too, not only as the private pool's
/// thread maximum (which a pool-creation fallback would lose).
#[test]
fn blocking_cap_in_lane() {
    let rt = Builder::new().blocking_concurrency(nz(1)).build();
    assert!(rt.handle().inner.sched.blocking_cap() == 1, "lane cap");
}

#[test]
fn private_pool_threads_carry_qos() {
    let rt = Builder::new().qos(Qos::Utility).build();
    let (outer, inner) = rt.block_on(rt.spawn(async {
        let outer = qos::current();
        // Re-scheduled from a timer thread, then a nested spawn.
        sleep(Duration::from_millis(1)).await;
        (outer, spawn(async { qos::current() }).await)
    }));
    assert_eq!(outer, Some(Qos::Utility), "spawned task");
    assert_eq!(inner, Some(Qos::Utility), "nested spawn");
}

/// A registered loopback pair: the nonblocking client's registration and a
/// handle to read it through, and the server end to write to.
struct Pair {
    reg: crate::Registration,
    reader: std::net::TcpStream,
}

fn pairs(n: usize) -> (Vec<Pair>, Vec<std::net::TcpStream>) {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::OwnedSocket;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    (0..n)
        .map(|_| {
            let client = TcpStream::connect(addr).expect("connect");
            let (server, _) = listener.accept().expect("accept");
            client.set_nonblocking(true).expect("nonblocking");
            let reader = client.try_clone().expect("dup");
            let reg =
                crate::Registration::new(OwnedSocket::from(client), crate::Interest::READABLE)
                    .expect("register");
            (Pair { reg, reader }, server)
        })
        .unzip()
}

impl Pair {
    /// Await one byte.
    async fn read_byte(&self) {
        use std::io::Read;
        let n = std::future::poll_fn(|cx| {
            self.reg.poll_io(cx, crate::Interest::READABLE, || {
                (&self.reader).read(&mut [0u8; 1])
            })
        })
        .await
        .expect("read");
        assert_eq!(n, 1, "one byte");
    }
}

/// A task woken by readiness that then blocks its thread (here on a std
/// channel, invisible to the runtime) leaves the port drained: the other
/// socket's task still runs, and it is the one that unblocks the first.
#[test]
fn a_blocked_readiness_task_does_not_stall_other_sockets() {
    use std::io::Write;
    use std::sync::mpsc;
    let rt = Builder::new().build();
    let (mut tasks, servers) = pairs(2);
    let (b, a) = (tasks.pop().expect("pair"), tasks.pop().expect("pair"));
    let (tx, rx) = mpsc::channel::<()>();
    let mut joins = Vec::new();
    joins.push(rt.spawn(async move {
        for _ in 0..20 {
            a.read_byte().await;
            // Blocks this thread until the other socket's task has run.
            rx.recv_timeout(Duration::from_secs(10))
                .expect("the other socket's task never ran");
        }
    }));
    joins.push(rt.spawn(async move {
        for _ in 0..20 {
            b.read_byte().await;
            tx.send(()).expect("send");
        }
    }));
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(2));
        (&servers[0]).write_all(b"x").expect("write a");
        std::thread::sleep(Duration::from_millis(1));
        (&servers[1]).write_all(b"x").expect("write b");
    }
    for j in joins {
        rt.block_on(j);
    }
}

/// With a spare waiting on the port, the drainer that dequeues a readiness
/// notification runs the woken task itself (no hand-off to the pool). Which
/// wake finds a spare waiting depends on timing (on a loaded host the spare
/// may not be back on the port yet), so this writes until one does.
#[test]
fn readiness_wakes_run_on_the_port_waiter() {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    const MAX: usize = 1000;
    let rt = Builder::new().build();
    let (mut tasks, servers) = pairs(1);
    let a = tasks.pop().expect("pair");
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&done);
    let join = rt.spawn(async move {
        for _ in 0..MAX {
            a.read_byte().await;
            if std::thread::current().name() == Some("rt-iocp") {
                seen.store(true, Ordering::Release);
                return true;
            }
        }
        false
    });
    for _ in 0..MAX {
        if done.load(Ordering::Acquire) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
        (&servers[0]).write_all(b"x").expect("write");
    }
    assert!(rt.block_on(join), "no wake of {MAX} ran on a drainer");
}

/// Registrations dropped while their notifications are in flight on several
/// drainers: every `REMOVE` frees its slot exactly once and stale events are
/// skipped (a use after free would crash or corrupt the slab).
#[test]
fn registrations_dropped_mid_flight() {
    use std::io::Write;
    let rt = Builder::new().build();
    for _ in 0..50 {
        let (tasks, servers) = pairs(8);
        for s in &servers {
            (&*s).write_all(b"x").expect("write");
        }
        let joins: Vec<_> = tasks
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                rt.spawn(async move {
                    if i.is_multiple_of(2) {
                        p.read_byte().await;
                    }
                })
            })
            .collect();
        for j in joins {
            rt.block_on(j);
        }
    }
}
