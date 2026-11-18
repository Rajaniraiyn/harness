//! Portable runtime behavior on the real OS backend.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rt::{Builder, Interest, Registration, run, sleep, spawn};
#[cfg(not(target_vendor = "apple"))]
use {
    rt::spawn_blocking,
    std::num::NonZeroUsize,
    std::sync::Arc,
    std::sync::atomic::{AtomicUsize, Ordering},
};

#[cfg(not(target_vendor = "apple"))]
fn nz(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("non-zero")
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
    assert_eq!(sum, 9_999 * 10_000 / 2, "every task joined");
}

/// GCD autoscales blocking work; the bound applies where the OS exposes one.
#[test]
#[cfg(not(target_vendor = "apple"))]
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
#[cfg(not(target_vendor = "apple"))]
fn worker_ceiling_applies() {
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
    assert_eq!(peak.load(Ordering::SeqCst), 1, "one worker");
}

/// Workers carry the runtime class, also after a timer re-schedule and a nested spawn.
#[test]
#[cfg(not(target_vendor = "apple"))]
fn nested_spawn_keeps_runtime_qos() {
    use qos::Qos;
    let rt = Builder::new().qos(Qos::Utility).build();
    let (outer, inner) = rt.block_on(rt.spawn(async {
        let outer = qos::current();
        sleep(Duration::from_millis(1)).await;
        (outer, spawn(async { qos::current() }).await)
    }));
    assert_eq!(outer, Some(Qos::Utility), "outer task");
    assert_eq!(inner, Some(Qos::Utility), "nested task");
}

#[test]
fn shutdown_cancels_queued() {
    let rt = Builder::new();
    #[cfg(not(target_vendor = "apple"))]
    let rt = rt.worker_ceiling(nz(1));
    let rt = rt.build();
    let h = rt.handle();
    let gate = h.spawn_blocking(|| std::thread::sleep(Duration::from_millis(20)));
    let queued: Vec<_> = (0..4).map(|i| h.spawn(async move { i })).collect();
    drop(rt);
    let late = h.spawn(async { 1 });
    assert!(late.is_finished(), "spawn after shutdown must cancel");
    // Queued work either ran before shutdown or was cancelled — never hangs.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(gate.is_finished() && queued.iter().all(rt::JoinHandle::is_finished)) {
        assert!(Instant::now() < deadline, "task hung after shutdown");
        std::thread::yield_now();
    }
}

/// Sets its flag when dropped (the future was dropped, not leaked).
struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn wait_finished<T>(h: &rt::JoinHandle<T>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.is_finished() {
        assert!(
            Instant::now() < deadline,
            "{what}: join handle hung after shutdown"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A task pending with no wake to come survives runtime shutdown (nothing
/// reaches it); `abort` cancels it: future dropped, handle resolves.
#[test]
fn abort_cancels_idle_task_after_shutdown() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let rt = Builder::new().build();
    let polled = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let h = rt.spawn({
        let (polled, guard) = (Arc::clone(&polled), DropFlag(Arc::clone(&dropped)));
        async move {
            let _guard = guard;
            polled.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
    });
    while !polled.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    drop(rt);
    h.abort();
    wait_finished(&h, "aborted idle task");
    assert!(dropped.load(Ordering::SeqCst), "future dropped");
    let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(h)));
    assert!(joined.is_err(), "awaiting a cancelled task panics");
}

/// `abort` during a poll: the worker cancels the task once the poll returns.
#[test]
fn abort_cancels_task_being_polled() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let rt = Builder::new().build();
    let polling = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let h = rt.spawn({
        let (polling, guard) = (Arc::clone(&polling), DropFlag(Arc::clone(&dropped)));
        std::future::poll_fn(move |_| {
            let _ = &guard;
            polling.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            std::task::Poll::<()>::Pending
        })
    });
    while !polling.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    h.abort();
    wait_finished(&h, "aborted polled task");
    assert!(dropped.load(Ordering::SeqCst), "future dropped");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(h))).is_err(),
        "cancelled"
    );
}

