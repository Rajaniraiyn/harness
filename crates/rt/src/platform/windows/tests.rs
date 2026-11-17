//! Windows-only backend tests (private pools, timer kinds, socket readiness).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use qos::Qos;

use super::OsTimer;
use crate::platform::{Alarm, Arm, Timer};
use crate::{Builder, Interest, Registration, run, sleep, spawn};

fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

fn arm(delay: Duration) -> Arm {
    Arm {
        deadline: Instant::now() + delay,
        delay,
        leeway: Duration::ZERO,
    }
}

/// Drop racing the callback, on both timer kinds: no fire after drop, no leak.
#[test]
fn timer_drop_before_fire_stress() {
    let threads: Vec<_> = [Qos::Default, Qos::Utility]
        .into_iter()
        .flat_map(|q| (0..2u64).map(move |i| (q, i)))
        .map(|(q, i)| {
            std::thread::spawn(move || {
                for n in 0..2_000u64 {
                    let alarm = Arc::new(Alarm::default());
                    let t = OsTimer::new(
                        arm(Duration::from_micros((n * 7 + i) % 1_500)),
                        Arc::clone(&alarm),
                        q,
                    );
                    if n % 3 == 0 {
                        std::thread::yield_now();
                    }
                    drop(t);
                    assert_eq!(Arc::strong_count(&alarm), 1, "timer released its alarm");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

/// Short sleeps on interactive classes beat the ~15.6 ms system tick.
#[test]
fn short_sleep_is_precise() {
    let rt = Builder::new().build();
    let elapsed = rt.block_on(rt.spawn(async {
        let start = Instant::now();
        for _ in 0..10 {
            sleep(Duration::from_millis(1)).await;
        }
        start.elapsed()
    }));
    assert!(
        elapsed >= Duration::from_millis(10),
        "never early: {elapsed:?}"
    );
    // Generous bound: pre-1803 hosts fall back to the tick (≈156 ms).
    assert!(
        elapsed < Duration::from_millis(100),
        "precise path: {elapsed:?}"
    );
}

#[test]
fn builder_ceiling_applies() {
    let rt = Builder::new()
        .worker_floor(nz(1))
        .worker_ceiling(nz(1))
        .build();
    assert!(
        rt.handle().inner.sched.is_private(),
        "sizing knobs → private pool"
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
