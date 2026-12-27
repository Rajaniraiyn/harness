//! Windows-only backend tests (precise timers, the port's drainers).
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::{run, sleep, spawn};

/// Short sleeps take the high-resolution path (so they
/// beat the ~15.6 ms tick) and never wake early. Latency itself depends on
/// host load, so it is the benchmark's to measure, not this test's.
#[test]
fn short_sleep_is_precise() {
    run(spawn(async {
        for _ in 0..10 {
            let start = Instant::now();
            sleep(Duration::from_millis(1)).await;
            let elapsed = start.elapsed();
            assert!(elapsed >= Duration::from_millis(1), "early: {elapsed:?}");
        }
    }));
    let precise = crate::time::DRIVER.with_alarm(super::timer::OsTimer::has_precise);
    assert_eq!(
        precise,
        Some(true),
        "high-resolution timer (Windows 10 1803+)"
    );
}

/// The delay picks the path: precise only below a tick.
#[test]
fn timer_path_by_delay() {
    use super::timer::wants_precise;
    assert!(wants_precise(Duration::from_millis(5)), "short: precise");
    assert!(!wants_precise(Duration::from_millis(40)), "long: coarse");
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
    let (mut tasks, servers) = pairs(2);
    let (b, a) = (tasks.pop().expect("pair"), tasks.pop().expect("pair"));
    let (tx, rx) = mpsc::channel::<()>();
    let mut joins = Vec::new();
    joins.push(spawn(async move {
        for _ in 0..20 {
            a.read_byte().await;
            // Blocks this thread until the other socket's task has run.
            rx.recv_timeout(Duration::from_secs(10))
                .expect("the other socket's task never ran");
        }
    }));
    joins.push(spawn(async move {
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
        run(j);
    }
}

/// With a spare waiting on the port, the drainer that dequeues a readiness
/// notification runs the woken task itself (no hand-off to the pool). Which
/// wake finds a spare waiting depends on timing (on a loaded host the spare
/// may not be back on the port yet), so this writes until one does.
#[test]
fn readiness_wakes_run_on_the_port_waiter() {
    use std::io::Write;
    const MAX: usize = 1000;
    let (mut tasks, servers) = pairs(1);
    let a = tasks.pop().expect("pair");
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&done);
    let join = spawn(async move {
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
    assert!(run(join), "no wake of {MAX} ran on a drainer");
}

/// Registrations dropped while their notifications are in flight on several
/// drainers: every `REMOVE` frees its slot exactly once and stale events are
/// skipped (a use after free would crash or corrupt the slab).
#[test]
fn registrations_dropped_mid_flight() {
    use std::io::Write;
    for _ in 0..50 {
        let (tasks, servers) = pairs(8);
        for s in &servers {
            (&*s).write_all(b"x").expect("write");
        }
        let joins: Vec<_> = tasks
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                spawn(async move {
                    if i.is_multiple_of(2) {
                        p.read_byte().await;
                    }
                })
            })
            .collect();
        for j in joins {
            run(j);
        }
    }
}
