//! Windows-only backend tests (private pools, precise timers, socket readiness).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qos::Qos;

use crate::{Builder, Interest, Registration, run, sleep, spawn};

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

/// Short sleeps on interactive classes take the high-resolution path (so they
/// beat the ~15.6 ms tick) and never wake early. Latency itself depends on
/// host load, so it is the benchmark's to measure, not this test's.
#[test]
fn short_sleep_is_precise() {
    use super::timer::wants_precise;
    let rt = Builder::new().build();
    rt.block_on(rt.spawn(async {
        for _ in 0..10 {
            let start = Instant::now();
            sleep(Duration::from_millis(1)).await;
            let elapsed = start.elapsed();
            assert!(elapsed >= Duration::from_millis(1), "early: {elapsed:?}");
        }
    }));
    assert!(
        wants_precise(Qos::Default, Duration::from_millis(1)),
        "short: precise"
    );
    let alarm = crate::time::DRIVERS[Qos::Default as usize]
        .alarm()
        .expect("a sleep created the alarm");
    assert!(
        alarm.has_precise(),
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
    assert!(
        rt.handle().inner.sched.is_private(),
        "a ceiling → private pool"
    );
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
        !Builder::new().build().handle().inner.sched.is_private(),
        "plain settings share the default pool"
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

#[test]
fn socket_readiness() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    server.set_nonblocking(true).unwrap();
    let reg = match Registration::new(server.as_raw_socket(), Interest::READ_WRITE) {
        Ok(r) => r,
        // Pre-Windows 11: ProcessSocketNotifications is absent.
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => return,
        Err(e) => panic!("register: {e}"),
    };
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        client.write_all(b"hello").unwrap();
        client
    });
    let mut buf = [0u8; 16];
    let n = run(std::future::poll_fn(|cx| {
        reg.poll_io(cx, Interest::READABLE, |_| server.read(&mut buf))
    }))
    .unwrap();
    assert_eq!(&buf[..n], b"hello", "payload");
    // Writable after the read notification disarmed both directions: re-armed on demand.
    run(std::future::poll_fn(|cx| {
        reg.poll_ready(cx, Interest::WRITABLE)
    }))
    .unwrap();
    drop(reg);
    drop(writer.join().unwrap());
}
