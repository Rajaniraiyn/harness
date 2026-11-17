//! Windows backend tests (real thread pool, timers, sockets).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qos::Qos;

use super::Timer;
use crate::{Builder, Interest, Registration, run, sleep, spawn, spawn_blocking};

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

#[test]
fn timer_fires_never_early() {
    run(async {
        for ms in [0, 1, 2, 5, 16, 20] {
            let d = Duration::from_millis(ms);
            let start = Instant::now();
            sleep(d).await;
            assert!(start.elapsed() >= d, "{ms} ms sleep woke early");
        }
    });
}

#[test]
fn timer_drop_before_fire_stress() {
    let threads: Vec<_> = (0..4)
        .map(|i| {
            std::thread::spawn(move || {
                for n in 0..2_000u64 {
                    let t = Timer::new(Duration::from_micros((n * 7 + i) % 1_500));
                    if n % 3 == 0 {
                        std::thread::yield_now();
                    }
                    drop(t);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn timer_reset_rearms() {
    let mut t = Timer::new(Duration::from_secs(3600));
    t.reset(Duration::from_millis(2));
    let start = Instant::now();
    run(std::future::poll_fn(|cx| {
        t.register(cx.waker());
        if start.elapsed() >= Duration::from_millis(2) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }));
}

#[test]
fn spawn_join_many() {
    let rt = Builder::new().build();
    let sum = rt.block_on(async {
        let hs: Vec<_> = (0..10_000u64).map(|i| spawn(async move { i })).collect();
        let mut sum = 0;
        for h in hs {
            sum += h.await;
        }
        sum
    });
    assert_eq!(sum, 9_999 * 10_000 / 2);
}

#[test]
fn spawn_blocking_bounded() {
    let rt = Builder::new().blocking_concurrency(nz(2)).build();
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    rt.block_on(async {
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (live, peak) = (Arc::clone(&live), Arc::clone(&peak));
                spawn_blocking(move || {
                    let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                    live.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in hs {
            h.await;
        }
    });
    let peak = peak.load(Ordering::SeqCst);
    assert!((1..=2).contains(&peak), "peak {peak}");
}

#[test]
fn builder_ceiling_applies() {
    let rt = Builder::new()
        .worker_floor(nz(1))
        .worker_ceiling(nz(1))
        .build();
    assert!(rt.handle().inner.platform.is_private());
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
    assert_eq!(peak.load(Ordering::SeqCst), 1);
    assert!(!Builder::new().build().handle().inner.platform.is_private());
}

#[test]
fn nested_spawn_keeps_runtime_qos() {
    let rt = Builder::new().qos(Qos::Utility).build();
    let (outer, inner) = rt.block_on(rt.spawn(async {
        let outer = qos::current();
        // Re-scheduled from a timer thread, then a nested spawn.
        sleep(Duration::from_millis(1)).await;
        (outer, spawn(async { qos::current() }).await)
    }));
    assert_eq!(outer, Some(Qos::Utility));
    assert_eq!(inner, Some(Qos::Utility));
}

#[test]
fn shutdown_cancels_queued() {
    let rt = Builder::new().worker_ceiling(nz(1)).build();
    let h = rt.handle();
    let gate = h.spawn_blocking(|| std::thread::sleep(Duration::from_millis(20)));
    let queued: Vec<_> = (0..4).map(|i| h.spawn(async move { i })).collect();
    drop(rt);
    let late = h.spawn(async { 1 });
    assert!(late.is_finished(), "spawn after shutdown must cancel");
    // Queued work either ran before shutdown or was cancelled — never hangs.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(gate.is_finished() && queued.iter().all(crate::JoinHandle::is_finished)) {
        assert!(Instant::now() < deadline, "task hung after shutdown");
        std::thread::yield_now();
    }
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
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            eprintln!("socket_readiness: unsupported on this OS; skipped");
            return;
        }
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
    assert_eq!(&buf[..n], b"hello");
    // Writable immediately; then drained readable goes back to pending-and-rearm.
    run(std::future::poll_fn(|cx| {
        reg.poll_ready(cx, Interest::WRITABLE)
    }))
    .unwrap();
    drop(reg);
    drop(writer.join().unwrap());
}