/// A task blocking on its own async child at a ceiling of one: the pool lets
/// a stand-in run the child (and its timer wake) instead of deadlocking.
#[test]
#[cfg(not(target_vendor = "apple"))]
fn nested_block_on_at_ceiling_one() {
    let rt = Builder::new().worker_ceiling(nz(1)).build();
    let (tx, rx) = std::sync::mpsc::channel();
    let h = rt.spawn(async move {
        let v = run(spawn(async {
            sleep(Duration::from_millis(2)).await;
            5
        }));
        let _ = tx.send(v);
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(5),
        "nested block_on deadlocked"
    );
    run(h);
}

#[test]
fn sleep_never_early_on_runtime() {
    let rt = Builder::new().build();
    rt.block_on(rt.spawn(async {
        for ms in [0, 1, 2, 5, 16, 20] {
            let d = Duration::from_millis(ms);
            let start = Instant::now();
            sleep(d).await;
            assert!(start.elapsed() >= d, "{ms} ms sleep woke early");
        }
    }));
}

/// A connected pair: `(client, server)`, the server non-blocking.
fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    server.set_nonblocking(true).expect("nonblocking");
    (client, server)
}

/// Register `io`; `None` before Windows 11 (no `ProcessSocketNotifications`).
fn register(io: TcpStream, interest: Interest) -> Option<Registration> {
    match Registration::new(io, interest) {
        Ok(r) => Some(r),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => None,
        Err(e) => panic!("register: {e}"),
    }
}

/// A partial read keeps readiness; only `WouldBlock` clears it.
#[test]
fn socket_readiness() {
    let (mut client, server) = pair();
    // I/O through a second handle; the registration owns the first.
    let mut io = server.try_clone().expect("clone");
    let Some(reg) = register(server, Interest::READ_WRITE) else {
        return;
    };
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        client.write_all(b"ab").expect("write");
        client
    });
    let mut read1 = || {
        let mut b = [0u8; 1];
        io.read(&mut b).map(|_| b[0])
    };
    let (a, b) = run(async {
        let a = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, |_| read1())).await;
        let b = std::future::poll_fn(|cx| reg.poll_io(cx, Interest::READABLE, |_| read1())).await;
        (a.expect("first byte"), b.expect("second byte"))
    });
    assert_eq!((a, b), (b'a', b'b'), "both bytes, in order");
    run(std::future::poll_fn(|cx| {
        reg.poll_ready(cx, Interest::WRITABLE)
    }))
    .expect("writable");
    drop(reg);
    drop(writer.join().expect("writer"));
}

/// A task owning a registration, woken by the reactor after its runtime
/// closed, is cancelled inline on the reactor thread: the drop must not wait
/// for that thread (it used to deadlock it), and the socket still closes.
#[test]
fn registration_dropped_on_reactor_thread() {
    let (mut client, server) = pair();
    let Some(reg) = register(server, Interest::READABLE) else {
        return;
    };
    let rt = Builder::new().build();
    let (polled, waiting) = std::sync::mpsc::channel();
    let task = rt.spawn(std::future::poll_fn(move |cx| {
        let _ = polled.send(());
        reg.poll_ready(cx, Interest::READABLE).map(drop)
    }));
    waiting.recv().expect("first poll");
    // Let the poll return Pending before the runtime closes.
    std::thread::sleep(Duration::from_millis(50));
    drop(rt);
    drop(task);
    // The readiness wake reaches a closed runtime: cancelled on the reactor thread.
    client.write_all(b"x").expect("write");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let mut b = [0u8; 1];
    match client.read(&mut b) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        r => panic!("server socket not closed: {r:?}"),
    }
    // The reactor thread is still serving registrations.
    let (mut client, server) = pair();
    let reg = register(server, Interest::READABLE).expect("second registration");
    client.write_all(b"y").expect("write");
    run(std::future::poll_fn(|cx| {
        reg.poll_ready(cx, Interest::READABLE)
    }))
    .expect("readable");
}
